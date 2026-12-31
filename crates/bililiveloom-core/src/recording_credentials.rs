//! Recording credential bridge (explicit, read-only, fail-closed).
//!
//! biliup owns the login cookies. This module reads the credential file of one
//! explicitly selected managed account. The dedicated play-info request and
//! optional danmaku transport load their own minimum fields. Neither stores
//! cookies in session state or in any generic HTTP client.
//!
//! # Selection boundary
//!
//! * The selector is the application-side `Account.id` resolved per room:
//!   `RoomOverrides.recording_account` (inherit / explicit anonymous / explicit
//!   account) layered over `Settings.recording_account_id` (empty means
//!   anonymous, the default) and frozen into the session's
//!   `AttemptConfigSnapshot`. It is never derived from the upload default
//!   `Settings.biliup_account` or biliup's active account.
//! * The selected account must already be in the account metadata store and be
//!   usable (`uid` known, `status` valid/expiring). A missing, unusable or
//!   unreadable selection starts the transport anonymously and marks the
//!   session `Degraded` with a fixed reason; it never falls back to another
//!   account.
//!
//! # File boundary (verified against biliup 1.5.1)
//!
//! biliup resolves its config directory to `$BILIUP_CONFIG_DIR` when set,
//! otherwise the OS config directory + `biliup` (`%APPDATA%\biliup` on Windows,
//! `$XDG_CONFIG_HOME/biliup` or `~/.config/biliup` on Linux,
//! `~/Library/Application Support/biliup` on macOS). A named managed account is
//! stored at `<config_dir>/accounts/<name>.json`; the spike confirmed the file
//! is plaintext JSON with `cookie_info.cookies: [{name, value}]` (plus
//! `token_info`/`sso` fields that this module never reads). The account
//! registry `<config_dir>/accounts.json` and the legacy `<config_dir>/cookies.json`
//! are deliberately never consulted here.
//!
//! The file name is built only from `Account.backend_key` after the shared
//! biliup name validation (no separators, no leading dot, ASCII only) and a
//! Windows reserved-device-name check. Symlinks/reparse points, directories
//! and oversized files are rejected; the read is capped at
//! [`MAX_CREDENTIAL_FILE_BYTES`]. Only the three cookies the transport needs
//! (`SESSDATA`, `DedeUserID`, optional `buvid3`) are copied into the
//! credential; OAuth access/refresh tokens and other cookies are never used.
//! The file's `DedeUserID` must equal the selected account's `uid`.
//!
//! # Lifetime / privacy
//!
//! The returned [`DanmakuCredentialLease`] owns the only in-memory copy. It is
//! moved into the crate's transport configuration at session start and is
//! dropped when the transport is dropped. There is no cache, no disk copy, no
//! logging and no serialization; the non-secret metadata (`DanmakuAuthSnapshot`)
//! is what gets persisted on the `DanmakuSession` row. Errors contain fixed
//! text only — never a path or a cookie value. Accepted limits: the credential
//! is plaintext in same-user process memory (no zeroize/keyring) and relies on
//! biliup's file permissions; the pre-open symlink check has a small
//! check-then-open window, mitigated by re-checking the opened handle's
//! metadata and the bounded read.

use crate::biliup::validate_account_name;
use crate::models::{Account, AccountPlatform, AccountProvider};
use crate::recording::{
    DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE, DanmakuAuthMode, DanmakuAuthSnapshot,
    recording_account_id_is_valid,
};
use bililiveloom_danmaku::DanmakuCredentials;
use serde::Deserialize;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Upper bound for one account credential file. biliup's managed account files
/// are a few KiB; anything larger is rejected before it is buffered.
pub(crate) const MAX_CREDENTIAL_FILE_BYTES: u64 = 1024 * 1024;

/// Fixed, non-secret credential-load failures. `Display`/`Debug` never include
/// a path, account alias or cookie value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialError {
    InvalidAccountName,
    ConfigDirUnavailable,
    NotFound,
    UnsafePath,
    TooLarge,
    Unreadable,
    Malformed,
    MissingCookie,
    InvalidCookie,
    UidMismatch,
}

impl CredentialError {
    /// Stable machine-readable code (safe to log/test).
    #[cfg(test)]
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::InvalidAccountName => "invalid_account_name",
            Self::ConfigDirUnavailable => "config_dir_unavailable",
            Self::NotFound => "not_found",
            Self::UnsafePath => "unsafe_path",
            Self::TooLarge => "too_large",
            Self::Unreadable => "unreadable",
            Self::Malformed => "malformed",
            Self::MissingCookie => "missing_cookie",
            Self::InvalidCookie => "invalid_cookie",
            Self::UidMismatch => "uid_mismatch",
        }
    }
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InvalidAccountName => "invalid biliup account name",
            Self::ConfigDirUnavailable => "biliup config directory is unavailable",
            Self::NotFound => "biliup account credential file not found",
            Self::UnsafePath => "biliup account credential path rejected",
            Self::TooLarge => "biliup account credential file too large",
            Self::Unreadable => "biliup account credential file unreadable",
            Self::Malformed => "biliup account credential file malformed",
            Self::MissingCookie => "biliup account credential is missing SESSDATA or DedeUserID",
            Self::InvalidCookie => "biliup account credential is invalid",
            Self::UidMismatch => "biliup account credential UID does not match the account",
        };
        f.write_str(text)
    }
}

impl std::error::Error for CredentialError {}

/// Read-only source of one account's in-memory danmaku credentials.
///
/// Implementations must not cache, log, persist or refresh credentials.
pub(crate) trait RecordingCredentialProvider: Send + Sync {
    /// Load the credential for `backend_key` and verify that its
    /// `DedeUserID` cookie equals `expected_uid`.
    fn load(
        &self,
        backend_key: &str,
        expected_uid: u64,
    ) -> Result<DanmakuCredentials, CredentialError>;
}

/// Reads `<config_dir>/accounts/<name>.json` created by biliup's managed
/// account store. Never consults the registry's active account, the legacy
/// `cookies.json`, or any path taken from JSON.
pub(crate) struct BiliupAccountFileProvider {
    accounts_dir: PathBuf,
}

impl BiliupAccountFileProvider {
    /// Provider rooted at a specific `accounts` directory (tests/fixtures).
    pub(crate) fn new(accounts_dir: impl Into<PathBuf>) -> Self {
        Self {
            accounts_dir: accounts_dir.into(),
        }
    }

    /// Provider using biliup's own config-dir resolution: `$BILIUP_CONFIG_DIR`,
    /// then the OS config directory + `biliup`.
    pub(crate) fn from_env() -> Result<Self, CredentialError> {
        let config_dir = biliup_config_dir().ok_or(CredentialError::ConfigDirUnavailable)?;
        Ok(Self::new(config_dir.join("accounts")))
    }

    fn read_account_file(&self, name: &str) -> Result<Vec<u8>, CredentialError> {
        let dir_meta =
            std::fs::symlink_metadata(&self.accounts_dir).map_err(map_io_error)?;
        if is_link_or_reparse(&dir_meta) || !dir_meta.is_dir() {
            return Err(CredentialError::UnsafePath);
        }
        let path = self.accounts_dir.join(format!("{name}.json"));
        let meta = std::fs::symlink_metadata(&path).map_err(map_io_error)?;
        if is_link_or_reparse(&meta) || !meta.is_file() {
            return Err(CredentialError::UnsafePath);
        }
        if meta.len() > MAX_CREDENTIAL_FILE_BYTES {
            return Err(CredentialError::TooLarge);
        }
        let mut file = File::open(&path).map_err(map_io_error)?;
        // Re-check the opened handle: a swap after the lstat above must not let
        // a non-regular file or an oversized file through.
        let opened = file.metadata().map_err(map_io_error)?;
        if !opened.is_file() {
            return Err(CredentialError::UnsafePath);
        }
        if opened.len() > MAX_CREDENTIAL_FILE_BYTES {
            return Err(CredentialError::TooLarge);
        }
        let mut bytes = Vec::with_capacity(
            opened.len().min(MAX_CREDENTIAL_FILE_BYTES) as usize,
        );
        (&mut file)
            .take(MAX_CREDENTIAL_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(map_io_error)?;
        if bytes.len() as u64 > MAX_CREDENTIAL_FILE_BYTES {
            return Err(CredentialError::TooLarge);
        }
        Ok(bytes)
    }
}

impl BiliupAccountFileProvider {
    fn cookies(&self, backend_key: &str) -> Result<Vec<StoredCookie>, CredentialError> {
        let name = credential_account_name(backend_key)?;
        let bytes = self.read_account_file(&name)?;
        let parsed: CredentialFile =
            serde_json::from_slice(&bytes).map_err(|_| CredentialError::Malformed)?;
        Ok(parsed.cookie_info.map(|info| info.cookies).unwrap_or_default())
    }
}

/// Deliberately has no Debug, Clone or serialization implementation.
pub(crate) struct PlayCredential {
    header: String,
    #[cfg(test)]
    pub(crate) uid: u64,
}

impl PlayCredential {
    pub(crate) fn load(account: &Account, expected_uid: u64) -> Result<Self, CredentialError> {
        if !eligible_for_recording(account) || account.uid != Some(expected_uid) {
            return Err(CredentialError::UidMismatch);
        }
        let cookies = BiliupAccountFileProvider::from_env()?.cookies(&account.backend_key)?;
        let header = recording_cookie(&cookies, expected_uid, false)?;
        Ok(Self { header, #[cfg(test)] uid: expected_uid })
    }

    pub(crate) fn header(&self) -> &str {
        &self.header
    }
}

impl RecordingCredentialProvider for BiliupAccountFileProvider {
    fn load(
        &self,
        backend_key: &str,
        expected_uid: u64,
    ) -> Result<DanmakuCredentials, CredentialError> {
        build_credentials(&self.cookies(backend_key)?, expected_uid)
    }
}

/// Name validation shared by credential resolution and the UI account picker.
///
/// biliup's safe filename rule plus a defense-in-depth check that the result is
/// a single plain path component (never a drive/prefix/separator) and never a
/// Windows reserved device name.
pub(crate) fn credential_account_name(backend_key: &str) -> Result<String, CredentialError> {
    let name =
        validate_account_name(backend_key).map_err(|_| CredentialError::InvalidAccountName)?;
    let mut components = Path::new(&name).components();
    let single_normal = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(component)), None)
            if component.to_str() == Some(name.as_str())
    );
    if !single_normal || is_reserved_windows_device_name(&name) {
        return Err(CredentialError::InvalidAccountName);
    }
    Ok(name)
}

/// Video selection never depends on the danmaku service or its optional device cookie.
pub fn eligible_for_recording(account: &Account) -> bool {
    account.provider == AccountProvider::Biliup
        && account.platform == AccountPlatform::Bilibili
        && account.is_usable()
        && account.uid.is_some_and(|uid| uid > 0)
        && credential_account_name(&account.backend_key).is_ok()
}

/// Whether an account can be offered as an explicit danmaku capture account.
///
/// This mirrors the start-of-session lease resolution exactly: the provider and
/// platform must match, the account must be usable with a known UID, and its
/// `backend_key` must pass the same credential file-name validation the
/// provider (and therefore resolution) applies. The settings picker uses this
/// so it never offers an account that resolution would always degrade.
pub fn danmaku_capture_account_eligible(account: &Account) -> bool {
    account.provider == AccountProvider::Biliup
        && account.platform == AccountPlatform::Bilibili
        && account.is_usable()
        && account.uid.is_some()
        && credential_account_name(&account.backend_key).is_ok()
}

/// Convert biliup's cookie list into the crate credential. Only `SESSDATA`,
/// `DedeUserID` and (optional) `buvid3` are copied; `bili_jct`, OAuth tokens
/// and any refresh token are ignored.
fn build_credentials(
    cookies: &[StoredCookie],
    expected_uid: u64,
) -> Result<DanmakuCredentials, CredentialError> {
    let cookie = recording_cookie(cookies, expected_uid, true)?;
    DanmakuCredentials::from_cookie(cookie).map_err(|_| CredentialError::InvalidCookie)
}

fn recording_cookie(
    cookies: &[StoredCookie],
    expected_uid: u64,
    include_device: bool,
) -> Result<String, CredentialError> {
    let mut sessdata: Option<&str> = None;
    let mut uid: Option<u64> = None;
    let mut buvid3: Option<&str> = None;
    for cookie in cookies {
        let value = cookie.value.trim();
        match cookie.name.trim() {
            "SESSDATA" => {
                if !cookie_value_is_safe(value) {
                    return Err(CredentialError::InvalidCookie);
                }
                if sessdata.is_some_and(|previous| previous != value) {
                    return Err(CredentialError::InvalidCookie);
                }
                sessdata = Some(value);
            }
            "DedeUserID" => {
                let parsed = value
                    .parse::<u64>()
                    .ok()
                    .filter(|uid| *uid > 0)
                    .ok_or(CredentialError::InvalidCookie)?;
                if uid.is_some_and(|previous| previous != parsed) {
                    return Err(CredentialError::InvalidCookie);
                }
                uid = Some(parsed);
            }
            "buvid3" if include_device => {
                if !value.is_empty() {
                    if !cookie_value_is_safe(value) {
                        return Err(CredentialError::InvalidCookie);
                    }
                    if buvid3.is_none() {
                        buvid3 = Some(value);
                    }
                }
            }
            _ => {}
        }
    }
    let sessdata = sessdata.ok_or(CredentialError::MissingCookie)?;
    let uid = uid.ok_or(CredentialError::MissingCookie)?;
    let mut cookie = format!("SESSDATA={sessdata}; DedeUserID={uid}");
    if let Some(buvid3) = buvid3 {
        cookie.push_str("; buvid3=");
        cookie.push_str(buvid3);
    }
    if uid != expected_uid {
        return Err(CredentialError::UidMismatch);
    }
    Ok(cookie)
}

/// Reject control characters and cookie separators in a copied value so the
/// reconstructed cookie string cannot smuggle extra cookies or header breaks.
fn cookie_value_is_safe(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|character| character.is_control() || character == ';')
}

#[derive(Deserialize)]
struct CredentialFile {
    #[serde(default)]
    cookie_info: Option<CredentialCookieInfo>,
}

#[derive(Deserialize)]
struct CredentialCookieInfo {
    #[serde(default)]
    cookies: Vec<StoredCookie>,
}

/// Only the two fields this bridge uses. `token_info`, `sso` and any refresh
/// token stay unread (serde ignores unknown fields without materializing them).
#[derive(Deserialize)]
struct StoredCookie {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
}

fn map_io_error(error: std::io::Error) -> CredentialError {
    match error.kind() {
        std::io::ErrorKind::NotFound => CredentialError::NotFound,
        _ => CredentialError::Unreadable,
    }
}

/// True for a symlink or (on Windows) any reparse point, which covers junctions.
fn is_link_or_reparse(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// `CON`, `NUL`, `COM1`… would address a device instead of a file on Windows
/// even with a `.json` suffix; reject them everywhere for a uniform rule.
fn is_reserved_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(stem.as_bytes()[3], b'1'..=b'9')
}

/// biliup's config directory: `$BILIUP_CONFIG_DIR`, otherwise the OS config
/// directory + `biliup` (mirrors `dirs::config_dir()` used by biliup).
fn biliup_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BILIUP_CONFIG_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    os_config_dir().map(|dir| dir.join("biliup"))
}

#[cfg(windows)]
fn os_config_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn os_config_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
}

/// In-memory credential lease for one `LiveSession`.
///
/// The only place the cookie lives. `Debug` never prints credential material;
/// the non-secret [`DanmakuAuthSnapshot`] is what is persisted on the session
/// row. The lease is created at session start and moved into the transport;
/// nothing caches it and nothing serializes it.
pub(crate) struct DanmakuCredentialLease {
    credentials: Option<DanmakuCredentials>,
    auth: DanmakuAuthSnapshot,
}

impl fmt::Debug for DanmakuCredentialLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DanmakuCredentialLease")
            .field(
                "credentials",
                &if self.credentials.is_some() {
                    "<held in memory>"
                } else {
                    "<none>"
                },
            )
            .field("auth", &self.auth)
            .finish()
    }
}

impl DanmakuCredentialLease {
    /// Anonymous capture: no account, no credentials, no degraded marker.
    pub(crate) fn anonymous() -> Self {
        Self {
            credentials: None,
            auth: DanmakuAuthSnapshot::anonymous(),
        }
    }

    /// The session starts anonymous because the explicit selection could not
    /// be used. The configured account identity is kept for display/audit; the
    /// reason is the fixed `credential_unavailable` code.
    pub(crate) fn degraded(account_id: Option<String>, account_label: Option<String>) -> Self {
        Self {
            credentials: None,
            auth: DanmakuAuthSnapshot {
                mode: DanmakuAuthMode::Degraded,
                account_id,
                account_label,
                degraded_reason: Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE.to_string()),
            },
        }
    }

    pub(crate) fn matches_uid(&self, expected: Option<u64>) -> bool {
        self.credentials.as_ref().is_none_or(|credentials| expected == Some(credentials.uid()))
    }

    pub(crate) fn auth(&self) -> &DanmakuAuthSnapshot {
        &self.auth
    }

    /// Consume the lease: the credentials (if any) go to the transport; the
    /// non-secret snapshot has already been copied onto the session row.
    pub(crate) fn into_parts(self) -> (Option<DanmakuCredentials>, DanmakuAuthSnapshot) {
        (self.credentials, self.auth)
    }
}

/// Resolve one explicit danmaku account selection into a session-start lease.
///
/// * empty selection → anonymous (the provider is not consulted at all);
/// * an invalid selection (empty after trimming is anonymous; otherwise a
///   control character, more than 128 chars or otherwise not a usable id) →
///   degraded without credentials, never usable for a lease and never echoed
///   into the persisted snapshot;
/// * unknown/unusable account → degraded, no credentials, never another account;
/// * usable account + provider success → authenticated lease;
/// * provider failure (including no provider) → degraded, no credentials.
///
/// Called on the worker before the recording-store lock is taken; it performs
/// at most one local read-only file read and no network I/O.
pub(crate) fn resolve_danmaku_credential_lease(
    selected_account_id: &str,
    accounts: &[Account],
    provider: Option<&dyn RecordingCredentialProvider>,
) -> DanmakuCredentialLease {
    let selected = selected_account_id.trim();
    if selected.is_empty() {
        return DanmakuCredentialLease::anonymous();
    }
    // Defense in depth: `EffectiveConfig::resolve` already rejects invalid room
    // values, but a hand-edited/old store or snapshot must not be able to turn
    // an invalid id into an authenticated lease. Do not echo the invalid text.
    if !recording_account_id_is_valid(selected) {
        return DanmakuCredentialLease::degraded(None, None);
    }
    let Some(account) = accounts.iter().find(|account| account.id == selected) else {
        return DanmakuCredentialLease::degraded(Some(selected.to_string()), None);
    };
    let label = account.display_name().to_string();
    if !danmaku_capture_account_eligible(account) {
        return DanmakuCredentialLease::degraded(Some(account.id.clone()), Some(label));
    }
    let Some(uid) = account.uid else {
        return DanmakuCredentialLease::degraded(Some(account.id.clone()), Some(label));
    };
    let loaded = provider.and_then(|provider| provider.load(&account.backend_key, uid).ok());
    match loaded {
        Some(credentials) => {
            let auth = DanmakuAuthSnapshot {
                mode: DanmakuAuthMode::Authenticated,
                account_id: Some(account.id.clone()),
                account_label: Some(label),
                degraded_reason: None,
            };
            DanmakuCredentialLease {
                credentials: Some(credentials),
                auth,
            }
        }
        None => DanmakuCredentialLease::degraded(Some(account.id.clone()), Some(label)),
    }
}

/// Re-resolve the frozen session account for one connection attempt of a live
/// session.
///
/// Runs the same fail-closed resolution as session start against the current
/// account metadata and credential provider, but returns credentials **only**
/// when the selection still resolves to an `Authenticated` lease for the same
/// uid as the session's initial lease. A deleted, expired or otherwise
/// ineligible account, a provider failure, an invalid selection or a changed
/// uid all yield `None`; another account is never substituted. The caller must
/// already have checked that the lease was usable at start; this function
/// never consults the network and performs at most one bounded local read.
pub(crate) fn refresh_danmaku_credentials(
    selected_account_id: &str,
    initial_uid: u64,
    accounts: &[Account],
    provider: Option<&dyn RecordingCredentialProvider>,
) -> Option<DanmakuCredentials> {
    let lease = resolve_danmaku_credential_lease(selected_account_id, accounts, provider);
    let (credentials, auth) = lease.into_parts();
    match credentials {
        Some(credentials)
            if auth.mode == DanmakuAuthMode::Authenticated && credentials.uid() == initial_uid =>
        {
            Some(credentials)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        AccountStore, AppSnapshot, AutomationStore, DashboardStats, InboxStore, PresetStore,
        RecorderCached, Settings, ToolsStatus, WebhookStatus,
    };
    use crate::recording::{DanmakuSession, RecordingStore};
    use std::sync::Mutex;

    // Distinctive sentinels: no serialized output, error or Debug may contain them.
    const FIXTURE_UID: u64 = 12_345_678;
    const FIXTURE_SESSDATA: &str = "FIXTURE_SESSDATA_SECRET_9f3a";
    const FIXTURE_JCT: &str = "FIXTURE_BILI_JCT_SECRET_7c1d";
    const FIXTURE_BUVID3: &str = "FIXTURE-BUVID3-SECRET-infoc";
    const FIXTURE_ACCESS_TOKEN: &str = "FIXTURE_ACCESS_TOKEN_SECRET_2b8e";
    const FIXTURE_REFRESH_TOKEN: &str = "FIXTURE_REFRESH_TOKEN_SECRET_4d6f";
    const SECRETS: [&str; 5] = [
        FIXTURE_SESSDATA,
        FIXTURE_JCT,
        FIXTURE_BUVID3,
        FIXTURE_ACCESS_TOKEN,
        FIXTURE_REFRESH_TOKEN,
    ];

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "blt-danmaku-credentials-{tag}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_json() -> String {
        format!(
            r#"{{
              "cookie_info": {{
                "cookies": [
                  {{"name": "SESSDATA", "value": "{FIXTURE_SESSDATA}"}},
                  {{"name": "bili_jct", "value": "{FIXTURE_JCT}"}},
                  {{"name": "DedeUserID", "value": "{FIXTURE_UID}"}},
                  {{"name": "DedeUserID__ckMd5", "value": "FIXTURE_MD5"}},
                  {{"name": "sid", "value": "FIXTURE_SID"}},
                  {{"name": "buvid3", "value": "{FIXTURE_BUVID3}"}}
                ],
                "domains": [".bilibili.com"]
              }},
              "sso": [],
              "token_info": {{
                "access_token": "{FIXTURE_ACCESS_TOKEN}",
                "expires_in": 15552000,
                "mid": {FIXTURE_UID},
                "refresh_token": "{FIXTURE_REFRESH_TOKEN}"
              }},
              "platform": null
            }}"#
        )
    }

    /// A provider backed by a throwaway `<tmp>/cfg/accounts/<name>.json` layout.
    fn provider_with_accounts(name: &str, contents: &str) -> (TempDir, BiliupAccountFileProvider) {
        let temp = TempDir::new("provider");
        let accounts = temp.0.join("cfg").join("accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        std::fs::write(accounts.join(format!("{name}.json")), contents).unwrap();
        (temp, BiliupAccountFileProvider::new(accounts))
    }

    fn account(id: &str, backend_key: &str, uid: Option<u64>, status: &str) -> Account {
        Account {
            id: id.into(),
            platform: AccountPlatform::Bilibili,
            provider: AccountProvider::Biliup,
            backend_key: backend_key.into(),
            uid,
            nickname: format!("昵称-{backend_key}"),
            avatar: String::new(),
            status: status.into(),
            expires_at: None,
            expires_at_iso: None,
            active: false,
            has_access_token: true,
            last_synced_at: None,
        }
    }

    struct FakeProvider {
        result: Result<DanmakuCredentials, CredentialError>,
        calls: Mutex<Vec<(String, u64)>>,
    }

    impl FakeProvider {
        fn ok(cookie: &str) -> Self {
            Self {
                result: Ok(DanmakuCredentials::from_cookie(cookie).unwrap()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn err(error: CredentialError) -> Self {
            Self {
                result: Err(error),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, u64)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RecordingCredentialProvider for FakeProvider {
        fn load(
            &self,
            backend_key: &str,
            expected_uid: u64,
        ) -> Result<DanmakuCredentials, CredentialError> {
            self.calls
                .lock()
                .unwrap()
                .push((backend_key.to_string(), expected_uid));
            self.result.clone()
        }
    }

    fn fixture_cookie() -> String {
        format!("SESSDATA={FIXTURE_SESSDATA}; DedeUserID={FIXTURE_UID}; buvid3={FIXTURE_BUVID3}")
    }

    fn assert_no_secrets(haystack: &str, what: &str) {
        for secret in SECRETS {
            assert!(!haystack.contains(secret), "{what} leaked credential material: {haystack}");
        }
        assert!(!haystack.contains(FIXTURE_JCT), "{what} leaked an unused cookie: {haystack}");
    }

    // ---- Provider: file boundary and parsing ---------------------------------

    #[test]
    fn provider_reads_only_the_three_needed_cookies_and_never_tokens() {
        let (_temp, provider) = provider_with_accounts("main", &fixture_json());
        let credentials = provider.load("main", FIXTURE_UID).unwrap();
        assert_eq!(credentials.uid(), FIXTURE_UID);
        // Equality is on the full cookie string: only SESSDATA/DedeUserID/buvid3
        // are present. bili_jct, refresh_token and access_token were dropped.
        assert_eq!(
            credentials,
            DanmakuCredentials::from_cookie(fixture_cookie()).unwrap()
        );
        let debug = format!("{credentials:?}");
        assert_no_secrets(&debug, "credentials Debug");
    }

    #[test]
    fn provider_reports_missing_or_invalid_required_cookies_without_echoing_values() {
        let cases = [
            (
                r#"{"cookie_info":{"cookies":[{"name":"DedeUserID","value":"12345678"}]}}"#,
                CredentialError::MissingCookie,
            ),
            (
                r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"FIXTURE_SESSDATA_SECRET_9f3a"}]}}"#,
                CredentialError::MissingCookie,
            ),
            (
                r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"FIXTURE_SESSDATA_SECRET_9f3a"},{"name":"DedeUserID","value":"abc"}]}}"#,
                CredentialError::InvalidCookie,
            ),
            (
                r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"FIXTURE_SESSDATA_SECRET_9f3a"},{"name":"DedeUserID","value":"0"}]}}"#,
                CredentialError::InvalidCookie,
            ),
            (
                r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":""},{"name":"DedeUserID","value":"12345678"}]}}"#,
                CredentialError::InvalidCookie,
            ),
            (
                r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"FIXTURE_SESSDATA_SECRET_9f3a"},{"name":"DedeUserID","value":"12345678; refresh_token=FIXTURE_REFRESH_TOKEN_SECRET_4d6f"}]}}"#,
                CredentialError::InvalidCookie,
            ),
            ("not json at all", CredentialError::Malformed),
            // An empty/absent cookie list is simply missing the required cookies
            // (serde accepts a sequence form for the cookie_info struct).
            (r#"{"cookie_info":[]}"#, CredentialError::MissingCookie),
            (r#"{"cookie_info":{"cookies":"nope"}}"#, CredentialError::Malformed),
            // serde also accepts the sequence form of the outer struct (no cookies).
            ("[]", CredentialError::MissingCookie),
        ];
        for (contents, expected) in cases {
            let (_temp, provider) = provider_with_accounts("main", contents);
            let error = provider.load("main", FIXTURE_UID).unwrap_err();
            assert_eq!(error, expected, "{contents}");
            let rendered = format!("{error} | {error:?} | {}", error.code());
            assert_no_secrets(&rendered, "credential error");
            assert!(!rendered.contains("accounts"), "error leaked a path: {rendered}");
        }
    }

    #[test]
    fn provider_rejects_a_uid_mismatch_between_the_file_and_the_account() {
        let (_temp, provider) = provider_with_accounts("main", &fixture_json());
        let error = provider.load("main", FIXTURE_UID + 1).unwrap_err();
        assert_eq!(error, CredentialError::UidMismatch);
        let rendered = format!("{error} | {error:?}");
        assert_no_secrets(&rendered, "uid mismatch error");
    }

    #[test]
    fn provider_ignores_legacy_default_and_registry_and_missing_files() {
        let temp = TempDir::new("legacy");
        let cfg = temp.0.join("cfg");
        let accounts = cfg.join("accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        // Legacy default cookie at <config_dir>/cookies.json (valid shape).
        std::fs::write(cfg.join("cookies.json"), fixture_json()).unwrap();
        // Registry naming the active account.
        std::fs::write(
            cfg.join("accounts.json"),
            r#"{"active":"main","accounts":{"main":{"name":"main","uid":12345678}}}"#,
        )
        .unwrap();
        let provider = BiliupAccountFileProvider::new(&accounts);
        // The legacy file and the registry are never consulted for a named account.
        assert_eq!(
            provider.load("main", FIXTURE_UID).unwrap_err(),
            CredentialError::NotFound
        );
        // A legacy-shaped file placed under accounts/ only works when it is the
        // explicitly named account file; no fallback for any other name.
        std::fs::write(accounts.join("legacy.json"), fixture_json()).unwrap();
        assert!(provider.load("legacy", FIXTURE_UID).is_ok());
        assert_eq!(
            provider.load("cookies", FIXTURE_UID).unwrap_err(),
            CredentialError::NotFound
        );
    }

    #[test]
    fn provider_rejects_traversal_and_invalid_account_names() {
        let (_temp, provider) = provider_with_accounts("main", &fixture_json());
        for name in [
            "",
            "   ",
            "../main",
            "..\\main",
            "sub/main",
            "sub\\main",
            ".hidden",
            "main/../other",
            "C:main",
            "main:stream",
            "账户",
            "with space",
            "CON",
            "nul",
            "COM1",
            "LPT9",
            &"a".repeat(65),
        ] {
            assert_eq!(
                provider.load(name, FIXTURE_UID).unwrap_err(),
                CredentialError::InvalidAccountName,
                "accepted unsafe backend key {name:?}"
            );
        }
        // A normal dotted name (used by real biliup aliases) still works.
        let temp = TempDir::new("dotted");
        let accounts = temp.0.join("accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        std::fs::write(accounts.join("main-1_a.b.json"), fixture_json()).unwrap();
        let provider = BiliupAccountFileProvider::new(&accounts);
        assert!(provider.load("main-1_a.b", FIXTURE_UID).is_ok());
    }

    #[test]
    fn provider_rejects_oversized_files_before_parsing() {
        let (_temp, provider) = provider_with_accounts("main", &fixture_json());
        let oversized = format!(
            "{{\"cookie_info\":{{\"cookies\":[]}},\"padding\":\"{}\"}}",
            "x".repeat(MAX_CREDENTIAL_FILE_BYTES as usize)
        );
        std::fs::write(
            provider.accounts_dir.join("big.json"),
            oversized.as_bytes(),
        )
        .unwrap();
        assert_eq!(
            provider.load("big", FIXTURE_UID).unwrap_err(),
            CredentialError::TooLarge
        );
        // Exactly at the cap is parsed normally (boundary is exclusive only above).
        let mut fixed = fixture_json();
        fixed.pop();
        fixed.push_str(", \"pad\": \"");
        let pad = MAX_CREDENTIAL_FILE_BYTES as usize - fixed.len() - 2;
        fixed.push_str(&"x".repeat(pad));
        fixed.push_str("\"}");
        assert_eq!(fixed.len() as u64, MAX_CREDENTIAL_FILE_BYTES);
        std::fs::write(provider.accounts_dir.join("exact.json"), fixed).unwrap();
        assert!(provider.load("exact", FIXTURE_UID).is_ok());
    }

    #[test]
    fn provider_rejects_symlinks_and_non_regular_files() {
        let (_temp, provider) = provider_with_accounts("main", &fixture_json());
        // A directory where the account file should be: never a regular file.
        std::fs::create_dir_all(provider.accounts_dir.join("dir.json")).unwrap();
        assert_eq!(
            provider.load("dir", FIXTURE_UID).unwrap_err(),
            CredentialError::UnsafePath
        );
        // A symlink pointing at a valid fixture file. Creating symlinks can be
        // denied on unprivileged Windows; the directory case above still
        // exercises the rejection branch there.
        let target = provider.accounts_dir.join("main.json");
        let link = provider.accounts_dir.join("link.json");
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&target, &link).is_ok();
        if created {
            assert_eq!(
                provider.load("link", FIXTURE_UID).unwrap_err(),
                CredentialError::UnsafePath
            );
        }
        // A symlinked accounts directory is rejected too.
        let temp = TempDir::new("dir-link");
        let real = temp.0.join("real-accounts");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("main.json"), fixture_json()).unwrap();
        let linked_dir = temp.0.join("accounts");
        #[cfg(windows)]
        let dir_created = std::os::windows::fs::symlink_dir(&real, &linked_dir).is_ok();
        #[cfg(unix)]
        let dir_created = std::os::unix::fs::symlink(&real, &linked_dir).is_ok();
        if dir_created {
            let linked_provider = BiliupAccountFileProvider::new(&linked_dir);
            assert_eq!(
                linked_provider.load("main", FIXTURE_UID).unwrap_err(),
                CredentialError::UnsafePath
            );
        }
    }

    // ---- Selection / lease ---------------------------------------------------

    #[test]
    fn empty_selection_is_anonymous_and_never_consults_the_provider() {
        let accounts = vec![account("acct-main", "main", Some(FIXTURE_UID), "valid")];
        let provider = FakeProvider::ok(&fixture_cookie());
        let lease = resolve_danmaku_credential_lease("", &accounts, Some(&provider));
        assert!(provider.calls().is_empty(), "anonymous default must not load credentials");
        let snapshot = lease.auth().clone();
        assert_eq!(snapshot.mode, DanmakuAuthMode::Anonymous);
        assert_eq!(snapshot.account_id, None);
        assert_eq!(snapshot.account_label, None);
        assert_eq!(snapshot.degraded_reason, None);
        let (credentials, _) = lease.into_parts();
        assert!(credentials.is_none());
        // Whitespace behaves like the default too.
        let lease = resolve_danmaku_credential_lease("   ", &accounts, Some(&provider));
        assert!(provider.calls().is_empty());
        assert_eq!(lease.auth().mode, DanmakuAuthMode::Anonymous);
    }

    #[test]
    fn explicit_usable_account_loads_credentials_for_the_session() {
        let accounts = vec![account("acct-main", "main", Some(FIXTURE_UID), "valid")];
        let provider = FakeProvider::ok(&fixture_cookie());
        let lease = resolve_danmaku_credential_lease("acct-main", &accounts, Some(&provider));
        assert_eq!(provider.calls(), vec![("main".to_string(), FIXTURE_UID)]);
        let snapshot = lease.auth().clone();
        assert_eq!(snapshot.mode, DanmakuAuthMode::Authenticated);
        assert_eq!(snapshot.account_id.as_deref(), Some("acct-main"));
        assert_eq!(snapshot.account_label.as_deref(), Some("昵称-main"));
        assert_eq!(snapshot.degraded_reason, None);
        let debug = format!("{lease:?}");
        assert_no_secrets(&debug, "lease Debug");
        let (credentials, _) = lease.into_parts();
        let credentials = credentials.expect("usable explicit selection must carry credentials");
        assert_eq!(credentials, DanmakuCredentials::from_cookie(fixture_cookie()).unwrap());
    }

    #[test]
    fn picker_eligibility_matches_resolution_and_rejects_unusable_backend_keys() {
        let good = account("acct-main", "main", Some(FIXTURE_UID), "valid");
        assert!(danmaku_capture_account_eligible(&good));
        // Non-usable accounts and account shapes resolution rejects are never
        // offered by the picker either.
        for unusable in [
            account("acct-expired", "main", Some(FIXTURE_UID), "expired"),
            account("acct-nouid", "main", None, "valid"),
        ] {
            assert!(!danmaku_capture_account_eligible(&unusable));
        }
        // The credential file name rule (same as provider/resolution) rejects
        // traversal, spaces, leading dots, empty and Windows device names.
        for bad_key in ["../escape", "with space", ".hidden", "CON", "con", "a/b", "", "NUL"] {
            let bad = account("acct-bad", bad_key, Some(FIXTURE_UID), "valid");
            assert!(
                !danmaku_capture_account_eligible(&bad),
                "backend_key {bad_key:?} must not be offered"
            );
        }
        // Resolution agrees: an invalid backend key never reaches the provider
        // and degrades to anonymous instead of trying the file.
        let provider = FakeProvider::ok(&fixture_cookie());
        let bad = account("acct-bad", "../escape", Some(FIXTURE_UID), "valid");
        let lease = resolve_danmaku_credential_lease("acct-bad", &[bad], Some(&provider));
        assert_eq!(lease.auth().mode, DanmakuAuthMode::Degraded);
        assert_eq!(
            lease.auth().degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        assert!(provider.calls().is_empty());
        // A whitespace-padded selection resolves the same trimmed account id.
        let lease = resolve_danmaku_credential_lease("  acct-main  ", &[good], Some(&provider));
        assert_eq!(lease.auth().mode, DanmakuAuthMode::Authenticated);
        assert_eq!(lease.auth().account_id.as_deref(), Some("acct-main"));
        assert_eq!(provider.calls(), vec![("main".to_string(), FIXTURE_UID)]);
    }

    #[test]
    fn unavailable_account_starts_anonymous_and_degrades_without_falling_back() {
        let accounts = vec![
            account("acct-main", "main", Some(FIXTURE_UID), "valid"),
            account("acct-expired", "expired", Some(FIXTURE_UID), "expired"),
            account("acct-nouid", "nouid", None, "valid"),
        ];
        // Provider failure: identity is kept, capture is anonymous + degraded.
        let failing = FakeProvider::err(CredentialError::NotFound);
        let lease = resolve_danmaku_credential_lease("acct-main", &accounts, Some(&failing));
        assert_eq!(failing.calls().len(), 1);
        let snapshot = lease.auth().clone();
        assert_eq!(snapshot.mode, DanmakuAuthMode::Degraded);
        assert_eq!(snapshot.account_id.as_deref(), Some("acct-main"));
        assert_eq!(snapshot.account_label.as_deref(), Some("昵称-main"));
        assert_eq!(
            snapshot.degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        let (credentials, _) = lease.into_parts();
        assert!(credentials.is_none(), "a failed load must never yield credentials");

        // Expired/unverified accounts never reach the provider, even though a
        // different usable account exists: there is no automatic fallback.
        let provider = FakeProvider::ok(&fixture_cookie());
        for unsafe_id in ["acct-expired", "acct-nouid"] {
            let lease = resolve_danmaku_credential_lease(unsafe_id, &accounts, Some(&provider));
            assert_eq!(lease.auth().mode, DanmakuAuthMode::Degraded, "{unsafe_id}");
            assert_eq!(
                lease.auth().degraded_reason.as_deref(),
                Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
            );
            let (credentials, _) = lease.into_parts();
            assert!(credentials.is_none());
        }
        assert!(provider.calls().is_empty(), "unusable accounts must not read credentials");

        // Unknown id: degrade and keep the configured id for display/audit.
        let lease = resolve_danmaku_credential_lease("deleted-id", &accounts, None);
        let snapshot = lease.auth().clone();
        assert_eq!(snapshot.mode, DanmakuAuthMode::Degraded);
        assert_eq!(snapshot.account_id.as_deref(), Some("deleted-id"));
        assert_eq!(snapshot.account_label, None);
        assert_eq!(
            snapshot.degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        // No config dir/provider: a usable selection still degrades, never panics.
        let lease = resolve_danmaku_credential_lease("acct-main", &accounts, None);
        assert_eq!(lease.auth().mode, DanmakuAuthMode::Degraded);
        assert!(lease.into_parts().0.is_none());
    }

    #[test]
    fn invalid_selection_is_never_usable_for_a_lease() {
        for invalid in [
            "bad\u{0007}id".to_string(),
            "line\nbreak".to_string(),
            "x".repeat(129),
        ] {
            let provider = FakeProvider::ok(&fixture_cookie());
            let lease = resolve_danmaku_credential_lease(&invalid, &[], Some(&provider));
            let snapshot = lease.auth().clone();
            assert_eq!(snapshot.mode, DanmakuAuthMode::Degraded, "{invalid:?}");
            assert_eq!(snapshot.account_id, None, "invalid id must not be echoed");
            assert_eq!(snapshot.account_label, None);
            assert_eq!(
                snapshot.degraded_reason.as_deref(),
                Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
            );
            assert!(lease.into_parts().0.is_none());
            assert!(
                provider.calls().is_empty(),
                "invalid selection must not read a credential file"
            );
        }
    }

    // ---- Persisted shape / redaction ----------------------------------------

    #[test]
    fn session_row_round_trips_auth_metadata_and_serializes_no_cookie() {
        let accounts = vec![account("acct-main", "main", Some(FIXTURE_UID), "valid")];
        let provider = FakeProvider::ok(&fixture_cookie());
        let lease = resolve_danmaku_credential_lease("acct-main", &accounts, Some(&provider));
        let started = chrono::Utc::now();
        let mut row = DanmakuSession::new(
            "dm-1",
            "live-1",
            5440,
            crate::recording::DanmakuCaptureOptions::default(),
            started,
        );
        row.apply_auth_snapshot(lease.auth());
        let json = serde_json::to_string(&row).unwrap();
        assert_no_secrets(&json, "DanmakuSession JSON");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["auth"], "authenticated");
        assert_eq!(value["auth_account_id"], "acct-main");
        assert_eq!(value["auth_account_label"], "昵称-main");
        assert!(value.get("auth_degraded_reason").is_none());
        assert!(!json.contains("SESSDATA") && !json.contains("DedeUserID") && !json.contains("buvid3"));

        // Degraded row keeps its account snapshot and fixed reason; the lease
        // (which still has no credentials) serializes nothing secret either.
        let failed = FakeProvider::err(CredentialError::Malformed);
        let lease = resolve_danmaku_credential_lease("acct-main", &accounts, Some(&failed));
        let mut degraded = row.clone();
        degraded.apply_auth_snapshot(lease.auth());
        let json = serde_json::to_string(&degraded).unwrap();
        assert_no_secrets(&json, "degraded DanmakuSession JSON");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["auth"], "degraded");
        assert_eq!(value["auth_degraded_reason"], "credential_unavailable");

        // The recording store and the whole AppSnapshot (settings + accounts +
        // recording) never receive the cookie: only the lease held it.
        let mut store = RecordingStore::default();
        store.danmaku_sessions.push(row);
        let store_json = serde_json::to_string(&store).unwrap();
        assert_no_secrets(&store_json, "RecordingStore JSON");
        let mut settings = Settings::default();
        settings.recording_account_id = "acct-main".into();
        let snapshot = AppSnapshot {
            revision: 0,
            data_dir: String::new(),
            settings,
            accounts: AccountStore {
                accounts,
                legacy_default_cookie: false,
            },
            recording: store,
            tasks: Vec::new(),
            presets: PresetStore::default(),
            automation: AutomationStore::default(),
            inbox: InboxStore::default(),
            subscriptions: Vec::new(),
            recorder: RecorderCached::default(),
            tools: ToolsStatus::default(),
            webhook: WebhookStatus::default(),
            recent_webhook_events: Vec::new(),
            stats: DashboardStats::default(),
            room_cache: Vec::new(),
            state_error: None,

            upload_records: Vec::new(),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        assert_no_secrets(&json, "AppSnapshot JSON");
        assert!(json.contains("\"auth\":\"authenticated\""));
        assert!(json.contains("\"recording_account_id\":\"acct-main\""));
    }

    // ---- Per-attempt re-lease helper ----------------------------------------

    #[test]
    fn refresh_re_resolves_the_same_account_and_picks_up_a_rotated_file_cookie() {
        let (_temp, provider) = provider_with_accounts("main", &fixture_json());
        let accounts = vec![account("acct-main", "main", Some(FIXTURE_UID), "valid")];
        let first = refresh_danmaku_credentials("acct-main", FIXTURE_UID, &accounts, Some(&provider))
            .expect("the initial lease re-resolves");
        assert_eq!(
            first,
            DanmakuCredentials::from_cookie(fixture_cookie()).unwrap()
        );
        // biliup wrote a fresh cookie after a re-login while the session is live.
        std::fs::write(
            provider.accounts_dir.join("main.json"),
            format!(
                r#"{{"cookie_info":{{"cookies":[{{"name":"SESSDATA","value":"FIXTURE_ROTATED_SESSDATA"}},{{"name":"DedeUserID","value":"{FIXTURE_UID}"}},{{"name":"buvid3","value":"FIXTURE-ROTATED-BUVID3-infoc"}}]}}}}"#
            ),
        )
        .unwrap();
        let second = refresh_danmaku_credentials("acct-main", FIXTURE_UID, &accounts, Some(&provider))
            .expect("the rotated lease re-resolves");
        assert_eq!(
            second,
            DanmakuCredentials::from_cookie(format!(
                "SESSDATA=FIXTURE_ROTATED_SESSDATA; DedeUserID={FIXTURE_UID}; buvid3=FIXTURE-ROTATED-BUVID3-infoc"
            ))
            .unwrap()
        );
        assert_ne!(first, second, "a refreshed lease must carry the new cookie");
        // The next attempt after the credential file disappears fails closed.
        std::fs::remove_file(provider.accounts_dir.join("main.json")).unwrap();
        assert!(
            refresh_danmaku_credentials("acct-main", FIXTURE_UID, &accounts, Some(&provider)).is_none(),
            "a revoked/removed credential file must not reuse the old lease"
        );
    }

    #[test]
    fn refresh_fails_closed_for_deleted_expired_other_uid_and_ineligible_accounts() {
        let (_temp, provider) = provider_with_accounts("main", &fixture_json());
        let valid = account("acct-main", "main", Some(FIXTURE_UID), "valid");
        // Account metadata deleted mid-session.
        assert!(refresh_danmaku_credentials("acct-main", FIXTURE_UID, &[], Some(&provider)).is_none());
        // Account metadata no longer usable (expired/revoked login).
        let expired = account("acct-main", "main", Some(FIXTURE_UID), "expired");
        assert!(
            refresh_danmaku_credentials("acct-main", FIXTURE_UID, &[expired], Some(&provider)).is_none()
        );
        // The frozen selection is gone; another usable account is never substituted.
        let other_account = account("acct-other", "main", Some(FIXTURE_UID), "valid");
        assert!(
            refresh_danmaku_credentials("acct-main", FIXTURE_UID, &[other_account], Some(&provider))
                .is_none(),
            "deletion must not fall through to another account"
        );
        // The metadata (and matching file) now belongs to a different uid: the
        // session must not switch accounts, so the helper returns None.
        let changed_uid = FIXTURE_UID + 1;
        std::fs::write(
            provider.accounts_dir.join("main.json"),
            format!(
                r#"{{"cookie_info":{{"cookies":[{{"name":"SESSDATA","value":"FIXTURE_OTHER_UID_SESSDATA"}},{{"name":"DedeUserID","value":"{changed_uid}"}}]}}}}"#
            ),
        )
        .unwrap();
        let same_account_new_uid = account("acct-main", "main", Some(changed_uid), "valid");
        assert!(
            refresh_danmaku_credentials(
                "acct-main",
                FIXTURE_UID,
                std::slice::from_ref(&same_account_new_uid),
                Some(&provider),
            )
            .is_none(),
            "credentials for another uid must be rejected even when the metadata matches them"
        );
        // With the matching expected uid the same inputs are usable, proving the
        // rejection above is the uid comparison and not a broken fixture.
        assert!(
            refresh_danmaku_credentials(
                "acct-main",
                changed_uid,
                std::slice::from_ref(&same_account_new_uid),
                Some(&provider),
            )
            .is_some()
        );
        // No provider at all (unavailable config dir) fails closed too.
        let _ = valid;
        assert!(refresh_danmaku_credentials("acct-main", FIXTURE_UID, &[], None).is_none());
    }
}
