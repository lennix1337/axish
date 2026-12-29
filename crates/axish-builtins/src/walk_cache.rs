//! File lists of folder trees, kept by the daemon between commands, and the way to the file
//! contents that it keeps.
//!
//! A list is used only when the kernel reports no change that can alter it, and the pending
//! changes are read right before each use. Anything doubtful drops the list. The notifications
//! are not used for contents: [`axish_win32::file_cache`] guards those with oplocks.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use axish_win32::dir_watch::{
    can_watch_reliably, folder_identity, probe_path, PathKind, TreeChanges, TreeWatch,
};
use axish_win32::file_cache::{Cached, FileCache, Limits};

/// An open watch blocks the rename of the parent folders, so unused ones are closed.
const IDLE: Duration = Duration::from_secs(60);
const MAX_ROOTS: usize = 16;
const MAX_ENTRIES: usize = 1_000_000;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Only a long-lived process gains from the cache.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// The file contents below one folder, as they are since [`contents`] was called.
#[derive(Clone, Copy)]
pub(crate) struct Contents {
    cache: &'static FileCache,
    /// The top folder of the drive: after a drive letter is mapped elsewhere, its number differs.
    drive: (u32, u64),
    /// From [`names_states`]; `(0, 0)` outside a Git repository.
    /// `visible_names` changes on non-`.git` name events; `all_names` changes on every name event.
    visible_names: u64,
    all_names: u64,
    /// The version of the contents, taken after every earlier change was counted.
    version: (u64, u64),
}

impl Contents {
    fn names_for(&self, path: &Path) -> u64 {
        if self.visible_names == self.all_names || !path_in_git_folder(path) {
            self.visible_names
        } else {
            self.all_names
        }
    }

    /// `path` must come from the walk of the folder, which follows no links.
    pub(crate) fn get(&self, path: &Path) -> Option<Arc<Cached>> {
        self.cache.get(path, self.drive, self.names_for(path))
    }

    pub(crate) fn get_if_cached(&self, path: &Path) -> Option<Arc<Cached>> {
        self.cache
            .get_if_cached(path, self.drive, self.names_for(path))
    }

    pub(crate) fn wait_loaded(&self, paths: &[PathBuf], timeout: Duration) -> bool {
        self.cache.wait_loaded(paths, timeout)
    }

    pub(crate) fn drive(&self) -> (u32, u64) {
        self.drive
    }

    /// Removals and arrivals of contents, as counted when [`contents`] was called.
    pub(crate) fn version(&self) -> (u64, u64) {
        self.version
    }
}

/// The file contents of the daemon, started by the first search.
static CONTENTS: OnceLock<Option<FileCache>> = OnceLock::new();

/// Drops what was kept for later commands and is large: contents, indexes and results. The file
/// lists and their watches stay for [`IDLE`]. Everything is read again when it is asked for.
pub fn release() {
    crate::tree_index::release();
    if let Some(cache) = CONTENTS.get().and_then(Option::as_ref) {
        cache.release();
    }
}

/// Call once before a search of `root`.
pub(crate) fn contents(root: &Path) -> Option<Contents> {
    if !ENABLED.load(Ordering::Relaxed) || !can_watch_reliably(root) {
        return None;
    }
    let cache = CONTENTS
        .get_or_init(|| FileCache::start(Limits::default()).ok())
        .as_ref()?;
    let drive = folder_identity(root.ancestors().last()?)?;
    let (visible_names, all_names) = names_states(root).unwrap_or((0, 0));
    cache.sync().then(|| Contents {
        cache,
        drive,
        visible_names,
        all_names,
        version: cache.version(),
    })
}

/// What a list depends on, besides the names in its folder.
#[derive(Default)]
pub(crate) struct Depends {
    /// The list has hidden files, so changes inside `.git` alter it.
    pub hidden: bool,
    /// Ignore rules that live outside the folder, as they are now.
    pub outside: Vec<u8>,
}

type Stored = Arc<dyn Any + Send + Sync>;

struct List {
    generation: u64,
    outside: Vec<u8>,
    len: usize,
    items: Stored,
    rules: Rules,
}

/// The ignore files inside the folder, each with the content that the walk read. The watch does not
/// report every write to a file that stays open, so only the oplock of a content proves it:
/// `None` until one walk ran while that oplock was held, and the list is not used before that.
type Rules = Vec<(PathBuf, Option<Arc<Cached>>)>;

/// The guarded contents of the ignore files of the last list, taken before something relies on them.
fn pin(contents: Option<Contents>, rules: &Rules) -> Rules {
    rules
        .iter()
        .map(|(path, _)| {
            (
                path.clone(),
                contents.and_then(|contents| contents.get(path)),
            )
        })
        .collect()
}

fn same(a: &Option<Arc<Cached>>, b: &Option<Arc<Cached>>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
}

struct Root {
    identity: (u32, u64),
    names: TreeWatch,
    writes: TreeWatch,
    /// Counts the changes that alter any list, and those that alter lists without hidden files.
    all: u64,
    visible: u64,
    /// Monotonic name-state tokens, never used twice: `all_state` advances on any repository name
    /// event, while `visible_state` advances only on non-`.git` name events.
    all_state: u64,
    visible_state: u64,
    used: Instant,
    lists: HashMap<String, List>,
}

impl Root {
    fn open(path: &Path, identity: (u32, u64)) -> Option<Self> {
        let state = new_state();
        Some(Self {
            identity,
            names: TreeWatch::new(path, TreeChanges::Names).ok()?,
            writes: TreeWatch::new(path, TreeChanges::Writes).ok()?,
            all: 0,
            visible: 0,
            all_state: state,
            visible_state: state,
            used: Instant::now(),
            lists: HashMap::new(),
        })
    }

    /// Reads the pending changes. False when some were lost.
    fn refresh(&mut self) -> bool {
        let (mut name_all, mut name_visible) = (false, false);
        let names = self.names.drain(&mut |path| {
            name_all = true;
            name_visible |= !inside_git_folder(path);
        });
        let (mut all, mut visible) = (name_all, name_visible);
        let writes = self.writes.drain(&mut |path| {
            if is_ignore_file(path) {
                all = true;
                visible = true;
            }
        });
        if name_all {
            self.all_state = new_state();
        }
        if name_visible {
            self.visible_state = new_state();
        }
        self.all += u64::from(all);
        self.visible += u64::from(visible);
        names.is_ok() && writes.is_ok()
    }

    fn generation(&self, hidden: bool) -> u64 {
        if hidden {
            self.all
        } else {
            self.visible
        }
    }
}

fn new_state() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The watched state of the folder `repository`, with the pending changes read. Opens the watch
/// when there is none.
fn watched<'a>(
    roots: &'a mut HashMap<PathBuf, Root>,
    repository: &Path,
    identity: (u32, u64),
) -> Option<&'a mut Root> {
    // Lost changes, or another folder at this path: watch it again from here on.
    let stale = roots
        .get_mut(repository)
        .is_some_and(|state| state.identity != identity || !state.refresh());
    if stale {
        roots.remove(repository);
    }
    if !roots.contains_key(repository) {
        if roots.len() >= MAX_ROOTS {
            let oldest = roots.iter().min_by_key(|(_, r)| r.used);
            if let Some(oldest) = oldest.map(|(path, _)| path.clone()) {
                roots.remove(&oldest);
            }
        }
        let state = Root::open(repository, identity)?;
        roots.insert(repository.to_path_buf(), state);
        close_idle_roots_later();
    }
    let state = roots.get_mut(repository)?;
    state.used = Instant::now();
    Some(state)
}

fn repository_of(folder: &Path) -> Option<&Path> {
    folder
        .ancestors()
        .find(|folder| folder.join(".git").exists())
}

/// Numbers that stay the same while no name changes in the repository of `folder`:
/// `(visible_state, all_state)` for non-`.git` and all repository name events respectively.
fn names_states(folder: &Path) -> Option<(u64, u64)> {
    let repository = repository_of(folder)?;
    let identity = folder_identity(repository)?;
    watched(&mut roots(), repository, identity).map(|root| (root.visible_state, root.all_state))
}

fn parts(path: &str) -> impl DoubleEndedIterator<Item = &str> {
    path.split(['\\', '/'])
}

fn is_ignore_file(path: &str) -> bool {
    let mut names = parts(path).rev();
    let name = names.next().unwrap_or_default().to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".gitignore" | ".ignore" | ".rgignore" | ".fdignore"
    ) || (name == "exclude" && names.next().is_some_and(|p| p.eq_ignore_ascii_case("info")))
}

/// A change below `.git` that no search without hidden files can see.
fn inside_git_folder(path: &str) -> bool {
    let mut names = parts(path);
    names.any(|n| n.eq_ignore_ascii_case(".git")) && names.next().is_some() && !is_ignore_file(path)
}

fn path_in_git_folder(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
}

fn roots() -> MutexGuard<'static, HashMap<PathBuf, Root>> {
    static ROOTS: OnceLock<Mutex<HashMap<PathBuf, Root>>> = OnceLock::new();
    ROOTS
        .get_or_init(Mutex::default)
        .lock()
        // A panic can leave a list half updated: start again.
        .unwrap_or_else(|poisoned| {
            let mut roots = poisoned.into_inner();
            roots.clear();
            roots
        })
}

fn close_idle_roots_later() {
    static SWEEPING: AtomicBool = AtomicBool::new(false);
    if SWEEPING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = thread::Builder::new()
        .name("walk-cache-sweep".into())
        .spawn(|| loop {
            thread::sleep(IDLE / 4);
            roots().retain(|_, root| root.used.elapsed() < IDLE);
        });
    if spawned.is_err() {
        SWEEPING.store(false, Ordering::Release);
    }
}

/// Permission to store the list that is about to be read from disk.
pub(crate) struct Ticket {
    repository: PathBuf,
    key: String,
    identity: (u32, u64),
    hidden: bool,
    generation: u64,
    all_generation: u64,
    all_state: u64,
    outside: Vec<u8>,
    root: PathBuf,
}

pub(crate) enum Lookup<T> {
    Hit(Arc<Vec<T>>),
    /// Walk the disk; with a ticket, the result can be stored.
    Miss(Option<Ticket>),
}

/// The stored list `key` of the folder `root`, if nothing changed since it was read.
///
/// The watch is on the whole Git repository of `root`, and only there: an open watch blocks the
/// rename of every parent folder, and folders inside a repository are renamed all the time.
pub(crate) fn lookup<T: Send + Sync + 'static>(
    root: &Path,
    key: String,
    depends: Depends,
) -> Lookup<T> {
    lookup_with(root, key, depends, None)
}

/// [`lookup`] for a caller that has the [`contents`] of `root` already, which cost several system
/// calls and a turn of the thread that serves the oplocks.
pub(crate) fn lookup_with<T: Send + Sync + 'static>(
    root: &Path,
    key: String,
    depends: Depends,
    have: Option<Contents>,
) -> Lookup<T> {
    if !ENABLED.load(Ordering::Relaxed) || !can_watch_reliably(root) {
        return Lookup::Miss(None);
    }
    let Some(repository) = repository_of(root) else {
        return Lookup::Miss(None);
    };
    let Some(identity) = folder_identity(repository) else {
        return Lookup::Miss(None);
    };
    let key = format!("{key}|{}", root.display());
    // A list of a folder inside `.git` changes with everything there.
    let in_git_folder = root.strip_prefix(repository).is_ok_and(|inside| {
        inside
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
    });
    let hidden = depends.hidden || in_git_folder;
    let known: Vec<PathBuf> = roots()
        .get(repository)
        .and_then(|state| state.lists.get(&key))
        .map(|list| list.rules.iter().map(|(path, _)| path.clone()).collect())
        .unwrap_or_default();
    // Not below the lock of the roots: `contents` takes it too.
    let before = if known.is_empty() {
        Vec::new()
    } else {
        let known = known.into_iter().map(|path| (path, None)).collect();
        pin(have.or_else(|| contents(root)), &known)
    };
    let mut roots = roots();
    let Some(state) = watched(&mut roots, repository, identity) else {
        return Lookup::Miss(None);
    };
    let generation = state.generation(hidden);
    let hit = state
        .lists
        .get(&key)
        .filter(|list| list.generation == generation && list.outside == depends.outside)
        .filter(|list| {
            list.rules.len() == before.len()
                && list
                    .rules
                    .iter()
                    .zip(&before)
                    .all(|((path, read), (now_path, now))| path == now_path && same(read, now))
        })
        .and_then(|list| Arc::clone(&list.items).downcast::<Vec<T>>().ok());
    match hit {
        Some(items) => Lookup::Hit(items),
        None => Lookup::Miss(Some(Ticket {
            repository: repository.to_path_buf(),
            key,
            identity,
            hidden,
            generation,
            all_generation: state.all,
            all_state: state.all_state,
            outside: depends.outside,
            root: root.to_path_buf(),
        })),
    }
}

impl Ticket {
    /// Stores a complete list, unless the folder changed while it was read.
    pub(crate) fn store<T: Send + Sync + 'static>(self, items: Vec<T>) -> Arc<Vec<T>> {
        let items = Arc::new(items);
        self.commit(Arc::clone(&items), Vec::new(), Vec::new());
        items
    }

    /// The same permission for a walk that starts now.
    fn renew(mut self) -> Option<Self> {
        let mut roots = roots();
        let state = watched(&mut roots, &self.repository, self.identity)?;
        self.generation = state.generation(self.hidden);
        Some(self)
    }

    /// True when no name event or ignore-file write has occurred in the repository since this
    /// ticket was created.
    fn all_unchanged(&self) -> bool {
        let mut roots = roots();
        let Some(state) = roots.get_mut(&self.repository) else {
            return false;
        };
        if state.identity != self.identity || !state.refresh() {
            roots.remove(&self.repository);
            return false;
        }
        state.all == self.all_generation && state.all_state == self.all_state
    }

    /// `before` are the contents pinned before the walk, `found` the ignore files that it saw.
    fn commit<T: Send + Sync + 'static>(
        self,
        items: Arc<Vec<T>>,
        before: Rules,
        found: Vec<PathBuf>,
    ) {
        let now = if found.is_empty() {
            Vec::new()
        } else {
            let found = found.into_iter().map(|path| (path, None)).collect();
            pin(contents(&self.root), &found)
        };
        let rules = now
            .into_iter()
            .map(|(path, now)| {
                let pinned = before.iter().find(|(before, _)| *before == path);
                let proven = pinned.is_some_and(|(_, before)| same(before, &now));
                (path, now.filter(|_| proven))
            })
            .collect();
        let mut roots = roots();
        let kept: usize = roots
            .values()
            .flat_map(|r| r.lists.values())
            .map(|l| l.len)
            .sum();
        if kept + items.len() > MAX_ENTRIES {
            roots.values_mut().for_each(|r| r.lists.clear());
        }
        let Some(state) = roots.get_mut(&self.repository) else {
            return;
        };
        if state.identity != self.identity || !state.refresh() {
            roots.remove(&self.repository);
            return;
        }
        if state.generation(self.hidden) == self.generation && items.len() <= MAX_ENTRIES {
            let list = List {
                generation: self.generation,
                outside: self.outside,
                len: items.len(),
                items: items as Stored,
                rules,
            };
            state.lists.insert(self.key, list);
        }
    }
}

/// One step of a walk.
pub(crate) enum Step<T> {
    Keep(T),
    /// The walk is incomplete, so its list is never stored.
    Fail(Option<T>),
}

enum Source<T, I> {
    Kept(Arc<Vec<T>>, usize),
    Disk(I, Option<(Ticket, Vec<T>)>),
}

/// Threads that read the folders of a tree. Folders are waited for more than they are computed.
fn walk_threads() -> usize {
    thread::available_parallelism().map_or(1, |n| n.get().min(16))
}

/// The order of `sort_by_file_path`, depth first with the names of a folder in order, as bytes:
/// comparing paths component by component costs more than the walk of a small tree.
fn order(path: &Path) -> Vec<u8> {
    let mut key = path.as_os_str().as_encoded_bytes().to_vec();
    key.iter_mut()
        .filter(|b| matches!(b, b'\\' | b'/'))
        .for_each(|b| *b = 0);
    key
}

struct Walked<T> {
    items: Vec<T>,
    folders: Vec<PathBuf>,
    /// No error and no stop.
    complete: bool,
}

/// What one thread of a walk saw, added to the whole when the thread ends.
struct Part<'a, T> {
    seen: Walked<T>,
    all: &'a Mutex<Walked<T>>,
}

impl<T> Drop for Part<'_, T> {
    fn drop(&mut self) {
        if let Ok(mut all) = self.all.lock() {
            all.items.append(&mut self.seen.items);
            all.folders.append(&mut self.seen.folders);
            all.complete &= self.seen.complete;
        }
    }
}

fn empty<T>() -> Walked<T> {
    Walked {
        items: Vec::new(),
        folders: Vec::new(),
        complete: true,
    }
}

/// Walks on several threads and puts the entries in the order of a walk on one.
fn walk_tree<T: Send>(
    builder: &ignore::WalkBuilder,
    pick: fn(&ignore::DirEntry) -> Option<T>,
    path: fn(&T) -> &Path,
    stop: &(dyn Fn() -> bool + Sync),
) -> Walked<T> {
    let all = Mutex::new(empty());
    let mut builder = builder.clone();
    builder.threads(walk_threads()).build_parallel().run(|| {
        let mut part = Part {
            seen: empty(),
            all: &all,
        };
        Box::new(move |entry| {
            if stop() {
                part.seen.complete = false;
                return ignore::WalkState::Quit;
            }
            match entry {
                Ok(entry) => {
                    if entry.file_type().is_some_and(|t| t.is_dir()) {
                        part.seen.folders.push(entry.path().to_path_buf());
                    }
                    part.seen.items.extend(pick(&entry));
                }
                Err(_) => part.seen.complete = false,
            }
            ignore::WalkState::Continue
        })
    });
    let mut walked = all.into_inner().unwrap_or_else(|poisoned| {
        let mut walked = poisoned.into_inner();
        walked.complete = false;
        walked
    });
    walked.items.sort_by_cached_key(|item| order(path(item)));
    walked
}

/// The entries of a tree, from the stored list or from disk. `pick` chooses what the list keeps of
/// each entry. A list read from disk is stored after the reply: see [`run_deferred`].
pub(crate) fn listed<T: Send + Sync + 'static>(
    lookup: Lookup<T>,
    builder: &ignore::WalkBuilder,
    pick: fn(&ignore::DirEntry) -> Option<T>,
    path: fn(&T) -> &Path,
    stop: &(dyn Fn() -> bool + Sync),
) -> Arc<Vec<T>> {
    let ticket = match lookup {
        Lookup::Hit(items) => return items,
        Lookup::Miss(ticket) => ticket,
    };
    let walked = walk_tree(builder, pick, path, stop);
    let items = Arc::new(walked.items);
    if let Some(ticket) = ticket.filter(|_| walked.complete) {
        let (builder, items) = (builder.clone(), Arc::clone(&items));
        let folders = walked.folders;
        defer(ticket.key.clone(), move || {
            keep(ticket, items, folders, &builder, pick, path);
        });
    }
    items
}

const PIN_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

/// Resolves [`contents`] once, enqueues any uncached ignore files once, and waits on the cache's
/// load-completion notification until every file has been attempted. Returns `None` immediately if
/// any ignore file remains uncached.
fn pin_and_wait(root: &Path, paths: &[PathBuf]) -> Option<Rules> {
    let contents = contents(root)?;
    let wanted: Rules = paths.iter().map(|path| (path.clone(), None)).collect();
    let mut pinned = pin(Some(contents), &wanted);
    let missing: Vec<PathBuf> = pinned
        .iter()
        .filter(|(_, content)| content.is_none())
        .map(|(path, _)| path.clone())
        .collect();
    if !missing.is_empty() {
        if !contents.wait_loaded(&missing, PIN_WAIT_TIMEOUT) {
            return None;
        }
        for (path, content) in &mut pinned {
            if content.is_none() {
                *content = contents.get_if_cached(path);
            }
        }
    }
    pinned
        .iter()
        .all(|(_, content)| content.is_some())
        .then_some(pinned)
}

fn same_folders(a: &mut [PathBuf], b: &mut [PathBuf]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

/// Stores the list of a walk. One with ignore files inside the folder is read a second time, with
/// the oplocks of those files held, which proves what the walk read.
fn keep<T: Send + Sync + 'static>(
    ticket: Ticket,
    items: Arc<Vec<T>>,
    mut folders: Vec<PathBuf>,
    builder: &ignore::WalkBuilder,
    pick: fn(&ignore::DirEntry) -> Option<T>,
    path: fn(&T) -> &Path,
) {
    let Some(first_found) = local_ignore_files(&folders) else {
        return;
    };
    if first_found.is_empty() {
        ticket.commit(items, Vec::new(), Vec::new());
        return;
    }
    let Some(pinned) = pin_and_wait(&ticket.root, &first_found) else {
        return;
    };
    let Some(ticket) = ticket.renew() else {
        return;
    };
    let mut walked = walk_tree(builder, pick, path, &|| false);
    if !walked.complete {
        return;
    }
    let found = if ticket.all_unchanged() && same_folders(&mut folders, &mut walked.folders) {
        Some(first_found)
    } else {
        local_ignore_files(&walked.folders)
    };
    if let Some(found) = found {
        ticket.commit(Arc::new(walked.items), pinned, found);
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// The names of the jobs that are queued or running, and the queued ones.
#[derive(Default)]
struct Deferred {
    names: HashSet<String>,
    queued: Vec<(String, Job)>,
}

/// Work that only serves later commands, by the name of what it makes.
fn deferred() -> MutexGuard<'static, Deferred> {
    static DEFERRED: OnceLock<Mutex<Deferred>> = OnceLock::new();
    DEFERRED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn defer(name: String, job: impl FnOnce() + Send + 'static) {
    let mut deferred = deferred();
    if deferred.names.insert(name.clone()) {
        deferred.queued.push((name, Box::new(job)));
    }
}

/// Starts what commands put off. The daemon calls it after it has sent a reply.
pub fn run_deferred() {
    let jobs = std::mem::take(&mut deferred().queued);
    if jobs.is_empty() {
        return;
    }
    let spawned = thread::Builder::new()
        .name("after-reply".into())
        .spawn(move || {
            for (name, job) in jobs {
                job();
                deferred().names.remove(&name);
            }
        });
    if spawned.is_err() {
        deferred().names.clear();
    }
}

/// The items of a walk: from the stored list, or from disk and then stored when the caller takes
/// them all. Yields `None` for a skipped step, as the walk does.
pub(crate) struct Items<T, I>(Source<T, I>);

impl<T, I> Items<T, I>
where
    T: Clone + Send + Sync + 'static,
    I: Iterator<Item = Step<T>>,
{
    pub(crate) fn new(lookup: Lookup<T>, walk: impl FnOnce() -> I) -> Self {
        Self(match lookup {
            Lookup::Hit(items) => Source::Kept(items, 0),
            Lookup::Miss(ticket) => Source::Disk(walk(), ticket.map(|t| (t, Vec::new()))),
        })
    }
}

impl<T, I> Iterator for Items<T, I>
where
    T: Clone + Send + Sync + 'static,
    I: Iterator<Item = Step<T>>,
{
    type Item = Option<T>;

    fn next(&mut self) -> Option<Option<T>> {
        match &mut self.0 {
            Source::Kept(items, at) => {
                let item = items.get(*at)?.clone();
                *at += 1;
                Some(Some(item))
            }
            Source::Disk(walk, record) => match walk.next() {
                Some(Step::Keep(item)) => {
                    if let Some((_, seen)) = record {
                        seen.push(item.clone());
                    }
                    Some(Some(item))
                }
                Some(Step::Fail(item)) => {
                    *record = None;
                    Some(item)
                }
                None => {
                    if let Some((ticket, seen)) = record.take() {
                        ticket.store(seen);
                    }
                    None
                }
            },
        }
    }
}

/// The ignore rules that apply to `root` from outside it: those of its parent folders, of its Git
/// repository and of the user. `own` is the ignore file of the tool itself.
pub(crate) fn outside_rules(root: &Path, own: &str) -> Vec<u8> {
    let mut rules = Vec::new();
    let mut add = |path: &Path| {
        // Most of these do not exist, and asking for attributes costs less than a failed open.
        if !axish_win32::dir_watch::exists(path) {
            return;
        }
        if let Ok(content) = std::fs::read(path) {
            rules.extend_from_slice(path.as_os_str().as_encoded_bytes());
            rules.push(0);
            rules.extend_from_slice(&content);
            rules.push(0);
        }
    };
    for (depth, folder) in root.ancestors().enumerate() {
        if depth > 0 {
            for name in [".gitignore", ".ignore", own, ".git/info/exclude"] {
                add(&folder.join(name));
            }
            // Its presence alone turns the Git rules on.
            if folder.join(".git").is_dir() {
                add(&folder.join(".git/HEAD"));
            }
        }
        // A linked worktree keeps its rules in the repository that it belongs to.
        let link = folder.join(".git");
        if let Ok(text) = std::fs::read_to_string(&link) {
            add(&link);
            if let Some(git_dir) = text.strip_prefix("gitdir:") {
                let git_dir = folder.join(git_dir.trim());
                let common = std::fs::read_to_string(git_dir.join("commondir"))
                    .map_or_else(|_| git_dir.clone(), |c| git_dir.join(c.trim()));
                add(&common.join("info/exclude"));
            }
        }
    }
    if let Some(global) = ignore::gitignore::gitconfig_excludes_path() {
        add(&global);
    }
    rules
}

#[cfg(test)]
static LOCAL_IGNORE_PASSES: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();

/// The ignore files that a walk of these folders reads. `None` when one of them is a link: a write
/// to its target is a change that nothing here sees.
fn local_ignore_files(folders: &[PathBuf]) -> Option<Vec<PathBuf>> {
    #[cfg(test)]
    if let Some(first) = folders.first() {
        if let Ok(mut passes) = LOCAL_IGNORE_PASSES.get_or_init(Mutex::default).lock() {
            passes.push(first.clone());
        }
    }
    local_ignore_files_with(folders, probe_path)
}

fn local_ignore_files_with<F>(folders: &[PathBuf], probe: F) -> Option<Vec<PathBuf>>
where
    F: Fn(&Path) -> PathKind + Sync,
{
    let local = |folders: &[PathBuf]| {
        let mut found = Vec::new();
        for folder in folders {
            for name in [
                ".gitignore",
                ".ignore",
                ".rgignore",
                ".fdignore",
                ".git/info/exclude",
            ] {
                let path = folder.join(name);
                match probe(&path) {
                    PathKind::Missing => {}
                    PathKind::Present => found.push(path),
                    PathKind::Link => return None,
                }
            }
        }
        Some(found)
    };
    thread::scope(|scope| {
        let parts: Vec<_> = folders
            .chunks(folders.len() / 8 + 1)
            .map(|chunk| scope.spawn(move || local(chunk)))
            .collect();
        let mut all = Vec::new();
        for part in parts {
            all.extend(part.join().ok()??);
        }
        Some(all)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// NTFS reports no change for a write of the same length to a file that stays open.
    #[test]
    fn an_ignore_file_written_through_an_open_handle_drops_the_list() {
        use std::io::{Seek, Write};

        enable();
        let root = std::env::temp_dir().join(format!("axish-walk-rules-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join(".gitignore"), "z.txt\n").unwrap();
        let mut rules = fs::OpenOptions::new()
            .write(true)
            .open(root.join(".gitignore"))
            .unwrap();

        // The names of the files, and whether they came from the stored list.
        let list = || {
            let lookup = lookup::<String>(&root, "rules".into(), Depends::default());
            let hit = matches!(lookup, Lookup::Hit(_));
            let builder = ignore::WalkBuilder::new(&root);
            let names = listed(
                lookup,
                &builder,
                |entry| {
                    entry
                        .file_type()
                        .is_some_and(|t| t.is_file())
                        .then(|| entry.file_name().to_string_lossy().into_owned())
                },
                |name| Path::new(name),
                &|| false,
            );
            run_deferred();
            (names.to_vec(), hit)
        };
        let until_kept = || {
            (0..200).any(|_| {
                thread::sleep(Duration::from_millis(5));
                list().1
            })
        };
        assert!(until_kept(), "never stored");
        assert_eq!(list().0, ["a.txt"]);

        rules.rewind().unwrap();
        rules.write_all(b"a.txt\n").unwrap();
        assert_eq!(list().0, Vec::<String>::new());
        drop(rules);
        let _ = fs::remove_dir_all(&root);
    }

    /// A list that outlives a change is a search that answers with old names.
    #[test]
    fn a_list_is_dropped_by_every_change_that_can_alter_it() {
        enable();
        let base = std::env::temp_dir().join(format!("axish-walk-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repository = base.join("repo");
        let root = repository.join("src");
        fs::create_dir_all(repository.join(".git/info")).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();

        // True when the list is still there; stores one when it is not.
        let kept = || {
            let depends = Depends {
                hidden: false,
                outside: outside_rules(&root, ".rgignore"),
            };
            match lookup::<u8>(&root, "test".into(), depends) {
                Lookup::Hit(_) => true,
                Lookup::Miss(ticket) => {
                    ticket.expect("the folder is watched").store(vec![1u8]);
                    false
                }
            }
        };
        assert!(!kept());
        assert!(kept());
        fs::write(root.join("a.txt"), "other content").unwrap();
        fs::write(repository.join(".git/index"), "git bookkeeping").unwrap();
        assert!(kept(), "names are the same");

        let changes: [(&str, &dyn Fn()); 7] = [
            ("create", &|| fs::write(root.join("b.txt"), "b").unwrap()),
            ("rename", &|| {
                fs::rename(root.join("b.txt"), root.join("c.txt")).unwrap()
            }),
            ("delete", &|| fs::remove_file(root.join("c.txt")).unwrap()),
            ("ignore file above the folder", &|| {
                fs::write(repository.join(".gitignore"), "a.txt\n").unwrap()
            }),
            ("rules of the repository", &|| {
                fs::write(repository.join(".git/info/exclude"), "x\n").unwrap()
            }),
            ("ignore file outside the repository", &|| {
                fs::write(base.join(".ignore"), "y\n").unwrap()
            }),
            ("another folder at the same path", &|| {
                fs::rename(&repository, base.join("old")).unwrap();
                fs::create_dir_all(repository.join(".git")).unwrap();
                fs::create_dir_all(&root).unwrap();
            }),
        ];
        for (name, change) in changes {
            change();
            assert!(!kept(), "stale after: {name}");
            assert!(kept(), "not stored again after: {name}");
        }

        // A change while the disk is read: that list is never used.
        let Lookup::Miss(Some(ticket)) = lookup::<u8>(&root, "raced".into(), Depends::default())
        else {
            panic!("expected a miss");
        };
        fs::write(root.join("late.txt"), "late").unwrap();
        ticket.store(vec![1u8]);
        let again = lookup::<u8>(&root, "raced".into(), Depends::default());
        assert!(matches!(again, Lookup::Miss(_)));
        let _ = fs::remove_dir_all(&base);
    }

    fn load_contents(root: &Path, path: &Path) -> Option<Arc<Cached>> {
        for _ in 0..5 {
            let c = contents(root)?;
            if let Some(data) = c.get(path) {
                return Some(data);
            }
            while !c.cache.idle() {
                thread::yield_now();
            }
        }
        None
    }

    #[test]
    fn git_churn_does_not_change_working_tree_names_state() {
        enable();
        let base =
            std::env::temp_dir().join(format!("axish-walk-cache-git-churn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repository = base.join("repo");
        let root = repository.join("src");
        let git_dir = repository.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(&root).unwrap();
        let work_file = root.join("a.txt");
        let git_file = git_dir.join("HEAD");
        fs::write(&work_file, "working tree\n").unwrap();
        fs::write(&git_file, "ref: refs/heads/main\n").unwrap();

        assert!(load_contents(&repository, &work_file).is_some());
        let before = contents(&repository).expect("contents available");
        assert_ne!(before.visible_names, 0);
        assert_eq!(before.names_for(&work_file), before.visible_names);

        // Create, rename, and delete files under `.git`.
        let tmp_a = git_dir.join("index.lock");
        let tmp_b = git_dir.join("index.next");
        fs::write(&tmp_a, "lock").unwrap();
        fs::rename(&tmp_a, &tmp_b).unwrap();
        fs::remove_file(&tmp_b).unwrap();

        let after = contents(&repository).expect("contents available");
        assert_eq!(
            after.visible_names, before.visible_names,
            ".git churn must not change working-tree names state"
        );
        assert_ne!(
            after.all_names, before.all_names,
            ".git churn must advance all_names state"
        );
        assert_eq!(after.names_for(&work_file), before.visible_names);
        assert_eq!(after.names_for(&git_file), after.all_names);
        assert_eq!(
            after.get(&work_file).map(|d| d.bytes.clone()),
            Some(b"working tree\n".to_vec())
        );

        // Outside a Git repository, both tokens stay 0.
        let outside = base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let outside_c = contents(&outside).expect("contents available outside git");
        assert_eq!(outside_c.visible_names, 0);
        assert_eq!(outside_c.all_names, 0);
        assert_eq!(outside_c.names_for(&outside.join("x.txt")), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn posix_rename_invalidates_git_and_working_tree_entries() {
        enable();
        let base = std::env::temp_dir().join(format!(
            "axish-walk-cache-posix-rename-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let repository = base.join("repo");
        let git_dir = repository.join(".git");
        let src_dir = repository.join("src");
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(&src_dir).unwrap();

        let git_target = git_dir.join("HEAD");
        let work_target = src_dir.join("work.txt");
        fs::write(&git_target, "old-git\n").unwrap();
        fs::write(&work_target, "old-work\n").unwrap();

        assert_eq!(
            load_contents(&repository, &git_target).map(|d| d.bytes.clone()),
            Some(b"old-git\n".to_vec())
        );
        assert_eq!(
            load_contents(&repository, &work_target).map(|d| d.bytes.clone()),
            Some(b"old-work\n".to_vec())
        );

        let before = contents(&repository).expect("contents available");

        // POSIX rename over a file inside `.git` invalidates that `.git` entry (for hidden-file
        // searches) without bumping working-tree `visible_names`.
        let git_tmp = git_dir.join("HEAD.tmp");
        fs::write(&git_tmp, "new-git\n").unwrap();
        fs::rename(&git_tmp, &git_target).unwrap();

        let after_git = contents(&repository).expect("contents available");
        assert_eq!(after_git.visible_names, before.visible_names);
        assert_ne!(after_git.all_names, before.all_names);
        let kept_git = after_git.get(&git_target).map(|d| d.bytes.clone());
        assert!(
            kept_git.is_none() || kept_git == Some(b"new-git\n".to_vec()),
            "stale .git entry after POSIX rename"
        );
        assert_eq!(
            after_git.get(&work_target).map(|d| d.bytes.clone()),
            Some(b"old-work\n".to_vec())
        );

        // POSIX rename over a working-tree file bumps `visible_names` and invalidates the entry.
        let work_tmp = src_dir.join("work.tmp");
        fs::write(&work_tmp, "new-work\n").unwrap();
        fs::rename(&work_tmp, &work_target).unwrap();

        let after_work = contents(&repository).expect("contents available");
        assert_ne!(after_work.visible_names, after_git.visible_names);
        assert_ne!(after_work.all_names, after_git.all_names);
        let kept_work = after_work.get(&work_target).map(|d| d.bytes.clone());
        assert!(
            kept_work.is_none() || kept_work == Some(b"new-work\n".to_vec()),
            "stale working-tree entry after POSIX rename"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn local_ignore_files_uses_single_probe_per_candidate_and_rejects_links() {
        use std::sync::atomic::AtomicUsize;

        let folders = vec![PathBuf::from("a"), PathBuf::from("b")];
        let probes = AtomicUsize::new(0);
        let found = local_ignore_files_with(&folders, |path| {
            probes.fetch_add(1, Ordering::Relaxed);
            if path == Path::new("a").join(".gitignore")
                || path == Path::new("b").join(".git/info/exclude")
            {
                PathKind::Present
            } else {
                PathKind::Missing
            }
        })
        .expect("no links present");

        assert_eq!(probes.load(Ordering::Relaxed), folders.len() * 5);
        assert_eq!(
            found,
            vec![
                PathBuf::from("a").join(".gitignore"),
                PathBuf::from("b").join(".git/info/exclude"),
            ]
        );

        let link_found = local_ignore_files_with(&folders, |path| {
            if path == Path::new("b").join(".ignore") {
                PathKind::Link
            } else {
                PathKind::Missing
            }
        });
        assert!(link_found.is_none(), "link candidate must abort");
    }

    #[test]
    fn keep_skips_second_ignore_pass_when_generation_unchanged() {
        enable();
        let root = std::env::temp_dir().join(format!(
            "axish-walk-cache-single-pass-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join(".gitignore"), "*.bak\n").unwrap();
        fs::write(root.join("sub/a.txt"), "ok\n").unwrap();

        let passes_for_root = || {
            LOCAL_IGNORE_PASSES
                .get_or_init(Mutex::default)
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.starts_with(&root))
                .count()
        };
        let list = || {
            let lookup = lookup::<String>(&root, "single-pass".into(), Depends::default());
            let hit = matches!(lookup, Lookup::Hit(_));
            let builder = ignore::WalkBuilder::new(&root);
            let names = listed(
                lookup,
                &builder,
                |entry| {
                    entry
                        .file_type()
                        .is_some_and(|t| t.is_file())
                        .then(|| entry.file_name().to_string_lossy().into_owned())
                },
                |name| Path::new(name),
                &|| false,
            );
            run_deferred();
            (names.to_vec(), hit)
        };

        // The other tests share the content cache, which reads nothing for a moment after they
        // remove many files. A list is then not kept, and the next walk tries again.
        let passes = (0..10).find_map(|attempt| {
            let before = passes_for_root();
            let (_, hit) = list();
            assert!(attempt > 0 || !hit);
            (0..200)
                .any(|_| {
                    thread::sleep(Duration::from_millis(5));
                    matches!(
                        lookup::<String>(&root, "single-pass".into(), Depends::default()),
                        Lookup::Hit(_)
                    )
                })
                .then(|| passes_for_root() - before)
        });
        assert_eq!(
            passes.expect("list should be cached"),
            1,
            "second local_ignore_files pass should be skipped when generation is unchanged"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keep_aborts_promptly_on_locked_ignore_file() {
        use std::os::windows::fs::OpenOptionsExt;

        enable();
        let root = std::env::temp_dir().join(format!(
            "axish-walk-cache-locked-ignore-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("a.txt"), "ok\n").unwrap();
        let ignore_path = root.join(".gitignore");
        fs::write(&ignore_path, "*.bak\n").unwrap();

        let _locked = fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&ignore_path)
            .unwrap();

        let Lookup::Miss(Some(ticket)) =
            lookup::<String>(&root, "locked-ignore".into(), Depends::default())
        else {
            panic!("expected a miss with ticket");
        };
        let builder = ignore::WalkBuilder::new(&root);
        let items = Arc::new(vec!["a.txt".to_string()]);
        let folders = vec![root.clone()];

        let started = Instant::now();
        keep(
            ticket,
            items,
            folders,
            &builder,
            |entry| {
                entry
                    .file_type()
                    .is_some_and(|t| t.is_file())
                    .then(|| entry.file_name().to_string_lossy().into_owned())
            },
            |name| Path::new(name),
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(500),
            "keep stalled for {elapsed:?} on locked ignore file"
        );
        assert!(matches!(
            lookup::<String>(&root, "locked-ignore".into(), Depends::default()),
            Lookup::Miss(_)
        ));

        drop(_locked);
        let _ = fs::remove_dir_all(&root);
    }
}
