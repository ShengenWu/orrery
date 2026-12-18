#![cfg(unix)]

use std::{
    fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc, time::Duration,
};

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
use qb_schema::{
    AccountingMode, Actor, BacktestPreview, BacktestRunSummary, EquityPoint, HypothesisStatus,
    RunPurpose, TradeRecord, TradeSide,
};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const A: &str = "US:A";
const REFERENCE: &str = "US:REFERENCE";
const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";
const HYPOTHESES: &str = "/api/v1/hypotheses";
const STUDY: &str = "turtle-study";

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    app: Router,
    state: Arc<EngineState>,
    dir: TestDir,
}

impl Fixture {
    fn new() -> Self {
        let dir =
            TestDir(std::env::temp_dir().join(format!("qb-select-rule-{}", uuid::Uuid::new_v4())));
        let root = &dir.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Select rule tests'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!("[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['{A}']\n"),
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
            attempts=0
            while [ -f "$3/block-read" ] && [ "$attempts" -lt 100 ]; do
                sleep 0.05
                attempts=$((attempts + 1))
            done
            if [ -f "$3/fail-read" ]; then
                printf '%s\n' '{"ok":false,"error":"select-rule fixture rejected read"}'
                continue
            fi
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/prices.arrow" ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();

        let fields = ["open", "high", "low", "close", "volume", "trigger_offset"];
        let description_fields: Vec<_> = fields.into_iter().chain(["weekly_gate"]).collect();
        for (name, result) in [
            (
                "description.json",
                json!({
                    "market": "US", "frequency": "1d", "timezone": "America/New_York",
                    "currency": "USD", "adjustment": "raw",
                    "fields": description_fields,
                    "natural_order": "by_time", "memberships": [], "categorical_fields": ["sector"],
                }),
            ),
            (
                "instruments.json",
                json!([A, REFERENCE].map(|symbol| json!({
                    "symbol": symbol, "start": "2024-01-01", "end": "2024-02-29",
                }))),
            ),
        ] {
            fs::write(
                root.join(name),
                format!("{}\n", json!({"ok": true, "result": result})),
            )
            .unwrap();
        }

        let mut columns = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", DataType::Date32, false),
        ];
        columns.extend(fields.map(|field| Field::new(field, DataType::Float64, false)));
        columns.push(Field::new("weekly_gate", DataType::Float64, false));
        columns.push(Field::new("sector", DataType::Utf8, false));
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let start = (NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() - epoch).num_days() as i32;
        let prices: Vec<_> = (0..60)
            .flat_map(|t| {
                let bar = match t {
                    0..20 => [100.0, 102.0, 98.0, 100.0, 100_000.0, 0.0],
                    20 => [100.0, 104.0, 100.0, 103.0, 100_000.0, 2.0],
                    21 => [108.0, 109.0, 107.0, 108.0, 100_000.0, 500.0],
                    22 => [100.0, 101.0, 95.0, 97.0, 100_000.0, 0.0],
                    _ => [96.0, 99.0, 95.0, 97.0, 100_000.0, 0.0],
                };
                [bar, [50.0, 51.0, 49.0, 50.0, 100_000.0, 0.0]]
            })
            .collect();
        let mut arrays: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from([A, REFERENCE].repeat(60))),
            Arc::new(Date32Array::from_iter_values(
                (start..start + 60).flat_map(|t| [t; 2]),
            )),
        ];
        for i in 0..fields.len() {
            arrays.push(Arc::new(Float64Array::from_iter_values(
                prices.iter().map(|row| row[i]),
            )));
        }
        arrays.push(Arc::new(Float64Array::from(vec![0.0; prices.len()])));
        arrays.push(Arc::new(StringArray::from(
            ["stock", "reference"].repeat(60),
        )));
        let schema = Arc::new(Schema::new(columns));
        let batch = RecordBatch::try_new(schema.clone(), arrays).unwrap();
        let mut writer = StreamWriter::try_new(
            fs::File::create(root.join("prices.arrow")).unwrap(),
            &schema,
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();

        let state = EngineState::load_with_registry(root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "source".into(),
                    SourceEntry {
                        name: "Select rule fixture".into(),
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
        Self {
            app: build_router(state.clone()),
            state,
            dir,
        }
    }

    async fn request<T: DeserializeOwned>(
        &mut self,
        uri: &str,
        body: Option<&Value>,
        expected: StatusCode,
    ) -> T {
        request_as(&mut self.app, uri, body, false, expected).await
    }

    async fn agent<T: DeserializeOwned>(
        &mut self,
        uri: &str,
        body: &Value,
        expected: StatusCode,
    ) -> T {
        request_as(&mut self.app, uri, Some(body), true, expected).await
    }

    async fn create_study(&mut self) {
        self.request::<Value>(
            HYPOTHESES,
            Some(&json!({"id": STUDY, "title": "Turtle", "statement": "Twenty-bar breakouts"})),
            StatusCode::CREATED,
        )
        .await;
    }

    async fn grant(&mut self) {
        self.request::<Value>(
            &format!("{HYPOTHESES}/{STUDY}/oos-grants"),
            Some(&json!({"delta": 1, "reason": "approved"})),
            StatusCode::CREATED,
        )
        .await;
    }

    fn read_log(&self) -> PathBuf {
        self.dir.0.join("reads.jsonl")
    }

    async fn reject(&mut self, mut body: Value, expected: &str) {
        // A missing registered factor makes validation order observable for both endpoints.
        body["strategy"]["signals"] = json!([{"factor_id": "unregistered", "weight": 1.0}]);
        for uri in [RUNS, PREVIEW] {
            let error: Value = self
                .request(uri, Some(&body), StatusCode::BAD_REQUEST)
                .await;
            assert!(
                error["error"].as_str().unwrap().contains(expected),
                "{uri}: {error}"
            );
        }
        assert!(self.state.store.list_runs().unwrap().is_empty());
        assert!(!self.read_log().exists());
    }
}

async fn request_as<T: DeserializeOwned>(
    app: &mut Router,
    uri: &str,
    body: Option<&Value>,
    agent: bool,
    expected: StatusCode,
) -> T {
    let mut request = if body.is_some() {
        Request::post(uri)
    } else {
        Request::get(uri)
    };
    if agent {
        request = request.header("X-QB-Actor", "agent");
    }
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = exchange(app.as_service(), request).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
    assert_eq!(
        status,
        expected,
        "{uri}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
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

fn turtle_request() -> Value {
    json!({
        "source_id": "source", "benchmark": A,
        "window": {
            "in_sample": ["2024-01-01", "2024-01-20"],
            "out_of_sample": ["2024-01-21", "2024-02-29"],
        },
        "strategy": {
            "spec_version": 2, "id": "turtle", "name": "Turtle",
            "portfolio": {
                "select": {
                    "type": "rule",
                    "entry_long": {"when": "close > ts_max(high, 20)[1]", "order": {
                        "type": "stop", "price": "ts_max(high, 20) + trigger_offset + ref('US:REFERENCE', close) - 50",
                    }},
                    "exit_long": {"when": "close < ts_min(low, 10)[1]"},
                },
                "sizing": {"type": "atr_risk", "risk_per_trade": 0.01, "atr_window": "20", "stop_atr": 2.0},
                "budget": {"max_group_weight": {"sector": 0.5}},
            },
            "execution_overrides": {
                "accounting": "shares", "account": {"initial_capital": 80000.0},
                "slippage_bps": 0.0, "spread_bps": 0.0, "signal_lag_bars": 3,
            },
        },
    })
}

#[tokio::test]
async fn select_rule_http_rejects_before_oos_and_previews_and_persists_turtle() {
    let mut fixture = Fixture::new();
    let turtle = turtle_request();
    for (field, value, expected) in [
        (
            "select",
            json!({"type": "rule"}),
            "requires entry_long or entry_short",
        ),
        (
            "select",
            json!({"type": "rule", "entry_long": {"when": "  "}}),
            "entry_long.when must be nonempty",
        ),
        (
            "select",
            json!({"type": "rule", "entry_long": {"when": "1", "order": {"type": "limit", "price": " "}}}),
            "entry_long.order.price must be nonempty",
        ),
        (
            "rebalance_config",
            json!({"schedule": {"type": "every_n_bars", "n": 1}}),
            "cannot use rebalance_config",
        ),
        (
            "sizing",
            json!({"type": "equal"}),
            "requires atr_risk, vol_target, or fixed",
        ),
        (
            "sizing",
            json!({"type": "signal"}),
            "requires atr_risk, vol_target, or fixed",
        ),
        (
            "sizing",
            json!({"type": "inv_vol", "window": "20"}),
            "requires atr_risk, vol_target, or fixed",
        ),
        (
            "sizing",
            json!({"type": "risk_parity", "window": "20"}),
            "requires atr_risk, vol_target, or fixed",
        ),
        (
            "budget",
            json!({"target_vol": {"annual": 0.15, "window": "20", "max_leverage": 2.0}}),
            "cannot use budget.target_vol",
        ),
        (
            "budget",
            json!({"max_turnover": 0.2}),
            "budget.target_vol or budget.max_turnover",
        ),
        (
            "budget",
            json!({"max_group_weight": {"close": 0.5}}),
            "'close' must be a categorical field",
        ),
        ("scale", Value::Null, "scale must be an array"),
        ("exit", Value::Null, "exit must be an array"),
        ("overlay", Value::Null, "overlay must be an array"),
    ] {
        let mut body = turtle.clone();
        body["strategy"]["portfolio"][field] = value;
        fixture.reject(body, expected).await;
    }
    let mut weights = turtle.clone();
    weights["strategy"]["execution_overrides"] = json!({"accounting": "weights"});
    fixture
        .reject(weights, "requires execution.accounting=shares")
        .await;

    let mut rank = turtle.clone();
    rank["strategy"]["portfolio"] = json!({
        "select": {"type": "rank", "long": {"type": "top_n", "n": 1}},
        "sizing": {"type": "fixed", "weights": {(A): 0.1}},
    });
    fixture.reject(rank, "omitting portfolio.select").await;

    for (part, expression, expected) in [
        ("when", "pos.return > 0", "entry_* 不能使用状态变量"),
        ("price", "portfolio.nav > 0", "entry_* 不能使用状态变量"),
        ("when", "close > (", "parse error"),
        (
            "price",
            "intraday('5m', close, 'last')",
            "缺少原生 5m 细粒度数据源",
        ),
    ] {
        let mut body = turtle.clone();
        let entry = &mut body["strategy"]["portfolio"]["select"]["entry_long"];
        if part == "price" {
            entry["order"]["price"] = json!(expression);
        } else {
            entry["when"] = json!(expression);
        }
        fixture.reject(body, expected).await;
    }

    let preview: BacktestPreview = fixture
        .request(PREVIEW, Some(&turtle), StatusCode::OK)
        .await;
    assert_eq!(preview.summary.snooping_guard.oos_access_count, 0);
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    let run: BacktestRunSummary = fixture
        .request(RUNS, Some(&turtle), StatusCode::CREATED)
        .await;
    assert_eq!(run.snooping_guard.oos_access_count, 1);
    assert_eq!(run.execution.accounting, Some(AccountingMode::Shares));
    assert_eq!(run.execution.signal_lag_bars, 1);
    assert!(run.spec.signals.is_empty());
    assert_eq!(fixture.state.store.list_runs().unwrap().len(), 1);
    let equity: Vec<EquityPoint> = fixture
        .request(
            &format!("{RUNS}/{}/equity", run.run_id),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        serde_json::to_value(equity).unwrap(),
        serde_json::to_value(preview.equity_curve).unwrap()
    );
    let trades: Vec<TradeRecord> = fixture
        .request(
            &format!("{RUNS}/{}/trades", run.run_id),
            None,
            StatusCode::OK,
        )
        .await;
    let [entry, exit] = trades.as_slice() else {
        panic!("{trades:?}")
    };
    assert_eq!(
        (
            entry.date.as_str(),
            entry.symbol.as_str(),
            entry.side,
            entry.price,
            entry.reason.as_str()
        ),
        ("2024-01-22", A, TradeSide::Buy, 108.0, "stop")
    );
    assert_eq!(
        (
            exit.date.as_str(),
            exit.symbol.as_str(),
            exit.side,
            exit.price,
            exit.reason.as_str()
        ),
        ("2024-01-24", A, TradeSide::Sell, 96.0, "rule_exit")
    );
    assert!((entry.quantity.unwrap() - 100.0).abs() < 1e-9);
    assert!((exit.quantity.unwrap() + 100.0).abs() < 1e-9);

    let reads = fs::read_to_string(fixture.read_log()).unwrap();
    assert!(
        reads
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|read| {
                let fields = read["fields"].as_array().unwrap();
                fields.iter().any(|field| field == "sector")
                    && fields.iter().any(|field| field == "trigger_offset")
                    && read["symbols"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|symbol| symbol == REFERENCE)
            }),
        "{reads}"
    );
}

#[tokio::test]
async fn select_rule_agent_validates_dependencies_and_spends_each_grant_once() {
    let mut fixture = Fixture::new();
    fixture.create_study().await;
    let mut turtle = turtle_request();
    turtle["hypothesis_id"] = json!(STUDY);
    turtle["strategy"]["portfolio"]["select"]["exit_short"] =
        json!({"when": "tf('1w', ref('US:REFERENCE', weekly_gate)) > 0"});

    fixture.request::<Value>(
        "/api/v1/factors",
        Some(&json!({"id":"rule_signal", "name":"Rule signal", "source":{"type":"dsl", "expression":"close * 0 + 1"}})),
        StatusCode::CREATED,
    ).await;
    turtle["strategy"]["signals"] = json!([{"factor_id": "rule_signal", "weight": 1.0}]);
    assert!(!fixture.read_log().exists());

    for (expression, message) in [
        ("ts_mean(pos.return, 5)", "状态变量不能用于时序/截面/多周期算子中"),
        ("close > (", "parse error"),
        ("ts_max(close, 0)", "ts_max"),
        ("missing_main_field", "has no field missing_main_field"),
        (
            "tf('1w', missing_weekly_field)",
            "has no field missing_weekly_field",
        ),
        ("intraday('5m', close, 'last')", "缺少原生 5m 细粒度数据源"),
    ] {
        let mut invalid = turtle.clone();
        invalid["strategy"]["portfolio"]["select"]["exit_short"]["when"] = json!(expression);
        for uri in [PREVIEW, RUNS] {
            let error: Value = fixture.agent(uri, &invalid, StatusCode::BAD_REQUEST).await;
            assert!(
                error["error"].as_str().unwrap().contains(message),
                "{error}"
            );
        }
    }
    assert!(!fixture.read_log().exists());
    let detail = fixture.state.store.hypothesis_detail(STUDY).unwrap();
    assert_eq!(
        (detail.hypothesis.oos_budget, detail.hypothesis.oos_used),
        (1, 0)
    );

    let preview: BacktestPreview = fixture.agent(PREVIEW, &turtle, StatusCode::OK).await;
    assert_eq!(preview.summary.snooping_guard.oos_access_count, 0);
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    let detail = fixture.state.store.hypothesis_detail(STUDY).unwrap();
    assert_eq!(
        (detail.hypothesis.status, detail.hypothesis.oos_used),
        (HypothesisStatus::Draft, 1)
    );
    let reads = fs::read_to_string(fixture.read_log()).unwrap();
    assert!(
        reads
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|read| {
                read["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|field| field == "weekly_gate")
                    && read["symbols"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|symbol| symbol == REFERENCE)
            }),
        "{reads}"
    );
    let mut uncached = turtle.clone();
    uncached["window"]["out_of_sample"][1] = json!("2024-02-28");
    for request in [&turtle, &uncached] {
        for uri in [PREVIEW, RUNS] {
            fixture
                .agent::<Value>(uri, request, StatusCode::FORBIDDEN)
                .await;
        }
    }
    assert_eq!(fs::read_to_string(fixture.read_log()).unwrap(), reads);

    fixture.grant().await;
    let run: BacktestRunSummary = fixture.agent(RUNS, &turtle, StatusCode::CREATED).await;
    assert_eq!(run.actor, Some(Actor::Agent));
    assert_eq!(run.purpose, Some(RunPurpose::Research));
    assert_eq!(run.hypothesis_id.as_deref(), Some(STUDY));
    assert_eq!(run.snooping_guard.oos_access_count, 1);
    let detail = fixture.state.store.hypothesis_detail(STUDY).unwrap();
    assert_eq!(
        (detail.hypothesis.status, detail.hypothesis.oos_used),
        (HypothesisStatus::Active, 2)
    );
    assert_eq!(detail.run_ids, [run.run_id]);
    let reads = fs::read_to_string(fixture.read_log()).unwrap();
    fixture
        .agent::<Value>(RUNS, &turtle, StatusCode::FORBIDDEN)
        .await;
    assert_eq!(fs::read_to_string(fixture.read_log()).unwrap(), reads);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn select_rule_agent_debits_before_panel_read_and_keeps_charge_on_failure() {
    for uri in [PREVIEW, RUNS] {
        let mut fixture = Fixture::new();
        fixture.create_study().await;
        let mut turtle = turtle_request();
        turtle["hypothesis_id"] = json!(STUDY);
        let gate = fixture.dir.0.join("block-read");
        fs::write(&gate, "").unwrap();
        fs::write(fixture.dir.0.join("fail-read"), "").unwrap();
        let mut app = fixture.app.clone();
        let body = turtle.clone();
        let request = tokio::spawn(async move {
            request_as::<Value>(&mut app, uri, Some(&body), true, StatusCode::BAD_REQUEST).await
        });
        let reached_read = tokio::time::timeout(Duration::from_secs(4), async {
            while !fixture.read_log().exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let used_at_read = fixture
            .state
            .store
            .hypothesis_detail(STUDY)
            .unwrap()
            .hypothesis
            .oos_used;
        fs::remove_file(gate).unwrap();
        let error = request.await.unwrap();
        assert!(reached_read.is_ok(), "{uri}: {error}");
        assert_eq!(used_at_read, 1, "{uri}");
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("select-rule fixture rejected read"),
            "{uri}: {error}"
        );
        let detail = fixture.state.store.hypothesis_detail(STUDY).unwrap();
        assert_eq!(
            (detail.hypothesis.status, detail.hypothesis.oos_used),
            (HypothesisStatus::Draft, 1)
        );
        assert!(fixture.state.store.list_runs().unwrap().is_empty());
        let reads = fs::read_to_string(fixture.read_log()).unwrap();
        fixture
            .agent::<Value>(uri, &turtle, StatusCode::FORBIDDEN)
            .await;
        assert_eq!(fs::read_to_string(fixture.read_log()).unwrap(), reads);
    }
}
