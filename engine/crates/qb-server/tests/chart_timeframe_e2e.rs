#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::DateTime;
use qb_schema::{BacktestRunSummary, ChartBundle, Timeframe};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf,
    sync::Arc,
};

const START: &str = "2024-01-01";
const END: &str = "2024-01-14";
const SYMBOLS: [&str; 2] = ["CRYPTO:A", "CRYPTO:B"];
const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];

struct Fixture {
    root: PathBuf,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-chart-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Chart'\ndefault_universe = 'pool'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!(
                "[universes.pool]\nmarket = 'CRYPTO'\ntype = 'static'\nsymbols = {SYMBOLS:?}\n"
            ),
        )
        .unwrap();
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        let adapter = root.join("adapter");
        fs::write(
            &adapter,
            r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"symbols":["CRYPTO:B"]'*) cat "$3/b.arrow" ;;
                *) cat "$3/pool.arrow" ;;
            esac
            ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        for (id, frequency, hours) in [
            ("fine", "5m", &[0, 1, 4, 5][..]),
            ("four", "4h", &[0, 4]),
            ("daily", "1d", &[0]),
        ] {
            let dir = root.join(id);
            fs::create_dir(&dir).unwrap();
            let instruments =
                SYMBOLS.map(|symbol| json!({"symbol":symbol, "start":START, "end":END}));
            let description = json!({
                "market":"CRYPTO", "frequency":frequency, "timezone":"UTC",
                "currency":"USD", "adjustment":"raw", "fields":FIELDS, "natural_order":"by_time"
            });
            for (name, value) in [
                ("instruments.json", json!(instruments)),
                ("description.json", description),
            ] {
                fs::write(
                    dir.join(name),
                    format!("{}\n", json!({"ok":true, "result":value})),
                )
                .unwrap();
            }

            let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
                .unwrap()
                .timestamp_millis();
            for (file, members) in [("pool.arrow", &SYMBOLS[..]), ("b.arrow", &SYMBOLS[1..])] {
                let mut dates = Vec::new();
                let mut symbols = Vec::new();
                let mut prices = Vec::new();
                for day in 0..14 {
                    for &hour in hours {
                        for &symbol in members {
                            dates.push(start + (day * 24 + hour) * 3_600_000);
                            symbols.push(symbol);
                            prices.push(
                                100.0
                                    + (day + hour) as f64
                                    + if symbol == "CRYPTO:B" { 20.0 } else { 0.0 },
                            );
                        }
                    }
                }
                let timestamp: ArrayRef = if frequency == "1d" {
                    Arc::new(Date32Array::from_iter_values(
                        dates.iter().map(|ts| (ts / 86_400_000) as i32),
                    ))
                } else {
                    Arc::new(TimestampMillisecondArray::from(dates).with_timezone("UTC"))
                };
                let mut columns: Vec<(&str, ArrayRef)> = vec![
                    ("symbol", Arc::new(StringArray::from(symbols))),
                    ("ts", timestamp),
                ];
                for field in FIELDS {
                    columns.push((field, Arc::new(Float64Array::from(prices.clone()))));
                }
                let batch = RecordBatch::try_from_iter(columns).unwrap();
                let mut writer = StreamWriter::try_new(
                    fs::File::create(dir.join(file)).unwrap(),
                    &batch.schema(),
                )
                .unwrap();
                writer.write(&batch).unwrap();
                writer.finish().unwrap();
            }
            state
                .data
                .update_registry(|registry| {
                    registry.sources.insert(
                        id.into(),
                        serde_json::from_value(json!({
                            "name":id, "market":"CRYPTO", "frequency":frequency, "timezone":"UTC",
                            "path":dir, "adapter":adapter, "currency":"USD", "adjustment":"raw"
                        }))?,
                    );
                    Ok(())
                })
                .unwrap();
        }
        for (id, expression) in [
            ("close", "close"),
            ("rank", "cs_rank(intraday('5m', close, 'mean'))"),
            ("warmup", "ts_mean(intraday('5m', close, 'mean'), 2)"),
            ("daily_warmup", "ts_mean(close, 2)"),
            (
                "daily_gaps",
                "where(close == 124, log(0), where(close == 126, close * 1e308, where(close == 128, -close * 1e308, close)))",
            ),
        ] {
            state
                .register_factor(
                    serde_json::from_value(json!({
                        "id":id, "name":id, "source":{"type":"dsl", "expression":expression}
                    }))
                    .unwrap(),
                )
                .unwrap();
        }
        Self {
            root,
            app: build_router(state),
        }
    }

    async fn request(&self, path: &str, payload: Option<Value>, expected: StatusCode) -> Value {
        let request = match payload {
            Some(payload) => Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string())),
            None => Request::get(path).body(Body::empty()),
        }
        .unwrap();
        let response = send(self.app.clone().into_service(), request).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(
            status,
            expected,
            "{path}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }

    async fn chart(&self, query: &str) -> ChartBundle {
        serde_json::from_value(
            self.request(
                &format!("/api/v1/chart/CRYPTO:B?{query}"),
                None,
                StatusCode::OK,
            )
            .await,
        )
        .unwrap()
    }
}

async fn send(
    mut service: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
    service.call(request).await.unwrap()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn explicit_period_resamples_candles_and_rejects_finer_periods() {
    let fixture = Fixture::new();
    // The fixture ends at 05:00, leaving the last target bucket incomplete.
    for (timeframe, count) in [("4h", 27), ("1d", 13), ("1w", 1)] {
        let chart = fixture
            .chart(&format!("source=fine&timeframe={timeframe}"))
            .await;
        assert_eq!(chart.frequency, timeframe);
        assert_eq!(chart.candles.len(), count);
        assert_eq!(chart.candles[0].open, 120.0);
    }
    let four = fixture.chart("source=four").await;
    let same = fixture.chart("source=four&timeframe=4h").await;
    assert_eq!(
        serde_json::to_value(same).unwrap(),
        serde_json::to_value(four).unwrap()
    );
    fixture
        .request(
            "/api/v1/chart/CRYPTO:B?source=daily&timeframe=4h",
            None,
            StatusCode::BAD_REQUEST,
        )
        .await;
}

#[tokio::test]
async fn intraday_factor_uses_the_cross_section_and_the_candle_grid() {
    let fixture = Fixture::new();
    for timeframe in ["4h", "1d", "1w"] {
        let chart = fixture
            .chart(&format!("source=fine&factor_id=rank&timeframe={timeframe}"))
            .await;
        let points = &chart.sub_series[0].points;
        assert!(!points.is_empty());
        assert!(
            chart
                .candles
                .iter()
                .map(|bar| &bar.time)
                .eq(points.iter().map(|point| &point.date))
        );
        assert!(points.iter().all(|p| p.value == Some(0.75)));
    }
    for query in [
        "source=fine&factor_id=rank",
        "source=four&factor_id=rank&timeframe=4h",
    ] {
        fixture
            .request(
                &format!("/api/v1/chart/CRYPTO:B?{query}"),
                None,
                StatusCode::BAD_REQUEST,
            )
            .await;
    }
}

async fn assert_chart_round_trip(
    fixture: &Fixture,
    source: &str,
    timeframe: &str,
    factor: &str,
    missing: &[usize],
) {
    let query = format!("source={source}&timeframe={timeframe}");
    let plain = fixture.chart(&query).await;
    let raw = fixture
        .request(
            &format!("/api/v1/chart/CRYPTO:B?{query}&factor_id={factor}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        raw["candles"],
        serde_json::to_value(&plain.candles).unwrap()
    );
    let chart: ChartBundle = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(chart.frequency, timeframe);
    assert_eq!(serde_json::to_value(&chart).unwrap(), raw);
    assert_eq!(chart.sub_series.len(), 1);
    let points = &chart.sub_series[0].points;
    assert_eq!(chart.candles.len(), points.len());
    assert!(points.len() > *missing.last().unwrap() + 1);
    assert!(
        chart
            .candles
            .iter()
            .zip(points)
            .all(|(bar, point)| bar.time == point.date)
    );
    let wire_points = raw["sub_series"][0]["points"].as_array().unwrap();
    for (index, (point, wire)) in points.iter().zip(wire_points).enumerate() {
        if missing.contains(&index) {
            assert_eq!(point.value, None, "expected a gap at {}", point.date);
            assert_eq!(wire.get("value"), Some(&Value::Null));
        } else {
            assert!(
                point
                    .value
                    .is_some_and(|value| value.is_finite() && value > 0.0),
                "expected a finite positive factor value at {}",
                point.date
            );
        }
    }
}

#[tokio::test]
async fn intraday_and_daily_warmup_points_round_trip_as_null() {
    let fixture = Fixture::new();
    assert_chart_round_trip(&fixture, "fine", "4h", "warmup", &[0]).await;
    assert_chart_round_trip(&fixture, "daily", "1d", "daily_warmup", &[0]).await;
}

#[tokio::test]
async fn non_finite_values_inside_the_series_preserve_the_daily_candles() {
    let fixture = Fixture::new();
    assert_chart_round_trip(&fixture, "daily", "1d", "daily_gaps", &[4, 6, 8]).await;
}

#[tokio::test]
async fn run_period_defaults_and_only_that_period_has_trade_markers() {
    let fixture = Fixture::new();
    let run: BacktestRunSummary = serde_json::from_value(fixture.request("/api/v1/runs", Some(json!({
        "source_id":"fine", "universe_id":"pool", "timeframe":"4h", "benchmark":"CRYPTO:A",
        "window":{"in_sample":[START, END]},
        "strategy":{"id":"run", "name":"Run", "signals":[{"factor_id":"close", "weight":1}],
            "portfolio":{"direction":"long_only", "selection":{"type":"top_n", "n":1},
                         "weighting":"equal", "rebalance":"daily"}}
    })), StatusCode::CREATED).await).unwrap();
    assert_eq!(run.timeframe, Some(Timeframe::H4));
    let query = format!("run_id={}", run.run_id);
    let default = fixture.chart(&query).await;
    assert_eq!(default.frequency, "4h");
    assert!(!default.trades.is_empty());
    assert_eq!(default.total_trades, Some(default.trades.len()));
    let same = fixture.chart(&format!("{query}&timeframe=4h")).await;
    assert_eq!(
        serde_json::to_value(&same.trades).unwrap(),
        serde_json::to_value(&default.trades).unwrap()
    );
    for timeframe in ["1d", "1w"] {
        let switched = fixture
            .request(
                &format!("/api/v1/chart/CRYPTO:B?{query}&timeframe={timeframe}"),
                None,
                StatusCode::OK,
            )
            .await;
        assert_eq!(switched["frequency"], timeframe);
        assert_eq!(switched["trades"], json!([]));
        assert!(switched.get("total_trades").is_none());
    }
}
