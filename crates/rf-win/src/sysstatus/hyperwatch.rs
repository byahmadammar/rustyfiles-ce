//! Two things HyperIsland needs to know and no other part of the Dock watches (notes/design/2026-12-13-hyperisland.md):
//!
//! * THE USER'S OWN KEYS for the volume and the media (mute, down, up, next, previous, stop, play/pause). A change of the volume shows
//!   in HyperIsland only when the user caused it: such a key a moment before, or the Dock's own slider. A program that sets the volume
//!   itself (a game, a call ducking the music) shows nothing. Read through raw input on a message-only window (`RIDEV_INPUTSINK`: the
//!   keys reach it whichever program is in front, as Windows' own volume box sees them); only the key's code is looked at, never what
//!   is typed. NOT WHILE THE KEYBOARD LAYER'S HOOK IS UP: Windows does not call a low-level keyboard hook of a program that has raw
//!   keyboard input registered while that program's own window is in front (unless another program's hook was installed after it). With
//!   our Start in front the layer never saw the Windows key, sent no mask key, and Windows' own Start opened (issue 2918). So while the
//!   hook is up it tells the watch about these keys itself ([`key_from_hook`]), and raw input is registered only while it is not.
//! * A LAPTOP PANEL'S BRIGHTNESS, which Windows announces when it changes (`GUID_VIDEO_CURRENT_MONITOR_BRIGHTNESS`, a power setting
//!   notification with the new percentage). An external monitor sends nothing (its brightness is changed over DDC/CI); that one shows
//!   only when it is changed from the Dock's own slider.
//!
//! One thread with one window, made when HyperIsland starts and closed when its subscription is dropped. Nothing is polled.

use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

use super::Subscription;

/// What the watch tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// A volume or media key went down.
    UserKey,
    /// The laptop panel's brightness is now this percentage.
    PanelBrightness(u32),
}

/// Whether a virtual-key code is one of the volume and media keys. Pure.
pub fn is_user_key(vk: u16) -> bool {
    // VK_VOLUME_MUTE 0xAD, VK_VOLUME_DOWN 0xAE, VK_VOLUME_UP 0xAF, VK_MEDIA_NEXT_TRACK 0xB0, VK_MEDIA_PREV_TRACK 0xB1,
    // VK_MEDIA_STOP 0xB2, VK_MEDIA_PLAY_PAUSE 0xB3
    (0xAD..=0xB3).contains(&vk)
}

/// How many of our low-level keyboard hooks are up ([`HookUp`]).
static HOOKS: AtomicUsize = AtomicUsize::new(0);
/// The running watch's window (0: none).
static WINDOW: AtomicIsize = AtomicIsize::new(0);

/// Whether the watch reads the keys through raw input, with this many of our keyboard hooks up. Pure.
pub fn wants_raw_input(hooks: usize) -> bool {
    hooks == 0
}

/// To the watch's window: a hook came up or went, look again at whether raw input is wanted.
#[cfg(windows)]
const WM_HOOKS_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
/// To the watch's window: the hook saw a volume or media key go down.
#[cfg(windows)]
const WM_HOOK_KEY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;

/// Posts to the watch's window, if a watch runs. Does not wait.
#[cfg(windows)]
fn post(msg: u32) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    let w = WINDOW.load(Ordering::SeqCst);
    if w != 0 {
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(HWND(w as *mut _)),
                msg,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

/// Held by a hook's thread for as long as its hook is installed: the watch keeps off raw keyboard input meanwhile.
#[cfg(windows)]
pub struct HookUp(());

#[cfg(windows)]
impl HookUp {
    #[allow(clippy::new_without_default)]
    pub fn new() -> HookUp {
        HOOKS.fetch_add(1, Ordering::SeqCst);
        post(WM_HOOKS_CHANGED);
        HookUp(())
    }
}

#[cfg(windows)]
impl Drop for HookUp {
    fn drop(&mut self) {
        HOOKS.fetch_sub(1, Ordering::SeqCst);
        post(WM_HOOKS_CHANGED);
    }
}

/// A key event the hook was called for. Called from the hook's callback: one comparison, and a post for the few keys that count.
#[cfg(windows)]
pub fn key_from_hook(vk: u32, down: bool) {
    if down && u16::try_from(vk).is_ok_and(is_user_key) {
        post(WM_HOOK_KEY);
    }
}

/// Registers raw keyboard input for the watch's window, or takes it back, as [`wants_raw_input`] says.
#[cfg(windows)]
fn follow_hooks(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::UI::Input::{
        RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE, RegisterRawInputDevices,
    };
    // (raw input needs a window that is not message-only for INPUTSINK on some systems; a message-only one works on Windows 10 and 11)
    let on = wants_raw_input(HOOKS.load(Ordering::SeqCst));
    // (taking it back names no window: Windows refuses the call otherwise)
    let keyboard = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x06,
        dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
        hwndTarget: if on { hwnd } else { Default::default() },
    };
    // (taking back what was never registered may fail: nothing to say then)
    if unsafe { RegisterRawInputDevices(&[keyboard], size_of::<RAWINPUTDEVICE>() as u32) }.is_err()
        && on
    {
        log::warn!("hyperwatch: the keys cannot be watched");
    }
}

/// The percentage in a `GUID_VIDEO_CURRENT_MONITOR_BRIGHTNESS` notification's data (a little-endian DWORD, 0 to 100). Pure.
pub fn brightness_of(data: &[u8]) -> Option<u32> {
    let b: [u8; 4] = data.get(..4)?.try_into().ok()?;
    let v = u32::from_le_bytes(b);
    (v <= 100).then_some(v)
}

/// Starts the watch: `callback` is called on the watch's own thread.
#[cfg(windows)]
pub fn start(callback: impl Fn(Signal) + Send + 'static) -> Subscription {
    let hwnd = Arc::new(AtomicIsize::new(0));
    let h = hwnd.clone();
    let spawned = std::thread::Builder::new()
        .name("rf-hyperwatch".into())
        .spawn(move || run(h, Box::new(callback)));
    if let Err(e) = spawned {
        log::warn!("hyperwatch: the thread did not start: {e}");
    }
    Subscription::new(move || {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        // (no window yet: the cell says "closed", and the thread ends as soon as it has made one)
        let w = hwnd.swap(-1, Ordering::AcqRel);
        if w > 0 {
            let _ =
                unsafe { PostMessageW(Some(HWND(w as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
    })
}

#[cfg(windows)]
thread_local! {
    static CALLBACK: std::cell::RefCell<Option<Box<dyn Fn(Signal) + Send>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
fn run(out: Arc<AtomicIsize>, callback: Box<dyn Fn(Signal) + Send>) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Power::{
        RegisterPowerSettingNotification, UnregisterPowerSettingNotification,
    };
    use windows::Win32::System::SystemServices::GUID_VIDEO_CURRENT_MONITOR_BRIGHTNESS;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DispatchMessageW, GetMessageW, HWND_MESSAGE,
        MSG, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
    };
    use windows::core::w;
    CALLBACK.with(|c| *c.borrow_mut() = Some(callback));
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("rf-hyperwatch"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("rf-hyperwatch"),
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        ) else {
            log::warn!("hyperwatch: no window");
            return;
        };
        // (published at once: a subscription dropped while the registrations below run still finds the window to close; one dropped
        // before this point has marked the cell -1, and the thread ends here)
        if out
            .compare_exchange(0, hwnd.0 as isize, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            return;
        }
        // (the window is known to the hook before the hooks are counted: one that comes up in between posts, and is followed below)
        WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
        follow_hooks(hwnd);
        let power = RegisterPowerSettingNotification(
            HANDLE(hwnd.0),
            &GUID_VIDEO_CURRENT_MONITOR_BRIGHTNESS,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        );
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        // (a watch started meanwhile has put its own window there)
        let _ = WINDOW.compare_exchange(hwnd.0 as isize, 0, Ordering::SeqCst, Ordering::SeqCst);
        if let Ok(p) = power {
            let _ = UnregisterPowerSettingNotification(p);
        }
    }
    CALLBACK.with(|c| *c.borrow_mut() = None);
}

#[cfg(windows)]
unsafe extern "system" fn proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::System::Power::POWERBROADCAST_SETTING;
    use windows::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEKEYBOARD,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, DestroyWindow, PBT_POWERSETTINGCHANGE, PostQuitMessage, RI_KEY_BREAK,
        WM_CLOSE, WM_DESTROY, WM_INPUT, WM_POWERBROADCAST,
    };
    let tell = |s: Signal| {
        CALLBACK.with(|c| {
            if let Some(f) = c.borrow().as_ref() {
                f(s)
            }
        })
    };
    match msg {
        WM_INPUT => {
            let mut raw = RAWINPUT::default();
            let mut size = size_of::<RAWINPUT>() as u32;
            let got = unsafe {
                GetRawInputData(
                    HRAWINPUT(lp.0 as *mut _),
                    RID_INPUT,
                    Some(&mut raw as *mut _ as *mut _),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                )
            };
            if got != u32::MAX && raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                let kb = unsafe { raw.data.keyboard };
                // (a key going down, not its release)
                if kb.Flags as u32 & RI_KEY_BREAK == 0 && is_user_key(kb.VKey) {
                    tell(Signal::UserKey);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_HOOKS_CHANGED => {
            follow_hooks(hwnd);
            windows::Win32::Foundation::LRESULT(0)
        }
        WM_HOOK_KEY => {
            tell(Signal::UserKey);
            windows::Win32::Foundation::LRESULT(0)
        }
        WM_POWERBROADCAST if wp.0 as u32 == PBT_POWERSETTINGCHANGE => {
            let s = unsafe { &*(lp.0 as *const POWERBROADCAST_SETTING) };
            let data =
                unsafe { std::slice::from_raw_parts(s.Data.as_ptr(), s.DataLength as usize) };
            if let Some(v) = brightness_of(data) {
                tell(Signal::PanelBrightness(v));
            }
            windows::Win32::Foundation::LRESULT(1)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            windows::Win32::Foundation::LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            windows::Win32::Foundation::LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_volume_and_media_keys_count() {
        for vk in [0xAD, 0xAE, 0xAF, 0xB0, 0xB1, 0xB2, 0xB3] {
            assert!(is_user_key(vk), "{vk:#x}");
        }
        for vk in [0x41, 0x20, 0x5B, 0xAC, 0xB4] {
            assert!(!is_user_key(vk), "{vk:#x}");
        }
    }

    #[test]
    fn the_brightness_notification_is_read_as_a_percentage() {
        assert_eq!(brightness_of(&[70, 0, 0, 0]), Some(70));
        assert_eq!(brightness_of(&[101, 0, 0, 0]), None, "not a percentage");
        assert_eq!(brightness_of(&[1, 2]), None, "too short");
    }
}
