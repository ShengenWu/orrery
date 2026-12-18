use super::{
    ApiError, BacktestInputs, Binding, EngineState, PreparedBacktest, WARMUP_DAYS, err_resp,
    evidence::RunPanels,
    research::{self, RequestActor},
    validate_raw_strategy,
};
use anyhow::{Context, Result, anyhow, ensure};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post},
};
use qb_data::{
    CategoricalColumn, DataManager, MarketPanel, UniverseSel,
    dataset::PinnedDatasets,
    panel::{bar_window_bound, bar_window_bounds, bar_window_start_date},
    sources::{DividendWarning, FactorPanel},
};
use qb_dsl::{DurationUnit, Expr, IntradayKey, IntradayRef};
use qb_schema::{
    Actor, BacktestRequest, CreateSweepRequest, DEFAULT_SWEEP_MAX_COMBOS, FactorSource, FactorSpec,
    MAX_HUMAN_SWEEP_COMBOS, MetricDistribution, SelectSpec, SelectionRule, ShortSelectionRule,
    SizingSpec, SweepAggregateStats, SweepAxis, SweepComboRow, SweepDetail, SweepHeatmap,
    SweepKind, SweepRowStatus, SweepStatus, SweepSummary, Timeframe, bars_per_year,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{sync::Semaphore, task::JoinSet};

const MEMORY_BUDGET_BYTES: usize = 512 * 1024 * 1024;

pub(super) fn router() -> Router<Arc<EngineState>> {
    Router::new()
        .route("/api/v1/sweeps", get(list).post(create))
        .route("/api/v1/sweeps/{id}", get(detail))
        .route("/api/v1/sweeps/{id}/cancel", post(cancel))
}

fn internal_error(error: impl std::fmt::Display) -> ApiError {
    err_resp(StatusCode::INTERNAL_SERVER_ERROR, error)
}

fn not_found() -> ApiError {
    err_resp(StatusCode::NOT_FOUND, "sweep not found")
}

async fn create(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    body: Result<Json<Box<RawValue>>, JsonRejection>,
) -> Result<(StatusCode, Json<SweepSummary>), ApiError> {
    let Json(raw) = body.map_err(|error| err_resp(StatusCode::BAD_REQUEST, error.body_text()))?;
    let value: Value = serde_json::from_str(raw.get())
        .map_err(|error| err_resp(StatusCode::BAD_REQUEST, error))?;
    validate_raw_strategy(&value["base"])
        .map_err(|error| err_resp(StatusCode::BAD_REQUEST, error))?;
    let Json(request) = Json::<CreateSweepRequest>::from_bytes(raw.get().as_bytes())
        .map_err(|error| err_resp(StatusCode::BAD_REQUEST, error.body_text()))?;

    let launcher = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let work = preflight(&st, &request, actor).map_err(super::operation_error)?;
        let summary = work.summary.clone();
        let flag = Arc::new(AtomicBool::new(false));
        let mut active = st.active_sweeps.lock().unwrap();
        st.store
            .insert_sweep(&summary, &request, &work.rows)
            .map_err(internal_error)?;
        active.insert(summary.sweep_id.clone(), flag.clone());
        st.sweeps_in_flight.fetch_add(1, Ordering::Relaxed);
        launcher.spawn(run(st.clone(), work, flag));
        Ok((StatusCode::ACCEPTED, Json(summary)))
    })
    .await
    .map_err(internal_error)?
}

async fn list(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
) -> Result<Json<Vec<SweepSummary>>, ApiError> {
    tokio::task::spawn_blocking(move || st.store.list_sweeps())
        .await
        .map_err(internal_error)?
        .map(Json)
        .map_err(internal_error)
}

async fn detail(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
    Path(id): Path<String>,
) -> Result<Json<SweepDetail>, ApiError> {
    let result = tokio::task::spawn_blocking(move || {
        let Some((summary, rows, kind)) = st.store.get_sweep(&id)? else {
            return Ok::<_, anyhow::Error>(None);
        };
        Ok(Some(SweepDetail {
            stats: aggregate(&rows),
            heatmap: heatmap(&kind, &rows),
            summary,
            rows,
        }))
    })
    .await
    .map_err(internal_error)?
    .map_err(internal_error)?;
    result.map(Json).ok_or_else(not_found)
}

async fn cancel(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
    Path(id): Path<String>,
) -> Result<Json<SweepSummary>, ApiError> {
    let summary = tokio::task::spawn_blocking(move || {
        // Final publication takes this lock too. A cancellation either precedes it
        // or observes the terminal state, even if the last child just committed.
        let active = st.active_sweeps.lock().unwrap();
        let summary = st.store.get_sweep_summary(&id)?;
        if let Some(flag) = active.get(&id) {
            flag.store(true, Ordering::Release);
        }
        Ok::<_, anyhow::Error>(summary)
    })
    .await
    .map_err(internal_error)?
    .map_err(internal_error)?;
    summary.map(Json).ok_or_else(not_found)
}

pub(crate) fn choose_concurrency(
    requested: Option<u32>,
    available_parallelism: usize,
    estimated_panel_bytes: usize,
    memory_budget_bytes: usize,
) -> u32 {
    let default_max = (available_parallelism / 2).clamp(1, 4) as u32;
    let desired = requested.map_or(default_max, |r| r.clamp(1, default_max));
    (1..=desired)
        .rev()
        .find(|&n| {
            estimated_panel_bytes
                .checked_mul(n as usize)
                .is_some_and(|bytes| bytes <= memory_budget_bytes)
        })
        .unwrap_or(1)
}

struct Work {
    summary: SweepSummary,
    rows: Vec<SweepComboRow>,
    combos: Vec<Combo>,
}

struct Combo {
    request: BacktestRequest,
    prepared: PreparedBacktest,
}

fn validate_axes(axes: &[SweepAxis], strategy: &Value, limit: u32) -> Result<u32> {
    ensure!(!axes.is_empty(), "grid axes must not be empty");
    let mut pointers = BTreeSet::new();
    let mut count = 1u32;
    for axis in axes {
        let pointer = &axis.pointer;
        ensure!(
            pointer.starts_with('/')
                && pointer
                    .split('~')
                    .skip(1)
                    .all(|s| s.starts_with(['0', '1'])),
            "invalid RFC 6901 pointer '{pointer}'",
        );
        ensure!(
            pointers.insert(pointer),
            "duplicate grid pointer '{pointer}'"
        );
        ensure!(
            strategy.pointer(pointer).is_some(),
            "grid pointer '{pointer}' does not exist"
        );
        ensure!(
            !axis.values.is_empty(),
            "grid pointer '{pointer}' has no values"
        );
        count = u32::try_from(axis.values.len())
            .ok()
            .and_then(|n| count.checked_mul(n))
            .context("grid combination count overflows u32")?;
    }
    ensure!(
        count <= limit,
        "grid produces {count} combinations, exceeding limit {limit}"
    );
    Ok(count)
}

fn pending(index: u32, label: String, params: BTreeMap<String, Value>) -> SweepComboRow {
    SweepComboRow {
        combo_index: index,
        label,
        params,
        status: SweepRowStatus::Pending,
        run_id: None,
        sharpe: None,
        cagr: None,
        max_drawdown: None,
        total_return: None,
        error: None,
    }
}

fn grid(
    request: &BacktestRequest,
    axes: &[SweepAxis],
    limit: u32,
) -> Result<Vec<(BacktestRequest, SweepComboRow)>> {
    let strategy = serde_json::to_value(&request.strategy)?;
    let count = validate_axes(axes, &strategy, limit)?;
    let mut expanded = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mut cursor = index as usize;
        let mut selections = Vec::with_capacity(axes.len());
        for axis in axes {
            selections.push(&axis.values[cursor % axis.values.len()]);
            cursor /= axis.values.len();
        }
        let mut strategy = strategy.clone();
        let mut label = Vec::with_capacity(axes.len());
        let mut params = BTreeMap::new();
        for (axis, value) in axes.iter().zip(selections) {
            *strategy.pointer_mut(&axis.pointer).with_context(|| {
                format!(
                    "grid combination {index}: pointer '{}' does not exist after replacement",
                    axis.pointer
                )
            })? = value.clone();
            label.push(format!("{}={value}", axis.pointer));
            params.insert(axis.pointer.clone(), value.clone());
        }
        let raw = json!({ "strategy": strategy });
        validate_raw_strategy(&raw).with_context(|| format!("grid combination {index}"))?;
        let mut req = request.clone();
        req.strategy = serde_json::from_value(raw["strategy"].clone())
            .with_context(|| format!("invalid strategy for grid combination {index}"))?;
        expanded.push((req, pending(index, label.join(", "), params)));
    }
    Ok(expanded)
}

#[derive(Clone, Copy)]
struct WalkForward {
    train: u64,
    test: u64,
    step: u64,
    anchored: bool,
}

impl WalkForward {
    fn folds(
        self,
        panel: &FactorPanel,
        request: &BacktestRequest,
        limit: u32,
        resampled: bool,
    ) -> Result<impl Iterator<Item = Result<(qb_schema::RunWindow, SweepComboRow)>>> {
        let bounds = bar_window_bounds(request.window.start(), request.window.end())?;
        let first = panel.bars.partition_point(|&ts| ts < bounds.start);
        let last = panel.bars.partition_point(|&ts| ts < bounds.end);
        let bars = (last - first) as u64;
        let width = self.train + self.test;
        let count = bars
            .checked_sub(width)
            .map_or(0, |remaining| 1 + remaining / self.step);
        ensure!(
            count > 0,
            "样本内有 {bars} 根 bar，生成 {count} 折，样本内 bar 数不足以生成滚动前推折"
        );
        ensure!(
            count <= u64::from(limit),
            "样本内有 {bars} 根 bar，生成 {count} 折，超过上限 {limit}"
        );
        Ok((0..count).map(move |index| {
            let train_end = first + (self.train + index * self.step) as usize;
            let train_start = if self.anchored {
                first
            } else {
                train_end - self.train as usize
            };
            let test_end = train_end + self.test as usize;
            let train_window = [panel.bar_label(train_start), panel.bar_label(train_end - 1)];
            let test_window = [panel.bar_label(train_end), panel.bar_label(test_end - 1)];
            let mut params = BTreeMap::from([
                ("train_start".into(), json!(train_window[0])),
                ("train_end".into(), json!(train_window[1])),
                ("test_start".into(), json!(test_window[0])),
                ("test_end".into(), json!(test_window[1])),
                ("train_window".into(), json!(train_window)),
                ("test_window".into(), json!(test_window)),
                ("anchored".into(), json!(self.anchored)),
            ]);
            let label = format!("{} – {}", test_window[0], test_window[1]);
            let mut actual = test_window;
            if resampled {
                actual[1] = fold_end(panel, test_end - 1, bounds.end)?;
                params.insert(
                    "train_actual_window".into(),
                    json!([train_window[0], fold_end(panel, train_end - 1, bounds.end)?,]),
                );
                params.insert("test_actual_window".into(), json!(actual));
            }
            Ok((
                qb_schema::RunWindow {
                    in_sample: actual,
                    out_of_sample: Default::default(),
                },
                pending(index as u32, label, params),
            ))
        }))
    }
}

fn fold_end(panel: &MarketPanel, index: usize, parent_end: i64) -> Result<String> {
    let next = panel.bars.get(index + 1).copied().unwrap_or(i64::MAX);
    let ceiling = parent_end.min(next);
    let end = panel.bar_ends[index].min(ceiling) - 1;
    let instant = chrono::DateTime::from_timestamp_millis(end).context("invalid fold end")?;
    let day = instant.date_naive().to_string();
    if panel.timeframe != Timeframe::H4 && bar_window_bound(&day, true)? <= ceiling {
        Ok(day)
    } else {
        Ok(instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    }
}

fn preflight(st: &EngineState, request: &CreateSweepRequest, actor: Actor) -> Result<Work> {
    let base = &request.base;
    ensure!(
        !base.window.has_oos()
            && base
                .window
                .out_of_sample
                .iter()
                .all(|s| s.trim().is_empty()),
        "Sweep 禁止触碰样本外窗口",
    );
    bar_window_bounds(base.window.start(), base.window.end())?;
    research::check_trial(&st.store, actor, base.hypothesis_id.as_deref(), false)?;
    let ceiling = match actor {
        Actor::Agent => DEFAULT_SWEEP_MAX_COMBOS,
        Actor::Human => MAX_HUMAN_SWEEP_COMBOS,
    };
    let limit = request.max_combinations.unwrap_or(DEFAULT_SWEEP_MAX_COMBOS);
    ensure!(
        (1..=ceiling).contains(&limit),
        "max_combinations must be between 1 and {ceiling}"
    );

    let (kind_type, walk, expanded) = match &request.kind {
        SweepKind::Grid { axes } => ("grid", None, grid(base, axes, limit)?),
        SweepKind::WalkForward {
            train_bars,
            test_bars,
            step_bars,
            anchored,
        } => {
            ensure!(
                [train_bars, test_bars, step_bars]
                    .into_iter()
                    .all(|&n| n > 0),
                "train_bars, test_bars and step_bars must be positive"
            );
            (
                "walk_forward",
                Some(WalkForward {
                    train: (*train_bars).into(),
                    test: (*test_bars).into(),
                    step: (*step_bars).into(),
                    anchored: *anchored,
                }),
                vec![(base.clone(), pending(0, String::new(), BTreeMap::new()))],
            )
        }
    };
    let (mut combos, mut rows): (Vec<_>, Vec<_>) = expanded
        .into_iter()
        .map(|(mut req, row)| {
            req.window.out_of_sample = Default::default();
            let portfolio = &req.strategy.portfolio;
            ensure!(
                !matches!(portfolio.selection, Some(SelectionRule::TopN { n: 0 }))
                    && !matches!(
                        portfolio.select,
                        Some(
                            SelectSpec::Rank {
                                long: Some(SelectionRule::TopN { n: 0 }),
                                ..
                            } | SelectSpec::Rank {
                                short: Some(ShortSelectionRule::TopN { n: 0 }),
                                ..
                            }
                        )
                    ),
                "invalid strategy for combination {}: top_n requires n >= 1",
                row.combo_index,
            );
            let mut prepared = st
                .prepare_backtest(&req)
                .with_context(|| format!("invalid strategy for combination {}", row.combo_index))?;
            prepared.actor = Some(actor);
            let inputs = st.backtest_inputs(&req, &prepared, None)?;
            prepared.warmup = backtest_warmup(&st.data, &req, &prepared, &inputs)?;
            prepared.inputs = Some(inputs);
            Ok((
                Combo {
                    request: req,
                    prepared,
                },
                row,
            ))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();

    let first = &combos[0].prepared;
    let binding = first.binding.clone();
    let timeframe = first.timeframe;
    let generation = first.generation.clone();
    let universe = UniverseSel::Registered(binding.universe_id.clone());
    let plan = plan_reads(base, &combos, &binding, timeframe)?;
    let mut panels = RunPanels::pin(
        &st.data,
        &binding.source_id,
        plan.panel_fields(),
        None,
        true,
    )?;
    research::check_oos_source(
        &st.data,
        &binding.source_id,
        timeframe,
        plan.panel_fields(),
        &plan
            .intraday
            .values()
            .flat_map(|read| read.fields.iter().cloned())
            .collect(),
        &panels.datasets,
    )?;
    for combo in &combos {
        let prepared = &combo.prepared;
        let inputs = prepared.inputs.as_ref().unwrap();
        let start =
            prepared
                .warmup
                .start(base.window.start(), &binding.market, timeframe, timeframe)?;
        st.check_backtest_references(
            &st.data,
            &binding,
            &inputs.references,
            &start,
            base.window.end(),
        )?;
        st.validate_strategy_projections(
            &st.data,
            &binding,
            timeframe,
            &prepared.expressions,
            inputs,
            &panels.datasets,
        )?;
    }
    panels.verify(None)?;
    let resampled = st
        .data
        .source_frequency(&binding.source_id)?
        .parse::<Timeframe>()
        .ok()
        != Some(timeframe);
    let mut warning = DividendWarning::default();
    let panel = plan
        .load_main(
            &st.data,
            &binding.source_id,
            &universe,
            &panels.datasets,
            &mut warning,
        )
        .map_err(|error| {
            // The panel loader reports an entirely empty source window before
            // returning a panel. This is also a zero-fold result.
            let empty = format!(
                "source '{}' returned no bars for universe '{}' in ",
                binding.source_id, binding.universe_id,
            );
            if walk.is_some() && error.to_string().starts_with(&empty) {
                error.context("样本内有 0 根 bar，生成 0 折，样本内 bar 数不足以生成滚动前推折")
            } else {
                error
            }
        })?;
    if let Some(walk) = walk {
        let combo = combos.pop().unwrap();
        let folds = walk
            .folds(&panel, &combo.request, limit, resampled)?
            .collect::<Result<Vec<_>>>()?;
        rows.clear();
        for (window, row) in folds {
            let mut req = combo.request.clone();
            req.window = window;
            // All folds use the same resolved strategy and factor definitions.
            let prepared = PreparedBacktest {
                binding: combo.prepared.binding.clone(),
                timeframe,
                strategy: combo.prepared.strategy.clone(),
                actor: Some(actor),
                generation: generation.clone(),
                expressions: combo.prepared.expressions.clone(),
                inputs: combo.prepared.inputs.clone(),
                warmup: combo.prepared.warmup.clone(),
                cut: None,
                shared: None,
            };
            combos.push(Combo {
                request: req,
                prepared,
            });
            rows.push(row);
        }
    }
    let shared = Arc::new(SharedPanels::with_main(
        &st.data,
        &binding.source_id,
        &universe,
        plan,
        panel,
        panels,
        &mut warning,
    )?);
    ensure!(
        Arc::ptr_eq(&generation, &st.data.factor_cache().generation()),
        "data registry or cache changed while preparing this sweep"
    );
    for combo in &mut combos {
        combo.prepared.cut = Some(shared.plan_cut(
            &combo.request,
            &combo.prepared.warmup,
            walk.is_some() && resampled,
        )?);
        combo.prepared.shared = Some(shared.clone());
    }

    let concurrency = choose_concurrency(
        request.concurrency,
        std::thread::available_parallelism().map_or(1, usize::from),
        shared.approx_bytes(),
        MEMORY_BUDGET_BYTES,
    );
    let summary = SweepSummary {
        sweep_id: format!("sweep_{}", uuid::Uuid::new_v4().simple()),
        name: request
            .name
            .clone()
            .unwrap_or_else(|| format!("{} ({kind_type})", base.strategy.name)),
        kind_type: kind_type.into(),
        status: SweepStatus::Running,
        hypothesis_id: base.hypothesis_id.clone(),
        actor,
        source_id: binding.source_id,
        universe_id: binding.universe_id,
        timeframe,
        window: base.window.clone(),
        total_combos: combos.len() as u32,
        completed_combos: 0,
        failed_combos: 0,
        cancelled_combos: 0,
        concurrency,
        created_at: chrono::Utc::now().to_rfc3339(),
        finished_at: None,
        error: None,
    };
    Ok(Work {
        summary,
        rows,
        combos,
    })
}

async fn run(st: Arc<EngineState>, work: Work, cancel: Arc<AtomicBool>) {
    let id = Arc::new(work.summary.sweep_id);
    let semaphore = Arc::new(Semaphore::new(work.summary.concurrency as usize));
    let mut workers = JoinSet::new();
    for (index, combo) in work.combos.into_iter().enumerate() {
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("sweep semaphore remains open");
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let st = st.clone();
        let id = id.clone();
        let cancel = cancel.clone();
        workers.spawn(async move {
            let index = index as u32;
            let worker_state = st.clone();
            let worker_id = id.clone();
            let cancelled = cancel.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                worker_state.execute_research_backtest(
                    combo.request,
                    combo.prepared,
                    Some((&worker_id, index)),
                    &|| cancelled.load(Ordering::Acquire),
                )
            })
            .await;
            let result = result.unwrap_or_else(|error| Err(error.into()));
            if let Err(error) = result {
                let (status, error) = if error.is::<qb_backtest::BacktestCancelled>() {
                    (SweepRowStatus::Cancelled, None)
                } else {
                    (SweepRowStatus::Failed, Some(format!("{error:#}")))
                };
                st.store.upsert_sweep_row(&id, index, status, error)?;
            }
            Ok::<_, anyhow::Error>(())
        });
    }
    let mut error = None;
    while let Some(result) = workers.join_next().await {
        if let Err(failure) = result
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
        {
            error.get_or_insert_with(|| format!("{failure:#}"));
        }
    }
    let result = tokio::task::spawn_blocking(move || {
        let mut active = st.active_sweeps.lock().unwrap();
        let result = st
            .store
            .finish_sweep(&id, cancel.load(Ordering::Acquire), error.as_deref());
        active.remove(id.as_str());
        let in_flight = st.sweeps_in_flight.fetch_sub(1, Ordering::Relaxed) - 1;
        tracing::debug!(sweep_id = %id, in_flight, "sweep worker exited");
        result.with_context(|| format!("finish sweep {id}"))
    })
    .await;
    if let Err(error) = result
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
    {
        tracing::error!(%error, "sweep finalization failed");
    }
}

// These fields are private replay inputs. Both the original and its replay use
// these exact projections and window bounds before applying their trading window.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SharedReadPlan {
    pub(super) timeframe: Timeframe,
    pub(super) end: String,
    main: PanelRead,
    coarse: BTreeMap<Timeframe, PanelRead>,
    intraday: BTreeMap<IntradayKey, IntradayProjection>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PanelRead {
    start: String,
    fields: Vec<String>,
    extra_symbols: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntradayProjection {
    fine: String,
    fields: Vec<String>,
    extra_symbols: Vec<String>,
    warmup_bars: usize,
}

impl From<&IntradayRef> for IntradayProjection {
    fn from(reference: &IntradayRef) -> Self {
        Self {
            fine: reference.fine.clone(),
            fields: reference.requires.clone(),
            extra_symbols: reference.extra_symbols.clone(),
            warmup_bars: reference.warmup_bars,
        }
    }
}

impl PanelRead {
    fn normalize(&mut self) {
        self.fields.sort_unstable();
        self.fields.dedup();
        self.extra_symbols.sort_unstable();
        self.extra_symbols.dedup();
    }

    fn load(
        &self,
        data: &DataManager,
        source: &str,
        universe: &UniverseSel,
        end: &str,
        timeframe: Timeframe,
        datasets: &PinnedDatasets,
        warning: &mut DividendWarning,
    ) -> Result<FactorPanel> {
        data.factor_panel_with_datasets(
            source,
            universe,
            Some(&self.start),
            Some(end),
            &self.extra_symbols,
            &self.fields,
            Some(timeframe),
            warning,
            Some(datasets),
        )
    }
}

impl SharedReadPlan {
    fn load_main(
        &self,
        data: &DataManager,
        source: &str,
        universe: &UniverseSel,
        datasets: &PinnedDatasets,
        warning: &mut DividendWarning,
    ) -> Result<FactorPanel> {
        self.main.load(
            data,
            source,
            universe,
            &self.end,
            self.timeframe,
            datasets,
            warning,
        )
    }

    pub(super) fn panel_fields(&self) -> impl Iterator<Item = &String> {
        self.main
            .fields
            .iter()
            .chain(self.coarse.values().flat_map(|panel| &panel.fields))
    }

    pub(super) fn validate_window(&self, request: &BacktestRequest) -> Result<()> {
        let test = bar_window_bounds(request.window.start(), request.window.end())?;
        let last_bar = bar_window_bound(request.window.end(), false)?;
        let shared = bar_window_bounds(&self.main.start, &self.end)?;
        ensure!(
            request.timeframe == Some(self.timeframe)
                && !request.window.has_oos()
                && shared.contains(&test.start)
                && shared.contains(&last_bar),
            qb_store::InvalidRunEvidence,
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SweepCut {
    starts: BTreeMap<Timeframe, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    resampled_fold: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dropped_tail: Option<i64>,
}

impl SweepCut {
    pub(super) fn start(&self, timeframe: Timeframe) -> Result<&str> {
        self.starts
            .get(&timeframe)
            .map(String::as_str)
            .ok_or(qb_store::InvalidRunEvidence.into())
    }
}

pub(super) struct CalculationPanels {
    pub(super) main: FactorPanel,
    coarse: BTreeMap<Timeframe, FactorPanel>,
    cells: Range<usize>,
}

fn panel_range(panel: &MarketPanel, start: &str, end: &str) -> Result<Range<usize>> {
    let bounds = bar_window_bounds(start, end)?;
    Ok(panel.bars.partition_point(|&bar| bar < bounds.start)
        ..panel.bars.partition_point(|&bar| bar < bounds.end))
}

fn cut_tail(panel: &FactorPanel, rows: &mut Range<usize>, end: i64) -> Option<i64> {
    if rows.start >= rows.end {
        return None;
    }
    let index = rows.end - 1;
    if panel.incomplete_bar_ends(index, false).is_some() || panel.bar_ends[index] > end {
        rows.end -= 1;
        Some(panel.bars[index])
    } else {
        None
    }
}

fn slice_panel(data: &DataManager, panel: &FactorPanel, rows: Range<usize>) -> FactorPanel {
    if rows == (0..panel.n_dates()) {
        return panel.clone();
    }
    let width = panel.n_symbols();
    let cells = rows.start * width..rows.end * width;
    let bars = panel.bars[rows.clone()].to_vec();
    let mut ret = panel.ret[cells.clone()].to_vec();
    let mut o2o = panel.open_to_next_open_ret[cells.clone()].to_vec();
    let mut c2c = panel.close_to_next_close_ret[cells.clone()].to_vec();
    let mut adv20 = panel.adv20[cells.clone()].to_vec();
    if !rows.is_empty() {
        // Standalone panels define derivatives only from observations inside
        // their read. Interior values already have exactly the same operands.
        ret[..width].fill(f64::NAN);
        let last = (rows.len() - 1) * width;
        o2o[last..].fill(f64::NAN);
        c2c[last..].fill(f64::NAN);
        adv20[..rows.len().min(19) * width].fill(f64::NAN);
    }
    let bar_to_idx = bars
        .iter()
        .enumerate()
        .map(|(index, &bar)| (bar, index))
        .collect();
    data.factor_cache().snapshot(Arc::new(MarketPanel {
        source_id: panel.source_id.clone(),
        source_name: panel.source_name.clone(),
        universe_id: panel.universe_id.clone(),
        market: panel.market.clone(),
        price_adjusted: panel.price_adjusted,
        has_dividends: panel.has_dividends,
        has_vwap: panel.has_vwap,
        vwap_filled: if panel.vwap_filled.is_empty() || !panel.vwap_filled[cells.clone()].iter().any(|&v| v) { Vec::new() } else { panel.vwap_filled[cells.clone()].to_vec() },
        quality_warnings: panel.quality_warnings,
        bars,
        bar_ends: panel.bar_ends[rows].to_vec(),
        bar_to_idx,
        timeframe: panel.timeframe,
        bars_per_year_override: panel.bars_per_year_override,
        timezone: panel.timezone.clone(),
        symbols: panel.symbols.clone(),
        symbol_to_idx: panel.symbol_to_idx.clone(),
        member: panel.member[cells.clone()].to_vec(),
        open: panel.open[cells.clone()].to_vec(),
        high: panel.high[cells.clone()].to_vec(),
        low: panel.low[cells.clone()].to_vec(),
        close: panel.close[cells.clone()].to_vec(),
        volume: panel.volume[cells.clone()].to_vec(),
        vwap: panel.vwap[cells.clone()].to_vec(),
        dividend: panel.dividend[cells.clone()].to_vec(),
        ret,
        open_to_next_open_ret: o2o,
        close_to_next_close_ret: c2c,
        adv20,
        extra: panel
            .extra
            .iter()
            .map(|(name, values)| (name.clone(), values[cells.clone()].to_vec()))
            .collect(),
        categorical: panel
            .categorical
            .iter()
            .map(|(name, column)| {
                (
                    name.clone(),
                    CategoricalColumn {
                        dict: column.dict.clone(),
                        codes: column.codes[cells.clone()].to_vec(),
                    },
                )
            })
            .collect(),
    }))
}

type IntradayMatrix = OnceLock<Result<Vec<f64>, String>>;

pub(super) struct SharedPanels {
    pub(super) panel: FactorPanel,
    pub(super) plan: SharedReadPlan,
    coarse: BTreeMap<Timeframe, FactorPanel>,
    intraday: BTreeMap<IntradayKey, IntradayMatrix>,
    evidence_panels: RunPanels,
}

impl SharedPanels {
    pub(super) fn load(
        data: &DataManager,
        source: &str,
        universe: &UniverseSel,
        plan: SharedReadPlan,
        panels: RunPanels,
    ) -> Result<Self> {
        let mut warning = DividendWarning::default();
        let panel = plan.load_main(data, source, universe, &panels.datasets, &mut warning)?;
        Self::with_main(data, source, universe, plan, panel, panels, &mut warning)
    }

    fn with_main(
        data: &DataManager,
        source: &str,
        universe: &UniverseSel,
        plan: SharedReadPlan,
        panel: FactorPanel,
        mut panels: RunPanels,
        warning: &mut DividendWarning,
    ) -> Result<Self> {
        let coarse: BTreeMap<_, _> = plan
            .coarse
            .iter()
            .map(|(&tf, read)| {
                Ok((
                    tf,
                    read.load(
                        data,
                        source,
                        universe,
                        &plan.end,
                        tf,
                        &panels.datasets,
                        warning,
                    )?,
                ))
            })
            .collect::<Result<_>>()?;
        let intraday = plan
            .intraday
            .keys()
            .map(|key| (key.clone(), OnceLock::new()))
            .collect();
        panels.observe(&panel, None);
        for (&tf, coarse_panel) in &coarse {
            panels.observe(coarse_panel, Some(tf));
        }
        Ok(Self {
            panel,
            plan,
            coarse,
            intraday,
            evidence_panels: panels,
        })
    }

    fn approx_bytes(&self) -> usize {
        let coarse = self.coarse.values().fold(0usize, |total, panel| {
            total.saturating_add(panel.approx_bytes())
        });
        let intraday = self
            .panel
            .n_dates()
            .saturating_mul(self.panel.n_symbols())
            .saturating_mul(self.intraday.len())
            .saturating_mul(std::mem::size_of::<f64>());
        self.panel
            .approx_bytes()
            .saturating_add(coarse)
            .saturating_add(intraday)
    }

    pub(super) fn evidence_panels(&self) -> RunPanels {
        self.evidence_panels.clone()
    }

    fn plan_cut(
        &self,
        request: &BacktestRequest,
        warmup: &Warmup,
        resampled_fold: bool,
    ) -> Result<SweepCut> {
        let starts: BTreeMap<_, _> = std::iter::once(self.plan.timeframe)
            .chain(self.coarse.keys().copied())
            .map(|tf| {
                Ok((
                    tf,
                    warmup.start(
                        request.window.start(),
                        &self.panel.market,
                        self.plan.timeframe,
                        tf,
                    )?,
                ))
            })
            .collect::<Result<_>>()?;
        let mut rows = panel_range(
            &self.panel,
            &starts[&self.plan.timeframe],
            request.window.end(),
        )?;
        let end = bar_window_bound(request.window.end(), true)?;
        let dropped_tail = if resampled_fold {
            cut_tail(&self.panel, &mut rows, end)
        } else {
            None
        };
        Ok(SweepCut {
            starts,
            resampled_fold,
            dropped_tail,
        })
    }

    pub(super) fn calculate(
        &self,
        data: &DataManager,
        request: &BacktestRequest,
        cut: Option<&SweepCut>,
    ) -> Result<CalculationPanels> {
        let Some(cut) = cut else {
            return Ok(CalculationPanels {
                main: self.panel.clone(),
                coarse: self.coarse.clone(),
                cells: 0..self.panel.n_dates() * self.panel.n_symbols(),
            });
        };
        let end = request.window.end();
        let shared_end = bar_window_bound(&self.plan.end, true)?;
        let read_end = bar_window_bound(end, true)?.min(shared_end);
        let start = cut
            .starts
            .get(&self.plan.timeframe)
            .ok_or(qb_store::InvalidRunEvidence)?;
        let mut rows = panel_range(&self.panel, start, end)?;
        if cut.resampled_fold {
            let dropped = cut_tail(&self.panel, &mut rows, read_end);
            ensure!(
                dropped == cut.dropped_tail,
                anyhow::Error::new(qb_store::InvalidRunEvidence).context("重放末桶完整性发生变化")
            );
            let test_start = bar_window_bound(request.window.start(), false)?;
            let remaining = self.panel.bars[rows.clone()]
                .iter()
                .filter(|&&bar| bar >= test_start)
                .count();
            if dropped.is_some() {
                ensure!(
                    remaining >= 2,
                    "窗口末桶在单跑语义下不完整，剩余 bar 数为 {remaining}"
                );
            }
        }
        let coarse = self
            .coarse
            .iter()
            .map(|(&tf, panel)| {
                let start = cut.starts.get(&tf).ok_or(qb_store::InvalidRunEvidence)?;
                let mut range = panel_range(panel, start, end)?;
                if read_end < shared_end {
                    cut_tail(panel, &mut range, read_end);
                }
                Ok((tf, slice_panel(data, panel, range)))
            })
            .collect::<Result<_>>()?;
        let width = self.panel.n_symbols();
        let cells = rows.start * width..rows.end * width;
        Ok(CalculationPanels {
            main: slice_panel(data, &self.panel, rows),
            coarse,
            cells,
        })
    }

    pub(super) fn compute_factor(
        &self,
        st: &EngineState,
        data: &DataManager,
        factor: &FactorSpec,
        calculation: &CalculationPanels,
        warning: &mut DividendWarning,
    ) -> Result<Arc<Vec<f64>>> {
        let FactorSource::Dsl { expression } = &factor.source else {
            return qb_factor::compute_factor_cached(
                data.factor_cache(),
                &calculation.main,
                factor,
                &st.workspace_root,
            );
        };
        let analysis = qb_dsl::analyze(expression)?;
        let coarse = analysis
            .coarse_refs
            .iter()
            .map(|reference| {
                let tf = reference.timeframe;
                Ok((
                    tf,
                    calculation
                        .coarse
                        .get(&tf)
                        .ok_or(qb_store::InvalidRunEvidence)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        if analysis.intraday_refs.is_empty() {
            return qb_factor::compute_factor_cached_with_context(
                data.factor_cache(),
                &calculation.main,
                &coarse,
                factor,
                &st.workspace_root,
                || Ok(BTreeMap::new()),
            );
        }
        // The ordinary factor cache keys by panel identity. Sweep intraday
        // reducers also honor the exact read end, which can cut a bar short.
        let end = bar_window_bound(&self.plan.end, true)?;
        let intraday_results = analysis
            .intraday_refs
            .iter()
            .map(|reference| {
                let key = &reference.key;
                ensure!(
                    self.plan.intraday.get(key) == Some(&IntradayProjection::from(reference)),
                    qb_store::InvalidRunEvidence,
                );
                let matrix = self.intraday[key].get_or_init(|| {
                    EngineState::compute_intraday_bounded(
                        data,
                        &self.panel,
                        std::slice::from_ref(reference),
                        warning,
                        Some(end),
                    )
                    .map(|mut matrices| {
                        matrices
                            .remove(key)
                            .expect("intraday produces every requested matrix")
                    })
                    .map_err(|error| format!("{error:#}"))
                });
                let matrix = matrix.as_ref().map_err(|error| anyhow!("{error}"))?;
                Ok((key.clone(), &matrix[calculation.cells.clone()]))
            })
            .collect::<Result<_>>()?;
        let context = qb_dsl::EvalContext {
            coarse_panels: coarse
                .into_iter()
                .map(|(tf, panel)| (tf, &**panel))
                .collect(),
            intraday_results,
        };
        qb_factor::compute_factor_with_context(
            &calculation.main,
            factor,
            &st.workspace_root,
            &context,
        )
        .map(Arc::new)
    }
}

/// Frozen overrides for reads that need more history than the legacy defaults.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Warmup(BTreeMap<Timeframe, u64>);

impl Warmup {
    pub(super) fn start(
        &self,
        anchor: &str,
        market: &str,
        main: Timeframe,
        timeframe: Timeframe,
    ) -> Result<String> {
        let days = self
            .0
            .get(&timeframe)
            .copied()
            .unwrap_or_else(|| legacy_days(market, main, timeframe));
        bar_window_start_date(anchor)?
            .checked_sub_days(chrono::Days::new(days))
            .context("backtest warmup falls outside supported dates")
            .map(|date| date.to_string())
    }

    pub(super) fn frozen(&self) -> Option<Self> {
        (!self.0.is_empty()).then(|| self.clone())
    }
}

fn legacy_days(market: &str, main: Timeframe, timeframe: Timeframe) -> u64 {
    let ratio = bars_per_year(market, main) / bars_per_year(market, timeframe);
    ((WARMUP_DAYS as f64 * ratio).ceil() as u64).max(WARMUP_DAYS as u64)
}

struct Clock<'a> {
    market: &'a str,
    annual: &'a BTreeMap<Timeframe, f64>,
}

impl Clock<'_> {
    fn days(&self, bars: u64, timeframe: Timeframe) -> u64 {
        let annual = self
            .annual
            .get(&timeframe)
            .copied()
            .unwrap_or_else(|| bars_per_year(self.market, timeframe));
        (bars as f64 * 365.25 / annual).ceil() as u64
    }

    fn window(&self, timeframe: Timeframe, arg: &Expr) -> Result<u64> {
        let text = match arg {
            Expr::Number(bars) => (*bars as usize).to_string(),
            Expr::Duration { n, unit } => format!(
                "{n}{}",
                match unit {
                    DurationUnit::Day => 'd',
                    DurationUnit::Week => 'w',
                }
            ),
            _ => return Ok(0), // DSL validation handles invalid window arguments.
        };
        let bars = timeframe
            .parse_window_bars(&text, self.market)
            .map_err(anyhow::Error::msg)?;
        Ok(self.days(bars as u64, timeframe))
    }

    // The DSL exposes expanded expressions. Walk each dependency path from
    // the outermost window to its inputs, including those on coarser panels.
    fn require(
        &self,
        expr: &Expr,
        timeframe: Timeframe,
        outer: u64,
        days: &mut BTreeMap<Timeframe, u64>,
    ) -> Result<()> {
        let own = match expr {
            Expr::Call { name, args } if name.starts_with("ts_") || name == "atr" => args
                .last()
                .map_or(Ok(0), |arg| self.window(timeframe, arg))?,
            Expr::Field(name) if name == "ret" => self.days(1, timeframe),
            Expr::Field(name) if name == "adv20" => self.days(20, timeframe),
            _ => 0,
        };
        let required = outer.saturating_add(own);
        let entry = days.entry(timeframe).or_default();
        *entry = (*entry).max(required);
        match expr {
            Expr::UnaryNeg(child) | Expr::UnaryNot(child) => {
                self.require(child, timeframe, required, days)?
            }
            Expr::Binary { lhs, rhs, .. } => {
                self.require(lhs, timeframe, required, days)?;
                self.require(rhs, timeframe, required, days)?;
            }
            Expr::Tf { target, child, .. } => {
                self.require(
                    child,
                    *target,
                    required.saturating_add(self.days(1, *target)),
                    days,
                )?;
            }
            // The fine reader handles its own rolling prehistory per chunk.
            Expr::Call { args, .. } => {
                for arg in args {
                    self.require(arg, timeframe, required, days)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) fn backtest_warmup(
    data: &DataManager,
    request: &BacktestRequest,
    prepared: &PreparedBacktest,
    inputs: &BacktestInputs,
) -> Result<Warmup> {
    let source = data.source_entry(&prepared.binding.source_id)?;
    let timeframe = prepared.timeframe;
    let market = &prepared.binding.market;
    let clock = Clock {
        market,
        annual: &source.bars_per_year,
    };
    let lag = clock.days(
        prepared.strategy.execution().signal_lag_bars as u64,
        timeframe,
    );
    let portfolio = &request.strategy.portfolio;
    let sizing = match portfolio.sizing.as_ref() {
        Some(
            SizingSpec::InvVol { window }
            | SizingSpec::RiskParity { window, .. }
            | SizingSpec::VolTarget { window, .. },
        ) => Some(window),
        Some(SizingSpec::AtrRisk { atr_window, .. }) => Some(atr_window),
        _ => None,
    };
    let budget = portfolio
        .budget
        .as_ref()
        .and_then(|budget| budget.target_vol.as_ref());
    let bars = sizing
        .into_iter()
        .chain(budget.map(|target| &target.window))
        .try_fold(0usize, |max, window| {
            timeframe
                .parse_window_bars(window, market)
                .map(|bars| max.max(bars))
        })
        .map_err(anyhow::Error::msg)?;
    let mut days = BTreeMap::from([(
        timeframe,
        lag.saturating_add(clock.days(bars as u64, timeframe)),
    )]);
    for factor in inputs
        .signal_factors
        .iter()
        .chain(&inputs.filter_specs)
        .chain(prepared.expressions.panel_inputs().map(|rule| &rule.factor))
    {
        let FactorSource::Dsl { expression } = &factor.source else {
            continue;
        };
        clock.require(&qb_dsl::parse(expression)?, timeframe, lag, &mut days)?;
        for reference in qb_dsl::analyze(expression)?.intraday_refs {
            let fine_per_day = super::intraday_bars_per_day(market, &reference.fine) as f64;
            let daily_annualizer = source
                .bars_per_year
                .get(&Timeframe::D1)
                .copied()
                .unwrap_or_else(|| bars_per_year(market, Timeframe::D1));
            let fine_days = (reference.warmup_bars as f64 * 365.25
                / (fine_per_day * daily_annualizer))
                .ceil() as u64;
            let entry = days.entry(timeframe).or_default();
            *entry = (*entry).max(fine_days.saturating_add(lag));
        }
    }
    for days in days.values_mut() {
        *days = days.saturating_add(days.div_ceil(10)).saturating_add(10);
    }
    days.retain(|&tf, &mut days| days > legacy_days(market, timeframe, tf));
    Ok(Warmup(days))
}

fn plan_reads(
    base: &BacktestRequest,
    combos: &[Combo],
    binding: &Binding,
    timeframe: Timeframe,
) -> Result<SharedReadPlan> {
    let mut main = PanelRead::default();
    let mut coarse = BTreeMap::<Timeframe, PanelRead>::new();
    let mut intraday = BTreeMap::new();
    for combo in combos {
        let prepared = &combo.prepared;
        ensure!(
            prepared.timeframe == timeframe
                && prepared.binding.source_id == binding.source_id
                && prepared.binding.universe_id == binding.universe_id,
            "all grid combinations must share a source, universe and timeframe",
        );
        ensure!(
            Arc::ptr_eq(&prepared.generation, &combos[0].prepared.generation),
            "data registry or cache changed while preparing this sweep"
        );
        let BacktestInputs {
            fields,
            extra_symbols,
            signal_factors,
            filter_specs,
            ..
        } = prepared.inputs.as_ref().expect("sweep inputs prepared");
        main.fields.extend(fields.iter().cloned());
        main.extra_symbols.extend(extra_symbols.iter().cloned());
        let expressions = &prepared.expressions;
        for (factor, extra) in signal_factors
            .iter()
            .chain(filter_specs)
            .chain(expressions.rules.values().map(|rule| &rule.factor))
            .map(|factor| (factor, &[][..]))
            .chain(
                expressions
                    .states
                    .values()
                    .flat_map(|state| &state.slots)
                    .map(|slot| (&slot.factor, expressions.overlay_symbols.as_slice())),
            )
        {
            let FactorSource::Dsl { expression } = &factor.source else {
                continue;
            };
            let analysis = qb_dsl::analyze(expression)?;
            for reference in analysis.coarse_refs {
                let read = coarse.entry(reference.timeframe).or_default();
                read.fields.extend(reference.requires);
                read.extra_symbols.extend(reference.extra_symbols);
                read.extra_symbols.extend_from_slice(extra);
            }
            for reference in analysis.intraday_refs {
                intraday.insert(reference.key.clone(), IntradayProjection::from(&reference));
            }
        }
    }
    let set_start = |tf, read: &mut PanelRead| -> Result<()> {
        // Use the parent's start as a lower bound. A walk-forward test starts
        // later, and its precise warmup is selected after the bar-count check.
        read.start = combos
            .iter()
            .map(|combo| {
                combo
                    .prepared
                    .warmup
                    .start(base.window.start(), &binding.market, timeframe, tf)
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .min()
            .expect("at least one combination");
        read.normalize();
        Ok(())
    };
    set_start(timeframe, &mut main)?;
    for (&tf, read) in &mut coarse {
        set_start(tf, read)?;
    }
    Ok(SharedReadPlan {
        timeframe,
        end: base.window.end().into(),
        main,
        coarse,
        intraday,
    })
}

fn aggregate(rows: &[SweepComboRow]) -> SweepAggregateStats {
    let metric = |pick: fn(&SweepComboRow) -> Option<f64>| {
        let mut values: Vec<_> = rows
            .iter()
            .filter(|row| row.status == SweepRowStatus::Completed)
            .filter_map(pick)
            .filter(|value| value.is_finite())
            .collect();
        values.sort_unstable_by(f64::total_cmp);
        let last = values.len().checked_sub(1)?;
        let quantile = |p| {
            let h: f64 = p * last as f64;
            let frac = h.fract();
            values[h.floor() as usize] * (1.0 - frac) + values[h.ceil() as usize] * frac
        };
        Some(MetricDistribution {
            count: values.len() as u32,
            min: values[0],
            q25: quantile(0.25),
            median: quantile(0.5),
            q75: quantile(0.75),
            max: values[last],
        })
    };
    SweepAggregateStats {
        sharpe: metric(|row| row.sharpe),
        cagr: metric(|row| row.cagr),
        max_drawdown: metric(|row| row.max_drawdown),
        total_return: metric(|row| row.total_return),
    }
}

fn heatmap(kind: &SweepKind, rows: &[SweepComboRow]) -> Option<SweepHeatmap> {
    let SweepKind::Grid { axes } = kind else {
        return None;
    };
    let [x, y] = axes.as_slice() else {
        return None;
    };
    let matrix = || vec![vec![None; x.values.len()]; y.values.len()];
    let mut heatmap = SweepHeatmap {
        x_pointer: x.pointer.clone(),
        y_pointer: y.pointer.clone(),
        x_values: x.values.clone(),
        y_values: y.values.clone(),
        sharpe: matrix(),
        cagr: matrix(),
        total_return: matrix(),
    };
    for row in rows
        .iter()
        .filter(|row| row.status == SweepRowStatus::Completed)
    {
        let index = row.combo_index as usize;
        let (y, x) = (index / x.values.len(), index % x.values.len());
        heatmap.sharpe[y][x] = row.sharpe;
        heatmap.cagr[y][x] = row.cagr;
        heatmap.total_return[y][x] = row.total_return;
    }
    Some(heatmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_at_utc_midnight_excludes_the_next_bucket() {
        let mut panel = MarketPanel::from_prices(
            vec!["2024-01-01".into(), "2024-01-02".into()],
            vec!["CRYPTO:A".into()],
            vec![1.0; 2],
            vec![1.0; 2],
            vec![0.0; 2],
            vec![true; 2],
        );
        panel.market = "CRYPTO".into();
        panel.bar_ends[0] = panel.bars[1];
        let parent_end = panel.bar_ends[1];
        for timeframe in [Timeframe::D1, Timeframe::W1] {
            panel.timeframe = timeframe;
            assert_eq!(fold_end(&panel, 0, parent_end).unwrap(), "2024-01-01");
        }
        panel.timeframe = Timeframe::H4;
        assert_eq!(
            fold_end(&panel, 0, parent_end).unwrap(),
            "2024-01-01T23:59:59.999Z"
        );
        let exact = bar_window_bound("2024-01-01T22:01:00.000Z", true).unwrap();
        assert_eq!(
            fold_end(&panel, 0, exact).unwrap(),
            "2024-01-01T22:01:00.000Z"
        );
    }

    #[test]
    fn concurrency_is_bounded_by_cpu_and_memory() {
        assert_eq!(choose_concurrency(None, 12, 128, 128), 1);
        assert_eq!(choose_concurrency(Some(100), 12, 128, 400), 3);
        assert_eq!(choose_concurrency(None, 12, usize::MAX, usize::MAX), 1);
        assert_eq!(choose_concurrency(None, 2, usize::MAX, 10), 1);
        assert_eq!(choose_concurrency(Some(0), 0, 0, 0), 1);
        assert_eq!(choose_concurrency(None, 12, usize::MAX, usize::MAX - 1), 1);
    }
}
