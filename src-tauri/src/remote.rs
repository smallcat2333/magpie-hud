use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};

pub const REMOTE_BACKGROUND_GRACE: Duration = Duration::from_secs(60);

pub(crate) fn wait_delay_or_stop(
    wake: &(Mutex<u64>, Condvar),
    stop: &AtomicBool,
    delay: Duration,
) -> bool {
    let deadline = Instant::now() + delay;
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    while !stop.load(Ordering::Acquire) {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let (next, result) = wake
            .1
            .wait_timeout(seq, remaining)
            .unwrap_or_else(|e| e.into_inner());
        seq = next;
        if result.timed_out() {
            break;
        }
    }
    !stop.load(Ordering::Acquire)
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

fn check_background_pause(
    any_visible: &AtomicBool,
    grace: Duration,
    hidden_since: &mut Option<Instant>,
) -> bool {
    if any_visible.load(Ordering::Acquire) {
        *hidden_since = None;
        false
    } else {
        let since = *hidden_since.get_or_insert_with(Instant::now);
        since.elapsed() >= grace
    }
}

enum StreamExit {
    Stopped,
    BackgroundPaused,
    CleanEof,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct ConnectionConfig {
    pub mode: String,
    pub remote_url: String,
    pub credential_ref: Option<String>,
}
impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            mode: "local".into(),
            remote_url: String::new(),
            credential_ref: None,
        }
    }
}

pub struct RemoteClient {
    client: ureq::Agent,
    stream: ureq::Agent,
    base: String,
    key: String,
}
impl RemoteClient {
    pub fn new(base: &str, key: String) -> Result<Arc<Self>, String> {
        let url = url::Url::parse(base.trim()).map_err(|_| "HUD 地址格式无效")?;
        let loopback = matches!(
            url.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        );
        if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err("请填写 HUD 的 HTTPS 站点地址；本机测试可使用回环 HTTP".into());
        }
        if key.trim().is_empty() {
            return Err("请填写 HUD 查看密钥".into());
        }
        let build = |timeout: Duration| {
            ureq::Agent::new_with_config(
                ureq::Agent::config_builder()
                    .timeout_connect(Some(Duration::from_secs(5)))
                    .timeout_global(Some(timeout))
                    .max_redirects(0)
                    .http_status_as_error(false)
                    .build(),
            )
        };
        let client = build(Duration::from_secs(150));
        let stream = build(Duration::from_secs(45));
        Ok(Arc::new(Self {
            client,
            stream,
            base: url.as_str().trim_end_matches('/').to_owned(),
            key,
        }))
    }
    fn response(
        &self,
        client: &ureq::Agent,
        path: &str,
        args: Option<&Value>,
    ) -> Result<ureq::http::Response<ureq::Body>, String> {
        let url = format!("{}{path}", self.base);
        let auth = format!("Bearer {}", self.key);
        let response = if let Some(args) = args {
            let payload = serde_json::to_vec(args).map_err(|_| "查询参数无法编码")?;
            client
                .post(&url)
                .header("Authorization", &auth)
                .content_type("application/json")
                .send(payload)
        } else {
            client.get(&url).header("Authorization", &auth).call()
        }
        .map_err(|_| "无法连接远端 HUD，请检查网络、证书和服务器状态")?;
        match response.status().as_u16() {
            200 => Ok(response),
            401 | 403 => Err("HUD 查看密钥无效、已撤销或访问被拒绝".into()),
            429 => Err("远端 HUD 查询繁忙，请稍后重试".into()),
            404 => Err("远端 HUD 不支持此查询，请升级服务端以启用分页详情和小时费用".into()),
            _ => Err("远端 HUD 返回错误，请检查服务版本和状态".into()),
        }
    }
    pub fn query(&self, command: &str, args: Value) -> Result<Value, String> {
        if !matches!(
            command,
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
            return Err("未知远端查询".into());
        }
        let response = self.response(
            &self.client,
            &format!("/api/v1/query/{command}"),
            Some(&args),
        )?;
        read_json(response)
    }
    pub fn capabilities(&self) -> Result<Value, String> {
        let value = read_json(self.response(&self.client, "/api/v1/capabilities", None)?)?;
        if value["protocolVersion"].as_u64() != Some(1) || value["instanceId"].as_str().is_none() {
            return Err("HUD 协议版本不兼容，请升级服务端或客户端".into());
        }
        Ok(value)
    }

    pub fn subscribe(
        self: Arc<Self>,
        stop: Arc<AtomicBool>,
        any_visible: Arc<AtomicBool>,
        vis_wake: Arc<(Mutex<u64>, Condvar)>,
        receive: impl Fn(Value) + Send + 'static,
        disconnected: impl Fn() + Send + 'static,
    ) {
        self.subscribe_with_grace(
            stop,
            any_visible,
            vis_wake,
            REMOTE_BACKGROUND_GRACE,
            receive,
            disconnected,
        );
    }

    fn subscribe_with_grace(
        self: Arc<Self>,
        stop: Arc<AtomicBool>,
        any_visible: Arc<AtomicBool>,
        vis_wake: Arc<(Mutex<u64>, Condvar)>,
        grace: Duration,
        receive: impl Fn(Value) + Send + 'static,
        disconnected: impl Fn() + Send + 'static,
    ) {
        std::thread::spawn(move || {
            let mut delay = 1u64;
            let mut hidden_since: Option<Instant> = None;
            while !stop.load(Ordering::Acquire) {
                if check_background_pause(&any_visible, grace, &mut hidden_since) {
                    delay = 1;
                    if !wait_visible_or_stop(&vis_wake, &stop, &any_visible) {
                        break;
                    }
                    hidden_since = None;
                }
                match self.read_events(&stop, &any_visible, grace, &mut hidden_since, &receive) {
                    StreamExit::Stopped => break,
                    StreamExit::BackgroundPaused => {
                        delay = 1;
                        if !wait_visible_or_stop(&vis_wake, &stop, &any_visible) {
                            break;
                        }
                        hidden_since = None;
                        continue;
                    }
                    StreamExit::CleanEof => {
                        delay = 1;
                    }
                    StreamExit::Error => {
                        if check_background_pause(&any_visible, grace, &mut hidden_since) {
                            delay = 1;
                            if !wait_visible_or_stop(&vis_wake, &stop, &any_visible) {
                                break;
                            }
                            hidden_since = None;
                            continue;
                        }
                        disconnected();
                        delay = (delay * 2).min(30);
                    }
                }
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if !wait_delay_or_stop(&vis_wake, &stop, Duration::from_secs(delay)) {
                    break;
                }
            }
        });
    }

    fn read_events(
        &self,
        stop: &AtomicBool,
        any_visible: &AtomicBool,
        grace: Duration,
        hidden_since: &mut Option<Instant>,
        receive: &impl Fn(Value),
    ) -> StreamExit {
        let Ok(response) = self.response(&self.stream, "/api/v1/events", None) else {
            return if stop.load(Ordering::Acquire) {
                StreamExit::Stopped
            } else {
                StreamExit::Error
            };
        };
        if !response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"))
        {
            return StreamExit::Error;
        }
        let mut reader = BufReader::new(response.into_body().into_reader());
        let mut line = String::new();
        let mut event = String::new();
        let mut data = String::new();
        let mut received = false;
        loop {
            if stop.load(Ordering::Acquire) {
                return StreamExit::Stopped;
            }
            if check_background_pause(any_visible, grace, hidden_since) {
                return StreamExit::BackgroundPaused;
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    if stop.load(Ordering::Acquire) {
                        return StreamExit::Stopped;
                    }
                    if check_background_pause(any_visible, grace, hidden_since) {
                        return StreamExit::BackgroundPaused;
                    }
                    return if received {
                        StreamExit::CleanEof
                    } else {
                        StreamExit::Error
                    };
                }
                Ok(_) => {}
            }
            if stop.load(Ordering::Acquire) {
                return StreamExit::Stopped;
            }
            if check_background_pause(any_visible, grace, hidden_since) {
                return StreamExit::BackgroundPaused;
            }
            if line.len() + data.len() > 8 * 1024 * 1024 {
                return StreamExit::Error;
            }
            let value = line.trim_end_matches(['\r', '\n']);
            if value.is_empty() {
                if event == "auth-expired" {
                    return StreamExit::Error;
                }
                if event == "snapshot" && !data.is_empty() {
                    let Ok(parsed) = serde_json::from_str::<Value>(&data) else {
                        return StreamExit::Error;
                    };
                    receive(parsed);
                    received = true;
                }
                event.clear();
                data.clear();
            } else if let Some(value) = value.strip_prefix("event:") {
                event = value.trim().to_owned();
            } else if let Some(value) = value.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.trim_start());
            }
        }
    }
}
const MAX_QUERY_BYTES: u64 = 16 * 1024 * 1024;

fn read_json(response: ureq::http::Response<ureq::Body>) -> Result<Value, String> {
    if response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|len| len > MAX_QUERY_BYTES)
    {
        return Err("远端查询结果过大，请缩小日期范围或使用分页详情".into());
    }
    decode_json(response.into_body().into_reader())
}

fn decode_json(reader: impl Read) -> Result<Value, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_QUERY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "远端 HUD 响应读取失败".to_string())?;
    if bytes.len() as u64 > MAX_QUERY_BYTES {
        return Err("远端查询结果过大，请缩小日期范围或使用分页详情".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "远端 HUD 数据格式无效".into())
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn entry(reference: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new("com.smallcat.magpie-hud.remote", reference)
        .map_err(|_| "系统凭据库不可用".to_string())
}
pub fn load_key(reference: &str) -> Result<String, String> {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        entry(reference)?
            .get_password()
            .map_err(|_| "未找到远端 HUD 查看密钥，请重新输入".into())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = reference;
        Err("当前桌面平台尚未配置系统凭据库".into())
    }
}
pub fn save_key(reference: &str, key: &str) -> Result<(), String> {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        entry(reference)?
            .set_password(key)
            .map_err(|_| "无法保存 HUD 查看密钥到系统凭据库".into())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (reference, key);
        Err("当前桌面平台尚未配置系统凭据库".into())
    }
}
pub fn forget_key(reference: &str) -> Result<(), String> {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        match entry(reference)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err("无法从系统凭据库删除密钥".into()),
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = reference;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_json_distinguishes_large_results_from_invalid_data() {
        assert_eq!(
            decode_json(&b"{\"rows\":[],\"pageSize\":30}"[..]).unwrap()["pageSize"],
            30
        );
        assert!(decode_json(&b"{broken"[..])
            .unwrap_err()
            .contains("格式无效"));
        let too_large = vec![b' '; MAX_QUERY_BYTES as usize + 1];
        assert!(decode_json(too_large.as_slice())
            .unwrap_err()
            .contains("分页详情"));
    }

    #[test]
    fn remote_addresses_require_tls_and_never_embed_credentials() {
        for bad in [
            "http://example.com",
            "https://user:password@example.com",
            "https://example.com/?key=secret",
            "file:///tmp/key",
            "https://example.com/path",
        ] {
            assert!(RemoteClient::new(bad, "test".into()).is_err(), "{bad}");
        }
        assert!(RemoteClient::new("https://example.com", "test".into()).is_ok());
        assert!(RemoteClient::new("http://127.0.0.1:3435", "test".into()).is_ok());
    }

    #[test]
    fn authenticated_queries_and_sse_use_the_hud_protocol() {
        use std::{io::Write, net::TcpListener};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            for route in [
                "/api/v1/capabilities",
                "/api/v1/query/query_date_stats",
                "/api/v1/query/query_usage_details_overview",
                "/api/v1/query/query_usage_details_view",
                "/api/v1/events",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut input = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                input.read_line(&mut line).unwrap();
                assert!(line.contains(route), "{line}");
                let mut authorized = false;
                let mut length = 0usize;
                loop {
                    line.clear();
                    input.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if line.to_lowercase().starts_with("authorization:") {
                        authorized = line.trim().ends_with("Bearer hud-test-key");
                    }
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                assert!(authorized);
                let mut body = vec![0u8; length];
                input.read_exact(&mut body).unwrap();
                let (mime, response) = if route.ends_with("capabilities") {
                    (
                        "application/json",
                        r#"{"protocolVersion":1,"instanceId":"instance"}"#.to_owned(),
                    )
                } else if route.ends_with("query_date_stats") {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap()["date"],
                        "2026-11-08"
                    );
                    ("application/json", r#"{"daily":{"tokens":14}}"#.to_owned())
                } else if route.ends_with("query_usage_details_overview") {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap()["start"],
                        "2026-11-08"
                    );
                    (
                        "application/json",
                        r#"{"datasetId":42,"total":20000}"#.to_owned(),
                    )
                } else if route.ends_with("query_usage_details_view") {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap()["query"]["datasetId"],
                        42
                    );
                    (
                        "application/json",
                        r#"{"page":1,"pageSize":30,"rows":[]}"#.to_owned(),
                    )
                } else {
                    ("text/event-stream", "event: snapshot\ndata: {\"instanceId\":\"instance\",\"bootId\":\"boot\",\"revision\":3,\"snapshot\":{\"date\":\"2026-11-08\"}}\n\n".to_owned())
                };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        let client =
            RemoteClient::new(&format!("http://{address}"), "hud-test-key".into()).unwrap();
        assert_eq!(client.capabilities().unwrap()["protocolVersion"], 1);
        assert_eq!(
            client
                .query("query_date_stats", serde_json::json!({"date":"2026-11-08"}))
                .unwrap()["daily"]["tokens"],
            14
        );
        assert_eq!(
            client
                .query(
                    "query_usage_details_overview",
                    serde_json::json!({"start":"2026-11-08","end":"2026-11-08"})
                )
                .unwrap()["datasetId"],
            42
        );
        assert_eq!(
            client
                .query(
                    "query_usage_details_view",
                    serde_json::json!({"query":{"datasetId":42,"page":1}})
                )
                .unwrap()["pageSize"],
            30
        );
        let stop = Arc::new(AtomicBool::new(false));
        let any_visible = Arc::new(AtomicBool::new(true));
        let vis_wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let (send, receive) = std::sync::mpsc::channel();
        client.subscribe(
            stop.clone(),
            any_visible,
            vis_wake.clone(),
            move |value| {
                let _ = send.send(value);
            },
            || {},
        );
        let value = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        stop.store(true, Ordering::Release);
        {
            let mut seq = vis_wake.0.lock().unwrap();
            *seq = seq.wrapping_add(1);
            vis_wake.1.notify_all();
        }
        assert_eq!(value["revision"], 3);
        worker.join().unwrap();
    }

    #[test]
    fn remote_sse_pauses_cleanly_in_background_and_resumes_on_visible() {
        use std::{
            io::Write,
            net::TcpListener,
            sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let connections_srv = connections.clone();

        let worker = std::thread::spawn(move || {
            for rev in [1u64, 2u64] {
                let (mut stream, _) = listener.accept().unwrap();
                connections_srv.fetch_add(1, AtomicOrdering::AcqRel);
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut input = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    input.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                stream.write_all(header.as_bytes()).unwrap();
                let body = format!(
                    "event: snapshot\ndata: {{\"instanceId\":\"inst\",\"bootId\":\"boot\",\"revision\":{rev},\"snapshot\":{{\"date\":\"2026-11-08\"}}}}\n\n"
                );
                stream.write_all(body.as_bytes()).unwrap();
                stream.flush().unwrap();
                if rev == 1 {
                    // 持续发心跳直到客户端因后台宽限期到期主动断开
                    for _ in 0..80 {
                        std::thread::sleep(Duration::from_millis(15));
                        if stream.write_all(b": keepalive\n\n").is_err() || stream.flush().is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        let client =
            RemoteClient::new(&format!("http://{address}"), "hud-test-key".into()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let any_visible = Arc::new(AtomicBool::new(true));
        let vis_wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let disconnects = Arc::new(AtomicUsize::new(0));
        let disconnects_cb = disconnects.clone();
        let (send, receive) = std::sync::mpsc::channel();

        client.subscribe_with_grace(
            stop.clone(),
            any_visible.clone(),
            vis_wake.clone(),
            Duration::from_millis(50),
            move |value| {
                let _ = send.send(value);
            },
            move || {
                disconnects_cb.fetch_add(1, AtomicOrdering::AcqRel);
            },
        );

        let first = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first["revision"], 1);

        // 切入后台，超过 50ms 宽限期后应静默断开且不触发错误横幅、不再重连
        any_visible.store(false, Ordering::Release);
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(connections.load(AtomicOrdering::Acquire), 1);
        assert_eq!(disconnects.load(AtomicOrdering::Acquire), 0);

        // 恢复可见后立即重连拿到新快照
        any_visible.store(true, Ordering::Release);
        {
            let mut seq = vis_wake.0.lock().unwrap();
            *seq = seq.wrapping_add(1);
            vis_wake.1.notify_all();
        }
        let second = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(second["revision"], 2);
        assert_eq!(connections.load(AtomicOrdering::Acquire), 2);
        assert_eq!(disconnects.load(AtomicOrdering::Acquire), 0);

        stop.store(true, Ordering::Release);
        {
            let mut seq = vis_wake.0.lock().unwrap();
            *seq = seq.wrapping_add(1);
            vis_wake.1.notify_all();
        }
        worker.join().unwrap();
    }
}
