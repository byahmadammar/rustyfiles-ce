//! Windows Terminal's profiles, as its own new-tab menu lists them, for Settings > Developer tools > "Terminal": the name, the id
//! `wt.exe -p` takes, and the picture the profile is drawn with.
//!
//! WHERE THEY ARE. Windows Terminal keeps its settings in `settings.json` (JSON with comments and trailing commas) in the package's
//! `LocalState` (the Store build, then Preview), or in `%LOCALAPPDATA%\Microsoft\Windows Terminal` (the unpackaged build). Its list
//! holds every profile it ever made, also those whose maker no longer makes them (a Visual Studio that was removed): Windows Terminal
//! leaves such "orphans" out of its menu, so the ones that can be checked are left out here too (Visual Studio by its installed
//! versions, WSL by its registered distributions, PowerShell 7 by its program). Programs add profiles of their own through
//! "fragments", JSON files in `Fragments\<app>` (Git Bash): their pictures and command lines are read from there, and a fragment's
//! profile that `settings.json` does not hold yet is added.
//!
//! THE PICTURES. A profile names its icon (`icon`): a file (`.png`, `.ico`, a program), or `ms-appx:///ProfileIcons/x.png`, a file of
//! Windows Terminal's package, which is stored only in its scaled forms (`x.scale-200.png`). A profile Windows Terminal made itself
//! names none: its built-in ones are in the package's `defaults.json`, the generated ones (PowerShell 7, Azure, Visual Studio, WSL)
//! are the package's files that Windows Terminal's own code gives them. Last, the profile's program's icon. An emoji or a font glyph
//! is no picture: `None`, and the caller draws its own.
//!
//! Blocking (files, the registry): a worker thread only.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::thumbs::Bgra;

/// One profile of Windows Terminal's new-tab menu.
#[derive(Clone)]
pub struct Profile {
    pub name: String,
    /// What `wt.exe -p` is given: the profile's GUID (with braces), or its name for one that has none.
    pub id: String,
    /// `wt.exe -p <name>` opens this one: no other has the name. Windows Terminal takes the first of a name, hidden ones too.
    pub unique_name: bool,
    /// `px` x `px` straight BGRA; `None`: no picture could be read (or the icon is an emoji).
    pub icon: Option<Bgra>,
}

/// The package families of Windows Terminal, the release first.
const FAMILIES: &[&str] = &[
    "Microsoft.WindowsTerminal_8wekyb3d8bbwe",
    "Microsoft.WindowsTerminalPreview_8wekyb3d8bbwe",
];

/// The profiles of the Windows Terminal `wt.exe` starts, in the order of its menu, with their icons at `px` px. Empty when Windows
/// Terminal has no settings to read.
pub fn profiles(px: u32) -> Vec<Profile> {
    let Some((text, family)) = settings_text() else {
        return Vec::new();
    };
    let package = family
        .and_then(crate::dock::iconload::package_dir)
        .or_else(|| crate::dock::iconload::package_dir(FAMILIES[0]));
    let defaults = package
        .as_ref()
        .and_then(|d| std::fs::read_to_string(d.join("defaults.json")).ok())
        .map(|t| parse_list(&t).0)
        .unwrap_or_default();
    let (mut list, disabled) = parse_list(&text);
    merge_fragments(&mut list, &fragments());
    let installed = Installed::look();
    let repeated = repeated_names(&list);
    list.into_iter()
        .filter(|p| {
            !p.hidden
                && !p.name.trim().is_empty()
                && !disabled.iter().any(|d| Some(d) == p.source.as_ref())
                && installed.shows(p)
        })
        .map(|p| {
            let built_in = p.guid.as_ref().and_then(|g| {
                defaults
                    .iter()
                    .find(|d| d.guid.as_ref().is_some_and(|dg| dg.eq_ignore_ascii_case(g)))
            });
            let icon = p
                .icon
                .clone()
                .or_else(|| built_in.and_then(|d| d.icon.clone()))
                .or_else(|| generated_icon(&p).map(str::to_string))
                .and_then(|i| icon_picture(&i, package.as_deref(), px))
                .or_else(|| {
                    let line = p
                        .commandline
                        .clone()
                        .or_else(|| built_in.and_then(|d| d.commandline.clone()))?;
                    program_icon(&line, px)
                });
            let unique_name = !repeated.contains(&p.name);
            Profile {
                id: p.guid.clone().unwrap_or_else(|| p.name.clone()),
                name: p.name,
                unique_name,
                icon,
            }
        })
        .collect()
}

/// The names more than one profile has, the hidden ones counted.
fn repeated_names(list: &[Raw]) -> std::collections::HashSet<String> {
    let mut seen = std::collections::HashSet::new();
    list.iter()
        .filter(|p| !seen.insert(p.name.as_str()))
        .map(|p| p.name.clone())
        .collect()
}

/// `settings.json`'s text and the package family it belongs to (`None`: the unpackaged build).
fn settings_text() -> Option<(String, Option<&'static str>)> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    for family in FAMILIES {
        if let Ok(t) = std::fs::read_to_string(
            local
                .join("Packages")
                .join(family)
                .join(r"LocalState\settings.json"),
        ) {
            return Some((t, Some(family)));
        }
    }
    std::fs::read_to_string(local.join(r"Microsoft\Windows Terminal\settings.json"))
        .ok()
        .map(|t| (t, None))
}

/// A profile as a settings file writes it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Raw {
    name: String,
    guid: Option<String>,
    source: Option<String>,
    icon: Option<String>,
    commandline: Option<String>,
    hidden: bool,
    /// A fragment's profile that changes the one with this GUID instead of being one of its own.
    updates: Option<String>,
}

/// The profiles of a settings file (`profiles.list`, or `profiles` as the list itself in old files) and its
/// `disabledProfileSources`. A file that does not read gives nothing.
fn parse_list(text: &str) -> (Vec<Raw>, Vec<String>) {
    let Ok(v) = serde_json::from_str::<Value>(&plain_json(text)) else {
        return (Vec::new(), Vec::new());
    };
    let list = match v.get("profiles") {
        Some(Value::Array(a)) => a.as_slice(),
        Some(Value::Object(o)) => o
            .get("list")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default(),
        _ => &[],
    };
    let s = |p: &Value, k: &str| {
        p.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let raws = list
        .iter()
        .map(|p| Raw {
            name: s(p, "name").unwrap_or_default(),
            guid: s(p, "guid"),
            source: s(p, "source"),
            icon: s(p, "icon"),
            commandline: s(p, "commandline"),
            hidden: p.get("hidden").and_then(Value::as_bool).unwrap_or(false),
            updates: s(p, "updates"),
        })
        .collect();
    let disabled = v
        .get("disabledProfileSources")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    (raws, disabled)
}

/// JSON with comments (`//`, `/* */`) and trailing commas, as Windows Terminal writes and reads it, made plain JSON: the comments
/// are left out, a comma before `}` or `]` too. Strings are kept as they are.
fn plain_json(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let (mut i, mut in_str) = (0, false);
    while i < b.len() {
        let c = b[i];
        if in_str {
            out.push(c);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 1;
            } else if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => {
                in_str = true;
                out.push(c);
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i += 2;
            }
            b'}' | b']' => {
                // (a comma before it, past any spaces, is a trailing one)
                let end = out.iter().rposition(|x| !x.is_ascii_whitespace());
                if let Some(e) = end.filter(|&e| out[e] == b',') {
                    out.remove(e);
                }
                out.push(c);
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    // (only whole ASCII bytes were left out: the rest is the UTF-8 it was)
    String::from_utf8(out).unwrap_or_default()
}

/// The fragments' profiles, each with the name of the folder it is in as its source (that is what Windows Terminal writes as the
/// profile's `source`). The user's own folder first, then the machine's.
fn fragments() -> Vec<Raw> {
    let roots = [
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("ProgramData"),
    ];
    let mut out = Vec::new();
    for root in roots.into_iter().flatten() {
        let Ok(apps) =
            std::fs::read_dir(PathBuf::from(root).join(r"Microsoft\Windows Terminal\Fragments"))
        else {
            continue;
        };
        for app in apps.flatten() {
            let source = app.file_name().to_string_lossy().into_owned();
            let Ok(files) = std::fs::read_dir(app.path()) else {
                continue;
            };
            for f in files.flatten() {
                if f.path()
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                {
                    let text = std::fs::read_to_string(f.path()).unwrap_or_default();
                    out.extend(parse_list(&text).0.into_iter().map(|mut p| {
                        p.source = Some(source.clone());
                        p
                    }));
                }
            }
        }
    }
    out
}

/// Fragments into the list: what a fragment says of a profile the list holds (by GUID, or by its `updates`) fills what the list's
/// entry does not say (the list holds only a stub: name, GUID, source); a fragment's profile the list does not hold is added.
fn merge_fragments(list: &mut Vec<Raw>, fragments: &[Raw]) {
    let same = |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b));
    for f in fragments {
        let target = f.updates.clone().or_else(|| f.guid.clone());
        let found = list.iter_mut().find(|p| {
            same(&p.guid, &target) || (target.is_none() && p.name == f.name && p.source == f.source)
        });
        match found {
            Some(p) => {
                p.icon = p.icon.take().or_else(|| f.icon.clone());
                p.commandline = p.commandline.take().or_else(|| f.commandline.clone());
            }
            None if f.updates.is_none() => list.push(f.clone()),
            None => {}
        }
    }
}

/// What is installed of the makers of generated profiles, to leave out the profiles whose maker no longer makes them.
struct Installed {
    /// The product line versions of the installed Visual Studios ("2022", "18"); `None`: they could not be read.
    vs: Option<Vec<String>>,
    /// The WSL distributions that are registered.
    wsl: Vec<String>,
    pwsh: bool,
}

impl Installed {
    fn look() -> Self {
        Self {
            vs: visual_studios(),
            wsl: wsl_distributions(),
            pwsh: pwsh_installed(),
        }
    }

    fn shows(&self, p: &Raw) -> bool {
        match p.source.as_deref() {
            Some("Windows.Terminal.VisualStudio") => self
                .vs
                .as_ref()
                .is_none_or(|vs| vs.iter().any(|v| names_version(&p.name, v))),
            Some("Windows.Terminal.Wsl" | "Microsoft.WSL") => {
                self.wsl.iter().any(|d| d.eq_ignore_ascii_case(&p.name))
            }
            Some("Windows.Terminal.PowershellCore") => self.pwsh,
            _ => true,
        }
    }
}

/// Whether a Visual Studio profile's name ("Developer PowerShell for VS 2022") is for the product line `version`.
fn names_version(name: &str, version: &str) -> bool {
    let needle = format!("VS {version}");
    name.match_indices(&needle)
        .any(|(i, _)| !name[i + needle.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

/// The product line versions of the Visual Studios that are installed, from the installer's own records
/// (`%ProgramData%\Microsoft\VisualStudio\Packages\_Instances\<id>\state.json`, which `vswhere` reads).
fn visual_studios() -> Option<Vec<String>> {
    let dir = PathBuf::from(std::env::var_os("ProgramData")?)
        .join(r"Microsoft\VisualStudio\Packages\_Instances");
    let entries = std::fs::read_dir(dir).ok()?;
    let mut out = Vec::new();
    for e in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(e.path().join("state.json")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(line) = v
            .pointer("/catalogInfo/productLineVersion")
            .and_then(Value::as_str)
        {
            out.push(line.to_string());
        }
    }
    Some(out)
}

fn wsl_distributions() -> Vec<String> {
    let Ok(lxss) =
        windows_registry::CURRENT_USER.open(r"Software\Microsoft\Windows\CurrentVersion\Lxss")
    else {
        return Vec::new();
    };
    let Ok(keys) = lxss.keys() else {
        return Vec::new();
    };
    keys.filter_map(|k| lxss.open(&k).ok()?.get_string("DistributionName").ok())
        .collect()
}

/// PowerShell 7 where Windows Terminal looks for it: Program Files, the Store's alias, a .NET tool.
fn pwsh_installed() -> bool {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let in_versions = |root: PathBuf| {
        std::fs::read_dir(root.join("PowerShell"))
            .is_ok_and(|d| d.flatten().any(|v| v.path().join("pwsh.exe").is_file()))
    };
    if ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .into_iter()
        .filter_map(env)
        .any(in_versions)
    {
        return true;
    }
    let alias = env("LOCALAPPDATA").map(|l| l.join(r"Microsoft\WindowsApps\pwsh.exe"));
    let tool = env("USERPROFILE").map(|u| u.join(r".dotnet\tools\pwsh.exe"));
    [alias, tool]
        .into_iter()
        .flatten()
        .any(|p| std::fs::symlink_metadata(p).is_ok())
}

/// The icon Windows Terminal's own code gives a profile it generated (they name none in the settings).
fn generated_icon(p: &Raw) -> Option<&'static str> {
    Some(match p.source.as_deref()? {
        "Windows.Terminal.PowershellCore" if p.name.contains("Preview") => {
            "ms-appx:///ProfileIcons/pwsh-preview.png"
        }
        "Windows.Terminal.PowershellCore" => "ms-appx:///ProfileIcons/pwsh.png",
        "Windows.Terminal.Azure" => {
            "ms-appx:///ProfileIcons/{b453ae62-4e3d-5e58-b989-0a998ec441b8}.png"
        }
        "Windows.Terminal.VisualStudio" if p.name.contains("PowerShell") => {
            "ms-appx:///ProfileIcons/vs-powershell.png"
        }
        "Windows.Terminal.VisualStudio" => "ms-appx:///ProfileIcons/vs-cmd.png",
        "Windows.Terminal.Wsl" | "Microsoft.WSL" => {
            "ms-appx:///ProfileIcons/{9acb9455-ca41-5af7-950f-6bca1bc9722f}.png"
        }
        _ => return None,
    })
}

/// Where a profile's `icon` is: a file, with the index of the icon in it (`file.dll,3`); `None` for what is not a file (an emoji, a
/// glyph, `none`). `ms-appx:///` is in the package's folder, `ms-appdata:///local/` in its `LocalState`.
fn icon_location(icon: &str, package: Option<&Path>) -> Option<(PathBuf, i32)> {
    let icon = icon.trim().trim_matches('"');
    let lower = icon.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("ms-appx:///") {
        let rel = &icon[icon.len() - rest.len()..];
        return Some((package?.join(rel.replace('/', "\\")), 0));
    }
    if lower.starts_with("ms-appdata:///local/") {
        let rel = &icon["ms-appdata:///local/".len()..];
        let family = package?.file_name()?.to_string_lossy().into_owned();
        // (the folder's name is the full name: family = name + "_" + publisher id, its last part)
        let (name, publisher) = (family.split('_').next()?, family.rsplit('_').next()?);
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("Packages")
            .join(format!("{name}_{publisher}"))
            .join("LocalState");
        return Some((local.join(rel.replace('/', "\\")), 0));
    }
    // a path: a drive, a share, or a variable; anything else (an emoji, a glyph) is not a file
    let expanded = crate::localized::expand_env(icon);
    let looks_like_path = expanded.contains(['\\', '/']) || expanded.contains(':');
    if !looks_like_path {
        return None;
    }
    let (path, index) = match expanded.rsplit_once(',') {
        Some((p, i)) if i.trim().parse::<i32>().is_ok() => {
            (p.to_string(), i.trim().parse().unwrap_or(0))
        }
        _ => (expanded, 0),
    };
    Some((PathBuf::from(path.replace('/', "\\")), index))
}

/// The picture of a profile's `icon` at `px` px.
fn icon_picture(icon: &str, package: Option<&Path>, px: u32) -> Option<Bgra> {
    let (path, index) = icon_location(icon, package)?;
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "ico" | "exe" | "dll" => crate::dock::icons::extract_resource(&path, index, px)
            .map(|b| crate::dock::resample::square(&b, px)),
        _ => scaled_files(&path, px)
            .into_iter()
            .find_map(|p| picture_file(&p, px)),
    }
}

/// The files an app package's picture `x.png` may be stored as, best first for `px` px (the plain name is drawn at 16 px, `scale-200`
/// is 32): the smallest scale that has enough pixels, then the bigger ones, then the smaller ones, the file as named last.
fn scaled_files(path: &Path, px: u32) -> Vec<PathBuf> {
    let (Some(stem), Some(ext)) = (path.file_stem(), path.extension()) else {
        return vec![path.to_path_buf()];
    };
    let (stem, ext) = (stem.to_string_lossy(), ext.to_string_lossy());
    let mut scales = [100u32, 125, 150, 200, 400].to_vec();
    let need = px * 100 / 16;
    scales.sort_by_key(|&s| (s < need, if s < need { u32::MAX - s } else { s }));
    let mut out: Vec<PathBuf> = scales
        .into_iter()
        .map(|s| path.with_file_name(format!("{stem}.scale-{s}.{ext}")))
        .collect();
    out.push(path.to_path_buf());
    out
}

fn picture_file(path: &Path, px: u32) -> Option<Bgra> {
    let img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?
        .to_rgba8();
    let (width, height) = img.dimensions();
    let mut data = img.into_raw();
    data.as_chunks_mut::<4>()
        .0
        .iter_mut()
        .for_each(|p| p.swap(0, 2));
    Some(crate::dock::resample::square(
        &Bgra {
            width,
            height,
            data,
        },
        px,
    ))
}

/// The icon of the program a profile's command line starts (when it names it by a path that is there).
fn program_icon(commandline: &str, px: u32) -> Option<Bgra> {
    let line = crate::localized::expand_env(commandline.trim());
    let program = match line.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?.to_string(),
        None => line.split_whitespace().next()?.to_string(),
    };
    let path = PathBuf::from(program.replace('/', "\\"));
    (path.is_absolute() && path.is_file()).then(|| {
        crate::dock::icons::extract_resource(&path, 0, px)
            .map(|b| crate::dock::resample::square(&b, px))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_trailing_commas_are_left_out() {
        let text = "{\n // a comment\n \"a\": \"x // not a comment\", /* block */ \"b\": [1, 2,],\n \"c\": {\"d\": \"\\\"q\\\"\",},\n}";
        let v: Value = serde_json::from_str(&plain_json(text)).unwrap();
        assert_eq!(v["a"], "x // not a comment");
        assert_eq!(v["b"], serde_json::json!([1, 2]));
        assert_eq!(v["c"]["d"], "\"q\"");
    }

    #[test]
    fn the_list_is_read_from_both_shapes() {
        let new = r#"{"disabledProfileSources": ["Windows.Terminal.Azure"], "profiles": {"defaults": {}, "list": [{"name": "Windows PowerShell", "guid": "{61c54bbd-c2c6-5271-96e7-009a87ff44bf}", "hidden": false}, {"name": "Old", "hidden": true}]}}"#;
        let (list, disabled) = parse_list(new);
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0].guid.as_deref(),
            Some("{61c54bbd-c2c6-5271-96e7-009a87ff44bf}")
        );
        assert!(list[1].hidden);
        assert_eq!(disabled, ["Windows.Terminal.Azure"]);
        let twice = r#"{"profiles": [{"name": "Ubuntu", "hidden": true}, {"name": "Ubuntu"}, {"name": "cmd"}]}"#;
        assert_eq!(
            repeated_names(&parse_list(twice).0),
            ["Ubuntu".to_string()].into(),
            "a hidden one takes the name too"
        );
        let old = r#"{"profiles": [{"name": "cmd", "icon": "ms-appx:///ProfileIcons/x.png"}]}"#;
        assert_eq!(
            parse_list(old).0[0].icon.as_deref(),
            Some("ms-appx:///ProfileIcons/x.png")
        );
        assert!(parse_list("not json").0.is_empty());
    }

    #[test]
    fn a_fragment_fills_its_stub_and_adds_what_is_missing() {
        let mut list = vec![Raw {
            name: "Git Bash".into(),
            guid: Some("{2ece5bfe-50ed-5f3a-ab87-5cd4baafed2b}".into()),
            source: Some("Git".into()),
            ..Default::default()
        }];
        let fragments = [
            Raw {
                name: "Git Bash".into(),
                guid: Some("{2ECE5BFE-50ed-5f3a-ab87-5cd4baafed2b}".into()),
                icon: Some("C:/Git/git.ico".into()),
                commandline: Some("bash.exe".into()),
                source: Some("Git".into()),
                ..Default::default()
            },
            Raw {
                name: "Tool".into(),
                source: Some("Tool".into()),
                ..Default::default()
            },
            Raw {
                updates: Some("{nothing}".into()),
                icon: Some("x.ico".into()),
                ..Default::default()
            },
        ];
        merge_fragments(&mut list, &fragments);
        assert_eq!(
            list.len(),
            2,
            "the update of a profile that is not there adds nothing"
        );
        assert_eq!(list[0].icon.as_deref(), Some("C:/Git/git.ico"));
        assert_eq!(list[0].commandline.as_deref(), Some("bash.exe"));
        assert_eq!(list[1].name, "Tool");
    }

    #[test]
    fn visual_studio_profiles_are_matched_to_their_version() {
        assert!(names_version("Developer PowerShell for VS 18", "18"));
        assert!(names_version(
            "Developer Command Prompt for VS 2022",
            "2022"
        ));
        assert!(!names_version("Developer Command Prompt for VS 2022", "18"));
        assert!(!names_version("Developer Command Prompt for VS 180", "18"));
        assert!(names_version(
            "Developer PowerShell for VS 18 (Preview)",
            "18"
        ));
        let installed = Installed {
            vs: Some(vec!["18".into()]),
            wsl: vec!["Ubuntu".into()],
            pwsh: false,
        };
        let vs = |name: &str| Raw {
            name: name.into(),
            source: Some("Windows.Terminal.VisualStudio".into()),
            ..Default::default()
        };
        assert!(installed.shows(&vs("Developer PowerShell for VS 18")));
        assert!(
            !installed.shows(&vs("Developer PowerShell for VS 2022")),
            "an orphan of a removed Visual Studio"
        );
        assert!(installed.shows(&Raw {
            name: "ubuntu".into(),
            source: Some("Windows.Terminal.Wsl".into()),
            ..Default::default()
        }));
        assert!(!installed.shows(&Raw {
            name: "PowerShell".into(),
            source: Some("Windows.Terminal.PowershellCore".into()),
            ..Default::default()
        }));
        assert!(installed.shows(&Raw {
            name: "Git Bash".into(),
            source: Some("Git".into()),
            ..Default::default()
        }));
        let unknown = Installed {
            vs: None,
            wsl: Vec::new(),
            pwsh: true,
        };
        assert!(
            unknown.shows(&vs("Developer PowerShell for VS 2022")),
            "kept when the installed ones cannot be read"
        );
    }

    #[test]
    fn icons_are_found_in_the_package_or_on_disk() {
        let pkg = Path::new(
            r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.25.3131.0_x64__8wekyb3d8bbwe",
        );
        assert_eq!(
            icon_location("ms-appx:///ProfileIcons/pwsh.png", Some(pkg)),
            Some((pkg.join(r"ProfileIcons\pwsh.png"), 0))
        );
        assert_eq!(icon_location("ms-appx:///x.png", None), None);
        assert_eq!(
            icon_location("C:/Program Files/Git/git.ico", None),
            Some((PathBuf::from(r"C:\Program Files\Git\git.ico"), 0))
        );
        assert_eq!(
            icon_location(r"C:\Windows\System32\shell32.dll,3", None),
            Some((PathBuf::from(r"C:\Windows\System32\shell32.dll"), 3))
        );
        assert_eq!(icon_location("🐧", None), None);
        assert_eq!(icon_location("\u{E756}", None), None);
        assert_eq!(icon_location("none", None), None);
        let local = icon_location("ms-appdata:///Local/me.png", Some(pkg))
            .unwrap()
            .0;
        assert!(
            local.ends_with(r"Packages\Microsoft.WindowsTerminal_8wekyb3d8bbwe\LocalState\me.png"),
            "{local:?}"
        );
    }

    #[test]
    fn the_scaled_file_with_enough_pixels_comes_first() {
        let names = |px| {
            scaled_files(Path::new(r"C:\p\x.png"), px)
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(32)[..3],
            ["x.scale-200.png", "x.scale-400.png", "x.scale-150.png"]
        );
        assert_eq!(names(16)[0], "x.scale-100.png");
        assert_eq!(names(24)[0], "x.scale-150.png");
        assert_eq!(names(32).last().unwrap(), "x.png");
    }

    #[test]
    fn generated_profiles_get_windows_terminals_own_icons() {
        let raw = |name: &str, source: &str| Raw {
            name: name.into(),
            source: Some(source.into()),
            ..Default::default()
        };
        assert_eq!(
            generated_icon(&raw(
                "Developer PowerShell for VS 18",
                "Windows.Terminal.VisualStudio"
            )),
            Some("ms-appx:///ProfileIcons/vs-powershell.png")
        );
        assert_eq!(
            generated_icon(&raw(
                "Developer Command Prompt for VS 18",
                "Windows.Terminal.VisualStudio"
            )),
            Some("ms-appx:///ProfileIcons/vs-cmd.png")
        );
        assert_eq!(
            generated_icon(&raw(
                "PowerShell 7 Preview",
                "Windows.Terminal.PowershellCore"
            )),
            Some("ms-appx:///ProfileIcons/pwsh-preview.png")
        );
        assert_eq!(generated_icon(&raw("Git Bash", "Git")), None);
    }
}
