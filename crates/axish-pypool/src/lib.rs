use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use axish_core::axi::default_data_dir;
use axish_win32::job::JobGuard;
use axish_win32::runner::{resolve_real_binary, spawn_piped_in_job, ProcessHandle};
use serde::{Deserialize, Serialize};

const WORKER_PY: &str = include_str!("../worker.py");
const DEFAULT_POOL_SIZE: usize = 5;
const DEFAULT_IDLE_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonJob {
    Code { code: String, argv: Vec<String> },
    File { path: String, argv: Vec<String> },
}

/// Parses `python ...` CLI arguments into a fast-path job, or returns `None` to fall back
/// to the real `python.exe` binary.
pub fn parse_python_fastpath(args: &[String]) -> Option<PythonJob> {
    if args.is_empty() {
        return None;
    }
    let first = args[0].as_str();
    if first == "-c" {
        let code = args.get(1)?.clone();
        let mut argv = vec!["-c".to_string()];
        argv.extend(args[2..].iter().cloned());
        return Some(PythonJob::Code { code, argv });
    }
    if first.starts_with('-') {
        return None;
    }
    Some(PythonJob::File {
        path: first.to_string(),
        argv: args.to_vec(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvKey {
    pub python_exe: PathBuf,
    pub virtual_env: String,
    pub python_path: String,
}

impl EnvKey {
    pub fn resolve(env: &BTreeMap<String, String>) -> Option<Self> {
        let venv = env.get("VIRTUAL_ENV").cloned().unwrap_or_default();
        let python_path = env.get("PYTHONPATH").cloned().unwrap_or_default();
        if !venv.is_empty() {
            let candidate = Path::new(&venv).join("Scripts").join("python.exe");
            if candidate.is_file() {
                return Some(Self {
                    python_exe: candidate,
                    virtual_env: venv,
                    python_path,
                });
            }
        }
        let exe = resolve_real_binary("python")?;
        Some(Self {
            python_exe: exe,
            virtual_env: venv,
            python_path,
        })
    }
}

struct WarmWorker {
    process: ProcessHandle,
    job: Arc<JobGuard>,
    stdin: File,
    stdout: BufReader<File>,
    /// Uppercased key -> (original key, value) representing the worker's startup environment.
    base_env: BTreeMap<String, (String, String)>,
}

impl Drop for WarmWorker {
    fn drop(&mut self) {
        let _ = self.job.terminate_tree(0);
        let _ = self.process.wait_ms(200);
    }
}

#[derive(Serialize)]
struct WorkerRequest<'a> {
    mode: &'a str,
    target: &'a str,
    argv: &'a [String],
    cwd: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env_set: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    env_unset: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdin_b64: Option<String>,
}

#[derive(Deserialize)]
struct WorkerReady {
    ready: bool,
}

#[derive(Deserialize)]
struct WorkerResponse {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

#[derive(Debug, Clone)]
pub struct PyExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u128,
}

#[derive(Clone)]
pub struct PythonPool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    pool_size: usize,
    idle_timeout: Duration,
    worker_script: PathBuf,
    buckets: Mutex<HashMap<EnvKey, VecDeque<WarmWorker>>>,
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
        if !target_upper.contains_key(upper)
            && upper != "PYTHONUTF8"
            && upper != "PYTHONIOENCODING"
            && upper != "PYTHONDONTWRITEBYTECODE"
        {
            env_unset.push(orig_k.clone());
        }
    }

    (env_set, env_unset)
}

impl PythonPool {
    pub fn new(pool_size: usize) -> std::io::Result<Self> {
        let prewarm = std::env::var("AXISH_PYPOOL_PREWARM").as_deref() == Ok("1");
        let idle_secs = std::env::var("AXISH_PYPOOL_IDLE_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_IDLE_SECS);
        Self::with_config(pool_size, prewarm, Duration::from_secs(idle_secs))
    }

    pub fn with_config(
        pool_size: usize,
        prewarm: bool,
        idle_timeout: Duration,
    ) -> std::io::Result<Self> {
        let data_dir = default_data_dir();
        fs::create_dir_all(&data_dir)?;
        let worker_script = data_dir.join("worker.py");
        let needs_write = match fs::read_to_string(&worker_script) {
            Ok(existing) => existing != WORKER_PY,
            Err(_) => true,
        };
        if needs_write {
            fs::write(&worker_script, WORKER_PY)?;
        }

        let pool = Self {
            inner: Arc::new(PoolInner {
                pool_size: pool_size.max(1),
                idle_timeout,
                worker_script,
                buckets: Mutex::new(HashMap::new()),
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
                }
            });
        }

        // Lazy by default (0 workers until first Python call), unless AXISH_PYPOOL_PREWARM=1
        if prewarm {
            let pool_bg = pool.clone();
            thread::spawn(move || {
                let default_env: BTreeMap<String, String> = std::env::vars().collect();
                if let Some(key) = EnvKey::resolve(&default_env) {
                    pool_bg.replenish_count(key, 1);
                }
            });
        }

        Ok(pool)
    }

    pub fn with_default_size() -> std::io::Result<Self> {
        let size = std::env::var("AXISH_PYPOOL_SIZE")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(|n| n.clamp(1, 32))
            .unwrap_or(DEFAULT_POOL_SIZE);
        Self::new(size)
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

    pub fn ensure_replenished(&self, key: EnvKey) {
        self.replenish_count(key, self.inner.pool_size);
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
            thread::spawn(move || {
                let worker = spawn_warm_worker(&k, &pool.inner.worker_script);
                {
                    let mut inflight = pool.inner.inflight_spawns.lock().unwrap();
                    if let Some(c) = inflight.get_mut(&k) {
                        *c = c.saturating_sub(1);
                    }
                }
                if let Ok(w) = worker {
                    let mut buckets = pool.inner.buckets.lock().unwrap();
                    buckets.entry(k).or_default().push_back(w);
                }
            });
        }
    }

    pub fn try_execute(
        &self,
        job_spec: &PythonJob,
        cwd: &Path,
        env: &BTreeMap<String, String>,
        stdin_data: Option<&[u8]>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Option<PyExecResult> {
        *self.inner.last_used.lock().unwrap() = Instant::now();
        let key = EnvKey::resolve(env)?;
        let maybe_worker = {
            let mut buckets = self.inner.buckets.lock().unwrap();
            buckets.get_mut(&key).and_then(VecDeque::pop_front)
        };

        // Trigger async replacement at checkout time before running the script
        self.ensure_replenished(key);

        let mut worker = maybe_worker?;
        let start = Instant::now();

        let (mode, target, argv) = match job_spec {
            PythonJob::Code { code, argv } => ("code", code.as_str(), argv.as_slice()),
            PythonJob::File { path, argv } => ("file", path.as_str(), argv.as_slice()),
        };

        let (env_set, env_unset) = compute_env_delta(&worker.base_env, env);
        let cwd_str = cwd.to_string_lossy();
        let req = WorkerRequest {
            mode,
            target,
            argv,
            cwd: &cwd_str,
            env_set,
            env_unset,
            stdin_b64: stdin_data.map(base64_encode),
        };

        let Ok(mut payload) = serde_json::to_vec(&req) else {
            return None;
        };
        payload.push(b'\n');

        if worker.stdin.write_all(&payload).is_err() || worker.stdin.flush().is_err() {
            return None;
        }

        let job_guard = worker.job.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let res = worker.stdout.read_line(&mut line);
            drop(worker);
            let _ = tx.send((res, line));
        });

        // Wait in short slices so a cancel request kills the worker tree promptly.
        let deadline = start + timeout;
        let received = loop {
            let now = Instant::now();
            if now >= deadline {
                break Err(std::sync::mpsc::RecvTimeoutError::Timeout);
            }
            let slice = (deadline - now).min(Duration::from_millis(20));
            match rx.recv_timeout(slice) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                        let _ = job_guard.terminate_tree(130);
                        return Some(PyExecResult {
                            exit_code: 130,
                            stdout: String::new(),
                            stderr: String::new(),
                            timed_out: false,
                            cancelled: true,
                            duration_ms: start.elapsed().as_millis(),
                        });
                    }
                }
                other => break other,
            }
        };
        let result = match received {
            Ok((Ok(n), line)) if n > 0 => {
                let parsed: WorkerResponse = serde_json::from_str(line.trim()).ok()?;
                Some(PyExecResult {
                    exit_code: parsed.exit_code,
                    stdout: parsed.stdout,
                    stderr: parsed.stderr,
                    timed_out: false,
                    cancelled: false,
                    duration_ms: start.elapsed().as_millis(),
                })
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = job_guard.terminate_tree(124);
                Some(PyExecResult {
                    exit_code: 124,
                    stdout: String::new(),
                    stderr: String::new(),
                    timed_out: true,
                    cancelled: false,
                    duration_ms: start.elapsed().as_millis(),
                })
            }
            _ => None,
        };
        *self.inner.last_used.lock().unwrap() = Instant::now();
        result
    }
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn capture_worker_base_env(key: &EnvKey) -> BTreeMap<String, (String, String)> {
    let mut base = BTreeMap::new();
    for (k, v) in std::env::vars() {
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
    base.insert(
        "PYTHONDONTWRITEBYTECODE".to_string(),
        ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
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

fn spawn_warm_worker(key: &EnvKey, worker_script: &Path) -> std::io::Result<WarmWorker> {
    let base_env = capture_worker_base_env(key);
    let mut env_overrides = BTreeMap::new();
    env_overrides.insert("PYTHONUTF8".to_string(), "1".to_string());
    env_overrides.insert("PYTHONIOENCODING".to_string(), "utf-8".to_string());
    env_overrides.insert("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string());
    if !key.virtual_env.is_empty() {
        env_overrides.insert("VIRTUAL_ENV".to_string(), key.virtual_env.clone());
    }
    if !key.python_path.is_empty() {
        env_overrides.insert("PYTHONPATH".to_string(), key.python_path.clone());
    }

    let args = vec![
        "-u".to_string(),
        worker_script.to_string_lossy().into_owned(),
    ];
    let mut spawned = spawn_piped_in_job(
        &key.python_exe.to_string_lossy(),
        &args,
        None,
        Some(&env_overrides),
        true,
        false,
    )?;

    let stdin = spawned.stdin.take().expect("stdin piped");
    let mut stdout = BufReader::new(spawned.stdout);

    let mut ready_line = String::new();
    stdout.read_line(&mut ready_line)?;
    let ready: WorkerReady = serde_json::from_str(ready_line.trim())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if !ready.ready {
        return Err(std::io::Error::other("worker did not report ready"));
    }

    Ok(WarmWorker {
        process: spawned.process,
        job: spawned.job,
        stdin,
        stdout,
        base_env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastpath_parser_accepts_code_and_script_and_rejects_flags() {
        assert_eq!(
            parse_python_fastpath(&["-c".into(), "print(1)".into(), "arg1".into()]),
            Some(PythonJob::Code {
                code: "print(1)".into(),
                argv: vec!["-c".into(), "arg1".into()],
            })
        );
        assert_eq!(
            parse_python_fastpath(&["script.py".into(), "--flag".into()]),
            Some(PythonJob::File {
                path: "script.py".into(),
                argv: vec!["script.py".into(), "--flag".into()],
            })
        );
        assert_eq!(parse_python_fastpath(&["-m".into(), "pip".into()]), None);
        assert_eq!(parse_python_fastpath(&["--version".into()]), None);
        assert_eq!(parse_python_fastpath(&[]), None);
    }

    #[test]
    fn env_key_isolates_pythonpath_and_virtual_env() {
        let mut e1 = BTreeMap::new();
        e1.insert("PYTHONPATH".into(), "C:\\projA".into());
        let mut e2 = BTreeMap::new();
        e2.insert("PYTHONPATH".into(), "C:\\projB".into());
        let k1 = EnvKey::resolve(&e1).expect("python available");
        let k2 = EnvKey::resolve(&e2).expect("python available");
        assert_ne!(k1, k2);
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

    /// Waits for the pool to warm one worker. On failure, spawns one directly so the panic shows
    /// why: the pool drops spawn errors on purpose.
    fn wait_warm(pool: &PythonPool, key: &EnvKey) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.warm_count(key) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if pool.warm_count(key) == 0 {
            let (tx, rx) = std::sync::mpsc::channel();
            let (k, script) = (key.clone(), pool.inner.worker_script.clone());
            thread::spawn(move || {
                let _ = tx.send(spawn_warm_worker(&k, &script).map(|_| ()));
            });
            let why = match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(())) => "direct spawn worked".to_string(),
                Ok(Err(e)) => format!("direct spawn failed: {e}"),
                Err(_) => "direct spawn hung waiting for the ready line".to_string(),
            };
            panic!("worker did not warm up in time ({key:?}): {why}");
        }
    }

    #[test]
    fn warm_worker_captures_fd1_subprocess_output_and_applies_env_delta() {
        let pool = PythonPool::with_config(1, false, Duration::from_secs(60)).expect("pool init");
        assert_eq!(pool.total_warm_count(), 0, "pool must start lazy at 0");

        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.insert("AXISH_DELTA_TEST".into(), "delta_ok".into());
        let key = EnvKey::resolve(&env).expect("python resolved");
        pool.ensure_replenished(key.clone());

        wait_warm(&pool, &key);

        let job = PythonJob::Code {
            code: "import os, subprocess; print(os.environ.get('AXISH_DELTA_TEST'), flush=True); subprocess.run(['cmd', '/c', 'echo subproc_fd1'], check=True)".into(),
            argv: vec!["-c".into()],
        };
        let res = pool
            .try_execute(
                &job,
                Path::new("."),
                &env,
                None,
                Duration::from_secs(5),
                None,
            )
            .expect("executed in warm worker");
        assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
        assert!(res.stdout.contains("delta_ok"), "stdout: {:?}", res.stdout);
        assert!(
            res.stdout.contains("subproc_fd1"),
            "stdout: {:?}",
            res.stdout
        );
    }

    #[test]
    fn elastic_pool_scales_down_to_zero_after_idle_timeout() {
        let pool =
            PythonPool::with_config(1, false, Duration::from_millis(600)).expect("pool init");
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let key = EnvKey::resolve(&env).expect("python resolved");
        pool.ensure_replenished(key.clone());

        wait_warm(&pool, &key);
        assert_eq!(pool.warm_count(&key), 1);

        let shrink_deadline = Instant::now() + Duration::from_secs(3);
        while pool.total_warm_count() > 0 && Instant::now() < shrink_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            pool.total_warm_count(),
            0,
            "pool did not shrink to 0 after idle"
        );
    }
}
