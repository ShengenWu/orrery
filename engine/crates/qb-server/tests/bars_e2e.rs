#![cfg(unix)]

use arrow_array::{
    Array, ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::{reader::StreamReader, writer::StreamWriter};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use chrono::{DateTime, Days, NaiveDate};
use futures_util::StreamExt;
use qb_data::{SourceEntry, sources::TOTAL_RETURN_DIVIDEND_WARNING};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    future::poll_fn,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

const MILLIS_PER_DAY: i64 = 86_400_000;
const FIELDS: [&str; 6] = ["open", "high", "low", "close", "volume", "dividend"];

// The adapter logs every request before returning real Arrow IPC messages for its inclusive dates.
const ADAPTER: &str = r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            start=$(printf '%s\n' "$request" | sed -n 's/.*"start":"\([^"]*\)".*/\1/p')
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            if [ -f "$3/fail-$start" ]; then
                printf '%s\n' '{"ok":false,"error":"fixture read failed"}'
                continue
            fi
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/schema.ipc"
            for file in "$3/days/"*.ipc; do
                [ -f "$file" ] || continue
                day=${file##*/}
                day=${day%.ipc}
                [ "$day" \< "$start" ] && continue
                [ "$day" \> "$end" ] && continue
                cat "$file"
            done
            if [ -f "$3/pause-before-end" ]; then
                : > "$3/before-end"
                attempts=0
                while [ ! -f "$3/release-end" ] && [ "$attempts" -lt 300 ]; do
                    sleep 0.01
                    attempts=$((attempts + 1))
                done
            fi
            cat "$3/end.ipc"
            if [ -f "$3/pause-before-end" ]; then
                : > "$3/sent-end"
            fi
            ;;
    esac
done
"#;

struct Fixture {
    root: PathBuf,
    state: Arc<EngineState>,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-bars-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Bars test'\n",
        )
        .unwrap();
        let state = EngineState::load_with_registry(&root, &root.join("registry.toml")).unwrap();
        let app = build_router(state.clone());
        Self { root, state, app }
    }

    fn source(&self, id: &str, market: &str, frequency: &str, adjustment: &str, times: &[i64]) {
        let dir = self.root.join(id);
        fs::create_dir_all(dir.join("days")).unwrap();
        let adapter = dir.join("adapter");
        fs::write(&adapter, ADAPTER).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let timezone = if market == "US" {
            "America/New_York"
        } else {
            "UTC"
        };
        let description = json!({"ok": true, "result": {
            "market": market, "frequency": frequency, "timezone": timezone,
            "currency": "USD", "adjustment": adjustment,
            "fields": ["open", "high", "low", "close", "volume", "dividend", "vwap"],
            "categorical_fields": ["venue"], "natural_order": "by_time",
        }});
        fs::write(dir.join("description.json"), format!("{description}\n")).unwrap();
        fs::write(dir.join("reads.jsonl"), "").unwrap();
        write_ipc(&dir, market, frequency, times);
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
                        adjustment: adjustment.into(),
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

    fn reads(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.root.join(id).join("reads.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn cache_state(&self) -> (usize, u64, Vec<PathBuf>) {
        let stats = self.state.data.read_cache_stats();
        let mut paths: Vec<_> = fs::read_dir(stats.path)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        (stats.files, stats.bytes, paths)
    }

    async fn post(&self, payload: Value) -> Response {
        async fn send(
            mut app: impl axum::ServiceExt<
                Request<Body>,
                Response = Response,
                Error = std::convert::Infallible,
            >,
            request: Request<Body>,
        ) -> Response {
            poll_fn(|cx| app.poll_ready(cx)).await.unwrap();
            app.call(request).await.unwrap()
        }
        let req = Request::post("/api/v1/bars")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        send(self.app.clone().into_service(), req).await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_ipc(dir: &Path, market: &str, frequency: &str, times: &[i64]) {
    let ts_type = if frequency == "1d" {
        DataType::Date32
    } else {
        DataType::Timestamp(TimeUnit::Millisecond, Some("America/New_York".into()))
    };
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", ts_type, false),
    ];
    fields.extend(FIELDS.map(|name| Field::new(name, DataType::Float64, true)));
    fields.push(Field::new("venue", DataType::Utf8, true));
    let schema = Arc::new(Schema::new(fields));
    let mut writer = StreamWriter::try_new(Vec::new(), &schema).unwrap();
    fs::write(dir.join("schema.ipc"), std::mem::take(writer.get_mut())).unwrap();
    let mut by_day = BTreeMap::<NaiveDate, Vec<i64>>::new();
    for &ts in times {
        by_day
            .entry(DateTime::from_timestamp_millis(ts).unwrap().date_naive())
            .or_default()
            .push(ts);
    }
    let symbol = format!("{market}:A");
    for (day, times) in by_day {
        let ts: ArrayRef = if frequency == "1d" {
            Arc::new(Date32Array::from(vec![day.to_epoch_days(); times.len()]))
        } else {
            Arc::new(
                TimestampMillisecondArray::from_iter_values(times.iter().copied())
                    .with_timezone("America/New_York"),
            )
        };
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec![symbol.as_str(); times.len()])),
            ts,
        ];
        for field in FIELDS {
            columns.push(Arc::new(
                (0..times.len())
                    .map(|idx| match field {
                        "dividend" => (idx == 0).then_some(2.5),
                        "volume" => Some(1000.0),
                        _ => Some(100.0),
                    })
                    .collect::<Float64Array>(),
            ));
        }
        columns.push(Arc::new(
            (0..times.len())
                .map(|idx| match idx {
                    0 => Some("XNYS"),
                    1 => Some(""),
                    _ => None,
                })
                .collect::<StringArray>(),
        ));
        writer
            .write(&RecordBatch::try_new(schema.clone(), columns).unwrap())
            .unwrap();
        fs::write(
            dir.join("days").join(format!("{day}.ipc")),
            std::mem::take(writer.get_mut()),
        )
        .unwrap();
    }
    writer.finish().unwrap();
    fs::write(dir.join("end.ipc"), writer.into_inner().unwrap()).unwrap();
}

fn ms(label: &str) -> i64 {
    if let Ok(date) = label.parse::<NaiveDate>() {
        i64::from(date.to_epoch_days()) * MILLIS_PER_DAY
    } else {
        DateTime::parse_from_rfc3339(label)
            .unwrap()
            .timestamp_millis()
    }
}

fn request(source: &str, market: &str, start: &str, end: &str) -> Value {
    json!({"source_id": source, "symbols": [format!("{market}:A")], "start": start, "end": end})
}

async fn error(response: Response, expected: StatusCode) -> String {
    let status = response.status();
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice::<Value>(&body).unwrap()["error"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn decode(response: Response) -> (SchemaRef, Vec<RecordBatch>) {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/vnd.apache.arrow.stream"
    );
    let body = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    assert!(
        body.ends_with(&[255, 255, 255, 255, 0, 0, 0, 0]),
        "missing Arrow EOS"
    );
    let reader = StreamReader::try_new(body.as_ref(), None).unwrap();
    (reader.schema(), reader.collect::<Result<_, _>>().unwrap())
}

fn timestamps(batches: &[RecordBatch]) -> Vec<i64> {
    batches
        .iter()
        .flat_map(|batch| {
            batch
                .column(1)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .unwrap()
                .values()
                .iter()
                .copied()
        })
        .collect()
}

#[tokio::test]
async fn rejects_invalid_requests_before_any_adapter_read() {
    let fixture = Fixture::new();
    fixture.source("bars", "US", "1m", "raw", &[]);
    let valid = request("bars", "US", "2024-01-02", "2024-01-02");
    for (key, value, message) in [
        ("source_id", json!(""), "source_id"),
        ("source_id", json!("unknown"), "unknown"),
        ("symbols", json!([]), "symbols"),
        ("symbols", json!(["US:A", ""]), "empty symbols"),
        (
            "symbols",
            json!((0..501).map(|i| format!("US:S{i}")).collect::<Vec<_>>()),
            "500",
        ),
        ("start", json!("2024-01-03"), "window start"),
        ("start", json!("2024-01-03T00:00:00"), "RFC3339"),
        ("start", json!("2024-01-03T00:00:00.00001Z"), "window start"),
        ("max_rows", json!(0), "max_rows"),
        ("fields", json!(["symbol"]), "reserved"),
        ("fields", json!(["ts"]), "reserved"),
        ("fields", json!(["missing"]), "missing"),
    ] {
        let mut req = valid.clone();
        req[key] = value;
        assert!(
            error(fixture.post(req).await, StatusCode::BAD_REQUEST)
                .await
                .contains(message)
        );
    }
    let mut missing = valid;
    missing.as_object_mut().unwrap().remove("end");
    assert!(
        error(fixture.post(missing).await, StatusCode::BAD_REQUEST)
            .await
            .contains("end")
    );
    assert!(fixture.reads("bars").is_empty());
}

#[tokio::test]
async fn estimates_regular_sessions_and_utc_calendar_before_reads() {
    let fixture = Fixture::new();
    for (market, frequency, estimate) in [
        ("US", "1m", 390),
        ("CN", "5m", 48),
        ("HK", "1h", 6),
        ("US", "1h", 7),
        ("HK", "4h", 2),
        ("CRYPTO", "4h", 18),
        ("CRYPTO", "1h", 72),
        ("CRYPTO", "1d", 3),
    ] {
        let source = format!("{market}-{frequency}");
        fixture.source(&source, market, frequency, "raw", &[]);
        // Friday through Sunday UTC. The clock in the end label reads Monday in UTC+1.
        let mut req = request(
            &source,
            market,
            "2024-01-05",
            "2024-01-08T00:59:59.999+01:00",
        );
        req["max_rows"] = json!(estimate - 1);
        let message = error(fixture.post(req).await, StatusCode::PAYLOAD_TOO_LARGE).await;
        assert!(
            message.contains(&format!("estimated {estimate} bar rows")),
            "{source}: {message}"
        );
        assert!(message.contains(&format!("max_rows ({})", estimate - 1)));
        assert!(message.contains("start/end") && message.contains("symbols"));
        assert!(fixture.reads(&source).is_empty());
    }
    let mut req = request("US-1m", "US", "2000-01-01", "2024-01-01");
    req["symbols"] = json!(["US:A", "US:B", "US:C"]);
    assert!(
        error(fixture.post(req).await, StatusCode::PAYLOAD_TOO_LARGE)
            .await
            .contains("5000000")
    );
    assert!(fixture.reads("US-1m").is_empty());
}

#[tokio::test]
async fn normalizes_timestamps_defaults_and_request_order_across_frequencies() {
    let fixture = Fixture::new();
    for frequency in ["1d", "4h", "1h", "5m", "1m"] {
        let ts = if frequency == "1d" {
            ms("2024-01-02")
        } else {
            ms("2024-01-02T14:30:00Z")
        };
        fixture.source(frequency, "US", frequency, "raw", &[ts]);
        let (schema, batches) = decode(
            fixture
                .post(request(frequency, "US", "2024-01-02", "2024-01-02"))
                .await,
        )
        .await;
        assert_eq!(
            schema.field(0),
            &Field::new("symbol", DataType::Utf8, false)
        );
        assert_eq!(
            schema.field(1),
            &Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
                false
            )
        );
        assert_eq!(
            schema
                .fields()
                .iter()
                .skip(2)
                .map(|field| field.name().as_str())
                .collect::<Vec<_>>(),
            &FIELDS[..5]
        );
        assert!(
            schema
                .fields()
                .iter()
                .skip(2)
                .all(|field| field.is_nullable() && *field.data_type() == DataType::Float64)
        );
        assert_eq!(timestamps(&batches), [ts]);
        assert_eq!(schema.metadata()["source_id"], frequency);
        assert_eq!(schema.metadata()["frequency"], frequency);
        assert_eq!(schema.metadata()["timezone"], "America/New_York");
    }
    let mut req = request("1d", "US", "2024-01-02", "2024-01-02");
    let mut symbols = vec!["US:B", "US:A"];
    symbols.extend(std::iter::repeat_n("US:B", 500));
    req["symbols"] = json!(symbols);
    req["fields"] = json!(["venue", "close", "venue"]);
    let (schema, batches) = decode(fixture.post(req).await).await;
    assert_eq!(schema.fields().len(), 4);
    assert_eq!(schema.field(2), &Field::new("venue", DataType::Utf8, true));
    assert_eq!(
        schema.field(3),
        &Field::new("close", DataType::Float64, true)
    );
    assert_eq!(
        batches[0]
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0),
        "XNYS"
    );
    let reads = fixture.reads("1d");
    assert_eq!(reads[1]["symbols"], json!(["US:B", "US:A"]));
    assert_eq!(reads[1]["fields"], json!(["venue", "close"]));
}

#[tokio::test]
async fn streams_exact_millisecond_bounds_and_calendar_chunks_without_cache_writes() {
    let fixture = Fixture::new();
    let cache_before = fixture.cache_state();
    let first = ms("2024-01-01T12:00:00Z");
    let boundary = ms("2024-01-15T00:00:00Z");
    fixture.source(
        "fine",
        "CRYPTO",
        "5m",
        "raw",
        &[
            first - 1,
            first,
            first + 1,
            boundary - 1,
            boundary,
            boundary + 1,
        ],
    );
    let req = request(
        "fine",
        "CRYPTO",
        "2024-01-01T13:00:00.000001+01:00",
        "2024-01-15T01:00:00.000+01:00",
    );
    let (_, batches) = decode(fixture.post(req).await).await;
    assert_eq!(timestamps(&batches), [first + 1, boundary - 1, boundary]);
    assert_eq!(batches.len(), 3);
    let reads = fixture.reads("fine");
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0]["start"], "2024-01-01");
    assert_eq!(reads[0]["end"], "2024-01-14");
    assert_eq!(reads[1]["start"], "2024-01-15");
    assert_eq!(reads[1]["end"], "2024-01-15");
    let instant = "2024-01-15T00:00:00.000Z";
    let (_, batches) = decode(
        fixture
            .post(request("fine", "CRYPTO", instant, instant))
            .await,
    )
    .await;
    assert_eq!(timestamps(&batches), [boundary]);

    let daily = ["2024-01-01", "2024-12-30", "2024-12-31", "2025-01-01"].map(ms);
    fixture.source("daily", "CRYPTO", "1d", "raw", &daily);
    let req = request("daily", "CRYPTO", "2024-01-01", "2025-01-01");
    let (_, batches) = decode(fixture.post(req).await).await;
    assert_eq!(timestamps(&batches), daily);
    let reads = fixture.reads("daily");
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0]["end"], "2024-12-30");
    assert_eq!(reads[1]["start"], "2024-12-31");
    assert_eq!(fixture.cache_state(), cache_before);
}

#[tokio::test]
async fn suppresses_nonnull_total_return_dividends_and_keeps_empty_stream_metadata() {
    let fixture = Fixture::new();
    let ts = ms("2024-01-02T14:30:00Z");
    for (adjustment, dividend) in [("total_return", 0.0), ("split", 2.5)] {
        fixture.source(
            adjustment,
            "US",
            "5m",
            adjustment,
            &[ts, ts + 300_000, ts + 600_000],
        );
        let mut req = request(adjustment, "US", "2024-01-02", "2024-01-02T14:35:00Z");
        req["fields"] = json!(["dividend", "venue"]);
        let (schema, batches) = decode(fixture.post(req.clone()).await).await;
        assert_eq!(schema.metadata()["adjustment"], adjustment);
        let warn = (adjustment == "total_return").then_some(TOTAL_RETURN_DIVIDEND_WARNING);
        assert_eq!(schema.metadata().get("warning").map(String::as_str), warn);
        let values = batches[0]
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(values.iter().collect::<Vec<_>>(), [Some(dividend), None]);
        let venues = batches[0]
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(venues.iter().collect::<Vec<_>>(), [Some("XNYS"), Some("")]);

        req["start"] = json!("2024-01-03");
        req["end"] = json!("2024-01-03");
        let (empty_schema, empty) = decode(fixture.post(req.clone()).await).await;
        assert_eq!(empty_schema, schema);
        assert!(empty.is_empty());
        req["fields"] = json!(["close"]);
        let (schema, _) = decode(fixture.post(req).await).await;
        assert!(!schema.metadata().contains_key("warning"));
    }
}

async fn body_error(response: Response, data_frames: usize) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    for _ in 0..=data_frames {
        assert!(!stream.next().await.unwrap().unwrap().is_empty());
    }
    let error = stream.next().await.unwrap().unwrap_err().to_string();
    assert!(stream.next().await.is_none());
    error
}

#[tokio::test]
async fn actual_row_limit_aborts_stream_without_emitting_excess_batch() {
    let fixture = Fixture::new();
    let friday = ms("2024-01-05");
    let saturday = ms("2024-01-06");
    fixture.source(
        "extended",
        "US",
        "4h",
        "raw",
        &[friday, friday + 14_400_000, saturday],
    );
    let mut req = request("extended", "US", "2024-01-05", "2024-01-06");
    req["max_rows"] = json!(2); // The regular-session estimate is two bars on Friday.
    let message = body_error(fixture.post(req).await, 1).await;
    assert!(
        message.contains("actual bar rows (3) exceed max_rows (2)"),
        "{message}"
    );
    assert_eq!(fixture.reads("extended").len(), 1);
}

#[tokio::test]
async fn adapter_and_projection_failures_abort_the_http_body() {
    let fixture = Fixture::new();
    fixture.source("fine", "US", "5m", "raw", &[ms("2024-01-01")]);
    fs::write(fixture.root.join("fine/fail-2024-01-15"), "").unwrap();
    let req = request("fine", "US", "2024-01-01", "2024-02-05");
    assert!(
        body_error(fixture.post(req).await, 1)
            .await
            .contains("fixture read failed")
    );
    assert_eq!(fixture.reads("fine").len(), 2);

    let mut req = request("fine", "US", "2024-01-01", "2024-01-01");
    req["fields"] = json!(["vwap"]);
    assert!(
        body_error(fixture.post(req).await, 0)
            .await
            .contains("missing field 'vwap'")
    );
}

#[test]
fn read_loop_waits_for_body_capacity_and_stops_on_disconnect() {
    check_runtime_shutdown(|runtime, fixture, shutdown| {
        runtime.block_on(check_read_loop(fixture, shutdown));
    });
}

async fn check_read_loop(fixture: &Fixture, shutdown: mpsc::Sender<()>) {
    let first: NaiveDate = "2024-01-01".parse().unwrap();
    let times: Vec<_> = (0..8)
        .map(|idx| i64::from((first + Days::new(idx * 14)).to_epoch_days()) * MILLIS_PER_DAY)
        .collect();
    fixture.source("fine", "CRYPTO", "5m", "raw", &times);
    let req = request("fine", "CRYPTO", "2024-01-01", "2024-05-01");
    let unopened = fixture.post(req.clone()).await;
    assert_eq!(unopened.status(), StatusCode::OK);
    drop(unopened);
    assert!(fixture.reads("fine").is_empty());

    let mut body = fixture.post(req).await.into_body().into_data_stream();
    body.next().await.unwrap().unwrap(); // Schema, then at most four queued data frames.
    let wait_for_reads = |count| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            while fixture.reads("fine").len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    };
    wait_for_reads(4).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.reads("fine").len(),
        4,
        "adapter read ahead of the full output queue"
    );
    body.next().await.unwrap().unwrap();
    wait_for_reads(5).await;
    shutdown.send(()).unwrap();
    drop(body);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.reads("fine").len(),
        5,
        "adapter read another chunk after disconnect"
    );
}

fn check_runtime_shutdown(
    run: impl FnOnce(&tokio::runtime::Runtime, &Fixture, mpsc::Sender<()>) + Send + 'static,
) {
    let (shutdown_started, started) = mpsc::channel();
    let (shutdown_finished, finished) = mpsc::channel();
    let owner = thread::spawn(move || {
        // The adapter can still be reading fixture IPC files when the response is dropped.
        // Keep those files alive until the runtime has joined the blocking writer.
        let fixture = Fixture::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        run(&runtime, &fixture, shutdown_started);
        drop(runtime);
        drop(fixture);
        shutdown_finished.send(()).unwrap();
    });
    started
        .recv_timeout(Duration::from_secs(5))
        .expect("test did not reach runtime shutdown");
    finished
        .recv_timeout(Duration::from_secs(2))
        .expect("bars writer and runtime did not shut down within 2 seconds");
    owner.join().unwrap();
}

#[derive(Clone, Copy)]
enum DisconnectAt {
    Capacity,
    Send,
    Read,
}

fn check_disconnect(point: DisconnectAt) {
    check_runtime_shutdown(move |runtime, fixture, shutdown| {
        runtime.block_on(async {
            let first = ms("2024-01-01");
            let batches = match point {
                DisconnectAt::Capacity => 4,
                DisconnectAt::Send => 5,
                DisconnectAt::Read => 1,
            };
            let times: Vec<_> = (0..batches)
                .map(|day| first + day * MILLIS_PER_DAY)
                .collect();
            fixture.source("fine", "CRYPTO", "5m", "raw", &times);
            let adapter = fixture.root.join("fine");
            fs::write(adapter.join("pause-before-end"), "").unwrap();

            let req = request("fine", "CRYPTO", "2024-01-01", "2024-02-01");
            let response = fixture.post(req).await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = response.into_body().into_data_stream();
            body.next().await.unwrap().unwrap(); // Leave all four slots for data frames.
            wait_for_file(&adapter.join("before-end")).await;

            if matches!(point, DisconnectAt::Read) {
                assert!(!adapter.join("sent-end").exists());
                shutdown.send(()).unwrap();
                drop(body);
                fs::write(adapter.join("release-end"), "").unwrap();
            } else {
                fs::write(adapter.join("release-end"), "").unwrap();
                wait_for_file(&adapter.join("sent-end")).await;
                // Four batches fill the queue before the next reservation. A fifth batch
                // in the same read instead blocks sending that batch.
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(fixture.reads("fine").len(), 1);
                shutdown.send(()).unwrap();
                drop(body);
            }
        });
    });
}

async fn wait_for_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("adapter did not reach {}", path.display()));
}

#[test]
fn disconnect_exits_while_waiting_for_capacity() {
    check_disconnect(DisconnectAt::Capacity);
}

#[test]
fn disconnect_exits_while_waiting_to_send() {
    check_disconnect(DisconnectAt::Send);
}

#[test]
fn disconnect_exits_after_an_in_flight_adapter_read() {
    check_disconnect(DisconnectAt::Read);
}
