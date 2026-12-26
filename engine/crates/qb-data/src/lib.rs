//! Data layer: the global source registry, adapter processes and aligned panels.
//! See `docs/06-data-model.md`.

pub mod dataset;
pub mod disk_cache;
mod events;
pub mod hash;
pub mod indicators;
pub mod panel;
pub mod registry;
pub mod resample;
pub mod sessions;
pub mod segments;
pub mod sources;
pub mod trust;

pub use panel::{CategoricalColumn, MISSING_CATEGORY, MarketPanel, PanelBuilder, field_requirements};
pub use registry::{FieldAgg, MarketEntry, Registry, SourceEntry, UniverseEntry, UniverseKind, default_registry_path};
pub use disk_cache::CacheStats;
pub use indicators::wilder_atr;
pub use sources::{DataManager, RevocableProcess, SourceDisabledError, UniverseSel, WorkspaceGrant};
pub use qb_schema::{Timeframe, bars_per_day};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// A research project's `quant-bench.toml`. It references registered universes; it never declares data paths.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceConfig {
    pub workspace: WorkspaceSection,
    #[serde(default)]
    pub storage: StorageSection,
    /// Removed in the registry redesign; only detected to print a migration hint.
    #[serde(default)]
    pub datasets: Option<toml::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceSection {
    pub name: String,
    #[serde(default = "default_currency")]
    pub base_currency: String,
    #[serde(default)]
    pub default_universe: Option<String>,
}

fn default_currency() -> String {
    "USD".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct StorageSection {
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
}

impl Default for StorageSection {
    fn default() -> Self {
        Self { state_dir: default_state_dir() }
    }
}

fn default_state_dir() -> String {
    ".quant-bench".into()
}

impl WorkspaceConfig {
    pub fn init_if_missing(workspace_root: &Path) -> Result<bool> {
        #[derive(Serialize)]
        struct InitialConfig<'a> {
            workspace: InitialWorkspace<'a>,
        }

        #[derive(Serialize)]
        struct InitialWorkspace<'a> {
            name: &'a str,
            base_currency: String,
        }

        fs::create_dir_all(workspace_root)?;
        let name = workspace_root.file_name().and_then(|name| name.to_str())
            .filter(|name| !name.is_empty()).unwrap_or("default");
        let config = toml::to_string_pretty(&InitialConfig {
            workspace: InitialWorkspace { name, base_currency: default_currency() },
        })?;
        let path = workspace_root.join("quant-bench.toml");
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => file.write_all(config.as_bytes()).map(|()| true),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
            Err(err) => Err(err),
        }.with_context(|| format!("failed to initialize {}", path.display()))
    }

    pub fn load(workspace_root: &Path) -> Result<Self> {
        let cfg_path = workspace_root.join("quant-bench.toml");
        let raw = fs::read_to_string(&cfg_path).with_context(|| format!("failed to read {}", cfg_path.display()))?;
        let cfg: Self = toml::from_str(&raw).with_context(|| format!("failed to parse {}", cfg_path.display()))?;
        if cfg.datasets.is_some() {
            tracing::warn!(
                "{}: [datasets] is no longer used. Register data once with `qb source register` (global registry) and set [workspace] default_universe instead.",
                cfg_path.display()
            );
        }
        Ok(cfg)
    }

    pub fn state_dir_path(&self, workspace_root: &Path) -> PathBuf {
        workspace_root.join(&self.storage.state_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_creates_loadable_config_and_preserves_edits() {
        let root = std::env::temp_dir().join(format!("qb-init-{}", std::process::id()));
        let workspace = root.join("Research \"alpha\" 中文");
        assert!(WorkspaceConfig::init_if_missing(&workspace).unwrap());
        let config = WorkspaceConfig::load(&workspace).unwrap();
        assert_eq!(config.workspace.name, "Research \"alpha\" 中文");
        assert_eq!(config.workspace.base_currency, "USD");

        let path = workspace.join("quant-bench.toml");
        let edited = "# User edits\n[workspace]\nname = 'Custom'\n";
        fs::write(&path, edited).unwrap();
        assert!(!WorkspaceConfig::init_if_missing(&workspace).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        fs::remove_dir_all(root).unwrap();
    }
}
