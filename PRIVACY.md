# Privacy Policy (`RustyFiles Community Enhanced`)

> **Independent Fork Scope & Upstream Attribution**  
> Adapted from the original privacy policy of [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) (`MIT License`, Copyright (c) 2026 **Özer Güzel**).  
> This document describes the runtime privacy behavior of **RustyFiles Community Enhanced (`rustyfiles-ce` `v1.3.0-ce.2` Portable Beta)**, an independent, unofficial open-source fork.

---

## 1. Core Privacy Posture

**RustyFiles Community Enhanced** has **no telemetry, no analytics, no automatic crash uploads, and no user accounts**. It does not collect or transmit information about you, your files, or your search queries.

Unlike upstream `rustyfiles`, this community fork additionally enforces **opt-in offline defaults**:
- **Automatic background update checks are disabled by default** (`auto_update = false`); checking for updates is explicit and manual only.
- **Automatic background add-on / icon-theme catalogue checks are disabled** (`addons_auto_update = false`; remote catalogues are fetched only if you explicitly click to load them in `Settings › Add-ons`).
- **HyperSearch web search and browser-bookmark profile reads are off by default** (`web_search = Off`, `quick_search_bookmarks = false`).

---

## 2. Portable Mode Isolation (`.portable`)

When `.portable` is present beside `current\rustyfiles.exe` (and started via `Launch_RustyFiles_Portable.cmd` or `current\rustyfiles-launcher.exe`):
- **No Automatic Cross-Profile Import**: Starting with an empty `data\` directory does **not** read, copy, or migrate settings, logs, tags, bookmarks, or history from `%APPDATA%\rustyfiles`, `%LOCALAPPDATA%\rustyfiles`, `%LOCALAPPDATA%\RustyFilesCE`, or adjacent sibling `.portable` folders. Importing settings requires explicit user action (`Settings › Import`).
- **Confined Application-Owned Storage**: Settings (`settings.toml`), logs (`rustyfiles.log`, `crash.log`), local indexes (`index\`), thumbnail caches, archive preview temp files (`data\cache\archive_preview\`), and recovery records (`data\Recovery\`) are written under `<PortableRoot>\data\`. (By contrast, installed builds store recovery records under `%LOCALAPPDATA%\RustyFilesCE\Recovery\`.)
- **Host Profile Hygiene & Recovery Preservation**: Portable Mode skips startup HKCU Default File Manager / Open-Save Dialog COM registration probing, skips automatic host `Recent` / `Dropbox\info.json` scraping, and strips `search_history` when saving `settings.toml`. Privacy Reset (`Settings` or `--ce-privacy-reset`) preserves unresolved `.jrn`, `.rnj`, and `.rfaside.rec` records in `Recovery\`.
- **Windows-Managed Artifacts**: Note that this application does **not** claim an absolute OS "zero footprint." Standard Windows OS components (such as GPU shader caches, Explorer/MRU entries created when opening files through external apps, or Defender/Event Log entries) are managed by Windows outside application control.

---

## 3. Remote Transfers (`FTP` / `SFTP`) & Local Path Guards

- **Copy-Only Remote Move**: Remote Move operations never automatically delete local source files in this Portable Beta release. Clear Arabic and English notices inform you that the local source was preserved.
- **No Global `%TEMP%` Full-Content Upload Staging**: FTP/SFTP uploads stream directly from the open local file handle rather than copying full source files into global `%TEMP%`.
- **Local Resource Validation**: Imported settings and local theme resources reject UNC paths, extended UNC paths (`\\?\UNC\...`), device paths, relative paths, and redirected non-local targets before performing filesystem metadata reads where lexical checks apply.

---

## 4. Optional User-Initiated Network Connections

No network connections are made unless explicitly initiated or enabled by the user:

| Feature | Trigger Condition | Data Transmitted | Default State |
|---|---|---|---|
| **Everything Search (`WM_COPYDATA` IPC)** | Local desktop IPC only when user-installed `Everything` is running under the same user session | Local Win32 window message (`0` bundled Everything files) | `Automatic` (local only) |
| **Manual Update Check (`api.github.com`)** | Explicit user action only | HTTPS `GET` to check `byahmadammar/rustyfiles-ce` release tags (`1.3.0-ce.x` / `ce-1.3.0-beta.x`); never auto-downloads or executes unsigned binaries | **Off by default** (`auto_update = false`) |
| **Add-on / Theme Catalogue (`raw.githubusercontent.com`)** | Explicit user click in `Settings › Add-ons` | Standard HTTPS `GET` for selected catalogue or package | **Off until clicked** (`addons_auto_update = false`) |
| **Dock Weather (`api.open-meteo.com`)** | Only if experimental Dock is enabled AND a location is configured | Configured city name or rounded coordinates | **Off** (`dock_enabled = false`) |
| **HyperSearch Web Search** | Only if enabled in Settings and selected | Typed query opened in default browser | **Off** (`WebSearch::Off`) |
| **Ferry Local Network Transfer** | Only if explicitly turned on in Settings | LAN peer discovery and user-selected files | **Off** (`ferry_enabled = false`) |
| **External Links & Network Shares** | Clicking links or opening SMB/FTP/SFTP paths | Standard browser navigation or user-authenticated connection | User-initiated only |

When you explicitly connect to a third-party service, that service's own privacy policy governs the request.
