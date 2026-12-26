#![recursion_limit = "256"]
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

const GUIDE_DATA_FORMAT: &str = include_str!("../../../../docs/guides/data-format.md");
const GUIDE_WRITE_ADAPTER: &str = include_str!("../../../../docs/guides/write-adapter.md");
const GUIDE_REGISTER_SOURCE: &str = include_str!("../../../../docs/guides/register-source.md");
const GUIDE_WRITE_STRATEGY: &str = include_str!("../../../../docs/guides/write-strategy.md");
const GUIDE_WRITE_STRATEGY_EN: &str = include_str!("../../../../docs/guides/write-strategy.en.md");
const FACTOR_DSL_URI: &str = "qb://guides/factor-dsl";
const GUIDE_PREFIX: &str = "qb://guides/";

const GUIDES: [(&str, &str, fn() -> String); 6] = [
    ("qb://guides/data-format", "标准数据格式", || GUIDE_DATA_FORMAT.into()),
    ("qb://guides/write-adapter", "编写 Rust 与 Python 数据适配器", || GUIDE_WRITE_ADAPTER.into()),
    ("qb://guides/register-source", "注册数据源和标的池", || GUIDE_REGISTER_SOURCE.into()),
    (FACTOR_DSL_URI, "因子 DSL", qb_dsl::factor_dsl_guide),
    ("qb://guides/write-strategy", "编写 Python 策略子进程", || GUIDE_WRITE_STRATEGY.into()),
    ("qb://guides/write-strategy.en", "Write a Python strategy subprocess", || GUIDE_WRITE_STRATEGY_EN.into()),
];

const INSTRUCTIONS: &str = "Orrery supports agent-native quantitative research. Create a hypothesis before evaluating a factor or running a backtest, and pass its ID as hypothesis_id. Each new hypothesis includes one out-of-sample access by default. Further access requires human approval. Register sources and universes once, and use adapters to read data in place. Choose universe_id, source_id and window when evaluating or backtesting. Read qb://guides/register-source before registering data. For raw data outside the standard format, read qb://guides/write-adapter and use an adapter to read the original data.";

/// Run a lightweight MCP JSON-RPC 2.0 stdio server proxying to a running quant-bench-engine HTTP server.
pub async fn run_stdio_mcp(base_url: String) -> Result<()> {
    run_stdio_mcp_with_resolver(|| std::future::ready(Ok(base_url.clone()))).await
}

/// Resolve the HTTP engine when first needed and after a connection failure.
pub async fn run_stdio_mcp_with_resolver<F, Fut>(resolve: F) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<String>>,
{
    run_mcp(tokio::io::stdin(), tokio::io::stdout(), &resolve).await
}

/// Follow the App pointer for the lifetime of the stdio session.
pub async fn run_stdio_mcp_following_app<F, Fut>(resolve_workspace: F) -> Result<()>
where
    F: Fn(PathBuf) -> Fut,
    Fut: Future<Output = Result<String>>,
{
    let path = std::env::var_os("QB_ACTIVE_WORKSPACE_FILE").filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| {
            home.join("Library/Application Support/quant-bench/active-workspace.json")
        }))
        .context("无法定位 Orrery 活跃工作区指针文件，请设置 QB_ACTIVE_WORKSPACE_FILE")?;
    let resolve_workspace = &resolve_workspace;
    run_mcp_with_target(tokio::io::stdin(), tokio::io::stdout(), Some(&path), &|workspace: Option<PathBuf>| async move {
        resolve_workspace(workspace.context("缺少 Orrery 活跃工作区路径")?).await
    }).await
}

#[derive(PartialEq)]
enum AppTarget {
    Workspace(PathBuf),
    EngineUrl(String),
}

impl AppTarget {
    fn read(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                bail!("Orrery 尚未打开工作区；请先在 App 中打开，或改用 --workspace");
            }
            Err(error) => return Err(error).with_context(|| format!("无法读取 Orrery 活跃工作区指针 {}", path.display())),
        };
        let pointer: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("Orrery 活跃工作区指针 JSON 损坏：{}", path.display()))?;
        let fields = pointer.as_object().filter(|fields| fields.len() == 2 && fields.get("version").and_then(Value::as_u64) == Some(1));
        if let Some(fields) = fields {
            if let Some(workspace) = fields.get("workspace").and_then(Value::as_str)
                && Path::new(workspace).is_absolute() && !workspace.contains('\0')
            {
                return Ok(Self::Workspace(workspace.into()));
            }
            if let Some(engine_url) = fields.get("engine_url").and_then(Value::as_str)
                && reqwest::Url::parse(engine_url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https") && url.has_host()
                })
            {
                return Ok(Self::EngineUrl(engine_url.into()));
            }
        }
        bail!("Orrery 活跃工作区指针格式非法：{}（需要 version: 1 和一个绝对 workspace 路径或有效的 HTTP(S) engine_url）", path.display())
    }
}

fn engine_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?)
}

async fn run_mcp<F, Fut>(
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
    resolve: &F,
) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<String>>,
{
    run_mcp_with_target(input, output, None, &|_| resolve()).await
}

async fn run_mcp_with_target<F, Fut>(
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    app_pointer: Option<&Path>,
    resolve_workspace: &F,
) -> Result<()>
where
    F: Fn(Option<PathBuf>) -> Fut,
    Fut: Future<Output = Result<String>>,
{
    let client = engine_client()?;
    let mut cached_url = None;
    let mut target = None;
    let mut lines = BufReader::new(input).lines();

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
                "serverInfo": { "name": "quant-bench-mcp", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS
            })),
            "notifications/initialized" => None,
            "tools/list" => ok(json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let call = async {
                    if is_offline_tool(name) {
                        return dispatch_tool(&client, "", name, args).await;
                    }
                    if let Some(path) = app_pointer {
                        let current = AppTarget::read(path);
                        if current.as_ref().ok() != target.as_ref() {
                            cached_url = None;
                        }
                        target = Some(current?);
                    }
                    let resolve = || async {
                        match &target {
                            Some(AppTarget::EngineUrl(url)) => Ok(url.clone()),
                            Some(AppTarget::Workspace(path)) => resolve_workspace(Some(path.clone())).await,
                            None => resolve_workspace(None).await,
                        }
                    };
                    dispatch_with_resolver(&client, &mut cached_url, &resolve, name, args).await
                }.await;
                let result = match call {
                    Ok(Value::String(text)) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                    Ok(v) => {
                        let mut content = vec![json!({
                            "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default()
                        })];
                        if v.as_array().is_some_and(Vec::is_empty)
                            && let Some(object) = list_object(name)
                        {
                            let workspace = match cached_url.as_deref() {
                                Some(base) => dispatch_tool(&client, base, "get_workspace", json!({})).await.ok(),
                                None => None,
                            };
                            let workspace_name = workspace.as_ref()
                                .and_then(|workspace| workspace["name"].as_str())
                                .filter(|name| !name.trim().is_empty());
                            let text = match workspace_name {
                                Some(name) => format!("当前工作区「{name}」里还没有 {object}。"),
                                None => format!("当前工作区里还没有 {object}。"),
                            };
                            content.push(json!({"type": "text", "text": text}));
                        }
                        json!({"content": content, "isError": false})
                    }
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
                    Some((u, _, guide)) => ok(json!({ "contents": [{ "uri": u, "mimeType": "text/markdown", "text": guide() }] })),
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
            output.write_all(s.as_bytes()).await?;
            output.flush().await?;
        }
    }
    Ok(())
}

fn is_offline_tool(name: &str) -> bool {
    matches!(name, "get_guide" | "scaffold_adapter")
}

async fn dispatch_with_resolver<F, Fut>(
    client: &reqwest::Client,
    cached_url: &mut Option<String>,
    resolve: &F,
    name: &str,
    args: Value,
) -> Result<Value>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<String>>,
{
    if is_offline_tool(name) {
        return dispatch_tool(client, "", name, args).await;
    }
    if cached_url.is_none() {
        *cached_url = Some(resolve().await.context("could not locate the Orrery engine")?);
    }
    let base = cached_url.as_deref().unwrap();
    let result = dispatch_tool(client, base, name, args.clone()).await;
    let Err(error) = result else { return result };
    if !is_connect_error(&error) {
        return Err(error);
    }

    let previous = cached_url.take().unwrap();
    let current = resolve().await.context("lost connection to the Orrery engine and could not locate it again")?;
    if current == previous {
        return Err(error).context("could not connect to the Orrery engine at its current address");
    }
    let result = dispatch_tool(client, &current, name, args).await;
    if !result.as_ref().is_err_and(|error| is_connect_error(error)) {
        *cached_url = Some(current);
    }
    result.context("tool call to the Orrery engine at its new address failed")
}

fn is_connect_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<reqwest::Error>()
        .is_some_and(|error| error.is_connect() && !error.is_timeout()))
}

fn prompt_definitions() -> Value {
    json!([
        {
            "name": "register_data_source",
            "description": "把一份原始数据注册为 Orrery 数据源（判断能否直接用 standard 适配器，否则写 Rust 适配器），并按需建立标的池。",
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
            "description": "把一个研究目录里已有的回测结果导入 Orrery（目标权重交给引擎回放，只有净值的导入净值），不编造没有的数据。",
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
            "请把这份数据注册到 Orrery：`{path}`。{notes}\n\n\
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
            "请为 `{path}` 里的原始数据写一个 Orrery Rust 适配器{dir}。\n\n\
             步骤：scaffold_adapter 生成工程 → 读原始文件确定格式 → 实现 describe / instruments / read（必须下推）→ test_adapter 跑抽样校验直到 RESULT: PASS → register_source 注册。\n\n---\n\n{guide}\n\n---\n\n{fmt}",
            path = arg("path"),
            dir = if arg("adapter_dir").is_empty() { String::new() } else { format!("，工程放在 `{}`", arg("adapter_dir")) },
            guide = GUIDE_WRITE_ADAPTER,
            fmt = GUIDE_DATA_FORMAT
        ),
        "import_research" => format!(
            "请把研究目录 `{path}` 里的回测结果导入 Orrery。{notes}\n\n\
             1. 先读目录里的 report.md / protocol.md / run_manifest.json，弄清：标的范围、样本内与样本外（留出段）的日期、成本口径、组合方式（例如每只标的各自 0/1 仓位再等权）。\n\
             2. 找时间序列文件，按优先级选导入方式：\n\
                - 有逐日目标仓位表（date + 每个标的一列）→ `import_run` 的 weights 方式，引擎在已注册数据源上回放，得到净值、交易、成本敏感性和 K 线买卖点。每只 0/1 仓位再等权时用 scale = \"equal\"；不在数据源里的列用 exclude 排除并告诉用户。\n\
                - 只有净值或日收益序列 → equity 方式（日收益设 values = \"returns\"），只重算指标，没有交易。\n\
                - 只有汇总表和图片 → 不导入，告诉用户这个目录没有可导入的时间序列。不要从汇总数字反推或编造净值。\n\
             3. window 用研究自己的划分（训练 + 验证算样本内，留出段算样本外）。研究没有划分时问用户，不要自己定。\n\
             4. name 写清楚策略、变体和种子；report 填研究目录；change_note 写来源和口径。\n\
             5. 导入后对比引擎指标和研究报告里的数字，列出差异并解释原因（成本口径、现金利息、股息税、标的范围等）。",
            path = arg("path"),
            notes = arg("notes"),
        ),
        other => bail!("unknown prompt '{}'", other),
    };
    Ok(json!({ "messages": [{ "role": "user", "content": { "type": "text", "text": text } }] }))
}

fn tool_definitions() -> Value {
    let label_kind = json!({ "type": "string", "enum": ["factor", "run"] });
    let label_filters = json!({
        "tag": { "type": "string", "description": "Match this tag case-insensitively." },
        "include_archived": { "type": "boolean", "default": false }
    });
    let mut label_list_properties = label_filters.clone();
    label_list_properties["kind"] = label_kind.clone();
    let exported = qb_schema::export_all_schemas();
    let mut correlation_input_schema = mcp_input_schema(&exported, "FactorCorrelationRequest", &[]);
    correlation_input_schema["properties"]["factor_ids"]["minItems"] = json!(2);
    correlation_input_schema["properties"]["include_series"] = series_option(
        "Return full dated series if present. By default, dated series use point counts. The factor correlation matrices and mean Rank IC are always returned.",
    );
    let mut eval_input_schema = mcp_input_schema(&exported, "FactorEvalRequest", &[]);
    eval_input_schema["required"] = json!(["factor_id", "hypothesis_id"]);
    eval_input_schema["properties"]["factor_id"] = json!({ "type": "string" });
    eval_input_schema["properties"]["hypothesis_id"]["description"] =
        json!("ID of an open hypothesis. Use create_hypothesis before the first trial.");
    eval_input_schema["properties"]["include_series"] = series_option(
        "Return full dated series. By default, ic_series is {points: count} and each quantile curve retains its quantile and label with points set to the count.",
    );
    let mut horizons_input_schema = eval_input_schema.clone();
    let horizon_properties = horizons_input_schema["properties"].as_object_mut().unwrap();
    horizon_properties.remove("forward_days");
    horizon_properties["include_series"] = series_option(
        "Return full dated series. By default, each horizon's ic_series and rank_ic_series are {points: count} and each quantile curve retains its quantile and label with points set to the count.",
    );
    horizon_properties.insert("horizons".into(), json!({
        "type": "array", "minItems": 1, "default": [1, 5, 10, 20],
        "items": { "type": "integer", "minimum": 1, "maximum": 60 },
        "description": "Up to four distinct holding periods in bars; duplicates are removed."
    }));
    horizon_properties.insert("primary_horizon".into(), json!({
        "type": "integer", "minimum": 1, "maximum": 60, "default": 5,
        "description": "Holding period in horizons to record as the research trial."
    }));
    let timeframes = &eval_input_schema["properties"]["timeframe"]["enum"];
    let source_frequencies = json!(["1w", "1d", "4h", "1h", "15m", "5m", "1m", "events"]);
    let mut classic_try_schema = eval_input_schema.clone();
    classic_try_schema["required"] = json!(["library", "id", "hypothesis_id"]);
    let classic_try_properties = classic_try_schema["properties"].as_object_mut().unwrap();
    classic_try_properties.remove("factor_id");
    classic_try_properties.insert("library".into(), json!({"type": "string"}));
    classic_try_properties.insert("id".into(), json!({"type": "string"}));
    let factor_input_schema = mcp_input_schema(&exported, "FactorSpec", &["requires", "scope", "coverage"]);
    let mut backtest_input_schema = mcp_input_schema(&exported, "BacktestRequest", &[]);
    backtest_input_schema["properties"]["hypothesis_id"]["description"] = json!("ID of an open hypothesis. Use create_hypothesis before the first trial.");
    backtest_input_schema["required"].as_array_mut().unwrap().push(json!("hypothesis_id"));
    let mut sweep_input_schema = mcp_input_schema(&exported, "CreateSweepRequest", &[]);
    sweep_input_schema["properties"]["base"] = backtest_input_schema.clone();
    sweep_input_schema["properties"]["max_combinations"]["minimum"] = json!(1);
    sweep_input_schema["properties"]["max_combinations"]["maximum"] =
        json!(qb_schema::DEFAULT_SWEEP_MAX_COMBOS);
    let sweep_id_schema = json!({
        "type": "object",
        "required": ["sweep_id"],
        "properties": { "sweep_id": { "type": "string" } },
    });
    let import_input_schema = mcp_input_schema(&exported, "ImportRunRequest", &[]);
    let create_hypothesis_schema = mcp_input_schema(&exported, "CreateHypothesisRequest", &[]);
    let hypothesis_id_schema = json!({ "type": "string", "description": "ID of the hypothesis." });
    let mut create_finding_schema = mcp_input_schema(&exported, "CreateFindingRequest", &[]);
    create_finding_schema["properties"]["hypothesis_id"] = hypothesis_id_schema.clone();
    create_finding_schema["required"].as_array_mut().unwrap().push(json!("hypothesis_id"));

    let source_tool = json!({
        "name": "register_source",
        "description": "Register (or replace) a data source in the machine-wide registry. Raw data is read in place; nothing is copied. Runs a sample check and rolls back if it fails (force=true keeps it). Read qb://guides/register-source first.",
        "inputSchema": {
            "type": "object",
            "required": ["id", "name", "market", "timezone", "currency", "adjustment", "path", "adapter"],
            "properties": {
                "id": { "type": "string", "description": "letters, digits, _ and -" },
                "name": { "type": "string" },
                "market": { "type": "string", "enum": ["US", "CN", "HK", "CRYPTO"] },
                "frequency": { "type": "string", "enum": source_frequencies, "description": "Required for bars. For events, omit it or use events." },
                "kind": { "type": "string", "enum": ["bars", "events"], "default": "bars" },
                "delay": { "type": "string", "description": "Event availability delay, e.g. 30m or 1d. Applies to kind=events." },
                "ffill_max_age": { "type": "string", "description": "Maximum forward-fill age for events, e.g. 5d." },
                "field_aggregations": { "type": "object", "description": "Aggregation by field.", "additionalProperties": {
                    "type": "string", "enum": ["last", "first", "sum", "mean", "max", "min"]
                } },
                "bars_per_year": { "type": "object", "description": "Positive annualization overrides keyed by timeframe (4h, 1d, 1w).",
                    "propertyNames": { "enum": timeframes }, "additionalProperties": { "type": "number", "exclusiveMinimum": 0 }
                },
                "timezone": { "type": "string", "description": "e.g. America/New_York, Asia/Shanghai, UTC" },
                "currency": { "type": "string" },
                "adjustment": { "type": "string", "enum": ["raw", "split", "total_return"] },
                "path": { "type": "string", "description": "Absolute raw data directory or a single standard CSV/Parquet file" },
                "adapter": { "type": "string", "description": "`standard`, an adapter executable, or an adapter cargo project directory" },
                "adapter_args": { "type": "object", "description": "Extra --key value args, e.g. {\"layout\": \"long\"} for standard", "additionalProperties": { "type": "string" } },
                "force": { "type": "boolean", "default": false }
            }
        }
    });

    let mut tools = json!([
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
                    "segments": { "type": "boolean", "description": "Return snapshot-bound security segments" },
                    "segment_id":{"type":"string","description":"Select one segment for candles"},
                    "gap_symbol":{"type":"string","description":"Return gaps for a literal symbol"},
                    "snapshot":{"type":"string"},
                    "cursor":{"type":"string"},
                    "timeframe":{"type":"string"},
                    "factor_id":{"type":"string"},
                    "run_id":{"type":"string"},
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
        source_tool,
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
            "description": "List registered factors, excluding archived factors by default. Archiving does not affect DSR trial counts. DSL factors carry derived `requires` (fields) and `scope` (time_series / cross_sectional); artifact factors carry `coverage`.",
            "inputSchema": { "type": "object", "properties": label_filters.clone() }
        },
        {
            "name": "register_factor",
            "description": "Register a DSL factor ({type: \"dsl\", expression}) or a Parquet/CSV artifact ({type: \"artifact\", path, date_col?, symbol_col?, value_col?}). Set parent_factor_id when deriving it from a registered factor. Factors never bind data. 写公式前先读 qb://guides/factor-dsl Set created_by to your own name (for example \"Claude\" or \"Codex\"); it defaults to \"Agent\".",
            "inputSchema": factor_input_schema
        },
        {
            "name": "validate_factor",
            "description": "Validate a DSL expression and optionally check the required fields against a registered data source. Returns ok=false with a diagnostic for an invalid expression.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "required": ["expression"], "properties": {
                "expression": { "type": "string" },
                "source_id": { "type": "string" }
            } }
        },
        {
            "name": "factor_correlation",
            "description": "Correlation between several factors on one universe / source / window: mean daily cross-sectional rank correlation of their values, and correlation of their daily Rank IC series. Dates are sampled every forward_days.",
            "inputSchema": correlation_input_schema
        },
        {
            "name": "evaluate_factor",
            "description": "Single-factor IC, RankIC, ICIR, turnover and quantile CAGR on universe x source x window (defaults: workspace universe, market primary source, all dates).",
            "inputSchema": eval_input_schema
        },
        {
            "name": "import_run",
            "description": "Import a result computed outside the engine. weights: CSV with `date` + one column per instrument (target weight decided at that close) -> replayed by the engine on a registered source (curve, trades, costs, K-line markers). equity: CSV with `date` + an equity or daily-return column -> metrics recomputed, no trades. `window.out_of_sample` may be omitted for single-window runs. Read prompt import_research for the workflow. Set created_by to your own name (for example \"Claude\" or \"Codex\"); it defaults to \"Agent\".",
            "inputSchema": import_input_schema
        },
        {
            "name": "run_backtest",
            "description": "Run a strategy on universe x source x window with strict T+1 execution and an optional IS/OOS split. An OOS run spends one access from the hypothesis. Each new hypothesis includes one access by default. Further access requires human approval. Set created_by to your own name (for example \"Claude\" or \"Codex\"); it defaults to \"Agent\".",
            "inputSchema": backtest_input_schema
        },
        {
            "name": "list_local_strategies",
            "description": "List workspace-local strategy IDs, descriptions and validation status without starting any strategies.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "list_runs",
            "description": "List backtest runs with their universe, source, window, IS/OOS metrics, benchmark comparison and verdict. Archived runs are excluded by default. Archiving does not affect DSR trial counts.",
            "inputSchema": { "type": "object", "properties": label_filters }
        },
        {
            "name": "list_labels",
            "description": "List factor and run labels, excluding archived items by default. Returns a labels array.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": label_list_properties }
        },
        {
            "name": "set_labels",
            "description": "Replace the tags or change the archive status of a factor or run. Omitted fields keep their current values.",
            "inputSchema": { "type": "object", "required": ["kind", "id"], "properties": {
                "kind": label_kind,
                "id": { "type": "string" },
                "tags": { "type": "array", "items": { "type": "string" } },
                "archived": { "type": "boolean" }
            } }
        },
        {
            "name": "get_run_analytics",
            "description": "Get monthly returns, rolling statistics, benchmark-relative metrics and drawdown durations for a saved run.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "required": ["run_id"], "properties": {
                "run_id": { "type": "string" },
                "segment": { "type": "string", "enum": ["full", "in_sample", "out_of_sample"] },
                "rolling_bars": { "type": "integer", "description": "Rolling window in bars. Omit to use the engine default." }
            } }
        },
        {
            "name": "get_run_evidence",
            "description": "Fetch verified frozen evidence for a saved backtest, including source, universe, per-symbol panel and artifact hashes, and full execution assumptions.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": { "run_id": { "type": "string" } }
            }
        },
        {
            "name": "replay_run",
            "description": "Rebuild a backtest from verified evidence and save a new replay run under the original hypothesis. Agent replays with an out-of-sample window consume its OOS budget. Artifact, Dataset and local strategy drift block replay by default.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": {
                    "run_id": { "type": "string" },
                    "allow_artifact_drift": { "type": "boolean", "default": false },
                    "allow_dataset_drift": { "type": "boolean", "default": false, "description": "Treat a Dataset checksum mismatch as a warning. The Dataset must still be readable and valid." },
                    "allow_strategy_drift": { "type": "boolean", "default": false, "description": "Allow changes to the local strategy code, configuration or dependencies and report the changes in strategy_drift." }
                }
            }
        },
        {
            "name": "get_run",
            "description": "Fetch full details of a single backtest run by run_id (strategy spec, execution config, IS/OOS/benchmark metrics, yearly returns, cost sensitivity, compliance warnings, verdict, and optional daily equity curve).",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": {
                    "run_id": { "type": "string" },
                    "include_equity": { "type": "boolean", "default": false, "description": "Include full daily equity/drawdown series in response" }
                }
            }
        },
        {
            "name": "get_run_dsr",
            "description": "Read the family and global Deflated Sharpe Ratios and strategy parameter count for a saved run segment.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": {
                    "run_id": { "type": "string" },
                    "segment": { "type": "string", "enum": ["full", "in_sample", "out_of_sample"], "default": "full" }
                }
            }
        },
        {
            "name": "compare_runs",
            "description": "Compare two or more backtest runs side by side: full run summaries (strategy spec, IS/OOS metrics, cost sensitivity) plus their pairwise daily return correlation matrix.",
            "inputSchema": {
                "type": "object",
                "required": ["run_ids"],
                "properties": {
                    "run_ids": { "type": "array", "items": { "type": "string" }, "minItems": 2 }
                }
            }
        },
        {
            "name": "get_run_symbols",
            "description": "Summarize all trades per symbol for a run, sorted by cumulative realized PnL or trade count. Returns {total, symbols}, where total counts symbols before the limit.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": {
                    "run_id": { "type": "string" },
                    "sort_by": { "type": "string", "enum": ["pnl", "count"], "default": "pnl" },
                    "limit": { "type": "integer", "minimum": 1, "default": 50 }
                }
            }
        },
        {
            "name": "query_trades",
            "description": "Page through trades filtered by symbol/year and sorted by PnL or date. Returns {total, offset, trades}, where total counts matching trades before pagination.",
            "inputSchema": {
                "type": "object",
                "required": ["run_id"],
                "properties": {
                    "run_id": { "type": "string" },
                    "symbol": { "type": "string", "description": "Global id, e.g. US:QQQ" },
                    "year": { "type": "integer" },
                    "sort_by": { "type": "string", "enum": ["date", "pnl_asc", "pnl_desc"] },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "limit": { "type": "integer", "default": 50 }
                }
            }
        },
        {
            "name": "get_chart_bundle",
            "description": "Fetch candlestick bars, strategy trade markers, annotations, overlays, and sub-chart factor series for an instrument. Use start_date/end_date or max_bars to focus on a window without flooding context.",
            "inputSchema": {
                "type": "object",
                "required": ["instrument_id"],
                "properties": {
                    "instrument_id": { "type": "string", "description": "Global id, e.g. US:QQQ" },
                    "source_id": { "type": "string" },
                    "universe_id": { "type": "string" },
                    "run_id": { "type": "string", "description": "Attach trade markers and annotations from this run" },
                    "factor_id": { "type": "string", "description": "Attach this factor's series in sub_series" },
                    "start_date": { "type": "string", "description": "Optional YYYY-MM-DD lower bound" },
                    "end_date": { "type": "string", "description": "Optional YYYY-MM-DD upper bound" },
                    "max_bars": { "type": "integer", "default": 250, "description": "Maximum bars to return within range (0 = all bars)" },
                    "include_series": series_option("Return full sliced candles, trades and series points. By default, candles and trades are {points: count}, and each overlay and sub-series retains its id and name with points set to the count. Annotations and total_trades are always retained.")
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
                    "verdict": { "type": "string", "enum": ["unreviewed", "supported", "unsupported", "insufficient_evidence"] },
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
                    "tab": { "type": "string", "enum": ["factors", "strategies", "chart", "data"], "description": "factors = 因子, strategies = 策略 (run list and run detail), chart = K 线, data = 数据 (registered sources and universes)." },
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
    ]);
    tools.as_array_mut().unwrap().extend([
        json!({
            "name": "list_classic_factors",
            "annotations": { "readOnlyHint": true },
            "description": "Browse the built-in daily factor catalog without recording a trial. The default page size is 30. Optionally check source field availability.",
            "inputSchema": {"type":"object","properties":{
                "library":{"type":"string","enum":["alpha101","alpha158","alpha191"]},
                "source_id":{"type":"string"},
                "offset":{"type":"integer","minimum":0},
                "limit":{"type":"integer","minimum":1,"maximum":100}
            }}
        }),
        json!({
            "name": "get_classic_factor",
            "annotations": { "readOnlyHint": true },
            "description": "Read one classic formula, citation, required fields and support status without recording a trial.",
            "inputSchema": {"type":"object","required":["library","id"],"properties":{
                "library":{"type":"string"},"id":{"type":"string"},"source_id":{"type":"string"}
            }}
        }),
        json!({
            "name": "try_classic_factor",
            "description": "Evaluate a supported classic formula on daily bars, using the usual research trial and hypothesis rules.",
            "inputSchema": classic_try_schema
        }),
        json!({
            "name": "adopt_classic_factor",
            "description": "Copy a supported classic formula into this workspace with its source citation and evaluation history.",
            "inputSchema": {"type":"object","required":["library","id"],"properties":{
                "library":{"type":"string"},"id":{"type":"string"}
            }}
        }),
        json!({
            "name": "alpaca_status",
            "description": "Show runtime refresh state for workspace-managed Alpaca sources.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "alpaca_curated",
            "description": "Show ordered Alpaca stock and ETF example lists and their coverage caveat.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "evaluate_factor_horizons",
            "description": "Evaluate up to four holding periods in a single request. Returns Pearson and Spearman IC, Newey-West t statistics, and staggered curves for periods above one bar. Only the primary holding period is recorded as a research trial. The hypothesis and OOS rules match evaluate_factor, and dated series are point counts unless include_series is true.",
            "inputSchema": horizons_input_schema
        }),
        json!({
            "name": "get_guide",
            "description": "Read a built-in Markdown guide by topic or qb://guides/ URI. Works without an engine connection.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "required": ["topic"],
                "properties": {
                    "topic": {
                        "type": "string",
                        "description": format!("Topic or resource URI. Topics: {}", GUIDES.iter()
                            .map(|(uri, _, _)| uri.strip_prefix(GUIDE_PREFIX).unwrap())
                            .collect::<Vec<_>>().join(", "))
                    }
                }
            }
        }),
        json!({
            "name": "list_datasets",
            "description": "List workspace datasets and the fields available for factor grouping and neutralization.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "create_sweep",
            "description": "Start an asynchronous in-sample grid, walk_forward, or stability sweep. Pass base.hypothesis_id and poll get_sweep for rows, statistics, and a grid heatmap or stability report when available. Agents can request up to 256 combinations or folds.",
            "inputSchema": sweep_input_schema
        }),
        json!({
            "name": "get_sweep",
            "description": "Get a sweep's status, child run rows, metric distributions and optional heatmap.",
            "inputSchema": sweep_id_schema.clone()
        }),
        json!({
            "name": "list_sweeps",
            "description": "List saved sweeps, newest first.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "cancel_sweep",
            "description": "Request cancellation of a running sweep. Returns its current summary and is idempotent after it finishes.",
            "inputSchema": sweep_id_schema
        }),
    ]);
    let Value::Array(research_tools) = json!([
        {
            "name": "list_hypotheses",
            "description": "List hypotheses, optionally filtered by status and family.",
            "inputSchema": { "type": "object", "properties": {
                "status": { "type": "string", "enum": ["draft", "active", "supported", "rejected", "archived"] },
                "family": { "type": "string" }
            } }
        },
        {
            "name": "create_hypothesis",
            "description": "Create a draft hypothesis before evaluating factors or running backtests. Each new hypothesis includes one out-of-sample access by default. Further access requires human approval.",
            "inputSchema": create_hypothesis_schema
        },
        {
            "name": "get_hypothesis",
            "description": "Get a hypothesis with findings, approved OOS grants, associated trials and the family trial count.",
            "inputSchema": { "type": "object", "required": ["hypothesis_id"], "properties": {
                "hypothesis_id": hypothesis_id_schema
            } }
        },
        {
            "name": "archive_hypothesis",
            "description": "Archive a hypothesis. Existing trials and findings remain available.",
            "inputSchema": { "type": "object", "required": ["hypothesis_id"], "properties": {
                "hypothesis_id": hypothesis_id_schema
            } }
        },
        {
            "name": "create_finding",
            "description": "Append a finding to a hypothesis. To change a concluded verdict, identify an earlier finding in supersedes.",
            "inputSchema": create_finding_schema
        },
        {
            "name": "list_factor_evals",
            "description": "List recorded factor evaluations, optionally filtered by hypothesis or factor ID.",
            "inputSchema": { "type": "object", "properties": {
                "hypothesis_id": hypothesis_id_schema,
                "factor_id": { "type": "string" }
            } }
        },
        {
            "name": "get_trial_counts",
            "description": "Count research-purpose backtests and factor evaluations across the workspace.",
            "inputSchema": { "type": "object", "properties": {} }
        },
    ]) else {
        unreachable!("research tools are an array");
    };
    let definitions = tools.as_array_mut().unwrap();
    definitions.extend(research_tools);
    for tool in definitions {
        if tool["name"].as_str().and_then(list_object).is_some() {
            tool["description"] = json!(format!("{} 为空时返回 []。", tool["description"].as_str().unwrap()));
        }
    }
    tools
}

fn list_object(name: &str) -> Option<&'static str> {
    Some(match name {
        "list_sources" => "数据源",
        "list_datasets" => "数据集",
        "list_universes" => "标的池",
        "list_instruments" => "标的",
        "list_factors" => "因子",
        "list_local_strategies" => "本地策略",
        "list_runs" => "回测记录",
        "list_sweeps" => "参数扫描",
        "list_hypotheses" => "研究假设",
        "list_factor_evals" => "因子评估记录",
        _ => return None,
    })
}

fn series_option(description: &str) -> Value {
    json!({ "type": "boolean", "default": false, "description": description })
}

/// Convert a `schemars` draft-07 schema from `qb_schema::export_all_schemas()` into a self-contained,
/// `$ref`-free, `oneOf`-free JSON Schema accepted by every MCP client (Claude Code, Codex, ZCode, Antigravity, Cursor).
fn mcp_input_schema(exported: &BTreeMap<String, Value>, name: &str, drop_props: &[&str]) -> Value {
    let Some(raw) = exported.get(name) else {
        return json!({ "type": "object", "properties": {} });
    };
    let defs = raw
        .get("definitions")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut normalized = normalize_schema_node(raw.clone(), &defs);
    if let Value::Object(map) = &mut normalized {
        if let Some(Value::Object(props)) = map.get_mut("properties") {
            for k in drop_props {
                props.remove(*k);
            }
        }
        if let Some(Value::Array(req)) = map.get_mut("required") {
            req.retain(|v| v.as_str().map(|s| !drop_props.contains(&s)).unwrap_or(true));
        }
    }
    normalized
}

fn is_null_branch(v: &Value) -> bool {
    v.get("type").and_then(|t| t.as_str()) == Some("null")
}

fn normalize_schema_node(node: Value, defs: &Map<String, Value>) -> Value {
    let Value::Object(mut map) = node else {
        return node;
    };
    map.remove("$schema");
    map.remove("definitions");
    map.remove("title");
    if matches!(map.get("format").and_then(|v| v.as_str()), Some("uint" | "double")) {
        map.remove("format");
    }

    if let Some(Value::String(ref_str)) = map.remove("$ref") {
        if let Some(def_name) = ref_str.strip_prefix("#/definitions/") {
            if let Some(target) = defs.get(def_name) {
                if let Value::Object(mut resolved) = normalize_schema_node(target.clone(), defs) {
                    for (k, v) in map {
                        resolved.insert(k, v);
                    }
                    return normalize_schema_node(Value::Object(resolved), defs);
                }
            }
        }
    }

    if let Some(Value::Array(all_of)) = map.remove("allOf") {
        if all_of.len() == 1 {
            if let Value::Object(mut inner) = normalize_schema_node(all_of.into_iter().next().unwrap(), defs) {
                for (k, v) in map {
                    inner.insert(k, v);
                }
                map = inner;
            }
        }
    }

    if let Some(Value::Array(any_of)) = map.remove("anyOf") {
        let non_null: Vec<Value> = any_of
            .into_iter()
            .filter(|b| !is_null_branch(b))
            .map(|b| normalize_schema_node(b, defs))
            .collect();
        if non_null.len() == 1 {
            if let Value::Object(mut inner) = non_null.into_iter().next().unwrap() {
                for (k, v) in map {
                    if !(k == "default" && v.is_null()) {
                        inner.insert(k, v);
                    }
                }
                map = inner;
            }
        } else if !non_null.is_empty() {
            if map.get("default") == Some(&Value::Null) {
                map.remove("default");
            }
            map.insert("anyOf".into(), Value::Array(non_null));
        }
    }

    if let Some(Value::Array(one_of)) = map.remove("oneOf") {
        let branches: Vec<Value> = one_of.into_iter().map(|b| normalize_schema_node(b, defs)).collect();
        let all_objects = !branches.is_empty()
            && branches.iter().all(|b| {
                b.get("type").and_then(|t| t.as_str()) == Some("object")
                    && b.get("properties").and_then(|p| p.as_object()).is_some()
            });
        if all_objects {
            let mut merged_props = Map::new();
            let mut common_req: Option<Vec<String>> = None;
            for b in &branches {
                if let Some(props) = b.get("properties").and_then(|p| p.as_object()) {
                    for (pk, pv) in props {
                        if let Some(existing) = merged_props.get_mut(pk) {
                            if let (Some(e_arr), Some(n_arr)) = (
                                existing.get_mut("enum").and_then(|v| v.as_array_mut()),
                                pv.get("enum").and_then(|v| v.as_array()),
                            ) {
                                for item in n_arr {
                                    if !e_arr.contains(item) {
                                        e_arr.push(item.clone());
                                    }
                                }
                            }
                        } else {
                            merged_props.insert(pk.clone(), pv.clone());
                        }
                    }
                }
                let req_set: Vec<String> = b
                    .get("required")
                    .and_then(|r| r.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                common_req = Some(match common_req {
                    None => req_set,
                    Some(prev) => prev.into_iter().filter(|k| req_set.contains(k)).collect(),
                });
            }
            map.insert("type".into(), json!("object"));
            map.insert("properties".into(), Value::Object(merged_props));
            if let Some(req) = common_req {
                if !req.is_empty() {
                    map.insert("required".into(), json!(req));
                }
            }
        } else {
            map.insert("anyOf".into(), Value::Array(branches));
        }
    }

    if let Some(Value::Array(types)) = map.get("type").cloned() {
        let non_null: Vec<Value> = types.into_iter().filter(|t| t.as_str() != Some("null")).collect();
        if non_null.len() == 1 {
            map.insert("type".into(), non_null.into_iter().next().unwrap());
            if map.get("default") == Some(&Value::Null) {
                map.remove("default");
            }
        }
    }

    if let Some(Value::Object(props)) = map.remove("properties") {
        let norm_props: Map<String, Value> = props
            .into_iter()
            .map(|(k, v)| (k, normalize_schema_node(v, defs)))
            .collect();
        map.insert("properties".into(), Value::Object(norm_props));
    }
    if let Some(items) = map.remove("items") {
        let norm_items = match items {
            Value::Array(arr) => Value::Array(arr.into_iter().map(|v| normalize_schema_node(v, defs)).collect()),
            other => normalize_schema_node(other, defs),
        };
        map.insert("items".into(), norm_items);
    }
    if let Some(ap) = map.remove("additionalProperties") {
        if ap.is_object() {
            map.insert("additionalProperties".into(), normalize_schema_node(ap, defs));
        } else {
            map.insert("additionalProperties".into(), ap);
        }
    }

    Value::Object(map)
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

fn normalize_creator(value: Option<&Value>) -> String {
    let raw = value.and_then(Value::as_str).unwrap_or_default();
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let limited: String = clean.trim().chars().take(64).collect();
    let name = limited.trim_end();
    let key = name.to_ascii_lowercase();
    if matches!(key.as_str(), "" | "user" | "engine" | "python" | "import" | "import:cli" | "qb bench" | "test" | "fixture")
        || key.starts_with("human:") || key.starts_with("system:") || key.starts_with("import:")
    {
        "Agent".to_owned()
    } else {
        name.to_owned()
    }
}

async fn dispatch_tool(client: &reqwest::Client, base: &str, name: &str, mut args: Value) -> Result<Value> {
    // The engine copies run provenance from the nested strategy.
    let creator = match name {
        "register_factor" | "create_factor" | "import_run" => args.as_object_mut(),
        "run_backtest" => args.get_mut("strategy").and_then(Value::as_object_mut),
        _ => None,
    };
    if let Some(spec) = creator {
        let name = normalize_creator(spec.get("created_by"));
        spec.insert("created_by".into(), json!(name));
    }
    let include_series = if matches!(name, "evaluate_factor" | "try_classic_factor" | "evaluate_factor_horizons" | "factor_correlation" | "get_chart_bundle") {
        match args.as_object_mut().and_then(|args| args.remove("include_series")) {
            Some(Value::Bool(include)) => include,
            None => false,
            _ => bail!("include_series must be a boolean"),
        }
    } else {
        false
    };
    // Tag every engine request with its actor and the tool name used for AgentActivity.
    let url = |path: &str| format!("{}{}", base.trim_end_matches('/'), path);
    let request = |method, url| client.request(method, url)
        .header("x-qb-agent-tool", name)
        .header("x-qb-actor", "agent");
    let get = |path: &str| request(reqwest::Method::GET, url(path));
    let post = |path: &str| request(reqwest::Method::POST, url(path));
    let patch = |path: &str| request(reqwest::Method::PATCH, url(path));
    let labels = |kind: Option<&Value>| {
        let query = [
            ("kind", kind),
            ("tag", args.get("tag")),
            ("include_archived", args.get("include_archived")),
        ].into_iter().filter_map(|(key, value)| value.map(|value| (key, value))).collect::<Vec<_>>();
        get("/api/v1/labels").query(&query)
    };
    let s = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let hypothesis_url = |action: Option<&str>| -> Result<String> {
        let id = s("hypothesis_id");
        if id.trim().is_empty() {
            bail!("{name} requires hypothesis_id");
        }
        let mut target = reqwest::Url::parse(&url("/api/v1/hypotheses"))?;
        {
            let mut segments = target.path_segments_mut().map_err(|_| anyhow!("invalid engine URL"))?;
            segments.push(&id);
            if let Some(action) = action {
                segments.push(action);
            }
        }
        Ok(target.into())
    };
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let run_resource = |resource: &str| -> Result<String> {
        let id = s("run_id");
        if id.is_empty() || id.len() > 128
            || !id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            bail!("invalid run_id");
        }
        Ok(format!("/api/v1/runs/{id}/{resource}"))
    };
    let resp = match name {
        "get_guide" => {
            let topic = s("topic");
            let topic = topic.strip_prefix(GUIDE_PREFIX).unwrap_or(&topic);
            let (_, _, guide) = GUIDES
                .iter()
                .find(|(uri, _, _)| uri.strip_prefix(GUIDE_PREFIX) == Some(topic))
                .ok_or_else(|| anyhow!("unknown guide topic '{topic}'"))?;
            return Ok(Value::String(guide()));
        }
        "list_datasets" => get("/api/v1/datasets").send().await?,
        "get_workspace" => get("/api/v1/workspace").send().await?,
        "list_sources" => get("/api/v1/sources").send().await?,
        "alpaca_status" => get("/api/v1/alpaca/status").send().await?,
        "alpaca_curated" => get("/api/v1/alpaca/curated").send().await?,
        "list_universes" => get("/api/v1/universes").send().await?,
        "list_instruments" => {
            let key=s("segment_id");
            let gap=s("gap_symbol");
            if !gap.is_empty() && !key.is_empty(){bail!("select either gap_symbol or segment_id");}
            let mut req=if !key.is_empty() {
                if !key.starts_with("seg_") || !key.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_'){bail!("invalid segment_id");}
                get(&format!("/api/v2/sources/{}/segments/{key}/chart",s("source_id")))
            }else if !gap.is_empty(){
                get(&format!("/api/v2/sources/{}/gaps",s("source_id"))).query(&[("symbol",gap)])
            }else{
                let version=if args["segments"]==true {"v2"}else{"v1"};
                get(&format!("/api/{version}/sources/{}/instruments",s("source_id")))
            };
            for field in ["snapshot","cursor","timeframe","factor_id","run_id"] {
                if let Some(v)=args[field].as_str(){req=req.query(&[(field,v)]);}
            }
            if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                req = req.query(&[("q", q)]);
            }
            req = req.query(&[("limit", args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50).to_string())]);
            req.send().await?
        }
        "validate_source" => {
            post(&format!("/api/v1/sources/{}/validate", s("source_id")))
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
            let resp = post("/api/v1/sources").json(&body).send().await?;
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
        "register_universe" => post("/api/v1/universes").json(&args).send().await?,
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
            if let Some(adapter_args) = args.get("adapter_args").and_then(Value::as_object) {
                let keys = qb_schema::secrets::secret_top_level_keys(adapter_args);
                if !keys.is_empty() {
                    bail!(
                        "test_adapter does not accept credential parameters ({}); register the source in registry.toml, trust the workspace, and run qb source test <id>",
                        keys.join(", "),
                    );
                }
            }
            let check_workspace = || async {
                let workspace = get("/api/v1/workspace").send().await?.error_for_status()?
                    .json::<qb_schema::WorkspaceInfo>().await?;
                if workspace.trust.as_ref().is_some_and(|trust| !trust.trusted) {
                    bail!("workspace is untrusted; review and run qb workspace trust");
                }
                Ok::<_, anyhow::Error>(())
            };
            check_workspace().await?;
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
                check_workspace().await?;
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
        "list_factors" | "list_runs" => {
            let (path, kind, id_key) = if name == "list_factors" {
                ("/api/v1/factors", "factor", "id")
            } else {
                ("/api/v1/runs", "run", "run_id")
            };
            let mut body = engine_json(get(path).send().await?).await?;
            if args.get("include_archived").and_then(Value::as_bool) != Some(true) || args.get("tag").is_some() {
                let labels = engine_json(labels(Some(&json!(kind))).send().await?).await?;
                let labels = labels["labels"].as_array().context("invalid labels response from the engine")?;
                let ids = labels.iter().map(|label| {
                    label["id"].as_str().context("invalid label ID from the engine")
                }).collect::<Result<HashSet<_>>>()?;
                let items = body.as_array_mut().context("invalid list response from the engine")?;
                items.retain(|item| item[id_key].as_str().is_some_and(|id| ids.contains(id)));
            }
            return Ok(body);
        }
        "list_labels" => labels(args.get("kind")).send().await?,
        "set_labels" => {
            let kind = s("kind");
            let id = s("id");
            if [&kind, &id].into_iter().any(|part| matches!(part.as_str(), "" | "." | "..")) {
                bail!("set_labels requires a valid kind and id");
            }
            let mut target = reqwest::Url::parse(&url("/api/v1/labels"))?;
            target.path_segments_mut().map_err(|_| anyhow!("invalid engine URL"))?.extend([kind, id]);
            let body: Map<_, _> = ["tags", "archived"].into_iter()
                .filter_map(|key| args.get(key).map(|value| (key.into(), value.clone()))).collect();
            request(reqwest::Method::PATCH, target.into()).json(&body).send().await?
        }
        "list_classic_factors" => {
            let mut req = get("/api/v1/classic-factors");
            for key in ["library", "source_id"] {
                if let Some(value) = args.get(key).and_then(Value::as_str) {
                    req = req.query(&[(key, value)]);
                }
            }
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 100);
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
            req.query(&[("limit", limit), ("offset", offset)]).send().await?
        }
        "get_classic_factor" | "try_classic_factor" | "adopt_classic_factor" => {
            let library = s("library");
            let id = s("id");
            ensure!(!library.is_empty() && !id.is_empty(), "library and id are required");
            let mut target = reqwest::Url::parse(&url("/api/v1/classic-factors"))?;
            {
                let mut segments = target.path_segments_mut().map_err(|_| anyhow!("invalid engine URL"))?;
                segments.extend([library.as_str(), id.as_str()]);
                match name {
                    "try_classic_factor" => { segments.push("try"); }
                    "adopt_classic_factor" => { segments.push("adopt"); }
                    _ => {}
                }
            }
            match name {
                "get_classic_factor" => {
                    let mut req = request(reqwest::Method::GET, target.into());
                    if let Some(source) = args.get("source_id").and_then(Value::as_str) {
                        req = req.query(&[("source_id", source)]);
                    }
                    req.send().await?
                }
                "try_classic_factor" => {
                    let body = args.as_object_mut().unwrap();
                    body.remove("library");
                    body.remove("id");
                    request(reqwest::Method::POST, target.into()).json(&body).send().await?
                }
                _ => request(reqwest::Method::POST, target.into()).json(&json!({})).send().await?,
            }
        }
        "validate_factor" => post("/api/v1/factors/validate").json(&args).send().await?,
        "register_factor" | "create_factor" => post("/api/v1/factors").json(&args).send().await?,
        "factor_correlation" => post("/api/v1/factors/correlation").json(&args).send().await?,
        "evaluate_factor" => {
            post(&format!("/api/v1/factors/{}/evaluate", s("factor_id")))
                .json(&args)
                .send()
                .await?
        }
        "evaluate_factor_horizons" => {
            let factor_id = s("factor_id");
            ensure!(!factor_id.is_empty(), "factor_id is required");
            let mut target = reqwest::Url::parse(&url("/api/v1/factors"))?;
            target.path_segments_mut().map_err(|_| anyhow!("invalid engine URL"))?
                .extend([factor_id.as_str(), "evaluate_horizons"]);
            args.as_object_mut().unwrap().remove("factor_id");
            request(reqwest::Method::POST, target.into()).json(&args).send().await?
        }
        "run_backtest" => post("/api/v1/runs").json(&args).send().await?,
        "list_local_strategies" => get("/api/v1/strategies/local").send().await?,
        "list_hypotheses" | "list_factor_evals" => {
            let (path, filters) = if name == "list_hypotheses" {
                ("/api/v1/hypotheses", ["status", "family"])
            } else {
                ("/api/v1/factor-evals", ["hypothesis_id", "factor_id"])
            };
            let query: Vec<_> = filters.into_iter().filter_map(|key| {
                args.get(key).and_then(Value::as_str).map(|value| (key, value))
            }).collect();
            get(path).query(&query).send().await?
        }
        "create_hypothesis" => post("/api/v1/hypotheses").json(&args).send().await?,
        "get_hypothesis" => request(reqwest::Method::GET, hypothesis_url(None)?).send().await?,
        "archive_hypothesis" => request(reqwest::Method::POST, hypothesis_url(Some("archive"))?).send().await?,
        "create_finding" => {
            let target = hypothesis_url(Some("findings"))?;
            let mut body = args;
            body.as_object_mut().unwrap().remove("hypothesis_id");
            request(reqwest::Method::POST, target).json(&body).send().await?
        }
        "get_trial_counts" => get("/api/v1/trials").send().await?,
        "import_run" => post("/api/v1/runs/import").json(&args).send().await?,
        "create_sweep" => post("/api/v1/sweeps").json(&args).send().await?,
        "list_sweeps" => get("/api/v1/sweeps").send().await?,
        "get_sweep" | "cancel_sweep" => {
            let id = s("sweep_id");
            if id.trim().is_empty() {
                bail!("{name} requires sweep_id");
            }
            let mut target = reqwest::Url::parse(&url("/api/v1/sweeps"))?;
            let method = {
                let mut path = target.path_segments_mut().map_err(|_| anyhow!("invalid engine URL"))?;
                path.push(&id);
                if name == "cancel_sweep" {
                    path.push("cancel");
                    reqwest::Method::POST
                } else {
                    reqwest::Method::GET
                }
            };
            request(method, target.into()).send().await?
        }
        "get_run_evidence" => get(&run_resource("evidence")?).send().await?,
        "replay_run" => {
            let mut body = json!({"allow_artifact_drift": args.get("allow_artifact_drift").and_then(Value::as_bool).unwrap_or(false)});
            if let Some(flag) = args.get("allow_dataset_drift") {
                body["allow_dataset_drift"] = flag.clone();
            }
            if let Some(flag) = args.get("allow_strategy_drift") {
                body["allow_strategy_drift"] = flag.clone();
            }
            post(&run_resource("replay")?).json(&body).send().await?
        }
        "get_run" => {
            let run_id = s("run_id");
            let resp = get(&format!("/api/v1/runs/{}", run_id)).send().await?;
            let status = resp.status();
            let mut body: Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status, body.get("error").cloned().unwrap_or(body));
            }
            if args.get("include_equity").and_then(|v| v.as_bool()).unwrap_or(false) {
                let eq_resp = get(&format!("/api/v1/runs/{}/equity", run_id)).send().await?;
                if eq_resp.status().is_success() {
                    if let (Ok(eq), Some(obj)) = (eq_resp.json::<Value>().await, body.as_object_mut()) {
                        obj.insert("equity_curve".into(), eq);
                    }
                }
            }
            return Ok(body);
        }
        "get_run_dsr" | "get_run_analytics" => {
            let id = s("run_id");
            if id.trim().is_empty() {
                bail!("{name} requires run_id");
            }
            let resource = if name == "get_run_dsr" { "dsr" } else { "analytics" };
            if resource == "analytics" && matches!(id.as_str(), "." | "..") {
                bail!("invalid run_id");
            }
            let mut target = reqwest::Url::parse(&url("/api/v1/runs"))?;
            target.path_segments_mut().map_err(|_| anyhow!("invalid engine URL"))?.extend([id.as_str(), resource]);
            let mut req = request(reqwest::Method::GET, target.into());
            if let Some(segment) = args.get("segment").and_then(Value::as_str) {
                req = req.query(&[("segment", segment)]);
            }
            if resource == "analytics" && let Some(rolling_bars) = args.get("rolling_bars") {
                req = req.query(&[("rolling_bars", rolling_bars)]);
            }
            req.send().await?
        }
        "compare_runs" => {
            let ids: Vec<String> = args
                .get("run_ids")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            if ids.len() < 2 {
                bail!("compare_runs requires at least 2 run_ids");
            }
            let mut runs = Vec::with_capacity(ids.len());
            let mut ret_maps: Vec<HashMap<String, f64>> = Vec::with_capacity(ids.len());
            for id in &ids {
                let r = get(&format!("/api/v1/runs/{}", id)).send().await?;
                let st = r.status();
                let summary: Value = r.json().await?;
                if !st.is_success() {
                    bail!("HTTP {} fetching run '{}': {}", st, id, summary.get("error").cloned().unwrap_or(summary));
                }
                runs.push(summary);

                let eq_r = get(&format!("/api/v1/runs/{}/equity", id)).send().await?;
                let mut map = HashMap::new();
                if eq_r.status().is_success() {
                    if let Ok(Value::Array(pts)) = eq_r.json::<Value>().await {
                        for pt in pts {
                            if let (Some(d), Some(ret)) = (
                                pt.get("date").and_then(|v| v.as_str()),
                                pt.get("daily_return").and_then(|v| v.as_f64()),
                            ) {
                                if ret.is_finite() {
                                    map.insert(d.to_string(), ret);
                                }
                            }
                        }
                    }
                }
                ret_maps.push(map);
            }
            let matrix = pairwise_return_correlation(&ret_maps);
            return Ok(json!({
                "run_ids": ids,
                "runs": runs,
                "daily_return_correlation": matrix
            }));
        }
        "get_run_symbols" => {
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50);
            let mut req = get(&format!("/api/v1/runs/{}/symbols", s("run_id")))
                .query(&[("limit", limit)]);
            if let Some(sort) = args.get("sort_by").and_then(Value::as_str) {
                req = req.query(&[("sort_by", sort)]);
            }
            req.send().await?
        }
        "query_trades" => {
            let mut req = get(&format!("/api/v1/runs/{}/trades", s("run_id")))
                .query(&[("offset", offset)]);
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
        "get_chart_bundle" => {
            let mut req = get(&format!("/api/v1/chart/{}", s("instrument_id")));
            if let Some(v) = args.get("source_id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                req = req.query(&[("source", v)]);
            }
            if let Some(v) = args.get("universe_id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                req = req.query(&[("universe", v)]);
            }
            if let Some(v) = args.get("run_id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                req = req.query(&[("run_id", v)]);
            }
            if let Some(v) = args.get("factor_id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                req = req.query(&[("factor_id", v)]);
            }
            let resp = req.send().await?;
            let status = resp.status();
            let mut bundle: Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status, bundle.get("error").cloned().unwrap_or(bundle));
            }
            let start = args.get("start_date").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
            let end = args.get("end_date").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
            let max_bars = args.get("max_bars").and_then(|v| v.as_u64()).unwrap_or(250) as usize;
            slice_chart_bundle(&mut bundle, start, end, max_bars);
            if !include_series {
                summarize_array(&mut bundle, "candles");
                summarize_array(&mut bundle, "trades");
                summarize_curve_points(&mut bundle, "overlays");
                summarize_curve_points(&mut bundle, "sub_series");
            }
            return Ok(bundle);
        }
        "set_verdict" => patch(&format!("/api/v1/runs/{}/verdict", s("run_id"))).json(&args).send().await?,
        "add_annotation" => post("/api/v1/annotations").json(&args).send().await?,
        "ui_get_context" => get("/api/v1/ui/context").send().await?,
        "ui_focus" => post("/api/v1/ui/focus").json(&args).send().await?,
        _ => bail!("unknown tool '{}'", name),
    };
    let total = resp.headers().get("x-total-count").and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let mut body = engine_json(resp).await?;
    match name {
        "evaluate_factor" | "try_classic_factor" | "factor_correlation" if !include_series => {
            summarize_array(&mut body, "ic_series");
            summarize_curve_points(&mut body, "quantile_curves");
            Ok(body)
        }
        "evaluate_factor_horizons" if !include_series => {
            if let Some(items) = body.get_mut("horizons").and_then(Value::as_array_mut) {
                for item in items {
                    summarize_array(item, "ic_series");
                    summarize_array(item, "rank_ic_series");
                    summarize_curve_points(item, "quantile_curves");
                }
            }
            Ok(body)
        }
        "get_run_symbols" | "query_trades" => {
            let total = total.context("missing or invalid X-Total-Count from the engine")?;
            if name == "get_run_symbols" {
                Ok(json!({ "total": total, "symbols": body }))
            } else {
                Ok(json!({ "total": total, "offset": offset, "trades": body }))
            }
        }
        _ => Ok(body),
    }
}

async fn engine_json(resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp.json().await?);
    }
    let text = resp.text().await?;
    if let Ok(body) = serde_json::from_str::<Value>(&text) {
        bail!("HTTP {}: {}", status, body.get("error").cloned().unwrap_or(body));
    }
    bail!("HTTP {status}: {text}");
}

fn summarize_array(body: &mut Value, field: &str) {
    if let Some(value) = body.get_mut(field)
        && let Some(points) = value.as_array().map(Vec::len)
    {
        *value = json!({ "points": points });
    }
}

fn summarize_curve_points(body: &mut Value, field: &str) {
    if let Some(curves) = body.get_mut(field).and_then(Value::as_array_mut) {
        for curve in curves {
            if let Some(value) = curve.get_mut("points")
                && let Some(points) = value.as_array().map(Vec::len)
            {
                *value = json!(points);
            }
        }
    }
}

fn pairwise_return_correlation(series: &[HashMap<String, f64>]) -> Vec<Vec<f64>> {
    let n = series.len();
    let mut mat = vec![vec![0.0; n]; n];
    for i in 0..n {
        mat[i][i] = 1.0;
        for j in (i + 1)..n {
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for (d, &x) in &series[i] {
                if let Some(&y) = series[j].get(d) {
                    xs.push(x);
                    ys.push(y);
                }
            }
            let corr = pearson(&xs, &ys);
            mat[i][j] = corr;
            mat[j][i] = corr;
        }
    }
    mat
}

fn pearson(xs: &[f64], ys: &[f64]) -> f64 {
    let n = xs.len();
    if n < 2 {
        return 0.0;
    }
    let mx = xs.iter().sum::<f64>() / n as f64;
    let my = ys.iter().sum::<f64>() / n as f64;
    let (mut num, mut vx, mut vy) = (0.0, 0.0, 0.0);
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mx;
        let dy = y - my;
        num += dx * dy;
        vx += dx * dx;
        vy += dy * dy;
    }
    let denom = (vx * vy).sqrt();
    if denom <= 1e-15 { 0.0 } else { (num / denom).clamp(-1.0, 1.0) }
}

fn slice_chart_bundle(bundle: &mut Value, start: Option<&str>, end: Option<&str>, max_bars: usize) {
    let in_range = |t: &str| -> bool {
        let day = if t.len() >= 10 && t.as_bytes()[4] == b'-' {
            &t[..10]
        } else if let Ok(epoch) = t.parse::<i64>() {
            return chrono::DateTime::from_timestamp(epoch, 0)
                .map(|dt| {
                    let ds = dt.format("%Y-%m-%d").to_string();
                    start.map(|s| ds.as_str() >= s).unwrap_or(true)
                        && end.map(|e| ds.as_str() <= e).unwrap_or(true)
                })
                .unwrap_or(true);
        } else {
            t
        };
        start.map(|s| day >= s).unwrap_or(true) && end.map(|e| day <= e).unwrap_or(true)
    };

    if let Some(candles) = bundle.get_mut("candles").and_then(|v| v.as_array_mut()) {
        if start.is_some() || end.is_some() {
            candles.retain(|c| c.get("time").and_then(|v| v.as_str()).map(&in_range).unwrap_or(true));
        }
        if max_bars > 0 && candles.len() > max_bars {
            let drain_count = candles.len() - max_bars;
            candles.drain(0..drain_count);
        }
    }
    for key in ["trades", "annotations"] {
        let date_field = if key == "trades" { "date" } else { "time" };
        if start.is_some() || end.is_some() {
            if let Some(arr) = bundle.get_mut(key).and_then(|v| v.as_array_mut()) {
                arr.retain(|item| item.get(date_field).and_then(|v| v.as_str()).map(&in_range).unwrap_or(true));
            }
        }
    }
    for key in ["overlays", "sub_series"] {
        if let Some(series_arr) = bundle.get_mut(key).and_then(|v| v.as_array_mut()) {
            for s in series_arr {
                if let Some(pts) = s.get_mut("points").and_then(|v| v.as_array_mut()) {
                    if start.is_some() || end.is_some() {
                        pts.retain(|p| p.get("date").and_then(|v| v.as_str()).map(&in_range).unwrap_or(true));
                    }
                    if max_bars > 0 && pts.len() > max_bars {
                        let drain_count = pts.len() - max_bars;
                        pts.drain(0..drain_count);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod contracts;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[cfg(unix)]
    #[tokio::test]
    async fn test_adapter_rejects_credentials_before_workspace_or_process_access() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET /api/v1/workspace "));
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let body = json!({
                "name":"fixture", "root_dir":"/sample", "base_currency":"USD",
                "registry_path":"/sample/registry.toml", "sources":[], "universes":[], "markets":[],
                "trust":{"trusted":true,"has_local_registry":false}
            }).to_string();
            socket.get_mut().write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ).as_bytes()).await.unwrap();
        });
        let top = "synthetic-mcp-direct";
        let nested = "synthetic-mcp-nested";
        let sibling = "synthetic-mcp-sibling";
        let mut messages = String::new();
        for (id, args) in [
            json!({"api_key":top}),
            json!({"settings":{"endpoints":[{"authToken":nested,"host":sibling}]}}),
            json!({"layout":"long","primary_key":"row_id"}),
        ].into_iter().enumerate() {
            messages.push_str(&json!({
                "id":id,"method":"tools/call","params":{"name":"test_adapter","arguments":{
                    "adapter":"/bin/echo","path":"/sample","adapter_args":args
                }}
            }).to_string());
            messages.push('\n');
        }
        let mut output = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5),
            run_mcp(messages.as_bytes(), &mut output, &|| std::future::ready(Ok(base.clone()))),
        ).await.unwrap().unwrap();
        server.await.unwrap();
        let text = str::from_utf8(&output).unwrap();
        assert!([top, nested, sibling].iter().all(|value| !text.contains(value)));
        let responses: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(responses.len(), 3);
        for (index, key) in ["api_key", "settings"].into_iter().enumerate() {
            let result = &responses[index]["result"];
            assert_eq!(result["isError"], true);
            let error = result["content"][0]["text"].as_str().unwrap();
            assert!(error.contains(&format!("credential parameters ({key})")));
            assert!(error.contains("qb source test <id>"));
        }
        assert_eq!(responses[2]["result"]["isError"], false);
        assert_eq!(responses[2]["result"]["content"][0]["text"],
            "test --path /sample --layout long --primary_key row_id\n");
    }

    #[tokio::test]
    async fn list_tools_append_a_workspace_hint_only_for_empty_arrays() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (path, status, body) in [
                ("/api/v1/runs", "200 OK", "[]"),
                ("/api/v1/labels?kind=run", "200 OK", r#"{"labels":[]}"#),
                ("/api/v1/workspace", "200 OK", r#"{"name":"研究室"}"#),
                ("/api/v1/factors", "200 OK", r#"[{"id":"price"}]"#),
                ("/api/v1/labels?kind=factor", "200 OK", r#"{"labels":[{"id":"price"}]}"#),
                ("/api/v1/hypotheses", "200 OK", "[]"),
                ("/api/v1/workspace", "503 Service Unavailable", r#"{"error":"unavailable"}"#),
                ("/api/v1/runs", "200 OK", r#"[{"run_id":"archived"}]"#),
                ("/api/v1/labels?kind=run", "503 Service Unavailable", r#"{"error":"labels unavailable"}"#),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" { break; }
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len(),
                );
                socket.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        });
        let input = ["list_runs", "list_factors", "list_hypotheses", "list_runs"].iter().enumerate()
            .map(|(id, name)| json!({"id": id, "method": "tools/call", "params": {"name": name}}).to_string())
            .collect::<Vec<_>>().join("\n");
        let mut output = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), run_mcp(
            input.as_bytes(), &mut output, &|| std::future::ready(Ok(base.clone())),
        )).await.unwrap().unwrap();
        server.await.unwrap();
        let replies: Vec<Value> = std::str::from_utf8(&output).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(replies.len(), 4);
        for (index, hint) in [
            (0, "当前工作区「研究室」里还没有 回测记录。"),
            (2, "当前工作区里还没有 研究假设。"),
        ] {
            let result = &replies[index]["result"];
            assert_eq!(result["isError"], false);
            assert!(result.get("structuredContent").is_none());
            assert_eq!(result["content"].as_array().unwrap().len(), 2);
            assert_eq!(result["content"][0], json!({"type": "text", "text": "[]"}));
            let text = result["content"][0]["text"].as_str().unwrap();
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), json!([]));
            assert_eq!(result["content"][1], json!({"type": "text", "text": hint}));
        }
        let result = &replies[1]["result"];
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(result["content"][0]["text"], serde_json::to_string_pretty(&json!([{"id":"price"}])).unwrap());
        let result = &replies[3]["result"];
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"][0]["text"], "Error: HTTP 503 Service Unavailable: \"labels unavailable\"");
        let tools = tool_definitions();
        for tool in tools.as_array().unwrap().iter().filter(|t| t["name"].as_str().and_then(list_object).is_some()) {
            assert!(tool["description"].as_str().unwrap().ends_with("为空时返回 []。"));
            assert!(tool.get("outputSchema").is_none());
        }
    }

    #[tokio::test]
    async fn stdio_answers_local_requests_and_stays_alive_without_an_engine() {
        let messages = [
            json!({"id":1,"method":"initialize"}),
            json!({"method":"notifications/initialized"}),
            json!({"id":2,"method":"tools/list"}),
            json!({"id":3,"method":"resources/list"}),
            json!({"id":4,"method":"resources/read","params":{"uri":GUIDES[0].0}}),
            json!({"id":5,"method":"prompts/list"}),
            json!({"id":6,"method":"prompts/get","params":{"name":"register_data_source","arguments":{"path":"/sample"}}}),
            json!({"id":7,"method":"tools/call","params":{"name":"get_workspace"}}),
            json!({"id":8,"method":"tools/list"}),
            json!({"id":9,"method":"resources/read","params":{"uri":FACTOR_DSL_URI}}),
        ];
        let input = messages.map(|message| message.to_string()).join("\n");
        let mut output = Vec::new();
        let calls = Cell::new(0);
        run_mcp(input.as_bytes(), &mut output, &|| {
            calls.set(calls.get() + 1);
            std::future::ready(Err(anyhow!("open Orrery to start the engine")))
        }).await.unwrap();
        let responses: Vec<Value> = std::str::from_utf8(&output).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(responses.len(), 9);
        assert_eq!(responses[0]["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        for (i, response) in responses.iter().enumerate() {
            assert_eq!(response["id"], i + 1);
            assert!(response.get("result").is_some(), "{response}");
        }
        assert_eq!(responses[6]["result"]["isError"], true);
        assert!(responses[6]["result"]["content"][0]["text"].as_str().unwrap().contains("open Orrery"));
        let listed = responses[1]["result"]["tools"].as_array().unwrap();
        assert!(listed.iter().any(|tool| tool["name"] == "create_hypothesis"));
        assert!(listed.iter().all(|tool| !tool["name"].as_str().unwrap().contains("grant")));
        assert!(listed.iter().all(|tool| !tool["name"].as_str().unwrap().contains("trust")));
        let resources = responses[2]["result"]["resources"].as_array().unwrap();
        assert!(resources.iter().any(|resource| resource["uri"] == FACTOR_DSL_URI));
        let contents = &responses[8]["result"]["contents"][0];
        assert_eq!(contents["uri"], FACTOR_DSL_URI);
        assert_eq!(contents["mimeType"], "text/markdown");
        assert_eq!(contents["text"].as_str().unwrap().as_bytes(), qb_dsl::factor_dsl_guide().as_bytes());
        assert_eq!(calls.get(), 1);
    }

    async fn respond_once(listener: &tokio::net::TcpListener, method: &str, status: &str) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        assert!(line.starts_with(method), "{line}");
        loop {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" { break; }
        }
        let body = r#"{"engine":"fixture"}"#;
        let response = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        socket.get_mut().write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn connect_error_resolves_and_retries_once_at_the_new_address() {
        let old = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_url = format!("http://{}", old.local_addr().unwrap());
        let new_url = format!("http://{}", new.local_addr().unwrap());
        let calls = Cell::new(0);
        let resolve = || {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(new_url.clone()))
        };
        let old_server = tokio::spawn(async move { respond_once(&old, "GET ", "200 OK").await });
        let new_server = tokio::spawn(async move { respond_once(&new, "POST ", "200 OK").await });
        let client = engine_client().unwrap();
        let mut cached = None;
        dispatch_with_resolver(&client, &mut cached, &|| std::future::ready(Ok(old_url.clone())), "get_workspace", json!({})).await.unwrap();
        old_server.await.unwrap();

        let value = dispatch_with_resolver(&client, &mut cached, &resolve, "run_backtest", json!({})).await.unwrap();
        assert_eq!(value, json!({"engine":"fixture"}));
        assert_eq!(cached, Some(new_url));
        assert_eq!(calls.get(), 1);
        new_server.await.unwrap();
    }

    #[tokio::test]
    async fn http_errors_do_not_retry_or_invalidate_the_cached_address() {
        for (status, code) in [("500 Internal Server Error", "500"), ("422 Unprocessable Entity", "422")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { respond_once(&listener, "POST ", status).await });
            let calls = Cell::new(0);
            let resolve = || {
                calls.set(calls.get() + 1);
                std::future::ready(Ok(url.clone()))
            };
            let mut cached = None;
            let error = dispatch_with_resolver(&engine_client().unwrap(), &mut cached, &resolve, "import_run", json!({})).await.unwrap_err();
            assert!(error.to_string().contains(code), "{error}");
            assert_eq!(cached, Some(url));
            assert_eq!(calls.get(), 1);
            server.await.unwrap();
        }
    }

    fn assert_mcp_safe(node: &Value, path: &str) {
        if let Value::Object(map) = node {
            assert!(!map.contains_key("$ref"), "unresolved $ref at {}", path);
            assert!(!map.contains_key("$schema"), "unexpected $schema at {}", path);
            assert!(!map.contains_key("definitions"), "unexpected definitions at {}", path);
            assert!(!map.contains_key("oneOf"), "unexpected oneOf at {}", path);
            assert!(!map.contains_key("allOf"), "unexpected allOf at {}", path);
            if let Some(t) = map.get("type") {
                assert!(t.is_string(), "type must be a single string at {}, got {:?}", path, t);
            }
            for (k, v) in map {
                if k == "properties" {
                    if let Some(props) = v.as_object() {
                        for (pk, pv) in props {
                            assert_mcp_safe(pv, &format!("{}.properties.{}", path, pk));
                        }
                    }
                } else {
                    assert_mcp_safe(v, &format!("{}.{}", path, k));
                }
            }
        } else if let Value::Array(arr) = node {
            for (i, v) in arr.iter().enumerate() {
                assert_mcp_safe(v, &format!("{}[{}]", path, i));
            }
        }
    }

    #[test]
    fn creator_names_are_normalized_before_identity_checks() {
        assert_eq!(normalize_creator(None), "Agent");
        assert_eq!(normalize_creator(Some(&json!(7))), "Agent");
        for raw in [" ", "user", "Human:UI", "system:seed", "ENGINE", "Python", "import", "import:cli",
                    "import:xyz", "Import:Agent", "qb bench", "Test", "fixture", "\n \t", "us\ner",
                    &format!("user{}x", " ".repeat(60))] {
            assert_eq!(normalize_creator(Some(&json!(raw))), "Agent", "{raw:?}");
        }
        assert_eq!(normalize_creator(Some(&json!("  Co\ndex "))), "Codex");
        assert_eq!(normalize_creator(Some(&json!("星".repeat(65)))), "星".repeat(64));
    }

    #[test]
    fn tool_schemas_are_strong_and_mcp_compatible() {
        let tools = tool_definitions();
        let arr = tools.as_array().expect("tools array");
        let names: Vec<&str> = arr.iter().filter_map(|t| t.get("name").and_then(|v| v.as_str())).collect();
        for expected in [
            "run_backtest", "register_factor", "import_run", "get_run", "compare_runs",
            "get_chart_bundle", "get_run_symbols", "query_trades", "list_hypotheses",
            "create_hypothesis", "get_hypothesis", "archive_hypothesis", "create_finding",
            "list_factor_evals", "get_trial_counts", "get_run_evidence", "replay_run",
            "get_run_dsr", "create_sweep", "get_sweep", "list_sweeps", "cancel_sweep", "list_local_strategies",
            "list_labels", "set_labels", "validate_factor", "get_run_analytics",
        ] {
            assert!(names.contains(&expected), "missing tool {}", expected);
        }
        assert!(names.iter().all(|name| !name.contains("grant")));
        assert!(!names.contains(&"probe"));
        for tool in arr {
            let name = tool["name"].as_str().unwrap();
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "tool {} inputSchema must be object", name);
            assert_mcp_safe(schema, name);
        }

        let bt = arr.iter().find(|t| t["name"] == "run_backtest").unwrap();
        assert!(bt["inputSchema"]["required"].as_array().unwrap().contains(&json!("hypothesis_id")));
        let eval = arr.iter().find(|t| t["name"] == "evaluate_factor").unwrap();
        assert!(eval["inputSchema"]["required"].as_array().unwrap().contains(&json!("hypothesis_id")));
        let strat_props = &bt["inputSchema"]["properties"]["strategy"]["properties"];
        assert!(strat_props.get("signals").is_some(), "StrategySpec.signals missing");
        let subprocess = strat_props["subprocess"]["properties"].as_object().unwrap();
        assert_eq!(subprocess.keys().map(String::as_str).collect::<Vec<_>>(), ["params", "strategy_id", "timeout_ms"]);
        assert!(strat_props["portfolio"]["properties"]["selection"]["properties"].get("type").is_some());
        let win_req = bt["inputSchema"]["properties"]["window"]["required"].as_array().unwrap();
        assert_eq!(win_req, &[json!("in_sample")], "out_of_sample should be optional in RunWindow");

        let sweep = arr.iter().find(|t| t["name"] == "create_sweep").unwrap();
        let props = &sweep["inputSchema"]["properties"];
        assert!(props["base"]["required"].as_array().unwrap().contains(&json!("hypothesis_id")));
        assert_eq!(props["kind"]["properties"]["type"]["enum"], json!(["grid", "walk_forward", "stability"]));
        assert_eq!(props["max_combinations"]["maximum"], 256);

        let rf = arr.iter().find(|t| t["name"] == "register_factor").unwrap();
        assert!(rf["description"].as_str().unwrap().contains("写公式前先读 qb://guides/factor-dsl"));
        let src_props = &rf["inputSchema"]["properties"]["source"]["properties"];
        assert_eq!(src_props["type"]["enum"], json!(["dsl", "artifact"]));
        assert!(rf["inputSchema"]["properties"].get("requires").is_none());
        assert_eq!(rf["inputSchema"]["properties"]["parent_factor_id"]["type"], "string");

        let symbols = arr.iter().find(|t| t["name"] == "get_run_symbols").unwrap();
        assert_eq!(symbols["inputSchema"]["properties"]["limit"]["minimum"], 1);
        let replay = &arr.iter().find(|t| t["name"] == "replay_run").unwrap()["inputSchema"];
        assert_eq!(replay["required"], json!(["run_id"]));
        assert_eq!(replay["properties"]["allow_dataset_drift"]["type"], "boolean");
        assert_eq!(replay["properties"]["allow_dataset_drift"]["default"], false);
        assert_eq!(replay["properties"]["allow_strategy_drift"]["type"], "boolean");
        assert_eq!(replay["properties"]["allow_strategy_drift"]["default"], false);
    }

    #[tokio::test]
    async fn replay_dataset_drift_is_explicit_and_independent() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fixtures = [
            (json!({"run_id":"saved"}), json!({"allow_artifact_drift":false}), false),
            (json!({"run_id":"saved","allow_artifact_drift":true}), json!({"allow_artifact_drift":true}), false),
            (json!({"run_id":"saved","allow_dataset_drift":false}), json!({"allow_artifact_drift":false,"allow_dataset_drift":false}), false),
            (json!({"run_id":"saved","allow_dataset_drift":true}), json!({"allow_artifact_drift":false,"allow_dataset_drift":true}), true),
        ];
        let expected = fixtures.clone();
        let server = tokio::spawn(async move {
            for (_, body, allowed) in expected {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line, "POST /api/v1/runs/saved/replay HTTP/1.1\r\n");
                let mut length = None;
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = Some(value.trim().parse().unwrap());
                    }
                }
                let mut bytes = vec![0; length.unwrap()];
                socket.read_exact(&mut bytes).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), body);
                let (status, payload) = if allowed {
                    ("201 Created", r#"{"warnings":["Dataset SHA-256 changed: sectors"],"drifted_datasets":["sectors"]}"#)
                } else {
                    ("409 Conflict", r#"{"error":"Dataset SHA-256 changed: sectors"}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                socket.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = engine_client().unwrap();
        for (args, _, allowed) in fixtures {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5), dispatch_tool(&client, &base, "replay_run", args),
            ).await.unwrap();
            if allowed {
                let body = result.unwrap();
                assert_eq!(body["warnings"], json!(["Dataset SHA-256 changed: sectors"]));
                assert_eq!(body["drifted_datasets"], json!(["sectors"]));
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("HTTP 409") && error.contains("sectors"), "{error}");
            }
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn research_dispatch_carries_actor_and_tool_headers_and_never_dispatches_grants() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fixtures = [
            ("list_instruments","GET /api/v2/sources/demo/instruments?q=OLD&limit=50",json!({"source_id":"demo","segments":true,"query":"OLD"}),None),
            ("list_instruments","GET /api/v2/sources/demo/gaps?symbol=US%3AOLD&limit=50",json!({"source_id":"demo","gap_symbol":"US:OLD"}),None),
            ("list_instruments","GET /api/v2/sources/demo/segments/seg_old/chart?snapshot=S&run_id=R&limit=50",json!({"source_id":"demo","segment_id":"seg_old","snapshot":"S","run_id":"R"}),None),
            ("list_hypotheses", "GET /api/v1/hypotheses?status=draft&family=two+words", json!({"status":"draft","family":"two words"}), None),
            ("create_hypothesis", "POST /api/v1/hypotheses", json!({"title":"Test","statement":"A claim"}), Some(json!({"title":"Test","statement":"A claim"}))),
            ("get_hypothesis", "GET /api/v1/hypotheses/study%2F2024", json!({"hypothesis_id":"study/2024"}), None),
            ("archive_hypothesis", "POST /api/v1/hypotheses/study/archive", json!({"hypothesis_id":"study"}), None),
            ("create_finding", "POST /api/v1/hypotheses/study/findings", json!({"hypothesis_id":"study","summary":"evidence","verdict":"supported"}), Some(json!({"summary":"evidence","verdict":"supported"}))),
            ("list_factor_evals", "GET /api/v1/factor-evals?hypothesis_id=study&factor_id=child", json!({"hypothesis_id":"study","factor_id":"child"}), None),
            ("evaluate_factor_horizons", "POST /api/v1/factors/family%2Fchild/evaluate_horizons",
                json!({"factor_id":"family/child","hypothesis_id":"study","horizons":[1,5]}),
                Some(json!({"hypothesis_id":"study","horizons":[1,5]}))),
            ("get_trial_counts", "GET /api/v1/trials", json!({}), None),
            ("get_run_dsr", "GET /api/v1/runs/saved/dsr", json!({"run_id":"saved"}), None),
            ("get_run_dsr", "GET /api/v1/runs/study%2F2024/dsr?segment=out_of_sample", json!({"run_id":"study/2024","segment":"out_of_sample"}), None),
            ("list_labels", "GET /api/v1/labels?kind=run&tag=alpha+%26+beta&include_archived=true", json!({"kind":"run","tag":"alpha & beta","include_archived":true}), None),
            ("set_labels", "PATCH /api/v1/labels/factor/study%2F2024%3F", json!({"kind":"factor","id":"study/2024?","archived":true}), Some(json!({"archived":true}))),
            ("validate_factor", "POST /api/v1/factors/validate", json!({"expression":"close","source_id":"prices"}), Some(json!({"expression":"close","source_id":"prices"}))),
            ("get_run_analytics", "GET /api/v1/runs/study%2F2024/analytics?segment=in_sample&rolling_bars=20", json!({"run_id":"study/2024","segment":"in_sample","rolling_bars":20}), None),
            ("create_sweep", "POST /api/v1/sweeps", json!({"base":{"hypothesis_id":"study"},"kind":{"type":"grid"}}), Some(json!({"base":{"hypothesis_id":"study"},"kind":{"type":"grid"}}))),
            ("get_sweep", "GET /api/v1/sweeps/study%2F2024", json!({"sweep_id":"study/2024"}), None),
            ("list_sweeps", "GET /api/v1/sweeps", json!({}), None),
            ("cancel_sweep", "POST /api/v1/sweeps/study/cancel", json!({"sweep_id":"study"}), None),
            ("get_run_evidence", "GET /api/v1/runs/saved/evidence", json!({"run_id":"saved"}), None),
            ("replay_run", "POST /api/v1/runs/saved/replay", json!({"run_id":"saved","allow_artifact_drift":true}), Some(json!({"allow_artifact_drift":true}))),
            ("replay_run", "POST /api/v1/runs/saved/replay", json!({"run_id":"saved","allow_strategy_drift":true}), Some(json!({"allow_artifact_drift":false,"allow_strategy_drift":true}))),
            ("list_local_strategies", "GET /api/v1/strategies/local", json!({}), None),
            ("run_backtest", "POST /api/v1/runs", json!({"strategy":{"created_by":"Claude"}}), Some(json!({"strategy":{"created_by":"Claude"}}))),
            ("register_factor", "POST /api/v1/factors", json!({"id":"child","parent_factor_id":"parent","created_by":" Codex "}), Some(json!({"id":"child","parent_factor_id":"parent","created_by":"Codex"}))),
            ("create_factor", "POST /api/v1/factors", json!({"id":"child","parent_factor_id":"parent"}), Some(json!({"id":"child","parent_factor_id":"parent","created_by":"Agent"}))),
            ("import_run", "POST /api/v1/runs/import", json!({}), Some(json!({"created_by":"Agent"}))),
            ("set_verdict", "PATCH /api/v1/runs/saved/verdict", json!({"run_id":"saved","verdict":"unreviewed"}), Some(json!({"run_id":"saved","verdict":"unreviewed"}))),
        ];
        let client_fixtures = fixtures.clone();
        let server = tokio::spawn(async move {
            for (tool, request, _, expected_body) in fixtures {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("{request} HTTP/1.1\r\n"));
                let mut headers = HashMap::new();
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                    headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
                }
                assert_eq!(headers["x-qb-actor"], "agent");
                assert_eq!(headers["x-qb-agent-tool"], tool);
                if let Some(expected) = expected_body {
                    let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
                    socket.read_exact(&mut bytes).await.unwrap();
                    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
                }
                socket.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
            }
        });
        let client = engine_client().unwrap();
        for (tool, _, args, _) in client_fixtures {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5), dispatch_tool(&client, &base, tool, args),
            ).await.unwrap().unwrap();
            assert_eq!(result, json!({}));
        }
        server.await.unwrap();
        for tool in ["oos-grants", "grant_oos", "grant_oos_budget"] {
            let error = dispatch_tool(&client, &base, tool, json!({"hypothesis_id":"study"})).await.unwrap_err();
            assert!(error.to_string().contains("unknown tool"));
        }
    }

    #[tokio::test]
    async fn trade_tools_use_total_count_header_and_fixed_result_objects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let fixtures = [
                ("/api/v1/runs/a/symbols?limit=50&sort_by=count", r#"[{"symbol":"US:A"}]"#),
                ("/api/v1/runs/a/trades?offset=0", r#"[{"id":"t1"}]"#),
                ("/api/v1/runs/a/trades?offset=7&limit=1", r#"[{"id":"t8"}]"#),
            ];
            for (path, body) in fixtures {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nX-Total-Count: 10\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy()
            .timeout(std::time::Duration::from_secs(5)).build().unwrap();
        let symbols = dispatch_tool(&client, &base, "get_run_symbols", json!({"run_id":"a","sort_by":"count"})).await.unwrap();
        assert_eq!(symbols, json!({"total":10,"symbols":[{"symbol":"US:A"}]}));
        let first = dispatch_tool(&client, &base, "query_trades", json!({"run_id":"a"})).await.unwrap();
        assert_eq!(first, json!({"total":10,"offset":0,"trades":[{"id":"t1"}]}));
        let later = dispatch_tool(&client, &base, "query_trades", json!({"run_id":"a","offset":7,"limit":1})).await.unwrap();
        assert_eq!(later, json!({"total":10,"offset":7,"trades":[{"id":"t8"}]}));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn horizon_tool_counts_series_per_horizon_unless_include_series_is_set() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line, "POST /api/v1/factors/child/evaluate_horizons HTTP/1.1\r\n");
                let mut headers = HashMap::new();
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                    headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
                }
                let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
                socket.read_exact(&mut bytes).await.unwrap();
                // include_series only shapes the tool's reply; the engine always sees the same request.
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({"hypothesis_id":"study"}));
                let body = json!({"horizons":[{
                    "horizon":5, "ic":0.1, "ic_t_stat_nw":2.5,
                    "ic_series":[{"date":"2024-01-02","value":0.1},{"date":"2024-01-03","value":0.2}],
                    "rank_ic_series":[{"date":"2024-01-02","value":0.3},{"date":"2024-01-03","value":0.4}],
                    "quantile_curves":[{"quantile":1,"label":"Q1","points":[{"date":"2024-01-02","value":1.0}]}]
                }]}).to_string();
                socket.get_mut().write_all(format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ).as_bytes()).await.unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy()
            .timeout(std::time::Duration::from_secs(5)).build().unwrap();
        let args = json!({"factor_id":"child","hypothesis_id":"study"});
        let counted = dispatch_tool(&client, &base, "evaluate_factor_horizons", args.clone()).await.unwrap();
        assert_eq!(counted["horizons"][0], json!({
            "horizon":5, "ic":0.1, "ic_t_stat_nw":2.5,
            "ic_series":{"points":2}, "rank_ic_series":{"points":2},
            "quantile_curves":[{"quantile":1,"label":"Q1","points":1}]
        }));
        let mut args = args;
        args["include_series"] = json!(true);
        let full = dispatch_tool(&client, &base, "evaluate_factor_horizons", args).await.unwrap();
        let item = &full["horizons"][0];
        assert_eq!(item["ic_series"].as_array().unwrap().len(), 2);
        assert_eq!(item["rank_ic_series"].as_array().unwrap().len(), 2);
        assert_eq!(item["quantile_curves"][0]["points"].as_array().unwrap().len(), 1);
        server.await.unwrap();
    }

    #[test]
    fn horizon_tool_schema_trades_forward_days_for_horizons() {
        let tools = tool_definitions();
        let tool = tools.as_array().unwrap().iter().find(|tool| tool["name"] == "evaluate_factor_horizons").unwrap();
        let schema = &tool["inputSchema"];
        assert_eq!(schema["required"], json!(["factor_id", "hypothesis_id"]));
        assert!(schema["properties"].get("forward_days").is_none());
        assert_eq!(schema["properties"]["horizons"]["default"], json!([1, 5, 10, 20]));
        assert_eq!(schema["properties"]["horizons"]["items"], json!({"type":"integer","minimum":1,"maximum":60}));
        assert_eq!(schema["properties"]["primary_horizon"]["default"], 5);
        assert_eq!(schema["properties"]["include_series"]["type"], "boolean");
    }
}
