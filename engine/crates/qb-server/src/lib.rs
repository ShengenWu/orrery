mod import;

use anyhow::{Result, anyhow, bail};
use axum::{
    Json, Router,
    extract::{
        Path as AxPath, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch, post},
};
use futures_util::{SinkExt, StreamExt};
use qb_data::{DataManager, Registry, SourceEntry, UniverseEntry, UniverseSel, WorkspaceConfig, sources::FactorPanel};
use qb_schema::{
    AnnotationSeverity, BacktestPreview, BacktestRequest, BacktestRunSummary, ChartAnnotation, ChartBundle, DateValuePoint,
    EngineEvent, ExecutionConfig, FactorCorrelation, FactorCorrelationRequest, FactorEvalRequest, ImportRunRequest, FactorEvaluation, FactorScope, FactorSpec, SourceInfo,
    SubSeries, UiContext, UiFocusCommand, UniverseInfo, Verdict, WorkspaceInfo,
};
use qb_store::Store;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;

/// Calendar days of history loaded before a window so rolling factors (up to ~250 bars) are warm on day one.
const WARMUP_DAYS: i64 = 400;

pub struct EngineState {
    pub workspace_root: PathBuf,
    pub config: WorkspaceConfig,
    pub data: DataManager,
    pub store: Store,
    pub ui_context: RwLock<UiContext>,
    pub events_tx: broadcast::Sender<EngineEvent>,
}

/// Universe, source and market a request resolved to.
#[derive(Debug, Clone)]
pub struct Binding {
    pub universe_id: String,
    pub source_id: String,
    pub market: String,
}

fn shift_date(date: &str, days: i64) -> Result<String> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| anyhow!("'{}' is not a YYYY-MM-DD date", date))?;
    Ok((d - chrono::Duration::days(days)).format("%Y-%m-%d").to_string())
}

impl EngineState {
    pub fn load(workspace_root: &Path) -> Result<Arc<Self>> {
        Self::load_with_registry(workspace_root, &qb_data::default_registry_path())
    }

    pub fn load_with_registry(workspace_root: &Path, registry_path: &Path) -> Result<Arc<Self>> {
        let config = WorkspaceConfig::load(workspace_root)?;
        let state_dir = config.state_dir_path(workspace_root);
        let store = Store::open(&state_dir)?;
        let data = DataManager::open(registry_path)?;
        if let Some(u) = &config.workspace.default_universe {
            if data.registry().universes.get(u).is_none() {
                tracing::warn!("default_universe '{}' is not registered in {}", u, registry_path.display());
            }
        }
        let (events_tx, _) = broadcast::channel(256);
        Ok(Arc::new(Self {
            workspace_root: workspace_root.to_path_buf(),
            config,
            data,
            store,
            ui_context: RwLock::new(UiContext {
                active_tab: "overview".into(),
                updated_at: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            }),
            events_tx,
        }))
    }

    pub fn workspace_info(&self) -> WorkspaceInfo {
        let reg = self.data.registry();
        WorkspaceInfo {
            name: self.config.workspace.name.clone(),
            root_dir: self.workspace_root.display().to_string(),
            base_currency: self.config.workspace.base_currency.clone(),
            default_universe: self.config.workspace.default_universe.clone(),
            registry_path: self.data.registry_path().display().to_string(),
            sources: reg.sources.keys().filter_map(|id| self.data.source_info(id, false).ok()).collect(),
            universes: self.universes(&reg),
            markets: reg.market_infos(),
        }
    }

    pub fn sources(&self, probe: bool) -> Vec<SourceInfo> {
        let reg = self.data.registry();
        reg.sources.keys().filter_map(|id| self.data.source_info(id, probe).ok()).collect()
    }

    pub fn universes(&self, reg: &Registry) -> Vec<UniverseInfo> {
        reg.universes.iter().map(|(id, u)| reg.universe_info(id, u)).collect()
    }

    /// Fill in defaults: the workspace's default universe, and the universe market's primary source.
    pub fn bind(&self, universe_id: Option<&str>, source_id: Option<&str>) -> Result<Binding> {
        let reg = self.data.registry();
        let universe_id = match universe_id.or(self.config.workspace.default_universe.as_deref()) {
            Some(u) => u.to_string(),
            None => bail!("no universe given and quant-bench.toml has no [workspace] default_universe; registered universes: {}",
                reg.universes.keys().cloned().collect::<Vec<_>>().join(", ")),
        };
        let market = reg.universe(&universe_id)?.market.clone();
        let source_id = match source_id {
            Some(s) => s.to_string(),
            None => reg.primary_source(&market)?,
        };
        let src_market = &reg.source(&source_id)?.market;
        if *src_market != market {
            bail!("universe '{}' is in market {} but source '{}' is {}", universe_id, market, source_id, src_market);
        }
        Ok(Binding { universe_id, source_id, market })
    }

    fn factor(&self, id: &str) -> Result<FactorSpec> {
        let mut f = self.store.get_factor(id)?.ok_or_else(|| anyhow!("factor '{}' is not registered", id))?;
        if f.scope.is_none() {
            let _ = qb_factor::enrich_factor(&mut f, &self.workspace_root);
        }
        Ok(f)
    }

    pub fn list_factors(&self) -> Result<Vec<FactorSpec>> {
        let mut list = self.store.list_factors()?;
        for f in &mut list {
            if f.scope.is_none() {
                let _ = qb_factor::enrich_factor(f, &self.workspace_root);
            }
        }
        Ok(list)
    }

    pub fn register_factor(&self, mut spec: FactorSpec) -> Result<FactorSpec> {
        qb_factor::enrich_factor(&mut spec, &self.workspace_root)?;
        self.store.upsert_factor(&spec)?;
        let _ = self.events_tx.send(EngineEvent::FactorRegistered { factor: spec.clone() });
        Ok(spec)
    }

    pub fn evaluate_factor(&self, factor_id: &str, req: &FactorEvalRequest) -> Result<FactorEvaluation> {
        let b = self.bind(req.universe_id.as_deref(), req.source_id.as_deref())?;
        let factor = self.factor(factor_id)?;
        let (start, end) = match &req.window {
            Some([s, e]) => (Some(shift_date(s, WARMUP_DAYS)?), Some(e.clone())),
            None => (None, None),
        };
        let panel = self.data.factor_panel(&b.source_id, &UniverseSel::Registered(b.universe_id.clone()), start.as_deref(), end.as_deref(), &[], &factor.requires)?;
        let mat = self.compute_factor(&panel, &factor)?;
        let window = match &req.window {
            Some(w) => w.clone(),
            None => [panel.dates.first().cloned().unwrap_or_default(), panel.dates.last().cloned().unwrap_or_default()],
        };
        qb_factor::evaluate_factor(&panel, &mat, factor_id, req.forward_days, req.quantiles, [&window[0], &window[1]])
    }

    pub fn factor_correlation(&self, req: &FactorCorrelationRequest) -> Result<FactorCorrelation> {
        let b = self.bind(req.universe_id.as_deref(), req.source_id.as_deref())?;
        let (start, end) = match &req.window {
            Some([s, e]) => (Some(shift_date(s, WARMUP_DAYS)?), Some(e.clone())),
            None => (None, None),
        };
        let factors: Vec<FactorSpec> = req.factor_ids.iter().map(|id| self.factor(id)).collect::<Result<_>>()?;
        let fields: Vec<String> = factors.iter().flat_map(|f| f.requires.iter().cloned()).collect();
        let panel = self.data.factor_panel(&b.source_id, &UniverseSel::Registered(b.universe_id.clone()), start.as_deref(), end.as_deref(), &[], &fields)?;
        let mut mats = Vec::new();
        for f in &factors {
            mats.push((f.id.clone(), self.compute_factor(&panel, f)?));
        }
        let window = match &req.window {
            Some(w) => w.clone(),
            None => [panel.dates.first().cloned().unwrap_or_default(), panel.dates.last().cloned().unwrap_or_default()],
        };
        let mats: Vec<_> = mats.iter().map(|(id, mat)| (id.clone(), mat.as_slice())).collect();
        qb_factor::factor_correlation(&panel, &mats, req.forward_days, [&window[0], &window[1]], &b.universe_id)
    }

    fn compute_factor(&self, panel: &FactorPanel, factor: &FactorSpec) -> Result<Arc<Vec<f64>>> {
        qb_factor::compute_factor_cached(self.data.factor_cache(), panel, factor, &self.workspace_root)
    }

    fn factor_matrices(&self, panel: &FactorPanel, ids: impl Iterator<Item = String>) -> Result<HashMap<String, Arc<Vec<f64>>>> {
        let mut out = HashMap::new();
        for id in ids {
            if out.contains_key(&id) {
                continue;
            }
            let f = self.factor(&id)?;
            out.insert(id, self.compute_factor(panel, &f)?);
        }
        Ok(out)
    }

    fn simulate_request(&self, req: &BacktestRequest, run_id: &str, persist_oos_count: bool) -> Result<qb_backtest::BacktestOutput> {
        let b = self.bind(req.universe_id.as_deref(), req.source_id.as_deref())?;
        let reg = self.data.registry();
        let benchmark = req.benchmark.clone().unwrap_or_else(|| reg.benchmark(&b.market));
        if !benchmark.starts_with(&format!("{}:", b.market)) {
            bail!("benchmark '{}' must be a global id in market {} (e.g. {})", benchmark, b.market, reg.benchmark(&b.market));
        }
        let w = &req.window;
        if w.in_sample[0].is_empty() || w.in_sample[1].is_empty() || w.in_sample[0] > w.in_sample[1] {
            bail!("window must satisfy in_sample start <= end");
        }
        if w.has_oos() && !(w.in_sample[1] < w.out_of_sample[0] && w.out_of_sample[0] <= w.out_of_sample[1]) {
            bail!("window must satisfy in_sample end < out_of_sample start <= end");
        }
        let start = shift_date(w.start(), WARMUP_DAYS)?;
        let mut fields: Vec<String> = Vec::new();
        for sig in &req.strategy.signals {
            fields.extend(self.factor(&sig.factor_id)?.requires);
        }
        let panel = self.data.factor_panel(
            &b.source_id,
            &UniverseSel::Registered(b.universe_id.clone()),
            Some(&start),
            Some(w.end()),
            std::slice::from_ref(&benchmark),
            &fields,
        )?;
        let factor_mats = self.factor_matrices(&panel, req.strategy.signals.iter().map(|s| s.factor_id.clone()))?;
        let ctx = qb_backtest::RunContext {
            window: req.window.clone(),
            benchmark,
            execution: ExecutionConfig::preset(&b.market).with_overrides(&req.strategy.execution_overrides),
            cost_sensitivity_bps: req.cost_sensitivity_bps.clone(),
        };
        let oos_count = if persist_oos_count && w.has_oos() {
            self.store.increment_oos_access(&b.universe_id, &b.source_id, &w.out_of_sample[0], &w.out_of_sample[1])?
        } else {
            0
        };
        let factor_mats = factor_mats.iter().map(|(id, mat)| (id.clone(), mat.as_slice())).collect();
        qb_backtest::run_backtest(&panel, &factor_mats, &req.strategy, &ctx, run_id, oos_count)
    }

    pub fn execute_backtest(&self, req: BacktestRequest) -> Result<BacktestRunSummary> {
        let run_id = format!(
            "run_{}_{}",
            chrono::Utc::now().format("%Y%m%d_%H%M%S"),
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        );
        let output = self.simulate_request(&req, &run_id, true)?;
        self.store.save_run(&output.summary, &output.equity_curve, &output.trades)?;
        let _ = self.events_tx.send(EngineEvent::RunCompleted { run: output.summary.clone() });
        Ok(output.summary)
    }

    /// Run a backtest in memory without saving to SQLite or incrementing counters (for UI Live Sandbox).
    pub fn preview_backtest(&self, req: BacktestRequest) -> Result<BacktestPreview> {
        let output = self.simulate_request(&req, "preview", false)?;
        Ok(BacktestPreview {
            summary: output.summary,
            equity_curve: output.equity_curve,
        })
    }

    /// K-line payload for one instrument. The source defaults to the run's source, else the market's primary source.
    pub fn build_chart_bundle(
        &self,
        instrument_id: &str,
        source_id: Option<&str>,
        universe_id: Option<&str>,
        run_id: Option<&str>,
        factor_id: Option<&str>,
    ) -> Result<ChartBundle> {
        let sym = instrument_id.to_string();
        let (market, _) = sym.split_once(':').ok_or_else(|| anyhow!("instrument id '{}' must look like 'US:SPY'", sym))?;
        let run = match run_id {
            Some(r) => self.store.get_run(r)?,
            None => None,
        };
        let reg = self.data.registry();
        let source_id = match (source_id, &run) {
            (Some(s), _) => s.to_string(),
            (None, Some(r)) if !r.source_id.is_empty() => r.source_id.clone(),
            _ => reg.primary_source(market)?,
        };
        let src_entry = reg.source(&source_id)?;
        let frequency = src_entry.frequency.clone();
        let timezone = src_entry.timezone.clone();
        let intraday = frequency != "1d";
        // Intraday sources: the latest bars only (runs, trades and factors are daily).
        let (panel, candles) = if intraday {
            (None, self.data.intraday_candles(&source_id, &sym)?)
        } else {
            let p = self.data.factor_panel(&source_id, &UniverseSel::Symbols(vec![sym.clone()]), None, None, &[], &[])?;
            let c = p.symbol_candles(&sym)?;
            (Some(p), c)
        };
        let trades = match run_id {
            Some(rid) if !intraday => self.store.query_trades(rid, Some(&sym), None, None, 2000)?,
            _ => Vec::new(),
        };
        let annotations = self.store.list_annotations(Some(&sym), run_id)?;

        // Overlays: 20d & 60d simple moving averages on close for context
        let mut overlays = Vec::new();
        for win in [20usize, 60usize] {
            let mut pts = Vec::new();
            for i in (win.saturating_sub(1))..candles.len() {
                if i + 1 < win {
                    continue;
                }
                let avg = candles[i + 1 - win..=i].iter().map(|c| c.close).sum::<f64>() / win as f64;
                pts.push(DateValuePoint { date: candles[i].time.clone(), value: avg });
            }
            overlays.push(SubSeries { id: format!("sma_{}", win), name: format!("SMA {}", win), points: pts });
        }

        // Optional factor sub-series: time-series factors run on this instrument alone,
        // cross-sectional ones on a universe (given, the run's, or the workspace default).
        let mut sub_series = Vec::new();
        if let (Some(fid), Some(panel)) = (factor_id, panel.as_ref()) {
            let f = self.factor(fid)?;
            let fpanel = if f.scope == Some(FactorScope::TimeSeries) {
                if f.requires.iter().all(|r| qb_data::panel::is_bar_field(r)) {
                    panel.clone()
                } else {
                    self.data.factor_panel(&source_id, &UniverseSel::Symbols(vec![sym.clone()]), None, None, &[], &f.requires)?
                }
            } else {
                let uid = universe_id
                    .map(str::to_string)
                    .or_else(|| run.as_ref().map(|r| r.universe_id.clone()).filter(|u| !u.is_empty()))
                    .or_else(|| self.config.workspace.default_universe.clone())
                    .ok_or_else(|| anyhow!("factor '{}' is cross-sectional: pass a universe", fid))?;
                self.data.factor_panel(&source_id, &UniverseSel::Registered(uid), None, None, std::slice::from_ref(&sym), &f.requires)?
            };
            let mat = self.compute_factor(&fpanel, &f)?;
            if let Some(&s_idx) = fpanel.symbol_to_idx.get(&sym) {
                let n = fpanel.n_symbols();
                let points = fpanel
                    .dates
                    .iter()
                    .enumerate()
                    .filter_map(|(t, d)| {
                        let v = mat[t * n + s_idx];
                        v.is_finite().then(|| DateValuePoint { date: d.clone(), value: v })
                    })
                    .collect();
                sub_series.push(SubSeries { id: f.id, name: f.name, points });
            }
        }

        Ok(ChartBundle {
            source_id,
            frequency,
            timezone,
            symbol: sym,
            run_id: run_id.map(str::to_string),
            candles,
            trades,
            annotations,
            overlays,
            sub_series,
        })
    }
}

/// Run blocking engine work (adapter IO, panel building, backtests) off the async runtime.
async fn blocking<T: Send + 'static>(
    st: &Arc<EngineState>,
    f: impl FnOnce(&EngineState) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let st = st.clone();
    tokio::task::spawn_blocking(move || f(&st))
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::BAD_REQUEST, format!("{:#}", e)))
}

pub fn build_router(state: Arc<EngineState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/workspace", get(get_workspace))
        .route("/api/v1/schemas", get(get_schemas))
        .route("/api/v1/sources", get(list_sources).post(register_source))
        .route("/api/v1/sources/{id}", get(get_source).delete(remove_source))
        .route("/api/v1/sources/{id}/validate", post(validate_source))
        .route("/api/v1/sources/{id}/instruments", get(list_instruments))
        .route("/api/v1/universes", get(list_universes).post(register_universe))
        .route("/api/v1/universes/{id}", axum::routing::delete(remove_universe))
        .route("/api/v1/registry/reload", post(reload_registry))
        .route("/api/v1/cache", get(get_read_cache).delete(clear_read_cache))
        .route("/api/v1/factors", get(list_factors).post(register_factor))
        .route("/api/v1/factors/{id}/evaluate", post(evaluate_factor_handler))
        .route("/api/v1/factors/correlation", post(factor_correlation_handler))
        .route("/api/v1/runs", get(list_runs).post(run_backtest_handler))
        .route("/api/v1/runs/preview", post(preview_backtest_handler))
        .route("/api/v1/runs/import", post(import_run_handler))
        .route("/api/v1/runs/{run_id}", get(get_run_handler))
        .route("/api/v1/runs/{run_id}/equity", get(get_equity_handler))
        .route("/api/v1/runs/{run_id}/trades", get(get_trades_handler))
        .route("/api/v1/runs/{run_id}/verdict", patch(update_verdict_handler))
        .route("/api/v1/chart/{instrument_id}", get(get_chart_handler))
        .route("/api/v1/annotations", get(list_annotations_handler).post(add_annotation_handler))
        .route("/api/v1/ui/context", get(get_ui_context).post(set_ui_context))
        .route("/api/v1/ui/focus", post(post_ui_focus))
        .route("/ws/events", get(ws_events_handler))
        .layer(axum::middleware::from_fn_with_state(state.clone(), agent_activity))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

/// Requests made by the MCP server carry `x-qb-agent-tool`; announce start and end so the app
/// can show that an Agent is working.
async fn agent_activity(
    State(st): State<Arc<EngineState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let tool = req
        .headers()
        .get("x-qb-agent-tool")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    if let Some(t) = &tool {
        let _ = st.events_tx.send(EngineEvent::AgentActivity { tool: t.clone(), active: true });
    }
    let resp = next.run(req).await;
    if let Some(t) = tool {
        let _ = st.events_tx.send(EngineEvent::AgentActivity { tool: t, active: false });
    }
    resp
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn err_resp(code: StatusCode, msg: impl ToString) -> ApiError {
    (code, Json(serde_json::json!({ "error": msg.to_string() })))
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "engine": "quant-bench-engine", "version": "0.2.0" }))
}

async fn get_workspace(State(st): State<Arc<EngineState>>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, |st| Ok(st.workspace_info())).await?))
}

async fn get_schemas() -> impl IntoResponse {
    Json(qb_schema::export_all_schemas())
}

#[derive(Deserialize)]
struct ProbeQuery {
    /// Start adapters that are not running yet to report fields and coverage (default true).
    probe: Option<bool>,
}

async fn list_sources(State(st): State<Arc<EngineState>>, Query(q): Query<ProbeQuery>) -> Result<impl IntoResponse, ApiError> {
    let probe = q.probe.unwrap_or(true);
    Ok(Json(blocking(&st, move |st| Ok(st.sources(probe))).await?))
}

async fn get_source(State(st): State<Arc<EngineState>>, AxPath(id): AxPath<String>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, move |st| st.data.source_info(&id, true)).await?))
}

#[derive(Deserialize)]
struct RegisterSourceReq {
    id: String,
    #[serde(flatten)]
    entry: SourceEntry,
    /// Keep the registration even if the sample check fails (default false: roll back).
    #[serde(default)]
    force: bool,
}

async fn register_source(State(st): State<Arc<EngineState>>, Json(req): Json<RegisterSourceReq>) -> Result<impl IntoResponse, ApiError> {
    let report = blocking(&st, move |st| {
        let previous = st.data.registry().sources.get(&req.id).cloned();
        let id = req.id.clone();
        st.data.update_registry(|r| {
            r.sources.insert(id.clone(), req.entry.clone());
            Ok(())
        })?;
        let report = st.data.validate_source(&id, None);
        if !report.ok && !req.force {
            st.data.update_registry(|r| {
                match previous {
                    Some(p) => r.sources.insert(id.clone(), p),
                    None => r.sources.remove(&id),
                };
                Ok(())
            })?;
        }
        Ok(report)
    })
    .await?;
    let code = if report.ok { StatusCode::CREATED } else { StatusCode::UNPROCESSABLE_ENTITY };
    Ok((code, Json(report)))
}

async fn remove_source(State(st): State<Arc<EngineState>>, AxPath(id): AxPath<String>) -> Result<impl IntoResponse, ApiError> {
    blocking(&st, move |st| {
        st.data.update_registry(|r| {
            if r.sources.remove(&id).is_none() {
                bail!("source '{}' is not registered", id);
            }
            r.markets.values_mut().for_each(|m| {
                if m.primary_source.as_deref() == Some(id.as_str()) {
                    m.primary_source = None;
                }
            });
            Ok(())
        })
    })
    .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize, Default)]
struct ValidateReq {
    #[serde(default)]
    symbols: Option<Vec<String>>,
}

async fn validate_source(
    State(st): State<Arc<EngineState>>,
    AxPath(id): AxPath<String>,
    body: Option<Json<ValidateReq>>,
) -> Result<impl IntoResponse, ApiError> {
    let syms = body.map(|b| b.0).unwrap_or_default().symbols;
    Ok(Json(blocking(&st, move |st| Ok(st.data.validate_source(&id, syms.as_deref()))).await?))
}

#[derive(Deserialize)]
struct InstrumentQuery {
    q: Option<String>,
    limit: Option<usize>,
}

async fn list_instruments(
    State(st): State<Arc<EngineState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<InstrumentQuery>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, move |st| st.data.list_instruments(&id, q.q.as_deref(), q.limit.unwrap_or(200))).await?))
}

async fn list_universes(State(st): State<Arc<EngineState>>) -> impl IntoResponse {
    let reg = st.data.registry();
    Json(st.universes(&reg))
}

#[derive(Deserialize)]
struct RegisterUniverseReq {
    id: String,
    #[serde(flatten)]
    entry: UniverseEntry,
}

async fn register_universe(State(st): State<Arc<EngineState>>, Json(req): Json<RegisterUniverseReq>) -> Result<impl IntoResponse, ApiError> {
    let info = blocking(&st, move |st| {
        let reg = st.data.update_registry(|r| {
            r.universes.insert(req.id.clone(), req.entry.clone());
            Ok(())
        })?;
        Ok(reg.universe_info(&req.id, &req.entry))
    })
    .await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn remove_universe(State(st): State<Arc<EngineState>>, AxPath(id): AxPath<String>) -> Result<impl IntoResponse, ApiError> {
    blocking(&st, move |st| {
        st.data.update_registry(|r| {
            if r.universes.remove(&id).is_none() {
                bail!("universe '{}' is not registered", id);
            }
            Ok(())
        })
    })
    .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn reload_registry(State(st): State<Arc<EngineState>>) -> Result<impl IntoResponse, ApiError> {
    blocking(&st, |st| st.data.reload()).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn list_factors(State(st): State<Arc<EngineState>>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, |st| st.list_factors()).await?))
}

async fn register_factor(State(st): State<Arc<EngineState>>, Json(spec): Json<FactorSpec>) -> Result<impl IntoResponse, ApiError> {
    let spec = blocking(&st, move |st| st.register_factor(spec)).await?;
    Ok((StatusCode::CREATED, Json(spec)))
}

async fn get_read_cache(State(st): State<Arc<EngineState>>) -> Json<qb_data::CacheStats> {
    Json(st.data.read_cache_stats())
}

async fn clear_read_cache(State(st): State<Arc<EngineState>>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, move |st| st.data.clear_read_cache()).await?))
}

async fn factor_correlation_handler(
    State(st): State<Arc<EngineState>>,
    Json(req): Json<FactorCorrelationRequest>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, move |st| st.factor_correlation(&req)).await?))
}

async fn evaluate_factor_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(id): AxPath<String>,
    body: Option<Json<FactorEvalRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let req = FactorEvalRequest {
        forward_days: if req.forward_days == 0 { 5 } else { req.forward_days },
        quantiles: if req.quantiles == 0 { 5 } else { req.quantiles },
        ..req
    };
    Ok(Json(blocking(&st, move |st| st.evaluate_factor(&id, &req)).await?))
}

async fn list_runs(State(st): State<Arc<EngineState>>) -> Result<impl IntoResponse, ApiError> {
    let runs = st.store.list_runs().map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(runs))
}

async fn import_run_handler(State(st): State<Arc<EngineState>>, Json(req): Json<ImportRunRequest>) -> Result<impl IntoResponse, ApiError> {
    let summary = blocking(&st, move |st| st.import_run(req)).await?;
    Ok(Json(summary))
}

async fn run_backtest_handler(State(st): State<Arc<EngineState>>, Json(req): Json<BacktestRequest>) -> Result<impl IntoResponse, ApiError> {
    let summary = blocking(&st, move |st| st.execute_backtest(req)).await?;
    Ok((StatusCode::CREATED, Json(summary)))
}

async fn preview_backtest_handler(State(st): State<Arc<EngineState>>, Json(req): Json<BacktestRequest>) -> Result<impl IntoResponse, ApiError> {
    let preview = blocking(&st, move |st| st.preview_backtest(req)).await?;
    Ok(Json(preview))
}

async fn get_run_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(run_id): AxPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    match st.store.get_run(&run_id).map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))? {
        Some(r) => Ok(Json(r)),
        None => Err(err_resp(StatusCode::NOT_FOUND, "run not found")),
    }
}

async fn get_equity_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(run_id): AxPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let eq = st.store.get_equity_curve(&run_id).map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(eq))
}

#[derive(Deserialize)]
struct TradesQuery {
    symbol: Option<String>,
    year: Option<i32>,
    sort_by: Option<String>,
    limit: Option<usize>,
}

async fn get_trades_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(run_id): AxPath<String>,
    Query(q): Query<TradesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let trades = st
        .store
        .query_trades(
            &run_id,
            q.symbol.as_deref(),
            q.year,
            q.sort_by.as_deref(),
            q.limit.unwrap_or(500),
        )
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(trades))
}

#[derive(Deserialize)]
struct VerdictReq {
    verdict: Verdict,
    #[serde(default)]
    reason: String,
}

async fn update_verdict_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(run_id): AxPath<String>,
    Json(req): Json<VerdictReq>,
) -> Result<impl IntoResponse, ApiError> {
    match st
        .store
        .update_verdict(&run_id, req.verdict, &req.reason)
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
    {
        Some(run) => {
            let _ = st.events_tx.send(EngineEvent::VerdictUpdated {
                run_id,
                verdict: req.verdict,
                reason: req.reason,
            });
            Ok(Json(run))
        }
        None => Err(err_resp(StatusCode::NOT_FOUND, "run not found")),
    }
}

#[derive(Deserialize)]
struct ChartQuery {
    source: Option<String>,
    universe: Option<String>,
    run_id: Option<String>,
    factor_id: Option<String>,
}

async fn get_chart_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(instrument_id): AxPath<String>,
    Query(q): Query<ChartQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let bundle = blocking(&st, move |st| {
        st.build_chart_bundle(&instrument_id, q.source.as_deref(), q.universe.as_deref(), q.run_id.as_deref(), q.factor_id.as_deref())
    })
    .await?;
    Ok(Json(bundle))
}

#[derive(Deserialize)]
struct AnnQuery {
    symbol: Option<String>,
    run_id: Option<String>,
}

async fn list_annotations_handler(
    State(st): State<Arc<EngineState>>,
    Query(q): Query<AnnQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let list = st
        .store
        .list_annotations(q.symbol.as_deref(), q.run_id.as_deref())
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(list))
}

#[derive(Deserialize)]
struct AddAnnotationReq {
    run_id: Option<String>,
    symbol: String,
    time: String,
    #[serde(default = "default_author")]
    author: String,
    #[serde(default = "default_sev")]
    severity: AnnotationSeverity,
    title: String,
    #[serde(default)]
    body: String,
}
fn default_author() -> String { "agent".into() }
fn default_sev() -> AnnotationSeverity { AnnotationSeverity::Info }

async fn add_annotation_handler(
    State(st): State<Arc<EngineState>>,
    Json(req): Json<AddAnnotationReq>,
) -> Result<impl IntoResponse, ApiError> {
    let ann = ChartAnnotation {
        id: format!("ann_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
        run_id: req.run_id,
        symbol: req.symbol.clone(),
        time: req.time,
        author: req.author,
        severity: req.severity,
        title: req.title,
        body: req.body,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    st.store
        .add_annotation(&ann)
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let _ = st.events_tx.send(EngineEvent::AnnotationAdded { annotation: ann.clone() });
    Ok((StatusCode::CREATED, Json(ann)))
}

async fn get_ui_context(State(st): State<Arc<EngineState>>) -> impl IntoResponse {
    let ctx = st.ui_context.read().unwrap().clone();
    Json(ctx)
}

async fn set_ui_context(
    State(st): State<Arc<EngineState>>,
    Json(mut ctx): Json<UiContext>,
) -> impl IntoResponse {
    ctx.updated_at = chrono::Utc::now().to_rfc3339();
    *st.ui_context.write().unwrap() = ctx.clone();
    let _ = st.events_tx.send(EngineEvent::UiContextUpdated { context: ctx.clone() });
    Json(ctx)
}

async fn post_ui_focus(
    State(st): State<Arc<EngineState>>,
    Json(cmd): Json<UiFocusCommand>,
) -> impl IntoResponse {
    let _ = st.events_tx.send(EngineEvent::UiFocus { command: cmd.clone() });
    Json(serde_json::json!({ "ok": true, "dispatched": cmd }))
}

async fn ws_events_handler(
    ws: WebSocketUpgrade,
    State(st): State<Arc<EngineState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, st))
}

async fn handle_ws(socket: WebSocket, st: Arc<EngineState>) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = st.events_tx.subscribe();

    let send_task = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let Ok(txt) = serde_json::to_string(&ev) {
                if sender.send(Message::Text(txt.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Text(txt) = msg {
            if let Ok(mut ctx) = serde_json::from_str::<UiContext>(&txt) {
                ctx.updated_at = chrono::Utc::now().to_rfc3339();
                *st.ui_context.write().unwrap() = ctx.clone();
                let _ = st.events_tx.send(EngineEvent::UiContextUpdated { context: ctx });
            }
        }
    }
    send_task.abort();
}
