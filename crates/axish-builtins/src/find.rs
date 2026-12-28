//! In-process `find` for the common forms: start folders, `-name`, `-iname`, `-type f|d`,
//! `-maxdepth`, `-mindepth`, `!` and `-o`. The output is that of GNU find in Git Bash, order
//! included; everything else goes to GNU find.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::folders;
use crate::walk_cache::{self, Depends, Lookup};
use crate::{write_all_checked, StreamBuiltinOutcome};

const ATTRIBUTE_READONLY: u32 = 0x1;
const ATTRIBUTE_SYSTEM: u32 = 0x4;
const ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Debug)]
enum Test {
    /// The pattern, and whether case is ignored.
    Name(Vec<char>, bool),
    Folder(bool),
}

#[derive(Debug)]
struct Find {
    starts: Vec<String>,
    /// Alternatives (`-o`) of tests that must all hold, each possibly negated.
    any: Vec<Vec<(bool, Test)>>,
    min_depth: usize,
    max_depth: usize,
}

/// An entry below a start folder.
#[derive(Clone)]
struct Found {
    /// Relative to the start, with `/`.
    path: String,
    folder: bool,
}

/// True when the in-process `find` knows these arguments.
pub fn supports(args: &[String]) -> bool {
    Find::parse(args).is_some()
}

/// A start folder that GNU find would read as the same folder and print as typed.
fn plain_start(start: &str) -> bool {
    let rest = match start.as_bytes() {
        [drive, b':', b'/', _, ..] if drive.is_ascii_alphabetic() => &start[3..],
        _ => start,
    };
    !rest.is_empty()
        && !rest.starts_with(['/', '~'])
        && !rest.contains(['\\', ':', '*', '?', '['])
        && rest
            .split('/')
            .all(|part| matches!(part, "." | "..") || !part.ends_with(['.', ' ']))
}

impl Find {
    fn parse(args: &[String]) -> Option<Self> {
        let mut words = args.iter().map(String::as_str).peekable();
        let mut starts = Vec::new();
        while let Some(word) = words.next_if(|w| !w.starts_with('-') && *w != "!") {
            if !plain_start(word) {
                return None;
            }
            starts.push(word.to_string());
        }
        if starts.is_empty() {
            starts.push(".".to_string());
        }
        let mut find = Self {
            starts,
            any: vec![Vec::new()],
            min_depth: 0,
            max_depth: usize::MAX,
        };
        let (mut negate, mut operator, mut printed) = (false, false, false);
        while let Some(word) = words.next() {
            // `-print` is only the default action when nothing follows it.
            if printed {
                return None;
            }
            let test = match word {
                "-maxdepth" | "-mindepth" => {
                    // After a test GNU find warns about the order.
                    if find.any.len() > 1 || !find.any[0].is_empty() || negate {
                        return None;
                    }
                    let value = words.next()?;
                    if !value.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    let depth = value.parse().ok()?;
                    if word == "-maxdepth" {
                        find.max_depth = depth;
                    } else {
                        find.min_depth = depth;
                    }
                    continue;
                }
                "!" | "-not" => {
                    negate = !negate;
                    operator = true;
                    continue;
                }
                "-o" | "-or" | "-a" | "-and" => {
                    if operator || find.any.last()?.is_empty() {
                        return None;
                    }
                    if matches!(word, "-o" | "-or") {
                        find.any.push(Vec::new());
                    }
                    operator = true;
                    continue;
                }
                "-print" => {
                    if operator || find.any.len() > 1 {
                        return None;
                    }
                    printed = true;
                    continue;
                }
                "-name" | "-iname" => {
                    let pattern = words.next()?;
                    let ignore_case = word == "-iname";
                    // Brackets, escapes and the case of other alphabets stay with GNU find, and so does
                    // `?`: the locale decides whether it is one byte or one character.
                    if pattern.contains(['[', '\\', '/', '?'])
                        || (ignore_case && !pattern.is_ascii())
                    {
                        return None;
                    }
                    Test::Name(pattern.chars().collect(), ignore_case)
                }
                "-type" => match words.next()? {
                    "f" => Test::Folder(false),
                    "d" => Test::Folder(true),
                    _ => return None,
                },
                _ => return None,
            };
            find.any.last_mut()?.push((negate, test));
            negate = false;
            operator = false;
        }
        let dangling = operator || (find.any.len() > 1 && find.any.last()?.is_empty());
        (!dangling).then_some(find)
    }

    fn selects(&self, name: &str, folder: bool, depth: usize) -> bool {
        depth >= self.min_depth
            && self.any.iter().any(|all| {
                all.iter().all(|(negate, test)| {
                    let holds = match test {
                        Test::Name(pattern, ignore_case) => wildcard(pattern, name, *ignore_case),
                        Test::Folder(wanted) => *wanted == folder,
                    };
                    holds != *negate
                })
            })
    }
}

/// `*` as `fnmatch` reads it; a leading dot is like any character, as in GNU find.
fn wildcard(pattern: &[char], name: &str, ignore_case: bool) -> bool {
    let name: Vec<char> = name.chars().collect();
    let same = |a: char, b: char| a == b || (ignore_case && a.eq_ignore_ascii_case(&b));
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if pattern.get(p) == Some(&'*') {
            star = Some((p, n));
            p += 1;
        } else if pattern.get(p).is_some_and(|&c| same(c, name[n])) {
            p += 1;
            n += 1;
        } else if let Some((at, matched)) = star {
            p = at + 1;
            n = matched + 1;
            star = Some((at, n));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// The entries of one folder in the order of the file system, or `None` when Git Bash could show the
/// tree in another way: links, system files, names that Windows changes, folders that cannot be
/// read.
fn frame(folder: &Path) -> Option<Vec<(String, bool)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(folder).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        let meta = entry.metadata().ok()?;
        let attributes = meta.file_attributes();
        let is_folder = meta.is_dir();
        let link_like = attributes & ATTRIBUTE_REPARSE_POINT != 0
            || (!is_folder && attributes & ATTRIBUTE_SYSTEM != 0)
            || (attributes & ATTRIBUTE_READONLY != 0
                && name.to_ascii_lowercase().ends_with(".lnk"));
        if link_like
            || name.ends_with(['.', ' '])
            || name.chars().any(|c| ('\u{f000}'..='\u{f0ff}').contains(&c))
        {
            return None;
        }
        entries.push((name, is_folder));
    }
    Some(entries)
}

type Frames = HashMap<PathBuf, Option<Vec<(String, bool)>>>;

/// Adds the entries of `folder`, each folder right before its own entries.
fn walk(
    frames: &mut Frames,
    folder: &Path,
    shown: &str,
    depth: usize,
    out: &mut Vec<Found>,
) -> Option<()> {
    for (name, is_folder) in frames.remove(folder)?? {
        let path = if shown.is_empty() {
            name.clone()
        } else {
            format!("{shown}/{name}")
        };
        out.push(Found {
            path: path.clone(),
            folder: is_folder,
        });
        if is_folder && depth > 1 {
            walk(frames, &folder.join(name), &path, depth - 1, out)?;
        }
    }
    Some(())
}

fn entries(
    root: &Path,
    max_depth: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<std::sync::Arc<Vec<Found>>> {
    let depends = Depends {
        hidden: true,
        ..Depends::default()
    };
    let ticket = match walk_cache::lookup(root, format!("find|{max_depth}"), depends) {
        Lookup::Hit(entries) => return Some(entries),
        Lookup::Miss(ticket) => ticket,
    };
    let mut out = Vec::new();
    if max_depth > 0 {
        let mut frames = folders::read_tree(root, stop, |folder, depth| {
            let entries = frame(folder);
            let below = entries
                .iter()
                .flatten()
                .filter(|(_, is_folder)| *is_folder && depth + 1 < max_depth)
                .map(|(name, _)| folder.join(name))
                .collect();
            (entries, below)
        });
        // A stopped read left folders out.
        if stop() {
            return None;
        }
        walk(&mut frames, root, "", max_depth, &mut out)?;
    }
    Some(match ticket {
        Some(ticket) => ticket.store(out),
        None => std::sync::Arc::new(out),
    })
}

pub fn run_find_stream(
    args: &[String],
    cwd: &Path,
    stdout: &mut dyn Write,
    stop: &(dyn Fn() -> bool + Sync),
) -> StreamBuiltinOutcome {
    let Some(find) = Find::parse(args) else {
        return StreamBuiltinOutcome::Fallback;
    };
    // Every tree is read before the first line, so GNU find can still take over.
    let mut trees = Vec::new();
    for start in &find.starts {
        let root: PathBuf = cwd.join(start).components().collect();
        let plain_folder = fs::symlink_metadata(&root)
            .is_ok_and(|m| m.is_dir() && m.file_attributes() & ATTRIBUTE_REPARSE_POINT == 0);
        if !plain_folder {
            return StreamBuiltinOutcome::Fallback;
        }
        match entries(&root, find.max_depth, stop) {
            Some(tree) => trees.push(tree),
            None => return StreamBuiltinOutcome::Fallback,
        }
    }
    let handled = StreamBuiltinOutcome::Handled {
        exit_code: 0,
        route: "find-inproc",
    };
    let mut out = String::new();
    for (start, tree) in find.starts.iter().zip(&trees) {
        let trimmed = start.trim_end_matches('/');
        let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
        if find.selects(base, true, 0) {
            out.push_str(start);
            out.push('\n');
        }
        let separator = if start.ends_with('/') { "" } else { "/" };
        for found in tree.iter() {
            let (depth, name) = match found.path.rsplit_once('/') {
                Some((parents, name)) => (parents.split('/').count() + 1, name),
                None => (1, found.path.as_str()),
            };
            if find.selects(name, found.folder, depth) {
                out.extend([start, separator, &found.path, "\n"]);
            }
            if out.len() >= 64 * 1024 {
                if stop() || !write_all_checked(stdout, out.as_bytes()) {
                    return handled;
                }
                out.clear();
            }
        }
    }
    write_all_checked(stdout, out.as_bytes());
    handled
}
