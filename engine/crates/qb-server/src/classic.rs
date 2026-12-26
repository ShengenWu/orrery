use std::sync::Arc;

use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use qb_factor::classic::{Entry, Status, entries, find};
use qb_schema::{FactorEvalRequest, FactorSpec};
use serde::Deserialize;

use super::{ApiError, EngineState, RequestActor, blocking, err_resp, evaluate_factor_handler};

const UNKNOWN: &str = "unknown classic factor";

pub(crate) fn router() -> Router<Arc<EngineState>> {
    Router::new()
        .route("/api/v1/classic-factors", get(list))
        .route("/api/v1/classic-factors/{library}/{id}", get(detail))
        .route(
            "/api/v1/classic-factors/{library}/{id}/try",
            post(try_factor),
        )
        .route("/api/v1/classic-factors/{library}/{id}/adopt", post(adopt))
}

#[derive(Deserialize)]
struct ListQuery {
    library: Option<String>,
    source_id: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct DetailQuery {
    source_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptRequest {}

fn lookup(library: &str, id: &str) -> Result<&'static Entry, ApiError> {
    find(library, id).ok_or_else(|| err_resp(StatusCode::NOT_FOUND, UNKNOWN))
}

pub(super) fn check_source(
    data: &qb_data::DataManager,
    source: &str,
    factor: &FactorSpec,
) -> Result<()> {
    if qb_factor::classic::for_factor_id(&factor.id).is_some_and(|entry| entry.matches(factor))
        && factor.requires.iter().any(|field| field == "vwap")
    {
        ensure!(
            data.source_frequency(source)? == "1d",
            "classic factor {} is unsupported for source {}: native daily vwap is required",
            factor.id,
            source
        );
    }
    Ok(())
}

fn availability(state: &EngineState, source: &str, entries: &mut [Entry]) -> Result<()> {
    let desc = state.data.describe(source)?;
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.status == Status::Supported)
    {
        let mut missing = Vec::new();
        for field in &entry.fields {
            let available = match field.as_str() {
                "vwap" => desc.fields.contains(field) && desc.frequency == "1d",
                "sector" | "industry" | "subindustry" => {
                    state.data.is_known_categorical_field(source, field)?
                }
                _ => desc.fields.contains(field),
            };
            if !available {
                missing.push(field.as_str());
            }
        }
        if !missing.is_empty() {
            entry.status = Status::Unsupported;
            entry.reason = Some(format!(
                "source '{source}' does not provide the required daily fields: {}",
                missing.join(", ")
            ));
        }
    }
    Ok(())
}

async fn list(
    State(state): State<Arc<EngineState>>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<Entry>>, ApiError> {
    let mut filtered: Vec<_> = entries()
        .iter()
        .filter(|entry| {
            query
                .library
                .as_ref()
                .is_none_or(|lib| lib == &entry.library)
        })
        .skip(query.offset.unwrap_or_default())
        .take(query.limit.unwrap_or(usize::MAX))
        .cloned()
        .collect();
    if let Some(source) = query.source_id {
        filtered = blocking(&state, move |st| {
            availability(st, &source, &mut filtered)?;
            Ok(filtered)
        })
        .await?;
    }
    Ok(Json(filtered))
}

async fn detail(
    State(state): State<Arc<EngineState>>,
    Path((library, id)): Path<(String, String)>,
    Query(query): Query<DetailQuery>,
) -> Result<Json<Entry>, ApiError> {
    let mut entry = lookup(&library, &id)?.clone();
    if let Some(source) = query.source_id {
        entry = blocking(&state, move |st| {
            availability(st, &source, std::slice::from_mut(&mut entry))?;
            Ok(entry)
        })
        .await?;
    }
    Ok(Json(entry))
}

fn supported(entry: &Entry) -> Result<(), ApiError> {
    if entry.status == Status::Unsupported {
        let (status, Json(mut body)) = err_resp(
            StatusCode::BAD_REQUEST,
            entry.reason.as_deref().unwrap_or_default(),
        );
        body["error_code"] = "classic_factor_unsupported".into();
        return Err((status, Json(body)));
    }
    Ok(())
}

async fn try_factor(
    State(state): State<Arc<EngineState>>,
    Path((library, id)): Path<(String, String)>,
    actor: RequestActor,
    body: Option<Json<FactorEvalRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let entry = lookup(&library, &id)?;
    supported(entry)?;
    let id = blocking(&state, move |st| Ok(definition(st, entry)?.id)).await?;
    evaluate_factor_handler(State(state), Path(id), actor, body).await
}

pub(super) fn definition(state: &EngineState, entry: &Entry) -> Result<FactorSpec> {
    let catalog = entry.factor(&state.workspace_root)?;
    if let Some(existing) = state.store.get_factor(&catalog.id)? {
        ensure!(
            serde_json::to_value(&existing)? == serde_json::to_value(&catalog)?,
            "classic factor '{}' conflicts with an existing workspace factor",
            catalog.id,
        );
    }
    Ok(catalog)
}

async fn adopt(
    State(state): State<Arc<EngineState>>,
    Path((library, id)): Path<(String, String)>,
    _body: Option<Json<AdoptRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let entry = lookup(&library, &id)?;
    supported(entry)?;
    let factor = blocking(&state, move |st| {
        let catalog = definition(st, entry)?;
        st.persist_factor(catalog)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(factor)))
}
