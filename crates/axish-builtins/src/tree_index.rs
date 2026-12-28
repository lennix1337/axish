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
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;

use axish_win32::file_cache::Cached;

use crate::walk_cache::Contents;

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

struct Index {
    /// Tells the builder of one index from a later index of the same list.
    id: u64,
    list: List,
    drive: (u32, u64),
    /// The version of the contents that `files` were taken at.
    version: (u64, u64),
    files: Vec<Option<Arc<Cached>>>,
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
            rows: vec![0; ROWS * words],
            own: HashMap::new(),
            open,
            building: false,
        }
    }

    fn set(&mut self, column: usize, content: Option<Arc<Cached>>, signature: Signature) {
        let words = self.open.len();
        let (word, bit) = (column / 64, 1u64 << (column % 64));
        if self.files[column].is_some() {
            self.rows
                .chunks_exact_mut(words)
                .for_each(|row| row[word] &= !bit);
        }
        self.own.remove(&column);
        self.open[word] &= !bit;
        match signature {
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
        self.files[column] = content;
    }

    /// True when every file of the list is a kept content.
    fn complete(&self) -> bool {
        self.files.iter().all(Option::is_some)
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

fn indexes() -> MutexGuard<'static, HashMap<usize, Index>> {
    static INDEXES: OnceLock<Mutex<HashMap<usize, Index>>> = OnceLock::new();
    INDEXES
        .get_or_init(Mutex::default)
        .lock()
        // A panic can leave an index half updated: start again.
        .unwrap_or_else(|poisoned| {
            let mut indexes = poisoned.into_inner();
            indexes.clear();
            indexes
        })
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
    let key = address(list);
    let mut indexes = indexes();
    if indexes.len() >= MAX_INDEXES && !indexes.contains_key(&key) {
        indexes.clear();
    }
    let index = indexes
        .entry(key)
        .or_insert_with(|| Index::new(Arc::clone(list), contents.drive(), len));
    if index.drive != contents.drive() {
        *index = Index::new(Arc::clone(list), contents.drive(), len);
    }
    if index.building {
        return Plan::default();
    }
    let version = contents.version();
    let stale = index.version.0 != version.0 || (index.version.1 != version.1 && !index.complete());
    if stale {
        let mut changed = Vec::new();
        for (column, path) in paths.enumerate() {
            let now = contents.get(path);
            let same = match (&index.files[column], &now) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (a, b) => a.is_none() && b.is_none(),
            };
            if !same {
                changed.push((column, now));
            }
        }
        index.version = version;
        if changed.len() > INLINE {
            index.building = true;
            let (list, id) = (Arc::clone(&index.list), index.id);
            let spawned = thread::Builder::new()
                .name("search-index".into())
                .spawn(move || build(&list, id, changed));
            index.building = spawned.is_ok();
            if !index.building {
                index.version = (u64::MAX, u64::MAX);
            }
            return Plan::default();
        }
        for (column, now) in changed {
            apply(index, column, now);
        }
    }
    Plan {
        only: needles.map(|needles| index.candidates(needles)),
        complete: index.complete(),
    }
}

/// A file that is no longer kept stays open to every search.
fn apply(index: &mut Index, column: usize, content: Option<Arc<Cached>>) {
    let signature = content
        .as_deref()
        .map_or(Signature::Unknown, |file| signature(&file.bytes));
    index.set(column, content, signature);
}

fn build(list: &List, id: u64, changed: Vec<(usize, Option<Arc<Cached>>)>) {
    let signatures: Vec<_> = changed
        .into_iter()
        .map(|(column, content)| {
            let signature = content
                .as_deref()
                .map_or(Signature::Unknown, |file| signature(&file.bytes));
            (column, content, signature)
        })
        .collect();
    // An index that replaced this one asked for contents of its own, which may be newer.
    let mut indexes = indexes();
    if let Some(index) = indexes
        .get_mut(&address(list))
        .filter(|index| index.id == id)
    {
        for (column, content, signature) in signatures {
            index.set(column, content, signature);
        }
        index.building = false;
    }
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
