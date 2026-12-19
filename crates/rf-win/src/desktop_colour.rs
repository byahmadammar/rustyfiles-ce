//! The colour Windows paints a bare desktop with (Control Panel › Colors › `Background`), matched to the wallpaper while rustyfiles
//! is the shell.
//!
//! WHY (the user's PC, 2026-12-11, rustyfiles as the shell): at sign-in the screen flashed in the solid "Background" colour (pink,
//! 195 0 82, there) before rustyfiles' desktop came up. Under Explorer that colour is never seen: the wallpaper covers it at once.
//! The guard sets the session's colour first thing (`SetSysColors`, for the session only), but the moment between the welcome
//! screen and the guard is painted from the registry value. Black is no answer either: not every wallpaper is dark. So the shell
//! keeps the wallpaper's average colour in a file next to its settings, the guard paints the session with it, and the registry value
//! is set to it while the shell switch is on; the user's own value is kept and written back once the switch is off.
//!
//! Only when the wallpaper is a picture: with "Solid colour" chosen in Windows, that value is the desktop itself and is left alone.

use std::path::Path;

/// The wallpaper's colour, "r g b", in the settings folder (written by the shell's desktop, read by the guard).
pub const COLOUR_FILE: &str = "desktop-colour.txt";
/// The user's own `Background` value, kept while ours is in the registry.
pub const ORIGINAL_FILE: &str = "desktop-colour-original.txt";

const COLORS: &str = r"Control Panel\Colors";
const DESKTOP: &str = r"Control Panel\Desktop";

/// "r g b" as the registry writes a colour.
pub fn format(rgb: (u8, u8, u8)) -> String {
    format!("{} {} {}", rgb.0, rgb.1, rgb.2)
}

/// "r g b" back to numbers; anything else is `None`.
pub fn parse(s: &str) -> Option<(u8, u8, u8)> {
    let mut it = s.split_whitespace().map(|p| p.parse::<u8>().ok());
    let rgb = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(rgb)
}

/// The average colour of a BGRA bitmap, from at most a few thousand of its pixels.
pub fn average(bgra: &[u8]) -> Option<(u8, u8, u8)> {
    let pixels = bgra.len() / 4;
    if pixels == 0 {
        return None;
    }
    let step = (pixels / 4096).max(1);
    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
    for px in bgra.chunks_exact(4).step_by(step) {
        b += px[0] as u64;
        g += px[1] as u64;
        r += px[2] as u64;
        n += 1;
    }
    Some(((r / n) as u8, (g / n) as u8, (b / n) as u8))
}

/// The colour kept in `dir`, when there is one.
pub fn read_kept(dir: &Path) -> Option<(u8, u8, u8)> {
    parse(&std::fs::read_to_string(dir.join(COLOUR_FILE)).ok()?)
}

/// The session's bare-desktop colour, for this session only (nothing is written to the registry). True when Windows took it.
pub fn paint_session(rgb: (u8, u8, u8)) -> bool {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{COLOR_BACKGROUND, SetSysColors};
    let index = [COLOR_BACKGROUND.0];
    let colour = [COLORREF(
        rgb.0 as u32 | (rgb.1 as u32) << 8 | (rgb.2 as u32) << 16,
    )];
    // SAFETY: one element in each array, as the count says.
    unsafe { SetSysColors(1, index.as_ptr(), colour.as_ptr()) }.is_ok()
}

fn wallpaper_is_a_picture() -> bool {
    windows_registry::CURRENT_USER
        .open(DESKTOP)
        .ok()
        .and_then(|k| k.get_string("WallPaper").ok())
        .is_some_and(|w| !w.trim().is_empty())
}

fn registry_value() -> Option<String> {
    windows_registry::CURRENT_USER
        .open(COLORS)
        .ok()?
        .get_string("Background")
        .ok()
}

fn set_registry_value(v: &str) -> bool {
    windows_registry::CURRENT_USER
        .create(COLORS)
        .and_then(|k| k.set_string("Background", v))
        .is_ok()
}

/// The shell's desktop found the wallpaper's colour: kept in `dir` for the guard and, while the wallpaper is a picture, written as
/// the registry value, the user's own being kept first (once). Returns whether the registry value was changed.
pub fn keep(dir: &Path, rgb: (u8, u8, u8)) -> bool {
    let text = format(rgb);
    let _ = std::fs::write(dir.join(COLOUR_FILE), &text);
    if !wallpaper_is_a_picture() {
        return false;
    }
    let now = registry_value().unwrap_or_default();
    if parse(&now) == Some(rgb) {
        return false;
    }
    let original = dir.join(ORIGINAL_FILE);
    if !original.exists() && std::fs::write(&original, &now).is_err() {
        // the user's value could not be kept: it is not replaced either
        return false;
    }
    set_registry_value(&text)
}

/// The shell switch is off: the user's own value goes back, unless it was changed since we wrote ours (the user picked another
/// colour in Windows meanwhile, which then stays). Returns whether it was written back.
pub fn give_back(dir: &Path) -> bool {
    let original = dir.join(ORIGINAL_FILE);
    let Ok(theirs) = std::fs::read_to_string(&original) else {
        return false;
    };
    let ours = read_kept(dir);
    let now = registry_value();
    let restored = match (now.as_deref().and_then(parse), ours) {
        (Some(n), Some(o)) if n == o => set_registry_value(&theirs),
        _ => false,
    };
    let _ = std::fs::remove_file(&original);
    restored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_are_read_and_written_as_the_registry_writes_them() {
        assert_eq!(parse("195 0 82"), Some((195, 0, 82)));
        assert_eq!(parse(" 1  2 3 "), Some((1, 2, 3)));
        assert_eq!(parse("1 2"), None);
        assert_eq!(parse("1 2 3 4"), None);
        assert_eq!(parse("256 0 0"), None);
        assert_eq!(format((195, 0, 82)), "195 0 82");
    }

    #[test]
    fn the_average_is_of_the_pixels_in_bgra_order() {
        // two pixels: pure blue and pure red
        let px = [255, 0, 0, 255, 0, 0, 255, 255];
        assert_eq!(average(&px), Some((127, 0, 127)));
        assert_eq!(average(&[]), None);
        let green = [0u8, 200, 0, 255].repeat(100_000);
        assert_eq!(average(&green), Some((0, 200, 0)));
    }
}
