#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use qb_schema::sha256_hex;
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    env, fs,
    future::poll_fn,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

const ROOT_VAR: &str = "QB_M91C_SERVER_FIXTURE";

fn qb_binary() -> PathBuf {
    env::var_os("QB_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("qb")
        })
        .canonicalize()
        .expect("build qb-cli or set QB_BIN for the workspace trust test")
}

#[test]
fn workspace_execution_boundary() {
    if let Some(root) = env::var_os(ROOT_VAR) {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(exercise(Path::new(&root)));
        return;
    }
    let root = env::temp_dir().join(format!("qb-trust-server-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let tmp = root.join("tmp");
    fs::create_dir(&tmp).unwrap();
    let result = Command::new(env::current_exe().unwrap())
        .args(["--exact", "workspace_execution_boundary", "--nocapture"])
        .env(ROOT_VAR, &root)
        .env("QB_BIN", qb_binary())
        .env("QB_TRUSTED_WORKSPACES", root.join("trust.json"))
        .env("QB_REGISTRY", root.join("global.toml"))
        .env("QB_READ_CACHE_DIR", root.join("reads"))
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("TMPDIR", tmp)
        .env_remove("QB_PYTHON")
        .status()
        .unwrap();
    assert!(result.success(), "{result}");
    if env::var_os("QB_M91C_KEEP_EVIDENCE").is_none() {
        fs::remove_dir_all(root).unwrap();
    }
}

fn source(id: &str, adapter: &Path, data: &Path) -> String {
    format!(
        r#"
[sources.{id}]
name = "{id}"
market = "US"
frequency = "1d"
timezone = "UTC"
currency = "USD"
adjustment = "raw"
path = "{}"
adapter = "{}"
layout = "long"
"#,
        data.display(),
        adapter.display()
    )
}

fn adapter(executable: &Path, marker: &Path) {
    fs::write(
        executable,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" >> '{}'\nexec \"$QB_BIN\" adapter-standard \"$@\"\n",
            marker.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
}

async fn request(
    router: &Router,
    method: Method,
    uri: &str,
    media: &str,
    body: Vec<u8>,
    status: StatusCode,
) -> Vec<u8> {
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
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", media)
        .body(Body::from(body))
        .unwrap();
    let response = send(router.clone().into_service(), req).await;
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(actual, status, "{uri}: {}", String::from_utf8_lossy(&bytes));
    bytes.to_vec()
}

async fn get(router: &Router, uri: &str, status: StatusCode) -> Value {
    let body = request(
        router,
        Method::GET,
        uri,
        "application/json",
        Vec::new(),
        status,
    )
    .await;
    serde_json::from_slice(&body).unwrap()
}

async fn post(router: &Router, uri: &str, body: Value, status: StatusCode) -> Value {
    let result = request(
        router,
        Method::POST,
        uri,
        "application/json",
        serde_json::to_vec(&body).unwrap(),
        status,
    )
    .await;
    serde_json::from_slice(&result).unwrap()
}

async fn blocked(router: &Router, path: &str, body: Value, marker: &Path) {
    let error = post(router, path, body, StatusCode::CONFLICT).await;
    let message = error["error"].as_str().unwrap();
    assert!(
        message.contains("untrusted") && message.contains("qb workspace trust"),
        "{error}"
    );
    assert!(!marker.exists(), "{path} started an adapter");
    println!("{path} returned 409 and the marker is absent");
}

fn dataset() -> Vec<u8> {
    let batch = RecordBatch::try_from_iter([
        (
            "symbol",
            Arc::new(StringArray::from(vec!["US:A"])) as ArrayRef,
        ),
        ("ts", Arc::new(Date32Array::from(vec![19_724]))),
        ("industry", Arc::new(StringArray::from(vec!["Energy"]))),
    ])
    .unwrap();
    let mut output = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
    output.write(&batch).unwrap();
    output.into_inner().unwrap()
}

fn backtest(source: &str, universe: &str) -> Value {
    json!({
        "strategy": {
            "id":"trust_fixture","name":"Trust fixture","spec_version":2,
            "execution_overrides":{"accounting":"weights"},
            "signals":[{"factor_id":"score","weight":1.0}],
            "portfolio":{"select":{"type":"rank","long":{"type":"top_n","n":1}},
                         "sizing":{"type":"equal"},
                         "rebalance_config":{"schedule":{"type":"every_n_bars","n":1}}}
        },
        "source_id":source,"universe_id":universe,"window":{"in_sample":["2024-01-02","2024-01-12"]},
        "cost_sensitivity_bps":[]
    })
}

async fn run(router: &Router, source: &str, universe: &str) -> String {
    let report = post(
        router,
        "/api/v1/runs",
        backtest(source, universe),
        StatusCode::CREATED,
    )
    .await;
    format!("/api/v1/runs/{}/replay", report["run_id"].as_str().unwrap())
}

async fn exercise(root: &Path) {
    let workspace = root.join("workspace");
    let data = workspace.join("prices");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        workspace.join("quant-bench.toml"),
        "[workspace]\nname = 'Trust E2E'\ndefault_universe = 'pool'\n",
    )
    .unwrap();
    let mut csv = String::from("symbol,ts,open,high,low,close,volume\n");
    for (i, day) in [2, 3, 4, 5, 8, 9, 10, 11, 12].into_iter().enumerate() {
        for (symbol, base) in [("US:A", 100), ("US:B", 120), ("US:SPY", 200)] {
            let close = base + i;
            csv.push_str(&format!(
                "{symbol},2024-01-{day:02},{close},{close},{close},{close},1000\n"
            ));
        }
    }
    fs::write(data.join("bars.csv"), csv).unwrap();
    let local_marker = root.join("local.started");
    let global_marker = root.join("global.started");
    let local_adapter = workspace.join("local-adapter");
    let global_adapter = root.join("global-adapter");
    adapter(&local_adapter, &local_marker);
    adapter(&global_adapter, &global_marker);
    let global = root.join("global.toml");
    let initial_global = format!(
        "# global operator comment\n{}{}",
        source("shadowed", Path::new("standard"), &data),
        source("existing", &global_adapter, &data)
    );
    fs::write(&global, &initial_global).unwrap();
    let registry = workspace.join("registry.toml");
    let standard = format!(
        "{}\n[universes.pool]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B']\n",
        source(
            "local_standard",
            Path::new("standard"),
            Path::new("./prices")
        )
    );
    let full = format!(
        "{}{}api_key = 'fixture-credential'\n{}\n[universes.external_members]\nmarket = 'US'\ntype = 'all'\nsource = 'shadowed'\n",
        source(
            "shadowed",
            Path::new("./local-adapter"),
            Path::new("./prices")
        ),
        source(
            "private",
            Path::new("./local-adapter"),
            Path::new("./prices")
        ),
        standard
    );
    fs::write(&registry, &full).unwrap();
    let state = EngineState::load_with_registry(&workspace, &global).unwrap();
    let router = build_router(state.clone());
    let info = get(&router, "/api/v1/workspace", StatusCode::OK).await;
    assert_eq!(info["trust"]["reason"], "never_trusted");
    assert_eq!(
        info["trust"]["registry_sha256"],
        sha256_hex(full.as_bytes())
    );
    let shadow = info["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["id"] == "shadowed")
        .unwrap();
    assert_eq!(shadow["status"], "unavailable");
    assert!(
        shadow["status_detail"]
            .as_str()
            .unwrap()
            .contains("本地 registry.toml 覆盖了全局同名源")
    );
    assert!(
        !local_marker.exists() && !global_marker.exists(),
        "opening without Dataset must not start a process"
    );
    for path in [
        "/api/v1/workspace/trust",
        "/api/v1/workspace/untrust",
        "/api/v1/trust",
        "/api/v1/untrust",
    ] {
        request(
            &router,
            Method::POST,
            path,
            "application/json",
            b"{}".to_vec(),
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    post(
        &router,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(!local_marker.exists() && !global_marker.exists());
    get(&router, "/api/v1/sources?probe=true", StatusCode::OK).await;
    assert!(
        global_marker.is_file(),
        "global custom adapter remains active"
    );
    assert!(!local_marker.exists());
    request(
        &router,
        Method::POST,
        "/api/v1/datasets?id=industry&source=test",
        "application/vnd.apache.arrow.stream",
        dataset(),
        StatusCode::CREATED,
    )
    .await;
    assert!(
        !local_marker.exists(),
        "Dataset registration must skip disabled adapters"
    );
    let cold = qb_data::DataManager::open_for_workspace(
        &global,
        &workspace,
        workspace.join(".quant-bench/datasets"),
    )
    .unwrap();
    assert!(!cold.is_workspace_trusted());
    assert!(
        !local_marker.exists(),
        "startup with Dataset must skip disabled adapters"
    );
    drop(cold);
    post(
        &router,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(
        !local_marker.exists(),
        "reload with Dataset must skip disabled adapters"
    );
    blocked(
        &router,
        "/api/v1/sources/shadowed/validate",
        json!({}),
        &local_marker,
    )
    .await;
    for force in [false, true] {
        for id in ["new_custom", "existing"] {
            blocked(&router, "/api/v1/sources", json!({
                "id":id, "name":"New source", "market":"US", "frequency":"1d", "timezone":"UTC",
                "currency":"USD", "adjustment":"raw", "adapter":local_adapter, "path":data, "force":force
            }), &local_marker).await;
            assert_eq!(fs::read(&global).unwrap(), initial_global.as_bytes());
        }
    }
    let mut unchanged =
        serde_json::to_value(&state.data.global_registry().sources["existing"]).unwrap();
    unchanged["id"] = json!("existing");
    post(&router, "/api/v1/sources", unchanged, StatusCode::CREATED).await;
    assert_eq!(fs::read(&global).unwrap(), initial_global.as_bytes());
    post(
        &router,
        "/api/v1/factors",
        json!({
            "id":"score","name":"Score","source":{"type":"dsl","expression":"close"}
        }),
        StatusCode::CREATED,
    )
    .await;
    blocked(
        &router,
        "/api/v1/runs",
        backtest("shadowed", "pool"),
        &local_marker,
    )
    .await;
    blocked(
        &router,
        "/api/v1/runs",
        backtest("local_standard", "external_members"),
        &local_marker,
    )
    .await;
    blocked(
        &router,
        "/api/v1/sweeps",
        json!({
            "kind":{"type":"grid","axes":[{"pointer":"/portfolio/select/long/n","values":[1,2]}]},
            "base":backtest("shadowed", "pool")
        }),
        &local_marker,
    )
    .await;
    assert!(state.store.list_sweeps().unwrap().is_empty());
    let plain = run(&router, "local_standard", "pool").await;
    let existing = run(&router, "existing", "pool").await;
    post(&router, &plain, json!({}), StatusCode::CREATED).await;
    post(&router, &existing, json!({}), StatusCode::CREATED).await;
    assert!(!local_marker.exists());

    let sha = sha256_hex(full.as_bytes());
    qb_data::trust::trust_workspace(&workspace, &global, Some(&sha)).unwrap();
    post(
        &router,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(
        local_marker.is_file(),
        "trusted Dataset health launches the marker adapter"
    );
    let shadowed = run(&router, "shadowed", "pool").await;
    let private = run(&router, "private", "pool").await;
    let auxiliary = run(&router, "local_standard", "external_members").await;
    post(&router, &auxiliary, json!({}), StatusCode::CREATED).await;
    state.data.instruments("shadowed").unwrap();
    let adapter_pids = fs::read_to_string(&local_marker).unwrap();
    fs::remove_file(&local_marker).unwrap();
    assert!(qb_data::trust::untrust_workspace(&workspace).unwrap());
    post(
        &router,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    for pid in adapter_pids.lines() {
        assert!(
            !Command::new("/bin/ps")
                .args(["-p", pid, "-o", "pid="])
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success(),
            "resident adapter {pid} survived revocation"
        );
    }
    blocked(
        &router,
        "/api/v1/runs",
        backtest("shadowed", "pool"),
        &local_marker,
    )
    .await;
    blocked(&router, &shadowed, json!({}), &local_marker).await;
    blocked(&router, &auxiliary, json!({}), &local_marker).await;
    fs::write(&registry, &standard).unwrap();
    post(
        &router,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(state.data.source_entry("private").is_err());
    blocked(&router, &private, json!({}), &local_marker).await;
    post(&router, &plain, json!({}), StatusCode::CREATED).await;
    post(&router, &existing, json!({}), StatusCode::CREATED).await;
    let mut next_global = state.data.global_registry();
    next_global.sources.get_mut("existing").unwrap().name = "same ID, edited entry".into();
    next_global.save(&global).unwrap();
    post(
        &router,
        "/api/v1/registry/reload",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    fs::remove_file(&global_marker).unwrap();
    blocked(&router, &existing, json!({}), &global_marker).await;
    assert!(!local_marker.exists());
    println!(
        "revoked resident PIDs, frozen main and Universe gates, permitted standard and exact global replay verified in {}",
        root.display()
    );
}
