use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slim_core::provider::{provider_kind_name, ProviderKind};

const MAX_AUTH_FILE_BYTES: usize = 1024 * 1024;

/// The only supported auth-file format. Example (keys are placeholders):
///
/// ```json
/// {
///   "version": 1,
///   "providers": {
///     "openai-compatible": { "api_key": "sk-example" },
///     "anthropic": { "api_key": "sk-ant-example" }
///   }
/// }
/// ```
///
/// `SLIM_API_KEY` and the provider-specific environment variable always win
/// over this file. Explicit credential saves preserve sibling providers and
/// record the selected method in the provider entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthError {
    InvalidPath,
    Read,
    MalformedJson,
    UnsupportedVersion,
    InvalidSchema,
    UnsafePermissions,
    Write,
    Locked,
}

impl fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidPath => "auth file path is invalid",
            Self::Read => "auth file could not be read",
            Self::MalformedJson => "auth file contains malformed JSON",
            Self::UnsupportedVersion => "auth file uses an unsupported schema version",
            Self::InvalidSchema => "auth file has an invalid schema",
            Self::UnsafePermissions => "auth file permissions could not be secured",
            Self::Write => "auth file could not be written",
            Self::Locked => "auth file is locked by another Slim process",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for AuthError {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AuthDocument {
    version: u32,
    #[serde(default)]
    active_provider: Option<String>,
    providers: AuthProviders,
}

/// Legacy controller credential. Slim no longer reads or writes it, but the
/// entry is preserved so existing auth files keep parsing and no stored model
/// credential is lost.
const LEGACY_CONTROLLER_KEY: &str = "typesafe";

const KNOWN_AUTH_KEYS: &[&str] = &[
    "openai-compatible",
    "openai-codex",
    "anthropic",
    "opencode-go",
    "opencode-zen",
    "clinepass",
    "command-code",
    "xai",
    "open-design",
    "devin",
    "antigravity-cli",
    "qoder-cli",
    "google-vertex",
    LEGACY_CONTROLLER_KEY,
];

fn canonical_auth_key(key: &str) -> Option<&'static str> {
    if key == LEGACY_CONTROLLER_KEY {
        return Some(LEGACY_CONTROLLER_KEY);
    }
    crate::provider_registry::find_by_alias(key).map(|desc| desc.key)
}

#[derive(Default, Serialize)]
#[serde(transparent)]
struct AuthProviders(BTreeMap<String, AuthProvider>);

impl<'de> Deserialize<'de> for AuthProviders {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = BTreeMap::<String, AuthProvider>::deserialize(deserializer)?;
        let mut normalized = BTreeMap::new();
        for (key, value) in raw {
            let Some(canonical) = canonical_auth_key(&key) else {
                return Err(serde::de::Error::unknown_field(&key, KNOWN_AUTH_KEYS));
            };
            if normalized.insert(canonical.to_owned(), value).is_some() {
                return Err(serde::de::Error::custom(format!(
                    "duplicate auth provider entry for `{canonical}`"
                )));
            }
        }
        Ok(Self(normalized))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AuthProvider {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oauth: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "PreferredAuthMethodConfig::is_unset")]
    preferred_method: PreferredAuthMethodConfig,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum PreferredAuthMethod {
    #[serde(rename = "oauth")]
    OAuth,
    #[serde(rename = "api_key")]
    ApiKey,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PreferredAuthMethodConfig {
    #[default]
    Unset,
    Selected(PreferredAuthMethod),
}

impl PreferredAuthMethodConfig {
    fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }

    fn as_option(self) -> Option<PreferredAuthMethod> {
        match self {
            Self::Unset => None,
            Self::Selected(method) => Some(method),
        }
    }
}

impl<'de> Deserialize<'de> for PreferredAuthMethodConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "oauth" => Ok(Self::Selected(PreferredAuthMethod::OAuth)),
            "api_key" => Ok(Self::Selected(PreferredAuthMethod::ApiKey)),
            _ => Err(serde::de::Error::unknown_variant(
                &value,
                &["oauth", "api_key"],
            )),
        }
    }
}

impl Serialize for PreferredAuthMethodConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Unset => serializer.serialize_none(),
            Self::Selected(method) => method.serialize(serializer),
        }
    }
}

mod secret_debug_contract {
    use super::*;

    struct DebugMarker;

    trait DebugImplementation<A> {
        fn probe() {}
    }

    impl<T: ?Sized> DebugImplementation<()> for T {}

    impl<T: ?Sized + fmt::Debug> DebugImplementation<DebugMarker> for T {}

    const _: fn() = || {
        let _ = <AuthDocument as DebugImplementation<_>>::probe;
        let _ = <AuthProviders as DebugImplementation<_>>::probe;
        let _ = <AuthProvider as DebugImplementation<_>>::probe;
    };
}

/// Resolved provider access token plus optional OAuth metadata.
///
/// Environment variables and `api_key` in `auth.json` are not OAuth.
/// TUI `/login` persists `providers.<kind>.oauth`; that path sets `oauth`.
#[derive(Clone, Eq, PartialEq)]
pub struct ProviderCredential {
    pub access: String,
    pub account_id: Option<String>,
    pub oauth: bool,
}

impl fmt::Debug for ProviderCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderCredential")
            .field("access", &"[REDACTED]")
            .field("account_id", &self.account_id)
            .field("oauth", &self.oauth)
            .finish()
    }
}

/// Resolve a provider key using environment variables first, then auth.json.
pub fn resolve_api_key(kind: ProviderKind) -> Result<Option<String>, AuthError> {
    Ok(resolve_provider_credential(kind)?.map(|credential| credential.access))
}

/// Resolve access, optional account id, and whether the token came from TUI OAuth.
///
/// Precedence: `SLIM_API_KEY` / provider env → explicit file method, or the
/// legacy file order `oauth` before `api_key` when no method is recorded.
pub fn resolve_provider_credential(
    kind: ProviderKind,
) -> Result<Option<ProviderCredential>, AuthError> {
    resolve_provider_credential_scoped(kind, false)
}

pub(crate) fn resolve_provider_credential_scoped(
    kind: ProviderKind,
    ignore_generic_slim_api_key: bool,
) -> Result<Option<ProviderCredential>, AuthError> {
    if let Some(credential) = resolve_env_credential_scoped(kind, ignore_generic_slim_api_key) {
        return Ok(Some(credential));
    }

    let Some(path) = auth_file_path()? else {
        return Ok(None);
    };
    load_auth_credential(&path, kind)
}

pub(crate) fn resolve_env_credential(kind: ProviderKind) -> Option<ProviderCredential> {
    resolve_env_credential_scoped(kind, false)
}

pub(crate) fn resolve_env_credential_scoped(
    kind: ProviderKind,
    ignore_generic_slim_api_key: bool,
) -> Option<ProviderCredential> {
    if !ignore_generic_slim_api_key {
        if let Some(value) = non_empty_environment_value("SLIM_API_KEY") {
            return Some(env_credential(value));
        }
    }
    for &var in crate::provider_registry::descriptor(kind).env_vars {
        if let Some(value) = non_empty_environment_value(var) {
            return Some(env_credential(value));
        }
    }
    None
}

fn env_credential(access: String) -> ProviderCredential {
    ProviderCredential {
        access,
        account_id: None,
        oauth: false,
    }
}

pub struct AuthSnapshot(Option<AuthDocument>);

impl AuthSnapshot {
    pub fn active_provider_key(&self) -> Option<&str> {
        self.0
            .as_ref()
            .and_then(|document| document.active_provider.as_deref())
    }

    pub fn resolve_provider_credential(
        &self,
        kind: ProviderKind,
    ) -> Result<Option<ProviderCredential>, AuthError> {
        if let Some(credential) = resolve_env_credential(kind) {
            return Ok(Some(credential));
        }
        self.provider_credential(kind)
    }

    pub(crate) fn provider_credential(
        &self,
        kind: ProviderKind,
    ) -> Result<Option<ProviderCredential>, AuthError> {
        let Some(document) = self.0.as_ref() else {
            return Ok(None);
        };
        let Some(provider) = provider_slot(&document.providers, kind) else {
            return Ok(None);
        };
        provider_credential_from_entry(provider)
    }

    pub(crate) fn oauth_credential(
        &self,
        provider: crate::oauth::OAuthProvider,
    ) -> Result<Option<crate::oauth::OAuthCredential>, AuthError> {
        let Some(document) = self.0.as_ref() else {
            return Ok(None);
        };
        let kind = provider_kind_for_oauth(provider);
        let Some(entry) = provider_slot(&document.providers, kind) else {
            return Ok(None);
        };
        if entry.preferred_method.as_option() == Some(PreferredAuthMethod::ApiKey) {
            return Ok(None);
        }
        entry
            .oauth
            .as_ref()
            .map(|value| {
                let cred: crate::oauth::OAuthCredential =
                    serde_json::from_value(value.clone()).map_err(|_| AuthError::InvalidSchema)?;
                if cred.access.trim().is_empty() {
                    return Err(AuthError::InvalidSchema);
                }
                Ok(cred)
            })
            .transpose()
    }

    pub(crate) fn active_oauth(
        &self,
    ) -> Result<Option<(crate::oauth::OAuthProvider, crate::oauth::OAuthCredential)>, AuthError>
    {
        let Some(provider) = self
            .active_provider_key()
            .and_then(crate::config::parse_provider_key)
            .and_then(oauth_provider_for_kind)
        else {
            return Ok(None);
        };
        Ok(self
            .oauth_credential(provider)?
            .map(|credential| (provider, credential)))
    }
}

pub fn load_auth_snapshot_at(path: &Path) -> Result<AuthSnapshot, AuthError> {
    read_auth_document(path).map(AuthSnapshot)
}

pub fn load_auth_snapshot() -> Result<AuthSnapshot, AuthError> {
    let Some(path) = auth_file_path()? else {
        return Ok(AuthSnapshot(None));
    };
    load_auth_snapshot_at(&path)
}

/// Load one provider key from an existing auth file. This is public so the
/// offline contract tests can exercise file loading without making requests.
pub fn load_auth_file(path: &Path, kind: ProviderKind) -> Result<Option<String>, AuthError> {
    Ok(load_auth_credential(path, kind)?.map(|credential| credential.access))
}

/// Load `api_key` or TUI `oauth` from an existing auth file.
pub fn load_auth_credential(
    path: &Path,
    kind: ProviderKind,
) -> Result<Option<ProviderCredential>, AuthError> {
    let Some(document) = read_auth_document(path)? else {
        return Ok(None);
    };
    let Some(provider) = provider_slot(&document.providers, kind) else {
        return Ok(None);
    };
    provider_credential_from_entry(provider)
}

fn provider_credential_from_entry(
    provider: &AuthProvider,
) -> Result<Option<ProviderCredential>, AuthError> {
    match provider.preferred_method.as_option() {
        Some(PreferredAuthMethod::OAuth) => auth_oauth_credential(provider.oauth.clone()),
        Some(PreferredAuthMethod::ApiKey) => auth_api_key_credential(provider.api_key.clone()),
        None => {
            auth_oauth_credential(provider.oauth.clone()).and_then(|credential| match credential {
                Some(credential) => Ok(Some(credential)),
                None => auth_api_key_credential(provider.api_key.clone()),
            })
        }
    }
}

fn auth_oauth_credential(
    oauth_value: Option<serde_json::Value>,
) -> Result<Option<ProviderCredential>, AuthError> {
    let Some(oauth_value) = oauth_value else {
        return Ok(None);
    };
    let oauth: crate::oauth::OAuthCredential =
        serde_json::from_value(oauth_value).map_err(|_| AuthError::InvalidSchema)?;
    if oauth.access.trim().is_empty() {
        return Err(AuthError::InvalidSchema);
    }
    Ok(Some(ProviderCredential {
        access: oauth.access,
        account_id: oauth.account_id,
        oauth: true,
    }))
}

fn auth_api_key_credential(key: Option<String>) -> Result<Option<ProviderCredential>, AuthError> {
    let Some(key) = key else {
        return Ok(None);
    };
    if key.trim().is_empty() {
        return Err(AuthError::InvalidSchema);
    }
    Ok(Some(ProviderCredential {
        access: key,
        account_id: None,
        oauth: false,
    }))
}

static AUTH_TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

/// Atomically persist one provider API key while preserving sibling entries.
pub fn save_api_key_file(path: &Path, kind: ProviderKind, api_key: &str) -> Result<(), AuthError> {
    if api_key.trim().is_empty() || api_key.chars().count() > 4_096 {
        return Err(AuthError::InvalidSchema);
    }
    update_auth_file(path, |document| {
        let key = provider_kind_name(kind);
        let provider = document
            .providers
            .0
            .entry(key.to_owned())
            .or_insert_with(|| AuthProvider {
                api_key: None,
                oauth: None,
                preferred_method: PreferredAuthMethodConfig::Unset,
            });
        provider.api_key = Some(api_key.to_owned());
        provider.preferred_method =
            PreferredAuthMethodConfig::Selected(PreferredAuthMethod::ApiKey);
        document.active_provider = Some(key.to_owned());
    })
}

pub fn save_api_key(kind: ProviderKind, api_key: &str) -> Result<(), AuthError> {
    let path = auth_file_path()?.ok_or(AuthError::InvalidPath)?;
    save_api_key_file(&path, kind, api_key)
}

pub fn delete_api_key_file(path: &Path, kind: ProviderKind) -> Result<(), AuthError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(AuthError::Read),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AuthError::InvalidPath);
    }
    update_auth_file(path, |document| {
        let key = provider_kind_name(kind);
        if let Some(provider) = document.providers.0.get_mut(key) {
            provider.api_key = None;
            if provider.oauth.is_none() {
                provider.preferred_method = PreferredAuthMethodConfig::Unset;
            }
        }
        let remove_entry = document.providers.0.get(key).is_some_and(|provider| {
            provider.oauth.is_none() && provider.preferred_method.is_unset()
        });
        if remove_entry {
            document.providers.0.remove(key);
        }
        let selected_credential_exists = document
            .providers
            .0
            .get(key)
            .is_some_and(provider_has_selected_credential);
        if !selected_credential_exists && document.active_provider.as_deref() == Some(key) {
            document.active_provider = None;
        }
    })
}

pub fn delete_api_key(kind: ProviderKind) -> Result<(), AuthError> {
    let Some(path) = auth_file_path()? else {
        return Ok(());
    };
    delete_api_key_file(&path, kind)
}

/// Reads and validates the auth document without choosing a provider slot.
/// Returns `Ok(None)` when the file does not exist yet.
fn classify_json_error(error: serde_json::Error) -> AuthError {
    match error.classify() {
        serde_json::error::Category::Data | serde_json::error::Category::Eof => {
            AuthError::InvalidSchema
        }
        serde_json::error::Category::Syntax => AuthError::MalformedJson,
        serde_json::error::Category::Io => AuthError::Read,
    }
}

fn read_auth_document(path: &Path) -> Result<Option<AuthDocument>, AuthError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(AuthError::Read),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AuthError::InvalidPath);
    }
    let contents = secure_auth_file(path)?;
    let document: AuthDocument =
        serde_json::from_slice(&contents).map_err(classify_json_error)?;
    if document.version != 1 {
        return Err(AuthError::UnsupportedVersion);
    }
    Ok(Some(document))
}

pub(crate) fn validate_auth_document_value(value: &serde_json::Value) -> Result<(), AuthError> {
    use serde::Deserialize;
    let document = AuthDocument::deserialize(value).map_err(classify_json_error)?;
    if document.version != 1 {
        return Err(AuthError::UnsupportedVersion);
    }
    Ok(())
}

pub(crate) fn provider_aliases(canonical: &str) -> &'static [&'static str] {
    crate::provider_registry::PROVIDERS
        .iter()
        .find(|d| d.key == canonical)
        .map_or(&[], |d| d.aliases)
}

/// Merges any legacy alias entry into `canonical` and removes all alias keys so
/// saving never leaves duplicate fields that brick `AuthProviders` decoding (`OA-3`).
pub(crate) fn canonicalize_provider_entry(document: &mut serde_json::Value, canonical: &str) {
    let aliases = provider_aliases(canonical);
    if aliases.is_empty() {
        return;
    }
    let matches_alias = |key: &str| {
        let trimmed = key.trim();
        aliases
            .iter()
            .any(|alias| trimmed.eq_ignore_ascii_case(alias))
    };
    if document
        .get("active_provider")
        .and_then(serde_json::Value::as_str)
        .is_some_and(matches_alias)
    {
        document["active_provider"] = serde_json::Value::String(canonical.to_owned());
    }
    let Some(providers) = document
        .get_mut("providers")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    let matching_keys: Vec<String> = providers
        .keys()
        .filter(|key| matches_alias(key))
        .cloned()
        .collect();
    let mut alias_objects = Vec::new();
    for key in matching_keys {
        if let Some(serde_json::Value::Object(obj)) = providers.remove(&key) {
            alias_objects.push(obj);
        }
    }
    if alias_objects.is_empty() {
        return;
    }
    let entry = providers
        .entry(canonical.to_owned())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(canonical_obj) = entry.as_object_mut() {
        for obj in alias_objects {
            for (k, v) in obj {
                canonical_obj.entry(k).or_insert(v);
            }
        }
    }
}

pub(crate) fn oauth_provider_for_kind(kind: ProviderKind) -> Option<crate::oauth::OAuthProvider> {
    crate::provider_registry::descriptor(kind).oauth_provider
}

pub(crate) fn provider_kind_for_oauth(provider: crate::oauth::OAuthProvider) -> ProviderKind {
    crate::provider_registry::find_by_oauth(provider).kind
}

pub(crate) fn zen_public_credential() -> ProviderCredential {
    ProviderCredential {
        access: slim_core::provider::OPENCODE_ZEN_PUBLIC_KEY.into(),
        account_id: None,
        oauth: false,
    }
}

pub(crate) fn qoder_local_credential() -> ProviderCredential {
    ProviderCredential {
        access: slim_core::provider::QODER_LOCAL_CLI_SENTINEL.into(),
        account_id: None,
        oauth: false,
    }
}

pub(crate) fn vertex_adc_credential() -> ProviderCredential {
    ProviderCredential {
        access: slim_core::provider::VERTEX_ADC_MARKER.into(),
        account_id: None,
        oauth: false,
    }
}

pub(crate) fn resolve_codex_account_id(stored: Option<&str>, access: &str) -> Option<String> {
    stored
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| crate::oauth::codex_account_id(access).ok())
}

pub(crate) fn agy_credential_json(credential: &crate::oauth::OAuthCredential) -> String {
    serde_json::to_string(&slim_core::provider::AgyCredential {
        access: credential.access.clone(),
        refresh: credential.refresh.clone(),
        expires_ms: credential.expires,
        email: credential.account_id.clone(),
        account_id: credential.account_id.clone(),
    })
    .unwrap_or_default()
}

fn provider_slot(providers: &AuthProviders, kind: ProviderKind) -> Option<&AuthProvider> {
    providers.0.get(provider_kind_name(kind))
}

fn provider_has_selected_credential(provider: &AuthProvider) -> bool {
    match provider.preferred_method.as_option() {
        Some(PreferredAuthMethod::OAuth) => provider.oauth.is_some(),
        Some(PreferredAuthMethod::ApiKey) => provider.api_key.is_some(),
        None => provider.oauth.is_some() || provider.api_key.is_some(),
    }
}

fn ensure_secure_parent(path: &Path) -> Result<&Path, AuthError> {
    if fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.file_type().is_symlink() || metadata.is_dir())
    {
        return Err(AuthError::InvalidPath);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|_| AuthError::Write)?;
    if fs::symlink_metadata(parent)
        .is_ok_and(|metadata| metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        return Err(AuthError::InvalidPath);
    }
    Ok(parent)
}

pub(crate) fn atomic_write_secure(
    path: &Path,
    temp_prefix: &str,
    bytes: &[u8],
) -> Result<(), AuthError> {
    if bytes.len() > MAX_AUTH_FILE_BYTES {
        return Err(AuthError::InvalidSchema);
    }
    let parent = ensure_secure_parent(path)?;
    let temporary = parent.join(format!(
        "{temp_prefix}{}-{}.tmp",
        std::process::id(),
        AUTH_TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = create_secure_auth_file(&temporary)?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| AuthError::Write)?;
        drop(file);
        crate::catalog::replace_file(&temporary, path).map_err(|_| AuthError::Write)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn update_auth_file(path: &Path, update: impl FnOnce(&mut AuthDocument)) -> Result<(), AuthError> {
    let _ = ensure_secure_parent(path)?;
    let _guard = lock_auth_store(path)?;
    let mut document = read_auth_document(path)?.unwrap_or(AuthDocument {
        version: 1,
        active_provider: None,
        providers: AuthProviders::default(),
    });
    update(&mut document);
    let bytes = serde_json::to_vec_pretty(&document).map_err(|_| AuthError::InvalidSchema)?;
    atomic_write_secure(path, ".auth-", &bytes)
}

pub(crate) struct AuthStoreLock {
    _file: File,
}

pub(crate) struct OAuthRefreshLock {
    _file: File,
}

pub(crate) enum OAuthRefreshLockError {
    Cancelled,
    Auth(AuthError),
}

impl From<AuthError> for OAuthRefreshLockError {
    fn from(error: AuthError) -> Self {
        Self::Auth(error)
    }
}

pub(crate) fn auth_lock_path(auth_file: &Path) -> Result<PathBuf, AuthError> {
    let parent = auth_file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(parent.join(".auth.lock"))
}

pub(crate) fn lock_auth_store(auth_file: &Path) -> Result<AuthStoreLock, AuthError> {
    lock_auth_store_until(auth_file, Instant::now() + Duration::from_secs(30), || {
        false
    })
}

pub(crate) fn lock_auth_store_until(
    auth_file: &Path,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
) -> Result<AuthStoreLock, AuthError> {
    let parent = auth_file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|_| AuthError::Write)?;
    let lock_path = auth_lock_path(auth_file)?;
    lock_file_until(&lock_path, deadline, &cancelled)
        .map(|file| AuthStoreLock { _file: file })
        .map_err(|e| match e {
            OAuthRefreshLockError::Cancelled => AuthError::Locked,
            OAuthRefreshLockError::Auth(err) => err,
        })
}

fn try_lock_file_platform(lock_path: &Path) -> Result<Option<File>, AuthError> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(lock_path)
        {
            Ok(file) => Ok(Some(file)),
            Err(_) => Ok(None),
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)
            .map_err(|_| AuthError::Locked)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(_)) => Err(AuthError::Locked),
        }
    }
}

fn lock_file_until(
    lock_path: &Path,
    deadline: Instant,
    cancelled: &impl Fn() -> bool,
) -> Result<File, OAuthRefreshLockError> {
    let mut backoff_ms = 2u64;
    loop {
        if cancelled() {
            return Err(OAuthRefreshLockError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(OAuthRefreshLockError::Auth(AuthError::Locked));
        }
        if let Some(file) = try_lock_file_platform(lock_path)? {
            if cancelled() {
                drop(file);
                return Err(OAuthRefreshLockError::Cancelled);
            }
            if Instant::now() >= deadline {
                drop(file);
                return Err(OAuthRefreshLockError::Auth(AuthError::Locked));
            }
            return Ok(file);
        }
        thread::sleep(Duration::from_millis(backoff_ms));
        backoff_ms = (backoff_ms * 2).min(50);
    }
}

pub(crate) fn lock_oauth_refresh(
    auth_file: &Path,
    provider: &str,
    cancelled: impl Fn() -> bool,
) -> Result<OAuthRefreshLock, OAuthRefreshLockError> {
    if cancelled() {
        return Err(OAuthRefreshLockError::Cancelled);
    }
    let lock_path = oauth_refresh_lock_path(auth_file, provider)?;
    let file = lock_file_until(&lock_path, Instant::now() + Duration::from_secs(30), &cancelled)?;
    Ok(OAuthRefreshLock { _file: file })
}

fn oauth_refresh_lock_path(auth_file: &Path, provider: &str) -> Result<PathBuf, AuthError> {
    if !matches!(
        provider,
        "anthropic" | "openai-codex" | "xai" | "antigravity-cli"
    ) {
        return Err(AuthError::InvalidPath);
    }
    let parent = auth_file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|_| AuthError::Write)?;
    let canonical_parent = fs::canonicalize(parent).map_err(|_| AuthError::InvalidPath)?;
    let file_name = auth_file.file_name().ok_or(AuthError::InvalidPath)?;
    let mut identity = canonical_parent
        .join(file_name)
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) {
        identity = identity.replace('/', "\\").to_lowercase();
    }
    identity.push('\0');
    identity.push_str(provider);
    let digest = Sha256::digest(identity.as_bytes());
    Ok(canonical_parent.join(format!(".oauth-refresh-{digest:x}.lock")))
}

fn non_empty_environment_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

pub(crate) fn auth_file_path() -> Result<Option<PathBuf>, AuthError> {
    if let Some(path) = std::env::var_os("SLIM_AUTH_FILE") {
        if path.is_empty() {
            return Err(AuthError::InvalidPath);
        }
        return Ok(Some(PathBuf::from(path)));
    }
    let Some(profile) = user_home_var() else {
        return Ok(None);
    };
    Ok(Some(PathBuf::from(profile).join(".slim").join("auth.json")))
}

/// The user's home directory variable, non-empty: `USERPROFILE` on Windows,
/// `HOME` elsewhere. `~/.slim` (auth, model catalogs) lives under it.
pub(crate) fn user_home_var() -> Option<std::ffi::OsString> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable).filter(|value| !value.is_empty())
}

#[cfg(windows)]
pub(crate) fn secure_auth_file(path: &Path) -> Result<Vec<u8>, AuthError> {
    NativeAuthFile::open(path)?.secure_and_read(path)
}

#[cfg(not(windows))]
pub(crate) fn secure_auth_file(path: &Path) -> Result<Vec<u8>, AuthError> {
    unix_auth_file::secure_and_read(path)
}

#[cfg(windows)]
pub(crate) fn create_secure_auth_file(path: &Path) -> Result<File, AuthError> {
    native_acl::NativeAuthFile::create_secure(path)
}

#[cfg(not(windows))]
pub(crate) fn create_secure_auth_file(path: &Path) -> Result<File, AuthError> {
    unix_auth_file::create_secure(path)
}

/// Unix counterpart of `native_acl`: the credential file is a regular file
/// owned by the effective user with mode `0600`. Symlinks are refused
/// (`O_NOFOLLOW` to open, `O_EXCL` to create), and group/other bits found on
/// an existing file are removed before it is read, as the Windows path
/// reinstalls its DACL.
#[cfg(not(windows))]
mod unix_auth_file {
    use std::fs::{self, File, OpenOptions};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    use super::{AuthError, MAX_AUTH_FILE_BYTES};

    const MODE: u32 = 0o600;

    pub(super) fn create_secure(path: &Path) -> Result<File, AuthError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(MODE)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|_| AuthError::Write)?;
        // The umask can only narrow the mode; set it exactly anyway.
        file.set_permissions(fs::Permissions::from_mode(MODE))
            .map_err(|_| AuthError::Write)?;
        ensure_owned_regular_file(&file)?;
        Ok(file)
    }

    pub(super) fn secure_and_read(path: &Path) -> Result<Vec<u8>, AuthError> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| AuthError::UnsafePermissions)?;
        let metadata = ensure_owned_regular_file(&file)?;
        if metadata.mode() & 0o7077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(MODE))
                .map_err(|_| AuthError::UnsafePermissions)?;
        }
        // Size is checked before allocating, and the read stays bounded in
        // case the file grows meanwhile.
        if metadata.len() > MAX_AUTH_FILE_BYTES as u64 {
            return Err(AuthError::Read);
        }
        let mut contents = Vec::with_capacity(metadata.len() as usize);
        (&mut file)
            .take(MAX_AUTH_FILE_BYTES as u64 + 1)
            .read_to_end(&mut contents)
            .map_err(|_| AuthError::Read)?;
        if contents.len() > MAX_AUTH_FILE_BYTES {
            return Err(AuthError::Read);
        }
        Ok(contents)
    }

    fn ensure_owned_regular_file(file: &File) -> Result<fs::Metadata, AuthError> {
        let metadata = file.metadata().map_err(|_| AuthError::InvalidPath)?;
        if !metadata.file_type().is_file() {
            return Err(AuthError::InvalidPath);
        }
        // SAFETY: geteuid takes no arguments and cannot fail.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(AuthError::UnsafePermissions);
        }
        Ok(metadata)
    }
}

pub fn redact(input: &str) -> String {
    slim_core::redact_credentials(input)
}

/// `redact` plus literal secret values, longest first — the same discipline as
/// the runtime's `normalize_sensitive_values`. Replacing in arbitrary order
/// lets a shorter secret that overlaps a longer one consume its head and leak
/// the remaining tail.
pub(crate) fn redact_with_secrets(input: &str, secrets: &[String]) -> String {
    let mut secrets: Vec<&String> = secrets.iter().filter(|value| !value.is_empty()).collect();
    secrets.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
    secrets.dedup();
    let mut text = redact(input);
    for secret in secrets {
        text = text.replace(secret.as_str(), "[REDACTED]");
    }
    text
}

/// Reads one owner-only JSON document stored beside the credentials (MCP
/// trust decisions, MCP OAuth tokens). Same path and permission discipline as
/// `auth.json`: symlinks and non-files are refused and the file's ACL is
/// verified before its bytes are trusted. `Ok(None)` when it does not exist.
pub(crate) fn read_secure_json(path: &Path) -> Result<Option<serde_json::Value>, AuthError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(AuthError::Read),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AuthError::InvalidPath);
    }
    let contents = secure_auth_file(path)?;
    serde_json::from_slice(&contents)
        .map(Some)
        .map_err(classify_json_error)
}

pub(crate) fn update_secure_json(
    path: &Path,
    update: impl FnOnce(Option<serde_json::Value>) -> Result<serde_json::Value, AuthError>,
) -> Result<(), AuthError> {
    let _ = ensure_secure_parent(path)?;
    let _guard = lock_auth_store(path)?;
    let current = read_secure_json(path)?;
    let document = update(current)?;
    let bytes = serde_json::to_vec_pretty(&document).map_err(|_| AuthError::InvalidSchema)?;
    atomic_write_secure(path, ".secure-json-", &bytes)
}

#[cfg(any(windows, test))]
fn token_user_buffer_words(required: u32, min_len: usize) -> Result<usize, AuthError> {
    let required = required as usize;
    if required < min_len {
        return Err(AuthError::UnsafePermissions);
    }
    let words = required.div_ceil(std::mem::size_of::<usize>());
    words
        .checked_mul(std::mem::size_of::<usize>())
        .ok_or(AuthError::UnsafePermissions)?;
    Ok(words)
}

#[cfg(any(windows, test))]
fn alloc_aligned_token_buffer(required: u32, min_len: usize) -> Result<Vec<usize>, AuthError> {
    let words = token_user_buffer_words(required, min_len)?;
    Ok(vec![0usize; words])
}

#[cfg(any(windows, test))]
fn validate_token_user_len(returned: u32, min_len: usize, capacity: u32) -> Result<(), AuthError> {
    let returned = returned as usize;
    if returned < min_len || returned > capacity as usize {
        return Err(AuthError::UnsafePermissions);
    }
    Ok(())
}

#[cfg(windows)]
mod native_acl {
    use super::{AuthError, MAX_AUTH_FILE_BYTES};
    use std::fs::File;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, GENERIC_READ,
        GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        GetSecurityInfo, SetEntriesInAclW, SetSecurityInfo, EXPLICIT_ACCESS_W, SET_ACCESS,
        SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        AclSizeInformation, CreateWellKnownSid, EqualSid, GetAce, GetAclInformation, GetLengthSid,
        GetSecurityDescriptorControl, GetTokenInformation, IsValidAcl, IsValidSid, TokenUser,
        WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER,
        ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_MAX_SID_SIZE, SE_DACL_PRESENT,
        SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileAttributeTagInfo, GetFileInformationByHandleEx, GetFileSizeEx,
        GetFileType, ReadFile, CREATE_NEW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_TYPE_DISK, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct NativeHandle(HANDLE);

    impl Drop for NativeHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct LocalAllocation(*mut core::ffi::c_void);

    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(self.0);
                }
            }
        }
    }

    #[derive(Clone)]
    struct Sid(Vec<u8>);

    impl Sid {
        fn as_ptr(&self) -> *mut core::ffi::c_void {
            self.0.as_ptr() as *mut core::ffi::c_void
        }
    }

    struct AllowedSid {
        sid: Sid,
        trustee_type: i32,
    }

    pub(super) struct NativeAuthFile {
        handle: NativeHandle,
    }

    impl NativeAuthFile {
        pub(super) fn create_secure(path: &Path) -> Result<File, AuthError> {
            let path_wide = wide_path(path)?;
            let handle = unsafe {
                CreateFileW(
                    path_wide.as_ptr(),
                    GENERIC_READ
                        | GENERIC_WRITE
                        | windows_sys::Win32::Storage::FileSystem::WRITE_DAC,
                    0,
                    null(),
                    CREATE_NEW,
                    FILE_FLAG_OPEN_REPARSE_POINT,
                    null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                return Err(AuthError::Write);
            }
            let file = Self {
                handle: NativeHandle(handle),
            };
            file.ensure_regular_non_reparse_file()?;
            let allowed = allowed_sids(file.handle.0)?;
            install_dacl(file.handle.0, &allowed)?;
            verify_dacl(file.handle.0, &allowed)?;
            let handle = file.handle.0;
            std::mem::forget(file);
            Ok(unsafe { File::from_raw_handle(handle) })
        }

        fn open_with_access(path: &Path, desired_access: u32) -> Result<Self, AuthError> {
            let path_wide = wide_path(path)?;
            let handle = unsafe {
                CreateFileW(
                    path_wide.as_ptr(),
                    desired_access,
                    FILE_SHARE_READ | FILE_SHARE_DELETE,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OPEN_REPARSE_POINT,
                    null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                return Err(AuthError::UnsafePermissions);
            }
            let file = Self {
                handle: NativeHandle(handle),
            };
            file.ensure_regular_non_reparse_file()?;
            Ok(file)
        }

        pub(super) fn open(path: &Path) -> Result<Self, AuthError> {
            Self::open_with_access(
                path,
                GENERIC_READ | windows_sys::Win32::Storage::FileSystem::READ_CONTROL,
            )
        }

        pub(super) fn secure_and_read(self, path: &Path) -> Result<Vec<u8>, AuthError> {
            let allowed = allowed_sids(self.handle.0)?;
            if verify_dacl(self.handle.0, &allowed).is_ok() {
                return read_contents(self.handle.0);
            }
            drop(self);
            let reopened = Self::open_with_access(
                path,
                GENERIC_READ | windows_sys::Win32::Storage::FileSystem::WRITE_DAC,
            )?;
            let allowed = allowed_sids(reopened.handle.0)?;
            install_dacl(reopened.handle.0, &allowed)?;
            verify_dacl(reopened.handle.0, &allowed)?;
            read_contents(reopened.handle.0)
        }

        fn ensure_regular_non_reparse_file(&self) -> Result<(), AuthError> {
            let mut info = FILE_ATTRIBUTE_TAG_INFO {
                FileAttributes: 0,
                ReparseTag: 0,
            };
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.handle.0,
                    FileAttributeTagInfo,
                    &mut info as *mut _ as *mut core::ffi::c_void,
                    size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
                )
            };
            if ok == 0
                || unsafe { GetFileType(self.handle.0) } != FILE_TYPE_DISK
                || info.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                    != 0
            {
                return Err(AuthError::InvalidPath);
            }
            Ok(())
        }
    }

    fn wide_path(path: &Path) -> Result<Vec<u16>, AuthError> {
        if path.as_os_str().is_empty() {
            return Err(AuthError::InvalidPath);
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        if wide.len() > u32::MAX as usize || wide[..wide.len() - 1].contains(&0) {
            return Err(AuthError::InvalidPath);
        }
        Ok(wide)
    }

    fn current_user_sid() -> Result<Sid, AuthError> {
        let mut token = null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 || token.is_null() {
            return Err(AuthError::UnsafePermissions);
        }
        let token = NativeHandle(token);
        let mut required = 0u32;
        let first =
            unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut required) };
        if first != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || required == 0 {
            return Err(AuthError::UnsafePermissions);
        }
        let min_len = size_of::<TOKEN_USER>();
        const _: () = assert!(std::mem::align_of::<TOKEN_USER>() <= std::mem::align_of::<usize>());
        let mut buffer = super::alloc_aligned_token_buffer(required, min_len)?;
        let mut returned = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr() as *mut core::ffi::c_void,
                required,
                &mut returned,
            )
        };
        if ok == 0 {
            return Err(AuthError::UnsafePermissions);
        }
        super::validate_token_user_len(returned, min_len, required)?;
        debug_assert_eq!(
            buffer.as_ptr() as usize % std::mem::align_of::<TOKEN_USER>(),
            0
        );
        let token_user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        copy_sid(token_user.User.Sid)
    }

    fn well_known_sid(
        kind: windows_sys::Win32::Security::WELL_KNOWN_SID_TYPE,
    ) -> Result<Sid, AuthError> {
        let mut buffer = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut size = buffer.len() as u32;
        let ok = unsafe {
            CreateWellKnownSid(kind, null_mut(), buffer.as_mut_ptr() as *mut _, &mut size)
        };
        if ok == 0 || size == 0 || size > buffer.len() as u32 {
            return Err(AuthError::UnsafePermissions);
        }
        buffer.truncate(size as usize);
        if unsafe { IsValidSid(buffer.as_mut_ptr() as *mut _) } == 0 {
            return Err(AuthError::UnsafePermissions);
        }
        Ok(Sid(buffer))
    }

    fn copy_sid(sid: *mut core::ffi::c_void) -> Result<Sid, AuthError> {
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            return Err(AuthError::UnsafePermissions);
        }
        let length = unsafe { GetLengthSid(sid) } as usize;
        if length == 0 || length > SECURITY_MAX_SID_SIZE as usize {
            return Err(AuthError::UnsafePermissions);
        }
        let bytes = unsafe { std::slice::from_raw_parts(sid as *const u8, length) }.to_vec();
        Ok(Sid(bytes))
    }

    fn owner_sid(handle: HANDLE) -> Result<Sid, AuthError> {
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        let _descriptor = LocalAllocation(descriptor);
        if status != 0 || owner.is_null() || descriptor.is_null() {
            return Err(AuthError::UnsafePermissions);
        }
        copy_sid(owner)
    }

    fn push_unique_sid(sids: &mut Vec<AllowedSid>, sid: Sid, trustee_type: i32) {
        if !sids
            .iter()
            .any(|existing| unsafe { EqualSid(existing.sid.as_ptr(), sid.as_ptr()) != 0 })
        {
            sids.push(AllowedSid { sid, trustee_type });
        }
    }

    fn allowed_sids(handle: HANDLE) -> Result<Vec<AllowedSid>, AuthError> {
        let current_user = current_user_sid()?;
        let owner = owner_sid(handle)?;
        let system = well_known_sid(WinLocalSystemSid)?;
        let administrators = well_known_sid(WinBuiltinAdministratorsSid)?;
        let mut allowed = Vec::with_capacity(4);
        push_unique_sid(&mut allowed, owner, TRUSTEE_IS_USER);
        push_unique_sid(&mut allowed, current_user, TRUSTEE_IS_USER);
        push_unique_sid(&mut allowed, system, TRUSTEE_IS_WELL_KNOWN_GROUP);
        push_unique_sid(&mut allowed, administrators, TRUSTEE_IS_WELL_KNOWN_GROUP);
        Ok(allowed)
    }

    fn trustee(sid: &Sid, trustee_type: i32) -> TRUSTEE_W {
        TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: trustee_type,
            ptstrName: sid.as_ptr() as *mut u16,
        }
    }

    fn install_dacl(handle: HANDLE, sids: &[AllowedSid]) -> Result<(), AuthError> {
        let entries: Vec<EXPLICIT_ACCESS_W> = sids
            .iter()
            .map(|allowed| EXPLICIT_ACCESS_W {
                grfAccessPermissions: FILE_ALL_ACCESS,
                grfAccessMode: SET_ACCESS,
                grfInheritance: NO_INHERITANCE,
                Trustee: trustee(&allowed.sid, allowed.trustee_type),
            })
            .collect();
        let mut acl = null_mut();
        let status =
            unsafe { SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), null(), &mut acl) };
        let _acl = LocalAllocation(acl as *mut core::ffi::c_void);
        if status != 0 || acl.is_null() {
            return Err(AuthError::UnsafePermissions);
        }
        let status = unsafe {
            SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                acl,
                null_mut(),
            )
        };
        if status != 0 {
            return Err(AuthError::UnsafePermissions);
        }
        Ok(())
    }

    fn verify_dacl(handle: HANDLE, expected: &[AllowedSid]) -> Result<(), AuthError> {
        let mut dacl = null_mut();
        let mut descriptor = null_mut();
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        let _descriptor = LocalAllocation(descriptor);
        if status != 0 || dacl.is_null() || descriptor.is_null() {
            return Err(AuthError::UnsafePermissions);
        }

        let mut control = 0u16;
        let mut revision = 0u32;
        let control_ok =
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) };
        if control_ok == 0
            || control & (SE_DACL_PRESENT | SE_DACL_PROTECTED)
                != (SE_DACL_PRESENT | SE_DACL_PROTECTED)
        {
            return Err(AuthError::UnsafePermissions);
        }

        let mut size_info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        let acl_ok = unsafe {
            GetAclInformation(
                dacl,
                &mut size_info as *mut _ as *mut core::ffi::c_void,
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if acl_ok == 0
            || unsafe { IsValidAcl(dacl) } == 0
            || size_info.AceCount as usize != expected.len()
        {
            return Err(AuthError::UnsafePermissions);
        }

        let mut matched = vec![false; expected.len()];
        for index in 0..size_info.AceCount {
            let mut ace = null_mut();
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 || ace.is_null() {
                return Err(AuthError::UnsafePermissions);
            }
            let header = unsafe { &*(ace as *const ACE_HEADER) };
            if header.AceType != 0 || header.AceFlags != 0 {
                return Err(AuthError::UnsafePermissions);
            }
            if (header.AceSize as usize) < size_of::<ACCESS_ALLOWED_ACE>() {
                return Err(AuthError::UnsafePermissions);
            }
            let allowed = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
            if allowed.Mask != FILE_ALL_ACCESS {
                return Err(AuthError::UnsafePermissions);
            }
            let sid = &allowed.SidStart as *const u32 as *mut core::ffi::c_void;
            if unsafe { IsValidSid(sid) } == 0 {
                return Err(AuthError::UnsafePermissions);
            }
            let Some(expected_index) = expected
                .iter()
                .position(|candidate| unsafe { EqualSid(candidate.sid.as_ptr(), sid) != 0 })
            else {
                return Err(AuthError::UnsafePermissions);
            };
            if matched[expected_index] {
                return Err(AuthError::UnsafePermissions);
            }
            matched[expected_index] = true;
        }
        if matched.into_iter().all(|value| value) {
            Ok(())
        } else {
            Err(AuthError::UnsafePermissions)
        }
    }

    fn read_contents(handle: HANDLE) -> Result<Vec<u8>, AuthError> {
        let mut size = 0i64;
        if unsafe { GetFileSizeEx(handle, &mut size) } == 0
            || size < 0
            || size as u64 > MAX_AUTH_FILE_BYTES as u64
        {
            return Err(AuthError::Read);
        }
        let size = usize::try_from(size).map_err(|_| AuthError::Read)?;
        let mut contents = vec![0u8; size];
        let mut offset = 0usize;
        while offset < contents.len() {
            let requested = (contents.len() - offset).min(u32::MAX as usize) as u32;
            let mut read = 0u32;
            if unsafe {
                ReadFile(
                    handle,
                    contents[offset..].as_mut_ptr(),
                    requested,
                    &mut read,
                    null_mut(),
                )
            } == 0
                || read == 0
            {
                return Err(AuthError::Read);
            }
            offset = offset.checked_add(read as usize).ok_or(AuthError::Read)?;
        }
        let mut final_size = 0i64;
        if unsafe { GetFileSizeEx(handle, &mut final_size) } == 0 || final_size != size as i64 {
            return Err(AuthError::Read);
        }
        Ok(contents)
    }
}

#[cfg(windows)]
use native_acl::NativeAuthFile;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_provider_entry_removes_all_registry_aliases_without_duplicates() {
        let mut document = serde_json::json!({
            "version": 1,
            "active_provider": "agy",
            "providers": {
                "anthropic": { "api_key": "canonical-anthropic" },
                "claude": { "api_key": "alias-claude", "preferred_method": "api_key" },
                "codex": { "oauth": { "access": "c" } },
                "grok": { "api_key": "alias-grok" },
                "google_vertex": { "api_key": "alias-vertex" },
                "agy": { "oauth": { "access": "a" } },
                "cline_pass": { "api_key": "alias-cline-pass" },
                "cp": { "preferred_method": "api_key" }
            }
        });

        for canonical in [
            "anthropic",
            "openai-codex",
            "xai",
            "google-vertex",
            "antigravity-cli",
            "cline-pass",
        ] {
            canonicalize_provider_entry(&mut document, canonical);
        }

        assert_eq!(document["active_provider"], "antigravity-cli");
        let providers = document["providers"].as_object().expect("providers object");
        for removed in ["claude", "codex", "grok", "google_vertex", "agy", "cline_pass", "cp"] {
            assert!(
                !providers.contains_key(removed),
                "alias `{removed}` should have been removed"
            );
        }
        assert_eq!(providers["anthropic"]["api_key"], "canonical-anthropic");
        assert_eq!(providers["anthropic"]["preferred_method"], "api_key");
        assert_eq!(providers["openai-codex"]["oauth"]["access"], "c");
        assert_eq!(providers["xai"]["api_key"], "alias-grok");
        assert_eq!(providers["google-vertex"]["api_key"], "alias-vertex");
        assert_eq!(providers["antigravity-cli"]["oauth"]["access"], "a");
        assert_eq!(providers["cline-pass"]["api_key"], "alias-cline-pass");
        assert_eq!(providers["cline-pass"]["preferred_method"], "api_key");
    }

    #[test]
    fn canonicalize_provider_entry_handles_mixed_case_alias() {
        let mut document = serde_json::json!({
            "version": 1,
            "active_provider": "Claude",
            "providers": {
                "Claude": { "api_key": "mixed-case-key" }
            }
        });
        canonicalize_provider_entry(&mut document, "anthropic");
        assert_eq!(document["active_provider"], "anthropic");
        let providers = document["providers"].as_object().expect("providers object");
        assert!(!providers.contains_key("Claude"));
        assert_eq!(providers["anthropic"]["api_key"], "mixed-case-key");
    }

    #[test]
    fn token_user_buffer_enforces_alignment_and_minimum_size() {
        let word = std::mem::size_of::<usize>();
        let min_len = word * 2;

        assert_eq!(token_user_buffer_words(0, min_len), Err(AuthError::UnsafePermissions));
        assert_eq!(
            token_user_buffer_words((min_len - 1) as u32, min_len),
            Err(AuthError::UnsafePermissions)
        );
        assert!(alloc_aligned_token_buffer((min_len - 1) as u32, min_len).is_err());

        assert_eq!(token_user_buffer_words(min_len as u32, min_len), Ok(2));
        assert_eq!(token_user_buffer_words((min_len + 1) as u32, min_len), Ok(3));
        assert_eq!(
            token_user_buffer_words((min_len + word - 1) as u32, min_len),
            Ok(3)
        );

        let buf = alloc_aligned_token_buffer((min_len + 1) as u32, min_len)
            .expect("allocate aligned token buffer");
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.as_ptr() as usize % std::mem::align_of::<usize>(), 0);
        assert!(buf.len() * word >= min_len + 1);

        assert_eq!(
            validate_token_user_len((min_len - 1) as u32, min_len, (min_len + word) as u32),
            Err(AuthError::UnsafePermissions)
        );
        assert_eq!(
            validate_token_user_len((min_len + word + 1) as u32, min_len, (min_len + word) as u32),
            Err(AuthError::UnsafePermissions)
        );
        assert_eq!(
            validate_token_user_len(min_len as u32, min_len, (min_len + word) as u32),
            Ok(())
        );
        assert_eq!(
            validate_token_user_len((min_len + word) as u32, min_len, (min_len + word) as u32),
            Ok(())
        );
    }
}

