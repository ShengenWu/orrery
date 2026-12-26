#[path = "dsr.rs"]
mod dsr;

use super::{ApiError, EngineState, blocking, err_resp, evidence};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{HeaderMap, StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use qb_data::{
    DataManager, Registry,
    panel::{bar_window_bound, bar_window_bounds},
    sources::FactorPanel,
};
use qb_schema::{
    Actor, BacktestRunSummary, CreateFindingRequest, CreateHypothesisRequest, DsrReport,
    DsrSegment, FactorSource, FactorSpec, HypothesisStatus, OosGrantRequest, ReplayRequest, Timeframe,
    bars_per_year, sha256_hex,
};
use qb_store::Store;
use serde::Deserialize;
use std::{collections::HashMap, fs, io::Write, path::PathBuf, sync::Arc};

pub(super) fn router() -> Router<Arc<EngineState>> {
    Router::new()
        .route(
            "/api/v1/hypotheses",
            get(list_hypotheses).post(create_hypothesis),
        )
        .route("/api/v1/hypotheses/{id}", get(get_hypothesis))
        .route("/api/v1/hypotheses/{id}/archive", post(archive_hypothesis))
        .route("/api/v1/hypotheses/{id}/findings", post(create_finding))
        .route("/api/v1/hypotheses/{id}/oos-grants", post(grant_oos))
        .route("/api/v1/factor-evals", get(list_factor_evals))
        .route("/api/v1/trials", get(get_trial_counts))
        .route("/api/v1/runs/{id}/dsr", get(get_run_dsr))
        .route("/api/v1/runs/{id}/evidence", get(get_run_evidence))
        .route("/api/v1/runs/{id}/replay", post(replay_run))
        .merge(super::sweep::router())
}

fn actor(headers: &HeaderMap) -> Result<Actor, ApiError> {
    let mut values = headers.get_all("x-qb-actor").iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(Actor::Human),
        (Some(value), None) if value == "agent" => Ok(Actor::Agent),
        _ => Err(err_resp(
            StatusCode::BAD_REQUEST,
            "invalid X-QB-Actor header; expected agent",
        )),
    }
}

pub(super) fn check_trial(
    store: &Store,
    actor: Actor,
    id: Option<&str>,
    has_oos: bool,
) -> Result<()> {
    if actor == Actor::Agent && id.is_none_or(|id| id.trim().is_empty()) {
        bail!("agent 请求需要 hypothesis_id，请先创建假设");
    }
    if let Some(id) = id {
        store.check_hypothesis(id, actor == Actor::Agent && has_oos)?;
    }
    Ok(())
}

pub(super) fn check_oos_source<'a>(
    data: &DataManager,
    source: &str,
    target: Timeframe,
    panel_fields: impl Iterator<Item = &'a String>,
    intraday_fields: &'a std::collections::BTreeSet<String>,
    datasets: &qb_data::dataset::PinnedDatasets,
) -> Result<()> {
    let panel_fields: Vec<_> = panel_fields.collect();
    let events = data.resolve_event_fields(source, panel_fields.iter().copied().filter(|field| !datasets.contains_field(field)))?;
    check_oos_source_with_events(data, source, target, panel_fields.into_iter(), intraday_fields, datasets, &events)
}

pub(super) fn check_oos_source_with_events<'a>(
    data: &DataManager,
    source: &str,
    target: Timeframe,
    panel_fields: impl Iterator<Item = &'a String>,
    intraday_fields: &'a std::collections::BTreeSet<String>,
    datasets: &qb_data::dataset::PinnedDatasets,
    events: &qb_data::sources::ResolvedEvents,
) -> Result<()> {
    data.require_bars_source(source)?;
    data.require_active_event_sources(events)?;
    let desc = data.describe(source)?;
    match desc.frequency.as_str() {
        "4h" | "1d" | "1w" => {
            let native = desc
                .frequency
                .parse::<Timeframe>()
                .map_err(anyhow::Error::msg)?;
            ensure!(
                native <= target,
                "requested timeframe {target} is finer than source '{source}' frequency {native}"
            );
        }
        "1m" | "5m" | "15m" | "1h" => {}
        frequency => bail!("unsupported source frequency '{frequency}'"),
    }
    let fields = panel_fields.map(|field| (field, true))
        .chain(intraday_fields.iter().map(|field| (field, false)));
    for (field, panel_field) in fields {
        ensure!(
            qb_data::panel::is_bar_field(field)
                || desc.fields.contains(field)
                || desc.categorical_fields.contains(field)
                || (panel_field && (datasets.contains_field(field) || events.contains_field(field))),
            "source '{source}' has no field {field}",
        );
    }
    Ok(())
}

pub(super) struct RequestActor(pub(super) Actor);

impl<S: Sync> FromRequestParts<S> for RequestActor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        actor(&parts.headers).map(Self)
    }
}

#[derive(Deserialize)]
struct HypothesisQuery {
    status: Option<HypothesisStatus>,
    family: Option<String>,
}

async fn list_hypotheses(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
    Query(query): Query<HypothesisQuery>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(
        blocking(&st, move |st| {
            st.store
                .list_hypotheses(query.status, query.family.as_deref())
        })
        .await?,
    ))
}

async fn create_hypothesis(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    Json(req): Json<CreateHypothesisRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let hypothesis = blocking(&st, move |st| st.store.create_hypothesis(req, actor)).await?;
    Ok((StatusCode::CREATED, Json(hypothesis)))
}

async fn get_hypothesis(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(
        blocking(&st, move |st| st.store.hypothesis_detail(&id)).await?,
    ))
}

async fn archive_hypothesis(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(
        blocking(&st, move |st| st.store.archive_hypothesis(&id)).await?,
    ))
}

async fn create_finding(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    Path(id): Path<String>,
    Json(req): Json<CreateFindingRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let finding = blocking(&st, move |st| st.store.create_finding(&id, req, actor)).await?;
    Ok((StatusCode::CREATED, Json(finding)))
}

async fn grant_oos(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    Path(id): Path<String>,
    body: Result<Json<OosGrantRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, Response> {
    if actor == Actor::Agent {
        return Err(err_resp(StatusCode::FORBIDDEN, "样本外额度需要人工批准").into_response());
    }
    let Json(req) = body.map_err(IntoResponse::into_response)?;
    let grant = blocking(&st, move |st| st.store.grant_oos_budget(&id, req))
        .await
        .map_err(IntoResponse::into_response)?;
    Ok((StatusCode::CREATED, Json(grant)))
}

#[derive(Deserialize)]
struct EvalQuery {
    hypothesis_id: Option<String>,
    factor_id: Option<String>,
}

async fn list_factor_evals(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
    Query(query): Query<EvalQuery>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(
        blocking(&st, move |st| {
            st.store
                .list_factor_evals(query.hypothesis_id.as_deref(), query.factor_id.as_deref())
        })
        .await?,
    ))
}

async fn get_trial_counts(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, |st| st.store.trial_counts()).await?))
}

#[derive(Deserialize)]
struct DsrQuery {
    #[serde(default)]
    segment: DsrSegment,
}

async fn get_run_dsr(
    State(st): State<Arc<EngineState>>,
    Path(run_id): Path<String>,
    _actor: RequestActor,
    Query(query): Query<DsrQuery>,
) -> Result<Json<DsrReport>, ApiError> {
    blocking(&st, move |st| Ok(run_dsr(st, &run_id, query.segment)))
        .await?
        .map_err(|error| {
            let status = if error.is::<qb_store::InvalidRunEvidence>() || error.is::<evidence::EvidenceNotFound>() {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            super::typed_err_resp(status, &error, &error)
        })?
        .map(Json)
        .ok_or_else(|| err_resp(StatusCode::NOT_FOUND, "run not found"))
}

fn run_dsr(st: &EngineState, run_id: &str, segment: DsrSegment) -> Result<Option<DsrReport>> {
    let Some(run) = st.store.get_run(run_id)? else {
        return Ok(None);
    };
    let registry = st.data.registry();
    let (bars, stats) = run_stats(&st.store, &registry, &run, segment)?;
    let (global_trials, family) = st.store.dsr_trial_scope(run.hypothesis_id.as_deref())?;
    let mut family_sharpes = Vec::new();
    if let Some(family) = &family {
        for id in &family.run_ids {
            let peer_stats = if id == run_id {
                stats.as_ref().ok().map(|s| s.bar_sharpe)
            } else {
                let peer = st
                    .store
                    .get_run(id)?
                    .with_context(|| format!("family run '{id}' is missing"))?;
                let (_, peer_stats) = run_stats(&st.store, &registry, &peer, segment)?;
                peer_stats.ok().map(|s| s.bar_sharpe)
            };
            family_sharpes.extend(peer_stats);
        }
    }
    let (variance, variance_source) = dsr::sharpe_variance(&family_sharpes, bars);
    let stats = stats.as_ref().map_err(|&reason| reason);
    let family_trials = family.as_ref().map_or(1, |family| family.trials);
    let mut family_dsr = dsr::estimate(stats, family_trials, variance);
    let global_dsr = dsr::estimate(stats, global_trials, variance);
    if family.is_none() {
        let note = "run 未关联假设，家族 DSR 退化为 PSR";
        family_dsr.reason = Some(match family_dsr.reason {
            Some(reason) => format!("{reason}；{note}"),
            None => note.into(),
        });
    }
    let factors = if run.evidence_sha256.is_some() {
        evidence::frozen_signal_factors(&st.store, run_id)?
    } else {
        run.spec.signals.iter().map(|signal| st.store.get_factor(&signal.factor_id))
            .collect::<Result<Vec<_>>>()?.into_iter().flatten().collect()
    };
    let factor_literals: HashMap<_, _> = factors.into_iter().filter_map(|factor| {
        let FactorSource::Dsl { expression } = factor.source else { return None; };
        qb_dsl::analyze(&expression).ok().map(|analysis| (factor.id, analysis.literal_count))
    }).collect();
    Ok(Some(DsrReport {
        run_id: run.run_id,
        segment,
        hypothesis_id: run.hypothesis_id,
        family: family.map(|family| family.name),
        bars,
        bar_sharpe: stats.ok().map(|s| s.bar_sharpe),
        skewness: stats.ok().map(|s| s.skewness),
        kurtosis: stats.ok().map(|s| s.kurtosis),
        sharpe_variance: variance,
        variance_source,
        effective_dsr: dsr::effective_dsr(&family_dsr, &global_dsr),
        param_count: dsr::count_strategy_params(&run.spec, &factor_literals),
        reason: global_dsr.reason.clone(),
        family_dsr,
        global_dsr,
    }))
}

fn run_stats(
    store: &Store,
    registry: &Registry,
    run: &BacktestRunSummary,
    segment: DsrSegment,
) -> Result<(usize, Result<dsr::ReturnStats, &'static str>)> {
    let curve = store.get_equity_curve(&run.run_id)?;
    let window = match segment {
        DsrSegment::Full => None,
        DsrSegment::InSample => Some(&run.window.in_sample),
        DsrSegment::OutOfSample => Some(&run.window.out_of_sample),
    };
    let mut equities = Vec::with_capacity(curve.len());
    match window {
        None => equities.extend(curve.into_iter().map(|point| point.equity)),
        Some([start, end]) if !start.is_empty() && !end.is_empty() => {
            let bounds = bar_window_bounds(start, end)?;
            let mut anchor = None;
            for point in curve {
                let time = bar_window_bound(&point.date, false)?;
                if time < bounds.start {
                    anchor = Some(point.equity);
                } else if bounds.contains(&time) {
                    // Consume the prior NAV once, only for a nonempty window.
                    equities.extend(anchor.take());
                    equities.push(point.equity);
                }
            }
        }
        Some(_) => {}
    }
    let returns: Vec<_> = equities
        .windows(2)
        .map(|pair| if pair[0] > 0.0 { pair[1] / pair[0] - 1.0 } else { 0.0 })
        .collect();
    let stats = dsr::return_stats(
        &returns,
        run_annualizer(registry, run),
        run.execution.cash_rate_annual,
    );
    Ok((returns.len(), stats))
}

fn run_annualizer(registry: &Registry, run: &BacktestRunSummary) -> f64 {
    let source = registry.sources.get(&run.source_id);
    let market = run.benchmark.split_once(':').map(|(market, _)| market);
    if run.origin.is_some() {
        // run_from_equity uses a daily benchmark-market annualizer for imports.
        return bars_per_year(market.unwrap_or("US"), Timeframe::D1);
    }
    let timeframe = run.timeframe.unwrap_or_default();
    let market = market
        .or_else(|| source.map(|source| source.market.as_str()))
        .unwrap_or("US");
    source
        .and_then(|source| source.bars_per_year.get(&timeframe).copied())
        .unwrap_or_else(|| bars_per_year(market, timeframe))
}

async fn get_run_evidence(
    State(st): State<Arc<EngineState>>,
    _actor: RequestActor,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(blocking(&st, move |st| evidence::verified_evidence(&st.store, &id)).await?))
}

async fn replay_run(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    Path(id): Path<String>,
    Json(req): Json<ReplayRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let result = blocking(&st, move |st| evidence::replay(st, &id, req, actor)).await?;
    Ok((StatusCode::CREATED, Json(result)))
}

pub(super) struct ArtifactFile {
    file: PathBuf,
    original: PathBuf,
    pub(super) sha256: String,
}

impl Drop for ArtifactFile {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.file) {
            tracing::warn!(%error, path = %self.file.display(), "cannot remove factor snapshot");
        }
    }
}

impl ArtifactFile {
    pub(super) fn read(st: &EngineState, path: &str) -> Result<Self> {
        // Keep the extension for format selection. The digest covers the exact file
        // contents from which the factor matrix is computed.
        let original = st.workspace_root.join(path);
        let bytes = fs::read(&original).with_context(|| format!("read artifact {}", original.display()))?;
        let mut file = std::env::temp_dir().join(format!("qb-artifact-{}", uuid::Uuid::new_v4()));
        if let Some(extension) = original.extension() {
            file.set_extension(extension);
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options.open(&file)?;
        let snapshot = Self { file, original, sha256: sha256_hex(&bytes) };
        output.write_all(&bytes)?;
        Ok(snapshot)
    }

    pub(super) fn compute(
        &self, st: &EngineState, panel: &FactorPanel, mut factor: FactorSpec,
    ) -> Result<Arc<Vec<f64>>> {
        let FactorSource::Artifact { path, .. } = &mut factor.source else {
            bail!("expected an artifact factor");
        };
        *path = self.file.to_str().context("artifact snapshot path is not UTF-8")?.to_owned();
        let matrix = qb_factor::compute_factor(panel, &factor, &st.workspace_root)
            .with_context(|| format!("evaluate artifact {}", self.original.display()))?;
        Ok(Arc::new(matrix))
    }
}

pub(super) fn compute_artifact_eval(
    st: &EngineState,
    panel: &FactorPanel,
    factor: FactorSpec,
) -> Result<(Arc<Vec<f64>>, String)> {
    let FactorSource::Artifact { path, .. } = &factor.source else {
        bail!("expected an artifact factor");
    };
    let artifact = ArtifactFile::read(st, path)?;
    let matrix = artifact.compute(st, panel, factor)?;
    Ok((matrix, artifact.sha256.clone()))
}
