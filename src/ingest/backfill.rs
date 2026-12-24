//! Extraction of contract events from Galexie ledger-close metadata.

use crate::{
    config::BackfillConfig,
    ingest::galexie::{read_file, GalexieStore},
    storage::EventRepository,
    timestamps,
    types::RawEvent,
};
use anyhow::{anyhow, Context, Result};
use std::{
    collections::{BTreeSet, HashSet},
    path::PathBuf,
};
use stellar_xdr::{
    ContractEvent, ContractEventBody, LedgerCloseMeta, Limits, TransactionEventStage,
    TransactionMeta, WriteXdr,
};
use time::OffsetDateTime;

/// Event id in the format Soroban RPC's `getEvents` uses: `<TOID>-<event index>`.
///
/// The TOID packs the ledger sequence, the 1-based transaction application
/// order and the 0-based operation index (#94). The event index is 0-based
/// within its (transaction, operation) group.
pub fn event_id(ledger_seq: u32, tx_order: u32, op_index: u32, event_index: u32) -> String {
    let toid = (u64::from(ledger_seq) << 32) | (u64::from(tx_order) << 12) | u64::from(op_index);
    format!("{toid:019}-{event_index:010}")
}

/// Extracts contract events from a decoded ledger-close metadata record.
///
/// Event ids follow RPC (see [`event_id`]), so replaying a range the live
/// listener already indexed deduplicates against the unique `event_id` key.
pub fn extract_events(
    meta: &LedgerCloseMeta,
    ledger_seq: u32,
    ledger_closed_at: &str,
    contracts: &[String],
) -> Result<Vec<RawEvent>> {
    let mut events = Vec::new();
    match meta {
        LedgerCloseMeta::V0(m) => extract_transactions(
            m.tx_processing.iter(),
            |transaction| &transaction.tx_apply_processing,
            |transaction| transaction.result.transaction_hash.to_string(),
            ledger_seq,
            ledger_closed_at,
            contracts,
            &mut events,
        )?,
        LedgerCloseMeta::V1(m) => extract_transactions(
            m.tx_processing.iter(),
            |transaction| &transaction.tx_apply_processing,
            |transaction| transaction.result.transaction_hash.to_string(),
            ledger_seq,
            ledger_closed_at,
            contracts,
            &mut events,
        )?,
        LedgerCloseMeta::V2(m) => extract_transactions(
            m.tx_processing.iter(),
            |transaction| &transaction.tx_apply_processing,
            |transaction| transaction.result.transaction_hash.to_string(),
            ledger_seq,
            ledger_closed_at,
            contracts,
            &mut events,
        )?,
    }
    Ok(events)
}

/// The number in `TransactionMeta::V<n>`.
fn meta_version(meta: &TransactionMeta) -> u32 {
    match meta {
        TransactionMeta::V0(_) => 0,
        TransactionMeta::V1(_) => 1,
        TransactionMeta::V2(_) => 2,
        TransactionMeta::V3(_) => 3,
        TransactionMeta::V4(_) => 4,
    }
}

/// TOID transaction field that stellar-rpc gives `AfterAllTxs` events (`toid.TransactionMask`).
pub const AFTER_ALL_TXS_TX: u32 = (1 << 20) - 1;
/// TOID operation field that stellar-rpc gives `AfterTx` events (`toid.OperationMask`).
pub const AFTER_TX_OP: u32 = (1 << 12) - 1;

/// One contract event at its getEvents cursor position.
struct Positioned<'a> {
    tx_order: u32,
    op_index: u32,
    event_index: u32,
    tx: usize,
    event: &'a ContractEvent,
}

/// Every contract event of a ledger, at the cursor stellar-rpc assigns, in its
/// ascending cursor order (`rpcv2/stores/event/extract.go`):
///
/// 1. `BeforeAllTxs` transaction events of every transaction, at TOID
///    `(ledger, 0, 0)`, indexed across the whole ledger in apply order;
/// 2. per transaction in apply order: its operation events at
///    `(ledger, tx, op)`, indexed within the operation, then its `AfterTx`
///    events at `(ledger, tx, AFTER_TX_OP)`, indexed within the transaction;
/// 3. `AfterAllTxs` events of every transaction at `(ledger, AFTER_ALL_TXS_TX, 0)`,
///    indexed across the whole ledger.
///
/// Transactions are numbered by application order from 1. A V3 transaction's
/// `soroban_meta.events` are the events of its single operation, operation 0.
fn positioned_events<'a>(metas: &[&'a TransactionMeta]) -> Result<Vec<Positioned<'a>>> {
    let stage_events =
        |meta: &'a TransactionMeta, stage: TransactionEventStage| -> Vec<&'a ContractEvent> {
            match meta {
                TransactionMeta::V4(m) => m
                    .events
                    .iter()
                    .filter(|e| e.stage == stage)
                    .map(|e| &e.event)
                    .collect(),
                _ => Vec::new(),
            }
        };
    let order = |tx: usize| u32::try_from(tx + 1).context("transaction count exceeds u32");
    let mut out = Vec::new();

    let mut before = 0u32;
    for (tx, meta) in metas.iter().enumerate() {
        for event in stage_events(meta, TransactionEventStage::BeforeAllTxs) {
            out.push(Positioned {
                tx_order: 0,
                op_index: 0,
                event_index: before,
                tx,
                event,
            });
            before += 1;
        }
    }

    for (tx, meta) in metas.iter().enumerate() {
        let tx_order = order(tx)?;
        let operations: Vec<Vec<&ContractEvent>> = match meta {
            TransactionMeta::V4(m) => m
                .operations
                .iter()
                .map(|op| op.events.iter().collect())
                .collect(),
            TransactionMeta::V3(m) => vec![m
                .soroban_meta
                .as_ref()
                .map(|soroban| soroban.events.iter().collect())
                .unwrap_or_default()],
            _ => Vec::new(),
        };
        for (op_index, events) in operations.into_iter().enumerate() {
            let op_index = u32::try_from(op_index).context("operation count exceeds u32")?;
            for (event_index, event) in events.into_iter().enumerate() {
                let event_index = u32::try_from(event_index).context("event count exceeds u32")?;
                out.push(Positioned {
                    tx_order,
                    op_index,
                    event_index,
                    tx,
                    event,
                });
            }
        }
        for (event_index, event) in stage_events(meta, TransactionEventStage::AfterTx)
            .into_iter()
            .enumerate()
        {
            let event_index = u32::try_from(event_index).context("event count exceeds u32")?;
            out.push(Positioned {
                tx_order,
                op_index: AFTER_TX_OP,
                event_index,
                tx,
                event,
            });
        }
    }

    let mut after_all = 0u32;
    for (tx, meta) in metas.iter().enumerate() {
        for event in stage_events(meta, TransactionEventStage::AfterAllTxs) {
            out.push(Positioned {
                tx_order: AFTER_ALL_TXS_TX,
                op_index: 0,
                event_index: after_all,
                tx,
                event,
            });
            after_all += 1;
        }
    }
    Ok(out)
}

fn extract_transactions<'a, T, I, F, H>(
    transactions: I,
    tx_meta: F,
    tx_hash: H,
    ledger_seq: u32,
    ledger_closed_at: &str,
    contracts: &[String],
    output: &mut Vec<RawEvent>,
) -> Result<()>
where
    T: 'a,
    I: Iterator<Item = &'a T>,
    F: Fn(&'a T) -> &'a TransactionMeta,
    H: Fn(&'a T) -> String,
{
    let transactions: Vec<&'a T> = transactions.collect();
    let metas: Vec<&'a TransactionMeta> = transactions.iter().map(|t| tx_meta(t)).collect();

    let skipped_versions: BTreeSet<u32> = metas
        .iter()
        .filter(|meta| !matches!(meta, TransactionMeta::V3(_) | TransactionMeta::V4(_)))
        .map(|meta| meta_version(meta))
        .collect();

    // Positions count every event, including ones without a contract id or for
    // other contracts, so indexes match RPC; filtering happens afterwards.
    for p in positioned_events(&metas)? {
        let Some(contract_id) = p.event.contract_id.as_ref().map(ToString::to_string) else {
            continue;
        };
        if !contracts
            .iter()
            .any(|configured| configured == &contract_id)
        {
            continue;
        }
        let ContractEventBody::V0(body) = &p.event.body;
        let topics: Vec<String> = body
            .topics
            .iter()
            .map(|topic| topic.to_xdr_base64(Limits::none()))
            .collect::<std::result::Result<_, _>>()?;
        let value = body.data.to_xdr_base64(Limits::none())?;
        output.push(RawEvent {
            event_id: event_id(ledger_seq, p.tx_order, p.op_index, p.event_index),
            ledger_seq: u64::from(ledger_seq),
            ledger_closed_at: ledger_closed_at.to_string(),
            tx_hash: tx_hash(transactions[p.tx]),
            contract_id,
            xdr_payload: serde_json::json!({ "topic": topics, "value": value }).to_string(),
        });
    }

    if !skipped_versions.is_empty() {
        // Pre-protocol-20 transactions have no Soroban events, so this is
        // expected for old ledgers. Logged so nothing is dropped silently.
        tracing::warn!(
            ledger_seq,
            versions = ?skipped_versions,
            "skipped transactions whose TransactionMeta version has no contract events"
        );
    }
    Ok(())
}

/// The ledger close time as RFC 3339 (`2025-01-01T00:00:00Z`), the format RPC uses.
pub fn ledger_closed_at(meta: &LedgerCloseMeta) -> Result<String> {
    let close_time = match meta {
        LedgerCloseMeta::V0(m) => m.ledger_header.header.scp_value.close_time.0,
        LedgerCloseMeta::V1(m) => m.ledger_header.header.scp_value.close_time.0,
        LedgerCloseMeta::V2(m) => m.ledger_header.header.scp_value.close_time.0,
    };
    let secs = i64::try_from(close_time).context("ledger close time out of range")?;
    let at = OffsetDateTime::from_unix_timestamp(secs)
        .with_context(|| format!("invalid ledger close time {close_time}"))?;
    Ok(timestamps::to_rfc3339(at))
}

/// Replays a range of Galexie ledger-close metadata through the normal event repository.
/// This deliberately does not update the live listener checkpoint.
///
/// The range is streamed one Galexie file at a time: each file is decoded,
/// its events are stored, and it is dropped before the next file is read, so
/// memory use does not grow with the range. Progress is logged per file. If a
/// run stops part way, the error names the `--from` ledger to resume at;
/// storing is idempotent on `event_id`, so overlapping reruns are safe.
pub async fn run(args: &[String]) -> Result<()> {
    let (from, to) = match parse_command(args)? {
        BackfillCommand::Help => {
            println!("{BACKFILL_USAGE}");
            return Ok(());
        }
        BackfillCommand::Range { from, to } => (from, to),
    };
    let config = BackfillConfig::from_env()?;
    let dir = config.galexie_dir.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .connect(&config.database_url)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;

    let mut sink = RepositorySink {
        repository: EventRepository::new(pool),
        decoder: super::decoder::XdrDecoder::new(),
    };
    let summary = backfill_range(
        &GalexieStore::new(dir),
        from,
        to,
        &config.contract_ids,
        &mut sink,
    )
    .await?;
    tracing::info!(
        from,
        to,
        files = summary.files,
        failed_files = summary.failed_files,
        ledgers = summary.ledgers,
        events = summary.events,
        stored = summary.stored,
        decode_errors = summary.decode_errors,
        files_with_decode_errors = summary.file_decode_errors.len(),
        "backfill finished"
    );
    for entry in &summary.file_decode_errors {
        tracing::warn!(
            path = %entry.path.display(),
            decode_errors = entry.decode_errors,
            "backfill file had decode_error rows; run `redecode` after upgrading the decoder"
        );
    }
    Ok(())
}

/// What one file's sink did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StoreOutcome {
    /// Events newly inserted (already stored ids are skipped).
    stored: u64,
    /// Events decoded into `decode_error` rows and needing a later redecode.
    decode_errors: u64,
}

/// Where backfill puts the events of one Galexie file.
trait EventSink {
    /// Stores the events and reports how many were new and how many failed
    /// to decode.
    async fn store(&mut self, events: &[RawEvent]) -> Result<StoreOutcome>;
}

struct RepositorySink {
    repository: EventRepository,
    decoder: super::decoder::XdrDecoder,
}

impl EventSink for RepositorySink {
    async fn store(&mut self, events: &[RawEvent]) -> Result<StoreOutcome> {
        if events.is_empty() {
            return Ok(StoreOutcome::default());
        }
        let mut decode_errors = 0u64;
        let batch = events
            .iter()
            .map(|raw| {
                let decoded = self.decoder.decode_non_fatal(raw);
                // Undecodable events are stored with `event_type = "decode_error"`
                // and no `topics` key, unlike a contract event literally named
                // `decode_error`.
                if decoded.event_type == "decode_error" && decoded.data.get("topics").is_none() {
                    decode_errors += 1;
                }
                (raw.clone(), decoded)
            })
            .collect::<Vec<_>>();
        let stored = self.repository.store_events(&batch).await?;
        Ok(StoreOutcome {
            stored,
            decode_errors,
        })
    }
}

/// Per-file decode error summary for a backfilled file with one or more
/// `decode_error` rows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileDecodeErrors {
    path: PathBuf,
    decode_errors: u64,
}

/// Totals for one backfill run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Summary {
    files: usize,
    /// Files skipped because they could not be read, decompressed, or decoded.
    failed_files: usize,
    ledgers: u64,
    events: usize,
    stored: u64,
    /// Events stored as `decode_error` rows that will need a later redecode
    /// run.
    decode_errors: u64,
    /// Per-file breakdown of files that produced `decode_error` rows.
    file_decode_errors: Vec<FileDecodeErrors>,
}

/// Streams `from..=to` out of the store into `sink`, one file at a time.
///
/// Files are visited in ledger order. A ledger already seen in an earlier
/// (overlapping) file is skipped, corrupted or unreadable files are logged and
/// skipped so remaining files still process, and missing ledgers are reported
/// as ranges, so memory stays flat across large ranges.
///
/// Because [`GalexieStore::iter_files_in_range`] surveys the directory tree once
/// at the start of an iteration, files appended to the tail of the range while
/// a pass is running would otherwise be missed. Whenever a pass processes at
/// least one file and `next_expected <= to`, `backfill_range` runs a follow-up
/// pass over `next_expected..=to` until no new tail files are found. Files
/// added behind `next_expected` (to fill an earlier gap) are not retroactively
/// picked up and require a targeted rerun.
async fn backfill_range<S: EventSink>(
    store: &GalexieStore,
    from: u32,
    to: u32,
    contracts: &[String],
    sink: &mut S,
) -> Result<Summary> {
    let mut summary = Summary::default();
    // Tracks corrupted/unreadable files already skipped so a follow-up resurvey
    // pass does not re-read or double-count them.
    let mut skipped_files = HashSet::new();
    // The next ledger to store. u64 so `to + 1` cannot overflow at u32::MAX.
    let mut next_expected = u64::from(from);
    // Every ledger before this one has been stored (or is missing from the store).
    let mut resume_from = next_expected;
    let mut pass = 0usize;

    while let Ok(pass_from) = u32::try_from(next_expected) {
        if pass_from > to {
            break;
        }
        if pass > 0 {
            tracing::info!(
                pass = pass + 1,
                from = pass_from,
                to,
                "resurveying Galexie store for files added during backfill"
            );
        }

        let files = store.iter_files_in_range(pass_from, to)?;
        let mut pass_files = 0usize;

        for file in files {
            let file = file?;
            if skipped_files.contains(&file.path) {
                continue;
            }
            let resume = |resume_from: u64| {
                format!(
                    "backfill stopped at {}; ledgers before {resume_from} are stored, \
                     resume with --from {resume_from} --to {to}",
                    file.path.display()
                )
            };
            let ledgers = match read_file(&file, pass_from, to) {
                Ok(ledgers) => ledgers,
                Err(err) => {
                    skipped_files.insert(file.path.clone());
                    summary.failed_files += 1;
                    tracing::warn!(
                        path = %file.path.display(),
                        from = file.from,
                        to = file.to,
                        failed_files = summary.failed_files,
                        error = %format!("{err:#}"),
                        "skipping corrupted or unreadable Galexie file"
                    );
                    continue;
                }
            };

            let mut events = Vec::new();
            let mut ledger_count = 0u64;
            for (ledger, meta) in ledgers {
                let sequence = u64::from(ledger);
                if sequence < next_expected {
                    tracing::debug!(
                        ledger,
                        path = %file.path.display(),
                        "skipping ledger already read from an earlier file"
                    );
                    continue;
                }
                warn_missing(next_expected, sequence - 1);
                let closed_at = ledger_closed_at(&meta).with_context(|| resume(resume_from))?;
                events.extend(
                    extract_events(&meta, ledger, &closed_at, contracts)
                        .with_context(|| resume(resume_from))?,
                );
                ledger_count += 1;
                next_expected = sequence + 1;
            }

            let outcome = if events.is_empty() {
                StoreOutcome::default()
            } else {
                sink.store(&events)
                    .await
                    .with_context(|| resume(resume_from))?
            };
            let stored = outcome.stored;
            let decode_errors = outcome.decode_errors;
            resume_from = next_expected;
            pass_files += 1;
            summary.files += 1;
            summary.ledgers += ledger_count;
            summary.events += events.len();
            summary.stored += stored;
            summary.decode_errors += decode_errors;
            if decode_errors > 0 {
                summary.file_decode_errors.push(FileDecodeErrors {
                    path: file.path.clone(),
                    decode_errors,
                });
            }
            tracing::info!(
                file = summary.files,
                path = %file.path.display(),
                ledgers = ledger_count,
                events = events.len(),
                stored,
                decode_errors,
                next_ledger = resume_from,
                "backfilled file"
            );
        }

        if pass_files == 0 {
            break;
        }
        pass += 1;
    }

    warn_missing(next_expected, u64::from(to));
    if summary.files == 0 && summary.failed_files > 0 {
        return Err(anyhow!(
            "backfill failed: all {} Galexie file(s) could not be read; \
             resume with --from {resume_from} --to {to}",
            summary.failed_files
        ));
    }
    Ok(summary)
}

fn warn_missing(first: u64, last: u64) {
    if first <= last {
        tracing::warn!(
            first,
            last,
            missing = last - first + 1,
            "no ledger metadata in the Galexie store for these ledgers"
        );
    }
}

const BACKFILL_USAGE: &str = "Usage: soroban-sql-sync backfill --from <ledger> --to <ledger>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackfillCommand {
    Help,
    Range { from: u32, to: u32 },
}

fn parse_ledger_flag(
    name: &str,
    slot: &mut Option<u32>,
    iter: &mut std::slice::Iter<'_, String>,
) -> Result<()> {
    if slot.is_some() {
        return Err(anyhow!("duplicate {name} flag\n{BACKFILL_USAGE}"));
    }
    let raw = iter
        .next()
        .ok_or_else(|| anyhow!("missing value for {name}\n{BACKFILL_USAGE}"))?;
    let parsed = raw
        .parse()
        .with_context(|| format!("{name} must be a ledger number\n{BACKFILL_USAGE}"))?;
    *slot = Some(parsed);
    Ok(())
}

fn parse_command(args: &[String]) -> Result<BackfillCommand> {
    let mut from = None;
    let mut to = None;
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(BackfillCommand::Help),
            "--from" => parse_ledger_flag("--from", &mut from, &mut iter)?,
            "--to" => parse_ledger_flag("--to", &mut to, &mut iter)?,
            other if other.starts_with('-') => {
                return Err(anyhow!("unknown flag: {other}\n{BACKFILL_USAGE}"));
            }
            other => {
                return Err(anyhow!("unexpected argument: {other}\n{BACKFILL_USAGE}"));
            }
        }
    }

    let from = from.ok_or_else(|| anyhow!("missing --from\n{BACKFILL_USAGE}"))?;
    let to = to.ok_or_else(|| anyhow!("missing --to\n{BACKFILL_USAGE}"))?;
    if from > to {
        return Err(anyhow!(
            "--from must be less than or equal to --to\n{BACKFILL_USAGE}"
        ));
    }

    Ok(BackfillCommand::Range { from, to })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_ids_use_the_rpc_toid_layout() {
        // ledger 1500, transaction order 3, operation 0: (1500 << 32) | (3 << 12).
        assert_eq!(event_id(1500, 3, 0, 1), "0000006442450956288-0000000001");
    }

    #[test]
    fn event_index_is_zero_based() {
        assert_eq!(event_id(1500, 3, 0, 0), "0000006442450956288-0000000000");
    }

    use stellar_xdr::{
        ContractEventType, ContractEventV0, ContractId, Hash, LedgerCloseMetaV1, OperationMetaV2,
        ReadXdr, ScVal, SorobanTransactionMeta, TransactionEvent, TransactionMetaV3,
        TransactionMetaV4, TransactionResultMeta, TransactionResultPair,
    };

    const LEDGER: u32 = 1500;

    fn contract(byte: u8) -> ContractId {
        ContractId(Hash([byte; 32]))
    }

    /// A contract event whose data is `tag`, so tests can tell events apart.
    fn event(contract_id: Option<ContractId>, tag: u32) -> ContractEvent {
        ContractEvent {
            contract_id,
            type_: ContractEventType::Contract,
            body: ContractEventBody::V0(ContractEventV0 {
                topics: Default::default(),
                data: ScVal::U32(tag),
            }),
            ..Default::default()
        }
    }

    fn staged(stage: TransactionEventStage, event: ContractEvent) -> TransactionEvent {
        TransactionEvent { stage, event }
    }

    fn v4(operations: Vec<Vec<ContractEvent>>, events: Vec<TransactionEvent>) -> TransactionMeta {
        TransactionMeta::V4(TransactionMetaV4 {
            operations: operations
                .into_iter()
                .map(|events| OperationMetaV2 {
                    events: events.try_into().unwrap(),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
            events: events.try_into().unwrap(),
            ..Default::default()
        })
    }

    fn v3(events: Option<Vec<ContractEvent>>) -> TransactionMeta {
        TransactionMeta::V3(TransactionMetaV3 {
            soroban_meta: events.map(|events| SorobanTransactionMeta {
                events: events.try_into().unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// A ledger whose transaction `i` has hash `[i + 1; 32]`.
    fn ledger(metas: Vec<TransactionMeta>) -> LedgerCloseMeta {
        LedgerCloseMeta::V1(LedgerCloseMetaV1 {
            tx_processing: metas
                .into_iter()
                .enumerate()
                .map(|(i, tx_apply_processing)| TransactionResultMeta {
                    result: TransactionResultPair {
                        transaction_hash: Hash([u8::try_from(i + 1).unwrap(); 32]),
                        ..Default::default()
                    },
                    tx_apply_processing,
                    ..Default::default()
                })
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
            ..Default::default()
        })
    }

    fn watched() -> Vec<String> {
        vec![contract(1).to_string()]
    }

    /// `(event id, tx hash, data tag)` of every extracted event, in order.
    fn extracted(meta: &LedgerCloseMeta, contracts: &[String]) -> Vec<(String, String, u32)> {
        extract_events(meta, LEDGER, "2025-01-01T00:00:00Z", contracts)
            .unwrap()
            .into_iter()
            .map(|raw| {
                let payload: serde_json::Value = serde_json::from_str(&raw.xdr_payload).unwrap();
                let value =
                    ScVal::from_xdr_base64(payload["value"].as_str().unwrap(), Limits::none())
                        .unwrap();
                let ScVal::U32(tag) = value else {
                    panic!("unexpected data {value:?}")
                };
                (raw.event_id, raw.tx_hash, tag)
            })
            .collect()
    }

    fn hash(tx: u8) -> String {
        Hash([tx; 32]).to_string()
    }

    #[test]
    fn v3_soroban_events_are_operation_zero_events() {
        let meta = ledger(vec![
            v3(None),
            v3(Some(vec![
                event(Some(contract(1)), 10),
                event(Some(contract(1)), 11),
            ])),
        ]);
        assert_eq!(
            extracted(&meta, &watched()),
            vec![
                (event_id(LEDGER, 2, 0, 0), hash(2), 10),
                (event_id(LEDGER, 2, 0, 1), hash(2), 11),
            ]
        );
    }

    #[test]
    fn v3_without_soroban_meta_yields_no_events() {
        let meta = ledger(vec![v3(None)]);
        assert!(extracted(&meta, &watched()).is_empty());
    }

    #[test]
    fn v4_operation_events_are_indexed_per_operation() {
        let meta = ledger(vec![v4(
            vec![
                vec![event(Some(contract(1)), 1), event(Some(contract(1)), 2)],
                vec![event(Some(contract(1)), 3)],
            ],
            vec![],
        )]);
        assert_eq!(
            extracted(&meta, &watched()),
            vec![
                (event_id(LEDGER, 1, 0, 0), hash(1), 1),
                (event_id(LEDGER, 1, 0, 1), hash(1), 2),
                (event_id(LEDGER, 1, 1, 0), hash(1), 3),
            ]
        );
    }

    #[test]
    fn v4_transaction_events_use_the_rpc_stage_cursors() {
        use TransactionEventStage::{AfterAllTxs, AfterTx, BeforeAllTxs};
        let c = || Some(contract(1));
        let meta = ledger(vec![
            v4(
                vec![vec![event(c(), 20)]],
                vec![
                    staged(AfterAllTxs, event(c(), 40)),
                    staged(AfterTx, event(c(), 30)),
                    staged(BeforeAllTxs, event(c(), 10)),
                    staged(AfterTx, event(c(), 31)),
                ],
            ),
            v4(
                vec![vec![event(c(), 21)]],
                vec![
                    staged(BeforeAllTxs, event(c(), 11)),
                    staged(AfterTx, event(c(), 32)),
                    staged(AfterAllTxs, event(c(), 41)),
                ],
            ),
        ]);
        assert_eq!(
            extracted(&meta, &watched()),
            vec![
                // Fee events before any transaction: ledger-wide index at (ledger, 0, 0).
                (event_id(LEDGER, 0, 0, 0), hash(1), 10),
                (event_id(LEDGER, 0, 0, 1), hash(2), 11),
                // Transaction 1: operation events, then AfterTx events indexed per transaction.
                (event_id(LEDGER, 1, 0, 0), hash(1), 20),
                (event_id(LEDGER, 1, AFTER_TX_OP, 0), hash(1), 30),
                (event_id(LEDGER, 1, AFTER_TX_OP, 1), hash(1), 31),
                // Transaction 2.
                (event_id(LEDGER, 2, 0, 0), hash(2), 21),
                (event_id(LEDGER, 2, AFTER_TX_OP, 0), hash(2), 32),
                // Refund events after all transactions: ledger-wide index.
                (event_id(LEDGER, AFTER_ALL_TXS_TX, 0, 0), hash(1), 40),
                (event_id(LEDGER, AFTER_ALL_TXS_TX, 0, 1), hash(2), 41),
            ]
        );
    }

    #[test]
    fn stage_cursors_sort_in_rpc_order() {
        let ids = [
            event_id(LEDGER, 0, 0, 1),
            event_id(LEDGER, 1, 0, 0),
            event_id(LEDGER, 1, AFTER_TX_OP, 0),
            event_id(LEDGER, 2, 0, 0),
            event_id(LEDGER, AFTER_ALL_TXS_TX, 0, 0),
            event_id(LEDGER + 1, 0, 0, 0),
        ];
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
    }

    #[test]
    fn unwatched_and_contractless_events_still_advance_indexes() {
        use TransactionEventStage::{AfterAllTxs, AfterTx, BeforeAllTxs};
        let meta = ledger(vec![
            v4(
                vec![vec![
                    event(None, 1),
                    event(Some(contract(2)), 2),
                    event(Some(contract(1)), 3),
                ]],
                vec![
                    staged(BeforeAllTxs, event(Some(contract(2)), 4)),
                    staged(AfterTx, event(None, 5)),
                    staged(AfterAllTxs, event(Some(contract(2)), 6)),
                ],
            ),
            v4(
                vec![],
                vec![
                    staged(BeforeAllTxs, event(Some(contract(1)), 7)),
                    staged(AfterTx, event(Some(contract(1)), 8)),
                    staged(AfterAllTxs, event(Some(contract(1)), 9)),
                ],
            ),
        ]);
        let mut events = extracted(&meta, &watched());
        events.sort();
        let mut expected = vec![
            (event_id(LEDGER, 0, 0, 1), hash(2), 7),
            (event_id(LEDGER, 1, 0, 2), hash(1), 3),
            (event_id(LEDGER, 2, AFTER_TX_OP, 0), hash(2), 8),
            (event_id(LEDGER, AFTER_ALL_TXS_TX, 0, 1), hash(2), 9),
        ];
        expected.sort();
        assert_eq!(events, expected);
    }

    #[test]
    fn pre_soroban_transactions_are_skipped() {
        let meta = ledger(vec![
            TransactionMeta::V2(Default::default()),
            v4(vec![vec![event(Some(contract(1)), 1)]], vec![]),
        ]);
        assert_eq!(
            extracted(&meta, &watched()),
            vec![(event_id(LEDGER, 2, 0, 0), hash(2), 1)]
        );
    }

    /// A ledger `sequence` with one transaction emitting one event for `contract_id` tagged `sequence`.
    fn ledger_with_event_for(sequence: u32, contract_id: &ContractId) -> LedgerCloseMeta {
        let mut meta = ledger(vec![v4(
            vec![vec![event(Some(contract_id.clone()), sequence)]],
            vec![],
        )]);
        let LedgerCloseMeta::V1(m) = &mut meta else {
            unreachable!()
        };
        m.ledger_header.header.ledger_seq = sequence;
        meta
    }

    fn ledger_with_event(sequence: u32) -> LedgerCloseMeta {
        ledger_with_event_for(sequence, &contract(1))
    }

    /// Records each stored batch as the data tags of its events.
    #[derive(Default)]
    struct RecordingSink(Vec<Vec<u32>>);

    impl EventSink for RecordingSink {
        async fn store(&mut self, events: &[RawEvent]) -> Result<StoreOutcome> {
            assert!(!events.is_empty(), "empty batch should not reach the sink");
            let tags = events
                .iter()
                .map(|raw| {
                    let payload: serde_json::Value = serde_json::from_str(&raw.xdr_payload)?;
                    let value = payload["value"].as_str().unwrap_or_default();
                    match ScVal::from_xdr_base64(value, Limits::none())? {
                        ScVal::U32(tag) => Ok(tag),
                        other => Err(anyhow!("unexpected data {other:?}")),
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            self.0.push(tags);
            Ok(StoreOutcome {
                stored: events.len() as u64,
                decode_errors: 0,
            })
        }
    }

    use crate::ingest::galexie::test_support::{write_metas, TempStore};

    const PARTITION: &str = "FFFFFF3F--192-255";

    fn write_ledgers_for(store: &TempStore, prefix: &str, ledgers: &[u32], contract_byte: u8) {
        let name = match ledgers {
            [one] => format!("{PARTITION}/{prefix}--{one}.xdr.zst"),
            _ => format!(
                "{PARTITION}/{prefix}--{}-{}.xdr.zst",
                ledgers[0],
                ledgers[ledgers.len() - 1]
            ),
        };
        let contract_id = contract(contract_byte);
        write_metas(
            &store.0,
            &name,
            ledgers
                .iter()
                .map(|l| ledger_with_event_for(*l, &contract_id))
                .collect(),
        );
    }

    fn write_ledgers(store: &TempStore, prefix: &str, ledgers: &[u32]) {
        write_ledgers_for(store, prefix, ledgers, 1);
    }

    #[tokio::test]
    async fn backfill_stores_one_batch_per_file_in_ledger_order() {
        let store = TempStore::new("backfill-stream");
        write_ledgers(&store, "FFFFFF3C", &[195, 196]);
        write_ledgers(&store, "FFFFFF3E", &[193, 194]);
        write_ledgers(&store, "FFFFFF3A", &[197]);

        let mut sink = RecordingSink::default();
        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            194,
            196,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(sink.0, vec![vec![194], vec![195, 196]]);
        assert_eq!(
            summary,
            Summary {
                files: 2,
                failed_files: 0,
                ledgers: 3,
                events: 3,
                stored: 3,
                decode_errors: 0,
                file_decode_errors: vec![],
            }
        );
    }

    #[tokio::test]
    async fn backfill_summary_counts_decode_errors_per_file() {
        struct DecodeErrorSink {
            per_call_errors: Vec<u64>,
            call: usize,
        }
        impl EventSink for DecodeErrorSink {
            async fn store(&mut self, events: &[RawEvent]) -> Result<StoreOutcome> {
                let decode_errors = self.per_call_errors[self.call];
                self.call += 1;
                Ok(StoreOutcome {
                    stored: events.len() as u64,
                    decode_errors,
                })
            }
        }

        let store = TempStore::new("backfill-decode-errors");
        write_ledgers(&store, "FFFFFF3F", &[192, 193]);
        write_ledgers(&store, "FFFFFF3D", &[194]);
        write_ledgers(&store, "FFFFFF3C", &[195, 196]);
        let mut sink = DecodeErrorSink {
            per_call_errors: vec![1, 0, 2],
            call: 0,
        };
        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            192,
            196,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(
            summary,
            Summary {
                files: 3,
                failed_files: 0,
                ledgers: 5,
                events: 5,
                stored: 5,
                decode_errors: 3,
                file_decode_errors: vec![
                    FileDecodeErrors {
                        path: store.0.join(PARTITION).join("FFFFFF3F--192-193.xdr.zst"),
                        decode_errors: 1,
                    },
                    FileDecodeErrors {
                        path: store.0.join(PARTITION).join("FFFFFF3C--195-196.xdr.zst"),
                        decode_errors: 2,
                    },
                ],
            }
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "needs PostgreSQL: set DATABASE_URL"]
    async fn repository_sink_counts_only_actual_decode_error_rows(pool: sqlx::PgPool) {
        let valid_transfer = serde_json::json!({
            "topic": ["AAAADwAAAAh0cmFuc2Zlcg=="],
            "value": "AAAAAwAAABk=",
        })
        .to_string();
        // A valid event whose contract named its topic "decode_error".
        let named_decode_error = serde_json::json!({
            "topic": ["AAAADwAAAAxkZWNvZGVfZXJyb3I="],
            "value": "AAAAAwAAAAE=",
        })
        .to_string();
        let make_raw = |event_id: &str, ledger_seq: u64, payload: &str| RawEvent {
            event_id: event_id.to_string(),
            ledger_seq,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            tx_hash: format!("tx-{event_id}"),
            contract_id: "CBACKFILL1".to_string(),
            xdr_payload: payload.to_string(),
        };

        let events = vec![
            make_raw("0000000200-0000000001", 200, &valid_transfer),
            make_raw("0000000200-0000000002", 200, "not-valid-xdr"),
            make_raw("0000000201-0000000001", 201, &named_decode_error),
            make_raw("0000000201-0000000002", 201, "{malformed"),
        ];

        let mut sink = RepositorySink {
            repository: EventRepository::new(pool.clone()),
            decoder: crate::ingest::decoder::XdrDecoder::new(),
        };
        let outcome = sink.store(&events).await.unwrap();
        assert_eq!(
            outcome,
            StoreOutcome {
                stored: 4,
                decode_errors: 2
            }
        );

        let db_decode_errors: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM contract_events
             WHERE event_type = 'decode_error' AND topics IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(db_decode_errors, 2);
    }

    #[tokio::test]
    async fn backfill_skips_corrupted_and_gzipped_files_and_continues() {
        let store = TempStore::new("backfill-corrupt-skip");
        write_ledgers(&store, "FFFFFF3E", &[193, 194]);
        let corrupt = store.0.join(PARTITION).join("FFFFFF3C--195-196.xdr.zst");
        std::fs::write(&corrupt, b"not zstd").unwrap();
        // Gzip magic header (0x1f 0x8b) in a `.xdr.zst` file cannot be zstd-decompressed.
        let gzipped = store.0.join(PARTITION).join("FFFFFF3A--197.xdr.zst");
        std::fs::write(&gzipped, [0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]).unwrap();
        write_ledgers(&store, "FFFFFF39", &[198, 199]);

        let mut sink = RecordingSink::default();
        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            193,
            199,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(sink.0, vec![vec![193, 194], vec![198, 199]]);
        assert_eq!(
            summary,
            Summary {
                files: 2,
                failed_files: 2,
                ledgers: 4,
                events: 4,
                stored: 4,
                decode_errors: 0,
                file_decode_errors: vec![],
            }
        );
    }

    #[tokio::test]
    async fn backfill_skips_corrupted_tail_file_without_double_counting() {
        let store = TempStore::new("backfill-corrupt-tail");
        write_ledgers(&store, "FFFFFF3E", &[193, 194]);
        let corrupt = store.0.join(PARTITION).join("FFFFFF3C--195-196.xdr.zst");
        std::fs::write(&corrupt, b"not zstd").unwrap();

        let mut sink = RecordingSink::default();
        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            193,
            196,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(sink.0, vec![vec![193, 194]]);
        assert_eq!(
            summary,
            Summary {
                files: 1,
                failed_files: 1,
                ledgers: 2,
                events: 2,
                stored: 2,
                decode_errors: 0,
                file_decode_errors: vec![],
            }
        );
    }

    #[tokio::test]
    async fn backfill_fails_when_every_file_is_corrupted() {
        let store = TempStore::new("backfill-all-corrupt");
        let partition = store.0.join(PARTITION);
        std::fs::create_dir_all(&partition).unwrap();
        std::fs::write(partition.join("FFFFFF3E--193-194.xdr.zst"), b"not zstd").unwrap();
        std::fs::write(partition.join("FFFFFF3C--195-196.xdr.zst"), b"also broken").unwrap();

        let mut sink = RecordingSink::default();
        let error = backfill_range(
            &GalexieStore::new(&store.0),
            193,
            196,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap_err();
        assert!(sink.0.is_empty());
        let message = format!("{error:#}");
        assert!(message.contains("all 2 Galexie file(s)"), "{message}");
        assert!(
            message.contains("resume with --from 193 --to 196"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn backfill_keeps_earlier_files_when_sink_store_fails() {
        struct FailingSecondSink {
            inner: RecordingSink,
            calls: usize,
        }
        impl EventSink for FailingSecondSink {
            async fn store(&mut self, events: &[RawEvent]) -> Result<StoreOutcome> {
                self.calls += 1;
                if self.calls == 2 {
                    return Err(anyhow!("database connection lost"));
                }
                self.inner.store(events).await
            }
        }

        let store = TempStore::new("backfill-sink-fail");
        write_ledgers(&store, "FFFFFF3E", &[193, 194]);
        write_ledgers(&store, "FFFFFF3C", &[195, 196]);

        let mut sink = FailingSecondSink {
            inner: RecordingSink::default(),
            calls: 0,
        };
        let error = backfill_range(
            &GalexieStore::new(&store.0),
            193,
            196,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap_err();
        assert_eq!(
            sink.inner.0,
            vec![vec![193, 194]],
            "the first file is already stored"
        );
        let message = format!("{error:#}");
        assert!(
            message.contains("resume with --from 195 --to 196"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn backfill_skips_ledgers_repeated_in_overlapping_files() {
        let store = TempStore::new("backfill-overlap");
        write_ledgers(&store, "FFFFFF3F", &[192, 193, 194]);
        write_ledgers(&store, "FFFFFF3E", &[193, 194, 195]);
        write_ledgers(&store, "FFFFFF37", &[200]);

        let mut sink = RecordingSink::default();
        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            192,
            201,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(sink.0, vec![vec![192, 193, 194], vec![195], vec![200]]);
        assert_eq!(summary.ledgers, 5);
    }

    #[tokio::test]
    async fn backfill_picks_up_tail_files_added_during_a_run() {
        struct AppendingSink {
            inner: RecordingSink,
            on_first_store: Option<Box<dyn FnOnce() + Send>>,
        }

        impl EventSink for AppendingSink {
            async fn store(&mut self, events: &[RawEvent]) -> Result<StoreOutcome> {
                let stored = self.inner.store(events).await?;
                if let Some(callback) = self.on_first_store.take() {
                    callback();
                }
                Ok(stored)
            }
        }

        let store = TempStore::new("backfill-live-append");
        write_ledgers(&store, "FFFFFF3E", &[193, 194]);

        let store_root = store.0.clone();
        let mut sink = AppendingSink {
            inner: RecordingSink::default(),
            on_first_store: Some(Box::new(move || {
                let appended = TempStore(store_root);
                // Add an overlapping batch file in the existing partition and a new
                // file in a newly created partition while the first pass is running.
                write_ledgers(&appended, "FFFFFF3D", &[194, 195]);
                write_metas(
                    &appended.0,
                    "FFFFFF00--196-255/FFFFFF3B--196-196.xdr.zst",
                    vec![ledger_with_event(196)],
                );
                std::mem::forget(appended);
            })),
        };

        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            193,
            196,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(sink.inner.0, vec![vec![193, 194], vec![195], vec![196]]);
        assert_eq!(
            summary,
            Summary {
                files: 3,
                failed_files: 0,
                ledgers: 4,
                events: 4,
                stored: 4,
                decode_errors: 0,
                file_decode_errors: vec![],
            }
        );
    }

    #[tokio::test]
    async fn backfill_stops_rescanning_when_no_new_tail_files_appear() {
        let store = TempStore::new("backfill-tail-gap");
        write_ledgers(&store, "FFFFFF3E", &[193, 194]);

        let mut sink = RecordingSink::default();
        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            193,
            200,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(sink.0, vec![vec![193, 194]]);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.ledgers, 2);
    }

    /// Backfill ids, hashes, contracts, topics and data for a real testnet
    /// ledger equal the RPC `getEvents` response for that ledger (#141).
    #[test]
    fn testnet_ledger_event_ids_match_get_events() {
        let ledger: serde_json::Value = serde_json::from_str(include_str!(
            "../../fixtures/backfill/testnet-ledger-6321027/getLedgers-entry.json"
        ))
        .unwrap();
        let rpc: serde_json::Value = serde_json::from_str(include_str!(
            "../../fixtures/backfill/testnet-ledger-6321027/getEvents.json"
        ))
        .unwrap();
        let sequence = u32::try_from(ledger["sequence"].as_u64().unwrap()).unwrap();
        let meta = LedgerCloseMeta::from_xdr_base64(
            ledger["metadataXdr"].as_str().unwrap(),
            Limits::none(),
        )
        .unwrap();
        let rpc_events = rpc["events"].as_array().unwrap();

        // Every contract with an event in the ledger is watched.
        let mut contracts: Vec<String> = rpc_events
            .iter()
            .map(|e| e["contractId"].as_str().unwrap().to_string())
            .collect();
        contracts.sort();
        contracts.dedup();

        let closed_at = ledger_closed_at(&meta).unwrap();
        let extracted: Vec<serde_json::Value> =
            extract_events(&meta, sequence, &closed_at, &contracts)
                .unwrap()
                .into_iter()
                .map(|raw| {
                    let payload: serde_json::Value =
                        serde_json::from_str(&raw.xdr_payload).unwrap();
                    serde_json::json!({
                        "id": raw.event_id,
                        "ledger": raw.ledger_seq,
                        "ledgerClosedAt": raw.ledger_closed_at,
                        "txHash": raw.tx_hash,
                        "contractId": raw.contract_id,
                        "topic": payload["topic"],
                        "value": payload["value"],
                    })
                })
                .collect();
        let expected: Vec<serde_json::Value> = rpc_events
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": e["id"],
                    "ledger": e["ledger"],
                    "ledgerClosedAt": e["ledgerClosedAt"],
                    "txHash": e["txHash"],
                    "contractId": e["contractId"],
                    "topic": e["topic"],
                    "value": e["value"],
                })
            })
            .collect();

        assert_eq!(expected.len(), 18);
        assert_eq!(extracted, expected);
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_backfill_range() {
        assert_eq!(
            parse_command(&args(&["--from", "10", "--to", "12"])).unwrap(),
            BackfillCommand::Range { from: 10, to: 12 }
        );
        assert_eq!(
            parse_command(&args(&["--to", "12", "--from", "10"])).unwrap(),
            BackfillCommand::Range { from: 10, to: 12 }
        );
    }

    #[test]
    fn supports_help_flags() {
        for flag in ["--help", "-h"] {
            assert_eq!(
                parse_command(&args(&[flag])).unwrap(),
                BackfillCommand::Help
            );
        }
    }

    #[tokio::test]
    async fn backfill_does_not_call_sink_for_files_without_watched_events() {
        let store = TempStore::new("backfill-empty-batches");
        write_ledgers(&store, "FFFFFF3E", &[193]);
        write_ledgers_for(&store, "FFFFFF3D", &[194, 195], 2);
        write_ledgers(&store, "FFFFFF3A", &[196]);

        let mut sink = RecordingSink::default();
        let summary = backfill_range(
            &GalexieStore::new(&store.0),
            193,
            196,
            &watched(),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(sink.0, vec![vec![193], vec![196]]);
        assert_eq!(
            summary,
            Summary {
                files: 3,
                failed_files: 0,
                ledgers: 4,
                events: 2,
                stored: 2,
                decode_errors: 0,
                file_decode_errors: vec![],
            }
        );
    }

    #[test]
    fn rejects_invalid_backfill_arguments() {
        let cases = [
            (vec!["--from", "1", "--to", "2", "--bogus"], "unknown flag"),
            (
                vec!["--from", "1", "--to", "2", "extra"],
                "unexpected argument",
            ),
            (
                vec!["--from", "1", "--from", "2", "--to", "3"],
                "duplicate --from",
            ),
            (
                vec!["--from", "1", "--to", "2", "--to", "3"],
                "duplicate --to",
            ),
            (vec!["--to", "2"], "missing --from"),
            (vec!["--from", "1"], "missing --to"),
            (vec!["--from"], "missing value for --from"),
            (vec!["--from", "1", "--to"], "missing value for --to"),
            (
                vec!["--from", "abc", "--to", "2"],
                "--from must be a ledger number",
            ),
            (
                vec!["--from", "20", "--to", "10"],
                "--from must be less than or equal to --to",
            ),
        ];

        for (input, expected) in cases {
            let err = parse_command(&args(&input)).unwrap_err().to_string();
            assert!(err.contains(expected), "{input:?}: {err}");
            assert!(err.contains(BACKFILL_USAGE), "{input:?}: {err}");
        }
    }
}
