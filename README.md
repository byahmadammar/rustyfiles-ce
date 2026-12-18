# RustyFiles Community Enhanced (`rustyfiles-ce` `v1.3.0-ce.1`)

> **Independent, Unofficial MIT-Licensed Community Fork**  
> **RustyFiles Community Enhanced (`rustyfiles-ce`)** is an independent, unofficial open-source fork of [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) (`v1.3.0`, upstream commit `e8df0b4388445d16aad6bc0143b88ce3465b6105`), originally created by **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))** and distributed under the [MIT License](LICENSE).  
> This fork is **not** affiliated with, endorsed by, or maintained by the upstream author. Automatic background updates from upstream release feeds are intentionally disabled (`auto_update = false`, fail-closed) so official upstream installations and this community fork never silently overwrite one another. Please do **not** report fork-specific bugs or custom binary issues to the upstream repository.

---

## Overview (English)

**RustyFiles Community Enhanced (`v1.3.0-ce.1`)** builds on upstream RustyFiles `v1.3.0`'s multi-threaded Rust + Direct3D 11 GPUI architecture for Windows 11, focusing on **crash-safe file-operation integrity, least-privilege security defaults, coverage-aware local [Everything](https://www.voidtools.com/) IPC search with automatic Native Fallback, full Arabic (`العربية`) & mixed-BiDi DirectWrite rendering, and strict Portable Mode isolation**.

## نبذة بالعربية (Brief Arabic Overview)

<div dir="rtl" align="right">

**RustyFiles Community Enhanced (`v1.3.0-ce.1`)** هي نسخة مجتمعية مستقلة وغير رسمية (Fork) مرخّصة بموجب رخصة `MIT`، مبنية على الإصدار `v1.3.0` (`e8df0b43`) من مشروع [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) للمطوّر **Özer Güzel (`gelenmedya`)**.

تركّز هذه النسخة المحمولة (`Portable Edition`) لنظام Windows 11 على خمس ركائز أساسية دون أي اتصال خلفي بالشبكة:

- **سلامة نقل الملفات والتعافي من الأعطال (`rf-win`)**: تنفيذ عمليات النسخ والاستبدال عبر مجلدات مرحلية محمية (`.rfstage-*` بصلاحية `SE_DACL_PROTECTED`) مع تثبيت هوية الملفات عبر معرّفات `MFT` وسجلات تعافٍ متينة (`.jrn`) وحفظ تدفقات `NTFS` البديلة (`$DATA`).
- **بحث فوري آمن عبر `Everything` المحلي مع بديل تلقائي (`Native Fallback`)**: التكامل مع برنامج `Everything` المثبّت لدى المستخدم حصريًا عبر قناة `WM_COPYDATA` المحلية (`0` منافذ `TCP/UDP`) مع التحقق من التوقيع الرقمي (`WinVerifyTrust`) وصلاحيات المستخدم (`AccessCheck`)، والتحوّل التلقائي إلى `RustyFiles Native Search` في المجلدات غير المفهرسة دون تضمين أي ملفات تنفيذية خاصة بـ `Everything`.
- **دعم كامل للعربية واتجاه `RTL` عبر `DirectWrite`**: تفعيل واجهة `العربية` بالكامل، وتنسيق الفقرات والبطاقات متعددة الأسطر من اليمين إلى اليسار، وضبط علامات الاتجاه (`LRM`/`RLM`) لأسماء الملفات المختلطة مثل `تقرير_الأمان_2026.txt` والأقراص `قرص محلي (C:)`، مع تحذير `[!BiDi]` ضد محارف التمويه الاتجاهي.
- **مبدأ أقل الصلاحيات (`Least Privilege`) والعزل المحمول الصارم (`.portable`)**: تعطيل التحديث التلقائي الخلفي والميزات عالية المخاطر افتراضيًا، وحصر جميع الإعدادات والسجلات داخل مجلد `data\` المحلي دون كتابة أي بايت في `%APPDATA%\rustyfiles`.
- **إفصاح أمني صريح**: الملفات التنفيذية المجتمعية غير موقّعة بشهادة `Authenticode`؛ يُرجى التحقق دائمًا من بصمات `SHA-256` عبر ملف `SHA256.txt` قبل التشغيل أو البناء مباشرةً من المصدر باستخدام `--locked`.

</div>

---

## Key Enhancements Over Upstream `v1.3.0`

1. **Data-Integrity & Crash-Safe File Operations (`rf-win`)**
   - **Handle-Pinned Controlled Staging**: Cross-volume copies and replacements stage into `SE_DACL_PROTECTED` `.rfstage-*` directories using exclusive `FILE_SHARE_READ` handles (`OwnedPartHandle`) and handle-based `SetFileInformationByHandle(FileRenameInfo)` commits (`ReplaceIfExists = FALSE`).
   - **MFT Inode Verification Across `CopyFile2` & Resume**: Captures destination MFT `(volume_serial, file_index_high, file_index_low)` directly from `CopyFile2`'s open `hDestinationFile` handle on `COPYFILE2_CALLBACK_STREAM_STARTED`, rejecting pre-write and pre-commit path or junction substitutions without modifying unrelated files or attributes.
   - **Durable Crash-Recovery Journals**: Flushes `"T"` (owned partial), `"TR"` (partial relocation intent), `"RA"` (move-aside replacement backup), `"RC"` (replacement clear), and `"F"` (verified completion) records via `FlushFileBuffers` before mutating or deleting source/target state.
   - **NTFS Alternate Data Stream (`$DATA`) Preservation**: Enumerates and verifies named NTFS `$DATA` streams byte-for-byte across both handle-streamed and restartable transfers, retaining move sources intact whenever a destination filesystem (such as `FAT32`/`exFAT`) cannot preserve named streams.

2. **Hardened Local Everything Search (`WM_COPYDATA` IPC + Coverage-Aware Fallback)**
   - **Configurable Search Engine (`Settings › Search`)**: Select `Automatic` (default), `Everything`, or `RustyFiles Native Search` (enforced consistently across Omnibar search, Quick Search, and `Ctrl+G` Quick Jump).
   - **Strictly Local IPC (`0` Sockets)**: Queries a user-installed local [voidtools Everything](https://www.voidtools.com/) instance strictly over local `WM_COPYDATA` (`EVERYTHING_IPC_WNDCLASS`) with **zero** HTTP, ETP, FTP, or TCP/UDP sockets.
   - **Peer Authenticode, Caller-Token ACLs & Launch Re-Authorization**: Validates the Everything IPC window owner's executable path and specific Authenticode signature (`WSS_VERIFY_SPECIFIC` via `WinVerifyTrust`), enforces caller-token Windows ACL visibility (`AccessCheck`), and re-authorizes canonicalized paths at launch time across Quick Search and Dock Start-panel actions (`Open`, `Run as administrator`, `Open with`).
   - **Scope-Coverage Classification (`Complete` / `PartiallyIndexed` / `Unindexed`)**: Detects unindexed or partially indexed folders/drives and automatically falls back to (or case-insensitively merges with) RustyFiles Native Search while displaying a persistent provenance pill (`Everything · Ready` / `Native Fallback` / `Native`).
   - **Clean License Separation**: Zero Everything binaries (`Everything.exe`, `Everything*.dll`), SDK headers, or databases are bundled in this repository or its portable ZIP release.

3. **Arabic Localization, DirectWrite Multi-Line RTL & 4K Contrast (`rf-app`)**
   - **Complete Arabic UI (`العربية`)**: Unlocked `"ar"` in `Settings › Language` with verified DirectWrite connected-script shaping, completed `locales/ar.json` translations, and live search placeholder updates on locale switch.
   - **Multi-Line RTL Word-Wrapping & Mirrored Settings Cards**: Word-wraps multi-line RTL paragraphs and Settings card descriptions using GPUI `shape_line` measurements (`rtl_multiline_block`) so right-aligned Arabic paragraphs flow top-to-bottom without line-order inversion, paired with mirrored RTL card controls.
   - **DirectWrite `LRM`/`RLM` BiDi Reinforcement & Spoofing Defense**: Reinforces mixed Arabic/Latin filenames (`تقرير_الأمان_2026.txt`), drive labels (`قرص محلي (C:)`), and mixed technical messages with Unicode 1.1 strong directional marks (`\u{200E}` / `\u{200F}`) and directional isolates so extensions and drive letters stay unflipped, while stripping `U+202A..=U+202E` BiDi overrides and surfacing an explicit `[!BiDi]` warning badge.
   - **4K UHD Contrast Parity**: Tuned `Palette::text_tertiary` alpha across Light (`0.56`), Dark (`0.60`), and Pure Black (`0.58`) themes for WCAG 2.2 AA readability, with promotional/seasonal banners suppressed.

4. **Least-Privilege Defaults, Supply-Chain Hardening & Strict Portable Mode**
   - **Process DLL Search-Order Hardening**: Enforces `rf_win::dll_guard::harden_process_checked()` (`SetDllDirectoryW("")` + `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)`) at statement 1 across all 5 executables and `rustyfiles_dialog.dll`, paired with MSVC `/DELAYLOAD` link flags, static CRT (`+crt-static`), `--remap-path-prefix`, and `/PDBALTPATH:%_PDB%`.
   - **Fail-Closed Updater & Opt-In Catalogs**: Automatic background self-updating, background tray residency (`run_in_background = false`), and background add-on/icon-theme remote catalogue requests are disabled by default; vendored `velopack` is upgraded to `zip 9.9.0`.
   - **High-Risk Integrations Disabled by Default**: Local network sharing (`Ferry`), Windows Explorer default-handler takeover, Open/Save dialog COM registration, Shell Dock, `Seer` spacebar IPC, USB stop hotkey, and elevated Task Scheduler helpers are off by default and protected by typed HKCU Registry rollback baselines.
   - **Strict Portable Isolation**: Placing `.portable` beside `current\rustyfiles.exe` confines all settings, logs, index files, and `.jrn` crash-recovery journals to `<portable_root>\data\`, leaves `%APPDATA%\rustyfiles` completely untouched (`0` bytes written), and keeps typed search history in memory only.

---

## Screenshots (Captured in Isolated Offline Windows 11 Sandbox)

> All screenshots below were captured inside an offline, network-disabled **Windows 11 Sandbox** (`WDAGUtilityAccount`, `Networking=Disable`) using synthetic multilingual test files only (`0` personal or host files, `0` EXIF/text metadata chunks).

### 1. Arabic RTL Settings, Multi-Line Right-Aligned Paragraphs & Mirrored Cards
![Arabic RTL Settings and Mirrored Multi-Line Cards](docs/screenshots/01_arabic_settings_multiline_cards.png)

### 2. Live Multilingual Search via Local Everything `WM_COPYDATA` IPC (`Everything · جاهز`)
![Live Everything Local IPC Search in Arabic UI](docs/screenshots/03_live_ui_search_everything.png)

### 3. Automatic Native Fallback Inside Unindexed Folders (`البحث المحلي الاحتياطي`)
![Automatic Native Search Fallback for Unindexed Folders](docs/screenshots/04_live_ui_search_native_fallback.png)

### 4. Dark Mode Dual-Pane Archive Browsing (`.zip` & `.tar.gz` with Mixed Arabic/English Entries)
![Dark Mode Dual-Pane ZIP and TAR.GZ Archive Browsing](docs/screenshots/05_real_archive_opened_dual_pane_dark.png)

---

## Measured Benchmarks & Sandbox Verification Disclosures

All runtime measurements and automated regression suites below were executed on the verified `v1.3.0-ce.1` release binaries (source tree `c2cd78403de1c9493d24c95f95581fc9867fe561`, commit `04eb9bdc` / pre-rewrite build commit `9fba870e`) inside an offline **Windows 11 Sandbox** (`Windows 11 Build 26300`, `Networking=Disable`, `ClipboardRedirection=Disable`, `ProtectedClient=Enable`) hosted on:

- **CPU**: Intel Core i7-9750H (6 cores / 12 threads, 2.60 GHz)
- **RAM**: 16 GB DDR4
- **GPU**: NVIDIA GeForce GTX 1650 + Intel UHD 630 (Direct3D 11.1)
- **Storage**: 512 GB SATA SSD (NTFS guest volume)
- **Sandbox Virtual Display**: `1520 × 823` (target host panel: `3840 × 2160` 4K UHD)

### 1. Local Search Latency (`>= 2,250` Synthetic Multilingual Files)

Measured with live `WSS_VERIFY_SPECIFIC` Authenticode IPC peer verification and caller-token NTFS ACL (`AccessCheck`) filtering active across nested English, Arabic, mixed-BiDi, and CJK directories:

| Metric | Everything Local IPC (`Automatic`) | RustyFiles Native Walk (Fallback) | Notes |
|---|---:|---:|---|
| UI availability peek | **0.07 ms** (`71 µs`) | — | Non-blocking readiness check |
| Warm query latency (`p50`) | **1.87 ms** (`1,870 µs`) | **16.07 ms** (`16,068 µs`) | **~8.6× faster** warm median via Everything IPC |
| Warm query latency (`p95`) | **2.11 ms** (`2,107 µs`) | **16.36 ms** (`16,360 µs`) | Consistent ~2 ms tail latency |
| Cold multipage query (`>= 2,250` hits + `WinVerifyTrust`) | **777.6 ms** (`777,553 µs`) | **22.34 ms** (first targeted walk) | Includes first-call Authenticode peer signature check |
| Open TCP / UDP network sockets | **0 TCP / 0 UDP** | **0 TCP / 0 UDP** | Strictly local `WM_COPYDATA` / local filesystem I/O |

### 2. Portable Runtime Footprint & Regression Suite Coverage

| Metric | Measured Result |
|---|---:|
| Active GUI working set (Arabic UI + dual-pane archive browsing + preview pane) | **83.28 MB** |
| Direct3D 11.1 hardware device initialization | **~443 ms** (`exit_code = 0` on graceful `WM_CLOSE`) |
| External MSVC Redistributable DLLs required | **0** (statically linked CRT; OS `System32` DLLs only) |
| Host `%APPDATA%\rustyfiles` writes in Portable Mode | **0 bytes** (100% confined to `<portable_root>\data\`) |
| Isolated Windows Sandbox automated regression suites | **25 / 25 suites PASS** (`1,075` tests passed, `0` failed) |

> **Benchmark & Scope Disclosure**: Benchmark latencies vary with SSD queue depth, Windows Defender real-time scanning state, NTFS MFT size, and cold vs. warm OS file caches. Automated runtime QA was executed inside an offline Windows 11 Sandbox (`1520 × 823`, NTFS); Velopack installer/reboot `ShellGuard` flows, physical `FAT32`/`exFAT` removable media, laptop battery draw, and Standard-User-to-Elevated-Everything UIPI remain bounded outside disposable Sandbox runs (see [SECURITY.md](SECURITY.md) Section 4).

---

## Portable Edition Quick-Start & SHA-256 Verification Guide

No installation, registry modification, or Administrator privileges are required to run the Portable Edition:

```text
RustyFiles-CE-v1.3.0-Portable/
├── .portable                       # Enables strict Portable Mode isolation
├── Launch_RustyFiles_Portable.cmd  # Convenience launcher
├── data/                           # Empty on release; holds portable settings, logs & .jrn journals
├── current/
│   ├── rustyfiles.exe              # Main application
│   ├── directlook.exe              # Spacebar QuickLook-style preview helper
│   ├── rustyfiles_dialog.dll       # Optional Open/Save dialog COM DLL (off by default)
│   ├── rustyfiles-elevated.exe     # Optional admin helper (off by default)
│   ├── rustyfiles-launcher.exe     # Optional launcher helper
│   └── rustyfiles-shellguard.exe   # Optional shell guard helper
├── Build_Manifest.json
├── CHANGELOG.md
├── CONTRIBUTING.md
├── LICENSE
├── README.md
├── SECURITY.md
├── SHA256.txt
└── THIRD_PARTY_NOTICES.md
```

### Step 1 — Verify the Archive & Executable SHA-256 Checksums

Before extracting or launching any binary, verify the portable `.zip` digest against `RustyFiles-CE-v1.3.0-ce.1-win-x64-Portable.zip.sha256` and verify every extracted file against `SHA256.txt` using Windows PowerShell:

```powershell
# 1. Verify the downloaded Portable ZIP archive against its .zip.sha256 file
$expectedZip = (Get-Content .\RustyFiles-CE-v1.3.0-ce.1-win-x64-Portable.zip.sha256).Split(' ')[0].Trim()
$actualZip   = (Get-FileHash .\RustyFiles-CE-v1.3.0-ce.1-win-x64-Portable.zip -Algorithm SHA256).Hash
if ($actualZip -ieq $expectedZip) { "ZIP SHA-256 OK: $actualZip" } else { throw "ZIP HASH MISMATCH!" }

# 2. Inside extracted RustyFiles-CE-v1.3.0-Portable\, verify all 15 package files against SHA256.txt
Get-Content .\SHA256.txt | ForEach-Object {
    if ($_ -match '^([0-9a-fA-F]{64})\s+(.+)$') {
        $expected = $Matches[1]
        $relPath  = $Matches[2]
        $actual   = (Get-FileHash -LiteralPath $relPath -Algorithm SHA256).Hash
        if ($actual -ine $expected) { throw "MISMATCH: $relPath ($actual != $expected)" }
        "OK  $relPath"
    }
}
```

#### Verified `v1.3.0-ce.1` Binary SHA-256 Digests

> **Provenance Note**: The 6 release binaries below were compiled offline (`--release --locked --offline`) from verified source tree `c2cd78403de1c9493d24c95f95581fc9867fe561` (Stage 5B build commit `9fba870e`, embedded in `rustyfiles.exe --version`; identical bit-for-bit Git tree to rewritten commit `04eb9bdc`).

| File (`current\`) | Size (Bytes) | Verified SHA-256 Digest |
|---|---:|---|
| `rustyfiles.exe` | `96,441,856` | `337f018e2c1c3c10a8a76fb46720d7ca2b5532b012b512c0c339d40a95b0f902` |
| `directlook.exe` | `61,041,664` | `9339d759ebef277c06ab5ad05553eb5f9bf6206231801855497127f5f0520e76` |
| `rustyfiles-launcher.exe` | `698,880` | `1d0dc937e4660483fb4f7ee35d532b576c95147923e3d6fa892c1b830f7035c9` |
| `rustyfiles-elevated.exe` | `446,464` | `6e2e97d2eb26abc9c5ae92dc76b5fbe7d97076129004ce368c131f72f77afc57` |
| `rustyfiles-shellguard.exe` | `541,696` | `344bc488bfd89f3ef59ad785bf090a7116d77275a353b1bb8874ce9d2ebee1f8` |
| `rustyfiles_dialog.dll` | `508,416` | `670e3bca130942475b256474b1821919ce3621c623a751296eaba134bcaa1060` |

### Step 2 — Launch in Strict Portable Mode

1. Extract `RustyFiles-CE-v1.3.0-Portable` into its own dedicated directory (never run executables loose inside a shared `Downloads` folder).
2. Double-click `Launch_RustyFiles_Portable.cmd` (or `current\rustyfiles.exe`).
3. *(Optional)* To enable instant drive-wide Everything search, run an official [voidtools Everything](https://www.voidtools.com/) desktop or portable instance under the same standard Windows user account with **HTTP Server** and **ETP/FTP Server** disabled. With `Settings › Search › Search Engine` set to `Automatic`, RustyFiles CE connects locally over `WM_COPYDATA` and falls back automatically to Native Search for unindexed folders.

---

## Building From Source

### Prerequisites

- **OS**: Windows 10 / Windows 11 (`x86_64-pc-windows-msvc`)
- **Rust Toolchain**: Stable Rust `1.94.0` or newer ([rustup.rs](https://rustup.rs))
- **C++ Toolchain**: Visual Studio 2022 Build Tools with **Desktop development with C++** and Windows 11 SDK

### Locked Reproducible-Dependency Build

```powershell
# Build all 6 release deliverables using exact audited Cargo.lock versions
cargo build --release --locked -p rf-app -p rf-elevate -p rf-launcher -p rf-shellguard -p rf-dialog

# Compile unit & integration test binaries without executing them on a personal host profile
cargo test -p rf-core -p rf-archive -p rf-convert -p rf-win -p rf-app --lib --no-run --locked
```

> **Host Safety Warning**: Because file-manager integration tests exercise real filesystem, Recycle Bin, and HKCU Registry code paths, **always** run compiled test binaries inside an offline **Windows Sandbox** or disposable VM—never directly on a personal host profile.

---

## Unsigned Binary & Security Disclaimers

- **Unsigned Community Binaries**: Community release executables are **not** signed with a commercial Authenticode code-signing certificate. Windows SmartScreen or heuristic endpoint scanners may show an unknown-publisher warning on first launch. Never bypass Defender or SmartScreen blindly—always verify `SHA256.txt` against published release digests or compile directly from audited source with `--locked`.
- **Unofficial Fork & Warranty Disclaimer**: Provided **"AS IS" without warranty of any kind** under the [MIT License](LICENSE). While high-risk copy/move/replace, deletion, archive, Registry rollback, and Everything IPC paths are covered by `25` automated Windows Sandbox suites (`1,075` passing tests), **no software is 100% free of bugs or vulnerabilities**. Always maintain independent backups of important data.
- **Dedicated Directory Execution (DLL Loader Boundary)**: `rf_win::dll_guard::harden_process_checked()` locks runtime `LoadLibrary` resolution to `LOAD_LIBRARY_SEARCH_SYSTEM32` at the start of `main()` and pairs with `/DELAYLOAD` for non-essential OS DLLs. Because Windows resolves core boot imports (`kernel32.dll` / `ntdll.dll`) prior to `main()`, always keep `rustyfiles.exe` inside its dedicated `current\` folder.

---

## Credits, Attribution & License

- **Upstream Project & Original Author**: [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) — Copyright (c) 2026 **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))**, licensed under the [MIT License](LICENSE). Full credit to the upstream author and contributors for the RustyFiles architecture, Direct3D 11 GPUI foundation, DirectLook previewer, archive/conversion crates, and multilingual localization system.
- **Community Fork Governance & Security Policy**: See [CHANGELOG.md](CHANGELOG.md), [SECURITY.md](SECURITY.md), and [CONTRIBUTING.md](CONTRIBUTING.md).
- **Third-Party Open-Source Notices**: Complete versioned attributions and verbatim license texts for all `675` shipped external Rust crates (`397` unique verbatim license notices) from locked `Cargo.lock` (`sha256:dd45d8a1e72c908ff2728fb74578b3a8bb6b12f992ed07f3d55daee55a28c9d5`) are included in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- **voidtools Everything**: Everything is an independent product by **David Carpenter** ([voidtools.com](https://www.voidtools.com/)). RustyFiles Community Enhanced interoperates with a user-installed Everything instance exclusively via documented local `WM_COPYDATA` IPC messages and bundles **zero** Everything executables, DLLs, SDK files, or databases.
