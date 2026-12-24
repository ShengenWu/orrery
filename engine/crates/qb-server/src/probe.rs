use crate::{ApiError, EngineState, research::RequestActor};
use axum::{
    Json, Router,
    extract::{FromRequest, Path as AxPath, Request, State},
    http::StatusCode,
    routing::post,
};
use qb_adapter_standard::{SourceProbe, probe};
use qb_schema::Actor;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
static PROBE_SLOTS: Semaphore = Semaphore::const_new(4);

pub(crate) fn router() -> Router<Arc<EngineState>> {
    // Axum selects the literal path before the parameterized source route.
    // Preserve the existing methods for a source whose ID is "probe".
    Router::new().route(
        "/api/v1/sources/probe",
        post(probe_source)
            .get(|state: State<Arc<EngineState>>| crate::get_source(state, AxPath("probe".into())))
            .delete(|state: State<Arc<EngineState>>| {
                crate::remove_source(state, AxPath("probe".into()))
            }),
    )
}

#[derive(Deserialize)]
struct ProbeRequest {
    path: String,
    #[serde(default = "default_sample_rows")]
    sample_rows: usize,
}

fn default_sample_rows() -> usize {
    20
}

async fn probe_source(
    RequestActor(actor): RequestActor,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    if actor == Actor::Agent {
        return Err(probe_error(
            StatusCode::FORBIDDEN,
            "probe_requires_human",
            "Source probing requires a human",
        ));
    }

    let deadline = Instant::now() + PROBE_TIMEOUT;
    tokio::time::timeout_at(deadline.into(), async {
        let Json(request) = Json::<ProbeRequest>::from_request(request, &())
            .await
            .map_err(|_| {
                probe_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_probe_request",
                    "Invalid probe request",
                )
            })?;
        let filename = Path::new(&request.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let permit = PROBE_SLOTS
            .acquire()
            .await
            .expect("probe slots are never closed");
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            probe(Path::new(&request.path), request.sample_rows, deadline).map(probe_response)
        })
        .await
        .map_err(|_| probe_error(StatusCode::BAD_REQUEST, "unreadable_file", &filename))?;
        result
            .map(Json)
            .map_err(|error| probe_error(StatusCode::BAD_REQUEST, error.code, &error.filename))
    })
    .await
    .map_err(|_| {
        probe_error(
            StatusCode::BAD_REQUEST,
            "probe_timeout",
            "Source probe timed out",
        )
    })?
}

fn probe_error(status: StatusCode, code: &str, message: &str) -> ApiError {
    (
        status,
        Json(json!({"error_code": code, "message": message, "error": message})),
    )
}

fn probe_response(probe: SourceProbe) -> Value {
    let names: Vec<_> = probe.columns.iter().map(|column| &column.name).collect();
    let columns: Vec<_> = probe
        .columns
        .iter()
        .map(|column| {
            json!({
                "name": column.name,
                "type": column.kind,
                "arrow_type": column.arrow_type,
                "null_ratio": column.null_ratio,
                "role_guess": column.role_guess,
                "reason": column.reason,
            })
        })
        .collect();
    json!({
        "path": probe.path.to_string_lossy(),
        "kind": probe.kind,
        "format": probe.format,
        "file_count": probe.file_count,
        "total_bytes": probe.total_bytes,
        "inspected_files": probe.inspected_files,
        "layout_guess": probe.layout_guess,
        "columns": columns,
        "standard_ready": probe.standard_ready,
        "missing_required": probe.missing_required,
        "suggested_mapping": probe.suggested_mapping,
        "time": probe.time.map_or_else(
            || json!({"column": null, "min": null, "max": null, "frequency_guess": null}),
            |time| json!({
                "column": time.column,
                "min": time.min,
                "max": time.max,
                "frequency_guess": time.frequency_guess,
            }),
        ),
        "symbols": probe.symbols.map_or_else(
            || json!({"column": null, "distinct_in_sample": 0, "examples": []}),
            |symbols| json!({
                "column": symbols.column,
                "distinct_in_sample": symbols.distinct_in_sample,
                "examples": symbols.examples,
            }),
        ),
        "sample": {"columns": names, "rows": probe.sample},
        "warnings": probe.warnings,
    })
}
