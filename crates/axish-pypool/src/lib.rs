use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use axish_core::env_policy::ShellEnvironmentPolicy;
use axish_win32::runner::{
    finish_process_or_yield, resolve_program, spawn_piped_in_job, ExecResult, ProcessOutcome,
    SpawnedProcess,
};
use serde::Serialize;

const WORKER_PY: &str = include_str!("../worker.py");
const DEFAULT_POOL_SIZE: usize = 5;
const DEFAULT_IDLE_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonProgram {
    /// `python -c "..."`
    Code(String),
    /// `python script.py`
    File(String),
    /// `python -`, or `python` with a script on stdin
    Stdin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonJob {
    /// The interpreter as typed: `python`, `venv/Scripts/python.exe`.
    pub python: String,
    /// Interpreter flags such as `-I`. A worker starts with them, so they mean what they mean in a
    /// normal run.
    pub flags: Vec<String>,
    pub program: PythonProgram,
    /// `sys.argv`
    pub argv: Vec<String>,
}

/// Parses `python ...` arguments into a job for a warm worker, or returns `None` when the real
/// `python.exe` must run.
pub fn parse_python_fastpath(python: &str, args: &[String], has_stdin: bool) -> Option<PythonJob> {
    let is_plain_flag = |a: &&String| {
        a.len() > 1 && a.starts_with('-') && a[1..].bytes().all(|b| b"IBuEsS".contains(&b))
    };
    let count = args.iter().take_while(is_plain_flag).count();
    let (flags, rest) = args.split_at(count);
    let (program, argv) = match rest {
        [] if has_stdin => (PythonProgram::Stdin, vec![String::new()]),
        [dash, ..] if dash == "-" && has_stdin => (PythonProgram::Stdin, rest.to_vec()),
        [flag, code, extra @ ..] if flag == "-c" => {
            let mut argv = vec![flag.clone()];
            argv.extend_from_slice(extra);
            (PythonProgram::Code(code.clone()), argv)
        }
        [file, ..] if !file.starts_with('-') => (PythonProgram::File(file.clone()), rest.to_vec()),
        _ => return None,
    };
    Some(PythonJob {
        python: python.to_string(),
        flags: flags.to_vec(),
        program,
        argv,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvKey {
    pub python_exe: PathBuf,
    pub virtual_env: String,
    pub python_path: String,
    pub flags: Vec<String>,
}

impl EnvKey {
    /// `python` is the program as typed. PATH decides, as for any other command: an activated
    /// virtual environment is first in it.
    pub fn resolve(
        python: &str,
        cwd: &Path,
        env: &BTreeMap<String, String>,
        flags: &[String],
    ) -> Option<Self> {
        Some(Self {
            python_exe: resolve_program(python, Some(cwd), Some(env))?,
            virtual_env: env.get("VIRTUAL_ENV").cloned().unwrap_or_default(),
            python_path: env.get("PYTHONPATH").cloned().unwrap_or_default(),
            flags: flags.to_vec(),
        })
    }
}

/// A process that waits for its job. Dropping it closes its Job Object, which kills it.
struct WarmWorker {
    process: SpawnedProcess,
    /// Uppercased key -> (original key, value) representing the worker's startup environment.
    base_env: BTreeMap<String, (String, String)>,
}

#[derive(Serialize)]
struct WorkerRequest<'a> {
    mode: &'a str,
    target: &'a str,
    argv: &'a [String],
    cwd: &'a str,
    env_set: BTreeMap<String, String>,
    env_unset: Vec<String>,
}

#[derive(Clone)]
pub struct PythonPool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    pool_size: usize,
    idle_timeout: Duration,
    env_policy: RwLock<ShellEnvironmentPolicy>,
    policy_generation: AtomicU64,
    buckets: Mutex<HashMap<EnvKey, VecDeque<WarmWorker>>>,
    /// Workers to keep ready per key. A call that finds none adds one, so a single agent keeps one
    /// process and a burst grows the pool up to `pool_size`.
    targets: Mutex<HashMap<EnvKey, usize>>,
    inflight_spawns: Mutex<HashMap<EnvKey, usize>>,
    last_used: Mutex<Instant>,
}

/// Computes incremental `env_set` and `env_unset` relative to a worker's baseline environment,
/// matching Windows environment keys case-insensitively.
pub fn compute_env_delta(
    base_upper: &BTreeMap<String, (String, String)>,
    target: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut target_upper = BTreeMap::<String, (&str, &str)>::new();
    let mut env_set = BTreeMap::new();

    for (k, v) in target {
        let upper = k.to_ascii_uppercase();
        target_upper.insert(upper.clone(), (k.as_str(), v.as_str()));
        let unchanged = base_upper
            .get(&upper)
            .is_some_and(|(_, base_val)| base_val == v);
        if !unchanged {
            env_set.insert(k.clone(), v.clone());
        }
    }

    let mut env_unset = Vec::new();
    for (upper, (orig_k, _)) in base_upper {
        if !target_upper.contains_key(upper) && upper != "PYTHONUTF8" && upper != "PYTHONIOENCODING"
        {
            env_unset.push(orig_k.clone());
        }
    }

    (env_set, env_unset)
}

impl PythonPool {
    pub fn new(pool_size: usize) -> std::io::Result<Self> {
        Self::new_with_policy(pool_size, ShellEnvironmentPolicy::default())
    }

    pub fn new_with_policy(
        pool_size: usize,
        env_policy: ShellEnvironmentPolicy,
    ) -> std::io::Result<Self> {
        let prewarm = std::env::var("AXISH_PYPOOL_PREWARM").as_deref() == Ok("1");
        let idle_secs = std::env::var("AXISH_PYPOOL_IDLE_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_IDLE_SECS);
        Self::with_config_and_policy(
            pool_size,
            prewarm,
            Duration::from_secs(idle_secs),
            env_policy,
        )
    }

    pub fn with_config(
        pool_size: usize,
        prewarm: bool,
        idle_timeout: Duration,
    ) -> std::io::Result<Self> {
        Self::with_config_and_policy(
            pool_size,
            prewarm,
            idle_timeout,
            ShellEnvironmentPolicy::default(),
        )
    }

    pub fn with_config_and_policy(
        pool_size: usize,
        prewarm: bool,
        idle_timeout: Duration,
        env_policy: ShellEnvironmentPolicy,
    ) -> std::io::Result<Self> {
        let pool = Self {
            inner: Arc::new(PoolInner {
                pool_size: pool_size.max(1),
                idle_timeout,
                env_policy: RwLock::new(env_policy),
                policy_generation: AtomicU64::new(0),
                buckets: Mutex::new(HashMap::new()),
                targets: Mutex::new(HashMap::new()),
                inflight_spawns: Mutex::new(HashMap::new()),
                last_used: Mutex::new(Instant::now()),
            }),
        };

        // Elastic reaper: scales pool down to 0 after idle_timeout with zero I/O when empty
        {
            let weak = Arc::downgrade(&pool.inner);
            let check_every =
                (idle_timeout / 4).clamp(Duration::from_millis(25), Duration::from_secs(30));
            thread::spawn(move || loop {
                thread::sleep(check_every);
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                if inner.last_used.lock().unwrap().elapsed() >= inner.idle_timeout {
                    let mut buckets = inner.buckets.lock().unwrap();
                    if !buckets.is_empty() {
                        buckets.clear();
                    }
                    inner.targets.lock().unwrap().clear();
                }
            });
        }

        // Lazy by default (0 workers until first Python call), unless AXISH_PYPOOL_PREWARM=1
        if prewarm {
            let pool_bg = pool.clone();
            thread::spawn(move || {
                let policy = pool_bg.inner.env_policy.read().unwrap().clone();
                let host_env: BTreeMap<String, String> = std::env::vars().collect();
                let default_env = policy.apply(&host_env, None);
                if let Some(key) = EnvKey::resolve("python", Path::new("."), &default_env, &[]) {
                    pool_bg.replenish_count(key, 1);
                }
            });
        }

        Ok(pool)
    }

    pub fn with_default_size() -> std::io::Result<Self> {
        Self::with_default_size_and_policy(ShellEnvironmentPolicy::default())
    }

    pub fn with_default_size_and_policy(
        env_policy: ShellEnvironmentPolicy,
    ) -> std::io::Result<Self> {
        let size = std::env::var("AXISH_PYPOOL_SIZE")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(|n| n.clamp(1, 32))
            .unwrap_or(DEFAULT_POOL_SIZE);
        Self::new_with_policy(size, env_policy)
    }

    /// Updates the environment policy for newly spawned warm workers and recycles all idle warm
    /// workers so no worker retains a stale environment from an earlier policy.
    pub fn update_env_policy(&self, policy: ShellEnvironmentPolicy) {
        {
            let mut guard = self.inner.env_policy.write().unwrap();
            if *guard == policy {
                return;
            }
            *guard = policy;
        }
        self.inner.policy_generation.fetch_add(1, Ordering::SeqCst);
        let mut buckets = self.inner.buckets.lock().unwrap();
        buckets.clear();
        self.inner.targets.lock().unwrap().clear();
    }

    pub fn warm_count(&self, key: &EnvKey) -> usize {
        self.inner
            .buckets
            .lock()
            .unwrap()
            .get(key)
            .map_or(0, VecDeque::len)
    }

    pub fn total_warm_count(&self) -> usize {
        self.inner
            .buckets
            .lock()
            .unwrap()
            .values()
            .map(VecDeque::len)
            .sum()
    }

    fn replenish_count(&self, key: EnvKey, target_size: usize) {
        let target = target_size.min(self.inner.pool_size);
        let missing = {
            let buckets = self.inner.buckets.lock().unwrap();
            let ready_count = buckets.get(&key).map_or(0, VecDeque::len);
            let mut inflight = self.inner.inflight_spawns.lock().unwrap();
            let cur_inflight = *inflight.get(&key).unwrap_or(&0);
            let total = ready_count + cur_inflight;
            if total >= target {
                0
            } else {
                let need = target - total;
                *inflight.entry(key.clone()).or_insert(0) += need;
                need
            }
        };
        if missing > 0 {
            *self.inner.last_used.lock().unwrap() = Instant::now();
        }

        for _ in 0..missing {
            let pool = self.clone();
            let k = key.clone();
            let spawn_gen = self.inner.policy_generation.load(Ordering::SeqCst);
            let policy = self.inner.env_policy.read().unwrap().clone();
            thread::spawn(move || {
                let worker = spawn_warm_worker(&k, &policy);
                {
                    let mut inflight = pool.inner.inflight_spawns.lock().unwrap();
                    if let Some(c) = inflight.get_mut(&k) {
                        *c = c.saturating_sub(1);
                    }
                }
                if let Ok(w) = worker {
                    let mut buckets = pool.inner.buckets.lock().unwrap();
                    if pool.inner.policy_generation.load(Ordering::SeqCst) == spawn_gen {
                        buckets.entry(k).or_default().push_back(w);
                    }
                }
            });
        }
    }

    /// Runs the job in a warm worker. `None` means that it did not start, so the caller may run
    /// the real `python.exe`.
    pub fn try_execute(
        &self,
        job: &PythonJob,
        cwd: &Path,
        env: &BTreeMap<String, String>,
        stdin_data: Option<&[u8]>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Option<ExecResult> {
        match self.try_execute_or_yield(job, cwd, env, stdin_data, timeout, cancel, true)? {
            ProcessOutcome::Finished(result) => Some(result),
            ProcessOutcome::Yielded(_) => {
                unreachable!("kill_on_timeout = true never yields a running process")
            }
        }
    }

    /// Like [`Self::try_execute`], but when `kill_on_timeout` is false and the script is still running
    /// when `timeout` elapses, returns [`ProcessOutcome::Yielded`] with the live Python worker
    /// process instead of killing it.
    #[allow(clippy::too_many_arguments)]
    pub fn try_execute_or_yield(
        &self,
        job: &PythonJob,
        cwd: &Path,
        env: &BTreeMap<String, String>,
        stdin_data: Option<&[u8]>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
        kill_on_timeout: bool,
    ) -> Option<ProcessOutcome> {
        let (mode, target) = match &job.program {
            PythonProgram::Code(code) => ("code", code.as_str()),
            // Python reports a missing script itself, and it also runs folders and zip files.
            PythonProgram::File(path) if cwd.join(path).is_file() && !path.ends_with(".pyz") => {
                ("file", path.as_str())
            }
            PythonProgram::File(_) => return None,
            PythonProgram::Stdin => ("stdin", ""),
        };
        *self.inner.last_used.lock().unwrap() = Instant::now();
        let key = EnvKey::resolve(&job.python, cwd, env, &job.flags)?;
        let worker = {
            let mut buckets = self.inner.buckets.lock().unwrap();
            buckets.get_mut(&key).and_then(VecDeque::pop_front)
        };
        let target_count = {
            let mut targets = self.inner.targets.lock().unwrap();
            let count = targets.entry(key.clone()).or_insert(0);
            if worker.is_none() {
                *count = (*count + 1).min(self.inner.pool_size);
            }
            *count
        };
        // Start the replacement before the program runs.
        self.replenish_count(key, target_count);
        let worker = worker?;

        let (env_set, env_unset) = compute_env_delta(&worker.base_env, env);
        // The interpreter reads these at start-up, so a waiting worker has missed them.
        if env_set.keys().any(|k| is_startup_variable(k)) {
            return None;
        }
        let request = serde_json::to_vec(&WorkerRequest {
            mode,
            target,
            argv: &job.argv,
            cwd: &cwd.to_string_lossy(),
            env_set,
            env_unset,
        })
        .ok()?;
        let mut input = u32::try_from(request.len()).ok()?.to_le_bytes().to_vec();
        input.extend_from_slice(&request);
        input.extend_from_slice(stdin_data.unwrap_or(&[]));

        let outcome = finish_process_or_yield(
            worker.process,
            Some(&input),
            timeout,
            cancel,
            kill_on_timeout,
            false,
        );
        *self.inner.last_used.lock().unwrap() = Instant::now();
        match outcome {
            ProcessOutcome::Finished(mut result) => {
                // The first byte of stdout tells that the program started. A worker that died
                // before that did nothing; any other outcome is the outcome of the program.
                if !result.stdout.strip_leading_byte(b'S') && !result.timed_out && !result.cancelled
                {
                    return None;
                }
                Some(ProcessOutcome::Finished(result))
            }
            ProcessOutcome::Yielded(yielded) => {
                let _ = yielded.capture.strip_leading_stdout_byte(b'S');
                Some(ProcessOutcome::Yielded(yielded))
            }
        }
    }
}

fn is_startup_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("PYTHON") && name != "PYTHONUTF8" && name != "PYTHONIOENCODING"
}

fn filter_worker_base_env(
    host_env: &BTreeMap<String, String>,
    key: &EnvKey,
    policy: &ShellEnvironmentPolicy,
) -> BTreeMap<String, (String, String)> {
    let filtered = policy.apply(host_env, None);
    let mut base = BTreeMap::new();
    for (k, v) in filtered {
        base.insert(k.to_ascii_uppercase(), (k, v));
    }
    base.insert(
        "PYTHONUTF8".to_string(),
        ("PYTHONUTF8".to_string(), "1".to_string()),
    );
    base.insert(
        "PYTHONIOENCODING".to_string(),
        ("PYTHONIOENCODING".to_string(), "utf-8".to_string()),
    );
    if !key.virtual_env.is_empty() {
        base.insert(
            "VIRTUAL_ENV".to_string(),
            ("VIRTUAL_ENV".to_string(), key.virtual_env.clone()),
        );
    }
    if !key.python_path.is_empty() {
        base.insert(
            "PYTHONPATH".to_string(),
            ("PYTHONPATH".to_string(), key.python_path.clone()),
        );
    }
    base
}

fn capture_worker_base_env(
    key: &EnvKey,
    policy: &ShellEnvironmentPolicy,
) -> BTreeMap<String, (String, String)> {
    let host_env: BTreeMap<String, String> = std::env::vars().collect();
    filter_worker_base_env(&host_env, key, policy)
}

fn spawn_warm_worker(key: &EnvKey, policy: &ShellEnvironmentPolicy) -> std::io::Result<WarmWorker> {
    let base_env = capture_worker_base_env(key, policy);
    let env = base_env.values().cloned().collect();

    let mut args = key.flags.clone();
    // As an argument the code always matches this build. A shared file would not: another version
    // of axish can run at the same time.
    args.extend(["-c".to_string(), WORKER_PY.to_string()]);
    let mut process = spawn_piped_in_job(
        &key.python_exe.to_string_lossy(),
        &args,
        None,
        Some(&env),
        true,
        true,
    )?;
    let mut ready = [0u8];
    process.stdout.read_exact(&mut ready)?;
    if ready != *b"R" {
        return Err(std::io::Error::other("worker did not report ready"));
    }
    Ok(WarmWorker { process, base_env })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn fastpath_parser_accepts_code_script_and_stdin_with_plain_flags() {
        let job = |flags: &[&str], program, argv: &[&str]| {
            Some(PythonJob {
                python: "python".into(),
                flags: words(flags),
                program,
                argv: words(argv),
            })
        };
        let parse = |args: &[&str], stdin| parse_python_fastpath("python", &words(args), stdin);
        assert_eq!(
            parse(&["-c", "print(1)", "a"], false),
            job(&[], PythonProgram::Code("print(1)".into()), &["-c", "a"])
        );
        assert_eq!(
            parse(&["-I", "-B", "x.py", "--flag"], false),
            job(
                &["-I", "-B"],
                PythonProgram::File("x.py".into()),
                &["x.py", "--flag"]
            )
        );
        assert_eq!(
            parse(&["-I", "-", "a"], true),
            job(&["-I"], PythonProgram::Stdin, &["-", "a"])
        );
        assert_eq!(parse(&[], true), job(&[], PythonProgram::Stdin, &[""]));
        for args in [
            &["-m", "pip"][..],
            &["--version"],
            &["-X", "dev", "x.py"],
            &[],
            &["-"],
        ] {
            assert_eq!(parse(args, false), None, "{args:?}");
        }
    }

    #[test]
    fn env_key_isolates_pythonpath_and_flags() {
        let env = |path: &str| BTreeMap::from([("PYTHONPATH".to_string(), path.to_string())]);
        let key = |path, flags| {
            EnvKey::resolve("python", Path::new("."), &env(path), &words(flags)).expect("python")
        };
        assert_ne!(key("C:\\projA", &[]), key("C:\\projB", &[]));
        assert_ne!(key("C:\\projA", &[]), key("C:\\projA", &["-I"]));
    }

    #[test]
    fn env_delta_only_emits_changed_and_removed_keys_case_insensitively() {
        let mut base = BTreeMap::new();
        base.insert("PATH".into(), ("Path".into(), "C:\\Windows".into()));
        base.insert("KEEP".into(), ("KEEP".into(), "same".into()));
        base.insert("REMOVE_ME".into(), ("REMOVE_ME".into(), "gone".into()));

        let mut target = BTreeMap::new();
        target.insert("PATH".into(), "C:\\Windows".into());
        target.insert("KEEP".into(), "same".into());
        target.insert("ADDED".into(), "val".into());

        let (set, unset) = compute_env_delta(&base, &target);
        assert_eq!(set.len(), 1);
        assert_eq!(set.get("ADDED").map(String::as_str), Some("val"));
        assert_eq!(unset, vec!["REMOVE_ME".to_string()]);
    }

    /// Runs `args` in a warm worker of `pool`, started first when there is none.
    fn run_warm(
        pool: &PythonPool,
        dir: &Path,
        args: &[&str],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> ExecResult {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let job = parse_python_fastpath("python", &words(args), stdin.is_some()).expect("warm job");
        let key = EnvKey::resolve("python", dir, &env, &job.flags).expect("python");
        if pool.warm_count(&key) == 0 {
            let policy = pool.inner.env_policy.read().unwrap().clone();
            let worker = spawn_warm_worker(&key, &policy).expect("worker starts");
            let mut buckets = pool.inner.buckets.lock().unwrap();
            buckets.entry(key).or_default().push_back(worker);
        }
        let stdin = stdin.map(str::as_bytes);
        pool.try_execute(&job, dir, &env, stdin, timeout, None)
            .expect("ran in the warm worker")
    }

    /// Each expected value is what `python.exe` itself prints and returns.
    #[test]
    fn warm_worker_behaves_like_a_normal_python_process() {
        let dir = std::env::temp_dir().join(format!("axish-py-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("localmod.py"), "X = 41\n").unwrap();
        fs::write(dir.join("sub/side.py"), "Z = 3\n").unwrap();
        fs::write(
            dir.join("sub/main.py"),
            "import sys, side, os\nprint(side.Z, __name__, os.path.basename(__file__), sys.argv[1:])\n",
        )
        .unwrap();
        let pool = PythonPool::with_config(1, false, Duration::from_secs(60)).expect("pool");
        let cases: &[(&[&str], Option<&str>, i32, &str)] = &[
            (&["-c", "import localmod; print(localmod.X)"], None, 0, "41"),
            (&["sub/main.py", "a"], None, 0, "3 __main__ main.py ['a']"),
            (&["-"], Some("import sys\nprint(sys.argv, sys.stdin.read())"), 0, "['-']"),
            (&["-I", "-c", "import sys; print(sys.flags.isolated, '' in sys.path)"], None, 0, "1 False"),
            (&["-c", "print(input())"], Some("typed\n"), 0, "typed"),
            (&["-c", "import threading as t, time\nt.Thread(target=lambda: (time.sleep(.2), print('late'))).start()"], None, 0, "late"),
            (&["-c", "import atexit; atexit.register(print, 'bye'); print('hi')"], None, 0, "hi\nbye"),
            (&["-c", "import subprocess; subprocess.run(['cmd', '/c', 'echo child'])"], None, 0, "child"),
            (&["-c", "import sys; sys.exit(3)"], None, 3, ""),
        ];
        for (args, stdin, code, stdout) in cases {
            let mut res = run_warm(&pool, &dir, args, *stdin, Duration::from_secs(10));
            let out = res.stdout.to_string_lossy().replace('\r', "");
            let err = res.stderr.to_string_lossy();
            assert_eq!(
                (res.exit_code, out.trim_end()),
                (*code, *stdout),
                "{args:?} {err}"
            );
        }

        let mut res = run_warm(&pool, &dir, &["-c", "1/0"], None, Duration::from_secs(10));
        let err = res.stderr.to_string_lossy();
        assert_eq!(res.exit_code, 1);
        assert!(
            !err.contains("worker.py") && err.contains("ZeroDivisionError"),
            "{err}"
        );

        // A program that skips the shutdown still ran once and keeps its exit code.
        let once = "import os\nopen('ran.txt', 'a').write('x')\nos._exit(4)";
        let res = run_warm(&pool, &dir, &["-c", once], None, Duration::from_secs(10));
        assert_eq!(res.exit_code, 4);
        assert_eq!(
            fs::read_to_string(dir.join("ran.txt")).unwrap_or_default(),
            "x"
        );

        let slow = "import time; print('partial', flush=True); time.sleep(30)";
        let mut res = run_warm(
            &pool,
            &dir,
            &["-c", slow],
            None,
            Duration::from_millis(1500),
        );
        assert!(res.timed_out);
        assert_eq!(res.stdout.to_string_lossy().trim(), "partial");
        drop(pool);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pool_keeps_one_worker_grows_on_a_miss_and_shrinks_when_idle() {
        let pool =
            PythonPool::with_config(5, false, Duration::from_millis(900)).expect("pool init");
        assert_eq!(pool.total_warm_count(), 0, "pool must start lazy at 0");
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let job = parse_python_fastpath("python", &words(&["-c", "pass"]), false).unwrap();
        let key = EnvKey::resolve("python", Path::new("."), &env, &[]).expect("python");
        let miss = || {
            let run = pool.try_execute(
                &job,
                Path::new("."),
                &env,
                None,
                Duration::from_secs(5),
                None,
            );
            (run.is_none(), pool.inner.targets.lock().unwrap()[&key])
        };
        assert_eq!(miss(), (true, 1));
        assert_eq!(miss(), (true, 2));

        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.warm_count(&key) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pool.warm_count(&key) > 0, "worker did not warm up in time");
        while pool.total_warm_count() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            pool.total_warm_count(),
            0,
            "pool did not shrink to 0 after idle"
        );
    }

    /// Runs `args` in a warm worker of `pool` via `try_execute_or_yield`, starting one first when
    /// none is ready.
    fn run_warm_or_yield(
        pool: &PythonPool,
        dir: &Path,
        args: &[&str],
        stdin: Option<&str>,
        timeout: Duration,
        kill_on_timeout: bool,
    ) -> ProcessOutcome {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let job = parse_python_fastpath("python", &words(args), stdin.is_some()).expect("warm job");
        let key = EnvKey::resolve("python", dir, &env, &job.flags).expect("python");
        if pool.warm_count(&key) == 0 {
            let policy = pool.inner.env_policy.read().unwrap().clone();
            let worker = spawn_warm_worker(&key, &policy).expect("worker starts");
            let mut buckets = pool.inner.buckets.lock().unwrap();
            buckets.entry(key).or_default().push_back(worker);
        }
        let stdin = stdin.map(str::as_bytes);
        pool.try_execute_or_yield(&job, dir, &env, stdin, timeout, None, kill_on_timeout)
            .expect("ran in the warm worker")
    }

    #[test]
    fn try_execute_or_yield_respects_kill_on_timeout() {
        let pool = PythonPool::with_config(1, false, Duration::from_secs(60)).expect("pool");
        let dir = Path::new(".");

        let ProcessOutcome::Finished(mut res) = run_warm_or_yield(
            &pool,
            dir,
            &["-c", "print('kill-fast')"],
            None,
            Duration::from_secs(10),
            true,
        ) else {
            panic!("expected fast script with kill_on_timeout=true to finish");
        };
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert_eq!(res.stdout.to_string_lossy().trim(), "kill-fast");

        let slow = "import time; print('partial', flush=True); time.sleep(30)";
        let ProcessOutcome::Finished(mut res) = run_warm_or_yield(
            &pool,
            dir,
            &["-c", slow],
            None,
            Duration::from_millis(1500),
            true,
        ) else {
            panic!("expected slow script with kill_on_timeout=true to finish timed out");
        };
        assert!(res.timed_out);
        assert_eq!(res.stdout.to_string_lossy().trim(), "partial");

        let ProcessOutcome::Finished(mut res) = run_warm_or_yield(
            &pool,
            dir,
            &["-c", "print('yield-fast')"],
            None,
            Duration::from_secs(10),
            false,
        ) else {
            panic!("expected fast script with kill_on_timeout=false to finish");
        };
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert_eq!(res.stdout.to_string_lossy().trim(), "yield-fast");

        let ProcessOutcome::Yielded(yielded) = run_warm_or_yield(
            &pool,
            dir,
            &[
                "-c",
                "import time; print('alive', flush=True); time.sleep(30)",
            ],
            None,
            Duration::from_millis(1500),
            false,
        ) else {
            panic!("expected slow script with kill_on_timeout=false to yield");
        };
        assert!(
            !yielded.process.wait_ms(0),
            "yielded worker should still be running"
        );
        drop(yielded.stdin);
        drop(yielded.process);
        drop(yielded.job);
        for handle in yielded.io_threads {
            let _ = handle.join();
        }
        let (mut stdout, _stderr) = yielded.capture.take_spill_buffers();
        assert_eq!(stdout.to_string_lossy().trim(), "alive");
    }

    #[test]
    fn worker_base_env_filters_secrets_and_policy_update_recycles_workers() {
        let host = BTreeMap::from([
            ("PATH".to_string(), r"C:\Windows\System32".to_string()),
            ("OPENAI_API_KEY".to_string(), "sk-secret".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp-secret".to_string()),
            (
                "AWS_SECRET_ACCESS_KEY".to_string(),
                "aws-secret".to_string(),
            ),
            ("SAFE_VAR".to_string(), "ok".to_string()),
        ]);
        let key = EnvKey {
            python_exe: PathBuf::from("python.exe"),
            virtual_env: String::new(),
            python_path: String::new(),
            flags: Vec::new(),
        };
        let base = filter_worker_base_env(&host, &key, &ShellEnvironmentPolicy::default());
        assert!(base.contains_key("PATH"));
        assert!(base.contains_key("SAFE_VAR"));
        assert!(base.contains_key("PYTHONUTF8"));
        assert!(!base.contains_key("OPENAI_API_KEY"));
        assert!(!base.contains_key("GITHUB_TOKEN"));
        assert!(!base.contains_key("AWS_SECRET_ACCESS_KEY"));

        // Verify policy update clears idle warm workers and bumps generation.
        let pool = PythonPool::with_config(2, false, Duration::from_secs(60)).expect("pool init");
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let job = parse_python_fastpath("python", &words(&["-c", "pass"]), false).unwrap();
        let env_key = EnvKey::resolve("python", Path::new("."), &env, &[]).expect("python");
        let _ = pool.try_execute(
            &job,
            Path::new("."),
            &env,
            None,
            Duration::from_secs(5),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.warm_count(&env_key) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pool.warm_count(&env_key) > 0, "worker did not warm up");

        let mut next_policy = ShellEnvironmentPolicy::default();
        next_policy.exclude.push("CUSTOM_*".to_string());
        pool.update_env_policy(next_policy);
        assert_eq!(
            pool.total_warm_count(),
            0,
            "idle warm workers must be recycled after policy update"
        );
    }
}
