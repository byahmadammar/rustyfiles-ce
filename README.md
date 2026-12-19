# RustyFiles Community Enhanced (`rustyfiles-ce` `v1.3.0-ce.2` — Portable Beta)

> **Independent, Unofficial MIT-Licensed Community Fork (Unsigned Windows x64 Portable Beta / Pre-release)**  
> **RustyFiles Community Enhanced (`rustyfiles-ce`)** is an independent, unofficial open-source fork of [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) (`v1.3.0`, upstream commit `e8df0b4388445d16aad6bc0143b88ce3465b6105`), originally created by **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))** and distributed under the [MIT License](LICENSE).  
> This fork is **not** affiliated with, endorsed by, or maintained by the upstream author. Automatic background updates are disabled by default (`auto_update = false`; checks are manual and opt-in only) and inherited upstream release/WinGet/SignPath/VirusTotal GitHub Actions workflows are disabled so official releases and this community fork never overwrite or impersonate one another. Please do **not** report fork-specific bugs or custom binary issues to the upstream repository.

---

## Overview (English)

**RustyFiles Community Enhanced (`v1.3.0-ce.2` Portable Beta)** builds on upstream RustyFiles `v1.3.0`'s multi-threaded Rust + Direct3D 11 GPUI architecture for Windows 11, focusing on **transactional crash-safe file-operation recovery, handle-bound Copy Undo ownership, conflict-safe archive publication, Copy-only FTP/SFTP privacy, Portable Mode isolation across `AppData` and `LocalAppData`, optional external [Everything](https://www.voidtools.com/) IPC search with conservative coverage fallback, and full Arabic (`العربية`) & mixed-BiDi DirectWrite rendering**.

For exact build provenance (`HEAD`, Git tree SHA, `rustc` version, `Cargo.lock` SHA-256, and binary digests) of any distributed archive, inspect the accompanying **`BUILD_MANIFEST.json`** and **`SHA256.txt`** files.

## نبذة بالعربية (Brief Arabic Overview)

<div dir="rtl" align="right">

**RustyFiles Community Enhanced (`v1.3.0-ce.2`)** هي نسخة مجتمعية تجريبية مستقلة وغير رسمية (`Unsigned Windows x64 Portable Beta / Pre-release`) مرخّصة بموجب رخصة `MIT`، ومبنية على الإصدار `v1.3.0` (`e8df0b43`) من مشروع [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) للمطوّر **Özer Güzel (`gelenmedya`)**.

تركّز هذه النسخة المحمولة التجريبية على النقاط التالية:

- **سلامة البيانات والتعافي القابل للتحقق (`rf-win`, `rf-archive`, `rf-app`)**: سجلات معاملات لإعادة التسمية الجماعية (`.rnj` بصيغة `v2` مع توافق عكسي للسجلات القديمة)، وفحص بنيوي صارم لسجلات النسخ والنقل (`.jrn`) بدون حذف تلقائي عند الغموض، واستبدال آمن للأرشيفات عبر `.rfaside` و`.rfaside.rec` مرتبط بهوية الملف (`MFT`)، وتفريغ محدود الزمن للسجلات عند إغلاق النظام.
- **ملكية دقيقة لتراجع النسخ (`Copy Undo`)**: تتبّع مباشر من عامل النسخ عبر مقبض الملف وهويته وحجمه ووقته وبصمة `SHA-256` عند النقل إلى سلة المحذوفات بدون مسح لاحق للمجلد وبدون أي بديل صامت للحذف الدائم.
- **خصوصية النقل البعيد والوضع المحمول (`.portable`)**: سياسة النسخ فقط لنقل `FTP/SFTP` (لا يتم حذف المصدر المحلي تلقائيًا مع تحذير عربي/إنجليزي صريح)، وبثّ مباشر من مقبض الملف دون نسخ كاملة في مجلد `%TEMP%` العام، وحصر البيانات المحمولة داخل `<PortableRoot>\data\` و`<PortableRoot>\data\Recovery\`.
- **بحث `Everything` اختياري وغير مضمّن مع بديل محلي (`Native Fallback`)**: لا تُضمَّن أي ملفات من `Everything` داخل الحزمة؛ وعند عدم توفر `Everything` أو نقص التغطية أو فشل القراءة يتحوّل البحث تلقائيًا إلى البحث المحلي.
- **إصدار تجريبي غير موقّع**: الملفات التنفيذية لا تحمل توقيع `Authenticode`؛ تحقّق دائمًا من `SHA-256` واحتفظ بنسخ احتياطية مستقلة من ملفاتك المهمة. هذا الإصدار مخصّص للمراجعة والتجربة وليس للإنتاج النهائي (`Stable`).

</div>

---

## Key Safeguards & Features in `v1.3.0-ce.2`

1. **Transactional Recovery & Durable Rename/Copy Journals (`rf-app`, `rf-win`)**
   - **Batch Rename Recovery (`.rnj` v2)**: Tracks planned, temporary-staged, final-committed, and recovered transitions under a durable transaction ID with cyclic-swap coordination (`R_HOLD`) and backward-compatible parsing of legacy v1 records (never treating an ambiguous swap record as safely finished).
   - **Copy/Move Journal Validation (`.jrn`)**: Validates required `B`/`P` records, field arity, ordering, CRC32 integrity, and staging paths before recovery; refuses destructive auto-discard when validation fails or state is ambiguous.
   - **Durable Shutdown Flush**: Coordinates active recovery journals during Windows shutdown using bounded deadlines and reports unresolved flush failures instead of silently skipping busy journals.
   - **Recovery Storage Locations**:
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
   - Remote **Move** operations never automatically delete local source files in this Portable Beta release; clear Arabic and English notices explain that the local source was preserved.
   - Streams uploads directly from already-open local file handles instead of staging full-content source copies in global `%TEMP%`.
   - SFTP uses atomic `CREATE | EXCLUDE` staging plus non-clobbering SFTP v3 rename; standard WinINet FTP stages to a unique sibling `.rfstage-*.part` file and checks remote name absence before and after upload prior to `RNFR`/`RNTO` rename, because RFC 959 FTP lacks a guaranteed server-side atomic no-replace rename primitive (leaving a narrow protocol-level TOCTOU window under concurrent writers—use an exclusive destination folder or SFTP when strict server-side non-replacement is required). All remote errors strip embedded URL credentials, and transfers distinguish verified, unverified, failed, and cancelled outcomes.

5. **Backup Rotation, Unreadable Configs & Local Path Validation (`rf-app`, `rf-core`, `rf-win`)**
   - **Verified Backup Snapshots (`backups.rs`)**: Rejects foreign/untracked files or subdirectories inside snapshots, pins the selected snapshot during restore so 5-slot rotation cannot evict it, aborts settings import if a mandatory pre-import backup fails, and preserves unresolved `Recovery\` records across Privacy Reset.
   - **Unreadable Config Preservation**: Settings, bookmarks, tags, and folder history distinguish `NotFound`, invalid data, and locked/access-denied errors — refusing to overwrite existing unreadable configuration files as empty.
   - **Local Path & Theme Validation**: Validates raw lexical syntax (allowing valid local drive and `\\?\C:\...` extended paths while rejecting UNC, extended UNC, device, and relative paths), checks drive type, and inspects reparse points before potentially network-reaching filesystem operations.

6. **Optional Local Everything IPC Search, Native Fallback & Arabic/RTL (`rf-win`, `rf-app`)**
   - Supports user-installed external [voidtools Everything](https://www.voidtools.com/) strictly over local `WM_COPYDATA` IPC (`0` bundled Everything executables, DLLs, SDK headers, or DBs).
   - Evaluates directory coverage conservatively: enumeration errors, metadata access failures, missing Everything, or partial coverage never report `ScopeCoverage::Complete` and automatically fall back to RustyFiles Native Search.
   - Full Arabic (`العربية`) UI with DirectWrite multi-line RTL wrapping, `LRM`/`RLM` mixed-BiDi reinforcement, and `[!BiDi]` spoofing indicators.

7. **Updates, Unsigned Beta Status & Known Limitations**
   - **Manual Opt-In Updates**: Automatic background checks are off (`auto_update = false`). Manual release checks understand CE SemVer ordering (`1.3.0-ce.1`, `1.3.0-ce.2`, `1.3.0-ce.3` / `ce-1.3.0-beta.x`) and never silently download or execute unsigned binaries.
   - **Integrity vs. Publisher Identity**: HTTPS plus SHA-256 verification confirms archive integrity against the manifest — it is **not** cryptographic publisher verification (`Authenticode`).
   - **Known Limitations**: Physical multi-volume/removable `FAT32`/`exFAT` power-loss testing, real-machine Windows Installer / Velopack lifecycle testing, physical `3840 × 2160` profiling, Standard-User-to-Elevated-Everything UIPI, and live unmodified upstream coexistence remain outside disposable single-volume Windows Sandbox verification. Maintain independent backups of important files.

---

## Screenshots (Captured in Isolated Offline Windows 11 Sandbox)

> Historical UI screenshots captured inside an isolated, network-disabled **Windows 11 x64 Sandbox** using synthetic multilingual test files only (`0` personal/host files). Bundled under `docs/screenshots/` for offline viewing.

### 1. Arabic RTL Settings, Multi-Line Right-Aligned Paragraphs & Mirrored Cards
![Arabic RTL Settings and Mirrored Multi-Line Cards](docs/screenshots/01_arabic_settings_multiline_cards.png)

### 2. Live Multilingual Search via Local Everything `WM_COPYDATA` IPC (`Everything · جاهز`)
![Live Everything Local IPC Search in Arabic UI](docs/screenshots/03_live_ui_search_everything.png)

### 3. Automatic Native Fallback Inside Unindexed Folders (`البحث المحلي الاحتياطي`)
![Automatic Native Search Fallback for Unindexed Folders](docs/screenshots/04_live_ui_search_native_fallback.png)

### 4. Dark Mode Dual-Pane Archive Browsing (`.zip` & `.tar.gz` with Mixed Arabic/English Entries)
![Dark Mode Dual-Pane ZIP and TAR.GZ Archive Browsing](docs/screenshots/05_real_archive_opened_dual_pane_dark.png)

---

## Portable Edition Layout & Verification

```text
RustyFiles-CE-v1.3.0-ce.2-Portable/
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
├── third_party_source/mpl-2.0/     # Exact Cargo.lock-verified MPL-2.0 .crate source archives
├── BUILD_MANIFEST.json             # Exact HEAD, tree SHA, rustc, flags, binary digests & license summary
├── CHANGELOG.md
├── CONTRIBUTING.md
├── LICENSE
├── PRIVACY.md
├── README.md
├── SECURITY.md
├── SHA256.txt                      # SHA-256 digests for bundled files (excluding SHA256.txt itself)
└── THIRD_PARTY_NOTICES.md
```

### Verify SHA-256 Checksums Before First Launch

```powershell
# 1. Verify the downloaded Portable ZIP against its .sha256 sidecar
$expectedZip = (Get-Content .\RustyFiles-CE-v1.3.0-ce.2-win-x64-Portable.zip.sha256).Split(' ')[0].Trim()
$actualZip   = (Get-FileHash .\RustyFiles-CE-v1.3.0-ce.2-win-x64-Portable.zip -Algorithm SHA256).Hash
if ($actualZip -ieq $expectedZip) { "ZIP SHA-256 OK: $actualZip" } else { throw "ZIP HASH MISMATCH!" }

# 2. Inside extracted RustyFiles-CE-v1.3.0-ce.2-Portable\, verify SHA256.txt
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

1. Extract `RustyFiles-CE-v1.3.0-ce.2-Portable` into its own dedicated directory (avoid running loose executables directly inside a shared `Downloads` folder).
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

- **Unsigned Portable Beta**: Community builds carry **no commercial Authenticode signature**. Windows SmartScreen or antivirus heuristics may show an unknown-publisher warning. Do **not** disable Defender or SmartScreen blindly — verify `SHA256.txt` or build from audited `--locked` source.
- **No Warranty ("AS IS")**: Provided under the [MIT License](LICENSE) without warranty of any kind. No software is guaranteed free of bugs or data-loss risks; always keep independent backups of important data.

---

## Credits, MPL-2.0 Source Availability & License

- **Upstream Project & Original Author**: [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) — Copyright (c) 2026 **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))**, licensed under the [MIT License](LICENSE).
- **Documentation**: [CHANGELOG.md](CHANGELOG.md), [SECURITY.md](SECURITY.md), [PRIVACY.md](PRIVACY.md), and [CONTRIBUTING.md](CONTRIBUTING.md).
- **Third-Party Notices & MPL-2.0 Corresponding Source**: Full attributions, verbatim license texts, and `MPL-2.0` Section 3.2 source archives (bundled offline under `third_party_source/mpl-2.0/` and verified against `Cargo.lock`) are documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Exact per-build package counts are recorded in `BUILD_MANIFEST.json`.
- **voidtools Everything**: Independent software by **David Carpenter** ([voidtools.com](https://www.voidtools.com/)). Zero Everything binaries, DLLs, SDK files, or databases are bundled with this project.
