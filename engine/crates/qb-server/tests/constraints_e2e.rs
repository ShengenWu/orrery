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
use qb_schema::{BacktestPreview, BacktestRunSummary, TradeRecord};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};

const SYMBOL: &str = "CN:TEST";
const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";
const DATES: [u32; 6] = [15, 16, 17, 18, 19, 22];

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
    fn new(lot_size: Option<f64>) -> Self {
        let dir =
            TestDir(std::env::temp_dir().join(format!("qb-constraints-{}", uuid::Uuid::new_v4())));
        let root = &dir.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Market constraints'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            "[universes.test]\nmarket = 'CN'\ntype = 'static'\nsymbols = ['CN:TEST']\n",
        )
        .unwrap();
        let adapter = root.join("adapter");
        fs::write(
            &adapter,
            r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"limit_up"'*) cat "$3/with_limits.arrow" ;;
                *) cat "$3/ohlcv.arrow" ;;
            esac ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let mut instrument = json!({"symbol":SYMBOL, "start":"2024-01-15", "end":"2024-01-22"});
        if let Some(lot_size) = lot_size {
            instrument["lot_size"] = json!(lot_size);
        }
        let fields = [
            "open",
            "high",
            "low",
            "close",
            "volume",
            "limit_up",
            "limit_down",
        ];
        for (file, response) in [
            ("instruments.json", json!([instrument])),
            (
                "description.json",
                json!({
                    "market":"CN","frequency":"1d","timezone":"Asia/Shanghai","currency":"CNY",
                    "adjustment":"raw","fields":fields,"natural_order":"by_time","memberships":[]
                }),
            ),
        ] {
            fs::write(
                root.join(file),
                format!("{}\n", json!({"ok":true,"result":response})),
            )
            .unwrap();
        }

        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let dates = DATES
            .map(|day| (NaiveDate::from_ymd_opt(2024, 1, day).unwrap() - epoch).num_days() as i32);
        let price = [10.0, 10.5, 10.0, 7.0, 8.0, 9.0];
        let arrays = [
            price,
            price,
            price,
            price,
            [10_000.0; 6],
            [f64::NAN, 10.5, f64::NAN, f64::NAN, f64::NAN, f64::NAN],
            [f64::NAN, f64::NAN, f64::NAN, f64::NAN, 8.0, f64::NAN],
        ];
        for (file, numeric_count) in [("ohlcv.arrow", 5), ("with_limits.arrow", 7)] {
            let mut schema = vec![
                Field::new("symbol", DataType::Utf8, false),
                Field::new("ts", DataType::Date32, false),
            ];
            schema.extend(
                fields[..numeric_count]
                    .iter()
                    .map(|name| Field::new(*name, DataType::Float64, false)),
            );
            let mut columns: Vec<ArrayRef> = vec![
                Arc::new(StringArray::from(vec![SYMBOL; DATES.len()])),
                Arc::new(Date32Array::from_iter_values(dates)),
            ];
            for values in &arrays[..numeric_count] {
                columns.push(Arc::new(Float64Array::from_iter_values(*values)));
            }
            let schema = Arc::new(Schema::new(schema));
            let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
            let mut writer =
                StreamWriter::try_new(fs::File::create(root.join(file)).unwrap(), &schema).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }

        let state = EngineState::load_with_registry(root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "cn".into(),
                    SourceEntry {
                        name: "CN test".into(),
                        market: "CN".into(),
                        frequency: "1d".into(),
                        timezone: "Asia/Shanghai".into(),
                        currency: "CNY".into(),
                        adjustment: "raw".into(),
                        path: root.to_str().unwrap().into(),
                        adapter: adapter.to_str().unwrap().into(),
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

    fn register_factor(&self) {
        self.state
            .register_factor(
                serde_json::from_value(json!({
                    "id": "score", "name": "Close", "source": {"type": "dsl", "expression": "close"}
                }))
                .unwrap(),
            )
            .unwrap();
    }

    async fn request(&mut self, uri: &str, body: Option<String>) -> (StatusCode, Bytes) {
        let request = match body {
            Some(body) => Request::post(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body)),
            None => Request::get(uri).body(Body::empty()),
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

    fn requested_fields(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.dir.0.join("reads.jsonl"))
            .unwrap()
            .lines()
            .map(|line| {
                let request: Value = serde_json::from_str(line).unwrap();
                serde_json::from_value(request["fields"].clone()).unwrap()
            })
            .collect()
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
        "source_id": "cn",
        "benchmark": SYMBOL,
        "window": {"in_sample": ["2024-01-15", "2024-01-22"]},
        "strategy": {
            "id": "test", "name": "Market constraint test",
            "signals": [{"factor_id": "score", "weight": 1.0}],
            "portfolio": {
                "direction": "long_only", "weighting": "equal", "rebalance": "daily",
                "selection": {"type": "top_n", "n": 1},
                "filters": ["close > 8.0"]
            },
            "execution_overrides": execution
        }
    })
}

fn configured(rules: Value) -> Value {
    backtest(json!({
        "account": {"initial_capital": 1000.0},
        "commission_bps": 0.0, "slippage_bps": 0.0, "spread_bps": 0.0,
        "constraints": rules
    }))
}

#[tokio::test]
async fn invalid_constraints_are_rejected_before_factor_loading_for_both_routes() {
    let mut fixture = Fixture::new(None);
    // An unregistered factor would fail if request validation reached factor loading.
    for uri in [RUNS, PREVIEW] {
        let error: Value = fixture
            .json(
                uri,
                Some(&backtest(json!({"constraints": {}}))),
                StatusCode::BAD_REQUEST,
            )
            .await;
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("须启用 execution.account"),
            "{error}"
        );
        for (constraints, field) in [
            (json!({"limit_pct": 0.0}), "limit_pct"),
            (json!({"limit_pct": 1.0}), "limit_pct"),
            (json!({"limit_pct": -0.1}), "limit_pct"),
            (json!({"min_notional": -1.0}), "min_notional"),
        ] {
            let error: Value = fixture
                .json(uri, Some(&configured(constraints)), StatusCode::BAD_REQUEST)
                .await;
            assert!(error["error"].as_str().unwrap().contains(field), "{error}");
        }
        // NaN is not valid JSON. Send the raw literal to exercise the HTTP boundary.
        let raw = configured(json!({"limit_pct": null}))
            .to_string()
            .replace("\"limit_pct\":null", "\"limit_pct\":NaN");
        assert!(raw.contains("\"limit_pct\":NaN"));
        assert_eq!(
            fixture.request(uri, Some(raw)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let runs: Vec<BacktestRunSummary> = fixture.json(RUNS, None, StatusCode::OK).await;
    assert!(runs.is_empty());
    assert!(!fixture.dir.0.join("reads.jsonl").exists());
}

#[tokio::test]
async fn invalid_lot_metadata_is_rejected_only_when_lots_are_enabled() {
    let mut fixture = Fixture::new(Some(0.0));
    fixture.register_factor();
    for uri in [RUNS, PREVIEW] {
        let error: Value = fixture
            .json(uri, Some(&configured(json!({}))), StatusCode::BAD_REQUEST)
            .await;
        assert!(
            error["error"].as_str().unwrap().contains("lot_size"),
            "{error}"
        );
    }
    let runs: Vec<BacktestRunSummary> = fixture.json(RUNS, None, StatusCode::OK).await;
    assert!(runs.is_empty());
    let _: BacktestPreview = fixture
        .json(
            PREVIEW,
            Some(&configured(json!({"lot_size": false}))),
            StatusCode::OK,
        )
        .await;
}

#[tokio::test]
async fn cn_presets_are_resolved_for_preview_and_persisted_with_explicit_overrides() {
    let mut fixture = Fixture::new(None);
    fixture.register_factor();
    for (rules, t_plus_one) in [
        (json!({"preset": true}), true),
        (json!({"preset": true, "t_plus_one": false}), false),
    ] {
        let req = configured(rules);
        let preview: BacktestPreview = fixture.json(PREVIEW, Some(&req), StatusCode::OK).await;
        let created: BacktestRunSummary = fixture.json(RUNS, Some(&req), StatusCode::CREATED).await;
        let saved: Value = fixture
            .json(&format!("{RUNS}/{}", created.run_id), None, StatusCode::OK)
            .await;
        assert_eq!(created.execution, preview.summary.execution);
        assert_eq!(
            saved["execution"]["constraints"],
            json!({
                "preset": true, "limit_pct": 0.1, "t_plus_one": t_plus_one, "lot_size": true
            })
        );
    }
}

#[tokio::test]
async fn limit_fields_are_loaded_on_demand_and_block_one_word_buys_and_sells() {
    let mut fixture = Fixture::new(None);
    fixture.register_factor();
    let mut request = configured(json!({"preset": true}));
    request["strategy"]["execution_overrides"]
        .as_object_mut()
        .unwrap()
        .remove("constraints");
    let disabled: BacktestRunSummary = fixture
        .json(RUNS, Some(&request), StatusCode::CREATED)
        .await;
    assert!(disabled.execution.constraints.is_none());
    assert!(fixture.requested_fields().iter().all(|fields| {
        !fields
            .iter()
            .any(|field| field == "limit_up" || field == "limit_down")
    }));

    let request = configured(json!({"preset": true}));
    let summary: BacktestRunSummary = fixture
        .json(RUNS, Some(&request), StatusCode::CREATED)
        .await;
    let uri = format!("{RUNS}/{}/trades", summary.run_id);
    let mut trades: Vec<TradeRecord> = fixture.json(&uri, None, StatusCode::OK).await;
    trades.sort_by(|a, b| a.date.cmp(&b.date));
    let fills: Vec<_> = trades
        .iter()
        .map(|trade| (trade.date.as_str(), trade.price, trade.quantity))
        .collect();
    assert_eq!(
        fills,
        [
            ("2024-01-17", 10.0, Some(100.0)),
            ("2024-01-22", 9.0, Some(-100.0))
        ]
    );
    assert!(
        fixture
            .requested_fields()
            .iter()
            .any(|fields| fields.iter().any(|f| f == "limit_up")
                && fields.iter().any(|f| f == "limit_down"))
    );
}
