use crate::Store;
use anyhow::{Result, anyhow, bail, ensure};
use qb_schema::{
    Actor, CreateFindingRequest, CreateHypothesisRequest, DEFAULT_AGENT_OOS_BUDGET,
    FactorEvalRecord, FactorSpec, Finding, FindingVerdict, Hypothesis, HypothesisDetail,
    BacktestRunSummary, CreateSweepRequest, HypothesisStatus, OosGrant, OosGrantRequest,
    SweepComboRow, SweepKind, SweepRowStatus, SweepStatus, SweepSummary, TrialCounts,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::{BTreeSet, HashSet};
use uuid::Uuid;

#[derive(Debug)]
pub struct OosBudgetExceeded;

impl std::fmt::Display for OosBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("样本外额度不足，需要人工批准：在 Orrery「设置 → 研究」中批准，或运行 qb hypothesis grant-oos <id> --reason '...'")
    }
}

impl std::error::Error for OosBudgetExceeded {}

#[cfg(test)]
#[test]
fn oos_budget_error_points_to_human_approval() {
    assert_eq!(
        OosBudgetExceeded.to_string(),
        "样本外额度不足，需要人工批准：在 Orrery「设置 → 研究」中批准，或运行 qb hypothesis grant-oos <id> --reason '...'",
    );
}

#[derive(Clone, Copy)]
pub enum OosAccessKind {
    Preview,
    Run,
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS hypotheses (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, statement TEXT NOT NULL,
            family TEXT NOT NULL, status TEXT NOT NULL, oos_budget INTEGER NOT NULL,
            oos_used INTEGER NOT NULL, created_by TEXT NOT NULL, created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS findings (
            id TEXT PRIMARY KEY, hypothesis_id TEXT NOT NULL, verdict TEXT NOT NULL,
            summary TEXT NOT NULL, run_ids_json TEXT NOT NULL, eval_ids_json TEXT NOT NULL,
            supersedes TEXT, created_by TEXT NOT NULL, created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS oos_grants (
            id TEXT PRIMARY KEY, hypothesis_id TEXT NOT NULL, delta INTEGER NOT NULL,
            reason TEXT NOT NULL, granted_by TEXT NOT NULL, created_at TEXT NOT NULL,
            new_budget INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS factor_evals (
            eval_id TEXT PRIMARY KEY, factor_id TEXT NOT NULL, hypothesis_id TEXT,
            expr_hash TEXT NOT NULL, param_count INTEGER, source_id TEXT NOT NULL,
            universe_id TEXT NOT NULL, timeframe TEXT NOT NULL, window_json TEXT,
            metrics_json TEXT NOT NULL, origin TEXT NOT NULL, purpose TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS factor_eval_light (
            light_key TEXT PRIMARY KEY, scope_key TEXT NOT NULL, created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS factor_horizon_cache (
            logical_key TEXT PRIMARY KEY, cache_key TEXT NOT NULL, metrics_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS oos_accesses (
            hypothesis_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('preview', 'run')),
            run_id TEXT, window TEXT NOT NULL, origin TEXT NOT NULL, created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sweeps (
            sweep_id TEXT PRIMARY KEY, summary_json TEXT NOT NULL,
            request_json TEXT NOT NULL, created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sweep_rows (
            sweep_id TEXT NOT NULL, combo_index INTEGER NOT NULL, row_json TEXT NOT NULL,
            PRIMARY KEY (sweep_id, combo_index)
        );",
    )?;
    let columns: HashSet<String> = tx
        .prepare("PRAGMA table_info(runs)")?
        .query_map([], |row| row.get(1))?
        .collect::<rusqlite::Result<_>>()?;
    for name in [
        "hypothesis_id",
        "actor",
        "purpose",
        "subprocess_code_hash",
        "subprocess_deps_hash",
        "subprocess_params_json",
        "evidence_sha256",
        "sweep_id",
    ] {
        if !columns.contains(name) {
            tx.execute(&format!("ALTER TABLE runs ADD COLUMN {name} TEXT"), [])?;
        }
    }
    if !columns.contains("combo_index") {
        tx.execute("ALTER TABLE runs ADD COLUMN combo_index INTEGER", [])?;
    }
    let eval_columns = tx
        .prepare("PRAGMA table_info(factor_evals)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    if !eval_columns.contains("scope_key") {
        tx.execute("ALTER TABLE factor_evals ADD COLUMN scope_key TEXT", [])?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_runs_sweep_id ON runs(sweep_id);
         CREATE INDEX IF NOT EXISTS idx_runs_hypothesis ON runs(hypothesis_id);
         CREATE INDEX IF NOT EXISTS idx_evals_hypothesis ON factor_evals(hypothesis_id);
         CREATE INDEX IF NOT EXISTS idx_evals_factor ON factor_evals(factor_id);
         CREATE UNIQUE INDEX IF NOT EXISTS idx_evals_scope ON factor_evals(scope_key)
             WHERE scope_key IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_findings_hypothesis ON findings(hypothesis_id);",
    )?;
    let sweeps = read_sweeps(&tx)?;
    for summary in sweeps.into_iter().filter(|sweep| sweep.status == SweepStatus::Running) {
        finish_sweep(
            &tx, summary, false, Some("engine restarted before sweep finished"),
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn enum_text(value: impl Serialize) -> Result<String> {
    let value = serde_json::to_value(value)?;
    match value {
        serde_json::Value::String(text) => Ok(text),
        _ => bail!("expected a string-valued research enum"),
    }
}

fn decode<T: DeserializeOwned>(index: usize, json: &str) -> rusqlite::Result<T> {
    serde_json::from_str(json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, error.into())
    })
}

fn read_enum<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    let text: String = row.get(index)?;
    T::deserialize(serde_json::Value::String(text)).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, error.into())
    })
}

const HYPOTHESIS_FIELDS: &str =
    "id, title, statement, family, status, oos_budget, oos_used, created_by, created_at";

fn hypothesis_row(row: &Row<'_>) -> rusqlite::Result<Hypothesis> {
    Ok(Hypothesis {
        id: row.get(0)?,
        title: row.get(1)?,
        statement: row.get(2)?,
        family: row.get(3)?,
        status: read_enum(row, 4)?,
        oos_budget: row.get(5)?,
        oos_used: row.get(6)?,
        created_by: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn hypothesis(conn: &Connection, id: &str) -> Result<Hypothesis> {
    conn.query_row(
        &format!("SELECT {HYPOTHESIS_FIELDS} FROM hypotheses WHERE id = ?1"),
        [id],
        hypothesis_row,
    )
    .optional()?
    .ok_or_else(|| anyhow!("hypothesis '{id}' does not exist"))
}

fn open_hypothesis(conn: &Connection, id: &str) -> Result<Hypothesis> {
    let hypothesis = hypothesis(conn, id)?;
    ensure!(
        hypothesis.status != HypothesisStatus::Archived,
        "hypothesis '{id}' is archived"
    );
    Ok(hypothesis)
}

pub(crate) fn attach_trial(conn: &Connection, id: &str) -> Result<()> {
    if open_hypothesis(conn, id)?.status == HypothesisStatus::Draft {
        conn.execute(
            "UPDATE hypotheses SET status = 'active' WHERE id = ?1",
            [id],
        )?;
    }
    Ok(())
}

pub(crate) fn validate_lineage(conn: &Connection, spec: &FactorSpec) -> Result<()> {
    let mut seen = HashSet::from([spec.id.clone()]);
    let mut parent = spec.parent_factor_id.clone();
    while let Some(id) = parent {
        ensure!(
            seen.insert(id.clone()),
            "factor '{}' would have cyclic lineage at '{id}'",
            spec.id
        );
        let json: Option<String> = conn
            .query_row(
                "SELECT spec_json FROM factors WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
            .optional()?;
        let json = json.ok_or_else(|| anyhow!("parent factor '{id}' does not exist"))?;
        parent = serde_json::from_str::<FactorSpec>(&json)?.parent_factor_id;
    }
    Ok(())
}

pub(crate) fn link_oos_run(
    conn: &Connection,
    access: i64,
    run_id: &str,
    hypothesis_id: Option<&str>,
) -> Result<()> {
    ensure!(
        conn.execute(
            "UPDATE oos_accesses SET run_id = ?1
             WHERE rowid = ?2 AND hypothesis_id = ?3 AND kind = 'run' AND run_id IS NULL",
            params![run_id, access, hypothesis_id],
        )? == 1,
        "missing or already linked OOS access for run '{run_id}'",
    );
    Ok(())
}

/// A factor evaluation is a trial only under a hypothesis. Without one, someone is reading a factor.
fn trial_counts(conn: &Connection, family: Option<&str>) -> Result<TrialCounts> {
    let (total_runs, total_evals): (u64, u64) = conn.query_row(
        "SELECT
            (SELECT count(*) FROM runs
             WHERE COALESCE(purpose, 'research') = 'research'
               AND (?1 IS NULL OR hypothesis_id IN (SELECT id FROM hypotheses WHERE family = ?1))),
            (SELECT count(*) FROM factor_evals
             WHERE purpose = 'research' AND hypothesis_id IS NOT NULL
               AND (?1 IS NULL OR hypothesis_id IN (SELECT id FROM hypotheses WHERE family = ?1)))",
        [family],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(TrialCounts {
        total_trials: total_runs + total_evals,
        total_runs,
        total_evals,
    })
}

fn family_run_ids(conn: &Connection, family: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT runs.run_id FROM runs JOIN hypotheses ON hypotheses.id = runs.hypothesis_id
         WHERE hypotheses.family = ?1 AND COALESCE(runs.purpose, 'research') = 'research'
         ORDER BY runs.run_id",
    )?;
    Ok(statement
        .query_map([family], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub struct DsrTrialFamily {
    pub name: String,
    pub trials: u64,
    pub run_ids: Vec<String>,
}

fn factor_evals(
    conn: &Connection,
    hypothesis_id: Option<&str>,
    factor_id: Option<&str>,
) -> Result<Vec<FactorEvalRecord>> {
    Ok(conn.prepare(
        "SELECT eval_id, factor_id, hypothesis_id, expr_hash, param_count, source_id, universe_id,
                timeframe, window_json, metrics_json, origin, purpose, created_at
         FROM factor_evals
         WHERE (?1 IS NULL OR hypothesis_id = ?1) AND (?2 IS NULL OR factor_id = ?2)
         ORDER BY created_at DESC, eval_id",
    )?.query_map(params![hypothesis_id, factor_id], |row| {
        Ok(FactorEvalRecord {
            eval_id: row.get(0)?,
            factor_id: row.get(1)?,
            hypothesis_id: row.get(2)?,
            expr_hash: row.get(3)?,
            param_count: row.get(4)?,
            source_id: row.get(5)?,
            universe_id: row.get(6)?,
            timeframe: row.get(7)?,
            window: row.get::<_, Option<String>>(8)?.map(|text| decode(8, &text)).transpose()?,
            metrics: decode(9, &row.get::<_, String>(9)?)?,
            origin: read_enum(row, 10)?,
            purpose: read_enum(row, 11)?,
            created_at: row.get(12)?,
        })
    })?.collect::<rusqlite::Result<_>>()?)
}

fn cached_factor_eval(
    conn: &Connection,
    scope_key: &str,
    hypothesis_id: Option<&str>,
) -> Result<Option<String>> {
    let metrics = conn
        .query_row(
            "SELECT metrics_json FROM factor_evals WHERE scope_key = ?1",
            [scope_key],
            |row| row.get(0),
        )
        .optional()?;
    if metrics.is_some() && let Some(id) = hypothesis_id {
        open_hypothesis(conn, id)?;
    }
    Ok(metrics)
}

impl Store {
    pub fn create_hypothesis(
        &self,
        req: CreateHypothesisRequest,
        actor: Actor,
    ) -> Result<Hypothesis> {
        let id = req
            .id
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| format!("hyp_{}", &Uuid::new_v4().simple().to_string()[..8]));
        let hypothesis = Hypothesis {
            family: req
                .family
                .filter(|family| !family.trim().is_empty())
                .unwrap_or_else(|| id.clone()),
            id,
            title: req.title,
            statement: req.statement,
            status: HypothesisStatus::Draft,
            oos_budget: DEFAULT_AGENT_OOS_BUDGET,
            oos_used: 0,
            created_by: req.created_by.unwrap_or(enum_text(actor)?),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        let conn = self.writer.lock().unwrap();
        ensure!(
            conn.execute(
                "INSERT INTO hypotheses (id, title, statement, family, status, oos_budget, oos_used, created_by, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'draft', ?5, 0, ?6, ?7)
                 ON CONFLICT(id) DO NOTHING",
                params![hypothesis.id, hypothesis.title, hypothesis.statement, hypothesis.family,
                        hypothesis.oos_budget, hypothesis.created_by, hypothesis.created_at],
            )? == 1,
            "hypothesis '{}' already exists", hypothesis.id,
        );
        Ok(hypothesis)
    }

    pub fn list_hypotheses(
        &self,
        status: Option<HypothesisStatus>,
        family: Option<&str>,
    ) -> Result<Vec<Hypothesis>> {
        let conn = self.readers.borrow();
        let status = status.map(enum_text).transpose()?;
        Ok(conn
            .prepare(&format!(
                "SELECT {HYPOTHESIS_FIELDS} FROM hypotheses
             WHERE (?1 IS NULL OR status = ?1) AND (?2 IS NULL OR family = ?2)
             ORDER BY created_at DESC, id",
            ))?
            .query_map(params![status, family], hypothesis_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn check_hypothesis(&self, id: &str, require_oos_budget: bool) -> Result<()> {
        let hypothesis = open_hypothesis(&self.readers.borrow(), id)?;
        if require_oos_budget {
            ensure!(
                hypothesis.oos_used < hypothesis.oos_budget,
                OosBudgetExceeded
            );
        }
        Ok(())
    }

    pub fn hypothesis_detail(&self, id: &str) -> Result<HypothesisDetail> {
        let conn = self.readers.borrow();
        let tx = conn.unchecked_transaction()?;
        let hypothesis = hypothesis(&tx, id)?;
        let findings = tx.prepare(
            "SELECT id, verdict, summary, run_ids_json, eval_ids_json, supersedes, created_by, created_at
             FROM findings WHERE hypothesis_id = ?1 ORDER BY created_at, id",
        )?.query_map([id], |row| {
            Ok(Finding {
                id: row.get(0)?,
                hypothesis_id: id.to_owned(),
                verdict: read_enum(row, 1)?,
                summary: row.get(2)?,
                run_ids: decode(3, &row.get::<_, String>(3)?)?,
                eval_ids: decode(4, &row.get::<_, String>(4)?)?,
                supersedes: row.get(5)?,
                created_by: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?.collect::<rusqlite::Result<_>>()?;
        let oos_grants = tx
            .prepare(
                "SELECT id, delta, reason, granted_by, created_at, new_budget
             FROM oos_grants WHERE hypothesis_id = ?1 ORDER BY new_budget",
            )?
            .query_map([id], |row| {
                Ok(OosGrant {
                    id: row.get(0)?,
                    hypothesis_id: id.to_owned(),
                    delta: row.get(1)?,
                    reason: row.get(2)?,
                    granted_by: row.get(3)?,
                    created_at: row.get(4)?,
                    new_budget: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut run_ids = Vec::new();
        let mut factor_ids = BTreeSet::new();
        {
            let mut runs = tx.prepare(
                "SELECT run_id, summary_json FROM runs WHERE hypothesis_id = ?1 ORDER BY run_id",
            )?;
            let mut rows = runs.query([id])?;
            while let Some(row) = rows.next()? {
                run_ids.push(row.get(0)?);
                let summary: qb_schema::BacktestRunSummary = decode(1, &row.get::<_, String>(1)?)?;
                factor_ids.extend(
                    summary
                        .spec
                        .signals
                        .into_iter()
                        .map(|signal| signal.factor_id),
                );
            }
        }
        let mut eval_ids = Vec::new();
        {
            let mut evals = tx.prepare(
                "SELECT eval_id, factor_id FROM factor_evals WHERE hypothesis_id = ?1 ORDER BY eval_id",
            )?;
            let mut rows = evals.query([id])?;
            while let Some(row) = rows.next()? {
                eval_ids.push(row.get(0)?);
                factor_ids.insert(row.get(1)?);
            }
        }
        let family_trials = trial_counts(&tx, Some(&hypothesis.family))?.total_trials;
        tx.commit()?;
        Ok(HypothesisDetail {
            hypothesis,
            findings,
            oos_grants,
            run_ids,
            eval_ids,
            factor_ids: factor_ids.into_iter().collect(),
            family_trials,
        })
    }

    pub fn archive_hypothesis(&self, id: &str) -> Result<Hypothesis> {
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        ensure!(
            tx.execute(
                "UPDATE hypotheses SET status = 'archived' WHERE id = ?1",
                [id]
            )? == 1,
            "hypothesis '{id}' does not exist",
        );
        let hypothesis = hypothesis(&tx, id)?;
        tx.commit()?;
        Ok(hypothesis)
    }

    pub fn create_finding(
        &self,
        id: &str,
        req: CreateFindingRequest,
        actor: Actor,
    ) -> Result<Finding> {
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let hypothesis = open_hypothesis(&tx, id)?;
        for (ids, sql, kind) in [
            (&req.run_ids, "SELECT EXISTS(SELECT 1 FROM runs WHERE run_id = ?1 AND hypothesis_id = ?2)", "run"),
            (&req.eval_ids, "SELECT EXISTS(SELECT 1 FROM factor_evals WHERE eval_id = ?1 AND hypothesis_id = ?2)", "evaluation"),
        ] {
            let mut belongs = tx.prepare_cached(sql)?;
            for evidence_id in ids {
                ensure!(
                    belongs.query_row(params![evidence_id, id], |row| row.get::<_, bool>(0))?,
                    "{kind} '{evidence_id}' does not belong to hypothesis '{id}'",
                );
            }
        }
        if let Some(old_id) = &req.supersedes {
            let belongs: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM findings WHERE id = ?1 AND hypothesis_id = ?2)",
                params![old_id, id],
                |row| row.get(0),
            )?;
            ensure!(
                belongs,
                "superseded finding '{old_id}' does not belong to hypothesis '{id}'"
            );
        }
        let next = match req.verdict {
            FindingVerdict::Supported => Some(HypothesisStatus::Supported),
            FindingVerdict::Rejected => Some(HypothesisStatus::Rejected),
            FindingVerdict::Inconclusive => None,
        };
        if let Some(next) = next {
            ensure!(
                hypothesis.status != HypothesisStatus::Draft,
                "attach a trial before concluding a draft hypothesis"
            );
            if next != hypothesis.status {
                ensure!(
                    hypothesis.status == HypothesisStatus::Active || req.supersedes.is_some(),
                    "changing a concluded hypothesis requires superseding a finding",
                );
                tx.execute(
                    "UPDATE hypotheses SET status = ?2 WHERE id = ?1",
                    params![id, enum_text(next)?],
                )?;
            }
        }
        let finding = Finding {
            id: format!("finding_{}", Uuid::new_v4().simple()),
            hypothesis_id: id.to_owned(),
            verdict: req.verdict,
            summary: req.summary,
            run_ids: req.run_ids,
            eval_ids: req.eval_ids,
            supersedes: req.supersedes,
            created_by: req.created_by.unwrap_or(enum_text(actor)?),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        tx.execute(
            "INSERT INTO findings (id, hypothesis_id, verdict, summary, run_ids_json, eval_ids_json,
                                   supersedes, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![finding.id, id, enum_text(finding.verdict)?, finding.summary,
                    serde_json::to_string(&finding.run_ids)?, serde_json::to_string(&finding.eval_ids)?,
                    finding.supersedes, finding.created_by, finding.created_at],
        )?;
        tx.commit()?;
        Ok(finding)
    }

    pub fn grant_oos_budget(&self, id: &str, req: OosGrantRequest) -> Result<OosGrant> {
        ensure!(req.delta > 0, "OOS grant delta must be positive");
        ensure!(
            !req.reason.trim().is_empty(),
            "OOS grant reason must be nonempty"
        );
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let hypothesis = open_hypothesis(&tx, id)?;
        let new_budget = hypothesis
            .oos_budget
            .checked_add(req.delta)
            .filter(|&budget| i64::try_from(budget).is_ok())
            .ok_or_else(|| anyhow!("OOS grant would exceed SQLite's integer range"))?;
        let grant = OosGrant {
            id: format!("grant_{}", Uuid::new_v4().simple()),
            hypothesis_id: id.to_owned(),
            delta: req.delta,
            reason: req.reason,
            granted_by: req.granted_by.unwrap_or_else(|| "human".to_owned()),
            created_at: chrono::Utc::now().to_rfc3339(),
            new_budget,
        };
        tx.execute(
            "UPDATE hypotheses SET oos_budget = ?2 WHERE id = ?1",
            params![id, new_budget],
        )?;
        tx.execute(
            "INSERT INTO oos_grants (id, hypothesis_id, delta, reason, granted_by, created_at, new_budget)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![grant.id, id, grant.delta, grant.reason, grant.granted_by, grant.created_at, new_budget],
        )?;
        tx.commit()?;
        Ok(grant)
    }

    pub fn consume_oos_budget(
        &self,
        id: &str,
        kind: OosAccessKind,
        window: &[String; 2],
    ) -> Result<i64> {
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE hypotheses SET oos_used = oos_used + 1
             WHERE id = ?1 AND status != 'archived' AND oos_used < oos_budget",
            [id],
        )?;
        if changed == 0 {
            open_hypothesis(&tx, id)?;
            return Err(OosBudgetExceeded.into());
        }
        let kind = match kind {
            OosAccessKind::Preview => "preview",
            OosAccessKind::Run => "run",
        };
        tx.execute(
            "INSERT INTO oos_accesses (hypothesis_id, kind, window, origin, created_at)
             VALUES (?1, ?2, ?3, 'agent', ?4)",
            params![
                id,
                kind,
                serde_json::to_string(window)?,
                chrono::Utc::now().to_rfc3339()
            ],
        )?;
        let access = tx.last_insert_rowid();
        tx.commit()?;
        Ok(access)
    }

    pub fn save_factor_eval(&self, record: &FactorEvalRecord) -> Result<()> {
        self.write_factor_eval(record, None).map(|_| ())
    }

    pub fn cached_factor_eval(
        &self,
        scope_key: &str,
        hypothesis_id: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.readers.borrow();
        let tx = conn.unchecked_transaction()?;
        let metrics = cached_factor_eval(&tx, scope_key, hypothesis_id)?;
        tx.commit()?;
        Ok(metrics)
    }

    pub fn scoped_factor_eval_id(
        &self,
        scope_key: &str,
        hypothesis_id: Option<&str>,
    ) -> Result<Option<String>> {
        let conn = self.readers.borrow();
        let tx = conn.unchecked_transaction()?;
        let eval_id = tx.query_row(
            "SELECT eval_id FROM factor_evals WHERE scope_key = ?1",
            [scope_key],
            |row| row.get(0),
        ).optional()?;
        if eval_id.is_some() && let Some(id) = hypothesis_id {
            open_hypothesis(&tx, id)?;
        }
        tx.commit()?;
        Ok(eval_id)
    }

    pub fn cached_factor_horizons(&self, logical_key: &str, cache_key: &str) -> Result<Option<String>> {
        Ok(self.readers.borrow().query_row(
            "SELECT metrics_json FROM factor_horizon_cache WHERE logical_key = ?1 AND cache_key = ?2",
            params![logical_key, cache_key],
            |row| row.get(0),
        ).optional()?)
    }

    pub fn save_factor_horizons(&self, logical_key: &str, cache_key: &str, metrics_json: &str) -> Result<()> {
        self.writer.lock().unwrap().execute(
            "INSERT OR REPLACE INTO factor_horizon_cache (logical_key, cache_key, metrics_json)
             VALUES (?1, ?2, ?3)",
            params![logical_key, cache_key, metrics_json],
        )?;
        Ok(())
    }

    /// Return the winning evaluation if another request saved this scope first.
    pub fn save_scoped_factor_eval(
        &self,
        record: &FactorEvalRecord,
        scope_key: &str,
    ) -> Result<Option<String>> {
        self.write_factor_eval(record, Some(scope_key))
    }

    fn write_factor_eval(
        &self,
        record: &FactorEvalRecord,
        scope_key: Option<&str>,
    ) -> Result<Option<String>> {
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        if let Some(key) = scope_key
            && let Some(metrics) = cached_factor_eval(&tx, key, record.hypothesis_id.as_deref())?
        {
            return Ok(Some(metrics));
        }
        if let Some(id) = &record.hypothesis_id {
            attach_trial(&tx, id)?;
        }
        tx.execute(
            "INSERT INTO factor_evals (eval_id, factor_id, hypothesis_id, expr_hash, param_count,
                                      source_id, universe_id, timeframe, window_json, metrics_json,
                                      origin, purpose, created_at, scope_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                record.eval_id,
                record.factor_id,
                record.hypothesis_id,
                record.expr_hash,
                record.param_count,
                record.source_id,
                record.universe_id,
                record.timeframe,
                record
                    .window
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                serde_json::to_string(&record.metrics)?,
                enum_text(record.origin)?,
                enum_text(record.purpose)?,
                record.created_at,
                scope_key
            ],
        )?;
        tx.commit()?;
        Ok(None)
    }

    pub fn list_factor_evals(
        &self,
        hypothesis_id: Option<&str>,
        factor_id: Option<&str>,
    ) -> Result<Vec<FactorEvalRecord>> {
        factor_evals(&self.readers.borrow(), hypothesis_id, factor_id)
    }

    pub fn trial_counts(&self) -> Result<TrialCounts> {
        trial_counts(&self.readers.borrow(), None)
    }

    pub fn list_family_run_ids(&self, family: &str) -> Result<Vec<String>> {
        family_run_ids(&self.readers.borrow(), family)
    }

    /// Read all DSR trial counts and the family variance cohort in one SQLite snapshot.
    pub fn dsr_trial_scope(
        &self,
        hypothesis_id: Option<&str>,
    ) -> Result<(u64, Option<DsrTrialFamily>)> {
        let conn = self.readers.borrow();
        let tx = conn.unchecked_transaction()?;
        let global = trial_counts(&tx, None)?.total_trials;
        let family = if let Some(id) = hypothesis_id {
            let name = hypothesis(&tx, id)?.family;
            let trials = trial_counts(&tx, Some(&name))?.total_trials;
            let run_ids = family_run_ids(&tx, &name)?;
            Some(DsrTrialFamily { name, trials, run_ids })
        } else {
            None
        };
        tx.commit()?;
        Ok((global, family))
    }
}

fn read_sweeps(conn: &Connection) -> Result<Vec<SweepSummary>> {
    Ok(conn
        .prepare("SELECT summary_json FROM sweeps ORDER BY created_at DESC, sweep_id")?
        .query_map([], |row| decode(0, &row.get::<_, String>(0)?))?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_sweep(conn: &Connection, id: &str) -> Result<Option<SweepSummary>> {
    Ok(conn
        .query_row("SELECT summary_json FROM sweeps WHERE sweep_id = ?1", [id], |row| {
            decode(0, &row.get::<_, String>(0)?)
        })
        .optional()?)
}

fn read_sweep_rows(conn: &Connection, id: &str) -> Result<Vec<SweepComboRow>> {
    Ok(conn
        .prepare("SELECT row_json FROM sweep_rows WHERE sweep_id = ?1 ORDER BY combo_index")?
        .query_map([id], |row| decode(0, &row.get::<_, String>(0)?))?
        .collect::<rusqlite::Result<_>>()?)
}

fn update_sweep_summary(conn: &Connection, summary: &SweepSummary) -> Result<()> {
    conn.execute(
        "UPDATE sweeps SET summary_json = ?2 WHERE sweep_id = ?1",
        params![summary.sweep_id, serde_json::to_string(summary)?],
    )?;
    Ok(())
}

fn write_sweep_row(conn: &Connection, id: &str, row: &SweepComboRow) -> Result<()> {
    conn.execute(
        "INSERT INTO sweep_rows (sweep_id, combo_index, row_json) VALUES (?1, ?2, ?3)
         ON CONFLICT (sweep_id, combo_index) DO UPDATE SET row_json = excluded.row_json",
        params![id, row.combo_index, serde_json::to_string(row)?],
    )?;
    Ok(())
}

fn account_sweep_row(summary: &mut SweepSummary, status: SweepRowStatus) {
    match status {
        SweepRowStatus::Completed => summary.completed_combos += 1,
        SweepRowStatus::Failed => summary.failed_combos += 1,
        SweepRowStatus::Cancelled => summary.cancelled_combos += 1,
        SweepRowStatus::Pending => {}
    }
}

fn settle_sweep_row(
    conn: &Connection,
    id: &str,
    index: u32,
    update: impl FnOnce(&mut SweepComboRow),
) -> Result<()> {
    let mut summary = read_sweep(conn, id)?.ok_or_else(|| anyhow!("sweep '{id}' not found"))?;
    ensure!(summary.status == SweepStatus::Running, "sweep '{id}' already finished");
    let mut row: SweepComboRow = conn.query_row(
        "SELECT row_json FROM sweep_rows WHERE sweep_id = ?1 AND combo_index = ?2",
        params![id, index],
        |row| decode(0, &row.get::<_, String>(0)?),
    )?;
    ensure!(row.status == SweepRowStatus::Pending, "sweep '{id}' row {index} already finished");
    update(&mut row);
    account_sweep_row(&mut summary, row.status);
    write_sweep_row(conn, id, &row)?;
    update_sweep_summary(conn, &summary)
}

pub(crate) fn complete_sweep_row(
    conn: &Connection,
    id: &str,
    index: u32,
    run: &BacktestRunSummary,
) -> Result<()> {
    settle_sweep_row(conn, id, index, |row| {
        let metrics = &run.metrics.full;
        row.status = SweepRowStatus::Completed;
        row.run_id = Some(run.run_id.clone());
        row.sharpe = metrics.sharpe.is_finite().then_some(metrics.sharpe);
        row.cagr = metrics.cagr.is_finite().then_some(metrics.cagr);
        row.max_drawdown = metrics.max_dd.is_finite().then_some(metrics.max_dd);
        row.total_return = metrics.total_return.is_finite().then_some(metrics.total_return);
    })
}

fn finish_sweep(
    conn: &Connection,
    mut summary: SweepSummary,
    cancelled: bool,
    error: Option<&str>,
) -> Result<()> {
    let remaining = summary.total_combos
        - summary.completed_combos - summary.failed_combos - summary.cancelled_combos;
    let error = error.or((remaining > 0 && !cancelled).then_some("sweep worker exited before completing all rows"));
    if remaining > 0 {
        for mut row in read_sweep_rows(conn, &summary.sweep_id)? {
            if row.status == SweepRowStatus::Pending {
                row.status = if cancelled { SweepRowStatus::Cancelled } else { SweepRowStatus::Failed };
                row.error = error.map(str::to_owned);
                account_sweep_row(&mut summary, row.status);
                write_sweep_row(conn, &summary.sweep_id, &row)?;
            }
        }
    }
    summary.status = if cancelled {
        SweepStatus::Cancelled
    } else if error.is_some() || summary.completed_combos == 0 {
        SweepStatus::Failed
    } else {
        SweepStatus::Completed
    };
    summary.finished_at = Some(chrono::Utc::now().to_rfc3339());
    summary.error = error.map(str::to_owned);
    if summary.status == SweepStatus::Failed && summary.error.is_none() {
        summary.error = Some("all sweep rows failed".into());
    }
    update_sweep_summary(conn, &summary)
}

impl Store {
    pub fn insert_sweep(
        &self,
        summary: &SweepSummary,
        request: &CreateSweepRequest,
        rows: &[SweepComboRow],
    ) -> Result<()> {
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        if let Some(id) = &summary.hypothesis_id {
            attach_trial(&tx, id)?;
        }
        tx.execute(
            "INSERT INTO sweeps (sweep_id, summary_json, request_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![summary.sweep_id, serde_json::to_string(summary)?, serde_json::to_string(request)?, summary.created_at],
        )?;
        for row in rows {
            write_sweep_row(&tx, &summary.sweep_id, row)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_sweep_row(
        &self, id: &str, index: u32, status: SweepRowStatus, error: Option<String>,
    ) -> Result<()> {
        ensure!(matches!(status, SweepRowStatus::Failed | SweepRowStatus::Cancelled),
            "a completed sweep row must be saved with its run");
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        settle_sweep_row(&tx, id, index, |row| {
            row.status = status;
            row.error = error;
        })?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_sweep(&self, id: &str, cancelled: bool, error: Option<&str>) -> Result<()> {
        let mut conn = self.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let summary = read_sweep(&tx, id)?.ok_or_else(|| anyhow!("sweep '{id}' not found"))?;
        if summary.status == SweepStatus::Running {
            finish_sweep(&tx, summary, cancelled, error)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_sweep_summary(&self, id: &str) -> Result<Option<SweepSummary>> {
        read_sweep(&self.readers.borrow(), id)
    }

    pub fn get_sweep(&self, id: &str) -> Result<Option<(SweepSummary, Vec<SweepComboRow>, SweepKind)>> {
        let conn = self.readers.borrow();
        let tx = conn.unchecked_transaction()?;
        let Some(summary) = read_sweep(&tx, id)? else {
            return Ok(None);
        };
        let rows = read_sweep_rows(&tx, id)?;
        let request: CreateSweepRequest = tx.query_row(
            "SELECT request_json FROM sweeps WHERE sweep_id = ?1", [id],
            |row| decode(0, &row.get::<_, String>(0)?),
        )?;
        Ok(Some((summary, rows, request.kind)))
    }

    pub fn list_sweeps(&self) -> Result<Vec<SweepSummary>> {
        read_sweeps(&self.readers.borrow())
    }
}
