//! 线路延迟质量表：后台预测量结果，供自动切换时选择最快线路。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// 质量数据有效期（秒）：超过则视为过期，回退到官方推荐
pub const FRESH_SECS: u64 = 15 * 60;
/// 失败负缓存有效期（秒）：最近失败的线路在切换时排到最后
pub const FAIL_TTL_SECS: u64 = 10 * 60;

#[derive(Serialize, Deserialize, Clone)]
pub struct Entry {
    pub rtt_ms: u64,
    pub measured_at: u64,
    pub ok: bool,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Table {
    #[serde(default)]
    pub entries: HashMap<String, Entry>,
}

impl Table {
    pub fn path() -> PathBuf {
        crate::config::Config::path()
            .parent()
            .map(|d| d.join("latency.json"))
            .unwrap_or_else(|| PathBuf::from("/tmp/veee-latency.json"))
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Some(dir) = Self::path().parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(Self::path(), s);
        }
    }

    pub fn record_ok(&mut self, line_id: u64, rtt_ms: u64) {
        self.entries.insert(
            line_id.to_string(),
            Entry {
                rtt_ms,
                measured_at: now_secs(),
                ok: true,
            },
        );
    }

    pub fn record_fail(&mut self, line_id: u64) {
        self.entries.insert(
            line_id.to_string(),
            Entry {
                rtt_ms: u64::MAX,
                measured_at: now_secs(),
                ok: false,
            },
        );
    }

    /// 最近 FRESH_SECS 内测得的有效 RTT
    pub fn fresh_rtt(&self, line_id: u64) -> Option<u64> {
        let e = self.entries.get(&line_id.to_string())?;
        if e.ok && now_secs().saturating_sub(e.measured_at) <= FRESH_SECS {
            Some(e.rtt_ms)
        } else {
            None
        }
    }

    /// 最近 FAIL_TTL_SECS 内是否测量失败
    pub fn recently_failed(&self, line_id: u64) -> bool {
        match self.entries.get(&line_id.to_string()) {
            Some(e) => {
                !e.ok && now_secs().saturating_sub(e.measured_at) <= FAIL_TTL_SECS
            }
            None => false,
        }
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
