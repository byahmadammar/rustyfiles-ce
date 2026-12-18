# RustyFiles Community Enhanced (`rustyfiles-ce` `v1.3.0-ce.1` — Portable Beta)

> **Independent, Unofficial MIT-Licensed Community Fork (Unsigned Windows x64 Portable Beta / Pre-release)**  
> **RustyFiles Community Enhanced (`rustyfiles-ce`)** is an independent, unofficial open-source fork of [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) (`v1.3.0`, upstream commit `e8df0b4388445d16aad6bc0143b88ce3465b6105`), originally created by **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))** and distributed under the [MIT License](LICENSE).  
> This fork is **not** affiliated with, endorsed by, or maintained by the upstream author. Automatic background updates from upstream release feeds are intentionally disabled (`auto_update = false`, fail-closed) and inherited upstream release/WinGet/SignPath/VirusTotal GitHub Actions workflows are disabled so official releases and this community fork never overwrite or impersonate one another. Please do **not** report fork-specific bugs or custom binary issues to the upstream repository.

---

## Overview (English)

**RustyFiles Community Enhanced (`v1.3.0-ce.1`)** builds on upstream RustyFiles `v1.3.0`'s multi-threaded Rust + Direct3D 11 GPUI architecture for Windows 11, focusing on **crash-safe file-operation integrity, least-privilege offline defaults, zero-import Portable Mode isolation across `AppData` and `LocalAppData`, coverage-aware local [Everything](https://www.voidtools.com/) IPC search with automatic Native Fallback, and full Arabic (`العربية`) & mixed-BiDi DirectWrite rendering**.

## نبذة بالعربية (Brief Arabic Overview)

<div dir="rtl" align="right">

**RustyFiles Community Enhanced (`v1.3.0-ce.1`)** هي نسخة مجتمعية تجريبية مستقلة وغير رسمية (`Unsigned Windows x64 Portable Beta / Pre-release`) مرخّصة بموجب رخصة `MIT`، مبنية على الإصدار `v1.3.0` (`e8df0b43`) من مشروع [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) للمطوّر **Özer Güzel (`gelenmedya`)**.

تركّز هذه النسخة المحمولة لنظام Windows 11 على خمس ركائز أساسية دون أي اتصال خلفي بالشبكة:

- **سلامة نقل الملفات والتعافي من الأعطال (`rf-win`)**: تنفيذ عمليات النسخ والاستبدال عبر مجلدات مرحلية محمية (`.rfstage-*` بصلاحية `SE_DACL_PROTECTED`) مع تثبيت هوية الملفات عبر معرّفات `MFT` وسجلات تعافٍ متينة (`.jrn`) وحفظ تدفقات `NTFS` البديلة (`$DATA`).
- **عزل محمول صارم بدون استيراد تلقائي (`.portable`)**: عند التشغيل الأول والتشغيلات اللاحقة، لا تقرأ النسخة المحمولة ولا تستورد ولا تكتب أي إعدادات أو سجلات من `%APPDATA%\rustyfiles` أو `%LOCALAPPDATA%\rustyfiles` أو أي نسخة محمولة مجاورة بدون إذن صريح (`Settings › Import`)، مع حصر جميع الملفات داخل مجلد `data\` المحلي.
- **بحث فوري آمن عبر `Everything` المحلي مع بديل تلقائي (`Native Fallback`)**: التكامل مع برنامج `Everything` المثبّت لدى المستخدم حصريًا عبر قناة `WM_COPYDATA` المحلية (`0` منافذ `TCP/UDP` في `Everything.exe`) مع التحقق من التوقيع الرقمي (`WinVerifyTrust`) وصلاحيات فتح الملف والمسار برمز المستخدم الحالي، والتحوّل التلقائي إلى `RustyFiles Native Search` في المجلدات غير المفهرسة دون تضمين أي ملفات تنفيذية خاصة بـ `Everything`.
- **دعم كامل للعربية واتجاه `RTL` عبر `DirectWrite`**: تفعيل واجهة `العربية` بالكامل، وتنسيق الفقرات والبطاقات متعددة الأسطر من اليمين إلى اليسار، وضبط علامات الاتجاه (`LRM`/`RLM`) لأسماء الملفات المختلطة مثل `تقرير_الأمان_2026.txt` والأقراص `قرص محلي (C:)`، مع تحذير `[!BiDi]` ضد محارف التمويه الاتجاهي.
- **إفصاح أمني وحقوقي صريح**: الملفات التنفيذية غير موقّعة بشهادة `Authenticode` (توزيع `Portable Beta` مخصّص للمراجعة والتجربة المعزولة)؛ تحقّق دائمًا من بصمات `SHA-256` عبر `SHA256.txt`، وتوفّر الحزمة المصادر الكاملة المطابقة لـ `14` مكتبة مرخّصة تحت `MPL-2.0` داخل `third_party_source/mpl-2.0/`.

</div>

---

## Key Enhancements Over Upstream `v1.3.0`

1. **Data-Integrity & Crash-Safe File Operations (`rf-win`)**
   - **Handle-Pinned Controlled Staging**: Copies and replacements stage into `SE_DACL_PROTECTED` `.rfstage-*` directories using exclusive `FILE_SHARE_READ` handles (`OwnedPartHandle`) and handle-based `SetFileInformationByHandle(FileRenameInfo)` commits (`ReplaceIfExists = FALSE`).
   - **MFT Inode Verification Across `CopyFile2` & Resume**: Captures destination MFT `(volume_serial, file_index_high, file_index_low)` directly from `CopyFile2`'s open `hDestinationFile` handle on `COPYFILE2_CALLBACK_STREAM_STARTED`, rejecting pre-write and pre-commit path or junction substitutions without modifying unrelated files.
   - **Durable Crash-Recovery Journals**: Flushes `"T"` (owned partial), `"TR"` (partial relocation intent), `"RA"` (move-aside replacement backup), `"RC"` (replacement clear), and `"F"` (verified completion) records via `FlushFileBuffers` before mutating or deleting source/target state.
   - **NTFS Alternate Data Stream (`$DATA`) Preservation**: Enumerates and verifies named NTFS `$DATA` streams byte-for-byte across both handle-streamed and restartable transfers, retaining move sources intact whenever a destination filesystem cannot preserve named streams.

2. **Hardened Local Everything Search (`WM_COPYDATA` IPC + Coverage-Aware Fallback)**
   - **Configurable Search Engine (`Settings › Search`)**: Select `Automatic` (default), `Everything`, or `RustyFiles Native Search` (enforced across Omnibar search, Quick Search, and `Ctrl+G` Quick Jump).
   - **Strictly Local IPC**: Queries a user-installed local [voidtools Everything](https://www.voidtools.com/) instance strictly over local `WM_COPYDATA` (`EVERYTHING_IPC_WNDCLASS`) with **zero** HTTP, ETP, FTP, or network socket usage.
   - **Peer Authenticode & Caller-Token Path Authorization**: Validates the Everything IPC window owner's executable path, `(HWND, PID, creation_time)` binding, and single-signer voidtools Authenticode signature (`WSS_VERIFY_SPECIFIC` via `WinVerifyTrust`); verifies candidate paths under the caller's process token via bounded filesystem open/metadata checks and root-to-leaf reparse-ancestor checks (`MAX_REPARSE_DEPTH = 8`); and re-authorizes canonicalized paths at launch time across Quick Search and Dock Start-panel actions (`Open`, `Run as administrator`, `Open with`) with rejected paths redacted from local logs.
   - **Scope-Coverage Classification (`Complete` / `PartiallyIndexed` / `Unindexed`)**: Detects unindexed or partially indexed folders/drives and automatically falls back to (or case-insensitively merges with) RustyFiles Native Search while displaying a provenance pill (`Everything · Ready` / `Native Fallback` / `Native`).
   - **Clean License Separation**: Zero Everything binaries (`Everything.exe`, `Everything*.dll`), SDK headers, or databases are bundled.

3. **Arabic Localization, DirectWrite Multi-Line RTL & 4K Contrast (`rf-app`)**
   - **Complete Arabic UI (`العربية`)**: Unlocked `"ar"` in `Settings › Language` with DirectWrite connected-script shaping, completed `locales/ar.json` translations, and live search placeholder updates on locale switch.
   - **Multi-Line RTL Word-Wrapping & Mirrored Settings Cards**: Word-wraps multi-line RTL paragraphs and Settings card descriptions via GPUI `shape_line` measurements (`rtl_multiline_block`) so right-aligned Arabic text flows top-to-bottom without line-order inversion, paired with mirrored RTL card controls.
   - **DirectWrite `LRM`/`RLM` BiDi Reinforcement & Spoofing Defense**: Reinforces mixed Arabic/Latin filenames (`تقرير_الأمان_2026.txt`), drive labels (`قرص محلي (C:)`), mixed technical messages, and Dual-Pane breadcrumb steps with Unicode 1.1 strong marks (`\u{200E}` / `\u{200F}`) and directional isolates, while stripping `U+202A..=U+202E` BiDi overrides with an explicit `[!BiDi]` warning badge.
   - **4K UHD Contrast Parity**: Tuned `Palette::text_tertiary` alpha across Light (`0.56`), Dark (`0.60`), and Pure Black (`0.58`) themes for WCAG 2.2 AA readability, with promotional/seasonal banners suppressed.

4. **Zero-Import Portable Privacy, Least-Privilege Defaults & Supply-Chain Hardening**
   - **Zero-Import Portable Isolation (`.portable`)**: On both first launch (empty `data\`) and subsequent launches, Portable Mode **never** auto-imports or copies files from `%APPDATA%\rustyfiles`, `%LOCALAPPDATA%\rustyfiles`, `%LOCALAPPDATA%\RustyFilesCE`, or adjacent sibling `.portable` folders, skips startup HKCU/dialog registration healing and host `Recent`/`Dropbox`/Chrome/Edge bookmark scraping, confines all writable runtime state to `<portable_root>\data\`, and keeps typed search history in memory only (see [PRIVACY.md](PRIVACY.md)).
   - **Process DLL Search-Order Hardening**: Enforces fail-closed `SetDllDirectoryW("")` + `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` at statement 1 of `main()` across all 5 `.exe` executables, pairs with `/DELAYLOAD` for 45 non-essential OS DLLs on `rustyfiles.exe` and per-call `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` in `rustyfiles_dialog.dll`, links the MSVC CRT statically (`+crt-static`), and compiles with ordered `--remap-path-prefix` and `/PDBALTPATH:%_PDB%`.
   - **Fail-Closed Updater & Opt-In Integrations**: Automatic background updates, tray residency (`run_in_background = false`), background add-on/theme remote catalogue polling, `Ferry` LAN sharing, Explorer takeover, Open/Save COM registration, Shell Dock, `Seer` IPC, USB stop hotkey, and Task Scheduler admin helpers are off by default; vendored `velopack` uses `zip 9.9.0`.

---

## Screenshots (Captured in Isolated Offline Windows 11 Sandbox)

> Captured inside an isolated, network-disabled **Windows 11 x64 Sandbox** (`Networking=Disable`, `ClipboardRedirection=Disable`) using synthetic multilingual test files only (`0` personal/host files, `0` EXIF/text metadata chunks). These images are also bundled inside the Portable `.zip` under `docs/screenshots/` for offline viewing.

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

Runtime benchmarks and automated regression suites for tested build commit `ceb3251545ac519a461b414bb09e385d128d5570` (source Git tree `2f0b57c965f46fc951c5e5c423427a8ebf6f836c`) were executed inside an offline, network-disabled **Windows 11 x64 Sandbox** (`Networking=Disable`, `ClipboardRedirection=Disable`, `ProtectedClient=Enable`, `1536 × 832` virtual display, single guest NTFS volume) on a 6-core / 12-thread x64 system with 16 GB RAM, Direct3D 11.1 GPU, and SATA SSD:

### 1. Local Search Latency (`>= 2,250` Synthetic Multilingual Files)

| Metric | Everything Local IPC (`Automatic`) | RustyFiles Native Walk (Fallback) | Measurement Scope & Caveats |
|---|---:|---:|---|
| UI availability peek | **0.31 ms** (`305 µs`) | — | Non-blocking local IPC window/readiness peek |
| Warm query latency (`p50`, `15` iterations) | **9.93 ms** (`9,932 µs`) | **65.01 ms** (`65,014 µs`) | Identical targeted query returning `3` equal hits across both engines (**approximately `6.55x` faster in this specific Sandbox benchmark only**; warm OS cache on a single guest NTFS volume — results vary with hardware, index size, and antivirus activity) |
| Warm query latency (`p95`, `15` iterations) | **11.42 ms** (`11,417 µs`) | **80.22 ms** (`80,222 µs`) | Warm OS cache (`15` iterations, `3` equal hits) |
| Multipage enumeration (`>= 2,250` hits post-`is_ready`) | **2,781.64 ms** (`2,781,639 µs`) | **97.00 ms** (`97,000 µs`, *targeted `3`-hit first walk*) | Not an apples-to-apples result count: Everything column enumerates `>= 2,250` multipage hits after `is_ready`, whereas Native column measures the first targeted `3`-hit walk |
| `Everything.exe` open TCP / UDP sockets | **0 TCP / 0 UDP** | — | Sampled directly on the running `Everything.exe` guest PID (`app_data=0`, `service=0`); measures `Everything.exe` only |

### 2. Portable Runtime & Verification Summary

- **GUI Working Set at Active Sandbox Session**: **83.32 MB** sampled during live GUI operation (`1536 × 832` virtual display, cold Direct3D 11.1 hardware device initialization `1,062 ms`, clean `WM_CLOSE` shutdown in `5,217 ms` with `exit_code = 0`, `0` external MSVC Redistributable DLLs required).
- **Automated Sandbox Regression Suites**: **26 / 26 regression suites passed (`1,077` passed, `0` failed)**. Across the 26 suite outputs, Cargo reported **`12` `#[ignore]` test annotations** in total: **`1`** (`everything::tests::live_isolated_everything_ipc_end_to_end` in `rf-win`, ignored during the unit-only `everything::tests::` pass) was explicitly executed with `--exact --ignored` and **passed** in dedicated Suite `10`, leaving **`11` unexecuted `#[ignore]` upstream tests**:
  - *External fixtures or multi-gigabyte / heavy workloads (`4`)*: `ical::tests::a_real_feed_from_a_file` (`rf-core`), `winrar::tests::real_rar_roundtrip` (`rf-archive`, requires external `WinRAR`), `zipwrite::tests::aes_zip64_past_4_gib` (`rf-archive`, writes a `> 4 GiB` archive), and `tests::a_24_megapixel_photo_in_every_target` (`rf-convert`).
  - *Live external network access (`3`)*: `download::test_download_file_reports_progress` (`velopack`), `download::test_download_uses_tls_and_encoding_correctly` (`velopack`), and `installer::tests::github_answers_through_the_windows_store` (`rf-app`).
  - *Interactive Windows Shell / live Recycle Bin UI (`4`)*: `fastrecycle::tests::round_trip` (`rf-win`), `fileops::tests::a_pause_holds_the_shells_engine_in_the_middle_of_one_big_file` (`rf-win`), `fileops::tests::protected_copy_look` (`rf-win`), and `fileops::tests::rename_opens_no_progress_window` (`rf-win`).
- **Transparent Combined Run (`overall_pass = false`) & Dedicated Portable Privacy Verification**:
  - **Combined Sandbox Run (`overall_pass = false`)**: In the combined Sandbox run on tested build `ceb32515`, all `26 / 26` regression suites (`1,077` passed, `0` failed), NTFS SHA-256 + named `$DATA` ADS checks, and the main interactive GUI verification session (`exit_code = 0`) succeeded, **but the combined run recorded `overall_pass = false`** because Launch 1 (`first_start`, empty `data\`) of its embedded 3-launch Portable privacy sub-test exited with `clean_exit = false` and `exit_code = -1` (while Launch 2 and Launch 3 in that same run exited cleanly with `exit_code = 0`). Forensic inspection of the raw logs and startup path (`rf-app::fast_start`) confirmed this was a test-harness close timeout rather than an application crash or privacy leak: when `data\gpu-device-ms` does not yet exist on a brand-new Portable `data\` folder, `rustyfiles.exe` initializes the hardware Direct3D 11 adapter synchronously before `open_main_window` returns and writes `gpu-device-ms`. Because Launch 1 was the first GUI process started immediately after 26 console suites and system-wide kernel `File System` SACL auditing activation (`37` positive-control events), cold virtualized GPU startup and bounded indexer teardown exceeded the combined harness's `2 × 5,000 ms` (`10 s`) `WaitForExit` timeout before `gpu-device-ms` was written, causing the harness to invoke `Stop-Process -Force` (Win32 `TerminateProcess` -> `exit_code = -1`). Raw `data\` inspection confirmed `settings.toml`, `rustyfiles.log`, and `index\c.rfidx` were written cleanly with **`0` `crash.log` panic files**, **`0` unintended kernel SACL access events**, **`0` canary imports into `data\`**, and **`100%` unchanged synthetic profiles**.
  - **Dedicated 3-Launch Portable Privacy Run (`overall_privacy_pass = true`, Identical Binary Hashes)**: A subsequent dedicated Sandbox privacy verification run—executed against the **exact same 6 `ceb32515` binary SHA-256 hashes** (`pre_run == post_run`) with a `20,000 ms` `WaitForExit` close window—**passed all three launches (`exit_code = 0` on Launch 1 first start with empty `data\` writing `gpu-device-ms` and `settings.toml`, Launch 2 subsequent start with Quick Search probe, and Launch 3 with custom environment-redirected synthetic `APPDATA` and `LOCALAPPDATA`)**. Kernel Object Access SACL auditing (`37` positive-control events) and SHA-256 directory snapshots confirmed **`0` unintended reads, `0` canary imports into `data\`, and `0` writes/mutations** across synthetic `AppData\Roaming` (`rustyfiles`, `RustyFilesCE`), `AppData\Local` (`rustyfiles`, `rustyfiles-addons`, `RustyFilesCE\dialog`, `Dropbox`, Chrome bookmarks), and sibling `.portable` directories.
- **Bounded Portable Beta Scope**: Physical multi-volume/removable `FAT32`/`exFAT` transfers, interactive Shell Recycle Bin restore round-trips, physical `3840 × 2160` 4K panel/battery profiling, Standard-User-to-Elevated-Everything UIPI, and full-machine Velopack installer/reboot `ShellGuard` lifecycles remain outside disposable single-volume Sandbox runs (see [SECURITY.md](SECURITY.md) Section 4).

---

## Portable Edition Quick-Start & SHA-256 Verification Guide

```text
RustyFiles-CE-v1.3.0-Portable/
├── .portable                       # Enables strict zero-import Portable Mode isolation
├── Launch_RustyFiles_Portable.cmd  # Convenience launcher
├── data/                           # Empty on release; holds portable settings, logs & .jrn journals
├── current/
│   ├── rustyfiles.exe              # Main application
│   ├── directlook.exe              # Spacebar preview helper
│   ├── rustyfiles_dialog.dll       # Optional Open/Save dialog COM DLL (off by default)
│   ├── rustyfiles-elevated.exe     # Optional admin helper (off by default)
│   ├── rustyfiles-launcher.exe     # Optional launcher helper
│   └── rustyfiles-shellguard.exe   # Optional shell guard helper
├── docs/screenshots/               # Sanitized Sandbox screenshots referenced by README.md
├── third_party_source/mpl-2.0/     # Exact Cargo.lock-verified MPL-2.0 .crate source archives (14 crates)
├── Build_Manifest.json             # Tested build commit/tree, publication HEAD, Cargo.lock SHA-256 & flags
├── CHANGELOG.md
├── CONTRIBUTING.md
├── LICENSE
├── PRIVACY.md
├── README.md
├── SECURITY.md
├── SHA256.txt                      # SHA-256 digests for every file in the Portable bundle
└── THIRD_PARTY_NOTICES.md
```

### Step 1 — Verify SHA-256 Checksums Before First Launch

Verify the downloaded `.zip` against `RustyFiles-CE-v1.3.0-ce.1-win-x64-Portable.zip.sha256`, and verify every extracted file (including all 6 binaries under `current\` and all 14 `MPL-2.0` `.crate` archives) against `SHA256.txt`:

```powershell
# 1. Verify the downloaded Portable ZIP archive against its .zip.sha256 sidecar
$expectedZip = (Get-Content .\RustyFiles-CE-v1.3.0-ce.1-win-x64-Portable.zip.sha256).Split(' ')[0].Trim()
$actualZip   = (Get-FileHash .\RustyFiles-CE-v1.3.0-ce.1-win-x64-Portable.zip -Algorithm SHA256).Hash
if ($actualZip -ieq $expectedZip) { "ZIP SHA-256 OK: $actualZip" } else { throw "ZIP HASH MISMATCH!" }

# 2. Inside extracted RustyFiles-CE-v1.3.0-Portable\, verify every file listed in SHA256.txt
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

Exact build and publication provenance is recorded in `Build_Manifest.json`: `tested_build_commit` (`ceb3251545ac519a461b414bb09e385d128d5570`, embedded as `ceb3251` in `rustyfiles.exe --version`) and `tested_build_tree` (`2f0b57c965f46fc951c5e5c423427a8ebf6f836c`) identify the exact compiled and Sandbox-tested binaries, while `publication_head_commit` records the subsequent documentation-only Git `HEAD` separately alongside `cargo_lock_sha256`, `rustc_version`, and `rustflags`.

### Step 2 — Launch in Strict Portable Mode

1. Extract `RustyFiles-CE-v1.3.0-Portable` into its own dedicated directory (never run executables loose inside an untrusted `Downloads` folder).
2. Run `Launch_RustyFiles_Portable.cmd` (or `current\rustyfiles.exe`).
3. *(Optional)* To use local **Everything** acceleration, run an official [voidtools Everything](https://www.voidtools.com/) desktop or portable instance under the same standard Windows user account with **HTTP Server** and **ETP/FTP Server** disabled.

---

## Building From Source

- **OS**: Windows 10 / Windows 11 (`x86_64-pc-windows-msvc`)
- **Rust Toolchain**: Stable Rust `1.94.0` or newer ([rustup.rs](https://rustup.rs))
- **C++ Toolchain**: Visual Studio 2022 Build Tools (**Desktop development with C++** + Windows 11 SDK)

```powershell
# Build all 6 release deliverables using exact audited Cargo.lock versions
cargo build --release --locked -p rf-app -p rf-elevate -p rf-launcher -p rf-shellguard -p rf-dialog

# Compile unit & integration test binaries without executing them on a personal host profile
cargo test -p rf-core -p rf-archive -p rf-convert -p rf-win -p rf-app --lib --no-run --locked
```

> **Host Safety Warning**: Always run compiled filesystem/Registry integration test binaries inside an offline **Windows Sandbox** or disposable VM—never on a personal host profile.

---

## Unsigned Binary & Security Disclaimers

- **Unsigned Portable Beta Executables**: Community builds carry **no commercial Authenticode signature**. Windows SmartScreen or heuristic scanners may display an unknown-publisher prompt. Never disable Defender or SmartScreen blindly—verify `SHA256.txt` or compile directly from audited `--locked` source.
- **No Warranty ("AS IS")**: Distributed under the [MIT License](LICENSE) without warranty of any kind. **No software is 100% free of bugs or vulnerabilities**; maintain independent backups of critical files.
- **Dedicated Directory Execution**: Because Windows resolves core boot DLLs (`kernel32.dll` / `ntdll.dll`) prior to `main()`, always run `rustyfiles.exe` from its dedicated `current\` folder.

---

## Credits, MPL-2.0 Source Availability & License

- **Upstream Project & Original Author**: [**gelenmedya/rustyfiles**](https://github.com/gelenmedya/rustyfiles) — Copyright (c) 2026 **Özer Güzel ([gelenmedya](https://github.com/gelenmedya))**, licensed under the [MIT License](LICENSE).
- **Governance & Privacy Docs**: See [CHANGELOG.md](CHANGELOG.md), [SECURITY.md](SECURITY.md), [PRIVACY.md](PRIVACY.md), and [CONTRIBUTING.md](CONTRIBUTING.md).
- **Third-Party Notices (`675` Shipped Crates)**: Full versioned attributions and `397` verbatim license texts from locked `Cargo.lock` (`sha256:dd45d8a1e72c908ff2728fb74578b3a8bb6b12f992ed07f3d55daee55a28c9d5`) are documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- **MPL-2.0 Section 3.2 Corresponding Source Availability (`14` Unmodified Crates)**: This executable distribution includes unmodified compiled code from `option-ext@0.2.0` and `13` `symphonia*@0.5.5` crates licensed under `MPL-2.0` (`0` locally modified covered files). Pursuant to **MPL-2.0 Section 3.2**, the exact corresponding `.crate` Source Code Form archives (verified byte-for-byte against `Cargo.lock` SHA-256 checksums) are **bundled directly inside the Portable `.zip` under `third_party_source/mpl-2.0/`** and are also listed with canonical crates.io and upstream repository URLs in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) (`## MPL-2.0 Section 3.2 Source Code Availability`).
- **voidtools Everything**: Independent software by **David Carpenter** ([voidtools.com](https://www.voidtools.com/)). Zero Everything binaries, DLLs, SDK files, or databases are distributed with this project.
