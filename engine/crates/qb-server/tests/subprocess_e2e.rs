#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use chrono::NaiveDate;
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    fs,
    future::poll_fn,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/backtests/preview";
const STRATEGIES: &str = "/api/v1/strategies/local";
const HYPOTHESES: &str = "/api/v1/hypotheses";
const SYMBOLS: [&str; 3] = ["US:A", "US:B", "US:SPY"];
const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];

fn python() -> &'static Path {
    static PYTHON: OnceLock<PathBuf> = OnceLock::new();
    PYTHON.get_or_init(|| {
        let candidates = [
            std::env::var_os("QB_PYTHON").map(PathBuf::from),
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join("miniconda3/envs/stock/bin/python")),
            Some(PathBuf::from("python3")),
        ];
        for program in candidates.into_iter().flatten() {
            let Ok(output) = Command::new(program).args([
                "-c", "import json, platform, sys, pyarrow; print(json.dumps([sys.executable, platform.python_version(), pyarrow.__version__]))",
            ]).output() else { continue };
            if output.status.success() {
                let [path, version, pyarrow]: [String; 3] = serde_json::from_slice(&output.stdout).unwrap();
                eprintln!("subprocess E2E using {path} Python {version} PyArrow {pyarrow}");
                return PathBuf::from(path);
            }
        }
        panic!("subprocess E2E requires Python with PyArrow");
    })
}

fn executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        qb_data::trust::untrust_workspace(&self.0).unwrap();
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    state: Arc<EngineState>,
    workspace: Workspace,
}

impl Fixture {
    fn new() -> Self {
        assert!(
            std::env::var_os("QB_TRUSTED_WORKSPACES").is_some(),
            "set an isolated trust database"
        );
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("qb-subprocess-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let workspace = Workspace(root.clone());
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Subprocess E2E'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let adapter = root.join("adapter");
        executable(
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
        );
        let registry_path = root.join("global.toml");
        let registry: qb_data::Registry = serde_json::from_value(json!({
            "sources": {"test": {
                "name": "Subprocess source", "market": "US", "frequency": "1d",
                "timezone": "America/New_York", "currency": "USD", "adjustment": "raw",
                "path": root, "adapter": adapter,
            }},
            "universes": {"test": {"market": "US", "type": "static", "symbols": ["US:A", "US:B"]}},
        }))
        .unwrap();
        fs::write(&registry_path, toml::to_string(&registry).unwrap()).unwrap();
        for (name, result) in [
            (
                "description.json",
                json!({
                    "market": "US", "frequency": "1d", "timezone": "America/New_York",
                    "currency": "USD", "adjustment": "raw", "fields": FIELDS, "natural_order": "by_time"
                }),
            ),
            (
                "instruments.json",
                json!(SYMBOLS.map(|symbol| json!({
                    "symbol": symbol, "start": "2024-01-02", "end": "2024-01-12"
                }))),
            ),
        ] {
            fs::write(
                root.join(name),
                format!("{}\n", json!({"ok": true, "result": result})),
            )
            .unwrap();
        }
        write_bars(&root.join("bars.arrow"));
        let state = EngineState::load_with_registry(&root, &registry_path).unwrap();
        Self { state, workspace }
    }

    fn root(&self) -> &Path {
        &self.workspace.0
    }

    fn trust(&self, enabled: bool) {
        if enabled {
            qb_data::trust::trust_workspace(self.root(), self.state.data.registry_path(), None)
                .unwrap();
        } else {
            qb_data::trust::untrust_workspace(self.root()).unwrap();
        }
        self.state.data.reload().unwrap();
        assert_eq!(self.state.data.is_workspace_trusted(), enabled);
    }

    fn worker(&self, id: &str, source: &str, config: &str) -> PathBuf {
        let dir = self.root().join("strategies").join(id);
        fs::create_dir_all(&dir).unwrap();
        executable(
            &dir.join("strategy.py"),
            &format!("#!{}\n{source}", python().display()),
        );
        fs::write(dir.join("strategy.toml"), config).unwrap();
        dir
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        actor: &str,
    ) -> (StatusCode, Value) {
        let mut service = build_router(self.state.clone()).into_service();
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if actor == "agent" {
            req = req.header("X-QB-Actor", actor);
        }
        let req = req
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = send(&mut service, req).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        (status, body)
    }

    async fn post(&self, path: &str, body: Value, status: StatusCode) -> Value {
        self.post_as(path, body, status, "human").await
    }

    async fn post_as(&self, path: &str, body: Value, expected: StatusCode, actor: &str) -> Value {
        let (status, body) = self.request(Method::POST, path, Some(body), actor).await;
        assert_eq!(status, expected, "{path}: {}", abbreviated(&body));
        body
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.request(Method::GET, path, None, "human").await;
        assert_eq!(status, StatusCode::OK, "{path}: {}", abbreviated(&body));
        body
    }

    async fn hypothesis(&self, id: &str) {
        self.post(
            HYPOTHESES,
            json!({"id": id, "title": id, "statement": "A testable statement"}),
            StatusCode::CREATED,
        )
        .await;
    }

    fn trace(&self) -> Vec<Value> {
        fs::read_to_string(self.root().join("trace.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

async fn send(
    app: &mut impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| app.poll_ready(cx)).await.unwrap();
    app.call(request).await.unwrap()
}

fn isolated(test: &str) -> bool {
    if std::env::var_os("QB_TRUSTED_WORKSPACES").is_some()
        && std::env::var_os("DUMMY_HOST_SECRET").is_some()
    {
        return true;
    }
    let root = std::env::temp_dir().join(format!("qb-strategy-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("QB_TRUSTED_WORKSPACES", root.join("trust.json"))
        .env("DUMMY_HOST_SECRET", "topsecret")
        .status()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(status.success(), "{test}");
    false
}

fn abbreviated(body: &Value) -> String {
    let mut body = body.clone();
    if let Some(tail) = body.get("stderr_tail").and_then(Value::as_str)
        && tail.len() > 512
    {
        body["stderr_tail"] = json!(&tail[tail.ceil_char_boundary(tail.len() - 512)..]);
    }
    body.to_string()
}

fn write_bars(path: &Path) {
    let days = [2, 3, 4, 5, 8, 9, 10, 11, 12];
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    let rows: Vec<_> = days
        .into_iter()
        .flat_map(|day| {
            SYMBOLS
                .iter()
                .enumerate()
                .map(move |(s, symbol)| (day, s, *symbol))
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
                let price = 100.0 + f64::from(day) * (symbol as f64 + 1.0);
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
    let mut writer =
        StreamWriter::try_new(fs::File::create(path).unwrap(), &batch.schema()).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();
}

fn run(id: &str) -> Value {
    json!({
        "source_id": "test",
        "strategy": {
            "spec_version": 2, "id": "case", "name": "Test strategy", "portfolio": {},
            "subprocess": {"strategy_id": id}, "execution_overrides": {}
        },
        "window": {"in_sample": ["2024-01-04", "2024-01-12"]},
        "cost_sensitivity_bps": []
    })
}

const CONFIG: &str = "lookback_bars = 2\nfields = ['close']\ncommand = ['./strategy.py']\n";
const WORKER: &str = r#"
import json, os, pathlib, subprocess, sys, time
root = pathlib.Path.cwd().parent.parent
(root / "started").touch()
import pyarrow as pa
assert "DUMMY_HOST_SECRET" not in os.environ
assert os.environ["PYTHONHASHSEED"] == "0"
assert pathlib.Path.cwd() == pathlib.Path(__file__).resolve().parent

def receive():
    return json.loads(sys.stdin.buffer.readline())

def send(kind, **fields):
    print(json.dumps(dict(type=kind, **fields)), flush=True)

hello = receive()
params = hello["params"]
mode = params.get("mode", "target_weights")
deps = root / "deps-version"
packages = ["fixture==" + deps.read_text().strip()] if deps.exists() else ["fixture==1"]
send("handshake_ack", protocol_version=1, capability=mode, declared_params=[],
     code_version="fixture-v1", packages=packages)
assert hello["symbols"] == ["US:A", "US:B"]
calls = 0
while True:
    message = receive()
    if message["type"] == "end":
        send("end_ack")
        break
    frame = pa.ipc.open_stream(sys.stdin.buffer).read_all()
    bar = message["bar_index"]
    first, last = message["bar_range"]
    assert bar == last
    assert sorted(set(frame.column("symbol").to_pylist())) == ["US:A", "US:B"]
    assert len(set(frame.column("ts").to_pylist())) == last - first + 1
    if "mom" in hello["factors"]:
        assert frame.column("mom").to_pylist() == frame.column("close").to_pylist()
    with (root / "trace.jsonl").open("a") as f:
        print(json.dumps({"range": [first, last], "context": message}), file=f)
    calls += 1
    failure = params.get("failure")
    if calls == 3 and failure:
        if failure == "invalid_weight":
            send("target_weights", weights={"US:UNKNOWN": 1.0}, reasons={})
            break
        if failure == "non_finite":
            sys.stdout.write('{"type":"target_weights","weights":{"US:A":1e900},"reasons":{}}\n')
            sys.stdout.flush()
            break
        if failure == "invalid_order":
            send("orders", orders=[dict(id="", symbol="US:A", side="buy", quantity=-2,
                 kind={"type":"market"}, tif="next_bar", reason="invalid")])
            break
        if failure == "crash":
            raise SystemExit(12)
        worker = subprocess.Popen(["/bin/sleep", "60"])
        sys.stderr.write("discard-this-prefix\n" + "a" * (1100 * 1024)
                         + f"\nworker_pid={os.getpid()}\ngrandchild_pid={worker.pid}\n")
        sys.stderr.flush()
        if failure == "overflow":
            sys.stdout.buffer.write(b"x" * (16 * 1024 * 1024 + 1))
            sys.stdout.buffer.flush()
        time.sleep(60)
    if mode == "orders":
        orders = []
        if calls in (1, 2):
            orders.append(dict(id=f"market-{calls}", symbol="US:A",
                            side="buy" if calls == 1 else "sell", quantity=4,
                            kind={"type":"market"}, tif="next_bar", reason="worker message"))
        send("orders", orders=orders, next_wakeup_bars=params.get("wakeup", 1))
    else:
        send("target_weights", weights={"US:A": params.get("weight", 0.6)} if calls % 2 else {},
             reasons={"US:A": "worker message"}, next_wakeup_bars=params.get("wakeup", 1))
"#;

#[tokio::test]
async fn validates_id_only_requests_and_lists_without_execution() {
    if !isolated("validates_id_only_requests_and_lists_without_execution") {
        return;
    }
    let f = Fixture::new();
    assert_eq!(f.get(STRATEGIES).await, json!([]));
    let dir = f.worker(
        "toy",
        WORKER,
        &format!("name = 'Toy'\ndescription = 'Example'\n{CONFIG}"),
    );
    let scaffold = f.worker(
        "scaffold",
        WORKER,
        r#"
id = "scaffold"
name = "scaffold"
lang = "python"
template = "pairs"
command = ["python", "strategy.py"]
lookback_bars = 60
fields = ["close"]
factors = []
[params]
entry_z = 2.0
"#,
    );
    assert!(scaffold.join("strategy.toml").is_file());
    let bad = f.worker(
        "a-invalid",
        WORKER,
        "lookback_bars = 2\nprivate_text = 'must never be echoed'\n",
    );
    f.worker(".hidden", WORKER, CONFIG);
    let listed = f.get(STRATEGIES).await;
    assert_eq!(listed.as_array().unwrap().len(), 3);
    assert_eq!(listed[0]["id"], "a-invalid");
    assert_eq!(listed[0]["valid"], false);
    assert_eq!(listed[1]["id"], "scaffold");
    assert_eq!(listed[1]["valid"], true);
    assert_eq!(
        listed[2],
        json!({"id":"toy","name":"Toy","description":"Example","valid":true,"error":null})
    );
    assert!(!listed.to_string().contains("must never be echoed"));
    assert!(!listed.to_string().contains("command"));
    assert!(!listed.to_string().contains("strategy.py"));
    for key in ["command", "argv", "path", "cmd", "args", "exe"] {
        for pointer in [
            "",
            "/strategy",
            "/strategy/portfolio",
            "/strategy/subprocess",
            "/strategy/execution_overrides",
        ] {
            let mut req = run("toy");
            req.pointer_mut(pointer).unwrap()[key] = json!("ignored command");
            f.post(RUNS, req, StatusCode::BAD_REQUEST).await;
        }
    }
    for field in [
        "select",
        "sizing",
        "scale",
        "exit",
        "overlay",
        "rebalance_config",
    ] {
        let mut req = run("toy");
        req["strategy"]["portfolio"][field] = json!([]);
        f.post(PREVIEW, req, StatusCode::BAD_REQUEST).await;
    }
    let mut wrong = run("toy");
    wrong["strategy"]["signals"] = json!([{"factor_id":"a","weight":1.0}]);
    f.post(RUNS, wrong, StatusCode::BAD_REQUEST).await;
    let mut wrong = run("toy");
    wrong["strategy"]["spec_version"] = json!(1);
    f.post(RUNS, wrong, StatusCode::BAD_REQUEST).await;
    assert!(!f.root().join("started").exists());

    f.trust(true);
    for id in ["", "../toy", "toy/..", "Invalid", "bad$id", &"x".repeat(65)] {
        f.post(RUNS, run(id), StatusCode::BAD_REQUEST).await;
    }
    for ms in [0, 600_001] {
        let mut req = run("toy");
        req["strategy"]["subprocess"]["timeout_ms"] = json!(ms);
        f.post(RUNS, req, StatusCode::BAD_REQUEST).await;
    }
    let mut req = run("toy");
    req["strategy"]["subprocess"]["params"] = json!({"large": "x".repeat(64 * 1024)});
    f.post(RUNS, req, StatusCode::BAD_REQUEST).await;
    for invalid in [
        "['bash', 'strategy.py']",
        "['sh', 'strategy.py']",
        "['node', 'strategy.py']",
        "['env', 'python3', 'strategy.py']",
        "['python3', '../scaffold/strategy.py']",
        "['python3', '-c', 'print(1)']",
        "[]",
    ] {
        fs::write(
            bad.join("strategy.toml"),
            format!("lookback_bars = 1\ncommand = {invalid}\n"),
        )
        .unwrap();
        f.post(RUNS, run("a-invalid"), StatusCode::BAD_REQUEST)
            .await;
    }
    fs::write(bad.join("strategy.toml"), CONFIG).unwrap();
    fs::create_dir(dir.join(".ignored")).unwrap();
    for (link, target) in [
        (dir.join("linked.py"), bad.join("strategy.py")),
        (dir.join("linked-dir"), bad.clone()),
        (dir.join(".ignored/hidden-link"), bad.join("strategy.py")),
    ] {
        symlink(target, &link).unwrap();
        f.post(RUNS, run("toy"), StatusCode::BAD_REQUEST).await;
        fs::remove_file(link).unwrap();
    }
    fs::remove_file(dir.join("strategy.toml")).unwrap();
    symlink(bad.join("strategy.toml"), dir.join("strategy.toml")).unwrap();
    f.post(RUNS, run("toy"), StatusCode::BAD_REQUEST).await;
    fs::remove_file(dir.join("strategy.toml")).unwrap();
    fs::write(dir.join("strategy.toml"), CONFIG).unwrap();
    let large = dir.join("large.bin");
    fs::File::create(&large)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let failure = f.post(RUNS, run("toy"), StatusCode::BAD_REQUEST).await;
    assert!(failure["error"].as_str().unwrap().contains("64 MiB"));
    fs::remove_file(large).unwrap();
    let parent = dir.parent().unwrap();
    let other = f.root().join("relocated");
    fs::rename(parent, &other).unwrap();
    symlink(&other, parent).unwrap();
    f.post(RUNS, run("toy"), StatusCode::BAD_REQUEST).await;
    assert!(!f.root().join("started").exists());
    assert_eq!(f.state.store.trial_counts().unwrap().total_runs, 0);
}

#[tokio::test]
async fn targets_orders_preview_incremental_stream_and_parameter_count() {
    if !isolated("targets_orders_preview_incremental_stream_and_parameter_count") {
        return;
    }
    let f = Fixture::new();
    f.trust(true);
    f.worker(
        "toy",
        WORKER,
        &format!("{CONFIG}factors = ['mom']\n[params]\nweight = 0.3\nwakeup = 3\n"),
    );
    f.post(
        "/api/v1/factors",
        json!({"id":"mom","name":"Close","source":{"type":"dsl","expression":"close"}}),
        StatusCode::CREATED,
    )
    .await;

    let mut request = run("toy");
    request["strategy"]["execution_overrides"]["accounting"] = json!("weights");
    request["strategy"]["portfolio"]["filters"] = json!(["close < 110"]);
    request["strategy"]["subprocess"]["params"] = json!({"weight": 0.6});
    request["cost_sensitivity_bps"] = json!([5.0, 10.0]);
    let saved = f.post(RUNS, request.clone(), StatusCode::CREATED).await;
    let id = saved["run_id"].as_str().unwrap();
    assert_eq!(
        saved["spec"]["subprocess"]["params"],
        json!({"weight":0.6,"wakeup":3})
    );
    assert_eq!(saved["cost_sensitivity"].as_array().unwrap().len(), 2);
    let trace = f.trace();
    assert_eq!(trace.len(), 3, "each strategy decision should run once");
    assert_eq!(
        trace.iter().map(|row| &row["range"]).collect::<Vec<_>>(),
        [&json!([0, 2]), &json!([3, 5]), &json!([6, 8])]
    );
    assert_eq!(
        trace[0]["context"]["membership_added"],
        json!(["US:A", "US:B"])
    );
    assert_eq!(trace[1]["context"]["membership_removed"], json!(["US:B"]));
    assert_eq!(trace[2]["context"]["membership_removed"], json!(["US:A"]));
    assert!(
        trace[1]["context"]["positions"]["US:A"]["weight"]
            .as_f64()
            .unwrap()
            > 0.6
    );
    let trades = f.get(&format!("{RUNS}/{id}/trades")).await;
    let trades = trades.as_array().unwrap();
    assert_eq!(trades.len(), 2);
    assert_eq!(trades[0]["date"], "2024-01-05");
    assert_eq!(trades[1]["date"], "2024-01-10");
    assert!(trades.iter().all(|trade| trade["reason"] == "subprocess"));
    assert_eq!(f.get(&format!("{RUNS}/{id}/dsr")).await["param_count"], 3);

    request["strategy"]["portfolio"] = json!({"budget":{"gross_max": 0.25}});
    let preview = f.post(PREVIEW, request.clone(), StatusCode::OK).await;
    assert!(
        preview["equity_curve"][1]["gross_exposure"]
            .as_f64()
            .unwrap()
            <= 0.25
    );
    let old = f
        .post("/api/v1/runs/preview", request.clone(), StatusCode::OK)
        .await;
    assert_eq!(preview["equity_curve"], old["equity_curve"]);
    assert_eq!(f.state.store.trial_counts().unwrap().total_runs, 1);

    request["strategy"]["portfolio"] = json!({"budget":{"gross_max":0.0001}});
    request["strategy"]["subprocess"]["params"] = json!({"mode":"orders","wakeup":1});
    let error = f.post(RUNS, request.clone(), StatusCode::BAD_REQUEST).await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("accounting=shares")
    );
    request["strategy"]["execution_overrides"]["accounting"] = json!("shares");
    let saved = f.post(RUNS, request, StatusCode::CREATED).await;
    let id = saved["run_id"].as_str().unwrap();
    let trades = f.get(&format!("{RUNS}/{id}/trades")).await;
    let trades = trades.as_array().unwrap();
    assert_eq!(trades.len(), 2);
    assert_eq!(trades[0]["quantity"], 4.0);
    assert_eq!(trades[1]["quantity"], -4.0);
    assert!(trades.iter().all(|trade| trade["reason"] == "subprocess"));
    let trace = f.trace();
    let latest = trace
        .iter()
        .rev()
        .find(|row| row["context"]["portfolio"]["bar_label"] == "2024-01-05")
        .unwrap();
    assert_eq!(latest["context"]["positions"]["US:A"]["quantity"], 4.0);
}

#[tokio::test]
async fn trusted_replay_reports_independent_strategy_drift() {
    if !isolated("trusted_replay_reports_independent_strategy_drift") {
        return;
    }
    let f = Fixture::new();
    let dir = f.worker(
        "toy",
        WORKER,
        &format!("{CONFIG}[params]\nweight = 0.3\nfallback = 'original'\n"),
    );
    let mut request = run("toy");
    request["strategy"]["subprocess"]["params"] = json!({"weight":0.4});
    f.post(RUNS, request.clone(), StatusCode::CONFLICT).await;
    f.post(PREVIEW, request.clone(), StatusCode::CONFLICT).await;
    let mut unbound = request.clone();
    unbound["source_id"] = json!("missing");
    f.post(RUNS, unbound, StatusCode::CONFLICT).await;
    assert!(!f.root().join("started").exists());

    f.trust(true);
    let summary = f.post(RUNS, request, StatusCode::CREATED).await;
    let id = summary["run_id"].as_str().unwrap();
    let evidence = f.get(&format!("{RUNS}/{id}/evidence")).await;
    let snapshot = &evidence["subprocess"];
    assert_eq!(snapshot["strategy_id"], "toy");
    assert_eq!(snapshot["code_version"], "fixture-v1");
    assert_eq!(
        snapshot["params"],
        json!({"weight":0.4,"fallback":"original"})
    );
    let deps: Vec<String> = serde_json::from_value(snapshot["deps"].clone()).unwrap();
    assert_eq!(deps[0], "fixture==1");
    assert!(deps[1].starts_with("python=="));
    assert_eq!(
        snapshot["deps_hash"],
        qb_schema::sha256_hex(deps.join("\n").as_bytes())
    );
    for hash in ["code_hash", "config_hash"] {
        assert_eq!(snapshot[hash].as_str().unwrap().len(), 64);
    }
    let replay = format!("{RUNS}/{id}/replay");
    let reproduced = f.post(&replay, json!({}), StatusCode::CREATED).await;
    assert_eq!(reproduced["reproduced"], true);
    assert!(reproduced.get("strategy_drift").is_none());

    let script = dir.join("strategy.py");
    let config = dir.join("strategy.toml");
    let dep_file = f.root().join("deps-version");
    for change in ["code", "config", "deps"] {
        let path = match change {
            "code" => &script,
            "config" => &config,
            _ => &dep_file,
        };
        let original = fs::read(path).ok();
        match change {
            "code" => fs::write(
                path,
                [original.as_deref().unwrap(), b"\n# comment\n"].concat(),
            )
            .unwrap(),
            "config" => fs::write(
                path,
                format!("{CONFIG}[params]\nweight = 0.9\nreplacement = 'changed'\n"),
            )
            .unwrap(),
            _ => fs::write(path, "2\n").unwrap(),
        }
        let rejected = f.post(&replay, json!({}), StatusCode::CONFLICT).await;
        assert_eq!(rejected["strategy_drift"], json!([change]));
        let allowed = f
            .post(
                &replay,
                json!({"allow_strategy_drift":true}),
                StatusCode::CREATED,
            )
            .await;
        assert_eq!(allowed["strategy_drift"], json!([change]));
        assert!(allowed["warnings"].to_string().contains(change));
        if change == "config" {
            assert_eq!(
                allowed["summary"]["spec"]["subprocess"]["params"],
                json!({"weight":0.4,"replacement":"changed"})
            );
        }
        if let Some(original) = original {
            fs::write(path, original).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }

    f.trust(false);
    fs::remove_file(f.root().join("started")).unwrap();
    f.post(
        &replay,
        json!({"allow_strategy_drift":true}),
        StatusCode::CONFLICT,
    )
    .await;
    assert!(!f.root().join("started").exists());
}

#[tokio::test]
async fn sweep_rejects_all_modes_before_debit_or_execution() {
    if !isolated("sweep_rejects_all_modes_before_debit_or_execution") {
        return;
    }
    let f = Fixture::new();
    f.trust(true);
    f.worker("toy", WORKER, CONFIG);
    f.hypothesis("sweep").await;
    let mut base = run("toy");
    base["hypothesis_id"] = json!("sweep");
    base["window"] = json!({"in_sample": ["2024-01-04", "2024-01-08"], "out_of_sample": ["2024-01-09", "2024-01-12"]});
    for kind in [
        json!({"type":"grid","axes":[]}),
        json!({"type":"walk_forward","train_bars":2,"test_bars":1,"step_bars":1}),
        json!({"type":"stability","alternate_sources":[]}),
    ] {
        let body = f
            .post_as(
                "/api/v1/sweeps",
                json!({"base":base,"kind":kind}),
                StatusCode::BAD_REQUEST,
                "agent",
            )
            .await;
        assert_eq!(body["error"], "子进程策略暂不支持 Sweep");
    }
    assert!(!f.root().join("started").exists());
    assert_eq!(f.get("/api/v1/sweeps").await, json!([]));
    assert_eq!(
        f.state
            .store
            .hypothesis_detail("sweep")
            .unwrap()
            .hypothesis
            .oos_used,
        0
    );
    assert_eq!(f.state.store.trial_counts().unwrap().total_trials, 0);
}

fn assert_process_gone(pid: &str) {
    let start = Instant::now();
    loop {
        let status = Command::new("/bin/kill")
            .args(["-0", pid])
            .output()
            .unwrap();
        if !status.status.success() {
            assert!(String::from_utf8_lossy(&status.stderr).contains("No such process"));
            eprintln!("/bin/kill -0 {pid} confirmed the worker descendant exited");
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "worker descendant {pid} survived"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_partial(dir: &Path) -> Value {
    let result = Command::new(python())
        .args([
            "-c",
            r#"
import json, pathlib, sys
import pyarrow.parquet as pq
root = pathlib.Path(sys.argv[1])
equity = pq.read_table(root / "equity.parquet").to_pylist()
trades = pq.read_table(root / "trades.parquet").to_pylist()
print(json.dumps({"equity": equity, "trades": trades}))
"#,
        ])
        .arg(dir)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[tokio::test]
async fn failures_keep_real_partial_results_and_oos_debit() {
    if !isolated("failures_keep_real_partial_results_and_oos_debit") {
        return;
    }
    let f = Fixture::new();
    f.trust(true);
    f.worker("toy", WORKER, CONFIG);
    f.hypothesis("failed").await;
    let mut request = run("toy");
    request["hypothesis_id"] = json!("failed");
    request["window"] = json!({"in_sample": ["2024-01-04", "2024-01-08"], "out_of_sample": ["2024-01-09", "2024-01-12"]});
    let expected = f.post(PREVIEW, request.clone(), StatusCode::OK).await;
    for (failure, status) in [
        ("timeout", StatusCode::GATEWAY_TIMEOUT),
        ("overflow", StatusCode::UNPROCESSABLE_ENTITY),
        ("crash", StatusCode::INTERNAL_SERVER_ERROR),
        ("invalid_weight", StatusCode::UNPROCESSABLE_ENTITY),
        ("non_finite", StatusCode::UNPROCESSABLE_ENTITY),
        ("invalid_order", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        request["strategy"]["subprocess"]["params"] = json!({"failure":failure});
        request["strategy"]["subprocess"]["timeout_ms"] =
            json!(if failure == "timeout" { 7000 } else { 30000 });
        if failure == "invalid_order" {
            request["strategy"]["subprocess"]["params"]["mode"] = json!("orders");
        }
        let actor = if failure == "timeout" {
            "agent"
        } else {
            "human"
        };
        let body = f.post_as(RUNS, request.clone(), status, actor).await;
        let tail = body["stderr_tail"].as_str().unwrap();
        let path = Path::new(body["failed_dir"].as_str().unwrap());
        let detail: Value =
            serde_json::from_slice(&fs::read(path.join("error.json")).unwrap()).unwrap();
        assert_eq!(body["completed_bars"], 2);
        assert_eq!(body["last_bar"], "2024-01-05");
        assert_eq!(detail["error"], body["error"]);
        assert_eq!(detail["last_equity"], body["last_equity"]);
        let columns = read_partial(path);
        assert_eq!(columns["equity"].as_array().unwrap().len(), 2);
        assert_eq!(columns["equity"][1]["equity"], body["last_equity"]);
        if failure != "invalid_order" {
            assert_eq!(
                columns["equity"],
                json!(&expected["equity_curve"].as_array().unwrap()[..2])
            );
        }
        assert_eq!(columns["trades"].as_array().unwrap().len(), 1);
        assert_eq!(columns["trades"][0]["reason"], "subprocess");
        assert_eq!(fs::read_to_string(path.join("stderr.log")).unwrap(), tail);
        if matches!(failure, "timeout" | "overflow") {
            assert_eq!(tail.len(), 1024 * 1024);
            assert!(!tail.contains("discard-this-prefix"));
            for prefix in ["worker_pid=", "grandchild_pid="] {
                let pid = tail
                    .lines()
                    .find_map(|line| line.strip_prefix(prefix))
                    .unwrap();
                assert_process_gone(pid);
            }
        }
        if failure == "overflow" {
            assert!(body["error"].as_str().unwrap().contains("16 MiB"));
        }
    }
    for path in [RUNS, PREVIEW, "/api/v1/runs/preview"] {
        f.post_as(path, request.clone(), StatusCode::FORBIDDEN, "agent")
            .await;
    }
    assert_eq!(f.get(RUNS).await, json!([]));
    let hypothesis = f.state.store.hypothesis_detail("failed").unwrap();
    assert_eq!(hypothesis.hypothesis.oos_used, 1);
    assert_eq!(hypothesis.family_trials, 0);
    assert!(hypothesis.run_ids.is_empty());
    assert_eq!(f.state.store.trial_counts().unwrap().total_trials, 0);

    f.worker("crash", "raise SystemExit(1)\n", CONFIG);
    let mut failures = Vec::new();
    for _ in 0..21 {
        let body = f
            .post(RUNS, run("crash"), StatusCode::INTERNAL_SERVER_ERROR)
            .await;
        assert_eq!(body["completed_bars"], 0);
        failures.push(PathBuf::from(body["failed_dir"].as_str().unwrap()));
    }
    let newest = failures.last().unwrap();
    assert!(!failures[0].exists());
    assert!(newest.exists());
    assert_eq!(fs::read_dir(newest.parent().unwrap()).unwrap().count(), 20);
    assert_eq!(read_partial(newest), json!({"equity":[],"trades":[]}));
    assert_eq!(f.state.store.trial_counts().unwrap().total_runs, 0);
}
