# Privacy Policy (`RustyFiles Community Enhanced`)

> **Independent Fork Scope & Upstream Attribution**  
> Adapted from the original privacy policy of [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) (`MIT License`, Copyright (c) 2026 **Özer Güzel**).  
> This document describes the runtime privacy behavior of **RustyFiles Community Enhanced (`rustyfiles-ce`)**, an independent, unofficial open-source fork.

---

## 1. Core Privacy Posture

**RustyFiles Community Enhanced** has **no telemetry, no analytics, no automatic crash uploads, and no user accounts**. It does not collect or transmit information about you, your files, or your search queries.

Unlike upstream `rustyfiles`, this community fork additionally enforces **fail-closed offline defaults**:
- **Automatic background update checks are disabled** (`auto_update = false`, no pinned remote update feed).
- **Automatic background add-on / icon-theme catalogue checks are disabled** (`addons_auto_update = false`; remote catalogues are fetched only if you explicitly click to load them in `Settings › Add-ons`).
- **HyperSearch web search and browser-bookmark profile reads are off by default** (`web_search = Off`, `quick_search_bookmarks = false`).

---

## 2. Strict Portable Mode Isolation (`.portable`)

When `.portable` is present beside `current\rustyfiles.exe`:
- **Zero Cross-Profile Auto-Import on First & Subsequent Launches**: Starting with an empty `data\` directory **never** reads, copies, or migrates settings, logs, tags, bookmarks, or history from `%APPDATA%\rustyfiles`, `%LOCALAPPDATA%\rustyfiles`, `%LOCALAPPDATA%\RustyFilesCE`, or adjacent sibling `.portable` folders. Importing settings requires explicit user action (`Settings › Import`).
- **Confined Writable State**: Settings (`settings.toml`), logs (`rustyfiles.log`, `crash.log`), local name indexes (`index\`), thumbnail caches, and crash-recovery journals (`.jrn`) are written strictly under `<portable_root>\data\`.
- **Host Profile Hygiene**: Portable Mode does not probe or modify host HKCU Default File Manager / Open-Save Dialog COM registrations on startup, does not scrape host `%APPDATA%\Microsoft\Windows\Recent` or `%LOCALAPPDATA%\Dropbox\info.json` automatically, and strips `search_history` when saving `settings.toml`.

---

## 3. Optional User-Initiated Network Connections

No network connections are made unless explicitly initiated or enabled by the user:

| Feature | Trigger Condition | Data Transmitted | Default State |
|---|---|---|---|
| **Everything Search (`WM_COPYDATA` IPC)** | Local desktop IPC only when `Everything` is running under the same user session | Local Win32 window message (`0` TCP / `0` UDP sockets) | `Automatic` (strictly local, zero network) |
| **Add-on / Theme Catalogue (`raw.githubusercontent.com`)** | Explicit user click to browse/install in `Settings › Add-ons` | Standard HTTPS `GET` for `addons.json` / `themes.json` or selected package | **Off until clicked** (`addons_auto_update = false`) |
| **Dock Weather (`api.open-meteo.com`)** | Only if experimental Dock is enabled AND a city or location is configured | Configured city name or rounded coordinates | **Off** (`dock_enabled = false`) |
| **HyperSearch Web Search** | Only if a web search engine is enabled in Settings and selected | Typed query opened in your default browser | **Off** (`WebSearch::Off`) |
| **Ferry Local Network Transfer** | Only if Ferry is explicitly turned on in Settings | LAN peer discovery and user-selected files | **Off** (`ferry_enabled = false`) |
| **External Links & Network Shares** | Clicking documentation links or opening SMB/FTP/SFTP paths | Standard browser navigation or user-authenticated share connection | User-initiated only |

When you explicitly connect to a third-party service (such as GitHub or Open-Meteo), that service's own privacy policy governs the request.
