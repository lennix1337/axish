//! One PowerShell 7 process that waits for one script, so a command does not pay the start of pwsh.
//!
//! Nothing is spawned before the first such command. After a command ends, one process starts with
//! the same program, arguments and environment and waits in the root of the system drive, so it
//! locks no folder of the caller. It serves only a call with the same three, runs one script and
//! exits. Its stdin is NUL, as in a normal start: the folder and the script arrive on a named pipe.
//!
//! The script runs dot-sourced in the global scope. A script that could tell the difference starts
//! pwsh itself (see `can_tell`).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axish_win32::pipe::{create_pipe_server, wait_for_client};
use axish_win32::runner::{send_and_wait_start, spawn_piped_in_job, SpawnedProcess};

/// A waiting process that no call took for this long is killed.
const IDLE_LIMIT: Duration = Duration::from_secs(180);

/// Loads the two modules that almost every script uses and warms the engine, then connects to the pipe, writes `R`, reads the folder and the script, and writes `S` right before the
/// script runs: without it nothing ran, and a script that does not parse never writes it. `$?` of
/// the last statement decides the exit code, as with `-Command`.
const BOOTSTRAP: &str = r#"Import-Module Microsoft.PowerShell.Utility,Microsoft.PowerShell.Management;$null=. ([scriptblock]::Create('1|%{$_}'))|Out-String;$__axp=[IO.Pipes.NamedPipeClientStream]::new('.','PIPE',[IO.Pipes.PipeDirection]::In);$__axp.Connect();$__axo=[Console]::OpenStandardOutput();$__axo.WriteByte(82);$__axo.Flush();$__axr=[IO.BinaryReader]::new($__axp);$__axd=[Text.Encoding]::UTF8.GetString($__axr.ReadBytes($__axr.ReadInt32()));$__axs=[Text.Encoding]::UTF8.GetString($__axr.ReadBytes($__axr.ReadInt32()));$__axp.Dispose();$__axe=$null;$null=[Management.Automation.Language.Parser]::ParseInput($__axs,[ref]$null,[ref]$__axe);if($__axe){exit 125};try{$ExecutionContext.SessionState.Path.SetLocation([Management.Automation.WildcardPattern]::Escape($__axd))>$null;[Environment]::CurrentDirectory=$__axd}catch{exit 125};$__axo.WriteByte(83);$__axo.Flush();$global:__axq=$true;. ([scriptblock]::Create($__axs+[char]10+'$global:__axq=$?'));if(-not $global:__axq){exit 1}"#;

#[derive(Clone, PartialEq, Eq)]
struct Key {
    program: PathBuf,
    /// The arguments before the script.
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

struct Idle {
    key: Key,
    process: SpawnedProcess,
    since: Instant,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static IDLE: Mutex<Option<Idle>> = Mutex::new(None);
static STARTING: AtomicBool = AtomicBool::new(false);
/// Counts `clear` calls, so a process that was starting then is not kept.
static GENERATION: AtomicU64 = AtomicU64::new(0);
static REAPER: Once = Once::new();

fn idle() -> MutexGuard<'static, Option<Idle>> {
    IDLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Only a process that serves many commands gains from a waiting one: the daemon.
pub(crate) fn enable() {
    ENABLED.store(true, Ordering::SeqCst);
}

/// Kills the waiting process.
pub(crate) fn clear() {
    let mut slot = idle();
    GENERATION.fetch_add(1, Ordering::SeqCst);
    *slot = None;
}

/// True when the script can see that it was dot-sourced into a process that started earlier: its
/// call stack, its variables, its loaded modules, its command line, the location history, or a `return`, `break` or
/// `continue` that would leave the bootstrap.
fn can_tell(script: &str) -> bool {
    let text = script.to_ascii_lowercase();
    [
        "myinvocation",
        "callstack",
        "get-variable",
        "get-module",
        "variable:",
        "commandline",
        "stacktrace",
        "invocationinfo",
        "get-error",
        "get-history",
        "psdebug",
        "starttime",
        "__ax",
        "listimported",
        "pop-location",
        "location -",
        "cd -",
        "cd +",
        "sl -",
    ]
    .iter()
    .any(|s| text.contains(s))
        || text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(|w| {
                matches!(
                    w,
                    "return" | "break" | "continue" | "popd" | "gmo" | "gv" | "gcs" | "ghy" | "gerr"
                )
            })
        // A continuation would take the line that the bootstrap appends.
        || text.trim_end().ends_with('`')
}

/// A call that a waiting process can serve: pwsh 7 (Windows PowerShell always starts itself).
pub(crate) struct Call {
    key: Key,
    script: String,
}

impl Call {
    /// `args` is the command line of a normal start, the script last.
    pub(crate) fn new(
        program: &Path,
        args: &[String],
        vars: &BTreeMap<String, String>,
    ) -> Option<Self> {
        let (script, args) = args.split_last()?;
        let is_pwsh = program
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("pwsh.exe"));
        (ENABLED.load(Ordering::SeqCst) && is_pwsh && !can_tell(script)).then(|| Self {
            key: Key {
                program: program.to_path_buf(),
                args: args.to_vec(),
                env: vars.clone(),
            },
            script: script.clone(),
        })
    }

    /// Hands the script to the waiting process and returns it once the script runs. `None`: the
    /// script did not start, and the caller starts pwsh itself.
    pub(crate) fn start(
        &self,
        cwd: &Path,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Option<SpawnedProcess> {
        let folder = cwd.to_str()?;
        if folder.as_bytes().get(1) != Some(&b':') || !cwd.is_dir() {
            return None;
        }
        let mut request = Vec::new();
        for field in [folder, &self.script] {
            request.extend(u32::try_from(field.len()).ok()?.to_le_bytes());
            request.extend(field.as_bytes());
        }
        let mut process = {
            let mut slot = idle();
            slot.take_if(|w| w.key == self.key)?.process
        };
        send_and_wait_start(&mut process, &request, deadline, cancel, || {}).then_some(process)
    }

    /// Starts the process for the next call, unless one for this call already waits.
    pub(crate) fn replenish(self) {
        if idle().as_ref().is_some_and(|w| w.key == self.key)
            || STARTING.swap(true, Ordering::SeqCst)
        {
            return;
        }
        // A waiting process for another environment goes first: there is only ever one.
        *idle() = None;
        let generation = GENERATION.load(Ordering::SeqCst);
        thread::spawn(move || {
            // A failed start is not reported here: the next call starts pwsh itself and reports it.
            let worker = spawn(&self.key);
            let mut slot = idle();
            if let Ok(process) = worker {
                if generation == GENERATION.load(Ordering::SeqCst) {
                    *slot = Some(Idle {
                        key: self.key,
                        process,
                        since: Instant::now(),
                    });
                }
            }
            STARTING.store(false, Ordering::SeqCst);
        });
        REAPER.call_once(|| {
            thread::spawn(|| loop {
                thread::sleep(Duration::from_secs(10));
                idle().take_if(|w| w.since.elapsed() >= IDLE_LIMIT);
            });
        });
    }
}

fn spawn(key: &Key) -> std::io::Result<SpawnedProcess> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(
        "axish-ps-{}-{}-{nanos:x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let server = create_pipe_server(&format!(r"\\.\pipe\{name}"), true)?;
    let mut args = key.args.clone();
    args.push(BOOTSTRAP.replace("PIPE", &name));
    // The root of the system drive: it cannot be deleted, and drive C: keeps the location that a
    // process started elsewhere has for it.
    let root = key
        .env
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("SystemDrive"))
        .map_or_else(|| "C:\\".to_string(), |(_, d)| format!("{d}\\"));
    let program = key.program.to_string_lossy();
    let mut process = spawn_piped_in_job(
        &program,
        &args,
        Some(Path::new(&root)),
        Some(&key.env),
        false,
        true,
    )?;
    let mut ready = [0u8];
    process.stdout.read_exact(&mut ready)?;
    if ready != *b"R" {
        return Err(std::io::Error::other("pwsh worker did not report ready"));
    }
    // The client is connected already, so this does not wait.
    wait_for_client(&server)?;
    process.stdin = Some(server);
    Ok(process)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axish_win32::runner::{finish_process, resolve_program, run_command};

    fn args(script: &str) -> Vec<String> {
        ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]
            .iter()
            .map(ToString::to_string)
            .chain([crate::shell::pwsh_script(script)])
            .collect()
    }

    #[test]
    fn a_waiting_pwsh_answers_like_one_that_starts() {
        let vars: BTreeMap<String, String> = std::env::vars().collect();
        let Some(pwsh) = resolve_program("pwsh", None, Some(&vars)) else {
            return;
        };
        enable();
        let dir = std::env::temp_dir().join(format!("axish pwsh [é] {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let limit = Duration::from_secs(60);
        let scripts = [
            "'é ü 漢'; (Get-Location).Path; [Environment]::CurrentDirectory",
            "Get-ChildItem . | Measure-Object | % Count; $Error.Count; $?",
            "[pscustomobject]@{a=1}; Write-Host h; Write-Warning w; 'z'",
            "Get-Item nope",
            "Get-Item nope; 'after'",
            "$x=1\nGet-Item nope",
            "Write-Error x",
            "1/0",
            "throw 'boom'",
            "nosuchcommand",
            "'a'; exit 7",
            "cmd /c exit 3",
            "cmd /c 'echo %CD%& echo e 1>&2& sort'",
            "[Console]::IsInputRedirected; Get-Command Get-Date | % Source",
            "Get-Item (",
            "using namespace System.Text\n1",
            "'x' # comment",
            "function f { Get-Item nope }; f; 'n'; f",
            "$ErrorActionPreference='Stop'; Get-Item nope; 'x'",
            "Set-StrictMode -Version Latest; $nope",
            "cd C:; (Get-Location).Path; cd ..; (Get-Location).Path",
            "Get-Process -Id $PID | % ProcessName; $host.Name; $PSCommandPath; $input; $args",
            "Get-Date -Format yyyy; exit",
            "1..3 | ForEach-Object { $_ * 2 }; Get-ChildItem C:\\Windows | Select-Object -First 2 | Format-Table Name",
        ];
        for script in scripts {
            let args = args(script);
            // The process that will wait starts beside the normal one, not after it.
            if let Some(call) = Call::new(&pwsh, &args, &vars) {
                call.replenish();
            }
            let mut cold = run_command(
                &pwsh.to_string_lossy(),
                &args,
                Some(&dir),
                Some(&vars),
                None,
                limit,
            )
            .unwrap();
            // Other tests of this process share the one waiting place, so ask until it serves.
            let parses = script != "Get-Item (" && !script.starts_with("using");
            let started = Instant::now();
            let worker = loop {
                // Asked again each time: a test that clears the pool drops a starting process.
                while idle().is_none() {
                    Call::new(&pwsh, &args, &vars).unwrap().replenish();
                    assert!(started.elapsed() < limit, "no worker became ready");
                    thread::sleep(Duration::from_millis(20));
                }
                // A waiting process keeps no folder of a caller locked.
                std::fs::remove_dir(&dir).unwrap();
                std::fs::create_dir(&dir).unwrap();
                let call = Call::new(&pwsh, &args, &vars).unwrap();
                let worker = call.start(&dir, Instant::now() + limit, None);
                if worker.is_some() || !parses {
                    break worker;
                }
                assert!(started.elapsed() < limit, "never served: {script}");
            };
            // A script that does not parse never starts in a waiting process.
            assert_eq!(worker.is_some(), parses, "{script}");
            let Some(worker) = worker else {
                continue;
            };
            let mut warm = finish_process(worker, None, limit, None);
            assert_eq!(
                (
                    warm.exit_code,
                    String::from_utf8_lossy(&warm.stdout.to_vec()),
                    String::from_utf8_lossy(&warm.stderr.to_vec()),
                ),
                (
                    cold.exit_code,
                    String::from_utf8_lossy(&cold.stdout.to_vec()),
                    String::from_utf8_lossy(&cold.stderr.to_vec()),
                ),
                "{script}"
            );
        }
        clear();
        std::fs::remove_dir(&dir).unwrap();
    }
}
