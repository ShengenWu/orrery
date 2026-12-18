use arrow_array::{Date32Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode},
};
use qb_data::{DataManager, Registry, UniverseSel};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    env, fs,
    future::poll_fn,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::Arc,
    time::SystemTime,
};

const FIXTURE_ROOT: &str = "QB_M91A_FIXTURE_ROOT";
const KEEP_EVIDENCE: &str = "QB_M91A_KEEP_EVIDENCE";

fn qb_binary() -> PathBuf {
    // Workspace tests build qb with the real standard adapter. A server-only run can set QB_BIN
    // to an already built qb, or build qb-cli in the same target directory first.
    env::var_os("QB_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(format!("qb{}", env::consts::EXE_SUFFIX))
        })
        .canonicalize()
        .expect("build qb-cli or set QB_BIN for the local registry E2E")
}

#[test]
fn local_registry_end_to_end() {
    if let Some(root) = env::var_os(FIXTURE_ROOT) {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(exercise(Path::new(&root)));
        return;
    }
    let exe = env::current_exe().unwrap();
    let qb = qb_binary();
    let root = env::temp_dir().join(format!("qb-local-registry-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let cache = env::var_os("QB_READ_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.clone())
        .join(root.file_name().unwrap());
    // Isolate adapter and cache environment changes from the test harness and its other tests.
    let status = Command::new(exe)
        .args(["--exact", "local_registry_end_to_end", "--nocapture"])
        .env(FIXTURE_ROOT, &root)
        .env("QB_BIN", &qb)
        .env("QB_REGISTRY", root.join("global.toml"))
        .env("QB_READ_CACHE_DIR", &cache)
        .env_remove("QB_NO_READ_CACHE")
        .status()
        .unwrap();
    if env::var_os(KEEP_EVIDENCE).is_none() {
        if cache.exists() {
            fs::remove_dir_all(cache).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }
    assert!(status.success(), "{status}");
}

#[test]
fn cli_workspace_registry_writes_validate_dataset_fields() {
    let qb = qb_binary();
    let root = env::temp_dir().join(format!(
        "qb-cli-workspace-registry-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let labels = root.join("labels.arrow");
    fs::write(&labels, dataset_ipc()).unwrap();
    for (name, same_file, independent_local) in [
        ("no_local", false, false),
        ("same_path", true, false),
        ("empty_local", false, true),
    ] {
        let workspace = root.join(name);
        let local = workspace.join("registry.toml");
        let global = if same_file {
            local.clone()
        } else {
            root.join(format!("{name}-global.toml"))
        };
        let categories = workspace.join("data/categories");
        let bars = workspace.join("data/bars");
        fs::create_dir_all(&categories).unwrap();
        fs::create_dir_all(&bars).unwrap();
        fs::write(
            workspace.join("quant-bench.toml"),
            "[workspace]\nname = 'CLI registry write'\n",
        )
        .unwrap();
        fs::write(categories.join("prices.parquet"), category_prices_fixture()).unwrap();
        fs::write(
            bars.join("prices.csv"),
            "symbol,ts,open,high,low,close,volume\nUS:A,2024-01-02,101,101,101,101,1000\n",
        )
        .unwrap();
        let original_global = b"# Preserve these exact global bytes.\n\n";
        fs::write(&global, original_global).unwrap();
        if independent_local {
            fs::write(&local, b"").unwrap();
        }

        let output = isolated_cli(&qb, &workspace, &global)
            .current_dir(&root)
            .args(["dataset", "register", "--id", "sectors", "--file"])
            .arg(&labels)
            .arg("--workspace")
            .arg(&workspace)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dataset: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(dataset["fields"], json!(["sector"]));
        assert!(
            workspace
                .join(".quant-bench/datasets/sectors/dataset.toml")
                .is_file()
        );

        let output = register_cli_source(&qb, &workspace, &global, "conflict", &categories);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            !output.status.success(),
            "{name}: conflicting source was accepted"
        );
        assert!(stderr.contains("dataset field 'sector' from dataset 'sectors' is already declared by source 'conflict'"), "{name}: {stderr}");
        assert_eq!(fs::read(&global).unwrap(), original_global, "{name}");
        assert_eq!(local.exists(), same_file || independent_local, "{name}");
        if independent_local {
            assert!(fs::read(&local).unwrap().is_empty(), "{name}");
        }
        println!(
            "{name}: {} rejects sector; global bytes unchanged; local exists={}; {}",
            output.status,
            local.exists(),
            stderr.trim()
        );
        assert_cli_serves(&qb, &workspace, &global, "after rejection");

        let output = register_cli_source(&qb, &workspace, &global, "valid", &bars);
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let registry = Registry::load(&global).unwrap();
        assert_eq!(
            registry
                .sources
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["valid"]
        );
        assert_cli_serves(&qb, &workspace, &global, "after valid registration");
        assert_eq!(local.exists(), same_file || independent_local, "{name}");
        if independent_local {
            assert!(fs::read(&local).unwrap().is_empty(), "{name}");
        }
        println!("{name}: valid source registered in {}", global.display());
    }

    let outside = root.join("outside_workspace");
    let global = root.join("outside-global.toml");
    let output = register_cli_source(
        &qb,
        &outside,
        &global,
        "global_only",
        &root.join("no_local/data/categories"),
    );
    assert!(
        output.status.success(),
        "outside workspace: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        Registry::load(&global)
            .unwrap()
            .sources
            .contains_key("global_only")
    );
    assert!(!outside.join("registry.toml").exists());
    println!("outside_workspace: global source registration passed");
    if env::var_os(KEEP_EVIDENCE).is_none() {
        fs::remove_dir_all(root).unwrap();
    }
}

fn isolated_cli(qb: &Path, workspace: &Path, global: &Path) -> Command {
    let mut command = Command::new(qb);
    command
        .current_dir(workspace)
        .env("QB_REGISTRY", global)
        .env("QB_READ_CACHE_DIR", workspace.join(".quant-bench/reads"))
        .env("QB_BIN", qb)
        .env("RUST_LOG", "off");
    command
}

fn register_cli_source(
    qb: &Path,
    workspace: &Path,
    global: &Path,
    id: &str,
    path: &Path,
) -> Output {
    // serve removes its daemon metadata on exit. Isolate notify_daemon before every write.
    let state = workspace.join(".quant-bench");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("daemon.json"), br#"{"port":0}"#).unwrap();
    isolated_cli(qb, workspace, global)
        .args([
            "source",
            "register",
            id,
            "--name",
            id,
            "--market",
            "US",
            "--timezone",
            "America/New_York",
            "--currency",
            "USD",
            "--adjustment",
            "raw",
            "--path",
        ])
        .arg(path)
        .args(["--adapter", "standard", "--arg", "layout=long"])
        .output()
        .unwrap()
}

fn assert_cli_serves(qb: &Path, workspace: &Path, global: &Path, phase: &str) {
    let output = isolated_cli(qb, workspace, global)
        .args([
            "serve",
            "--workspace",
            ".",
            "--port",
            "0",
            "--exit-on-stdin-eof",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{} {phase}: {}",
        workspace.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let ready: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(ready["event"], "listening");
    assert!(
        ready["port"]
            .as_u64()
            .is_some_and(|port| (1..=u16::MAX as u64).contains(&port))
    );
    assert!(!workspace.join(".quant-bench/daemon.json").exists());
    println!(
        "{} {phase}: serve {ready}, {} with daemon metadata cleaned",
        workspace.display(),
        output.status
    );
}

fn source_section(id: &str, path: &str) -> String {
    format!(
        "[sources.{id}]\nname = '{id}'\nmarket = 'US'\nfrequency = '1d'\ntimezone = 'America/New_York'\n\
         currency = 'USD'\nadjustment = 'raw'\npath = '{path}'\nadapter = 'standard'\nlayout = 'long'\n\n"
    )
}

fn workspace(root: &Path, name: &str, first_close: f64) -> PathBuf {
    let workspace = root.join(name);
    let bars = workspace.join("data/bars");
    fs::create_dir_all(&bars).unwrap();
    fs::write(
        workspace.join("quant-bench.toml"),
        "[workspace]\nname = 'Local registry'\ndefault_universe = 'pool'\n",
    )
    .unwrap();
    let mut registry = source_section("demo", "./data/bars");
    registry.push_str(&source_section("local_only", "./data/bars"));
    registry.push_str("[universes.pool]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A']\n\n");
    registry.push_str("[markets.US]\nprimary_source = 'demo'\n");
    fs::write(workspace.join("registry.toml"), registry).unwrap();
    let mut csv = String::from("symbol,ts,open,high,low,close,volume,vwap\n");
    for (offset, day) in [2, 3, 4, 5, 8, 9, 10, 11, 12].into_iter().enumerate() {
        for (symbol, base) in [("US:A", first_close), ("US:SPY", first_close + 30.0)] {
            let price = base + offset as f64;
            csv.push_str(&format!(
                "{symbol},2024-01-{day:02},{price},{price},{price},{price},1000,{price}\n"
            ));
        }
    }
    fs::write(bars.join("prices.csv"), csv).unwrap();
    let categories = workspace.join("data/categories");
    fs::create_dir(&categories).unwrap();
    fs::write(categories.join("prices.parquet"), category_prices_fixture()).unwrap();
    workspace
}

async fn request(
    router: &Router,
    method: Method,
    uri: &str,
    content_type: &str,
    body: Vec<u8>,
    expected: StatusCode,
) -> (HeaderMap, Value) {
    async fn send(
        mut service: impl axum::ServiceExt<
            Request<Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        >,
        request: Request<Body>,
    ) -> axum::response::Response {
        poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
        service.call(request).await.unwrap()
    }
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap();
    let response = send(router.clone().into_service(), request).await;
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    assert_eq!(
        parts.status,
        expected,
        "{uri}: {}",
        String::from_utf8_lossy(&body)
    );
    (parts.headers, serde_json::from_slice(&body).unwrap())
}

async fn json_request(
    router: &Router,
    method: Method,
    uri: &str,
    body: Value,
    expected: StatusCode,
) -> (HeaderMap, Value) {
    request(
        router,
        method,
        uri,
        "application/json",
        body.to_string().into_bytes(),
        expected,
    )
    .await
}

fn source_json(id: &str, path: &Path) -> Value {
    json!({
        "id": id, "name": "Global", "market": "US", "frequency": "1d", "timezone": "America/New_York",
        "currency": "USD", "adjustment": "raw", "path": path, "adapter": "standard", "layout": "long",
    })
}

fn assert_shadowed(headers: HeaderMap, entry: &str) {
    let warning = headers["x-qb-warning"].to_str().unwrap();
    assert!(
        warning.contains(entry) && warning.contains("shadowed by workspace-local registry.toml"),
        "{warning}"
    );
}

fn assert_local_only(body: Value) {
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("read-only workspace-local registry.toml")
            && error.contains("no global registration"),
        "{body}"
    );
}

fn dataset_ipc() -> Vec<u8> {
    let batch = RecordBatch::try_from_iter([
        (
            "symbol",
            Arc::new(StringArray::from(vec!["US:A"])) as arrow_array::ArrayRef,
        ),
        ("ts", Arc::new(Date32Array::from(vec![19_724]))),
        ("sector", Arc::new(StringArray::from(vec!["Tech"]))),
    ])
    .unwrap();
    let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
    writer.write(&batch).unwrap();
    writer.into_inner().unwrap()
}

fn cli(cwd: &Path, args: &[&str], success: bool) -> Output {
    let output = Command::new(env::var_os("QB_BIN").unwrap())
        .current_dir(cwd)
        .env("RUST_LOG", "off")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn assert_cli_warning(output: Output, entry: &str) {
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&format!(
            "warning: {entry} is shadowed by workspace-local registry.toml"
        )),
        "{stderr}"
    );
    println!("CLI stderr: {}", stderr.trim());
}

fn first_close(data: &DataManager) -> f64 {
    data.panel(
        "demo",
        &UniverseSel::Registered("pool".into()),
        Some("2024-01-02"),
        Some("2024-01-12"),
        &[],
    )
    .unwrap()
    .close[0]
}

fn check_shared_cache(a: &EngineState, b: &EngineState, ws_a: &Path, global_path: &Path) {
    let cache = PathBuf::from(env::var_os("QB_READ_CACHE_DIR").unwrap());
    assert_eq!(Path::new(&a.data.read_cache_stats().path), cache);
    assert_eq!(Path::new(&b.data.read_cache_stats().path), cache);
    assert_eq!(a.data.read_cache_stats().files, 0);
    let price_a = first_close(&a.data);
    assert_eq!(price_a, 101.0);
    let first = fs::read_dir(&cache)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "arrow"))
        .unwrap();
    assert_eq!(a.data.read_cache_stats().files, 1);
    let price_b = first_close(&b.data);
    assert_eq!(price_b, 203.0);
    assert_eq!(b.data.read_cache_stats().files, 2);
    let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&first)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let cold =
        DataManager::open_for_workspace(global_path, ws_a, ws_a.join(".quant-bench/datasets"))
            .unwrap();
    assert_eq!(first_close(&cold), price_a);
    assert_eq!(cold.read_cache_stats().files, 2);
    assert!(fs::metadata(first).unwrap().modified().unwrap() > old);
    println!(
        "Shared QB_READ_CACHE_DIR={} ws_a close={price_a} ws_b close={price_b}; two disk entries and a cold disk hit",
        cache.display()
    );
}

async fn check_writes(router: &Router, a: &EngineState, ws_a: &Path, global_path: &Path) {
    let local_path = ws_a.join("registry.toml");
    let original_local = fs::read(&local_path).unwrap();
    let local_demo = a.data.source_entry("demo").unwrap();
    let categories = ws_a.join("data/categories");
    let (headers, report) = json_request(
        router,
        Method::POST,
        "/api/v1/sources",
        source_json("demo", &categories),
        StatusCode::CREATED,
    )
    .await;
    assert_shadowed(headers, "source 'demo'");
    assert_eq!(
        report["description"]["categorical_fields"],
        json!(["sector"])
    );
    let saved_global = fs::read(global_path).unwrap();
    for (id, expected) in [
        ("demo", Some(saved_global.as_slice())),
        ("local_only", None),
    ] {
        let (headers, report) = json_request(
            router,
            Method::POST,
            "/api/v1/sources",
            source_json(id, &ws_a.join("missing")),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert_shadowed(headers, &format!("source '{id}'"));
        assert_eq!(report["ok"], false);
        assert!(report["errors"].to_string().contains("missing"));
        if let Some(expected) = expected {
            assert_eq!(fs::read(global_path).unwrap(), expected);
        } else {
            assert!(
                !Registry::load(global_path)
                    .unwrap()
                    .sources
                    .contains_key(id)
            );
        }
    }
    let (_, error) = json_request(
        router,
        Method::DELETE,
        "/api/v1/sources/local_only",
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_local_only(error);
    let (headers, _) = json_request(
        router,
        Method::DELETE,
        "/api/v1/sources/demo",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_shadowed(headers, "source 'demo'");
    let (_, error) = json_request(
        router,
        Method::DELETE,
        "/api/v1/universes/pool",
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_local_only(error);
    let (headers, _) = json_request(
        router,
        Method::POST,
        "/api/v1/universes",
        json!({
            "id":"pool", "market":"US", "type":"static", "symbols":["US:SPY"],
        }),
        StatusCode::CREATED,
    )
    .await;
    assert_shadowed(headers, "universe 'pool'");
    let (headers, _) = json_request(
        router,
        Method::DELETE,
        "/api/v1/universes/pool",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_shadowed(headers, "universe 'pool'");
    assert_eq!(a.data.source_entry("demo").unwrap(), local_demo);

    // A successful CLI write ordinarily notifies a daemon. Keep the fixture away from the host port.
    fs::write(ws_a.join(".quant-bench/daemon.json"), r#"{"port":0}"#).unwrap();
    let source = cli(
        ws_a,
        &[
            "source",
            "register",
            "demo",
            "--name",
            "CLI global",
            "--market",
            "US",
            "--timezone",
            "America/New_York",
            "--currency",
            "USD",
            "--adjustment",
            "raw",
            "--path",
            "./data/bars",
            "--adapter",
            "standard",
            "--arg",
            "layout=long",
            "--primary",
        ],
        true,
    );
    assert!(String::from_utf8_lossy(&source.stderr).contains("warning: market 'US' is shadowed"));
    assert_cli_warning(source, "source 'demo'");
    assert_cli_warning(
        cli(ws_a, &["source", "remove", "demo"], true),
        "source 'demo'",
    );
    assert_cli_warning(
        cli(
            ws_a,
            &[
                "universe",
                "register",
                "pool",
                "--market",
                "US",
                "--type",
                "static",
                "--symbols",
                "US:SPY",
            ],
            true,
        ),
        "universe 'pool'",
    );
    assert_cli_warning(
        cli(ws_a, &["universe", "remove", "pool"], true),
        "universe 'pool'",
    );
    let global = Registry::load(global_path).unwrap();
    assert!(global.sources.is_empty() && global.universes.is_empty());
    assert_eq!(fs::read(local_path).unwrap(), original_local);
}

async fn check_datasets(
    router: &Router,
    a: &EngineState,
    ws_a: &Path,
    ws_b: &Path,
    global_path: &Path,
) {
    let data = dataset_ipc();
    let endpoint = "/api/v1/datasets?id=sectors&source=test";
    let media = "application/vnd.apache.arrow.stream";
    let (_, registered) = request(
        router,
        Method::POST,
        endpoint,
        media,
        data.clone(),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(registered["fields"], json!(["sector"]));
    let global_before = fs::read(global_path).unwrap();
    let (_, error) = json_request(
        router,
        Method::POST,
        "/api/v1/sources",
        source_json("categories", &ws_a.join("data/categories")),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("dataset field 'sector'"),
        "{error}"
    );

    for workspace in [ws_a, ws_b] {
        let path = workspace.join("registry.toml");
        let mut local = fs::read_to_string(&path).unwrap();
        local.push_str(&source_section("categories", "./data/categories"));
        fs::write(path, local).unwrap();
    }
    let (_, error) = json_request(
        router,
        Method::POST,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("dataset field 'sector'"),
        "{error}"
    );
    assert!(a.data.source_entry("categories").is_err());
    let failed_open =
        DataManager::open_for_workspace(global_path, ws_a, ws_a.join(".quant-bench/datasets"))
            .err()
            .unwrap();
    assert!(
        failed_open.to_string().contains("dataset field 'sector'"),
        "{failed_open}"
    );
    assert_eq!(fs::read(global_path).unwrap(), global_before);

    // The second workspace has no conflicting Dataset yet, so the local source can load.
    let b = EngineState::load(ws_b).unwrap();
    let router = build_router(b);
    let (_, error) = request(
        &router,
        Method::POST,
        endpoint,
        media,
        data.clone(),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let expected = "dataset field 'sector' is already declared by source 'categories'";
    assert!(
        error["error"].as_str().unwrap().contains(expected),
        "{error}"
    );
    let upload = ws_b.join("labels.arrow");
    fs::write(&upload, data).unwrap();
    let output = cli(
        ws_a,
        &[
            "dataset",
            "register",
            "--workspace",
            ws_b.to_str().unwrap(),
            "--id",
            "sectors",
            "--file",
            upload.to_str().unwrap(),
        ],
        false,
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(expected), "{stderr}");
    println!("CLI Dataset stderr: {}", stderr.trim());
}

async fn check_evidence(router: &Router, ws_a: &Path) {
    json_request(
        router,
        Method::POST,
        "/api/v1/factors",
        json!({
            "id":"score", "name":"Score", "source":{"type":"dsl","expression":"close"},
        }),
        StatusCode::CREATED,
    )
    .await;
    let (_, run) = json_request(router, Method::POST, "/api/v1/runs", json!({
        "strategy":{
            "id":"local_registry", "name":"Local registry",
            "signals":[{"factor_id":"score","weight":1.0}],
            "portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},"weighting":"equal","rebalance":"daily"},
        },
        "source_id":"demo", "universe_id":"pool", "window":{"in_sample":["2024-01-02","2024-01-12"]},
    }), StatusCode::CREATED).await;
    let path = ws_a
        .join(".quant-bench/runs")
        .join(run["run_id"].as_str().unwrap())
        .join("evidence.json");
    let bytes = fs::read(&path).unwrap();
    let evidence: Value = serde_json::from_slice(&bytes).unwrap();
    let frozen = Path::new(evidence["source_snapshot"]["path"].as_str().unwrap());
    assert!(frozen.is_absolute());
    assert_eq!(frozen, ws_a.join("data/bars").canonicalize().unwrap());
    assert_eq!(run["evidence_sha256"], qb_schema::sha256_hex(&bytes));
    println!(
        "evidence.json={} frozen source path={}",
        path.display(),
        frozen.display()
    );
}

async fn exercise(root: &Path) {
    let global_path = root.join("global.toml");
    let ws_a = workspace(root, "ws_a", 101.0);
    let ws_b = workspace(root, "ws_b", 203.0);
    let a = EngineState::load(&ws_a).unwrap();
    let b = EngineState::load(&ws_b).unwrap();
    check_shared_cache(&a, &b, &ws_a, &global_path);
    drop(b);
    let router = build_router(a.clone());
    check_writes(&router, &a, &ws_a, &global_path).await;
    check_evidence(&router, &ws_a).await;
    check_datasets(&router, &a, &ws_a, &ws_b, &global_path).await;
}

fn category_prices_fixture() -> Vec<u8> {
    // One uncompressed Parquet row (US:A, 2024-01-02, OHLC 100, volume 1000, sector Tech).
    // Keep the fixture inline so this test needs neither a Parquet dev dependency nor PyArrow.
    const HEX: &str = "
504152311500151c151c2c15021500150615061c000000020000000201040000
0055533a411500151415142c15021500150615061c0000000200000002010c4d
00001500151c151c2c15021500150615061c0000000200000002010000000000
0059401500151c151c2c15021500150615061c00000002000000020100000000
000059401500151c151c2c15021500150615061c000000020000000201000000
00000059401500151c151c2c15021500150615061c0000000200000002010000
0000000059401500151c151c2c15021500150615061c00000002000000020100
00000000408f401500151c151c2c15021500150615061c000000020000000201
04000000546563681504199c35001806736368656d61151000150c2502180673
796d626f6c25004c1c0000001502250218027473250c4c6c000000150a250218
046f70656e00150a250218046869676800150a250218036c6f7700150a250218
05636c6f736500150a25021806766f6c756d6500150c25021806736563746f72
25004c1c0000001602191c198c26001c150c1925060019180673796d626f6c15
001602164216422608491c150015001502003c16081906192600020000002600
1c150219250600191802747315001602163a163a264a491c150015001502003c
29061926000200000026001c150a192506001918046f70656e15001602164216
42268401491c150015001502003c29061926000200000026001c150a19250600
19180468696768150016021642164226c601491c150015001502003c29061926
000200000026001c150a192506001918036c6f77150016021642164226880249
1c150015001502003c29061926000200000026001c150a19250600191805636c
6f7365150016021642164226ca02491c150015001502003c2906192600020000
0026001c150a19250600191806766f6c756d651500160216421642268c03491c
150015001502003c29061926000200000026001c150c19250600191806736563
746f72150016021642164226ce03491c150015001502003c1608190619260002
00000016880416022608168804002820706172717565742d6370702d6172726f
772076657273696f6e2032342e302e30198c1c00001c00001c00001c00001c00
001c00001c00001c0000004302000050415231
";
    HEX.split_whitespace()
        .flat_map(|line| {
            (0..line.len())
                .step_by(2)
                .map(move |i| u8::from_str_radix(&line[i..i + 2], 16).unwrap())
        })
        .collect()
}
