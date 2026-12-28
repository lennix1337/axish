use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::axi::default_data_dir;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetryStats {
    pub total_calls: u64,
    pub fast_rg_calls: u64,
    pub fast_python_calls: u64,
    pub fast_builtin_calls: u64,
    pub external_calls: u64,
    pub fallback_calls: u64,
    #[serde(default)]
    pub error_calls: u64,
    pub truncations: u64,
    pub bytes_raw_total: u64,
    pub bytes_emitted_total: u64,
    pub estimated_ms_saved: u64,
    pub routes: BTreeMap<String, u64>,
}

impl TelemetryStats {
    pub fn default_path() -> PathBuf {
        default_data_dir().join("stats.json")
    }

    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(&tmp, data)?;
        fs::rename(tmp, path)
    }

    pub fn record(&mut self, route: &str, raw_bytes: u64, emitted_bytes: u64, truncated: bool) {
        self.total_calls += 1;
        *self.routes.entry(route.to_string()).or_insert(0) += 1;
        self.bytes_raw_total += raw_bytes;
        self.bytes_emitted_total += emitted_bytes;
        if truncated {
            self.truncations += 1;
        }
        match route {
            "rg-inproc" => {
                self.fast_rg_calls += 1;
                self.estimated_ms_saved += 25;
            }
            "python-warm" => {
                self.fast_python_calls += 1;
                self.estimated_ms_saved += 85;
            }
            "builtin" | "text-inproc" | "pipeline-inproc" | "pwsh-inproc" | "inproc"
            | "find-inproc" => {
                self.fast_builtin_calls += 1;
                self.estimated_ms_saved += 40;
            }
            "fallback" => {
                self.fallback_calls += 1;
            }
            "blocked" | "shell-not-found" | "spawn-error" | "parse-error" => {
                self.error_calls += 1;
            }
            _ => {
                self.external_calls += 1;
            }
        }
    }

    pub fn bytes_saved(&self) -> u64 {
        self.bytes_raw_total
            .saturating_sub(self.bytes_emitted_total)
    }
}

#[cfg(test)]
mod tests {
    use super::TelemetryStats;

    #[test]
    fn inproc_and_find_inproc_count_as_fast_builtins() {
        let mut stats = TelemetryStats::default();
        stats.record("inproc", 120, 80, false);
        stats.record("find-inproc", 200, 150, true);

        assert_eq!(stats.total_calls, 2);
        assert_eq!(stats.fast_builtin_calls, 2);
        assert_eq!(stats.external_calls, 0);
        assert_eq!(stats.error_calls, 0);
        assert_eq!(stats.fallback_calls, 0);
        assert_eq!(stats.truncations, 1);
        assert_eq!(stats.estimated_ms_saved, 80);
        assert_eq!(stats.bytes_saved(), 90);
        assert_eq!(stats.routes.get("inproc"), Some(&1));
        assert_eq!(stats.routes.get("find-inproc"), Some(&1));
    }

    #[test]
    fn error_routes_count_in_error_calls_without_saved_time() {
        let mut stats = TelemetryStats::default();
        for route in ["blocked", "shell-not-found", "spawn-error", "parse-error"] {
            stats.record(route, 64, 64, false);
        }

        assert_eq!(stats.total_calls, 4);
        assert_eq!(stats.error_calls, 4);
        assert_eq!(stats.external_calls, 0);
        assert_eq!(stats.fast_builtin_calls, 0);
        assert_eq!(stats.fallback_calls, 0);
        assert_eq!(stats.estimated_ms_saved, 0);
        assert_eq!(stats.routes.get("blocked"), Some(&1));
        assert_eq!(stats.routes.get("shell-not-found"), Some(&1));
        assert_eq!(stats.routes.get("spawn-error"), Some(&1));
        assert_eq!(stats.routes.get("parse-error"), Some(&1));
    }

    #[test]
    fn standard_external_routes_count_as_external_calls() {
        let mut stats = TelemetryStats::default();
        for route in ["git-bash", "cmd", "conpty", "external"] {
            stats.record(route, 100, 100, false);
        }

        assert_eq!(stats.total_calls, 4);
        assert_eq!(stats.external_calls, 4);
        assert_eq!(stats.fast_builtin_calls, 0);
        assert_eq!(stats.error_calls, 0);
        assert_eq!(stats.estimated_ms_saved, 0);
        assert_eq!(stats.routes.get("git-bash"), Some(&1));
        assert_eq!(stats.routes.get("cmd"), Some(&1));
        assert_eq!(stats.routes.get("conpty"), Some(&1));
        assert_eq!(stats.routes.get("external"), Some(&1));
    }

    #[test]
    fn deserialize_legacy_stats_without_error_calls_defaults_to_zero() {
        let legacy_json = r#"{
            "total_calls": 5,
            "fast_rg_calls": 1,
            "fast_python_calls": 1,
            "fast_builtin_calls": 1,
            "external_calls": 1,
            "fallback_calls": 1,
            "truncations": 2,
            "bytes_raw_total": 500,
            "bytes_emitted_total": 300,
            "estimated_ms_saved": 150,
            "routes": {
                "rg-inproc": 1,
                "python-warm": 1,
                "builtin": 1,
                "git-bash": 1,
                "fallback": 1
            }
        }"#;

        let stats: TelemetryStats =
            serde_json::from_str(legacy_json).expect("legacy stats.json should deserialize");

        assert_eq!(stats.total_calls, 5);
        assert_eq!(stats.fast_rg_calls, 1);
        assert_eq!(stats.fast_python_calls, 1);
        assert_eq!(stats.fast_builtin_calls, 1);
        assert_eq!(stats.external_calls, 1);
        assert_eq!(stats.fallback_calls, 1);
        assert_eq!(stats.error_calls, 0);
        assert_eq!(stats.truncations, 2);
        assert_eq!(stats.bytes_saved(), 200);
        assert_eq!(stats.estimated_ms_saved, 150);
    }
}
