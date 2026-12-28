use hud_core::{agy::AgyConfig, codex::CodexConfig, paths, pi::PiConfig, service::ServiceConfig};
use serde::Deserialize;
use std::path::{Path, PathBuf};

const DEFAULT_HISTORY_SCAN_MB: u64 = 4;
const MIN_HISTORY_SCAN_MB: u64 = 1;
const MAX_HISTORY_SCAN_MB: u64 = 64;

fn default_true() -> bool {
    true
}

/// 与独立版 Magpie HUD 兼容的只读配置视图（忽略宿主不关心的桌面窗口字段）。
#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EmbedConfig {
    pub usage_jsonl_path: String,
    pub magpie_host: String,
    pub history_scan_mb: u64,
    #[serde(default = "default_true")]
    pub agy_enabled: bool,
    #[serde(default)]
    pub agy_desktop_dir: String,
    #[serde(default)]
    pub agy_cli_dir: String,
    #[serde(default = "default_true")]
    pub codex_enabled: bool,
    #[serde(default)]
    pub codex_dir: String,
    #[serde(default = "default_true")]
    pub pi_enabled: bool,
    #[serde(default)]
    pub pi_dir: String,
}

impl Default for EmbedConfig {
    fn default() -> Self {
        Self {
            usage_jsonl_path: String::new(),
            magpie_host: "127.0.0.1:3425".to_string(),
            history_scan_mb: DEFAULT_HISTORY_SCAN_MB,
            agy_enabled: true,
            agy_desktop_dir: String::new(),
            agy_cli_dir: String::new(),
            codex_enabled: true,
            codex_dir: String::new(),
            pi_enabled: true,
            pi_dir: String::new(),
        }
    }
}

impl EmbedConfig {
    /// 从标准 Magpie HUD 配置位置只读加载；不存在时返回默认配置。
    pub fn load_default() -> (Self, Option<String>) {
        Self::load_from(&paths::config_path())
    }

    pub fn load_from(path: &Path) -> (Self, Option<String>) {
        if !path.exists() {
            return (Self::default(), None);
        }
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(cfg) => (cfg, None),
                Err(error) => (Self::default(), Some(format!("配置格式无效：{error}"))),
            },
            Err(error) => (Self::default(), Some(format!("无法读取配置：{error}"))),
        }
    }

    pub fn usage_path(&self) -> PathBuf {
        let trimmed = self.usage_jsonl_path.trim();
        if trimmed.is_empty() {
            paths::directories_base()
                .join(".config")
                .join("magpie")
                .join("usage.jsonl")
        } else {
            PathBuf::from(trimmed)
        }
    }

    pub fn history_scan_bytes(&self) -> u64 {
        let mb = if self.history_scan_mb == 0 {
            DEFAULT_HISTORY_SCAN_MB
        } else {
            self.history_scan_mb
        }
        .clamp(MIN_HISTORY_SCAN_MB, MAX_HISTORY_SCAN_MB);
        mb * 1024 * 1024
    }

    pub fn to_service_config(&self) -> ServiceConfig {
        let cache_dir = paths::config_path()
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let agy = AgyConfig::resolve(self.agy_enabled, &self.agy_desktop_dir, &self.agy_cli_dir);
        let codex = CodexConfig::resolve(self.codex_enabled, &self.codex_dir);
        let pi = PiConfig::resolve(self.pi_enabled, &self.pi_dir);
        ServiceConfig {
            usage_path: self.usage_path(),
            magpie_host: self.magpie_host.clone(),
            cache_dir,
            include_unassociated: false,
            history_scan_bytes: Some(self.history_scan_bytes()),
            agy,
            codex,
            pi,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_config_ignoring_unknown_fields() {
        let raw = r#"{
            "schemaVersion": 1,
            "magpieHost": "127.0.0.1:4321",
            "alwaysOnTop": true,
            "window": { "x": 10, "y": 20, "width": 800, "height": 600 },
            "agyEnabled": false,
            "historyScanMb": 12
        }"#;
        let cfg: EmbedConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.magpie_host, "127.0.0.1:4321");
        assert!(!cfg.agy_enabled);
        assert!(cfg.codex_enabled);
        assert!(cfg.pi_enabled);
        assert_eq!(cfg.history_scan_bytes(), 12 * 1024 * 1024);
    }
}
