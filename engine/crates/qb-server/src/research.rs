use super::{ApiError, EngineState, blocking, err_resp};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{HeaderMap, StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use qb_data::sources::FactorPanel;
use qb_schema::{
    Actor, CreateFindingRequest, CreateHypothesisRequest, FactorSource, FactorSpec,
    HypothesisStatus, OosGrantRequest, Timeframe, sha256_hex,
};
use qb_store::Store;
use serde::Deserialize;
use std::{fs, io::Write, path::PathBuf, sync::Arc};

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
    st: &EngineState,
    source: &str,
    target: Timeframe,
    fields: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let desc = st.data.describe(source)?;
    match desc.frequency.as_str() {
        "4h" | "1d" => {
            let native = desc
                .frequency
                .parse::<Timeframe>()
                .map_err(anyhow::Error::msg)?;
            ensure!(
                native <= target,
                "requested timeframe {target} is finer than source '{source}' frequency {native}"
            );
        }
        "1m" | "5m" | "1h" => {}
        frequency => bail!("unsupported source frequency '{frequency}'"),
    }
    for field in fields {
        ensure!(
            qb_data::panel::is_bar_field(field)
                || desc.fields.contains(field)
                || desc.categorical_fields.contains(field),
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

struct ArtifactSnapshot(PathBuf);

impl Drop for ArtifactSnapshot {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            tracing::warn!(%error, path = %self.0.display(), "cannot remove factor evaluation snapshot");
        }
    }
}

pub(super) fn compute_artifact_eval(
    st: &EngineState,
    panel: &FactorPanel,
    mut factor: FactorSpec,
) -> Result<(Arc<Vec<f64>>, String)> {
    let FactorSource::Artifact { path, .. } = &mut factor.source else {
        bail!("expected an artifact factor");
    };
    // The loader resolves relative paths from the workspace and uses the
    // extension and file magic to select its parser. Hash the bytes it will read.
    let original = st.workspace_root.join(path.as_str());
    let bytes =
        fs::read(&original).with_context(|| format!("read artifact {}", original.display()))?;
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
    let snapshot = ArtifactSnapshot(file);
    output.write_all(&bytes)?;
    drop(output);
    *path = snapshot
        .0
        .to_str()
        .context("artifact snapshot path is not UTF-8")?
        .to_owned();
    let matrix = qb_factor::compute_factor(panel, &factor, &st.workspace_root)
        .with_context(|| format!("evaluate artifact {}", original.display()))?;
    Ok((Arc::new(matrix), sha256_hex(&bytes)))
}
