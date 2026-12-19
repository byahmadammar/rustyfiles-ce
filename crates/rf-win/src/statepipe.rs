//! A read-only answer to "what is rustyfiles showing?" for the user's own scripts and launchers: a named pipe that answers every
//! connection with one text (JSON, made by the app) and closes.
//!
//! WHY (issue 690: "automation tools currently cannot observe what it is showing ... A small state API would let it hand off
//! cleanly"). Opening folders works through the command line already; reading the open folders and the selection back did not.
//!
//! SAFETY OF IT. Off unless the user turns it on (the app decides). The pipe's security descriptor lets in only the user who runs
//! rustyfiles, SYSTEM and administrators: a named pipe's default one gives every account read access, and other users of the same PC
//! must not read one's open folders. Nothing is ever read FROM the pipe: whatever a client writes is ignored, so it cannot ask for
//! anything else. Each answer is made afresh for the connection.

use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ,
    FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, PeekNamedPipe, WaitNamedPipeW,
};
use windows::core::PCWSTR;

use crate::wide::wide;

/// The pipe's name: per user, session, and config/portable directory, so Upstream, Installed CE,
/// Portable A, and Portable B never collide.
pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default().to_lowercase();
    let dir = std::env::var_os("RUSTYFILES_CONFIG_DIR")
        .or_else(|| crate::portable::data_dir().map(|d| d.into_os_string()));
    let suffix = match dir {
        Some(dir) => {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            dir.to_string_lossy().to_lowercase().hash(&mut h);
            format!("-{:08x}", h.finish() as u32)
        }
        None => String::new(),
    };
    format!(
        r"\\.\pipe\rustyfiles-ce-state-{user}-{}{suffix}",
        crate::single_instance::session_id()
    )
}

/// The security descriptor: full access for the user (by SID), SYSTEM and administrators; nobody else.
fn sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)(A;;GA;;;BA)")
}

/// Serves the pipe on a thread of its own for as long as the process lives: each connection gets `answer()` and is closed. `false`
/// when it could not be set up (no SID, or the pipe could not be made).
pub fn serve(answer: impl Fn() -> String + Send + 'static) -> bool {
    serve_at(pipe_name(), answer)
}

/// [`serve`] under another name (the tests use one of their own: the user's rustyfiles may be serving the real one).
fn serve_at(name: String, answer: impl Fn() -> String + Send + 'static) -> bool {
    let Some(sid) = crate::dock::startuser::current_sid() else {
        return false;
    };
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let text = wide(sddl(&sid));
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(text.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .is_err()
    {
        return false;
    }
    let sd_addr = sd.0 as usize;
    std::thread::Builder::new()
        .name("rf-state-pipe".into())
        .spawn(move || {
            let w = wide(&name);
            let mut first = true;
            loop {
                let attrs = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd_addr as *mut _,
                    bInheritHandle: false.into(),
                };
                let access = if first {
                    first = false;
                    PIPE_ACCESS_OUTBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    PIPE_ACCESS_OUTBOUND
                };
                let pipe = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(w.as_ptr()),
                        access,
                        PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                        PIPE_UNLIMITED_INSTANCES,
                        1 << 20,
                        0,
                        0,
                        Some(&attrs),
                    )
                };
                if pipe.is_invalid() {
                    log::warn!("state pipe: could not be made");
                    break;
                }
                let connected = unsafe { ConnectNamedPipe(pipe, None) }.is_ok()
                    || unsafe { windows::Win32::Foundation::GetLastError() }
                        == windows::Win32::Foundation::ERROR_PIPE_CONNECTED;
                if connected {
                    let text = answer();
                    let mut wrote = 0u32;
                    let _ =
                        unsafe { WriteFile(pipe, Some(text.as_bytes()), Some(&mut wrote), None) };
                    let _ = unsafe { windows::Win32::Storage::FileSystem::FlushFileBuffers(pipe) };
                    let _ = unsafe { DisconnectNamedPipe(pipe) };
                }
                let _ = unsafe { CloseHandle(pipe) };
            }
            let _ = unsafe { LocalFree(Some(HLOCAL(sd_addr as *mut _))) };
        })
        .is_ok()
}

/// How long [`ask`] waits for the answer once it is connected. The app answers within 2 s (`state_api`: it waits that long for its
/// interface thread and then says it did not answer), so this is only reached when nobody is there to write.
const READ_LIMIT: Duration = Duration::from_secs(5);

/// Asks the running rustyfiles for its state (`None`: none answers, or the state API is off).
pub fn ask(wait: Duration) -> Option<String> {
    ask_at(&pipe_name(), wait, READ_LIMIT)
}

/// [`ask`] of the pipe `name`, waiting at most `read_limit` for the answer.
///
/// WHY it does not simply read until the end: a read of a pipe waits for ever when the other end is connected and never writes nor
/// closes, which is what a process that is being torn down leaves behind (its serving thread is gone, its pipe is not yet). The
/// test of this module met exactly that, from a test program that had not finished exiting, and hung; and a process stuck in such a
/// read cannot finish exiting either, so it left its own pipe in the same state for the next one. `rustyfiles --state` would hang the
/// same way. So it only reads what is there, and gives up at the limit.
fn ask_at(name: &str, wait: Duration, read_limit: Duration) -> Option<String> {
    let w = wide(name);
    unsafe {
        let _ = WaitNamedPipeW(
            PCWSTR(w.as_ptr()),
            wait.as_millis().min(u32::MAX as u128) as u32,
        );
        let h: HANDLE = CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
        .ok()?;
        let until = std::time::Instant::now() + read_limit;
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let ended = loop {
            let mut ready = 0u32;
            // (fails once the writer has closed its end: the answer is complete)
            if PeekNamedPipe(h, None, 0, None, Some(&mut ready), None).is_err() {
                break true;
            }
            if ready == 0 {
                if std::time::Instant::now() >= until {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let mut got = 0u32;
            // (never blocks: at least `ready` bytes are waiting)
            let n = (ready as usize).min(buf.len());
            if ReadFile(h, Some(&mut buf[..n]), Some(&mut got), None).is_err() || got == 0 {
                break true;
            }
            out.extend_from_slice(&buf[..got as usize]);
        };
        let _ = CloseHandle(h);
        if !ended {
            return None;
        }
        String::from_utf8(out).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptor_names_only_the_user_system_and_admins() {
        assert_eq!(
            sddl("S-1-5-21-1-2-3-1001"),
            "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)(A;;GA;;;SY)(A;;GA;;;BA)"
        );
    }

    /// A pipe of the test's own: under the real name it would meet the user's rustyfiles if that is running with the state API on.
    fn test_pipe(what: &str) -> String {
        format!(
            r"\\.\pipe\rustyfiles-state-test-{what}-{}",
            std::process::id()
        )
    }

    #[test]
    fn an_answer_goes_through() {
        let name = test_pipe("answer");
        assert!(serve_at(name.clone(), || "{\"ok\":true}".to_string()));
        let got = (0..50).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            ask_at(&name, Duration::from_millis(200), READ_LIMIT)
        });
        assert_eq!(got.as_deref(), Some("{\"ok\":true}"));
    }

    #[test]
    fn a_long_answer_comes_whole() {
        let name = test_pipe("long");
        let text: String = (0..20_000).map(|i| format!("{i},")).collect();
        let want = text.clone();
        assert!(serve_at(name.clone(), move || text.clone()));
        let got = (0..50).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            ask_at(&name, Duration::from_millis(200), READ_LIMIT)
        });
        assert_eq!(got.map(|g| g.len()), Some(want.len()));
    }

    /// A server that takes the connection and then neither writes nor closes (what a process being torn down leaves): the question
    /// gives up at its limit instead of waiting for ever.
    #[test]
    fn a_pipe_that_never_answers_is_given_up_on() {
        let name = test_pipe("silent");
        let w = wide(&name);
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(w.as_ptr()),
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                1 << 16,
                0,
                0,
                None,
            )
        };
        assert!(!pipe.is_invalid());
        let h = pipe.0 as isize;
        let server = std::thread::spawn(move || {
            let _ = unsafe { ConnectNamedPipe(HANDLE(h as *mut _), None) };
        });
        let t = std::time::Instant::now();
        assert_eq!(
            ask_at(&name, Duration::from_secs(2), Duration::from_millis(300)),
            None
        );
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        server.join().unwrap();
        let _ = unsafe { CloseHandle(pipe) };
    }
}
