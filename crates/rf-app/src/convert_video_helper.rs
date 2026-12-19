//! The helper process of the video conversions: `rustyfiles.exe --convert-video-helper <source> <new file> <target> <short side>
//! <quality> <fps> <gif side> <at ms>` (the file manager's side and the protocol are in `convert_video`; the work is
//! `rf_win::convert_video`).
//!
//! WHY ITS OWN PROCESS. The release profile aborts on a panic, and a video decoder, an encoder or a graphics driver can crash outright
//! on a broken or odd file: whichever of them happens ends only this process, and the conversion is reported as failed.
//!
//! WHAT IT CAN DO. Read the one video named on its command line (read only) and write the one new file named there, which the caller
//! has made empty a moment before. It opens no window, makes no connection and logs nothing: its stdout is the protocol, one line at a
//! time: `P <0-1000>` progress, `N <text>` a note, then `OK`, or `E <text>` for why it failed. It still looks at what it is asked: a
//! source that is a file of a container the converter takes, and a new file of the extension of the target.

use std::io::Write;
use std::path::Path;

use rf_convert::VideoJob;

pub const ARG: &str = "--convert-video-helper";

pub fn is_arg(first: Option<&str>) -> bool {
    first == Some(ARG)
}

/// Writes the protocol's lines. Progress is told when its thousandth changes, not for every frame.
struct Lines {
    last: i32,
}

impl Lines {
    fn say(&self, line: &str) {
        let mut out = std::io::stdout().lock();
        // (a parent that is gone: nothing to tell, and the next write ends the work by itself)
        let _ = writeln!(out, "{}", line.replace(['\r', '\n'], " "));
        let _ = out.flush();
    }
}

impl rf_win::convert_video::Reporter for Lines {
    fn progress(&mut self, done: f64) -> bool {
        let permille = (done * 1000.0) as i32;
        if permille != self.last {
            self.last = permille;
            self.say(&format!("P {permille}"));
        }
        true
    }

    fn note(&mut self, what: &str) {
        self.say(&format!("N {what}"));
    }
}

/// What the helper agrees to do: a file of a container the converter takes to a full path of the target's extension.
fn allowed(job: &VideoJob) -> bool {
    let plain = |p: &Path| {
        p.is_absolute()
            && !p.to_string_lossy().starts_with(r"\\.\")
            && !p.to_string_lossy().starts_with(r"\\?\GLOBALROOT")
    };
    job.source != job.dest
        && plain(&job.source)
        && plain(&job.dest)
        && std::fs::metadata(&job.source).is_ok_and(|m| m.is_file())
        && rf_convert::is_video(&rf_convert::ext_of(&job.source))
        && rf_convert::ext_of(&job.dest) == job.target.ext()
        && std::fs::metadata(&job.dest).is_ok_and(|m| m.is_file())
}

/// Runs the helper on the arguments after its flag; the exit code of the process.
pub fn run(args: &[String]) -> i32 {
    let mut lines = Lines { last: -1 };
    let Some(job) = VideoJob::from_args(args).filter(allowed) else {
        lines.say("E the converter was not asked for a video it takes");
        return 2;
    };
    // The work gives way to the rest (the user is at the computer while a film is converted): below normal, like the thumbnails'.
    lower_priority();
    match rf_win::convert_video::run(&job, &mut lines) {
        Ok(()) => {
            lines.say("OK");
            0
        }
        Err(e) => {
            lines.say(&format!("E {e:#}"));
            1
        }
    }
}

fn lower_priority() {
    use windows::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
    };
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_convert::{VideoOptions, VideoTarget};

    /// The helper refuses what it was not meant to do.
    #[test]
    fn the_helper_does_only_what_it_was_made_for() {
        let dir =
            std::env::temp_dir().join(format!("rf-convert-video-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, dst) = (dir.join("a.mkv"), dir.join("a.mp4"));
        std::fs::write(&src, b"x").unwrap();
        std::fs::write(&dst, b"").unwrap();
        let job = |s: &Path, d: &Path, t| VideoJob {
            source: s.into(),
            dest: d.into(),
            target: t,
            options: VideoOptions::default(),
        };
        assert!(allowed(&job(&src, &dst, VideoTarget::Mp4H264)));
        assert!(
            !allowed(&job(&src, &dst, VideoTarget::Mp3)),
            "the new file is not of the target's kind"
        );
        assert!(
            !allowed(&job(Path::new("a.mkv"), &dst, VideoTarget::Mp4H264)),
            "not a full path"
        );
        assert!(!allowed(&job(
            &dir.join("missing.mkv"),
            &dst,
            VideoTarget::Mp4H264
        )));
        let text = dir.join("a.txt");
        std::fs::write(&text, b"x").unwrap();
        assert!(
            !allowed(&job(&text, &dst, VideoTarget::Mp4H264)),
            "a source that is no video file"
        );
        assert!(
            !allowed(&job(&dst, &dst, VideoTarget::Mp4H264)),
            "onto itself"
        );
        std::fs::remove_file(&dst).unwrap();
        assert!(
            !allowed(&job(&src, &dst, VideoTarget::Mp4H264)),
            "the new file must have been made by the caller"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
