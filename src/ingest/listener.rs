use crate::config::Config;
use crate::ingest::decoder::XdrDecoder;
use crate::metrics::METRICS;
use crate::storage::{EventRepository, SyncCheckpoint};
use crate::types::{DecodedEvent, RawEvent};
use anyhow::Result;
use async_trait::async_trait;
use futures_util::future::try_join_all;
use sqlx::PgPool;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use stellar_rpc_client::{Client, Event, EventStart, EventType, GetEventsResponse};
use tokio::time::{sleep, Instant};
use tracing::{info, warn};

const DEFAULT_POLL_INTERVAL_MS: u64 = 5_000;
const DEFAULT_BASE_BACKOFF_MS: u64 = 1_000;
const DEFAULT_MAX_BACKOFF_MS: u64 = 30_000;
const DEFAULT_BATCH_LIMIT: usize = 100;

/// Classifies a `poll_once` failure by whether it originated from the Soroban
/// RPC or from PostgreSQL storage so `run` can log and back off per source.
#[derive(Debug)]
pub enum PollError {
    Rpc(anyhow::Error),
    Storage(anyhow::Error),
}

impl PollError {
    pub fn source_name(&self) -> &'static str {
        match self {
            Self::Rpc(_) => "RPC",
            Self::Storage(_) => "storage",
        }
    }
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(err) => write!(f, "RPC error: {err:#}"),
            Self::Storage(err) => write!(f, "storage error: {err:#}"),
        }
    }
}

impl std::error::Error for PollError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Rpc(err) | Self::Storage(err) => Some(err.as_ref()),
        }
    }
}

#[derive(Debug, Default)]
struct FailureCounters {
    rpc: u32,
    storage: u32,
}

impl FailureCounters {
    fn reset(&mut self) {
        self.rpc = 0;
        self.storage = 0;
    }

    fn record(&mut self, err: &PollError) -> u32 {
        match err {
            PollError::Rpc(_) => {
                self.rpc = self.rpc.saturating_add(1);
                self.rpc
            }
            PollError::Storage(_) => {
                self.storage = self.storage.saturating_add(1);
                self.storage
            }
        }
    }
}

/// The ledgers a Soroban RPC currently serves events for, inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionWindow {
    pub oldest: u32,
    pub latest: u32,
}

/// The two RPC calls the listener makes. A trait so tests can stand in for the
/// RPC; [`Client`] is the real implementation.
#[async_trait]
pub trait EventSource: Send + Sync {
    /// The oldest and latest ledgers the RPC serves events for (`getHealth`).
    async fn retention_window(&self) -> Result<RetentionWindow>;

    /// One `getEvents` page of contract events for `contract_ids`.
    async fn events(
        &self,
        start: EventStart,
        contract_ids: &[String],
        limit: usize,
    ) -> Result<GetEventsResponse>;
}

#[async_trait]
impl EventSource for Client {
    async fn retention_window(&self) -> Result<RetentionWindow> {
        let health = self.get_health().await?;
        Ok(RetentionWindow {
            oldest: health.oldest_ledger,
            latest: health.latest_ledger,
        })
    }

    async fn events(
        &self,
        start: EventStart,
        contract_ids: &[String],
        limit: usize,
    ) -> Result<GetEventsResponse> {
        Ok(self
            .get_events(
                start,
                Some(EventType::Contract),
                contract_ids,
                &[],
                Some(limit),
            )
            .await?)
    }
}

/// Where a `getEvents` request starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartPosition {
    /// Continue right after the position a previous page ended at.
    Cursor(String),
    /// Start at this ledger, inclusive. Only used when there is no usable cursor.
    Ledger(u32),
}

impl From<StartPosition> for EventStart {
    fn from(position: StartPosition) -> Self {
        match position {
            StartPosition::Cursor(cursor) => EventStart::Cursor(cursor),
            StartPosition::Ledger(ledger) => EventStart::Ledger(ledger),
        }
    }
}

/// Ledgers that fell out of the RPC retention window before they were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkippedLedgers {
    pub from: u32,
    pub to: u32,
}

/// Picks where to start reading after a (re)start, from the saved checkpoint
/// and the ledgers the RPC still serves.
///
/// - With a cursor whose ledger is still inside the window, continue from the
///   cursor, so a ledger that was only partly read is neither skipped nor read
///   twice.
/// - Without a usable cursor, start at the checkpoint ledger itself rather than
///   the one after it. It may have been read only partly, and events already
///   stored are skipped on insert.
/// - Without a checkpoint, start at the latest ledger.
///
/// A ledger start is always clamped to `[oldest, latest]`; `getEvents` rejects
/// anything outside it. When the checkpoint is older than `oldest`, the
/// ledgers that can no longer be read are returned so the caller can report
/// them.
pub fn resolve_start(
    checkpoint: Option<&SyncCheckpoint>,
    window: RetentionWindow,
) -> (StartPosition, Option<SkippedLedgers>) {
    let Some(checkpoint) = checkpoint else {
        return (StartPosition::Ledger(window.latest), None);
    };

    if let Some(cursor) = &checkpoint.cursor {
        let reached = cursor_ledger(cursor).unwrap_or(checkpoint.last_ledger);
        if (window.oldest..=window.latest).contains(&reached) {
            return (StartPosition::Cursor(cursor.clone()), None);
        }
    }

    let wanted = checkpoint.last_ledger;
    let start = wanted.clamp(window.oldest, window.latest.max(window.oldest));
    let skipped = (wanted < window.oldest).then(|| SkippedLedgers {
        from: wanted,
        to: window.oldest - 1,
    });
    (StartPosition::Ledger(start), skipped)
}

/// The ledger a `getEvents` cursor points into, if it has the format the
/// Soroban RPC uses: `<TOID>-<event index>`, where the TOID's upper 32 bits are
/// the ledger sequence. The format is not a documented guarantee, so callers
/// treat `None` as "unknown" and fall back to other information.
pub fn cursor_ledger(cursor: &str) -> Option<u32> {
    let toid: u64 = cursor.split_once('-')?.0.parse().ok()?;
    u32::try_from(toid >> 32).ok()
}

/// What one poll read.
#[derive(Debug, Default)]
pub struct PollOutcome {
    /// Events from the watched contracts, in RPC order.
    pub events: Vec<RawEvent>,
    /// The page hit the batch limit, so more events are probably waiting and
    /// the next poll should not wait for the poll interval.
    pub page_full: bool,
}

/// The listener's position between polls.
#[derive(Debug, Default)]
pub struct ListenerState {
    checkpoint: Option<SyncCheckpoint>,
    loaded: bool,
    /// Set when the next request may page with the in-memory cursor. Cleared
    /// after a failed poll so the position is checked against the RPC
    /// retention window again before it is reused.
    cursor_trusted: bool,
}

impl ListenerState {
    #[cfg(test)]
    pub fn checkpoint(&self) -> Option<&SyncCheckpoint> {
        self.checkpoint.as_ref()
    }

    /// Call after a failed poll.
    pub fn distrust_cursor(&mut self) {
        self.cursor_trusted = false;
    }
}

/// Whether the listener is running in this process, shared with `/health`.
#[derive(Debug, Clone, Default)]
pub struct ListenerStatus {
    started_at: Arc<Mutex<Option<Instant>>>,
}

impl ListenerStatus {
    /// How long the listener has been running, or `None` when it is not.
    pub fn running_for(&self) -> Option<Duration> {
        self.started_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|started_at| started_at.elapsed())
    }

    /// Reports the listener as running until the returned guard is dropped,
    /// however the listener ends.
    pub fn mark_running(&self) -> RunningGuard {
        self.set(Some(Instant::now()));
        RunningGuard(self.clone())
    }

    fn set(&self, started_at: Option<Instant>) {
        *self
            .started_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = started_at;
    }
}

#[must_use = "the listener is reported as stopped once the guard is dropped"]
pub struct RunningGuard(ListenerStatus);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.set(None);
    }
}

pub struct EventListener {
    config: Config,
    status: ListenerStatus,
    pool: Option<PgPool>,
    poll_interval: Duration,
    base_backoff_ms: u64,
    max_backoff_ms: u64,
    batch_limit: usize,
}

impl EventListener {
    pub fn new(config: Config) -> Self {
        let poll_interval_ms = if config.poll_interval_ms == 0 {
            DEFAULT_POLL_INTERVAL_MS
        } else {
            config.poll_interval_ms
        };
        let batch_limit = if config.rpc_batch_limit == 0 {
            DEFAULT_BATCH_LIMIT
        } else {
            config.rpc_batch_limit
        };
        Self {
            config,
            status: ListenerStatus::default(),
            pool: None,
            poll_interval: Duration::from_millis(poll_interval_ms),
            base_backoff_ms: DEFAULT_BASE_BACKOFF_MS,
            max_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
            batch_limit,
        }
    }

    pub fn with_pool(mut self, pool: PgPool) -> Self {
        self.pool = Some(pool);
        self
    }

    /// Reports whether the listener is running through `status`.
    pub fn with_status(mut self, status: ListenerStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn with_batch_limit(mut self, batch_limit: usize) -> Self {
        self.batch_limit = batch_limit.max(1);
        self
    }

    pub fn backoff_duration(&self, attempt: u32) -> Duration {
        compute_backoff(attempt, self.base_backoff_ms, self.max_backoff_ms)
    }

    pub async fn load_checkpoint(&self) -> Result<Option<SyncCheckpoint>> {
        let Some(pool) = &self.pool else {
            return Ok(None);
        };
        EventRepository::new(pool.clone()).load_checkpoint().await
    }

    pub fn filter_watched_events(&self, events: Vec<Event>) -> Vec<RawEvent> {
        let mut matched = Vec::new();
        for ev in events {
            if !self
                .config
                .contract_ids
                .iter()
                .any(|cid| cid == &ev.contract_id)
            {
                continue;
            }
            let tx_hash = ev.tx_hash.clone().unwrap_or_else(|| ev.id.clone());
            let payload_json = serde_json::json!({
                "id": ev.id,
                "type": ev.event_type,
                "topic": ev.topic,
                "value": ev.value,
            });
            let xdr_payload = payload_json.to_string();

            tracing::debug!(
                ledger = ev.ledger,
                contract_id = %ev.contract_id,
                tx_hash = %tx_hash,
                event_id = %ev.id,
                "Ingested Soroban contract event"
            );

            matched.push(RawEvent {
                event_id: ev.id,
                ledger_seq: u64::from(ev.ledger),
                ledger_closed_at: ev.ledger_closed_at,
                tx_hash,
                contract_id: ev.contract_id,
                xdr_payload,
            });
        }
        matched
    }

    /// Reads one `getEvents` page and stores it together with the new
    /// checkpoint.
    ///
    /// The first request after a (re)start begins at the position chosen by
    /// [`resolve_start`]. Every later request pages with the cursor the
    /// previous response returned, so a ledger with more events than the
    /// batch limit is read completely and a poll that finds nothing cannot
    /// push the start past the latest ledger.
    pub async fn poll_once<S: EventSource + ?Sized>(
        &self,
        source: &S,
        state: &mut ListenerState,
    ) -> std::result::Result<PollOutcome, PollError> {
        if !state.loaded {
            state.checkpoint = self.load_checkpoint().await.map_err(PollError::Storage)?;
            state.loaded = true;
        }

        let trusted_cursor = state
            .checkpoint
            .as_ref()
            .and_then(|cp| cp.cursor.clone())
            .filter(|_| state.cursor_trusted);
        let start = match trusted_cursor {
            Some(cursor) => StartPosition::Cursor(cursor),
            None => {
                let window = source
                    .retention_window()
                    .await
                    .inspect_err(|_| METRICS.rpc_error())
                    .map_err(PollError::Rpc)?;
                let (start, skipped) = resolve_start(state.checkpoint.as_ref(), window);
                if let Some(skipped) = skipped {
                    warn!(
                        skipped_from = skipped.from,
                        skipped_to = skipped.to,
                        oldest_ledger = window.oldest,
                        "Checkpoint is older than the RPC retention window; events in ledgers \
                         {}..={} can no longer be read from this RPC and were skipped. \
                         Resuming from ledger {}",
                        skipped.from,
                        skipped.to,
                        window.oldest
                    );
                }
                start
            }
        };

        let chunk_requests = self.config.contract_ids.chunks(5).map(|contract_ids| {
            source.events(start.clone().into(), contract_ids, self.batch_limit)
        });
        let responses = try_join_all(chunk_requests)
            .await
            .inspect_err(|_| METRICS.rpc_error())
            .map_err(PollError::Rpc)?;

        let latest_ledger = responses
            .iter()
            .map(|response| response.latest_ledger)
            .max()
            .ok_or_else(|| anyhow::anyhow!("no contract ID filters configured for getEvents"))
            .map_err(PollError::Rpc)?;
        METRICS.set_rpc_latest_ledger(u64::from(latest_ledger));

        // All filters use the same starting cursor; merge their ordered results
        // before advancing the shared checkpoint.
        let mut events: Vec<Event> = responses
            .iter()
            .flat_map(|response| response.events.iter().cloned())
            .collect();
        events.sort_by(|a, b| a.id.cmp(&b.id));
        events.dedup_by(|a, b| a.id == b.id);
        let page_full = events.len() >= self.batch_limit
            || responses
                .iter()
                .any(|response| response.events.len() >= self.batch_limit);
        events.truncate(self.batch_limit);

        let cursor = if page_full {
            events
                .last()
                .map(|event| event.id.clone())
                .ok_or_else(|| anyhow::anyhow!("full getEvents page contained no events"))
                .map_err(PollError::Rpc)?
        } else {
            responses
                .iter()
                .map(|response| response.cursor.as_str())
                .max()
                .ok_or_else(|| anyhow::anyhow!("getEvents returned no contract responses"))
                .map_err(PollError::Rpc)?
                .to_string()
        };
        let highest_event_ledger = events.iter().map(|e| e.ledger).max();
        // The ledger the new cursor points into. On a full page that is the
        // last event's ledger, which may be only partly read; otherwise the
        // RPC has scanned up to it.
        let reached = cursor_ledger(&cursor).or(if page_full {
            highest_event_ledger
        } else {
            Some(latest_ledger)
        });
        let previous = state.checkpoint.as_ref().map(|cp| cp.last_ledger);
        let start_ledger = match start {
            StartPosition::Ledger(ledger) => Some(ledger),
            StartPosition::Cursor(_) => None,
        };
        let last_ledger = [previous, reached, highest_event_ledger, start_ledger]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(latest_ledger);
        let checkpoint = SyncCheckpoint {
            last_ledger,
            cursor: Some(cursor),
        };

        let raw_events = self.filter_watched_events(events);
        // The batch and the new checkpoint are written in one transaction. If
        // it fails, the checkpoint stays where it was and the page is fetched
        // again; events already stored are skipped.
        self.store_batch(&raw_events, &checkpoint)
            .await
            .map_err(PollError::Storage)?;
        METRICS.set_indexed_ledger(u64::from(checkpoint.last_ledger));
        state.checkpoint = Some(checkpoint);
        state.cursor_trusted = true;

        Ok(PollOutcome {
            events: raw_events,
            page_full,
        })
    }

    /// Decodes a batch and writes it to PostgreSQL with the checkpoint. Events
    /// that fail to decode are stored as `decode_error` rows rather than
    /// stopping ingestion.
    async fn store_batch(
        &self,
        raw_events: &[RawEvent],
        checkpoint: &SyncCheckpoint,
    ) -> Result<()> {
        let Some(pool) = &self.pool else {
            return Ok(());
        };
        let decoder = XdrDecoder::new();
        let batch: Vec<(RawEvent, DecodedEvent)> = raw_events
            .iter()
            .map(|raw| (raw.clone(), decoder.decode_non_fatal(raw)))
            .collect();
        let stored = EventRepository::new(pool.clone())
            .store_batch(&batch, Some(checkpoint))
            .await?;
        METRICS.add_events_ingested(stored);
        if !batch.is_empty() {
            info!(received = batch.len(), stored, "Stored contract events");
        }
        Ok(())
    }

    /// Polls until `shutdown` completes. Shutdown also interrupts the wait
    /// between polls and the retry backoff.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) -> Result<()> {
        info!(
            rpc_host = %crate::config::url_host(&self.config.soroban_rpc_url),
            contracts = ?self.config.contract_ids,
            "EventListener starting for contracts"
        );

        let client = Client::new(&self.config.soroban_rpc_url)?;
        let _running = self.status.mark_running();
        let mut state = ListenerState::default();
        let mut failures = FailureCounters::default();
        tokio::pin!(shutdown);

        loop {
            let delay = tokio::select! {
                _ = &mut shutdown => break,
                poll_res = self.poll_once(&client, &mut state) => match poll_res {
                    Ok(outcome) => {
                        failures.reset();
                        if !outcome.events.is_empty() {
                            info!(count = outcome.events.len(), "Processed batch of contract events");
                        }
                        // A full page means the RPC has more right now: read it
                        // without waiting for the poll interval.
                        if outcome.page_full {
                            Duration::ZERO
                        } else {
                            self.poll_interval
                        }
                    }
                    Err(err) => {
                        if matches!(err, PollError::Rpc(_)) {
                            // Check the position against the retention window
                            // again before reusing it: if the listener could not
                            // reach the RPC for longer than the window, the cursor
                            // is no longer accepted.
                            state.distrust_cursor();
                        }
                        let attempt = failures.record(&err);
                        let delay = self.backoff_duration(attempt);
                        warn!(
                            source = err.source_name(),
                            attempt,
                            backoff_ms = delay.as_millis() as u64,
                            error = %err,
                            "Poll failed; retrying after backoff"
                        );
                        delay
                    }
                },
            };

            tokio::select! {
                _ = &mut shutdown => break,
                _ = sleep(delay) => {}
            }
        }

        info!("EventListener stopped");
        Ok(())
    }
}

pub fn compute_backoff(attempt: u32, base_ms: u64, max_ms: u64) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
    let factor = 1_u64.checked_shl(shift).unwrap_or(u64::MAX);
    let delay_ms = base_ms.saturating_mul(factor).min(max_ms);
    Duration::from_millis(delay_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTRACT: &str = "CCONTRACT1";

    /// Event id in the format the Soroban RPC uses: `<TOID>-<event index>`.
    fn event_id(ledger: u32, tx: u64, index: u32) -> String {
        format!(
            "{:019}-{:010}",
            (u64::from(ledger) << 32) | (tx << 12),
            index
        )
    }

    fn event(ledger: u32, tx: u64, index: u32) -> Event {
        event_for_contract(ledger, tx, index, CONTRACT)
    }

    fn event_for_contract(ledger: u32, tx: u64, index: u32, contract_id: &str) -> Event {
        Event {
            event_type: "contract".to_string(),
            ledger,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            contract_id: contract_id.to_string(),
            id: event_id(ledger, tx, index),
            operation_index: Some(0),
            transaction_index: Some(0),
            tx_hash: Some(format!("tx-{ledger}-{tx}")),
            #[allow(deprecated)]
            is_successful_contract_call: Some(true),
            topic: vec!["AAAADwAAAAh0cmFuc2Zlcg==".to_string()],
            value: "AAAAAwAAABk=".to_string(),
        }
    }

    /// `count` events in one ledger, one per transaction.
    fn ledger_events(ledger: u32, count: u64) -> Vec<Event> {
        (1..=count).map(|tx| event(ledger, tx, 0)).collect()
    }

    /// A stand-in for `getEvents` and `getHealth` that follows the Soroban RPC
    /// rules the listener depends on: `startLedger` must be inside
    /// `[oldest, latest]`, a cursor continues strictly after itself, a full
    /// page's cursor is its last event's id, and any other page's cursor points
    /// at the end of the latest ledger.
    struct MockRpc {
        events: Mutex<Vec<Event>>,
        window: Mutex<RetentionWindow>,
        requests: Mutex<Vec<StartPosition>>,
        contract_id_requests: Mutex<Vec<Vec<String>>>,
    }

    impl MockRpc {
        fn new(oldest: u32, latest: u32, mut events: Vec<Event>) -> Self {
            events.sort_by(|a, b| a.id.cmp(&b.id));
            Self {
                events: Mutex::new(events),
                window: Mutex::new(RetentionWindow { oldest, latest }),
                requests: Mutex::new(Vec::new()),
                contract_id_requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<StartPosition> {
            self.requests.lock().unwrap().clone()
        }

        fn contract_id_requests(&self) -> Vec<Vec<String>> {
            self.contract_id_requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl EventSource for MockRpc {
        async fn retention_window(&self) -> Result<RetentionWindow> {
            Ok(*self.window.lock().unwrap())
        }

        async fn events(
            &self,
            start: EventStart,
            contract_ids: &[String],
            limit: usize,
        ) -> Result<GetEventsResponse> {
            let window = *self.window.lock().unwrap();
            let all = self.events.lock().unwrap().clone();
            self.contract_id_requests
                .lock()
                .unwrap()
                .push(contract_ids.to_vec());
            let requested_contracts: std::collections::HashSet<&str> =
                contract_ids.iter().map(String::as_str).collect();
            let after: Vec<Event> = match &start {
                EventStart::Ledger(ledger) => {
                    self.requests
                        .lock()
                        .unwrap()
                        .push(StartPosition::Ledger(*ledger));
                    if !(window.oldest..=window.latest).contains(ledger) {
                        anyhow::bail!(
                            "startLedger must be within the ledger range: {} - {}",
                            window.oldest,
                            window.latest
                        );
                    }
                    all.into_iter()
                        .filter(|e| {
                            e.ledger >= *ledger
                                && requested_contracts.contains(e.contract_id.as_str())
                        })
                        .collect()
                }
                EventStart::Cursor(cursor) => {
                    self.requests
                        .lock()
                        .unwrap()
                        .push(StartPosition::Cursor(cursor.clone()));
                    all.into_iter()
                        .filter(|e| {
                            &e.id > cursor && requested_contracts.contains(e.contract_id.as_str())
                        })
                        .collect()
                }
                EventStart::LedgerRange(_) => unreachable!("the listener never sends a range"),
            };
            let page: Vec<Event> = after
                .into_iter()
                .filter(|e| e.ledger <= window.latest)
                .take(limit)
                .collect();
            let cursor = if page.len() == limit {
                page.last().unwrap().id.clone()
            } else {
                format!(
                    "{:019}-{:010}",
                    (u64::from(window.latest) << 32) | 0xFFFF_FFFF,
                    i32::MAX
                )
            };
            Ok(GetEventsResponse {
                events: page,
                latest_ledger: window.latest,
                latest_ledger_close_time: "0".to_string(),
                oldest_ledger: window.oldest,
                oldest_ledger_close_time: "0".to_string(),
                cursor,
            })
        }
    }

    fn checkpoint(last_ledger: u32, cursor: Option<&str>) -> SyncCheckpoint {
        SyncCheckpoint {
            last_ledger,
            cursor: cursor.map(str::to_string),
        }
    }

    const WINDOW: RetentionWindow = RetentionWindow {
        oldest: 1_000,
        latest: 2_000,
    };

    #[test]
    fn without_a_checkpoint_reading_starts_at_the_latest_ledger() {
        assert_eq!(
            resolve_start(None, WINDOW),
            (StartPosition::Ledger(2_000), None)
        );
    }

    #[test]
    fn a_cursor_inside_the_window_is_reused() {
        let cursor = event_id(1_500, 3, 1);
        assert_eq!(
            resolve_start(Some(&checkpoint(1_500, Some(&cursor))), WINDOW),
            (StartPosition::Cursor(cursor), None)
        );
    }

    #[test]
    fn a_checkpoint_without_a_cursor_rereads_its_own_ledger() {
        // Rows written before the listener paged with cursors have no cursor.
        assert_eq!(
            resolve_start(Some(&checkpoint(1_500, None)), WINDOW),
            (StartPosition::Ledger(1_500), None)
        );
    }

    #[test]
    fn a_checkpoint_older_than_the_window_starts_at_oldest_and_reports_the_gap() {
        let stale_cursor = event_id(400, 1, 0);
        for cp in [checkpoint(400, None), checkpoint(400, Some(&stale_cursor))] {
            assert_eq!(
                resolve_start(Some(&cp), WINDOW),
                (
                    StartPosition::Ledger(1_000),
                    Some(SkippedLedgers { from: 400, to: 999 })
                )
            );
        }
    }

    #[test]
    fn a_checkpoint_past_the_latest_ledger_is_clamped_to_latest() {
        // An RPC that lags behind the one that served the checkpoint.
        assert_eq!(
            resolve_start(Some(&checkpoint(2_500, None)), WINDOW),
            (StartPosition::Ledger(2_000), None)
        );
        let ahead = event_id(2_500, 1, 0);
        assert_eq!(
            resolve_start(Some(&checkpoint(2_500, Some(&ahead))), WINDOW),
            (StartPosition::Ledger(2_000), None)
        );
    }

    #[test]
    fn the_start_ledger_is_always_inside_the_window() {
        for last_ledger in [0, 1, 999, 1_000, 1_001, 1_999, 2_000, 2_001, u32::MAX] {
            let (start, _) = resolve_start(Some(&checkpoint(last_ledger, None)), WINDOW);
            let StartPosition::Ledger(ledger) = start else {
                panic!("no cursor was saved")
            };
            assert!(
                (WINDOW.oldest..=WINDOW.latest).contains(&ledger),
                "{last_ledger} -> {ledger}"
            );
        }
    }

    #[test]
    fn cursor_ledger_reads_the_ledger_out_of_an_rpc_cursor() {
        assert_eq!(cursor_ledger(&event_id(120, 5, 2)), Some(120));
        assert_eq!(cursor_ledger("0000000515396075520-0000000001"), Some(120));
        assert_eq!(cursor_ledger("opaque"), None);
        assert_eq!(cursor_ledger("x-1"), None);
    }

    #[tokio::test]
    async fn a_ledger_with_more_events_than_the_batch_limit_is_read_completely() {
        // 25 events in ledger 1_500, 3 in 1_501; pages of 10.
        let mut events = ledger_events(1_500, 25);
        events.extend(ledger_events(1_501, 3));
        let expected: Vec<String> = events.iter().map(|e| e.id.clone()).collect();
        let rpc = MockRpc::new(WINDOW.oldest, WINDOW.latest, events);
        let listener = EventListener::new(sample_config()).with_batch_limit(10);
        let mut state = ListenerState {
            checkpoint: Some(checkpoint(1_500, None)),
            loaded: true,
            cursor_trusted: false,
        };

        let mut read = Vec::new();
        let mut full_pages = 0;
        for _ in 0..10 {
            let outcome = listener.poll_once(&rpc, &mut state).await.unwrap();
            read.extend(outcome.events.into_iter().map(|e| e.event_id));
            if !outcome.page_full {
                break;
            }
            full_pages += 1;
        }

        assert_eq!(read, expected, "every event once, in order");
        assert_eq!(full_pages, 2);
        let requests = rpc.requests();
        assert_eq!(requests[0], StartPosition::Ledger(1_500));
        assert!(
            requests[1..]
                .iter()
                .all(|r| matches!(r, StartPosition::Cursor(_))),
            "every request after the first pages with the cursor: {requests:?}"
        );
        assert_eq!(state.checkpoint().unwrap().last_ledger, WINDOW.latest);
    }

    #[tokio::test]
    async fn twelve_contracts_are_chunked_and_paged_without_skipping_or_duplicating_events() {
        let contract_ids: Vec<String> = (0..12).map(|id| format!("CCONTRACT{id}")).collect();
        let events: Vec<Event> = (1..=24)
            .map(|tx| {
                let contract_id = &contract_ids[(tx as usize - 1) % contract_ids.len()];
                event_for_contract(1_500, tx, 0, contract_id)
            })
            .collect();
        let expected: Vec<String> = events.iter().map(|event| event.id.clone()).collect();
        let rpc = MockRpc::new(WINDOW.oldest, WINDOW.latest, events);
        let mut config = sample_config();
        config.contract_ids = contract_ids.clone();
        let listener = EventListener::new(config).with_batch_limit(10);
        let mut state = ListenerState {
            checkpoint: Some(checkpoint(1_500, None)),
            loaded: true,
            cursor_trusted: false,
        };

        let mut read = Vec::new();
        for _ in 0..10 {
            let outcome = listener.poll_once(&rpc, &mut state).await.unwrap();
            read.extend(outcome.events.into_iter().map(|event| event.event_id));
            if !outcome.page_full {
                break;
            }
        }

        assert_eq!(read, expected, "every event should be read once, in order");
        let expected_chunks: Vec<Vec<String>> =
            contract_ids.chunks(5).map(<[String]>::to_vec).collect();
        let filter_requests = rpc.contract_id_requests();
        assert!(filter_requests.iter().all(|ids| ids.len() <= 5));
        assert!(filter_requests
            .chunks(expected_chunks.len())
            .all(|poll| poll == expected_chunks));

        let starts = rpc.requests();
        assert_eq!(starts.len(), filter_requests.len());
        assert_eq!(starts[0], StartPosition::Ledger(1_500));
        for poll in starts.chunks(expected_chunks.len()).skip(1) {
            assert!(poll.iter().all(|start| start == &poll[0]));
            assert!(matches!(poll[0], StartPosition::Cursor(_)));
        }
    }

    #[tokio::test]
    async fn chunk_requests_run_concurrently() {
        struct BarrierRpc {
            barrier: tokio::sync::Barrier,
        }

        #[async_trait]
        impl EventSource for BarrierRpc {
            async fn retention_window(&self) -> Result<RetentionWindow> {
                Ok(WINDOW)
            }

            async fn events(
                &self,
                _start: EventStart,
                contract_ids: &[String],
                _limit: usize,
            ) -> Result<GetEventsResponse> {
                self.barrier.wait().await;
                let contract = contract_ids.first().expect("chunk has a contract id");
                let events = match contract.as_str() {
                    "CCONTRACT0" => vec![
                        event_for_contract(1_500, 2, 0, contract),
                        event_for_contract(1_500, 4, 0, contract),
                    ],
                    "CCONTRACT5" => vec![
                        event_for_contract(1_500, 1, 0, contract),
                        // Duplicate event id across chunks, with a different contract.
                        event_for_contract(1_500, 2, 0, contract),
                    ],
                    "CCONTRACT10" => vec![event_for_contract(1_500, 3, 0, contract)],
                    _ => Vec::new(),
                };
                Ok(GetEventsResponse {
                    events,
                    latest_ledger: WINDOW.latest,
                    latest_ledger_close_time: "0".to_string(),
                    oldest_ledger: WINDOW.oldest,
                    oldest_ledger_close_time: "0".to_string(),
                    cursor: format!("cursor-{contract}"),
                })
            }
        }

        let mut config = sample_config();
        config.contract_ids = (0..11).map(|id| format!("CCONTRACT{id}")).collect();
        let listener = EventListener::new(config).with_batch_limit(3);
        let rpc = BarrierRpc {
            barrier: tokio::sync::Barrier::new(3),
        };
        let mut state = ListenerState::default();

        let outcome =
            tokio::time::timeout(Duration::from_secs(1), listener.poll_once(&rpc, &mut state))
                .await
                .expect("chunk requests must run concurrently")
                .unwrap();

        assert!(outcome.page_full);
        let actual: Vec<(String, String)> = outcome
            .events
            .iter()
            .map(|event| (event.event_id.clone(), event.contract_id.clone()))
            .collect();
        assert_eq!(
            actual,
            vec![
                (event_id(1_500, 1, 0), "CCONTRACT5".to_string()),
                (event_id(1_500, 2, 0), "CCONTRACT0".to_string()),
                (event_id(1_500, 3, 0), "CCONTRACT10".to_string()),
            ],
            "merged by id, deduplicated, then truncated to the batch limit"
        );
        assert_eq!(
            state.checkpoint().unwrap().cursor.as_deref(),
            Some(event_id(1_500, 3, 0).as_str())
        );
    }

    /// An RPC that always fails, like an unreachable node.
    struct DownRpc;

    #[async_trait]
    impl EventSource for DownRpc {
        async fn retention_window(&self) -> Result<RetentionWindow> {
            anyhow::bail!("rpc unreachable")
        }

        async fn events(
            &self,
            _start: EventStart,
            _contract_ids: &[String],
            _limit: usize,
        ) -> Result<GetEventsResponse> {
            anyhow::bail!("rpc unreachable")
        }
    }

    #[tokio::test]
    async fn rpc_failures_are_counted() {
        let listener = EventListener::new(sample_config());
        let before = METRICS.rpc_errors();
        let mut state = ListenerState::default();
        assert!(listener.poll_once(&DownRpc, &mut state).await.is_err());
        // other tests poll in parallel, so check the counter moved rather than by how much
        assert!(METRICS.rpc_errors() > before);
    }

    #[tokio::test]
    async fn a_successful_poll_records_the_indexed_and_rpc_ledgers() {
        let rpc = MockRpc::new(WINDOW.oldest, WINDOW.latest, Vec::new());
        let listener = EventListener::new(sample_config());
        let mut state = ListenerState::default();
        listener.poll_once(&rpc, &mut state).await.unwrap();
        let text = METRICS.render();
        assert!(
            text.contains("soroban_sync_latest_indexed_ledger "),
            "{text}"
        );
        assert!(text.contains("soroban_sync_rpc_latest_ledger "), "{text}");
    }

    #[tokio::test]
    async fn a_poll_that_finds_nothing_does_not_leave_the_ledger_range() {
        // No ledger closes between the polls, which used to push startLedger
        // to latest + 1 and fail every following poll.
        let rpc = MockRpc::new(WINDOW.oldest, WINDOW.latest, Vec::new());
        let listener = EventListener::new(sample_config());
        let mut state = ListenerState::default();

        for _ in 0..3 {
            let outcome = listener.poll_once(&rpc, &mut state).await.unwrap();
            assert!(outcome.events.is_empty());
            assert!(!outcome.page_full);
        }
        let requests = rpc.requests();
        assert_eq!(requests[0], StartPosition::Ledger(WINDOW.latest));
        assert!(matches!(requests[1], StartPosition::Cursor(_)));
        assert!(matches!(requests[2], StartPosition::Cursor(_)));
    }

    #[tokio::test]
    async fn a_failed_poll_rechecks_the_retention_window_before_reusing_the_cursor() {
        // The listener read up to ledger 1_200, then could not reach the RPC
        // while the window moved past it.
        let rpc = MockRpc::new(WINDOW.oldest, WINDOW.latest, ledger_events(1_200, 2));
        let listener = EventListener::new(sample_config());
        let mut state = ListenerState {
            checkpoint: Some(checkpoint(1_200, None)),
            loaded: true,
            cursor_trusted: false,
        };
        listener.poll_once(&rpc, &mut state).await.unwrap();

        *rpc.window.lock().unwrap() = RetentionWindow {
            oldest: 2_500,
            latest: 3_000,
        };
        state.distrust_cursor();
        listener.poll_once(&rpc, &mut state).await.unwrap();

        assert_eq!(rpc.requests().last(), Some(&StartPosition::Ledger(2_500)));
    }

    // Database tests are ignored by default. CI runs them against PostgreSQL;
    // locally, set DATABASE_URL and run `cargo test -- --include-ignored`.
    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn a_failing_poll_leaves_the_checkpoint_unchanged(pool: PgPool) {
        let repo = EventRepository::new(pool.clone());
        let old_checkpoint = checkpoint(1_500, None);
        repo.store_batch(&[], Some(&old_checkpoint)).await.unwrap();

        let mut events = ledger_events(1_500, 1);
        events[0].ledger_closed_at = "not-a-time".to_string();
        let rpc = MockRpc::new(WINDOW.oldest, WINDOW.latest, events);
        let listener = EventListener::new(sample_config()).with_pool(pool.clone());
        let mut state = ListenerState::default();

        assert!(listener.poll_once(&rpc, &mut state).await.is_err());
        assert_eq!(state.checkpoint(), Some(&old_checkpoint));
        assert_eq!(repo.load_checkpoint().await.unwrap(), Some(old_checkpoint));
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contract_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn checkpoint_and_cursor_survive_restart_and_write_no_ledger_rows(pool: PgPool) {
        let first = EventListener::new(sample_config()).with_pool(pool.clone());
        assert_eq!(first.load_checkpoint().await.unwrap(), None);
        let repo = EventRepository::new(pool.clone());
        repo.store_batch(&[], Some(&checkpoint(100, Some("c-100"))))
            .await
            .unwrap();
        repo.store_batch(&[], Some(&checkpoint(250, Some("c-250"))))
            .await
            .unwrap();

        // A new listener on the same database resumes where the first stopped.
        let restarted = EventListener::new(sample_config()).with_pool(pool.clone());
        assert_eq!(
            restarted.load_checkpoint().await.unwrap(),
            Some(checkpoint(250, Some("c-250")))
        );

        let ledger_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ledgers")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(ledger_rows, 0);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn restarting_in_the_middle_of_a_ledger_neither_skips_nor_duplicates(pool: PgPool) {
        // 15 events in ledger 1_500, pages of 10: the first listener stops
        // after one page, in the middle of the ledger.
        let rpc = MockRpc::new(WINDOW.oldest, WINDOW.latest, ledger_events(1_500, 15));
        let repo = EventRepository::new(pool.clone());
        repo.store_batch(&[], Some(&checkpoint(1_500, None)))
            .await
            .unwrap();

        let first = EventListener::new(sample_config())
            .with_pool(pool.clone())
            .with_batch_limit(10);
        let mut first_state = ListenerState::default();
        let page = first.poll_once(&rpc, &mut first_state).await.unwrap();
        assert_eq!(page.events.len(), 10);
        assert!(page.page_full);
        let saved = repo.load_checkpoint().await.unwrap().unwrap();
        assert_eq!(
            saved.cursor.as_deref(),
            Some(event_id(1_500, 10, 0).as_str())
        );
        drop(first);

        let restarted = EventListener::new(sample_config())
            .with_pool(pool.clone())
            .with_batch_limit(10);
        let mut state = ListenerState::default();
        let rest = restarted.poll_once(&rpc, &mut state).await.unwrap();

        // The restarted listener continues from the saved cursor and reads only
        // the five events the first one had not reached.
        assert_eq!(
            rpc.requests().last(),
            Some(&StartPosition::Cursor(event_id(1_500, 10, 0)))
        );
        let ids: Vec<String> = rest.events.iter().map(|e| e.event_id.clone()).collect();
        let expected: Vec<String> = (11..=15).map(|tx| event_id(1_500, tx, 0)).collect();
        assert_eq!(ids, expected);

        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contract_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 15);
    }

    #[tokio::test]
    async fn a_failed_poll_logs_one_warning_with_attempt_backoff_and_error_chain() {
        #[derive(Clone, Default)]
        struct LogBuffer(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for LogBuffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
            type Writer = LogBuffer;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let mut config = sample_config();
        config.soroban_rpc_url = "http://127.0.0.1:1".to_string();
        let listener = EventListener::new(config);
        let shutdown = async {
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        tokio::time::timeout(Duration::from_secs(2), listener.run(shutdown))
            .await
            .expect("listener should stop when shutdown completes")
            .unwrap();

        let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let failures: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("Poll failed; retrying after backoff"))
            .collect();
        assert_eq!(failures.len(), 1, "expected one failure log, got:\n{logs}");
        assert!(failures[0].contains("attempt=1"), "{logs}");
        assert!(failures[0].contains("backoff_ms=1000"), "{logs}");
        assert!(failures[0].contains("error="), "{logs}");
    }

    #[tokio::test]
    async fn status_is_running_only_while_the_listener_runs() {
        let status = ListenerStatus::default();
        assert_eq!(status.running_for(), None);

        let listener = EventListener::new(sample_config()).with_status(status.clone());
        let seen = status.clone();
        listener
            .run(async move { assert!(seen.running_for().is_some()) })
            .await
            .unwrap();
        assert_eq!(status.running_for(), None);
    }

    fn sample_config() -> Config {
        Config {
            database_url: "postgres://localhost/soroban_sql_sync_test".to_string(),
            soroban_rpc_url: "https://soroban-testnet.stellar.org:443".to_string(),
            contract_ids: vec!["CCONTRACT1".to_string(), "CCONTRACT2".to_string()],
            api_addr: "127.0.0.1:3000".parse().unwrap(),
            galexie_dir: None,
            cors_allowed_origins: vec![],
            events_query_timeout: Duration::from_millis(30_000),
            poll_interval_ms: 5_000,
            rpc_batch_limit: 100,
            database_max_connections: 10,
        }
    }

    #[test]
    fn test_exponential_backoff_caps_at_max() {
        let listener = EventListener::new(sample_config());
        assert_eq!(listener.backoff_duration(1), Duration::from_millis(1_000));
        assert_eq!(listener.backoff_duration(2), Duration::from_millis(2_000));
        assert_eq!(listener.backoff_duration(3), Duration::from_millis(4_000));
        assert_eq!(listener.backoff_duration(10), Duration::from_millis(30_000));
    }

    #[test]
    fn test_filter_watched_events_matches_configured_contracts() {
        let listener = EventListener::new(sample_config());
        let events = vec![
            Event {
                event_type: "contract".to_string(),
                ledger: 120,
                ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
                contract_id: "CCONTRACT1".to_string(),
                id: "000120-0001".to_string(),
                operation_index: Some(0),
                transaction_index: Some(0),
                tx_hash: Some("txhash120".to_string()),
                #[allow(deprecated)]
                is_successful_contract_call: Some(true),
                topic: vec!["AAAADwAAAAh0cmFuc2Zlcg==".to_string()],
                value: "AAAAAwAAABk=".to_string(),
            },
            Event {
                event_type: "contract".to_string(),
                ledger: 121,
                ledger_closed_at: "2026-04-17T00:00:05Z".to_string(),
                contract_id: "CUNWATCHED".to_string(),
                id: "000121-0001".to_string(),
                operation_index: Some(0),
                transaction_index: Some(0),
                tx_hash: Some("txhash121".to_string()),
                #[allow(deprecated)]
                is_successful_contract_call: Some(true),
                topic: vec![],
                value: "AAAAAwAAABk=".to_string(),
            },
        ];

        let filtered = listener.filter_watched_events(events);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].contract_id, "CCONTRACT1");
        assert_eq!(filtered[0].ledger_seq, 120);
        assert_eq!(filtered[0].tx_hash, "txhash120");
        assert!(filtered[0].xdr_payload.contains("AAAADwAAAAh0cmFuc2Zlcg=="));
    }

    #[tokio::test]
    async fn poll_once_classifies_rpc_and_storage_failures() {
        let mut config = sample_config();
        config.contract_ids = vec!["CCONTRACT1".to_string()];

        // RPC failure
        struct DownRpc;
        #[async_trait]
        impl EventSource for DownRpc {
            async fn retention_window(&self) -> Result<RetentionWindow> {
                anyhow::bail!("rpc unreachable")
            }
            async fn events(
                &self,
                _start: EventStart,
                _contract_ids: &[String],
                _limit: usize,
            ) -> Result<GetEventsResponse> {
                anyhow::bail!("rpc unreachable")
            }
        }
        let listener = EventListener::new(config.clone());
        let mut state = ListenerState::default();
        let rpc_err = listener.poll_once(&DownRpc, &mut state).await.unwrap_err();
        assert!(matches!(rpc_err, PollError::Rpc(_)));
        assert_eq!(rpc_err.source_name(), "RPC");

        // Storage failure (lazy pool to closed port)
        let bad_pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/nonexistent")
            .expect("valid connection string");
        let db_listener = EventListener::new(config).with_pool(bad_pool);
        let mut db_state = ListenerState::default();
        let db_err = db_listener
            .poll_once(&DownRpc, &mut db_state)
            .await
            .unwrap_err();
        assert!(matches!(db_err, PollError::Storage(_)));
        assert_eq!(db_err.source_name(), "storage");
    }

    #[test]
    fn failure_counters_isolate_rpc_and_storage_backoff() {
        let mut counters = FailureCounters::default();
        let storage_err = PollError::Storage(anyhow::anyhow!("db down"));
        let rpc_err = PollError::Rpc(anyhow::anyhow!("rpc timeout"));

        assert_eq!(counters.record(&storage_err), 1);
        assert_eq!(counters.record(&storage_err), 2);
        assert_eq!(counters.record(&rpc_err), 1);
        assert_eq!(counters.rpc, 1);
        assert_eq!(counters.storage, 2);

        counters.reset();
        assert_eq!(counters.rpc, 0);
        assert_eq!(counters.storage, 0);
    }
}
