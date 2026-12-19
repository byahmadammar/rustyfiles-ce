//! The "Open with" list, asked of Windows directly ([`SHAssocEnumHandlers`]), the way File
//! Explorer's own "Open with" submenu asks.
//!
//! WHY (issues 2115 and 2756: "Open with" stands at "Loading…" for a second, sometimes for good):
//! the list used to come from the classic context menu, filled when the shell opens that submenu
//! (`WM_INITMENUPOPUP` on the "openas" submenu, then read back). That fill ran at the very end of
//! the one menu job on the menu thread, behind the packaged commands' activations, the Send to
//! icons and `QueryContextMenu` over every handler — and a handler that never answered held it
//! for the rest of the session (issue 2713). The handlers for a file type are a registry question
//! Windows answers itself (`SHAssocEnumHandlers`, measured 150-270 ms on this machine including
//! process start, for `.glb`, `.mkv`, `.txt`, `.docx`, `.7z`, `.exe` and `.cmd`), so the list is
//! read on a plain background thread now and nothing of the menu's shell work stands in front of
//! it. Opening a picked handler goes through its own `IAssocHandler::Invoke` on a shell STA
//! thread, with the items' data object, as Explorer invokes its rows.
//!
//! THREAD. [`handlers`] runs anywhere with COM initialised (it calls `crate::shell::ensure_com`
//! itself); [`invoke`] builds the data object and calls `Invoke` on the calling thread, so it is
//! posted to a shell STA by the caller. The handler objects themselves never cross threads:
//! [`invoke`] re-enumerates and invokes the picked handler where it was created.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{ASSOC_FILTER_NONE, ASSOC_FILTER_RECOMMENDED, IAssocHandler};

use crate::ctxmenu::ShellIcon;

/// One app Windows offers for a file type: the name its menu row shows, where its icon lives
/// (a program, a DLL resource, or a package's indirect `@{…}` location), and its icon when one
/// was read.
#[derive(Debug, Clone)]
pub struct App {
    pub name: String,
    pub icon_location: String,
    pub icon_index: i32,
    pub icon: Option<ShellIcon>,
}

/// The apps Windows offers for `ext` (".glb"): the recommended ones first, then the rest, each
/// once, nameless rows left out. Call on a thread with COM (see the module note); it asks the
/// shell twice (recommended, then all) and merges by name, keeping the first occurrence.
pub fn handlers(ext: &str) -> Vec<App> {
    crate::shell::ensure_com();
    let mut out: Vec<App> = Vec::new();
    for filter in [ASSOC_FILTER_RECOMMENDED, ASSOC_FILTER_NONE] {
        for mut app in enumerate(ext, filter) {
            if app.name.is_empty() {
                continue;
            }
            if out.iter().any(|a| a.name == app.name) {
                continue;
            }
            app.icon = app_icon(&app.icon_location, app.icon_index);
            out.push(app);
        }
    }
    out
}

fn enumerate(ext: &str, filter: windows::Win32::UI::Shell::ASSOC_FILTER) -> Vec<App> {
    let Ok(en) = (unsafe {
        windows::Win32::UI::Shell::SHAssocEnumHandlers(&windows::core::HSTRING::from(ext), filter)
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    loop {
        let mut h: [Option<IAssocHandler>; 1] = [None];
        let mut n = 0u32;
        if unsafe { en.Next(&mut h, Some(&mut n)) }.is_err() || n == 0 {
            break;
        }
        let Some(h) = h[0].take() else { break };
        let name = handler_text(&h, |h| unsafe { h.GetUIName() });
        let mut location = windows::core::PWSTR::null();
        let mut index = 0i32;
        let icon_location = if unsafe { h.GetIconLocation(&mut location, &mut index) }.is_ok() {
            take_pwstr(location)
        } else {
            String::new()
        };
        out.push(App {
            name,
            icon_location,
            icon_index: index,
            icon: None,
        });
    }
    out
}

fn handler_text<F>(h: &IAssocHandler, get: F) -> String
where
    F: FnOnce(&IAssocHandler) -> windows::core::Result<windows::core::PWSTR>,
{
    get(h).map(take_pwstr).unwrap_or_default()
}

fn take_pwstr(p: windows::core::PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as _)) };
    s
}

/// A handler's icon at menu size (16 px, asked at the next size up and fitted down, as the tile
/// icons are). A package's indirect location gives its transparent logo straight away (issue
/// 1198: the shell's own row draws the app on its coloured plate); a program's or DLL's gives the
/// resource; a plain image file is decoded. `None`: the menu draws its own icon.
fn app_icon(location: &str, _index: i32) -> Option<ShellIcon> {
    let px = (16 * unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() }.max(96)).div_ceil(96);
    let bgra = if let Some((family, file)) = package_icon_file(location) {
        crate::dock::iconload::package_unplated_file(&family, &file, px)
    } else {
        let (path, idx) = split_location(location)?;
        let path = PathBuf::from(crate::localized::expand_env(path.trim().trim_matches('"')));
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "svg" => {
                crate::pkgverbs::load_icon(&crate::pkgverbs::IconSpec { path, index: None }, px)
            }
            "png" | "jpg" | "jpeg" | "bmp" | "webp" | "gif" | "tif" | "tiff" => {
                crate::pkgverbs::load_icon(&crate::pkgverbs::IconSpec { path, index: None }, px)
            }
            _ => crate::dock::icons::extract_resource(&path, idx, px),
        }
    }?;
    let fitted = crate::dock::icons::fit_square(&bgra, 16);
    Some(ShellIcon {
        width: fitted.width,
        height: fitted.height,
        bgra: fitted.data,
        monochrome: false,
    })
}

/// `C:\…\app.exe,-2` → (`C:\…\app.exe`, -2); `C:\…\app.png` → (path, 0). The icon location's
/// last comma is the resource index only when what follows parses as a number.
fn split_location(location: &str) -> Option<(&str, i32)> {
    let s = location.trim();
    if s.is_empty() {
        return None;
    }
    match s.rfind(',') {
        Some(i) if s[i + 1..].trim().parse::<i32>().is_ok() => {
            Some((&s[..i], s[i + 1..].trim().parse().unwrap_or(0)))
        }
        _ => Some((s, 0)),
    }
}

/// The package family and the logo file of an icon location as `IAssocHandler` gives it for a
/// packaged app: `@{Microsoft.Paint_11.2609.441.0_x64__8wekyb3d8bbwe?ms-resource://Microsoft.Paint/Files/Assets/PaintAppList.png}`
/// gives (`Microsoft.Paint_8wekyb3d8bbwe`, `Assets/PaintAppList.png`). `None` for a program's.
fn package_icon_file(location: &str) -> Option<(String, String)> {
    let inner = location.strip_prefix("@{")?.strip_suffix('}')?;
    let (full_name, resource) = inner.split_once('?')?;
    let parts: Vec<&str> = full_name.split('_').collect();
    let [name, _, _, _, publisher] = parts[..] else {
        return None;
    };
    let path = resource.strip_prefix("ms-resource://")?;
    let at = path.to_ascii_lowercase().find("/files/")?;
    let file = &path[at + "/files/".len()..];
    (!name.is_empty() && !publisher.is_empty() && !file.is_empty())
        .then(|| (format!("{name}_{publisher}"), file.to_string()))
}

/// The extension (".glb") "Open with" lists apps for: the items' own, when they all have the
/// same one. `None` for a folder's background or mixed types (the menu then offers only the
/// chooser).
pub fn ext_for_items(items: &[PathBuf]) -> Option<String> {
    let ext = |p: &Path| {
        p.extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
    };
    let first = ext(items.first()?)?;
    items
        .iter()
        .all(|p| ext(p).as_ref() == Some(&first))
        .then_some(first)
}

/// Opens `items` with the handler named `name` for `ext`: re-enumerates the handlers on the
/// calling thread (a shell STA, so the data object and the `Invoke` are on one apartment),
/// finds the one by the name the menu showed, and invokes it with the items' data object, as
/// Explorer invokes its "Open with" rows. Errors when no handler has that name any more.
///
/// The data object is the shell's own for the items (the one a folder's `GetUIObjectOf` gives,
/// carrying `CF_HDROP` and the shell formats), via [`crate::ctxmenu::data_object_for`]: the
/// same object the classic menu was built from, so what opens here is what Explorer's row
/// opens. (The probe confirmed `Invoke` accepts it; earlier `E_INVALIDARG`s were the probe's
/// forward-slash paths, which `SHParseDisplayName` rejects — selections here carry backslashes.)
pub fn invoke(ext: &str, name: &str, items: &[PathBuf]) -> anyhow::Result<()> {
    crate::shell::ensure_com();
    let handler = find_handler(ext, name)
        .ok_or_else(|| anyhow::anyhow!("no handler named {name:?} for {ext}"))?;
    let data = crate::ctxmenu::data_object_for(items)?;
    unsafe { handler.Invoke(Some(&data)) }?;
    Ok(())
}

fn find_handler(ext: &str, name: &str) -> Option<IAssocHandler> {
    for filter in [ASSOC_FILTER_RECOMMENDED, ASSOC_FILTER_NONE] {
        let Ok(en) = (unsafe {
            windows::Win32::UI::Shell::SHAssocEnumHandlers(
                &windows::core::HSTRING::from(ext),
                filter,
            )
        }) else {
            continue;
        };
        loop {
            let mut h: [Option<IAssocHandler>; 1] = [None];
            let mut n = 0u32;
            if unsafe { en.Next(&mut h, Some(&mut n)) }.is_err() || n == 0 {
                break;
            }
            let Some(h) = h[0].take() else { break };
            if handler_text(&h, |h| unsafe { h.GetUIName() }) == name {
                return Some(h);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{ext_for_items, package_icon_file, split_location};
    use std::path::PathBuf;

    #[test]
    fn an_extension_is_the_items_own_when_they_all_share_it() {
        assert_eq!(
            ext_for_items(&[PathBuf::from(r"C:\a\b.GLB")]).as_deref(),
            Some(".glb")
        );
        assert_eq!(
            ext_for_items(&[PathBuf::from(r"C:\a\b.glb"), PathBuf::from(r"C:\a\c.glb")]).as_deref(),
            Some(".glb")
        );
        assert_eq!(
            ext_for_items(&[PathBuf::from(r"C:\a\b.glb"), PathBuf::from(r"C:\a\c.mkv")]),
            None
        );
        assert_eq!(ext_for_items(&[PathBuf::from(r"C:\a\b")]), None);
        assert_eq!(ext_for_items(&[]), None);
    }

    #[test]
    fn a_location_splits_at_its_numeric_index_only() {
        assert_eq!(split_location(r"C:\app.exe,-2"), Some((r"C:\app.exe", -2)));
        assert_eq!(split_location(r"C:\app.png"), Some((r"C:\app.png", 0)));
        assert_eq!(split_location(""), None);
        assert_eq!(split_location("   "), None);
    }

    #[test]
    fn a_package_location_gives_its_family_and_logo_file() {
        let loc = "@{Microsoft.Paint_11.2609.441.0_x64__8wekyb3d8bbwe?ms-resource://Microsoft.Paint/Files/Assets/PaintAppList.png}";
        assert_eq!(
            package_icon_file(loc),
            Some((
                "Microsoft.Paint_8wekyb3d8bbwe".into(),
                "Assets/PaintAppList.png".into()
            ))
        );
        assert_eq!(package_icon_file(r"C:\Program Files\app.exe"), None);
        assert_eq!(package_icon_file("@{odd}"), None);
    }
}
