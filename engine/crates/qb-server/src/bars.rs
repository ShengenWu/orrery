use crate::{
    ApiError, EngineState, blocking, err_resp, intraday_bars_per_day, intraday_trading_days,
};
use anyhow::{Context, Result, bail, ensure};
use arrow_array::{
    Array, ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Days, NaiveDate};
use futures_util::{StreamExt, stream};
use qb_data::{
    DataManager,
    panel::bar_window_bounds,
    sources::{TOTAL_RETURN_DIVIDEND_WARNING, suppresses_dividends},
};
use qb_schema::{BarsRequest, Timeframe, bars_per_day};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    ops::Range,
    pin::pin,
    sync::Arc,
    task::{Context as TaskContext, Poll, Wake, Waker},
    thread,
};
use tokio::sync::mpsc;

const DEFAULT_MAX_ROWS: u64 = 5_000_000;
const MAX_SYMBOLS: usize = 500;
const MILLIS_PER_DAY: i64 = 86_400_000;
const DEFAULT_FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];

pub(super) async fn export_bars_handler(
    State(st): State<Arc<EngineState>>,
    req: Result<Json<BarsRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = req.map_err(|error| err_resp(StatusCode::BAD_REQUEST, error.body_text()))?;
    let (export, estimated_rows) = blocking(&st, move |st| prepare_export(&st.data, req)).await?;
    if estimated_rows > u128::from(export.max_rows) {
        return Err(err_resp(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "estimated {estimated_rows} bar rows exceed max_rows ({}); narrow start/end or request fewer symbols",
                export.max_rows
            ),
        ));
    }

    // Start the producer when the body is first polled so an unused response never reads bars.
    let body = Body::from_stream(
        stream::once(async move {
            let (tx, rx) = mpsc::channel::<Bytes>(4);
            let worker = tokio::task::spawn_blocking(move || export.write(&st.data, tx));
            stream::unfold(Some((rx, worker)), |state| async move {
                let (mut rx, worker) = state?;
                if let Some(bytes) = rx.recv().await {
                    return Some((Ok(bytes), Some((rx, worker))));
                }
                match worker.await {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some((Err(io::Error::other(error)), None)),
                    Err(error) => Some((Err(io::Error::other(error)), None)),
                }
            })
        })
        .flatten(),
    );
    Ok((
        [(header::CONTENT_TYPE, "application/vnd.apache.arrow.stream")],
        body,
    )
        .into_response())
}

struct BarsExport {
    source_id: String,
    symbols: Vec<String>,
    fields: Vec<String>,
    schema: SchemaRef,
    bounds: Range<i64>,
    first_date: NaiveDate,
    last_date: NaiveDate,
    chunk_days: u64,
    max_rows: u64,
    suppress_dividends: bool,
}

fn prepare_export(data: &DataManager, mut req: BarsRequest) -> Result<(BarsExport, u128)> {
    ensure!(
        !req.source_id.trim().is_empty(),
        "source_id must be nonempty"
    );
    let adjustment = data.registry().source(&req.source_id)?.adjustment.clone();
    ensure!(
        !req.symbols.is_empty() && req.symbols.iter().all(|symbol| !symbol.trim().is_empty()),
        "symbols must contain at least one symbol and no empty symbols"
    );
    let mut seen = HashSet::new();
    req.symbols.retain(|symbol| seen.insert(symbol.clone()));
    ensure!(
        req.symbols.len() <= MAX_SYMBOLS,
        "at most {MAX_SYMBOLS} distinct symbols are allowed"
    );

    let bounds = bar_window_bounds(&req.start, &req.end)?;
    let first_date = DateTime::from_timestamp_millis(bounds.start)
        .context("window start is outside the supported UTC range")?
        .date_naive();
    let last_date = DateTime::from_timestamp_millis(bounds.end - 1)
        .context("window end is outside the supported UTC range")?
        .date_naive();
    let max_rows = req.max_rows.unwrap_or(DEFAULT_MAX_ROWS);
    ensure!(max_rows > 0, "max_rows must be positive");

    if req.fields.is_empty() {
        req.fields = DEFAULT_FIELDS.map(str::to_owned).to_vec();
    }
    seen.clear();
    req.fields.retain(|field| seen.insert(field.clone()));
    if let Some(field) = req
        .fields
        .iter()
        .find(|field| matches!(field.as_str(), "symbol" | "ts"))
    {
        bail!("'{field}' is a reserved bars column");
    }

    let desc = data.describe(&req.source_id)?;
    ensure!(
        matches!(desc.market.as_str(), "US" | "CN" | "HK" | "CRYPTO"),
        "unsupported bar market '{}'",
        desc.market
    );
    let (bars_per_day, chunk_days) = match desc.frequency.as_str() {
        "1d" | "1w" => (1, 365),
        "4h" => (bars_per_day(&desc.market, Timeframe::H4).unwrap(), 365),
        fine @ ("15m" | "1h") => (intraday_bars_per_day(&desc.market, fine), 84),
        fine @ ("5m" | "1m") => (intraday_bars_per_day(&desc.market, fine), 14),
        frequency => bail!("unsupported bar frequency '{frequency}'"),
    };
    let trading_days = intraday_trading_days(&desc.market, first_date, last_date);
    let estimated_rows = (trading_days as u128)
        .saturating_mul(bars_per_day as u128)
        .saturating_mul(req.symbols.len() as u128);

    let mut columns = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            false,
        ),
    ];
    for field in &req.fields {
        let data_type = if desc.categorical_fields.contains(field) {
            DataType::Utf8
        } else if desc.fields.contains(field) {
            DataType::Float64
        } else {
            bail!("source '{}' has no field '{field}'", req.source_id);
        };
        columns.push(Field::new(field, data_type, true));
    }
    let suppress_dividends =
        suppresses_dividends(&adjustment) && req.fields.iter().any(|field| field == "dividend");
    let mut metadata = HashMap::from([
        ("source_id".into(), req.source_id.clone()),
        ("frequency".into(), desc.frequency),
        ("timezone".into(), desc.timezone),
        ("adjustment".into(), adjustment),
    ]);
    if suppress_dividends {
        metadata.insert("warning".into(), TOTAL_RETURN_DIVIDEND_WARNING.into());
    }

    Ok((
        BarsExport {
            source_id: req.source_id,
            symbols: req.symbols,
            fields: req.fields,
            schema: Arc::new(Schema::new_with_metadata(columns, metadata)),
            bounds,
            first_date,
            last_date,
            chunk_days,
            max_rows,
            suppress_dividends,
        },
        estimated_rows,
    ))
}

impl BarsExport {
    fn write(&self, data: &DataManager, tx: mpsc::Sender<Bytes>) -> Result<()> {
        let mut writer = StreamWriter::try_new(Vec::new(), &self.schema)?;
        if tx
            .blocking_send(Bytes::from(std::mem::take(writer.get_mut())))
            .is_err()
        {
            return Ok(());
        }

        let waker = Waker::from(Arc::new(WriterWake(thread::current())));
        let mut emitted_rows = 0;
        let mut start = self.first_date;
        loop {
            // Wait for output capacity before the next adapter call. This is the only sender.
            if wait_for_capacity(&tx, &waker).is_err() || tx.is_closed() {
                return Ok(());
            }
            let days_left = (self.last_date - start).num_days() as u64;
            let end = start + Days::new(days_left.min(self.chunk_days - 1));
            let chunk = data.read_raw_chunk(
                &self.source_id,
                Some(self.symbols.clone()),
                Some(start.format("%Y-%m-%d").to_string()),
                Some(end.format("%Y-%m-%d").to_string()),
                self.fields.clone(),
            );
            // A synchronous adapter read may finish after the body has been dropped.
            if tx.is_closed() {
                return Ok(());
            }
            let (batches, _) = chunk?;
            let chunk_bounds = self
                .bounds
                .start
                .max(i64::from(start.to_epoch_days()) * MILLIS_PER_DAY)
                ..self
                    .bounds
                    .end
                    .min((i64::from(end.to_epoch_days()) + 1) * MILLIS_PER_DAY);
            for batch in batches {
                if tx.is_closed() {
                    return Ok(());
                }
                if let Some(batch) = self.project_batch(&batch, &chunk_bounds, emitted_rows)? {
                    writer.write(&batch)?;
                    if tx
                        .blocking_send(Bytes::from(std::mem::take(writer.get_mut())))
                        .is_err()
                    {
                        return Ok(());
                    }
                    emitted_rows += batch.num_rows() as u64;
                }
            }
            if end == self.last_date {
                break;
            }
            start = end + Days::new(1);
        }

        writer.finish()?;
        let _ = tx.blocking_send(Bytes::from(std::mem::take(writer.get_mut())));
        Ok(())
    }

    fn project_batch(
        &self,
        raw: &RecordBatch,
        bounds: &Range<i64>,
        emitted_rows: u64,
    ) -> Result<Option<RecordBatch>> {
        let ts = raw
            .column_by_name("ts")
            .context("raw bars are missing the ts column")?;
        ensure!(ts.null_count() == 0, "raw bars contain null timestamps");
        let timestamps = if let Some(dates) = ts.as_any().downcast_ref::<Date32Array>() {
            TimestampMillisecondArray::from_iter_values(
                dates
                    .values()
                    .iter()
                    .map(|&day| i64::from(day) * MILLIS_PER_DAY),
            )
        } else {
            ts.as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .context("raw bar timestamps must be Date32 or Timestamp(ms)")?
                .clone()
        }
        .with_timezone("UTC");
        let rows: Vec<_> = timestamps
            .values()
            .iter()
            .enumerate()
            .filter_map(|(idx, ts)| bounds.contains(ts).then_some(idx))
            .collect();
        if rows.is_empty() {
            return Ok(None);
        }
        let actual_rows = u128::from(emitted_rows) + rows.len() as u128;
        ensure!(
            actual_rows <= u128::from(self.max_rows),
            "actual bar rows ({actual_rows}) exceed max_rows ({}); narrow start/end or request fewer symbols",
            self.max_rows
        );

        let symbols = raw
            .column_by_name("symbol")
            .and_then(|col| col.as_any().downcast_ref::<StringArray>())
            .context("raw bars are missing the Utf8 symbol column")?;
        ensure!(symbols.null_count() == 0, "raw bars contain null symbols");
        let all_rows = rows.len() == raw.num_rows();
        let (symbols, timestamps) = if all_rows {
            (symbols.clone(), timestamps)
        } else {
            (
                StringArray::from_iter_values(rows.iter().map(|&idx| symbols.value(idx))),
                TimestampMillisecondArray::from_iter_values(
                    rows.iter().map(|&idx| timestamps.value(idx)),
                )
                .with_timezone("UTC"),
            )
        };
        let mut arrays: Vec<ArrayRef> = vec![Arc::new(symbols), Arc::new(timestamps)];
        for field in &self.fields {
            let column = raw
                .column_by_name(field)
                .with_context(|| format!("raw bars are missing field '{field}'"))?;
            let projected: ArrayRef = if self.suppress_dividends && field == "dividend" {
                Arc::new(
                    rows.iter()
                        .map(|&idx| column.is_valid(idx).then_some(0.0))
                        .collect::<Float64Array>(),
                )
            } else if all_rows {
                column.clone()
            } else if let Some(values) = column.as_any().downcast_ref::<StringArray>() {
                Arc::new(
                    rows.iter()
                        .map(|&idx| values.is_valid(idx).then(|| values.value(idx)))
                        .collect::<StringArray>(),
                )
            } else {
                let values = column
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .with_context(|| format!("raw bars field '{field}' must be Utf8 or Float64"))?;
                Arc::new(
                    rows.iter()
                        .map(|&idx| values.is_valid(idx).then(|| values.value(idx)))
                        .collect::<Float64Array>(),
                )
            };
            arrays.push(projected);
        }
        Ok(Some(RecordBatch::try_new(self.schema.clone(), arrays)?))
    }
}

struct WriterWake(thread::Thread);

impl Wake for WriterWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn wait_for_capacity(
    tx: &mpsc::Sender<Bytes>,
    waker: &Waker,
) -> Result<(), mpsc::error::SendError<()>> {
    let mut reserve = pin!(tx.reserve());
    let mut cx = TaskContext::from_waker(waker);
    loop {
        match reserve.as_mut().poll(&mut cx) {
            Poll::Ready(result) => return result.map(drop),
            // The channel wakes this thread on capacity or receiver closure, even during runtime
            // shutdown. park also handles a wake that arrives before the thread reaches it.
            Poll::Pending => thread::park(),
        }
    }
}
