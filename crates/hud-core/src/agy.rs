//! Antigravity（Desktop / CLI）本地只读采集、官方定价与运行态读取。
//! 只读取 `transcript.jsonl` 中的元数据和 Token 计数，不读取或保存聊天正文。

use chrono::{DateTime, Duration as ChronoDuration, Local, Utc};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
#[cfg(feature = "agy-sqlite")]
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime};

pub const AGENT_DESKTOP: &str = "Antigravity Desktop";
pub const AGENT_CLI: &str = "Antigravity CLI";
pub const PROVIDER: &str = "antigravity";
pub const RID_PREFIX: &str = "agy:";

const MAX_DURATION_MS: i64 = 600_000;
const MIN_DURATION_MS: i64 = 1_000;
const RUNNING_STALE_SECS: i64 = 30 * 60;
const ACTIVE_SCAN_WINDOW_SECS: i64 = 10 * 60;
const FULL_SWEEP_INTERVAL_SECS: u64 = 30 * 60;
const FULL_SWEEP_FALLBACK_SECS: u64 = 5 * 60;
const WATCHER_RETRY_INTERVAL_SECS: u64 = 30;
const CURSOR_CACHE_VERSION: u32 = 1;
#[cfg(feature = "agy-sqlite")]
const DB_FULL_SYNC_INTERVAL_SECS: u64 = 5 * 60;
#[cfg(feature = "agy-sqlite")]
const CLI_SOURCE_TAG: &str = "CORTEX_TRAJECTORY_SOURCE_CLI";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgyConfig {
    pub enabled: bool,
    pub desktop_dir: Option<PathBuf>,
    pub cli_dir: Option<PathBuf>,
}

impl AgyConfig {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn resolve(enabled: bool, desktop_dir: &str, cli_dir: &str) -> Self {
        if !enabled {
            return Self::disabled();
        }
        let home = crate::paths::directories_base();
        let desktop = if desktop_dir.trim().is_empty() {
            home.join(".gemini").join("antigravity")
        } else {
            PathBuf::from(desktop_dir.trim())
        };
        let cli = if cli_dir.trim().is_empty() {
            home.join(".gemini").join("antigravity-cli")
        } else {
            PathBuf::from(cli_dir.trim())
        };
        Self {
            enabled: true,
            desktop_dir: Some(desktop),
            cli_dir: Some(cli),
        }
    }

    pub fn has_sources(&self) -> bool {
        self.enabled && (self.desktop_dir.is_some() || self.cli_dir.is_some())
    }
}

/// 每百万 Token 的美元单价。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelRate {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// 展示用的每百万 Token 美元单价；`tiered` 表示超过 200k 上下文存在分档单价。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub tiered: bool,
}

impl ModelRate {
    fn valid(self) -> bool {
        self.input.is_finite()
            && self.output.is_finite()
            && self.cache_read.is_finite()
            && self.input >= 0.0
            && self.output >= 0.0
            && self.cache_read >= 0.0
    }

    fn cost(self, input: u64, output: u64, cache_read: u64) -> f64 {
        (input as f64 * self.input
            + output as f64 * self.output
            + cache_read as f64 * self.cache_read)
            / 1_000_000.0
    }
}

/// AGY 与 Magpie 本地定价表：优先级为自定义价格 / Magpie `settings.json` > Magpie 本地目录缓存 `models.json` > 内置官方表。
#[derive(Clone, Debug, Default)]
pub struct AgyPricing {
    overrides: HashMap<String, ModelRate>,
    catalog: HashMap<String, CatalogRate>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CatalogRate {
    base: ModelRate,
    long_ctx: Option<ModelRate>,
    long_ctx_threshold: u64,
    rank: u8,
}

impl CatalogRate {
    fn rate_for(self, prompt_tokens: u64) -> ModelRate {
        if prompt_tokens > self.long_ctx_threshold {
            self.long_ctx.unwrap_or(self.base)
        } else {
            self.base
        }
    }
}

#[derive(Deserialize)]
struct MagpieCatalogProvider {
    #[serde(default)]
    models: HashMap<String, MagpieCatalogModel>,
}

#[derive(Deserialize)]
struct MagpieCatalogModel {
    #[serde(default)]
    canonical_model_id: Option<String>,
    #[serde(default)]
    cost: Option<MagpieCatalogCost>,
}

#[derive(Deserialize)]
struct MagpieCatalogCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    context_over_200k: Option<MagpieCatalogTierCost>,
    #[serde(default)]
    tiers: Vec<MagpieCatalogTier>,
}

#[derive(Deserialize)]
struct MagpieCatalogTierCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
}

#[derive(Deserialize)]
struct MagpieCatalogTier {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    tier: Option<MagpieCatalogTierSpec>,
}

#[derive(Deserialize)]
struct MagpieCatalogTierSpec {
    #[serde(rename = "type")]
    kind: Option<String>,
    size: Option<u64>,
}

fn catalog_provider_rank(provider: &str, canonical: Option<&str>) -> u8 {
    if let Some(canon) = canonical {
        if let Some((canon_provider, _)) = canon.split_once('/') {
            if canon_provider == provider {
                return 4;
            }
        }
    }
    if matches!(
        provider,
        "anthropic"
            | "openai"
            | "google"
            | "deepseek"
            | "xai"
            | "mistral"
            | "alibaba"
            | "qwen"
            | "moonshotai"
            | "zhipuai"
            | "minimax"
            | "cohere"
            | "perplexity"
            | "groq"
            | "fireworks-ai"
            | "togetherai"
    ) {
        return 3;
    }
    if matches!(
        provider,
        "openrouter"
            | "google-vertex"
            | "google-vertex-anthropic"
            | "amazon-bedrock"
            | "azure"
            | "azure-cognitive-services"
            | "opencode"
    ) {
        return 2;
    }
    1
}

impl AgyPricing {
    pub fn load(magpie_settings: Option<&Path>, custom_prices: Option<&Path>) -> Self {
        Self::load_with_catalog(magpie_settings, custom_prices, None)
    }

    pub fn load_with_catalog(
        magpie_settings: Option<&Path>,
        custom_prices: Option<&Path>,
        magpie_models_cache: Option<&Path>,
    ) -> Self {
        let mut pricing = Self::default();
        if let Some(path) = magpie_models_cache {
            pricing.load_magpie_models_cache(path);
        }
        if let Some(path) = magpie_settings {
            pricing.load_magpie_settings(path);
        }
        if let Some(path) = custom_prices {
            pricing.load_custom_file(path);
        }
        pricing
    }

    fn load_magpie_models_cache(&mut self, path: &Path) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::new(file);
        let Ok(providers) =
            serde_json::from_reader::<_, HashMap<String, MagpieCatalogProvider>>(reader)
        else {
            return;
        };
        for (provider_raw, provider_obj) in providers {
            let provider = provider_raw.trim().to_lowercase();
            if provider.is_empty() {
                continue;
            }
            for (model_raw, model_obj) in provider_obj.models {
                let model_key = model_raw.trim().to_lowercase();
                if model_key.is_empty() || model_key.starts_with('~') {
                    continue;
                }
                let Some(cost) = model_obj.cost else { continue };
                let (Some(input), Some(output)) = (cost.input, cost.output) else {
                    continue;
                };
                let base = ModelRate {
                    input,
                    output,
                    cache_read: cost.cache_read.unwrap_or(0.0),
                };
                if !base.valid() {
                    continue;
                }
                let (long_ctx, long_ctx_threshold) = parse_catalog_long_ctx(&cost, base);
                let canonical = model_obj
                    .canonical_model_id
                    .as_deref()
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty());
                let rank = catalog_provider_rank(&provider, canonical.as_deref());
                let entry = CatalogRate {
                    base,
                    long_ctx,
                    long_ctx_threshold,
                    rank,
                };
                if !model_key.contains('/') {
                    self.insert_catalog_rate(format!("{provider}/{model_key}"), entry);
                }
                self.insert_catalog_rate(model_key.clone(), entry);
                if let Some((_, suffix)) = model_key.split_once('/') {
                    if !suffix.is_empty() {
                        self.insert_catalog_rate(suffix.to_string(), entry);
                    }
                }
                if let Some(canon) = canonical {
                    let canon_rank = if canon
                        .split_once('/')
                        .is_some_and(|(canon_provider, _)| canon_provider == provider)
                    {
                        4
                    } else {
                        rank.min(2)
                    };
                    let canon_entry = CatalogRate {
                        rank: canon_rank,
                        ..entry
                    };
                    self.insert_catalog_rate(canon.clone(), canon_entry);
                    if let Some((_, suffix)) = canon.split_once('/') {
                        if !suffix.is_empty() {
                            self.insert_catalog_rate(suffix.to_string(), canon_entry);
                        }
                    }
                }
            }
        }
    }

    fn insert_catalog_rate(&mut self, key: String, entry: CatalogRate) {
        if key.is_empty() || key.starts_with("model_placeholder") {
            return;
        }
        match self.catalog.get(&key) {
            Some(existing) if existing.rank >= entry.rank => {}
            _ => {
                self.catalog.insert(key, entry);
            }
        }
    }

    fn load_magpie_settings(&mut self, path: &Path) {
        let Ok(bytes) = fs::read(path) else { return };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        if let Some(map) = value.get("modelPrices").and_then(Value::as_object) {
            self.insert_price_map(map);
        }
    }

    fn load_custom_file(&mut self, path: &Path) {
        let Ok(bytes) = fs::read(path) else { return };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        if let Some(map) = value
            .get("modelPrices")
            .and_then(Value::as_object)
            .or_else(|| value.as_object())
        {
            self.insert_price_map(map);
        }
    }

    fn insert_price_map(&mut self, map: &serde_json::Map<String, Value>) {
        for (key, item) in map {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(input) = obj.get("input").and_then(Value::as_f64) else {
                continue;
            };
            let Some(output) = obj.get("output").and_then(Value::as_f64) else {
                continue;
            };
            let cache_read = obj
                .get("cache_read")
                .or_else(|| obj.get("cacheRead"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let rate = ModelRate {
                input,
                output,
                cache_read,
            };
            if !rate.valid() {
                continue;
            }
            let normalized = key.trim().to_lowercase();
            if normalized.is_empty() {
                continue;
            }
            self.overrides.insert(normalized.clone(), rate);
            if let Some((_, suffix)) = normalized.split_once('/') {
                if !suffix.is_empty() {
                    self.overrides.entry(suffix.to_string()).or_insert(rate);
                }
            }
        }
    }

    pub fn rate_for(&self, model: &str, prompt_tokens: u64) -> Option<ModelRate> {
        let raw = model.trim().to_lowercase();
        if raw.is_empty() || raw.starts_with("model_placeholder") {
            return None;
        }
        let (base, _) = split_model_effort(&raw);
        let base_lower = base.to_lowercase();
        for key in [raw.as_str(), base_lower.as_str()] {
            if let Some(rate) = self.overrides.get(key) {
                return Some(*rate);
            }
            if let Some(rate) = self.overrides.get(&format!("{PROVIDER}/{key}")) {
                return Some(*rate);
            }
        }
        for key in [raw.as_str(), base_lower.as_str()] {
            if let Some(entry) = self.catalog.get(key) {
                return Some(entry.rate_for(prompt_tokens));
            }
            if let Some((_, suffix)) = key.split_once('/') {
                if let Some(entry) = self.catalog.get(suffix) {
                    return Some(entry.rate_for(prompt_tokens));
                }
            }
        }
        builtin_rate(&base_lower, prompt_tokens).or_else(|| {
            base_lower
                .split_once('/')
                .and_then(|(_, suffix)| builtin_rate(suffix, prompt_tokens))
        })
    }

    pub fn display_price(&self, model: &str) -> Option<ModelPrice> {
        let base = self.rate_for(model, 0)?;
        let tiered = self
            .rate_for(model, 1_000_000)
            .is_some_and(|long| long != base);
        Some(ModelPrice {
            input: base.input,
            output: base.output,
            cache_read: base.cache_read,
            tiered,
        })
    }

    pub fn prices_for_models<'a>(
        &self,
        models: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<String, ModelPrice> {
        let mut prices = BTreeMap::new();
        for model in models {
            let key = model.trim();
            if key.is_empty() || prices.contains_key(key) {
                continue;
            }
            if let Some(price) = self.display_price(key) {
                prices.insert(key.to_string(), price);
            }
        }
        prices
    }

    pub fn price(&self, model: &str, input: u64, output: u64, cache_read: u64) -> Option<f64> {
        let prompt_tokens = input.saturating_add(cache_read);
        let rate = self.rate_for(model, prompt_tokens)?;
        let cost = rate.cost(input, output, cache_read);
        (cost.is_finite() && cost >= 0.0).then_some(cost)
    }
}

/// 拆分 AGY 模型名尾部的思考强度（如 `gemini-4-neon-high` -> `("gemini-4-neon", "high")`）。
fn parse_catalog_long_ctx(cost: &MagpieCatalogCost, base: ModelRate) -> (Option<ModelRate>, u64) {
    let mut best: Option<(u64, ModelRate)> = None;
    for tier in &cost.tiers {
        let Some(spec) = tier.tier.as_ref() else {
            continue;
        };
        if spec.kind.as_deref() != Some("context") {
            continue;
        }
        let Some(size) = spec.size.filter(|&s| s > 0) else {
            continue;
        };
        let rate = ModelRate {
            input: tier.input.unwrap_or(base.input),
            output: tier.output.unwrap_or(base.output),
            cache_read: tier.cache_read.unwrap_or(base.cache_read),
        };
        if !rate.valid() {
            continue;
        }
        if best.is_none_or(|(best_size, _)| size < best_size) {
            best = Some((size, rate));
        }
    }
    if let Some((size, rate)) = best {
        return (Some(rate), size);
    }
    if let Some(over) = cost.context_over_200k.as_ref() {
        let rate = ModelRate {
            input: over.input.unwrap_or(base.input),
            output: over.output.unwrap_or(base.output),
            cache_read: over.cache_read.unwrap_or(base.cache_read),
        };
        if rate.valid() {
            return (Some(rate), 200_000);
        }
    }
    (None, 200_000)
}

pub fn split_model_effort(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    let lower = trimmed.to_lowercase();
    let supports_suffix = lower.starts_with("gemini-")
        || lower.starts_with("claude-")
        || lower.starts_with("gpt-")
        || lower.starts_with("o3-")
        || lower.starts_with("o4-");
    if supports_suffix {
        for suffix in ["xhigh", "high", "medium", "low", "max"] {
            let tail = format!("-{suffix}");
            if lower.ends_with(&tail) && trimmed.len() > tail.len() {
                let base = &trimmed[..trimmed.len() - tail.len()];
                return (base.to_string(), suffix.to_string());
            }
        }
    }
    (trimmed.to_string(), String::new())
}

/// 官方公开 API 定价表（USD / 1M tokens）。未知模型返回 None（保持未定价）。
fn builtin_rate(model: &str, prompt_tokens: u64) -> Option<ModelRate> {
    let long_ctx = prompt_tokens > 200_000;
    // Gemini 4 系列
    if model.starts_with("gemini-4-carbon") || model == "gemini-pro-orchestrator" {
        return Some(ModelRate {
            input: 4.00,
            output: 20.00,
            cache_read: 0.20,
        });
    }
    if model.starts_with("gemini-4-argon") || model == "gemini-pro-orchestrator-argon" {
        return Some(ModelRate {
            input: 4.00,
            output: 20.00,
            cache_read: 0.10,
        });
    }
    if model.starts_with("gemini-4-neon") || model == "gemini-pro-orchestrator-neon" {
        return Some(ModelRate {
            input: 3.00,
            output: 15.00,
            cache_read: 0.15,
        });
    }
    if model.starts_with("gemini-4-hydrogen") {
        return Some(ModelRate {
            input: 1.50,
            output: 7.50,
            cache_read: 0.075,
        });
    }
    // Gemini 3 系列
    if model.starts_with("gemini-3.8-flash") || model.starts_with("gemini-3.6-flash") {
        return Some(ModelRate {
            input: 0.75,
            output: 3.75,
            cache_read: 0.075,
        });
    }
    if model.starts_with("gemini-3.5-flash-lite") {
        return Some(ModelRate {
            input: 0.30,
            output: 2.50,
            cache_read: 0.03,
        });
    }
    if model.starts_with("gemini-3.1-flash-lite") {
        return Some(ModelRate {
            input: 0.25,
            output: 1.50,
            cache_read: 0.025,
        });
    }
    if model.starts_with("gemini-3.1-pro") || model.starts_with("gemini-3-pro") {
        return Some(if long_ctx {
            ModelRate {
                input: 4.00,
                output: 18.00,
                cache_read: 0.40,
            }
        } else {
            ModelRate {
                input: 2.00,
                output: 12.00,
                cache_read: 0.20,
            }
        });
    }
    if model.starts_with("gemini-3-flash") {
        return Some(ModelRate {
            input: 0.50,
            output: 3.00,
            cache_read: 0.05,
        });
    }
    // Gemini 2.5 系列
    if model.starts_with("gemini-2.5-pro") {
        return Some(if long_ctx {
            ModelRate {
                input: 2.50,
                output: 15.00,
                cache_read: 0.25,
            }
        } else {
            ModelRate {
                input: 1.25,
                output: 10.00,
                cache_read: 0.125,
            }
        });
    }
    if model.starts_with("gemini-2.5-flash-lite") {
        return Some(ModelRate {
            input: 0.10,
            output: 0.40,
            cache_read: 0.01,
        });
    }
    if model.starts_with("gemini-2.5-flash") {
        return Some(ModelRate {
            input: 0.30,
            output: 2.50,
            cache_read: 0.03,
        });
    }
    // Claude 系列（兼容 AGY 路由到 Claude 模型）
    if model.starts_with("claude-opus-4-6") || model.starts_with("claude-opus-4-5") {
        return Some(ModelRate {
            input: 5.00,
            output: 25.00,
            cache_read: 0.50,
        });
    }
    if model.starts_with("claude-opus-4") {
        return Some(ModelRate {
            input: 15.00,
            output: 75.00,
            cache_read: 1.50,
        });
    }
    if model.starts_with("claude-sonnet-4")
        || model.starts_with("claude-3-7-sonnet")
        || model.starts_with("claude-3-5-sonnet")
    {
        return Some(if long_ctx {
            ModelRate {
                input: 6.00,
                output: 22.50,
                cache_read: 0.60,
            }
        } else {
            ModelRate {
                input: 3.00,
                output: 15.00,
                cache_read: 0.30,
            }
        });
    }
    if model.starts_with("claude-haiku-4-5") {
        return Some(ModelRate {
            input: 1.00,
            output: 5.00,
            cache_read: 0.10,
        });
    }
    if model.starts_with("claude-3-5-haiku") {
        return Some(ModelRate {
            input: 0.80,
            output: 4.00,
            cache_read: 0.08,
        });
    }
    None
}

/// 正在运行中的 AGY 会话（来自 `conversation_summaries.db`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyRunningSession {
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
pub struct AgyLiveUpdate {
    pub titles: HashMap<String, String>,
    pub child_labels: HashMap<String, String>,
    pub running: Vec<AgyRunningSession>,
    pub metadata_changed: bool,
    pub ledger_updated: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

fn system_time_to_unix(t: SystemTime) -> Option<(u64, u32)> {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some((d.as_secs(), d.subsec_nanos()))
}

fn unix_to_system_time(secs: u64, nanos: u32) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::new(secs, nanos)
}

#[derive(Default)]
struct DbSnapshot {
    #[cfg(feature = "agy-sqlite")]
    db_stamp: Option<FileStamp>,
    #[cfg(feature = "agy-sqlite")]
    wal_stamp: Option<FileStamp>,
    #[cfg(feature = "agy-sqlite")]
    conn: Option<(PathBuf, Connection)>,
    #[cfg(feature = "agy-sqlite")]
    last_modified_watermark: Option<String>,
    #[cfg(feature = "agy-sqlite")]
    last_full_sync: Option<std::time::Instant>,
    titles: HashMap<String, String>,
    parents: HashMap<String, String>,
    child_labels: HashMap<String, String>,
    recent_cids: HashMap<String, i64>,
    running: Vec<RawRunning>,
}

#[derive(Clone, Debug)]
struct RawRunning {
    conversation_id: String,
    title: String,
    agent_name: String,
    started_at: String,
    started_ms: i64,
    updated_at: String,
    updated_ms: i64,
}

#[cfg(feature = "agy-sqlite")]
impl DbSnapshot {
    fn open_conn(db_path: &Path) -> Option<Connection> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let _ = conn.busy_timeout(Duration::from_millis(200));
        let _ = conn.pragma_update(None, "query_only", true);
        Some(conn)
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_with_conn(
        conn: &Connection,
        is_desktop: bool,
        watermark: Option<&str>,
        titles: &mut HashMap<String, String>,
        parents: &mut HashMap<String, String>,
        child_labels: &mut HashMap<String, String>,
        recent_cids: &mut HashMap<String, i64>,
        running: &mut Vec<RawRunning>,
        max_modified: &mut Option<String>,
    ) -> Result<(), rusqlite::Error> {
        let mut touched_without_parent = Vec::new();
        let mut handle_row = |row: (
            String,
            String,
            String,
            String,
            String,
            i64,
            String,
            String,
            String,
        )| {
            let (cid, title, status, source, parent_id, killed, modified, user_input, agent_name) =
                row;
            if cid.is_empty() {
                return;
            }
            if !modified.is_empty()
                && max_modified
                    .as_deref()
                    .is_none_or(|prev| modified.as_str() > prev)
            {
                *max_modified = Some(modified.clone());
            }
            let title = title.trim().to_string();
            let parent_id = parent_id.trim().to_string();
            let agent_name = agent_name.trim().to_string();
            if !title.is_empty() {
                titles.insert(cid.clone(), title.clone());
            }
            if !parent_id.is_empty() && parent_id != cid {
                parents.insert(cid.clone(), parent_id);
            } else if watermark.is_some() && !parents.contains_key(&cid) {
                touched_without_parent.push(cid.clone());
            }
            if !agent_name.is_empty() {
                child_labels.insert(cid.clone(), agent_name.clone());
            } else if !title.is_empty() {
                child_labels.insert(cid.clone(), title.clone());
            }
            // Desktop DB 会同步 CLI 的摘要行；过滤掉 CLI source 避免双份运行中卡片。
            if is_desktop && source == CLI_SOURCE_TAG {
                return;
            }
            let mod_dt = parse_agy_timestamp(&modified);
            if let Some(dt) = mod_dt {
                recent_cids.insert(cid.clone(), dt.timestamp_millis());
            }
            if status == "CASCADE_RUN_STATUS_RUNNING" && killed == 0 {
                let start_dt = parse_agy_timestamp(&user_input).or(mod_dt);
                if let (Some(mod_dt), Some(start_dt)) = (mod_dt, start_dt) {
                    running.push(RawRunning {
                        conversation_id: cid,
                        title,
                        agent_name,
                        started_at: start_dt.to_rfc3339(),
                        started_ms: start_dt.timestamp_millis(),
                        updated_at: mod_dt.to_rfc3339(),
                        updated_ms: mod_dt.timestamp_millis(),
                    });
                }
            }
        };

        let map_row = |row: &rusqlite::Row<'_>| {
            Ok((
                row.get::<_, String>(0).unwrap_or_default(),
                row.get::<_, String>(1).unwrap_or_default(),
                row.get::<_, String>(2).unwrap_or_default(),
                row.get::<_, String>(3).unwrap_or_default(),
                row.get::<_, String>(4).unwrap_or_default(),
                row.get::<_, i64>(5).unwrap_or(0),
                row.get::<_, String>(6).unwrap_or_default(),
                row.get::<_, String>(7).unwrap_or_default(),
                row.get::<_, String>(8).unwrap_or_default(),
            ))
        };

        if let Some(wm) = watermark {
            let mut stmt = conn.prepare(
                "SELECT conversation_id, title, status, source, parent_conversation_id, \
                 killed, last_modified_time, last_user_input_time, agent_name \
                 FROM conversation_summaries \
                 WHERE last_modified_time >= ?1 OR status = 'CASCADE_RUN_STATUS_RUNNING'",
            )?;
            let rows = stmt.query_map([wm], map_row)?;
            for row in rows.flatten() {
                handle_row(row);
            }
            if !touched_without_parent.is_empty() {
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT parent_id FROM conversation_parents WHERE conversation_id = ?1",
                ) {
                    for cid in touched_without_parent {
                        if let Ok(pid) = stmt.query_row([&cid], |row| row.get::<_, String>(0)) {
                            if !pid.is_empty() && cid != pid {
                                parents.entry(cid).or_insert(pid);
                            }
                        }
                    }
                }
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT conversation_id, title, status, source, parent_conversation_id, \
                 killed, last_modified_time, last_user_input_time, agent_name \
                 FROM conversation_summaries",
            )?;
            let rows = stmt.query_map([], map_row)?;
            for row in rows.flatten() {
                handle_row(row);
            }
            if let Ok(mut stmt) =
                conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
            {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0).unwrap_or_default(),
                        row.get::<_, String>(1).unwrap_or_default(),
                    ))
                }) {
                    for (cid, pid) in rows.flatten() {
                        if !cid.is_empty() && !pid.is_empty() && cid != pid {
                            parents.entry(cid).or_insert(pid);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn refresh(&mut self, db_path: &Path, is_desktop: bool) -> bool {
        let db_stamp = FileStamp::read(db_path);
        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
        let wal_stamp = FileStamp::read(&wal_path);
        if db_stamp.is_none() {
            let changed =
                !self.titles.is_empty() || !self.running.is_empty() || !self.parents.is_empty();
            *self = Self::default();
            return changed;
        }
        if db_stamp == self.db_stamp && wal_stamp == self.wal_stamp {
            return false;
        }

        let db_shrank = self
            .db_stamp
            .zip(db_stamp)
            .is_some_and(|(prev, cur)| cur.len < prev.len);
        let path_changed = self.conn.as_ref().is_some_and(|(p, _)| p != db_path);
        let full_sync_due = self
            .last_full_sync
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(DB_FULL_SYNC_INTERVAL_SECS));

        if db_shrank || path_changed {
            self.conn = None;
        }
        if self.conn.is_none() {
            let Some(conn) = Self::open_conn(db_path) else {
                return false;
            };
            self.conn = Some((db_path.to_path_buf(), conn));
        }

        let want_incremental =
            !db_shrank && !path_changed && !full_sync_due && self.last_modified_watermark.is_some();

        if want_incremental {
            let wm = self.last_modified_watermark.clone();
            let mut running = Vec::new();
            let mut max_modified = wm.clone();
            let res = {
                let (_, conn) = self.conn.as_ref().expect("conn initialized");
                Self::sync_with_conn(
                    conn,
                    is_desktop,
                    wm.as_deref(),
                    &mut self.titles,
                    &mut self.parents,
                    &mut self.child_labels,
                    &mut self.recent_cids,
                    &mut running,
                    &mut max_modified,
                )
            };
            if res.is_ok() {
                self.db_stamp = db_stamp;
                self.wal_stamp = wal_stamp;
                self.running = running;
                self.last_modified_watermark = max_modified;
                return true;
            }
            self.conn = Self::open_conn(db_path).map(|c| (db_path.to_path_buf(), c));
        }

        let mut attempt = 0;
        loop {
            let Some((_, conn)) = self.conn.as_ref() else {
                return false;
            };
            let mut titles = HashMap::new();
            let mut parents = HashMap::new();
            let mut child_labels = HashMap::new();
            let mut recent_cids = HashMap::new();
            let mut running = Vec::new();
            let mut max_modified = None;
            match Self::sync_with_conn(
                conn,
                is_desktop,
                None,
                &mut titles,
                &mut parents,
                &mut child_labels,
                &mut recent_cids,
                &mut running,
                &mut max_modified,
            ) {
                Ok(()) => {
                    self.db_stamp = db_stamp;
                    self.wal_stamp = wal_stamp;
                    self.titles = titles;
                    self.parents = parents;
                    self.child_labels = child_labels;
                    self.recent_cids = recent_cids;
                    self.running = running;
                    self.last_modified_watermark = max_modified;
                    self.last_full_sync = Some(std::time::Instant::now());
                    return true;
                }
                Err(_) if attempt == 0 => {
                    attempt += 1;
                    self.conn = Self::open_conn(db_path).map(|c| (db_path.to_path_buf(), c));
                }
                Err(_) => {
                    self.conn = None;
                    return false;
                }
            }
        }
    }
}

#[cfg(not(feature = "agy-sqlite"))]
impl DbSnapshot {
    fn refresh(&mut self, _db_path: &Path, _is_desktop: bool) -> bool {
        false
    }
}

fn parse_agy_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    // SQLite 中 Go 时间格式形如 `2026-12-07 05:37:39.9823652+00:00`
    let normalized = trimmed.replacen(' ', "T", 1);
    DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn resolve_root(cid: &str, parents: &HashMap<String, String>) -> (String, Option<String>) {
    let mut current = cid;
    let mut depth = 0;
    while let Some(parent) = parents.get(current) {
        if parent.is_empty() || parent == current || depth >= 16 {
            break;
        }
        current = parent.as_str();
        depth += 1;
    }
    if current == cid {
        (cid.to_string(), None)
    } else {
        (current.to_string(), Some(cid.to_string()))
    }
}

/// 单条 PLANNER_RESPONSE 的元数据子集，跳过 content / thinking / tool_calls 正文。
#[derive(Deserialize)]
struct PlannerMeta {
    #[serde(default)]
    step_index: Option<i64>,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

struct ParsedStep {
    kind: String,
    created_at_ms: Option<i64>,
    planner: Option<PlannerRecord>,
}

struct PlannerRecord {
    step_index: i64,
    created_at: String,
    created_at_ms: i64,
    status: String,
    model: String,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct SeenRow<'a> {
    #[serde(borrow, default)]
    rid: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    session: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    subagent: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    effort: Option<Cow<'a, str>>,
    #[serde(default)]
    ttft_exact: Option<bool>,
}

#[derive(Serialize, Deserialize)]
struct PersistedCursorFile {
    version: u32,
    cursors: HashMap<String, PersistedTranscriptCursor>,
}

#[derive(Serialize, Deserialize)]
struct PersistedTranscriptCursor {
    modified_secs: Option<u64>,
    modified_nanos: Option<u32>,
    len: u64,
    offset: u64,
    #[serde(default)]
    last_model: Option<(String, String)>,
    #[serde(default)]
    current_turn: i64,
    #[serde(default)]
    current_turn_start_ms: Option<i64>,
}

#[derive(Default)]
struct TranscriptCursor {
    stamp: FileStamp,
    offset: u64,
    pending: Vec<u8>,
    last_model: Option<(String, String)>,
    current_turn: i64,
    current_turn_start_ms: Option<i64>,
}

struct SourceWatcher {
    watcher: Option<RecommendedWatcher>,
    watched_root: Option<PathBuf>,
    attempted_root: Option<PathBuf>,
    dirty: Arc<Mutex<HashSet<String>>>,
    rescan_needed: Arc<AtomicBool>,
    watcher_broken: Arc<AtomicBool>,
    last_attempt: Option<Instant>,
    last_full_sweep: Option<Instant>,
}

impl Default for SourceWatcher {
    fn default() -> Self {
        Self {
            watcher: None,
            watched_root: None,
            attempted_root: None,
            dirty: Arc::new(Mutex::new(HashSet::new())),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            watcher_broken: Arc::new(AtomicBool::new(false)),
            last_attempt: None,
            last_full_sweep: None,
        }
    }
}

impl SourceWatcher {
    fn prepare(&mut self, source_dir: Option<&Path>) -> (bool, Vec<String>) {
        let brain = source_dir.map(|d| d.join("brain"));
        let exists = brain.as_deref().is_some_and(Path::is_dir);
        if self.watcher_broken.swap(false, Ordering::AcqRel) {
            self.watcher = None;
            self.watched_root = None;
            self.rescan_needed.store(true, Ordering::Release);
        }
        if !exists {
            if self.watcher.is_some() {
                self.watcher = None;
                self.watched_root = None;
                self.rescan_needed.store(true, Ordering::Release);
            }
            if self.attempted_root.is_some() {
                self.attempted_root = None;
                self.last_attempt = None;
            }
        } else if self.attempted_root.as_deref() != brain.as_deref() {
            // 仅在目标路径本身发生变化时重置重试节流，注册失败后保持 30s 退避不打穿。
            self.watcher = None;
            self.watched_root = None;
            self.attempted_root = brain.clone();
            self.last_attempt = None;
        }

        if exists && self.watcher.is_none() {
            let due = self
                .last_attempt
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(WATCHER_RETRY_INTERVAL_SECS));
            if due {
                self.last_attempt = Some(Instant::now());
                if let Some(root) = brain.as_deref() {
                    if let Some(w) = Self::start_for_root(
                        root,
                        Arc::clone(&self.dirty),
                        Arc::clone(&self.rescan_needed),
                        Arc::clone(&self.watcher_broken),
                    ) {
                        self.watcher = Some(w);
                        self.watched_root = Some(root.to_path_buf());
                        // 新挂接或重建监听时补一次全量扫，防止创建期间漏事件。
                        self.rescan_needed.store(true, Ordering::Release);
                    }
                }
            }
        }

        let forced_rescan = self.rescan_needed.swap(false, Ordering::AcqRel);
        let sweep_interval = if self.watcher.is_some() {
            FULL_SWEEP_INTERVAL_SECS
        } else {
            FULL_SWEEP_FALLBACK_SECS
        };
        let do_full_sweep = forced_rescan
            || self
                .last_full_sweep
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(sweep_interval));
        let dirty = self
            .dirty
            .lock()
            .map(|mut g| g.drain().collect())
            .unwrap_or_default();
        (do_full_sweep, dirty)
    }

    fn mark_full_sweep(&mut self) {
        self.last_full_sweep = Some(Instant::now());
    }

    fn start_for_root(
        root: &Path,
        dirty: Arc<Mutex<HashSet<String>>>,
        rescan_needed: Arc<AtomicBool>,
        watcher_broken: Arc<AtomicBool>,
    ) -> Option<RecommendedWatcher> {
        let watch_root = root.to_path_buf();
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<notify::Event>| match res {
                Ok(event) => {
                    if event.need_rescan() {
                        rescan_needed.store(true, Ordering::Release);
                    }
                    for path in event.paths {
                        if let Some(cid) = extract_brain_cid(&watch_root, &path) {
                            if let Ok(mut g) = dirty.lock() {
                                g.insert(cid);
                            }
                        }
                    }
                }
                Err(_) => {
                    rescan_needed.store(true, Ordering::Release);
                    watcher_broken.store(true, Ordering::Release);
                }
            },
            notify::Config::default(),
        )
        .ok()?;
        watcher.watch(root, RecursiveMode::Recursive).ok()?;
        Some(watcher)
    }
}

fn extract_brain_cid(brain_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(brain_root).ok()?;
    let first = rel.components().next()?;
    let cid = first.as_os_str().to_str()?;
    if cid.is_empty() || cid.starts_with('.') {
        return None;
    }
    Some(cid.to_string())
}

/// 增量读取 Desktop / CLI 的 `transcript.jsonl` 和 `conversation_summaries.db`，
/// 将纯元数据事件追加到 `agy_usage_path`（不含聊天正文）。
pub struct AgyCollector {
    config: AgyConfig,
    ledger_path: PathBuf,
    cursor_cache_path: Option<PathBuf>,
    desktop_db: DbSnapshot,
    cli_db: DbSnapshot,
    merged_parents: HashMap<String, String>,
    merged_titles: HashMap<String, String>,
    merged_child_labels: HashMap<String, String>,
    last_running: Vec<AgyRunningSession>,
    desktop_watcher: SourceWatcher,
    cli_watcher: SourceWatcher,
    files: HashMap<PathBuf, TranscriptCursor>,
    seen: HashSet<String>,
    latest_models: HashMap<String, (String, String)>,
    seen_loaded: bool,
    cursors_loaded: bool,
}

impl AgyCollector {
    pub fn new(config: AgyConfig, ledger_path: PathBuf) -> Self {
        Self {
            config,
            ledger_path,
            cursor_cache_path: None,
            desktop_db: DbSnapshot::default(),
            cli_db: DbSnapshot::default(),
            merged_parents: HashMap::new(),
            merged_titles: HashMap::new(),
            merged_child_labels: HashMap::new(),
            last_running: Vec::new(),
            desktop_watcher: SourceWatcher::default(),
            cli_watcher: SourceWatcher::default(),
            files: HashMap::new(),
            seen: HashSet::new(),
            latest_models: HashMap::new(),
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

    fn load_seen(&mut self) -> bool {
        if self.seen_loaded {
            return false;
        }
        self.seen_loaded = true;
        let Ok(file) = File::open(&self.ledger_path) else {
            return false;
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut backfill_ranges: HashMap<String, (i64, i64)> = HashMap::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if let Ok(row) = serde_json::from_str::<SeenRow<'_>>(&line) {
                if let Some(rid) = row.rid.as_deref().filter(|s| !s.is_empty()) {
                    self.seen.insert(rid.to_owned());
                    if row.ttft_exact != Some(true) {
                        if let Some((cid, step_idx)) = parse_agy_rid(rid) {
                            backfill_ranges
                                .entry(cid.to_owned())
                                .and_modify(|(lo, hi)| {
                                    *lo = (*lo).min(step_idx);
                                    *hi = (*hi).max(step_idx);
                                })
                                .or_insert((step_idx, step_idx));
                        }
                    }
                }
                if let (Some(session), Some(model)) = (row.session.as_deref(), row.model.as_deref())
                {
                    let sub = row.subagent.as_deref().unwrap_or("");
                    let cid = if !sub.is_empty() { sub } else { session };
                    let effort = row.effort.as_deref().unwrap_or("");
                    if !cid.is_empty() && !model.is_empty() {
                        self.latest_models
                            .insert(cid.to_owned(), (model.to_owned(), effort.to_owned()));
                    }
                }
            }
            line.clear();
        }
        drop(reader);
        if backfill_ranges.is_empty() {
            return false;
        }
        self.backfill_db_timings(&backfill_ranges)
    }

    fn backfill_db_timings(&self, targets: &HashMap<String, (i64, i64)>) -> bool {
        let mut roots = Vec::new();
        if let Some(dir) = self.config.desktop_dir.as_deref() {
            roots.push(dir);
        }
        if let Some(dir) = self.config.cli_dir.as_deref() {
            roots.push(dir);
        }
        if roots.is_empty() {
            return false;
        }
        let mut timing_map: HashMap<(String, i64), StepTiming> = HashMap::new();
        for (cid, &(min_idx, max_idx)) in targets {
            for root in &roots {
                let db_path = root.join("conversations").join(format!("{cid}.db"));
                if !db_path.is_file() {
                    continue;
                }
                let timings = read_conversation_step_timings(&db_path, min_idx, max_idx);
                if !timings.is_empty() {
                    for (step_idx, timing) in timings {
                        timing_map.insert((cid.clone(), step_idx), timing);
                    }
                    break;
                }
            }
        }
        if timing_map.is_empty() {
            return false;
        }
        let Ok(file) = File::open(&self.ledger_path) else {
            return false;
        };
        let mut reader = BufReader::new(file);
        let mut out_lines = Vec::new();
        let mut line = String::new();
        let mut updated = false;
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Ok(mut val) = serde_json::from_str::<Value>(trimmed) {
                let patch = val.as_object().and_then(|obj| {
                    if obj.get("ttft_exact").and_then(Value::as_bool) == Some(true) {
                        return None;
                    }
                    let rid = obj.get("rid").and_then(Value::as_str)?;
                    let (cid, step_idx) = parse_agy_rid(rid)?;
                    timing_map.get(&(cid.to_owned(), step_idx)).copied()
                });
                if let Some(timing) = patch {
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("ms".into(), json!(round_tenths(timing.duration_ms)));
                        obj.insert("ttft_ms".into(), json!(round_tenths(timing.ttft_ms)));
                        obj.insert("ttft_exact".into(), json!(true));
                        if let Ok(encoded) = serde_json::to_string(&val) {
                            out_lines.push(encoded);
                            updated = true;
                            line.clear();
                            continue;
                        }
                    }
                }
            }
            out_lines.push(trimmed.to_owned());
            line.clear();
        }
        drop(reader);
        if !updated {
            return false;
        }
        let tmp_path = self.ledger_path.with_extension("jsonl.tmp");
        let Ok(mut tmp) = File::create(&tmp_path) else {
            return false;
        };
        for l in &out_lines {
            if writeln!(tmp, "{l}").is_err() {
                let _ = fs::remove_file(&tmp_path);
                return false;
            }
        }
        if tmp.flush().is_err() {
            let _ = fs::remove_file(&tmp_path);
            return false;
        }
        drop(tmp);
        if fs::rename(&tmp_path, &self.ledger_path).is_err() {
            let _ = fs::remove_file(&tmp_path);
            return false;
        }
        true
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
                TranscriptCursor {
                    stamp: FileStamp {
                        modified,
                        len: entry.len,
                    },
                    offset: entry.offset,
                    pending: Vec::new(),
                    last_model: entry.last_model,
                    current_turn: entry.current_turn,
                    current_turn_start_ms: entry.current_turn_start_ms,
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
                PersistedTranscriptCursor {
                    modified_secs,
                    modified_nanos,
                    len: cursor.stamp.len,
                    offset: safe_offset,
                    last_model: cursor.last_model.clone(),
                    current_turn: cursor.current_turn,
                    current_turn_start_ms: cursor.current_turn_start_ms,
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

    pub fn poll(&mut self) -> AgyLiveUpdate {
        self.poll_at(Utc::now())
    }

    pub fn poll_at(&mut self, now: DateTime<Utc>) -> AgyLiveUpdate {
        if !self.config.has_sources() {
            return AgyLiveUpdate::default();
        }
        let backfilled = self.load_seen();
        self.load_cursors();

        let desktop_changed = self.config.desktop_dir.as_deref().is_some_and(|dir| {
            self.desktop_db
                .refresh(&dir.join("conversation_summaries.db"), true)
        });
        let cli_changed = self.config.cli_dir.as_deref().is_some_and(|dir| {
            self.cli_db
                .refresh(&dir.join("conversation_summaries.db"), false)
        });
        let db_changed = desktop_changed || cli_changed;

        let mut maps_changed = false;
        if db_changed {
            let mut next_parents = self.desktop_db.parents.clone();
            for (k, v) in &self.cli_db.parents {
                next_parents.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let mut next_titles = self.cli_db.titles.clone();
            next_titles.extend(self.desktop_db.titles.clone());
            let mut next_child_labels = self.cli_db.child_labels.clone();
            next_child_labels.extend(self.desktop_db.child_labels.clone());
            if next_parents != self.merged_parents
                || next_titles != self.merged_titles
                || next_child_labels != self.merged_child_labels
            {
                self.merged_parents = next_parents;
                self.merged_titles = next_titles;
                self.merged_child_labels = next_child_labels;
                maps_changed = true;
            }
        }

        let (desktop_full_sweep, dirty_desktop) = self
            .desktop_watcher
            .prepare(self.config.desktop_dir.as_deref());
        let (cli_full_sweep, dirty_cli) = self.cli_watcher.prepare(self.config.cli_dir.as_deref());
        let active_cutoff_ms = now.timestamp_millis() - ACTIVE_SCAN_WINDOW_SECS * 1000;

        let mut new_lines = Vec::<String>::new();
        let desktop_active: Option<Vec<String>> = if desktop_full_sweep {
            None
        } else {
            let mut cids = collect_active_cids(&self.desktop_db, active_cutoff_ms);
            if !dirty_desktop.is_empty() {
                let mut seen_cids: HashSet<String> = cids.iter().cloned().collect();
                for cid in dirty_desktop {
                    if seen_cids.insert(cid.clone()) {
                        cids.push(cid);
                    }
                }
            }
            Some(cids)
        };
        let cli_active: Option<Vec<String>> = if cli_full_sweep {
            None
        } else {
            let mut cids = collect_active_cids(&self.cli_db, active_cutoff_ms);
            if !dirty_cli.is_empty() {
                let mut seen_cids: HashSet<String> = cids.iter().cloned().collect();
                for cid in dirty_cli {
                    if seen_cids.insert(cid.clone()) {
                        cids.push(cid);
                    }
                }
            }
            Some(cids)
        };
        let parents = self.merged_parents.clone();
        let mut cursors_changed = false;
        if let Some(root) = self.config.desktop_dir.clone() {
            cursors_changed |= self.scan_brain_dir(
                &root.join("brain"),
                AGENT_DESKTOP,
                &parents,
                desktop_active.as_deref(),
                &mut new_lines,
            );
            if desktop_full_sweep {
                self.desktop_watcher.mark_full_sweep();
            }
        }
        if let Some(root) = self.config.cli_dir.clone() {
            cursors_changed |= self.scan_brain_dir(
                &root.join("brain"),
                AGENT_CLI,
                &parents,
                cli_active.as_deref(),
                &mut new_lines,
            );
            if cli_full_sweep {
                self.cli_watcher.mark_full_sweep();
            }
        }

        let ledger_write_ok = if !new_lines.is_empty() {
            append_lines(&self.ledger_path, &new_lines).is_ok()
        } else {
            true
        };
        let ledger_updated = backfilled || (!new_lines.is_empty() && ledger_write_ok);
        if cursors_changed && ledger_write_ok {
            self.save_cursors();
        }

        let mut running = Vec::new();
        for (raw, agent) in self
            .desktop_db
            .running
            .iter()
            .map(|r| (r, AGENT_DESKTOP))
            .chain(self.cli_db.running.iter().map(|r| (r, AGENT_CLI)))
        {
            let age_secs = (now.timestamp_millis() - raw.updated_ms) / 1000;
            if age_secs > RUNNING_STALE_SECS {
                continue;
            }
            let (root_session_id, subagent_id) =
                resolve_root(&raw.conversation_id, &self.merged_parents);
            let (model, effort) = self
                .latest_models
                .get(&raw.conversation_id)
                .or_else(|| self.latest_models.get(&root_session_id))
                .cloned()
                .unwrap_or_default();
            let title = if !raw.title.is_empty() {
                raw.title.clone()
            } else {
                self.merged_titles
                    .get(&root_session_id)
                    .cloned()
                    .unwrap_or_default()
            };
            let child_label = subagent_id.as_ref().map(|sub_id| {
                if !raw.agent_name.is_empty() {
                    raw.agent_name.clone()
                } else {
                    self.merged_child_labels
                        .get(sub_id)
                        .cloned()
                        .unwrap_or_else(|| raw.title.clone())
                }
            });
            running.push(AgyRunningSession {
                conversation_id: raw.conversation_id.clone(),
                root_session_id,
                subagent_id,
                agent: agent.to_string(),
                title,
                child_label,
                started_at: raw.started_at.clone(),
                started_ms: raw.started_ms,
                updated_at: raw.updated_at.clone(),
                model,
                effort,
            });
        }

        let running_changed = running != self.last_running;
        let metadata_changed = maps_changed || running_changed;
        if running_changed {
            self.last_running = running.clone();
        }
        if !metadata_changed {
            return AgyLiveUpdate {
                titles: HashMap::new(),
                child_labels: HashMap::new(),
                running: Vec::new(),
                metadata_changed: false,
                ledger_updated,
            };
        }

        AgyLiveUpdate {
            titles: self.merged_titles.clone(),
            child_labels: self.merged_child_labels.clone(),
            running,
            metadata_changed: true,
            ledger_updated,
        }
    }

    fn scan_brain_dir(
        &mut self,
        brain_dir: &Path,
        agent: &str,
        parents: &HashMap<String, String>,
        only_cids: Option<&[String]>,
        out: &mut Vec<String>,
    ) -> bool {
        let mut cursors_changed = false;
        let targets: Vec<(String, PathBuf)> = match only_cids {
            Some(cids) => cids
                .iter()
                .filter(|cid| !cid.is_empty())
                .map(|cid| {
                    (
                        cid.clone(),
                        brain_dir
                            .join(cid)
                            .join(".system_generated")
                            .join("logs")
                            .join("transcript.jsonl"),
                    )
                })
                .collect(),
            None => {
                let Ok(entries) = fs::read_dir(brain_dir) else {
                    return false;
                };
                entries
                    .flatten()
                    .filter_map(|entry| {
                        let cid = entry.file_name().to_string_lossy().to_string();
                        if cid.is_empty() {
                            return None;
                        }
                        let path = entry
                            .path()
                            .join(".system_generated")
                            .join("logs")
                            .join("transcript.jsonl");
                        Some((cid, path))
                    })
                    .collect()
            }
        };
        for (cid, path) in targets {
            let Some(stamp) = FileStamp::read(&path) else {
                continue;
            };
            let cursor = self.files.entry(path.clone()).or_default();
            if cursor.stamp == stamp && cursor.offset == stamp.len {
                continue;
            }
            if stamp.len < cursor.offset {
                cursor.offset = 0;
                cursor.pending.clear();
                cursor.current_turn = 0;
                cursor.current_turn_start_ms = None;
            }
            let Ok(mut file) = File::open(&path) else {
                continue;
            };
            if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
                continue;
            }
            let mut chunk = Vec::new();
            if file.read_to_end(&mut chunk).is_err() {
                continue;
            }
            cursor.offset += chunk.len() as u64;
            cursor.stamp = stamp;
            cursors_changed = true;

            let mut steps = Vec::new();
            for segment in chunk.split_inclusive(|b| *b == b'\n') {
                cursor.pending.extend_from_slice(segment);
                if segment.last() == Some(&b'\n') {
                    if let Some(step) = parse_transcript_line(&cursor.pending) {
                        steps.push(step);
                    }
                    cursor.pending.clear();
                }
            }
            if steps.is_empty() {
                continue;
            }
            let file_mtime_ms = stamp
                .modified
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            let (root_session, subagent) = resolve_root(&cid, parents);
            let mut min_unseen_step: Option<i64> = None;
            let mut max_unseen_step: Option<i64> = None;
            for step in &steps {
                if let Some(planner) = &step.planner {
                    let rid = format!("{RID_PREFIX}{cid}:{}", planner.step_index);
                    if !self.seen.contains(&rid) {
                        min_unseen_step = Some(
                            min_unseen_step
                                .map_or(planner.step_index, |v| v.min(planner.step_index)),
                        );
                        max_unseen_step = Some(
                            max_unseen_step
                                .map_or(planner.step_index, |v| v.max(planner.step_index)),
                        );
                    }
                }
            }
            let db_timings = match (min_unseen_step, max_unseen_step, brain_dir.parent()) {
                (Some(lo), Some(hi), Some(root)) => {
                    let db_path = root.join("conversations").join(format!("{cid}.db"));
                    if db_path.is_file() {
                        read_conversation_step_timings(&db_path, lo, hi)
                    } else {
                        HashMap::new()
                    }
                }
                _ => HashMap::new(),
            };

            for (idx, step) in steps.iter().enumerate() {
                if step.kind == "USER_INPUT" {
                    cursor.current_turn += 1;
                    cursor.current_turn_start_ms = step.created_at_ms;
                    continue;
                }
                let Some(planner) = &step.planner else {
                    continue;
                };
                if cursor.current_turn == 0 {
                    cursor.current_turn = 1;
                    cursor.current_turn_start_ms = Some(planner.created_at_ms);
                }
                let (base_model, effort) = split_model_effort(&planner.model);
                if !base_model.is_empty() {
                    cursor.last_model = Some((base_model.clone(), effort.clone()));
                    self.latest_models
                        .insert(cid.clone(), (base_model.clone(), effort.clone()));
                }
                let rid = format!("{RID_PREFIX}{cid}:{}", planner.step_index);
                if !self.seen.insert(rid.clone()) {
                    continue;
                }
                let duration_ms = compute_step_duration(
                    planner.created_at_ms,
                    planner.output_tokens.unwrap_or(0),
                    steps.get(idx + 1),
                    file_mtime_ms,
                );
                let status_code: Option<u16> = match planner.status.as_str() {
                    "DONE" => Some(200),
                    "ERROR" => Some(500),
                    _ => None,
                };
                let mut record = json!({
                    "t": planner.created_at,
                    "session": root_session,
                    "agent": agent,
                    "provider": PROVIDER,
                    "providerAccount": agent,
                    "model": if base_model.is_empty() { planner.model.clone() } else { base_model },
                    "req": planner.model,
                    "effort": effort,
                    "rid": rid,
                    "agy_local": true,
                    "turn": cursor.current_turn,
                });
                let obj = record.as_object_mut().unwrap();
                if let Some(turn_start) = cursor.current_turn_start_ms {
                    obj.insert("turn_start_ms".into(), json!(turn_start));
                }
                if let Some(sub) = &subagent {
                    obj.insert("subagent".into(), json!(sub));
                }
                if let Some(code) = status_code {
                    obj.insert("status".into(), json!(code));
                }
                if let Some(err) = &planner.error {
                    if !err.is_empty() {
                        obj.insert("err".into(), json!(err));
                    }
                }
                if let Some(inp) = planner.input_tokens {
                    obj.insert("in".into(), json!(inp));
                }
                if let Some(out_tok) = planner.output_tokens {
                    obj.insert("out".into(), json!(out_tok));
                }
                if let Some(cache) = planner.cache_read_tokens {
                    obj.insert("cache_read".into(), json!(cache));
                } else {
                    obj.insert("cache_read".into(), json!(0));
                }
                if let Some(timing) = db_timings.get(&planner.step_index) {
                    obj.insert("ms".into(), json!(round_tenths(timing.duration_ms)));
                    obj.insert("ttft_ms".into(), json!(round_tenths(timing.ttft_ms)));
                    obj.insert("ttft_exact".into(), json!(true));
                } else if let Some(ms) = duration_ms {
                    obj.insert("ms".into(), json!(ms));
                    obj.insert("ttft_ms".into(), json!(0.0));
                }
                if let Ok(serialized) = serde_json::to_string(&record) {
                    out.push(serialized);
                }
            }
        }
        cursors_changed
    }
}

/// 收集近期活跃（最近 10 分钟修改或处于 RUNNING）的会话 ID，日常轮询只 stat 这些活跃文件。
fn collect_active_cids(db: &DbSnapshot, active_cutoff_ms: i64) -> Vec<String> {
    let mut set = HashSet::new();
    for r in &db.running {
        set.insert(r.conversation_id.clone());
    }
    for (cid, mod_ms) in &db.recent_cids {
        if *mod_ms >= active_cutoff_ms {
            set.insert(cid.clone());
        }
    }
    set.into_iter().collect()
}

/// 事后估算单步生成耗时：
/// - 若存在后续非 USER_INPUT 步骤，取相邻步骤 `created_at` 差值；
/// - 若为文件末尾最后一步，取 `file_mtime - created_at`；
/// - 若后续是 USER_INPUT（历史对话末尾回复），不扣除用户阅读空闲时间，返回 None。
fn compute_step_duration(
    created_at_ms: i64,
    output_tokens: u64,
    next: Option<&ParsedStep>,
    file_mtime_ms: Option<i64>,
) -> Option<f64> {
    let raw_ms = match next {
        Some(step) if step.kind != "USER_INPUT" => step.created_at_ms? - created_at_ms,
        Some(_) => return None,
        None => file_mtime_ms? - created_at_ms,
    };
    if !(MIN_DURATION_MS..=MAX_DURATION_MS).contains(&raw_ms) {
        return None;
    }
    // 防 1 秒时间量化误差产生极端假高 TPS
    if raw_ms <= 1_500 && output_tokens > 2_000 {
        return None;
    }
    Some(raw_ms as f64)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct StepTiming {
    duration_ms: f64,
    ttft_ms: f64,
}

fn round_tenths(ms: f64) -> f64 {
    (ms * 10.0).round() / 10.0
}

fn parse_agy_rid(rid: &str) -> Option<(&str, i64)> {
    let rest = rid.strip_prefix(RID_PREFIX)?;
    let (cid, idx_str) = rest.rsplit_once(':')?;
    if cid.is_empty() {
        return None;
    }
    let idx = idx_str.parse::<i64>().ok()?;
    Some((cid, idx))
}

#[cfg(feature = "agy-sqlite")]
fn pb_read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0_u64;
    let mut shift = 0_u32;
    while *pos < buf.len() {
        let byte = buf[*pos];
        *pos += 1;
        val |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

#[cfg(feature = "agy-sqlite")]
fn pb_parse_timestamp_ms(buf: &[u8]) -> Option<f64> {
    let mut pos = 0;
    let mut secs: Option<u64> = None;
    let mut nanos: u64 = 0;
    while pos < buf.len() {
        let tag = pb_read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 7;
        match wire {
            0 => {
                let v = pb_read_varint(buf, &mut pos)?;
                match field {
                    1 => secs = Some(v),
                    2 => nanos = v,
                    _ => {}
                }
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > buf.len() {
                    return None;
                }
            }
            2 => {
                let len = pb_read_varint(buf, &mut pos)? as usize;
                pos = pos.checked_add(len)?;
                if pos > buf.len() {
                    return None;
                }
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > buf.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let s = secs?;
    if s == 0 || nanos >= 1_000_000_000 {
        return None;
    }
    Some(s as f64 * 1000.0 + nanos as f64 / 1_000_000.0)
}

#[cfg(feature = "agy-sqlite")]
fn parse_step_metadata_timing(buf: &[u8]) -> Option<StepTiming> {
    let mut pos = 0;
    let mut created_ms: Option<f64> = None;
    let mut stream_ms: Option<f64> = None;
    let mut completed_ms: Option<f64> = None;
    while pos < buf.len() {
        let tag = pb_read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 7;
        match wire {
            0 => {
                pb_read_varint(buf, &mut pos)?;
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > buf.len() {
                    return None;
                }
            }
            2 => {
                let len = pb_read_varint(buf, &mut pos)? as usize;
                let end = pos.checked_add(len)?;
                if end > buf.len() {
                    return None;
                }
                let sub = &buf[pos..end];
                pos = end;
                match field {
                    1 => created_ms = pb_parse_timestamp_ms(sub),
                    6 => stream_ms = pb_parse_timestamp_ms(sub),
                    7 => completed_ms = pb_parse_timestamp_ms(sub),
                    _ => {}
                }
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > buf.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let t1 = created_ms?;
    let t6 = stream_ms?;
    let t7 = completed_ms?;
    let duration_ms = t7 - t1;
    let ttft_ms = t6 - t1;
    if !duration_ms.is_finite()
        || !ttft_ms.is_finite()
        || duration_ms < 1.0
        || duration_ms > MAX_DURATION_MS as f64
        || ttft_ms < 0.0
        || ttft_ms > duration_ms
    {
        return None;
    }
    Some(StepTiming {
        duration_ms,
        ttft_ms,
    })
}

#[cfg(feature = "agy-sqlite")]
fn read_conversation_step_timings(
    conv_db_path: &Path,
    min_idx: i64,
    max_idx: i64,
) -> HashMap<i64, StepTiming> {
    let mut out = HashMap::new();
    let Ok(conn) = Connection::open_with_flags(
        conv_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return out;
    };
    let _ = conn.busy_timeout(Duration::from_millis(100));
    let _ = conn.pragma_update(None, "query_only", true);
    let Ok(mut stmt) = conn.prepare(
        "SELECT idx, metadata FROM steps WHERE step_type = 15 AND idx >= ?1 AND idx <= ?2",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![min_idx, max_idx], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
    }) else {
        return out;
    };
    for row in rows.flatten() {
        let (idx, Some(meta)) = row else { continue };
        if let Some(timing) = parse_step_metadata_timing(&meta) {
            out.insert(idx, timing);
        }
    }
    out
}

#[cfg(not(feature = "agy-sqlite"))]
fn read_conversation_step_timings(
    _conv_db_path: &Path,
    _min_idx: i64,
    _max_idx: i64,
) -> HashMap<i64, StepTiming> {
    HashMap::new()
}

/// 快速解析单行 transcript：
/// - 含 `"PLANNER_RESPONSE"` 的行只反序列化元数据结构体（不留存正文）；
/// - 其余行只从行首 256 字节抽取 `type` 和 `created_at`，避免解析大体积工具输出 JSON。
fn parse_transcript_line(line: &[u8]) -> Option<ParsedStep> {
    let slice = &line[..line.len().min(512)];
    let head = match std::str::from_utf8(slice) {
        Ok(text) => text,
        Err(err) => std::str::from_utf8(&slice[..err.valid_up_to()]).ok()?,
    };
    if head.contains("\"PLANNER_RESPONSE\"") {
        let meta: PlannerMeta = serde_json::from_slice(line).ok()?;
        if meta.kind != "PLANNER_RESPONSE" {
            return None;
        }
        let step_index = meta.step_index?;
        let dt = parse_agy_timestamp(&meta.created_at)?;
        let created_at_ms = dt.timestamp_millis();
        return Some(ParsedStep {
            kind: meta.kind,
            created_at_ms: Some(created_at_ms),
            planner: Some(PlannerRecord {
                step_index,
                created_at: meta.created_at,
                created_at_ms,
                status: meta.status,
                model: meta.model,
                input_tokens: meta.input_tokens,
                cache_read_tokens: meta.cache_read_tokens,
                output_tokens: meta.output_tokens,
                error: meta.error,
            }),
        });
    }
    let kind = extract_json_str(head, "\"type\":\"")?;
    let created_at = extract_json_str(head, "\"created_at\":\"");
    let created_at_ms = created_at
        .as_deref()
        .and_then(parse_agy_timestamp)
        .map(|dt| dt.timestamp_millis());
    Some(ParsedStep {
        kind,
        created_at_ms,
        planner: None,
    })
}

fn extract_json_str(text: &str, needle: &str) -> Option<String> {
    let start = text.find(needle)? + needle.len();
    let rest = &text[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn append_lines(path: &Path, lines: &[String]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    for line in lines {
        writeln!(file, "{line}")?;
    }
    file.flush()
}

/// 当日/单日本地直采记录的费用汇总，用于叠加到 Magpie 网关费用上。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalCostSummary {
    pub total_calls: u64,
    pub total_cost: f64,
    pub total_priced: u64,
    pub total_unpriced: u64,
    pub hourly_calls: [u64; 24],
    pub hourly_cost: [f64; 24],
    pub hourly_priced: [u64; 24],
    pub hourly_unpriced: [u64; 24],
    pub sessions: HashMap<String, LocalScopeCost>,
    pub agents: HashMap<String, LocalScopeCost>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalScopeCost {
    pub calls: u64,
    pub cost: f64,
    pub priced: u64,
    pub unpriced: u64,
    pub hourly_calls: [u64; 24],
    pub hourly_cost: [f64; 24],
    pub hourly_priced: [u64; 24],
    pub hourly_unpriced: [u64; 24],
}

impl LocalScopeCost {
    pub fn record(&mut self, hour: usize, cost: Option<f64>) {
        self.calls += 1;
        if hour < 24 {
            self.hourly_calls[hour] += 1;
        }
        match cost.filter(|c| c.is_finite() && *c >= 0.0) {
            Some(c) => {
                self.cost += c;
                self.priced += 1;
                if hour < 24 {
                    self.hourly_cost[hour] += c;
                    self.hourly_priced[hour] += 1;
                }
            }
            None => {
                self.unpriced += 1;
                if hour < 24 {
                    self.hourly_unpriced[hour] += 1;
                }
            }
        }
    }
}

impl LocalCostSummary {
    pub fn is_empty(&self) -> bool {
        self.total_calls == 0
    }

    pub fn record(&mut self, session: &str, agent: &str, hour: usize, cost: Option<f64>) {
        self.total_calls += 1;
        if hour < 24 {
            self.hourly_calls[hour] += 1;
        }
        match cost.filter(|c| c.is_finite() && *c >= 0.0) {
            Some(c) => {
                self.total_cost += c;
                self.total_priced += 1;
                if hour < 24 {
                    self.hourly_cost[hour] += c;
                    self.hourly_priced[hour] += 1;
                }
            }
            None => {
                self.total_unpriced += 1;
                if hour < 24 {
                    self.hourly_unpriced[hour] += 1;
                }
            }
        }
        if !session.is_empty() {
            self.sessions
                .entry(session.to_string())
                .or_default()
                .record(hour, cost);
        }
        if !agent.is_empty() {
            self.agents
                .entry(agent.to_string())
                .or_default()
                .record(hour, cost);
        }
    }
}

/// 格式化 RUNNING 卡片的当前运行时长。
pub fn running_elapsed_ms(started_ms: i64) -> u64 {
    let now_ms = Local::now().timestamp_millis();
    now_ms.saturating_sub(started_ms).max(0) as u64
}

pub fn format_running_time(started_ms: i64) -> String {
    DateTime::from_timestamp_millis(started_ms)
        .map(|dt| dt.with_timezone(&Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "--:--:--".into())
}

pub fn is_today_or_recent(started_ms: i64) -> bool {
    let cutoff = Utc::now() - ChronoDuration::hours(24);
    started_ms >= cutoff.timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_watcher_retries_when_dir_created_later_and_respects_rescan_flag() {
        let base = std::env::temp_dir().join(format!("hud-source-watcher-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mut sw = SourceWatcher::default();
        // 目录尚未创建时 watcher 为 None，首轮走兜底全量扫。
        let (full1, _) = sw.prepare(Some(&base));
        assert!(full1);
        assert!(sw.watcher.is_none());
        sw.mark_full_sweep();

        // 稍后目录出现，模拟重试窗口已到，应成功挂接 watcher 并触发一次补扫。
        fs::create_dir_all(base.join("brain")).unwrap();
        sw.last_attempt = None;
        let (full2, _) = sw.prepare(Some(&base));
        assert!(full2, "新建目录挂接 watcher 后应立即触发补扫");
        assert!(sw.watcher.is_some());
        sw.mark_full_sweep();

        // 正常稳态下不再触发全扫；一旦收到 rescan_needed（如 watcher 溢出/报错）应立刻触发补扫。
        let (full3, _) = sw.prepare(Some(&base));
        assert!(!full3);
        sw.rescan_needed.store(true, Ordering::Release);
        let (full4, _) = sw.prepare(Some(&base));
        assert!(full4);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn splits_effort_suffix_and_prices_official_gemini_4_models() {
        assert_eq!(
            split_model_effort("gemini-4-neon-high"),
            ("gemini-4-neon".into(), "high".into())
        );
        assert_eq!(
            split_model_effort("gemini-4-hydrogen-tiered-high"),
            ("gemini-4-hydrogen-tiered".into(), "high".into())
        );
        assert_eq!(
            split_model_effort("MODEL_PLACEHOLDER_M525"),
            ("MODEL_PLACEHOLDER_M525".into(), "".into())
        );

        let pricing = AgyPricing::default();
        // 1M input ($3) + 1M output ($15) + 1M cache ($0.15) = $18.15
        let neon = pricing
            .price("gemini-4-neon-high", 1_000_000, 1_000_000, 1_000_000)
            .unwrap();
        assert!((neon - 18.15).abs() < 1e-9);
        let hydro = pricing
            .price("gemini-4-hydrogen-medium", 1_000_000, 0, 0)
            .unwrap();
        assert!((hydro - 1.50).abs() < 1e-9);
        assert_eq!(pricing.price("MODEL_PLACEHOLDER_M525", 1000, 100, 0), None);
    }

    #[test]
    fn magpie_settings_model_prices_override_builtin_rates() {
        let dir = std::env::temp_dir().join(format!("hud-agy-price-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        fs::write(
            &settings,
            r#"{"modelPrices":{"gemini-4-neon":{"input":10.0,"output":20.0,"cache_read":1.0}}}"#,
        )
        .unwrap();
        let pricing = AgyPricing::load(Some(&settings), None);
        let cost = pricing
            .price("gemini-4-neon-high", 1_000_000, 1_000_000, 1_000_000)
            .unwrap();
        assert!((cost - 31.0).abs() < 1e-9);
        assert_eq!(
            pricing.display_price("gemini-4-neon"),
            Some(ModelPrice {
                input: 10.0,
                output: 20.0,
                cache_read: 1.0,
                tiered: false
            })
        );
        assert_eq!(
            pricing.display_price("gemini-3.1-pro"),
            Some(ModelPrice {
                input: 2.0,
                output: 12.0,
                cache_read: 0.2,
                tiered: true
            })
        );
        assert_eq!(pricing.display_price("unknown-custom-model"), None);
        let map =
            pricing.prices_for_models(["gemini-4-neon", "gemini-4-neon", "unknown-custom-model"]);
        assert_eq!(map.len(), 1);
        assert_eq!(map["gemini-4-neon"].input, 10.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn magpie_models_cache_prefers_first_party_and_supports_tiers() {
        let dir = std::env::temp_dir().join(format!("hud-agy-catalog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let catalog = dir.join("models.json");
        let settings = dir.join("settings.json");
        fs::write(
            &catalog,
            r#"{
              "aihubmix": {
                "models": {
                  "claude-fable-5-2": {
                    "canonical_model_id": "anthropic/claude-fable-5-2",
                    "cost": { "input": 8.8, "output": 44.0, "cache_read": 0.22 }
                  },
                  "~claude-fable-latest": {
                    "canonical_model_id": "anthropic/claude-fable-5-2",
                    "cost": { "input": 99.0, "output": 99.0, "cache_read": 9.0 }
                  }
                }
              },
              "anthropic": {
                "models": {
                  "claude-fable-5-2": {
                    "canonical_model_id": "anthropic/claude-fable-5-2",
                    "cost": { "input": 8.0, "output": 40.0, "cache_read": 0.2 }
                  }
                }
              },
              "openai": {
                "models": {
                  "gpt-6.2-sol": {
                    "canonical_model_id": "openai/gpt-6.2-sol",
                    "cost": {
                      "input": 2.0, "output": 10.0, "cache_read": 0.1,
                      "tiers": [{ "input": 4.0, "output": 15.0, "cache_read": 0.2, "tier": { "type": "context", "size": 272000 } }]
                    }
                  }
                }
              }
            }"#,
        )
        .unwrap();
        fs::write(
            &settings,
            r#"{"modelPrices":{"openai/gpt-6.2-sol":{"input":2.5,"output":12.5,"cache_read":0.15}}}"#,
        )
        .unwrap();

        let catalog_only = AgyPricing::load_with_catalog(None, None, Some(&catalog));
        assert_eq!(
            catalog_only.display_price("claude-fable-5-2"),
            Some(ModelPrice {
                input: 8.0,
                output: 40.0,
                cache_read: 0.2,
                tiered: false
            })
        );
        assert_eq!(catalog_only.display_price("~claude-fable-latest"), None);
        assert_eq!(
            catalog_only.display_price("gpt-6.2-sol"),
            Some(ModelPrice {
                input: 2.0,
                output: 10.0,
                cache_read: 0.1,
                tiered: true
            })
        );
        assert_eq!(
            catalog_only.rate_for("gpt-6.2-sol", 300_000),
            Some(ModelRate {
                input: 4.0,
                output: 15.0,
                cache_read: 0.2
            })
        );

        let with_override = AgyPricing::load_with_catalog(Some(&settings), None, Some(&catalog));
        assert_eq!(
            with_override.display_price("gpt-6.2-sol"),
            Some(ModelPrice {
                input: 2.5,
                output: 12.5,
                cache_read: 0.15,
                tiered: false
            })
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "agy-sqlite")]
    #[test]
    fn collector_separates_desktop_and_cli_reads_running_and_computes_posthoc_duration() {
        let dir = std::env::temp_dir().join(format!("hud-agy-collect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let desktop = dir.join("antigravity");
        let cli = dir.join("antigravity-cli");
        let ledger = dir.join("cache").join("agy-usage.jsonl");

        // 创建 Desktop transcript（含工具调用步骤与末尾用户输入）
        let d_log = desktop
            .join("brain")
            .join("sess-d1")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        fs::create_dir_all(d_log.parent().unwrap()).unwrap();
        fs::write(
            &d_log,
            concat!(
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:27:53Z\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":20000,\"cache_read_tokens\":10000,\"output_tokens\":800,\"content\":\"secret\"}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:28:03Z\",\"content\":\"tool output\"}\n",
                "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:28:05Z\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":1000,\"cache_read_tokens\":30000,\"output_tokens\":400}\n",
                "{\"step_index\":4,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:35:00Z\",\"content\":\"later\"}\n"
            ),
        )
        .unwrap();

        // 创建 CLI transcript（含子会话）
        let c_log = cli
            .join("brain")
            .join("child-c1")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        fs::create_dir_all(c_log.parent().unwrap()).unwrap();
        fs::write(
            &c_log,
            "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:29:00Z\",\"model\":\"gemini-4-hydrogen-medium\",\"input_tokens\":5000,\"cache_read_tokens\":0,\"output_tokens\":500}\n",
        )
        .unwrap();

        // 创建 Desktop 与 CLI SQLite DB
        let now = DateTime::parse_from_rfc3339("2026-12-07T05:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let init_db = |db_path: &Path, rows: &[(&str, &str, &str, &str, &str, &str)]| {
            let conn = Connection::open(db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT '',
                    source TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    killed INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL DEFAULT '',
                    last_user_input_time TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT ''
                );",
            )
            .unwrap();
            for r in rows {
                conn.execute(
                    "INSERT INTO conversation_summaries VALUES (?1,?2,?3,?4,?5,0,?6,?6,'')",
                    rusqlite::params![r.0, r.1, r.2, r.3, r.4, r.5],
                )
                .unwrap();
            }
        };
        init_db(
            &desktop.join("conversation_summaries.db"),
            &[
                (
                    "sess-d1",
                    "Desktop Task",
                    "CASCADE_RUN_STATUS_RUNNING",
                    "",
                    "",
                    "2026-12-07 05:29:50+00:00",
                ),
                // Desktop DB 中同步的 CLI 运行态应被跳过，不与 CLI DB 重复
                (
                    "root-c1",
                    "CLI Task",
                    "CASCADE_RUN_STATUS_RUNNING",
                    CLI_SOURCE_TAG,
                    "",
                    "2026-12-07 05:29:55+00:00",
                ),
            ],
        );
        init_db(
            &cli.join("conversation_summaries.db"),
            &[
                (
                    "root-c1",
                    "CLI Task",
                    "CASCADE_RUN_STATUS_RUNNING",
                    "",
                    "",
                    "2026-12-07 05:29:55+00:00",
                ),
                (
                    "child-c1",
                    "Subagent",
                    "CASCADE_RUN_STATUS_IDLE",
                    "",
                    "root-c1",
                    "2026-12-07 05:29:10+00:00",
                ),
            ],
        );

        let mut collector = AgyCollector::new(
            AgyConfig {
                enabled: true,
                desktop_dir: Some(desktop),
                cli_dir: Some(cli),
            },
            ledger.clone(),
        );
        let update = collector.poll_at(now);
        assert!(update.ledger_updated);
        assert_eq!(
            update.titles.get("sess-d1").map(String::as_str),
            Some("Desktop Task")
        );
        assert_eq!(
            update.titles.get("root-c1").map(String::as_str),
            Some("CLI Task")
        );
        // 应恰好有 1 条 Desktop RUNNING + 1 条 CLI RUNNING（不重复）
        assert_eq!(update.running.len(), 2);
        assert!(update.running.iter().any(|r| r.agent == AGENT_DESKTOP
            && r.conversation_id == "sess-d1"
            && r.model == "gemini-4-neon"
            && r.effort == "high"));
        assert!(update
            .running
            .iter()
            .any(|r| r.agent == AGENT_CLI && r.conversation_id == "root-c1"));

        let text = fs::read_to_string(&ledger).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 3);
        // step 1 紧跟 GENERIC (10s 差值)，有 ms=10000；step 3 紧跟 USER_INPUT，不应有 ms；正文不落盘
        assert!(!text.contains("secret"));
        let step1 = rows.iter().find(|r| r["rid"] == "agy:sess-d1:1").unwrap();
        assert_eq!(step1["agent"], AGENT_DESKTOP);
        assert_eq!(step1["model"], "gemini-4-neon");
        assert_eq!(step1["effort"], "high");
        assert_eq!(step1["ms"], 10000.0);
        assert_eq!(step1["turn"], 1);
        assert!(step1.get("turn_start_ms").and_then(Value::as_i64).is_some());
        let step3 = rows.iter().find(|r| r["rid"] == "agy:sess-d1:3").unwrap();
        assert!(step3.get("ms").is_none());
        assert_eq!(step3["turn"], 1);
        let child = rows.iter().find(|r| r["rid"] == "agy:child-c1:1").unwrap();
        assert_eq!(child["agent"], AGENT_CLI);
        assert_eq!(child["session"], "root-c1");
        assert_eq!(child["subagent"], "child-c1");

        // 再次轮询不重复写入
        let second = collector.poll_at(now);
        assert!(!second.ledger_updated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_planner_response_when_multibyte_utf8_crosses_head_slice_boundary() {
        let padding = "中".repeat(220);
        let line = format!(
            "{{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:27:53Z\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":100,\"cache_read_tokens\":50,\"output_tokens\":25,\"content\":\"{padding}\"}}\n"
        );
        let parsed = parse_transcript_line(line.as_bytes()).expect("must handle utf-8 boundary");
        let planner = parsed.planner.expect("must parse planner metadata");
        assert_eq!(planner.step_index, 2);
        assert_eq!(planner.input_tokens, Some(100));
        assert_eq!(planner.cache_read_tokens, Some(50));
        assert_eq!(planner.output_tokens, Some(25));
    }

    #[test]
    fn cursor_persistence_skips_unchanged_transcripts_across_restart() {
        let dir = std::env::temp_dir().join(format!(
            "hud-agy-cursor-persist-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        let desktop = dir.join("antigravity");
        let ledger = dir.join("cache").join("agy-usage.jsonl");
        let cursor_cache = dir.join("cache").join("agy-cursors-v1.json");
        let log_path = desktop
            .join("brain")
            .join("sess-persist")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        fs::write(
            &log_path,
            concat!(
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:27:53Z\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":1000,\"cache_read_tokens\":500,\"output_tokens\":200}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:28:03Z\"}\n"
            ),
        )
        .unwrap();

        let now = DateTime::parse_from_rfc3339("2026-12-07T05:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cfg = AgyConfig {
            enabled: true,
            desktop_dir: Some(desktop.clone()),
            cli_dir: None,
        };

        // 首次采集并写入 cursor 缓存
        let mut c1 =
            AgyCollector::new(cfg.clone(), ledger.clone()).with_cursor_cache(cursor_cache.clone());
        let u1 = c1.poll_at(now);
        assert!(u1.ledger_updated);
        assert!(cursor_cache.exists());

        // 清空 ledger 并用全新 collector 重启：由于 transcript 未变动，cursor 命中跳过扫描，不再重写 step 1
        fs::write(&ledger, "").unwrap();
        let mut c2 =
            AgyCollector::new(cfg.clone(), ledger.clone()).with_cursor_cache(cursor_cache.clone());
        let u2 = c2.poll_at(now);
        assert!(
            !u2.ledger_updated,
            "未变动的历史 transcript 应命中持久化 cursor 跳过重读"
        );
        assert!(fs::read_to_string(&ledger).unwrap().is_empty());

        // 追加新 step 后，仅读取增量部分并延续 turn 计数
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        writeln!(
            f,
            "{{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T05:29:00Z\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":2000,\"cache_read_tokens\":0,\"output_tokens\":300}}"
        )
        .unwrap();
        drop(f);
        let mut c3 = AgyCollector::new(cfg, ledger.clone()).with_cursor_cache(cursor_cache);
        let u3 = c3.poll_at(now);
        assert!(u3.ledger_updated);
        let text = fs::read_to_string(&ledger).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["rid"], "agy:sess-persist:3");
        assert_eq!(rows[0]["turn"], 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "agy-sqlite")]
    #[test]
    fn db_snapshot_reuses_connection_and_syncs_incrementally() {
        let dir = std::env::temp_dir().join(format!(
            "hud-agy-db-inc-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("conversation_summaries.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                killed INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL DEFAULT '',
                last_user_input_time TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT ''
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('c1','Initial Task','CASCADE_RUN_STATUS_RUNNING','','',0,'2026-12-07 05:00:00+00:00','2026-12-07 05:00:00+00:00','')",
            [],
        )
        .unwrap();

        let mut snap = DbSnapshot::default();
        assert!(snap.refresh(&db_path, true));
        assert!(snap.conn.is_some());
        assert_eq!(
            snap.titles.get("c1").map(String::as_str),
            Some("Initial Task")
        );
        assert_eq!(snap.running.len(), 1);
        assert_eq!(
            snap.last_modified_watermark.as_deref(),
            Some("2026-12-07 05:00:00+00:00")
        );
        let first_full_sync = snap.last_full_sync.expect("initial full sync recorded");

        // 更新 c1 为 IDLE，新增 c2 为 RUNNING（同时填充大标题保证文件长度变化触发刷新）
        let long_title = format!("Second Task {}", "x".repeat(4096));
        conn.execute(
            "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', last_modified_time='2026-12-07 05:01:00+00:00' WHERE conversation_id='c1'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('c2',?1,'CASCADE_RUN_STATUS_RUNNING','','c1',0,'2026-12-07 05:02:00+00:00','2026-12-07 05:02:00+00:00','sub-worker')",
            rusqlite::params![long_title],
        )
        .unwrap();
        drop(conn);

        assert!(snap.refresh(&db_path, true));
        // 5 分钟内应走增量路径，不刷新 last_full_sync
        assert_eq!(snap.last_full_sync, Some(first_full_sync));
        assert_eq!(
            snap.titles.get("c1").map(String::as_str),
            Some("Initial Task")
        );
        assert_eq!(
            snap.titles.get("c2").map(String::as_str),
            Some(long_title.as_str())
        );
        assert_eq!(snap.parents.get("c2").map(String::as_str), Some("c1"));
        assert_eq!(snap.running.len(), 1);
        assert_eq!(snap.running[0].conversation_id, "c2");
        assert_eq!(
            snap.last_modified_watermark.as_deref(),
            Some("2026-12-07 05:02:00+00:00")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "agy-sqlite")]
    #[test]
    fn extracts_and_backfills_exact_ttft_and_duration_from_conversation_db() {
        fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut byte = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
        }
        fn encode_ts(field: u64, secs: u64, nanos: u64, out: &mut Vec<u8>) {
            let mut inner = Vec::new();
            encode_varint(1 << 3, &mut inner);
            encode_varint(secs, &mut inner);
            encode_varint(2 << 3, &mut inner);
            encode_varint(nanos, &mut inner);
            encode_varint((field << 3) | 2, out);
            encode_varint(inner.len() as u64, out);
            out.extend_from_slice(&inner);
        }

        let dir =
            std::env::temp_dir().join(format!("magpie-hud-agy-db-ttft-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let conv_dir = dir.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let db_path = conv_dir.join("cid-1.db");

        let mut meta = Vec::new();
        encode_ts(1, 1_796_917_860, 271_000_000, &mut meta);
        encode_ts(6, 1_796_917_865, 393_000_000, &mut meta);
        encode_ts(7, 1_796_917_871, 923_000_000, &mut meta);

        let parsed = parse_step_metadata_timing(&meta).expect("应解析出纳秒级计时");
        assert!((parsed.ttft_ms - 5_122.0).abs() < 0.5);
        assert!((parsed.duration_ms - 11_652.0).abs() < 0.5);

        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, metadata BLOB)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps VALUES (367, 15, ?1)",
            rusqlite::params![meta],
        )
        .unwrap();
        drop(conn);

        let ledger_path = dir.join("agy-usage.jsonl");
        let old_line = json!({
            "t": "2026-12-10T15:51:00Z",
            "session": "cid-1",
            "agent": AGENT_DESKTOP,
            "provider": PROVIDER,
            "model": "gemini-4-neon",
            "effort": "high",
            "rid": "agy:cid-1:367",
            "agy_local": true,
            "status": 200,
            "in": 1000,
            "out": 500,
            "cache_read": 0,
            "ms": 12000.0,
            "ttft_ms": 0.0
        });
        fs::write(&ledger_path, format!("{old_line}\n")).unwrap();

        let cfg = AgyConfig {
            enabled: true,
            desktop_dir: Some(dir.clone()),
            cli_dir: None,
        };
        let mut collector = AgyCollector::new(cfg, ledger_path.clone());
        assert!(collector.load_seen(), "应自动回填旧日志的真实 TTFT");
        let rewritten = fs::read_to_string(&ledger_path).unwrap();
        let val: Value = serde_json::from_str(rewritten.trim()).unwrap();
        assert_eq!(val.get("ttft_exact").and_then(Value::as_bool), Some(true));
        assert!((val.get("ttft_ms").and_then(Value::as_f64).unwrap() - 5_122.0).abs() < 0.5);
        assert!((val.get("ms").and_then(Value::as_f64).unwrap() - 11_652.0).abs() < 0.5);

        let _ = fs::remove_dir_all(&dir);
    }
}
