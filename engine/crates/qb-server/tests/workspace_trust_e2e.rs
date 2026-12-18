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
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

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

#[test]
fn cli_revocation_interrupts_concurrent_workspace_probes() {
    isolated_case(
        "cli_revocation_interrupts_concurrent_workspace_probes",
        |root| {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                for (name, dataset, reload, candidate_only) in [
                    ("dataset", true, false, false),
                    ("reload", false, true, false),
                    ("dataset-and-reload", true, true, false),
                    ("uninstalled-candidate", false, true, true),
                ] {
                    exercise_concurrent_probes(&root.join(name), dataset, reload, candidate_only)
                        .await;
                }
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
    dataset_with_field("industry")
}

fn dataset_with_field(field: &str) -> Vec<u8> {
    let batch = RecordBatch::try_from_iter([
        (
            "symbol",
            Arc::new(StringArray::from(vec!["US:A"])) as ArrayRef,
        ),
        ("ts", Arc::new(Date32Array::from(vec![19_724]))),
        (field, Arc::new(StringArray::from(vec!["Energy"]))),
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

struct DaemonReply {
    status: u16,
    headers: String,
    body: Vec<u8>,
    finished: Instant,
}

async fn daemon_request(port: u16, path: &str, body: Option<(&str, Vec<u8>)>) -> DaemonReply {
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (method, media, body) = match body {
        Some((media, body)) => ("POST", media, body),
        None => ("GET", "application/json", Vec::new()),
    };
    let headers = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: {media}\r\nContent-Length: {}\r\n\r\n",
        body.len(),
    );
    let mut request = headers.into_bytes();
    request.extend_from_slice(&body);
    socket.write_all(&request).await.unwrap();
    let mut socket = tokio::io::BufReader::new(socket);
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(
            socket.read_line(&mut line).await.unwrap(),
            0,
            "{path}: {headers}"
        );
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line);
    }
    let length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse::<usize>().unwrap());
    let mut body = Vec::new();
    if let Some(length) = length {
        body.resize(length, 0);
        socket.read_exact(&mut body).await.unwrap();
    } else {
        // The successful panel replies are chunked Arrow streams.
        socket.read_to_end(&mut body).await.unwrap();
        assert!(
            body.ends_with(b"0\r\n\r\n"),
            "{path}: incomplete chunked reply"
        );
    }
    let finished = Instant::now();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    DaemonReply {
        status,
        headers,
        body,
        finished,
    }
}

fn request_panel(port: u16, source: &'static str) -> tokio::task::JoinHandle<DaemonReply> {
    tokio::spawn(async move {
        let body =
            json!({"source_id":source, "universe_id":"pool", "fields":["close"]}).to_string();
        daemon_request(
            port,
            "/api/v1/panel",
            Some(("application/json", body.into_bytes())),
        )
        .await
    })
}

fn upload_dataset(port: u16, id: &'static str) -> tokio::task::JoinHandle<DaemonReply> {
    tokio::spawn(async move {
        let path = format!("/api/v1/datasets?id={id}&source=test");
        daemon_request(
            port,
            &path,
            Some((
                "application/vnd.apache.arrow.stream",
                dataset_with_field(id),
            )),
        )
        .await
    })
}

async fn timed_reply(
    request: tokio::task::JoinHandle<DaemonReply>,
    start: Instant,
    limit: Duration,
) -> DaemonReply {
    let reply = tokio::time::timeout_at((start + limit).into(), request)
        .await
        .expect("HTTP request missed the deadline measured from CLI invocation")
        .unwrap();
    assert!(reply.finished.duration_since(start) <= limit);
    reply
}

fn assert_untrusted_reply(reply: &DaemonReply) {
    let body = String::from_utf8_lossy(&reply.body);
    assert_eq!(reply.status, 409, "{body}");
    assert!(
        body.contains("untrusted") && body.contains("qb workspace trust"),
        "{body}"
    );
}

fn concurrent_adapter(executable: &Path) {
    fs::write(
        executable,
        r#"#!/bin/sh
data=$3
printf '%s\n' "$$" >> "$data/starts"
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) operation=describe ;;
        *'"op":"read"'*) operation=read ;;
        *) operation=other ;;
    esac
    if [ -f "$data/hold-$operation" ]; then
        (
            /bin/sleep 3
            printf 'finished\n' > "$data/child.delayed.$$"
        ) &
        child=$!
        printf '%s %s\n' "$$" "$child" >> "$data/pending"
        /bin/sleep 3
        printf 'finished\n' > "$data/leader.delayed.$$"
    fi
    if [ "$operation" = read ] && [ -f "$data/hold-global" ]; then
        printf '%s\n' "$$" > "$data/global.pending"
        tries=0
        while [ ! -f "$data/release-global" ] && [ "$tries" -lt 750 ]; do
            /bin/sleep 0.02
            tries=$((tries + 1))
        done
    fi
    printf '%s\n' "$request" | "$QB_BIN" adapter-standard "$@" || exit $?
done
"#,
    )
    .unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
}

fn pending_groups(dir: &Path) -> Vec<(u32, u32)> {
    fs::read_to_string(dir.join("pending"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (leader, child) = line.split_once(' ')?;
            Some((leader.parse().ok()?, child.parse().ok()?))
        })
        .collect()
}

fn start_count(dir: &Path) -> usize {
    fs::read_to_string(dir.join("starts"))
        .unwrap_or_default()
        .lines()
        .count()
}

fn groups_are_gone(groups: &[(u32, u32)]) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,pgid="])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .all(|line| {
            let mut columns = line
                .split_whitespace()
                .map(|part| part.parse::<u32>().unwrap());
            let pid = columns.next().unwrap();
            let pgid = columns.next().unwrap();
            groups
                .iter()
                .all(|&(leader, child)| pid != leader && pid != child && pgid != leader)
        })
}

async fn exercise_concurrent_probes(
    root: &Path,
    concurrent_dataset: bool,
    concurrent_reload: bool,
    candidate_only: bool,
) {
    let workspace = root.join("workspace");
    let resident = workspace.join("resident-prices");
    let probe = workspace.join("probe-prices");
    let global = root.join("global-prices");
    for dir in [&resident, &probe, &global] {
        write_prices(dir);
    }
    let local_adapter = workspace.join("local-adapter");
    let global_adapter = root.join("global-adapter");
    concurrent_adapter(&local_adapter);
    concurrent_adapter(&global_adapter);
    fs::write(
        workspace.join("quant-bench.toml"),
        "[workspace]\nname = 'Concurrent trust test'\n",
    )
    .unwrap();
    let registry = root.join("global.toml");
    fs::write(&registry, source("global", &global_adapter, &global)).unwrap();
    let local = format!(
        "{}api_key = 'fixture-only'\n{}{}\n[universes.pool]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B']\n",
        source("resident", &local_adapter, &resident),
        source("probe", &local_adapter, &probe),
        source("builtin", Path::new("standard"), &resident),
    );
    fs::write(workspace.join("registry.toml"), &local).unwrap();
    let digest = sha256_hex(local.as_bytes());
    if !candidate_only {
        qb_data::trust::trust_workspace(&workspace, &registry, Some(&digest)).unwrap();
    }
    let mut daemon = tokio::process::Command::new(qb_binary())
        .args(["serve", "--workspace"])
        .arg(&workspace)
        .args(["--port", "0", "--exit-on-stdin-eof"])
        .env("QB_REGISTRY", &registry)
        .env_remove("QB_ADAPTER_PROBE_TIMEOUT_MS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(root.join("daemon.log")).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut ready = String::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        tokio::io::BufReader::new(daemon.stdout.take().unwrap()).read_line(&mut ready),
    )
    .await
    .unwrap()
    .unwrap();
    let listening: Value = serde_json::from_str(&ready).unwrap();
    let port = u16::try_from(listening["port"].as_u64().unwrap()).unwrap();
    // Register metadata after startup so that the next reload probes, while the
    // running manager still has no cached health description for the probe source.
    if concurrent_reload {
        assert_eq!(
            upload_dataset(port, "seed_field").await.unwrap().status,
            201
        );
    }
    fs::write(resident.join("hold-read"), "").unwrap();
    fs::write(probe.join("hold-describe"), "").unwrap();
    fs::write(global.join("hold-global"), "").unwrap();
    let global_request = request_panel(port, "global");
    let global_pid = wait_for(
        Duration::from_secs(10),
        "global request did not start",
        || {
            fs::read_to_string(global.join("global.pending"))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        },
    )
    .await;
    let mut groups = Vec::new();
    let local_request = if candidate_only {
        // Change the disk record without installing layers, then interrupt the first
        // reload after it launches a probe using the candidate's new grant.
        qb_data::trust::trust_workspace(&workspace, &registry, Some(&digest)).unwrap();
        None
    } else {
        let request = request_panel(port, "resident");
        groups = wait_for(
            Duration::from_secs(10),
            "resident request did not reach the read gate",
            || {
                let groups = pending_groups(&resident);
                (!groups.is_empty()).then_some(groups)
            },
        )
        .await;
        Some(request)
    };
    let upload = concurrent_dataset.then(|| upload_dataset(port, "during_field"));
    if concurrent_dataset {
        wait_for(
            Duration::from_secs(2),
            "Dataset probe did not reach its gate",
            || (!pending_groups(&probe).is_empty()).then_some(()),
        )
        .await;
    }
    let reload = concurrent_reload.then(|| {
        tokio::spawn(async move {
            daemon_request(
                port,
                "/api/v1/registry/reload",
                Some(("application/json", Vec::new())),
            )
            .await
        })
    });
    let probes = usize::from(concurrent_dataset) + usize::from(concurrent_reload);
    let probe_groups = wait_for(
        Duration::from_secs(2),
        "reload did not enter its probe while holding reload_lock",
        || {
            let actual = pending_groups(&probe);
            (actual.len() == probes).then_some(actual)
        },
    )
    .await;
    groups.extend(probe_groups);
    assert_eq!(groups.len(), probes + usize::from(!candidate_only));
    if candidate_only {
        let reply = daemon_request(port, "/api/v1/workspace", None).await;
        assert_eq!(reply.status, 200);
        assert_eq!(
            serde_json::from_slice::<Value>(&reply.body).unwrap()["trust"]["trusted"],
            false
        );
    }
    let starts = (start_count(&resident), start_count(&probe));
    assert!(
        local_request
            .as_ref()
            .is_none_or(|request| !request.is_finished())
            && !global_request.is_finished()
    );
    assert!(upload.as_ref().is_none_or(|request| !request.is_finished()));
    assert!(reload.as_ref().is_none_or(|request| !request.is_finished()));
    for &(leader, child) in &groups {
        assert_eq!(process_group(leader), Some(leader));
        assert_eq!(process_group(child), Some(leader));
    }
    let standard_request = request_panel(port, "builtin");
    let start = Instant::now();
    let cli = tokio::process::Command::new(qb_binary())
        .args(["workspace", "untrust", "--workspace"])
        .arg(&workspace)
        .env("QB_REGISTRY", &registry)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let cli = tokio::spawn(async move { (cli.wait_with_output().await.unwrap(), Instant::now()) });
    let signal_limit = Duration::from_millis(500);
    let signal_observed = wait_for(
        signal_limit,
        "adapter group survived the CLI signal deadline",
        || groups_are_gone(&groups).then(Instant::now),
    )
    .await
    .duration_since(start);
    assert!(
        signal_observed <= signal_limit,
        "groups gone after {signal_observed:?}"
    );
    // Try a fresh description via Dataset registration as soon as revocation is observed.
    let after = upload_dataset(port, "after_field");
    let one_second = Duration::from_secs(1);
    let local_elapsed = if let Some(local_request) = local_request {
        let reply = timed_reply(local_request, start, one_second).await;
        assert_untrusted_reply(&reply);
        Some(reply.finished.duration_since(start))
    } else {
        None
    };
    let upload_elapsed = if let Some(upload) = upload {
        let reply = timed_reply(upload, start, one_second).await;
        assert_eq!(
            reply.status,
            201,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        assert!(reply.headers.to_ascii_lowercase().contains("x-qb-warning:"));
        assert!(
            reply
                .headers
                .contains("source 'probe' could not be described and was skipped")
        );
        Some(reply.finished.duration_since(start))
    } else {
        None
    };
    let reload_elapsed = if let Some(reload) = reload {
        let reply = timed_reply(reload, start, one_second).await;
        assert_untrusted_reply(&reply);
        Some(reply.finished.duration_since(start))
    } else {
        None
    };
    let (cli, cli_finished) =
        tokio::time::timeout_at((start + Duration::from_millis(2500)).into(), cli)
            .await
            .expect("CLI revocation did not complete within 2.5 seconds")
            .unwrap();
    assert!(cli_finished.duration_since(start) <= Duration::from_millis(2500));
    assert!(cli.status.success(), "{cli:?}");
    assert!(
        String::from_utf8_lossy(&cli.stderr).contains("the running engine reloaded the registry"),
        "{cli:?}"
    );
    assert_eq!(process_group(global_pid), process_group(std::process::id()));
    assert!(!global_request.is_finished());
    fs::write(global.join("release-global"), "").unwrap();
    for response in [global_request, standard_request] {
        let reply = tokio::time::timeout(Duration::from_secs(3), response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.status, 200);
        assert!(
            reply
                .headers
                .contains("application/vnd.apache.arrow.stream")
        );
    }
    let reply = tokio::time::timeout(Duration::from_secs(3), after)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reply.status,
        201,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert!(
        reply
            .headers
            .contains("source 'probe' could not be described and was skipped")
    );
    assert_untrusted_reply(&daemon_request(port, "/api/v1/sources/probe/instruments", None).await);
    tokio::time::sleep_until((start + Duration::from_millis(3200)).into()).await;
    for dir in [&resident, &probe] {
        assert!(fs::read_dir(dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".delayed.")
        }));
    }
    assert_eq!(
        (start_count(&resident), start_count(&probe)),
        starts,
        "adapter restarted or a post-revoke probe started"
    );
    assert!(groups_are_gone(&groups));
    println!(
        "{}: groups {groups:?} gone {signal_observed:?}, request 409 {local_elapsed:?}, Dataset 201+warning {upload_elapsed:?}, old reload 409 {reload_elapsed:?}, CLI reload OK {:?}; no markers or restarts",
        root.file_name().unwrap().to_string_lossy(),
        cli_finished.duration_since(start),
    );
    drop(daemon.stdin.take());
    assert!(
        tokio::time::timeout(Duration::from_secs(5), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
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
