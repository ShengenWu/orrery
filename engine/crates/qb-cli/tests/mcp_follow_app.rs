use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("qb-mcp-follow-{}-{name}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        Self(directory.canonicalize().unwrap())
    }

    async fn engine(&self, name: &'static str) -> (PathBuf, String, Arc<AtomicUsize>) {
        let workspace = self.0.join(name);
        let state = workspace.join("test-state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            workspace.join("quant-bench.toml"),
            "[workspace]\nname = 'Test'\n[storage]\nstate_dir = 'test-state'\n",
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        std::fs::write(
            state.join("daemon.json"),
            json!({"port": address.port()}).to_string(),
        )
        .unwrap();
        let root = workspace.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let requests = calls.clone();
        let app = Router::new()
            .route(
                "/api/v1/workspace",
                get(move || async move { Json(json!({"root_dir": root})) }),
            )
            .route(
                "/api/v1/runs",
                get(move || async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    Json(json!([{"run_id": name}]))
                }),
            )
            .route("/api/v1/labels", get(move || async move {
                Json(json!({"labels": [{"id": name}]}))
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (workspace, format!("http://{address}"), calls)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn replace_pointer(path: &Path, contents: &str) {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, contents).unwrap();
    std::fs::rename(temporary, path).unwrap();
}

fn qb() -> Command {
    Command::new(std::env::var_os("QB_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_qb").into()))
}

#[tokio::test]
async fn follows_pointer_without_restarting_mcp_or_contacting_the_previous_engine() {
    let fixture = Fixture::new("switch");
    let path = fixture.0.join("active-workspace.json");
    let (first, first_url, first_calls) = fixture.engine("first").await;
    let (second, _, second_calls) = fixture.engine("second").await;
    let mut child = qb()
        .args(["mcp", "--follow-app"])
        .env("QB_ACTIVE_WORKSPACE_FILE", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut id = 0;
    for (pointer, expected, counts) in [
        (
            Some(json!({"version":1,"workspace":first}).to_string()),
            Ok("first"),
            (1, 0),
        ),
        (
            Some(json!({"version":1,"workspace":second}).to_string()),
            Ok("second"),
            (1, 1),
        ),
        (
            None,
            Err("Orrery 尚未打开工作区；请先在 App 中打开，或改用 --workspace"),
            (1, 1),
        ),
        (Some("{".into()), Err("JSON 损坏"), (1, 1)),
        (
            Some(json!({"version":1,"unknown":second}).to_string()),
            Err("格式非法"),
            (1, 1),
        ),
        (
            Some(json!({"version":1,"workspace":second,"engine_url":first_url}).to_string()),
            Err("格式非法"),
            (1, 1),
        ),
        (
            Some(json!({"version":2,"workspace":second}).to_string()),
            Err("格式非法"),
            (1, 1),
        ),
        (
            Some(json!({"version":1,"workspace":"relative"}).to_string()),
            Err("格式非法"),
            (1, 1),
        ),
        (
            Some(json!({"version":1,"engine_url":"file:///tmp/invalid"}).to_string()),
            Err("格式非法"),
            (1, 1),
        ),
        (
            Some(json!({"version":1,"workspace":fixture.0.join("missing")}).to_string()),
            Err("workspace not found"),
            (1, 1),
        ),
        (
            Some(json!({"version":1,"engine_url":first_url}).to_string()),
            Ok("first"),
            (2, 1),
        ),
        (
            Some(json!({"version":1,"workspace":second}).to_string()),
            Ok("second"),
            (2, 2),
        ),
    ] {
        match pointer {
            Some(contents) => replace_pointer(&path, &contents),
            None => std::fs::remove_file(&path).unwrap(),
        }
        id += 1;
        let request =
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"list_runs"}});
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        input.flush().await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(5), output.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        let result = &response["result"];
        let content = result["content"][0]["text"].as_str().unwrap();
        match expected {
            Ok(engine) => {
                assert_eq!(result["isError"], false, "{line}");
                assert_eq!(
                    serde_json::from_str::<Value>(content).unwrap(),
                    json!([{"run_id": engine}])
                );
            }
            Err(message) => {
                assert_eq!(result["isError"], true, "{line}");
                assert!(content.contains(message), "{content}");
            }
        }
        assert_eq!(
            (
                first_calls.load(Ordering::Relaxed),
                second_calls.load(Ordering::Relaxed)
            ),
            counts
        );
    }
    drop(input);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );

    replace_pointer(&path, "{");
    for (flag, target, engine) in [
        ("--workspace", second.to_str().unwrap(), "second"),
        ("--engine-url", first_url.as_str(), "first"),
    ] {
        let mut child = qb()
            .args(["mcp", flag, target])
            .env("QB_ACTIVE_WORKSPACE_FILE", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                b"{\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"list_runs\"}}\n",
            )
            .await
            .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success());
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = &response["result"];
        assert_eq!(result["isError"], false, "{response}");
        let content = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(content).unwrap(),
            json!([{"run_id": engine}])
        );
    }
}

#[tokio::test]
async fn offline_guide_works_without_app_pointer() {
    let fixture = Fixture::new("offline");
    let pointer = fixture.0.join("active-workspace.json");
    assert!(!pointer.exists());
    let mut child = qb()
        .args(["mcp", "--follow-app"])
        .env("QB_ACTIVE_WORKSPACE_FILE", &pointer)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for (id, name, arguments) in [
        (1, "get_guide", json!({"topic":"factor-dsl"})),
        (2, "list_factors", json!({})),
        (3, "validate_factor", json!({"expression":"close"})),
    ] {
        let request = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        input.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    }
    input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/list\"}\n").await.unwrap();
    drop(input);
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await.unwrap().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = std::str::from_utf8(&output.stdout).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    let guide = &replies[0]["result"];
    assert_eq!(guide["isError"], false, "get_guide must succeed without an App pointer: {guide}");
    assert!(guide["content"][0]["text"].as_str().unwrap().contains("DSL"));
    assert_eq!(replies.len(), 4);
    for (reply, id) in replies[1..3].iter().zip(2..) {
        assert_eq!(reply["id"], id);
        let result = &reply["result"];
        assert_eq!(result["isError"], true, "{reply}");
        assert!(result["content"][0]["text"].as_str().unwrap().contains("尚未打开工作区"), "{reply}");
    }
    assert_eq!(replies[3]["id"], 4);
    let tools = replies[3]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().all(|tool| tool["name"] != "probe"));
}

#[test]
fn follow_app_conflicts_with_explicit_engine_or_workspace() {
    for (flag, target) in [("--workspace", "."), ("--engine-url", "http://127.0.0.1")] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_qb"))
            .args(["mcp", "--follow-app", flag, target])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(
            error.contains("cannot be used with")
                && error.contains(flag)
                && error.contains("--follow-app"),
            "{error}"
        );
    }
}
