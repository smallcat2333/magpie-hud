use crate::{agy, agy_quota, codex, details, history, http, live, pi, query, telemetry, usage};
use chrono::Local;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 采集服务功耗档位。服务端默认恒为 Active；桌面端在全部窗口隐藏或完全被遮挡时切入 Background。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerMode {
    Active,
    Background,
}

const AGY_ACTIVE_INTERVAL: Duration = Duration::from_secs(2);
const CONCURRENCY_HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const CONCURRENCY_FAULT_THRESHOLD: u32 = 3;
const TRACE_FAULT_THRESHOLD: u32 = 2;

fn should_report_live_fault(
    had_success: bool,
    consecutive_failures: u32,
    error: &str,
    threshold: u32,
) -> bool {
    if consecutive_failures >= threshold {
        return true;
    }
    !had_success && error != "连接超时"
}
#[cfg(not(test))]
const AGY_BACKGROUND_INTERVAL: Duration = Duration::from_secs(15);
#[cfg(test)]
const AGY_BACKGROUND_INTERVAL: Duration = Duration::from_millis(150);

struct PowerState {
    stop: bool,
    background: bool,
    generation: u64,
}

struct PowerSignal {
    state: Mutex<PowerState>,
    condvar: Condvar,
}

impl PowerSignal {
    fn new() -> Self {
        Self {
            state: Mutex::new(PowerState {
                stop: false,
                background: false,
                generation: 0,
            }),
            condvar: Condvar::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stop
    }

    fn is_background(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .background
    }

    fn mode(&self) -> PowerMode {
        if self.is_background() {
            PowerMode::Background
        } else {
            PowerMode::Active
        }
    }

    fn set_background(&self, background: bool) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.background == background {
            return false;
        }
        guard.background = background;
        guard.generation = guard.generation.wrapping_add(1);
        self.condvar.notify_all();
        true
    }

    fn stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.stop = true;
        guard.generation = guard.generation.wrapping_add(1);
        self.condvar.notify_all();
    }

    /// 阻塞直到退出或恢复为 Active；返回 false 表示服务已停止。
    fn wait_until_active(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.stop && guard.background {
            guard = self.condvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        !guard.stop
    }

    /// 等待指定时长；停止或从 Background 恢复到 Active 时立即提前唤醒。
    /// 返回 false 表示已停止。
    fn sleep_or_wake(&self, wait: Duration) -> bool {
        if wait.is_zero() {
            return !self.is_stopped();
        }
        let deadline = Instant::now() + wait;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let start_gen = guard.generation;
        while !guard.stop {
            if guard.generation != start_gen && !guard.background {
                return true;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            let (next, _) = self
                .condvar
                .wait_timeout(guard, left)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        false
    }
}

enum LogSignal {
    Fs(notify::Result<notify::Event>),
    Wake,
}

#[derive(Default)]
struct AgyQuotaState {
    active_running: bool,
    dirty: bool,
    stop: bool,
    generation: u64,
}

struct AgyQuotaSignal {
    state: Mutex<AgyQuotaState>,
    condvar: Condvar,
}

impl AgyQuotaSignal {
    fn new() -> Self {
        Self {
            state: Mutex::new(AgyQuotaState::default()),
            condvar: Condvar::new(),
        }
    }

    fn set_running(&self, running: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let changed = guard.active_running != running;
        guard.active_running = running;
        if running {
            guard.dirty = true;
        }
        if changed || running {
            guard.generation = guard.generation.wrapping_add(1);
            self.condvar.notify_all();
        }
    }

    fn mark_dirty(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.dirty = true;
        guard.generation = guard.generation.wrapping_add(1);
        self.condvar.notify_all();
    }

    fn notify(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.generation = guard.generation.wrapping_add(1);
        self.condvar.notify_all();
    }

    fn stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.stop = true;
        guard.generation = guard.generation.wrapping_add(1);
        self.condvar.notify_all();
    }

    fn take_work_flags(&self) -> (bool, bool, bool) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.active_running, guard.dirty, guard.stop)
    }

    fn clear_dirty(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.dirty = false;
    }

    /// 阻塞直到出现活跃 Antigravity 会话 / 账本更新 / 停止信号。
    fn wait_for_activity(&self, power: &PowerSignal) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.stop && !power.is_stopped() && !guard.active_running && !guard.dirty {
            guard = self.condvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        !guard.stop && !power.is_stopped()
    }

    /// 冷却等待：遇到停止或切入 Background 时立即提前返回。
    fn sleep_cooldown(&self, power: &PowerSignal, wait: Duration) -> bool {
        if wait.is_zero() {
            return !power.is_stopped();
        }
        let deadline = Instant::now() + wait;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.stop && !power.is_stopped() {
            if power.is_background() {
                return true;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            let (next, _) = self
                .condvar
                .wait_timeout(guard, left)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        false
    }
}

#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub usage_path: PathBuf,
    pub magpie_host: String,
    pub cache_dir: PathBuf,
    pub include_unassociated: bool,
    pub history_scan_bytes: Option<u64>,
    pub agy: agy::AgyConfig,
    pub codex: codex::CodexConfig,
    pub pi: pi::PiConfig,
}

#[derive(Clone, Debug, Default)]
struct Probe {
    available: bool,
    last_success_at: Option<String>,
    error: Option<String>,
}

impl Probe {
    fn succeed(&mut self) {
        self.available = true;
        self.error = None;
        self.last_success_at = Some(chrono::Utc::now().to_rfc3339());
    }

    fn fail(&mut self, error: impl Into<String>) {
        self.available = false;
        self.error = Some(error.into());
    }
}

#[derive(Default)]
struct Health {
    trace: Probe,
    concurrency: Probe,
    quotas: Probe,
    usage: Probe,
    logs: Probe,
}

struct Core {
    usage_path: PathBuf,
    cache_dir: PathBuf,
    agy_usage_path: Option<PathBuf>,
    agy_config: agy::AgyConfig,
    codex_usage_path: Option<PathBuf>,
    codex_config: codex::CodexConfig,
    pi_usage_path: Option<PathBuf>,
    pi_config: pi::PiConfig,
    agy_pricing: agy::AgyPricing,
    magpie_host: String,
    include_unassociated: bool,
    history_scan_bytes: u64,

    reader: Arc<Mutex<crate::reader::LogReader>>,

    base: Arc<usage::RouteSnapshot>,
    ledger_payload_key: u64,
    last_base_ptr: usize,
    cached_model_prices_key: u64,
    cached_model_prices: std::collections::BTreeMap<String, agy::ModelPrice>,
    live: live::LiveState,
    telemetry: telemetry::Telemetry,

    snapshot: Arc<usage::RouteSnapshot>,
    history: query::HistoryCache,
    health: Health,

    channels: crate::health::Health,
    detail_store: Arc<crate::detail_view::DetailStore>,
    quota_refresh: Option<SyncSender<()>>,
    log_wake: Option<Sender<LogSignal>>,
    rev_signal: Arc<(Mutex<u64>, Condvar)>,
}

impl Core {
    fn new(config: &ServiceConfig, rev_signal: Arc<(Mutex<u64>, Condvar)>) -> Self {
        if !config.cache_dir.as_os_str().is_empty() {
            crate::tail::set_day_index_cache_dir(config.cache_dir.clone());
        }
        let mut reader = crate::reader::LogReader::new(Local::now().date_naive());
        reader
            .ledger
            .set_include_unassociated(config.include_unassociated);
        let mut telemetry = telemetry::Telemetry::default();
        let channels = if config.cache_dir.as_os_str().is_empty() {
            telemetry.disable_persistence();
            crate::health::Health::default()
        } else {
            telemetry.bind_cache(config.cache_dir.join("hourly-cost.json"));
            crate::health::Health::with_log(config.cache_dir.join("diagnostics.jsonl"))
        };
        let agy_usage_path = config.agy.has_sources().then(|| {
            if config.cache_dir.as_os_str().is_empty() {
                std::env::temp_dir().join(format!("magpie-hud-agy-{}.jsonl", std::process::id()))
            } else {
                config.cache_dir.join("agy-usage.jsonl")
            }
        });
        let codex_usage_path = config.codex.has_sources().then(|| {
            if config.cache_dir.as_os_str().is_empty() {
                std::env::temp_dir().join(format!("magpie-hud-codex-{}.jsonl", std::process::id()))
            } else {
                config.cache_dir.join("codex-usage.jsonl")
            }
        });
        let pi_usage_path = config.pi.has_sources().then(|| {
            if config.cache_dir.as_os_str().is_empty() {
                std::env::temp_dir().join(format!("magpie-hud-pi-{}.jsonl", std::process::id()))
            } else {
                config.cache_dir.join("pi-usage.jsonl")
            }
        });
        let extra_paths: Vec<PathBuf> = agy_usage_path
            .iter()
            .chain(codex_usage_path.iter())
            .chain(pi_usage_path.iter())
            .cloned()
            .collect();
        let agy_pricing = agy::AgyPricing::load_with_catalog(
            Some(&config.usage_path.with_file_name("settings.json")),
            (!config.cache_dir.as_os_str().is_empty())
                .then(|| config.cache_dir.join("agy-prices.json"))
                .as_deref(),
            (!config.cache_dir.as_os_str().is_empty())
                .then(crate::paths::magpie_models_cache_path)
                .as_deref(),
        );
        let update =
            reader.update_with_extras(&config.usage_path, &extra_paths, &config.magpie_host, None);
        telemetry.local_costs = reader.ledger.local_cost_summary(&agy_pricing);
        telemetry.has_gateway_records = reader.ledger.has_gateway_records();
        let (log_error, missing) = (update.error, update.missing);
        let base = update.base;
        let last_base_ptr = Arc::as_ptr(&base) as usize;
        let mut core = Self {
            usage_path: config.usage_path.clone(),
            cache_dir: config.cache_dir.clone(),
            agy_usage_path,
            agy_config: config.agy.clone(),
            codex_usage_path,
            codex_config: config.codex.clone(),
            pi_usage_path,
            pi_config: config.pi.clone(),
            agy_pricing,
            magpie_host: config.magpie_host.clone(),
            include_unassociated: config.include_unassociated,
            history_scan_bytes: config
                .history_scan_bytes
                .unwrap_or(history::MAX_SCAN_BYTES)
                .clamp(
                    history::MIN_SCAN_BYTES,
                    history::MAX_CONFIGURABLE_SCAN_BYTES,
                ),
            reader: Arc::new(Mutex::new(reader)),
            base: Arc::clone(&base),
            ledger_payload_key: 1,
            last_base_ptr,
            cached_model_prices_key: 0,
            cached_model_prices: std::collections::BTreeMap::new(),
            live: live::LiveState::default(),
            telemetry,
            snapshot: Arc::clone(&base),
            history: query::HistoryCache::default(),
            health: Health::default(),
            channels,
            detail_store: Arc::new(crate::detail_view::DetailStore::default()),
            quota_refresh: None,
            log_wake: None,
            rev_signal,
        };
        core.note_log(log_error, missing);
        core.refresh();
        core
    }

    fn extra_usage_paths(&self) -> Vec<PathBuf> {
        self.agy_usage_path
            .iter()
            .chain(self.codex_usage_path.iter())
            .chain(self.pi_usage_path.iter())
            .cloned()
            .collect()
    }

    fn refresh(&mut self) {
        let base_ptr = Arc::as_ptr(&self.base) as usize;
        if base_ptr != self.last_base_ptr {
            self.last_base_ptr = base_ptr;
            self.ledger_payload_key = self.ledger_payload_key.wrapping_add(1).max(1);
        }
        let mut snapshot = (*self.base).clone();
        if snapshot.date == self.snapshot.date
            && snapshot.daily.requests > self.snapshot.daily.requests
        {
            if let Some(sender) = &self.quota_refresh {
                let _ = sender.try_send(());
            }
        }
        self.live.apply(&mut snapshot);
        self.telemetry.apply(&mut snapshot);
        self.channels.apply(&mut snapshot);
        snapshot.trim_sessions(usage::SNAPSHOT_RECENT_SESSION_CAP);
        if self.cached_model_prices_key != self.ledger_payload_key {
            self.cached_model_prices = self
                .agy_pricing
                .prices_for_models(snapshot.model_usage.iter().map(|m| m.model.as_str()));
            self.cached_model_prices_key = self.ledger_payload_key;
        }
        snapshot.model_prices = self.cached_model_prices.clone();
        snapshot.ledger_payload_key = self.ledger_payload_key;
        snapshot.revision = self.snapshot.revision;
        if snapshot != *self.snapshot {
            snapshot.revision = self.snapshot.revision + 1;
            let next_rev = snapshot.revision;
            self.snapshot = Arc::new(snapshot);
            let (lock, cv) = &*self.rev_signal;
            let mut rev = lock.lock().unwrap_or_else(|e| e.into_inner());
            *rev = next_rev;
            cv.notify_all();
        }
    }

    fn note_log(&mut self, error: Option<String>, missing: bool) -> bool {
        let prev_available = self.health.logs.available;
        let prev_error = self.health.logs.error.clone();
        if error.is_some() {
            self.health.logs.fail("无法读取用量日志");
            self.channels.set(
                crate::health::Source::UsageLog,
                Some("无法读取用量日志".into()),
            );
        } else if missing {
            self.health.logs.fail("用量日志不存在");
            self.channels.set(
                crate::health::Source::UsageLog,
                Some("用量日志不存在".into()),
            );
        } else {
            self.health.logs.succeed();
            self.channels.set(crate::health::Source::UsageLog, None);
        }
        prev_available != self.health.logs.available || prev_error != self.health.logs.error
    }
}

pub struct Service {
    local_cycles: Mutex<crate::local_cycles::History>,
    inner: Mutex<Core>,
    power: Arc<PowerSignal>,
    agy_quota_signal: Arc<AgyQuotaSignal>,
    rev_signal: Arc<(Mutex<u64>, Condvar)>,
    joins: Mutex<Vec<JoinHandle<()>>>,
}

impl Service {
    pub fn start(config: ServiceConfig) -> Arc<Self> {
        let rev_signal = Arc::new((Mutex::new(0u64), Condvar::new()));
        let mut core = Core::new(&config, Arc::clone(&rev_signal));
        if live::gateway_url(&config.magpie_host).is_err() {
            let message = "实时路由地址必须是本机回环 HTTP 地址和端口";
            core.health.trace.fail(message);
            core.health.concurrency.fail(message);
            core.health.quotas.fail(message);
            core.health.usage.fail(message);
        }
        let service = Arc::new(Self {
            local_cycles: Mutex::new(crate::local_cycles::History::load(&config.cache_dir)),
            inner: Mutex::new(core),
            power: Arc::new(PowerSignal::new()),
            agy_quota_signal: Arc::new(AgyQuotaSignal::new()),
            rev_signal,
            joins: Mutex::new(Vec::new()),
        });
        if let Ok(base) = live::gateway_url(&config.magpie_host) {
            service.spawn_collectors(base);
        }
        service.spawn_logs();
        service.spawn_titles();
        service.spawn_agy();
        service.spawn_agy_quota();
        service.spawn_codex();
        service.spawn_pi();
        service
    }

    fn local_cycles(&self) -> std::sync::MutexGuard<'_, crate::local_cycles::History> {
        self.local_cycles.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn power_mode(&self) -> PowerMode {
        self.power.mode()
    }

    /// 切换采集功耗档位。切回 Active 时立即唤醒所有休眠采集线程补刷最新数据。
    pub fn set_power_mode(&self, mode: PowerMode) {
        let background = mode == PowerMode::Background;
        if !self.power.set_background(background) {
            return;
        }
        self.agy_quota_signal.notify();
        if !background {
            let (quota, log) = {
                let mut core = self.lock();
                core.refresh();
                (core.quota_refresh.clone(), core.log_wake.clone())
            };
            if let Some(sender) = quota {
                let _ = sender.try_send(());
            }
            if let Some(sender) = log {
                let _ = sender.send(LogSignal::Wake);
            }
        }
    }

    pub fn snapshot(&self) -> usage::RouteSnapshot {
        (*self.snapshot_arc()).clone()
    }

    pub fn snapshot_arc(&self) -> Arc<usage::RouteSnapshot> {
        Arc::clone(&self.lock().snapshot)
    }

    pub fn snapshot_if_changed(
        &self,
        previous_revision: Option<u64>,
    ) -> Option<Arc<usage::RouteSnapshot>> {
        let snapshot = self.snapshot_arc();
        match previous_revision {
            Some(previous) if previous == snapshot.revision => None,
            _ => Some(snapshot),
        }
    }

    pub fn wait_snapshot_if_changed(
        &self,
        previous_revision: Option<u64>,
        timeout: Duration,
    ) -> Option<Arc<usage::RouteSnapshot>> {
        if let Some(snapshot) = self.snapshot_if_changed(previous_revision) {
            return Some(snapshot);
        }
        let Some(prev) = previous_revision else {
            return Some(self.snapshot_arc());
        };
        let (lock, cv) = &*self.rev_signal;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while *guard == prev && !self.power.is_stopped() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next_guard, waited) = cv
                .wait_timeout(guard, left)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if waited.timed_out() {
                break;
            }
        }
        drop(guard);
        self.snapshot_if_changed(previous_revision)
    }

    pub fn health(&self) -> Value {
        let core = self.lock();
        json!({
            "trace": probe_value(&core.health.trace),
            "concurrency": probe_value(&core.health.concurrency),
            "quotas": probe_value(&core.health.quotas),
            "usage": probe_value(&core.health.usage),
            "logs": probe_value(&core.health.logs),
        })
    }

    pub fn capabilities(&self) -> Value {
        json!({
            "features": { "detailsPaged": true },
            "timezone": crate::paths::local_timezone(),
            "serverNow": chrono::Local::now().to_rfc3339(),
        })
    }

    pub fn query(&self, command: &str, args: Value) -> Result<Value, String> {
        let value = match command {
            "query_date_stats" => {
                let args: DateArgs = parse_args(args)?;
                serde_json::to_value(self.date_stats(&args.date)?)
            }
            "query_recent_days" => {
                let args: RecentDaysArgs = parse_args(args)?;
                serde_json::to_value(
                    self.recent_days(&args.date, args.days.unwrap_or(query::DEFAULT_RECENT_DAYS))?,
                )
            }
            "query_month_usage" => {
                let args: MonthArgs = parse_args(args)?;
                let (path, extra_paths, include) = {
                    let core = self.lock();
                    (
                        core.usage_path.clone(),
                        core.extra_usage_paths(),
                        core.include_unassociated,
                    )
                };
                serde_json::to_value(query::month_usage_with_extras(
                    &path,
                    &extra_paths,
                    &args.month,
                    Local::now().date_naive(),
                    include,
                )?)
            }
            "query_route_history" => {
                let args: HistoryArgs = parse_args(args)?;
                serde_json::to_value(self.route_history(args)?)
            }

            "query_usage_details" | "query_usage_details_overview" => {
                let args: DetailArgs = parse_args(args)?;
                let (path, extra_paths, pricing, host, include, agy, codex, quotas) = {
                    let core = self.lock();
                    let mut quotas = core.telemetry.local_quotas.clone();
                    quotas.extend(core.telemetry.codex_quota.clone());
                    (
                        core.usage_path.clone(),
                        core.extra_usage_paths(),
                        core.agy_pricing.clone(),
                        core.magpie_host.clone(),
                        core.include_unassociated,
                        core.agy_config.has_sources(),
                        core.codex_config.has_sources(),
                        quotas,
                    )
                };
                let cycles = self.local_cycles().snapshot(agy, codex, &quotas);
                let data = details::query_mode_with_extras(
                    &path,
                    &extra_paths,
                    cycles,
                    &pricing,
                    &host,
                    &args.start,
                    &args.end,
                    &args.filters.unwrap_or_default(),
                    include,
                    true,
                )?;
                if command == "query_usage_details" {
                    serde_json::to_value(data)
                } else {
                    let store = self.detail_store();
                    let epoch = store.epoch()?;
                    serde_json::to_value(store.insert_at_epoch(data, epoch)?)
                }
            }
            "query_usage_details_view" => {
                let args: DetailViewArgs = parse_args(args)?;
                serde_json::to_value(self.detail_store().view(args.query)?)
            }
            "query_model_costs" => {
                let args: ModelCostArgs = parse_args(args)?;
                serde_json::to_value(self.model_costs(args)?)
            }
            "query_hourly_costs" => {
                let args: HourlyCostArgs = parse_args(args)?;
                serde_json::to_value(self.hourly_costs(args)?)
            }
            _ => return Err("未知查询".into()),
        };
        value.map_err(|_| "查询结果无法编码".into())
    }

    pub fn stop(&self) {
        self.power.stop();
        self.agy_quota_signal.stop();
        {
            let (lock, cv) = &*self.rev_signal;
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cv.notify_all();
        }
        let (quota, log) = {
            let core = self.lock();
            (core.quota_refresh.clone(), core.log_wake.clone())
        };
        if let Some(sender) = quota {
            let _ = sender.try_send(());
        }
        if let Some(sender) = log {
            let _ = sender.send(LogSignal::Wake);
        }
        let joins =
            std::mem::take(&mut *self.joins.lock().unwrap_or_else(|error| error.into_inner()));
        for join in joins {
            let _ = join.join();
        }
    }

    fn date_stats(&self, date: &str) -> Result<query::DateStatsView, String> {
        let today = Local::now().date_naive();
        let day = query::parse_date(date, today)?;
        let (path, agy_path, pricing, host, include, created, modified, len) = {
            let core = self.lock();
            if day == today && core.snapshot.date == today.to_string() {
                return Ok(query::view_from_snapshot(&core.snapshot, today));
            }
            let (created, modified, len) = usage_file_meta(&core);
            if day < today {
                if let Some(view) =
                    core.history
                        .fresh(day, &core.magpie_host, created, modified, len, today)
                {
                    return Ok(view);
                }
            }
            (
                core.usage_path.clone(),
                core.extra_usage_paths(),
                core.agy_pricing.clone(),
                core.magpie_host.clone(),
                core.include_unassociated,
                created,
                modified,
                len,
            )
        };
        let fetched =
            query::fetch_day_with_extras(&path, &agy_path, &pricing, &host, day, include, true)?;
        let mut core = self.lock();
        let view = query::assemble_day(day, today, &core.snapshot.earliest_date, fetched);
        if day < today {
            core.history
                .store(day, host, created, modified, len, view.clone());
        }
        Ok(view)
    }

    pub fn recent_days(&self, date: &str, days: u32) -> Result<query::RecentDaysView, String> {
        let clamped = days.clamp(1, query::MAX_RECENT_DAYS);
        let today = Local::now().date_naive();
        let end_day = query::parse_date(date, today)?;
        let start_day = end_day - chrono::Duration::days(i64::from(clamped - 1));
        let mut ordered_days = Vec::with_capacity(clamped as usize);
        let mut cursor = start_day;
        loop {
            ordered_days.push(cursor);
            if cursor >= end_day {
                break;
            }
            cursor = cursor.succ_opt().ok_or("日期超出支持范围")?;
        }

        let (
            path,
            agy_path,
            pricing,
            host,
            include,
            created,
            modified,
            len,
            snapshot_is_today,
            mut resolved,
            missing_days,
        ) = {
            let core = self.lock();
            let (created, modified, len) = usage_file_meta(&core);
            let snapshot_is_today = end_day == today && core.snapshot.date == today.to_string();
            if snapshot_is_today && clamped == 1 {
                let today_points = query::day_points(
                    today,
                    &core.snapshot.daily,
                    &core.snapshot.agent_stats,
                    &core.snapshot.model_usage,
                );
                return Ok(query::assemble_recent_days(end_day, &[today_points]));
            }
            if let Some(mut cached_points) = core.history.fresh_recent(
                end_day,
                clamped,
                &core.magpie_host,
                modified,
                len,
                !snapshot_is_today,
            ) {
                if snapshot_is_today {
                    cached_points.push(query::day_points(
                        today,
                        &core.snapshot.daily,
                        &core.snapshot.agent_stats,
                        &core.snapshot.model_usage,
                    ));
                }
                return Ok(query::assemble_recent_days(end_day, &cached_points));
            }

            let mut resolved: Vec<Option<query::DayPoints>> = vec![None; ordered_days.len()];
            let mut missing_days = Vec::new();
            for (idx, &day) in ordered_days.iter().enumerate() {
                if day == today && snapshot_is_today {
                    resolved[idx] = Some(query::day_points(
                        day,
                        &core.snapshot.daily,
                        &core.snapshot.agent_stats,
                        &core.snapshot.model_usage,
                    ));
                } else if day < today {
                    if let Some(view) =
                        core.history
                            .fresh(day, &core.magpie_host, created, modified, len, today)
                    {
                        resolved[idx] = Some(query::day_points(
                            day,
                            &view.daily,
                            &view.agent_stats,
                            &view.model_usage,
                        ));
                    } else {
                        missing_days.push((idx, day));
                    }
                } else {
                    missing_days.push((idx, day));
                }
            }
            (
                core.usage_path.clone(),
                core.extra_usage_paths(),
                core.agy_pricing.clone(),
                core.magpie_host.clone(),
                core.include_unassociated,
                created,
                modified,
                len,
                snapshot_is_today,
                resolved,
                missing_days,
            )
        };

        let mut gateway_online = true;
        let mut fetched_days = Vec::with_capacity(missing_days.len());
        for (idx, day) in missing_days {
            let fetched = query::fetch_day_with_options(
                &path,
                &agy_path,
                &pricing,
                &host,
                day,
                include,
                true,
                query::RECENT_DAYS_GATEWAY_TIMEOUT,
                &mut gateway_online,
            )?;
            let points = query::day_points(
                day,
                &fetched.daily,
                &fetched.agent_stats,
                &fetched.model_usage,
            );
            resolved[idx] = Some(points);
            if day < today {
                fetched_days.push((day, fetched));
            }
        }

        let all_points: Vec<query::DayPoints> = resolved.into_iter().flatten().collect();
        let mut core = self.lock();
        let snapshot_earliest = core.snapshot.earliest_date.clone();
        for (day, fetched) in fetched_days {
            let view = query::assemble_day(day, today, &snapshot_earliest, fetched);
            core.history
                .store(day, host.clone(), created, modified, len, view);
        }
        if snapshot_is_today {
            if all_points.len() > 1 {
                let historical = all_points[..all_points.len() - 1].to_vec();
                core.history
                    .store_recent(end_day, clamped, host, modified, len, false, historical);
            }
        } else if end_day < today {
            core.history.store_recent(
                end_day,
                clamped,
                host,
                modified,
                len,
                true,
                all_points.clone(),
            );
        }
        Ok(query::assemble_recent_days(end_day, &all_points))
    }

    fn route_history(&self, args: HistoryArgs) -> Result<history::RouteHistoryData, String> {
        let subagent = args.subagent.filter(|id| !id.trim().is_empty());
        if args.session.trim().is_empty() {
            return Err("缺少会话身份".into());
        }
        let limit = args
            .limit
            .unwrap_or(history::DEFAULT_LIMIT)
            .clamp(1, history::MAX_LIMIT);
        let (path, extra_paths, pricing, scope, today, scan_budget) = {
            let core = self.lock();
            (
                core.usage_path.clone(),
                core.extra_usage_paths(),
                core.agy_pricing.clone(),
                core.live.history_scope(&args.session, subagent.as_deref()),
                Local::now().date_naive(),
                core.history_scan_bytes,
            )
        };
        history::query_with_extras_and_pricing_budget(
            &path,
            &extra_paths,
            Some(&pricing),
            &args.session,
            subagent.as_deref(),
            limit,
            scope,
            today,
            scan_budget,
        )
    }

    fn model_costs(&self, args: ModelCostArgs) -> Result<details::ModelCostData, String> {
        let today = Local::now().date_naive();
        let day = match args.date.as_deref().filter(|date| !date.is_empty()) {
            Some(date) => query::parse_date(date, today)?,
            None => today,
        };
        let (host, pricing, date, ledger_revision, rows) = {
            let core = self.lock();
            let selected = args
                .session
                .as_deref()
                .filter(|session| !session.is_empty());
            let canonical = selected.map(|session| {
                core.live
                    .aliases
                    .get(session)
                    .cloned()
                    .unwrap_or_else(|| session.to_owned())
            });
            let source = args
                .source_key
                .as_deref()
                .filter(|source| !source.is_empty())
                .map(str::to_owned);
            let use_ledger = day == today && core.snapshot.date == today.to_string();
            let date = if use_ledger {
                core.snapshot.date.clone()
            } else {
                day.to_string()
            };
            let host = core.magpie_host.clone();
            let pricing = core.agy_pricing.clone();
            let aliases = core.live.aliases.clone();
            let reader = use_ledger.then(|| Arc::clone(&core.reader));
            let path = core.usage_path.clone();
            let extra_paths = core.extra_usage_paths();
            let include = core.include_unassociated;
            drop(core);
            let (ledger_revision, rows) = if let Some(reader) = reader {
                let ledger = &reader
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .ledger;
                (
                    ledger.revision,
                    ledger.model_cost_rows(canonical.as_deref(), source.as_deref(), &aliases),
                )
            } else {
                let paths: Vec<&std::path::Path> = std::iter::once(path.as_path())
                    .chain(extra_paths.iter().map(PathBuf::as_path))
                    .collect();
                let mut rows = usage::scan_detail_rows_many(&paths, day, day, include)?;
                if let Some(session) = canonical.as_deref() {
                    rows.retain(|row| row.session == session);
                }
                if let Some(source) = source.as_deref() {
                    rows.retain(|row| crate::harness::matches(source, &row.agent, &row.source_key));
                }
                (0, rows)
            };
            (host, pricing, date, ledger_revision, rows)
        };
        Ok(details::model_costs_with_pricing(
            rows,
            &pricing,
            &host,
            &date,
            ledger_revision,
            true,
        ))
    }

    fn hourly_costs(&self, args: HourlyCostArgs) -> Result<details::HourlyCostData, String> {
        let source_key = args.source_key.trim();
        if source_key.is_empty() {
            return Err("缺少来源筛选身份".into());
        }
        let today = Local::now().date_naive();
        let day = query::parse_date(&args.date, today)?;
        let (path, extra_paths, pricing, host, reader, aliases, current) = {
            let core = self.lock();
            let current = day == today && core.snapshot.date == today.to_string();
            (
                core.usage_path.clone(),
                core.extra_usage_paths(),
                core.agy_pricing.clone(),
                core.magpie_host.clone(),
                Arc::clone(&core.reader),
                core.live.aliases.clone(),
                current,
            )
        };
        let rows = if current {
            reader
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .ledger
                .model_cost_rows(None, Some(source_key), &aliases)
        } else {
            let paths: Vec<&std::path::Path> = std::iter::once(path.as_path())
                .chain(extra_paths.iter().map(PathBuf::as_path))
                .collect();
            usage::scan_detail_rows_many(&paths, day, day, self.include_unassociated())?
                .into_iter()
                .filter(|row| crate::harness::matches(source_key, &row.agent, &row.source_key))
                .collect()
        };
        Ok(details::hourly_costs_with_pricing(
            rows, &pricing, &host, &args.date, true,
        ))
    }

    fn include_unassociated(&self) -> bool {
        self.lock().include_unassociated
    }

    pub fn detail_store(&self) -> Arc<crate::detail_view::DetailStore> {
        Arc::clone(&self.lock().detail_store)
    }

    pub fn clear_detail_cache(&self) -> Result<(), String> {
        self.detail_store().clear()
    }

    fn spawn_collectors(self: &Arc<Self>, base: String) {
        let (quota_sender, quota_receiver) = mpsc::sync_channel(1);
        self.lock().quota_refresh = Some(quota_sender);
        self.spawn(self.trace_loop(base.clone()));
        self.spawn(self.quota_loop(base.clone(), quota_receiver));
        self.spawn(self.usage_loop(base.clone()));
        self.spawn(self.concurrency_loop(base));
    }

    fn spawn_logs(self: &Arc<Self>) {
        let (sender, receiver) = mpsc::channel::<LogSignal>();
        let path = {
            let mut core = self.lock();
            core.log_wake = Some(sender.clone());
            core.usage_path.clone()
        };
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        self.spawn(move || {
            let mut watcher: Option<RecommendedWatcher> = None;
            let mut watch_error: Option<String> = None;
            let mut last_watch_error: Option<String> = None;
            let mut retry_at = Instant::now();
            loop {
                if power.is_stopped() {
                    break;
                }
                if watcher.is_none() && Instant::now() >= retry_at {
                    let fs_sender = sender.clone();
                    match RecommendedWatcher::new(
                        move |res| {
                            let _ = fs_sender.send(LogSignal::Fs(res));
                        },
                        notify::Config::default(),
                    ) {
                        Ok(mut next) => {
                            let parent = path.parent().unwrap_or(std::path::Path::new("."));
                            let ancestor = parent.ancestors().find(|candidate| candidate.is_dir());
                            match ancestor {
                                Some(ancestor) => {
                                    let mode = if ancestor == parent {
                                        RecursiveMode::NonRecursive
                                    } else {
                                        RecursiveMode::Recursive
                                    };
                                    if next.watch(ancestor, mode).is_ok() {
                                        watcher = Some(next);
                                        watch_error = None;
                                    } else {
                                        watch_error = Some("文件监视不可用".into());
                                    }
                                }
                                None => watch_error = Some("文件监视不可用".into()),
                            }
                        }
                        Err(_error) => watch_error = Some("文件监视不可用".into()),
                    }
                    retry_at = Instant::now() + Duration::from_secs(5);
                }
                let wait = if power.is_background() {
                    Duration::from_secs(30)
                } else if watcher.is_some() {
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(1)
                };
                let mut woken = false;
                match receiver.recv_timeout(wait) {
                    Ok(LogSignal::Wake) => {
                        woken = true;
                        while receiver.try_recv().is_ok() {}
                    }
                    Ok(LogSignal::Fs(Ok(event))) => {
                        let relevant = event
                            .paths
                            .iter()
                            .any(|changed| changed == &path || path.starts_with(changed));
                        if relevant {
                            if watcher.is_some() {
                                watch_error = None;
                            }
                            if !power.is_background() {
                                let deadline = Instant::now() + Duration::from_millis(150);
                                while let Some(left) =
                                    deadline.checked_duration_since(Instant::now())
                                {
                                    if power.is_stopped() {
                                        break;
                                    }
                                    match receiver
                                        .recv_timeout(left.min(Duration::from_millis(100)))
                                    {
                                        Ok(LogSignal::Fs(Ok(_))) | Ok(LogSignal::Wake) => {}
                                        Ok(LogSignal::Fs(Err(_error))) => {
                                            watch_error = Some("文件监视不可用".into());
                                            watcher = None;
                                            retry_at = Instant::now() + Duration::from_secs(5);
                                            break;
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                        }
                    }
                    Ok(LogSignal::Fs(Err(_error))) => {
                        watch_error = Some("文件监视不可用".into());
                        watcher = None;
                        retry_at = Instant::now() + Duration::from_secs(5);
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        watch_error = Some("文件监视不可用".into());
                        watcher = None;
                        if !power.sleep_or_wake(Duration::from_secs(1)) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if power.is_stopped() {
                    break;
                }
                if power.is_background() && !woken {
                    continue;
                }
                let watch_changed = watch_error != last_watch_error;
                if watch_changed {
                    last_watch_error = watch_error.clone();
                    let mut core = shared.lock();
                    core.channels
                        .set(crate::health::Source::Watcher, watch_error.clone());
                }
                shared.refresh_log(watch_changed);
            }
            drop(watcher);
        });
    }

    fn refresh_log(&self, force_refresh: bool) {
        let (reader, path, extra_paths, pricing, host, prev_base) = {
            let core = self.lock();
            (
                Arc::clone(&core.reader),
                core.usage_path.clone(),
                core.extra_usage_paths(),
                core.agy_pricing.clone(),
                core.magpie_host.clone(),
                Arc::clone(&core.base),
            )
        };
        let (update, local_costs_update) = {
            let mut guard = reader.lock().unwrap_or_else(|error| error.into_inner());
            let update = guard.update_with_extras(&path, &extra_paths, &host, None);
            let local_costs_update = if Arc::ptr_eq(&prev_base, &update.base) {
                None
            } else {
                Some((
                    guard.ledger.local_cost_summary(&pricing),
                    guard.ledger.has_gateway_records(),
                ))
            };
            (update, local_costs_update)
        };
        let mut core = self.lock();
        let base_changed = !Arc::ptr_eq(&core.base, &update.base);
        if let Some((local_costs, has_gateway)) = local_costs_update {
            core.base = update.base;
            core.telemetry.local_costs = local_costs;
            core.telemetry.has_gateway_records = has_gateway;
        } else if base_changed {
            core.base = update.base;
        }
        let log_changed = core.note_log(update.error, update.missing);
        if base_changed || log_changed || force_refresh {
            core.refresh();
        }
    }

    fn spawn_agy(self: &Arc<Self>) {
        let (agy_config, agy_path, cache_dir) = {
            let core = self.lock();
            (
                core.agy_config.clone(),
                core.agy_usage_path.clone(),
                core.cache_dir.clone(),
            )
        };
        let Some(ledger_path) = agy_path else { return };
        if !agy_config.has_sources() {
            return;
        }
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        let agy_quota_signal = Arc::clone(&self.agy_quota_signal);
        self.spawn(move || {
            let mut collector = agy::AgyCollector::new(agy_config, ledger_path.clone());
            if ledger_path.parent().is_some() && !cache_dir.as_os_str().is_empty() {
                collector = collector.with_cursor_cache(cache_dir.join("agy-cursors-v1.json"));
            }
            while !power.is_stopped() {
                let update = collector.poll();
                let background = power.is_background();
                if update.metadata_changed {
                    let has_running = !update.running.is_empty();
                    let mut core = shared.lock();
                    core.live.agy_names = update.titles;
                    core.live.agy_child_labels = update.child_labels;
                    core.live.agy_running = update.running;
                    if !background {
                        core.refresh();
                    }
                    drop(core);
                    agy_quota_signal.set_running(has_running);
                }
                if update.ledger_updated {
                    agy_quota_signal.mark_dirty();
                    if !background {
                        shared.refresh_log(false);
                    }
                }
                let interval = if power.is_background() {
                    AGY_BACKGROUND_INTERVAL
                } else {
                    AGY_ACTIVE_INTERVAL
                };
                if !power.sleep_or_wake(interval) {
                    break;
                }
            }
        });
    }

    fn spawn_agy_quota(self: &Arc<Self>) {
        let (agy_config, cache_dir) = {
            let core = self.lock();
            (core.agy_config.clone(), core.cache_dir.clone())
        };
        if !agy_config.has_sources() {
            return;
        }
        let cache_path =
            (!cache_dir.as_os_str().is_empty()).then(|| cache_dir.join("agy-quota-v1.json"));
        let mut history =
            crate::quota_history::History::load(&cache_dir, "agy-quota-history-v1.json");
        let mut initial_last_attempt: Option<Instant> = None;
        let mut has_cached_quota = false;
        if let Some(path) = cache_path.as_deref() {
            if let Some(mut cached) = agy_quota::load_cached(path) {
                self.local_cycles().record(&cached.quotas);
                history.update("agy", &mut cached.quotas);
                has_cached_quota = !cached.quotas.is_empty();
                let age_secs =
                    agy_quota::now_unix_secs().saturating_sub(cached.fetched_at_unix_secs);
                if age_secs < agy_quota::BASE_REFRESH_INTERVAL.as_secs() {
                    initial_last_attempt =
                        Instant::now().checked_sub(Duration::from_secs(age_secs));
                }
                let mut core = self.lock();
                if core.telemetry.update_local_quotas(cached.quotas) {
                    core.refresh();
                }
            }
        }
        #[cfg(test)]
        {
            let _ = (initial_last_attempt, has_cached_quota);
        }
        #[cfg(not(test))]
        {
            let shared = self.clone_handle();
            let power = Arc::clone(&self.power);
            let signal = Arc::clone(&self.agy_quota_signal);
            self.spawn(move || {
                let mut last_attempt: Option<Instant> = initial_last_attempt;
                let mut consecutive_failures: u32 = 0;
                let mut not_installed = false;
                let mut attempt_seq: u64 = 0;
                let mut has_any_quota = has_cached_quota;
                let mut startup_probe_done = false;

                while !power.is_stopped() {
                    if power.is_background() {
                        if !power.wait_until_active() {
                            break;
                        }
                        continue;
                    }

                    let (active_running, dirty, stop) = signal.take_work_flags();
                    if stop {
                        break;
                    }
                    let need_initial_probe = if !has_any_quota && !startup_probe_done {
                        let core = shared.lock();
                        core.snapshot.sessions.iter().any(|session| {
                            session
                                .routes
                                .iter()
                                .chain(session.subagents.iter())
                                .any(|card| card.provider.eq_ignore_ascii_case(agy::PROVIDER))
                        })
                    } else {
                        false
                    };
                    if !active_running && !dirty && !need_initial_probe {
                        if !signal.wait_for_activity(&power) {
                            break;
                        }
                        continue;
                    }

                    let required_wait = if not_installed {
                        agy_quota::NOT_INSTALLED_BACKOFF
                    } else {
                        agy_quota::cooldown_for_attempt(consecutive_failures, attempt_seq)
                    };
                    if let Some(prev) = last_attempt {
                        let elapsed = prev.elapsed();
                        if elapsed < required_wait {
                            if !signal.sleep_cooldown(&power, required_wait - elapsed) {
                                break;
                            }
                            continue;
                        }
                    }

                    if power.is_background() || power.is_stopped() {
                        continue;
                    }
                    let (still_running, still_dirty, stopped) = signal.take_work_flags();
                    if stopped {
                        break;
                    }
                    if !still_running && !still_dirty && !need_initial_probe {
                        continue;
                    }

                    signal.clear_dirty();
                    if need_initial_probe {
                        startup_probe_done = true;
                    }
                    last_attempt = Some(Instant::now());
                    attempt_seq = attempt_seq.wrapping_add(1);

                    match agy_quota::fetch_agy_quotas() {
                        Ok(mut quotas) => {
                            consecutive_failures = 0;
                            not_installed = false;
                            has_any_quota = !quotas.is_empty();
                            if let Some(path) = cache_path.as_deref() {
                                agy_quota::save_cached(path, agy_quota::now_unix_secs(), &quotas);
                            }
                            shared.local_cycles().record(&quotas);
                            history.update("agy", &mut quotas);
                            let mut core = shared.lock();
                            if core.telemetry.update_local_quotas(quotas) {
                                core.refresh();
                            }
                        }
                        Err(agy_quota::AgyQuotaError::NotInstalled) => {
                            not_installed = true;
                        }
                        Err(agy_quota::AgyQuotaError::Failed(msg)) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            let mut core = shared.lock();
                            if core.telemetry.mark_local_quotas_error(msg) {
                                core.refresh();
                            }
                        }
                    }
                }
            });
        }
    }

    fn spawn_codex(self: &Arc<Self>) {
        let (codex_config, codex_path, cache_dir) = {
            let core = self.lock();
            (
                core.codex_config.clone(),
                core.codex_usage_path.clone(),
                core.cache_dir.clone(),
            )
        };
        let Some(ledger_path) = codex_path else {
            return;
        };
        if !codex_config.has_sources() {
            return;
        }
        if let Some(quota) = codex::cached_quota(&cache_dir) {
            self.local_cycles().record(&[quota]);
        }
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        self.spawn(move || {
            let mut collector = codex::CodexCollector::new(codex_config, ledger_path.clone());
            if ledger_path.parent().is_some() && !cache_dir.as_os_str().is_empty() {
                collector = collector.with_cursor_cache(cache_dir.join(codex::cursor_cache_name()));
            }
            while !power.is_stopped() {
                let update = collector.poll();
                let background = power.is_background();
                if let Some(quota) = &update.quota {
                    shared.local_cycles().record(std::slice::from_ref(quota));
                }
                if update.metadata_changed {
                    let mut core = shared.lock();
                    core.live.codex_names = update.titles;
                    core.live.codex_child_labels = update.child_labels;
                    core.live.codex_running = update.running;
                    core.telemetry.codex_quota = update.quota;
                    if !background {
                        core.refresh();
                    }
                }
                if update.ledger_updated && !background {
                    shared.refresh_log(false);
                }
                let interval = if power.is_background() {
                    AGY_BACKGROUND_INTERVAL
                } else {
                    AGY_ACTIVE_INTERVAL
                };
                if !power.sleep_or_wake(interval) {
                    break;
                }
            }
        });
    }

    fn spawn_pi(self: &Arc<Self>) {
        let (pi_config, pi_path, cache_dir, magpie_host) = {
            let core = self.lock();
            (
                core.pi_config.clone(),
                core.pi_usage_path.clone(),
                core.cache_dir.clone(),
                core.magpie_host.clone(),
            )
        };
        let Some(ledger_path) = pi_path else {
            return;
        };
        if !pi_config.has_sources() {
            return;
        }
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        self.spawn(move || {
            let mut collector = pi::PiCollector::new(pi_config, ledger_path.clone(), magpie_host);
            if ledger_path.parent().is_some() && !cache_dir.as_os_str().is_empty() {
                collector = collector.with_cursor_cache(cache_dir.join(pi::cursor_cache_name()));
            }
            while !power.is_stopped() {
                let update = collector.poll();
                let background = power.is_background();
                if update.metadata_changed {
                    let mut core = shared.lock();
                    core.live.pi_names = update.titles;
                    core.live.pi_title_aliases = update.title_aliases;
                    core.live.pi_running = update.running;
                    core.live.pi_key_pins = update.key_pins;
                    if !background {
                        core.refresh();
                    }
                }
                if update.ledger_updated && !background {
                    shared.refresh_log(false);
                }
                let interval = if power.is_background() {
                    AGY_BACKGROUND_INTERVAL
                } else {
                    AGY_ACTIVE_INTERVAL
                };
                if !power.sleep_or_wake(interval) {
                    break;
                }
            }
        });
    }

    fn spawn_titles(self: &Arc<Self>) {
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        self.spawn(move || {
            let mut titles = live::Titles::default();
            let mut cli_titles = live::CliTitles::default();
            let mut custom_titles = live::CustomTitles::default();
            let mut child_titles = live::ChildTitles::default();
            let mut names = std::collections::HashMap::new();
            let mut aliases = std::collections::HashMap::new();
            let mut child_labels = std::collections::HashMap::new();
            let mut last_titles = Instant::now() - Duration::from_secs(3);
            let mut last_children = Instant::now() - Duration::from_secs(8);
            while !power.is_stopped() {
                if power.is_background() {
                    if !power.wait_until_active() {
                        break;
                    }
                    last_titles = Instant::now() - Duration::from_secs(3);
                    last_children = Instant::now() - Duration::from_secs(8);
                }
                let title_due = last_titles.elapsed() >= Duration::from_secs(2)
                    || titles.catching_up()
                    || cli_titles.catching_up();
                let child_due = last_children.elapsed() >= Duration::from_secs(8);
                if title_due || child_due {
                    let (wanted, children) = {
                        let core = shared.lock();
                        let wanted = core
                            .snapshot
                            .sessions
                            .iter()
                            .filter(|session| {
                                session.agent != agy::AGENT_DESKTOP
                                    && session.agent != agy::AGENT_CLI
                            })
                            .map(|session| session.id.clone())
                            .collect();
                        let children = live::wanted_children(&core.snapshot);
                        (wanted, children)
                    };
                    if title_due {
                        names = cli_titles.scan(&wanted);
                        names.extend(custom_titles.scan());
                        names.extend(titles.scan(&live::desktop_roots()));
                        aliases = titles.aliases();
                        last_titles = Instant::now();
                    }
                    if child_due {
                        child_labels = child_titles.scan(&children);
                        last_children = Instant::now();
                    }
                    let mut core = shared.lock();
                    let aliases_changed = core.live.aliases != aliases;
                    if core.live.names != names
                        || aliases_changed
                        || core.live.child_labels != child_labels
                    {
                        core.live.names = names.clone();
                        core.live.aliases = aliases.clone();
                        core.live.child_labels = child_labels.clone();
                        if aliases_changed {
                            core.ledger_payload_key =
                                core.ledger_payload_key.wrapping_add(1).max(1);
                        }
                        core.refresh();
                    }
                }
                let pause = if titles.catching_up() || cli_titles.catching_up() {
                    Duration::from_millis(200)
                } else {
                    Duration::from_millis(500)
                };
                if !power.sleep_or_wake(pause) {
                    break;
                }
            }
        });
    }

    fn trace_loop(self: &Arc<Self>, base: String) -> impl FnOnce() + Send + 'static {
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        move || {
            let agent = http::client(Duration::from_secs(30));
            let mut resync = false;
            let mut had_success = false;
            let mut consecutive_failures: u32 = 0;
            while !power.is_stopped() {
                if power.is_background() {
                    resync = true;
                    if !power.wait_until_active() {
                        break;
                    }
                }
                let seq = if resync { 0 } else { shared.lock().live.seq };
                let url = format!(
                    "{base}/v1/magpie/trace?after={seq}{}",
                    if seq > 0 { "&wait=1" } else { "" }
                );
                match http::read_json::<live::TraceUpdate>(&agent, &url, true) {
                    Ok(update) => {
                        resync = false;
                        had_success = true;
                        consecutive_failures = 0;
                        let mut core = shared.lock();
                        core.live.update(update);
                        core.health.trace.succeed();
                        core.channels.set(crate::health::Source::Trace, None);
                        core.refresh();
                    }
                    Err(error) => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        if should_report_live_fault(
                            had_success,
                            consecutive_failures,
                            &error,
                            TRACE_FAULT_THRESHOLD,
                        ) {
                            let mut core = shared.lock();
                            let changed = core.health.trace.available
                                || core.health.trace.error.as_deref() != Some(error.as_str());
                            core.health.trace.fail(error.clone());
                            core.channels.set(crate::health::Source::Trace, Some(error));
                            if changed {
                                core.refresh();
                            }
                        }
                        if !power.sleep_or_wake(Duration::from_secs(2)) {
                            break;
                        }
                    }
                }
            }
        }
    }

    fn quota_loop(
        self: &Arc<Self>,
        base: String,
        quota_receiver: Receiver<()>,
    ) -> impl FnOnce() + Send + 'static {
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        let dir = self.lock().cache_dir.clone();
        move || {
            let mut history =
                crate::quota_history::History::load(&dir, "gateway-quota-history-v1.json");
            let agent = http::client(Duration::from_secs(5));
            while !power.is_stopped() {
                if power.is_background() {
                    if !power.wait_until_active() {
                        break;
                    }
                    while quota_receiver.try_recv().is_ok() {}
                }
                let started = Instant::now();
                let mut quotas = http::read_json::<telemetry::Quotas>(
                    &agent,
                    &format!("{base}/v1/magpie/quotas?kept=1"),
                    true,
                );
                if let Ok(quotas) = &mut quotas {
                    history.update(&base, &mut quotas.data);
                }
                {
                    let mut core = shared.lock();
                    let changed = match quotas {
                        Ok(quotas) => {
                            core.health.quotas.succeed();
                            core.telemetry.update_quotas(quotas.data)
                        }
                        Err(error) => {
                            let changed =
                                core.telemetry.quota_error.as_deref() != Some(error.as_str());
                            core.telemetry.quota_error = Some(error.clone());
                            core.health.quotas.fail(error);
                            changed
                        }
                    };
                    if changed {
                        core.refresh();
                    }
                }
                let wait = Duration::from_secs(60).saturating_sub(started.elapsed());
                match quota_receiver.recv_timeout(wait) {
                    Ok(()) => {
                        if power.is_stopped() {
                            break;
                        }
                        if power.is_background() {
                            continue;
                        }
                        if !power.sleep_or_wake(Duration::from_secs(2)) {
                            break;
                        }
                        while quota_receiver.try_recv().is_ok() {}
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
    }

    fn usage_loop(self: &Arc<Self>, base: String) -> impl FnOnce() + Send + 'static {
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        let host = self.lock().magpie_host.clone();
        move || {
            let agent = http::client(Duration::from_secs(5));
            let mut consecutive_errors: u32 = 0;
            while !power.is_stopped() {
                if power.is_background() && !power.wait_until_active() {
                    break;
                }
                let started = Instant::now();
                let usage = http::read_json::<telemetry::Usage>(
                    &agent,
                    &format!("{base}/v1/magpie/usage?period=today"),
                    true,
                );
                let ok = usage.is_ok();
                {
                    let mut core = shared.lock();
                    let changed = match usage {
                        Ok(usage) => {
                            core.health.usage.succeed();
                            core.telemetry.update_usage(usage, &host)
                        }
                        Err(error) => {
                            let changed =
                                core.telemetry.cost_error.as_deref() != Some(error.as_str());
                            core.telemetry.cost_error = Some(error.clone());
                            core.health.usage.fail(error);
                            changed
                        }
                    };
                    if changed {
                        core.refresh();
                    }
                }
                let base_wait = if ok {
                    consecutive_errors = 0;
                    Duration::from_secs(5)
                } else {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    match consecutive_errors {
                        1 => Duration::from_secs(10),
                        2 => Duration::from_secs(20),
                        3 => Duration::from_secs(40),
                        _ => Duration::from_secs(60),
                    }
                };
                if !power.sleep_or_wake(base_wait.saturating_sub(started.elapsed())) {
                    break;
                }
            }
        }
    }

    fn concurrency_loop(self: &Arc<Self>, base: String) -> impl FnOnce() + Send + 'static {
        let shared = self.clone_handle();
        let power = Arc::clone(&self.power);
        move || {
            let agent = http::client(CONCURRENCY_HTTP_TIMEOUT);
            let mut had_success = false;
            let mut consecutive_failures: u32 = 0;
            while !power.is_stopped() {
                if power.is_background() && !power.wait_until_active() {
                    break;
                }
                let result = http::read_json::<live::Activity>(
                    &agent,
                    &format!("{base}/v1/magpie/concurrency"),
                    true,
                );
                {
                    let mut core = shared.lock();
                    let changed = match result {
                        Ok(activity) => {
                            had_success = true;
                            consecutive_failures = 0;
                            let changed = !core.live.activity.semantically_eq(&activity)
                                || core.live.error.is_some()
                                || !core.health.concurrency.available;
                            core.live.activity = activity;
                            core.live.error = None;
                            core.health.concurrency.succeed();
                            core.channels.set(crate::health::Source::Concurrency, None);
                            changed
                        }
                        Err(error) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            if should_report_live_fault(
                                had_success,
                                consecutive_failures,
                                &error,
                                CONCURRENCY_FAULT_THRESHOLD,
                            ) {
                                let changed = !core.live.activity.active.is_empty()
                                    || core.live.error.as_deref() != Some(error.as_str())
                                    || core.health.concurrency.available;
                                core.live.activity = live::Activity::default();
                                core.live.error = Some(error.clone());
                                core.health.concurrency.fail(error.clone());
                                core.channels
                                    .set(crate::health::Source::Concurrency, Some(error));
                                changed
                            } else {
                                false
                            }
                        }
                    };
                    if changed {
                        core.refresh();
                    }
                }
                if !power.sleep_or_wake(Duration::from_secs(1)) {
                    break;
                }
            }
        }
    }

    fn spawn<F>(&self, work: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.joins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(std::thread::spawn(work));
    }

    fn clone_handle(self: &Arc<Self>) -> Arc<Self> {
        Arc::clone(self)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Core> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    #[cfg(test)]
    fn test_set_channel(&self, source: crate::health::Source, error: Option<&str>) {
        let mut core = self.lock();
        core.channels.set(source, error.map(str::to_owned));
        core.refresh();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

fn probe_value(probe: &Probe) -> Value {
    json!({
        "available": probe.available,
        "lastSuccessAt": probe.last_success_at,
        "error": probe.error,
    })
}

fn usage_file_meta(
    core: &Core,
) -> (
    Option<std::time::SystemTime>,
    Option<std::time::SystemTime>,
    u64,
) {
    let metadata = std::fs::metadata(&core.usage_path).ok();
    let created = metadata.as_ref().and_then(|meta| meta.created().ok());
    let mut modified = metadata.as_ref().and_then(|meta| meta.modified().ok());
    let mut len = metadata.as_ref().map_or(0, std::fs::Metadata::len);
    for extra in core.extra_usage_paths() {
        if let Ok(extra_meta) = std::fs::metadata(&extra) {
            if let Ok(m) = extra_meta.modified() {
                modified = Some(modified.map_or(m, |cur| cur.max(m)));
            }
            len = len.saturating_add(extra_meta.len());
        }
    }
    (created, modified, len)
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|_| "查询参数无效".to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DateArgs {
    date: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecentDaysArgs {
    date: String,
    #[serde(default)]
    days: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MonthArgs {
    month: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HistoryArgs {
    session: String,
    #[serde(default)]
    subagent: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DetailArgs {
    start: String,
    end: String,
    #[serde(default)]
    filters: Option<details::DetailFilters>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DetailViewArgs {
    query: crate::detail_view::ViewRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HourlyCostArgs {
    date: String,
    source_key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelCostArgs {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    source_key: Option<String>,

    #[serde(default)]
    date: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;
    use serde_json::json;

    fn sample_line(session: &str, stamp: &str, route: i64) -> String {
        json!({
            "route_id": route,
            "t": stamp,
            "session": session,
            "providerAccount": "one@example.com",
            "agent": "claude",
            "model": "requested",
            "served": "actual",
            "effort": "high",
            "status": 200,
            "in": 10,
            "out": 4,
            "cache_read": 0,
            "ms": 2000,
            "ttft_ms": 1000
        })
        .to_string()
    }

    fn config(path: PathBuf, include_unassociated: bool) -> ServiceConfig {
        ServiceConfig {
            usage_path: path,
            magpie_host: "example.com:9".into(),
            cache_dir: PathBuf::new(),
            include_unassociated,
            history_scan_bytes: None,
            agy: agy::AgyConfig::disabled(),
            codex: codex::CodexConfig::disabled(),
            pi: pi::PiConfig::disabled(),
        }
    }

    #[test]
    fn unassociated_calls_share_scan_totals_without_a_fake_session() {
        let directory =
            std::env::temp_dir().join(format!("hud-core-service-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.jsonl");
        let stamp = Local::now().to_rfc3339();
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                sample_line("alpha", &stamp, 1),
                sample_line("", &stamp, 2)
            ),
        )
        .unwrap();
        let included = Service::start(config(path.clone(), true));
        let snapshot = included.snapshot();
        assert_eq!(snapshot.daily.requests, 2);
        assert!(snapshot
            .sessions
            .iter()
            .all(|session| !session.id.is_empty()));
        assert_eq!(snapshot.sessions.len(), 1);
        let today = Local::now().date_naive().to_string();
        let stats = included
            .query("query_date_stats", json!({"date": today}))
            .unwrap();
        assert_eq!(stats["daily"]["requests"], 2);
        let card = &snapshot.sessions[0].routes[0];
        assert_eq!(card.model, "actual");
        assert_eq!(card.served.as_deref(), Some("actual"));
        assert!(card.route_groups.is_empty());
        included.stop();

        let excluded = Service::start(config(path, false));
        assert_eq!(excluded.snapshot().daily.requests, 1);
        let health = excluded.health();
        for name in ["trace", "concurrency", "quotas", "usage", "logs"] {
            let probe = &health[name];
            assert!(probe.get("available").is_some(), "{name}");
            assert!(probe.get("lastSuccessAt").is_some(), "{name}");
            assert!(probe.get("error").is_some(), "{name}");
        }
        assert_eq!(health["logs"]["available"], true);
        assert_eq!(health["trace"]["available"], false);
        let error = health["trace"]["error"].as_str().unwrap();
        assert!(error.contains("回环"));
        assert!(!error.contains("example.com"));
        assert!(excluded
            .query("query_date_stats", json!({"date": today, "extra": 1}))
            .is_err());
        assert!(excluded.query("query_unknown", json!({})).is_err());
        excluded.stop();
        excluded.stop();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn missing_log_is_not_a_healthy_collector() {
        let path = std::env::temp_dir().join(format!(
            "hud-core-missing-{}-{}.jsonl",
            std::process::id(),
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let service = Service::start(config(path, false));
        let logs = service.health()["logs"].clone();
        assert_eq!(logs["available"], false);
        assert_eq!(logs["error"], "用量日志不存在");
        assert!(logs["lastSuccessAt"].is_null());
        service.stop();
    }

    #[test]
    fn channel_faults_recover_independently_in_the_snapshot() {
        let path = std::env::temp_dir().join(format!(
            "hud-core-channels-{}-{}.jsonl",
            std::process::id(),
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "").unwrap();
        let service = Service::start(config(path.clone(), false));
        service.test_set_channel(crate::health::Source::Trace, Some("trace down"));
        service.test_set_channel(crate::health::Source::Concurrency, Some("concurrency down"));
        let failed = service.snapshot_arc();
        assert_eq!(failed.state, "warning");
        let error = failed.error.as_deref().unwrap();
        assert!(error.contains("路由轨迹"), "{error}");
        assert!(error.contains("活跃请求"), "{error}");
        let failed_revision = failed.revision;

        service.test_set_channel(crate::health::Source::Trace, None);
        let recovered = service.snapshot_arc();
        assert!(recovered.revision > failed_revision, "故障变化应发布新快照");
        let error = recovered.error.as_deref().unwrap();
        assert!(!error.contains("路由轨迹"), "trace 恢复后不应再报：{error}");
        assert!(
            error.contains("活跃请求"),
            "并发故障不能被 trace 恢复清掉：{error}"
        );
        service.test_set_channel(crate::health::Source::Concurrency, None);
        let clear = service.snapshot_arc();
        assert!(clear.error.is_none(), "全部恢复后快照不再带故障");

        assert!(service.snapshot_if_changed(Some(clear.revision)).is_none());
        let again = service.snapshot_if_changed(None).unwrap();
        assert!(Arc::ptr_eq(&clear, &again));
        service.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn transient_live_faults_are_debounced_while_startup_refusal_reports_immediately() {
        assert!(should_report_live_fault(
            false,
            1,
            "连接被拒绝",
            CONCURRENCY_FAULT_THRESHOLD
        ));
        assert!(should_report_live_fault(
            false,
            1,
            "实时路由地址必须是本机回环 HTTP 地址和端口",
            TRACE_FAULT_THRESHOLD
        ));
        assert!(!should_report_live_fault(
            false,
            1,
            "连接超时",
            CONCURRENCY_FAULT_THRESHOLD
        ));
        assert!(!should_report_live_fault(
            true,
            1,
            "连接超时",
            CONCURRENCY_FAULT_THRESHOLD
        ));
        assert!(!should_report_live_fault(
            true,
            2,
            "连接中断",
            CONCURRENCY_FAULT_THRESHOLD
        ));
        assert!(should_report_live_fault(
            true,
            3,
            "连接超时",
            CONCURRENCY_FAULT_THRESHOLD
        ));
        assert!(!should_report_live_fault(
            true,
            1,
            "连接超时",
            TRACE_FAULT_THRESHOLD
        ));
        assert!(should_report_live_fault(
            true,
            2,
            "连接超时",
            TRACE_FAULT_THRESHOLD
        ));
    }

    #[cfg(feature = "agy-sqlite")]
    #[test]
    fn agy_desktop_and_cli_collect_price_running_cards_and_queries_end_to_end() {
        let dir = std::env::temp_dir().join(format!("hud-core-agy-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let desktop = dir.join("antigravity");
        let cli = dir.join("antigravity-cli");
        let cache = dir.join("cache");
        let magpie_usage = dir.join("magpie").join("usage.jsonl");
        std::fs::create_dir_all(magpie_usage.parent().unwrap()).unwrap();
        std::fs::write(&magpie_usage, "").unwrap();

        let now = chrono::Utc::now();
        let t1 = (now - chrono::Duration::seconds(40))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let t2 = (now - chrono::Duration::seconds(30))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let t3 = (now - chrono::Duration::seconds(20))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let t4 = (now - chrono::Duration::seconds(10))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let db_now = now.format("%Y-%m-%d %H:%M:%S+00:00").to_string();

        let d_log = desktop
            .join("brain")
            .join("agy-d1")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(d_log.parent().unwrap()).unwrap();
        std::fs::write(
            &d_log,
            format!(
                "{{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{t1}\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":1000000,\"cache_read_tokens\":0,\"output_tokens\":1000}}\n\
                 {{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{t2}\"}}\n"
            ),
        )
        .unwrap();

        let c_log = cli
            .join("brain")
            .join("agy-c1")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(c_log.parent().unwrap()).unwrap();
        std::fs::write(
            &c_log,
            format!(
                "{{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{t3}\",\"model\":\"gemini-4-hydrogen-medium\",\"input_tokens\":1000000,\"cache_read_tokens\":1000000,\"output_tokens\":500}}\n\
                 {{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{t4}\"}}\n"
            ),
        )
        .unwrap();

        let init_db = |db_path: &std::path::Path, cid: &str, title: &str, status: &str| {
            let conn = rusqlite::Connection::open(db_path).unwrap();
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
                "INSERT INTO conversation_summaries VALUES (?1,?2,?3,'','',0,?4,?4,'')",
                rusqlite::params![cid, title, status, db_now],
            )
            .unwrap();
        };
        init_db(
            &desktop.join("conversation_summaries.db"),
            "agy-d1",
            "Desktop 实时任务",
            "CASCADE_RUN_STATUS_RUNNING",
        );
        init_db(
            &cli.join("conversation_summaries.db"),
            "agy-c1",
            "CLI 后台任务",
            "CASCADE_RUN_STATUS_IDLE",
        );

        let service = Service::start(ServiceConfig {
            usage_path: magpie_usage,
            magpie_host: "example.com:9".into(),
            cache_dir: cache,
            include_unassociated: false,
            history_scan_bytes: None,
            agy: agy::AgyConfig {
                enabled: true,
                desktop_dir: Some(desktop),
                cli_dir: Some(cli),
            },
            codex: codex::CodexConfig::disabled(),
            pi: pi::PiConfig::disabled(),
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let snapshot = loop {
            let s = service.snapshot();
            if s.daily.requests >= 2
                && s.sessions.iter().any(|sess| {
                    sess.id == "agy-d1" && sess.routes.iter().any(|c| c.state == "running")
                })
            {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for AGY collector: requests={} sessions={}",
                s.daily.requests,
                s.sessions.len()
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        // 来源严格拆分为 Antigravity Desktop 与 Antigravity CLI
        assert!(snapshot
            .agent_stats
            .iter()
            .any(|g| g.agent == agy::AGENT_DESKTOP && g.daily.requests == 1));
        assert!(snapshot
            .agent_stats
            .iter()
            .any(|g| g.agent == agy::AGENT_CLI && g.daily.requests == 1));

        // 官方 API 定价验证：
        // Desktop neon: 1M in ($3.00) + 1000 out ($0.015) = $3.015
        // CLI hydrogen: 1M in ($1.50) + 1M cache ($0.075) + 500 out ($0.00375) = $1.57875
        let expected_total = 3.015 + 1.57875;
        assert!((snapshot.daily.cost.unwrap() - expected_total).abs() < 1e-6);
        assert_eq!(snapshot.daily.priced_requests, 2);
        assert_eq!(snapshot.daily.unpriced_requests, 0);

        // 事后 TPS 验证：Desktop 1000/10s=100, CLI 500/10s=50 -> 加权 (1500/20s=75)
        assert!((snapshot.daily.tokens_per_second.unwrap() - 75.0).abs() < 1e-6);

        // Desktop 运行中卡片验证
        let d_session = snapshot.sessions.iter().find(|s| s.id == "agy-d1").unwrap();
        assert_eq!(d_session.label, "Desktop 实时任务");
        assert_eq!(d_session.routes[0].state, "running");
        assert_eq!(d_session.routes[0].model, "gemini-4-neon");
        assert_eq!(d_session.routes[0].tokens, Some(1_001_000));
        assert!((d_session.routes[0].tokens_per_second.unwrap() - 100.0).abs() < 1e-6);

        // 详情 / 模型费用 / 小时费用 / 履历 / 月度查询验证（无需 Magpie 在线）
        let today = Local::now().date_naive().to_string();
        let details_val = service
            .query("query_usage_details", json!({"start": today, "end": today}))
            .unwrap();
        assert_eq!(details_val["rows"].as_array().unwrap().len(), 2);
        assert_eq!(details_val["costs"].as_array().unwrap().len(), 2);

        let model_costs = service
            .query("query_model_costs", json!({"date": today}))
            .unwrap();
        assert_eq!(model_costs["fetchFailed"], false);
        assert_eq!(model_costs["rows"].as_array().unwrap().len(), 2);

        let desktop_key = serde_json::to_string(&[agy::AGENT_DESKTOP, ""]).unwrap();
        let hourly = service
            .query(
                "query_hourly_costs",
                json!({"date": today, "sourceKey": desktop_key}),
            )
            .unwrap();
        assert_eq!(hourly["fetchFailed"], false);
        let h_sum: f64 = hourly["hours"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["cost"].as_f64())
            .sum();
        assert!((h_sum - 3.015).abs() < 1e-6);

        let hist = service
            .query("query_route_history", json!({"session": "agy-c1"}))
            .unwrap();
        assert_eq!(hist["rows"].as_array().unwrap().len(), 1);

        let month = &today[..7];
        let month_val = service
            .query("query_month_usage", json!({"month": month}))
            .unwrap();
        assert!(month_val["agentDays"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["agent"] == agy::AGENT_DESKTOP));
        assert!(month_val["agentDays"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["agent"] == agy::AGENT_CLI));

        service.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_power_mode_pauses_polling_and_resumes_immediately() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let dir = std::env::temp_dir().join(format!("hud-core-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let usage_path = dir.join("usage.jsonl");
        let stamp = Local::now().to_rfc3339();
        std::fs::write(&usage_path, format!("{}\n", sample_line("s1", &stamp, 1))).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let concurrency_hits = Arc::new(AtomicUsize::new(0));
        let server_stop_clone = Arc::clone(&server_stop);
        let hits_clone = Arc::clone(&concurrency_hits);
        let server = std::thread::spawn(move || {
            while !server_stop_clone.load(AtomicOrdering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 1024];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let body = if req.contains("/v1/magpie/concurrency") {
                            hits_clone.fetch_add(1, AtomicOrdering::Relaxed);
                            r#"{"active":[]}"#
                        } else if req.contains("/v1/magpie/trace") {
                            r#"{"pid":1,"seq":1,"ids":[],"routes":[]}"#
                        } else if req.contains("/v1/magpie/quotas") {
                            r#"{"data":[]}"#
                        } else if req.contains("/v1/magpie/usage") {
                            r#"{"summary":{},"hourly":[]}"#
                        } else {
                            "{}"
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let service = Service::start(ServiceConfig {
            usage_path: usage_path.clone(),
            magpie_host: format!("127.0.0.1:{port}"),
            cache_dir: PathBuf::new(),
            include_unassociated: false,
            history_scan_bytes: None,
            agy: agy::AgyConfig::disabled(),
            codex: codex::CodexConfig::disabled(),
            pi: pi::PiConfig::disabled(),
        });
        assert_eq!(service.power_mode(), PowerMode::Active);

        // 等待活跃模式下至少打中一次 concurrency
        let active_deadline = Instant::now() + Duration::from_secs(3);
        while concurrency_hits.load(AtomicOrdering::Relaxed) == 0
            && Instant::now() < active_deadline
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(concurrency_hits.load(AtomicOrdering::Relaxed) >= 1);

        // 切入后台模式：暂停 concurrency 轮询与日志重读
        service.set_power_mode(PowerMode::Background);
        assert_eq!(service.power_mode(), PowerMode::Background);
        std::thread::sleep(Duration::from_millis(200));
        let paused_hits = concurrency_hits.load(AtomicOrdering::Relaxed);

        // 后台期间追加日志并等待超过 1 个 concurrency 周期（500ms）
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&usage_path)
            .unwrap();
        writeln!(file, "{}", sample_line("s2", &stamp, 2)).unwrap();
        drop(file);
        std::thread::sleep(Duration::from_millis(800));
        let hits_after_bg = concurrency_hits.load(AtomicOrdering::Relaxed);
        assert_eq!(
            hits_after_bg, paused_hits,
            "后台模式下不应继续轮询 /v1/magpie/concurrency"
        );
        assert_eq!(
            service.snapshot().daily.requests,
            1,
            "后台模式下应延迟重读 usage.jsonl"
        );

        // 切回前台模式：应立即唤醒并同步新增日志与恢复 concurrency 轮询
        let resumed_at = Instant::now();
        service.set_power_mode(PowerMode::Active);
        assert_eq!(service.power_mode(), PowerMode::Active);
        let resume_deadline = Instant::now() + Duration::from_secs(2);
        while (service.snapshot().daily.requests < 2
            || concurrency_hits.load(AtomicOrdering::Relaxed) <= hits_after_bg)
            && Instant::now() < resume_deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            service.snapshot().daily.requests,
            2,
            "恢复前台应立即补读日志"
        );
        assert!(
            concurrency_hits.load(AtomicOrdering::Relaxed) > hits_after_bg,
            "恢复前台应立即恢复并发轮询"
        );
        assert!(resumed_at.elapsed() < Duration::from_secs(2));

        service.stop();
        server_stop.store(true, AtomicOrdering::Release);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "agy-sqlite")]
    #[test]
    fn background_power_mode_keeps_agy_collecting_to_disk_and_syncs_on_resume() {
        let dir = std::env::temp_dir().join(format!("hud-core-agy-bg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let desktop = dir.join("antigravity");
        let cache = dir.join("cache");
        let magpie_usage = dir.join("magpie").join("usage.jsonl");
        std::fs::create_dir_all(magpie_usage.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&desktop).unwrap();
        std::fs::write(&magpie_usage, "").unwrap();

        let service = Service::start(ServiceConfig {
            usage_path: magpie_usage,
            magpie_host: "example.com:9".into(),
            cache_dir: cache.clone(),
            include_unassociated: false,
            history_scan_bytes: None,
            agy: agy::AgyConfig {
                enabled: true,
                desktop_dir: Some(desktop.clone()),
                cli_dir: None,
            },
            codex: codex::CodexConfig::disabled(),
            pi: pi::PiConfig::disabled(),
        });

        // 切入后台后才产生新的 Antigravity 对话记录
        service.set_power_mode(PowerMode::Background);
        std::thread::sleep(Duration::from_millis(80));

        let now = chrono::Utc::now();
        let t1 = (now - chrono::Duration::seconds(20))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let t2 = (now - chrono::Duration::seconds(10))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let db_now = now.format("%Y-%m-%d %H:%M:%S+00:00").to_string();
        let conn = rusqlite::Connection::open(desktop.join("conversation_summaries.db")).unwrap();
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
            "INSERT INTO conversation_summaries VALUES ('agy-bg-1','后台记录','CASCADE_RUN_STATUS_IDLE','','',0,?1,?1,'')",
            rusqlite::params![db_now],
        )
        .unwrap();
        drop(conn);
        let d_log = desktop
            .join("brain")
            .join("agy-bg-1")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(d_log.parent().unwrap()).unwrap();
        std::fs::write(
            &d_log,
            format!(
                "{{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{t1}\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":1000,\"cache_read_tokens\":0,\"output_tokens\":200}}\n\
                 {{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{t2}\"}}\n"
            ),
        )
        .unwrap();

        // 即使保持 Background，agy-usage.jsonl 也应持续落盘，不漏记数据
        let ledger_path = cache.join("agy-usage.jsonl");
        let bg_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < bg_deadline {
            if std::fs::read_to_string(&ledger_path)
                .map(|text| text.contains("agy-bg-1"))
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let disk_content = std::fs::read_to_string(&ledger_path).unwrap_or_default();
        assert!(
            disk_content.contains("agy-bg-1"),
            "后台低频模式下 spawn_agy 必须持续落盘 agy-usage.jsonl"
        );

        // 恢复前台后立刻进入快照统计
        service.set_power_mode(PowerMode::Active);
        let resume_deadline = Instant::now() + Duration::from_secs(2);
        while service.snapshot().daily.requests < 1 && Instant::now() < resume_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(service.snapshot().daily.requests, 1);

        service.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn date_stats_returns_historical_model_usage_grouped_by_source() {
        let dir = std::env::temp_dir().join(format!(
            "magpie-hud-history-model-usage-{}-{}",
            std::process::id(),
            Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let usage_path = dir.join("usage.jsonl");
        let today = Local::now().date_naive();
        let yesterday = today.pred_opt().unwrap();
        let y_ts = yesterday
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .unwrap()
            .to_rfc3339();
        let t_ts = today
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .unwrap()
            .to_rfc3339();
        std::fs::write(
            &usage_path,
            format!(
                concat!(
                    "{{\"t\":\"{y}\",\"rid\":\"h1\",\"session\":\"s1\",\"agent\":\"Claude Code\",\"provider\":\"claude\",\"providerAccount\":\"a@example.com\",\"model\":\"claude-opus-4-6\",\"effort\":\"high\",\"in\":100,\"out\":50,\"cache_read\":200,\"ms\":1000,\"ttft_ms\":100,\"status\":200}}\n",
                    "{{\"t\":\"{y}\",\"rid\":\"h2\",\"session\":\"s2\",\"agent\":\"Claude Code\",\"provider\":\"claude\",\"providerAccount\":\"a@example.com\",\"model\":\"claude-opus-4-6\",\"effort\":\"high\",\"in\":300,\"out\":150,\"cache_read\":0,\"ms\":2000,\"ttft_ms\":200,\"status\":200}}\n",
                    "{{\"t\":\"{y}\",\"rid\":\"h3\",\"session\":\"s3\",\"agent\":\"Codex\",\"provider\":\"codex\",\"providerAccount\":\"b@example.com\",\"model\":\"gpt-6.2-sol\",\"effort\":\"medium\",\"in\":500,\"out\":100,\"cache_read\":0,\"ms\":1500,\"ttft_ms\":100,\"status\":200}}\n",
                    "{{\"t\":\"{t}\",\"rid\":\"t1\",\"session\":\"s4\",\"agent\":\"Codex\",\"provider\":\"codex\",\"providerAccount\":\"b@example.com\",\"model\":\"today-only-model\",\"effort\":\"high\",\"in\":900,\"out\":100,\"cache_read\":0,\"ms\":1000,\"ttft_ms\":100,\"status\":200}}\n"
                ),
                y = y_ts,
                t = t_ts
            ),
        )
        .unwrap();

        let service = Service::start(ServiceConfig {
            usage_path,
            magpie_host: "127.0.0.1:1".into(),
            cache_dir: dir.join("cache"),
            include_unassociated: false,
            history_scan_bytes: None,
            agy: crate::agy::AgyConfig::disabled(),
            codex: crate::codex::CodexConfig::disabled(),
            pi: crate::pi::PiConfig::disabled(),
        });
        let value = service
            .query("query_date_stats", json!({"date": yesterday.to_string()}))
            .unwrap();
        let rows = value["modelUsage"].as_array().expect("modelUsage 数组");
        assert_eq!(rows.len(), 2, "同来源同模型跨会话应折叠，且不含今日模型");
        let claude = rows
            .iter()
            .find(|r| r["model"] == "claude-opus-4-6")
            .expect("应包含昨日 claude 模型");
        assert_eq!(claude["session"], "");
        assert_eq!(claude["agent"], "Claude Code");
        assert_eq!(claude["requests"], 2);
        assert_eq!(claude["tokens"], 800);
        let codex = rows
            .iter()
            .find(|r| r["model"] == "gpt-6.2-sol")
            .expect("应包含昨日 codex 模型");
        assert_eq!(codex["requests"], 1);
        assert_eq!(codex["tokens"], 600);
        assert!(
            rows.iter().all(|r| r["model"] != "today-only-model"),
            "历史日期模型分布不能混入今日模型"
        );

        service.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_days_returns_chronological_points_agents_iqr_and_caches() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let today = Local::now().date_naive();
        let d2 = today - chrono::Duration::days(2);
        let d1 = today - chrono::Duration::days(1);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&http_hits);
        let stop_server = Arc::new(AtomicUsize::new(0));
        let stop_clone = Arc::clone(&stop_server);
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            while stop_clone.load(Ordering::SeqCst) == 0 {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut request_line = String::new();
                        let _ = reader.read_line(&mut request_line);
                        loop {
                            let mut hdr = String::new();
                            if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" {
                                break;
                            }
                        }
                        if request_line.contains("/v1/magpie/usage") {
                            let period = request_line
                                .split("period=")
                                .nth(1)
                                .and_then(|s| s.split_whitespace().next())
                                .unwrap_or("today")
                                .to_string();
                            if period.contains("..") {
                                hits_clone.fetch_add(1, Ordering::SeqCst);
                            }
                            let since = period
                                .split("..")
                                .next()
                                .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                                .unwrap_or(today)
                                .and_hms_opt(0, 0, 0)
                                .unwrap()
                                .and_local_timezone(Local)
                                .single()
                                .unwrap()
                                .to_rfc3339();
                            let body = json!({
                                "period": period,
                                "since": since,
                                "calls": 1,
                                "cost": 0.42,
                                "unpriced": 0,
                                "sessions": [],
                                "series": []
                            })
                            .to_string();
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                        } else {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "hud-core-service-recent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let usage_path = dir.join("usage.jsonl");
        let ts_of = |d: chrono::NaiveDate, sec: u32| {
            d.and_hms_opt(10, 0, sec)
                .unwrap()
                .and_local_timezone(Local)
                .single()
                .unwrap()
                .to_rfc3339()
        };
        let lines = [
            json!({
                "t": ts_of(d2, 0),
                "rid": "d2-1",
                "session": "s-d2",
                "agent": "Claude Code",
                "provider": "claude",
                "providerAccount": "a@example.com",
                "model": "claude-opus-4-6",
                "effort": "high",
                "in": 300,
                "out": 100,
                "cache_read": 600,
                "ms": 2000,
                "ttft_ms": 200,
                "stop": "end_turn",
                "status": 200
            })
            .to_string(),
            json!({
                "t": ts_of(d1, 0),
                "rid": "d1-1",
                "session": "s-d1",
                "agent": "Codex",
                "provider": "codex",
                "providerAccount": "b@example.com",
                "model": "gpt-6.2-sol",
                "effort": "medium",
                "in": 500,
                "out": 200,
                "cache_read": 300,
                "ms": 3000,
                "ttft_ms": 400,
                "stop": "stop",
                "status": 200
            })
            .to_string(),
            json!({
                "t": ts_of(today, 0),
                "rid": "t-1",
                "session": "s-today",
                "agent": "Claude Code",
                "provider": "claude",
                "providerAccount": "a@example.com",
                "model": "claude-opus-4-6",
                "effort": "high",
                "in": 700,
                "out": 300,
                "cache_read": 1000,
                "ms": 2500,
                "ttft_ms": 500,
                "stop": "end_turn",
                "status": 200
            })
            .to_string(),
        ];
        std::fs::write(&usage_path, format!("{}\n", lines.join("\n"))).unwrap();

        let service = Service::start(ServiceConfig {
            usage_path,
            magpie_host: addr.to_string(),
            cache_dir: dir.join("cache"),
            include_unassociated: false,
            history_scan_bytes: None,
            agy: crate::agy::AgyConfig::disabled(),
            codex: crate::codex::CodexConfig::disabled(),
            pi: crate::pi::PiConfig::disabled(),
        });

        let before = http_hits.load(Ordering::SeqCst);
        let first = service.recent_days(&today.to_string(), 3).unwrap();
        let after_first = http_hits.load(Ordering::SeqCst);
        assert_eq!(first.end_date, today.to_string());
        assert_eq!(first.days.len(), 3);
        assert_eq!(first.days[0].date, d2.to_string());
        assert_eq!(first.days[1].date, d1.to_string());
        assert_eq!(first.days[2].date, today.to_string());
        assert_eq!(first.days[0].input_tokens, 300);
        assert_eq!(first.days[0].output_tokens, 100);
        assert_eq!(first.days[0].cache_read_tokens, 600);
        assert_eq!(first.days[0].tokens, 1000);
        assert_eq!(first.days[0].ttft_ms, Some(200.0));
        assert_eq!(first.days[0].task_count, 1);
        assert_eq!(first.days[0].task_duration_ms, Some(2000.0));
        assert_eq!(first.days[0].task_model_ms, Some(2000.0));
        assert_eq!(first.days[0].cost, Some(0.42));
        assert_eq!(first.days[1].input_tokens, 500);
        assert_eq!(first.days[2].input_tokens, 700);

        assert_eq!(first.agent_days.len(), 2);
        let claude = first
            .agent_days
            .iter()
            .find(|a| a.agent == "Claude Code")
            .expect("Claude Code agent_days");
        assert_eq!(claude.days.len(), 3);
        assert_eq!(claude.days[0].requests, 1);
        assert_eq!(claude.days[1].requests, 0);
        assert_eq!(claude.days[2].requests, 1);
        assert_eq!(claude.days[2].input_tokens, 700);
        let codex = first
            .agent_days
            .iter()
            .find(|a| a.agent == "Codex")
            .expect("Codex agent_days");
        assert_eq!(codex.days[0].requests, 0);
        assert_eq!(codex.days[1].requests, 1);
        assert_eq!(codex.days[2].requests, 0);

        // Background usage_loop may also query `period=today`; wait briefly and record baseline before cached query.
        let hits_before_second = http_hits.load(Ordering::SeqCst);
        let second_val = service
            .query(
                "query_recent_days",
                json!({ "date": today.to_string(), "days": 3 }),
            )
            .unwrap();
        let second: query::RecentDaysView = serde_json::from_value(second_val).unwrap();
        let hits_after_second = http_hits.load(Ordering::SeqCst);
        assert_eq!(second.days[0], first.days[0]);
        assert_eq!(second.days[1], first.days[1]);
        assert_eq!(second.agent_days.len(), 2);
        assert!(
            after_first >= before + 2,
            "首次查询应获取2天历史费用: before={before}, after={after_first}"
        );
        // Repeated call should hit HistoryCache without fetching past days again.
        assert_eq!(
            hits_after_second - hits_before_second,
            0,
            "缓存命中不应再次请求历史网关费用"
        );

        // Clamping check: days=99 clamps to 14, omitted days defaults to 7.
        let clamped_val = service
            .query(
                "query_recent_days",
                json!({ "date": d1.to_string(), "days": 99 }),
            )
            .unwrap();
        let clamped: query::RecentDaysView = serde_json::from_value(clamped_val).unwrap();
        assert_eq!(clamped.days.len(), 14);
        let default_val = service
            .query("query_recent_days", json!({ "date": d1.to_string() }))
            .unwrap();
        let default_view: query::RecentDaysView = serde_json::from_value(default_val).unwrap();
        assert_eq!(default_view.days.len(), 7);

        service.stop();
        stop_server.store(1, Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_cycles_available_immediately_from_caches_in_both_detail_queries() {
        let dir = std::env::temp_dir().join(format!("hud-cycle-upgrade-{}", std::process::id()));
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let now = chrono::Utc::now();
        let end = now + chrono::Duration::hours(2);
        let mut cfg = config(dir.join("usage.jsonl"), false);
        cfg.cache_dir = cache.clone();
        cfg.agy = agy::AgyConfig {
            enabled: true,
            desktop_dir: Some(dir.join("agy")),
            cli_dir: None,
        };
        cfg.codex = codex::CodexConfig {
            enabled: true,
            home_dir: Some(dir.join("codex")),
        };
        let gateway = json!({"route_id":1,"t":now.to_rfc3339(),"session":"s","provider":"codex","providerAccount":"Codex CLI","model":"gpt-6.2-sol","status":200,"in":100,"out":10});
        std::fs::write(&cfg.usage_path, format!("{gateway}\n")).unwrap();
        let mut local = gateway.clone();
        local["route_id"] = 2.into();
        local["local_source"] = true.into();
        local["agent"] = "Codex CLI".into();
        std::fs::write(cache.join("codex-usage.jsonl"), format!("{local}\n")).unwrap();
        agy_quota::save_cached(
            &cache.join("agy-quota-v1.json"),
            now.timestamp() as u64,
            &[telemetry::Quota {
                provider: "antigravity/account".into(),
                read_at: Some(now.to_rfc3339()),
                windows: vec![telemetry::QuotaWindow {
                    name: "weekly".into(),
                    family: Some("Gemini".into()),
                    resets_at: Some(end.to_rfc3339()),
                    remaining: Some(75.0),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        );
        let cursors = json!({"version":1,"cursors":{"rollout":{"quota":{
        "timestamp_ms":now.timestamp_millis(),"plan":"test","windows":[
            {"window_minutes":300,"resets_at":end.timestamp(),"used_percent":20.0},
            {"window_minutes":10080,"resets_at":end.timestamp(),"used_percent":42.0}
        ]}}}});
        std::fs::write(cache.join("codex-cursors-v1.json"), cursors.to_string()).unwrap();
        let service = Service::start(cfg);
        let day = now.with_timezone(&Local).date_naive().to_string();
        let args = json!({"start":day,"end":day,"filters":{"localOnly":true}});
        let full = service.query("query_usage_details", args.clone()).unwrap();
        assert_eq!(full["warnings"], json!([]));
        assert_eq!(full["rows"].as_array().unwrap().len(), 1);
        assert_eq!(full["rows"][0]["localSource"], true);
        assert_eq!(full["cycles"].as_array().unwrap().len(), 3);
        assert_eq!(full["cycles"][0]["window"], "5h");
        assert_eq!(full["cycles"][0]["remaining"], 80.0);
        assert!(full["cycles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["window"] == "Gemini · 7 days" && c["modelPool"] == "gemini"));
        let gw = json!({"codex|test@example.com":{"5h":[{"start":(now-chrono::Duration::hours(4)).to_rfc3339(),"resetsAt":(now+chrono::Duration::hours(1)).to_rfc3339(),"at":now.to_rfc3339(),"left":50}]}});
        std::fs::write(dir.join("quota-history.json"), gw.to_string()).unwrap();
        let overview = service.query("query_usage_details_overview", args).unwrap();
        let cycles = overview["cycles"].as_array().unwrap();
        assert_eq!(cycles.len(), 4);
        assert!(cycles
            .windows(2)
            .all(|pair| pair[0]["start"].as_i64() >= pair[1]["start"].as_i64()));
        assert_eq!(cycles[1]["account"], "test@example.com");
        assert!(cycles[1].get("localSource").is_none());
        assert!(cache.join("local-quota-cycles-v1.json").is_file());
        service.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn service_collects_local_codex_desktop_and_cli_sources() {
        let dir = std::env::temp_dir().join(format!("hud-service-codex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let today = Local::now().date_naive();
        let codex_home = dir.join("codex-home");
        let day_dir = codex_home
            .join("sessions")
            .join(today.format("%Y").to_string())
            .join(today.format("%m").to_string())
            .join(today.format("%d").to_string());
        std::fs::create_dir_all(&day_dir).unwrap();
        let cache = dir.join("cache");
        let magpie_usage = dir.join("magpie").join("usage.jsonl");
        std::fs::create_dir_all(magpie_usage.parent().unwrap()).unwrap();
        std::fs::write(&magpie_usage, "").unwrap();

        let now = chrono::Utc::now();
        let t0 = (now - chrono::Duration::seconds(30)).to_rfc3339();
        let t1 = (now - chrono::Duration::seconds(28)).to_rfc3339();
        let t2 = (now - chrono::Duration::seconds(24)).to_rfc3339();
        let t3 = (now - chrono::Duration::seconds(10)).to_rfc3339();

        let desktop_file = day_dir.join("rollout-desktop.jsonl");
        let desktop_lines = [
            json!({
                "timestamp": t0,
                "type": "session_meta",
                "payload": {
                    "id": "codex-d1",
                    "cwd": "E:\\Project\\desktop-app",
                    "originator": "Codex Desktop",
                    "source": "vscode",
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": t0,
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-1" }
            }),
            json!({
                "timestamp": t1,
                "type": "turn_context",
                "payload": { "turn_id": "turn-1", "model": "gpt-6.2-sol", "effort": "high" }
            }),
            json!({
                "timestamp": t2,
                "type": "token_usage_record",
                "payload": {
                    "thread_id": "codex-d1",
                    "turn_id": "turn-1",
                    "response_id": "resp-d1",
                    "model": "gpt-6.2-sol",
                    "usage": { "input_tokens": 12000, "cached_input_tokens": 9000, "output_tokens": 400 },
                    "thread_token_usage": { "input_tokens": 12000, "cached_input_tokens": 9000, "output_tokens": 400 }
                }
            }),
            json!({
                "timestamp": t2,
                "type": "event_msg",
                "payload": {
                    "type": "token_count", "info": null,
                    "rate_limits": {
                        "limit_id": "codex",
                        "primary": {"used_percent": 28, "window_minutes": 10080, "resets_at": now.timestamp() + 3600},
                        "secondary": null
                    }
                }
            }),
            json!({
                "timestamp": t2,
                "type": "event_msg",
                "payload": { "type": "task_complete", "turn_id": "turn-1" }
            }),
            // 进行中的第二轮
            json!({
                "timestamp": t3,
                "type": "event_msg",
                "payload": { "type": "task_started", "turn_id": "turn-2" }
            }),
        ];
        std::fs::write(
            &desktop_file,
            desktop_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let cli_file = day_dir.join("rollout-cli.jsonl");
        let cli_lines = [
            json!({
                "timestamp": t0,
                "type": "session_meta",
                "payload": {
                    "id": "codex-c1",
                    "cwd": "E:\\Project\\cli-tool",
                    "originator": "codex_cli_rs",
                    "source": "cli",
                    "model_provider": "openai"
                }
            }),
            json!({
                "timestamp": t1,
                "type": "turn_context",
                "payload": { "turn_id": "c-turn-1", "model": "gpt-6.2-astra", "effort": "medium" }
            }),
            json!({
                "timestamp": t2,
                "type": "token_usage_record",
                "payload": {
                    "thread_id": "codex-c1",
                    "turn_id": "c-turn-1",
                    "response_id": "resp-c1",
                    "model": "gpt-6.2-astra",
                    "usage": { "input_tokens": 8000, "cached_input_tokens": 5000, "output_tokens": 200 },
                    "thread_token_usage": { "input_tokens": 8000, "cached_input_tokens": 5000, "output_tokens": 200 }
                }
            }),
        ];
        std::fs::write(
            &cli_file,
            cli_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let service = Service::start(ServiceConfig {
            usage_path: magpie_usage,
            magpie_host: "example.com:9".into(),
            cache_dir: cache,
            include_unassociated: false,
            history_scan_bytes: None,
            agy: agy::AgyConfig::disabled(),
            codex: codex::CodexConfig {
                enabled: true,
                home_dir: Some(codex_home),
            },
            pi: pi::PiConfig::disabled(),
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let snapshot = loop {
            let s = service.snapshot();
            if s.daily.requests >= 2
                && s.sessions.iter().any(|sess| {
                    sess.id == "codex-d1" && sess.routes.iter().any(|c| c.state == "running")
                })
            {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "等待 Codex 本地直采快照超时: requests={}, sessions={}",
                s.daily.requests,
                s.sessions.len()
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        assert!(snapshot
            .agent_stats
            .iter()
            .any(|g| g.agent == codex::AGENT_DESKTOP));
        assert!(snapshot
            .agent_stats
            .iter()
            .any(|g| g.agent == codex::AGENT_CLI));
        assert_eq!(snapshot.daily.tokens, 12000 + 400 + 8000 + 200);
        let quota = snapshot
            .quotas
            .iter()
            .find(|q| q.user == "ChatGPT")
            .unwrap();
        assert_eq!(quota.windows[0].used, Some(28.0));
        assert!(quota.windows[0].resets_at.is_some());
        assert!(snapshot.sessions.iter().any(|s| {
            s.agent == "ChatGPT"
                && s.routes
                    .iter()
                    .any(|r| r.provider == quota.provider && r.account == quota.user)
        }));
        assert_eq!(snapshot.daily.cache_read_tokens, 9000 + 5000);
        let overview = service
            .query(
                "query_usage_details_overview",
                json!({"start":today,"end":today}),
            )
            .unwrap();
        let cycle = &overview["cycles"][0];
        assert_eq!(cycle["localSource"], true);
        assert_eq!(cycle["window"], "7 days");
        let view = service.query("query_usage_details_view",json!({"query":{
            "datasetId":overview["datasetId"],"cycle":cycle,"view":"cycles","mode":"requests"
        }})).unwrap();
        assert_eq!(view["stats"]["calls"], 2);
        assert_eq!(view["rows"].as_array().unwrap().len(), 2);

        service.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_local_collection_merges_direct_sessions_running_and_local_cost() {
        let dir = std::env::temp_dir().join(format!(
            "magpie-hud-service-pi-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pi_agent = dir.join("pi-agent");
        let fc_pi = dir.join("fc-pi-sessions");
        let cache = dir.join("cache");
        std::fs::create_dir_all(pi_agent.join("sessions")).unwrap();
        std::fs::create_dir_all(&fc_pi).unwrap();
        std::fs::create_dir_all(&cache).unwrap();

        let magpie_usage = dir.join("usage.jsonl");
        std::fs::write(&magpie_usage, "").unwrap();

        let now = chrono::Utc::now();
        let t0 = (now - chrono::Duration::seconds(20)).to_rfc3339();
        let t1 = (now - chrono::Duration::seconds(10)).to_rfc3339();
        let t2 = (now - chrono::Duration::seconds(5)).to_rfc3339();
        let start_ms = (now - chrono::Duration::seconds(18)).timestamp_millis();

        let pi_file = fc_pi.join("fc-pi-alias-1.jsonl");
        let rows = [
            json!({"type":"session","version":3,"id":"pi-native-1","timestamp":t0,"cwd":"E:\\Project\\SY_Code"}),
            json!({"type":"thinking_level_change","id":"th1","timestamp":t0,"thinkingLevel":"max"}),
            json!({"type":"message","id":"u1","timestamp":t0,"message":{"role":"user","timestamp":start_ms,"content":[]}}),
            json!({"type":"message","id":"a1","timestamp":t1,"message":{"role":"assistant","provider":"opencode-go","model":"deepseek-v4.1-flash","stopReason":"toolUse","timestamp":start_ms,"usage":{"input":30000,"output":600,"cacheRead":10000,"cost":{"total":0.0052}}}}),
            json!({"type":"message","id":"tr1","timestamp":t2,"message":{"role":"toolResult","timestamp":(now - chrono::Duration::seconds(5)).timestamp_millis(),"content":[]}}),
        ];
        std::fs::write(
            &pi_file,
            rows.iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let service = Service::start(ServiceConfig {
            usage_path: magpie_usage,
            magpie_host: "example.com:9".into(),
            cache_dir: cache,
            include_unassociated: false,
            history_scan_bytes: None,
            agy: agy::AgyConfig::disabled(),
            codex: codex::CodexConfig::disabled(),
            pi: pi::PiConfig {
                enabled: true,
                agent_dir: Some(pi_agent),
                extra_session_dirs: vec![fc_pi],
                auto_discover_flow_coding: false,
            },
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let snapshot = loop {
            let s = service.snapshot();
            if s.daily.requests >= 1
                && s.sessions.iter().any(|sess| {
                    sess.id == "pi-native-1" && sess.routes.iter().any(|c| c.state == "running")
                })
            {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "等待 Pi 本地直采快照超时: requests={}, sessions={}",
                s.daily.requests,
                s.sessions.len()
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        assert!(snapshot.agent_stats.iter().any(|g| g.agent == pi::AGENT));
        assert_eq!(snapshot.daily.tokens, 40_600);
        assert_eq!(snapshot.daily.cache_read_tokens, 10_000);
        let sess = snapshot
            .sessions
            .iter()
            .find(|s| s.id == "pi-native-1")
            .unwrap();
        assert!(sess.local_direct, "直连 Pi 会话应标记 local_direct=true");
        assert_eq!(sess.agent, pi::AGENT);
        assert!(
            snapshot.daily.cost.is_some_and(|c| c > 0.0),
            "直连 Pi 费用应从定价目录或自报 local_cost 得出"
        );

        service.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_quota_signal_wakes_on_activity_and_stops_cleanly() {
        let power = Arc::new(PowerSignal::new());
        let signal = Arc::new(AgyQuotaSignal::new());

        assert_eq!(signal.take_work_flags(), (false, false, false));

        // 后台触发活跃会话应立即唤醒等待中的线程
        let power_bg = Arc::clone(&power);
        let signal_bg = Arc::clone(&signal);
        let waiter = std::thread::spawn(move || signal_bg.wait_for_activity(&power_bg));
        std::thread::sleep(Duration::from_millis(20));
        signal.set_running(true);
        assert!(waiter.join().unwrap());
        assert_eq!(signal.take_work_flags(), (true, true, false));

        signal.clear_dirty();
        assert_eq!(signal.take_work_flags(), (true, false, false));

        // 切入 Background 时 sleep_cooldown 应提前返回
        let power_bg2 = Arc::clone(&power);
        let signal_bg2 = Arc::clone(&signal);
        let sleeper = std::thread::spawn(move || {
            signal_bg2.sleep_cooldown(&power_bg2, Duration::from_secs(30))
        });
        std::thread::sleep(Duration::from_millis(20));
        power.set_background(true);
        signal.notify();
        assert!(sleeper.join().unwrap());

        // 停止后 wait_for_activity 返回 false
        signal.set_running(false);
        signal.clear_dirty();
        signal.stop();
        assert!(!signal.wait_for_activity(&power));
    }
}
