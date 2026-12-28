//! Git Bash processes that wait for one script each, so a command does not pay the start of bash.
//!
//! A worker starts with exactly the environment of one caller and serves only a call with the same
//! one. It waits in a folder of Git, because a process keeps its folder locked. It runs one script
//! and exits.
//!
//! Cygwin reads a pipe of a Windows parent by polling on the system timer, so a waiting bash would
//! see its script up to 16 ms late. The pool suspends the main thread of a waiting worker: the timer
//! runs out meanwhile and the read looks at the pipe as soon as the thread resumes. The other threads
//! keep running, so `ps` in another bash still gets its answers. A waiting worker uses no processor.

use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use axish_win32::runner::{send_and_wait_start, spawn_piped_in_job, SpawnedProcess};
use axish_win32::thread::SuspendedThread;

use crate::gitbash::{BashCall, SCRIPT_VAR};

/// Workers kept ready for one environment.
const PER_ENV: usize = 3;
/// Workers kept ready in total. The oldest one goes first.
const MAX_IDLE: usize = 9;
/// A worker that no call took for this long is killed.
const IDLE_LIMIT: Duration = Duration::from_secs(300);

/// Writes `R`, reads the folder, the `PWD` and `OLDPWD` of the caller and the script, then restores what a bash
/// started in that folder has. It writes `S` right before the script: without it nothing ran. It is
/// one line, so that bash numbers the lines of the script as it does with `-c`.
const BOOTSTRAP: &str = r#"builtin printf R; IFS= builtin read -r -d '' __d && IFS= builtin read -r -d '' __p && IFS= builtin read -r -d '' __o && IFS= builtin read -r -d '' __s || builtin exit 125; builtin cd -- "$__d" || builtin exit 125; if [[ $__p == /* && $__p -ef . ]]; then builtin cd -- "$__p"; fi; if [[ $__o && -d $__o ]]; then OLDPWD=$__o; else builtin unset OLDPWD; builtin declare -x OLDPWD; fi; SECONDS=0; builtin printf S; builtin exec </dev/null; eval "builtin unset __d __p __o __s; $__s""#;

#[derive(Clone, PartialEq, Eq)]
struct Key {
    program: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

struct Idle {
    key: Key,
    process: SpawnedProcess,
    main_thread: SuspendedThread,
}

#[derive(Default)]
struct Pool {
    /// Oldest first. Dropping a worker closes its Job Object, which kills it.
    idle: VecDeque<Idle>,
    /// Environments of the workers that are starting.
    starting: Vec<Key>,
    last_take: Option<Instant>,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static POOL: Mutex<Pool> = Mutex::new(Pool {
    idle: VecDeque::new(),
    starting: Vec::new(),
    last_take: None,
});
static REAPER: Once = Once::new();

fn pool() -> MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Only a process that serves many commands gains from waiting workers: the daemon.
pub(crate) fn enable() {
    ENABLED.store(true, Ordering::SeqCst);
}

/// Kills the waiting workers.
pub(crate) fn clear() {
    pool().idle.clear();
}

/// True when bash does something at start-up that a waiting worker cannot do for a later call.
fn needs_own_start(env: &BTreeMap<String, String>) -> bool {
    env.keys().any(|name| {
        name.starts_with("BASH_FUNC_")
            || [
                // These run a file at start-up.
                "BASH_ENV",
                "SSH_CLIENT",
                "SSH2_CLIENT",
                // These change how the start of the worker reads.
                "SHELLOPTS",
                "BASHOPTS",
                "POSIXLY_CORRECT",
                "TMOUT",
            ]
            .iter()
            .any(|v| name.eq_ignore_ascii_case(v))
    })
}

/// Hands `call` to a waiting worker and returns it once the script runs. `None`: the script did not
/// start, and the caller starts bash itself.
pub(crate) fn start(
    call: &BashCall,
    cwd: &Path,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Option<SpawnedProcess> {
    let folder = cwd.to_str()?;
    let drive = folder.as_bytes();
    if !ENABLED.load(Ordering::SeqCst)
        || call.stdin.is_some()
        || drive.len() < 3
        || drive[1] != b':'
        || !cwd.is_dir()
        || needs_own_start(&call.env)
    {
        return None;
    }
    let mut env = call.env.clone();
    let script = env.remove(SCRIPT_VAR)?;
    let value = |name: &str| env.get(name).map_or("", String::as_str);
    let fields = [folder, value("PWD"), value("OLDPWD"), &script];
    if fields.iter().any(|f| f.contains('\0')) {
        return None;
    }
    let request: Vec<u8> = fields
        .iter()
        .flat_map(|f| f.bytes().chain(std::iter::once(0)))
        .collect();
    let key = Key {
        program: call.program.clone(),
        args: call.args.clone(),
        env,
    };

    let worker = {
        let mut pool = pool();
        pool.last_take = Some(Instant::now());
        let found = pool.idle.iter().position(|w| w.key == key);
        found.and_then(|i| pool.idle.remove(i))
    };
    // The replacement starts before the script runs.
    replenish(key);
    let Idle {
        mut process,
        main_thread,
        ..
    } = worker?;
    // Resume after the write: the read must find the request when it looks.
    send_and_wait_start(&mut process, &request, deadline, cancel, || {
        main_thread.resume()
    })
    .then_some(process)
}

fn replenish(key: Key) {
    let missing = {
        let mut pool = pool();
        let have = pool.idle.iter().filter(|w| w.key == key).count()
            + pool.starting.iter().filter(|k| **k == key).count();
        let missing = PER_ENV.saturating_sub(have);
        for _ in 0..missing {
            pool.starting.push(key.clone());
        }
        missing
    };
    for _ in 0..missing {
        let key = key.clone();
        thread::spawn(move || {
            let worker = spawn(&key);
            let mut pool = pool();
            if let Some(i) = pool.starting.iter().position(|k| *k == key) {
                pool.starting.swap_remove(i);
            }
            // A failed start is not reported here: the next call starts bash itself and reports it.
            if let Ok((process, main_thread)) = worker {
                pool.idle.push_back(Idle {
                    key,
                    process,
                    main_thread,
                });
                while pool.idle.len() > MAX_IDLE {
                    pool.idle.pop_front();
                }
            }
        });
    }
    REAPER.call_once(|| {
        thread::spawn(|| loop {
            thread::sleep(Duration::from_secs(15));
            let mut pool = pool();
            if pool.last_take.is_some_and(|t| t.elapsed() >= IDLE_LIMIT) {
                pool.idle.clear();
            }
        });
    });
}

fn spawn(key: &Key) -> std::io::Result<(SpawnedProcess, SuspendedThread)> {
    // The folder of bash.exe: nobody deletes it while bash.exe runs.
    let home = Path::new(&key.program)
        .parent()
        .map_or_else(env::temp_dir, Path::to_path_buf);
    // The same command line as a normal call; the bootstrap travels where the script would.
    let mut env = key.env.clone();
    env.insert(SCRIPT_VAR.to_string(), BOOTSTRAP.to_string());
    let mut process =
        spawn_piped_in_job(&key.program, &key.args, Some(&home), Some(&env), true, true)?;
    let mut ready = [0u8];
    process.stdout.read_exact(&mut ready)?;
    if ready != *b"R" {
        return Err(std::io::Error::other("bash worker did not report ready"));
    }
    // Time to enter the read. A worker suspended before it only loses the gain.
    thread::sleep(Duration::from_millis(5));
    let main_thread = SuspendedThread::main_of(process.process.pid())?;
    Ok((process, main_thread))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitbash;
    use axish_win32::runner::finish_process;

    /// Runs `script` in a waiting worker; `None` when the pool had none.
    fn warm(script: &str, cwd: &Path, vars: &BTreeMap<String, String>) -> Option<(i32, String)> {
        let call = gitbash::bash_call(&gitbash::git_root()?, script, vars);
        let deadline = Instant::now() + Duration::from_secs(20);
        let worker = start(&call, cwd, deadline, None)?;
        let mut result = finish_process(worker, None, Duration::from_secs(20), None);
        let out = result.stdout.to_vec();
        Some((result.exit_code, String::from_utf8_lossy(&out).into_owned()))
    }

    fn wait_warm(script: &str, cwd: &Path, vars: &BTreeMap<String, String>) -> (i32, String) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(found) = warm(script, cwd, vars) {
                return found;
            }
            assert!(Instant::now() < deadline, "no worker became ready");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_waiting_worker_takes_the_folder_and_environment_of_its_call() {
        if gitbash::git_root().is_none() {
            return;
        }
        enable();
        let base = env::temp_dir().join(format!("axish-bashpool-{}", std::process::id()));
        let (first, second) = (base.join("first dir"), base.join("second é"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let mut vars: BTreeMap<String, String> = env::vars().collect();
        vars.insert("WHO".to_string(), "one".to_string());
        vars.insert("OLDPWD".to_string(), first.display().to_string());
        // SECONDS is read first: a `basename` that crosses a second boundary would turn 0 into 1.
        let script = r#"s=$SECONDS; echo "$WHO|$(basename "$PWD")|$(basename "$OLDPWD")|$s"; cat; echo "[$__s$__d]"; exit 3"#;
        let expected = |who: &str, dir: &str| (3, format!("{who}|{dir}|first dir|0\n[]\n"));

        assert_eq!(
            wait_warm(script, &first, &vars),
            expected("one", "first dir")
        );
        assert_eq!(
            wait_warm(script, &second, &vars),
            expected("one", "second é")
        );
        // A waiting worker keeps none of the folders that it served locked.
        std::fs::remove_dir(&second).unwrap();
        vars.insert("WHO".to_string(), "two".to_string());
        assert_eq!(
            wait_warm(script, &first, &vars),
            expected("two", "first dir")
        );
        clear();
        std::fs::remove_dir_all(&base).unwrap();
    }
}
