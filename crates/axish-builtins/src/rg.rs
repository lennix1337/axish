use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use grep_printer::StandardBuilder;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use ignore::{WalkBuilder, WalkState};

use crate::BuiltinOutcome;

#[derive(Debug, Default)]
struct RgOpts {
    patterns: Vec<String>,
    paths: Vec<PathBuf>,
    explicit_dot: bool,
    line_number: Option<bool>,
    with_filename: Option<bool>,
    ignore_case: bool,
    smart_case: bool,
    fixed_strings: bool,
    word_regexp: bool,
    files_with_matches: bool,
    count: bool,
    files_only: bool,
    quiet: bool,
    hidden: bool,
    no_ignore: bool,
    before_context: usize,
    after_context: usize,
    max_count: Option<u64>,
    globs: Vec<String>,
    types: Vec<String>,
    types_not: Vec<String>,
}

fn parse_rg_args(args: &[String]) -> Option<Result<RgOpts, String>> {
    let mut opts = RgOpts::default();
    let mut positional = Vec::new();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && a.starts_with('-') && a.len() > 1 {
            // Check explicit long flags first
            if a.starts_with("--") {
                let (flag, val) = match a.split_once('=') {
                    Some((f, v)) => (f, Some(v)),
                    None => (a.as_str(), None),
                };
                match flag {
                    "--line-number" => opts.line_number = Some(true),
                    "--no-line-number" => opts.line_number = Some(false),
                    "--with-filename" => opts.with_filename = Some(true),
                    "--no-filename" => opts.with_filename = Some(false),
                    "--ignore-case" => opts.ignore_case = true,
                    "--case-sensitive" => {
                        opts.ignore_case = false;
                        opts.smart_case = false;
                    }
                    "--smart-case" => opts.smart_case = true,
                    "--fixed-strings" => opts.fixed_strings = true,
                    "--word-regexp" => opts.word_regexp = true,
                    "--files-with-matches" => opts.files_with_matches = true,
                    "--count" => opts.count = true,
                    "--files" => opts.files_only = true,
                    "--quiet" => opts.quiet = true,
                    "--hidden" => opts.hidden = true,
                    "--no-ignore" => opts.no_ignore = true,
                    "--no-heading" => {}
                    "--color" => {
                        let v = match val {
                            Some(v) => v,
                            None => {
                                i += 1;
                                args.get(i)?.as_str()
                            }
                        };
                        if v != "never" && v != "auto" {
                            return None;
                        }
                    }
                    "--context" | "--after-context" | "--before-context" | "--max-count"
                    | "--glob" | "--type" | "--type-not" | "--regexp" => {
                        let v = match val {
                            Some(v) => v.to_string(),
                            None => {
                                i += 1;
                                args.get(i)?.clone()
                            }
                        };
                        match flag {
                            "--context" => {
                                let n = match v.parse::<usize>() {
                                    Ok(n) => n,
                                    Err(_) => {
                                        return Some(Err(format!("invalid --context value: {v}")))
                                    }
                                };
                                opts.before_context = n;
                                opts.after_context = n;
                            }
                            "--after-context" => {
                                opts.after_context = match v.parse() {
                                    Ok(n) => n,
                                    Err(_) => {
                                        return Some(Err(format!(
                                            "invalid --after-context value: {v}"
                                        )))
                                    }
                                };
                            }
                            "--before-context" => {
                                opts.before_context = match v.parse() {
                                    Ok(n) => n,
                                    Err(_) => {
                                        return Some(Err(format!(
                                            "invalid --before-context value: {v}"
                                        )))
                                    }
                                };
                            }
                            "--max-count" => {
                                opts.max_count = match v.parse() {
                                    Ok(n) => Some(n),
                                    Err(_) => {
                                        return Some(Err(format!("invalid --max-count value: {v}")))
                                    }
                                };
                            }
                            "--glob" => opts.globs.push(v),
                            "--type" => opts.types.push(v),
                            "--type-not" => opts.types_not.push(v),
                            "--regexp" => opts.patterns.push(v),
                            _ => unreachable!(),
                        }
                    }
                    _ => return None, // Unsupported long flag -> transparent fallback to real rg.exe
                }
                i += 1;
                continue;
            }

            // Short flags (can be bundled, e.g., -ni, or take a value like -g, -C, -n)
            let bytes = a.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'n' => opts.line_number = Some(true),
                    b'N' => opts.line_number = Some(false),
                    b'H' => opts.with_filename = Some(true),
                    b'h' => opts.with_filename = Some(false),
                    b'i' => opts.ignore_case = true,
                    b's' => {
                        opts.ignore_case = false;
                        opts.smart_case = false;
                    }
                    b'S' => opts.smart_case = true,
                    b'F' => opts.fixed_strings = true,
                    b'w' => opts.word_regexp = true,
                    b'l' => opts.files_with_matches = true,
                    b'c' => opts.count = true,
                    b'q' => opts.quiet = true,
                    b'.' => opts.hidden = true,
                    b'u' => opts.no_ignore = true,
                    b'C' | b'A' | b'B' | b'm' | b'g' | b't' | b'T' | b'e' => {
                        let ch = bytes[j];
                        let val = if j + 1 < bytes.len() {
                            a[j + 1..].to_string()
                        } else {
                            i += 1;
                            args.get(i)?.clone()
                        };
                        match ch {
                            b'C' => {
                                let n = match val.parse::<usize>() {
                                    Ok(n) => n,
                                    Err(_) => return Some(Err(format!("invalid -C value: {val}"))),
                                };
                                opts.before_context = n;
                                opts.after_context = n;
                            }
                            b'A' => {
                                opts.after_context = match val.parse() {
                                    Ok(n) => n,
                                    Err(_) => return Some(Err(format!("invalid -A value: {val}"))),
                                };
                            }
                            b'B' => {
                                opts.before_context = match val.parse() {
                                    Ok(n) => n,
                                    Err(_) => return Some(Err(format!("invalid -B value: {val}"))),
                                };
                            }
                            b'm' => {
                                opts.max_count = match val.parse() {
                                    Ok(n) => Some(n),
                                    Err(_) => return Some(Err(format!("invalid -m value: {val}"))),
                                };
                            }
                            b'g' => opts.globs.push(val),
                            b't' => opts.types.push(val),
                            b'T' => opts.types_not.push(val),
                            b'e' => opts.patterns.push(val),
                            _ => unreachable!(),
                        }
                        break;
                    }
                    _ => return None, // Unsupported short flag -> fallback
                }
                j += 1;
            }
            i += 1;
            continue;
        }

        positional.push(a.clone());
        i += 1;
    }

    if opts.files_only {
        for p in positional {
            opts.paths.push(PathBuf::from(p));
        }
    } else if opts.patterns.is_empty() {
        if positional.is_empty() {
            return None; // Let real rg print help or read stdin
        }
        opts.patterns.push(positional.remove(0));
        for p in positional {
            opts.paths.push(PathBuf::from(p));
        }
    } else {
        for p in positional {
            opts.paths.push(PathBuf::from(p));
        }
    }

    opts.explicit_dot = opts.paths.len() == 1 && opts.paths[0] == Path::new(".");
    if opts.paths.is_empty() {
        opts.paths.push(PathBuf::from("."));
    }

    // Standard ripgrep default: `-n` is not forced when piped unless requested; we preserve explicit choice,
    // and default `with_filename` to true if searching multiple paths or a directory.
    Some(Ok(opts))
}

pub fn run_rg(args: &[String], cwd: &Path) -> BuiltinOutcome {
    let opts = match parse_rg_args(args) {
        None => return BuiltinOutcome::Fallback,
        Some(Err(msg)) => {
            return BuiltinOutcome::Handled {
                exit_code: 2,
                stdout: Vec::new(),
                stderr: format!("rg: {msg}\n").into_bytes(),
                route: "rg-inproc",
            }
        }
        Some(Ok(o)) => o,
    };

    let resolved_paths: Vec<PathBuf> = opts
        .paths
        .iter()
        .map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                cwd.join(p)
            }
        })
        .collect();

    for p in &resolved_paths {
        if !p.exists() {
            return BuiltinOutcome::Handled {
                exit_code: 2,
                stdout: Vec::new(),
                stderr: format!("rg: {}: No such file or directory\n", p.display()).into_bytes(),
                route: "rg-inproc",
            };
        }
    }

    let multiple_targets = resolved_paths.len() > 1 || resolved_paths.iter().any(|p| p.is_dir());
    let show_path = opts.with_filename.unwrap_or(multiple_targets);
    let show_line_number = opts.line_number.unwrap_or(false);

    let mut walk_builder = WalkBuilder::new(&resolved_paths[0]);
    for extra in &resolved_paths[1..] {
        walk_builder.add(extra);
    }
    walk_builder.hidden(!opts.hidden);
    if opts.no_ignore {
        walk_builder
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false);
    }

    if !opts.globs.is_empty() {
        let mut ov = OverrideBuilder::new(cwd);
        for g in &opts.globs {
            if let Err(e) = ov.add(g) {
                return BuiltinOutcome::Handled {
                    exit_code: 2,
                    stdout: Vec::new(),
                    stderr: format!("rg: invalid glob '{g}': {e}\n").into_bytes(),
                    route: "rg-inproc",
                };
            }
        }
        match ov.build() {
            Ok(built) => {
                walk_builder.overrides(built);
            }
            Err(e) => {
                return BuiltinOutcome::Handled {
                    exit_code: 2,
                    stdout: Vec::new(),
                    stderr: format!("rg: glob build error: {e}\n").into_bytes(),
                    route: "rg-inproc",
                };
            }
        }
    }

    if !opts.types.is_empty() || !opts.types_not.is_empty() {
        let mut tb = TypesBuilder::new();
        tb.add_defaults();
        for t in &opts.types {
            tb.select(t);
        }
        for t in &opts.types_not {
            tb.negate(t);
        }
        match tb.build() {
            Ok(types) => {
                walk_builder.types(types);
            }
            Err(e) => {
                return BuiltinOutcome::Handled {
                    exit_code: 2,
                    stdout: Vec::new(),
                    stderr: format!("rg: type error: {e}\n").into_bytes(),
                    route: "rg-inproc",
                };
            }
        }
    }

    if opts.files_only {
        return run_files_only(walk_builder, cwd, opts.explicit_dot);
    }

    let mut regex_builder = RegexMatcherBuilder::new();
    regex_builder
        .case_insensitive(opts.ignore_case)
        .case_smart(opts.smart_case)
        .fixed_strings(opts.fixed_strings)
        .word(opts.word_regexp);

    let matcher = match regex_builder.build_many(&opts.patterns) {
        Ok(m) => m,
        Err(e) => {
            return BuiltinOutcome::Handled {
                exit_code: 2,
                stdout: Vec::new(),
                stderr: format!("rg: regex error: {e}\n").into_bytes(),
                route: "rg-inproc",
            };
        }
    };

    let (tx, rx) = mpsc::channel::<(PathBuf, Vec<u8>, u64)>();

    walk_builder.build_parallel().run(|| {
        let tx = tx.clone();
        let matcher = matcher.clone();
        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(b'\x00'))
            // The UTF8 sink used by -c/-l/-q errors out unless line numbers are enabled.
            .line_number(
                show_line_number
                    || opts.before_context > 0
                    || opts.after_context > 0
                    || opts.count
                    || opts.files_with_matches
                    || opts.quiet,
            )
            .before_context(opts.before_context)
            .after_context(opts.after_context)
            .max_matches(opts.max_count)
            .build();

        Box::new(move |entry| {
            let Ok(dent) = entry else {
                return WalkState::Continue;
            };
            if !dent.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let path = dent.path();

            if opts.files_with_matches || opts.quiet {
                let mut matched = false;
                let _ = searcher.search_path(
                    &matcher,
                    path,
                    grep_searcher::sinks::UTF8(|_, _| {
                        matched = true;
                        Ok(false)
                    }),
                );
                if matched {
                    let _ = tx.send((path.to_path_buf(), Vec::new(), 1));
                    if opts.quiet {
                        return WalkState::Quit;
                    }
                }
                return WalkState::Continue;
            }

            if opts.count {
                let mut count: u64 = 0;
                let _ = searcher.search_path(
                    &matcher,
                    path,
                    grep_searcher::sinks::UTF8(|_, _| {
                        count += 1;
                        if opts.max_count.is_some_and(|m| count >= m) {
                            Ok(false)
                        } else {
                            Ok(true)
                        }
                    }),
                );
                if count > 0 {
                    let _ = tx.send((path.to_path_buf(), Vec::new(), count));
                }
                return WalkState::Continue;
            }

            let mut out = Vec::new();
            {
                let mut printer = StandardBuilder::new()
                    .path(show_path)
                    .build_no_color(&mut out);

                let rel = display_path(path, cwd, opts.explicit_dot);
                let sink = if show_path {
                    printer.sink_with_path(&matcher, &rel)
                } else {
                    printer.sink(&matcher)
                };
                let _ = searcher.search_path(&matcher, path, sink);
            }

            if !out.is_empty() {
                let _ = tx.send((path.to_path_buf(), out, 1));
            }
            WalkState::Continue
        })
    });
    drop(tx);

    let mut results: Vec<(PathBuf, Vec<u8>, u64)> = rx.into_iter().collect();
    if results.is_empty() {
        return BuiltinOutcome::Handled {
            exit_code: 1,
            stdout: Vec::new(),
            stderr: Vec::new(),
            route: "rg-inproc",
        };
    }

    if opts.quiet {
        return BuiltinOutcome::Handled {
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            route: "rg-inproc",
        };
    }

    results.sort_by(|a, b| a.0.cmp(&b.0));

    let mut stdout = Vec::new();
    let mut seen = BTreeSet::new();
    for (path, buf, count) in results {
        let rel = display_path(&path, cwd, opts.explicit_dot);
        if opts.files_with_matches {
            if seen.insert(rel.clone()) {
                stdout.extend_from_slice(rel.to_string_lossy().as_bytes());
                stdout.push(b'\n');
            }
        } else if opts.count {
            if show_path {
                stdout.extend_from_slice(rel.to_string_lossy().as_bytes());
                stdout.push(b':');
            }
            stdout.extend_from_slice(count.to_string().as_bytes());
            stdout.push(b'\n');
        } else {
            stdout.extend_from_slice(&buf);
        }
    }

    BuiltinOutcome::Handled {
        exit_code: 0,
        stdout,
        stderr: Vec::new(),
        route: "rg-inproc",
    }
}

fn run_files_only(walk_builder: WalkBuilder, cwd: &Path, explicit_dot: bool) -> BuiltinOutcome {
    let (tx, rx) = mpsc::channel::<PathBuf>();
    walk_builder.build_parallel().run(|| {
        let tx = tx.clone();
        Box::new(move |entry| {
            if let Ok(dent) = entry {
                if dent.file_type().is_some_and(|ft| ft.is_file()) {
                    let _ = tx.send(dent.path().to_path_buf());
                }
            }
            WalkState::Continue
        })
    });
    drop(tx);

    let mut files: Vec<PathBuf> = rx.into_iter().collect();
    files.sort();
    let mut stdout = Vec::new();
    for f in &files {
        let rel = display_path(f, cwd, explicit_dot);
        stdout.extend_from_slice(rel.to_string_lossy().as_bytes());
        stdout.push(b'\n');
    }

    BuiltinOutcome::Handled {
        exit_code: if files.is_empty() { 1 } else { 0 },
        stdout,
        stderr: Vec::new(),
        route: "rg-inproc",
    }
}

fn display_path(path: &Path, cwd: &Path, explicit_dot: bool) -> PathBuf {
    let rel = path.strip_prefix(cwd).unwrap_or(path);
    if explicit_dot && rel.is_relative() {
        Path::new(".").join(rel)
    } else {
        rel.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axish_win32::runner::{resolve_real_binary, run_command};
    use std::time::Duration;

    #[test]
    fn rg_parity_with_real_rg_on_alternation_gitignore_and_utf8() {
        let Some(real_rg) = resolve_real_binary("rg") else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("axish-rg-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.join("ignored.txt"), "ação ignored_match\n").unwrap();
        std::fs::write(
            dir.join("a.txt"),
            "primeira linha\nsegunda ação importante\nterceira linha sem match\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("sub").join("b.txt"),
            "coração bate aqui\noutra linha\n",
        )
        .unwrap();

        let args: Vec<String> = vec!["-n".into(), "ação|coração".into(), ".".into()];

        let BuiltinOutcome::Handled {
            exit_code: our_code,
            stdout: our_out,
            ..
        } = run_rg(&args, &dir)
        else {
            panic!("expected in-process rg to handle args");
        };

        let real = run_command(
            &real_rg.to_string_lossy(),
            &args,
            Some(&dir),
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();

        // Compare sorted lines since parallel rg.exe output order across files is non-deterministic
        let mut our_lines: Vec<String> = String::from_utf8_lossy(&our_out)
            .replace("\r\n", "\n")
            .lines()
            .map(str::to_string)
            .collect();
        let mut real_lines: Vec<String> = String::from_utf8_lossy(&real.stdout)
            .replace("\r\n", "\n")
            .lines()
            .map(str::to_string)
            .collect();
        our_lines.sort();
        real_lines.sort();

        assert_eq!(our_code, real.exit_code);
        assert_eq!(our_lines, real_lines);
        assert!(our_lines.iter().all(|l| !l.contains("ignored.txt")));

        // Verify no-match exit code 1 parity
        let nomatch_args: Vec<String> = vec!["-n".into(), "inexistente_xyz_123".into(), ".".into()];
        let BuiltinOutcome::Handled {
            exit_code: our_nm_code,
            stdout: our_nm_out,
            ..
        } = run_rg(&nomatch_args, &dir)
        else {
            panic!("expected in-process rg");
        };
        let real_nm = run_command(
            &real_rg.to_string_lossy(),
            &nomatch_args,
            Some(&dir),
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(our_nm_code, real_nm.exit_code);
        assert_eq!(our_nm_out, real_nm.stdout);
    }

    #[test]
    fn count_files_and_quiet_modes_work_without_line_numbers() {
        let dir = std::env::temp_dir().join(format!("axish-rg-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hit\nmiss\nhit\n").unwrap();

        let run = |flag: &str| match run_rg(&[flag.into(), "hit".into(), "a.txt".into()], &dir) {
            BuiltinOutcome::Handled {
                exit_code, stdout, ..
            } => (exit_code, String::from_utf8(stdout).unwrap()),
            BuiltinOutcome::Fallback => panic!("expected in-process rg for {flag}"),
        };
        let results = [run("-c"), run("-l"), run("-q")];
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            results,
            [
                (0, "2\n".to_string()),
                (0, "a.txt\n".to_string()),
                (0, String::new())
            ]
        );
    }
}
