#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::{Datelike, Days, NaiveDate};
use qb_data::SourceEntry;
use qb_schema::{BacktestRunSummary, DsrReport, EquityPoint, RunPurpose, Timeframe, bars_per_year};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf,
    sync::Arc,
};

const DAILY_IS: [&str; 2] = ["2024-02-05", "2024-04-05"];
const DAILY_OOS: [&str; 2] = ["2024-04-08", "2024-06-14"];
const WEEKLY_IS: [&str; 2] = ["2024-01-01", "2024-09-01"];
const WEEKLY_OOS: [&str; 2] = ["2024-09-02", "2025-05-11"];
const WEEKLY_ANNUALIZER: f64 = 61.0;
const SYMBOLS: [&str; 4] = ["US:A", "US:B", "US:C", "US:SPY"];
const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    state: Arc<EngineState>,
    app: Router,
    _workspace: Workspace,
}

impl Fixture {
    fn new() -> Self {
        let workspace =
            Workspace(std::env::temp_dir().join(format!("qb-dsr-{}", uuid::Uuid::new_v4())));
        let root = &workspace.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'DSR test'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            "[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B', 'US:C', 'US:SPY']\n",
        ).unwrap();
        let adapter = root.join("adapter");
        fs::write(
            &adapter,
            r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            file="$3/bars-$end.arrow"
            if [ ! -f "$file" ]; then file="$3/bars.arrow"; fi
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$file"
            ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();

        let instruments = SYMBOLS.map(|symbol| {
            json!({
                "symbol": symbol, "start": "2024-01-01", "end": "2025-05-30"
            })
        });
        for (file, result) in [
            ("instruments.json", json!(instruments)),
            (
                "description.json",
                json!({
                    "market": "US", "frequency": "1d", "timezone": "America/New_York",
                    "currency": "USD", "adjustment": "raw", "fields": FIELDS,
                    "natural_order": "by_time"
                }),
            ),
        ] {
            fs::write(
                root.join(file),
                format!("{}\n", json!({"ok": true, "result": result})),
            )
            .unwrap();
        }
        write_prices(root);
        fs::write(
            root.join("factor.csv"),
            "date,symbol,value\n2024-02-05,US:A,1\n2024-02-05,US:B,2\n2024-02-05,US:C,3\n2024-02-05,US:SPY,4\n",
        )
        .unwrap();

        let state = EngineState::load_with_registry(root, &registry).unwrap();
        state
            .data
            .update_registry(|reg| {
                reg.sources.insert(
                    "test".into(),
                    SourceEntry {
                        name: "Test".into(),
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
                        bars_per_year: [(Timeframe::W1, WEEKLY_ANNUALIZER)].into(),
                        adapter_args: Default::default(),
                    },
                );
                Ok(())
            })
            .unwrap();
        Self {
            app: build_router(state.clone()),
            state,
            _workspace: workspace,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let app = self.app.clone().into_service::<Body>();
        let request = request.body(body).unwrap();
        let response = send(app, request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        (status, body)
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.request(Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    async fn post(&self, path: &str, body: Value, expected_status: StatusCode) -> Value {
        let (status, body) = self.request(Method::POST, path, Some(body)).await;
        assert_eq!(status, expected_status, "{path}: {body}");
        body
    }

    async fn backtest(
        &self,
        hypothesis: Option<&str>,
        timeframe: &str,
        cash_rate_annual: f64,
        in_sample: [&str; 2],
        out_of_sample: Option<[&str; 2]>,
    ) -> BacktestRunSummary {
        let mut body = json!({
            "hypothesis_id": hypothesis,
            "source_id": "test",
            "timeframe": timeframe,
            "strategy": {
                "id": "dsr", "name": "DSR",
                "signals": [{"factor_id":"dsl","weight":1.0}],
                "portfolio": {
                    "direction":"long_only", "selection":{"type":"top_n","n":1},
                    "weighting":"equal", "rebalance":"daily", "max_position_weight":0.8,
                    "filters":["let threshold = 0; close > threshold"]
                },
                "execution_overrides": {"cash_rate_annual": cash_rate_annual}
            },
            "window": {"in_sample":in_sample},
            "cost_sensitivity_bps": []
        });
        if let Some(oos) = out_of_sample {
            body["window"]["out_of_sample"] = json!(oos);
        }
        serde_json::from_value(self.post("/api/v1/runs", body, StatusCode::CREATED).await).unwrap()
    }

    async fn dsr(&self, run: &BacktestRunSummary, segment: &str) -> Value {
        self.get(&format!("/api/v1/runs/{}/dsr{segment}", run.run_id))
            .await
    }
}

async fn send(
    mut app: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| app.poll_ready(cx)).await.unwrap();
    app.call(request).await.unwrap()
}

#[tokio::test]
async fn run_dsr_counts_inline_rule_parameters_from_the_saved_strategy() {
    let fixture = Fixture::new();
    let body = json!({
        "source_id":"test",
        "strategy":{
            "spec_version":2,"id":"inline-dsr","name":"Inline DSR",
            "portfolio":{
                "filters":["close > 0"],
                "sizing":{"type":"fixed","weights":{"US:A":0.4}},
                "budget":{"gross_max":1.0},
                "select":{
                    "type":"rule",
                    "entry_long":{"when":"let floor = 1; close > floor + floor and not false",
                                  "order":{"type":"stop","price":"ref('US:SPY', close) * 0.7"}},
                    "entry_short":{"when":"close < 3","order":{"type":"limit","price":"close * 1.1"}},
                    "exit_long":{"when":"pos.return < -.1","order":{"type":"stop","price":"pos.avg_price * .9"}},
                    "exit_short":{"when":"pos.bars_held > 3","order":{"type":"limit","price":"pos.avg_price * .8"}}
                },
                "overlay":[{"when":"portfolio.drawdown > .05 and portfolio.ret(\"20d\") < 0","exposure":0.5}],
                "scale":[
                    {"when":"pos.bars_held > 3","action":{"type":"add_units","units":1,"max_units":2.5},
                     "once":true,"order":{"type":"limit","price":"pos.avg_price * 1.1"}},
                    {"when":"pos.mfe > .1 and not false","action":{"type":"reduce","fraction":0.5},
                     "once":false,"order":{"type":"stop","price":"pos.peak_price * .96"}}
                ],
                "exit":[
                    {"type":"signal","when":"pos.return < -.1","action":{"type":"reduce","fraction":0.25},
                     "order":{"type":"stop","price":"close * .99"},"cooldown":{"type":"bars","n":2}},
                    {"type":"order","when":"pos.units >= 1","action":{"type":"close"},
                     "order":{"type":"stop","price":"pos.peak_price - 2 * atr(\"5d\")"},"cooldown":{"type":"bars","n":3}}
                ]
            },
            "execution_overrides":{
                "accounting":"shares",
                "account":{"initial_capital":1000,"initial_margin_rate":0.5,"maintenance_margin_rate":0.25}
            }
        },
        "window":{"in_sample":DAILY_IS},
        "cost_sensitivity_bps":[]
    });
    let run: BacktestRunSummary = serde_json::from_value(
        fixture.post("/api/v1/runs", body, StatusCode::CREATED).await,
    ).unwrap();
    let report: DsrReport = serde_json::from_value(fixture.dsr(&run, "").await).unwrap();
    assert_eq!(report.run_id, run.run_id);
    assert!(report.bars >= 30);
    let base = 1 + 1 + 1; // Filter threshold, fixed weight, gross cap.
    let select = (1 + 1) + (1 + 1) + (1 + 1) + (1 + 1); // Each when and price, in clause order.
    let overlay = 3 + 1; // Two thresholds, one quoted duration, one exposure.
    let scale = (1 + 1 + 2) + (1 + 1 + 1); // When, price, then units/max_units or fraction.
    let exit = (1 + 1 + 2) + (1 + 2 + 1); // Signal with fraction/cooldown, then trailing stop with cooldown.
    assert_eq!(report.param_count, base + select + overlay + scale + exit);
}

fn write_prices(root: &std::path::Path) {
    let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
    let mut symbols = Vec::new();
    let mut dates = Vec::new();
    let mut closes = Vec::new();
    let mut prices = [100.0, 110.0, 120.0, 130.0];
    let end = NaiveDate::from_ymd_opt(2025, 5, 11).unwrap();
    for day in 0..=(end - start).num_days() as u64 {
        let date = start.checked_add_days(Days::new(day)).unwrap();
        if date.weekday().number_from_monday() > 5 {
            continue;
        }
        for (index, &symbol) in SYMBOLS.iter().enumerate() {
            let step = (day as f64 * 0.37 + index as f64).sin();
            prices[index] *= 1.001 + 0.012 * step;
            symbols.push(symbol);
            dates.push(date.to_epoch_days());
            closes.push(prices[index]);
        }
    }
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", DataType::Date32, false),
    ];
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from(symbols)),
        Arc::new(Date32Array::from(dates.clone())),
    ];
    for field in FIELDS {
        fields.push(Field::new(field, DataType::Float64, false));
        columns.push(Arc::new(Float64Array::from_iter_values(closes.iter().map(
            |price| match field {
                "high" => price * 1.02,
                "low" => price * 0.98,
                "volume" => 1_000_000.0,
                _ => *price,
            },
        ))));
    }
    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
    let write = |name: &str, batch: &RecordBatch| {
        let file = fs::File::create(root.join(name)).unwrap();
        let mut stream = StreamWriter::try_new(file, &batch.schema()).unwrap();
        stream.write(batch).unwrap();
        stream.finish().unwrap();
    };
    write("bars.arrow", &batch);
    for end in ["2024-03-15", DAILY_IS[1], DAILY_OOS[1]] {
        let end_day = NaiveDate::parse_from_str(end, "%Y-%m-%d")
            .unwrap()
            .to_epoch_days();
        let len = dates.partition_point(|&day| day <= end_day);
        write(&format!("bars-{end}.arrow"), &batch.slice(0, len));
    }
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "{actual:.16} vs {expected:.16}"
    );
}

fn return_count(curve: &[EquityPoint], window: [&str; 2]) -> usize {
    curve
        .iter()
        .skip(1) // Only the very first NAV has no preceding return base.
        .filter(|point| (window[0]..=window[1]).contains(&point.date.as_str()))
        .count()
}

#[tokio::test]
async fn dsr_matches_segment_metrics_and_excludes_nonresearch_trials() {
    let fixture = Fixture::new();
    for (id, family) in [
        ("daily", "momentum"),
        ("weekly", "momentum"),
        ("other", "independent"),
    ] {
        fixture
            .post(
                "/api/v1/hypotheses",
                json!({
                    "id":id, "title":id, "statement":"A testable statement", "family":family
                }),
                StatusCode::CREATED,
            )
            .await;
    }
    let expression = "let w = 2; ts_mean(close, w) + ts_std(close, w)";
    for (id, source) in [
        ("dsl", json!({"type":"dsl","expression":expression})),
        ("artifact", json!({"type":"artifact","path":"factor.csv"})),
    ] {
        fixture
            .post(
                "/api/v1/factors",
                json!({"id":id,"name":id,"source":source}),
                StatusCode::CREATED,
            )
            .await;
    }

    let daily = fixture
        .backtest(Some("daily"), "1d", 0.12, DAILY_IS, Some(DAILY_OOS))
        .await;
    let weekly = fixture
        .backtest(Some("weekly"), "1w", -0.08, WEEKLY_IS, Some(WEEKLY_OOS))
        .await;
    let human = fixture.backtest(None, "1d", 0.03, DAILY_IS, None).await;
    assert_eq!(daily.purpose, Some(RunPurpose::Research));
    assert_eq!(weekly.timeframe, Some(Timeframe::W1));

    for (factor, hypothesis) in [("dsl", "daily"), ("artifact", "other")] {
        fixture
            .post(
                &format!("/api/v1/factors/{factor}/evaluate"),
                json!({
                    "hypothesis_id":hypothesis, "source_id":"test", "window":DAILY_IS,
                    "forward_days":2, "quantiles":2
                }),
                StatusCode::OK,
            )
            .await;
    }
    let evaluations = fixture.get("/api/v1/factor-evals").await;
    let evaluations = evaluations.as_array().unwrap();
    let dsl_eval = evaluations
        .iter()
        .find(|record| record["factor_id"] == "dsl")
        .unwrap();
    let literal_count = qb_dsl::analyze(expression).unwrap().literal_count;
    assert_eq!(literal_count, 1);
    assert_eq!(dsl_eval["param_count"], literal_count);
    assert!(
        evaluations
            .iter()
            .find(|record| record["factor_id"] == "artifact")
            .unwrap()
            .get("param_count")
            .is_none()
    );

    let store = &fixture.state.store;
    let daily_curve = store.get_equity_curve(&daily.run_id).unwrap();
    let weekly_curve = store.get_equity_curve(&weekly.run_id).unwrap();
    let mut legacy = weekly.clone();
    legacy.run_id = "legacy_research".into();
    legacy.purpose = None;
    store.save_run(&legacy, &weekly_curve, &[]).unwrap();
    for (id, purpose, rate) in [
        ("replay", RunPurpose::Replay, 0.8),
        ("robustness", RunPurpose::Robustness, -0.6),
    ] {
        let mut excluded = daily.clone();
        excluded.run_id = id.into();
        excluded.purpose = Some(purpose);
        excluded.execution.cash_rate_annual = rate;
        store.save_run(&excluded, &daily_curve, &[]).unwrap();
    }
    let mut expected_ids = vec![
        daily.run_id.clone(),
        weekly.run_id.clone(),
        legacy.run_id.clone(),
    ];
    expected_ids.sort();
    assert_eq!(store.list_family_run_ids("momentum").unwrap(), expected_ids);
    let trials = fixture.get("/api/v1/trials").await;
    assert_eq!(trials["total_runs"], 4);
    assert_eq!(trials["total_evals"], 2);
    assert_eq!(trials["total_trials"], 6);

    let daily_annualizer = bars_per_year("US", Timeframe::D1);
    for (query, segment, daily_bars, weekly_bars, daily_sharpe, weekly_sharpe) in [
        (
            "",
            "full",
            daily_curve.len() - 1,
            weekly_curve.len() - 1,
            daily.metrics.full.sharpe,
            weekly.metrics.full.sharpe,
        ),
        (
            "?segment=in_sample",
            "in_sample",
            return_count(&daily_curve, DAILY_IS),
            return_count(&weekly_curve, WEEKLY_IS),
            daily.metrics.in_sample.sharpe,
            weekly.metrics.in_sample.sharpe,
        ),
        (
            "?segment=out_of_sample",
            "out_of_sample",
            return_count(&daily_curve, DAILY_OOS),
            return_count(&weekly_curve, WEEKLY_OOS),
            daily.metrics.out_of_sample.sharpe,
            weekly.metrics.out_of_sample.sharpe,
        ),
    ] {
        let body = fixture.dsr(&daily, query).await;
        assert_eq!(body["segment"], segment);
        assert_eq!(body["variance_source"], "family_runs");
        let report: DsrReport = serde_json::from_value(body).unwrap();
        assert_eq!(report.bars, daily_bars);
        assert_eq!(report.hypothesis_id.as_deref(), Some("daily"));
        assert_eq!(report.family.as_deref(), Some("momentum"));
        assert_eq!(report.family_dsr.n_trials, 4);
        assert_eq!(report.global_dsr.n_trials, 6);
        assert_eq!(report.param_count, 4);

        let daily_sr = daily_sharpe / daily_annualizer.sqrt();
        let weekly_sr = weekly_sharpe / WEEKLY_ANNUALIZER.sqrt();
        assert_close(report.bar_sharpe.unwrap(), daily_sr);
        // Sample variance of [daily, weekly, weekly], one weekly run has legacy NULL purpose.
        let expected_variance = (daily_sr - weekly_sr).powi(2) / 3.0;
        assert!(expected_variance > 0.0);
        assert_close(report.sharpe_variance, expected_variance);
        let weekly_report: DsrReport =
            serde_json::from_value(fixture.dsr(&weekly, query).await).unwrap();
        assert_eq!(weekly_report.bars, weekly_bars);
        assert_close(weekly_report.bar_sharpe.unwrap(), weekly_sr);
        let family = report.family_dsr.dsr.unwrap();
        let global = report.global_dsr.dsr.unwrap();
        assert!(global < family);
        assert_eq!(report.effective_dsr, Some(family.min(global)));
    }
    let explicit_full = fixture.dsr(&daily, "?segment=full").await;
    assert_eq!(explicit_full, fixture.dsr(&daily, "").await);

    let body = fixture.dsr(&human, "").await;
    assert_eq!(body["family_dsr"]["n_trials"], 1);
    assert_eq!(body["family_dsr"]["sr_zero"], 0.0);
    assert_eq!(
        body["family_dsr"]["reason"],
        "run 未关联假设，家族 DSR 退化为 PSR"
    );
    assert_eq!(body["global_dsr"]["n_trials"], 6);
    assert_eq!(body["variance_source"], "fallback_single_trial");
    assert_close(
        body["sharpe_variance"].as_f64().unwrap(),
        1.0 / (body["bars"].as_u64().unwrap() - 1) as f64,
    );
    assert!(body.get("hypothesis_id").is_none());
    assert!(body.get("family").is_none());

    for (path, expected) in [
        (
            format!("/api/v1/runs/{}/dsr?segment=invalid", daily.run_id),
            StatusCode::BAD_REQUEST,
        ),
        ("/api/v1/runs/missing/dsr".into(), StatusCode::NOT_FOUND),
    ] {
        assert_eq!(fixture.request(Method::GET, &path, None).await.0, expected);
    }
}

#[tokio::test]
async fn dsr_omits_undefined_numbers_and_includes_the_first_segment_return_once() {
    let fixture = Fixture::new();
    fixture
        .post(
            "/api/v1/factors",
            json!({
                "id":"dsl", "name":"DSL", "source":{"type":"dsl","expression":"close"}
            }),
            StatusCode::CREATED,
        )
        .await;
    let short = fixture
        .backtest(None, "1d", 0.12, ["2024-02-05", "2024-03-15"], None)
        .await;
    for (query, bars) in [("", 29), ("?segment=out_of_sample", 0)] {
        let body = fixture.dsr(&short, query).await;
        assert_eq!(body["bars"], bars);
        assert_eq!(body["reason"], "样本 bar 数不足 30");
        assert_eq!(body["global_dsr"]["reason"], body["reason"]);
        assert!(
            body["family_dsr"]["reason"]
                .as_str()
                .unwrap()
                .contains("样本 bar 数不足 30")
        );
        for key in ["bar_sharpe", "skewness", "kurtosis", "effective_dsr"] {
            assert!(body.get(key).is_none(), "{key}: {body}");
        }
        for key in ["family_dsr", "global_dsr"] {
            assert!(body[key].get("dsr").is_none(), "{body}");
            assert!(body[key]["sr_zero"].is_number(), "{body}");
        }
        let variance = if bars == 0 { 0.0 } else { 1.0 / 28.0 };
        assert_close(body["sharpe_variance"].as_f64().unwrap(), variance);
    }

    let store = &fixture.state.store;
    let mut curve = store.get_equity_curve(&short.run_id).unwrap();
    let mut previous_bar = curve[0].clone();
    previous_bar.date = "2024-02-02".into();
    previous_bar.equity = 10.0;
    let mut last_bar = curve.last().unwrap().clone();
    last_bar.date = "2024-03-18".into();
    curve.push(last_bar);
    for (index, bar) in curve.iter_mut().enumerate() {
        bar.equity = if index % 2 == 0 { 1.0 } else { -1.0 };
        bar.daily_return = 100.0;
    }
    curve.insert(0, previous_bar);
    let mut insolvent = short;
    insolvent.run_id = "insolvent".into();
    insolvent.window.in_sample[1] = "2024-03-18".into();
    store.save_run(&insolvent, &curve, &[]).unwrap();
    let rf_bar = 1.12_f64.powf(1.0 / bars_per_year("US", Timeframe::D1)) - 1.0;
    // 10 -> 1 gives -0.9, then 15 pairs of -2 and 0 (nonpositive base).
    let mean = -30.9 / 31.0;
    let variance: f64 = (60.81 - 31.0 * mean * mean) / 30.0;
    let expected = (mean - rf_bar) / variance.sqrt();
    let body = fixture.dsr(&insolvent, "?segment=in_sample").await;
    let report: DsrReport = serde_json::from_value(body).unwrap();
    assert_eq!(report.bars, 31);
    assert_close(report.bar_sharpe.unwrap(), expected);

    insolvent.run_id = "insolvent-oos".into();
    insolvent.window.out_of_sample = insolvent.window.in_sample.clone();
    insolvent.window.in_sample = ["2024-02-01".into(), "2024-02-02".into()];
    store.save_run(&insolvent, &curve, &[]).unwrap();
    let body = fixture.dsr(&insolvent, "?segment=out_of_sample").await;
    let report: DsrReport = serde_json::from_value(body).unwrap();
    assert_eq!(report.bars, 31);
    assert_close(report.bar_sharpe.unwrap(), expected);
}
