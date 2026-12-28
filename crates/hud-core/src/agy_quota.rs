//! Antigravity 官方 CLI (`agy usage --json`) 额度采集与磁盘缓存。
//!
//! 严格只调用官方公开命令 `agy usage --json` 查看当前登录账号额度，不读取凭证、不探测私有接口。
//! 调度层配合“仅活跃 Antigravity 会话 + 窗口可见 + 约 1 分钟冷却 + 失败指数退避”控制请求频次。

use crate::telemetry::{Quota, QuotaWindow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CACHE_VERSION: u32 = 2;
const CLI_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_OUTPUT_BYTES: usize = 512 * 1024;

pub const BASE_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
pub const MAX_JITTER_SECS: u64 = 6;
pub const NOT_INSTALLED_BACKOFF: Duration = Duration::from_secs(30 * 60);

const ERROR_BACKOFF_SECS: [u64; 4] = [120, 300, 600, 1800];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgyQuotaError {
    NotInstalled,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CachedAgyQuota {
    pub fetched_at_unix_secs: u64,
    pub quotas: Vec<Quota>,
}

#[derive(Serialize, Deserialize)]
struct PersistedAgyQuota {
    version: u32,
    fetched_at_unix_secs: u64,
    quotas: Vec<Quota>,
}

#[derive(Deserialize)]
struct CliEnvelope {
    #[serde(default)]
    status: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    command: Option<CliCommand>,
}

#[derive(Deserialize)]
struct CliCommand {
    #[serde(default)]
    data: Option<CliUsageData>,
}

#[derive(Deserialize)]
struct CliUsageData {
    #[serde(default)]
    groups: Vec<CliUsageGroup>,
}

#[derive(Deserialize)]
struct CliUsageGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    buckets: Vec<CliUsageBucket>,
}

#[derive(Deserialize)]
struct CliUsageBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    window: String,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 根据失败次数返回退避时长；0 表示正常 60s + 0~6s 轻度抖动。
pub fn cooldown_for_attempt(consecutive_failures: u32, seed: u64) -> Duration {
    if consecutive_failures == 0 {
        let jitter = seed % (MAX_JITTER_SECS + 1);
        return BASE_REFRESH_INTERVAL + Duration::from_secs(jitter);
    }
    let idx = (consecutive_failures as usize)
        .saturating_sub(1)
        .min(ERROR_BACKOFF_SECS.len() - 1);
    Duration::from_secs(ERROR_BACKOFF_SECS[idx])
}

/// 解析官方 `agy usage --json` 输出为单张账号 `Quota` 卡（同账号各模型组窗口合并轮转展示）。
pub fn parse_agy_usage_json(raw: &str, read_at: &str) -> Result<Vec<Quota>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("agy usage 返回为空".into());
    }
    let envelope: CliEnvelope =
        serde_json::from_str(trimmed).map_err(|err| format!("agy usage JSON 解析失败: {err}"))?;
    if !envelope.status.is_empty() && !envelope.status.eq_ignore_ascii_case("SUCCESS") {
        let detail = envelope
            .error
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(envelope.status.as_str());
        return Err(format!("agy usage 返回失败状态: {detail}"));
    }
    let groups = envelope
        .command
        .and_then(|cmd| cmd.data)
        .map(|data| data.groups)
        .unwrap_or_default();
    if groups.is_empty() {
        return Err("agy usage 未包含额度分组数据".into());
    }

    let mut windows = Vec::new();
    let mut group_labels = Vec::new();
    for group in groups {
        let display_name = classify_group_label(&group);
        let mut group_windows = Vec::with_capacity(group.buckets.len());
        for bucket in &group.buckets {
            let Some(raw_fraction) = bucket.remaining_fraction else {
                continue;
            };
            if !raw_fraction.is_finite() {
                continue;
            }
            let clamped = raw_fraction.clamp(0.0, 1.0);
            let remaining = round2(clamped * 100.0);
            let used = round2((100.0 - remaining).clamp(0.0, 100.0));
            let resets_at = bucket
                .reset_time
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            group_windows.push(QuotaWindow {
                name: normalize_window_name(&bucket.window, &bucket.name),
                used: Some(used),
                remaining: Some(remaining),
                resets_at,
                unlimited: false,
                display: None,
                amount: None,
                limit: None,
                unit: None,
                family: Some(display_name.clone()),
                pool: None,
                samples: Vec::new(),
            });
        }
        if group_windows.is_empty() {
            continue;
        }
        // 同组内先展示短周期（5h），再展示长周期（weekly）。
        group_windows.sort_by_key(|w| window_sort_key(&w.name));
        if !group_labels
            .iter()
            .any(|existing| existing == &display_name)
        {
            group_labels.push(display_name);
        }
        windows.extend(group_windows);
    }
    if windows.is_empty() {
        return Err("agy usage 未解析到有效额度窗口".into());
    }
    Ok(vec![Quota {
        provider: format!("{}/account", crate::agy::PROVIDER),
        name: "Antigravity".into(),
        user: String::new(),
        kind: "plan".into(),
        plan: group_labels.join(" · "),
        windows,
        balance: None,
        error: None,
        read_at: Some(read_at.to_owned()),
        as_of: None,
        pin: None,
    }])
}

fn window_sort_key(name: &str) -> u32 {
    match name {
        "5h" => 1,
        "daily" => 2,
        "weekly" => 3,
        "monthly" => 4,
        _ => 10,
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn classify_group_label(group: &CliUsageGroup) -> String {
    let lower = group.name.trim().to_ascii_lowercase();
    let has_3p_bucket = group
        .buckets
        .iter()
        .any(|b| b.id.trim().to_ascii_lowercase().starts_with("3p-"));
    let has_gemini_bucket = group
        .buckets
        .iter()
        .any(|b| b.id.trim().to_ascii_lowercase().starts_with("gemini-"));

    if lower.contains("gemini") || has_gemini_bucket {
        return "Gemini".into();
    }
    if lower.contains("claude") || lower.contains("gpt") || has_3p_bucket {
        return "Claude / GPT".into();
    }
    if group.name.trim().is_empty() {
        "Antigravity".into()
    } else {
        group.name.trim().to_owned()
    }
}

fn normalize_window_name(window: &str, fallback_name: &str) -> String {
    let w = window.trim().to_ascii_lowercase();
    match w.as_str() {
        "5h" | "5hr" | "5hrs" | "five_hour" | "five-hour" | "5 hours" => "5h".into(),
        "weekly" | "week" | "7d" | "7 days" => "weekly".into(),
        "daily" | "day" | "24h" => "daily".into(),
        "monthly" | "month" => "monthly".into(),
        "" => {
            let fb = fallback_name.trim();
            if fb.is_empty() {
                "额度".into()
            } else {
                fb.to_owned()
            }
        }
        _ => window.trim().to_owned(),
    }
}

pub fn load_cached(path: &Path) -> Option<CachedAgyQuota> {
    let raw = fs::read_to_string(path).ok()?;
    let persisted: PersistedAgyQuota = serde_json::from_str(&raw).ok()?;
    if persisted.version != CACHE_VERSION || persisted.quotas.is_empty() {
        return None;
    }
    Some(CachedAgyQuota {
        fetched_at_unix_secs: persisted.fetched_at_unix_secs,
        quotas: persisted.quotas,
    })
}

pub fn save_cached(path: &Path, fetched_at_unix_secs: u64, quotas: &[Quota]) {
    if quotas.is_empty() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = PersistedAgyQuota {
        version: CACHE_VERSION,
        fetched_at_unix_secs,
        quotas: quotas.to_vec(),
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(path);
            if fs::rename(&tmp, path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

/// 定位本机官方 `agy` 可执行文件：先走 PATH，再检查官方常见安装目录。
pub fn resolve_agy_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) { "agy.exe" } else { "agy" };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    fallback_binary_paths()
        .into_iter()
        .find(|candidate| candidate.is_file())
}

fn fallback_binary_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            paths.push(PathBuf::from(local).join("agy").join("bin").join("agy.exe"));
        }
        let home = crate::paths::directories_base();
        paths.push(home.join(".local").join("bin").join("agy.exe"));
        paths.push(home.join(".agy").join("bin").join("agy.exe"));
    }
    #[cfg(not(windows))]
    {
        let home = crate::paths::directories_base();
        paths.push(home.join(".local").join("bin").join("agy"));
        paths.push(PathBuf::from("/usr/local/bin/agy"));
        paths.push(PathBuf::from("/opt/homebrew/bin/agy"));
    }
    paths
}

fn read_bounded<R: Read>(mut reader: R) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while buf.len() < MAX_OUTPUT_BYTES {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(MAX_OUTPUT_BYTES - buf.len());
                buf.extend_from_slice(&chunk[..take]);
                if take < n {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

/// 调用官方 `agy usage --json` 获取当前登录账号额度（单次执行、带 12s 超时与无黑框标志）。
pub fn fetch_agy_quotas() -> Result<Vec<Quota>, AgyQuotaError> {
    let Some(binary) = resolve_agy_binary() else {
        return Err(AgyQuotaError::NotInstalled);
    };
    let mut cmd = Command::new(&binary);
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            AgyQuotaError::NotInstalled
        } else {
            AgyQuotaError::Failed(format!("启动 agy usage 失败: {err}"))
        }
    })?;

    let stdout_handle = child
        .stdout
        .take()
        .map(|pipe| std::thread::spawn(move || read_bounded(pipe)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|pipe| std::thread::spawn(move || read_bounded(pipe)));

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= CLI_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(AgyQuotaError::Failed("agy usage 执行超时".into()));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AgyQuotaError::Failed(format!("等待 agy usage 失败: {err}")));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);

    if !status.success() {
        let detail = stderr
            .trim()
            .lines()
            .next()
            .or_else(|| stdout.trim().lines().next())
            .unwrap_or("命令返回非零状态");
        return Err(AgyQuotaError::Failed(format!(
            "agy usage 失败 ({}): {detail}",
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into())
        )));
    }

    let read_at = Utc::now().to_rfc3339();
    parse_agy_usage_json(&stdout, &read_at).map_err(AgyQuotaError::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JSON: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.30088353157043457,
                                "reset_time": "2026-12-13T05:37:37Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.957990288734436,
                                "reset_time": "2026-12-11T15:52:34Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "description": "Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.9889712333679199,
                                "reset_time": "2026-12-12T04:53:00Z"
                            },
                            {
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 1
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parses_official_agy_usage_json() {
        let quotas = parse_agy_usage_json(SAMPLE_JSON, "2026-12-11T12:50:00Z").unwrap();
        assert_eq!(quotas.len(), 1);

        let account = &quotas[0];
        assert_eq!(account.provider, "antigravity/account");
        assert_eq!(account.name, "Antigravity");
        assert_eq!(account.kind, "plan");
        assert_eq!(account.plan, "Gemini · Claude / GPT");
        assert_eq!(account.read_at.as_deref(), Some("2026-12-11T12:50:00Z"));
        assert_eq!(account.windows.len(), 4);

        assert_eq!(account.windows[0].family.as_deref(), Some("Gemini"));
        assert_eq!(account.windows[0].name, "5h");
        assert_eq!(account.windows[0].remaining, Some(95.8));
        assert_eq!(account.windows[0].used, Some(4.2));

        assert_eq!(account.windows[1].family.as_deref(), Some("Gemini"));
        assert_eq!(account.windows[1].name, "weekly");
        assert_eq!(account.windows[1].remaining, Some(30.09));
        assert_eq!(account.windows[1].used, Some(69.91));
        assert_eq!(
            account.windows[1].resets_at.as_deref(),
            Some("2026-12-13T05:37:37Z")
        );

        assert_eq!(account.windows[2].family.as_deref(), Some("Claude / GPT"));
        assert_eq!(account.windows[2].name, "5h");
        assert_eq!(account.windows[2].used, Some(0.0));
        assert_eq!(account.windows[2].remaining, Some(100.0));
        assert_eq!(account.windows[2].resets_at, None);

        assert_eq!(account.windows[3].family.as_deref(), Some("Claude / GPT"));
        assert_eq!(account.windows[3].name, "weekly");
        assert_eq!(account.windows[3].remaining, Some(98.9));
        assert_eq!(account.windows[3].used, Some(1.1));
    }

    #[test]
    fn rejects_error_status_or_empty_groups() {
        assert!(parse_agy_usage_json("", "2026-12-11T12:50:00Z").is_err());
        assert!(parse_agy_usage_json(
            r#"{"status":"ERROR","error":"unauthenticated"}"#,
            "2026-12-11T12:50:00Z"
        )
        .is_err());
        assert!(parse_agy_usage_json(
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#,
            "2026-12-11T12:50:00Z"
        )
        .is_err());
    }

    #[test]
    fn cooldown_and_backoff_curve() {
        let normal = cooldown_for_attempt(0, 3);
        assert_eq!(normal, Duration::from_secs(63));
        assert_eq!(cooldown_for_attempt(1, 0), Duration::from_secs(120));
        assert_eq!(cooldown_for_attempt(2, 0), Duration::from_secs(300));
        assert_eq!(cooldown_for_attempt(3, 0), Duration::from_secs(600));
        assert_eq!(cooldown_for_attempt(4, 0), Duration::from_secs(1800));
        assert_eq!(cooldown_for_attempt(99, 0), Duration::from_secs(1800));
    }

    #[test]
    fn cache_roundtrip_and_corrupt_fallback() {
        let dir =
            std::env::temp_dir().join(format!("magpie-hud-agy-quota-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cache = dir.join("agy-quota-v1.json");
        let quotas = parse_agy_usage_json(SAMPLE_JSON, "2026-12-11T12:50:00Z").unwrap();
        save_cached(&cache, 1_796_993_400, &quotas);
        let loaded = load_cached(&cache).expect("cached quotas");
        assert_eq!(loaded.fetched_at_unix_secs, 1_796_993_400);
        assert_eq!(loaded.quotas, quotas);

        fs::write(&cache, "{corrupt json").unwrap();
        assert!(load_cached(&cache).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
