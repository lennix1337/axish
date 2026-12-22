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
