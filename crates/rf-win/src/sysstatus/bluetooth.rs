//! Bluetooth: whether the radio is on, which devices are paired and which of them are connected (WinRT `Radio`, and
//! `DeviceInformation` over the paired and the connected devices' selectors). Reading only: the radio is switched through
//! `super::radio` (the user's press on the tile's button), and a device is not connected or disconnected from here.
//!
//! RUNS only while the panel is open ([`subscribe`] starts a thread of its own, MTA; dropping the subscription ends it): the radio's
//! `StateChanged` and a `DeviceWatcher` on the connected devices (classic and low energy) post a message, the thread reads again.
//! The watcher also announces every device that is already connected when it starts; those announcements are one burst and are
//! read once.
//!
//! A machine without a Bluetooth adapter gives `available: false` and the tile is left out. An adapter whose radio the
//! listing misses for a moment still gives a tile and its state reads as unavailable until a later reading finds the
//! radio (issue 2745).

use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
use windows::Devices::Enumeration::{DeviceInformation, DeviceWatcher};
use windows::Devices::Radios::{Radio, RadioState};
use windows::Foundation::TypedEventHandler;

use super::{Subscription, init_mta};

pub use super::radio::Power;

/// One paired device.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Device {
    pub name: String,
    pub connected: bool,
    /// Its address (twelve hex digits), when Windows' id for it carries one: what its battery and its sound are found by.
    pub address: Option<String>,
    /// Its battery in percent, when it reports one.
    pub battery: Option<u8>,
    /// It has sound here (a headset, a speaker): its sound can be connected and let go (`btaudio::set_connected`).
    pub audio: bool,
    /// Its stereo side can be used now (what Windows calls "music"), and its microphone ("voice"): `btaudio::sound_links`.
    pub music: bool,
    pub voice: bool,
}

/// The devices with what is known of each by its address: the battery it reports, whether it has sound, and of that sound whether
/// its music and its voice can be used (`sound`: (address, music, voice)).
///
/// ONE ROW FOR ONE DEVICE. A phone (and many a headset) is listed twice by Windows, once as a classic device and once as a low
/// energy one, with two names and the same address (seen with "Alex's iPhone", not connected, and "4", connected,
/// both with the phone's battery). Two entries of one address are one device: connected if either is, under the longer of the two
/// names (the short one is what the low energy side happens to call itself), where the first of them stood.
pub fn with_details(
    mut devices: Vec<Device>,
    addresses: &[(String, String)],
    batteries: &[(String, u8)],
    audio: &[String],
    sound: &[(String, bool, bool)],
) -> Vec<Device> {
    for d in &mut devices {
        d.address = addresses
            .iter()
            .find(|(name, _)| *name == d.name)
            .map(|(_, a)| a.clone());
        if let Some(a) = &d.address {
            d.battery = batteries
                .iter()
                .find(|(b, _)| b == a)
                .map(|(_, level)| *level);
            d.audio = audio.contains(a);
            (d.music, d.voice) = sound
                .iter()
                .find(|(b, ..)| b == a)
                .map_or((false, false), |&(_, music, voice)| (music, voice));
        }
    }
    let mut out: Vec<Device> = Vec::new();
    for d in devices {
        match out
            .iter_mut()
            .find(|o| o.address.is_some() && o.address == d.address)
        {
            Some(first) => {
                first.connected |= d.connected;
                first.music |= d.music;
                first.voice |= d.voice;
                first.battery = first.battery.or(d.battery);
                if d.name.chars().count() > first.name.chars().count() {
                    first.name = d.name;
                }
            }
            None => out.push(d),
        }
    }
    // A device with sound is connected when its sound is, as Windows' own Settings says (issue 1325: earbuds Windows called
    // "Paired" were shown connected; their low energy side, which reports the battery, stays connected without the sound)
    for d in &mut out {
        if d.audio && !d.music && !d.voice {
            d.connected = false;
        }
    }
    out
}

/// The list of devices as it is shown: every paired device once, the connected ones first (in the order Windows gave them), the
/// others by name. A device that is connected without being in the list of paired ones is in it all the same.
pub fn devices_of(paired: Vec<String>, connected: &[String]) -> Vec<Device> {
    let mut out: Vec<Device> = connected
        .iter()
        .map(|n| Device {
            name: n.clone(),
            connected: true,
            ..Default::default()
        })
        .collect();
    let mut rest: Vec<String> = paired
        .into_iter()
        .filter(|n| !connected.contains(n))
        .collect();
    rest.sort_by_key(|n| n.to_lowercase());
    rest.dedup();
    out.extend(rest.into_iter().map(|name| Device {
        name,
        ..Default::default()
    }));
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BluetoothSnapshot {
    /// The machine has a Bluetooth adapter.
    pub available: bool,
    pub power: Power,
    /// The names of the connected devices (in the order Windows gave them, without repeats).
    pub connected: Vec<String>,
    /// The paired devices, the connected ones first (`devices_of`). Empty while the radio is off.
    pub devices: Vec<Device>,
    /// The adapter's Bluetooth version ("5.4"), when Windows tells its LMP version.
    pub version: Option<&'static str>,
}

/// The adapter's version, kept once it is known (the adapter does not change while it is there; one plugged in later is read when
/// it first answers).
fn adapter_version() -> Option<&'static str> {
    static KNOWN: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    if let Some(v) = KNOWN.get() {
        return Some(v);
    }
    let v = super::btaudio::adapter_lmp_version().and_then(super::btaudio::version_of_lmp)?;
    Some(KNOWN.get_or_init(|| v))
}

enum Msg {
    Read,
    Quit,
}

const BURST: Duration = Duration::from_millis(200);

/// How often the list is read again while it is followed with the panel open.
const REFRESH: Duration = Duration::from_secs(3);

/// A reading that could not see the radio (the listing missed it, or its state was still `Unknown`) is not believed at once: the
/// last good one stays for up to `HOLD_READS` readings, taken `HOLD_WAIT` apart, and only then does the new one show (issue 3228:
/// Bluetooth turned on from the dock vanished or fell back to off until it had settled).
const HOLD_READS: u32 = 8;
const HOLD_WAIT: Duration = Duration::from_secs(1);

/// What to tell after a reading. `transient` says the reading saw no radio, or a radio whose state was not known yet; `held` counts
/// the readings in a row that were not believed (kept by the caller). Pure, so the rule is tested without a radio.
fn steady(
    last: Option<&BluetoothSnapshot>,
    now: BluetoothSnapshot,
    transient: bool,
    held: &mut u32,
) -> BluetoothSnapshot {
    if let Some(last) = last
        && transient
        && last.available
        && *held < HOLD_READS
    {
        *held += 1;
        return last.clone();
    }
    *held = if transient { (*held).max(1) } else { 0 };
    now
}

/// Whether a reading is in doubt: the reading itself was (`transient`: no radio, or one that does not know its state yet), or
/// it says the radio cannot be switched while the last good reading had it on (issue 3228: a connected radio that turns into
/// "unavailable" for a moment must not take the tile's connected state with it).
fn doubtful(last: Option<&BluetoothSnapshot>, now: &BluetoothSnapshot, transient: bool) -> bool {
    transient
        || (now.power == Power::Disabled
            && last.is_some_and(|l| l.available && l.power == Power::On))
}

/// How long after the start or after a word from Windows the quick reading goes on for a follower that is not a panel, and how often
/// it looks when that time has passed.
const SETTLE: Duration = Duration::from_secs(20);
const IDLE: Duration = Duration::from_secs(120);

/// Who follows. A panel that is open shows the list, so it looks every few seconds. HyperIsland follows all day with nothing open
/// (issue 3184: a reading is four device queries, a walk over the sound endpoints and the batteries' SetupAPI properties, every 3 s
/// for as long as the PC is on): it reads when Windows says something changed, looks quickly for a while after that (a headset's
/// music and voice come a few seconds after its connection), and otherwise only rarely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    Panel,
    Background,
}

/// How long the thread waits before it reads again when nothing was said: `quiet` is the time since the start or since the last word
/// from Windows.
fn wait_for(pace: Pace, quiet: Duration) -> Duration {
    match pace {
        Pace::Panel => REFRESH,
        Pace::Background if quiet < SETTLE => REFRESH,
        Pace::Background => IDLE,
    }
}

/// Follows Bluetooth with a panel open (see [`Pace::Panel`]).
pub fn subscribe(callback: impl Fn(&BluetoothSnapshot) + Send + Sync + 'static) -> Subscription {
    subscribe_paced(Pace::Panel, callback)
}

/// Follows Bluetooth (see the module docs): `callback` is called from the thread of its own, at once with the first reading and at
/// every change after it.
pub fn subscribe_paced(
    pace: Pace,
    callback: impl Fn(&BluetoothSnapshot) + Send + Sync + 'static,
) -> Subscription {
    let (tx, rx) = channel::<Msg>();
    let wake = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("rf-bluetooth".into())
        .spawn(move || {
            init_mta();
            let mut keep = Follow::new(&wake);
            let mut shown: Option<BluetoothSnapshot> = None;
            let mut good: Option<BluetoothSnapshot> = cached();
            let tell = |shown: &mut Option<BluetoothSnapshot>, s: BluetoothSnapshot| {
                if shown.as_ref() != Some(&s) {
                    // (counts only: no name and no address goes into the log)
                    let count =
                        |has: fn(&Device) -> bool| s.devices.iter().filter(|d| has(d)).count();
                    log::info!(
                        "bluetooth: {} connected, {} with music, {} with voice, {} with a battery",
                        s.connected.len(),
                        count(|d| d.music),
                        count(|d| d.voice),
                        count(|d| d.battery.is_some())
                    );
                    callback(&s);
                    *shown = Some(s);
                }
            };
            let mut held = 0u32;
            let mut read_and_tell = |shown: &mut Option<BluetoothSnapshot>,
                                     good: &mut Option<BluetoothSnapshot>,
                                     held: &mut u32| {
                let (now, transient) = read_with_doubt();
                let transient = doubtful(good.as_ref(), &now, transient);
                let s = steady(good.as_ref(), now, transient, held);
                if !transient {
                    *good = Some(s.clone());
                }
                tell(shown, s);
            };
            read_and_tell(&mut shown, &mut good, &mut held);
            let mut heard = std::time::Instant::now();
            loop {
                // (a reading that was not believed is looked at again soon)
                let wait = if held > 0 && held < HOLD_READS {
                    HOLD_WAIT
                } else {
                    wait_for(pace, heard.elapsed())
                };
                let msg = match rx.recv_timeout(wait) {
                    Ok(msg) => msg,
                    // (music or voice can come or go with no word from the connection watchers: look again; the same reading is not told)
                    Err(RecvTimeoutError::Timeout) => {
                        read_and_tell(&mut shown, &mut good, &mut held);
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                if matches!(msg, Msg::Quit) {
                    break;
                }
                heard = std::time::Instant::now();
                loop {
                    match rx.recv_timeout(BURST) {
                        Ok(Msg::Quit) => {
                            keep.stop();
                            return;
                        }
                        Ok(Msg::Read) => continue,
                        Err(_) => break,
                    }
                }
                // the radio may have appeared or gone since the handlers were put on it
                keep.refresh_radio(&wake);
                read_and_tell(&mut shown, &mut good, &mut held);
            }
            keep.stop();
        });
    if let Err(e) = spawned {
        log::warn!("bluetooth: the thread did not start: {e}");
    }
    Subscription::new(move || {
        let _ = tx.send(Msg::Quit);
    })
}

/// Reads once on the calling thread (a probe). Blocks.
pub fn read_once() -> BluetoothSnapshot {
    init_mta();
    read()
}

fn radio() -> Option<Radio> {
    super::radio::find(super::radio::Kind::Bluetooth)
}

/// The last real reading that saw the radio, kept across follower threads: a new panel's thread starts from it, so a
/// listing that misses the radio on its first reading does not show the tile as unavailable while the connection is still there.
static LAST: std::sync::Mutex<Option<BluetoothSnapshot>> = std::sync::Mutex::new(None);

fn cached() -> Option<BluetoothSnapshot> {
    LAST.lock().ok().and_then(|slot| slot.clone())
}

fn remember(snapshot: &BluetoothSnapshot) {
    if let Ok(mut slot) = LAST.lock() {
        *slot = Some(snapshot.clone());
    }
}

/// The reading when the radio listing has no Bluetooth radio in it. The tile stays while the machine has an adapter
/// (issue 2745: the tile vanished again and again while Bluetooth was on and a keyboard was connected) and the state
/// reads as unavailable until a later reading finds the radio. No adapter means no tile as before.
fn without_radio(adapter_present: bool, version: Option<&'static str>) -> BluetoothSnapshot {
    if adapter_present {
        BluetoothSnapshot {
            available: true,
            power: Power::Disabled,
            version,
            ..Default::default()
        }
    } else {
        BluetoothSnapshot::default()
    }
}

fn read() -> BluetoothSnapshot {
    read_with_doubt().0
}

/// The reading, and whether it is in doubt: no radio in the listing, or a radio that does not know its state yet (what an adapter
/// that is coming up says). The state `Unknown` reads as off, and a missing radio as unavailable (see `power_of`, `without_radio`).
fn read_with_doubt() -> (BluetoothSnapshot, bool) {
    let Some(radio) = radio() else {
        return (
            without_radio(super::btaudio::adapter_present(), adapter_version()),
            true,
        );
    };
    let doubt = radio.State().map_or(true, |s| s == RadioState::Unknown);
    let snapshot = read_radio(&radio);
    if !doubt && snapshot.power != Power::Disabled {
        remember(&snapshot);
    }
    (snapshot, doubt)
}

fn read_radio(radio: &Radio) -> BluetoothSnapshot {
    let power = super::radio::power_of(radio);
    let version = adapter_version();
    if power != Power::On {
        return BluetoothSnapshot {
            available: true,
            power,
            version,
            ..Default::default()
        };
    }
    let (connected, mut addresses) = found(selectors());
    let (paired, more) = found(paired_selectors());
    addresses.extend(more);
    // (one walk over the sound endpoints, which opens nothing on their drivers: this is read again every few seconds)
    let sounds = super::btaudio::sounds();
    let devices = with_details(
        devices_of(paired, &connected),
        &addresses,
        &super::btaudio::battery_levels(),
        &super::btaudio::audio_of(&sounds),
        &super::btaudio::sound_links(&sounds),
    );
    // (the names the tile tells are the rows' own: a device listed twice is told once, by the name its row has)
    let connected = devices
        .iter()
        .filter(|d| d.connected)
        .map(|d| d.name.clone())
        .collect();
    BluetoothSnapshot {
        available: true,
        power,
        connected,
        devices,
        version,
    }
}

fn paired_selectors() -> Vec<windows::core::HSTRING> {
    let mut v = Vec::new();
    if let Ok(s) = BluetoothDevice::GetDeviceSelectorFromPairingState(true) {
        v.push(s);
    }
    if let Ok(s) = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true) {
        v.push(s);
    }
    v
}

fn selectors() -> Vec<windows::core::HSTRING> {
    let mut v = Vec::new();
    if let Ok(s) =
        BluetoothDevice::GetDeviceSelectorFromConnectionStatus(BluetoothConnectionStatus::Connected)
    {
        v.push(s);
    }
    if let Ok(s) = BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(
        BluetoothConnectionStatus::Connected,
    ) {
        v.push(s);
    }
    v
}

/// The devices the selectors find: their names, each once, in the order Windows gave them; and (name, address) for every one
/// whose id carries an address.
fn found(selectors: Vec<windows::core::HSTRING>) -> (Vec<String>, Vec<(String, String)>) {
    let (mut names, mut addresses): (Vec<String>, Vec<(String, String)>) = (Vec::new(), Vec::new());
    for sel in selectors {
        let Some(found) = DeviceInformation::FindAllAsyncAqsFilter(&sel)
            .ok()
            .and_then(|op| op.join().ok())
        else {
            continue;
        };
        for d in found {
            if let Ok(n) = d.Name() {
                let n = n.to_string();
                if n.trim().is_empty() {
                    continue;
                }
                if let Some(a) = d
                    .Id()
                    .ok()
                    .and_then(|id| super::btaudio::address_of_winrt_id(&id.to_string()))
                {
                    addresses.push((n.clone(), a));
                }
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
    }
    (names, addresses)
}

/// The handlers that make the thread read again, and what is needed to take them off.
struct Follow {
    radio: Option<(Radio, i64)>,
    watchers: Vec<(DeviceWatcher, i64, i64, i64)>,
}

impl Follow {
    fn new(wake: &Sender<Msg>) -> Follow {
        let mut f = Follow {
            radio: None,
            watchers: Vec::new(),
        };
        f.refresh_radio(wake);
        for sel in selectors() {
            let Ok(w) = DeviceInformation::CreateWatcherAqsFilter(&sel) else {
                continue;
            };
            let (a, u, r) = (poke(wake), poke(wake), poke(wake));
            let tokens = (
                w.Added(&TypedEventHandler::new(move |_, _| {
                    a();
                    Ok(())
                })),
                w.Updated(&TypedEventHandler::new(move |_, _| {
                    u();
                    Ok(())
                })),
                w.Removed(&TypedEventHandler::new(move |_, _| {
                    r();
                    Ok(())
                })),
            );
            if let (Ok(a), Ok(u), Ok(r)) = tokens
                && w.Start().is_ok()
            {
                f.watchers.push((w, a, u, r));
            }
        }
        f
    }

    /// Puts the state handler on the radio (again, when there is a different one than before).
    fn refresh_radio(&mut self, wake: &Sender<Msg>) {
        let Some(r) = radio() else {
            self.radio = None;
            return;
        };
        if self.radio.as_ref().is_some_and(|(old, _)| *old == r) {
            return;
        }
        if let Some((old, t)) = self.radio.take() {
            let _ = old.RemoveStateChanged(t);
        }
        let p = poke(wake);
        if let Ok(t) = r.StateChanged(&TypedEventHandler::new(move |_, _| {
            p();
            Ok(())
        })) {
            self.radio = Some((r, t));
        }
    }

    fn stop(&mut self) {
        if let Some((r, t)) = self.radio.take() {
            let _ = r.RemoveStateChanged(t);
        }
        for (w, a, u, r) in self.watchers.drain(..) {
            let _ = w.Stop();
            let _ = w.RemoveAdded(a);
            let _ = w.RemoveUpdated(u);
            let _ = w.RemoveRemoved(r);
        }
    }
}

fn poke(wake: &Sender<Msg>) -> impl Fn() + Send + 'static {
    let tx = wake.clone();
    move || {
        let _ = tx.send(Msg::Read);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_gets_its_battery_and_its_sound_by_its_address() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = devices_of(names(&["Kulaklık", "Fare", "Klavye"]), &names(&["Fare"]));
        let addresses = vec![
            ("Fare".to_string(), "F00DCAFE0001".to_string()),
            ("Kulaklık".to_string(), "94DB56ABCDEF".to_string()),
        ];
        let out = with_details(
            list,
            &addresses,
            &[("F00DCAFE0001".to_string(), 49)],
            &["94DB56ABCDEF".to_string()],
            &[],
        );
        let shown: Vec<(&str, Option<u8>, bool, bool)> = out
            .iter()
            .map(|d| (d.name.as_str(), d.battery, d.audio, d.address.is_some()))
            .collect();
        assert_eq!(
            shown,
            [
                ("Fare", Some(49), false, true),
                ("Klavye", None, false, false),
                ("Kulaklık", None, true, true)
            ]
        );
        // a phone that Windows lists twice (classic and low energy, one address): one row, connected, under its longer name
        let twice = devices_of(names(&["Alex's iPhone", "Klavye"]), &names(&["4"]));
        let phone = vec![
            ("4".to_string(), "AABBCCDDEEFF".to_string()),
            ("Alex's iPhone".to_string(), "AABBCCDDEEFF".to_string()),
        ];
        let out = with_details(twice, &phone, &[("AABBCCDDEEFF".to_string(), 49)], &[], &[]);
        let shown: Vec<(&str, bool, Option<u8>)> = out
            .iter()
            .map(|d| (d.name.as_str(), d.connected, d.battery))
            .collect();
        assert_eq!(
            shown,
            [("Alex's iPhone", true, Some(49)), ("Klavye", false, None)]
        );
        // two devices without an address are two devices, whatever their names
        let none = with_details(devices_of(names(&["a", "b"]), &[]), &[], &[], &[], &[]);
        assert_eq!(none.len(), 2);
    }

    #[test]
    fn music_and_voice_go_to_the_row_of_the_address_and_survive_two_entries_becoming_one() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = devices_of(names(&["Headset LE", "Mouse"]), &names(&["Headset"]));
        let addresses = vec![
            ("Headset".to_string(), "A".to_string()),
            ("Headset LE".to_string(), "A".to_string()),
            ("Mouse".to_string(), "B".to_string()),
        ];
        let sound = [
            ("A".to_string(), true, true),
            ("C".to_string(), true, false),
        ];
        let out = with_details(
            list,
            &addresses,
            &[("A".to_string(), 40)],
            &["A".to_string()],
            &sound,
        );
        let shown: Vec<(&str, bool, bool, Option<u8>)> = out
            .iter()
            .map(|d| (d.name.as_str(), d.music, d.voice, d.battery))
            .collect();
        assert_eq!(
            shown,
            [
                ("Headset LE", true, true, Some(40)),
                ("Mouse", false, false, None)
            ]
        );
        // the flags and the battery of the second entry reach the one row, also when the first had none
        let two = vec![
            Device {
                name: "a".into(),
                connected: true,
                ..Default::default()
            },
            Device {
                name: "bb".into(),
                ..Default::default()
            },
        ];
        let one_address = vec![
            ("a".to_string(), "A".to_string()),
            ("bb".to_string(), "A".to_string()),
        ];
        let out = with_details(
            two,
            &one_address,
            &[("A".to_string(), 7)],
            &[],
            &[("A".to_string(), false, true)],
        );
        assert_eq!(
            (out.len(), out[0].music, out[0].voice, out[0].battery),
            (1, false, true, Some(7))
        );
    }

    /// Issue 1325: earbuds Windows' own Settings shows as "Paired" were shown as connected: their low energy side stays connected
    /// (it reports the battery) while their sound is not. A device with sound counts as connected when its sound is (music or
    /// voice), as in Windows; one without sound as before.
    #[test]
    fn earbuds_whose_sound_is_not_connected_are_not_connected() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = devices_of(
            names(&["Buds Pro", "Fare"]),
            &names(&["Buds Pro LE", "Fare"]),
        );
        let addresses = vec![
            ("Buds Pro".to_string(), "A".to_string()),
            ("Buds Pro LE".to_string(), "A".to_string()),
            ("Fare".to_string(), "B".to_string()),
        ];
        let out = with_details(
            list.clone(),
            &addresses,
            &[("A".to_string(), 80)],
            &["A".to_string()],
            &[("A".to_string(), false, false)],
        );
        let shown: Vec<(&str, bool)> = out.iter().map(|d| (d.name.as_str(), d.connected)).collect();
        assert_eq!(shown, [("Buds Pro LE", false), ("Fare", true)]);
        // their sound connected: connected
        let out = with_details(
            list,
            &addresses,
            &[],
            &["A".to_string()],
            &[("A".to_string(), true, false)],
        );
        assert!(out[0].connected);
    }

    #[test]
    fn the_paired_devices_are_listed_once_with_the_connected_ones_first() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = devices_of(
            names(&["Klavye", "kulaklık", "Fare", "Hoparlör", "Fare"]),
            &names(&["Fare", "Kumanda"]),
        );
        let shown: Vec<(&str, bool)> = list
            .iter()
            .map(|d| (d.name.as_str(), d.connected))
            .collect();
        assert_eq!(
            shown,
            [
                ("Fare", true),
                ("Kumanda", true),
                ("Hoparlör", false),
                ("Klavye", false),
                ("kulaklık", false)
            ]
        );
        assert!(devices_of(Vec::new(), &[]).is_empty());
    }

    #[test]
    fn a_missing_radio_keeps_the_tile_while_the_adapter_is_there() {
        // issue 2745: Bluetooth on and a keyboard connected and still the tile came and went with the radio listing
        let s = without_radio(true, Some("5.4"));
        assert!(s.available);
        assert_eq!(s.power, Power::Disabled);
        assert_eq!(s.version, Some("5.4"));
        assert!(s.connected.is_empty() && s.devices.is_empty());
        // no adapter at all: no tile
        assert_eq!(without_radio(false, None), BluetoothSnapshot::default());
    }

    /// Issue 3184: the follower that runs all day (HyperIsland) must not read every 3 s for ever.
    #[test]
    fn a_background_follower_looks_often_only_just_after_a_word_from_windows() {
        let s = Duration::from_secs;
        assert_eq!(wait_for(Pace::Panel, s(0)), REFRESH);
        assert_eq!(
            wait_for(Pace::Panel, s(3600)),
            REFRESH,
            "an open panel keeps its pace"
        );
        assert_eq!(wait_for(Pace::Background, s(0)), REFRESH);
        assert_eq!(
            wait_for(Pace::Background, SETTLE - Duration::from_millis(1)),
            REFRESH
        );
        assert_eq!(wait_for(Pace::Background, SETTLE), IDLE);
        assert_eq!(wait_for(Pace::Background, s(3600)), IDLE);
    }

    /// Issue 3228: an adapter that is coming up leaves the radio listing or says "unknown" for a moment; the tile must not follow.
    #[test]
    fn a_reading_with_no_radio_in_it_is_not_believed_at_once_and_not_for_ever() {
        let on = BluetoothSnapshot {
            available: true,
            power: Power::On,
            connected: vec!["Fare".into()],
            ..Default::default()
        };
        let gone = without_radio(true, None);
        let mut held = 0;
        // the radio is missing for a moment: the last good reading stays, for as many readings as it is allowed to
        for _ in 0..HOLD_READS {
            assert_eq!(steady(Some(&on), gone.clone(), true, &mut held), on);
        }
        // it did not come back: what was read is told, and it stays told (no new hold until a real reading has come)
        assert_eq!(steady(Some(&on), gone.clone(), true, &mut held), gone);
        assert_eq!(steady(Some(&on), gone.clone(), true, &mut held), gone);
        // a real reading is told as it is and the hold starts afresh
        let off = BluetoothSnapshot {
            available: true,
            power: Power::Off,
            ..Default::default()
        };
        assert_eq!(steady(Some(&on), off.clone(), false, &mut held), off);
        assert_eq!(held, 0);
        assert_eq!(steady(Some(&off), gone.clone(), true, &mut held), off);
        // nothing told before, or a machine with no adapter: nothing to hold
        let mut fresh = 0;
        assert_eq!(steady(None, gone.clone(), true, &mut fresh), gone);
        assert_eq!(
            fresh, 1,
            "a first reading that saw no radio is asked again after a second, not after the full refresh"
        );
        assert_eq!(
            steady(
                Some(&BluetoothSnapshot::default()),
                BluetoothSnapshot::default(),
                true,
                &mut fresh
            ),
            BluetoothSnapshot::default()
        );
    }

    /// Issue 3228: a connected radio that reads "disabled" for a moment must not turn the tile unavailable.
    #[test]
    fn a_disabled_reading_does_not_take_back_a_radio_that_was_on() {
        let on = BluetoothSnapshot {
            available: true,
            power: Power::On,
            connected: vec!["Fare".into()],
            ..Default::default()
        };
        let off = BluetoothSnapshot {
            available: true,
            power: Power::Off,
            ..Default::default()
        };
        let disabled = BluetoothSnapshot {
            available: true,
            power: Power::Disabled,
            ..Default::default()
        };
        assert!(doubtful(Some(&on), &disabled, false));
        assert!(doubtful(Some(&on), &disabled, true));
        assert!(!doubtful(Some(&off), &disabled, false));
        assert!(!doubtful(None, &disabled, false));
        assert!(!doubtful(Some(&on), &off, false));
    }

    #[test]
    fn a_default_snapshot_is_no_radio_and_nothing_connected() {
        let s = BluetoothSnapshot::default();
        assert!(!s.available && s.connected.is_empty());
        assert_eq!(s.power, Power::Off);
    }
}
