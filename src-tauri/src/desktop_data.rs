use crate::{
    config::{self, AppConfig},
    connection,
    remote::{self, RemoteClient},
    WindowSave,
};
use hud_core::{
    service::{PowerMode, Service, ServiceConfig},
    usage::{RouteSnapshot, UsageLedger},
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager};

type Shared = Arc<Mutex<Runtime>>;
pub(crate) struct Runtime {
    pub config: AppConfig,
    pub config_error: Option<String>,
    pub snapshot: Arc<RouteSnapshot>,
    pub timezone: String,
    pub server_clock_offset_ms: i64,
    pub window_save: Arc<WindowSave>,
    pub details_save: Arc<WindowSave>,
    local: Option<Arc<Service>>,
    remote: Option<Arc<RemoteClient>>,
    stop: Arc<AtomicBool>,
    generation: u64,
    epoch: u64,
    remote_stamp: Option<(String, String, u64)>,
    pub main_visible: bool,
    pub any_visible: bool,
    main_visible_flag: Arc<AtomicBool>,
    any_visible_flag: Arc<AtomicBool>,
    vis_wake: Arc<(Mutex<u64>, Condvar)>,
    last_emitted_snapshot: Option<Arc<RouteSnapshot>>,
    pending_route_emit: bool,
    pending_connection_status: Option<Value>,
}
impl Runtime {
    pub fn new() -> Self {
        let (config, config_error) = match config::load_config(&config::config_path()) {
            Ok(value) => (value, None),
            Err(error) => (AppConfig::default(), Some(error)),
        };
        let snapshot = Arc::new(empty_snapshot(&config, config_error.clone()));
        Self {
            window_save: Arc::new(WindowSave::new(config.window.filter(crate::stable_window))),
            details_save: Arc::new(WindowSave::new(
                config.details_window.filter(crate::stable_window),
            )),
            config,
            config_error,
            snapshot,
            timezone: hud_core::paths::local_timezone(),
            server_clock_offset_ms: 0,
            local: None,
            remote: None,
            stop: Arc::new(AtomicBool::new(false)),
            generation: 0,
            epoch: 0,
            remote_stamp: None,
            main_visible: true,
            any_visible: true,
            main_visible_flag: Arc::new(AtomicBool::new(true)),
            any_visible_flag: Arc::new(AtomicBool::new(true)),
            vis_wake: Arc::new((Mutex::new(0), Condvar::new())),
            last_emitted_snapshot: None,
            pending_route_emit: false,
            pending_connection_status: None,
        }
    }
}
fn empty_snapshot(config: &AppConfig, error: Option<String>) -> RouteSnapshot {
    let host = if config.connection.mode == "remote" {
        &config.connection.remote_url
    } else {
        &config.magpie_host
    };
    let mut snapshot =
        UsageLedger::new(chrono::Local::now().date_naive()).snapshot(host, "waiting", error);
    if config.connection.mode == "remote" {
        snapshot.watch_label = "正在连接远端 HUD".into();
    }
    snapshot
}
fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, Runtime> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}
fn shared(app: &AppHandle) -> Shared {
    app.state::<Shared>().inner().clone()
}

fn heavy_ledger_unchanged(prev: &RouteSnapshot, cur: &RouteSnapshot) -> bool {
    prev.date == cur.date
        && prev.ledger_revision == cur.ledger_revision
        && prev.model_usage == cur.model_usage
        && prev.recent_requests == cur.recent_requests
        && prev.caller_key_names == cur.caller_key_names
        && prev.model_prices == cur.model_prices
}

fn route_update_payload(snapshot: &RouteSnapshot, omit_heavy_ledger: bool) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap_or(Value::Null);
    if omit_heavy_ledger {
        if let Some(obj) = value.as_object_mut() {
            obj.remove("modelUsage");
            obj.remove("recentRequests");
            obj.remove("callerKeyNames");
            obj.remove("modelPrices");
            obj.insert("ledgerUnchanged".into(), Value::Bool(true));
        }
    }
    value
}

fn prepare_route_emit(runtime: &mut Runtime) -> Option<(Arc<RouteSnapshot>, bool)> {
    if !runtime.main_visible {
        runtime.pending_route_emit = true;
        return None;
    }
    runtime.pending_route_emit = false;
    let current = Arc::clone(&runtime.snapshot);
    let omit_heavy = runtime
        .last_emitted_snapshot
        .as_deref()
        .is_some_and(|prev| heavy_ledger_unchanged(prev, &current));
    runtime.last_emitted_snapshot = Some(Arc::clone(&current));
    Some((current, omit_heavy))
}

fn hydrate_remote_delta(
    delta_json: &Value,
    snapshot: &mut RouteSnapshot,
    previous: &RouteSnapshot,
) {
    let Some(obj) = delta_json.as_object() else {
        return;
    };
    if !obj.contains_key("modelUsage") {
        snapshot.model_usage = previous.model_usage.clone();
    }
    if !obj.contains_key("recentRequests") {
        snapshot.recent_requests = previous.recent_requests.clone();
    }
    if !obj.contains_key("callerKeyNames") {
        snapshot.caller_key_names = previous.caller_key_names.clone();
    }
    if !obj.contains_key("modelPrices") {
        snapshot.model_prices = previous.model_prices.clone();
    }
}

pub(crate) fn start_source(app: AppHandle) {
    let state = shared(&app);
    let (
        config,
        generation,
        stop,
        previous,
        main_visible_flag,
        any_visible_flag,
        vis_wake,
        source_change,
        route_emit,
    ) = {
        let mut runtime = lock(&state);
        runtime.stop.store(true, Ordering::Release);
        notify_wake(&runtime.vis_wake);
        let previous = runtime.local.take();
        runtime.remote = None;
        runtime.generation += 1;
        runtime.epoch += 1;
        runtime.remote_stamp = None;
        runtime.last_emitted_snapshot = None;
        runtime.pending_route_emit = false;
        runtime.pending_connection_status = None;
        runtime.stop = Arc::new(AtomicBool::new(false));
        runtime.snapshot = Arc::new(empty_snapshot(
            &runtime.config,
            runtime.config_error.clone(),
        ));
        runtime.timezone = if runtime.config.connection.mode == "remote" {
            String::new()
        } else {
            hud_core::paths::local_timezone()
        };
        runtime.server_clock_offset_ms = 0;
        let source_change = json!({
            "mode": runtime.config.connection.mode,
            "remoteUrl": runtime.config.connection.remote_url,
            "generation": runtime.generation,
            "timezone": runtime.timezone,
        });
        let route_emit = prepare_route_emit(&mut runtime);
        (
            runtime.config.clone(),
            runtime.generation,
            runtime.stop.clone(),
            previous,
            runtime.main_visible_flag.clone(),
            runtime.any_visible_flag.clone(),
            runtime.vis_wake.clone(),
            source_change,
            route_emit,
        )
    };
    let _ = app.emit("source-change", source_change);
    if let Some((snapshot, omit_heavy)) = route_emit {
        let _ = app.emit("route-update", route_update_payload(&snapshot, omit_heavy));
    }
    if let Some(service) = previous {
        std::thread::spawn(move || service.stop());
    }
    *app.state::<Mutex<hud_core::details::DetailContext>>()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Default::default();
    std::thread::spawn(move || {
        if config.connection.mode == "remote" {
            let client = match connection::client(&config.connection, None) {
                Ok(client) => client,
                Err(error) => {
                    source_error(&app, generation, &error);
                    return;
                }
            };

            while !stop.load(Ordering::Acquire) {
                match client.capabilities() {
                    Ok(capabilities) => {
                        let conn_payload = {
                            let mut runtime = lock(&state);
                            if runtime.generation != generation {
                                return;
                            }
                            runtime.remote = Some(client.clone());
                            runtime.timezone = capabilities["timezone"]
                                .as_str()
                                .unwrap_or("UTC")
                                .to_owned();
                            note_server_clock(&mut runtime, &capabilities);
                            json!({
                                "connected": true,
                                "timezone": capabilities["timezone"],
                                "serverNow": capabilities["serverNow"],
                                "collectors": capabilities["collectors"],
                            })
                        };
                        let _ = app.emit("connection-status", conn_payload);
                        break;
                    }
                    Err(error) => {
                        source_error(&app, generation, &error);
                        if !remote::wait_delay_or_stop(&vis_wake, &stop, Duration::from_secs(2)) {
                            return;
                        }
                    }
                }
            }
            if stop.load(Ordering::Acquire) {
                return;
            }
            let incoming = app.clone();
            let disconnected = app.clone();
            client.subscribe(
                stop,
                any_visible_flag,
                vis_wake,
                move |value| accept_remote(&incoming, generation, value),
                move || source_error(&disconnected, generation, "远端 HUD 已断开，显示最后数据"),
            );
        } else {
            let cache = config::config_path()
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf();
            let agy = hud_core::agy::AgyConfig::resolve(
                config.agy_enabled,
                &config.agy_desktop_dir,
                &config.agy_cli_dir,
            );
            let codex =
                hud_core::codex::CodexConfig::resolve(config.codex_enabled, &config.codex_dir);
            let pi = hud_core::pi::PiConfig::resolve(config.pi_enabled, &config.pi_dir);
            let service = Service::start(ServiceConfig {
                usage_path: config::usage_path(&config),
                magpie_host: config.magpie_host.clone(),
                cache_dir: cache,
                include_unassociated: false,
                history_scan_bytes: Some(config::history_scan_bytes(&config)),
                agy,
                codex,
                pi,
            });
            let any_visible = {
                let mut runtime = lock(&state);
                if runtime.generation != generation {
                    drop(runtime);
                    service.stop();
                    return;
                }
                runtime.local = Some(service.clone());
                runtime.any_visible
            };
            service.set_power_mode(if any_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });
            let mut previous = None;
            while !stop.load(Ordering::Acquire) {
                if !main_visible_flag.load(Ordering::Acquire)
                    && !wait_visible_or_stop(&vis_wake, &stop, &main_visible_flag)
                {
                    break;
                }
                if let Some(current) =
                    service.wait_snapshot_if_changed(previous, Duration::from_millis(500))
                {
                    previous = Some(current.revision);
                    let mut snapshot = (*current).clone();
                    let route_emit = {
                        let mut runtime = lock(&state);
                        if runtime.generation != generation {
                            break;
                        }
                        snapshot.revision = runtime.snapshot.revision + 1;
                        if runtime.config_error.is_some() {
                            snapshot.error = runtime.config_error.clone();
                        }
                        runtime.snapshot = Arc::new(snapshot);
                        prepare_route_emit(&mut runtime)
                    };
                    if let Some((snapshot, omit_heavy)) = route_emit {
                        let _ =
                            app.emit("route-update", route_update_payload(&snapshot, omit_heavy));
                    }
                }
            }
            service.stop();
        }
    });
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
/// 同步窗口屏幕可见性：
/// - `main_visible` 决定前端休眠通知与 `route-update` IPC 静默；
/// - `any_visible`（主窗或详情窗任一可见）决定本地采集服务的功耗档位。
pub(crate) fn set_window_visibility(app: &AppHandle, main_visible: bool, any_visible: bool) {
    let state = shared(app);
    let (main_changed, any_changed, local, vis_wake, flush_conn, flush_route) = {
        let mut runtime = lock(&state);
        let main_changed = runtime.main_visible != main_visible;
        let any_changed = runtime.any_visible != any_visible;
        if !main_changed && !any_changed {
            return;
        }
        runtime.main_visible = main_visible;
        runtime.any_visible = any_visible;
        runtime
            .main_visible_flag
            .store(main_visible, Ordering::Release);
        runtime
            .any_visible_flag
            .store(any_visible, Ordering::Release);
        let flush_conn = if main_visible {
            runtime.pending_connection_status.take()
        } else {
            None
        };
        let flush_route = if main_visible && runtime.pending_route_emit {
            prepare_route_emit(&mut runtime)
        } else {
            None
        };
        (
            main_changed,
            any_changed,
            runtime.local.clone(),
            runtime.vis_wake.clone(),
            flush_conn,
            flush_route,
        )
    };
    if main_changed || any_changed {
        notify_wake(&vis_wake);
    }
    if any_changed {
        if let Some(service) = local {
            service.set_power_mode(if any_visible {
                PowerMode::Active
            } else {
                PowerMode::Background
            });
        }
    }
    if main_changed {
        let _ = app.emit("hud-visibility", json!({"visible": main_visible}));
    }
    if let Some(conn) = flush_conn {
        let _ = app.emit("connection-status", conn);
    }
    if let Some((snapshot, omit_heavy)) = flush_route {
        let _ = app.emit("route-update", route_update_payload(&snapshot, omit_heavy));
    }
}
fn source_error(app: &AppHandle, generation: u64, error: &str) {
    let state = shared(app);
    let (emit_conn, route_emit) = {
        let mut runtime = lock(&state);
        if runtime.generation != generation {
            return;
        }
        runtime.last_emitted_snapshot = None;
        {
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.revision += 1;
            snapshot.state = "disconnected".into();
            snapshot.watch_label = "远端已断开 · 最后数据".into();
            snapshot.error = Some(error.into());
            for session in &mut snapshot.sessions {
                for card in session
                    .routes
                    .iter_mut()
                    .chain(session.subagents.iter_mut())
                {
                    card.current = false;
                    if card.state == "running" || card.state == "active" || card.state == "pending"
                    {
                        card.state = "unknown".into();
                        card.detail = "连接已断开，状态待确认".into();
                    }
                }
            }
        }
        let conn = json!({"connected":false,"error":error});
        if runtime.main_visible {
            runtime.pending_connection_status = None;
            let route_emit = prepare_route_emit(&mut runtime);
            (Some(conn), route_emit)
        } else {
            runtime.pending_route_emit = true;
            runtime.pending_connection_status = Some(conn);
            (None, None)
        }
    };
    if let Some(conn) = emit_conn {
        let _ = app.emit("connection-status", conn);
    }
    if let Some((snapshot, omit_heavy)) = route_emit {
        let _ = app.emit("route-update", route_update_payload(&snapshot, omit_heavy));
    }
}
fn note_server_clock(runtime: &mut Runtime, value: &Value) {
    if let Some(stamp) = value["serverNow"]
        .as_str()
        .or_else(|| value["collectedAt"].as_str())
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
    {
        runtime.server_clock_offset_ms =
            stamp.timestamp_millis() - chrono::Utc::now().timestamp_millis();
    }
}

fn accept_remote(app: &AppHandle, generation: u64, value: Value) {
    let Some(instance) = value["instanceId"].as_str() else {
        return;
    };
    let Some(boot) = value["bootId"].as_str() else {
        return;
    };
    let Some(revision) = value["revision"].as_u64() else {
        return;
    };
    let is_delta = value["snapshot"]["ledgerUnchanged"].as_bool() == Some(true);
    let Ok(mut snapshot) = serde_json::from_value::<RouteSnapshot>(value["snapshot"].clone())
    else {
        source_error(app, generation, "远端 HUD 快照格式不兼容");
        return;
    };
    let state = shared(app);
    let (source_change, emit_conn, route_emit) = {
        let mut runtime = lock(&state);
        if runtime.generation != generation {
            return;
        }
        if let Some((old_instance, old_boot, old_revision)) = &runtime.remote_stamp {
            if old_instance == instance && old_boot == boot && revision < *old_revision {
                return;
            }
        }
        let changed = runtime
            .remote_stamp
            .as_ref()
            .is_none_or(|(old_instance, old_boot, _)| old_instance != instance || old_boot != boot);
        if is_delta {
            if changed {
                // 新实例/重启后若意外收到无基线的增量帧，直接忽略，避免清空账本
                return;
            }
            hydrate_remote_delta(&value["snapshot"], &mut snapshot, &runtime.snapshot);
        }
        let source_change = if changed {
            runtime.epoch += 1;
            runtime.last_emitted_snapshot = None;
            Some(json!({
                "mode": "remote",
                "remoteUrl": runtime.config.connection.remote_url,
                "instanceId": instance,
                "bootId": boot,
                "generation": runtime.generation,
            }))
        } else {
            None
        };
        runtime.remote_stamp = Some((instance.into(), boot.into(), revision));
        note_server_clock(&mut runtime, &value);
        if let Some(timezone) = value["timezone"].as_str().filter(|zone| !zone.is_empty()) {
            runtime.timezone = timezone.to_owned();
        }

        snapshot.revision = runtime.snapshot.revision + 1;
        runtime.snapshot = Arc::new(snapshot);
        let conn = json!({
            "connected": true,
            "collectedAt": value["collectedAt"],
            "timezone": runtime.timezone,
            "serverNow": value["serverNow"],
        });
        if runtime.main_visible {
            runtime.pending_connection_status = None;
            let route_emit = prepare_route_emit(&mut runtime);
            (source_change, Some(conn), route_emit)
        } else {
            runtime.pending_route_emit = true;
            runtime.pending_connection_status = Some(conn);
            (source_change, None, None)
        }
    };
    if let Some(payload) = source_change {
        let _ = app.emit("source-change", payload);
    }
    if let Some(conn) = emit_conn {
        let _ = app.emit("connection-status", conn);
    }
    if let Some((snapshot, omit_heavy)) = route_emit {
        let _ = app.emit("route-update", route_update_payload(&snapshot, omit_heavy));
    }
}

pub(crate) fn clear_local_detail_cache(app: &AppHandle) {
    let service = lock(&shared(app)).local.clone();
    if let Some(service) = service {
        std::thread::spawn(move || {
            let _ = service.clear_detail_cache();
        });
    }
}

pub(crate) async fn query(
    app: AppHandle,
    command: &'static str,
    args: Value,
) -> Result<Value, String> {
    let state = shared(&app);
    let (generation, epoch, local, remote) = {
        let runtime = lock(&state);
        (
            runtime.generation,
            runtime.epoch,
            runtime.local.clone(),
            runtime.remote.clone(),
        )
    };
    let result = tauri::async_runtime::spawn_blocking(move || {
        if let Some(client) = remote {
            client.query(command, args)
        } else if let Some(service) = local {
            service.query(command, args)
        } else {
            Err("数据源尚未连接，请稍后重试".into())
        }
    })
    .await
    .map_err(|_| "查询任务失败".to_string())?;
    let runtime = lock(&state);
    if runtime.generation != generation || runtime.epoch != epoch {
        return Err("数据源已切换，请重新查询".into());
    }
    result
}

#[tauri::command]
pub(crate) async fn connection_settings(
    app: AppHandle,
) -> Result<connection::ConnectionView, String> {
    let config = lock(&shared(&app)).config.connection.clone();
    tauri::async_runtime::spawn_blocking(move || connection::view(&config))
        .await
        .map_err(|_| "无法读取连接设置".into())
}
#[tauri::command]
pub(crate) async fn test_connection(
    app: AppHandle,
    remote_url: String,
    key: String,
) -> Result<Value, String> {
    let reference = lock(&shared(&app))
        .config
        .connection
        .credential_ref
        .clone()
        .unwrap_or_else(connection::credential_reference);
    tauri::async_runtime::spawn_blocking(move || {
        connection::test(&remote_url, Some(&key), reference)
    })
    .await
    .map_err(|_| "连接测试任务失败".to_string())?
}
#[tauri::command]
pub(crate) async fn save_connection(
    app: AppHandle,
    mode: String,
    remote_url: String,
    key: String,
) -> Result<connection::ConnectionView, String> {
    if mode != "local" && mode != "remote" {
        return Err("未知数据源模式".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let state = shared(&app);

        let reference = lock(&state)
            .config
            .connection
            .credential_ref
            .clone()
            .unwrap_or_else(connection::credential_reference);
        let prepared = if mode == "remote" {
            let candidate = remote::ConnectionConfig {
                mode: mode.clone(),
                remote_url: remote_url.trim().into(),
                credential_ref: Some(reference.clone()),
            };
            connection::client(&candidate, Some(&key))?.capabilities()?;
            Some(candidate)
        } else {
            None
        };
        let mut runtime = lock(&state);
        if let Some(error) = &runtime.config_error {
            return Err(error.clone());
        }
        let mut config = runtime.config.clone();
        let previous_key = remote::load_key(&reference).ok();
        let key_changed = mode == "remote" && !key.trim().is_empty();
        if let Some(candidate) = prepared {
            if key_changed {
                remote::save_key(&reference, key.trim())?;
            }
            config.connection = candidate;
        } else {
            config.connection.mode = "local".into();
        }
        if let Err(error) = config::save_config(&config::config_path(), &config) {
            if key_changed {
                if let Some(old) = previous_key {
                    let _ = remote::save_key(&reference, &old);
                } else {
                    let _ = remote::forget_key(&reference);
                }
            }
            return Err(error);
        }
        runtime.config = config;
        let connection = runtime.config.connection.clone();
        drop(runtime);
        start_source(app);
        Ok(connection::view(&connection))
    })
    .await
    .map_err(|_| "保存连接任务失败".to_string())?
}
#[tauri::command]
pub(crate) async fn forget_connection(
    app: AppHandle,
) -> Result<connection::ConnectionView, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = shared(&app);
        let mut runtime = lock(&state);
        if let Some(error) = &runtime.config_error {
            return Err(error.clone());
        }
        let mut config = runtime.config.clone();
        let reference = config
            .connection
            .credential_ref
            .clone()
            .unwrap_or_else(connection::credential_reference);
        let previous_key = remote::load_key(&reference).ok();
        remote::forget_key(&reference)?;
        config.connection.mode = "local".into();
        config.connection.credential_ref = None;
        if let Err(error) = config::save_config(&config::config_path(), &config) {
            if let Some(old) = previous_key {
                let _ = remote::save_key(&reference, &old);
            }
            return Err(error);
        }
        runtime.config = config;
        let connection = runtime.config.connection.clone();
        drop(runtime);
        start_source(app);
        Ok(connection::view(&connection))
    })
    .await
    .map_err(|_| "删除连接任务失败".to_string())?
}

pub(crate) fn stop_source(app: &AppHandle) {
    let state = shared(app);
    let previous = {
        let mut runtime = lock(&state);
        runtime.stop.store(true, Ordering::Release);
        notify_wake(&runtime.vis_wake);
        runtime.generation += 1;
        runtime.remote = None;
        runtime.local.take()
    };
    if let Some(service) = previous {
        std::thread::spawn(move || service.stop());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hud_core::{
        agy::ModelPrice,
        usage::{ModelUsage, RecentRequest},
    };

    fn sample_snapshot(revision: u64, ledger_revision: u64) -> RouteSnapshot {
        let mut snap = RouteSnapshot {
            revision,
            ledger_revision,
            date: "2026-12-10".into(),
            earliest_date: "2026-12-01".into(),
            state: "watching".into(),
            watch_label: "监听中".into(),
            magpie_host: "http://127.0.0.1:4321".into(),
            ..Default::default()
        };
        snap.model_usage.push(ModelUsage {
            session: "sess-1".into(),
            agent: "codex".into(),
            model: "claude-opus-4".into(),
            requests: 5,
            tokens: 12_000,
            ..Default::default()
        });
        snap.recent_requests.push(RecentRequest {
            session: "sess-1".into(),
            agent: "codex".into(),
            start: 1_700_000_000_000,
            end: 1_700_000_005_000,
            output: 2400,
            ..Default::default()
        });
        snap.caller_key_names
            .insert("k1".into(), "Primary Key".into());
        snap.model_prices.insert(
            "claude-opus-4".into(),
            ModelPrice {
                input: 15.0,
                output: 75.0,
                cache_read: 1.5,
                tiered: false,
            },
        );
        snap
    }

    #[test]
    fn route_update_payload_omits_heavy_ledger_when_unchanged_and_keeps_full_when_changed() {
        let snap = sample_snapshot(2, 7);

        let full = route_update_payload(&snap, false);
        assert!(full.get("ledgerUnchanged").is_none());
        assert_eq!(full["modelUsage"].as_array().unwrap().len(), 1);
        assert_eq!(full["recentRequests"].as_array().unwrap().len(), 1);
        assert_eq!(full["callerKeyNames"]["k1"], "Primary Key");
        assert!(full["modelPrices"]["claude-opus-4"].is_object());

        let delta = route_update_payload(&snap, true);
        assert_eq!(delta["ledgerUnchanged"], Value::Bool(true));
        assert!(delta.get("modelUsage").is_none());
        assert!(delta.get("recentRequests").is_none());
        assert!(delta.get("callerKeyNames").is_none());
        assert!(delta.get("modelPrices").is_none());
        assert_eq!(delta["revision"], 2);
        assert_eq!(delta["ledgerRevision"], 7);
        assert_eq!(delta["date"], "2026-12-10");

        // 同账本修订但快照修订递增 -> 判定未变；账本修订变化 -> 判定变化
        let next_live = sample_snapshot(3, 7);
        assert!(heavy_ledger_unchanged(&snap, &next_live));
        let next_ledger = sample_snapshot(4, 8);
        assert!(!heavy_ledger_unchanged(&snap, &next_ledger));
    }

    #[test]
    fn remote_delta_hydration_restores_omitted_heavy_ledger_fields() {
        let previous = sample_snapshot(1, 7);
        let mut next = sample_snapshot(2, 7);
        next.watch_label = "新状态".into();
        let delta_json = route_update_payload(&next, true);
        assert_eq!(delta_json["ledgerUnchanged"], Value::Bool(true));

        let mut decoded: RouteSnapshot = serde_json::from_value(delta_json.clone()).unwrap();
        assert!(decoded.model_usage.is_empty());
        assert!(decoded.recent_requests.is_empty());
        assert!(decoded.caller_key_names.is_empty());
        assert!(decoded.model_prices.is_empty());

        hydrate_remote_delta(&delta_json, &mut decoded, &previous);
        assert_eq!(decoded.watch_label, "新状态");
        assert_eq!(decoded.model_usage, previous.model_usage);
        assert_eq!(decoded.recent_requests, previous.recent_requests);
        assert_eq!(decoded.caller_key_names, previous.caller_key_names);
        assert_eq!(decoded.model_prices, previous.model_prices);
        assert!(heavy_ledger_unchanged(&previous, &decoded));
    }
}
