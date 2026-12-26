#![cfg(unix)]

use arrow_array::{
    Date32Array, Float64Array, RecordBatch, StringArray,
    cast::AsArray,
    types::{Date32Type, Float64Type},
};
use arrow_ipc::reader::StreamReader;
use parquet::arrow::ArrowWriter;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-source-file-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::create_dir(root.join("workspace")).unwrap();
        fs::write(
            root.join("workspace/quant-bench.toml"),
            "[workspace]\nname='Single files'\n",
        )
        .unwrap();
        Self(root)
    }

    fn qb(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_qb"));
        command
            .args(args)
            .current_dir(self.0.join("workspace"))
            .kill_on_drop(true)
            .env("QB_BIN", env!("CARGO_BIN_EXE_qb"))
            .env("QB_REGISTRY", self.0.join("global.toml"))
            .env("QB_TRUSTED_WORKSPACES", self.0.join("trust.json"))
            .env("QB_READ_CACHE_DIR", self.0.join("read-cache"));
        command
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Process {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Process {
    fn new(mut command: Command) -> Self {
        let mut child = command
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

    async fn send(&mut self, body: Value) {
        self.input
            .write_all(format!("{body}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn receive(&mut self) -> Value {
        let mut line = String::new();
        let count = tokio::time::timeout(TIMEOUT, self.output.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(count > 0, "qb closed its stdout");
        serde_json::from_str(&line).unwrap()
    }

    async fn mcp(&mut self, tool: &str, args: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}})).await;
        let response = self.receive().await;
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["isError"], false, "{tool}: {response}");
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn finish(self) {
        let Self {
            mut child,
            input,
            output: _,
        } = self;
        drop(input);
        assert!(
            tokio::time::timeout(TIMEOUT, child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

async fn json_response(request: reqwest::RequestBuilder, expected: u16) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status.as_u16(), expected, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn registration(id: &str, path: &Path, frequency: &str) -> Value {
    json!({"id":id,"name":id,"market":"US","path":path,"adapter":"standard",
           "frequency":frequency,"timezone":"UTC","currency":"USD","adjustment":"raw"})
}

#[tokio::test]
async fn single_file_research_runs_and_replays_native_weekly_and_resampled_minute_bars() {
    let workspace = Workspace::new();
    let weekly = workspace.0.join("BRK.B.parquet");
    let minute = workspace.0.join("BRK.B.csv");
    fs::write(workspace.0.join("00-neighbor.parquet"), "invalid parquet").unwrap();
    fs::write(workspace.0.join("00-neighbor.csv"), "invalid,csv").unwrap();

    let weekly_days = [19_730, 19_737, 19_744, 19_751]; // Four Mondays starting 2024-01-08.
    let opens = [100.0, 110.0, 120.0, 130.0];
    let prices = |offset| Float64Array::from_iter_values(opens.map(|open| open + offset));
    let batch = RecordBatch::try_from_iter([
        (
            "ts",
            std::sync::Arc::new(Date32Array::from(weekly_days.to_vec())) as arrow_array::ArrayRef,
        ),
        ("open", std::sync::Arc::new(prices(0.0))),
        ("high", std::sync::Arc::new(prices(30.0))),
        ("low", std::sync::Arc::new(prices(-1.0))),
        ("close", std::sync::Arc::new(prices(28.0))),
        (
            "volume",
            std::sync::Arc::new(Float64Array::from(vec![1000.0; 4])),
        ),
    ])
    .unwrap();
    let mut writer =
        ArrowWriter::try_new(fs::File::create(&weekly).unwrap(), batch.schema(), None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();

    let minute_dates = ["2024-03-08", "2024-03-11", "2024-03-12", "2024-03-13"];
    let mut csv = String::from("ts,open,high,low,close,volume\n");
    for ((date, open), session_start) in minute_dates
        .into_iter()
        .zip(opens)
        .zip([870, 810, 810, 810])
    {
        // Surround each regular session with sentinel bars to check both edges and the DST shift.
        for index in -1..=26 {
            use std::fmt::Write;
            let at = session_start + index * 15;
            let hour = at / 60;
            let minute = at % 60;
            let price = if (0..26).contains(&index) {
                open + f64::from(index)
            } else {
                999.0
            };
            writeln!(
                &mut csv,
                "{date}T{hour:02}:{minute:02}:00Z,{price},{},{},{},{}",
                price + 2.0,
                price - 1.0,
                price + 1.0,
                10 + index
            )
            .unwrap();
        }
    }
    fs::write(&minute, csv).unwrap();

    let mut daemon = Process::new(workspace.qb(&["serve", "--port", "0", "--exit-on-stdin-eof"]));
    let event = daemon.receive().await;
    assert_eq!(event["event"], "listening");
    let url = |path: &str| format!("http://127.0.0.1:{}{path}", event["port"]);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = |path: &str| client.post(url(path));
    json_response(
        post("/api/v1/universes").json(&json!({
            "id":"fixture", "name":"Fixture", "market":"US", "type":"static", "symbols":["US:BRK.B"]
        })),
        201,
    )
    .await;
    json_response(post("/api/v1/factors").json(&json!({
        "id":"score", "name":"Close", "market":"US", "source":{"type":"dsl","expression":"close"}
    })), 201).await;

    let cases = [
        (
            "weekly",
            &weekly,
            "1w",
            None,
            "1w",
            ["2024-01-08", "2024-01-15", "2024-01-22", "2024-01-29"],
            weekly_days,
            30.0,
            28.0,
            1000.0,
        ),
        (
            "minute",
            &minute,
            "15m",
            Some("1d"),
            "1d",
            minute_dates,
            [19_790, 19_793, 19_794, 19_795],
            27.0,
            26.0,
            585.0,
        ),
    ];
    for (
        source,
        path,
        native,
        target,
        timeframe,
        dates,
        epoch_days,
        high_offset,
        close_offset,
        volume,
    ) in cases
    {
        let mut entry = registration(source, path, native);
        entry["layout"] = json!("per_symbol");
        let report = json_response(post("/api/v1/sources").json(&entry), 201).await;
        assert_eq!(report["description"]["frequency"], native);
        assert_eq!(report["instruments"], 1);
        let catalog=json_response(client.get(url(&format!("/api/v2/sources/{source}/instruments?q=BRK.B"))),200).await;
        assert_eq!(catalog["items"].as_array().unwrap().len(),1,"{catalog}");
        let item=&catalog["items"][0];
        if native=="1w" {assert_eq!(item["frequencies"],json!(["1w"]));}
        assert!(item["exit"].is_null());

        let response = post("/api/v1/panel")
            .json(&json!({
                "source_id":source, "universe_id":"fixture", "timeframe":target,
                "start":dates[0], "end":dates[3], "fields":["open","high","low","close","volume"]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let bytes = response.bytes().await.unwrap();
        let stream = StreamReader::try_new(bytes.as_ref(), None).unwrap();
        assert_eq!(stream.schema().metadata()["timeframe"], timeframe);
        let mut actual = Vec::new();
        for batch in stream {
            let batch = batch.unwrap();
            let days = batch
                .column_by_name("ts")
                .unwrap()
                .as_primitive::<Date32Type>();
            let symbols = batch
                .column_by_name("symbol")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for row in 0..batch.num_rows() {
                let price = |field| {
                    batch
                        .column_by_name(field)
                        .unwrap()
                        .as_primitive::<Float64Type>()
                        .value(row)
                };
                assert_eq!(symbols.value(row), "US:BRK.B");
                actual.push((
                    days.value(row),
                    price("open"),
                    price("high"),
                    price("low"),
                    price("close"),
                    price("volume"),
                ));
            }
        }
        assert_eq!(
            actual,
            epoch_days
                .into_iter()
                .zip(opens)
                .map(|(day, open)| {
                    (
                        day,
                        open,
                        open + high_offset,
                        open - 1.0,
                        open + close_offset,
                        volume,
                    )
                })
                .collect::<Vec<_>>(),
            "{source}"
        );

        let mut request = json!({
            "source_id":source, "universe_id":"fixture", "benchmark":"US:BRK.B",
            "window":{"in_sample":[dates[0], dates[3]]},
            "strategy":{"id":"top","name":"Top","signals":[{"factor_id":"score","weight":1.0}],
                "execution_overrides":{"fill_price":"next_open"},
                "portfolio":{"direction":"long_only","weighting":"equal","rebalance":"daily","selection":{"type":"top_n","n":1}}}
        });
        if let Some(target) = target {
            request["timeframe"] = json!(target);
        }
        let run = json_response(post("/api/v1/runs").json(&request), 201).await;
        assert_eq!(run["timeframe"], timeframe);
        let run_path = format!("/api/v1/runs/{}", run["run_id"].as_str().unwrap());
        let trades = json_response(client.get(url(&format!("{run_path}/trades"))), 200).await;
        let first = &trades[0];
        assert_eq!(first["symbol"], "US:BRK.B");
        assert_eq!(first["segment"]["segment_id"],item["segment_id"]);
        assert_eq!(first["side"], "buy");
        assert_eq!(first["date"], dates[1]);
        assert_eq!(first["price"], opens[1]);
        let replay = json_response(post(&format!("{run_path}/replay")).json(&json!({})), 201).await;
        assert_eq!(replay["reproduced"], true, "{replay}");
        assert_eq!(replay["evidence_verified"], true, "{replay}");
    }
    daemon.finish().await;
}

#[tokio::test]
async fn single_file_native_frequencies_through_cli_api_and_mcp() {
    let workspace = Workspace::new();
    let root = &workspace.0;
    let weekly = root.join("weekly");
    let minute = root.join("minute");
    for folder in [&weekly, &minute] {
        fs::create_dir(folder).unwrap();
        fs::write(folder.join("00-neighbor.csv"), "deliberately,invalid\n").unwrap();
        fs::write(
            folder.join("other.csv"),
            "symbol,ts,open,high,low,close,volume\nUS:NEIGHBOR,2024-01-08,1,1,1,1,1\n",
        )
        .unwrap();
    }
    let weekly = weekly.join("BRK.B.csv");
    fs::write(&weekly,
        "ts,open,high,low,close,volume\n2024-01-08,100,104,98,102,30\n2024-01-15,102,105,99,103,40\n").unwrap();
    let minute = minute.join("BRK.B.csv");
    fs::write(&minute,
        "ts,open,high,low,close,volume\n2024-01-08T14:30:00Z,10,14,8,12,30\n2024-01-08T14:45:00Z,12,15,9,13,40\n").unwrap();

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut daemon = Process::new(workspace.qb(&[
        "serve",
        "--port",
        "0",
        "--alpaca-stdin",
        "--exit-on-stdin-eof",
    ]));
    let event = daemon.receive().await;
    assert_eq!(event["event"], "listening");
    let base = format!("http://127.0.0.1:{}", event["port"]);
    let url = |path: &str| format!("{base}{path}");
    let mut mcp = Process::new(workspace.qb(&["mcp", "--engine-url", &base]));

    // Exercise a real anonymous pipe and a rejected control frame. Invalid
    // settings prevent upstream I/O even if the pipe reaches the parser.
    daemon
        .send(
            json!({"op":"connect","source_id":"sample","key_id":"fake-id",
                       "secret_key":"fake-secret","settings":{"since":"1900-01-01"}}),
        )
        .await;
    assert_eq!(
        daemon.receive().await,
        json!({"event":"alpaca_control","ok":false})
    );
    daemon
        .send(json!({"op":"disconnect","source_id":"sample"}))
        .await;
    assert_eq!(
        daemon.receive().await,
        json!({"event":"alpaca_control","ok":false})
    );
    let catalog = mcp.mcp("alpaca_curated", json!({})).await;
    assert_eq!(catalog[0]["name"], "热门美股 50");
    assert_eq!(catalog[0]["symbols"].as_array().unwrap().len(), 50);
    assert_eq!(catalog[0]["symbols"][8], "BRK.B");
    assert_eq!(catalog[1]["name"], "全球大类资产 ETF");
    assert_eq!(catalog[1]["symbols"].as_array().unwrap().len(), 12);
    assert_eq!(mcp.mcp("alpaca_status", json!({})).await, json!([]));

    for (frequency, path, stem) in [("1w", &weekly, "week"), ("15m", &minute, "minute")] {
        let probe = json_response(
            client
                .post(url("/api/v1/sources/probe"))
                .json(&json!({"path":path})),
            200,
        )
        .await;
        assert_eq!(probe["time"]["frequency_guess"], frequency, "{probe}");
        let cli_id = format!("cli_{stem}");
        let result = workspace
            .qb(&[
                "source",
                "register",
                &cli_id,
                "--name",
                &cli_id,
                "--market",
                "US",
                "--frequency",
                frequency,
                "--timezone",
                "UTC",
                "--currency",
                "USD",
                "--adjustment",
                "raw",
                "--adapter",
                "standard",
                "--arg",
                "layout=per_symbol",
            ])
            .arg("--path")
            .arg(path)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result = workspace
            .qb(&["source", "test", &cli_id, "--symbols", "US:BRK.B", "--json"])
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let validated: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(validated["ok"], true);
        assert_eq!(validated["instruments"], 1);

        let api_id = format!("http_{stem}");
        let mut body = registration(&api_id, path, frequency);
        body["layout"] = json!("per_symbol");
        let report = json_response(client.post(url("/api/v1/sources")).json(&body), 201).await;
        assert_eq!(report["description"]["frequency"], frequency);
        assert_eq!(report["instruments"], 1);
        let mcp_id = format!("mcp_{stem}");
        let mut body = registration(&mcp_id, path, frequency);
        body["adapter_args"] = json!({"layout":"per_symbol"});
        let report = mcp.mcp("register_source", body).await;
        assert_eq!(report["description"]["frequency"], frequency);
        assert_eq!(report["instruments"], 1);
        let instruments = mcp
            .mcp("list_instruments", json!({"source_id":mcp_id}))
            .await;
        assert_eq!(instruments.as_array().unwrap().len(), 1);
        assert_eq!(instruments[0]["id"], "US:BRK.B");
        assert_eq!(
            mcp.mcp(
                "validate_source",
                json!({"source_id":mcp_id,"symbols":["US:BRK.B"]})
            )
            .await["ok"],
            true
        );
        for source in [&api_id, &mcp_id] {
            let chart = json_response(
                client.get(url(&format!("/api/v1/chart/US:BRK.B?source={source}"))),
                200,
            )
            .await;
            assert_eq!(chart["frequency"], frequency);
            assert_eq!(chart["candles"].as_array().unwrap().len(), 2);
            let response = client.post(url("/api/v1/bars")).json(&json!({
                "source_id":source, "symbols":["US:BRK.B"], "start":"2024-01-01", "end":"2024-01-19"
            })).send().await.unwrap();
            assert_eq!(response.status().as_u16(), 200);
            let bytes = response.bytes().await.unwrap();
            let stream = StreamReader::try_new(bytes.as_ref(), None).unwrap();
            assert_eq!(stream.schema().metadata()["frequency"], frequency);
            assert_eq!(
                stream.map(|batch| batch.unwrap().num_rows()).sum::<usize>(),
                2
            );
        }
    }
    let invalid = json_response(
        client.get(url("/api/v1/chart/US:BRK.B?source=mcp_week&timeframe=1d")),
        400,
    )
    .await;
    assert_eq!(invalid["error_code"], "timeframe_finer_than_source");
    mcp.finish().await;
    daemon.finish().await;
    assert!(
        !fs::read_to_string(root.join("global.toml"))
            .unwrap()
            .contains("fake-secret")
    );
}
