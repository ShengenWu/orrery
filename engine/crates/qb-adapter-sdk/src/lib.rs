//! Orrery data adapter SDK.
//!
//! An adapter reads one data source's raw files **on demand** and streams them to the engine in the
//! standard format (see `docs/06-data-model.md`). Raw data stays where it is; nothing is copied.
//!
//! An adapter is a small Rust binary:
//!
//! ```ignore
//! use qb_adapter_sdk::*;
//!
//! struct MyAdapter { root: std::path::PathBuf }
//!
//! impl Adapter for MyAdapter {
//!     fn describe(&self) -> anyhow::Result<SourceDescription> { /* market, frequency, fields… */ }
//!     fn instruments(&self) -> anyhow::Result<Vec<InstrumentEntry>> { /* symbols + date ranges */ }
//!     fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> anyhow::Result<()> {
//!         // open only the files the request needs, then for each row:
//!         // sink.push("US:AAPL", Ts::date(2024, 1, 2), &Bar::ohlcv(o, h, l, c, v))?;
//!     }
//! }
//!
//! fn main() { qb_adapter_sdk::run(|args| Ok(MyAdapter { root: args.path.clone() })) }
//! ```
//!
//! The binary supports two commands:
//! - `serve --path <raw data>`: used by the engine (JSON requests on stdin, responses on stdout).
//! - `test --path <raw data> [--symbols A,B]`: sample reads, standard-format validation and timings.
//!
//! **Never print to stdout from an adapter** (it carries the data stream); use `eprintln!` for logs.

pub mod client;
pub mod validate;

use anyhow::{Context, Result, anyhow, bail, ensure};
use arrow_array::builder::{Date32Builder, Float64Builder, StringBuilder, TimestampMillisecondBuilder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::Arc;


/// Bar columns every source must provide.
pub const REQUIRED_FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];
/// Optional standard bar columns.
pub const OPTIONAL_FIELDS: [&str; 4] = ["vwap", "amount", "dividend", "split_ratio"];
/// Markets understood by the engine.
pub const MARKETS: [&str; 4] = ["US", "CN", "HK", "CRYPTO"];

/// How the raw files are organised, so the engine can plan reads and caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NaturalOrder {
    /// One file (or block) per symbol: reading one symbol's history is cheap.
    BySymbol,
    /// One file (or block) per date: reading one day's cross-section is cheap.
    ByTime,
}

/// Row layout and time semantics of a source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    #[default]
    Bars,
    Events,
}

impl SourceKind {
    pub fn is_bars(&self) -> bool {
        *self == Self::Bars
    }
}

/// Static facts about a source, returned by `describe`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceDescription {
    /// `US` / `CN` / `HK` / `CRYPTO`.
    pub market: String,
    /// `1d` / `4h` / `1h` / `5m` / `1m` for bars, `events` or empty for events.
    #[serde(default)]
    pub frequency: String,
    #[serde(default, skip_serializing_if = "SourceKind::is_bars")]
    pub kind: SourceKind,
    /// IANA timezone of the exchange, e.g. `America/New_York`.
    pub timezone: String,
    pub currency: String,
    /// `raw` / `split` / `total_return`.
    pub adjustment: String,
    /// Numeric fields this source can provide (including the five required fields for bars).
    pub fields: Vec<String>,
    /// Categorical (string) fields this source can provide (disjoint from `fields` and bar/reserved columns).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categorical_fields: Vec<String>,
    pub natural_order: NaturalOrder,
    /// Names of point-in-time membership tables this adapter can serve (e.g. `sp500`).
    #[serde(default)]
    pub memberships: Vec<String>,
}

impl SourceDescription {
    pub fn is_daily(&self) -> bool {
        matches!(self.frequency.as_str(), "1d" | "1w")
    }
}

/// One instrument available in the source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstrumentEntry {
    /// Dated, source-scoped assertions. Older adapters omit this extension.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity_evidence: Vec<serde_json::Value>,
    /// Global id `MARKET:CODE`, e.g. `US:AAPL`.
    pub symbol: String,
    /// First available date, `YYYY-MM-DD`.
    pub start: String,
    /// Last available date, `YYYY-MM-DD`.
    pub end: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `stock` / `etf` / `index` / `crypto` …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lot_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortable: Option<bool>,
}

#[test]
fn legacy_instrument_entry_omits_account_metadata() {
    let json = r#"{"symbol":"US:SPY","start":"2024-01-02","end":"2024-01-10","name":"SPY","kind":"etf"}"#;
    let entry: InstrumentEntry = serde_json::from_str(json).unwrap();
    assert_eq!(entry.lot_size, None);
    assert_eq!(entry.tick_size, None);
    assert_eq!(entry.multiplier, None);
    assert_eq!(entry.margin_rate, None);
    assert_eq!(entry.shortable, None);
    assert_eq!(serde_json::to_string(&entry).unwrap(), json);
}

/// A read request. Adapters **must** honour it (push-down): only open what is needed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReadRequest {
    /// `None` = every instrument.
    #[serde(default)]
    pub symbols: Option<Vec<String>>,
    /// Inclusive `YYYY-MM-DD`; `None` = from the beginning.
    #[serde(default)]
    pub start: Option<String>,
    /// Inclusive `YYYY-MM-DD`; `None` = to the end.
    #[serde(default)]
    pub end: Option<String>,
    /// Fields wanted, in output order. Empty requests all numeric bar fields or all event fields.
    #[serde(default)]
    pub fields: Vec<String>,
}

impl ReadRequest {
    /// Whether `symbol` (global id) is requested.
    pub fn wants_symbol(&self, symbol: &str) -> bool {
        match &self.symbols {
            None => true,
            Some(list) => list.iter().any(|s| s == symbol),
        }
    }

    /// Whether a `YYYY-MM-DD` date falls inside the requested range.
    pub fn wants_date_str(&self, date: &str) -> bool {
        if let Some(s) = &self.start {
            if date < s.as_str() {
                return false;
            }
        }
        if let Some(e) = &self.end {
            if date > e.as_str() {
                return false;
            }
        }
        true
    }

    pub fn wants_date(&self, date: NaiveDate) -> bool {
        (self.start.is_none() && self.end.is_none()) || self.wants_date_str(&date.format("%Y-%m-%d").to_string())
    }

    pub fn start_date(&self) -> Option<NaiveDate> {
        self.start.as_deref().and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
    }

    pub fn end_date(&self) -> Option<NaiveDate> {
        self.end.as_deref().and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
    }
}

/// One row of a point-in-time membership table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MembershipRow {
    pub symbol: String,
    /// First date the symbol is a member, `YYYY-MM-DD`.
    pub start: String,
    /// Last date the symbol is a member (inclusive); `None` = still a member.
    #[serde(default)]
    pub end: Option<String>,
}

/// Timestamp of a bar: a trading date for daily data, or UTC milliseconds (bar open) for intraday.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ts {
    Date(NaiveDate),
    Millis(i64),
}

impl Ts {
    pub fn date(y: i32, m: u32, d: u32) -> Ts {
        Ts::Date(NaiveDate::from_ymd_opt(y, m, d).expect("invalid date"))
    }
}

/// One bar in standard units. Optional fields are left `None` when the source lacks them.
#[derive(Debug, Clone, Copy, Default)]
pub struct Bar {
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub vwap: Option<f64>,
    pub amount: Option<f64>,
    pub dividend: Option<f64>,
    pub split_ratio: Option<f64>,
}

impl Bar {
    pub fn ohlcv(open: f64, high: f64, low: f64, close: f64, volume: f64) -> Bar {
        Bar { open, high, low, close, volume, ..Default::default() }
    }

    /// Fields a `Bar` carries; anything else a source declares comes through `BarSink::push_with`.
    pub fn is_standard(field: &str) -> bool {
        matches!(field, "open" | "high" | "low" | "close" | "volume" | "vwap" | "amount" | "dividend" | "split_ratio")
    }

    fn get(&self, field: &str) -> f64 {
        match field {
            "open" => self.open,
            "high" => self.high,
            "low" => self.low,
            "close" => self.close,
            "volume" => self.volume,
            "vwap" => self.vwap.unwrap_or(f64::NAN),
            "amount" => self.amount.unwrap_or(f64::NAN),
            "dividend" => self.dividend.unwrap_or(f64::NAN),
            "split_ratio" => self.split_ratio.unwrap_or(f64::NAN),
            _ => f64::NAN,
        }
    }
}

/// Whether a name is reserved for a bar column, a key, or a derived bar field.
pub fn is_reserved_field(field: &str) -> bool {
    matches!(field, "symbol" | "ts" | "ret" | "adv20") || Bar::is_standard(field)
}

/// Arrow schema of the standard numeric bar stream for the given fields.
pub fn bar_schema(daily: bool, fields: &[String]) -> SchemaRef {
    bar_schema_with_categories(daily, fields, &[])
}

/// Arrow schema for the requested fields in order, with categorical fields encoded as Utf8.
pub fn bar_schema_with_categories(daily: bool, fields: &[String], categorical_fields: &[String]) -> SchemaRef {
    let ts_type = if daily {
        DataType::Date32
    } else {
        DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()))
    };
    let mut cols = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", ts_type, false),
    ];
    for f in fields {
        let data_type = if categorical_fields.contains(f) { DataType::Utf8 } else { DataType::Float64 };
        cols.push(Field::new(f, data_type, true));
    }
    Arc::new(Schema::new(cols))
}

const FLUSH_ROWS: usize = 65_536;

enum TsBuilder {
    Date(Date32Builder),
    Millis(TimestampMillisecondBuilder),
}

enum ValueBuilder {
    Float64(Float64Builder),
    Utf8(StringBuilder),
}

/// Collects bars as Arrow record batches for the engine.
pub struct BarSink {
    daily: bool,
    fields: Vec<String>,
    schema: SchemaRef,
    symbols: StringBuilder,
    ts: TsBuilder,
    cols: Vec<ValueBuilder>,
    rows: usize,
    total_rows: usize,
    batches: Vec<RecordBatch>,
}

impl BarSink {
    fn new(daily: bool, fields: Vec<String>, categorical_fields: &[String]) -> Self {
        let schema = bar_schema_with_categories(daily, &fields, categorical_fields);
        let cols = schema.fields().iter().skip(2).map(|f| match f.data_type() {
            DataType::Utf8 => ValueBuilder::Utf8(StringBuilder::new()),
            _ => ValueBuilder::Float64(Float64Builder::new()),
        }).collect();
        BarSink {
            daily,
            schema,
            symbols: StringBuilder::new(),
            ts: if daily {
                TsBuilder::Date(Date32Builder::new())
            } else {
                TsBuilder::Millis(TimestampMillisecondBuilder::new().with_timezone("UTC"))
            },
            cols,
            fields,
            rows: 0,
            total_rows: 0,
            batches: Vec::new(),
        }
    }

    /// Fields the engine asked for, in output order.
    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    /// Append one bar. `symbol` must be the global id (`US:AAPL`).
    pub fn push(&mut self, symbol: &str, ts: Ts, bar: &Bar) -> Result<()> {
        self.push_with(symbol, ts, bar, |_| None)
    }

    /// Append one bar plus source-specific fields (fundamentals, …): `extra(name)` gives the value of
    /// any requested field that is not a standard bar field; `None` is written as null.
    pub fn push_with(&mut self, symbol: &str, ts: Ts, bar: &Bar, extra: impl Fn(&str) -> Option<f64>) -> Result<()> {
        self.push_with_categories(symbol, ts, bar, extra, |_| None)
    }

    /// Append one bar with source-specific numeric and categorical values. Missing values are null.
    pub fn push_with_categories<'a>(
        &mut self,
        symbol: &str,
        ts: Ts,
        bar: &Bar,
        extra: impl Fn(&str) -> Option<f64>,
        category: impl Fn(&str) -> Option<&'a str>,
    ) -> Result<()> {
        match (&mut self.ts, ts) {
            (TsBuilder::Date(b), Ts::Date(d)) => b.append_value(days_since_epoch(d)),
            (TsBuilder::Millis(b), Ts::Millis(ms)) => b.append_value(ms),
            (TsBuilder::Date(_), Ts::Millis(_)) => bail!("daily source must push Ts::Date, got Ts::Millis"),
            (TsBuilder::Millis(_), Ts::Date(_)) => bail!("intraday source must push Ts::Millis, got Ts::Date"),
        }
        self.symbols.append_value(symbol);
        for (f, column) in self.fields.iter().zip(&mut self.cols) {
            match column {
                ValueBuilder::Float64(builder) => {
                    let v = if Bar::is_standard(f) { bar.get(f) } else { extra(f).unwrap_or(f64::NAN) };
                    if v.is_nan() {
                        builder.append_null();
                    } else {
                        builder.append_value(v);
                    }
                }
                ValueBuilder::Utf8(builder) => builder.append_option(category(f)),
            }
        }
        self.rows += 1;
        if self.rows >= FLUSH_ROWS {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.rows == 0 {
            return Ok(());
        }
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(self.fields.len() + 2);
        arrays.push(Arc::new(self.symbols.finish()));
        arrays.push(match &mut self.ts {
            TsBuilder::Date(b) => Arc::new(b.finish()),
            TsBuilder::Millis(b) => Arc::new(b.finish()),
        });
        for c in &mut self.cols {
            arrays.push(match c {
                ValueBuilder::Float64(b) => Arc::new(b.finish()),
                ValueBuilder::Utf8(b) => Arc::new(b.finish()),
            });
        }
        let batch = RecordBatch::try_new(self.schema.clone(), arrays)?;
        self.batches.push(batch);
        self.total_rows += self.rows;
        self.rows = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<(usize, Vec<RecordBatch>)> {
        self.flush()?;
        Ok((self.total_rows, self.batches))
    }

    pub fn is_daily(&self) -> bool {
        self.daily
    }
}

/// A value for a projected field in an event row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EventValue<'a> {
    Number(f64),
    Category(&'a str),
    Null,
}

pub(crate) fn event_timestamp_type() -> DataType {
    DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()))
}

enum EventAvailability {
    Present(TimestampMillisecondBuilder),
    Omitted,
}

/// Collects events in Arrow batches. Availability is consistent for the whole read.
pub struct EventSink {
    fields: Vec<String>,
    columns: Vec<ValueBuilder>,
    symbols: StringBuilder,
    event_time: TimestampMillisecondBuilder,
    available_at: Option<EventAvailability>,
    rows: usize,
    batches: Vec<RecordBatch>,
}

impl EventSink {
    fn new(desc: &SourceDescription, fields: Vec<String>) -> Self {
        let columns = fields
            .iter()
            .map(|name| {
                if desc.categorical_fields.contains(name) {
                    ValueBuilder::Utf8(StringBuilder::new())
                } else {
                    ValueBuilder::Float64(Float64Builder::new())
                }
            })
            .collect();
        Self {
            fields,
            columns,
            symbols: StringBuilder::new(),
            event_time: TimestampMillisecondBuilder::new().with_timezone("UTC"),
            available_at: None,
            rows: 0,
            batches: Vec::new(),
        }
    }

    /// Fields the engine asked for, in output order.
    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    /// Omit `available_at` even for an empty stream. The source registry must supply a positive delay.
    pub fn omit_available_at(&mut self) -> Result<()> {
        ensure!(
            !matches!(self.available_at, Some(EventAvailability::Present(_))),
            "cannot omit available_at after emitting explicit timestamps"
        );
        self.available_at = Some(EventAvailability::Omitted);
        Ok(())
    }

    /// Append a row using UTC epoch milliseconds and exactly the projected fields.
    /// `None` selects omission of the entire `available_at` column. Use `EventValue::Null`
    /// for an explicitly missing field value. Field order in the row is arbitrary.
    pub fn push(
        &mut self,
        symbol: &str,
        event_time: i64,
        available_at: Option<i64>,
        values: &[(&str, EventValue<'_>)],
    ) -> Result<()> {
        ensure!(
            split_symbol(symbol).is_some(),
            "event symbol '{symbol}' must be a global id 'MARKET:CODE'"
        );
        ensure!(
            available_at.is_none_or(|time| time >= event_time),
            "available_at must be at or after event_time"
        );
        if let Some(mode) = &self.available_at {
            ensure!(
                matches!(mode, EventAvailability::Present(_)) == available_at.is_some(),
                "available_at must be supplied for every event or omitted for the entire read"
            );
        }
        ensure!(
            values.len() == self.fields.len(),
            "expected {} projected event fields, got {}",
            self.fields.len(),
            values.len()
        );
        let ordered = self
            .fields
            .iter()
            .zip(&self.columns)
            .map(|(name, column)| {
                let (_, value) = values
                    .iter()
                    .find(|(field, _)| *field == name)
                    .with_context(|| format!("missing projected event field '{name}'"))?;
                ensure!(
                    matches!(
                        (column, value),
                        (_, EventValue::Null)
                            | (ValueBuilder::Float64(_), EventValue::Number(_))
                            | (ValueBuilder::Utf8(_), EventValue::Category(_))
                    ),
                    "wrong value type for event field '{name}'"
                );
                Ok(*value)
            })
            .collect::<Result<Vec<_>>>()?;

        let mode = self.available_at.get_or_insert_with(|| match available_at {
            Some(_) => {
                EventAvailability::Present(TimestampMillisecondBuilder::new().with_timezone("UTC"))
            }
            None => EventAvailability::Omitted,
        });
        if let (EventAvailability::Present(builder), Some(time)) = (mode, available_at) {
            builder.append_value(time);
        }
        self.symbols.append_value(symbol);
        self.event_time.append_value(event_time);
        for (column, value) in self.columns.iter_mut().zip(ordered) {
            match (column, value) {
                (ValueBuilder::Float64(builder), EventValue::Number(value)) => {
                    builder.append_value(value)
                }
                (ValueBuilder::Utf8(builder), EventValue::Category(value)) => {
                    builder.append_value(value)
                }
                (ValueBuilder::Float64(builder), EventValue::Null) => builder.append_null(),
                (ValueBuilder::Utf8(builder), EventValue::Null) => builder.append_null(),
                _ => unreachable!("event values were checked before appending the row"),
            }
        }
        self.rows += 1;
        if self.rows >= FLUSH_ROWS {
            self.flush()?;
        }
        Ok(())
    }

    fn schema(&self) -> SchemaRef {
        let mut fields = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("event_time", event_timestamp_type(), false),
        ];
        if !matches!(self.available_at, Some(EventAvailability::Omitted)) {
            fields.push(Field::new("available_at", event_timestamp_type(), false));
        }
        fields.extend(self.fields.iter().zip(&self.columns).map(|(name, column)| {
            let data_type = match column {
                ValueBuilder::Float64(_) => DataType::Float64,
                ValueBuilder::Utf8(_) => DataType::Utf8,
            };
            Field::new(name, data_type, true)
        }));
        Arc::new(Schema::new(fields))
    }

    fn flush(&mut self) -> Result<()> {
        if self.rows == 0 {
            return Ok(());
        }
        let schema = self.schema();
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
        arrays.push(Arc::new(self.symbols.finish()));
        arrays.push(Arc::new(self.event_time.finish()));
        if let Some(EventAvailability::Present(builder)) = &mut self.available_at {
            arrays.push(Arc::new(builder.finish()));
        }
        for column in &mut self.columns {
            arrays.push(match column {
                ValueBuilder::Float64(builder) => Arc::new(builder.finish()),
                ValueBuilder::Utf8(builder) => Arc::new(builder.finish()),
            });
        }
        self.batches.push(RecordBatch::try_new(schema, arrays)?);
        self.rows = 0;
        Ok(())
    }

    fn finish(mut self) -> Result<(SchemaRef, Vec<RecordBatch>)> {
        self.flush()?;
        Ok((self.schema(), self.batches))
    }
}

pub fn days_since_epoch(d: NaiveDate) -> i32 {
    d.num_days_from_ce() - NaiveDate::from_ymd_opt(1970, 1, 1).unwrap().num_days_from_ce()
}

pub fn date_from_days(days: i32) -> NaiveDate {
    NaiveDate::from_ymd_opt(1970, 1, 1).unwrap() + chrono::Duration::days(days as i64)
}

/// The interface every adapter implements.
pub trait Adapter {
    /// Market, frequency, timezone, currency, adjustment, fields, natural order.
    fn describe(&self) -> Result<SourceDescription>;

    /// Every instrument with its first/last date. Must be fast: build a small index on first call if needed.
    fn instruments(&self) -> Result<Vec<InstrumentEntry>>;

    /// Stream the requested bars into `sink`. Read only what the request covers.
    /// Within one symbol, bars must be pushed in strictly increasing `ts` order.
    fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> Result<()>;

    /// Stream requested events into `sink`. Apply the date range to `available_at`, or to
    /// `event_time` for sources using a configured delay.
    fn read_events(&self, _req: &ReadRequest, _sink: &mut EventSink) -> Result<()> {
        bail!("this adapter does not implement read_events")
    }

    /// Optional: point-in-time membership table (e.g. historical index constituents).
    fn membership(&self, name: &str) -> Result<Vec<MembershipRow>> {
        Err(anyhow!("this adapter does not provide membership '{}'", name))
    }
}

/// Arguments passed to an adapter.
#[derive(Debug, Clone, Default)]
pub struct AdapterArgs {
    /// Raw data location (`path` in the registry).
    pub path: PathBuf,
    /// Extra registry parameters from argv and the optional stdin init message.
    pub extra: HashMap<String, String>,
}

impl AdapterArgs {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.extra.get(key).map(String::as_str)
    }

    pub fn parse_from(args: &[String]) -> Result<(String, AdapterArgs, HashMap<String, String>)> {
        let mut it = args.iter();
        let cmd = it.next().cloned().ok_or_else(|| anyhow!("usage: <adapter> serve|test --path <raw data dir> [--key value]..."))?;
        let mut extra = HashMap::new();
        let mut path = None;
        while let Some(a) = it.next() {
            let key = a.strip_prefix("--").ok_or_else(|| anyhow!("unexpected argument '{}'", a))?;
            let val = it.next().ok_or_else(|| anyhow!("missing value for --{}", key))?.clone();
            if key == "path" {
                path = Some(PathBuf::from(val));
            } else {
                extra.insert(key.to_string(), val);
            }
        }
        let path = path.ok_or_else(|| anyhow!("--path <raw data dir> is required"))?;
        let test_opts = extra.clone();
        Ok((cmd, AdapterArgs { path, extra }, test_opts))
    }
}

/// Wire request from the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Describe,
    Instruments,
    Read(ReadRequest),
    Membership { name: String },
}

/// Entry point for adapter binaries.
pub fn run<A: Adapter, F: FnOnce(&AdapterArgs) -> Result<A>>(make: F) {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    run_with_args(&argv, make)
}

/// Like [`run`], with explicit arguments (`serve|test --path … [--key value]…`).
pub fn run_with_args<A: Adapter, F: FnOnce(&AdapterArgs) -> Result<A>>(argv: &[String], make: F) {
    let result = (|| -> Result<i32> {
        let (cmd, mut args, test_opts) = AdapterArgs::parse_from(argv)?;
        ensure!(matches!(cmd.as_str(), "serve" | "test"), "unknown command '{}': expected serve or test", cmd);
        if cmd == "test" {
            let adapter = make(&args).context("failed to construct adapter")?;
            return Ok(if validate::self_test(&adapter, &test_opts)? { 0 } else { 1 });
        }

        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut reader = BufReader::new(stdin.lock());
        let mut out = stdout.lock();
        let first = receive_init(&mut reader, &mut out, &mut args)?;
        let adapter = make(&args).context("failed to construct adapter")?;
        serve_requests(&adapter, &mut reader, &mut out, first)?;
        Ok(0)
    })();
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("adapter error: {:#}", e);
            std::process::exit(2);
        }
    }
}

/// Read an optional serve init before constructing the adapter. Preserve a legacy first request.
fn receive_init(
    reader: &mut impl BufRead, out: &mut impl Write, args: &mut AdapterArgs,
) -> Result<Option<String>> {
    let mut line = String::new();
    loop {
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if !line.trim().is_empty() {
            break;
        }
        line.clear();
    }
    if let Ok(message) = serde_json::from_str::<serde_json::Value>(&line)
        && message["op"] == "init"
    {
        let Some(values) = message["args"].as_object() else {
            respond(out, Err(anyhow!("init args must be an object")))?;
            bail!("invalid adapter init");
        };
        args.extra.extend(values.iter().map(|(key, value)| {
            let argument = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
            (key.clone(), argument)
        }));
        write_json(out, &serde_json::json!({"ok": true, "result": {"init": true}}))?;
        Ok(None)
    } else {
        Ok(Some(line))
    }
}

/// Resolve which fields to emit for a request.
pub fn resolve_fields(desc: &SourceDescription, req: &ReadRequest) -> Result<Vec<String>> {
    if req.fields.is_empty() {
        if desc.kind == SourceKind::Events {
            return Ok(desc.fields.iter().chain(&desc.categorical_fields).cloned().collect());
        }
        return Ok(desc.fields.clone());
    }
    if desc.kind == SourceKind::Events {
        let mut seen = HashSet::new();
        for field in &req.fields {
            ensure!(seen.insert(field), "duplicate requested event field '{field}'");
        }
    }
    for f in &req.fields {
        if !desc.fields.contains(f) && !desc.categorical_fields.contains(f) {
            bail!(
                "field '{}' is not provided by this source (numeric fields: {}; categorical fields: {})",
                f,
                desc.fields.join(", "),
                desc.categorical_fields.join(", ")
            );
        }
    }
    Ok(req.fields.clone())
}

/// Run a read in-process and collect the batches (used by `test`, and by the built-in adapter).
pub fn read_collect<A: Adapter + ?Sized>(adapter: &A, desc: &SourceDescription, req: &ReadRequest) -> Result<Vec<RecordBatch>> {
    Ok(collect_read(adapter, desc, req)?.1)
}

fn collect_read<A: Adapter + ?Sized>(
    adapter: &A,
    desc: &SourceDescription,
    req: &ReadRequest,
) -> Result<(SchemaRef, Vec<RecordBatch>)> {
    let fields = resolve_fields(desc, req)?;
    match desc.kind {
        SourceKind::Bars => {
            let mut sink = BarSink::new(desc.is_daily(), fields, &desc.categorical_fields);
            let schema = sink.schema.clone();
            adapter.read(req, &mut sink)?;
            Ok((schema, sink.finish()?.1))
        }
        SourceKind::Events => {
            if let Some(issue) = validate::validate_description(desc).into_iter().next() {
                bail!("invalid event source description: {issue}");
            }
            let mut sink = EventSink::new(desc, fields);
            adapter.read_events(req, &mut sink)?;
            sink.finish()
        }
    }
}

/// Serve requests on stdin/stdout until stdin closes.
///
/// Wire format: one JSON request per line on stdin. Each response starts with one JSON line:
/// `{"ok":true,"result":…}` for JSON answers, `{"ok":true,"stream":true}` followed by an Arrow IPC
/// stream for `read`, or `{"ok":false,"error":"…"}`.
pub fn serve<A: Adapter + ?Sized>(adapter: &A) -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    serve_requests(adapter, &mut reader, &mut out, None)
}

fn serve_requests<A: Adapter + ?Sized>(
    adapter: &A, reader: &mut impl BufRead, mut out: &mut impl Write, first: Option<String>,
) -> Result<()> {
    let desc = adapter.describe()?;
    let mut line = first.unwrap_or_default();
    loop {
        if line.is_empty() && reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.trim().is_empty() {
            line.clear();
            continue;
        }
        let parsed = serde_json::from_str(line.trim());
        line.clear();
        let req: Request = match parsed {
            Ok(r) => r,
            Err(e) => {
                write_json(&mut out, &serde_json::json!({"ok": false, "error": format!("bad request: {}", e)}))?;
                continue;
            }
        };
        match req {
            Request::Describe => respond(&mut out, Ok(serde_json::to_value(&desc)?))?,
            Request::Instruments => respond(&mut out, adapter.instruments().and_then(|v| Ok(serde_json::to_value(v)?)))?,
            Request::Membership { name } => respond(&mut out, adapter.membership(&name).and_then(|v| Ok(serde_json::to_value(v)?)))?,
            Request::Read(r) => {
                // Read fully into memory first so an adapter error can still be reported cleanly
                // instead of leaving a half-written stream on the pipe.
                match collect_read(adapter, &desc, &r) {
                    Ok((schema, batches)) => {
                        write_json(&mut out, &serde_json::json!({"ok": true, "stream": true}))?;
                        let w: &mut dyn Write = &mut out;
                        let mut writer = StreamWriter::try_new(w, &schema)?;
                        for b in &batches {
                            writer.write(b)?;
                        }
                        writer.finish()?;
                        drop(writer);
                        out.flush()?;
                    }
                    Err(e) => respond(&mut out, Err(e))?,
                }
            }
        }
    }
}

fn respond(out: &mut impl Write, res: Result<serde_json::Value>) -> Result<()> {
    match res {
        Ok(v) => write_json(out, &serde_json::json!({"ok": true, "result": v})),
        Err(e) => write_json(out, &serde_json::json!({"ok": false, "error": format!("{:#}", e)})),
    }
}

fn write_json(out: &mut impl Write, v: &serde_json::Value) -> Result<()> {
    out.write_all(serde_json::to_string(v)?.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

/// Split a global id into (market, code).
pub fn split_symbol(symbol: &str) -> Option<(&str, &str)> {
    let (m, c) = symbol.split_once(':')?;
    if m.is_empty() || c.is_empty() {
        return None;
    }
    Some((m, c))
}
