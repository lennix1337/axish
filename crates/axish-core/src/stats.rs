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

    pub fn to_usage_report(&self) -> UsageStatsReport {
        UsageStatsReport {
            stats: self.clone(),
            bytes_saved: self.bytes_saved(),
        }
    }
}

/// Structured usage statistics report exposed over MCP (`get_usage_stats`),
/// combining all `TelemetryStats` fields with computed `bytes_saved`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageStatsReport {
    #[serde(flatten)]
    pub stats: TelemetryStats,
    pub bytes_saved: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_report_includes_all_telemetry_fields_and_bytes_saved() {
        let mut stats = TelemetryStats::default();
        stats.record("rg-inproc", 10_000, 2_500, true);
        stats.record("fallback", 500, 500, false);

        let report = stats.to_usage_report();
        assert_eq!(report.bytes_saved, 7_500);
        let val = serde_json::to_value(&report).unwrap();
        assert_eq!(val["total_calls"], 2);
        assert_eq!(val["fast_rg_calls"], 1);
        assert_eq!(val["fallback_calls"], 1);
        assert_eq!(val["truncations"], 1);
        assert_eq!(val["bytes_raw_total"], 10_500);
        assert_eq!(val["bytes_emitted_total"], 3_000);
        assert_eq!(val["bytes_saved"], 7_500);
        assert_eq!(val["estimated_ms_saved"], 25);
        assert_eq!(val["routes"]["rg-inproc"], 1);
        assert_eq!(val["routes"]["fallback"], 1);
    }
}
