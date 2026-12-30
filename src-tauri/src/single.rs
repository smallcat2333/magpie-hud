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
/// Windows 使用命名互斥锁 + 命名唤醒事件（支持唤醒隐藏到托盘的主窗口）；
/// macOS/Linux 使用配置目录文件锁防多开，并通过本机 Unix Domain Socket 唤醒已有实例。
pub fn raise_existing_instance() -> bool {
    #[cfg(windows)]
    {
        windows_impl::acquire_or_wake(MUTEX_NAME, WAKE_EVENT_NAME)
    }
    #[cfg(unix)]
    {
        unix_impl::acquire_or_wake()
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

/// 在主实例启动完成后监听重复启动唤醒事件，切回主线程显示并聚焦主窗口。
pub fn start_wake_listener(app: AppHandle, on_wake: fn(&AppHandle)) {
    #[cfg(windows)]
    {
        windows_impl::start_wake_listener(app, on_wake);
    }
    #[cfg(unix)]
    {
        unix_impl::start_wake_listener(app, on_wake);
    }
    #[cfg(not(any(windows, unix)))]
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
    #[cfg(unix)]
    {
        unix_impl::stop_wake_listener();
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread::JoinHandle;
    use std::time::Duration;

    const WAKE_PAYLOAD: &[u8] = b"WAKE\n";
    const STOP_PAYLOAD: &[u8] = b"STOP\n";
    // macOS sockaddr_un.sun_path 上限为 104 字节（含结尾 NUL），留出安全余量。
    const MAX_SOCKET_PATH_BYTES: usize = 100;

    struct UnixInstanceGuard {
        _lock_file: File,
        sock_path: PathBuf,
    }

    struct WakeListenerHandle {
        stop: Arc<AtomicBool>,
        sock_path: PathBuf,
        thread: Option<JoinHandle<()>>,
    }

    impl WakeListenerHandle {
        fn stop_and_join(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Ok(mut stream) = UnixStream::connect(&self.sock_path) {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                let _ = stream.write_all(STOP_PAYLOAD);
                let _ = stream.flush();
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            let _ = fs::remove_file(&self.sock_path);
        }
    }

    enum AcquireOutcome {
        Primary(UnixInstanceGuard),
        Secondary {
            #[cfg_attr(not(test), allow(dead_code))]
            signaled: bool,
        },
    }

    static INSTANCE: OnceLock<UnixInstanceGuard> = OnceLock::new();
    static LISTENER: OnceLock<Mutex<Option<WakeListenerHandle>>> = OnceLock::new();

    fn current_uid() -> u32 {
        extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() }
    }

    fn default_paths() -> (PathBuf, PathBuf) {
        let dir = crate::config::config_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let lock_path = dir.join("magpie-hud.lock");
        let sock_path = select_socket_path(&dir, &lock_path, current_uid());
        (lock_path, sock_path)
    }

    fn fnv1a_64(bytes: &[u8]) -> u64 {
        let mut hash = 0xcbf29ce484222325u64;
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash
    }

    fn select_socket_path(dir: &Path, lock_path: &Path, uid: u32) -> PathBuf {
        let preferred = dir.join("magpie-hud.sock");
        if preferred.as_os_str().as_bytes().len() <= MAX_SOCKET_PATH_BYTES {
            return preferred;
        }
        let hash = fnv1a_64(lock_path.as_os_str().as_bytes());
        // 使用固定 /tmp 短路径，避免 Finder（/var/folders）与 CLI/SSH（/tmp）TMPDIR 不同导致主从路径分裂。
        PathBuf::from("/tmp").join(format!("magpie-hud-{uid}-{hash:016x}.sock"))
    }

    fn send_wake_signal(sock_path: &Path) -> bool {
        // 新实例可能在主实例刚拿到文件锁、尚未绑定 socket 的短暂窗口内到达，重试对齐。
        for attempt in 0..25 {
            if let Ok(mut stream) = UnixStream::connect(sock_path) {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                if stream.write_all(WAKE_PAYLOAD).is_ok() && stream.flush().is_ok() {
                    return true;
                }
            }
            if attempt < 24 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        false
    }

    fn try_acquire(lock_path: &Path, sock_path: &Path) -> AcquireOutcome {
        if let Some(parent) = lock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(lock_path)
        {
            Ok(f) => f,
            Err(_) => {
                let fallback_path = PathBuf::from("/tmp")
                    .join(format!("magpie-hud-{}-fallback.lock", current_uid()));
                match OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(&fallback_path)
                {
                    Ok(f) => f,
                    Err(_) => return AcquireOutcome::Secondary { signaled: false },
                }
            }
        };
        match file.try_lock() {
            Ok(()) => AcquireOutcome::Primary(UnixInstanceGuard {
                _lock_file: file,
                sock_path: sock_path.to_path_buf(),
            }),
            Err(_) => {
                let signaled = send_wake_signal(sock_path);
                AcquireOutcome::Secondary { signaled }
            }
        }
    }

    pub(super) fn acquire_or_wake() -> bool {
        let (lock_path, sock_path) = default_paths();
        match try_acquire(&lock_path, &sock_path) {
            AcquireOutcome::Primary(guard) => {
                let _ = INSTANCE.set(guard);
                false
            }
            AcquireOutcome::Secondary { .. } => true,
        }
    }

    fn spawn_wake_listener<F>(sock_path: &Path, on_wake: F) -> std::io::Result<WakeListenerHandle>
    where
        F: Fn() + Send + 'static,
    {
        if let Some(parent) = sock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // 已持有独占文件锁，移除可能残留的 stale socket 文件。
        let _ = fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path)?;
        let _ = fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600));

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let cleanup_path = sock_path.to_path_buf();

        let thread = std::thread::Builder::new()
            .name("magpie-single-wake".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0u8; 16];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if buf[..n].starts_with(b"WAKE") {
                        on_wake();
                    }
                }
                let _ = fs::remove_file(&cleanup_path);
            })?;

        Ok(WakeListenerHandle {
            stop,
            sock_path: sock_path.to_path_buf(),
            thread: Some(thread),
        })
    }

    pub(super) fn start_wake_listener(app: AppHandle, on_wake: fn(&AppHandle)) {
        let Some(guard) = INSTANCE.get() else {
            return;
        };
        let slot = LISTENER.get_or_init(|| Mutex::new(None));
        let Ok(mut current) = slot.lock() else {
            return;
        };
        if current.is_some() {
            return;
        }
        let handle = spawn_wake_listener(&guard.sock_path, move || {
            let app_handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                on_wake(&app_handle);
            });
        });
        if let Ok(listener) = handle {
            *current = Some(listener);
        }
    }

    pub(super) fn stop_wake_listener() {
        let Some(slot) = LISTENER.get() else {
            return;
        };
        if let Ok(mut current) = slot.lock() {
            if let Some(mut listener) = current.take() {
                listener.stop_and_join();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::AtomicUsize;

        fn test_dir(name: &str) -> PathBuf {
            let dir = std::env::temp_dir()
                .join(format!("magpie-hud-single-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        #[test]
        fn locks_single_instance_wakes_primary_and_cleans_socket() {
            let dir = test_dir("wake");
            let lock_path = dir.join("magpie-hud.lock");
            let sock_path = dir.join("magpie-hud.sock");

            // 模拟上次异常退出残留的 stale socket 文件
            fs::write(&sock_path, b"stale").unwrap();

            let guard = match try_acquire(&lock_path, &sock_path) {
                AcquireOutcome::Primary(guard) => guard,
                AcquireOutcome::Secondary { .. } => panic!("首个实例应当拿到锁"),
            };

            let woken = Arc::new(AtomicUsize::new(0));
            let woken_cb = Arc::clone(&woken);
            let mut listener = spawn_wake_listener(&sock_path, move || {
                woken_cb.fetch_add(1, Ordering::Release);
            })
            .expect("应当清理 stale socket 并成功监听");

            let mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "唤醒 socket 应仅允许当前用户访问");

            match try_acquire(&lock_path, &sock_path) {
                AcquireOutcome::Secondary { signaled } => {
                    assert!(signaled, "第二个实例应当成功向主实例发送唤醒信号");
                }
                AcquireOutcome::Primary(_) => panic!("第二个实例不应当绕过文件锁"),
            }

            let mut received = false;
            for _ in 0..40 {
                if woken.load(Ordering::Acquire) >= 1 {
                    received = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(received, "主实例监听线程应当收到唤醒回调");

            listener.stop_and_join();
            assert!(!sock_path.exists(), "停止监听后应删除 socket 文件");

            drop(guard);
            match try_acquire(&lock_path, &sock_path) {
                AcquireOutcome::Primary(_new_guard) => {}
                AcquireOutcome::Secondary { .. } => panic!("旧实例释放锁后新实例应当允许启动"),
            }

            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn falls_back_to_short_socket_path_when_config_dir_is_too_long() {
            let long_segment = "a".repeat(120);
            let long_dir = PathBuf::from("/tmp").join(long_segment);
            let lock_path = long_dir.join("magpie-hud.lock");
            let chosen = select_socket_path(&long_dir, &lock_path, 501);
            assert!(
                chosen.starts_with("/tmp"),
                "回退路径必须固定在 /tmp 下，避免跨启动来源 TMPDIR 分裂: {}",
                chosen.display()
            );
            assert!(
                chosen.as_os_str().as_bytes().len() <= MAX_SOCKET_PATH_BYTES,
                "回退路径必须满足 sun_path 长度限制: {}",
                chosen.display()
            );
            assert!(chosen.to_string_lossy().contains("501"));
            assert_eq!(chosen, select_socket_path(&long_dir, &lock_path, 501));
        }

        #[test]
        fn concurrent_acquire_allows_single_primary_and_delivers_all_wakes() {
            use std::sync::Barrier;

            let dir = test_dir("concurrent");
            let lock_path = dir.join("magpie-hud.lock");
            let sock_path = dir.join("magpie-hud.sock");

            // 8 线程同时竞争单实例文件锁，必须恰好 1 个 Primary 胜出。
            const CONTENDERS: usize = 8;
            let barrier = Arc::new(Barrier::new(CONTENDERS));
            let primaries = Arc::new(AtomicUsize::new(0));
            let secondaries = Arc::new(AtomicUsize::new(0));

            let mut handles = Vec::new();
            for _ in 0..CONTENDERS {
                let b = Arc::clone(&barrier);
                let p = Arc::clone(&primaries);
                let s = Arc::clone(&secondaries);
                let lp = lock_path.clone();
                let sp = sock_path.clone();
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    match try_acquire(&lp, &sp) {
                        AcquireOutcome::Primary(guard) => {
                            p.fetch_add(1, Ordering::AcqRel);
                            // 持有锁直到其他竞争者完成尝试
                            std::thread::sleep(Duration::from_millis(80));
                            drop(guard);
                        }
                        AcquireOutcome::Secondary { .. } => {
                            s.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            assert_eq!(
                primaries.load(Ordering::Acquire),
                1,
                "并发启动仅应有唯一主实例"
            );
            assert_eq!(
                secondaries.load(Ordering::Acquire),
                CONTENDERS - 1,
                "其余并发实例均应被单实例锁拦截"
            );

            // 主实例启动监听后，多实例并发唤醒必须全部成功送达。
            let guard = match try_acquire(&lock_path, &sock_path) {
                AcquireOutcome::Primary(g) => g,
                AcquireOutcome::Secondary { .. } => panic!("上一轮锁已释放，主实例应当获取锁"),
            };
            let woken = Arc::new(AtomicUsize::new(0));
            let woken_cb = Arc::clone(&woken);
            let mut listener = spawn_wake_listener(&sock_path, move || {
                woken_cb.fetch_add(1, Ordering::Release);
            })
            .expect("应当成功绑定监听 socket");

            const WAKERS: usize = 6;
            let wake_barrier = Arc::new(Barrier::new(WAKERS));
            let mut wake_handles = Vec::new();
            for _ in 0..WAKERS {
                let b = Arc::clone(&wake_barrier);
                let lp = lock_path.clone();
                let sp = sock_path.clone();
                wake_handles.push(std::thread::spawn(move || {
                    b.wait();
                    match try_acquire(&lp, &sp) {
                        AcquireOutcome::Secondary { signaled } => signaled,
                        AcquireOutcome::Primary(_) => false,
                    }
                }));
            }
            for h in wake_handles {
                assert!(h.join().unwrap(), "并发二次启动均应成功发送唤醒信号");
            }
            for _ in 0..60 {
                if woken.load(Ordering::Acquire) >= WAKERS {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                woken.load(Ordering::Acquire),
                WAKERS,
                "主实例应收到全部并发唤醒"
            );

            listener.stop_and_join();
            assert!(!sock_path.exists(), "停止监听后应删除 socket 文件");
            drop(guard);
            let _ = fs::remove_dir_all(&dir);
        }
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
