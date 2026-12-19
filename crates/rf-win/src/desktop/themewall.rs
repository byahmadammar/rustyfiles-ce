//! The wallpaper of a theme chosen while rustyfiles is the Windows shell (issue 905).
//!
//! WHY. Choosing a theme in Settings writes `CurrentTheme` (the `.theme` file's path), then asks the shell's desktop wallpaper
//! object (`IDesktopWallpaper`) for the picture. Explorer serves that object; with no Explorer it is not registered
//! (`REGDB_E_CLASSNOTREG`), so the theme stopped after the registry write and the desktop kept the old picture. Here the theme's
//! `[Control Panel\Desktop]` section is read and applied through `SystemParametersInfo(SPI_SETDESKWALLPAPER)`, which needs no shell
//! and tells every window (our desktop cover among them) with `WM_SETTINGCHANGE`.
//!
//! Not done: a theme's slideshow (`[Slideshow]`): only its first picture would be a guess, so a slideshow theme leaves the
//! wallpaper as it is.

use std::path::{Path, PathBuf};

/// What a theme says about the wallpaper.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ThemeWallpaper {
    /// The picture, with `%VARIABLES%` as written in the file.
    pub path: String,
    /// `WallpaperStyle` (0 centre/tile, 2 stretch, 6 fit, 10 fill, 22 span), as written.
    pub style: Option<String>,
    /// `TileWallpaper` (0 or 1), as written.
    pub tile: Option<String>,
}

/// The theme file's text: UTF-16 with its byte order mark, or 8-bit (themes Windows ships are plain text).
pub fn decode(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// The wallpaper lines of the `[Control Panel\Desktop]` section. `None` when the section names no picture (a slideshow theme, a
/// solid colour, or no such section).
pub fn wallpaper_of(text: &str) -> Option<ThemeWallpaper> {
    let mut inside = false;
    let mut w = ThemeWallpaper::default();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            inside = line.eq_ignore_ascii_case(r"[Control Panel\Desktop]");
            continue;
        }
        if !inside || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim().trim_matches('"').to_string());
        if key.eq_ignore_ascii_case("Wallpaper") {
            w.path = value;
        } else if key.eq_ignore_ascii_case("WallpaperStyle") {
            w.style = Some(value);
        } else if key.eq_ignore_ascii_case("TileWallpaper") {
            w.tile = Some(value);
        }
    }
    (!w.path.is_empty()).then_some(w)
}

/// `%NAME%` replaced by the environment's value (a name that is not set stays as it is, `%%` too).
pub fn expand(s: &str, var: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match var(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The `.theme` file the user chose last (`CurrentTheme`), if any.
pub fn current_theme() -> Option<PathBuf> {
    windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes")
        .ok()?
        .get_string("CurrentTheme")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
}

/// Puts the wallpaper of `theme` on the desktop: its style first (read by Windows at the change), then the picture. Returns the
/// picture that was set, or why nothing was.
pub fn apply(theme: &Path) -> Result<PathBuf, String> {
    let bytes = std::fs::read(theme).map_err(|e| format!("the theme could not be read: {e}"))?;
    let Some(w) = wallpaper_of(&decode(&bytes)) else {
        return Err("the theme names no single picture (a slideshow or a colour)".into());
    };
    let picture = PathBuf::from(expand(&w.path, &|n| std::env::var(n).ok()));
    if !picture.is_file() {
        return Err("the theme's picture is not there".into());
    }
    if let Ok(desk) = windows_registry::CURRENT_USER.create(r"Control Panel\Desktop") {
        if let Some(style) = &w.style {
            let _ = desk.set_string("WallpaperStyle", style);
        }
        if let Some(tile) = &w.tile {
            let _ = desk.set_string("TileWallpaper", tile);
        }
    }
    crate::fileactions::set_wallpaper(&picture)
        .map_err(|e| format!("Windows did not take the picture: {e}"))?;
    Ok(picture)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DARK: &str = "; Copyright\r\n[Theme]\r\nDisplayName=@x\r\n[Control Panel\\Desktop]\r\nWallpaper=%SystemRoot%\\web\\wallpaper\\Windows\\img19.jpg\r\nTileWallpaper=0\r\nWallpaperStyle=10\r\n[VisualStyles]\r\nWallpaper=not this one\r\n";

    #[test]
    fn the_desktop_section_gives_the_picture_and_its_style() {
        let w = wallpaper_of(DARK).unwrap();
        assert_eq!(w.path, r"%SystemRoot%\web\wallpaper\Windows\img19.jpg");
        assert_eq!(w.style.as_deref(), Some("10"));
        assert_eq!(w.tile.as_deref(), Some("0"));
    }

    #[test]
    fn a_theme_without_a_picture_gives_none() {
        assert_eq!(
            wallpaper_of(
                "[Control Panel\\Desktop]\r\nWallpaper=\r\n[Slideshow]\r\nInterval=60000\r\n"
            ),
            None
        );
        assert_eq!(
            wallpaper_of("[Theme]\r\nWallpaper=x.jpg\r\n"),
            None,
            "only the desktop section counts"
        );
    }

    #[test]
    fn utf16_and_utf8_files_read_the_same() {
        let mut utf16 = vec![0xFF, 0xFE];
        for u in DARK.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode(&utf16), DARK);
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(DARK.as_bytes());
        assert_eq!(decode(&bom), DARK);
        assert_eq!(decode(DARK.as_bytes()), DARK);
    }

    #[test]
    fn variables_are_expanded_and_unknown_ones_kept() {
        let var =
            |n: &str| (n.eq_ignore_ascii_case("SystemRoot")).then(|| r"C:\Windows".to_string());
        assert_eq!(
            expand(r"%SystemRoot%\web\a.jpg", &var),
            r"C:\Windows\web\a.jpg"
        );
        assert_eq!(expand(r"%Nope%\a.jpg", &var), r"%Nope%\a.jpg");
        assert_eq!(expand("100% sure", &var), "100% sure");
        assert_eq!(expand(r"C:\plain.jpg", &var), r"C:\plain.jpg");
    }
}
