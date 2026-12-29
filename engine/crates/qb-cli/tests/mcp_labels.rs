use serde_json::{Value, json};
use std::{env, fs, path::PathBuf, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const TIMEOUT: Duration = Duration::from_secs(30);
const TAG: &str = "复核 & alpha";

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        Self::named("labels")
    }

    fn named(name: &str) -> Self {
        let path = env::temp_dir().join(format!("qb-mcp-{name}-{}", std::process::id()));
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
        self.seed_price_rows(client, base, &[("US:A", 80), ("US:SPY", 100)]).await;
    }

    async fn seed_price_rows(&self, client: &reqwest::Client, base: &str, prices: &[(&str, u32)]) {
        let data = self.0.join("bars");
        fs::create_dir(&data).unwrap();
        let mut csv = String::from("symbol,ts,open,high,low,close,volume\n");
        for day in [
            2, 3, 4, 5, 8, 9, 10, 11, 12, 16, 17, 18, 19, 22, 23, 24, 25, 26, 29, 30, 31,
        ] {
            for &(symbol, base) in prices {
                use std::fmt::Write;
                let price = base + day;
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
        let result = self.tool_result(name, arguments).await;
        assert_eq!(result["isError"], false, "{name}: {result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn tool_result(&mut self, name: &str, arguments: Value) -> Value {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                             "params":{"name":name,"arguments":arguments}});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let reply = self.receive().await;
        assert_eq!(reply["id"], 1);
        assert!(reply["result"].is_object(), "{name}: {reply}");
        reply["result"].clone()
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

struct CatalogFixture {
    workspace: Workspace,
    client: reqwest::Client,
    daemon: QbProcess,
    base: String,
}

impl CatalogFixture {
    async fn new(name: &str) -> Self {
        let workspace = Workspace::named(name);
        fs::write(
            workspace.0.join("registry.toml"),
            "[universes.test]\nmarket='US'\ntype='static'\nsymbols=['US:A','US:B','US:C','US:SPY']\n",
        ).unwrap();
        let mut daemon = QbProcess::spawn(&workspace, &["serve", "--port", "0", "--exit-on-stdin-eof"]);
        let ready = daemon.receive().await;
        assert_eq!(ready["event"], "listening", "{ready}");
        let base = format!("http://127.0.0.1:{}", ready["port"].as_u64().unwrap());
        let client = reqwest::Client::builder().no_proxy().timeout(TIMEOUT).build().unwrap();
        workspace.seed_price_rows(
            &client, &base, &[("US:A", 80), ("US:B", 90), ("US:C", 120), ("US:SPY", 100)],
        ).await;
        Self { workspace, client, daemon, base }
    }

    async fn response(&self, method: reqwest::Method, path: &str, body: Option<Value>, status: u16) -> Value {
        let mut req = self.client.request(method, format!("{}{path}", self.base));
        if let Some(body) = body {
            req = req.json(&body);
        }
        let response = req.send().await.unwrap();
        let actual = response.status().as_u16();
        let body = response.text().await.unwrap();
        assert_eq!(actual, status, "{path}: {body}");
        serde_json::from_str(&body).unwrap_or(Value::String(body))
    }

    async fn get(&self, path: &str, status: u16) -> Value {
        self.response(reqwest::Method::GET, path, None, status).await
    }

    async fn post(&self, path: &str, body: Value, status: u16) -> Value {
        self.response(reqwest::Method::POST, path, Some(body), status).await
    }

    async fn record_count(&self) -> usize {
        self.get("/api/v1/factor-evals", 200).await.as_array().unwrap().len()
    }

    async fn eval_count(&self) -> u64 {
        self.get("/api/v1/trials", 200).await["total_evals"].as_u64().unwrap()
    }

    async fn add_partial_vwap(&self) {
        let data = self.workspace.0.join("partial-vwap");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("prices.csv"), concat!(
            "symbol,ts,open,high,low,close,volume,vwap\n",
            "US:A,2024-01-02,20,21,19,20,100,20.1\n",
            "US:A,2024-01-03,21,22,20,21,100,\n",
            "US:SPY,2024-01-02,30,31,29,30,100,30.1\n",
            "US:SPY,2024-01-03,31,32,30,31,100,31.1\n",
        )).unwrap();
        self.post("/api/v1/sources", json!({
            "id":"partial-vwap", "name":"Partial VWAP", "market":"US", "frequency":"1d",
            "timezone":"America/New_York", "currency":"USD", "adjustment":"raw",
            "path":data, "adapter":"standard", "layout":"long",
        }), 201).await;
    }
}

#[tokio::test]
async fn classic_catalog_http_uses_the_normal_trial_and_storage_path() {
    let fixture = CatalogFixture::new("classic-http").await;
    let all = fixture.get("/api/v1/classic-factors", 200).await;
    assert_eq!(all.as_array().unwrap().len(), 419);
    assert_eq!(fixture.get("/api/v1/classic-factors/alpha191/7", 404).await["error"], "unknown classic factor");
    let adv = fixture.get("/api/v1/classic-factors/alpha101/28?source_id=prices", 200).await;
    assert_eq!(adv["status"], "unsupported");
    assert!(adv["reason"].as_str().unwrap().contains("vwap"), "{adv}");
    assert!(adv["expression"].as_str().unwrap().contains("ts_mean(vwap * volume, 20)"));
    let generic = fixture.get("/api/v1/classic-factors/alpha101/28", 200).await;
    assert_eq!(generic["status"], "supported");
    assert_eq!(fixture.eval_count().await, 0);

    let unsupported = fixture.post("/api/v1/classic-factors/alpha101/45/try", json!({}), 400).await;
    assert_eq!(unsupported["error_code"], "classic_factor_unsupported");
    let missing = fixture.post("/api/v1/classic-factors/alpha101/28/try", json!({"source_id":"prices"}), 400).await;
    assert!(missing["error"].as_str().unwrap().contains("vwap"), "{missing}");
    fixture.add_partial_vwap().await;
    let partial = fixture.post("/api/v1/classic-factors/alpha158/VWAP0/try", json!({"source_id":"partial-vwap"}), 400).await;
    assert!(partial["error"].as_str().unwrap().contains("close-filled vwap"), "{partial}");
    assert_eq!(fixture.eval_count().await, 0);

    let id = "classic.alpha158.BETA5";
    let path = "/api/v1/classic-factors/alpha158/BETA5";
    let entry = fixture.get(path, 200).await;
    fixture.post("/api/v1/factors", json!({
        "id":id, "name":"spoof", "source":{"type":"dsl","expression":"close"},
    }), 400).await;
    fixture.post(&format!("{path}/adopt"), json!({"expression":"close"}), 422).await;
    let trial = json!({"source_id":"prices", "forward_days":1, "quantiles":2});
    let evaluated = fixture.post(&format!("{path}/try"), trial.clone(), 200).await;
    assert_eq!(evaluated["factor_id"], id);
    assert_eq!(fixture.eval_count().await, 0);
    let before = fixture.get("/api/v1/factors", 200).await;
    assert!(before.as_array().unwrap().iter().all(|f| f["id"] != id));
    let record_path = format!("/api/v1/factor-evals?factor_id={id}");
    let first_records = fixture.get(&record_path, 200).await;
    assert_eq!(first_records.as_array().unwrap().len(), 1);
    let expression = entry["expression"].as_str().unwrap();
    assert_eq!(first_records[0]["expr_hash"], qb_schema::sha256_hex(expression.as_bytes()));
    assert_eq!(first_records[0]["origin"], "human");

    let adopted = fixture.post(&format!("{path}/adopt"), json!({}), 201).await;
    assert_eq!(adopted["id"], id);
    assert_eq!(adopted["source"]["expression"], entry["expression"]);
    assert!(adopted["description"].as_str().unwrap().contains(entry["citation"].as_str().unwrap()));
    let list = fixture.get("/api/v1/factors", 200).await;
    assert!(list.as_array().unwrap().contains(&adopted));
    let repeated = fixture.post(&format!("/api/v1/factors/{id}/evaluate"), trial, 200).await;
    assert_eq!(repeated, evaluated);
    assert_eq!(fixture.get(&record_path, 200).await, first_records);
    assert_eq!(fixture.eval_count().await, 0);
    fixture.daemon.finish().await;
}

#[tokio::test]
async fn classic_catalog_cli_browses_tries_and_adopts() {
    let fixture = CatalogFixture::new("classic-cli").await;
    let listed = fixture.workspace.cli(&["factor","classic","list","--library","alpha158"]).await;
    assert_eq!(listed.as_array().unwrap().len(), 158);
    let entry = fixture.workspace.cli(&["factor","classic","show","alpha158","QTLU5"]).await;
    assert_eq!(entry["id"], "QTLU5");
    assert_eq!(fixture.eval_count().await, 0);
    let missing = fixture.workspace.qb(&["factor","classic","try","alpha158","VWAP0","--source","prices"]).output().await.unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("vwap"));
    let tried = fixture.workspace.cli(&["factor","classic","try","alpha158","QTLU5","--source","prices","--window",
        "2024-01-04","2024-01-29","--forward-days","1","--quantiles","2"]).await;
    assert_eq!(tried["window"], json!(["2024-01-04","2024-01-29"]));
    let adopted = fixture.workspace.cli(&["factor","classic","adopt","alpha158","QTLU5"]).await;
    assert_eq!(adopted["id"], tried["factor_id"]);
    assert_eq!(adopted["source"]["expression"], entry["expression"]);
    assert_eq!(fixture.record_count().await, 1);
    assert_eq!(fixture.eval_count().await, 0);
    fixture.daemon.finish().await;
}

#[tokio::test]
async fn classic_catalog_mcp_preserves_agent_research_discipline() {
    let fixture = CatalogFixture::new("classic-mcp").await;
    let mut mcp = QbProcess::spawn(&fixture.workspace, &["mcp","--workspace","."]);
    let entries = mcp.call("list_classic_factors", json!({"library":"alpha158","limit":2,"offset":1})).await;
    assert_eq!(entries.as_array().unwrap().len(), 2);
    assert_eq!(entries[0]["id"], "KLEN");
    let entry = mcp.call("get_classic_factor", json!({"library":"alpha158","id":"BETA5"})).await;
    assert_eq!(entry["status"], "supported");
    assert_eq!(fixture.eval_count().await, 0);
    let mut args = json!({"library":"alpha158","id":"BETA5","source_id":"prices","forward_days":1,"quantiles":2});
    let blocked = mcp.tool_result("try_classic_factor", args.clone()).await;
    assert_eq!(blocked["isError"], true, "{blocked}");
    assert!(blocked.to_string().contains("hypothesis_id"), "{blocked}");
    assert_eq!(fixture.eval_count().await, 0);

    let hypothesis = mcp.call("create_hypothesis", json!({
        "id":"catalog", "title":"Test slope", "statement":"Price trends may persist for one bar."
    })).await;
    assert_eq!(hypothesis["id"], "catalog");
    args["hypothesis_id"] = json!("catalog");
    let tried = mcp.call("try_classic_factor", args.clone()).await;
    let id = tried["factor_id"].as_str().unwrap();
    assert_eq!(id, "classic.alpha158.BETA5");
    let adopted = mcp.call("adopt_classic_factor", json!({"library":"alpha158", "id":"BETA5"})).await;
    assert_eq!(adopted["source"]["expression"], entry["expression"]);
    let history = mcp.call("list_factor_evals", json!({"factor_id":id})).await;
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["origin"], "agent");
    assert_eq!(history[0]["hypothesis_id"], "catalog");
    mcp.call("archive_hypothesis", json!({"hypothesis_id":"catalog"})).await;
    assert_eq!(mcp.tool_result("try_classic_factor", args).await["isError"], true);
    assert_eq!(fixture.eval_count().await, 1);
    mcp.finish().await;
    fixture.daemon.finish().await;
}

#[tokio::test]
async fn classic_trial_horizons_reuse_only_the_same_security_evidence() {
    let fixture=CatalogFixture::new("classic-segment-scope").await;
    let trial=json!({"source_id":"prices","forward_days":1,"quantiles":2});
    let batch=json!({"source_id":"prices","horizons":[1,3],"primary_horizon":1,"quantiles":2});
    let path="/api/v1/classic-factors/alpha158/BETA5/try";
    let horizons="/api/v1/factors/classic.alpha158.BETA5/evaluate_horizons";
    let listing="/api/v2/sources/prices/instruments?q=US:A";
    let mut prior=None;
    for phase in 0..2 {
        if phase==1 {
            let mut data=String::new();
            for (day,asset) in [(3,"12345678-1234-4123-8123-123456789abc"),(12,"12345678-1234-4123-8123-123456789abd")] {
                let at=format!("2024-01-{day:02}T22:00:00Z");
                let row=json!({"source":"prices","symbol":"US:A","alpaca_asset_id":asset,"observed_at":at,
                    "known_at":at,"origin":"alpaca:/v2/assets","valid_from":null,"valid_to":null});
                data.push_str(&format!("{row}\n"));
            }
            fs::write(fixture.workspace.0.join("bars/identity_observations.v1.jsonl"),data).unwrap();
            fixture.post("/api/v1/registry/reload",json!({}),200).await;
        }
        let catalog=fixture.get(listing,200).await;
        assert_eq!(catalog["items"].as_array().unwrap().len(),phase+1);
        let first=fixture.post(path,trial.clone(),200).await;
        assert_eq!(fixture.post(path,trial.clone(),200).await,first);
        let multi=fixture.post(horizons,batch.clone(),200).await;
        assert_eq!(multi["trial"]["counted"],false);
        assert_eq!(fixture.post(horizons,batch.clone(),200).await,multi);
        let id=multi["trial"]["primary_eval_id"].as_str().unwrap().to_owned();
        assert_ne!(prior.as_ref(),Some(&id));
        prior=Some(id);
        assert_eq!(fixture.record_count().await,phase+1);
    }
    fixture.daemon.finish().await;
}
