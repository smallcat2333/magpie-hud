//! Windows WebView2 低内存目标与托盘隐藏挂起控制。
//!
//! 非 Windows 平台全部为无操作空实现；所有 COM 调用均安全降级，兼容旧版 WebView2 Runtime。

use std::sync::atomic::{AtomicBool, Ordering};
use tauri::WebviewWindow;

struct WindowPowerState {
    low_mem: AtomicBool,
    suspended: AtomicBool,
}

impl WindowPowerState {
    const fn new() -> Self {
        Self {
            low_mem: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
        }
    }

    fn reset(&self) {
        self.low_mem.store(false, Ordering::Release);
        self.suspended.store(false, Ordering::Release);
    }
}

static MAIN_STATE: WindowPowerState = WindowPowerState::new();
static DETAILS_STATE: WindowPowerState = WindowPowerState::new();

fn state_for(label: &str) -> Option<&'static WindowPowerState> {
    match label {
        "main" => Some(&MAIN_STATE),
        "usage-details" => Some(&DETAILS_STATE),
        _ => None,
    }
}

/// 重置已销毁窗口的缓存功耗状态，确保下次重建时状态一致。
pub fn reset_window_state(label: &str) {
    if let Some(state) = state_for(label) {
        state.reset();
    }
}

/// 切换 WebView2 内存使用目标等级（Low / Normal）。
pub fn set_memory_target_low(window: &WebviewWindow, low: bool) {
    let Some(state) = state_for(window.label()) else {
        return;
    };
    if state.low_mem.swap(low, Ordering::AcqRel) == low {
        return;
    }
    #[cfg(windows)]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        };
        use windows_core::Interface;

        let desired = &state.low_mem;
        let _ = window.with_webview(move |wv| {
            let level = if desired.load(Ordering::Acquire) {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
            } else {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
            };
            unsafe {
                if let Ok(core) = wv.controller().CoreWebView2() {
                    if let Ok(wv19) = core.cast::<ICoreWebView2_19>() {
                        let _ = wv19.SetMemoryUsageTargetLevel(level);
                    }
                }
            }
        });
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// 挂起或恢复隐藏窗口的 WebView2 渲染进程。
/// 挂起仅在窗口实际不可见（如隐藏到托盘）时生效；恢复立即执行。
pub fn set_suspended(window: &WebviewWindow, suspend: bool) {
    let Some(state) = state_for(window.label()) else {
        return;
    };
    if suspend && window.is_visible().unwrap_or(true) {
        return;
    }
    if state.suspended.swap(suspend, Ordering::AcqRel) == suspend {
        return;
    }
    #[cfg(windows)]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
        use webview2_com::TrySuspendCompletedHandler;
        use windows_core::Interface;

        let desired = &state.suspended;
        let _ = window.with_webview(move |wv| {
            let want_suspend = desired.load(Ordering::Acquire);
            unsafe {
                let Ok(core) = wv.controller().CoreWebView2() else {
                    return;
                };
                let Ok(wv3) = core.cast::<ICoreWebView2_3>() else {
                    return;
                };
                if want_suspend {
                    let handler = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
                    let _ = wv3.TrySuspend(&handler);
                } else {
                    let _ = wv3.Resume();
                }
            }
        });
    }
    #[cfg(not(windows))]
    let _ = window;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_known_window_labels_and_resets_cleanly() {
        assert!(state_for("main").is_some());
        assert!(state_for("usage-details").is_some());
        assert!(state_for("unknown").is_none());

        DETAILS_STATE.low_mem.store(true, Ordering::Release);
        DETAILS_STATE.suspended.store(true, Ordering::Release);
        reset_window_state("usage-details");
        assert!(!DETAILS_STATE.low_mem.load(Ordering::Acquire));
        assert!(!DETAILS_STATE.suspended.load(Ordering::Acquire));
    }
}
