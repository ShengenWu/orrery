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
    time::{Duration, Instant, SystemTime},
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
        .env("QB_TRUSTED_WORKSPACES", root.join("trust.json"))
        .env("QB_ADAPTER_PROBE_TIMEOUT_MS", "900")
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
    request_from(router, method, uri, content_type, body, expected, None).await
}

async fn request_from(
    router: &Router,
    method: Method,
    uri: &str,
    content_type: &str,
    body: Vec<u8>,
    expected: StatusCode,
    actor: Option<&str>,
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
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap();
    if let Some(actor) = actor {
        request.headers_mut().insert("x-qb-actor", actor.parse().unwrap());
    }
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
    label_ipc("sector")
}

fn label_ipc(field: &str) -> Vec<u8> {
    let batch = RecordBatch::try_from_iter([
        (
            "symbol",
            Arc::new(StringArray::from(vec!["US:A"])) as arrow_array::ArrayRef,
        ),
        ("ts", Arc::new(Date32Array::from(vec![19_724]))),
        (field, Arc::new(StringArray::from(vec!["Tech"]))),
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
    let mut vendor = a.data.source_entry("demo").unwrap();
    vendor.name = "Vendor".into();
    #[cfg(unix)]
    let sweep_reader = {
        let fixture = ProbeFixture::new(ws_a, "sweep_reader", "active");
        fs::copy(ws_a.join("data/bars/prices.csv"), fixture.dir.join("prices.csv")).unwrap();
        fixture
    };
    a.data.update_registry(|registry| {
        registry.sources.insert("vendor".into(), vendor.clone());
        #[cfg(unix)]
        registry.sources.insert("sweep_reader".into(), sweep_reader.entry());
        registry.universes.insert("vendor_members".into(), qb_data::UniverseEntry {
            name: None, market: "US".into(), kind: qb_data::UniverseKind::All,
            symbols: Vec::new(), source: Some("vendor".into()), membership: None,
        });
        Ok(())
    }).unwrap();
    let mut vendor_run = run_payload("vendor", "pool");
    let (_, saved_run) = json_request(router, Method::POST, "/api/v1/runs", vendor_run.clone(), StatusCode::CREATED).await;
    assert_panel_price(&a.data, "vendor", "pool");
    assert_panel_price(&a.data, "demo", "vendor_members");
    assert_panel_price(&a.data, "demo", "vendor_members");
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
    assert_eq!(fs::read(global_path).unwrap(), global_before);

    for workspace in [ws_a, ws_b] {
        let path = workspace.join("registry.toml");
        let mut local = fs::read_to_string(&path).unwrap();
        local.push_str(&source_section("categories", "./data/categories"));
        fs::write(path, local).unwrap();
    }
    // A different workspace can add a global definition with no conflict in that workspace.
    let b = EngineState::load(ws_b).unwrap();
    let mut outside = b.data.global_registry();
    outside.sources.insert("independent".into(), vendor);
    outside.sources.get_mut("vendor").unwrap().path = ws_a.join("data/categories").display().to_string();
    outside.save(global_path).unwrap();
    let global_conflicting = format!(
        "# Preserve the operator's annotated registry.\n\n{}",
        fs::read_to_string(global_path).unwrap().replace("[sources.independent]", "# Another source\n[sources.independent]"),
    ).into_bytes();
    let original_sha = qb_schema::sha256_hex(&global_conflicting);
    fs::write(global_path, &global_conflicting).unwrap();
    let local_conflicting = fs::read(ws_a.join("registry.toml")).unwrap();
    json_request(
        router,
        Method::POST,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    let cold = DataManager::open_for_workspace(global_path, ws_a, ws_a.join(".quant-bench/datasets")).unwrap();
    let detail = conflict_detail(router, "vendor", "全局注册表").await;
    assert_eq!(cold.source_info("vendor", false).unwrap().status_detail.as_deref(), Some(detail.as_str()));
    let local_detail = conflict_detail(router, "categories", "工作区本地 registry.toml").await;
    assert_eq!(cold.source_info("categories", false).unwrap().status_detail.as_deref(), Some(local_detail.as_str()));
    assert_panel_price(&a.data, "demo", "pool");
    assert_eq!(fs::read(global_path).unwrap(), global_conflicting);
    assert_eq!(fs::read(ws_a.join("registry.toml")).unwrap(), local_conflicting);

    let (_, workspace_info) = json_request(router, Method::GET, "/api/v1/workspace", Value::Null, StatusCode::OK).await;
    assert_eq!(source_by_id(&workspace_info["sources"], "vendor")["status_detail"], detail);
    let saved_id = saved_run["run_id"].as_str().unwrap();
    for (path, body) in [
        ("/api/v1/runs", vendor_run.clone()),
        ("/api/v1/runs/preview", vendor_run.clone()),
        ("/api/v1/factors/score/evaluate", json!({"source_id":"vendor","universe_id":"pool"})),
        ("/api/v1/factors/correlation", json!({"source_id":"vendor","universe_id":"pool","factor_ids":["score"]})),
        ("/api/v1/panel", json!({"source_id":"vendor","universe_id":"pool"})),
        ("/api/v1/panel", json!({"source_id":"demo","universe_id":"vendor_members","start":"2024-01-02","end":"2024-01-12"})),
        ("/api/v1/bars", json!({"source_id":"vendor","symbols":["US:A"],"start":"2024-01-02","end":"2024-01-12"})),
        (&format!("/api/v1/runs/{saved_id}/replay"), json!({})),
    ] {
        let (_, error) = json_request(router, Method::POST, path, body, StatusCode::CONFLICT).await;
        assert_eq!(error["error"], detail, "{path}: {error}");
    }
    for path in ["/api/v1/chart/US:A?source=vendor", "/api/v1/sources/vendor/instruments",
        &format!("/api/v1/chart/US:A?run_id={saved_id}")] {
        let (_, error) = json_request(router, Method::GET, path, Value::Null, StatusCode::CONFLICT).await;
        assert_eq!(error["error"], detail, "{path}: {error}");
    }
    json_request(router, Method::POST, "/api/v1/hypotheses",
        json!({"id":"vendor_oos","title":"Disabled vendor","statement":"Disabled source does not spend an OOS grant","family":"test"}),
        StatusCode::CREATED).await;
    json_request(router, Method::POST, "/api/v1/hypotheses/vendor_oos/oos-grants",
        json!({"delta":1,"reason":"Test grant"}), StatusCode::CREATED).await;
    vendor_run["hypothesis_id"] = json!("vendor_oos");
    #[cfg(unix)]
    let starts_before_sweep = sweep_reader.pids("starts");
    let dependent_source = if cfg!(unix) { "sweep_reader" } else { "demo" };
    assert_sweeps_reject_disabled_source(router, a, &vendor_run, dependent_source, &detail).await;
    #[cfg(unix)]
    {
        assert_eq!(sweep_reader.pids("starts"), starts_before_sweep);
        assert!(!sweep_reader.dir.join("market-reads").exists());
    }
    vendor_run["window"]["out_of_sample"] = json!(["2024-01-15", "2024-01-31"]);
    let (_, error) = request_from(router, Method::POST, "/api/v1/runs/preview", "application/json",
        vendor_run.to_string().into_bytes(), StatusCode::CONFLICT, Some("agent")).await;
    assert_eq!(error["error"], detail);
    let (_, hypothesis) = json_request(router, Method::GET, "/api/v1/hypotheses/vendor_oos", Value::Null, StatusCode::OK).await;
    assert_eq!(hypothesis["hypothesis"]["oos_used"], 0);

    let (_, error) = request(router, Method::POST, endpoint, media, data.clone(), StatusCode::BAD_REQUEST).await;
    assert!(error["error"].as_str().unwrap().contains("dataset field 'sector' is already declared by source 'categories'"));
    assert_eq!(fs::read(global_path).unwrap(), global_conflicting);
    json_request(router, Method::POST, "/api/v1/sources",
        source_json("vendor", &ws_a.join("missing")), StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(conflict_detail(router, "vendor", "全局注册表").await, detail);
    assert_eq!(fs::read(global_path).unwrap(), global_conflicting);
    let empty = ws_a.join("data/empty");
    fs::create_dir(&empty).unwrap();
    let output = cli(ws_a, &[
        "source", "register", "vendor", "--name", "invalid", "--market", "US",
        "--timezone", "America/New_York", "--currency", "USD", "--adjustment", "raw",
        "--path", empty.to_str().unwrap(), "--adapter", "standard", "--primary",
    ], false);
    assert!(String::from_utf8_lossy(&output.stderr).contains("sample check failed"));
    assert_eq!(fs::read(global_path).unwrap(), global_conflicting);
    assert_eq!(qb_schema::sha256_hex(&fs::read(global_path).unwrap()), original_sha);
    println!("HTTP 422 and CLI --primary preserved annotated registry SHA-256 {original_sha}");

    let mut force_conflict = source_json("vendor", &ws_a.join("data/categories"));
    force_conflict["force"] = json!(true);
    json_request(router, Method::POST, "/api/v1/sources", force_conflict, StatusCode::BAD_REQUEST).await;
    assert_eq!(fs::read(global_path).unwrap(), global_conflicting);
    let mut force_failure = source_json("forced_http", &empty);
    force_failure["force"] = json!(true);
    let (_, report) = json_request(router, Method::POST, "/api/v1/sources", force_failure, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(report["ok"], false);
    assert!(Registry::load(global_path).unwrap().sources.contains_key("forced_http"));

    fs::write(ws_a.join(".quant-bench/daemon.json"), br#"{"port":0}"#).unwrap();
    let output = cli(ws_a, &[
        "source", "register", "forced_cli", "--name", "invalid", "--market", "US",
        "--timezone", "America/New_York", "--currency", "USD", "--adjustment", "raw",
        "--path", empty.to_str().unwrap(), "--adapter", "standard", "--primary", "--force",
    ], true);
    assert!(String::from_utf8_lossy(&output.stdout).contains("RESULT: FAIL"));
    let forced = Registry::load(global_path).unwrap();
    assert!(forced.sources.contains_key("forced_cli") && forced.sources.contains_key("independent"));
    assert_eq!(forced.markets["US"].primary_source.as_deref(), Some("forced_cli"));

    // The second workspace has no conflicting Dataset yet, so the local source can load.
    b.data.reload().unwrap();
    assert!(b.data.source_info("vendor", false).unwrap().status.is_active());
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

async fn assert_sweeps_reject_disabled_source(
    router: &Router, state: &EngineState, base: &Value, dependent_source: &str, detail: &str,
) {
    let cache_dir = state.data.read_cache_stats().path;
    let cache_entries = || {
        let mut entries: Vec<_> = fs::read_dir(&cache_dir).unwrap().map(|entry| {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            (entry.path(), metadata.len(), metadata.modified().unwrap())
        }).collect();
        entries.sort_unstable();
        entries
    };
    let stale = SystemTime::UNIX_EPOCH + Duration::from_secs(120);
    for (path, _, _) in cache_entries() {
        fs::File::options().write(true).open(path).unwrap().set_modified(stale).unwrap();
    }
    let cache_before = cache_entries();
    assert!(!cache_before.is_empty(), "the fixture must have a primed disk cache");
    let run_ids = || state.store.list_runs().unwrap().into_iter().map(|run| run.run_id).collect::<Vec<_>>();
    let runs_before = run_ids();
    assert!(state.store.list_sweeps().unwrap().is_empty());
    for (source, universe) in [("vendor", "pool"), (dependent_source, "vendor_members")] {
        let mut strategy = base.clone();
        strategy["source_id"] = json!(source);
        strategy["universe_id"] = json!(universe);
        let sweep = json!({
            "base": strategy,
            "kind": {"type":"grid", "axes":[{"pointer":"/portfolio/selection/n","values":[1,2]}]},
        });
        let (_, error) = request_from(
            router, Method::POST, "/api/v1/sweeps", "application/json",
            sweep.to_string().into_bytes(), StatusCode::CONFLICT, Some("agent"),
        ).await;
        assert_eq!(error, json!({"error": detail}));
    }
    assert!(state.store.list_sweeps().unwrap().is_empty());
    assert_eq!(run_ids(), runs_before, "a rejected sweep must not create child runs");
    let (_, hypothesis) = json_request(
        router, Method::GET, "/api/v1/hypotheses/vendor_oos", Value::Null, StatusCode::OK,
    ).await;
    assert_eq!(hypothesis["hypothesis"]["oos_used"], 0);
    assert_eq!(cache_entries(), cache_before, "a rejected sweep must not use or populate the disk read cache");
    println!("Agent Sweep rejected disabled primary and universe sources with exact 409 detail, no sweep, runs, OOS debit or cache access");
}

#[tokio::test]
async fn stability_rejects_disabled_primary_and_alternate_without_creating_a_sweep() {
    let root = env::temp_dir().join(format!("qb-stability-disabled-{}", uuid::Uuid::new_v4()));
    let workspace = workspace(&root, "workspace", 101.0);
    let global = root.join("global.toml");
    let registry = workspace.join("registry.toml");
    let disabled = source_section("disabled", "./data/bars")
        .replace("adapter = 'standard'", "adapter = './disabled-adapter'");
    let local = fs::read_to_string(&registry).unwrap() + &disabled;
    fs::write(registry, local).unwrap();
    let state = EngineState::load_with_registry(&workspace, &global).unwrap();
    let router = build_router(state.clone());
    json_request(&router, Method::POST, "/api/v1/factors", json!({
        "id":"score", "name":"Score", "source":{"type":"dsl","expression":"close"}
    }), StatusCode::CREATED).await;
    let mut base = run_payload("disabled", "pool");
    for (source, alternatives) in [("disabled", json!([])), ("demo", json!(["disabled"]))] {
        base["source_id"] = json!(source);
        let (_, error) = json_request(&router, Method::POST, "/api/v1/sweeps", json!({
            "base": base, "kind": {"type":"stability", "alternate_sources": alternatives}
        }), StatusCode::CONFLICT).await;
        assert!(error["error"].as_str().unwrap().contains("untrusted"), "{error}");
        assert!(state.store.list_sweeps().unwrap().is_empty());
    }
    drop(router);
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

fn assert_panel_price(data: &DataManager, source: &str, universe: &str) {
    let panel = data.panel(source, &UniverseSel::Registered(universe.into()), Some("2024-01-02"), Some("2024-01-12"), &[]).unwrap();
    assert_eq!(panel.close[0], 101.0);
}

fn source_by_id<'a>(sources: &'a Value, id: &str) -> &'a Value {
    sources.as_array().unwrap().iter().find(|source| source["id"] == id).unwrap()
}

async fn conflict_detail(router: &Router, id: &str, origin: &str) -> String {
    let (_, sources) = json_request(router, Method::GET, "/api/v1/sources?probe=false", Value::Null, StatusCode::OK).await;
    let source = source_by_id(&sources, id);
    assert_eq!(source["status"], "conflict");
    assert_eq!(source["conflicting_fields"], json!(["sector"]));
    let detail = source["status_detail"].as_str().unwrap();
    for expected in [origin, "sector", "Dataset sectors", "请重命名或移除该源，或在本工作区移除对应 Dataset"] {
        assert!(detail.contains(expected), "{detail}");
    }
    detail.into()
}

fn run_payload(source_id: &str, universe_id: &str) -> Value {
    json!({
        "strategy":{
            "id":"local_registry", "name":"Local registry",
            "signals":[{"factor_id":"score","weight":1.0}],
            "portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},"weighting":"equal","rebalance":"daily"},
        },
        "source_id":source_id, "universe_id":universe_id, "window":{"in_sample":["2024-01-02","2024-01-12"]},
    })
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
    let (_, run) = json_request(router, Method::POST, "/api/v1/runs", run_payload("demo", "pool"), StatusCode::CREATED).await;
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
    #[cfg(unix)]
    {
        check_probe_health(root).await;
        check_registry_races(root);
        check_registration_overlap(root).await;
    }
}

#[cfg(unix)]
struct ProbeFixture {
    dir: PathBuf,
    executable: PathBuf,
}

#[cfg(unix)]
impl ProbeFixture {
    fn new(root: &Path, id: &str, mode: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = root.join(id);
        fs::create_dir(&dir).unwrap();
        let executable = root.join("probe-adapter");
        if !executable.exists() {
            fs::write(&executable, r#"#!/bin/sh
[ "$1" = "fixture-ready" ] && exit 0
dir="$3"
printf '%s\n' "$$" >> "$dir/starts"
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*)
            printf '%s\n' "$$" >> "$dir/describes"
            fields=''
            case "$(cat "$dir/mode")" in
                error) printf '%s\n' '{"ok":false,"error":"fixture unavailable"}'; continue ;;
                changed_error) printf '%s\n' '{"ok":false,"error":"still unavailable"}'; continue ;;
                hang|orphan_success|orphan_error)
                    ( /bin/sleep 2; printf '%s\n' "$$" > "$dir/late"; printf '%s\n' inherited_stdout ) &
                    printf '%s\n' "$!" >> "$dir/descendants"
                    case "$(cat "$dir/mode")" in
                        hang) wait; continue ;;
                        orphan_error) printf '%s\n' '{"ok":false,"error":"completed probe error"}'; exit 0 ;;
                    esac
                    ;;
                gate|gate_conflict)
                    while [ ! -f "$dir/allow.$$" ]; do /bin/sleep 0.01; done
                    if [ "$(cat "$dir/mode")" = gate_conflict ]; then fields=',"categorical_fields":["sector"]'; fi
                    ;;
                conflict) fields=',"categorical_fields":["sector","region"]' ;;
                conflict_sample_failure) fields=',"categorical_fields":["sector"]' ;;
            esac
            printf '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"America/New_York","currency":"USD","adjustment":"raw","fields":["open","high","low","close","volume"],"natural_order":"by_time"%s}}\n' "$fields"
            if [ "$(cat "$dir/mode")" = orphan_success ]; then exit 0; fi
            ;;
        *'"op":"instruments"'*)
            case "$(cat "$dir/mode")" in
                sample_success|sample_failure|conflict_sample_failure)
                    printf '%s\n' "$$" >> "$dir/samples"
                    while [ ! -f "$dir/allow.$$" ]; do /bin/sleep 0.01; done
                    if [ "$(cat "$dir/mode")" != sample_success ]; then
                        printf '%s\n' '{"ok":false,"error":"fixture sample rejected"}'
                        continue
                    fi
                    ;;
            esac
            printf '%s\n' '{"ok":true,"result":[{"symbol":"US:A","start":"2024-01-02","end":"2024-01-12"}]}'
            ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$dir/market-reads"
            printf '%s\n' "$request" | "$QB_BIN" adapter-standard "$@" || exit $?
            ;;
        *'"op":"membership"'*)
            printf '%s\n' "$$" >> "$dir/memberships"
            printf '%s\n' '{"ok":true,"result":[{"symbol":"US:A","start":"2024-01-02"}]}'
            ;;
    esac
done
"#).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(Command::new(&executable).arg("fixture-ready").status().unwrap().success());
        }
        let fixture = Self { dir, executable };
        fixture.mode(mode);
        fixture
    }

    fn mode(&self, value: &str) {
        fs::write(self.dir.join("mode"), value).unwrap();
    }

    fn pids(&self, operation: &str) -> Vec<String> {
        fs::read_to_string(self.dir.join(operation)).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn wait_for_describe(&self, count: usize) -> String {
        self.wait_for_request("describes", count)
    }

    fn wait_for_request(&self, operation: &str, count: usize) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = self.pids(operation).get(count - 1) { return pid.clone() }
            assert!(Instant::now() < deadline, "request {count} did not start for {}", self.dir.display());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn release(&self, pid: &str) {
        fs::write(self.dir.join(format!("allow.{pid}")), []).unwrap();
    }

    fn entry(&self) -> qb_data::SourceEntry {
        let mut json = source_json("fixture", &self.dir);
        json["adapter"] = json!(self.executable);
        serde_json::from_value(json).unwrap()
    }
}

#[cfg(unix)]
fn fixture_dataset(workspace: &Path, global: &Path) {
    let writer = DataManager::open(&global.with_extension("blank.toml")).unwrap()
        .with_datasets_dir(workspace.join(".quant-bench/datasets")).unwrap();
    qb_data::dataset::register_from_ipc(&writer, "sectors", None, "probe fixture".into(), dataset_ipc().as_slice()).unwrap();
}

#[cfg(unix)]
async fn check_probe_health(root: &Path) {
    let ws = workspace(root, "probe-workspace", 101.0);
    let global = root.join("probe-global.toml");
    let warm = ProbeFixture::new(&ws, "warm", "active");
    let hung_a = ProbeFixture::new(&ws, "hung_a", "hang");
    let hung_b = ProbeFixture::new(&ws, "hung_b", "hang");
    let orphan_success = ProbeFixture::new(&ws, "orphan_success", "orphan_success");
    let orphan_error = ProbeFixture::new(&ws, "orphan_error", "orphan_error");
    let cold = ProbeFixture::new(&ws, "cold", "error");
    let conflicting = ProbeFixture::new(&ws, "conflicting", "error");
    let still_bad = ProbeFixture::new(&ws, "still_bad", "error");
    let fixtures = [("warm", &warm), ("hung_a", &hung_a), ("hung_b", &hung_b),
        ("orphan_success", &orphan_success), ("orphan_error", &orphan_error),
        ("cold", &cold), ("conflicting", &conflicting), ("still_bad", &still_bad)];
    let registry = Registry {
        sources: fixtures.iter().map(|(id, fixture)| (id.to_string(), fixture.entry())).collect(),
        ..Registry::default()
    };
    registry.save(&global).unwrap();
    let dormant = EngineState::load_with_registry(&ws, &global).unwrap();
    dormant.data.reload().unwrap();
    for (_, fixture) in fixtures { assert!(fixture.pids("starts").is_empty()); }
    drop(dormant);

    fixture_dataset(&ws, &global);
    let start = Instant::now();
    let state = EngineState::load_with_registry(&ws, &global).unwrap();
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(890) && elapsed < Duration::from_millis(1600), "{elapsed:?}");
    for (id, hung) in [("hung_a", &hung_a), ("hung_b", &hung_b)] {
        let health = state.data.source_info(id, false).unwrap();
        assert_eq!(health.status, qb_schema::SourceStatus::Unavailable);
        assert!(health.status_detail.unwrap().contains("describe 超过 0.9 秒未响应"));
        assert_eq!(hung.pids("descendants").len(), 1);
    }
    assert!(state.data.source_info("orphan_success", false).unwrap().status.is_active());
    assert!(state.data.source_info("orphan_error", false).unwrap().status_detail.unwrap().contains("completed probe error"));
    for fixture in [&hung_a, &hung_b, &orphan_success, &orphan_error] {
        let pids = fixture.pids("starts");
        assert_eq!(pids.len(), 1);
        let status = Command::new("/bin/ps").args(["-p", &pids[0], "-o", "pid="]).stdout(Stdio::null()).status().unwrap();
        assert!(!status.success(), "probe leader {} was not reaped", pids[0]);
        assert_eq!(fixture.pids("descendants").len(), 1);
    }
    println!("zero adapter starts without Dataset; timed-out adapters reaped after parallel startup {elapsed:?}");

    let router = build_router(state.clone());
    let (_, sources) = json_request(&router, Method::GET, "/api/v1/sources", Value::Null, StatusCode::OK).await;
    for id in ["hung_a", "hung_b", "cold", "conflicting", "still_bad"] {
        assert_eq!(source_by_id(&sources, id)["status"], "unavailable");
    }
    assert_eq!(cold.pids("describes").len(), 1);
    state.data.membership("warm", "old").unwrap();
    let resident = warm.pids("memberships");
    assert_eq!(resident.len(), 1);
    let media = "application/vnd.apache.arrow.stream";
    let (headers, _) = request(&router, Method::POST, "/api/v1/datasets?id=regions&source=test",
        media, label_ipc("region"), StatusCode::CREATED).await;
    let warnings = headers["x-qb-warning"].to_str().unwrap();
    assert!(warnings.contains("source 'cold' could not be described"));
    assert!(warnings.contains("source 'hung_a' could not be described"));
    assert_eq!(warm.pids("describes").len(), 1);
    state.data.membership("warm", "new").unwrap();
    assert_eq!(warm.pids("memberships"), [resident[0].clone(), resident[0].clone()]);

    let labels = ws.join("desk.arrow");
    fs::write(&labels, label_ipc("desk")).unwrap();
    let output = isolated_cli(&qb_binary(), &ws, &global)
        .args(["dataset", "register", "--workspace", ".", "--id", "desks", "--file"])
        .arg(&labels).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stderr).contains("warning: source 'cold' could not be described"));
    assert_eq!(serde_json::from_slice::<Value>(&output.stdout).unwrap()["id"], "desks");
    // The subsequent bounded probes above take us past the original descendants' marker deadline.
    assert!(start.elapsed() > Duration::from_secs(2));
    for fixture in [&hung_a, &hung_b, &orphan_success, &orphan_error] {
        assert!(!fixture.dir.join("late").exists(), "{} left a descendant running", fixture.dir.display());
    }
    println!("successful, failed, and timed-out probe groups left no late marker");

    let probe_count = cold.pids("describes").len();
    cold.mode("active");
    std::thread::scope(|scope| {
        let uses: Vec<_> = (0..4).map(|_| scope.spawn(|| state.data.describe("cold").unwrap())).collect();
        for used in uses { used.join().unwrap(); }
    });
    assert_eq!(cold.pids("describes").len(), probe_count + 1);
    assert!(state.data.source_info("cold", false).unwrap().status.is_active());

    let conflict_count = conflicting.pids("describes").len();
    conflicting.mode("conflict");
    let (_, error) = json_request(&router, Method::GET, "/api/v1/sources/conflicting/instruments",
        Value::Null, StatusCode::CONFLICT).await;
    let info = state.data.source_info("conflicting", false).unwrap();
    assert_eq!(info.status, qb_schema::SourceStatus::Conflict);
    assert_eq!(info.conflicting_fields, ["region", "sector"]);
    let detail = info.status_detail.unwrap();
    assert!(detail.contains("region（Dataset regions）") && detail.contains("sector（Dataset sectors）"));
    assert_eq!(error["error"], detail);
    assert_eq!(conflicting.pids("describes").len(), conflict_count + 1);

    let bad_count = still_bad.pids("describes").len();
    still_bad.mode("changed_error");
    for _ in 0..2 {
        let (_, error) = json_request(&router, Method::GET, "/api/v1/sources/still_bad/instruments",
            Value::Null, StatusCode::CONFLICT).await;
        let info = state.data.source_info("still_bad", true).unwrap();
        assert_eq!(error["error"], info.status_detail.unwrap());
        assert!(error["error"].as_str().unwrap().contains("still unavailable"));
    }
    assert_eq!(still_bad.pids("describes").len(), bad_count + 1);
    still_bad.mode("active");
    hung_a.mode("active");
    hung_b.mode("active");
    state.data.reload().unwrap();
    assert!(state.data.source_info("still_bad", false).unwrap().status.is_active());
    assert!(state.data.source_info("hung_a", false).unwrap().status.is_active());
    println!("listing and Dataset registration preserve the first-use retry; parallel uses share one describe");
}

#[cfg(unix)]
fn check_registry_races(root: &Path) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let ws = workspace(root, "race-workspace", 101.0);
    let global = root.join("race-global.toml");
    let gate = ProbeFixture::new(&ws, "gate", "active");
    let late = ProbeFixture::new(&ws, "late", "gate");
    let registry = Registry { sources: [("gate".into(), gate.entry())].into(), ..Registry::default() };
    registry.save(&global).unwrap();
    fixture_dataset(&ws, &global);
    let data = DataManager::open_for_workspace(&global, &ws, ws.join(".quant-bench/datasets")).unwrap();
    let write_market = |value: &str| data.update_registry(|next| {
        next.markets.entry("US".into()).or_default().default_benchmark = Some(value.into());
        Ok(())
    }).unwrap();

    gate.mode("gate");
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| data.reload());
        let first = gate.wait_for_describe(2);
        write_market("US:QQQ");
        gate.release(&first);
        gate.release(&gate.wait_for_describe(3));
        worker.join().unwrap().unwrap();
    });
    assert_eq!(data.global_registry().markets["US"].default_benchmark.as_deref(), Some("US:QQQ"));
    assert_eq!(Registry::load(&global).unwrap().markets["US"].default_benchmark.as_deref(), Some("US:QQQ"));

    let local_path = ws.join("registry.toml");
    let local_after = fs::read_to_string(&local_path).unwrap() + &source_section("candidate", "./data/bars");
    fs::write(&local_path, local_after).unwrap();
    gate.mode("gate_conflict");
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| data.reload());
        for (count, benchmark) in [(4, "US:ONE"), (5, "US:TWO"), (6, "US:THREE")] {
            let pid = gate.wait_for_describe(count);
            write_market(benchmark);
            gate.release(&pid);
        }
        assert!(worker.join().unwrap().unwrap_err().to_string().contains("all 3 reload attempts"));
    });
    assert!(data.source_entry("candidate").is_err());
    assert!(data.source_info("gate", false).unwrap().status.is_active());
    assert_eq!(data.global_registry().markets["US"].default_benchmark.as_deref(), Some("US:THREE"));

    let called = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| data.update_registry(|next| {
            called.fetch_add(1, Ordering::Relaxed);
            next.sources.insert("late".into(), late.entry());
            Ok(())
        }));
        let first = late.wait_for_describe(1);
        write_market("US:FOUR");
        late.release(&first);
        late.release(&late.wait_for_describe(2));
        worker.join().unwrap().unwrap();
    });
    let persisted = Registry::load(&global).unwrap();
    assert_eq!(called.load(Ordering::Relaxed), 1);
    assert!(persisted.sources.contains_key("late"));
    assert_eq!(persisted.markets["US"].default_benchmark.as_deref(), Some("US:FOUR"));
    println!("reload retries preserved concurrent writes and discarded all three stale drafts; update closure ran once");
}

#[cfg(unix)]
async fn check_registration_overlap(root: &Path) {
    let ws = workspace(root, "registration-workspace", 101.0);
    let global = root.join("registration-global.toml");
    let fixture = ProbeFixture::new(&ws, "registration", "conflict_sample_failure");
    fs::copy(ws.join("data/bars/prices.csv"), fixture.dir.join("prices.csv")).unwrap();
    fixture_dataset(&ws, &global);
    let sha = qb_schema::sha256_hex(&fs::read(ws.join("registry.toml")).unwrap());
    qb_data::trust::trust_workspace(&ws, &global, Some(&sha)).unwrap();
    let state = EngineState::load_with_registry(&ws, &global).unwrap();
    let router = build_router(state.clone());
    let old = state.data.source_entry("demo").unwrap();
    state.data.update_registry(|next| {
        next.sources.insert("vendor".into(), old.clone());
        Ok(())
    }).unwrap();
    let mut body = source_json("vendor", &fixture.dir);
    body["adapter"] = json!(fixture.executable);
    let before_conflict = fs::read(&global).unwrap();
    let (_, error) = json_request(&router, Method::POST, "/api/v1/sources", body, StatusCode::BAD_REQUEST).await;
    assert!(error["error"].as_str().unwrap().contains("dataset field 'sector'"));
    assert!(fixture.pids("samples").is_empty());
    assert_eq!(fs::read(&global).unwrap(), before_conflict);

    let competing = DataManager::open(&global).unwrap();
    for (count, mode, edit, skip, expected) in [
        (1, "sample_failure", "unrelated", false, StatusCode::UNPROCESSABLE_ENTITY),
        (2, "sample_failure", "vendor", true, StatusCode::UNPROCESSABLE_ENTITY),
        (3, "sample_success", "unrelated", false, StatusCode::CREATED),
        (4, "sample_success", "vendor", true, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        fixture.mode(mode);
        let before = fs::read(&global).unwrap();
        let previous_vendor = Registry::load(&global).unwrap().sources["vendor"].name.clone();
        let router = router.clone();
        let mut body = source_json("vendor", &fixture.dir);
        body["adapter"] = json!(fixture.executable);
        let registered_name = format!("candidate {count}");
        body["name"] = json!(registered_name);
        let request = tokio::spawn(async move {
            json_request(&router, Method::POST, "/api/v1/sources", body, expected).await
        });
        let pid = fixture.wait_for_request("samples", count);
        assert_eq!(fs::read(&global).unwrap(), before, "candidate appeared before sampling completed");
        let editor = if count % 2 == 0 { &competing } else { &state.data };
        let concurrent_name = format!("edit {count}");
        editor.update_registry(|next| {
            next.sources.insert(edit.into(), qb_data::SourceEntry { name: concurrent_name.clone(), ..old.clone() });
            Ok(())
        }).unwrap();
        let concurrent_bytes = fs::read(&global).unwrap();
        fixture.release(&pid);
        let (_, report) = request.await.unwrap();
        let errors = report["errors"].to_string();
        assert_eq!(errors.contains("fixture sample rejected"), mode == "sample_failure", "{report}");
        assert_eq!(errors.contains("登记跳过：同 ID 已被并发修改"), skip, "{report}");
        let persisted = Registry::load(&global).unwrap();
        assert_eq!(persisted.sources["unrelated"].name, if count < 3 { "edit 1" } else { "edit 3" });
        let winner = if skip { &concurrent_name } else if expected == StatusCode::CREATED { &registered_name } else { &previous_vendor };
        assert_eq!(&persisted.sources["vendor"].name, winner);
        if expected != StatusCode::CREATED {
            assert_eq!(fs::read(&global).unwrap(), concurrent_bytes);
        }
    }
    println!("samples used private candidates; same-ID edits skipped publication and unrelated edits survived successful publication");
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
