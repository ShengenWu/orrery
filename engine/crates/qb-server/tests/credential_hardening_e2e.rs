#![cfg(unix)]

mod common;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use common::qb_binary;
use qb_data::{DataManager, SourceDisabledError};
use qb_schema::SourceStatus;
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    fs,
    future::poll_fn,
    io::{Read, Write, pipe},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

const TOKEN: &str = "fixture-credential";
const LONGER: &str = "fixture-credential-longer";
const SIBLING: &str = "fixture-transport-sibling";
const INIT_ERROR: &str = "适配器不支持凭据初始化，请升级 qb-adapter-sdk / quant_bench SDK";
const WITHHELD: &str = "stderr withheld: credential shorter than 4 bytes";

const ADAPTER: &str = r#"#!/usr/bin/env python3
import json
import os
import subprocess
import sys
from pathlib import Path

root = Path(sys.argv[3])
options = dict(zip(sys.argv[4::2], sys.argv[5::2]))
mode = options["--mode"]
def reply(value):
    print(json.dumps(value), flush=True)

credentials = None
for line in sys.stdin.buffer:
    request = json.loads(line)
    op = request["op"]
    with (root / "operations").open("a") as operations:
        operations.write(op + "\n")
    if op == "init":
        assert credentials is None
        credentials = request["args"]
        if mode != "numeric":
            token = credentials["api_key"]
        settings = credentials.get("settings")
        if settings:
            endpoints = settings["endpoints"]
            longer = endpoints[0]["authToken"]
            sibling = endpoints[0]["host"]
            unicode_secret = endpoints[1]["secret"]
            assert endpoints[1]["timeout_ms"] == 1200
            assert settings["use_tls"] is True
            argv = subprocess.check_output(
                ["/bin/ps", "-o", "args=", "-p", str(os.getpid())],
            ).decode()
            assert "--layout long" in argv
            for key in credentials:
                assert "--" + key not in argv
                assert key not in os.environ
            for value in (token, longer, sibling, unicode_secret):
                assert value not in argv
                assert all(value not in item for item in os.environ.values())
            (root / "inspected").touch()
        if mode == "legacy":
            reply({"ok": False, "error": "unknown op " + token})
            continue
        if mode == "wrong-ack":
            reply({"ok": True, "result": {"init": False}})
            continue
        reply({"ok": True, "result": {"init": True}})
        continue
    assert credentials is not None or mode == "public"
    if mode == "numeric":
        pin = credentials["credential_pin"]
        assert type(pin) is int
        flags = [credentials["credential_enabled"], credentials["credential_disabled"]]
        assert flags[0] is True and flags[1] is False
        flags_json = json.dumps(flags, separators=(",", ":"))
        os.write(2, f"pin={pin} flags={flags_json}\n".encode())
        raise SystemExit(1)
    if mode in ("stderr", "short"):
        os.write(2, ("prefix " + token + "\n" + token + " suffix\n").encode())
        if mode == "stderr":
            os.write(2, ("overlap " + longer + " / " + token + "\n").encode())
            os.write(2, b"raw:" + unicode_secret.encode() + b"\xff\n")
            os.write(2, b"x" * 8190 + longer.encode() + b"\n")
        os.write(2, b"ordinary adapter failure\n")
        raise SystemExit(1)
    if mode == "echo":
        os.write(1, ("bad protocol " + token + " / " + sibling + "\n").encode())
        continue
    if mode == "read":
        if op == "read":
            reply({"ok": False, "error": "ordinary read failure " + token})
            continue
    if op == "describe":
        description = {
            "market":"US", "frequency":"1d", "timezone":"UTC", "currency":"USD",
            "adjustment":"raw", "fields":["open","high","low","close","volume"],
            "natural_order":"by_time",
        }
        if mode == "event":
            description.update(kind="events", frequency="events", fields=["fixture_metric"])
        reply({"ok": True, "result": description})
    elif op == "instruments":
        if mode == "restart" and not (root / "restarted").exists():
            (root / "restarted").touch()
            raise SystemExit(1)
        reply({"ok": True, "result": [{"symbol":"US:A","start":"2024-01-02","end":"2024-01-02"}]})
"#;

struct Fixture {
    root: PathBuf,
    registry: PathBuf,
}

impl Fixture {
    fn new(mode: &str, args: &str) -> Self {
        let root = std::env::temp_dir().join(format!("qb-r1-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let adapter = root.join("adapter");
        fs::write(&adapter, ADAPTER).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'R1 fixture'\n",
        )
        .unwrap();
        let registry = root.join("global.toml");
        fs::write(
            &registry,
            format!(
                "[sources.fixture]\nname = 'Fixture'\nmarket = 'US'\nfrequency = '1d'\n\
             timezone = 'UTC'\ncurrency = 'USD'\nadjustment = 'raw'\npath = '{}'\nadapter = '{}'\n\
             layout = 'long'\nmode = '{mode}'\n{args}\n",
                root.display(),
                adapter.display(),
            ),
        )
        .unwrap();
        Self { root, registry }
    }

    fn manager(&self) -> DataManager {
        DataManager::open(&self.registry).unwrap()
    }

    fn router(&self) -> Router {
        build_router(EngineState::load_with_registry(&self.root, &self.registry).unwrap())
    }

    fn qb(&self) -> Command {
        let mut cmd = Command::new(qb_binary());
        cmd.env("QB_REGISTRY", &self.registry)
            .env("QB_READ_CACHE_DIR", self.root.join("reads"));
        cmd
    }

    fn operations(&self) -> String {
        fs::read_to_string(self.root.join("operations")).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn nested_credentials() -> String {
    format!(
        "api_key = '{TOKEN}'\nsettings = {{ use_tls = true, endpoints = [\
        {{ authToken = '{LONGER}', host = '{SIBLING}' }}, {{ secret = '合成凭据', timeout_ms = 1200 }}] }}"
    )
}

fn assert_no_secret(output: &str) {
    assert!(
        [TOKEN, LONGER, SIBLING, "合成凭据"]
            .iter()
            .all(|value| !output.contains(value))
    );
}

async fn request(app: Router, method: Method, path: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = send(app.into_service(), request).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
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

fn with_stdin(mut command: Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn credential_process_checks_real_argv_and_environment_and_reinitializes_on_restart() {
    let f = Fixture::new("restart", &nested_credentials());
    let data = f.manager();
    assert_eq!(data.describe("fixture").unwrap().frequency, "1d");
    assert_eq!(data.instruments("fixture").unwrap().len(), 1);
    assert!(f.root.join("inspected").is_file());
    assert_eq!(
        f.operations(),
        "init\ndescribe\ninstruments\ninit\ninstruments\n"
    );
    let public = Fixture::new("public", "primary_key = 'row_id'");
    public.manager().describe("fixture").unwrap();
    assert_eq!(public.operations(), "describe\n");
}

#[test]
fn event_description_probe_initializes_before_describing_and_reports_rejections() {
    let args = format!("kind = 'events'\n{}", nested_credentials());
    for (mode, expected) in [
        ("event", SourceStatus::Active),
        ("legacy", SourceStatus::Unavailable),
    ] {
        let f = Fixture::new(mode, &args);
        let config = fs::read_to_string(&f.registry)
            .unwrap()
            .replace("frequency = '1d'", "frequency = 'events'");
        fs::write(&f.registry, config).unwrap();
        let info = f.manager().source_info("fixture", true).unwrap();
        assert_eq!(info.status, expected);
        assert!(f.root.join("inspected").is_file());
        let ops = f.operations();
        if expected == SourceStatus::Active {
            assert!(ops.starts_with("init\ndescribe\n"));
            assert_eq!(info.fields, ["fixture_metric"]);
        } else {
            assert!(ops.lines().all(|op| op == "init"));
            assert_eq!(info.status_detail.as_deref(), Some(INIT_ERROR));
        }
    }
}

#[test]
fn stderr_masks_longer_prefix_matches_raw_bytes_and_truncated_lines() {
    let f = Fixture::new("stderr", &nested_credentials());
    let result = f
        .qb()
        .args(["source", "test", "fixture", "--json"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(f.root.join("inspected").is_file());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_no_secret(&stderr);
    for line in [
        "prefix <redacted>",
        "<redacted> suffix",
        "overlap <redacted> / <redacted>",
        "raw:<redacted>�",
        "ordinary adapter failure",
    ] {
        assert!(
            stderr.contains(line),
            "missing expected sanitized diagnostic"
        );
    }
    assert!(!stderr.contains("xxxxx"));
    let report = String::from_utf8(result.stdout).unwrap();
    assert_no_secret(&report);
    assert!(report.contains("ordinary adapter failure"));
}

#[test]
fn stderr_withholds_everything_for_empty_and_short_secrets() {
    for secret in ["", "xy", "密"] {
        let f = Fixture::new("short", &format!("api_key = '{secret}'"));
        let result = f
            .qb()
            .args(["source", "test", "fixture", "--json"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        let stderr = String::from_utf8(result.stderr).unwrap();
        let report = String::from_utf8(result.stdout).unwrap();
        let diagnostics = stderr
            .lines()
            .filter(|line| line.starts_with("[adapter "))
            .collect::<Vec<_>>();
        assert!(!diagnostics.is_empty());
        assert!(diagnostics.iter().all(|line| line.ends_with(WITHHELD)));
        assert!(report.contains(WITHHELD));
        assert!(!report.contains("ordinary adapter failure"));
    }
}

#[test]
fn stderr_masks_numeric_credentials_and_leaves_booleans_visible() {
    for (pin, expected) in [
        (123456, "pin=<redacted> flags=[true,false]"),
        (42, WITHHELD),
    ] {
        let f = Fixture::new(
            "numeric",
            &format!("credential_pin = {pin}\ncredential_enabled = true\ncredential_disabled = false"),
        );
        let result = f
            .qb()
            .args(["source", "test", "fixture", "--json"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        for text in [&result.stderr, &result.stdout] {
            let output = str::from_utf8(text).unwrap();
            assert!(output.contains(expected));
            assert!(!output.contains(&format!("pin={pin}")));
            assert_eq!(output.contains(WITHHELD), pin == 42);
            assert_eq!(output.contains("flags=["), pin != 42);
        }
    }
}

#[tokio::test]
async fn malformed_stdout_and_read_errors_are_redacted_in_http() {
    let f = Fixture::new("echo", &nested_credentials());
    let (status, response) = request(
        f.router(),
        Method::GET,
        "/api/v1/sources/fixture?probe=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let error = response["error"].as_str().unwrap();
    assert_no_secret(error);
    assert!(error.contains("bad protocol <redacted> / <redacted>"));

    let f = Fixture::new("read", &nested_credentials());
    let (status, report) =
        request(f.router(), Method::POST, "/api/v1/sources/fixture/validate").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["ok"], false);
    let report = report.to_string();
    assert_no_secret(&report);
    assert!(report.contains("ordinary read failure <redacted>"));
}

#[tokio::test]
async fn failed_init_is_unavailable_in_engine_and_http_without_argv_fallback() {
    for mode in ["legacy", "wrong-ack"] {
        let f = Fixture::new(mode, &nested_credentials());
        let error = f.manager().describe("fixture").unwrap_err();
        let error = error.downcast::<SourceDisabledError>().unwrap();
        assert_eq!(error.status, SourceStatus::Unavailable);
        assert_eq!(error.detail, INIT_ERROR);
        assert_eq!(f.operations(), "init\n");
        assert!(f.root.join("inspected").is_file());
        let (status, body) =
            request(f.router(), Method::POST, "/api/v1/sources/fixture/validate").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], INIT_ERROR);
        let (status, body) = request(
            f.router(),
            Method::GET,
            "/api/v1/sources/fixture?probe=true",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "unavailable");
        assert_eq!(body["status_detail"], INIT_ERROR);
        assert!(f.operations().lines().all(|op| op == "init"));
    }
}

#[test]
fn init_timeout_reports_unavailable_in_cli_even_if_the_child_does_not_read_stdin() {
    let f = Fixture::new("stall", &format!("api_key = '{}'", "d".repeat(1024 * 1024)));
    fs::write(
        f.root.join("adapter"),
        "#!/bin/sh\nexec /bin/sleep 30\n",
    )
    .unwrap();
    let start = Instant::now();
    let output = f
        .qb()
        .args(["source", "test", "fixture"])
        .env("QB_ADAPTER_PROBE_TIMEOUT_MS", "1500")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(str::from_utf8(&output.stderr).unwrap().contains(INIT_ERROR));
    assert!(start.elapsed() < Duration::from_secs(10));
}

fn standard_adapter_fixture(entry: &str, layout: &str) -> (Fixture, Command) {
    let f = Fixture::new("public", "");
    fs::write(
        f.root.join("bars.csv"),
        "symbol,ts,open,high,low,close,volume\nUS:A,2024-01-02,1,2,1,2,100\n",
    )
    .unwrap();
    let mut cmd = f.qb();
    cmd.args(["adapter-standard", entry, "--path"])
        .arg(&f.root)
        .args([
            "--market", "US", "--frequency", "1d", "--timezone", "UTC", "--currency", "USD",
            "--adjustment", "raw", "--layout", layout,
        ]);
    (f, cmd)
}

#[test]
fn rust_sdk_serve_merges_init_before_factory() {
    let (_fixture, cmd) = standard_adapter_fixture("serve", "invalid-placeholder");
    let result = with_stdin(
        cmd,
        "{\"op\":\"init\",\"args\":{\"layout\":\"long\",\"api_key\":\"\",\"nested\":[{\"token\":\"synthetic\"}]}}\n\
         {\"op\":\"describe\"}\n",
    );
    assert!(result.status.success());
    let mut lines = str::from_utf8(&result.stdout).unwrap().lines();
    let init: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(init, json!({"ok":true,"result":{"init":true}}));
    let description: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(description["result"]["natural_order"], "by_time");
    assert!(result.stderr.is_empty());
}

#[test]
fn rust_sdk_test_finishes_without_reading_an_open_stdin_pipe() {
    let (_fixture, mut cmd) = standard_adapter_fixture("test", "long");
    let (mut reader, mut writer) = pipe().unwrap();
    let unread = b"unread fixture bytes";
    writer.write_all(unread).unwrap();
    let mut child = cmd
        .stdin(Stdio::from(reader.try_clone().unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("adapter test did not exit while stdin stayed open");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    drop(writer);
    let mut remaining = Vec::new();
    reader.read_to_end(&mut remaining).unwrap();
    assert_eq!(remaining, unread);
    assert!(output.status.success(), "{}", str::from_utf8(&output.stderr).unwrap());
    assert!(str::from_utf8(&output.stderr).unwrap().contains("RESULT: PASS"));
}

#[tokio::test]
async fn trust_preview_hides_the_entire_mixed_parameter_in_cli_http_and_mcp() {
    let f = Fixture::new("public", &nested_credentials());
    fs::rename(&f.registry, f.root.join("registry.toml")).unwrap();
    let state = EngineState::load_with_registry(&f.root, &f.registry).unwrap();
    let preview = serde_json::to_value(state.data.workspace_trust_info().unwrap()).unwrap();
    let argv = preview["custom_adapters"][0]["argv"].as_array().unwrap();
    for (key, value) in [
        ("--api_key", "<redacted>"),
        ("--settings", "<redacted>"),
        ("--layout", "long"),
    ] {
        assert!(
            argv.windows(2)
                .any(|pair| pair == [json!(key), json!(value)])
        );
    }
    assert_no_secret(&preview.to_string());
    let cli = f
        .qb()
        .args(["workspace", "status", "--json", "--workspace"])
        .arg(&f.root)
        .output()
        .unwrap();
    assert!(cli.status.success());
    assert_no_secret(str::from_utf8(&cli.stdout).unwrap());
    let app = build_router(state);
    let (status, http) = request(app.clone(), Method::GET, "/api/v1/workspace").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(http["trust"], preview);
    assert_no_secret(&http.to_string());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut cmd = f.qb();
    cmd.args(["mcp", "--engine-url", &engine_url]);
    let output = tokio::task::spawn_blocking(move || {
        with_stdin(
            cmd,
            "{\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"get_workspace\"}}\n",
        )
    })
    .await
    .unwrap();
    server.abort();
    assert!(output.status.success());
    let text = str::from_utf8(&output.stdout).unwrap();
    assert_no_secret(text);
    assert_no_secret(str::from_utf8(&output.stderr).unwrap());
    let rpc: Value = serde_json::from_str(text).unwrap();
    assert_eq!(rpc["result"]["isError"], false);
    let workspace: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(workspace["trust"], preview);
    assert!(!f.root.join("operations").exists());
}
