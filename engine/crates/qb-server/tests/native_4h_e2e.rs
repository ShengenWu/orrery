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
use qb_backtest::window_range;
use qb_data::{PanelBuilder, SourceEntry, UniverseSel};
use qb_schema::{
    BacktestPreview, BacktestRunSummary, ChartBundle, EquityPoint, FactorEvaluation, RunWindow,
    Timeframe, TradeRecord,
};
use qb_server::{EngineState, build_router};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    fs,
    future::poll_fn,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

const H4_MS: i64 = 14_400_000;
const SYMBOLS: [&str; 4] = ["CRYPTO:A", "CRYPTO:B", "CRYPTO:C", "CRYPTO:D"];
const LABELS: [&str; 9] = [
    "1969-12-31T20:00:00Z",
    "1970-01-01T00:00:00Z",
    "1970-01-01T04:00:00Z",
    "1970-01-01T08:00:00Z",
    "1970-01-01T12:00:00Z",
    "1970-01-01T16:00:00Z",
    "1970-01-01T20:00:00Z",
    "1970-01-02T00:00:00Z",
    "1970-01-02T04:00:00Z",
];
const OHLCV: [&str; 5] = ["open", "high", "low", "close", "volume"];

fn price(step: usize, symbol: usize) -> f64 {
    100.0 + 12.0 * symbol as f64 + (symbol + 1) as f64 * (step + step % 3) as f64 / 8.0
}

fn bars(steps: std::ops::Range<usize>, n_symbols: usize, daily: bool) -> RecordBatch {
    let rows: Vec<_> = steps
        .flat_map(|step| (0..n_symbols).map(move |s| (step, s)))
        .collect();
    let prices: Float64Array = rows.iter().map(|&(step, s)| Some(price(step, s))).collect();
    let ts: ArrayRef = if daily {
        Arc::new(Date32Array::from_iter_values(
            rows.iter().map(|&(step, _)| step as i32 - 1),
        ))
    } else {
        Arc::new(
            TimestampMillisecondArray::from_iter_values(
                rows.iter().map(|&(step, _)| (step as i64 - 1) * H4_MS),
            )
            .with_timezone("UTC"),
        )
    };
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", ts.data_type().clone(), false),
    ];
    fields.extend(OHLCV.map(|field| Field::new(field, DataType::Float64, false)));
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|&(_, s)| SYMBOLS[s]),
        )),
        ts,
    ];
    columns.extend((0..4).map(|_| Arc::new(prices.clone()) as ArrayRef));
    columns.push(Arc::new(Float64Array::from(vec![1000.0; rows.len()])));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
}

fn write_json(path: &Path, value: &impl Serialize) {
    fs::write(path, format!("{}\n", serde_json::to_string(value).unwrap())).unwrap();
}

fn write_bars(path: &Path, batch: RecordBatch) {
    let mut writer =
        StreamWriter::try_new(fs::File::create(path).unwrap(), &batch.schema()).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();
}

struct Fixture {
    state: Arc<EngineState>,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-native-4h-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Native bars'\ndefault_universe = 'crypto'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(&registry, "[universes.crypto]\nmarket = 'CRYPTO'\ntype = 'static'\nsymbols = ['CRYPTO:A', 'CRYPTO:B', 'CRYPTO:C', 'CRYPTO:D']\n").unwrap();
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        let fixture = Self { state, root };
        fixture.state.register_factor(serde_json::from_value(json!({
            "id": "score", "name": "Close score", "source": {"type": "dsl", "expression": "close"}
        })).unwrap()).unwrap();
        fixture
    }

    fn add_source(&self, id: &str, frequency: &str, daily_bars: bool) {
        let dir = self.root.join(id);
        fs::create_dir(&dir).unwrap();
        let adapter = dir.join("fixture-adapter");
        // Use the actual process protocol and Arrow IPC stream. Provide a UTC
        // day slice for the exact-window tests and one symbol for chart reads.
        fs::write(
            &adapter,
            r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"membership"'*) cat "$3/membership.json" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"symbols":["CRYPTO:A"]'*) cat "$3/one.arrow" ;;
                *'"start":"1970-01-01","end":"1970-01-01"'*) cat "$3/jan1.arrow" ;;
                *) cat "$3/all.arrow" ;;
            esac ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        write_json(
            &dir.join("description.json"),
            &json!({"ok": true, "result": {
                "market": "CRYPTO", "frequency": frequency, "timezone": "America/New_York",
                "currency": "USD", "adjustment": "raw", "fields": OHLCV, "natural_order": "by_time",
                "memberships": ["same_day"]
            }}),
        );
        let instruments: Vec<_> = SYMBOLS
            .map(|symbol| {
                json!({
                    "symbol": symbol, "start": "1969-12-31", "end": "1970-01-02"
                })
            })
            .into();
        write_json(
            &dir.join("instruments.json"),
            &json!({"ok": true, "result": instruments}),
        );
        let members = SYMBOLS.map(|symbol| {
            json!({
                "symbol": symbol, "start": "1970-01-01", "end": "1970-01-01"
            })
        });
        write_json(
            &dir.join("membership.json"),
            &json!({"ok": true, "result": members}),
        );
        let end = if daily_bars { 3 } else { LABELS.len() };
        write_bars(
            &dir.join("all.arrow"),
            bars(0..end, SYMBOLS.len(), daily_bars),
        );
        write_bars(&dir.join("one.arrow"), bars(0..end, 1, daily_bars));
        write_bars(
            &dir.join("jan1.arrow"),
            bars(1..if daily_bars { 2 } else { 7 }, SYMBOLS.len(), daily_bars),
        );
        self.state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    id.into(),
                    SourceEntry {
                        name: id.into(),
                        market: "CRYPTO".into(),
                        frequency: frequency.into(),
                        timezone: "America/New_York".into(),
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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

async fn exchange(
    mut svc: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
    >,
    uri: &str,
    payload: Option<Value>,
) -> (StatusCode, String, Bytes) {
    let request = if let Some(payload) = payload {
        Request::post(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    } else {
        Request::get(uri).body(Body::empty()).unwrap()
    };
    poll_fn(|cx| svc.poll_ready(cx)).await.unwrap();
    let response = svc.call(request).await.unwrap();
    let content_type = response.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    (
        response.status(),
        content_type,
        to_bytes(response.into_body(), 256 * 1024).await.unwrap(),
    )
}

async fn json_response<T: DeserializeOwned>(
    app: &mut Router,
    uri: &str,
    payload: Option<Value>,
    code: StatusCode,
) -> T {
    let (status, _, bytes) = exchange(app.as_service(), uri, payload).await;
    assert_eq!(status, code, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

fn backtest_request(in_sample: [&str; 2]) -> Value {
    json!({
        "source_id": "native", "benchmark": "CRYPTO:A",
        "window": {"in_sample": in_sample},
        "strategy": {
            "id": "top", "name": "Top",
            "signals": [{"factor_id": "score", "weight": 1.0}],
            "portfolio": {"direction": "long_only", "weighting": "equal", "rebalance": "daily",
                          "selection": {"type": "top_n", "n": 1}}
        }
    })
}

#[test]
fn native_panels_validate_arrow_types_and_use_utc_windows() {
    let fixture = Fixture::new();
    fixture.add_source("native", "4h", false);
    fixture.add_source("fine", "1h", false);
    fixture.add_source("bad_h4", "4h", true);
    fixture.add_source("bad_d1", "1d", false);
    fixture
        .state
        .data
        .update_registry(|registry| {
            registry.universes.insert(
                "pit".into(),
                qb_data::UniverseEntry {
                    market: "CRYPTO".into(),
                    kind: qb_data::UniverseKind::Membership,
                    source: Some("native".into()),
                    membership: Some("same_day".into()),
                    name: None,
                    symbols: vec![],
                },
            );
            Ok(())
        })
        .unwrap();
    let universe = UniverseSel::Registered("crypto".into());
    let read = |source, start, end| {
        fixture
            .state
            .data
            .factor_panel(source, &universe, start, end, &[], &[])
    };

    for (source, timeframe, expected) in [
        ("bad_h4", Timeframe::H4, "Timestamp(ms, UTC)"),
        ("bad_d1", Timeframe::D1, "Date32"),
    ] {
        let err = read(source, None, None).err().unwrap();
        assert!(err.to_string().contains(expected), "{err}");
        let err = PanelBuilder::for_timeframe(timeframe)
            .add_batch(&bars(0..1, 1, timeframe == Timeframe::H4))
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
    let err = read("fine", None, None).err().unwrap();
    for fragment in ["explicitly specify timeframe", "4h", "1d", "1w"] {
        assert!(err.to_string().contains(fragment), "{err}");
    }

    let full = read("native", None, None).unwrap();
    assert_eq!(full.timeframe, Timeframe::H4);
    assert_eq!(full.timezone, "America/New_York");
    assert_eq!(full.bars[0], -H4_MS);
    assert_eq!(full.close[full.idx(2, 2)], price(2, 2));
    let read_day = read("native", Some("1970-01-01"), Some("1970-01-01")).unwrap();
    assert_eq!(read_day.bars, full.bars[1..7]);
    let read_exact = read(
        "native",
        Some("1969-12-31T23:00:00-05:00"),
        Some("1970-01-02T00:00:00+08:00"),
    )
    .unwrap();
    assert_eq!(read_exact.bars, full.bars[2..6]);
    let pit = fixture
        .state
        .data
        .factor_panel(
            "native",
            &UniverseSel::Registered("pit".into()),
            Some("1970-01-01T09:00:00+05:00"),
            Some("1970-01-02T00:00:00+08:00"),
            &[],
            &[],
        )
        .unwrap();
    assert_eq!(pit.bars, full.bars[2..6]);
    assert!(pit.member.iter().all(|&member| member));
    let read_after = read(
        "native",
        Some("1970-01-01T04:00:00.000001Z"),
        Some("1970-01-01T16:00:00Z"),
    )
    .unwrap();
    assert_eq!(read_after.bars, full.bars[3..6]);
    let requests = fs::read_to_string(fixture.root.join("native/reads.jsonl")).unwrap();
    assert!(
        requests.contains(r#""start":"1970-01-01","end":"1970-01-01""#),
        "{requests}"
    );

    for (start, end, indices) in [
        ("1970-01-01", "1970-01-01", (1, 6)),
        (
            "1969-12-31T23:00:00-05:00",
            "1970-01-02T00:00:00+08:00",
            (2, 5),
        ),
        (
            "1970-01-01T04:00:00.000001Z",
            "1970-01-01T16:00:00Z",
            (3, 5),
        ),
    ] {
        let window = RunWindow {
            in_sample: [start.into(), end.into()],
            ..Default::default()
        };
        assert_eq!(window_range(&full, &window).unwrap(), indices);
    }
}

#[tokio::test]
async fn native_four_hour_http_factor_backtest_panel_and_candles() {
    let fixture = Fixture::new();
    fixture.add_source("native", "4h", false);
    fixture.add_source("daily", "1d", true);
    fixture.add_source("fine", "1h", false);
    let mut app = build_router(fixture.state.clone());

    for (source, timeframe, ts_type) in [
        (
            "native",
            "4h",
            DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
        ),
        ("daily", "1d", DataType::Date32),
    ] {
        let (status, mime, body) = exchange(
            app.as_service(),
            "/api/v1/panel",
            Some(json!({
                "source_id": source, "fields": ["close"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(mime, "application/vnd.apache.arrow.stream");
        let mut reader = StreamReader::try_new(body.as_ref(), None).unwrap();
        assert_eq!(reader.schema().metadata()["timeframe"], timeframe);
        assert_eq!(reader.schema().metadata()["timezone"], "America/New_York");
        let batch = reader.next().unwrap().unwrap();
        let ts = batch.column_by_name("ts").unwrap();
        assert_eq!(ts.data_type(), &ts_type);
        if timeframe == "4h" {
            let expected = (-1..8).flat_map(|t| [t * H4_MS; 4]).collect::<Vec<_>>();
            assert_eq!(
                ts.as_primitive::<TimestampMillisecondType>()
                    .values()
                    .as_ref(),
                expected
            );
        } else {
            assert_eq!(
                ts.as_primitive::<Date32Type>().values().as_ref(),
                [-1, -1, -1, -1, 0, 0, 0, 0, 1, 1, 1, 1]
            );
        }
    }

    let eval: FactorEvaluation = json_response(
        &mut app,
        "/api/v1/factors/score/evaluate",
        Some(json!({
            "source_id": "native", "forward_days": 1, "quantiles": 4,
        })),
        StatusCode::OK,
    )
    .await;
    assert!(!eval.ic_series.is_empty());
    assert!(
        eval.ic_series
            .iter()
            .all(|point| LABELS.contains(&point.date.as_str()))
    );
    let evaluations = LABELS.len() - 2;
    assert_eq!(eval.quantile_curves[3].points.len(), evaluations);
    let factor_cagr =
        (price(LABELS.len() - 1, 3) / price(1, 3)).powf(2190.0 / evaluations as f64) - 1.0;
    assert!((eval.quantile_cagr[3] - factor_cagr).abs() < 1e-8);

    let run: BacktestRunSummary = json_response(
        &mut app,
        "/api/v1/runs",
        Some(backtest_request(["1970-01-01", "1970-01-01"])),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(run.timeframe, Some(Timeframe::H4));
    let run_uri = format!("/api/v1/runs/{}", run.run_id);
    let persisted: BacktestRunSummary =
        json_response(&mut app, &run_uri, None, StatusCode::OK).await;
    assert_eq!(persisted.timeframe, Some(Timeframe::H4));
    let mut legacy_json = serde_json::to_value(&persisted).unwrap();
    legacy_json.as_object_mut().unwrap().remove("timeframe");
    let legacy: BacktestRunSummary = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(legacy.timeframe, None);
    assert!(
        serde_json::to_value(&legacy)
            .unwrap()
            .get("timeframe")
            .is_none()
    );
    let equity: Vec<EquityPoint> =
        json_response(&mut app, &format!("{run_uri}/equity"), None, StatusCode::OK).await;
    let dates: Vec<_> = equity.iter().map(|point| point.date.as_str()).collect();
    assert_eq!(dates, LABELS[1..7]);
    let trades: Vec<TradeRecord> =
        json_response(&mut app, &format!("{run_uri}/trades"), None, StatusCode::OK).await;
    assert!(!trades.is_empty());
    assert!(
        trades
            .iter()
            .all(|trade| dates.contains(&trade.date.as_str()))
    );
    let returns: Vec<_> = equity
        .windows(2)
        .map(|w| w[1].equity / w[0].equity - 1.0)
        .collect();
    let mean = returns.iter().sum::<f64>() / returns.len() as f64;
    let sample_var =
        returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (returns.len() - 1) as f64;
    let expected_vol = (sample_var * 2190.0).sqrt();
    assert!(expected_vol > 0.0);
    assert!((run.metrics.full.annual_vol - expected_vol).abs() < 1e-12);
    assert_eq!(
        run.metrics.full.annual_vol,
        run.metrics.in_sample.annual_vol
    );
    assert_eq!(
        run.metrics.full.trade_count,
        run.metrics.in_sample.trade_count
    );

    let chart: ChartBundle = json_response(
        &mut app,
        "/api/v1/chart/CRYPTO:A?source=native&factor_id=score",
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(chart.frequency, "4h");
    assert_eq!(
        chart
            .candles
            .iter()
            .map(|bar| bar.time.as_str())
            .collect::<Vec<_>>(),
        LABELS
    );
    assert_eq!(chart.sub_series[0].points[0].date, LABELS[0]);
    let hour: ChartBundle = json_response(
        &mut app,
        "/api/v1/chart/CRYPTO:A?source=fine&factor_id=score",
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(hour.frequency, "1h");
    assert_eq!(hour.candles[0].time, "-14400");
    assert!(hour.sub_series.is_empty());
}

#[tokio::test]
async fn native_four_hour_http_windows_use_utc_bounds() {
    let fixture = Fixture::new();
    fixture.add_source("native", "4h", false);
    let mut app = build_router(fixture.state.clone());
    let end = "1970-01-01T08:00:00-08:00";

    for start in ["1969-12-31T23:00:00-05:00", "1970-01-01T17:00:00+13:00"] {
        let preview: BacktestPreview = json_response(
            &mut app,
            "/api/v1/runs/preview",
            Some(backtest_request([start, end])),
            StatusCode::OK,
        )
        .await;
        assert_eq!(preview.summary.timeframe, Some(Timeframe::H4));
        let dates: Vec<_> = preview
            .equity_curve
            .iter()
            .map(|point| point.date.as_str())
            .collect();
        assert_eq!(dates, LABELS[2..6]);
    }
    let requests = fs::read_to_string(fixture.root.join("native/reads.jsonl")).unwrap();
    let warmup = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap() - chrono::Days::new(400);
    assert!(
        requests.lines().all(|line| {
            let req: Value = serde_json::from_str(line).unwrap();
            req["start"] == warmup.to_string() && req["end"] == "1970-01-01"
        }),
        "{requests}"
    );

    let factor_request = |window: [&str; 2]| {
        json!({
            "source_id": "native", "forward_days": 1, "quantiles": 4, "window": window,
        })
    };
    for (window, signals, last_entry) in [
        (["1970-01-01", "1970-01-01"], &LABELS[1..5], LABELS[5]),
        (["1969-12-31T23:00:00-05:00", end], &LABELS[2..4], LABELS[4]),
    ] {
        let eval: FactorEvaluation = json_response(
            &mut app,
            "/api/v1/factors/score/evaluate",
            Some(factor_request(window)),
            StatusCode::OK,
        )
        .await;
        let dates: Vec<_> = eval
            .ic_series
            .iter()
            .map(|point| point.date.as_str())
            .collect();
        assert_eq!(dates, signals);
        // The latest valid forward return exits on the inclusive window's final bar.
        assert_eq!(
            eval.quantile_curves[3].points.last().unwrap().date,
            last_entry
        );
    }

    for (window, hint) in [
        (["1970-01-01T04:00:00", end], "with a timezone"),
        (
            ["1970-01-01T04:00:00-08:00", "1970-01-01T08:00:00+08:00"],
            "on or before end in UTC",
        ),
    ] {
        for (uri, request) in [
            ("/api/v1/runs/preview", backtest_request(window)),
            ("/api/v1/factors/score/evaluate", factor_request(window)),
            (
                "/api/v1/panel",
                json!({"source_id": "native", "start": window[0], "end": window[1]}),
            ),
        ] {
            let err: Value =
                json_response(&mut app, uri, Some(request), StatusCode::BAD_REQUEST).await;
            assert!(
                err["error"].as_str().unwrap().contains(hint),
                "{uri}: {err}"
            );
        }
    }

    let mut overlap = backtest_request(["1970-01-01", "1970-01-01"]);
    overlap["window"]["out_of_sample"] = json!(["1970-01-02T00:00:00+04:00", "1970-01-02"]);
    let err: Value = json_response(
        &mut app,
        "/api/v1/runs/preview",
        Some(overlap),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("in_sample end < out_of_sample start in UTC")
    );
}

#[tokio::test]
async fn native_four_hour_artifact_history_can_extend_beyond_engine_windows() {
    let fixture = Fixture::new();
    fixture.add_source("native", "4h", false);
    let mut app = build_router(fixture.state.clone());
    let window = ["1970-01-01", "1970-01-01"];
    let artifact = fixture.root.join("history.csv");
    let mut writer = csv::Writer::from_path(&artifact).unwrap();
    writer.write_record(["date", "symbol", "score"]).unwrap();
    // This row is earlier than the engine's warm-up history.
    writer
        .write_record(["1968-01-01T00:00:00Z", "CRYPTO:A", "100.0"])
        .unwrap();
    for (step, date) in LABELS.iter().enumerate() {
        for (s, symbol) in SYMBOLS.iter().enumerate() {
            writer
                .write_record([*date, *symbol, &price(step, s).to_string()])
                .unwrap();
        }
    }
    writer.flush().unwrap();

    let panel = fixture
        .state
        .data
        .factor_panel(
            "native",
            &UniverseSel::Registered("crypto".into()),
            Some(window[0]),
            Some(window[1]),
            &[],
            &[],
        )
        .unwrap();
    let (matrix, outside) = panel
        .load_artifact(&artifact, "date", "symbol", "score")
        .unwrap();
    assert_eq!(panel.n_dates(), 6);
    assert_eq!(
        outside,
        1 + (LABELS.len() - panel.n_dates()) * SYMBOLS.len()
    );
    assert_eq!(matrix, panel.close);

    fs::write(
        fixture.root.join("misaligned.csv"),
        "date,symbol,score\n1970-01-01T05:00:00Z,CRYPTO:A,100.0\n",
    )
    .unwrap();
    for (id, path) in [
        ("historical_score", "history.csv"),
        ("misaligned_score", "misaligned.csv"),
    ] {
        let registered: Value = json_response(
            &mut app,
            "/api/v1/factors",
            Some(json!({
                "id": id, "name": id, "source": {
                    "type": "artifact", "path": path, "date_col": "date", "symbol_col": "symbol", "value_col": "score",
                }
            })),
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(registered["id"], id);
    }

    let factor_request = json!({
        "source_id": "native", "window": window, "forward_days": 1, "quantiles": 4,
    });
    let eval: FactorEvaluation = json_response(
        &mut app,
        "/api/v1/factors/historical_score/evaluate",
        Some(factor_request.clone()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        eval.ic_series
            .iter()
            .map(|point| point.date.as_str())
            .collect::<Vec<_>>(),
        LABELS[1..5],
    );
    let err: Value = json_response(
        &mut app,
        "/api/v1/factors/misaligned_score/evaluate",
        Some(factor_request),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("is not aligned to a panel bar start"),
        "{err}"
    );

    let mut request = backtest_request(window);
    request["strategy"]["signals"][0]["factor_id"] = json!("historical_score");
    let run: BacktestRunSummary =
        json_response(&mut app, "/api/v1/runs", Some(request), StatusCode::CREATED).await;
    assert_eq!(run.timeframe, Some(Timeframe::H4));
    let equity: Vec<EquityPoint> = json_response(
        &mut app,
        &format!("/api/v1/runs/{}/equity", run.run_id),
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        equity
            .iter()
            .map(|point| point.date.as_str())
            .collect::<Vec<_>>(),
        LABELS[1..7],
    );
    let trades: Vec<TradeRecord> = json_response(
        &mut app,
        &format!("/api/v1/runs/{}/trades", run.run_id),
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        (trades[0].symbol.as_str(), trades[0].date.as_str()),
        ("CRYPTO:D", LABELS[2])
    );
}
