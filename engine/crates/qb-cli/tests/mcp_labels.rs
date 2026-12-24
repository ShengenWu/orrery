use serde_json::{Value, json};
use std::{env, fs, path::PathBuf, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const TIMEOUT: Duration = Duration::from_secs(30);
const TAG: &str = "复核 & alpha";

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let path = env::temp_dir().join(format!("qb-mcp-labels-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let workspace = Self(path.canonicalize().unwrap());
        fs::create_dir(workspace.0.join("workspace")).unwrap();
        fs::write(
            workspace.0.join("workspace/quant-bench.toml"),
            "[workspace]\nname='Labels test'\ndefault_universe='test'\n",
        )
        .unwrap();
        fs::write(
            workspace.0.join("registry.toml"),
            "[universes.test]\nmarket='US'\ntype='static'\nsymbols=['US:A','US:SPY']\n",
        )
        .unwrap();
        workspace
    }

    fn qb(&self, args: &[&str]) -> Command {
        let mut command =
            Command::new(env::var_os("QB_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_qb").into()));
        command
            .args(args)
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("HOME", &self.0)
            .env("CFFIXED_USER_HOME", &self.0)
            .env("QB_REGISTRY", self.0.join("registry.toml"))
            .env("QB_TRUSTED_WORKSPACES", self.0.join("trust.json"))
            .env("QB_READ_CACHE_DIR", self.0.join("reads"))
            .env(
                "QB_ACTIVE_WORKSPACE_FILE",
                self.0.join("active-workspace.json"),
            )
            .current_dir(self.0.join("workspace"))
            .kill_on_drop(true);
        command
    }

    async fn cli(&self, args: &[&str]) -> Value {
        let output = tokio::time::timeout(TIMEOUT, self.qb(args).output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    async fn seed_prices(&self, client: &reqwest::Client, base: &str) {
        let data = self.0.join("bars");
        fs::create_dir(&data).unwrap();
        let mut csv = String::from("symbol,ts,open,high,low,close,volume\n");
        for day in [
            2, 3, 4, 5, 8, 9, 10, 11, 12, 16, 17, 18, 19, 22, 23, 24, 25, 26, 29, 30, 31,
        ] {
            for (symbol, price) in [("US:A", 80 + day), ("US:SPY", 100 + day)] {
                use std::fmt::Write;
                writeln!(
                    csv,
                    "{symbol},2024-01-{day:02},{price},{price},{price},{price},10000"
                )
                .unwrap();
            }
        }
        fs::write(data.join("prices.csv"), csv).unwrap();
        post(
            client,
            base,
            "/api/v1/sources",
            json!({
                "id":"prices", "name":"Prices", "market":"US", "frequency":"1d",
                "timezone":"America/New_York", "currency":"USD", "adjustment":"raw",
                "path":data, "adapter":"standard", "layout":"long", "bars_per_year":{"1d":300.0}
            }),
        )
        .await;
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

async fn post(client: &reqwest::Client, base: &str, path: &str, body: Value) -> Value {
    let response = client
        .post(format!("{base}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "{path}: HTTP {status}: {text}");
    serde_json::from_str(&text).unwrap()
}

struct QbProcess {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl QbProcess {
    fn spawn(workspace: &Workspace, args: &[&str]) -> Self {
        let mut child = workspace
            .qb(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
        }
    }

    async fn receive(&mut self) -> Value {
        let mut line = String::new();
        let bytes = tokio::time::timeout(TIMEOUT, self.output.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(bytes > 0, "qb exited before returning a response");
        serde_json::from_str(&line).unwrap()
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                             "params":{"name":name,"arguments":arguments}});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let reply = self.receive().await;
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["isError"], false, "{name}: {reply}");
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn finish(self) {
        let Self {
            mut child, input, ..
        } = self;
        drop(input);
        let status = tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "{status}");
    }
}

fn assert_keys(value: &Value, expected: &[&str]) {
    let object = value.as_object().unwrap();
    assert_eq!(object.len(), expected.len(), "{value}");
    for key in expected {
        assert!(object.contains_key(*key), "missing {key} in {value}");
    }
}

#[tokio::test]
async fn labels_validation_and_analytics_use_the_workspace_daemon() {
    let workspace = Workspace::new();
    let mut daemon = QbProcess::spawn(&workspace, &["serve", "--port", "0", "--exit-on-stdin-eof"]);
    let ready = daemon.receive().await;
    assert_eq!(ready["event"], "listening", "{ready}");
    let base = format!("http://127.0.0.1:{}", ready["port"].as_u64().unwrap());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .unwrap();
    workspace.seed_prices(&client, &base).await;

    let mut mcp = QbProcess::spawn(&workspace, &["mcp", "--workspace", "."]);
    mcp.call("register_factor", json!({
        "id":"cheap","name":"Cheap","tags":["value"],"source":{"type":"dsl","expression":"-close"}
    })).await;
    let factors = mcp.call("list_factors", json!({"tag":"VALUE"})).await;
    assert_eq!(factors[0]["id"], "cheap");
    let run = post(
        &client,
        &base,
        "/api/v1/runs",
        json!({
            "source_id":"prices", "universe_id":"test", "benchmark":"US:SPY",
        "window":{"in_sample":["2024-01-02","2024-01-31"]},
            "strategy":{
                "id":"labels", "name":"Labels", "signals":[{"factor_id":"cheap","weight":1.0}],
                "portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},
                             "weighting":"equal","rebalance":"daily","max_position_weight":0.8}
            },
            "cost_sensitivity_bps":[]
        }),
    )
    .await;
    let id = run["run_id"].as_str().unwrap();
    let before = mcp.call("get_trial_counts", json!({})).await;
    assert_eq!(
        before,
        json!({"total_trials":1,"total_runs":1,"total_evals":0})
    );

    let tagged = mcp
        .call(
            "set_labels",
            json!({"kind":"run","id":id,"tags":[TAG,"second"]}),
        )
        .await;
    assert_eq!(tagged["tags"], json!([TAG, "second"]));
    let runs = mcp.call("list_runs", json!({"tag":TAG})).await;
    assert_eq!(runs, json!([run]));
    let archived = workspace
        .cli(&["labels", "set", "run", id, "--archive"])
        .await;
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["archived_by"], "human");
    assert_eq!(archived["tags"], tagged["tags"]);
    assert_eq!(mcp.call("list_runs", json!({})).await, json!([]));
    assert_eq!(
        mcp.call("list_runs", json!({"include_archived":true}))
            .await,
        runs
    );
    assert_eq!(
        mcp.call("list_runs", json!({"tag":TAG,"include_archived":true}))
            .await,
        runs
    );
    assert_eq!(
        mcp.call(
            "list_runs",
            json!({"tag":"missing","include_archived":true})
        )
        .await,
        json!([])
    );
    assert_eq!(mcp.call("get_trial_counts", json!({})).await, before);
    assert_eq!(
        mcp.call("list_labels", json!({"kind":"run","tag":TAG}))
            .await,
        json!({"labels":[]})
    );
    assert_eq!(
        workspace
            .cli(&[
                "labels",
                "list",
                "--kind",
                "run",
                "--tag",
                TAG,
                "--include-archived"
            ])
            .await,
        json!({"labels":[archived]})
    );
    let restored = workspace
        .cli(&[
            "labels",
            "set",
            "run",
            id,
            "--unarchive",
            "--tag",
            TAG,
            "--tag",
            "new",
        ])
        .await;
    assert_eq!(restored["archived"], false);
    assert_eq!(restored["tags"], json!([TAG, "new"]));
    assert_eq!(mcp.call("list_runs", json!({})).await, runs);

    let cleared = workspace
        .cli(&["labels", "set", "run", id, "--clear-tags"])
        .await;
    assert_eq!(cleared["tags"], json!([]));
    assert_eq!(cleared["archived"], false);
    assert_eq!(
        workspace
            .cli(&["labels", "list", "--kind", "run", "--tag", "new"])
            .await,
        json!({"labels":[]})
    );
    let conflict = workspace
        .qb(&["labels", "set", "run", id, "--tag", "x", "--clear-tags"])
        .output()
        .await
        .unwrap();
    assert!(!conflict.status.success(), "{conflict:?}");
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("cannot be used with"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    let mut active_factors = mcp.call("list_factors", json!({})).await;
    active_factors
        .as_array_mut()
        .unwrap()
        .retain(|factor| factor["id"] != "cheap");
    let factor = mcp
        .call(
            "set_labels",
            json!({"kind":"factor","id":"cheap","archived":true}),
        )
        .await;
    assert_eq!(factor["archived_by"], "agent");
    assert_eq!(mcp.call("list_factors", json!({})).await, active_factors);
    assert_eq!(
        mcp.call(
            "list_factors",
            json!({"tag":"value","include_archived":true})
        )
        .await,
        factors
    );

    let valid = mcp
        .call(
            "validate_factor",
            json!({"expression":"-close","source_id":"prices"}),
        )
        .await;
    assert_eq!(valid["ok"], true);
    assert_eq!(valid["requires"], json!(["close"]));
    let valid_output = workspace
        .qb(&["factor", "validate", "--source", "prices", "--", "-close"])
        .output()
        .await
        .unwrap();
    assert_eq!(valid_output.status.code(), Some(0));
    let valid_cli: Value = serde_json::from_slice(&valid_output.stdout).unwrap();
    assert_eq!(valid_cli, valid);
    let invalid = mcp
        .call("validate_factor", json!({"expression":"close +"}))
        .await;
    assert_eq!(invalid["ok"], false);
    assert_eq!(invalid["error"]["kind"], "parse");
    let invalid_output = workspace
        .qb(&["factor", "validate", "close +"])
        .output()
        .await
        .unwrap();
    assert_eq!(invalid_output.status.code(), Some(1));
    let invalid_cli: Value = serde_json::from_slice(&invalid_output.stdout).unwrap();
    assert_eq!(invalid_cli, invalid);

    let analytics = mcp.call("get_run_analytics", json!({"run_id":id})).await;
    assert_keys(
        &analytics,
        &[
            "run_id",
            "segment",
            "bars_per_year",
            "annualization",
            "rf_annual",
            "rolling_bars",
            "monthly_returns",
            "rolling",
            "relative",
            "underwater",
            "warnings",
        ],
    );
    assert_keys(
        &analytics["monthly_returns"][0],
        &[
            "year",
            "month",
            "return",
            "benchmark_return",
            "excess",
            "bars",
            "partial",
        ],
    );
    assert_keys(
        &analytics["rolling"],
        &[
            "dates",
            "sharpe",
            "excess_return",
            "tracking_error",
            "information_ratio",
        ],
    );
    assert_keys(
        &analytics["relative"],
        &[
            "tracking_error",
            "information_ratio",
            "active_return_annual",
        ],
    );
    assert_keys(
        &analytics["underwater"],
        &[
            "max_duration_bars",
            "max_duration_start",
            "max_duration_end",
            "recovered",
            "current_duration_bars",
            "periods",
        ],
    );
    assert_eq!(analytics["run_id"], id);
    assert_eq!(analytics["segment"], "full");
    assert_eq!(analytics["rolling_bars"], 150);
    let custom = mcp
        .call(
            "get_run_analytics",
            json!({"run_id":id,"segment":"in_sample","rolling_bars":20}),
        )
        .await;
    assert_eq!(custom["segment"], "in_sample");
    assert_eq!(custom["rolling_bars"], 20);
    assert_eq!(mcp.call("get_trial_counts", json!({})).await, before);

    mcp.finish().await;
    daemon.finish().await;
}
