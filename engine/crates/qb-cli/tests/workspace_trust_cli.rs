#![cfg(unix)]

use qb_schema::sha256_hex;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = env::temp_dir().join(format!(
            "qb-trust-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        for name in ["tmp", "target", "reads", "workspace"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let fixture = Self(root.canonicalize().unwrap());
        fixture.config("workspace");
        fixture
    }

    fn config(&self, name: &str) {
        let dir = self.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("quant-bench.toml"),
            "[workspace]\nname = 'Trust test'\n",
        )
        .unwrap();
    }

    fn command(&self, program: impl AsRef<Path>) -> Command {
        let mut child = Command::new(program.as_ref());
        child
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("CARGO_TARGET_DIR", self.0.join("target"))
            .env("QB_READ_CACHE_DIR", self.0.join("reads"))
            .env("QB_REGISTRY", self.0.join("global.toml"))
            .env("QB_TRUSTED_WORKSPACES", self.0.join("trust.json"))
            .env("TMPDIR", self.0.join("tmp"))
            .env("RUST_LOG", "off")
            .current_dir(&self.0)
            .stdin(Stdio::null());
        for name in ["HOME", "RUSTUP_HOME", "CARGO_HOME", "USER"] {
            if let Some(value) = env::var_os(name) {
                child.env(name, value);
            }
        }
        child
    }

    fn qb(&self) -> Command {
        self.command(env!("CARGO_BIN_EXE_qb"))
    }

    fn trust(&self, args: &[&str]) -> Output {
        self.qb()
            .args(["workspace", "trust", "--workspace", "workspace"])
            .args(args)
            .output()
            .unwrap()
    }

    fn status(&self, workspace: &str) -> Value {
        let result = self
            .qb()
            .args(["workspace", "status", "--workspace", workspace, "--json"])
            .output()
            .unwrap();
        require_success(&result);
        serde_json::from_slice(&result.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if env::var_os("QB_M91C_KEEP_EVIDENCE").is_none() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn require_success(output: &Output) {
    assert!(output.status.success(), "{output:?}");
}

fn adapter_registry() -> &'static str {
    r#"[sources.local]
name = "Local"
market = "US"
frequency = "1d"
timezone = "UTC"
currency = "USD"
adjustment = "raw"
path = "./prices"
adapter = "./adapter"
api_key = "secret-fixture-value"
settings = { retries = 3, password = "nested-fixture-value" }
"#
}

#[test]
fn confirmation_binds_raw_bytes_and_store_is_shared_by_canonical_path() {
    let fixture = Fixture::new();
    let workspace = fixture.0.join("workspace");
    let store = fixture.0.join("trust.json");
    // The unique test root is outside the repository. The adapter only records execution.
    let adapter = workspace.join("adapter");
    fs::write(
        &adapter,
        "#!/bin/sh\n: > \"$(dirname \"$0\")/adapter-ran\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    let marker = workspace.join("adapter-ran");
    let registry = workspace.join("registry.toml");
    let original = format!("{}# a\n", adapter_registry());
    fs::write(&registry, &original).unwrap();
    let sha = sha256_hex(original.as_bytes());
    symlink(&workspace, fixture.0.join("alias")).unwrap();
    let status = fixture.status("alias");
    assert_eq!(status["reason"], "never_trusted");
    assert_eq!(status["registry_sha256"], sha);
    let command = &status["custom_adapters"][0];
    assert_eq!(command["adapter_path"], json!(adapter));
    assert_eq!(command["data_path"], json!(workspace.join("prices")));
    assert_eq!(
        command["argv"].as_array().unwrap()[1..4],
        [
            json!("serve"),
            json!("--path"),
            json!(workspace.join("prices"))
        ]
    );
    assert!(command["argv"].to_string().contains("<redacted>"));
    assert!(!status.to_string().contains("fixture-value"));
    let output = fixture.trust(&[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("terminal confirmation"));
    assert!(!store.exists());
    let outside = fixture
        .qb()
        .current_dir(&workspace)
        .args(["source", "test", "local"])
        .output()
        .unwrap();
    assert!(!outside.status.success());
    assert!(String::from_utf8_lossy(&outside.stderr).contains("untrusted"));
    assert!(!marker.exists());
    require_success(&fixture.trust(&["--yes", "--expect-sha256", &sha]));
    assert_eq!(fixture.status("alias")["trusted"], true);
    let bytes = fs::read(&store).unwrap();
    let record: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        record["workspaces"][workspace.to_str().unwrap()]["registry_sha256"],
        sha
    );
    assert!(!marker.exists());

    fs::write(&registry, format!("{}# b\n", adapter_registry())).unwrap();
    let changed = fixture.trust(&["--yes", "--expect-sha256", &sha]);
    assert!(!changed.status.success());
    assert!(String::from_utf8_lossy(&changed.stderr).contains("registry.toml changed"));
    assert_eq!(fs::read(&store).unwrap(), bytes);
    assert_eq!(fixture.status("workspace")["reason"], "registry_changed");
    fs::remove_file(&registry).unwrap();
    assert_eq!(fixture.status("workspace")["reason"], "registry_changed");
    require_success(&fixture.trust(&["--yes", "--expect-sha256", "NoNe"]));
    fs::write(&registry, adapter_registry()).unwrap();
    assert_eq!(fixture.status("workspace")["reason"], "registry_changed");
    for _ in 0..2 {
        require_success(
            &fixture
                .qb()
                .args(["workspace", "untrust", "--workspace", "alias"])
                .output()
                .unwrap(),
        );
    }
    assert_eq!(fixture.status("workspace")["reason"], "never_trusted");
    println!(
        "non-TTY, stale digest, alias, redaction and file transitions verified; adapter marker absent in {}",
        workspace.display()
    );
    fs::create_dir(workspace.join("prices")).unwrap();
    let registered = fixture
        .qb()
        .current_dir(&workspace)
        .args([
            "source",
            "register",
            "explicit",
            "--name",
            "Explicit local operator",
            "--market",
            "US",
            "--timezone",
            "UTC",
            "--currency",
            "USD",
            "--adjustment",
            "raw",
            "--path",
            "prices",
            "--adapter",
            "./adapter",
            "--force",
        ])
        .output()
        .unwrap();
    require_success(&registered);
    assert!(
        marker.exists(),
        "an explicit local CLI registration may sample a custom adapter"
    );
    assert!(
        fs::read_to_string(fixture.0.join("global.toml"))
            .unwrap()
            .contains("[sources.explicit]")
    );
}

#[test]
fn init_only_trusts_a_new_config_without_a_local_registry() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("with-registry")).unwrap();
    fs::write(
        fixture.0.join("with-registry/registry.toml"),
        "# Existing registry\n",
    )
    .unwrap();
    for (workspace, trusted) in [
        ("fresh", true),
        ("workspace", false),
        ("with-registry", false),
    ] {
        let output = fixture
            .qb()
            .args([
                "serve",
                "--workspace",
                workspace,
                "--init-if-missing",
                "--port",
                "0",
                "--exit-on-stdin-eof",
            ])
            .output()
            .unwrap();
        require_success(&output);
        assert_eq!(fixture.status(workspace)["trusted"], trusted, "{workspace}");
    }
    let workspace = fixture.0.join("fresh");
    let store = fixture.0.join("trust.json");
    let broken = json!({"version": 1, "workspaces": {(workspace.to_str().unwrap()): {"trusted_at": "2026-12-18T00:00:00Z"}}}).to_string();
    fs::write(&store, &broken).unwrap();
    let status = fixture
        .qb()
        .args(["workspace", "status", "--workspace", "fresh", "--json"])
        .output()
        .unwrap();
    assert!(!status.status.success());
    assert!(String::from_utf8_lossy(&status.stderr).contains("invalid trust store"));
    let trust = fixture.trust(&["--yes"]);
    assert!(!trust.status.success());
    assert_eq!(fs::read_to_string(&store).unwrap(), broken);

    let inside = fixture.0.join("workspace/store/trust.json");
    symlink(fixture.0.join("workspace"), fixture.0.join("store-alias")).unwrap();
    for path in [&inside, &fixture.0.join("store-alias/store/trust.json")] {
        let output = fixture
            .qb()
            .env("QB_TRUSTED_WORKSPACES", path)
            .args(["workspace", "trust", "--workspace", "workspace", "--yes"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("must be outside the workspace"));
        assert!(!inside.parent().unwrap().exists());
    }
}

#[test]
fn mcp_rejects_cargo_and_executable_before_starting_either() {
    let fixture = Fixture::new();
    let project = fixture.0.join("cargo-adapter");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'marker-probe'\nversion = '0.0.0'\nedition = '2024'\n",
    )
    .unwrap();
    fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        project.join("build.rs"),
        "fn main() { std::fs::write(\"build-ran\", b\"ran\").unwrap(); }\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("workspace/registry.toml"),
        adapter_registry().replace("./adapter", "../cargo-adapter"),
    )
    .unwrap();
    let preview = fixture.status("workspace");
    assert_eq!(
        preview["custom_adapters"][0]["adapter_path"],
        json!(project.join("target/release/marker-probe")),
    );
    assert!(!project.join("build-ran").exists());
    let executable = fixture.0.join("standalone");
    let marker = fixture.0.join("executable-ran");
    fs::write(
        &executable,
        "#!/bin/sh\n: > \"$(dirname \"$0\")/executable-ran\"\n",
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let mut daemon = fixture
        .qb()
        .args([
            "serve",
            "--workspace",
            "workspace",
            "--port",
            "0",
            "--exit-on-stdin-eof",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let ready: Value = serde_json::from_str(&line).unwrap();
    let url = format!("http://127.0.0.1:{}", ready["port"]);
    let mut mcp = fixture
        .qb()
        .args(["mcp", "--engine-url", &url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = mcp.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
    )
    .unwrap();
    for (i, adapter) in [&project, &executable].into_iter().enumerate() {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":i+2,"method":"tools/call","params":{
            "name":"test_adapter","arguments":{"adapter":adapter,"path":fixture.0}}})
        )
        .unwrap();
    }
    drop(input);
    let response = mcp.wait_with_output().unwrap();
    drop(daemon.stdin.take());
    assert!(daemon.wait().unwrap().success());
    require_success(&response);
    let responses: Vec<Value> = String::from_utf8(response.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses.len(), 3, "{responses:?}");
    assert!(
        responses[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| { !tool["name"].as_str().unwrap().contains("trust") })
    );
    for response in &responses[1..] {
        assert_eq!(response["result"]["isError"], true);
        let message = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            message.contains("untrusted") && message.contains("qb workspace trust"),
            "{message}"
        );
    }
    assert!(!project.join("build-ran").exists());
    assert!(!marker.exists());
    println!(
        "MCP test_adapter refused Cargo build.rs and the executable; both markers absent at {}",
        fixture.0.display()
    );
    let built = fixture
        .command("cargo")
        .current_dir(&project)
        .args(["build", "--offline", "--release"])
        .output()
        .unwrap();
    require_success(&built);
    assert!(
        project.join("build-ran").is_file(),
        "Cargo marker positive control"
    );
    require_success(&fixture.command(&executable).output().unwrap());
    assert!(marker.is_file(), "executable marker positive control");
    fs::remove_file(project.join("build-ran")).unwrap();
    fs::remove_file(marker).unwrap();
    println!("Both marker controls fired when explicitly launched and were cleaned up");
}
