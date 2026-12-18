use super::{ApiError, EngineState, blocking, err_resp, registry_warning_headers};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use qb_data::dataset::register_from_ipc_with_warnings;
use qb_schema::DatasetInfo;
use serde::Deserialize;
use std::sync::Arc;

pub(super) fn router() -> Router<Arc<EngineState>> {
    Router::new()
        .route(
            "/api/v1/datasets",
            get(list).post(register).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/v1/datasets/{id}", get(get_one))
}

async fn list(State(state): State<Arc<EngineState>>) -> Result<Json<Vec<DatasetInfo>>, ApiError> {
    Ok(Json(
        blocking(&state, |state| state.data.list_datasets()).await?,
    ))
}

async fn get_one(
    State(state): State<Arc<EngineState>>,
    Path(id): Path<String>,
) -> Result<Json<DatasetInfo>, ApiError> {
    let lookup = id.clone();
    blocking(&state, move |state| state.data.get_dataset(&lookup))
        .await?
        .map(Json)
        .ok_or_else(|| {
            err_resp(
                StatusCode::NOT_FOUND,
                format!("dataset '{id}' is not registered"),
            )
        })
}

#[derive(Deserialize)]
struct Registration {
    id: String,
    source: String,
    name: Option<String>,
}

async fn register(
    State(state): State<Arc<EngineState>>,
    Query(query): Query<Registration>,
    body: Bytes,
) -> Result<(StatusCode, HeaderMap, Json<DatasetInfo>), ApiError> {
    let (info, warnings) = blocking(&state, move |state| {
        register_from_ipc_with_warnings(
            &state.data,
            &query.id,
            query.name,
            query.source,
            body.as_ref(),
        )
    })
    .await?;
    Ok((StatusCode::CREATED, registry_warning_headers(&warnings), Json(info)))
}
