//! The connected monitors, for the wallpaper and the icon layout. Read-only.
//!
//! Rectangles must be physical pixels. A thread that is not per monitor DPI aware is shown virtualised rectangles by Windows.
//! [`list`] therefore enters that awareness for its own call and restores the thread context afterwards. This matters after a
//! display switch. The system scale can otherwise turn a 1920 by 1080 monitor into a 1536 by 864 rectangle at 125 percent.
//!
//! THE DEVICE KEY. A layout is remembered per monitor, so the monitor needs a name that does not change between runs, between modes
//! (beside Explorer or instead of it) or when another monitor is plugged in. `IDesktopWallpaper::GetMonitorDevicePathAt` gives such a
//! path but whether that object answers with no Explorer is unverified (shell plan test T3), and a key that changes with the mode would
//! throw every layout away. So the key is asked of the display driver instead: `EnumDisplayDevices` with
//! `EDD_GET_DEVICE_INTERFACE_NAME` returns the monitor's device-interface path (`\\?\DISPLAY#...`), which is the same kind of string.
//! (Whether it equals the COM one is printed by `desktop_probe`.) When a monitor has no such path the adapter's name (`\\.\DISPLAY2`)
//! is used, which can change when monitors are re-plugged.

use rf_core::desktop::geom::{Rect, Size};
use rf_core::desktop::layout::MonitorSpec;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME;
use windows::core::{BOOL, PCWSTR};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Stable key for layouts, see the top of this file.
    pub device_key: String,
    /// `\\.\DISPLAY1`
    pub adapter_name: String,
    /// Virtual-screen coordinates, physical pixels (negative left of / above the primary monitor).
    pub rect: Rect,
    /// The part not taken by the taskbar / appbars, virtual-screen coordinates.
    pub work: Rect,
    pub primary: bool,
    pub dpi: u32,
    pub scale_percent: u32,
}

impl MonitorInfo {
    /// What the layout rules need to know.
    pub fn spec(&self) -> MonitorSpec {
        MonitorSpec {
            device: self.device_key.clone(),
            size: Size::new(
                self.rect.width().max(0) as u32,
                self.rect.height().max(0) as u32,
            ),
            scale_percent: self.scale_percent,
            work: self
                .work
                .offset(-self.rect.left, -self.rect.top)
                .intersect(&Rect::from_size(
                    0,
                    0,
                    self.rect.width().max(0) as u32,
                    self.rect.height().max(0) as u32,
                )),
            primary: self.primary,
            rect: self.rect,
        }
    }
}

/// Makes the process per-monitor-v2 aware (for windowless probes; a process that already has an awareness keeps it and this returns
/// false). Changes nothing outside this process.
pub fn make_process_per_monitor_aware() -> bool {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_ok() }
}

fn rect(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right, r.bottom)
}

fn interface_path(adapter: &[u16; 32]) -> Option<String> {
    let mut dd = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // monitor 0 of the adapter (a cloned display has more than one; the first is the one that stands for the rectangle)
    if !unsafe {
        EnumDisplayDevicesW(
            PCWSTR(adapter.as_ptr()),
            0,
            &mut dd,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
    }
    .as_bool()
    {
        return None;
    }
    let s = crate::wide::from_wide(&dd.DeviceID);
    (!s.is_empty()).then_some(s)
}

unsafe extern "system" fn collect(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    let out = unsafe { &mut *(data.0 as *mut Vec<MonitorInfo>) };
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(h, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) }.as_bool() {
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = unsafe { GetDpiForMonitor(h, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
        let dpi = dx.max(96);
        let adapter_name = crate::wide::from_wide(&mi.szDevice);
        out.push(MonitorInfo {
            device_key: interface_path(&mi.szDevice).unwrap_or_else(|| adapter_name.clone()),
            adapter_name,
            rect: rect(mi.monitorInfo.rcMonitor),
            work: rect(mi.monitorInfo.rcWork),
            primary: mi.monitorInfo.dwFlags & 1 != 0, // MONITORINFOF_PRIMARY
            dpi,
            scale_percent: (dpi * 100 + 48) / 96,
        });
    }
    BOOL(1)
}

/// Ensures no two monitors share a `device_key`, leaving unique keys untouched.
pub fn ensure_unique_keys(monitors: &mut [MonitorInfo]) {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for m in monitors.iter_mut() {
        let count = seen.entry(m.device_key.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            m.device_key = format!("{}#{}", m.device_key, m.adapter_name);
            let count2 = seen.entry(m.device_key.clone()).or_insert(0);
            *count2 += 1;
            if *count2 > 1 {
                m.device_key = format!("{}#{count2}", m.device_key);
            }
        }
    }
}

/// Per monitor DPI awareness for one call. The previous thread context comes back when this value is dropped.
struct Aware(DPI_AWARENESS_CONTEXT);

impl Aware {
    fn enter() -> Aware {
        Aware(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for Aware {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

/// The monitors, primary first, then left to right.
pub fn list() -> Vec<MonitorInfo> {
    let _aware = Aware::enter();
    let mut v: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut v as *mut Vec<MonitorInfo> as isize),
        );
    }
    v.sort_by_key(|m| (!m.primary, m.rect.left, m.rect.top));
    ensure_unique_keys(&mut v);
    v
}

/// `(device key, rect)` pairs, which is what the wallpaper's registry fallback needs.
pub fn device_rects(ms: &[MonitorInfo]) -> Vec<(String, Rect)> {
    ms.iter().map(|m| (m.device_key.clone(), m.rect)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_at_least_one_monitor_and_exactly_one_primary_first() {
        let ms = list();
        assert!(!ms.is_empty());
        assert!(ms[0].primary);
        assert_eq!(ms.iter().filter(|m| m.primary).count(), 1);
        for m in &ms {
            assert!(!m.rect.is_empty() && !m.device_key.is_empty() && m.scale_percent >= 100);
            assert!(
                m.work.intersect(&m.rect) == m.work,
                "the work area is inside the monitor"
            );
            let s = m.spec();
            assert_eq!(
                s.work,
                m.work.offset(-m.rect.left, -m.rect.top),
                "work in monitor-local coordinates"
            );
        }
    }

    #[test]
    fn listing_monitors_restores_the_thread_dpi_context() {
        use windows::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_UNAWARE,
            GetThreadDpiAwarenessContext,
        };
        let before = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE) };
        let ms = list();
        let after = unsafe { GetThreadDpiAwarenessContext() };
        unsafe {
            SetThreadDpiAwarenessContext(before);
        }
        assert!(!ms.is_empty());
        // Windows returns an encoded context so the equality call compares it.
        assert!(
            unsafe { AreDpiAwarenessContextsEqual(after, DPI_AWARENESS_CONTEXT_UNAWARE) }.as_bool()
        );
    }

    #[test]
    fn spec_translates_the_work_area_to_monitor_coordinates() {
        let m = MonitorInfo {
            device_key: "K".into(),
            adapter_name: "\\\\.\\DISPLAY2".into(),
            rect: Rect::new(-1440, -560, 0, 2000),
            work: Rect::new(-1440, -560, 0, 1900),
            primary: false,
            dpi: 120,
            scale_percent: 125,
        };
        let s = m.spec();
        assert_eq!(
            (s.size, s.work, s.scale_percent, s.rect),
            (
                Size::new(1440, 2560),
                Rect::new(0, 0, 1440, 2460),
                125,
                m.rect
            )
        );
    }

    #[test]
    fn duplicate_device_keys_are_disambiguated_while_unique_keys_stay_intact() {
        let mk = |key: &str, adapter: &str, left: i32| MonitorInfo {
            device_key: key.into(),
            adapter_name: adapter.into(),
            rect: Rect::new(left, 0, left + 1920, 1080),
            work: Rect::new(left, 0, left + 1920, 1040),
            primary: left == 0,
            dpi: 96,
            scale_percent: 100,
        };
        let mut ms = vec![
            mk("SAME", r"\\.\DISPLAY1", 0),
            mk("SAME", r"\\.\DISPLAY2", 1920),
            mk("UNIQUE", r"\\.\DISPLAY3", 3840),
        ];
        ensure_unique_keys(&mut ms);
        assert_eq!(ms[0].device_key, "SAME");
        assert_ne!(ms[1].device_key, ms[0].device_key);
        assert_eq!(ms[2].device_key, "UNIQUE");
    }
}
