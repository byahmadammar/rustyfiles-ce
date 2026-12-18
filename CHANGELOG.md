# Changelog — RustyFiles Community Enhanced

All notable security, data-integrity, search, localization, and usability changes in **RustyFiles Community Enhanced** relative to upstream [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) are documented in this file.

---

## [v1.3.0-ce.1] — 2026-12-18

Migrates **RustyFiles Community Enhanced** onto official upstream **`v1.3.0` (`e8df0b4388445d16aad6bc0143b88ce3465b6105`)** while carrying forward all audited `v1.2.2-ce.1` security and file-integrity guarantees and adding `v1.3.0`-specific hardening, partial-index Everything fallback, and DirectWrite multi-line RTL shaping.

### Security & Supply-Chain Hardening
- **Process DLL Search-Order & `/DELAYLOAD` Hardening (`cfb091ff`)**: Enforced `rf_win::dll_guard::harden_process_checked()` (`SetDllDirectoryW("")` + `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` + safe search-path mode) across all 5 executables (`rustyfiles`, `directlook`, `rustyfiles-launcher`, `rustyfiles-elevated`, `rustyfiles-shellguard`) and `rustyfiles_dialog.dll`, paired with MSVC `/DELAYLOAD` link flags and sanitized `/PDBALTPATH:%_PDB%` + `--remap-path-prefix` builds.
- **Vendored `velopack` `zip 9.9.0` & Bundle Hardening (`918e0f8b`)**: Upgraded `vendor/velopack` to workspace-locked `zip 9.9.0` and hardened bundle extraction, rollback staging, and `WSS_VERIFY_SPECIFIC` Authenticode signature validation.
- **Dock Start-Pane Path Re-Authorization (`04eb9bdc`, `S5A-F01`)**: Enforced `quick_search::authorize_quick_search_path` on Dock Start-panel `Run as administrator` (`Act::Admin`) and `Open with` (`Act::OpenWith`) actions so Everything-sourced paths are canonicalized, reparse-checked, and caller-token ACL-verified before launch.
- **Least-Privilege Defaults & Opt-In Catalogs (`728132fa`)**: Disabled silent background auto-updating, background resident tray mode (`run_in_background = false`), remote add-on/icon-theme catalogue polling until explicitly requested, and kept Ferry network sharing, Shell Dock, Default File Manager takeover, Open/Save COM dialog registration, `Seer` IPC, USB stop hotkey, and elevated Task Scheduler helper opt-in only.
- **Strict Portable Privacy (`728132fa`)**: Kept settings, logs, index, and `.jrn` crash-recovery journals confined to `<portable_root>\data\` when `.portable` is present, leaving `%APPDATA%\rustyfiles` untouched and keeping typed search history in memory only.

### File Integrity, Archive Safety & Registry Rollback (`d5560aec`, `1bb8fed8`)
- **Handle-Pinned `.rfstage-*` Transfers & Crash-Recovery Journals**: Ported `OwnedPartHandle` (`FILE_SHARE_READ`), `CopyFile2` `COPYFILE2_CALLBACK_STREAM_STARTED` destination MFT inode pinning, `FlushFileBuffers`-synced `"T"`/`"TR"`/`"RA"`/`"RC"`/`"F"` journals, NTFS named `$DATA` Alternate Data Stream preservation and verification, read-only directory survival checks, and structured `PartialUndoError` manifests to `v1.3.0`.
- **Archive & Audio Safety (`rf-archive`, `rf-convert`)**: Ported archive path-traversal/symlink guards and FLAC encoder bounds validation.
- **Typed HKCU Registry Ownership & Rollback (`1bb8fed8`, `04eb9bdc` `S5A-F04`)**: Adapted typed Registry value snapshots (`REG_SZ`, `REG_EXPAND_SZ`, `REG_DWORD`, `REG_BINARY`, and `v1.3.0` `RecycleBin` / `ThisPc` CLSID shell verbs) across `default_fm`, `dialog_reg`, and `installer` wrapper state machines so enabling and disabling shell integration restores pre-existing third-party file managers without collateral key deletion.

### Everything Local IPC Search & Coverage-Aware Fallback (`bff36efd`, `04eb9bdc`)
- **Scope-Coverage Classification (`ScopeCoverage`)**: Added `Complete`, `PartiallyIndexed`, and `Unindexed` drive/folder coverage detection against Everything's active indexed roots so searches inside unindexed folders automatically fall back to RustyFiles Native Search (`SearchAnsweredBy::NativeFallback`) and partially indexed scopes deduplicate Everything + Native results case-insensitively.
- **Live 120 ms Search-As-You-Type & Provenance Badges**: Added non-blocking 120 ms debounced live folder/drive search with monotonic cancellation tokens, persistent Omnibar scope & engine provenance pills (`Everything · Ready` / `Native Fallback` / `Native`), and `SearchEnginePref` enforcement across Quick Jump (`S5A-F02`, including `search_with_hidden`).

### Arabic (`العربية`), DirectWrite RTL Multi-Line Layout & 4K Contrast (`178c213a`, `04eb9bdc`)
- **Unlocked Complete Arabic Locale**: Enabled `"ar"` (`العربية`) in `i18n.rs`, completed `locales/ar.json` (fixing archive/status phrasing and adding all search/fallback keys), and added live `set_placeholder` updates when switching UI languages.
- **DirectWrite Multi-Line RTL Word-Wrapping & Mirrored Cards**: Added `rtl_multiline_block` (`wrap_rtl_lines` measured via GPUI `shape_line`) and mirrored RTL Settings cards across `settings_view.rs`, `desktop_page.rs`, `dock_page.rs`, and `addons_page.rs` so multi-line Arabic descriptions render right-aligned in logical top-to-bottom order without line-order inversion.
- **DirectWrite `LRM`/`RLM` BiDi Boundary Reinforcement**: Reinforced `display_filename`, `format_mixed_rtl_message`, and `drive_display_label` with Unicode 1.1 strong directional marks (`\u{200E}` / `\u{200F}`) alongside directional isolates so Windows DirectWrite renders `قرص محلي (C:)`, mixed Arabic/Latin error messages, and versioned Arabic filenames (`تقرير_الأمان_2026.txt`) with unflipped extensions and punctuation, plus `[!BiDi]` override-spoofing badges and WCAG 2.2 AA `text_tertiary` 4K contrast (`S5A-F03`).
- **Portable Sandbox Test Fixtures (`5ccee0ab`)**: Made test source and fixture lookups portable inside isolated offline Windows Sandbox (`25 / 25` suites, `1,075` passing tests).
