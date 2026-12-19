//! The process side: start and watch the host, start Explorer, find out whether Explorer's desktop is up.
//! `spawn_host` (a child that is a small windowless program) and the waits are meant to be exercised
//! by a test; `start_explorer` with no replacement program starts the real `explorer.exe` and is NOT RUN
//! by the author of this crate.

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetShellWindow, GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible,
    SW_HIDE, ShowWindowAsync,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::wide;
use crate::machine::Millis;
use crate::sys::{HostLaunch, PidWait, Processes, Wait};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct RealProcesses {
    child: Option<Child>,
    ready: Option<isize>,
    ready_seen: bool,
    /// `--test-shell --test-explorer <exe>`: this program stands in for Explorer, and "Explorer is up" means it is running.
    explorer_stand_in: Option<PathBuf>,
    /// The explorer.exe (or stand-in) this process started. Kept so that a second `start_explorer` does not start another
    /// one while the first is still coming up: Explorer that is slow to show its desktop would answer a second start by
    /// opening a stray folder window.
    explorer_child: Option<Child>,
    explorer_starts: u32,
    /// A host this process did not start (see `Processes::adopt_host`).
    adopted: Option<(u32, PathBuf)>,
    /// Hide the console of children (tests spawn console programs).
    no_window: bool,
}

impl RealProcesses {
    pub fn new(explorer_stand_in: Option<PathBuf>) -> RealProcesses {
        RealProcesses {
            child: None,
            ready: None,
            ready_seen: false,
            explorer_stand_in,
            explorer_child: None,
            explorer_starts: 0,
            adopted: None,
            no_window: false,
        }
    }

    /// How many times `start_explorer` really started a program (for tests).
    pub fn explorer_starts(&self) -> u32 {
        self.explorer_starts
    }

    /// For tests: children get `CREATE_NO_WINDOW`.
    pub fn without_windows(mut self) -> RealProcesses {
        self.no_window = true;
        self
    }

    fn close_ready(&mut self) {
        if let Some(h) = self.ready.take() {
            // SAFETY: created in `spawn_host`, closed once.
            unsafe {
                let _ = CloseHandle(HANDLE(h as *mut _));
            }
        }
    }
}

fn sleep_ms(ms: Millis) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn explorer_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("explorer.exe")
}

/// The full path of the executable behind an open process handle (it needs the query right).
fn image_path_of(h: HANDLE) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` units; `h` is open for the call.
    unsafe {
        QueryFullProcessImageNameW(h, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut len)
    }
    .ok()?;
    Some(PathBuf::from(String::from_utf16_lossy(
        &buf[..len as usize],
    )))
}

/// The file name of the executable behind a process id.
fn image_name(pid: u32) -> Option<String> {
    // SAFETY: opens a query-only handle, reads the name, closes the handle.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let path = image_path_of(h);
        let _ = CloseHandle(h);
        path?.file_name().map(|n| n.to_string_lossy().into_owned())
    }
}

/// Do two paths name the same file? Case does not matter on Windows; a path that cannot be resolved (the file moved)
/// is compared as written.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x.as_os_str().eq_ignore_ascii_case(y.as_os_str()),
        _ => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
    }
}

/// Ends the process `pid` if, and only if, it runs `image`. True when it was ended.
fn end_process_running(pid: u32, image: &Path) -> bool {
    // SAFETY: the handle is opened, used and closed here.
    unsafe {
        let Ok(h) = OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        ) else {
            return false;
        };
        let ours = image_path_of(h).is_some_and(|p| same_file(&p, image));
        if ours {
            let _ = TerminateProcess(h, 1);
            // Short, bounded: the next step (Explorer) must not start while the host's window is still on the screen.
            WaitForSingleObject(h, 3_000);
        }
        let _ = CloseHandle(h);
        ours
    }
}

/// The file name of the program that owns `GetShellWindow()`, visible or not; `None` when there is no shell window.
fn shell_window_program() -> Option<String> {
    // SAFETY: plain queries.
    unsafe {
        let hwnd = GetShellWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (pid != 0).then(|| image_name(pid)).flatten()
    }
}

/// Where Explorer, and ShellAppRuntime with it, notes that this session's start-up programs have run (a volatile key).
pub fn startup_marker_path(session: u32) -> String {
    format!(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\SessionInfo\{session}\RunStuffHasBeenRun"
    )
}

/// Marks this session's start-up programs as run, before [`start_shell_app_runtime`]. True when the key is there.
///
/// WHY: ShellAppRuntime, started for the Store apps, also runs the Run keys of the session when this mark is missing, as Explorer
/// does, and it does not read Task Manager's Startup apps switches (`StartupApproved`): programs switched off there started at
/// every sign-in in shell mode (Discord, 2026-12-13; on the user's PC two disabled HKLM Run entries came up with
/// ShellAppRuntime as their parent). The host's own start-up run (`rf_win::startup`) starts them, the switches honoured. The key
/// is volatile: it goes with the session, as Explorer's own does.
pub fn mark_startup_run() -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_VOLATILE, RegCloseKey, RegCreateKeyExW,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0u32;
    // SAFETY: plain queries and a key handle closed below.
    unsafe {
        if ProcessIdToSessionId(std::process::id(), &mut session).is_err() {
            return false;
        }
        let path = wide(&startup_marker_path(session));
        let mut key = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
        .is_err()
        {
            return false;
        }
        let _ = RegCloseKey(key);
    }
    true
}

/// Starts Windows' `ShellAppRuntime.exe`, the host Store apps need to finish starting, which Explorer starts at sign-in.
///
/// WHY (issue 771): with rustyfiles as the shell, Settings, the Store and Calculator came up as white splash screens (TWinUI
/// `0x80040900`): their process starts in its AppContainer, but the activation is finished by the shell side that ShellAppRuntime
/// provides. It must come BEFORE the host: started after it, the frames stayed on the splash screen. `Ok(false)`: not needed
/// (Explorer or ShellAppRuntime already own the shell window) or not there (Windows 10, older builds). It waits at most 5 s for
/// the shell window, so a broken component never holds the sign-in up.
pub fn start_shell_app_runtime() -> Result<bool, String> {
    if shell_window_program().is_some_and(|n| {
        n.eq_ignore_ascii_case("explorer.exe") || n.eq_ignore_ascii_case("ShellAppRuntime.exe")
    }) {
        return Ok(false);
    }
    let root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let path = root.join("System32").join("ShellAppRuntime.exe");
    if !path.is_file() {
        return Ok(false);
    }
    Command::new(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if shell_window_program().is_some_and(|n| n.eq_ignore_ascii_case("ShellAppRuntime.exe")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(true)
}

/// The colour of the session's bare desktop, for this session only: the wallpaper's colour the shell kept (`desktop-colour.txt` in
/// `dir`, see rf-win's `desktop_colour`), else black. True when Windows took it.
///
/// WHY (the user's PC, 2026-12-11): at sign-in the screen flashed pink twice before rustyfiles' desktop came up. Whatever shows
/// before it is painted with Control Panel's solid "Background" colour: Windows' bare desktop, and ShellAppRuntime's desktop window
/// in the moment before it is hidden. That colour was 195 0 82 on that PC, a value Explorer covers with the wallpaper at once, so
/// the user had never seen it. `SetSysColors` changes the colour for the running session only and writes nothing to the registry
/// (Windows reads the user's own value again at the next sign-in). Called before anything else starts.
pub fn darken_desktop_colour(dir: &Path) -> bool {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{COLOR_BACKGROUND, SetSysColors};
    let kept = std::fs::read_to_string(dir.join("desktop-colour.txt"))
        .ok()
        .and_then(|s| {
            let v: Vec<u32> = s
                .split_whitespace()
                .filter_map(|p| p.parse::<u8>().ok().map(u32::from))
                .collect();
            (v.len() == 3).then(|| v[0] | v[1] << 8 | v[2] << 16)
        });
    let index = [COLOR_BACKGROUND.0];
    let colour = [COLORREF(kept.unwrap_or(0))];
    // SAFETY: one element in each array, as the count says.
    unsafe { SetSysColors(1, index.as_ptr(), colour.as_ptr()) }.is_ok()
}

/// Hides the desktop window (`Progman`) of the `ShellAppRuntime.exe` that owns the shell window, if it is shown. True when it hid it.
///
/// WHY (the user's PC, 2026-12-11): that window covers every monitor and draws no wallpaper, only Control Panel's solid "Background"
/// colour (195 0 82 there): the screen was that pink from the sign-in until the host's desktop windows were up, and the pixel row the
/// desktop windows leave out stayed pink along every bottom edge. Hidden, the bare background is under them (dark grey). Store apps
/// still finish starting (tried live: Calculator opened anew and Settings came up with the window hidden); the window keeps being the
/// shell window, so nothing that asks `GetShellWindow()` changes. Only a VISIBLE window of ShellAppRuntime's is touched, never
/// Explorer's; `ShowWindowAsync` so a busy ShellAppRuntime cannot hold the guard.
pub fn hide_shell_app_runtime_desktop() -> bool {
    // SAFETY: plain queries, and an asynchronous hide of that one window.
    unsafe {
        let hwnd = GetShellWindow();
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0
            || !image_name(pid).is_some_and(|n| n.eq_ignore_ascii_case("ShellAppRuntime.exe"))
        {
            return false;
        }
        ShowWindowAsync(hwnd, SW_HIDE).as_bool()
    }
}

/// Ends the `ShellAppRuntime.exe` that owns the shell window, if one does. Explorer does not take the desktop over while it runs:
/// a fall-back to Explorer then started a process that ended at once, and the session stayed on a black desktop (issue 812: the
/// guard had started ShellAppRuntime at sign-in, and the host could not start). Explorer starts its own one. Returns whether one
/// was ended.
pub fn end_shell_app_runtime() -> bool {
    // SAFETY: the shell window's process is looked up, opened for ending only, ended and the handle closed.
    unsafe {
        let hwnd = GetShellWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0
            || !image_name(pid).is_some_and(|n| n.eq_ignore_ascii_case("ShellAppRuntime.exe"))
        {
            return false;
        }
        let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let ended = TerminateProcess(h, 1).is_ok();
        if ended {
            // (the shell window goes with the process: Explorer started right after must not find it still there)
            let _ = WaitForSingleObject(h, 2000);
        }
        let _ = CloseHandle(h);
        ended
    }
}

/// Is `GetShellWindow()` a visible window of explorer.exe?
fn explorer_owns_shell_window() -> bool {
    // SAFETY: plain queries.
    unsafe {
        let hwnd = GetShellWindow();
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid != 0 && image_name(pid).is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"))
    }
}

struct HungSearch {
    pid: u32,
    hung: bool,
}

unsafe extern "system" fn hung_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the address of the `HungSearch` on the caller's stack, alive during EnumWindows.
    let s = unsafe { &mut *(lparam.0 as *mut HungSearch) };
    let mut pid = 0u32;
    // SAFETY: plain queries.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == s.pid && IsWindowVisible(hwnd).as_bool() && IsHungAppWindow(hwnd).as_bool() {
            s.hung = true;
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// Waits on up to three handles and returns the index that fired (`None`: timeout or failure).
fn wait_handles(handles: &[HANDLE], timeout_ms: Option<Millis>) -> Option<usize> {
    if handles.is_empty() {
        sleep_ms(timeout_ms.unwrap_or(1_000).min(60_000));
        return None;
    }
    let ms = timeout_ms
        .map(|m| m.min(u64::from(u32::MAX - 1)) as u32)
        .unwrap_or(INFINITE);
    // SAFETY: the handles are open for the call.
    let r = unsafe { WaitForMultipleObjects(handles, false, ms) };
    if r == WAIT_TIMEOUT {
        return None;
    }
    if r == WAIT_FAILED {
        // Do not spin if a handle went bad.
        sleep_ms(100);
        return None;
    }
    let idx = r.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
    (idx < handles.len()).then_some(idx)
}

impl Processes for RealProcesses {
    fn spawn_host(&mut self, launch: &HostLaunch) -> Result<u32, String> {
        self.close_ready();
        self.ready_seen = false;
        let name = wide(&launch.ready_event);
        // SAFETY: `name` is NUL-terminated. Manual reset, not signalled; the host opens it by name from the environment.
        let ev = unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) }
            .map_err(|e| format!("the ready event: {e}"))?;
        self.ready = Some(ev.0 as isize);
        let mut cmd = Command::new(&launch.exe);
        cmd.args(&launch.args)
            .env("RUSTYFILES_SHELL_READY_EVENT", &launch.ready_event)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if self.no_window {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn().map_err(|e| {
            format!(
                "{}: {e}",
                launch
                    .exe
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            )
        })?;
        let pid = child.id();
        self.child = Some(child);
        Ok(pid)
    }

    fn wait(&mut self, extra: isize, timeout_ms: Option<Millis>) -> Wait {
        let mut handles: Vec<HANDLE> = Vec::new();
        let mut kinds: Vec<u8> = Vec::new(); // 0 host, 1 ready, 2 extra
        if let Some(c) = &self.child {
            handles.push(HANDLE(c.as_raw_handle()));
            kinds.push(0);
        }
        // The ready event is manual-reset: once seen it stays signalled, so it is left out of later waits.
        if let (Some(h), false) = (self.ready, self.ready_seen)
            && self.child.is_some()
        {
            handles.push(HANDLE(h as *mut _));
            kinds.push(1);
        }
        if extra != 0 {
            handles.push(HANDLE(extra as *mut _));
            kinds.push(2);
        }
        match wait_handles(&handles, timeout_ms).map(|i| kinds[i]) {
            Some(0) => {
                let Some(mut child) = self.child.take() else {
                    return Wait::Timeout;
                };
                let pid = child.id();
                let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
                Wait::HostExited { pid, code }
            }
            Some(1) => {
                self.ready_seen = true;
                Wait::HostReady
            }
            Some(_) => Wait::Extra,
            None => Wait::Timeout,
        }
    }

    fn wait_pid(&mut self, pid: u32, extra: isize, timeout_ms: Option<Millis>) -> PidWait {
        let mut handles: Vec<HANDLE> = Vec::new();
        let mut proc_handle = None;
        if pid != 0 {
            // SAFETY: opens a handle that can only be waited on.
            match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
                Ok(h) => {
                    handles.push(h);
                    proc_handle = Some(h);
                }
                // Cannot be opened: it does not exist (or is not ours, which a host of ours never is).
                Err(_) => return PidWait::Gone,
            }
        }
        if extra != 0 {
            handles.push(HANDLE(extra as *mut _));
        }
        let fired = wait_handles(&handles, timeout_ms);
        if let Some(h) = proc_handle {
            // SAFETY: opened above, closed once.
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        match fired {
            Some(0) if proc_handle.is_some() => PidWait::Gone,
            Some(_) => PidWait::Extra,
            None => PidWait::Timeout,
        }
    }

    fn start_time(&mut self, pid: u32) -> Option<u64> {
        super::tbwin::process_start_time(pid)
    }

    fn host_hung(&mut self) -> bool {
        let Some(c) = &self.child else { return false };
        let mut s = HungSearch {
            pid: c.id(),
            hung: false,
        };
        // SAFETY: `s` outlives the call; the callback only reads and writes it.
        unsafe {
            let _ = EnumWindows(Some(hung_cb), LPARAM(&mut s as *mut HungSearch as isize));
        }
        s.hung
    }

    fn kill_host(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        } else if let Some((pid, image)) = self.adopted.take() {
            end_process_running(pid, &image);
        }
    }

    fn adopt_host(&mut self, pid: u32, image: &Path) {
        if pid != 0 && pid != std::process::id() {
            self.adopted = Some((pid, image.to_path_buf()));
        }
    }

    fn explorer_owns_shell_window(&mut self) -> bool {
        // With a stand-in (`--test-shell`) the real Explorer is none of this run's business.
        self.explorer_stand_in.is_none() && explorer_owns_shell_window()
    }

    /// The host binary is a file that starts like a program. It is not run: the host has no `--check` yet, and
    /// asking an unknown program to start "to see if it works" could open a window.
    fn host_self_test(&mut self, launch: &HostLaunch) -> bool {
        use std::io::Read;
        let mut magic = [0u8; 2];
        std::fs::File::open(&launch.exe)
            .and_then(|mut f| f.read_exact(&mut magic))
            .is_ok()
            && &magic == b"MZ"
    }

    fn start_explorer(&mut self) -> Result<(), String> {
        let path = self.explorer_stand_in.clone().unwrap_or_else(explorer_path);
        if !path.is_file() {
            return Err("the program to start was not found".into());
        }
        // The one we started is still running (slow to show its desktop, or the wait ran out too early): a second
        // explorer.exe would hand over to it and open a folder window. Keep waiting on the first instead.
        if self
            .explorer_child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
        {
            return Ok(());
        }
        // the Store apps' host the guard started at sign-in holds the shell window, and Explorer would not take the desktop over
        // (issue 812); not for a stand-in, whose runs know nothing of it
        if self.explorer_stand_in.is_none() && end_shell_app_runtime() {
            eprintln!(
                "rustyfiles-shellguard: ended ShellAppRuntime, which held the shell window, so Explorer can take the desktop"
            );
        }
        let mut cmd = Command::new(&path);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if self.no_window {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn().map_err(|e| e.to_string())?;
        self.explorer_starts += 1;
        // Dropping a `Child` does not end the process; the handle is kept only to ask whether it still runs.
        self.explorer_child = Some(child);
        Ok(())
    }

    fn explorer_shell_up(&mut self, wait_ms: Millis) -> bool {
        let started = Instant::now();
        loop {
            let up = match (&self.explorer_stand_in, self.explorer_child.as_mut()) {
                (Some(_), Some(c)) => matches!(c.try_wait(), Ok(None)),
                (Some(_), None) => false,
                (None, _) => explorer_owns_shell_window(),
            };
            if up {
                return true;
            }
            if started.elapsed() >= Duration::from_millis(wait_ms) {
                return false;
            }
            // There is no event for "Explorer's desktop appeared" that works before it exists; this runs only in the fall-back, for at most ten seconds.
            sleep_ms(250);
        }
    }
}

impl Drop for RealProcesses {
    fn drop(&mut self) {
        self.close_ready();
    }
}

#[cfg(test)]
mod startup_mark_tests {
    #[test]
    fn the_mark_is_explorers_key_for_the_session_and_it_is_there_afterwards() {
        assert_eq!(
            super::startup_marker_path(4),
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\SessionInfo\4\RunStuffHasBeenRun"
        );
        // (a signed-in session has it already, from Explorer or ShellAppRuntime: setting it again changes nothing)
        assert!(super::mark_startup_run());
        let mut session = 0u32;
        unsafe {
            windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
                std::process::id(),
                &mut session,
            )
        }
        .unwrap();
        let out = std::process::Command::new("reg")
            .args([
                "query",
                &format!(r"HKCU\{}", super::startup_marker_path(session)),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
    }
}
