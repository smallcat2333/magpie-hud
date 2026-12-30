//! Pi（独立 CLI / Flow Coding 托管）本地只读采集与运行态读取。
//! 从 `~/.pi/agent/sessions` 及 Flow Coding `pi-sessions` 增量采集纯元数据与 Token 计数，不保存聊天正文。

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const AGENT: &str = "Pi";
pub const PROVIDER: &str = "pi";
pub const RID_PREFIX: &str = "pi:";

const MAX_DURATION_MS: i64 = 600_000;
const MIN_DURATION_MS: i64 = 100;
const RUNNING_STALE_SECS: i64 = 15 * 60;
const ACTIVE_SCAN_WINDOW_SECS: i64 = 10 * 60;
const FULL_SWEEP_INTERVAL_SECS: u64 = 60;
const FLOW_TTFT_CUSTOM_TYPE: &str = "flow_ttft";
const MAX_PENDING_TTFT: usize = 16;
const MAX_RECENT_ASSISTANTS: usize = 16;
// 游标结构或采集范围变更时递增，升级时重扫一次，按 rid 去重并回填新增 TTFT。
const CURSOR_CACHE_VERSION: u32 = 2;

pub(crate) fn cursor_cache_name() -> String {
    format!("pi-cursors-v{CURSOR_CACHE_VERSION}.json")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PiConfig {
    pub enabled: bool,
    pub agent_dir: Option<PathBuf>,
    pub extra_session_dirs: Vec<PathBuf>,
    pub auto_discover_flow_coding: bool,
}

impl PiConfig {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn resolve(enabled: bool, dir: &str) -> Self {
        if !enabled {
            return Self::disabled();
        }
        let custom = dir.trim();
        let agent_dir = if !custom.is_empty() {
            PathBuf::from(custom)
        } else if let Some(env_dir) =
            std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty())
        {
            PathBuf::from(env_dir)
        } else {
            crate::paths::directories_base().join(".pi").join("agent")
        };
        let auto_discover_flow_coding = custom.is_empty();
        let extra_session_dirs = if auto_discover_flow_coding {
            discover_flow_coding_pi_session_dirs()
        } else {
            Vec::new()
        };
        Self {
            enabled: true,
            agent_dir: Some(agent_dir),
            extra_session_dirs,
            auto_discover_flow_coding,
        }
    }

    pub fn has_sources(&self) -> bool {
        self.enabled && (self.agent_dir.is_some() || !self.extra_session_dirs.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiRunningSession {
    pub conversation_id: String,
    pub root_session_id: String,
    pub agent: String,
    pub provider: String,
    pub account: String,
    pub pin: Option<String>,
    pub title: String,
    pub started_at: String,
    pub started_ms: i64,
    pub updated_at: String,
    pub model: String,
    pub effort: String,
}

#[derive(Clone, Debug, Default)]
pub struct PiLiveUpdate {
    pub titles: HashMap<String, String>,
    pub title_aliases: HashMap<String, String>,
    pub running: Vec<PiRunningSession>,
    pub key_pins: HashMap<String, String>,
    pub metadata_changed: bool,
    pub ledger_updated: bool,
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
    started_ms: i64,
    started_at: String,
    updated_ms: i64,
    updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PendingTtft {
    #[serde(default)]
    response_id: Option<String>,
    #[serde(default)]
    msg_timestamp: Option<i64>,
    ttft_ms: f64,
    #[serde(default)]
    duration_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct RecentAssistant {
    rid: String,
    #[serde(default)]
    response_id: Option<String>,
    #[serde(default)]
    msg_timestamp: Option<i64>,
    end_ms: i64,
    #[serde(default)]
    duration_ms: Option<f64>,
}

#[derive(Clone, Debug, Default)]
struct SessionCursor {
    stamp: FileStamp,
    offset: u64,
    pending: Vec<u8>,
    session_id: String,
    title_alias: Option<String>,
    cwd_label: String,
    current_provider: String,
    current_model: String,
    current_effort: String,
    current_turn: i64,
    current_turn_start_ms: Option<i64>,
    step_start_ms: Option<i64>,
    msg_seq: u64,
    active_turn: Option<ActiveTurn>,
    pending_ttft: Vec<PendingTtft>,
    recent_assistants: Vec<RecentAssistant>,
}

#[derive(Serialize, Deserialize)]
struct PersistedCursorFile {
    version: u32,
    cursors: HashMap<String, PersistedSessionCursor>,
}

#[derive(Serialize, Deserialize)]
struct PersistedSessionCursor {
    modified_secs: Option<i64>,
    modified_nanos: Option<u32>,
    len: u64,
    offset: u64,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    title_alias: Option<String>,
    #[serde(default)]
    cwd_label: String,
    #[serde(default)]
    current_provider: String,
    #[serde(default)]
    current_model: String,
    #[serde(default)]
    current_effort: String,
    #[serde(default)]
    current_turn: i64,
    #[serde(default)]
    current_turn_start_ms: Option<i64>,
    #[serde(default)]
    step_start_ms: Option<i64>,
    #[serde(default)]
    msg_seq: u64,
    #[serde(default)]
    active_turn: Option<ActiveTurn>,
    #[serde(default)]
    pending_ttft: Vec<PendingTtft>,
    #[serde(default)]
    recent_assistants: Vec<RecentAssistant>,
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
    magpie_host: String,
    stamp: Option<FileStamp>,
    gateway_providers: HashSet<String>,
}

impl GatewayProviderCache {
    fn new(magpie_host: String) -> Self {
        Self {
            magpie_host,
            stamp: None,
            gateway_providers: HashSet::new(),
        }
    }

    fn refresh(&mut self, models_path: &Path) {
        let stamp = FileStamp::read(models_path);
        if stamp == self.stamp {
            return;
        }
        self.stamp = stamp;
        self.gateway_providers.clear();
        let Ok(content) = fs::read_to_string(models_path) else {
            return;
        };
        parse_gateway_providers_models_json(
            &content,
            &self.magpie_host,
            &mut self.gateway_providers,
        );
    }

    fn is_gateway_provider(&self, provider: &str) -> bool {
        let key = provider.trim().to_lowercase();
        if key.is_empty() {
            return false;
        }
        key == "magpie" || key.contains("magpie") || self.gateway_providers.contains(&key)
    }
}

/// 轻量解析 `~/.pi/agent/models.json` 的 `providers.<name>.baseUrl`，
/// 仅将指向 Magpie 网关的自定义 provider 标记为网关代理源，避免误跳过其他本地直连桥接（如 gemini-bridge）。
fn parse_gateway_providers_models_json(
    content: &str,
    magpie_host: &str,
    out: &mut HashSet<String>,
) {
    let Ok(root) = serde_json::from_str::<Value>(content) else {
        return;
    };
    let Some(providers) = root.get("providers").and_then(Value::as_object) else {
        return;
    };
    for (name, cfg) in providers {
        let key = name.trim().to_lowercase();
        if key.is_empty() {
            continue;
        }
        if key == "magpie" || key.contains("magpie") {
            out.insert(key);
            continue;
        }
        let base_url = cfg
            .get("baseUrl")
            .or_else(|| cfg.get("base_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if is_magpie_gateway_url(base_url, magpie_host) {
            out.insert(key);
        }
    }
}

fn is_magpie_gateway_url(url: &str, magpie_host: &str) -> bool {
    let lower = url.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.contains("magpie") {
        return true;
    }
    let Some((url_host, url_port)) = extract_url_host_port(&lower) else {
        return false;
    };
    let host_trimmed = magpie_host
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or("")
        .to_lowercase();
    let Some((gw_host, gw_port)) = split_host_port(&host_trimmed) else {
        return false;
    };
    if url_port != gw_port {
        return false;
    }
    if url_host == gw_host {
        return true;
    }
    is_loopback_host(url_host) && is_loopback_host(gw_host)
}

fn extract_url_host_port(url: &str) -> Option<(&str, u16)> {
    let after_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = after_scheme.split('/').next()?;
    let host_port = authority.rsplit('@').next()?;
    split_host_port(host_port)
}

fn split_host_port(raw: &str) -> Option<(&str, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, port));
    }
    let (host, port_str) = trimmed.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    Some((host, port))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "0.0.0.0")
}

#[derive(Default)]
struct PiKeyPinCache {
    auth_stamp: Option<FileStamp>,
    models_stamp: Option<FileStamp>,
    pins: HashMap<String, String>,
}

impl PiKeyPinCache {
    fn refresh(&mut self, agent_dir: &Path) {
        let auth_path = agent_dir.join("auth.json");
        let models_path = agent_dir.join("models.json");
        let auth_stamp = FileStamp::read(&auth_path);
        let models_stamp = FileStamp::read(&models_path);
        if auth_stamp == self.auth_stamp && models_stamp == self.models_stamp {
            return;
        }
        self.auth_stamp = auth_stamp;
        self.models_stamp = models_stamp;
        self.pins.clear();
        if let Ok(content) = fs::read_to_string(&models_path) {
            parse_key_pins_models_json(&content, &mut self.pins);
        }
        if let Ok(content) = fs::read_to_string(&auth_path) {
            parse_key_pins_auth_json(&content, &mut self.pins);
        }
    }

    fn pin_for(&self, provider: &str) -> Option<String> {
        let key = provider.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        self.pins.get(&key).cloned()
    }
}

/// 解析 `~/.pi/agent/auth.json` 中的各供应商 API Key，仅保留 `<provider>/<sha256前10位>` 指纹，不保留明文。
fn parse_key_pins_auth_json(content: &str, out: &mut HashMap<String, String>) {
    let Ok(root) = serde_json::from_str::<Value>(content) else {
        return;
    };
    let Some(map) = root.as_object() else {
        return;
    };
    for (provider, entry) in map {
        let key_name = provider.trim().to_ascii_lowercase();
        if key_name.is_empty() {
            continue;
        }
        let secret = entry
            .as_object()
            .and_then(|obj| {
                obj.get("key")
                    .or_else(|| obj.get("apiKey"))
                    .or_else(|| obj.get("api_key"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(secret) = secret {
            out.insert(
                key_name.clone(),
                format!("{key_name}/{}", sha256_prefix10(secret)),
            );
        }
    }
}

/// 兜底解析 `~/.pi/agent/models.json` 中 `providers.<name>.apiKey`（支持纯大写环境变量名间接引用）。
fn parse_key_pins_models_json(content: &str, out: &mut HashMap<String, String>) {
    let Ok(root) = serde_json::from_str::<Value>(content) else {
        return;
    };
    let Some(providers) = root.get("providers").and_then(Value::as_object) else {
        return;
    };
    for (provider, cfg) in providers {
        let key_name = provider.trim().to_ascii_lowercase();
        if key_name.is_empty() {
            continue;
        }
        let Some(raw) = cfg
            .get("apiKey")
            .or_else(|| cfg.get("api_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let resolved = if raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            match std::env::var(raw) {
                Ok(v) if !v.trim().is_empty() => v,
                _ => continue,
            }
        } else {
            raw.to_owned()
        };
        out.insert(
            key_name.clone(),
            format!("{key_name}/{}", sha256_prefix10(resolved.trim())),
        );
    }
}

/// 标准 FIPS 180-4 SHA-256，返回前 10 位小写十六进制（与 Magpie 网关 `pin` 规则一致，零外部依赖）。
fn sha256_prefix10(input: &str) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bytes = input.as_bytes();
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((bytes.len() + 9).div_ceil(64) * 64);
    msg.extend_from_slice(bytes);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    format!("{:08x}{:02x}", h[0], h[1] >> 24)
}

/// 增量读取 Pi 本地会话 JSONL（`~/.pi/agent/sessions/**` 及 Flow Coding `pi-sessions/`），
/// 将直连记录的纯元数据追加到 `pi_usage_path`（不含聊天正文）。
pub struct PiCollector {
    config: PiConfig,
    ledger_path: PathBuf,
    cursor_cache_path: Option<PathBuf>,
    gateway_cache: GatewayProviderCache,
    key_pin_cache: PiKeyPinCache,
    files: HashMap<PathBuf, SessionCursor>,
    /// `rid -> 是否仍缺精确 TTFT`，允许跨轮或升级重扫时对已有占位行做一次性回填。
    seen: HashMap<String, bool>,
    discovered_extra_dirs: Vec<PathBuf>,
    last_titles: HashMap<String, String>,
    last_title_aliases: HashMap<String, String>,
    last_running: Vec<PiRunningSession>,
    last_key_pins: HashMap<String, String>,
    last_full_sweep: Option<std::time::Instant>,
    seen_loaded: bool,
    cursors_loaded: bool,
}

impl PiCollector {
    pub fn new(config: PiConfig, ledger_path: PathBuf, magpie_host: String) -> Self {
        let discovered_extra_dirs = config.extra_session_dirs.clone();
        Self {
            config,
            ledger_path,
            cursor_cache_path: None,
            gateway_cache: GatewayProviderCache::new(magpie_host),
            key_pin_cache: PiKeyPinCache::default(),
            files: HashMap::new(),
            seen: HashMap::new(),
            discovered_extra_dirs,
            last_titles: HashMap::new(),
            last_title_aliases: HashMap::new(),
            last_running: Vec::new(),
            last_key_pins: HashMap::new(),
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
        for (file_path, entry) in parsed.cursors {
            let modified = entry
                .modified_secs
                .zip(entry.modified_nanos)
                .map(|(s, n)| unix_to_system_time(s, n));
            self.files.insert(
                PathBuf::from(file_path),
                SessionCursor {
                    stamp: FileStamp {
                        modified,
                        len: entry.len,
                    },
                    offset: entry.offset,
                    pending: Vec::new(),
                    session_id: entry.session_id,
                    title_alias: entry.title_alias,
                    cwd_label: entry.cwd_label,
                    current_provider: entry.current_provider,
                    current_model: entry.current_model,
                    current_effort: entry.current_effort,
                    current_turn: entry.current_turn,
                    current_turn_start_ms: entry.current_turn_start_ms,
                    step_start_ms: entry.step_start_ms,
                    msg_seq: entry.msg_seq,
                    active_turn: entry.active_turn,
                    pending_ttft: entry.pending_ttft,
                    recent_assistants: entry.recent_assistants,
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
                PersistedSessionCursor {
                    modified_secs,
                    modified_nanos,
                    len: cursor.stamp.len,
                    offset: safe_offset,
                    session_id: cursor.session_id.clone(),
                    title_alias: cursor.title_alias.clone(),
                    cwd_label: cursor.cwd_label.clone(),
                    current_provider: cursor.current_provider.clone(),
                    current_model: cursor.current_model.clone(),
                    current_effort: cursor.current_effort.clone(),
                    current_turn: cursor.current_turn,
                    current_turn_start_ms: cursor.current_turn_start_ms,
                    step_start_ms: cursor.step_start_ms,
                    msg_seq: cursor.msg_seq,
                    active_turn: cursor.active_turn.clone(),
                    pending_ttft: cursor.pending_ttft.clone(),
                    recent_assistants: cursor.recent_assistants.clone(),
                },
            );
        }
        let payload = PersistedCursorFile {
            version: CURSOR_CACHE_VERSION,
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

    pub fn poll(&mut self) -> PiLiveUpdate {
        self.poll_at(Utc::now())
    }

    pub fn poll_at(&mut self, now: DateTime<Utc>) -> PiLiveUpdate {
        if !self.config.has_sources() {
            return PiLiveUpdate::default();
        }
        self.load_seen();
        self.load_cursors();
        if let Some(agent_dir) = self.config.agent_dir.as_deref() {
            self.gateway_cache.refresh(&agent_dir.join("models.json"));
            self.key_pin_cache.refresh(agent_dir);
        }

        let do_full_sweep = self
            .last_full_sweep
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(FULL_SWEEP_INTERVAL_SECS));
        if do_full_sweep && self.config.auto_discover_flow_coding {
            let mut merged = self.config.extra_session_dirs.clone();
            for dir in discover_flow_coding_pi_session_dirs() {
                if !merged.contains(&dir) {
                    merged.push(dir);
                }
            }
            self.discovered_extra_dirs = merged;
        }

        let active_cutoff_ms = now.timestamp_millis() - ACTIVE_SCAN_WINDOW_SECS * 1000;
        let targets = self.collect_target_files(do_full_sweep, active_cutoff_ms);
        if do_full_sweep {
            self.last_full_sweep = Some(std::time::Instant::now());
        }

        let mut batch = UsageBatch::default();
        let mut cursors_changed = false;
        for path in targets {
            cursors_changed |= self.scan_session_file(&path, &mut batch);
        }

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
            // 写入或回填失败后从上次成功保存的位置重试，不能让新游标跳过未落盘的记录。
            self.files.clear();
            self.seen.clear();
            self.seen_loaded = false;
            self.cursors_loaded = false;
            self.last_full_sweep = None;
            return PiLiveUpdate::default();
        } else if cursors_changed {
            self.save_cursors();
        }

        let mut titles = HashMap::new();
        let mut title_aliases = HashMap::new();
        let mut running = Vec::new();
        for cursor in self.files.values() {
            if cursor.session_id.is_empty() {
                continue;
            }
            if !cursor.cwd_label.is_empty() {
                titles
                    .entry(cursor.session_id.clone())
                    .or_insert_with(|| cursor.cwd_label.clone());
            }
            if let Some(alias) = cursor
                .title_alias
                .as_deref()
                .filter(|a| !a.is_empty() && *a != cursor.session_id)
            {
                title_aliases
                    .entry(cursor.session_id.clone())
                    .or_insert_with(|| alias.to_owned());
            }
            if let Some(active) = &cursor.active_turn {
                if self
                    .gateway_cache
                    .is_gateway_provider(&cursor.current_provider)
                {
                    continue;
                }
                let last_activity_ms = cursor
                    .stamp
                    .modified_ms()
                    .map(|m| m.max(active.updated_ms))
                    .unwrap_or(active.updated_ms);
                let age_secs = (now.timestamp_millis() - last_activity_ms) / 1000;
                if age_secs <= RUNNING_STALE_SECS {
                    let provider = effective_provider(&cursor.current_provider);
                    let account = effective_account(&cursor.current_provider);
                    let pin = self.key_pin_cache.pin_for(provider);
                    running.push(PiRunningSession {
                        conversation_id: cursor.session_id.clone(),
                        root_session_id: cursor.session_id.clone(),
                        agent: AGENT.to_string(),
                        provider: provider.to_string(),
                        account: account.to_string(),
                        pin,
                        title: cursor.cwd_label.clone(),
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

        let key_pins = self.key_pin_cache.pins.clone();
        let metadata_changed = titles != self.last_titles
            || title_aliases != self.last_title_aliases
            || running != self.last_running
            || key_pins != self.last_key_pins;
        if !metadata_changed {
            return PiLiveUpdate {
                ledger_updated,
                ..Default::default()
            };
        }
        self.last_titles = titles.clone();
        self.last_title_aliases = title_aliases.clone();
        self.last_running = running.clone();
        self.last_key_pins = key_pins.clone();
        PiLiveUpdate {
            titles,
            title_aliases,
            running,
            key_pins,
            metadata_changed: true,
            ledger_updated,
        }
    }

    fn collect_target_files(&self, full_sweep: bool, active_cutoff_ms: i64) -> Vec<PathBuf> {
        let mut seen_paths = HashSet::new();
        let mut result = Vec::new();
        let mut push_unique = |path: PathBuf| {
            if seen_paths.insert(path.clone()) {
                result.push(path);
            }
        };

        if full_sweep {
            if let Some(agent_dir) = self.config.agent_dir.as_deref() {
                collect_jsonl_recursive(&agent_dir.join("sessions"), 3, &mut push_unique);
            }
            for dir in &self.discovered_extra_dirs {
                collect_jsonl_recursive(dir, 2, &mut push_unique);
            }
            return result;
        }

        // 热路径：复扫活跃/近期已知文件 + 扫描近期有写入的新建会话文件。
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
        if let Some(agent_dir) = self.config.agent_dir.as_deref() {
            collect_recent_jsonl(
                &agent_dir.join("sessions"),
                2,
                active_cutoff_ms,
                &mut push_unique,
            );
        }
        for dir in &self.discovered_extra_dirs {
            collect_recent_jsonl(dir, 1, active_cutoff_ms, &mut push_unique);
        }
        result
    }

    fn scan_session_file(&mut self, path: &Path, out: &mut UsageBatch) -> bool {
        let Some(stamp) = FileStamp::read(path) else {
            return false;
        };
        let cursor = self.files.entry(path.to_path_buf()).or_default();
        if cursor.stamp == stamp && cursor.offset == stamp.len {
            return false;
        }
        if stamp.len < cursor.offset {
            *cursor = SessionCursor::default();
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

        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .unwrap_or("");
        let fallback_id = extract_session_id_from_filename(stem);
        let stem_alias = extract_title_alias_from_filename(stem);

        for line_bytes in raw_lines {
            let head = &line_bytes[..line_bytes.len().min(512)];
            // 跳过体积最大的 system 载荷；toolResult 仅提取头部时间戳更新步起点和活跃态，不解析整行正文。
            if find_bytes(head, b"\"role\":\"system\"").is_some() {
                continue;
            }
            if find_bytes(head, b"\"role\":\"toolResult\"").is_some() {
                if let Some(ts_str) = extract_json_str_field(head, b"timestamp") {
                    if let Some(ms) = parse_rfc3339_ms(ts_str) {
                        cursor.step_start_ms = Some(ms);
                        if !self
                            .gateway_cache
                            .is_gateway_provider(&cursor.current_provider)
                        {
                            touch_or_start_active_turn(&mut cursor.active_turn, ms, ts_str);
                        }
                    }
                }
                continue;
            }
            let is_flow_ttft = find_bytes(head, b"\"type\":\"custom\"").is_some()
                && find_bytes(head, b"\"flow_ttft\"").is_some();
            if !is_flow_ttft
                && find_bytes(head, b"\"type\":\"session\"").is_none()
                && find_bytes(head, b"\"type\":\"model_change\"").is_none()
                && find_bytes(head, b"\"type\":\"thinking_level_change\"").is_none()
                && find_bytes(head, b"\"type\":\"message\"").is_none()
            {
                continue;
            }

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

            match kind {
                "session" => {
                    if let Some(id) = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        cursor.session_id = id.to_owned();
                    }
                    if let Some(alias) = stem_alias.as_deref() {
                        if alias != cursor.session_id {
                            cursor.title_alias = Some(alias.to_owned());
                        }
                    }
                    if let Some(cwd) = obj.get("cwd").and_then(Value::as_str) {
                        let label = cwd_basename(cwd);
                        if !label.is_empty() {
                            cursor.cwd_label = label;
                        }
                    }
                }
                "model_change" => {
                    if let Some(provider) = obj
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        cursor.current_provider = provider.to_owned();
                    }
                    if let Some(model) = obj
                        .get("modelId")
                        .or_else(|| obj.get("model"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        cursor.current_model = model.to_owned();
                    }
                }
                "thinking_level_change" => {
                    if let Some(level) = obj
                        .get("thinkingLevel")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        cursor.current_effort = level.to_lowercase();
                    }
                }
                "custom" => {
                    if obj.get("customType").and_then(Value::as_str) != Some(FLOW_TTFT_CUSTOM_TYPE)
                    {
                        continue;
                    }
                    let Some(entry) = parse_flow_ttft_entry(obj.get("data")) else {
                        continue;
                    };
                    if let Some(recent) = take_matching_recent_assistant(
                        &mut cursor.recent_assistants,
                        entry.response_id.as_deref(),
                        entry.msg_timestamp,
                    ) {
                        if let Some(valid_ttft) =
                            validate_ttft_ms(entry.ttft_ms, recent.duration_ms, entry.duration_ms)
                        {
                            if out.patch_pending_line(&recent.rid, valid_ttft) {
                                self.seen.insert(recent.rid, false);
                            } else if self.seen.get(&recent.rid) == Some(&true) {
                                out.timings
                                    .insert(recent.rid.clone(), (recent.end_ms, valid_ttft));
                                self.seen.insert(recent.rid, false);
                            }
                        }
                    } else {
                        push_bounded(&mut cursor.pending_ttft, entry, MAX_PENDING_TTFT);
                    }
                }
                "message" => {
                    let Some(msg) = obj.get("message").and_then(Value::as_object) else {
                        continue;
                    };
                    match msg.get("role").and_then(Value::as_str) {
                        Some("user") => {
                            if cursor.session_id.is_empty() {
                                if let Some(id) = fallback_id.as_deref() {
                                    cursor.session_id = id.to_owned();
                                }
                            }
                            cursor.current_turn += 1;
                            let user_ms = msg
                                .get("timestamp")
                                .and_then(parse_pi_timestamp_ms)
                                .or(ts_ms);
                            cursor.current_turn_start_ms = user_ms;
                            cursor.step_start_ms = user_ms;
                            if self
                                .gateway_cache
                                .is_gateway_provider(&cursor.current_provider)
                            {
                                cursor.active_turn = None;
                            } else if let Some(ms) = user_ms {
                                let ts_rfc = if !ts_str.is_empty() {
                                    ts_str.to_owned()
                                } else {
                                    format_utc_ms(ms)
                                };
                                cursor.active_turn = Some(ActiveTurn {
                                    started_ms: ms,
                                    started_at: ts_rfc.clone(),
                                    updated_ms: ms,
                                    updated_at: ts_rfc,
                                });
                            }
                        }
                        Some("assistant") => {
                            if cursor.session_id.is_empty() {
                                if let Some(id) = fallback_id.as_deref() {
                                    cursor.session_id = id.to_owned();
                                }
                            }
                            if let Some(alias) = stem_alias.as_deref() {
                                if cursor.title_alias.is_none() && alias != cursor.session_id {
                                    cursor.title_alias = Some(alias.to_owned());
                                }
                            }
                            let provider = msg
                                .get("provider")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(cursor.current_provider.as_str())
                                .to_owned();
                            if !provider.is_empty() {
                                cursor.current_provider = provider.clone();
                            }
                            let model = msg
                                .get("model")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(cursor.current_model.as_str())
                                .to_owned();
                            if !model.is_empty() {
                                cursor.current_model = model.clone();
                            }

                            let response_id = msg
                                .get("responseId")
                                .or_else(|| msg.get("response_id"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let msg_start_ms = msg.get("timestamp").and_then(parse_pi_timestamp_ms);

                            // 经过 Magpie 网关的调用已由 usage.jsonl 与 /trace 完整记录，直接跳过避免重复计数。
                            if self.gateway_cache.is_gateway_provider(&provider) {
                                let _ = take_matching_pending_ttft(
                                    &mut cursor.pending_ttft,
                                    response_id,
                                    msg_start_ms,
                                );
                                cursor.active_turn = None;
                                cursor.step_start_ms = ts_ms;
                                continue;
                            }

                            let stop_reason = msg
                                .get("stopReason")
                                .or_else(|| msg.get("stop_reason"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            if matches!(stop_reason, "toolUse" | "tool_use") {
                                if let Some(ms) = ts_ms {
                                    touch_or_start_active_turn(&mut cursor.active_turn, ms, ts_str);
                                }
                            } else {
                                cursor.active_turn = None;
                            }

                            let usage = msg.get("usage");
                            let input = usage
                                .and_then(|u| u.get("input"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let output = usage
                                .and_then(|u| u.get("output"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let cache_read = usage
                                .and_then(|u| u.get("cacheRead").or_else(|| u.get("cache_read")))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let has_tokens = input > 0 || output > 0 || cache_read > 0;
                            if !has_tokens && !matches!(stop_reason, "error" | "aborted") {
                                let _ = take_matching_pending_ttft(
                                    &mut cursor.pending_ttft,
                                    response_id,
                                    msg_start_ms,
                                );
                                cursor.step_start_ms = ts_ms;
                                continue;
                            }

                            let end_ms = ts_ms.or(msg_start_ms);
                            let start_ms = msg_start_ms.or(cursor.step_start_ms);
                            let msg_duration_ms = msg
                                .get("durationMs")
                                .or_else(|| msg.get("duration_ms"))
                                .and_then(Value::as_f64)
                                .and_then(|d| {
                                    let raw = d.round() as i64;
                                    compute_step_duration(0, raw, output)
                                });
                            let duration_ms = end_ms
                                .zip(start_ms)
                                .and_then(|(end, start)| compute_step_duration(start, end, output))
                                .or(msg_duration_ms);
                            let record_ts = if !ts_str.is_empty() {
                                ts_str.to_owned()
                            } else if let Some(ms) = end_ms {
                                format_utc_ms(ms)
                            } else {
                                let _ = take_matching_pending_ttft(
                                    &mut cursor.pending_ttft,
                                    response_id,
                                    msg_start_ms,
                                );
                                cursor.step_start_ms = ts_ms;
                                continue;
                            };

                            if cursor.current_turn == 0 {
                                cursor.current_turn = 1;
                                cursor.current_turn_start_ms = start_ms.or(end_ms);
                            }

                            let rid = match obj
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                Some(entry_id) => {
                                    format!("{RID_PREFIX}{}:{entry_id}", cursor.session_id)
                                }
                                None => {
                                    cursor.msg_seq += 1;
                                    format!(
                                        "{RID_PREFIX}{}:seq:{}",
                                        cursor.session_id, cursor.msg_seq
                                    )
                                }
                            };

                            let matched_ttft = take_matching_pending_ttft(
                                &mut cursor.pending_ttft,
                                response_id,
                                msg_start_ms,
                            );
                            let ttft_ms = matched_ttft.and_then(|entry| {
                                validate_ttft_ms(entry.ttft_ms, duration_ms, entry.duration_ms)
                            });

                            let local_cost = usage
                                .and_then(|u| u.pointer("/cost/total"))
                                .and_then(Value::as_f64)
                                .filter(|c| c.is_finite() && *c > 0.0);

                            let provider_pin = self.key_pin_cache.pin_for(&provider);
                            emit_usage_record(
                                cursor,
                                &mut self.seen,
                                rid.clone(),
                                &record_ts,
                                end_ms,
                                &provider,
                                provider_pin.as_deref(),
                                &model,
                                stop_reason,
                                input,
                                output,
                                cache_read,
                                duration_ms,
                                ttft_ms,
                                local_cost,
                                out,
                            );
                            if ttft_ms.is_none() {
                                if let (Some(end), Some(dur)) = (end_ms, duration_ms) {
                                    push_bounded(
                                        &mut cursor.recent_assistants,
                                        RecentAssistant {
                                            rid,
                                            response_id: response_id.map(str::to_owned),
                                            msg_timestamp: msg_start_ms,
                                            end_ms: end,
                                            duration_ms: Some(dur),
                                        },
                                        MAX_RECENT_ASSISTANTS,
                                    );
                                }
                            }
                            cursor.step_start_ms = end_ms;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        true
    }
}

#[derive(Default)]
struct UsageBatch {
    lines: Vec<String>,
    /// 仅当 `flow_ttft` 晚于对应 `assistant` 落盘，或升级重扫已入账记录时产生。
    timings: HashMap<String, (i64, f64)>,
}

impl UsageBatch {
    fn patch_pending_line(&mut self, rid: &str, ttft_ms: f64) -> bool {
        for line in self.lines.iter_mut().rev() {
            let Ok(mut row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if row["rid"].as_str() != Some(rid) {
                continue;
            }
            if row["ttft_exact"] == true {
                return false;
            }
            if row["ms"].as_f64().is_none_or(|ms| ms <= ttft_ms) {
                return false;
            }
            row["ttft_ms"] = json!(ttft_ms);
            row["ttft_exact"] = json!(true);
            if let Ok(serialized) = serde_json::to_string(&row) {
                *line = serialized;
                return true;
            }
            return false;
        }
        false
    }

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

fn push_bounded<T>(buf: &mut Vec<T>, item: T, limit: usize) {
    buf.push(item);
    if buf.len() > limit {
        let excess = buf.len() - limit;
        buf.drain(0..excess);
    }
}

fn parse_flow_ttft_entry(data: Option<&Value>) -> Option<PendingTtft> {
    let map = data?.as_object()?;
    let ttft_ms = map
        .get("ttftMs")
        .or_else(|| map.get("ttft_ms"))
        .and_then(Value::as_f64)?;
    if !ttft_ms.is_finite() || ttft_ms <= 0.0 {
        return None;
    }
    let duration_ms = map
        .get("durationMs")
        .or_else(|| map.get("duration_ms"))
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d > 0.0);
    if duration_ms.is_some_and(|dur| ttft_ms >= dur) {
        return None;
    }
    let response_id = map
        .get("responseId")
        .or_else(|| map.get("response_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let msg_timestamp = map
        .get("msgTimestamp")
        .or_else(|| map.get("msg_timestamp"))
        .and_then(parse_pi_timestamp_ms);
    Some(PendingTtft {
        response_id,
        msg_timestamp,
        ttft_ms,
        duration_ms,
    })
}

fn validate_ttft_ms(
    ttft_ms: f64,
    duration_ms: Option<f64>,
    entry_duration_ms: Option<f64>,
) -> Option<f64> {
    if !ttft_ms.is_finite() || ttft_ms <= 0.0 {
        return None;
    }
    let dur = duration_ms?;
    if !dur.is_finite() || dur <= 0.0 || ttft_ms >= dur {
        return None;
    }
    if entry_duration_ms.is_some_and(|ed| ed.is_finite() && ed > 0.0 && ttft_ms >= ed) {
        return None;
    }
    let rounded = round_tenths(ttft_ms);
    (rounded > 0.0 && rounded < round_tenths(dur)).then_some(rounded)
}

fn take_matching_pending_ttft(
    pending: &mut Vec<PendingTtft>,
    response_id: Option<&str>,
    msg_timestamp: Option<i64>,
) -> Option<PendingTtft> {
    if pending.is_empty() {
        return None;
    }
    if let Some(rid) = response_id.filter(|s| !s.is_empty()) {
        if let Some(idx) = pending
            .iter()
            .rposition(|p| p.response_id.as_deref() == Some(rid))
        {
            return Some(pending.remove(idx));
        }
    }
    if let Some(ts) = msg_timestamp {
        if let Some(idx) = pending.iter().rposition(|p| p.msg_timestamp == Some(ts)) {
            return Some(pending.remove(idx));
        }
    }
    if let Some(idx) = pending
        .iter()
        .rposition(|p| p.response_id.is_none() && p.msg_timestamp.is_none())
    {
        return Some(pending.remove(idx));
    }
    None
}

fn take_matching_recent_assistant(
    recent: &mut Vec<RecentAssistant>,
    response_id: Option<&str>,
    msg_timestamp: Option<i64>,
) -> Option<RecentAssistant> {
    if recent.is_empty() {
        return None;
    }
    if let Some(rid) = response_id.filter(|s| !s.is_empty()) {
        if let Some(idx) = recent
            .iter()
            .rposition(|a| a.response_id.as_deref() == Some(rid))
        {
            return Some(recent.remove(idx));
        }
    }
    if let Some(ts) = msg_timestamp {
        if let Some(idx) = recent.iter().rposition(|a| a.msg_timestamp == Some(ts)) {
            return Some(recent.remove(idx));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn emit_usage_record(
    cursor: &SessionCursor,
    seen: &mut HashMap<String, bool>,
    rid: String,
    ts_str: &str,
    end_ms: Option<i64>,
    provider: &str,
    provider_pin: Option<&str>,
    model: &str,
    stop_reason: &str,
    input: u64,
    output: u64,
    cache_read: u64,
    duration_ms: Option<f64>,
    ttft_ms: Option<f64>,
    local_cost: Option<f64>,
    out: &mut UsageBatch,
) {
    if cursor.session_id.is_empty() || ts_str.is_empty() {
        return;
    }
    if let Some(needs_backfill) = seen.get_mut(&rid) {
        if *needs_backfill {
            if let (Some(end), Some(ttft)) = (end_ms, ttft_ms) {
                out.timings.insert(rid, (end, ttft));
                *needs_backfill = false;
            }
        }
        return;
    }
    seen.insert(rid.clone(), ttft_ms.is_none());
    let (status, stop) = match stop_reason {
        "toolUse" | "tool_use" => (200u16, "tool_use"),
        "aborted" => (499u16, "aborted"),
        "error" => (500u16, "error"),
        "stop" | "length" | "" => (200u16, "completed"),
        other => (200u16, other),
    };
    let eff_provider = effective_provider(provider);
    let eff_account = effective_account(provider);
    let eff_model = if model.trim().is_empty() {
        "pi"
    } else {
        model.trim()
    };
    let mut record = json!({
        "t": ts_str,
        "session": cursor.session_id,
        "agent": AGENT,
        "provider": eff_provider,
        "providerAccount": eff_account,
        "model": eff_model,
        "req": eff_model,
        "served": eff_model,
        "effort": cursor.current_effort,
        "rid": rid,
        "local_source": true,
        "status": status,
        "stop": stop,
        "in": input,
        "out": output,
        "cache_read": cache_read,
        "turn": cursor.current_turn.max(1),
    });
    let obj = record.as_object_mut().unwrap();
    if let Some(pin) = provider_pin.filter(|s| !s.is_empty()) {
        obj.insert("providerPin".into(), json!(pin));
    }
    if let Some(turn_start) = cursor.current_turn_start_ms {
        obj.insert("turn_start_ms".into(), json!(turn_start));
    }
    if let Some(ms) = duration_ms {
        obj.insert("ms".into(), json!(round_tenths(ms)));
        // 命中 flow_ttft 写入精确首响与 ttft_exact=true；历史无记录仍置 0.0 且不标 ttft_exact 以展示「—」。
        obj.insert("ttft_ms".into(), json!(ttft_ms.unwrap_or(0.0)));
        if ttft_ms.is_some() {
            obj.insert("ttft_exact".into(), json!(true));
        }
    }
    if let Some(cost) = local_cost {
        obj.insert("local_cost".into(), json!(cost));
    }
    if let Ok(serialized) = serde_json::to_string(&record) {
        out.lines.push(serialized);
    }
}

fn effective_provider(provider: &str) -> &str {
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        PROVIDER
    } else {
        trimmed
    }
}

fn effective_account(provider: &str) -> &str {
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        AGENT
    } else {
        trimmed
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

fn touch_or_start_active_turn(active: &mut Option<ActiveTurn>, ms: i64, ts_str: &str) {
    let ts_rfc = if !ts_str.is_empty() {
        ts_str.to_owned()
    } else {
        format_utc_ms(ms)
    };
    if let Some(turn) = active.as_mut() {
        if ms >= turn.updated_ms {
            turn.updated_ms = ms;
            turn.updated_at = ts_rfc;
        }
    } else {
        *active = Some(ActiveTurn {
            started_ms: ms,
            started_at: ts_rfc.clone(),
            updated_ms: ms,
            updated_at: ts_rfc,
        });
    }
}

fn discover_flow_coding_pi_session_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Some(fc_home) = flow_coding_home_dir() else {
        return dirs;
    };
    let legacy = fc_home.join("pi-sessions");
    if legacy.is_dir() {
        dirs.push(legacy);
    }
    let active_file = fc_home.join("workspace-active.json");
    if let Ok(text) = fs::read_to_string(&active_file) {
        if let Some(runtime_dir) = parse_flow_coding_workspace_pi_dir(&text) {
            if runtime_dir.is_dir() && !dirs.contains(&runtime_dir) {
                dirs.push(runtime_dir);
            }
        }
    }
    dirs
}

fn parse_flow_coding_workspace_pi_dir(raw: &str) -> Option<PathBuf> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let root = val
        .get("root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let device_id = val
        .get("device_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(
        PathBuf::from(root)
            .join(".local")
            .join(device_id)
            .join("runtime")
            .join("pi-sessions"),
    )
}

fn flow_coding_home_dir() -> Option<PathBuf> {
    if let Some(env_home) = std::env::var_os("FLOW_CODING_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(env_home));
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(crate::paths::directories_base);
        Some(base.join("rs_flow_coding"))
    }
    #[cfg(target_os = "macos")]
    {
        Some(
            crate::paths::directories_base()
                .join("Library")
                .join("Application Support")
                .join("rs_flow_coding"),
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::directories_base().join(".local/share"));
        Some(base.join("rs_flow_coding"))
    }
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

fn extract_session_id_from_filename(stem: &str) -> Option<String> {
    if stem.is_empty() {
        return None;
    }
    // 独立 Pi CLI 文件名格式：2026-12-24T06-21-25-169Z_<uuid>
    if let Some((_, tail)) = stem.rsplit_once('_') {
        if !tail.is_empty() {
            return Some(tail.to_owned());
        }
    }
    Some(stem.to_owned())
}

fn extract_title_alias_from_filename(stem: &str) -> Option<String> {
    if stem.is_empty() || stem.contains('_') {
        return None;
    }
    // Flow Coding 托管的 pi-sessions/<fc_uuid>.jsonl：文件名本身即 flow-coding.json 索引键。
    Some(stem.to_owned())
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

fn collect_recent_jsonl(
    dir: &Path,
    max_depth: usize,
    active_cutoff_ms: i64,
    out: &mut impl FnMut(PathBuf),
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if meta.is_file() {
            if modified_ms >= active_cutoff_ms
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
            {
                out(path);
            }
        } else if max_depth > 0 && meta.is_dir() && modified_ms >= active_cutoff_ms {
            collect_recent_jsonl(&path, max_depth - 1, active_cutoff_ms, out);
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_json_str_field<'a>(bytes: &'a [u8], key: &[u8]) -> Option<&'a str> {
    let mut pattern = Vec::with_capacity(key.len() + 4);
    pattern.push(b'"');
    pattern.extend_from_slice(key);
    pattern.extend_from_slice(b"\":\"");
    let start = find_bytes(bytes, &pattern)? + pattern.len();
    let rest = bytes.get(start..)?;
    let end = rest.iter().position(|b| *b == b'"')?;
    std::str::from_utf8(&rest[..end]).ok()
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

fn parse_pi_timestamp_ms(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => parse_rfc3339_ms(s),
        _ => None,
    }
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

/// 生成供实时运行态展示的本地时间 HH:MM:SS。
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
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "magpie-hud-pi-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn models_json_detects_only_magpie_gateway_providers() {
        let json = r#"{
            "providers": {
                "magpie-proxy": { "baseUrl": "http://127.0.0.1:3425/v1" },
                "custom-local-gw": { "baseUrl": "http://localhost:3425/v1" },
                "gemini-bridge": { "baseUrl": "http://127.0.0.1:14328/v1" },
                "opencode-go": { "baseUrl": "https://opencode.ai/zen/go/v1" }
            }
        }"#;
        let mut out = HashSet::new();
        parse_gateway_providers_models_json(json, "127.0.0.1:3425", &mut out);
        assert!(out.contains("magpie-proxy"));
        assert!(out.contains("custom-local-gw"));
        assert!(
            !out.contains("gemini-bridge"),
            "非 Magpie 端口的本地桥接（如 14328）应按直连采集"
        );
        assert!(!out.contains("opencode-go"));
    }

    #[test]
    fn collector_ingests_direct_pi_sessions_skips_magpie_and_tracks_running() {
        let root = temp_dir("collect");
        let agent_dir = root.join("pi-agent");
        let cli_sess_dir = agent_dir.join("sessions").join("--E--demo--");
        let fc_sess_dir = root.join("fc-pi-sessions");
        fs::create_dir_all(&cli_sess_dir).unwrap();
        fs::create_dir_all(&fc_sess_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"gw-local":{"baseUrl":"http://127.0.0.1:3425/v1"},"gemini-bridge":{"baseUrl":"http://127.0.0.1:14328/v1"}}}"#,
        )
        .unwrap();

        // 1) Flow Coding 托管的 Pi 会话：第 1 条走 magpie（跳过），第 2 条直连 opencode-go 且正在执行 toolUse（运行中）
        let fc_file = fc_sess_dir.join("1b8fbbcd-19ca-49b1-910e-f2f826fc5ddf.jsonl");
        let fc_lines = [
            json!({"type":"session","version":3,"id":"01a2bb5a-f2de-7455-95eb-1fff467391d4","timestamp":"2026-12-28T06:33:49.535Z","cwd":"E:\\Project\\SY_Code"}),
            json!({"type":"thinking_level_change","id":"t1","timestamp":"2026-12-28T06:33:49.714Z","thinkingLevel":"max"}),
            json!({"type":"message","id":"u1","timestamp":"2026-12-28T06:33:50.000Z","message":{"role":"user","timestamp":1798439630000i64,"content":[]}}),
            json!({"type":"message","id":"a_gw","timestamp":"2026-12-28T06:33:55.000Z","message":{"role":"assistant","provider":"magpie","model":"opencode-go/deepseek-v4.1-flash","stopReason":"stop","timestamp":1798439630500i64,"usage":{"input":1000,"output":200,"cacheRead":0}}}),
            json!({"type":"message","id":"u2","timestamp":"2026-12-28T06:34:00.000Z","message":{"role":"user","timestamp":1798439640000i64,"content":[]}}),
            json!({"type":"message","id":"a_direct","timestamp":"2026-12-28T06:34:10.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","stopReason":"toolUse","timestamp":1798439640200i64,"usage":{"input":31926,"output":581,"cacheRead":256,"cost":{"total":0.005138}}}}),
            json!({"type":"message","id":"tr1","timestamp":"2026-12-28T06:34:11.000Z","message":{"role":"toolResult","timestamp":1798439651000i64,"content":[]}}),
        ];
        fs::write(
            &fc_file,
            fc_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        // 2) 独立 Pi CLI 会话：直连 gemini-bridge 已完成
        let cli_file = cli_sess_dir
            .join("2026-12-28T06-20-00-000Z_01a2bb00-0000-7000-8000-000000000001.jsonl");
        let cli_lines = [
            json!({"type":"session","version":3,"id":"01a2bb00-0000-7000-8000-000000000001","timestamp":"2026-12-28T06:20:00.000Z","cwd":"E:\\Project\\gemini-bridge"}),
            json!({"type":"message","id":"u1","timestamp":"2026-12-28T06:20:01.000Z","message":{"role":"user","timestamp":1798438801000i64,"content":[]}}),
            json!({"type":"message","id":"a1","timestamp":"2026-12-28T06:20:06.000Z","message":{"role":"assistant","provider":"gemini-bridge","model":"gemini-4-neon","stopReason":"stop","timestamp":1798438801500i64,"usage":{"input":500,"output":250,"cacheRead":4500}}}),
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

        let ledger = root.join("pi-usage.jsonl");
        let cache = root.join("pi-cursors-v1.json");
        let mut collector = PiCollector::new(
            PiConfig {
                enabled: true,
                agent_dir: Some(agent_dir),
                extra_session_dirs: vec![fc_sess_dir],
                auto_discover_flow_coding: false,
            },
            ledger.clone(),
            "127.0.0.1:3425".into(),
        )
        .with_cursor_cache(cache.clone());

        let now = DateTime::parse_from_rfc3339("2026-12-28T06:34:20Z")
            .unwrap()
            .with_timezone(&Utc);
        let update = collector.poll_at(now);
        assert!(update.ledger_updated);
        assert!(update.metadata_changed);
        assert_eq!(
            update
                .title_aliases
                .get("01a2bb5a-f2de-7455-95eb-1fff467391d4")
                .map(String::as_str),
            Some("1b8fbbcd-19ca-49b1-910e-f2f826fc5ddf")
        );
        assert_eq!(
            update
                .titles
                .get("01a2bb00-0000-7000-8000-000000000001")
                .map(String::as_str),
            Some("gemini-bridge")
        );
        assert_eq!(update.running.len(), 1);
        assert_eq!(
            update.running[0].root_session_id,
            "01a2bb5a-f2de-7455-95eb-1fff467391d4"
        );
        assert_eq!(update.running[0].model, "deepseek-v4.1-flash");
        assert_eq!(update.running[0].provider, "opencode-go");

        let rows: Vec<Value> = fs::read_to_string(&ledger)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2, "应跳过 magpie 网关消息，仅落盘 2 条直连消息");
        let opencode = rows
            .iter()
            .find(|r| r["provider"] == "opencode-go")
            .unwrap();
        assert_eq!(opencode["agent"], "Pi");
        assert_eq!(opencode["local_source"], true);
        assert_eq!(opencode["in"], 31926);
        assert_eq!(opencode["out"], 581);
        assert_eq!(opencode["cache_read"], 256);
        assert_eq!(opencode["ms"], 9800.0);
        assert_eq!(opencode["ttft_ms"], 0.0);
        assert!(opencode.get("ttft_exact").is_none());
        assert_eq!(opencode["local_cost"], 0.005138);

        // 重启后加载游标缓存，不重复写入
        let mut collector2 = PiCollector::new(
            PiConfig {
                enabled: true,
                agent_dir: Some(root.join("pi-agent")),
                extra_session_dirs: vec![root.join("fc-pi-sessions")],
                auto_discover_flow_coding: false,
            },
            ledger.clone(),
            "127.0.0.1:3425".into(),
        )
        .with_cursor_cache(cache);
        let update2 = collector2.poll_at(now);
        assert!(!update2.ledger_updated);
        assert_eq!(fs::read_to_string(&ledger).unwrap().lines().count(), 2);

        // 追加完成消息后运行态消失且新增一条账本记录
        let mut f = OpenOptions::new().append(true).open(&fc_file).unwrap();
        writeln!(
            f,
            "{}",
            json!({"type":"message","id":"a_done","timestamp":"2026-12-28T06:34:25.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","stopReason":"stop","timestamp":1798439651100i64,"usage":{"input":1000,"output":400,"cacheRead":32000}}})
        )
        .unwrap();
        let now2 = DateTime::parse_from_rfc3339("2026-12-28T06:34:26Z")
            .unwrap()
            .with_timezone(&Utc);
        let update3 = collector2.poll_at(now2);
        assert!(update3.ledger_updated);
        assert!(update3.running.is_empty());
        assert_eq!(fs::read_to_string(&ledger).unwrap().lines().count(), 3);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parses_flow_coding_workspace_active_pi_dir() {
        let raw = r#"{
            "schema_version": 1,
            "root": "E:\\Project\\FlowCoding",
            "device_id": "34fbd4e6-ce03-4709-b738-0c7d44a8c1d7"
        }"#;
        let path = parse_flow_coding_workspace_pi_dir(raw).unwrap();
        assert_eq!(
            path,
            PathBuf::from("E:\\Project\\FlowCoding")
                .join(".local")
                .join("34fbd4e6-ce03-4709-b738-0c7d44a8c1d7")
                .join("runtime")
                .join("pi-sessions")
        );
    }

    #[test]
    fn sha256_prefix10_matches_standard_vectors() {
        assert_eq!(sha256_prefix10(""), "e3b0c44298");
        assert_eq!(sha256_prefix10("abc"), "ba7816bf8f");
        assert_eq!(
            sha256_prefix10("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d2"
        );
    }

    #[test]
    fn pi_key_pin_cache_prefers_auth_json_and_emits_provider_pin() {
        let root = std::env::temp_dir().join(format!(
            "magpie-hud-pi-pin-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let agent_dir = root.join("pi-agent");
        let sess_dir = agent_dir.join("sessions").join("--demo--");
        fs::create_dir_all(&sess_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"opencode-go":{"baseUrl":"https://opencode.ai/zen/go/v1","apiKey":"old-key"}}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"opencode-go":{"type":"api_key","key":"abc"}}"#,
        )
        .unwrap();

        let sess_file = sess_dir.join("2026-12-28T06-34-00-000Z_pin-sess.jsonl");
        let lines = [
            json!({"type":"session","version":3,"id":"pin-sess","timestamp":"2026-12-28T06:34:00.000Z","cwd":"D:\\Proj\\Alpha"}),
            json!({"type":"message","id":"u1","timestamp":"2026-12-28T06:34:01.000Z","message":{"role":"user","content":"hi","timestamp":1798439641000i64}}),
            json!({"type":"message","id":"a1","timestamp":"2026-12-28T06:34:10.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","stopReason":"toolUse","timestamp":1798439642000i64,"usage":{"input":100,"output":20,"cacheRead":0}}}),
        ];
        fs::write(
            &sess_file,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let ledger = root.join("pi-usage.jsonl");
        let cfg = PiConfig {
            enabled: true,
            agent_dir: Some(agent_dir),
            extra_session_dirs: Vec::new(),
            auto_discover_flow_coding: false,
        };
        let mut collector = PiCollector::new(cfg, ledger.clone(), "127.0.0.1:3425".into());
        let now = DateTime::parse_from_rfc3339("2026-12-28T06:34:15Z")
            .unwrap()
            .with_timezone(&Utc);
        let update = collector.poll_at(now);
        assert_eq!(
            update.key_pins.get("opencode-go").map(String::as_str),
            Some("opencode-go/ba7816bf8f")
        );
        assert_eq!(update.running.len(), 1);
        assert_eq!(
            update.running[0].pin.as_deref(),
            Some("opencode-go/ba7816bf8f")
        );

        let raw = fs::read_to_string(&ledger).unwrap();
        let row: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        assert_eq!(row["providerPin"], "opencode-go/ba7816bf8f");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn collects_flow_ttft_before_and_after_assistant_with_validation_and_backfill() {
        let root = temp_dir("flow-ttft");
        let agent_dir = root.join("pi-agent");
        let fc_sess_dir = root.join("fc-pi-sessions");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(&fc_sess_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"magpie":{"baseUrl":"http://127.0.0.1:3425/v1"}}}"#,
        )
        .unwrap();

        let sess_file = fc_sess_dir.join("ttft-session.jsonl");
        let lines = [
            json!({"type":"session","version":3,"id":"ttft-sess-1","timestamp":"2026-12-28T06:00:00.000Z","cwd":"D:\\Proj\\Demo"}),
            json!({"type":"message","id":"u1","timestamp":"2026-12-28T06:00:01.000Z","message":{"role":"user","timestamp":1798437601000i64,"content":[]}}),
            // 0) Magpie 网关调用（即使带 flow_ttft 也应跳过且不污染后续直连步骤）
            json!({"type":"custom","id":"c_gw","customType":"flow_ttft","timestamp":"2026-12-28T06:00:03.999Z","data":{"responseId":"resp-gw","msgTimestamp":1798437601100i64,"ttftMs":333,"durationMs":2900}}),
            json!({"type":"message","id":"a_gw","timestamp":"2026-12-28T06:00:04.000Z","message":{"role":"assistant","provider":"magpie","model":"opencode-go/deepseek-v4.1-flash","responseId":"resp-gw","stopReason":"stop","timestamp":1798437601100i64,"durationMs":2900,"usage":{"input":1000,"output":200,"cacheRead":0}}}),
            // 1) Pi 实际顺序：flow_ttft 在 assistant 之前（按 responseId 命中）
            json!({"type":"custom","id":"c1","customType":"flow_ttft","timestamp":"2026-12-28T06:00:09.999Z","data":{"responseId":"resp-1","msgTimestamp":1798437605000i64,"ttftMs":1200,"durationMs":5000}}),
            json!({"type":"message","id":"a1","timestamp":"2026-12-28T06:00:10.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","responseId":"resp-1","stopReason":"toolUse","timestamp":1798437605000i64,"durationMs":5000,"usage":{"input":2000,"output":380,"cacheRead":0}}}),
            // 2) 越界 flow_ttft（ttftMs >= durationMs）必须丢弃，不标 ttft_exact
            json!({"type":"custom","id":"c_bad","customType":"flow_ttft","timestamp":"2026-12-28T06:00:15.999Z","data":{"responseId":"resp-bad","msgTimestamp":1798437612000i64,"ttftMs":4500,"durationMs":4000}}),
            json!({"type":"message","id":"a_bad","timestamp":"2026-12-28T06:00:16.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","responseId":"resp-bad","stopReason":"toolUse","timestamp":1798437612000i64,"durationMs":4000,"usage":{"input":1000,"output":200,"cacheRead":0}}}),
            // 3) flow_ttft 在 assistant 之后、同轮落盘（按 msgTimestamp 命中并在内存批内回填）
            json!({"type":"message","id":"a_after_same","timestamp":"2026-12-28T06:00:22.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","stopReason":"toolUse","timestamp":1798437618000i64,"durationMs":4000,"usage":{"input":1000,"output":300,"cacheRead":0}}}),
            json!({"type":"custom","id":"c_after_same","customType":"flow_ttft","timestamp":"2026-12-28T06:00:22.005Z","data":{"msgTimestamp":1798437618000i64,"ttftMs":1000,"durationMs":4000}}),
            // 4) 先写 assistant，下一轮 poll 才追加 flow_ttft（触发原子回填）
            json!({"type":"message","id":"a_backfill","timestamp":"2026-12-28T06:00:30.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","responseId":"resp-bf","stopReason":"stop","timestamp":1798437625000i64,"durationMs":5000,"usage":{"input":1000,"output":400,"cacheRead":0}}}),
            // 5) 历史无 flow_ttft 记录：保持 ttft_ms=0.0 且不标 ttft_exact
            json!({"type":"message","id":"a_legacy","timestamp":"2026-12-28T06:00:36.000Z","message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","stopReason":"stop","timestamp":1798437632000i64,"usage":{"input":1000,"output":200,"cacheRead":0}}}),
        ];
        fs::write(
            &sess_file,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let ledger = root.join("pi-usage.jsonl");
        let cache = root.join(cursor_cache_name());
        let cfg = PiConfig {
            enabled: true,
            agent_dir: Some(agent_dir),
            extra_session_dirs: vec![fc_sess_dir],
            auto_discover_flow_coding: false,
        };
        let mut collector = PiCollector::new(cfg.clone(), ledger.clone(), "127.0.0.1:3425".into())
            .with_cursor_cache(cache.clone());
        let now = DateTime::parse_from_rfc3339("2026-12-28T06:00:40Z")
            .unwrap()
            .with_timezone(&Utc);
        let u1 = collector.poll_at(now);
        assert!(u1.ledger_updated);

        let read_rows = || -> Vec<Value> {
            fs::read_to_string(&ledger)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        };
        let rows = read_rows();
        assert_eq!(rows.len(), 5, "Magpie 网关记录应被跳过，其余 5 条直连入账");
        assert_eq!(rows[0]["ttft_ms"], 1200.0);
        assert_eq!(rows[0]["ttft_exact"], true);
        assert_eq!(rows[1]["ttft_ms"], 0.0);
        assert!(rows[1].get("ttft_exact").is_none());
        assert_eq!(rows[2]["ttft_ms"], 1000.0);
        assert_eq!(rows[2]["ttft_exact"], true);
        assert_eq!(rows[3]["ttft_ms"], 0.0);
        assert!(rows[3].get("ttft_exact").is_none());
        assert_eq!(rows[4]["ttft_ms"], 0.0);
        assert!(rows[4].get("ttft_exact").is_none());

        // 重启后下一轮追加滞后的 flow_ttft，验证跨 poll 原子回填
        let mut f = OpenOptions::new().append(true).open(&sess_file).unwrap();
        writeln!(
            f,
            "{}",
            json!({"type":"custom","id":"c_backfill","customType":"flow_ttft","timestamp":"2026-12-28T06:00:41.000Z","data":{"responseId":"resp-bf","msgTimestamp":1798437625000i64,"ttftMs":1500,"durationMs":5000}})
        )
        .unwrap();
        let mut collector2 =
            PiCollector::new(cfg, ledger.clone(), "127.0.0.1:3425".into()).with_cursor_cache(cache);
        let now2 = DateTime::parse_from_rfc3339("2026-12-28T06:00:45Z")
            .unwrap()
            .with_timezone(&Utc);
        let u2 = collector2.poll_at(now2);
        assert!(
            u2.ledger_updated,
            "滞后 flow_ttft 原子回填应标记 ledger_updated"
        );

        let rows_after = read_rows();
        assert_eq!(rows_after.len(), 5);
        assert_eq!(rows_after[3]["ttft_ms"], 1500.0);
        assert_eq!(rows_after[3]["ttft_exact"], true);
        assert!(rows_after[4].get("ttft_exact").is_none());

        // 送入 UsageLedger 核对精确 TTFT 样本计数与纯生成 TPS（扣除 TTFT）
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let mut usage_ledger = crate::usage::UsageLedger::spanning(
            day - chrono::Duration::days(1),
            day + chrono::Duration::days(1),
        );
        for line in fs::read_to_string(&ledger).unwrap().lines() {
            usage_ledger.ingest(line.as_bytes());
        }
        let snap = usage_ledger.snapshot("127.0.0.1:3425", "ready", None);
        assert_eq!(snap.daily.ttft_samples, 3);
        assert_eq!(snap.model_usage.len(), 1);
        assert_eq!(snap.model_usage[0].ttft_samples, 3);
        let mut ttfts = snap.model_usage[0].ttft_ms_samples.clone();
        ttfts.sort_unstable();
        assert_eq!(ttfts, vec![1000, 1200, 1500]);
        // 第 1 条：380 out / (5000 - 1200)ms = 100.0 tps；第 3 条：300 / 3000ms = 100.0；第 4 条：400 / 3500ms = 114.3
        assert!(
            snap.model_usage[0].generation_ms < 23_000.0,
            "generation_ms 应扣除精确 TTFT（3700ms），实际为 {}",
            snap.model_usage[0].generation_ms
        );

        let _ = fs::remove_dir_all(root);
    }
}
