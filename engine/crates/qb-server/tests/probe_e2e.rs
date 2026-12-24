mod common;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    env, fs,
    future::poll_fn,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;

const ROUTE: &str = "/api/v1/sources/probe";
const STANDARD: &str =
    "ts,symbol,open,high,low,close,volume\n2024-01-02,A,1,2,1,2,5\n2024-01-03,B,2,3,2,3,6\n";
const FIXTURE_ROOT: &str = "QB_SOURCE_PROBE_FIXTURE_ROOT";

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn isolated(name: &str) -> Option<TempRoot> {
    if env::var_os(FIXTURE_ROOT).is_some() {
        return None;
    }
    let root = TempRoot(env::temp_dir().join(format!("qb-probe-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let path = root.0.canonicalize().unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(FIXTURE_ROOT, &path)
        .env("QB_BIN", common::qb_binary())
        .env("QB_REGISTRY", path.join("global.toml"))
        .env("QB_READ_CACHE_DIR", path.join("cache"))
        .env("QB_TRUSTED_WORKSPACES", path.join("trust.json"))
        .env("QB_ACTIVE_WORKSPACE_FILE", path.join("active.json"))
        .status()
        .unwrap();
    assert!(status.success(), "isolated probe test failed: {status}");
    Some(root)
}

fn fixture() -> (PathBuf, PathBuf, Router) {
    let root = PathBuf::from(env::var_os(FIXTURE_ROOT).unwrap());
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        workspace.join("quant-bench.toml"),
        "[workspace]\nname = 'Probe fixture'\n",
    )
    .unwrap();
    let registry = root.join("global.toml");
    fs::write(&registry, "# Probe registry fixture\n").unwrap();
    let app = build_router(EngineState::load_with_registry(&workspace, &registry).unwrap());
    (root, registry, app)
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

async fn post(app: &Router, body: Body, agent: bool, expected: StatusCode) -> Value {
    let mut request = Request::post(ROUTE).header("content-type", "application/json");
    if agent {
        request = request.header("x-qb-actor", "agent");
    }
    let response = send(app.clone().into_service(), request.body(body).unwrap()).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

async fn scan(app: &Router, path: &Path, expected: StatusCode) -> Value {
    post(
        app,
        Body::from(json!({"path": path}).to_string()),
        false,
        expected,
    )
    .await
}

fn tree(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            paths.extend(tree(&entry.path()));
        }
        paths.push(entry.path());
    }
    paths.sort_unstable();
    paths
}

#[test]
fn agent_cannot_probe_even_with_invalid_body() {
    if let Some(_root) = isolated("agent_cannot_probe_even_with_invalid_body") {
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (root, _, app) = fixture();
        let file = root.join("workspace/prices.csv");
        fs::write(&file, STANDARD).unwrap();
        for body in ["{".to_owned(), json!({"path": file}).to_string()] {
            let result = post(&app, Body::from(body), true, StatusCode::FORBIDDEN).await;
            assert_eq!(result["error_code"], "probe_requires_human");
        }
    });
}

#[test]
fn source_probe_contract_and_read_only() {
    if let Some(_root) = isolated("source_probe_contract_and_read_only") {
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (root, registry, app) = fixture();
        let workspace = root.join("workspace");
        let data = workspace.join("data");
        let empty = workspace.join("empty");
        fs::create_dir_all(data.join("nested")).unwrap();
        fs::create_dir(&empty).unwrap();
        let csv = data.join("aa.csv");
        fs::write(&csv, STANDARD).unwrap();
        fs::write(data.join("nested/ignored.csv"), "bad").unwrap();
        fs::write(data.join("bb.csv"), "ts,other\n2024-01-02,3\n").unwrap();
        let aliases = workspace.join("aliases.csv");
        fs::write(&aliases, "trade_date,code,o,h,l,c,vol\n2024-01-02,A,1,2,1,2,5\n").unwrap();
        let parquet = workspace.join("daily.parquet");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../examples/demo-workspace/data/us_daily/bars.parquet"),
            &parquet,
        ).unwrap();
        let corrupt = workspace.join("broken.parquet");
        fs::write(&corrupt, "private fixture value").unwrap();
        let malformed = workspace.join("malformed.csv");
        fs::write(&malformed, "a,b\nprivate fixture value\n").unwrap();
        let unsupported = workspace.join("unsupported.json");
        fs::write(&unsupported, "{}").unwrap();
        let sparse = workspace.join("sparse.csv");
        let sparse_file = fs::File::create(&sparse).unwrap();
        use std::io::Write;
        (&sparse_file).write_all(STANDARD.as_bytes()).unwrap();
        sparse_file.set_len(2 * 1024 * 1024 * 1024).unwrap();
        drop(sparse_file);
        let registry_before = fs::read(&registry).unwrap();
        let listing_before = tree(&root);

        let result = scan(&app, &data, StatusCode::OK).await;
        assert_eq!(result["path"], json!(data.canonicalize().unwrap()));
        assert_eq!(result["kind"], "directory");
        assert_eq!(result["format"], "csv");
        assert_eq!(result["file_count"], 2);
        assert_eq!(result["total_bytes"], fs::metadata(&csv).unwrap().len() + fs::metadata(data.join("bb.csv")).unwrap().len());
        assert_eq!(result["inspected_files"], json!(["aa.csv", "bb.csv"]));
        assert_eq!(result["warnings"].as_array().unwrap().len(), 1);
        assert!(result["warnings"][0].as_str().unwrap().contains("bb.csv"));
        assert_eq!(result["standard_ready"], true);
        assert_eq!(result["layout_guess"], "long");
        assert_eq!(result["time"], json!({"column":"ts","min":"2024-01-02","max":"2024-01-03","frequency_guess":"1d"}));
        assert_eq!(result["symbols"], json!({"column":"symbol","distinct_in_sample":2,"examples":["A","B"]}));
        assert_eq!(result["columns"][0], json!({"name":"ts","type":"date","arrow_type":null,"null_ratio":0.0,"role_guess":"ts","reason":null}));

        let result = scan(&app, &parquet, StatusCode::OK).await;
        assert_eq!(result["format"], "parquet");
        assert_eq!(result["standard_ready"], true);
        assert_eq!(result["sample"]["rows"].as_array().unwrap().len(), 20);
        let result = scan(&app, &aliases, StatusCode::OK).await;
        assert_eq!(result["standard_ready"], false);
        assert_eq!(result["missing_required"], json!(["open","high","low","close","volume","ts","symbol"]));
        assert_eq!(result["suggested_mapping"], json!({
            "ts":"trade_date","symbol":"code","open":"o","high":"h","low":"l","close":"c","volume":"vol"
        }));
        assert_eq!(result["layout_guess"], "long");
        let result = scan(&app, &data.join("bb.csv"), StatusCode::OK).await;
        assert_eq!(result["layout_guess"], "per_symbol");
        assert_eq!(result["symbols"], json!({"column":null,"distinct_in_sample":0,"examples":[]}));

        for (path, code) in [
            (empty, "no_data_files"),
            (corrupt, "unreadable_file"),
            (malformed, "unreadable_file"),
            (workspace.join("missing.csv"), "path_not_found"),
            (PathBuf::from("private/relative.csv"), "path_not_absolute"),
            (unsupported, "unsupported_file"),
        ] {
            let result = scan(&app, &path, StatusCode::BAD_REQUEST).await;
            assert_eq!(result["error_code"], code);
            assert_eq!(result["message"], path.file_name().unwrap().to_str().unwrap());
        }

        for invalid in [json!(0), json!(51), json!(-1), json!(1.5), json!("2"), Value::Null] {
            let body = Body::from(json!({"path": csv, "sample_rows": invalid}).to_string());
            post(&app, body, false, StatusCode::BAD_REQUEST).await;
        }
        let body = Body::from(json!({"path": csv, "sample_rows": 1}).to_string());
        let result = post(&app, body, false, StatusCode::OK).await;
        assert_eq!(result["sample"]["rows"].as_array().unwrap().len(), 1);
        let start = Instant::now();
        let result = scan(&app, &sparse, StatusCode::OK).await;
        let elapsed = start.elapsed();
        println!("2 GiB sparse CSV probe completed in {elapsed:?}");
        assert!(elapsed < Duration::from_secs(2));
        assert_eq!(result["total_bytes"], 2u64 * 1024 * 1024 * 1024);
        assert_eq!(result["sample"]["rows"].as_array().unwrap().len(), 2);
        assert_eq!(result["warnings"].as_array().unwrap().len(), 1);

        assert_eq!(fs::read(&registry).unwrap(), registry_before);
        assert_eq!(tree(&root), listing_before);
        assert!(!root.join("cache").exists());
        assert_no_mcp_probe().await;

        for method in [Method::GET, Method::DELETE] {
            let request = Request::builder().method(method).uri(ROUTE).body(Body::empty()).unwrap();
            let response = send(app.clone().into_service(), request).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    });
}

async fn assert_no_mcp_probe() {
    let mut child = tokio::process::Command::new(common::qb_binary())
        .args(["mcp", "--engine-url", "http://127.0.0.1:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    drop(input);
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    let tools = reply["result"]["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    assert!(
        tools
            .iter()
            .all(|tool| !tool["name"].as_str().unwrap().contains("probe"))
    );
}
