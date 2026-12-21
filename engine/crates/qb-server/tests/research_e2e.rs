#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::NaiveDate;
use qb_data::SourceEntry;
use qb_schema::sha256_hex;
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf,
    process::Command, sync::Arc, time::Duration,
};

const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";
const HYPOTHESES: &str = "/api/v1/hypotheses";
const EVALS: &str = "/api/v1/factor-evals";
const TRIALS: &str = "/api/v1/trials";
const FACTORS: &str = "/api/v1/factors";
const SYMBOLS: [&str; 5] = ["US:A", "US:B", "US:C", "US:D", "US:SPY"];
const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];
const OOS: [&str; 2] = ["2024-01-09", "2024-01-14"];

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    app: Router,
    db: PathBuf,
    workspace: Workspace,
}

impl Fixture {
    fn new() -> Self {
        let workspace =
            Workspace(std::env::temp_dir().join(format!("qb-research-{}", uuid::Uuid::new_v4())));
        let root = &workspace.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Research test'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!("[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = {SYMBOLS:?}\n"),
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
            attempts=0
            while [ -f "$3/block-read" ] && [ "$attempts" -lt 100 ]; do
                sleep 0.05
                attempts=$((attempts + 1))
            done
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$file"
            ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let instruments = SYMBOLS
            .map(|symbol| json!({"symbol": symbol, "start": "2024-01-02", "end": "2024-01-14"}));
        for (name, result) in [
            ("instruments.json", json!(instruments)),
            (
                "description.json",
                json!({
                    "market": "US", "frequency": "1d", "timezone": "America/New_York",
                    "currency": "USD", "adjustment": "raw", "fields": FIELDS, "natural_order": "by_time"
                }),
            ),
        ] {
            fs::write(
                root.join(name),
                format!("{}\n", json!({"ok": true, "result": result})),
            )
            .unwrap();
        }
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let dates = [2, 3, 4, 5, 8, 9, 10, 11, 12, 13, 14];
        let rows: Vec<_> = dates
            .into_iter()
            .flat_map(|day| {
                SYMBOLS
                    .iter()
                    .enumerate()
                    .map(move |(index, symbol)| (day, index, *symbol))
            })
            .collect();
        let mut fields = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", DataType::Date32, false),
        ];
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
            Arc::new(Date32Array::from_iter_values(rows.iter().map(
                |&(day, _, _)| {
                    (NaiveDate::from_ymd_opt(2024, 1, day).unwrap() - epoch).num_days() as i32
                },
            ))),
        ];
        for field in FIELDS {
            fields.push(Field::new(field, DataType::Float64, false));
            columns.push(Arc::new(Float64Array::from_iter_values(rows.iter().map(
                |&(day, symbol, _)| {
                    let price = 100.0 + (symbol + 1) as f64 * f64::from(day);
                    match field {
                        "high" => price + 1.0,
                        "low" => price - 1.0,
                        "volume" => 1_000_000.0,
                        _ => price,
                    }
                },
            ))));
        }
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
        let write_bars = |name: &str, bars: &RecordBatch| {
            let file = fs::File::create(root.join(name)).unwrap();
            let mut stream = StreamWriter::try_new(file, &bars.schema()).unwrap();
            stream.write(bars).unwrap();
            stream.finish().unwrap();
        };
        for (index, day) in dates.into_iter().enumerate() {
            write_bars(
                &format!("bars-2024-01-{day:02}.arrow"),
                &batch.slice(0, (index + 1) * SYMBOLS.len()),
            );
        }
        write_bars("bars.arrow", &batch);

        let state = EngineState::load_with_registry(root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "test".into(),
                    SourceEntry {
                        name: "test".into(),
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
        let db = state.config.state_dir_path(root).join("state.sqlite");
        Self {
            app: build_router(state),
            db,
            workspace,
        }
    }

    fn reads(&self) -> usize {
        fs::read_to_string(self.workspace.0.join("reads.jsonl"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn query(&self, sql: &str) -> Value {
        // The workspace already uses Python for the strategy host and adapter
        // integration tests. Open the same SQLite database read-only for audit assertions.
        let python = std::env::var_os("QB_PYTHON").unwrap_or_else(|| "python3".into());
        let output = Command::new(python).args([
            "-c",
            "import json, pathlib, sqlite3, sys\nwith sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + '?mode=ro', uri=True) as conn:\n    print(json.dumps(conn.execute(sys.argv[2]).fetchall()))",
        ]).arg(&self.db).arg(sql).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        actor: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(actor) = actor {
            request = request.header("X-QB-Actor", actor);
        }
        let body = if let Some(body) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        let request = request.body(body).unwrap();
        let response = send(self.app.clone().into_service(), request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        (status, body)
    }

    async fn post(
        &self,
        path: &str,
        actor: Option<&str>,
        body: Value,
        status: StatusCode,
    ) -> Value {
        let (actual, body) = self.request(Method::POST, path, actor, Some(body)).await;
        assert_eq!(actual, status, "{path}: {body}");
        body
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.request(Method::GET, path, None, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    async fn hypothesis(&self, id: &str, family: Option<&str>) -> Value {
        self.post(
            HYPOTHESES,
            Some("agent"),
            json!({"id": id, "title": id, "statement": "A testable statement", "family": family}),
            StatusCode::CREATED,
        )
        .await
    }

    async fn grant(&self, id: &str) {
        self.post(
            &format!("{HYPOTHESES}/{id}/oos-grants"),
            None,
            json!({"delta": 1, "reason": "approved"}),
            StatusCode::CREATED,
        )
        .await;
    }

    async fn factor(
        &self,
        id: &str,
        expression: &str,
        parent: Option<&str>,
        status: StatusCode,
    ) -> Value {
        self.post(FACTORS, None, json!({"id": id, "name": id, "source": {"type": "dsl", "expression": expression}, "parent_factor_id": parent}), status).await
    }
}

fn run(factor: &str, hypothesis: Option<&str>, oos: bool) -> Value {
    let mut body = json!({
        "source_id":"test",
        "strategy":{
            "id":"toy","name":"Toy","signals":[{"factor_id":factor,"weight":1.0}],
            "portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},"weighting":"equal","rebalance":"daily"}
        },
        "window":{"in_sample":["2024-01-02","2024-01-08"]},
        "cost_sensitivity_bps":[]
    });
    if let Some(id) = hypothesis {
        body["hypothesis_id"] = json!(id);
    }
    if oos {
        body["window"]["out_of_sample"] = json!(OOS);
    }
    body
}

#[tokio::test]
async fn hypothesis_lifecycle_lineage_and_research_counts() {
    let f = Fixture::new();
    let generated = f.hypothesis("", None).await;
    let id = generated["id"].as_str().unwrap();
    assert_eq!(id.len(), 12);
    assert!(
        id.strip_prefix("hyp_")
            .unwrap()
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    );
    assert_eq!(generated["family"], id);
    assert_eq!(generated["created_by"], "agent");
    assert_eq!(
        f.hypothesis("first", Some("family")).await["status"],
        "draft"
    );
    f.hypothesis("second", Some("family")).await;
    f.post(
        HYPOTHESES,
        None,
        json!({"id":"first","title":"duplicate","statement":"x"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let filtered = f
        .get(&format!("{HYPOTHESES}?status=draft&family=family"))
        .await;
    assert_eq!(filtered.as_array().unwrap().len(), 2);

    let finding = format!("{HYPOTHESES}/first/findings");
    let conclusion = json!({"summary":"evidence", "verdict":"supported"});
    f.post(
        &finding,
        Some("agent"),
        conclusion.clone(),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let draft = f
        .post(
            &finding,
            Some("agent"),
            json!({"summary":"too early", "verdict":"inconclusive"}),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(
        f.get(&format!("{HYPOTHESES}/first")).await["hypothesis"]["status"],
        "draft"
    );

    f.factor(
        "a",
        "close + open",
        Some("missing"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.factor("a", "close + open", Some("a"), StatusCode::BAD_REQUEST)
        .await;
    f.factor("a", "close + open", None, StatusCode::CREATED)
        .await;
    f.factor("b", "close   +\t open", Some("a"), StatusCode::CREATED)
        .await;
    f.factor("a", "close + open", Some("b"), StatusCode::BAD_REQUEST)
        .await;
    assert_eq!(
        f.factor("c", "close", Some("b"), StatusCode::CREATED).await["parent_factor_id"],
        "b"
    );
    f.factor("a", "close + open", Some("c"), StatusCode::BAD_REQUEST)
        .await;

    let evaluate = |id| format!("{FACTORS}/{id}/evaluate");
    f.post(
        &evaluate("a"),
        Some("agent"),
        json!({"source_id":"test", "hypothesis_id":"first", "forward_days":1, "quantiles":2}),
        StatusCode::OK,
    )
    .await;
    f.post(
        &evaluate("b"),
        None,
        json!({"source_id":"test", "forward_days":1, "quantiles":2}),
        StatusCode::OK,
    )
    .await;
    let attached = f
        .get(&format!("{EVALS}?hypothesis_id=first&factor_id=a"))
        .await;
    let eval = &attached[0];
    assert_eq!(eval["origin"], "agent");
    assert_eq!(eval["purpose"], "research");
    assert_eq!(eval["timeframe"], "1d");
    assert_eq!(eval["universe_id"], "test");
    assert_eq!(eval["source_id"], "test");
    assert_eq!(eval["param_count"], 0);
    assert!(eval["metrics"].get("mean_ic").is_some());
    let unattached = f.get(&format!("{EVALS}?factor_id=b")).await;
    assert_eq!(unattached[0]["origin"], "human");
    assert!(unattached[0].get("hypothesis_id").is_none());
    assert_eq!(eval["expr_hash"], sha256_hex(b"close + open"));
    assert_eq!(eval["expr_hash"], unattached[0]["expr_hash"]);

    f.post(
        &format!("{FACTORS}/correlation"),
        Some("agent"),
        json!({"source_id":"test","factor_ids":["a", "b"],"forward_days":1}),
        StatusCode::OK,
    )
    .await;
    f.post(
        PREVIEW,
        Some("agent"),
        run("c", Some("first"), false),
        StatusCode::OK,
    )
    .await;
    let own = f
        .post(
            RUNS,
            Some("agent"),
            run("c", Some("first"), false),
            StatusCode::CREATED,
        )
        .await;
    let foreign_run = f.post(
        RUNS,
        None,
        run("b", Some("second"), false),
        StatusCode::CREATED,
    )
    .await;
    let detail_path = format!("{HYPOTHESES}/first");
    let active = f.get(&detail_path).await;
    assert_eq!(active["hypothesis"]["status"], "active");
    assert_eq!(active["factor_ids"], json!(["a", "c"]));
    assert_eq!(active["run_ids"], json!([own["run_id"]]));
    assert_eq!(active["eval_ids"], json!([eval["eval_id"]]));
    assert_eq!(active["family_trials"], 3);
    assert_eq!(
        f.get(TRIALS).await,
        json!({"total_trials":4,"total_runs":2,"total_evals":2})
    );

    f.post(
        &evaluate("b"),
        None,
        json!({"source_id":"test", "hypothesis_id":"second", "forward_days":1, "quantiles":2}),
        StatusCode::OK,
    ).await;
    let foreign_eval = f.get(&format!("{EVALS}?hypothesis_id=second")).await;
    for (key, id) in [
        ("run_ids", json!("missing-run")),
        ("run_ids", foreign_run["run_id"].clone()),
        ("eval_ids", json!("missing-eval")),
        ("eval_ids", foreign_eval[0]["eval_id"].clone()),
        ("eval_ids", unattached[0]["eval_id"].clone()),
    ] {
        let mut invalid = conclusion.clone();
        invalid[key] = json!([id]);
        let error = f.post(&finding, Some("agent"), invalid, StatusCode::BAD_REQUEST).await;
        assert!(error["error"].as_str().unwrap().contains("does not belong"));
    }
    assert_eq!(f.get(&detail_path).await["hypothesis"]["status"], "active");

    let mut conclusion = conclusion;
    conclusion["run_ids"] = json!([own["run_id"]]);
    conclusion["eval_ids"] = json!([eval["eval_id"]]);
    let supported = f
        .post(&finding, Some("agent"), conclusion, StatusCode::CREATED)
        .await;
    assert_eq!(
        f.get(&detail_path).await["hypothesis"]["status"],
        "supported"
    );
    f.post(
        &finding,
        Some("agent"),
        json!({"summary":"revision", "verdict":"rejected"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.post(
        &format!("{HYPOTHESES}/second/findings"),
        None,
        json!({"summary":"foreign", "verdict":"inconclusive", "supersedes":draft["id"]}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let rejected = f
        .post(
            &finding,
            Some("agent"),
            json!({
                "summary":"revision", "verdict":"rejected", "supersedes":supported["id"]
            }),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(rejected["supersedes"], supported["id"]);
    let detail = f.get(&detail_path).await;
    assert_eq!(detail["hypothesis"]["status"], "rejected");
    assert_eq!(detail["findings"].as_array().unwrap().len(), 3);
    assert_eq!(
        f.post(
            &format!("{detail_path}/archive"),
            Some("agent"),
            json!({}),
            StatusCode::OK
        )
        .await["status"],
        "archived"
    );
    let (status, _) = f
        .request(Method::DELETE, &detail_path, Some("agent"), None)
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    f.post(
        &finding,
        None,
        json!({"summary":"late", "verdict":"inconclusive"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let reads = f.reads();
    f.post(
        RUNS,
        Some("agent"),
        run("c", Some("first"), true),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.post(
        PREVIEW,
        None,
        run("c", Some("first"), true),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.post(
        &evaluate("a"),
        None,
        json!({"hypothesis_id":"first"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(f.reads(), reads);
}

#[tokio::test]
async fn agent_requires_hypothesis_and_exhausted_budget_rejects_before_reading() {
    let f = Fixture::new();
    f.hypothesis("study", None).await;
    for path in [RUNS, PREVIEW] {
        for id in [None, Some("  ")] {
            let error = f
                .post(
                    path,
                    Some("agent"),
                    run("not_loaded", id, true),
                    StatusCode::BAD_REQUEST,
                )
                .await;
            assert!(error["error"].as_str().unwrap().contains("先创建假设"));
        }
        f.post(
            path,
            Some("agent"),
            run("not_loaded", Some("unknown"), true),
            StatusCode::BAD_REQUEST,
        )
        .await;
        f.post(
            path,
            Some("other"),
            run("not_loaded", Some("study"), true),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let error = f
        .post(
            &format!("{FACTORS}/unknown/evaluate"),
            Some("agent"),
            json!({}),
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(error["error"].as_str().unwrap().contains("先创建假设"));
    f.post(
        &format!("{FACTORS}/unknown/evaluate"),
        Some("invalid"),
        json!({"hypothesis_id":"study"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let grant = format!("{HYPOTHESES}/study/oos-grants");
    f.post(
        &grant,
        Some("agent"),
        json!({"delta":1,"reason":"self-authorization"}),
        StatusCode::FORBIDDEN,
    )
    .await;
    f.post(
        &grant,
        None,
        json!({"delta":0,"reason":"invalid"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.post(
        &grant,
        None,
        json!({"delta":1,"reason":"  "}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(f.reads(), 0);
    assert_eq!(f.query("SELECT (SELECT count(*) FROM runs), (SELECT count(*) FROM factor_evals),
                             (SELECT count(*) FROM oos_accesses), (SELECT count(*) FROM oos_access_v2),
                             (SELECT oos_used FROM hypotheses WHERE id = 'study')"), json!([[0,0,0,0,0]]));

    f.factor("signal", "close", None, StatusCode::CREATED).await;
    f.post(
        PREVIEW,
        Some("agent"),
        run("signal", Some("study"), true),
        StatusCode::OK,
    )
    .await;
    let reads = f.reads();
    assert!(reads > 0);
    for path in [RUNS, PREVIEW] {
        let error = f
            .post(
                path,
                Some("agent"),
                run("not_loaded", Some("study"), true),
                StatusCode::FORBIDDEN,
            )
            .await;
        assert!(error["error"].as_str().unwrap().contains("需要人工批准"));
    }
    assert_eq!(f.reads(), reads);
}

#[tokio::test]
async fn agent_preview_spends_budget_and_formal_run_links_its_access() {
    let f = Fixture::new();
    f.factor("signal", "close", None, StatusCode::CREATED).await;
    assert_eq!(f.hypothesis("study", None).await["oos_budget"], 1);
    let request = run("signal", Some("study"), true);
    f.post(PREVIEW, Some("agent"), request.clone(), StatusCode::OK)
        .await;
    let reads = f.reads();
    assert!(reads > 0);
    assert_eq!(
        f.get(&format!("{HYPOTHESES}/study")).await["hypothesis"]["oos_used"],
        1
    );
    // Use a different OOS window so a cache hit cannot hide a read past the budget gate.
    let mut denied = request.clone();
    denied["window"]["out_of_sample"][1] = json!("2024-01-12");
    f.post(
        PREVIEW,
        Some("agent"),
        denied.clone(),
        StatusCode::FORBIDDEN,
    )
    .await;
    f.post(RUNS, Some("agent"), denied, StatusCode::FORBIDDEN)
        .await;
    assert_eq!(f.reads(), reads);
    assert_eq!(
        f.get(&format!("{HYPOTHESES}/study")).await["hypothesis"]["status"],
        "draft"
    );
    assert_eq!(
        f.query("SELECT hypothesis_id, kind, run_id, window, origin FROM oos_accesses"),
        json!([[
            "study",
            "preview",
            null,
            serde_json::to_string(&OOS).unwrap(),
            "agent"
        ]])
    );
    assert_eq!(
        f.query("SELECT (SELECT count(*) FROM runs), (SELECT count(*) FROM oos_access_v2)"),
        json!([[0, 0]])
    );

    f.grant("study").await;
    let summary = f
        .post(RUNS, Some("agent"), request.clone(), StatusCode::CREATED)
        .await;
    assert_eq!(summary["actor"], "agent");
    assert_eq!(summary["purpose"], "research");
    assert_eq!(summary["hypothesis_id"], "study");
    assert!(summary.get("origin").is_none());
    assert_eq!(summary["snooping_guard"]["oos_access_count"], 1);
    f.post(RUNS, Some("agent"), request, StatusCode::FORBIDDEN)
        .await;
    assert_eq!(
        f.get(&format!("{HYPOTHESES}/study")).await["hypothesis"]["oos_used"],
        2
    );
    assert_eq!(
        f.query(
            "SELECT runs.run_id, runs.actor, runs.purpose, runs.hypothesis_id
                        FROM runs JOIN oos_accesses ON oos_accesses.run_id = runs.run_id
                        WHERE oos_accesses.kind = 'run' AND oos_accesses.origin = runs.actor"
        ),
        json!([[summary["run_id"], "agent", "research", "study"]])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_agent_requests_share_the_same_atomic_budget() {
    let f = Fixture::new();
    f.factor("signal", "close", None, StatusCode::CREATED).await;
    for (id, right_path) in [("previews", PREVIEW), ("mixed", RUNS)] {
        assert_eq!(f.hypothesis(id, None).await["oos_budget"], 1);
        let mut left = run("signal", Some(id), true);
        let mut right = left.clone();
        // Distinct end dates force distinct panel fetches if both pass the budget gate.
        let ends = if id == "previews" {
            ["2024-01-10", "2024-01-11"]
        } else {
            ["2024-01-12", "2024-01-13"]
        };
        left["window"]["out_of_sample"][1] = json!(ends[0]);
        right["window"]["out_of_sample"][1] = json!(ends[1]);
        let reads = f.reads();
        let (left, right) = tokio::join!(
            f.request(Method::POST, PREVIEW, Some("agent"), Some(left)),
            f.request(Method::POST, right_path, Some("agent"), Some(right)),
        );
        assert!(
            matches!(
                (left.0, right.0),
                (StatusCode::OK, StatusCode::FORBIDDEN)
                    | (StatusCode::FORBIDDEN, StatusCode::OK | StatusCode::CREATED)
            ),
            "{left:?} {right:?}"
        );
        // The adapter may receive multiple reads for a winner (e.g., the benchmark).
        // The distinct date of the budget loser must never appear.
        let rejected_end = if left.0 == StatusCode::FORBIDDEN {
            ends[0]
        } else {
            ends[1]
        };
        let requests = fs::read_to_string(f.workspace.0.join("reads.jsonl")).unwrap();
        assert!(f.reads() > reads);
        assert!(!requests.contains(rejected_end), "{requests}");
        assert_eq!(
            f.get(&format!("{HYPOTHESES}/{id}")).await["hypothesis"]["oos_used"],
            1
        );
    }
    assert_eq!(f.query("SELECT hypothesis_id, count(*) FROM oos_accesses GROUP BY hypothesis_id ORDER BY hypothesis_id"),
        json!([["mixed",1],["previews",1]]));
}

#[tokio::test]
async fn preflight_rejection_preserves_budget_but_calculation_failure_is_charged() {
    let f = Fixture::new();
    f.hypothesis("study", None).await;
    f.post(
        RUNS,
        Some("agent"),
        run("missing", Some("study"), true),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let mut invalid = run("mom_60", Some("study"), true);
    invalid["window"]["out_of_sample"][0] = json!("2023-12-01");
    f.post(PREVIEW, Some("agent"), invalid, StatusCode::BAD_REQUEST)
        .await;
    let mut invalid = run("mom_60", Some("study"), true);
    invalid["timeframe"] = json!("4h");
    let error = f
        .post(PREVIEW, Some("agent"), invalid, StatusCode::BAD_REQUEST)
        .await;
    assert!(error["error"].as_str().unwrap().contains("finer"));
    assert_eq!(f.reads(), 0);
    assert_eq!(
        f.query("SELECT oos_used, (SELECT count(*) FROM oos_accesses) FROM hypotheses"),
        json!([[0, 0]])
    );

    let path = f.workspace.0.join("outside.csv");
    fs::write(path, b"date,symbol,value\n2020-01-02,US:A,1\n").unwrap();
    f.post(
        FACTORS,
        None,
        json!({"id":"outside","name":"outside","source":{"type":"artifact","path":"outside.csv"}}),
        StatusCode::CREATED,
    )
    .await;
    let error = f
        .post(
            RUNS,
            Some("agent"),
            run("outside", Some("study"), true),
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(error["error"].as_str().unwrap().contains("has no values"));
    assert!(f.reads() > 0);
    f.post(
        PREVIEW,
        Some("agent"),
        run("mom_60", Some("study"), true),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(f.query("SELECT oos_used, status, kind, run_id, (SELECT count(*) FROM runs),
                        (SELECT count(*) FROM oos_access_v2) FROM hypotheses JOIN oos_accesses ON id = hypothesis_id"),
        json!([[1,"draft","run",null,0,0]]));
    f.grant("study").await;
    f.post(
        PREVIEW,
        Some("agent"),
        run("outside", Some("study"), true),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        f.query(
            "SELECT oos_used, status, kind, run_id FROM hypotheses
                 JOIN oos_accesses ON id = hypothesis_id ORDER BY oos_accesses.rowid"
        ),
        json!([[2, "draft", "run", null], [2, "draft", "preview", null]])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_during_oos_read_prevents_run_attachment_and_keeps_access() {
    let f = Arc::new(Fixture::new());
    f.factor("signal", "close", None, StatusCode::CREATED).await;
    f.hypothesis("study", None).await;
    let gate = f.workspace.0.join("block-read");
    fs::write(&gate, b"").unwrap();
    let running = Arc::clone(&f);
    let request = tokio::spawn(async move {
        running
            .request(
                Method::POST,
                RUNS,
                Some("agent"),
                Some(run("signal", Some("study"), true)),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.reads() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("run did not reach its adapter read");
    assert_eq!(
        f.query(
            "SELECT oos_used, kind, run_id FROM hypotheses JOIN oos_accesses ON id = hypothesis_id"
        ),
        json!([[1, "run", null]])
    );
    f.post(
        &format!("{HYPOTHESES}/study/archive"),
        None,
        json!({}),
        StatusCode::OK,
    )
    .await;
    fs::remove_file(gate).unwrap();
    let (status, error) = request.await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert!(
        error["error"].as_str().unwrap().contains("archived"),
        "{error}"
    );
    assert_eq!(f.get(RUNS).await, json!([]));
    assert_eq!(
        f.query("SELECT oos_used, status, kind, run_id FROM hypotheses JOIN oos_accesses ON id = hypothesis_id"),
        json!([[1, "archived", "run", null]])
    );
}

#[tokio::test]
async fn human_oos_uses_only_the_existing_global_run_counter_and_artifacts_hash_file_bytes() {
    let f = Fixture::new();
    f.hypothesis("study", None).await;
    f.factor("signal", "close", None, StatusCode::CREATED).await;
    f.post(
        PREVIEW,
        None,
        run("signal", Some("study"), true),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        f.query(
            "SELECT oos_used, status, (SELECT count(*) FROM runs),
                        (SELECT count(*) FROM oos_access_v2) FROM hypotheses"
        ),
        json!([[0, "draft", 0, 0]])
    );
    let summary = f
        .post(RUNS, None, run("signal", None, true), StatusCode::CREATED)
        .await;
    assert_eq!(summary["actor"], "human");
    assert_eq!(summary["purpose"], "research");
    assert!(summary.get("hypothesis_id").is_none());
    assert_eq!(summary["snooping_guard"]["oos_access_count"], 1);
    assert_eq!(
        f.query("SELECT (SELECT count(*) FROM oos_accesses), (SELECT oos_used FROM hypotheses)"),
        json!([[0, 0]])
    );

    let csv = b"date,symbol,value\n2024-01-02,US:A,1\n2024-01-02,US:B,2\n2024-01-02,US:C,3\n2024-01-02,US:D,4\n";
    fs::write(f.workspace.0.join("factor.csv"), csv).unwrap();
    for (id, path) in [
        ("relative", "factor.csv".to_owned()),
        (
            "absolute",
            f.workspace
                .0
                .join("factor.csv")
                .to_str()
                .unwrap()
                .to_owned(),
        ),
    ] {
        f.post(
            FACTORS,
            None,
            json!({"id":id,"name":id,"source":{"type":"artifact","path":path}}),
            StatusCode::CREATED,
        )
        .await;
        let path = format!("{FACTORS}/{id}/evaluate");
        let req = json!({"source_id":"test", "forward_days":1, "quantiles":2});
        let first = f.post(&path, None, req.clone(), StatusCode::OK).await;
        assert_eq!(first, f.post(&path, None, req, StatusCode::OK).await);
        let eval = f.get(&format!("{EVALS}?factor_id={id}")).await;
        assert_eq!(eval[0]["expr_hash"], sha256_hex(csv));
        assert_eq!(eval[0]["origin"], "human");
    }
    assert_eq!(
        f.get(TRIALS).await,
        json!({"total_trials":3,"total_runs":1,"total_evals":2})
    );
    let changed = b"date,symbol,value\n2024-01-02,US:A,4\n2024-01-02,US:B,3\n2024-01-02,US:C,2\n2024-01-02,US:D,1\n";
    fs::write(f.workspace.0.join("factor.csv"), changed).unwrap();
    f.post(
        &format!("{FACTORS}/relative/evaluate"),
        None,
        json!({"source_id":"test", "forward_days":1, "quantiles":2}),
        StatusCode::OK,
    )
    .await;
    let evals = f.get(&format!("{EVALS}?factor_id=relative")).await;
    assert_eq!(evals.as_array().unwrap().len(), 2);
    assert_eq!(evals[0]["expr_hash"], sha256_hex(changed));
    assert_eq!(evals[1]["expr_hash"], sha256_hex(csv));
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
