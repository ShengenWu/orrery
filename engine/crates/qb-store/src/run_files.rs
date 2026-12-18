use crate::{columnar, validate_run_id};
use anyhow::{Context, Result, ensure};
use qb_schema::{EquityPoint, TradeRecord};
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const ORPHAN_DIR: &str = ".orphaned";
pub(crate) const EVIDENCE: &str = "evidence.json";

pub(crate) fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("inspect {}", path.display())),
    }
}

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?
        .sync_all()
        .with_context(|| format!("sync {}", path.display()))
}

pub(crate) fn create_root(state_dir: &Path) -> Result<PathBuf> {
    let root = state_dir.join("runs");
    match metadata(&root)? {
        Some(info) => ensure!(info.is_dir(), "{} must be a directory", root.display()),
        None => {
            fs::create_dir(&root)?;
            sync_dir(state_dir)?;
        }
    }
    Ok(root)
}

pub(crate) fn open_column(dir: &Path, column: &str) -> Result<File> {
    ensure!(
        metadata(dir)?.is_some_and(|info| info.is_dir()),
        "missing or invalid run directory {}",
        dir.display(),
    );
    let path = dir.join(column);
    ensure!(
        metadata(&path)?.is_some_and(|info| info.is_file()),
        "missing or invalid run file {}",
        path.display(),
    );
    File::open(&path).with_context(|| format!("open {}", path.display()))
}

// Recognize only directories containing files this store writes. An interrupted
// write or removal may leave files absent. Unknown entries protect the whole directory.
fn owned_dir(path: &Path) -> Result<bool> {
    if !metadata(path)?.is_some_and(|info| info.is_dir()) {
        return Ok(false);
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || !matches!(
                entry.file_name().to_str(),
                Some(columnar::EQUITY | columnar::TRADES | EVIDENCE)
            )
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn remove_owned(path: &Path) -> Result<()> {
    if metadata(path)?.is_none() {
        return Ok(());
    }
    ensure!(
        owned_dir(path)?,
        "refusing to clean unrecognized directory {}",
        path.display()
    );
    for entry in fs::read_dir(path)? {
        fs::remove_file(entry?.path())?;
    }
    fs::remove_dir(path)?;
    sync_dir(path.parent().unwrap())
}

fn quarantine_orphan(root: &Path, run_id: &str, path: &Path) -> Result<()> {
    let quarantine = root.join(ORPHAN_DIR);
    match metadata(&quarantine)? {
        Some(info) => ensure!(
            info.is_dir(),
            "{} must be a directory",
            quarantine.display()
        ),
        None => {
            fs::create_dir(&quarantine)?;
            sync_dir(root)?;
        }
    }
    let dest = quarantine.join(format!("{run_id}-{}", Uuid::new_v4().simple()));
    fs::rename(path, &dest)?;
    sync_dir(&quarantine)?;
    sync_dir(root)?;
    tracing::warn!(run_id, from = %path.display(), to = %dest.display(), "quarantined orphan run directory");
    Ok(())
}

pub(crate) struct Publication<'a> {
    root: &'a Path,
    pub(crate) generation: String,
    pub(crate) current: PathBuf,
    staged: PathBuf,
    old: PathBuf,
    parked: bool,
    promoted: bool,
}

impl<'a> Publication<'a> {
    pub(crate) fn stage(
        root: &'a Path,
        run_id: &str,
        equity: &[EquityPoint],
        trades: &[TradeRecord],
    ) -> Result<Self> {
        Self::stage_with_evidence(root, run_id, equity, trades, None)
    }

    pub(crate) fn stage_with_evidence(
        root: &'a Path,
        run_id: &str,
        equity: &[EquityPoint],
        trades: &[TradeRecord],
        evidence: Option<&[u8]>,
    ) -> Result<Self> {
        validate_run_id(run_id)?;
        let generation = Uuid::new_v4().simple().to_string();
        let publication = Self {
            root,
            current: root.join(run_id),
            staged: root.join(format!("{run_id}.tmp-{generation}")),
            old: root.join(format!("{run_id}.old-{generation}")),
            parked: false,
            promoted: false,
            generation,
        };
        fs::create_dir(&publication.staged)?;
        let result = columnar::write(&publication.staged, &publication.generation, equity, trades)
            .and_then(|()| {
                if let Some(bytes) = evidence {
                    let mut file = File::create_new(publication.staged.join(EVIDENCE))?;
                    file.write_all(bytes)?;
                    file.sync_all()?;
                }
                Ok(())
            })
            .and_then(|()| sync_dir(&publication.staged))
            .and_then(|()| sync_dir(root));
        if let Err(error) = result {
            if let Err(cleanup) = remove_owned(&publication.staged) {
                tracing::warn!(path = %publication.staged.display(), %cleanup, "run staging cleanup failed");
            }
            return Err(error);
        }
        Ok(publication)
    }

    pub(crate) fn publish(&mut self, after_park: impl FnOnce() -> Result<()>) -> Result<()> {
        if metadata(&self.current)?.is_some() {
            ensure!(
                owned_dir(&self.current)?,
                "refusing to replace unrecognized run directory {}",
                self.current.display(),
            );
            fs::rename(&self.current, &self.old)?;
            self.parked = true;
            sync_dir(self.root)?;
        }
        after_park()?;
        fs::rename(&self.staged, &self.current)?;
        self.promoted = true;
        sync_dir(self.root)
    }

    pub(crate) fn rollback(&self) -> Result<()> {
        if self.promoted {
            fs::rename(&self.current, &self.staged)?;
            sync_dir(self.root)?;
        }
        if self.parked {
            fs::rename(&self.old, &self.current)?;
            sync_dir(self.root)?;
        }
        remove_owned(&self.staged)
    }

    pub(crate) fn finish(&self) {
        if self.parked
            && let Err(error) = remove_owned(&self.old)
        {
            tracing::warn!(path = %self.old.display(), %error, "old run cleanup failed");
        }
    }
}

#[derive(PartialEq, Eq)]
enum Directory {
    Current,
    Old,
    Staged,
}

fn classify(name: &str) -> Option<(&str, Directory)> {
    if validate_run_id(name).is_ok() {
        return Some((name, Directory::Current));
    }
    let (run_id, suffix) = name.split_once('.')?;
    validate_run_id(run_id).ok()?;
    let (kind, token) = suffix.split_once('-')?;
    if token.len() != 32 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match kind {
        "old" => Some((run_id, Directory::Old)),
        "tmp" => Some((run_id, Directory::Staged)),
        _ => None,
    }
}

fn valid_generation(path: &Path, run_id: &str) -> Result<Option<String>> {
    let (_, equity_generation) = columnar::read_equity(open_column(path, columnar::EQUITY)?)?;
    let (_, trades_generation) =
        columnar::read_trades(open_column(path, columnar::TRADES)?, run_id)?;
    ensure!(
        equity_generation == trades_generation,
        "mixed Parquet run generations"
    );
    Ok(equity_generation)
}

fn recover_old(
    root: &Path,
    run_id: &str,
    parquet: bool,
    generation: Option<&str>,
    old: &[PathBuf],
) -> Result<()> {
    validate_run_id(run_id)?;
    let current = root.join(run_id);
    let current_generation = valid_generation(&current, run_id);
    if current_generation
        .as_ref()
        .is_ok_and(|value| !parquet || value.as_deref() == generation)
    {
        return Ok(());
    }
    let valid: Vec<_> = old
        .iter()
        .filter_map(|path| {
            valid_generation(path, run_id)
                .ok()
                .map(|generation| (path, generation))
        })
        .collect();
    let expected = valid
        .iter()
        .find(|(_, value)| parquet && generation.is_some() && value.as_deref() == generation);
    let restore = expected.or_else(|| match valid.as_slice() {
        [only] if !parquet || current_generation.is_err() => Some(only),
        _ => None,
    });
    if let Some((path, _)) = restore {
        remove_owned(&current)?;
        fs::rename(path, &current)?;
        sync_dir(root)?;
        tracing::info!(run_id, from = %path.display(), "restored old run directory");
    } else {
        ensure!(
            !parquet && valid.is_empty(),
            "cannot identify a safe recovery copy for run {run_id}"
        );
    }
    Ok(())
}

pub(crate) fn recover(conn: &Connection, root: &Path) -> Result<()> {
    let runs: HashMap<String, (String, Option<String>)> = conn
        .prepare("SELECT run_id, storage, publication FROM runs")?
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    let mut old = BTreeMap::<String, Vec<PathBuf>>::new();
    let mut cleanup = Vec::new();
    let mut orphans = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((run_id, kind)) = name.to_str().and_then(classify) else {
            continue;
        };
        let path = entry.path();
        if !owned_dir(&path)? {
            continue;
        }
        match (kind, runs.contains_key(run_id)) {
            (Directory::Old, true) => old.entry(run_id.into()).or_default().push(path),
            (Directory::Current, true) => {}
            (Directory::Current, false) => {
                if valid_generation(&path, run_id).is_ok() {
                    orphans.push((run_id.to_owned(), path));
                }
            }
            _ => cleanup.push(path),
        }
    }
    for (run_id, paths) in old {
        let (storage, generation) = &runs[&run_id];
        recover_old(
            root,
            &run_id,
            storage == "parquet",
            generation.as_deref(),
            &paths,
        )?;
        cleanup.extend(paths);
    }
    for (run_id, path) in orphans {
        quarantine_orphan(root, &run_id, &path)?;
    }
    for path in cleanup {
        remove_owned(&path)?;
    }
    Ok(())
}
