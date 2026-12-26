use crate::{ApiError, EngineState, blocking, err_resp};
use anyhow::Result;
use arrow_array::{
    ArrayRef, BooleanArray, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use qb_data::{MarketPanel, UniverseSel};
use qb_schema::{PanelRequest, Timeframe};
use std::{
    collections::{HashMap, HashSet},
    io,
    ops::Deref,
    sync::Arc,
};
use tokio::sync::mpsc;

const MAX_PANEL_CELLS: u128 = 50_000_000;
const CHUNK_DATES: usize = 64;
const QUEUED_CHUNKS: usize = 4;
const ARROW_STREAM: &str = "application/vnd.apache.arrow.stream";
const DEFAULT_FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];
const KEY_COLUMNS: [&str; 3] = ["symbol", "ts", "member"];

pub(super) async fn export_panel_handler(
    State(st): State<Arc<EngineState>>,
    Json(req): Json<PanelRequest>,
) -> Result<Response, ApiError> {
    let fields = requested_fields(req.fields)?;
    let (panel, fields, timezone) = blocking(&st, move |st| {
        let binding = st.bind(req.universe_id.as_deref(), req.source_id.as_deref())?;
        let panel = st.data.factor_panel_at(
            &binding.source_id,
            &UniverseSel::Registered(binding.universe_id),
            req.start.as_deref(),
            req.end.as_deref(),
            &req.extra_symbols,
            &fields,
            req.timeframe,
        )?;
        let timezone = st
            .data
            .source_info(&binding.source_id, false)
            .map(|info| info.timezone)
            .unwrap_or_else(|_| "UTC".into());
        Ok((panel, fields, timezone))
    })
    .await?;
    panel_response(panel, &fields, timezone, MAX_PANEL_CELLS)
}

fn requested_fields(mut fields: Vec<String>) -> Result<Vec<String>, ApiError> {
    if fields.is_empty() {
        return Ok(DEFAULT_FIELDS.map(str::to_owned).to_vec());
    }
    if let Some(field) = fields.iter().find(|f| KEY_COLUMNS.contains(&f.as_str())) {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            format!("'{field}' is a reserved panel column"),
        ));
    }
    let mut seen = HashSet::new();
    fields.retain(|field| seen.insert(field.clone()));
    Ok(fields)
}

fn panel_response(
    panel: impl Deref<Target = MarketPanel> + Send + 'static,
    fields: &[String],
    timezone: String,
    max_cells: u128,
) -> Result<Response, ApiError> {
    let ts_type = match panel.timeframe {
        Timeframe::D1 | Timeframe::W1 => DataType::Date32,
        Timeframe::H4 => DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
    };
    let mut columns = vec![
        Field::new(KEY_COLUMNS[0], DataType::Utf8, false),
        Field::new(KEY_COLUMNS[1], ts_type, false),
        Field::new(KEY_COLUMNS[2], DataType::Boolean, false),
    ];
    for name in fields {
        let data_type = if panel.field(name).is_some() {
            DataType::Float64
        } else if panel.categorical_field(name).is_some() {
            DataType::Utf8
        } else {
            return Err(err_resp(
                StatusCode::BAD_REQUEST,
                format!("panel has no field '{name}'"),
            ));
        };
        columns.push(Field::new(name, data_type, true));
    }

    let n_cols = 3usize.saturating_add(fields.len());
    let total_cells = (panel.n_dates() as u128) * (panel.n_symbols() as u128) * (n_cols as u128);
    if total_cells > max_cells {
        return Err(err_resp(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "panel has {total_cells} cells (limit {max_cells}); narrow the date range (start/end) or request fewer fields (fields)"
            ),
        ));
    }

    let schema = Arc::new(Schema::new_with_metadata(
        columns,
        HashMap::from([
            ("source_id".into(), panel.source_id.clone()),
            ("universe_id".into(), panel.universe_id.clone()),
            ("timezone".into(), timezone),
            ("timeframe".into(), panel.timeframe.to_string()),
        ]),
    ));
    let (tx, rx) = mpsc::channel::<Bytes>(QUEUED_CHUNKS);
    let worker = tokio::task::spawn_blocking(move || write_panel(&panel, schema, tx));
    let body = Body::from_stream(stream::unfold(Some((rx, worker)), |state| async move {
        let (mut rx, worker) = state?;
        if let Some(bytes) = rx.recv().await {
            return Some((Ok(bytes), Some((rx, worker))));
        }
        // An encoding failure ends the HTTP stream with an error instead of a clean EOF.
        match worker.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some((Err(io::Error::other(error)), None)),
            Err(error) => Some((Err(io::Error::other(error)), None)),
        }
    }));
    Ok(([(header::CONTENT_TYPE, ARROW_STREAM)], body).into_response())
}

fn write_panel(panel: &MarketPanel, schema: SchemaRef, tx: mpsc::Sender<Bytes>) -> Result<()> {
    let mut writer = StreamWriter::try_new(Vec::new(), &schema)?;
    if tx
        .blocking_send(Bytes::from(std::mem::take(writer.get_mut())))
        .is_err()
    {
        return Ok(());
    }

    let mut symbols: Vec<_> = (0..panel.n_symbols()).collect();
    symbols.sort_unstable_by_key(|&s| &panel.symbols[s]);
    // The shared panel builder already orders dates chronologically.
    for (chunk, bars) in panel.bars.chunks(CHUNK_DATES).enumerate() {
        if tx.is_closed() {
            return Ok(());
        }
        let start = chunk * CHUNK_DATES;
        let rows: Vec<_> = (start..start + bars.len())
            .flat_map(|t| symbols.iter().map(move |&s| panel.idx(t, s)))
            .filter(|&idx| panel.member[idx] || panel.close[idx].is_finite())
            .collect();
        if rows.is_empty() {
            continue;
        }

        let n = panel.n_symbols();
        let row_bars = rows.iter().map(|&idx| bars[idx / n - start]);
        let ts: ArrayRef = match panel.timeframe {
            Timeframe::D1 | Timeframe::W1 => Arc::new(Date32Array::from_iter_values(
                row_bars.map(|bar| (bar / 86_400_000) as i32),
            )),
            Timeframe::H4 => Arc::new(TimestampMillisecondArray::from_iter_values(row_bars).with_timezone("UTC")),
        };
        let mut arrays: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|&idx| &panel.symbols[idx % n]),
            )),
            ts,
            Arc::new(
                rows.iter()
                    .map(|&idx| Some(panel.member[idx]))
                    .collect::<BooleanArray>(),
            ),
        ];
        for field in schema.fields().iter().skip(KEY_COLUMNS.len()) {
            if let Some(values) = panel.field(field.name()) {
                arrays.push(Arc::new(
                    rows.iter()
                        .map(|&idx| values[idx].is_finite().then_some(values[idx]))
                        .collect::<Float64Array>(),
                ));
            } else {
                let values = panel
                    .categorical_field(field.name())
                    .expect("validated panel field");
                arrays.push(Arc::new(
                    rows.iter()
                        .map(|&idx| values.get(idx))
                        .collect::<StringArray>(),
                ));
            }
        }
        writer.write(&RecordBatch::try_new(schema.clone(), arrays)?)?;
        if tx
            .blocking_send(Bytes::from(std::mem::take(writer.get_mut())))
            .is_err()
        {
            return Ok(());
        }
    }

    writer.finish()?;
    let _ = tx.blocking_send(Bytes::from(std::mem::take(writer.get_mut())));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::Array;
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Date32Type, Float64Type, TimestampMillisecondType};
    use arrow_ipc::reader::StreamReader;
    use axum::body::to_bytes;
    use chrono::NaiveDate;
    use qb_data::{CategoricalColumn, MISSING_CATEGORY};
    use qb_schema::{ExecutionConfig, RunWindow, TradeRecord, TradeSide};
    use serde_json::json;
    use std::{convert::Infallible, fs, future::poll_fn, path::PathBuf, time::Duration};

    fn fixture(n_dates: usize) -> MarketPanel {
        let first = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let dates = (0..n_dates)
            .map(|day| (first + chrono::Days::new(day as u64)).to_string())
            .collect();
        let mut panel = MarketPanel::from_prices(
            dates,
            ["US:Z", "US:M", "US:B", "US:A"].map(str::to_owned).to_vec(),
            [11.0, f64::NAN, f64::NAN, 20.0].repeat(n_dates),
            [11.0, f64::NAN, f64::NAN, 20.0].repeat(n_dates),
            vec![0.0; 4 * n_dates],
            [false, true, false, true].repeat(n_dates),
        );
        panel.source_id = "bars".into();
        panel.universe_id = "pit".into();
        panel.categorical.insert(
            "sector".into(),
            CategoricalColumn {
                dict: vec!["".into(), "Industry".into()],
                codes: [0, MISSING_CATEGORY, MISSING_CATEGORY, 1].repeat(n_dates),
            },
        );
        panel
    }

    #[tokio::test]
    async fn panel_stream_preserves_pit_order_nulls_and_metadata_across_chunks() {
        let fields =
            requested_fields(["sector", "close", "sector"].map(str::to_owned).to_vec()).unwrap();
        let mut panel = fixture(CHUNK_DATES + 1);
        let joins_on_last_date = panel.idx(CHUNK_DATES, 0);
        panel.member[joins_on_last_date] = true;
        let response = panel_response(
            Arc::new(panel),
            &fields,
            "America/New_York".into(),
            MAX_PANEL_CELLS,
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], ARROW_STREAM);

        let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
        let reader = StreamReader::try_new(bytes.as_ref(), None).unwrap();
        assert_eq!(
            reader.schema().fields().as_ref(),
            [
                Field::new("symbol", DataType::Utf8, false),
                Field::new("ts", DataType::Date32, false),
                Field::new("member", DataType::Boolean, false),
                Field::new("sector", DataType::Utf8, true),
                Field::new("close", DataType::Float64, true),
            ]
            .map(Arc::new)
            .as_slice()
        );
        assert_eq!(
            reader.schema().metadata(),
            &HashMap::from([
                ("source_id".into(), "bars".into()),
                ("universe_id".into(), "pit".into()),
                ("timezone".into(), "America/New_York".into()),
                ("timeframe".into(), "1d".into()),
            ])
        );

        let batches = reader.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            batches
                .iter()
                .map(RecordBatch::num_rows)
                .collect::<Vec<_>>(),
            [3 * CHUNK_DATES, 3]
        );
        let first_day = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap().to_epoch_days();
        for (chunk, batch) in batches.iter().enumerate() {
            let symbol = batch.column(0).as_string::<i32>();
            let day = batch.column(1).as_primitive::<Date32Type>();
            let member = batch.column(2).as_boolean();
            let sector = batch.column(3).as_string::<i32>();
            let close = batch.column(4).as_primitive::<Float64Type>();
            for (row, (sym, is_member, category, price)) in [
                ("US:A", true, Some("Industry"), Some(20.0)),
                ("US:M", true, None, None),
                ("US:Z", false, Some(""), Some(11.0)),
            ]
            .into_iter()
            .cycle()
            .take(batch.num_rows())
            .enumerate()
            {
                assert_eq!(symbol.value(row), sym);
                assert_eq!(
                    day.value(row),
                    first_day + (chunk * CHUNK_DATES + row / 3) as i32
                );
                assert_eq!(
                    member.value(row),
                    is_member || (chunk == 1 && sym == "US:Z")
                );
                assert_eq!((!sector.is_null(row)).then(|| sector.value(row)), category);
                assert_eq!((!close.is_null(row)).then(|| close.value(row)), price);
            }
        }
    }

    #[tokio::test]
    async fn empty_panel_stream_has_schema_metadata_and_eos() {
        let fields = requested_fields(vec![]).unwrap();
        assert_eq!(fields, DEFAULT_FIELDS);
        let response =
            panel_response(Arc::new(fixture(0)), &fields, "UTC".into(), MAX_PANEL_CELLS).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(bytes.ends_with(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]));
        let mut reader = StreamReader::try_new(bytes.as_ref(), None).unwrap();
        let schema = reader.schema();
        assert_eq!(schema.fields().len(), 8);
        assert_eq!(schema.metadata()["source_id"], "bars");
        assert_eq!(schema.metadata()["universe_id"], "pit");
        assert_eq!(schema.metadata()["timezone"], "UTC");
        assert!(reader.next().is_none());
    }

    #[test]
    fn panel_rejects_unknown_fields_and_limits_cells_before_streaming() {
        let panel = Arc::new(fixture(2));
        let (status, Json(error)) = panel_response(
            panel.clone(),
            &["unknown".into()],
            "UTC".into(),
            MAX_PANEL_CELLS,
        )
        .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error["error"].as_str().unwrap().contains("unknown"));
        let (status, Json(error)) =
            panel_response(panel, &["close".into()], "UTC".into(), 31).unwrap_err();
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let error = error["error"].as_str().unwrap();
        for hint in ["32 cells", "start/end", "fewer fields"] {
            assert!(error.contains(hint));
        }
    }

    #[tokio::test]
    async fn four_hour_stream_keeps_utc_milliseconds_and_source_metadata() {
        let mut panel = fixture(2);
        panel.timeframe = Timeframe::H4;
        panel.bars = vec![-1, 14_399_999];
        panel.bar_to_idx = panel.bars.iter().enumerate().map(|(i, &bar)| (bar, i)).collect();
        let response = panel_response(Arc::new(panel), &[], "America/New_York".into(), MAX_PANEL_CELLS).unwrap();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let mut reader = StreamReader::try_new(bytes.as_ref(), None).unwrap();
        assert_eq!(reader.schema().metadata()["timeframe"], "4h");
        assert_eq!(reader.schema().metadata()["timezone"], "America/New_York");
        let batch = reader.next().unwrap().unwrap();
        let ts = batch.column_by_name("ts").unwrap();
        assert_eq!(ts.data_type(), &DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())));
        assert_eq!(ts.as_primitive::<TimestampMillisecondType>().values().as_ref(), [-1, -1, -1, 14_399_999, 14_399_999, 14_399_999]);
        assert!(reader.next().is_none());
    }

    #[tokio::test]
    async fn stream_writer_stops_when_a_backpressured_receiver_disconnects() {
        let (tx, rx) = mpsc::channel(QUEUED_CHUNKS);
        let writer = tokio::task::spawn_blocking(move || {
            let panel = fixture(CHUNK_DATES * (QUEUED_CHUNKS + 1));
            let schema = Arc::new(Schema::new(vec![
                Field::new("symbol", DataType::Utf8, false),
                Field::new("ts", DataType::Date32, false),
                Field::new("member", DataType::Boolean, false),
            ]));
            write_panel(&panel, schema, tx)
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while rx.len() < QUEUED_CHUNKS {
                assert!(!writer.is_finished());
                tokio::task::yield_now().await;
            }
            assert!(!writer.is_finished());
            drop(rx);
            writer.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let root =
                Self(std::env::temp_dir().join(format!("qb-panel-{}", uuid::Uuid::new_v4())));
            fs::create_dir(&root.0).unwrap();
            fs::write(
                root.0.join("quant-bench.toml"),
                "[workspace]\nname = 'Test'\n",
            )
            .unwrap();
            root
        }

        fn load(&self) -> Arc<EngineState> {
            EngineState::load_with_registry(&self.0, &self.0.join("registry.toml")).unwrap()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    async fn post_json(
        mut app: impl axum::ServiceExt<axum::extract::Request, Response = Response, Error = Infallible>,
        path: &str,
        payload: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let request = axum::extract::Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        poll_fn(|cx| app.poll_ready(cx)).await.unwrap();
        let response = app.call(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn panel_route_returns_json_400_for_invalid_bindings_and_reserved_columns() {
        let root = TestDir::new();
        fs::write(
            root.0.join("registry.toml"),
            "[universes.pit]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A']\n",
        )
        .unwrap();
        let mut app = crate::build_router(root.load());
        for (payload, hint) in [
            (json!({}), "no universe given"),
            (json!({"universe_id": "missing"}), "universe 'missing'"),
            (
                json!({"universe_id": "pit", "source_id": "missing"}),
                "source 'missing'",
            ),
            (
                json!({"fields": ["symbol"]}),
                "'symbol' is a reserved panel column",
            ),
            (json!({"fields": ["ts"]}), "'ts' is a reserved panel column"),
            (
                json!({"fields": ["member"]}),
                "'member' is a reserved panel column",
            ),
        ] {
            let (status, body) = post_json(app.as_service(), "/api/v1/panel", payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"].as_str().unwrap().contains(hint));
        }
    }

    #[tokio::test]
    async fn register_factor_accepts_python_parquet_artifact_payload() {
        let root = TestDir::new();
        let artifacts = root.0.join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let state = root.load();

        // Reuse the store's Parquet writer to provide a date, symbol and numeric value.
        let panel = fixture(3);
        let spec = serde_json::from_value(json!({
            "id": "seed", "name": "Seed",
            "signals": [{"factor_id": "close", "weight": 1.0}],
            "portfolio": {"direction": "long_only", "selection": {"type": "top_n", "n": 1},
                          "weighting": "equal", "rebalance": "daily"}
        }))
        .unwrap();
        let context = qb_backtest::RunContext {
            window: RunWindow {
                in_sample: [panel.bar_label(0), panel.bar_label(2)],
                ..Default::default()
            },
            benchmark: "US:A".into(),
            execution: ExecutionConfig::preset("US"),
            cost_sensitivity_bps: vec![],
        };
        let summary = qb_backtest::run_backtest(
            &panel,
            &HashMap::from([("close".into(), &panel.close)]),
            &spec,
            &context,
            "test",
            0,
        )
        .unwrap()
        .summary;
        let trade = TradeRecord {
            segment: None,
            id: "trade".into(),
            run_id: summary.run_id.clone(),
            date: "2024-01-02".into(),
            symbol: "US:A".into(),
            side: TradeSide::Buy,
            price: 20.0,
            weight_before: 0.0,
            weight_after: 1.0,
            weight_delta: 1.0,
            realized_pnl_pct: None,
            holding_days: None,
            reason: String::new(),
            quantity: None,
            partial: None,
        };
        state.store.save_run(&summary, &[], &[trade]).unwrap();
        fs::copy(
            state
                .config
                .state_dir_path(&root.0)
                .join("runs")
                .join(&summary.run_id)
                .join("trades.parquet"),
            artifacts.join("python-score.parquet"),
        )
        .unwrap();

        let payload = json!({
            "id": "python-score", "name": "Python score", "description": "",
            "category": "custom", "tags": [], "created_by": "python",
            "source": {
                "type": "artifact", "path": "artifacts/python-score.parquet",
                "date_col": "date", "symbol_col": "symbol", "value_col": "price"
            }
        });
        let (status, registered) = post_json(
            crate::build_router(state.clone()),
            "/api/v1/factors",
            payload.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(registered["source"], payload["source"]);
        assert_eq!(registered["coverage"]["symbols"], 1);
        assert_eq!(
            registered["coverage"]["date_range"],
            json!(["2024-01-02", "2024-01-02"])
        );
        assert!(state.store.get_factor("python-score").unwrap().is_some());
    }
}
