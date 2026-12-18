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
use qb_schema::{BacktestPreview, BacktestRunSummary};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};

const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";
const SYMBOLS: [&str; 4] = ["US:AAA", "US:BBB", "US:CCC", "US:SPY"];
const DAYS: [u32; 22] = [
    2, 3, 4, 5, 8, 9, 10, 11, 12, 15, 16, 17, 18, 19, 22, 23, 24, 25, 26, 29, 30, 31,
];
const NUMERIC_FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Fixture {
    app: Router,
    state: Arc<EngineState>,
    dir: TestDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TestDir(
            std::env::temp_dir().join(format!("qb-select-budget-{}", uuid::Uuid::new_v4())),
        );
        let root = &dir.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Select and budget'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            "[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:AAA', 'US:BBB', 'US:CCC', 'US:SPY']\n",
        ).unwrap();
        let adapter = root.join("adapter");
        fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*)
            cat "$3/description.json" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            case "$request" in
                *'"sector"'*'"region"'*|*'"region"'*'"sector"'*)
                    printf '%s\n' '{"ok":true,"stream":true}'
                    cat "$3/bars.arrow" ;;
                *)
                    printf '%s\n' '{"ok":false,"error":"expected both categorical fields in projection"}' ;;
            esac ;;
        *)
            printf '%s\n' '{"ok":false,"error":"unsupported fixture operation"}' ;;
    esac
done
"#).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("description.json"),
            format!(
                "{}\n",
                json!({
                    "ok": true, "result": {
                        "market": "US", "frequency": "1d", "timezone": "UTC", "currency": "USD",
                        "adjustment": "split", "natural_order": "by_time",
                        "fields": NUMERIC_FIELDS, "categorical_fields": ["sector", "region"]
                    }
                })
            ),
        )
        .unwrap();
        write_bars(root.join("bars.arrow"));
        let state = EngineState::load_with_registry(root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "categories".into(),
                    SourceEntry {
                        name: "Categorical bars".into(),
                        market: "US".into(),
                        frequency: "1d".into(),
                        timezone: "UTC".into(),
                        currency: "USD".into(),
                        adjustment: "split".into(),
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
        state
            .register_factor(
                serde_json::from_value(json!({
                    "id": "score", "name": "Close", "source": {"type": "dsl", "expression": "close"}
                }))
                .unwrap(),
            )
            .unwrap();
        Self {
            app: build_router(state.clone()),
            state,
            dir,
        }
    }

    async fn post(&mut self, path: &str, body: &Value, status: StatusCode) -> Value {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = exchange(self.app.as_service(), request).await;
        let actual = response.status();
        let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
        assert_eq!(
            actual,
            status,
            "{path}: {}",
            String::from_utf8_lossy(&bytes)
        );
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

fn write_bars(path: PathBuf) {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    let dates = DAYS.into_iter().flat_map(|day| {
        let date = NaiveDate::from_ymd_opt(2024, 1, day).unwrap();
        [(date - epoch).num_days() as i32; SYMBOLS.len()]
    });
    let prices: Vec<_> = (0..DAYS.len())
        .flat_map(|t| (0..SYMBOLS.len()).map(move |s| (100 + s * 30 + (t * (s + 2)) % 7) as f64))
        .collect();
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", DataType::Date32, false),
    ];
    fields.extend(NUMERIC_FIELDS.map(|field| Field::new(field, DataType::Float64, false)));
    fields.extend([
        Field::new("sector", DataType::Utf8, true),
        Field::new("region", DataType::Utf8, false),
    ]);
    let schema = Arc::new(Schema::new(fields));
    let price = Arc::new(Float64Array::from(prices));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from(SYMBOLS.repeat(DAYS.len()))),
        Arc::new(Date32Array::from_iter_values(dates)),
        price.clone(),
        price.clone(),
        price.clone(),
        price,
        Arc::new(Float64Array::from(vec![
            10_000.0;
            DAYS.len() * SYMBOLS.len()
        ])),
        Arc::new(StringArray::from(
            [Some("tech"), Some("tech"), Some("utility"), None].repeat(DAYS.len()),
        )),
        Arc::new(StringArray::from(vec!["NA"; DAYS.len() * SYMBOLS.len()])),
    ];
    let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
    let mut writer = StreamWriter::try_new(fs::File::create(path).unwrap(), &schema).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();
}

fn backtest() -> Value {
    json!({
        "source_id": "categories", "universe_id": "test", "benchmark": "US:SPY",
        "window": {
            "in_sample": ["2024-01-17", "2024-01-23"],
            "out_of_sample": ["2024-01-24", "2024-01-31"]
        },
        "cost_sensitivity_bps": [0, 7, 100],
        "strategy": {
            "spec_version": 2, "id": "select-budget", "name": "Grouped long and short",
            "signals": [{"factor_id": "score", "weight": 1.0}],
            "execution_overrides": {"accounting": "weights"},
            "portfolio": {
                "select": {
                    "type": "rank", "long": {"type": "top_n", "n": 1}, "short": {"type": "top_n", "n": 1},
                    "group_by": "sector", "per_group_n": 1
                },
                "sizing": {"type": "equal"},
                "budget": {
                    "gross_max": 0.8, "net_max": 0.2,
                    "target_vol": {"annual": 0.12, "window": "10", "max_leverage": 1.5},
                    "max_group_weight": {"sector": 0.3, "region": 0.5}, "max_turnover": 0.2
                }
            }
        }
    })
}

#[tokio::test]
async fn invalid_rank_and_budget_configs_fail_before_loading_factors_or_counting_oos() {
    let mut fixture = Fixture::new();
    let base = backtest();
    let mut invalid = Vec::new();
    for (field, value, error) in [
        (
            "long",
            json!({"type": "match_long"}),
            "only valid for select.short",
        ),
        ("group_by", json!("close"), "categorical field"),
        ("per_group_n", Value::Null, "provided together"),
        (
            "long",
            json!({"type": "top_n_buffer", "entry_n": 1, "keep_n": 2}),
            "group_by cannot",
        ),
        (
            "short",
            json!({"type": "top_n_buffer", "entry_n": 1, "keep_n": 2}),
            "group_by cannot",
        ),
        ("short", json!({"type": "match_long"}), "group_by cannot"),
    ] {
        let mut request = base.clone();
        request["strategy"]["portfolio"]["select"][field] = value;
        invalid.push((request, error));
    }
    for (field, value, error) in [
        (
            "max_group_weight",
            json!({"close": 0.2}),
            "categorical field",
        ),
        ("net_min", json!(0.3), "net_min"),
    ] {
        let mut request = base.clone();
        request["strategy"]["portfolio"]["budget"][field] = value;
        invalid.push((request, error));
    }
    let mut v1 = base.clone();
    v1["strategy"]
        .as_object_mut()
        .unwrap()
        .remove("spec_version");
    v1["strategy"]["portfolio"] = json!({
        "direction": "long_only", "selection": {"type": "top_n", "n": 1},
        "weighting": "equal", "rebalance": "daily"
    });
    for (value, error) in [
        (json!({"accounting": "shares"}), "accounting=shares"),
        (
            json!({"accounting": "weights", "account": {"initial_capital": 1000}}),
            "accounting=weights",
        ),
    ] {
        let mut request = v1.clone();
        request["strategy"]["execution_overrides"] = value;
        invalid.push((request, error));
    }
    v1["strategy"]["portfolio"]["selection"] = json!({"type": "match_long"});
    invalid.push((v1, "only valid for select.short"));
    for (mut request, error) in invalid {
        request["strategy"]["signals"][0]["factor_id"] = json!("unregistered");
        for path in [RUNS, PREVIEW] {
            let result = fixture.post(path, &request, StatusCode::BAD_REQUEST).await;
            assert!(
                result["error"].as_str().unwrap().contains(error),
                "{path} {result}"
            );
        }
    }
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    assert!(!fixture.dir.0.join("reads.jsonl").exists());
    let run: BacktestRunSummary =
        serde_json::from_value(fixture.post(RUNS, &base, StatusCode::CREATED).await).unwrap();
    assert_eq!(run.snooping_guard.oos_access_count, 1);
}

#[tokio::test]
async fn grouped_rank_and_five_step_budget_work_in_preview_and_saved_runs() {
    let mut fixture = Fixture::new();
    let request = backtest();
    let preview: BacktestPreview =
        serde_json::from_value(fixture.post(PREVIEW, &request, StatusCode::OK).await).unwrap();
    assert_eq!(preview.summary.snooping_guard.oos_access_count, 0);
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    assert!((preview.equity_curve[1].gross_exposure - 0.2).abs() < 1e-12);
    let run: BacktestRunSummary =
        serde_json::from_value(fixture.post(RUNS, &request, StatusCode::CREATED).await).unwrap();
    assert_eq!(run.snooping_guard.oos_access_count, 1);
    for summary in [&preview.summary, &run] {
        assert_eq!(summary.cost_sensitivity.len(), 3);
        assert_eq!(
            summary.snooping_guard.compliance_warnings,
            [
                "select.group_by skipped 10 candidates with missing categories across 10 decision bars",
            ]
        );
    }
    let stored = fixture.state.store.get_run(&run.run_id).unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&stored).unwrap(),
        serde_json::to_value(&run).unwrap()
    );
    let reads = fs::read_to_string(fixture.dir.0.join("reads.jsonl")).unwrap();
    assert!(!reads.is_empty());
    for line in reads.lines() {
        let read: Value = serde_json::from_str(line).unwrap();
        let fields = read["fields"].as_array().unwrap();
        for field in ["sector", "region"] {
            assert_eq!(
                fields.iter().filter(|&value| value == field).count(),
                1,
                "{line}"
            );
        }
    }
}
