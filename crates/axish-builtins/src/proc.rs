use axish_win32::process::{
    format_process_table, kill_process, list_processes, KillError, ProcessFilter,
};

use crate::BuiltinOutcome;

fn handled(code: i32, stdout: Vec<u8>, stderr: Vec<u8>) -> BuiltinOutcome {
    BuiltinOutcome::Handled {
        exit_code: code,
        stdout,
        stderr,
        route: "builtin",
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PsQuery {
    All,
    Pids(Vec<u32>),
}

fn parse_pid_list(raw: &str) -> Result<Vec<u32>, String> {
    let mut pids = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pid = trimmed
            .parse::<u32>()
            .map_err(|_| format!("ps: invalid pid: {trimmed}\n"))?;
        pids.push(pid);
    }
    if pids.is_empty() {
        return Err("ps: missing pid value\n".to_string());
    }
    Ok(pids)
}

fn parse_ps_args(args: &[String]) -> Option<Result<PsQuery, String>> {
    if args.is_empty() {
        return Some(Ok(PsQuery::All));
    }

    let mut pids: Vec<u32> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-e" | "-A" | "-a" | "-ef" | "-aux" | "aux" | "ax" | "-ax" => {
                i += 1;
            }
            "-p" | "--pid" => {
                let Some(next) = args.get(i + 1) else {
                    return Some(Err(format!("ps: option '{arg}' requires a pid\n")));
                };
                match parse_pid_list(next) {
                    Ok(mut parsed) => pids.append(&mut parsed),
                    Err(e) => return Some(Err(e)),
                }
                i += 2;
            }
            _ if arg.starts_with("--pid=") => {
                let raw = &arg["--pid=".len()..];
                match parse_pid_list(raw) {
                    Ok(mut parsed) => pids.append(&mut parsed),
                    Err(e) => return Some(Err(e)),
                }
                i += 1;
            }
            _ if arg.starts_with("-p") && arg.len() > 2 => {
                let raw = &arg[2..];
                match parse_pid_list(raw) {
                    Ok(mut parsed) => pids.append(&mut parsed),
                    Err(e) => return Some(Err(e)),
                }
                i += 1;
            }
            _ => return None,
        }
    }

    if pids.is_empty() {
        Some(Ok(PsQuery::All))
    } else {
        Some(Ok(PsQuery::Pids(pids)))
    }
}

pub fn run_ps(args: &[String]) -> BuiltinOutcome {
    let query = match parse_ps_args(args) {
        Some(Ok(q)) => q,
        Some(Err(msg)) => return handled(1, Vec::new(), msg.into_bytes()),
        None => return BuiltinOutcome::Fallback,
    };

    let processes = match query {
        PsQuery::All => list_processes(&ProcessFilter::default()),
        PsQuery::Pids(pids) if pids.len() == 1 => list_processes(&ProcessFilter {
            pid: Some(pids[0]),
            ..Default::default()
        }),
        PsQuery::Pids(pids) => list_processes(&ProcessFilter::default()).map(|all| {
            all.into_iter()
                .filter(|p| pids.contains(&p.pid))
                .collect::<Vec<_>>()
        }),
    };

    match processes {
        Ok(list) => handled(0, format_process_table(&list).into_bytes(), Vec::new()),
        Err(e) => handled(1, Vec::new(), format!("ps: {e}\n").into_bytes()),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct KillArgs {
    tree: bool,
    pids: Vec<u32>,
}

fn is_supported_terminate_signal(sig: &str) -> bool {
    matches!(
        sig.to_ascii_uppercase().as_str(),
        "9" | "15" | "KILL" | "SIGKILL" | "TERM" | "SIGTERM"
    )
}

fn parse_kill_args(args: &[String]) -> Option<Result<KillArgs, String>> {
    if args.is_empty() {
        return Some(Err(
            "kill: usage: kill [-s sigspec | -9 | -15] [--tree] pid ...\n".to_string(),
        ));
    }

    let mut tree = false;
    let mut pids = Vec::new();
    let mut end_of_opts = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !end_of_opts && arg == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && arg.starts_with('-') {
            match arg {
                "-9" | "-15" | "-KILL" | "-SIGKILL" | "-TERM" | "-SIGTERM" | "-kill"
                | "-sigkill" | "-term" | "-sigterm" => {
                    i += 1;
                    continue;
                }
                "-t" | "--tree" => {
                    tree = true;
                    i += 1;
                    continue;
                }
                "-s" | "--signal" => {
                    let Some(sig) = args.get(i + 1) else {
                        return Some(Err(format!("kill: option '{arg}' requires a signal\n")));
                    };
                    if !is_supported_terminate_signal(sig) {
                        return None;
                    }
                    i += 2;
                    continue;
                }
                _ if arg.starts_with("--signal=") => {
                    let sig = &arg["--signal=".len()..];
                    if !is_supported_terminate_signal(sig) {
                        return None;
                    }
                    i += 1;
                    continue;
                }
                _ => return None,
            }
        }

        if arg.starts_with('%') {
            return None;
        }

        match arg.parse::<u32>() {
            Ok(pid) => pids.push(pid),
            Err(_) => return Some(Err(format!("kill: invalid pid: {arg}\n"))),
        }
        i += 1;
    }

    if pids.is_empty() {
        return Some(Err(
            "kill: usage: kill [-s sigspec | -9 | -15] [--tree] pid ...\n".to_string(),
        ));
    }

    Some(Ok(KillArgs { tree, pids }))
}

pub fn run_kill(args: &[String], protected_pids: &[u32]) -> BuiltinOutcome {
    let parsed = match parse_kill_args(args) {
        Some(Ok(k)) => k,
        Some(Err(msg)) => return handled(1, Vec::new(), msg.into_bytes()),
        None => return BuiltinOutcome::Fallback,
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut exit_code = 0;

    for pid in parsed.pids {
        match kill_process(pid, parsed.tree, protected_pids) {
            Ok(outcome) => {
                if outcome.already_exited {
                    stderr.push_str(&format!("kill: ({pid}) - No such process\n"));
                    exit_code = 1;
                } else {
                    let label = outcome
                        .name
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default();
                    if outcome.terminated_pids.len() > 1 {
                        stdout.push_str(&format!(
                            "Terminated process {pid}{label} and {} child process(es).\n",
                            outcome.terminated_pids.len() - 1
                        ));
                    } else {
                        stdout.push_str(&format!("Terminated process {pid}{label}.\n"));
                    }
                    for (child_pid, err_msg) in outcome.failed_children {
                        stderr.push_str(&format!("kill: child {child_pid}: {err_msg}\n"));
                    }
                }
            }
            Err(err @ KillError::Protected { .. }) | Err(err @ KillError::AccessDenied { .. }) => {
                stderr.push_str(&format!("{}\n", err.format_axi()));
                exit_code = 1;
            }
            Err(err @ KillError::OsError { .. }) => {
                stderr.push_str(&format!("{}\n", err.format_axi()));
                exit_code = 1;
            }
        }
    }

    handled(exit_code, stdout.into_bytes(), stderr.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn ps_arg_parser_handles_common_flags_and_falls_back_on_unsupported() {
        assert_eq!(parse_ps_args(&s(&[])), Some(Ok(PsQuery::All)));
        assert_eq!(parse_ps_args(&s(&["-e"])), Some(Ok(PsQuery::All)));
        assert_eq!(parse_ps_args(&s(&["aux"])), Some(Ok(PsQuery::All)));
        assert_eq!(parse_ps_args(&s(&["-ef"])), Some(Ok(PsQuery::All)));
        assert_eq!(
            parse_ps_args(&s(&["-p", "123,456"])),
            Some(Ok(PsQuery::Pids(vec![123, 456])))
        );
        assert_eq!(
            parse_ps_args(&s(&["--pid=789"])),
            Some(Ok(PsQuery::Pids(vec![789])))
        );
        // Unsupported flags fall back cleanly
        assert_eq!(parse_ps_args(&s(&["-o", "pid,comm"])), None);
        assert_eq!(parse_ps_args(&s(&["--forest"])), None);
    }

    #[test]
    fn kill_arg_parser_handles_common_flags_and_falls_back_on_unsupported() {
        assert_eq!(
            parse_kill_args(&s(&["1234"])),
            Some(Ok(KillArgs {
                tree: false,
                pids: vec![1234]
            }))
        );
        assert_eq!(
            parse_kill_args(&s(&["-9", "1234", "5678"])),
            Some(Ok(KillArgs {
                tree: false,
                pids: vec![1234, 5678]
            }))
        );
        assert_eq!(
            parse_kill_args(&s(&["-s", "TERM", "--tree", "42"])),
            Some(Ok(KillArgs {
                tree: true,
                pids: vec![42]
            }))
        );
        // Unsupported signals or job specs fall back cleanly
        assert_eq!(parse_kill_args(&s(&["-l"])), None);
        assert_eq!(parse_kill_args(&s(&["-0", "1234"])), None);
        assert_eq!(parse_kill_args(&s(&["-HUP", "1234"])), None);
        assert_eq!(parse_kill_args(&s(&["%1"])), None);
    }

    #[test]
    fn run_ps_lists_current_process_on_builtin_route() {
        let my_pid = std::process::id().to_string();
        match run_ps(&s(&["-p", &my_pid])) {
            BuiltinOutcome::Handled {
                exit_code,
                stdout,
                stderr,
                route,
            } => {
                assert_eq!(exit_code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
                assert_eq!(route, "builtin");
                let text = String::from_utf8_lossy(&stdout);
                assert!(text.contains(&my_pid), "expected {my_pid} in {text}");
            }
            BuiltinOutcome::Fallback => panic!("expected ps -p to be handled in-process"),
        }
    }

    #[test]
    fn run_ps_unsupported_flag_returns_fallback() {
        assert!(matches!(
            run_ps(&s(&["-o", "pid,comm"])),
            BuiltinOutcome::Fallback
        ));
    }

    #[test]
    fn run_kill_blocks_protected_pids_and_falls_back_on_unsupported() {
        match run_kill(&s(&["4"]), &[]) {
            BuiltinOutcome::Handled {
                exit_code,
                stderr,
                route,
                ..
            } => {
                assert_eq!(exit_code, 1);
                assert_eq!(route, "builtin");
                let err = String::from_utf8_lossy(&stderr);
                assert!(err.contains("[AXI: permission_denied]"), "{err}");
            }
            BuiltinOutcome::Fallback => panic!("expected kill 4 to be handled in-process"),
        }

        assert!(matches!(
            run_kill(&s(&["-l"]), &[]),
            BuiltinOutcome::Fallback
        ));
    }
}
