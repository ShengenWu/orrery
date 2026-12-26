#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::{Datelike, Days, NaiveDate};
use qb_schema::{
    Actor, BacktestRunSummary, CreateHypothesisRequest, FactorSpec, MetricDistribution,
    ReplayResult, RunEvidence, RunPurpose, SweepDetail, SweepRowStatus, SweepStatus, SweepSummary,
    TradeRecord, sha256_hex,
};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    fs,
    future::poll_fn,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

const SYMBOLS: [&str; 4] = ["US:A", "US:B", "US:C", "US:SPY"];
const FIELDS: [&str; 7] = ["open", "high", "low", "close", "volume", "alpha", "beta"];
const WINDOW: [&str; 2] = ["2024-01-04", "2024-01-16"];

struct Fixture {
    root: PathBuf,
    state: Arc<EngineState>,
    app: Router,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self { Self::with_legacy(false) }

    fn with_legacy(legacy:bool) -> Self {
        let root = std::env::temp_dir().join(format!("qb-sweep-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Sweep study'\ndefault_universe = 'test'\n",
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
            printf '%s\n' "$request" >> "$3/reads"
            printf '%s\n' '{"ok":true,"stream":true}'
            start=$(printf '%s\n' "$request" | sed -n 's/.*"start":"\([^"]*\)".*/\1/p')
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            dir="$3/bar-messages"
            if [ -d "$3/bar-messages-without-c" ]; then
                case "$request" in
                    *'"US:C"'*) ;;
                    *) dir="$3/bar-messages-without-c" ;;
                esac
            fi
            cat "$dir/schema"
            for file in "$dir/"*.ipc; do
                day=${file##*/}
                day=${day%.ipc}
                [ -n "$start" ] && [ "$day" \< "$start" ] && continue
                [ -n "$end" ] && [ "$day" \> "$end" ] && continue
                cat "$file"
            done
            cat "$dir/end" ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!(
                r#"[sources.test]
name = "Test bars"
market = "US"
frequency = "1d"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = "{}"
adapter = "{}"

[universes.test]
market = "US"
type = "static"
symbols = ["US:A", "US:B", "US:C", "US:SPY"]
"#,
                root.display(),
                adapter.display(),
            ),
        )
        .unwrap();
        let description = json!({
            "market": "US", "frequency": "1d", "timezone": "America/New_York",
            "currency": "USD", "adjustment": "raw", "fields": FIELDS, "natural_order": "by_time",
        });
        let instruments = SYMBOLS
            .map(|symbol| json!({"symbol":symbol, "start":"2022-01-03", "end":"2024-02-09"}));
        for (file, value) in [
            ("description.json", description),
            ("instruments.json", json!(instruments)),
        ] {
            fs::write(
                root.join(file),
                format!("{}\n", json!({"ok":true,"result":value})),
            )
            .unwrap();
        }
        write_bars(&root, None);
        let mut state = EngineState::load_with_registry(&root, &registry).unwrap();
        if legacy { std::sync::Arc::get_mut(&mut state).unwrap().data.use_legacy_segments(); }
        let app = build_router(state.clone());
        let fixture = Self { root, state, app };
        for field in ["close", "alpha", "beta"] {
            fixture.factor(field, json!({"type":"dsl","expression":field}));
        }
        fixture
    }

    fn set_frequency(&self, frequency: &str) {
        self.state
            .data
            .update_registry(|registry| {
                registry.sources.get_mut("test").unwrap().frequency = frequency.into();
                Ok(())
            })
            .unwrap();
        let desc_path = self.root.join("description.json");
        let mut description: Value =
            serde_json::from_slice(&fs::read(&desc_path).unwrap()).unwrap();
        description["result"]["frequency"] = json!(frequency);
        fs::write(desc_path, format!("{description}\n")).unwrap();
    }

    fn use_hourly_source(&self) {
        self.set_frequency("1h");
        let start = NaiveDate::parse_from_str(WINDOW[0], "%Y-%m-%d").unwrap();
        let end = NaiveDate::parse_from_str(WINDOW[1], "%Y-%m-%d").unwrap();
        let rows: Vec<_> = start
            .iter_days()
            .take_while(|date| *date <= end)
            .filter(|date| date.weekday().number_from_monday() <= 5)
            .flat_map(|date| {
                [14, 15].into_iter().flat_map(move |hour| {
                    SYMBOLS
                        .into_iter()
                        .enumerate()
                        .map(move |(index, symbol)| (date, hour, index, symbol))
                })
            })
            .collect();
        let times: ArrayRef = Arc::new(
            TimestampMillisecondArray::from_iter_values(rows.iter().map(|(date, hour, _, _)| {
                date.and_hms_opt(*hour, 30, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis()
            }))
            .with_timezone("UTC"),
        );
        let mut fields = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", times.data_type().clone(), false),
        ];
        let mut cols: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.3))),
            times,
        ];
        for field in &FIELDS[..5] {
            fields.push(Field::new(*field, DataType::Float64, false));
            cols.push(Arc::new(Float64Array::from_iter_values(rows.iter().map(
                |(date, hour, index, _)| {
                    let price = 50.0 + (date.day() + hour) as f64 + 10.0 * *index as f64;
                    match *field {
                        "high" => price + 1.0,
                        "low" => price - 1.0,
                        "volume" => 1_000_000.0,
                        _ => price,
                    }
                },
            ))));
        }
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).unwrap();
        let dates = rows.iter().map(|row| row.0).collect::<Vec<_>>();
        write_bar_messages(&self.root, &batch, &dates);
    }

    fn timed_bars(
        &self,
        native: &str,
        start: NaiveDate,
        end: NaiveDate,
        early: Option<NaiveDate>,
        early_close: Option<NaiveDate>,
    ) {
        self.set_frequency(native);
        let rows: Vec<_> = start
            .iter_days()
            .take_while(|date| *date <= end)
            .filter(|date| date.weekday().number_from_monday() <= 5)
            .flat_map(|date| {
                let minutes: &[u32] = if native == "4h" {
                    &[870, 1110]
                } else if early_close == Some(date) {
                    &[810, 1015]
                } else if early == Some(date) {
                    &[810, 1040, 1050, 1195]
                } else {
                    &[810, 1045, 1050, 1195]
                };
                minutes.iter().enumerate().flat_map(move |(slot, &time)| {
                    SYMBOLS
                        .into_iter()
                        .enumerate()
                        .map(move |(symbol_index, symbol)| {
                            let ts = date
                                .and_hms_opt(time / 60, time % 60, 0)
                                .unwrap()
                                .and_utc()
                                .timestamp_millis();
                            (date, ts, slot, symbol_index, symbol)
                        })
                })
            })
            .collect();
        let times = TimestampMillisecondArray::from_iter_values(rows.iter().map(|row| row.1))
            .with_timezone("UTC");
        let mut columns: Vec<(&str, ArrayRef)> = vec![
            (
                "symbol",
                Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.4))),
            ),
            ("ts", Arc::new(times)),
        ];
        for name in &FIELDS[..5] {
            columns.push((
                name,
                Arc::new(Float64Array::from_iter_values(rows.iter().map(|row| {
                    let day = (row.0 - start).num_days() as f64;
                    let price = 90.0
                        + 1.3 * (row.3 + row.2) as f64
                        + day * 0.04
                        + (day / (4.0 + row.3 as f64)).sin() * 3.0;
                    match *name {
                        "high" => price + 1.0,
                        "low" => price - 1.0,
                        "volume" => 1_000_000.0,
                        _ => price,
                    }
                }))),
            ));
        }
        let batch = RecordBatch::try_from_iter(columns).unwrap();
        let dates = rows.iter().map(|row| row.0).collect::<Vec<_>>();
        write_bar_messages(&self.root, &batch, &dates);
    }

    fn dataset(&self, id: &str, field: &str, version: f64) -> qb_schema::DatasetInfo {
        let days = NaiveDate::from_ymd_opt(2023, 1, 1)
            .unwrap()
            .iter_days()
            .take(420);
        let rows: Vec<_> = days
            .flat_map(|day| {
                SYMBOLS
                    .into_iter()
                    .enumerate()
                    .map(move |(index, symbol)| (day, index, symbol))
            })
            .collect();
        let batch = RecordBatch::try_from_iter([
            (
                "symbol",
                Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))) as ArrayRef,
            ),
            (
                "ts",
                Arc::new(Date32Array::from_iter_values(
                    rows.iter().map(|row| row.0.to_epoch_days()),
                )),
            ),
            (
                field,
                Arc::new(StringArray::from_iter_values(
                    rows.iter()
                        .map(|row| format!("group-{}", version + (row.1 / 2) as f64)),
                )),
            ),
        ])
        .unwrap();
        let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
        writer.write(&batch).unwrap();
        qb_data::dataset::register_from_ipc(
            &self.state.data,
            id,
            None,
            "sweep test".into(),
            writer.into_inner().unwrap().as_slice(),
        )
        .unwrap()
    }

    fn factor(&self, id: &str, source: Value) {
        let mut factor: FactorSpec = serde_json::from_value(json!({
            "id":id, "name":id, "source":source,
        }))
        .unwrap();
        if matches!(factor.source, qb_schema::FactorSource::Dsl { .. }) {
            qb_factor::enrich_factor(&mut factor, &self.root).unwrap();
        }
        self.state.store.upsert_factor(&factor).unwrap();
    }

    fn hypothesis(&self) -> String {
        self.state
            .store
            .create_hypothesis(
                CreateHypothesisRequest {
                    id: Some("sweep-study".into()),
                    title: "Sweep study".into(),
                    statement: "Selection is robust across nearby settings".into(),
                    family: Some("sweep-family".into()),
                    created_by: None,
                },
                Actor::Agent,
            )
            .unwrap()
            .id
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        actor: Actor,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if actor == Actor::Agent {
            request = request.header("x-qb-actor", "agent");
        }
        let raw = match body {
            Some(value) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let app = self.app.clone().into_service::<Body>();
        let response = send(app, request.body(raw).unwrap()).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        (status, body)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> T {
        let (status, body) = self.request(Method::GET, path, None, Actor::Human).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        serde_json::from_value(body).unwrap()
    }

    async fn start(&self, request: Value, actor: Actor) -> SweepSummary {
        let (status, body) = self
            .request(Method::POST, "/api/v1/sweeps", Some(request), actor)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let summary: SweepSummary = serde_json::from_value(body).unwrap();
        assert_eq!(summary.status, SweepStatus::Running);
        summary
    }

    async fn wait(&self, id: &str) -> SweepDetail {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let detail: SweepDetail = self.get(&format!("/api/v1/sweeps/{id}")).await;
                if detail.summary.status != SweepStatus::Running {
                    assert!(detail.summary.finished_at.is_some());
                    assert_eq!(
                        detail.summary.completed_combos
                            + detail.summary.failed_combos
                            + detail.summary.cancelled_combos,
                        detail.summary.total_combos,
                    );
                    return detail;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("sweep did not finish")
    }

    async fn reject(&self, request: Value, actor: Actor) -> Value {
        let (status, body) = self
            .request(Method::POST, "/api/v1/sweeps", Some(request), actor)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        body
    }

    async fn replay(&self, run_id: &str) -> ReplayResult {
        let (status, body) = self
            .request(
                Method::POST,
                &format!("/api/v1/runs/{run_id}/replay"),
                Some(json!({})),
                Actor::Human,
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let result: ReplayResult = serde_json::from_value(body).unwrap();
        assert!(result.reproduced && result.evidence_verified, "{result:?}");
        result
    }

    fn reads(&self) -> Vec<Value> {
        fs::read_to_string(self.root.join("reads"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn sqlite(&self, sql: &str) -> String {
        let output = Command::new("sqlite3")
            .arg(
                self.state
                    .config
                    .state_dir_path(&self.root)
                    .join("state.sqlite"),
            )
            .arg(sql)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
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

fn write_bars(root: &Path, closed: Option<NaiveDate>) {
    write_daily_bars(&root.join("bar-messages"), closed, true);
}

fn write_daily_bars(dir: &Path, closed: Option<NaiveDate>, include_c: bool) {
    let start = NaiveDate::from_ymd_opt(2022, 1, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2024, 2, 9).unwrap();
    let rows: Vec<_> = (0..=(end - start).num_days() as u64)
        .map(|offset| start.checked_add_days(Days::new(offset)).unwrap())
        .filter(|date| date.weekday().number_from_monday() <= 5 && Some(*date) != closed)
        .flat_map(|date| {
            SYMBOLS
                .into_iter()
                .enumerate()
                .filter(move |(_, symbol)| include_c || *symbol != "US:C")
                .map(move |(index, symbol)| (date, index, symbol))
        })
        .collect();
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", DataType::Date32, false),
    ];
    let mut cols: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
        Arc::new(Date32Array::from_iter_values(
            rows.iter().map(|row| row.0.to_epoch_days()),
        )),
    ];
    for name in FIELDS {
        fields.push(Field::new(name, DataType::Float64, false));
        cols.push(Arc::new(Float64Array::from_iter_values(rows.iter().map(
            |&(date, index, _)| {
                let day = f64::from(date.to_epoch_days() - start.to_epoch_days());
                let index = index as f64;
                let price = 30.0 + 10.0 * index + 0.04 * day + (day / (3.0 + index)).sin() * 3.0;
                match name {
                    "high" => price + 1.0,
                    "low" => price - 1.0,
                    "volume" => 1_000_000.0,
                    "alpha" => (day / 4.0 + index).sin(),
                    "beta" => (day / 7.0 + index).cos(),
                    _ => price,
                }
            },
        ))));
    }
    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).unwrap();
    let dates = rows.iter().map(|row| row.0).collect::<Vec<_>>();
    write_bar_messages_at(dir, &batch, &dates);
}

fn write_bar_messages(root: &Path, batch: &RecordBatch, dates: &[NaiveDate]) {
    write_bar_messages_at(&root.join("bar-messages"), batch, dates);
}

fn write_bar_messages_at(dir: &Path, batch: &RecordBatch, dates: &[NaiveDate]) {
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir(&dir).unwrap();
    // The fixture emits every symbol at every timestamp. Publish actual
    // positive-price anchors, so the adapter's original single-read budget
    // applies even for long windows. Never infer density from endpoints.
    if dir.file_name().unwrap()=="bar-messages" {
        let mut days=dates.to_vec();
        days.dedup();
        let instruments=SYMBOLS.map(|symbol|json!({"symbol":symbol,"start":days.first(),"end":days.last(),
            "identity_evidence":[{"event":"observed_sessions","source":"test","symbol":symbol,"days":days}]}));
        fs::write(dir.parent().unwrap().join("instruments.json"),format!("{}\n",json!({"ok":true,"result":instruments}))).unwrap();
    }
    let mut offset = 0;
    for day in dates.chunk_by(|left, right| left == right) {
        let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
        let schema_end = writer.get_ref().len();
        writer.write(&batch.slice(offset, day.len())).unwrap();
        let batch_end = writer.get_ref().len();
        let stream = writer.into_inner().unwrap();
        if offset == 0 {
            fs::write(dir.join("schema"), &stream[..schema_end]).unwrap();
            fs::write(dir.join("end"), &stream[batch_end..]).unwrap();
        }
        fs::write(
            dir.join(format!("{}.ipc", day[0])),
            &stream[schema_end..batch_end],
        )
        .unwrap();
        offset += day.len();
    }
}

fn request() -> Value {
    json!({
        "kind":{"type":"grid","axes":[
            {"pointer":"/portfolio/select/long/n", "values":[1,2]},
            {"pointer":"/signals/0/factor_id", "values":["alpha","beta","close"]},
        ]},
        "base":{
            "source_id":"test", "universe_id":"test", "timeframe":"1d",
            "strategy":{
                "id":"selection-sweep", "name":"Selection sweep", "spec_version":2,
                "execution_overrides":{"accounting":"weights"},
                "signals":[{"factor_id":"close", "weight":1.0}],
                "portfolio":{
                    "select":{"type":"rank","long":{"type":"top_n","n":1}},
                    "sizing":{"type":"equal"},
                },
            },
            "window":{"in_sample":WINDOW},
            "cost_sensitivity_bps":[],
        },
    })
}

fn walk(train: u32, test: u32, step: u32, anchored: bool) -> Value {
    let mut body = request();
    body["kind"] = json!({
        "type":"walk_forward", "train_bars":train, "test_bars":test, "step_bars":step, "anchored":anchored,
    });
    body
}

fn assert_distribution(distribution: &MetricDistribution, values: impl Iterator<Item = f64>) {
    let mut values = values.collect::<Vec<_>>();
    values.sort_by(f64::total_cmp);
    assert_eq!(values.len(), 6);
    assert_eq!(distribution.count, 6);
    for (actual, expected) in [
        (distribution.min, values[0]),
        (distribution.q25, 0.75 * values[1] + 0.25 * values[2]),
        (distribution.median, (values[2] + values[3]) / 2.0),
        (distribution.q75, 0.25 * values[3] + 0.75 * values[4]),
        (distribution.max, values[5]),
    ] {
        assert!((actual - expected).abs() < 1e-12, "{actual} vs {expected}");
    }
}

#[tokio::test]
async fn grid_shares_projection_and_persists_children_heatmap_trials_and_replay() {
    let fixture = Fixture::new();
    let hypothesis = fixture.hypothesis();
    let mut body = request();
    body["base"]["hypothesis_id"] = json!(hypothesis);
    let before: Value = fixture.get("/api/v1/trials").await;
    let family: Value = fixture
        .get(&format!("/api/v1/hypotheses/{hypothesis}"))
        .await;
    let accepted = fixture.start(body, Actor::Agent).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.status, SweepStatus::Completed, "{study:?}");
    assert_eq!(study.summary.completed_combos, 6);
    assert_eq!(study.summary.actor, Actor::Agent);
    assert_eq!(study.rows.len(), 6);
    let reads = fixture.reads();
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(
        reads[0]["fields"]
            .as_array()
            .unwrap()
            .contains(&json!("alpha"))
    );
    assert!(
        reads[0]["fields"]
            .as_array()
            .unwrap()
            .contains(&json!("beta"))
    );

    let runs: Vec<BacktestRunSummary> = fixture
        .get(&format!("/api/v1/runs?sweep_id={}", accepted.sweep_id))
        .await;
    let unfiltered: Vec<BacktestRunSummary> = fixture.get("/api/v1/runs").await;
    let without: Vec<BacktestRunSummary> = fixture
        .get("/api/v1/runs?exclude_sweep_children=true")
        .await;
    assert!(without.is_empty());
    assert_eq!((runs.len(), unfiltered.len()), (6, 6));

    let after: Value = fixture.get("/api/v1/trials").await;
    assert_eq!(
        after["total_trials"].as_u64().unwrap() - before["total_trials"].as_u64().unwrap(),
        6
    );
    let detail: Value = fixture
        .get(&format!("/api/v1/hypotheses/{hypothesis}"))
        .await;
    assert_eq!(
        detail["family_trials"].as_u64().unwrap() - family["family_trials"].as_u64().unwrap(),
        6
    );
    assert_eq!(detail["hypothesis"]["status"], "active");
    assert_eq!(detail["hypothesis"]["oos_used"], 0);

    let heatmap = study.heatmap.unwrap();
    assert_eq!(heatmap.x_pointer, "/portfolio/select/long/n");
    assert_eq!(heatmap.y_pointer, "/signals/0/factor_id");
    assert_eq!(heatmap.x_values, vec![json!(1), json!(2)]);
    assert_eq!(
        heatmap.y_values,
        vec![json!("alpha"), json!("beta"), json!("close")]
    );
    assert_eq!(
        heatmap.sharpe.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![2, 2, 2]
    );
    let mut shared_hash = None;
    for row in &study.rows {
        assert_eq!(row.status, SweepRowStatus::Completed);
        let id = row.run_id.as_deref().unwrap();
        let run = runs.iter().find(|run| run.run_id == id).unwrap();
        assert_eq!(run.sweep_id.as_deref(), Some(accepted.sweep_id.as_str()));
        assert_eq!(run.combo_index, Some(row.combo_index));
        assert_eq!(run.purpose, Some(RunPurpose::Research));
        let evidence: RunEvidence = fixture.get(&format!("/api/v1/runs/{id}/evidence")).await;
        assert_eq!(evidence.run_id, id);
        let (bytes, digest) = fixture.state.store.load_run_evidence(id).unwrap().unwrap();
        assert_eq!(run.evidence_sha256, digest);
        assert_eq!(digest.unwrap(), sha256_hex(&bytes));
        assert_eq!(
            shared_hash.get_or_insert(evidence.data_hash.clone()),
            &evidence.data_hash
        );
        let (y, x) = (
            (row.combo_index / 2) as usize,
            (row.combo_index % 2) as usize,
        );
        assert_eq!(heatmap.sharpe[y][x], row.sharpe);
        assert_eq!(heatmap.cagr[y][x], row.cagr);
        assert_eq!(heatmap.total_return[y][x], row.total_return);
    }
    let rows = &study.rows;
    assert_distribution(
        study.stats.sharpe.as_ref().unwrap(),
        rows.iter().map(|row| row.sharpe.unwrap()),
    );
    assert_distribution(
        study.stats.cagr.as_ref().unwrap(),
        rows.iter().map(|row| row.cagr.unwrap()),
    );
    assert_distribution(
        study.stats.max_drawdown.as_ref().unwrap(),
        rows.iter().map(|row| row.max_drawdown.unwrap()),
    );
    assert_distribution(
        study.stats.total_return.as_ref().unwrap(),
        rows.iter().map(|row| row.total_return.unwrap()),
    );

    let last_id = rows[5].run_id.as_deref().unwrap(); // close uses neither custom field.
    let replay = fixture.replay(last_id).await;
    assert!(replay.mismatched_symbols.is_empty());
    assert_eq!(fixture.reads().len(), 2);
    let listed: Vec<SweepSummary> = fixture.get("/api/v1/sweeps").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].sweep_id, accepted.sweep_id);

    fixture.sqlite(&format!(
        "UPDATE runs SET summary_json = json_set(summary_json, '$.replay_inputs.shared_read.end', '2024-01-17') WHERE run_id = '{last_id}'"
    ));
    let (status, _) = fixture
        .request(
            Method::POST,
            &format!("/api/v1/runs/{last_id}/replay"),
            Some(json!({})),
            Actor::Human,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(fixture.reads().len(), 2);
}

#[tokio::test]
async fn walk_forward_uses_actual_bars_and_replay_trades_only_inside_test() {
    let fixture = Fixture::new();
    for anchored in [false, true] {
        let accepted = fixture.start(walk(3, 2, 2, anchored), Actor::Human).await;
        let study = fixture.wait(&accepted.sweep_id).await;
        assert_eq!(study.summary.status, SweepStatus::Completed, "{study:?}");
        assert!(study.heatmap.is_none());
        let starts = ["2024-01-04", "2024-01-08", "2024-01-10"];
        let ends = ["2024-01-08", "2024-01-10", "2024-01-12"];
        let tests = [
            ["2024-01-09", "2024-01-10"],
            ["2024-01-11", "2024-01-12"],
            ["2024-01-15", "2024-01-16"],
        ];
        assert_eq!(study.rows.len(), tests.len());
        for (index, row) in study.rows.iter().enumerate() {
            assert_eq!(
                row.params["train_window"],
                json!([
                    if anchored { starts[0] } else { starts[index] },
                    ends[index]
                ])
            );
            assert_eq!(row.params["test_window"], json!(tests[index]));
            assert_eq!(row.params["anchored"], json!(anchored));
            let id = row.run_id.as_deref().unwrap();
            let saved: BacktestRunSummary = fixture.get(&format!("/api/v1/runs/{id}")).await;
            assert_eq!(saved.window.in_sample, tests[index]);
            assert!(!saved.window.has_oos());
            assert_trades(&fixture, id, tests[index]);
        }
    }
    // The same base projection is cached between rolling and anchored studies.
    assert_eq!(fixture.reads().len(), 1);

    fixture.factor(
        "long",
        json!({"type":"dsl","expression":"ts_ema(close, 430)"}),
    );
    let mut body = walk(3, 4, 9, false);
    body["base"]["strategy"]["signals"][0]["factor_id"] = json!("long");
    let accepted = fixture.start(body, Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.status, SweepStatus::Completed, "{study:?}");
    assert_eq!(study.rows.len(), 1);
    assert!(fixture.reads()[1]["start"].as_str().unwrap() < "2022-11-30");
    let id = study.rows[0].run_id.as_deref().unwrap();
    let replay = fixture.replay(id).await;
    assert_trades(&fixture, id, ["2024-01-09", "2024-01-12"]);
    assert_trades(
        &fixture,
        &replay.replay_run_id,
        ["2024-01-09", "2024-01-12"],
    );
    let reads = fixture.reads();
    assert_eq!(reads.len(), 3);
    assert_eq!(reads[1]["start"], reads[2]["start"]);
    assert_eq!(reads[1]["end"], reads[2]["end"]);

    let mut exact = walk(4, 4, 1, false);
    exact["base"]["window"]["in_sample"] = json!(["2024-01-04T12:00:00Z", "2024-01-16T12:00:00Z"]);
    let accepted = fixture.start(exact, Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.rows.len(), 1);
    assert_eq!(study.rows[0].params["train_start"], "2024-01-05");
    assert_eq!(study.rows[0].params["test_end"], "2024-01-16");
    let replay = fixture
        .replay(study.rows[0].run_id.as_deref().unwrap())
        .await;
    assert_trades(
        &fixture,
        &replay.replay_run_id,
        ["2024-01-11", "2024-01-16"],
    );
}

fn assert_trades(fixture: &Fixture, run_id: &str, [start, end]: [&str; 2]) {
    let trades: Vec<TradeRecord> = fixture
        .state
        .store
        .query_trades(run_id, None, None, None, 100)
        .unwrap();
    assert!(!trades.is_empty());
    assert!(
        trades
            .iter()
            .all(|trade| (start..=end).contains(&trade.date.as_str())),
        "{trades:?}"
    );
}

#[tokio::test]
async fn zero_and_excess_folds_read_sample_once_without_research_writes() {
    let fixture = Fixture::new();
    let hypothesis = fixture.hypothesis();
    let sql = "SELECT (SELECT count(*) FROM runs), (SELECT count(*) FROM factor_evals),
        (SELECT count(*) FROM oos_accesses), (SELECT count(*) FROM oos_access_v2),
        (SELECT count(*) FROM sweeps), (SELECT status || ':' || oos_used FROM hypotheses)";
    let before = fixture.sqlite(sql);
    assert_eq!(before, "0|0|0|0|0|draft:0");
    let mut zero = walk(8, 2, 1, false);
    zero["base"]["hypothesis_id"] = json!(hypothesis);
    let output = fixture.reject(zero, Actor::Agent).await.to_string();
    assert!(
        output.contains("9 根 bar") && output.contains("0 折"),
        "{output}"
    );
    assert_eq!(fixture.sqlite(sql), before);
    let reads = fixture.reads();
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0]["end"], WINDOW[1]);

    let mut excess = walk(3, 2, 1, true);
    excess["base"]["hypothesis_id"] = json!(hypothesis);
    excess["max_combinations"] = json!(2);
    let output = fixture.reject(excess, Actor::Agent).await.to_string();
    assert!(
        output.contains("9 根 bar") && output.contains("5 折") && output.contains("上限 2"),
        "{output}"
    );
    assert_eq!(fixture.sqlite(sql), before);
    assert_eq!(fixture.reads(), reads);

    let mut empty = walk(3, 2, 1, false);
    empty["base"]["hypothesis_id"] = json!(hypothesis);
    empty["base"]["window"]["in_sample"] = json!(["2021-01-04", "2021-01-15"]);
    let output = fixture.reject(empty, Actor::Agent).await.to_string();
    assert!(
        output.contains("0 根 bar") && output.contains("0 折"),
        "{output}"
    );
    assert_eq!(fixture.sqlite(sql), before);
    assert_eq!(fixture.reads().len(), 2);
}

#[tokio::test]
async fn preflight_rejects_invalid_inputs_before_any_market_read() {
    let fixture = Fixture::new();
    let hypothesis = fixture.hypothesis();
    fixture.reject(request(), Actor::Agent).await;
    for oos in [
        ["2024-02-01", "2024-02-02"],
        ["2024-02-01", ""],
        ["", "2024-02-02"],
    ] {
        let mut body = request();
        body["base"]["window"]["out_of_sample"] = json!(oos);
        fixture.reject(body, Actor::Human).await;
    }
    for (pointer, values) in [
        ("", json!([1])),
        ("portfolio/select/long/n", json!([1])),
        ("/portfolio/absent", json!([1])),
        ("/portfolio/select/long/~2", json!([1])),
        ("/portfolio/select/long/n", json!([])),
        ("/portfolio/select/long/n", json!(1)),
        ("/portfolio/select/long/n", json!(["bad"])),
        ("/portfolio/select/long/n", json!([0])),
        ("/portfolio", json!([{"direction":"long_only","scale":{}}])),
        ("/signals/0/factor_id", json!(["unregistered"])),
    ] {
        let mut body = request();
        body["kind"]["axes"] = json!([{"pointer":pointer,"values":values}]);
        fixture.reject(body, Actor::Human).await;
    }
    fixture.factor(
        "bad-field",
        json!({"type":"dsl", "expression":"unavailable_field"}),
    );
    let mut bad_field = request();
    bad_field["kind"]["axes"][1]["values"] = json!(["bad-field"]);
    fixture.reject(bad_field, Actor::Human).await;
    for key in ["source_id", "universe_id"] {
        let mut body = request();
        body["base"][key] = json!("missing");
        fixture.reject(body, Actor::Human).await;
    }
    let mut raw = request();
    raw["base"]["strategy"]["portfolio"]["overlay"] = json!({});
    fixture.reject(raw, Actor::Human).await;
    let mut duplicate = request();
    duplicate["kind"]["axes"][1] = duplicate["kind"]["axes"][0].clone();
    fixture.reject(duplicate, Actor::Human).await;
    fixture.reject(walk(1, 0, 1, false), Actor::Human).await;

    let mut expanded = request();
    expanded["kind"]["axes"] =
        json!([{"pointer":"/portfolio/select/long/n", "values":vec![1;257]}]);
    let message = fixture
        .reject(expanded.clone(), Actor::Human)
        .await
        .to_string();
    assert!(
        message.contains("257") && message.contains("256"),
        "{message}"
    );
    expanded["base"]["hypothesis_id"] = json!(hypothesis);
    expanded["max_combinations"] = json!(300);
    fixture.reject(expanded.clone(), Actor::Agent).await;
    let mut over_max = expanded.clone();
    over_max["max_combinations"] = json!(1001);
    fixture.reject(over_max, Actor::Human).await;
    let mut over_count = expanded.clone();
    over_count["max_combinations"] = json!(1000);
    over_count["kind"]["axes"][0]["values"] = json!(vec![1; 1001]);
    let message = fixture.reject(over_count, Actor::Human).await.to_string();
    assert!(
        message.contains("1001") && message.contains("1000"),
        "{message}"
    );

    let mut overflow = request();
    overflow["base"]["strategy"]["portfolio"]["filters"] = json!(vec!["close > 0"; 32]);
    overflow["kind"]["axes"] = json!(
        (0..32)
            .map(|i| json!({
                "pointer":format!("/portfolio/filters/{i}"),"values":["close > 0","close >= 0"]
            }))
            .collect::<Vec<_>>()
    );
    assert!(
        fixture
            .reject(overflow, Actor::Human)
            .await
            .to_string()
            .contains("overflows u32")
    );
    assert!(fixture.reads().is_empty());
    assert!(fixture.state.store.list_sweeps().unwrap().is_empty());
    assert!(fixture.state.store.list_runs().unwrap().is_empty());

    let accepted = fixture.start(expanded, Actor::Human).await;
    assert_eq!(accepted.total_combos, 257);
    let (status, _) = fixture
        .request(
            Method::POST,
            &format!("/api/v1/sweeps/{}/cancel", accepted.sweep_id),
            None,
            Actor::Human,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    fixture.wait(&accepted.sweep_id).await;
}

#[tokio::test]
async fn coarse_panels_are_shared_and_replayed_with_individual_projections() {
    let fixture = Fixture::new();
    fixture.factor(
        "weekly",
        json!({"type":"dsl","expression":"tf(\"1w\", ts_mean(close, 4))"}),
    );
    let mut body = request();
    body["kind"]["axes"][1]["values"] = json!(["weekly", "close"]);
    let accepted = fixture.start(body, Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.status, SweepStatus::Completed, "{study:?}");
    assert_eq!(study.summary.completed_combos, 4);
    let original = fixture.reads();
    assert_eq!(original.len(), 2);
    // Replay the non-weekly child and verify it still uses the frozen plan.
    fixture
        .replay(study.rows[3].run_id.as_deref().unwrap())
        .await;
    // Replay the weekly child to exercise the auxiliary panel in the factor.
    fixture
        .replay(study.rows[0].run_id.as_deref().unwrap())
        .await;
    assert_eq!(fixture.reads().len(), 6);
}

#[tokio::test]
async fn bounded_intraday_reference_is_shared_even_after_an_ordinary_run_cached_the_factor() {
    let fixture = Fixture::new();
    fixture.use_hourly_source();
    fixture.factor(
        "fine",
        json!({"type":"dsl","expression":"intraday('1h', close, 'last')"}),
    );
    let mut body = request();
    body["base"]["strategy"]["signals"][0]["factor_id"] = json!("fine");
    body["base"]["window"]["in_sample"][1] = json!("2024-01-16T15:00:00Z");
    body["kind"]["axes"][1]["values"] = json!(["fine"]);
    let (status, ordinary) = fixture
        .request(
            Method::POST,
            "/api/v1/runs",
            Some(body["base"].clone()),
            Actor::Human,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ordinary}");
    assert_eq!(fixture.reads().len(), 2);

    let accepted = fixture.start(body, Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.status, SweepStatus::Completed, "{study:?}");
    assert_eq!(study.summary.completed_combos, 2);
    // The main panel is already cached. The bounded intraday projection
    // performs one new adapter read for both combinations.
    assert_eq!(fixture.reads().len(), 3);
    fixture
        .replay(study.rows[0].run_id.as_deref().unwrap())
        .await;
    assert_eq!(fixture.reads().len(), 5);
}

#[tokio::test]
async fn cancellation_skips_queued_rows_while_one_worker_is_held() {
    let fixture = Fixture::new();
    let fifo = fixture.root.join("slow.csv");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    fixture.factor("slow", json!({"type":"artifact","path":"slow.csv"}));
    let mut writer = FifoWriter(
        Command::new("sh")
            .arg("-c")
            .arg(r#"exec 3>"$1"; printf 'ready\n'; cat >&3"#)
            .arg("sh")
            .arg(&fifo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let mut body = request();
    body["concurrency"] = json!(1);
    body["kind"]["axes"][1]["values"] = json!(["slow", "alpha", "beta"]);
    let accepted = fixture.start(body, Actor::Human).await;
    let stdout = writer.0.stdout.take().unwrap();
    let ready = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            BufReader::new(stdout).read_line(&mut line).unwrap();
            line
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ready, "ready\n");
    let url = format!("/api/v1/sweeps/{}/cancel", accepted.sweep_id);
    let (status, body) = fixture
        .request(Method::POST, &url, None, Actor::Human)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "running");
    writer
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(b"date,symbol,value\n2024-01-04,US:A,1\n")
        .unwrap();
    assert!(writer.0.wait().unwrap().success());

    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.status, SweepStatus::Cancelled);
    assert_eq!(study.summary.cancelled_combos, 6, "{study:?}");
    assert!(
        study
            .rows
            .iter()
            .all(|row| row.status == SweepRowStatus::Cancelled && row.run_id.is_none())
    );
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    assert!(
        study
            .heatmap
            .unwrap()
            .sharpe
            .into_iter()
            .flatten()
            .all(|cell| cell.is_none())
    );
    let (status, _body) = fixture
        .request(Method::POST, &url, None, Actor::Human)
        .await;
    assert_eq!(status, StatusCode::OK);
    for (method, path) in [
        (Method::GET, "/api/v1/sweeps/missing"),
        (Method::POST, "/api/v1/sweeps/missing/cancel"),
    ] {
        assert_eq!(
            fixture.request(method, path, None, Actor::Human).await.0,
            StatusCode::NOT_FOUND
        );
    }
}

struct FifoWriter(Child);

impl Drop for FifoWriter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn worker_failure_isolated_from_successful_siblings() {
    let fixture = Fixture::new();
    fixture.factor(
        "missing-artifact",
        json!({"type":"artifact","path":"absent.csv"}),
    );
    let mut body = request();
    body["kind"]["axes"][1]["values"] = json!(["close", "missing-artifact", "alpha"]);
    let accepted = fixture.start(body, Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.status, SweepStatus::Completed, "{study:?}");
    assert_eq!(
        (study.summary.completed_combos, study.summary.failed_combos),
        (4, 2)
    );
    for row in &study.rows[2..4] {
        assert_eq!(row.status, SweepRowStatus::Failed);
        assert!(row.error.as_deref().unwrap().contains("absent.csv"));
        assert!(row.run_id.is_none());
    }
    assert_eq!(fixture.state.store.list_runs().unwrap().len(), 4);
    assert!(study.heatmap.unwrap().sharpe[1].iter().all(Option::is_none));
    assert_eq!(study.stats.sharpe.unwrap().count, 4);

    let mut body = request();
    body["kind"]["axes"][1]["values"] = json!(["missing-artifact"]);
    let accepted = fixture.start(body, Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.status, SweepStatus::Failed);
    assert_eq!(
        (study.summary.completed_combos, study.summary.failed_combos),
        (0, 2)
    );
}

#[tokio::test]
async fn ordinary_run_keeps_baseline_params_hash_and_dsr_reports_missing_frozen_inputs() {
    let fixture = Fixture::with_legacy(true);
    let (status, value) = fixture
        .request(
            Method::POST,
            "/api/v1/runs",
            Some(request()["base"].clone()),
            Actor::Human,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{value}");
    let run: BacktestRunSummary = serde_json::from_value(value).unwrap();
    let id = &run.run_id;
    let evidence: RunEvidence = fixture.get(&format!("/api/v1/runs/{id}/evidence")).await;
    let raw = fixture
        .state
        .store
        .get_run_replay_json(id)
        .unwrap()
        .unwrap();
    let stored: Value = serde_json::from_str(&raw).unwrap();
    assert!(stored["replay_inputs"].get("shared_read").is_none());
    assert_eq!(
        evidence.params_sha256,
        "86ed6c7ea91f074907b9599e16f304d3db84c3b2ab8615655b4f915083122096"
    );
    let canonical = |mut params: Value| {
        params.sort_all_objects();
        sha256_hex(&serde_json::to_vec(&params).unwrap())
    };
    let params = json!({
        "window": run.window,
        "benchmark": run.benchmark,
        "source_id": run.source_id,
        "universe_id": run.universe_id,
        "timeframe": run.timeframe,
        "execution": run.execution,
        "hypothesis_id": run.hypothesis_id,
        "inputs": stored["replay_inputs"],
    });
    assert_eq!(params["execution"]["boundary_rules"], json!(1));
    assert_eq!(params["execution"]["short_rebate_rate_annual"], json!(0.0));
    assert_eq!(canonical(params.clone()), evidence.params_sha256);

    let mut old = params.clone();
    let execution = old["execution"].as_object_mut().unwrap();
    assert_eq!(execution.remove("boundary_rules"), Some(json!(1)));
    assert_eq!(execution.remove("short_rebate_rate_annual"), Some(json!(0.0)));
    let mut restored = old.clone();
    restored["execution"]["boundary_rules"] = json!(1);
    restored["execution"]["short_rebate_rate_annual"] = json!(0.0);
    assert_eq!(restored, params);
    assert_eq!(
        canonical(old),
        "72c7f956b6eca6e2b47f5f99c9ec43cb56b0d0b74491f123966921c818f56fe9"
    );
    fixture.replay(id).await;

    let dsr = format!("/api/v1/runs/{id}/dsr");
    let report: Value = fixture.get(&dsr).await;
    assert_eq!(report["run_id"], *id);
    fixture.sqlite(&format!(
        "UPDATE runs SET summary_json = json_remove(summary_json, '$.replay_inputs') WHERE run_id = '{id}'"
    ));
    let (status, _) = fixture.request(Method::GET, &dsr, None, Actor::Human).await;
    assert_eq!(status, StatusCode::CONFLICT);
    fixture.sqlite(&format!(
        "UPDATE runs SET summary_json = json_set(summary_json, '$.replay_inputs', 'invalid') WHERE run_id = '{id}'"
    ));
    assert_eq!(
        fixture
            .request(Method::GET, &dsr, None, Actor::Human)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (status, _) = fixture
        .request(Method::GET, "/api/v1/runs/missing/dsr", None, Actor::Human)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

async fn ordinary(fixture: &Fixture, base: Value) -> BacktestRunSummary {
    let (status, body) = fixture
        .request(Method::POST, "/api/v1/runs", Some(base), Actor::Human)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    serde_json::from_value(body).unwrap()
}

fn assert_same_run(fixture: &Fixture, left: &str, right: &str) {
    let get = |id: &str| {
        let store = &fixture.state.store;
        let summary = store.get_run(id).unwrap().unwrap();
        let equity = store.get_equity_curve(id).unwrap();
        let mut trades = store.query_trades(id, None, None, None, 1000).unwrap();
        assert!(!trades.is_empty(), "no trades for {id}");
        for trade in &mut trades {
            trade.id.clear();
            trade.run_id.clear();
        }
        (summary, equity, trades)
    };
    let (l, l_equity, l_trades) = get(left);
    let (r, r_equity, r_trades) = get(right);
    assert_eq!(l.window, r.window);
    assert_eq!(
        serde_json::to_vec(&l.metrics).unwrap(),
        serde_json::to_vec(&r.metrics).unwrap(),
        "metrics for {left} versus {right}"
    );
    assert_eq!(l_equity.len(), r_equity.len());
    for (a, b) in l_equity.iter().zip(r_equity.iter()) {
        assert_eq!(a.date, b.date);
        assert_eq!(a.equity.to_bits(), b.equity.to_bits(), "{} equity", a.date);
        assert_eq!(
            a.daily_return.to_bits(),
            b.daily_return.to_bits(),
            "{} return",
            a.date
        );
        assert_eq!(
            serde_json::to_vec(a).unwrap(),
            serde_json::to_vec(b).unwrap(),
            "{} equity point",
            a.date
        );
    }
    assert_eq!(
        serde_json::to_string(&l_trades).unwrap(),
        serde_json::to_string(&r_trades).unwrap()
    );
}

fn backtest_for_row(
    mut base: Value,
    row: &qb_schema::SweepComboRow,
    run: &BacktestRunSummary,
) -> Value {
    base["strategy"] = serde_json::to_value(&run.spec).unwrap();
    if let Some(Value::String(id)) = row.params.get("/signals/0/factor_id") {
        assert_eq!(run.spec.signals[0].factor_id, *id);
    }
    base["window"] = serde_json::to_value(&run.window).unwrap();
    base
}

fn frozen(fixture: &Fixture, id: &str) -> Value {
    let stored: Value = serde_json::from_str(
        &fixture
            .state
            .store
            .get_run_replay_json(id)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    stored["replay_inputs"].clone()
}

async fn replay_with(fixture: &Fixture, id: &str, args: Value) -> (StatusCode, Value) {
    fixture
        .request(
            Method::POST,
            &format!("/api/v1/runs/{id}/replay"),
            Some(args),
            Actor::Human,
        )
        .await
}

fn factor_body(expression: &str) -> Value {
    json!({"type":"dsl", "expression":expression})
}

#[tokio::test]
async fn duration_literals_match_integer_warmup_across_daily_weekly_and_four_hour() {
    for (timeframe, duration, integer, window) in [
        ("1d", "400d", 400, WINDOW),
        ("1w", "70w", 70, ["2023-12-18", "2024-01-12"]),
        ("4h", "400d", 800, WINDOW),
    ] {
        let fixture = Fixture::new();
        if timeframe == "4h" {
            fixture.timed_bars(
                "4h",
                "2022-01-03".parse().unwrap(),
                "2024-01-16".parse().unwrap(),
                None,
                None,
            );
        }
        let duration_expr = format!("ts_delay(close, '{duration}')");
        let integer_expr = format!("ts_delay(close, {integer})");
        fixture.factor("duration", factor_body(&duration_expr));
        let mut base = request()["base"].clone();
        base["timeframe"] = json!(timeframe);
        base["window"]["in_sample"] = json!(window);
        base["strategy"]["signals"][0]["factor_id"] = json!("duration");
        let left = ordinary(&fixture, base.clone()).await;
        assert!(frozen(&fixture, &left.run_id)["warmup"].is_object());
        let (preview_status, preview) = fixture
            .request(
                Method::POST,
                "/api/v1/runs/preview",
                Some(base.clone()),
                Actor::Human,
            )
            .await;
        assert_eq!(preview_status, StatusCode::OK, "{preview}");
        assert_eq!(preview["summary"]["metrics"], json!(left.metrics));
        fixture.factor("duration", factor_body(&integer_expr));
        let right = ordinary(&fixture, base.clone()).await;
        // Without enough prehistory the sole ranking signal is NaN and cannot trade.
        assert_same_run(&fixture, &left.run_id, &right.run_id);
        assert_eq!(
            frozen(&fixture, &left.run_id)["warmup"],
            frozen(&fixture, &right.run_id)["warmup"]
        );
        assert_eq!(fixture.reads().len(), 1);
        let replay = fixture.replay(&left.run_id).await;
        assert_same_run(&fixture, &left.run_id, &replay.replay_run_id);
        if timeframe == "1d" {
            fixture.sqlite(&format!(
                "UPDATE runs SET summary_json = json_set(summary_json, '$.replay_inputs.warmup.\"1d\"', 401) WHERE run_id = '{}'",
                left.run_id,
            ));
            let n = fixture.reads().len();
            let (status, _) = replay_with(&fixture, &left.run_id, json!({})).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(fixture.reads().len(), n);
            base["strategy"]["signals"][0]["factor_id"] = json!("close");
            let short = ordinary(&fixture, base).await;
            assert!(frozen(&fixture, &short.run_id).get("warmup").is_none());
            fixture.replay(&short.run_id).await;
        }
    }
}

#[tokio::test]
async fn independent_ema_atr_windows_and_two_folds_match_ordinary_runs_bit_for_bit() {
    let fixture = Fixture::new();
    for (id, expression) in [
        ("ema-short", "ts_ema(close, 14)"),
        ("ema-long", "ts_ema(close, '410d')"),
        ("atr-short", "atr(14)"),
        ("atr-long", "atr(410d)"),
    ] {
        fixture.factor(id, factor_body(expression));
    }
    let mut grid = request();
    grid["kind"]["axes"][0]["values"] = json!([1]);
    grid["kind"]["axes"][1]["values"] = json!(["ema-short", "ema-long", "atr-short", "atr-long"]);
    let accepted = fixture.start(grid.clone(), Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.completed_combos, 4, "{study:?}");
    assert_eq!(fixture.reads().len(), 1);
    let mut cuts = Vec::new();
    for row in &study.rows {
        let id = row.run_id.as_deref().unwrap();
        let run = fixture.state.store.get_run(id).unwrap().unwrap();
        cuts.push(frozen(&fixture, id)["sweep_cut"]["starts"]["1d"].clone());
        let base = backtest_for_row(grid["base"].clone(), row, &run);
        let standalone = ordinary(&fixture, base).await;
        assert_same_run(&fixture, id, &standalone.run_id);
    }
    assert_ne!(cuts[0], cuts[1]);
    assert_ne!(cuts[2], cuts[3]);
    assert_eq!(fixture.reads().len(), 2);

    let mut forward = walk(3, 3, 2, false);
    forward["base"]["strategy"]["signals"][0]["factor_id"] = json!("ema-long");
    let accepted = fixture.start(forward.clone(), Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.completed_combos, 2, "{study:?}");
    let mut starts = Vec::new();
    for row in &study.rows {
        let id = row.run_id.as_deref().unwrap();
        let run = fixture.state.store.get_run(id).unwrap().unwrap();
        starts.push(frozen(&fixture, id)["sweep_cut"]["starts"]["1d"].clone());
        let standalone = ordinary(
            &fixture,
            backtest_for_row(forward["base"].clone(), row, &run),
        )
        .await;
        assert_same_run(&fixture, id, &standalone.run_id);
        let replay = fixture.replay(id).await;
        assert_same_run(&fixture, id, &replay.replay_run_id);
    }
    assert_ne!(starts[0], starts[1]);
    let id = study.rows[0].run_id.as_deref().unwrap();
    fixture.sqlite(&format!(
        "UPDATE runs SET summary_json = json_set(summary_json, '$.replay_inputs.sweep_cut.starts.\"1d\"', '2023-01-01') WHERE run_id = '{id}'"
    ));
    assert_eq!(
        replay_with(&fixture, id, json!({})).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn sibling_main_and_coarse_dataset_versions_are_frozen_for_every_child() {
    let fixture = Fixture::new();
    let daily = fixture.dataset("daily-extra", "daily_score", 1.0);
    let weekly = fixture.dataset("weekly-extra", "weekly_score", 2.0);
    fixture.factor(
        "dataset",
        factor_body("group_rank(close, daily_score) + tf('1w', group_rank(close, weekly_score))"),
    );
    let mut body = request();
    body["kind"]["axes"][0]["values"] = json!([1]);
    body["kind"]["axes"][1]["values"] = json!(["close", "dataset"]);
    let accepted = fixture.start(body.clone(), Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.completed_combos, 2, "{study:?}");
    assert_eq!(fixture.reads().len(), 2);
    let id = study.rows[0].run_id.as_deref().unwrap();
    let run = fixture.state.store.get_run(id).unwrap().unwrap();
    let standalone = ordinary(
        &fixture,
        backtest_for_row(body["base"].clone(), &study.rows[0], &run),
    )
    .await;
    assert_same_run(&fixture, id, &standalone.run_id);
    let evidence: RunEvidence = fixture.get(&format!("/api/v1/runs/{id}/evidence")).await;
    assert_eq!(
        evidence.datasets,
        vec![
            qb_schema::DatasetSnapshot {
                id: daily.id,
                sha256: daily.sha256
            },
            qb_schema::DatasetSnapshot {
                id: weekly.id,
                sha256: weekly.sha256
            },
        ]
    );
    assert_eq!(evidence.dataset_coarse_hashes.len(), 1);
    fixture.replay(id).await;
    fixture.dataset("weekly-extra", "weekly_score", 9.0);
    let reads = fixture.reads().len();
    let (status, body) = replay_with(&fixture, id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("weekly-extra"));
    assert_eq!(fixture.reads().len(), reads);
    let (status, body) = replay_with(&fixture, id, json!({"allow_dataset_drift":true})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let drift: ReplayResult = serde_json::from_value(body).unwrap();
    assert!(!drift.reproduced && drift.evidence_verified);
    assert_eq!(drift.drifted_datasets, ["weekly-extra"]);
    assert!(
        drift
            .warnings
            .iter()
            .any(|warning| warning.contains("weekly-extra"))
    );
}

#[tokio::test]
async fn stateful_exit_and_overlay_are_executed_and_replayed() {
    let fixture = Fixture::new();
    let mut body = request();
    body["kind"]["axes"] = json!([{"pointer":"/portfolio/overlay/0/exposure","values":[0.4,0.6]}]);
    let strategy = &mut body["base"]["strategy"];
    strategy["signals"] = json!([]);
    strategy["execution_overrides"]["accounting"] = json!("shares");
    strategy["portfolio"] = json!({
        "sizing":{"type":"fixed", "weights":{"US:A":0.4}},
        "select":{"type":"rule","entry_long":{"when":"alpha > 0 and atr(20d) > 0"},
            "exit_long":{"when":"pos.side > 0 and alpha < 0"}},
        "overlay":[{"symbol":"US:SPY","when":"portfolio.nav > 0 and alpha > -0.8","exposure":0.5}],
    });
    let accepted = fixture.start(body.clone(), Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.completed_combos, 2, "{study:?}");
    for row in &study.rows {
        let id = row.run_id.as_deref().unwrap();
        let run = fixture.state.store.get_run(id).unwrap().unwrap();
        let trades = fixture
            .state
            .store
            .query_trades(id, None, None, None, 1000)
            .unwrap();
        // The 2024-01-08 buy restores exposure to 1.0 after the overlay stops matching.
        for reason in ["entry_rule", "rule_exit", "overlay"] {
            assert!(
                trades.iter().any(|trade| trade.reason == reason),
                "missing {reason}: {trades:?}"
            );
        }
        let standalone =
            ordinary(&fixture, backtest_for_row(body["base"].clone(), row, &run)).await;
        assert_same_run(&fixture, id, &standalone.run_id);
        let replay = fixture.replay(id).await;
        assert_same_run(&fixture, id, &replay.replay_run_id);
    }
}

#[tokio::test]
async fn weekly_folds_use_complete_coverage_and_discard_a_short_terminal_week() {
    for short in [false, true] {
        let fixture = Fixture::new();
        if short {
            write_bars(&fixture.root, Some("2024-01-26".parse().unwrap()));
        }
        let mut request = walk(1, 3, 4, false);
        request["base"]["timeframe"] = json!("1w");
        request["base"]["window"]["in_sample"] = json!(["2024-01-01", "2024-02-09"]);
        let accepted = fixture.start(request.clone(), Actor::Human).await;
        let study = fixture.wait(&accepted.sweep_id).await;
        assert_eq!(study.summary.completed_combos, 1, "{study:?}");
        assert_eq!(fixture.reads().len(), 1);
        let row = &study.rows[0];
        let id = row.run_id.as_deref().unwrap();
        let run = fixture.state.store.get_run(id).unwrap().unwrap();
        let end = if short { "2024-01-25" } else { "2024-01-26" };
        assert_eq!(
            row.params["test_window"],
            json!(["2024-01-08", "2024-01-22"])
        );
        assert_eq!(run.window.in_sample, ["2024-01-08", end]);
        assert_eq!(
            frozen(&fixture, id)["sweep_cut"]
                .get("dropped_tail")
                .is_some(),
            short
        );
        let standalone = ordinary(
            &fixture,
            backtest_for_row(request["base"].clone(), row, &run),
        )
        .await;
        let curve = fixture.state.store.get_equity_curve(id).unwrap();
        assert_eq!(curve.len(), if short { 2 } else { 3 });
        assert_same_run(&fixture, id, &standalone.run_id);
        let replay = fixture.replay(id).await;
        assert_same_run(&fixture, id, &replay.replay_run_id);
    }
}

fn h4_fold_fixture(week_day: Option<u32>) -> Fixture {
    let fixture = Fixture::new();
    fixture.timed_bars(
        "5m",
        "2024-07-01".parse().unwrap(),
        "2024-07-03".parse().unwrap(),
        week_day.map(|day| NaiveDate::from_ymd_opt(2024, 7, day).unwrap()),
        None,
    );
    fixture
}

fn h4_fold_request(test: u32) -> Value {
    let mut body = walk(1, test, 3, false);
    body["base"]["timeframe"] = json!("4h");
    body["base"]["window"]["in_sample"] = json!(["2024-07-01", "2024-07-03"]);
    body
}

#[tokio::test]
async fn four_hour_terminal_coverage_distinguishes_equal_shared_hashes_on_run_and_replay() {
    let body = h4_fold_request(4);
    let mut hashes = Vec::new();
    for early in [None, Some(3)] {
        let fixture = h4_fold_fixture(early);
        let accepted = fixture.start(body.clone(), Actor::Human).await;
        let study = fixture.wait(&accepted.sweep_id).await;
        assert_eq!(study.summary.completed_combos, 1, "{study:?}");
        assert_eq!(fixture.reads().len(), 1);
        let repeated = fixture.start(body.clone(), Actor::Human).await;
        assert_eq!(
            fixture
                .wait(&repeated.sweep_id)
                .await
                .summary
                .completed_combos,
            1
        );
        assert_eq!(
            fixture.reads().len(),
            1,
            "shared cached panel should retain coverage metadata"
        );
        let row = &study.rows[0];
        let id = row.run_id.as_deref().unwrap();
        let run = fixture.state.store.get_run(id).unwrap().unwrap();
        assert_eq!(row.params["test_end"], "2024-07-03T13:30:00Z");
        assert_eq!(run.window.in_sample[1], "2024-07-03T17:29:59.999Z");
        assert_eq!(
            frozen(&fixture, id)["sweep_cut"]
                .get("dropped_tail")
                .is_some(),
            early.is_some()
        );
        let evidence: RunEvidence = fixture.get(&format!("/api/v1/runs/{id}/evidence")).await;
        hashes.push(evidence.data_hash);
        let standalone =
            ordinary(&fixture, backtest_for_row(body["base"].clone(), row, &run)).await;
        let curve = fixture.state.store.get_equity_curve(id).unwrap();
        assert_eq!(curve.len(), if early.is_some() { 3 } else { 4 });
        assert_same_run(&fixture, id, &standalone.run_id);
        let replay = fixture.replay(id).await;
        assert_same_run(&fixture, id, &replay.replay_run_id);
    }
    assert_eq!(hashes[0], hashes[1]);

    let body = h4_fold_request(2);
    let complete = h4_fold_fixture(None);
    let accepted = complete.start(body.clone(), Actor::Human).await;
    let study = complete.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.completed_combos, 2, "{study:?}");
    let original = study.rows[0].run_id.as_deref().unwrap();
    let complete_evidence: RunEvidence = complete
        .get(&format!("/api/v1/runs/{original}/evidence"))
        .await;
    complete.timed_bars(
        "5m",
        "2024-07-01".parse().unwrap(),
        "2024-07-03".parse().unwrap(),
        Some("2024-07-02".parse().unwrap()),
        None,
    );
    let before = complete.state.store.list_runs().unwrap().len();
    let (status, result) = replay_with(&complete, original, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    assert!(result.to_string().contains("末桶完整性"));
    assert_eq!(complete.state.store.list_runs().unwrap().len(), before);

    let early = h4_fold_fixture(Some(2));
    let before = early.state.store.trial_counts().unwrap().total_trials;
    let accepted = early.start(body.clone(), Actor::Human).await;
    let study = early.wait(&accepted.sweep_id).await;
    assert_eq!(
        (study.summary.completed_combos, study.summary.failed_combos),
        (1, 1)
    );
    let failed = &study.rows[0];
    assert_eq!(failed.status, SweepRowStatus::Failed);
    assert!(failed.run_id.is_none());
    assert!(failed.error.as_deref().unwrap().contains("剩余 bar 数为 1"));
    let successful = study.rows[1].run_id.as_deref().unwrap();
    let early_evidence: RunEvidence = early
        .get(&format!("/api/v1/runs/{successful}/evidence"))
        .await;
    assert_eq!(complete_evidence.data_hash, early_evidence.data_hash);
    assert_eq!(early.state.store.list_runs().unwrap().len(), 1);
    assert_eq!(
        early.state.store.trial_counts().unwrap().total_trials - before,
        1
    );
}

#[tokio::test]
async fn one_bar_test_fold_has_no_saved_run_or_trial() {
    let fixture = Fixture::new();
    let accepted = fixture.start(walk(7, 1, 3, false), Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(
        (study.summary.status, study.summary.failed_combos),
        (SweepStatus::Failed, 1)
    );
    let row = &study.rows[0];
    assert_eq!(row.status, SweepRowStatus::Failed);
    assert!(row.error.is_some() && row.run_id.is_none());
    assert_eq!(fixture.state.store.trial_counts().unwrap().total_trials, 0);
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
}

#[tokio::test]
async fn extra_symbol_from_a_sibling_cannot_change_the_membership_cross_section() {
    let fixture = Fixture::new();
    write_daily_bars(&fixture.root.join("bar-messages-without-c"), None, false);
    fixture
        .state
        .data
        .update_registry(|registry| {
            registry
                .universes
                .get_mut("test")
                .unwrap()
                .symbols
                .retain(|symbol| symbol != "US:C");
            Ok(())
        })
        .unwrap();
    fixture.factor("rank", factor_body("cs_rank(close)"));
    fixture.factor(
        "rank-with-reference",
        factor_body("cs_rank(close / ref('US:C', close))"),
    );
    let mut body = request();
    body["kind"]["axes"][0]["values"] = json!([2]);
    body["kind"]["axes"][1]["values"] = json!(["rank", "rank-with-reference"]);
    let accepted = fixture.start(body.clone(), Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.completed_combos, 2, "{study:?}");
    assert_eq!(fixture.reads().len(), 1);
    assert!(
        fixture.reads()[0]["symbols"]
            .as_array()
            .unwrap()
            .contains(&json!("US:C"))
    );
    let row = &study.rows[0];
    let id = row.run_id.as_deref().unwrap();
    let run = fixture.state.store.get_run(id).unwrap().unwrap();
    let standalone = ordinary(&fixture, backtest_for_row(body["base"].clone(), row, &run)).await;
    assert!(
        !fixture.reads()[1]["symbols"]
            .as_array()
            .unwrap()
            .contains(&json!("US:C"))
    );
    assert_same_run(&fixture, id, &standalone.run_id);
}

#[tokio::test]
async fn earlier_session_close_cannot_be_confirmed_using_the_next_trading_date() {
    let fixture = Fixture::new();
    fixture.timed_bars(
        "5m",
        "2024-06-28".parse().unwrap(),
        "2024-07-03".parse().unwrap(),
        None,
        Some("2024-07-02".parse().unwrap()),
    );
    let mut body = h4_fold_request(4);
    body["base"]["window"]["in_sample"][0] = json!("2024-06-28");
    let accepted = fixture.start(body.clone(), Actor::Human).await;
    let study = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(study.summary.completed_combos, 1, "{study:?}");
    assert_eq!(fixture.reads().len(), 1);
    let row = &study.rows[0];
    let id = row.run_id.as_deref().unwrap();
    let run = fixture.state.store.get_run(id).unwrap().unwrap();
    assert_eq!(row.params["test_end"], "2024-07-02T13:30:00Z");
    assert_eq!(run.window.in_sample[1], "2024-07-02T16:59:59.999Z");
    assert!(
        frozen(&fixture, id)["sweep_cut"]
            .get("dropped_tail")
            .is_some()
    );
    assert_eq!(fixture.state.store.get_equity_curve(id).unwrap().len(), 3);
    let standalone = ordinary(&fixture, backtest_for_row(body["base"].clone(), row, &run)).await;
    assert_same_run(&fixture, id, &standalone.run_id);
    let replay = fixture.replay(id).await;
    assert_same_run(&fixture, id, &replay.replay_run_id);
}

#[tokio::test]
async fn lifecycle_grid_replays_real_fills_and_uses_each_atr_warmup() {
    let fixture = Fixture::new();
    let prices = ["close - atr(14) * 0.05", "close - atr(410d) * 0.05"];
    let pointer = "/portfolio/scale/0/order/price";
    let mut body = request();
    body["kind"]["axes"] = json!([{"pointer":pointer,"values":prices}]);
    body["base"]["window"]["in_sample"] = json!(["2024-01-04", "2024-01-22"]);
    let strategy = &mut body["base"]["strategy"];
    strategy["signals"] = json!([]);
    strategy["execution_overrides"] = json!({
        "accounting":"shares", "fill_price":"next_open", "signal_lag_bars":1,
        "account":{"initial_capital":1000,"initial_margin_rate":0.25,"maintenance_margin_rate":0.2},
        "commission_bps":0, "spread_bps":0, "slippage_bps":0, "cash_rate_annual":0,
    });
    strategy["portfolio"] = json!({
        "sizing":{"type":"fixed","weights":{"US:A":0.4}},
        "select":{"type":"rule","entry_long":{"when":"alpha > 0.5 or alpha < -0.7"}},
        "scale":[
            {"when":"alpha > 0.88 and alpha < 0.94 and pos.side > 0", "once":true,
             "action":{"type":"add_units","units":1,"max_units":2},
             "order":{"type":"limit","price":prices[0]}},
            {"when":"alpha > 0.5 and alpha < 0.65 and pos.side > 0", "once":true,
             "action":{"type":"reduce","fraction":0.25}},
        ],
        "exit":[{
            "type":"signal", "when":"alpha < -0.5 and alpha > -0.7 and pos.side > 0",
            "order":{"type":"limit","price":"pos.entry_price * 0.9"},
            "action":{"type":"close"}, "cooldown":{"type":"bars","n":2},
        }],
    });

    let accepted = fixture.start(body.clone(), Actor::Human).await;
    let sweep = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(
        sweep.summary.completed_combos,
        prices.len() as u32,
        "{sweep:?}"
    );
    let reads = fixture.reads();
    assert_eq!(reads.len(), 1, "{reads:?}");
    let mut fill_bits = Vec::new();
    let mut starts = Vec::new();
    let mut evidence = Vec::new();
    let mut children = Vec::new();
    for (row, price) in sweep.rows.iter().zip(prices) {
        let id = row.run_id.as_deref().unwrap();
        let run = fixture.state.store.get_run(id).unwrap().unwrap();
        let spec = serde_json::to_value(&run.spec).unwrap();
        assert_eq!(spec.pointer(pointer), Some(&json!(price)));
        assert_eq!(row.params[pointer], json!(price));
        assert_eq!(
            spec["portfolio"]["exit"][0]["cooldown"],
            json!({"type":"bars","n":2})
        );
        let all = fixture
            .state
            .store
            .query_trades(id, None, None, None, 100)
            .unwrap();
        assert_eq!(
            all.iter()
                .map(|trade| (trade.date.as_str(), trade.reason.as_str()))
                .collect::<Vec<_>>(),
            [
                ("2024-01-05", "entry_rule"),
                ("2024-01-09", "scale_add:0"),
                ("2024-01-11", "scale_reduce:1"),
                ("2024-01-16", "limit:0"),
                ("2024-01-22", "entry_rule"),
            ]
        );
        assert!(
            all.iter()
                .all(|trade| trade.symbol == "US:A" && trade.quantity.is_some())
        );
        let qty = |n: usize| all[n].quantity.unwrap();
        assert!(qty(0) > 0.0 && qty(1) > 0.0 && qty(2) < 0.0 && qty(3) < 0.0 && qty(4) > 0.0);
        assert_eq!(all[3].weight_after.to_bits(), 0.0_f64.to_bits());
        fill_bits.push(all[1].price.to_bits());
        starts.push(frozen(&fixture, id)["sweep_cut"]["starts"]["1d"].clone());
        evidence.push(
            fixture
                .get::<RunEvidence>(&format!("/api/v1/runs/{id}/evidence"))
                .await,
        );
        children.push((row, run));
    }
    assert_ne!(
        fill_bits[0], fill_bits[1],
        "ATR windows must produce different real limit fills"
    );
    assert_eq!(starts[0], "2022-11-30");
    assert!(starts[1].as_str().unwrap() < starts[0].as_str().unwrap());
    assert_eq!(reads[0]["start"], starts[1]);
    assert_eq!(evidence[0].data_hash, evidence[1].data_hash);
    assert_ne!(evidence[0].params_sha256, evidence[1].params_sha256);

    for (index, (row, child)) in children.iter().enumerate() {
        let standalone =
            ordinary(&fixture, backtest_for_row(body["base"].clone(), row, child)).await;
        assert_same_run(&fixture, &child.run_id, &standalone.run_id);
        assert_eq!(
            frozen(&fixture, &standalone.run_id)["warmup"].is_object(),
            index == 1
        );
    }
    assert_eq!(
        fixture.reads().len(),
        2,
        "only the short standalone run needs a new read"
    );
    for (row, child) in &children {
        let replay = fixture.replay(&child.run_id).await;
        assert_same_run(&fixture, &child.run_id, &replay.replay_run_id);
        assert_eq!(replay.summary.sweep_id, None);
        assert_eq!(
            replay.summary.spec.portfolio.exit[0],
            child.spec.portfolio.exit[0],
        );
        assert_eq!(row.run_id.as_deref(), Some(child.run_id.as_str()));
    }

    // On the same entry signal, removing cooldown advances the second entry.
    let (row, child) = &children[0];
    let mut no_cooldown = backtest_for_row(body["base"].clone(), row, child);
    no_cooldown["strategy"]["portfolio"]["exit"][0]
        .as_object_mut()
        .unwrap()
        .remove("cooldown");
    let control = ordinary(&fixture, no_cooldown).await;
    let control_trades = fixture
        .state
        .store
        .query_trades(&control.run_id, None, None, None, 100)
        .unwrap();
    assert_eq!(
        control_trades
            .iter()
            .filter(|trade| trade.reason == "entry_rule")
            .map(|trade| trade.date.as_str())
            .collect::<Vec<_>>(),
        ["2024-01-05", "2024-01-18"],
    );
}
