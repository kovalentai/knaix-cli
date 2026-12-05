use anyhow::{Context, Result};
use home::home_dir;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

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
        fs::create_dir_all(&dir).expect("could not create a scratch home");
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

/// Returns the full path to the .knaix/config.json file.
pub fn get_config_path() -> PathBuf {
    let mut path = home().expect("Could not find home directory");
    path.push(".knaix");
    if !path.exists() {
        crate::fs_util::create_private_dir(&path).expect("Could not create config directory");
    }
    path.push("config.json");
    path
}

/// Loads the config from disk without environment overrides, returning an
/// error if the file exists but cannot be read or parsed as JSON.
///
/// Background writers (such as the daily update check) use this so they never
/// overwrite a damaged config file with defaults.
pub fn try_load_stored_config() -> Result<Config> {
    let path = get_config_path();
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

/// Loads the effective config: what is on disk, with environment overrides
/// applied on top. Use this for reading; never save the result.
pub fn load_config() -> Config {
    let mut config = load_stored_config();

    if let Ok(env_ctx) = env::var("KNAIX_CONTEXT") {
        let trimmed = env_ctx.trim();
        if !trimmed.is_empty() {
            if let Some(profile) = config.contexts.get(trimmed).cloned() {
                config.apply_profile(&profile);
                config.active_context = Some(trimmed.to_string());
            }
        }
    }

    if let Ok(env_url) = env::var("KNAIX_API_URL") {
        config.api_url = env_url;
    }
    if let Ok(env_token) = env::var("KNAIX_TOKEN") {
        config.token = Some(env_token);
    }
    if let Ok(env_ca) = env::var("KNAIX_CA_CERT") {
        let trimmed = env_ca.trim();
        if !trimmed.is_empty() {
            config.ca_cert = Some(trimmed.to_string());
        }
    }

    config
}

/// Saves the config to disk atomically using a unique owner-only temp file + rename.
pub fn save_config(config: &Config) -> Result<()> {
    let target_path = get_config_path();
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
}
