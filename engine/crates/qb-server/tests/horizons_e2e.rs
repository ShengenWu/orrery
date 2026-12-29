#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use chrono::NaiveDate;
use qb_data::SourceEntry;
use qb_schema::sha256_hex;
use qb_server::{EngineState, build_router};
use qb_store::OosAccessKind;
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::BTreeMap, convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt,
    path::PathBuf, process::Command, sync::Arc,
};

const BATCH: &str = "/api/v1/factors/test/evaluate_horizons";
const SINGLE: &str = "/api/v1/factors/test/evaluate";
const SOURCE: &str = "fixture";
const WINDOW: [&str; 2] = ["2024-01-01", "2024-02-09"];
const SHORT: [&str; 2] = ["2024-01-01", "2024-01-04"];
/// Ends of windows shorter than the data; each is served a truncated copy of the bars.
const PARTIAL_ENDS: [&str; 4] = [SHORT[1], "2024-01-06", "2024-01-07", "2024-01-25"];
const SYMBOLS: [&str; 5] = ["US:A", "US:B", "US:C", "US:D", "US:E"];

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    app: Router,
    state: Arc<EngineState>,
    workspace: Workspace,
}

impl Fixture {
    async fn new(symbol_count: usize) -> Self {
        let workspace =
            Workspace(std::env::temp_dir().join(format!("qb-horizons-{}", uuid::Uuid::new_v4())));
        let root = &workspace.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Horizons'\ndefault_universe = 'fixture'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        let symbols = &SYMBOLS[..symbol_count];
        fs::write(
            &registry,
            format!("[universes.fixture]\nmarket = 'US'\ntype = 'static'\nsymbols = {symbols:?}\n"),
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
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            file="$3/bars-$end.arrow"
            if [ ! -f "$file" ]; then file="$3/bars.arrow"; fi
            echo '{"ok":true,"stream":true}'
            cat "$file"
            ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let fields = ["open", "high", "low", "close", "volume"];
        let description = json!({
            "market": "US", "frequency": "1d", "timezone": "America/New_York",
            "currency": "USD", "adjustment": "raw", "fields": fields, "natural_order": "by_time"
        });
        let instruments: Vec<_> = symbols
            .iter()
            .map(|symbol| json!({"symbol": symbol, "start": WINDOW[0], "end": WINDOW[1]}))
            .collect();
        for (name, result) in [
            ("description", description),
            ("instruments", json!(instruments)),
        ] {
            fs::write(
                root.join(format!("{name}.json")),
                format!("{}\n", json!({"ok":true,"result":result})),
            )
            .unwrap();
        }
        let mut schema = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", DataType::Date32, false),
        ];
        schema.extend(fields.map(|name| Field::new(name, DataType::Float64, false)));
        let first_day = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let start = first_day - NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let rows: Vec<_> = (0..40)
            .flat_map(|day| {
                symbols.iter().enumerate().map(move |(idx, symbol)| {
                    let price = 90.0 + 5.0 * idx as f64 + ((day * (idx + 5) + 7 * idx) % 19) as f64;
                    (start.num_days() as i32 + day as i32, *symbol, price)
                })
            })
            .collect();
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.1))),
            Arc::new(Date32Array::from_iter_values(rows.iter().map(|r| r.0))),
        ];
        columns.extend(fields.map(|name| {
            Arc::new(Float64Array::from_iter_values(rows.iter().map(
                |row| match name {
                    "high" => row.2 + 1.0,
                    "low" => row.2 - 1.0,
                    "volume" => 10_000.0,
                    _ => row.2,
                },
            ))) as ArrayRef
        }));
        let batch = RecordBatch::try_new(Arc::new(Schema::new(schema)), columns).unwrap();
        // The engine rejects an adapter that answers a narrower range with wider rows, so
        // every window end used with a short window gets its own truncated copy of the bars.
        let mut files = vec![("bars.arrow".to_owned(), batch.num_rows())];
        for end in PARTIAL_ENDS {
            let days = (NaiveDate::parse_from_str(end, "%Y-%m-%d").unwrap() - first_day).num_days();
            files.push((format!("bars-{end}.arrow"), (days as usize + 1) * symbol_count));
        }
        for (name, rows) in files {
            let mut stream =
                StreamWriter::try_new(fs::File::create(root.join(name)).unwrap(), &batch.schema())
                    .unwrap();
            stream.write(&batch.slice(0, rows)).unwrap();
            stream.finish().unwrap();
        }

        let state = EngineState::load_with_registry(root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    SOURCE.into(),
                    SourceEntry {
                        name: SOURCE.into(),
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
        let fixture = Self {
            app: build_router(state.clone()),
            state,
            workspace,
        };
        fixture
            .post(
                "/api/v1/factors",
                json!({
                    "id":"test", "name":"Test", "source":{"type":"dsl","expression":"close"}
                }),
                None,
                StatusCode::CREATED,
            )
            .await;
        fixture
            .post(
                "/api/v1/hypotheses",
                json!({"id":"scope", "title":"Scope", "statement":"Check trial counting"}),
                None,
                StatusCode::CREATED,
            )
            .await;
        fixture
    }

    async fn bytes(
        &self,
        path: &str,
        body: Value,
        actor: Option<&str>,
        expected: StatusCode,
    ) -> Vec<u8> {
        let mut request = Request::post(path).header("content-type", "application/json");
        if let Some(actor) = actor {
            request = request.header("x-qb-actor", actor);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = send(self.app.clone().into_service(), request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            status,
            expected,
            "{path}: {}",
            String::from_utf8_lossy(&bytes)
        );
        bytes.to_vec()
    }

    async fn post(
        &self,
        path: &str,
        body: Value,
        actor: Option<&str>,
        status: StatusCode,
    ) -> Value {
        serde_json::from_slice(&self.bytes(path, body, actor, status).await).unwrap()
    }

    async fn batch(&self, primary: usize) -> Value {
        self.post(BATCH, under_study(batch_body(primary)), None, StatusCode::OK)
            .await
    }

    async fn single(&self, horizon: usize) -> Value {
        self.post(SINGLE, under_study(single_body(horizon)), None, StatusCode::OK)
            .await
    }

    fn reads(&self) -> usize {
        fs::read_to_string(self.workspace.0.join("reads.jsonl"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn count(&self) -> u64 {
        self.state.store.trial_counts().unwrap().total_trials
    }

    fn records(&self) -> Vec<qb_schema::FactorEvalRecord> {
        self.state
            .store
            .list_factor_evals(None, Some("test"))
            .unwrap()
    }

    fn cache_keys(&self) -> Vec<[String; 2]> {
        let db = self
            .state
            .config
            .state_dir_path(&self.workspace.0)
            .join("state.sqlite");
        let python = std::env::var_os("QB_PYTHON").unwrap_or_else(|| "python3".into());
        let out = Command::new(python).args(["-c",
            "import json, pathlib, sqlite3, sys\nwith sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + '?mode=ro', uri=True) as conn:\n    print(json.dumps(conn.execute('SELECT logical_key, cache_key FROM factor_horizon_cache').fetchall()))",
        ]).arg(db).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn batch_body(primary: usize) -> Value {
    json!({"source_id":SOURCE, "window":WINDOW, "primary_horizon":primary})
}

/// Only evaluations under a hypothesis count as trials.
fn under_study(mut body: Value) -> Value {
    body["hypothesis_id"] = json!("scope");
    body
}

fn single_body(horizon: usize) -> Value {
    json!({"source_id":SOURCE, "window":WINDOW, "forward_days":horizon})
}

#[tokio::test]
async fn batch_records_only_the_primary_trial() {
    let fixture = Fixture::new(5).await;
    let before = fixture.count();
    let first = fixture.batch(5).await;
    assert_eq!(
        fixture.count() - before,
        1,
        "one batch must record just the primary research trial"
    );
    assert_eq!(first["trial"]["counted"], true);
    assert_eq!(
        fixture.reads(),
        1,
        "a batch must read the source panel once"
    );
    let records = fixture.records();
    assert_eq!(records.len(), 1);
    assert_eq!(first["trial"]["primary_eval_id"], records[0].eval_id);
    assert_eq!(records[0].metrics["forward_days"], 5);
    assert_eq!(first["horizons"][1]["curve_method"], "staggered");
    assert_ne!(
        first["horizons"][1]["quantile_curves"],
        records[0].metrics["quantile_curves"]
    );
    let repeated = fixture.batch(5).await;
    assert_eq!(fixture.count() - before, 1);
    assert_eq!(repeated["trial"]["counted"], false);
    assert_eq!(
        repeated["trial"]["primary_eval_id"],
        first["trial"]["primary_eval_id"]
    );
    assert_eq!(repeated["horizons"], first["horizons"]);
    fixture.single(10).await;
    assert_eq!(fixture.count() - before, 2);
}

#[tokio::test]
async fn reading_a_factor_outside_a_hypothesis_is_never_a_trial() {
    let fixture = Fixture::new(5).await;
    for horizon in [1, 5, 10, 20, 5] {
        let read = fixture
            .post(BATCH, batch_body(horizon), None, StatusCode::OK)
            .await;
        assert_eq!(read["trial"]["counted"], false);
        assert!(read["trial"]["primary_eval_id"].is_string());
        fixture
            .post(SINGLE, single_body(horizon), None, StatusCode::OK)
            .await;
    }
    assert_eq!(fixture.records().len(), 4);
    assert_eq!(fixture.count(), 0);
    // An earlier reading does not hide the trial once the same scope is studied.
    assert_eq!(fixture.batch(5).await["trial"]["counted"], true);
    assert_eq!(fixture.count(), 1);
}

#[tokio::test]
async fn single_and_batch_share_scope_and_primary_selection_counts() {
    let prior_single = Fixture::new(5).await;
    let single = prior_single.single(5).await;
    let warmed = prior_single.batch(5).await;
    assert_eq!(prior_single.count(), 1);
    assert_eq!(warmed["trial"]["counted"], false);
    assert_eq!(
        warmed["trial"]["primary_eval_id"],
        prior_single.records()[0].eval_id
    );
    assert_eq!(warmed["horizons"][1]["ic_series"], single["ic_series"]);

    let singles = Fixture::new(5).await;
    let batches = Fixture::new(5).await;
    let mut seen = Vec::new();
    for h in [1, 5, 20, 10, 5] {
        singles.single(h).await;
        let batch = batches.batch(h).await;
        assert_eq!(singles.count(), batches.count());
        // The batch cache is shared by every primary, so `counted` is decided again per scope.
        assert_eq!(batch["trial"]["counted"], !seen.contains(&h), "h = {h}");
        seen.push(h);
        let flags: Vec<_> = batch["horizons"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["is_primary"] == true)
            .map(|item| item["horizon"].as_u64().unwrap())
            .collect();
        assert_eq!(flags, [h as u64]);
        let winner = batches
            .records()
            .into_iter()
            .find(|row| row.eval_id == batch["trial"]["primary_eval_id"])
            .unwrap();
        assert_eq!(winner.metrics["forward_days"], h);
    }
    assert_eq!(batches.records().len(), 4);
    assert_eq!(batches.cache_keys().len(), 1);
}

#[tokio::test]
async fn concurrent_batch_requests_return_the_database_winner() {
    let fixture = Fixture::new(5).await;
    let (a, b, _) = tokio::join!(fixture.batch(5), fixture.batch(5), fixture.single(5));
    let records = fixture.records();
    assert_eq!(fixture.count(), 1);
    assert_eq!(records.len(), 1);
    for response in [&a, &b] {
        assert_eq!(response["trial"]["primary_eval_id"], records[0].eval_id);
    }
    assert!(!(a["trial"]["counted"] == true && b["trial"]["counted"] == true));
}

#[tokio::test]
async fn cache_version_replaces_the_old_row_without_counting_another_trial() {
    let fixture = Fixture::new(5).await;
    let first = fixture.batch(5).await;
    let keys = fixture.cache_keys();
    let [[logical, current]] = keys.as_slice() else {
        panic!("expected one cache row")
    };
    let old_key = sha256_hex(&serde_json::to_vec(&json!([logical, 0])).unwrap());
    assert_ne!(old_key, *current);
    // Represent the previous version with a payload the current code could never serve.
    fixture
        .state
        .store
        .save_factor_horizons(logical, &old_key, "obsolete")
        .unwrap();
    assert_eq!(fixture.cache_keys(), [[logical.clone(), old_key]]);
    let refreshed = fixture.batch(5).await;
    assert_eq!(fixture.cache_keys(), keys);
    assert_eq!(fixture.count(), 1);
    assert_eq!(refreshed["trial"]["counted"], false);
    assert_eq!(
        refreshed["trial"]["primary_eval_id"],
        first["trial"]["primary_eval_id"]
    );
    assert_eq!(refreshed["horizons"], first["horizons"]);
}

#[tokio::test]
async fn daily_item_preserves_legacy_wire_values_and_keeps_the_two_ic_series_distinct() {
    let fixture = Fixture::new(5).await;
    let single: RawFields = serde_json::from_slice(
        &fixture
            .bytes(SINGLE, single_body(1), None, StatusCode::OK)
            .await,
    )
    .unwrap();
    for _ in 0..2 {
        let bytes = fixture
            .bytes(BATCH, batch_body(1), None, StatusCode::OK)
            .await;
        let batch: RawFields = serde_json::from_slice(&bytes).unwrap();
        let horizons: Vec<RawFields> = serde_json::from_str(batch["horizons"].get()).unwrap();
        let daily = &horizons[0];
        for (old, new) in [
            ("mean_ic", "ic"),
            ("mean_rank_ic", "rank_ic"),
            ("icir", "icir"),
            ("rank_icir", "rank_icir"),
            ("ic_positive_ratio", "ic_positive_ratio"),
            ("ic_series", "ic_series"),
            ("quantile_curves", "quantile_curves"),
            ("quantile_cagr", "quantile_annual"),
            ("long_short_cagr", "long_short_annual"),
            ("avg_daily_turnover", "turnover"),
        ] {
            assert_eq!(single[old].get(), daily[new].get(), "{old}");
        }
        assert_eq!(daily["curve_method"].get(), "\"daily\"");
        assert_eq!(daily["warmup_bars"].get(), "0");
        assert_ne!(daily["ic_series"].get(), daily["rank_ic_series"].get());
        assert_ne!(
            daily["ic_t_stat_nw"].get(),
            daily["rank_ic_t_stat_nw"].get()
        );
        for (i, h) in [5, 10, 20].into_iter().enumerate() {
            let single = fixture.single(h).await;
            let item = &horizons[i + 1];
            assert_eq!(
                serde_json::from_str::<Value>(item["ic_series"].get()).unwrap(),
                single["ic_series"]
            );
            assert_ne!(item["ic_series"].get(), item["rank_ic_series"].get());
        }
    }
}

#[tokio::test]
async fn three_eligible_symbols_cannot_form_a_cohort() {
    let fixture = Fixture::new(3).await;
    let result = fixture
        .post(
            BATCH,
            json!({"source_id":SOURCE, "quantiles":2}),
            None,
            StatusCode::OK,
        )
        .await;
    for item in result["horizons"].as_array().unwrap() {
        assert!(item["error"].is_string());
        assert_eq!(item["quantile_curves"], json!([]));
    }
    assert_eq!(fixture.count(), 0);
}

#[tokio::test]
async fn four_eligible_symbols_can_form_a_cohort() {
    let fixture = Fixture::new(4).await;
    let result = fixture
        .post(
            BATCH,
            json!({"source_id":SOURCE, "quantiles":2}),
            None,
            StatusCode::OK,
        )
        .await;
    let primary = &result["horizons"][1];
    assert_eq!(primary["error"], Value::Null);
    assert_eq!(primary["quantile_curves"].as_array().unwrap().len(), 2);
    assert_eq!(fixture.records().len(), 1);
}

#[tokio::test]
async fn invalid_primary_leaves_other_horizons_available() {
    let fixture = Fixture::new(5).await;
    let result = fixture
        .post(
            BATCH,
            json!({
                "source_id":SOURCE, "horizons":[1, 20], "primary_horizon":20, "window":SHORT
            }),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        result["trial"],
        json!({"counted":false,"primary_eval_id":null})
    );
    assert_eq!(result["horizons"][0]["error"], Value::Null);
    assert!(
        !result["horizons"][0]["ic_series"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(fixture.count(), 0);
}

#[tokio::test]
async fn incomplete_horizon_keeps_its_curve_and_warns_about_few_cohorts() {
    let fixture = Fixture::new(5).await;
    let result = fixture
        .post(
            BATCH,
            json!({"source_id":SOURCE, "window":SHORT}),
            None,
            StatusCode::OK,
        )
        .await;
    let item = &result["horizons"][1];
    assert_eq!(item["curve_method"], "staggered");
    assert_eq!(item["warmup_bars"], 4);
    assert_eq!(item["warnings"], json!(["few_cohorts"]));
    assert_eq!(item["error"], Value::Null);
    assert_eq!(item["ic"], Value::Null);
    assert_eq!(item["rank_ic"], Value::Null);
    assert_eq!(item["ic_series"], json!([]));
    assert_eq!(item["rank_ic_series"], json!([]));
    assert!(
        !item["quantile_curves"][0]["points"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn agent_requires_an_active_hypothesis_and_uses_no_oos_budget() {
    let fixture = Fixture::new(5).await;
    let mut body = batch_body(5);
    fixture
        .post(BATCH, body.clone(), Some("agent"), StatusCode::BAD_REQUEST)
        .await;
    assert_eq!(fixture.count(), 0);
    fixture.post("/api/v1/hypotheses", json!({
        "id":"study", "title":"Study", "statement":"Test whether factor value predicts returns"
    }), Some("agent"), StatusCode::CREATED).await;
    body["hypothesis_id"] = json!("study");
    let first = fixture
        .post(BATCH, body.clone(), Some("agent"), StatusCode::OK)
        .await;
    assert_eq!(first["trial"]["counted"], true);
    assert_eq!(
        fixture
            .state
            .store
            .hypothesis_detail("study")
            .unwrap()
            .hypothesis
            .oos_used,
        0
    );
    fixture
        .state
        .store
        .consume_oos_budget("study", OosAccessKind::Preview, &WINDOW.map(str::to_owned))
        .unwrap();
    let detail = fixture.state.store.hypothesis_detail("study").unwrap();
    assert_eq!(detail.hypothesis.oos_used, detail.hypothesis.oos_budget);
    let warm = fixture
        .post(BATCH, body, Some("agent"), StatusCode::OK)
        .await;
    assert_eq!(warm["trial"]["counted"], false);
    assert_eq!(
        fixture
            .state
            .store
            .hypothesis_detail("study")
            .unwrap()
            .hypothesis
            .oos_used,
        detail.hypothesis.oos_used
    );
    assert_eq!(fixture.count(), 1);
}

#[tokio::test]
async fn horizons_are_validated_deduplicated_and_sorted() {
    let fixture = Fixture::new(5).await;
    for horizons in [
        json!([]),
        json!([0, 5]),
        json!([5, 61]),
        json!([1, 2, 3, 4, 5]),
        json!([1, 10]),
    ] {
        fixture
            .post(
                BATCH,
                json!({"source_id":SOURCE, "horizons":horizons}),
                None,
                StatusCode::BAD_REQUEST,
            )
            .await;
    }
    assert_eq!(fixture.count(), 0);
    let result = fixture
        .post(
            BATCH,
            json!({"source_id":SOURCE,"horizons":[60,5,1,5,10]}),
            None,
            StatusCode::OK,
        )
        .await;
    let order: Vec<_> = result["horizons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["horizon"].as_u64().unwrap())
        .collect();
    assert_eq!(order, [1, 5, 10, 60]);
    let defaults = fixture
        .post(BATCH, json!({"source_id":SOURCE}), None, StatusCode::OK)
        .await;
    let listed: Vec<_> = defaults["horizons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["horizon"].as_u64().unwrap(), item["is_primary"].as_bool().unwrap()))
        .collect();
    assert_eq!(listed, [(1, false), (5, true), (10, false), (20, false)]);
    assert_eq!(defaults["primary_horizon"], 5);
    assert_eq!(defaults["quantiles"], 5);
}

/// The contract's Bartlett-kernel statistic, spelled out independently of qb-factor.
fn newey_west(values: &[f64], horizon: usize) -> Option<f64> {
    let n = values.len();
    if n < 2 {
        return None;
    }
    let mean = values.iter().sum::<f64>() / n as f64;
    let errors: Vec<_> = values.iter().map(|value| value - mean).collect();
    let gamma = |k: usize| (k..n).map(|t| errors[t] * errors[t - k]).sum::<f64>() / n as f64;
    let lag = (horizon - 1).min(n - 1);
    let mut sum = gamma(0);
    for k in 1..=lag {
        sum += 2.0 * (1.0 - k as f64 / (lag + 1) as f64) * gamma(k);
    }
    (sum.is_finite() && sum > 1e-18).then(|| mean / (sum / n as f64).sqrt())
}

fn series(item: &Value, field: &str) -> Vec<f64> {
    item[field]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| point["value"].as_f64().unwrap())
        .collect()
}

#[tokio::test]
async fn newey_west_statistics_follow_their_own_series_and_lag() {
    let fixture = Fixture::new(5).await;
    for (window, horizons, primary) in [
        (WINDOW, json!([1, 5, 60]), 5),
        // Four IC points cannot carry the nineteen lags that h = 20 asks for.
        (["2024-01-01", "2024-01-25"], json!([20]), 20),
    ] {
        let result = fixture
            .post(
                BATCH,
                json!({"source_id":SOURCE, "window":window, "horizons":horizons, "primary_horizon":primary}),
                None,
                StatusCode::OK,
            )
            .await;
        for item in result["horizons"].as_array().unwrap() {
            let horizon = item["horizon"].as_u64().unwrap() as usize;
            let (ic, rank_ic) = (series(item, "ic_series"), series(item, "rank_ic_series"));
            assert_eq!(item["ic_points"], json!(ic.len()));
            assert_eq!(ic.len(), rank_ic.len());
            // h = 60 has no sample here: both series are empty and every IC field is null.
            if !ic.is_empty() {
                assert_ne!(ic, rank_ic, "Pearson and Spearman IC are different series");
            }
            for (field, values) in [("ic_t_stat_nw", &ic), ("rank_ic_t_stat_nw", &rank_ic)] {
                match newey_west(values, horizon) {
                    Some(expected) => assert!(
                        (item[field].as_f64().unwrap() - expected).abs() < 1e-9 * expected.abs().max(1.0),
                        "{field} at h = {horizon}"
                    ),
                    None => assert_eq!(item[field], Value::Null, "{field} at h = {horizon}"),
                }
            }
            assert_eq!(
                item["nw_lag"],
                json!((horizon - 1).min(ic.len().saturating_sub(1)))
            );
        }
    }
}

#[tokio::test]
async fn few_cohorts_marks_a_horizon_with_no_more_cohorts_than_holding_bars() {
    let fixture = Fixture::new(5).await;
    // Six bars let four cohorts enter for h = 4; a seventh adds a fifth.
    for (end, points, warnings) in [
        ("2024-01-06", 1, json!(["few_cohorts"])),
        ("2024-01-07", 2, json!([])),
    ] {
        let result = fixture
            .post(
                BATCH,
                json!({"source_id":SOURCE, "window":["2024-01-01", end], "horizons":[4], "primary_horizon":4}),
                None,
                StatusCode::OK,
            )
            .await;
        let item = &result["horizons"][0];
        assert_eq!(item["ic_points"], json!(points), "{end}");
        assert_eq!(item["warnings"], warnings, "{end}");
    }
}

type RawFields = BTreeMap<String, Box<RawValue>>;

#[tokio::test]
async fn cached_batch_replays_the_recorded_numbers_byte_for_byte() {
    let fixture = Fixture::new(5).await;
    let items = |bytes: &[u8]| -> Vec<RawFields> {
        let fields: RawFields = serde_json::from_slice(bytes).unwrap();
        serde_json::from_str(fields["horizons"].get()).unwrap()
    };
    let first = items(
        &fixture
            .bytes(BATCH, batch_body(5), None, StatusCode::OK)
            .await,
    );
    assert_eq!(first.len(), 4);
    // The second request replays the cache; a new primary is served from the same row.
    for primary in [5, 10] {
        let after = items(
            &fixture
                .bytes(BATCH, batch_body(primary), None, StatusCode::OK)
                .await,
        );
        for (before, after) in first.iter().zip(&after) {
            for (field, value) in before {
                if field != "is_primary" {
                    assert_eq!(
                        value.get(),
                        after[field].get(),
                        "h = {}, primary {primary}",
                        before["horizon"].get()
                    );
                }
            }
        }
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
