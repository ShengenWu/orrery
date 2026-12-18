#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
    cast::AsArray,
    types::{Date32Type, TimestampMillisecondType},
};
use arrow_ipc::{reader::StreamReader, writer::StreamWriter};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode, header},
};
use qb_data::{SourceEntry, UniverseSel};
use qb_schema::{BacktestPreview, BacktestRunSummary, FactorEvaluation, Timeframe, TradeRecord};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible, fs, future::poll_fn, ops::Range, os::unix::fs::PermissionsExt,
    path::PathBuf, sync::Arc,
};

const START: &str = "2024-01-01";
const END: &str = "2024-01-28";
const START_DAY: i32 = 19_723;
const DAYS: usize = 28;
const MINUTE_MS: i64 = 60_000;
const DAY_MINUTES: usize = 1440;
const SYMBOLS: [&str; 6] = [
    "CRYPTO:A", "CRYPTO:B", "CRYPTO:C", "CRYPTO:D", "CRYPTO:E", "CRYPTO:F",
];
const US_SYMBOLS: [&str; 3] = ["US:A", "US:B", "US:C"];
const BAR_FIELDS: [&str; 6] = ["open", "high", "low", "close", "volume", "dividend"];

/// Each native row represents the exact aggregation of its underlying five-minute rows.
fn market_bars(
    minutes: usize,
    symbols: &[&str],
    days: Range<usize>,
    session: Range<usize>,
) -> RecordBatch {
    let rows: Vec<_> = days
        .flat_map(|day| {
            session
                .clone()
                .step_by(minutes)
                .flat_map(move |minute| (0..symbols.len()).map(move |symbol| (day, minute, symbol)))
        })
        .collect();
    let ts: ArrayRef = if minutes == DAY_MINUTES {
        Arc::new(Date32Array::from_iter_values(
            rows.iter().map(|&(day, _, _)| START_DAY + day as i32),
        ))
    } else {
        Arc::new(
            TimestampMillisecondArray::from_iter_values(rows.iter().map(|&(day, minute, _)| {
                ((i64::from(START_DAY) + day as i64) * DAY_MINUTES as i64 + minute as i64)
                    * MINUTE_MS
            }))
            .with_timezone("UTC"),
        )
    };
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", ts.data_type().clone(), false),
    ];
    fields.extend(BAR_FIELDS.map(|field| Field::new(field, DataType::Float64, false)));
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|&(_, _, s)| symbols[s]),
        )),
        ts,
    ];
    let values: Vec<_> = rows
        .iter()
        .map(|&(day, minute, s)| {
            let base = 100.0 + (day * (s + 1)) as f64 / 8.0 + ((day + s * 3) % 11) as f64 / 4.0;
            let open = base + minute as f64 / 128.0;
            let close = base + (minute + minutes - 5) as f64 / 128.0;
            let dividend = if s == 0 && day % 7 == 3 && (minute..minute + minutes).contains(&720) {
                0.5
            } else {
                0.0
            };
            [
                open,
                close + 0.25,
                open - 0.25,
                close,
                (minutes / 5) as f64 * 8.0,
                dividend,
            ]
        })
        .collect();
    columns.extend((0..BAR_FIELDS.len()).map(|col| {
        Arc::new(Float64Array::from_iter_values(
            values.iter().map(|row| row[col]),
        )) as ArrayRef
    }));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
}

struct Fixture {
    state: Arc<EngineState>,
    root: PathBuf,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-resample-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Resampling'\ndefault_universe = 'crypto'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!(
                "[universes.crypto]\nmarket = 'CRYPTO'\ntype = 'static'\nsymbols = {SYMBOLS:?}\n\
                 [universes.us]\nmarket = 'US'\ntype = 'static'\nsymbols = {US_SYMBOLS:?}\n"
            ),
        )
        .unwrap();
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        for (id, expression) in [("score", "close"), ("reverse", "0 - close")] {
            state
                .register_factor(
                    serde_json::from_value(json!({
                        "id": id, "name": id, "source": {"type": "dsl", "expression": expression},
                    }))
                    .unwrap(),
                )
                .unwrap();
        }
        let app = build_router(state.clone());
        Self { state, root, app }
    }

    fn add_source(&self, id: &str, frequency: &str, minutes: usize) {
        let batch = market_bars(minutes, &SYMBOLS, 0..DAYS, 0..DAY_MINUTES);
        self.add_source_with_bars(id, frequency, "CRYPTO", "UTC", &SYMBOLS, batch);
    }

    fn add_source_with_bars(
        &self,
        id: &str,
        frequency: &str,
        market: &str,
        timezone: &str,
        symbols: &[&str],
        batch: RecordBatch,
    ) {
        let dir = self.root.join(id);
        fs::create_dir(&dir).unwrap();
        let adapter = dir.join("fixture-adapter");
        fs::write(
            &adapter,
            r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/bars.arrow"
            ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let description = json!({"ok": true, "result": {
            "market": market, "frequency": frequency, "timezone": timezone,
            "currency": "USD", "adjustment": "raw", "fields": BAR_FIELDS, "natural_order": "by_time"
        }});
        let instruments = json!({"ok": true, "result": symbols.iter().map(|symbol| {
            json!({"symbol": symbol, "start": START, "end": END})
        }).collect::<Vec<_>>()});
        for (name, value) in [
            ("description.json", description),
            ("instruments.json", instruments),
        ] {
            fs::write(dir.join(name), format!("{value}\n")).unwrap();
        }
        let mut writer = StreamWriter::try_new(
            fs::File::create(dir.join("bars.arrow")).unwrap(),
            &batch.schema(),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
        self.state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    id.into(),
                    SourceEntry {
                        name: id.into(),
                        market: market.into(),
                        frequency: frequency.into(),
                        timezone: timezone.into(),
                        currency: "USD".into(),
                        adjustment: "raw".into(),
                        path: dir.to_str().unwrap().into(),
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
    }

    async fn request(
        &mut self,
        path: &str,
        payload: Option<Value>,
        expected: StatusCode,
    ) -> (String, Bytes) {
        let request = if let Some(payload) = payload {
            Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
        } else {
            Request::get(path).body(Body::empty())
        }
        .unwrap();
        let response = send(self.app.as_service(), request).await;
        let status = response.status();
        let content_type = response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            status,
            expected,
            "{path}: {}",
            String::from_utf8_lossy(&bytes)
        );
        (content_type, bytes)
    }

    async fn success(&mut self, path: &str, payload: Option<Value>) -> Bytes {
        self.request(path, payload, StatusCode::OK).await.1
    }

    async fn create_run(&mut self, request: Value) -> Bytes {
        self.request("/api/v1/runs", Some(request), StatusCode::CREATED)
            .await
            .1
    }

    async fn panel(&mut self, source: &str, target: Timeframe, universe: &str) -> Vec<RecordBatch> {
        let request = json!({"source_id": source, "timeframe": target, "universe_id": universe});
        let (content_type, bytes) = self
            .request("/api/v1/panel", Some(request), StatusCode::OK)
            .await;
        assert_eq!(content_type, "application/vnd.apache.arrow.stream");
        let reader = StreamReader::try_new(bytes.as_ref(), None).unwrap();
        let schema = reader.schema();
        assert_eq!(schema.metadata()["timeframe"], target.to_string());
        assert_eq!(schema.metadata()["source_id"], source);
        let ts_type = if target == Timeframe::H4 {
            DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()))
        } else {
            DataType::Date32
        };
        assert_eq!(schema.field_with_name("ts").unwrap().data_type(), &ts_type);
        reader.collect::<Result<_, _>>().unwrap()
    }
}

async fn send(
    mut svc: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| svc.poll_ready(cx)).await.unwrap();
    svc.call(request).await.unwrap()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn backtest(source: &str, target: Option<Timeframe>) -> Value {
    let mut request = json!({
        "source_id": source, "benchmark": "CRYPTO:A",
        "window": {"in_sample": [START, END]},
        "strategy": {
            "id": "top", "name": "Top", "signals": [{"factor_id": "score", "weight": 1.0}],
            "portfolio": {"direction": "long_only", "weighting": "equal", "rebalance": "daily",
                          "selection": {"type": "top_n", "n": 1}}
        }
    });
    if let Some(target) = target {
        request["timeframe"] = json!(target);
    }
    request
}

fn omit_source(bytes: &[u8], source: &str) -> String {
    std::str::from_utf8(bytes).unwrap().replace(
        &format!("\"source_id\":\"{source}\""),
        "\"source_id\":\"fixture\"",
    )
}

async fn preview(fixture: &mut Fixture, source: &str, target: Timeframe) -> BacktestPreview {
    let bytes = fixture
        .success("/api/v1/runs/preview", Some(backtest(source, Some(target))))
        .await;
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn native_daily_and_five_minute_daily_match_bit_for_bit() {
    let mut fixture = Fixture::new();
    fixture.add_source("daily", "1d", DAY_MINUTES);
    fixture.add_source("five", "5m", 5);
    for path in [
        "/api/v1/factors/score/evaluate",
        "/api/v1/factors/correlation",
    ] {
        let mut request = json!({"source_id": "daily", "forward_days": 1, "quantiles": 2, "factor_ids": ["score", "reverse"]});
        let native = fixture.success(path, Some(request.clone())).await;
        let result: Value = serde_json::from_slice(&native).unwrap();
        if path.ends_with("/evaluate") {
            assert!(!result["ic_series"].as_array().unwrap().is_empty());
        } else {
            assert!(result["sample_dates"].as_u64().unwrap() > 0);
        }
        request["source_id"] = json!("five");
        request["timeframe"] = json!("1d");
        let resampled = fixture.success(path, Some(request)).await;
        assert_eq!(
            omit_source(&native, "daily"),
            omit_source(&resampled, "five")
        );
    }

    let native_request = backtest("daily", None);
    let fine_request = backtest("five", Some(Timeframe::D1));
    let native = fixture
        .success("/api/v1/runs/preview", Some(native_request.clone()))
        .await;
    let fine = fixture
        .success("/api/v1/runs/preview", Some(fine_request.clone()))
        .await;
    let normalize = |source, bytes: &[u8]| {
        let preview: BacktestPreview = serde_json::from_slice(bytes).unwrap();
        omit_source(bytes, source).replace(&preview.summary.created_at, "fixture-time")
    };
    assert_eq!(normalize("daily", &native), normalize("five", &fine));

    let native = fixture.create_run(native_request).await;
    let fine = fixture.create_run(fine_request).await;
    let summaries: Vec<BacktestRunSummary> = [&native, &fine]
        .into_iter()
        .map(|b| serde_json::from_slice(b).unwrap())
        .collect();
    assert!(summaries.iter().all(|s| s.timeframe == Some(Timeframe::D1)));
    let normalize = |summary: &BacktestRunSummary, bytes: &[u8]| {
        omit_source(bytes, &summary.source_id)
            .replace(&summary.run_id, "run_fixture")
            .replace(&summary.created_at, "fixture-time")
    };
    let evidence_hashes: Vec<&str> = summaries
        .iter()
        .map(|summary| summary.evidence_sha256.as_deref().expect("formal run evidence digest"))
        .collect();
    assert!(evidence_hashes.iter().all(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }));
    assert_ne!(evidence_hashes[0], evidence_hashes[1]);
    let normalize_evidence = |normalized: String, digest: &str| {
        let field = format!(r#""evidence_sha256":"{digest}""#);
        assert!(normalized.contains(&field));
        normalized.replacen(&field, r#""evidence_sha256":"fixture-digest""#, 1)
    };
    assert_eq!(
        normalize_evidence(normalize(&summaries[0], &native), evidence_hashes[0]),
        normalize_evidence(normalize(&summaries[1], &fine), evidence_hashes[1])
    );
    for suffix in ["equity", "trades"] {
        let native = fixture
            .success(
                &format!("/api/v1/runs/{}/{suffix}", summaries[0].run_id),
                None,
            )
            .await;
        let fine = fixture
            .success(
                &format!("/api/v1/runs/{}/{suffix}", summaries[1].run_id),
                None,
            )
            .await;
        if suffix == "trades" {
            assert!(
                !serde_json::from_slice::<Vec<TradeRecord>>(&native)
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(
            normalize(&summaries[0], &native),
            normalize(&summaries[1], &fine)
        );
    }
}

#[tokio::test]
async fn requested_periods_reach_arrow_preview_and_saved_run() {
    let mut fixture = Fixture::new();
    fixture.add_source("daily", "1d", DAY_MINUTES);
    fixture.add_source("five", "5m", 5);
    fixture.add_source("native_h4", "4h", 240);
    for (source, target, n_bars) in [
        ("daily", Timeframe::W1, 4),
        ("five", Timeframe::H4, 6 * DAYS),
        ("native_h4", Timeframe::D1, DAYS),
        ("five", Timeframe::D1, DAYS),
    ] {
        let batches = fixture.panel(source, target, "crypto").await;
        assert_eq!(
            batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
            n_bars * SYMBOLS.len()
        );
        let ts = batches[0].column_by_name("ts").unwrap();
        if target == Timeframe::H4 {
            let start = i64::from(START_DAY) * DAY_MINUTES as i64 * MINUTE_MS;
            let ts = ts.as_primitive::<TimestampMillisecondType>();
            assert_eq!(ts.value(0), start);
            assert_eq!(ts.value(SYMBOLS.len()), start + 240 * MINUTE_MS);
        } else {
            let ts = ts.as_primitive::<Date32Type>();
            assert_eq!(ts.value(0), START_DAY);
            let second = if target == Timeframe::W1 {
                START_DAY + 7
            } else {
                START_DAY + 1
            };
            assert_eq!(ts.value(SYMBOLS.len()), second);
        }
        assert_eq!(
            preview(&mut fixture, source, target)
                .await
                .summary
                .timeframe,
            Some(target)
        );
        let response = fixture.create_run(backtest(source, Some(target))).await;
        let summary: BacktestRunSummary = serde_json::from_slice(&response).unwrap();
        assert_eq!(summary.timeframe, Some(target));
        let stored = fixture
            .success(&format!("/api/v1/runs/{}", summary.run_id), None)
            .await;
        assert_eq!(
            serde_json::from_slice::<BacktestRunSummary>(&stored)
                .unwrap()
                .timeframe,
            Some(target)
        );
    }
}

#[tokio::test]
async fn finer_and_implicit_fine_periods_return_400_and_create_no_run() {
    let mut fixture = Fixture::new();
    fixture.add_source("daily", "1d", DAY_MINUTES);
    fixture.add_source("minute", "1m", 5); // Frequency validation precedes adapter reads.
    fixture.add_source("five", "5m", 5);
    fixture.add_source("hour", "1h", 60);
    for (source, target, fragments) in [
        ("daily", Some(Timeframe::H4), &["finer", "4h", "1d"][..]),
        (
            "minute",
            None,
            &["explicitly specify timeframe", "4h", "1d", "1w"][..],
        ),
        (
            "five",
            None,
            &["explicitly specify timeframe", "4h", "1d", "1w"][..],
        ),
        (
            "hour",
            None,
            &["explicitly specify timeframe", "4h", "1d", "1w"][..],
        ),
    ] {
        let mut panel = json!({"source_id": source, "factor_ids": ["score", "reverse"]});
        if let Some(target) = target {
            panel["timeframe"] = json!(target);
        }
        for path in [
            "/api/v1/panel",
            "/api/v1/factors/score/evaluate",
            "/api/v1/factors/correlation",
            "/api/v1/runs/preview",
            "/api/v1/runs",
        ] {
            let body = if path.starts_with("/api/v1/runs") {
                backtest(source, target)
            } else {
                panel.clone()
            };
            let (_, error) = fixture
                .request(path, Some(body), StatusCode::BAD_REQUEST)
                .await;
            let error: Value = serde_json::from_slice(&error).unwrap();
            assert!(
                fragments
                    .iter()
                    .all(|fragment| error["error"].as_str().unwrap().contains(fragment)),
                "{error}"
            );
        }
    }
    let runs = fixture.success("/api/v1/runs", None).await;
    assert_eq!(serde_json::from_slice::<Value>(&runs).unwrap(), json!([]));

    let batches = fixture.panel("hour", Timeframe::H4, "crypto").await;
    assert_eq!(
        batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        6 * DAYS * SYMBOLS.len()
    );
    let response = fixture
        .create_run(backtest("hour", Some(Timeframe::H4)))
        .await;
    assert_eq!(
        serde_json::from_slice::<BacktestRunSummary>(&response)
            .unwrap()
            .timeframe,
        Some(Timeframe::H4)
    );
}

#[tokio::test]
async fn us_hourly_inputs_cannot_cross_four_hour_boundaries() {
    const ERROR: &str = "数据源 1h bar 未与交易时段 4h 分桶边界对齐（美股需从 09:30 起算），请改用 5m/1m 数据源，或改用 1d/1w 目标周期";
    let mut fixture = Fixture::new();
    // In January, NYSE trades 14:30–21:00 UTC. The clock-aligned 18:00 UTC
    // source bar ends after the first bucket's 18:30 UTC cutoff.
    for (id, open) in [("clock_hour", 15 * 60), ("session_hour", 14 * 60 + 30)] {
        let bars = market_bars(60, &US_SYMBOLS, 1..5, open..21 * 60);
        fixture.add_source_with_bars(id, "1h", "US", "America/New_York", &US_SYMBOLS, bars);
    }
    let request = |source, target| {
        let mut body = backtest(source, Some(target));
        body["universe_id"] = json!("us");
        body["benchmark"] = json!("US:A");
        body
    };
    let runs_before = fixture.success("/api/v1/runs", None).await;
    for path in [
        "/api/v1/runs",
        "/api/v1/runs/preview",
        "/api/v1/panel",
        "/api/v1/factors/score/evaluate",
        "/api/v1/factors/correlation",
    ] {
        let body = if path.starts_with("/api/v1/runs") {
            request("clock_hour", Timeframe::H4)
        } else {
            json!({
                "source_id": "clock_hour", "universe_id": "us", "timeframe": "4h",
                "factor_ids": ["score", "reverse"], "window": [START, END]
            })
        };
        let (_, bytes) = fixture
            .request(path, Some(body), StatusCode::BAD_REQUEST)
            .await;
        let error: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            error["error"].as_str().unwrap().contains(ERROR),
            "{path}: {error}"
        );
    }

    // This request includes the 18:00 UTC bar, but stops before any row in the
    // second bucket, so the same crossing must also fail in the final bucket.
    let tail = json!({
        "source_id": "clock_hour", "universe_id": "us", "timeframe": "4h",
        "start": "2024-01-02T14:30:00Z", "end": "2024-01-02T18:30:00Z"
    });
    let (_, bytes) = fixture
        .request("/api/v1/panel", Some(tail), StatusCode::BAD_REQUEST)
        .await;
    let error: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(error["error"].as_str().unwrap().contains(ERROR), "{error}");
    assert_eq!(fixture.success("/api/v1/runs", None).await, runs_before);

    for (source, target, n_bars) in [
        ("clock_hour", Timeframe::D1, 4),
        ("clock_hour", Timeframe::W1, 1),
        ("session_hour", Timeframe::H4, 8),
    ] {
        let batches = fixture.panel(source, target, "us").await;
        assert_eq!(
            batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
            n_bars * US_SYMBOLS.len()
        );
        if target == Timeframe::H4 {
            let midnight = i64::from(START_DAY + 1) * DAY_MINUTES as i64 * MINUTE_MS;
            let ts = batches[0]
                .column_by_name("ts")
                .unwrap()
                .as_primitive::<TimestampMillisecondType>();
            assert_eq!(ts.value(0), midnight + (14 * 60 + 30) * MINUTE_MS);
            assert_eq!(
                ts.value(US_SYMBOLS.len()),
                midnight + (18 * 60 + 30) * MINUTE_MS
            );
        }
        if target != Timeframe::W1 {
            let bytes = fixture.create_run(request(source, target)).await;
            assert_eq!(
                serde_json::from_slice::<BacktestRunSummary>(&bytes)
                    .unwrap()
                    .timeframe,
                Some(target)
            );
        }
    }
}

#[tokio::test]
async fn annualization_override_affects_factor_and_run_metrics_but_not_duration_literals() {
    let mut fixture = Fixture::new();
    fixture.add_source("five", "5m", 5);
    fixture
        .state
        .data
        .update_registry(|registry| {
            let mut source = registry.sources["five"].clone();
            source.bars_per_year.insert(Timeframe::H4, 8760.0);
            registry.sources.insert("override".into(), source);
            Ok(())
        })
        .unwrap();
    let panel = fixture
        .state
        .data
        .factor_panel_at(
            "override",
            &UniverseSel::Registered("crypto".into()),
            None,
            None,
            &[],
            &[],
            Some(Timeframe::H4),
        )
        .unwrap();
    assert_eq!(panel.effective_bars_per_year(), 8760.0);
    let evaluate = |expression| {
        qb_dsl::eval(&panel, expression)
            .unwrap()
            .into_iter()
            .map(f64::to_bits)
            .collect::<Vec<_>>()
    };
    let duration = evaluate(r#"ts_mean(close, "5d")"#);
    assert_eq!(duration, evaluate("ts_mean(close, 30)"));
    assert!(
        duration[..29 * SYMBOLS.len()]
            .iter()
            .all(|&bits| f64::from_bits(bits).is_nan())
    );
    assert!(f64::from_bits(duration[29 * SYMBOLS.len()]).is_finite());

    let regular_run = preview(&mut fixture, "five", Timeframe::H4).await;
    let custom_run = preview(&mut fixture, "override", Timeframe::H4).await;
    assert_eq!(
        serde_json::to_vec(&regular_run.equity_curve).unwrap(),
        serde_json::to_vec(&custom_run.equity_curve).unwrap()
    );
    let regular_vol = regular_run.summary.metrics.full.annual_vol;
    assert!(regular_vol > 0.0);
    assert!((custom_run.summary.metrics.full.annual_vol / regular_vol - 2.0).abs() < 1e-12);

    let mut cagr = Vec::new();
    for source in ["five", "override"] {
        let request =
            json!({"source_id": source, "timeframe": "4h", "forward_days": 1, "quantiles": 2});
        let result = fixture
            .success("/api/v1/factors/score/evaluate", Some(request))
            .await;
        cagr.push(
            serde_json::from_slice::<FactorEvaluation>(&result)
                .unwrap()
                .quantile_cagr,
        );
    }
    assert!(cagr[0].iter().any(|value| value.abs() > 0.01));
    for (&regular, &custom) in cagr[0].iter().zip(&cagr[1]) {
        let expected = (1.0 + regular).powi(4) - 1.0;
        assert!((custom - expected).abs() < 1e-10 * (1.0 + expected.abs()));
    }
}
