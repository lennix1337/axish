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
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        crate::fs::write_atomic(path, data)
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
            "builtin" | "text-inproc" | "pipeline-inproc" | "pwsh-inproc" => {
                self.fast_builtin_calls += 1;
                self.estimated_ms_saved += 40;
            }
            "fallback" => {
                self.fallback_calls += 1;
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
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static TEST_SEQ: AtomicU32 = AtomicU32::new(0);
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("axish-stats-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn save_and_load_round_trip_and_overwrite() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("nested").join("stats.json");

        let mut stats = TelemetryStats::default();
        stats.record("rg-inproc", 10_000, 1_200, true);
        stats.record("python-warm", 500, 500, false);
        stats.record("builtin", 2_000, 400, true);
        stats.record("fallback", 100, 100, false);
        stats.record("external", 300, 300, false);

        stats.save(&path).unwrap();

        let loaded = TelemetryStats::load(&path);
        assert_eq!(loaded.total_calls, 5);
        assert_eq!(loaded.fast_rg_calls, 1);
        assert_eq!(loaded.fast_python_calls, 1);
        assert_eq!(loaded.fast_builtin_calls, 1);
        assert_eq!(loaded.fallback_calls, 1);
        assert_eq!(loaded.external_calls, 1);
        assert_eq!(loaded.truncations, 2);
        assert_eq!(loaded.bytes_raw_total, 12_900);
        assert_eq!(loaded.bytes_emitted_total, 2_500);
        assert_eq!(loaded.bytes_saved(), 10_400);
        assert_eq!(loaded.estimated_ms_saved, 25 + 85 + 40);
        assert_eq!(loaded.routes, stats.routes);

        // Overwrite with updated counters and ensure no leftover temp files.
        stats.record("rg-inproc", 1_000, 200, false);
        stats.save(&path).unwrap();

        let reloaded = TelemetryStats::load(&path);
        assert_eq!(reloaded.total_calls, 6);
        assert_eq!(reloaded.fast_rg_calls, 2);
        assert_eq!(reloaded.routes.get("rg-inproc"), Some(&2));

        let entries: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["stats.json".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }
}
