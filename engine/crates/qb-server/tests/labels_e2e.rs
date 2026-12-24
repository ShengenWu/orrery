#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::{Days, NaiveDate};
use qb_data::SourceEntry;
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    fs,
    future::poll_fn,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

const LABELS: &str = "/api/v1/labels";
const FACTORS: &str = "/api/v1/factors";
const RUNS: &str = "/api/v1/runs";
const TRIALS: &str = "/api/v1/trials";
const SYMBOLS: [&str; 3] = ["US:A", "US:B", "US:SPY"];
const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Fixture {
    app: Router,
    _workspace: Workspace,
}

impl Fixture {
    fn workspace() -> Workspace {
        let workspace =
            Workspace(std::env::temp_dir().join(format!("qb-labels-{}", uuid::Uuid::new_v4())));
        let root = &workspace.0;
        fs::create_dir(root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname='Labels test'\ndefault_universe='test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!("[universes.test]\nmarket='US'\ntype='static'\nsymbols={SYMBOLS:?}\n"),
        )
        .unwrap();
        workspace
    }

    fn new() -> Self {
        let workspace = Self::workspace();
        let root = &workspace.0;
        let state = EngineState::load_with_registry(root, &root.join("registry.toml")).unwrap();
        Self {
            app: build_router(state),
            _workspace: workspace,
        }
    }

    fn with_prices() -> Self {
        let workspace = Self::workspace();
        let root = &workspace.0;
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
            cat "$3/bars.arrow"
            ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        for (file, result) in [
            (
                "description.json",
                json!({
                    "market":"US", "frequency":"1d", "timezone":"America/New_York",
                    "currency":"USD", "adjustment":"raw", "fields": FIELDS, "natural_order":"by_time"
                }),
            ),
            (
                "instruments.json",
                json!(SYMBOLS.map(|symbol| json!({
                    "symbol":symbol, "start":"2024-01-01", "end":"2024-02-14"
                }))),
            ),
        ] {
            fs::write(
                root.join(file),
                format!("{}\n", json!({"ok":true,"result":result})),
            )
            .unwrap();
        }
        write_prices(root);
        let state = EngineState::load_with_registry(root, &root.join("registry.toml")).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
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
                        bars_per_year: Default::default(),
                        adapter_args: Default::default(),
                    },
                );
                Ok(())
            })
            .unwrap();
        Self {
            app: build_router(state),
            _workspace: workspace,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        agent: bool,
    ) -> (StatusCode, Vec<u8>) {
        let mut request = Request::builder().method(method).uri(path);
        if agent {
            request = request.header("x-qb-actor", "agent");
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = send(self.app.clone().into_service::<Body>(), request).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, body.to_vec())
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.request(Method::GET, path, None, false).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{path}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, body) = self.request(Method::POST, path, Some(body), false).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{path}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }

    async fn patch(&self, path: &str, body: Value, agent: bool, expected: StatusCode) -> Value {
        let (status, body) = self.request(Method::PATCH, path, Some(body), agent).await;
        assert_eq!(
            status,
            expected,
            "{path}: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice(&body).unwrap()
    }

    async fn register(&self, id: &str, tags: Value) {
        self.post(
            FACTORS,
            json!({
                "id": id, "name": id, "tags": tags, "source":{"type":"dsl","expression":"close"}
            }),
        )
        .await;
    }

    async fn backtest(&self, parent: Option<&str>) -> Value {
        self.post(RUNS, json!({
            "source_id":"test",
            "strategy":{
                "id":"toy","name":"Toy","parent_run_id":parent,
                "signals":[{"factor_id":"fixture","weight":1.0}],
                "portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},"weighting":"equal","rebalance":"daily"}
            },
            "window":{"in_sample":["2024-01-01","2024-02-14"]},
            "cost_sensitivity_bps":[]
        })).await
    }
}

async fn send(
    mut app: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| app.poll_ready(cx)).await.unwrap();
    app.call(request).await.unwrap()
}

fn write_prices(root: &Path) {
    let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
    let rows: Vec<_> = (0..45)
        .flat_map(|day| {
            SYMBOLS.into_iter().enumerate().map(move |(index, symbol)| {
                let date = start
                    .checked_add_days(Days::new(day))
                    .unwrap()
                    .to_epoch_days();
                let price = 100.0 + (index + 1) as f64 * (day as f64 + (day as f64).sin());
                (date, symbol, price)
            })
        })
        .collect();
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", DataType::Date32, false),
    ];
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.1))),
        Arc::new(Date32Array::from_iter_values(rows.iter().map(|row| row.0))),
    ];
    for field in FIELDS {
        fields.push(Field::new(field, DataType::Float64, false));
        columns.push(Arc::new(Float64Array::from_iter_values(rows.iter().map(
            |row| match field {
                "high" => row.2 + 1.0,
                "low" => row.2 - 1.0,
                "volume" => 1_000_000.0,
                _ => row.2,
            },
        ))));
    }
    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
    let mut writer = StreamWriter::try_new(
        fs::File::create(root.join("bars.arrow")).unwrap(),
        &batch.schema(),
    )
    .unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();
}

#[tokio::test]
async fn factor_defaults_and_patch_fields_are_independent() {
    let f = Fixture::new();
    let path = "/api/v1/labels/factor/fixture";
    let ok = StatusCode::OK;
    f.register("fixture", json!([" Momentum ", "momentum", "Quality"]))
        .await;
    let filter = "/api/v1/labels?kind=factor&tag=MOMENTUM";
    let initial = f.get(filter).await;
    // The seeded momentum factors also match this query.
    let initial = initial["labels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "fixture")
        .unwrap();
    assert_eq!(
        *initial,
        json!({
            "kind":"factor", "id":"fixture", "tags":["Momentum","Quality"], "archived":false,
            "archived_at":null, "archived_by":null, "updated_at":null
        })
    );
    let archived = f.patch(path, json!({"archived":true}), true, ok).await;
    assert_eq!(archived["tags"], initial["tags"]);
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["archived_by"], "agent");
    assert!(archived["archived_at"].is_string());
    assert!(archived["updated_at"].is_string());
    assert!(
        f.get(filter).await["labels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != "fixture")
    );
    assert!(
        f.get(&format!("{filter}&include_archived=true")).await["labels"]
            .as_array()
            .unwrap()
            .contains(&archived)
    );

    f.register("fixture", json!(["replacement"])).await;
    assert_eq!(
        f.get("/api/v1/labels?tag=QUALITY&include_archived=true")
            .await,
        json!({"labels":[archived]})
    );
    let retagged = f.patch(path, json!({"tags":["New"]}), false, ok).await;
    assert_eq!(retagged["tags"], json!(["New"]));
    for key in ["archived", "archived_at", "archived_by"] {
        assert_eq!(retagged[key], archived[key]);
    }
    let unarchived = f.patch(path, json!({"archived":false}), false, ok).await;
    assert_eq!(unarchived["tags"], json!(["New"]));
    assert_eq!(unarchived["archived"], false);
    assert!(unarchived["archived_at"].is_null());
    assert!(unarchived["archived_by"].is_null());
    assert_eq!(
        f.get("/api/v1/labels?tag=new").await,
        json!({"labels":[unarchived]})
    );
}

#[tokio::test]
async fn invalid_labels_return_http_errors() {
    let f = Fixture::new();
    let path = "/api/v1/labels/factor/fixture";
    f.register("fixture", json!([])).await;
    for tags in [
        json!(vec!["x"; 33]),
        json!([""]),
        json!(["  "]),
        json!(["好".repeat(33)]),
        json!(["a\u{007f}b"]),
        json!(["a, b"]),
        json!(["a\t"]),
        json!([1]),
    ] {
        let error = f
            .patch(path, json!({"tags":tags}), false, StatusCode::BAD_REQUEST)
            .await;
        assert_eq!(error["error_code"], "invalid_tags", "{tags}");
    }
    let mut tags = (0..30).map(|i| format!("tag{i}")).collect::<Vec<_>>();
    tags.extend([format!(" {} ", "好".repeat(32)), "a b".into()]);
    let result = f
        .patch(path, json!({"tags":tags}), false, StatusCode::OK)
        .await;
    assert_eq!(result["tags"].as_array().unwrap().len(), 32);
    assert_eq!(result["tags"][30], "好".repeat(32));
    assert_eq!(result["tags"][31], "a b");
    let result = f
        .patch(
            path,
            json!({"tags":[" Alpha ", "aLPHA", "É", "é", "beta"]}),
            false,
            StatusCode::OK,
        )
        .await;
    assert_eq!(result["tags"], json!(["Alpha", "É", "beta"]));
    f.patch(path, json!({}), false, StatusCode::BAD_REQUEST)
        .await;
    for kind in ["factor", "run"] {
        f.patch(
            &format!("{LABELS}/{kind}/missing"),
            json!({"archived":true}),
            false,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    f.patch(
        "/api/v1/labels/other/fixture",
        json!({"tags":[]}),
        false,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        f.request(Method::GET, "/api/v1/labels?kind=other", None, false)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_patches_persist_one_complete_response() {
    let f = Fixture::new();
    f.register("fixture", json!([])).await;
    let barrier = tokio::sync::Barrier::new(2);
    let write = |tags: Value, archived, agent| {
        let f = &f;
        let barrier = &barrier;
        async move {
            barrier.wait().await;
            f.patch(
                "/api/v1/labels/factor/fixture",
                json!({"tags":tags,"archived":archived}),
                agent,
                StatusCode::OK,
            )
            .await
        }
    };
    let (archive, restore) = tokio::join!(
        write(json!(["first"]), true, true),
        write(json!(["second"]), false, false)
    );
    assert_eq!(archive["tags"], json!(["first"]));
    assert_eq!(archive["archived"], true);
    assert_eq!(archive["archived_by"], "agent");
    assert!(archive["archived_at"].is_string());
    assert_eq!(restore["tags"], json!(["second"]));
    assert_eq!(restore["archived"], false);
    assert!(restore["archived_at"].is_null());
    assert!(restore["archived_by"].is_null());
    let stored = f
        .get("/api/v1/labels?kind=factor&include_archived=true")
        .await;
    let stored = stored["labels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "fixture")
        .unwrap();
    assert!(stored == &archive || stored == &restore, "{stored}");
}

#[tokio::test]
async fn archiving_preserves_trial_bytes_dsr_and_parent_run() {
    let f = Fixture::with_prices();
    f.register("fixture", json!([])).await;
    let run = f.backtest(None).await;
    let id = run["run_id"].as_str().unwrap();
    let path = format!("{LABELS}/run/{id}");
    assert_eq!(
        f.get("/api/v1/labels?kind=run").await,
        json!({"labels":[{
            "kind":"run", "id":id, "tags":[], "archived":false,
            "archived_at":null, "archived_by":null, "updated_at":null
        }]})
    );
    let dsr_path = format!("{RUNS}/{id}/dsr");
    let before = f.request(Method::GET, TRIALS, None, false).await;
    let before_dsr = f.request(Method::GET, &dsr_path, None, false).await;
    assert_eq!(before.0, StatusCode::OK);
    assert_eq!(before_dsr.0, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&before.1).unwrap()["total_runs"],
        1
    );
    assert!(
        serde_json::from_slice::<Value>(&before_dsr.1).unwrap()["bars"]
            .as_u64()
            .unwrap()
            >= 30
    );

    let archived = f
        .patch(&path, json!({"archived":true}), false, StatusCode::OK)
        .await;
    assert_eq!(archived["tags"], json!([]));
    assert_eq!(archived["archived_by"], "human");
    let after = f.request(Method::GET, TRIALS, None, false).await;
    let after_dsr = f.request(Method::GET, &dsr_path, None, false).await;
    for (name, before, after) in [
        ("trials", &before, &after),
        ("DSR", &before_dsr, &after_dsr),
    ] {
        println!(
            "{name} before ({}): {}",
            before.0,
            String::from_utf8_lossy(&before.1)
        );
        println!(
            "{name} after ({}): {}",
            after.0,
            String::from_utf8_lossy(&after.1)
        );
    }
    assert_eq!(before, after, "/api/v1/trials changed after archiving");
    assert_eq!(before_dsr, after_dsr, "DSR changed after archiving");

    assert_eq!(f.get("/api/v1/labels?kind=run").await, json!({"labels":[]}));
    assert_eq!(
        f.get("/api/v1/labels?kind=run&include_archived=true").await,
        json!({"labels":[archived]})
    );
    assert_eq!(f.get(&format!("{RUNS}/{id}")).await["run_id"], id);
    assert_eq!(f.backtest(Some(id)).await["parent_run_id"], id);

    let restored = f
        .patch(
            &path,
            json!({"archived":false,"tags":["Kept"]}),
            true,
            StatusCode::OK,
        )
        .await;
    assert_eq!(restored["archived"], false);
    assert!(restored["archived_at"].is_null());
    assert!(restored["archived_by"].is_null());
    assert_eq!(
        f.get("/api/v1/labels?kind=run&tag=kept").await,
        json!({"labels":[restored]})
    );
}
