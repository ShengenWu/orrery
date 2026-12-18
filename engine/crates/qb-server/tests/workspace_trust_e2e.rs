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
    time::{Duration, Instant},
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
    isolated_case("workspace_execution_boundary", |root| {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(exercise(root));
    });
}

#[test]
fn inflight_revocation_terminates_owned_process_groups() {
    isolated_case(
        "inflight_revocation_terminates_owned_process_groups",
        |root| {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                exercise_inflight_revocation(&root.join("local"), false).await;
                exercise_inflight_revocation(&root.join("frozen"), true).await;
            });
        },
    );
}

fn isolated_case(name: &str, exercise: impl FnOnce(&Path)) {
    if let Some(root) = env::var_os(ROOT_VAR) {
        exercise(Path::new(&root));
        return;
    }
    let root = env::temp_dir().join(format!("qb-trust-server-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let tmp = root.join("tmp");
    fs::create_dir(&tmp).unwrap();
    let result = Command::new(env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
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

async fn read_panel(router: &Router, source: &str) {
    let body = json!({"source_id":source, "universe_id":"pool", "fields":["close"]});
    let bytes = request(
        router,
        Method::POST,
        "/api/v1/panel",
        "application/json",
        serde_json::to_vec(&body).unwrap(),
        StatusCode::OK,
    )
    .await;
    let mut reader = arrow_ipc::reader::StreamReader::try_new(bytes.as_slice(), None).unwrap();
    assert!(reader.next().unwrap().unwrap().num_rows() > 0);
}

fn write_prices(data: &Path) {
    fs::create_dir_all(data).unwrap();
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
}

fn process_group(pid: u32) -> Option<u32> {
    let output = Command::new("/bin/ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    if !output.status.success() {
        assert!(output.stdout.trim_ascii().is_empty(), "{output:?}");
        return None;
    }
    Some(
        std::str::from_utf8(output.stdout.trim_ascii())
            .unwrap()
            .parse()
            .unwrap(),
    )
}

async fn wait_for<T>(timeout: Duration, reason: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "{reason}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn exercise_inflight_revocation(root: &Path, frozen: bool) {
    let workspace = root.join("workspace");
    let data = workspace.join("prices");
    write_prices(&data);
    fs::write(
        workspace.join("quant-bench.toml"),
        "[workspace]\nname = 'In-flight trust test'\n",
    )
    .unwrap();
    let local_adapter = workspace.join("local-adapter");
    fs::write(
        &local_adapter,
        r#"#!/bin/sh
data=$3
printf '%s\n' "$$" >> "$data/local.starts"
while IFS= read -r request; do
    case "$request" in
        *'"op":"read"'*)
            if [ -f "$data/hold-local" ]; then
                (
                    /bin/sleep 3
                    printf 'finished\n' > "$data/child.delayed"
                ) &
                child=$!
                printf '%s %s\n' "$$" "$child" > "$data/local.pending"
                /bin/sleep 3
                printf 'finished\n' > "$data/leader.delayed"
            fi
            ;;
    esac
    printf '%s\n' "$request" | "$QB_BIN" adapter-standard "$@" || exit $?
done
"#,
    )
    .unwrap();
    fs::set_permissions(&local_adapter, fs::Permissions::from_mode(0o700)).unwrap();

    let global_adapter = root.join("global-adapter");
    fs::write(
        &global_adapter,
        r#"#!/bin/sh
data=$3
printf '%s\n' "$$" >> "$data/global.starts"
while IFS= read -r request; do
    case "$request" in
        *'"op":"read"'*)
            printf '%s\n' "$$" > "$data/global.pending"
            tries=0
            while [ ! -f "$data/release-global" ] && [ "$tries" -lt 750 ]; do
                /bin/sleep 0.02
                tries=$((tries + 1))
            done
            printf 'finished\n' > "$data/global.finished"
            ;;
    esac
    printf '%s\n' "$request" | "$QB_BIN" adapter-standard "$@" || exit $?
done
"#,
    )
    .unwrap();
    fs::set_permissions(&global_adapter, fs::Permissions::from_mode(0o700)).unwrap();
    let registry = workspace.join("registry.toml");
    let credentials = if frozen {
        ""
    } else {
        "api_key = 'fictional-inflight-credential'\n"
    };
    let local = format!(
        "{}{credentials}{}\n[universes.pool]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B']\n",
        source("local", Path::new("./local-adapter"), Path::new("./prices")),
        source("builtin", Path::new("standard"), Path::new("./prices")),
    );
    fs::write(&registry, &local).unwrap();
    let global = root.join("global.toml");
    fs::write(&global, source("global", &global_adapter, &data)).unwrap();
    qb_data::trust::trust_workspace(&workspace, &global, Some(&sha256_hex(local.as_bytes())))
        .unwrap();
    let state = EngineState::load_with_registry(&workspace, &global).unwrap();
    let router = build_router(state.clone());
    post(
        &router,
        "/api/v1/factors",
        json!({
            "id":"score","name":"Score","source":{"type":"dsl","expression":"close"}
        }),
        StatusCode::CREATED,
    )
    .await;

    let (path, body) = if frozen {
        (run(&router, "local", "pool").await, json!({}))
    } else {
        ("/api/v1/runs".to_owned(), backtest("local", "pool"))
    };
    let adapter_starts = |name: &str| {
        fs::read_to_string(data.join(name))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let starts_before = adapter_starts("local.starts");
    fs::write(data.join("hold-local"), "").unwrap();
    let global_request = tokio::spawn({
        let router = router.clone();
        async move { read_panel(&router, "global").await }
    });
    let global_pid = wait_for(
        Duration::from_secs(10),
        "global adapter did not reach the blocking read",
        || {
            fs::read_to_string(data.join("global.pending"))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        },
    )
    .await;
    let local_request = tokio::spawn({
        let router = router.clone();
        async move { post(&router, &path, body, StatusCode::CONFLICT).await }
    });
    let (leader, descendant) = wait_for(
        Duration::from_secs(10),
        "local adapter did not reach the blocking read",
        || {
            let line = fs::read_to_string(data.join("local.pending")).ok()?;
            let mut pids = line.split_whitespace().map(|pid| pid.parse::<u32>().ok());
            Some((pids.next().flatten()?, pids.next().flatten()?))
        },
    )
    .await;
    assert_eq!(process_group(leader), Some(leader));
    assert_eq!(process_group(descendant), Some(leader));
    assert_eq!(process_group(global_pid), process_group(std::process::id()));
    assert_ne!(process_group(global_pid), Some(leader));
    assert!(!local_request.is_finished() && !global_request.is_finished());

    let start = Instant::now();
    assert!(qb_data::trust::untrust_workspace(&workspace).unwrap());
    let reload = tokio::spawn({
        let router = router.clone();
        async move {
            post(
                &router,
                "/api/v1/registry/reload",
                Value::Null,
                StatusCode::OK,
            )
            .await
        }
    });
    let standard_request = tokio::spawn({
        let router = router.clone();
        async move { read_panel(&router, "builtin").await }
    });
    let error = tokio::time::timeout_at((start + Duration::from_secs(1)).into(), local_request)
        .await
        .expect("in-flight request did not return 409 within one second")
        .unwrap();
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(1));
    let message = error["error"].as_str().unwrap();
    assert!(
        message.contains("untrusted") && message.contains("qb workspace trust"),
        "{error}"
    );
    tokio::time::timeout(Duration::from_secs(3), reload)
        .await
        .unwrap()
        .unwrap();
    assert!(!state.data.is_workspace_trusted());
    wait_for(
        Duration::from_secs(2),
        "one of the revoked PIDs still exists",
        || (process_group(leader).is_none() && process_group(descendant).is_none()).then_some(()),
    )
    .await;
    assert!(!global_request.is_finished());
    assert_eq!(process_group(global_pid), process_group(std::process::id()));
    fs::write(data.join("release-global"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(3), global_request)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), standard_request)
        .await
        .unwrap()
        .unwrap();
    assert!(data.join("global.finished").exists());
    assert_eq!(adapter_starts("global.starts"), 1);

    blocked(
        &router,
        "/api/v1/runs",
        backtest("local", "pool"),
        &data.join("leader.delayed"),
    )
    .await;
    tokio::time::sleep_until((start + Duration::from_millis(3200)).into()).await;
    assert!(!data.join("leader.delayed").exists() && !data.join("child.delayed").exists());
    assert_eq!(
        adapter_starts("local.starts"),
        starts_before + 1,
        "revocation restarted the adapter"
    );
    println!(
        "{} blocked read returned 409 in {:.0} ms; PIDs {leader}, {descendant} and both delayed markers absent; global and standard succeeded in {}",
        if frozen {
            "frozen"
        } else {
            "credential-bearing local"
        },
        elapsed.as_secs_f64() * 1000.0,
        root.display()
    );
}

async fn exercise(root: &Path) {
    let workspace = root.join("workspace");
    let data = workspace.join("prices");
    write_prices(&data);
    fs::write(
        workspace.join("quant-bench.toml"),
        "[workspace]\nname = 'Trust E2E'\ndefault_universe = 'pool'\n",
    )
    .unwrap();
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
