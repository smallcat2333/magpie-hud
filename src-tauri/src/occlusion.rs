//! 窗口可见性与完全遮挡检测。
//!
//! 几何覆盖算法和防抖状态机保持平台无关，便于单元测试；
//! Windows 下沿 Z-order 向上检查不透明顶层窗口，保守判断 100% 遮挡。

/// 物理像素矩形，采用半开区间 `[left, right) × [top, bottom)`。
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[cfg(any(windows, test))]
impl ScreenRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let rect = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (!rect.is_empty()).then_some(rect)
    }

    /// 从当前矩形减去遮挡矩形，把剩余不重叠碎片写入 `out`。
    fn subtract(self, occluder: Self, out: &mut Vec<Self>) {
        let Some(cut) = self.intersect(occluder) else {
            out.push(self);
            return;
        };
        if cut.top > self.top {
            out.push(Self::new(self.left, self.top, self.right, cut.top));
        }
        if cut.bottom < self.bottom {
            out.push(Self::new(self.left, cut.bottom, self.right, self.bottom));
        }
        if cut.left > self.left {
            out.push(Self::new(self.left, cut.top, cut.left, cut.bottom));
        }
        if cut.right < self.right {
            out.push(Self::new(cut.right, cut.top, self.right, cut.bottom));
        }
    }
}

/// 窗口瞬时可见状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowVisibility {
    /// 至少有部分可见像素露在屏幕上。
    Visible,
    /// 已隐藏到托盘、最小化或被系统切到其他虚拟桌面（cloaked）。
    Hidden,
    /// 窗口本身显示，但屏幕上可见区域 100% 被上方不透明窗口遮挡。
    Occluded,
}

/// 非对称迟滞状态机：
/// - 显式隐藏/最小化：立即进入不可见；
/// - 恢复露出：立即唤醒；
/// - Z-order 完全遮挡：连续命中 `occlude_threshold` 次后再休眠，避免拖窗/Alt-Tab 抖动。
#[derive(Clone, Debug)]
pub struct VisibilityTracker {
    effective_visible: bool,
    occluded_ticks: u8,
    occlude_threshold: u8,
}

impl VisibilityTracker {
    pub fn new(occlude_threshold: u8) -> Self {
        Self {
            effective_visible: true,
            occluded_ticks: 0,
            occlude_threshold: occlude_threshold.max(1),
        }
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.effective_visible
    }

    pub fn observe(&mut self, sample: WindowVisibility) -> bool {
        match sample {
            WindowVisibility::Visible => {
                self.occluded_ticks = 0;
                self.effective_visible = true;
            }
            WindowVisibility::Hidden => {
                self.occluded_ticks = 0;
                self.effective_visible = false;
            }
            WindowVisibility::Occluded => {
                if self.effective_visible {
                    self.occluded_ticks = self.occluded_ticks.saturating_add(1);
                    if self.occluded_ticks >= self.occlude_threshold {
                        self.effective_visible = false;
                    }
                }
            }
        }
        self.effective_visible
    }
}

/// 判断目标矩形是否被一组不透明遮挡矩形 100% 覆盖。
/// 碎片过多时保守返回 `false`（视为可见），避免极端叠加场景误休眠或耗 CPU。
#[cfg(any(windows, test))]
pub fn is_rect_covered(target: ScreenRect, occluders: &[ScreenRect]) -> bool {
    if target.is_empty() {
        return true;
    }
    let mut remaining = vec![target];
    let mut next = Vec::new();
    for &occ in occluders {
        if occ.is_empty() {
            continue;
        }
        next.clear();
        for piece in remaining.drain(..) {
            piece.subtract(occ, &mut next);
            if next.len() > 128 {
                return false;
            }
        }
        std::mem::swap(&mut remaining, &mut next);
        if remaining.is_empty() {
            return true;
        }
    }
    remaining.is_empty()
}

/// 将目标矩形裁切到显示器并集后再判断覆盖：屏幕外的部分不阻拦休眠。
#[cfg(any(windows, test))]
pub fn is_target_covered_on_monitors(
    target: ScreenRect,
    monitors: &[ScreenRect],
    occluders: &[ScreenRect],
) -> bool {
    if target.is_empty() {
        return true;
    }
    if monitors.is_empty() {
        return is_rect_covered(target, occluders);
    }
    let mut on_screen = Vec::new();
    for &monitor in monitors {
        if let Some(part) = target.intersect(monitor) {
            on_screen.push(part);
        }
    }
    if on_screen.is_empty() {
        return true;
    }
    on_screen
        .into_iter()
        .all(|part| is_rect_covered(part, occluders))
}

/// 探测缓存的原生 HWND 当前真实屏幕可见性（纯 Win32，不阻塞 Tauri 主 UI 线程）。
#[cfg(windows)]
pub fn probe_hwnd(raw_hwnd: isize) -> WindowVisibility {
    if raw_hwnd == 0 {
        return WindowVisibility::Hidden;
    }
    probe_windows_hwnd(raw_hwnd)
}

#[cfg(target_os = "macos")]
pub fn classify_macos_window(visible: bool, minimized: bool, occluded: bool) -> WindowVisibility {
    if !visible || minimized {
        WindowVisibility::Hidden
    } else if occluded {
        WindowVisibility::Occluded
    } else {
        WindowVisibility::Visible
    }
}

#[cfg(target_os = "macos")]
#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn objc_msgSend();
}

/// 通过 AppKit 原生 `NSWindow.occlusionState` 判断窗口是否被完全遮挡或位于其他 Space。
/// 该 API 不触发屏幕录制或辅助功能权限弹窗；必须在主线程调用。
#[cfg(target_os = "macos")]
pub fn is_ns_window_occluded(ns_window: *mut std::ffi::c_void) -> bool {
    if ns_window.is_null() {
        return false;
    }
    const NS_WINDOW_OCCLUSION_STATE_VISIBLE: usize = 1 << 1;
    unsafe {
        let sel = sel_registerName(c"occlusionState".as_ptr());
        let get_state: extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const ());
        let state = get_state(ns_window, sel);
        (state & NS_WINDOW_OCCLUSION_STATE_VISIBLE) == 0
    }
}

/// 在 Accessory 纯菜单栏形态下激活应用以将唤醒后的窗口可靠置前。
#[cfg(target_os = "macos")]
pub fn activate_macos_app() {
    unsafe {
        let cls = objc_getClass(c"NSApplication".as_ptr());
        if cls.is_null() {
            return;
        }
        let shared_sel = sel_registerName(c"sharedApplication".as_ptr());
        let get_shared: extern "C" fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void = std::mem::transmute(objc_msgSend as *const ());
        let app = get_shared(cls, shared_sel);
        if app.is_null() {
            return;
        }
        let activate_sel = sel_registerName(c"activateIgnoringOtherApps:".as_ptr());
        let activate: extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, bool) =
            std::mem::transmute(objc_msgSend as *const ());
        activate(app, activate_sel, true);
    }
}

/// 在主线程安全读取 macOS 窗口的隐藏/最小化与 `NSWindow.occlusionState` 可见性。
#[cfg(target_os = "macos")]
pub fn probe_macos_window_on_main(window: &tauri::WebviewWindow) -> WindowVisibility {
    let visible = window.is_visible().unwrap_or(false);
    let minimized = window.is_minimized().unwrap_or(false);
    if !visible || minimized {
        return WindowVisibility::Hidden;
    }
    let occluded = window
        .ns_window()
        .map(is_ns_window_occluded)
        .unwrap_or(false);
    classify_macos_window(visible, minimized, occluded)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn probe_window(window: &tauri::WebviewWindow) -> WindowVisibility {
    if !window.is_visible().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
        return WindowVisibility::Hidden;
    }
    WindowVisibility::Visible
}

#[cfg(windows)]
fn probe_windows_hwnd(raw_hwnd: isize) -> WindowVisibility {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    };
    use windows::Win32::Graphics::Gdi::{GetWindowRgnBox, COMPLEXREGION, NULLREGION};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetLayeredWindowAttributes, GetWindow, GetWindowLongW, GetWindowRect, IsIconic,
        IsWindowVisible, GWL_EXSTYLE, GW_HWNDPREV, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
        LWA_COLORKEY, WS_EX_LAYERED, WS_EX_TRANSPARENT,
    };

    fn rect_from_win(r: RECT) -> ScreenRect {
        ScreenRect::new(r.left, r.top, r.right, r.bottom)
    }

    fn is_cloaked(hwnd: HWND) -> bool {
        let mut cloaked = 0u32;
        let ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
        };
        ok && cloaked != 0
    }

    fn extended_bounds(hwnd: HWND) -> Option<ScreenRect> {
        let mut rect = RECT::default();
        let ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rect as *mut RECT as *mut c_void,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
        };
        ok.then(|| rect_from_win(rect)).filter(|r| !r.is_empty())
    }

    fn window_bounds(hwnd: HWND) -> Option<ScreenRect> {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect).ok()? };
        let rect = rect_from_win(rect);
        (!rect.is_empty()).then_some(rect)
    }

    let hwnd = HWND(raw_hwnd as *mut c_void);
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return WindowVisibility::Hidden;
        }
    }
    if is_cloaked(hwnd) {
        return WindowVisibility::Hidden;
    }
    let Some(target) = extended_bounds(hwnd).or_else(|| window_bounds(hwnd)) else {
        return WindowVisibility::Hidden;
    };

    let monitors = crate::winmon::monitor_rects();
    let mut occluders = Vec::new();
    let mut current = unsafe { GetWindow(hwnd, GW_HWNDPREV).ok() };
    let mut steps = 0usize;
    while let Some(above) = current {
        if above.0.is_null() || steps >= 512 {
            break;
        }
        steps += 1;
        let next = unsafe { GetWindow(above, GW_HWNDPREV).ok() };

        let basic_visible =
            unsafe { IsWindowVisible(above).as_bool() && !IsIconic(above).as_bool() };
        if !basic_visible {
            current = next;
            continue;
        }
        // 先用纯本地 GetWindowRect 粗筛，不相交直接跳过，避免对数百个无关窗口发 DWM IPC。
        let Some(rough) = window_bounds(above) else {
            current = next;
            continue;
        };
        if rough.intersect(target).is_none() {
            current = next;
            continue;
        }
        let ex_style = unsafe { GetWindowLongW(above, GWL_EXSTYLE) as u32 };
        if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
            current = next;
            continue;
        }
        if (ex_style & WS_EX_LAYERED.0) != 0 {
            let mut alpha = 0u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            let ok = unsafe {
                GetLayeredWindowAttributes(above, None, Some(&mut alpha), Some(&mut flags)).is_ok()
            };
            // 拿不到分层属性（如 per-pixel alpha / DirectComposition 透明窗）时保守跳过。
            if !ok
                || (flags.0 & LWA_COLORKEY.0) != 0
                || ((flags.0 & LWA_ALPHA.0) != 0 && alpha < 255)
            {
                current = next;
                continue;
            }
        }
        if is_cloaked(above) {
            current = next;
            continue;
        }
        let non_rect_region = {
            let mut rgn_rect = RECT::default();
            let kind = unsafe { GetWindowRgnBox(above, &mut rgn_rect) };
            kind == COMPLEXREGION || kind == NULLREGION
        };
        if !non_rect_region {
            // 遮挡方只认 DWM 真实可见边界，不把 7px 隐形阴影算作遮挡。
            if let Some(bounds) = extended_bounds(above) {
                if bounds.intersect(target).is_some() {
                    occluders.push(bounds);
                    if is_target_covered_on_monitors(target, &monitors, &occluders) {
                        return WindowVisibility::Occluded;
                    }
                }
            }
        }
        current = next;
    }

    if is_target_covered_on_monitors(target, &monitors, &occluders) {
        WindowVisibility::Occluded
    } else {
        WindowVisibility::Visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_window_covers_target_completely() {
        let target = ScreenRect::new(100, 100, 500, 400);
        assert!(is_rect_covered(
            target,
            &[ScreenRect::new(0, 0, 1920, 1080)]
        ));
        assert!(!is_rect_covered(
            target,
            &[ScreenRect::new(101, 100, 500, 400)]
        ));
    }

    #[test]
    fn multiple_windows_jointly_cover_target() {
        let target = ScreenRect::new(100, 100, 500, 400);
        let left_half = ScreenRect::new(0, 0, 300, 500);
        let right_half = ScreenRect::new(300, 0, 600, 500);
        assert!(is_rect_covered(target, &[left_half, right_half]));

        // 中间留出 1px 缝隙就仍算可见
        let right_with_gap = ScreenRect::new(301, 0, 600, 500);
        assert!(!is_rect_covered(target, &[left_half, right_with_gap]));
    }

    #[test]
    fn offscreen_overflow_does_not_prevent_occlusion_detection() {
        let monitor = ScreenRect::new(0, 0, 1920, 1080);
        // 窗口右侧拖出屏幕 100px，但屏幕内的部分被最大化窗口完全遮住
        let target = ScreenRect::new(1600, 200, 2020, 600);
        let maximized = ScreenRect::new(0, 0, 1920, 1040);
        assert!(is_target_covered_on_monitors(
            target,
            &[monitor],
            &[maximized]
        ));

        // 屏幕内底部露出 20px 时不算遮挡
        let partial = ScreenRect::new(0, 0, 1920, 580);
        assert!(!is_target_covered_on_monitors(
            target,
            &[monitor],
            &[partial]
        ));
    }

    #[test]
    fn tracker_debounces_occlusion_but_hides_and_wakes_immediately() {
        let mut tracker = VisibilityTracker::new(2);
        assert!(tracker.is_visible());

        // 单次遮挡采样不立刻休眠（防抖）
        assert!(tracker.observe(WindowVisibility::Occluded));
        // 连续第二次遮挡进入休眠
        assert!(!tracker.observe(WindowVisibility::Occluded));
        // 露出瞬间立即唤醒
        assert!(tracker.observe(WindowVisibility::Visible));

        // 隐藏到托盘立即休眠，不等待防抖
        assert!(!tracker.observe(WindowVisibility::Hidden));
        assert!(tracker.observe(WindowVisibility::Visible));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_classification_prioritizes_hidden_over_occluded() {
        assert_eq!(
            classify_macos_window(false, false, false),
            WindowVisibility::Hidden
        );
        assert_eq!(
            classify_macos_window(true, true, false),
            WindowVisibility::Hidden
        );
        assert_eq!(
            classify_macos_window(true, false, true),
            WindowVisibility::Occluded
        );
        assert_eq!(
            classify_macos_window(true, false, false),
            WindowVisibility::Visible
        );
        assert!(!is_ns_window_occluded(std::ptr::null_mut()));
    }
}
