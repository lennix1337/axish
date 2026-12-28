//! What a repeated or a new search of a kept file list can skip: the files that cannot hold a
//! literal of the pattern, and the whole search when nothing that it read has changed.
//!
//! Both rest on the guarantees of the caches below. A kept list is one value until a name or an
//! ignore rule changes, and while [`axish_win32::file_cache::FileCache::version`] counts no removal,
//! every content that was handed out is what the disk holds.

use std::any::Any;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::thread;

use axish_win32::file_cache::Cached;

use crate::walk_cache::Contents;

trait ContentSource {
    fn drive(&self) -> (u32, u64);
    fn version(&self) -> (u64, u64);
    fn get(&self, path: &Path) -> Option<Arc<Cached>>;
}

impl ContentSource for Contents {
    fn drive(&self) -> (u32, u64) {
        Contents::drive(self)
    }

    fn version(&self) -> (u64, u64) {
        Contents::version(self)
    }

    fn get(&self, path: &Path) -> Option<Arc<Cached>> {
        Contents::get(self, path)
    }
}

fn same_cached(a: &Option<Arc<Cached>>, b: &Option<Arc<Cached>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// A kept file list, held so that no other list can come to have its address.
pub(crate) type List = Arc<dyn Any + Send + Sync>;

fn address(list: &List) -> usize {
    Arc::as_ptr(list).cast::<u8>() as usize
}

/// Rows of the table of the small files.
const ROWS_LOG2: u32 = 13;
const ROWS: usize = 1 << ROWS_LOG2;
/// A larger file fills the rows of the table and gets a filter of its own.
const SMALL: usize = 32 * 1024;
/// Changed files that a search indexes itself; more are indexed on a thread of their own.
const INLINE: usize = 64;
const MAX_INDEXES: usize = 4;

/// Up to this many candidates, one thread searches them.
pub(crate) const FEW_FILES: usize = 32;

/// The trigrams that a line must hold to match one of the patterns: one list per pattern.
pub(crate) struct Needles(Vec<Vec<u32>>);

fn trigrams(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    bytes.windows(3).map(|w| {
        w.iter()
            .fold(0, |t, b| (t << 8) | u32::from(b.to_ascii_lowercase()))
    })
}

impl Needles {
    /// For patterns that match case. `None` when one of them has no literal that every match holds.
    /// `fixed` patterns are plain text; others may only use `.`, `^` and `$` besides it.
    pub(crate) fn new(patterns: &[String], fixed: bool) -> Option<Self> {
        let needles = patterns.iter().map(|pattern| {
            if pattern.chars().any(char::is_control) {
                return None;
            }
            if !fixed && pattern.contains(['\\', '|', '(', ')', '[', ']', '{', '}', '?', '*', '+'])
            {
                return None;
            }
            let parts: Vec<&str> = if fixed {
                vec![pattern]
            } else {
                pattern.split(['.', '^', '$']).collect()
            };
            let needle: Vec<u32> = parts
                .iter()
                .flat_map(|part| trigrams(part.as_bytes()))
                .collect();
            (!needle.is_empty()).then_some(needle)
        });
        let needles: Vec<_> = needles.collect::<Option<_>>()?;
        (!needles.is_empty()).then_some(Self(needles))
    }
}

fn hash(trigram: u32, log2: u32) -> usize {
    (trigram.wrapping_mul(0x9E37_79B1) >> (32 - log2)) as usize
}

/// The set of the trigrams of one file, ready to be put into an index.
enum Signature {
    Rows(Vec<u16>),
    Own(u32, Vec<u64>),
    /// Every search reads it: the searcher decodes UTF-16, so its bytes say nothing.
    Unknown,
}

fn signature(bytes: &[u8]) -> Signature {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        Signature::Unknown
    } else if bytes.len() <= SMALL {
        let mut rows: Vec<u16> = trigrams(bytes).map(|t| hash(t, ROWS_LOG2) as u16).collect();
        rows.sort_unstable();
        rows.dedup();
        Signature::Rows(rows)
    } else {
        let log2 = (bytes.len() * 8).next_power_of_two().ilog2().min(24);
        let mut set = vec![0u64; 1 << (log2 - 6)];
        for t in trigrams(bytes) {
            let at = hash(t, log2);
            set[at / 64] |= 1 << (at % 64);
        }
        Signature::Own(log2, set)
    }
}

struct Change {
    column: usize,
    expected: Option<Arc<Cached>>,
    content: Option<Arc<Cached>>,
}

struct Update {
    column: usize,
    expected: Option<Arc<Cached>>,
    content: Option<Arc<Cached>>,
    signature: Signature,
}

struct Index {
    /// Tells the builder of one index from a later index of the same list.
    id: u64,
    list: List,
    drive: (u32, u64),
    /// The version of the contents that `files` were taken at.
    version: (u64, u64),
    files: Vec<Option<Arc<Cached>>>,
    /// Number of `Some(_)` entries in `files`, keeping [`Self::complete`] O(1).
    populated: usize,
    /// Bit `column` of row `r`: the file has a trigram of that row.
    rows: Vec<u64>,
    own: HashMap<usize, (u32, Vec<u64>)>,
    /// Files that the table cannot rule out.
    open: Vec<u64>,
    building: bool,
}

impl Index {
    fn new(list: List, drive: (u32, u64), len: usize) -> Self {
        let words = len.div_ceil(64);
        let mut open = vec![0u64; words];
        (0..len).for_each(|i| open[i / 64] |= 1 << (i % 64));
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            list,
            drive,
            version: (u64::MAX, u64::MAX),
            files: vec![None; len],
            populated: 0,
            rows: vec![0; ROWS * words],
            own: HashMap::new(),
            open,
            building: false,
        }
    }

    /// Applies a batch of precomputed signatures, clearing all modified columns in at most one
    /// pass across the `ROWS` matrix rows.
    fn apply_batch(&mut self, updates: Vec<Update>) {
        let words = self.open.len();
        if words == 0 || updates.is_empty() {
            return;
        }
        let mut clear_mask = vec![0u64; words];
        let mut any_clear = false;
        for update in &updates {
            if self.files[update.column].is_some() {
                clear_mask[update.column / 64] |= 1u64 << (update.column % 64);
                any_clear = true;
            }
        }
        if any_clear {
            let clears: Vec<(usize, u64)> = clear_mask
                .iter()
                .enumerate()
                .filter_map(|(word, &mask)| (mask != 0).then_some((word, !mask)))
                .collect();
            for row in self.rows.chunks_exact_mut(words) {
                for &(word, keep) in &clears {
                    row[word] &= keep;
                }
            }
        }
        for update in updates {
            let column = update.column;
            let (word, bit) = (column / 64, 1u64 << (column % 64));
            self.own.remove(&column);
            self.open[word] &= !bit;
            match update.signature {
                Signature::Rows(rows) => {
                    for row in rows {
                        self.rows[usize::from(row) * words + word] |= bit;
                    }
                }
                Signature::Own(log2, set) => {
                    self.own.insert(column, (log2, set));
                    self.open[word] |= bit;
                }
                Signature::Unknown => self.open[word] |= bit,
            }
            let was_some = self.files[column].is_some();
            let is_some = update.content.is_some();
            if was_some && !is_some {
                self.populated -= 1;
            } else if !was_some && is_some {
                self.populated += 1;
            }
            self.files[column] = update.content;
        }
        debug_assert_eq!(
            self.populated,
            self.files.iter().filter(|f| f.is_some()).count()
        );
    }

    /// True when every file of the list is a kept content.
    fn complete(&self) -> bool {
        self.populated == self.files.len()
    }

    fn is_stale(&self, version: (u64, u64)) -> bool {
        self.version.0 != version.0 || (self.version.1 != version.1 && !self.complete())
    }

    /// The columns of the files that may hold a match.
    fn candidates(&self, needles: &Needles) -> Vec<usize> {
        let words = self.open.len();
        let mut found = self.open.clone();
        for needle in &needles.0 {
            let mut all = vec![u64::MAX; words];
            for &trigram in needle {
                let at = hash(trigram, ROWS_LOG2) * words;
                all.iter_mut()
                    .zip(&self.rows[at..at + words])
                    .for_each(|(a, row)| *a &= row);
            }
            found.iter_mut().zip(all).for_each(|(f, a)| *f |= a);
        }
        let mut columns = Vec::new();
        for (i, mut word) in found.into_iter().enumerate() {
            while word != 0 {
                let column = i * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                let ruled_out = self.own.get(&column).is_some_and(|(log2, set)| {
                    !needles.0.iter().any(|needle| {
                        needle.iter().all(|&t| {
                            let at = hash(t, *log2);
                            set[at / 64] & (1 << (at % 64)) != 0
                        })
                    })
                });
                if !ruled_out {
                    columns.push(column);
                }
            }
        }
        columns
    }
}

type IndexEntry = Arc<RwLock<Index>>;

fn indexes() -> MutexGuard<'static, HashMap<usize, IndexEntry>> {
    static INDEXES: OnceLock<Mutex<HashMap<usize, IndexEntry>>> = OnceLock::new();
    INDEXES
        .get_or_init(Mutex::default)
        .lock()
        // A panic can leave the directory half updated: start again.
        .unwrap_or_else(|poisoned| {
            let mut indexes = poisoned.into_inner();
            indexes.clear();
            indexes
        })
}

fn get_or_insert_index(key: usize, list: &List, drive: (u32, u64), len: usize) -> IndexEntry {
    let mut indexes = indexes();
    if let Some(entry) = indexes.get(&key) {
        return Arc::clone(entry);
    }
    if indexes.len() >= MAX_INDEXES {
        indexes.clear();
    }
    let entry = Arc::new(RwLock::new(Index::new(Arc::clone(list), drive, len)));
    indexes.insert(key, Arc::clone(&entry));
    entry
}

fn reset_poisoned<'a>(
    lock: &'a RwLock<Index>,
    poisoned: PoisonError<RwLockWriteGuard<'a, Index>>,
) -> RwLockWriteGuard<'a, Index> {
    let mut index = poisoned.into_inner();
    let len = index.files.len();
    *index = Index::new(Arc::clone(&index.list), index.drive, len);
    lock.clear_poison();
    index
}

fn write_index(lock: &RwLock<Index>) -> RwLockWriteGuard<'_, Index> {
    lock.write()
        .unwrap_or_else(|poisoned| reset_poisoned(lock, poisoned))
}

fn read_index(lock: &RwLock<Index>) -> RwLockReadGuard<'_, Index> {
    loop {
        match lock.read() {
            Ok(guard) => return guard,
            Err(poisoned) => {
                drop(poisoned);
                drop(write_index(lock));
            }
        }
    }
}

/// Forgets every index and result.
pub(crate) fn release() {
    *indexes() = HashMap::new();
    *results() = HashMap::new();
}

/// What the index of a list says about a search of it.
#[derive(Default)]
pub(crate) struct Plan {
    /// The files to search, in the order of the list; `None` for all of them.
    pub only: Option<Vec<usize>>,
    /// Every file is a kept content, so a result stands for as long as no content is removed.
    pub complete: bool,
}

/// Brings the index of `list` up to date, or starts to, and asks it. `paths` are those of the list.
pub(crate) fn plan<'a>(
    list: &List,
    len: usize,
    paths: impl Iterator<Item = &'a Path>,
    contents: Contents,
    needles: Option<&Needles>,
) -> Plan {
    plan_with(list, len, paths, &contents, needles)
}

fn plan_with<'a, C: ContentSource>(
    list: &List,
    len: usize,
    paths: impl Iterator<Item = &'a Path>,
    contents: &C,
    needles: Option<&Needles>,
) -> Plan {
    let key = address(list);
    let drive = contents.drive();
    let entry = get_or_insert_index(key, list, drive, len);
    let version = contents.version();

    let (snapshot_id, snapshot_version, snapshot_files) = {
        let index = read_index(&entry);
        if index.drive == drive {
            if index.building {
                return Plan::default();
            }
            if !index.is_stale(version) {
                return Plan {
                    only: needles.map(|needles| index.candidates(needles)),
                    complete: index.complete(),
                };
            }
            (index.id, index.version, index.files.clone())
        } else {
            drop(index);
            let mut index = write_index(&entry);
            if index.drive != drive {
                *index = Index::new(Arc::clone(list), drive, len);
            }
            if index.building {
                return Plan::default();
            }
            if !index.is_stale(version) {
                return Plan {
                    only: needles.map(|needles| index.candidates(needles)),
                    complete: index.complete(),
                };
            }
            (index.id, index.version, index.files.clone())
        }
    };

    let mut changed = Vec::new();
    for (column, path) in paths.enumerate() {
        let now = contents.get(path);
        if !same_cached(&snapshot_files[column], &now) {
            changed.push(Change {
                column,
                expected: snapshot_files[column].clone(),
                content: now,
            });
        }
    }
    drop(snapshot_files);

    if changed.len() > INLINE {
        let mut index = write_index(&entry);
        if index.id != snapshot_id || index.drive != drive || index.building {
            return Plan::default();
        }
        if !index.is_stale(version) {
            return Plan {
                only: needles.map(|needles| index.candidates(needles)),
                complete: index.complete(),
            };
        }
        if index.version != snapshot_version {
            return Plan::default();
        }
        index.version = version;
        index.building = true;
        let (list, id) = (Arc::clone(&index.list), index.id);
        let spawned = thread::Builder::new()
            .name("search-index".into())
            .spawn(move || build(&list, id, drive, changed));
        index.building = spawned.is_ok();
        if !index.building {
            index.version = (u64::MAX, u64::MAX);
        }
        return Plan::default();
    }

    let updates = compute_updates(changed);

    let mut index = write_index(&entry);
    if index.id != snapshot_id || index.drive != drive || index.building {
        return Plan::default();
    }
    if !index.is_stale(version) {
        return Plan {
            only: needles.map(|needles| index.candidates(needles)),
            complete: index.complete(),
        };
    }
    if index.version != snapshot_version
        || !updates
            .iter()
            .all(|u| same_cached(&index.files[u.column], &u.expected))
    {
        return Plan::default();
    }
    index.apply_batch(updates);
    index.version = version;
    Plan {
        only: needles.map(|needles| index.candidates(needles)),
        complete: index.complete(),
    }
}

/// A file that is no longer kept stays open to every search.
fn compute_updates(changed: Vec<Change>) -> Vec<Update> {
    changed
        .into_iter()
        .map(|change| {
            let signature = change
                .content
                .as_deref()
                .map_or(Signature::Unknown, |file| signature(&file.bytes));
            Update {
                column: change.column,
                expected: change.expected,
                content: change.content,
                signature,
            }
        })
        .collect()
}

struct BuildGuard<'a> {
    list: &'a List,
    id: u64,
    drive: (u32, u64),
    armed: bool,
}

impl Drop for BuildGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let entry = indexes().get(&address(self.list)).cloned();
        if let Some(entry) = entry {
            let mut index = write_index(&entry);
            if index.id == self.id && index.drive == self.drive {
                index.building = false;
                index.version = (u64::MAX, u64::MAX);
            }
        }
    }
}

fn build(list: &List, id: u64, drive: (u32, u64), changed: Vec<Change>) {
    let mut guard = BuildGuard {
        list,
        id,
        drive,
        armed: true,
    };
    let updates = compute_updates(changed);
    // An index that replaced this one asked for contents of its own, which may be newer.
    let entry = indexes().get(&address(list)).cloned();
    if let Some(entry) = entry {
        let mut index = write_index(&entry);
        if index.id == id && index.drive == drive {
            let mut matched = Vec::with_capacity(updates.len());
            let mut all_matched = true;
            for update in updates {
                if same_cached(&index.files[update.column], &update.expected) {
                    matched.push(update);
                } else {
                    all_matched = false;
                }
            }
            index.apply_batch(matched);
            if !all_matched {
                index.version = (u64::MAX, u64::MAX);
            }
            index.building = false;
        }
    }
    guard.armed = false;
}

/// Results that may be answered again.
const MAX_RESULT: usize = 1 << 20;
const MAX_RESULTS: usize = 64;
/// Bytes of all of them together.
const MAX_KEPT: usize = 8 << 20;

struct Kept {
    list: List,
    removed: u64,
    output: Arc<Vec<u8>>,
    code: i32,
}

fn results() -> MutexGuard<'static, HashMap<String, Kept>> {
    static RESULTS: OnceLock<Mutex<HashMap<String, Kept>>> = OnceLock::new();
    RESULTS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| {
            let mut results = poisoned.into_inner();
            results.clear();
            results
        })
}

/// The output and exit code of the command `key`, if it ran on this very list and, for one that
/// reads contents, no content was removed since. `removed` is zero for one that reads none.
pub(crate) fn recall(key: &str, list: &List, removed: u64) -> Option<(Arc<Vec<u8>>, i32)> {
    let results = results();
    let kept = results.get(key)?;
    (Arc::ptr_eq(&kept.list, list) && kept.removed == removed)
        .then(|| (Arc::clone(&kept.output), kept.code))
}

/// What a command says about its result: its key, the list that it read and the removals before it.
pub(crate) type Keep = Option<(String, List, u64)>;

/// Runs a command and remembers its output when it filled `Keep`, ended with exit code 0 or 1 and
/// nothing on stderr, and was not stopped.
pub(crate) fn recorded<R>(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
    code: impl Fn(&R) -> Option<i32>,
    run: impl FnOnce(&mut dyn Write, &mut dyn Write, &mut Keep) -> R,
) -> R {
    let (mut out, mut err) = (Recorder::new(stdout), Recorder::new(stderr));
    let mut keep = None;
    let result = run(&mut out, &mut err, &mut keep);
    if let (Some(code @ (0 | 1)), Some((key, list, removed))) = (code(&result), keep) {
        let quiet = err.seen.is_some_and(|seen| seen.is_empty());
        if let Some(output) = out.seen.filter(|_| quiet && !stop()) {
            let mut results = results();
            let kept: usize = results.values().map(|kept| kept.output.len()).sum();
            if results.len() >= MAX_RESULTS || kept + output.len() > MAX_KEPT {
                results.clear();
            }
            results.insert(
                key,
                Kept {
                    list,
                    removed,
                    output: Arc::new(output),
                    code,
                },
            );
        }
    }
    result
}

/// A writer that keeps what passes through it.
struct Recorder<'a> {
    inner: &'a mut dyn Write,
    /// `None` after a failed write or too much output.
    seen: Option<Vec<u8>>,
}

impl<'a> Recorder<'a> {
    fn new(inner: &'a mut dyn Write) -> Self {
        Self {
            inner,
            seen: Some(Vec::new()),
        }
    }
}

impl Write for Recorder<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.write(buf) {
            Ok(n) => {
                if let Some(seen) = &mut self.seen {
                    if seen.len() + n > MAX_RESULT {
                        self.seen = None;
                    } else {
                        seen.extend_from_slice(&buf[..n]);
                    }
                }
                Ok(n)
            }
            Err(e) => {
                self.seen = None;
                Err(e)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_tests() -> MutexGuard<'static, ()> {
        let guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        release();
        guard
    }

    fn cached(bytes: impl Into<Vec<u8>>) -> Arc<Cached> {
        Arc::new(Cached {
            bytes: bytes.into(),
            has_nul: false,
            lf: OnceLock::new(),
            has_cr: false,
        })
    }

    type GetHook = Arc<dyn Fn(&Path) + Send + Sync>;

    struct MapSource {
        drive: (u32, u64),
        version: (u64, u64),
        files: HashMap<PathBuf, Arc<Cached>>,
        on_get: Option<GetHook>,
    }

    impl ContentSource for MapSource {
        fn drive(&self) -> (u32, u64) {
            self.drive
        }

        fn version(&self) -> (u64, u64) {
            self.version
        }

        fn get(&self, path: &Path) -> Option<Arc<Cached>> {
            if let Some(hook) = &self.on_get {
                hook(path);
            }
            self.files.get(path).cloned()
        }
    }

    fn make_update(
        column: usize,
        expected: Option<Arc<Cached>>,
        content: Option<Arc<Cached>>,
    ) -> Update {
        let sig = content
            .as_deref()
            .map_or(Signature::Unknown, |file| signature(&file.bytes));
        Update {
            column,
            expected,
            content,
            signature: sig,
        }
    }

    #[test]
    fn complete_tracks_populated_count_in_o1() {
        let empty_list: List = Arc::new(Vec::<PathBuf>::new());
        let empty_index = Index::new(empty_list, (1, 1), 0);
        assert!(empty_index.complete());
        assert_eq!(
            empty_index.complete(),
            empty_index.files.iter().all(Option::is_some)
        );

        let len = 130;
        let list: List = Arc::new((0..len).collect::<Vec<usize>>());
        let mut index = Index::new(list, (1, 1), len);
        assert!(!index.complete());
        assert_eq!(index.populated, 0);

        let first_half: Vec<Update> = (0..65)
            .map(|c| make_update(c, None, Some(cached(format!("alpha_{c}")))))
            .collect();
        index.apply_batch(first_half);
        assert_eq!(index.populated, 65);
        assert!(!index.complete());
        assert_eq!(index.complete(), index.files.iter().all(Option::is_some));

        let second_half: Vec<Update> = (65..len)
            .map(|c| make_update(c, None, Some(cached(format!("beta_{c}")))))
            .collect();
        index.apply_batch(second_half);
        assert_eq!(index.populated, len);
        assert!(index.complete());
        assert_eq!(index.complete(), index.files.iter().all(Option::is_some));

        // Replacing Some -> Some keeps populated unchanged.
        let prev = index.files[10].clone();
        index.apply_batch(vec![make_update(10, prev, Some(cached("replaced_10")))]);
        assert_eq!(index.populated, len);
        assert!(index.complete());

        // Replacing Some -> None decrements populated.
        let prev = index.files[10].clone();
        index.apply_batch(vec![make_update(10, prev, None)]);
        assert_eq!(index.populated, len - 1);
        assert!(!index.complete());
        assert_eq!(index.complete(), index.files.iter().all(Option::is_some));

        // Replacing None -> Some restores complete.
        index.apply_batch(vec![make_update(10, None, Some(cached("restored_10")))]);
        assert_eq!(index.populated, len);
        assert!(index.complete());
        assert_eq!(index.complete(), index.files.iter().all(Option::is_some));
    }

    #[test]
    fn batched_clear_removes_stale_trigrams_and_preserves_unchanged() {
        let len = 130;
        let list: List = Arc::new((0..len).collect::<Vec<usize>>());
        let mut index = Index::new(list, (1, 1), len);

        let mut initial = Vec::with_capacity(len);
        for c in 0..len {
            let content = if c == 5 {
                // Large file (> SMALL) uses Signature::Own.
                let mut big = vec![b'x'; SMALL + 1024];
                big.extend_from_slice(b"big_old_token");
                cached(big)
            } else if c == 70 {
                // UTF-16 BOM uses Signature::Unknown.
                cached(vec![0xFF, 0xFE, b'h', 0, b'i', 0])
            } else if c % 20 == 0 {
                cached(format!("old_unique_token_col_{c}"))
            } else {
                cached(format!("steady_file_body_{c}"))
            };
            initial.push(make_update(c, None, Some(content)));
        }
        index.apply_batch(initial);
        assert!(index.complete());

        let old_needle = Needles::new(&["old_unique_token".to_string()], true).unwrap();
        let before = index.candidates(&old_needle);
        for c in (0..len).step_by(20) {
            assert!(before.contains(&c), "expected col {c} before update");
        }
        // UTF-16 BOM file is always open.
        assert!(before.contains(&70));

        // Update columns across all 3 u64 words in a single batch.
        let mut batch = Vec::new();
        for c in (0..len).step_by(20) {
            let prev = index.files[c].clone();
            batch.push(make_update(
                c,
                prev,
                Some(cached(format!("fresh_replacement_col_{c}"))),
            ));
        }
        // Convert large file col 5 to a small file without big_old_token.
        let prev5 = index.files[5].clone();
        batch.push(make_update(5, prev5, Some(cached("tiny_now_col_5"))));
        // Drop col 129 to None (stays open).
        let prev129 = index.files[129].clone();
        batch.push(make_update(129, prev129, None));

        index.apply_batch(batch);
        assert!(!index.complete());

        let after_old = index.candidates(&old_needle);
        for c in (0..len).step_by(20) {
            assert!(
                !after_old.contains(&c),
                "stale trigram not cleared for col {c}"
            );
        }
        assert!(after_old.contains(&70));
        assert!(after_old.contains(&129));

        let new_needle = Needles::new(&["fresh_replacement".to_string()], true).unwrap();
        let after_new = index.candidates(&new_needle);
        for c in (0..len).step_by(20) {
            assert!(after_new.contains(&c), "new trigram missing for col {c}");
        }

        let big_old = Needles::new(&["big_old_token".to_string()], true).unwrap();
        assert!(!index.candidates(&big_old).contains(&5));

        let steady = Needles::new(&["steady_file_body_63".to_string()], true).unwrap();
        assert!(index.candidates(&steady).contains(&63));
    }

    #[test]
    fn cross_repo_searches_do_not_block_each_other() {
        let _guard = lock_tests();

        let paths_a: Vec<PathBuf> = (0..10)
            .map(|i| PathBuf::from(format!("/repo_a/f{i}.rs")))
            .collect();
        let paths_b: Vec<PathBuf> = (0..10)
            .map(|i| PathBuf::from(format!("/repo_b/f{i}.rs")))
            .collect();
        let list_a: List = Arc::new(paths_a.clone());
        let list_b: List = Arc::new(paths_b.clone());

        // Both threads must enter ContentSource::get concurrently to pass the barrier.
        let barrier = Arc::new(Barrier::new(2));
        let hook = |b: Arc<Barrier>| -> GetHook {
            let called = std::sync::atomic::AtomicBool::new(false);
            Arc::new(move |_| {
                if !called.swap(true, Ordering::Relaxed) {
                    b.wait();
                }
            })
        };

        let mut files_a = HashMap::new();
        for (i, p) in paths_a.iter().enumerate() {
            files_a.insert(
                p.clone(),
                cached(if i == 3 { "match_in_repo_a" } else { "other_a" }),
            );
        }
        let mut files_b = HashMap::new();
        for (i, p) in paths_b.iter().enumerate() {
            files_b.insert(
                p.clone(),
                cached(if i == 7 { "match_in_repo_b" } else { "other_b" }),
            );
        }

        let src_a = MapSource {
            drive: (1, 1),
            version: (1, 10),
            files: files_a,
            on_get: Some(hook(Arc::clone(&barrier))),
        };
        let src_b = MapSource {
            drive: (1, 1),
            version: (1, 10),
            files: files_b,
            on_get: Some(hook(barrier)),
        };

        let t_a = thread::spawn(move || {
            let needles = Needles::new(&["match_in_repo_a".to_string()], true).unwrap();
            plan_with(
                &list_a,
                paths_a.len(),
                paths_a.iter().map(PathBuf::as_path),
                &src_a,
                Some(&needles),
            )
        });
        let t_b = thread::spawn(move || {
            let needles = Needles::new(&["match_in_repo_b".to_string()], true).unwrap();
            plan_with(
                &list_b,
                paths_b.len(),
                paths_b.iter().map(PathBuf::as_path),
                &src_b,
                Some(&needles),
            )
        });

        let plan_a = t_a.join().unwrap();
        let plan_b = t_b.join().unwrap();
        assert!(plan_a.complete);
        assert!(plan_b.complete);
        assert!(plan_a.only.unwrap().contains(&3));
        assert!(plan_b.only.unwrap().contains(&7));
    }

    #[test]
    fn warm_repo_searches_run_concurrently_under_read_lock() {
        let _guard = lock_tests();

        let paths: Vec<PathBuf> = (0..16)
            .map(|i| PathBuf::from(format!("/warm/f{i}.rs")))
            .collect();
        let list: List = Arc::new(paths.clone());
        let mut files = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            files.insert(
                p.clone(),
                cached(if i == 5 { "warm_needle_xyz" } else { "filler" }),
            );
        }
        let src = Arc::new(MapSource {
            drive: (1, 1),
            version: (2, 16),
            files,
            on_get: None,
        });
        let needles = Needles::new(&["warm_needle_xyz".to_string()], true).unwrap();

        // Warm the index.
        let p = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            src.as_ref(),
            Some(&needles),
        );
        assert!(p.complete);

        // Hold a shared read lock on the index entry.
        let entry = indexes().get(&address(&list)).cloned().unwrap();
        let _held_read = read_index(&entry);

        // Another thread must complete a warm plan_with concurrently while _held_read is held.
        let list2 = Arc::clone(&list);
        let paths2 = paths.clone();
        let src2 = Arc::clone(&src);
        let handle = thread::spawn(move || {
            let needles = Needles::new(&["warm_needle_xyz".to_string()], true).unwrap();
            plan_with(
                &list2,
                paths2.len(),
                paths2.iter().map(PathBuf::as_path),
                src2.as_ref(),
                Some(&needles),
            )
        });
        let p2 = handle.join().unwrap();
        assert!(p2.complete);
        assert_eq!(p2.only.unwrap(), vec![5]);
    }

    #[test]
    fn background_build_returns_default_then_serves_candidates() {
        let _guard = lock_tests();

        let len = INLINE + 20;
        let paths: Vec<PathBuf> = (0..len)
            .map(|i| PathBuf::from(format!("/bulk/f{i}.rs")))
            .collect();
        let list: List = Arc::new(paths.clone());

        let mut files = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            files.insert(
                p.clone(),
                cached(if i == 70 {
                    "bulk_phase_one_token"
                } else {
                    "bulk_other"
                }),
            );
        }
        let src1 = MapSource {
            drive: (1, 1),
            version: (1, len as u64),
            files,
            on_get: None,
        };
        let n1 = Needles::new(&["bulk_phase_one_token".to_string()], true).unwrap();

        let first = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src1,
            Some(&n1),
        );
        assert!(!first.complete);
        assert!(first.only.is_none());

        let deadline = Instant::now() + Duration::from_secs(5);
        let ready = loop {
            let p = plan_with(
                &list,
                paths.len(),
                paths.iter().map(PathBuf::as_path),
                &src1,
                Some(&n1),
            );
            if p.complete {
                break p;
            }
            assert!(Instant::now() < deadline, "background build timed out");
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(ready.only.unwrap(), vec![70]);

        // Now modify all files (> INLINE) and ensure batched clear removes old trigrams.
        let mut files2 = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            files2.insert(
                p.clone(),
                cached(if i == 12 {
                    "bulk_phase_two_token"
                } else {
                    "bulk_replaced"
                }),
            );
        }
        let src2 = MapSource {
            drive: (1, 1),
            version: (2, (len * 2) as u64),
            files: files2,
            on_get: None,
        };
        let n2 = Needles::new(&["bulk_phase_two_token".to_string()], true).unwrap();
        let _ = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src2,
            Some(&n2),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let ready2 = loop {
            let p = plan_with(
                &list,
                paths.len(),
                paths.iter().map(PathBuf::as_path),
                &src2,
                Some(&n2),
            );
            if p.complete {
                break p;
            }
            assert!(
                Instant::now() < deadline,
                "second background build timed out"
            );
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(ready2.only.unwrap(), vec![12]);
        let old_check = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src2,
            Some(&n1),
        );
        assert!(old_check.complete);
        assert!(!old_check.only.unwrap().contains(&70));
    }

    #[test]
    fn concurrent_edits_never_produce_false_negatives() {
        let _guard = lock_tests();

        let len = 96;
        let paths: Vec<PathBuf> = (0..len)
            .map(|i| PathBuf::from(format!("/conc/f{i}.rs")))
            .collect();
        let list: List = Arc::new(paths.clone());

        let initial_files: HashMap<PathBuf, Arc<Cached>> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let body = if i == 0 {
                    "needle_concurrent_match"
                } else {
                    "no_match_here"
                };
                (p.clone(), cached(body))
            })
            .collect();

        let state = Arc::new(RwLock::new((0u64, initial_files)));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let writer_state = Arc::clone(&state);
        let writer_paths = paths.clone();
        let writer_done = Arc::clone(&done);
        let writer = thread::spawn(move || {
            for round in 1u64..=40 {
                let mut guard = writer_state.write().unwrap();
                guard.0 = round;
                // Alternate between small inline edits and bulk (> INLINE) edits.
                if round % 10 == 0 {
                    for (i, p) in writer_paths.iter().enumerate() {
                        let body = if i == (round as usize % len) {
                            "needle_concurrent_match"
                        } else {
                            "bulk_no_match"
                        };
                        guard.1.insert(p.clone(), cached(body));
                    }
                } else {
                    let prev_target = ((round - 1) as usize) % len;
                    let next_target = (round as usize) % len;
                    guard
                        .1
                        .insert(writer_paths[prev_target].clone(), cached("edited_away"));
                    guard.1.insert(
                        writer_paths[next_target].clone(),
                        cached("needle_concurrent_match"),
                    );
                }
                drop(guard);
                thread::sleep(Duration::from_millis(1));
            }
            writer_done.store(true, Ordering::Relaxed);
        });

        let readers: Vec<_> = (0..4)
            .map(|_| {
                let state = Arc::clone(&state);
                let list = Arc::clone(&list);
                let paths = paths.clone();
                let done = Arc::clone(&done);
                thread::spawn(move || {
                    let needles =
                        Needles::new(&["needle_concurrent_match".to_string()], true).unwrap();
                    while !done.load(Ordering::Relaxed) {
                        let (ver, snapshot) = {
                            let g = state.read().unwrap();
                            (g.0, g.1.clone())
                        };
                        let expected_cols: Vec<usize> = paths
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| {
                                snapshot
                                    .get(*p)
                                    .is_some_and(|c| c.bytes == b"needle_concurrent_match")
                            })
                            .map(|(i, _)| i)
                            .collect();
                        let src = MapSource {
                            drive: (1, 1),
                            version: (ver, ver),
                            files: snapshot,
                            on_get: None,
                        };
                        let plan = plan_with(
                            &list,
                            paths.len(),
                            paths.iter().map(PathBuf::as_path),
                            &src,
                            Some(&needles),
                        );
                        if let Some(only) = plan.only {
                            for col in &expected_cols {
                                assert!(
                                    only.contains(col),
                                    "false negative at version {ver}: missing col {col} in {only:?}"
                                );
                            }
                        }
                    }
                })
            })
            .collect();

        writer.join().unwrap();
        for r in readers {
            r.join().unwrap();
        }
    }

    #[test]
    fn poisoned_index_recovers_cleanly() {
        let _guard = lock_tests();

        let paths: Vec<PathBuf> = (0..4)
            .map(|i| PathBuf::from(format!("/poison/f{i}.rs")))
            .collect();
        let list: List = Arc::new(paths.clone());
        let mut files = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            files.insert(
                p.clone(),
                cached(if i == 2 {
                    "poison_needle"
                } else {
                    "clean_body"
                }),
            );
        }
        let src = MapSource {
            drive: (1, 1),
            version: (1, 4),
            files,
            on_get: None,
        };
        let needles = Needles::new(&["poison_needle".to_string()], true).unwrap();
        let p = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src,
            Some(&needles),
        );
        assert!(p.complete);

        let entry = indexes().get(&address(&list)).cloned().unwrap();
        let _ = thread::spawn(move || {
            let _write = entry.write().unwrap();
            panic!("intentional poison");
        })
        .join();

        let recovered = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src,
            Some(&needles),
        );
        assert!(recovered.complete);
        assert_eq!(recovered.only.unwrap(), vec![2]);
    }

    #[test]
    fn drive_change_resets_index() {
        let _guard = lock_tests();

        let paths: Vec<PathBuf> = (0..4)
            .map(|i| PathBuf::from(format!("/drive/f{i}.rs")))
            .collect();
        let list: List = Arc::new(paths.clone());
        let mut files1 = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            files1.insert(
                p.clone(),
                cached(if i == 1 { "drive_one_token" } else { "other" }),
            );
        }
        let src1 = MapSource {
            drive: (1, 1),
            version: (1, 4),
            files: files1,
            on_get: None,
        };
        let n1 = Needles::new(&["drive_one_token".to_string()], true).unwrap();
        let p1 = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src1,
            Some(&n1),
        );
        assert!(p1.complete);
        assert_eq!(p1.only.unwrap(), vec![1]);

        let mut files2 = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            files2.insert(
                p.clone(),
                cached(if i == 3 { "drive_two_token" } else { "other" }),
            );
        }
        let src2 = MapSource {
            drive: (2, 2),
            version: (1, 4),
            files: files2,
            on_get: None,
        };
        let n2 = Needles::new(&["drive_two_token".to_string()], true).unwrap();
        let p2 = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src2,
            Some(&n2),
        );
        assert!(p2.complete);
        assert_eq!(p2.only.unwrap(), vec![3]);
        let p1_after = plan_with(
            &list,
            paths.len(),
            paths.iter().map(PathBuf::as_path),
            &src2,
            Some(&n1),
        );
        assert!(p1_after.only.unwrap().is_empty());
    }

    #[test]
    #[ignore = "Concurrent tree_index::plan latency benchmark; run with cargo test -p axish-builtins --release -- --ignored --exact tree_index::tests::bench_concurrent_plan_latency --nocapture"]
    fn bench_concurrent_plan_latency() {
        let _guard = lock_tests();

        let files_per_repo = 2000usize;
        let file_size = 8 * 1024;
        let make_bytes = move |repo_id: usize, idx: usize, rev: usize| -> Vec<u8> {
            let mut buf = Vec::with_capacity(file_size);
            let header = format!("// repo={repo_id} file={idx} rev={rev}\n");
            buf.extend_from_slice(header.as_bytes());
            let mut x: u64 = ((repo_id as u64 + 1) * 1_000_003)
                ^ ((idx as u64 + 1) * 97_531)
                ^ ((rev as u64 + 1) * 31_337);
            while buf.len() < file_size {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                buf.push(b'a' + ((x >> 32) % 26) as u8);
            }
            if idx % 50 == 0 {
                buf.extend_from_slice(b"\nneedle_target_token_xyz\n");
            }
            buf
        };

        struct SharedBenchSource {
            entries: Arc<RwLock<HashMap<PathBuf, Arc<Cached>>>>,
            version: (u64, u64),
        }

        impl ContentSource for SharedBenchSource {
            fn drive(&self) -> (u32, u64) {
                (1, 1)
            }
            fn version(&self) -> (u64, u64) {
                self.version
            }
            fn get(&self, path: &Path) -> Option<Arc<Cached>> {
                self.entries.read().unwrap().get(path).cloned()
            }
        }

        let entries = Arc::new(RwLock::new(HashMap::new()));
        let removed = Arc::new(AtomicU64::new(0));
        let arrived = Arc::new(AtomicU64::new(0));

        let repo_a_paths: Vec<PathBuf> = (0..files_per_repo)
            .map(|i| PathBuf::from(format!("/bench_a/f{i:04}.rs")))
            .collect();
        let repo_b_paths: Vec<PathBuf> = (0..files_per_repo)
            .map(|i| PathBuf::from(format!("/bench_b/f{i:04}.rs")))
            .collect();
        {
            let mut map = entries.write().unwrap();
            for (i, p) in repo_a_paths.iter().enumerate() {
                map.insert(p.clone(), cached(make_bytes(0, i, 0)));
            }
            for (i, p) in repo_b_paths.iter().enumerate() {
                map.insert(p.clone(), cached(make_bytes(1, i, 0)));
            }
        }
        arrived.store((files_per_repo * 2) as u64, Ordering::Relaxed);

        let list_a: List = Arc::new(repo_a_paths.clone());
        let list_b: List = Arc::new(repo_b_paths.clone());
        let needles = Needles::new(&["needle_target_token_xyz".to_string()], true).unwrap();

        let snap = |entries: &Arc<RwLock<HashMap<PathBuf, Arc<Cached>>>>,
                    removed: &Arc<AtomicU64>,
                    arrived: &Arc<AtomicU64>| SharedBenchSource {
            entries: Arc::clone(entries),
            version: (
                removed.load(Ordering::Relaxed),
                arrived.load(Ordering::Relaxed),
            ),
        };

        // Warm both repositories.
        let _ = plan_with(
            &list_a,
            repo_a_paths.len(),
            repo_a_paths.iter().map(PathBuf::as_path),
            &snap(&entries, &removed, &arrived),
            Some(&needles),
        );
        let _ = plan_with(
            &list_b,
            repo_b_paths.len(),
            repo_b_paths.iter().map(PathBuf::as_path),
            &snap(&entries, &removed, &arrived),
            Some(&needles),
        );
        loop {
            let s = snap(&entries, &removed, &arrived);
            let pa = plan_with(
                &list_a,
                repo_a_paths.len(),
                repo_a_paths.iter().map(PathBuf::as_path),
                &s,
                Some(&needles),
            );
            let pb = plan_with(
                &list_b,
                repo_b_paths.len(),
                repo_b_paths.iter().map(PathBuf::as_path),
                &s,
                Some(&needles),
            );
            if pa.complete && pb.complete {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        let percentile = |sorted: &[u128], p: f64| -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
            sorted[idx.min(sorted.len() - 1)] as f64
        };

        for (label, batch_size) in [("inline_48", 48usize), ("bulk_200", 200usize)] {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_w = Arc::clone(&stop);
            let entries_w = Arc::clone(&entries);
            let removed_w = Arc::clone(&removed);
            let arrived_w = Arc::clone(&arrived);
            let list_b_w = Arc::clone(&list_b);
            let paths_b_w = repo_b_paths.clone();

            let writer = thread::spawn(move || {
                let needles_b =
                    Needles::new(&["needle_target_token_xyz".to_string()], true).unwrap();
                let mut rev = 1usize;
                while !stop_w.load(Ordering::Relaxed) {
                    let base = (rev * batch_size) % files_per_repo;
                    {
                        let mut map = entries_w.write().unwrap();
                        for j in 0..batch_size {
                            let idx = (base + j) % files_per_repo;
                            map.insert(paths_b_w[idx].clone(), cached(make_bytes(1, idx, rev)));
                        }
                    }
                    removed_w.fetch_add(batch_size as u64, Ordering::Relaxed);
                    arrived_w.fetch_add(batch_size as u64, Ordering::Relaxed);
                    let s = SharedBenchSource {
                        entries: Arc::clone(&entries_w),
                        version: (
                            removed_w.load(Ordering::Relaxed),
                            arrived_w.load(Ordering::Relaxed),
                        ),
                    };
                    let _ = plan_with(
                        &list_b_w,
                        paths_b_w.len(),
                        paths_b_w.iter().map(PathBuf::as_path),
                        &s,
                        Some(&needles_b),
                    );
                    if batch_size > INLINE {
                        while !stop_w.load(Ordering::Relaxed) {
                            let s2 = SharedBenchSource {
                                entries: Arc::clone(&entries_w),
                                version: (
                                    removed_w.load(Ordering::Relaxed),
                                    arrived_w.load(Ordering::Relaxed),
                                ),
                            };
                            let p = plan_with(
                                &list_b_w,
                                paths_b_w.len(),
                                paths_b_w.iter().map(PathBuf::as_path),
                                &s2,
                                Some(&needles_b),
                            );
                            if p.complete {
                                break;
                            }
                            thread::sleep(Duration::from_millis(2));
                        }
                    }
                    rev += 1;
                }
            });

            let duration = Duration::from_secs(1);
            let start = Instant::now();
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    let list_a = Arc::clone(&list_a);
                    let paths = repo_a_paths.clone();
                    let entries = Arc::clone(&entries);
                    let removed = Arc::clone(&removed);
                    let arrived = Arc::clone(&arrived);
                    thread::spawn(move || {
                        let needles =
                            Needles::new(&["needle_target_token_xyz".to_string()], true).unwrap();
                        let mut lat = Vec::new();
                        while start.elapsed() < duration {
                            let s = SharedBenchSource {
                                entries: Arc::clone(&entries),
                                version: (
                                    removed.load(Ordering::Relaxed),
                                    arrived.load(Ordering::Relaxed),
                                ),
                            };
                            let t0 = Instant::now();
                            let _ = plan_with(
                                &list_a,
                                paths.len(),
                                paths.iter().map(PathBuf::as_path),
                                &s,
                                Some(&needles),
                            );
                            lat.push(t0.elapsed().as_micros());
                        }
                        lat
                    })
                })
                .collect();

            let mut all_lat = Vec::new();
            for r in readers {
                all_lat.extend(r.join().unwrap());
            }
            stop.store(true, Ordering::Relaxed);
            writer.join().unwrap();
            all_lat.sort_unstable();
            println!(
                "tree_index bench ({label}): ops={} ops/s={:.0} p50={:.1}us p95={:.1}us p99={:.1}us",
                all_lat.len(),
                all_lat.len() as f64 / duration.as_secs_f64(),
                percentile(&all_lat, 0.50),
                percentile(&all_lat, 0.95),
                percentile(&all_lat, 0.99),
            );
        }
    }
}
