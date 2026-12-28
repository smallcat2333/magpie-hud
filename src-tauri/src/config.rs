use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const CONFIG_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_HISTORY_SCAN_MB: u64 = 4;
pub const MIN_HISTORY_SCAN_MB: u64 = 1;
pub const MAX_HISTORY_SCAN_MB: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlacement {
    pub x: f64,

    pub y: f64,

    pub width: f64,

    pub height: f64,
}

fn default_true() -> bool {
    true
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppConfig {
    pub schema_version: u32,

    pub usage_jsonl_path: String,

    pub magpie_host: String,

    pub window: Option<WindowPlacement>,

    pub details_window: Option<WindowPlacement>,

    pub always_on_top: bool,

    pub history_scan_mb: u64,

    pub connection: crate::remote::ConnectionConfig,
    /// 是否直采本机 Antigravity（Desktop / CLI）本地日志与运行态；默认开启。
    #[serde(default = "default_true")]
    pub agy_enabled: bool,
    /// 可选自定义 Antigravity Desktop 数据目录；为空时默认 `~/.gemini/antigravity`。
    #[serde(default)]
    pub agy_desktop_dir: String,
    /// 可选自定义 Antigravity CLI 数据目录；为空时默认 `~/.gemini/antigravity-cli`。
    #[serde(default)]
    pub agy_cli_dir: String,
    /// 是否直采本机 Codex（Desktop / CLI）本地会话日志与运行态；默认开启。
    #[serde(default = "default_true")]
    pub codex_enabled: bool,
    /// 可选自定义 Codex 数据目录；为空时默认 `$CODEX_HOME` 或 `~/.codex`。
    #[serde(default)]
    pub codex_dir: String,
    /// 是否直采本机 Pi（独立 CLI / Flow Coding 托管）本地会话日志与运行态；默认开启。
    #[serde(default = "default_true")]
    pub pi_enabled: bool,
    /// 可选自定义 Pi 数据目录；为空时默认 `$PI_CODING_AGENT_DIR` 或 `~/.pi/agent`。
    #[serde(default)]
    pub pi_dir: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            usage_jsonl_path: String::new(),
            magpie_host: "127.0.0.1:3425".to_string(),
            window: None,
            details_window: None,
            always_on_top: true,
            history_scan_mb: DEFAULT_HISTORY_SCAN_MB,
            connection: crate::remote::ConnectionConfig::default(),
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

pub fn history_scan_bytes(config: &AppConfig) -> u64 {
    let mb = if config.history_scan_mb == 0 {
        DEFAULT_HISTORY_SCAN_MB
    } else {
        config.history_scan_mb
    }
    .clamp(MIN_HISTORY_SCAN_MB, MAX_HISTORY_SCAN_MB);
    mb * 1024 * 1024
}

pub fn default_usage_path() -> PathBuf {
    directories_base()
        .join(".config")
        .join("magpie")
        .join("usage.jsonl")
}

pub fn config_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    let base = directories_base()
        .join("Library")
        .join("Application Support");
    #[cfg(not(target_os = "macos"))]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(directories_base);
    base.join("magpie-hud").join("config.json")
}

pub(crate) fn directories_base() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn load_config(path: &Path) -> Result<AppConfig, String> {
    if !path.exists() {
        return Ok(AppConfig::default());
    }
    let text = fs::read_to_string(path).map_err(|error| format!("无法读取配置：{error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("配置格式无效：{error}"))
}

pub fn save_config(path: &Path, config: &AppConfig) -> Result<(), String> {
    static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let _guard = WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "配置写入锁损坏".to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
    let payload = serde_json::to_vec_pretty(config).map_err(|error| error.to_string())?;
    fs::write(&temporary, payload).map_err(|error| error.to_string())?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok(())
}

pub fn reset_config(path: &Path) -> Result<AppConfig, String> {
    if path.exists() {
        let backup = path.with_extension("json.bak");
        let _ = fs::copy(path, &backup);
    }
    let default = AppConfig::default();
    save_config(path, &default)?;
    Ok(default)
}

pub fn usage_path(config: &AppConfig) -> PathBuf {
    if config.usage_jsonl_path.trim().is_empty() {
        default_usage_path()
    } else {
        PathBuf::from(&config.usage_jsonl_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_config_uses_application_support() {
        assert_eq!(
            config_path(),
            directories_base().join("Library/Application Support/magpie-hud/config.json")
        );
    }

    #[test]
    fn default_usage_stays_in_magpie_home() {
        assert_eq!(
            default_usage_path(),
            directories_base().join(".config/magpie/usage.jsonl")
        );
    }

    #[test]
    fn details_geometry_roundtrips_and_old_config_still_loads() {
        let old = r#"{"usageJsonlPath":"","magpieHost":"127.0.0.1:3425","window":null,"alwaysOnTop":true}"#;
        let mut config: AppConfig = serde_json::from_str(old).unwrap();
        assert_eq!(config.details_window, None);
        assert_eq!(config.connection.mode, "local");
        assert!(config.connection.credential_ref.is_none());
        config.connection.remote_url = "https://hud.example.com".into();
        config.connection.credential_ref = Some("remote-hud".into());
        config.details_window = Some(WindowPlacement {
            x: -120.0,
            y: 80.0,
            width: 960.0,
            height: 720.0,
        });
        let restored: AppConfig =
            serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
        assert_eq!(restored.details_window, config.details_window);
        assert_eq!(restored.window, None);
        assert_eq!(restored.connection, config.connection);
    }

    #[test]
    fn preserves_empty_path_blank_host_and_pin_choice() {
        let directory =
            std::env::temp_dir().join(format!("magpie-hud-config-fields-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let path = directory.join("config.json");
        let config = AppConfig {
            usage_jsonl_path: "   ".into(),
            magpie_host: "   ".into(),
            always_on_top: false,
            ..AppConfig::default()
        };
        save_config(&path, &config).unwrap();
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded.magpie_host, "   ");
        assert!(!loaded.always_on_top);
        assert_eq!(usage_path(&loaded), default_usage_path());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn roundtrips_without_hiding_invalid_json() {
        let directory =
            std::env::temp_dir().join(format!("magpie-hud-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let path = directory.join("config.json");
        assert!(load_config(&path).unwrap().always_on_top);
        let config = AppConfig {
            usage_jsonl_path: "sample.jsonl".to_string(),
            ..AppConfig::default()
        };
        save_config(&path, &config).unwrap();
        assert_eq!(load_config(&path).unwrap().usage_jsonl_path, "sample.jsonl");
        fs::write(&path, "{").unwrap();
        assert!(load_config(&path).is_err());
        let recovered = reset_config(&path).unwrap();
        assert_eq!(recovered, AppConfig::default());
        assert_eq!(load_config(&path).unwrap(), AppConfig::default());
        assert!(path.with_extension("json.bak").exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn loads_partial_json_with_defaults_and_clamps_history_budget() {
        let minimal: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(minimal, AppConfig::default());
        assert_eq!(minimal.schema_version, CONFIG_SCHEMA_VERSION);
        assert_eq!(history_scan_bytes(&minimal), 4 * 1024 * 1024);

        let partial: AppConfig =
            serde_json::from_str(r#"{"magpieHost":"127.0.0.1:4567","historyScanMb":999}"#).unwrap();
        assert_eq!(partial.magpie_host, "127.0.0.1:4567");
        assert!(partial.always_on_top);
        assert_eq!(history_scan_bytes(&partial), 64 * 1024 * 1024);
    }
}
