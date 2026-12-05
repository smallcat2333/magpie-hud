use crate::placement::PhysicalRect;

pub fn work_areas() -> Vec<PhysicalRect> {
    #[cfg(windows)]
    {
        use windows::core::BOOL;
        use windows::Win32::Foundation::{LPARAM, RECT};
        use windows::Win32::Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
        };
        let mut output = Vec::new();

        unsafe extern "system" fn callback(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let output = &mut *(data.0 as *mut Vec<PhysicalRect>);
                let rect = info.rcWork;
                output.push(PhysicalRect {
                    x: rect.left,
                    y: rect.top,
                    width: rect.right.saturating_sub(rect.left).max(0) as u32,
                    height: rect.bottom.saturating_sub(rect.top).max(0) as u32,
                });
            }
            true.into()
        }
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(callback),
                LPARAM(&mut output as *mut Vec<PhysicalRect> as isize),
            );
        }
        output
    }
    #[cfg(not(windows))]
    Vec::new()
}
