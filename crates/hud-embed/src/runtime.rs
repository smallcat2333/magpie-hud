use crate::config::EmbedConfig;
use hud_core::{
    paths,
    service::{PowerMode, Service},
    usage::{RouteSnapshot, UsageLedger},
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const EVENT_ROUTE_UPDATE: &str = "magpie-hud:route-update";
pub const EVENT_VISIBILITY: &str = "magpie-hud:visibility";

const EMBED_EMIT_MIN_INTERVAL: Duration = Duration::from_millis(200);
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

pub type EmitFn = Arc<dyn Fn(&str, Value) + Send + Sync + 'static>;

struct StreamHub {
    stopped: bool,
    seq: u64,
    last_full_seq: u64,
    last_full: Arc<String>,
    last_delta: Arc<String>,
}

struct EmbedStreamServer {
    addr: SocketAddr,
    url: String,
    hub: Arc<(Mutex<StreamHub>, Condvar)>,
    clients: Arc<AtomicUsize>,
}

impl EmbedStreamServer {
    fn start() -> Option<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let addr = listener.local_addr().ok()?;
        let token = generate_stream_token();
        let url = format!("http://127.0.0.1:{}/events?token={}", addr.port(), token);
        let hub = Arc::new((
            Mutex::new(StreamHub {
                stopped: false,
                seq: 0,
                last_full_seq: 0,
                last_full: Arc::new(String::new()),
                last_delta: Arc::new(String::new()),
            }),
            Condvar::new(),
        ));
        let clients = Arc::new(AtomicUsize::new(0));
        let server = Arc::new(Self {
            addr,
            url,
            hub: Arc::clone(&hub),
            clients: Arc::clone(&clients),
        });
        std::thread::Builder::new()
            .name("magpie-embed-sse".into())
            .spawn(move || accept_loop(listener, token, hub, clients))
            .ok()?;
        Some(server)
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn has_clients(&self) -> bool {
        self.clients.load(Ordering::Acquire) > 0
    }

    fn publish(&self, payload_json: String, is_full: bool) {
        let arc_json = Arc::new(payload_json);
        let (lock, cv) = &*self.hub;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped {
            return;
        }
        guard.seq = guard.seq.wrapping_add(1).max(1);
        guard.last_delta = Arc::clone(&arc_json);
        if is_full {
            guard.last_full_seq = guard.seq;
            guard.last_full = arc_json;
        }
        cv.notify_all();
    }

    fn stop(&self) {
        let (lock, cv) = &*self.hub;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
        }
        cv.notify_all();
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(80));
    }
}

fn generate_stream_token() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let a = nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ pid.rotate_left(17) ^ seq;
    let b = (nanos ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9)).rotate_left(29) ^ 0x94D0_49BB_1331_11EB;
    format!("{a:016x}{b:016x}")
}

fn accept_loop(
    listener: TcpListener,
    token: String,
    hub: Arc<(Mutex<StreamHub>, Condvar)>,
    clients: Arc<AtomicUsize>,
) {
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            break;
        };
        if hub.0.lock().unwrap_or_else(|e| e.into_inner()).stopped {
            break;
        }
        let token = token.clone();
        let hub = Arc::clone(&hub);
        let clients = Arc::clone(&clients);
        let _ = std::thread::Builder::new()
            .name("magpie-embed-sse-client".into())
            .spawn(move || handle_sse_client(stream, &token, hub, clients));
    }
}

fn parse_request_target(buf: &[u8]) -> Option<&str> {
    let line_end = buf.windows(2).position(|w| w == b"\r\n")?;
    let line = std::str::from_utf8(&buf[..line_end]).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if method == "GET" || method == "OPTIONS" {
        Some(target)
    } else {
        None
    }
}

fn token_matches(target: &str, expected: &str) -> bool {
    let Some((path, query)) = target.split_once('?') else {
        return false;
    };
    if path != "/events" {
        return false;
    }
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .any(|(k, v)| k == "token" && v == expected)
}

fn write_sse_event(stream: &mut TcpStream, data: &str) -> std::io::Result<()> {
    stream.write_all(b"event: snapshot\ndata: ")?;
    stream.write_all(data.as_bytes())?;
    stream.write_all(b"\n\n")?;
    stream.flush()
}

fn handle_sse_client(
    mut stream: TcpStream,
    expected_token: &str,
    hub: Arc<(Mutex<StreamHub>, Condvar)>,
    clients: Arc<AtomicUsize>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut req = [0u8; 2048];
    let Ok(n) = stream.read(&mut req) else {
        return;
    };
    if n == 0 {
        return;
    }
    let Some(target) = parse_request_target(&req[..n]) else {
        let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
        return;
    };
    if req.starts_with(b"OPTIONS ") {
        let _ = stream.write_all(
            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\nContent-Length: 0\r\n\r\n",
        );
        return;
    }
    if !token_matches(target, expected_token) {
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    if stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: keep-alive\r\n\r\n",
        )
        .is_err()
        || stream.flush().is_err()
    {
        return;
    }

    struct ClientGuard(Arc<AtomicUsize>);
    impl Drop for ClientGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }
    clients.fetch_add(1, Ordering::AcqRel);
    let _guard = ClientGuard(clients);

    let mut sent_seq = 0u64;
    let (lock, cv) = &*hub;
    loop {
        let to_send: Option<(Option<Arc<String>>, Option<Arc<String>>, u64)> = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.stopped && guard.seq == sent_seq {
                let (next, _) = cv
                    .wait_timeout(guard, SSE_HEARTBEAT_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
            if guard.stopped {
                break;
            }
            if guard.seq == sent_seq {
                None
            } else {
                let need_full = sent_seq < guard.last_full_seq && !guard.last_full.is_empty();
                let full = need_full.then(|| Arc::clone(&guard.last_full));
                let delta = if (!need_full || guard.seq > guard.last_full_seq) && !guard.last_delta.is_empty() {
                    Some(Arc::clone(&guard.last_delta))
                } else {
                    None
                };
                Some((full, delta, guard.seq))
            }
        };
        match to_send {
            None => {
                if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Some((full, delta, next_seq)) => {
                if let Some(payload) = full {
                    if write_sse_event(&mut stream, &payload).is_err() {
                        break;
                    }
                }
                if let Some(payload) = delta {
                    if write_sse_event(&mut stream, &payload).is_err() {
                        break;
                    }
                }
                sent_seq = next_seq;
            }
        }
    }
}

struct Inner {
    config: EmbedConfig,
    config_error: Option<String>,
    timezone: String,
    snapshot: Arc<RouteSnapshot>,
    last_emitted_snapshot: Option<Arc<RouteSnapshot>>,
    pending_route_emit: bool,
    service: Option<Arc<Service>>,
    stream_server: Option<Arc<EmbedStreamServer>>,
    stop: Arc<AtomicBool>,
    visible_flag: Arc<AtomicBool>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    generation: u64,
    /// `consumer_id -> visible`
    consumers: HashMap<String, bool>,
}

/// 面向宿主应用的嵌入式 Magpie HUD 运行时：
/// - 默认未启动任何后台线程（懒启动）；
/// - 首个消费者 `acquire` 时启动 `hud_core::Service`；
/// - 所有消费者都不可见时自动切入 `PowerMode::Background` 并静默推送；
/// - 最后一个消费者 `release` 或宿主退出时立即停止 `Service` 释放资源。
pub struct EmbedRuntime {
    inner: Arc<Mutex<Inner>>,
    emit: EmitFn,
}

impl EmbedRuntime {
    pub fn new(emit: EmitFn) -> Arc<Self> {
        let (config, config_error) = EmbedConfig::load_default();
        let snapshot = Arc::new(empty_snapshot(&config, config_error.clone()));
        Arc::new(Self {
            inner: Arc::new(Mutex::new(Inner {
                config,
                config_error,
                timezone: paths::local_timezone(),
                snapshot,
                last_emitted_snapshot: None,
                pending_route_emit: false,
                service: None,
                stream_server: None,
                stop: Arc::new(AtomicBool::new(true)),
                visible_flag: Arc::new(AtomicBool::new(false)),
                wake: Arc::new((Mutex::new(0), Condvar::new())),
                generation: 0,
                consumers: HashMap::new(),
            })),
            emit,
        })
    }

    /// 登记消费者；若采集服务尚未运行则立即懒启动。
    pub fn acquire(self: &Arc<Self>, consumer_id: String, visible: bool) -> Value {
        let mut start_args = None;
        let mut power_update = None;
        let mut wake = None;
        let mut flush_emit = None;

        {
            let mut inner = self.lock();
            inner.consumers.insert(consumer_id, visible);
            let any_visible = inner.consumers.values().any(|&v| v);
            let prev_visible = inner.visible_flag.swap(any_visible, Ordering::AcqRel);

            if inner.service.is_none() {
                let (config, config_error) = EmbedConfig::load_default();
                inner.config = config;
                inner.config_error = config_error;
                inner.timezone = paths::local_timezone();
                inner.generation = inner.generation.wrapping_add(1);
                inner.last_emitted_snapshot = None;
                inner.pending_route_emit = false;
                inner.stop = Arc::new(AtomicBool::new(false));
                inner.snapshot = Arc::new(empty_snapshot(&inner.config, inner.config_error.clone()));
                if inner.stream_server.is_none() {
                    inner.stream_server = EmbedStreamServer::start();
                }
                start_args = Some((
                    inner.config.clone(),
                    inner.generation,
                    inner.stop.clone(),
                    inner.visible_flag.clone(),
                    inner.wake.clone(),
                    any_visible,
                ));
            } else {
                if prev_visible != any_visible {
                    wake = Some(inner.wake.clone());
                    power_update = inner.service.clone().map(|s| (s, any_visible));
                    if any_visible && inner.pending_route_emit {
                        flush_emit = prepare_route_emit(&mut inner, any_visible);
                    }
                }
            }
        }

        if let Some((config, generation, stop, visible_flag, wake, any_visible)) = start_args {
            self.spawn_collector(config, generation, stop, visible_flag, wake, any_visible);
        }
        if let Some(wake) = wake {
            notify_wake(&wake);
        }
        if let Some((service, any_visible)) = power_update {
            service.set_power_mode(if any_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });
        }
        if let Some((snapshot, omit_heavy)) = flush_emit {
            self.deliver_route_update(&snapshot, omit_heavy);
        }

        self.startup_state()
    }

    /// 更新指定消费者的可见性，联动采集服务功耗档位与推送静默。
    pub fn set_visibility(&self, consumer_id: &str, visible: bool) {
        let (changed, any_visible, service, wake, flush_emit) = {
            let mut inner = self.lock();
            if let Some(slot) = inner.consumers.get_mut(consumer_id) {
                if *slot == visible {
                    return;
                }
                *slot = visible;
            } else {
                return;
            }
            let any_visible = inner.consumers.values().any(|&v| v);
            let prev_visible = inner.visible_flag.swap(any_visible, Ordering::AcqRel);
            let changed = prev_visible != any_visible;
            let flush_emit = if changed && any_visible && inner.pending_route_emit {
                prepare_route_emit(&mut inner, true)
            } else {
                None
            };
            (
                changed,
                any_visible,
                inner.service.clone(),
                inner.wake.clone(),
                flush_emit,
            )
        };

        if changed {
            notify_wake(&wake);
            if let Some(service) = service {
                service.set_power_mode(if any_visible {
                    PowerMode::Active
                } else {
                    PowerMode::Background
                });
            }
            (self.emit)(EVENT_VISIBILITY, json!({ "visible": any_visible }));
        }
        if let Some((snapshot, omit_heavy)) = flush_emit {
            self.deliver_route_update(&snapshot, omit_heavy);
        }
    }

    /// 注销消费者；若已无活跃消费者则立即停止采集服务并释放资源。
    pub fn release(&self, consumer_id: &str) {
        let (service_to_stop, stream_to_stop, power_update, wake) = {
            let mut inner = self.lock();
            inner.consumers.remove(consumer_id);
            if inner.consumers.is_empty() {
                inner.stop.store(true, Ordering::Release);
                inner.visible_flag.store(false, Ordering::Release);
                inner.generation = inner.generation.wrapping_add(1);
                inner.last_emitted_snapshot = None;
                inner.pending_route_emit = false;
                let service = inner.service.take();
                let stream = inner.stream_server.take();
                (service, stream, None, Some(inner.wake.clone()))
            } else {
                let any_visible = inner.consumers.values().any(|&v| v);
                let prev_visible = inner.visible_flag.swap(any_visible, Ordering::AcqRel);
                let power_update = if prev_visible != any_visible {
                    inner.service.clone().map(|s| (s, any_visible))
                } else {
                    None
                };
                let wake = if prev_visible != any_visible {
                    Some(inner.wake.clone())
                } else {
                    None
                };
                (None, None, power_update, wake)
            }
        };

        if let Some(wake) = wake {
            notify_wake(&wake);
        }
        if let Some((service, any_visible)) = power_update {
            service.set_power_mode(if any_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });
        }
        if let Some(stream) = stream_to_stop {
            stream.stop();
        }
        if let Some(service) = service_to_stop {
            std::thread::spawn(move || service.stop());
        }
    }

    /// 宿主退出时强制停止采集服务。
    pub fn stop_all(&self) {
        let (service, stream, wake) = {
            let mut inner = self.lock();
            inner.consumers.clear();
            inner.stop.store(true, Ordering::Release);
            inner.visible_flag.store(false, Ordering::Release);
            inner.generation = inner.generation.wrapping_add(1);
            (inner.service.take(), inner.stream_server.take(), inner.wake.clone())
        };
        notify_wake(&wake);
        if let Some(stream) = stream {
            stream.stop();
        }
        if let Some(service) = service {
            service.stop();
        }
    }

    pub fn active_consumers(&self) -> usize {
        self.lock().consumers.len()
    }

    /// 返回当前启动快照（与 `magpie-hud` 桌面端 `startup_state` 结构兼容）。
    pub fn startup_state(&self) -> Value {
        let inner = self.lock();
        let visible = inner.visible_flag.load(Ordering::Acquire);
        let stream_url = inner
            .stream_server
            .as_ref()
            .map(|s| Value::String(s.url().to_string()))
            .unwrap_or(Value::Null);
        json!({
            "snapshot": &*inner.snapshot,
            "pinned": false,
            "visible": visible,
            "timezone": inner.timezone,
            "serverNow": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "embed": true,
            "streamUrl": stream_url,
        })
    }

    fn deliver_route_update(&self, snapshot: &RouteSnapshot, omit_heavy: bool) {
        let stream = self.lock().stream_server.clone();
        if let Some(server) = stream.as_ref() {
            let json = route_update_json(snapshot, omit_heavy);
            server.publish(json, !omit_heavy);
            if server.has_clients() {
                return;
            }
        }
        (self.emit)(
            EVENT_ROUTE_UPDATE,
            route_update_payload(snapshot, omit_heavy),
        );
    }

    /// 执行只读数据查询（同步阻塞，调用方应在工作线程或 `spawn_blocking` 中调用）。
    pub fn query(&self, command: &str, args: Value) -> Result<Value, String> {
        let mapped = match command {
            "query_usage_details" => "query_usage_details_overview",
            other => other,
        };
        let service = self.lock().service.clone();
        let Some(service) = service else {
            return Err("Magpie HUD 采集尚未就绪，请稍后重试".into());
        };
        service.query(mapped, args)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spawn_collector(
        self: &Arc<Self>,
        config: EmbedConfig,
        generation: u64,
        stop: Arc<AtomicBool>,
        visible_flag: Arc<AtomicBool>,
        wake: Arc<(Mutex<u64>, Condvar)>,
        initial_visible: bool,
    ) {
        let runtime = Arc::clone(self);
        std::thread::spawn(move || {
            let service = Service::start(config.to_service_config());
            {
                let mut inner = runtime.lock();
                if inner.generation != generation || stop.load(Ordering::Acquire) {
                    drop(inner);
                    service.stop();
                    return;
                }
                inner.service = Some(service.clone());
            }
            service.set_power_mode(if initial_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });

            let mut previous_rev = None;
            let mut last_emit_at: Option<Instant> = None;
            while !stop.load(Ordering::Acquire) {
                if !visible_flag.load(Ordering::Acquire)
                    && !wait_visible_or_stop(&wake, &stop, &visible_flag)
                {
                    break;
                }
                if let Some(mut current) =
                    service.wait_snapshot_if_changed(previous_rev, Duration::from_millis(500))
                {
                    // 高频 trace / 日志变更合并到 200ms 窗口，避免单秒 10+ 次全量序列化与渲染风暴。
                    if let Some(prev_at) = last_emit_at {
                        let elapsed = prev_at.elapsed();
                        if elapsed < EMBED_EMIT_MIN_INTERVAL {
                            let deadline = prev_at + EMBED_EMIT_MIN_INTERVAL;
                            while !stop.load(Ordering::Acquire) {
                                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                                    break;
                                };
                                if let Some(newer) =
                                    service.wait_snapshot_if_changed(Some(current.revision), left)
                                {
                                    current = newer;
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                    previous_rev = Some(current.revision);
                    let mut snapshot = (*current).clone();
                    let route_emit = {
                        let mut inner = runtime.lock();
                        if inner.generation != generation {
                            break;
                        }
                        snapshot.revision = inner.snapshot.revision + 1;
                        if inner.config_error.is_some() {
                            snapshot.error = inner.config_error.clone();
                        }
                        inner.snapshot = Arc::new(snapshot);
                        let visible = inner.visible_flag.load(Ordering::Acquire);
                        prepare_route_emit(&mut inner, visible)
                    };
                    if let Some((snapshot, omit_heavy)) = route_emit {
                        last_emit_at = Some(Instant::now());
                        runtime.deliver_route_update(&snapshot, omit_heavy);
                    }
                }
            }
            service.stop();
        });
    }
}

fn empty_snapshot(config: &EmbedConfig, error: Option<String>) -> RouteSnapshot {
    UsageLedger::new(chrono::Local::now().date_naive()).snapshot(&config.magpie_host, "waiting", error)
}

fn heavy_ledger_unchanged(prev: &RouteSnapshot, cur: &RouteSnapshot) -> bool {
    prev.date == cur.date
        && prev.ledger_revision == cur.ledger_revision
        && prev.model_usage == cur.model_usage
        && prev.recent_requests == cur.recent_requests
        && prev.caller_key_names == cur.caller_key_names
        && prev.model_prices == cur.model_prices
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RouteDeltaPayload<'a> {
    revision: u64,
    ledger_revision: u64,
    date: &'a str,
    earliest_date: &'a str,
    state: &'a str,
    watch_label: &'a str,
    magpie_host: &'a str,
    sessions: &'a [hud_core::usage::SessionView],
    #[serde(skip_serializing_if = "is_zero_usize")]
    total_sessions: usize,
    #[serde(skip_serializing_if = "<[hud_core::live::DecisionView]>::is_empty")]
    decisions: &'a [hud_core::live::DecisionView],
    daily: &'a hud_core::usage::DailyStats,
    agent_stats: &'a [hud_core::usage::AgentStats],
    quotas: &'a [hud_core::telemetry::Quota],
    quota_error: &'a Option<String>,
    cost_error: &'a Option<String>,
    notes: &'a [hud_core::usage::Note; 2],
    error: &'a Option<String>,
    ledger_unchanged: bool,
}

impl<'a> RouteDeltaPayload<'a> {
    fn from_snapshot(s: &'a RouteSnapshot) -> Self {
        Self {
            revision: s.revision,
            ledger_revision: s.ledger_revision,
            date: &s.date,
            earliest_date: &s.earliest_date,
            state: &s.state,
            watch_label: &s.watch_label,
            magpie_host: &s.magpie_host,
            sessions: &s.sessions,
            total_sessions: s.total_sessions,
            decisions: &s.decisions,
            daily: &s.daily,
            agent_stats: &s.agent_stats,
            quotas: &s.quotas,
            quota_error: &s.quota_error,
            cost_error: &s.cost_error,
            notes: &s.notes,
            error: &s.error,
            ledger_unchanged: true,
        }
    }
}

fn route_update_json(snapshot: &RouteSnapshot, omit_heavy_ledger: bool) -> String {
    if omit_heavy_ledger {
        serde_json::to_string(&RouteDeltaPayload::from_snapshot(snapshot))
            .unwrap_or_else(|_| "null".into())
    } else {
        serde_json::to_string(snapshot).unwrap_or_else(|_| "null".into())
    }
}

fn route_update_payload(snapshot: &RouteSnapshot, omit_heavy_ledger: bool) -> Value {
    if omit_heavy_ledger {
        serde_json::to_value(RouteDeltaPayload::from_snapshot(snapshot)).unwrap_or(Value::Null)
    } else {
        serde_json::to_value(snapshot).unwrap_or(Value::Null)
    }
}

fn prepare_route_emit(inner: &mut Inner, visible: bool) -> Option<(Arc<RouteSnapshot>, bool)> {
    if !visible {
        inner.pending_route_emit = true;
        return None;
    }
    inner.pending_route_emit = false;
    let current = Arc::clone(&inner.snapshot);
    let omit_heavy = inner
        .last_emitted_snapshot
        .as_deref()
        .is_some_and(|prev| heavy_ledger_unchanged(prev, &current));
    inner.last_emitted_snapshot = Some(Arc::clone(&current));
    Some((current, omit_heavy))
}

fn notify_wake(wake: &(Mutex<u64>, Condvar)) {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    wake.1.notify_all();
}

fn wait_visible_or_stop(
    wake: &(Mutex<u64>, Condvar),
    stop: &AtomicBool,
    visible: &AtomicBool,
) -> bool {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    while !stop.load(Ordering::Acquire) && !visible.load(Ordering::Acquire) {
        seq = wake.1.wait(seq).unwrap_or_else(|e| e.into_inner());
    }
    !stop.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_update_payload_omits_heavy_fields_when_unchanged() {
        let mut snap = RouteSnapshot {
            revision: 1,
            ledger_revision: 5,
            date: "2026-12-12".into(),
            ..Default::default()
        };
        snap.caller_key_names.insert("k".into(), "demo".into());

        let full = route_update_payload(&snap, false);
        assert!(full.get("ledgerUnchanged").is_none());
        assert_eq!(full["callerKeyNames"]["k"], "demo");

        let delta = route_update_payload(&snap, true);
        assert_eq!(delta["ledgerUnchanged"], Value::Bool(true));
        assert!(delta.get("callerKeyNames").is_none());
        assert!(delta.get("modelUsage").is_none());
        assert!(delta.get("recentRequests").is_none());
        assert!(delta.get("modelPrices").is_none());
        assert_eq!(delta["revision"], Value::from(1));
    }

    #[test]
    fn embed_stream_server_delivers_sse_and_rejects_bad_token() {
        let server = EmbedStreamServer::start().expect("SSE server should bind");
        server.publish(r#"{"revision":1}"#.into(), true);
        let url = server.url();
        let (_, path_q) = url.split_once("127.0.0.1:").unwrap();
        let (port_str, target) = path_q.split_once('/').unwrap();
        let port: u16 = port_str.parse().unwrap();

        // 错误 token 返回 403
        let mut bad = TcpStream::connect(("127.0.0.1", port)).unwrap();
        bad.write_all(b"GET /events?token=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut bad_buf = [0u8; 64];
        let n = bad.read(&mut bad_buf).unwrap();
        assert!(std::str::from_utf8(&bad_buf[..n]).unwrap().contains("403"));

        // 正确 token 收到 SSE 初始快照
        let mut ok = TcpStream::connect(("127.0.0.1", port)).unwrap();
        ok.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        ok.write_all(req.as_bytes()).unwrap();
        let mut buf = [0u8; 512];
        let mut collected = String::new();
        for _ in 0..4 {
            let got = ok.read(&mut buf).unwrap_or(0);
            if got == 0 {
                break;
            }
            collected.push_str(std::str::from_utf8(&buf[..got]).unwrap_or(""));
            if collected.contains("{\"revision\":1}") {
                break;
            }
        }
        assert!(collected.contains("text/event-stream"));
        assert!(collected.contains("event: snapshot"));
        assert!(collected.contains("{\"revision\":1}"));
        assert!(server.has_clients());
        drop(ok);
        server.stop();
    }

    #[test]
    fn runtime_starts_lazily_and_tracks_consumers() {
        let rt = EmbedRuntime::new(Arc::new(|_, _| {}));
        assert_eq!(rt.active_consumers(), 0);
        let state = rt.startup_state();
        assert_eq!(state["embed"], Value::Bool(true));
        assert!(rt.query("query_date_stats", json!({"date": "2026-12-12"})).is_err());
    }
}
