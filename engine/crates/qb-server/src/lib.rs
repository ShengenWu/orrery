mod classic;
mod segments;
mod labels;
mod alpaca;
mod probe;
mod factor_check;
mod analytics;
mod bars;
mod datasets;
mod error_codes;
mod evidence;
mod horizons;
mod import;
mod panel;
mod research;
mod subprocess;
mod sweep;

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Datelike, Days, NaiveDate};
use axum::{
    Json, Router,
    extract::{
        Path as AxPath, Query, State, WebSocketUpgrade,
        rejection::JsonRejection,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use futures_util::{SinkExt, StreamExt};
use qb_backtest::{BacktestCancelled, ResolvedStrategy, resolve_strategy, resolve_timeframe};
use qb_data::{DataManager, MarketPanel, Registry, SourceEntry, Timeframe, UniverseEntry, UniverseKind, UniverseSel, WorkspaceConfig};
use qb_data::panel::{bar_window_bounds, bar_window_start_date};
use qb_data::sources::{ArtifactVersion, DividendWarning, FactorPanel, PanelLoadError, ResolvedEvents, builder_for_source};
use qb_dsl::{IntradayKey, IntradayRef};
use qb_schema::{
    Actor, AnnotationSeverity, BacktestPreview, BacktestRequest, BacktestRunSummary, BarsRequest, ChartAnnotation, ChartBundle, ChartValuePoint,
    EngineEvent, ExecutionConfig, ExitRule, FactorCorrelation, FactorCorrelationRequest, FactorEvalRequest, ImportRunRequest, FactorEvaluation, FactorScope, FactorSpec, SourceInfo, StrategySpec,
    FactorEvalRecord, ImpactModel, RuleOrderSpec, RunPurpose, SelectSpec,
    SubSeries, UiContext, UiFocusCommand, UniverseInfo, Verdict, WorkspaceInfo,
};
use qb_store::{OosAccessKind, OosBudgetExceeded, Store};
use research::RequestActor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{broadcast, watch};
use tower_http::cors::CorsLayer;

/// Calendar days of history loaded before a window so rolling factors (up to ~250 bars) are warm on day one.
const WARMUP_DAYS: i64 = 400;
const PREVIEW_SESSION_LIMIT: usize = 256;
const PREVIEW_SESSION_HEADER: &str = "x-qb-preview-session";
const PREVIEW_GEN_HEADER: &str = "x-qb-preview-gen";
const TOTAL_COUNT_HEADER: &str = "x-total-count";
const FACTOR_EVAL_SCOPE_VERSION: u32 = 3;

#[derive(Default)]
struct PreviewSessions {
    sessions: HashMap<Vec<u8>, PreviewSession>,
    tick: u128,
}

struct PreviewSession {
    latest: Arc<AtomicU64>,
    last_tick: u128,
}

#[derive(Clone)]
struct PreviewTicket {
    latest: Arc<AtomicU64>,
    generation: u64,
}

impl PreviewTicket {
    fn is_cancelled(&self) -> bool {
        self.latest.load(Ordering::Relaxed) != self.generation
    }
}

impl PreviewSessions {
    fn begin(&mut self, session: &[u8], generation: u64) -> Result<PreviewTicket, BacktestCancelled> {
        self.tick += 1;
        let latest = if let Some(entry) = self.sessions.get_mut(session) {
            entry.last_tick = self.tick;
            if generation <= entry.latest.load(Ordering::Relaxed) {
                return Err(BacktestCancelled);
            }
            entry.latest.store(generation, Ordering::Relaxed);
            entry.latest.clone()
        } else {
            if self.sessions.len() == PREVIEW_SESSION_LIMIT {
                let oldest = self.sessions.iter()
                    .min_by_key(|(_, entry)| entry.last_tick)
                    .map(|(key, _)| key.clone())
                    .unwrap();
                self.sessions.remove(&oldest);
            }
            let latest = Arc::new(AtomicU64::new(generation));
            self.sessions.insert(session.to_vec(), PreviewSession {
                latest: latest.clone(),
                last_tick: self.tick,
            });
            latest
        };
        Ok(PreviewTicket { latest, generation })
    }
}

pub struct EngineState {
    alpaca: alpaca::RefreshService,
    pub workspace_root: PathBuf,
    pub config: WorkspaceConfig,
    pub data: DataManager,
    pub store: Store,
    pub ui_context: RwLock<UiContext>,
    pub events_tx: broadcast::Sender<EngineEvent>,
    shutdown_tx: watch::Sender<bool>,
    preview_sessions: Mutex<PreviewSessions>,
    active_sweeps: Mutex<HashMap<String, Arc<AtomicBool>>>,
    sweeps_in_flight: AtomicUsize,
    factor_eval_light_publish: Mutex<()>,
}

/// Universe, source and market a request resolved to.
#[derive(Debug, Clone)]
pub struct Binding {
    pub universe_id: String,
    pub source_id: String,
    pub market: String,
}

#[derive(Serialize)]
struct FactorEvalLightKey<'a> {
    format: &'static str,
    version: u32,
    factor_id: &'a str,
    factor: &'a FactorSpec,
    artifact: Option<ArtifactVersion>,
    source: String,
    timeframe: Option<Timeframe>,
    universe_id: &'a str,
    universe: &'a UniverseEntry,
    membership: Option<String>,
    datasets: BTreeMap<String, String>,
    events: Vec<(&'a str, String)>,
    window: &'a Option<[String; 2]>,
    forward_days: usize,
    quantiles: usize,
    hypothesis_id: Option<&'a str>,
    origin: Actor,
    coarse: Vec<Timeframe>,
    intraday: Vec<&'a str>,
}

struct PreparedBacktest {
    binding: Binding,
    timeframe: Timeframe,
    strategy: Arc<ResolvedStrategy>,
    actor: Option<Actor>,
    generation: Arc<()>,
    expressions: Arc<RuleExpressions>,
    inputs: Option<BacktestInputs>,
    warmup: sweep::Warmup,
    cut: Option<sweep::SweepCut>,
    shared: Option<Arc<sweep::SharedPanels>>,
}

#[derive(Clone)]
struct BacktestInputs {
    benchmark: String,
    fields: Vec<String>,
    extra_symbols: Vec<String>,
    references: BTreeSet<String>,
    auxiliary_fields: BTreeSet<String>,
    intraday_fields: BTreeSet<String>,
    uses_lifecycle: bool,
    signal_factors: Vec<FactorSpec>,
    filter_specs: Vec<FactorSpec>,
    subprocess: Option<subprocess::LocalStrategy>,
}

#[derive(Default)]
struct RuleExpressions {
    rules: BTreeMap<String, InlineExpression>,
    states: BTreeMap<String, InlineState>,
    overlay_symbols: Vec<String>,
}

impl RuleExpressions {
    fn panel_inputs(&self) -> impl Iterator<Item = &InlineExpression> {
        self.rules.values().chain(self.states.values().flat_map(|state| &state.slots))
    }
}

struct InlineState {
    compiled: qb_dsl::StatefulExpr,
    slots: Vec<InlineExpression>,
}

struct InlineExpression {
    factor: FactorSpec,
    extra_symbols: Vec<String>,
    auxiliary_fields: Vec<String>,
    intraday_fields: Vec<String>,
    auxiliary_symbols: Vec<String>,
}

impl InlineExpression {
    fn new(expression: &str, category: &str, analysis: qb_dsl::Analysis) -> Self {
        // The auxiliary panels have their own projections. Check them before debit as well.
        let auxiliary_fields = analysis.coarse_refs.iter()
            .flat_map(|coarse| coarse.requires.iter().cloned())
            .collect();
        let intraday_fields = analysis.intraday_refs.iter()
            .flat_map(|fine| fine.requires.iter().cloned()).collect();
        let auxiliary_symbols = analysis.coarse_refs.into_iter()
            .flat_map(|coarse| coarse.extra_symbols)
            .chain(analysis.intraday_refs.into_iter().flat_map(|fine| fine.extra_symbols))
            .collect();
        Self {
            factor: FactorSpec {
                id: format!("__{category}:{expression}"),
                name: expression.into(),
                version: "1.0.0".into(),
                category: category.into(),
                source: qb_schema::FactorSource::Dsl { expression: expression.into() },
                tags: vec![],
                description: String::new(),
                created_by: "engine".into(),
                requires: analysis.requires,
                scope: Some(if analysis.cross_sectional { FactorScope::CrossSectional } else { FactorScope::TimeSeries }),
                coverage: None,
                parent_factor_id: None,
            },
            extra_symbols: analysis.extra_symbols,
            auxiliary_fields,
            intraday_fields,
            auxiliary_symbols,
        }
    }
}

fn new_run_id() -> String {
    format!(
        "run_{}_{}",
        chrono::Utc::now().format("%Y%m%d_%H%M%S"),
        &uuid::Uuid::new_v4().simple().to_string()[..6],
    )
}

fn shift_date(date: &str, days: i64) -> Result<String> {
    let d = bar_window_start_date(date)?;
    Ok((d - chrono::Duration::days(days)).format("%Y-%m-%d").to_string())
}

struct IntradayChunk {
    rows: std::ops::Range<usize>,
    start_ms: i64,
    end_ms: i64,
    start_date: NaiveDate,
    end_date: NaiveDate,
    trading_days: usize,
}

fn intraday_trading_days(market: &str, start: NaiveDate, end: NaiveDate) -> usize {
    let days = ((end - start).num_days() + 1).max(0) as usize;
    if !matches!(market, "US" | "CN" | "HK") {
        return days;
    }
    let weekday = start.weekday().num_days_from_monday() as usize;
    days / 7 * 5 + (0..days % 7).filter(|offset| (weekday + offset) % 7 < 5).count()
}

fn intraday_bars_per_day(market: &str, fine: &str) -> usize {
    let minutes: usize = match market {
        "US" => 390,
        "CN" => 240,
        "HK" => 330,
        _ => 1440,
    };
    let bar_minutes = match fine {
        "1m" => 1,
        "5m" => 5,
        "15m" => 15,
        "1h" => 60,
        _ => unreachable!("unsupported intraday frequency"),
    };
    minutes.div_ceil(bar_minutes)
}

fn intraday_chunks(panel: &MarketPanel, max_days: usize) -> Vec<IntradayChunk> {
    // The supported exchanges' regular sessions fit within the UTC date
    // named by the exchange trading day, including all 4h bars of that day.
    let mut chunks = Vec::new();
    let mut t0 = 0;
    while t0 < panel.n_dates() {
        let start_ms = panel.bars[t0];
        let start_date = panel.bar_date(t0);
        let mut t1 = t0;
        let mut days = 0usize;
        while t1 < panel.n_dates() && days < max_days {
            let date = panel.bar_date(t1);
            let mut next = t1 + 1;
            while next < panel.n_dates() && panel.bar_date(next) == date {
                next += 1;
            }
            let group_days = if panel.timeframe == Timeframe::W1 && panel.bar_ends[next - 1] > panel.bars[t1] {
                let last = DateTime::from_timestamp_millis(panel.bar_ends[next - 1] - 1).unwrap().date_naive();
                intraday_trading_days(&panel.market, date, last).max(1)
            } else {
                1
            };
            if days > 0 && days.saturating_add(group_days) > max_days {
                break;
            }
            days = days.saturating_add(group_days);
            t1 = next;
        }
        let end_ms = panel.bar_ends[t1 - 1];
        if start_ms < end_ms {
            let end_date = DateTime::from_timestamp_millis(end_ms - 1).unwrap().date_naive();
            chunks.push(IntradayChunk {
                rows: t0..t1, start_ms, end_ms, start_date, end_date,
                trading_days: days.max(intraday_trading_days(&panel.market, start_date, end_date)),
            });
        }
        t0 = t1;
    }
    chunks
}

struct IntradayRead<'a> {
    reference: &'a IntradayRef,
    symbols: Vec<String>,
    fields: Vec<String>,
    coverage_start: Option<NaiveDate>,
    fine_bars_per_day: usize,
    bytes_per_cell: usize,
    max_bytes: usize,
}

impl IntradayRead<'_> {
    fn lookback_days(&self) -> u64 {
        if self.reference.warmup_bars == 0 {
            2
        } else {
            (self.reference.warmup_bars.div_ceil(self.fine_bars_per_day) as u64)
                .saturating_mul(2).saturating_add(21)
        }
    }

    fn read_start(&self, chunk: &IntradayChunk, lookback: u64) -> NaiveDate {
        let requested = chunk.start_date.checked_sub_days(Days::new(lookback)).unwrap_or(NaiveDate::MIN);
        requested.max(self.coverage_start.unwrap_or(NaiveDate::MIN).min(chunk.start_date))
    }

    fn check_memory(&self, panel: &MarketPanel, chunk: &IntradayChunk, start: NaiveDate) -> Result<()> {
        // The adapter buffers the entire inclusive date request. Reserve room
        // for its prehistory when the calendar padding or a retry exceeds the DSL warmup.
        let padding = intraday_trading_days(&panel.market, start, chunk.start_date.pred_opt().unwrap_or(start))
            .saturating_mul(self.fine_bars_per_day);
        let bars = chunk.trading_days.saturating_mul(self.fine_bars_per_day)
            .saturating_add(self.reference.warmup_bars.max(padding));
        let estimated = bars.saturating_mul(self.symbols.len()).saturating_mul(self.bytes_per_cell);
        ensure!(
            estimated <= self.max_bytes,
            "单块盘中数据估算内存超出上限，请缩小 universe 或时间窗（估算 {estimated} 字节，上限 {} 字节）",
            self.max_bytes
        );
        Ok(())
    }
}

fn reduce_intraday_chunk(
    panel: &MarketPanel,
    fine: &MarketPanel,
    chunk: &IntradayChunk,
    reference: &IntradayRef,
    out: &mut [f64],
) -> Result<()> {
    let values = qb_dsl::eval_intraday_expr(fine, reference)?;
    let columns: Vec<_> = panel.symbols.iter().map(|symbol| fine.resolve_symbol(symbol)).collect();
    for t in chunk.rows.clone() {
        let lower = fine.bars.partition_point(|&ts| ts < panel.bars[t]);
        let upper = fine.bars.partition_point(|&ts| ts < panel.bar_ends[t]);
        for (s, &column) in columns.iter().enumerate() {
            if let Some(column) = column {
                out[panel.idx(t, s)] = reference.reducer.reduce(
                    (lower..upper).map(|i| values[fine.idx(i, column)]),
                );
            }
        }
    }
    Ok(())
}

struct FactorEvalInputs {
    panel: FactorPanel,
    matrix: Arc<Vec<f64>>,
    scope: Value,
    scope_key: String,
    window: [String; 2],
    expr_hash: String,
    param_count: Option<u32>,
}

impl FactorEvalInputs {
    fn window(&self) -> [&str; 2] {
        [&self.window[0], &self.window[1]]
    }

    fn research_record(
        &self, evaluation: &FactorEvaluation, req: &FactorEvalRequest, actor: Actor,
    ) -> Result<FactorEvalRecord> {
        Ok(FactorEvalRecord {
            eval_id: format!("eval_{}", uuid::Uuid::new_v4().simple()),
            factor_id: evaluation.factor_id.clone(),
            hypothesis_id: req.hypothesis_id.clone(),
            expr_hash: self.expr_hash.clone(),
            param_count: self.param_count,
            source_id: evaluation.source_id.clone(),
            universe_id: evaluation.universe_id.clone(),
            timeframe: self.panel.timeframe.to_string(),
            window: (!evaluation.window[0].is_empty()).then(|| evaluation.window.clone()),
            metrics: serde_json::to_value(evaluation)?,
            origin: actor,
            purpose: RunPurpose::Research,
            created_at: chrono::Utc::now().to_rfc3339(),
        })
    }
}

impl EngineState {
    pub fn load(workspace_root: &Path) -> Result<Arc<Self>> {
        Self::load_with_registry(workspace_root, &qb_data::default_registry_path())
    }

    pub fn load_with_registry(workspace_root: &Path, registry_path: &Path) -> Result<Arc<Self>> {
        let root = qb_data::trust::canonical_workspace_path(workspace_root)?;
        let workspace_root = root.as_path();
        let config = WorkspaceConfig::load(workspace_root)?;
        let state_dir = config.state_dir_path(workspace_root);
        let store = Store::open(&state_dir)?;
        let data = DataManager::open_for_workspace(registry_path, workspace_root, state_dir.join("datasets"))?;
        let alpaca = alpaca::RefreshService::new(&state_dir, &data.registry())?;
        if let Some(u) = &config.workspace.default_universe {
            if data.registry().universes.get(u).is_none() {
                tracing::warn!("default_universe '{}' is not registered in {}", u, registry_path.display());
            }
        }
        let (events_tx, _) = broadcast::channel(256);
        let (shutdown_tx, _) = watch::channel(false);
        Ok(Arc::new(Self {
            alpaca,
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
            shutdown_tx,
            preview_sessions: Mutex::default(),
            active_sweeps: Mutex::default(),
            sweeps_in_flight: AtomicUsize::new(0),
            factor_eval_light_publish: Mutex::default(),
        }))
    }

    pub fn request_shutdown(&self) {
        self.shutdown_tx.send_replace(true);
    }

    pub fn start_alpaca_scheduler(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        alpaca::start(self.clone())
    }

    pub fn start_alpaca_stdin_control(self: &Arc<Self>) -> tokio::sync::oneshot::Receiver<()> {
        alpaca::stdin_control(self.clone())
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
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
            trust: self.data.workspace_trust_info(),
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
        self.data.require_active_panel_sources(&source_id, Some(&universe_id))?;
        Ok(Binding { universe_id, source_id, market })
    }

    fn registered_factor(&self, id: &str) -> Result<FactorSpec> {
        self.store.get_factor(id)?.ok_or_else(|| anyhow!("factor '{}' is not registered", id))
    }

    fn factor(&self, id: &str) -> Result<FactorSpec> {
        let mut f = self.registered_factor(id)?;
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
        ensure!(qb_factor::classic::for_factor_id(&spec.id).is_none(), "classic factor IDs are reserved for catalog adoption");
        if let qb_schema::FactorSource::Dsl { expression } = &spec.source {
            ensure!(!qb_dsl::analyze(expression)?.uses_state, "因子不能使用状态变量");
        }
        qb_factor::enrich_factor(&mut spec, &self.workspace_root)?;
        self.persist_factor(spec)
    }

    fn persist_factor(&self, spec: FactorSpec) -> Result<FactorSpec> {
        self.store.upsert_factor(&spec)?;
        let _ = self.events_tx.send(EngineEvent::FactorRegistered { factor: spec.clone() });
        Ok(spec)
    }

    pub fn evaluate_factor(&self, factor_id: &str, req: &FactorEvalRequest) -> Result<FactorEvaluation> {
        self.evaluate_factor_as(factor_id, req, Actor::Human, |metrics| {
            let evaluation = serde_json::from_str::<FactorEvaluation>(&metrics).ok()?;
            // The default JSON float parser can shift a value by an ULP. Recompute
            // for typed callers if the stored wire representation cannot round-trip.
            let encoded = serde_json::to_string(&serde_json::to_value(&evaluation).ok()?).ok()?;
            (encoded == metrics).then_some(evaluation)
        }, Ok)
    }

    fn factor_eval_light_key(
        &self,
        factor_id: &str,
        factor: &FactorSpec,
        binding: &Binding,
        req: &FactorEvalRequest,
        actor: Actor,
        analysis: Option<&qb_dsl::Analysis>,
        inputs: &evidence::RunPanels,
    ) -> Option<String> {
        let source = self.data.source_version(&binding.source_id)?;
        let registry = self.data.registry();
        let universe = registry.universe(&binding.universe_id).ok()?;
        let member_source = universe.source.as_deref().unwrap_or(&binding.source_id);
        let membership = match universe.kind {
            UniverseKind::Membership => {
                let name = universe.membership.as_deref().unwrap_or(&binding.universe_id);
                let rows = self.data.membership(member_source, name).ok()?;
                Some(qb_schema::sha256_hex(&serde_json::to_vec(rows.as_ref()).ok()?))
            }
            UniverseKind::All if member_source != binding.source_id => {
                Some(self.data.source_version(member_source)?)
            }
            _ => None,
        };
        let artifact = match &factor.source {
            qb_schema::FactorSource::Artifact { path, .. } => {
                Some(ArtifactVersion::read(&self.workspace_root.join(path)).ok()?)
            }
            qb_schema::FactorSource::Dsl { .. } => None,
        };
        let key = FactorEvalLightKey {
            format: "light-v1",
            version: FACTOR_EVAL_SCOPE_VERSION,
            factor_id,
            factor,
            artifact,
            source,
            timeframe: req.timeframe,
            universe_id: &binding.universe_id,
            universe,
            membership,
            datasets: inputs.datasets.versions().map(|v| (v.id, v.sha256)).collect(),
            events: inputs.events.versions()?,
            window: &req.window,
            forward_days: req.forward_days,
            quantiles: req.quantiles,
            hypothesis_id: req.hypothesis_id.as_deref(),
            origin: actor,
            coarse: analysis.into_iter().flat_map(|a| &a.coarse_refs).map(|r| r.timeframe).collect(),
            intraday: analysis.into_iter().flat_map(|a| &a.intraday_refs).map(|r| r.fine.as_str()).collect(),
        };
        Some(qb_schema::sha256_hex(&serde_json::to_vec(&key).ok()?))
    }

    fn evaluate_factor_as<T>(
        &self,
        factor_id: &str,
        req: &FactorEvalRequest,
        actor: Actor,
        restore: impl Fn(String) -> Option<T>,
        finish: impl FnOnce(FactorEvaluation) -> Result<T>,
    ) -> Result<T> {
        self.with_factor_eval_inputs(
            factor_id, req, actor,
            |scope_key| Ok(self.store.cached_factor_eval(scope_key, req.hypothesis_id.as_deref())?.and_then(&restore)),
            |inputs, remember| {
                let evaluation = qb_factor::evaluate_factor(
                    &inputs.panel, &inputs.matrix, factor_id, req.forward_days, req.quantiles, inputs.window(),
                )?;
                let winner = self.store.save_scoped_factor_eval(
                    &inputs.research_record(&evaluation, req, actor)?, &inputs.scope_key,
                )?;
                remember(&inputs.scope_key);
                if let Some(result) = winner.and_then(&restore) {
                    return Ok(result);
                }
                finish(evaluation)
            },
        )
    }

    fn with_factor_eval_inputs<T>(
        &self,
        factor_id: &str,
        req: &FactorEvalRequest,
        actor: Actor,
        reuse: impl Fn(&str) -> Result<Option<T>>,
        finish: impl FnOnce(FactorEvalInputs, &dyn Fn(&str)) -> Result<T>,
    ) -> Result<T> {
        research::check_trial(&self.store, actor, req.hypothesis_id.as_deref(), false)?;
        let generation = self.data.factor_cache().generation();
        let current = || Arc::ptr_eq(&generation, &self.data.factor_cache().generation());
        let b = self.bind(req.universe_id.as_deref(), req.source_id.as_deref())?;
        let universe = UniverseSel::Registered(b.universe_id.clone());
        let factor = match qb_factor::classic::for_factor_id(factor_id) {
            Some(entry) if self.store.get_factor(factor_id)?.is_none() => entry.factor(&self.workspace_root)?,
            _ => self.factor(factor_id)?,
        };
        classic::check_source(&self.data, &b.source_id, &factor)?;
        let (start, end) = match &req.window {
            Some([s, e]) => (Some(shift_date(s, WARMUP_DAYS)?), Some(e.clone())),
            None => (None, None),
        };
        let analysis = match &factor.source {
            qb_schema::FactorSource::Dsl { expression } => {
                let analysis = qb_dsl::analyze(expression)?;
                Self::validate_intraday_source(&self.data, &b.source_id, &analysis.intraday_refs)?;
                Some(analysis)
            }
            qb_schema::FactorSource::Artifact { .. } => None,
        };
        let coarse_fields = analysis.iter().flat_map(|a| &a.coarse_refs).flat_map(|r| &r.requires);
        let inputs = evidence::RunPanels::pin(
            &self.data, &b.source_id, factor.requires.iter().chain(coarse_fields), None, false,
        )?;
        let compute_light_key = || self.factor_eval_light_key(
            factor_id, &factor, &b, req, actor, analysis.as_ref(), &inputs,
        );
        let light_key = compute_light_key();
        if let Some(light_key) = &light_key {
            #[cfg(test)]
            tracing::trace!(target: "qb_server::light_key_test", "mapping read");
            let scope = match self.store.factor_eval_light_scope(light_key) {
                Ok(scope) => scope,
                Err(error) => {
                    tracing::warn!("could not look up factor evaluation light key: {error:#}");
                    None
                }
            };
            if let Some(scope) = scope
                && let Some(result) = reuse(&scope)?
                && current()
            {
                self.data.require_active_panel_sources(&b.source_id, Some(&b.universe_id))?;
                self.data.require_active_event_sources(&inputs.events)?;
                if current() {
                    return Ok(result);
                }
            }
        }
        let remember = |scope_key: &str| {
            let Some(light_key) = &light_key else { return };
            // Do not publish a key for inputs that changed while the scope was evaluated.
            if compute_light_key().as_ref() != Some(light_key) {
                return;
            }
            let _publish = self.factor_eval_light_publish.lock().unwrap();
            if current() {
                #[cfg(test)]
                tracing::trace!(target: "qb_server::light_key_test", "mapping write");
                if let Err(error) = self.store.save_factor_eval_light(light_key, scope_key) {
                    tracing::warn!("could not save factor evaluation light key: {error:#}");
                }
            }
        };
        let mut dividend_warning = DividendWarning::default();
        let panel = self.data.factor_panel_with_inputs(
            &b.source_id, &universe, start.as_deref(), end.as_deref(),
            analysis.as_ref().map_or(&[], |a| a.extra_symbols.as_slice()),
            &factor.requires, req.timeframe, &mut dividend_warning, Some(&inputs.datasets), Some(&inputs.events),
        )?;
        qb_factor::classic::check_panel(&panel, &factor)?;
        let request_window = req.window.as_ref().map(|[s, e]| [s.as_str(), e.as_str()]);
        let window = req.window.clone().unwrap_or_else(|| {
            [panel.bar_label(0), panel.bar_label(panel.n_dates() - 1)]
        });
        bar_window_bounds(&window[0], &window[1])?;
        let mut coarse = Vec::new();
        if let Some(analysis) = &analysis {
            Self::validate_factor_analysis(&self.data, &panel.source_id, panel.timeframe, analysis)?;
            coarse = Self::factor_coarse_panels(
                &self.data, &panel, &universe, request_window, &[], &mut dividend_warning,
                Some(&inputs), None, analysis.coarse_refs.clone(),
            )?;
        }
        panel.check_adjustment_for(analysis.as_ref().map_or(&[],|a|a.extra_symbols.as_slice()),0..panel.n_dates())?;
        for (_,input) in &coarse {input.check_adjustment()?;}
        let coarse_refs: Vec<_> = coarse.iter().map(|(tf, p)| (*tf, p)).collect();
        let intraday_matrix = analysis.as_ref()
            .filter(|analysis| !analysis.intraday_refs.is_empty())
            .map(|analysis| {
                // Fine-bar reads are lazy and shared for the same immutable panel build.
                qb_factor::compute_factor_cached_with_context(
                    self.data.factor_cache(), &panel, &coarse_refs, &factor, &self.workspace_root,
                    || Self::compute_intraday(&self.data, &panel, &analysis.intraday_refs, &mut dividend_warning),
                )
            }).transpose()?;
        let (mut expr_hash, definition) = match &factor.source {
            qb_schema::FactorSource::Dsl { expression } => {
                let normalized = expression.split_whitespace().collect::<Vec<_>>().join(" ");
                // Preserve whitespace inside DSL string literals in the cache key.
                (qb_schema::sha256_hex(normalized.as_bytes()), serde_json::json!({"dsl": expression}))
            }
            qb_schema::FactorSource::Artifact { path, date_col, symbol_col, value_col } => {
                let path = self.workspace_root.join(path);
                let bytes = std::fs::read(&path).with_context(|| format!("read artifact {}", path.display()))?;
                let parquet = path.extension().and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("parquet"));
                let definition = serde_json::json!({"artifact": [date_col, symbol_col, value_col, parquet]});
                (qb_schema::sha256_hex(&bytes), definition)
            }
        };
        let panel_fingerprint = |panel: &FactorPanel| {
            serde_json::json!([
                panel.snapshot_hash().total_sha256,
                panel.effective_bars_per_year(),
                panel.universe_snapshot().map(|snapshot| (
                    &snapshot.kind, &snapshot.market, &snapshot.membership_sha256,
                )),
            ])
        };
        let intraday_hash = intraday_matrix.as_ref().map(|matrix| {
            let mut hash = qb_schema::Sha256::new();
            for value in matrix.iter() {
                let bits = if value.is_nan() { f64::NAN.to_bits() } else { value.to_bits() };
                hash.update(&bits.to_le_bytes());
            }
            hash.finalize_hex()
        });
        let mut scope = serde_json::json!({
            "version": FACTOR_EVAL_SCOPE_VERSION,
            "segmentation_version":qb_data::segments::SEGMENTATION_VERSION,
            "factor_id": factor_id,
            "expr_hash": expr_hash,
            "definition": definition,
            "universe_id": panel.universe_id,
            "source_id": panel.source_id,
            "timeframe": panel.timeframe,
            "window": window,
            "forward_days": req.forward_days,
            "quantiles": req.quantiles,
            "hypothesis_id": req.hypothesis_id,
            "origin": actor,
            "panel": panel_fingerprint(&panel),
            "datasets": inputs.datasets.versions().map(|v| (v.id, v.sha256)).collect::<BTreeMap<_, _>>(),
            "coarse_panels": coarse.iter().map(|(tf, p)| (*tf, panel_fingerprint(p))).collect::<Vec<_>>(),
            "intraday": intraday_hash,
        });
        scope.sort_all_objects();
        let mut scope_key = qb_schema::sha256_hex(&serde_json::to_vec(&scope)?);
        if let Some(result) = reuse(&scope_key)? {
            remember(&scope_key);
            return Ok(result);
        }

        let mat = if analysis.is_none() {
            let (matrix, pinned_hash) = research::compute_artifact_eval(self, &panel, factor.clone())?;
            // The artifact may have changed between lookup and the snapshot read.
            // Publish under the digest of the bytes actually used.
            if pinned_hash != expr_hash {
                expr_hash = pinned_hash;
                scope["expr_hash"] = serde_json::json!(expr_hash);
                scope_key = qb_schema::sha256_hex(&serde_json::to_vec(&scope)?);
            }
            matrix
        } else if let Some(matrix) = intraday_matrix {
            matrix
        } else {
            qb_factor::compute_factor_cached_with_coarse(
                self.data.factor_cache(), &panel, &coarse_refs, &factor, &self.workspace_root,
            )?
        };
        finish(FactorEvalInputs {
            panel,
            matrix: mat,
            scope,
            scope_key,
            window,
            expr_hash,
            param_count: analysis.as_ref().map(|a| a.literal_count),
        }, &remember)
    }

    pub fn factor_correlation(&self, req: &FactorCorrelationRequest) -> Result<FactorCorrelation> {
        let b = self.bind(req.universe_id.as_deref(), req.source_id.as_deref())?;
        let universe = UniverseSel::Registered(b.universe_id.clone());
        let (start, end) = match &req.window {
            Some([s, e]) => (Some(shift_date(s, WARMUP_DAYS)?), Some(e.clone())),
            None => (None, None),
        };
        let factors: Vec<FactorSpec> = req.factor_ids.iter().map(|id| self.factor(id)).collect::<Result<_>>()?;
        let fields: Vec<String> = factors.iter().flat_map(|f| f.requires.iter().cloned()).collect();
        let mut extra_symbols = Vec::new();
        let mut coarse_fields = Vec::new();
        for factor in &factors {
            if let qb_schema::FactorSource::Dsl { expression } = &factor.source {
                let analysis = qb_dsl::analyze(expression)?;
                Self::validate_intraday_source(&self.data, &b.source_id, &analysis.intraday_refs)?;
                extra_symbols.extend(analysis.extra_symbols);
                coarse_fields.extend(analysis.coarse_refs.into_iter().flat_map(|reference| reference.requires));
            }
        }
        extra_symbols.sort_unstable();
        extra_symbols.dedup();
        let mut inputs = evidence::RunPanels::pin(&self.data, &b.source_id, fields.iter().chain(&coarse_fields), None, false)?;
        let mut dividend_warning = DividendWarning::default();
        let panel = self.data.factor_panel_with_inputs(
            &b.source_id, &universe, start.as_deref(), end.as_deref(), &extra_symbols,
            &fields, req.timeframe, &mut dividend_warning, Some(&inputs.datasets), Some(&inputs.events),
        )?;
        let request_window = req.window.as_ref().map(|[s, e]| [s.as_str(), e.as_str()]);
        let mut mats = Vec::new();
        for f in &factors {
            let mat = self.compute_factor_in(
                &self.data, &panel, f, &universe, request_window, &[], &mut dividend_warning, Some(&mut inputs), None,
            )?;
            mats.push((f.id.clone(), mat));
        }
        let window = match &req.window {
            Some(w) => w.clone(),
            None if panel.n_dates() > 0 => [panel.bar_label(0), panel.bar_label(panel.n_dates() - 1)],
            None => Default::default(),
        };
        let mats: Vec<_> = mats.iter().map(|(id, mat)| (id.clone(), mat.as_slice())).collect();
        qb_factor::factor_correlation(&panel, &mats, req.forward_days, [&window[0], &window[1]], &b.universe_id)
    }

    fn factor_extra_symbols(&self, factor: &FactorSpec, source_id: &str) -> Result<Vec<String>> {
        match &factor.source {
            qb_schema::FactorSource::Dsl { expression } => {
                let analysis = qb_dsl::analyze(expression)?;
                Self::validate_intraday_source(&self.data, source_id, &analysis.intraday_refs)?;
                Ok(analysis.extra_symbols)
            }
            qb_schema::FactorSource::Artifact { .. } => Ok(Vec::new()),
        }
    }

    fn compute_factor(
        &self,
        panel: &FactorPanel,
        factor: &FactorSpec,
        universe: &UniverseSel,
        window: Option<[&str; 2]>,
        dividend_warning: &mut DividendWarning,
    ) -> Result<Arc<Vec<f64>>> {
        self.compute_factor_in(&self.data, panel, factor, universe, window, &[], dividend_warning, None, None)
    }

    fn compute_factor_in(
        &self,
        data: &DataManager,
        panel: &FactorPanel,
        factor: &FactorSpec,
        universe: &UniverseSel,
        window: Option<[&str; 2]>,
        coarse_extra_symbols: &[String],
        dividend_warning: &mut DividendWarning,
        mut panels: Option<&mut evidence::RunPanels>,
        warmup: Option<&sweep::Warmup>,
    ) -> Result<Arc<Vec<f64>>> {
        classic::check_source(data, &panel.source_id, factor)?;
        panel.check_adjustment()?;
        let cache = data.factor_cache();
        let qb_schema::FactorSource::Dsl { expression } = &factor.source else {
            return qb_factor::compute_factor_cached(cache, panel, factor, &self.workspace_root);
        };
        let analysis = qb_dsl::analyze(expression)?;
        panel.check_adjustment_for(&analysis.extra_symbols,0..panel.n_dates())?;
        Self::validate_factor_analysis(data, &panel.source_id, panel.timeframe, &analysis)?;
        let coarse = Self::factor_coarse_panels(
            data, panel, universe, window, coarse_extra_symbols, dividend_warning,
            panels.as_deref(), warmup, analysis.coarse_refs,
        )?;
        for (_,coarse_panel) in &coarse {coarse_panel.check_adjustment()?;}
        if let Some(panels) = panels.as_mut() {
            for (timeframe, panel) in &coarse {
                panels.observe(panel, Some(*timeframe));
            }
        }
        let coarse: Vec<_> = coarse.iter().map(|(tf, p)| (*tf, p)).collect();
        qb_factor::compute_factor_cached_with_context(
            cache,
            panel,
            &coarse,
            factor,
            &self.workspace_root,
            || Self::compute_intraday(data, panel, &analysis.intraday_refs, dividend_warning),
        )
    }

    fn factor_coarse_panels(
        data: &DataManager,
        panel: &FactorPanel,
        universe: &UniverseSel,
        window: Option<[&str; 2]>,
        coarse_extra_symbols: &[String],
        dividend_warning: &mut DividendWarning,
        panels: Option<&evidence::RunPanels>,
        warmup: Option<&sweep::Warmup>,
        coarse_refs: Vec<qb_dsl::CoarseRef>,
    ) -> Result<Vec<(Timeframe, FactorPanel)>> {
        let mut coarse = Vec::with_capacity(coarse_refs.len());
        for mut coarse_ref in coarse_refs {
            let timeframe = coarse_ref.timeframe;
            let (start, end) = if let Some([start, end]) = window {
                let days = warmup.cloned().unwrap_or_default();
                (Some(days.start(start, &panel.market, panel.timeframe, timeframe)?), Some(end))
            } else {
                (None, None)
            };
            coarse_ref.extra_symbols.extend_from_slice(coarse_extra_symbols);
            let coarse_panel = data.factor_panel_with_inputs(
                &panel.source_id,
                universe,
                start.as_deref(),
                end,
                &coarse_ref.extra_symbols,
                &coarse_ref.requires,
                Some(timeframe),
                dividend_warning,
                panels.as_ref().map(|panels| panels.datasets.as_ref()),
                panels.as_ref().map(|panels| &panels.events),
            )?;
            coarse.push((timeframe, coarse_panel));
        }
        Ok(coarse)
    }

    fn validate_factor_analysis(data: &DataManager, source_id: &str, timeframe: Timeframe, analysis: &qb_dsl::Analysis) -> Result<()> {
        Self::validate_intraday_source(data, source_id, &analysis.intraday_refs)?;
        for coarse in &analysis.coarse_refs {
            qb_dsl::validate_tf_target(timeframe, coarse.timeframe)?;
        }
        Ok(())
    }

    fn validate_intraday_source(data: &DataManager, source_id: &str, references: &[IntradayRef]) -> Result<()> {
        if !references.is_empty() {
            let actual = data.source_frequency(source_id)?;
            for reference in references {
                let fine = &reference.fine;
                ensure!(
                    fine == &actual,
                    "缺少原生 {fine} 细粒度数据源（当前数据源 `{source_id}` 原生频率为 `{actual}`）"
                );
            }
        }
        Ok(())
    }

    fn compute_intraday(
        data: &DataManager,
        panel: &MarketPanel,
        references: &[IntradayRef],
        dividend_warning: &mut DividendWarning,
    ) -> Result<BTreeMap<IntradayKey, Vec<f64>>> {
        Self::compute_intraday_bounded(data, panel, references, dividend_warning, None)
    }

    fn compute_intraday_bounded(
        data: &DataManager,
        panel: &MarketPanel,
        references: &[IntradayRef],
        dividend_warning: &mut DividendWarning,
        end: Option<i64>,
    ) -> Result<BTreeMap<IntradayKey, Vec<f64>>> {
        if references.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut chunks = intraday_chunks(panel, data.intraday_chunk_trading_days());
        if let Some(end) = end {
            chunks.retain(|chunk| chunk.start_ms < end);
            if let Some(last) = chunks.last_mut().filter(|last| last.end_ms > end) {
                last.end_ms = end;
                last.end_date = DateTime::from_timestamp_millis(end - 1).unwrap().date_naive();
            }
        }
        if chunks.is_empty() || panel.n_symbols() == 0 {
            return Ok(references.iter().map(|r| {
                (r.key.clone(), vec![f64::NAN; panel.n_dates() * panel.n_symbols()])
            }).collect());
        }
        let entry = data.source_entry(&panel.source_id)?;
        let description = data.describe(&panel.source_id)?;
        let instruments = data.instruments(&panel.source_id)?;
        let mut plans = Vec::with_capacity(references.len());
        let max_bytes = data.intraday_chunk_max_bytes();
        let fine_bars_per_day = intraday_bars_per_day(&panel.market, &references[0].fine);
        for reference in references {
            let mut symbols: BTreeSet<_> = panel.symbols.iter().cloned().collect();
            for raw in &reference.extra_symbols {
                let symbol = if raw.contains(':') {
                    raw.clone()
                } else {
                    format!("{}:{}", panel.market, raw.to_uppercase())
                };
                ensure!(
                    symbols.contains(&symbol) || instruments.iter().any(|entry| entry.symbol == symbol),
                    "intraday: reference symbol '{raw}' is missing from the source"
                );
                symbols.insert(symbol);
            }
            let coverage_start = instruments.iter()
                .filter(|i| symbols.contains(&i.symbol))
                .filter_map(|i| i.start.parse::<NaiveDate>().ok())
                .min();
            let mut fields = ["open", "high", "low", "close", "volume"].map(str::to_string).to_vec();
            fields.extend(["vwap", "dividend"].into_iter()
                .map(str::to_string)
                .filter(|field| description.fields.contains(field)));
            let mut extra_count = 0usize;
            for field in &reference.requires {
                if !qb_data::panel::is_bar_field(field) {
                    ensure!(description.fields.contains(field) || description.categorical_fields.contains(field),
                        "source '{}' has no field {field} required by intraday", panel.source_id);
                    fields.push(field.clone());
                    extra_count += 1;
                }
            }
            let plan = IntradayRead {
                reference,
                symbols: symbols.into_iter().collect(),
                fields,
                coverage_start,
                fine_bars_per_day,
                bytes_per_cell: (12usize.saturating_add(extra_count)).saturating_mul(8),
                max_bytes,
            };
            // Check every initial range before issuing the first extra adapter read.
            for chunk in &chunks {
                let start = plan.read_start(chunk, plan.lookback_days());
                plan.check_memory(panel, chunk, start)?;
            }
            plans.push(plan);
        }

        let mut results = BTreeMap::new();
        for plan in plans {
            let mut matrix = vec![f64::NAN; panel.n_dates() * panel.n_symbols()];
            for chunk in &chunks {
                let mut lookback = plan.lookback_days();
                let mut start = plan.read_start(chunk, lookback);
                let mut retries = 0;
                loop {
                    plan.check_memory(panel, chunk, start)?;
                    let (batches, warnings) = data.read_raw_chunk(
                        &panel.source_id, Some(plan.symbols.clone()),
                        Some(start.to_string()), Some(chunk.end_date.to_string()), plan.fields.clone(),
                    )?;
                    let start_ms = start.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis();
                    let (builder, dividend_warnings) = builder_for_source(
                        &panel.source_id, &entry, Timeframe::H4, dividend_warning, |builder| {
                            DataManager::add_raw_chunk_to_panel(builder, batches, &plan.symbols, start_ms, chunk.end_ms)
                        },
                    )?;
                    let fine = builder.finish(
                        &panel.source_id, &panel.source_name, &panel.universe_id,
                        &panel.market, panel.price_adjusted, |_, _| false, warnings + dividend_warnings,
                    )?;
                    let before = fine.bars.partition_point(|&ts| ts < chunk.start_ms);
                    if before < plan.reference.warmup_bars && (plan.coverage_start.is_some() || retries < 4) {
                        lookback = lookback.saturating_mul(2);
                        let earlier = plan.read_start(chunk, lookback);
                        if earlier < start {
                            start = earlier;
                            retries += 1;
                            continue;
                        }
                    }
                    if !fine.bars.is_empty() {
                        reduce_intraday_chunk(panel, &fine, chunk, plan.reference, &mut matrix)?;
                    }
                    break;
                }
            }
            results.insert(plan.reference.key.clone(), matrix);
        }
        Ok(results)
    }

    #[cfg(test)]
    fn factor_matrices<'a>(
        &self,
        panel: &FactorPanel,
        universe: &UniverseSel,
        window: Option<[&str; 2]>,
        factors: impl Iterator<Item = &'a FactorSpec>,
        is_cancelled: &(dyn Fn() -> bool + Sync),
        dividend_warning: &mut DividendWarning,
    ) -> Result<HashMap<String, Arc<Vec<f64>>>> {
        let mut out = HashMap::new();
        for factor in factors {
            if out.contains_key(&factor.id) {
                continue;
            }
            ensure!(!is_cancelled(), BacktestCancelled);
            out.insert(factor.id.clone(), self.compute_factor(panel, factor, universe, window, dividend_warning)?);
        }
        Ok(out)
    }

    fn prepare_strategy_expressions(
        data: &DataManager,
        binding: &Binding,
        timeframe: Timeframe,
        spec: &StrategySpec,
    ) -> Result<RuleExpressions> {
        let mut expressions = RuleExpressions::default();
        let compile_state = |expression: &str| -> Result<InlineState> {
            let compiled = qb_dsl::compile_stateful(expression, &binding.market, timeframe)?;
            let slots = compiled.slots.iter().map(|slot| {
                Ok(InlineExpression::new(slot, "state", qb_dsl::analyze(slot)?))
            }).collect::<Result<Vec<_>>>()?;
            Ok(InlineState { compiled, slots })
        };
        fn order_price(order: Option<&RuleOrderSpec>) -> Option<&String> {
            match order {
                Some(RuleOrderSpec::Stop { price, .. } | RuleOrderSpec::Limit { price, .. }) => Some(price),
                _ => None,
            }
        }
        if let Some(SelectSpec::Rule { entry_long, entry_short, exit_long, exit_short }) = &spec.portfolio.select {
            for (clause, allow_state) in [
                (entry_long, false), (entry_short, false), (exit_long, true), (exit_short, true),
            ] {
                let Some(clause) = clause else { continue };
                for expression in std::iter::once(&clause.when).chain(order_price(clause.order.as_ref())) {
                    let analysis = qb_dsl::analyze(expression)?;
                    ensure!(allow_state || !analysis.uses_state, "select.rule entry_* 不能使用状态变量");
                    Self::validate_factor_analysis(data, &binding.source_id, timeframe, &analysis)?;
                    if analysis.uses_state {
                        if !expressions.states.contains_key(expression) {
                            expressions.states.insert(expression.clone(), compile_state(expression)?);
                        }
                    } else if !expressions.rules.contains_key(expression) {
                        expressions.rules.insert(expression.clone(), InlineExpression::new(expression, "rule", analysis));
                    }
                }
            }
        }
        for rule in &spec.portfolio.overlay {
            let analysis = qb_dsl::analyze(&rule.when)?;
            ensure!(!analysis.uses_pos, "portfolio.overlay 不能使用 pos.* 状态变量");
            if let Some(symbol) = &rule.symbol {
                ensure!(!symbol.trim().is_empty(), "portfolio.overlay.symbol must be nonempty");
                expressions.overlay_symbols.push(if symbol.contains(':') {
                    symbol.clone()
                } else {
                    format!("{}:{}", binding.market, symbol.to_uppercase())
                });
            } else {
                ensure!(
                    analysis.fields.is_empty() && analysis.extra_symbols.is_empty()
                        && analysis.coarse_refs.is_empty() && analysis.intraday_refs.is_empty(),
                    "未指定 symbol 的 overlay 只能使用 portfolio.*"
                );
            }
            if !expressions.states.contains_key(&rule.when) {
                Self::validate_factor_analysis(data, &binding.source_id, timeframe, &analysis)?;
                expressions.states.insert(rule.when.clone(), compile_state(&rule.when)?);
            }
        }
        let scale = spec.portfolio.scale.iter().flat_map(|rule| {
            std::iter::once(&rule.when).chain(order_price(rule.order.as_ref()))
        });
        let exit = spec.portfolio.exit.iter().flat_map(|rule| {
            let (when, order) = match rule {
                ExitRule::Signal { when, order, .. } => (Some(when), order.as_ref()),
                ExitRule::Order { when, order, .. } => (when.as_ref(), Some(order)),
            };
            when.into_iter().chain(order_price(order))
        });
        for expression in scale.chain(exit) {
            if !expressions.states.contains_key(expression) {
                let analysis = qb_dsl::analyze(expression)?;
                Self::validate_factor_analysis(data, &binding.source_id, timeframe, &analysis)?;
                expressions.states.insert(expression.clone(), compile_state(expression)?);
            }
        }
        expressions.overlay_symbols.sort_unstable();
        expressions.overlay_symbols.dedup();
        Ok(expressions)
    }

    fn prepare_backtest(&self, req: &BacktestRequest) -> Result<PreparedBacktest> {
        let generation = self.data.factor_cache().generation();
        qb_backtest::validate_rebalance_config(req.strategy.portfolio.rebalance_config.as_ref())?;
        if let Some(spec) = &req.strategy.subprocess {
            subprocess::validate_spec(spec)?;
            subprocess::require_trust(&self.data)?;
        }
        let requested_timeframe = resolve_timeframe(req.strategy.timeframe, req.timeframe)?;
        let binding = self.bind(req.universe_id.as_deref(), req.source_id.as_deref())?;
        let registry = self.data.registry();
        let source = registry.source(&binding.source_id)?;
        let timeframe = requested_timeframe.or_else(|| source.frequency.parse().ok())
            .ok_or_else(|| PanelLoadError::TimeframeRequired {
                source_id: binding.source_id.clone(),
                frequency: source.frequency.clone(),
            })?;
        let execution = ExecutionConfig::preset(&binding.market).with_overrides(&req.strategy.execution_overrides);
        let strategy = resolve_strategy(&req.strategy, execution, &binding.market, timeframe)?;
        strategy.validate_native_signals()?;
        let expressions = Self::prepare_strategy_expressions(&self.data, &binding, timeframe, &req.strategy)?;
        let universe = registry.universe(&binding.universe_id)?;
        if matches!(universe.kind, qb_data::UniverseKind::Static) {
            strategy.validate_fixed_symbols(
                |symbol| universe.symbols.iter().any(|member| member == symbol),
                "the static universe",
            )?;
        }
        for field in strategy.categorical_fields() {
            ensure!(
                self.data.is_known_categorical_field(&binding.source_id, field)?,
                "'{field}' must be a categorical field in source '{}', an event source, or a Dataset",
                binding.source_id,
            );
        }
        let execution = strategy.execution();
        validate_borrow_rate(execution.borrow_rate_annual, execution.account.is_some())?;
        qb_backtest::financing::validate_short_rebate(execution.short_rebate_rate_annual)?;
        validate_execution_costs(execution)?;
        qb_backtest::validate_account_config(execution.account.as_ref(), &binding.market)?;
        Ok(PreparedBacktest {
            binding, timeframe, strategy: Arc::new(strategy), actor: None, generation,
            expressions: Arc::new(expressions), inputs: None,
            warmup: sweep::Warmup::default(), cut: None, shared: None,
        })
    }

    fn simulate_request(
        &self,
        req: &BacktestRequest,
        prepared: PreparedBacktest,
        run_id: &str,
        persist_oos_count: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(qb_backtest::BacktestOutput, Option<i64>)> {
        let (output, access, _) = self.simulate_frozen_request(req, prepared, run_id, persist_oos_count, is_cancelled, None)?;
        Ok((output, access))
    }

    fn check_backtest_sources(
        &self, source: &str, universe: &str, frozen: Option<&qb_data::UniverseEntry>,
    ) -> Result<()> {
        let Some(frozen) = frozen else {
            return self.data.require_active_panel_sources(source, Some(universe));
        };
        self.data.require_active_source_if_registered(source)?;
        if let Some(dependency) = frozen.source.as_deref().filter(|_| frozen.kind != qb_data::UniverseKind::Static) {
            self.data.require_active_source_if_registered(dependency)?;
        }
        Ok(())
    }

    fn backtest_inputs(
        &self,
        req: &BacktestRequest,
        prepared: &PreparedBacktest,
        replay: Option<&evidence::ReplayPlan>,
    ) -> Result<BacktestInputs> {
        let PreparedBacktest { binding: b, timeframe, strategy, expressions, .. } = prepared;
        let timeframe = *timeframe;
        let data = replay.map_or(&self.data, |plan| &plan.data);
        self.check_backtest_sources(&b.source_id, &b.universe_id, replay.map(|plan| &plan.inputs.universe))?;
        let reg = data.registry();
        let execution = strategy.execution();
        let benchmark = req.benchmark.clone().unwrap_or_else(|| reg.benchmark(&b.market));
        if !benchmark.starts_with(&format!("{}:", b.market)) {
            bail!("benchmark '{}' must be a global id in market {} (e.g. {})", benchmark, b.market, reg.benchmark(&b.market));
        }
        let mut fields: Vec<String> = Vec::new();
        let subprocess = strategy.subprocess().map(|spec| {
            subprocess::LocalStrategy::load(&self.workspace_root, spec, |code, config| {
                replay.map_or(Ok(()), |plan| plan.check_strategy_files(code, config))
            })
        }).transpose()?;
        if let Some(local) = &subprocess {
            fields.extend_from_slice(local.fields());
        }
        let mut auxiliary_fields = BTreeSet::new();
        let mut intraday_fields = BTreeSet::new();
        if execution.max_participation.is_some() {
            let desc = data.describe(&b.source_id)?;
            ensure!(
                desc.fields.iter().any(|field| field == "volume"),
                "max_participation 需要数据源提供 volume"
            );
            if desc.fields.iter().any(|field| field == "amount") {
                fields.push("amount".into());
            }
        }
        let mut extra_symbols = vec![benchmark.clone()];
        extra_symbols.extend(expressions.overlay_symbols.iter().cloned());
        let mut references: BTreeSet<_> = expressions.overlay_symbols.iter().cloned().collect();
        let mut signal_factors = Vec::new();
        let factor_ids = req.strategy.signals.iter().map(|sig| &sig.factor_id)
            .chain(subprocess.iter().flat_map(|local| local.factors()));
        for (index, id) in factor_ids.enumerate() {
            // Artifact bytes can contain OOS values. The definitions can be
            // resolved before the budget debit, while their files must wait.
            let factor = if let Some(plan) = replay {
                if subprocess.as_ref().is_some_and(|local| plan.strategy_config_changed(local.config_hash())) {
                    plan.inputs.signal_factors.iter().find(|factor| factor.id == *id).cloned()
                        .map_or_else(|| self.registered_factor(id), Ok)?
                } else {
                    plan.inputs.signal_factors.get(index).filter(|factor| factor.id == *id)
                        .cloned().ok_or(qb_store::InvalidRunEvidence)?
                }
            } else {
                self.registered_factor(id)?
            };
            if let qb_schema::FactorSource::Dsl { expression } = &factor.source {
                let analysis = qb_dsl::analyze(expression)?;
                ensure!(!analysis.uses_state, "strategy.signals 的因子不能使用状态变量");
                Self::validate_factor_analysis(data, &b.source_id, timeframe, &analysis)?;
                auxiliary_fields.extend(analysis.coarse_refs.into_iter().flat_map(|coarse| coarse.requires));
                intraday_fields.extend(analysis.intraday_refs.into_iter().flat_map(|fine| fine.requires));
                extra_symbols.extend(analysis.extra_symbols);
                fields.extend(analysis.requires);
            } else {
                fields.extend(factor.requires.iter().cloned());
            }
            signal_factors.push(factor);
        }
        let mut filter_specs = Vec::new();
        for expression in strategy.filters() {
            let analysis = qb_dsl::analyze(expression)?;
            ensure!(!analysis.uses_state, "portfolio.filters 不能使用状态变量");
            Self::validate_factor_analysis(data, &b.source_id, timeframe, &analysis)?;
            let inline = InlineExpression::new(expression, "filter", analysis);
            auxiliary_fields.extend(inline.auxiliary_fields);
            intraday_fields.extend(inline.intraday_fields);
            extra_symbols.extend(inline.extra_symbols);
            fields.extend(inline.factor.requires.iter().cloned());
            filter_specs.push(inline.factor);
        }
        for inline in expressions.panel_inputs() {
            auxiliary_fields.extend(inline.auxiliary_fields.iter().cloned());
            intraday_fields.extend(inline.intraday_fields.iter().cloned());
            extra_symbols.extend(inline.extra_symbols.iter().cloned());
            references.extend(inline.extra_symbols.iter().chain(&inline.auxiliary_symbols).cloned());
            fields.extend(inline.factor.requires.iter().cloned());
        }
        let uses_lifecycle = !req.strategy.portfolio.scale.is_empty() || !req.strategy.portfolio.exit.is_empty();
        if uses_lifecycle || expressions.states.values().any(|state| state.compiled.uses_pos) {
            fields.extend(["high".into(), "low".into(), "close".into()]);
        }
        extra_symbols.sort_unstable();
        extra_symbols.dedup();
        if execution.account.is_some() {
            let desc = data.describe(&b.source_id)?;
            let market_fields = ["limit_up", "limit_down"];
            let market_fields = if execution.constraints.is_some() { market_fields.as_slice() } else { &[] };
            for &field in ["funding_rate", "borrow_rate"].iter().chain(market_fields) {
                if desc.fields.iter().any(|name| name == field) && !fields.iter().any(|name| name == field) {
                    fields.push(field.into());
                }
            }
        }
        for field in strategy.categorical_fields() {
            if !fields.iter().any(|name| name == field) {
                fields.push(field.to_owned());
            }
        }
        Ok(BacktestInputs {
            benchmark, fields, extra_symbols, references, auxiliary_fields, intraday_fields,
            signal_factors, filter_specs, uses_lifecycle, subprocess,
        })
    }

    fn check_backtest_references(
        &self, data: &DataManager, b: &Binding, references: &BTreeSet<String>, start: &str, end: &str,
    ) -> Result<()> {
        if !references.is_empty() {
            let instruments = data.instruments(&b.source_id)?;
            let end = bar_window_start_date(end)?.to_string();
            for raw in references {
                if raw.starts_with("seg_") {
                    ensure!(data.segment_index(&b.source_id)?.items.values().any(|s|s.segment_id==*raw), "unknown_segment");
                    continue;
                }
                let symbol = if raw.contains(':') { raw.clone() } else { format!("{}:{}", b.market, raw.to_uppercase()) };
                ensure!(
                    instruments.iter().any(|entry| entry.symbol == symbol && entry.start <= end && entry.end.as_str() >= start),
                    "reference symbol '{raw}' is missing from source '{}' in the requested window", b.source_id,
                );
            }
        }
        Ok(())
    }

    fn validate_strategy_projections(
        &self, data: &DataManager, b: &Binding, timeframe: Timeframe, expressions: &RuleExpressions,
        inputs: &BacktestInputs, datasets: &qb_data::dataset::PinnedDatasets,
    ) -> Result<()> {
        if expressions.rules.is_empty() && expressions.states.is_empty() {
            return Ok(());
        }
        let events = data.resolve_event_fields(&b.source_id, inputs.fields.iter().chain(&inputs.auxiliary_fields)
            .filter(|field| !datasets.contains_field(field)))?;
        self.validate_strategy_projections_with_events(data, b, timeframe, expressions, inputs, datasets, &events)
    }

    fn validate_strategy_projections_with_events(
        &self, data: &DataManager, b: &Binding, timeframe: Timeframe, expressions: &RuleExpressions,
        inputs: &BacktestInputs, datasets: &qb_data::dataset::PinnedDatasets, events: &ResolvedEvents,
    ) -> Result<()> {
        if !expressions.rules.is_empty() || !expressions.states.is_empty() {
            let description = data.describe(&b.source_id)?;
            let mut categorical = description.categorical_fields;
            categorical.extend(inputs.fields.iter().chain(&inputs.auxiliary_fields)
                .filter(|field| datasets.contains_field(field) || events.is_categorical(field)).cloned());
            for expression in expressions.rules.keys().chain(expressions.states.keys()) {
                qb_dsl::validate_strategy_expression(expression, &b.market, timeframe, &categorical)?;
            }
            if inputs.uses_lifecycle {
                // A let binding may only conflict with a custom numeric field
                // when another input projects that field onto the main panel.
                // Check these names from the projection before reading OOS bars.
                let mut projection = MarketPanel::from_prices(vec![], vec![], vec![], vec![], vec![], vec![]);
                projection.extra.extend(inputs.fields.iter().filter(|field| {
                    (description.fields.contains(field) || events.contains_field(field)) && !categorical.contains(field)
                }).map(|field| (field.clone(), Vec::new())));
                for state in expressions.states.values() {
                    state.compiled.validate_main_bindings(&projection)?;
                }
            }
        }
        Ok(())
    }

    fn simulate_frozen_request(
        &self,
        req: &BacktestRequest,
        mut prepared: PreparedBacktest,
        run_id: &str,
        persist_oos_count: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
        replay: Option<&evidence::ReplayPlan>,
    ) -> Result<(qb_backtest::BacktestOutput, Option<i64>, Option<evidence::RunCapture>)> {
        ensure!(!is_cancelled(), BacktestCancelled);
        let check_sources = |binding: &Binding| {
            self.check_backtest_sources(
                &binding.source_id, &binding.universe_id, replay.map(|plan| &plan.inputs.universe),
            )
        };
        check_sources(&prepared.binding)?;
        let data = replay.map_or(&self.data, |plan| &plan.data);
        let generation = prepared.generation.clone();
        let unchanged = || Arc::ptr_eq(&generation, &data.factor_cache().generation());
        ensure!(!persist_oos_count || unchanged(), "data registry or cache changed while preparing this run");
        let w = &req.window;
        let in_sample = bar_window_bounds(&w.in_sample[0], &w.in_sample[1])?;
        if w.has_oos() {
            let out_of_sample = bar_window_bounds(&w.out_of_sample[0], &w.out_of_sample[1])?;
            ensure!(in_sample.end <= out_of_sample.start, "window must satisfy in_sample end < out_of_sample start in UTC");
        }
        let inputs = prepared.inputs.take().map_or_else(
            || self.backtest_inputs(req, &prepared, replay), Ok,
        )?;
        let config_changed = replay.zip(inputs.subprocess.as_ref())
            .is_some_and(|(plan, local)| plan.strategy_config_changed(local.config_hash()));
        let warmup = if let Some(replay) = replay.filter(|_| !config_changed) {
            replay.inputs.warmup.clone().unwrap_or_default()
        } else if prepared.shared.is_some() {
            prepared.warmup.clone()
        } else {
            sweep::backtest_warmup(data, req, &prepared, &inputs)?
        };
        let PreparedBacktest { binding: b, timeframe, strategy, actor, expressions, shared, cut, .. } = prepared;
        let execution = strategy.execution();
        let start = match &cut {
            Some(cut) => cut.start(timeframe)?.to_owned(),
            None => warmup.start(w.start(), &b.market, timeframe, timeframe)?,
        };
        let reg = data.registry();
        let agent_oos = actor == Some(Actor::Agent) && w.has_oos();
        self.check_backtest_references(data, &b, &inputs.references, &start, w.end())?;
        let universe = replay.map_or_else(
            || UniverseSel::Registered(b.universe_id.clone()),
            |plan| plan.universe.clone(),
        );
        let mut dividend_warning = DividendWarning::default();
        let panel_fields = || inputs.fields.iter().chain(&inputs.auxiliary_fields);
        let mut panels = if let Some(shared) = &shared {
            shared.evidence_panels()
        } else {
            evidence::RunPanels::pin(data, &b.source_id, panel_fields(), replay, persist_oos_count)?
        };
        self.validate_strategy_projections_with_events(data, &b, timeframe, &expressions, &inputs, &panels.datasets, &panels.events)?;
        let calculation = shared.as_ref().map(|shared| {
            check_sources(&b)?;
            shared.calculate(data, req, cut.as_ref())
        }).transpose()?;
        let oos_access = if agent_oos {
            research::check_oos_source_with_events(
                data, &b.source_id, timeframe, panel_fields(), &inputs.intraday_fields, &panels.datasets, &panels.events,
            )?;
            check_sources(&b)?;
            ensure!(!is_cancelled(), BacktestCancelled);
            let hypothesis = req.hypothesis_id.as_deref().ok_or_else(|| anyhow!("缺少 hypothesis_id"))?;
            let kind = if persist_oos_count { OosAccessKind::Run } else { OosAccessKind::Preview };
            Some(self.store.consume_oos_budget(hypothesis, kind, &w.out_of_sample)?)
        } else {
            None
        };
        if shared.is_none() {
            panels.verify(replay)?;
        }
        let BacktestInputs { benchmark, fields, extra_symbols, signal_factors, filter_specs, subprocess, .. } = inputs;
        let evidence::RunArtifacts { snapshots: artifacts, files: artifacts_read, drifts: artifact_drifts } = if persist_oos_count {
            evidence::snapshot_artifacts(self, &signal_factors, replay, config_changed)?
        } else {
            Default::default()
        };
        let panel = if let Some(calculation) = &calculation {
            calculation.main.clone()
        } else {
            let panel = data.factor_panel_with_inputs(
                &b.source_id, &universe, Some(&start), Some(w.end()), &extra_symbols, &fields,
                Some(timeframe), &mut dividend_warning, Some(&panels.datasets), Some(&panels.events),
            )?;
            panels.observe(&panel, None);
            panel
        };
        panel.check_adjustment_for(&extra_symbols,0..panel.n_dates())?;
        strategy.validate_fixed_symbols(|symbol| panel.symbol_to_idx.contains_key(symbol), "the market panel")?;
        for field in strategy.categorical_fields() {
            ensure!(panel.categorical_field(field).is_some(), "'{field}' must be a categorical field in the market panel");
        }
        let mut instrument_warning = None;
        let instruments = if execution.account.is_some() {
            let instruments = match data.list_instruments(&b.source_id, None, usize::MAX) {
                Ok(list) => {
                    let mut instruments = HashMap::new();
                    let use_lots = execution.constraints.as_ref().is_some_and(|rules| rules.lot_size == Some(true));
                    for instrument in list.into_iter().filter(|info| panel.symbol_to_idx.contains_key(&info.id)) {
                        if use_lots {
                            qb_backtest::constraints::validate_lot_size(&instrument.id, instrument.lot_size)?;
                        }
                        for (key, seg) in &panel.segments.items {
                            if seg.display_symbol == instrument.id && key != &instrument.id {
                                let mut alias = instrument.clone();
                                alias.id = key.clone();
                                instruments.insert(key.clone(), alias);
                            }
                        }
                        instruments.insert(instrument.id.clone(), instrument);
                    }
                    instruments
                }
                Err(error) => {
                    tracing::warn!(source_id = %b.source_id, %error, "using market account defaults without instrument metadata");
                    instrument_warning = Some(format!(
                        "数据源 {} 无法加载标的交易元数据，使用市场账户默认值：{error:#}", b.source_id,
                    ));
                    HashMap::new()
                }
            };
            ensure!(!is_cancelled(), BacktestCancelled);
            instruments
        } else {
            HashMap::new()
        };
        let window = Some([w.start(), w.end()]);
        let mut compute = |factor: &FactorSpec, coarse_extra_symbols: &[String]| {
            ensure!(!is_cancelled(), BacktestCancelled);
            if let (Some(shared), Some(calculation)) = (&shared, &calculation) {
                shared.compute_factor(self, data, factor, calculation, &mut dividend_warning)
            } else {
                self.compute_factor_in(
                    data, &panel, factor, &universe, window, coarse_extra_symbols, &mut dividend_warning,
                    Some(&mut panels), Some(&warmup),
                )
            }
        };
        let mut factor_mats = HashMap::new();
        for factor in &signal_factors {
            if !factor_mats.contains_key(&factor.id) {
                let values = if let Some(file) = artifacts_read.get(&factor.id) {
                    ensure!(!is_cancelled(), BacktestCancelled);
                    file.compute(self, &panel, factor.clone())?
                } else {
                    compute(factor, &[])?
                };
                factor_mats.insert(factor.id.clone(), values);
            }
        }
        let filter_mats = filter_specs.iter().map(|factor| compute(factor, &[])).collect::<Result<Vec<_>>>()?;
        let filter_mats: Vec<_> = filter_mats.iter().map(|mat| mat.as_slice()).collect();
        let rule_mats = expressions.rules.iter().map(|(expression, inline)| {
            Ok((expression, compute(&inline.factor, &[])?))
        }).collect::<Result<Vec<_>>>()?;
        let rule_mats = rule_mats.iter().map(|(expr, values)| ((*expr).clone(), values.as_slice())).collect();
        for symbol in &expressions.overlay_symbols {
            ensure!(panel.resolve_symbol(symbol).is_some(), "overlay symbol '{symbol}' is missing from the panel");
        }
        let mut slot_mats = HashMap::new();
        for state in expressions.states.values() {
            state.compiled.validate_main_bindings(&panel)?;
            for slot in &state.slots {
                let key = &slot.factor.id;
                if !slot_mats.contains_key(key) {
                    let values = compute(&slot.factor, &expressions.overlay_symbols)?;
                    slot_mats.insert(key, values);
                }
            }
        }
        let state_expressions = expressions.states.iter().map(|(input, state)| {
            let slots = state.slots.iter().map(|slot| slot_mats[&slot.factor.id].as_slice()).collect();
            (input.clone(), qb_backtest::StateExpression { expression: &state.compiled, slots })
        }).collect();
        let mut execution = execution.clone();
        if !data.uses_legacy_segments() && replay.is_none_or(|p| p.inputs.segmentation.is_some()) {
            execution.boundary_rules = Some(2);
        }
        let ctx = qb_backtest::RunContext {
            window: req.window.clone(),
            benchmark,
            execution: execution.clone(),
            cost_sensitivity_bps: req.cost_sensitivity_bps.clone(),
        };
        ensure!(!persist_oos_count || unchanged(), "data registry or cache changed during this run");
        let oos_count = if persist_oos_count && w.has_oos() {
            self.store.increment_oos_access(&b.universe_id, &b.source_id, &w.out_of_sample[0], &w.out_of_sample[1])?
        } else {
            0
        };
        let factor_mats = factor_mats.iter().map(|(id, mat)| (id.clone(), mat.as_slice())).collect();
        ensure!(!is_cancelled(), BacktestCancelled);
        let (mut output, snapshot, authorization) = if let Some(local) = subprocess {
            let (output, snapshot, authorization) = local.run(
                self, &panel, &factor_mats, &filter_mats, &strategy, &ctx,
                &instruments, run_id, oos_count, persist_oos_count, is_cancelled, replay,
            )?;
            (output, Some(snapshot), Some(authorization))
        } else {
            (qb_backtest::run_resolved_strategy_with_state(
                &panel, &factor_mats, &filter_mats, &rule_mats, &state_expressions,
                &strategy, &ctx, &instruments, run_id, oos_count, is_cancelled,
            )?, None, None)
        };
        output.summary.snooping_guard.compliance_warnings.extend(instrument_warning);
        let capture = if persist_oos_count {
            let universe = reg.universe(&b.universe_id)?;
            let universe_source = universe.source.as_deref()
                .filter(|id| *id != b.source_id && universe.kind != qb_data::UniverseKind::Static)
                .and_then(|id| reg.sources.get(id));
            Some(evidence::RunCapture::new(
                req, replay.and_then(|p|p.inputs.segmentation.as_ref()), &output.summary, &panel, reg.source(&b.source_id)?,
                universe.clone(), universe_source, signal_factors, &filter_specs, &expressions,
                panels, artifacts, artifact_drifts, shared.as_deref(), cut,
                if shared.is_none() { warmup.frozen() } else { None }, snapshot, authorization,
            )?)
        } else {
            if let Some(authorization) = authorization {
                authorization.check(self, &output, false)?;
            }
            None
        };
        Ok((output, oos_access, capture))
    }

    pub fn execute_backtest(&self, req: BacktestRequest) -> Result<BacktestRunSummary> {
        research::check_trial(&self.store, Actor::Human, req.hypothesis_id.as_deref(), false)?;
        let prepared = self.prepare_backtest(&req)?;
        self.execute_prepared_backtest(req, prepared)
    }

    fn execute_prepared_backtest(&self, req: BacktestRequest, prepared: PreparedBacktest) -> Result<BacktestRunSummary> {
        self.execute_research_backtest(req, prepared, None, &|| false)
    }

    fn execute_research_backtest(
        &self,
        req: BacktestRequest,
        prepared: PreparedBacktest,
        sweep: Option<(&str, u32, RunPurpose)>,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<BacktestRunSummary> {
        let actor = prepared.actor;
        let (mut output, oos_access, capture) = self.simulate_frozen_request(
            &req, prepared, &new_run_id(), true, is_cancelled, None,
        )?;
        if let Some((id, index, _)) = sweep {
            ensure!(!is_cancelled(), BacktestCancelled);
            output.summary.sweep_id = Some(id.into());
            output.summary.combo_index = Some(index);
        }
        output.summary.hypothesis_id = req.hypothesis_id;
        output.summary.actor = actor;
        output.summary.purpose = sweep.map(|(_, _, purpose)| purpose)
            .or_else(|| actor.map(|_| RunPurpose::Research));
        self.publish_backtest(&mut output, oos_access, capture.expect("formal simulation captures evidence"))?;
        Ok(output.summary)
    }

    fn publish_backtest(&self, output: &mut qb_backtest::BacktestOutput, access: Option<i64>, capture: evidence::RunCapture) -> Result<()> {
        capture.save(self, output, access)?;
        let _ = self.events_tx.send(EngineEvent::RunCompleted { run: output.summary.clone() });
        Ok(())
    }

    /// Run an in-memory human preview for UI Live Sandbox.
    pub fn preview_backtest(&self, req: BacktestRequest) -> Result<BacktestPreview> {
        research::check_trial(&self.store, Actor::Human, req.hypothesis_id.as_deref(), false)?;
        let prepared = self.prepare_backtest(&req)?;
        self.preview_backtest_cancellable(req, prepared, &|| false)
    }

    fn preview_backtest_cancellable(
        &self,
        req: BacktestRequest,
        prepared: PreparedBacktest,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<BacktestPreview> {
        let (output, _) = self.simulate_request(&req, prepared, "preview", false, is_cancelled)?;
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
        self.build_chart_bundle_at(instrument_id, source_id, universe_id, run_id, factor_id, None)
    }

    fn build_chart_bundle_at(
        &self,
        instrument_id: &str,
        source_id: Option<&str>,
        universe_id: Option<&str>,
        run_id: Option<&str>,
        factor_id: Option<&str>,
        timeframe: Option<Timeframe>,
    ) -> Result<ChartBundle> {
        let lookup = instrument_id.split_once("@seg_").map_or(instrument_id, |(s, _)| s);
        let sym = lookup.to_string();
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
        self.data.require_active_source(&source_id)?;
        let src_entry = reg.source(&source_id)?;
        let native_frequency = &src_entry.frequency;
        let native_timeframe = native_frequency.parse::<Timeframe>().ok();
        let target = timeframe.or_else(|| run.as_ref().and_then(|r| r.timeframe)).or(native_timeframe);
        let frequency = target.map_or_else(|| native_frequency.clone(), |tf| tf.to_string());
        let timezone = src_entry.timezone.clone();
        if let (Some(target), Some(native)) = (target, native_timeframe) {
            ensure!(target >= native, PanelLoadError::FinerTimeframe {
                source_id: source_id.clone(), timeframe: target, frequency: native.to_string(),
            });
        }
        let intraday_factor = if let Some(factor_id) = factor_id
            && let Some(factor) = self.store.get_factor(factor_id)?
            && let qb_schema::FactorSource::Dsl { expression } = &factor.source
            && let Ok(analysis) = qb_dsl::analyze(expression)
            && !analysis.intraday_refs.is_empty()
        {
            Self::validate_intraday_source(&self.data, &source_id, &analysis.intraday_refs)?;
            ensure!(target > native_timeframe, "盘中聚合因子需要比原生频率 {native_frequency} 更粗的图表周期");
            true
        } else {
            false
        };
        let mut dividend_warning = DividendWarning::default();
        // Finer intraday sources return the latest candles only.
        let (panel, mut candles) = if intraday_factor {
            // Read the factor's universe once and use its bar grid for both charts.
            (None, Vec::new())
        } else if target.is_none() {
            (None, self.data.intraday_candles(&source_id, &sym)?)
        } else {
            let p = self.data.factor_panel_at_with_dividend_warning(
                &source_id, &UniverseSel::Symbols(vec![sym.clone()]), None, None, &[], &[],
                target, &mut dividend_warning,
            )?;
            let c = p.symbol_candles(instrument_id)?;
            (Some(p), c)
        };
        let (trades, total_trades) = match &run {
            Some(run) if target == Some(run.timeframe.unwrap_or_default()) => {
                let (trades, total) = self.store.query_trades_page(&run.run_id, Some(&sym), None, None, 0, 2000)?;
                (trades, Some(total))
            }
            _ => (Vec::new(), None),
        };
        let annotations = self.store.list_annotations(Some(&sym), run_id)?;

        // Optional factor sub-series: time-series factors run on this instrument alone,
        // cross-sectional ones on a universe (given, the run's, or the workspace default).
        let mut sub_series = Vec::new();
        if let Some(fid) = factor_id.filter(|_| target.is_some()) {
            let f = self.factor(fid)?;
            let mut extra_symbols = self.factor_extra_symbols(&f, &source_id)?;
            let (fpanel, universe) = if f.scope == Some(FactorScope::TimeSeries) {
                let universe = UniverseSel::Symbols(vec![sym.clone()]);
                if let Some(panel) = panel.as_ref().filter(|_| {
                    extra_symbols.is_empty() && f.requires.iter().all(|r| qb_data::panel::is_bar_field(r))
                }) {
                    (panel.clone(), universe)
                } else {
                    (self.data.factor_panel_at_with_dividend_warning(
                        &source_id, &universe, None, None, &extra_symbols, &f.requires,
                        target, &mut dividend_warning,
                    )?, universe)
                }
            } else {
                let uid = universe_id
                    .map(str::to_string)
                    .or_else(|| run.as_ref().map(|r| r.universe_id.clone()).filter(|u| !u.is_empty()))
                    .or_else(|| self.config.workspace.default_universe.clone())
                    .ok_or_else(|| anyhow!("factor '{}' is cross-sectional: pass a universe", fid))?;
                extra_symbols.push(sym.clone());
                extra_symbols.sort_unstable();
                extra_symbols.dedup();
                let universe = UniverseSel::Registered(uid);
                (self.data.factor_panel_at_with_dividend_warning(
                    &source_id, &universe, None, None, &extra_symbols, &f.requires,
                    target, &mut dividend_warning,
                )?, universe)
            };
            if intraday_factor {
                candles = fpanel.symbol_candles(&sym)?;
            }
            let mat = self.compute_factor(&fpanel, &f, &universe, None, &mut dividend_warning)?;
            let symbol_index = fpanel.symbol_to_idx.get(instrument_id).copied();
            let points = candles.iter().map(|candle| {
                let value = symbol_index
                    .zip(fpanel.bar_index_for_label(&candle.time))
                    .map(|(symbol, bar)| mat[fpanel.idx(bar, symbol)])
                    .filter(|value| value.is_finite());
                ChartValuePoint { date: candle.time.clone(), value }
            }).collect();
            sub_series.push(SubSeries { id: f.id, name: f.name, points });
        }

        // Overlays: 20- and 60-bar simple moving averages on close.
        let mut overlays = Vec::new();
        for win in [20usize, 60usize] {
            let points = candles.windows(win).map(|window| {
                let value = window.iter().map(|c| c.close).sum::<f64>() / win as f64;
                ChartValuePoint {
                    date: window[win - 1].time.clone(),
                    value: value.is_finite().then_some(value),
                }
            }).collect();
            overlays.push(SubSeries { id: format!("sma_{win}"), name: format!("SMA {win}"), points });
        }

        Ok(ChartBundle {
            source_id,
            frequency,
            timezone,
            symbol: sym,
            run_id: run_id.map(str::to_string),
            candles,
            trades,
            total_trades,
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
        .map_err(operation_error)
}

fn operation_error(error: anyhow::Error) -> ApiError {
    for (code, status) in [("adjustment_unverifiable", StatusCode::UNPROCESSABLE_ENTITY),
        ("frequency_unavailable", StatusCode::UNPROCESSABLE_ENTITY), ("identity_conflict", StatusCode::CONFLICT),
        ("snapshot_mismatch", StatusCode::CONFLICT),("replay_unavailable", StatusCode::GONE)] {
        if error.to_string().starts_with(code) {
            return (status, Json(serde_json::json!({"error":{"code":code,"message":error.to_string()}})));
        }
    }
    if let Some(failed) = error.downcast_ref::<subprocess::RunFailure>() {
        failed.response()
    } else if let Some(drift) = error.downcast_ref::<evidence::StrategyDrift>() {
        (StatusCode::CONFLICT, Json(serde_json::json!({"error": drift.to_string(), "strategy_drift": drift.0})))
    } else if error.is::<subprocess::Untrusted>() {
        typed_err_resp(StatusCode::CONFLICT, &error, &error)
    } else if let Some(disabled) = error.downcast_ref::<qb_data::SourceDisabledError>() {
        typed_err_resp(StatusCode::CONFLICT, &error, &disabled.detail)
    } else if error.is::<BacktestCancelled>() {
        preview_superseded()
    } else if error.is::<OosBudgetExceeded>() {
        typed_err_resp(StatusCode::FORBIDDEN, &error, &error)
    } else if error.is::<qb_store::InvalidRunEvidence>() || error.is::<evidence::ArtifactDrift>()
        || error.is::<evidence::DatasetDrift>()
    {
        err_resp(StatusCode::CONFLICT, error)
    } else if error.is::<evidence::EvidenceNotFound>() {
        err_resp(StatusCode::NOT_FOUND, error)
    } else {
        typed_err_resp(StatusCode::BAD_REQUEST, &error, format_args!("{error:#}"))
    }
}

pub fn build_router(state: Arc<EngineState>) -> Router {
    Router::new()
        .merge(datasets::router())
        .merge(alpaca::router())
        .merge(research::router())
        .merge(labels::router())
        .merge(probe::router())
        .merge(factor_check::router())
        .merge(classic::router())
        .merge(analytics::router())
        .route("/api/v1/health", get(health))
        .route("/api/v1/workspace", get(get_workspace))
        .route("/api/v1/schemas", get(get_schemas))
        .route("/api/v1/sources", get(list_sources).post(register_source))
        .route("/api/v1/sources/{id}", get(get_source).delete(remove_source))
        .route("/api/v1/sources/{id}/validate", post(validate_source))
        .route("/api/v1/sources/{id}/instruments", get(list_instruments))
        .route("/api/v2/sources/{id}/instruments", get(segments::search))
        .route("/api/v2/sources/{id}/gaps", get(segments::gaps))
        .route("/api/v2/sources/{id}/segments/{segment}/chart", get(segments::chart))
        .route("/api/v1/universes", get(list_universes).post(register_universe))
        .route("/api/v1/universes/{id}", axum::routing::delete(remove_universe))
        .route("/api/v1/panel/warm", post(warm_panel))
        .route("/api/v1/registry/reload", post(reload_registry))
        .route("/api/v1/cache", get(get_read_cache).delete(clear_read_cache))
        .route("/api/v1/factors", get(list_factors).post(register_factor))
        .route("/api/v1/factors/{id}/evaluate", post(evaluate_factor_handler))
        .merge(horizons::router())
        .route("/api/v1/factors/correlation", post(factor_correlation_handler))
        .route("/api/v1/panel", post(panel::export_panel_handler))
        .route("/api/v1/bars", post(export_bars_handler))
        .route("/api/v1/runs", get(list_runs).post(run_backtest_handler))
        .route("/api/v1/runs/preview", post(preview_backtest_handler))
        .route("/api/v1/backtests/preview", post(preview_backtest_handler))
        .route("/api/v1/strategies/local", get(subprocess::list))
        .route("/api/v1/runs/import", post(import_run_handler))
        .route("/api/v1/runs/{run_id}", get(get_run_handler))
        .route("/api/v1/runs/{run_id}/equity", get(get_equity_handler))
        .route("/api/v1/runs/{run_id}/trades", get(get_trades_handler))
        .route("/api/v1/runs/{run_id}/symbols", get(get_symbols_handler))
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

async fn export_bars_handler(
    State(st): State<Arc<EngineState>>, req: Result<Json<BarsRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    if let Ok(Json(req)) = &req && !req.source_id.trim().is_empty() {
        st.data.require_bars_source(&req.source_id).map_err(operation_error)?;
    }
    bars::export_bars_handler(State(st), req).await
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

fn typed_err_resp(status: StatusCode, error: &anyhow::Error, message: impl ToString) -> ApiError {
    let (status, Json(mut body)) = err_resp(status, message);
    if let Some((code, params)) = error_codes::classify(error) {
        body["error_code"] = serde_json::json!(code);
        body["params"] = serde_json::json!(params);
    }
    (status, Json(body))
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "engine": "quant-bench-engine", "version": env!("CARGO_PKG_VERSION") }))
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
    /// Publish the registration even if the sample check fails.
    #[serde(default)]
    force: bool,
}

async fn register_source(State(st): State<Arc<EngineState>>, Json(req): Json<RegisterSourceReq>) -> Result<impl IntoResponse, ApiError> {
    let (report, warnings) = blocking(&st, move |st| {
        let registration = st.data.register_source_entry(&req.id, &req.entry, false, req.force)?;
        Ok((registration.report, registration.warnings))
    })
    .await?;
    let code = if report.ok { StatusCode::CREATED } else { StatusCode::UNPROCESSABLE_ENTITY };
    Ok((code, registry_warning_headers(&warnings), Json(report)))
}

fn registry_warning_headers(warnings: &[String]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if !warnings.is_empty() {
        // The warning template and registry IDs are ASCII.
        let value = HeaderValue::from_str(&warnings.join("; ")).expect("valid registry warning header");
        headers.insert("x-qb-warning", value);
    }
    headers
}

async fn remove_source(State(st): State<Arc<EngineState>>, AxPath(id): AxPath<String>) -> Result<impl IntoResponse, ApiError> {
    let (_, warnings) = blocking(&st, move |st| {
        let local = st.data.is_source_shadowed(&id);
        st.data.update_registry_with_warnings(|r| {
            if r.sources.remove(&id).is_none() {
                if local {
                    bail!("source '{id}' is defined in read-only workspace-local registry.toml and has no global registration");
                }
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
    Ok((registry_warning_headers(&warnings), Json(serde_json::json!({ "ok": true }))))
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
    Ok(Json(blocking(&st, move |st| st.data.validate_source(&id, syms.as_deref())).await?))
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
    Ok(Json(blocking(&st, move |st| {
        let mut rows = st.data.list_instruments(&id, q.q.as_deref(), q.limit.unwrap_or(200))?;
        let entry = st.data.source_entry(&id)?;
        if entry.market == "US" && entry.frequency == "1d" && !rows.is_empty() {
            let idx = st.data.segment_index(&id)?;
            for row in &mut rows {
                if let Some(seg) = idx.items.get(&row.id) {
                    row.start = seg.aliases.last().map_or(seg.start, |a| a.start).to_string();
                    row.end = seg.end.to_string();
                }
            }
        }
        Ok(rows)
    }).await?))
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
    let (info, warnings) = blocking(&st, move |st| {
        let (reg, warnings) = st.data.update_registry_with_warnings(|r| {
            r.universes.insert(req.id.clone(), req.entry.clone());
            Ok(())
        })?;
        Ok((reg.universe_info(&req.id, &req.entry), warnings))
    })
    .await?;
    Ok((StatusCode::CREATED, registry_warning_headers(&warnings), Json(info)))
}

async fn remove_universe(State(st): State<Arc<EngineState>>, AxPath(id): AxPath<String>) -> Result<impl IntoResponse, ApiError> {
    let (_, warnings) = blocking(&st, move |st| {
        let local = st.data.is_universe_shadowed(&id);
        st.data.update_registry_with_warnings(|r| {
            if r.universes.remove(&id).is_none() {
                if local {
                    bail!("universe '{id}' is defined in read-only workspace-local registry.toml and has no global registration");
                }
                bail!("universe '{}' is not registered", id);
            }
            Ok(())
        })
    })
    .await?;
    Ok((registry_warning_headers(&warnings), Json(serde_json::json!({ "ok": true }))))
}

type WarmJob = Box<dyn FnOnce() + Send>;

struct WarmQueue {
    running: bool,
    pending: Option<WarmJob>,
}

// Process-wide queue assumes one engine per process. Warm keys cover basic bar
// panels only; extra dataset fields or extra_symbols use different cache keys.
static WARM_QUEUE: Mutex<WarmQueue> = Mutex::new(WarmQueue { running: false, pending: None });

fn schedule_warm(job: Option<WarmJob>) {
    let mut queue = WARM_QUEUE.lock().unwrap();
    let superseded = std::mem::replace(&mut queue.pending, job);
    let start = !queue.running && queue.pending.is_some();
    queue.running |= start;
    drop(queue);
    drop(superseded);
    if start {
        tokio::task::spawn_blocking(|| loop {
            let job = {
                let mut queue = WARM_QUEUE.lock().unwrap();
                let Some(job) = queue.pending.take() else {
                    // No enqueue can interleave between observing empty and exiting.
                    queue.running = false;
                    return;
                };
                job
            };
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                tracing::debug!("panel warm aborted");
            }
        });
    }
}

async fn warm_panel(
    State(st): State<Arc<EngineState>>, Json(req): Json<FactorEvalRequest>,
) -> Result<StatusCode, ApiError> {
    let binding = st.bind(req.universe_id.as_deref(), req.source_id.as_deref()).map_err(operation_error)?;
    let (start, end) = match req.window {
        Some([s, e]) => (Some(shift_date(&s, WARMUP_DAYS).map_err(operation_error)?), Some(e)),
        None => (None, None),
    };
    let key = st.data.plan_panel_warm(
        binding.source_id, binding.universe_id, start, end, req.timeframe,
    ).map_err(operation_error)?;
    let Some(key) = key else {
        schedule_warm(None);
        return Ok(StatusCode::NO_CONTENT);
    };
    schedule_warm(Some(Box::new(move || {
        if let Err(error) = st.data.warm_panel(key) {
            tracing::debug!(%error, "panel warm failed");
        }
    })));
    Ok(StatusCode::ACCEPTED)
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
    Ok(Json(blocking(&st, move |st| {
        let _publish = st.factor_eval_light_publish.lock().unwrap();
        st.store.clear_factor_eval_light()?;
        st.data.clear_read_cache()
    }).await?))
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
    RequestActor(actor): RequestActor,
    body: Option<Json<FactorEvalRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let req = FactorEvalRequest {
        forward_days: if req.forward_days == 0 { 5 } else { req.forward_days },
        quantiles: if req.quantiles == 0 { 5 } else { req.quantiles },
        ..req
    };
    let metrics: Box<RawValue> = blocking(&st, move |st| {
        st.evaluate_factor_as(
            &id, &req, actor,
            |metrics| RawValue::from_string(metrics).ok(),
            |evaluation| Ok(serde_json::value::to_raw_value(&serde_json::to_value(evaluation)?)?),
        )
    }).await?;
    Ok(Json(metrics))
}

#[derive(Deserialize)]
struct ListRunsQuery {
    sweep_id: Option<String>,
    #[serde(default)]
    exclude_sweep_children: bool,
}

async fn list_runs(
    State(st): State<Arc<EngineState>>,
    Query(query): Query<ListRunsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let runs = st.store.list_runs_filtered(query.sweep_id.as_deref(), query.exclude_sweep_children)
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(runs))
}

async fn import_run_handler(State(st): State<Arc<EngineState>>, Json(req): Json<ImportRunRequest>) -> Result<impl IntoResponse, ApiError> {
    let summary = blocking(&st, move |st| st.import_run(req)).await?;
    Ok(Json(summary))
}

fn validate_borrow_rate(rate: Option<f64>, has_account: bool) -> Result<()> {
    if let Some(rate) = rate {
        ensure!(rate.is_finite() && rate >= 0.0, "borrow_rate_annual 须为有限非负数");
        ensure!(has_account, "borrow_rate_annual 须启用 execution.account");
    }
    Ok(())
}

fn validate_execution_costs(execution: &ExecutionConfig) -> Result<()> {
    if execution.min_commission.is_some() || execution.impact.is_some() || execution.max_participation.is_some() {
        ensure!(execution.account.is_some(), "交易成本配置须启用 execution.account");
    }
    if let Some(v) = execution.min_commission {
        ensure!(v.is_finite() && v >= 0.0, "min_commission must be finite and nonnegative");
    }
    if let Some(ImpactModel::Sqrt { k }) = &execution.impact {
        ensure!(k.is_finite() && *k >= 0.0, "impact.k must be finite and nonnegative");
    }
    if let Some(v) = execution.max_participation {
        ensure!(v.is_finite() && 0.0 < v && v <= 1.0, "max_participation must be finite and within (0, 1]");
    }
    Ok(())
}

/// Validate the original backtest request before deserialization discards unknown fields.
pub fn validate_raw_strategy(raw: &Value) -> Result<()> {
    subprocess::reject_launch_keys(raw)?;
    let strategy = &raw["strategy"];
    let portfolio = &strategy["portfolio"];
    if !strategy["subprocess"].is_null() {
        ensure!(strategy["spec_version"].as_u64() == Some(2), "strategy.subprocess requires strategy.spec_version 2");
        ensure!(strategy["signals"].as_array().is_none_or(Vec::is_empty),
            "strategy.subprocess conflicts with signals");
        for field in ["select", "sizing", "scale", "exit", "overlay", "rebalance_config"] {
            ensure!(portfolio.get(field).is_none() && strategy.get(field).is_none(),
                "strategy.subprocess conflicts with {field}");
        }
    }
    for field in ["scale", "exit", "overlay"] {
        if let Some(value) = portfolio.get(field) {
            ensure!(value.is_array(), "strategy.portfolio.{field} must be an array");
        }
    }
    ensure!(
        portfolio["select"]["long"]["type"] != "match_long" && portfolio["selection"]["type"] != "match_long",
        "match_long is only valid for select.short",
    );
    let version = &strategy["spec_version"];
    ensure!(
        version.is_null() || matches!(version.as_u64(), Some(1 | 2)),
        "strategy.spec_version must be 1 or 2",
    );
    Ok(())
}

async fn validated_backtest_request(
    st: &Arc<EngineState>,
    actor: Actor,
    body: Result<Json<Box<RawValue>>, JsonRejection>,
) -> Result<(BacktestRequest, PreparedBacktest), Response> {
    // Preserve the submitted number tokens and Serde field paths for the typed pass.
    let Json(raw) = body.map_err(IntoResponse::into_response)?;
    let bytes = raw.get().as_bytes();
    let Json(value) = Json::<Value>::from_bytes(bytes).map_err(IntoResponse::into_response)?;
    let bad_request = |error: anyhow::Error| err_resp(StatusCode::BAD_REQUEST, error).into_response();
    validate_raw_strategy(&value).map_err(bad_request)?;
    let Json(req) = Json::<BacktestRequest>::from_bytes(bytes).map_err(|rejection| {
        // Keep the field path for invalid strategy data, including nested execution settings.
        if let JsonRejection::JsonDataError(error) = &rejection {
            let message = error.body_text();
            if let Some((_, field)) = message.split_once(": ")
                && field.starts_with("strategy.")
            {
                return err_resp(StatusCode::BAD_REQUEST, field).into_response();
            }
        }
        rejection.into_response()
    })?;
    blocking(st, move |st| {
        research::check_trial(&st.store, actor, req.hypothesis_id.as_deref(), req.window.has_oos())?;
        let mut prepared = st.prepare_backtest(&req)?;
        prepared.actor = Some(actor);
        Ok((req, prepared))
    }).await.map_err(IntoResponse::into_response)
}

async fn run_backtest_handler(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    body: Result<Json<Box<RawValue>>, JsonRejection>,
) -> Result<impl IntoResponse, Response> {
    let (req, prepared) = validated_backtest_request(&st, actor, body).await?;
    let summary = blocking(&st, move |st| st.execute_prepared_backtest(req, prepared)).await.map_err(IntoResponse::into_response)?;
    Ok((StatusCode::CREATED, Json(summary)))
}

fn preview_superseded() -> ApiError {
    typed_err_resp(StatusCode::CONFLICT, &BacktestCancelled.into(), "preview_superseded")
}

fn begin_preview(st: &EngineState, headers: &HeaderMap) -> Result<Option<PreviewTicket>, ApiError> {
    match (headers.get(PREVIEW_SESSION_HEADER), headers.get(PREVIEW_GEN_HEADER)) {
        (None, None) => Ok(None),
        (Some(session), Some(generation)) => {
            let session = session.as_bytes();
            if session.is_empty() || session.len() > 128 {
                return Err(err_resp(StatusCode::BAD_REQUEST, "preview session must contain 1–128 bytes"));
            }
            let generation = generation.to_str().ok().and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| err_resp(StatusCode::BAD_REQUEST, "preview generation must be a u64"))?;
            st.preview_sessions.lock().unwrap().begin(session, generation)
                .map(Some)
                .map_err(|_| preview_superseded())
        }
        _ => Err(err_resp(StatusCode::BAD_REQUEST, "both preview headers are required")),
    }
}

async fn preview_backtest_handler(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    headers: HeaderMap,
    body: Result<Json<Box<RawValue>>, JsonRejection>,
) -> Result<Response, Response> {
    let (req, prepared) = validated_backtest_request(&st, actor, body).await?;
    let ticket = begin_preview(&st, &headers).map_err(IntoResponse::into_response)?;
    let running = ticket.clone();
    let preview = blocking(&st, move |st| {
        st.preview_backtest_cancellable(req, prepared, &|| running.as_ref().is_some_and(PreviewTicket::is_cancelled))
    }).await;
    finish_preview(ticket.as_ref(), preview).map_err(IntoResponse::into_response)
}

fn finish_preview(
    ticket: Option<&PreviewTicket>,
    preview: Result<BacktestPreview, ApiError>,
) -> Result<Response, ApiError> {
    let response = preview.map(|preview| Json(preview).into_response());
    if ticket.is_some_and(PreviewTicket::is_cancelled) {
        return Err(preview_superseded());
    }
    response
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
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn get_trades_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(run_id): AxPath<String>,
    Query(q): Query<TradesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (trades, total) = tokio::task::spawn_blocking(move || {
        st.store.query_trades_page(
            &run_id,
            q.symbol.as_deref(),
            q.year,
            q.sort_by.as_deref(),
            q.offset.unwrap_or(0),
            q.limit.unwrap_or(500),
        )
    }).await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(([(TOTAL_COUNT_HEADER, total.to_string())], Json(trades)))
}

#[derive(Deserialize)]
struct SymbolsQuery {
    sort_by: Option<String>,
    limit: Option<usize>,
}

async fn get_symbols_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(run_id): AxPath<String>,
    Query(q): Query<SymbolsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    if !matches!(q.sort_by.as_deref(), None | Some("pnl" | "count")) {
        return Err(err_resp(StatusCode::BAD_REQUEST, "sort_by must be pnl or count"));
    }
    let rows = tokio::task::spawn_blocking(move || st.store.summarize_run_symbols(&run_id, q.sort_by.as_deref()))
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| {
            let status = if e.is::<qb_store::InvalidRunId>() {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            err_resp(status, e)
        })?;
    let mut rows = rows.ok_or_else(|| err_resp(StatusCode::NOT_FOUND, "run not found"))?;
    let total = rows.len();
    if let Some(limit) = q.limit {
        rows.truncate(limit.clamp(1, 5000));
    }
    Ok(([(TOTAL_COUNT_HEADER, total.to_string())], Json(rows)))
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
    timeframe: Option<Timeframe>,
}

async fn get_chart_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(instrument_id): AxPath<String>,
    Query(q): Query<ChartQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let bundle = blocking(&st, move |st| {
        st.build_chart_bundle_at(&instrument_id, q.source.as_deref(), q.universe.as_deref(), q.run_id.as_deref(), q.factor_id.as_deref(), q.timeframe)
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
    let mut shutdown_rx = st.subscribe_shutdown();
    if *shutdown_rx.borrow() {
        return;
    }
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

    loop {
        let next = tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            next = receiver.next() => next,
        };
        let Some(Ok(msg)) = next else { break };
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::HeaderValue;
    use qb_data::MarketPanel;
    use qb_schema::{TradeRecord, TradeSide};
    use serde_json::{Value, json};
    use std::time::Duration;

    #[tokio::test]
    async fn health_version_matches_package() {
        async fn request(
            mut service: impl axum::ServiceExt<axum::extract::Request, Response = Response, Error = std::convert::Infallible>,
            request: axum::extract::Request,
        ) -> Response {
            std::future::poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
            service.call(request).await.unwrap()
        }
        let router = Router::new().route("/api/v1/health", get(health));
        let req = axum::extract::Request::get("/api/v1/health")
            .body(axum::body::Body::empty()).unwrap();
        let response = request(router, req).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[cfg(unix)]
    mod security_segments { include!("../tests/w4a/security_segments.rs"); }

    #[cfg(unix)]
    mod raw_split_evidence {
        include!("../tests/w4a/raw_split_evidence.rs");
    }

    #[cfg(unix)]
    mod reference_symbols {
        use super::*;
        use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
        use arrow_ipc::writer::StreamWriter;
        use std::os::unix::fs::PermissionsExt;

        const SOURCE: &str = "reference-source";
        const UNIVERSE: &str = "reference-universe";
        const BENCHMARK: &str = "US:BEN";
        const SPY: &str = "US:SPY";
        const QQQ: &str = "US:QQQ";
        pub(super) const MEMBERS: &[&str] = &["US:AAA", "US:BBB", "US:CCC", "US:DDD", "US:EEE"];
        pub(super) const START: &str = "2024-01-01";
        pub(super) const END: &str = "2024-01-06";
        const BARS: i32 = 6;

        pub(super) fn write_bars(path: &Path, members: &[&str], extras: &[&str]) {
            let mut symbols: Vec<_> = members.iter().chain(extras).copied().collect();
            symbols.sort_unstable();
            let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
            let first = chrono::NaiveDate::parse_from_str(START, "%Y-%m-%d").unwrap();
            let first_day = (first - epoch).num_days() as i32;
            let rows: Vec<_> = symbols.iter().flat_map(|&symbol| {
                (0..BARS).map(move |t| {
                    let price = match symbol {
                        SPY => 200 + 2 * t,
                        QQQ => 50 + 2 * t,
                        BENCHMARK => 150 + t,
                        _ => {
                            let n = 1 + MEMBERS.iter().position(|&s| s == symbol).unwrap() as i32;
                            20 * n + n * n * t
                        }
                    };
                    (symbol, first_day + t, f64::from(price))
                })
            }).collect();
            let price = Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.2)));
            let batch = RecordBatch::try_from_iter([
                ("symbol", Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.0))) as ArrayRef),
                ("ts", Arc::new(Date32Array::from_iter_values(rows.iter().map(|r| r.1)))),
                ("open", price.clone()),
                ("high", price.clone()),
                ("low", price.clone()),
                ("close", price),
                ("volume", Arc::new(Float64Array::from_value(1_000_000.0, rows.len()))),
            ]).unwrap();
            let mut writer = StreamWriter::try_new(std::fs::File::create(path).unwrap(), &batch.schema()).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }

        fn fixture() -> (TestWorkspace, Arc<EngineState>) {
            let (workspace, state) = TestWorkspace::open();
            for (name, members, extras) in [
                ("chart", &MEMBERS[..1], &[][..]),
                ("chart-SPY", &MEMBERS[..1], &[SPY][..]),
                ("universe", MEMBERS, &[][..]),
                ("universe-SPY", MEMBERS, &[SPY][..]),
                ("universe-QQQ-SPY", MEMBERS, &[QQQ, SPY][..]),
                ("universe-BEN", MEMBERS, &[BENCHMARK][..]),
                ("universe-BEN-SPY", MEMBERS, &[BENCHMARK, SPY][..]),
                ("universe-BEN-QQQ-SPY", MEMBERS, &[BENCHMARK, QQQ, SPY][..]),
            ] {
                write_bars(&workspace.0.join(format!("{name}.arrow")), members, extras);
            }
            // Include pool-external bars only when the adapter request includes their symbols.
            let adapter = workspace.0.join("reference-adapter");
            std::fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*)
            printf '%s\n' '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"split","natural_order":"by_symbol","fields":["open","high","low","close","volume"]}}' ;;
        *'"op":"read"'*)
            case "$request" in
                *'"US:BBB"'*) file=universe ;;
                *) file=chart ;;
            esac
            for code in BEN QQQ SPY; do
                case "$request" in
                    *"\"US:$code\""*) file="$file-$code" ;;
                esac
            done
            if [ -f "$3/$file.arrow" ]; then
                printf '%s\n' '{"ok":true,"stream":true}'
                /bin/cat "$3/$file.arrow" || exit 1
            else
                printf '%s\n' '{"ok":false,"error":"unexpected symbol selection"}'
            fi ;;
        *) printf '%s\n' '{"ok":false,"error":"unexpected fixture operation"}' ;;
    esac
done
"#).unwrap();
            std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();
            state.data.update_registry(|registry| {
                registry.sources.insert(SOURCE.into(), SourceEntry {
                    name: "Reference fixtures".into(),
                    market: "US".into(),
                    frequency: "1d".into(),
                    timezone: "UTC".into(),
                    currency: "USD".into(),
                    adjustment: "split".into(),
                    path: workspace.0.display().to_string(),
                    adapter: adapter.display().to_string(),
                    kind: Default::default(),
                    delay: None,
                    ffill_max_age: None,
                    field_aggregations: Default::default(),
                    bars_per_year: Default::default(),
                    adapter_args: Default::default(),
                });
                registry.universes.insert(UNIVERSE.into(), UniverseEntry {
                    name: None,
                    market: "US".into(),
                    kind: qb_data::UniverseKind::Static,
                    symbols: MEMBERS.iter().map(|&s| s.to_string()).collect(),
                    source: None,
                    membership: None,
                });
                Ok(())
            }).unwrap();
            register(&state, "spy", r#"ref("US:SPY", close)"#);
            register(&state, "scaled", r#"close / ref("US:SPY", close)"#);
            (workspace, state)
        }

        fn register(state: &EngineState, id: &str, expression: &str) {
            state.register_factor(serde_json::from_value(json!({
                "id": id, "name": id, "source": {"type": "dsl", "expression": expression}
            })).unwrap()).unwrap();
        }

        #[test]
        fn factor_evaluation_loads_reference_symbol_outside_universe() {
            let (_workspace, state) = fixture();
            let universe = UniverseSel::Registered(UNIVERSE.into());
            let panel = state.data.factor_panel(SOURCE, &universe, None, None, &[], &[]).unwrap();
            assert_eq!(panel.symbols, MEMBERS);
            assert!(panel.resolve_symbol(SPY).is_none());
            let evaluated = state.evaluate_factor("scaled", &FactorEvalRequest {
                source_id: Some(SOURCE.into()),
                timeframe: None,
                universe_id: Some(UNIVERSE.into()),
                window: None,
                forward_days: 1,
                quantiles: 2,
                hypothesis_id: None,
            }).unwrap();
            assert_eq!(evaluated.factor_id, "scaled");
            assert_eq!(evaluated.ic_series.len(), BARS as usize - 2);
            assert!(evaluated.ic_series.iter().all(|point| point.value.is_finite()));
        }

        #[test]
        fn factor_correlation_merges_references_from_all_factors() {
            let (_workspace, state) = fixture();
            register(&state, "qqq", r#"close / ref("US:QQQ", close) + ref("US:SPY", close)"#);
            let correlation = state.factor_correlation(&FactorCorrelationRequest {
                factor_ids: vec!["scaled".into(), "qqq".into()],
                source_id: Some(SOURCE.into()),
                timeframe: None,
                universe_id: Some(UNIVERSE.into()),
                window: None,
                forward_days: 1,
            }).unwrap();
            assert_eq!(correlation.sample_dates, BARS as usize - 2);
            assert!((correlation.value_corr[0][1] - 1.0).abs() < 1e-12);
        }

        #[test]
        fn backtest_references_in_signals_and_filters_cannot_enter_the_portfolio() {
            let (_workspace, state) = fixture();
            let mut req: BacktestRequest = serde_json::from_value(json!({
                "source_id": SOURCE, "universe_id": UNIVERSE, "benchmark": BENCHMARK,
                "window": {"in_sample": [START, END]},
                "strategy": {
                    "id": "ref-backtest", "name": "Reference backtest",
                    "signals": [{"factor_id": "spy", "weight": 1.0}],
                    "portfolio": {
                        "direction": "long_only", "weighting": "equal", "rebalance": "daily",
                        "selection": {"type": "top_n", "n": 10}
                    }
                }
            })).unwrap();
            let (plain, _) = state.simulate_request(&req, state.prepare_backtest(&req).unwrap(), "signal-ref", false, &|| false).unwrap();
            let first_buys = |trades: &[TradeRecord]| -> Vec<String> {
                trades.iter()
                    .filter(|t| t.date == "2024-01-02" && t.side == TradeSide::Buy)
                    .map(|t| t.symbol.clone())
                    .collect()
            };
            assert_eq!(plain.composite_signal[..MEMBERS.len() + 2], [200.0; MEMBERS.len() + 2]);
            assert_eq!(first_buys(&plain.trades), MEMBERS);
            assert!(plain.trades.iter().all(|trade| MEMBERS.contains(&trade.symbol.as_str())));

            req.strategy.portfolio.filters = vec![r#"close < ref("US:QQQ", close)"#.into()];
            let start = shift_date(START, WARMUP_DAYS).unwrap();
            let (filtered, _) = state.simulate_request(&req, state.prepare_backtest(&req).unwrap(), "filter-ref", false, &|| false).unwrap();
            assert_eq!(first_buys(&filtered.trades), MEMBERS[..2]);
            assert!(filtered.trades.iter().all(|trade| MEMBERS.contains(&trade.symbol.as_str())));
            let panel = state.data.factor_panel(
                SOURCE, &UniverseSel::Registered(UNIVERSE.into()), Some(&start), Some(END),
                &[BENCHMARK.into(), QQQ.into(), SPY.into()], &[],
            ).unwrap();
            for symbol in [SPY, QQQ, BENCHMARK] {
                let s = panel.resolve_symbol(symbol).unwrap();
                assert!((0..panel.n_dates()).all(|t| !panel.is_member(t, s)), "{symbol}");
            }
        }

        #[test]
        fn chart_subseries_load_references_for_both_factor_scopes() {
            let (_workspace, state) = fixture();
            register(&state, "rank", r#"cs_rank(close / ref("US:SPY", close))"#);
            let chart = state.build_chart_bundle(MEMBERS[0], Some(SOURCE), Some(UNIVERSE), None, Some("spy")).unwrap();
            let points = &chart.sub_series[0].points;
            assert_eq!(points.iter().map(|p| p.value.expect("the reference factor must have a value on every chart bar")).collect::<Vec<_>>(), [200., 202., 204., 206., 208., 210.]);
            assert_eq!(points[0].date, START);
            assert_eq!(points.last().unwrap().date, END);
            let chart = state.build_chart_bundle(MEMBERS[0], Some(SOURCE), Some(UNIVERSE), None, Some("rank")).unwrap();
            assert_eq!(chart.sub_series[0].points.len(), BARS as usize);
            assert!(chart.sub_series[0].points.iter().all(|p| (p.value.expect("the cross-sectional rank must have a value on every chart bar") - 0.1).abs() < 1e-12));
        }
    }

    #[cfg(unix)]
    mod vwap_next {
        use super::*;
        use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
        use arrow_ipc::writer::StreamWriter;
        use std::os::unix::fs::PermissionsExt;

        const SYMBOL: &str = "US:AAA";
        const DATES: [&str; 6] = [
            "2024-01-02", "2024-01-03", "2024-01-08", "2024-01-09", "2024-01-16", "2024-01-17",
        ];

        fn fixture(vwap: Option<[Option<f64>; 6]>) -> (TestWorkspace, Arc<EngineState>) {
            let (workspace, state) = TestWorkspace::open();
            let day = |date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap().to_epoch_days();
            let prices = |values: [f64; 6]| Arc::new(Float64Array::from(values.to_vec())) as ArrayRef;
            let mut columns = vec![
                ("symbol", Arc::new(StringArray::from(vec![SYMBOL; DATES.len()])) as ArrayRef),
                ("ts", Arc::new(Date32Array::from(DATES.map(day).to_vec()))),
                ("open", prices([100.0, 103.0, 110.0, 120.0, 125.0, 127.0])),
                ("high", prices([122.0, 134.0, 148.0, 152.0, 153.0, 151.0])),
                ("low", prices([90.0, 92.0, 100.0, 106.0, 114.0, 115.0])),
                ("close", prices([104.0, 110.0, 116.0, 120.0, 129.0, 132.0])),
                ("volume", prices([1_000.0; 6])),
            ];
            if let Some(vwap) = vwap {
                columns.push(("vwap", Arc::new(Float64Array::from(vwap.to_vec()))));
            }
            let describe = json!({
                "ok": true, "result": {
                    "market": "US", "frequency": "1d", "timezone": "UTC", "currency": "USD",
                    "adjustment": "split", "natural_order": "by_symbol",
                    "fields": columns.iter().skip(2).map(|(name, _)| *name).collect::<Vec<_>>()
                }
            });
            let batch = RecordBatch::try_from_iter(columns).unwrap();
            let bars = std::fs::File::create(workspace.0.join("bars.arrow")).unwrap();
            let mut writer = StreamWriter::try_new(bars, &batch.schema()).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
            std::fs::write(workspace.0.join("describe.json"), format!("{describe}\n")).unwrap();
            let adapter = workspace.0.join("vwap-adapter");
            if vwap.is_some() {
                std::fs::File::create(workspace.0.join("requires-vwap")).unwrap();
            }
            std::fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) /bin/cat "$3/describe.json" ;;
        *'"op":"read"'*)
            if [ -f "$3/requires-vwap" ]; then
                case "$request" in
                    *'"vwap"'*) ;;
                    *) printf '%s\n' '{"ok":false,"error":"read must project vwap"}'; continue ;;
                esac
            fi
            printf '%s\n' '{"ok":true,"stream":true}'
            /bin/cat "$3/bars.arrow" || exit 1 ;;
        *) printf '%s\n' '{"ok":false,"error":"unexpected fixture operation"}' ;;
    esac
done
"#).unwrap();
            std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();
            state.data.update_registry(|registry| {
                registry.sources.insert("vwap-fixture".into(), SourceEntry {
                    name: "VWAP fixture".into(),
                    market: "US".into(),
                    frequency: "1d".into(),
                    timezone: "UTC".into(),
                    currency: "USD".into(),
                    adjustment: "split".into(),
                    path: workspace.0.display().to_string(),
                    adapter: adapter.display().to_string(),
                    kind: Default::default(),
                    delay: None,
                    ffill_max_age: None,
                    field_aggregations: Default::default(),
                    bars_per_year: Default::default(),
                    adapter_args: Default::default(),
                });
                registry.universes.insert("one".into(), UniverseEntry {
                    name: None,
                    market: "US".into(),
                    kind: qb_data::UniverseKind::Static,
                    symbols: vec![SYMBOL.into()],
                    source: None,
                    membership: None,
                });
                Ok(())
            }).unwrap();
            state.register_factor(serde_json::from_value(json!({
                "id": "score", "name": "Score", "source": {"type": "dsl", "expression": "close"}
            })).unwrap()).unwrap();
            (workspace, state)
        }

        async fn request(
            mut service: impl axum::ServiceExt<axum::extract::Request, Response = Response, Error = std::convert::Infallible>,
            path: &str,
            body: Option<Value>,
            status: StatusCode,
        ) -> Value {
            let request = match body {
                Some(body) => axum::extract::Request::post(path)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string())),
                None => axum::extract::Request::get(path).body(axum::body::Body::empty()),
            }.unwrap();
            std::future::poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
            let response = service.call(request).await.unwrap();
            let actual = response.status();
            let body = body_json(response).await;
            assert_eq!(actual, status, "{path}: {body}");
            body
        }

        #[tokio::test]
        async fn strategy_v2_coordinates_request_and_spec_timeframes() {
            let (_workspace, state) = fixture(None);
            let mut router = build_router(state.clone());
            let base = json!({
                "source_id": "vwap-fixture", "universe_id": "one", "benchmark": SYMBOL,
                "window": {"in_sample": [DATES[0], "2024-01-19"]},
                "strategy": {
                    "spec_version": 2, "id": "timeframe", "name": "Timeframe",
                    "signals": [{"factor_id": "score", "weight": 1.0}],
                    "portfolio": {
                        "select": {"type": "rank", "long": {"type": "top_n", "n": 1}},
                        "sizing": {"type": "inv_vol", "window": "2w"}
                    },
                    "execution_overrides": {"accounting": "weights"}
                }
            });
            for (path, success) in [
                ("/api/v1/runs/preview", StatusCode::OK),
                ("/api/v1/runs", StatusCode::CREATED),
            ] {
                for (strategy, top_level) in [(Some("1w"), None), (None, Some("1w")), (Some("1w"), Some("1w"))] {
                    let mut body = base.clone();
                    if let Some(timeframe) = strategy {
                        body["strategy"]["timeframe"] = json!(timeframe);
                    }
                    if let Some(timeframe) = top_level {
                        body["timeframe"] = json!(timeframe);
                    }
                    let response = request(router.as_service(), path, Some(body), success).await;
                    let summary = response.get("summary").unwrap_or(&response);
                    assert_eq!(summary["timeframe"], "1w");
                    assert_eq!(summary["spec"]["timeframe"], json!(strategy));
                }
                let before = state.store.list_runs().unwrap().len();
                let mut body = base.clone();
                body["timeframe"] = json!("1d");
                body["strategy"]["timeframe"] = json!("1w");
                let error = request(router.as_service(), path, Some(body), StatusCode::BAD_REQUEST).await;
                assert!(error["error"].as_str().unwrap().contains("timeframe"));
                assert_eq!(state.store.list_runs().unwrap().len(), before);
            }
            assert_eq!(state.store.list_runs().unwrap().len(), 3);
        }

        async fn assert_saved_fill(vwap: Option<[Option<f64>; 6]>, timeframe: &str, date: &str, price: f64) {
            let (_workspace, state) = fixture(vwap);
            let mut router = build_router(state);
            let body = json!({
                "source_id": "vwap-fixture", "universe_id": "one", "benchmark": SYMBOL,
                "timeframe": timeframe, "window": {"in_sample": [DATES[0], "2024-01-19"]},
                "strategy": {
                    "id": "vwap", "name": "VWAP next", "signals": [{"factor_id": "score", "weight": 1.0}],
                    "portfolio": {
                        "direction": "long_only", "weighting": "equal", "rebalance": "daily",
                        "rebalance_config": {"schedule": {"type": "every_n_bars", "n": 100}},
                        "selection": {"type": "top_n", "n": 1}
                    },
                    "execution_overrides": {"fill_price": "vwap_next"}
                }
            });
            let created = request(router.as_service(), "/api/v1/runs", Some(body), StatusCode::CREATED).await;
            assert_eq!(created["execution"]["fill_price"], "vwap_next");
            assert_eq!(created["timeframe"], timeframe);
            let path = format!("/api/v1/runs/{}", created["run_id"].as_str().unwrap());
            let saved = request(router.as_service(), &path, None, StatusCode::OK).await;
            assert_eq!(saved, created);
            let trades = request(router.as_service(), &format!("{path}/trades"), None, StatusCode::OK).await;
            let [trade] = trades.as_array().unwrap().as_slice() else { panic!("{trades}") };
            assert_eq!(trade["date"], date);
            assert_eq!(trade["symbol"], SYMBOL);
            assert_eq!(trade["side"], "buy");
            assert_eq!(trade["price"], price);
        }

        #[tokio::test]
        async fn vwap_next_without_column_uses_typical_price_instead_of_close() {
            assert_saved_fill(None, "1d", "2024-01-03", 112.0).await;
        }

        #[tokio::test]
        async fn vwap_next_with_column_uses_native_price() {
            let vwap = [Some(101.0), Some(107.0), None, None, Some(130.0), Some(132.0)];
            assert_saved_fill(Some(vwap), "1d", "2024-01-03", 107.0).await;
        }

        #[tokio::test]
        async fn vwap_next_native_equal_close_uses_native_price() {
            let vwap = [Some(101.0), Some(110.0), None, None, Some(130.0), Some(132.0)];
            assert_saved_fill(Some(vwap), "1d", "2024-01-03", 110.0).await;
        }

        #[tokio::test]
        async fn vwap_next_resampled_missing_cell_uses_aggregated_typical_price() {
            let vwap = [Some(101.0), Some(107.0), None, None, Some(130.0), Some(132.0)];
            assert_saved_fill(Some(vwap), "1w", "2024-01-08", 124.0).await;
        }

        #[tokio::test]
        async fn vwap_next_native_missing_cell_uses_typical_price() {
            let vwap = [Some(101.0), None, None, None, Some(130.0), Some(132.0)];
            assert_saved_fill(Some(vwap), "1d", "2024-01-03", 112.0).await;
        }
    }


    #[cfg(unix)]
    mod light_key {
        use super::{reference_symbols::{END, MEMBERS, START, write_bars}, *};
        use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray};
        use arrow_ipc::writer::StreamWriter;
        use std::{fs, os::unix::fs::PermissionsExt, process::Command, time::SystemTime};
        use tracing::{Event, Metadata, Subscriber, field::{Field, Visit}, span::{Attributes, Id, Record}};

        const ADAPTER: &str = r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3.description" ;;
        *'"op":"instruments"'*) cat "$3.instruments" ;;
        *'"op":"membership"'*) cat "$3.membership" ;;
        *'"op":"read"'*)
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3"
            ;;
        *) printf '%s\n' '{"ok":false,"error":"unknown fixture request"}' ;;
    esac
done
"#;
        const FACTOR: &str = "factor";

        #[derive(Clone, Default)]
        struct Counts {
            panels: Arc<AtomicUsize>,
            reads: Arc<AtomicUsize>,
            writes: Arc<AtomicUsize>,
        }

        // Observe actual panel construction, including builds served by the disk read cache.
        impl Subscriber for Counts {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.is_event() && matches!(metadata.target(), "qb_data::sources" | "qb_server::light_key_test")
            }

            fn new_span(&self, _: &Attributes<'_>) -> Id { unreachable!() }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}

            fn event(&self, event: &Event<'_>) {
                struct Message(String);
                impl Visit for Message {
                    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                        if field.name() == "message" {
                            self.0 = format!("{value:?}");
                        }
                    }
                }
                let mut message = Message(String::new());
                event.record(&mut message);
                let counter = match message.0.as_str() {
                    "mapping read" => &self.reads,
                    "mapping write" => &self.writes,
                    s if s.starts_with("built panel ") => &self.panels,
                    _ => return,
                };
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }

        impl Counts {
            fn panels(&self) -> usize {
                self.panels.load(Ordering::Relaxed)
            }

            fn io(&self) -> (usize, usize) {
                (self.reads.load(Ordering::Relaxed), self.writes.load(Ordering::Relaxed))
            }
        }

        fn isolated(name: &str, run: impl FnOnce()) {
            const CHILD: &str = "QB_LIGHT_KEY_TEST_CHILD";
            if std::env::var(CHILD).as_deref() == Ok(name) {
                run();
                return;
            }
            let root = TestWorkspace(std::env::temp_dir().join(format!("qb-light-key-{}", uuid::Uuid::new_v4())));
            fs::create_dir(&root.0).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("tests::light_key::{name}"), "--nocapture"])
                .env(CHILD, name)
                .env("TMPDIR", &root.0)
                .env("QB_READ_CACHE_DIR", root.0.join("reads"))
                .env("QB_TRUSTED_WORKSPACES", root.0.join("trust.json"))
                .output().unwrap();
            assert!(output.status.success(), "{}\n{}",
                String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }

        fn load(workspace: &TestWorkspace) -> Arc<EngineState> {
            EngineState::load_with_registry(&workspace.0, &workspace.0.join("registry.toml")).unwrap()
        }

        fn instruments(root: &Path, end: &str) {
            let rows: Vec<_> = MEMBERS.iter().map(|symbol| json!({"symbol": symbol, "start": START, "end": end})).collect();
            fs::write(root.join("bars.arrow.instruments"), format!("{}\n", json!({"ok": true, "result": rows}))).unwrap();
        }

        fn members(root: &Path, symbols: &[&str]) {
            let rows: Vec<_> = symbols.iter().map(|symbol| json!({"symbol": symbol, "start": START})).collect();
            fs::write(root.join("bars.arrow.membership"), format!("{}\n", json!({"ok": true, "result": rows}))).unwrap();
        }

        fn fixture() -> (TestWorkspace, Arc<EngineState>) {
            let (workspace, state) = TestWorkspace::open();
            let root = &workspace.0;
            let adapter = root.join("adapter");
            fs::write(&adapter, ADAPTER).unwrap();
            fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
            write_bars(&root.join("bars.arrow"), MEMBERS, &[]);
            instruments(root, END);
            members(root, MEMBERS);
            fs::write(root.join("bars.arrow.description"), format!("{}\n", json!({
                "ok": true, "result": {"market": "US", "frequency": "1d", "timezone": "UTC", "currency": "USD",
                    "adjustment": "split", "fields": ["open", "high", "low", "close", "volume"],
                    "natural_order": "by_symbol", "memberships": ["pool"]},
            }))).unwrap();
            state.data.update_registry(|registry| {
                registry.sources.insert("prices".into(), serde_json::from_value(json!({
                    "name": "Fixture prices", "market": "US", "frequency": "1d", "timezone": "UTC",
                    "currency": "USD", "adjustment": "split", "path": root.join("bars.arrow"), "adapter": adapter,
                }))?);
                registry.universes.insert("pool".into(), serde_json::from_value(json!({
                    "type": "static", "market": "US", "symbols": MEMBERS,
                }))?);
                Ok(())
            }).unwrap();
            factor(&state, json!({"type": "dsl", "expression": "close"}));
            (workspace, state)
        }

        fn factor(state: &EngineState, source: Value) {
            state.register_factor(serde_json::from_value(json!({
                "id": FACTOR, "name": FACTOR, "source": source,
            })).unwrap()).unwrap();
        }

        fn request() -> FactorEvalRequest {
            FactorEvalRequest {
                universe_id: Some("pool".into()), source_id: Some("prices".into()),
                forward_days: 1, quantiles: 2, ..Default::default()
            }
        }

        #[test]
        fn concurrent_panel_requests_build_once() {
            let (_workspace, state) = fixture();
            let start = std::sync::Barrier::new(8);
            let counts = Counts::default();
            std::thread::scope(|scope| {
                let workers: Vec<_> = (0..8).map(|_| scope.spawn(|| {
                    tracing::subscriber::with_default(counts.clone(), || {
                        start.wait();
                        state.data.panel("prices", &UniverseSel::Registered("pool".into()), None, None, &[]).unwrap()
                    })
                })).collect();
                let panels: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
                assert!(panels.iter().all(|p| Arc::ptr_eq(p, &panels[0])));
            });
            assert_eq!(counts.panels(), 1);
        }

        async fn post_warm(
            mut service: impl axum::ServiceExt<axum::extract::Request, Response = Response, Error = std::convert::Infallible>,
            req: FactorEvalRequest,
        ) -> StatusCode {
            let request = axum::extract::Request::post("/api/v1/panel/warm")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&req).unwrap())).unwrap();
            std::future::poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
            let response = service.call(request).await.unwrap();
            let status = response.status();
            assert!(to_bytes(response.into_body(), 1024).await.unwrap().is_empty(), "{status}");
            status
        }

        #[tokio::test]
        async fn warm_is_read_only_and_only_builds_latest_pending_panel() {
            let (_workspace, state) = fixture();
            let router = build_router(state.clone());
            let counts = || (
                state.store.list_runs().unwrap().len(),
                state.store.list_factor_evals(None, None).unwrap().len(),
                serde_json::to_value(state.store.trial_counts().unwrap()).unwrap(),
            );
            let before = counts();
            let mut huge = request();
            huge.window = Some(["0100-01-01".into(), "9999-01-01".into()]);
            state.data.update_registry(|registry| {
                let mut pool = registry.universes["pool"].clone();
                pool.symbols.extend((0..50).map(|i| format!("US:T{i}")));
                registry.universes.insert("large".into(), pool);
                Ok(())
            }).unwrap();
            huge.universe_id = Some("large".into());
            assert_eq!(post_warm(router.clone(), huge).await, StatusCode::NO_CONTENT);
            assert!(!WARM_QUEUE.lock().unwrap().running);

            // Hold the sole worker until all three HTTP responses have arrived.
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel();
            schedule_warm(Some(Box::new(move || {
                started.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(10)).unwrap();
            })));
            tokio::time::timeout(Duration::from_secs(5), ready).await.unwrap().unwrap();
            let bounded = |end: &str| FactorEvalRequest {
                window: Some([START.into(), end.into()]), ..request()
            };
            for end in ["2024-01-03", "2024-01-04", END] {
                assert_eq!(post_warm(router.clone(), bounded(end)).await, StatusCode::ACCEPTED);
            }
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while WARM_QUEUE.lock().unwrap().running {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.unwrap();
            assert_eq!(post_warm(router, bounded(END)).await, StatusCode::NO_CONTENT);
            for end in ["2024-01-03", "2024-01-04"] {
                assert!(state.data.plan_panel_warm(
                    "prices".into(), "pool".into(), Some(shift_date(START, WARMUP_DAYS).unwrap()),
                    Some(end.into()), None,
                ).unwrap().is_some());
            }
            assert_eq!(counts(), before);
        }

        fn evaluate(
            state: &EngineState, req: &FactorEvalRequest, actor: Actor,
        ) -> (Result<String>, Counts) {
            let counts = Counts::default();
            let result = tracing::subscriber::with_default(counts.clone(), || state.evaluate_factor_as(
                FACTOR, req, actor, Some,
                |evaluation| Ok(serde_json::to_value(evaluation)?.to_string()),
            ));
            (result, counts)
        }

        fn cold(state: &EngineState) -> String {
            let (result, counts) = evaluate(state, &request(), Actor::Human);
            let result = result.unwrap();
            assert_eq!(counts.panels(), 1);
            result
        }

        fn assert_hit(state: &EngineState, req: &FactorEvalRequest, actor: Actor) -> String {
            let (result, counts) = evaluate(state, req, actor);
            assert_eq!(counts.panels(), 0);
            assert_eq!(counts.io(), (1, 0));
            result.unwrap()
        }

        fn rebuild_after(change: impl FnOnce(&TestWorkspace, &EngineState)) {
            let (workspace, state) = fixture();
            cold(&state);
            change(&workspace, &state);
            drop(state);
            let state = load(&workspace);
            let rebuilt = cold(&state);
            assert_eq!(assert_hit(&state, &request(), Actor::Human), rebuilt);
        }

        #[test]
        fn restart_reuses_wire_bytes() {
            isolated("restart_reuses_wire_bytes", || {
                let (workspace, state) = fixture();
                let initial = cold(&state);
                drop(state);
                let state = load(&workspace);
                assert_eq!(assert_hit(&state, &request(), Actor::Human), initial);
                assert_eq!(assert_hit(&state, &request(), Actor::Human), initial);
                assert_eq!(state.store.list_factor_evals(None, None).unwrap().len(), 1);
            });
        }

        #[test]
        fn adapter_binary_invalidates() {
            isolated("adapter_binary_invalidates", || {
                rebuild_after(|workspace, _| {
                    fs::write(workspace.0.join("adapter"), format!("{ADAPTER}\n# rebuilt\n")).unwrap();
                });
            });
        }

        #[test]
        fn instruments_invalidates() {
            isolated("instruments_invalidates", || {
                rebuild_after(|workspace, _| instruments(&workspace.0, "2024-01-07"));
            });
        }

        #[test]
        fn registry_fields_invalidate() {
            isolated("registry_fields_invalidate", || {
                for field in ["name", "bars_per_year", "adapter_args"] {
                    rebuild_after(|_, state| {
                        state.data.update_registry(|registry| {
                            let entry = registry.sources.get_mut("prices").unwrap();
                            match field {
                                "name" => entry.name.push_str(" updated"),
                                "bars_per_year" => { entry.bars_per_year.insert(Timeframe::D1, 250.0); }
                                _ => { entry.adapter_args.insert("fixture_version".into(), "updated".into()); }
                            }
                            Ok(())
                        }).unwrap();
                    });
                }
            });
        }

        fn advance_mtime(path: &Path) {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() + Duration::from_secs(2)).unwrap();
        }

        #[test]
        fn artifact_stamp_invalidates() {
            isolated("artifact_stamp_invalidates", || {
                let (workspace, mut state) = fixture();
                let path = workspace.0.join("factor.csv");
                let rows = MEMBERS.iter().enumerate().map(|(i, symbol)| format!("{START},{symbol},{i}\n")).collect::<String>();
                let original = format!("date,symbol,value\n{rows}");
                fs::write(&path, &original).unwrap();
                factor(&state, json!({
                    "type": "artifact", "path": "factor.csv",
                    "date_col": "date", "symbol_col": "symbol", "value_col": "value",
                }));
                let initial = cold(&state);

                drop(state);
                advance_mtime(&path);
                state = load(&workspace);
                assert_eq!(cold(&state), initial);
                assert_eq!(assert_hit(&state, &request(), Actor::Human), initial);

                drop(state);
                let updated = original.replace(",0\n", ",9\n");
                assert_ne!(updated, original);
                assert_eq!(updated.len(), original.len());
                fs::write(&path, updated).unwrap();
                state = load(&workspace);
                cold(&state);
            });
        }

        fn side_input_bytes(field: &str, version: usize, events: bool) -> Vec<u8> {
            let day = chrono::NaiveDate::parse_from_str(START, "%Y-%m-%d").unwrap();
            let day_index = (day - chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()).num_days() as i32;
            let mut cols = vec![("symbol", Arc::new(StringArray::from_iter_values(MEMBERS.iter().copied())) as ArrayRef)];
            if events {
                let time = day.and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp_millis();
                let times = Arc::new(TimestampMillisecondArray::from(vec![time; MEMBERS.len()]).with_timezone("UTC"));
                cols.extend([("event_time", times.clone() as ArrayRef), ("available_at", times)]);
                cols.push((field, Arc::new(Float64Array::from_iter_values((0..MEMBERS.len()).map(|i| (i * version) as f64)))));
            } else {
                cols.push(("ts", Arc::new(Date32Array::from(vec![day_index; MEMBERS.len()]))));
                cols.push((field, Arc::new(StringArray::from_iter_values((0..MEMBERS.len()).map(|i| format!("group-{}", i % version))))));
            }
            let batch = RecordBatch::try_from_iter(cols).unwrap();
            let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
            writer.write(&batch).unwrap();
            writer.into_inner().unwrap()
        }

        #[test]
        fn dataset_version_invalidates() {
            isolated("dataset_version_invalidates", || {
                let (workspace, state) = fixture();
                let register = |state: &EngineState, scale| qb_data::dataset::register_from_ipc(
                    &state.data, "dataset", None, "fixture".into(),
                    side_input_bytes("score", scale, false).as_slice(),
                ).unwrap();
                let original = register(&state, 1);
                factor(&state, json!({"type": "dsl", "expression": "group_rank(close, score)"}));
                cold(&state);
                assert_ne!(register(&state, 2).sha256, original.sha256);
                drop(state);
                cold(&load(&workspace));
            });
        }

        #[test]
        fn event_version_invalidates() {
            isolated("event_version_invalidates", || {
                let (workspace, mut state) = fixture();
                let root = &workspace.0;
                let event_file = root.join("events.arrow");
                fs::write(&event_file, side_input_bytes("news_score", 1, true)).unwrap();
                fs::copy(root.join("bars.arrow.instruments"), root.join("events.arrow.instruments")).unwrap();
                fs::write(root.join("events.arrow.description"), format!("{}\n", json!({
                    "ok": true, "result": {"kind": "events", "market": "US", "frequency": "events", "timezone": "UTC",
                        "currency": "USD", "adjustment": "raw", "fields": ["news_score"], "natural_order": "by_symbol"},
                }))).unwrap();
                state.data.update_registry(|registry| {
                    registry.sources.insert("news".into(), serde_json::from_value(json!({
                        "name": "Fixture news", "kind": "events", "market": "US", "frequency": "events", "timezone": "UTC",
                        "currency": "USD", "adjustment": "raw", "path": event_file, "adapter": root.join("adapter"),
                    }))?);
                    Ok(())
                }).unwrap();
                factor(&state, json!({"type": "dsl", "expression": "close + news_score"}));
                let initial = cold(&state);
                drop(state);
                state = load(&workspace);
                assert_eq!(assert_hit(&state, &request(), Actor::Human), initial);
                drop(state);
                fs::write(&event_file, side_input_bytes("news_score", 2, true)).unwrap();
                advance_mtime(&event_file);
                cold(&load(&workspace));
            });
        }

        #[test]
        fn pit_membership_invalidates() {
            isolated("pit_membership_invalidates", || {
                let (workspace, state) = fixture();
                state.data.update_registry(|registry| {
                    let universe = registry.universes.get_mut("pool").unwrap();
                    universe.kind = UniverseKind::Membership;
                    universe.source = Some("prices".into());
                    Ok(())
                }).unwrap();
                let initial = cold(&state);
                drop(state);
                // Change only the effective date. The same symbols still go to the adapter.
                let path = workspace.0.join("bars.arrow.membership");
                let json = fs::read_to_string(&path).unwrap();
                fs::write(&path, json.replacen(START, "2024-01-02", 1)).unwrap();
                let state = load(&workspace);
                assert_ne!(cold(&state), initial);
            });
        }

        #[test]
        fn full_factor_spec_invalidates() {
            isolated("full_factor_spec_invalidates", || {
                rebuild_after(|_, state| factor(state, json!({"type": "dsl", "expression": "-close"})));
                rebuild_after(|_, state| {
                    let mut factor = state.factor(FACTOR).unwrap();
                    factor.requires.push("volume".into());
                    state.store.upsert_factor(&factor).unwrap();
                });
            });
        }

        #[test]
        fn fresh_reads_does_not_access_mapping() {
            isolated("fresh_reads_does_not_access_mapping", || {
                let (_workspace, mut state) = fixture();
                cold(&state);
                let registry = state.data.registry();
                let fresh = state.data.from_snapshot(
                    "prices", registry.sources["prices"].clone(), "pool", registry.universes["pool"].clone(), None,
                ).unwrap();
                Arc::get_mut(&mut state).unwrap().data = fresh;
                let (result, counts) = evaluate(&state, &request(), Actor::Human);
                // Registered-universe factor evals still follow the frozen-manager guard.
                assert!(result.unwrap_err().to_string().contains("frozen universe selection"));
                assert_eq!(counts.io(), (0, 0));
            });
        }

        #[test]
        fn hypothesis_and_origin_keep_trial_and_oos_semantics() {
            isolated("hypothesis_and_origin_keep_trial_and_oos_semantics", || {
                let (workspace, mut state) = fixture();
                for id in ["one", "two"] {
                    state.store.create_hypothesis(serde_json::from_value(json!({
                        "id": id, "title": id, "statement": "fixture hypothesis",
                    })).unwrap(), Actor::Human).unwrap();
                }
                // A factor evaluation must continue to work for an agent with no OOS budget left.
                state.store.consume_oos_budget("one", OosAccessKind::Preview, &[START.into(), END.into()]).unwrap();
                let variants = [("one", Actor::Human), ("one", Actor::Agent), ("two", Actor::Agent)];
                for (id, actor) in variants {
                    let req = FactorEvalRequest { hypothesis_id: Some(id.into()), ..request() };
                    let (result, counts) = evaluate(&state, &req, actor);
                    result.unwrap();
                    assert_eq!(counts.io(), (1, 1));
                }
                drop(state);
                state = load(&workspace);
                for (id, actor) in variants {
                    let req = FactorEvalRequest { hypothesis_id: Some(id.into()), ..request() };
                    assert_hit(&state, &req, actor);
                }
                assert_eq!(state.store.trial_counts().unwrap().total_evals, 3);
                let one = state.store.hypothesis_detail("one").unwrap();
                assert_eq!(one.eval_ids.len(), 2);
                assert_eq!(one.hypothesis.oos_used, 1);
                let two = state.store.hypothesis_detail("two").unwrap();
                assert_eq!(two.eval_ids.len(), 1);
                assert_eq!(two.hypothesis.oos_used, 0);
                state.store.archive_hypothesis("one").unwrap();
                let req = FactorEvalRequest { hypothesis_id: Some("one".into()), ..request() };
                let (result, counts) = evaluate(&state, &req, Actor::Agent);
                assert!(result.is_err());
                assert_eq!(counts.io(), (0, 0));
            });
        }

        #[test]
        fn missing_scope_falls_back_and_backfills() {
            isolated("missing_scope_falls_back_and_backfills", || {
                let (workspace, state) = fixture();
                let initial = cold(&state);
                let req = request();
                let binding = state.bind(req.universe_id.as_deref(), req.source_id.as_deref()).unwrap();
                let factor = state.factor(FACTOR).unwrap();
                let analysis = qb_dsl::analyze("close").unwrap();
                let inputs = evidence::RunPanels::pin(&state.data, "prices", factor.requires.iter(), None, false).unwrap();
                let key = state.factor_eval_light_key(FACTOR, &factor, &binding, &req, Actor::Human, Some(&analysis), &inputs).unwrap();
                state.store.save_factor_eval_light(&key, "absent_scope").unwrap();
                drop(state);
                let state = load(&workspace);
                assert_eq!(cold(&state), initial);
                assert_eq!(assert_hit(&state, &req, Actor::Human), initial);
                assert_eq!(state.store.list_factor_evals(None, None).unwrap().len(), 1);
            });
        }

        #[test]
        fn concurrent_evaluations_share_a_scope() {
            isolated("concurrent_evaluations_share_a_scope", || {
                let (workspace, state) = fixture();
                let barrier = std::sync::Barrier::new(2);
                let result = std::thread::scope(|scope| {
                    let call = || {
                        barrier.wait();
                        evaluate(&state, &request(), Actor::Human).0.unwrap()
                    };
                    let first = scope.spawn(call);
                    let second = scope.spawn(call);
                    let first = first.join().unwrap();
                    assert_eq!(first, second.join().unwrap());
                    first
                });
                assert_eq!(state.store.list_factor_evals(None, None).unwrap().len(), 1);
                drop(state);
                assert_eq!(assert_hit(&load(&workspace), &request(), Actor::Human), result);
            });
        }

        #[test]
        fn instruments_failure_keeps_the_full_path() {
            isolated("instruments_failure_keeps_the_full_path", || {
                let (workspace, state) = fixture();
                let initial = cold(&state);
                drop(state);
                fs::write(workspace.0.join("bars.arrow.instruments"), "{\"ok\":false,\"error\":\"unavailable\"}\n").unwrap();
                let state = load(&workspace);
                let (result, counts) = evaluate(&state, &request(), Actor::Human);
                assert_eq!(result.unwrap(), initial);
                assert_eq!(counts.panels(), 1);
                assert_eq!(counts.io(), (0, 0));
            });
        }
    }

    struct TestWorkspace(PathBuf);

    impl TestWorkspace {
        fn open() -> (Self, Arc<EngineState>) {
            let dir = Self(std::env::temp_dir().join(format!("qb-server-{}", uuid::Uuid::new_v4())));
            std::fs::create_dir(&dir.0).unwrap();
            std::fs::write(dir.0.join("quant-bench.toml"), "[workspace]\nname = 'Test'\n").unwrap();
            let state = EngineState::load_with_registry(&dir.0, &dir.0.join("registry.toml")).unwrap();
            (dir, state)
        }
    }

    impl Drop for TestWorkspace {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn shutdown_is_visible_to_late_websocket_subscribers() {
        let (_workspace, state) = TestWorkspace::open();
        state.request_shutdown();
        assert!(*state.subscribe_shutdown().borrow());
    }

    fn panel() -> Arc<MarketPanel> {
        Arc::new(MarketPanel::from_prices(
            vec!["2024-01-01".into(), "2024-01-02".into(), "2024-01-03".into()],
            vec!["US:SPY".into()],
            vec![9.0, 10.0, 11.0],
            vec![10.0, 11.0, 12.0],
            vec![0.0; 3],
            vec![true; 3],
        ))
    }

    fn preview_fixture(panel: &MarketPanel) -> BacktestPreview {
        let strategy = serde_json::from_value(json!({
            "id": "test", "name": "Test",
            "signals": [{"factor_id": "close", "weight": 1.0}],
            "portfolio": {"direction":"long_only","selection":{"type":"top_n","n":1},
                "weighting":"equal","rebalance":"daily"}
        })).unwrap();
        let context = qb_backtest::RunContext {
            window: qb_schema::RunWindow {
                in_sample: [panel.bar_label(0), panel.bar_label(2)],
                ..Default::default()
            },
            benchmark: "US:SPY".into(),
            execution: ExecutionConfig::preset("US"),
            cost_sensitivity_bps: vec![],
        };
        let factors = HashMap::from([("close".into(), &panel.close)]);
        let run = qb_backtest::run_backtest(panel, &factors, &strategy, &context, "test", 0).unwrap();
        BacktestPreview { summary: run.summary, equity_curve: run.equity_curve }
    }

    async fn body_json(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), 10 * 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn run_and_preview_return_json_400_for_invalid_rebalance_config() {
        async fn post_json(
            mut router: impl axum::ServiceExt<axum::extract::Request, Response = Response, Error = std::convert::Infallible>,
            path: &str,
            body: Value,
        ) -> Response {
            let request = axum::extract::Request::post(path)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string())).unwrap();
            std::future::poll_fn(|cx| router.poll_ready(cx)).await.unwrap();
            router.call(request).await.unwrap()
        }

        let (_dir, state) = TestWorkspace::open();
        let mut router = build_router(state);
        let valid = json!({
            "strategy": preview_fixture(&panel()).summary.spec,
            "window": {"in_sample": ["2024-01-01", "2024-01-03"]}
        });
        for path in ["/api/v1/runs", "/api/v1/runs/preview"] {
            for (config, field) in [
                (json!({"schedule":{"type":"every_n_bars","n":0}}), "schedule.n"),
                (json!({"schedule":{"type":"calendar","period":"day","nth_bar":0}}), "schedule.nth_bar"),
                (json!({"schedule":{"type":"every_n_bars","n":1},"drift_trigger":0.0}), "drift_trigger"),
                (json!({"schedule":{"type":"every_n_bars","n":1},"min_trade_weight":-0.1}), "min_trade_weight"),
                (json!({"schedule":{"type":"every_n_bars","n":1},"min_trade_weight":1.0}), "min_trade_weight"),
                (json!({"schedule":{"type":"every_n_bars","n":-1}}), "schedule"),
                (json!({"schedule":{"type":"calendar","period":"day","nth_bar":2147483648_i64}}), "schedule"),
                (json!({"schedule":{"type":"calendar","period":"week"}}), "schedule"),
                (json!({"schedule":{"type":"quarterly"}}), "schedule"),
            ] {
                let mut body = valid.clone();
                body["strategy"]["portfolio"]["rebalance_config"] = config;
                let response = post_json(router.as_service(), path, body).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
                let body = body_json(response).await;
                let error = body["error"].as_str().unwrap();
                assert!(error.contains(&format!("rebalance_config.{field}")), "{path}: {error}");
            }
        }
    }

    #[test]
    fn legacy_and_structured_schedules_produce_identical_json_with_warmup() {
        use qb_schema::{CalendarPeriod, RebalanceConfig, RebalanceSchedule, RebalanceTrigger, Timeframe};

        let dates = ["2020-12-30", "2020-12-31", "2021-01-01", "2021-01-04", "2021-01-05",
                     "2021-01-29", "2021-02-01", "2021-02-02", "2021-02-03"];
        for (timeframe, per_day) in [(Timeframe::D1, 1), (Timeframe::H4, 2)] {
            let n = dates.len() * per_day;
            let prices: Vec<_> = (0..n).flat_map(|t| [100.0 + t as f64, 120.0 - t as f64]).collect();
            let mut panel = MarketPanel::from_prices(
                dates.iter().flat_map(|day| std::iter::repeat_n(day.to_string(), per_day)).collect(),
                vec!["US:SPY".into(), "US:QQQ".into()], prices.clone(), prices,
                vec![0.0; n * 2], vec![true; n * 2],
            );
            if timeframe == Timeframe::H4 {
                for (t, bar) in panel.bars.iter_mut().enumerate() {
                    *bar += (t % per_day) as i64 * 4 * 3_600_000;
                }
                panel.bar_to_idx = panel.bars.iter().enumerate().map(|(t, &bar)| (bar, t)).collect();
                panel.timeframe = timeframe;
            }
            let ctx = qb_backtest::RunContext {
                window: qb_schema::RunWindow {
                    in_sample: [panel.bar_label(2 * per_day - 1), panel.bar_label(n - 1)],
                    ..Default::default()
                },
                benchmark: "US:SPY".into(),
                execution: ExecutionConfig::preset("US"),
                cost_sensitivity_bps: vec![0.0, 13.0],
            };
            let factors = HashMap::from([("close".into(), (0..n).flat_map(|t| {
                if t % 3 == 0 { [2.0, 1.0] } else { [1.0, 2.0] }
            }).collect::<Vec<_>>())]);
            for (legacy, period) in [
                (RebalanceSchedule::Daily, CalendarPeriod::Day),
                (RebalanceSchedule::WeeklyMon, CalendarPeriod::Week),
                (RebalanceSchedule::MonthlyFirst, CalendarPeriod::Month),
            ] {
                let mut spec = preview_fixture(&self::panel()).summary.spec;
                spec.portfolio.rebalance = Some(legacy);
                let old = qb_backtest::run_backtest(&panel, &factors, &spec, &ctx, "equivalence", 0).unwrap();
                assert!(!old.trades.is_empty());
                spec.portfolio.rebalance_config = Some(RebalanceConfig {
                    schedule: RebalanceTrigger::Calendar { period, nth_bar: 1 },
                    drift_trigger: None,
                    min_trade_weight: None,
                });
                let new = qb_backtest::run_backtest(&panel, &factors, &spec, &ctx, "equivalence", 0).unwrap();
                assert_eq!(serde_json::to_vec(&old.equity_curve).unwrap(), serde_json::to_vec(&new.equity_curve).unwrap(), "{timeframe:?} {period:?} equity");
                assert_eq!(serde_json::to_vec(&old.trades).unwrap(), serde_json::to_vec(&new.trades).unwrap(), "{timeframe:?} {period:?} trades");
                assert_eq!(serde_json::to_vec(&old.summary.metrics).unwrap(), serde_json::to_vec(&new.summary.metrics).unwrap(), "{timeframe:?} {period:?} metrics");
                assert_eq!(serde_json::to_vec(&old.summary.cost_sensitivity).unwrap(), serde_json::to_vec(&new.summary.cost_sensitivity).unwrap(), "{timeframe:?} {period:?} cost grid");
            }
        }
    }

    #[tokio::test]
    async fn symbols_and_trades_return_totals_and_distinguish_empty_runs() {
        let (_dir, state) = TestWorkspace::open();
        let mut run = preview_fixture(&panel()).summary;
        run.run_id = "empty".into();
        state.store.save_run(&run, &[], &[]).unwrap();

        run.run_id = "many".into();
        let trades: Vec<_> = (0..5102).map(|id| TradeRecord {
            segment: None,
            id: format!("{id:04}"),
            run_id: run.run_id.clone(),
            date: "2024-01-02".into(),
            symbol: if id < 5100 { "US:SPY" } else { "US:QQQ" }.into(),
            side: TradeSide::Sell,
            price: 10.0,
            weight_before: 0.5,
            weight_after: 0.25,
            weight_delta: -0.25,
            realized_pnl_pct: Some(0.0),
            holding_days: Some(1),
            reason: String::new(),
            quantity: None,
            partial: None,
        }).collect();
        state.store.save_run(&run, &[], &trades).unwrap();

        let symbols = |id: &str, sort: Option<&str>, limit| {
            get_symbols_handler(
                State(state.clone()), AxPath(id.to_owned()),
                Query(SymbolsQuery { sort_by: sort.map(str::to_owned), limit }),
            )
        };
        let response = symbols("many", Some("count"), Some(0)).await.unwrap().into_response();
        assert_eq!(response.headers()[TOTAL_COUNT_HEADER], "2");
        let payload = body_json(response).await;
        assert_eq!(payload.as_array().unwrap().len(), 1);
        assert_eq!(payload[0]["trade_count"], 5100);
        assert_eq!(payload[0]["win_rate"], 0.0);
        assert_eq!(payload[0]["ending_weight"], 0.25);
        let response = symbols("empty", None, None).await.unwrap().into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[TOTAL_COUNT_HEADER], "0");
        assert_eq!(body_json(response).await, json!([]));
        for (id, sort, status) in [
            ("missing", None, StatusCode::NOT_FOUND),
            ("a.b", None, StatusCode::BAD_REQUEST),
            ("many", Some("date"), StatusCode::BAD_REQUEST),
        ] {
            assert_eq!(symbols(id, sort, None).await.err().unwrap().0, status);
        }

        for (id, offset, total, expected) in [
            ("many", 5098, "5100", vec!["5098", "5099"]),
            ("many", 5100, "5100", vec![]),
            ("missing", 0, "0", vec![]),
        ] {
            let response = get_trades_handler(
                State(state.clone()), AxPath(id.into()),
                Query(TradesQuery {
                    symbol: Some("us:spy".into()), year: Some(2024), sort_by: Some("pnl_desc".into()),
                    offset: Some(offset), limit: Some(2),
                }),
            ).await.unwrap().into_response();
            assert_eq!(response.headers()[TOTAL_COUNT_HEADER], total);
            let payload = body_json(response).await;
            let ids: Vec<_> = payload.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
            assert_eq!(ids, expected);
        }
    }

    #[tokio::test]
    async fn preview_headers_and_final_response_enforce_latest_generation() {
        let (_dir, state) = TestWorkspace::open();
        let mut headers = HeaderMap::new();
        assert!(begin_preview(&state, &headers).unwrap().is_none());
        assert_eq!(finish_preview(None, Ok(preview_fixture(&panel()))).unwrap().status(), StatusCode::OK);
        headers.insert(PREVIEW_GEN_HEADER, HeaderValue::from_static("0"));
        assert_eq!(begin_preview(&state, &headers).err().unwrap().0, StatusCode::BAD_REQUEST);
        for session in [String::new(), "x".repeat(129)] {
            headers.insert(PREVIEW_SESSION_HEADER, session.parse().unwrap());
            assert_eq!(begin_preview(&state, &headers).err().unwrap().0, StatusCode::BAD_REQUEST);
        }
        headers.insert("X-QB-Preview-Session", HeaderValue::from_static("session"));
        headers.remove(PREVIEW_GEN_HEADER);
        assert_eq!(begin_preview(&state, &headers).err().unwrap().0, StatusCode::BAD_REQUEST);
        for invalid in ["-1", "1.0", "18446744073709551616", " "] {
            headers.insert(PREVIEW_GEN_HEADER, invalid.parse().unwrap());
            assert_eq!(begin_preview(&state, &headers).err().unwrap().0, StatusCode::BAD_REQUEST);
        }
        headers.insert("X-QB-Preview-Gen", HeaderValue::from_static("0"));
        let old = begin_preview(&state, &headers).unwrap().unwrap();
        let duplicate = begin_preview(&state, &headers).err().unwrap().into_response();
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(duplicate).await, json!({"error":"preview_superseded","error_code":"preview_superseded","params":{}}));

        let completed = preview_fixture(&panel());
        headers.insert(PREVIEW_GEN_HEADER, HeaderValue::from_static("1"));
        let current = begin_preview(&state, &headers).unwrap().unwrap();
        assert_eq!(finish_preview(Some(&current), Ok(completed.clone())).unwrap().status(), StatusCode::OK);
        for late in [Ok(completed), Err(err_resp(StatusCode::BAD_REQUEST, "old error"))] {
            let response = finish_preview(Some(&old), late).unwrap_err().into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(body_json(response).await, json!({"error":"preview_superseded","error_code":"preview_superseded","params":{}}));
        }
        headers.insert(PREVIEW_GEN_HEADER, HeaderValue::from_static("0"));
        assert_eq!(begin_preview(&state, &headers).err().unwrap().0, StatusCode::CONFLICT);
    }

    #[test]
    fn preview_sessions_keep_a_bounded_lru_and_isolate_generations() {
        let mut sessions = PreviewSessions::default();
        let first = sessions.begin(b"keep", 0).unwrap();
        let evicted = sessions.begin(b"evict", u64::MAX).unwrap();
        for id in 2..PREVIEW_SESSION_LIMIT {
            sessions.begin(&id.to_be_bytes(), 0).unwrap();
        }
        let current = sessions.begin(b"keep", 1).unwrap();
        assert!(first.is_cancelled());
        let other = sessions.begin(b"new", 0).unwrap();
        assert_eq!(sessions.sessions.len(), PREVIEW_SESSION_LIMIT);
        assert!(!sessions.sessions.contains_key(&b"evict"[..]));
        assert!(!evicted.is_cancelled());
        assert!(!current.is_cancelled());
        assert!(!other.is_cancelled());
        assert!(sessions.begin(b"keep", 1).is_err());
        assert!(!sessions.begin(b"evict", 0).unwrap().is_cancelled());
    }

    #[tokio::test]
    async fn superseded_factor_work_leaves_only_completed_matrices_in_cache() {
        let (_dir, state) = TestWorkspace::open();
        let cache = state.data.factor_cache();
        let panel = cache.snapshot(panel());
        let register = |expression: &str| state.register_factor(serde_json::from_value(json!({
            "id": expression, "name": expression, "version": "1.0.0", "category": "test",
            "source": {"type": "dsl", "expression": expression}
        })).unwrap()).unwrap();
        let close = register("close");
        let open = register("open");
        let old = state.preview_sessions.lock().unwrap().begin(b"session", 0).unwrap();
        let (reached_next, reached) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let gate = Mutex::new(Some(reached_next));
        let wait = Mutex::new(wait);
        let work_panel = panel.clone();
        let work_state = state.clone();
        let factors = [close.clone(), open.clone()];
        let work = tokio::spawn(async move {
            blocking(&work_state, move |state| {
                let checks = std::sync::atomic::AtomicUsize::new(0);
                let universe = UniverseSel::Symbols(work_panel.symbols.clone());
                state.factor_matrices(&work_panel, &universe, None, factors.iter(), &|| {
                    if checks.fetch_add(1, Ordering::Relaxed) == 1 {
                        gate.lock().unwrap().take().unwrap().send(()).unwrap();
                        wait.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    old.is_cancelled()
                }, &mut DividendWarning::default())
            }).await
        });
        tokio::time::timeout(Duration::from_secs(5), reached).await.unwrap().unwrap();
        let new = state.preview_sessions.lock().unwrap().begin(b"session", 1).unwrap();
        release.send(()).unwrap();
        let response = work.await.unwrap().unwrap_err().into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(response).await, json!({"error":"preview_superseded","error_code":"preview_superseded","params":{}}));
        let completed = cache.get_or_compute(&panel, &close.source, None, || panic!("completed matrix lost")).unwrap();
        assert_eq!(completed.as_slice(), panel.close);
        let mut filled = false;
        let fresh = cache.get_or_compute(&panel, &open.source, None, || {
            assert!(!new.is_cancelled());
            filled = true;
            Ok(panel.open.clone())
        }).unwrap();
        assert!(filled, "superseded preview computed the next factor");
        assert_eq!(fresh.as_slice(), panel.open);
        // Check that the new request consumes the complete matrix inserted above.
        let universe = UniverseSel::Symbols(panel.symbols.clone());
        assert!(Arc::ptr_eq(&fresh, &state.compute_factor(
            &panel, &open, &universe, None, &mut DividendWarning::default(),
        ).unwrap()));
    }

    #[cfg(unix)]
    mod staged_strategy {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::unix::pipe;

        const SOURCE: &str = "synthetic";
        const UNIVERSE: &str = "two";
        const BENCHMARK: &str = "US:SPY";
        const START: &str = "2024-01-01";
        const END: &str = "2024-01-04";
        const FILTERS: [&str; 2] = ["only_filter > 0", "close > 0"];

        // Arrow IPC schema and record batch metadata for eight rows:
        // symbol (UTF-8), ts (Date32), then open/high/low/close/volume/only_filter (Float64).
        // The synthetic values are written below. Only the wire metadata is fixed.
        const ARROW_SCHEMA: &str = "
            fffffffff80100001000000000000a000c000a00090004000a00000010000000000104000800080000000400
            080000000400000008000000780100003401000004010000c400000098000000680000003800000004000000
            24ffffff10000000140000000000010310000000e2feffff00000200000000000b0000006f6e6c795f66696c
            7465720054ffffff1000000014000000000001031000000012ffffff000002000000000006000000766f6c75
            6d65000080ffffff100000001400000000000103100000003effffff000002000000000005000000636c6f73
            65000000acffffff100000001400000000000103100000006affffff0000020000000000030000006c6f7700
            d4ffffff1000000014000000000001031000000092ffffff0000020000000000040000006869676800000000
            1000140010000e000f000400000008001000000010000000140000000000010310000000ceffffff00000200
            00000000040000006f70656e00000000d0ffffff1c0000000c00000000000008180000000000000000000600
            080006000600000000000000020000007473000010001400100000000f000400000008001000000018000000
            0c00000000000005100000000000000004000400040000000600000073796d626f6c
        ";
        const ARROW_BATCH: &str = "
            fffffffff8010000100000000c001a0018001700040008000c00000020000000400200000000000000000000
            0000000304000a0018000c00080004000a0000009c0000001000000008000000000000000000000008000000
            0800000000000000000000000000000008000000000000000000000000000000080000000000000000000000
            0000000008000000000000000000000000000000080000000000000000000000000000000800000000000000
            0000000000000000080000000000000000000000000000000800000000000000000000000000000000000000
            1100000000000000000000000000000000000000000000000000000024000000000000004000000000000000
            30000000000000008000000000000000000000000000000080000000000000002000000000000000c0000000
            000000000000000000000000c000000000000000400000000000000000010000000000000000000000000000
            0001000000000000400000000000000040010000000000000000000000000000400100000000000040000000
            000000008001000000000000000000000000000080010000000000004000000000000000c001000000000000
            0000000000000000c00100000000000040000000000000000002000000000000000000000000000000020000
            0000000040
        ";

        fn append_ipc_metadata(out: &mut Vec<u8>, hex: &str) {
            let start = out.len();
            for line in hex.split_whitespace() {
                for pair in line.as_bytes().chunks_exact(2) {
                    out.push(u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap());
                }
            }
            // The continuation marker, length and padded metadata occupy 512 bytes.
            out.resize(start + 512, 0);
        }

        fn fixture_bars() -> Vec<u8> {
            let mut out = Vec::new();
            append_ipc_metadata(&mut out, ARROW_SCHEMA);
            append_ipc_metadata(&mut out, ARROW_BATCH);
            let mut buffer = |bytes: &[u8]| {
                out.extend(bytes);
                out.resize(out.len().next_multiple_of(64), 0);
            };
            let symbols = ["US:AAA", "US:AAA", "US:AAA", "US:AAA", "US:SPY", "US:SPY", "US:SPY", "US:SPY"];
            let offsets: Vec<u8> = (0_i32..=8).flat_map(|i| (i * 6).to_le_bytes()).collect();
            buffer(&offsets);
            buffer(symbols.concat().as_bytes());

            let first = chrono::NaiveDate::parse_from_str(START, "%Y-%m-%d").unwrap();
            let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
            let first = (first - epoch).num_days() as i32;
            let dates: Vec<u8> = (first..first + 4).cycle().take(8).flat_map(i32::to_le_bytes).collect();
            buffer(&dates);
            let prices = [100.0, 101.0, 102.0, 103.0, 10.0, 11.0, 12.0, 13.0];
            let eligibility = [-1.0, -1.0, 1.0, 1.0, 1.0, 1.0, -1.0, -1.0];
            for column in [prices, prices, prices, prices, [1_000.0; 8], eligibility] {
                let bytes: Vec<u8> = column.into_iter().flat_map(f64::to_le_bytes).collect();
                buffer(&bytes);
            }
            out.extend([255, 255, 255, 255, 0, 0, 0, 0]);
            out
        }

        fn fixture() -> (TestWorkspace, Arc<EngineState>, BacktestRequest) {
            let (workspace, state) = TestWorkspace::open();
            let adapter = workspace.0.join("fixture-adapter");
            std::fs::write(workspace.0.join("bars.arrow"), fixture_bars()).unwrap();
            // The server starts this fixture through the normal adapter protocol. Refuse reads
            // that omitted the extra field so a projection regression cannot pass by accident.
            std::fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*)
            printf '%s\n' '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"split","natural_order":"by_symbol","fields":["open","high","low","close","volume","only_filter"]}}' ;;
        *'"op":"instruments"'*)
            if [ -f "$3/instruments-unavailable" ]; then
                printf '%s\n' '{"ok":false,"error":"fixture instrument listing unavailable"}'
            else
                printf '%s\n' '{"ok":true,"result":[{"symbol":"US:AAA","start":"2024-01-01","end":"2024-01-04"},{"symbol":"US:SPY","start":"2024-01-01","end":"2024-01-04","lot_size":10,"tick_size":0.05,"multiplier":4,"margin_rate":0.2,"shortable":false}]}'
            fi ;;
        *'"op":"read"'*'"only_filter"'*)
            if [ -p "$3/read-ready" ] && [ -z "$read_released" ]; then
                printf '\n' > "$3/read-ready"
                IFS= read -r release < "$3/read-continue" || exit 1
                read_released=1
            fi
            printf '%s\n' '{"ok":true,"stream":true}'
            /bin/cat "$3/bars.arrow" || exit 1 ;;
        *)
            printf '%s\n' '{"ok":false,"error":"expected a read projecting only_filter"}' ;;
    esac
done
"#).unwrap();
            std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();
            state.data.update_registry(|registry| {
                registry.sources.insert(SOURCE.into(), SourceEntry {
                    name: "Fixture".into(),
                    market: "US".into(),
                    frequency: "1d".into(),
                    timezone: "UTC".into(),
                    currency: "USD".into(),
                    adjustment: "split".into(),
                    path: workspace.0.to_str().unwrap().into(),
                    adapter: adapter.to_str().unwrap().into(),
                    kind: Default::default(),
                    delay: None,
                    ffill_max_age: None,
                    field_aggregations: Default::default(),
                    bars_per_year: Default::default(),
                    adapter_args: Default::default(),
                });
                registry.universes.insert(UNIVERSE.into(), UniverseEntry {
                    name: None,
                    market: "US".into(),
                    kind: qb_data::UniverseKind::Static,
                    symbols: vec!["US:AAA".into(), BENCHMARK.into()],
                    source: None,
                    membership: None,
                });
                Ok(())
            }).unwrap();
            let signal = state.register_factor(serde_json::from_value(json!({
                "id": "score", "name": "Close score", "source": {"type": "dsl", "expression": "close"}
            })).unwrap()).unwrap();
            assert_eq!(signal.requires, ["close"]);
            let request = serde_json::from_value(json!({
                "source_id": SOURCE, "universe_id": UNIVERSE, "benchmark": BENCHMARK,
                "window": {"in_sample": [START, END]},
                "strategy": {
                    "id": "filtered", "name": "Filtered",
                    "signals": [{"factor_id": "score", "weight": 1.0}],
                    "portfolio": {
                        "direction": "long_only", "weighting": "equal", "rebalance": "daily",
                        "filters": FILTERS, "selection": {"type": "top_n_buffer", "entry_n": 1, "keep_n": 2}
                    }
                }
            })).unwrap();
            (workspace, state, request)
        }

        async fn account_route(
            mut service: impl axum::ServiceExt<axum::extract::Request, Response = Response, Error = std::convert::Infallible>,
            path: &str,
            body: Option<String>,
        ) -> Response {
            let request = if let Some(body) = body {
                axum::extract::Request::post(path)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body)).unwrap()
            } else {
                axum::extract::Request::get(path).body(axum::body::Body::empty()).unwrap()
            };
            std::future::poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
            service.call(request).await.unwrap()
        }

        fn strategy_v2_request(v1: &BacktestRequest) -> Value {
            let mut request = serde_json::to_value(v1).unwrap();
            request["strategy"]["spec_version"] = json!(2);
            request["strategy"]["portfolio"] = json!({
                "filters": FILTERS,
                "select": {"type": "rank", "long": {"type": "top_n", "n": 1}},
                "sizing": {"type": "equal"}
            });
            request
        }

        #[tokio::test]
        async fn strategy_v2_validates_both_http_routes_before_saving_runs() {
            let (_workspace, state, req) = fixture();
            let v1 = serde_json::to_value(&req).unwrap();
            let v2 = strategy_v2_request(&req);
            let mut invalid = Vec::new();

            for version in [json!(3), json!(0), json!(-1), json!("2"), json!(2.0)] {
                let mut body = v1.clone();
                body["strategy"]["spec_version"] = version;
                invalid.push((body, "spec_version"));
            }
            for field in ["scale", "exit", "overlay"] {
                for source in [&v1, &v2] {
                    let mut body = source.clone();
                    body["strategy"]["portfolio"][field] = Value::Null;
                    invalid.push((body, "must be an array"));
                }
            }
            for (source, expected) in [(&v1, "v1 portfolio cannot contain select"), (&v2, "requires entry_long or entry_short")] {
                let mut body = source.clone();
                body["strategy"]["portfolio"]["select"] = json!({"type": "rule"});
                invalid.push((body, expected));
            }
            for (field, value) in [
                ("select", v2["strategy"]["portfolio"]["select"].clone()),
                ("sizing", json!({"type": "equal"})),
                ("budget", json!({})),
            ] {
                let mut body = v1.clone();
                body["strategy"]["portfolio"][field] = value;
                invalid.push((body, field));
            }
            let mut missing_selection = v1.clone();
            missing_selection["strategy"]["portfolio"].as_object_mut().unwrap().remove("selection");
            invalid.push((missing_selection, "selection"));
            for (field, value) in [
                ("direction", json!("long_only")),
                ("selection", json!({"type": "top_n", "n": 1})),
                ("weighting", json!("equal")),
                ("rebalance", json!("daily")),
                ("allow_leverage", json!(false)),
            ] {
                let mut body = v2.clone();
                body["strategy"]["portfolio"][field] = value;
                invalid.push((body, field));
            }
            for field in ["select", "sizing"] {
                let mut body = v2.clone();
                body["strategy"]["portfolio"].as_object_mut().unwrap().remove(field);
                invalid.push((body, field));
            }
            let mut no_sides = v2.clone();
            no_sides["strategy"]["portfolio"]["select"] = json!({"type": "rank"});
            invalid.push((no_sides, "requires a long or short rule"));
            for field in ["gross_max", "max_position_weight"] {
                for value in [json!(0), json!(-0.1)] {
                    let mut body = v2.clone();
                    body["strategy"]["portfolio"]["budget"] = json!({field: value});
                    invalid.push((body, field));
                }
            }
            let mut contradiction = v2.clone();
            contradiction["strategy"]["execution_overrides"] = json!({
                "accounting": "weights", "account": {"initial_capital": 500.0}
            });
            invalid.push((contradiction, "accounting=weights"));
            for window in ["0", "-1", "1.5", "4h", "5d"] {
                let mut body = v2.clone();
                body["strategy"]["portfolio"]["sizing"] = json!({"type": "inv_vol", "window": window});
                if window == "5d" {
                    body["timeframe"] = json!("1w");
                }
                invalid.push((body, "sizing.window"));
            }

            let mut router = build_router(state.clone());
            for path in ["/api/v1/runs", "/api/v1/runs/preview"] {
                for (body, message) in &invalid {
                    let response = account_route(router.as_service(), path, Some(body.to_string())).await;
                    let status = response.status();
                    let error = body_json(response).await;
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {error} for {body}");
                    assert!(error["error"].as_str().unwrap().contains(message), "{path}: {error} for {body}");
                }
                assert!(state.store.list_runs().unwrap().is_empty());
            }
        }

        #[tokio::test]
        async fn strategy_v2_constraints_use_the_default_share_account_in_preview_and_storage() {
            let (_workspace, state, req) = fixture();
            let mut router = build_router(state.clone());
            for (requested, effective) in [
                (Some(json!({"preset": false})), None),
                (Some(json!({})), Some(json!({"preset": true, "t_plus_one": false, "lot_size": false}))),
                (
                    Some(json!({"preset": false, "min_notional": 2_000_000.0})),
                    Some(json!({"preset": false, "min_notional": 2_000_000.0})),
                ),
            ] {
                let mut body = strategy_v2_request(&req);
                if let Some(requested) = &requested {
                    body["strategy"]["execution_overrides"]["constraints"] = requested.clone();
                }
                let payload = body.to_string();
                let before = state.store.list_runs().unwrap().len();
                let preview = account_route(router.as_service(), "/api/v1/runs/preview", Some(payload.clone())).await;
                assert_eq!(preview.status(), StatusCode::OK);
                let preview = body_json(preview).await;
                let execution = &preview["summary"]["execution"];
                assert_eq!(execution["accounting"], "shares");
                assert_eq!(execution["account"]["initial_capital"], qb_schema::DEFAULT_V2_INITIAL_CAPITAL);
                assert_eq!(execution.get("constraints"), effective.as_ref());
                assert_eq!(state.store.list_runs().unwrap().len(), before);

                let saved = account_route(router.as_service(), "/api/v1/runs", Some(payload)).await;
                assert_eq!(saved.status(), StatusCode::CREATED);
                let saved = body_json(saved).await;
                assert_eq!(&saved["execution"], execution);
                let id = saved["run_id"].as_str().unwrap();
                let stored = state.store.get_run(id).unwrap().unwrap();
                assert_eq!(&serde_json::to_value(stored.execution).unwrap(), execution);
                assert_eq!(state.store.list_runs().unwrap().len(), before + 1);

                let (_, trade_count) = state.store.query_trades_page(id, None, None, None, 0, 100).unwrap();
                let blocked = requested.as_ref().is_some_and(|rules| rules.get("min_notional").is_some());
                assert_eq!(trade_count == 0, blocked);
            }
        }

        #[tokio::test]
        async fn strategy_v2_and_v1_constraints_are_validated_before_factor_loading() {
            let (_workspace, state, mut req) = fixture();
            req.strategy.signals[0].factor_id = "deliberately-unregistered".into();
            let mut v1 = serde_json::to_value(&req).unwrap();
            v1["strategy"]["execution_overrides"]["constraints"] = json!({});
            let mut weights = strategy_v2_request(&req);
            weights["strategy"]["execution_overrides"] = json!({"accounting": "weights", "constraints": {}});
            let mut invalid_limit = strategy_v2_request(&req);
            invalid_limit["strategy"]["execution_overrides"]["constraints"] = json!({"limit_pct": 1.0});

            let mut router = build_router(state.clone());
            for path in ["/api/v1/runs", "/api/v1/runs/preview"] {
                for (body, message) in [
                    (&v1, "须启用 execution.account"),
                    (&weights, "须启用 execution.account"),
                    (&invalid_limit, "constraints.limit_pct"),
                ] {
                    let response = account_route(router.as_service(), path, Some(body.to_string())).await;
                    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                    let error = body_json(response).await;
                    assert!(error["error"].as_str().unwrap().contains(message), "{path}: {error}");
                }
                assert!(state.store.list_runs().unwrap().is_empty());
            }
        }

        #[tokio::test]
        async fn strategy_v2_execution_defaults_are_used_by_preview_and_persisted_runs() {
            use qb_schema::{DEFAULT_V2_ACCOUNTING, DEFAULT_V2_INITIAL_CAPITAL};

            let (_workspace, state, req) = fixture();
            let mut router = build_router(state.clone());
            for (path, status) in [
                ("/api/v1/runs/preview", StatusCode::OK),
                ("/api/v1/runs", StatusCode::CREATED),
            ] {
                for explicit_weights in [false, true] {
                    let mut body = strategy_v2_request(&req);
                    body["strategy"]["execution_overrides"] = if explicit_weights {
                        json!({"accounting": "weights"})
                    } else {
                        // Both settings require an account and must use the resolved default.
                        json!({"min_commission": 0.1, "borrow_rate_annual": 0.01})
                    };
                    let response = account_route(router.as_service(), path, Some(body.to_string())).await;
                    assert_eq!(response.status(), status);
                    let response = body_json(response).await;
                    let summary = response.get("summary").unwrap_or(&response);
                    let execution = &summary["execution"];
                    if explicit_weights {
                        assert_eq!(execution["accounting"], "weights");
                        assert!(execution.get("account").is_none());
                    } else {
                        assert_eq!(execution["accounting"], json!(DEFAULT_V2_ACCOUNTING));
                        assert_eq!(execution["account"]["initial_capital"], DEFAULT_V2_INITIAL_CAPITAL);
                        assert_eq!(execution["min_commission"], 0.1);
                        assert_eq!(execution["borrow_rate_annual"], 0.01);
                    }
                    assert_eq!(summary["spec"]["spec_version"], 2);
                    assert!(summary["spec"]["portfolio"].get("selection").is_none());
                    if status == StatusCode::CREATED {
                        let id = summary["run_id"].as_str().unwrap();
                        let saved = state.store.get_run(id).unwrap().unwrap();
                        assert_eq!(serde_json::to_value(saved.execution).unwrap(), *execution);
                        let trades = state.store.query_trades_page(id, None, None, None, 0, 100).unwrap().0;
                        assert!(!trades.is_empty());
                        assert!(trades.iter().all(|trade| trade.quantity.is_none() == explicit_weights));
                    } else {
                        assert!(state.store.list_runs().unwrap().is_empty());
                    }
                }
            }
        }

        // Captured from the normal engine path at 3551c6cf, before v2 resolution.
        const LEGACY_SUMMARY: &str = concat!(
            r#"{"run_id":"legacy_replay","strategy_id":"filtered","strategy_name":"Filtered","universe_id":"two","source_id":"synth"#,
            r#"etic","timeframe":"1d","window":{"in_sample":["2024-01-01","2024-01-04"],"out_of_sample":["",""]},"benchmark":"US:SP"#,
            r#"Y","execution":{"signal_lag_bars":1,"fill_price":"next_open","commission_bps":0.0,"slippage_bps":5.0,"spread_bps":2."#,
            r#"0,"cash_rate_annual":0.0},"parent_run_id":null,"change_note":"","created_at":"2024-01-05T00:00:00Z","created_by":"us"#,
            r#"er","verdict":"unreviewed","verdict_reason":"","snooping_guard":{"oos_window":["2024-01-01","2024-01-04"],"oos_acces"#,
            r#"s_count":0,"is_truly_unseen":false,"compliance_warnings":[]},"metrics":{"full":{"total_return":0.1794063646969697,"c"#,
            r#"agr":1046479.7378872607,"annual_vol":0.8099432406056326,"sharpe":17.85305798163244,"sortino":1126.9366991487634,"max"#,
            r#"_dd":-0.0013999999999999568,"calmar":747485527.0623522,"turnover_annual":252.0,"win_rate":1.0,"trade_count":3},"in_s"#,
            r#"ample":{"total_return":0.1794063646969697,"cagr":1046479.7378872607,"annual_vol":0.8099432406056326,"sharpe":17.8530"#,
            r#"5798163244,"sortino":1126.9366991487634,"max_dd":-0.0013999999999999568,"calmar":747485527.0623522,"turnover_annual""#,
            r#":252.0,"win_rate":1.0,"trade_count":3},"out_of_sample":{"total_return":0.1794063646969697,"cagr":1046479.7378872607,"#,
            r#""annual_vol":0.8099432406056326,"sharpe":17.85305798163244,"sortino":1126.9366991487634,"max_dd":-0.0013999999999999"#,
            r#"568,"calmar":747485527.0623522,"turnover_annual":252.0,"win_rate":1.0,"trade_count":3},"benchmark_full":{"total_retu"#,
            r#"rn":0.18181818181818166,"cagr":1242383.5457450277,"annual_vol":0.8007400158620485,"sharpe":18.278546527497607,"sorti"#,
            r#"no":0.0,"max_dd":0.0,"calmar":0.0,"turnover_annual":-0.0,"win_rate":0.0,"trade_count":0},"benchmark_oos":{"total_ret"#,
            r#"urn":0.18181818181818166,"cagr":1242383.5457450277,"annual_vol":0.8007400158620485,"sharpe":18.278546527497607,"sort"#,
            r#"ino":0.0,"max_dd":0.0,"calmar":0.0,"turnover_annual":-0.0,"win_rate":0.0,"trade_count":0}},"cost_sensitivity":[{"tot"#,
            r#"al_bps":0.0,"full_cagr":1242383.5457450277,"full_sharpe":18.278546527497607,"oos_cagr":1242383.5457450277,"oos_sharp"#,
            r#"e":18.278546527497607},{"total_bps":5.0,"full_cagr":1099088.0497371347,"full_sharpe":17.97374537184112,"oos_cagr":10"#,
            r#"99088.0497371347,"oos_sharpe":17.97374537184112},{"total_bps":10.0,"full_cagr":972221.118314233,"full_sharpe":17.673"#,
            r#"33471390638,"oos_cagr":972221.118314233,"oos_sharpe":17.67333471390638},{"total_bps":20.0,"full_cagr":760496.4022808"#,
            r#"615,"full_sharpe":17.085418686166424,"oos_cagr":760496.4022808615,"oos_sharpe":17.085418686166424}],"yearly_returns""#,
            r#":[{"year":2024,"strategy_return":0.1794063646969697,"benchmark_return":0.18181818181818166,"excess_return":-0.002411"#,
            r#"8171212119677,"max_dd":-0.0013999999999999568}],"spec":{"id":"filtered","name":"Filtered","parent_run_id":null,"chan"#,
            r#"ge_note":"","signals":[{"factor_id":"score","weight":1.0}],"portfolio":{"direction":"long_only","selection":{"type":"#,
            r#""top_n_buffer","entry_n":1,"keep_n":2},"filters":["only_filter > 0","close > 0"],"weighting":"equal","rebalance":"da"#,
            r#"ily","max_position_weight":1.0,"allow_leverage":false},"execution_overrides":{},"created_by":"user"}}"#,
        );
        const LEGACY_SPEC: &str = concat!(
            r#"{"id":"filtered","name":"Filtered","parent_run_id":null,"change_note":"","signals":[{"factor_id":"score","weight":1."#,
            r#"0}],"portfolio":{"direction":"long_only","selection":{"type":"top_n_buffer","entry_n":1,"keep_n":2},"filters":["only"#,
            r#"_filter > 0","close > 0"],"weighting":"equal","rebalance":"daily","max_position_weight":1.0,"allow_leverage":false},"#,
            r#""execution_overrides":{},"created_by":"user"}"#,
        );
        const LEGACY_EQUITY: &str = concat!(
            r#"[{"date":"2024-01-01","equity":1.0,"drawdown":0.0,"benchmark_equity":1.1,"benchmark_drawdown":0.0,"daily_return":0.0"#,
            r#","gross_exposure":0.0},{"date":"2024-01-02","equity":1.090209090909091,"drawdown":0.0,"benchmark_equity":1.2,"benchm"#,
            r#"ark_drawdown":0.0,"daily_return":0.09020909090909082,"gross_exposure":1.0},{"date":"2024-01-03","equity":1.181059848"#,
            r#"4848485,"drawdown":0.0,"benchmark_equity":1.2999999999999998,"benchmark_drawdown":0.0,"daily_return":0.0833333333333"#,
            r#"3326,"gross_exposure":1.0},{"date":"2024-01-04","equity":1.1794063646969697,"drawdown":-0.0013999999999999568,"bench"#,
            r#"mark_equity":1.2999999999999998,"benchmark_drawdown":0.0,"daily_return":-0.0014,"gross_exposure":1.0}]"#,
        );
        const LEGACY_TRADES: &str = concat!(
            r#"[{"id":"tr_00001","run_id":"legacy_replay","date":"2024-01-02","symbol":"US:SPY","side":"buy","price":11.0,"weight_b"#,
            r#"efore":0.0,"weight_after":1.0,"weight_delta":1.0,"realized_pnl_pct":null,"holding_days":null,"reason":"entry"},{"id""#,
            r#":"tr_00002","run_id":"legacy_replay","date":"2024-01-04","symbol":"US:AAA","side":"buy","price":103.0,"weight_before"#,
            r#"":0.0,"weight_after":1.0,"weight_delta":1.0,"realized_pnl_pct":null,"holding_days":null,"reason":"entry"},{"id":"tr_"#,
            r#"00003","run_id":"legacy_replay","date":"2024-01-04","symbol":"US:SPY","side":"sell","price":13.0,"weight_before":1.0"#,
            r#","weight_after":0.0,"weight_delta":-1.0,"realized_pnl_pct":0.18181818181818188,"holding_days":2,"reason":"rebalance_"#,
            r#"exit"}]"#,
        );

        #[test]
        fn legacy_strategy_spec_round_trips_byte_for_byte() {
            let spec: qb_schema::StrategySpec = serde_json::from_str(LEGACY_SPEC).unwrap();
            assert_eq!(serde_json::to_string(&spec).unwrap(), LEGACY_SPEC);
            assert_eq!(spec.portfolio.allow_leverage, Some(false));
            for field in ["spec_version", "select", "sizing", "budget"] {
                assert!(!LEGACY_SPEC.contains(&format!("\"{field}\":")));
            }
        }

        #[test]
        fn saved_legacy_run_replays_byte_for_byte() {
            let (_workspace, mut state, mut req) = fixture();
            Arc::get_mut(&mut state).unwrap().data.use_legacy_segments();
            let old: BacktestRunSummary = serde_json::from_str(LEGACY_SUMMARY).unwrap();
            let equity: Vec<qb_schema::EquityPoint> = serde_json::from_str(LEGACY_EQUITY).unwrap();
            let trades: Vec<qb_schema::TradeRecord> = serde_json::from_str(LEGACY_TRADES).unwrap();
            state.store.save_run(&old, &equity, &trades).unwrap();
            let stored = state.store.get_run(&old.run_id).unwrap().unwrap();
            assert_eq!(serde_json::to_string(&stored.spec).unwrap(), LEGACY_SPEC);
            req.strategy = stored.spec;
            req.timeframe = stored.timeframe;
            req.window = stored.window;

            // Rebuilding the saved spec creates a new run. Check each addition before
            // comparing the remaining typed fields to the original bytes.
            let legacy_curve = |curve: &[qb_schema::EquityPoint]| {
                let before = serde_json::to_value(curve).unwrap();
                let mut copy = before.clone();
                assert_eq!(curve.len(), 4);
                for (i, expected) in [0.0, 1.0, 1.0, 1.0].into_iter().enumerate() {
                    assert_eq!(copy[i].as_object_mut().unwrap().remove("net_exposure"), Some(json!(expected)));
                }
                let curve: Vec<qb_schema::EquityPoint> = serde_json::from_value(copy).unwrap();
                let mut restored = serde_json::to_value(&curve).unwrap();
                for (i, expected) in [0.0, 1.0, 1.0, 1.0].into_iter().enumerate() {
                    assert!(restored[i].get("net_exposure").is_none());
                    restored[i]["net_exposure"] = json!(expected);
                }
                assert_eq!(restored, before);
                curve
            };
            let assert_summary = |summary: BacktestRunSummary| {
                let before = serde_json::to_value(&summary).unwrap();
                let mut copy = before.clone();
                let execution = copy["execution"].as_object_mut().unwrap();
                assert_eq!(execution.remove("boundary_rules"), Some(json!(1)));
                assert_eq!(execution.remove("short_rebate_rate_annual"), Some(json!(0.0)));
                let mut summary: BacktestRunSummary = serde_json::from_value(copy).unwrap();
                let mut restored = serde_json::to_value(&summary).unwrap();
                assert!(restored["execution"].get("boundary_rules").is_none());
                assert!(restored["execution"].get("short_rebate_rate_annual").is_none());
                restored["execution"]["boundary_rules"] = json!(1);
                restored["execution"]["short_rebate_rate_annual"] = json!(0.0);
                assert_eq!(restored, before);
                summary.run_id.clone_from(&old.run_id);
                summary.created_at.clone_from(&old.created_at);
                summary.execution_assumptions = None;
                summary.evidence_sha256 = None;
                assert_eq!(serde_json::to_string(&summary).unwrap(), LEGACY_SUMMARY);
            };
            let mut preview = state.preview_backtest(req.clone()).unwrap();
            preview.equity_curve = legacy_curve(&preview.equity_curve);
            assert_summary(preview.summary);
            assert_eq!(serde_json::to_string(&preview.equity_curve).unwrap(), LEGACY_EQUITY);
            assert_eq!(state.store.list_runs().unwrap().len(), 1);

            let replay = state.execute_backtest(req).unwrap();
            let run_id = replay.run_id.clone();
            assert!(replay.execution_assumptions.is_some());
            assert!(replay.evidence_sha256.is_some());
            assert_summary(replay);
            let saved = state.store.get_run(&run_id).unwrap().unwrap();
            assert_eq!(serde_json::to_string(&saved.spec).unwrap(), LEGACY_SPEC);
            assert!(saved.execution.accounting.is_none());
            let equity = legacy_curve(&state.store.get_equity_curve(&run_id).unwrap());
            assert_eq!(serde_json::to_string(&equity).unwrap(), LEGACY_EQUITY);
            let (mut trades, count) = state.store.query_trades_page(&run_id, None, None, None, 0, 100).unwrap();
            assert_eq!(count, 3);
            for trade in &mut trades {
                trade.run_id.clone_from(&old.run_id);
            }
            assert_eq!(serde_json::to_string(&trades).unwrap(), LEGACY_TRADES);
        }

        #[tokio::test]
        async fn account_config_validation_returns_400_before_loading_factors() {
            let (_workspace, state, mut req) = fixture();
            req.strategy.signals[0].factor_id = "deliberately-unregistered".into();
            req.strategy.execution_overrides.account = Some(qb_schema::AccountConfig {
                initial_capital: f64::NAN, initial_margin_rate: None, maintenance_margin_rate: None,
            });
            let native = state.prepare_backtest(&req).err().unwrap();
            assert!(native.to_string().contains("initial_capital"));
            // JSON serializes native NaN as null. Test literal NaN as malformed JSON as well.
            let payload = serde_json::to_value(req).unwrap();
            let mut router = build_router(state);
            for path in ["/api/v1/runs", "/api/v1/runs/preview"] {
                for (account, field) in [
                    (json!({"initial_capital": 0.0}), "initial_capital"),
                    (json!({"initial_capital": -1.0}), "initial_capital"),
                    (json!({"initial_capital": null}), "initial_capital"),
                    (json!({"initial_capital": 1000.0, "initial_margin_rate": 0.1}), "maintenance_margin_rate"),
                    (json!({"initial_capital": 1000.0, "initial_margin_rate": 1.01}), "initial_margin_rate"),
                    (json!({"initial_capital": 1000.0, "maintenance_margin_rate": 0.51}), "maintenance_margin_rate"),
                    (json!({"initial_capital": 1000.0, "maintenance_margin_rate": 0.0}), "maintenance_margin_rate"),
                ] {
                    let mut body = payload.clone();
                    body["strategy"]["execution_overrides"]["account"] = account;
                    let response = account_route(router.as_service(), path, Some(body.to_string())).await;
                    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
                    let error = body_json(response).await;
                    assert!(error["error"].as_str().unwrap().contains(field), "{path}: {error}");
                }
                let invalid_token = payload.to_string().replace("\"initial_capital\":null", "\"initial_capital\":NaN");
                assert_ne!(invalid_token, payload.to_string());
                let response = account_route(router.as_service(), path, Some(invalid_token)).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            }
        }

        #[tokio::test]
        async fn account_v2_persists_execution_and_returns_account_fields_through_http() {
            let (_workspace, state, mut req) = fixture();
            let mut router = build_router(state.clone());
            let legacy = account_route(router.as_service(), "/api/v1/runs", Some(serde_json::to_string(&req).unwrap())).await;
            assert_eq!(legacy.status(), StatusCode::CREATED);
            let legacy = body_json(legacy).await;
            assert!(legacy["execution"].get("account").is_none());
            let legacy_path = format!("/api/v1/runs/{}", legacy["run_id"].as_str().unwrap());
            for (endpoint, keys) in [("equity", &["cash", "margin_used"][..]), ("trades", &["quantity"][..])] {
                let response = account_route(router.as_service(), &format!("{legacy_path}/{endpoint}"), None).await;
                assert_eq!(response.status(), StatusCode::OK);
                let response = body_json(response).await;
                let rows = response.as_array().unwrap();
                assert!(!rows.is_empty());
                assert!(rows.iter().all(|row| keys.iter().all(|key| row.get(key).is_none())));
                if endpoint == "equity" {
                    assert_eq!(rows.iter().map(|row| row["net_exposure"].as_f64().unwrap()).collect::<Vec<_>>(),
                        [0.0, 1.0, 1.0, 1.0]);
                }
            }

            let configured = json!({"initial_capital": 1000.0, "initial_margin_rate": 0.5, "maintenance_margin_rate": 0.25});
            req.strategy.execution_overrides.account = Some(serde_json::from_value(configured.clone()).unwrap());
            let payload = serde_json::to_string(&req).unwrap();
            let preview = account_route(router.as_service(), "/api/v1/runs/preview", Some(payload.clone())).await;
            assert_eq!(preview.status(), StatusCode::OK);
            let preview = body_json(preview).await;
            assert_eq!(preview["summary"]["execution"]["account"], configured);
            let created = account_route(router.as_service(), "/api/v1/runs", Some(payload)).await;
            assert_eq!(created.status(), StatusCode::CREATED);
            let summary = body_json(created).await;
            let run_path = format!("/api/v1/runs/{}", summary["run_id"].as_str().unwrap());
            let saved = account_route(router.as_service(), &run_path, None).await;
            assert_eq!(saved.status(), StatusCode::OK);
            assert_eq!(body_json(saved).await, summary);
            assert_eq!(summary["execution"]["account"], configured);

            let equity = account_route(router.as_service(), &format!("{run_path}/equity"), None).await;
            assert_eq!(equity.status(), StatusCode::OK);
            let equity = body_json(equity).await;
            assert_eq!(equity, preview["equity_curve"]);
            for point in equity.as_array().unwrap() {
                for field in ["cash", "margin_used", "net_exposure"] {
                    assert!(point[field].is_number(), "{field}: {point}");
                }
            }
            assert!((equity[1]["margin_used"].as_f64().unwrap() - 200.0).abs() < 1e-9);
            let trades = account_route(router.as_service(), &format!("{run_path}/trades"), None).await;
            assert_eq!(trades.status(), StatusCode::OK);
            let trades = body_json(trades).await;
            let first = trades.as_array().unwrap().iter().find(|tr| tr["date"] == "2024-01-02").unwrap();
            assert_eq!(first["symbol"], BENCHMARK);
            assert_eq!(first["price"], 11.0);
            assert!((first["quantity"].as_f64().unwrap() - 1000.0 / (11.0 * 4.0)).abs() < 1e-9);
            let instrument = state.data.list_instruments(SOURCE, Some(BENCHMARK), 1).unwrap().pop().unwrap();
            assert_eq!(instrument.lot_size, Some(10.0));
            assert_eq!(instrument.tick_size, Some(0.05));
            assert_eq!(instrument.shortable, Some(false));
        }

        #[test]
        fn account_v2_uses_market_defaults_when_instrument_listing_fails() {
            let (workspace, state, mut req) = fixture();
            std::fs::write(workspace.0.join("instruments-unavailable"), "").unwrap();
            req.strategy.execution_overrides.account = Some(qb_schema::AccountConfig {
                initial_capital: 1000.0, initial_margin_rate: None, maintenance_margin_rate: None,
            });
            let (output, _) = state.simulate_request(&req, state.prepare_backtest(&req).unwrap(), "account-defaults", false, &|| false).unwrap();
            let first = output.trades.first().unwrap();
            assert_eq!(first.symbol, BENCHMARK);
            assert!((first.quantity.unwrap() - 1000.0 / 11.0).abs() < 1e-9);
            assert!((output.equity_curve[1].margin_used.unwrap() - 500.0).abs() < 1e-9);
        }

        #[test]
        fn filter_projects_its_own_field_and_excludes_the_top_scoring_symbol() {
            let (_workspace, state, req) = fixture();
            let (out, _) = state.simulate_request(&req, state.prepare_backtest(&req).unwrap(), "filtered", false, &|| false).unwrap();
            // Both scores exist on the first decision bar. AAA outranks SPY but fails the filter.
            assert_eq!(&out.composite_signal[..2], &[100.0, 10.0]);
            let trades: Vec<_> = out.trades.iter().map(|trade| {
                (trade.date.as_str(), trade.symbol.as_str(), trade.side, trade.reason.as_str())
            }).collect();
            assert_eq!(trades, [
                ("2024-01-02", "US:SPY", TradeSide::Buy, "entry"),
                ("2024-01-04", "US:AAA", TradeSide::Buy, "entry"),
                ("2024-01-04", "US:SPY", TradeSide::Sell, "rebalance_exit"),
            ]);
        }

        #[test]
        fn filtered_buffer_preview_and_saved_run_have_identical_equity_and_trades() {
            let (_workspace, state, req) = fixture();
            let preview = state.preview_backtest(req.clone()).unwrap();
            let (preview_run, _) = state.simulate_request(&req, state.prepare_backtest(&req).unwrap(), "preview", false, &|| false).unwrap();
            assert!(state.store.list_runs().unwrap().is_empty());
            assert_eq!(preview.summary.run_id, preview_run.summary.run_id);
            assert_eq!(
                serde_json::to_vec(&preview.equity_curve).unwrap(),
                serde_json::to_vec(&preview_run.equity_curve).unwrap(),
            );
            assert!(!preview_run.trades.is_empty());

            let executed = state.execute_backtest(req).unwrap();
            assert_ne!(executed.run_id, preview.summary.run_id);
            let saved_equity = state.store.get_equity_curve(&executed.run_id).unwrap();
            assert_eq!(
                serde_json::to_vec(&preview.equity_curve).unwrap(),
                serde_json::to_vec(&saved_equity).unwrap(),
            );
            let (mut saved_trades, count) = state.store
                .query_trades_page(&executed.run_id, None, None, None, 0, 100).unwrap();
            assert_eq!(count, preview_run.trades.len());
            for trade in &mut saved_trades {
                assert_eq!(trade.run_id, executed.run_id);
                trade.run_id = preview.summary.run_id.clone();
            }
            assert_eq!(
                serde_json::to_vec(&preview_run.trades).unwrap(),
                serde_json::to_vec(&saved_trades).unwrap(),
            );
        }

        #[test]
        fn saved_summary_preserves_filter_order_and_buffer_limits() {
            let (_workspace, state, req) = fixture();
            let executed = state.execute_backtest(req).unwrap();
            let saved = state.store.get_run(&executed.run_id).unwrap().unwrap();
            assert_eq!(saved.spec.portfolio.filters, FILTERS);
            assert!(matches!(saved.spec.portfolio.selection,
                Some(qb_schema::SelectionRule::TopNBuffer { entry_n: 1, keep_n: 2 })));
        }

        #[tokio::test]
        async fn cancelled_filtered_preview_skips_the_next_filter_and_returns_conflict() {
            let (_workspace, state, req) = fixture();
            let checks = AtomicUsize::new(0);
            // The checkpoints are request entry, signal evaluation, then each filter in order.
            let prepared = state.prepare_backtest(&req).unwrap();
            let error = state.preview_backtest_cancellable(req, prepared, &|| checks.fetch_add(1, Ordering::Relaxed) == 3)
                .unwrap_err();
            assert!(error.is::<BacktestCancelled>());
            assert_eq!(checks.load(Ordering::Relaxed), 4);
            let start = shift_date(START, WARMUP_DAYS).unwrap();
            let panel = state.data.factor_panel(
                SOURCE, &UniverseSel::Registered(UNIVERSE.into()), Some(&start), Some(END),
                &[BENCHMARK.into()], &["only_filter".into()],
            ).unwrap();
            let cache = state.data.factor_cache();
            let first = qb_schema::FactorSource::Dsl { expression: FILTERS[0].into() };
            let second = qb_schema::FactorSource::Dsl { expression: FILTERS[1].into() };
            let completed = cache.get_or_compute(&panel, &first, None, || panic!("first filter was not cached")).unwrap();
            assert_eq!(completed.as_slice(), &[0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0]);
            let mut cache_miss = false;
            cache.get_or_compute(&panel, &second, None, || {
                cache_miss = true;
                Ok(vec![0.0; panel.close.len()])
            }).unwrap();
            assert!(cache_miss, "the cancelled preview evaluated the next filter");

            // Exercise the HTTP handler on a fresh workspace. Wait for its adapter read
            // before superseding the generation, then let the in-flight handler finish.
            let (workspace, state, req) = fixture();
            let ready_path = workspace.0.join("read-ready");
            let continue_path = workspace.0.join("read-continue");
            assert!(std::process::Command::new("mkfifo").args([&ready_path, &continue_path])
                .status().unwrap().success());
            let pipe = pipe::OpenOptions::new();
            let mut ready = pipe.open_receiver(&ready_path).unwrap();
            let _ready_writer = pipe.open_sender(&ready_path).unwrap();
            let _continue_reader = pipe.open_receiver(&continue_path).unwrap();
            let mut proceed = pipe.open_sender(&continue_path).unwrap();

            let mut headers = HeaderMap::new();
            headers.insert(PREVIEW_SESSION_HEADER, HeaderValue::from_static("filtered"));
            headers.insert(PREVIEW_GEN_HEADER, HeaderValue::from_static("1"));
            let raw = serde_json::value::to_raw_value(&req).unwrap();
            let mut in_flight = tokio::spawn(preview_backtest_handler(State(state.clone()), RequestActor(Actor::Human), headers.clone(), Ok(Json(raw))));
            let mut mark = [0];
            tokio::select! {
                signal = tokio::time::timeout(Duration::from_secs(5), ready.read_exact(&mut mark)) => {
                    signal.expect("preview did not reach the adapter read").unwrap();
                }
                completed = &mut in_flight => panic!("preview finished before it reached the adapter: {completed:?}"),
            }
            headers.insert(PREVIEW_GEN_HEADER, HeaderValue::from_static("2"));
            let current = begin_preview(&state, &headers);
            proceed.write_all(b"\n").await.unwrap();
            assert_eq!(mark, [b'\n']);
            assert!(!current.unwrap().unwrap().is_cancelled());

            let response = in_flight.await.unwrap().unwrap_err().into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(body_json(response).await, json!({"error":"preview_superseded","error_code":"preview_superseded","params":{}}));
            assert!(state.store.list_runs().unwrap().is_empty());
        }
    }
}
