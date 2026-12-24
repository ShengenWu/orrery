#![cfg(unix)]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::{Days, NaiveDate};
use qb_schema::{BacktestRunSummary, EquityPoint, Timeframe};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{fs, future::poll_fn, path::PathBuf, process::Command};

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(app: &Router, path: &str, payload: Option<Value>, expected: StatusCode) -> Value {
    let request = match payload {
        Some(body) => Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => Request::get(path).body(Body::empty()),
    }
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
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4_194_304).await.unwrap();
    assert_eq!(
        status,
        expected,
        "{path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn analytics(app: &Router, run_id: &str, query: &str) -> Value {
    request(
        app,
        &format!("/api/v1/runs/{run_id}/analytics{query}"),
        None,
        StatusCode::OK,
    )
    .await
}

fn near(actual: &Value, expected: f64, tolerance: f64) {
    let value = actual
        .as_f64()
        .unwrap_or_else(|| panic!("expected {expected}, got {actual}"));
    assert!(
        (value - expected).abs() <= tolerance,
        "expected {expected}, got {value}"
    );
}

fn keys(value: &Value, expected: &[&str]) {
    let keys: std::collections::BTreeSet<_> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, expected.iter().copied().collect(), "{value}");
}

fn stored_counters(state: &EngineState) -> (Value, String) {
    let database = state
        .config
        .state_dir_path(&state.workspace_root)
        .join("state.sqlite");
    let output = Command::new("sqlite3").arg("-readonly").arg(database)
        .arg("SELECT * FROM oos_access ORDER BY 1,2,3; SELECT * FROM oos_access_v2 ORDER BY 1,2,3,4;")
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        serde_json::to_value(state.store.trial_counts().unwrap()).unwrap(),
        String::from_utf8(output.stdout).unwrap(),
    )
}

fn point(date: String, equity: f64, benchmark_equity: f64) -> EquityPoint {
    EquityPoint {
        date,
        equity,
        benchmark_equity,
        // Analytics derives intervals from NAV and must ignore this stored value.
        daily_return: 0.0,
        drawdown: 0.0,
        benchmark_drawdown: 0.0,
        gross_exposure: 0.0,
        cash: None,
        margin_used: None,
        net_exposure: None,
    }
}

#[tokio::test]
async fn analytics_matches_backtest_and_independent_nav_calculations() {
    let workspace =
        Workspace(std::env::temp_dir().join(format!("qb-analytics-{}", uuid::Uuid::new_v4())));
    let root = &workspace.0;
    let data = root.join("bars");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        root.join("quant-bench.toml"),
        "[workspace]\nname='Analytics'\ndefault_universe='test'\n",
    )
    .unwrap();
    let registry = root.join("registry.toml");
    fs::write(
        &registry,
        "[universes.test]\nmarket='US'\ntype='static'\nsymbols=['US:A','US:SPY']\n",
    )
    .unwrap();
    let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
    let mut prices = String::from("symbol,ts,open,high,low,close,volume\n");
    for day in 0..70 {
        let date = start + Days::new(day);
        for (symbol, base, swing) in [("US:A", 80.0, 1.3), ("US:SPY", 100.0, 0.7)] {
            let price = base + day as f64 * 0.3 + (day % 5) as f64 * swing;
            prices.push_str(&format!(
                "{symbol},{date},{price},{price},{price},{price},10000\n"
            ));
        }
    }
    fs::write(data.join("prices.csv"), prices).unwrap();
    let state = EngineState::load_with_registry(root, &registry).unwrap();
    let app = build_router(state.clone());
    request(
        &app,
        "/api/v1/sources",
        Some(json!({
            "id":"analytics-prices", "name":"Prices", "market":"US", "frequency":"1d",
            "timezone":"America/New_York", "currency":"USD", "adjustment":"raw",
            "path":data, "adapter":"standard", "layout":"long", "bars_per_year":{"1d":300.0}
        })),
        StatusCode::CREATED,
    )
    .await;
    request(
        &app,
        "/api/v1/factors",
        Some(json!({
            "id":"cheap", "name":"Cheap", "source":{"type":"dsl","expression":"-close"}
        })),
        StatusCode::CREATED,
    )
    .await;
    let summary: BacktestRunSummary = serde_json::from_value(request(&app, "/api/v1/runs", Some(json!({
        "source_id":"analytics-prices", "universe_id":"test", "benchmark":"US:SPY",
        "window":{"in_sample":["2024-01-05","2024-02-04"],"out_of_sample":["2024-02-05","2024-03-05"]},
        "strategy":{
            "id":"analytics", "name":"Analytics",
            "signals":[{"factor_id":"cheap","weight":1.0}],
            "portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},
                         "weighting":"equal","rebalance":"daily","max_position_weight":0.8},
            "execution_overrides":{"cash_rate_annual":0.04}
        },
        "cost_sensitivity_bps":[]
    })), StatusCode::CREATED).await).unwrap();

    let window_bars = state.store.get_equity_curve(&summary.run_id).unwrap().len() - 1;
    assert!(window_bars >= 20);
    let before = stored_counters(&state);
    assert!(
        !before.1.is_empty(),
        "the real OOS backtest must seed the access table"
    );
    let full = analytics(
        &app,
        &summary.run_id,
        &format!("?rolling_bars={window_bars}"),
    )
    .await;
    assert_eq!(full["bars_per_year"], 300.0);
    assert_eq!(full["annualization"], "source_override");
    assert_eq!(full["rf_annual"], 0.04);
    assert!(summary.metrics.full.sharpe.abs() > 1e-3);
    near(
        full["rolling"]["sharpe"]
            .as_array()
            .unwrap()
            .last()
            .unwrap(),
        summary.metrics.full.sharpe,
        1e-9,
    );
    let oos = analytics(&app, &summary.run_id, "?segment=out_of_sample").await;
    assert_eq!(oos["rolling"]["dates"][0], "2024-02-05");
    assert_eq!(oos["rolling_bars"], 150);
    assert_eq!(stored_counters(&state), before);
    assert_eq!(
        state
            .store
            .get_run(&summary.run_id)
            .unwrap()
            .unwrap()
            .snooping_guard
            .oos_access_count,
        summary.snooping_guard.oos_access_count
    );

    let mut hand = summary.clone();
    hand.run_id = "hand-nav".into();
    hand.evidence_sha256 = None;
    hand.source_id = "deleted-source".into();
    hand.execution.cash_rate_annual = 0.0;
    hand.window.in_sample = ["2024-01-25".into(), "2024-01-25".into()];
    hand.window.out_of_sample = ["2024-01-26".into(), "2024-02-14".into()];
    let first = NaiveDate::from_ymd_opt(2024, 1, 25).unwrap();
    let curve: Vec<_> = (0..=20)
        .map(|i| {
            point(
                (first + Days::new(i)).to_string(),
                if i == 1 { 0.8 } else { 1.0 },
                if i == 0 { 1.0 } else { 1.1 },
            )
        })
        .collect();
    state.store.save_run(&hand, &curve, &[]).unwrap();
    let before = stored_counters(&state);
    let result = analytics(&app, &hand.run_id, "?rolling_bars=20").await;
    keys(
        &result,
        &[
            "run_id",
            "segment",
            "bars_per_year",
            "annualization",
            "rf_annual",
            "rolling_bars",
            "monthly_returns",
            "rolling",
            "relative",
            "underwater",
            "warnings",
        ],
    );
    assert_eq!(result["run_id"], hand.run_id);
    assert_eq!(result["segment"], "full");
    assert_eq!(result["bars_per_year"], 252.0);
    assert_eq!(result["annualization"], "fallback");
    assert_eq!(result["rf_annual"], 0.0);
    assert_eq!(result["rolling_bars"], 20);
    assert_eq!(result["warnings"], json!(["annualization_fallback"]));
    let months = result["monthly_returns"].as_array().unwrap();
    assert_eq!(months.len(), 2);
    keys(
        &months[0],
        &[
            "year",
            "month",
            "return",
            "benchmark_return",
            "excess",
            "bars",
            "partial",
        ],
    );
    assert_eq!(months[0]["year"], 2024);
    assert_eq!(months[0]["month"], 1);
    assert_eq!(months[0]["bars"], 7);
    assert_eq!(months[0]["partial"], true);
    near(&months[0]["return"], 0.0, 1e-12);
    near(&months[0]["benchmark_return"], 0.10, 1e-12);
    near(&months[0]["excess"], -0.10, 1e-12);
    assert_eq!(
        months[1],
        json!({"year":2024,"month":2,"return":0.0,"benchmark_return":0.0,"excess":0.0,"bars":14,"partial":true})
    );

    // The 20 strategy returns are −.20, +.25 and eighteen zeros.
    // The active returns are −.30, +.25 and eighteen zeros.
    let strategy_std = ((0.20f64.powi(2) + 0.25f64.powi(2) - 0.05f64.powi(2) / 20.0) / 19.0).sqrt();
    let active_std = ((0.30f64.powi(2) + 0.25f64.powi(2) - 0.05f64.powi(2) / 20.0) / 19.0).sqrt();
    let tracking = active_std * 252.0f64.sqrt();
    let ir = (-0.05 / 20.0 * 252.0) / tracking;
    let rolling = &result["rolling"];
    keys(
        rolling,
        &[
            "dates",
            "sharpe",
            "excess_return",
            "tracking_error",
            "information_ratio",
        ],
    );
    assert_eq!(
        rolling["dates"],
        json!(curve.iter().map(|point| &point.date).collect::<Vec<_>>())
    );
    for name in [
        "sharpe",
        "excess_return",
        "tracking_error",
        "information_ratio",
    ] {
        let values = rolling[name].as_array().unwrap();
        assert_eq!(values.len(), 21);
        assert!(values[..20].iter().all(Value::is_null));
    }
    near(
        &rolling["sharpe"][20],
        (0.05 / 20.0) / strategy_std * 252.0f64.sqrt(),
        1e-12,
    );
    near(&rolling["excess_return"][20], 1.0 / 1.1 - 1.0, 1e-12);
    near(&rolling["tracking_error"][20], tracking, 1e-12);
    near(&rolling["information_ratio"][20], ir, 1e-12);
    let relative = &result["relative"];
    keys(
        relative,
        &[
            "tracking_error",
            "information_ratio",
            "active_return_annual",
        ],
    );
    near(&relative["tracking_error"], tracking, 1e-12);
    near(&relative["information_ratio"], ir, 1e-12);
    near(&relative["active_return_annual"], -0.63, 1e-12);

    let underwater = &result["underwater"];
    keys(
        underwater,
        &[
            "max_duration_bars",
            "max_duration_start",
            "max_duration_end",
            "recovered",
            "current_duration_bars",
            "periods",
        ],
    );
    assert_eq!(underwater["max_duration_bars"], 2);
    assert_eq!(underwater["max_duration_start"], "2024-01-25");
    assert_eq!(underwater["max_duration_end"], "2024-01-27");
    assert_eq!(underwater["current_duration_bars"], 0);
    assert_eq!(underwater["recovered"], true);
    assert_eq!(underwater["periods"].as_array().unwrap().len(), 1);
    let period = &underwater["periods"][0];
    keys(
        period,
        &["start", "trough", "end", "depth", "duration_bars"],
    );
    assert_eq!(period["start"], "2024-01-25");
    assert_eq!(period["trough"], "2024-01-26");
    assert_eq!(period["end"], "2024-01-27");
    assert_eq!(period["duration_bars"], 2);
    near(&period["depth"], -0.2, 1e-12);

    let oos = analytics(&app, &hand.run_id, "?segment=out_of_sample&rolling_bars=20").await;
    assert_eq!(oos["segment"], "out_of_sample");
    assert_eq!(oos["rolling"]["dates"][0], "2024-01-26");
    assert_eq!(oos["monthly_returns"][0]["bars"], 6);
    near(&oos["monthly_returns"][0]["benchmark_return"], 0.10, 1e-12);
    near(&oos["rolling"]["tracking_error"][19], tracking, 1e-12);
    assert_eq!(oos["underwater"]["max_duration_start"], "2024-01-25");

    let thin = analytics(&app, &hand.run_id, "?segment=in_sample").await;
    assert_eq!(thin["segment"], "in_sample");
    assert_eq!(thin["rolling_bars"], 126);
    assert_eq!(
        thin["warnings"],
        json!(["annualization_fallback", "insufficient_bars"])
    );
    assert_eq!(
        thin["rolling"],
        json!({"dates":["2024-01-25"],"sharpe":[null],"excess_return":[null],"tracking_error":[null],"information_ratio":[null]})
    );
    let null_relative =
        json!({"tracking_error":null,"information_ratio":null,"active_return_annual":null});
    assert_eq!(thin["relative"], null_relative);
    assert_eq!(
        thin["underwater"],
        json!({
            "max_duration_bars":null,"max_duration_start":null,"max_duration_end":null,
            "recovered":null,"current_duration_bars":null,"periods":[]
        })
    );
    assert_eq!(
        thin["monthly_returns"],
        json!([{"year":2024,"month":1,"return":null,"benchmark_return":null,"excess":null,"bars":1,"partial":true}])
    );
    assert_eq!(stored_counters(&state), before);

    hand.run_id = "no-benchmark".into();
    hand.source_id = summary.source_id.clone();
    hand.timeframe = Some(Timeframe::H4);
    hand.benchmark.clear();
    hand.window.out_of_sample = Default::default();
    // Seven separate drawdowns, ending with an unrecovered period.
    let mut underwater_curve = curve.clone();
    for (rank, index) in [1, 3, 5, 7, 9, 11, 20].into_iter().enumerate() {
        underwater_curve[index].equity = 0.99 - rank as f64 * 0.01;
    }
    state.store.save_run(&hand, &underwater_curve, &[]).unwrap();
    let no_bench = analytics(&app, &hand.run_id, "").await;
    assert_eq!(no_bench["bars_per_year"], 504.0);
    assert_eq!(no_bench["annualization"], "market_default");
    assert_eq!(no_bench["rolling_bars"], 252);
    assert_eq!(no_bench["warnings"], json!(["no_benchmark"]));
    assert_eq!(no_bench["relative"], null_relative);
    assert_eq!(
        no_bench["underwater"]["periods"].as_array().unwrap().len(),
        5
    );
    near(&no_bench["underwater"]["periods"][0]["depth"], -0.07, 1e-12);
    assert_eq!(no_bench["underwater"]["current_duration_bars"], 1);
    for month in no_bench["monthly_returns"].as_array().unwrap() {
        assert!(month["benchmark_return"].is_null() && month["excess"].is_null());
    }
    let no_bench = analytics(&app, &hand.run_id, "?rolling_bars=20").await;
    assert!(no_bench["rolling"]["sharpe"][20].is_number());
    for name in ["excess_return", "tracking_error", "information_ratio"] {
        assert!(
            no_bench["rolling"][name]
                .as_array()
                .unwrap()
                .iter()
                .all(Value::is_null)
        );
    }

    let missing = request(
        &app,
        "/api/v1/runs/absent/analytics",
        None,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(missing, json!({"error":"run not found"}));
    let unavailable = request(
        &app,
        "/api/v1/runs/no-benchmark/analytics?segment=out_of_sample",
        None,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert_eq!(unavailable["error_code"], "segment_unavailable");
    assert!(unavailable["error"].is_string());
    for query in [
        "rolling_bars=0",
        "rolling_bars=19",
        "rolling_bars=1261",
        "rolling_bars=-1",
        "rolling_bars=x",
        "segment=unknown",
    ] {
        let invalid = request(
            &app,
            &format!("/api/v1/runs/hand-nav/analytics?{query}"),
            None,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(invalid["error_code"], "invalid_request");
        assert!(invalid["error"].is_string());
    }

    hand.run_id = "intraday-nav".into();
    hand.benchmark = "CRYPTO:BTCUSD".into();
    hand.source_id = "deleted-source".into();
    hand.window.in_sample = ["2024-01-31".into(), "2024-01-31".into()];
    hand.window.out_of_sample = ["2024-02-01".into(), "2024-02-01".into()];
    let intraday = [
        point("2024-01-31T20:00:00Z".into(), 1.0, 1.0),
        point("2024-02-01T00:00:00Z".into(), 1.25, 1.25),
        point("2024-02-01T04:00:00Z".into(), 1.0, 1.0),
    ];
    state.store.save_run(&hand, &intraday, &[]).unwrap();
    let intraday = analytics(&app, &hand.run_id, "?segment=out_of_sample").await;
    assert_eq!(intraday["bars_per_year"], 2190.0);
    assert_eq!(intraday["rolling_bars"], 1095);
    assert_eq!(
        intraday["rolling"]["dates"],
        json!(["2024-02-01T00:00:00Z", "2024-02-01T04:00:00Z"])
    );
    assert_eq!(
        intraday["monthly_returns"],
        json!([{
            "year":2024,"month":2,"return":0.0,"benchmark_return":0.0,"excess":0.0,"bars":2,"partial":true
        }])
    );
    assert_eq!(
        intraday["relative"],
        json!({"tracking_error":0.0,"information_ratio":null,"active_return_annual":0.0})
    );
    assert_eq!(intraday["underwater"]["recovered"], false);

    hand.run_id = "non-finite".into();
    hand.benchmark = "US:SPY".into();
    let mut extreme = curve;
    extreme[0].equity = f64::MIN_POSITIVE;
    extreme[1].equity = f64::MAX;
    state.store.save_run(&hand, &extreme, &[]).unwrap();
    let extreme = analytics(&app, &hand.run_id, "?rolling_bars=20").await;
    assert!(extreme["monthly_returns"][0]["return"].is_null());
    assert!(extreme["rolling"]["sharpe"][20].is_null());
    assert!(extreme["rolling"]["excess_return"][20].is_null());
    assert_eq!(extreme["relative"], null_relative);

    for (annualizer, expected) in [(301.0, 151), (4.19, 20)] {
        state
            .data
            .update_registry(|registry| {
                registry
                    .sources
                    .get_mut(&summary.source_id)
                    .unwrap()
                    .bars_per_year
                    .insert(Timeframe::D1, annualizer);
                Ok(())
            })
            .unwrap();
        let default = analytics(&app, &summary.run_id, "").await;
        assert_eq!(default["bars_per_year"], annualizer);
        assert_eq!(default["annualization"], "source_override");
        assert_eq!(default["rolling_bars"], expected);
    }

    // floor(5 * 4.19) is 20, so only that explicit size is permitted.
    let exact = analytics(&app, &summary.run_id, "?rolling_bars=20").await;
    assert_eq!(exact["rolling_bars"], 20);
    let route = format!("/api/v1/runs/{}/analytics", summary.run_id);
    for query in ["?rolling_bars=19", "?rolling_bars=21"] {
        let invalid = request(
            &app,
            &format!("{route}{query}"),
            None,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(invalid["error_code"], "invalid_request");
    }

    state
        .data
        .update_registry(|registry| {
            registry
                .sources
                .get_mut(&summary.source_id)
                .unwrap()
                .bars_per_year
                .insert(Timeframe::D1, 3.99);
            Ok(())
        })
        .unwrap();
    for query in ["", "?rolling_bars=20"] {
        let invalid = request(
            &app,
            &format!("{route}{query}"),
            None,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(invalid["error_code"], "invalid_request");
    }
}
