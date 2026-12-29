use std::fmt;
use std::path::PathBuf;

use crate::mcp_setup::McpTarget;

/// Declarative metadata for a CLI flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagSpec {
    pub short: Option<&'static str>,
    pub long: &'static str,
    pub value: Option<&'static str>,
    pub description: &'static str,
}

/// Declarative metadata for a positional argument or sub-action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgSpec {
    pub name: &'static str,
    pub description: &'static str,
}

/// Declarative metadata for a public `axish` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub usage: &'static str,
    pub args: &'static [ArgSpec],
    pub flags: &'static [FlagSpec],
}

const HELP_FLAG: FlagSpec = FlagSpec {
    short: Some("-h"),
    long: "--help",
    value: None,
    description: "Print help information",
};

/// Top-level shell execution flags.
pub const SHELL_FLAGS: &[FlagSpec] = &[
    FlagSpec {
        short: Some("-c"),
        long: "/c",
        value: Some("<command>"),
        description:
            "Run a bash or PowerShell command (remaining args pass through); - reads it from stdin",
    },
    FlagSpec {
        short: None,
        long: "-Command",
        value: Some("<pwsh>"),
        description:
            "Execute PowerShell command (remaining args pass through); - reads it from stdin",
    },
    FlagSpec {
        short: None,
        long: "--raw",
        value: None,
        description: "Disable AXI output formatting and truncation",
    },
    FlagSpec {
        short: None,
        long: "--no-daemon",
        value: None,
        description: "Run shell command directly in-process without axishd",
    },
    FlagSpec {
        short: None,
        long: "-NoProfile",
        value: None,
        description: "PowerShell compatibility flag (accepted before -c / -Command)",
    },
    FlagSpec {
        short: None,
        long: "-NonInteractive",
        value: None,
        description: "PowerShell compatibility flag (accepted before -c / -Command)",
    },
    FlagSpec {
        short: None,
        long: "-NoLogo",
        value: None,
        description: "PowerShell compatibility flag (accepted before -c / -Command)",
    },
    FlagSpec {
        short: None,
        long: "-ExecutionPolicy",
        value: Some("<policy>"),
        description: "PowerShell compatibility flag (accepted before -c / -Command)",
    },
];

/// Top-level control flags.
pub const CONTROL_FLAGS: &[FlagSpec] = &[
    HELP_FLAG,
    FlagSpec {
        short: Some("-V"),
        long: "--version",
        value: None,
        description: "Print version information",
    },
    FlagSpec {
        short: None,
        long: "--mcp",
        value: None,
        description: "Run MCP JSON-RPC server over stdio",
    },
];

/// Registry of all public subcommands.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "job",
        summary: "Manage background jobs",
        usage: "axish job [list | output <id> [options] | input <id> [text] [options] | resize <id> <cols> <rows> | kill <id|all>]",
        args: &[
            ArgSpec {
                name: "list",
                description: "List background jobs (default when omitted)",
            },
            ArgSpec {
                name: "output <id> [tail]",
                description: "Read output for job <id>, with optional wait or regex filter flags",
            },
            ArgSpec {
                name: "input <id> [text]",
                description: "Send text (or piped stdin) and optional --eof to an interactive job",
            },
            ArgSpec {
                name: "resize <id> <cols> <rows>",
                description: "Resize the ConPTY terminal of a running tty=true job",
            },
            ArgSpec {
                name: "kill <id|all>",
                description: "Terminate a background job or all running jobs",
            },
        ],
        flags: &[
            FlagSpec {
                short: None,
                long: "--since-line",
                value: Some("<n>"),
                description: "For output: return lines after line <n> (cannot combine with --tail)",
            },
            FlagSpec {
                short: None,
                long: "--tail",
                value: Some("<n>"),
                description: "For output: return the last <n> lines (default: 40; cannot combine with --since-line)",
            },
            FlagSpec {
                short: None,
                long: "--wait-for",
                value: Some("<regex>"),
                description: "For output or input: wait until a new line matches <regex>",
            },
            FlagSpec {
                short: None,
                long: "--wait-ms",
                value: Some("<ms>"),
                description: "For output or input: max milliseconds to wait for output, --wait-for, or exit",
            },
            FlagSpec {
                short: None,
                long: "--pattern",
                value: Some("<regex>"),
                description: "For output: show only lines matching <regex>",
            },
            FlagSpec {
                short: Some("-i"),
                long: "--ignore-case",
                value: None,
                description: "For output: match --pattern and --wait-for case-insensitively",
            },
            FlagSpec {
                short: None,
                long: "--eof",
                value: None,
                description: "For input: close the job's stdin pipe (send EOF) after writing any input",
            },
            HELP_FLAG,
        ],
    },
    CommandSpec {
        name: "log",
        summary: "Read truncated spill logs by run ID",
        usage: "axish log <run_id> [--lines <start>..[<end>]] [--pattern <regex>] [-i|--ignore-case]",
        args: &[ArgSpec {
            name: "<run_id>",
            description: "Spill log identifier emitted in truncated AXI output",
        }],
        flags: &[
            FlagSpec {
                short: None,
                long: "--lines",
                value: Some("<start>..[<end>]"),
                description: "1-based inclusive line range (<start>..<end>) or open-ended start (<start>..); default: 1..200",
            },
            FlagSpec {
                short: None,
                long: "--pattern",
                value: Some("<regex>"),
                description: "Show only lines matching the regex",
            },
            FlagSpec {
                short: Some("-i"),
                long: "--ignore-case",
                value: None,
                description: "Match --pattern case-insensitively",
            },
            HELP_FLAG,
        ],
    },
    CommandSpec {
        name: "stats",
        summary: "Show execution routes and token/byte savings",
        usage: "axish stats",
        args: &[],
        flags: &[HELP_FLAG],
    },
    CommandSpec {
        name: "bench",
        summary: "Run built-in latency benchmark suite",
        usage: "axish bench [iterations]",
        args: &[ArgSpec {
            name: "[iterations]",
            description: "Number of measured runs per case (positive integer, default: 20)",
        }],
        flags: &[HELP_FLAG],
    },
    CommandSpec {
        name: "install",
        summary: "Install axish binary and optional integrations",
        usage: "axish install [--dir <path>] [target_dir] [--mcp[=<clients>] | --mcp <clients>] [--shims] [--all] [--dry-run]",
        args: &[ArgSpec {
            name: "[target_dir]",
            description: "Destination directory (default: %LOCALAPPDATA%\\axish\\bin)",
        }],
        flags: &[
            FlagSpec {
                short: None,
                long: "--dir",
                value: Some("<path>"),
                description: "Destination directory (default: %LOCALAPPDATA%\\axish\\bin)",
            },
            FlagSpec {
                short: None,
                long: "--mcp",
                value: Some("[=<clients> | <clients>]"),
                description: "Register MCP server (auto-detect clients, or claude,codex,gemini,antigravity,cursor,vscode,windsurf,claude-desktop,opencode,all)",
            },
            FlagSpec {
                short: None,
                long: "--shims",
                value: None,
                description: "Install rg/python PATH shims",
            },
            FlagSpec {
                short: None,
                long: "--all",
                value: None,
                description: "Install binary, MCP configs, and PATH shims",
            },
            FlagSpec {
                short: None,
                long: "--dry-run",
                value: None,
                description: "Preview planned changes without modifying files",
            },
            HELP_FLAG,
        ],
    },
    CommandSpec {
        name: "uninstall",
        summary: "Remove axish MCP entries, hooks, shims, or binary",
        usage: "axish uninstall [--dir <path>] [target_dir] [--mcp[=<clients>] | --mcp <clients>] [--hooks] [--shims] [--binary] [--all] [--dry-run]",
        args: &[ArgSpec {
            name: "[target_dir]",
            description: "Installed binary directory (default: %LOCALAPPDATA%\\axish\\bin)",
        }],
        flags: &[
            FlagSpec {
                short: None,
                long: "--dir",
                value: Some("<path>"),
                description: "Installed binary directory (default: %LOCALAPPDATA%\\axish\\bin)",
            },
            FlagSpec {
                short: None,
                long: "--mcp",
                value: Some("[=<clients> | <clients>]"),
                description: "Remove axish MCP server entries (all clients, or comma-separated subset)",
            },
            FlagSpec {
                short: None,
                long: "--hooks",
                value: None,
                description: "Remove the retired Claude Code PreToolUse hook",
            },
            FlagSpec {
                short: None,
                long: "--shims",
                value: None,
                description: "Remove rg/python PATH shims",
            },
            FlagSpec {
                short: None,
                long: "--binary",
                value: None,
                description: "Stop axishd and remove installed axish.exe binary",
            },
            FlagSpec {
                short: None,
                long: "--all",
                value: None,
                description: "Remove MCP entries, hooks, shims, and installed binary",
            },
            FlagSpec {
                short: None,
                long: "--dry-run",
                value: None,
                description: "Preview planned removals without modifying files",
            },
            HELP_FLAG,
        ],
    },
    CommandSpec {
        name: "shim",
        summary: "Install PATH shims for rg and python",
        usage: "axish shim install [target_dir]",
        args: &[ArgSpec {
            name: "install [target_dir]",
            description: "Install rg/python shims (default: %LOCALAPPDATA%\\axish\\shims)",
        }],
        flags: &[HELP_FLAG],
    },
    CommandSpec {
        name: "hook",
        summary: "Uninstall the retired Claude Code PreToolUse hook",
        usage: "axish hook <claude | uninstall>",
        args: &[
            ArgSpec {
                name: "claude",
                description: "Retired: prints {} so that the Bash call runs unchanged",
            },
            ArgSpec {
                name: "uninstall",
                description: "Remove axish hook entries from ~/.claude/settings.json",
            },
        ],
        flags: &[HELP_FLAG],
    },
    CommandSpec {
        name: "daemon",
        summary: "Control the resident axishd daemon",
        usage: "axish daemon <status | start | stop [--force]>",
        args: &[
            ArgSpec {
                name: "status",
                description: "Check axishd health, active config path, PythonPool, and detected shells",
            },
            ArgSpec {
                name: "start",
                description: "Start axishd if not already running",
            },
            ArgSpec {
                name: "stop [--force]",
                description: "Stop the running axishd instance (--force terminates active promoted jobs)",
            },
        ],
        flags: &[
            FlagSpec {
                short: Some("-f"),
                long: "--force",
                value: None,
                description: "With stop: terminate active in-daemon promoted jobs and stop axishd",
            },
            HELP_FLAG,
        ],
    },
    CommandSpec {
        name: "config",
        summary: "Inspect or update persistent runtime configuration",
        usage: "axish config <get [key] | set <key> <value> | reset | check-command [--shell <shell>] <command>>",
        args: &[
            ArgSpec {
                name: "get [key]",
                description: "Print the full active configuration or a single key",
            },
            ArgSpec {
                name: "set <key> <value>",
                description: "Validate, persist, and apply a configuration key",
            },
            ArgSpec {
                name: "reset",
                description: "Reset config.json back to built-in defaults",
            },
            ArgSpec {
                name: "check-command <cmd>",
                description: "Dry-run a command line against blocked_commands and blocked_rules without executing it",
            },
        ],
        flags: &[
            FlagSpec {
                short: None,
                long: "--shell",
                value: Some("<shell>"),
                description: "For check-command: shell quoting mode (auto, bash, pwsh, powershell, cmd)",
            },
            HELP_FLAG,
        ],
    },
];

/// Look up a public subcommand specification by name.
pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|cmd| cmd.name == name)
}

fn format_flag_label(flag: &FlagSpec) -> String {
    let mut label = String::new();
    if let Some(short) = flag.short {
        label.push_str(short);
        label.push_str(", ");
    }
    label.push_str(flag.long);
    if let Some(val) = flag.value {
        label.push(' ');
        label.push_str(val);
    }
    label
}

/// Render top-level multi-line help text from the command registry.
pub fn render_top_level_help() -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "axish {} — Native agent-oriented Windows shell and MCP server\n\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str("Usage:\n");
    out.push_str("  axish [options] -c <command>\n");
    out.push_str("  axish [options] -Command <pwsh>\n");
    out.push_str("  axish <subcommand> [args]\n");
    out.push_str("  axish help [subcommand]\n\n");

    out.push_str("Shell Options:\n");
    for flag in SHELL_FLAGS {
        let label = format_flag_label(flag);
        out.push_str(&format!("  {label:<28} {}\n", flag.description));
    }

    out.push_str("\nControl Options:\n");
    for flag in CONTROL_FLAGS {
        let label = format_flag_label(flag);
        out.push_str(&format!("  {label:<28} {}\n", flag.description));
    }

    out.push_str("\nSubcommands:\n");
    for cmd in COMMANDS {
        out.push_str(&format!("  {:<28} {}\n", cmd.name, cmd.summary));
    }
    out.push_str(&format!(
        "  {:<28} {}\n",
        "help [subcommand]", "Print help for axish or a specific subcommand"
    ));

    out.push_str("\nRun 'axish help <subcommand>' or 'axish <subcommand> --help' for details.\n");
    out
}

/// Render multi-line help text for a single registered subcommand.
pub fn render_subcommand_help(spec: &CommandSpec) -> String {
    let mut out = String::new();
    out.push_str(&format!("axish {} — {}\n\n", spec.name, spec.summary));
    out.push_str(&format!("Usage:\n  {}\n", spec.usage));

    if !spec.args.is_empty() {
        out.push_str("\nArguments:\n");
        for arg in spec.args {
            out.push_str(&format!("  {:<24} {}\n", arg.name, arg.description));
        }
    }

    if !spec.flags.is_empty() {
        out.push_str("\nOptions:\n");
        for flag in spec.flags {
            let label = format_flag_label(flag);
            out.push_str(&format!("  {label:<24} {}\n", flag.description));
        }
    }

    out
}

/// Usage error formatted with the `[AXI: usage]` prefix for stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub message: String,
}

impl CliError {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            message: format!("[AXI: usage] {}", msg.into()),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellInvocation {
    pub command: String,
    pub is_powershell: bool,
    pub raw_output: bool,
    pub no_daemon: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobCmd {
    List,
    Output {
        id: String,
        since_line: Option<usize>,
        tail: Option<usize>,
        wait_for: Option<String>,
        wait_ms: Option<u64>,
        pattern: Option<String>,
        ignore_case: bool,
    },
    Input {
        id: String,
        text: Option<String>,
        eof: bool,
        wait_for: Option<String>,
        wait_ms: Option<u64>,
    },
    Resize {
        id: String,
        cols: u16,
        rows: u16,
    },
    Kill {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogCmd {
    pub run_id: String,
    pub start: usize,
    pub end: Option<usize>,
    pub pattern: Option<String>,
    pub ignore_case: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallCmd {
    pub target_dir: Option<PathBuf>,
    pub mcp: Option<McpTarget>,
    pub with_shims: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallCmd {
    pub target_dir: Option<PathBuf>,
    pub mcp: Option<McpTarget>,
    pub remove_hooks: bool,
    pub remove_shims: bool,
    pub remove_binary: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShimCmd {
    Install { target_dir: Option<PathBuf> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookCmd {
    Claude,
    Uninstall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonCmd {
    Status,
    Start,
    Stop { force: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigCmd {
    Get {
        key: Option<String>,
    },
    Set {
        key: String,
        value: String,
    },
    Reset,
    CheckCommand {
        command: String,
        shell: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Help(String),
    Version,
    DaemonServe,
    McpServe,
    JobHost { dir: PathBuf, id: String },
    Shell(ShellInvocation),
    Job(JobCmd),
    Log(LogCmd),
    Stats,
    Bench { runs: usize },
    Install(InstallCmd),
    Uninstall(UninstallCmd),
    Shim(ShimCmd),
    Hook(HookCmd),
    Daemon(DaemonCmd),
    Config(ConfigCmd),
}

fn is_help_flag(arg: &str) -> bool {
    arg == "-h" || arg == "--help"
}

fn has_help_flag(args: &[String]) -> bool {
    args.iter().any(|a| is_help_flag(a))
}

fn subcommand_help(name: &str) -> CliAction {
    let spec = find_command(name).expect("registered subcommand");
    CliAction::Help(render_subcommand_help(spec))
}

fn subcommand_usage(name: &str) -> &'static str {
    find_command(name).expect("registered subcommand").usage
}

/// Parse CLI arguments (excluding `argv[0]`) into a validated [`CliAction`].
pub fn parse(args: &[String]) -> Result<CliAction, CliError> {
    let Some(first) = args.first().map(String::as_str) else {
        return Err(CliError::usage(
            "missing command or subcommand; run 'axish --help' for usage",
        ));
    };

    match first {
        "-h" | "--help" => {
            if args.len() > 1 {
                return Err(CliError::usage(format!(
                    "unexpected argument '{}' after '{}'; use 'axish help [subcommand]'",
                    args[1], first
                )));
            }
            Ok(CliAction::Help(render_top_level_help()))
        }
        "help" => parse_help_cmd(&args[1..]),
        "--version" | "-V" => {
            if has_help_flag(&args[1..]) {
                return Ok(CliAction::Help(render_top_level_help()));
            }
            if args.len() > 1 {
                return Err(CliError::usage(format!(
                    "unexpected argument '{}' after '{}'",
                    args[1], first
                )));
            }
            Ok(CliAction::Version)
        }
        "--daemon" => {
            if args.len() > 1 {
                return Err(CliError::usage(format!(
                    "unexpected argument '{}' after '--daemon'",
                    args[1]
                )));
            }
            Ok(CliAction::DaemonServe)
        }
        "--mcp" => {
            if has_help_flag(&args[1..]) {
                return Ok(CliAction::Help(render_top_level_help()));
            }
            if args.len() > 1 {
                return Err(CliError::usage(format!(
                    "unexpected argument '{}' after '--mcp'",
                    args[1]
                )));
            }
            Ok(CliAction::McpServe)
        }
        "--job-host" => {
            if args.len() != 3 {
                return Err(CliError::usage("axish --job-host <dir> <id>"));
            }
            Ok(CliAction::JobHost {
                dir: PathBuf::from(&args[1]),
                id: args[2].clone(),
            })
        }
        "job" => parse_job_cmd(&args[1..]),
        "log" => parse_log_cmd(&args[1..]),
        "stats" => parse_stats_cmd(&args[1..]),
        "bench" => parse_bench_cmd(&args[1..]),
        "install" => parse_install_cmd(&args[1..]),
        "uninstall" => parse_uninstall_cmd(&args[1..]),
        "shim" => parse_shim_cmd(&args[1..]),
        "hook" => parse_hook_cmd(&args[1..]),
        "daemon" => parse_daemon_cmd(&args[1..]),
        "config" => parse_config_cmd(&args[1..]),
        _ => parse_shell_invocation(args),
    }
}

fn parse_help_cmd(args: &[String]) -> Result<CliAction, CliError> {
    match args {
        [] => Ok(CliAction::Help(render_top_level_help())),
        [single] if is_help_flag(single) => Ok(CliAction::Help(render_top_level_help())),
        [sub] => {
            let Some(spec) = find_command(sub) else {
                return Err(CliError::usage(format!(
                    "unknown subcommand '{sub}'; run 'axish --help' for available commands"
                )));
            };
            Ok(CliAction::Help(render_subcommand_help(spec)))
        }
        _ => Err(CliError::usage("axish help [subcommand]")),
    }
}

fn flag_value<'a>(
    args: &'a [String],
    i: usize,
    inline: Option<&'a str>,
    flag: &str,
    usage: &str,
) -> Result<(&'a str, usize), CliError> {
    match inline {
        Some(v) => Ok((v, 1)),
        None => match args.get(i + 1) {
            Some(v) => Ok((v.as_str(), 2)),
            None => Err(CliError::usage(format!(
                "missing value for '{flag}'; usage: {usage}"
            ))),
        },
    }
}

fn parse_tail(raw: &str, usage: &str) -> Result<usize, CliError> {
    match raw.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        Ok(_) => Err(CliError::usage(format!(
            "invalid tail count '0' (expected positive integer); usage: {usage}"
        ))),
        Err(_) => Err(CliError::usage(format!(
            "invalid tail count '{raw}' (expected positive integer); usage: {usage}"
        ))),
    }
}

fn parse_job_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("job"));
    }
    let usage = subcommand_usage("job");
    match args.first().map(String::as_str) {
        None => Ok(CliAction::Job(JobCmd::List)),
        Some("list") => {
            if args.len() > 1 {
                return Err(CliError::usage(format!(
                    "unexpected argument '{}' for 'job list'; expected: {usage}",
                    args[1]
                )));
            }
            Ok(CliAction::Job(JobCmd::List))
        }
        Some("output") => {
            let Some(id) = args.get(1) else {
                return Err(CliError::usage(format!(
                    "missing <id> for 'job output'; expected: {usage}"
                )));
            };
            if id.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{id}' for 'job output'; expected: {usage}"
                )));
            }
            let mut since_line: Option<usize> = None;
            let mut tail: Option<usize> = None;
            let mut wait_for: Option<String> = None;
            let mut wait_ms: Option<u64> = None;
            let mut pattern: Option<String> = None;
            let mut ignore_case = false;
            let mut i = 2;
            while i < args.len() {
                let arg = args[i].as_str();
                let (flag, inline) = match arg.split_once('=') {
                    Some((
                        f @ ("--since-line" | "--tail" | "--wait-for" | "--wait-ms" | "--pattern"),
                        v,
                    )) => (f, Some(v)),
                    _ => (arg, None),
                };
                match flag {
                    "--since-line" => {
                        if since_line.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate '--since-line' flag; usage: {usage}"
                            )));
                        }
                        let (raw, step) = flag_value(args, i, inline, "--since-line", usage)?;
                        since_line = Some(raw.parse::<usize>().map_err(|_| {
                            CliError::usage(format!(
                                "invalid --since-line value '{raw}' (expected non-negative integer); usage: {usage}"
                            ))
                        })?);
                        i += step;
                    }
                    "--tail" => {
                        if tail.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate tail count; usage: {usage}"
                            )));
                        }
                        let (raw, step) = flag_value(args, i, inline, "--tail", usage)?;
                        tail = Some(parse_tail(raw, usage)?);
                        i += step;
                    }
                    "--wait-for" => {
                        if wait_for.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate '--wait-for' flag; usage: {usage}"
                            )));
                        }
                        let (raw, step) = flag_value(args, i, inline, "--wait-for", usage)?;
                        wait_for = Some(raw.to_string());
                        i += step;
                    }
                    "--wait-ms" => {
                        if wait_ms.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate '--wait-ms' flag; usage: {usage}"
                            )));
                        }
                        let (raw, step) = flag_value(args, i, inline, "--wait-ms", usage)?;
                        wait_ms = Some(raw.parse::<u64>().map_err(|_| {
                            CliError::usage(format!(
                                "invalid --wait-ms value '{raw}' (expected non-negative integer); usage: {usage}"
                            ))
                        })?);
                        i += step;
                    }
                    "--pattern" => {
                        if pattern.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate '--pattern' flag; usage: {usage}"
                            )));
                        }
                        let (raw, step) = flag_value(args, i, inline, "--pattern", usage)?;
                        pattern = Some(raw.to_string());
                        i += step;
                    }
                    "-i" | "--ignore-case" => {
                        ignore_case = true;
                        i += 1;
                    }
                    _ if arg.starts_with("since_line=") => {
                        if since_line.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate '--since-line' flag; usage: {usage}"
                            )));
                        }
                        let raw = &arg["since_line=".len()..];
                        since_line = Some(raw.parse::<usize>().map_err(|_| {
                            CliError::usage(format!(
                                "invalid since_line value '{raw}'; usage: {usage}"
                            ))
                        })?);
                        i += 1;
                    }
                    _ if !arg.starts_with('-') && tail.is_none() => {
                        tail = Some(parse_tail(arg, usage)?);
                        i += 1;
                    }
                    _ => {
                        return Err(CliError::usage(format!(
                            "unexpected argument '{arg}' for 'job output'; expected: {usage}"
                        )));
                    }
                }
            }
            if since_line.is_some() && tail.is_some() {
                return Err(CliError::usage(format!(
                    "cannot combine '--since-line' and '--tail'; pass only one; usage: {usage}"
                )));
            }
            Ok(CliAction::Job(JobCmd::Output {
                id: id.clone(),
                since_line,
                tail,
                wait_for,
                wait_ms,
                pattern,
                ignore_case,
            }))
        }
        Some("input") => {
            let Some(id) = args.get(1) else {
                return Err(CliError::usage(format!(
                    "missing <id> for 'job input'; expected: {usage}"
                )));
            };
            if id.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{id}' for 'job input'; expected: {usage}"
                )));
            }
            let mut text: Option<String> = None;
            let mut eof = false;
            let mut wait_for: Option<String> = None;
            let mut wait_ms: Option<u64> = None;
            let mut positional_only = false;
            let mut i = 2;
            while i < args.len() {
                let arg = args[i].as_str();
                if positional_only {
                    if text.is_some() {
                        return Err(CliError::usage(format!(
                            "unexpected argument '{arg}' for 'job input'; expected: {usage}"
                        )));
                    }
                    text = Some(arg.to_string());
                    i += 1;
                    continue;
                }
                if arg == "--" {
                    positional_only = true;
                    i += 1;
                    continue;
                }
                let (flag, inline) = match arg.split_once('=') {
                    Some((f @ ("--wait-for" | "--wait-ms"), v)) => (f, Some(v)),
                    _ => (arg, None),
                };
                match flag {
                    "--eof" => {
                        eof = true;
                        i += 1;
                    }
                    "--wait-for" => {
                        if wait_for.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate '--wait-for' flag; usage: {usage}"
                            )));
                        }
                        let (raw, step) = flag_value(args, i, inline, "--wait-for", usage)?;
                        wait_for = Some(raw.to_string());
                        i += step;
                    }
                    "--wait-ms" => {
                        if wait_ms.is_some() {
                            return Err(CliError::usage(format!(
                                "duplicate '--wait-ms' flag; usage: {usage}"
                            )));
                        }
                        let (raw, step) = flag_value(args, i, inline, "--wait-ms", usage)?;
                        wait_ms = Some(raw.parse::<u64>().map_err(|_| {
                            CliError::usage(format!(
                                "invalid --wait-ms value '{raw}' (expected non-negative integer); usage: {usage}"
                            ))
                        })?);
                        i += step;
                    }
                    _ if !arg.starts_with('-') && text.is_none() => {
                        text = Some(arg.to_string());
                        i += 1;
                    }
                    _ => {
                        return Err(CliError::usage(format!(
                            "unexpected argument '{arg}' for 'job input'; expected: {usage}"
                        )));
                    }
                }
            }
            Ok(CliAction::Job(JobCmd::Input {
                id: id.clone(),
                text,
                eof,
                wait_for,
                wait_ms,
            }))
        }
        Some("resize") => {
            let Some(id) = args.get(1) else {
                return Err(CliError::usage(format!(
                    "missing <id> for 'job resize'; expected: {usage}"
                )));
            };
            if id.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{id}' for 'job resize'; expected: {usage}"
                )));
            }
            let Some(cols_raw) = args.get(2) else {
                return Err(CliError::usage(format!(
                    "missing <cols> for 'job resize'; expected: {usage}"
                )));
            };
            let Some(rows_raw) = args.get(3) else {
                return Err(CliError::usage(format!(
                    "missing <rows> for 'job resize'; expected: {usage}"
                )));
            };
            if args.len() > 4 {
                return Err(CliError::usage(format!(
                    "unexpected argument '{}' for 'job resize'; expected: {usage}",
                    args[4]
                )));
            }
            let parse_dim = |raw: &str, name: &str| -> Result<u16, CliError> {
                let n = raw.parse::<u16>().map_err(|_| {
                    CliError::usage(format!(
                        "invalid {name} value '{raw}' (expected integer 1..={}); usage: {usage}",
                        i16::MAX
                    ))
                })?;
                if n == 0 || n > i16::MAX as u16 {
                    return Err(CliError::usage(format!(
                        "invalid {name} value '{raw}' (expected integer 1..={}); usage: {usage}",
                        i16::MAX
                    )));
                }
                Ok(n)
            };
            let cols = parse_dim(cols_raw, "cols")?;
            let rows = parse_dim(rows_raw, "rows")?;
            Ok(CliAction::Job(JobCmd::Resize {
                id: id.clone(),
                cols,
                rows,
            }))
        }
        Some("kill") => {
            let Some(id) = args.get(1) else {
                return Err(CliError::usage(format!(
                    "missing <id|all> for 'job kill'; expected: {usage}"
                )));
            };
            if id.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{id}' for 'job kill'; expected: {usage}"
                )));
            }
            if args.len() > 2 {
                return Err(CliError::usage(format!(
                    "unexpected argument '{}' for 'job kill'; expected: {usage}",
                    args[2]
                )));
            }
            Ok(CliAction::Job(JobCmd::Kill { id: id.clone() }))
        }
        Some(other) => Err(CliError::usage(format!(
            "unknown job argument '{other}'; expected: {usage}"
        ))),
    }
}

fn parse_line_range(raw: &str) -> Result<(usize, Option<usize>), CliError> {
    let usage = subcommand_usage("log");
    let Some((a, b)) = raw.split_once("..") else {
        return Err(CliError::usage(format!(
            "invalid --lines range '{raw}' (expected <start>..<end> or <start>.., e.g. 1..200 or 413..); usage: {usage}"
        )));
    };
    let Ok(start) = a.parse::<usize>() else {
        return Err(CliError::usage(format!(
            "invalid --lines range '{raw}' (expected positive integers <start>..<end> or <start>..); usage: {usage}"
        )));
    };
    if start == 0 {
        return Err(CliError::usage(format!(
            "invalid --lines range '{raw}' (expected 1 <= start); usage: {usage}"
        )));
    }
    if b.is_empty() {
        return Ok((start, None));
    }
    let Ok(end) = b.parse::<usize>() else {
        return Err(CliError::usage(format!(
            "invalid --lines range '{raw}' (expected positive integers <start>..<end> or <start>..); usage: {usage}"
        )));
    };
    if start > end {
        return Err(CliError::usage(format!(
            "invalid --lines range '{raw}' (expected 1 <= start <= end); usage: {usage}"
        )));
    }
    Ok((start, Some(end)))
}

fn parse_log_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("log"));
    }
    let usage = subcommand_usage("log");
    let mut run_id: Option<String> = None;
    let mut lines: Option<(usize, Option<usize>)> = None;
    let mut pattern: Option<String> = None;
    let mut ignore_case = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--lines" {
            if lines.is_some() {
                return Err(CliError::usage(format!(
                    "duplicate '--lines' flag; usage: {usage}"
                )));
            }
            let Some(val) = args.get(i + 1) else {
                return Err(CliError::usage(format!(
                    "missing value for '--lines' (expected <start>..<end> or <start>..); usage: {usage}"
                )));
            };
            lines = Some(parse_line_range(val)?);
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--lines=") {
            if lines.is_some() {
                return Err(CliError::usage(format!(
                    "duplicate '--lines' flag; usage: {usage}"
                )));
            }
            lines = Some(parse_line_range(val)?);
            i += 1;
            continue;
        }
        if arg == "--pattern" || arg.starts_with("--pattern=") {
            if pattern.is_some() {
                return Err(CliError::usage(format!(
                    "duplicate '--pattern' flag; usage: {usage}"
                )));
            }
            let inline = arg.strip_prefix("--pattern=");
            let (val, step) = flag_value(args, i, inline, "--pattern", usage)?;
            pattern = Some(val.to_string());
            i += step;
            continue;
        }
        if arg == "-i" || arg == "--ignore-case" {
            ignore_case = true;
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            return Err(CliError::usage(format!(
                "unknown flag '{arg}'; usage: {usage}"
            )));
        }
        if run_id.is_none() {
            run_id = Some(arg.to_string());
        } else {
            return Err(CliError::usage(format!(
                "unexpected positional argument '{arg}'; usage: {usage}"
            )));
        }
        i += 1;
    }

    let Some(run_id) = run_id else {
        return Err(CliError::usage(usage));
    };
    let (start, end) = lines.unwrap_or((1, None));
    Ok(CliAction::Log(LogCmd {
        run_id,
        start,
        end,
        pattern,
        ignore_case,
    }))
}

fn parse_stats_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("stats"));
    }
    if let Some(arg) = args.first() {
        let usage = subcommand_usage("stats");
        return Err(CliError::usage(format!(
            "unexpected argument '{arg}'; usage: {usage}"
        )));
    }
    Ok(CliAction::Stats)
}

fn parse_bench_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("bench"));
    }
    let usage = subcommand_usage("bench");
    match args {
        [] => Ok(CliAction::Bench { runs: 20 }),
        [raw] => {
            if raw.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{raw}'; usage: {usage}"
                )));
            }
            let runs = raw.parse::<usize>().map_err(|_| {
                CliError::usage(format!(
                    "invalid iteration count '{raw}' (expected positive integer); usage: {usage}"
                ))
            })?;
            if runs == 0 {
                return Err(CliError::usage(format!(
                    "invalid iteration count '0' (expected positive integer); usage: {usage}"
                )));
            }
            Ok(CliAction::Bench { runs })
        }
        _ => Err(CliError::usage(format!(
            "unexpected argument '{}'; usage: {usage}",
            args[1]
        ))),
    }
}

fn parse_mcp_arg(
    args: &[String],
    i: usize,
    explicit_mcp: &mut Option<McpTarget>,
    bare_default: McpTarget,
    usage: &str,
) -> Result<Option<usize>, CliError> {
    let arg = args[i].as_str();
    if arg == "--mcp" {
        if explicit_mcp.is_some() {
            return Err(CliError::usage(format!(
                "duplicate '--mcp' flag; usage: {usage}"
            )));
        }
        match args.get(i + 1) {
            None => {
                *explicit_mcp = Some(bare_default);
                return Ok(Some(1));
            }
            Some(next) if next.starts_with('-') => {
                *explicit_mcp = Some(bare_default);
                return Ok(Some(1));
            }
            Some(next) => match McpTarget::parse_clients(next) {
                Ok(target) => {
                    *explicit_mcp = Some(target);
                    return Ok(Some(2));
                }
                Err(e) => {
                    return Err(CliError::usage(format!(
                        "invalid or ambiguous argument '{next}' after '--mcp' ({e}); use '--mcp=<clients>' to select MCP clients or '--dir <path>' (or '-- <path>') for target_dir; usage: {usage}"
                    )));
                }
            },
        }
    }
    if let Some(raw) = arg.strip_prefix("--mcp=") {
        if explicit_mcp.is_some() {
            return Err(CliError::usage(format!(
                "duplicate '--mcp' flag; usage: {usage}"
            )));
        }
        let target = McpTarget::parse_clients(raw)
            .map_err(|e| CliError::usage(format!("{e}; usage: {usage}")))?;
        *explicit_mcp = Some(target);
        return Ok(Some(1));
    }
    Ok(None)
}

fn parse_dir_arg(
    args: &[String],
    i: usize,
    target_dir: &mut Option<PathBuf>,
    usage: &str,
) -> Result<Option<usize>, CliError> {
    let arg = args[i].as_str();
    let inline = if arg == "--dir" {
        None
    } else if let Some(raw) = arg.strip_prefix("--dir=") {
        Some(raw)
    } else {
        return Ok(None);
    };
    if target_dir.is_some() {
        return Err(CliError::usage(format!(
            "duplicate target directory ('--dir'); usage: {usage}"
        )));
    }
    let (val, step) = flag_value(args, i, inline, "--dir", usage)?;
    if val.is_empty() {
        return Err(CliError::usage(format!(
            "empty value for '--dir'; usage: {usage}"
        )));
    }
    *target_dir = Some(PathBuf::from(val));
    Ok(Some(step))
}

fn parse_install_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("install"));
    }
    let usage = subcommand_usage("install");
    let mut explicit_mcp: Option<McpTarget> = None;
    let mut with_shims = false;
    let mut with_all = false;
    let mut dry_run = false;
    let mut target_dir: Option<PathBuf> = None;
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if after_double_dash {
            if target_dir.is_none() {
                target_dir = Some(PathBuf::from(arg));
                i += 1;
                continue;
            }
            return Err(CliError::usage(format!(
                "unexpected argument '{arg}'; usage: {usage}"
            )));
        }
        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if let Some(step) = parse_mcp_arg(args, i, &mut explicit_mcp, McpTarget::Auto, usage)? {
            i += step;
            continue;
        }
        if let Some(step) = parse_dir_arg(args, i, &mut target_dir, usage)? {
            i += step;
            continue;
        }
        match arg {
            "--shims" => with_shims = true,
            "--all" => {
                with_all = true;
                with_shims = true;
            }
            "--dry-run" => dry_run = true,
            s if s.starts_with('-') => {
                return Err(CliError::usage(format!(
                    "unknown flag '{s}'; usage: {usage}"
                )));
            }
            s if target_dir.is_none() => target_dir = Some(PathBuf::from(s)),
            s => {
                return Err(CliError::usage(format!(
                    "unexpected argument '{s}'; usage: {usage}"
                )));
            }
        }
        i += 1;
    }

    let mcp = explicit_mcp.or(if with_all {
        Some(McpTarget::Auto)
    } else {
        None
    });

    Ok(CliAction::Install(InstallCmd {
        target_dir,
        mcp,
        with_shims,
        dry_run,
    }))
}

fn parse_uninstall_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("uninstall"));
    }
    let usage = subcommand_usage("uninstall");
    let mut explicit_mcp: Option<McpTarget> = None;
    let mut remove_hooks = false;
    let mut remove_shims = false;
    let mut remove_binary = false;
    let mut remove_all = false;
    let mut dry_run = false;
    let mut target_dir: Option<PathBuf> = None;
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if after_double_dash {
            if target_dir.is_none() {
                target_dir = Some(PathBuf::from(arg));
                i += 1;
                continue;
            }
            return Err(CliError::usage(format!(
                "unexpected argument '{arg}'; usage: {usage}"
            )));
        }
        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if let Some(step) = parse_mcp_arg(args, i, &mut explicit_mcp, McpTarget::All, usage)? {
            i += step;
            continue;
        }
        if let Some(step) = parse_dir_arg(args, i, &mut target_dir, usage)? {
            i += step;
            continue;
        }
        match arg {
            "--hooks" => remove_hooks = true,
            "--shims" => remove_shims = true,
            "--binary" => remove_binary = true,
            "--all" => {
                remove_all = true;
                remove_hooks = true;
                remove_shims = true;
                remove_binary = true;
            }
            "--dry-run" => dry_run = true,
            s if s.starts_with('-') => {
                return Err(CliError::usage(format!(
                    "unknown flag '{s}'; usage: {usage}"
                )));
            }
            s if target_dir.is_none() => target_dir = Some(PathBuf::from(s)),
            s => {
                return Err(CliError::usage(format!(
                    "unexpected argument '{s}'; usage: {usage}"
                )));
            }
        }
        i += 1;
    }

    let any_scope =
        explicit_mcp.is_some() || remove_hooks || remove_shims || remove_binary || remove_all;
    let mcp = if !any_scope {
        remove_hooks = true;
        Some(McpTarget::All)
    } else {
        explicit_mcp.or(if remove_all {
            Some(McpTarget::All)
        } else {
            None
        })
    };

    Ok(CliAction::Uninstall(UninstallCmd {
        target_dir,
        mcp,
        remove_hooks,
        remove_shims,
        remove_binary,
        dry_run,
    }))
}

fn parse_shim_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("shim"));
    }
    let usage = subcommand_usage("shim");
    if args.first().map(String::as_str) != Some("install") {
        return Err(CliError::usage(usage));
    }
    if args.len() > 2 {
        return Err(CliError::usage(format!(
            "unexpected argument '{}'; usage: {usage}",
            args[2]
        )));
    }
    let target_dir = match args.get(1) {
        None => None,
        Some(arg) if arg.starts_with('-') => {
            return Err(CliError::usage(format!(
                "unknown flag '{arg}'; usage: {usage}"
            )));
        }
        Some(arg) => Some(PathBuf::from(arg)),
    };
    Ok(CliAction::Shim(ShimCmd::Install { target_dir }))
}

fn parse_hook_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("hook"));
    }
    let usage = subcommand_usage("hook");
    match args {
        [action] if action == "claude" => Ok(CliAction::Hook(HookCmd::Claude)),
        [action] if action == "uninstall" => Ok(CliAction::Hook(HookCmd::Uninstall)),
        [action, extra, ..] if action == "claude" || action == "uninstall" => Err(CliError::usage(
            format!("unexpected argument '{extra}' for 'hook {action}'; usage: {usage}"),
        )),
        _ => Err(CliError::usage(usage)),
    }
}

fn parse_daemon_cmd(args: &[String]) -> Result<CliAction, CliError> {
    if has_help_flag(args) {
        return Ok(subcommand_help("daemon"));
    }
    let usage = subcommand_usage("daemon");
    match args {
        [action] if action == "status" => Ok(CliAction::Daemon(DaemonCmd::Status)),
        [action] if action == "start" => Ok(CliAction::Daemon(DaemonCmd::Start)),
        [action, rest @ ..] if action == "stop" => {
            let mut force = false;
            for arg in rest {
                match arg.as_str() {
                    "--force" | "-f" => {
                        if force {
                            return Err(CliError::usage(format!(
                                "duplicate '{arg}' flag for 'daemon stop'; usage: {usage}"
                            )));
                        }
                        force = true;
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unexpected argument '{other}' for 'daemon stop'; usage: {usage}"
                        )));
                    }
                }
            }
            Ok(CliAction::Daemon(DaemonCmd::Stop { force }))
        }
        [action, extra, ..] if matches!(action.as_str(), "status" | "start") => {
            Err(CliError::usage(format!(
                "unexpected argument '{extra}' for 'daemon {action}'; usage: {usage}"
            )))
        }
        _ => Err(CliError::usage(usage)),
    }
}

fn parse_config_cmd(args: &[String]) -> Result<CliAction, CliError> {
    let usage = subcommand_usage("config");
    if args.first().map(String::as_str) == Some("check-command") {
        return parse_config_check_command(&args[1..], usage);
    }
    if has_help_flag(args) {
        return Ok(subcommand_help("config"));
    }
    match args {
        [action] if action == "get" => Ok(CliAction::Config(ConfigCmd::Get { key: None })),
        [action, key] if action == "get" => {
            if key.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{key}' for 'config get'; usage: {usage}"
                )));
            }
            Ok(CliAction::Config(ConfigCmd::Get {
                key: Some(key.clone()),
            }))
        }
        [action, _, extra, ..] if action == "get" => Err(CliError::usage(format!(
            "unexpected argument '{extra}' for 'config get'; usage: {usage}"
        ))),
        [action, key, value] if action == "set" => {
            if key.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{key}' for 'config set'; usage: {usage}"
                )));
            }
            Ok(CliAction::Config(ConfigCmd::Set {
                key: key.clone(),
                value: value.clone(),
            }))
        }
        [action, _, _, extra, ..] if action == "set" => Err(CliError::usage(format!(
            "unexpected argument '{extra}' for 'config set'; usage: {usage}"
        ))),
        [action] if action == "reset" => Ok(CliAction::Config(ConfigCmd::Reset)),
        [action, extra, ..] if action == "reset" => Err(CliError::usage(format!(
            "unexpected argument '{extra}' for 'config reset'; usage: {usage}"
        ))),
        _ => Err(CliError::usage(usage)),
    }
}

fn parse_config_check_command(args: &[String], usage: &str) -> Result<CliAction, CliError> {
    let mut shell: Option<String> = None;
    let mut command: Option<String> = None;
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !after_double_dash {
            if is_help_flag(arg) {
                return Ok(subcommand_help("config"));
            }
            if arg == "--" {
                after_double_dash = true;
                i += 1;
                continue;
            }
            let (flag, inline) = match arg.split_once('=') {
                Some((f @ "--shell", v)) => (f, Some(v)),
                _ => (arg, None),
            };
            if flag == "--shell" {
                if shell.is_some() {
                    return Err(CliError::usage(format!(
                        "duplicate '--shell' flag for 'config check-command'; usage: {usage}"
                    )));
                }
                let (val, step) = flag_value(args, i, inline, "--shell", usage)?;
                shell = Some(val.to_string());
                i += step;
                continue;
            }
            if arg.starts_with('-') {
                return Err(CliError::usage(format!(
                    "unknown flag '{arg}' for 'config check-command'; usage: {usage}"
                )));
            }
        }
        if command.is_some() {
            return Err(CliError::usage(format!(
                "unexpected argument '{arg}' for 'config check-command'; usage: {usage}"
            )));
        }
        command = Some(arg.to_string());
        i += 1;
    }

    let Some(command) = command else {
        return Err(CliError::usage(format!(
            "missing <command> for 'config check-command'; usage: {usage}"
        )));
    };
    Ok(CliAction::Config(ConfigCmd::CheckCommand {
        command,
        shell,
    }))
}

fn parse_shell_invocation(args: &[String]) -> Result<CliAction, CliError> {
    let mut raw_output = false;
    let mut no_daemon = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if is_help_flag(arg) {
            return Ok(CliAction::Help(render_top_level_help()));
        }
        let lower = arg.to_ascii_lowercase();
        match lower.as_str() {
            "--raw" => raw_output = true,
            "--no-daemon" => no_daemon = true,
            "-c" | "/c" => {
                if i + 1 >= args.len() {
                    return Err(CliError::usage(format!(
                        "missing command after '{arg}'; expected: axish [options] -c <command>"
                    )));
                }
                return Ok(CliAction::Shell(ShellInvocation {
                    command: args[i + 1..].join(" "),
                    is_powershell: false,
                    raw_output,
                    no_daemon,
                }));
            }
            "-command" => {
                if i + 1 >= args.len() {
                    return Err(CliError::usage(format!(
                        "missing command after '{arg}'; expected: axish [options] -Command <pwsh>"
                    )));
                }
                return Ok(CliAction::Shell(ShellInvocation {
                    command: args[i + 1..].join(" "),
                    is_powershell: true,
                    raw_output,
                    no_daemon,
                }));
            }
            "-noprofile" | "-noninteractive" | "-nologo" => {}
            "-executionpolicy" => {
                if i + 1 >= args.len() {
                    return Err(CliError::usage(format!(
                        "missing policy value after '{arg}'; run 'axish --help' for usage"
                    )));
                }
                i += 1;
            }
            _ => {
                return Err(CliError::usage(format!(
                    "unknown argument '{arg}'; run 'axish --help' for usage"
                )));
            }
        }
        i += 1;
    }

    Err(CliError::usage(
        "missing '-c <command>' or '-Command <pwsh>'; run 'axish --help' for usage",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn top_level_help_lists_all_commands_and_flags_without_internals() {
        for argv in [s(&["-h"]), s(&["--help"]), s(&["help"]), s(&["help", "-h"])] {
            let Ok(CliAction::Help(text)) = parse(&argv) else {
                panic!("expected help for {argv:?}");
            };
            for flag in [
                "-c",
                "/c",
                "-Command",
                "--raw",
                "--no-daemon",
                "--version",
                "-V",
                "--mcp",
                "--help",
                "-h",
            ] {
                assert!(
                    text.contains(flag),
                    "top-level help missing flag '{flag}':\n{text}"
                );
            }
            for cmd in COMMANDS {
                assert!(
                    text.contains(cmd.name),
                    "top-level help missing subcommand '{}':\n{text}",
                    cmd.name
                );
            }
            assert!(!text.contains("--daemon"), "internal --daemon leaked");
            assert!(!text.contains("--job-host"), "internal --job-host leaked");
        }
    }

    #[test]
    fn every_public_subcommand_supports_help_forms() {
        let expected = [
            "job",
            "log",
            "stats",
            "bench",
            "install",
            "uninstall",
            "shim",
            "hook",
            "daemon",
            "config",
        ];
        assert_eq!(COMMANDS.len(), expected.len());
        for name in expected {
            for argv in [s(&[name, "--help"]), s(&[name, "-h"]), s(&["help", name])] {
                let Ok(CliAction::Help(text)) = parse(&argv) else {
                    panic!("expected subcommand help for {argv:?}");
                };
                assert!(
                    text.contains(&format!("axish {name}")),
                    "help for {argv:?} missing header:\n{text}"
                );
            }
        }
        // Nested help forms also print subcommand help
        for argv in [
            s(&["job", "output", "--help"]),
            s(&["shim", "install", "-h"]),
            s(&["hook", "claude", "--help"]),
            s(&["daemon", "stop", "-h"]),
            s(&["config", "set", "--help"]),
        ] {
            assert!(matches!(parse(&argv), Ok(CliAction::Help(_))));
        }
    }

    #[test]
    fn unknown_help_subcommand_and_empty_args_fail_with_axi_usage() {
        for argv in [
            s(&[]),
            s(&["help", "nope"]),
            s(&["help", "log", "extra"]),
            s(&["--help", "log"]),
        ] {
            let Err(err) = parse(&argv) else {
                panic!("expected error for {argv:?}");
            };
            assert!(
                err.to_string().starts_with("[AXI: usage]"),
                "missing prefix for {argv:?}: {err}"
            );
        }
    }

    #[test]
    fn bench_parses_valid_counts_and_rejects_invalid_inputs() {
        assert_eq!(parse(&s(&["bench"])), Ok(CliAction::Bench { runs: 20 }));
        assert_eq!(parse(&s(&["bench", "5"])), Ok(CliAction::Bench { runs: 5 }));

        for bad in [
            s(&["bench", "notanumber"]),
            s(&["bench", "0"]),
            s(&["bench", "--unknown"]),
            s(&["bench", "5", "10"]),
        ] {
            let err = parse(&bad).unwrap_err();
            assert!(err.to_string().starts_with("[AXI: usage]"), "{err}");
        }
    }

    #[test]
    fn log_parses_ranges_and_rejects_malformed_values() {
        assert_eq!(
            parse(&s(&["log", "run-123"])),
            Ok(CliAction::Log(LogCmd {
                run_id: "run-123".into(),
                start: 1,
                end: None,
                pattern: None,
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&["log", "run-123", "--lines", "10..50"])),
            Ok(CliAction::Log(LogCmd {
                run_id: "run-123".into(),
                start: 10,
                end: Some(50),
                pattern: None,
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&["log", "run-123", "--pattern", "err.*", "-i"])),
            Ok(CliAction::Log(LogCmd {
                run_id: "run-123".into(),
                start: 1,
                end: None,
                pattern: Some("err.*".into()),
                ignore_case: true,
            }))
        );
        assert_eq!(
            parse(&s(&["log", "run-123", "--pattern=x", "--lines=2..3"])),
            Ok(CliAction::Log(LogCmd {
                run_id: "run-123".into(),
                start: 2,
                end: Some(3),
                pattern: Some("x".into()),
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&["log", "--lines=5..5", "run-123"])),
            Ok(CliAction::Log(LogCmd {
                run_id: "run-123".into(),
                start: 5,
                end: Some(5),
                pattern: None,
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "log",
                "run-123",
                "--lines",
                "413..",
                "--pattern",
                "err"
            ])),
            Ok(CliAction::Log(LogCmd {
                run_id: "run-123".into(),
                start: 413,
                end: None,
                pattern: Some("err".into()),
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "log",
                "run-123",
                "--lines=413..",
                "-i",
                "--pattern",
                "err"
            ])),
            Ok(CliAction::Log(LogCmd {
                run_id: "run-123".into(),
                start: 413,
                end: None,
                pattern: Some("err".into()),
                ignore_case: true,
            }))
        );

        for bad in [
            s(&["log"]),
            s(&["log", "abc", "--lines", "bad"]),
            s(&["log", "abc", "--lines", "0..10"]),
            s(&["log", "abc", "--lines", "0.."]),
            s(&["log", "abc", "--lines", ".."]),
            s(&["log", "abc", "--lines", "..10"]),
            s(&["log", "abc", "--lines", "1..2..3"]),
            s(&["log", "abc", "--lines", "50..10"]),
            s(&["log", "abc", "--lines"]),
            s(&["log", "abc", "--pattern"]),
            s(&["log", "abc", "--pattern", "a", "--pattern", "b"]),
            s(&["log", "abc", "--unknown"]),
            s(&["log", "abc", "extra"]),
            s(&["log", "abc", "--lines", "1..5", "--lines", "6..10"]),
        ] {
            let err = parse(&bad).unwrap_err();
            assert!(
                err.to_string().starts_with("[AXI: usage]"),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn stats_job_daemon_shim_hook_install_validate_strictly() {
        assert_eq!(parse(&s(&["stats"])), Ok(CliAction::Stats));
        assert!(parse(&s(&["stats", "--unknown"])).is_err());
        assert!(parse(&s(&["stats", "extra"])).is_err());

        assert_eq!(parse(&s(&["job"])), Ok(CliAction::Job(JobCmd::List)));
        assert_eq!(
            parse(&s(&["job", "list"])),
            Ok(CliAction::Job(JobCmd::List))
        );
        assert_eq!(
            parse(&s(&["job", "output", "j1", "25"])),
            Ok(CliAction::Job(JobCmd::Output {
                id: "j1".into(),
                since_line: None,
                tail: Some(25),
                wait_for: None,
                wait_ms: None,
                pattern: None,
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&["job", "output", "j1", "--since-line", "7"])),
            Ok(CliAction::Job(JobCmd::Output {
                id: "j1".into(),
                since_line: Some(7),
                tail: None,
                wait_for: None,
                wait_ms: None,
                pattern: None,
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&["job", "output", "j1", "--tail=3"])),
            Ok(CliAction::Job(JobCmd::Output {
                id: "j1".into(),
                since_line: None,
                tail: Some(3),
                wait_for: None,
                wait_ms: None,
                pattern: None,
                ignore_case: false,
            }))
        );
        for conflict in [
            s(&["job", "output", "j1", "--since-line", "7", "--tail=3"]),
            s(&["job", "output", "j1", "--since-line=7", "3"]),
            s(&["job", "output", "j1", "since_line=7", "--tail", "3"]),
        ] {
            let err = parse(&conflict).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.starts_with("[AXI: usage]")
                    && msg.contains("--since-line")
                    && msg.contains("--tail"),
                "{conflict:?}: {msg}"
            );
        }
        assert_eq!(
            parse(&s(&["job", "output", "j1", "--since-line=0"])),
            Ok(CliAction::Job(JobCmd::Output {
                id: "j1".into(),
                since_line: Some(0),
                tail: None,
                wait_for: None,
                wait_ms: None,
                pattern: None,
                ignore_case: false,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "job",
                "output",
                "j1",
                "--wait-for",
                "listening on",
                "--wait-ms=10000",
                "--pattern",
                "ERROR|FAIL",
                "--ignore-case"
            ])),
            Ok(CliAction::Job(JobCmd::Output {
                id: "j1".into(),
                since_line: None,
                tail: None,
                wait_for: Some("listening on".into()),
                wait_ms: Some(10_000),
                pattern: Some("ERROR|FAIL".into()),
                ignore_case: true,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "job",
                "output",
                "j1",
                "--wait-for=ready",
                "--wait-ms",
                "5000",
                "--pattern=warn",
                "-i"
            ])),
            Ok(CliAction::Job(JobCmd::Output {
                id: "j1".into(),
                since_line: None,
                tail: None,
                wait_for: Some("ready".into()),
                wait_ms: Some(5000),
                pattern: Some("warn".into()),
                ignore_case: true,
            }))
        );
        assert!(parse(&s(&["job", "output", "j1", "--wait-ms", "nope"])).is_err());
        assert!(parse(&s(&["job", "output", "j1", "--pattern"])).is_err());
        assert!(parse(&s(&[
            "job",
            "output",
            "j1",
            "--wait-for",
            "a",
            "--wait-for",
            "b"
        ]))
        .is_err());
        assert!(parse(&s(&[
            "job",
            "output",
            "j1",
            "--pattern",
            "a",
            "--pattern=b"
        ]))
        .is_err());
        assert_eq!(
            parse(&s(&["job", "input", "j1", "y\n"])),
            Ok(CliAction::Job(JobCmd::Input {
                id: "j1".into(),
                text: Some("y\n".into()),
                eof: false,
                wait_for: None,
                wait_ms: None,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "job",
                "input",
                "j1",
                "print(1)\n",
                "--eof",
                "--wait-for",
                "^1$",
                "--wait-ms=2500"
            ])),
            Ok(CliAction::Job(JobCmd::Input {
                id: "j1".into(),
                text: Some("print(1)\n".into()),
                eof: true,
                wait_for: Some("^1$".into()),
                wait_ms: Some(2500),
            }))
        );
        assert_eq!(
            parse(&s(&["job", "input", "j1", "--eof"])),
            Ok(CliAction::Job(JobCmd::Input {
                id: "j1".into(),
                text: None,
                eof: true,
                wait_for: None,
                wait_ms: None,
            }))
        );
        assert_eq!(
            parse(&s(&["job", "input", "j1", "--", "--flag-like-text"])),
            Ok(CliAction::Job(JobCmd::Input {
                id: "j1".into(),
                text: Some("--flag-like-text".into()),
                eof: false,
                wait_for: None,
                wait_ms: None,
            }))
        );
        assert_eq!(
            parse(&s(&["job", "kill", "all"])),
            Ok(CliAction::Job(JobCmd::Kill { id: "all".into() }))
        );
        for bad in [
            s(&["job", "list", "extra"]),
            s(&["job", "output"]),
            s(&["job", "output", "j1", "bad"]),
            s(&["job", "output", "j1", "0"]),
            s(&["job", "output", "j1", "5", "extra"]),
            s(&["job", "output", "j1", "--since-line"]),
            s(&["job", "output", "j1", "--since-line", "x"]),
            s(&["job", "output", "j1", "--bogus"]),
            s(&["job", "input"]),
            s(&["job", "input", "--eof"]),
            s(&["job", "input", "j1", "a", "b"]),
            s(&["job", "input", "j1", "--wait-for"]),
            s(&["job", "input", "j1", "--wait-for", "a", "--wait-for", "b"]),
            s(&["job", "input", "j1", "--wait-ms"]),
            s(&["job", "input", "j1", "--wait-ms", "nope"]),
            s(&["job", "input", "j1", "--wait-ms", "1", "--wait-ms", "2"]),
            s(&["job", "input", "j1", "--bogus"]),
            s(&["job", "kill"]),
            s(&["job", "kill", "j1", "extra"]),
            s(&["job", "--unknown"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }

        assert_eq!(
            parse(&s(&["daemon", "status"])),
            Ok(CliAction::Daemon(DaemonCmd::Status))
        );
        assert_eq!(
            parse(&s(&["daemon", "start"])),
            Ok(CliAction::Daemon(DaemonCmd::Start))
        );
        assert_eq!(
            parse(&s(&["daemon", "stop"])),
            Ok(CliAction::Daemon(DaemonCmd::Stop { force: false }))
        );
        assert_eq!(
            parse(&s(&["daemon", "stop", "--force"])),
            Ok(CliAction::Daemon(DaemonCmd::Stop { force: true }))
        );
        assert_eq!(
            parse(&s(&["daemon", "stop", "-f"])),
            Ok(CliAction::Daemon(DaemonCmd::Stop { force: true }))
        );
        for bad in [
            s(&["daemon"]),
            s(&["daemon", "restart"]),
            s(&["daemon", "stop", "extra"]),
            s(&["daemon", "stop", "--force", "--force"]),
            s(&["daemon", "stop", "--force", "extra"]),
            s(&["daemon", "status", "--force"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }

        assert_eq!(
            parse(&s(&["config", "get"])),
            Ok(CliAction::Config(ConfigCmd::Get { key: None }))
        );
        assert_eq!(
            parse(&s(&["config", "get", "max_lines"])),
            Ok(CliAction::Config(ConfigCmd::Get {
                key: Some("max_lines".into()),
            }))
        );
        assert_eq!(
            parse(&s(&["config", "set", "max_lines", "300"])),
            Ok(CliAction::Config(ConfigCmd::Set {
                key: "max_lines".into(),
                value: "300".into(),
            }))
        );
        assert_eq!(
            parse(&s(&["config", "reset"])),
            Ok(CliAction::Config(ConfigCmd::Reset))
        );
        assert_eq!(
            parse(&s(&["config", "check-command", "git push --force"])),
            Ok(CliAction::Config(ConfigCmd::CheckCommand {
                command: "git push --force".into(),
                shell: None,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "config",
                "check-command",
                "--shell",
                "cmd",
                "git push --force",
            ])),
            Ok(CliAction::Config(ConfigCmd::CheckCommand {
                command: "git push --force".into(),
                shell: Some("cmd".into()),
            }))
        );
        assert_eq!(
            parse(&s(&[
                "config",
                "check-command",
                "--shell=pwsh",
                "--",
                "-Command",
            ])),
            Ok(CliAction::Config(ConfigCmd::CheckCommand {
                command: "-Command".into(),
                shell: Some("pwsh".into()),
            }))
        );
        for bad in [
            s(&["config"]),
            s(&["config", "get", "a", "b"]),
            s(&["config", "set", "max_lines"]),
            s(&["config", "set", "max_lines", "1", "extra"]),
            s(&["config", "reset", "extra"]),
            s(&["config", "check-command"]),
            s(&["config", "check-command", "--shell"]),
            s(&["config", "check-command", "--shell", "cmd"]),
            s(&["config", "check-command", "--unknown", "git status"]),
            s(&["config", "check-command", "git status", "extra"]),
            s(&["config", "unknown"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }

        assert_eq!(
            parse(&s(&["shim", "install"])),
            Ok(CliAction::Shim(ShimCmd::Install { target_dir: None }))
        );
        assert_eq!(
            parse(&s(&["shim", "install", "/tmp/shims"])),
            Ok(CliAction::Shim(ShimCmd::Install {
                target_dir: Some(PathBuf::from("/tmp/shims")),
            }))
        );
        for bad in [
            s(&["shim"]),
            s(&["shim", "uninstall"]),
            s(&["shim", "install", "--unknown"]),
            s(&["shim", "install", "a", "b"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }

        assert_eq!(
            parse(&s(&["hook", "claude"])),
            Ok(CliAction::Hook(HookCmd::Claude))
        );
        assert_eq!(
            parse(&s(&["hook", "uninstall"])),
            Ok(CliAction::Hook(HookCmd::Uninstall))
        );
        for bad in [
            s(&["hook"]),
            s(&["hook", "other"]),
            s(&["hook", "claude", "extra"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }

        assert_eq!(
            parse(&s(&["install", "--all", "/tmp/bin"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: Some(PathBuf::from("/tmp/bin")),
                mcp: Some(McpTarget::Auto),
                with_shims: true,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--mcp", "--dry-run"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::Auto),
                with_shims: false,
                dry_run: true,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--mcp=claude,codex", "--dry-run"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::Clients(vec![
                    crate::mcp_setup::McpClient::Claude,
                    crate::mcp_setup::McpClient::Codex,
                ])),
                with_shims: false,
                dry_run: true,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "install",
                "--mcp=cursor,vscode,windsurf,claude-desktop,opencode",
                "--dry-run"
            ])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::Clients(vec![
                    crate::mcp_setup::McpClient::Cursor,
                    crate::mcp_setup::McpClient::VsCode,
                    crate::mcp_setup::McpClient::Windsurf,
                    crate::mcp_setup::McpClient::ClaudeDesktop,
                    crate::mcp_setup::McpClient::OpenCode,
                ])),
                with_shims: false,
                dry_run: true,
            }))
        );
        assert_eq!(
            parse(&s(&["uninstall", "--mcp=cursor,claude-desktop"])),
            Ok(CliAction::Uninstall(UninstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::Clients(vec![
                    crate::mcp_setup::McpClient::Cursor,
                    crate::mcp_setup::McpClient::ClaudeDesktop,
                ])),
                remove_hooks: false,
                remove_shims: false,
                remove_binary: false,
                dry_run: false,
            }))
        );
        let install_spec = COMMANDS
            .iter()
            .find(|c| c.name == "install")
            .expect("install command spec");
        let install_help = render_subcommand_help(install_spec);
        for client in crate::mcp_setup::McpClient::ALL {
            assert!(
                install_help.contains(client.id()),
                "install help missing client '{}':\n{install_help}",
                client.id()
            );
        }
        assert_eq!(
            parse(&s(&["install", "--mcp=all"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::All),
                with_shims: false,
                dry_run: false,
            }))
        );
        for bad in [
            s(&["install", "--unknown"]),
            s(&["install", "--hooks"]),
            s(&["install", "dir1", "dir2"]),
            s(&["install", "--mcp="]),
            s(&["install", "--mcp=bogus"]),
            s(&["install", "--mcp", "--mcp=claude"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }

        // Uninstall defaults to MCP + hooks when no scope flag is passed
        assert_eq!(
            parse(&s(&["uninstall"])),
            Ok(CliAction::Uninstall(UninstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::All),
                remove_hooks: true,
                remove_shims: false,
                remove_binary: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["uninstall", "--all", "--dry-run"])),
            Ok(CliAction::Uninstall(UninstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::All),
                remove_hooks: true,
                remove_shims: true,
                remove_binary: true,
                dry_run: true,
            }))
        );
        assert_eq!(
            parse(&s(&["uninstall", "--binary", "/tmp/bin"])),
            Ok(CliAction::Uninstall(UninstallCmd {
                target_dir: Some(PathBuf::from("/tmp/bin")),
                mcp: None,
                remove_hooks: false,
                remove_shims: false,
                remove_binary: true,
                dry_run: false,
            }))
        );
        for bad in [
            s(&["uninstall", "--unknown"]),
            s(&["uninstall", "--mcp=nope"]),
            s(&["uninstall", "--mcp", "--mcp=claude"]),
            s(&["uninstall", "dir1", "dir2"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }

        // Space-separated --mcp <clients>, --dir <path>, and -- separator
        assert_eq!(
            parse(&s(&["install", "--mcp", "claude"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::Clients(vec![
                    crate::mcp_setup::McpClient::Claude,
                ])),
                with_shims: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--mcp", "claude,vscode"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::Clients(vec![
                    crate::mcp_setup::McpClient::Claude,
                    crate::mcp_setup::McpClient::VsCode,
                ])),
                with_shims: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--mcp", "all", "--dry-run"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::All),
                with_shims: false,
                dry_run: true,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--dir", "custom_bin", "--mcp"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: Some(PathBuf::from("custom_bin")),
                mcp: Some(McpTarget::Auto),
                with_shims: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--dir=custom_bin", "--mcp"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: Some(PathBuf::from("custom_bin")),
                mcp: Some(McpTarget::Auto),
                with_shims: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["install", r"C:\tools\axish", "--mcp"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: Some(PathBuf::from(r"C:\tools\axish")),
                mcp: Some(McpTarget::Auto),
                with_shims: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--mcp", "--dir", r"C:\tools\axish"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: Some(PathBuf::from(r"C:\tools\axish")),
                mcp: Some(McpTarget::Auto),
                with_shims: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["install", "--mcp", "--", r"C:\tools\axish"])),
            Ok(CliAction::Install(InstallCmd {
                target_dir: Some(PathBuf::from(r"C:\tools\axish")),
                mcp: Some(McpTarget::Auto),
                with_shims: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["uninstall", "--mcp", "cursor,vscode"])),
            Ok(CliAction::Uninstall(UninstallCmd {
                target_dir: None,
                mcp: Some(McpTarget::Clients(vec![
                    crate::mcp_setup::McpClient::Cursor,
                    crate::mcp_setup::McpClient::VsCode,
                ])),
                remove_hooks: false,
                remove_shims: false,
                remove_binary: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["uninstall", "--dir", "custom_bin", "--mcp"])),
            Ok(CliAction::Uninstall(UninstallCmd {
                target_dir: Some(PathBuf::from("custom_bin")),
                mcp: Some(McpTarget::All),
                remove_hooks: false,
                remove_shims: false,
                remove_binary: false,
                dry_run: false,
            }))
        );
        assert_eq!(
            parse(&s(&["uninstall", "--mcp", "--", "custom_bin"])),
            Ok(CliAction::Uninstall(UninstallCmd {
                target_dir: Some(PathBuf::from("custom_bin")),
                mcp: Some(McpTarget::All),
                remove_hooks: false,
                remove_shims: false,
                remove_binary: false,
                dry_run: false,
            }))
        );

        for ambiguous in [
            s(&["install", "--mcp", "typoclient"]),
            s(&["install", "--mcp", r"C:\tools\axish"]),
            s(&["uninstall", "--mcp", "typoclient"]),
        ] {
            let err = parse(&ambiguous)
                .expect_err(&format!("expected error for {ambiguous:?}"))
                .to_string();
            assert!(
                err.contains("--mcp=<clients>") && err.contains("--dir <path>"),
                "ambiguous error missing guidance for {ambiguous:?}: {err}"
            );
        }

        for bad in [
            s(&["install", "--dir"]),
            s(&["install", "--dir="]),
            s(&["install", "--dir", "a", "--dir", "b"]),
            s(&["install", "a", "--dir", "b"]),
            s(&["install", "--mcp", "--", "a", "b"]),
            s(&["uninstall", "--dir"]),
            s(&["uninstall", "--dir="]),
            s(&["uninstall", "a", "--dir", "b"]),
        ] {
            assert!(parse(&bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn shell_invocation_preserves_flags_and_passes_inner_help_verbatim() {
        assert_eq!(
            parse(&s(&["-c", "echo --help"])),
            Ok(CliAction::Shell(ShellInvocation {
                command: "echo --help".into(),
                is_powershell: false,
                raw_output: false,
                no_daemon: false,
            }))
        );
        assert_eq!(
            parse(&s(&["-c", "git", "--help"])),
            Ok(CliAction::Shell(ShellInvocation {
                command: "git --help".into(),
                is_powershell: false,
                raw_output: false,
                no_daemon: false,
            }))
        );
        assert_eq!(
            parse(&s(&["-Command", "Get-Help"])),
            Ok(CliAction::Shell(ShellInvocation {
                command: "Get-Help".into(),
                is_powershell: true,
                raw_output: false,
                no_daemon: false,
            }))
        );
        assert_eq!(
            parse(&s(&[
                "--raw",
                "--no-daemon",
                "-NoProfile",
                "-NonInteractive",
                "-NoLogo",
                "-ExecutionPolicy",
                "Bypass",
                "/c",
                "echo ok"
            ])),
            Ok(CliAction::Shell(ShellInvocation {
                command: "echo ok".into(),
                is_powershell: false,
                raw_output: true,
                no_daemon: true,
            }))
        );
    }

    #[test]
    fn shell_invocation_rejects_unknown_flags_before_command() {
        for bad in [
            s(&["--unknown", "-c", "echo hi"]),
            s(&["--unknown"]),
            s(&["foo", "-c", "echo hi"]),
            s(&["-c"]),
            s(&["-Command"]),
            s(&["--raw"]),
            s(&["-ExecutionPolicy"]),
        ] {
            let err = parse(&bad).unwrap_err();
            assert!(
                err.to_string().starts_with("[AXI: usage]"),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn control_and_internal_flags_work_as_expected() {
        assert_eq!(parse(&s(&["--version"])), Ok(CliAction::Version));
        assert_eq!(parse(&s(&["-V"])), Ok(CliAction::Version));
        assert_eq!(parse(&s(&["--mcp"])), Ok(CliAction::McpServe));
        assert_eq!(parse(&s(&["--daemon"])), Ok(CliAction::DaemonServe));
        assert_eq!(
            parse(&s(&["--job-host", "/tmp/jobs", "j1"])),
            Ok(CliAction::JobHost {
                dir: PathBuf::from("/tmp/jobs"),
                id: "j1".into(),
            })
        );
        assert!(parse(&s(&["--job-host", "/tmp/jobs"])).is_err());
        assert!(parse(&s(&["--version", "extra"])).is_err());
        assert!(parse(&s(&["--mcp", "--unknown"])).is_err());
    }

    #[test]
    fn job_help_renders_concise_usage_and_lists_all_job_flags_under_options() {
        let Ok(CliAction::Help(text)) = parse(&s(&["job", "--help"])) else {
            panic!("expected help output for 'job --help'");
        };
        let usage_line = text
            .lines()
            .skip_while(|l| *l != "Usage:")
            .nth(1)
            .expect("usage line present")
            .trim();
        assert!(
            usage_line.len() <= 140,
            "usage line should be concise ({} chars): {usage_line}",
            usage_line.len()
        );
        assert!(
            !usage_line.contains("--since-line"),
            "flags belong under Options, not packed into usage: {usage_line}"
        );

        let options_section = text
            .split("\nOptions:\n")
            .nth(1)
            .expect("Options section present");
        for flag in [
            "--since-line <n>",
            "--tail <n>",
            "--wait-for <regex>",
            "--wait-ms <ms>",
            "--pattern <regex>",
            "-i, --ignore-case",
            "--eof",
            "-h, --help",
        ] {
            assert!(
                options_section.contains(flag),
                "job --help Options missing '{flag}':\n{options_section}"
            );
        }
    }
}
