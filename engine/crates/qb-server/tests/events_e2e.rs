#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use chrono::{DateTime, NaiveDate};
use qb_data::{
    Registry, SourceEntry, Timeframe, UniverseEntry, UniverseKind, UniverseSel,
    sources::FactorPanel,
    trust::{trust_new_workspace, trust_workspace, untrust_workspace, workspace_status},
};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    fs,
    future::poll_fn,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

const SYMBOLS: [&str; 5] = ["US:A", "US:B", "US:C", "US:D", "US:SPY"];
const DAYS: [u32; 14] = [2, 3, 4, 5, 8, 9, 10, 11, 12, 15, 16, 17, 18, 19];
const FIXTURE_TOKEN: &str = "event-fixture-credential";

const RUST_EVENT_ADAPTER: &str = r#"
use anyhow::{Result, bail};
use qb_adapter_sdk::{Adapter, BarSink, EventSink, EventValue, InstrumentEntry, NaturalOrder, ReadRequest, SourceDescription, SourceKind};

struct AdapterFixture {
    delayed: bool,
}

fn time(day: i64, hour: i64) -> i64 {
    1_704_153_600_000 + ((day - 2) * 24 + hour) * 3_600_000
}

impl Adapter for AdapterFixture {
    fn describe(&self) -> Result<SourceDescription> {
        Ok(SourceDescription {
            market: "US".into(), frequency: "events".into(), kind: SourceKind::Events,
            timezone: "UTC".into(), currency: "USD".into(), adjustment: "raw".into(),
            fields: vec!["sdk_eps".into()], categorical_fields: vec!["sdk_rating".into()],
            natural_order: NaturalOrder::ByTime, memberships: vec![],
        })
    }

    fn instruments(&self) -> Result<Vec<InstrumentEntry>> {
        Ok(vec![InstrumentEntry {
                    identity_evidence: Vec::new(),
            symbol: "US:A".into(), start: "2024-01-02".into(), end: "2024-01-19".into(),
            name: None, kind: None, lot_size: None, tick_size: None,
            multiplier: None, margin_rate: None, shortable: None,
        }])
    }

    fn read(&self, _: &ReadRequest, _: &mut BarSink) -> Result<()> {
        bail!("the server must dispatch the event source through read_events")
    }

    fn read_events(&self, req: &ReadRequest, sink: &mut EventSink) -> Result<()> {
        if self.delayed {
            sink.omit_available_at()?;
        }
        let fields = sink.fields().to_vec();
        for (day, date, number) in [(2, "2024-01-02", 7.0), (19, "2024-01-19", 99.0)] {
            if req.wants_symbol("US:A") && req.wants_date_str(date) {
                let values: Vec<_> = fields.iter().map(|field| {
                    let value = match field.as_str() {
                        "sdk_eps" => EventValue::Number(number),
                        "sdk_rating" => EventValue::Category("released"),
                        _ => unreachable!(),
                    };
                    (field.as_str(), value)
                }).collect();
                sink.push("US:A", time(day, 20), (!self.delayed).then(|| time(day, 22)), &values)?;
            }
        }
        Ok(())
    }
}

fn main() {
    qb_adapter_sdk::run(|args| Ok(AdapterFixture { delayed: args.get("fixture_mode") == Some("delay") }));
}
"#;

fn build_rust_event_adapter(root: &Path) -> PathBuf {
    let project = root.join("rust-event-adapter");
    fs::create_dir_all(project.join("src")).unwrap();
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../qb-adapter-sdk")
        .canonicalize()
        .unwrap();
    let manifest = project.join("Cargo.toml");
    fs::write(
        &manifest,
        format!(
            "[workspace]\n[package]\nname = 'qb-rust-event-fixture'\nversion = '0.1.0'\nedition = '2024'\n\
            [dependencies]\nanyhow = '=1.0.105'\nqb-adapter-sdk = {{ path = {} }}\n",
            json!(sdk),
        ),
    ).unwrap();
    fs::write(project.join("src/main.rs"), RUST_EVENT_ADAPTER).unwrap();

    // The parent Cargo process is running this test. Build the fixture in a separate target.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(|path| PathBuf::from(path).join("event-sdk-fixture"))
        .unwrap_or_else(|| project.join("target"));
    for (subcommand, args) in [
        ("generate-lockfile", &["--offline"][..]),
        ("build", &["--offline", "--locked"][..]),
    ] {
        let output = Command::new(env!("CARGO"))
            .arg(subcommand)
            .args(args)
            .arg("--manifest-path")
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "offline Rust SDK fixture {subcommand}: {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    let binary = target.join("debug/qb-rust-event-fixture");
    eprintln!("Rust SDK event fixture binary {}", binary.display());
    binary
}

#[test]
fn rust_sdk_serve_round_trips_explicit_and_delayed_event_availability() {
    let f = Fixture::new(false);
    let binary = build_rust_event_adapter(&f.root);
    for mode in ["explicit", "delay"] {
        let data = f.root.join("earnings");
        let outcome = Command::new(&binary)
            .args(["test", "--path"])
            .arg(&data)
            .args(["--fixture_mode", mode])
            .output()
            .unwrap();
        let diagnostics = String::from_utf8_lossy(&outcome.stderr);
        assert!(outcome.status.success(), "{mode}: {diagnostics}");
        assert!(diagnostics.contains("RESULT: PASS"), "{diagnostics}");
        assert_eq!(
            diagnostics.contains("only with a positive registry delay"),
            mode == "delay",
            "{diagnostics}"
        );

        let entry: SourceEntry = serde_json::from_value(json!({
            "name": "Rust SDK events", "kind": "events", "market": "US", "frequency": "events",
            "timezone": "UTC", "currency": "USD", "adjustment": "raw",
            "path": data, "adapter": binary, "fixture_mode": mode,
            "delay": (mode == "delay").then_some("1d"),
        }))
        .unwrap();
        f.state
            .data
            .update_registry(|registry| {
                registry.sources.insert("rust_sdk_events".into(), entry);
                Ok(())
            })
            .unwrap();
        let panel = f
            .panel(
                &["sdk_eps", "sdk_rating", "sdk_rating_count"],
                Timeframe::D1,
            )
            .unwrap();
        let a = panel.symbol_to_idx["US:A"];
        for t in 0..panel.n_dates() {
            let cell = panel.idx(t, a);
            let expected_count = if t == 1 { 1.0 } else { 0.0 };
            assert_eq!(
                panel.extra["sdk_eps_count"][cell], expected_count,
                "{mode} bar {t}"
            );
            assert_eq!(
                panel.extra["sdk_rating_count"][cell], expected_count,
                "{mode} bar {t}"
            );
            if t == 1 {
                assert_eq!(panel.extra["sdk_eps"][cell], 7.0, "{mode}");
                assert_eq!(
                    panel.categorical["sdk_rating"].get(cell),
                    Some("released"),
                    "{mode}"
                );
            } else {
                assert!(panel.extra["sdk_eps"][cell].is_nan(), "{mode} bar {t}");
                assert_eq!(
                    panel.categorical["sdk_rating"].get(cell),
                    None,
                    "{mode} bar {t}"
                );
            }
        }
        eprintln!("Rust SDK {mode} stream passed self-test and PIT round-trip");
    }
}

fn isolated_trust(test: &str) -> bool {
    const CHILD_TEST: &str = "QB_EVENTS_TRUST_TEST";
    if std::env::var(CHILD_TEST).as_deref() == Ok(test) {
        return true;
    }
    let root = std::env::temp_dir().join(format!("qb-events-trust-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD_TEST, test)
        .env(
            "QB_TRUSTED_WORKSPACES",
            root.join("trusted-workspaces.json"),
        )
        .status()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(status.success(), "{test}: {status}");
    false
}

const ADAPTER: &str = r#"#!/bin/sh
root=$3
while IFS= read -r request; do
    case "$request" in
        *'"op":"init"'*)
            printf '%s\n' "$request" > "$root/init.json"
            printf '%s\n' "$@" > "$root/argv"
            printf '%s\n' '{"ok":true,"result":{"init":true}}'
            ;;
        *'"op":"describe"'*)
            printf '%s\n' describe >> "$root/probes"
            if [ -f "$root/unreachable" ]; then
                exit 1
            fi
            cat "$root/description.json"
            ;;
        *'"op":"instruments"'*)
            cat "$root/instruments.json"
            ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$root/requests"
            while [ -f "$root/pause-read" ]; do sleep 0.05; done
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"symbols":["US:A"]'*) cat "$root/US-A.arrow" ;;
                *'"symbols":["US:B"]'*) cat "$root/US-B.arrow" ;;
                *'"symbols":["US:C"]'*) cat "$root/US-C.arrow" ;;
                *'"symbols":["US:D"]'*) cat "$root/US-D.arrow" ;;
                *'"symbols":["US:A","US:B","US:C","US:D"]'*) cat "$root/pool.arrow" ;;
                *'"symbols":["US:SPY"]'*) cat "$root/US-SPY.arrow" ;;
                *) cat "$root/all.arrow" ;;
            esac
            ;;
    esac
done
"#;

fn stream(columns: Vec<(&str, ArrayRef)>) -> Vec<u8> {
    let batch = RecordBatch::try_from_iter(columns).unwrap();
    let mut bytes = Vec::new();
    let mut writer = StreamWriter::try_new(&mut bytes, &batch.schema()).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();
    drop(writer);
    bytes
}

fn date(day: u32) -> i32 {
    NaiveDate::from_ymd_opt(2024, 1, day)
        .unwrap()
        .signed_duration_since(NaiveDate::from_ymd_opt(1970, 1, 1).unwrap())
        .num_days() as i32
}

fn at(day: u32, hour: u32) -> i64 {
    NaiveDate::from_ymd_opt(2024, 1, day)
        .unwrap()
        .and_hms_opt(hour, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

fn bars(symbols: &[&str]) -> Vec<u8> {
    let rows: Vec<_> = symbols
        .iter()
        .flat_map(|&symbol| {
            let s = SYMBOLS
                .iter()
                .position(|&candidate| candidate == symbol)
                .unwrap();
            DAYS.iter().enumerate().map(move |(i, &day)| {
                (
                    symbol,
                    date(day),
                    100.0 + s as f64 * 20.0 + i as f64 * (s + 1) as f64,
                )
            })
        })
        .collect();
    let price = Arc::new(Float64Array::from_iter_values(rows.iter().map(|row| row.2)));
    stream(vec![
        (
            "symbol",
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.0))),
        ),
        (
            "ts",
            Arc::new(Date32Array::from_iter_values(rows.iter().map(|row| row.1))),
        ),
        ("open", price.clone()),
        ("high", price.clone()),
        ("low", price.clone()),
        ("close", price.clone()),
        (
            "volume",
            Arc::new(Float64Array::from(vec![1_000_000.0; rows.len()])),
        ),
        ("bars_metric_count", price),
    ])
}

fn events(symbols: &[&str], name: &str, revision: f64) -> Vec<u8> {
    let original = DateTime::parse_from_rfc3339("2023-12-20T16:00:00Z")
        .unwrap()
        .timestamp_millis();
    let mut rows = Vec::new();
    for &symbol in symbols {
        let (offset, rating) = match symbol {
            "US:A" => (0.0, "listed"),
            "US:B" => (2.0, "listed"),
            "US:C" => (0.5, "listed"),
            "US:D" => (1.5, "listed"),
            _ => (1.0, "benchmark"),
        };
        rows.extend([
            (symbol, original, at(5, 21), revision + offset, rating),
            (symbol, original, at(3, 21), 7.0 + offset, rating),
            (symbol, at(2, 19), at(2, 20), 5.0 - offset, rating),
            (symbol, at(9, 19), at(9, 20), 16.0 - offset, rating),
            (symbol, at(12, 19), at(12, 21), 1.0 + offset, rating),
            (symbol, at(19, 20), at(19, 22), 500.0, rating),
        ]);
    }
    stream(vec![
        (
            "symbol",
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.0))),
        ),
        (
            "event_time",
            Arc::new(
                TimestampMillisecondArray::from_iter_values(rows.iter().map(|row| row.1))
                    .with_timezone("UTC"),
            ),
        ),
        (
            "available_at",
            Arc::new(
                TimestampMillisecondArray::from_iter_values(rows.iter().map(|row| row.2))
                    .with_timezone("UTC"),
            ),
        ),
        (
            name,
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|row| row.3))),
        ),
        (
            "rating",
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.4))),
        ),
    ])
}

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    registry: PathBuf,
    state: Arc<EngineState>,
    app: Router,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new(with_events: bool) -> Self {
        let root = std::env::temp_dir().join(format!("qb-events-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            workspace.join("quant-bench.toml"),
            "[workspace]\nname = 'Events'\ndefault_universe = 'pool'\n",
        )
        .unwrap();
        let adapter = root.join("adapter");
        fs::write(&adapter, ADAPTER).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let mut catalog = Registry::default();
        catalog
            .sources
            .insert("bars".into(), Self::source(&root, "bars", false));
        catalog.sources.insert(
            "unreachable".into(),
            Self::source(&root, "unreachable", true),
        );
        if with_events {
            catalog
                .sources
                .insert("earnings".into(), Self::source(&root, "earnings", true));
        }
        catalog.universes.insert(
            "pool".into(),
            UniverseEntry {
                name: None,
                market: "US".into(),
                kind: UniverseKind::Static,
                symbols: SYMBOLS[..4].iter().map(|symbol| (*symbol).into()).collect(),
                source: None,
                membership: None,
            },
        );
        let registry = root.join("global.toml");
        catalog.save(&registry).unwrap();
        Self::write_adapter_data(&root.join("bars"), None, 0.0);
        Self::write_adapter_data(&root.join("earnings"), Some("eps_surprise"), -3.0);
        Self::write_adapter_data(&root.join("collision"), Some("bars_metric"), -3.0);
        fs::create_dir(root.join("unreachable")).unwrap();
        fs::write(root.join("unreachable/unreachable"), []).unwrap();
        let state = EngineState::load_with_registry(&workspace, &registry).unwrap();
        Self {
            root,
            workspace,
            registry,
            app: build_router(state.clone()),
            state,
        }
    }

    fn source(root: &Path, dir: &str, is_event: bool) -> SourceEntry {
        let mut source = json!({
            "name": dir, "market": "US", "timezone": "America/New_York", "currency": "USD", "adjustment": "raw",
            "path": root.join(dir), "adapter": root.join("adapter"), "frequency": "1d",
        });
        if is_event {
            source["kind"] = json!("events");
            source["frequency"] = json!("events");
            source["ffill_max_age"] = json!("2");
            source["api_key"] = json!(FIXTURE_TOKEN);
        }
        serde_json::from_value(source).unwrap()
    }

    fn write_adapter_data(dir: &Path, event: Option<&str>, revision: f64) {
        fs::create_dir_all(dir).unwrap();
        let mut description = json!({
            "market": "US", "timezone": "America/New_York", "currency": "USD", "adjustment": "raw",
            "frequency": "1d", "fields": ["open", "high", "low", "close", "volume", "bars_metric_count"],
            "natural_order": "by_time",
        });
        if let Some(field) = event {
            description["kind"] = json!("events");
            description["frequency"] = json!("");
            description["fields"] = json!([field]);
            description["categorical_fields"] = json!(["rating"]);
        }
        fs::write(
            dir.join("description.json"),
            format!("{}\n", json!({"ok":true, "result":description})),
        )
        .unwrap();
        let instruments: Vec<_> = SYMBOLS
            .iter()
            .map(|symbol| {
                json!({
                    "symbol": symbol, "start": "2024-01-02", "end": "2024-01-19",
                })
            })
            .collect();
        fs::write(
            dir.join("instruments.json"),
            format!("{}\n", json!({"ok":true, "result":instruments})),
        )
        .unwrap();
        for (filename, symbols) in [
            ("all.arrow", &SYMBOLS[..]),
            ("pool.arrow", &SYMBOLS[..4]),
            ("US-A.arrow", &SYMBOLS[0..1]),
            ("US-B.arrow", &SYMBOLS[1..2]),
            ("US-C.arrow", &SYMBOLS[2..3]),
            ("US-D.arrow", &SYMBOLS[3..4]),
            ("US-SPY.arrow", &SYMBOLS[4..5]),
        ] {
            let bytes = event.map_or_else(|| bars(symbols), |name| events(symbols, name, revision));
            fs::write(dir.join(filename), bytes).unwrap();
        }
    }

    async fn send(&self, req: Request<Body>, expected: StatusCode) -> Value {
        async fn send(
            mut service: impl axum::ServiceExt<
                Request<Body>,
                Response = axum::response::Response,
                Error = std::convert::Infallible,
            >,
            req: Request<Body>,
        ) -> axum::response::Response {
            poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
            service.call(req).await.unwrap()
        }
        let response = send(self.app.clone().into_service(), req).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 << 20).await.unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn post(&self, path: &str, actor: &str, body: Value, expected: StatusCode) -> Value {
        let mut request = Request::post(path).header(CONTENT_TYPE, "application/json");
        if actor == "agent" {
            request = request.header("x-qb-actor", actor);
        }
        self.send(
            request.body(Body::from(body.to_string())).unwrap(),
            expected,
        )
        .await
    }

    async fn get(&self, path: &str) -> Value {
        self.send(
            Request::get(path).body(Body::empty()).unwrap(),
            StatusCode::OK,
        )
        .await
    }

    async fn factor(&self, id: &str, expression: &str) {
        self.post(
            "/api/v1/factors",
            "human",
            json!({
                "id": id, "name": id, "source": {"type": "dsl", "expression": expression},
            }),
            StatusCode::CREATED,
        )
        .await;
    }

    async fn upload(&self, field: &str, expected: StatusCode) -> Value {
        let bytes = stream(vec![
            ("symbol", Arc::new(StringArray::from(SYMBOLS.to_vec()))),
            (
                "ts",
                Arc::new(Date32Array::from(vec![date(2); SYMBOLS.len()])),
            ),
            (
                field,
                Arc::new(StringArray::from(vec!["A", "A", "B", "B", "Index"])),
            ),
        ]);
        self.send(
            Request::post("/api/v1/datasets?id=labels&source=fixture")
                .header(CONTENT_TYPE, "application/vnd.apache.arrow.stream")
                .body(Body::from(bytes))
                .unwrap(),
            expected,
        )
        .await
    }

    fn panel(&self, fields: &[&str], timeframe: Timeframe) -> anyhow::Result<FactorPanel> {
        self.state.data.factor_panel_at(
            "bars",
            &UniverseSel::Registered("pool".into()),
            Some("2024-01-02"),
            Some("2024-01-19"),
            &["US:SPY".into()],
            &fields
                .iter()
                .map(|field| (*field).to_owned())
                .collect::<Vec<_>>(),
            Some(timeframe),
        )
    }

    fn requests(&self, dir: &str) -> Vec<Value> {
        fs::read_to_string(self.root.join(dir).join("requests"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn run(factor: &str) -> Value {
    json!({
        "source_id": "bars",
        "strategy": {
            "id": "event-rank", "name": "Event rank", "spec_version": 2,
            "signals": [{"factor_id": factor, "weight": 1.0}],
            "execution_overrides": {"accounting": "weights"},
            "portfolio": {"select": {"type": "rank", "long": {"type": "top_n", "n": 1}}, "sizing": {"type": "equal"},
                "rebalance_config": {"schedule": {"type": "every_n_bars", "n": 1}}}
        },
        "window": {"in_sample": ["2024-01-02", "2024-01-19"]},
        "cost_sensitivity_bps": []
    })
}

#[tokio::test]
async fn events_align_on_availability_and_drive_dsl_evaluation_and_backtests() {
    let f = Fixture::new(true);
    let fields = [
        "eps_surprise",
        "eps_surprise_count",
        "rating",
        "rating_count",
    ];
    let panel = f.panel(&fields, Timeframe::D1).unwrap();
    let s = panel.symbol_to_idx["US:A"];
    let at_bar = |bar| panel.idx(bar, s);
    let values = &panel.extra["eps_surprise"];
    let counts = &panel.extra["eps_surprise_count"];
    assert_eq!(
        [
            values[at_bar(1)],
            values[at_bar(2)],
            values[at_bar(3)],
            values[at_bar(4)]
        ],
        [7.0, 7.0, -3.0, -3.0]
    );
    assert_eq!(
        [
            counts[at_bar(1)],
            counts[at_bar(2)],
            counts[at_bar(3)],
            counts[at_bar(4)]
        ],
        [1.0, 0.0, 1.0, 0.0]
    );
    assert_eq!(panel.categorical["rating"].get(at_bar(2)), Some("listed"));
    assert_eq!(panel.extra["rating_count"][at_bar(2)], 0.0);
    assert!(values[at_bar(panel.n_dates() - 1)].is_nan());

    let req = f.requests("earnings").pop().unwrap();
    assert_eq!(req["fields"], json!(["eps_surprise", "rating"]));
    assert_eq!(req["end"], "2024-01-19");
    assert!(req["start"].as_str().unwrap() < "2024-01-02");
    let bars_request = f.requests("bars").pop().unwrap();
    assert_eq!(
        bars_request["fields"],
        json!(["open", "high", "low", "close", "volume"])
    );
    let reads = f.requests("earnings").len();
    let cached = f.panel(&fields, Timeframe::D1).unwrap();
    assert!(std::ptr::eq(&*panel, &*cached));
    assert_eq!(f.requests("earnings").len(), reads);
    f.state.data.reload().unwrap();
    assert!(!std::ptr::eq(
        &*panel,
        &*f.panel(&fields, Timeframe::D1).unwrap()
    ));
    assert_eq!(f.requests("earnings").len(), reads + 1);

    let weekly = f.panel(&["eps_surprise"], Timeframe::W1).unwrap();
    assert_eq!(weekly.extra["eps_surprise"][weekly.idx(0, s)], -3.0);
    assert_eq!(weekly.extra["eps_surprise_count"][weekly.idx(0, s)], 3.0);
    assert_eq!(weekly.extra["eps_surprise"][weekly.idx(1, s)], 1.0);
    f.factor(
        "grouped",
        "group_rank(eps_surprise + eps_surprise_count, rating)",
    )
    .await;
    f.factor("weekly", "tf('1w', eps_surprise + eps_surprise_count)")
        .await;
    f.post(
        "/api/v1/factors/grouped/evaluate",
        "human",
        json!({
            "source_id": "bars", "forward_days": 1, "quantiles": 2,
        }),
        StatusCode::OK,
    )
    .await;
    f.post(
        "/api/v1/factors/weekly/evaluate",
        "human",
        json!({
            "source_id": "bars", "forward_days": 1, "quantiles": 2,
        }),
        StatusCode::OK,
    )
    .await;
    let mut request = run("grouped");
    request["strategy"]["portfolio"]["select"]["group_by"] = json!("rating");
    request["strategy"]["portfolio"]["select"]["per_group_n"] = json!(1);
    request["strategy"]["portfolio"]["filters"] = json!(["group_rank(close, rating) >= 0"]);
    let result = f
        .post("/api/v1/runs", "human", request, StatusCode::CREATED)
        .await;
    let trades = f
        .get(&format!(
            "/api/v1/runs/{}/trades",
            result["run_id"].as_str().unwrap()
        ))
        .await;
    assert!(
        trades
            .as_array()
            .unwrap()
            .iter()
            .any(|trade| trade["symbol"] == "US:A")
    );
    assert!(
        trades
            .as_array()
            .unwrap()
            .iter()
            .any(|trade| trade["symbol"] == "US:B")
    );
}

#[tokio::test]
async fn field_registry_and_primary_source_reject_collisions_and_agent_preflight_preserves_budget()
{
    if !isolated_trust(
        "field_registry_and_primary_source_reject_collisions_and_agent_preflight_preserves_budget",
    ) {
        return;
    }
    let f = Fixture::new(true);
    trust_new_workspace(&f.workspace, &f.registry).unwrap();
    f.state.data.reload().unwrap();
    assert!(
        f.upload("eps_surprise_count", StatusCode::BAD_REQUEST)
            .await["error"]
            .as_str()
            .unwrap()
            .contains("earnings")
    );
    let mut collision = serde_json::to_value(Fixture::source(&f.root, "collision", true)).unwrap();
    collision["id"] = json!("collision");
    collision["force"] = json!(true);
    let error = f
        .post(
            "/api/v1/sources",
            "human",
            collision,
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("bars_metric_count")
    );
    let mut duplicate = serde_json::to_value(Fixture::source(&f.root, "earnings", true)).unwrap();
    duplicate["id"] = json!("duplicate");
    let error = f
        .post(
            "/api/v1/sources",
            "human",
            duplicate,
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(error["error"].as_str().unwrap().contains("eps_surprise"));

    let other = Fixture::new(false);
    trust_new_workspace(&other.workspace, &other.registry).unwrap();
    other.state.data.reload().unwrap();
    other
        .upload("eps_surprise_count", StatusCode::CREATED)
        .await;
    let mut late = serde_json::to_value(Fixture::source(&other.root, "earnings", true)).unwrap();
    late["id"] = json!("earnings");
    let error = other
        .post(
            "/api/v1/sources",
            "human",
            late.clone(),
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("eps_surprise_count")
    );
    other.upload("independent", StatusCode::CREATED).await;
    other
        .post("/api/v1/sources", "human", late, StatusCode::CREATED)
        .await;
    other
        .post(
            "/api/v1/sources/earnings/validate",
            "human",
            json!({}),
            StatusCode::OK,
        )
        .await;

    f.factor("earnings_score", "eps_surprise + eps_surprise_count")
        .await;
    f.factor("missing_field", "eps_surprise + never_declared")
        .await;
    let mut wrong_source = run("earnings_score");
    wrong_source["source_id"] = json!("earnings");
    f.post(
        "/api/v1/runs",
        "human",
        wrong_source,
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.post(
        "/api/v1/factors/earnings_score/evaluate",
        "human",
        json!({"source_id":"earnings"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.post(
        "/api/v1/factors/correlation",
        "human",
        json!({"source_id":"earnings","factor_ids":["earnings_score", "missing_field"]}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.post(
        "/api/v1/bars",
        "human",
        json!({
            "source_id":"unreachable", "symbols":["US:A"], "start":"2024-01-02", "end":"2024-01-19",
        }),
        StatusCode::BAD_REQUEST,
    )
    .await;

    f.post("/api/v1/hypotheses", "agent", json!({
        "id":"study", "title":"Event factor", "statement":"Availability may predict the next return",
    }), StatusCode::CREATED).await;
    let mut request = run("missing_field");
    request["hypothesis_id"] = json!("study");
    request["window"] = json!({
        "in_sample":["2024-01-02","2024-01-08"], "out_of_sample":["2024-01-09","2024-01-19"],
    });
    let reads = f.requests("earnings").len();
    let error = f
        .post(
            "/api/v1/runs",
            "agent",
            request.clone(),
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(error["error"].as_str().unwrap().contains("never_declared"));
    assert_eq!(f.requests("earnings").len(), reads);
    assert_eq!(
        f.get("/api/v1/hypotheses/study").await["hypothesis"]["oos_used"],
        0
    );
    request["strategy"]["signals"][0]["factor_id"] = json!("earnings_score");
    f.post("/api/v1/runs", "agent", request, StatusCode::CREATED)
        .await;
    assert_eq!(
        f.get("/api/v1/hypotheses/study").await["hypothesis"]["oos_used"],
        1
    );
}

#[tokio::test]
async fn bars_only_evidence_retains_legacy_hash_and_never_describes_event_adapters() {
    let f = Fixture::new(true);
    f.factor("price", "close + bars_metric_count").await;
    let original = f
        .post("/api/v1/runs", "human", run("price"), StatusCode::CREATED)
        .await;
    let id = original["run_id"].as_str().unwrap();
    let raw = f.state.store.get_run_replay_json(id).unwrap().unwrap();
    assert!(!raw.contains("event_sources"));
    let replay = f
        .post(
            &format!("/api/v1/runs/{id}/replay"),
            "human",
            json!({}),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(replay["reproduced"], true);
    let new_id = replay["replay_run_id"].as_str().unwrap();
    let old = f.get(&format!("/api/v1/runs/{id}/evidence")).await;
    let new = f.get(&format!("/api/v1/runs/{new_id}/evidence")).await;
    assert_eq!(old["params_sha256"], new["params_sha256"]);
    assert!(old["source_snapshot"].get("kind").is_none());
    assert!(!f.root.join("earnings/probes").exists());
    assert!(!f.root.join("unreachable/probes").exists());
}

#[tokio::test]
async fn replay_uses_only_redacted_frozen_events_and_tracks_coarse_panel_drift() {
    if !isolated_trust("replay_uses_only_redacted_frozen_events_and_tracks_coarse_panel_drift") {
        return;
    }
    let f = Fixture::new(true);
    f.upload("dataset_sector", StatusCode::CREATED).await;
    f.factor(
        "frozen",
        "group_rank(close, dataset_sector) + tf('1w', eps_surprise + eps_surprise_count)",
    )
    .await;
    let run = f
        .post("/api/v1/runs", "human", run("frozen"), StatusCode::CREATED)
        .await;
    let id = run["run_id"].as_str().unwrap();
    let raw = f.state.store.get_run_replay_json(id).unwrap().unwrap();
    assert!(raw.contains("\"event_sources\":{\"earnings\":"));
    assert!(raw.contains("<redacted>") && !raw.contains(FIXTURE_TOKEN));
    let init: Value = serde_json::from_slice(&fs::read(f.root.join("earnings/init.json")).unwrap()).unwrap();
    assert_eq!(init["op"], "init");
    assert!(init["args"]["api_key"] == FIXTURE_TOKEN);
    let argv = fs::read_to_string(f.root.join("earnings/argv")).unwrap();
    assert!(!argv.contains("--api_key") && !argv.contains(FIXTURE_TOKEN));
    assert!(!raw.contains("\"unreachable\""));
    let old = f.get(&format!("/api/v1/runs/{id}/evidence")).await;
    assert_eq!(old["datasets"].as_array().unwrap().len(), 1);
    assert_eq!(old["dataset_coarse_hashes"].as_array().unwrap().len(), 1);
    let path = format!("/api/v1/runs/{id}/replay");
    let identical = f.post(&path, "human", json!({}), StatusCode::CREATED).await;
    assert_eq!(identical["reproduced"], true);

    f.state
        .data
        .update_registry(|registry| {
            registry.sources.get_mut("earnings").unwrap().ffill_max_age = Some("1".into());
            Ok(())
        })
        .unwrap();
    let reads = f.requests("earnings").len();
    f.post(&path, "human", json!({}), StatusCode::CONFLICT)
        .await;
    assert_eq!(f.requests("earnings").len(), reads);
    trust_new_workspace(&f.workspace, &f.registry).unwrap();
    f.state.data.reload().unwrap();
    let frozen = f.post(&path, "human", json!({}), StatusCode::CREATED).await;
    assert_eq!(frozen["reproduced"], true);
    let new = f
        .get(&format!(
            "/api/v1/runs/{}/evidence",
            frozen["replay_run_id"].as_str().unwrap()
        ))
        .await;
    assert_eq!(old["params_sha256"], new["params_sha256"]);

    Fixture::write_adapter_data(&f.root.join("earnings"), Some("eps_surprise"), -300.0);
    let drift = f.post(&path, "human", json!({}), StatusCode::CREATED).await;
    assert_eq!(drift["reproduced"], false);
    assert!(
        drift["mismatched_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol == "US:A")
    );
}

#[test]
fn revoking_a_local_event_source_rejects_cached_panels_and_interrupts_an_inflight_event_read() {
    if !isolated_trust(
        "revoking_a_local_event_source_rejects_cached_panels_and_interrupts_an_inflight_event_read",
    ) {
        return;
    }
    let f = Fixture::new(false);
    let mut local = Registry::default();
    local.sources.insert(
        "earnings".into(),
        Fixture::source(&f.root, "earnings", true),
    );
    local.save(&f.workspace.join("registry.toml")).unwrap();
    f.state.data.reload().unwrap();
    assert!(f.panel(&["eps_surprise"], Timeframe::D1).is_err());
    assert!(!f.root.join("earnings/probes").exists());

    let (_, status) = workspace_status(&f.workspace, &f.registry).unwrap();
    trust_workspace(&f.workspace, &f.registry, status.registry_sha256.as_deref()).unwrap();
    f.state.data.reload().unwrap();
    f.panel(&["eps_surprise"], Timeframe::D1).unwrap();
    let reads = f.requests("earnings").len();
    fs::write(f.root.join("earnings/pause-read"), []).unwrap();
    std::thread::scope(|scope| {
        let read = scope.spawn(|| f.panel(&["eps_surprise_count"], Timeframe::D1));
        let deadline = Instant::now() + Duration::from_secs(5);
        while f.requests("earnings").len() == reads && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = f.requests("earnings").len();
        let revoked = untrust_workspace(&f.workspace).and_then(|_| f.state.data.reload());
        fs::remove_file(f.root.join("earnings/pause-read")).unwrap();
        assert_eq!(started, reads + 1);
        revoked.unwrap();
        assert!(read.join().unwrap().is_err());
    });
    assert!(f.panel(&["eps_surprise"], Timeframe::D1).is_err());
    assert_eq!(f.requests("earnings").len(), reads + 1);
}
