//! 启动单实例检查：同一用户会话只允许一个实例，重复启动时唤醒已有实例（含托盘隐藏态）并退出。

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::OnceLock;
use tauri::AppHandle;

#[cfg(windows)]
const MUTEX_NAME: &str = "Local\\MagpieHUD-SingleInstance";
#[cfg(windows)]
const WAKE_EVENT_NAME: &str = "Local\\MagpieHUD-SingleInstance-Wake";

/// 已有实例运行时唤醒它并返回 true；否则持有单实例锁并返回 false 继续正常启动。
/// Windows 使用命名互斥锁 + 命名唤醒事件（支持唤醒隐藏到托盘的主窗口）；macOS/Linux 使用配置目录文件锁防多开。
pub fn raise_existing_instance() -> bool {
    #[cfg(windows)]
    {
        windows_impl::acquire_or_wake(MUTEX_NAME, WAKE_EVENT_NAME)
    }
    #[cfg(not(windows))]
    {
        acquire_unix_instance_lock()
    }
}

#[cfg(not(windows))]
fn acquire_unix_instance_lock() -> bool {
    let lock_path = crate::config::config_path()
        .parent()
        .map(|dir| dir.join("magpie-hud.lock"))
        .unwrap_or_else(|| std::env::temp_dir().join("magpie-hud.lock"));
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            // 保持句柄存活直到进程退出，内核自动释放锁。
            std::mem::forget(file);
            false
        }
        Err(_) => true,
    }
}

/// 在主实例启动完成后监听重复启动唤醒事件，切回主线程显示并聚焦主窗口。
pub fn start_wake_listener(app: AppHandle, on_wake: fn(&AppHandle)) {
    #[cfg(windows)]
    {
        windows_impl::start_wake_listener(app, on_wake);
    }
    #[cfg(not(windows))]
    {
        let _ = (app, on_wake);
    }
}

/// 应用退出前停止唤醒监听线程，避免阻塞退出。
pub fn stop_wake_listener() {
    #[cfg(windows)]
    {
        windows_impl::stop_wake_listener();
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::time::Duration;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
        INFINITE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

    /// 进程级单实例句柄守卫；测试里 Drop 会释放句柄，正常运行时保存在全局静态变量直到进程退出。
    pub(super) struct InstanceGuard {
        mutex: isize,
        wake_event: isize,
    }

    impl InstanceGuard {
        pub(super) fn wake_handle(&self) -> HANDLE {
            HANDLE(self.wake_event as *mut core::ffi::c_void)
        }
    }

    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            unsafe {
                if self.wake_event != 0 {
                    let _ = CloseHandle(HANDLE(self.wake_event as *mut core::ffi::c_void));
                }
                if self.mutex != 0 {
                    let _ = CloseHandle(HANDLE(self.mutex as *mut core::ffi::c_void));
                }
            }
        }
    }

    pub(super) enum AcquireOutcome {
        Primary(InstanceGuard),
        Secondary {
            #[cfg_attr(not(test), allow(dead_code))]
            signaled: bool,
        },
    }

    static INSTANCE: OnceLock<InstanceGuard> = OnceLock::new();
    static STOP_LISTENER: AtomicBool = AtomicBool::new(false);

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn signal_wake_event(event_name: &str) -> bool {
        let wide = to_wide(event_name);
        // 新实例可能在主实例刚拿到互斥锁、尚未建完唤醒事件的几毫秒内到达，短暂重试即可对齐。
        for attempt in 0..25 {
            if let Ok(handle) =
                unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr())) }
            {
                unsafe {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let ok = SetEvent(handle).is_ok();
                    let _ = CloseHandle(handle);
                    return ok;
                }
            }
            if attempt < 24 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        false
    }

    pub(super) fn try_acquire(mutex_name: &str, event_name: &str) -> AcquireOutcome {
        let mutex_wide = to_wide(mutex_name);
        let created = unsafe { CreateMutexW(None, false, PCWSTR(mutex_wide.as_ptr())) };
        let mutex_handle = match created {
            Ok(handle) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_ALREADY_EXISTS {
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    let signaled = signal_wake_event(event_name);
                    return AcquireOutcome::Secondary { signaled };
                }
                handle
            }
            Err(error) => {
                // 权限拒绝（例如已存在提权实例）同样说明单实例已占用，必须拦截退出。
                if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    let signaled = signal_wake_event(event_name);
                    return AcquireOutcome::Secondary { signaled };
                }
                // 其他极罕见系统错误下保守放行，避免应用彻底无法启动。
                return AcquireOutcome::Primary(InstanceGuard {
                    mutex: 0,
                    wake_event: 0,
                });
            }
        };

        let event_wide = to_wide(event_name);
        let wake_event = unsafe { CreateEventW(None, false, false, PCWSTR(event_wide.as_ptr())) }
            .map(|h| h.0 as isize)
            .unwrap_or(0);

        AcquireOutcome::Primary(InstanceGuard {
            mutex: mutex_handle.0 as isize,
            wake_event,
        })
    }

    pub(super) fn acquire_or_wake(mutex_name: &str, event_name: &str) -> bool {
        match try_acquire(mutex_name, event_name) {
            AcquireOutcome::Primary(guard) => {
                let _ = INSTANCE.set(guard);
                false
            }
            AcquireOutcome::Secondary { .. } => true,
        }
    }

    pub(super) fn start_wake_listener(app: AppHandle, on_wake: fn(&AppHandle)) {
        let Some(guard) = INSTANCE.get() else {
            return;
        };
        let wake_raw = guard.wake_event;
        if wake_raw == 0 {
            return;
        }
        STOP_LISTENER.store(false, Ordering::Release);
        let _ = std::thread::Builder::new()
            .name("magpie-single-wake".into())
            .spawn(move || {
                let wake_handle = HANDLE(wake_raw as *mut core::ffi::c_void);
                loop {
                    let wait = unsafe { WaitForSingleObject(wake_handle, INFINITE) };
                    if STOP_LISTENER.load(Ordering::Acquire) {
                        break;
                    }
                    if wait != WAIT_OBJECT_0 {
                        break;
                    }
                    let handle = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        on_wake(&handle);
                    });
                }
            });
    }

    pub(super) fn stop_wake_listener() {
        STOP_LISTENER.store(true, Ordering::Release);
        if let Some(guard) = INSTANCE.get() {
            if guard.wake_event != 0 {
                unsafe {
                    let _ = SetEvent(guard.wake_handle());
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::AtomicU64;

        static SEQ: AtomicU64 = AtomicU64::new(1);

        fn unique_names() -> (String, String) {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            (
                format!("Local\\MagpieHUD-Test-Mutex-{pid}-{id}"),
                format!("Local\\MagpieHUD-Test-Wake-{pid}-{id}"),
            )
        }

        #[test]
        fn blocks_duplicate_instance_even_without_window_and_signals_primary() {
            let (mutex_name, event_name) = unique_names();
            let guard = match try_acquire(&mutex_name, &event_name) {
                AcquireOutcome::Primary(guard) => guard,
                AcquireOutcome::Secondary { .. } => panic!("首个实例应当拿到锁"),
            };

            // 即使没有任何可见窗口（模拟托盘隐藏或启动瞬间），第二个实例也必须被拦截并触发唤醒事件。
            match try_acquire(&mutex_name, &event_name) {
                AcquireOutcome::Secondary { signaled } => {
                    assert!(signaled, "应当成功触发主实例唤醒事件")
                }
                AcquireOutcome::Primary(_) => panic!("第二个实例不应当绕过单实例锁"),
            }

            let wait = unsafe { WaitForSingleObject(guard.wake_handle(), 0) };
            assert_eq!(wait, WAIT_OBJECT_0, "主实例事件应处于已触发状态");

            // 释放主实例守卫（模拟主进程退出）后，新实例应可重新拿到锁。
            drop(guard);
            match try_acquire(&mutex_name, &event_name) {
                AcquireOutcome::Primary(_new_guard) => {}
                AcquireOutcome::Secondary { .. } => panic!("旧实例退出后应当允许新实例启动"),
            }
        }
    }
}
