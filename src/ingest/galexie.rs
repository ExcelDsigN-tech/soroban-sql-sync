//! Reader for SEP-54/Galexie ledger metadata stores.

use anyhow::{anyhow, Context, Result};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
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

    /// The store's ledger files that overlap the inclusive range, ordered by
    /// first ledger. Only file names are read; nothing is decompressed.
    #[cfg(test)]
    pub fn files_in_range(&self, from: u32, to: u32) -> Result<Vec<LedgerFile>> {
        self.iter_files_in_range(from, to)?.collect()
    }

    /// Visits overlapping files in ledger order without collecting them first.
    pub fn iter_files_in_range(&self, from: u32, to: u32) -> Result<FilesInRange> {
        if from > to {
            return Err(anyhow!("from ledger must not exceed to ledger"));
        }
        Ok(FilesInRange {
            root: self.root.clone(),
            from,
            to,
            listing_limit: LISTING_LIMIT,
            listings: None,
            exhausted: None,
        })
    }

    /// Reads all ledgers in the inclusive range, ordered by ledger sequence.
    ///
    /// This holds the whole range in memory. Backfill streams it instead,
    /// with [`files_in_range`](Self::files_in_range) and [`read_file`].
    #[cfg(test)]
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

/// Most file names held for one directory. Above the 64,000 files Galexie puts
/// in a partition by default, so such a partition is listed in one read.
const LISTING_LIMIT: usize = 1 << 16;

/// Iterator over overlapping Galexie files in ledger order.
///
/// The first step surveys the store, reading every directory once and keeping
/// only the first matching file of each. Directories are then merged: one is
/// listed when its first file is due, so the order holds for any layout, even
/// if directories overlap or their names do not match their content. Nothing
/// relies on the order `read_dir` returns entries in, or on names sorting by
/// ledger (Galexie's inverted hex prefixes sort newest first).
///
/// A directory holding `n` matching files is read `1 + ceil((n - 1) / LISTING_LIMIT)`
/// times, however many files the rest of the store has. Memory is bounded by one
/// entry per directory with matching files, plus up to `LISTING_LIMIT` entries for
/// each directory being merged at that moment. In Galexie's layout partitions do
/// not overlap, so that is one directory at a time.
///
/// A single iteration surveys the store once, so files added after the survey
/// starts are not yielded by that iterator. [`crate::ingest::backfill`] runs
/// follow-up iterations over `next_expected..=to` to pick up tail files added
/// while a backfill is running; files added behind `next_expected` to fill an
/// earlier gap require a targeted rerun.
pub struct FilesInRange {
    root: PathBuf,
    from: u32,
    to: u32,
    listing_limit: usize,
    /// Directories with files left, smallest next file first. `None` before the survey.
    listings: Option<BinaryHeap<Reverse<Listing>>>,
    /// The directory of the last file returned, when its listing ran out but
    /// the directory has more files. Read again on the next step.
    exhausted: Option<FileKey>,
}

/// A matching file, ordered by first ledger, then last ledger, then path.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct FileKey {
    from: u32,
    to: u32,
    path: PathBuf,
}

/// The next files of one directory, in order and never empty. Listings compare
/// by `files` first, so by their next file.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Listing {
    files: VecDeque<FileKey>,
    /// Whether the directory has files after these.
    more: bool,
}

impl Iterator for FilesInRange {
    type Item = Result<LedgerFile>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_file().transpose()
    }
}

impl FilesInRange {
    /// State changes only once the reads it depends on succeed, so after an
    /// error the next call tries the same read again instead of skipping files.
    fn next_file(&mut self) -> Result<Option<LedgerFile>> {
        if self.listings.is_none() {
            let mut listings = BinaryHeap::new();
            self.survey(&self.root, &mut listings)?;
            self.listings = Some(listings);
        }
        let refill = match &self.exhausted {
            Some(last) => self.list_after(last)?,
            None => None,
        };
        self.exhausted = None;

        let Some(listings) = self.listings.as_mut() else {
            return Ok(None);
        };
        listings.extend(refill.map(Reverse));
        let Some(Reverse(mut listing)) = listings.pop() else {
            return Ok(None);
        };
        let Some(file) = listing.files.pop_front() else {
            return Ok(None);
        };
        if !listing.files.is_empty() {
            listings.push(Reverse(listing));
        } else if listing.more {
            self.exhausted = Some(file.clone());
        }
        Ok(Some(LedgerFile {
            path: file.path,
            from: file.from,
            to: file.to,
        }))
    }

    /// Adds the first matching file of `dir` and of every directory below it.
    fn survey(&self, dir: &Path, listings: &mut BinaryHeap<Reverse<Listing>>) -> Result<()> {
        let mut first: Option<FileKey> = None;
        let mut more = false;
        for entry in read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                self.survey(&path, listings)?;
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("zst") {
                continue;
            }
            if file_range(&path).is_none() {
                tracing::warn!(
                    path = %path.display(),
                    "skipping .zst file whose name is not a SEP-54 ledger file name \
                     (<hex>--<ledger>.xdr.zst or <hex>--<start>-<end>.xdr.zst)"
                );
            }
            let Some(file) = self.matching(path) else {
                continue;
            };
            more |= first.is_some();
            if first.as_ref().is_none_or(|current| file < *current) {
                first = Some(file);
            }
        }
        listings.extend(first.map(|file| {
            Reverse(Listing {
                files: VecDeque::from([file]),
                more,
            })
        }));
        Ok(())
    }

    /// The next `listing_limit` matching files after `last` in its directory.
    fn list_after(&self, last: &FileKey) -> Result<Option<Listing>> {
        let Some(dir) = last.path.parent() else {
            return Ok(None);
        };
        // Largest on top, to drop it when a smaller file turns up.
        let mut files = BinaryHeap::new();
        let mut more = false;
        for entry in read_dir(dir)? {
            let Some(file) = self.matching(entry?.path()) else {
                continue;
            };
            if file <= *last || file.path.is_dir() {
                continue;
            }
            files.push(file);
            if files.len() > self.listing_limit {
                files.pop();
                more = true;
            }
        }
        let files = VecDeque::from(files.into_sorted_vec());
        Ok((!files.is_empty()).then_some(Listing { files, more }))
    }

    fn matching(&self, path: PathBuf) -> Option<FileKey> {
        let (from, to) = file_range(&path)?;
        (to >= self.from && from <= self.to).then_some(FileKey { from, to, path })
    }
}

fn read_dir(dir: &Path) -> Result<fs::ReadDir> {
    #[cfg(test)]
    tests::DIR_READS.with_borrow_mut(|reads| reads.push(dir.to_path_buf()));
    fs::read_dir(dir).with_context(|| format!("read Galexie store {}", dir.display()))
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
    use std::cell::RefCell;

    thread_local! {
        /// Every directory read on this test's thread, in order.
        pub(super) static DIR_READS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }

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

    /// Creates empty files; the iterator only reads names.
    fn touch(store: &TempStore, names: &[&str]) {
        for name in names {
            let path = store.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"").unwrap();
        }
    }

    fn files(store: &TempStore, from: u32, to: u32) -> FilesInRange {
        GalexieStore::new(&store.0)
            .iter_files_in_range(from, to)
            .unwrap()
    }

    /// The files' paths relative to the store.
    fn names(store: &TempStore, files: FilesInRange) -> Vec<String> {
        files
            .map(|file| {
                let path = file.unwrap().path;
                let relative = path.strip_prefix(&store.0).unwrap();
                relative.to_str().unwrap().to_string()
            })
            .collect()
    }

    fn galexie_name(ledger: u32) -> String {
        format!("{:08X}--{ledger}.xdr.zst", u32::MAX - ledger)
    }

    /// Galexie's prefixes sort newest first, so name order is the reverse of
    /// ledger order both for partitions and for the files inside them.
    #[test]
    fn iterates_in_ledger_order_across_subdirectories() {
        let store = TempStore::new("iter-order");
        let partitions = ["FFFFFFFF--0-63", "FFFFFFBF--64-127", "FFFFFF7F--128-191"];
        let expected: Vec<String> = [0, 1, 63, 64, 65, 127, 128, 190]
            .map(|ledger| {
                let partition = partitions[ledger as usize / 64];
                format!("{partition}/{}", galexie_name(ledger))
            })
            .to_vec();
        let mut by_name: Vec<&str> = expected.iter().map(String::as_str).collect();
        by_name.sort_unstable();
        assert_ne!(by_name, expected, "name order is not ledger order");
        touch(&store, &by_name);

        assert_eq!(names(&store, files(&store, 0, u32::MAX)), expected);
        assert_eq!(names(&store, files(&store, 63, 128)), expected[2..7]);
        assert_eq!(names(&store, files(&store, 1000, 2000)), [""; 0]);
    }

    #[test]
    fn iterates_files_at_mixed_depths_and_in_misnamed_directories() {
        let store = TempStore::new("iter-depths");
        touch(
            &store,
            &[
                "FFFFFFFA--5.xdr.zst",
                "nested/deeper/FFFFFFFC--3.xdr.zst",
                "nested/FFFFFFF9--6.xdr.zst",
                // Ledger 4 is outside the range this directory claims.
                "FFFFFFBF--64-127/FFFFFFFB--4.xdr.zst",
                "FFFFFFBF--64-127/FFFFFFBF--64.xdr.zst",
            ],
        );
        assert_eq!(
            names(&store, files(&store, 0, 100)),
            [
                "nested/deeper/FFFFFFFC--3.xdr.zst",
                "FFFFFFBF--64-127/FFFFFFFB--4.xdr.zst",
                "FFFFFFFA--5.xdr.zst",
                "nested/FFFFFFF9--6.xdr.zst",
                "FFFFFFBF--64-127/FFFFFFBF--64.xdr.zst",
            ]
        );
    }

    #[test]
    fn iterates_overlapping_files_by_start_then_end_then_path() {
        let store = TempStore::new("iter-overlap");
        touch(
            &store,
            &[
                "b/FFFFFFF5--10-19.xdr.zst",
                "a/FFFFFFF5--10-19.xdr.zst",
                "b/FFFFFFF5--10-14.xdr.zst",
                "a/FFFFFFF0--15-24.xdr.zst",
                "b/FFFFFFFF--0-100.xdr.zst",
                "a/FFFFFFFF--0-9.xdr.zst",
                "a/FFFFFFE6--25-30.xdr.zst",
            ],
        );
        assert_eq!(
            names(&store, files(&store, 10, 24)),
            [
                "b/FFFFFFFF--0-100.xdr.zst",
                "b/FFFFFFF5--10-14.xdr.zst",
                "a/FFFFFFF5--10-19.xdr.zst",
                "b/FFFFFFF5--10-19.xdr.zst",
                "a/FFFFFFF0--15-24.xdr.zst",
            ]
        );
    }

    #[test]
    fn iterator_skips_names_that_are_not_ledger_files() {
        let store = TempStore::new("iter-invalid");
        touch(
            &store,
            &[
                ".config.json",
                "p/README.zst",
                "p/FFFFFFFE-1.xdr.zst",
                "p/FFFFFFFC--3-2.xdr.zst",
                "p/FFFFFFFD--2.xdr.zst.tmp",
                "p/FFFFFFFD--2.xdr.zst",
                "p/FFFFFFFB--4.xdr.zst",
            ],
        );
        // A directory that is named like a ledger file is still a directory.
        touch(&store, &["p/FFFFFFFC--3.xdr.zst/FFFFFFFA--5.xdr.zst"]);
        assert_eq!(
            names(&store, files(&store, 0, 10)),
            [
                "p/FFFFFFFD--2.xdr.zst",
                "p/FFFFFFFB--4.xdr.zst",
                "p/FFFFFFFC--3.xdr.zst/FFFFFFFA--5.xdr.zst",
            ]
        );
    }

    // Missing directories, unlike permissions, also fail when running as root.
    #[test]
    fn iterator_reports_a_store_it_cannot_read() {
        let store = TempStore::new("iter-unreadable");
        let not_a_directory = store.0.join("file");
        fs::write(&not_a_directory, b"").unwrap();
        for root in [store.0.join("missing"), not_a_directory] {
            let mut files = GalexieStore::new(&root).iter_files_in_range(0, 1).unwrap();
            // The error repeats, so a caller that goes on cannot mistake it for the end.
            for _ in 0..2 {
                let error = files.next().unwrap().unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!("read Galexie store {}", root.display())
                );
            }
        }
    }

    #[test]
    fn iterator_reports_a_directory_lost_midway_and_resumes_after_it_returns() {
        let store = TempStore::new("iter-lost");
        touch(&store, &["p/FFFFFFFE--1.xdr.zst", "p/FFFFFFFD--2.xdr.zst"]);
        let partition = store.0.join("p");
        let moved = store.0.join("moved");
        let mut files = files(&store, 0, 10);

        assert_eq!(files.next().unwrap().unwrap().from, 1);
        fs::rename(&partition, &moved).unwrap();
        for _ in 0..2 {
            let error = files.next().unwrap().unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("read Galexie store {}", partition.display())
            );
        }
        fs::rename(&moved, &partition).unwrap();
        assert_eq!(files.next().unwrap().unwrap().from, 2);
        assert!(files.next().is_none());
        assert!(files.next().is_none());
    }

    #[test]
    fn reads_each_directory_a_fixed_number_of_times() {
        let store = TempStore::new("iter-reads");
        let partitions = ["FFFFFFFF--0-63", "FFFFFFBF--64-127", "FFFFFF7F--128-191"];
        for ledger in 0..192 {
            let partition = partitions[ledger as usize / 64];
            touch(&store, &[&format!("{partition}/{}", galexie_name(ledger))]);
        }
        let reads_for = |from, to| {
            DIR_READS.take();
            let count = files(&store, from, to).map(Result::unwrap).count();
            let reads = DIR_READS.take();
            let of = |dir: PathBuf| reads.iter().filter(|read| **read == dir).count();
            let per_partition = partitions.map(|partition| of(store.0.join(partition)));
            (count, of(store.0.clone()), per_partition)
        };
        // One survey of the store, then one listing per partition in the range.
        assert_eq!(reads_for(0, 191), (192, 1, [2, 2, 2]));
        assert_eq!(reads_for(70, 80), (11, 1, [1, 2, 1]));
        assert_eq!(reads_for(70, 70), (1, 1, [1, 1, 1]));
    }

    /// Any limit gives the same files in the same order, holds no more names
    /// than it allows per directory, and costs `1 + ceil((n - 1) / limit)` reads.
    #[test]
    fn listing_limit_bounds_memory_without_changing_the_order() {
        let store = TempStore::new("iter-limit");
        let expected: Vec<u32> = (0..50).collect();
        for ledger in &expected {
            // Interleaved, so both directories are merged throughout.
            let dir = if ledger % 2 == 0 { "even" } else { "odd" };
            touch(&store, &[&format!("{dir}/{}", galexie_name(*ledger))]);
        }
        for limit in [1, 2, 7, 23, 24, 25, 100] {
            DIR_READS.take();
            let mut files = files(&store, 0, 100);
            files.listing_limit = limit;
            let mut order = Vec::new();
            while let Some(file) = files.next() {
                order.push(file.unwrap().from);
                for Reverse(listing) in files.listings.as_ref().unwrap() {
                    assert!(listing.files.len() <= limit);
                }
            }
            assert_eq!(order, expected, "limit {limit}");
            let reads = DIR_READS.take().len();
            assert_eq!(
                reads,
                1 + 2 * (1 + 24_usize.div_ceil(limit)),
                "limit {limit}"
            );
        }
    }
}
