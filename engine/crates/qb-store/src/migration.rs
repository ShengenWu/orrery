use crate::columnar;
use crate::run_files::{self, Publication, metadata, sync_dir};
use crate::{BUSY_TIMEOUT, validate_run_id};
use anyhow::{Context, Result, bail, ensure};
use qb_schema::{EquityPoint, TradeRecord};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::process::Command;
use uuid::Uuid;

const VERSION: i64 = 1;
const SQLITE_FILES: [&str; 3] = ["state.sqlite", "state.sqlite-wal", "state.sqlite-shm"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Prepared,
    BackupIntent,
    BackupWritten,
    BackupVerified,
    Staged,
    Parked,
    Published,
    Verified,
    Marked,
    Deleted,
    Vacuumed,
    Versioned,
}

pub(crate) struct Hooks {
    pub(crate) space: fn(&Path) -> Result<u64>,
    pub(crate) checkpoint: fn(Step) -> Result<()>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            space: available_space,
            checkpoint: |_| Ok(()),
        }
    }
}

fn available_space(path: &Path) -> Result<u64> {
    let output = Command::new("df")
        .arg("-Pk")
        .arg(path.canonicalize()?)
        .output()?;
    ensure!(
        output.status.success(),
        "df -Pk failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr).trim(),
    );
    let stdout = String::from_utf8(output.stdout)?;
    let kib: u64 = stdout
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().nth(3))
        .context("cannot read available blocks from df -Pk")?
        .parse()?;
    Ok(kib.saturating_mul(1024))
}

fn verify_space(state: &Path, space: fn(&Path) -> Result<u64>) -> Result<()> {
    let mut bytes = 0_u64;
    for name in SQLITE_FILES {
        if let Some(info) = metadata(&state.join(name))? {
            ensure!(
                info.is_file(),
                "invalid SQLite file {}",
                state.join(name).display()
            );
            bytes = bytes.saturating_add(info.len());
        }
    }
    let required = bytes.saturating_mul(3);
    let available = space(state)?;
    ensure!(
        available >= required,
        "insufficient disk space for SQLite migration in {}: {available} bytes available, {required} bytes required",
        state.display(),
    );
    Ok(())
}

#[derive(Debug)]
struct Backup {
    name: String,
    verified: bool,
}

fn backup_record(conn: &Connection) -> Result<Option<Backup>> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='run_migration_v1')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT backup_name, verified FROM run_migration_v1 WHERE id = 1",
            [],
            |row| {
                Ok(Backup {
                    name: row.get(0)?,
                    verified: row.get(1)?,
                })
            },
        )
        .optional()?)
}

fn verify_backup(state: &Path, name: &str) -> Result<()> {
    ensure!(
        name.starts_with("state.sqlite.bak.") && !name.contains(['/', '\\']),
        "invalid SQLite migration backup name {name:?}",
    );
    let path = state.join(name);
    ensure!(
        metadata(&path)?.is_some_and(|info| info.is_file()),
        "invalid SQLite migration backup {}",
        path.display(),
    );
    let backup = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    backup.busy_timeout(BUSY_TIMEOUT)?;
    let check: String = backup.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(
        check == "ok",
        "backup quick_check failed for {}: {check}",
        path.display()
    );
    // VACUUM INTO copies the pending record along with the legacy rows and WAL.
    // This links the backup to this migration even if it crashed before verification.
    ensure!(
        backup_record(&backup)?.is_some_and(|record| record.name == name && !record.verified),
        "backup {} does not match this migration",
        path.display(),
    );
    File::open(&path)?.sync_all()?;
    sync_dir(state)?;
    Ok(())
}

fn durable_backup(
    conn: &Connection,
    state: &Path,
    record: Option<Backup>,
    hooks: &Hooks,
) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS run_migration_v1 (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            backup_name TEXT NOT NULL,
            verified INTEGER NOT NULL
        )",
    )?;
    if let Some(existing) = record {
        match verify_backup(state, &existing.name) {
            Ok(()) => {
                conn.execute("UPDATE run_migration_v1 SET verified = 1 WHERE id = 1", [])?;
                tracing::info!(path = %state.join(&existing.name).display(), "using verified SQLite migration backup");
                return Ok(());
            }
            Err(error) if existing.verified => return Err(error),
            Err(error) => {
                tracing::info!(path = %state.join(&existing.name).display(), %error, "pending backup is incomplete");
            }
        }
    }
    let name = format!(
        "state.sqlite.bak.{}.{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%S"),
        Uuid::new_v4().simple(),
    );
    conn.execute(
        "INSERT OR REPLACE INTO run_migration_v1 (id, backup_name, verified) VALUES (1, ?1, 0)",
        [&name],
    )?;
    (hooks.checkpoint)(Step::BackupIntent)?;
    let path = state.join(&name);
    ensure!(
        metadata(&path)?.is_none(),
        "SQLite backup path already exists: {}",
        path.display()
    );
    conn.execute(
        "VACUUM INTO ?1",
        [path.to_str().context("SQLite backup path is not UTF-8")?],
    )?;
    (hooks.checkpoint)(Step::BackupWritten)?;
    verify_backup(state, &name)?;
    conn.execute("UPDATE run_migration_v1 SET verified = 1 WHERE id = 1", [])?;
    tracing::info!(path = %path.display(), "created and verified SQLite migration backup");
    (hooks.checkpoint)(Step::BackupVerified)
}

fn column_exists(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('runs') WHERE name=?1)",
        [name],
        |row| row.get(0),
    )?)
}

pub(crate) fn open(
    conn: &mut Connection,
    state: &Path,
    hooks: &Hooks,
) -> Result<std::path::PathBuf> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let storage = column_exists(conn, "storage")?;
    let publication = column_exists(conn, "publication")?;
    let backup = if version < VERSION {
        backup_record(conn)?
    } else {
        None
    };
    let needs_migration = if version < VERSION {
        let run_sql = if storage {
            "SELECT EXISTS(SELECT 1 FROM runs WHERE storage != 'parquet')"
        } else {
            "SELECT EXISTS(SELECT 1 FROM runs)"
        };
        let legacy_runs: bool = conn.query_row(run_sql, [], |row| row.get(0))?;
        let legacy_data: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM run_curves) OR EXISTS(SELECT 1 FROM run_trades)",
            [],
            |row| row.get(0),
        )?;
        backup.is_some() || legacy_runs || legacy_data
    } else {
        false
    };
    if needs_migration {
        verify_space(state, hooks.space)?;
    }
    if !storage {
        conn.execute_batch("ALTER TABLE runs ADD COLUMN storage TEXT NOT NULL DEFAULT 'sqlite'")?;
    }
    if !publication {
        conn.execute_batch("ALTER TABLE runs ADD COLUMN publication TEXT")?;
    }

    let root = run_files::create_root(state)?;
    if version >= VERSION {
        run_files::recover(conn, &root)?;
        return Ok(root);
    }

    if needs_migration {
        let ids: Vec<String> = conn
            .prepare("SELECT run_id FROM runs WHERE storage = 'sqlite' ORDER BY run_id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &ids {
            validate_run_id(id)?;
        }
        let unknown_storage: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE storage NOT IN ('sqlite', 'parquet'))",
            [],
            |row| row.get(0),
        )?;
        ensure!(!unknown_storage, "unrecognized storage format in runs");
        (hooks.checkpoint)(Step::Prepared)?;
        // Keep this backup permanently. Rollback restores the backup file, since the
        // legacy tables in the migrated database are retained empty for one version.
        durable_backup(conn, state, backup, hooks)?;
        run_files::recover(conn, &root)?;
        for id in ids {
            migrate_run(conn, &root, &id, hooks).with_context(|| format!("migrate run {id}"))?;
        }
        delete_legacy_rows(conn)?;
        (hooks.checkpoint)(Step::Deleted)?;
        conn.execute_batch("VACUUM")?;
        (hooks.checkpoint)(Step::Vacuumed)?;
    }
    conn.pragma_update(None, "user_version", VERSION)?;
    (hooks.checkpoint)(Step::Versioned)?;
    run_files::recover(conn, &root)?;
    Ok(root)
}

pub(crate) fn legacy_equity(conn: &Connection, run_id: &str) -> Result<Vec<EquityPoint>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT equity_json FROM run_curves WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default())
}

pub(crate) fn legacy_trades(conn: &Connection, run_id: &str) -> Result<Vec<TradeRecord>> {
    let mut stmt =
        conn.prepare("SELECT trade_json FROM run_trades WHERE run_id = ?1 ORDER BY date, id")?;
    let mut rows = stmt.query([run_id])?;
    let mut trades = Vec::new();
    while let Some(row) = rows.next()? {
        trades.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
    }
    Ok(trades)
}

fn checksum<T: Serialize>(rows: &[T]) -> Result<u64> {
    let mut digest = DefaultHasher::new();
    serde_json::to_vec(rows)?.hash(&mut digest);
    Ok(digest.finish())
}

fn verify_rows<T: Serialize>(expected: &[T], actual: &[T], label: &str) -> Result<()> {
    // Serialize the decoded rows, preserving f64 values and the sign of zero.
    if expected.len() != actual.len() || checksum(expected)? != checksum(actual)? {
        bail!(
            "{label} Parquet verification failed (legacy: {} rows, Parquet: {} rows)",
            expected.len(),
            actual.len()
        );
    }
    Ok(())
}

fn migrate_run(conn: &mut Connection, root: &Path, id: &str, hooks: &Hooks) -> Result<()> {
    let equity = legacy_equity(conn, id)?;
    let mut trades = legacy_trades(conn, id)?;
    let mut run = Publication::stage(root, id, &equity, &trades)?;
    (hooks.checkpoint)(Step::Staged)?;
    run.publish(|| (hooks.checkpoint)(Step::Parked))?;
    (hooks.checkpoint)(Step::Published)?;

    let (saved_equity, _) =
        columnar::read_equity(run_files::open_column(&run.current, columnar::EQUITY)?)?;
    let (mut saved_trades, _) =
        columnar::read_trades(run_files::open_column(&run.current, columnar::TRADES)?, id)?;
    let by_date_id =
        |lhs: &TradeRecord, rhs: &TradeRecord| (&lhs.date, &lhs.id).cmp(&(&rhs.date, &rhs.id));
    trades.sort_unstable_by(by_date_id);
    saved_trades.sort_unstable_by(by_date_id);
    verify_rows(&equity, &saved_equity, "equity")?;
    verify_rows(&trades, &saved_trades, "trades")?;
    (hooks.checkpoint)(Step::Verified)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(
        tx.execute("UPDATE runs SET storage = 'parquet', publication = ?2 WHERE run_id = ?1 AND storage = 'sqlite'", [id, &run.generation])? == 1,
        "run storage changed during migration",
    );
    tx.commit()?;
    (hooks.checkpoint)(Step::Marked)?;
    run.finish();
    Ok(())
}

fn delete_legacy_rows(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs WHERE storage != 'parquet')",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        !pending,
        "cannot clean SQLite while runs still need migration"
    );
    tx.execute_batch(
        "DELETE FROM run_curves WHERE run_id IN (SELECT run_id FROM runs WHERE storage = 'parquet');
         DELETE FROM run_trades WHERE run_id IN (SELECT run_id FROM runs WHERE storage = 'parquet');",
    )?;
    tx.commit()?;
    Ok(())
}
