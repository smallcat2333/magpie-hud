mod backdrop;
mod config;
mod connection;
mod desktop_data;
mod occlusion;
mod placement;
mod remote;
mod single;
mod webview_power;
mod winmon;

use config::{save_config, WindowPlacement};
use desktop_data::Runtime;
#[cfg(test)]
use hud_core::query::parse_month;
use hud_core::{details, usage::RouteSnapshot};
use placement::{constrain, monitor_for_window, PhysicalRect};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, PhysicalPosition, PhysicalSize,
    WebviewWindow,
};

struct WindowSave {
    normal: Mutex<Option<WindowPlacement>>,
    dirty: AtomicBool,
    worker: AtomicBool,
}

impl WindowSave {
    fn new(initial: Option<WindowPlacement>) -> Self {
        Self {
            normal: Mutex::new(initial),
            dirty: AtomicBool::new(false),
            worker: AtomicBool::new(false),
        }
    }

    fn remember(&self, placement: WindowPlacement) -> bool {
        let mut normal = self.normal.lock().expect("窗口位置锁损坏");
        if *normal == Some(placement) {
            return false;
        }
        *normal = Some(placement);
        true
    }

    fn cached(&self) -> Option<WindowPlacement> {
        *self.normal.lock().expect("窗口位置锁损坏")
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StartupState {
    snapshot: RouteSnapshot,
    pinned: bool,
    visible: bool,
    timezone: String,
    #[serde(rename = "serverNow")]
    server_now: String,
}

struct VisibilityState {
    main: occlusion::VisibilityTracker,
    details: occlusion::VisibilityTracker,
    #[cfg(windows)]
    main_hwnd: isize,
    #[cfg(windows)]
    details_hwnd: isize,
    seq: u64,
    stop: bool,
}

struct VisibilityCoordinator {
    state: Mutex<VisibilityState>,
    wake: Condvar,
}

impl VisibilityCoordinator {
    fn new() -> Self {
        Self {
            state: Mutex::new(VisibilityState {
                main: occlusion::VisibilityTracker::new(2),
                details: occlusion::VisibilityTracker::new(2),
                #[cfg(windows)]
                main_hwnd: 0,
                #[cfg(windows)]
                details_hwnd: 0,
                seq: 0,
                stop: false,
            }),
            wake: Condvar::new(),
        }
    }

    fn register_window(&self, label: &str, window: &WebviewWindow) {
        #[cfg(windows)]
        {
            let raw = window.hwnd().map(|h| h.0 as isize).unwrap_or(0);
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if label == "main" {
                state.main_hwnd = raw;
            } else if label == "usage-details" {
                state.details_hwnd = raw;
            }
            state.seq = state.seq.wrapping_add(1);
            self.wake.notify_all();
        }
        #[cfg(not(windows))]
        {
            let _ = (label, window);
            self.notify();
        }
    }

    fn unregister_details(&self) {
        #[cfg(windows)]
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.details_hwnd = 0;
            state.seq = state.seq.wrapping_add(1);
            self.wake.notify_all();
        }
        #[cfg(not(windows))]
        self.notify();
    }

    fn notify(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.seq = state.seq.wrapping_add(1);
        self.wake.notify_all();
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stop = true;
        state.seq = state.seq.wrapping_add(1);
        self.wake.notify_all();
    }

    fn current_seq(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).seq
    }

    fn observe_samples(
        &self,
        main_raw: occlusion::WindowVisibility,
        details_raw: occlusion::WindowVisibility,
    ) -> (bool, bool, bool, bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let main_vis = state.main.observe(main_raw);
        let details_vis = state.details.observe(details_raw);
        let both_hidden = main_raw == occlusion::WindowVisibility::Hidden
            && details_raw == occlusion::WindowVisibility::Hidden;
        (main_vis, details_vis, main_vis || details_vis, both_hidden)
    }

    fn wait_next_cycle(&self, start_seq: u64, both_hidden: bool, active_poll: Duration) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stop {
            return false;
        }
        if state.seq != start_seq {
            return true;
        }
        state = if both_hidden {
            // 主窗与详情窗均隐藏时零唤醒挂起，等待显示/创建/焦点/退出事件唤醒。
            self.wake
                .wait_while(state, |s| !s.stop && s.seq == start_seq)
                .unwrap_or_else(|e| e.into_inner())
        } else {
            // 显示中定时检查遮挡，显隐/焦点事件立即唤醒。
            let (next, _) = self
                .wake
                .wait_timeout_while(state, active_poll, |s| !s.stop && s.seq == start_seq)
                .unwrap_or_else(|e| e.into_inner());
            next
        };
        !state.stop
    }

    fn sample_and_apply(&self, app: &AppHandle) -> bool {
        #[cfg(windows)]
        let (main_raw, details_raw) = {
            let (m, d) = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                (state.main_hwnd, state.details_hwnd)
            };
            (occlusion::probe_hwnd(m), occlusion::probe_hwnd(d))
        };
        #[cfg(target_os = "macos")]
        let (main_raw, details_raw) = {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let app_handle = app.clone();
            if app
                .run_on_main_thread(move || {
                    let main = app_handle
                        .get_webview_window("main")
                        .map(|w| occlusion::probe_macos_window_on_main(&w))
                        .unwrap_or(occlusion::WindowVisibility::Hidden);
                    let details = app_handle
                        .get_webview_window("usage-details")
                        .map(|w| occlusion::probe_macos_window_on_main(&w))
                        .unwrap_or(occlusion::WindowVisibility::Hidden);
                    let _ = tx.send((main, details));
                })
                .is_err()
            {
                return false;
            }
            let Ok(samples) = rx.recv_timeout(Duration::from_millis(150)) else {
                // 主线程忙或退出中时跳过本轮采样，避免误判显隐或死锁。
                return false;
            };
            samples
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let (main_raw, details_raw) = (
            app.get_webview_window("main")
                .map(|w| occlusion::probe_window(&w))
                .unwrap_or(occlusion::WindowVisibility::Hidden),
            app.get_webview_window("usage-details")
                .map(|w| occlusion::probe_window(&w))
                .unwrap_or(occlusion::WindowVisibility::Hidden),
        );
        let (main_visible, details_visible, any_visible, both_hidden) =
            self.observe_samples(main_raw, details_raw);
        desktop_data::set_window_visibility(app, main_visible, any_visible);
        if let Some(window) = app.get_webview_window("main") {
            if main_visible {
                webview_power::set_suspended(&window, false);
                webview_power::set_memory_target_low(&window, false);
            } else {
                webview_power::set_memory_target_low(&window, true);
                if main_raw == occlusion::WindowVisibility::Hidden {
                    webview_power::set_suspended(&window, true);
                }
            }
        }
        if let Some(window) = app.get_webview_window("usage-details") {
            webview_power::set_memory_target_low(&window, !details_visible);
        }
        both_hidden
    }
}

fn start_visibility_monitor(app: AppHandle) {
    let coordinator = app.state::<Arc<VisibilityCoordinator>>().inner().clone();
    std::thread::spawn(move || loop {
        let start_seq = coordinator.current_seq();
        let both_hidden = coordinator.sample_and_apply(&app);
        if !coordinator.wait_next_cycle(start_seq, both_hidden, Duration::from_millis(750)) {
            break;
        }
    });
}

fn wake_visibility(app: &AppHandle) {
    app.state::<Arc<VisibilityCoordinator>>().notify();
}

struct DetailsWindowLock(tauri::async_runtime::Mutex<()>);
pub use single::raise_existing_instance;

pub fn run() {
    tauri::Builder::default()
        .manage(Arc::new(Mutex::new(Runtime::new())))
        .manage(Mutex::new(details::DetailContext::default()))
        .manage(DetailsWindowLock(tauri::async_runtime::Mutex::new(())))
        .manage(Arc::new(VisibilityCoordinator::new()))
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            setup_window(app.handle())?;
            setup_tray(app.handle())?;
            single::start_wake_listener(app.handle().clone(), show_main_window);
            desktop_data::start_source(app.handle().clone());
            start_visibility_monitor(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            startup_state,
            desktop_data::connection_settings,
            desktop_data::test_connection,
            desktop_data::save_connection,
            desktop_data::forget_connection,
            query_date_stats,
            query_recent_days,
            query_month_usage,
            open_usage_details,
            usage_details_context,
            query_usage_details,
            query_usage_details_view,
            query_hourly_costs,
            query_model_costs,
            query_route_history,
            set_pinned,
            autostart,
            reset_window_position,
            reset_config_to_default,
            open_config_dir,
            hide_window,
            close_window
        ])
        .build(tauri::generate_context!())
        .expect("MagpieHUD 启动失败")
        .run(|app_handle, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                single::stop_wake_listener();
                app_handle.state::<Arc<VisibilityCoordinator>>().stop();
            }
        });
}

fn setup_window(app: &AppHandle) -> tauri::Result<()> {
    let config = app
        .state::<Arc<Mutex<Runtime>>>()
        .lock()
        .expect("状态锁损坏")
        .config
        .clone();
    let window = app.get_webview_window("main").expect("缺少 main 窗口");
    window.set_always_on_top(config.always_on_top)?;
    if let Some(placement) = config.window.filter(stable_window) {
        let width = placement.width.max(360.0);
        let height = placement.height.max(280.0);
        window.set_position(LogicalPosition::new(placement.x, placement.y))?;
        window.set_size(LogicalSize::new(width, height))?;
    }
    constrain_current(&window)?;
    backdrop::apply(&window)?;
    window.show()?;
    window.unminimize()?;

    let _ = remember_window(app);
    app.state::<Arc<VisibilityCoordinator>>()
        .register_window("main", &window);
    let handle = app.clone();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
            if let Some(window) = handle.get_webview_window("main") {
                if window.is_minimized().unwrap_or(false) {
                    let _ = window.hide();
                    let _ = window.unminimize();
                    webview_power::set_memory_target_low(&window, true);
                    webview_power::set_suspended(&window, true);
                    wake_visibility(&handle);
                } else {
                    if let Some(placement) = stable_outer_placement(&window) {
                        let state = handle.state::<Arc<Mutex<Runtime>>>();
                        state
                            .lock()
                            .expect("状态锁损坏")
                            .window_save
                            .remember(placement);
                    }
                    wake_visibility(&handle);
                }
            }
            schedule_window_save(&handle);
        }
        tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Focused(false) => {
            let _ = remember_window(&handle);
            wake_visibility(&handle);
        }
        tauri::WindowEvent::Focused(true) => {
            wake_visibility(&handle);
        }
        _ => {}
    });
    Ok(())
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = tauri::menu::MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>)?;
    let hide = tauri::menu::MenuItem::with_id(app, "hide", "隐藏窗口", true, None::<&str>)?;
    let reset =
        tauri::menu::MenuItem::with_id(app, "reset", "重置 HUD 浮窗位置", true, None::<&str>)?;
    let reset_details = tauri::menu::MenuItem::with_id(
        app,
        "reset-details",
        "重置用量详情位置",
        true,
        None::<&str>,
    )?;
    let open_config =
        tauri::menu::MenuItem::with_id(app, "open-config-dir", "打开配置目录", true, None::<&str>)?;
    let reset_cfg =
        tauri::menu::MenuItem::with_id(app, "reset-config", "重置配置为默认", true, None::<&str>)?;
    let separator = tauri::menu::PredefinedMenuItem::separator(app)?;
    let exit = tauri::menu::MenuItem::with_id(app, "exit", "退出", true, None::<&str>)?;
    let menu = tauri::menu::Menu::with_items(
        app,
        &[
            &show,
            &hide,
            &reset,
            &reset_details,
            &open_config,
            &reset_cfg,
            &separator,
            &exit,
        ],
    )?;
    let tray_builder = tauri::tray::TrayIconBuilder::with_id("main")
        .tooltip("Magpie HUD")
        .menu(&menu)
        .icon(app.default_window_icon().expect("缺少应用图标").clone());
    #[cfg(target_os = "macos")]
    let tray_builder = tray_builder.show_menu_on_left_click(false);
    let tray = tray_builder
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "hide" => hide_main_window(app),
            "reset" => {
                if let Err(error) = reset_window_position(app.clone()) {
                    let _ = app.emit("config-error", error);
                }
            }
            "reset-details" => {
                if let Err(error) = reset_details_position(app) {
                    let _ = app.emit("config-error", error);
                }
            }
            "open-config-dir" => {
                if let Err(error) = open_config_dir() {
                    let _ = app.emit("config-error", error);
                }
            }
            "reset-config" => {
                if let Err(error) = reset_config_to_default(app.clone()) {
                    let _ = app.emit("config-error", error);
                }
            }
            "exit" => {
                let _ = remember_details(app);
                let _ = remember_window(app);
                single::stop_wake_listener();
                app.state::<Arc<VisibilityCoordinator>>().stop();
                desktop_data::stop_source(app);
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;

    tray.on_tray_icon_event(|tray, event| {
        if let tauri::tray::TrayIconEvent::Click {
            button: tauri::tray::MouseButton::Left,
            button_state: tauri::tray::MouseButtonState::Up,
            ..
        } = event
        {
            #[cfg(target_os = "macos")]
            toggle_main_window(tray.app_handle());
            #[cfg(not(target_os = "macos"))]
            show_main_window(tray.app_handle());
        }
    });
    Ok(())
}

#[tauri::command]
fn startup_state(app: AppHandle) -> StartupState {
    let (snapshot, visible, timezone, server_clock_offset_ms) = {
        let state = app.state::<Arc<Mutex<Runtime>>>();
        let runtime = state.lock().expect("状态锁损坏");
        (
            (*runtime.snapshot).clone(),
            runtime.main_visible,
            runtime.timezone.clone(),
            runtime.server_clock_offset_ms,
        )
    };
    let pinned = app
        .get_webview_window("main")
        .expect("缺少窗口")
        .is_always_on_top()
        .unwrap_or(true);
    let server_now =
        (chrono::Utc::now() + chrono::Duration::milliseconds(server_clock_offset_ms)).to_rfc3339();
    StartupState {
        snapshot,
        pinned,
        visible,
        timezone,
        server_now,
    }
}

#[tauri::command]
async fn open_usage_details(app: AppHandle, context: details::DetailContext) -> Result<(), String> {
    if !["tokens", "speed", "cost", "cache", "calls", "average"].contains(&context.metric.as_str())
    {
        return Err("未知统计指标".into());
    }
    let gate = app.state::<DetailsWindowLock>();
    let _opening = gate.0.lock().await;
    *app.state::<Mutex<details::DetailContext>>()
        .lock()
        .map_err(|_| "详情状态锁损坏")? = context.clone();
    if let Some(window) = app.get_webview_window("usage-details") {
        webview_power::set_memory_target_low(&window, false);
        window
            .emit("usage-details-context", &context)
            .map_err(|e| e.to_string())?;
        window.unminimize().map_err(|e| e.to_string())?;
        if !window.is_maximized().unwrap_or(false) {
            constrain_current(&window).map_err(|e| e.to_string())?;
        }
        window.show().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())?;
        wake_visibility(&app);
    } else {
        let window = tauri::WebviewWindowBuilder::new(
            &app,
            "usage-details",
            tauri::WebviewUrl::App("details.html".into()),
        )
        .title("Magpie HUD · 用量详情")
        .inner_size(960.0, 720.0)
        .min_inner_size(480.0, 480.0)
        .resizable(true)
        .decorations(false)
        .shadow(false)
        .transparent(true)
        .visible(false)
        .center()
        .build()
        .map_err(|e| e.to_string())?;
        let saved = app
            .state::<Arc<Mutex<Runtime>>>()
            .lock()
            .map_err(|_| "状态锁损坏")?
            .config
            .details_window;
        if let Some(saved) = saved.filter(stable_window) {
            window
                .set_size(LogicalSize::new(
                    saved.width.max(480.0),
                    saved.height.max(480.0),
                ))
                .map_err(|e| e.to_string())?;
            window
                .set_position(LogicalPosition::new(saved.x, saved.y))
                .map_err(|e| e.to_string())?;
        }
        constrain_current(&window).map_err(|e| e.to_string())?;
        backdrop::apply(&window).map_err(|e| e.to_string())?;
        window.show().map_err(|e| e.to_string())?;
        let _ = remember_details(&app);
        app.state::<Arc<VisibilityCoordinator>>()
            .register_window("usage-details", &window);
        let handle = app.clone();
        window.on_window_event(move |event| match event {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                if let Some(window) = handle.get_webview_window("usage-details") {
                    if let Some(rect) = stable_outer_placement(&window) {
                        handle
                            .state::<Arc<Mutex<Runtime>>>()
                            .lock()
                            .expect("状态锁损坏")
                            .details_save
                            .remember(rect);
                    }
                }
                wake_visibility(&handle);
                schedule_details_save(&handle);
            }
            tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Focused(false) => {
                let _ = remember_details(&handle);
                wake_visibility(&handle);
            }
            tauri::WindowEvent::Focused(true) => wake_visibility(&handle),
            tauri::WindowEvent::Destroyed => {
                webview_power::reset_window_state("usage-details");
                desktop_data::clear_local_detail_cache(&handle);
                handle
                    .state::<Arc<VisibilityCoordinator>>()
                    .unregister_details();
            }
            _ => {}
        });
    }
    Ok(())
}

#[tauri::command]
fn usage_details_context(app: AppHandle) -> details::DetailContext {
    app.state::<Mutex<details::DetailContext>>()
        .lock()
        .expect("详情状态锁损坏")
        .clone()
}

#[tauri::command]
async fn query_usage_details(
    app: AppHandle,
    start: String,
    end: String,
    filters: Option<details::DetailFilters>,
) -> Result<Value, String> {
    desktop_data::query(
        app,
        "query_usage_details_overview",
        json!({"start":start,"end":end,"filters":filters}),
    )
    .await
}

#[tauri::command]
async fn query_usage_details_view(app: AppHandle, query: Value) -> Result<Value, String> {
    desktop_data::query(app, "query_usage_details_view", json!({"query":query})).await
}

#[tauri::command]
async fn query_hourly_costs(
    app: AppHandle,
    date: String,
    source_key: String,
) -> Result<Value, String> {
    desktop_data::query(
        app,
        "query_hourly_costs",
        json!({"date":date,"sourceKey":source_key}),
    )
    .await
}

#[tauri::command]
async fn query_model_costs(
    app: AppHandle,
    session: Option<String>,
    source_key: Option<String>,
    date: Option<String>,
) -> Result<Value, String> {
    desktop_data::query(
        app,
        "query_model_costs",
        json!({"session":session,"sourceKey":source_key,"date":date}),
    )
    .await
}

#[tauri::command]
async fn query_route_history(
    app: AppHandle,
    session: String,
    subagent: Option<String>,
    limit: Option<usize>,
) -> Result<Value, String> {
    desktop_data::query(
        app,
        "query_route_history",
        json!({"session":session,"subagent":subagent,"limit":limit}),
    )
    .await
}

#[tauri::command]
async fn query_date_stats(app: AppHandle, date: String) -> Result<Value, String> {
    desktop_data::query(app, "query_date_stats", json!({"date":date})).await
}

#[tauri::command]
async fn query_recent_days(
    app: AppHandle,
    date: String,
    days: Option<u32>,
) -> Result<Value, String> {
    desktop_data::query(
        app,
        "query_recent_days",
        json!({ "date": date, "days": days }),
    )
    .await
}

#[tauri::command]
async fn query_month_usage(app: AppHandle, month: String) -> Result<Value, String> {
    desktop_data::query(app, "query_month_usage", json!({"month":month})).await
}

#[tauri::command]
fn autostart(enabled: Option<bool>) -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let launcher = auto_launch::AutoLaunchBuilder::new()
        .set_app_name("Magpie HUD")
        .set_app_path(exe.to_str().ok_or("无法识别程序路径")?)
        .set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser)
        .build()
        .map_err(|err| err.to_string())?;
    if let Some(enabled) = enabled {
        let result = if enabled {
            launcher.enable()
        } else {
            launcher.disable()
        };
        result.map_err(|err| err.to_string())?;
    }
    launcher.is_enabled().map_err(|err| err.to_string())
}

#[tauri::command]
fn set_pinned(app: AppHandle, pinned: bool) -> Result<bool, String> {
    let window = app.get_webview_window("main").ok_or("窗口不存在")?;
    let state = app.state::<Arc<Mutex<Runtime>>>();
    let (previous, next) = {
        let runtime = state.lock().map_err(|_| "状态锁损坏")?;
        if let Some(error) = &runtime.config_error {
            return Err(error.clone());
        }
        let previous = runtime.config.clone();
        let mut next = previous.clone();
        next.always_on_top = pinned;
        if let Some(placement) = runtime.window_save.cached() {
            next.window = Some(placement);
        }
        (previous, next)
    };
    let path = config::config_path();
    save_config(&path, &next)?;
    if let Err(error) = window.set_always_on_top(pinned) {
        let _ = save_config(&path, &previous);
        return Err(error.to_string());
    }
    let mut runtime = state.lock().map_err(|_| "状态锁损坏")?;
    runtime.config = next;
    Ok(pinned)
}

#[tauri::command]
fn reset_config_to_default(app: AppHandle) -> Result<(), String> {
    let path = config::config_path();
    let default = config::reset_config(&path)?;
    {
        let state = app.state::<Arc<Mutex<Runtime>>>();
        let mut runtime = state.lock().map_err(|_| "状态锁损坏")?;
        runtime.config = default.clone();
        runtime.config_error = None;
        *runtime
            .window_save
            .normal
            .lock()
            .map_err(|_| "窗口位置锁损坏")? = None;
        *runtime
            .details_save
            .normal
            .lock()
            .map_err(|_| "详情位置锁损坏")? = None;
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_always_on_top(default.always_on_top);
    }
    desktop_data::start_source(app.clone());
    let _ = app.emit("config-error", "");
    Ok(())
}

#[tauri::command]
fn open_config_dir() -> Result<(), String> {
    let path = config::config_path();
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir).map_err(|error| format!("无法创建配置目录：{error}"))?;
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(dir);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(dir);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(dir);
        c
    };
    cmd.spawn()
        .map_err(|error| format!("无法打开配置目录：{error}"))?;
    Ok(())
}

#[tauri::command]
fn reset_window_position(app: AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("窗口不存在")?;
    webview_power::set_suspended(&window, false);
    webview_power::set_memory_target_low(&window, false);
    window.unminimize().map_err(|error| error.to_string())?;
    window.unmaximize().map_err(|error| error.to_string())?;
    window.show().map_err(|error| error.to_string())?;
    let scale = window.scale_factor().map_err(|error| error.to_string())?;
    let width = (1120.0 * scale).round().max(1.0) as u32;
    let height = (400.0 * scale).round().max(1.0) as u32;
    let position = window.outer_position().map_err(|error| error.to_string())?;
    let current = PhysicalRect {
        x: position.x,
        y: position.y,
        width,
        height,
    };
    let work = current_work_area(&window, current).ok_or("找不到当前显示器工作区")?;
    let target = constrain(current, work);
    let x = work
        .x
        .saturating_add(work.width.saturating_sub(target.width) as i32 / 2);
    let y = work
        .y
        .saturating_add(work.height.saturating_sub(target.height) as i32 / 2);
    window
        .set_size(PhysicalSize::new(target.width, target.height))
        .map_err(|error| error.to_string())?;
    window
        .set_position(PhysicalPosition::new(x, y))
        .map_err(|error| error.to_string())?;
    constrain_current(&window).map_err(|error| error.to_string())?;
    remember_window(&app).map_err(|error| error.to_string())?;
    wake_visibility(&app);
    window.set_focus().map_err(|error| error.to_string())
}

fn reset_details_position(app: &AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("usage-details") {
        webview_power::set_memory_target_low(&window, false);
        window.unminimize().map_err(|e| e.to_string())?;
        window.unmaximize().map_err(|e| e.to_string())?;
        window
            .set_size(LogicalSize::new(960.0, 720.0))
            .map_err(|e| e.to_string())?;
        window.center().map_err(|e| e.to_string())?;
        constrain_current(&window).map_err(|e| e.to_string())?;
        window.show().map_err(|e| e.to_string())?;
        remember_details(app)?;
        wake_visibility(app);
        window.set_focus().map_err(|e| e.to_string())
    } else {
        let state = app.state::<Arc<Mutex<Runtime>>>();
        let next = {
            let runtime = state.lock().map_err(|_| "状态锁损坏")?;
            if let Some(error) = &runtime.config_error {
                return Err(error.clone());
            }
            let mut config = runtime.config.clone();
            config.details_window = None;
            config
        };
        save_config(&config::config_path(), &next)?;
        let mut runtime = state.lock().map_err(|_| "状态锁损坏")?;
        runtime.config = next;
        *runtime
            .details_save
            .normal
            .lock()
            .map_err(|_| "详情位置锁损坏")? = None;
        Ok(())
    }
}

fn remember_details(app: &AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("usage-details") {
        if let Some(rect) = stable_outer_placement(&window) {
            app.state::<Arc<Mutex<Runtime>>>()
                .lock()
                .map_err(|_| "状态锁损坏")?
                .details_save
                .remember(rect);
        }
    }
    persist_details(app)
}

fn persist_details(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<Arc<Mutex<Runtime>>>();
    let next = {
        let runtime = state.lock().map_err(|_| "状态锁损坏")?;
        if let Some(error) = &runtime.config_error {
            return Err(error.clone());
        }
        let placement = runtime.details_save.cached();
        if runtime.config.details_window == placement {
            return Ok(());
        }
        let mut config = runtime.config.clone();
        config.details_window = placement;
        config
    };
    save_config(&config::config_path(), &next)?;
    let mut runtime = state.lock().map_err(|_| "状态锁损坏")?;
    runtime.config = next;
    Ok(())
}

fn schedule_details_save(app: &AppHandle) {
    let save = app
        .state::<Arc<Mutex<Runtime>>>()
        .lock()
        .expect("状态锁损坏")
        .details_save
        .clone();
    save.dirty.store(true, Ordering::Release);
    if save.worker.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || loop {
        save.dirty.store(false, Ordering::Release);
        std::thread::sleep(Duration::from_millis(250));
        if save.dirty.load(Ordering::Acquire) {
            continue;
        }
        if let Err(error) = persist_details(&app) {
            let _ = app.emit("config-error", error);
        }
        save.worker.store(false, Ordering::Release);
        if save.dirty.load(Ordering::Acquire) {
            schedule_details_save(&app);
        }
        break;
    });
}

#[tauri::command]
fn hide_window(app: AppHandle) -> Result<(), String> {
    hide_main_window(&app);
    Ok(())
}

#[tauri::command]
fn close_window(app: AppHandle) {
    let _ = remember_details(&app);
    let _ = remember_window(&app);
    single::stop_wake_listener();
    app.state::<Arc<VisibilityCoordinator>>().stop();
    desktop_data::stop_source(&app);
    app.exit(0);
}

#[cfg(target_os = "macos")]
fn toggle_main_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let visible = window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false);
    if visible {
        hide_main_window(app);
    } else {
        show_main_window(app);
    }
}

fn show_main_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    webview_power::set_suspended(&window, false);
    webview_power::set_memory_target_low(&window, false);
    let _ = window.unminimize();
    let _ = constrain_current(&window);
    let _ = window.show();
    let _ = window.set_focus();
    #[cfg(target_os = "macos")]
    occlusion::activate_macos_app();
    wake_visibility(app);
}

fn hide_main_window(app: &AppHandle) {
    let _ = remember_window(app);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
        webview_power::set_memory_target_low(&window, true);
        webview_power::set_suspended(&window, true);
    }
    wake_visibility(app);
}

fn schedule_window_save(app: &AppHandle) {
    let save = app
        .state::<Arc<Mutex<Runtime>>>()
        .lock()
        .expect("状态锁损坏")
        .window_save
        .clone();
    save.dirty.store(true, Ordering::Release);
    if save.worker.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || loop {
        save.dirty.store(false, Ordering::Release);
        std::thread::sleep(Duration::from_millis(250));
        if save.dirty.load(Ordering::Acquire) {
            continue;
        }
        let result = persist_window(&app);
        if let Err(error) = result {
            let _ = app.emit("config-error", error);
        }
        save.worker.store(false, Ordering::Release);
        if save.dirty.load(Ordering::Acquire) {
            schedule_window_save(&app);
        }
        break;
    });
}

fn persist_window(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<Arc<Mutex<Runtime>>>();
    let next = {
        let runtime = state.lock().map_err(|_| "状态锁损坏")?;
        if let Some(error) = &runtime.config_error {
            return Err(error.clone());
        }
        let Some(placement) = runtime.window_save.cached() else {
            return Ok(());
        };
        if runtime.config.window == Some(placement) {
            return Ok(());
        }
        let mut config = runtime.config.clone();
        config.window = Some(placement);
        config
    };
    save_config(&config::config_path(), &next)?;
    let mut runtime = state.lock().map_err(|_| "状态锁损坏")?;
    runtime.config = next;
    Ok(())
}

fn remember_window(app: &AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("缺少窗口")?;
    let placement = stable_outer_placement(&window);
    {
        let state = app.state::<Arc<Mutex<Runtime>>>();
        let runtime = state.lock().expect("状态锁损坏");
        if let Some(placement) = placement {
            runtime.window_save.remember(placement);
        }
        runtime.window_save.dirty.store(false, Ordering::Release);
    }
    let result = persist_window(app);
    if let Err(error) = &result {
        let _ = app.emit("config-error", error);
    }
    result
}

fn stable_outer_placement(window: &WebviewWindow) -> Option<WindowPlacement> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible, IsZoomed};
        let hwnd = HWND(window.hwnd().ok()?.0);

        if unsafe {
            IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool()
        } {
            return None;
        }
    }
    if window.is_minimized().ok()?
        || window.is_maximized().ok()?
        || !window.is_visible().unwrap_or(false)
    {
        return None;
    }
    let position = window.outer_position().ok()?;
    let size = window.outer_size().ok()?;
    let scale = window.scale_factor().ok()?;
    let placement = WindowPlacement {
        x: position.x as f64 / scale,
        y: position.y as f64 / scale,
        width: size.width as f64 / scale,
        height: size.height as f64 / scale,
    };
    stable_window(&placement).then_some(placement)
}

fn stable_window(placement: &WindowPlacement) -> bool {
    [placement.x, placement.y, placement.width, placement.height]
        .iter()
        .all(|value| value.is_finite())
        && placement.width >= 1.0
        && placement.height >= 1.0
        && placement.x > -30_000.0
        && placement.y > -30_000.0
}

fn current_work_area(window: &WebviewWindow, current: PhysicalRect) -> Option<PhysicalRect> {
    if let Some(monitor) = window.current_monitor().ok().flatten() {
        let area = monitor.work_area();
        if area.size.width > 0 && area.size.height > 0 {
            return Some(PhysicalRect {
                x: area.position.x,
                y: area.position.y,
                width: area.size.width,
                height: area.size.height,
            });
        }
    }
    let mut areas = winmon::work_areas();
    if areas.is_empty() {
        areas = window
            .available_monitors()
            .ok()?
            .iter()
            .map(|monitor| {
                let area = monitor.work_area();
                PhysicalRect {
                    x: area.position.x,
                    y: area.position.y,
                    width: area.size.width,
                    height: area.size.height,
                }
            })
            .filter(|area| area.width > 0 && area.height > 0)
            .collect();
    }
    monitor_for_window(current, &areas)
}

fn constrain_current(window: &WebviewWindow) -> tauri::Result<()> {
    let position = window.outer_position()?;
    let size = window.outer_size()?;
    let current = PhysicalRect {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    };
    let Some(work) = current_work_area(window, current) else {
        return Ok(());
    };
    let next = constrain(current, work);

    let scale = window.scale_factor()?;
    let (min_width, min_height) = if window.label() == "usage-details" {
        (480.0, 480.0)
    } else {
        (360.0, 280.0)
    };
    window.set_min_size(Some(PhysicalSize::new(
        ((min_width * scale) as u32).min(work.width),
        ((min_height * scale) as u32).min(work.height),
    )))?;
    window.set_size(PhysicalSize::new(next.width, next.height))?;
    window.set_position(PhysicalPosition::new(next.x, next.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_minimized_sentinel_and_empty_geometry() {
        assert!(!stable_window(&WindowPlacement {
            x: -32_000.0,
            y: 10.0,
            width: 1120.0,
            height: 400.0
        }));
        assert!(!stable_window(&WindowPlacement {
            x: 10.0,
            y: 10.0,
            width: 0.0,
            height: 400.0
        }));
        assert!(!stable_window(&WindowPlacement {
            x: f64::NAN,
            y: 10.0,
            width: 1120.0,
            height: 400.0
        }));
        assert!(stable_window(&WindowPlacement {
            x: -120.0,
            y: 40.0,
            width: 1120.0,
            height: 400.0
        }));
    }

    #[test]
    fn remembers_only_changed_normal_geometry() {
        let save = WindowSave::new(None);
        let first = WindowPlacement {
            x: 20.0,
            y: 30.0,
            width: 800.0,
            height: 500.0,
        };
        assert!(save.remember(first));
        assert!(!save.remember(first));
        assert_eq!(save.cached(), Some(first));
    }

    #[test]
    fn rejects_invalid_and_future_months_before_scanning() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 23).unwrap();
        let (label, start, end) = parse_month("2026-02", today).unwrap();
        assert_eq!(label, "2026-02");
        assert_eq!(start, chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap());
        assert_eq!(end, chrono::NaiveDate::from_ymd_opt(2026, 2, 28).unwrap());
        let (_, _, leap_end) = parse_month("2024-02", today).unwrap();
        assert_eq!(
            leap_end,
            chrono::NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
        );
        let future_leap = parse_month("2028-02", today).unwrap_err();
        assert!(future_leap.contains("未来月份"));
        let future = parse_month("2026-11", today).unwrap_err();
        assert!(future.contains("未来月份"));
        for invalid in [
            "2026-13", "2026-00", "2026-1", "2026-1-", "2026/01", "2026-01x", "12026-01",
            "2026-1a", "",
        ] {
            assert!(parse_month(invalid, today).is_err(), "{invalid} 不应通过");
        }
        let (_, _, december_end) = parse_month("2025-12", today).unwrap();
        assert_eq!(
            december_end,
            chrono::NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()
        );
        let (_, _, leap_ok) = parse_month("2024-02", today).unwrap();
        assert_eq!(
            leap_ok,
            chrono::NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
        );
    }

    #[test]
    fn visibility_coordinator_tracks_both_hidden_and_wakes_zero_poll_wait() {
        use occlusion::WindowVisibility;

        let coordinator = Arc::new(VisibilityCoordinator::new());

        // 两个窗口都隐藏时立即进入 both_hidden
        let (main_vis, details_vis, any_vis, both_hidden) =
            coordinator.observe_samples(WindowVisibility::Hidden, WindowVisibility::Hidden);
        assert!(!main_vis);
        assert!(!details_vis);
        assert!(!any_vis);
        assert!(both_hidden);

        // 仅主窗遮挡（非隐藏）时 both_hidden 为 false，且需二次确认防抖
        let (main_vis, details_vis, any_vis, both_hidden) =
            coordinator.observe_samples(WindowVisibility::Visible, WindowVisibility::Hidden);
        assert!(main_vis);
        assert!(!details_vis);
        assert!(any_vis);
        assert!(!both_hidden);

        let (main_vis, _, _, both_hidden) =
            coordinator.observe_samples(WindowVisibility::Occluded, WindowVisibility::Hidden);
        assert!(main_vis);
        assert!(!both_hidden);
        let (main_vis, _, any_vis, both_hidden) =
            coordinator.observe_samples(WindowVisibility::Occluded, WindowVisibility::Hidden);
        assert!(!main_vis);
        assert!(!any_vis);
        assert!(!both_hidden);

        // 若采样期间（current_seq 之后）发生 notify，wait_next_cycle 必须立即返回不丢唤醒
        let start_seq = coordinator.current_seq();
        coordinator.notify();
        assert!(coordinator.wait_next_cycle(start_seq, true, Duration::from_secs(60)));

        // both_hidden=true 时无限等待，直到 notify 唤醒
        let start_seq = coordinator.current_seq();
        let bg = Arc::clone(&coordinator);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let cont = bg.wait_next_cycle(start_seq, true, Duration::from_secs(60));
            let _ = tx.send(cont);
        });
        assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());
        coordinator.notify();
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        handle.join().unwrap();

        // stop 立即唤醒并返回 false 退出循环
        let start_seq = coordinator.current_seq();
        let bg = Arc::clone(&coordinator);
        let handle = std::thread::spawn(move || {
            bg.wait_next_cycle(start_seq, true, Duration::from_secs(60))
        });
        std::thread::sleep(Duration::from_millis(20));
        coordinator.stop();
        assert!(!handle.join().unwrap());
    }
}
