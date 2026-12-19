# Security Policy (`RustyFiles Community Enhanced`)

> **Important Scope Notice**  
> This document applies to **RustyFiles Community Enhanced (`rustyfiles-ce`)**, an independent, unofficial MIT-licensed fork of [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) (Copyright (c) 2026 Özer Güzel).  
> Do **not** submit fork-specific issues or custom binary reports to the upstream maintainer unless you have reproduced the vulnerability on an unmodified official release of `gelenmedya/rustyfiles`.

---

## 1. Supported Versions & Release Classification

| Version / Branch | Classification | Notes |
|---|---|---|
| `v1.3.0-ce.2` (`ce-1.3.0-beta.2` / `ce-stable-development`) | **GitHub Pre-release (Portable Beta 2 — Unsigned Windows x64)** | Checkpoint A-v3.1 data-integrity, recovery, Copy Undo ownership, archive `.rfaside` safety, Copy-only remote streaming with error URL redaction, config/path hardening, and Portable privacy beta (NOT Stable production-ready; maintain independent backups) |
| `v1.3.0-ce.1` (published `ce-1.3.0-beta.1`) | **Superseded Beta** | Earlier portable beta; users should review known Beta 1 data-integrity fixes included in `v1.3.0-ce.2` |
| `v1.2.2-ce.1` (`community-enhanced`) | **Historical Baseline** | Earlier `v1.2.2` baseline |
| Older / unverified commits | Unsupported | Rebuild from audited source with `--locked --offline` |

### Update & Workflow Policy

- **Manual opt-in updates only**: `auto_update = false` by default. Manual checks parse CE SemVer (`1.3.0-ce.x` / `ce-1.3.0-beta.x`) strictly, reject malformed tags/leading zeros, and never silently download or execute unsigned binaries. Note that HTTPS plus SHA-256 verifies transport/archive integrity against a manifest, **not** cryptographic publisher Authenticode identity.
- **Inherited upstream publishing workflows are disabled**: Upstream release, WinGet, SignPath, VirusTotal upload, badge force-push, and automated issue workflows are fail-closed in `.github/workflows/`.

---

## 2. Reporting a Vulnerability

1. **Report Privately**: Use GitHub's **Private Vulnerability Reporting** (`Security › Advisories › Report a vulnerability`) on [`byahmadammar/rustyfiles-ce`](https://github.com/byahmadammar/rustyfiles-ce/security/advisories/new) rather than opening a public issue with exploit details.
2. **Upstream Overlap**: If the issue also affects unmodified upstream [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles), report it privately to [`gelenmedya/rustyfiles/security/advisories/new`](https://github.com/gelenmedya/rustyfiles/security/advisories/new) for coordinated remediation.
3. **Include Reproducible Evidence**:
   - Exact source commit / build provenance from `BUILD_MANIFEST.json` or `rustyfiles.exe --ce-version`.
   - Minimal reproduction steps using **synthetic data inside Windows Sandbox** or a disposable VM.

---

## 3. Security & Data-Integrity Architecture

### Least Privilege, Opt-In Integrations & Portable Isolation
- The main UI (`rustyfiles.exe`) and previewer (`directlook.exe`) run under a **standard user token**.
- Optional high-impact integrations — **Ferry** LAN sharing, **Default File Manager** takeover, **Open/Save Dialog** COM registration, **Shell Dock**, **`Seer`** IPC, **USB stop hotkey**, **browser bookmark search**, **remote add-on/theme catalogues**, and the **Administrator Helper** task — are **off by default**.
- **Portable Mode (`.portable`)**: Stores application-owned state under `<PortableRoot>\data\` and recovery journals under `<PortableRoot>\data\Recovery\` without auto-importing `%APPDATA%\rustyfiles`, `%LOCALAPPDATA%\rustyfiles`, `%LOCALAPPDATA%\RustyFilesCE`, or sibling Portable profiles.

### Recovery, Ownership & Archive Safety
- **Transactional Batch Rename (`.rnj` v2)**: Tracks durable transaction IDs, original/temp/final paths, file identity, and `R_HOLD` state for cyclic swaps; probes paths without conflating access errors with `NotFound`; preserves legacy v1 records and ambiguous journals.
- **Copy/Move Journals (`.jrn`)**: Strictly validates `B`/`P`/arity/ordering/CRC32/staging structure before recovery and never silently discards failed or ambiguous journals.
- **Exact Copy Undo Ownership**: Tracks published artifacts directly from the copy worker (identity, size, mtime, optional SHA-256, `created_dir`, `overwrote_existing`); verifies exact open handles before moving to Windows Recycle Bin and never silently falls back to permanent deletion.
- **Archive Extraction (`.rfpart` / `.rfaside`)**: Binds overwrite approval to target file identity, writes CRC32-protected `.rfaside.rec` records before clearing `READONLY`, preserves `READONLY`/`HIDDEN` bitmasks, uses non-replacing publish/rollback renames, surfaces startup recovery prompts, and scopes ADS/metadata warnings per extraction job.
- **Bounded Shutdown Flush**: Active journals coordinate bounded flush barriers on shutdown and report unresolved flush failures explicitly.

### Remote Transfer, Configuration & Path Hardening
- **Copy-Only FTP/SFTP & Zero Global `%TEMP%` Full-File Staging**: Remote Move never deletes local source files in this release. Uploads stream from open local handles and strip any embedded URL credentials (`user:pass@`) from error messages. SFTP uses atomic `CREATE | EXCLUDE` staging plus non-clobbering SFTP v3 rename; standard WinINet FTP stages to a unique `.rfstage-*.part` sibling and checks remote name absence before and after upload prior to `RNFR`/`RNTO` rename, disclosing RFC 959 FTP's narrow protocol-level TOCTOU window under concurrent writers (use SFTP or a dedicated destination folder when strict server-side exclusivity is required).
- **Backups & Unreadable Configs**: Backup snapshots reject foreign files/subdirs/reparse points, pin active restores against 5-slot rotation, and preserve unresolved `Recovery\` records on Privacy Reset. Unreadable locked/corrupt config files are never silently overwritten as empty.
- **Local Path Guards**: Validates lexical path format (allowing valid local drives and `\\?\C:\...` extended local paths while rejecting UNC, extended UNC, device, and relative paths), drive type, and reparse points before potentially network-reaching metadata probes.

### Everything Local IPC & Named Pipe / DLL Hardening
- Communicates with user-installed external `Everything` strictly via local `WM_COPYDATA` IPC (`0` bundled Everything files), verifies single-signer Authenticode & `(HWND, PID, creation_time)` binding, authorizes candidate paths under the caller token, and falls back conservatively on incomplete coverage or enumeration/metadata errors.
- Enforces `SetDllDirectoryW("")` + `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` at startup across executables, delays Media Foundation OS DLL imports (`mfplat.dll`, `mf.dll`, `mfreadwrite.dll`), links the MSVC CRT statically (`+crt-static`), and uses explicit Named Pipe security descriptors.

---

## 4. Known Residual Risks & Verification Boundaries

No software can guarantee 100% security or zero risk of data loss. Reviewers and users should note:

1. **Unsigned Beta Executables**: Community builds carry **no commercial Authenticode signature**. Verify `SHA256.txt` and `.sha256` sidecars or compile from audited `--locked --offline` source. Never disable Microsoft Defender, SmartScreen, or UAC.
2. **Same-User Malware Out of Scope**: As a standard-user desktop app, RustyFiles CE cannot protect against malicious code already running under the same Windows user SID or with Administrator/kernel privileges.
3. **Archive & Media Preview Complexity**: Opening untrusted archives, PDFs, images, or media parses complex binary formats; keep Defender enabled when inspecting untrusted files.
4. **Protocol & Filesystem Limits**: Plain FTP servers lack guaranteed atomic non-clobbering creation semantics; non-NTFS volumes (e.g., `FAT32`/`exFAT`) cannot store NTFS `$DATA` Alternate Data Streams or `Zone.Identifier`. Metadata preservation warnings are reported per job.
5. **Windows Sandbox Verification Scope**: Automated testing runs inside an offline, single-volume Windows 11 x64 Sandbox using synthetic data only. Physical multi-disk / removable-media power-loss tests, real-machine installer / reboot `ShellGuard` lifecycles, physical `3840 × 2160` 4K profiling, Standard-User-to-Elevated-Everything UIPI, and live unmodified upstream coexistence remain outside this Portable Beta checkpoint. Always verify exact tested commit provenance and counts in `BUILD_MANIFEST.json` and the external Checkpoint A-v3 report.
