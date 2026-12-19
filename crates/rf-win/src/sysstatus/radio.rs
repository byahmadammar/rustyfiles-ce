//! Switching a radio on and off (Wi-Fi, Bluetooth): WinRT `Radio`, which is what Windows' own quick settings and its Settings app
//! use, so the switch here and the switch there are the same switch.
//!
//! WAS NOT DONE at first. The notes of `network` and `bluetooth` said `Radio.SetStateAsync` was "not found solid for a program with
//! no package identity", and it had not been tried, because trying it changes the user's radios. Then the control centre's buttons
//! were to work instead of only opening the settings, and it was tried on a PC whose Wi-Fi was off and unused: see the test at the end, run by hand.
//!
//! A switch is the user's click and nothing else. It is made on a thread of its own ([`set`]): `SetStateAsync` answers after
//! a second or so, and waiting for a WinRT answer is not something the interface's thread may do.
//! Whoever follows the radio (`bluetooth`, `wifi`) hears of the new state from Windows (`Radio.StateChanged`).

use std::time::Duration;
use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState};

use super::init_mta;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    WiFi,
    Bluetooth,
}

/// Where a radio is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Power {
    #[default]
    Off,
    On,
    /// Turned off by a hardware switch or a policy: it cannot be turned on from here.
    Disabled,
}

/// What a press on a radio's button asks for: on when it is off, off when it is on, nothing when it cannot be switched.
pub fn toggled(now: Power) -> Option<bool> {
    match now {
        Power::Off => Some(true),
        Power::On => Some(false),
        Power::Disabled => None,
    }
}

/// How many times the radio listing is asked for when it missed the radio, and how long between the asks.
const LIST_TRIES: u32 = 4;
const LIST_WAIT: Duration = Duration::from_millis(50);

/// The machine's radio of that kind (blocks a moment; an MTA thread).
pub(crate) fn find(kind: Kind) -> Option<Radio> {
    let want = match kind {
        Kind::WiFi => RadioKind::WiFi,
        Kind::Bluetooth => RadioKind::Bluetooth,
    };
    // The Radio manager answers `GetRadiosAsync` with an error or misses the radio now and then right after it
    // was switched (issue 3067: `the machine has no such radio` in the log, and the control centre took the
    // Bluetooth tile away and brought it back while Windows still had the radio). A few quick tries tell a
    // manager between states from a machine that has no such radio.
    asked_again(LIST_TRIES, LIST_WAIT, || {
        let all = Radio::GetRadiosAsync().ok()?.join().ok()?;
        all.into_iter().find(|r| r.Kind().ok() == Some(want))
    })
}

/// `ask` up to `tries` times, `wait` apart, until it finds something: a failed or empty listing is asked again before its
/// answer is believed (see [`find`]).
fn asked_again<T>(tries: u32, wait: Duration, mut ask: impl FnMut() -> Option<T>) -> Option<T> {
    for attempt in 0..tries {
        if attempt > 0 {
            std::thread::sleep(wait);
        }
        if let Some(found) = ask() {
            return Some(found);
        }
    }
    None
}

pub(crate) fn power_of(radio: &Radio) -> Power {
    match radio.State().unwrap_or(RadioState::Unknown) {
        RadioState::On => Power::On,
        RadioState::Disabled => Power::Disabled,
        _ => Power::Off,
    }
}

/// Reads the radio once on the calling thread (`None`: the machine has none). Blocks.
pub fn read_once(kind: Kind) -> Option<Power> {
    init_mta();
    find(kind).map(|r| power_of(&r))
}

/// Switches the radio on the calling thread and waits for Windows' answer (an MTA thread; a second or two).
pub fn set_blocking(kind: Kind, on: bool) -> Result<(), String> {
    let allowed = |s: RadioAccessStatus, what: &str| {
        if s == RadioAccessStatus::Allowed {
            Ok(())
        } else {
            Err(format!("{what}: Windows said no ({})", s.0))
        }
    };
    // `RequestAccessAsync` asks for consent in a UI context. From the switch thread it fails on some Windows versions with
    // RPC_E_CHANGED_MODE ("Cannot change thread mode after it is set", issue 3067, seen on Windows 10 19044), and that error
    // used to stop the switch. It is still asked where it answers, so a PC on which the switch worked takes the same steps
    // as before; an ERROR from it is not a refusal, and `SetStateAsync` answers with the same `RadioAccessStatus`, which
    // `allowed` checks.
    match Radio::RequestAccessAsync().and_then(|op| op.join()) {
        Ok(access) => allowed(access, "access to the radios")?,
        Err(e) => {
            log::debug!("radio: the access question was not answered ({e}); switching without it")
        }
    }
    let radio = find(kind).ok_or("the machine has no such radio")?;
    let answer = radio
        .SetStateAsync(if on { RadioState::On } else { RadioState::Off })
        .and_then(|op| op.join())
        .map_err(|e| e.to_string())?;
    allowed(answer, "the switch")
}

/// The user pressed a radio's button: switches it on a thread of its own and returns at once.
pub fn set(kind: Kind, on: bool) {
    let spawned = std::thread::Builder::new()
        .name("rf-radio".into())
        .spawn(move || {
            init_mta();
            if let Err(e) = set_blocking(kind, on) {
                log::warn!(
                    "radio: {kind:?} was not switched {}: {e}",
                    if on { "on" } else { "off" }
                );
            }
        });
    if let Err(e) = spawned {
        log::warn!("radio: the thread did not start: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_asks_for_the_other_state_and_for_nothing_when_the_radio_cannot_be_switched() {
        assert_eq!(toggled(Power::Off), Some(true));
        assert_eq!(toggled(Power::On), Some(false));
        assert_eq!(toggled(Power::Disabled), None);
    }

    #[test]
    fn a_missed_listing_is_asked_again_before_a_machine_without_the_radio_is_believed() {
        let mut asked = 0;
        let found = asked_again(LIST_TRIES, Duration::ZERO, || {
            asked += 1;
            (asked == 2).then_some("Bluetooth")
        });
        assert_eq!(found, Some("Bluetooth"));
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_machine_without_the_radio_is_asked_the_whole_number_of_tries() {
        let mut asked = 0;
        let found: Option<&str> = asked_again(LIST_TRIES, Duration::ZERO, || {
            asked += 1;
            None
        });
        assert_eq!(found, None);
        assert_eq!(asked, LIST_TRIES);
    }

    /// On the PC it is run on: the Wi-Fi radio is switched to its other state and back. ONLY for a PC whose Wi-Fi is not what
    /// connects it (it goes off for a moment if it was on). Bluetooth is never tried this way: a keyboard and a mouse hang on it.
    #[test]
    #[ignore = "switches the Wi-Fi radio of the PC it runs on, and back; run by hand"]
    fn the_wifi_radio_is_switched_and_put_back() {
        let Some(was) = read_once(Kind::WiFi) else {
            return;
        };
        let Some(other) = toggled(was) else { return };
        set_blocking(Kind::WiFi, other).expect("the switch");
        let now = read_once(Kind::WiFi);
        set_blocking(Kind::WiFi, !other).expect("the switch back");
        assert_eq!(now, Some(if other { Power::On } else { Power::Off }));
        assert_eq!(read_once(Kind::WiFi), Some(was));
    }
}
