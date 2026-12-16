use anyhow::Result;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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

        let resp = match method {
            "initialize" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "quant-bench-mcp", "version": "0.1.0" }
                }
            })),
            "notifications/initialized" => None,
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            })),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let call_res = dispatch_tool(&client, &base_url, name, args).await;
                let result = match call_res {
                    Ok(v) => json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
                        "isError": false
                    }),
                    Err(e) => json!({
                        "content": [{ "type": "text", "text": format!("Error: {}", e) }],
                        "isError": true
                    }),
                };
                Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
            _ => id.map(|req_id| {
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

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_datasets",
            "description": "List datasets, symbols, and date ranges in the current quant-bench workspace.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "list_factors",
            "description": "List all registered DSL and external artifact factors.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "register_factor",
            "description": "Register a new DSL factor or external CSV artifact factor.",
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
            "name": "evaluate_factor",
            "description": "Compute single-factor IC, RankIC, ICIR, turnover, and quantile CAGR on a dataset.",
            "inputSchema": {
                "type": "object",
                "required": ["factor_id", "dataset_id"],
                "properties": {
                    "factor_id": { "type": "string" },
                    "dataset_id": { "type": "string" },
                    "forward_days": { "type": "integer", "default": 5 },
                    "quantiles": { "type": "integer", "default": 5 }
                }
            }
        },
        {
            "name": "run_backtest",
            "description": "Execute a StrategySpec backtest with strict T+1 execution, transaction cost sensitivity, and OOS snooping tracking.",
            "inputSchema": { "type": "object" }
        },
        {
            "name": "list_runs",
            "description": "List all backtest runs with IS/OOS metrics, benchmark comparison, and verdict.",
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
                    "symbol": { "type": "string" },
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
            "description": "Pin a text annotation onto a symbol's candlestick chart at a specific date.",
            "inputSchema": {
                "type": "object",
                "required": ["symbol", "time", "title"],
                "properties": {
                    "run_id": { "type": "string" },
                    "symbol": { "type": "string" },
                    "time": { "type": "string" },
                    "severity": { "type": "string", "enum": ["info", "positive", "warning", "critical"] },
                    "title": { "type": "string" },
                    "body": { "type": "string" }
                }
            }
        },
        {
            "name": "ui_get_context",
            "description": "Read the current human viewport context from the macOS app (active tab, run, symbol, visible range, selected trade, brushed range).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "ui_focus",
            "description": "Drive the macOS UI to switch tabs, load a symbol/run chart, zoom to a date range, and highlight a trade.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": { "type": "string" },
                    "dataset_id": { "type": "string" },
                    "run_id": { "type": "string" },
                    "factor_id": { "type": "string" },
                    "symbol": { "type": "string" },
                    "visible_range": { "type": "array", "items": { "type": "string" } },
                    "highlight_trade_id": { "type": "string" },
                    "message": { "type": "string" }
                }
            }
        }
    ])
}

async fn dispatch_tool(
    client: &reqwest::Client,
    base: &str,
    name: &str,
    args: Value,
) -> Result<Value> {
    let url = |path: &str| format!("{}{}", base.trim_end_matches('/'), path);
    let resp = match name {
        "list_datasets" => client.get(url("/api/v1/workspace")).send().await?,
        "list_factors" => client.get(url("/api/v1/factors")).send().await?,
        "register_factor" => client.post(url("/api/v1/factors")).json(&args).send().await?,
        "evaluate_factor" => {
            let fid = args["factor_id"].as_str().unwrap_or("");
            client
                .post(url(&format!("/api/v1/factors/{}/evaluate", fid)))
                .json(&args)
                .send()
                .await?
        }
        "run_backtest" => client.post(url("/api/v1/runs")).json(&args).send().await?,
        "list_runs" => client.get(url("/api/v1/runs")).send().await?,
        "query_trades" => {
            let rid = args["run_id"].as_str().unwrap_or("");
            let mut req = client.get(url(&format!("/api/v1/runs/{}/trades", rid)));
            if let Some(s) = args.get("symbol").and_then(|v| v.as_str()) {
                req = req.query(&[("symbol", s)]);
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
        "set_verdict" => {
            let rid = args["run_id"].as_str().unwrap_or("");
            client
                .patch(url(&format!("/api/v1/runs/{}/verdict", rid)))
                .json(&args)
                .send()
                .await?
        }
        "add_annotation" => client.post(url("/api/v1/annotations")).json(&args).send().await?,
        "ui_get_context" => client.get(url("/api/v1/ui/context")).send().await?,
        "ui_focus" => client.post(url("/api/v1/ui/focus")).json(&args).send().await?,
        _ => anyhow::bail!("unknown tool '{}'", name),
    };
    let status = resp.status();
    let body: Value = resp.json().await?;
    if !status.is_success() {
        anyhow::bail!("HTTP {}: {}", status, body);
    }
    Ok(body)
}
