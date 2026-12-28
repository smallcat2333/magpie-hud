pub mod auth;

use auth::{Auth, SESSION_SECONDS};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{header, HeaderMap, StatusCode, Uri},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures_core::Stream;
use hud_core::service::{Service, ServiceConfig};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::sync::{watch, Semaphore};

#[derive(RustEmbed)]
#[folder = "../../ui/"]
struct Assets;

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub usage_jsonl_path: PathBuf,
    pub magpie_host: String,
    pub data_dir: PathBuf,

    pub public_url: Option<String>,

    pub timezone: Option<String>,

    pub caller_key_aliases: std::collections::BTreeMap<String, String>,
    /// Enable direct local collection of Antigravity Desktop / CLI transcripts.
    pub agy_enabled: bool,
    /// Optional custom Antigravity Desktop root (defaults to ~/.gemini/antigravity).
    pub agy_desktop_dir: Option<PathBuf>,
    /// Optional custom Antigravity CLI root (defaults to ~/.gemini/antigravity-cli).
    pub agy_cli_dir: Option<PathBuf>,
    /// Enable direct local collection of Codex Desktop / CLI sessions.
    pub codex_enabled: bool,
    /// Optional custom Codex home dir (defaults to $CODEX_HOME or ~/.codex).
    pub codex_dir: Option<PathBuf>,
    /// Enable direct local collection of Pi local sessions.
    pub pi_enabled: bool,
    /// Optional custom Pi agent dir (defaults to $PI_CODING_AGENT_DIR or ~/.pi/agent).
    pub pi_dir: Option<PathBuf>,
}
impl Default for ServerConfig {
    fn default() -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            listen: "127.0.0.1:3435".parse().unwrap(),
            usage_jsonl_path: home.join(".config/magpie/usage.jsonl"),
            magpie_host: "127.0.0.1:3425".into(),
            data_dir: home.join(".config/magpie-hud-server"),
            public_url: None,
            timezone: None,
            caller_key_aliases: Default::default(),
            agy_enabled: false,
            agy_desktop_dir: None,
            agy_cli_dir: None,
            codex_enabled: false,
            codex_dir: None,
            pi_enabled: false,
            pi_dir: None,
        }
    }
}
impl ServerConfig {
    pub fn validate(&self) -> Result<(), String> {
        hud_core::live::gateway_url(&self.magpie_host)?;
        if let Some(origin) = &self.public_url {
            let url = url::Url::parse(origin).map_err(|_| "publicUrl 格式无效")?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err("publicUrl 必须是无路径、凭据或查询参数的 HTTPS 站点地址".into());
            }
        }
        if !self.listen.ip().is_loopback() && self.public_url.is_none() {
            return Err("对外监听须配置 publicUrl 并通过 HTTPS 反向代理访问".into());
        }
        if !self.usage_jsonl_path.is_absolute() || !self.data_dir.is_absolute() {
            return Err("日志和数据目录必须使用绝对路径".into());
        }
        Ok(())
    }
}

struct PublishedFrame {
    revision: u64,
    #[allow(dead_code)]
    ledger_revision: u64,
    ledger_sig: u64,
    event_id: Arc<str>,
    full_json: Arc<str>,
    delta_json: Option<Arc<str>>,
    shutdown: bool,
}

impl PublishedFrame {
    fn empty() -> Self {
        Self {
            revision: 0,
            ledger_revision: 0,
            ledger_sig: 0,
            event_id: Arc::from(""),
            full_json: Arc::from(""),
            delta_json: None,
            shutdown: false,
        }
    }
}

struct LastPublishedHeavy {
    ledger_revision: u64,
    date: String,
    ledger_sig: u64,
    model_usage: Option<Value>,
    recent_requests: Option<Value>,
    caller_key_names: Option<Value>,
    model_prices: Option<Value>,
}

pub struct App {
    pub service: Arc<Service>,
    pub config: ServerConfig,
    pub auth: Auth,
    pub instance_id: String,
    pub boot_id: String,
    current: watch::Sender<Arc<PublishedFrame>>,
    last_heavy: Mutex<Option<LastPublishedHeavy>>,
    scrub_paths: Vec<String>,
    queries: Arc<Semaphore>,
    shutdown: AtomicBool,
}
impl App {
    pub fn start(config: ServerConfig) -> Result<Arc<Self>, String> {
        config.validate()?;
        auth::private_directory(&config.data_dir)?;
        let instance_path = config.data_dir.join("instance-id");
        let instance_id = match std::fs::read_to_string(&instance_path) {
            Ok(id) if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) => id,
            Ok(_) => return Err("HUD 实例标识无效，请恢复原数据目录".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                use std::io::Write;
                let id = auth::random_secret();
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(instance_path)
                    .map_err(|_| "无法创建 HUD 实例标识")?;
                file.write_all(id.as_bytes())
                    .map_err(|_| "无法写入 HUD 实例标识")?;
                id
            }
            Err(_) => return Err("无法读取 HUD 实例标识".into()),
        };
        let agy = hud_core::agy::AgyConfig::resolve(
            config.agy_enabled,
            config
                .agy_desktop_dir
                .as_deref()
                .and_then(|p| p.to_str())
                .unwrap_or(""),
            config
                .agy_cli_dir
                .as_deref()
                .and_then(|p| p.to_str())
                .unwrap_or(""),
        );
        let codex = hud_core::codex::CodexConfig::resolve(
            config.codex_enabled,
            config
                .codex_dir
                .as_deref()
                .and_then(|p| p.to_str())
                .unwrap_or(""),
        );
        let pi = hud_core::pi::PiConfig::resolve(
            config.pi_enabled,
            config
                .pi_dir
                .as_deref()
                .and_then(|p| p.to_str())
                .unwrap_or(""),
        );
        let service = Service::start(ServiceConfig {
            usage_path: config.usage_jsonl_path.clone(),
            magpie_host: config.magpie_host.clone(),
            cache_dir: config.data_dir.join("cache"),
            include_unassociated: true,
            history_scan_bytes: None,
            agy,
            codex,
            pi,
        });
        let scrub_paths: Vec<String> = [&config.usage_jsonl_path, &config.data_dir]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
            .collect();
        let (current, _) = watch::channel(Arc::new(PublishedFrame::empty()));
        let app = Arc::new(Self {
            auth: Auth::new(config.data_dir.clone()),
            config,
            service,
            instance_id,
            boot_id: auth::random_secret(),
            current,
            last_heavy: Mutex::new(None),
            scrub_paths,
            queries: Arc::new(Semaphore::new(8)),
            shutdown: AtomicBool::new(false),
        });
        app.publish();
        Ok(app)
    }

    pub fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.current.send(Arc::new(PublishedFrame {
            revision: 0,
            ledger_revision: 0,
            ledger_sig: 0,
            event_id: Arc::from(""),
            full_json: Arc::from(r#"{"shutdown":true}"#),
            delta_json: None,
            shutdown: true,
        }));
    }

    pub fn publish(&self) {
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        let previous_revision = {
            let current = self.current.borrow();
            (!current.full_json.is_empty()).then_some(current.revision)
        };
        let Some(snapshot) = self.service.snapshot_if_changed(previous_revision) else {
            return;
        };
        self.publish_snapshot(snapshot.as_ref());
    }

    pub fn publish_snapshot(&self, snapshot: &hud_core::usage::RouteSnapshot) {
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        let revision = snapshot.revision;
        let ledger_revision = snapshot.ledger_revision;
        let date = snapshot.date.clone();
        let mut value = serde_json::to_value(snapshot).unwrap_or(Value::Null);
        self.scrub(&mut value);

        let collected_at = chrono::Utc::now().to_rfc3339();
        let server_now = chrono::Local::now().to_rfc3339();
        let timezone = self
            .config
            .timezone
            .clone()
            .unwrap_or_else(hud_core::paths::local_timezone);

        let mut last_heavy = self.last_heavy.lock().unwrap_or_else(|e| e.into_inner());
        let (ledger_sig, unchanged) = if let Value::Object(map) = &value {
            let model_usage = map.get("modelUsage");
            let recent_requests = map.get("recentRequests");
            let caller_key_names = map.get("callerKeyNames");
            let model_prices = map.get("modelPrices");
            let is_unchanged = last_heavy.as_ref().is_some_and(|prev| {
                prev.ledger_revision == ledger_revision
                    && prev.date == date
                    && prev.model_usage.as_ref() == model_usage
                    && prev.recent_requests.as_ref() == recent_requests
                    && prev.caller_key_names.as_ref() == caller_key_names
                    && prev.model_prices.as_ref() == model_prices
            });
            if is_unchanged {
                (last_heavy.as_ref().unwrap().ledger_sig, true)
            } else {
                let next_sig = last_heavy
                    .as_ref()
                    .map_or(1, |prev| prev.ledger_sig.wrapping_add(1));
                *last_heavy = Some(LastPublishedHeavy {
                    ledger_revision,
                    date,
                    ledger_sig: next_sig,
                    model_usage: model_usage.cloned(),
                    recent_requests: recent_requests.cloned(),
                    caller_key_names: caller_key_names.cloned(),
                    model_prices: model_prices.cloned(),
                });
                (next_sig, false)
            }
        } else {
            let next_sig = last_heavy
                .as_ref()
                .map_or(1, |prev| prev.ledger_sig.wrapping_add(1));
            *last_heavy = None;
            (next_sig, false)
        };

        let mut envelope = json!({
            "instanceId": self.instance_id,
            "bootId": self.boot_id,
            "revision": revision,
            "collectedAt": collected_at,
            "serverNow": server_now,
            "timezone": timezone,
            "snapshot": value,
        });
        let full_json: Arc<str> = Arc::from(envelope.to_string());

        let delta_json = if unchanged {
            if let Some(Value::Object(snap_map)) = envelope.get_mut("snapshot") {
                snap_map.remove("modelUsage");
                snap_map.remove("recentRequests");
                snap_map.remove("callerKeyNames");
                snap_map.remove("modelPrices");
                snap_map.insert("ledgerUnchanged".into(), Value::Bool(true));
                Some(Arc::from(envelope.to_string()))
            } else {
                None
            }
        } else {
            None
        };

        let event_id: Arc<str> = Arc::from(format!("{}:{}", self.boot_id, revision));
        self.current.send_replace(Arc::new(PublishedFrame {
            revision,
            ledger_revision,
            ledger_sig,
            event_id,
            full_json,
            delta_json,
            shutdown: false,
        }));
    }
    fn scrub(&self, value: &mut Value) {
        fn ends_with_error(key: &str) -> bool {
            let bytes = key.as_bytes();
            bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b"error")
        }
        fn collect(value: &Value, errors: &mut Vec<String>) {
            match value {
                Value::Object(map) => {
                    for (key, value) in map {
                        if ends_with_error(key) {
                            if let Some(text) = value.as_str().filter(|s| !s.is_empty()) {
                                if !errors.iter().any(|old| old == text) {
                                    errors.push(text.into());
                                }
                            }
                        }
                        collect(value, errors);
                    }
                }
                Value::Array(values) => {
                    for value in values {
                        collect(value, errors);
                    }
                }
                _ => {}
            }
        }
        let mut errors = Vec::new();
        collect(value, &mut errors);
        self.scrub_value(value, &errors);
    }
    fn scrub_value(&self, value: &mut Value, errors: &[String]) {
        fn ends_with_error(key: &str) -> bool {
            let bytes = key.as_bytes();
            bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b"error")
        }
        let has_aliases = !self.config.caller_key_aliases.is_empty();
        match value {
            Value::Object(map) => {
                if has_aliases {
                    if let Some(name) = map
                        .get("callerKeyId")
                        .and_then(Value::as_str)
                        .and_then(|id| self.config.caller_key_aliases.get(id))
                        .cloned()
                    {
                        map.insert("callerKeyName".into(), Value::String(name));
                    }
                    if let Some(Value::Object(names)) = map.get_mut("callerKeyNames") {
                        for (id, alias) in &self.config.caller_key_aliases {
                            if let Some(slot) = names.get_mut(id) {
                                *slot = Value::String(alias.clone());
                            }
                        }
                    }
                }

                for (key, value) in map.iter_mut() {
                    if let Value::String(text) = value {
                        if ends_with_error(key) {
                            *text = "采集或查询暂时不可用，请检查 Magpie 状态".into();
                        } else {
                            if !errors.is_empty() && (key == "text" || key == "detail") {
                                for error in errors {
                                    if text.contains(error.as_str()) {
                                        *text = text.replace(error, "请求失败（上游详情已隐藏）");
                                    }
                                }
                            }
                            for path in &self.scrub_paths {
                                if text.contains(path.as_str()) {
                                    *text = text.replace(path.as_str(), "[服务器数据]");
                                }
                            }
                        }
                    } else {
                        self.scrub_value(value, errors);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.scrub_value(item, errors);
                }
            }
            Value::String(text) => {
                for path in &self.scrub_paths {
                    if text.contains(path.as_str()) {
                        *text = text.replace(path.as_str(), "[服务器数据]");
                    }
                }
            }
            _ => {}
        }
    }
    fn origin_matches(&self, headers: &HeaderMap) -> bool {
        let Some(origin) = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) else {
            return false;
        };
        let expected = self.config.public_url.clone().unwrap_or_else(|| {
            format!(
                "http://{}",
                headers
                    .get(header::HOST)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("")
            )
        });
        let Ok(a) = url::Url::parse(origin) else {
            return false;
        };
        let Ok(b) = url::Url::parse(&expected) else {
            return false;
        };

        if self.config.public_url.is_none()
            && !matches!(
                a.host_str(),
                Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
            )
        {
            return false;
        }
        a.origin() == b.origin()
    }
}

pub fn router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route("/capabilities", get(capabilities))
        .route("/snapshot", get(snapshot))
        .route("/events", get(events))
        .route("/query/{command}", post(query))
        .route("/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    Router::new()
        .route(
            "/api/v1/health",
            get(|| async { Json(json!({"status":"ok","protocolVersion":1})) }),
        )
        .route("/api/v1/login", post(login))
        .nest("/api/v1", api)
        .route("/", get(index))
        .route("/{*path}", get(asset))
        .layer(DefaultBodyLimit::max(65_536))
        .layer(middleware::from_fn(response_headers))
        .with_state(app)
}
async fn response_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    headers.insert("content-security-policy", "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; form-action 'self'; base-uri 'self'".parse().unwrap());
    response
}
fn failure(status: StatusCode, text: &str) -> Response {
    (status, Json(json!({"error":text}))).into_response()
}
fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|v| v.trim().strip_prefix("hud_session="))
}
fn identity(app: &App, headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        return app
            .auth
            .verify_key(value.to_str().ok()?.strip_prefix("Bearer ")?);
    }
    app.auth.session_key(cookie(headers)?)
}
async fn authorize(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    if identity(&app, request.headers()).is_none() {
        return failure(StatusCode::UNAUTHORIZED, "请登录或检查 HUD 查看密钥");
    }
    if request.method() != axum::http::Method::GET
        && !request.headers().contains_key(header::AUTHORIZATION)
        && !app.origin_matches(request.headers())
    {
        return failure(StatusCode::FORBIDDEN, "请求来源无效");
    }
    next.run(request).await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    key: String,
}
async fn login(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<Login>,
) -> Response {
    if !app.origin_matches(&headers) {
        return failure(StatusCode::FORBIDDEN, "请求来源无效");
    }
    if !app.auth.allow_login() {
        return failure(StatusCode::TOO_MANY_REQUESTS, "登录尝试过多，请稍后再试");
    }
    let Some(token) = app.auth.login(&body.key) else {
        return failure(StatusCode::UNAUTHORIZED, "HUD 查看密钥无效");
    };
    let secure = if app.config.public_url.is_some() {
        "; Secure"
    } else {
        ""
    };
    let value = format!("hud_session={token}; Path=/api/v1; HttpOnly; SameSite=Strict; Max-Age={SESSION_SECONDS}{secure}");
    ([(header::SET_COOKIE, value)], Json(json!({"ok":true}))).into_response()
}
async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie(&headers) {
        app.auth.logout(token);
    }
    (
        [(
            header::SET_COOKIE,
            "hud_session=; Path=/api/v1; HttpOnly; SameSite=Strict; Max-Age=0",
        )],
        Json(json!({"ok":true})),
    )
        .into_response()
}
async fn capabilities(State(app): State<Arc<App>>) -> Json<Value> {
    let mut health = app.service.health();
    app.scrub(&mut health);
    Json(
        json!({"protocolVersion":1,"instanceId":app.instance_id,"bootId":app.boot_id,
        "timezone":app.config.timezone.clone().unwrap_or_else(hud_core::paths::local_timezone),
        "serverNow":chrono::Local::now().to_rfc3339(),
        "features":{"fullSnapshots":true,"history":true,"details":true,"detailsPaged":true,"sourceFilter":true,"harnessFilter":true},"collectors":health}),
    )
}
async fn snapshot(State(app): State<Arc<App>>) -> Response {
    let frame = app.current.borrow().clone();
    (
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(frame.full_json.as_ref().to_owned()),
    )
        .into_response()
}
async fn query(
    State(app): State<Arc<App>>,
    Path(command): Path<String>,
    Json(args): Json<Value>,
) -> Response {
    if !matches!(
        command.as_str(),
        "query_date_stats"
            | "query_recent_days"
            | "query_month_usage"
            | "query_route_history"
            | "query_usage_details"
            | "query_usage_details_overview"
            | "query_usage_details_view"
            | "query_hourly_costs"
            | "query_model_costs"
    ) {
        return failure(StatusCode::NOT_FOUND, "未知查询");
    }
    let Ok(permit) = app.queries.clone().try_acquire_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS, "查询繁忙，请稍后重试");
    };
    let service = app.service.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        service.query(&command, args)
    })
    .await
    {
        Ok(Ok(mut value)) => {
            app.scrub(&mut value);
            Json(value).into_response()
        }
        Ok(Err(_)) => failure(
            StatusCode::BAD_REQUEST,
            "查询失败，请检查日期、范围或服务器数据状态",
        ),
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "查询暂时不可用"),
    }
}
async fn events(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut receiver = app.current.subscribe();
    let stream = async_stream::stream! {
        let mut check = tokio::time::interval(Duration::from_secs(1));

        let initial = receiver.borrow_and_update().clone();
        if initial.shutdown {
            return;
        }
        let mut last_sent_ledger_sig = Some(initial.ledger_sig);
        yield Ok(
            Event::default()
                .event("snapshot")
                .id(initial.event_id.as_ref())
                .data(initial.full_json.as_ref()),
        );
        loop {
            tokio::select! {
                changed = receiver.changed() => {
                    if changed.is_err() { break; }
                    if identity(&app, &headers).is_none() { yield Ok(Event::default().event("auth-expired").data("{}")); break; }
                    let frame = receiver.borrow_and_update().clone();
                    if frame.shutdown { break; }
                    let payload = if last_sent_ledger_sig == Some(frame.ledger_sig) {
                        frame.delta_json.as_deref().unwrap_or(frame.full_json.as_ref())
                    } else {
                        last_sent_ledger_sig = Some(frame.ledger_sig);
                        frame.full_json.as_ref()
                    };
                    yield Ok(
                        Event::default()
                            .event("snapshot")
                            .id(frame.event_id.as_ref())
                            .data(payload),
                    );
                }
                _ = check.tick() => {
                    if identity(&app, &headers).is_none() { yield Ok(Event::default().event("auth-expired").data("{}")); break; }
                }
            }
        }
    };
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("hud-heartbeat"),
    )
}

static GZIP_CACHE: OnceLock<Mutex<HashMap<String, Arc<[u8]>>>> = OnceLock::new();

fn has_version_query(uri: &Uri) -> bool {
    uri.query().is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| k == "v" && !v.is_empty())
    })
}

fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers.get_all(header::IF_NONE_MATCH).iter().any(|val| {
        val.to_str().ok().is_some_and(|raw| {
            raw.split(',').any(|part| {
                let candidate = part.trim();
                let candidate = candidate
                    .strip_prefix("W/")
                    .or_else(|| candidate.strip_prefix("w/"))
                    .unwrap_or(candidate)
                    .trim();
                candidate == "*" || candidate == etag
            })
        })
    })
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers.get_all(header::ACCEPT_ENCODING).iter().any(|val| {
        val.to_str().ok().is_some_and(|raw| {
            raw.split(',').any(|entry| {
                let mut parts = entry.split(';');
                let encoding = parts.next().unwrap_or("").trim();
                if !encoding.eq_ignore_ascii_case("gzip") {
                    return false;
                }
                for param in parts {
                    let param = param.trim();
                    if let Some(q) = param
                        .strip_prefix("q=")
                        .or_else(|| param.strip_prefix("Q="))
                    {
                        if let Ok(weight) = q.trim().parse::<f32>() {
                            return weight > 0.0;
                        }
                    }
                }
                true
            })
        })
    })
}

fn is_compressible_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || mime == "application/javascript"
        || mime == "text/javascript"
        || mime == "application/json"
        || mime == "image/svg+xml"
}

fn cached_gzip(cache_key: &str, raw: &[u8]) -> Option<Arc<[u8]>> {
    let cache = GZIP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(cache_key)
        .cloned()
    {
        return Some(hit);
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, raw).ok()?;
    let compressed: Arc<[u8]> = Arc::from(encoder.finish().ok()?);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard
        .entry(cache_key.to_owned())
        .or_insert_with(|| Arc::clone(&compressed));
    Some(Arc::clone(entry))
}

async fn index(uri: Uri, headers: HeaderMap) -> Response {
    static_asset("index.html", &uri, &headers)
}
async fn asset(Path(path): Path<String>, uri: Uri, headers: HeaderMap) -> Response {
    static_asset(&path, &uri, &headers)
}
fn static_asset(path: &str, uri: &Uri, headers: &HeaderMap) -> Response {
    let Some(asset) = Assets::get(path) else {
        return failure(StatusCode::NOT_FOUND, "资源不存在");
    };
    let hash = asset.metadata.sha256_hash();
    let etag = format!("\"{}\"", hex::encode(&hash[..16]));
    let is_html = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"));
    let cache_control = if is_html {
        "no-store"
    } else if has_version_query(uri) {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600, must-revalidate"
    };

    if if_none_match_matches(headers, &etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache_control.to_owned()),
                (header::VARY, "Accept-Encoding".to_owned()),
            ],
            Body::empty(),
        )
            .into_response();
    }

    let mime = mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string();
    let raw = asset.data.as_ref();
    if raw.len() >= 512 && is_compressible_mime(&mime) && accepts_gzip(headers) {
        let cache_key = format!("{path}:{etag}");
        if let Some(compressed) = cached_gzip(&cache_key, raw) {
            return (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::ETAG, etag),
                    (header::CACHE_CONTROL, cache_control.to_owned()),
                    (header::VARY, "Accept-Encoding".to_owned()),
                    (header::CONTENT_ENCODING, "gzip".to_owned()),
                ],
                Body::from(compressed.as_ref().to_vec()),
            )
                .into_response();
        }
    }

    (
        [
            (header::CONTENT_TYPE, mime),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, cache_control.to_owned()),
            (header::VARY, "Accept-Encoding".to_owned()),
        ],
        Body::from(asset.data.into_owned()),
    )
        .into_response()
}

pub async fn serve(config: ServerConfig) -> Result<(), String> {
    config.validate()?;
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(|_| "无法监听 HUD 端口")?;
    let app = App::start(config)?;
    eprintln!("Magpie HUD Server listening on {}", app.config.listen);
    let publisher = app.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut previous = {
            let current = publisher.current.borrow();
            (!current.full_json.is_empty()).then_some(current.revision)
        };
        while !publisher.shutdown.load(Ordering::Acquire) {
            if let Some(snapshot) = publisher
                .service
                .wait_snapshot_if_changed(previous, Duration::from_secs(5))
            {
                previous = Some(snapshot.revision);
                publisher.publish();
            }
        }
    });
    let stopping = app.clone();
    let result = axum::serve(listener, router(app.clone()))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            stopping.shutdown();
            stopping.service.stop();
        })
        .await;
    app.shutdown();
    app.service.stop();
    let _ = task.await;
    result.map_err(|_| "HUD HTTP 服务退出异常".into())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("无法注册终止信号");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
