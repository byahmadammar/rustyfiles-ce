//! One app's own sound level: read it, and turn it up or down by the mouse wheel's notches.
//!
//! WHY (issue 21, a user of the dock: "will be good control volume level per app by scrolling over app icon"). Windows keeps a level
//! for every program that plays sound (the "volume mixer"); the dock's icon is the nearest handle on a program there is.
//!
//! WHICH SOUNDS ARE AN APP'S. Windows names a sound session by the PROCESS that plays it, and that is often not the process of the
//! app's window: a browser plays from a helper process, an Electron app from a child. So a session belongs to the nearest process, going
//! up from the one that plays through its parents, that has a window on the dock ([`owner_of`]). "Nearest" matters: a player started
//! from a terminal has its own icon, and its sound is its own, not the terminal's. Three things end the walk with no owner: the shell's
//! process (nearly every program descends from it), this process (apps started from the dock are its children), and a "parent" that was
//! created AFTER its child: process numbers are reused, and such a parent is a newer program that only has the dead parent's number.
//!
//! WHAT IS CHANGED: the session's own level (`ISimpleAudioVolume`), the very value the volume mixer shows; the system's master level
//! is not touched. Every session of the app gets the same new level. Turning up takes the mute off, as the volume keys do.
//!
//! Everything here blocks for a few milliseconds (the audio service is asked across processes): call it off the UI thread. Two calls at
//! once would each read the old level and write the same new one; a lock makes each notch count.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use windows::Win32::Foundation::{CloseHandle, FILETIME, S_OK};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{Interface, PCWSTR};

use crate::dock::winops;
use crate::sysstatus::audio;

/// One notch of the wheel, in hundredths of the full level.
pub const STEP: i32 = 5;
/// How far up the parents a sound's owner is looked for.
const DEPTH: usize = 24;

/// An app's level: 0.0 to 1.0, and whether it is muted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Level {
    pub volume: f32,
    pub muted: bool,
}

impl Level {
    /// The level as the number the volume mixer shows (0 to 100).
    pub fn percent(&self) -> i32 {
        (self.volume.clamp(0.0, 1.0) * 100.0).round() as i32
    }
}

/// The level after `notches` of the wheel (up is positive): to the next multiple of [`STEP`] in that direction, then a step for each
/// further notch, never below 0 or above 100. Turning up takes the mute off; turning down leaves it.
pub fn stepped(now: Level, notches: i32) -> Level {
    if notches == 0 {
        return now;
    }
    let cur = now.percent();
    let grid = if notches > 0 {
        cur.div_euclid(STEP)
    } else {
        (cur + STEP - 1).div_euclid(STEP)
    };
    let next = ((grid + notches) * STEP).clamp(0, 100);
    Level {
        volume: next as f32 / 100.0,
        muted: now.muted && notches < 0,
    }
}

/// One level for an app with several sessions: the loudest of them, and muted only when all are.
pub fn combined(levels: &[Level]) -> Option<Level> {
    let first = *levels.first()?;
    Some(levels.iter().skip(1).fold(first, |a, l| Level {
        volume: a.volume.max(l.volume),
        muted: a.muted && l.muted,
    }))
}

/// The whole notches in what the wheel has turned so far: `turned` (in notches, a part of one for a fine wheel or a touchpad) is added
/// to `rest`, the whole notches are taken out and returned, the part stays for the next event.
pub fn take_notches(rest: &mut f32, turned: f32) -> i32 {
    if !turned.is_finite() {
        return 0;
    }
    *rest += turned;
    let whole = rest.trunc();
    *rest -= whole;
    whole.clamp(-20.0, 20.0) as i32
}

/// The lines a wheel set to "one screen at a time" reports as pages, as the same number of notches: a page is one notch, so that a
/// page-at-a-time wheel moves volume, zoom and the like by one step per detent like any other (the toolkit gives such a wheel
/// pages, not lines).
pub fn notch_lines_of_pages(pages: f32) -> f32 {
    pages * 3.0
}

/// The notches in a wheel event the toolkit reports in lines (it multiplies each notch by the system's "lines per notch").
pub fn notches_of_lines(lines: f32, lines_per_notch: u32) -> f32 {
    // (0 lines and "a page at a time", which Windows writes as the largest number, are no divisor: three, the usual value)
    let per = if (1..=100).contains(&lines_per_notch) {
        lines_per_notch
    } else {
        3
    };
    lines / per as f32
}

/// The process a sound belongs to for the dock: the nearest of `pid` and its parents that has a window on the dock (`has_window`).
/// `None` when the walk reaches one of `stop` (the shell, this process), the system's processes, a parent that is gone, or a parent
/// that was created after its child (`created`: a time that only has to order two processes; 0 when it is not known, which is taken
/// on trust).
pub fn owner_of(
    pid: u32,
    parent_of: &dyn Fn(u32) -> Option<u32>,
    created: &dyn Fn(u32) -> u64,
    has_window: &dyn Fn(u32) -> bool,
    stop: &[u32],
) -> Option<u32> {
    let mut at = pid;
    for _ in 0..DEPTH {
        if at <= 4 || stop.contains(&at) {
            return None;
        }
        if has_window(at) {
            return Some(at);
        }
        let parent = parent_of(at)?;
        if parent == at {
            return None;
        }
        let (mine, theirs) = (created(at), created(parent));
        if mine != 0 && theirs != 0 && theirs > mine {
            return None;
        }
        at = parent;
    }
    None
}

// ---------------------------------------------------------------- the system

/// Every process and its parent, as the system lists them now.
fn parents() -> HashMap<u32, u32> {
    let mut out = HashMap::new();
    // SAFETY: the snapshot handle is used and closed here; `dwSize` is set as the API asks.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snap, &mut e).is_ok();
        while more {
            out.insert(e.th32ProcessID, e.th32ParentProcessID);
            more = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// When a process was created (the system's 100 ns count); 0 when it cannot be asked (a program with more rights, or gone).
pub(crate) fn created_at(pid: u32) -> u64 {
    // SAFETY: the handle is closed here; the four times are plain out values.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return 0;
        };
        let (mut made, mut ended, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let ok = GetProcessTimes(handle, &mut made, &mut ended, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(handle);
        if ok {
            (u64::from(made.dwHighDateTime) << 32) | u64::from(made.dwLowDateTime)
        } else {
            0
        }
    }
}

/// The system's "lines per notch" of the wheel (what the toolkit multiplies a notch by).
pub fn wheel_lines() -> u32 {
    let mut lines = 3u32;
    // SAFETY: the out value is a u32, as this parameter asks.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some(&mut lines as *mut u32 as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    lines
}

/// The processes behind windows (a Store app's frame counts as the app inside it), each once.
fn pids_of(windows: &[isize]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for w in winops::refs(windows) {
        if let Some(pid) = winops::task_owner(w).and_then(|o| o.app_pid())
            && !out.contains(&pid)
        {
            out.push(pid);
        }
    }
    out
}

/// A sound session that is in use: the process that plays it, whether it is the system's own sounds, and the handle on its level.
struct Session {
    pid: u32,
    system: bool,
    volume: ISimpleAudioVolume,
}

/// The output devices that are in use, each with its id (the system's own list: `EnumAudioEndpoints`).
fn endpoints(en: &IMMDeviceEnumerator) -> Vec<(String, IMMDevice)> {
    let mut out = Vec::new();
    // SAFETY: COM calls on interfaces the caller owns; each result is checked.
    unsafe {
        let Ok(devices) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        for d in 0..devices.GetCount().unwrap_or(0) {
            let Ok(dev) = devices.Item(d) else { continue };
            let Some(id) = audio::device_id(&dev) else {
                continue;
            };
            out.push((id, dev));
        }
    }
    out
}

fn enumerator() -> Option<IMMDeviceEnumerator> {
    // SAFETY: the apartment is joined once per thread (a second call only says it already is); the enumerator is the caller's.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()
    }
}

/// The sessions of one output device that are in use; the system's own sounds only when `system` (they are no program's, but the
/// mixer has a row for them, as Windows' own has).
fn device_sessions(dev: &IMMDevice, system: bool) -> Vec<Session> {
    let mut out = Vec::new();
    // SAFETY: COM calls on interfaces this function owns; each result is checked.
    unsafe {
        let Ok(manager) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return out;
        };
        let Ok(list) = manager.GetSessionEnumerator() else {
            return out;
        };
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(control) = list.GetSession(i) else {
                continue;
            };
            if control
                .GetState()
                .is_ok_and(|s| s == AudioSessionStateExpired)
            {
                continue;
            }
            let Ok(two) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let is_system = two.IsSystemSoundsSession() == S_OK;
            if is_system && !system {
                continue;
            }
            let Ok(pid) = two.GetProcessId() else {
                continue;
            };
            let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            out.push(Session {
                pid,
                system: is_system,
                volume,
            });
        }
    }
    out
}

/// Every program's session on every output device that is in use (an app can be sent to a device that is not the default one). The
/// system's own sounds are not a program's.
fn sessions() -> Vec<Session> {
    let Some(en) = enumerator() else {
        return Vec::new();
    };
    endpoints(&en)
        .iter()
        .flat_map(|(_, dev)| device_sessions(dev, false))
        .collect()
}

/// The sessions that are the app's, when its windows are `app_windows` and the windows of everything on the dock are `all_windows`.
fn sessions_of(app_windows: &[isize], all_windows: &[isize]) -> Vec<Session> {
    let app = pids_of(app_windows);
    if app.is_empty() {
        return Vec::new();
    }
    let mut windowed = pids_of(all_windows);
    for p in &app {
        if !windowed.contains(p) {
            windowed.push(*p);
        }
    }
    let all = sessions();
    if all.is_empty() {
        return all;
    }
    let tree = parents();
    let mut stop = vec![unsafe { GetCurrentProcessId() }];
    stop.extend(winops::shell_pid());
    // (an app whose window IS this process's or the shell's has no sessions by this rule: the walk ends at once)
    let owner = |pid: u32| {
        owner_of(
            pid,
            &|p| tree.get(&p).copied(),
            &created_at,
            &|p| windowed.contains(&p),
            &stop,
        )
    };
    all.into_iter()
        .filter(|s| owner(s.pid).is_some_and(|o| app.contains(&o)))
        .collect()
}

/// Every program's sound session as the system lists it now, for a probe: the process that plays, the process the dock would give
/// the sound to (when the windows of everything on the dock are `all_windows`), and its level. Reads only.
pub fn probe(all_windows: &[isize]) -> Vec<(u32, Option<u32>, Option<Level>)> {
    let windowed = pids_of(all_windows);
    let tree = parents();
    let mut stop = vec![unsafe { GetCurrentProcessId() }];
    stop.extend(winops::shell_pid());
    sessions()
        .iter()
        .map(|s| {
            (
                s.pid,
                owner_of(
                    s.pid,
                    &|p| tree.get(&p).copied(),
                    &created_at,
                    &|p| windowed.contains(&p),
                    &stop,
                ),
                level_of(s),
            )
        })
        .collect()
}

fn level_of(s: &Session) -> Option<Level> {
    // SAFETY: plain getters of an interface this module holds.
    unsafe {
        Some(Level {
            volume: s.volume.GetMasterVolume().ok()?,
            muted: s.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false),
        })
    }
}

/// One change at a time (see the module's note).
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// How many sessions the app has now and their level; `(0, None)` when it plays through none. Reads only.
pub fn read(app_windows: &[isize], all_windows: &[isize]) -> (usize, Option<Level>) {
    let mine = sessions_of(app_windows, all_windows);
    let levels: Vec<Level> = mine.iter().filter_map(level_of).collect();
    (mine.len(), combined(&levels))
}

/// Turns the app's level by `notches` of the wheel and returns the level it has now; `None` when the app has no sound session (it
/// has played nothing yet): then nothing is changed.
pub fn nudge(app_windows: &[isize], all_windows: &[isize], notches: i32) -> Option<Level> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mine = sessions_of(app_windows, all_windows);
    let levels: Vec<Level> = mine.iter().filter_map(level_of).collect();
    let now = combined(&levels)?;
    let next = stepped(now, notches);
    for s in &mine {
        // SAFETY: plain setters; a session that ended meanwhile refuses, which changes nothing.
        unsafe {
            let _ = s.volume.SetMasterVolume(next.volume, std::ptr::null());
            // (turning up takes the mute off every session; turning down touches no session's mute)
            if notches > 0 {
                let _ = s.volume.SetMute(false, std::ptr::null());
            }
        }
    }
    Some(next)
}

// ------------------------------------------------------------------ the mixer: every output device, and the programs that play on it
//
// EarTrumpet's flyout, which a user wanted in the dock's own sound button so that he could do without it: a section for every output
// device that is in use (an app can be sent to a device that is not the default one, and then its slider on the default device's
// list is no slider at all), with the device's own master level, and under it the programs that play THERE. So a row is a program ON
// A DEVICE: the same program on two devices is two rows, each with the level of its sessions on that device.

/// One program in the mixer, on the device of its section.
#[derive(Clone, Debug, PartialEq)]
pub struct MixerApp {
    /// The program's name (its file's, without ".exe"; empty for the system's own sounds): with the device, what its row is found by
    /// again.
    pub name: String,
    /// The program's file and, for a packaged app, its package's id (its program lies under `WindowsApps`, which the shell reads no
    /// icon from): what the row's icon is drawn from. Neither for the system's own sounds.
    pub exe: Option<PathBuf>,
    pub package: Option<String>,
    /// The system's own sounds (Windows' "System sounds" row), no program's.
    pub system: bool,
    pub level: Level,
}

/// One output device in the mixer: its section's head and master level, and the programs that play on it.
#[derive(Clone, Debug, PartialEq)]
pub struct MixerDevice {
    pub id: String,
    pub name: String,
    /// The one Windows plays to now.
    pub default: bool,
    /// The device's own level (`IAudioEndpointVolume`), the one Windows' sound panel shows for it.
    pub level: Level,
    pub apps: Vec<MixerApp>,
}

/// A program's name in the mixer, from the file of the process that plays ("C:\...\chrome.exe": "chrome"); a process whose file
/// cannot be asked (a protected one) is named by its number.
pub fn mixer_name(exe: Option<&std::path::Path>, pid: u32) -> String {
    exe.and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("#{pid}"))
}

/// The mixer's rows from the sessions as they were read, each with the id of the device it plays on: a program once per device,
/// however many processes and sessions it plays through there (a browser plays from helper processes that carry its file's name),
/// with the level `combined` gives them and the first file and package one of them had; by name, so the system's own sounds (no
/// name) lead.
pub fn mixer_rows(sessions: Vec<(String, MixerApp)>) -> Vec<(String, MixerApp)> {
    let mut rows: Vec<(String, MixerApp, Vec<Level>)> = Vec::new();
    for (device, app) in sessions {
        match rows
            .iter_mut()
            .find(|(d, a, _)| *d == device && a.name == app.name && a.system == app.system)
        {
            Some((_, have, levels)) => {
                levels.push(app.level);
                if have.exe.is_none() {
                    have.exe = app.exe;
                }
                if have.package.is_none() {
                    have.package = app.package;
                }
            }
            None => {
                let level = app.level;
                rows.push((device, app, vec![level]));
            }
        }
    }
    let mut out: Vec<(String, MixerApp)> = rows
        .into_iter()
        .filter_map(|(device, mut app, levels)| {
            app.level = combined(&levels)?;
            Some((device, app))
        })
        .collect();
    out.sort_by_key(|(_, a)| (!a.system, a.name.to_lowercase()));
    out
}

/// The mixer's sections: the default device and every other device a program plays on, each with its rows, the default device first
/// and the others by name. Another device with nothing but the system's own sounds (a monitor's speakers Windows keeps ready) is left
/// out, as is a row of a device that is not in the list (it went while it was read).
pub fn mixer_devices(
    mut devices: Vec<MixerDevice>,
    rows: Vec<(String, MixerApp)>,
) -> Vec<MixerDevice> {
    for (device, app) in rows {
        if let Some(d) = devices.iter_mut().find(|d| d.id == device) {
            d.apps.push(app);
        }
    }
    devices.retain(|d| d.default || d.apps.iter().any(|a| !a.system));
    devices.sort_by_key(|d| (!d.default, d.name.to_lowercase()));
    devices
}

/// A session's name in the mixer: its program's, or none for the system's own sounds.
fn session_name(s: &Session) -> String {
    if s.system {
        String::new()
    } else {
        mixer_name(crate::tasklist::process_exe_path(s.pid).as_deref(), s.pid)
    }
}

/// A device's own level, as Windows' sound panel shows it.
fn device_level(dev: &IMMDevice) -> Option<Level> {
    // SAFETY: plain getters of an interface activated here.
    unsafe {
        let ep = dev
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .ok()?;
        Some(Level {
            volume: ep.GetMasterVolumeLevelScalar().ok()?,
            muted: ep.GetMute().map(|b| b.as_bool()).unwrap_or(false),
        })
    }
}

/// Every output device that is in use, with the programs that play on it now (and the system's own sounds). Reads only; blocks a
/// few ms per device.
pub fn mixer() -> Vec<MixerDevice> {
    let Some(en) = enumerator() else {
        return Vec::new();
    };
    // SAFETY: a plain getter; a PC with no output has no default one.
    let default = unsafe {
        en.GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()
            .and_then(|d| audio::device_id(&d))
    };
    let mut devices = Vec::new();
    let mut sessions = Vec::new();
    for (id, dev) in endpoints(&en) {
        let Some(level) = device_level(&dev) else {
            continue;
        };
        // SAFETY: a plain getter of the device's properties.
        let name = unsafe { audio::friendly_name(&dev) }.unwrap_or_else(|| id.clone());
        for s in device_sessions(&dev, true) {
            let Some(level) = level_of(&s) else { continue };
            let (exe, package) = if s.system {
                (None, None)
            } else {
                (
                    crate::tasklist::process_exe_path(s.pid),
                    crate::dock::identity::process_aumid(s.pid),
                )
            };
            let name = if s.system {
                String::new()
            } else {
                mixer_name(exe.as_deref(), s.pid)
            };
            sessions.push((
                id.clone(),
                MixerApp {
                    name,
                    exe,
                    package,
                    system: s.system,
                    level,
                },
            ));
        }
        devices.push(MixerDevice {
            default: default.as_deref() == Some(id.as_str()),
            id,
            name,
            level,
            apps: Vec::new(),
        });
    }
    mixer_devices(devices, mixer_rows(sessions))
}

/// What a level in the mixer is asked for: a program's sessions on a device, or the device's own master level.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Target {
    App { device: String, name: String },
    Device(String),
}

/// The device of that id, when it is still there.
fn device_by_id(en: &IMMDeviceEnumerator, id: &str) -> Option<IMMDevice> {
    let w = crate::wide::wide(id);
    // SAFETY: `w` is a NUL-ended id that outlives the call.
    unsafe { en.GetDevice(PCWSTR(w.as_ptr())).ok() }
}

fn apply_mixer_level(target: &Target, volume: f32) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let volume = volume.clamp(0.0, 1.0);
    let Some(en) = enumerator() else { return };
    match target {
        Target::App { device, name } => {
            let Some(dev) = device_by_id(&en, device) else {
                return;
            };
            for s in device_sessions(&dev, true)
                .iter()
                .filter(|s| session_name(s) == *name)
            {
                // SAFETY: plain setters; a session that ended meanwhile refuses, which changes nothing.
                unsafe {
                    let _ = s.volume.SetMasterVolume(volume, std::ptr::null());
                    // (a level above nothing takes the mute off, as turning the wheel up does)
                    if volume > 0.0 {
                        let _ = s.volume.SetMute(false, std::ptr::null());
                    }
                }
            }
        }
        // (the device's master level, as `sysstatus::audio` sets the default device's: the scalar Windows' own slider shows. The
        // write carries no context of ours: when the device is the default one, the sound thread hears of it and the island follows)
        Target::Device(id) => {
            let Some(dev) = device_by_id(&en, id) else {
                return;
            };
            // SAFETY: plain setters of an interface activated here.
            unsafe {
                let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else {
                    return;
                };
                let _ = ep.SetMasterVolumeLevelScalar(volume, std::ptr::null());
                if volume > 0.0 {
                    let _ = ep.SetMute(false, std::ptr::null());
                }
            }
        }
    }
}

/// Sends a level to the mixer's thread, which applies the NEWEST level asked for each target (a drag asks for one at every pixel).
fn queue_level(target: Target, volume: f32) {
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<(Target, f32)>> =
        std::sync::OnceLock::new();
    let tx = QUEUE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(Target, f32)>();
        let spawned = std::thread::Builder::new()
            .name("rf-mixer".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    let mut latest: HashMap<Target, f32> = HashMap::from([first]);
                    while let Ok((target, v)) = rx.try_recv() {
                        latest.insert(target, v);
                    }
                    for (target, v) in latest {
                        apply_mixer_level(&target, v);
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("mixer: the thread did not start: {e}");
        }
        tx
    });
    let _ = tx.send((target, volume));
}

/// The user dragged a program's slider in the mixer: every session of that program on that device (`MixerDevice::id`) gets the
/// level; its sessions on another device keep theirs. Returns at once (see `queue_level`).
pub fn set_mixer_level(device: &str, name: &str, volume: f32) {
    queue_level(
        Target::App {
            device: device.to_string(),
            name: name.to_string(),
        },
        volume,
    );
}

/// The user dragged a device's own slider in the mixer: its master level, whether or not it is the default device. Returns at once.
pub fn set_device_level(device: &str, volume: f32) {
    queue_level(Target::Device(device.to_string()), volume);
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_page_at_a_time_wheel_is_one_notch_per_detent() {
        // (Windows writes "one screen at a time" as the largest number of lines per notch: three, the usual value, is taken)
        assert_eq!(
            super::notches_of_lines(super::notch_lines_of_pages(1.0), u32::MAX),
            1.0
        );
        assert_eq!(
            super::notches_of_lines(super::notch_lines_of_pages(-2.0), u32::MAX),
            -2.0
        );
        assert_eq!(
            super::notches_of_lines(super::notch_lines_of_pages(0.25), 3),
            0.25
        );
    }

    use super::*;

    #[test]
    fn the_mixer_names_a_program_by_its_file_and_lists_it_once() {
        use std::path::Path;
        assert_eq!(
            mixer_name(
                Some(Path::new(
                    r"C:\Program Files\Google\Chrome\Application\chrome.exe"
                )),
                7
            ),
            "chrome"
        );
        assert_eq!(
            mixer_name(Some(Path::new(r"D:\Oyun\Forza Horizon.exe")), 7),
            "Forza Horizon"
        );
        assert_eq!(mixer_name(None, 4812), "#4812");
        let rows = mixer_rows(vec![
            on("hp", "Spotify", 80, false),
            on("hp", "chrome", 40, false),
            on("hp", "chrome", 40, false),
            on("hp", "discord", 100, true),
        ]);
        assert_eq!(
            shown(&rows),
            [
                ("hp", "chrome", 40, false),
                ("hp", "discord", 100, true),
                ("hp", "Spotify", 80, false)
            ]
        );
        assert!(mixer_rows(Vec::new()).is_empty());
    }

    /// A session as it is read: the device it plays on, the program and its level.
    fn on(device: &str, name: &str, percent: i32, muted: bool) -> (String, MixerApp) {
        (
            device.into(),
            MixerApp {
                name: name.into(),
                exe: None,
                package: None,
                system: false,
                level: Level {
                    volume: percent as f32 / 100.0,
                    muted,
                },
            },
        )
    }

    fn shown(rows: &[(String, MixerApp)]) -> Vec<(&str, &str, i32, bool)> {
        rows.iter()
            .map(|(d, a)| {
                (
                    d.as_str(),
                    a.name.as_str(),
                    a.level.percent(),
                    a.level.muted,
                )
            })
            .collect()
    }

    #[test]
    fn a_program_on_two_devices_is_two_rows_each_with_its_own_level() {
        let rows = mixer_rows(vec![
            on("hp", "chrome", 40, false),
            on("kulaklik", "chrome", 90, false),
            on("hp", "chrome", 60, true),
        ]);
        assert_eq!(
            shown(&rows),
            [
                ("hp", "chrome", 60, false),
                ("kulaklik", "chrome", 90, false)
            ]
        );
        // the row keeps the file and the package the first of its sessions that had them gave
        let mut later = on("hp", "Spotify", 50, false);
        later.1.exe = Some(PathBuf::from(
            r"C:\Program Files\WindowsApps\Spotify\Spotify.exe",
        ));
        later.1.package = Some("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify".into());
        let rows = mixer_rows(vec![on("hp", "Spotify", 30, false), later]);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].1.exe.is_some() && rows[0].1.package.is_some());
        // the system's own sounds (no name, no file) lead their device's programs
        let mut system = on("hp", "", 70, false);
        system.1.system = true;
        let rows = mixer_rows(vec![on("hp", "Audacity", 50, false), system]);
        assert!(rows[0].1.system && rows[1].1.name == "Audacity");
    }

    #[test]
    fn the_default_device_leads_the_mixer_and_the_others_follow_by_name() {
        let dev = |id: &str, name: &str, default: bool| MixerDevice {
            id: id.into(),
            name: name.into(),
            default,
            level: Level {
                volume: 0.5,
                muted: false,
            },
            apps: Vec::new(),
        };
        let devices = vec![
            dev("tv", "LG TV (NVIDIA High Definition Audio)", false),
            dev("hp", "Hoparlör (Realtek)", true),
            dev("bt", "AirPods", false),
            dev("mon", "GO27Q24 (AMD High Definition Audio)", false),
        ];
        let mut system = on("mon", "", 90, false);
        system.1.system = true;
        let rows = mixer_rows(vec![
            on("hp", "chrome", 40, false),
            on("bt", "Spotify", 80, false),
            on("bt", "chrome", 20, false),
            on("gone", "vlc", 100, false),
            system,
        ]);
        let out = mixer_devices(devices, rows);
        let ids: Vec<&str> = out.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            ["hp", "bt"],
            "another device with no program on it, or only the system's sounds, is left out"
        );
        let apps = |i: usize| {
            out[i]
                .apps
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(apps(0), ["chrome"]);
        assert_eq!(
            apps(1),
            ["chrome", "Spotify"],
            "a device's programs by name, as before"
        );
        let quiet = mixer_devices(vec![dev("hp", "Hoparlör (Realtek)", true)], Vec::new());
        assert_eq!(
            quiet.len(),
            1,
            "the default device keeps its section and its own slider with nothing playing"
        );
        assert!(
            out.iter().all(|d| d.apps.iter().all(|a| a.name != "vlc")),
            "a device that went while it was read takes its rows with it"
        );
        assert!(mixer_devices(Vec::new(), Vec::new()).is_empty());
    }

    /// On the PC it is run on, by hand: how many devices and programs the mixer has now (not which). Reads only.
    #[test]
    #[ignore = "reads the sound sessions of the PC it runs on; run by hand"]
    fn what_this_pc_plays() {
        let m = mixer();
        println!(
            "devices in the mixer: {}, default among them: {}, programs: {}",
            m.len(),
            m.iter().any(|d| d.default),
            m.iter().map(|d| d.apps.len()).sum::<usize>()
        );
    }

    fn at(percent: i32) -> Level {
        Level {
            volume: percent as f32 / 100.0,
            muted: false,
        }
    }

    #[test]
    fn a_notch_goes_to_the_next_multiple_of_the_step() {
        assert_eq!(stepped(at(50), 1).percent(), 55);
        assert_eq!(stepped(at(50), -1).percent(), 45);
        // from between two steps: to the next one in that direction, not a whole step further
        assert_eq!(stepped(at(63), 1).percent(), 65);
        assert_eq!(stepped(at(63), -1).percent(), 60);
        assert_eq!(stepped(at(63), 3).percent(), 75);
        assert_eq!(stepped(at(63), -2).percent(), 55);
        // the ends
        assert_eq!(stepped(at(98), 1).percent(), 100);
        assert_eq!(stepped(at(100), 4).percent(), 100);
        assert_eq!(stepped(at(3), -1).percent(), 0);
        assert_eq!(stepped(at(0), -5).percent(), 0);
        assert_eq!(stepped(at(0), 1).percent(), 5);
        // nothing turned: as it was, to the last digit
        assert_eq!(
            stepped(
                Level {
                    volume: 0.634,
                    muted: true
                },
                0
            ),
            Level {
                volume: 0.634,
                muted: true
            }
        );
        // a level out of range is read as the nearest end
        assert_eq!(
            stepped(
                Level {
                    volume: 1.7,
                    muted: false
                },
                -1
            )
            .percent(),
            95
        );
    }

    #[test]
    fn turning_up_takes_the_mute_off_and_turning_down_leaves_it() {
        let muted = Level {
            volume: 0.4,
            muted: true,
        };
        assert_eq!(
            stepped(muted, 1),
            Level {
                volume: 0.45,
                muted: false
            }
        );
        assert_eq!(
            stepped(muted, -1),
            Level {
                volume: 0.35,
                muted: true
            }
        );
        assert!(!stepped(at(40), -1).muted && !stepped(at(40), 1).muted);
    }

    #[test]
    fn several_sessions_read_as_the_loudest_and_are_muted_only_together() {
        assert_eq!(combined(&[]), None);
        assert_eq!(combined(&[at(30)]), Some(at(30)));
        assert_eq!(combined(&[at(30), at(80), at(10)]), Some(at(80)));
        let m = |p: i32| Level {
            volume: p as f32 / 100.0,
            muted: true,
        };
        assert_eq!(
            combined(&[m(30), at(20)]),
            Some(at(30)),
            "one of them still sounds"
        );
        assert_eq!(combined(&[m(30), m(60)]), Some(m(60)));
    }

    #[test]
    fn the_wheel_gives_whole_notches_and_keeps_the_rest() {
        let mut rest = 0.0;
        assert_eq!(take_notches(&mut rest, 1.0), 1);
        assert_eq!(take_notches(&mut rest, -2.0), -2);
        // a fine wheel: four quarter turns are one notch
        assert_eq!(
            (
                take_notches(&mut rest, 0.25),
                take_notches(&mut rest, 0.25),
                take_notches(&mut rest, 0.25)
            ),
            (0, 0, 0)
        );
        assert_eq!(take_notches(&mut rest, 0.25), 1);
        assert!(rest.abs() < 1e-6);
        // back and forth cancels
        assert_eq!(
            (take_notches(&mut rest, 0.6), take_notches(&mut rest, -0.6)),
            (0, 0)
        );
        assert_eq!(take_notches(&mut rest, f32::NAN), 0);
        assert_eq!(
            take_notches(&mut rest, 500.0),
            20,
            "one event never turns the level through more than its range"
        );
        // the toolkit's lines: three to a notch by default, whatever the system says
        assert_eq!(notches_of_lines(3.0, 3), 1.0);
        assert_eq!(notches_of_lines(-6.0, 3), -2.0);
        assert_eq!(notches_of_lines(5.0, 5), 1.0);
        assert_eq!(notches_of_lines(3.0, 0), 1.0);
        assert_eq!(notches_of_lines(3.0, u32::MAX), 1.0, "a page at a time");
    }

    /// A small world: pid -> (parent, created).
    fn owner(pid: u32, world: &[(u32, u32, u64)], windows: &[u32], stop: &[u32]) -> Option<u32> {
        let parent = |p: u32| world.iter().find(|w| w.0 == p).map(|w| w.1);
        let created = |p: u32| world.iter().find(|w| w.0 == p).map_or(0, |w| w.2);
        owner_of(pid, &parent, &created, &|p| windows.contains(&p), stop)
    }

    #[test]
    fn a_sound_belongs_to_the_nearest_process_with_a_window() {
        // shell 100 -> browser 200 (window) -> audio helper 210;  shell -> terminal 300 (window) -> shell 310 -> player 320 (window) -> helper 330
        let world = [
            (100, 4, 10),
            (200, 100, 20),
            (210, 200, 30),
            (300, 100, 40),
            (310, 300, 50),
            (320, 310, 60),
            (330, 320, 70),
            (400, 100, 80),
        ];
        let (windows, stop) = ([200, 300, 320], [100, 999]);
        assert_eq!(
            owner(200, &world, &windows, &stop),
            Some(200),
            "the app's own process"
        );
        assert_eq!(owner(210, &world, &windows, &stop), Some(200), "its helper");
        assert_eq!(owner(310, &world, &windows, &stop), Some(300));
        assert_eq!(
            owner(320, &world, &windows, &stop),
            Some(320),
            "a player started from a terminal is its own, not the terminal's"
        );
        assert_eq!(owner(330, &world, &windows, &stop), Some(320));
        // a program without a window, started by the shell: nobody's (the shell is not an owner, though everything descends from it)
        assert_eq!(owner(400, &world, &windows, &stop), None);
        assert_eq!(
            owner(100, &world, &[100], &stop),
            None,
            "the shell itself is never an owner"
        );
        // the system's processes, a process that is not listed, a parent that is gone
        assert_eq!(owner(0, &world, &windows, &stop), None);
        assert_eq!(owner(4, &world, &windows, &stop), None);
        assert_eq!(owner(5000, &world, &windows, &stop), None);
        assert_eq!(
            owner(600, &[(600, 601, 5)], &[601], &stop),
            Some(601),
            "a parent the list no longer has is still asked for its window"
        );
        assert_eq!(owner(600, &[(600, 601, 5)], &[], &stop), None);
    }

    #[test]
    fn a_parent_number_that_a_newer_process_took_is_not_a_parent() {
        // helper 210 was started by a process 200 that ended; a new program got the number 200 later and has a window
        let world = [(200, 100, 90), (210, 200, 30)];
        assert_eq!(owner(210, &world, &[200], &[100]), None);
        // the true parent is older
        let world = [(200, 100, 20), (210, 200, 30)];
        assert_eq!(owner(210, &world, &[200], &[100]), Some(200));
        // a time that is not known is taken on trust (a program with more rights cannot be asked)
        let world = [(200, 100, 0), (210, 200, 30)];
        assert_eq!(owner(210, &world, &[200], &[100]), Some(200));
        // a list that goes round in a circle ends
        let world = [(700, 701, 1), (701, 700, 1)];
        assert_eq!(owner(700, &world, &[], &[]), None);
        assert_eq!(owner(800, &[(800, 800, 1)], &[], &[]), None);
    }

    /// On the PC the tests run on: reading never fails, an app without windows has no sound, and nothing is changed for it.
    #[test]
    fn an_app_without_windows_has_no_sound_and_nothing_is_changed() {
        assert_eq!(read(&[], &[]), (0, None));
        assert_eq!(read(&[0x7FFF_FFF1], &[0x7FFF_FFF1]), (0, None));
        assert_eq!(nudge(&[], &[], 3), None);
        assert_eq!(nudge(&[0x7FFF_FFF1], &[], -3), None);
        assert!(
            (1..=100).contains(&wheel_lines()) || wheel_lines() == u32::MAX || wheel_lines() == 0
        );
        // (the tree and the times are read without failing; this process has a parent and a time)
        let me = std::process::id();
        assert!(parents().contains_key(&me));
        assert_ne!(created_at(me), 0);
    }
}
