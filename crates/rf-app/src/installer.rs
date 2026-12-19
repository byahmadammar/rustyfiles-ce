//! Installing and updating through Velopack (see notes/design/2026-11-08-install-update-design.md):
//! the Setup.exe on GitHub Releases installs per user, updates come from the same Releases.
//! A copy that wasn't installed by Velopack (a dev build, scripts/install.ps1) runs without
//! updates.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use velopack::sources::GithubSource;
use velopack::{UpdateCheck, UpdateInfo, UpdateManager, VelopackApp};

pub const REPO: &str = "https://github.com/gelenmedya/rustyfiles";
/// Environment variable allowing a published Community Enhanced Edition fork to select its feed ONLY
/// when it matches the compile-time [`PINNED_UPDATE_FEED`] and [`PINNED_UPDATE_SIGNER`] is pinned.
/// Upstream `gelenmedya/rustyfiles` is strictly rejected here so upstream's updater can never
/// overwrite the hardened Community Edition automatically.
pub const COMMUNITY_UPDATE_REPO_ENV: &str = "RUSTYFILES_CE_UPDATE_REPO";

/// Compile-time pinned Authenticode publisher subject display name (`Signature::signer`) required
/// before any Community Enhanced Edition update check, download, or apply path can activate.
/// Kept `None` until a real CE code-signing certificate is provisioned — never invent a signing key.
pub const PINNED_UPDATE_SIGNER: Option<&str> = None;

/// Compile-time pinned HTTPS GitHub repository URL (`https://github.com/<owner>/<repo>`) for CE updates.
/// Kept `None` alongside [`PINNED_UPDATE_SIGNER`] so runtime CE updates remain completely disabled.
pub const PINNED_UPDATE_FEED: Option<&str> = None;

/// Exact Velopack `.nuspec` `<id>` required for Community Enhanced Edition update packages.
pub const EXPECTED_UPDATE_PRODUCT_ID: &str = "RustyFilesCE";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateTrustPolicy {
    pub pinned_signer: Option<String>,
    pub pinned_feed_repo: Option<String>,
    pub expected_product_id: String,
    pub allow_prerelease: bool,
}

impl UpdateTrustPolicy {
    pub fn runtime_default(current_version: &str) -> Self {
        Self {
            pinned_signer: PINNED_UPDATE_SIGNER.map(str::to_string),
            pinned_feed_repo: PINNED_UPDATE_FEED.map(str::to_string),
            expected_product_id: EXPECTED_UPDATE_PRODUCT_ID.to_string(),
            allow_prerelease: takes_betas(
                BETAS.load(std::sync::atomic::Ordering::Relaxed),
                current_version,
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateRejectReason {
    MissingPinnedSigner,
    MissingPinnedFeed,
    UntrustedFeed(String),
    InvalidDigestFormat,
    DigestMismatch {
        expected: String,
        actual: String,
    },
    InvalidBundle(String),
    WrongProductId {
        expected: String,
        actual: String,
    },
    UnexpectedPrerelease(String),
    VersionRollbackOrStale {
        current: String,
        candidate: String,
    },
    NoExecutablesInBundle,
    UnsignedOrInvalidSignature {
        binary: String,
        detail: String,
    },
    WeakSignatureDigest {
        binary: String,
        digest: String,
    },
    WrongPublisher {
        binary: String,
        expected: String,
        actual: String,
    },
}

impl std::fmt::Display for UpdateRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingPinnedSigner => write!(
                f,
                "update refused: no pinned Authenticode publisher configured"
            ),
            Self::MissingPinnedFeed => {
                write!(f, "update refused: no pinned HTTPS update feed configured")
            }
            Self::UntrustedFeed(url) => {
                write!(f, "update refused: untrusted or unpinned feed '{url}'")
            }
            Self::InvalidDigestFormat => write!(
                f,
                "update refused: missing or malformed 64-char SHA-256 digest"
            ),
            Self::DigestMismatch { expected, actual } => {
                write!(
                    f,
                    "update refused: package SHA-256 mismatch (expected {expected}, got {actual})"
                )
            }
            Self::InvalidBundle(err) => {
                write!(f, "update refused: invalid Velopack bundle ({err})")
            }
            Self::WrongProductId { expected, actual } => {
                write!(
                    f,
                    "update refused: wrong product ID '{actual}' (expected '{expected}')"
                )
            }
            Self::UnexpectedPrerelease(ver) => write!(
                f,
                "update refused: prerelease '{ver}' not allowed by policy"
            ),
            Self::VersionRollbackOrStale { current, candidate } => {
                write!(
                    f,
                    "update refused: version '{candidate}' is not newer than installed '{current}'"
                )
            }
            Self::NoExecutablesInBundle => write!(
                f,
                "update refused: bundle contains no verifiable executables"
            ),
            Self::UnsignedOrInvalidSignature { binary, detail } => {
                write!(
                    f,
                    "update refused: '{binary}' failed Authenticode verification ({detail})"
                )
            }
            Self::WeakSignatureDigest { binary, digest } => {
                write!(
                    f,
                    "update refused: '{binary}' uses weak signature digest '{digest}' (SHA-256+ required)"
                )
            }
            Self::WrongPublisher {
                binary,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "update refused: '{binary}' signed by '{actual}' (expected '{expected}')"
                )
            }
        }
    }
}

pub fn valid_community_update_repo(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.starts_with("https://github.com/") {
        return None;
    }
    let rest = &trimmed["https://github.com/".len()..];
    let mut parts = rest.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    if trimmed
        .to_ascii_lowercase()
        .contains("gelenmedya/rustyfiles")
    {
        return None;
    }
    Some(trimmed.to_string())
}

pub fn community_update_repo() -> Option<String> {
    std::env::var(COMMUNITY_UPDATE_REPO_ENV)
        .ok()
        .and_then(|v| valid_community_update_repo(&v))
}

pub fn configured_update_feed_for_policy(
    policy: &UpdateTrustPolicy,
    env_override: Option<&str>,
) -> Option<String> {
    let signer = policy.pinned_signer.as_deref()?.trim();
    if signer.is_empty() {
        return None;
    }
    let pinned_feed = valid_community_update_repo(policy.pinned_feed_repo.as_deref()?)?;
    if let Some(raw_env) = env_override {
        let normalized_env = valid_community_update_repo(raw_env)?;
        if !normalized_env.eq_ignore_ascii_case(&pinned_feed) {
            log::warn!("update: rejecting unpinned {COMMUNITY_UPDATE_REPO_ENV} override");
            return None;
        }
    }
    Some(pinned_feed)
}

pub fn configured_update_feed() -> Option<String> {
    let policy = UpdateTrustPolicy::runtime_default(env!("CARGO_PKG_VERSION"));
    let env_val = std::env::var(COMMUNITY_UPDATE_REPO_ENV).ok();
    configured_update_feed_for_policy(&policy, env_val.as_deref())
}

pub fn verify_package_sha256_detailed(
    path: &Path,
    expected_hex: &str,
) -> Result<(), UpdateRejectReason> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateRejectReason::InvalidDigestFormat);
    }
    let mut file = std::fs::File::open(path).map_err(|e| {
        UpdateRejectReason::InvalidBundle(format!("failed to open package for SHA-256 check: {e}"))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            UpdateRejectReason::InvalidBundle(format!(
                "failed reading package for SHA-256 check: {e}"
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        return Err(UpdateRejectReason::DigestMismatch { expected, actual });
    }
    Ok(())
}

pub fn verify_package_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    verify_package_sha256_detailed(path, expected_hex).map_err(|r| r.to_string())
}

pub fn verify_update_package_before_use(
    package_path: &Path,
    feed_url: &str,
    expected_sha256: &str,
    current_version: &str,
    policy: &UpdateTrustPolicy,
) -> Result<String, UpdateRejectReason> {
    let pinned_signer = policy
        .pinned_signer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(UpdateRejectReason::MissingPinnedSigner)?;
    let pinned_feed = policy
        .pinned_feed_repo
        .as_deref()
        .and_then(valid_community_update_repo)
        .ok_or(UpdateRejectReason::MissingPinnedFeed)?;
    let normalized_feed = valid_community_update_repo(feed_url)
        .ok_or_else(|| UpdateRejectReason::UntrustedFeed(feed_url.to_string()))?;
    if !normalized_feed.eq_ignore_ascii_case(&pinned_feed) {
        return Err(UpdateRejectReason::UntrustedFeed(feed_url.to_string()));
    }

    verify_package_sha256_detailed(package_path, expected_sha256)?;

    let mut bundle = velopack::bundle::load_bundle_from_file(package_path)
        .map_err(|e| UpdateRejectReason::InvalidBundle(e.to_string()))?;
    let manifest = bundle
        .read_manifest()
        .map_err(|e| UpdateRejectReason::InvalidBundle(e.to_string()))?;

    if manifest.id != policy.expected_product_id {
        return Err(UpdateRejectReason::WrongProductId {
            expected: policy.expected_product_id.clone(),
            actual: manifest.id,
        });
    }

    let candidate_version = manifest.version.to_string();
    if !manifest.version.pre.is_empty() && !policy.allow_prerelease {
        return Err(UpdateRejectReason::UnexpectedPrerelease(candidate_version));
    }
    if version_parts(current_version).is_none()
        || version_parts(&candidate_version).is_none()
        || !newer_than_waiting(&candidate_version, current_version)
    {
        return Err(UpdateRejectReason::VersionRollbackOrStale {
            current: current_version.to_string(),
            candidate: candidate_version,
        });
    }

    let main_exe = manifest.main_exe.trim();
    if main_exe.is_empty()
        || main_exe.contains('/')
        || main_exe.contains('\\')
        || main_exe.contains("..")
    {
        return Err(UpdateRejectReason::InvalidBundle(format!(
            "invalid mainExe '{main_exe}' in manifest"
        )));
    }

    let entry_names = bundle
        .get_file_names()
        .map_err(|e| UpdateRejectReason::InvalidBundle(e.to_string()))?;
    let mut pe_entries: Vec<(usize, String)> = Vec::new();
    let mut saw_main_exe = false;
    for (idx, raw_name) in entry_names.iter().enumerate() {
        let norm = raw_name.replace('\\', "/");
        if norm.ends_with('/') {
            continue;
        }
        let lower = norm.to_ascii_lowercase();
        if lower.starts_with("lib/")
            && norm
                .rsplit('/')
                .next()
                .is_some_and(|base| base.eq_ignore_ascii_case(main_exe))
        {
            saw_main_exe = true;
        }
        if [".exe", ".dll", ".sys"]
            .iter()
            .any(|ext| lower.ends_with(ext))
        {
            pe_entries.push((idx, norm));
        }
    }
    if !saw_main_exe || pe_entries.is_empty() {
        return Err(UpdateRejectReason::NoExecutablesInBundle);
    }

    struct TempVerifyDir(std::path::PathBuf);
    impl Drop for TempVerifyDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let verify_root = {
        let base = std::env::temp_dir();
        let unique = format!(
            "rf-upd-sigverify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = base.join(unique);
        std::fs::create_dir(&dir).map_err(|e| {
            UpdateRejectReason::InvalidBundle(format!("failed creating private verify dir: {e}"))
        })?;
        TempVerifyDir(dir)
    };

    for (slot, (zip_idx, entry_name)) in pe_entries.iter().enumerate() {
        let ext = Path::new(entry_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("exe");
        let staged_file = verify_root.0.join(format!("bin_{slot}.{ext}"));
        bundle
            .extract_zip_idx_to_path(*zip_idx, &staged_file)
            .map_err(|e| {
                UpdateRejectReason::InvalidBundle(format!("failed extracting '{entry_name}': {e}"))
            })?;

        let sigs = rf_win::signature::read(&staged_file).ok_or_else(|| {
            UpdateRejectReason::UnsignedOrInvalidSignature {
                binary: entry_name.clone(),
                detail: "missing embedded Authenticode signature".into(),
            }
        })?;
        if let Err(rej) =
            rf_win::signature::verify_single_trusted_strong_signer(&sigs, |s| s == pinned_signer)
        {
            return Err(match rej {
                rf_win::signature::TrustedSignerReject::FileVerdictFailed(detail) => {
                    UpdateRejectReason::UnsignedOrInvalidSignature {
                        binary: entry_name.clone(),
                        detail,
                    }
                }
                rf_win::signature::TrustedSignerReject::EmptySignerList => {
                    UpdateRejectReason::UnsignedOrInvalidSignature {
                        binary: entry_name.clone(),
                        detail: "empty signer list".into(),
                    }
                }
                rf_win::signature::TrustedSignerReject::EntryVerdictFailed { signer, detail } => {
                    UpdateRejectReason::UnsignedOrInvalidSignature {
                        binary: entry_name.clone(),
                        detail: format!("signer '{signer}' entry invalid: {detail}"),
                    }
                }
                rf_win::signature::TrustedSignerReject::WeakDigest { digest, .. } => {
                    UpdateRejectReason::WeakSignatureDigest {
                        binary: entry_name.clone(),
                        digest,
                    }
                }
                rf_win::signature::TrustedSignerReject::WrongPublisher { observed } => {
                    UpdateRejectReason::WrongPublisher {
                        binary: entry_name.clone(),
                        expected: pinned_signer.to_string(),
                        actual: observed.first().cloned().unwrap_or_default(),
                    }
                }
            });
        }
    }

    Ok(candidate_version)
}
/// AppUserModelID of the installed CE app.
pub const APP_ID: &str = "ByAhmadAmmar.RustyFilesCE";

/// Official CE GitHub repository for opt-in manual release checks (never auto-installs unsigned updates).
pub const CE_RELEASES_API_URL: &str =
    "https://api.github.com/repos/byahmadammar/rustyfiles-ce/releases/latest";
pub const CE_RELEASES_PAGE_URL: &str = "https://github.com/byahmadammar/rustyfiles-ce/releases";

/// The id this copy's windows have on the taskbar: each portable root gets a distinct deterministic hash suffix
/// so Upstream, Installed CE, Portable A, and Portable B never group together on the taskbar.
pub fn window_app_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        if let Some(dir) = rf_win::portable::data_dir() {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            dir.to_string_lossy().to_lowercase().hash(&mut h);
            format!("{APP_ID}.Portable.{:08x}", h.finish() as u32)
        } else {
            APP_ID.to_string()
        }
    })
    .as_str()
}

/// Outcome of an opt-in manual check against `byahmadammar/rustyfiles-ce`.
/// Unsigned builds are NEVER auto-installed; HTTPS checksum comparisons are never labeled "publisher-verified".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualReleaseCheck {
    pub latest_tag: String,
    pub release_url: String,
    pub is_newer: bool,
    pub settings_backup: Option<std::path::PathBuf>,
}

/// Authoritative Community Enhanced product version (keeps locked `Cargo.toml` at `"1.3.0"`
/// so `--locked --offline` builds retain `Cargo.lock` parity, A15).
pub const CE_APP_VERSION: &str = "1.3.0-ce.2";

/// Strict RFC SemVer 2.0.0 version parser/comparator with explicit CE beta tag normalization (A15):
/// - Rejects leading zeros in `major`, `minor`, `patch`, and numeric prerelease identifiers.
/// - Normalizes `ce-1.3.0-beta.N` == `1.3.0-ce.N` so `1.3.0-ce.1 < 1.3.0-ce.2 < 1.3.0-ce.3 < 1.3.0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CeSemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<String>,
}

fn has_leading_zero_digits(s: &str) -> bool {
    s.len() > 1 && s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

impl CeSemVer {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut s = raw.trim();
        let had_ce_prefix = if let Some(rest) = s.strip_prefix("ce-") {
            s = rest;
            true
        } else {
            false
        };
        if let Some(rest) = s.strip_prefix('v').or_else(|| s.strip_prefix('V')) {
            s = rest;
        }
        // Reject double prefixes (`vv1.3.0`) or empty post-prefix strings.
        if s.is_empty() || s.starts_with('v') || s.starts_with('V') {
            return Err(format!("invalid SemVer tag: '{raw}'"));
        }
        // Strip optional build metadata (`+...`) per SemVer 2.0.0 §10.
        let s = s.split('+').next().unwrap_or(s);
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3
            || parts.iter().any(|p| {
                p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || has_leading_zero_digits(p)
            })
        {
            return Err(format!("invalid SemVer tag: '{raw}'"));
        }
        let major = parts[0]
            .parse::<u64>()
            .map_err(|_| format!("invalid major version: '{raw}'"))?;
        let minor = parts[1]
            .parse::<u64>()
            .map_err(|_| format!("invalid minor version: '{raw}'"))?;
        let patch = parts[2]
            .parse::<u64>()
            .map_err(|_| format!("invalid patch version: '{raw}'"))?;
        let mut prerelease = match pre {
            None => Vec::new(),
            Some(p) if p.is_empty() => {
                return Err(format!("empty prerelease identifier in '{raw}'"));
            }
            Some(p) => {
                let ids: Vec<String> = p.split('.').map(str::to_string).collect();
                if ids.iter().any(|id| {
                    id.is_empty()
                        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        || has_leading_zero_digits(id)
                }) {
                    return Err(format!("invalid prerelease identifier in '{raw}'"));
                }
                ids
            }
        };
        // Normalize project GitHub tag convention: `ce-1.3.0-beta.<N>` <-> `1.3.0-ce.<N>`.
        // Keep other versions' `beta` identifiers untouched so `ce-1.3.1-beta.2 < 1.3.1-beta.10`.
        if had_ce_prefix
            && major == 1
            && minor == 3
            && patch == 0
            && prerelease.len() == 2
            && prerelease[0].eq_ignore_ascii_case("beta")
            && prerelease[1].bytes().all(|b| b.is_ascii_digit())
        {
            prerelease[0] = "ce".to_string();
        }
        Ok(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }
}

impl Ord for CeSemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)) {
            Ordering::Equal => {}
            ord => return ord,
        }
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                    let a_num = a.parse::<u64>().ok();
                    let b_num = b.parse::<u64>().ok();
                    let ord = match (a_num, b_num) {
                        (Some(x), Some(y)) => x.cmp(&y),
                        (Some(_), None) => Ordering::Less,
                        (None, Some(_)) => Ordering::Greater,
                        (None, None) => a.cmp(b),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                self.prerelease.len().cmp(&other.prerelease.len())
            }
        }
    }
}

impl PartialOrd for CeSemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Evaluates whether `candidate_tag` is strictly newer than `current_version` under SemVer 2.0.0
/// and channel filtering (`allow_prerelease = false` skips beta/rc tags).
pub fn evaluate_ce_release_tag(
    current_version: &str,
    candidate_tag: &str,
    allow_prerelease: bool,
) -> Result<bool, String> {
    let cur = CeSemVer::parse(current_version)?;
    let cand = CeSemVer::parse(candidate_tag)?;
    if cand.is_prerelease() && !allow_prerelease {
        return Ok(false);
    }
    Ok(cand > cur)
}

/// Evaluates a GitHub Releases API JSON response (single release object OR array of releases)
/// offline against `current_version` and channel selection `allow_prerelease` (A15).
pub fn evaluate_ce_releases_feed_json(
    json_body: &str,
    current_version: &str,
    allow_prerelease: bool,
) -> Result<ManualReleaseCheck, String> {
    let cur = CeSemVer::parse(current_version)?;
    let parsed: serde_json::Value =
        serde_json::from_str(json_body).map_err(|e| format!("Invalid release JSON: {e}"))?;
    let candidates: Vec<&serde_json::Value> = if let Some(arr) = parsed.as_array() {
        arr.iter().collect()
    } else {
        vec![&parsed]
    };
    let mut best: Option<(CeSemVer, String, String)> = None;
    for rel in candidates {
        if rel.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let Some(tag) = rel
            .get("tag_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        let Ok(ver) = CeSemVer::parse(tag) else {
            continue;
        };
        let api_pre = rel
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if (api_pre || ver.is_prerelease()) && !allow_prerelease {
            continue;
        }
        let url = rel
            .get("html_url")
            .and_then(|v| v.as_str())
            .filter(|u| u.starts_with(CE_RELEASES_PAGE_URL))
            .unwrap_or(CE_RELEASES_PAGE_URL)
            .to_string();
        if best.as_ref().is_none_or(|(b, _, _)| ver > *b) {
            best = Some((ver, tag.to_string(), url));
        }
    }
    let Some((best_ver, latest_tag, release_url)) = best else {
        return Err("No valid matching release found for selected channel".into());
    };
    Ok(ManualReleaseCheck {
        latest_tag,
        release_url,
        is_newer: best_ver > cur,
        settings_backup: None,
    })
}

/// Performs an opt-in manual release check against GitHub Releases for `byahmadammar/rustyfiles-ce`,
/// taking a rolling snapshot of `settings.toml` first. Uses strict SemVer 2.0.0 ordering (`>`),
/// never downloads or installs unsigned binaries.
pub fn check_ce_release_manual_for_channel(
    allow_prerelease: bool,
) -> Result<ManualReleaseCheck, String> {
    let settings_backup = crate::backups::snapshot_now("pre-update-check")
        .ok()
        .flatten();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .build()
        .into();
    let url = if allow_prerelease {
        "https://api.github.com/repos/byahmadammar/rustyfiles-ce/releases?per_page=20"
    } else {
        CE_RELEASES_API_URL
    };
    let body = agent
        .get(url)
        .header("User-Agent", "RustyFilesCE")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("Release check failed: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Failed reading release metadata: {e}"))?;
    let mut res = evaluate_ce_releases_feed_json(&body, CE_APP_VERSION, allow_prerelease)?;
    res.settings_backup = settings_backup;
    Ok(res)
}

pub fn check_ce_release_manual() -> Result<ManualReleaseCheck, String> {
    let allow_beta = BETAS.load(std::sync::atomic::Ordering::Relaxed);
    check_ce_release_manual_for_channel(allow_beta)
}

/// Runs the opt-in manual CE release check and updates the UI state without ever downloading or installing unsigned binaries.
pub fn run_manual_release_check() {
    set(State::Checking);
    match check_ce_release_manual() {
        Ok(res) if res.is_newer => set(State::Available(res.latest_tag)),
        Ok(_) => set(State::UpToDate),
        Err(err) => set(State::Failed(err)),
    }
}

/// Whether a process started with this first argument may apply a waiting update as it starts. Velopack does that before any code
/// of ours runs, and it ends every running rustyfiles process to do it.
///
/// WHY NOT EVERY PROCESS (the updater's log: an update from 0.7.0 to 0.7.2 was applied by a process
/// started with `--pick`, that is by another program's Open dialog; the dock, the picker, the quick search and the main app in the
/// background are all started without the user asking for rustyfiles). Only a start the user means as "open rustyfiles" applies it:
/// no argument, a folder or file to open, or a Settings page. Everything that begins with `--` otherwise is a side process (and
/// the updater's own hooks, which never apply anything). The update is not lost: the next such start applies it, and so does the
/// button in Settings and in the status bar.
///
/// WHY NOT A `packaged` ONE (the update of issue 1711): started by a program inside an MSIX package, we can run inside that package too
/// (an Open/Save dialog there starts us with `--pick`, and with no rustyfiles running yet that process stays as the main app). Windows
/// can send what it writes under %LOCALAPPDATA% to the package's private folder while what it deletes there is really deleted: the
/// update from 1.1.5 to 1.1.6 removed the installed `current` and put the new one where only that package sees it, and rustyfiles was
/// gone after the next restart.
pub fn applies_update_at_start(
    first_arg: Option<&str>,
    packaged: bool,
    pending: Option<&str>,
    dismissed: Option<&str>,
) -> bool {
    if packaged {
        return false;
    }
    // Later on the update card means this version waits for the Restart button (issue 2076): the card only hid itself, and
    // the next start applied the update anyway. A newer waiting version was never put off, so it is not held back.
    if pending.is_some() && pending == dismissed {
        return false;
    }
    match first_arg {
        None => true,
        Some(a) if a.starts_with("--settings=") => true,
        Some(a) => !a.starts_with("--"),
    }
}

/// First thing in `main`: Velopack's install / update / uninstall hooks run here and exit.
/// Community Enhanced Edition disables silent auto-apply on startup and disables automatic
/// COM Open/Save dialog hijacking on install (must be explicitly enabled by the user).
pub fn startup() {
    let _first = std::env::args().nth(1);
    VelopackApp::build()
        .set_auto_apply_on_startup(false)
        .on_after_install_fast_callback(|_| {
            after_install_or_update();
        })
        .on_after_update_fast_callback(|_| {
            after_install_or_update();
            remember_dialogs_turned_off();
        })
        .on_before_uninstall_fast_callback(|_| before_uninstall())
        .run();
}

/// Registrations that are on for THIS exact CE installation follow an update: default file manager,
/// sign-in startup entries, and the Open/Save dialog DLL copy. Never hijacks upstream RustyFiles or
/// third-party handlers (`Astra 09`).
fn after_install_or_update() {
    let Ok(me) = std::env::current_exe().map(|e| rf_win::package::launch_path(&e)) else {
        return;
    };
    let me_str = me.display().to_string();
    if rf_win::default_fm::is_enabled_for(&me_str, rf_win::default_fm::CLASSES) {
        if let Err(e) = rf_win::default_fm::enable(&me_str, rf_win::default_fm::CLASSES) {
            log::error!("install/update: default_fm update failed: {e:#}");
        }
    }
    if rf_win::dialogs::starts_with_windows_in_for_exe(
        rf_win::dialogs::RUN_KEY,
        rf_win::dialogs::RUN_VALUE,
        &me,
    ) {
        if let Err(e) = rf_win::dialogs::set_start_with_windows(&me, true) {
            log::error!("install/update: startup Run update failed: {e:#}");
        }
    }
    let dl_exe = me.with_file_name("directlook.exe");
    if rf_win::dialogs::starts_with_windows_in_for_exe(
        rf_win::dialogs::RUN_KEY,
        "DirectLookCE",
        &dl_exe,
    ) {
        if let Err(e) = rf_win::dialogs::set_start_with_windows_as(
            "DirectLookCE",
            &dl_exe,
            &["--background"],
            true,
        ) {
            log::error!("install/update: DirectLookCE Run update failed: {e:#}");
        }
    }
    if let Err(e) = crate::dialog_registration(crate::DialogReg::Follow) {
        log::error!("install/update: dialog_registration Follow failed: {e:#}");
    }
    if let Some(icon) = crate::settings::Settings::load().app_icon {
        rf_win::shell::ensure_com();
        rf_win::app_icon::apply(Some(&icon));
    }
}

/// Community Enhanced Edition never enables Open/Save COM dialog interception automatically on install;
/// explicit user opt-in in Settings is always required.
#[allow(dead_code)]
fn dialogs_on_by_default() {}

/// Community Enhanced Edition requires explicit user opt-in before hooking COM Open/Save dialogs.
fn turns_dialogs_on(_already_on: bool, _turned_off_by_hand: bool) -> bool {
    false
}

/// An update of an installed copy that finds the dialogs off: the install had turned them on, so the user turned them off, in a
/// version that left no mark of that yet. The mark is written now, for the next Setup run by hand (issue 3007).
fn remember_dialogs_turned_off() {
    if !rf_win::dialog_reg::is_enabled(rf_win::dialog_reg::CLASSES) {
        crate::mark_file_dialogs_off(true);
    }
}

/// Restores or removes ONLY unchanged registrations owned by `exe` across `classes_root`,
/// `run_key_path`, and `winlogon_key_path`, surfacing every cleanup error (`Astra 09`).
pub fn run_ce_uninstall_registry_cleanup(
    exe: &Path,
    classes_root: &str,
    run_key_path: &str,
    winlogon_key_path: &str,
    may_spawn_explorer: bool,
) -> anyhow::Result<()> {
    let exe_str = exe.display().to_string();
    let mut errors: Vec<String> = Vec::new();

    if let Err(e) = rf_win::default_fm::disable_for(&exe_str, classes_root) {
        errors.push(format!("default_fm cleanup: {e:#}"));
    }
    if let Err(e) = rf_win::dialog_reg::disable_for_owner(&exe_str, classes_root) {
        errors.push(format!("dialog_reg cleanup: {e:#}"));
    }
    let guard = exe.with_file_name(rf_win::shell_switch::GUARD_FILE);
    match rf_win::shell_switch::undo_for_uninstall_in(&guard, winlogon_key_path, may_spawn_explorer)
    {
        Ok(true) => log::info!("uninstall: the Windows shell was given back to Explorer"),
        Ok(false) => {}
        Err(e) => errors.push(format!("shell_switch cleanup: {e:#}")),
    }
    let dl_exe = exe.with_file_name("directlook.exe");
    if let Err(e) =
        rf_win::dialogs::set_run_value_in_for_exe(run_key_path, "DirectLookCE", &dl_exe, &[], false)
    {
        errors.push(format!("DirectLookCE Run cleanup: {e:#}"));
    }
    if let Err(e) = rf_win::dialogs::set_run_value_in_for_exe(
        run_key_path,
        rf_win::dialogs::RUN_VALUE,
        exe,
        &[],
        false,
    ) {
        errors.push(format!("RustyFilesCE Run cleanup: {e:#}"));
    }

    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", errors.join("; "))
    }
}

/// Everything THIS exact CE install changed in Windows goes back (settings in %APPDATA% stay),
/// preserving upstream RustyFiles and any user-changed handlers, and logging any cleanup error.
fn before_uninstall() {
    if let Ok(me) = std::env::current_exe().map(|e| rf_win::package::launch_path(&e)) {
        let had_ce_run = rf_win::dialogs::starts_with_windows_in_for_exe(
            rf_win::dialogs::RUN_KEY,
            rf_win::dialogs::RUN_VALUE,
            &me,
        );
        if let Err(e) = run_ce_uninstall_registry_cleanup(
            &me,
            rf_win::default_fm::CLASSES,
            rf_win::dialogs::RUN_KEY,
            rf_win::shell_switch::WINLOGON,
            true,
        ) {
            log::error!("uninstall: registry cleanup encountered errors: {e:#}");
        }
        if had_ce_run {
            if let Err(e) = rf_win::dialogs::set_sign_in_task(&me, false) {
                log::warn!("uninstall: sign-in task removal failed: {e}");
            }
        }
    } else {
        log::error!("uninstall: current_exe unavailable; skipping path-owned registry cleanup");
    }
    if let Some(dir) = crate::settings::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
        rf_win::taskbar_autohide::release(&dir);
    }
    rf_win::single_instance::send_to(
        &crate::look::ipc::app_name(),
        &crate::look::ipc::Msg::Quit.encode(),
    );
    std::thread::sleep(Duration::from_millis(500));
    crate::dock::control::stop_for_update();
    crate::hyperdownload::unregister_host();
    if let Some(root) = crate::addons::root()
        .filter(|r| !r.starts_with(crate::settings::local_data_dir().unwrap_or_default()))
    {
        let _ = std::fs::remove_dir_all(root);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Not installed by Velopack: no updates.
    NotInstalled,
    /// The Microsoft Store edition (an MSIX package): the Store updates it, Velopack never looks. Nothing waiting there, or the
    /// Store could not be asked.
    Store,
    /// The Store edition: the Store has a newer version; the About page and the Status Center lead to its page.
    StoreUpdate,
    Idle,
    Checking,
    UpToDate,
    /// Found by a check that was not to download it (auto-download is off): the About page offers to download it.
    Available(String),
    /// Version and percent downloaded.
    Downloading(String, u8),
    /// Downloaded: applied on restart (or at the next start anyway).
    Ready(String),
    Failed(String),
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The downloaded version, when a release between this one and it is marked important (see [`IMPORTANT_MARK`]).
static IMPORTANT: Mutex<Option<String>> = Mutex::new(None);

/// The mark that makes a release an important one: a line in its release notes on GitHub, an HTML comment, so nobody reading the
/// notes sees it. WHY (0.8.6 left the dock empty): an update was always
/// announced the same quiet way, "ready, restart", which a fix for a broken dock should not be.
pub const IMPORTANT_MARK: &str = "<!-- rustyfiles: important -->";

/// Whether the downloaded `version` brings an important fix.
pub fn is_important(version: &str) -> bool {
    IMPORTANT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_deref()
        == Some(version)
}

/// "0.8.7", "v0.8.7", "0.8.7-beta.1" as numbers (a pre-release counts as its version).
fn version_parts(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut it = core.split('.').map(|x| x.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// Whether one of `releases` (tag, notes) newer than `current` and not newer than `target` carries [`IMPORTANT_MARK`]: a copy that
/// skipped several releases is told when any of them was important.
fn any_important(releases: &[(String, String)], current: &str, target: &str) -> bool {
    let (Some(cur), Some(tgt)) = (version_parts(current), version_parts(target)) else {
        return false;
    };
    releases.iter().any(|(tag, notes)| {
        version_parts(tag).is_some_and(|v| v > cur && v <= tgt) && notes.contains(IMPORTANT_MARK)
    })
}

/// Reads the latest releases' notes from GitHub and remembers whether the update to `target` is an important one. One request, only
/// when an update was downloaded; on any failure the update is an ordinary one. Blocking.
fn learn_importance(target: &str) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .build()
        .into();
    let api = REPO.replace("https://github.com/", "https://api.github.com/repos/")
        + "/releases?per_page=15";
    let releases: Vec<(String, String)> = agent
        .get(api)
        .header("User-Agent", format!("rustyfiles/{}", version()))
        .header("Accept", "application/vnd.github+json")
        .call()
        .ok()
        .filter(|r| r.status() == 200)
        .and_then(|mut r| r.body_mut().read_to_string().ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false))
        .filter_map(|r| {
            Some((
                r["tag_name"].as_str()?.to_string(),
                r["body"].as_str().unwrap_or("").to_string(),
            ))
        })
        .collect();
    let important = any_important(&releases, &version(), target);
    if important {
        log::info!("update: {target} is an important update");
    }
    *IMPORTANT.lock().unwrap_or_else(|p| p.into_inner()) = important.then(|| target.to_string());
}
static PENDING: Mutex<Option<UpdateInfo>> = Mutex::new(None);
/// The update a check found and did not download (`State::Available`), for the About page's Download button.
static AVAILABLE: Mutex<Option<UpdateInfo>> = Mutex::new(None);

pub fn state() -> State {
    STATE.lock().unwrap().clone().unwrap_or(State::Idle)
}

fn set(s: State) {
    if matches!(s, State::Ready(_)) && !matches!(state(), State::Ready(_)) {
        *READY_SINCE.lock().unwrap() = Some(std::time::Instant::now());
    }
    *STATE.lock().unwrap() = Some(s);
}

static READY_SINCE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// When the downloaded update became ready (the Status Center button pulses for a few seconds).
pub fn ready_since() -> Option<std::time::Instant> {
    *READY_SINCE.lock().unwrap()
}

/// A check or download is running (the About page redraws while this is true).
pub fn busy() -> bool {
    matches!(state(), State::Checking | State::Downloading(..))
}

/// `RUSTYFILES_FAKE_UPDATE=1` (test copies): check, download 0→100 % and "ready" without a network,
/// to see the About page's states.
fn fake_check(download: bool) {
    use std::thread::sleep;
    set(State::Checking);
    sleep(Duration::from_millis(1500));
    if !download {
        set(State::Available("9.9.9".into()));
        return;
    }
    fake_download();
}

fn fake_download() {
    use std::thread::sleep;
    for pct in (0..=100).step_by(4) {
        set(State::Downloading("9.9.9".into(), pct));
        sleep(Duration::from_millis(120));
    }
    // (`RUSTYFILES_FAKE_UPDATE=important`: the look of an important one)
    if std::env::var("RUSTYFILES_FAKE_UPDATE").is_ok_and(|v| v.trim() == "important") {
        *IMPORTANT.lock().unwrap_or_else(|p| p.into_inner()) = Some("9.9.9".into());
    }
    set(State::Ready("9.9.9".into()));
}

/// The beta switch of the settings (About page), as the update checks read it: they run off the UI thread and cannot ask the
/// settings themselves. Set at start and before every check.
static BETAS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_beta_updates(on: bool) {
    BETAS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a version is a beta: it has a pre-release part ("0.7.0-beta.1"; build metadata after a plus does not count). Pure.
pub fn is_beta(version: &str) -> bool {
    version.split('+').next().unwrap_or("").contains('-')
}

/// Whether a copy looks at GitHub's PRE-RELEASES too. A beta is published as a pre-release, which the update source leaves out
/// unless it is asked for them, so a copy on an ordinary version with the switch off never sees one and never downloads one. The
/// switch asks for them; so does a copy that is a beta itself, or whoever installed a beta by hand would stay on it with no way on
/// until the release. Pure.
pub fn takes_betas(switch_on: bool, this_version: &str) -> bool {
    switch_on || is_beta(this_version)
}

fn manager_and_feed() -> Option<(UpdateManager, String)> {
    let repo = configured_update_feed()?;
    let betas = takes_betas(
        BETAS.load(std::sync::atomic::Ordering::Relaxed),
        CE_APP_VERSION,
    );
    let um = UpdateManager::new(GithubSource::new(&repo, None, betas), None, None).ok()?;
    Some((um, repo))
}

fn manager() -> Option<UpdateManager> {
    manager_and_feed().map(|(um, _)| um)
}

/// This build's version (Velopack's when installed, else the crate's). Read once.
/// "0.1.0 · b241ace · 2026.11.08 02:40": the version, the commit and when it was built. The year stands first so the day and the
/// month cannot be swapped when the stamp is read (issue 1943).
pub fn version_full() -> String {
    let built = env!("RUSTYFILES_BUILT")
        .parse::<i64>()
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0));
    let when = built
        .map(|t| build_stamp(&t.with_timezone(&chrono::Local)))
        .unwrap_or_default();
    format!("{} · {} · {when}", version(), env!("RUSTYFILES_COMMIT"))
}

fn build_stamp<Tz: chrono::TimeZone>(when: &chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    when.format("%Y.%m.%d %H:%M").to_string()
}

pub fn version() -> String {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        manager()
            .map(|m| m.get_current_version_as_string())
            .unwrap_or_else(|| CE_APP_VERSION.to_string())
    })
    .clone()
}

/// Whether the difference packages between the installed version and the newest one are less to download than the full package.
/// Pure.
///
/// WHY WE DECIDE IT: Velopack does not (read in 1.2.161 and 1.3.39: `MaximumDeltasBeforeFallback` is set and never used). It chains
/// EVERY delta the feed lists between the two versions and turns to the full package only when patching fails. A copy updates
/// straight to the newest version, so one that is several releases behind got one delta per release it skipped. Measured on our
/// releases up to 0.8.0: a delta is about 10 MB whatever the release changed, the full package 39 MB, so three releases behind was
/// 31 MB of deltas, four 41 MB (more than the full package), seven 79 MB. And the feed lists only the ten newest releases: a copy
/// older than those would download the whole chain, fail to patch (the first delta is not made from its version) and then download
/// the full package as well. With this rule nobody downloads more than the full package, and nobody more than before.
pub fn deltas_are_the_smaller_download(deltas: &[u64], full: u64) -> bool {
    let sum = deltas
        .iter()
        .fold(0u64, |all, one| all.saturating_add(*one));
    !deltas.is_empty() && sum < full
}

/// How long a check may wait on GitHub before it is called a failure. The update source has no timeout of its own: a connection that
/// is made and then stalls (a proxy holding the socket, a half-open link) left the card saying "Checking…" until the app was closed
/// (a user in China, 2026-12-04: `api.github.com` answered its headers and then took over 20 s for the body, and the check never
/// came back).
const CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Runs `f` on a thread of its own and gives up after `timeout`: `None` means it did not return in time, and its result is dropped.
fn within<T: Send + 'static>(
    timeout: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).ok()
}

/// Looks for an update and, with `download`, downloads it; without, an update found is only told (`State::Available`) and waits
/// for the About page's Download button ([`download_available`]).
///
/// WHY `download` (a user on Discord, 2026-11-28, on 1.0.2: "I set to NOT download updates automatically, but it did download an
/// update. I don't want to update anything, until I do it myself."): the About page's "Check for updates" button downloaded what it
/// found whatever "Download updates automatically" said. With that switch off a check now only looks. Blocking: call off the UI
/// thread.
pub fn check(download: bool) {
    check_with(download, false)
}

/// [`check`] from the background checks: an update that waits for the restart stays shown as ready while the feed is asked (the
/// status bar's restart button does not blink away every two hours).
pub fn check_quietly(download: bool) {
    check_with(download, true)
}

/// Whether the feed's newest version `target` is newer than the update `waiting` for the restart: the numbers first, then a release
/// beats a pre-release of the same numbers ("1.1.5" over "1.1.5-beta.1"), then the pre-releases by their numbers. Pure.
pub fn newer_than_waiting(target: &str, waiting: &str) -> bool {
    fn split(v: &str) -> (Vec<u64>, Option<Vec<u64>>) {
        let v = v
            .trim()
            .trim_start_matches('v')
            .split('+')
            .next()
            .unwrap_or("");
        let (core, pre) = match v.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (v, None),
        };
        let nums = |s: &str| {
            s.split(['.', '-'])
                .map(|p| {
                    p.chars()
                        .filter(char::is_ascii_digit)
                        .collect::<String>()
                        .parse()
                        .unwrap_or(0)
                })
                .collect::<Vec<u64>>()
        };
        let mut c = nums(core);
        c.resize(3, 0);
        (c, pre.map(nums))
    }
    let (tc, tp) = split(target);
    let (wc, wp) = split(waiting);
    if tc != wc {
        return tc > wc;
    }
    match (tp, wp) {
        (None, Some(_)) => true,
        (Some(t), Some(w)) => t > w,
        _ => false,
    }
}

fn check_with(download: bool, quiet: bool) {
    if std::env::var_os("RUSTYFILES_FAKE_UPDATE").is_some() {
        return fake_check(download);
    }
    // the Store edition is the Store's to update (its policy: no updates of its own): asked whether the Store has one
    if rf_win::package::is_packaged() {
        if !quiet {
            set(State::Checking);
        }
        match rf_win::package::store_update_available() {
            Ok(true) => set(State::StoreUpdate),
            Ok(false) => set(State::Store),
            Err(e) => {
                log::info!("store edition: the Store could not be asked for an update: {e}");
                set(State::Store);
            }
        }
        return;
    }
    let Some(um) = manager() else {
        set(State::NotInstalled);
        return;
    };
    // An update downloaded earlier waits for the restart. The feed is asked anyway: a newer release may have come out since, and
    // taking it now makes the one restart land on the newest version (the user, 2026-12-08: a copy found an update and could not look
    // again, and one several releases behind should come up to the newest in one update). Without anything newer, or when the feed
    // cannot be reached, the waiting update stays as it was.
    let waiting = um.get_update_pending_restart();
    if let Some(ready) = &waiting {
        learn_importance(&ready.Version);
    }
    let keep_waiting = |why: &str| match &waiting {
        Some(ready) => {
            log::info!(
                "update: {why}; {} still waits for the restart",
                ready.Version
            );
            set(State::Ready(ready.Version.clone()));
            true
        }
        None => false,
    };
    if !(quiet && waiting.is_some()) {
        set(State::Checking);
    }
    let asking = um.clone();
    match within(CHECK_TIMEOUT, move || asking.check_for_updates()) {
        Some(Ok(UpdateCheck::UpdateAvailable(info)))
            if waiting.as_ref().is_some_and(|ready| {
                !newer_than_waiting(&info.TargetFullRelease.Version, &ready.Version)
            }) =>
        {
            keep_waiting("nothing newer in the feed");
        }
        Some(Ok(UpdateCheck::UpdateAvailable(mut info))) => {
            let deltas: Vec<u64> = info.DeltasToTarget.iter().map(|a| a.Size).collect();
            if !deltas.is_empty()
                && !deltas_are_the_smaller_download(&deltas, info.TargetFullRelease.Size)
            {
                log::info!(
                    "update: {} deltas ({:?} bytes) against a full package of {} bytes: taking the full one",
                    deltas.len(),
                    deltas,
                    info.TargetFullRelease.Size
                );
                info.DeltasToTarget.clear();
                info.BaseRelease = None;
            }
            if !download {
                let v = info.TargetFullRelease.Version.clone();
                *AVAILABLE.lock().unwrap_or_else(|p| p.into_inner()) = Some(*info);
                set(State::Available(v));
                return;
            }
            fetch(&um, *info);
        }
        Some(Ok(_)) => {
            if !keep_waiting("up to date") {
                set(State::UpToDate)
            }
        }
        Some(Err(e)) => {
            if !keep_waiting(&format!("the check failed ({e})")) {
                set(State::Failed(e.to_string()))
            }
        }
        None => {
            if !keep_waiting("GitHub did not answer") {
                set(State::Failed(
                    "GitHub did not answer within 20 seconds; check the connection".into(),
                ))
            }
        }
    }
}

/// Downloads the update a check found and left (`State::Available`), or looks again and downloads when there is none kept.
/// Blocking: call off the UI thread.
pub fn download_available() {
    if std::env::var_os("RUSTYFILES_FAKE_UPDATE").is_some() {
        return fake_download();
    }
    let kept = AVAILABLE.lock().unwrap_or_else(|p| p.into_inner()).take();
    match (kept, manager()) {
        (Some(info), Some(um)) => fetch(&um, info),
        _ => check(true),
    }
}

/// Downloads `info` and makes it the update applied at the next start.
fn fetch(um: &UpdateManager, info: UpdateInfo) {
    let v = info.TargetFullRelease.Version.clone();
    set(State::Downloading(v.clone(), 0));
    // Velopack reports 0–100 on a channel; mirror it into the state while it downloads
    let (tx, rx) = std::sync::mpsc::channel::<i16>();
    let pv = v.clone();
    let progress = std::thread::spawn(move || {
        for pct in rx {
            set(State::Downloading(pv.clone(), pct.clamp(0, 100) as u8));
        }
    });
    let result = um.download_updates(&info, Some(tx));
    let _ = progress.join();
    match result {
        Ok(()) => {
            let Some(feed_url) = configured_update_feed() else {
                set(State::Failed(
                    UpdateRejectReason::MissingPinnedFeed.to_string(),
                ));
                return;
            };
            let pkg_path = match um.package_path_for_asset(&info.TargetFullRelease) {
                Ok(p) => p,
                Err(e) => {
                    set(State::Failed(e.to_string()));
                    return;
                }
            };
            let current = version();
            let policy = UpdateTrustPolicy::runtime_default(&current);
            if let Err(reason) = verify_update_package_before_use(
                &pkg_path,
                &feed_url,
                &info.TargetFullRelease.SHA256,
                &current,
                &policy,
            ) {
                log::error!("update: rejecting fetched package {:?}: {reason}", pkg_path);
                let _ = std::fs::remove_file(&pkg_path);
                set(State::Failed(reason.to_string()));
                return;
            }
            *PENDING.lock().unwrap() = Some(info);
            learn_importance(&v);
            set(State::Ready(v));
        }
        Err(e) => set(State::Failed(e.to_string())),
    }
}

/// Starts the background checks: soon after start, then every 2 hours (when auto-download is
/// on; the Check button works either way). Calls `changed` on the UI thread after each.
pub fn spawn_checks(cx: &mut gpui_kit::App, changed: impl Fn(&mut gpui_kit::App) + 'static) {
    // test copies don't look for updates, unless they fake one (RUSTYFILES_FAKE_UPDATE)
    let fake = std::env::var_os("RUSTYFILES_FAKE_UPDATE").is_some();
    // the Store edition: the Store updates it, the checks below ask the Store (asked first, so that a test copy of the package says
    // so too)
    if rf_win::package::is_packaged() && !fake {
        log::info!(
            "store edition: package {}",
            rf_win::package::full_name().unwrap_or_default()
        );
        set(State::Store);
    }
    if std::env::var_os("RUSTYFILES_CONFIG_DIR").is_some() && !fake {
        return;
    }
    cx.spawn(async move |cx| {
        let mut wait = Duration::from_secs(if fake { 2 } else { 30 });
        loop {
            cx.background_executor().timer(wait).await;
            // a file manager stays open for days: a long gap meant releases waited a day to arrive
            // (GitHub allows 60 unauthenticated calls an hour; this is one call every two hours)
            wait = Duration::from_secs(2 * 3600);
            let (auto, betas) = cx.update(|cx| {
                let s = cx.global::<crate::settings::Settings>();
                (s.auto_update, s.beta_updates)
            });
            set_beta_updates(betas);
            if !auto {
                continue;
            }
            let run = cx
                .background_executor()
                .spawn(async { check_quietly(true) });
            redraw_while_busy(cx).await;
            run.await;
            cx.update(|cx| changed(cx));
        }
    })
    .detach();
}

/// Redraws the windows a few times a second while a check or download runs (progress on About).
pub async fn redraw_while_busy(cx: &mut gpui_kit::AsyncApp) {
    cx.background_executor()
        .timer(Duration::from_millis(50))
        .await;
    while busy() {
        cx.update(|cx| cx.refresh_windows());
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
    }
    cx.update(|cx| cx.refresh_windows());
}

/// Restarts into the downloaded update. DirectLook is asked to quit first (its exe is replaced).
pub fn restart_to_update() {
    // (inside a package the new version would land in the package's private folder: see `applies_update_at_start`)
    if let Some(package) = rf_win::package::full_name() {
        log::warn!("update: not applied, this process runs inside the package {package}");
        return;
    }
    let Some((um, feed_url)) = manager_and_feed() else {
        return;
    };
    let pending = PENDING.lock().unwrap().clone();
    let asset = match pending {
        Some(info) => info.TargetFullRelease.clone(),
        None => match um.get_update_pending_restart() {
            Some(asset) => asset,
            None => return,
        },
    };
    let pkg_path = match um.package_path_for_asset(&asset) {
        Ok(p) => p,
        Err(e) => {
            set(State::Failed(e.to_string()));
            return;
        }
    };
    let current = version();
    let policy = UpdateTrustPolicy::runtime_default(&current);
    if let Err(reason) =
        verify_update_package_before_use(&pkg_path, &feed_url, &asset.SHA256, &current, &policy)
    {
        log::error!(
            "update: refusing to apply unverified cached package {:?}: {reason}",
            pkg_path
        );
        set(State::Failed(reason.to_string()));
        return;
    }
    rf_win::single_instance::send_to(
        &crate::look::ipc::app_name(),
        &crate::look::ipc::Msg::Quit.encode(),
    );
    std::thread::sleep(Duration::from_millis(300));
    // the dock is its own process and holds the exe open too; the new version's start brings it back
    crate::dock::control::stop_for_update();
    // our window with the installer's logo while Velopack applies the update silently (its own
    // box is a plain progress dialog); Velopack's box when that window couldn't start
    let splash = crate::update_splash::launch();
    match um.wait_exit_then_apply_updates(&asset, splash.is_some(), true, Vec::<String>::new()) {
        Ok(()) => {
            // a launch in the next moments must not be forwarded to a process that ends now (see rf_win::handover)
            rf_win::handover::GATE.leave_now();
            std::process::exit(0)
        }
        Err(e) => {
            if let Some(mut s) = splash {
                let _ = s.kill();
            }
            set(State::Failed(e.to_string()));
        }
    }
}

/// Community Enhanced Edition suppresses unsolicited "star on GitHub" banners.
pub fn star_due(_s: &crate::settings::Settings) -> bool {
    false
}

/// Where a coffee is bought (the README's button).
pub const DONATE: &str = "https://www.buymeacoffee.com/ozerguzel";

const DAY_MS: i64 = 24 * 3600 * 1000;

/// Community Enhanced Edition suppresses unsolicited donation banners.
pub fn donate_due(_s: &crate::settings::Settings) -> bool {
    false
}

/// How long the strip stays away after an answer: longer after a coffee than after "later".
pub fn donate_answered(s: &mut crate::settings::Settings, donated: bool) {
    let now = chrono::Utc::now().timestamp_millis();
    s.donate_next_ms = now + if donated { 120 } else { 30 } * DAY_MS;
    s.donate_seen = s.donate_seen.saturating_add(1);
}

/// Counted at each start of the app (not for test copies or a dialog-only start). The very first start of a new install also
/// makes rustyfiles the file manager (`first_start_defaults`).
pub fn count_start(cx: &mut gpui_kit::App) {
    if std::env::var_os("RUSTYFILES_CONFIG_DIR").is_some() {
        return;
    }
    let now = chrono::Utc::now().timestamp_millis();
    let first = cx.global::<crate::settings::Settings>().first_start_ms == 0;
    crate::settings::update(cx, |s| {
        if s.first_start_ms == 0 {
            s.first_start_ms = now;
        }
        s.starts = s.starts.saturating_add(1);
    });
    if first {
        first_start_defaults(cx);
    }
}

/// Community Enhanced Edition never hijacks Windows File Explorer or `catch_explorer_windows` automatically
/// on first start; making RustyFiles the default file manager requires explicit user opt-in in Settings.
fn takes_over_at_first_start(_portable: bool, _other_handler: bool) -> bool {
    false
}

/// A new install opens folders in rustyfiles from the start (the user, 2026-12-07: "otherwise why would they download it"):
/// the default file manager (Win+E, folders on the desktop, other programs' "Show in folder") and the catch of the Explorer windows
/// other programs open, which closes the gap the registration leaves. Existing installs keep what they chose; Quick setup on Home
/// offers it. Both are undone by their switches in Settings and by uninstalling.
fn first_start_defaults(cx: &mut gpui_kit::App) {
    let portable = rf_win::portable::data_dir().is_some();
    cx.spawn(async move |cx| {
        let taken = cx
            .background_executor()
            .spawn(async move {
                let classes = rf_win::default_fm::CLASSES;
                let other = rf_win::default_fm::other_folder_handler(classes)
                    .is_some_and(|o| o.program_exists);
                if !takes_over_at_first_start(portable, other) {
                    return false;
                }
                let Ok(exe) = std::env::current_exe().map(|e| rf_win::package::launch_path(&e))
                else {
                    return false;
                };
                if let Err(e) = rf_win::default_fm::enable(&exe.display().to_string(), classes) {
                    log::warn!("first start: default file manager: {e:#}");
                    return false;
                }
                let on = rf_win::default_fm::is_enabled(classes);
                crate::DEFAULT_FM.store(on, std::sync::atomic::Ordering::Relaxed);
                on
            })
            .await;
        if taken {
            log::warn!("first start: rustyfiles is the file manager");
            let _ =
                cx.update(|cx| crate::settings::update(cx, |s| s.catch_explorer_windows = true));
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{
        DAY_MS, build_stamp, donate_answered, donate_due, is_beta, star_due, takes_betas,
        takes_over_at_first_start, turns_dialogs_on, within,
    };

    #[test]
    fn an_install_never_turns_the_open_save_dialogs_on_without_explicit_opt_in() {
        assert!(!turns_dialogs_on(false, false));
        assert!(!turns_dialogs_on(false, true));
        assert!(!turns_dialogs_on(true, false));
        assert!(!turns_dialogs_on(true, true));
    }

    #[test]
    fn the_build_stamp_reads_year_first() {
        let when = chrono::DateTime::from_timestamp(1_793_000_000, 0).unwrap();
        assert_eq!(build_stamp(&when), "2026.10.26 07:33");
    }

    /// Community Enhanced Edition never automatically takes over File Explorer on first start.
    #[test]
    fn the_first_start_never_takes_over_folders_without_explicit_opt_in() {
        assert!(!takes_over_at_first_start(false, false));
        assert!(!takes_over_at_first_start(true, false));
        assert!(!takes_over_at_first_start(false, true));
    }

    #[test]
    fn upstream_repo_is_rejected_as_community_update_feed_and_sha256_is_enforced() {
        assert_eq!(
            super::valid_community_update_repo("https://github.com/gelenmedya/rustyfiles"),
            None
        );
        assert_eq!(
            super::valid_community_update_repo("https://github.com/GELENMEDYA/RUSTYFILES/"),
            None
        );
        assert_eq!(
            super::valid_community_update_repo("http://insecure.example/repo"),
            None
        );
        assert_eq!(
            super::valid_community_update_repo(
                "https://github.com/example-org/rustyfiles-community-edition/"
            ),
            Some("https://github.com/example-org/rustyfiles-community-edition".to_string())
        );

        let p = std::env::temp_dir().join(format!("rf-upd-sha-{}", std::process::id()));
        std::fs::write(&p, b"community-edition-update-payload").unwrap();
        use sha2::{Digest, Sha256};
        let actual_hex: String = Sha256::digest(b"community-edition-update-payload")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(super::verify_package_sha256(&p, &actual_hex).is_ok());
        assert!(super::verify_package_sha256(&p, &"0".repeat(64)).is_err());
        assert!(super::verify_package_sha256(&p, "short").is_err());
        let _ = std::fs::remove_file(&p);
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn build_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd_meta: Vec<(&str, u32, u32, u32)> = Vec::with_capacity(entries.len());
        for &(name, data) in entries {
            let local_off = out.len() as u32;
            let crc = crc32_ieee(data);
            let len = data.len() as u32;
            let nb = name.as_bytes();
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0x0021u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(nb);
            out.extend_from_slice(data);
            cd_meta.push((name, crc, len, local_off));
        }
        let cd_off = out.len() as u32;
        for (name, crc, len, local_off) in cd_meta {
            let nb = name.as_bytes();
            out.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0x0021u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&local_off.to_le_bytes());
            out.extend_from_slice(nb);
        }
        let cd_size = (out.len() as u32) - cd_off;
        let count = entries.len() as u16;
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn nuspec_xml(id: &str, version: &str, main_exe: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
  <metadata>
    <id>{id}</id>
    <version>{version}</version>
    <title>RustyFiles Community Enhanced</title>
    <authors>Community</authors>
    <description>Hardened edition</description>
    <mainExe>{main_exe}</mainExe>
    <os>win</os>
    <machineArchitecture>x64</machineArchitecture>
  </metadata>
</package>"#
        )
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn update_authenticity_enforces_pinned_signer_feed_product_rollback_and_cached_package_integrity()
     {
        use super::{
            EXPECTED_UPDATE_PRODUCT_ID, PINNED_UPDATE_FEED, PINNED_UPDATE_SIGNER,
            UpdateRejectReason, UpdateTrustPolicy, configured_update_feed_for_policy, manager,
            verify_update_package_before_use,
        };

        assert_eq!(PINNED_UPDATE_SIGNER, None);
        assert_eq!(PINNED_UPDATE_FEED, None);
        let default_policy = UpdateTrustPolicy::runtime_default("1.3.0");
        assert_eq!(
            configured_update_feed_for_policy(
                &default_policy,
                Some("https://github.com/example-org/rustyfiles-ce")
            ),
            None
        );
        assert!(
            manager().is_none(),
            "runtime UpdateManager must stay disabled until signer + feed are pinned"
        );

        // Locate two distinct genuinely Authenticode-signed local PE binaries offline (works in Sandbox and dev workspace):
        let mut ev_candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(env_ev) = std::env::var_os("RF_EVERYTHING_EXE") {
            ev_candidates.push(std::path::PathBuf::from(env_ev));
        }
        ev_candidates.push(std::path::PathBuf::from(
            r"C:\SandboxRun\everything\Everything.exe",
        ));
        if let Some(ws_root) = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(4)
        {
            ev_candidates.push(
                ws_root
                    .join("tools")
                    .join("everything-portable")
                    .join("Everything.exe"),
            );
        }
        let ev_exe = ev_candidates
            .into_iter()
            .find(|p| p.is_file())
            .expect("Everything.exe present in Sandbox or tools/everything-portable");
        let ev_sig =
            rf_win::signature::read(&ev_exe).expect("Everything.exe carries embedded signature");
        assert_eq!(ev_sig.verdict, Ok(()));
        let trusted_test_signer = ev_sig.list[0].signer.clone();
        let ev_bytes = std::fs::read(&ev_exe).expect("read Everything.exe bytes");

        let ms_candidates = [
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            r"C:\Windows\explorer.exe",
            r"C:\Program Files\Windows Defender\MsMpEng.exe",
            r"C:\Windows\System32\ntoskrnl.exe",
        ];
        let (ms_bytes, ms_signer) = ms_candidates
            .iter()
            .find_map(|p| {
                let path = std::path::Path::new(p);
                let sig = rf_win::signature::read(path)?;
                if sig.verdict.is_ok()
                    && !sig.list.is_empty()
                    && sig.list[0].signer != trusted_test_signer
                {
                    let bytes = std::fs::read(path).ok()?;
                    Some((bytes, sig.list[0].signer.clone()))
                } else {
                    None
                }
            })
            .expect("at least one embedded Microsoft-signed PE binary on Windows");
        assert_ne!(trusted_test_signer, ms_signer);

        let dir = std::env::temp_dir().join(format!("rf-astra06-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pinned_feed = "https://github.com/example-org/rustyfiles-ce";
        let pinned_policy = UpdateTrustPolicy {
            pinned_signer: Some(trusted_test_signer.clone()),
            pinned_feed_repo: Some(pinned_feed.to_string()),
            expected_product_id: EXPECTED_UPDATE_PRODUCT_ID.to_string(),
            allow_prerelease: false,
        };
        assert_eq!(
            configured_update_feed_for_policy(
                &pinned_policy,
                Some("https://github.com/other-org/fork")
            ),
            None,
            "env override differing from pinned feed must be refused"
        );
        assert_eq!(
            configured_update_feed_for_policy(&pinned_policy, Some(pinned_feed)),
            Some(pinned_feed.to_string())
        );

        let valid_nuspec = nuspec_xml(EXPECTED_UPDATE_PRODUCT_ID, "1.3.1", "rustyfiles.exe");
        let valid_nupkg_bytes = build_store_zip(&[
            ("RustyFilesCE.nuspec", valid_nuspec.as_bytes()),
            ("lib/net45/rustyfiles.exe", &ev_bytes),
        ]);
        let valid_sha256 = sha256_hex(&valid_nupkg_bytes);
        let valid_pkg = dir.join("RustyFilesCE-1.3.1-full.nupkg");
        std::fs::write(&valid_pkg, &valid_nupkg_bytes).unwrap();

        assert_eq!(
            verify_update_package_before_use(
                &valid_pkg,
                pinned_feed,
                &valid_sha256,
                "1.3.0",
                &pinned_policy
            ),
            Ok("1.3.1".to_string())
        );

        let mut no_signer_policy = pinned_policy.clone();
        no_signer_policy.pinned_signer = None;
        assert_eq!(
            verify_update_package_before_use(
                &valid_pkg,
                pinned_feed,
                &valid_sha256,
                "1.3.0",
                &no_signer_policy
            ),
            Err(UpdateRejectReason::MissingPinnedSigner)
        );

        assert!(matches!(
            verify_update_package_before_use(
                &valid_pkg,
                "https://github.com/attacker-org/rustyfiles-ce",
                &valid_sha256,
                "1.3.0",
                &pinned_policy
            ),
            Err(UpdateRejectReason::UntrustedFeed(_))
        ));
        assert!(matches!(
            verify_update_package_before_use(
                &valid_pkg,
                "https://github.com/gelenmedya/rustyfiles",
                &valid_sha256,
                "1.3.0",
                &pinned_policy
            ),
            Err(UpdateRejectReason::UntrustedFeed(_))
        ));

        let wrong_prod_nuspec = nuspec_xml("rustyfiles", "1.3.1", "rustyfiles.exe");
        let wrong_prod_bytes = build_store_zip(&[
            ("rustyfiles.nuspec", wrong_prod_nuspec.as_bytes()),
            ("lib/net45/rustyfiles.exe", &ev_bytes),
        ]);
        let wrong_prod_sha = sha256_hex(&wrong_prod_bytes);
        let wrong_prod_pkg = dir.join("wrong-prod.nupkg");
        std::fs::write(&wrong_prod_pkg, &wrong_prod_bytes).unwrap();
        assert_eq!(
            verify_update_package_before_use(
                &wrong_prod_pkg,
                pinned_feed,
                &wrong_prod_sha,
                "1.3.0",
                &pinned_policy
            ),
            Err(UpdateRejectReason::WrongProductId {
                expected: EXPECTED_UPDATE_PRODUCT_ID.to_string(),
                actual: "rustyfiles".to_string(),
            })
        );

        assert_eq!(
            verify_update_package_before_use(
                &valid_pkg,
                pinned_feed,
                &valid_sha256,
                "1.3.1",
                &pinned_policy
            ),
            Err(UpdateRejectReason::VersionRollbackOrStale {
                current: "1.3.1".into(),
                candidate: "1.3.1".into(),
            })
        );
        assert_eq!(
            verify_update_package_before_use(
                &valid_pkg,
                pinned_feed,
                &valid_sha256,
                "1.3.2",
                &pinned_policy
            ),
            Err(UpdateRejectReason::VersionRollbackOrStale {
                current: "1.3.2".into(),
                candidate: "1.3.1".into(),
            })
        );
        let beta_nuspec = nuspec_xml(EXPECTED_UPDATE_PRODUCT_ID, "1.3.1-beta.1", "rustyfiles.exe");
        let beta_bytes = build_store_zip(&[
            ("RustyFilesCE.nuspec", beta_nuspec.as_bytes()),
            ("lib/net45/rustyfiles.exe", &ev_bytes),
        ]);
        let beta_sha = sha256_hex(&beta_bytes);
        let beta_pkg = dir.join("beta.nupkg");
        std::fs::write(&beta_pkg, &beta_bytes).unwrap();
        assert_eq!(
            verify_update_package_before_use(
                &beta_pkg,
                pinned_feed,
                &beta_sha,
                "1.3.0",
                &pinned_policy
            ),
            Err(UpdateRejectReason::UnexpectedPrerelease(
                "1.3.1-beta.1".into()
            ))
        );

        let trojan_stub_bytes = build_store_zip(&[
            ("RustyFilesCE.nuspec", valid_nuspec.as_bytes()),
            ("lib/net45/rustyfiles.exe", &ev_bytes),
            (
                "rustyfiles_ExecutionStub.exe",
                b"MZ unsigned injected stub payload",
            ),
        ]);
        let trojan_stub_sha = sha256_hex(&trojan_stub_bytes);
        let trojan_stub_pkg = dir.join("unsigned-stub.nupkg");
        std::fs::write(&trojan_stub_pkg, &trojan_stub_bytes).unwrap();
        assert!(matches!(
            verify_update_package_before_use(&trojan_stub_pkg, pinned_feed, &trojan_stub_sha, "1.3.0", &pinned_policy),
            Err(UpdateRejectReason::UnsignedOrInvalidSignature { binary, .. }) if binary == "rustyfiles_ExecutionStub.exe"
        ));

        let wrong_signer_bytes = build_store_zip(&[
            ("RustyFilesCE.nuspec", valid_nuspec.as_bytes()),
            ("lib/net45/rustyfiles.exe", &ms_bytes),
        ]);
        let wrong_signer_sha = sha256_hex(&wrong_signer_bytes);
        let wrong_signer_pkg = dir.join("wrong-signer.nupkg");
        std::fs::write(&wrong_signer_pkg, &wrong_signer_bytes).unwrap();
        assert_eq!(
            verify_update_package_before_use(
                &wrong_signer_pkg,
                pinned_feed,
                &wrong_signer_sha,
                "1.3.0",
                &pinned_policy
            ),
            Err(UpdateRejectReason::WrongPublisher {
                binary: "lib/net45/rustyfiles.exe".into(),
                expected: trusted_test_signer,
                actual: ms_signer,
            })
        );

        let cached_pkg = dir.join("cached-pending.nupkg");
        std::fs::write(&cached_pkg, &valid_nupkg_bytes).unwrap();
        assert!(
            verify_update_package_before_use(
                &cached_pkg,
                pinned_feed,
                &valid_sha256,
                "1.3.0",
                &pinned_policy
            )
            .is_ok()
        );
        std::fs::write(&cached_pkg, &wrong_signer_bytes).unwrap();
        assert!(matches!(
            verify_update_package_before_use(
                &cached_pkg,
                pinned_feed,
                &valid_sha256,
                "1.3.0",
                &pinned_policy
            ),
            Err(UpdateRejectReason::DigestMismatch { .. })
        ));
        assert_eq!(
            verify_update_package_before_use(&cached_pkg, pinned_feed, "", "1.3.0", &pinned_policy),
            Err(UpdateRejectReason::InvalidDigestFormat)
        );
        let sha1_only_asset = velopack::VelopackAsset {
            PackageId: EXPECTED_UPDATE_PRODUCT_ID.into(),
            Version: "1.3.1".into(),
            Type: "Full".into(),
            FileName: "RustyFilesCE-1.3.1-full.nupkg".into(),
            SHA1: "0000000000000000000000000000000000000000".into(),
            SHA256: String::new(),
            Size: valid_nupkg_bytes.len() as u64,
            NotesMarkdown: String::new(),
            NotesHtml: String::new(),
        };
        assert!(matches!(
            velopack::UpdateManager::verify_package_checksum_strict(&valid_pkg, &sha1_only_asset),
            Err(velopack::Error::ChecksumInvalid(_, expected, _)) if expected.contains("SHA256")
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn snapshot_hkcu_tree(root_path: &str) -> anyhow::Result<Vec<(String, Vec<(String, String)>)>> {
        use windows_registry::CURRENT_USER;
        fn walk(
            base: &str,
            rel: &str,
            out: &mut Vec<(String, Vec<(String, String)>)>,
        ) -> anyhow::Result<()> {
            let full = if rel.is_empty() {
                base.to_string()
            } else {
                format!(r"{base}\{rel}")
            };
            let k = CURRENT_USER
                .open(&full)
                .map_err(|e| anyhow::anyhow!("snapshot_hkcu_tree failed opening '{full}': {e}"))?;
            let mut vals: Vec<(String, String)> = Vec::new();
            let iter = k.values().map_err(|e| {
                anyhow::anyhow!("snapshot_hkcu_tree failed enumerating values of '{full}': {e}")
            })?;
            for (name, val) in iter {
                let hex: String = val.iter().map(|b| format!("{b:02x}")).collect();
                vals.push((name, format!("{:?}:{hex}", val.ty())));
            }
            vals.sort();
            out.push((rel.to_string(), vals));
            let mut children: Vec<String> = k
                .keys()
                .map_err(|e| {
                    anyhow::anyhow!(
                        "snapshot_hkcu_tree failed enumerating subkeys of '{full}': {e}"
                    )
                })?
                .collect();
            children.sort();
            for child in children {
                let child_rel = if rel.is_empty() {
                    child
                } else {
                    format!(r"{rel}\{child}")
                };
                walk(base, &child_rel, out)?;
            }
            Ok(())
        }
        let mut out = Vec::new();
        walk(root_path, "", &mut out)?;
        Ok(out)
    }

    #[test]
    fn shell_and_uninstall_ownership_preserves_upstream_and_changed_handlers_with_exact_before_after_equality()
     {
        use windows_registry::CURRENT_USER;

        let hive = format!(
            r"Software\rustyfiles-ce-astra09-test-{}",
            std::process::id()
        );
        let _ = CURRENT_USER.remove_tree(&hive);
        struct HiveGuard(String);
        impl Drop for HiveGuard {
            fn drop(&mut self) {
                let _ = windows_registry::CURRENT_USER.remove_tree(&self.0);
            }
        }
        let _guard = HiveGuard(hive.clone());

        let classes = format!(r"{hive}\Classes");
        let run_key = format!(r"{hive}\Run");
        let winlogon = format!(r"{hive}\Winlogon");

        let dir = std::env::temp_dir().join(format!("rf-astra09-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ce")).unwrap();
        std::fs::create_dir_all(dir.join("upstream")).unwrap();
        let ce_exe = dir.join("ce").join("rustyfiles.exe");
        let ce_dll = dir.join("ce").join("rustyfiles_dialog.dll");
        let ce_guard = dir.join("ce").join("rustyfiles-shellguard.exe");
        let ce_dl = dir.join("ce").join("directlook.exe");
        let up_exe = dir.join("upstream").join("rustyfiles.exe");
        let up_dll = dir.join("upstream").join("rustyfiles_dialog.dll");
        let up_guard = dir.join("upstream").join("rustyfiles-shellguard.exe");
        let up_dl = dir.join("upstream").join("directlook.exe");
        for f in [
            &ce_exe, &ce_dll, &ce_guard, &ce_dl, &up_exe, &up_dll, &up_guard, &up_dl,
        ] {
            std::fs::write(f, b"MZ-test").unwrap();
        }
        let ce_exe_s = ce_exe.to_string_lossy().into_owned();
        let ce_dll_s = ce_dll.to_string_lossy().into_owned();
        let up_exe_s = up_exe.to_string_lossy().into_owned();
        let up_dll_s = up_dll.to_string_lossy().into_owned();

        // Scenario 1: Fresh install + uninstall leaves empty hive identical
        CURRENT_USER.create(&classes).unwrap();
        let empty_snap = snapshot_hkcu_tree(&hive).unwrap();
        assert!(!super::takes_over_at_first_start(false, false));
        assert!(!rf_win::default_fm::is_enabled_for(&ce_exe_s, &classes));
        assert!(!rf_win::dialog_reg::is_enabled_for_owner(
            &ce_exe_s, &classes
        ));
        super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
            .unwrap();
        assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), empty_snap);

        // Scenario 2: Upstream RustyFiles coexistence (passive uninstall AND opt-in -> rollback)
        let cbase = CURRENT_USER.create(&classes).unwrap();
        let up_cmd = format!("\"{up_exe_s}\" \"%1\"");
        let up_wine = format!("\"{up_exe_s}\"");
        for sub in [
            r"Folder\shell\open\command",
            r"Folder\shell\explore\command",
        ] {
            let k = cbase.create(sub).unwrap();
            k.set_string("", &up_cmd).unwrap();
            k.set_string("DelegateExecute", "").unwrap();
        }
        let k_wine = cbase
            .create(r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command")
            .unwrap();
        k_wine.set_string("", &up_wine).unwrap();
        k_wine.set_string("DelegateExecute", "").unwrap();
        cbase
            .create(r"rustyfiles.Archive\shell\open\command")
            .unwrap()
            .set_string("", &up_cmd)
            .unwrap();
        CURRENT_USER
            .create(format!(r"{hive}\RegisteredApplications"))
            .unwrap()
            .set_string("rustyfiles", format!(r"{hive}\rustyfiles\Capabilities"))
            .unwrap();
        for clsid in [
            "{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}",
            "{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}",
        ] {
            let k = cbase
                .create(format!(r"CLSID\{clsid}\InprocServer32"))
                .unwrap();
            k.set_string("", &up_dll_s).unwrap();
            k.set_string("ThreadingModel", "Apartment").unwrap();
        }
        let rkey = CURRENT_USER.create(&run_key).unwrap();
        rkey.set_string(
            "rustyfiles",
            format!("\"{}\" --background", up_exe.display()),
        )
        .unwrap();
        rkey.set_string(
            "DirectLook",
            format!("\"{}\" --background", up_dl.display()),
        )
        .unwrap();
        CURRENT_USER
            .create(&winlogon)
            .unwrap()
            .set_string("Shell", format!("\"{}\"", up_guard.display()))
            .unwrap();

        let upstream_baseline = snapshot_hkcu_tree(&hive).unwrap();
        assert!(!rf_win::default_fm::is_enabled(&classes));
        assert!(!rf_win::default_fm::is_enabled_for(&ce_exe_s, &classes));
        assert!(!rf_win::dialog_reg::is_enabled(&classes));
        assert!(!rf_win::dialog_reg::any_ours_for_owner(&ce_exe_s, &classes));
        super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
            .unwrap();
        assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), upstream_baseline);

        rf_win::default_fm::enable(&ce_exe_s, &classes).unwrap();
        rf_win::dialog_reg::enable_for_owner(&ce_dll_s, &ce_exe_s, &classes).unwrap();
        rf_win::dialogs::set_run_value_in_for_exe(
            &run_key,
            rf_win::dialogs::RUN_VALUE,
            &ce_exe,
            &["--background"],
            true,
        )
        .unwrap();
        assert!(rf_win::default_fm::is_enabled_for(&ce_exe_s, &classes));
        assert!(rf_win::dialog_reg::is_enabled_for_owner(
            &ce_exe_s, &classes
        ));
        assert_ne!(snapshot_hkcu_tree(&hive).unwrap(), upstream_baseline);

        super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
            .unwrap();
        assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), upstream_baseline);
        super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
            .unwrap();
        assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), upstream_baseline);

        // Scenario 3: Clean hive opt-in -> rollback exact before/after equality
        let _ = CURRENT_USER.remove_tree(&hive);
        CURRENT_USER.create(&classes).unwrap();
        let clean_baseline = snapshot_hkcu_tree(&hive).unwrap();

        rf_win::default_fm::enable(&ce_exe_s, &classes).unwrap();
        rf_win::dialog_reg::enable_for_owner(&ce_dll_s, &ce_exe_s, &classes).unwrap();
        CURRENT_USER
            .create(&winlogon)
            .unwrap()
            .set_string("Shell", format!("\"{}\"", ce_guard.display()))
            .unwrap();
        rf_win::dialogs::set_run_value_in_for_exe(
            &run_key,
            "DirectLookCE",
            &ce_dl,
            &["--background"],
            true,
        )
        .unwrap();
        rf_win::dialogs::set_run_value_in_for_exe(
            &run_key,
            rf_win::dialogs::RUN_VALUE,
            &ce_exe,
            &["--background"],
            true,
        )
        .unwrap();

        super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
            .unwrap();
        CURRENT_USER
            .open(&hive)
            .unwrap()
            .remove_tree("Winlogon")
            .ok();
        CURRENT_USER.open(&hive).unwrap().remove_tree("Run").ok();
        assert_eq!(
            snapshot_hkcu_tree(&hive).unwrap(),
            clean_baseline,
            "clean hive opt-in followed by uninstall must return Classes & vendor state to exact baseline"
        );

        // Scenario 4: Changed handler after CE opt-in (user switches to OneCommander / OtherDialog)
        rf_win::default_fm::enable(&ce_exe_s, &classes).unwrap();
        rf_win::dialog_reg::enable_for_owner(&ce_dll_s, &ce_exe_s, &classes).unwrap();

        let oc_cmd = r#""C:\Tools\OneCommander\OneCommander.exe" "%1""#;
        let cbase = CURRENT_USER.create(&classes).unwrap();
        cbase
            .create(r"Folder\shell\open\command")
            .unwrap()
            .set_string("", oc_cmd)
            .unwrap();
        cbase
            .create(r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command")
            .unwrap()
            .set_string("", oc_cmd)
            .unwrap();
        cbase
            .create(r"CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\InprocServer32")
            .unwrap()
            .set_string("", r"C:\Tools\OtherDialog.dll")
            .unwrap();

        super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
            .unwrap();

        assert_eq!(
            cbase
                .open(r"Folder\shell\open\command")
                .unwrap()
                .get_string("")
                .unwrap(),
            oc_cmd,
            "changed Folder\\shell\\open handler must survive CE uninstall"
        );
        assert_eq!(
            cbase
                .open(r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command")
                .unwrap()
                .get_string("")
                .unwrap(),
            oc_cmd,
            "changed RecycleBin CLSID handler must survive CE uninstall"
        );
        assert_eq!(
            cbase
                .open(r"CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\InprocServer32")
                .unwrap()
                .get_string("")
                .unwrap(),
            r"C:\Tools\OtherDialog.dll",
            "changed FileOpenDialog CLSID must survive CE uninstall"
        );
        assert!(
            cbase.open(r"Folder\shell\explore\command").is_err(),
            "unchanged CE Folder\\shell\\explore must be cleaned up"
        );
        assert!(
            cbase
                .open(r"CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}")
                .is_err(),
            "unchanged CE FileSaveDialog CLSID must be cleaned up"
        );

        // Scenario 5: Cleanup error surfacing on write-denied disposable scratch subkey
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                string_sd: *const u16,
                revision: u32,
                out_sd: *mut *mut std::ffi::c_void,
                out_size: *mut u32,
            ) -> i32;
            fn RegOpenKeyExW(
                hkey: isize,
                subkey: *const u16,
                options: u32,
                sam_desired: u32,
                out_key: *mut isize,
            ) -> i32;
            fn RegSetKeySecurity(hkey: isize, sec_info: u32, sd: *mut std::ffi::c_void) -> i32;
            fn RegCloseKey(hkey: isize) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LocalFree(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        }
        fn apply_dacl_to_hkcu_subkey(subkey: &str, sddl: &str) {
            const HKEY_CURRENT_USER: isize = -0x7FFF_FFFFisize;
            const WRITE_DAC: u32 = 0x0004_0000;
            const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
            let wsub: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
            let wsddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
                assert_ne!(
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        wsddl.as_ptr(),
                        1,
                        &mut sd,
                        std::ptr::null_mut(),
                    ),
                    0
                );
                let mut hk: isize = 0;
                assert_eq!(
                    RegOpenKeyExW(HKEY_CURRENT_USER, wsub.as_ptr(), 0, WRITE_DAC, &mut hk),
                    0
                );
                let rc = RegSetKeySecurity(hk, DACL_SECURITY_INFORMATION, sd);
                let _ = RegCloseKey(hk);
                let _ = LocalFree(sd);
                assert_eq!(rc, 0);
            }
        }

        cbase
            .create(r"Folder\shell\open\command")
            .unwrap()
            .set_string("", oc_cmd)
            .unwrap();
        rf_win::default_fm::enable(&ce_exe_s, &classes).unwrap();
        let locked_subkey = format!(r"{classes}\Folder\shell\open\command");
        apply_dacl_to_hkcu_subkey(&locked_subkey, "D:P(D;;0x0002;;;WD)(A;;0xF003D;;;WD)");
        let err_res =
            super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false);
        apply_dacl_to_hkcu_subkey(&locked_subkey, "D:(A;OICI;KA;;;WD)");
        let err_msg = err_res
            .expect_err("registry write denial must surface an explicit cleanup Err")
            .to_string();
        assert!(
            err_msg.contains("default_fm cleanup:"),
            "expected default_fm cleanup error, got: {err_msg}"
        );
        super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
            .unwrap();

        // Scenario 6: Pre-existing foreign siblings, empty keys, REG_EXPAND_SZ / REG_DWORD types,
        // denied enumeration fail-closed, retryable cleanup, and changed arguments on same EXE
        {
            let _ = CURRENT_USER.remove_tree(&hive);
            let cbase = CURRENT_USER.create(&classes).unwrap();
            cbase
                .create(r"Folder\shell\open")
                .unwrap()
                .set_expand_string("Icon", r"%SystemRoot%\explorer.exe,0")
                .unwrap();
            cbase
                .create(r"Folder\shell\open\ddeexec")
                .unwrap()
                .set_string("", "[ViewFolder(\"%l\", %I, %S)]")
                .unwrap();
            cbase.create(r"Folder\shell\explore").unwrap();
            cbase
                .create(r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\InProcServer32")
                .unwrap()
                .set_expand_string("", r"%SystemRoot%\system32\shell32.dll")
                .unwrap();
            cbase
                .create(r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}")
                .unwrap()
                .set_u32("Attributes", 0x2000_0000)
                .unwrap();
            cbase
                .create(r"CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\TreatAs")
                .unwrap()
                .set_string("", "{00000000-0000-0000-0000-000000000000}")
                .unwrap();
            let fo_inproc = cbase
                .create(r"CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\InprocServer32")
                .unwrap();
            fo_inproc
                .set_expand_string("", r"%SystemRoot%\System32\comdlg32.dll")
                .unwrap();
            fo_inproc.set_u32("CustomFlags", 77).unwrap();
            cbase
                .create(r"CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}")
                .unwrap();
            cbase.create(".zip").unwrap();

            let complex_baseline = snapshot_hkcu_tree(&hive).unwrap();
            rf_win::default_fm::enable(&ce_exe_s, &classes).unwrap();
            rf_win::dialog_reg::enable_for_owner(&ce_dll_s, &ce_exe_s, &classes).unwrap();
            assert_ne!(snapshot_hkcu_tree(&hive).unwrap(), complex_baseline);

            let enum_denied_key = format!(
                r"{classes}\CLSID\{{52205fd8-5dfb-447d-801a-d0b52f2e83e1}}\shell\opennewwindow"
            );
            apply_dacl_to_hkcu_subkey(&enum_denied_key, "D:P(D;;0x0009;;;WD)(A;;0xF0036;;;WD)");
            let snap_denied = snapshot_hkcu_tree(&hive);
            let cleanup_denied = super::run_ce_uninstall_registry_cleanup(
                &ce_exe, &classes, &run_key, &winlogon, false,
            );
            apply_dacl_to_hkcu_subkey(&enum_denied_key, "D:(A;OICI;KA;;;WD)");

            assert!(snap_denied.is_err());
            assert!(cleanup_denied.is_err());

            super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
                .unwrap();
            assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), complex_baseline);
            super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
                .unwrap();
            assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), complex_baseline);

            // 6b. Changed arguments on the SAME CE EXE & changed ThreadingModel on CE's DLL:
            let _ = CURRENT_USER.remove_tree(&hive);
            let cbase = CURRENT_USER.create(&classes).unwrap();
            rf_win::default_fm::enable(&ce_exe_s, &classes).unwrap();
            rf_win::dialog_reg::enable_for_owner(&ce_dll_s, &ce_exe_s, &classes).unwrap();

            let custom_open_args = format!("\"{ce_exe_s}\" --new-window \"%1\"");
            cbase
                .create(r"Folder\shell\open\command")
                .unwrap()
                .set_string("", &custom_open_args)
                .unwrap();
            cbase
                .create(r"CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\InprocServer32")
                .unwrap()
                .set_string("ThreadingModel", "Both")
                .unwrap();

            super::run_ce_uninstall_registry_cleanup(&ce_exe, &classes, &run_key, &winlogon, false)
                .unwrap();
            assert_eq!(
                cbase
                    .open(r"Folder\shell\open\command")
                    .unwrap()
                    .get_string("")
                    .unwrap(),
                custom_open_args
            );
            assert_eq!(
                cbase
                    .open(r"CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\InprocServer32")
                    .unwrap()
                    .get_string("ThreadingModel")
                    .unwrap(),
                "Both"
            );
            assert!(cbase.open(r"Folder\shell\explore").is_err());
            assert!(
                cbase
                    .open(r"CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}")
                    .is_err()
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
    use std::time::Duration;

    /// Manual, needs the network: the update source's TLS setup (vendor/velopack: Windows' certificate store, issue 121) reaches
    /// GitHub. `cargo test -p rf-app --lib installer::tests::github_answers_through_the_windows_store -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn github_answers_through_the_windows_store() {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .into();
        let body = agent
            .get("https://api.github.com/repos/byahmadammar/rustyfiles-ce/releases?per_page=1")
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        println!("{} bytes", body.len());
        assert!(body.contains("tag_name"));
    }

    #[test]
    fn a_beta_is_a_version_with_a_pre_release_part() {
        assert!(is_beta("0.7.0-beta.1"));
        assert!(is_beta("1.0.0-rc.2+build.5"));
        assert!(!is_beta("0.6.5"));
        assert!(!is_beta("0.7.0"));
        assert!(!is_beta("0.7.0+with-a-hyphen-in-the-build-part"));
        assert!(!is_beta(""));
    }

    #[test]
    fn a_check_that_does_not_come_back_is_given_up_on() {
        assert_eq!(
            within(Duration::from_millis(30), || {
                std::thread::sleep(Duration::from_millis(400));
                7
            }),
            None
        );
        assert_eq!(within(Duration::from_secs(5), || 7), Some(7));
    }

    #[test]
    fn an_ordinary_copy_takes_betas_only_when_its_switch_is_on_and_a_beta_always_does() {
        assert!(
            !takes_betas(false, "0.6.5"),
            "the installed copies of today: a beta is never downloaded by itself"
        );
        assert!(!takes_betas(false, "0.7.0"));
        assert!(takes_betas(true, "0.7.0"));
        assert!(
            takes_betas(false, "0.7.0-beta.1"),
            "installed by hand: the next betas and then the release"
        );
        assert!(takes_betas(true, "0.7.0-beta.1"));
        // the default of the setting is off
        assert!(!crate::settings::Settings::default().beta_updates);
    }

    #[test]
    fn coffee_and_star_strips_are_suppressed_in_community_edition() {
        let now = chrono::Utc::now().timestamp_millis();
        let mut s = crate::settings::Settings::default();
        s.first_start_ms = now - 30 * DAY_MS;
        s.starts = 100;
        assert!(!star_due(&s));
        assert!(!donate_due(&s));
        donate_answered(&mut s, false);
        assert_eq!(s.donate_seen, 1);
        donate_answered(&mut s, true);
        assert!(s.donate_next_ms - now >= 119 * DAY_MS);
    }
}

#[cfg(test)]
mod delta_tests {
    use super::deltas_are_the_smaller_download;

    const MB: u64 = 1024 * 1024;

    /// With the sizes of our own releases (0.7.2 to 0.8.0: deltas of 10.0, 9.6, 9.7, 10.0 and 11.5 MB, a full package of 38.8 MB).
    #[test]
    fn deltas_are_taken_only_while_they_are_less_to_download() {
        let full = 388 * MB / 10;
        let chain = [
            115 * MB / 10,
            100 * MB / 10,
            97 * MB / 10,
            96 * MB / 10,
            100 * MB / 10,
        ];
        assert!(
            deltas_are_the_smaller_download(&chain[..1], full),
            "one release behind: 11.5 MB"
        );
        assert!(
            deltas_are_the_smaller_download(&chain[..2], full),
            "two behind: 21.5 MB"
        );
        assert!(
            deltas_are_the_smaller_download(&chain[..3], full),
            "three behind: 31.2 MB"
        );
        assert!(
            !deltas_are_the_smaller_download(&chain[..4], full),
            "four behind: 40.8 MB is more than the full package"
        );
        assert!(!deltas_are_the_smaller_download(&chain, full));
    }

    #[test]
    fn nothing_to_chain_or_an_unknown_size_means_the_full_package() {
        assert!(!deltas_are_the_smaller_download(&[], 40 * MB));
        assert!(
            !deltas_are_the_smaller_download(&[5 * MB], 0),
            "a feed that does not tell the full package's size"
        );
        assert!(
            deltas_are_the_smaller_download(&[0], 40 * MB),
            "a delta of unknown size is still tried: Velopack falls back by itself"
        );
        assert!(
            !deltas_are_the_smaller_download(&[u64::MAX, 1], u64::MAX),
            "no overflow"
        );
        assert!(
            !deltas_are_the_smaller_download(&[40 * MB], 40 * MB),
            "the same size: the full package, which needs no patching"
        );
    }
}

#[cfg(test)]
mod start_apply_tests {
    use super::applies_update_at_start;

    /// A waiting update is applied when the user opens rustyfiles, and never by a process started behind the user's back.
    #[test]
    fn only_a_start_the_user_means_applies_a_waiting_update() {
        for open in [
            None,
            Some(r"C:\Users\x\Documents"),
            Some("D:\\"),
            Some("report.pdf"),
            Some("--settings=dock"),
            Some("--settings=speed"),
        ] {
            assert!(
                applies_update_at_start(open, false, Some("1.2.2"), None),
                "{open:?}"
            );
            assert!(
                !applies_update_at_start(open, true, Some("1.2.2"), None),
                "{open:?} inside a package: the new version would land in its private folder"
            );
            // Later on the card put this version off (issue 2076): it waits for the Restart button
            assert!(
                !applies_update_at_start(open, false, Some("1.2.2"), Some("1.2.2")),
                "{open:?} put off with Later"
            );
            // a newer version than the one put off was never dismissed
            assert!(
                applies_update_at_start(open, false, Some("1.2.3"), Some("1.2.2")),
                "{open:?} newer than the dismissed one"
            );
        }
        for side in [
            "--pick",
            "--dock",
            "--shell",
            "--quick-search",
            "--no-window",
            "--update-splash",
            "--bar-preview",
            "--shell-probe",
            "--veloapp-updated",
            "--veloapp-obsolete",
            "--open-with-folder",
        ] {
            assert!(
                !applies_update_at_start(Some(side), false, Some("1.2.2"), None),
                "{side}"
            );
        }
    }
}

#[cfg(test)]
mod important_tests {
    use super::{IMPORTANT_MARK, any_important, version_parts};

    #[test]
    fn versions_are_read_as_numbers() {
        assert_eq!(version_parts("v0.8.7"), Some((0, 8, 7)));
        assert_eq!(version_parts("0.10.0-beta.2"), Some((0, 10, 0)));
        assert_eq!(version_parts("0.8"), None);
        assert!(
            version_parts("0.10.0") > version_parts("0.9.12"),
            "numbers, not text"
        );
    }

    #[test]
    fn an_update_is_important_when_a_release_on_the_way_is_marked() {
        let notes = |important: bool| {
            if important {
                format!("## Fixed\n{IMPORTANT_MARK}\n- the dock")
            } else {
                "## Fixed\n- a typo".to_string()
            }
        };
        let rel = |tag: &str, imp: bool| (tag.to_string(), notes(imp));
        let list = vec![
            rel("v0.8.9", false),
            rel("v0.8.8", false),
            rel("v0.8.7", true),
            rel("v0.8.6", false),
        ];
        assert!(
            any_important(&list, "0.8.6", "0.8.9"),
            "0.8.7 is on the way from 0.8.6 to 0.8.9"
        );
        assert!(any_important(&list, "0.8.6", "0.8.7"));
        assert!(
            !any_important(&list, "0.8.7", "0.8.9"),
            "already past the important one"
        );
        assert!(
            !any_important(&list, "0.8.5", "0.8.6"),
            "the important one is after the target"
        );
        assert!(!any_important(&[rel("v0.8.7", false)], "0.8.6", "0.8.7"));
        assert!(
            !any_important(&list, "x", "0.8.9"),
            "an unreadable version: ordinary"
        );
    }
}

#[cfg(test)]
mod waiting_tests {
    use super::newer_than_waiting;

    /// A release that came out after an update was downloaded replaces it; the same or an older one does not (the user, 2026-12-08).
    #[test]
    fn a_newer_release_replaces_the_update_that_waits_for_the_restart() {
        assert!(newer_than_waiting("1.1.6", "1.1.5"));
        assert!(newer_than_waiting("1.2.0", "1.1.9"));
        assert!(newer_than_waiting("2.0.0", "1.10.3"));
        assert!(!newer_than_waiting("1.1.5", "1.1.5"));
        assert!(!newer_than_waiting("1.1.4", "1.1.5"));
        // a release beats its own pre-release, and pre-releases go by their numbers
        assert!(newer_than_waiting("1.1.5", "1.1.5-beta.1"));
        assert!(!newer_than_waiting("1.1.5-beta.1", "1.1.5"));
        assert!(newer_than_waiting("1.1.5-beta.2", "1.1.5-beta.1"));
        assert!(newer_than_waiting("1.1.6-beta.1", "1.1.5"));
        // the local packages' names ("-local.N") and a leading v
        assert!(newer_than_waiting("v1.1.6", "1.1.5-local.4"));
        assert!(!newer_than_waiting("1.1.5-local.3", "1.1.5-local.4"));
    }

    #[test]
    fn a15_ce_semver_ordering_channel_filter_and_invalid_tags() {
        use super::evaluate_ce_release_tag;
        // Older / equal / newer
        assert!(!evaluate_ce_release_tag("1.3.0", "ce-1.2.9", false).unwrap());
        assert!(!evaluate_ce_release_tag("1.3.0", "ce-v1.3.0", false).unwrap());
        assert!(evaluate_ce_release_tag("1.3.0", "ce-1.3.1", false).unwrap());
        assert!(evaluate_ce_release_tag("1.3.0", "v1.4.0+build.5", false).unwrap());
        // Stable vs prerelease & numeric beta comparison
        assert!(evaluate_ce_release_tag("1.3.0-beta.1", "ce-1.3.0", false).unwrap());
        assert!(!evaluate_ce_release_tag("1.3.0", "ce-1.3.1-beta.1", false).unwrap());
        assert!(evaluate_ce_release_tag("1.3.0", "ce-1.3.1-beta.1", true).unwrap());
        assert!(evaluate_ce_release_tag("1.3.1-beta.2", "ce-1.3.1-beta.10", true).unwrap());
        assert!(!evaluate_ce_release_tag("1.3.1-beta.10", "ce-1.3.1-beta.2", true).unwrap());
        // Malformed tags fail with Err
        for bad in ["", "nightly", "1.3", "ce-v1.x.0", "1.3.0-"] {
            assert!(
                evaluate_ce_release_tag("1.3.0", bad, true).is_err(),
                "must reject {bad:?}"
            );
        }
    }

    #[test]
    fn a15_v3_ce_beta_normalization_leading_zeros_and_offline_feed_json() {
        use super::{
            CE_APP_VERSION, CeSemVer, evaluate_ce_release_tag, evaluate_ce_releases_feed_json,
        };
        assert_eq!(CE_APP_VERSION, "1.3.0-ce.2");

        let v1 = CeSemVer::parse("1.3.0-ce.1").unwrap();
        let v2 = CeSemVer::parse("1.3.0-ce.2").unwrap();
        let v2_tag = CeSemVer::parse("ce-1.3.0-beta.2").unwrap();
        let v3 = CeSemVer::parse("1.3.0-ce.3").unwrap();
        let stable = CeSemVer::parse("1.3.0").unwrap();
        assert_eq!(v2, v2_tag, "ce-1.3.0-beta.2 must equal 1.3.0-ce.2");
        assert!(v1 < v2 && v2 < v3 && v3 < stable);

        assert!(evaluate_ce_release_tag("1.3.0-ce.2", "ce-1.3.0-beta.2", true).unwrap() == false);
        assert!(evaluate_ce_release_tag("1.3.0-ce.2", "ce-1.3.0-beta.3", true).unwrap());
        assert!(!evaluate_ce_release_tag("1.3.0-ce.2", "ce-1.3.0-beta.3", false).unwrap());
        assert!(evaluate_ce_release_tag("1.3.0-ce.2", "ce-1.3.0", false).unwrap());

        for bad in [
            "01.3.0",
            "1.03.0",
            "1.3.00",
            "1.3.0-ce.01",
            "ce-1.3.0-beta.02",
            "vv1.3.0",
            "ce-1.3.0-beta.abc..1",
        ] {
            assert!(CeSemVer::parse(bad).is_err(), "must reject {bad:?}");
        }

        // Offline GitHub API JSON array fixture: draft ignored, prerelease filtered by channel.
        let feed_array = r#"[
            {"tag_name":"ce-1.3.0-beta.9","draft":true,"prerelease":true,"html_url":"https://github.com/byahmadammar/rustyfiles-ce/releases/tag/ce-1.3.0-beta.9"},
            {"tag_name":"ce-1.3.0-beta.3","draft":false,"prerelease":true,"html_url":"https://github.com/byahmadammar/rustyfiles-ce/releases/tag/ce-1.3.0-beta.3"},
            {"tag_name":"ce-1.3.0-beta.2","draft":false,"prerelease":true,"html_url":"https://github.com/byahmadammar/rustyfiles-ce/releases/tag/ce-1.3.0-beta.2"},
            {"tag_name":"ce-1.2.9","draft":false,"prerelease":false,"html_url":"https://github.com/byahmadammar/rustyfiles-ce/releases/tag/ce-1.2.9"}
        ]"#;
        let beta = evaluate_ce_releases_feed_json(feed_array, "1.3.0-ce.2", true).unwrap();
        assert_eq!(beta.latest_tag, "ce-1.3.0-beta.3");
        assert!(beta.is_newer);

        let stable_ch = evaluate_ce_releases_feed_json(feed_array, "1.3.0-ce.2", false).unwrap();
        assert_eq!(stable_ch.latest_tag, "ce-1.2.9");
        assert!(!stable_ch.is_newer);

        // Single release object fixture
        let single_obj = r#"{"tag_name":"ce-1.3.0","draft":false,"prerelease":false,"html_url":"https://evil.example/fake"}"#;
        let rel = evaluate_ce_releases_feed_json(single_obj, "1.3.0-ce.2", false).unwrap();
        assert_eq!(rel.latest_tag, "ce-1.3.0");
        assert!(rel.is_newer);
        assert_eq!(rel.release_url, super::CE_RELEASES_PAGE_URL);
    }
}
