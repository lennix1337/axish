//! Reads the folders of a tree on several threads. Each caller puts them in its own order, so a
//! walk answers as one on a single thread does, only sooner.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread;

struct Queue<T> {
    waiting: Vec<(PathBuf, usize)>,
    reading: usize,
    read: HashMap<PathBuf, T>,
}

/// `read` gets a folder and its depth below `root`, and gives what to keep of it and the folders
/// to read next. Stops early, with folders missing, once `stop` answers true.
pub(crate) fn read_tree<T: Send>(
    root: &Path,
    stop: &(dyn Fn() -> bool + Sync),
    read: impl Fn(&Path, usize) -> (T, Vec<PathBuf>) + Sync,
) -> HashMap<PathBuf, T> {
    let (first, below) = read(root, 0);
    let mut done = HashMap::from([(root.to_path_buf(), first)]);
    if below.is_empty() {
        return done;
    }
    let queue = Mutex::new(Queue {
        waiting: below.into_iter().map(|folder| (folder, 1)).collect(),
        reading: 0,
        read: done,
    });
    let wake = Condvar::new();
    let work = || {
        let mut state = queue.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if stop() {
                state.waiting.clear();
            }
            let Some((folder, depth)) = state.waiting.pop() else {
                if state.reading == 0 {
                    break;
                }
                state = wake.wait(state).unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            state.reading += 1;
            drop(state);
            let (kept, below) = read(&folder, depth);
            state = queue.lock().unwrap_or_else(PoisonError::into_inner);
            state.reading -= 1;
            state.read.insert(folder, kept);
            state
                .waiting
                .extend(below.into_iter().map(|folder| (folder, depth + 1)));
            wake.notify_all();
        }
        wake.notify_all();
    };
    let threads = thread::available_parallelism().map_or(1, |n| n.get().min(16));
    thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(work);
        }
        work();
    });
    done = queue
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .read;
    done
}
