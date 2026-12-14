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
    io::{ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub const EVENT_ROUTE_UPDATE: &str = "magpie-hud:route-update";
pub const EVENT_VISIBILITY: &str = "magpie-hud:visibility";

const EMBED_EMIT_MIN_INTERVAL: Duration = Duration::from_millis(200);
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
const SSE_MAX_CONNECTIONS: usize = 16;
const SSE_MAX_HEADER_BYTES: usize = 4096;
const SSE_HANDSHAKE_DEADLINE: Duration = Duration::from_secs(2);

pub type EmitFn = Arc<dyn Fn(&str, Value) + Send + Sync + 'static>;

struct StreamHub {
    stopped: bool,
    seq: u64,
    latest_revision: u64,
    latest_snapshot: Option<Arc<RouteSnapshot>>,
    last_delta_seq: u64,
    last_delta_ledger_key: Option<(String, u64)>,
    last_delta_json: Option<Arc<String>>,
    next_conn_id: u64,
    live_streams: HashMap<u64, TcpStream>,
}

struct EmbedStreamServer {
    addr: SocketAddr,
    url: String,
    hub: Arc<(Mutex<StreamHub>, Condvar)>,
    sse_clients: Arc<AtomicUsize>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl EmbedStreamServer {
    fn start() -> Option<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let addr = listener.local_addr().ok()?;
        let token = generate_stream_token()?;
        let url = format!("http://127.0.0.1:{}/events?token={}", addr.port(), token);
        let hub = Arc::new((
            Mutex::new(StreamHub {
                stopped: false,
                seq: 0,
                latest_revision: 0,
                latest_snapshot: None,
                last_delta_seq: 0,
                last_delta_ledger_key: None,
                last_delta_json: None,
                next_conn_id: 1,
                live_streams: HashMap::new(),
            }),
            Condvar::new(),
        ));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let sse_clients = Arc::new(AtomicUsize::new(0));
        let h_clone = Arc::clone(&hub);
        let c_clone = Arc::clone(&sse_clients);
        let handle = std::thread::Builder::new()
            .name("magpie-embed-sse".into())
            .spawn(move || accept_loop(listener, token, h_clone, active_conns, c_clone))
            .ok()?;
        Some(Arc::new(Self {
            addr,
            url,
            hub,
            sse_clients,
            accept_thread: Mutex::new(Some(handle)),
        }))
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn client_count(&self) -> usize {
        self.sse_clients.load(Ordering::Acquire)
    }

    fn publish(&self, snapshot: Arc<RouteSnapshot>, omit_heavy: bool) {
        let has_clients = self.sse_clients.load(Ordering::Acquire) > 0;
        let prebuilt_delta = if has_clients && omit_heavy {
            Some(Arc::new(route_update_json(&snapshot, true)))
        } else {
            None
        };
        let (lock, cv) = &*self.hub;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped {
            return;
        }
        // 单调 revision 防护，确保并发情况下不会用旧快照倒退缓存。
        if guard.latest_snapshot.is_some() && snapshot.revision <= guard.latest_revision {
            return;
        }
        guard.seq = guard.seq.wrapping_add(1).max(1);
        guard.latest_revision = snapshot.revision;
        let ledger_key = (snapshot.date.clone(), snapshot.ledger_revision);
        guard.latest_snapshot = Some(snapshot);
        if omit_heavy {
            guard.last_delta_seq = guard.seq;
            guard.last_delta_ledger_key = Some(ledger_key);
            guard.last_delta_json = prebuilt_delta;
        } else {
            guard.last_delta_seq = 0;
            guard.last_delta_ledger_key = None;
            guard.last_delta_json = None;
        }
        cv.notify_all();
    }

    fn stop(&self) {
        let streams_to_close: Vec<TcpStream> = {
            let (lock, cv) = &*self.hub;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            let streams = guard.live_streams.drain().map(|(_, s)| s).collect();
            cv.notify_all();
            streams
        };
        for stream in streams_to_close {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(120));
        if let Some(handle) = self
            .accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn generate_stream_token() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(out)
}

fn try_acquire_conn_slot(counter: &AtomicUsize, limit: usize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= limit {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(next) => current = next,
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    token: String,
    hub: Arc<(Mutex<StreamHub>, Condvar)>,
    active_conns: Arc<AtomicUsize>,
    sse_clients: Arc<AtomicUsize>,
) {
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if hub.0.lock().unwrap_or_else(|e| e.into_inner()).stopped {
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
                if !try_acquire_conn_slot(&active_conns, SSE_MAX_CONNECTIONS) {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let token = token.clone();
                let hub_c = Arc::clone(&hub);
                let active_c = Arc::clone(&active_conns);
                let clients_c = Arc::clone(&sse_clients);
                let spawned = std::thread::Builder::new()
                    .name("magpie-embed-sse-client".into())
                    .spawn(move || handle_sse_client(stream, &token, hub_c, active_c, clients_c));
                if spawned.is_err() {
                    active_conns.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(err) => {
                if hub.0.lock().unwrap_or_else(|e| e.into_inner()).stopped {
                    break;
                }
                match err.kind() {
                    ErrorKind::Interrupted
                    | ErrorKind::WouldBlock
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionReset => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    origin: Option<String>,
}

fn read_http_request(stream: &mut TcpStream) -> Option<ParsedHttpRequest> {
    let deadline = Instant::now() + SSE_HANDSHAKE_DEADLINE;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return None;
        };
        let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_millis(500))));
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => {
                let take = n.min(SSE_MAX_HEADER_BYTES.saturating_sub(buf.len()));
                buf.extend_from_slice(&chunk[..take]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                if buf.len() >= SSE_MAX_HEADER_BYTES {
                    return None;
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let text = std::str::from_utf8(&buf).ok()?;
    let mut lines = text.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut origin = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("origin") {
                origin = Some(v.trim().to_string());
            }
        }
    }
    Some(ParsedHttpRequest {
        method,
        target,
        origin,
    })
}

fn is_allowed_origin(origin: &str) -> bool {
    if origin == "null" {
        return true;
    }
    let lower = origin.to_ascii_lowercase();
    lower == "tauri://localhost"
        || lower == "http://tauri.localhost"
        || lower == "https://tauri.localhost"
        || lower == "http://localhost"
        || lower == "http://127.0.0.1"
        || lower.starts_with("http://localhost:")
        || lower.starts_with("http://127.0.0.1:")
        || lower.starts_with("http://tauri.localhost:")
        || lower.starts_with("https://tauri.localhost:")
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
        .any(|(k, v)| k == "token" && constant_time_eq(v.as_bytes(), expected.as_bytes()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_sse_event(stream: &mut TcpStream, data: &str) -> std::io::Result<()> {
    stream.write_all(b"event: snapshot\ndata: ")?;
    stream.write_all(data.as_bytes())?;
    stream.write_all(b"\n\n")?;
    stream.flush()
}

struct CounterGuard(Arc<AtomicUsize>);
impl Drop for CounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct LiveStreamGuard {
    hub: Arc<(Mutex<StreamHub>, Condvar)>,
    conn_id: u64,
}
impl Drop for LiveStreamGuard {
    fn drop(&mut self) {
        let mut guard = self.hub.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.live_streams.remove(&self.conn_id);
    }
}

fn handle_sse_client(
    mut stream: TcpStream,
    expected_token: &str,
    hub: Arc<(Mutex<StreamHub>, Condvar)>,
    active_conns: Arc<AtomicUsize>,
    sse_clients: Arc<AtomicUsize>,
) {
    let _active_guard = CounterGuard(active_conns);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let Some(req) = read_http_request(&mut stream) else {
        return;
    };
    let cors_header = match req.origin.as_deref() {
        Some(origin) if is_allowed_origin(origin) => {
            format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n")
        }
        Some(_) => {
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        None => String::new(),
    };
    if req.method == "OPTIONS" {
        let resp = format!(
            "HTTP/1.1 204 No Content\r\n{cors_header}Access-Control-Allow-Methods: GET, OPTIONS\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }
    if req.method != "GET" {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    if !token_matches(&req.target, expected_token) {
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\n{cors_header}Connection: keep-alive\r\n\r\n"
    );
    if stream.write_all(headers.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let conn_id = {
        let mut guard = hub.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped {
            return;
        }
        let id = guard.next_conn_id;
        guard.next_conn_id = guard.next_conn_id.wrapping_add(1).max(1);
        if let Ok(dup) = stream.try_clone() {
            guard.live_streams.insert(id, dup);
        }
        id
    };
    let _stream_guard = LiveStreamGuard {
        hub: Arc::clone(&hub),
        conn_id,
    };
    sse_clients.fetch_add(1, Ordering::AcqRel);
    let _client_guard = CounterGuard(sse_clients);

    let mut sent_seq = 0u64;
    let mut client_ledger_key: Option<(String, u64)> = None;
    let (lock, cv) = &*hub;
    loop {
        enum NextFrame {
            Ping,
            Delta(Arc<String>, u64),
            Full(Arc<RouteSnapshot>, u64),
        }
        let frame = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.stopped && (guard.seq == sent_seq || guard.latest_snapshot.is_none()) {
                let (next, _) = cv
                    .wait_timeout(guard, SSE_HEARTBEAT_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
            if guard.stopped {
                break;
            }
            if guard.seq == sent_seq {
                NextFrame::Ping
            } else if let Some(latest) = guard.latest_snapshot.as_ref() {
                let latest_key = (latest.date.clone(), latest.ledger_revision);
                let can_delta = sent_seq > 0
                    && client_ledger_key.as_ref() == Some(&latest_key)
                    && guard.last_delta_seq == guard.seq
                    && guard.last_delta_ledger_key.as_ref() == Some(&latest_key);
                if can_delta {
                    if let Some(delta_json) = guard.last_delta_json.as_ref() {
                        NextFrame::Delta(Arc::clone(delta_json), guard.seq)
                    } else {
                        NextFrame::Delta(Arc::new(route_update_json(latest, true)), guard.seq)
                    }
                } else {
                    NextFrame::Full(Arc::clone(latest), guard.seq)
                }
            } else {
                NextFrame::Ping
            }
        };
        match frame {
            NextFrame::Ping => {
                if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            NextFrame::Delta(payload, next_seq) => {
                if write_sse_event(&mut stream, &payload).is_err() {
                    break;
                }
                sent_seq = next_seq;
            }
            NextFrame::Full(snapshot, next_seq) => {
                let payload = route_update_json(&snapshot, false);
                if write_sse_event(&mut stream, &payload).is_err() {
                    break;
                }
                client_ledger_key = Some((snapshot.date.clone(), snapshot.ledger_revision));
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
    publish_lock: Mutex<()>,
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
            publish_lock: Mutex::new(()),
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
                inner.snapshot =
                    Arc::new(empty_snapshot(&inner.config, inner.config_error.clone()));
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
            } else if prev_visible != any_visible {
                wake = Some(inner.wake.clone());
                power_update = inner.service.clone().map(|s| (s, any_visible));
                if any_visible && inner.pending_route_emit {
                    flush_emit = prepare_route_emit(&mut inner, any_visible);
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
        if let Some((generation, snapshot, omit_heavy)) = flush_emit {
            self.deliver_route_update(generation, snapshot, omit_heavy);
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
        if let Some((generation, snapshot, omit_heavy)) = flush_emit {
            self.deliver_route_update(generation, snapshot, omit_heavy);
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
            (
                inner.service.take(),
                inner.stream_server.take(),
                inner.wake.clone(),
            )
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

    fn deliver_route_update(
        &self,
        generation: u64,
        snapshot: Arc<RouteSnapshot>,
        omit_heavy: bool,
    ) {
        // 串行化发布阶段，保证多入口（恢复可见性与采集线程）按序发布且不跨 generation 串流。
        let _publish_guard = self.publish_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (stream, visible_consumers) = {
            let inner = self.lock();
            if inner.generation != generation {
                return;
            }
            let visible_count = inner.consumers.values().filter(|&&v| v).count();
            (inner.stream_server.clone(), visible_count)
        };
        if let Some(server) = stream.as_ref() {
            server.publish(Arc::clone(&snapshot), omit_heavy);
            // 仅当全部可见消费者均已建立 SSE 连接时才省略宿主 IPC 回退，避免多消费者混合模式饿死 IPC 端。
            if visible_consumers > 0 && server.client_count() >= visible_consumers {
                return;
            }
        }
        (self.emit)(
            EVENT_ROUTE_UPDATE,
            route_update_payload(&snapshot, omit_heavy),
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
                                let Some(left) = deadline.checked_duration_since(Instant::now())
                                else {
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
                    if let Some((emit_gen, snapshot, omit_heavy)) = route_emit {
                        last_emit_at = Some(Instant::now());
                        runtime.deliver_route_update(emit_gen, snapshot, omit_heavy);
                    }
                }
            }
            service.stop();
        });
    }
}

fn empty_snapshot(config: &EmbedConfig, error: Option<String>) -> RouteSnapshot {
    UsageLedger::new(chrono::Local::now().date_naive()).snapshot(
        &config.magpie_host,
        "waiting",
        error,
    )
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

fn prepare_route_emit(inner: &mut Inner, visible: bool) -> Option<(u64, Arc<RouteSnapshot>, bool)> {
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
    Some((inner.generation, current, omit_heavy))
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
    }

    #[test]
    fn embed_stream_server_delivers_atomic_full_handles_split_request_and_checks_origin_and_token()
    {
        let server = EmbedStreamServer::start().expect("stream server starts");
        let mut snap1 = RouteSnapshot {
            revision: 1,
            ledger_revision: 1,
            date: "2026-12-14".into(),
            ..Default::default()
        };
        snap1.caller_key_names.insert("k1".into(), "alpha".into());
        server.publish(Arc::new(snap1), false);
        let mut snap2 = RouteSnapshot {
            revision: 2,
            ledger_revision: 1,
            date: "2026-12-14".into(),
            ..Default::default()
        };
        snap2.caller_key_names.insert("k1".into(), "alpha".into());
        server.publish(Arc::new(snap2), true);

        // 旧 revision 不得覆盖新快照。
        let stale = RouteSnapshot {
            revision: 1,
            ledger_revision: 1,
            date: "2026-12-14".into(),
            ..Default::default()
        };
        server.publish(Arc::new(stale), false);

        // 错误 token 返回 403。
        let mut bad = TcpStream::connect(server.addr).expect("connect bad token");
        bad.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        bad.write_all(b"GET /events?token=wrong HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut resp = [0u8; 128];
        let n = bad.read(&mut resp).unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 403"));

        // 外部网站 Origin 返回 403。
        let path_query = server
            .url()
            .strip_prefix(&format!("http://127.0.0.1:{}", server.addr.port()))
            .expect("path+query");
        let mut bad_origin = TcpStream::connect(server.addr).expect("connect bad origin");
        bad_origin
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        bad_origin
            .write_all(
                format!(
                    "GET {path_query} HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let n = bad_origin.read(&mut resp).unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 403"));

        // 分片 HTTP 请求 + 允许的本地 Origin 应正常建连，且首帧为原子全量 revision=2（含 callerKeyNames）。
        let mut ok = TcpStream::connect(server.addr).expect("connect good");
        ok.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let full_req = format!(
            "GET {path_query} HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://tauri.localhost\r\n\r\n"
        );
        ok.write_all(&full_req.as_bytes()[..10]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        ok.write_all(&full_req.as_bytes()[10..]).unwrap();
        let mut acc = Vec::new();
        let mut chunk = [0u8; 1024];
        while !String::from_utf8_lossy(&acc).contains("\n\n")
            || !String::from_utf8_lossy(&acc).contains("event: snapshot")
        {
            let m = ok.read(&mut chunk).unwrap();
            assert!(m > 0);
            acc.extend_from_slice(&chunk[..m]);
        }
        let body = String::from_utf8_lossy(&acc);
        assert!(body.contains("HTTP/1.1 200 OK"));
        assert!(body.contains("Access-Control-Allow-Origin: http://tauri.localhost"));
        assert!(body.contains("\"revision\":2"));
        assert!(body.contains("\"callerKeyNames\":{\"k1\":\"alpha\"}"));
        assert!(!body.contains("\"ledgerUnchanged\":true"));

        drop(ok);
        server.stop();
    }
}
