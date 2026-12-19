//! Settings > Eklentiler, the store: the add-ons rustyfiles can install (`addons.rs`), each with its version, licence and source, and Install,
//! Update and Remove. The list is read when the page is first shown (and with "Yeniden dene" after a failure); an install runs on a
//! thread of its own and says how far it is.
//!
//! UPDATES (the user, 2026-12-08: "addons'larda otomatik güncelleme, güncelleme denetleme"). The list is also read in the background,
//! half a minute after the start and then every six hours ([`start_checks`]). A newer version of an installed add-on is shown in the
//! status bar, where one click updates it; with "Eklentileri kendiliğinden güncelle" (off by default) it is installed by itself, once
//! HyperDownload is not downloading anything. An update stops the running add-on first and starts it again after ([`install_blocking`]),
//! so the new version is the one that runs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::*;

use gpui_kit::component::input::InputState;

use crate::addons::{self, AddonInfo, Manifest};
use crate::settings_view::{button, card};
use crate::t;
use crate::theme::Palette;
use crate::themes_market::{self, ThemeInfo, ThemeList};

/// An install or update under way: the bytes so far and in all, and its cancel switch.
struct Busy {
    done: Arc<AtomicU64>,
    total: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    manifest: Option<Result<Manifest, String>>,
    loading: bool,
    busy: HashMap<String, Busy>,
    /// The last thing that went wrong with an add-on (shown under it until the next try).
    errors: HashMap<String, String>,
    /// The themes of the store (`themes.json`), read when the page is first shown.
    themes: Option<Result<ThemeList, String>>,
    themes_loading: bool,
    /// The search box over the themes (made by [`ensure_search`]: an input needs a window) and what it was last read as.
    theme_search: Option<Entity<InputState>>,
    theme_search_lang: Option<crate::i18n::Lang>,
    theme_query: String,
    theme_filter: ThemeFilter,
    /// How many of the matches are on the page (a store of hundreds of themes shows [`THEMES_AT_FIRST`], then more on a click).
    theme_shown: usize,
    /// Each theme's name and author, folded, in the list's order: what the search looks in (made once when the list arrives).
    theme_hay: Vec<String>,
    /// Each add-on's logo once read (`None`: there is none, it could not be read: the card keeps its symbol).
    logos: HashMap<String, Option<Arc<RenderImage>>>,
    logo_loading: std::collections::HashSet<String>,
    /// The add-on whose row is open: its description, how it is used, its pictures, its buttons and its settings (one at a time).
    open: Option<String>,
    /// Each screenshot once read, with its width over its height (`None`: it could not be read), by its address.
    shots: HashMap<String, Option<(Arc<RenderImage>, f32)>>,
    shot_loading: std::collections::HashSet<String>,
    /// Add-ons whose "Check for updates" is reading the list now, and those it found up to date.
    checking: std::collections::HashSet<String>,
    up_to_date: std::collections::HashSet<String>,
    /// Community Enhanced privacy gate: external add-on/theme catalogs (`raw.githubusercontent.com`)
    /// are NEVER fetched automatically when opening Settings; requires an explicit user click.
    catalog_requested_by_user: bool,
}

/// Matches shown before "Show more", and what each click adds.
const THEMES_AT_FIRST: usize = 12;

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum ThemeFilter {
    #[default]
    All,
    Dark,
    Light,
}

impl ThemeFilter {
    /// A theme without a stated appearance is both.
    fn admits(self, appearance: Option<&str>) -> bool {
        match (self, appearance.map(str::trim)) {
            (ThemeFilter::All, _) | (_, None) | (_, Some("")) => true,
            (ThemeFilter::Dark, Some(a)) => a.eq_ignore_ascii_case("dark"),
            (ThemeFilter::Light, Some(a)) => a.eq_ignore_ascii_case("light"),
        }
    }
}

/// The indexes (into the list) of the themes that match the typed words (every word in the name or the author) and the filter.
fn matching_themes(
    list: &[ThemeInfo],
    hay: &[String],
    query: &str,
    filter: ThemeFilter,
) -> Vec<usize> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(rf_core::entry::fold_case)
        .collect();
    (0..list.len())
        .filter(|&i| {
            filter.admits(list[i].appearance.as_deref())
                && hay
                    .get(i)
                    .is_some_and(|h| words.iter().all(|w| h.contains(w.as_str())))
        })
        .collect()
}

/// The search box of the themes, made on first need (called by the settings page, which has the window).
pub fn ensure_search(window: &mut Window, cx: &mut App) {
    let active_lang = crate::i18n::active();
    if let Some(existing) = state(cx).theme_search.clone() {
        if state(cx).theme_search_lang != Some(active_lang) {
            state(cx).theme_search_lang = Some(active_lang);
            existing.update(cx, |s, cx| s.set_placeholder(t!("Tema ara"), window, cx));
        }
        return;
    }
    let e = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Tema ara")));
    // typing redraws the page (the box is not part of a view of its own)
    cx.observe(&e, |_, cx| cx.refresh_windows()).detach();
    let st = state(cx);
    st.theme_search = Some(e);
    st.theme_search_lang = Some(active_lang);
}

impl Global for State {}

fn state(cx: &mut App) -> &mut State {
    if !cx.has_global::<State>() {
        cx.set_global(State::default());
    }
    cx.global_mut::<State>()
}

fn load(cx: &mut App) {
    let st = state(cx);
    if st.loading {
        return;
    }
    st.loading = true;
    cx.spawn(async move |cx| {
        let got = cx
            .background_spawn(async { addons::fetch_manifest() })
            .await;
        cx.update(|cx| {
            let st = cx.global_mut::<State>();
            st.loading = false;
            st.manifest = Some(got);
            cx.refresh_windows();
        });
    })
    .detach();
}

/// What the add-on is for, in the user's language (the list's own words are English).
fn description(id: &str) -> Option<&'static str> {
    match id {
        "hyperdownload" => Some(t!(
            "İndirme yöneticisi: bir dosyayı birçok bağlantıyla birden indirir, duraklatılıp kaldığı yerden sürdürülür; torrent ve magnet bağlantılarını da indirir"
        )),
        "hypertask" => Some(t!(
            "Görev yöneticisi: çalışan işlemler, hizmetler ve işlemci, bellek, disk, ağ ve ekran kartı kullanımı"
        )),
        "inalterm" => Some(t!(
            "Terminal: bölünmüş paneller, dosya ağacı, HyperGlass ve Zed temaları"
        )),
        _ => None,
    }
}

/// What the add-on does, at length: our own words for our own add-ons (in the user's language), else the list's.
fn details(info: &AddonInfo) -> Option<String> {
    let own = match info.id.as_str() {
        "hyperdownload" => Some(t!(
            "Tarayıcının indirmelerini devralan indirme yöneticisi. Bir dosyayı birçok bağlantıya bölerek indirir; duraklatılan ya da kesilen indirme kaldığı yerden sürer. Torrent dosyalarını ve magnet bağlantılarını da indirir. İndirilenler rustyfiles'ın içinde, kendi sayfasında listelenir."
        )),
        "hypertask" => Some(t!(
            "Windows Görev Yöneticisi'nin yerine geçebilen görev yöneticisi: çalışan işlemleri ve hizmetleri listeler; işlemci, bellek, disk, ağ ve ekran kartı kullanımını gösterir."
        )),
        "inalterm" => Some(t!(
            "Bir terminal: panelleri bölünebilir, yanında bir dosya ağacı vardır; HyperGlass zeminini ve Zed temalarını kullanır."
        )),
        _ => None,
    };
    own.map(str::to_string)
        .or_else(|| info.description.clone())
        .or_else(|| info.summary.clone())
        .filter(|t| !t.trim().is_empty())
}

/// How the add-on is used once it is installed: our own words for our own add-ons, else the list's.
fn usage(info: &AddonInfo) -> Option<String> {
    let own = match info.id.as_str() {
        "hyperdownload" => Some(t!(
            "Kurulunca kenar çubuğuna HyperDownload satırı gelir; indirmeler orada görünür. Tarayıcıdan indirme alması için aşağıdaki tarayıcı uzantısını tarayıcınıza yükleyin. İndirme klasörünü ve sayfanın sekmede mi ayrı pencerede mi açılacağını aşağıdaki ayarlardan seçersiniz."
        )),
        "hypertask" => Some(t!(
            "Aç düğmesiyle ya da Başlat menüsünden başlatılır; isterseniz masaüstüne kısayolu konur. Aşağıdaki ayar açıkken Dock'un sağ tık menüsündeki ve Başlat'taki Görev Yöneticisi de HyperTask'ı açar."
        )),
        "inalterm" => Some(t!(
            "Aç düğmesiyle ya da Başlat menüsünden başlatılır. Kuruluyken rustyfiles'ın terminal seçiminde de yer alır: \"Terminalde aç\" komutu klasörü inalterm'de açabilir."
        )),
        _ => None,
    };
    own.map(str::to_string)
        .or_else(|| info.usage.clone())
        .filter(|t| !t.trim().is_empty())
}

/// The row's one line: our own words for our own add-ons, else the list's.
fn summary(info: &AddonInfo) -> String {
    description(&info.id)
        .map(str::to_string)
        .or_else(|| info.summary.clone())
        .unwrap_or_default()
}

/// A screenshot of an add-on, read in the background the first time its row is opened: the web first, then the copy kept on disk.
/// `None` until it has come, and for good when neither has it (the strip then leaves it out).
fn shot(url: &str, cx: &mut App) -> Option<(Arc<RenderImage>, f32)> {
    let st = state(cx);
    if let Some(got) = st.shots.get(url) {
        return got.clone();
    }
    if !url.starts_with("https://") || !st.shot_loading.insert(url.to_string()) {
        return None;
    }
    let url = url.to_string();
    cx.spawn(async move |cx| {
        let from = url.clone();
        let got = cx.background_spawn(async move { read_shot(&from) }).await;
        cx.update(|cx| {
            let st = state(cx);
            st.shot_loading.remove(&url);
            st.shots.insert(url, got);
            cx.refresh_windows();
        });
    })
    .detach();
    None
}

/// The height a screenshot is drawn at in the opened row.
const SHOT_H: f32 = 180.;

/// Where a screenshot is kept: beside the add-ons, by the SHA-256 of its address (an address is no file name).
fn shot_path(url: &str) -> Option<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let name: String = Sha256::digest(url.as_bytes())
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(addons::root()?.join("shots").join(name))
}

/// Reads a screenshot from the web (and keeps it), else the kept copy. Runs off the interface thread.
fn read_shot(url: &str) -> Option<(Arc<RenderImage>, f32)> {
    let path = shot_path(url);
    let fresh = addons::read_source_max(url, 8 << 20)
        .ok()
        .filter(|b| decode_shot(b).is_some());
    if let (Some(bytes), Some(path)) = (&fresh, &path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, bytes);
    }
    let bytes = fresh.or_else(|| path.and_then(|p| std::fs::read(p).ok()))?;
    decode_shot(&bytes)
}

/// A screenshot's picture at twice its drawn height (for a 2x screen), with its width over its height. A picture from the web is
/// decoded with the decoder's limits on and refused beyond 8192 px a side. Pure.
fn decode_shot(bytes: &[u8]) -> Option<(Arc<RenderImage>, f32)> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    if img.width() == 0 || img.height() == 0 {
        return None;
    }
    let ratio = img.width() as f32 / img.height() as f32;
    let h = (SHOT_H as u32 * 2).min(img.height());
    let w = ((h as f32 * ratio).round() as u32).max(1);
    let mut buf = img
        .resize_exact(w, h, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    crate::icon_theme::to_bgra(buf.as_mut());
    Some((
        Arc::new(RenderImage::new(vec![image::Frame::new(buf)])),
        ratio,
    ))
}

/// Installs or updates `info` with the add-on stopped for it. HyperDownload, when it runs, is asked to end (it saves its list of
/// downloads and takes them up again when it starts), the new version goes in beside the old one, and it is started again when it was
/// running. Before this an update left the old version running until the next start of the PC or of the add-on. Blocking.
pub(crate) fn install_blocking(
    info: &AddonInfo,
    progress: &dyn Fn(u64, u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let hd = info.id == crate::hyperdownload::ID;
    let was_running = hd
        && addons::installed(&info.id).is_some()
        && crate::hyperdownload::running().is_some_and(|rpc| {
            let _ = rpc.call("aria2.shutdown", vec![]);
            true
        });
    if was_running {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < until && crate::hyperdownload::running().is_some() {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
    let r = addons::install(info, progress, cancelled).map(|_| ());
    // HyperDownload: the browsers learn where its host is
    if r.is_ok() && hd {
        crate::hyperdownload::register_host();
    }
    // (after a failed update too: the old version is still the installed one)
    if was_running {
        let _ = crate::hyperdownload::connect();
    }
    r
}

/// Whether a list of downloads (HyperDownload's `aria2.tellActive`) has one still downloading. A torrent that is complete and only
/// seeds does not count. Pure.
fn downloading(active: &[serde_json::Value]) -> bool {
    let num = |v: &serde_json::Value| {
        v.as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| v.as_u64())
            .unwrap_or(0)
    };
    active.iter().any(|d| {
        let total = num(&d["totalLength"]);
        total == 0 || num(&d["completedLength"]) < total
    })
}

/// Whether HyperDownload is downloading something now. Blocking.
fn hd_busy() -> bool {
    crate::hyperdownload::running()
        .and_then(|rpc| rpc.call("aria2.tellActive", vec![]).ok())
        .and_then(|v| v.as_array().cloned())
        .is_some_and(|list| downloading(&list))
}

/// The installed add-ons the list has a newer version of, for this processor.
fn updates_in(m: &Manifest) -> Vec<AddonInfo> {
    m.addons
        .iter()
        .filter(|i| {
            i.file().is_some()
                && addons::installed(&i.id).is_some_and(|h| addons::newer(&i.version, &h.version))
        })
        .cloned()
        .collect()
}

/// The updates the last background check found, until they are installed (the status bar offers them).
static WAITING: std::sync::Mutex<Vec<AddonInfo>> = std::sync::Mutex::new(Vec::new());

/// The first add-on update waiting, as "HyperDownload 0.3.0", for the status bar.
pub fn update_waiting() -> Option<String> {
    WAITING
        .lock()
        .ok()?
        .first()
        .map(|i| format!("{} {}", i.name, i.version))
}

/// Community Enhanced Edition disables unsolicited background network polling (`raw.githubusercontent.com`)
/// for add-on manifests at startup (30 s / every 6 h). Add-on and theme catalogs are fetched only
/// when the user explicitly clicks "Load catalog" or "Check for updates" in Settings.
pub fn start_checks(_cx: &mut App) {}

/// The status bar's click: every waiting update is installed.
pub fn update_waiting_now(cx: &mut App) {
    let list = WAITING.lock().map(|w| w.clone()).unwrap_or_default();
    for info in list {
        update_now(info, cx);
    }
}

/// Updates one add-on with a card in the Status Center that shows the download.
fn update_now(info: AddonInfo, cx: &mut App) {
    if state(cx).busy.contains_key(&info.id) {
        return;
    }
    let title = format!(
        "{} {} {}",
        t!("Eklenti güncelleniyor:"),
        info.name,
        info.version
    );
    let id = info.id.clone();
    let on_done: crate::status_center::OnDone = Box::new(move |ok, cx: &mut App| {
        if ok {
            if let Ok(mut w) = WAITING.lock() {
                w.retain(|i| i.id != id);
            }
        }
        cx.refresh_windows();
    });
    crate::status_center::start_with_id(
        cx,
        title,
        move |t| {
            let progress = |done: u64, total: u64| {
                (t.on_progress)((total / 1024) as u32, (done / 1024) as u32, None)
            };
            install_blocking(&info, &progress, &|| t.cancel.load(Ordering::Relaxed))
                .map(|_| true)
                .map_err(|e| anyhow::anyhow!(e))
        },
        Some(on_done),
    );
}

fn install(info: AddonInfo, cx: &mut App) {
    let id = info.id.clone();
    let done = Arc::new(AtomicU64::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let total = info.file().map_or(0, |f| f.size);
    let st = state(cx);
    st.errors.remove(&id);
    st.busy.insert(
        id.clone(),
        Busy {
            done: done.clone(),
            total,
            cancel: cancel.clone(),
        },
    );
    // the page shows the progress: it is drawn again now and then while the install runs
    cx.spawn({
        let id = id.clone();
        async move |cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250))
                    .await;
                let going = cx.update(|cx| {
                    cx.refresh_windows();
                    cx.try_global::<State>()
                        .is_some_and(|s| s.busy.contains_key(&id))
                });
                if !going {
                    break;
                }
            }
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        let (d, c) = (done.clone(), cancel.clone());
        let installed_id = info.id.clone();
        let got = cx
            .background_spawn(async move {
                install_blocking(&info, &|n, _| d.store(n, Ordering::Relaxed), &|| {
                    c.load(Ordering::Relaxed)
                })
            })
            .await;
        cx.update(|cx| {
            if got.is_ok() {
                if let Ok(mut w) = WAITING.lock() {
                    w.retain(|i| i.id != installed_id);
                }
            }
            let st = cx.global_mut::<State>();
            st.busy.remove(&id);
            if let Err(e) = got {
                st.errors.insert(id, e);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Removes an add-on: its running program is ended first, off the interface thread.
///
/// WHY (discussions 825 and 827: "clicking the Remove button did nothing ... I had to manually open Task Manager, locate the process,
/// and end the task before I could remove it"). HyperDownload keeps running in the background after a download, and a browser keeps
/// its host started from the same folder while the extension is on; Windows does not delete a program that is running, so the folder
/// stayed and the button only showed an error under the card. The add-on is asked to end (HyperDownload's own shutdown call, which
/// saves its list), and whatever still runs from its folder a moment later is ended.
fn remove(id: String, cx: &mut App) {
    let task = cx.background_spawn({
        let id = id.clone();
        async move {
            if id == crate::hyperdownload::ID {
                crate::hyperdownload::unregister_host();
                if let Some(rpc) = crate::hyperdownload::running() {
                    let _ = rpc.call("aria2.shutdown", vec![]);
                }
            }
            if let Some(dir) = addons::dir_of(&id) {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while std::time::Instant::now() < until
                    && !rf_win::folder_procs::running_in(&dir).is_empty()
                {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                rf_win::folder_procs::end_in(&dir, std::time::Duration::from_secs(3));
            }
            addons::remove(&id)
        }
    });
    cx.spawn(async move |cx| {
        let got = task.await;
        let _ = cx.update(|cx| {
            let st = state(cx);
            match got {
                Ok(()) => {
                    st.errors.remove(&id);
                }
                Err(e) => {
                    st.errors.insert(
                        id,
                        format!("{}: {e}", t!("Kaldırılamadı (program açık olabilir)")),
                    );
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

fn open_url(url: String) {
    std::thread::spawn(move || {
        let _ = rf_win::shell::open(std::path::Path::new(&url));
    });
}

/// HyperDownload's folder for what the browsers hand it (HyperDownload issues 1 and 3). The browser's helper reads it from
/// `host.json`, written again at each change, so it holds from the next download on.
fn download_folder_card(p: &Palette, cx: &mut App) -> AnyElement {
    let s = cx.global::<crate::settings::Settings>();
    let custom = !s.hd_downloads.trim().is_empty();
    let shown = crate::hyperdownload::download_folder(s)
        .map(|d| d.display().to_string())
        .unwrap_or_default();
    card(
        p,
        L::FolderDown,
        t!("İndirme klasörü"),
        Some(shown.as_str()),
        h_flex()
            .gap_2()
            .children(custom.then(|| {
                button("hd-downloads-reset", p, t!("Varsayılan"), |_, cx| {
                    crate::settings::update(cx, |s| s.hd_downloads.clear());
                    // (off this thread: the registration waits a moment for the add-on's own)
                    let now = cx.global::<crate::settings::Settings>().clone();
                    cx.background_spawn(
                        async move { crate::hyperdownload::register_host_with(&now) },
                    )
                    .detach();
                })
            }))
            .child(button("hd-downloads", p, t!("Değiştir…"), |_, cx| {
                let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
                let title = t!("İndirmelerin klasörünü seçin");
                rf_win::sta::run(move |owner| {
                    let _ = tx.send(rf_win::dialogs::pick(
                        owner,
                        title,
                        rf_win::dialogs::Pick::Folder,
                    ));
                });
                cx.spawn(async move |cx| {
                    if let Ok(Some(path)) = rx.await {
                        let _ = cx.update(|cx| {
                            crate::settings::update(cx, |s| {
                                s.hd_downloads = path.to_string_lossy().into_owned()
                            });
                            let now = cx.global::<crate::settings::Settings>().clone();
                            cx.background_spawn(async move {
                                crate::hyperdownload::register_host_with(&now)
                            })
                            .detach();
                        });
                    }
                })
                .detach();
            }))
            .into_any_element(),
    )
}

/// The key of an add-on's browser extension in the page's state (what is busy, what went wrong).
fn extension_key(id: &str) -> String {
    format!("{id}-extension")
}

/// HyperDownload's browser extension, which is not in the browsers' stores yet and so is loaded by hand. What can be done for
/// the user is done here: the extension's folder is put ready (downloaded, checked against the list's SHA-256, in a place that
/// stays), its path is copied, and the browser is opened. The rest is theirs there (the extensions page, Developer mode, "Load
/// unpacked", paste): a browser lets no program add an extension for it, and Chrome does not even open `chrome://extensions`
/// when it is named on its command line (tried 2026-12-05: a new tab came up instead), so the card says the address to type.
///
/// WHY (Discord, 2026-12-04: "i can't load the unpacked extension", after choosing the repository's folder instead of the one
/// inside it; the user: "there is no way to install the extension in HyperDownload's settings").
fn extension_card(info: &AddonInfo, p: &Palette, cx: &mut App) -> Option<AnyElement> {
    info.extension.as_ref()?;
    let key = extension_key(&info.id);
    let busy = state(cx).busy.contains_key(&key);
    let error = state(cx).errors.get(&key).cloned();
    let mut desc = t!("Tarayıcının indirmelerini HyperDownload'a verir. Henüz mağazalarda değil, elle yüklenir: tarayıcınızın düğmesine basın (klasör hazırlanır, yolu panoya kopyalanır, tarayıcı açılır). Tarayıcıda adres çubuğuna chrome://extensions yazın (Edge: edge://extensions, Brave: brave://extensions), Geliştirici modunu açın, \"Paketlenmemiş öğe yükle\"ye basın ve klasör kutusuna yolu yapıştırın.").to_string();
    if let (Some(v), Some(dir)) = (
        addons::extension_version(&info.id),
        addons::extension_dir(&info.id),
    ) {
        desc.push('\n');
        desc.push_str(&format!(
            "{} {v} · {}",
            t!("Hazır olan sürüm:"),
            dir.display()
        ));
    }
    if let Some(e) = &error {
        desc.push('\n');
        desc.push_str(e);
    }
    let browsers = crate::hyperdownload::browsers();
    if browsers.is_empty() {
        desc.push('\n');
        desc.push_str(t!(
            "Chrome, Edge, Brave, Yandex Browser, Vivaldi ya da Opera bulunamadı."
        ));
    }
    let control: AnyElement = if busy {
        div()
            .text_sm()
            .text_color(p.text_secondary)
            .child(t!("Hazırlanıyor…"))
            .into_any_element()
    } else {
        let mut row = h_flex().gap_2();
        for b in browsers {
            let (info, exe) = (info.clone(), b.exe);
            row = row.child(button(
                SharedString::from(format!("hd-extension-{}", b.name)),
                p,
                b.name,
                move |_, cx| load_extension(info.clone(), exe.clone(), cx),
            ));
        }
        row.into_any_element()
    };
    Some(card(
        p,
        L::Puzzle,
        t!("Tarayıcı uzantısı"),
        Some(&desc),
        control,
    ))
}

/// A browser's button of [`extension_card`]: the folder ready (as it is when it already is this version's), its path on the
/// clipboard, the browser open.
fn load_extension(info: AddonInfo, exe: std::path::PathBuf, cx: &mut App) {
    let key = extension_key(&info.id);
    let st = state(cx);
    st.errors.remove(&key);
    st.busy.insert(
        key.clone(),
        Busy {
            done: Arc::new(AtomicU64::new(0)),
            total: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        },
    );
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let got = cx
            .background_spawn(async move {
                match (
                    addons::extension_version(&info.id),
                    addons::extension_dir(&info.id),
                ) {
                    (Some(v), Some(dir)) if v == info.version => Ok(dir),
                    _ => addons::install_extension(&info, &|| false),
                }
            })
            .await;
        cx.update(|cx| {
            let failed = match got {
                Ok(dir) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        dir.to_string_lossy().into_owned(),
                    ));
                    std::process::Command::new(&exe)
                        .spawn()
                        .err()
                        .map(|e| format!("{}: {e}", exe.display()))
                }
                Err(e) => Some(e),
            };
            let st = cx.global_mut::<State>();
            st.busy.remove(&key);
            if let Some(e) = failed {
                st.errors.insert(key, e);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// The symbol of an add-on's tile (the page had one picture for all of them).
/// The add-on's logo, read in the background the first time it is asked for: the web first (a new logo shows), then the copy kept
/// on disk (no connection). `None` until it has come, and for good when neither has it: the card shows [`symbol`] then.
fn logo(info: &AddonInfo, cx: &mut App) -> Option<Arc<RenderImage>> {
    let st = state(cx);
    if let Some(l) = st.logos.get(&info.id) {
        return l.clone();
    }
    let url = info.icon.clone().filter(|u| u.starts_with("https://"))?;
    if !st.logo_loading.insert(info.id.clone()) {
        return None;
    }
    let id = info.id.clone();
    cx.spawn(async move |cx| {
        let key = id.clone();
        let got = cx
            .background_spawn(async move { read_logo(&key, &url) })
            .await;
        cx.update(|cx| {
            let st = state(cx);
            st.logo_loading.remove(&id);
            st.logos.insert(id, got);
            cx.refresh_windows();
        });
    })
    .detach();
    None
}

/// Where an add-on's logo is kept: beside the add-ons, by its id and the address's kind of file.
fn logo_path(id: &str, url: &str) -> Option<std::path::PathBuf> {
    let ext = url
        .rsplit('.')
        .next()
        .filter(|e| matches!(e.to_ascii_lowercase().as_str(), "png" | "ico" | "svg"))
        .unwrap_or("png");
    Some(
        addons::root()?
            .join("logos")
            .join(format!("{id}.{}", ext.to_ascii_lowercase())),
    )
}

/// Reads the logo from the web (and keeps it), else the kept copy. Runs off the interface thread.
fn read_logo(id: &str, url: &str) -> Option<Arc<RenderImage>> {
    let path = logo_path(id, url);
    let fresh = addons::read_source_max(url, 2 << 20)
        .ok()
        .filter(|b| decode_logo(b, url).is_some());
    if let (Some(bytes), Some(path)) = (&fresh, &path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, bytes);
    }
    let bytes = fresh.or_else(|| path.and_then(|p| std::fs::read(p).ok()))?;
    decode_logo(&bytes, url)
}

/// A PNG, ICO or SVG's picture for the card (twice its 44 px, for a 2x screen). Pure.
fn decode_logo(bytes: &[u8], url: &str) -> Option<Arc<RenderImage>> {
    if url.to_ascii_lowercase().ends_with(".svg") {
        return crate::icon_theme::raster_svg_bytes(bytes, 88);
    }
    let img = image::load_from_memory(bytes).ok()?;
    let mut buf = img
        .resize(88, 88, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    crate::icon_theme::to_bgra(buf.as_mut());
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

/// Whether an add-on has settings of its own in rustyfiles (its card gets a "Settings" button).
fn has_settings(id: &str) -> bool {
    id == crate::hyperdownload::ID || id == "hypertask"
}

/// "Check for updates" on one add-on's card: the list is read again now, and the card says whether there is something newer.
fn check_one(id: String, cx: &mut App) {
    let st = state(cx);
    if !st.checking.insert(id.clone()) {
        return;
    }
    st.up_to_date.remove(&id);
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let got = cx
            .background_spawn(async { addons::fetch_manifest() })
            .await;
        cx.update(|cx| {
            let st = state(cx);
            st.checking.remove(&id);
            match got {
                Ok(m) => {
                    let newer = m.addons.iter().find(|i| i.id == id).is_some_and(|i| {
                        i.file().is_some()
                            && addons::installed(&id)
                                .is_some_and(|h| addons::newer(&i.version, &h.version))
                    });
                    if !newer {
                        st.up_to_date.insert(id.clone());
                    }
                    st.errors.remove(&id);
                    st.manifest = Some(Ok(m));
                }
                Err(e) => {
                    st.errors.insert(id, e);
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// The settings of an installed add-on, under the cards when its "Settings" button is on, and always while Settings' search reads
/// the pages (so they are found by name: an add-on's settings belong to the search only while it is installed).
fn addon_settings(
    id: &str,
    info: Option<&AddonInfo>,
    p: &Palette,
    cx: &mut App,
) -> Vec<AnyElement> {
    let mut out = Vec::new();
    match id {
        crate::hyperdownload::ID => {
            out.push(heading(p, t!("HyperDownload ayarları"), None));
            out.push(download_folder_card(p, cx));
            let own = cx.global::<crate::settings::Settings>().hd_own_window;
            out.push(card(
                p,
                L::PictureInPicture2,
                t!("İndirilenler ayrı pencerede açılsın"),
                Some(t!("Kenar çubuğundaki HyperDownload satırı, sayfayı sekme yerine kendi penceresinde açar")),
                crate::settings_view::switch("hd-own-window", p, own, move |_, cx| crate::settings::update(cx, |s| s.hd_own_window = !own)),
            ));
            if let Some(info) = info {
                out.extend(extension_card(info, p, cx));
            }
        }
        "hypertask" => {
            out.push(heading(p, t!("HyperTask ayarları"), None));
            let on = cx.global::<crate::settings::Settings>().dock_hypertask;
            out.push(card(
                p,
                L::Activity,
                t!("Windows Görev Yöneticisi yerine HyperTask'ı aç"),
                Some(t!("Dock'un sağ tık menüsündeki ve Başlat'taki Görev Yöneticisi, HyperTask kuruluysa onu açar (Ayarlar › Eklentiler). Kurulu değilse Windows'un Görev Yöneticisi eskisi gibi açılır.")),
                crate::settings_view::switch("addon-hypertask-dock", p, on, move |_, cx| crate::settings::update(cx, |s| s.dock_hypertask = !on)),
            ));
        }
        _ => {}
    }
    out
}

fn symbol(id: &str) -> L {
    match id {
        "hyperdownload" => L::CloudDownload,
        "hypertask" => L::Activity,
        "inalterm" => L::SquareTerminal,
        _ => L::Package,
    }
}

/// A button of a store card. `primary` is the card's one main action (accent filled); the others are quiet. Tab reaches it, and
/// the focus ring shows where it stands (the plain `button` has none).
fn action(
    id: impl Into<ElementId>,
    p: &Palette,
    label: impl Into<SharedString>,
    primary: bool,
    run: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let ring = p.text;
    let base = div()
        .id(id)
        .h(px(32.))
        .px_4()
        .flex()
        .items_center()
        .justify_center()
        .whitespace_nowrap()
        .rounded(crate::theme::RADIUS_SM)
        .border_1()
        .text_sm()
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(move |s| s.border_color(ring))
        .active(|s| s.opacity(0.8));
    let base = if primary {
        let accent = p.accent;
        base.bg(accent)
            .border_color(accent)
            .text_color(p.accent_text)
            .font_weight(FontWeight::MEDIUM)
            .hover(|s| s.opacity(0.9))
    } else {
        base.bg(p.hover)
            .border_color(p.border)
            .hover(|s| s.bg(p.pressed))
    };
    base.child(label.into())
        .on_click(move |_, window, cx| run(window, cx))
        .into_any_element()
}

/// The small pill of a card: who made it, "Installed", "Experimental".
pub(crate) fn pill(
    p: &Palette,
    icon: Option<L>,
    text: impl Into<SharedString>,
    tint: bool,
) -> AnyElement {
    let (fg, bg, line) = if tint {
        (p.accent, p.accent.opacity(0.14), p.accent.opacity(0.0))
    } else {
        (p.text_secondary, p.hover, p.border)
    };
    h_flex()
        .flex_shrink_0()
        .h(px(20.))
        .px(px(7.))
        .gap_1()
        .items_center()
        .rounded_full()
        .border_1()
        .border_color(line)
        .bg(bg)
        .text_size(px(11.))
        .text_color(fg)
        .whitespace_nowrap()
        .children(icon.map(|i| Icon::new(i).size(px(11.)).text_color(fg)))
        .child(text.into())
        .into_any_element()
}

/// The maker's badge: "rustyfiles" (accent) or "Community · author" (neutral).
pub(crate) fn maker_badge(p: &Palette, maker: addons::Maker, author: Option<&str>) -> AnyElement {
    match maker {
        addons::Maker::Rustyfiles => pill(p, Some(L::BadgeCheck), "rustyfiles", true),
        addons::Maker::Community => {
            let who = author.map(str::trim).filter(|a| !a.is_empty());
            let text = match who {
                Some(a) => format!("{} · {a}", t!("Topluluk")),
                None => t!("Topluluk").to_string(),
            };
            pill(p, Some(L::Users), text, false)
        }
    }
}

/// A store card's frame: it takes the width the grid gives it and the height of the tallest in its row.
pub(crate) fn tile(p: &Palette) -> Div {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_3()
        .p_4()
        .rounded(crate::theme::RADIUS)
        .bg(p.hover)
        .border_1()
        .border_color(p.border)
}

/// Cards in rows of `cols` of equal width. A row that is not full gets empty places, so the last card keeps the width of the others.
pub(crate) fn grid(cards: Vec<AnyElement>, cols: usize) -> AnyElement {
    let cols = cols.max(1);
    let mut rows = v_flex().w_full().gap_3();
    let mut it = cards.into_iter().peekable();
    while it.peek().is_some() {
        let mut row = h_flex().w_full().gap_3().items_stretch();
        for n in 0..cols {
            row = row.child(match it.next() {
                Some(c) => v_flex().flex_1().min_w_0().child(c).into_any_element(),
                None => div()
                    .id(SharedString::from(format!("grid-gap-{n}")))
                    .flex_1()
                    .min_w_0()
                    .into_any_element(),
            });
        }
        rows = rows.child(row);
    }
    rows.into_any_element()
}

/// How many cards fit in a row of the Settings pane: two, three when it is wide, one when it is narrow. A pane not measured yet gets two.
pub(crate) fn columns(cx: &mut App) -> usize {
    match crate::settings_view::content_width(cx) {
        w if w <= 0.0 => 2,
        w if w >= 900.0 => 3,
        w if w >= 560.0 => 2,
        _ => 1,
    }
}

/// A section's title, with the number of what it holds.
pub(crate) fn heading(p: &Palette, title: &str, note: Option<String>) -> AnyElement {
    h_flex()
        .pt_5()
        .pb_1()
        .gap_2()
        .items_baseline()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.to_string()),
        )
        .children(note.map(|n| div().text_xs().text_color(p.text_secondary).child(n)))
        .into_any_element()
}

/// A page's empty, loading or failed state: a symbol, what is the matter, what to do.
pub(crate) fn notice(
    p: &Palette,
    icon: L,
    title: &str,
    body: Option<&str>,
    control: Option<AnyElement>,
) -> AnyElement {
    v_flex()
        .w_full()
        .items_center()
        .gap_2()
        .px_4()
        .py_6()
        .rounded(crate::theme::RADIUS)
        .border_1()
        .border_color(p.border)
        .child(Icon::new(icon).size(px(24.)).text_color(p.text_tertiary))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text)
                .child(title.to_string()),
        )
        .children(body.map(|b| {
            div()
                .max_w(px(460.))
                .text_xs()
                .text_center()
                .text_color(p.text_secondary)
                .child(b.to_string())
        }))
        .children(control.map(|c| div().pt_1().child(c)))
        .into_any_element()
}

/// A download's progress: a thin bar under the card's words.
pub(crate) fn progress_bar(p: &Palette, fraction: Option<f32>) -> AnyElement {
    let track = div()
        .w_full()
        .h(px(4.))
        .rounded_full()
        .bg(p.border)
        .overflow_hidden();
    match fraction {
        Some(f) => track
            .child(
                div()
                    .h_full()
                    .rounded_full()
                    .bg(p.accent)
                    .w(relative(f.clamp(0.02, 1.0))),
            )
            .into_any_element(),
        // (size not known: a part of the bar stands for the work going on)
        None => track
            .child(div().h_full().rounded_full().bg(p.accent).w(relative(0.3)))
            .into_any_element(),
    }
}

/// One add-on's row of the store. Closed, it is one line: the logo, the name, who made it, what it is, where it stands. A click
/// opens it in place (one row at a time): what it does at length, how it is used, its pictures, its buttons, and its settings.
///
/// WHY A LIST THAT OPENS (the user, 2026-12-17; before it, Discord: "hyperdownload settings button goes nowhere"). The cards showed
/// every add-on at the same size with every button, and an add-on's settings opened under ALL the cards, a screen further down.
fn addon_row(info: &AddonInfo, p: &Palette, cx: &mut App) -> AnyElement {
    let id = info.id.clone();
    let have = addons::installed(&id);
    let busy = state(cx)
        .busy
        .get(&id)
        .map(|b| (b.done.load(Ordering::Relaxed), b.total, b.cancel.clone()));
    let error = state(cx).errors.get(&id).cloned();
    let available = info.file().is_some();
    let update = available
        && have
            .as_ref()
            .is_some_and(|h| addons::newer(&info.version, &h.version));
    let open = state(cx).open.as_deref() == Some(id.as_str());

    let mut badges = h_flex()
        .gap_1p5()
        .flex_shrink_0()
        .items_center()
        .child(maker_badge(p, info.maker(), info.author.as_deref()));
    if info.experimental {
        badges = badges.child(crate::settings_view::experimental_pill(p));
    }
    // the add-on's own logo when it has come (the web, or the copy kept for no connection), else our symbol for it
    let mark: AnyElement = match logo(info, cx) {
        Some(l) => img(l)
            .flex_shrink_0()
            .size(px(36.))
            .rounded(crate::theme::RADIUS_SM)
            .into_any_element(),
        None => div()
            .flex_shrink_0()
            .size(px(36.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(crate::theme::RADIUS_SM)
            .bg(p.accent.opacity(0.14))
            .child(Icon::new(symbol(&id)).size(px(18.)).text_color(p.accent))
            .into_any_element(),
    };
    let toggle = {
        let id = id.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let st = state(cx);
            st.open = if st.open.as_deref() == Some(id.as_str()) {
                None
            } else {
                Some(id.clone())
            };
            cx.refresh_windows();
        }
    };
    let ring = p.text;
    // (the part that opens the row: the buttons at its end are beside it, not inside it, so a press on one does not open or close)
    let head = h_flex()
        .id(SharedString::from(format!("addon-row-{id}")))
        .flex_1()
        .min_w_0()
        .gap_3()
        .items_center()
        .cursor_pointer()
        .tab_index(0)
        .rounded(crate::theme::RADIUS_SM)
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .focus_visible(move |s| s.border_color(ring))
        .child(
            Icon::new(if open {
                L::ChevronDown
            } else {
                L::ChevronRight
            })
            .size(px(14.))
            .text_color(p.text_tertiary),
        )
        .child(mark)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(info.name.clone()),
                        )
                        .child(badges),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .truncate()
                        .child(summary(info)),
                ),
        )
        .on_click(toggle);

    // where it stands, in a word, and the one thing to do next
    let mut stand = h_flex().flex_shrink_0().gap_2().items_center();
    if update {
        stand = stand.child(pill(
            p,
            Some(L::ArrowUp),
            format!("{} {}", t!("Yeni sürüm:"), info.version),
            true,
        ));
    } else if let Some(h) = &have {
        stand = stand.child(pill(
            p,
            Some(L::CircleCheck),
            format!("{} {}", t!("Kurulu"), h.version),
            false,
        ));
    }
    // (closed only: the opened row has every button at its foot)
    if busy.is_none() && !open {
        if update {
            let i = info.clone();
            stand = stand.child(action(
                SharedString::from(format!("addon-quick-update-{id}")),
                p,
                t!("Güncelle"),
                true,
                move |_, cx| install(i.clone(), cx),
            ));
        } else if have.is_none() && available {
            let i = info.clone();
            stand = stand.child(action(
                SharedString::from(format!("addon-quick-install-{id}")),
                p,
                t!("Kur"),
                true,
                move |_, cx| install(i.clone(), cx),
            ));
        }
    }

    let mut frame = v_flex()
        .w_full()
        .rounded(crate::theme::RADIUS)
        .bg(p.hover)
        .border_1()
        .border_color(if open {
            p.accent.opacity(0.5)
        } else {
            p.border
        })
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .p_3()
                .items_center()
                .child(head)
                .child(stand),
        );
    // a download shows on the closed row too
    if let Some((done, total, _)) = &busy {
        let fraction = (*total > 0).then(|| *done as f32 / *total as f32);
        frame = frame.child(div().px_3().pb_3().child(progress_bar(p, fraction)));
    }
    if let Some(e) = &error {
        frame = frame.child(
            div()
                .px_3()
                .pb_3()
                .text_xs()
                .text_color(p.danger)
                .child(e.clone()),
        );
    }
    if !open {
        return frame.into_any_element();
    }

    let mut meta = h_flex()
        .gap_x_3()
        .gap_y_1()
        .flex_wrap()
        .items_center()
        .text_xs()
        .text_color(p.text_tertiary);
    meta = meta
        .child(format!("v{}", info.version))
        .child(info.license.clone());
    if let Some(f) = info.file().filter(|f| f.size > 0) {
        meta = meta.child(format!("{:.1} MB", f.size as f64 / 1e6));
    }
    if !info.source.is_empty() {
        let source = info.source.clone();
        meta = meta.child(
            h_flex()
                .id(SharedString::from(format!("addon-source-{id}")))
                .gap_1()
                .items_center()
                .text_color(p.accent)
                .cursor_pointer()
                .tab_index(0)
                .hover(|s| s.underline())
                .child(
                    Icon::new(L::ExternalLink)
                        .size(px(11.))
                        .text_color(p.accent),
                )
                .child(t!("Kaynak kodu"))
                .on_click(move |_, _, _| open_url(source.clone())),
        );
    }
    if have.is_some() && !update && state(cx).up_to_date.contains(&id) {
        meta = meta.child(pill(p, Some(L::Check), t!("Güncel"), false));
    }

    let footer: AnyElement = match (&busy, &have) {
        (Some((done, total, cancel)), _) => {
            let (done, total, cancel) = (*done, *total, cancel.clone());
            let text = if total > 0 {
                format!(
                    "{} {}%",
                    t!("İndiriliyor"),
                    (done * 100 / total.max(1)).min(100)
                )
            } else {
                format!("{} {:.1} MB", t!("İndiriliyor"), done as f64 / 1e6)
            };
            let fraction = (total > 0).then(|| done as f32 / total as f32);
            v_flex()
                .gap_2()
                .child(progress_bar(p, fraction))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(div().text_sm().text_color(p.text_secondary).child(text))
                        .child(action(
                            SharedString::from(format!("addon-cancel-{id}")),
                            p,
                            t!("İptal"),
                            false,
                            move |_, _| cancel.store(true, Ordering::Relaxed),
                        )),
                )
                .into_any_element()
        }
        (None, Some(h)) => {
            let mut row = h_flex().gap_2().flex_wrap().items_center();
            // a program of its own (HyperTask): opened from here. It had no other way in (Discord, 2026-12-10: "I don't even know how
            // to start it"). HyperDownload is not: it runs in the background and its window is the app's Downloads page.
            let program = (id != crate::hyperdownload::ID)
                .then(|| addons::program(&id))
                .flatten();
            let can_open = program.is_some();
            if let Some(exe) = program {
                row = row.child(action(
                    SharedString::from(format!("addon-open-{id}")),
                    p,
                    t!("Aç"),
                    !update,
                    move |_, cx| {
                        // (the add-on takes rustyfiles' theme and language for its first frame: HyperTask's README)
                        let s = cx.global::<crate::settings::Settings>();
                        let theme = match s.theme {
                            crate::settings::ThemePref::System => "system",
                            crate::settings::ThemePref::Light => "light",
                            crate::settings::ThemePref::Dark => "dark",
                            crate::settings::ThemePref::Black => "black",
                        };
                        let args = [
                            "--theme".to_string(),
                            theme.to_string(),
                            "--lang".to_string(),
                            s.language.code().to_string(),
                        ];
                        let exe = exe.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = std::process::Command::new(&exe).args(&args).spawn() {
                                log::warn!("add-on: could not start {}: {e}", exe.display());
                            }
                        });
                    },
                ));
            }
            if update {
                let i = info.clone();
                row = row.child(action(
                    SharedString::from(format!("addon-update-{id}")),
                    p,
                    t!("Güncelle"),
                    true,
                    move |_, cx| install(i.clone(), cx),
                ));
            } else {
                // each add-on can be asked about now, apart from the background check every six hours
                let checking = state(cx).checking.contains(&id);
                let cid = id.clone();
                row = row.child(action(
                    SharedString::from(format!("addon-check-{id}")),
                    p,
                    if checking {
                        t!("Denetleniyor…")
                    } else {
                        t!("Güncellemeleri denetle")
                    },
                    false,
                    move |_, cx| check_one(cid.clone(), cx),
                ));
            }
            // a desktop shortcut, only when asked for (the Start menu entry is made on its own)
            if addons::can_add_desktop_link(&id) {
                let did = id.clone();
                row = row.child(action(
                    SharedString::from(format!("addon-desktop-{id}")),
                    p,
                    t!("Masaüstüne kısayol"),
                    false,
                    move |_, cx| {
                        let did = did.clone();
                        cx.spawn(async move |cx| {
                            let r = cx
                                .background_spawn(async move { addons::add_desktop_link(&did) })
                                .await;
                            if let Err(e) = r {
                                log::warn!("add-on: the desktop shortcut was not made: {e}");
                            }
                            cx.update(|cx| cx.refresh_windows());
                        })
                        .detach();
                    },
                ));
            }
            let _ = (h, can_open);
            let rid = id.clone();
            row.child(action(
                SharedString::from(format!("addon-remove-{id}")),
                p,
                t!("Kaldır"),
                false,
                move |_, cx| remove(rid.clone(), cx),
            ))
            .into_any_element()
        }
        (None, None) if available => {
            let i = info.clone();
            h_flex()
                .child(action(
                    SharedString::from(format!("addon-install-{id}")),
                    p,
                    t!("Kur"),
                    true,
                    move |_, cx| install(i.clone(), cx),
                ))
                .into_any_element()
        }
        (None, None) => div()
            .text_xs()
            .text_color(p.text_secondary)
            .child(t!("Bu işlemci için henüz bir sürümü yok."))
            .into_any_element(),
    };

    let part = |title: &str| {
        div()
            .pt_1()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text)
            .child(title.to_string())
    };
    let mut body = v_flex()
        .w_full()
        .gap_2()
        .px_4()
        .pb_4()
        .pt_3()
        .border_t_1()
        .border_color(p.border);
    if let Some(text) = details(info) {
        body = body.child(
            div()
                .max_w(px(720.))
                .text_sm()
                .text_color(p.text_secondary)
                .child(text),
        );
    }
    if let Some(text) = usage(info) {
        body = body.child(part(t!("Nasıl kullanılır"))).child(
            div()
                .max_w(px(720.))
                .text_sm()
                .text_color(p.text_secondary)
                .child(text),
        );
    }
    // its pictures, in a strip that scrolls sideways; one that could not be read is left out, one still coming holds its place
    let shots: Vec<AnyElement> = info
        .screenshots
        .iter()
        .filter(|u| u.starts_with("https://"))
        .enumerate()
        .filter_map(|(n, url)| {
            let known = state(cx).shots.contains_key(url);
            let frame = div()
                .flex_shrink_0()
                .h(px(SHOT_H))
                .rounded(crate::theme::RADIUS_SM)
                .border_1()
                .border_color(p.border)
                .overflow_hidden();
            match shot(url, cx) {
                Some((picture, ratio)) => {
                    let url = url.clone();
                    Some(
                        frame
                            .id(SharedString::from(format!("addon-shot-{id}-{n}")))
                            .w(px(SHOT_H * ratio))
                            .cursor_pointer()
                            .child(img(picture).size_full())
                            .on_click(move |_, _, _| open_url(url.clone()))
                            .into_any_element(),
                    )
                }
                None if known => None,
                None => Some(
                    frame
                        .w(px(SHOT_H * 16. / 9.))
                        .bg(p.pressed)
                        .into_any_element(),
                ),
            }
        })
        .collect();
    if !shots.is_empty() {
        body = body.child(part(t!("Ekran görüntüleri"))).child(
            h_flex()
                .id(SharedString::from(format!("addon-shots-{id}")))
                .w_full()
                .gap_2()
                .pb_1()
                .overflow_x_scroll()
                .children(shots),
        );
    }
    body = body.child(meta).child(div().pt_1().child(footer));
    // its settings, here with the rest of it (only while it is installed)
    if have.is_some() && has_settings(&id) {
        body = body.children(addon_settings(&id, Some(info), p, cx));
    }
    frame.child(body).into_any_element()
}

// ---------------------------------------------------------------- themes

/// One theme's card: its colours as a strip, its words, and the button for where it stands (Install, Apply, Remove).
fn theme_card(info: &ThemeInfo, p: &Palette, cx: &mut App) -> AnyElement {
    let key = theme_key(&info.id);
    let have = themes_market::installed(&info.id);
    let applied = have && cx.global::<crate::settings::Settings>().theme_folder == info.id;
    let busy = state(cx).busy.contains_key(&key);
    let error = state(cx).errors.get(&key).cloned();

    let colors: Vec<gpui_kit::Hsla> = info
        .colors
        .iter()
        .filter_map(|c| crate::themes::parse_hex(c))
        .collect();
    let strip = h_flex()
        .w_full()
        .h(px(52.))
        .rounded(crate::theme::RADIUS_SM)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .children(colors.into_iter().enumerate().map(|(n, c)| {
            // (the first colour is the theme's ground, so it gets the most of the strip)
            if n == 0 {
                div().h_full().flex_shrink_0().w(relative(0.5)).bg(c)
            } else {
                div().h_full().flex_1().bg(c)
            }
        }));

    let mut pills = h_flex()
        .gap_1p5()
        .flex_wrap()
        .items_center()
        .child(maker_badge(
            p,
            info.maker(),
            short_author(info.author.as_deref()).as_deref(),
        ));
    if applied {
        pills = pills.child(pill(p, Some(L::Check), t!("Uygulanıyor"), true));
    } else if have {
        pills = pills.child(pill(p, Some(L::CircleCheck), t!("Kurulu"), false));
    }

    let id = info.id.clone();
    let footer: AnyElement = if busy {
        div()
            .text_sm()
            .text_color(p.text_secondary)
            .child(t!("Hazırlanıyor…"))
            .into_any_element()
    } else if have {
        let (apply_id, remove_id) = (id.clone(), id.clone());
        let mut row = h_flex().gap_2().flex_wrap().items_center();
        if !applied {
            row = row.child(action(
                SharedString::from(format!("theme-apply-{id}")),
                p,
                t!("Uygula"),
                true,
                move |_, cx| {
                    let n = apply_id.clone();
                    crate::settings::update(cx, |s| s.theme_folder = n)
                },
            ));
        }
        row.child(action(
            SharedString::from(format!("theme-remove-{id}")),
            p,
            t!("Kaldır"),
            false,
            move |_, cx| remove_theme(remove_id.clone(), cx),
        ))
        .into_any_element()
    } else {
        let i = info.clone();
        h_flex()
            .child(action(
                SharedString::from(format!("theme-install-{id}")),
                p,
                t!("Kur"),
                true,
                move |_, cx| install_theme(i.clone(), cx),
            ))
            .into_any_element()
    };

    tile(p)
        .child(strip)
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(info.name.clone()),
                )
                .child(pills),
        )
        .child(
            div()
                .flex_1()
                .text_xs()
                .text_color(p.text_secondary)
                .child(info.description.clone()),
        )
        .child(
            div()
                .text_xs()
                .text_color(p.text_tertiary)
                .child(format!("v{}", info.version)),
        )
        .children(error.map(|e| div().text_xs().text_color(p.danger).child(e)))
        .child(footer)
        .into_any_element()
}

/// A long author line ("A, B, C") would push the card's badge past its edge: at most 26 characters, with "…".
fn short_author(a: Option<&str>) -> Option<String> {
    let a = a?.trim();
    Some(if a.chars().count() > 26 {
        format!("{}…", a.chars().take(25).collect::<String>().trim_end())
    } else {
        a.to_string()
    })
}

/// The key of a theme in the page's state (what is busy, what went wrong); an add-on's id never has a colon.
fn theme_key(id: &str) -> String {
    format!("theme:{id}")
}

fn load_themes(cx: &mut App) {
    let st = state(cx);
    if st.themes_loading {
        return;
    }
    st.themes_loading = true;
    cx.spawn(async move |cx| {
        let got = cx
            .background_spawn(async { themes_market::fetch_list() })
            .await;
        cx.update(|cx| {
            let st = cx.global_mut::<State>();
            st.themes_loading = false;
            st.theme_hay = match &got {
                Ok(l) => l
                    .themes
                    .iter()
                    .map(|t| {
                        rf_core::entry::fold_case(&format!(
                            "{} {}",
                            t.name,
                            t.author.as_deref().unwrap_or("")
                        ))
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
            st.themes = Some(got);
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Brings a theme into the themes folder, off the interface thread. It is not applied: that is the next click.
fn install_theme(info: ThemeInfo, cx: &mut App) {
    let key = theme_key(&info.id);
    let st = state(cx);
    st.errors.remove(&key);
    st.busy.insert(
        key.clone(),
        Busy {
            done: Arc::new(AtomicU64::new(0)),
            total: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        },
    );
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let id = info.id.clone();
        let got = cx
            .background_spawn(async move {
                let root = crate::themes::dir().ok_or("no folder for themes")?;
                themes_market::install_in(&root, &info, &|| false)
            })
            .await;
        cx.update(|cx| {
            // (a theme that is the one in use is read again: its colours may have changed)
            if got.is_ok() && cx.global::<crate::settings::Settings>().theme_folder == id {
                crate::themes::set("");
                crate::themes::set(&id);
            }
            let st = cx.global_mut::<State>();
            st.busy.remove(&key);
            if let Err(e) = got {
                st.errors.insert(key, e);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Removes a theme's folder; when it is the theme in use, the built-in look comes back first.
fn remove_theme(id: String, cx: &mut App) {
    if cx.global::<crate::settings::Settings>().theme_folder == id {
        crate::settings::update(cx, |s| s.theme_folder.clear());
    }
    let key = theme_key(&id);
    let task = cx.background_spawn(async move {
        let root = crate::themes::dir().ok_or("no folder for themes")?;
        themes_market::remove_in(&root, &id)
    });
    cx.spawn(async move |cx| {
        let got = task.await;
        let _ = cx.update(|cx| {
            let st = state(cx);
            match got {
                Ok(()) => {
                    st.errors.remove(&key);
                }
                Err(e) => {
                    st.errors.insert(key, e);
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// The search box and the Dark / Light / All choice over the store's themes.
fn theme_toolbar(
    p: &Palette,
    search: Option<&Entity<InputState>>,
    filter: ThemeFilter,
) -> AnyElement {
    let chip = |id: &'static str, label: &str, me: ThemeFilter| {
        let on = filter == me;
        div()
            .id(id)
            .h(px(28.))
            .px_3()
            .flex()
            .items_center()
            .rounded_full()
            .border_1()
            .border_color(if on { p.accent.opacity(0.0) } else { p.border })
            .bg(if on { p.accent.opacity(0.14) } else { p.hover })
            .text_xs()
            .text_color(if on { p.accent } else { p.text_secondary })
            .font_weight(if on {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .cursor_pointer()
            .tab_index(0)
            .hover(move |s| s.bg(if on { p.accent.opacity(0.2) } else { p.pressed }))
            .child(label.to_string())
            .on_click(move |_, _, cx| {
                let st = state(cx);
                st.theme_filter = me;
                st.theme_shown = THEMES_AT_FIRST;
                cx.refresh_windows();
            })
    };
    h_flex()
        .w_full()
        .flex_wrap()
        .gap_3()
        .items_center()
        .children(search.map(|e| {
            h_flex()
                .h(px(32.))
                .w(px(280.))
                .max_w_full()
                .px_2()
                .gap_1()
                .items_center()
                .rounded(crate::theme::RADIUS_SM)
                .bg(p.hover)
                .border_1()
                .border_color(p.border)
                .child(
                    Icon::new(L::Search)
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(p.text_secondary),
                )
                .child(crate::text_menu::input(e).appearance(false).cleanable(true))
        }))
        .child(
            h_flex()
                .gap_1p5()
                .child(chip("themes-all", t!("Tümü"), ThemeFilter::All))
                .child(chip("themes-dark", t!("Koyu"), ThemeFilter::Dark))
                .child(chip("themes-light", t!("Aydınlık"), ThemeFilter::Light)),
        )
        .into_any_element()
}

/// The Themes part of the page.
fn themes_section(p: &Palette, cols: usize, cx: &mut App) -> Vec<AnyElement> {
    if !state(cx).catalog_requested_by_user {
        return Vec::new();
    }
    if state(cx).themes.is_none() {
        load_themes(cx);
    }
    let list = state(cx).themes.clone();
    let mut out = Vec::new();
    match list {
        None => {
            out.push(heading(p, t!("Temalar"), None));
            out.push(notice(
                p,
                L::LoaderCircle,
                t!("Tema listesi okunuyor…"),
                None,
                None,
            ));
        }
        Some(Err(e)) => {
            out.push(heading(p, t!("Temalar"), None));
            out.push(notice(
                p,
                L::CircleAlert,
                t!("Tema listesi okunamadı"),
                Some(&e),
                Some(action(
                    "themes-retry",
                    p,
                    t!("Yeniden dene"),
                    true,
                    |_, cx| {
                        state(cx).themes = None;
                        load_themes(cx);
                    },
                )),
            ));
        }
        Some(Ok(list)) => {
            let total = list.themes.len();
            let search = state(cx).theme_search.clone();
            let query = search
                .as_ref()
                .map(|e| e.read(cx).value().trim().to_string())
                .unwrap_or_default();
            let (filter, shown) = {
                let st = state(cx);
                // (a new search starts at the first cards again)
                if query != st.theme_query {
                    st.theme_query = query.clone();
                    st.theme_shown = THEMES_AT_FIRST;
                }
                (st.theme_filter, st.theme_shown.max(THEMES_AT_FIRST))
            };
            let hits = matching_themes(&list.themes, &state(cx).theme_hay, &query, filter);
            let note = match total {
                0 => None,
                n if hits.len() == n => Some(n.to_string()),
                n => Some(format!("{} / {n}", hits.len())),
            };
            out.push(heading(p, t!("Temalar"), note));
            if list.themes.is_empty() {
                out.push(notice(
                    p,
                    L::Palette,
                    t!("Şu an kurulabilecek bir tema yok."),
                    Some(t!(
                        "Kendi temanızı Ayarlar › Görünüm › Tema klasörü'nden de kullanabilirsiniz."
                    )),
                    None,
                ));
            } else {
                out.push(theme_toolbar(p, search.as_ref(), filter));
                if hits.is_empty() {
                    out.push(notice(
                        p,
                        L::SearchX,
                        t!("Eşleşen tema yok"),
                        Some(t!(
                            "Başka bir ad ya da yapımcı yazın, ya da süzgeci Tümü yapın."
                        )),
                        None,
                    ));
                } else {
                    let cards: Vec<AnyElement> = hits
                        .iter()
                        .take(shown)
                        .map(|&i| theme_card(&list.themes[i], p, cx))
                        .collect();
                    out.push(grid(cards, cols));
                    if hits.len() > shown {
                        let more = hits.len() - shown;
                        out.push(
                            h_flex()
                                .w_full()
                                .justify_center()
                                .items_center()
                                .gap_3()
                                .pt_1()
                                .child(action(
                                    "themes-more",
                                    p,
                                    t!("Daha fazla göster"),
                                    false,
                                    |_, cx| {
                                        let st = state(cx);
                                        st.theme_shown =
                                            st.theme_shown.max(THEMES_AT_FIRST) + THEMES_AT_FIRST;
                                        cx.refresh_windows();
                                    },
                                ))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text_secondary)
                                        .child(format!("{shown} / {}", shown + more)),
                                )
                                .into_any_element(),
                        );
                    }
                }
            }
        }
    }
    out
}

pub fn page(p: &Palette, cx: &mut App) -> Vec<AnyElement> {
    // Settings' search reads every page: the installed add-ons' settings are found by name, the list from the web or not
    if crate::settings_view::collecting() {
        let manifest = state(cx).manifest.clone().and_then(Result::ok);
        let mut out = Vec::new();
        for id in [crate::hyperdownload::ID, "hypertask"] {
            if addons::installed(id).is_some() {
                let info = manifest
                    .as_ref()
                    .and_then(|m| m.addons.iter().find(|i| i.id == id).cloned());
                out.extend(addon_settings(id, info.as_ref(), p, cx));
            }
        }
        return out;
    }
    let intro_text = t!(
        "Eklentiler rustyfiles'a ayrı programlar olarak eklenir: yalnızca siz kurunca indirilir, rustyfiles'ın listesindeki parmak iziyle (SHA-256) denetlenir ve istediğiniz zaman kaldırılır."
    );
    let mut out: Vec<AnyElement> = vec![
        v_flex()
            .w_full()
            .pb_1()
            // (the page's title, "Eklenti mağazası", is the Settings shell's own)
            .child(if crate::rtl::has_rtl(intro_text) {
                crate::settings_view::rtl_multiline_block(
                    "addons-intro",
                    intro_text,
                    14.0,
                    21.0,
                    p.text_secondary,
                )
            } else {
                div()
                    .max_w(px(640.))
                    .text_sm()
                    .text_color(p.text_secondary)
                    .child(intro_text)
                    .into_any_element()
            })
            .into_any_element(),
    ];
    if !state(cx).catalog_requested_by_user {
        for id in [crate::hyperdownload::ID, "hypertask"] {
            if addons::installed(id).is_some() {
                out.extend(addon_settings(id, None, p, cx));
            }
        }
        out.push(notice(
            p,
            L::Package,
            t!("Eklenti mağazası"),
            Some(t!("Eklentiler rustyfiles'a ayrı programlar olarak eklenir: yalnızca siz kurunca indirilir, rustyfiles'ın listesindeki parmak iziyle (SHA-256) denetlenir ve istediğiniz zaman kaldırılır.")),
            Some(action("addons-load-catalog", p, t!("Güncellemeleri denetle"), true, |_, cx| {
                state(cx).catalog_requested_by_user = true;
                load(cx);
                load_themes(cx);
            })),
        ));
        return out;
    }
    if state(cx).manifest.is_none() {
        load(cx);
    }
    let st = state(cx);
    let manifest = match &st.manifest {
        None => {
            out.push(notice(
                p,
                L::LoaderCircle,
                t!("Eklenti listesi okunuyor…"),
                None,
                None,
            ));
            return out;
        }
        Some(Err(e)) => {
            let e = e.clone();
            out.push(notice(
                p,
                L::CircleAlert,
                t!("Eklenti listesi okunamadı"),
                Some(&e),
                Some(action(
                    "addons-retry",
                    p,
                    t!("Yeniden dene"),
                    true,
                    |_, cx| {
                        state(cx).manifest = None;
                        load(cx);
                    },
                )),
            ));
            return out;
        }
        Some(Ok(m)) => m.clone(),
    };
    let auto = cx.global::<crate::settings::Settings>().addons_auto_update;
    out.push(card(
        p,
        L::RefreshCw,
        t!("Eklentileri kendiliğinden güncelle"),
        Some(t!("Yeni sürüm çıkınca kendiliğinden kurulur; HyperDownload bir şey indiriyorsa indirme bitene kadar bekler. Kapalıyken yeni sürüm durum çubuğunda haber verilir.")),
        crate::settings_view::switch("addons-auto-update", p, auto, move |_, cx| crate::settings::update(cx, |s| s.addons_auto_update = !auto)),
    ));
    out.push(heading(
        p,
        t!("Eklentiler"),
        (!manifest.addons.is_empty()).then(|| manifest.addons.len().to_string()),
    ));
    if manifest.addons.is_empty() {
        out.push(notice(
            p,
            L::Package,
            t!("Şu an kurulabilecek bir eklenti yok."),
            Some(t!("Yeni eklentiler çıkınca burada görünür.")),
            None,
        ));
    }
    // a list: each add-on one row, opened in place for the rest of it (`addon_row`)
    let rows: Vec<AnyElement> = manifest
        .addons
        .iter()
        .map(|info| addon_row(info, p, cx))
        .collect();
    if !rows.is_empty() {
        out.push(v_flex().w_full().gap_2().children(rows).into_any_element());
    }
    let cols = columns(cx);
    out.extend(themes_section(p, cols, cx));
    let _ = v_flex;
    out
}

#[cfg(test)]
mod tests {
    use super::{ThemeFilter, ThemeInfo, decode_logo, downloading, has_settings, matching_themes};
    use serde_json::json;

    #[test]
    fn a_logo_is_read_from_an_svg_and_a_broken_file_keeps_the_symbol() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="red"/></svg>"#;
        assert!(decode_logo(svg, "https://x/icon.svg").is_some());
        assert!(
            decode_logo(b"not a picture", "https://x/icon.png").is_none(),
            "a broken download falls back to the symbol"
        );
    }

    #[test]
    fn every_listed_add_on_names_a_logo_and_the_ones_with_settings_have_the_button() {
        let list: crate::addons::Manifest =
            serde_json::from_slice(include_bytes!("../../../addons.json")).unwrap();
        for a in &list.addons {
            assert!(
                a.icon.as_deref().is_some_and(|u| u.starts_with("https://")),
                "{} has no logo",
                a.id
            );
        }
        assert!(
            has_settings("hyperdownload") && has_settings("hypertask") && !has_settings("inalterm")
        );
        assert!(
            !super::State::default().catalog_requested_by_user,
            "add-on/theme catalog fetch must be user-click opt-in"
        );
    }

    fn theme(name: &str, author: &str, appearance: Option<&str>) -> ThemeInfo {
        serde_json::from_value(json!({"id": name, "name": name, "author": author, "version": "1", "appearance": appearance,
                                       "file": {"url": "u", "sha256": "s"}}))
        .unwrap()
    }

    /// The store's search looks in name and author (every word, any case), the filter in the appearance; a theme that states none
    /// shows under both.
    #[test]
    fn the_theme_search_and_filter_pick_the_right_cards() {
        let list = vec![
            theme("Nord Ice", "Ann Lee", Some("dark")),
            theme("Paper", "Bo", Some("light")),
            theme("Plain", "Cy", None),
        ];
        let hay: Vec<String> = list
            .iter()
            .map(|t| {
                rf_core::entry::fold_case(&format!(
                    "{} {}",
                    t.name,
                    t.author.as_deref().unwrap_or("")
                ))
            })
            .collect();
        assert_eq!(
            matching_themes(&list, &hay, "", ThemeFilter::All),
            vec![0, 1, 2]
        );
        assert_eq!(
            matching_themes(&list, &hay, "", ThemeFilter::Dark),
            vec![0, 2]
        );
        assert_eq!(
            matching_themes(&list, &hay, "", ThemeFilter::Light),
            vec![1, 2]
        );
        assert_eq!(
            matching_themes(&list, &hay, "NORD lee", ThemeFilter::All),
            vec![0]
        );
        assert!(matching_themes(&list, &hay, "nord", ThemeFilter::Light).is_empty());
    }

    /// An automatic update waits while something downloads, not while a finished torrent seeds.
    #[test]
    fn only_unfinished_downloads_hold_an_update() {
        assert!(!downloading(&[]));
        assert!(!downloading(&[
            json!({"totalLength": "100", "completedLength": "100"})
        ]));
        assert!(downloading(&[
            json!({"totalLength": "100", "completedLength": "40"})
        ]));
        // a magnet still looking for its metadata has no size yet
        assert!(downloading(&[
            json!({"totalLength": "0", "completedLength": "0"})
        ]));
        assert!(downloading(&[
            json!({"totalLength": 100, "completedLength": 99})
        ]));
    }
}
