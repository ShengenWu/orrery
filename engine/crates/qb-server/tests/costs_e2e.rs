#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::NaiveDate;
use qb_data::SourceEntry;
use qb_schema::{BacktestPreview, BacktestRunSummary, ImpactModel, TradeRecord};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};

const SYMBOL: &str = "US:TEST";
const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Fixture {
    state: Arc<EngineState>,
    app: Router,
    dir: TestDir,
}

impl Fixture {
    fn new() -> Self {
        Self::with_volume(true)
    }

    fn with_volume(has_volume: bool) -> Self {
        let dir = TestDir(std::env::temp_dir().join(format!("qb-costs-{}", uuid::Uuid::new_v4())));
        let root = &dir.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Trading costs'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            "[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:TEST']\n",
        )
        .unwrap();
        let adapter = root.join("adapter");
        fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) printf '%s\n' '{"ok":true,"result":[{"symbol":"US:TEST","start":"2024-01-01","end":"2024-01-27"}]}' ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/bars.arrow" ;;
    esac
done
"#).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();

        let mut bar_fields = vec!["open", "high", "low", "close"];
        if has_volume {
            bar_fields.push("volume");
        }
        bar_fields.push("amount");
        fs::write(
            root.join("description.json"),
            format!("{}\n", json!({"ok":true,"result":{
                "market":"US","frequency":"1d","timezone":"America/New_York","currency":"USD",
                "adjustment":"raw","fields":bar_fields,"natural_order":"by_time","memberships":[]
            }})),
        ).unwrap();
        let mut fields = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", DataType::Date32, false),
        ];
        fields.extend(
            bar_fields
                .into_iter()
                .map(|name| Field::new(name, DataType::Float64, false)),
        );
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let dates = (1..=27)
            .map(|day| (NaiveDate::from_ymd_opt(2024, 1, day).unwrap() - epoch).num_days() as i32);
        let close = Float64Array::from_iter_values(
            (1..=27).map(|day| if day % 2 == 0 { 125.0 } else { 100.0 }),
        );
        let amounts = Float64Array::from_iter_values((1..=27).map(|day| {
            if matches!(day, 22 | 23) {
                600.0
            } else {
                5000.0
            }
        }));
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec![SYMBOL; 27])),
            Arc::new(Date32Array::from_iter_values(dates)),
            Arc::new(Float64Array::from(vec![100.0; 27])),
            Arc::new(close.clone()),
            Arc::new(Float64Array::from(vec![100.0; 27])),
            Arc::new(close),
        ];
        if has_volume {
            columns.push(Arc::new(Float64Array::from(vec![1000.0; 27])));
        }
        columns.push(Arc::new(amounts));
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
        let mut writer =
            StreamWriter::try_new(fs::File::create(root.join("bars.arrow")).unwrap(), &schema)
                .unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();

        let state = EngineState::load_with_registry(root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "costs".into(),
                    SourceEntry {
                        name: "Costs".into(),
                        market: "US".into(),
                        frequency: "1d".into(),
                        timezone: "America/New_York".into(),
                        currency: "USD".into(),
                        adjustment: "raw".into(),
                        path: root.to_str().unwrap().into(),
                        adapter: adapter.to_str().unwrap().into(),
                        kind: Default::default(),
                        delay: None,
                        ffill_max_age: None,
                        field_aggregations: Default::default(),
                        bars_per_year: Default::default(),
                        adapter_args: Default::default(),
                    },
                );
                Ok(())
            })
            .unwrap();
        let app = build_router(state.clone());
        Self { state, app, dir }
    }

    async fn request(&mut self, uri: &str, json: Option<String>) -> (StatusCode, Bytes) {
        let request = if let Some(json) = json {
            Request::post(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json))
        } else {
            Request::get(uri).body(Body::empty())
        }
        .unwrap();
        let response = exchange(self.app.as_service(), request).await;
        (
            response.status(),
            to_bytes(response.into_body(), 128 * 1024).await.unwrap(),
        )
    }

    async fn json<T: DeserializeOwned>(
        &mut self,
        uri: &str,
        body: Option<&Value>,
        code: StatusCode,
    ) -> T {
        let (status, bytes) = self.request(uri, body.map(Value::to_string)).await;
        assert_eq!(status, code, "{}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    }
}

async fn exchange(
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

fn backtest(execution: Value) -> Value {
    json!({
        "source_id": "costs",
        "benchmark": SYMBOL,
        "window": {"in_sample": ["2024-01-21", "2024-01-27"]},
        "strategy": {
            "id": "test", "name": "Cost test",
            "signals": [{"factor_id": "score", "weight": 1.0}],
            "portfolio": {
                "direction": "long_only", "weighting": "equal", "rebalance": "daily",
                "selection": {"type": "top_n", "n": 1},
                "rebalance_config": {"schedule": {"type": "every_n_bars", "n": 99}}
            },
            "execution_overrides": execution
        }
    })
}

#[tokio::test]
async fn bad_execution_costs_return_400_before_factor_loading_and_do_not_persist() {
    let mut fixture = Fixture::new();
    // The requested factor is intentionally unregistered.
    for uri in [RUNS, PREVIEW] {
        for costs in [
            json!({"min_commission": 0.0}),
            json!({"impact": {"type": "sqrt", "k": 0.0}}),
            json!({"max_participation": 1.0}),
        ] {
            let error: Value = fixture
                .json(uri, Some(&backtest(costs)), StatusCode::BAD_REQUEST)
                .await;
            assert!(
                error["error"]
                    .as_str()
                    .unwrap()
                    .contains("须启用 execution.account")
            );
        }

        for (mut costs, field) in [
            (json!({"min_commission": -0.1}), "min_commission"),
            (json!({"impact": {"type": "sqrt", "k": -0.1}}), "impact.k"),
            (json!({"impact": {"type": "sqrt", "k": f64::NAN}}), "impact"),
            (json!({"max_participation": 0.0}), "max_participation"),
            (json!({"max_participation": 1.01}), "max_participation"),
        ] {
            costs["account"] = json!({"initial_capital": 1000.0});
            let request = backtest(costs);
            let error: Value = fixture
                .json(uri, Some(&request), StatusCode::BAD_REQUEST)
                .await;
            assert!(error["error"].as_str().unwrap().contains(field), "{error}");
            if field == "impact" {
                // JSON has no NaN literal. Test both the serialized null above and raw NaN.
                let raw = request.to_string().replace("\"k\":null", "\"k\":NaN");
                assert_ne!(raw, request.to_string());
                assert_eq!(
                    fixture.request(uri, Some(raw)).await.0,
                    StatusCode::BAD_REQUEST
                );
            }
        }
    }
    let runs: Vec<BacktestRunSummary> = fixture.json(RUNS, None, StatusCode::OK).await;
    assert!(runs.is_empty());
    assert!(!fixture.dir.0.join("reads.jsonl").exists());
}

#[tokio::test]
async fn missing_volume_is_rejected_for_persisted_runs() {
    assert_missing_volume_rejected(RUNS).await;
}

#[tokio::test]
async fn missing_volume_is_rejected_for_previews() {
    assert_missing_volume_rejected(PREVIEW).await;
}

async fn assert_missing_volume_rejected(uri: &str) {
    let mut fixture = Fixture::with_volume(false);
    // Leave the requested factor unregistered to verify validation precedes factor loading.
    let request = backtest(json!({
        "account": {"initial_capital": 1000.0},
        "max_participation": 0.5,
    }));
    let error: Value = fixture
        .json(uri, Some(&request), StatusCode::BAD_REQUEST)
        .await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("max_participation 需要数据源提供 volume"),
        "{error}"
    );
    let runs: Vec<BacktestRunSummary> = fixture.json(RUNS, None, StatusCode::OK).await;
    assert!(runs.is_empty());
    assert!(!fixture.dir.0.join("reads.jsonl").exists());
}

#[tokio::test]
async fn amount_is_loaded_for_preview_and_persisted_costs_and_partial_trades() {
    let mut fixture = Fixture::new();
    fixture
        .state
        .register_factor(
            serde_json::from_value(json!({
                "id": "score", "name": "Close", "source": {"type": "dsl", "expression": "close"}
            }))
            .unwrap(),
        )
        .unwrap();

    let request = backtest(json!({
        "account": {"initial_capital": 1000.0},
        "commission_bps": 10.0,
        "slippage_bps": 5.0,
        "spread_bps": 2.0,
        "min_commission": 2.5,
        "impact": {"type": "sqrt", "k": 0.2},
        "max_participation": 0.5
    }));
    let preview: BacktestPreview = fixture.json(PREVIEW, Some(&request), StatusCode::OK).await;
    let empty: Vec<BacktestRunSummary> = fixture.json(RUNS, None, StatusCode::OK).await;
    assert!(empty.is_empty());

    let summary: BacktestRunSummary = fixture
        .json(RUNS, Some(&request), StatusCode::CREATED)
        .await;
    let uri = format!("{RUNS}/{}", summary.run_id);
    let saved: BacktestRunSummary = fixture.json(&uri, None, StatusCode::OK).await;
    assert_eq!(summary.execution, saved.execution);
    assert_eq!(preview.summary.execution, saved.execution);
    assert_eq!(saved.execution.min_commission, Some(2.5));
    assert_eq!(saved.execution.impact, Some(ImpactModel::Sqrt { k: 0.2 }));
    assert_eq!(saved.execution.max_participation, Some(0.5));
    assert_eq!(saved.execution.account.unwrap().initial_capital, 1000.0);

    let mut trades: Vec<Value> = fixture
        .json(&format!("{uri}/trades"), None, StatusCode::OK)
        .await;
    trades.sort_by_key(|row| row["date"].as_str().unwrap().to_owned());
    assert_eq!(trades.len(), 3);
    for (row, (date, qty)) in trades.iter().zip([
        ("2024-01-22", 3.0),
        ("2024-01-23", 3.0),
        ("2024-01-24", 4.0),
    ]) {
        let trade: TradeRecord = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(
            (trade.date.as_str(), trade.price, trade.quantity),
            (date, 100.0, Some(qty))
        );
        if qty == 3.0 {
            assert_eq!(row["partial"], true);
            assert_eq!(trade.partial, Some(true));
        } else {
            assert!(row.get("partial").is_none());
            assert_eq!(trade.partial, None);
        }
    }
    let reads = fs::read_to_string(fixture.dir.0.join("reads.jsonl")).unwrap();
    assert!(
        reads.lines().any(|line| {
            let request: Value = serde_json::from_str(line).unwrap();
            request["fields"]
                .as_array()
                .is_some_and(|fields| fields.contains(&json!("amount")))
        }),
        "{reads}"
    );

    // The three fills see the same decision inputs. The amount of 600 caps the
    // first two at 300 each even though volume * price would allow 50,000.
    let sigma = (20.0_f64 * 0.225_f64.powi(2) / 19.0).sqrt();
    let fees: f64 = [300.0_f64, 300.0, 400.0]
        .into_iter()
        .map(|value| 2.5 + value * 0.0007 + 0.2 * sigma * (value / 112_500.0).sqrt() * value)
        .sum();
    let equity = fixture
        .state
        .store
        .get_equity_curve(&summary.run_id)
        .unwrap();
    assert!((equity.last().unwrap().cash.unwrap() + fees).abs() < 1e-9);
    assert!((preview.equity_curve.last().unwrap().cash.unwrap() + fees).abs() < 1e-9);

    let legacy: BacktestRunSummary = fixture
        .json(
            RUNS,
            Some(&backtest(json!({"account": {"initial_capital": 1000.0}}))),
            StatusCode::CREATED,
        )
        .await;
    let legacy_trades: Vec<Value> = fixture
        .json(
            &format!("{RUNS}/{}/trades", legacy.run_id),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(legacy_trades.len(), 1);
    assert!(legacy_trades[0].get("partial").is_none());
}
