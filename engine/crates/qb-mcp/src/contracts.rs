use super::*;
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::io::AsyncReadExt;

#[test]
fn tool_properties_match_checked_in_request_schemas() {
    macro_rules! spec {
        ($name:literal) => {
            include_str!(concat!("../../../../spec/", $name, ".schema.json"))
        };
    }

    // Tools with private server DTOs, GET query parameters or local-only inputs
    // have no corresponding published request schema.
    let contracts: &[(&str, &str, &[&str], &[&str])] = &[
        ("run_backtest", spec!("BacktestRequest"), &[], &[]),
        ("create_sweep", spec!("CreateSweepRequest"), &[], &[]),
        ("import_run", spec!("ImportRunRequest"), &[], &[]),
        (
            "create_hypothesis",
            spec!("CreateHypothesisRequest"),
            &[],
            &[],
        ),
        ("ui_focus", spec!("UiFocusCommand"), &[], &[]),
        // IDs in the HTTP path and response shaping are supplied through MCP arguments.
        ("replay_run", spec!("ReplayRequest"), &["run_id"], &[]),
        (
            "create_finding",
            spec!("CreateFindingRequest"),
            &["hypothesis_id"],
            &[],
        ),
        (
            "evaluate_factor",
            spec!("FactorEvalRequest"),
            &["factor_id", "include_series"],
            &[],
        ),
        (
            "factor_correlation",
            spec!("FactorCorrelationRequest"),
            &["include_series"],
            &[],
        ),
        // The engine derives required fields, factor scope and artifact coverage.
        (
            "register_factor",
            spec!("FactorSpec"),
            &[],
            &["requires", "scope", "coverage"],
        ),
    ];
    let definitions = tool_definitions();
    let tools = definitions.as_array().unwrap();
    for &(name, schema, extra, derived) in contracts {
        let schema: Value = serde_json::from_str(schema).unwrap();
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        let properties = |schema: &Value| -> BTreeSet<String> {
            schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        let mut expected = properties(&schema);
        for field in derived {
            assert!(
                expected.remove(*field),
                "{name}: stale omission for {field}"
            );
        }
        for field in extra {
            assert!(
                expected.insert((*field).into()),
                "{name}: stale MCP-only entry for {field}"
            );
        }
        assert_eq!(properties(&tool["inputSchema"]), expected, "{name}");
    }

    let source = tools
        .iter()
        .find(|tool| tool["name"] == "register_source")
        .unwrap();
    let properties = source["inputSchema"]["properties"].as_object().unwrap();
    assert!(
        properties["frequency"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("4h"))
    );
    assert!(
        properties["kind"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("events"))
    );
    for field in [
        "delay",
        "ffill_max_age",
        "field_aggregations",
        "bars_per_year",
    ] {
        assert!(
            properties.contains_key(field),
            "missing source property {field}"
        );
    }
}

#[tokio::test]
async fn guide_tools_share_resources_and_work_without_an_engine() {
    let mut messages = vec![json!({"id": 1, "method": "resources/list"})];
    for (uri, _, _) in GUIDES {
        let id = messages.len() + 1;
        messages.extend([
            json!({"id": id, "method": "resources/read", "params": {"uri": uri}}),
            json!({"id": id + 1, "method": "tools/call", "params": {
                "name": "get_guide", "arguments": {"topic": uri.strip_prefix(GUIDE_PREFIX).unwrap()}
            }}),
            json!({"id": id + 2, "method": "tools/call", "params": {
                "name": "get_guide", "arguments": {"topic": uri}
            }}),
        ]);
    }
    messages.push(
        json!({"id": messages.len() + 1, "method": "tools/call", "params": {
            "name": "get_guide", "arguments": {"topic": "unknown"}
        }}),
    );
    let input = messages
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let mut output = Vec::new();
    run_mcp(input.as_bytes(), &mut output, &|| async {
        panic!("reading guides should never initialize the engine");
    })
    .await
    .unwrap();
    let replies: Vec<Value> = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (index, (uri, title, guide)) in GUIDES.iter().enumerate() {
        let resource = &replies[0]["result"]["resources"][index];
        assert_eq!(resource["uri"], *uri);
        assert_eq!(resource["name"], *title);
        let read = &replies[1 + index * 3]["result"]["contents"][0]["text"];
        assert_eq!(read, &json!(guide()));
        for reply in &replies[2 + index * 3..=3 + index * 3] {
            assert_eq!(reply["result"]["isError"], false);
            assert_eq!(&reply["result"]["content"][0]["text"], read);
        }
    }
    assert_eq!(replies.last().unwrap()["result"]["isError"], true);
}

#[tokio::test]
async fn series_options_are_local_and_preserve_other_payload_fields() {
    let evaluation = json!({
        "factor_id": "a", "mean_ic": 0.05, "quantile_cagr": [0.1],
        "ic_series": [{"date": "2024-01-01", "value": 0.05}],
        "quantile_curves": [{"quantile": 1, "label": "Q1", "points": []}]
    });
    let mut compact_eval = evaluation.clone();
    compact_eval["ic_series"] = json!({"points": 1});
    compact_eval["quantile_curves"][0]["points"] = json!(0);

    let correlation = json!({
        "factor_ids": ["a", "b"], "sample_dates": 1,
        "value_corr": [[1.0, 0.5], [0.5, 1.0]], "ic_corr": [[1.0, 0.25], [0.25, 1.0]],
        "mean_rank_ic": [0.05, 0.02]
    });

    let chart = json!({
        "symbol": "US:A", "source_id": "demo", "frequency": "1d",
        "candles": [{"time": "2024-01-01"}, {"time": "2024-01-02"}],
        "trades": [{"date": "2024-01-02", "id": "t1"}], "total_trades": 3,
        "annotations": [{"time": "2024-01-02", "title": "note"}],
        "overlays": [],
        "sub_series": [{"id": "a", "name": "A", "points": [
            {"date": "2024-01-01", "value": 1.0}, {"date": "2024-01-02", "value": 2.0}
        ]}]
    });
    let mut sliced_chart = chart.clone();
    sliced_chart["candles"] = json!([chart["candles"][1]]);
    sliced_chart["sub_series"][0]["points"] = json!([chart["sub_series"][0]["points"][1]]);
    let mut compact_chart = sliced_chart.clone();
    compact_chart["candles"] = json!({"points": 1});
    compact_chart["trades"] = json!({"points": 1});
    compact_chart["sub_series"][0]["points"] = json!(1);
    let datasets = json!([{"id": "sector", "fields": ["sector"], "row_count": 8}]);

    let cases = [
        (
            "evaluate_factor",
            "POST /api/v1/factors/a/evaluate",
            json!({
                "factor_id": "a", "hypothesis_id": "study", "timeframe": "4h"
            }),
            evaluation.clone(),
            evaluation,
            compact_eval,
        ),
        (
            "factor_correlation",
            "POST /api/v1/factors/correlation",
            json!({
                "factor_ids": ["a", "b"], "timeframe": "4h"
            }),
            correlation.clone(),
            correlation.clone(),
            correlation,
        ),
        (
            "get_chart_bundle",
            "GET /api/v1/chart/US:A",
            json!({
                "instrument_id": "US:A", "max_bars": 1
            }),
            chart,
            sliced_chart,
            compact_chart,
        ),
        (
            "list_datasets",
            "GET /api/v1/datasets",
            json!({}),
            datasets.clone(),
            datasets.clone(),
            datasets,
        ),
    ];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let client = engine_client().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        for (tool, route, arguments, response, full, compact) in cases {
            let flags: &[Option<bool>] = if tool == "list_datasets" {
                &[None]
            } else {
                &[None, Some(false), Some(true)]
            };
            for flag in flags {
                let mut request_args = arguments.clone();
                if let Some(flag) = flag {
                    request_args["include_series"] = json!(flag);
                }
                let post_body = route.starts_with("POST").then_some(&arguments);
                let (result, ()) = tokio::join!(
                    dispatch_tool(&client, &base, tool, request_args),
                    respond(&listener, route, post_body, &response)
                );
                assert_eq!(
                    &result.unwrap(),
                    if *flag == Some(true) { &full } else { &compact },
                    "{tool} {flag:?}"
                );
            }
        }
        assert!(
            dispatch_tool(
                &client,
                &base,
                "evaluate_factor",
                json!({"include_series": "true"})
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("include_series must be a boolean")
        );
    })
    .await
    .unwrap();
}

async fn respond(
    listener: &tokio::net::TcpListener,
    route: &str,
    post_body: Option<&Value>,
    response: &Value,
) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    assert_eq!(line, format!("{route} HTTP/1.1\r\n"));
    let mut size = 0;
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(length) = line.strip_prefix("content-length: ") {
            size = length.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; size];
    socket.read_exact(&mut body).await.unwrap();
    if let Some(expected) = post_body {
        assert_eq!(&serde_json::from_slice::<Value>(&body).unwrap(), expected);
    } else {
        assert!(body.is_empty());
    }
    let response = response.to_string();
    socket
        .get_mut()
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
                response.len(),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}
