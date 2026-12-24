use crate::storage::models::ContractEvent;
use crate::types::{DecodedEvent, RawEvent};
use anyhow::Result;
use serde_json::Value;
use sqlx::{types::Json, PgPool, Postgres, QueryBuilder};
use std::{
    collections::BTreeMap,
    fmt,
    time::{Duration, Instant},
};

/// Name of the composite index created in
/// `migrations/20261219000000_events_by_contract_composite.sql` for hot
/// contract event page queries (`WHERE contract_id = $1 ORDER BY ledger_seq DESC, id DESC`).
pub const COMPOSITE_INDEX_NAME: &str = "idx_contract_events_contract_id_ledger_seq";

/// Scan statistics for a PostgreSQL index from `pg_stat_user_indexes`.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct IndexUsageStats {
    pub indexrelname: String,
    pub idx_scan: i64,
    pub idx_tup_read: i64,
    pub idx_tup_fetch: i64,
}

/// Queries `pg_stat_user_indexes` for the composite index
/// `idx_contract_events_contract_id_ledger_seq` on `contract_events`
/// (`migrations/20261219000000_events_by_contract_composite.sql`).
pub async fn composite_index_usage_stats(pool: &PgPool) -> Result<Option<IndexUsageStats>> {
    let stats = sqlx::query_as::<_, IndexUsageStats>(
        r#"SELECT indexrelname::text AS indexrelname,
                  idx_scan,
                  idx_tup_read,
                  idx_tup_fetch
           FROM pg_stat_user_indexes
           WHERE relname = 'contract_events'
             AND indexrelname = $1"#,
    )
    .bind(COMPOSITE_INDEX_NAME)
    .fetch_optional(pool)
    .await?;
    Ok(stats)
}

/// Checks whether PostgreSQL has recorded at least one scan of the composite
/// index `idx_contract_events_contract_id_ledger_seq` and logs the current
/// `pg_stat_user_indexes` counters.
pub async fn check_composite_index_usage(pool: &PgPool) -> Result<bool> {
    match composite_index_usage_stats(pool).await? {
        Some(stats) => {
            let used = stats.idx_scan > 0;
            tracing::info!(
                index = %stats.indexrelname,
                idx_scan = stats.idx_scan,
                idx_tup_read = stats.idx_tup_read,
                idx_tup_fetch = stats.idx_tup_fetch,
                used,
                "composite index usage status"
            );
            Ok(used)
        }
        None => {
            tracing::warn!(
                index = COMPOSITE_INDEX_NAME,
                "composite index not found in pg_stat_user_indexes"
            );
            Ok(false)
        }
    }
}

/// PostgreSQL canceled a statement because the configured query timeout expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryTimeoutError;

impl fmt::Display for QueryTimeoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PostgreSQL canceled the query due to statement_timeout")
    }
}

impl std::error::Error for QueryTimeoutError {}

fn statement_timeout_ms(remaining: Duration) -> Result<String, QueryTimeoutError> {
    if remaining.is_zero() {
        return Err(QueryTimeoutError);
    }
    let ms = remaining.as_millis().clamp(1, u32::MAX as u128);
    Ok(ms.to_string())
}

fn map_query_error(err: sqlx::Error) -> anyhow::Error {
    // PostgreSQL SQLSTATE 57014 (`query_canceled`) is raised when `statement_timeout` fires.
    if err.as_database_error().and_then(|db| db.code()).as_deref() == Some("57014") {
        return anyhow::Error::new(QueryTimeoutError);
    }
    err.into()
}

async fn set_local_statement_timeout(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    remaining: Duration,
) -> Result<()> {
    let ms = statement_timeout_ms(remaining).map_err(anyhow::Error::new)?;
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(ms)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFilters {
    pub from_ledger: Option<i64>,
    pub to_ledger: Option<i64>,
    pub event_type: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

pub struct EventRepository {
    pool: PgPool,
}

/// The listener's progress, kept in the single-row `sync_state` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncCheckpoint {
    /// Highest ledger the listener has read events up to. A ledger is not
    /// necessarily read completely: `cursor` holds the exact position.
    pub last_ledger: u32,
    /// Opaque `getEvents` paging cursor returned with the last stored batch.
    pub cursor: Option<String>,
}

/// A stored `decode_error` row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DecodeErrorRow {
    pub id: i64,
    /// The payload as ingested, if the row has one.
    pub raw_payload: Option<String>,
}

/// What a `decode_error` row decodes to now.
#[derive(Debug, Clone)]
pub struct Redecoded {
    pub id: i64,
    pub event_type: String,
    /// Decoder output, as in [`DecodedEvent::data`].
    pub data: Value,
}

impl EventRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    #[cfg(test)]
    async fn get_events_by_contract_filtered(
        &self,
        contract_id: &str,
        filters: &EventFilters,
    ) -> Result<Vec<ContractEvent>> {
        Ok(self
            .events_page_by_contract_filtered(contract_id, filters)
            .await?
            .1)
    }

    #[cfg(test)]
    async fn count_events_by_contract_filtered(
        &self,
        contract_id: &str,
        filters: &EventFilters,
    ) -> Result<i64> {
        Ok(self
            .events_page_by_contract_filtered(contract_id, filters)
            .await?
            .0)
    }

    /// Returns the total number of matching events and one page of them from
    /// a single snapshot.
    ///
    /// Both reads run in one read-only `REPEATABLE READ` transaction, so events
    /// stored by the listener between the two statements cannot make `total`
    /// disagree with the page.
    #[cfg(test)]
    pub async fn events_page_by_contract_filtered(
        &self,
        contract_id: &str,
        filters: &EventFilters,
    ) -> Result<(i64, Vec<ContractEvent>)> {
        self.events_page_by_contract_filtered_with_timeout(contract_id, filters, None, None)
            .await
    }

    /// Variant of [`Self::events_page_by_contract_filtered`] that enforces a
    /// server-side `SET LOCAL statement_timeout` across the count and page
    /// queries so PostgreSQL cancels work if `timeout` elapses, and records
    /// which sub-query is running so a client timeout can name the slow phase
    /// (#237).
    pub async fn events_page_by_contract_filtered_with_timeout(
        &self,
        contract_id: &str,
        filters: &EventFilters,
        timeout: Option<Duration>,
        phase: Option<&QueryPhaseTracker>,
    ) -> Result<(i64, Vec<ContractEvent>)> {
        let deadline = timeout.map(|limit| Instant::now() + limit);
        let mut tx = self.pool.begin().await?;
        // Must be the first statement of the transaction.
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;

        if let Some(phase) = phase {
            phase.set(QueryPhase::Count);
        }
        if let Some(deadline) = deadline {
            set_local_statement_timeout(
                &mut tx,
                deadline.saturating_duration_since(Instant::now()),
            )
            .await?;
        }
        let mut count_query = QueryBuilder::<Postgres>::new(
            "SELECT COUNT(*) FROM contract_events e WHERE e.contract_id = ",
        );
        count_query.push_bind(contract_id);
        push_event_filters(&mut count_query, filters);
        let total = count_query
            .build_query_scalar::<i64>()
            .fetch_one(&mut *tx)
            .await
            .map_err(map_query_error)?;

        if let Some(phase) = phase {
            phase.set(QueryPhase::Page);
        }
        if let Some(deadline) = deadline {
            set_local_statement_timeout(
                &mut tx,
                deadline.saturating_duration_since(Instant::now()),
            )
            .await?;
        }
        let mut page_query = QueryBuilder::<Postgres>::new(
            r#"SELECT e.id, e.event_id, e.ledger_seq, e.tx_hash, e.contract_id, e.event_type,
                      e.topics, e.data,
                      CASE
                          WHEN l.hash IS NULL OR l.hash NOT LIKE 'ledger-%' THEN l.timestamp
                          ELSE NULL
                      END AS ledger_closed_at,
                      e.created_at
               FROM contract_events e
               LEFT JOIN ledgers l ON l.sequence = e.ledger_seq
               WHERE e.contract_id = "#,
        );
        page_query.push_bind(contract_id);
        push_event_filters(&mut page_query, filters);
        page_query
            .push(" ORDER BY e.ledger_seq DESC, e.id DESC LIMIT ")
            .push_bind(filters.limit)
            .push(" OFFSET ")
            .push_bind(filters.offset);
        let events = page_query
            .build_query_as::<ContractEvent>()
            .fetch_all(&mut *tx)
            .await
            .map_err(map_query_error)?;

        tx.commit().await?;
        Ok((total, events))
    }

    pub async fn get_latest_ledger(&self) -> Result<Option<i64>> {
        let row: Option<i64> = sqlx::query_scalar("SELECT MAX(sequence) FROM ledgers")
            .fetch_one(&self.pool)
            .await?;
        Ok(row)
    }

    /// Looks up a single event by its unique RPC `event_id`.
    ///
    /// Served directly by the unique B-tree index `idx_contract_events_event_id`
    /// created in `migrations/20261205000000_contract_event_id.sql` (the same
    /// index that enforces `ON CONFLICT (event_id) DO NOTHING` in
    /// [`Self::store_batch`]).
    #[cfg(test)]
    pub async fn get_event_by_id(&self, event_id: &str) -> Result<Option<ContractEvent>> {
        let event = sqlx::query_as::<_, ContractEvent>(
            r#"SELECT e.id, e.event_id, e.ledger_seq, e.tx_hash, e.contract_id, e.event_type,
                      e.topics, e.data,
                      CASE
                          WHEN l.hash IS NULL OR l.hash NOT LIKE 'ledger-%' THEN l.timestamp
                          ELSE NULL
                      END AS ledger_closed_at,
                      e.created_at
               FROM contract_events e
               LEFT JOIN ledgers l ON l.sequence = e.ledger_seq
               WHERE e.event_id = $1"#,
        )
        .bind(event_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(event)
    }

    /// Checks that the database answers.
    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// Time since the listener last saved its checkpoint, which it does after
    /// every successful poll. Measured by the database's clock, which also
    /// wrote the timestamp.
    pub async fn checkpoint_age(&self) -> Result<Option<Duration>> {
        let seconds: Option<f64> = sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM NOW() - updated_at)::float8 FROM sync_state WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(seconds.map(|seconds| Duration::from_secs_f64(seconds.max(0.0))))
    }

    /// Reads the listener checkpoint, if one was ever saved.
    pub async fn load_checkpoint(&self) -> Result<Option<SyncCheckpoint>> {
        let row: Option<(i64, Option<String>)> =
            sqlx::query_as("SELECT last_ledger, cursor FROM sync_state WHERE id = 1")
                .fetch_optional(&self.pool)
                .await?;
        row.map(|(last_ledger, cursor)| {
            Ok(SyncCheckpoint {
                last_ledger: u32::try_from(last_ledger)?,
                cursor,
            })
        })
        .transpose()
    }

    /// Writes a batch of decoded events and their ledger rows in one
    /// transaction. Events already stored (same RPC event id) are skipped, so
    /// replaying a batch is safe. Returns how many events were newly stored.
    pub async fn store_events(&self, events: &[(RawEvent, DecodedEvent)]) -> Result<u64> {
        self.store_batch(events, None).await
    }

    /// Like [`store_events`](Self::store_events), and also saves `checkpoint`
    /// in the same transaction. Either both the events and the new position
    /// are stored or neither is, so a crash can never move the checkpoint past
    /// events that were not written.
    pub async fn store_batch(
        &self,
        events: &[(RawEvent, DecodedEvent)],
        checkpoint: Option<&SyncCheckpoint>,
    ) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let mut stored = 0;

        if !events.is_empty() {
            let mut ledgers = BTreeMap::new();
            let mut event_ids = Vec::with_capacity(events.len());
            let mut ledger_seqs = Vec::with_capacity(events.len());
            let mut tx_hashes = Vec::with_capacity(events.len());
            let mut contract_ids = Vec::with_capacity(events.len());
            let mut event_types = Vec::with_capacity(events.len());
            let mut topics_col = Vec::with_capacity(events.len());
            let mut data_col = Vec::with_capacity(events.len());

            for (raw, decoded) in events {
                let ledger_seq = i64::try_from(raw.ledger_seq)?;
                ledgers
                    .entry(ledger_seq)
                    .or_insert(raw.ledger_closed_at.as_str());

                let (topics, data) = split_topics(&decoded.data);
                event_ids.push(raw.event_id.as_str());
                ledger_seqs.push(ledger_seq);
                tx_hashes.push(raw.tx_hash.as_str());
                contract_ids.push(raw.contract_id.as_str());
                event_types.push(decoded.event_type.as_str());
                topics_col.push(topics);
                data_col.push(Json(data));
            }

            let distinct_seqs: Vec<i64> = ledgers.keys().copied().collect();
            let distinct_timestamps: Vec<&str> = ledgers.into_values().collect();

            // getEvents gives no ledger hash, so it stays NULL.
            sqlx::query(
                r#"INSERT INTO ledgers (sequence, timestamp)
                   SELECT sequence, closed_at::timestamptz
                   FROM UNNEST($1::bigint[], $2::text[]) AS l(sequence, closed_at)
                   ON CONFLICT (sequence) DO NOTHING"#,
            )
            .bind(distinct_seqs)
            .bind(distinct_timestamps)
            .execute(&mut *tx)
            .await?;

            stored = sqlx::query(
                r#"INSERT INTO contract_events
                       (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data)
                   SELECT event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data
                   FROM UNNEST(
                       $1::text[],
                       $2::bigint[],
                       $3::text[],
                       $4::text[],
                       $5::text[],
                       $6::text[],
                       $7::jsonb[]
                   ) AS e(event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data)
                   ON CONFLICT (event_id) DO NOTHING"#,
            )
            .bind(event_ids)
            .bind(ledger_seqs)
            .bind(tx_hashes)
            .bind(contract_ids)
            .bind(event_types)
            .bind(topics_col)
            .bind(data_col)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }

        if let Some(checkpoint) = checkpoint {
            sqlx::query(
                r#"INSERT INTO sync_state (id, last_ledger, cursor, updated_at)
                   VALUES (1, $1, $2, NOW())
                   ON CONFLICT (id) DO UPDATE
                   SET last_ledger = EXCLUDED.last_ledger,
                       cursor = EXCLUDED.cursor,
                       updated_at = NOW()"#,
            )
            .bind(i64::from(checkpoint.last_ledger))
            .bind(&checkpoint.cursor)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(stored)
    }

    /// Up to `limit` `decode_error` rows in `id` order, starting after `after_id`.
    ///
    /// Failed events are stored without topics. A row that has them is a decoded
    /// event whose contract happens to name it `decode_error`.
    pub async fn decode_errors_after(
        &self,
        after_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<DecodeErrorRow>> {
        let rows = sqlx::query_as(
            r#"SELECT id,
                      CASE WHEN jsonb_typeof(data -> 'raw_payload') = 'string'
                           THEN data ->> 'raw_payload' END AS raw_payload
               FROM contract_events
               WHERE event_type = 'decode_error' AND topics IS NULL
                 AND ($1::bigint IS NULL OR id > $1)
               ORDER BY id
               LIMIT $2"#,
        )
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Writes `event_type`, `topics` and `data` of rows that now decode, in one
    /// statement, split the same way as at ingestion. Rows that are no longer
    /// `decode_error` are skipped. Returns how many were updated.
    pub async fn save_redecoded(&self, rows: &[Redecoded]) -> Result<u64> {
        if rows.is_empty() {
            return Ok(0);
        }
        let mut ids = Vec::with_capacity(rows.len());
        let mut event_types = Vec::with_capacity(rows.len());
        let mut topics_col = Vec::with_capacity(rows.len());
        let mut data_col = Vec::with_capacity(rows.len());
        for row in rows {
            let (topics, data) = split_topics(&row.data);
            ids.push(row.id);
            event_types.push(row.event_type.as_str());
            topics_col.push(topics);
            data_col.push(Json(data));
        }

        let updated = sqlx::query(
            r#"UPDATE contract_events AS e
               SET event_type = d.event_type, topics = d.topics, data = d.data
               FROM UNNEST($1::bigint[], $2::text[], $3::text[], $4::jsonb[])
                    AS d(id, event_type, topics, data)
               WHERE e.id = d.id AND e.event_type = 'decode_error'"#,
        )
        .bind(ids)
        .bind(event_types)
        .bind(topics_col)
        .bind(data_col)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(updated)
    }
}

/// The two sub-queries `/events` runs in one snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryPhase {
    Count,
    Page,
}

impl QueryPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            QueryPhase::Count => "count",
            QueryPhase::Page => "page",
        }
    }
}

/// Records the sub-query currently in flight, so a timeout in the handler can
/// report which phase likely caused it (#237).
#[derive(Debug)]
pub struct QueryPhaseTracker(std::sync::Mutex<QueryPhase>);

impl Default for QueryPhaseTracker {
    fn default() -> Self {
        Self(std::sync::Mutex::new(QueryPhase::Count))
    }
}

impl QueryPhaseTracker {
    pub fn set(&self, phase: QueryPhase) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = phase;
    }

    pub fn current(&self) -> QueryPhase {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Splits decoded event data into the `topics` and `data` columns.
///
/// The decoder returns `{topics, value}` for events parsed from an envelope:
/// topics go to the `topics` column as a JSON string and the value to `data`,
/// as documented in docs/event-schema.md.
///
/// Anything else is stored whole in `data` with `topics = NULL`:
///
/// - `decode_error` rows, whose payload contains error metadata rather than
///   event topics, and
/// - decoded bare ScVal XDR payloads (valid XDR without envelope wrapping),
///   which naturally have no topics.
///
/// API consumers must therefore treat `topics: null` as valid and must not
/// assume every row has a topic array. See docs/event-schema.md.
fn split_topics(data: &Value) -> (Option<String>, &Value) {
    match (data.get("topics"), data.get("value")) {
        (Some(topics), Some(value)) => (Some(topics.to_string()), value),
        _ => (None, data),
    }
}

fn push_event_filters(query: &mut QueryBuilder<Postgres>, filters: &EventFilters) {
    if let Some(from_ledger) = filters.from_ledger {
        query.push(" AND e.ledger_seq >= ").push_bind(from_ledger);
    }

    if let Some(to_ledger) = filters.to_ledger {
        query.push(" AND e.ledger_seq <= ").push_bind(to_ledger);
    }

    if let Some(event_type) = filters.event_type.as_deref() {
        query.push(" AND e.event_type = ").push_bind(event_type);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::decoder::XdrDecoder;

    #[test]
    fn split_topics_only_splits_decoded_envelopes() {
        let envelope = serde_json::json!({
            "topics": ["transfer"],
            "value": 25,
        });
        assert_eq!(
            split_topics(&envelope),
            (Some(r#"["transfer"]"#.to_string()), &serde_json::json!(25))
        );

        let decode_error = serde_json::json!({
            "error": "bad xdr",
            "raw_payload": "AA==",
        });
        assert_eq!(split_topics(&decode_error), (None, &decode_error));

        let bare_scval = serde_json::json!({ "value": 25 });
        assert_eq!(split_topics(&bare_scval), (None, &bare_scval));
    }

    fn raw(event_id: &str, ledger_seq: u64, payload: &str) -> RawEvent {
        RawEvent {
            event_id: event_id.to_string(),
            ledger_seq,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            tx_hash: format!("tx-{event_id}"),
            contract_id: "CCONTRACT1".to_string(),
            xdr_payload: payload.to_string(),
        }
    }

    // Database tests are ignored by default. CI runs them against PostgreSQL;
    // locally, set DATABASE_URL and run `cargo test -- --include-ignored`.
    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn storing_a_batch_twice_keeps_one_copy_and_stores_decode_errors(pool: PgPool) {
        // Topic: Symbol("transfer"); value: U32(25).
        let transfer = serde_json::json!({
            "id": "0000000120-0000000001",
            "type": "contract",
            "topic": ["AAAADwAAAAh0cmFuc2Zlcg=="],
            "value": "AAAAAwAAABk=",
        })
        .to_string();
        let decoder = XdrDecoder::new();
        let batch: Vec<(RawEvent, DecodedEvent)> = [
            raw("0000000120-0000000001", 120, &transfer),
            raw("0000000121-0000000001", 121, "not-valid-xdr"),
        ]
        .into_iter()
        .map(|r| {
            let decoded = decoder.decode_non_fatal(&r);
            (r, decoded)
        })
        .collect();

        let repo = EventRepository::new(pool.clone());
        assert_eq!(repo.store_events(&batch).await.unwrap(), 2);
        assert_eq!(repo.store_events(&batch).await.unwrap(), 0);

        let rows: Vec<(String, String, Option<String>, Value)> = sqlx::query_as(
            "SELECT event_id, event_type, topics, data FROM contract_events ORDER BY event_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);

        let (_, event_type, topics, data) = &rows[0];
        assert_eq!(event_type, "transfer");
        assert_eq!(topics.as_deref(), Some(r#"["transfer"]"#));
        assert_eq!(data, &serde_json::json!(25));

        let (_, event_type, topics, data) = &rows[1];
        assert_eq!(event_type, "decode_error");
        assert_eq!(topics, &None);
        assert_eq!(data["raw_payload"], "not-valid-xdr");

        let ledgers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ledgers WHERE hash IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(ledgers, 2);

        // The API reads what ingestion wrote.
        let filters = EventFilters {
            limit: 10,
            ..Default::default()
        };
        let events = repo
            .get_events_by_contract_filtered("CCONTRACT1", &filters)
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(repo.get_latest_ledger().await.unwrap(), Some(121));
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn a_failing_batch_store_leaves_the_old_checkpoint_and_stores_nothing(pool: PgPool) {
        let repo = EventRepository::new(pool.clone());
        let old_checkpoint = SyncCheckpoint {
            last_ledger: 100,
            cursor: Some("cursor-100".to_string()),
        };
        repo.store_batch(&[], Some(&old_checkpoint)).await.unwrap();

        let decoder = XdrDecoder::new();
        let first = raw("0000000101-0000000001", 101, "not-valid-xdr");
        let mut second = raw("0000000102-0000000001", 102, "not-valid-xdr");
        second.ledger_closed_at = "not-a-time".to_string();
        let batch: Vec<(RawEvent, DecodedEvent)> = [first, second]
            .into_iter()
            .map(|raw| {
                let decoded = decoder.decode_non_fatal(&raw);
                (raw, decoded)
            })
            .collect();
        let newer_checkpoint = SyncCheckpoint {
            last_ledger: 102,
            cursor: Some("cursor-102".to_string()),
        };

        assert!(repo
            .store_batch(&batch, Some(&newer_checkpoint))
            .await
            .is_err());
        assert_eq!(repo.load_checkpoint().await.unwrap(), Some(old_checkpoint));

        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contract_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 0);
        let ledgers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ledgers")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(ledgers, 0);
    }

    // ── filter, ordering, and paging tests (#153) ────────────────────────────

    /// Seed helper: insert N events for the given contract across consecutive
    /// ledgers, with alternating event types "transfer" and "mint".
    async fn seed_events(
        pool: &PgPool,
        contract_id: &str,
        start_ledger: u64,
        count: u64,
    ) -> Vec<String> {
        let decoder = XdrDecoder::new();
        // A minimal valid XDR payload: Symbol("transfer") topic + U32(1) value.
        let transfer_payload = serde_json::json!({
            "id": "placeholder",
            "type": "contract",
            "topic": ["AAAADwAAAAh0cmFuc2Zlcg=="],
            "value": "AAAAAwAAAAE=",
        })
        .to_string();
        let mint_payload = serde_json::json!({
            "id": "placeholder",
            "type": "contract",
            "topic": ["AAAADwAAAARtaW50"],
            "value": "AAAAAwAAAAI=",
        })
        .to_string();

        let mut event_ids = Vec::new();
        let repo = EventRepository::new(pool.clone());
        for i in 0..count {
            let ledger = start_ledger + i;
            let event_id = format!("{:019}-{:010}-{}", ledger, 0, contract_id);
            let payload = if i % 2 == 0 {
                &transfer_payload
            } else {
                &mint_payload
            };
            let raw = RawEvent {
                event_id: event_id.clone(),
                ledger_seq: ledger,
                ledger_closed_at: format!("2026-01-{:02}T00:00:00Z", (i % 28) + 1),
                tx_hash: format!("tx-{ledger}"),
                contract_id: contract_id.to_string(),
                xdr_payload: payload.to_string(),
            };
            let decoded = decoder.decode_non_fatal(&raw);
            repo.store_events(&[(raw, decoded)]).await.unwrap();
            event_ids.push(event_id);
        }
        event_ids
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn filter_from_ledger(pool: PgPool) {
        seed_events(&pool, "CFILTER1", 100, 10).await;

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            from_ledger: Some(105),
            limit: 100,
            ..Default::default()
        };
        let events = repo
            .get_events_by_contract_filtered("CFILTER1", &filters)
            .await
            .unwrap();
        assert!(
            events.iter().all(|e| e.ledger_seq >= 105),
            "all returned events must be at or above from_ledger=105"
        );
        assert_eq!(events.len(), 5);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn filter_to_ledger(pool: PgPool) {
        seed_events(&pool, "CFILTER2", 200, 10).await;

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            to_ledger: Some(204),
            limit: 100,
            ..Default::default()
        };
        let events = repo
            .get_events_by_contract_filtered("CFILTER2", &filters)
            .await
            .unwrap();
        assert!(
            events.iter().all(|e| e.ledger_seq <= 204),
            "all returned events must be at or below to_ledger=204"
        );
        assert_eq!(events.len(), 5);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn filter_from_and_to_ledger_combined(pool: PgPool) {
        seed_events(&pool, "CFILTER3", 300, 20).await;

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            from_ledger: Some(305),
            to_ledger: Some(314),
            limit: 100,
            ..Default::default()
        };
        let events = repo
            .get_events_by_contract_filtered("CFILTER3", &filters)
            .await
            .unwrap();
        assert_eq!(events.len(), 10);
        assert!(events
            .iter()
            .all(|e| e.ledger_seq >= 305 && e.ledger_seq <= 314));

        let combined_filters = EventFilters {
            from_ledger: Some(305),
            to_ledger: Some(314),
            event_type: Some("transfer".to_string()),
            limit: 100,
            ..Default::default()
        };
        let combined = repo
            .get_events_by_contract_filtered("CFILTER3", &combined_filters)
            .await
            .unwrap();
        assert_eq!(combined.len(), 5);
        assert!(combined.iter().all(|e| {
            e.ledger_seq >= 305
                && e.ledger_seq <= 314
                && e.event_type.as_deref() == Some("transfer")
        }));
        assert_eq!(
            repo.count_events_by_contract_filtered("CFILTER3", &combined_filters)
                .await
                .unwrap(),
            5
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn filter_by_event_type(pool: PgPool) {
        // 10 events: even ledgers → "transfer", odd → "mint"
        seed_events(&pool, "CFILTER4", 400, 10).await;

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            event_type: Some("transfer".to_string()),
            limit: 100,
            ..Default::default()
        };
        let events = repo
            .get_events_by_contract_filtered("CFILTER4", &filters)
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .all(|e| e.event_type.as_deref() == Some("transfer")),
            "only transfer events should be returned"
        );
        assert_eq!(events.len(), 5);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn results_are_newest_first(pool: PgPool) {
        seed_events(&pool, "CORDER1", 500, 5).await;

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            limit: 100,
            ..Default::default()
        };
        let events = repo
            .get_events_by_contract_filtered("CORDER1", &filters)
            .await
            .unwrap();
        let seqs: Vec<i64> = events.iter().map(|e| e.ledger_seq).collect();
        let mut sorted = seqs.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(seqs, sorted, "events must be returned newest-first");
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn paging_returns_correct_windows(pool: PgPool) {
        seed_events(&pool, "CPAGE1", 600, 10).await;

        let repo = EventRepository::new(pool.clone());

        let page1 = repo
            .get_events_by_contract_filtered(
                "CPAGE1",
                &EventFilters {
                    limit: 4,
                    offset: 0,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let page2 = repo
            .get_events_by_contract_filtered(
                "CPAGE1",
                &EventFilters {
                    limit: 4,
                    offset: 4,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let page3 = repo
            .get_events_by_contract_filtered(
                "CPAGE1",
                &EventFilters {
                    limit: 4,
                    offset: 8,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(page1.len(), 4);
        assert_eq!(page2.len(), 4);
        assert_eq!(page3.len(), 2, "last page should have remaining 2 events");

        // No ID should appear in more than one page.
        let ids1: std::collections::HashSet<i64> = page1.iter().map(|e| e.id).collect();
        let ids2: std::collections::HashSet<i64> = page2.iter().map(|e| e.id).collect();
        let ids3: std::collections::HashSet<i64> = page3.iter().map(|e| e.id).collect();
        assert!(ids1.is_disjoint(&ids2));
        assert!(ids1.is_disjoint(&ids3));
        assert!(ids2.is_disjoint(&ids3));
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn page_past_the_end_returns_empty(pool: PgPool) {
        seed_events(&pool, "CPAGE2", 700, 3).await;

        let repo = EventRepository::new(pool);
        let events = repo
            .get_events_by_contract_filtered(
                "CPAGE2",
                &EventFilters {
                    limit: 10,
                    offset: 100,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(events.is_empty(), "offset past end must return empty vec");
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn count_matches_filtered_results(pool: PgPool) {
        seed_events(&pool, "CCOUNT1", 800, 10).await;

        let repo = EventRepository::new(pool);

        // No filters: count must equal the total seeded.
        let filters_all = EventFilters {
            limit: 100,
            ..Default::default()
        };
        let count_all = repo
            .count_events_by_contract_filtered("CCOUNT1", &filters_all)
            .await
            .unwrap();
        assert_eq!(count_all, 10);

        // Type filter: 5 "transfer" out of 10.
        let filters_type = EventFilters {
            event_type: Some("transfer".to_string()),
            limit: 100,
            ..Default::default()
        };
        let count_type = repo
            .count_events_by_contract_filtered("CCOUNT1", &filters_type)
            .await
            .unwrap();
        let events_type = repo
            .get_events_by_contract_filtered("CCOUNT1", &filters_type)
            .await
            .unwrap();
        assert_eq!(count_type, events_type.len() as i64);
        assert_eq!(count_type, 5);

        // Ledger range: 4 events in ledgers 805 to 808, matching the getter.
        let filters_ledger = EventFilters {
            from_ledger: Some(805),
            to_ledger: Some(808),
            limit: 100,
            ..Default::default()
        };
        let count_ledger = repo
            .count_events_by_contract_filtered("CCOUNT1", &filters_ledger)
            .await
            .unwrap();
        let events_ledger = repo
            .get_events_by_contract_filtered("CCOUNT1", &filters_ledger)
            .await
            .unwrap();
        assert_eq!(count_ledger, events_ledger.len() as i64);
        assert_eq!(count_ledger, 4);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn filters_are_isolated_between_contracts(pool: PgPool) {
        // Events for two different contracts must not bleed across queries.
        seed_events(&pool, "CISOL1", 900, 5).await;
        seed_events(&pool, "CISOL2", 900, 8).await;

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            limit: 100,
            ..Default::default()
        };

        let isol1 = repo
            .get_events_by_contract_filtered("CISOL1", &filters)
            .await
            .unwrap();
        let isol2 = repo
            .get_events_by_contract_filtered("CISOL2", &filters)
            .await
            .unwrap();

        assert_eq!(isol1.len(), 5);
        assert_eq!(isol2.len(), 8);
        assert!(isol1.iter().all(|e| e.contract_id == "CISOL1"));
        assert!(isol2.iter().all(|e| e.contract_id == "CISOL2"));

        // Count must also be isolated.
        let c1 = repo
            .count_events_by_contract_filtered("CISOL1", &filters)
            .await
            .unwrap();
        let c2 = repo
            .count_events_by_contract_filtered("CISOL2", &filters)
            .await
            .unwrap();
        assert_eq!(c1, 5);
        assert_eq!(c2, 8);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn events_page_returns_total_and_page_together(pool: PgPool) {
        seed_events(&pool, "CPAGE1", 950, 7).await;
        seed_events(&pool, "CPAGE2", 950, 3).await;

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            limit: 5,
            offset: 5,
            ..Default::default()
        };

        let (total, events) = repo
            .events_page_by_contract_filtered("CPAGE1", &filters)
            .await
            .unwrap();

        // Total counts every match; the page holds only the remainder.
        assert_eq!(total, 7);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.contract_id == "CPAGE1"));

        let expected = repo
            .get_events_by_contract_filtered("CPAGE1", &filters)
            .await
            .unwrap();
        assert_eq!(
            events.iter().map(|e| e.id).collect::<Vec<_>>(),
            expected.iter().map(|e| e.id).collect::<Vec<_>>()
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn events_include_rpc_event_id_and_ledger_close_time(pool: PgPool) {
        let event_ids = seed_events(&pool, "CMETA1", 400, 2).await;
        // A pre-migration placeholder ledger attached to an event must report
        // no ledger close time because its timestamp is not the real one.
        sqlx::query(
            "INSERT INTO ledgers (sequence, hash, timestamp)
             VALUES (999, 'ledger-999', '2026-02-02T03:04:05Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contract_events
                 (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data)
             VALUES ('legacy-999', 999, 'tx-999', 'CMETA1', 'transfer', NULL, '{}'::jsonb)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let repo = EventRepository::new(pool);
        let filters = EventFilters {
            limit: 10,
            ..Default::default()
        };
        let (_, events) = repo
            .events_page_by_contract_filtered("CMETA1", &filters)
            .await
            .unwrap();
        assert_eq!(events.len(), 3);

        let legacy = events
            .iter()
            .find(|event| event.event_id.as_deref() == Some("legacy-999"))
            .expect("legacy event is returned");
        assert_eq!(legacy.ledger_closed_at, None);

        for event in events
            .iter()
            .filter(|event| event.event_id.as_deref() != Some("legacy-999"))
        {
            let event_id = event.event_id.as_deref().expect("RPC event id is returned");
            assert!(event_ids.iter().any(|id| id == event_id), "{event_id}");
            assert!(event.ledger_closed_at.is_some(), "{event_id}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn get_event_by_id_uses_event_id_lookup(pool: PgPool) {
        let event_ids = seed_events(&pool, "CLOOKUP", 500, 2).await;
        let repo = EventRepository::new(pool);
        let event = repo
            .get_event_by_id(&event_ids[0])
            .await
            .unwrap()
            .expect("event exists");
        assert_eq!(event.event_id.as_deref(), Some(event_ids[0].as_str()));
        assert_eq!(event.contract_id, "CLOOKUP");
        assert!(repo.get_event_by_id("missing").await.unwrap().is_none());
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn checkpoint_age_is_the_time_since_the_last_save(pool: PgPool) {
        let repo = EventRepository::new(pool.clone());
        repo.ping().await.unwrap();
        assert_eq!(repo.checkpoint_age().await.unwrap(), None);

        let checkpoint = SyncCheckpoint {
            last_ledger: 120,
            cursor: None,
        };
        repo.store_batch(&[], Some(&checkpoint)).await.unwrap();
        let age = repo.checkpoint_age().await.unwrap().unwrap();
        assert!(age < Duration::from_secs(60), "{age:?}");

        sqlx::query("UPDATE sync_state SET updated_at = NOW() - INTERVAL '10 minutes'")
            .execute(&pool)
            .await
            .unwrap();
        let age = repo.checkpoint_age().await.unwrap().unwrap();
        assert!(age >= Duration::from_secs(600), "{age:?}");
    }

    /// `created_at` stays `TIMESTAMPTZ`, and its JSON text stays what the API
    /// returned when the rows were read with chrono.
    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn created_at_is_timestamptz_and_serializes_as_before(pool: PgPool) {
        sqlx::query("INSERT INTO ledgers (sequence, timestamp) VALUES (1, NOW())")
            .execute(&pool)
            .await
            .unwrap();
        let cases = [
            ("2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z"),
            ("2026-01-01T00:00:00.5Z", "2026-01-01T00:00:00.500Z"),
            (
                "2026-01-01T05:30:00.1234+05:30",
                "2026-01-01T00:00:00.123400Z",
            ),
            ("2026-01-01T00:00:00.000001Z", "2026-01-01T00:00:00.000001Z"),
        ];
        for (created_at, _) in cases {
            sqlx::query(
                "INSERT INTO contract_events (event_id, ledger_seq, tx_hash, contract_id, created_at)
                 VALUES ($1, 1, 'tx', 'CTIME', $1::timestamptz)",
            )
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }

        let column_types: Vec<String> = sqlx::query_scalar(
            "SELECT data_type FROM information_schema.columns
             WHERE table_schema = 'public'
               AND (table_name, column_name) IN
                   (('contract_events', 'created_at'), ('ledgers', 'timestamp'))",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(column_types, ["timestamp with time zone"; 2]);

        let filters = EventFilters {
            limit: 10,
            ..Default::default()
        };
        let events = EventRepository::new(pool)
            .get_events_by_contract_filtered("CTIME", &filters)
            .await
            .unwrap();
        let returned: Vec<Value> = events
            .iter()
            .rev() // newest first, so reversed is insertion order
            .map(|event| serde_json::to_value(event).unwrap()["created_at"].clone())
            .collect();
        assert_eq!(returned, cases.map(|(_, expected)| expected));
    }

    #[test]
    fn statement_timeout_ms_rejects_zero_and_clamps_submillisecond() {
        assert_eq!(statement_timeout_ms(Duration::ZERO), Err(QueryTimeoutError));
        assert_eq!(
            statement_timeout_ms(Duration::from_micros(250)),
            Ok("1".to_string())
        );
        assert_eq!(
            statement_timeout_ms(Duration::from_millis(2500)),
            Ok("2500".to_string())
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn set_local_statement_timeout_cancels_slow_query(pool: PgPool) {
        let mut tx = pool.begin().await.unwrap();
        set_local_statement_timeout(&mut tx, Duration::from_millis(25))
            .await
            .unwrap();
        let err = sqlx::query("SELECT pg_sleep(1)")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        let mapped = map_query_error(err);
        assert!(
            mapped.downcast_ref::<QueryTimeoutError>().is_some(),
            "expected QueryTimeoutError, got {mapped:?}"
        );
    }

    async fn flush_pg_stats(pool: &PgPool) {
        // PostgreSQL 15+ exposes `pg_stat_force_next_flush()` so backend stats
        // become immediately visible in `pg_stat_user_indexes`. Ignore errors
        // on older PostgreSQL versions where the stats collector updates
        // asynchronously.
        let _ = sqlx::query("SELECT pg_stat_force_next_flush()")
            .execute(pool)
            .await;
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn composite_index_is_preferred_and_tracked_in_pg_stat_user_indexes(pool: PgPool) {
        // Seed enough events across multiple contracts so the planner has
        // realistic selectivity and chooses the composite index over a seq scan.
        let mut ledgers = Vec::with_capacity(400);
        for seq in 10_000..10_400_i64 {
            ledgers.push(seq);
        }
        sqlx::query(
            "INSERT INTO ledgers (sequence, timestamp)
             SELECT seq, TIMESTAMPTZ '2026-01-01T00:00:00Z' + (seq - 10000) * INTERVAL '5 seconds'
             FROM UNNEST($1::bigint[]) AS seq",
        )
        .bind(&ledgers)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO contract_events
                 (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data)
             SELECT lpad(n::text, 19, '0') || '-0000000000',
                    10000 + (n % 400),
                    'tx-' || n,
                    'CIDX' || lpad((n % 20)::text, 2, '0'),
                    'transfer',
                    '[\"transfer\"]',
                    jsonb_build_object('n', n)
             FROM generate_series(1, 2000) AS n",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("ANALYZE contract_events, ledgers")
            .execute(&pool)
            .await
            .unwrap();

        let target_contract = "CIDX07";
        let plan_lines: Vec<String> = sqlx::query_scalar(
            "EXPLAIN (FORMAT TEXT)
             SELECT e.id, e.event_id, e.ledger_seq, e.tx_hash, e.contract_id, e.event_type,
                    e.topics, e.data, l.timestamp AS ledger_closed_at, e.created_at
             FROM contract_events e
             LEFT JOIN ledgers l ON l.sequence = e.ledger_seq
             WHERE e.contract_id = $1
             ORDER BY e.ledger_seq DESC, e.id DESC
             LIMIT 10 OFFSET 0",
        )
        .bind(target_contract)
        .fetch_all(&pool)
        .await
        .unwrap();
        let plan = plan_lines.join("\n");
        assert!(
            plan.contains(COMPOSITE_INDEX_NAME),
            "expected planner to use {COMPOSITE_INDEX_NAME}, got:\n{plan}"
        );
        assert!(
            !plan.contains("Sort Key:"),
            "expected composite index scan without in-memory sort, got:\n{plan}"
        );

        let repo = EventRepository::new(pool.clone());
        let (total, page) = repo
            .events_page_by_contract_filtered(
                target_contract,
                &EventFilters {
                    limit: 10,
                    offset: 0,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(total, 100);
        assert_eq!(page.len(), 10);

        let mut used = false;
        for _ in 0..20 {
            flush_pg_stats(&pool).await;
            if check_composite_index_usage(&pool).await.unwrap() {
                used = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            used,
            "expected pg_stat_user_indexes to report idx_scan > 0 for {COMPOSITE_INDEX_NAME}"
        );

        let stats = composite_index_usage_stats(&pool)
            .await
            .unwrap()
            .expect("composite index stats row must exist");
        assert_eq!(stats.indexrelname, COMPOSITE_INDEX_NAME);
        assert!(stats.idx_scan >= 1, "{stats:?}");
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn event_id_unique_index_exists_and_serves_single_event_lookups(pool: PgPool) {
        // Confirm the unique index from migration 20261205000000_contract_event_id.sql
        // exists in pg_indexes on `contract_events(event_id)`.
        let index_def: Option<String> = sqlx::query_scalar(
            "SELECT indexdef
             FROM pg_indexes
             WHERE schemaname = 'public'
               AND tablename = 'contract_events'
               AND indexname = 'idx_contract_events_event_id'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        let index_def = index_def.expect("idx_contract_events_event_id must exist in pg_indexes");
        assert!(
            index_def.contains("UNIQUE INDEX") && index_def.contains("(event_id)"),
            "unexpected index definition: {index_def}"
        );

        // Seed enough events and ANALYZE so the planner prefers an index scan.
        sqlx::query(
            "INSERT INTO ledgers (sequence, timestamp)
             SELECT seq, TIMESTAMPTZ '2026-01-01T00:00:00Z' + seq * INTERVAL '5 seconds'
             FROM generate_series(1, 500) AS seq",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contract_events
                 (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data)
             SELECT lpad(n::text, 19, '0') || '-0000000000',
                    ((n - 1) % 500) + 1,
                    'tx-' || n,
                    'CEVENTID',
                    'transfer',
                    '[\"transfer\"]',
                    jsonb_build_object('amount', n)
             FROM generate_series(1, 1000) AS n",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("ANALYZE contract_events, ledgers")
            .execute(&pool)
            .await
            .unwrap();

        let target_event_id = "0000000000000000420-0000000000";

        // Confirm EXPLAIN ANALYZE uses `idx_contract_events_event_id`.
        let plan_lines: Vec<String> = sqlx::query_scalar(
            "EXPLAIN (ANALYZE, FORMAT TEXT)
             SELECT e.id, e.event_id, e.ledger_seq, e.tx_hash, e.contract_id, e.event_type,
                    e.topics, e.data,
                    CASE
                        WHEN l.hash IS NULL OR l.hash NOT LIKE 'ledger-%' THEN l.timestamp
                        ELSE NULL
                    END AS ledger_closed_at,
                    e.created_at
             FROM contract_events e
             LEFT JOIN ledgers l ON l.sequence = e.ledger_seq
             WHERE e.event_id = $1",
        )
        .bind(target_event_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        let plan = plan_lines.join("\n");
        assert!(
            plan.contains("idx_contract_events_event_id"),
            "expected EXPLAIN ANALYZE to use idx_contract_events_event_id, got:\n{plan}"
        );

        let repo = EventRepository::new(pool);
        let found = repo
            .get_event_by_id(target_event_id)
            .await
            .unwrap()
            .expect("target event must be found by event_id");
        assert_eq!(found.event_id.as_deref(), Some(target_event_id));
        assert_eq!(found.contract_id, "CEVENTID");
        assert_eq!(found.tx_hash, "tx-420");
        assert_eq!(found.event_type.as_deref(), Some("transfer"));
        assert_eq!(found.data, Some(serde_json::json!({ "amount": 420 })));
        assert!(found.ledger_closed_at.is_some());

        let missing = repo
            .get_event_by_id("9999999999999999999-0000000000")
            .await
            .unwrap();
        assert!(missing.is_none());
    }
}
