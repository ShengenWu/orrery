#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::NaiveDate;
use qb_data::SourceEntry;
use qb_schema::{AccountingMode, BacktestPreview, BacktestRunSummary, TradeRecord};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};

const A: &str = "US:AAA";
const B: &str = "US:BBB";
const BENCH: &str = "US:SPY";
const MISSING: &str = "US:MISSING";
const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Fixture {
    dir: TestDir,
    state: Arc<EngineState>,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let dir = TestDir(std::env::temp_dir().join(format!("qb-sizing-{}", uuid::Uuid::new_v4())));
        let root = &dir.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Sizing tests'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(&registry, format!(
            "[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['{A}', '{B}', '{MISSING}']\n"
        )).unwrap();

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
                *'"sector"'*) cat "$3/prices-with-sector.arrow" ;;
                *) cat "$3/prices.arrow" ;;
            esac ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();

        let fields = ["open", "high", "low", "close", "volume"];
        let instruments: Vec<_> = [A, B, BENCH].into_iter().map(|symbol| json!({
            "symbol": symbol, "start": "2024-01-01", "end": "2024-01-24", "shortable": symbol != B,
        })).collect();
        for (file, data) in [
            ("instruments.json", json!(instruments)),
            (
                "description.json",
                json!({
                    "market": "US", "frequency": "1d", "timezone": "America/New_York",
                    "currency": "USD", "adjustment": "raw", "fields": fields,
                    "natural_order": "by_time", "memberships": [], "categorical_fields": ["sector"],
                }),
            ),
        ] {
            fs::write(
                root.join(file),
                format!("{}\n", json!({"ok":true,"result":data})),
            )
            .unwrap();
        }

        let mut columns = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", DataType::Date32, false),
        ];
        columns.extend(fields.map(|name| Field::new(name, DataType::Float64, false)));
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let start = (NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() - epoch).num_days() as i32;
        let prices: Vec<f64> = (0..24)
            .flat_map(|t| {
                [
                    100.0 + (t % 3) as f64,
                    80.0 + 0.5 * t as f64 + (t % 5) as f64,
                    400.0,
                ]
            })
            .collect();
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from([A, B, BENCH].repeat(24))),
            Arc::new(Date32Array::from_iter_values(
                (start..start + 24).flat_map(|t| [t; 3]),
            )),
            Arc::new(Float64Array::from(prices.clone())),
            Arc::new(Float64Array::from_iter_values(
                prices.iter().map(|p| p + 2.0),
            )),
            Arc::new(Float64Array::from_iter_values(
                prices.iter().map(|p| p - 2.0),
            )),
            Arc::new(Float64Array::from(prices)),
            Arc::new(Float64Array::from(vec![100_000.0; 72])),
        ];
        for (file, with_sector) in [("prices.arrow", false), ("prices-with-sector.arrow", true)] {
            let mut columns = columns.clone();
            let mut arrays = arrays.clone();
            if with_sector {
                columns.push(Field::new("sector", DataType::Utf8, false));
                arrays.push(Arc::new(StringArray::from(
                    ["stocks", "stocks", "benchmark"].repeat(24),
                )));
            }
            let schema = Arc::new(Schema::new(columns));
            let batch = RecordBatch::try_new(schema.clone(), arrays).unwrap();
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
                    "source".into(),
                    SourceEntry {
                        name: "Sizing fixture".into(),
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
        Self { dir, state, app }
    }

    fn register_score(&self) {
        self.state.register_factor(serde_json::from_value(json!({
            "id": "score", "name": "Close", "source": {"type": "dsl", "expression": "close"},
        })).unwrap()).unwrap();
    }

    async fn request<T: DeserializeOwned>(
        &mut self,
        uri: &str,
        body: Option<&Value>,
        expected: StatusCode,
    ) -> T {
        let request = match body {
            Some(body) => Request::post(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => Request::get(uri).body(Body::empty()),
        }
        .unwrap();
        let response = exchange(self.app.as_service(), request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn assert_rejected(&mut self, request: &Value, message: &str) {
        for uri in [RUNS, PREVIEW] {
            let error: Value = self
                .request(uri, Some(request), StatusCode::BAD_REQUEST)
                .await;
            assert!(
                error["error"].as_str().unwrap().contains(message),
                "{uri}: {error}"
            );
        }
        assert!(self.state.store.list_runs().unwrap().is_empty());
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

fn request(sizing: Value) -> Value {
    let mut body = json!({
        "source_id": "source",
        "benchmark": BENCH,
        "window": {
            "in_sample": ["2024-01-01", "2024-01-15"],
            "out_of_sample": ["2024-01-16", "2024-01-24"],
        },
        "cost_sensitivity_bps": [0.0, 20.0, 100.0],
        "strategy": {
            "spec_version": 2,
            "id": "sizing",
            "name": "Sizing",
            "portfolio": {"sizing": sizing},
            "execution_overrides": {"accounting": "weights"},
        },
    });
    if sizing["type"] != "fixed" {
        body["strategy"]["portfolio"]["select"] =
            json!({"type":"rank", "long":{"type":"top_n", "n":2}});
        body["strategy"]["signals"] = json!([{"factor_id": "score", "weight": 1.0}]);
    }
    body
}

fn fixed() -> Value {
    request(json!({"type":"fixed", "weights":{(A):0.6,(B):0.4}}))
}

#[tokio::test]
async fn rejects_invalid_sizing_before_data_or_oos_accounting() {
    let mut fixture = Fixture::new();
    let mut conflicting = fixed();
    conflicting["strategy"]["portfolio"]["select"] =
        json!({"type":"rank", "long":{"type":"top_n", "n":2}});
    fixture
        .assert_rejected(&conflicting, "omitting portfolio.select")
        .await;
    fixture
        .assert_rejected(
            &request(json!({"type":"fixed", "weights":{}})),
            "weights must be nonempty",
        )
        .await;

    for (sizing, error) in [
        (json!({"type":"risk_parity","window":"0"}), "sizing.window"),
        (
            json!({"type":"vol_target","annual":0.0,"window":"20"}),
            "sizing.annual",
        ),
        (
            json!({"type":"vol_target","annual":0.1,"window":"4h"}),
            "sizing.window",
        ),
        (
            json!({"type":"atr_risk","risk_per_trade":-0.01,"stop_atr":2.0,"atr_window":"20"}),
            "sizing.risk_per_trade",
        ),
        (
            json!({"type":"atr_risk","risk_per_trade":0.01,"stop_atr":0.0,"atr_window":"20"}),
            "sizing.stop_atr",
        ),
        (
            json!({"type":"atr_risk","risk_per_trade":0.01,"stop_atr":2.0,"atr_window":"bad"}),
            "sizing.atr_window",
        ),
    ] {
        fixture.assert_rejected(&request(sizing), error).await;
    }
    let mut missing_select = request(json!({"type":"equal"}));
    missing_select["strategy"]["portfolio"]
        .as_object_mut()
        .unwrap()
        .remove("select");
    fixture
        .assert_rejected(&missing_select, "requires select")
        .await;

    let mut empty_signals = request(json!({"type":"equal"}));
    empty_signals["strategy"]["signals"] = json!([]);
    fixture
        .assert_rejected(&empty_signals, "must specify at least one signal")
        .await;
    empty_signals["strategy"]
        .as_object_mut()
        .unwrap()
        .remove("signals");
    fixture
        .assert_rejected(&empty_signals, "must specify at least one signal")
        .await;

    // The benchmark is always injected into the panel. The static universe must still reject it.
    let mut outside_static = request(json!({"type":"fixed","weights":{(BENCH):1.0}}));
    outside_static["strategy"]["signals"] = json!([{"factor_id":"unregistered","weight":1.0}]);
    fixture
        .assert_rejected(&outside_static, "absent from the static universe")
        .await;
    assert!(!fixture.dir.0.join("reads.jsonl").exists());

    // A symbol listed in the static universe can be absent from the built panel.
    let missing_panel = request(json!({"type":"fixed","weights":{(MISSING):1.0}}));
    fixture
        .assert_rejected(&missing_panel, "absent from the market panel")
        .await;
    assert!(fixture.dir.0.join("reads.jsonl").exists());

    let summary: BacktestRunSummary = fixture
        .request(RUNS, Some(&fixed()), StatusCode::CREATED)
        .await;
    assert_eq!(summary.snooping_guard.oos_access_count, 1);
    assert_eq!(fixture.state.store.list_runs().unwrap().len(), 1);
}

#[tokio::test]
async fn previews_and_persists_new_sizing_rules_with_single_warnings() {
    let mut fixture = Fixture::new();
    fixture.register_score();
    let mut filtered_fixed = fixed();
    filtered_fixed["strategy"]["signals"] = json!([]);
    filtered_fixed["strategy"]["portfolio"]["filters"] = json!(["close > 90"]);
    for (index, (request, warning)) in [
        (fixed(), None),
        (filtered_fixed, Some("fixed sizing")),
        (
            request(json!({"type":"risk_parity","cov":"full","window":"12"})),
            Some("risk_parity full"),
        ),
        (request(json!({"type":"risk_parity","window":"12"})), None),
        (
            request(json!({"type":"vol_target","annual":0.1,"window":"4"})),
            Some("vol_target"),
        ),
        (
            request(
                json!({"type":"atr_risk","risk_per_trade":0.01,"stop_atr":2.0,"atr_window":"3"}),
            ),
            Some("atr_risk"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let preview_json: Value = fixture
            .request(PREVIEW, Some(&request), StatusCode::OK)
            .await;
        let preview: BacktestPreview = serde_json::from_value(preview_json.clone()).unwrap();
        assert_eq!(preview.equity_curve.len(), 24);
        assert_eq!(preview.summary.snooping_guard.oos_access_count, 0);
        assert_eq!(fixture.state.store.list_runs().unwrap().len(), index);

        let run_json: Value = fixture
            .request(RUNS, Some(&request), StatusCode::CREATED)
            .await;
        let run: BacktestRunSummary = serde_json::from_value(run_json.clone()).unwrap();
        assert_eq!(run.snooping_guard.oos_access_count, index as u64 + 1);
        assert_eq!(run.cost_sensitivity.len(), 3);
        assert_eq!(
            run.snooping_guard.compliance_warnings,
            preview.summary.snooping_guard.compliance_warnings,
        );
        let messages = &run.snooping_guard.compliance_warnings;
        assert_eq!(
            messages.len(),
            usize::from(warning.is_some()),
            "{messages:?}"
        );
        if let Some(prefix) = warning {
            assert!(messages[0].starts_with(prefix), "{messages:?}");
        }
        let stored = fixture.state.store.get_run(&run.run_id).unwrap().unwrap();
        assert_eq!(
            stored.snooping_guard.oos_access_count,
            run.snooping_guard.oos_access_count
        );
        let trades_uri = format!("{RUNS}/{}/trades", run.run_id);
        let trades: Vec<TradeRecord> = fixture.request(&trades_uri, None, StatusCode::OK).await;
        assert!(!trades.is_empty());
        if index < 2 {
            assert_eq!(preview_json["summary"]["spec"]["signals"], json!([]));
            assert_eq!(run_json["spec"]["signals"], json!([]));
        }
        if request["strategy"]["portfolio"]["sizing"] == json!({"type":"risk_parity","window":"12"})
        {
            assert_eq!(run_json["spec"]["portfolio"]["sizing"]["cov"], "diag");
        }
        if index == 0 {
            assert_eq!(
                (trades[0].symbol.as_str(), trades[0].weight_after),
                (A, 0.6)
            );
            assert_eq!(
                (trades[1].symbol.as_str(), trades[1].weight_after),
                (B, 0.4)
            );
        }
    }
}

#[tokio::test]
async fn fixed_budget_loads_group_field_and_limits_turnover_without_select() {
    let mut fixture = Fixture::new();
    let mut request = fixed();
    request["strategy"]["portfolio"]["budget"] = json!({"max_group_weight":{"close":0.30}});
    fixture
        .assert_rejected(&request, "'close' must be a categorical field")
        .await;
    assert!(!fixture.dir.0.join("reads.jsonl").exists());

    request["strategy"]["portfolio"]["budget"] =
        json!({"max_group_weight":{"sector":0.30},"max_turnover":0.20});
    let preview: BacktestPreview = fixture
        .request(PREVIEW, Some(&request), StatusCode::OK)
        .await;
    assert_eq!(preview.summary.snooping_guard.oos_access_count, 0);
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    // The initial order is limited by turnover, then the full 0.30 group allocation is reached.
    assert!((preview.equity_curve[1].gross_exposure - 0.20).abs() < 1e-12);
    assert!((preview.equity_curve[2].gross_exposure - 0.30).abs() < 1e-12);
    let run: BacktestRunSummary = fixture
        .request(RUNS, Some(&request), StatusCode::CREATED)
        .await;
    assert_eq!(run.snooping_guard.oos_access_count, 1);
    assert_eq!(run.cost_sensitivity.len(), 3);
    assert!(run.snooping_guard.compliance_warnings.is_empty());
    let reads = fs::read_to_string(fixture.dir.0.join("reads.jsonl")).unwrap();
    assert!(!reads.is_empty());
    for line in reads.lines() {
        let read: Value = serde_json::from_str(line).unwrap();
        assert!(
            read["fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "sector"),
            "{read}"
        );
    }
}

#[tokio::test]
async fn fixed_with_signals_respects_share_account_shortability() {
    let mut fixture = Fixture::new();
    fixture.register_score();
    let mut fixed = request(json!({"type":"fixed","weights":{(A):0.4,(B):-0.2}}));
    fixed["strategy"]["execution_overrides"] = json!({});
    fixed["strategy"]["signals"] = json!([{"factor_id":"score","weight":1.0}]);
    let run: BacktestRunSummary = fixture
        .request(RUNS, Some(&fixed), StatusCode::CREATED)
        .await;
    assert_eq!(run.execution.accounting, Some(AccountingMode::Shares));
    assert_eq!(run.spec.signals.len(), 1);
    let warnings = &run.snooping_guard.compliance_warnings;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("US:BBB") && warnings[0].contains("shortable = false"));
    let trades_uri = format!("{RUNS}/{}/trades", run.run_id);
    let trades: Vec<TradeRecord> = fixture.request(&trades_uri, None, StatusCode::OK).await;
    assert!(!trades.is_empty());
    assert!(trades.iter().all(|trade| trade.symbol == A));
}

#[test]
fn wilder_atr_is_a_dsl_function() {
    assert!(qb_dsl::analyze("atr(20)").is_ok());
}
