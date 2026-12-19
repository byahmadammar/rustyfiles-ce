//! What the DLL asks rustyfiles and what it gets back, over a named pipe: a little-endian u32
//! length, then that many bytes of JSON.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Open,
    Save,
    /// Pick a folder (FOS_PICKFOLDERS).
    Folder,
}

/// One entry of the "file type" list: "Text files" and "*.txt;*.md".
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub name: String,
    pub spec: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Request {
    pub mode: Mode,
    /// Several files may be picked (open only).
    pub multi: bool,
    pub title: String,
    pub ok_label: String,
    /// Folder to start in (the app's choice, else its default).
    pub folder: Option<String>,
    pub file_name: String,
    pub filters: Vec<Filter>,
    /// 1-based, like the COM API.
    pub filter_index: u32,
    /// Without the dot ("txt"); added on save when the name has no extension.
    pub default_ext: String,
    pub overwrite_prompt: bool,
    /// The calling app's window (the picker stays above it).
    pub owner: isize,
    /// The calling app's exe name, for the window title.
    pub app: String,
    /// Open only: the app takes a FOLDER as the answer too, and this is what its OK button says while a folder is the choice
    /// ("Select Folder"). Empty: files only, as an Open dialog is. See [`folder_label_from`]. (A DLL older than this field does not
    /// send it.)
    #[serde(default)]
    pub folder_label: String,
    /// Whether `folder` is the app's own choice (it called SetFolder, or named a file with its path), or only a default (its
    /// SetDefaultFolder, Windows' memory of the last folder, nothing). `None` from a DLL older than this field. A default gives way
    /// to the folder last picked in for this app, as Windows' own dialog does with its memory (HANO on Discord, 2026-12-05).
    #[serde(default)]
    pub folder_from_app: Option<bool>,
}

/// Whether an app that showed an Open dialog also takes a folder from it, from what its OK button says for each kind of selection.
///
/// Windows' Open dialog never answers with a folder: OK on a folder goes into it. Some programs make it answer with one anyway, by
/// hooking the dialog's window: the JetBrains runtime does (IntelliJ IDEA's "Open File or Project": a project is a folder), and it
/// renames the OK button to "Select Folder" while a folder is selected and back to "Open" for a file. The hook cannot work on our
/// window, but the renaming goes through the dialog object, which is ours: an app that gives the button ANOTHER label for a folder
/// than for a file means that OK chooses that folder. The result is the folder's label, or nothing when the app makes no difference
/// (it names the button once, or not at all). Pure.
pub fn folder_label_from(for_folder: &str, for_file: &str) -> String {
    let (folder, file) = (for_folder.trim(), for_file.trim());
    if folder.is_empty() || folder == file {
        String::new()
    } else {
        folder.to_string()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Response {
    pub ok: bool,
    pub paths: Vec<String>,
    pub filter_index: u32,
    /// The user chose Windows' own dialog for this app ("Use Windows' dialog for this app", issue 371): the DLL shows it now, set
    /// up as the app asked. (A rustyfiles older than this field does not send it.)
    #[serde(default)]
    pub windows: bool,
}

/// Returns `<PortableRoot>\data` when `dir` is `<PortableRoot>\current` and `<PortableRoot>\.portable` exists.
pub fn portable_data_dir_for_dir(
    dir: &std::path::Path,
    is_file: &dyn Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    if !dir
        .file_name()?
        .to_string_lossy()
        .eq_ignore_ascii_case("current")
    {
        return None;
    }
    let root = dir.parent()?;
    is_file(&root.join(".portable")).then(|| root.join("data"))
}

/// The programs whose Open / Save windows stay Windows' own (issue 371): one program name per line ("myapp.exe"),
/// in `<PortableRoot>\data` (when portable) or `%LOCALAPPDATA%\RustyFilesCE`.
pub fn windows_apps_path() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTYFILES_CONFIG_DIR") {
        return Some(std::path::PathBuf::from(dir).join(WINDOWS_APPS_FILE));
    }
    #[cfg(windows)]
    if let Some(dir) = crate::ipc::own_dir()
        && let Some(portable) = portable_data_dir_for_dir(&dir, &|p| p.is_file())
    {
        return Some(portable.join(WINDOWS_APPS_FILE));
    }
    std::env::var_os("LOCALAPPDATA").map(|base| {
        std::path::PathBuf::from(base)
            .join("RustyFilesCE")
            .join(WINDOWS_APPS_FILE)
    })
}

pub const WINDOWS_APPS_FILE: &str = "dialog-windows-apps.txt";

/// Whether the list file's text names `exe` (any case; blank lines and lines starting with '#' are not names). Pure.
pub fn windows_app_listed(text: &str, exe: &str) -> bool {
    let exe = exe.trim();
    !exe.is_empty()
        && text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .any(|l| l.eq_ignore_ascii_case(exe))
}

/// The list file's text for these programs.
pub fn windows_apps_text(apps: &[String]) -> String {
    let mut out = String::from(
        "# Programs whose Open / Save windows stay Windows' own. Written by rustyfiles from Settings > Advanced.\n",
    );
    for a in apps {
        out.push_str(a.trim());
        out.push('\n');
    }
    out
}

pub fn write_msg<T: Serialize>(w: &mut impl Write, msg: &T) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    w.write_all(&(body.len() as u32).to_le_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

pub fn read_msg<T: for<'a> Deserialize<'a>>(r: &mut impl Read) -> std::io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 16 << 20 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Does `name` match one of the patterns of `spec` ("*.txt;*.md", "*.*", "*")?
pub fn matches(spec: &str, name: &str) -> bool {
    let name = name.to_lowercase();
    spec.split(';')
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .any(|p| glob(&p, &name))
}

fn glob(p: &str, s: &str) -> bool {
    if p == "*" || p == "*.*" {
        return true;
    }
    // '*' any run, '?' one char
    let (p, s): (Vec<char>, Vec<char>) = (p.chars().collect(), s.chars().collect());
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// The first concrete extension of a spec ("*.txt;*.md" -> "txt"), for adding to saved names.
pub fn first_ext(spec: &str) -> Option<String> {
    spec.split(';').map(str::trim).find_map(|p| {
        p.strip_prefix("*.")
            .filter(|e| !e.is_empty() && !e.contains(['*', '?']))
            .map(str::to_string)
    })
}

/// How one pick ends, as the dialog's `Show` sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickEnd {
    /// The app took the pick: the dialog returns it.
    Taken,
    /// The app's OnFileOk refused it (S_FALSE): Windows' dialog stays open, so it is asked again.
    Refused,
    /// The user dismissed the dialog.
    Cancelled,
    /// rustyfiles cannot answer: Windows' own dialog.
    Windows,
}

/// The end of one pick: what the picker answered (`None`: it could not be reached or broke off),
/// and whether a sink refused the choice in OnFileOk.
///
/// WHY (issue 2251, Claude desktop: the Open dialog closed and the app got no file): a refused
/// pick, and a success that named no path, both ended as the user's own Cancel. `Show` returned
/// ERROR_CANCELLED, the caller could not tell that from a dismissal, and the selection was
/// dropped without a word. A cancel is only a cancel when the picker says so: a refused pick is
/// asked again (Windows' dialog stays open on S_FALSE) and a success with no path falls back to
/// Windows' dialog.
pub fn pick_end(answer: Option<&Response>, refused: bool) -> PickEnd {
    match answer {
        None => PickEnd::Windows,
        Some(r) if r.windows => PickEnd::Windows,
        Some(r) if !r.ok => PickEnd::Cancelled,
        Some(r) if r.paths.is_empty() => PickEnd::Windows,
        Some(_) if refused => PickEnd::Refused,
        Some(_) => PickEnd::Taken,
    }
}

/// The nearest folder at or above `folder` that exists, `None` when none of them does: what a dialog starts in when the app asks
/// for a folder that has gone (a drive that is not connected, a folder deleted since the app remembered it) instead of failing to
/// open. Windows' own dialog does the same (issue 589). `is_dir` is the disk's answer, given as an argument so that a test needs no
/// real folders.
pub fn nearest_existing_folder(
    folder: &std::path::Path,
    is_dir: &dyn Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    folder
        .ancestors()
        .find(|a| !a.as_os_str().is_empty() && is_dir(a))
        .map(std::path::Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    /// Issue 371: the per-app list, as the DLL reads it.
    #[test]
    fn the_windows_dialog_list_names_programs_in_any_case() {
        let text = super::windows_apps_text(&["MyApp.exe".into(), "other.exe".into()]);
        assert!(super::windows_app_listed(&text, "myapp.exe"));
        assert!(super::windows_app_listed(&text, "OTHER.EXE"));
        assert!(!super::windows_app_listed(&text, "notepad.exe"));
        assert!(
            !super::windows_app_listed(&text, ""),
            "an app that did not say its name is never listed"
        );
        assert!(
            !super::windows_app_listed("# myapp.exe\n", "myapp.exe"),
            "a comment is not a name"
        );
    }

    use super::*;

    #[test]
    fn an_app_takes_folders_when_its_button_says_something_else_for_a_folder() {
        // the JetBrains runtime: "Select Folder" while a folder is selected, "Open" for a file
        assert_eq!(folder_label_from("Select Folder", "Open"), "Select Folder");
        assert_eq!(folder_label_from(" Klasör Seç ", "Aç"), "Klasör Seç");
        // only the folder gets a label
        assert_eq!(folder_label_from("Choose", ""), "Choose");
        // no difference, or no label at all: an ordinary Open dialog
        assert_eq!(folder_label_from("Open", "Open"), "");
        assert_eq!(folder_label_from("", ""), "");
        assert_eq!(folder_label_from("", "Open"), "");
        assert_eq!(folder_label_from("Import", " Import "), "");
    }

    #[test]
    fn a_request_from_an_older_dll_has_no_folder_label() {
        let mut v = serde_json::to_value(Request::default()).unwrap();
        v.as_object_mut().unwrap().remove("folder_label");
        let r: Request = serde_json::from_value(v).unwrap();
        assert_eq!(r.folder_label, "");
    }

    /// The DLL lives inside other programs, where a panic ends the program: whatever comes down the pipe (cut short, a wild length,
    /// bytes that are not JSON, JSON of the wrong shape) is an error, never a panic.
    #[test]
    fn garbage_on_the_pipe_is_an_error_not_a_panic() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..2000 {
            let n = (next() % 64) as usize;
            let mut bytes: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            if round % 3 == 0 && bytes.len() >= 4 {
                // a believable length in front of the garbage
                let len = (bytes.len() - 4) as u32;
                bytes[..4].copy_from_slice(&len.to_le_bytes());
            }
            let _ = super::read_msg::<Request>(&mut bytes.as_slice());
            let _ = super::read_msg::<Response>(&mut bytes.as_slice());
        }
        let mut wrong_shape = Vec::new();
        super::write_msg(
            &mut wrong_shape,
            &serde_json::json!({ "mode": 7, "paths": "x" }),
        )
        .unwrap();
        assert!(super::read_msg::<Response>(&mut wrong_shape.as_slice()).is_err());
        let huge = (u32::MAX).to_le_bytes();
        assert!(super::read_msg::<Request>(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn round_trip() {
        let r = Request {
            mode: Mode::Save,
            title: "Kaydet".into(),
            filters: vec![Filter {
                name: "Metin".into(),
                spec: "*.txt".into(),
            }],
            filter_index: 1,
            ..Default::default()
        };
        let mut buf = Vec::new();
        write_msg(&mut buf, &r).unwrap();
        assert_eq!(read_msg::<Request>(&mut buf.as_slice()).unwrap(), r);
    }

    /// Issue 2251: "cancelled" is only the user's dismissal. A pick the app refused in OnFileOk is
    /// asked again (Windows' dialog stays open), and a success that names no path is no answer at
    /// all, never a cancel that drops the selection.
    #[test]
    fn a_cancel_is_only_the_users_dismissal() {
        let picked = Response {
            ok: true,
            paths: vec![r"C:\Users\me\a.txt".into()],
            filter_index: 1,
            windows: false,
        };
        assert_eq!(pick_end(Some(&picked), false), PickEnd::Taken);
        assert_eq!(
            pick_end(Some(&picked), true),
            PickEnd::Refused,
            "OnFileOk refused it: asked again, not cancelled"
        );
        let empty = Response {
            paths: Vec::new(),
            ..picked.clone()
        };
        assert_eq!(
            pick_end(Some(&empty), false),
            PickEnd::Windows,
            "a success with no path is no answer, not a cancel"
        );
        let cancelled = Response {
            ok: false,
            paths: Vec::new(),
            filter_index: 1,
            windows: false,
        };
        assert_eq!(pick_end(Some(&cancelled), false), PickEnd::Cancelled);
        assert_eq!(
            pick_end(None, false),
            PickEnd::Windows,
            "no answer: Windows' dialog"
        );
        assert_eq!(
            pick_end(
                Some(&Response {
                    windows: true,
                    ..Default::default()
                }),
                false
            ),
            PickEnd::Windows,
            "the user chose Windows' dialog"
        );
    }

    #[test]
    fn patterns() {
        assert!(matches("*.txt;*.md", "Notlar.MD"));
        assert!(!matches("*.txt;*.md", "a.rs"));
        assert!(matches("*.*", "README"));
        assert!(matches("rapor-??.pdf", "rapor-01.pdf"));
        assert!(!matches("rapor-??.pdf", "rapor-1.pdf"));
        assert_eq!(first_ext("*.jpg;*.jpeg"), Some("jpg".into()));
        assert_eq!(first_ext("*.*"), None);
    }

    /// Issue 589: the app asks for a folder on a drive that is not connected, and the picker failed to open instead of starting
    /// somewhere that exists, as Windows' own dialog does.
    #[test]
    fn a_folder_that_is_gone_starts_in_the_nearest_one_that_exists() {
        use std::path::{Path, PathBuf};
        let existing = |p: &Path| matches!(p.to_str(), Some("a") | Some("a/b"));
        assert_eq!(
            nearest_existing_folder(Path::new("a/b/c/d"), &existing),
            Some(PathBuf::from("a/b"))
        );
        assert_eq!(
            nearest_existing_folder(Path::new("a/b"), &existing),
            Some(PathBuf::from("a/b"))
        );
        assert_eq!(
            nearest_existing_folder(Path::new("x/y"), &existing),
            None,
            "nothing above it exists"
        );
        assert_eq!(nearest_existing_folder(Path::new(""), &existing), None);
    }
}
