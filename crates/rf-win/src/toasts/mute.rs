//! Muting the notification banners: Windows' own "Do not disturb" switch.
//!
//! Windows keeps it as the user's selected "quiet hours" profile, reached through the COM interface its own Settings page uses
//! (`IQuietHoursSettings`, not documented). `Unrestricted` is "Do not disturb" off; `PriorityOnly` is on: banners and sounds stay
//! quiet, the notifications still collect in the list. The change applies at once and Settings shows the same state.
//! (Writing `NOC_GLOBAL_SETTING_TOASTS_ENABLED` in the registry does not work: banners keep showing.)

use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, PCWSTR, PWSTR, w};

const CLSID_QUIET_HOURS: GUID = GUID::from_u128(0xf53321fa_34f8_4b7f_b9a3_361877cb94cf);
const OFF: PCWSTR = w!("Microsoft.QuietHoursProfile.Unrestricted");
const ON: PCWSTR = w!("Microsoft.QuietHoursProfile.PriorityOnly");

// only the first two methods of the table are declared: nothing past them is called
#[windows::core::interface("6bff4732-81ec-4ffb-ae67-b6c1bc29631f")]
unsafe trait IQuietHoursSettings: IUnknown {
    unsafe fn get_profile(&self, id: *mut PWSTR) -> HRESULT;
    unsafe fn set_profile(&self, id: PCWSTR) -> HRESULT;
}

/// Runs `f` with the settings object, with COM ready on this thread.
fn with_settings<T>(
    f: impl FnOnce(&IQuietHoursSettings) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    unsafe {
        // a thread that already has another apartment answers with an error: COM is ready there all the same
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = CoCreateInstance::<_, IQuietHoursSettings>(
            &CLSID_QUIET_HOURS,
            None,
            CLSCTX_LOCAL_SERVER,
        )
        .and_then(|s| f(&s));
        if init.is_ok() {
            CoUninitialize();
        }
        result
    }
}

/// Whether the banners show ("Do not disturb" off). True when Windows cannot be asked.
pub fn banners_enabled() -> bool {
    with_settings(|s| unsafe {
        let mut id = PWSTR::null();
        s.get_profile(&mut id).ok()?;
        let off = !id.is_null() && id.as_wide() == OFF.as_wide();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok(off)
    })
    .unwrap_or_else(|e| {
        log::warn!("toasts: cannot read Do not disturb: {e}");
        true
    })
}

/// Turns the banners on (`true`) or off (`false`). Returns whether they are as asked afterwards.
pub fn set_banners_enabled(on: bool) -> bool {
    if let Err(e) = with_settings(|s| unsafe { s.set_profile(if on { OFF } else { ON }).ok() }) {
        log::warn!("toasts: cannot change Do not disturb: {e}");
        return false;
    }
    banners_enabled() == on
}

#[cfg(test)]
mod tests {
    /// By hand, on a real desktop (it flips the switch for a moment and puts it back):
    /// `cargo test -p rf-win --lib toasts::mute -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn the_switch_reads_back_what_was_written_and_the_users_value_is_put_back() {
        let before = super::banners_enabled();
        assert!(super::set_banners_enabled(false));
        assert!(!super::banners_enabled());
        assert!(super::set_banners_enabled(true));
        assert!(super::banners_enabled());
        assert!(super::set_banners_enabled(before));
    }
}
