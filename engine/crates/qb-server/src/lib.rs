use anyhow::{Result, anyhow};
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
use qb_data::{MarketPanel, WorkspaceConfig};
use qb_schema::{
    AnnotationSeverity, BacktestRunSummary, ChartAnnotation, ChartBundle, DateValuePoint,
    EngineEvent, FactorEvaluation, FactorSpec, StrategySpec, SubSeries, UiContext, UiFocusCommand,
    Verdict, WorkspaceInfo,
};
use qb_store::Store;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;

pub struct EngineState {
    pub workspace_root: PathBuf,
    pub config: WorkspaceConfig,
    pub datasets: HashMap<String, Arc<MarketPanel>>,
    pub store: Store,
    pub ui_context: RwLock<UiContext>,
    pub events_tx: broadcast::Sender<EngineEvent>,
}

impl EngineState {
    pub fn load(workspace_root: &Path) -> Result<Arc<Self>> {
        let config = WorkspaceConfig::load(workspace_root)?;
        let state_dir = config.state_dir_path(workspace_root);
        let store = Store::open(&state_dir)?;

        let mut datasets = HashMap::new();
        for (id, ds_cfg) in &config.datasets {
            match qb_data::load_dataset(workspace_root, id, ds_cfg) {
                Ok(panel) => {
                    datasets.insert(id.clone(), Arc::new(panel));
                }
                Err(e) => {
                    tracing::warn!("skipping dataset '{}': {}", id, e);
                }
            }
        }

        let (events_tx, _) = broadcast::channel(256);
        Ok(Arc::new(Self {
            workspace_root: workspace_root.to_path_buf(),
            config,
            datasets,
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
        let mut ds: Vec<_> = self.datasets.values().map(|p| p.info()).collect();
        ds.sort_by(|a, b| a.id.cmp(&b.id));
        WorkspaceInfo {
            name: self.config.workspace.name.clone(),
            root_dir: self.workspace_root.display().to_string(),
            base_currency: self.config.workspace.base_currency.clone(),
            default_benchmark: self.config.workspace.default_benchmark.clone(),
            datasets: ds,
        }
    }

    pub fn dataset(&self, id: &str) -> Result<Arc<MarketPanel>> {
        self.datasets
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow!("dataset '{}' not found", id))
    }

    pub fn evaluate_factor(
        &self,
        factor_id: &str,
        dataset_id: &str,
        forward_days: usize,
        quantiles: usize,
    ) -> Result<FactorEvaluation> {
        let panel = self.dataset(dataset_id)?;
        let factor = self
            .store
            .get_factor(factor_id)?
            .ok_or_else(|| anyhow!("factor '{}' not found", factor_id))?;
        let mat = qb_factor::compute_factor(&panel, &factor, &self.workspace_root)?;
        qb_factor::evaluate_factor(&panel, &mat, factor_id, forward_days, quantiles)
    }

    pub fn execute_backtest(&self, spec: StrategySpec) -> Result<BacktestRunSummary> {
        let panel = self.dataset(&spec.dataset_id)?;
        let mut factor_mats = HashMap::new();
        for sw in &spec.signals {
            if factor_mats.contains_key(&sw.factor_id) {
                continue;
            }
            let fspec = self
                .store
                .get_factor(&sw.factor_id)?
                .ok_or_else(|| anyhow!("factor '{}' not registered", sw.factor_id))?;
            let mat = qb_factor::compute_factor(&panel, &fspec, &self.workspace_root)?;
            factor_mats.insert(sw.factor_id.clone(), mat);
        }

        let run_id = format!(
            "run_{}_{}",
            chrono::Utc::now().format("%Y%m%d_%H%M%S"),
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        );
        let oos_count = self.store.increment_oos_access(
            &spec.dataset_id,
            &spec.evaluation.out_of_sample[0],
            &spec.evaluation.out_of_sample[1],
        )?;
        let output = qb_backtest::run_backtest(&panel, &factor_mats, &spec, &run_id, oos_count)?;
        self.store
            .save_run(&output.summary, &output.equity_curve, &output.trades)?;
        let _ = self.events_tx.send(EngineEvent::RunCompleted {
            run: output.summary.clone(),
        });
        Ok(output.summary)
    }

    pub fn build_chart_bundle(
        &self,
        dataset_id: &str,
        symbol: &str,
        run_id: Option<&str>,
        factor_id: Option<&str>,
    ) -> Result<ChartBundle> {
        let panel = self.dataset(dataset_id)?;
        let sym = symbol.to_uppercase();
        let candles = panel.symbol_candles(&sym)?;
        let trades = if let Some(rid) = run_id {
            self.store.query_trades(rid, Some(&sym), None, None, 2000)?
        } else {
            Vec::new()
        };
        let annotations = self.store.list_annotations(Some(&sym), run_id)?;

        // Overlays: 20d & 60d simple moving averages on close for context
        let mut overlays = Vec::new();
        for win in [20usize, 60usize] {
            let mut pts = Vec::new();
            for i in (win - 1)..candles.len() {
                let avg = candles[i + 1 - win..=i].iter().map(|c| c.close).sum::<f64>() / win as f64;
                pts.push(DateValuePoint {
                    date: candles[i].time.clone(),
                    value: avg,
                });
            }
            overlays.push(SubSeries {
                id: format!("sma_{}", win),
                name: format!("SMA {}", win),
                points: pts,
            });
        }

        // Optional factor sub-series
        let mut sub_series = Vec::new();
        if let Some(fid) = factor_id {
            if let Some(fspec) = self.store.get_factor(fid)? {
                if let Ok(mat) = qb_factor::compute_factor(&panel, &fspec, &self.workspace_root) {
                    if let Some(&s_idx) = panel.symbol_to_idx.get(&sym) {
                        let n = panel.n_symbols();
                        let mut pts = Vec::new();
                        for (t, d) in panel.dates.iter().enumerate() {
                            let v = mat[t * n + s_idx];
                            if v.is_finite() {
                                pts.push(DateValuePoint {
                                    date: d.clone(),
                                    value: v,
                                });
                            }
                        }
                        sub_series.push(SubSeries {
                            id: fspec.id,
                            name: fspec.name,
                            points: pts,
                        });
                    }
                }
            }
        }

        Ok(ChartBundle {
            dataset_id: dataset_id.to_string(),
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

pub fn build_router(state: Arc<EngineState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/workspace", get(get_workspace))
        .route("/api/v1/schemas", get(get_schemas))
        .route("/api/v1/factors", get(list_factors).post(register_factor))
        .route("/api/v1/factors/{id}/evaluate", post(evaluate_factor_handler))
        .route("/api/v1/runs", get(list_runs).post(run_backtest_handler))
        .route("/api/v1/runs/{run_id}", get(get_run_handler))
        .route("/api/v1/runs/{run_id}/equity", get(get_equity_handler))
        .route("/api/v1/runs/{run_id}/trades", get(get_trades_handler))
        .route("/api/v1/runs/{run_id}/verdict", patch(update_verdict_handler))
        .route("/api/v1/chart/{dataset_id}/{symbol}", get(get_chart_handler))
        .route("/api/v1/annotations", get(list_annotations_handler).post(add_annotation_handler))
        .route("/api/v1/ui/context", get(get_ui_context).post(set_ui_context))
        .route("/api/v1/ui/focus", post(post_ui_focus))
        .route("/ws/events", get(ws_events_handler))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn err_resp(code: StatusCode, msg: impl ToString) -> ApiError {
    (code, Json(serde_json::json!({ "error": msg.to_string() })))
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "engine": "quant-bench-engine", "version": "0.1.0" }))
}

async fn get_workspace(State(st): State<Arc<EngineState>>) -> impl IntoResponse {
    Json(st.workspace_info())
}

async fn get_schemas() -> impl IntoResponse {
    Json(qb_schema::export_all_schemas())
}

async fn list_factors(State(st): State<Arc<EngineState>>) -> Result<impl IntoResponse, ApiError> {
    let list = st.store.list_factors().map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(list))
}

async fn register_factor(
    State(st): State<Arc<EngineState>>,
    Json(spec): Json<FactorSpec>,
) -> Result<impl IntoResponse, ApiError> {
    if let qb_schema::FactorSource::Dsl { ref expression } = spec.source {
        qb_dsl::parse(expression).map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    }
    st.store
        .upsert_factor(&spec)
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let _ = st.events_tx.send(EngineEvent::FactorRegistered { factor: spec.clone() });
    Ok((StatusCode::CREATED, Json(spec)))
}

#[derive(Deserialize)]
struct EvalFactorReq {
    dataset_id: String,
    #[serde(default = "default_fwd")]
    forward_days: usize,
    #[serde(default = "default_q")]
    quantiles: usize,
}
fn default_fwd() -> usize { 5 }
fn default_q() -> usize { 5 }

async fn evaluate_factor_handler(
    State(st): State<Arc<EngineState>>,
    AxPath(id): AxPath<String>,
    Json(req): Json<EvalFactorReq>,
) -> Result<impl IntoResponse, ApiError> {
    let eval = st
        .evaluate_factor(&id, &req.dataset_id, req.forward_days, req.quantiles)
        .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(eval))
}

async fn list_runs(State(st): State<Arc<EngineState>>) -> Result<impl IntoResponse, ApiError> {
    let runs = st.store.list_runs().map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(runs))
}

async fn run_backtest_handler(
    State(st): State<Arc<EngineState>>,
    Json(spec): Json<StrategySpec>,
) -> Result<impl IntoResponse, ApiError> {
    let summary = st
        .execute_backtest(spec)
        .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    Ok((StatusCode::CREATED, Json(summary)))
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
    run_id: Option<String>,
    factor_id: Option<String>,
}

async fn get_chart_handler(
    State(st): State<Arc<EngineState>>,
    AxPath((dataset_id, symbol)): AxPath<(String, String)>,
    Query(q): Query<ChartQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let bundle = st
        .build_chart_bundle(&dataset_id, &symbol, q.run_id.as_deref(), q.factor_id.as_deref())
        .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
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
        symbol: req.symbol.to_uppercase(),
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
