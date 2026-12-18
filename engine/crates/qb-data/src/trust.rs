//! Workspace trust is local to this user and binds the exact registry bytes.

use crate::registry::{
    Registry, SourceEntry, normalize_absolute_path, redact_source_entry, same_registry_path,
};
use crate::sources::SourceDisabledError;
use anyhow::{Context, Result, bail, ensure};
use qb_schema::{
    CustomAdapterCommand, SourceStatus, WorkspaceTrustInfo, WorkspaceTrustReason, sha256_hex,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub fn default_trusted_workspaces_path() -> PathBuf {
    if let Some(path) = std::env::var_os("QB_TRUSTED_WORKSPACES").filter(|path| !path.is_empty()) {
        return path.into();
    }
    dirs::data_dir()
        .map(|dir| dir.join("quant-bench").join("trusted-workspaces.json"))
        .unwrap_or_default()
}

#[derive(Serialize, Deserialize)]
struct TrustStore {
    version: u32,
    workspaces: BTreeMap<PathBuf, TrustRecord>,
}

#[derive(Serialize, Deserialize)]
struct TrustRecord {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    registry_sha256: Option<String>,
    trusted_at: String,
}

impl TrustStore {
    fn read(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    workspaces: BTreeMap::new(),
                });
            }
            result => {
                result.with_context(|| format!("failed to read trust store {}", path.display()))?
            }
        };
        let store: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid trust store {}", path.display()))?;
        ensure!(
            store.version == 1,
            "unsupported trust store version in {}",
            path.display()
        );
        for (workspace, record) in &store.workspaces {
            ensure!(
                workspace.is_absolute()
                    && record.registry_sha256.as_deref().is_none_or(valid_sha256)
                    && chrono::DateTime::parse_from_rfc3339(&record.trusted_at).is_ok(),
                "invalid workspace record in {}",
                path.display(),
            );
        }
        Ok(store)
    }

    fn write(&self, path: &Path) -> Result<()> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let parent = path
            .parent()
            .context("trust store needs a parent directory")?;
        let (temporary, mut file) = loop {
            let next = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let temporary = parent.join(format!(".qb-trust-{}-{next}.tmp", std::process::id()));
            match private_file_options().create_new(true).open(&temporary) {
                Ok(file) => break (temporary, file),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let result = (|| -> Result<()> {
            serde_json::to_writer_pretty(&mut file, self)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result.with_context(|| format!("failed to save trust store {}", path.display()))
    }
}

fn private_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn lock_path(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    lock.into()
}

fn lock_store(path: &Path) -> Result<File> {
    let parent = path
        .parent()
        .context("trust store needs a parent directory")?;
    fs::create_dir_all(parent)?;
    let file = private_file_options()
        .create(true)
        .truncate(false)
        .open(lock_path(path))?;
    file.lock()?;
    Ok(file)
}

pub fn canonical_workspace_path(workspace: &Path) -> Result<PathBuf> {
    normalize_absolute_path(workspace)
}

fn require_same_workspace(workspace: &Path, canonical: &Path) -> Result<()> {
    ensure!(
        canonical_workspace_path(workspace)? == canonical,
        "workspace path changed; review the commands again"
    );
    Ok(())
}

fn lock_workspace_store(workspace: &Path, canonical: &Path, path: &Path) -> Result<File> {
    let lock = lock_store(path)?;
    require_same_workspace(workspace, canonical)?;
    Ok(lock)
}

fn store_path(workspace: &Path) -> Result<PathBuf> {
    let path = default_trusted_workspaces_path();
    ensure!(
        !path.as_os_str().is_empty(),
        "cannot determine the trust store location; set QB_TRUSTED_WORKSPACES"
    );
    let path = std::path::absolute(path)?;
    for candidate in [&path, &lock_path(&path)] {
        let parent = candidate
            .parent()
            .context("trust store needs a parent directory")?;
        let filename = candidate
            .file_name()
            .context("trust store needs a filename")?;
        let location = resolve_store_location(parent)?.join(filename);
        let target = resolve_store_location(candidate)?;
        ensure!(
            !location.starts_with(workspace) && !target.starts_with(workspace),
            "trust store and its lock must be outside the workspace: {}",
            candidate.display(),
        );
    }
    Ok(path)
}

fn resolve_store_location(path: &Path) -> Result<PathBuf> {
    let mut ancestor = path;
    loop {
        match ancestor.canonicalize() {
            Ok(canonical) => {
                return normalize_absolute_path(&canonical.join(path.strip_prefix(ancestor)?));
            }
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && fs::symlink_metadata(ancestor).is_err() =>
            {
                ancestor = ancestor
                    .parent()
                    .context("trust store has no accessible parent directory")?;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot resolve {}", path.display()));
            }
        }
    }
}

pub fn valid_sha256(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn registry_digest(workspace: &Path, global_registry: &Path) -> Result<Option<String>> {
    let path = workspace.join("registry.toml");
    if same_registry_path(&path, global_registry) {
        return Ok(None);
    }
    Ok(Registry::read_bytes(&path)?.as_deref().map(sha256_hex))
}

pub fn workspace_status(
    workspace: &Path,
    global_registry: &Path,
) -> Result<(PathBuf, WorkspaceTrustInfo)> {
    let canonical = canonical_workspace_path(workspace)?;
    let path = canonical.join("registry.toml");
    let local = if same_registry_path(&path, global_registry) {
        None
    } else {
        Registry::load_local(&canonical, &path)?
    };
    let info = workspace_trust_info(&canonical, local.as_ref())?;
    require_same_workspace(workspace, &canonical)?;
    Ok((canonical, info))
}

pub(crate) fn workspace_trust_info(
    workspace: &Path,
    local: Option<&(Registry, Vec<u8>)>,
) -> Result<WorkspaceTrustInfo> {
    let registry_sha256 = local.map(|(_, raw)| sha256_hex(raw));
    let store = TrustStore::read(&store_path(workspace)?)?;
    let reason = match store.workspaces.get(workspace) {
        None => Some(WorkspaceTrustReason::NeverTrusted),
        Some(record) if record.registry_sha256 != registry_sha256 => {
            Some(WorkspaceTrustReason::RegistryChanged)
        }
        Some(_) => None,
    };
    let custom_adapters = local
        .into_iter()
        .flat_map(|(registry, _)| &registry.sources)
        .filter(|(_, entry)| entry.adapter != "standard")
        .map(|(id, entry)| custom_adapter_command(id, entry))
        .collect();
    Ok(WorkspaceTrustInfo {
        trusted: reason.is_none(),
        has_local_registry: local.is_some(),
        registry_sha256,
        reason,
        custom_adapters,
    })
}

fn custom_adapter_command(id: &str, entry: &SourceEntry) -> CustomAdapterCommand {
    let executable = entry.cargo_adapter_executable().ok().flatten();
    let adapter_path =
        executable.map_or_else(|| entry.adapter.clone(), |path| path.display().to_string());
    let (redacted, keys) = redact_source_entry(entry);
    let mut args = entry.clone();
    if !keys.is_empty() {
        for (key, value) in &mut args.adapter_args {
            if let Some(safe) = redacted
                .get(key)
                .filter(|safe| serde_json::to_value(&*value).as_ref().ok() != Some(*safe))
            {
                *value = serde_json::from_value(safe.clone())
                    .unwrap_or_else(|_| toml::Value::String("<redacted>".into()));
            }
        }
    }
    let mut argv = vec![
        adapter_path.clone(),
        "serve".into(),
        "--path".into(),
        entry.path.clone(),
    ];
    for (key, value) in args.process_args() {
        argv.extend([format!("--{key}"), value]);
    }
    CustomAdapterCommand {
        source_id: id.into(),
        adapter_path,
        argv,
        data_path: entry.path.clone(),
    }
}

/// Record the digest the user already reviewed. Hash again with the write lock held.
pub fn trust_workspace(
    workspace: &Path,
    global_registry: &Path,
    expected: Option<&str>,
) -> Result<()> {
    write_trust(workspace, global_registry, expected, false).map(|_| ())
}

/// A newly initialized workspace is eligible only when no registry file is present.
pub fn trust_new_workspace(workspace: &Path, global_registry: &Path) -> Result<()> {
    write_trust(workspace, global_registry, None, true).map(|_| ())
}

fn registry_absent(workspace: &Path) -> Result<bool> {
    let path = workspace.join("registry.toml");
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

fn write_trust(
    workspace: &Path,
    global_registry: &Path,
    expected: Option<&str>,
    new_only: bool,
) -> Result<bool> {
    let canonical = canonical_workspace_path(workspace)?;
    if new_only && !registry_absent(&canonical)? {
        return Ok(false);
    }
    let path = store_path(&canonical)?;
    let _lock = lock_workspace_store(workspace, &canonical, &path)?;
    if new_only && !registry_absent(&canonical)? {
        return Ok(false);
    }
    let digest = registry_digest(&canonical, global_registry)?;
    ensure!(
        digest.as_deref() == expected,
        "registry.toml changed: expected SHA-256 {}, found {}; review the commands again",
        expected.unwrap_or("none"),
        digest.as_deref().unwrap_or("none")
    );
    let mut store = TrustStore::read(&path)?;
    store.workspaces.insert(
        canonical,
        TrustRecord {
            registry_sha256: digest,
            trusted_at: chrono::Utc::now().to_rfc3339(),
        },
    );
    store.write(&path)?;
    Ok(true)
}

pub fn untrust_workspace(workspace: &Path) -> Result<bool> {
    untrust_workspace_with_path(workspace).map(|(_, revoked)| revoked)
}

/// Revoke trust and return the canonical workspace to use for daemon notification.
pub fn untrust_workspace_with_path(workspace: &Path) -> Result<(PathBuf, bool)> {
    let canonical = canonical_workspace_path(workspace)?;
    let path = store_path(&canonical)?;
    if !TrustStore::read(&path)?.workspaces.contains_key(&canonical) {
        return Ok((canonical, false));
    }
    let _lock = lock_workspace_store(workspace, &canonical, &path)?;
    let mut store = TrustStore::read(&path)?;
    if store.workspaces.remove(&canonical).is_none() {
        return Ok((canonical, false));
    }
    store.write(&path)?;
    Ok((canonical, true))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::mpsc;

    #[test]
    fn workspace_trust_rechecks_noncanonical_path_under_lock() {
        const FIXTURE: &str = "QB_TRUST_PATH_TEST_ROOT";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let root = PathBuf::from(root);
            let workspace = root.join("workspace");
            let replacement = root.join("replacement");
            let alias = root.join("alias");
            let global = root.join("global.toml");
            let store = root.join("trusted-workspaces.json");
            fs::create_dir(&workspace).unwrap();
            fs::create_dir(&replacement).unwrap();
            symlink(&workspace, &alias).unwrap();
            let input = alias.join(".");
            assert_ne!(
                input.as_os_str(),
                workspace.canonicalize().unwrap().as_os_str()
            );
            let (canonical, status) = workspace_status(&input, &global).unwrap();
            assert_eq!(canonical, workspace.canonicalize().unwrap());
            assert!(!status.trusted);
            assert!(!untrust_workspace(&input).unwrap());
            assert!(!store.exists() && !lock_path(&store).exists());

            trust_workspace(&input, &global, None).unwrap();
            assert!(workspace_status(&input, &global).unwrap().1.trusted);
            assert!(untrust_workspace(&input).unwrap());
            assert!(!workspace_status(&input, &global).unwrap().1.trusted);
            trust_new_workspace(&input, &global).unwrap();
            assert!(workspace_status(&input, &global).unwrap().1.trusted);

            let before = fs::read(&store).unwrap();
            let held = lock_store(&store).unwrap();
            std::thread::scope(|scope| {
                let (ready, wait) = mpsc::sync_channel(0);
                let requested = &input;
                let store_path = &store;
                let pending = scope.spawn(move || {
                    let canonical = canonical_workspace_path(requested).unwrap();
                    ready.send(()).unwrap();
                    lock_workspace_store(requested, &canonical, store_path)
                });
                wait.recv().unwrap();
                let next = root.join("next-alias");
                symlink(&replacement, &next).unwrap();
                fs::rename(next, &alias).unwrap();
                drop(held);
                let error = pending.join().unwrap().unwrap_err();
                assert!(
                    error.to_string().contains("workspace path changed"),
                    "{error}"
                );
            });
            assert_eq!(fs::read(&store).unwrap(), before);
            assert!(workspace_status(&workspace, &global).unwrap().1.trusted);
            assert!(!workspace_status(&input, &global).unwrap().1.trusted);
            return;
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("qb-trust-path-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "trust::tests::workspace_trust_rechecks_noncanonical_path_under_lock",
                "--nocapture",
            ])
            .env(FIXTURE, &root)
            .env(
                "QB_TRUSTED_WORKSPACES",
                root.join("trusted-workspaces.json"),
            )
            .status()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(status.success());
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ExecutionOrigin {
    Global,
    Local { shadowed: bool },
    Frozen,
    ProposedGlobal,
}

pub(crate) fn ensure_adapter_execution_allowed(
    id: &str,
    entry: &SourceEntry,
    origin: ExecutionOrigin,
    trusted: bool,
) -> Result<()> {
    if trusted || entry.adapter == "standard" || matches!(origin, ExecutionOrigin::Global) {
        return Ok(());
    }
    let shadow = if matches!(origin, ExecutionOrigin::Local { shadowed: true }) {
        "本地 registry.toml 覆盖了全局同名源。"
    } else {
        ""
    };
    let resolution = entry
        .cargo_adapter_executable()
        .err()
        .map(|error| format!(" {error:#}."))
        .unwrap_or_default();
    bail!(SourceDisabledError {
        source_id: id.into(),
        status: SourceStatus::Unavailable,
        detail: format!("source '{id}': workspace is untrusted; review and run qb workspace trust. {shadow}{resolution}").trim_end().into(),
    })
}
