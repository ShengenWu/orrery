#![cfg(unix)]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    fs,
    future::poll_fn,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn post(app: &Router, path: &str, body: Value, status: StatusCode) -> Value {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    async fn send(
        mut service: impl axum::ServiceExt<
            Request<Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        >,
        request: Request<Body>,
    ) -> axum::response::Response {
        poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
        service.call(request).await.unwrap()
    }
    let response = send(app.clone().into_service(), request).await;
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), 1_048_576).await.unwrap();
    assert_eq!(
        actual,
        status,
        "{path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

fn files(root: &Path) -> Vec<PathBuf> {
    fn visit(dir: &Path, root: &Path, paths: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            paths.push(path.strip_prefix(root).unwrap().to_owned());
            if entry.file_type().unwrap().is_dir() {
                visit(&path, root, paths);
            }
        }
    }
    let mut paths = Vec::new();
    visit(root, root, &mut paths);
    paths.sort();
    paths
}

#[tokio::test]
async fn validate_matches_registered_metadata_and_leaves_no_trace() {
    let workspace =
        Workspace(std::env::temp_dir().join(format!("qb-factor-check-{}", uuid::Uuid::new_v4())));
    let root = &workspace.0;
    fs::create_dir(root).unwrap();
    fs::write(
        root.join("quant-bench.toml"),
        "[workspace]\nname = 'Factor check'\n",
    )
    .unwrap();
    let adapter = root.join("adapter");
    fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) printf '%s\n' '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"raw","fields":["open","high","low","close","volume","book"],"categorical_fields":["sector"],"natural_order":"by_time"}}' ;;
    esac
done
"#).unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    let registry = root.join("registry.toml");
    fs::write(&registry, format!(
        "[sources.test]\nname='test'\nmarket='US'\nfrequency='1d'\ntimezone='UTC'\ncurrency='USD'\nadjustment='raw'\npath='{}'\nadapter='{}'\n",
        root.display(), adapter.display()
    )).unwrap();
    let state = EngineState::load_with_registry(root, &registry).unwrap();
    let app = build_router(state.clone());
    let mut events = state.events_tx.subscribe();
    let before = files(root);
    let factor_count = state.store.list_factors().unwrap().len();
    let eval_count = state.store.list_factor_evals(None, None).unwrap().len();
    let counts = serde_json::to_value(state.store.trial_counts().unwrap()).unwrap();
    let expressions = [
        ("close", Some("test")),
        ("ret + adv20", Some("test")),
        ("open + high - low", Some("test")),
        ("abs(ret)", Some("test")),
        (
            "let fast = ts_mean(close, 3); fast / ts_mean(close, '5d')",
            Some("test"),
        ),
        ("cs_rank(book)", Some("test")),
        ("group_demean(close, sector)", Some("test")),
        ("ref('US:SPY', close) + volume", Some("test")),
        ("tf('1w', ts_mean(close, 2))", Some("test")),
        ("atr(3)", None),
        ("2.5 + 3", None),
        ("close > 0 and volume > 100", Some("test")),
    ];
    let mut validated = Vec::new();
    for (expression, source_id) in expressions {
        let result = post(
            &app,
            "/api/v1/factors/validate",
            json!({ "expression":expression, "source_id":source_id }),
            StatusCode::OK,
        )
        .await;
        assert_eq!(result.as_object().unwrap().len(), 9, "{result}");
        assert_eq!(result["ok"], true, "{expression}: {result}");
        let _: qb_schema::FactorScope = serde_json::from_value(result["scope"].clone()).unwrap();
        for key in ["fields", "requires", "extra_symbols", "warnings"] {
            let _: Vec<String> = serde_json::from_value(result[key].clone()).unwrap();
        }
        assert!(result["coarse_refs"].is_array());
        assert!(result["cross_sectional"].is_boolean());
        assert!(result["literal_count"].is_u64());
        validated.push(result);
    }
    assert_eq!(
        validated[0],
        json!({
            "ok":true,"requires":["close"],"fields":["close"],"scope":"time_series",
            "cross_sectional":false,"extra_symbols":[],"coarse_refs":[],"literal_count":0,"warnings":[]
        })
    );
    assert_eq!(validated[7]["extra_symbols"], json!(["US:SPY"]));
    assert_eq!(
        validated[8]["coarse_refs"],
        json!([{
            "timeframe":"1w","fields":["close"],"requires":["close"],"extra_symbols":[]
        }])
    );
    assert_eq!(validated[8]["literal_count"], 1);
    assert_eq!(validated[5]["cross_sectional"], true);

    for (expression, source_id, kind, position) in [
        ("close @", None, "lex", json!(6)),
        ("close +", None, "parse", Value::Null),
        ("ts_delay(close, -1)", None, "lookahead", Value::Null),
        (
            "unknown_function(close)",
            None,
            "unknown_symbol",
            Value::Null,
        ),
        ("_unknown", None, "unknown_field", Value::Null),
        ("pos.return > 0", None, "uses_state", Value::Null),
        (
            "vwap + dividend",
            Some("test"),
            "missing_field",
            Value::Null,
        ),
    ] {
        let result = post(
            &app,
            "/api/v1/factors/validate",
            json!({"expression":expression,"source_id":source_id}),
            StatusCode::OK,
        )
        .await;
        let message = result["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{expression}: {result}"));
        assert!(!message.is_empty());
        assert_eq!(
            result,
            json!({"ok":false,"error":{"kind":kind,"message":message,"position":position}}),
            "{expression}: {result}"
        );
        if kind == "missing_field" {
            assert!(message.contains("vwap") && message.contains("dividend"));
        }
    }
    for expression in [String::new(), " \t\n".into(), "x".repeat(65_537)] {
        let result = post(
            &app,
            "/api/v1/factors/validate",
            json!({"expression":expression}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(result["error_code"], "invalid_request");
        assert!(result["error"].is_string());
    }
    let exact_limit = format!("{}close", " ".repeat(65_536 - 5));
    let valid = post(
        &app,
        "/api/v1/factors/validate",
        json!({"expression":exact_limit}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(valid["ok"], true);
    let missing_source = post(
        &app,
        "/api/v1/factors/validate",
        json!({"expression":"close","source_id":"absent"}),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert!(missing_source["error"].as_str().unwrap().contains("absent"));

    assert_eq!(
        state.store.list_factors().unwrap().len(),
        factor_count,
        "preflight changed factors count"
    );
    assert_eq!(
        state.store.list_factor_evals(None, None).unwrap().len(),
        eval_count
    );
    assert_eq!(
        serde_json::to_value(state.store.trial_counts().unwrap()).unwrap(),
        counts
    );
    assert_eq!(files(root), before);
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    for (index, ((expression, _), result)) in expressions.into_iter().zip(validated).enumerate() {
        let id = format!("registered-{index}");
        let registered = post(
            &app,
            "/api/v1/factors",
            json!({
                "id":id,"name":id,"source":{"type":"dsl","expression":expression}
            }),
            StatusCode::CREATED,
        )
        .await;
        let persisted =
            serde_json::to_value(state.store.get_factor(&id).unwrap().unwrap()).unwrap();
        for key in ["requires", "scope"] {
            assert_eq!(result[key], registered[key], "{expression}: {key}");
            assert_eq!(result[key], persisted[key], "{expression}: {key}");
        }
    }
}
