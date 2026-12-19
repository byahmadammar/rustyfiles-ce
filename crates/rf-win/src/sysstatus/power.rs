//! The battery: percent, charging, battery saver. `GetSystemPowerStatus` for the reading and `PowerSettingRegisterNotification` for
//! the changes, in its CALLBACK form (no window needed; Windows calls a function of ours on a thread of its own). The machine this
//! was written on is a desktop with no battery: `present` is false there and the panel leaves the tile out (and registers nothing).
//!
//! Multiple callers (the dock's right island and the control centre while it is open) follow it through [`Hub`]; one shared set
//! of Windows notifications runs while at least one caller is listening, and ends when the last one leaves (issue 1698).

use std::ffi::c_void;
use std::sync::OnceLock;

use parking_lot::Mutex;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, GetSystemPowerStatus, HPOWERNOTIFY,
    PowerSettingRegisterNotification, PowerSettingUnregisterNotification, SYSTEM_POWER_STATUS,
};
use windows::Win32::UI::WindowsAndMessaging::REGISTER_NOTIFICATION_FLAGS;
use windows::core::GUID;

use super::{Hub, Subscription};

/// What the interface draws the battery from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BatterySnapshot {
    /// The machine has a battery.
    pub present: bool,
    /// 0..=100; `None`: Windows does not know.
    pub percent: Option<u8>,
    pub charging: bool,
    /// Plugged in (it may be full, not charging).
    pub on_ac: bool,
    /// Battery saver is on.
    pub saver: bool,
    /// Minutes left on the battery, when Windows says.
    pub minutes_left: Option<u32>,
}

/// The pure part: a `SYSTEM_POWER_STATUS` as its fields.
pub fn from_status(
    ac_line: u8,
    battery_flag: u8,
    percent: u8,
    system_flag: u8,
    seconds_left: u32,
) -> BatterySnapshot {
    // BatteryFlag: 128 no system battery, 255 unknown; bit 8 (value 8) charging
    let present = battery_flag != 255 && battery_flag & 128 == 0;
    if !present {
        return BatterySnapshot::default();
    }
    BatterySnapshot {
        present: true,
        percent: (percent <= 100).then_some(percent),
        charging: battery_flag & 8 != 0,
        on_ac: ac_line == 1,
        saver: system_flag & 1 != 0,
        // 0xFFFFFFFF: unknown (also while on AC)
        minutes_left: (seconds_left != u32::MAX).then_some(seconds_left / 60),
    }
}

/// Reads the battery now (cheap; no blocking to speak of).
pub fn read() -> BatterySnapshot {
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s) }.is_err() {
        return BatterySnapshot::default();
    }
    from_status(
        s.ACLineStatus,
        s.BatteryFlag,
        s.BatteryLifePercent,
        s.SystemStatusFlag,
        s.BatteryLifeTime,
    )
}

static HUB: OnceLock<Hub<BatterySnapshot>> = OnceLock::new();

fn hub() -> &'static Hub<BatterySnapshot> {
    HUB.get_or_init(Hub::new)
}

struct Reg {
    count: usize,
    handles: Vec<isize>,
}

static REG: Mutex<Reg> = Mutex::new(Reg {
    count: 0,
    handles: Vec::new(),
});

/// Windows' callback. The system calls it on a thread of its own; it reads the battery again and tells every follower.
unsafe extern "system" fn on_power(
    _context: *const c_void,
    _kind: u32,
    _setting: *const c_void,
) -> u32 {
    if let Some(hub) = HUB.get() {
        hub.publish(read());
    }
    0
}

/// `GUID_BATTERY_PERCENTAGE_REMAINING`, `GUID_ACDC_POWER_SOURCE`, `GUID_POWER_SAVING_STATUS`.
const SETTINGS: [GUID; 3] = [
    GUID::from_u128(0xa7ad8041_b45a_4cae_87a3_eecbb468a9e1),
    GUID::from_u128(0x5d3e9a59_e9d5_4b00_a6bd_ff34ff516548),
    GUID::from_u128(0xe00958c0_c213_4ace_ac77_fecced2eeea5),
];

/// The notification flag for "the recipient is a callback" (`DEVICE_NOTIFY_CALLBACK`).
const DEVICE_NOTIFY_CALLBACK: u32 = 2;

/// Follows the battery: `callback` is told the reading when the percentage, the power source or battery saver changes (from a thread
/// of Windows'). Not called at once unless another follower already started it: [`read`] is cheap, the caller reads first.
/// Registers nothing on a machine without a battery. Multiple callers share one set of Windows notifications.
pub fn subscribe(callback: impl Fn(BatterySnapshot) + Send + Sync + 'static) -> Subscription {
    if !read().present {
        return Subscription::new(|| {});
    }
    let sub = hub().subscribe(move |b| callback(*b));
    // The parameters are what the "recipient" handle points at; Windows may read them again later, so they live for the process (one
    // small block, made once; they only name the callback and carry no context).
    static PARAMS: OnceLock<usize> = OnceLock::new();
    let params = *PARAMS.get_or_init(|| {
        Box::into_raw(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power),
            Context: std::ptr::null_mut(),
        })) as usize
    });
    {
        let mut reg = REG.lock();
        reg.count += 1;
        if reg.count == 1 {
            // `RegisterPowerSettingNotification` in user32 rejects `DEVICE_NOTIFY_CALLBACK` with
            // `ERROR_INVALID_PARAMETER`; callback delivery requires `PowerSettingRegisterNotification` (issue 1698).
            let recipient = HANDLE(params as *mut c_void);
            for g in &SETTINGS {
                let mut handle: *mut c_void = std::ptr::null_mut();
                let err = unsafe {
                    PowerSettingRegisterNotification(
                        g,
                        REGISTER_NOTIFICATION_FLAGS(DEVICE_NOTIFY_CALLBACK),
                        recipient,
                        &mut handle,
                    )
                };
                if err == ERROR_SUCCESS {
                    reg.handles.push(handle as isize);
                } else {
                    log::debug!("power: no notification for {g:?}: {err:?}");
                }
            }
        }
    }
    Subscription::new(move || {
        drop(sub);
        let mut reg = REG.lock();
        reg.count = reg.count.saturating_sub(1);
        if reg.count == 0 {
            for h in reg.handles.drain(..) {
                unsafe {
                    let _ = PowerSettingUnregisterNotification(HPOWERNOTIFY(h));
                }
            }
            if let Some(hub) = HUB.get() {
                hub.clear();
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_has_no_battery() {
        // AC on, "no system battery" (128), percent unknown (255), no saver, no time
        assert_eq!(
            from_status(1, 128, 255, 0, u32::MAX),
            BatterySnapshot::default()
        );
        assert!(!from_status(1, 128, 255, 0, u32::MAX).present);
    }

    #[test]
    fn a_laptop_on_battery_and_on_the_charger() {
        // on battery, 63 %, high (1), 2 h 5 min left
        let a = from_status(0, 1, 63, 0, 7500);
        assert_eq!(
            a,
            BatterySnapshot {
                present: true,
                percent: Some(63),
                charging: false,
                on_ac: false,
                saver: false,
                minutes_left: Some(125)
            }
        );
        // plugged in and charging (flag 8 | 1), no time known
        let b = from_status(1, 9, 80, 0, u32::MAX);
        assert!(b.present && b.charging && b.on_ac);
        assert_eq!(b.minutes_left, None);
        // plugged in, full, not charging
        let c = from_status(1, 1, 100, 0, u32::MAX);
        assert!(c.present && !c.charging && c.on_ac);
    }

    #[test]
    fn multiple_followers_receive_updates_until_their_own_subscription_drops() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hub = Hub::<BatterySnapshot>::new();
        let first_hits = Arc::new(AtomicUsize::new(0));
        let second_hits = Arc::new(AtomicUsize::new(0));
        let f1 = first_hits.clone();
        let f2 = second_hits.clone();

        let s1 = hub.subscribe(move |_| {
            f1.fetch_add(1, Ordering::SeqCst);
        });
        let s2 = hub.subscribe(move |_| {
            f2.fetch_add(1, Ordering::SeqCst);
        });
        hub.publish(from_status(1, 9, 80, 0, u32::MAX));
        assert_eq!(first_hits.load(Ordering::SeqCst), 1);
        assert_eq!(second_hits.load(Ordering::SeqCst), 1);

        drop(s2);
        hub.publish(from_status(0, 1, 79, 0, 7200));
        assert_eq!(
            first_hits.load(Ordering::SeqCst),
            2,
            "the remaining follower still hears changes"
        );
        assert_eq!(second_hits.load(Ordering::SeqCst), 1);
        drop(s1);

        hub.clear();
        assert_eq!(
            hub.latest(),
            None,
            "clearing drops stale cached snapshots once nobody listens"
        );
    }

    #[test]
    fn power_setting_callback_registration_succeeds_on_windows() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn cb(
            _ctx: *const c_void,
            _kind: u32,
            _setting: *const c_void,
        ) -> u32 {
            CALLS.fetch_add(1, Ordering::SeqCst);
            0
        }

        let params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(cb),
            Context: std::ptr::null_mut(),
        };
        let recipient =
            HANDLE((&params as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS) as *mut c_void);
        let mut handle: *mut c_void = std::ptr::null_mut();
        let err = unsafe {
            PowerSettingRegisterNotification(
                &SETTINGS[1],
                REGISTER_NOTIFICATION_FLAGS(DEVICE_NOTIFY_CALLBACK),
                recipient,
                &mut handle,
            )
        };
        assert_eq!(err, ERROR_SUCCESS);
        assert!(!handle.is_null());
        let unreg = unsafe { PowerSettingUnregisterNotification(HPOWERNOTIFY(handle as isize)) };
        assert_eq!(unreg, ERROR_SUCCESS);
    }

    #[test]
    fn battery_saver_is_a_flag() {
        assert!(from_status(0, 2, 18, 1, 600).saver);
        assert!(!from_status(0, 2, 18, 0, 600).saver);
    }

    #[test]
    fn a_battery_that_does_not_know_its_level_has_no_percent() {
        // flag 255 (unknown) with percent 255 is "no battery information": treated as none; a present battery with an unreadable
        // percent is a battery without a number
        assert!(!from_status(1, 255, 255, 0, u32::MAX).present);
        let s = from_status(0, 1, 255, 0, u32::MAX);
        assert!(s.present && s.percent.is_none());
    }
}
