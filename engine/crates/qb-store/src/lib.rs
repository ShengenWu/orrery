use anyhow::{Context, Result};
use qb_schema::{
    BacktestRunSummary, ChartAnnotation, EquityPoint, FactorSource, FactorSpec, TradeRecord, Verdict,
};
use rusqlite::{Connection, params};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(state_dir: &Path) -> Result<Self> {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("failed to create state dir {}", state_dir.display()))?;
        let db_path = state_dir.join("state.sqlite");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open sqlite db {}", db_path.display()))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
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
        let store = Self {
            conn: Mutex::new(conn),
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
            },
            FactorSpec {
                id: "donchian_80_pos".into(),
                name: "80D Donchian Channel Position".into(),
                version: "1.0.0".into(),
                category: "trend".into(),
                source: FactorSource::Dsl {
                    expression: "(close - ts_min(low, 80)) / (ts_max(high, 80) - ts_min(low, 80) + 0.0001)".into(),
                },
                tags: vec!["trend".into(), "breakout".into()],
                description: "收盘价在80日唐奇安通道中的相对位置 [0, 1]".into(),
                created_by: "system:seed".into(),
                requires: Vec::new(),
                scope: None,
                coverage: None,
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
            },
        ];
        for f in defaults {
            self.upsert_factor(&f)?;
        }
        Ok(())
    }

    pub fn upsert_factor(&self, spec: &FactorSpec) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(spec)?;
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO factors (id, spec_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET spec_json=excluded.spec_json, updated_at=excluded.updated_at",
            params![spec.id, json, now],
        )?;
        Ok(())
    }

    pub fn get_factor(&self, id: &str) -> Result<Option<FactorSpec>> {
        let conn = self.conn.lock().unwrap();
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
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT spec_json FROM factors ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn increment_oos_access(&self, universe_id: &str, source_id: &str, oos_start: &str, oos_end: &str) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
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
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO runs (run_id, strategy_id, parent_run_id, created_at, summary_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                summary.run_id,
                summary.strategy_id,
                summary.parent_run_id,
                summary.created_at,
                serde_json::to_string(summary)?
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO run_curves (run_id, equity_json) VALUES (?1, ?2)",
            params![summary.run_id, serde_json::to_string(equity)?],
        )?;
        tx.execute("DELETE FROM run_trades WHERE run_id = ?1", params![summary.run_id])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO run_trades (id, run_id, date, symbol, pnl_pct, trade_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for tr in trades {
                stmt.execute(params![
                    tr.id,
                    tr.run_id,
                    tr.date,
                    tr.symbol,
                    tr.realized_pnl_pct,
                    serde_json::to_string(tr)?
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_runs(&self) -> Result<Vec<BacktestRunSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT summary_json FROM runs ORDER BY created_at DESC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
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
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT summary_json FROM runs WHERE run_id = ?1")?;
        let mut rows = stmt.query(params![run_id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(serde_json::from_str(&row.get::<_, String>(0)?)?))
        } else {
            Ok(None)
        }
    }

    pub fn update_verdict(&self, run_id: &str, verdict: Verdict, reason: &str) -> Result<Option<BacktestRunSummary>> {
        let Some(mut run) = self.get_run(run_id)? else {
            return Ok(None);
        };
        run.verdict = verdict;
        run.verdict_reason = reason.to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE runs SET summary_json = ?1 WHERE run_id = ?2",
            params![serde_json::to_string(&run)?, run_id],
        )?;
        Ok(Some(run))
    }

    pub fn get_equity_curve(&self, run_id: &str) -> Result<Vec<EquityPoint>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT equity_json FROM run_curves WHERE run_id = ?1")?;
        let mut rows = stmt.query(params![run_id])?;
        if let Some(row) = rows.next()? {
            Ok(serde_json::from_str(&row.get::<_, String>(0)?)?)
        } else {
            Ok(Vec::new())
        }
    }

    pub fn query_trades(
        &self,
        run_id: &str,
        symbol: Option<&str>,
        year: Option<i32>,
        sort_by: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TradeRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut sql = String::from("SELECT trade_json FROM run_trades WHERE run_id = ?1");
        if symbol.is_some() {
            sql.push_str(" AND symbol = ?2");
        }
        if let Some(y) = year {
            sql.push_str(&format!(" AND date LIKE '{:04}-%'", y));
        }
        match sort_by {
            Some("pnl_asc") => sql.push_str(" AND pnl_pct IS NOT NULL ORDER BY pnl_pct ASC"),
            Some("pnl_desc") => sql.push_str(" AND pnl_pct IS NOT NULL ORDER BY pnl_pct DESC"),
            _ => sql.push_str(" ORDER BY date ASC, id ASC"),
        }
        sql.push_str(&format!(" LIMIT {}", limit.clamp(1, 5000)));

        let mut stmt = conn.prepare(&sql)?;
        let mut out = Vec::new();
        if let Some(sym) = symbol {
            let rows = stmt.query_map(params![run_id, sym.to_uppercase()], |r| r.get::<_, String>(0))?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        } else {
            let rows = stmt.query_map(params![run_id], |r| r.get::<_, String>(0))?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        }
        Ok(out)
    }

    pub fn add_annotation(&self, ann: &ChartAnnotation) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO annotations (id, run_id, symbol, time, annotation_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![ann.id, ann.run_id, ann.symbol.to_uppercase(), ann.time, serde_json::to_string(ann)?],
        )?;
        Ok(())
    }

    pub fn list_annotations(&self, symbol: Option<&str>, run_id: Option<&str>) -> Result<Vec<ChartAnnotation>> {
        let conn = self.conn.lock().unwrap();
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
