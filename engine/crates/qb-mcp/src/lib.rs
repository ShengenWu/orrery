use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const GUIDE_DATA_FORMAT: &str = include_str!("../../../../docs/guides/data-format.md");
const GUIDE_WRITE_ADAPTER: &str = include_str!("../../../../docs/guides/write-adapter.md");
const GUIDE_REGISTER_SOURCE: &str = include_str!("../../../../docs/guides/register-source.md");

const GUIDES: [(&str, &str, &str); 3] = [
    ("qb://guides/data-format", "标准数据格式", GUIDE_DATA_FORMAT),
    ("qb://guides/write-adapter", "编写 Rust 数据适配器", GUIDE_WRITE_ADAPTER),
    ("qb://guides/register-source", "注册数据源和标的池", GUIDE_REGISTER_SOURCE),
];

const INSTRUCTIONS: &str = "quant-bench: agent-native quant research. Data is registered once (sources + universes, read in place through adapters); factors and strategies never bind data: pick universe_id / source_id / window when evaluating or backtesting. Before touching data registration read qb://guides/register-source; for raw data that is not in the standard format read qb://guides/write-adapter (never convert and store a second copy).";

/// Run a lightweight MCP JSON-RPC 2.0 stdio server proxying to a running quant-bench-engine HTTP server.
pub async fn run_stdio_mcp(base_url: String) -> Result<()> {
    let client = reqwest::Client::new();
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(json!({}));
        let ok = |result: Value| Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        let fail = |code: i64, msg: String| Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } }));

        let resp = match method {
            "initialize" => ok(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
                "serverInfo": { "name": "quant-bench-mcp", "version": "0.2.0" },
                "instructions": INSTRUCTIONS
            })),
            "notifications/initialized" => None,
            "tools/list" => ok(json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let result = match dispatch_tool(&client, &base_url, name, args).await {
                    Ok(Value::String(text)) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                    Ok(v) => json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
                        "isError": false
                    }),
                    Err(e) => json!({ "content": [{ "type": "text", "text": format!("Error: {:#}", e) }], "isError": true }),
                };
                ok(result)
            }
            "resources/list" => ok(json!({
                "resources": GUIDES.iter().map(|(uri, name, _)| json!({ "uri": uri, "name": name, "mimeType": "text/markdown" })).collect::<Vec<_>>()
            })),
            "resources/read" => {
                let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                match GUIDES.iter().find(|(u, _, _)| *u == uri) {
                    Some((u, _, text)) => ok(json!({ "contents": [{ "uri": u, "mimeType": "text/markdown", "text": text }] })),
                    None => fail(-32602, format!("unknown resource '{}'", uri)),
                }
            }
            "prompts/list" => ok(json!({ "prompts": prompt_definitions() })),
            "prompts/get" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match get_prompt(name, &args) {
                    Ok(v) => ok(v),
                    Err(e) => fail(-32602, e.to_string()),
                }
            }
            _ => id.clone().map(|req_id| {
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32601, "message": format!("Method not found: {}", method) }
                })
            }),
        };

        if let Some(r) = resp {
            let mut s = serde_json::to_string(&r)?;
            s.push('\n');
            stdout.write_all(s.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

fn prompt_definitions() -> Value {
    json!([
        {
            "name": "register_data_source",
            "description": "把一份原始数据注册为 quant-bench 数据源（判断能否直接用 standard 适配器，否则写 Rust 适配器），并按需建立标的池。",
            "arguments": [
                { "name": "path", "description": "原始数据所在目录", "required": true },
                { "name": "notes", "description": "关于这份数据的补充说明（市场、频率、复权、来源等）", "required": false }
            ]
        },
        {
            "name": "write_adapter",
            "description": "为不是标准格式的原始数据编写、测试并注册一个 Rust 适配器（实时转换，不另存数据）。",
            "arguments": [
                { "name": "path", "description": "原始数据所在目录", "required": true },
                { "name": "adapter_dir", "description": "适配器工程放在哪里", "required": false }
            ]
        },
        {
            "name": "import_research",
            "description": "把一个研究目录里已有的回测结果导入 quant-bench（目标权重交给引擎回放，只有净值的导入净值），不编造没有的数据。",
            "arguments": [
                { "name": "path", "description": "研究目录", "required": true },
                { "name": "notes", "description": "补充说明（样本内外划分、标的池、口径等）", "required": false }
            ]
        }
    ])
}

fn get_prompt(name: &str, args: &Value) -> Result<Value> {
    let arg = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let text = match name {
        "register_data_source" => format!(
            "请把这份数据注册到 quant-bench：`{path}`。{notes}\n\n\
             步骤：\n1. 先用 list_sources 看是否已经注册过同一份数据。\n\
             2. 查看目录里的文件和列（文件组织方式、列名、时间格式、是否复权），对照下面的标准格式判断：已是标准格式就用 adapter=standard；否则按 write_adapter 的流程写 Rust 适配器。不要把数据转换后另存一份。\n\
             3. 用 register_source 注册（会自动抽样校验，失败时按返回的问题逐条修正）。\n\
             4. 需要截面研究时，用 register_universe 建标的池（static / membership / all）。\n\
             5. 最后用 list_sources 确认字段和覆盖范围，并告诉用户数据源 ID、标的数、日期范围和发现的数据质量警告。\n\n---\n\n{reg}\n\n---\n\n{fmt}",
            path = arg("path"),
            notes = arg("notes"),
            reg = GUIDE_REGISTER_SOURCE,
            fmt = GUIDE_DATA_FORMAT
        ),
        "write_adapter" => format!(
            "请为 `{path}` 里的原始数据写一个 quant-bench Rust 适配器{dir}。\n\n\
             步骤：scaffold_adapter 生成工程 → 读原始文件确定格式 → 实现 describe / instruments / read（必须下推）→ test_adapter 跑抽样校验直到 RESULT: PASS → register_source 注册。\n\n---\n\n{guide}\n\n---\n\n{fmt}",
            path = arg("path"),
            dir = if arg("adapter_dir").is_empty() { String::new() } else { format!("，工程放在 `{}`", arg("adapter_dir")) },
            guide = GUIDE_WRITE_ADAPTER,
            fmt = GUIDE_DATA_FORMAT
        ),
        "import_research" => format!(
            "请把研究目录 `{path}` 里的回测结果导入 quant-bench。{notes}\n\n\
             1. 先读目录里的 report.md / protocol.md / run_manifest.json，弄清：标的范围、样本内与样本外（留出段）的日期、成本口径、组合方式（例如每只标的各自 0/1 仓位再等权）。\n\
             2. 找时间序列文件，按优先级选导入方式：\n\
                - 有逐日目标仓位表（date + 每个标的一列）→ `import_run` 的 weights 方式，引擎在已注册数据源上回放，得到净值、交易、成本敏感性和 K 线买卖点。每只 0/1 仓位再等权时用 scale = \"equal\"；不在数据源里的列用 exclude 排除并告诉用户。\n\
                - 只有净值或日收益序列 → equity 方式（日收益设 values = \"returns\"），只重算指标，没有交易。\n\
                - 只有汇总表和图片 → 不导入，告诉用户这个目录没有可导入的时间序列。不要从汇总数字反推或编造净值。\n\
             3. window 用研究自己的划分（训练 + 验证算样本内，留出段算样本外）。研究没有划分时问用户，不要自己定。\n\
             4. name 写清楚策略、变体和种子；report 填研究目录；change_note 写来源和口径。\n\
             5. 导入后对比引擎指标和研究报告里的数字，列出差异并解释原因（成本口径、现金利息、股息税、标的范围等）。引擎目前不计现金利息。",
            path = arg("path"),
            notes = arg("notes"),
        ),
        other => bail!("unknown prompt '{}'", other),
    };
    Ok(json!({ "messages": [{ "role": "user", "content": { "type": "text", "text": text } }] }))
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "get_workspace",
            "description": "Research project overview: default universe, registered sources and universes, per-market primary source, benchmark and execution preset.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "list_sources",
            "description": "List registered data sources with market, frequency, adjustment, fields, coverage (instruments, date range) and adapter errors.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "list_universes",
            "description": "List registered universes (static lists, point-in-time memberships, or all instruments of a source).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "list_instruments",
            "description": "Search a source's instruments by code or name (global ids like US:AAPL), with first/last date.",
            "inputSchema": {
                "type": "object",
                "required": ["source_id"],
                "properties": {
                    "source_id": { "type": "string" },
                    "query": { "type": "string", "description": "Code prefix or part of the name; omit to list from the start" },
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        },
        {
            "name": "validate_source",
            "description": "Re-check a registered source end to end (adapter start, instruments, sample reads, standard-format rules). Use after changing an adapter.",
            "inputSchema": {
                "type": "object",
                "required": ["source_id"],
                "properties": {
                    "source_id": { "type": "string" },
                    "symbols": { "type": "array", "items": { "type": "string" }, "description": "Global ids to sample (default: first, middle, last)" }
                }
            }
        },
        {
            "name": "register_source",
            "description": "Register (or replace) a data source in the machine-wide registry. Raw data is read in place; nothing is copied. Runs a sample check and rolls back if it fails (force=true keeps it). Read qb://guides/register-source first.",
            "inputSchema": {
                "type": "object",
                "required": ["id", "name", "market", "frequency", "timezone", "currency", "adjustment", "path", "adapter"],
                "properties": {
                    "id": { "type": "string", "description": "letters, digits, _ and -" },
                    "name": { "type": "string" },
                    "market": { "type": "string", "enum": ["US", "CN", "HK", "CRYPTO"] },
                    "frequency": { "type": "string", "enum": ["1d", "1h", "5m", "1m"] },
                    "timezone": { "type": "string", "description": "e.g. America/New_York, Asia/Shanghai, UTC" },
                    "currency": { "type": "string" },
                    "adjustment": { "type": "string", "enum": ["raw", "split", "total_return"] },
                    "path": { "type": "string", "description": "Absolute raw data directory" },
                    "adapter": { "type": "string", "description": "`standard`, an adapter executable, or an adapter cargo project directory" },
                    "adapter_args": { "type": "object", "description": "Extra --key value args, e.g. {\"layout\": \"long\"} for standard", "additionalProperties": { "type": "string" } },
                    "force": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "register_universe",
            "description": "Register (or replace) a universe. static: fixed global ids; membership: point-in-time table served by a source's adapter; all: every instrument of a source.",
            "inputSchema": {
                "type": "object",
                "required": ["id", "market", "type"],
                "properties": {
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "market": { "type": "string", "enum": ["US", "CN", "HK", "CRYPTO"] },
                    "type": { "type": "string", "enum": ["static", "membership", "all"] },
                    "symbols": { "type": "array", "items": { "type": "string" } },
                    "source": { "type": "string" },
                    "membership": { "type": "string" }
                }
            }
        },
        {
            "name": "scaffold_adapter",
            "description": "Create a cargo project for a custom Rust data adapter (skeleton + ADAPTER_GUIDE.md). Read qb://guides/write-adapter first.",
            "inputSchema": {
                "type": "object",
                "required": ["dir"],
                "properties": { "dir": { "type": "string" }, "name": { "type": "string" } }
            }
        },
        {
            "name": "test_adapter",
            "description": "Build (if given a cargo project) and run an adapter's self-test against raw data: describe, instruments, sample reads, format rules, timings. Ends with RESULT: PASS or FAIL.",
            "inputSchema": {
                "type": "object",
                "required": ["adapter", "path"],
                "properties": {
                    "adapter": { "type": "string", "description": "Adapter cargo project directory or executable" },
                    "path": { "type": "string", "description": "Raw data directory" },
                    "symbols": { "type": "array", "items": { "type": "string" } },
                    "adapter_args": { "type": "object", "additionalProperties": { "type": "string" } }
                }
            }
        },
        {
            "name": "list_factors",
            "description": "List registered factors. DSL factors carry derived `requires` (fields) and `scope` (time_series / cross_sectional); artifact factors carry `coverage`.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "register_factor",
            "description": "Register a DSL factor ({type: dsl, expression}) or an external CSV artifact factor ({type: artifact, path, date_col, symbol_col, value_col}). Factors never bind data.",
            "inputSchema": {
                "type": "object",
                "required": ["id", "name", "source"],
                "properties": {
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "category": { "type": "string" },
                    "description": { "type": "string" },
                    "source": { "type": "object" }
                }
            }
        },
        {
            "name": "factor_correlation",
            "description": "Correlation between several factors on one universe / source / window: mean daily cross-sectional rank correlation of their values, and correlation of their daily Rank IC series. Dates are sampled every forward_days.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "factor_ids": { "type": "array", "items": { "type": "string" }, "minItems": 2 },
                    "universe_id": { "type": "string" },
                    "source_id": { "type": "string" },
                    "window": { "type": "array", "items": { "type": "string" }, "description": "[start, end] YYYY-MM-DD" },
                    "forward_days": { "type": "integer" }
                },
                "required": ["factor_ids"]
            }
        },
        {
            "name": "evaluate_factor",
            "description": "Single-factor IC, RankIC, ICIR, turnover and quantile CAGR on universe x source x window (defaults: workspace universe, market primary source, all dates).",
            "inputSchema": {
                "type": "object",
                "required": ["factor_id"],
                "properties": {
                    "factor_id": { "type": "string" },
                    "universe_id": { "type": "string" },
                    "source_id": { "type": "string" },
                    "window": { "type": "array", "items": { "type": "string" }, "description": "[start, end] YYYY-MM-DD" },
                    "forward_days": { "type": "integer", "default": 5 },
                    "quantiles": { "type": "integer", "default": 5 }
                }
            }
        },
        {
            "name": "import_run",
            "description": "Import a result computed outside the engine. weights: CSV with `date` + one column per instrument (target weight decided at that close) -> replayed by the engine on a registered source (curve, trades, costs, K-line markers). equity: CSV with `date` + an equity or daily-return column -> metrics recomputed, no trades. Imported runs are marked as imported and their OOS count starts unknown. Read prompt import_research for the workflow.",
            "inputSchema": {
                "type": "object",
                "required": ["name", "window"],
                "properties": {
                    "name": { "type": "string" },
                    "change_note": { "type": "string" },
                    "report": { "type": "string", "description": "Research folder or report this result comes from" },
                    "universe_id": { "type": "string", "description": "Label (and market) of the run" },
                    "source_id": { "type": "string", "description": "Source to replay weights on / take the benchmark from; default the market's primary source" },
                    "window": { "type": "object", "description": "{in_sample: [s,e], out_of_sample: [s,e]} from the research's own split" },
                    "benchmark": { "type": "string" },
                    "weights": { "type": "object", "description": "{path, scale?: number | \"equal\", exclude?: [codes]}" },
                    "equity": { "type": "object", "description": "{path, column, values?: \"equity\" | \"returns\"}" },
                    "execution_overrides": { "type": "object" }
                }
            }
        },
        {
            "name": "run_backtest",
            "description": "Run a strategy on universe x source x window with strict T+1 execution, the market's execution preset (+ strategy overrides), cost sensitivity and OOS snooping tracking. Body: {strategy: StrategySpec, universe_id?, source_id?, window: {in_sample: [s,e], out_of_sample: [s,e]}, benchmark?, cost_sensitivity_bps?}.",
            "inputSchema": {
                "type": "object",
                "required": ["strategy", "window"],
                "properties": {
                    "strategy": { "type": "object", "description": "StrategySpec: id, name, signals [{factor_id, weight}], portfolio, execution_overrides?" },
                    "universe_id": { "type": "string" },
                    "source_id": { "type": "string" },
                    "window": { "type": "object" },
                    "benchmark": { "type": "string", "description": "Global id, default market benchmark (US:SPY)" },
                    "cost_sensitivity_bps": { "type": "array", "items": { "type": "number" } }
                }
            }
        },
        {
            "name": "list_runs",
            "description": "List all backtest runs with their universe, source, window, IS/OOS metrics, benchmark comparison and verdict.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "query_trades",
            "description": "Query trades from a backtest run filtered by symbol/year and sorted by PnL or date.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": {
                    "run_id": { "type": "string" },
                    "symbol": { "type": "string", "description": "Global id, e.g. US:QQQ" },
                    "year": { "type": "integer" },
                    "sort_by": { "type": "string", "enum": ["date", "pnl_asc", "pnl_desc"] },
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        },
        {
            "name": "set_verdict",
            "description": "Record a research verdict (supported / unsupported / insufficient_evidence) for a run.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id", "verdict"],
                "properties": {
                    "run_id": { "type": "string" },
                    "verdict": { "type": "string" },
                    "reason": { "type": "string" }
                }
            }
        },
        {
            "name": "add_annotation",
            "description": "Pin a text annotation onto an instrument's candlestick chart at a specific date.",
            "inputSchema": {
                "type": "object",
                "required": ["symbol", "time", "title"],
                "properties": {
                    "run_id": { "type": "string" },
                    "symbol": { "type": "string", "description": "Global id, e.g. US:QQQ" },
                    "time": { "type": "string" },
                    "severity": { "type": "string", "enum": ["info", "positive", "warning", "critical"] },
                    "title": { "type": "string" },
                    "body": { "type": "string" }
                }
            }
        },
        {
            "name": "ui_get_context",
            "description": "Read the current human viewport context from the macOS app (active tab, run, instrument, source, visible range, selected trade, brushed range).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "ui_focus",
            "description": "Drive the macOS UI to switch tabs, load an instrument/run chart, zoom to a date range, and highlight a trade.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": { "type": "string", "enum": ["factors", "strategies", "chart"], "description": "factors = 因子, strategies = 策略 (run list and run detail), chart = K 线. Data sources live in the app's Settings window, not a tab." },
                    "instrument_id": { "type": "string", "description": "Global id, e.g. US:QQQ" },
                    "source_id": { "type": "string" },
                    "run_id": { "type": "string" },
                    "factor_id": { "type": "string" },
                    "visible_range": { "type": "array", "items": { "type": "string" } },
                    "highlight_trade_id": { "type": "string" },
                    "message": { "type": "string" },
                    "compare_factor_ids": { "type": "array", "items": { "type": "string" }, "description": "Two or more factor ids: opens 因子 with their correlation matrices." },
                    "compare_run_ids": { "type": "array", "items": { "type": "string" }, "description": "Two or more run ids: opens 策略 with the runs side by side." }
                }
            }
        }
    ])
}

/// Run a local command (adapter build / self-test / scaffold) and return its combined output.
async fn run_local(program: std::path::PathBuf, args: Vec<String>, cwd: Option<std::path::PathBuf>) -> Result<(bool, String)> {
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(&program);
        cmd.args(&args);
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        let out = cmd.output().map_err(|e| anyhow!("failed to run {}: {}", program.display(), e))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Ok((out.status.success(), text))
    })
    .await?
}

fn kv_args(v: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::Object(m)) = v {
        for (k, val) in m {
            out.push(format!("--{}", k));
            out.push(val.as_str().map(str::to_string).unwrap_or_else(|| val.to_string()));
        }
    }
    out
}

async fn dispatch_tool(_client: &reqwest::Client, base: &str, name: &str, args: Value) -> Result<Value> {
    // Every engine request made for a tool names the tool, so the engine can tell the app
    // an Agent is working (the app shows its glow while this is going on).
    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(v) = reqwest::header::HeaderValue::from_str(name) {
        headers.insert("x-qb-agent-tool", v);
    }
    let owned = reqwest::Client::builder().default_headers(headers).build()?;
    let client = &owned;
    let url = |path: &str| format!("{}{}", base.trim_end_matches('/'), path);
    let s = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let resp = match name {
        "get_workspace" => client.get(url("/api/v1/workspace")).send().await?,
        "list_sources" => client.get(url("/api/v1/sources")).send().await?,
        "list_universes" => client.get(url("/api/v1/universes")).send().await?,
        "list_instruments" => {
            let mut req = client.get(url(&format!("/api/v1/sources/{}/instruments", s("source_id"))));
            if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                req = req.query(&[("q", q)]);
            }
            req = req.query(&[("limit", args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50).to_string())]);
            req.send().await?
        }
        "validate_source" => {
            client
                .post(url(&format!("/api/v1/sources/{}/validate", s("source_id"))))
                .json(&json!({ "symbols": args.get("symbols") }))
                .send()
                .await?
        }
        "register_source" => {
            let mut body = args.clone();
            if let Some(Value::Object(extra)) = args.get("adapter_args") {
                if let Value::Object(b) = &mut body {
                    b.remove("adapter_args");
                    for (k, v) in extra {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
            let resp = client.post(url("/api/v1/sources")).json(&body).send().await?;
            let status = resp.status();
            let report: Value = resp.json().await?;
            if status.as_u16() == 422 {
                bail!("sample check failed, source not registered:\n{}", serde_json::to_string_pretty(&report)?);
            }
            if !status.is_success() {
                bail!("HTTP {}: {}", status, report);
            }
            return Ok(report);
        }
        "register_universe" => client.post(url("/api/v1/universes")).json(&args).send().await?,
        "scaffold_adapter" => {
            let exe = std::env::current_exe()?;
            let mut a = vec!["source".to_string(), "scaffold".to_string(), s("dir")];
            if !s("name").is_empty() {
                a.push("--name".into());
                a.push(s("name"));
            }
            let (ok, out) = run_local(exe, a, None).await?;
            if !ok {
                bail!("{}", out);
            }
            return Ok(Value::String(out));
        }
        "test_adapter" => {
            let adapter = std::path::PathBuf::from(s("adapter"));
            let exe = if adapter.is_dir() {
                let (ok, out) = run_local("cargo".into(), vec!["build".into(), "--release".into()], Some(adapter.clone())).await?;
                if !ok {
                    bail!("cargo build --release failed:\n{}", out);
                }
                let manifest = std::fs::read_to_string(adapter.join("Cargo.toml"))?;
                let pkg = manifest
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("name").map(|r| r.trim_start_matches([' ', '=']).trim().trim_matches('"').to_string()))
                    .ok_or_else(|| anyhow!("no package name in {}/Cargo.toml", adapter.display()))?;
                adapter.join("target/release").join(pkg)
            } else {
                adapter
            };
            let mut a = vec!["test".to_string(), "--path".to_string(), s("path")];
            if let Some(Value::Array(list)) = args.get("symbols") {
                a.push("--symbols".into());
                a.push(list.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(","));
            }
            a.extend(kv_args(args.get("adapter_args")));
            let (_, out) = run_local(exe, a, None).await?;
            return Ok(Value::String(out));
        }
        "list_factors" => client.get(url("/api/v1/factors")).send().await?,
        "register_factor" => client.post(url("/api/v1/factors")).json(&args).send().await?,
        "factor_correlation" => client.post(url("/api/v1/factors/correlation")).json(&args).send().await?,
        "evaluate_factor" => {
            client
                .post(url(&format!("/api/v1/factors/{}/evaluate", s("factor_id"))))
                .json(&args)
                .send()
                .await?
        }
        "run_backtest" => client.post(url("/api/v1/runs")).json(&args).send().await?,
        "import_run" => {
            let mut body = args.clone();
            if body.get("created_by").is_none() {
                body["created_by"] = json!("import:agent");
            }
            client.post(url("/api/v1/runs/import")).json(&body).send().await?
        }
        "list_runs" => client.get(url("/api/v1/runs")).send().await?,
        "query_trades" => {
            let mut req = client.get(url(&format!("/api/v1/runs/{}/trades", s("run_id"))));
            if let Some(v) = args.get("symbol").and_then(|v| v.as_str()) {
                req = req.query(&[("symbol", v)]);
            }
            if let Some(y) = args.get("year").and_then(|v| v.as_i64()) {
                req = req.query(&[("year", y.to_string())]);
            }
            if let Some(sb) = args.get("sort_by").and_then(|v| v.as_str()) {
                req = req.query(&[("sort_by", sb)]);
            }
            if let Some(lim) = args.get("limit").and_then(|v| v.as_u64()) {
                req = req.query(&[("limit", lim.to_string())]);
            }
            req.send().await?
        }
        "set_verdict" => client.patch(url(&format!("/api/v1/runs/{}/verdict", s("run_id")))).json(&args).send().await?,
        "add_annotation" => client.post(url("/api/v1/annotations")).json(&args).send().await?,
        "ui_get_context" => client.get(url("/api/v1/ui/context")).send().await?,
        "ui_focus" => client.post(url("/api/v1/ui/focus")).json(&args).send().await?,
        _ => bail!("unknown tool '{}'", name),
    };
    let status = resp.status();
    let body: Value = resp.json().await?;
    if !status.is_success() {
        bail!("HTTP {}: {}", status, body.get("error").cloned().unwrap_or(body));
    }
    Ok(body)
}
