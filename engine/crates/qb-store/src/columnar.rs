use anyhow::{Context, Result, bail, ensure};
use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, UInt64Type};
use arrow_array::{Array, ArrayRef, BooleanArray, Float64Array, RecordBatch, StringArray, UInt64Array};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use parquet::file::properties::WriterProperties;
use qb_schema::{EquityPoint, TradeRecord, TradeSide};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

pub(crate) const EQUITY: &str = "equity.parquet";
pub(crate) const TRADES: &str = "trades.parquet";
const GENERATION: &str = "qb.run_publication";
const ROW_GROUP_SIZE: usize = 8192;

fn equity_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("date", DataType::Utf8, false),
        Field::new("equity", DataType::Float64, false),
        Field::new("drawdown", DataType::Float64, false),
        Field::new("benchmark_equity", DataType::Float64, false),
        Field::new("benchmark_drawdown", DataType::Float64, false),
        Field::new("daily_return", DataType::Float64, false),
        Field::new("gross_exposure", DataType::Float64, false),
        Field::new("cash", DataType::Float64, true),
        Field::new("margin_used", DataType::Float64, true),
        Field::new("net_exposure", DataType::Float64, true),
    ]))
}

fn trades_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new("date", DataType::Utf8, false),
        Field::new("symbol", DataType::Utf8, false),
        Field::new("side", DataType::Utf8, false),
        Field::new("price", DataType::Float64, false),
        Field::new("weight_before", DataType::Float64, false),
        Field::new("weight_after", DataType::Float64, false),
        Field::new("weight_delta", DataType::Float64, false),
        Field::new("realized_pnl_pct", DataType::Float64, true),
        Field::new("holding_days", DataType::UInt64, true),
        Field::new("reason", DataType::Utf8, false),
        Field::new("quantity", DataType::Float64, true),
        Field::new("partial", DataType::Boolean, true),
        Field::new("segment", DataType::Utf8, true),
    ]))
}

pub(crate) fn write(
    dir: &Path,
    generation: &str,
    equity: &[EquityPoint],
    trades: &[TradeRecord],
) -> Result<()> {
    write_rows(
        &dir.join(EQUITY),
        generation,
        equity_schema(),
        equity,
        |rows| {
            let numeric = |field: fn(&EquityPoint) -> f64| -> ArrayRef {
                Arc::new(Float64Array::from_iter_values(rows.iter().map(field)))
            };
            let optional = |field: fn(&EquityPoint) -> Option<f64>| -> ArrayRef {
                Arc::new(rows.iter().map(field).collect::<Float64Array>())
            };
            vec![
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| &r.date))),
                numeric(|r| r.equity),
                numeric(|r| r.drawdown),
                numeric(|r| r.benchmark_equity),
                numeric(|r| r.benchmark_drawdown),
                numeric(|r| r.daily_return),
                numeric(|r| r.gross_exposure),
                optional(|r| r.cash),
                optional(|r| r.margin_used),
                optional(|r| r.net_exposure),
            ]
        },
    )?;

    let mut sorted: Vec<&TradeRecord> = trades.iter().collect();
    sorted.sort_unstable_by_key(|r| (&r.symbol, &r.date, &r.id));
    let segmented = trades.iter().any(|trade| trade.segment.is_some());
    let schema = trades_schema();
    let schema = if segmented { schema } else { Arc::new(schema.project(&(0..13).collect::<Vec<_>>())?) };
    write_rows(
        &dir.join(TRADES),
        generation,
        schema,
        &sorted,
        |rows| {
            let string = |field: fn(&TradeRecord) -> &str| -> ArrayRef {
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| field(r))))
            };
            let numeric = |field: fn(&TradeRecord) -> f64| -> ArrayRef {
                Arc::new(Float64Array::from_iter_values(
                    rows.iter().map(|r| field(r)),
                ))
            };
            let mut columns = vec![
                string(|r| &r.id),
                string(|r| &r.date),
                string(|r| &r.symbol),
                string(|r| match r.side {
                    TradeSide::Buy => "buy",
                    TradeSide::Sell => "sell",
                }),
                numeric(|r| r.price),
                numeric(|r| r.weight_before),
                numeric(|r| r.weight_after),
                numeric(|r| r.weight_delta),
                Arc::new(
                    rows.iter()
                        .map(|r| r.realized_pnl_pct)
                        .collect::<Float64Array>(),
                ),
                Arc::new(
                    rows.iter()
                        .map(|r| r.holding_days.map(|d| d as u64))
                        .collect::<UInt64Array>(),
                ),
                string(|r| &r.reason),
                Arc::new(rows.iter().map(|r| r.quantity).collect::<Float64Array>()),
                Arc::new(rows.iter().map(|r| r.partial).collect::<BooleanArray>()),
            ];
            if segmented {
                columns.push(Arc::new(rows.iter().map(|r| r.segment.as_ref()
                    .map(|v| serde_json::to_string(v).unwrap())).collect::<StringArray>()));
            }
            columns
        },
    )
}

fn write_rows<T>(
    path: &Path,
    generation: &str,
    schema: SchemaRef,
    rows: &[T],
    columns: impl Fn(&[T]) -> Vec<ArrayRef>,
) -> Result<()> {
    let file = File::create_new(path).with_context(|| format!("create {}", path.display()))?;
    let properties = WriterProperties::builder()
        .set_max_row_group_row_count(Some(ROW_GROUP_SIZE))
        .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new(
            GENERATION.into(),
            generation.to_string(),
        )]))
        .build();
    let mut writer = ArrowWriter::try_new(&file, schema.clone(), Some(properties))?;
    for chunk in rows.chunks(ROW_GROUP_SIZE) {
        writer.write(&RecordBatch::try_new(schema.clone(), columns(chunk))?)?;
    }
    writer.close()?;
    file.sync_all()?;
    Ok(())
}

fn reader(
    file: File,
    schema: SchemaRef,
    required_columns: usize,
) -> Result<(ParquetRecordBatchReader, Option<String>)> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
    let actual = builder.schema().fields();
    let expected = schema.fields();
    ensure!(
        actual.len() >= required_columns
            && actual[..required_columns] == expected[..required_columns]
            && actual[required_columns..].iter().all(|field| expected[required_columns..].contains(field))
            && actual[required_columns..].iter().enumerate().all(|(index, field)| {
                !actual[required_columns..required_columns + index].contains(field)
            }),
        "unexpected run Parquet schema"
    );
    let generation = builder
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .into_iter()
        .flatten()
        .find(|entry| entry.key == GENERATION)
        .and_then(|entry| entry.value.clone());
    Ok((builder.build()?, generation))
}

fn nullable_float<'a>(batch: &'a RecordBatch, name: &str) -> impl Fn(usize) -> Option<f64> + use<'a> {
    let column = batch.column_by_name(name).map(|col| col.as_primitive::<Float64Type>());
    move |i| column.filter(|col| col.is_valid(i)).map(|col| col.value(i))
}

pub(crate) fn read_equity(file: File) -> Result<(Vec<EquityPoint>, Option<String>)> {
    let (reader, generation) = reader(file, equity_schema(), 7)?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch?;
        let date = batch.column(0).as_string::<i32>();
        let numeric = |column: usize| batch.column(column).as_primitive::<Float64Type>();
        let cash = nullable_float(&batch, "cash");
        let margin_used = nullable_float(&batch, "margin_used");
        let net_exposure = nullable_float(&batch, "net_exposure");
        for i in 0..batch.num_rows() {
            rows.push(EquityPoint {
                date: date.value(i).into(),
                equity: numeric(1).value(i),
                drawdown: numeric(2).value(i),
                benchmark_equity: numeric(3).value(i),
                benchmark_drawdown: numeric(4).value(i),
                daily_return: numeric(5).value(i),
                gross_exposure: numeric(6).value(i),
                cash: cash(i),
                margin_used: margin_used(i),
                net_exposure: net_exposure(i),
            });
        }
    }
    Ok((rows, generation))
}

pub(crate) fn read_trades(file: File, run_id: &str) -> Result<(Vec<TradeRecord>, Option<String>)> {
    let (reader, generation) = reader(file, trades_schema(), 11)?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch?;
        let string = |column: usize| batch.column(column).as_string::<i32>();
        let numeric = |column: usize| batch.column(column).as_primitive::<Float64Type>();
        let pnl = numeric(8);
        let holding = batch.column(9).as_primitive::<UInt64Type>();
        let quantity = nullable_float(&batch, "quantity");
        let partial = batch.column_by_name("partial").map(|col| col.as_boolean());
        for i in 0..batch.num_rows() {
            rows.push(TradeRecord {
                segment: batch.column_by_name("segment").filter(|c| c.is_valid(i))
                    .map(|c| serde_json::from_str(c.as_string::<i32>().value(i))).transpose()?,
                id: string(0).value(i).into(),
                run_id: run_id.into(),
                date: string(1).value(i).into(),
                symbol: string(2).value(i).into(),
                side: match string(3).value(i) {
                    "buy" => TradeSide::Buy,
                    "sell" => TradeSide::Sell,
                    other => bail!("invalid trade side in Parquet: {other:?}"),
                },
                price: numeric(4).value(i),
                weight_before: numeric(5).value(i),
                weight_after: numeric(6).value(i),
                weight_delta: numeric(7).value(i),
                realized_pnl_pct: pnl.is_valid(i).then(|| pnl.value(i)),
                holding_days: holding
                    .is_valid(i)
                    .then(|| usize::try_from(holding.value(i)))
                    .transpose()?,
                reason: string(10).value(i).into(),
                quantity: quantity(i),
                partial: partial.filter(|col| col.is_valid(i)).map(|col| col.value(i)),
            });
        }
    }
    Ok((rows, generation))
}
