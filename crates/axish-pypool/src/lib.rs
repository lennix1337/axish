use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use axish_core::axi::default_data_dir;
use axish_win32::job::JobGuard;
use axish_win32::runner::resolve_real_binary;
use serde::{Deserialize, Serialize};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WORKER_PY: &str = include_str!("../worker.py");
const DEFAULT_POOL_SIZE: usize = 5;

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
    // Script file path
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
    child: Child,
    job: Arc<JobGuard>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for WarmWorker {
    fn drop(&mut self) {
        let _ = self.job.terminate_tree(0);
        let _ = self.child.wait();
    }
}

#[derive(Serialize)]
struct WorkerRequest<'a> {
    mode: &'a str,
    target: &'a str,
    argv: &'a [String],
    cwd: &'a str,
    env: &'a BTreeMap<String, String>,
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
    pub duration_ms: u128,
}

#[derive(Clone)]
pub struct PythonPool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    pool_size: usize,
    worker_script: PathBuf,
    buckets: Mutex<HashMap<EnvKey, VecDeque<WarmWorker>>>,
    inflight_spawns: Mutex<HashMap<EnvKey, usize>>,
}

impl PythonPool {
    pub fn new(pool_size: usize) -> std::io::Result<Self> {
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
                worker_script,
                buckets: Mutex::new(HashMap::new()),
                inflight_spawns: Mutex::new(HashMap::new()),
            }),
        };

        // Pre-warm default python environment asynchronously without blocking daemon startup
        let pool_bg = pool.clone();
        thread::spawn(move || {
            let default_env: BTreeMap<String, String> = std::env::vars().collect();
            if let Some(key) = EnvKey::resolve(&default_env) {
                pool_bg.ensure_replenished(key);
            }
        });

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

    pub fn ensure_replenished(&self, key: EnvKey) {
        let missing = {
            let buckets = self.inner.buckets.lock().unwrap();
            let ready_count = buckets.get(&key).map_or(0, VecDeque::len);
            let mut inflight = self.inner.inflight_spawns.lock().unwrap();
            let cur_inflight = *inflight.get(&key).unwrap_or(&0);
            let total = ready_count + cur_inflight;
            if total >= self.inner.pool_size {
                0
            } else {
                let need = self.inner.pool_size - total;
                *inflight.entry(key.clone()).or_insert(0) += need;
                need
            }
        };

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
    ) -> Option<PyExecResult> {
        let key = EnvKey::resolve(env)?;
        let maybe_worker = {
            let mut buckets = self.inner.buckets.lock().unwrap();
            buckets.get_mut(&key).and_then(VecDeque::pop_front)
        };

        // Always replenish asynchronously right away
        self.ensure_replenished(key);

        let mut worker = maybe_worker?;
        let start = Instant::now();

        let (mode, target, argv) = match job_spec {
            PythonJob::Code { code, argv } => ("code", code.as_str(), argv.as_slice()),
            PythonJob::File { path, argv } => ("file", path.as_str(), argv.as_slice()),
        };

        let cwd_str = cwd.to_string_lossy();
        let req = WorkerRequest {
            mode,
            target,
            argv,
            cwd: &cwd_str,
            env,
            stdin_b64: stdin_data.map(base64_encode),
        };

        let Ok(mut payload) = serde_json::to_vec(&req) else {
            return None;
        };
        payload.push(b'\n');

        if worker.stdin.write_all(&payload).is_err() || worker.stdin.flush().is_err() {
            return None;
        }

        // Wait for single JSON response line with timeout enforcement via JobGuard
        let job_guard = worker.job.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let res = worker.stdout.read_line(&mut line);
            drop(worker);
            let _ = tx.send((res, line));
        });

        match rx.recv_timeout(timeout) {
            Ok((Ok(n), line)) if n > 0 => {
                let parsed: WorkerResponse = serde_json::from_str(line.trim()).ok()?;
                Some(PyExecResult {
                    exit_code: parsed.exit_code,
                    stdout: parsed.stdout,
                    stderr: parsed.stderr,
                    timed_out: false,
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
                    duration_ms: start.elapsed().as_millis(),
                })
            }
            _ => None,
        }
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

fn spawn_warm_worker(key: &EnvKey, worker_script: &Path) -> std::io::Result<WarmWorker> {
    let job = JobGuard::new()?;
    let mut cmd = Command::new(&key.python_exe);
    cmd.arg("-u")
        .arg(worker_script)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONDONTWRITEBYTECODE", "1");

    if !key.virtual_env.is_empty() {
        cmd.env("VIRTUAL_ENV", &key.virtual_env);
    }
    if !key.python_path.is_empty() {
        cmd.env("PYTHONPATH", &key.python_path);
    }

    let mut child = cmd.spawn()?;
    job.assign(&child)?;

    let stdin = child.stdin.take().expect("stdin piped");
    let stdout_raw = child.stdout.take().expect("stdout piped");
    let mut stdout = BufReader::new(stdout_raw);

    let mut ready_line = String::new();
    stdout.read_line(&mut ready_line)?;
    let ready: WorkerReady = serde_json::from_str(ready_line.trim())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if !ready.ready {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "worker did not report ready",
        ));
    }

    Ok(WarmWorker {
        child,
        job: Arc::new(job),
        stdin,
        stdout,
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
    fn warm_worker_captures_fd1_subprocess_output_without_corrupting_json() {
        let pool = PythonPool::new(1).expect("pool init");
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let key = EnvKey::resolve(&env).expect("python resolved");
        pool.ensure_replenished(key.clone());

        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.warm_count(&key) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pool.warm_count(&key) > 0, "worker did not warm up in time");

        let job = PythonJob::Code {
            code: "import subprocess; print('py_out', flush=True); subprocess.run(['cmd', '/c', 'echo subproc_fd1'], check=True)".into(),
            argv: vec!["-c".into()],
        };
        let res = pool
            .try_execute(&job, Path::new("."), &env, None, Duration::from_secs(5))
            .expect("executed in warm worker");
        assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
        assert!(res.stdout.contains("py_out"), "stdout: {:?}", res.stdout);
        assert!(res.stdout.contains("subproc_fd1"), "stdout: {:?}", res.stdout);
    }
}
