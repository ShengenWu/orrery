#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router, ServiceExt,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use qb_data::SourceEntry;
use qb_schema::{BacktestPreview, BacktestRequest, BacktestRunSummary, EquityPoint, Timeframe};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};

const START: &str = "2024-01-02";
const END: &str = "2024-01-05";
const BARS: [&str; 5] = ["open", "high", "low", "close", "volume"];
const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";

const ADAPTER: &str = r#"#!/bin/sh
while IFS= read -r request; do
    printf '%s\n' "$request" >> "$3/requests.ndjson"
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"funding_rate"'*|*'"borrow_rate"'*|*'"dividend"'*) cat "$3/full.arrow" ;;
                *) cat "$3/core.arrow" ;;
            esac
            ;;
    esac
done
"#;

struct Fixture {
    state: Arc<EngineState>,
    root: PathBuf,
    router: Router,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-financing-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Financing'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            "[universes.crypto]\nmarket = 'CRYPTO'\ntype = 'static'\nsymbols = ['CRYPTO:A', 'CRYPTO:B']\n\
             [universes.us]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B']\n",
        ).unwrap();
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        state.register_factor(serde_json::from_value(json!({
            "id": "score", "name": "Close", "source": {"type": "dsl", "expression": "close"},
        })).unwrap()).unwrap();
        let router = build_router(state.clone());
        Self {
            state,
            root,
            router,
        }
    }

    fn add_source(&self, id: &str, market: &str, adjustment: &str, field: &str) -> PathBuf {
        let dir = self.root.join(id);
        fs::create_dir(&dir).unwrap();
        let adapter = dir.join("fixture-adapter");
        fs::write(&adapter, ADAPTER).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let symbols = [format!("{market}:A"), format!("{market}:B")];
        let intraday = field == "funding_rate";
        let frequency = if intraday { "4h" } else { "1d" };
        let fields: Vec<_> = BARS.into_iter().chain([field]).collect();
        let description = json!({"ok": true, "result": {
            "market": market, "frequency": frequency, "timezone": "UTC", "currency": "USD",
            "adjustment": adjustment, "fields": fields, "natural_order": "by_time",
        }});
        let instruments = json!({"ok": true, "result": symbols.iter().map(|symbol| {
            json!({"symbol": symbol, "start": START, "end": END})
        }).collect::<Vec<_>>()});
        for (file, contents) in [
            ("description.json", description),
            ("instruments.json", instruments),
        ] {
            fs::write(dir.join(file), format!("{contents}\n")).unwrap();
        }

        let bars_per_day = if intraday { 6 } else { 1 };
        let rows: Vec<_> = (0..4)
            .flat_map(|day| {
                (0..bars_per_day).flat_map(move |bar| (0..2).map(move |symbol| (day, bar, symbol)))
            })
            .collect();
        let timestamps: ArrayRef = if intraday {
            Arc::new(
                TimestampMillisecondArray::from_iter_values(rows.iter().map(|&(day, bar, _)| {
                    (i64::from(19_724 + day) * 24 + i64::from(bar) * 4) * 3_600_000
                }))
                .with_timezone("UTC"),
            )
        } else {
            Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|&(day, _, _)| 19_724 + day),
            ))
        };
        let mut schema_fields = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", timestamps.data_type().clone(), false),
        ];
        schema_fields.extend(
            fields
                .iter()
                .map(|&name| Field::new(name, DataType::Float64, false)),
        );
        let prices = Arc::new(Float64Array::from_iter_values(
            rows.iter().map(|&(_, _, s)| [100.0, 80.0][s]),
        ));
        let values =
            Float64Array::from_iter_values(rows.iter().map(|&(day, bar, s)| match field {
                "funding_rate" if s == 0 && day == 2 && bar % 2 == 0 => 0.0001,
                "funding_rate" => f64::NAN,
                "borrow_rate" if s == 1 => [0.0, 0.1, f64::NAN, 0.0][day as usize],
                "dividend" if s == 0 && day == 2 => 2.0,
                _ => 0.0,
            }));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|&(_, _, s)| symbols[s].as_str()),
            )),
            timestamps,
            prices.clone(),
            prices.clone(),
            prices.clone(),
            prices,
            Arc::new(Float64Array::from(vec![100.0; rows.len()])),
            Arc::new(values),
        ];
        let full = RecordBatch::try_new(Arc::new(Schema::new(schema_fields)), columns).unwrap();
        let core = full
            .project(&(0..full.num_columns() - 1).collect::<Vec<_>>())
            .unwrap();
        for (file, batch) in [("full.arrow", full), ("core.arrow", core)] {
            let mut writer =
                StreamWriter::try_new(fs::File::create(dir.join(file)).unwrap(), &batch.schema())
                    .unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }

        self.state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    id.into(),
                    SourceEntry {
                        name: id.into(),
                        market: market.into(),
                        frequency: frequency.into(),
                        timezone: "UTC".into(),
                        currency: "USD".into(),
                        adjustment: adjustment.into(),
                        path: dir.to_str().unwrap().into(),
                        adapter: adapter.to_str().unwrap().into(),
                        kind: Default::default(),
                        delay: None,
                        ffill_max_age: None,
                        field_aggregations: Default::default(),
                        bars_per_year: [(Timeframe::D1, 100.0)].into(),
                        adapter_args: Default::default(),
                    },
                );
                Ok(())
            })
            .unwrap();
        dir
    }

    async fn request(&self, path: &str, body: Option<&str>, expected: StatusCode) -> String {
        let req = if let Some(body) = body {
            Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
        } else {
            Request::get(path).body(Body::empty())
        }
        .unwrap();
        let response = send(self.router.clone().into_service::<Body>(), req).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(status, expected, "{path}: {body}");
        body
    }

    async fn stored_run(&self, body: &Value) -> (BacktestRunSummary, Vec<EquityPoint>) {
        let response = self
            .request(RUNS, Some(&body.to_string()), StatusCode::CREATED)
            .await;
        let summary: BacktestRunSummary = serde_json::from_str(&response).unwrap();
        let path = format!("{RUNS}/{}", summary.run_id);
        let stored = self.request(&path, None, StatusCode::OK).await;
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap(),
            serde_json::from_str::<Value>(&response).unwrap()
        );
        let equity = self
            .request(&format!("{path}/equity"), None, StatusCode::OK)
            .await;
        (summary, serde_json::from_str(&equity).unwrap())
    }
}

async fn send(
    mut service: impl ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
    service.call(request).await.unwrap()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn request(source: &str, market: &str, execution_overrides: Value) -> Value {
    json!({
        "source_id": source, "universe_id": market.to_lowercase(), "benchmark": format!("{market}:A"),
        "timeframe": "1d", "window": {"in_sample": [START, END]}, "cost_sensitivity_bps": [0.0],
        "strategy": {
            "id": "financing", "name": "Financing", "signals": [{"factor_id": "score", "weight": 1.0}],
            "execution_overrides": execution_overrides,
            "portfolio": {"direction": "long_only", "weighting": "equal", "rebalance": "daily",
                          "selection": {"type": "top_n", "n": 1}, "max_position_weight": 0.5,
                          "rebalance_config": {"schedule": {"type": "every_n_bars", "n": 10}}}
        }
    })
}

fn account() -> Value {
    json!({"account": {"initial_capital": 1000.0}, "commission_bps": 0.0, "slippage_bps": 0.0, "spread_bps": 0.0})
}

fn read_requested(dir: &std::path::Path, field: &str) -> bool {
    fs::read_to_string(dir.join("requests.ndjson"))
        .unwrap()
        .lines()
        .any(|line| {
            let req: Value = serde_json::from_str(line).unwrap();
            req["op"] == "read"
                && req["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|name| name == field)
        })
}

fn near(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

#[tokio::test]
async fn both_http_entrypoints_reject_invalid_borrow_rates_before_loading_and_saving() {
    let fixture = Fixture::new();
    let dir = fixture.add_source("borrow", "US", "raw", "borrow_rate");
    let no_account = request("borrow", "US", json!({"borrow_rate_annual": 0.03}));
    let mut negative = request("borrow", "US", account());
    negative["strategy"]["execution_overrides"]["borrow_rate_annual"] = json!(-0.01);
    let negative = negative.to_string();
    let nonfinite_json =
        negative.replace("\"borrow_rate_annual\":-0.01", "\"borrow_rate_annual\":NaN");
    assert!(nonfinite_json.contains("\"borrow_rate_annual\":NaN"));
    assert!(serde_json::from_str::<Value>(&nonfinite_json).is_err());
    for path in [RUNS, PREVIEW] {
        let missing = fixture
            .request(path, Some(&no_account.to_string()), StatusCode::BAD_REQUEST)
            .await;
        assert!(missing.contains("须启用 execution.account"));
        let result = fixture
            .request(path, Some(&negative), StatusCode::BAD_REQUEST)
            .await;
        assert!(result.contains("borrow_rate_annual 须为有限非负数"));
        fixture
            .request(path, Some(&nonfinite_json), StatusCode::BAD_REQUEST)
            .await;
    }
    assert!(!dir.join("requests.ndjson").exists());
    assert_eq!(fixture.request(RUNS, None, StatusCode::OK).await, "[]");
}

#[test]
fn typed_requests_also_reject_nonfinite_borrow_rates() {
    let fixture = Fixture::new();
    let dir = fixture.add_source("borrow", "US", "raw", "borrow_rate");
    let mut req: BacktestRequest =
        serde_json::from_value(request("borrow", "US", account())).unwrap();
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        req.strategy.execution_overrides.borrow_rate_annual = Some(invalid);
        let persisted = fixture.state.execute_backtest(req.clone()).unwrap_err();
        let preview = fixture.state.preview_backtest(req.clone()).unwrap_err();
        for error in [persisted, preview] {
            assert!(
                error
                    .to_string()
                    .contains("borrow_rate_annual 须为有限非负数")
            );
        }
    }
    assert!(!dir.join("requests.ndjson").exists());
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
}

#[tokio::test]
async fn persisted_daily_run_loads_funding_and_settles_all_three_native_events() {
    let fixture = Fixture::new();
    let dir = fixture.add_source("perpetual", "CRYPTO", "raw", "funding_rate");
    let (summary, equity) = fixture
        .stored_run(&request("perpetual", "CRYPTO", account()))
        .await;
    assert_eq!(summary.timeframe, Some(Timeframe::D1));
    assert!(read_requested(&dir, "funding_rate"));
    assert_eq!(equity.len(), 4);
    assert_eq!(equity[2].date, "2024-01-04");
    near(equity[1].cash.unwrap(), 500.0);
    near(equity[2].cash.unwrap(), 500.0 - 500.0 * (3.0 * 0.0001));
    near(equity[2].daily_return, -0.00015);
    near(equity[3].equity, 0.99985);
}

#[tokio::test]
async fn persisted_and_preview_runs_load_borrow_and_surface_missing_instrument_metadata() {
    let fixture = Fixture::new();
    let dir = fixture.add_source("borrow", "US", "raw", "borrow_rate");
    fs::write(
        dir.join("instruments.json"),
        "{\"ok\":false,\"error\":\"fixture metadata unavailable\"}\n",
    )
    .unwrap();
    let mut overrides = account();
    overrides["borrow_rate_annual"] = json!(0.03);
    let mut body = request("borrow", "US", overrides);
    body["strategy"]["portfolio"]["direction"] = json!("long_short");
    let (saved, equity) = fixture.stored_run(&body).await;
    assert_eq!(saved.execution.borrow_rate_annual, Some(0.03));
    assert!(read_requested(&dir, "borrow_rate"));
    near(equity[1].cash.unwrap(), 1000.0 - 500.0 * 0.1 / 100.0);
    near(equity[2].cash.unwrap(), 999.5 - 500.0 * 0.03 / 100.0);
    near(equity[3].cash.unwrap(), 999.35);

    let response = fixture
        .request(PREVIEW, Some(&body.to_string()), StatusCode::OK)
        .await;
    let preview: BacktestPreview = serde_json::from_str(&response).unwrap();
    for summary in [saved, preview.summary] {
        assert_eq!(
            summary
                .snooping_guard
                .compliance_warnings
                .iter()
                .filter(|warning| {
                    warning.contains("使用市场账户默认值")
                        && warning.contains("fixture metadata unavailable")
                })
                .count(),
            1
        );
    }
    assert_eq!(fixture.state.store.list_runs().unwrap().len(), 1);
}

#[tokio::test]
async fn persisted_total_return_prices_do_not_pay_a_second_dividend() {
    let fixture = Fixture::new();
    for (source, expected_cash, expected_equity) in [
        ("raw", 510.0, 1.01),
        ("split", 510.0, 1.01),
        ("total_return", 500.0, 1.0),
    ] {
        let dir = fixture.add_source(source, "US", source, "dividend");
        let (_, equity) = fixture.stored_run(&request(source, "US", account())).await;
        assert!(read_requested(&dir, "dividend"));
        near(equity[1].cash.unwrap(), expected_cash);
        near(equity[3].equity, expected_equity);
    }
}
