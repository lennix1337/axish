//! File lists of folder trees, kept by the daemon between commands, and the way to the file
//! contents that it keeps.
//!
//! A list is used only when the kernel reports no change that can alter it, and the pending
//! changes are read right before each use. Anything doubtful drops the list. The notifications
//! are not used for contents: [`axish_win32::file_cache`] guards those with oplocks.

use std::any::Any;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use axish_win32::dir_watch::{
    can_watch_reliably, folder_identity, is_link, TreeChanges, TreeWatch,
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
}

/// Call once before a search of `root`.
pub(crate) fn contents(root: &Path) -> Option<Contents> {
    static CACHE: OnceLock<Option<FileCache>> = OnceLock::new();
    if !ENABLED.load(Ordering::Relaxed) || !can_watch_reliably(root) {
        return None;
    }
    let cache = CACHE
        .get_or_init(|| FileCache::start(Limits::default()).ok())
        .as_ref()?;
    let drive = folder_identity(root.ancestors().last()?)?;
    let (visible_names, all_names) = names_states(root).unwrap_or((0, 0));
    cache.sync().then_some(Contents {
        cache,
        drive,
        visible_names,
        all_names,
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
    outside: Vec<u8>,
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
    let mut roots = roots();
    let Some(state) = watched(&mut roots, repository, identity) else {
        return Lookup::Miss(None);
    };
    let generation = state.generation(hidden);
    let hit = state
        .lists
        .get(&key)
        .filter(|list| list.generation == generation && list.outside == depends.outside)
        .and_then(|list| Arc::clone(&list.items).downcast::<Vec<T>>().ok());
    match hit {
        Some(items) => Lookup::Hit(items),
        None => Lookup::Miss(Some(Ticket {
            repository: repository.to_path_buf(),
            key,
            identity,
            hidden,
            generation,
            outside: depends.outside,
        })),
    }
}

impl Ticket {
    /// Stores a complete list, unless the folder changed while it was read.
    pub(crate) fn store<T: Send + Sync + 'static>(self, items: Vec<T>) -> Arc<Vec<T>> {
        let items = Arc::new(items);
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
            return items;
        };
        if state.identity != self.identity || !state.refresh() {
            roots.remove(&self.repository);
            return items;
        }
        if state.generation(self.hidden) == self.generation && items.len() <= MAX_ENTRIES {
            let list = List {
                generation: self.generation,
                outside: self.outside,
                len: items.len(),
                items: Arc::clone(&items) as Stored,
            };
            state.lists.insert(self.key, list);
        }
        items
    }
}

/// One step of a walk.
pub(crate) enum Step<T> {
    Keep(T),
    Skip,
    /// The walk is incomplete, so its list is never stored.
    Fail(Option<T>),
}

enum Source<T, I> {
    Kept(Arc<Vec<T>>, usize),
    Disk(I, Option<(Ticket, Vec<T>)>),
}

/// Turns the walk of the `ignore` crate into steps: `pick` chooses what the list keeps of each entry.
pub(crate) fn ignore_walk<T>(
    walk: ignore::Walk,
    stored: bool,
    mut pick: impl FnMut(&ignore::DirEntry) -> Option<T>,
) -> impl Iterator<Item = Step<T>> {
    let mut walk = Some(walk);
    let mut folders = Vec::new();
    std::iter::from_fn(move || match walk.as_mut()?.next() {
        Some(Ok(entry)) => {
            if stored && entry.file_type().is_some_and(|t| t.is_dir()) {
                folders.push(entry.path().to_path_buf());
            }
            Some(pick(&entry).map_or(Step::Skip, Step::Keep))
        }
        Some(Err(_)) => Some(Step::Fail(None)),
        None => {
            walk = None;
            (stored && !ignore_files_are_local(&folders)).then_some(Step::Fail(None))
        }
    })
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
                Some(Step::Skip) => Some(None),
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

/// False when an ignore file in one of these folders is a link: a write to its target is a change
/// that the watch of the tree does not see.
fn ignore_files_are_local(folders: &[PathBuf]) -> bool {
    let local = |folders: &[PathBuf]| {
        folders.iter().all(|folder| {
            [".gitignore", ".ignore"]
                .iter()
                .all(|name| !is_link(&folder.join(name)))
        })
    };
    thread::scope(|scope| {
        let parts: Vec<_> = folders
            .chunks(folders.len() / 8 + 1)
            .map(|chunk| scope.spawn(move || local(chunk)))
            .collect();
        parts.into_iter().all(|part| part.join().unwrap_or(false))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
}
