mod columnar;
mod labels;
mod migration;
mod research;
mod run_files;

pub use research::{OosAccessKind, OosBudgetExceeded};

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use qb_schema::{
    BacktestRunSummary, ChartAnnotation, EquityPoint, FactorSource, FactorSpec, RunSymbolSummary,
    TradeRecord, Verdict, sha256_hex,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, RwLock};
use std::time::Duration;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const READ_CONNECTIONS: usize = 4;

/// Write equity.parquet and trades.parquet to the caller's directory.
/// This leaves SQLite, the runs table and the run publication protocol untouched.
pub fn write_run_columns(dir: &Path, equity: &[EquityPoint], trades: &[TradeRecord]) -> Result<()> {
    columnar::write(dir, "standalone", equity, trades)
}

#[cfg(test)]
#[test]
fn standalone_run_columns_round_trip_through_existing_readers() {
    let dir = std::env::temp_dir().join(format!("qb-standalone-columns-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let date = "2024-01-02".to_owned();
    let equity = [EquityPoint {
        date: date.clone(),
        equity: 1.25,
        drawdown: 0.0,
        benchmark_equity: 1.0,
        benchmark_drawdown: 0.0,
        daily_return: 0.25,
        gross_exposure: 0.8,
        cash: Some(0.2),
        margin_used: Some(0.75),
        net_exposure: Some(0.8),
    }];
    let trades = [TradeRecord {
        segment: None,
        id: "trade-1".into(),
        run_id: "failed-1".into(),
        date,
        symbol: "US:A".into(),
        side: qb_schema::TradeSide::Buy,
        price: 100.0,
        weight_before: 0.0,
        weight_after: 0.8,
        weight_delta: 0.8,
        realized_pnl_pct: None,
        holding_days: None,
        reason: "subprocess".into(),
        quantity: Some(2.0),
        partial: Some(true),
    }];
    write_run_columns(&dir, &equity, &trades).unwrap();
    let (read_equity, _) = columnar::read_equity(File::open(dir.join(columnar::EQUITY)).unwrap()).unwrap();
    let (read_trades, _) = columnar::read_trades(File::open(dir.join(columnar::TRADES)).unwrap(), "failed-1").unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(serde_json::to_value(read_equity).unwrap(), serde_json::to_value(equity).unwrap());
    assert_eq!(serde_json::to_value(read_trades).unwrap(), serde_json::to_value(trades).unwrap());
}

pub struct Store {
    writer: Mutex<Connection>,
    readers: ReadPool,
    runs: PathBuf,
    // Protects the rename pair and the corresponding SQLite update. Readers
    // take it only to look up the row and open the immutable file.
    publication: RwLock<()>,
    _lock: WorkspaceLock,
}

// Dropped after the SQLite connections. Explicit unlock also releases the lock
// if a duplicate descriptor is temporarily alive in a child between fork and exec.
struct WorkspaceLock(File);

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "could not unlock state file");
        }
    }
}

struct ReadPool {
    idle: Mutex<Vec<Connection>>,
    available: Condvar,
}

impl ReadPool {
    fn open(db_path: &Path) -> Result<Self> {
        let mut idle = Vec::with_capacity(READ_CONNECTIONS);
        for _ in 0..READ_CONNECTIONS {
            let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(BUSY_TIMEOUT)?;
            idle.push(conn);
        }
        Ok(Self {
            idle: Mutex::new(idle),
            available: Condvar::new(),
        })
    }

    fn borrow(&self) -> ReadConnection<'_> {
        let idle = self.idle.lock().unwrap();
        let mut idle = self
            .available
            .wait_while(idle, |idle| idle.is_empty())
            .unwrap();
        ReadConnection {
            pool: self,
            conn: idle.pop(),
        }
    }
}

struct ReadConnection<'a> {
    pool: &'a ReadPool,
    conn: Option<Connection>,
}

impl Deref for ReadConnection<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().unwrap()
    }
}

impl Drop for ReadConnection<'_> {
    fn drop(&mut self) {
        self.pool
            .idle
            .lock()
            .unwrap()
            .push(self.conn.take().unwrap());
        self.pool.available.notify_one();
    }
}

#[derive(Debug)]
pub struct InvalidRunId(String);

impl fmt::Display for InvalidRunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid run_id {:?}: expected 1–128 ASCII letters, digits, underscores or hyphens",
            self.0
        )
    }
}

impl std::error::Error for InvalidRunId {}

#[derive(Debug)]
pub struct InvalidRunEvidence;

impl fmt::Display for InvalidRunEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("证据文件校验失败")
    }
}

impl std::error::Error for InvalidRunEvidence {}

fn validate_run_id(id: &str) -> Result<()> {
    if !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        Ok(())
    } else {
        Err(InvalidRunId(id.to_owned()).into())
    }
}

fn descending_pnl(a: Option<f64>, b: Option<f64>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => b.total_cmp(&a),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[derive(Serialize)]
struct StoredRun<'a> {
    #[serde(flatten)]
    summary: &'a BacktestRunSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    replay_inputs: Option<&'a Value>,
}

fn summary_json(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT summary_json FROM runs WHERE run_id = ?1",
        [run_id],
        |row| row.get(0),
    ).optional()?)
}

fn run_json(conn: &Connection, run_id: &str) -> Result<Option<BacktestRunSummary>> {
    Ok(summary_json(conn, run_id)?.map(|json| serde_json::from_str(&json)).transpose()?)
}

impl Store {
    /// Resolve a lightweight factor evaluation key to its full scope.
    pub fn factor_eval_light_scope(&self, light_key: &str) -> Result<Option<String>> {
        Ok(self.readers.borrow().query_row(
            "SELECT scope_key FROM factor_eval_light WHERE light_key = ?1",
            [light_key],
            |row| row.get(0),
        ).optional()?)
    }

    /// Publish the full scope after an evaluation was saved or restored.
    pub fn save_factor_eval_light(&self, light_key: &str, scope_key: &str) -> Result<()> {
        self.writer.lock().unwrap().execute(
            "INSERT INTO factor_eval_light (light_key, scope_key, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(light_key) DO UPDATE SET scope_key = excluded.scope_key, created_at = excluded.created_at",
            params![light_key, scope_key, chrono::Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Invalidate lightweight lookups when the underlying read cache is cleared.
    pub fn clear_factor_eval_light(&self) -> Result<()> {
        self.writer.lock().unwrap().execute("DELETE FROM factor_eval_light", [])?;
        Ok(())
    }

    pub fn open(state_dir: &Path) -> Result<Self> {
        Self::open_with(state_dir, &migration::Hooks::default())
    }

    fn open_with(state_dir: &Path, hooks: &migration::Hooks) -> Result<Self> {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("failed to create state dir {}", state_dir.display()))?;
        let lock_path = state_dir.join("state.lock");
        ensure!(
            !run_files::metadata(&lock_path)?.is_some_and(|info| !info.is_file()),
            "{} must be a regular file",
            lock_path.display(),
        );
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open {}", lock_path.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => bail!(
                "workspace {} is in use by another Orrery process; stop `qb serve` first or use HTTP/MCP",
                state_dir.display(),
            ),
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock {}", lock_path.display()));
            }
        }
        let lock = WorkspaceLock(lock);
        let db_path = state_dir.join("state.sqlite");
        let mut conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open sqlite db {}", db_path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = FULL;
            CREATE TABLE IF NOT EXISTS factors (
                id TEXT PRIMARY KEY,
                spec_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS runs (
                run_id TEXT PRIMARY KEY,
                strategy_id TEXT NOT NULL,
                parent_run_id TEXT,
                created_at TEXT NOT NULL,
                summary_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS run_curves (
                run_id TEXT PRIMARY KEY,
                equity_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS run_trades (
                id TEXT NOT NULL,
                run_id TEXT NOT NULL,
                date TEXT NOT NULL,
                symbol TEXT NOT NULL,
                pnl_pct REAL,
                trade_json TEXT NOT NULL,
                PRIMARY KEY (run_id, id)
            );
            CREATE INDEX IF NOT EXISTS idx_trades_run_sym ON run_trades(run_id, symbol);
            CREATE TABLE IF NOT EXISTS annotations (
                id TEXT PRIMARY KEY,
                run_id TEXT,
                symbol TEXT NOT NULL,
                time TEXT NOT NULL,
                annotation_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS oos_access (
                dataset_id TEXT NOT NULL,
                oos_start TEXT NOT NULL,
                oos_end TEXT NOT NULL,
                access_count INTEGER NOT NULL,
                PRIMARY KEY (dataset_id, oos_start, oos_end)
            );
            -- Snooping counter keyed by what a run actually binds (docs/06 §3.6).
            CREATE TABLE IF NOT EXISTS oos_access_v2 (
                universe_id TEXT NOT NULL,
                source_id TEXT NOT NULL,
                oos_start TEXT NOT NULL,
                oos_end TEXT NOT NULL,
                access_count INTEGER NOT NULL,
                PRIMARY KEY (universe_id, source_id, oos_start, oos_end)
            );
            ",
        )?;
        let runs = migration::open(&mut conn, state_dir, hooks)?;
        research::migrate(&mut conn)?;
        labels::init(&conn)?;
        let store = Self {
            writer: Mutex::new(conn),
            readers: ReadPool::open(&db_path)?,
            runs,
            publication: RwLock::new(()),
            _lock: lock,
        };
        store.seed_default_factors()?;
        Ok(store)
    }

    fn seed_default_factors(&self) -> Result<()> {
        if !self.list_factors()?.is_empty() {
            return Ok(());
        }
        let defaults = vec![
            FactorSpec {
                id: "mom_20_vol_adj".into(),
                name: "20D Vol-Adjusted Momentum".into(),
                version: "1.0.0".into(),
                category: "momentum".into(),
                source: FactorSource::Dsl {
                    expression: "cs_zscore(ts_ret(close, 20) / (ts_std(ret, 20) + 0.0001))".into(),
                },
                tags: vec!["momentum".into(), "daily".into()],
                description: "20日收益率除以20日波动率后截面标准化".into(),
                created_by: "system:seed".into(),
                requires: Vec::new(),
                scope: None,
                coverage: None,
                parent_factor_id: None,
            },
            FactorSpec {
                id: "mom_60".into(),
                name: "60D Price Momentum".into(),
                version: "1.0.0".into(),
                category: "momentum".into(),
                source: FactorSource::Dsl {
                    expression: "cs_zscore(ts_ret(close, 60))".into(),
                },
                tags: vec!["momentum".into(), "medium".into()],
                description: "60日收益率截面标准化".into(),
                created_by: "system:seed".into(),
                requires: Vec::new(),
                scope: None,
                coverage: None,
                parent_factor_id: None,
            },
            FactorSpec {
                id: "donchian_80_pos".into(),
                name: "80D Donchian Channel Position".into(),
                version: "1.0.0".into(),
                category: "trend".into(),
                source: FactorSource::Dsl {
                    expression:
                        "(close - ts_min(low, 80)) / (ts_max(high, 80) - ts_min(low, 80) + 0.0001)"
                            .into(),
                },
                tags: vec!["trend".into(), "breakout".into()],
                description: "收盘价在80日唐奇安通道中的相对位置 [0, 1]".into(),
                created_by: "system:seed".into(),
                requires: Vec::new(),
                scope: None,
                coverage: None,
                parent_factor_id: None,
            },
            FactorSpec {
                id: "low_vol_20".into(),
                name: "20D Low Volatility".into(),
                version: "1.0.0".into(),
                category: "volatility".into(),
                source: FactorSource::Dsl {
                    expression: "cs_zscore(-ts_std(ret, 20))".into(),
                },
                tags: vec!["defensive".into(), "volatility".into()],
                description: "20日低波动因子（波动越低得分越高）".into(),
                created_by: "system:seed".into(),
                requires: Vec::new(),
                scope: None,
                coverage: None,
                parent_factor_id: None,
            },
        ];
        for f in defaults {
            self.upsert_factor(&f)?;
        }
        Ok(())
    }

    pub fn upsert_factor(&self, spec: &FactorSpec) -> Result<()> {
        let mut conn = self.writer.lock().unwrap();
        let json = serde_json::to_string(spec)?;
        let now = chrono::Utc::now().to_rfc3339();
        let tx = conn.transaction()?;
        research::validate_lineage(&tx, spec)?;
        tx.execute(
            "INSERT INTO factors (id, spec_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET spec_json=excluded.spec_json, updated_at=excluded.updated_at",
            params![spec.id, json, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_factor(&self, id: &str) -> Result<Option<FactorSpec>> {
        let conn = self.readers.borrow();
        let mut stmt = conn.prepare("SELECT spec_json FROM factors WHERE id = ?1")?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            let s: String = row.get(0)?;
            Ok(Some(serde_json::from_str(&s)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_factors(&self) -> Result<Vec<FactorSpec>> {
        let conn = self.readers.borrow();
        let mut stmt = conn.prepare("SELECT spec_json FROM factors ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn increment_oos_access(
        &self,
        universe_id: &str,
        source_id: &str,
        oos_start: &str,
        oos_end: &str,
    ) -> Result<u64> {
        let conn = self.writer.lock().unwrap();
        conn.execute(
            "INSERT INTO oos_access_v2 (universe_id, source_id, oos_start, oos_end, access_count)
             VALUES (?1, ?2, ?3, ?4, 1)
             ON CONFLICT(universe_id, source_id, oos_start, oos_end)
             DO UPDATE SET access_count = access_count + 1",
            params![universe_id, source_id, oos_start, oos_end],
        )?;
        let count: i64 = conn.query_row(
            "SELECT access_count FROM oos_access_v2 WHERE universe_id=?1 AND source_id=?2 AND oos_start=?3 AND oos_end=?4",
            params![universe_id, source_id, oos_start, oos_end],
            |r| r.get(0),
        )?;
        Ok(count as u64)
    }

    pub fn save_run(
        &self,
        summary: &BacktestRunSummary,
        equity: &[EquityPoint],
        trades: &[TradeRecord],
    ) -> Result<()> {
        self.save_run_with_oos_access(summary, equity, trades, None)
    }

    pub fn save_run_with_oos_access(
        &self,
        summary: &BacktestRunSummary,
        equity: &[EquityPoint],
        trades: &[TradeRecord],
        oos_access: Option<i64>,
    ) -> Result<()> {
        // Imports and callers that copy a summary publish a new generation without
        // evidence. An evidence digest from the input summary belongs to its old generation.
        let mut summary = summary.clone();
        summary.evidence_sha256 = None;
        summary.execution_assumptions = None;
        self.save_published_run(&summary, equity, trades, oos_access, None)
    }

    /// Publish evidence and both Parquet files as one run directory generation. The
    /// private replay inputs live with the stored summary and are bound by the evidence.
    pub fn save_run_with_evidence(
        &self,
        summary: &mut BacktestRunSummary,
        equity: &[EquityPoint],
        trades: &[TradeRecord],
        oos_access: Option<i64>,
        evidence: &[u8],
        replay_inputs: &Value,
    ) -> Result<()> {
        let mut stored = summary.clone();
        stored.evidence_sha256 = Some(sha256_hex(evidence));
        self.save_published_run(&stored, equity, trades, oos_access, Some((evidence, replay_inputs)))?;
        summary.evidence_sha256 = stored.evidence_sha256;
        Ok(())
    }

    fn save_published_run(
        &self,
        summary: &BacktestRunSummary,
        equity: &[EquityPoint],
        trades: &[TradeRecord],
        oos_access: Option<i64>,
        evidence: Option<(&[u8], &Value)>,
    ) -> Result<()> {
        validate_run_id(&summary.run_id)?;
        ensure!(summary.evidence_sha256.is_some() == evidence.is_some(), "run evidence and its digest must be saved together");
        let mut ids = HashSet::with_capacity(trades.len());
        ensure!(
            trades.iter().all(|trade| ids.insert(trade.id.as_str())),
            "duplicate trade ID for run {}",
            summary.run_id,
        );
        let summary_json = serde_json::to_string(&StoredRun {
            summary,
            replay_inputs: evidence.map(|(_, inputs)| inputs),
        })?;
        let actor = summary.actor.map(research::enum_text).transpose()?;
        let purpose = summary.purpose.map(research::enum_text).transpose()?;
        let mut run = run_files::Publication::stage_with_evidence(
            &self.runs, &summary.run_id, equity, trades, evidence.map(|(bytes, _)| bytes),
        )?;
        let _publication = self.publication.write().unwrap();
        let mut conn = self.writer.lock().unwrap();
        let result = (|| -> Result<()> {
            let tx = conn.transaction()?;
            let previous: Option<Option<String>> = tx.query_row(
                "SELECT hypothesis_id FROM runs WHERE run_id = ?1",
                [&summary.run_id],
                |row| row.get(0),
            ).optional()?;
            ensure!(
                previous.is_none_or(|id| id == summary.hypothesis_id),
                "run '{}' already belongs to a different research association",
                summary.run_id,
            );
            if let Some(id) = &summary.hypothesis_id {
                research::attach_trial(&tx, id)?;
            }
            if let Some(access) = oos_access {
                research::link_oos_run(&tx, access, &summary.run_id, summary.hypothesis_id.as_deref())?;
            }
            run.publish(|| Ok(()))?;
            tx.execute(
                "INSERT OR REPLACE INTO runs
                    (run_id, strategy_id, parent_run_id, created_at, summary_json, storage,
                     publication, hypothesis_id, actor, purpose, evidence_sha256, sweep_id, combo_index)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'parquet', ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    summary.run_id,
                    summary.strategy_id,
                    summary.parent_run_id,
                    summary.created_at,
                    summary_json,
                    run.generation,
                    summary.hypothesis_id,
                    actor,
                    purpose,
                    summary.evidence_sha256,
                    summary.sweep_id,
                    summary.combo_index,
                ],
            )?;
            if evidence.is_some() && let (Some(id), Some(index)) = (&summary.sweep_id, summary.combo_index) {
                research::complete_sweep_row(&tx, id, index, summary)?;
            }
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            // Check the durable generation before undoing a failed commit. If
            // SQLite cannot be read either, leave both copies for startup recovery.
            let stored = conn
                .query_row(
                    "SELECT publication FROM runs WHERE run_id = ?1",
                    [&summary.run_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional();
            match stored {
                Ok(Some(Some(value))) if value == run.generation => {
                    run.finish();
                    return Ok(());
                }
                Ok(_) => {
                    if let Err(rollback) = run.rollback() {
                        tracing::error!(run_id = %summary.run_id, %rollback, "could not restore previous run directory");
                    }
                }
                Err(check) => {
                    tracing::error!(run_id = %summary.run_id, %check, "could not confirm run publication")
                }
            }
            return Err(error);
        }
        run.finish();
        Ok(())
    }

    pub fn list_runs(&self) -> Result<Vec<BacktestRunSummary>> {
        self.list_runs_filtered(None, false)
    }

    pub fn list_runs_filtered(
        &self,
        sweep_id: Option<&str>,
        exclude_sweep_children: bool,
    ) -> Result<Vec<BacktestRunSummary>> {
        let conn = self.readers.borrow();
        let mut stmt = conn.prepare(
            "SELECT summary_json FROM runs
             WHERE (?1 IS NULL OR sweep_id = ?1) AND (NOT ?2 OR sweep_id IS NULL)
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![sweep_id, exclude_sweep_children], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            match serde_json::from_str(&r?) {
                Ok(v) => out.push(v),
                Err(e) => tracing::warn!("skipping a stored run that no longer parses: {}", e),
            }
        }
        Ok(out)
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<BacktestRunSummary>> {
        run_json(&self.readers.borrow(), run_id)
    }

    pub fn get_run_replay_json(&self, run_id: &str) -> Result<Option<String>> {
        summary_json(&self.readers.borrow(), run_id)
    }

    pub fn load_run_evidence(&self, run_id: &str) -> Result<Option<(Vec<u8>, Option<String>)>> {
        validate_run_id(run_id)?;
        let _publication = self.publication.read().unwrap();
        let digest: Option<Option<String>> = self.readers.borrow().query_row(
            "SELECT evidence_sha256 FROM runs WHERE run_id = ?1",
            [run_id], |row| row.get(0),
        ).optional()?;
        let Some(digest) = digest else {
            return Ok(None);
        };
        let directory = self.runs.join(run_id);
        let Some(metadata) = run_files::metadata(&directory)? else {
            return if digest.is_some() { Err(InvalidRunEvidence.into()) } else { Ok(None) };
        };
        if !metadata.is_dir() {
            return Err(InvalidRunEvidence.into());
        }
        let path = directory.join(run_files::EVIDENCE);
        let Some(metadata) = run_files::metadata(&path)? else {
            return if digest.is_some() { Err(InvalidRunEvidence.into()) } else { Ok(None) };
        };
        if !metadata.is_file() {
            return Err(InvalidRunEvidence.into());
        }
        Ok(Some((fs::read(&path)?, digest)))
    }

    pub fn update_verdict(
        &self,
        run_id: &str,
        verdict: Verdict,
        reason: &str,
    ) -> Result<Option<BacktestRunSummary>> {
        let conn = self.writer.lock().unwrap();
        let Some(mut run) = run_json(&conn, run_id)? else {
            return Ok(None);
        };
        // Updating a verdict must preserve the numeric tokens bound by the run evidence.
        conn.execute(
            "UPDATE runs SET summary_json = json_set(summary_json, '$.verdict', ?1, '$.verdict_reason', ?2)
             WHERE run_id = ?3",
            params![research::enum_text(verdict)?, reason, run_id],
        )?;
        run.verdict = verdict;
        run.verdict_reason = reason.to_owned();
        Ok(Some(run))
    }

    pub fn get_equity_curve(&self, run_id: &str) -> Result<Vec<EquityPoint>> {
        Ok(self
            .read_run_column(run_id, columnar::EQUITY, migration::legacy_equity, |file| {
                Ok(columnar::read_equity(file)?.0)
            })?
            .unwrap_or_default())
    }

    /// Open the curve only while the original evidence generation is current.
    pub fn get_verified_run_equity(&self, run_id: &str, digest: &str) -> Result<Vec<EquityPoint>> {
        validate_run_id(run_id)?;
        let file = {
            let _publication = self.publication.read().unwrap();
            let matches: bool = self.readers.borrow().query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE run_id = ?1 AND evidence_sha256 = ?2 AND storage = 'parquet')",
                params![run_id, digest], |row| row.get(0),
            )?;
            ensure!(matches, InvalidRunEvidence);
            run_files::open_column(&self.runs.join(run_id), columnar::EQUITY)?
        };
        Ok(columnar::read_equity(file)?.0)
    }

    pub fn query_trades(
        &self,
        run_id: &str,
        symbol: Option<&str>,
        year: Option<i32>,
        sort_by: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TradeRecord>> {
        Ok(self
            .query_trades_page(run_id, symbol, year, sort_by, 0, limit)?
            .0)
    }

    pub fn query_trades_page(
        &self,
        run_id: &str,
        symbol: Option<&str>,
        year: Option<i32>,
        sort_by: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<TradeRecord>, usize)> {
        let mut trades = self.read_trades(run_id)?.unwrap_or_default();
        let symbol = symbol.map(str::to_uppercase);
        let year = year.map(|year| format!("{year:04}-"));
        let by_pnl = matches!(sort_by, Some("pnl_asc" | "pnl_desc"));
        trades.retain(|trade| {
            symbol.as_ref().is_none_or(|symbol| *symbol == trade.symbol)
                && year
                    .as_ref()
                    .is_none_or(|year| trade.date.starts_with(year))
                && (!by_pnl || trade.realized_pnl_pct.is_some())
        });
        trades.sort_unstable_by(|a, b| {
            let pnl_order = if by_pnl {
                let a = a.realized_pnl_pct.unwrap();
                let b = b.realized_pnl_pct.unwrap();
                let order = a.partial_cmp(&b).unwrap_or_else(|| a.total_cmp(&b));
                if sort_by == Some("pnl_desc") {
                    order.reverse()
                } else {
                    order
                }
            } else {
                Ordering::Equal
            };
            pnl_order.then_with(|| (&a.date, &a.id).cmp(&(&b.date, &b.id)))
        });
        let total = trades.len();
        trades.drain(..offset.min(total));
        trades.truncate(limit.clamp(1, 5000));
        Ok((trades, total))
    }

    pub fn summarize_run_symbols(
        &self,
        run_id: &str,
        sort_by: Option<&str>,
    ) -> Result<Option<Vec<RunSymbolSummary>>> {
        let Some(trades) = self.read_trades(run_id)? else {
            return Ok(None);
        };
        let mut groups: HashMap<String, Vec<TradeRecord>> = HashMap::new();
        for trade in trades {
            groups.entry(trade.symbol.clone()).or_default().push(trade);
        }
        let mut rows: Vec<_> = groups
            .into_iter()
            .map(|(symbol, mut trades)| {
                trades.sort_by(|a, b| (&a.date, &a.id).cmp(&(&b.date, &b.id)));
                let mut closed_count = 0;
                let mut wins = 0;
                let mut compounded = 1.0;
                for pnl in trades.iter().filter_map(|trade| trade.realized_pnl_pct) {
                    closed_count += 1;
                    wins += usize::from(pnl > 0.0);
                    compounded *= 1.0 + pnl;
                }
                RunSymbolSummary {
                    symbol,
                    trade_count: trades.len(),
                    closed_count,
                    win_rate: (closed_count != 0).then(|| wins as f64 / closed_count as f64),
                    cum_realized_pnl: (closed_count != 0).then_some(compounded - 1.0),
                    ending_weight: trades.last().map(|trade| trade.weight_after).unwrap_or(0.0),
                }
            })
            .collect();
        rows.sort_unstable_by(|a, b| {
            let pnl = || descending_pnl(a.cum_realized_pnl, b.cum_realized_pnl);
            let count = || b.trade_count.cmp(&a.trade_count);
            let order = if sort_by == Some("count") {
                count().then_with(pnl)
            } else {
                pnl().then_with(count)
            };
            order.then_with(|| a.symbol.cmp(&b.symbol))
        });
        Ok(Some(rows))
    }

    pub fn read_trades(&self, run_id: &str) -> Result<Option<Vec<TradeRecord>>> {
        self.read_run_column(run_id, columnar::TRADES, migration::legacy_trades, |file| {
            Ok(columnar::read_trades(file, run_id)?.0)
        })
    }

    fn read_run_column<T>(
        &self,
        run_id: &str,
        column: &str,
        legacy: impl FnOnce(&Connection, &str) -> Result<Vec<T>>,
        parquet: impl FnOnce(File) -> Result<Vec<T>>,
    ) -> Result<Option<Vec<T>>> {
        validate_run_id(run_id)?;
        let file = {
            let _publication = self.publication.read().unwrap();
            let conn = self.readers.borrow();
            let storage: Option<String> = conn
                .query_row(
                    "SELECT storage FROM runs WHERE run_id = ?1",
                    [run_id],
                    |row| row.get(0),
                )
                .optional()?;
            match storage.as_deref() {
                None => return Ok(None),
                Some("sqlite") => return legacy(&conn, run_id).map(Some),
                Some("parquet") => {}
                Some(other) => bail!("unknown storage {other:?} for run {run_id}"),
            }
            drop(conn);
            run_files::open_column(&self.runs.join(run_id), column)?
        };
        parquet(file)
            .map(Some)
            .with_context(|| format!("read {column} for run {run_id}"))
    }

    pub fn add_annotation(&self, ann: &ChartAnnotation) -> Result<()> {
        let conn = self.writer.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO annotations (id, run_id, symbol, time, annotation_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                ann.id,
                ann.run_id,
                ann.symbol.to_uppercase(),
                ann.time,
                serde_json::to_string(ann)?
            ],
        )?;
        Ok(())
    }

    pub fn list_annotations(
        &self,
        symbol: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<Vec<ChartAnnotation>> {
        let conn = self.readers.borrow();
        let mut stmt = conn.prepare("SELECT annotation_json FROM annotations ORDER BY time ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let ann: ChartAnnotation = serde_json::from_str(&r?)?;
            if let Some(sym) = symbol {
                if !ann.symbol.eq_ignore_ascii_case(sym) {
                    continue;
                }
            }
            if let Some(rid) = run_id {
                if ann.run_id.as_deref().is_some() && ann.run_id.as_deref() != Some(rid) {
                    continue;
                }
            }
            out.push(ann);
        }
        Ok(out)
    }
}
