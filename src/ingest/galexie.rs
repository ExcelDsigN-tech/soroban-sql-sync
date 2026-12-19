//! Reader for SEP-54/Galexie ledger metadata stores.

use anyhow::{anyhow, Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
};
use stellar_xdr::{LedgerCloseMeta, LedgerCloseMetaBatch, Limits, ReadXdr};

#[derive(Clone, Debug)]
pub struct GalexieStore {
    root: PathBuf,
}

impl GalexieStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn from_config(config: &crate::config::Config) -> Option<Self> {
        config.galexie_dir.clone().map(Self::new)
    }

    /// The store's ledger files that overlap the inclusive range, ordered by
    /// first ledger. Only file names are read; nothing is decompressed.
    pub fn files_in_range(&self, from: u32, to: u32) -> Result<Vec<LedgerFile>> {
        if from > to {
            return Err(anyhow!("from ledger must not exceed to ledger"));
        }
        let mut files = Vec::new();
        collect_files(&self.root, from, to, &mut files)?;
        files.sort_by(|a, b| (a.from, a.to, &a.path).cmp(&(b.from, b.to, &b.path)));
        Ok(files)
    }

    /// Reads all ledgers in the inclusive range, ordered by ledger sequence.
    ///
    /// This holds the whole range in memory. Backfill streams it instead,
    /// with [`files_in_range`](Self::files_in_range) and [`read_file`].
    pub fn read_range(&self, from: u32, to: u32) -> Result<Vec<(u32, LedgerCloseMeta)>> {
        let mut ledgers = Vec::new();
        for file in self.files_in_range(from, to)? {
            ledgers.extend(read_file(&file, from, to)?);
        }
        ledgers.sort_by_key(|(sequence, _)| *sequence);
        Ok(ledgers)
    }
}

/// One `.xdr.zst` file of a Galexie store and the ledgers its name says it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerFile {
    pub path: PathBuf,
    pub from: u32,
    pub to: u32,
}

/// Decodes one Galexie file and returns its ledgers inside the inclusive
/// range, ordered by ledger sequence.
pub fn read_file(file: &LedgerFile, from: u32, to: u32) -> Result<Vec<(u32, LedgerCloseMeta)>> {
    let path = &file.path;
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let decoded = zstd::decode_all(bytes.as_slice())
        .with_context(|| format!("decompress {}", path.display()))?;
    let batch = LedgerCloseMetaBatch::from_xdr(&decoded, Limits::none())
        .with_context(|| format!("decode {}", path.display()))?;
    let mut ledgers: Vec<(u32, LedgerCloseMeta)> = batch
        .ledger_close_metas
        .into_vec()
        .into_iter()
        .map(|meta| (ledger_sequence(&meta), meta))
        .filter(|(ledger, _)| (from..=to).contains(ledger))
        .collect();
    ledgers.sort_by_key(|(sequence, _)| *sequence);
    Ok(ledgers)
}

fn collect_files(root: &Path, from: u32, to: u32, output: &mut Vec<LedgerFile>) -> Result<()> {
    for entry in
        fs::read_dir(root).with_context(|| format!("read Galexie store {}", root.display()))?
    {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(&path, from, to, output)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("zst") {
            let Some((file_from, file_to)) = file_range(&path) else {
                tracing::warn!(
                    path = %path.display(),
                    "skipping .zst file whose name is not a SEP-54 ledger file name \
                     (<hex>--<ledger>.xdr.zst or <hex>--<start>-<end>.xdr.zst)"
                );
                continue;
            };
            if file_to >= from && file_from <= to {
                output.push(LedgerFile {
                    path,
                    from: file_from,
                    to: file_to,
                });
            }
        }
    }
    Ok(())
}

/// The ledger range in a SEP-54 file name: `<hex>--<ledger>.xdr.zst` for one
/// ledger per file (Galexie's default) or `<hex>--<start>-<end>.xdr.zst`.
/// The hex prefix is the inverted sequence Galexie uses to sort newest first.
fn file_range(path: &Path) -> Option<(u32, u32)> {
    let name = path.file_name()?.to_str()?.strip_suffix(".xdr.zst")?;
    let (prefix, range) = name.split_once("--")?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let number = |text: &str| -> Option<u32> {
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    };
    let (from, to) = match range.split_once('-') {
        Some((start, end)) => (number(start)?, number(end)?),
        None => {
            let ledger = number(range)?;
            (ledger, ledger)
        }
    };
    (from <= to).then_some((from, to))
}

fn ledger_sequence(meta: &LedgerCloseMeta) -> u32 {
    match meta {
        LedgerCloseMeta::V0(meta) => meta.ledger_header.header.ledger_seq,
        LedgerCloseMeta::V1(meta) => meta.ledger_header.header.ledger_seq,
        LedgerCloseMeta::V2(meta) => meta.ledger_header.header.ledger_seq,
    }
}

/// Helpers for tests that need a Galexie store on disk.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use stellar_xdr::{LedgerCloseMetaV1, WriteXdr};

    /// A fresh directory under the system temp dir, removed on drop.
    pub struct TempStore(pub PathBuf);

    impl TempStore {
        pub fn new(name: &str) -> Self {
            let unique = format!(
                "soroban-sql-sync-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let dir = std::env::temp_dir().join(unique);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn meta(ledger: u32) -> LedgerCloseMeta {
        let mut meta = LedgerCloseMetaV1::default();
        meta.ledger_header.header.ledger_seq = ledger;
        LedgerCloseMeta::V1(meta)
    }

    /// Writes a Galexie batch file holding empty ledgers `ledgers` at `relative`.
    pub fn write_batch(root: &Path, relative: &str, ledgers: &[u32]) {
        write_metas(
            root,
            relative,
            ledgers.iter().map(|ledger| meta(*ledger)).collect(),
        );
    }

    /// Writes a Galexie batch file holding `metas` at `relative`.
    pub fn write_metas(root: &Path, relative: &str, metas: Vec<LedgerCloseMeta>) {
        let batch = LedgerCloseMetaBatch {
            start_sequence: ledger_sequence(metas.first().unwrap()),
            end_sequence: ledger_sequence(metas.last().unwrap()),
            ledger_close_metas: metas.try_into().unwrap(),
        };
        let xdr = batch.to_xdr(Limits::none()).unwrap();
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, zstd::encode_all(xdr.as_slice(), 0).unwrap()).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{write_batch, TempStore};
    use super::*;

    #[test]
    fn parses_one_ledger_per_file_names() {
        assert_eq!(
            file_range(Path::new("FFFF05FE--64000-127999/FFF85EDF--500000.xdr.zst")),
            Some((500000, 500000))
        );
    }

    #[test]
    fn parses_ranged_file_names() {
        assert_eq!(
            file_range(Path::new(
                "FFFF05FE--64000-127999/FFF85EDF--500000-500063.xdr.zst"
            )),
            Some((500000, 500063))
        );
    }

    #[test]
    fn rejects_names_that_are_not_sep54() {
        for name in [
            "not-a-ledger.txt",
            "FFF85EDF-500000.xdr.zst",
            "--500000.xdr.zst",
            "0xFFF85EDF--500000.xdr.zst",
            "FFF85EDF--.xdr.zst",
            "FFF85EDF--500000-.xdr.zst",
            "FFF85EDF---500000.xdr.zst",
            "FFF85EDF--500063-500000.xdr.zst",
            "FFF85EDF--+5.xdr.zst",
            "FFF85EDF--500000.xdr",
        ] {
            assert_eq!(file_range(Path::new(name)), None, "{name}");
        }
    }

    fn sequences(ledgers: &[(u32, LedgerCloseMeta)]) -> Vec<u32> {
        ledgers.iter().map(|(ledger, _)| *ledger).collect()
    }

    #[test]
    fn lists_only_files_overlapping_the_range_in_ledger_order() {
        let store = TempStore::new("files-in-range");
        let partition = "FFFF05FE--64000-127999";
        write_batch(
            &store.0,
            &format!("{partition}/FFFF05BC--64067.xdr.zst"),
            &[64067],
        );
        write_batch(
            &store.0,
            &format!("{partition}/FFFF05BE--64065.xdr.zst"),
            &[64065],
        );
        write_batch(
            &store.0,
            &format!("{partition}/FFFF05BD--64066.xdr.zst"),
            &[64066],
        );
        write_batch(
            &store.0,
            &format!("{partition}/FFFF05BB--64068.xdr.zst"),
            &[64068],
        );
        fs::write(store.0.join(partition).join("README.zst"), b"").unwrap();

        let files = GalexieStore::new(&store.0)
            .files_in_range(64066, 64067)
            .unwrap();
        let ranges: Vec<(u32, u32)> = files.iter().map(|f| (f.from, f.to)).collect();
        assert_eq!(ranges, vec![(64066, 64066), (64067, 64067)]);
    }

    #[test]
    fn reads_one_ledger_per_file_stores() {
        let store = TempStore::new("single-ledger");
        for (prefix, ledger) in [
            ("FFF85EDF", 500000),
            ("FFF85EDE", 500001),
            ("FFF85EDD", 500002),
        ] {
            write_batch(
                &store.0,
                &format!("FFF85FFF--499968-500031/{prefix}--{ledger}.xdr.zst"),
                &[ledger],
            );
        }
        let ledgers = GalexieStore::new(&store.0)
            .read_range(500000, 500001)
            .unwrap();
        assert_eq!(sequences(&ledgers), vec![500000, 500001]);
    }

    #[test]
    fn read_file_trims_a_ranged_file_to_the_requested_range() {
        let store = TempStore::new("ranged");
        write_batch(
            &store.0,
            "FFF85FFF--499968-500031/FFF85EDF--500000-500003.xdr.zst",
            &[500000, 500001, 500002, 500003],
        );
        let files = GalexieStore::new(&store.0)
            .files_in_range(500001, 500002)
            .unwrap();
        assert_eq!(files.len(), 1);
        let ledgers = read_file(&files[0], 500001, 500002).unwrap();
        assert_eq!(sequences(&ledgers), vec![500001, 500002]);
    }

    #[test]
    fn rejects_an_inverted_range() {
        let store = TempStore::new("inverted");
        assert!(GalexieStore::new(&store.0).files_in_range(2, 1).is_err());
    }
}
