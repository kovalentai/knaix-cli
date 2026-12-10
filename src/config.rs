use crate::exit::{Code, WithCode};
use anyhow::{anyhow, Context, Result};
use home::home_dir;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Process-wide context name override set by global `--context`.
static CLI_CONTEXT_OVERRIDE: OnceLock<String> = OnceLock::new();

/// Process-wide config directory override set by global `--config-dir`.
static CLI_CONFIG_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Record a CLI `--context` flag for this invocation.
pub fn set_context_override(name: String) {
    let trimmed = name.trim();
    if !trimmed.is_empty() {
        let _ = CLI_CONTEXT_OVERRIDE.set(trimmed.to_string());
    }
}

/// Record a CLI `--config-dir` flag for this invocation.
pub fn set_config_dir_override(dir: PathBuf) {
    if !dir.as_os_str().is_empty() {
        let _ = CLI_CONFIG_DIR_OVERRIDE.set(dir);
    }
}

/// Return the effective context override (`--context` beats `KNAIX_CONTEXT`).
pub fn active_context_override() -> Option<String> {
    if let Some(cli) = CLI_CONTEXT_OVERRIDE.get() {
        return Some(cli.clone());
    }
    env::var("KNAIX_CONTEXT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// A named environment profile managed by `knaix context`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ContextProfile {
    pub api_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Config {
    pub token: Option<String>,
    pub username: Option<String>,
    #[serde(default = "default_api_url")]
    pub api_url: String,
    pub default_node_id: Option<String>,
    #[serde(default)]
    pub last_update_check: Option<u64>,
    #[serde(default)]
    pub latest_known_version: Option<String>,
    /// Optional path to a PEM CA certificate bundle for internal/enterprise PKI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
    /// Currently active context name, when contexts are in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_context: Option<String>,
    /// Saved named environments (`prod`, `staging`, `local`, etc.).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub contexts: BTreeMap<String, ContextProfile>,
}

/// Written by hand rather than derived. A derived `Default` gives `api_url` an
/// empty string, and the serde attribute above only fills the field in when it
/// is missing from the JSON. Saving a defaulted config would write
/// `"api_url": ""`, which is then present on every later read and so never
/// repaired.
impl Default for Config {
    fn default() -> Self {
        Self {
            token: None,
            username: None,
            api_url: default_api_url(),
            default_node_id: None,
            last_update_check: None,
            latest_known_version: None,
            ca_cert: None,
            active_context: None,
            contexts: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Snapshot the active top-level settings into a `ContextProfile`.
    pub fn snapshot_active(&self) -> ContextProfile {
        ContextProfile {
            api_url: self.api_url.clone(),
            username: self.username.clone(),
            token: self.token.clone(),
            default_node_id: self.default_node_id.clone(),
            ca_cert: self.ca_cert.clone(),
        }
    }

    /// Overlay a saved `ContextProfile` onto the top-level fields.
    pub fn apply_profile(&mut self, profile: &ContextProfile) {
        self.api_url = profile.api_url.clone();
        self.username = profile.username.clone();
        self.token = profile.token.clone();
        self.default_node_id = profile.default_node_id.clone();
        self.ca_cert = profile.ca_cert.clone();
    }
}

fn default_api_url() -> String {
    "https://api.kovalentai.com".to_string()
}

#[cfg(test)]
thread_local! {
    // Set by `ScratchHome`, so a test's saves never reach the real ~/.knaix.
    static TEST_HOME: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Points this thread's config at a fresh, empty directory until dropped.
///
/// Per thread, not per process: setting HOME would race every other test.
/// An async test needs tokio's default current-thread runtime for the same
/// reason.
#[cfg(test)]
pub(crate) struct ScratchHome(pub PathBuf);

#[cfg(test)]
impl ScratchHome {
    pub(crate) fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("knaix-home-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".knaix")).expect("could not create a scratch home");
        TEST_HOME.with(|h| *h.borrow_mut() = Some(dir.clone()));
        ScratchHome(dir)
    }
}

#[cfg(test)]
impl Drop for ScratchHome {
    fn drop(&mut self) {
        TEST_HOME.with(|h| *h.borrow_mut() = None);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The user's home directory, or the test's scratch one under `ScratchHome`.
pub fn home() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(h) = TEST_HOME.with(|h| h.borrow().clone()) {
        return Some(h);
    }
    home_dir()
}

/// Whether this test runs under a `ScratchHome`.
#[cfg(test)]
pub(crate) fn in_scratch_home() -> bool {
    TEST_HOME.with(|h| h.borrow().is_some())
}

/// Resolve the `.knaix` configuration directory without creating it on disk.
///
/// Honors `--config-dir`, then `KNAIX_CONFIG_DIR`, then `$HOME/.knaix`
/// (except under unit-test `ScratchHome`, which always stays isolated).
pub fn try_config_dir() -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(h) = TEST_HOME.with(|h| h.borrow().clone()) {
        return Ok(h.join(".knaix"));
    }
    if let Some(cli_dir) = CLI_CONFIG_DIR_OVERRIDE.get() {
        return Ok(cli_dir.clone());
    }
    if let Some(raw) = env::var_os("KNAIX_CONFIG_DIR") {
        if !raw.is_empty() {
            return Ok(PathBuf::from(raw));
        }
    }
    let home = home()
        .ok_or_else(|| anyhow!("Could not find home directory. Set HOME or KNAIX_CONFIG_DIR."))?;
    Ok(home.join(".knaix"))
}

/// Resolve the `config.json` path without panicking or creating directories.
pub fn try_get_config_path() -> Result<PathBuf> {
    Ok(try_config_dir()?.join("config.json"))
}

/// Returns the full path to the `.knaix/config.json` file without mutating the filesystem.
pub fn get_config_path() -> PathBuf {
    try_get_config_path().unwrap_or_else(|_| PathBuf::from(".knaix").join("config.json"))
}

/// Loads the config from disk without environment overrides, returning an
/// error if the file exists but cannot be read or parsed as JSON.
///
/// Background writers (such as the daily update check) use this so they never
/// overwrite a damaged config file with defaults.
pub fn try_load_stored_config() -> Result<Config> {
    let path = try_get_config_path()?;
    let mut config = if path.exists() {
        let content = fs::read_to_string(&path)
            .with_context(|| format!("Could not read {}", path.display()))?;
        serde_json::from_str(&content)
            .with_context(|| format!("Could not parse {}", path.display()))?
    } else {
        Config::default()
    };

    // Repair configs already written with an empty api_url by earlier versions.
    // Without this they stay broken, because the field is present and so serde
    // never substitutes the default.
    if config.api_url.trim().is_empty() {
        config.api_url = default_api_url();
    }

    Ok(config)
}

/// Loads the config exactly as stored on disk, with no environment overrides
/// applied.
///
/// Anything that mutates and then saves the config must start here. Starting
/// from `load_config` would fold an ephemeral `KNAIX_TOKEN` or `KNAIX_API_URL`
/// into the saved file, writing a credential the caller only meant to use for
/// the current process to disk in plaintext.
pub fn load_stored_config() -> Config {
    match try_load_stored_config() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("Warning: {err}; using defaults.");
            Config::default()
        }
    }
}

/// Loads the effective config and fails closed if `--context` / `KNAIX_CONTEXT`
/// names a context that does not exist.
pub fn try_load_config() -> Result<Config> {
    let mut config = load_stored_config();

    if let Some(ctx_name) = active_context_override() {
        let Some(profile) = config.contexts.get(&ctx_name).cloned() else {
            return Err(anyhow!(
                "No context named '{ctx_name}'. Run 'knaix context list' to see saved contexts."
            ))
            .coded(Code::NotFound);
        };
        config.apply_profile(&profile);
        config.active_context = Some(ctx_name);
    }

    if let Ok(env_url) = env::var("KNAIX_API_URL") {
        let trimmed = env_url.trim();
        if !trimmed.is_empty() {
            config.api_url = trimmed.to_string();
        }
    }
    if let Ok(env_token) = env::var("KNAIX_TOKEN") {
        let trimmed = env_token.trim();
        if !trimmed.is_empty() {
            config.token = Some(trimmed.to_string());
        }
    }
    if let Ok(env_ca) = env::var("KNAIX_CA_CERT") {
        let trimmed = env_ca.trim();
        if !trimmed.is_empty() {
            config.ca_cert = Some(trimmed.to_string());
        }
    }

    Ok(config)
}

/// Loads the effective config: what is on disk, with environment overrides
/// applied on top. Use this for reading; never save the result.
pub fn load_config() -> Config {
    match try_load_config() {
        Ok(cfg) => cfg,
        Err(_) => {
            // Non-fallible callers (such as redaction) fall back to stored config
            // plus non-context env vars; command entrypoints use `try_load_config()`.
            let mut config = load_stored_config();
            if let Ok(env_url) = env::var("KNAIX_API_URL") {
                let trimmed = env_url.trim();
                if !trimmed.is_empty() {
                    config.api_url = trimmed.to_string();
                }
            }
            if let Ok(env_token) = env::var("KNAIX_TOKEN") {
                let trimmed = env_token.trim();
                if !trimmed.is_empty() {
                    config.token = Some(trimmed.to_string());
                }
            }
            if let Ok(env_ca) = env::var("KNAIX_CA_CERT") {
                let trimmed = env_ca.trim();
                if !trimmed.is_empty() {
                    config.ca_cert = Some(trimmed.to_string());
                }
            }
            config
        }
    }
}

/// Mutate the targeted context profile and persist atomically.
///
/// When `--context` or `KNAIX_CONTEXT` is set, mutations target that saved
/// context profile without corrupting the disk's default/active context.
/// When no override is set, mutations update the top-level fields and keep
/// `contexts[active_context]` synchronized.
pub fn update_active_config<F>(mutate: F) -> Result<ContextProfile>
where
    F: FnOnce(&mut ContextProfile),
{
    let mut stored = load_stored_config();
    if let Some(ctx_name) = active_context_override() {
        let Some(existing) = stored.contexts.get(&ctx_name).cloned() else {
            return Err(anyhow!(
                "No context named '{ctx_name}'. Run 'knaix context list' to see saved contexts."
            ))
            .coded(Code::NotFound);
        };
        let mut profile = existing;
        mutate(&mut profile);
        stored.contexts.insert(ctx_name.clone(), profile.clone());
        if stored.active_context.as_deref() == Some(ctx_name.as_str()) {
            stored.apply_profile(&profile);
        }
        save_config(&stored)?;
        return Ok(profile);
    }

    let mut profile = stored.snapshot_active();
    mutate(&mut profile);
    stored.apply_profile(&profile);
    if let Some(active) = stored.active_context.clone() {
        if stored.contexts.contains_key(&active) {
            stored.contexts.insert(active, profile.clone());
        }
    }
    save_config(&stored)?;
    Ok(profile)
}

/// Saves the config to disk atomically using a unique owner-only temp file + rename.
pub fn save_config(config: &Config) -> Result<()> {
    let target_path = try_get_config_path()?;
    if let Some(parent) = target_path.parent() {
        if !parent.exists() {
            crate::fs_util::create_private_dir(parent)
                .with_context(|| format!("Could not create {}", parent.display()))?;
        }
    }
    let content = serde_json::to_string_pretty(config).context("Could not serialize config")?;
    crate::fs_util::write_private(&target_path, content.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_saved_config_reads_back_and_only_its_owner_can_read_it() {
        let _home = ScratchHome::new();
        let config = Config {
            token: Some("secret".into()),
            ..Config::default()
        };
        save_config(&config).unwrap();

        assert_eq!(load_stored_config().token.as_deref(), Some("secret"));
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(get_config_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn a_config_that_cannot_be_replaced_is_an_error_and_is_left_alone() {
        let _home = ScratchHome::new();
        // A non-empty directory where the file belongs: nothing can rename onto it.
        let occupied = get_config_path().join("occupied");
        fs::create_dir_all(&occupied).unwrap();

        let err = save_config(&Config::default()).unwrap_err();

        assert!(err.to_string().starts_with("Failed to move"), "{err}");
        assert!(occupied.exists());
    }

    #[test]
    fn corrupt_config_is_reported_by_try_load_and_falls_back_in_load() {
        let _home = ScratchHome::new();
        let path = get_config_path();
        fs::write(&path, "{not valid json").unwrap();

        assert!(try_load_stored_config().is_err());
        let fallback = load_stored_config();
        assert_eq!(fallback.api_url, default_api_url());
        assert!(fallback.token.is_none());
    }

    #[test]
    fn update_active_config_syncs_named_active_context_and_default() {
        let _home = ScratchHome::new();
        let mut cfg = Config {
            api_url: "https://prod.example.test".into(),
            active_context: Some("prod".into()),
            ..Config::default()
        };
        cfg.contexts.insert("prod".into(), cfg.snapshot_active());
        save_config(&cfg).unwrap();

        let updated = update_active_config(|profile| {
            profile.token = Some("tok-prod".into());
            profile.default_node_id = Some("node-1".into());
        })
        .unwrap();
        assert_eq!(updated.token.as_deref(), Some("tok-prod"));
        assert_eq!(updated.default_node_id.as_deref(), Some("node-1"));

        let reloaded = load_stored_config();
        assert_eq!(reloaded.token.as_deref(), Some("tok-prod"));
        assert_eq!(reloaded.contexts["prod"].token.as_deref(), Some("tok-prod"));
        assert_eq!(
            reloaded.contexts["prod"].default_node_id.as_deref(),
            Some("node-1")
        );
    }
}
