use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::model::IconSource;

const REFRESH_AFTER: Duration = Duration::from_secs(20);
const SEARCH_DEPTH: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkIcon {
    pub file: PathBuf,
    pub index: i32,
}

/// One Start menu shortcut, as the icon index keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartMenuShortcut {
    /// The program the shortcut starts.
    pub target: PathBuf,
    /// The shortcut's file name without `.lnk`.
    pub name: String,
    /// The icon the shortcut was given, when it is one of its own (not the program's first icon).
    pub icon: Option<LinkIcon>,
    /// The shortcut starts the program to open something (a site, a document) instead of the program itself.
    pub has_arguments: bool,
}

#[derive(Default)]
struct Index {
    shortcuts: Vec<StartMenuShortcut>,
    built_at: Option<Instant>,
    building: bool,
}

fn index() -> &'static Mutex<Index> {
    static INDEX: OnceLock<Mutex<Index>> = OnceLock::new();
    INDEX.get_or_init(Mutex::default)
}

pub fn program_key(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

pub fn custom_icon_of(
    target: &Path,
    icon_file: &str,
    icon_index: i32,
    exists: impl Fn(&Path) -> bool,
) -> Option<LinkIcon> {
    let icon_file = icon_file.trim().trim_matches('"');
    if icon_file.is_empty() || target.as_os_str().is_empty() {
        return None;
    }
    let file = PathBuf::from(icon_file);
    if program_key(&file) == program_key(target) && icon_index == 0 {
        return None;
    }
    exists(&file).then_some(LinkIcon {
        file,
        index: icon_index,
    })
}

pub fn icon_source(icon: &LinkIcon) -> IconSource {
    let is_ico = icon
        .file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ico"));
    if is_ico {
        IconSource::File(icon.file.clone())
    } else {
        IconSource::Resource {
            file: icon.file.clone(),
            index: icon.index,
        }
    }
}

pub fn start_menu_icon(program: &Path) -> Option<IconSource> {
    let key = program_key(program);
    if !key.ends_with(".exe") {
        return None;
    }
    let mut ix = index().lock().ok()?;
    let stale = ix.built_at.is_none_or(|t| t.elapsed() >= REFRESH_AFTER);
    if stale && !ix.building {
        ix.building = true;
        let spawned = std::thread::Builder::new()
            .name("dock-link-icons".into())
            .spawn(rebuild);
        if spawned.is_err() {
            ix.building = false;
        }
    }
    own_icon(&ix.shortcuts, program).map(|icon| icon_source(&icon))
}

/// The program's file name without `.exe`, lower case: what its own shortcut is called.
fn program_stem(program: &Path) -> String {
    let key = program_key(program);
    let file = key.rsplit('\\').next().unwrap_or(&key);
    file.strip_suffix(".exe").unwrap_or(file).to_string()
}

/// The icon the shortcut that stands for `program` was given, out of `shortcuts`.
///
/// A shortcut's picture is the shortcut's, not every program's it starts: a site's shortcut opens the browser on a page, and the
/// browser keeps its own picture (issue 2184: a D2L web app's icon was drawn on Firefox). So only a shortcut that starts the
/// program itself (no arguments) can stand for it, and when several do, only the one named after the program (Firefox.lnk for
/// firefox.exe) decides. Pure.
pub fn own_icon(shortcuts: &[StartMenuShortcut], program: &Path) -> Option<LinkIcon> {
    let key = program_key(program);
    let mut own: Vec<&StartMenuShortcut> = shortcuts
        .iter()
        .filter(|s| !s.has_arguments && program_key(&s.target) == key)
        .collect();
    if own.len() > 1 {
        let stem = program_stem(program);
        own.retain(|s| s.name.to_lowercase() == stem);
    }
    match own.as_slice() {
        [one] => one.icon.clone(),
        _ => None,
    }
}

fn rebuild() {
    let mut found = Vec::new();
    for root in crate::apps_direct::start_menu_roots() {
        collect(&root, SEARCH_DEPTH, &mut found);
    }
    if let Ok(mut ix) = index().lock() {
        ix.shortcuts = found;
        ix.built_at = Some(Instant::now());
        ix.building = false;
    }
}

fn collect(dir: &Path, depth: usize, found: &mut Vec<StartMenuShortcut>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth > 0 {
                collect(&path, depth - 1, found);
            }
            continue;
        }
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            continue;
        }
        let Some(facts) = super::pins::read_link(&path) else {
            continue;
        };
        found.push(StartMenuShortcut {
            target: facts.target.clone(),
            name: path
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            // (a shortcut's icon on another computer is not looked for: `folder_custom::icon_on_another_computer`)
            icon: custom_icon_of(&facts.target, &facts.icon_file, facts.icon_index, |p| {
                !crate::folder_custom::icon_on_another_computer(p, None) && p.is_file()
            }),
            has_arguments: !facts.args.trim().is_empty(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_with_its_own_picture_names_it() {
        let target = Path::new(r"C:\Apps\Player\player.exe");
        let got = custom_icon_of(
            target,
            r"C:\Users\u\AppData\Roaming\player\icons\official.ico",
            0,
            |_| true,
        );
        assert_eq!(
            got,
            Some(LinkIcon {
                file: PathBuf::from(r"C:\Users\u\AppData\Roaming\player\icons\official.ico"),
                index: 0
            })
        );
        assert_eq!(
            icon_source(&got.unwrap()),
            IconSource::File(PathBuf::from(
                r"C:\Users\u\AppData\Roaming\player\icons\official.ico"
            ))
        );
    }

    #[test]
    fn the_programs_own_first_icon_is_not_a_custom_one() {
        let target = Path::new(r"C:\Apps\Player\player.exe");
        assert_eq!(
            custom_icon_of(target, r"c:/apps/player/PLAYER.EXE", 0, |_| true),
            None
        );
        assert_eq!(custom_icon_of(target, "", 0, |_| true), None);
        let other = custom_icon_of(target, r"C:\Apps\Player\player.exe", 3, |_| true).unwrap();
        assert_eq!(
            icon_source(&other),
            IconSource::Resource {
                file: PathBuf::from(r"C:\Apps\Player\player.exe"),
                index: 3
            }
        );
    }

    #[test]
    fn a_picture_that_is_gone_is_ignored() {
        let target = Path::new(r"C:\Apps\Player\player.exe");
        assert_eq!(custom_icon_of(target, r"C:\gone.ico", 0, |_| false), None);
    }

    #[test]
    fn only_programs_are_looked_up() {
        assert_eq!(
            start_menu_icon(Path::new(r"C:\Users\u\Pictures\cat.png")),
            None
        );
    }

    #[test]
    fn a_shortcut_that_opens_a_site_does_not_give_the_browser_its_icon() {
        // issue 2184: the dock drew the D2L web app's picture on Firefox, while the file list drew Firefox's own icon.
        let firefox = Path::new(r"C:\Program Files\Mozilla Firefox\firefox.exe");
        let d2l = LinkIcon {
            file: PathBuf::from(r"C:\Users\u\AppData\Local\Mozilla\firefox\icons\d2l.ico"),
            index: 0,
        };
        let shortcuts = [
            // Firefox's own shortcut: no picture of its own, so the shell draws the program's
            StartMenuShortcut {
                target: firefox.into(),
                name: "Firefox".into(),
                icon: None,
                has_arguments: false,
            },
            // a web app: Firefox started on a site, with the site's picture
            StartMenuShortcut {
                target: firefox.into(),
                name: "D2L".into(),
                icon: Some(d2l.clone()),
                has_arguments: true,
            },
        ];
        assert_eq!(
            own_icon(&shortcuts, firefox),
            None,
            "the dock draws firefox.exe's own icon, as the file list does"
        );
    }

    #[test]
    fn the_programs_own_shortcut_still_gives_its_icon() {
        // issue 1434: ytm-rs chose its picture, and its Start menu shortcut is named after it
        let program = Path::new(r"C:\Apps\ytm-rs\ytm-rs.exe");
        let chosen = LinkIcon {
            file: PathBuf::from(r"C:\Users\u\AppData\Roaming\ytm-rs\data\icons\official.ico"),
            index: 0,
        };
        let shortcuts = [StartMenuShortcut {
            target: program.into(),
            name: "ytm-rs".into(),
            icon: Some(chosen.clone()),
            has_arguments: false,
        }];
        assert_eq!(own_icon(&shortcuts, program), Some(chosen));
    }

    #[test]
    fn when_several_shortcuts_start_a_program_the_one_named_after_it_decides() {
        let program = Path::new(r"C:\Program Files\Mozilla Firefox\firefox.exe");
        let firefox = LinkIcon {
            file: PathBuf::from(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
            index: 3,
        };
        let d2l = LinkIcon {
            file: PathBuf::from(r"C:\Users\u\AppData\Local\Mozilla\firefox\icons\d2l.ico"),
            index: 0,
        };
        let shortcuts = [
            StartMenuShortcut {
                target: program.into(),
                name: "Firefox".into(),
                icon: Some(firefox.clone()),
                has_arguments: false,
            },
            StartMenuShortcut {
                target: program.into(),
                name: "D2L".into(),
                icon: Some(d2l),
                has_arguments: false,
            },
        ];
        assert_eq!(
            own_icon(&shortcuts, program),
            Some(firefox),
            "Firefox.lnk stands for firefox.exe, D2L.lnk does not"
        );
    }
}
