//! `qb import-run`: bring results computed outside the engine into the run list.
//!
//! Two levels, by what the result file holds:
//! - daily target weights: replayed by the engine on a registered source, so the curve, trades,
//!   costs and K-line markers are the engine's own (same path as a factor backtest);
//! - an equity or return series only: the engine recomputes the metrics; there are no trades.

use crate::{EngineState, shift_date};
use anyhow::{Context, Result, anyhow, bail};
use qb_data::UniverseSel;
use qb_schema::{
    BacktestRunSummary, Direction, EngineEvent, EquityValues, ExecutionConfig, ImportEquity, ImportRunRequest,
    ImportWeights, PortfolioConfig, RebalanceSchedule, RunOrigin, RunOriginKind, SelectionRule, StrategySpec,
    WeightScale, WeightingScheme,
};
use std::collections::BTreeMap;
use std::ops::Bound::{Included, Unbounded};
use std::path::Path;

const UNKNOWN_OOS: &str =
    "imported result: how often its out-of-sample window was looked at before import is unknown";

/// Universe label, source and market an import binds to.
struct ImportBinding {
    universe_id: String,
    source_id: String,
    market: String,
}

impl EngineState {
    pub fn import_run(&self, req: ImportRunRequest) -> Result<BacktestRunSummary> {
        let w = &req.window;
        if w.in_sample[0].is_empty() || w.in_sample[1].is_empty() || w.in_sample[0] > w.in_sample[1] {
            bail!("window must satisfy in_sample start <= end");
        }
        if w.has_oos() && !(w.in_sample[1] < w.out_of_sample[0] && w.out_of_sample[0] <= w.out_of_sample[1]) {
            bail!("window must satisfy in_sample end < out_of_sample start <= end");
        }
        let b = self.import_binding(&req)?;
        let reg = self.data.registry();
        let benchmark = req.benchmark.clone().unwrap_or_else(|| reg.benchmark(&b.market));
        let ctx = qb_backtest::RunContext {
            window: req.window.clone(),
            benchmark: benchmark.clone(),
            execution: ExecutionConfig::preset(&b.market).with_overrides(&req.execution_overrides),
            cost_sensitivity_bps: req.cost_sensitivity_bps.clone(),
        };
        let spec = StrategySpec {
            subprocess: None,
            spec_version: None,
            timeframe: None,
            id: req.strategy_id.clone().unwrap_or_else(|| slug(&req.name)),
            name: req.name.clone(),
            parent_run_id: req.parent_run_id.clone(),
            change_note: req.change_note.clone(),
            signals: Vec::new(),
            portfolio: PortfolioConfig {
                overlay: vec![],
                scale: vec![],
                exit: vec![],
                direction: Some(Direction::LongOnly),
                selection: Some(SelectionRule::TopN { n: 0 }),
                filters: vec![],
                weighting: Some(WeightingScheme::Equal),
                rebalance: Some(RebalanceSchedule::Daily),
                rebalance_config: None,
                max_position_weight: 1.0,
                allow_leverage: Some(true),
                select: None,
                sizing: None,
                budget: None,
            },
            execution_overrides: req.execution_overrides.clone(),
            created_by: req.created_by.clone(),
        };
        let run_id = format!(
            "run_{}_{}",
            chrono::Utc::now().format("%Y%m%d_%H%M%S"),
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        );
        let mut output = match (&req.weights, &req.equity) {
            (Some(wt), None) => self.import_weights(wt, &b, &spec, &ctx, &run_id, req.report.clone())?,
            (None, Some(eq)) => self.import_equity(eq, &b, &spec, &ctx, &run_id, req.report.clone())?,
            _ => bail!("give exactly one of `weights` (daily target weights CSV) or `equity` (equity / return series CSV)"),
        };
        output.summary.universe_id = b.universe_id.clone();
        output.summary.source_id = b.source_id.clone();
        output.summary.snooping_guard.oos_access_count = 0;
        output.summary.snooping_guard.is_truly_unseen = false;
        self.store.save_run(&output.summary, &output.equity_curve, &output.trades)?;
        let _ = self.events_tx.send(EngineEvent::RunCompleted { run: output.summary.clone() });
        Ok(output.summary)
    }

    /// The market comes from the universe if given, else the source, else the default universe.
    fn import_binding(&self, req: &ImportRunRequest) -> Result<ImportBinding> {
        let reg = self.data.registry();
        let market = if let Some(u) = &req.universe_id {
            reg.universe(u)?.market.clone()
        } else if let Some(s) = &req.source_id {
            reg.source(s)?.market.clone()
        } else if let Some(u) = &self.config.workspace.default_universe {
            reg.universe(u)?.market.clone()
        } else {
            bail!("give universe_id or source_id so the import knows its market");
        };
        let source_id = match &req.source_id {
            Some(s) => s.clone(),
            None => reg.primary_source(&market)?,
        };
        let src_market = &reg.source(&source_id)?.market;
        if *src_market != market {
            bail!("import is in market {} but source '{}' is {}", market, source_id, src_market);
        }
        Ok(ImportBinding { universe_id: req.universe_id.clone().unwrap_or_default(), source_id, market })
    }

    fn import_weights(
        &self,
        wt: &ImportWeights,
        b: &ImportBinding,
        spec: &StrategySpec,
        ctx: &qb_backtest::RunContext,
        run_id: &str,
        report: Option<String>,
    ) -> Result<qb_backtest::BacktestOutput> {
        let table = read_table(&wt.path)?;
        let exclude: Vec<String> = wt.exclude.iter().map(|s| global_id(s, &b.market)).collect();
        let cols: Vec<(usize, String)> = table
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (i, global_id(c, &b.market)))
            .filter(|(_, id)| !exclude.contains(id))
            .collect();
        if cols.is_empty() {
            bail!("{}: no instrument columns left (header: date, {})", wt.path, table.columns.join(", "));
        }
        let scale = match &wt.scale {
            None => 1.0,
            Some(WeightScale::Factor(f)) => *f,
            Some(WeightScale::Named(n)) if n == "equal" => 1.0 / cols.len() as f64,
            Some(WeightScale::Named(n)) => bail!("weight scale '{}' is not known: use a number or \"equal\"", n),
        };

        // Every column must be an instrument the source has.
        let known: std::collections::HashSet<String> =
            self.data.instruments(&b.source_id)?.iter().map(|e| e.symbol.clone()).collect();
        let missing: Vec<&str> = cols.iter().filter(|(_, id)| !known.contains(id)).map(|(_, id)| id.as_str()).collect();
        if !missing.is_empty() {
            bail!(
                "source '{}' has no data for {} of the weight columns: {} (leave them out with `exclude`, or pick another source)",
                b.source_id,
                missing.len(),
                missing.join(", ")
            );
        }

        let symbols: Vec<String> = cols.iter().map(|(_, id)| id.clone()).collect();
        let start = shift_date(ctx.window.start(), 10)?;
        let panel = self.data.panel(
            &b.source_id,
            &UniverseSel::Symbols(symbols.clone()),
            Some(&start),
            Some(ctx.window.end()),
            std::slice::from_ref(&ctx.benchmark),
        )?;
        let (t_start, t_end) = qb_backtest::window_range(&panel, &ctx.window)?;
        let n = panel.n_symbols();
        let col_of: Vec<Option<usize>> = panel
            .symbols
            .iter()
            .map(|s| cols.iter().position(|(_, id)| id == s).map(|k| cols[k].0))
            .collect();

        // A row is the target decided at that day's close; days without a row keep the last target.
        let mut weights = vec![0.0_f64; panel.n_dates() * n];
        let mut current = vec![0.0_f64; n];
        let mut rows = table.rows.iter().peekable();
        let mut gross_max = 0.0_f64;
        let off_calendar = table
            .rows
            .iter()
            .filter(|(d, _)| {
                d.as_str() >= ctx.window.start()
                    && d.as_str() <= ctx.window.end()
                    && panel.bar_index_for_label(d).is_none()
            })
            .count();
        for t in 0..panel.n_dates() {
            let day = panel.bar_label(t);
            while let Some((d, vals)) = rows.peek() {
                if d > &day {
                    break;
                }
                for (s, col) in col_of.iter().enumerate() {
                    if let Some(c) = col {
                        let v = vals[*c];
                        current[s] = if v.is_finite() { v * scale } else { 0.0 };
                    }
                }
                rows.next();
            }
            if t < t_start || t > t_end {
                continue;
            }
            let gross: f64 = current.iter().map(|w| w.abs()).sum();
            gross_max = gross_max.max(gross);
            weights[t * n..(t + 1) * n].copy_from_slice(&current);
        }

        let mut warnings = vec![UNKNOWN_OOS.to_string()];
        if gross_max > 1.0 + 1e-6 {
            warnings.push(format!("gross exposure reaches {:.2}x: the imported weights use leverage", gross_max));
        }
        if off_calendar > 0 {
            warnings.push(format!("{} weight rows fall on days the source has no bar; they apply from the next trading day", off_calendar));
        }
        let origin = RunOrigin { kind: RunOriginKind::Weights, path: abs(&wt.path), report };
        let reason_at = |t: usize, s: usize| {
            let target = weights[t * n + s];
            if target != 0.0 {
                format!("导入目标仓位 {:.1}%", target * 100.0)
            } else {
                String::new()
            }
        };
        qb_backtest::run_from_weights_with_reason(&panel, &weights, &reason_at, spec, ctx, run_id, 0, warnings, Some(origin))
    }

    fn import_equity(
        &self,
        eq: &ImportEquity,
        b: &ImportBinding,
        spec: &StrategySpec,
        ctx: &qb_backtest::RunContext,
        run_id: &str,
        report: Option<String>,
    ) -> Result<qb_backtest::BacktestOutput> {
        let table = read_table(&eq.path)?;
        let c = table.columns.iter().position(|h| *h == eq.column).ok_or_else(|| {
            anyhow!("{} has no column '{}'; columns: {}", eq.path, eq.column, table.columns.join(", "))
        })?;
        let (start, end) = (ctx.window.start(), ctx.window.end());
        let mut dates = Vec::new();
        let mut equity = Vec::new();
        let mut level = 1.0_f64;
        for (d, vals) in &table.rows {
            if d.as_str() < start || d.as_str() > end || !vals[c].is_finite() {
                continue;
            }
            let v = match eq.values {
                EquityValues::Equity => vals[c],
                EquityValues::Returns => {
                    level *= 1.0 + vals[c];
                    level
                }
            };
            dates.push(d.clone());
            equity.push(v);
        }
        if dates.len() < 2 {
            bail!("{}: column '{}' has fewer than 2 values inside {}..{}", eq.path, eq.column, start, end);
        }
        if equity.iter().any(|v| *v <= 0.0) {
            bail!("{}: column '{}' has values <= 0; if they are daily returns, set values = \"returns\"", eq.path, eq.column);
        }

        // Benchmark close-to-close returns on the series' own dates.
        let mut warnings = vec![UNKNOWN_OOS.to_string(), "equity-only import: no positions, so no trades and no cost sensitivity".to_string()];
        let mut bench_returns = vec![0.0_f64; dates.len()];
        match self.data.panel(&b.source_id, &UniverseSel::Symbols(vec![ctx.benchmark.clone()]), Some(start), Some(end), &[]) {
            Ok(panel) => {
                let close: BTreeMap<String, f64> = (0..panel.n_dates())
                    .filter_map(|t| {
                        let v = panel.close[t * panel.n_symbols()];
                        v.is_finite().then(|| (panel.bar_label(t), v))
                    })
                    .collect();
                let mut prev: Option<f64> = None;
                for (i, d) in dates.iter().enumerate() {
                    let px = close
                        .range::<str, _>((Unbounded, Included(d.as_str())))
                        .next_back()
                        .map(|(_, v)| *v);
                    if let (Some(p0), Some(p1)) = (prev, px) {
                        bench_returns[i] = p1 / p0 - 1.0;
                    }
                    prev = px.or(prev);
                }
            }
            Err(e) => warnings.push(format!("benchmark {} could not be loaded from '{}': {}", ctx.benchmark, b.source_id, e)),
        }
        let origin = RunOrigin { kind: RunOriginKind::Equity, path: abs(&eq.path), report };
        qb_backtest::run_from_equity(&dates, &equity, &bench_returns, spec, ctx, &b.universe_id, &b.source_id, run_id, warnings, origin)
    }
}

/// A date column plus numeric columns, rows sorted by date.
struct Table {
    columns: Vec<String>,
    rows: Vec<(String, Vec<f64>)>,
}

fn read_table(path: &str) -> Result<Table> {
    let mut rdr = csv::Reader::from_path(path).with_context(|| format!("cannot read {}", path))?;
    let header: Vec<String> = rdr.headers()?.iter().map(|h| h.trim().to_string()).collect();
    let date_col = header
        .iter()
        .position(|h| matches!(h.to_ascii_lowercase().as_str(), "date" | "ts" | "time" | "datetime"))
        .unwrap_or(0);
    let columns: Vec<String> = header.iter().enumerate().filter(|(i, _)| *i != date_col).map(|(_, h)| h.clone()).collect();
    let mut rows = Vec::new();
    for (line, rec) in rdr.records().enumerate() {
        let rec = rec.with_context(|| format!("{} line {}", path, line + 2))?;
        let raw = rec.get(date_col).unwrap_or("").trim();
        let date = raw.get(..10).unwrap_or(raw).to_string();
        if chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_err() {
            bail!("{} line {}: '{}' is not a YYYY-MM-DD date (column '{}')", path, line + 2, raw, header[date_col]);
        }
        let vals: Vec<f64> = (0..header.len())
            .filter(|i| *i != date_col)
            .map(|i| rec.get(i).and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(f64::NAN))
            .collect();
        rows.push((date, vals));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Table { columns, rows })
}

fn global_id(code: &str, market: &str) -> String {
    if code.contains(':') { code.to_string() } else { format!("{}:{}", market, code) }
}

fn slug(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    let s = s.split('_').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("_");
    if s.is_empty() { "imported".into() } else { s }
}

fn abs(path: &str) -> String {
    std::path::absolute(Path::new(path)).map(|p| p.display().to_string()).unwrap_or_else(|_| path.to_string())
}
