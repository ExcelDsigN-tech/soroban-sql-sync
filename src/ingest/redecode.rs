//! Decodes stored `decode_error` rows again with the current decoder.

use crate::{
    config::Config,
    ingest::decoder::XdrDecoder,
    storage::{EventRepository, Redecoded},
};
use anyhow::{bail, Result};

const REDECODE_USAGE: &str = "Usage: soroban-sql-sync redecode";

/// Rows read, decoded and updated at a time.
const BATCH_SIZE: i64 = 500;

/// Runs the `redecode` command and prints how many rows were fixed.
pub async fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None => {}
        Some("--help" | "-h") => {
            println!("{REDECODE_USAGE}");
            return Ok(());
        }
        Some(other) => bail!("unexpected argument: {other}\n{REDECODE_USAGE}"),
    }
    let config = Config::from_env()?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .connect(&config.database_url)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;

    let summary = redecode(&EventRepository::new(pool), BATCH_SIZE).await?;
    // Printed, not logged: this is the command's result, whatever RUST_LOG says.
    println!(
        "redecode finished: {} fixed, {} still failing",
        summary.fixed, summary.still_failing
    );
    Ok(())
}

/// Totals for one redecode run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Summary {
    fixed: u64,
    still_failing: u64,
}

/// Walks the `decode_error` rows once in `id` order, so rows that still fail
/// are passed over instead of being read again. Each batch is saved before the
/// next is read; a run that stops part way can simply be repeated.
async fn redecode(repository: &EventRepository, batch_size: i64) -> Result<Summary> {
    let decoder = XdrDecoder::new();
    let mut summary = Summary::default();
    let mut after_id = None;

    loop {
        let rows = repository.decode_errors_after(after_id, batch_size).await?;
        let Some(last) = rows.last() else {
            return Ok(summary);
        };
        after_id = Some(last.id);

        let mut decoded = Vec::with_capacity(rows.len());
        for row in &rows {
            // A row without a payload string has nothing to decode.
            let payload = row.raw_payload.as_deref().unwrap_or_default();
            match decoder.decode_payload(payload) {
                Ok((event_type, data)) => decoded.push(Redecoded {
                    id: row.id,
                    event_type,
                    data,
                }),
                Err(error) => log_still_failing(row.id, &error),
            }
        }

        let fixed = save(repository, &decoded).await?;
        summary.fixed += fixed;
        summary.still_failing += rows.len() as u64 - fixed;
        tracing::info!(
            rows = rows.len(),
            fixed,
            last_id = last.id,
            "redecoded batch"
        );
    }
}

/// Saves the rows and returns how many were updated. PostgreSQL cannot store
/// every decoded value (text with a NUL character, an event type over 255
/// characters). If it refuses the batch for that reason, the rows are saved one
/// by one so that only the refused ones stay as they are.
async fn save(repository: &EventRepository, decoded: &[Redecoded]) -> Result<u64> {
    match repository.save_redecoded(decoded).await {
        Err(error) if is_data_exception(&error) => {}
        result => return result,
    }
    let mut fixed = 0;
    for row in decoded {
        match repository.save_redecoded(std::slice::from_ref(row)).await {
            Ok(updated) => fixed += updated,
            Err(error) if is_data_exception(&error) => log_still_failing(row.id, &error),
            Err(error) => return Err(error),
        }
    }
    Ok(fixed)
}

/// SQLSTATE class 22: the value itself was refused, so retrying cannot help.
fn is_data_exception(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<sqlx::Error>()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.code())
        .is_some_and(|code| code.starts_with("22"))
}

fn log_still_failing(id: i64, error: &dyn std::fmt::Display) {
    tracing::warn!(id, %error, "event still cannot be decoded");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RawEvent;
    use serde_json::{json, Value};
    use sqlx::PgPool;
    use stellar_xdr::{Limits, ScString, ScSymbol, ScVal, WriteXdr};

    const BROKEN: &str = "not-valid-xdr";

    fn xdr(value: &ScVal) -> String {
        value.to_xdr_base64(Limits::none()).unwrap()
    }

    fn symbol(name: &str) -> ScVal {
        ScVal::Symbol(ScSymbol::try_from(name).unwrap())
    }

    fn string(text: &str) -> ScVal {
        ScVal::String(ScString(text.try_into().unwrap()))
    }

    /// A payload as the listener stores it.
    fn payload(topic: &ScVal, value: &ScVal) -> String {
        json!({ "topic": [xdr(topic)], "value": xdr(value) }).to_string()
    }

    fn error_data(raw_payload: &str) -> Value {
        json!({ "error": "malformed XDR payload: old decoder", "raw_payload": raw_payload })
    }

    /// Inserts a row as an older decoder left it and returns its id.
    async fn insert_error(pool: &PgPool, data: Option<Value>) -> i64 {
        sqlx::query(
            "INSERT INTO ledgers (sequence, timestamp) VALUES (7, NOW()) ON CONFLICT DO NOTHING",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query_scalar(
            "INSERT INTO contract_events (event_id, ledger_seq, tx_hash, contract_id, event_type, data)
             VALUES (gen_random_uuid()::text, 7, 'tx', 'CREDECODE', 'decode_error', $1)
             RETURNING id",
        )
        .bind(data)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    type Stored = (Option<String>, Option<String>, Option<Value>);

    async fn stored(pool: &PgPool, id: i64) -> Stored {
        sqlx::query_as("SELECT event_type, topics, data FROM contract_events WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Every row in full, with `xmin`, which changes on any write to the row.
    async fn snapshot(pool: &PgPool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT xmin::text || contract_events::text FROM contract_events ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn fixes_rows_that_now_decode_and_a_second_run_changes_nothing(pool: PgPool) {
        let transfer = payload(&symbol("transfer"), &ScVal::U32(25));
        let fixable = insert_error(&pool, Some(error_data(&transfer))).await;
        let failing = insert_error(&pool, Some(error_data(BROKEN))).await;
        let failing_before = snapshot(&pool).await.pop().unwrap();

        let repository = EventRepository::new(pool.clone());
        let summary = redecode(&repository, BATCH_SIZE).await.unwrap();
        let expected = Summary {
            fixed: 1,
            still_failing: 1,
        };
        assert_eq!(summary, expected);

        assert_eq!(
            stored(&pool, fixable).await,
            (
                Some("transfer".to_string()),
                Some(r#"["transfer"]"#.to_string()),
                Some(json!(25))
            )
        );
        assert_eq!(
            stored(&pool, failing).await,
            (
                Some("decode_error".to_string()),
                None,
                Some(error_data(BROKEN))
            )
        );
        let after_first = snapshot(&pool).await;
        assert!(after_first.contains(&failing_before), "{after_first:?}");

        let summary = redecode(&repository, BATCH_SIZE).await.unwrap();
        let expected = Summary {
            fixed: 0,
            still_failing: 1,
        };
        assert_eq!(summary, expected);
        assert_eq!(snapshot(&pool).await, after_first);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn a_redecoded_row_matches_one_ingested_by_the_current_decoder(pool: PgPool) {
        let transfer = payload(&symbol("transfer"), &ScVal::Void);
        let id = insert_error(&pool, Some(error_data(&transfer))).await;

        let raw = RawEvent {
            event_id: "0000000007-0000000001".to_string(),
            ledger_seq: 7,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            tx_hash: "tx".to_string(),
            contract_id: "CREDECODE".to_string(),
            xdr_payload: transfer,
        };
        let decoded = XdrDecoder::new().decode(&raw).unwrap();
        let repository = EventRepository::new(pool.clone());
        repository.store_events(&[(raw, decoded)]).await.unwrap();

        assert_eq!(redecode(&repository, BATCH_SIZE).await.unwrap().fixed, 1);
        let ingested: i64 = sqlx::query_scalar(
            "SELECT id FROM contract_events WHERE event_id = '0000000007-0000000001'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored(&pool, id).await, stored(&pool, ingested).await);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn every_batch_is_read_once_even_when_whole_batches_fail(pool: PgPool) {
        let mint = payload(&symbol("mint"), &ScVal::U32(1));
        // With batches of 2, the first two batches contain only failing rows.
        for raw in [BROKEN, BROKEN, BROKEN, BROKEN, &mint, BROKEN, &mint] {
            insert_error(&pool, Some(error_data(raw))).await;
        }
        let summary = redecode(&EventRepository::new(pool), 2).await.unwrap();
        let expected = Summary {
            fixed: 2,
            still_failing: 5,
        };
        assert_eq!(summary, expected);
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn rows_without_a_usable_payload_are_left_alone(pool: PgPool) {
        for data in [
            None,
            Some(Value::Null),
            Some(json!("text")),
            Some(json!({ "error": "no payload" })),
            Some(json!({ "raw_payload": null })),
            Some(json!({ "raw_payload": { "topic": [] } })),
            Some(error_data("")),
            Some(error_data("{\"topic\": []}")),
        ] {
            insert_error(&pool, data).await;
        }
        let before = snapshot(&pool).await;
        let summary = redecode(&EventRepository::new(pool.clone()), BATCH_SIZE)
            .await
            .unwrap();
        let expected = Summary {
            fixed: 0,
            still_failing: 8,
        };
        assert_eq!(summary, expected);
        assert_eq!(snapshot(&pool).await, before);
    }

    /// A contract can name its own event `decode_error`; that row is decoded.
    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn a_decoded_event_named_decode_error_is_fixed_once(pool: PgPool) {
        let named = payload(&symbol("decode_error"), &ScVal::U32(1));
        insert_error(&pool, Some(error_data(&named))).await;

        let repository = EventRepository::new(pool);
        assert_eq!(redecode(&repository, BATCH_SIZE).await.unwrap().fixed, 1);
        assert_eq!(
            redecode(&repository, BATCH_SIZE).await.unwrap(),
            Summary::default()
        );
    }

    /// A stale `decode_error` row that already has topics set must still be
    /// updated rather than skipped (#235).
    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn a_decode_error_row_with_topics_is_still_redecoded(pool: PgPool) {
        sqlx::query(
            "INSERT INTO ledgers (sequence, timestamp) VALUES (7, NOW()) ON CONFLICT DO NOTHING",
        )
        .execute(&pool)
        .await
        .unwrap();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO contract_events (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data)
             VALUES ('legacy-error', 7, 'tx', 'CREDECODE', 'decode_error', '[\"legacy\"]', $1)
             RETURNING id",
        )
        .bind(error_data(BROKEN))
        .fetch_one(&pool)
        .await
        .unwrap();

        let repository = EventRepository::new(pool.clone());
        let updated = repository
            .save_redecoded(&[Redecoded {
                id,
                event_type: "transfer".to_string(),
                data: json!({ "topics": ["transfer"], "value": 25 }),
            }])
            .await
            .unwrap();
        assert_eq!(updated, 1);
        assert_eq!(
            stored(&pool, id).await,
            (
                Some("transfer".to_string()),
                Some(r#"["transfer"]"#.to_string()),
                Some(json!(25))
            )
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn a_value_postgres_refuses_does_not_block_the_rest_of_its_batch(pool: PgPool) {
        let nul = payload(&symbol("log"), &string("a\0b"));
        let long_type = payload(&string(&"x".repeat(256)), &ScVal::U32(1));
        let good = payload(&symbol("mint"), &ScVal::U32(1));
        let nul = insert_error(&pool, Some(error_data(&nul))).await;
        let long_type = insert_error(&pool, Some(error_data(&long_type))).await;
        let good = insert_error(&pool, Some(error_data(&good))).await;

        let summary = redecode(&EventRepository::new(pool.clone()), BATCH_SIZE)
            .await
            .unwrap();
        let expected = Summary {
            fixed: 1,
            still_failing: 2,
        };
        assert_eq!(summary, expected);
        for (id, event_type) in [
            (nul, "decode_error"),
            (long_type, "decode_error"),
            (good, "mint"),
        ] {
            assert_eq!(stored(&pool, id).await.0.as_deref(), Some(event_type));
        }
    }

    #[tokio::test]
    async fn arguments_are_rejected_before_anything_is_touched() {
        let err = run(&["--from".to_string()]).await.unwrap_err().to_string();
        assert!(err.contains("unexpected argument: --from"), "{err}");
        assert!(err.contains(REDECODE_USAGE), "{err}");
        run(&["--help".to_string()]).await.unwrap();
    }
}
