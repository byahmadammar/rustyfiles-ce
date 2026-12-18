# Security Policy (`RustyFiles Community Enhanced`)

> **Important Scope Notice**  
> This document applies to **RustyFiles Community Enhanced (`rustyfiles-ce`)**, an independent, unofficial MIT-licensed fork of [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) (Copyright (c) 2026 Özer Güzel).  
> Do **not** submit fork-specific issues or custom binary reports to the upstream maintainer unless you have reproduced the vulnerability on an unmodified official release of `gelenmedya/rustyfiles`.

---

## 1. Supported Versions & Release Classification

| Version / Branch | Classification | Notes |
|---|---|---|
| `v1.3.0-ce.1` (`ce-v1.3.0`) | **Unsigned Windows x64 Portable Beta (Pre-release)** | Migrated onto upstream `v1.3.0` (`e8df0b43`) with CE file-integrity, Everything IPC, Arabic/RTL, and zero-import Portable privacy hardening |
| `v1.2.2-ce.1` (`community-enhanced`) | **Maintenance** | Audited `v1.2.2` baseline |
| Older / unverified commits | Unsupported | Rebuild from latest audited `ce-v1.3.0` HEAD with `--locked` |

### Disabled Auto-Updater & Fork Workflow Policy

- **Automatic background self-updates are disabled (fail-closed)**: `PINNED_UPDATE_SIGNER = None` and `PINNED_UPDATE_FEED = None` prevent upstream or network-delivered binaries from silently overwriting your audited fork build.
- **Inherited upstream release/publishing GitHub Actions are disabled**: Upstream tag-release, WinGet (`gelenmedya.rustyfiles`), SignPath, VirusTotal auto-upload, badge force-push, and automated issue-write workflows are fail-closed with `permissions: {}` in `.github/workflows/`.

---

## 2. Reporting a Vulnerability

1. **Report Privately**: Use GitHub's **Private Vulnerability Reporting** (`Security › Advisories › Report a vulnerability`) on [`byahmadammar/rustyfiles-ce`](https://github.com/byahmadammar/rustyfiles-ce/security/advisories/new) rather than opening a public issue with exploit details.
2. **Upstream Overlap**: If the issue also affects unmodified upstream [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles), please report it privately to [`gelenmedya/rustyfiles/security/advisories/new`](https://github.com/gelenmedya/rustyfiles/security/advisories/new) for coordinated remediation.
3. **Include Reproducible Evidence**:
   - Exact commit SHA (`rustyfiles.exe --version` / `Build_Manifest.json`).
   - Minimal reproduction steps inside **Windows Sandbox** or a disposable VM using synthetic data only.

---

## 3. Security Architecture & Hardening Controls

### Least Privilege, Opt-In Integrations & Zero-Import Portable Mode
- The main UI (`rustyfiles.exe`) and previewer (`directlook.exe`) run under a **standard user token**; running the UI elevated as Administrator is neither required nor recommended.
- Optional high-impact integrations—**Ferry** LAN sharing, **Default File Manager** HKCU takeover, **Open/Save Dialog** COM registration, **Shell Dock**, **`Seer`** IPC, **USB stop hotkey**, **Chrome/Edge bookmark search** (`quick_search_bookmarks = false`), **Add-on / Icon-Theme remote catalogue fetches**, and the **Administrator Helper** scheduled task—are **disabled by default**.
- **Strict Portable Isolation (`.portable`)**: On both first launch (empty `data\`) and subsequent launches, Portable Mode never auto-imports or copies files from `%APPDATA%\rustyfiles`, `%LOCALAPPDATA%\rustyfiles`, `%LOCALAPPDATA%\RustyFilesCE`, or sibling `.portable` directories, and skips startup HKCU/dialog registration healing.

### File-Operation, Archive & Reparse-Point Defenses
- **Controlled Staging**: Copies and replacements stage into `SE_DACL_PROTECTED` `.rfstage-*` directories using exclusive `FILE_SHARE_READ` handles (`OwnedPartHandle`) before atomic `SetFileInformationByHandle(FileRenameInfo)` (`ReplaceIfExists = FALSE`) commit.
- **MFT Identity Pinning**: Source files, destination directories, resumed partials, and replacement targets are bound by `(volume_serial, file_index_high, file_index_low)` handle identities rather than unverified path strings.
- **Reparse & Junction Guards**: Source and destination ancestor chains are checked against late junction/symlink redirection (`FILE_FLAG_OPEN_REPARSE_POINT`), failing closed without following untrusted reparse targets.
- **NTFS Stream Preservation**: Named NTFS `$DATA` streams are preserved and verified byte-for-byte; move sources are retained whenever a target filesystem cannot preserve named streams.
- **Archive & Bundle Hardening (`rf-archive` & `vendor/velopack`)**: Upgrades vendored `velopack` to `zip 9.9.0`, rejects absolute/traversal archive entries, and enforces `SE_DACL_PROTECTED` bundle staging.
- **BiDi Filename Spoofing Neutralization**: Unicode BiDi override code points (`U+202A..=U+202E`) are stripped from rendered labels and flagged with an explicit `[!BiDi]` badge.

### Everything IPC & Dock Start-Pane Security Boundaries
- Communicates exclusively via local Windows `WM_COPYDATA` IPC (`EVERYTHING_IPC_WNDCLASS`) — **never** over HTTP, ETP, FTP, or network sockets.
- Verifies the IPC server process executable path, `(HWND, PID, creation_time)` binding, and single-signer voidtools Authenticode signature (`WSS_VERIFY_SPECIFIC` via `WinVerifyTrust`).
- Validates returned candidate paths under the calling user's process token via bounded filesystem open/metadata checks and root-to-leaf reparse-ancestor verification (`authorize_and_stat_candidate_bounded`, `MAX_REPARSE_DEPTH = 8`), and re-authorizes canonicalized paths at action time across folder search, Quick Search, and Dock Start-panel launches (`authorize_quick_search_path`) without logging rejected raw paths.

### Typed Registry Ownership & Rollback Hygiene
- Optional HKCU shell/dialog registrations (`default_fm` and `dialog_reg`) record pre-existing keys and typed values (`REG_SZ`, `REG_EXPAND_SZ`, `REG_DWORD`, `REG_BINARY`, `RecycleBin` / `ThisPc` CLSID verbs) into a shared baseline before mutation and restore or prune only owned entries upon disable/uninstall.

---

## 4. Known Residual Risks & Threat-Model Boundaries

No software can guarantee 100% security. Reviewers and users should account for the following documented boundaries:

1. **Process DLL Search-Order Boundary**: `rf_win::dll_guard::harden_process_checked()` calls `SetDllDirectoryW("")` and `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` (failing closed on error) at statement 1 of `main()` across all 5 `.exe` deliverables (`rustyfiles.exe`, `directlook.exe`, `rustyfiles-launcher.exe`, `rustyfiles-elevated.exe`, `rustyfiles-shellguard.exe`); `rustyfiles.exe` additionally marks 45 non-essential OS DLLs `/DELAYLOAD`, `rustyfiles_dialog.dll` loads `comdlg32.dll` per call with `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` so host processes are not mutated, and all deliverables link the MSVC CRT statically (`+crt-static`). Because Windows resolves core boot imports (`kernel32.dll` / `ntdll.dll`) before `main()`, always keep executables inside their dedicated `current\` folder rather than loose inside a shared `Downloads` directory.
2. **Unsigned Binary Distribution**: Community builds are **unsigned** (`Authenticode: NotSigned`). Always verify SHA-256 digests (`SHA256.txt` / `.zip.sha256`) over a trusted channel or build from audited `--locked` source, and never disable Microsoft Defender, SmartScreen, or UAC.
3. **Same-User Malware Out of Scope**: As a standard-user desktop application, RustyFiles CE cannot defend against malicious code already executing under the same Windows user SID or with Administrator/kernel privileges.
4. **Archive & Media Preview Complexity**: Viewing untrusted archives, PDFs, images, or audio/video streams parses complex binary formats. Preview untrusted files cautiously with Windows Defender active.
5. **Sandbox Verification Scope & Portable Beta Boundaries**: Automated runtime verification for tested build commit `ceb3251545ac519a461b414bb09e385d128d5570` (tree `2f0b57c965f46fc951c5e5c423427a8ebf6f836c`) was executed inside an offline, network-disabled Windows 11 x64 Sandbox (`1536 × 832` virtual display, single guest NTFS volume). All **`26 / 26` regression suites passed (`1,077` passed, `0` failed)**; across the 26 suite runs, `12` `#[ignore]` annotations were reported, of which `everything::tests::live_isolated_everything_ipc_end_to_end` was executed and passed in dedicated Suite `10`, leaving `11` unexecuted `#[ignore]` upstream tests (requiring external `WinRAR`, `> 4 GiB` fixtures, heavy photo conversion, live internet, or interactive Windows Shell / Recycle Bin dialogs including `fastrecycle::tests::round_trip`). In the combined Sandbox run, `overall_pass` recorded `false` solely because Launch 1 (cold first start with empty `data\`, prior to writing `gpu-device-ms`) of the embedded Portable privacy sub-test exceeded the harness's `2 × 5,000 ms` close timeout during virtualized Direct3D 11 initialization under active kernel file-system SACL auditing and was terminated by the harness (`Stop-Process -Force` -> `exit_code = -1`, with `0` `crash.log` panics, `0` unintended kernel accesses, and `0` canary imports, while Launches 2 and 3 exited with `0`); a subsequent dedicated 3-launch Portable privacy Sandbox run using a `20,000 ms` close window against the identical 6 `ceb32515` binary SHA-256 hashes passed all three launches (`overall_privacy_pass = true`, `exit_code = 0`). Physical multi-disk / removable `FAT32`/`exFAT` hardware transfers, Recycle Bin round-trip restore under interactive Shell prompts, physical `3840 × 2160` 4K panel/battery profiling, Standard-User-to-Elevated-Everything UIPI, and full-machine Velopack installer/reboot `ShellGuard` flows remain bounded outside disposable Sandbox runs.
