use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::fs::read_to_string;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, MutexGuard};
use tracing::{debug, error, info};

use crate::bang::Bang;
use crate::cli::{Cli, SubCommand};
use crate::update_bangs;

const DEFAULT_SEARCH: &str = "https://www.qwant.com/?q={}";
const DEFAULT_SEARCH_SUGGESTIONS: &str = "https://search.brave.com/api/suggest?q={}";

/// Configuration read from the file.
#[derive(Deserialize, Debug, Default)]
pub struct FileConfig {
    pub port: Option<u16>,
    pub ip: Option<IpAddr>,
    pub bangs_url: Option<String>,
    pub default_search: Option<String>,
    pub search_suggestions: Option<String>,
    pub bangs: Option<Vec<Bang>>,
}

/// Configuration read from the CLI.
#[derive(Debug, Default)]
pub struct Config {
    pub port: Option<u16>,
    pub ip: Option<IpAddr>,
    pub bangs_url: Option<String>,
    pub default_search: Option<String>,
    pub search_suggestions: Option<String>,
}

/// Final application configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    pub port: u16,
    pub ip: IpAddr,
    pub bangs_url: String,
    pub default_search: String,
    pub search_suggestions: String,
    pub bangs: Option<Vec<Bang>>,
}

#[derive(Clone, Debug)]
pub struct AppState {
    inner: Arc<RwLock<StateData>>,
    config_update: Arc<Mutex<()>>,
}

#[derive(Debug)]
pub struct StateData {
    pub config: AppConfig,
    pub bang_cache: HashMap<String, String>,
}

impl AppState {
    #[must_use]
    pub fn new(config: AppConfig) -> Self {
        Self {
            inner: Arc::new(RwLock::new(StateData {
                config,
                bang_cache: HashMap::new(),
            })),
            config_update: Arc::new(Mutex::new(())),
        }
    }

    /// Serializes file-backed configuration mutations across state clones.
    pub async fn lock_config_update(&self) -> MutexGuard<'_, ()> {
        self.config_update.lock().await
    }

    pub fn with_inner<T, F: FnOnce(&StateData) -> T>(&self, f: F) -> T {
        let inner = self.inner.read();
        f(&inner)
    }

    pub fn with_inner_mut<T, F: FnOnce(&mut StateData) -> T>(&self, f: F) -> T {
        let mut inner = self.inner.write();
        f(&mut inner)
    }
}

impl Config {
    /// Merge CLI configuration with an optional file configuration.
    /// CLI options take precedence over file values and fall back on
    /// `AppConfig` defaults.
    #[must_use]
    pub fn merge(self, file: Option<FileConfig>) -> AppConfig {
        let default = AppConfig::default();
        let file = file.unwrap_or(FileConfig {
            port: None,
            ip: None,
            bangs_url: None,
            default_search: None,
            search_suggestions: None,
            bangs: None,
        });
        AppConfig {
            port: self.port.or(file.port).unwrap_or(default.port),
            ip: self.ip.or(file.ip).unwrap_or(default.ip),
            bangs_url: self
                .bangs_url
                .or(file.bangs_url)
                .unwrap_or(default.bangs_url),
            default_search: self
                .default_search
                .or(file.default_search)
                .unwrap_or(default.default_search),
            search_suggestions: self
                .search_suggestions
                .or(file.search_suggestions)
                .unwrap_or(default.search_suggestions),
            bangs: file.bangs,
        }
    }
}

impl FileConfig {
    /// Merge CLI configuration with an optional file configuration.
    /// CLI options take precedence over file values.
    #[must_use]
    pub fn merge(self, config: Config) -> AppConfig {
        AppConfig {
            port: config.port.or(self.port).unwrap_or(3000),
            ip: config
                .ip
                .or(self.ip)
                .unwrap_or_else(|| IpAddr::from([127, 0, 0, 1])),
            bangs_url: config
                .bangs_url
                .or(self.bangs_url)
                .unwrap_or_else(|| "https://duckduckgo.com/bang.js".to_string()),
            default_search: config
                .default_search
                .or(self.default_search)
                .unwrap_or_else(|| DEFAULT_SEARCH.to_string()),
            search_suggestions: config
                .search_suggestions
                .or(self.search_suggestions)
                .unwrap_or_else(|| DEFAULT_SEARCH_SUGGESTIONS.to_string()),
            bangs: self.bangs,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            ip: IpAddr::from([127, 0, 0, 1]),
            bangs_url: "https://duckduckgo.com/bang.js".to_string(),
            default_search: DEFAULT_SEARCH.to_string(),
            search_suggestions: DEFAULT_SEARCH_SUGGESTIONS.to_string(),
            bangs: None,
        }
    }
}

impl From<Cli> for Config {
    fn from(cli: Cli) -> Self {
        match cli.command {
            Some(SubCommand::Serve { port, ip }) => {
                Self {
                    port,
                    ip,
                    bangs_url: cli.bangs_url,
                    default_search: cli.default_search,
                    search_suggestions: cli.search_suggestions,
                }
            },
            Some(SubCommand::Resolve { .. }) => {
                Self {
                    port: None,
                    ip: None,
                    bangs_url: cli.bangs_url,
                    default_search: cli.default_search,
                    search_suggestions: cli.search_suggestions,
                }
            },
            _ => Self::default(),
        }
    }
}

/// Reloads configuration from disk while preserving CLI options.
pub async fn reload_config(app_state: &AppState) -> Result<()> {
    let _guard = app_state.lock_config_update().await;
    let file_config = get_file_config();

    match file_config {
        Ok(file_config) => {
            let mut config = app_state.inner.read().config.clone();
            config.bangs = file_config.bangs;
            let state_clone = AppState::new(config);

            // Reload bang cache with the clone
            if let Err(e) = update_bangs(&state_clone, true).await {
                error!("Failed to update bang commands: {e}");
                bail!("Failed to update bang commands: {e}");
            }

            {
                let mut app_state_inner = app_state.inner.write();
                app_state_inner.config = state_clone.inner.read().config.clone();
                app_state_inner
                    .bang_cache
                    .clone_from(&state_clone.inner.read().bang_cache);
            }

            info!("Configuration reloaded successfully");
            Ok(())
        },
        Err(e) => {
            debug!("No valid configuration file found, nothing was changed.");
            bail!("No valid configuration file found: {e}")
        },
    }
}

fn config_path() -> PathBuf {
    if let Ok(config_dir) = env::var("XDG_CONFIG_HOME")
        && !config_dir.is_empty()
    {
        PathBuf::from(config_dir)
            .join("redirector")
            .join("config.toml")
    } else {
        let home_dir = env::var("HOME").unwrap_or_else(|_| ".".to_string());
        Path::new(&home_dir)
            .join(".config")
            .join("redirector")
            .join("config.toml")
    }
}

pub fn get_file_config() -> Result<FileConfig> {
    let config_path = config_path();
    let contents = read_to_string(&config_path).with_context(|| {
        format!(
            "Failed to read configuration file at {}",
            config_path.display()
        )
    })?;
    toml::from_str(&contents).with_context(|| {
        format!(
            "Failed to parse configuration file at {}",
            config_path.display()
        )
    })
}

pub fn append_file_config(bang: Bang) -> Result<()> {
    let config_path = config_path();
    let mut contents = read_to_string(&config_path).with_context(|| {
        format!(
            "Failed to read configuration file at {}",
            config_path.display()
        )
    })?;
    write!(contents, "\n[[bangs]]")?;
    write!(contents, "\ntrigger = \"{}\"", bang.trigger)?;
    write!(contents, "\nurl_template = \"{}\"", bang.url_template)?;
    if let Some(category) = bang.category {
        write!(contents, "\ncategory = \"{category}\"")?;
    }
    if let Some(domain) = bang.domain {
        write!(contents, "\ndomain = \"{domain}\"")?;
    }
    if let Some(relevance) = bang.relevance {
        write!(contents, "\nrelevance = {relevance}")?;
    }
    if let Some(short_name) = bang.short_name {
        write!(contents, "\nshort_name = \"{short_name}\"")?;
    }
    if let Some(subcategory) = bang.subcategory {
        write!(contents, "\nsubcategory = \"{subcategory}\"")?;
    }
    writeln!(contents)?;
    std::fs::write(&config_path, contents).with_context(|| {
        format!(
            "Failed to write configuration file at {}",
            config_path.display()
        )
    })?;
    info!("Configuration file updated successfully.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mutation_lock_is_shared_by_clones() {
        let state = AppState::new(AppConfig::default());
        let clone = state.clone();
        let guard = state.lock_config_update().await;
        assert!(
            clone.config_update.try_lock().is_err(),
            "clone must share the lock"
        );
        // Ordinary reads remain available while a mutation is in progress
        assert_eq!(clone.with_inner(|inner| inner.config.port), 3000);
        drop(guard);
        let _guard = clone.lock_config_update().await;
        assert!(
            state.config_update.try_lock().is_err(),
            "original must share the lock"
        );
    }

    #[tokio::test]
    async fn reload_waits_for_mutation_lock() {
        let state = AppState::new(AppConfig::default());
        let guard = state.lock_config_update().await;
        let clone = state.clone();
        let reload = tokio::spawn(async move { reload_config(&clone).await });
        tokio::task::yield_now().await;
        assert!(
            !reload.is_finished(),
            "reload must wait before reading the file"
        );
        reload.abort();
        assert!(reload.await.expect_err("reload was aborted").is_cancelled());
        drop(guard);
    }
}
