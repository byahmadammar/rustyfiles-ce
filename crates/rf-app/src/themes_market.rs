//! The themes of the Add-ons store: `themes.json` in rustyfiles' own repository lists themes (a `theme.toml` each, see `themes.rs` and
//! `docs/themes.md`), and one click brings one into the themes folder. Like the add-ons' list, nothing is downloaded until the user
//! clicks, and a file whose SHA-256 is not the listed one is not written.
//!
//! `RUSTYFILES_THEMES_MANIFEST` names another list (a URL, or a file path) for testing.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::addons::{FileRef, Maker};

pub const MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/gelenmedya/rustyfiles/main/themes.json";

/// A `theme.toml` is a few KB of colours: a download that goes past this is not one, and is stopped.
const MAX_FILE: u64 = 256 * 1024;
/// The theme list's size limit: the list is about 1.2 MB with its 1951 themes, so 8 MB leaves room to grow (it was read with the
/// add-on list's 1 MB and came out cut).
const MAX_LIST: u64 = 8 << 20;

#[derive(Clone, Debug, Deserialize)]
pub struct ThemeList {
    pub themes: Vec<ThemeInfo>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ThemeInfo {
    /// Becomes the folder's name in the themes folder: plain letters, digits, `-` and `_`.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub author: Option<String>,
    /// "rustyfiles" or "community" (missing: rustyfiles).
    #[serde(default)]
    pub by: Option<String>,
    /// "dark" or "light": the side the theme leads with, for the store's Dark / Light filter (missing: both).
    #[serde(default)]
    pub appearance: Option<String>,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Two or three `#RRGGBB` colours of the theme, drawn as its preview strip.
    #[serde(default)]
    pub colors: Vec<String>,
    /// The `theme.toml`.
    pub file: FileRef,
}

impl ThemeInfo {
    pub fn maker(&self) -> Maker {
        Maker::parse(self.by.as_deref())
    }
}

/// Reads the list (blocking: call it off the UI thread).
pub fn fetch_list() -> Result<ThemeList, String> {
    let from = std::env::var("RUSTYFILES_THEMES_MANIFEST")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| MANIFEST_URL.to_string());
    serde_json::from_slice(&crate::addons::read_source_max(&from, MAX_LIST)?)
        .map_err(|e| e.to_string())
}

/// Whether an id may become a folder name (it was read from a list on the internet).
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whether the theme `id` is in the themes folder `root`.
pub fn installed_in(root: &Path, id: &str) -> bool {
    valid_id(id) && root.join(id).join("theme.toml").is_file()
}

/// [`installed_in`] for the user's themes folder.
pub fn installed(id: &str) -> bool {
    crate::themes::dir().is_some_and(|d| installed_in(&d, id))
}

/// Brings `info`'s `theme.toml` into `<root>\<id>\`: downloaded, checked against the list's SHA-256, read as a theme (a file that
/// holds no colour is not one) and only then written. Blocking.
pub fn install_in(
    root: &Path,
    info: &ThemeInfo,
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    if !valid_id(&info.id) {
        return Err(format!(
            "the list names a theme id that is no plain name: {:?}",
            info.id
        ));
    }
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let tmp = root.join(format!(".{}.download", info.id));
    let seen = std::cell::Cell::new(0u64);
    let got = crate::addons::download(&info.file.url, &tmp, 0, &|n| seen.set(n), &|| {
        cancelled() || seen.get() > MAX_FILE
    });
    let result = got.and_then(|sha| {
        if seen.get() > MAX_FILE {
            return Err("the file is far larger than a theme file: it was not installed".to_string());
        }
        if !sha.eq_ignore_ascii_case(info.file.sha256.trim()) {
            return Err("the download is not the file the list names (its SHA-256 differs): it was not installed".to_string());
        }
        let bytes = std::fs::read(&tmp).map_err(|e| e.to_string())?;
        let text = crate::themes::toml_text(&bytes).ok_or("theme.toml is not text")?;
        let (dark, light) = crate::themes::parse_colors(&text)?;
        if dark.is_empty() && light.is_empty() {
            return Err("theme.toml has no colour of the palette".to_string());
        }
        let folder = root.join(&info.id);
        std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
        std::fs::write(folder.join("theme.toml"), &bytes).map_err(|e| e.to_string())?;
        Ok(folder)
    });
    let _ = std::fs::remove_file(&tmp);
    result.map_err(|e| {
        if e == "cancelled" && seen.get() > MAX_FILE {
            "the file is far larger than a theme file: it was not installed".to_string()
        } else {
            e
        }
    })
}

/// Removes the theme folder `id` from `root`. Blocking.
pub fn remove_in(root: &Path, id: &str) -> Result<(), String> {
    if !valid_id(id) {
        return Err("no such theme".into());
    }
    let folder = root.join(id);
    if !folder.exists() {
        return Ok(());
    }
    std::fs::remove_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha_of(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn repo_root() -> PathBuf {
        std::env::var_os("RUSTYFILES_TEST_REPO_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-themes-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn who_made_a_theme_defaults_to_rustyfiles() {
        let list: ThemeList = serde_json::from_str(
            r##"{"themes":[{"id":"a","name":"A","version":"1","file":{"url":"u","sha256":"s"}},
                          {"id":"b","name":"B","version":"1","by":"community","author":"chip","colors":["#000000","#ffffff"],"file":{"url":"u","sha256":"s"}}]}"##,
        )
        .unwrap();
        assert_eq!(list.themes[0].maker(), Maker::Rustyfiles);
        assert_eq!(list.themes[1].maker(), Maker::Community);
        assert_eq!(list.themes[1].author.as_deref(), Some("chip"));
        assert_eq!(list.themes[1].colors.len(), 2);
    }

    /// Every theme the list names is in the repository, and the SHA-256 in the list is that file's. The hashes must be written
    /// again whenever a theme file changes (`Get-FileHash -Algorithm SHA256 themes\<id>\theme.toml`).
    #[test]
    fn every_listed_theme_is_in_the_repository_with_its_sha256() {
        let bytes = std::fs::read(repo_root().join("themes.json")).unwrap();
        assert!(
            (bytes.len() as u64) < MAX_LIST / 2,
            "the list nears the size the app reads: raise MAX_LIST"
        );
        let list: ThemeList = serde_json::from_slice(&bytes).unwrap();
        assert!(!list.themes.is_empty());
        for t in &list.themes {
            assert!(valid_id(&t.id), "{}", t.id);
            // (ours sit in themes\<id>, the community's converted ones in themes\zed\<id>)
            let rel = if t.maker() == Maker::Community {
                format!("zed/{}", t.id)
            } else {
                t.id.clone()
            };
            assert_eq!(
                t.file.url,
                format!(
                    "https://raw.githubusercontent.com/gelenmedya/rustyfiles/main/themes/{rel}/theme.toml"
                )
            );
            assert!(
                t.appearance
                    .as_deref()
                    .is_none_or(|a| a == "dark" || a == "light"),
                "{}: appearance",
                t.id
            );
            let bytes = std::fs::read(repo_root().join("themes").join(&rel).join("theme.toml"))
                .unwrap_or_else(|e| panic!("{}: {e}", t.id));
            assert_eq!(
                sha_of(&bytes),
                t.file.sha256,
                "{}: the list's SHA-256 is not the file's",
                t.id
            );
            let (dark, light) =
                crate::themes::parse_colors(&crate::themes::toml_text(&bytes).unwrap()).unwrap();
            assert!(
                !dark.is_empty() && !light.is_empty(),
                "{}: both tables",
                t.id
            );
            assert!(
                (2..=3).contains(&t.colors.len()),
                "{}: the preview strip",
                t.id
            );
            assert!(
                t.colors
                    .iter()
                    .all(|c| crate::themes::parse_hex(c).is_some()),
                "{}",
                t.id
            );
        }
    }

    /// A community theme is somebody else's work: its licence travels with it (a LICENSE next to its theme.toml), with where it came
    /// from, and the list names its author.
    #[test]
    fn every_community_theme_has_its_licence_and_source_next_to_it() {
        let list: ThemeList =
            serde_json::from_slice(&std::fs::read(repo_root().join("themes.json")).unwrap())
                .unwrap();
        for t in list.themes.iter().filter(|t| t.maker() == Maker::Community) {
            let dir = repo_root().join("themes").join("zed").join(&t.id);
            let lic = std::fs::read_to_string(dir.join("LICENSE"))
                .unwrap_or_else(|e| panic!("{}: no LICENSE: {e}", t.id));
            assert!(
                lic.to_lowercase().contains("permission is hereby granted"),
                "{}: LICENSE is not the MIT text",
                t.id
            );
            assert!(dir.join("SOURCE.txt").is_file(), "{}: no SOURCE.txt", t.id);
            assert!(
                t.author.as_deref().is_some_and(|a| !a.trim().is_empty()),
                "{}: no author",
                t.id
            );
        }
    }

    #[test]
    fn a_theme_is_installed_only_when_its_sha256_is_right_and_removed_whole() {
        let base = scratch("install");
        let src = base.join("src.toml");
        std::fs::write(&src, "[dark]\naccent = \"#3DD6C6\"\n").unwrap();
        let bytes = std::fs::read(&src).unwrap();
        let root = base.join("themes");
        let mut info = ThemeInfo {
            id: "demo".into(),
            name: "Demo".into(),
            author: None,
            by: None,
            appearance: None,
            version: "1".into(),
            description: String::new(),
            colors: vec![],
            file: FileRef {
                url: src.display().to_string(),
                sha256: "00".repeat(32),
                size: 0,
            },
        };
        let err = install_in(&root, &info, &|| false).unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(
            !installed_in(&root, "demo"),
            "nothing is written from a wrong file"
        );
        assert!(
            !root.join(".demo.download").exists(),
            "and nothing is left over"
        );
        info.file.sha256 = sha_of(&bytes).to_uppercase();
        let folder = install_in(&root, &info, &|| false).unwrap();
        assert_eq!(std::fs::read(folder.join("theme.toml")).unwrap(), bytes);
        assert!(installed_in(&root, "demo"));
        remove_in(&root, "demo").unwrap();
        assert!(!installed_in(&root, "demo"));
        // a file that is no theme is refused even when it is the listed one
        std::fs::write(&src, "this is not toml [").unwrap();
        info.file.sha256 = sha_of(&std::fs::read(&src).unwrap());
        assert!(install_in(&root, &info, &|| false).is_err());
        assert!(!installed_in(&root, "demo"));
        // an id that climbs out of the folder is refused
        info.id = "..".into();
        assert!(install_in(&root, &info, &|| false).is_err());
        assert!(remove_in(&root, r"..\x").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
