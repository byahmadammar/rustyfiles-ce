# Security Policy (`RustyFiles Community Enhanced`)

> **Important Scope Notice**  
> This document applies to **RustyFiles Community Enhanced (`rustyfiles-ce`)**, an independent, unofficial MIT-licensed fork of [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles).  
> Do **not** submit fork-specific issues or custom binary reports to the upstream maintainer unless you have reproduced the vulnerability on an unmodified official release of `gelenmedya/rustyfiles`.

---

## 1. Supported Versions

| Version / Branch | Status | Notes |
|---|---|---|
| `v1.3.0-ce.1` (`ce-v1.3.0`) | **Supported (Recommended)** | Official upstream `v1.3.0` (`e8df0b43`) migrated with all CE hardening, Everything IPC, Arabic/RTL & Stage 5A fixes |
| `v1.2.2-ce.1` (`community-enhanced`) | **Maintenance** | Audited `v1.2.2` baseline |
| Older / unverified commits | Unsupported | Rebuild from latest audited `ce-v1.3.0` HEAD |

### Disabled Auto-Updater Policy

Unlike upstream `rustyfiles`, **automatic background self-updates are intentionally disabled (fail-closed)** in `RustyFiles Community Enhanced`:
- Upstream release feeds are never polled or applied automatically, preventing an upstream or network-delivered binary from silently overwriting your audited fork build.
- Updates to this fork must be reviewed in Git, built with `--locked`, or verified manually against `SHA256.txt` before deployment.

---

## 2. Reporting a Vulnerability

If you discover a security or data-integrity vulnerability in **RustyFiles Community Enhanced**:

1. **Report Privately**: Use GitHub's **Private Vulnerability Reporting** (`Security › Advisories › Report a vulnerability`) on the repository hosting this fork rather than opening a public issue with exploit details.
2. **Upstream Overlap**: If the vulnerability affects unmodified upstream [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles), please also report it privately to upstream via [`gelenmedya/rustyfiles/security/advisories/new`](https://github.com/gelenmedya/rustyfiles/security/advisories/new) so all users benefit from coordinated remediation.
3. **Include Reproducible Evidence**:
   - Exact commit SHA (`rustyfiles.exe --version` / `Build_Manifest.json`).
   - Step-by-step reproduction inside **Windows Sandbox** or an isolated VM using synthetic files only.
   - Expected vs. actual security or file-integrity outcome.

---

## 3. Security Architecture & Hardening Controls

### Least Privilege & Opt-In Catalogs
- The main UI (`rustyfiles.exe`) and previewer (`directlook.exe`) run under a **standard user token**.
- Running the file manager UI elevated as Administrator is neither required nor recommended.
- Optional high-impact features—including **Ferry** local-network sharing, **Default File Manager** registry takeover, **Open/Save Dialog** COM registration, **Shell Dock**, **Add-on / Icon-Theme remote catalogue fetches**, and the **Administrator Helper** scheduled task—are **disabled by default**.

### File-Operation, Archive & Reparse-Point Defenses
- **Controlled Staging**: File copies and replacements write into `SE_DACL_PROTECTED` `.rfstage-*` directories with exclusive `FILE_SHARE_READ` kernel handles (`OwnedPartHandle`), preventing concurrent tampering before atomic `FileRenameInfo` (`ReplaceIfExists = FALSE`) commit.
- **MFT Identity Pinning**: Source files, destination directories, resumed partials, and replacement targets are bound by `(volume_serial, file_index_high, file_index_low)` handle identities rather than unverified path strings.
- **Reparse & Junction Guards**: Source and destination ancestor chains are checked against late junction/symlink redirection (`FILE_FLAG_OPEN_REPARSE_POINT`), failing closed without following untrusted reparse targets or falling back silently to destructive shell moves.
- **NTFS Stream & Mark-of-the-Web Preservation**: Named NTFS `$DATA` streams (including `:Zone.Identifier` Mark-of-the-Web on NTFS targets) are preserved and verified byte-for-byte; WSL `Zone.Identifier` dropping remains strictly opt-in (`DROP_WSL_ZONE`).
- **Archive & Bundle Hardening (`rf-archive` & `vendor/velopack`)**: Upgrades vendored `velopack` to `zip 9.9.0`, enforces strict path-traversal and link checks on archive extraction, and bounds preview memory consumption.
- **BiDi Filename Spoofing Neutralization**: Unicode BiDi override code points (`U+202A..=U+202E`, such as `RLO` `U+202E`) are stripped from rendered UI labels and flagged with an explicit `[!BiDi]` indicator.

### Everything IPC & Dock Start-Pane Security Boundaries
- Communicates exclusively via local Windows `WM_COPYDATA` IPC (`EVERYTHING_IPC_WNDCLASS`) — **never** over HTTP, ETP, FTP, or network sockets.
- Verifies the IPC server process executable path and specific Authenticode signature (`WSS_VERIFY_SPECIFIC` via `WinVerifyTrust`) before trusting results.
- Filters returned candidate paths against the calling user's Windows access token (`AccessCheck`) across folder search, Quick Jump, Quick Search, and Dock Start-panel actions (`Open`, `Run as administrator`, `Open with`), canonicalizing and re-authorizing paths at launch time (`authorize_quick_search_path`).
- Never reads or modifies `Everything.db` directly, and never logs personal filenames in telemetry or error reports.

### Typed Registry Ownership & Rollback Hygiene
- Optional HKCU shell/dialog registrations (`default_fm` and `dialog_reg`) record pre-existing keys and typed values (`REG_SZ`, `REG_EXPAND_SZ`, `REG_DWORD`, `REG_BINARY`, `RecycleBin` CLSID verbs) into a shared baseline (`OpenExistingRw`) before mutation and restore or prune only owned entries upon disable/uninstall, preserving third-party file managers (such as OneCommander or Files).

---

## 4. Known Residual Risks & Threat-Model Boundaries

No software can guarantee 100% security. Users and reviewers should account for the following documented boundaries:

1. **Runtime & Delay-Load DLL Hardening Boundary**: `rf_win::dll_guard::harden_process_checked()` applies `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` and `SetSearchPathMode` at the start of `main()`, all release deliverables link the MSVC CRT statically (`+crt-static`), and non-essential system DLLs are marked `/DELAYLOAD`. Because `kernel32.dll`/`ntdll.dll` resolve core boot imports before `main()`, always keep `rustyfiles.exe` inside its dedicated `current\` directory rather than loose inside an untrusted `Downloads` folder.
2. **Unsigned Binary Distribution**: Unless signed by an organization's own Authenticode certificate, portable builds carry no digital signature. Always verify SHA-256 digests (`SHA256.txt`) over a trusted channel and never disable Microsoft Defender, SmartScreen, or UAC to run unverified binaries.
3. **Same-User Malware Out of Scope**: As a standard-user desktop application, RustyFiles CE cannot defend against malicious code already executing under the same Windows user SID or with Administrator/kernel privileges.
4. **Archive & Media Preview Complexity**: Viewing untrusted archives (`rf-archive`), PDFs, images, or video streams parses complex binary formats. Preview untrusted files cautiously and keep Windows Defender active.
5. **Verification Scope & Residual Hardware Boundaries**: Automated runtime verification was executed inside an offline Windows 11 Sandbox (`Networking: Disable`, `ClipboardRedirection: Disable`, `ProtectedClient: Enable`, `1520 × 823` virtual display, NTFS guest volume). Physical `3840 × 2160` 4K panel rendering, laptop battery consumption, physical `FAT32`/`exFAT` removable media, UIPI behavior when Everything's GUI window runs elevated as Administrator rather than under the standard user token, and full-machine reboot `ShellGuard` installer flows remain bounded outside disposable Sandbox runs.
