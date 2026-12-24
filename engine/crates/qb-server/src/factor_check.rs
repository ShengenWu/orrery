use crate::{ApiError, EngineState, blocking, err_resp};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use qb_dsl::DslError;
use qb_schema::{FactorScope, FactorSource, FactorSpec, Timeframe};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub(crate) fn router() -> Router<Arc<EngineState>> {
    Router::new().route("/api/v1/factors/validate", post(validate))
}

#[derive(Deserialize)]
struct ValidateRequest {
    expression: String,
    source_id: Option<String>,
}

#[derive(Serialize)]
struct Valid {
    ok: bool,
    requires: Vec<String>,
    fields: Vec<String>,
    scope: FactorScope,
    cross_sectional: bool,
    extra_symbols: Vec<String>,
    coarse_refs: Vec<CoarseReference>,
    literal_count: u32,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct Invalid {
    ok: bool,
    error: Diagnostic,
}

#[derive(Serialize)]
struct CoarseReference {
    timeframe: Timeframe,
    fields: Vec<String>,
    requires: Vec<String>,
    extra_symbols: Vec<String>,
}

#[derive(Serialize)]
struct Diagnostic {
    kind: &'static str,
    message: String,
    position: Option<usize>,
}

fn diagnostic(kind: &'static str, message: String, position: Option<usize>) -> Response {
    Json(Invalid {
        ok: false,
        error: Diagnostic {
            kind,
            message,
            position,
        },
    })
    .into_response()
}

async fn validate(
    State(state): State<Arc<EngineState>>,
    request: Result<Json<ValidateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = request.map_err(|error| invalid_request(error.body_text()))?;
    if request.expression.len() > 64 * 1024 || request.expression.trim().is_empty() {
        return Err(invalid_request(
            "expression must contain text and be at most 64 KiB",
        ));
    }
    if let Some(source) = &request.source_id {
        state
            .data
            .registry()
            .source(source)
            .map_err(|e| err_resp(StatusCode::NOT_FOUND, e))?;
    }
    blocking(&state, move |state| validate_expression(state, request)).await
}

fn invalid_request(message: impl ToString) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error_code":"invalid_request","error":message.to_string()})),
    )
}

fn validate_expression(state: &EngineState, request: ValidateRequest) -> anyhow::Result<Response> {
    let analysis = match qb_dsl::analyze(&request.expression) {
        Ok(analysis) => analysis,
        Err(error) => {
            let kind = match &error {
                DslError::Lex { .. } => "lex",
                DslError::LookaheadForbidden(_) => "lookahead",
                DslError::UnknownSymbol(_) => "unknown_symbol",
                DslError::UnknownFieldName(_) => "unknown_field",
                DslError::StateInPanelOperator | DslError::StateRequired => "uses_state",
                DslError::Parse(_)
                | DslError::InvalidArgs { .. }
                | DslError::Arity { .. }
                | DslError::WindowArgumentType { .. } => "parse",
            };
            let position = match &error {
                DslError::Lex { pos, .. } => Some(*pos),
                _ => None,
            };
            return Ok(diagnostic(kind, error.to_string(), position));
        }
    };
    if analysis.uses_state {
        return Ok(diagnostic(
            "uses_state",
            "因子不能使用状态变量".into(),
            None,
        ));
    }
    // Derive the same metadata as registration, on an in-memory spec.
    let mut spec = FactorSpec {
        id: "validation".into(),
        name: "Validation".into(),
        version: String::new(),
        category: String::new(),
        source: FactorSource::Dsl {
            expression: request.expression,
        },
        tags: Vec::new(),
        description: String::new(),
        created_by: String::new(),
        requires: Vec::new(),
        scope: None,
        coverage: None,
        parent_factor_id: None,
    };
    qb_factor::enrich_factor(&mut spec, &state.workspace_root)?;
    if let Some(source) = request.source_id.filter(|_| !spec.requires.is_empty()) {
        let description = state.data.describe(&source)?;
        let missing: Vec<_> = spec
            .requires
            .iter()
            .filter(|field| {
                !description.fields.contains(field)
                    && !description.categorical_fields.contains(field)
            })
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Ok(diagnostic(
                "missing_field",
                format!("source '{source}' does not provide: {}", missing.join(", ")),
                None,
            ));
        }
    }
    Ok(Json(Valid {
        ok: true,
        requires: spec.requires,
        fields: analysis.fields,
        scope: spec.scope.expect("DSL enrichment sets the factor scope"),
        cross_sectional: analysis.cross_sectional,
        extra_symbols: analysis.extra_symbols,
        coarse_refs: analysis
            .coarse_refs
            .into_iter()
            .map(|reference| CoarseReference {
                timeframe: reference.timeframe,
                fields: reference.fields,
                requires: reference.requires,
                extra_symbols: reference.extra_symbols,
            })
            .collect(),
        literal_count: analysis.literal_count,
        warnings: Vec::new(),
    })
    .into_response())
}
