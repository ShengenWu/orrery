use crate::{operation_error, preview_superseded};
use axum::http::StatusCode;
use qb_data::{Registry, Timeframe, panel::bar_window_bounds, sources::PanelLoadError};
use qb_dsl::DslError;
use serde_json::{Value, json};

fn assert_response(
    error: anyhow::Error,
    status: StatusCode,
    code: &str,
    params: Value,
    legacy: Option<&str>,
) {
    let (actual_status, body) = operation_error(error);
    assert_eq!(actual_status, status, "{code}");
    assert_eq!(body["error_code"], code);
    assert_eq!(body["params"], params);
    if let Some(legacy) = legacy {
        assert_eq!(body["error"], legacy);
    }
}

#[test]
fn errors_keep_legacy_text_status_and_structured_string_params() {
    let bad = StatusCode::BAD_REQUEST;
    let conflict = StatusCode::CONFLICT;
    let registry = Registry::default();
    assert_response(
        registry.source("daily").unwrap_err(),
        bad,
        "source_not_registered",
        json!({"source_id": "daily"}),
        Some("data source 'daily' is not registered (registered: none)"),
    );
    assert_response(
        registry.universe("core").unwrap_err(),
        bad,
        "universe_not_registered",
        json!({"universe_id": "core"}),
        Some("universe 'core' is not registered (registered: none)"),
    );
    assert_response(
        anyhow::Error::new(qb_data::SourceDisabledError {
            source_id: "daily".into(),
            status: qb_schema::SourceStatus::Conflict,
            detail: "existing source conflict".into(),
        })
        .context("outer context"),
        conflict,
        "source_disabled",
        json!({"source_id": "daily", "status": "conflict"}),
        Some("existing source conflict"),
    );
    assert_response(
        crate::subprocess::Untrusted.into(),
        conflict,
        "workspace_untrusted",
        json!({}),
        Some("workspace is untrusted; review and run qb workspace trust"),
    );
    assert_response(
        qb_store::OosBudgetExceeded.into(),
        StatusCode::FORBIDDEN,
        "oos_budget_exceeded",
        json!({}),
        Some(
            "样本外额度不足，需要人工批准：在 Orrery「设置 → 研究」中批准，或运行 qb hypothesis grant-oos <id> --reason '...'",
        ),
    );
    for (error, code, params) in [
        (
            DslError::Parse("expected a value".into()),
            "dsl_syntax",
            json!({"detail": "expected a value"}),
        ),
        (
            DslError::Lex {
                pos: 4,
                msg: "expected '!='".into(),
            },
            "dsl_syntax",
            json!({"detail": "lex error at position 4: expected '!='"}),
        ),
        (
            DslError::UnknownSymbol("sales".into()),
            "dsl_unknown_identifier",
            json!({"name": "sales"}),
        ),
        (
            DslError::LookaheadForbidden("close[-1]".into()),
            "dsl_lookahead",
            json!({"detail": "close[-1]"}),
        ),
        (
            qb_dsl::analyze("ts_mean()").unwrap_err(),
            "dsl_arity",
            json!({"name": "ts_mean", "expected": "2", "got": "0"}),
        ),
        (
            qb_dsl::analyze("ts_mean(close, volume)").unwrap_err(),
            "dsl_type_mismatch",
            json!({"detail": "ts_mean"}),
        ),
    ] {
        assert_response(error.into(), bad, code, params, None);
    }
    assert_response(
        anyhow::Error::new(DslError::Arity {
            func: "abs".into(),
            expected: 1,
            got: 2,
        })
        .context("factor x"),
        bad,
        "dsl_arity",
        json!({"name": "abs", "expected": "1", "got": "2"}),
        Some("factor x: invalid arguments for 'abs': expected 1 argument(s), got 2"),
    );
    for (error, code, params, legacy) in [
        (
            PanelLoadError::MissingField {
                source_id: "daily".into(),
                field: "sales".into(),
                numeric: "close".into(),
                categorical: "sector".into(),
            },
            "field_not_found",
            json!({"source_id": "daily", "field": "sales"}),
            "source 'daily' has no field sales (numeric fields: close; categorical fields: sector)",
        ),
        (
            PanelLoadError::EmptyUniverse {
                universe_id: "core".into(),
            },
            "universe_empty_in_window",
            json!({"universe_id": "core"}),
            "universe 'core' has no members in the requested window",
        ),
        (
            PanelLoadError::NoBars {
                source_id: "daily".into(),
                universe_id: "core".into(),
                start: Some("2024-01-01".into()),
                end: None,
            },
            "no_bars",
            json!({"source_id": "daily", "universe_id": "core"}),
            "source 'daily' returned no bars for universe 'core' in Some(\"2024-01-01\")..None",
        ),
        (
            PanelLoadError::FinerTimeframe {
                source_id: "daily".into(),
                timeframe: Timeframe::H4,
                frequency: "1d".into(),
            },
            "timeframe_finer_than_source",
            json!({"timeframe": "4h", "frequency": "1d"}),
            "requested timeframe 4h is finer than source 'daily' frequency 1d",
        ),
        (
            PanelLoadError::TimeframeRequired {
                source_id: "minute".into(),
                frequency: "1m".into(),
            },
            "timeframe_required",
            json!({"source_id": "minute"}),
            "source 'minute' is 1m data: explicitly specify timeframe as 4h, 1d, or 1w",
        ),
    ] {
        assert_response(error.into(), bad, code, params, Some(legacy));
    }
    assert_response(
        bar_window_bounds("2024-03-02", "2024-03-01").unwrap_err(),
        bad,
        "invalid_window",
        json!({"start": "2024-03-02", "end": "2024-03-01"}),
        Some("window start must be on or before end in UTC (2024-03-02..2024-03-01)"),
    );
    assert_response(
        qb_backtest::BacktestCancelled.into(),
        conflict,
        "preview_superseded",
        json!({}),
        Some("preview_superseded"),
    );
    assert_eq!(
        preview_superseded().1.0,
        json!({
            "error": "preview_superseded", "error_code": "preview_superseded", "params": {}
        })
    );
    let (_, body) = operation_error(anyhow::anyhow!(
        "data source 'daily' is not registered (registered: none)"
    ));
    assert_eq!(
        body.0,
        json!({"error": "data source 'daily' is not registered (registered: none)"})
    );
}
