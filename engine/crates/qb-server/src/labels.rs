use super::{ApiError, EngineState, blocking, err_resp, research::RequestActor};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, patch},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) fn router() -> Router<Arc<EngineState>> {
    Router::new()
        .route("/api/v1/labels", get(list_labels))
        .route("/api/v1/labels/{kind}/{id}", patch(patch_label))
}

#[derive(Deserialize)]
struct LabelQuery {
    kind: Option<String>,
    tag: Option<String>,
    #[serde(default)]
    include_archived: bool,
}

async fn list_labels(
    State(st): State<Arc<EngineState>>,
    Query(query): Query<LabelQuery>,
) -> Result<Json<Value>, ApiError> {
    let kind = query
        .kind
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|error| err_resp(StatusCode::BAD_REQUEST, error))?;
    let labels = blocking(&st, move |st| {
        st.store
            .list_labels(kind, query.tag.as_deref(), query.include_archived)
    })
    .await?;
    Ok(Json(json!({ "labels": labels })))
}

#[derive(Deserialize)]
struct LabelPatch {
    tags: Option<Value>,
    archived: Option<bool>,
}

fn invalid_tags(message: &str) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": message, "error_code": "invalid_tags" })),
    )
}

async fn patch_label(
    State(st): State<Arc<EngineState>>,
    RequestActor(actor): RequestActor,
    Path((kind, id)): Path<(String, String)>,
    payload: Result<Json<LabelPatch>, JsonRejection>,
) -> Result<Json<impl serde::Serialize>, ApiError> {
    let kind = kind
        .parse()
        .map_err(|error| err_resp(StatusCode::BAD_REQUEST, error))?;
    let Json(payload) = payload.map_err(|error| err_resp(StatusCode::BAD_REQUEST, error))?;
    let tags = payload
        .tags
        .map(|value| {
            let tags = serde_json::from_value::<Vec<String>>(value)
                .map_err(|_| invalid_tags("tags must be an array of strings"))?;
            tags.try_into().map_err(invalid_tags)
        })
        .transpose()?;
    if tags.is_none() && payload.archived.is_none() {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            "provide tags or archived",
        ));
    }
    let label = blocking(&st, move |st| {
        st.store
            .patch_label(kind, &id, tags, payload.archived, actor)
    })
    .await?
    .ok_or_else(|| err_resp(StatusCode::NOT_FOUND, "label target not found"))?;
    Ok(Json(label))
}
