> [!IMPORTANT]
> **Standalone Flagship Portable Repository Now Live — [`byahmadammar/aegisfiles`](https://github.com/byahmadammar/aegisfiles)**
> - **English:** Looking for the standalone crash-hardened Portable edition? Download [**AegisFiles `v1.3.1`**](https://github.com/byahmadammar/aegisfiles/releases/latest) from the dedicated repository [**`byahmadammar/aegisfiles`**](https://github.com/byahmadammar/aegisfiles) (includes 1-line PowerShell SHA-256 verification and Scoop manifest). This fork repository (`rustyfiles-ce`) remains active for upstream PR staging and branch history.
> - **العربية:** للحصول على النسخة المحمولة المستقلة والمُحصَّنة، تفضّل بزيارة المستودع الرئيسي الجديد [**AegisFiles (`byahmadammar/aegisfiles`)**](https://github.com/byahmadammar/aegisfiles) وتحميل الإصدار المستقر [**`AegisFiles v1.3.1`**](https://github.com/byahmadammar/aegisfiles/releases/latest).

# RustyFiles Community Enhanced (`rustyfiles-ce` `v1.3.1-ce.1` — Hardened Stable Portable Edition)

> **Independent, Unofficial MIT-Licensed Community Fork (Unsigned Windows x64 Hardened Stable Portable Edition)**  
> **RustyFiles Community Enhanced (`rustyfiles-ce`)** is an independent, unofficial open-source fork of [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) (`v1.3.1`, upstream commit `cf1e6f4d2c095ae1126db73103535cc452da8bcd`), originally created by **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))** and distributed under the [MIT License](LICENSE).  
> This fork is **not** affiliated with, endorsed by, or maintained by the upstream author. Automatic background updates are disabled by default (`auto_update = false`; checks are manual and opt-in only) and inherited upstream release/WinGet/SignPath/VirusTotal/Linux GitHub Actions workflows are disabled so official releases and this community fork never overwrite or impersonate one another. Please do **not** report fork-specific bugs or custom binary issues to the upstream repository.

---

## Overview (English)

**RustyFiles Community Enhanced (`v1.3.1-ce.1` — Hardened Stable Portable Edition)** is a **GitHub Stable Release (Hardened Portable Edition — v1.3.1-ce.1)** built on official upstream RustyFiles `v1.3.1` (`cf1e6f4d2c095ae1126db73103535cc452da8bcd`) plus selected safe upstream `1.3.2` reliability/UX fixes (`tags.json` unreadable guard, pipe owner-SID verification, 7z final-chunk cancel, rename date token, Turkish ANSI CSV, long-name convert, ICO sizes, F5 scroll/selection, dropdown scroll-close, Disk usage Back/Forward, add-on author notice, Start apps scrollbar, installed themes first, green video thumb fallback, router USB drive probe, and ejecting a disk started from its root). It combines upstream fixes with CE's hardened **transactional crash-safe file-operation recovery, handle-bound Copy Undo ownership, conflict-safe archive publication, Copy-only FTP/SFTP streaming with credential redaction, Portable Mode isolation across `AppData` and `LocalAppData`, optional external [Everything](https://www.voidtools.com/) IPC search with conservative coverage fallback, full Arabic (`العربية`) & mixed-BiDi DirectWrite rendering, handle-bound streaming `SHA-256`/`CRC32` `.sha256` sidecar verification, Smart Arabic Search normalization, and the Portable Health Doctor & reparse-safe cache trimmer**.

For exact build provenance (`HEAD`, Git tree SHA, `rustc` version, `Cargo.lock` SHA-256, binary digests, and dynamic license inventory counts) of any distributed archive, inspect the accompanying **`BUILD_MANIFEST.json`** and **`SHA256.txt`** files.

## نبذة بالعربية (Brief Arabic Overview)

<div dir="rtl" align="right">

**RustyFiles Community Enhanced (`v1.3.1-ce.1`)** هي نسخة مجتمعية مستقلة وغير رسمية (`GitHub Stable Release — Hardened Portable Edition`) مرخّصة بموجب رخصة `MIT`، ومبنية على الإصدار الرسمي `v1.3.1` (`cf1e6f4d`) من مشروع [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) للمطوّر **Özer Güzel (`gelenmedya`)**.

تركّز هذه النسخة المحمولة المُحصَّنة على النقاط التالية:

- **سلامة البيانات والتعافي القابل للتحقق (`rf-win`, `rf-archive`, `rf-app`)**: سجلات معاملات لإعادة التسمية الجماعية (`.rnj` بصيغة `v2` مع توافق عكسي للسجلات القديمة)، وفحص بنيوي صارم لسجلات النسخ والنقل (`.jrn`) بدون حذف تلقائي عند الغموض، واستبدال آمن للأرشيفات عبر `.rfaside` و`.rfaside.rec` مرتبط بهوية الملف (`MFT`)، وتفريغ محدود الزمن للسجلات عند إغلاق النظام.
- **ملكية دقيقة لتراجع النسخ (`Copy Undo`)**: تتبّع مباشر من عامل النسخ عبر مقبض الملف وهويته وحجمه ووقته وبصمة `SHA-256` عند النقل إلى سلة المحذوفات بدون مسح لاحق للمجلد وبدون أي بديل صامت للحذف الدائم.
- **خصوصية النقل البعيد والوضع المحمول (`.portable`)**: سياسة النسخ فقط لنقل `FTP/SFTP` (لا يتم حذف المصدر المحلي تلقائيًا مع تحذير عربي/إنجليزي صريح)، وبثّ مباشر من مقبض الملف دون نسخ كاملة في مجلد `%TEMP%` العام، وتنقية بيانات الاعتماد (`user:pass@`) من رسائل الخطأ وسجلات التصحيح، وحصر البيانات المحمولة داخل `<PortableRoot>\data\` و`<PortableRoot>\data\Recovery\`.
- **بحث `Everything` اختياري وغير مضمّن مع بديل محلي (`Native Fallback`)**: لا تُضمَّن أي ملفات من `Everything` داخل الحزمة؛ وعند عدم توفر `Everything` أو نقص التغطية أو فشل القراءة يتحوّل البحث تلقائيًا إلى البحث المحلي.
- **Smart Arabic Search Normalization (`أ/إ/آ/ٱ -> ا`, `ة/ه`, `ى/ي`, `ـ`, التشكيل)**: توحيد ذكي للاستعلامات العربية عبر `Everything` IPC والبحث المحلي (`Native Fallback`) لضمان تطابق النتائج دون المساس بحساسية البحث الصارمة للغات الأخرى.
- **مُتحقّق بصمات `SHA-256` / `CRC32` المتدفّق والمُحصّن (`--ce-write-sha256`, `--ce-verify-sha256`)**: قراءة متدفقة مرتبطة بمقبض الملف (`O(1)` ذاكرة) مع رفض الوصلات الرمزية ومسارات الاجتياز (`../`) والأسماء المحجوزة.
- **فاحص صحة النسخة المحمولة وتقليص الذاكرة المؤقتة الآمن (`--ce-doctor`)**: تقرير صحة فوري (JSON/نص) وتنظيف انتقائي لملفات الكاش المؤقتة مع حماية كاملة لمجلد `Recovery\` والإعدادات ورفض نقاط إعادة التوجيه (`Reparse Points`).
- **إصدار مستقر غير موقّع (`Authenticode: NotSigned`)**: الملفات التنفيذية لا تحمل توقيع `Authenticode`؛ تحقّق دائمًا من `SHA-256` (علماً أن HTTPS وSHA-256 يتحققان من سلامة الأرشيف وليس من الهوية التشفيرية للناشر) واحتفظ بنسخ احتياطية مستقلة من ملفاتك المهمة.

</div>

---

## Key Safeguards & Features in `v1.3.1-ce.1`

1. **Transactional Recovery & Durable Rename/Copy Journals (`rf-app`, `rf-win`)**
   - **Batch Rename Recovery (`.rnj` v2)**: Tracks planned, temporary-staged, final-committed, and recovered transitions under a durable transaction ID with cyclic swap (`R_HOLD`) coordination, backward-compatible legacy `v1` linking, and error-class-aware probing (`Absent` vs `Present` vs `Inaccessible`).
   - **Copy/Move Journals (`.jrn`)**: Strictly validates journal structure before recovery and never silently discards failed or ambiguous journals.
   - **Portable / Installed Recovery Directories**:
     - Portable Mode: `<PortableRoot>\data\Recovery\`
     - Installed Mode: `%LOCALAPPDATA%\RustyFilesCE\Recovery\`
   - **Honest Async Undo/Redo**: Records opposite Undo/Redo entries only after asynchronous operations complete cleanly, preserving retryable state on partial failure or cancellation.

2. **Exact Handle-Bound Copy Undo Ownership (`rf-win`, `rf-app`)**
   - Removes post-copy recursive destination enumeration; ownership is captured directly by the copy worker at publication time (operation ID, destination path, verified file identity, size, modification timestamp, optional SHA-256, and whether a directory was newly created by the operation).
   - Preserves unrelated files created concurrently, files modified after publication (including same-size and timestamp-preserving changes), replaced files, and pre-existing or non-empty directories.
   - Moves verified owned files to the Windows Recycle Bin bound to the verified open handle — **never** falling back silently to permanent deletion when safe recycling cannot be guaranteed.

3. **Conflict-Safe Archive Publication & Metadata Handling (`rf-archive`, `rf-app`)**
   - Stages into exclusive `.rfpart` files and enforces `Skip`, `Keep Both`, and target-identity-bound `Overwrite` authorization (never transferring approval to a replaced destination).
   - Uses handle-bound `.rfaside` replace-aside publication with CRC32-protected `.rfaside.rec` recovery records written before mutating `READONLY` attributes, non-replacing rename commits/rollbacks, and startup recovery prompts in Status Center.
   - Preserves supported `READONLY`/`HIDDEN` attribute bitmasks and `Zone.Identifier` / named NTFS `$DATA` streams where supported by the destination volume.
   - Emits **job-scoped** metadata warnings on both success and failure when security metadata or attributes cannot be preserved (no shared global warning buffer).

4. **FTP/SFTP Copy-Only Policy & Zero Global `%TEMP%` Full-File Staging (`rf-win`)**
   - Remote **Move** operations never automatically delete local source files; clear Arabic and English notices explain that the local source was preserved.
   - Streams uploads directly from already-open local file handles instead of staging full-content source copies in global `%TEMP%`.
   - **SFTP vs. Standard FTP Protocol Disclosure**: SFTP uses atomic `CREATE | EXCLUDE` staging plus non-clobbering SFTP v3 rename. Standard WinINet FTP stages to a unique sibling `.rfstage-*.part` file and checks remote name absence before and after upload prior to `RNFR`/`RNTO` rename, because **RFC 959 FTP lacks a guaranteed server-side atomic no-replace rename primitive** — leaving a narrow protocol-level **TOCTOU** window under concurrent writers. Use **SFTP (`CREATE | EXCLUDE`)** or a single-writer/exclusive destination folder whenever strict server-side non-replacement is required.
   - Strips embedded URL credentials (including special characters in slash-only authority boundaries) from remote errors and debug formatting, and distinguishes verified, unverified, failed, and cancelled transfer outcomes.

5. **Backup Rotation, Unreadable Configs & Local Path Validation (`rf-app`, `rf-core`, `rf-win`)**
   - **Verified Backup Snapshots (`backups.rs`)**: Rejects foreign/untracked files or subdirectories inside snapshots, pins the selected snapshot during restore so 5-slot rotation cannot evict it, aborts settings import if a mandatory pre-import backup fails, and preserves unresolved `Recovery\` records across Privacy Reset.
   - **Unreadable Config Preservation**: Settings, bookmarks, tags, and folder history distinguish `NotFound`, invalid data, and locked/access-denied errors — refusing to overwrite existing unreadable configuration files as empty.
   - **Local Path & Theme Validation**: Validates raw lexical syntax (allowing valid local drive and `\\?\C:\...` extended paths while rejecting UNC, extended UNC, device, and relative paths), checks drive type, and inspects reparse points before potentially network-reaching filesystem operations.

6. **Optional Local Everything IPC Search, Native Fallback & Arabic/RTL (`rf-win`, `rf-app`)**
   - Supports user-installed external [voidtools Everything](https://www.voidtools.com/) strictly over local `WM_COPYDATA` IPC (`0` bundled Everything executables, DLLs, SDK headers, or DBs).
   - Evaluates directory coverage conservatively: enumeration errors, metadata access failures, missing Everything, or partial coverage never report `ScopeCoverage::Complete` and automatically fall back to RustyFiles Native Search.
   - Full Arabic (`العربية`) UI with DirectWrite multi-line RTL wrapping, `LRM`/`RLM` mixed-BiDi reinforcement, `[!BiDi]` spoofing indicators, and upstream `v1.3.1`'s RTL search folding and `Inal Sans` font.

7. **New CE Tools in `v1.3.1-ce.1` (Checksums, Smart Arabic Search & Portable Health Doctor)**
   - **Handle-Bound Streaming `SHA-256` / `CRC32` & Traversal-Safe `.sha256` Sidecar Verifier (`rf-archive::checksum`)**: Fixed 64 KiB streaming (`O(1)` RAM on multi-GB files), pre-/post-read `BY_HANDLE_FILE_INFORMATION` mutation guard on the same open handle, strict relative-path validation (rejecting `../`, rooted/drive/UNC paths, ADS `:`, reserved Windows device names, trailing dots/spaces, and duplicate case-folded entries), and reparse/symlink rejection. Headless CLI: `--ce-write-sha256=<path>` and `--ce-verify-sha256=<sidecar_path>`.
   - **Smart Arabic Search Normalization (`rf-core`, `rf-win`)**: Normalizes Arabic hamza variants (`أ/إ/آ/ٱ -> ا`), `ة <-> ه`, `ى/ی <-> ي`, `ک <-> ك`, tatweel (`ـ`), and Arabic harakat/combining marks across both `Everything` IPC (via PCRE `regex:` token expansion) and Native search fallback — without changing strict non-Arabic `fold_case` behavior (e.g., Turkish `Şeker`/`sek`).
   - **Portable Health Doctor & Reparse-Safe Transient Cache Trim (`rf-app::ce_doctor`)**: Reports Portable isolation, unresolved `Recovery\` counts, read-only config integrity, live `Everything` IPC health/latency, Windows N/KN Media Foundation availability (`n_kn_fallback_active`), and transient cache footprint. Selectively trims only `thumbs`, `thumbcache`, `cache`, and rotated `*.log.old` / `*.old.log` files while rejecting reparse points/junctions and preserving `Recovery\`, configs, and `backups\`. Available via Settings UI (*"Portable Health Doctor"* / `فاحص صحة النسخة المحمولة`) and headless CLI: `--ce-doctor [--json] [--trim-cache]` / `--ce-doctor-json`.

8. **Updates, Unsigned Status & OS-Level Metadata Disclosures**
   - **Manual Opt-In Updates**: Automatic background checks are off (`auto_update = false`). Manual release checks parse CE SemVer (`1.3.1-ce.1`, etc.) strictly and never silently download or execute unsigned binaries. **HTTPS plus SHA-256 verifies transport and archive integrity against the published checksum, not cryptographic publisher identity.**
   - **Unsigned Executables (`Authenticode: NotSigned`)**: Binaries carry no commercial Authenticode certificate. Windows SmartScreen or Defender heuristics may display an unknown-publisher warning. Do **not** disable SmartScreen or Defender blindly — verify `SHA256.txt` or build from audited `--locked` source.
   - **Normal Windows OS Execution Metadata**: This project does **not** claim an "absolute zero OS footprint." Running any executable on Windows naturally produces standard OS-managed execution metadata outside application control (e.g., `Prefetch`, `Explorer` shell/MRU caches when opening files externally, Windows Defender/AMSI scans, DWM/GPU shader caches, and Security/Event Log records).

---

## Screenshots (Offline Assets)

| Arabic RTL Settings Cards | Everything IPC Search |
|---|---|
| ![Arabic Settings Multi-Line RTL Cards](docs/screenshots/01_arabic_settings_multiline_cards.png) | ![Live UI Search via Everything IPC](docs/screenshots/03_live_ui_search_everything.png) |

| Native Fallback Search | Archive Opened in Dual-Pane Dark Mode |
|---|---|
| ![Live UI Search Native Fallback](docs/screenshots/04_live_ui_search_native_fallback.png) | ![Real Archive Opened in Dual-Pane Dark Mode](docs/screenshots/05_real_archive_opened_dual_pane_dark.png) |

---

## Portable Archive Layout & Verification

```text
RustyFiles-CE-v1.3.1-ce.1-Portable/
├── .portable                       # Enables strict Portable Mode isolation
├── Launch_RustyFiles_Portable.cmd  # Launches current\rustyfiles-launcher.exe
├── data/                           # Empty on release; stores settings, logs, cache & data\Recovery\
├── current/
│   ├── rustyfiles.exe              # Main application
│   ├── directlook.exe              # Spacebar preview helper
│   ├── rustyfiles-launcher.exe     # Launcher helper (DLL search-order hardened)
│   ├── rustyfiles-elevated.exe     # Optional admin helper (off by default)
│   ├── rustyfiles-shellguard.exe   # Optional shell guard helper (off by default)
│   └── rustyfiles_dialog.dll       # Optional Open/Save dialog COM DLL (off by default)
├── docs/screenshots/               # Offline UI screenshots
├── third_party_source/mpl-2.0/     # Exact Cargo.lock-verified MPL-2.0 .crate source archives (14/14)
├── BUILD_MANIFEST.json             # Exact HEAD, tree SHA, rustc, flags, binary digests & license summary
├── CHANGELOG.md
├── CONTRIBUTING.md
├── LICENSE
├── PRIVACY.md
├── README.md
├── SECURITY.md
├── SHA256.txt                      # SHA-256 digests for bundled files (34 files; excludes SHA256.txt itself)
└── THIRD_PARTY_NOTICES.md
```

### Verify SHA-256 Checksums Before First Launch

```powershell
# 1. Verify the downloaded Portable ZIP against its .sha256 sidecar
$expectedZip = (Get-Content .\RustyFiles-CE-v1.3.1-ce.1-win-x64-Portable.zip.sha256).Split(' ')[0].Trim()
$actualZip   = (Get-FileHash .\RustyFiles-CE-v1.3.1-ce.1-win-x64-Portable.zip -Algorithm SHA256).Hash
if ($actualZip -ieq $expectedZip) { "ZIP SHA-256 OK: $actualZip" } else { throw "ZIP HASH MISMATCH!" }

# 2. Inside extracted RustyFiles-CE-v1.3.1-ce.1-Portable\, verify SHA256.txt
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

### Launch in Portable Mode

1. Extract `RustyFiles-CE-v1.3.1-ce.1-Portable` into its own dedicated directory (avoid running loose executables directly inside a shared `Downloads` folder).
2. Run `Launch_RustyFiles_Portable.cmd`.
3. *(Optional)* To use local **Everything** search acceleration, run an official [voidtools Everything](https://www.voidtools.com/) instance under the same standard Windows user account with HTTP and ETP/FTP servers disabled.

---

## Building From Source

- **OS**: Windows 10 / Windows 11 (`x86_64-pc-windows-msvc`)
- **Rust Toolchain**: Stable Rust (`rustc` version recorded in `BUILD_MANIFEST.json`)
- **C++ Toolchain**: Visual Studio 2022 Build Tools (**Desktop development with C++** + Windows 11 SDK)

```powershell
# Build release targets using locked offline dependencies
cargo build --release --locked --offline

# Compile workspace test binaries without executing them on a personal host profile
cargo test --workspace --locked --offline --no-run
```

> **Host Safety Warning**: Run compiled filesystem/Registry test binaries inside an isolated offline **Windows Sandbox** or disposable VM — never against a personal host profile.

---

## Unsigned Binary & Warranty Disclaimers

- **Unsigned Hardened Stable Portable Release (`Authenticode: NotSigned`)**: Community builds carry **no commercial Authenticode signature**. Windows SmartScreen or antivirus heuristics may show an unknown-publisher warning. Do **not** disable Defender or SmartScreen blindly — HTTPS plus `SHA256.txt` verifies archive integrity (not cryptographic publisher identity), or you may build directly from audited `--locked` source.
- **No Warranty ("AS IS")**: Provided under the [MIT License](LICENSE) without warranty of any kind. No software is guaranteed free of bugs or data-loss risks; always keep independent backups of important data.

---

## Credits, MPL-2.0 Source Availability & License

- **Upstream Project & Original Author**: [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) (`v1.3.1`) — Copyright (c) 2026 **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))**, licensed under the [MIT License](LICENSE).
- **Fonts**: Built-in interface font **Inal Sans** is [Cal Sans UI](https://github.com/calcom/sans-ui) 1.500 by Mark Davis, renamed and hinted (`SIL OFL 1.1`, see `crates/rf-app/assets/fonts/InalSans-OFL.txt` and `THIRD_PARTY_NOTICES.md`), alongside Bricolage Grotesque and Doto.
- **Documentation**: [CHANGELOG.md](CHANGELOG.md), [SECURITY.md](SECURITY.md), [PRIVACY.md](PRIVACY.md), and [CONTRIBUTING.md](CONTRIBUTING.md).
- **Third-Party Notices & MPL-2.0 Corresponding Source**: Full attributions, verbatim license texts, and `MPL-2.0` Section 3.2 source archives (`14/14` bundled offline under `third_party_source/mpl-2.0/` and verified against `Cargo.lock`) are documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Exact per-build package counts are recorded in `BUILD_MANIFEST.json`.
- **voidtools Everything**: Independent software by **David Carpenter** ([voidtools.com](https://www.voidtools.com/)). Zero Everything binaries, DLLs, SDK files, or databases are bundled with this project.
