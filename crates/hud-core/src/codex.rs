//! Codex（Desktop / CLI）本地只读采集与运行态读取。
//! 从 rollout 日志采集元数据、Token 计数和本机额度快照，不保存聊天正文。

use crate::telemetry::{Quota, QuotaWindow};
use chrono::{DateTime, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const AGENT_DESKTOP: &str = "ChatGPT";
pub const AGENT_CLI: &str = "Codex CLI";
pub const PROVIDER: &str = "codex";
pub const RID_PREFIX: &str = "codex:";

const MAX_DURATION_MS: i64 = 600_000;
const MIN_DURATION_MS: i64 = 100;
const RUNNING_STALE_SECS: i64 = 15 * 60;
const ACTIVE_SCAN_WINDOW_SECS: i64 = 10 * 60;
const FULL_SWEEP_INTERVAL_SECS: u64 = 60;
// 游标结构或采集范围变更时递增，升级时重扫一次，按 rid 去重。
const CURSOR_CACHE_VERSION: u32 = 7;

pub(crate) fn cursor_cache_name() -> String {
    format!("codex-cursors-v{CURSOR_CACHE_VERSION}.json")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexConfig {
    pub enabled: bool,
    pub home_dir: Option<PathBuf>,
}

impl CodexConfig {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn resolve(enabled: bool, dir: &str) -> Self {
        if !enabled {
            return Self::disabled();
        }
        let home = if !dir.trim().is_empty() {
            PathBuf::from(dir.trim())
        } else if let Some(env_home) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(env_home)
        } else {
            crate::paths::directories_base().join(".codex")
        };
        Self {
            enabled: true,
            home_dir: Some(home),
        }
    }

    pub fn has_sources(&self) -> bool {
        self.enabled && self.home_dir.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexRunningSession {
    pub conversation_id: String,
    pub root_session_id: String,
    pub subagent_id: Option<String>,
    pub agent: String,
    pub title: String,
    pub child_label: Option<String>,
    pub started_at: String,
    pub started_ms: i64,
    pub updated_at: String,
    pub model: String,
    pub effort: String,
}

#[derive(Clone, Debug, Default)]
pub struct CodexLiveUpdate {
    pub titles: HashMap<String, String>,
    pub child_labels: HashMap<String, String>,
    pub running: Vec<CodexRunningSession>,
    pub quota: Option<Quota>,
    pub metadata_changed: bool,
    pub ledger_updated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DesktopQuota {
    timestamp_ms: i64,
    plan: String,
    windows: Vec<DesktopWindow>,
    balance: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DesktopWindow {
    used_percent: f64,
    window_minutes: u32,
    resets_at: Option<i64>,
}

impl DesktopQuota {
    fn parse(timestamp_ms: i64, limits: &Value) -> Option<Self> {
        if limits["limit_id"].as_str().is_some_and(|id| id != "codex") {
            return None;
        }
        let windows: Vec<_> = ["primary", "secondary"]
            .into_iter()
            .filter_map(|key| DesktopWindow::deserialize(&limits[key]).ok())
            .filter(|w| w.window_minutes > 0 && (0.0..=100.0).contains(&w.used_percent))
            .collect();
        if windows.is_empty() {
            return None;
        }
        let credits = &limits["credits"];
        let balance = if credits["unlimited"] == true {
            Some("积分不限量".into())
        } else if credits["has_credits"] == true {
            let value = &credits["balance"];
            value
                .as_f64()
                .or_else(|| value.as_str()?.parse::<f64>().ok())
                .filter(|n| n.is_finite())
                .map(|n| format!("{n:.2} 积分"))
        } else {
            None
        };
        Some(Self {
            timestamp_ms,
            plan: limits["plan_type"].as_str().unwrap_or_default().to_owned(),
            windows,
            balance,
        })
    }

    fn current(&self, now: DateTime<Utc>) -> Option<Quota> {
        let mut windows = Vec::new();
        for w in &self.windows {
            let minutes = w.window_minutes;
            let reset = w
                .resets_at
                .and_then(|s| DateTime::<Utc>::from_timestamp(s, 0));
            let expires = reset.map_or(self.timestamp_ms / 1000 + i64::from(minutes) * 60, |t| {
                t.timestamp()
            });
            if expires <= now.timestamp() {
                continue;
            }
            let name = match minutes {
                10080 => "每周".into(),
                m if m % 1440 == 0 => format!("{}天", m / 1440),
                m if m % 60 == 0 => format!("{}h", m / 60),
                m => format!("{m}m"),
            };
            windows.push(QuotaWindow {
                name,
                used: Some(w.used_percent),
                remaining: Some(100.0 - w.used_percent),
                resets_at: reset.map(|t| t.to_rfc3339()),
                ..Default::default()
            });
        }
        (!windows.is_empty()).then(|| Quota {
            provider: PROVIDER.into(),
            name: AGENT_DESKTOP.into(),
            user: AGENT_DESKTOP.into(),
            kind: "subscription".into(),
            plan: self.plan.clone(),
            windows,
            balance: self.balance.clone(),
            read_at: Some(format_utc_ms(self.timestamp_ms)),
            ..Default::default()
        })
    }
}

// 首次轮询完成前只读取额度，不把旧版游标偏移量导入采集器。
pub(crate) fn cached_quota(dir: &Path) -> Option<Quota> {
    #[derive(Deserialize)]
    struct Cache {
        cursors: HashMap<String, Reading>,
    }
    #[derive(Deserialize)]
    struct Reading {
        quota: Option<DesktopQuota>,
    }
    if dir.as_os_str().is_empty() {
        return None;
    }
    [
        cursor_cache_name(),
        "codex-cursors-v5.json".into(),
        "codex-cursors-v1.json".into(),
    ]
    .into_iter()
    .find_map(|name| {
        let cache: Cache = serde_json::from_slice(&fs::read(dir.join(name)).ok()?).ok()?;
        cache
            .cursors
            .into_values()
            .filter_map(|entry| entry.quota)
            .max_by_key(|q| q.timestamp_ms)?
            .current(Utc::now())
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }

    fn modified_ms(&self) -> Option<i64> {
        self.modified
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveTurn {
    turn_id: Option<String>,
    started_ms: i64,
    started_at: String,
    updated_ms: i64,
    updated_at: String,
}

#[derive(Clone, Debug, Default)]
struct RolloutCursor {
    stamp: FileStamp,
    offset: u64,
    pending: Vec<u8>,
    session_meta_seen: bool,
    session_created_ms: Option<i64>,
    replay_end_ordinal: Option<u64>,
    line_ordinal: u64,
    replaying_parent: bool,
    replay_anchor_ms: Option<i64>,
    replayed_turn_id: Option<String>,
    session_id: String,
    agent: String,
    parent_session_id: Option<String>,
    child_label: Option<String>,
    cwd_label: String,
    skip_gateway: bool,
    openai_direct: bool,
    quota: Option<Box<DesktopQuota>>,
    current_model: String,
    current_effort: String,
    current_turn: i64,
    current_turn_id: Option<String>,
    current_turn_start_ms: Option<i64>,
    step_start_ms: Option<i64>,
    first_output_ms: Option<i64>,
    first_tool_output_ms: Option<i64>,
    last_total_tokens: Option<(u64, u64, u64)>,
    token_seq: u64,
    active_turn: Option<ActiveTurn>,
}

impl RolloutCursor {
    fn start_step(&mut self, start_ms: Option<i64>) {
        self.step_start_ms = start_ms;
        self.first_output_ms = None;
        self.first_tool_output_ms = None;
    }

    fn note_output(&mut self, started_ms: Option<i64>, event_ms: Option<i64>) {
        let (Some(start), Some(first), Some(end)) = (self.step_start_ms, started_ms, event_ms)
        else {
            return;
        };
        if start < first && first <= end {
            self.first_output_ms = Some(self.first_output_ms.map_or(first, |ms| ms.min(first)));
        }
    }

    fn note_tool_output(&mut self, created_ms: Option<i64>, event_ms: Option<i64>) {
        let (Some(start), Some(first), Some(end)) = (self.step_start_ms, created_ms, event_ms)
        else {
            return;
        };
        if start < first && first <= end {
            self.first_tool_output_ms =
                Some(self.first_tool_output_ms.map_or(first, |ms| ms.min(first)));
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedCursorFile {
    version: u32,
    #[serde(default)]
    quota_history: crate::quota_history::History,
    cursors: HashMap<String, PersistedRolloutCursor>,
}

#[derive(Serialize, Deserialize)]
struct PersistedRolloutCursor {
    modified_secs: Option<i64>,
    modified_nanos: Option<u32>,
    len: u64,
    offset: u64,
    #[serde(default)]
    session_meta_seen: bool,
    #[serde(default)]
    session_created_ms: Option<i64>,
    #[serde(default)]
    replay_end_ordinal: Option<u64>,
    #[serde(default)]
    line_ordinal: u64,
    #[serde(default)]
    replaying_parent: bool,
    #[serde(default)]
    replay_anchor_ms: Option<i64>,
    #[serde(default)]
    replayed_turn_id: Option<String>,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    child_label: Option<String>,
    #[serde(default)]
    cwd_label: String,
    #[serde(default)]
    skip_gateway: bool,
    #[serde(default, alias = "desktop_openai")]
    openai_direct: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota: Option<Box<DesktopQuota>>,
    #[serde(default)]
    current_model: String,
    #[serde(default)]
    current_effort: String,
    #[serde(default)]
    current_turn: i64,
    #[serde(default)]
    current_turn_id: Option<String>,
    #[serde(default)]
    current_turn_start_ms: Option<i64>,
    #[serde(default)]
    step_start_ms: Option<i64>,
    #[serde(default)]
    first_output_ms: Option<i64>,
    #[serde(default)]
    first_tool_output_ms: Option<i64>,
    #[serde(default)]
    last_total_tokens: Option<(u64, u64, u64)>,
    #[serde(default)]
    token_seq: u64,
    #[serde(default)]
    active_turn: Option<ActiveTurn>,
}

#[derive(Deserialize)]
struct SeenRow<'a> {
    #[serde(default, borrow)]
    rid: Option<std::borrow::Cow<'a, str>>,
    #[serde(default)]
    ttft_exact: Option<bool>,
}

#[derive(Default)]
struct GatewayProviderCache {
    stamp: Option<FileStamp>,
    gateway_providers: HashSet<String>,
}

impl GatewayProviderCache {
    fn refresh(&mut self, config_path: &Path) {
        let stamp = FileStamp::read(config_path);
        if stamp == self.stamp {
            return;
        }
        self.stamp = stamp;
        self.gateway_providers.clear();
        let Ok(content) = fs::read_to_string(config_path) else {
            return;
        };
        parse_gateway_providers_toml(&content, &mut self.gateway_providers);
    }

    fn is_gateway_provider(&self, provider: &str) -> bool {
        let key = provider.trim().to_lowercase();
        if key.is_empty() || key == "openai" || key == "chatgpt" {
            return false;
        }
        key.contains("magpie") || self.gateway_providers.contains(&key)
    }
}

/// 轻量解析 `~/.codex/config.toml` 的 `[model_providers.<name>]` 表，
/// 识别 `base_url` 指向本机回环或 Magpie 网关的自定义 provider，防止与 Magpie 账本重复计数。
fn parse_gateway_providers_toml(content: &str, out: &mut HashSet<String>) {
    let mut current_provider: Option<String> = None;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            if let Some(rest) = section.strip_prefix("model_providers.") {
                let name = rest
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_lowercase();
                current_provider = (!name.is_empty()).then_some(name);
            } else {
                current_provider = None;
            }
            continue;
        }
        let Some(provider) = current_provider.as_deref() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "base_url" {
            continue;
        }
        let raw_val = value.split('#').next().unwrap_or("").trim();
        let url = raw_val
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_lowercase();
        if is_local_gateway_url(&url) {
            out.insert(provider.to_owned());
        }
    }
}

fn is_local_gateway_url(url: &str) -> bool {
    url.contains("magpie")
        || url.contains("://127.0.0.1")
        || url.contains("://localhost")
        || url.contains("://[::1]")
        || url.contains("://0.0.0.0")
}

/// 增量读取 `~/.codex/sessions/**/rollout-*.jsonl`（及 `archived_sessions/`），
/// 将纯元数据事件追加到 `codex_usage_path`（不含聊天正文）。
pub struct CodexCollector {
    config: CodexConfig,
    ledger_path: PathBuf,
    cursor_cache_path: Option<PathBuf>,
    gateway_cache: GatewayProviderCache,
    files: HashMap<PathBuf, RolloutCursor>,
    // 记录 rid 是否仍需回填，避免重复事件触发整份账本的重写。
    seen: HashMap<String, bool>,
    last_titles: HashMap<String, String>,
    last_child_labels: HashMap<String, String>,
    last_running: Vec<CodexRunningSession>,
    last_quota: Option<Quota>,
    quota_history: crate::quota_history::History,
    last_full_sweep: Option<std::time::Instant>,
    seen_loaded: bool,
    cursors_loaded: bool,
}

impl CodexCollector {
    pub fn new(config: CodexConfig, ledger_path: PathBuf) -> Self {
        Self {
            config,
            ledger_path,
            cursor_cache_path: None,
            gateway_cache: GatewayProviderCache::default(),
            files: HashMap::new(),
            seen: HashMap::new(),
            last_titles: HashMap::new(),
            last_child_labels: HashMap::new(),
            last_running: Vec::new(),
            last_quota: None,
            quota_history: Default::default(),
            last_full_sweep: None,
            seen_loaded: false,
            cursors_loaded: false,
        }
    }

    pub fn with_cursor_cache(mut self, path: PathBuf) -> Self {
        self.cursor_cache_path = Some(path);
        self
    }

    pub fn ledger_path(&self) -> &Path {
        &self.ledger_path
    }

    fn load_seen(&mut self) {
        if self.seen_loaded {
            return;
        }
        self.seen_loaded = true;
        let Ok(file) = File::open(&self.ledger_path) else {
            return;
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if let Ok(row) = serde_json::from_str::<SeenRow<'_>>(&line) {
                if let Some(rid) = row.rid.as_deref().filter(|s| !s.is_empty()) {
                    self.seen
                        .insert(rid.to_owned(), row.ttft_exact != Some(true));
                }
            }
            line.clear();
        }
    }

    fn load_cursors(&mut self) {
        if self.cursors_loaded {
            return;
        }
        self.cursors_loaded = true;
        let Some(path) = self.cursor_cache_path.as_deref() else {
            return;
        };
        let Ok(bytes) = fs::read(path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_slice::<PersistedCursorFile>(&bytes) else {
            return;
        };
        if parsed.version != CURSOR_CACHE_VERSION {
            return;
        }
        self.quota_history = parsed.quota_history;
        for (file_path, entry) in parsed.cursors {
            let modified = entry
                .modified_secs
                .zip(entry.modified_nanos)
                .map(|(s, n)| unix_to_system_time(s, n));
            self.files.insert(
                PathBuf::from(file_path),
                RolloutCursor {
                    stamp: FileStamp {
                        modified,
                        len: entry.len,
                    },
                    offset: entry.offset,
                    pending: Vec::new(),
                    session_meta_seen: entry.session_meta_seen,
                    session_created_ms: entry.session_created_ms,
                    replay_end_ordinal: entry.replay_end_ordinal,
                    line_ordinal: entry.line_ordinal,
                    replaying_parent: entry.replaying_parent,
                    replay_anchor_ms: entry.replay_anchor_ms,
                    replayed_turn_id: entry.replayed_turn_id,
                    session_id: entry.session_id,
                    agent: entry.agent,
                    parent_session_id: entry.parent_session_id,
                    child_label: entry.child_label,
                    cwd_label: entry.cwd_label,
                    skip_gateway: entry.skip_gateway,
                    openai_direct: entry.openai_direct,
                    quota: entry.quota,
                    current_model: entry.current_model,
                    current_effort: entry.current_effort,
                    current_turn: entry.current_turn,
                    current_turn_id: entry.current_turn_id,
                    current_turn_start_ms: entry.current_turn_start_ms,
                    step_start_ms: entry.step_start_ms,
                    first_output_ms: entry.first_output_ms,
                    first_tool_output_ms: entry.first_tool_output_ms,
                    last_total_tokens: entry.last_total_tokens,
                    token_seq: entry.token_seq,
                    active_turn: entry.active_turn,
                },
            );
        }
    }

    fn save_cursors(&self) {
        let Some(path) = self.cursor_cache_path.as_deref() else {
            return;
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        let mut cursors = HashMap::with_capacity(self.files.len());
        for (file_path, cursor) in &self.files {
            let safe_offset = cursor.offset.saturating_sub(cursor.pending.len() as u64);
            let (modified_secs, modified_nanos) =
                match cursor.stamp.modified.and_then(system_time_to_unix) {
                    Some((s, n)) => (Some(s), Some(n)),
                    None => (None, None),
                };
            cursors.insert(
                file_path.to_string_lossy().into_owned(),
                PersistedRolloutCursor {
                    modified_secs,
                    modified_nanos,
                    len: cursor.stamp.len,
                    offset: safe_offset,
                    session_meta_seen: cursor.session_meta_seen,
                    session_created_ms: cursor.session_created_ms,
                    replay_end_ordinal: cursor.replay_end_ordinal,
                    line_ordinal: cursor.line_ordinal,
                    replaying_parent: cursor.replaying_parent,
                    replay_anchor_ms: cursor.replay_anchor_ms,
                    replayed_turn_id: cursor.replayed_turn_id.clone(),
                    session_id: cursor.session_id.clone(),
                    agent: cursor.agent.clone(),
                    parent_session_id: cursor.parent_session_id.clone(),
                    child_label: cursor.child_label.clone(),
                    cwd_label: cursor.cwd_label.clone(),
                    skip_gateway: cursor.skip_gateway,
                    openai_direct: cursor.openai_direct,
                    quota: cursor.quota.clone(),
                    current_model: cursor.current_model.clone(),
                    current_effort: cursor.current_effort.clone(),
                    current_turn: cursor.current_turn,
                    current_turn_id: cursor.current_turn_id.clone(),
                    current_turn_start_ms: cursor.current_turn_start_ms,
                    step_start_ms: cursor.step_start_ms,
                    first_output_ms: cursor.first_output_ms,
                    first_tool_output_ms: cursor.first_tool_output_ms,
                    last_total_tokens: cursor.last_total_tokens,
                    token_seq: cursor.token_seq,
                    active_turn: cursor.active_turn.clone(),
                },
            );
        }
        let payload = PersistedCursorFile {
            version: CURSOR_CACHE_VERSION,
            quota_history: self.quota_history.clone(),
            cursors,
        };
        let Ok(json) = serde_json::to_vec(&payload) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, &json).is_ok() && fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    pub fn poll(&mut self) -> CodexLiveUpdate {
        self.poll_at(Utc::now())
    }

    pub fn poll_at(&mut self, now: DateTime<Utc>) -> CodexLiveUpdate {
        if !self.config.has_sources() {
            return CodexLiveUpdate::default();
        }
        let Some(home_dir) = self.config.home_dir.clone() else {
            return CodexLiveUpdate::default();
        };
        self.load_seen();
        self.load_cursors();
        self.gateway_cache.refresh(&home_dir.join("config.toml"));

        let do_full_sweep = self
            .last_full_sweep
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(FULL_SWEEP_INTERVAL_SECS));
        let active_cutoff_ms = now.timestamp_millis() - ACTIVE_SCAN_WINDOW_SECS * 1000;
        let targets = self.collect_target_files(&home_dir, now, do_full_sweep, active_cutoff_ms);
        if do_full_sweep {
            self.last_full_sweep = Some(std::time::Instant::now());
        }

        let mut batch = UsageBatch::default();
        let mut cursors_changed = false;
        self.quota_history.prune(now.timestamp());
        for path in targets {
            cursors_changed |= self.scan_rollout_file(&path, &mut batch, now);
        }

        // 清理已从磁盘删除的旧游标（仅在全量扫描时回收，避免热路径额外 stat）。
        if do_full_sweep {
            let before = self.files.len();
            self.files.retain(|p, _| p.is_file());
            if self.files.len() != before {
                cursors_changed = true;
            }
        }

        let backfill = batch.backfill(&self.ledger_path);
        let appended =
            !batch.lines.is_empty() && append_lines(&self.ledger_path, &batch.lines).is_ok();
        let ledger_updated = appended || matches!(backfill, Ok(true));
        if backfill.is_err() || (!batch.lines.is_empty() && !appended) {
            // 写入失败后从上次成功保存的位置重试，不能让新游标跳过未落盘的记录。
            self.files.clear();
            self.seen.clear();
            self.seen_loaded = false;
            self.cursors_loaded = false;
            self.last_full_sweep = None;
            return CodexLiveUpdate {
                ledger_updated,
                ..Default::default()
            };
        } else if cursors_changed {
            self.save_cursors();
        }

        let mut titles = HashMap::new();
        let mut child_labels = HashMap::new();
        let mut running = Vec::new();
        for cursor in self.files.values() {
            if cursor.skip_gateway || cursor.session_id.is_empty() {
                continue;
            }
            let (root_session_id, subagent_id) = match &cursor.parent_session_id {
                Some(parent) if !parent.is_empty() && parent != &cursor.session_id => {
                    (parent.clone(), Some(cursor.session_id.clone()))
                }
                _ => (cursor.session_id.clone(), None),
            };
            if subagent_id.is_none() && !cursor.cwd_label.is_empty() {
                titles
                    .entry(root_session_id.clone())
                    .or_insert_with(|| cursor.cwd_label.clone());
            }
            if let (Some(sub_id), Some(label)) = (&subagent_id, &cursor.child_label) {
                if !label.is_empty() {
                    child_labels.insert(sub_id.clone(), label.clone());
                }
            }
            if let Some(active) = &cursor.active_turn {
                let last_activity_ms = cursor
                    .stamp
                    .modified_ms()
                    .map(|m| m.max(active.updated_ms))
                    .unwrap_or(active.updated_ms);
                let age_secs = (now.timestamp_millis() - last_activity_ms) / 1000;
                if age_secs <= RUNNING_STALE_SECS {
                    let agent = if cursor.agent.is_empty() {
                        AGENT_CLI.to_string()
                    } else {
                        cursor.agent.clone()
                    };
                    running.push(CodexRunningSession {
                        conversation_id: cursor.session_id.clone(),
                        root_session_id,
                        subagent_id,
                        agent,
                        title: cursor.cwd_label.clone(),
                        child_label: cursor.child_label.clone(),
                        started_at: active.started_at.clone(),
                        started_ms: active.started_ms,
                        updated_at: active.updated_at.clone(),
                        model: cursor.current_model.clone(),
                        effort: cursor.current_effort.clone(),
                    });
                }
            }
        }
        running.sort_by(|a, b| {
            b.started_ms
                .cmp(&a.started_ms)
                .then_with(|| a.conversation_id.cmp(&b.conversation_id))
        });

        let mut quota = self
            .files
            .values()
            .filter_map(|cursor| cursor.quota.as_deref())
            .max_by_key(|reading| reading.timestamp_ms)
            .and_then(|reading| reading.current(now));
        if let Some(quota) = &mut quota {
            self.quota_history
                .record("codex", quota, now.timestamp(), true);
        }
        let metadata_changed = quota != self.last_quota
            || titles != self.last_titles
            || child_labels != self.last_child_labels
            || running != self.last_running;
        if !metadata_changed {
            return CodexLiveUpdate {
                ledger_updated,
                ..Default::default()
            };
        }
        self.last_titles = titles.clone();
        self.last_child_labels = child_labels.clone();
        self.last_running = running.clone();
        self.last_quota = quota.clone();
        CodexLiveUpdate {
            titles,
            child_labels,
            running,
            quota,
            metadata_changed: true,
            ledger_updated,
        }
    }

    fn collect_target_files(
        &self,
        home_dir: &Path,
        now: DateTime<Utc>,
        full_sweep: bool,
        active_cutoff_ms: i64,
    ) -> Vec<PathBuf> {
        let mut seen_paths = HashSet::new();
        let mut result = Vec::new();
        let mut push_unique = |path: PathBuf| {
            if seen_paths.insert(path.clone()) {
                result.push(path);
            }
        };

        if full_sweep {
            collect_jsonl_recursive(&home_dir.join("sessions"), 4, &mut push_unique);
            collect_jsonl_recursive(&home_dir.join("archived_sessions"), 2, &mut push_unique);
            return result;
        }

        // 热路径：只扫描近期活跃/运行中的已知文件 + 当天（及跨日临界前一天）的 sessions 日期目录。
        for (path, cursor) in &self.files {
            if cursor.active_turn.is_some()
                || cursor
                    .stamp
                    .modified_ms()
                    .is_some_and(|ms| ms >= active_cutoff_ms)
            {
                push_unique(path.clone());
            }
        }
        let sessions_dir = home_dir.join("sessions");
        let local_today = now.with_timezone(&Local).date_naive();
        let utc_today = now.date_naive();
        let mut candidate_days = HashSet::new();
        candidate_days.insert(local_today);
        candidate_days.insert(utc_today);
        if let Some(yesterday) = local_today.pred_opt() {
            candidate_days.insert(yesterday);
        }
        for day in candidate_days {
            let day_dir = day_sessions_dir(&sessions_dir, day);
            collect_jsonl_recursive(&day_dir, 1, &mut push_unique);
        }
        result
    }

    fn scan_rollout_file(&mut self, path: &Path, out: &mut UsageBatch, now: DateTime<Utc>) -> bool {
        let Some(stamp) = FileStamp::read(path) else {
            return false;
        };
        let cursor = self.files.entry(path.to_path_buf()).or_default();
        if cursor.stamp == stamp && cursor.offset == stamp.len {
            return false;
        }
        if stamp.len < cursor.offset {
            *cursor = RolloutCursor::default();
        }
        let Ok(mut file) = File::open(path) else {
            return false;
        };
        if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
            return false;
        }
        let mut chunk = Vec::new();
        if file.read_to_end(&mut chunk).is_err() {
            return false;
        }
        cursor.offset += chunk.len() as u64;
        cursor.stamp = stamp;

        let mut raw_lines = Vec::new();
        for segment in chunk.split_inclusive(|b| *b == b'\n') {
            cursor.pending.extend_from_slice(segment);
            if segment.last() == Some(&b'\n') {
                raw_lines.push(std::mem::take(&mut cursor.pending));
            }
        }
        if raw_lines.is_empty() {
            return true;
        }

        let fallback_id = extract_session_id_from_filename(path);
        for line_bytes in raw_lines {
            let Ok(value) = serde_json::from_slice::<Value>(&line_bytes) else {
                continue;
            };
            let Some(obj) = value.as_object() else {
                continue;
            };
            let Some(kind) = obj.get("type").and_then(Value::as_str) else {
                continue;
            };
            let ts_str = obj.get("timestamp").and_then(Value::as_str).unwrap_or("");
            let ts_ms = parse_rfc3339_ms(ts_str);
            let payload = obj.get("payload").and_then(Value::as_object);
            let line_idx = cursor.line_ordinal;
            cursor.line_ordinal = cursor.line_ordinal.saturating_add(1);
            let in_ordinal_replay = cursor
                .replay_end_ordinal
                .is_some_and(|end| line_idx > 0 && line_idx < end);
            if cursor.replaying_parent && cursor.replay_end_ordinal.is_some() && !in_ordinal_replay
            {
                cursor.replaying_parent = false;
            }

            match kind {
                "session_meta" => {
                    if let Some(p) = payload {
                        let incoming_id = p
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if cursor.session_meta_seen {
                            // 分叉子代理 rollout 会在第 2 行回放父线程 session_meta，严禁覆盖子线程身份。
                            if incoming_id.is_some_and(|id| {
                                !cursor.session_id.is_empty() && id != cursor.session_id
                            }) || (cursor.parent_session_id.is_some()
                                && incoming_id != Some(cursor.session_id.as_str()))
                            {
                                cursor.replaying_parent = true;
                                cursor.replay_anchor_ms = ts_ms;
                            }
                            continue;
                        }
                        cursor.session_meta_seen = true;
                        cursor.session_created_ms = p
                            .get("timestamp")
                            .and_then(Value::as_str)
                            .and_then(parse_rfc3339_ms)
                            .or(ts_ms);
                        cursor.replay_end_ordinal = p
                            .get("subagent_history_start_ordinal")
                            .and_then(Value::as_u64);
                        if let Some(id) = incoming_id {
                            cursor.session_id = id.to_owned();
                        } else if cursor.session_id.is_empty() {
                            if let Some(id) = fallback_id.as_deref() {
                                cursor.session_id = id.to_owned();
                            }
                        }
                        let originator = p.get("originator").and_then(Value::as_str).unwrap_or("");
                        let source_val = p.get("source");
                        let client = classify_agent(originator, source_val);
                        cursor.agent = p
                            .get("harness")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(crate::harness::label)
                            .unwrap_or(client)
                            .to_owned();
                        if let Some((parent, child_label)) = extract_subagent_info(source_val) {
                            cursor.parent_session_id = Some(parent);
                            if let Some(label) = child_label {
                                cursor.child_label = Some(label);
                            }
                        }
                        if let Some(cwd) = p.get("cwd").and_then(Value::as_str) {
                            let label = cwd_basename(cwd);
                            if !label.is_empty() {
                                cursor.cwd_label = label;
                            }
                        }
                        let provider = p
                            .get("model_provider")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        cursor.skip_gateway = self.gateway_cache.is_gateway_provider(provider);
                        cursor.openai_direct = !cursor.skip_gateway
                            && (provider.is_empty()
                                || provider.eq_ignore_ascii_case("openai")
                                || provider.eq_ignore_ascii_case("chatgpt"));
                    }
                }
                "turn_context" => {
                    if let Some(p) = payload {
                        let turn_id = p
                            .get("turn_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let is_replay = in_ordinal_replay
                            || cursor.replaying_parent
                            || (turn_id.is_some() && turn_id == cursor.replayed_turn_id);
                        if let Some(model) = p
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if !is_replay || cursor.current_model.is_empty() {
                                cursor.current_model = model.to_owned();
                            }
                        }
                        if let Some(effort) = extract_effort(p) {
                            if !is_replay || cursor.current_effort.is_empty() {
                                cursor.current_effort = effort;
                            }
                        }
                        if is_replay {
                            if turn_id.is_some() && cursor.replayed_turn_id.is_none() {
                                cursor.replayed_turn_id = turn_id;
                            }
                            continue;
                        }
                        if cursor.current_turn == 0
                            || (turn_id.is_some() && turn_id != cursor.current_turn_id)
                        {
                            cursor.current_turn += 1;
                            cursor.current_turn_id = turn_id;
                            cursor.current_turn_start_ms = ts_ms;
                            cursor.start_step(ts_ms);
                        }
                    }
                }
                "response_item" => {
                    if in_ordinal_replay || cursor.replaying_parent {
                        continue;
                    }
                    if let Some(p) = payload {
                        let item_type = p.get("type").and_then(Value::as_str).unwrap_or("");
                        if matches!(
                            item_type,
                            "custom_tool_call_output"
                                | "function_call_output"
                                | "local_shell_call_output"
                                | "mcp_tool_call_output"
                        ) {
                            cursor.start_step(ts_ms);
                        } else if matches!(
                            item_type,
                            "custom_tool_call"
                                | "function_call"
                                | "local_shell_call"
                                | "mcp_tool_call"
                        ) {
                            if let Some(meta) = p
                                .get("internal_chat_message_metadata_passthrough")
                                .and_then(Value::as_object)
                            {
                                let turn = meta.get("turn_id").and_then(Value::as_str);
                                if turn
                                    .zip(cursor.current_turn_id.as_deref())
                                    .is_none_or(|(a, b)| a == b)
                                {
                                    let created_ms = meta
                                        .get("create_time")
                                        .and_then(Value::as_f64)
                                        .filter(|s| s.is_finite() && *s > 0.0)
                                        .map(|s| (s * 1000.0).round() as i64);
                                    cursor.note_tool_output(created_ms, ts_ms);
                                }
                            }
                        }
                        if let Some(ms) = ts_ms {
                            touch_active_turn(&mut cursor.active_turn, ms, ts_str);
                        }
                    }
                }
                "token_usage_record" => {
                    if cursor.skip_gateway {
                        continue;
                    }
                    if let Some(p) = payload {
                        let record_thread_id = p
                            .get("thread_id")
                            .or_else(|| p.get("session_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if cursor.session_meta_seen
                            && !cursor.session_id.is_empty()
                            && record_thread_id.is_some_and(|id| id != cursor.session_id)
                        {
                            continue;
                        }
                        cursor.replaying_parent = false;
                        if cursor.session_id.is_empty() {
                            if let Some(id) = record_thread_id {
                                cursor.session_id = id.to_owned();
                            } else if let Some(id) = fallback_id.as_deref() {
                                cursor.session_id = id.to_owned();
                            }
                        }
                        let model = p
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(cursor.current_model.as_str())
                            .to_owned();
                        if !model.is_empty() {
                            cursor.current_model = model.clone();
                        }
                        if let Some(tot) = p.get("thread_token_usage").and_then(parse_usage_counts)
                        {
                            cursor.last_total_tokens =
                                Some((tot.input_total, tot.cached_input, tot.output));
                        }
                        let Some(usage) = p.get("usage").and_then(parse_usage_counts) else {
                            continue;
                        };
                        let turn_id = p
                            .get("turn_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        if cursor.current_turn == 0
                            || (turn_id.is_some()
                                && cursor.current_turn_id.is_some()
                                && turn_id != cursor.current_turn_id)
                        {
                            cursor.current_turn += 1;
                            cursor.current_turn_id = turn_id;
                            cursor.current_turn_start_ms = ts_ms;
                            cursor.start_step(None);
                        }
                        let rid = match p
                            .get("response_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(resp_id) => format!("{RID_PREFIX}{resp_id}"),
                            None => {
                                cursor.token_seq += 1;
                                format!("{RID_PREFIX}{}:{}", cursor.session_id, cursor.token_seq)
                            }
                        };
                        if let Some(ms) = ts_ms {
                            touch_active_turn(&mut cursor.active_turn, ms, ts_str);
                        }
                        emit_usage_record(
                            cursor,
                            &mut self.seen,
                            rid,
                            ts_str,
                            ts_ms,
                            &model,
                            usage,
                            out,
                        );
                        cursor.start_step(ts_ms);
                    }
                }
                "event_msg" => {
                    let Some(p) = payload else { continue };
                    let Some(ev_type) = p.get("type").and_then(Value::as_str) else {
                        continue;
                    };
                    match ev_type {
                        "thread_settings_applied" => {
                            if cursor.replaying_parent && cursor.replay_end_ordinal.is_none() {
                                cursor.replaying_parent = false;
                            }
                        }
                        "task_started" => {
                            let payload_started_ms = p
                                .get("started_at")
                                .and_then(Value::as_i64)
                                .map(|s| s * 1000);
                            let turn_id = p
                                .get("turn_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            let started_before_thread = payload_started_ms
                                .zip(cursor.session_created_ms)
                                .is_some_and(|(s, c)| s + 1000 < c);
                            let is_root_turn_in_subagent = cursor.parent_session_id.is_some()
                                && p.get("turn_attribution")
                                    .and_then(|v| v.get("parent_turn_id"))
                                    .is_some_and(Value::is_null)
                                && turn_id.is_some()
                                && turn_id.as_deref()
                                    == p.get("root_turn_id").and_then(Value::as_str);
                            let replay_without_ordinal = cursor.replaying_parent
                                && cursor.replay_end_ordinal.is_none()
                                && !payload_started_ms
                                    .zip(cursor.session_created_ms)
                                    .is_some_and(|(s, c)| s + 1000 >= c)
                                && !ts_ms
                                    .zip(cursor.replay_anchor_ms)
                                    .is_some_and(|(t, a)| t - a >= 100);
                            if in_ordinal_replay
                                || started_before_thread
                                || is_root_turn_in_subagent
                                || replay_without_ordinal
                            {
                                if turn_id.is_some() {
                                    cursor.replayed_turn_id = turn_id;
                                }
                                continue;
                            }
                            cursor.replaying_parent = false;
                            let started_ms = ts_ms.or(payload_started_ms);
                            cursor.current_turn += 1;
                            cursor.current_turn_id = turn_id.clone();
                            cursor.current_turn_start_ms = started_ms;
                            cursor.start_step(started_ms);
                            if let Some(ms) = started_ms {
                                let ts_rfc = if !ts_str.is_empty() {
                                    ts_str.to_owned()
                                } else {
                                    format_utc_ms(ms)
                                };
                                cursor.active_turn = Some(ActiveTurn {
                                    turn_id,
                                    started_ms: ms,
                                    started_at: ts_rfc.clone(),
                                    updated_ms: ms,
                                    updated_at: ts_rfc,
                                });
                            }
                        }
                        "task_complete" | "turn_aborted" => {
                            if in_ordinal_replay || cursor.replaying_parent {
                                if cursor.replay_end_ordinal.is_none() {
                                    cursor.replaying_parent = false;
                                }
                                continue;
                            }
                            cursor.active_turn = None;
                            cursor.start_step(None);
                        }
                        "item_completed" => {
                            if in_ordinal_replay || cursor.replaying_parent {
                                continue;
                            }
                            let item_type = p
                                .get("item")
                                .and_then(|v| v.get("type"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let turn = p.get("turn_id").and_then(Value::as_str);
                            if turn
                                .zip(cursor.current_turn_id.as_deref())
                                .is_some_and(|(a, b)| a != b)
                            {
                                continue;
                            }
                            // task_complete 的首字延迟覆盖整轮，不能分摊给各次模型请求。
                            // 仅取当前步最早的模型输出开始时间，排除工具执行和消息完成时间。
                            match item_type {
                                "UserMessage" => cursor.start_step(ts_ms),
                                "Reasoning" | "AgentMessage" => cursor.note_output(
                                    p.get("started_at_ms").and_then(Value::as_i64),
                                    ts_ms,
                                ),
                                _ => {}
                            }
                            if let Some(ms) = ts_ms {
                                touch_active_turn(&mut cursor.active_turn, ms, ts_str);
                            }
                        }
                        "token_count" => {
                            if in_ordinal_replay || cursor.skip_gateway {
                                continue;
                            }
                            cursor.replaying_parent = false;
                            // 额度也会随空 info 或已计入账本的重复 token_count 到达。
                            if let Some(ms) = ts_ms.filter(|_| cursor.openai_direct) {
                                if let Some(reading) = p
                                    .get("rate_limits")
                                    .and_then(|limits| DesktopQuota::parse(ms, limits))
                                {
                                    if let Some(mut quota) = reading.current(now) {
                                        self.quota_history.record(
                                            "codex",
                                            &mut quota,
                                            now.timestamp(),
                                            false,
                                        );
                                    }
                                    if cursor.quota.as_ref().is_none_or(|q| ms >= q.timestamp_ms) {
                                        cursor.quota = Some(Box::new(reading));
                                    }
                                }
                            }
                            let Some(info) = p.get("info").and_then(Value::as_object) else {
                                continue;
                            };
                            let total = info.get("total_token_usage").and_then(parse_usage_counts);
                            let Some(tot) = total else {
                                continue;
                            };
                            let tot_sig = (tot.input_total, tot.cached_input, tot.output);
                            if tot_sig == (0, 0, 0) || cursor.last_total_tokens == Some(tot_sig) {
                                continue;
                            }
                            let prev_tot = cursor.last_total_tokens;
                            cursor.last_total_tokens = Some(tot_sig);
                            let usage = info
                                .get("last_token_usage")
                                .and_then(parse_usage_counts)
                                .unwrap_or_else(|| match prev_tot {
                                    Some((pi, pc, po)) => UsageCounts {
                                        input_total: tot.input_total.saturating_sub(pi),
                                        cached_input: tot.cached_input.saturating_sub(pc),
                                        output: tot.output.saturating_sub(po),
                                        reasoning_output: 0,
                                    },
                                    None => tot,
                                });
                            if cursor.session_id.is_empty() {
                                if let Some(id) = fallback_id.as_deref() {
                                    cursor.session_id = id.to_owned();
                                }
                            }
                            if cursor.current_turn == 0 {
                                cursor.current_turn = 1;
                                cursor.current_turn_start_ms = ts_ms;
                            }
                            cursor.token_seq += 1;
                            let rid = format!(
                                "{RID_PREFIX}{}:tc:{}",
                                cursor.session_id, cursor.token_seq
                            );
                            let model = cursor.current_model.clone();
                            emit_usage_record(
                                cursor,
                                &mut self.seen,
                                rid,
                                ts_str,
                                ts_ms,
                                &model,
                                usage,
                                out,
                            );
                            cursor.start_step(ts_ms);
                            if let Some(ms) = ts_ms {
                                touch_active_turn(&mut cursor.active_turn, ms, ts_str);
                            }
                        }
                        _ => {
                            if !in_ordinal_replay && !cursor.replaying_parent {
                                if let Some(ms) = ts_ms {
                                    touch_active_turn(&mut cursor.active_turn, ms, ts_str);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        true
    }
}

#[derive(Clone, Copy, Debug)]
struct UsageCounts {
    input_total: u64,
    cached_input: u64,
    output: u64,
    reasoning_output: u64,
}

fn parse_usage_counts(value: &Value) -> Option<UsageCounts> {
    let obj = value.as_object()?;
    let input_total = obj.get("input_tokens").and_then(Value::as_u64)?;
    let cached_input = obj
        .get("cached_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_output = obj
        .get("reasoning_output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(UsageCounts {
        input_total,
        cached_input,
        output,
        reasoning_output,
    })
}

#[derive(Default)]
struct UsageBatch {
    lines: Vec<String>,
    // 仅重扫已入账的请求时产生。序号生成的 rid 还需核对完成时间，避免误配。
    timings: HashMap<String, (i64, f64)>,
}

impl UsageBatch {
    fn backfill(&self, path: &Path) -> std::io::Result<bool> {
        if self.timings.is_empty() {
            return Ok(false);
        }
        let mut reader = BufReader::new(File::open(path)?);
        let tmp = path.with_extension(format!("ttft-{}.tmp", std::process::id()));
        let mut writer = std::io::BufWriter::new(File::create(&tmp)?);
        let result = (|| {
            let mut line = Vec::new();
            let mut changed = false;
            while reader.read_until(b'\n', &mut line)? > 0 {
                if let Some(row) = self.patched_row(&line) {
                    writeln!(writer, "{row}")?;
                    changed = true;
                } else {
                    writer.write_all(&line)?;
                }
                line.clear();
            }
            writer.flush()?;
            drop(writer);
            drop(reader);
            if changed {
                fs::rename(&tmp, path)?;
            }
            Ok(changed)
        })();
        if !matches!(result, Ok(true)) {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    fn patched_row(&self, line: &[u8]) -> Option<Value> {
        let mut row: Value = serde_json::from_slice(line).ok()?;
        let &(end, ttft) = self.timings.get(row["rid"].as_str()?)?;
        if row["ttft_exact"] == true
            || parse_rfc3339_ms(row["t"].as_str()?)? != end
            || row["ms"].as_f64()? <= ttft
        {
            return None;
        }
        row["ttft_ms"] = json!(ttft);
        row["ttft_exact"] = json!(true);
        Some(row)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_usage_record(
    cursor: &RolloutCursor,
    seen: &mut HashMap<String, bool>,
    rid: String,
    ts_str: &str,
    ts_ms: Option<i64>,
    model: &str,
    usage: UsageCounts,
    out: &mut UsageBatch,
) {
    if cursor.session_id.is_empty() || ts_str.is_empty() {
        return;
    }
    if usage.input_total == 0 && usage.output == 0 {
        return;
    }
    let duration_ms = ts_ms
        .zip(cursor.step_start_ms)
        .and_then(|(end, start)| compute_step_duration(start, end, usage.output));
    let first_output_ms = cursor.first_output_ms.or_else(|| {
        (usage.reasoning_output == 0)
            .then_some(cursor.first_tool_output_ms)
            .flatten()
    });
    let ttft_ms = duration_ms.and_then(|duration| {
        let delay = (first_output_ms? - cursor.step_start_ms?) as f64;
        (usage.output > 0 && delay > 0.0 && delay < duration).then_some(delay)
    });
    if let Some(needs_backfill) = seen.get_mut(&rid) {
        if *needs_backfill {
            if let (Some(end), Some(ttft)) = (ts_ms, ttft_ms) {
                out.timings.insert(rid, (end, ttft));
                *needs_backfill = false;
            }
        }
        return;
    }
    seen.insert(rid.clone(), false);
    // OpenAI / Codex 的 input_tokens 已包含 cached_input_tokens；
    // 写入 magpie-hud 账本时拆分为未命中输入 `in` 与 `cache_read`，
    // 使 `in + cache_read + out = total_tokens` 且缓存命中率与定价口径完全一致。
    let cache_read = usage.cached_input.min(usage.input_total);
    let uncached_input = usage.input_total.saturating_sub(cache_read);
    let agent = if cursor.agent.is_empty() {
        AGENT_CLI
    } else {
        cursor.agent.as_str()
    };
    let (root_session, subagent) = match &cursor.parent_session_id {
        Some(parent) if !parent.is_empty() && parent != &cursor.session_id => {
            (parent.as_str(), Some(cursor.session_id.as_str()))
        }
        _ => (cursor.session_id.as_str(), None),
    };
    let effective_model = if model.trim().is_empty() {
        "codex"
    } else {
        model.trim()
    };
    let mut record = json!({
        "t": ts_str,
        "session": root_session,
        "agent": agent,
        "provider": PROVIDER,
        "providerAccount": agent,
        "model": effective_model,
        "req": effective_model,
        "effort": cursor.current_effort,
        "rid": rid,
        "local_source": true,
        "status": 200,
        "in": uncached_input,
        "out": usage.output,
        "cache_read": cache_read,
        "turn": cursor.current_turn.max(1),
    });
    let obj = record.as_object_mut().unwrap();
    if let Some(turn_start) = cursor.current_turn_start_ms {
        obj.insert("turn_start_ms".into(), json!(turn_start));
    }
    if let Some(sub) = subagent {
        obj.insert("subagent".into(), json!(sub));
    }
    if let Some(ms) = duration_ms {
        obj.insert("ms".into(), json!(round_tenths(ms)));
        // 缺少输出时间时仍保留整步 TPS，排除占位零值的首响样本。
        obj.insert("ttft_ms".into(), json!(ttft_ms.unwrap_or(0.0)));
        if ttft_ms.is_some() {
            obj.insert("ttft_exact".into(), json!(true));
        }
    }
    if let Ok(serialized) = serde_json::to_string(&record) {
        out.lines.push(serialized);
    }
}

fn compute_step_duration(start_ms: i64, end_ms: i64, output_tokens: u64) -> Option<f64> {
    let raw_ms = end_ms - start_ms;
    if !(MIN_DURATION_MS..=MAX_DURATION_MS).contains(&raw_ms) {
        return None;
    }
    if raw_ms <= 500 && output_tokens > 2_000 {
        return None;
    }
    Some(raw_ms as f64)
}

fn round_tenths(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn touch_active_turn(active: &mut Option<ActiveTurn>, ms: i64, ts_str: &str) {
    if let Some(turn) = active.as_mut() {
        if ms >= turn.updated_ms {
            turn.updated_ms = ms;
            if !ts_str.is_empty() {
                turn.updated_at = ts_str.to_owned();
            }
        }
    }
}

/// 兼容桌面端日志中的旧来源名 Codex Desktop。
pub fn classify_agent(originator: &str, source: Option<&Value>) -> &'static str {
    if let Some(name) = crate::harness::known(originator).filter(|name| *name != "Codex") {
        return name;
    }
    let orig = originator.trim().to_lowercase();
    if orig == "chatgpt"
        || orig.contains("desktop")
        || orig.contains("vscode")
        || orig.contains("codex_app")
        || orig.contains("codex-app")
    {
        return AGENT_DESKTOP;
    }
    if orig.contains("cli") || orig.contains("exec") {
        return AGENT_CLI;
    }
    if let Some(src) = source.and_then(Value::as_str) {
        let src_lower = src.trim().to_lowercase();
        if matches!(src_lower.as_str(), "vscode" | "desktop" | "app") {
            return AGENT_DESKTOP;
        }
        if matches!(src_lower.as_str(), "cli" | "exec") {
            return AGENT_CLI;
        }
    }
    AGENT_CLI
}

fn extract_subagent_info(source: Option<&Value>) -> Option<(String, Option<String>)> {
    let subagent = source?.as_object()?.get("subagent")?.as_object()?;
    let spawn = subagent
        .get("thread_spawn")
        .and_then(Value::as_object)
        .unwrap_or(subagent);
    let parent = spawn
        .get("parent_thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let label = spawn
        .get("agent_nickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            spawn
                .get("agent_role")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            spawn
                .get("agent_path")
                .and_then(Value::as_str)
                .and_then(|p| p.rsplit('/').next())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "root")
        })
        .map(str::to_owned);
    Some((parent, label))
}

fn extract_effort(payload: &serde_json::Map<String, Value>) -> Option<String> {
    let raw = payload
        .get("effort")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .get("collaboration_mode")
                .and_then(|v| v.get("settings"))
                .and_then(|v| v.get("reasoning_effort"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(raw.to_lowercase())
}

fn cwd_basename(cwd: &str) -> String {
    let trimmed = cwd.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn extract_session_id_from_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // rollout-YYYY-MM-DDTHH-MM-SS-<uuid>
    let after_prefix = stem.strip_prefix("rollout-")?;
    if after_prefix.len() > 20 {
        let rest = &after_prefix[20..];
        if !rest.is_empty() {
            return Some(rest.to_owned());
        }
    }
    None
}

fn day_sessions_dir(sessions_dir: &Path, day: NaiveDate) -> PathBuf {
    sessions_dir
        .join(format!("{:04}", day.format("%Y")))
        .join(format!("{:02}", day.format("%m")))
        .join(format!("{:02}", day.format("%d")))
}

fn collect_jsonl_recursive(dir: &Path, max_depth: usize, out: &mut impl FnMut(PathBuf)) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
            {
                out(path);
            }
        } else if max_depth > 0 && path.is_dir() {
            collect_jsonl_recursive(&path, max_depth - 1, out);
        }
    }
}

fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn format_utc_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}

fn system_time_to_unix(t: SystemTime) -> Option<(i64, u32)> {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => Some((d.as_secs() as i64, d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            Some((-(d.as_secs() as i64), d.subsec_nanos()))
        }
    }
}

fn unix_to_system_time(secs: i64, nanos: u32) -> SystemTime {
    if secs >= 0 {
        SystemTime::UNIX_EPOCH + Duration::new(secs as u64, nanos)
    } else {
        SystemTime::UNIX_EPOCH
            .checked_sub(Duration::new(secs.unsigned_abs(), nanos))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }
}

fn append_lines(path: &Path, lines: &[String]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    for line in lines {
        writeln!(file, "{line}")?;
    }
    file.flush()
}

/// 生成供实时运行态展示的本地时间 HH:MM:SS（复用与 AGY 一致的时区表现）。
pub fn format_running_time(started_ms: i64) -> String {
    let dt = DateTime::<Utc>::from_timestamp_millis(started_ms)
        .unwrap_or_else(Utc::now)
        .with_timezone(&Local);
    if dt.date_naive() == Local::now().date_naive() {
        dt.format("%H:%M:%S").to_string()
    } else {
        dt.format("%m-%d %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hud-codex-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn classifies_desktop_cli_and_subagents() {
        assert_eq!(classify_agent("cursor/2.0", Some(&json!("cli"))), "Cursor");
        assert_eq!(classify_agent("codeium", None), "Windsurf");
        assert_eq!(classify_agent("codex_vscode", None), "Codex VS Code");
        assert_eq!(classify_agent("ChatGPT", None), "ChatGPT");
        assert_eq!(
            classify_agent("Codex Desktop", Some(&json!("vscode"))),
            AGENT_DESKTOP
        );
        assert_eq!(
            classify_agent(
                "Codex Desktop",
                Some(
                    &json!({"subagent":{"thread_spawn":{"parent_thread_id":"p1","agent_nickname":"Dewey"}}})
                )
            ),
            AGENT_DESKTOP
        );
        assert_eq!(
            classify_agent("codex_exec", Some(&json!("exec"))),
            AGENT_CLI
        );
        assert_eq!(
            classify_agent("codex_cli_rs", Some(&json!("cli"))),
            AGENT_CLI
        );
        assert_eq!(classify_agent("", Some(&json!("vscode"))), AGENT_DESKTOP);
        assert_eq!(classify_agent("", Some(&json!("cli"))), AGENT_CLI);
    }

    #[test]
    fn collects_step_ttft_across_restart_and_backfills_old_rows_once() {
        let dir = temp_dir("ttft");
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout-ttft.jsonl");
        let ledger = dir.join("usage.jsonl");
        let cache = dir.join("cursor.json");
        let collector = || {
            CodexCollector::new(
                CodexConfig {
                    enabled: true,
                    home_dir: Some(dir.clone()),
                },
                ledger.clone(),
            )
            .with_cursor_cache(cache.clone())
        };
        let t0 = parse_rfc3339_ms("2026-12-12T02:00:00Z").unwrap();
        let event = |offset: i64, kind: &str, payload: Value| {
            json!({"timestamp":format_utc_ms(t0 + offset),"type":kind,"payload":payload})
                .to_string()
        };
        let item = |kind: &str, start: i64, end: i64| {
            event(
                end,
                "event_msg",
                json!({
                    "type":"item_completed", "turn_id":"t1", "item":{"type":kind},
                    "started_at_ms": t0 + start, "completed_at_ms": t0 + end
                }),
            )
        };
        let usage = |id: &str, end: i64| {
            event(
                end,
                "token_usage_record",
                json!({
                    "turn_id":"t1", "response_id":id, "model":"gpt-6.3-astra",
                    "usage":{"input_tokens":100,"output_tokens":60}
                }),
            )
        };
        append_lines(
            &rollout,
            &[
                event(
                    0,
                    "session_meta",
                    json!({"id":"s1","originator":"Codex Desktop"}),
                ),
                event(
                    0,
                    "event_msg",
                    json!({"type":"task_started","turn_id":"t1"}),
                ),
                item("UserMessage", 100, 100),
                item("CommandExecution", 200, 300),
                item("Reasoning", 1100, 1600),
                item("AgentMessage", 1700, 2050),
            ],
        )
        .unwrap();
        assert!(!collector().poll().ledger_updated);
        append_lines(
            &rollout,
            &[
                usage("a", 2100),
                event(
                    5000,
                    "response_item",
                    json!({"type":"function_call_output"}),
                ),
                item("AgentMessage", 5500, 6400),
                usage("b", 6500),
                item("Reasoning", 6100, 6600),
                item("AgentMessage", 8000, 6800),
                usage("c", 7500),
                event(
                    7600,
                    "event_msg",
                    json!({"type":"task_complete","time_to_first_token_ms":7000}),
                ),
            ],
        )
        .unwrap();
        assert!(collector().poll().ledger_updated);
        let read_rows = || {
            fs::read_to_string(&ledger)
                .unwrap()
                .lines()
                .map(|s| serde_json::from_str::<Value>(s).unwrap())
                .collect::<Vec<_>>()
        };
        let mut rows = read_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["ttft_ms"], 1000.0);
        assert_eq!(rows[1]["ttft_ms"], 500.0);
        assert_eq!(rows[2]["ttft_ms"], 0.0);
        assert!(rows[2].get("ttft_exact").is_none());
        let day = DateTime::from_timestamp_millis(t0)
            .unwrap()
            .with_timezone(&Local)
            .date_naive();
        let mut stats = crate::usage::UsageLedger::new(day);
        for row in &rows {
            stats.ingest(row.to_string().as_bytes());
        }
        let snap = stats.snapshot("local", "ready", None);
        assert_eq!(snap.daily.ttft_samples, 2);
        assert_eq!(snap.model_usage[0].ttft_ms_samples, [1000, 500]);
        assert_eq!(snap.model_usage[0].speed_tps_x10, [600, 600]);

        // 模拟旧游标与占位值，保留已有真实值和无关字段。
        let mut old_cache: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        old_cache["version"] = json!(CURSOR_CACHE_VERSION - 1);
        fs::write(&cache, old_cache.to_string()).unwrap();
        rows[0].as_object_mut().unwrap().remove("ttft_exact");
        rows[0]["ttft_ms"] = json!(0);
        rows[0]["extra"] = json!("keep");
        rows[1]["ttft_ms"] = json!(400);
        fs::write(&ledger, format!("{}\n{}\n{}\n", rows[0], rows[1], rows[2])).unwrap();
        assert!(collector().poll().ledger_updated);
        rows[0]["ttft_exact"] = json!(true);
        rows[0]["ttft_ms"] = json!(1000.0);
        assert_eq!(read_rows(), rows);
        assert!(!collector().poll().ledger_updated);
        assert_eq!(read_rows(), rows);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collects_desktop_and_cli_rollouts_with_dedup_and_running_state() {
        let dir = temp_dir("collect");
        let sessions_dir = dir.join("sessions").join("2026").join("12").join("11");
        fs::create_dir_all(&sessions_dir).unwrap();

        // 1) Codex Desktop rollout：含 token_usage_record + 紧随的重复 token_count + 运行中第二轮
        let desktop_file = sessions_dir
            .join("rollout-2026-12-11T15-19-28-01a263f8-a0d9-7d23-96a5-01087b5faf68.jsonl");
        let desktop_lines = [
            json!({
                "timestamp": "2026-12-11T07:19:29.027Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-desktop-1",
                    "cwd": "C:\\Users\\demo\\project-alpha",
                    "originator": "Codex Desktop",
                    "source": "vscode",
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": "2026-12-11T07:19:29.028Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "t1", "started_at": 1796973569 }
            }),
            json!({
                "timestamp": "2026-12-11T07:19:31.457Z",
                "type": "turn_context",
                "payload": { "turn_id": "t1", "model": "gpt-6.2-sol", "effort": "high" }
            }),
            json!({
                "timestamp": "2026-12-11T07:19:31.480Z",
                "type": "event_msg",
                "payload": { "type": "item_completed", "turn_id": "t1", "item": { "type": "UserMessage", "text": "secret-user-prompt" } }
            }),
            json!({
                "timestamp": "2026-12-11T07:19:33.256Z",
                "type": "token_usage_record",
                "payload": {
                    "thread_id": "sess-desktop-1",
                    "turn_id": "t1",
                    "response_id": "resp_abc_1",
                    "model": "gpt-6.2-sol",
                    "usage": { "input_tokens": 21067, "cached_input_tokens": 15232, "output_tokens": 13, "total_tokens": 21080 },
                    "thread_token_usage": { "input_tokens": 21067, "cached_input_tokens": 15232, "output_tokens": 13, "total_tokens": 21080 }
                }
            }),
            // 紧随的相同 total_token_usage 的 token_count 应自动去重，不重复写账本
            json!({
                "timestamp": "2026-12-11T07:19:33.260Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "limit_id": "codex", "plan_type": "plus",
                        "primary": {"used_percent": 13.5, "window_minutes": 300},
                        "secondary": {"used_percent": 28, "window_minutes": 10080},
                        "credits": {"has_credits": true, "balance": "123.45600"}
                    },
                    "info": {
                        "total_token_usage": { "input_tokens": 21067, "cached_input_tokens": 15232, "output_tokens": 13 },
                        "last_token_usage": { "input_tokens": 21067, "cached_input_tokens": 15232, "output_tokens": 13 }
                    }
                }
            }),
            json!({
                "timestamp": "2026-12-11T07:19:33.389Z",
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "t1" }
            }),
            // 第二轮尚未结束 -> 应出现在 running 列表
            json!({
                "timestamp": "2026-12-11T07:20:00.000Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "t2", "started_at": 1796973600 }
            }),
        ];
        fs::write(
            &desktop_file,
            desktop_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        // 2) Codex CLI rollout（老格式：仅有 event_msg.token_count，无 token_usage_record）
        let cli_file = sessions_dir.join("rollout-2026-12-11T15-20-10-sess-cli-1.jsonl");
        let cli_lines = [
            json!({
                "timestamp": "2026-12-11T07:20:10.000Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-cli-1",
                    "cwd": "E:\\Project\\demo-cli",
                    "originator": "codex_cli_rs",
                    "source": "cli",
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": "2026-12-11T07:20:10.100Z",
                "type": "turn_context",
                "payload": { "turn_id": "c1", "model": "gpt-6.2-astra", "effort": "medium" }
            }),
            json!({
                "timestamp": "2026-12-11T07:20:14.000Z",
                "type": "event_msg",
                "payload": {
                    "type":"item_completed", "turn_id":"c1", "item":{"type":"AgentMessage"},
                    "started_at_ms":parse_rfc3339_ms("2026-12-11T07:20:11.100Z")
                }
            }),
            json!({
                "timestamp": "2026-12-11T07:20:14.100Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": { "input_tokens": 10000, "cached_input_tokens": 8000, "output_tokens": 500 },
                        "last_token_usage": { "input_tokens": 10000, "cached_input_tokens": 8000, "output_tokens": 500 }
                    }
                }
            }),
            // 重复推送相同 total_token_usage，跳过入账但应更新最新的本机直连额度
            json!({
                "timestamp": "2026-12-11T07:20:14.200Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "limit_id": "codex", "plan_type": "plus",
                        "primary": {"used_percent": 42.5, "window_minutes": 300},
                        "secondary": {"used_percent": 28, "window_minutes": 10080},
                        "credits": {"has_credits": true, "balance": "123.45600"}
                    },
                    "info": {
                        "total_token_usage": { "input_tokens": 10000, "cached_input_tokens": 8000, "output_tokens": 500 },
                        "last_token_usage": { "input_tokens": 10000, "cached_input_tokens": 8000, "output_tokens": 500 }
                    }
                }
            }),
        ];
        fs::write(
            &cli_file,
            cli_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        // 3) 指向 Magpie 本地网关与第三方中转的自定义 provider 会话 -> 网关跳过入账，第三方不覆盖本机额度
        fs::write(
            dir.join("config.toml"),
            "[model_providers.my_gw]\nbase_url = \"http://127.0.0.1:3425/v1\"\n",
        )
        .unwrap();
        let gw_file = sessions_dir.join("rollout-2026-12-11T15-21-00-sess-gw.jsonl");
        fs::write(
            &gw_file,
            format!(
                "{}\n{}\n{}\n",
                json!({
                    "timestamp": "2026-12-11T07:21:00.000Z",
                    "type": "session_meta",
                    "payload": { "id": "sess-gw", "originator": "codex_cli_rs", "source": "cli", "model_provider": "my_gw" }
                }),
                json!({
                    "timestamp": "2026-12-11T07:21:02.000Z",
                    "type": "token_usage_record",
                    "payload": {
                        "thread_id": "sess-gw",
                        "response_id": "resp_gw_1",
                        "model": "gpt-6.2-sol",
                        "usage": { "input_tokens": 5000, "cached_input_tokens": 0, "output_tokens": 100 }
                    }
                }),
                json!({
                    "timestamp": "2026-12-11T07:21:03.000Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "rate_limits": {"limit_id": "codex", "primary": {"used_percent": 99, "window_minutes": 300}},
                        "info": null
                    }
                })
            ),
        )
        .unwrap();
        let proxy_file = sessions_dir.join("rollout-2026-12-11T15-21-10-sess-proxy.jsonl");
        fs::write(
            &proxy_file,
            format!(
                "{}\n{}\n",
                json!({
                    "timestamp": "2026-12-11T07:21:10.000Z",
                    "type": "session_meta",
                    "payload": { "id": "sess-proxy", "originator": "codex_cli_rs", "source": "cli", "model_provider": "openrouter" }
                }),
                json!({
                    "timestamp": "2026-12-11T07:21:11.000Z",
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "rate_limits": {"limit_id": "codex", "primary": {"used_percent": 98, "window_minutes": 300}},
                        "info": null
                    }
                })
            ),
        )
        .unwrap();

        let ledger_path = dir.join("codex-usage.jsonl");
        let cursor_path = dir.join(cursor_cache_name());
        let mut collector = CodexCollector::new(
            CodexConfig {
                enabled: true,
                home_dir: Some(dir.clone()),
            },
            ledger_path.clone(),
        )
        .with_cursor_cache(cursor_path.clone());

        let now = DateTime::parse_from_rfc3339("2026-12-11T07:21:30Z")
            .unwrap()
            .with_timezone(&Utc);
        let update = collector.poll_at(now);
        assert!(update.ledger_updated);
        assert!(update.metadata_changed);
        assert_eq!(update.running.len(), 1);
        assert_eq!(update.running[0].agent, AGENT_DESKTOP);
        assert_eq!(update.running[0].conversation_id, "sess-desktop-1");
        let quota = update.quota.as_ref().unwrap();
        assert_eq!(quota.user, "ChatGPT");
        assert_eq!(quota.plan, "plus");
        assert_eq!(quota.balance.as_deref(), Some("123.46 积分"));
        assert_eq!(quota.windows[0].name, "5h");
        assert_eq!(quota.windows[0].used, Some(42.5));
        assert_eq!(quota.windows[1].remaining, Some(72.0));
        assert_eq!(update.running[0].model, "gpt-6.2-sol");

        let text = fs::read_to_string(&ledger_path).unwrap();
        assert!(!text.contains("secret-user-prompt"));
        let rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);

        let d = rows
            .iter()
            .find(|r| r["rid"] == "codex:resp_abc_1")
            .unwrap();
        assert_eq!(d["agent"], AGENT_DESKTOP);
        assert_eq!(d["provider"], PROVIDER);
        assert_eq!(d["in"], 21067 - 15232);
        assert_eq!(d["cache_read"], 15232);
        assert_eq!(d["out"], 13);
        assert_eq!(d["local_source"], true);
        assert!((d["ms"].as_f64().unwrap() - 1776.0).abs() < 1.0);

        let c = rows.iter().find(|r| r["agent"] == AGENT_CLI).unwrap();
        assert_eq!(c["model"], "gpt-6.2-astra");
        assert_eq!(c["effort"], "medium");
        assert_eq!(c["in"], 2000);
        assert_eq!(c["cache_read"], 8000);
        assert_eq!(c["out"], 500);
        assert!((c["ms"].as_f64().unwrap() - 4000.0).abs() < 1.0);
        assert_eq!(c["ttft_ms"], 1000.0);
        assert_eq!(c["ttft_exact"], true);

        // 重启后从 cursor 缓存恢复，再次轮询不重复写入
        let mut collector2 = CodexCollector::new(
            CodexConfig {
                enabled: true,
                home_dir: Some(dir.clone()),
            },
            ledger_path.clone(),
        )
        .with_cursor_cache(cursor_path);
        let update2 = collector2.poll_at(now);
        assert!(!update2.ledger_updated);
        assert_eq!(update2.quota, update.quota);
        assert!(!collector2.poll_at(now).metadata_changed);
        let after_reset = collector2.poll_at(now + chrono::Duration::hours(5));
        assert_eq!(after_reset.quota.unwrap().windows[0].name, "每周");
        let expired = collector2.poll_at(now + chrono::Duration::days(7));
        assert!(expired.metadata_changed && expired.quota.is_none());
        let rows_after: Vec<Value> = fs::read_to_string(&ledger_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows_after.len(), 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn groups_codex_subagent_under_parent_thread() {
        let dir = temp_dir("subagent");
        let sessions_dir = dir.join("sessions").join("2026").join("12").join("11");
        fs::create_dir_all(&sessions_dir).unwrap();
        let sub_file = sessions_dir.join("rollout-2026-12-11T15-22-00-child-1.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-12-11T07:22:00.000Z",
                "type": "session_meta",
                "payload": {
                    "id": "child-1",
                    "originator": "Codex Desktop",
                    "source": {
                        "subagent": {
                            "thread_spawn": {
                                "parent_thread_id": "parent-1",
                                "depth": 1,
                                "agent_nickname": "Dewey"
                            }
                        }
                    },
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": "2026-12-11T07:22:02.000Z",
                "type": "token_usage_record",
                "payload": {
                    "thread_id": "child-1",
                    "response_id": "resp_child_1",
                    "model": "gpt-6.2-sol",
                    "usage": { "input_tokens": 1000, "cached_input_tokens": 400, "output_tokens": 50 }
                }
            }),
        ];
        fs::write(
            &sub_file,
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let ledger_path = dir.join("codex-usage.jsonl");
        let mut collector = CodexCollector::new(
            CodexConfig {
                enabled: true,
                home_dir: Some(dir.clone()),
            },
            ledger_path.clone(),
        );
        let update = collector.poll_at(Utc::now());
        assert!(update.ledger_updated);
        assert_eq!(
            update.child_labels.get("child-1").map(String::as_str),
            Some("Dewey")
        );
        let row: Value =
            serde_json::from_str(fs::read_to_string(&ledger_path).unwrap().trim()).unwrap();
        assert_eq!(row["session"], "parent-1");
        assert_eq!(row["subagent"], "child-1");
        assert_eq!(row["agent"], AGENT_DESKTOP);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn collects_quota_from_local_codex_exec_rollout() {
        let dir = temp_dir("codex_exec_quota");
        let sessions_dir = dir.join("sessions").join("2026").join("12").join("17");
        fs::create_dir_all(&sessions_dir).unwrap();
        let exec_file = sessions_dir.join("rollout-2026-12-17T10-11-53-sess-exec-1.jsonl");
        let lines = [
            json!({
                "timestamp": "2026-12-17T02:11:53.000Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-exec-1",
                    "cwd": "E:\\Project\\flow_coding",
                    "originator": "codex_exec",
                    "source": "exec",
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": "2026-12-17T02:47:27.000Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "limit_id": "codex",
                        "plan_type": "plus",
                        "primary": {"used_percent": 58.0, "window_minutes": 300, "resets_at": 1797489700},
                        "secondary": {"used_percent": 28.0, "window_minutes": 10080, "resets_at": 1797968191},
                        "credits": {"has_credits": true, "unlimited": false, "balance": "18747.8565360000"}
                    },
                    "info": null
                }
            }),
        ];
        fs::write(
            &exec_file,
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let ledger_path = dir.join("codex-usage.jsonl");
        let mut collector = CodexCollector::new(
            CodexConfig {
                enabled: true,
                home_dir: Some(dir.clone()),
            },
            ledger_path,
        );
        let now = DateTime::parse_from_rfc3339("2026-12-17T02:54:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let update = collector.poll_at(now);
        let quota = update.quota.as_ref().expect("应读取本机 codex_exec 额度");
        assert_eq!(quota.provider, PROVIDER);
        assert_eq!(quota.user, AGENT_DESKTOP);
        assert_eq!(quota.plan, "plus");
        assert_eq!(quota.balance.as_deref(), Some("18747.86 积分"));
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].name, "5h");
        assert_eq!(quota.windows[0].used, Some(58.0));
        assert_eq!(quota.windows[1].name, "每周");
        assert_eq!(quota.windows[1].used, Some(28.0));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn forked_subagent_ignores_replayed_parent_session_meta_and_turns() {
        let dir = temp_dir("forked_subagent");
        let sessions_dir = dir.join("sessions").join("2026").join("12").join("30");
        fs::create_dir_all(&sessions_dir).unwrap();

        // 1) 带 subagent_history_start_ordinal + started_at 的真实分叉子代理格式
        let sub_with_ordinal = sessions_dir.join("rollout-2026-12-30T08-42-04-child-fork-1.jsonl");
        let child1_start_ms = parse_rfc3339_ms("2026-12-30T00:42:05.069Z").unwrap();
        let parent_started_sec = parse_rfc3339_ms("2026-12-30T00:41:14.000Z").unwrap() / 1000;
        let child1_started_sec = child1_start_ms / 1000;
        let lines_1 = [
            json!({
                "timestamp": "2026-12-30T00:42:04.953Z",
                "type": "session_meta",
                "payload": {
                    "id": "child-fork-1",
                    "timestamp": "2026-12-30T00:42:04.951Z",
                    "originator": "codex_cli_rs",
                    "source": {
                        "subagent": {
                            "thread_spawn": {
                                "parent_thread_id": "parent-root-1",
                                "depth": 1,
                                "agent_nickname": "Meitner"
                            }
                        }
                    },
                    "model_provider": "openai",
                    "subagent_history_start_ordinal": 5
                }
            }),
            // 第 2 行回放父线程 session_meta（id = parent-root-1, source = "vscode"）
            json!({
                "timestamp": "2026-12-30T00:42:04.953Z",
                "type": "session_meta",
                "payload": {
                    "id": "parent-root-1",
                    "timestamp": "2026-12-30T00:41:11.614Z",
                    "originator": "Codex Desktop",
                    "source": "vscode",
                    "model_provider": "openai"
                }
            }),
            // 回放父线程历史 task_started / turn_context / turn_aborted
            json!({
                "timestamp": "2026-12-30T00:42:04.954Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_started",
                    "turn_id": "parent-turn-1",
                    "root_turn_id": "parent-turn-1",
                    "started_at": parent_started_sec
                }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:04.955Z",
                "type": "turn_context",
                "payload": {
                    "turn_id": "parent-turn-1",
                    "model": "gpt-6.2-sol",
                    "effort": "high"
                }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:04.956Z",
                "type": "event_msg",
                "payload": {
                    "type": "turn_aborted",
                    "turn_id": "parent-turn-1",
                    "started_at": parent_started_sec
                }
            }),
            // 子代理真正的第一轮
            json!({
                "timestamp": "2026-12-30T00:42:05.069Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_started",
                    "turn_id": "child-turn-1",
                    "root_turn_id": "parent-turn-1",
                    "started_at": child1_started_sec
                }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:06.000Z",
                "type": "turn_context",
                "payload": {
                    "turn_id": "child-turn-1",
                    "model": "gpt-6.2-sol",
                    "effort": "high"
                }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:15.069Z",
                "type": "token_usage_record",
                "payload": {
                    "thread_id": "child-fork-1",
                    "turn_id": "child-turn-1",
                    "response_id": "resp_fork_1",
                    "model": "gpt-6.2-sol",
                    "usage": { "input_tokens": 2000, "cached_input_tokens": 1000, "output_tokens": 120 }
                }
            }),
        ];
        fs::write(
            &sub_with_ordinal,
            lines_1
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        // 2) 不带 subagent_history_start_ordinal 的兼容格式
        let sub_no_ordinal = sessions_dir.join("rollout-2026-12-30T08-42-10-child-fork-2.jsonl");
        let child2_start_ms = parse_rfc3339_ms("2026-12-30T00:42:11.000Z").unwrap();
        let lines_2 = [
            json!({
                "timestamp": "2026-12-30T00:42:10.000Z",
                "type": "session_meta",
                "payload": {
                    "id": "child-fork-2",
                    "originator": "Codex Desktop",
                    "source": {
                        "subagent": {
                            "thread_spawn": {
                                "parent_thread_id": "parent-root-1",
                                "depth": 1,
                                "agent_nickname": "Noether"
                            }
                        }
                    },
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:10.001Z",
                "type": "session_meta",
                "payload": {
                    "id": "parent-root-1",
                    "originator": "codex_cli_rs",
                    "source": "cli",
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:10.002Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "parent-turn-1" }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:10.003Z",
                "type": "turn_context",
                "payload": { "turn_id": "parent-turn-1", "model": "gpt-6.2-sol", "effort": "high" }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:10.004Z",
                "type": "event_msg",
                "payload": { "type": "turn_aborted", "turn_id": "parent-turn-1" }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:11.000Z",
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "child-turn-2" }
            }),
            json!({
                "timestamp": "2026-12-30T00:42:16.000Z",
                "type": "token_usage_record",
                "payload": {
                    "thread_id": "child-fork-2",
                    "turn_id": "child-turn-2",
                    "response_id": "resp_fork_2",
                    "model": "gpt-6.2-sol",
                    "usage": { "input_tokens": 1500, "cached_input_tokens": 500, "output_tokens": 80 }
                }
            }),
        ];
        fs::write(
            &sub_no_ordinal,
            lines_2
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let ledger_path = dir.join("codex-usage.jsonl");
        let mut collector = CodexCollector::new(
            CodexConfig {
                enabled: true,
                home_dir: Some(dir.clone()),
            },
            ledger_path.clone(),
        );
        let update = collector.poll_at(
            DateTime::parse_from_rfc3339("2026-12-30T00:43:00Z")
                .unwrap()
                .with_timezone(&Utc),
        );
        assert!(update.ledger_updated);
        assert_eq!(
            update.child_labels.get("child-fork-1").map(String::as_str),
            Some("Meitner")
        );
        assert_eq!(
            update.child_labels.get("child-fork-2").map(String::as_str),
            Some("Noether")
        );

        let rows: Vec<Value> = fs::read_to_string(&ledger_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);

        let r1 = rows
            .iter()
            .find(|r| r["rid"] == "codex:resp_fork_1")
            .unwrap();
        assert_eq!(r1["session"], "parent-root-1");
        assert_eq!(r1["subagent"], "child-fork-1");
        assert_eq!(r1["agent"], AGENT_CLI);
        assert_eq!(r1["turn"], 1);
        assert_eq!(r1["turn_start_ms"], child1_start_ms);

        let r2 = rows
            .iter()
            .find(|r| r["rid"] == "codex:resp_fork_2")
            .unwrap();
        assert_eq!(r2["session"], "parent-root-1");
        assert_eq!(r2["subagent"], "child-fork-2");
        assert_eq!(r2["agent"], AGENT_DESKTOP);
        assert_eq!(r2["turn"], 1);
        assert_eq!(r2["turn_start_ms"], child2_start_ms);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn extracts_ttft_exact_from_pure_tool_call_create_time_and_skips_hidden_reasoning() {
        let dir = temp_dir("tool_call_ttft");
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout-tool-ttft.jsonl");
        let ledger = dir.join("usage.jsonl");
        let cache = dir.join("cursor.json");
        let collector = || {
            CodexCollector::new(
                CodexConfig {
                    enabled: true,
                    home_dir: Some(dir.clone()),
                },
                ledger.clone(),
            )
            .with_cursor_cache(cache.clone())
        };
        let t0 = parse_rfc3339_ms("2026-12-30T07:44:00Z").unwrap();
        let event = |offset: i64, kind: &str, payload: Value| {
            json!({"timestamp": format_utc_ms(t0 + offset), "type": kind, "payload": payload})
                .to_string()
        };
        let tool_call = |offset: i64, kind: &str, create_offset: i64| {
            event(
                offset,
                "response_item",
                json!({
                    "type": kind,
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": "t1",
                        "create_time": (t0 + create_offset) as f64 / 1000.0
                    }
                }),
            )
        };
        let usage = |id: &str, offset: i64, out: u64, reasoning: u64| {
            event(
                offset,
                "token_usage_record",
                json!({
                    "turn_id": "t1",
                    "response_id": id,
                    "model": "gpt-6.2-sol",
                    "usage": {
                        "input_tokens": 1000,
                        "output_tokens": out,
                        "reasoning_output_tokens": reasoning
                    }
                }),
            )
        };

        append_lines(
            &rollout,
            &[
                event(
                    0,
                    "session_meta",
                    json!({"id": "s-tool", "originator": "Codex Desktop"}),
                ),
                event(
                    0,
                    "event_msg",
                    json!({"type": "task_started", "turn_id": "t1"}),
                ),
                // 1) 纯 custom_tool_call（reasoning=0）：应通过 create_time 写入精确 ttft_exact=true
                tool_call(4500, "custom_tool_call", 2000),
                usage("step1", 4500, 125, 0),
                // 2) 纯 function_call（reasoning=0）：同样写入精确 ttft_exact=true
                event(
                    5000,
                    "response_item",
                    json!({"type": "custom_tool_call_output"}),
                ),
                tool_call(9000, "function_call", 7000),
                usage("step2", 9000, 100, 0),
                // 3) 带隐藏 reasoning_output_tokens>0 且无 Reasoning item_completed：不得误把 tool create_time 当首响
                event(
                    10000,
                    "response_item",
                    json!({"type": "function_call_output"}),
                ),
                tool_call(15000, "custom_tool_call", 14000),
                usage("step3", 15000, 150, 80),
                // 4) 既有 Reasoning item_completed 又有 custom_tool_call：优先使用 Reasoning.started_at_ms
                event(
                    16000,
                    "response_item",
                    json!({"type": "custom_tool_call_output"}),
                ),
                event(
                    19000,
                    "event_msg",
                    json!({
                        "type": "item_completed",
                        "turn_id": "t1",
                        "item": {"type": "Reasoning"},
                        "started_at_ms": t0 + 17500,
                        "completed_at_ms": t0 + 19000
                    }),
                ),
                tool_call(21000, "custom_tool_call", 19500),
                usage("step4", 21000, 175, 50),
            ],
        )
        .unwrap();

        assert!(collector().poll().ledger_updated);
        let rows: Vec<Value> = fs::read_to_string(&ledger)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(rows.len(), 4);

        assert_eq!(rows[0]["ttft_ms"], 2000.0);
        assert_eq!(rows[0]["ttft_exact"], true);
        assert_eq!(rows[1]["ttft_ms"], 2000.0);
        assert_eq!(rows[1]["ttft_exact"], true);
        assert_eq!(rows[2]["ttft_ms"], 0.0);
        assert!(rows[2].get("ttft_exact").is_none());
        assert_eq!(rows[3]["ttft_ms"], 1500.0);
        assert_eq!(rows[3]["ttft_exact"], true);

        let _ = fs::remove_dir_all(&dir);
    }
}
