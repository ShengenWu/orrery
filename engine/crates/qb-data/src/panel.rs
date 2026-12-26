//! Aligned market panel [T x N] built from adapter output, plus a per-bar universe membership mask.

use crate::resample::BarCoverage;
use crate::sessions::native_bar_end;
use anyhow::{Context, Result, anyhow, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::{
    ArrowTimestampType, Date32Type, Float32Type, Float64Type, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType,
};
use arrow_array::{Array, RecordBatch};
use arrow_schema::{DataType, TimeUnit};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use qb_adapter_sdk::is_reserved_field;
use qb_schema::{Coverage, OhlcvBar, Timeframe};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::mem::size_of;
use std::path::Path;

const MILLIS_PER_DAY: i64 = 86_400_000;

/// The code for a missing cell in a categorical column.
pub const MISSING_CATEGORY: u32 = u32::MAX;

/// A dictionary of category values and row-major [T x N] codes into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoricalColumn {
    pub dict: Vec<String>,
    pub codes: Vec<u32>,
}

impl CategoricalColumn {
    pub fn get(&self, idx: usize) -> Option<&str> {
        let code = *self.codes.get(idx)?;
        if code == MISSING_CATEGORY {
            return None;
        }
        self.dict.get(code as usize).map(String::as_str)
    }

    pub fn approx_bytes(&self) -> usize {
        self.codes.len() * std::mem::size_of::<u32>()
            + self.dict.iter().map(|s| s.len() + std::mem::size_of::<String>()).sum::<usize>()
    }
}

/// Contiguous row-major [T x N] panel of aligned OHLCV + total-return fields.
#[derive(Debug, Clone)]
pub struct MarketPanel {
    pub source_id: String,
    pub source_name: String,
    pub universe_id: String,
    pub market: String,
    pub price_adjusted: bool,
    pub has_dividends: bool,
    pub has_vwap: bool,
    /// Empty if no cells were filled; otherwise aligned with vwap, true for close-filled cells.
    pub vwap_filled: Vec<bool>,
    /// Number of data-quality warnings the source produced while building this panel.
    pub quality_warnings: usize,
    /// Raw observations sorted by (bar index, symbol index), outside factor inputs and hashes.
    pub segments: crate::segments::Index,
    pub split_adjustments: Vec<(usize, usize, f64)>,
    /// Bar start times in UTC milliseconds. Daily bars begin at UTC midnight.
    pub bars: Vec<i64>,
    /// Exclusive coverage ends in UTC milliseconds, aligned with `bars`.
    pub bar_ends: Vec<i64>,
    pub bar_to_idx: HashMap<i64, usize>,
    pub timeframe: Timeframe,
    pub bars_per_year_override: Option<f64>,
    /// Timezone declared by the data source.
    pub timezone: String,
    /// Global ids (`US:SPY`).
    pub symbols: Vec<String>,
    pub symbol_to_idx: HashMap<String, usize>,
    /// [T x N]: whether the symbol belongs to the universe on that date. Cross-sectional operators,
    /// factor evaluation and portfolio selection only use members; non-members (e.g. the benchmark,
    /// or an index constituent before it joined) still have prices for time-series calculations.
    pub member: Vec<bool>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub vwap: Vec<f64>,
    pub dividend: Vec<f64>,
    /// Close-to-close total return including dividend: (close_t + div_t) / close_{t-1} - 1
    pub ret: Vec<f64>,
    /// Open-to-open total return from t open to t+1 open: (open_{t+1} + div_{t+1}) / open_t - 1
    pub open_to_next_open_ret: Vec<f64>,
    /// Close-to-next-close total return from t close to t+1 close: (close_{t+1} + div_{t+1}) / close_t - 1
    pub close_to_next_close_ret: Vec<f64>,
    /// 20-day rolling average dollar volume
    pub adv20: Vec<f64>,
    /// Source-specific [T x N] fields beyond bars (fundamentals, …), by name.
    pub extra: BTreeMap<String, Vec<f64>>,
    /// Source-specific [T x N] categorical fields, by name.
    pub categorical: BTreeMap<String, CategoricalColumn>,
}

/// A built-in panel field and the raw source fields requested to compute it.
pub struct BarFieldDoc {
    pub name: &'static str,
    pub requires: &'static [&'static str],
    pub summary: &'static str,
}

pub const BAR_FIELDS: &[BarFieldDoc] = &[
    BarFieldDoc { name: "open", requires: &["open"], summary: "开盘价。" },
    BarFieldDoc { name: "high", requires: &["high"], summary: "最高价。" },
    BarFieldDoc { name: "low", requires: &["low"], summary: "最低价。" },
    BarFieldDoc { name: "close", requires: &["close"], summary: "收盘价。" },
    BarFieldDoc { name: "volume", requires: &["volume"], summary: "成交量。" },
    BarFieldDoc { name: "vwap", requires: &["vwap"], summary: "成交量加权均价。" },
    BarFieldDoc { name: "dividend", requires: &["dividend"], summary: "该根 K 线对应的每股现金分红。" },
    BarFieldDoc {
        name: "ret", requires: &["close"],
        summary: "收盘到收盘的总收益率，即（本根收盘价 + 本根每股分红）÷ 上根收盘价 − 1。",
    },
    BarFieldDoc {
        name: "adv20", requires: &["close", "volume"],
        summary: "最近 20 根 K 线的平均成交额，以收盘价乘以成交量估算，至少需要 10 个有效值。",
    },
];

/// Built-in fields from bars; any other name is a source field (see `MarketPanel::extra`).
pub fn is_bar_field(name: &str) -> bool {
    field_requirements(name).is_some()
}

/// Fields a DSL expression may read, and the raw fields each one needs.
pub fn field_requirements(name: &str) -> Option<&'static [&'static str]> {
    BAR_FIELDS.iter().find(|field| field.name == name).map(|field| field.requires)
}

impl MarketPanel {
    pub fn is_vwap_filled(&self, i: usize) -> bool {
        self.vwap_filled.get(i).copied().unwrap_or(false)
    }

    pub fn effective_bars_per_year(&self) -> f64 {
        self.bars_per_year_override
            .unwrap_or_else(|| qb_schema::bars_per_year(&self.market, self.timeframe))
    }

    pub fn splits_at(&self, t: usize) -> &[(usize, usize, f64)] {
        let events = &self.split_adjustments;
        let start = events.partition_point(|e| e.0 < t);
        &events[start..events.partition_point(|e| e.0 <= t)]
    }

    pub fn n_dates(&self) -> usize {
        self.bars.len()
    }

    pub fn bar_label(&self, t: usize) -> String {
        match self.timeframe {
            Timeframe::D1 | Timeframe::W1 => self.bar_date(t).to_string(),
            Timeframe::H4 => DateTime::from_timestamp_millis(self.bars[t])
                .unwrap()
                .to_rfc3339_opts(SecondsFormat::Secs, true),
        }
    }

    pub fn bar_date(&self, t: usize) -> NaiveDate {
        DateTime::from_timestamp_millis(self.bars[t]).unwrap().date_naive()
    }

    pub fn bar_index_for_label(&self, label: &str) -> Option<usize> {
        let bar = daily_bar_millis(label).or_else(|| {
            DateTime::parse_from_rfc3339(label)
                .ok()
                .map(|ts| ts.timestamp_millis())
        })?;
        self.bar_to_idx.get(&bar).copied()
    }

    pub fn n_symbols(&self) -> usize {
        self.symbols.len()
    }
    #[inline]
    pub fn idx(&self, t: usize, s: usize) -> usize {
        t * self.symbols.len() + s
    }
    #[inline]
    pub fn is_member(&self, t: usize, s: usize) -> bool {
        self.member[t * self.symbols.len() + s]
    }

    /// Approximate memory footprint, for the panel cache.
    pub fn approx_bytes(&self) -> usize {
        let cells = self.n_dates() * self.n_symbols();
        cells * ((11 + self.extra.len()) * 8 + 1)
            + self.symbols.len() * 48
            + self.split_adjustments.capacity() * size_of::<(usize, usize, f64)>()
            + self.bars.capacity() * size_of::<i64>()
            + self.bar_ends.capacity() * size_of::<i64>()
            + self.bar_to_idx.capacity() * size_of::<(i64, usize)>()
            + self.timezone.capacity()
            + self.categorical.values().map(CategoricalColumn::approx_bytes).sum::<usize>()
    }

    /// Raw fields the source provides in this panel.
    pub fn available_fields(&self) -> Vec<String> {
        let mut v: Vec<String> = ["open", "high", "low", "close", "volume", "ret", "adv20"].iter().map(|s| s.to_string()).collect();
        if self.has_vwap {
            v.push("vwap".into());
        }
        if self.has_dividends {
            v.push("dividend".into());
        }
        v.extend(self.extra.keys().cloned());
        v
    }

    pub fn categorical_field(&self, name: &str) -> Option<&CategoricalColumn> {
        self.categorical.get(name)
    }

    pub fn categorical_fields(&self) -> Vec<String> {
        self.categorical.keys().cloned().collect()
    }

    pub fn field(&self, name: &str) -> Option<&[f64]> {
        match name {
            "open" => Some(&self.open),
            "high" => Some(&self.high),
            "low" => Some(&self.low),
            "close" => Some(&self.close),
            "volume" => Some(&self.volume),
            "vwap" if self.has_vwap => Some(&self.vwap),
            "dividend" => Some(&self.dividend),
            "ret" => Some(&self.ret),
            "adv20" => Some(&self.adv20),
            other => self.extra.get(other).map(|v| v.as_slice()),
        }
    }

    pub fn symbol_candles(&self, symbol: &str) -> Result<Vec<OhlcvBar>> {
        let s = self.symbol_to_idx.get(symbol).copied()
            .or_else(||self.segments.items.iter().filter(|(_,seg)|seg.aliases.iter().any(|a|a.symbol==symbol))
                .max_by_key(|(_,seg)|seg.end).and_then(|(key,_)|self.symbol_to_idx.get(key).copied()))
            .ok_or_else(|| anyhow!("instrument '{}' has no data in source '{}'", symbol, self.source_id))?;
        let n = self.symbols.len();
        let mut out = Vec::with_capacity(self.n_dates());
        for t in 0..self.n_dates() {
            let i = t * n + s;
            let c = self.close[i];
            if !c.is_finite() {
                continue;
            }
            out.push(OhlcvBar {
                time: self.bar_label(t),
                open: self.open[i],
                high: self.high[i],
                low: self.low[i],
                close: c,
                volume: if self.volume[i].is_finite() { self.volume[i] } else { 0.0 },
                dividend: if self.dividend[i].is_finite() { self.dividend[i] } else { 0.0 },
            });
        }
        Ok(out)
    }

    /// Resolve a symbol written in an external file: a global id, or a bare code in this panel's market.
    pub fn resolve_symbol(&self, raw: &str) -> Option<usize> {
        if let Some(&i) = self.symbol_to_idx.get(raw) {
            return Some(i);
        }
        if !raw.contains(':') {
            return self.symbol_to_idx.get(&format!("{}:{}", self.market, raw.to_uppercase())).copied();
        }
        None
    }

    /// Resolve literal aliases at the observation, never through today's ticker owner.
    pub fn resolve_symbol_at(&self, raw:&str, t:usize) -> Option<usize> {
        if self.segments.items.is_empty(){return self.resolve_symbol(raw)}
        let full = if raw.contains(':'){raw.to_owned()}else{format!("{}:{}",self.market,raw.to_uppercase())};
        let mut matches = (0..self.n_symbols()).filter(|&s| {
            self.segment(s).is_some_and(|seg|seg.segment_id==raw || self.display_at(t,s)==full)
                && self.close[self.idx(t,s)].is_finite()
        });
        let first=matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// Load an external CSV or Parquet artifact (date, symbol, value) aligned to this panel.
    /// Returns the matrix and how many rows fell outside the panel.
    pub fn load_artifact(&self, path: &Path, date_col: &str, symbol_col: &str, value_col: &str) -> Result<(Vec<f64>, usize)> {
        if is_parquet_file(path) {
            self.load_artifact_parquet(path, date_col, symbol_col, value_col)
        } else {
            self.load_artifact_csv(path, date_col, symbol_col, value_col)
        }
    }

    /// Load an external CSV artifact (date, symbol, value) aligned to this panel.
    /// Returns the matrix and how many rows fell outside the panel.
    pub fn load_artifact_csv(&self, path: &Path, date_col: &str, symbol_col: &str, value_col: &str) -> Result<(Vec<f64>, usize)> {
        let mut rdr = csv::Reader::from_path(path).with_context(|| format!("failed to open artifact csv {}", path.display()))?;
        let headers = rdr.headers()?.clone();
        let pos = |c: &str| headers.iter().position(|h| h == c).ok_or_else(|| anyhow!("column '{}' not found in {}", c, path.display()));
        let (d_idx, s_idx, v_idx) = (pos(date_col)?, pos(symbol_col)?, pos(value_col)?);
        let mut mat = vec![f64::NAN; self.n_dates() * self.n_symbols()];
        let n = self.symbols.len();
        let mut outside = 0usize;
        for rec in rdr.records() {
            let rec = rec?;
            let d = rec.get(d_idx).unwrap_or("").trim();
            let s = rec.get(s_idx).unwrap_or("").trim();
            let v: f64 = rec.get(v_idx).unwrap_or("").trim().parse().unwrap_or(f64::NAN);
            let bar = self.artifact_bar_index(artifact_text_bar_legacy_prefix(d, self.timeframe), path)?;
            match (bar, bar.and_then(|t|self.resolve_symbol_at(s,t))) {
                (Some(ti), Some(si)) => mat[ti * n + si] = v,
                _ => outside += 1,
            }
        }
        Ok((mat, outside))
    }

    pub fn load_artifact_parquet(&self, path: &Path, date_col: &str, symbol_col: &str, value_col: &str) -> Result<(Vec<f64>, usize)> {
        let file = fs::File::open(path).with_context(|| format!("failed to open artifact parquet {}", path.display()))?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)
            .with_context(|| format!("invalid parquet artifact {}", path.display()))?;
        let schema = builder.schema();
        for c in [date_col, symbol_col, value_col] {
            if schema.column_with_name(c).is_none() {
                bail!("column '{}' not found in {}", c, path.display());
            }
        }
        let reader = builder.build()?;
        let mut mat = vec![f64::NAN; self.n_dates() * self.n_symbols()];
        let n = self.symbols.len();
        let mut outside = 0usize;
        for batch in reader {
            let b = batch?;
            let bars = extract_artifact_bars(b.column_by_name(date_col).unwrap().as_ref(), self.timeframe, path)?;
            let syms = extract_utf8_strings(b.column_by_name(symbol_col).unwrap().as_ref(), symbol_col, path)?;
            let vals = extract_f64_values(b.column_by_name(value_col).unwrap().as_ref(), value_col, path)?;
            for i in 0..b.num_rows() {
                let bar = self.artifact_bar_index(bars[i], path)?;
                match (bar, bar.and_then(|t|self.resolve_symbol_at(&syms[i],t))) {
                    (Some(ti), Some(si)) => mat[ti * n + si] = vals[i],
                    _ => outside += 1,
                }
            }
        }
        Ok((mat, outside))
    }

    fn artifact_bar_index(&self, bar: Option<i64>, path: &Path) -> Result<Option<usize>> {
        if self.timeframe != Timeframe::H4 {
            return Ok(bar.and_then(|bar| self.bar_to_idx.get(&bar).copied()));
        }
        let bar = bar.with_context(|| format!("{}: {H4_ARTIFACT_TIME}", path.display()))?;
        let bounds = self.bars.first().zip(self.bars.last());
        if bounds.is_none_or(|(&first, &last)| bar < first || bar > last) {
            return Ok(None);
        }
        let index = self.bar_to_idx.get(&bar).copied().with_context(|| {
            format!("{}: 4h artifact timestamp {bar} (UTC ms) is not aligned to a panel bar start", path.display())
        })?;
        Ok(Some(index))
    }
}

fn is_parquet_file(path: &Path) -> bool {
    if path.extension().and_then(|e| e.to_str()).map(|s| s.eq_ignore_ascii_case("parquet")).unwrap_or(false) {
        return true;
    }
    // Check magic bytes `PAR1` if extension is unusual.
    fs::read(path).ok().map(|b| b.len() >= 4 && &b[..4] == b"PAR1").unwrap_or(false)
}

/// Scan an external CSV or Parquet artifact to summarize symbol count and date range coverage.
pub fn scan_artifact_coverage(path: &Path, date_col: &str, symbol_col: &str) -> Result<Coverage> {
    let mut symbols = BTreeSet::new();
    let (mut lo, mut hi) = (String::new(), String::new());
    let mut observe = |d: &str, s: &str| {
        if !s.is_empty() {
            symbols.insert(s.to_string());
        }
        if !d.is_empty() {
            if lo.is_empty() || d < lo.as_str() {
                lo = d.to_string();
            }
            if d > hi.as_str() {
                hi = d.to_string();
            }
        }
    };

    if is_parquet_file(path) {
        let file = fs::File::open(path).with_context(|| format!("cannot open artifact {}", path.display()))?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)
            .with_context(|| format!("invalid parquet {}", path.display()))?;
        for c in [date_col, symbol_col] {
            if builder.schema().column_with_name(c).is_none() {
                bail!("column '{}' not found in {}", c, path.display());
            }
        }
        for batch in builder.build()? {
            let b = batch?;
            let bars = extract_artifact_bars(b.column_by_name(date_col).unwrap().as_ref(), Timeframe::D1, path)?;
            let syms = extract_utf8_strings(b.column_by_name(symbol_col).unwrap().as_ref(), symbol_col, path)?;
            for i in 0..b.num_rows() {
                let date = bars[i]
                    .and_then(DateTime::from_timestamp_millis)
                    .map(|time| time.date_naive().to_string())
                    .unwrap_or_default();
                observe(&date, &syms[i]);
            }
        }
    } else {
        let mut rdr = csv::Reader::from_path(path).map_err(|e| anyhow!("cannot open artifact {}: {}", path.display(), e))?;
        let headers = rdr.headers()?.clone();
        let pos = |c: &str| headers.iter().position(|h| h == c).ok_or_else(|| anyhow!("column '{}' not found in {}", c, path.display()));
        let (di, si) = (pos(date_col)?, pos(symbol_col)?);
        for rec in rdr.records() {
            let rec = rec?;
            let d = rec.get(di).unwrap_or("").trim();
            let s = rec.get(si).unwrap_or("").trim();
            observe(d, s);
        }
    }
    Ok(Coverage { symbols: symbols.len(), date_range: [lo, hi] })
}

const H4_ARTIFACT_TIME: &str =
    "4h panel requires a Timestamp or RFC3339 with a time representable in whole milliseconds";

fn artifact_text_bar(text: &str, timeframe: Timeframe) -> Option<i64> {
    let text = text.trim();
    if timeframe == Timeframe::H4 {
        // Chrono discards fractional digits beyond nanoseconds.
        if text.split_once('.').is_some_and(|(_, fraction)| {
            fraction.bytes().take_while(u8::is_ascii_digit).skip(3).any(|digit| digit != b'0')
        }) {
            return None;
        }
    } else if let Some(bar) = daily_bar_millis(text) {
        return Some(bar);
    }
    let ts = DateTime::parse_from_rfc3339(text).ok()?.to_utc();
    artifact_timestamp_bar(ts, timeframe)
}

fn artifact_text_bar_legacy_prefix(text: &str, timeframe: Timeframe) -> Option<i64> {
    let text = text.trim();
    if timeframe != Timeframe::H4 && text.is_char_boundary(10) {
        if let Some(bar) = daily_bar_millis(&text[..10]) {
            return Some(bar);
        }
    }
    artifact_text_bar(text, timeframe)
}

fn artifact_timestamp_bar(ts: DateTime<Utc>, timeframe: Timeframe) -> Option<i64> {
    match timeframe {
        Timeframe::D1 | Timeframe::W1 => Some(i64::from(ts.date_naive().to_epoch_days()) * MILLIS_PER_DAY),
        Timeframe::H4 => {
            let nanos = ts.timestamp_subsec_nanos();
            (nanos < 1_000_000_000 && nanos % 1_000_000 == 0).then(|| ts.timestamp_millis())
        }
    }
}

fn extract_artifact_bars(col: &dyn Array, timeframe: Timeframe, path: &Path) -> Result<Vec<Option<i64>>> {
    fn timestamps<T: ArrowTimestampType>(col: &dyn Array, timeframe: Timeframe) -> Vec<Option<i64>> {
        let array = col.as_primitive::<T>();
        (0..array.len())
            .map(|i| if array.is_null(i) { None } else { array.value_as_datetime(i) })
            .map(|time| artifact_timestamp_bar(time?.and_utc(), timeframe))
            .collect()
    }

    Ok(match col.data_type() {
        DataType::Date32 if timeframe != Timeframe::H4 => col.as_primitive::<Date32Type>().iter()
            .map(|days| days.map(|days| i64::from(days) * MILLIS_PER_DAY))
            .collect(),
        DataType::Utf8 => col.as_string::<i32>().iter()
            .map(|text| artifact_text_bar_legacy_prefix(text?, timeframe))
            .collect(),
        DataType::LargeUtf8 => col.as_string::<i64>().iter()
            .map(|text| artifact_text_bar_legacy_prefix(text?, timeframe))
            .collect(),
        DataType::Timestamp(unit, _) => match unit {
            TimeUnit::Second => timestamps::<TimestampSecondType>(col, timeframe),
            TimeUnit::Millisecond => timestamps::<TimestampMillisecondType>(col, timeframe),
            TimeUnit::Microsecond => timestamps::<TimestampMicrosecondType>(col, timeframe),
            TimeUnit::Nanosecond => timestamps::<TimestampNanosecondType>(col, timeframe),
        },
        other if timeframe == Timeframe::H4 => bail!("{}: {H4_ARTIFACT_TIME}, got {other:?}", path.display()),
        other => bail!("{}: unsupported date column type {:?}", path.display(), other),
    })
}

fn extract_utf8_strings(col: &dyn Array, name: &str, path: &Path) -> Result<Vec<String>> {
    let n = col.len();
    let mut out = Vec::with_capacity(n);
    match col.data_type() {
        DataType::Utf8 => {
            let a = col.as_string::<i32>();
            for i in 0..n { out.push(if a.is_null(i) { String::new() } else { a.value(i).trim().to_string() }); }
        }
        DataType::LargeUtf8 => {
            let a = col.as_string::<i64>();
            for i in 0..n { out.push(if a.is_null(i) { String::new() } else { a.value(i).trim().to_string() }); }
        }
        other => bail!("{}: column '{}' must be Utf8, got {:?}", path.display(), name, other),
    }
    Ok(out)
}

fn extract_f64_values(col: &dyn Array, name: &str, path: &Path) -> Result<Vec<f64>> {
    let n = col.len();
    let mut out = Vec::with_capacity(n);
    match col.data_type() {
        DataType::Float64 => {
            let a = col.as_primitive::<Float64Type>();
            for i in 0..n { out.push(if a.is_null(i) { f64::NAN } else { a.value(i) }); }
        }
        DataType::Float32 => {
            let a = col.as_primitive::<Float32Type>();
            for i in 0..n { out.push(if a.is_null(i) { f64::NAN } else { a.value(i) as f64 }); }
        }
        other => bail!("{}: column '{}' must be Float64/Float32, got {:?}", path.display(), name, other),
    }
    Ok(out)
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Row {
    pub(crate) open: f64,
    pub(crate) high: f64,
    pub(crate) low: f64,
    pub(crate) close: f64,
    pub(crate) volume: f64,
    pub(crate) vwap: f64,
    pub(crate) dividend: f64,
}

fn daily_bar_millis(label: &str) -> Option<i64> {
    let bytes = label.as_bytes();
    if bytes.len() != 10
        || !bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
    {
        return None;
    }
    let date = NaiveDate::parse_from_str(label, "%Y-%m-%d").ok()?;
    Some(i64::from(date.to_epoch_days()) * MILLIS_PER_DAY)
}

/// Convert a window endpoint to an inclusive start or exclusive end on the millisecond timeline.
pub fn bar_window_bound(label: &str, end: bool) -> Result<i64> {
    let (time, date_only) = parse_bar_window_time(label)?;
    if date_only && end {
        return Ok(time.timestamp_millis() + MILLIS_PER_DAY);
    }
    // An exact instant includes a bar at that millisecond on either endpoint. A
    // fractional start between bar timestamps rounds up to the next millisecond.
    Ok(time.timestamp_millis() + i64::from(end || time.timestamp_subsec_nanos() % 1_000_000 != 0))
}

/// The UTC date of a window start, used for calendar-day warm-up.
pub fn bar_window_start_date(label: &str) -> Result<NaiveDate> {
    Ok(parse_bar_window_time(label)?.0.date_naive())
}

fn parse_bar_window_time(label: &str) -> Result<(DateTime<Utc>, bool)> {
    if let Some(midnight) = daily_bar_millis(label) {
        return Ok((DateTime::from_timestamp_millis(midnight).unwrap(), true));
    }
    let time = DateTime::parse_from_rfc3339(label)
        .with_context(|| format!("expected a YYYY-MM-DD date or RFC3339 timestamp with a timezone, got '{label}'"))?;
    Ok((time.to_utc(), false))
}

#[derive(Debug, Clone)]
pub struct InvalidWindow {
    pub start: String,
    pub end: String,
}

impl std::fmt::Display for InvalidWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "window start must be on or before end in UTC ({}..{})", self.start, self.end)
    }
}

impl std::error::Error for InvalidWindow {}

/// A bounded window in UTC milliseconds. Starts are inclusive and ends are exclusive.
pub fn bar_window_bounds(start: &str, end: &str) -> Result<std::ops::Range<i64>> {
    let first = bar_window_bound(start, false)?;
    let after_last = bar_window_bound(end, true)?;
    if first >= after_last {
        bail!(InvalidWindow { start: start.into(), end: end.into() });
    }
    Ok(first..after_last)
}

impl MarketPanel {
    /// A panel from aligned [T x N] prices, only for tests and synthetic studies.
    /// Labels must be `YYYY-MM-DD` or `day-N`. Returns include `dividend`.
    pub fn from_prices(
        dates: Vec<String>,
        symbols: Vec<String>,
        open: Vec<f64>,
        close: Vec<f64>,
        dividend: Vec<f64>,
        member: Vec<bool>,
    ) -> MarketPanel {
        let (t_len, n_len) = (dates.len(), symbols.len());
        let total = t_len * n_len;
        assert!(open.len() == total && close.len() == total && dividend.len() == total && member.len() == total);
        let bars: Vec<_> = dates
            .iter()
            .map(|label| {
                daily_bar_millis(label)
                    .or_else(|| {
                        // Older DSL fixtures number synthetic days from the epoch.
                        let day: u32 = label.strip_prefix("day-")?.parse().ok()?;
                        let bar = i64::from(day) * MILLIS_PER_DAY;
                        DateTime::from_timestamp_millis(bar).map(|_| bar)
                    })
                    .unwrap_or_else(|| panic!("invalid synthetic daily date '{label}'"))
            })
            .collect();
        let volume = vec![1_000_000.0; total];
        let (ret, open_to_next_open_ret, close_to_next_close_ret, adv20) = derive(&open, &close, &volume, &dividend, t_len, n_len);
        MarketPanel {
            source_id: "synthetic".into(),
            source_name: "synthetic".into(),
            universe_id: "synthetic".into(),
            market: "US".into(),
            price_adjusted: true,
            has_dividends: dividend.iter().any(|d| *d != 0.0),
            has_vwap: false,
            vwap_filled: Vec::new(),
            quality_warnings: 0,
            segments: Default::default(),
            split_adjustments: Vec::new(),
            bar_to_idx: bars.iter().enumerate().map(|(i, &bar)| (bar, i)).collect(),
            symbol_to_idx: symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect(),
            bar_ends: bars.iter().map(|&bar| native_bar_end("US", Timeframe::D1, bar)).collect(),
            bars,
            timeframe: Timeframe::D1,
            bars_per_year_override: None,
            timezone: "UTC".into(),
            symbols,
            member,
            high: close.clone(),
            low: close.clone(),
            vwap: close.clone(),
            open,
            close,
            volume,
            dividend,
            ret,
            open_to_next_open_ret,
            close_to_next_close_ret,
            adv20,
            extra: BTreeMap::new(),
            categorical: BTreeMap::new(),
        }
    }
}

/// Whether `date` falls in any membership range (`start` and `end` inclusive; no `end` = still a member).
pub fn in_membership(ranges: &[(String, Option<String>)], date: &str) -> bool {
    ranges.iter().any(|(s, e)| date >= s.as_str() && e.as_deref().map(|e| date <= e).unwrap_or(true))
}

#[derive(Default)]
pub(crate) struct CategoricalBuilder {
    dict: Vec<String>,
    dict_index: HashMap<String, u32>,
    /// Codes indexed by symbol and by the row's index in `PanelBuilder::rows` for that symbol.
    pub(crate) rows: BTreeMap<String, Vec<u32>>,
}

impl CategoricalBuilder {
    fn push(&mut self, symbol: &str, row_idx: usize, value: Option<&str>) -> Result<()> {
        let code = match value {
            None => MISSING_CATEGORY,
            Some(value) => {
                if let Some(&code) = self.dict_index.get(value) {
                    code
                } else {
                    if self.dict.len() == MISSING_CATEGORY as usize {
                        bail!("categorical dictionary exhausted its u32 codes");
                    }
                    let code = self.dict.len() as u32;
                    self.dict.push(value.to_string());
                    self.dict_index.insert(value.to_string(), code);
                    code
                }
            }
        };
        let codes = self.rows.entry(symbol.to_string()).or_default();
        codes.resize(row_idx, MISSING_CATEGORY);
        codes.push(code);
        Ok(())
    }
}

/// Accumulates standard bar batches into a panel.
#[derive(Default)]
pub struct PanelBuilder {
    pub(crate) coverage_bars: BTreeSet<i64>,
    pub(crate) timeframe: Timeframe,
    pub(crate) rows: BTreeMap<String, Vec<(i64, Row)>>,
    /// Source fields beyond bars, in first-seen order; `extra_rows` holds their values per row.
    pub(crate) extra_names: Vec<String>,
    pub(crate) extra_rows: BTreeMap<String, Vec<Vec<f64>>>,
    pub(crate) categorical: BTreeMap<String, CategoricalBuilder>,
    /// Coverage of the retained target buckets, keyed by the grouping timestamp.
    pub(crate) resampled: Option<BTreeMap<i64, BarCoverage>>,
    has_vwap: bool,
    has_dividend_col: bool,
    dividends_suppressed: bool,
}

impl PanelBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_timeframe(timeframe: Timeframe) -> Self {
        Self { timeframe, ..Self::default() }
    }

    pub fn add_batch(&mut self, b: &RecordBatch) -> Result<()> {
        self.add_batch_in_range(b, None, None)
    }

    pub(crate) fn add_batch_in_range(
        &mut self, b: &RecordBatch, start: Option<i64>, end_exclusive: Option<i64>,
    ) -> Result<()> {
        use std::borrow::Cow;

        let sym = b.column_by_name("symbol").ok_or_else(|| anyhow!("batch has no 'symbol' column"))?;
        let ts = b.column_by_name("ts").ok_or_else(|| anyhow!("batch has no 'ts' column"))?;
        let bars: Cow<'_, [i64]> = match (self.timeframe, ts.data_type()) {
            (Timeframe::D1 | Timeframe::W1, DataType::Date32) => {
                ts.as_primitive::<Date32Type>().values().iter()
                    .map(|&days| i64::from(days) * MILLIS_PER_DAY).collect::<Vec<_>>().into()
            }
            (Timeframe::H4, DataType::Timestamp(TimeUnit::Millisecond, _)) => {
                Cow::Borrowed(ts.as_primitive::<TimestampMillisecondType>().values())
            }
            (Timeframe::D1 | Timeframe::W1, actual) => bail!("{} panel needs Date32 'ts', got {actual:?}", self.timeframe),
            (Timeframe::H4, actual) => bail!("4h panel needs Timestamp(ms, UTC) 'ts', got {actual:?}"),
        };
        let sym = sym.as_string::<i32>();
        let col = |n: &str| b.column_by_name(n).map(|c| c.as_primitive::<Float64Type>().clone());
        let (o, h, l, c, v, vw, dv) = (col("open"), col("high"), col("low"), col("close"), col("volume"), col("vwap"), col("dividend"));
        // Any other numeric column is a source field.
        let mut extras: Vec<(usize, arrow_array::PrimitiveArray<Float64Type>)> = Vec::new();
        let mut categories = Vec::new();
        for (f, column) in b.schema().fields().iter().zip(b.columns()) {
            let name = f.name();
            if f.data_type() == &DataType::Utf8 && !is_reserved_field(name) {
                self.categorical.entry(name.clone()).or_default();
                categories.push((name.clone(), column.as_string::<i32>()));
            }
            if is_bar_field(name)
                || matches!(name.as_str(), "symbol" | "ts" | "open_to_next_open_ret" | "close_to_next_close_ret")
                || f.data_type() != &DataType::Float64
            {
                continue;
            }
            let slot = match self.extra_names.iter().position(|n| n == name) {
                Some(i) => i,
                None => {
                    self.extra_names.push(name.clone());
                    self.extra_names.len() - 1
                }
            };
            extras.push((slot, b.column_by_name(name).unwrap().as_primitive::<Float64Type>().clone()));
        }
        let n_extra = self.extra_names.len();
        self.has_vwap |= vw.is_some();
        self.has_dividend_col |= dv.is_some();
        let get = |a: &Option<arrow_array::PrimitiveArray<Float64Type>>, i: usize| -> f64 {
            match a {
                Some(a) if !a.is_null(i) => a.value(i),
                _ => f64::NAN,
            }
        };
        for (i, &bar) in bars.iter().enumerate() {
            if start.is_some_and(|start| bar < start) || end_exclusive.is_some_and(|end| bar >= end) {
                continue;
            }
            let symbol = sym.value(i);
            let row = Row {
                open: get(&o, i),
                high: get(&h, i),
                low: get(&l, i),
                close: get(&c, i),
                volume: get(&v, i),
                vwap: get(&vw, i),
                dividend: get(&dv, i),
            };
            let rows = self.rows.entry(symbol.to_string()).or_default();
            let row_idx = rows.len();
            rows.push((bar, row));
            if !extras.is_empty() {
                let mut vals = vec![f64::NAN; n_extra];
                for (slot, a) in &extras {
                    if !a.is_null(i) {
                        vals[*slot] = a.value(i);
                    }
                }
                let list = self.extra_rows.entry(symbol.to_string()).or_default();
                // Rows of this symbol without extras so far stay aligned with NaN.
                while list.len() < row_idx {
                    list.push(Vec::new());
                }
                list.push(vals);
            }
            for (name, values) in &categories {
                let value = (!values.is_null(i)).then(|| values.value(i));
                self.categorical.get_mut(name).unwrap().push(symbol, row_idx, value)
                    .with_context(|| format!("categorical field '{name}'"))?;
            }
        }
        Ok(())
    }

    /// Native split observations, collected before resampling can combine ratios.
    pub(crate) fn split_events(&self) -> Vec<(i64, usize, f64)> {
        let Some(slot) = self.extra_names.iter().position(|field| field == "split_ratio") else {
            return Vec::new();
        };
        let mut events = Vec::new();
        for (s, (symbol, rows)) in self.rows.iter().enumerate() {
            let Some(values) = self.extra_rows.get(symbol) else { continue };
            let mut symbol_events = BTreeMap::new();
            for ((bar, row), values) in rows.iter().zip(values) {
                let Some(&ratio) = values.get(slot) else { continue };
                if row.close.is_finite() {
                    if ratio != 1.0 {
                        symbol_events.insert(*bar, ratio);
                    } else {
                        symbol_events.remove(bar);
                    }
                }
            }
            events.extend(symbol_events.into_iter().map(|(bar, ratio)| (bar, s, ratio)));
        }
        events.sort_unstable_by_key(|&(bar, s, _)| (bar, s));
        events
    }

    /// Clear dividends already reflected in the source prices and count one warning if any were nonzero.
    pub fn suppress_dividends(&mut self) -> usize {
        self.dividends_suppressed = true;
        self.has_dividend_col = false;
        let mut any_nonzero = false;
        for (_, row) in self.rows.values_mut().flatten() {
            any_nonzero |= row.dividend.is_finite() && row.dividend != 0.0;
            row.dividend = 0.0;
        }
        usize::from(any_nonzero)
    }

    pub fn finish(
        self,
        source_id: &str,
        source_name: &str,
        universe_id: &str,
        market: &str,
        price_adjusted: bool,
        is_member: impl Fn(&str, &str) -> bool,
        quality_warnings: usize,
    ) -> Result<MarketPanel> {
        let resampled = self.resampled.as_ref();
        let (bars, bar_ends): (Vec<_>, Vec<_>) = if let Some(timeline) = resampled {
            timeline.values().map(|bar| (bar.start, bar.end)).unzip()
        } else {
            let mut all_bars = self.coverage_bars;
            for rows in self.rows.values() {
                for (bar, r) in rows {
                    if r.close.is_finite() {
                        all_bars.insert(*bar);
                    }
                }
            }
            all_bars.into_iter().map(|bar| (bar, native_bar_end(market, self.timeframe, bar))).unzip()
        };
        let bar_to_idx: HashMap<_, _> = bars.iter().enumerate().map(|(i, &bar)| (bar, i)).collect();
        let bucket_to_idx = resampled.map(|timeline| -> HashMap<_, _> {
            timeline.keys().enumerate().map(|(i, &key)| (key, i)).collect()
        });
        let row_to_idx = bucket_to_idx.as_ref().unwrap_or(&bar_to_idx);
        let keep_row = |row: &Row| resampled.is_some() || row.close.is_finite();
        let symbols: Vec<String> = self.rows.keys().cloned().collect();
        let (t_len, n_len) = (bars.len(), symbols.len());
        let total = t_len * n_len;

        let mut open = vec![f64::NAN; total];
        let mut high = vec![f64::NAN; total];
        let mut low = vec![f64::NAN; total];
        let mut close = vec![f64::NAN; total];
        let mut volume = vec![f64::NAN; total];
        let mut vwap = vec![f64::NAN; total];
        let mut vwap_filled = Vec::new();
        let empty_dividend = if resampled.is_some() && !self.dividends_suppressed { f64::NAN } else { 0.0 };
        let mut dividend = vec![empty_dividend; total];
        let mut has_dividends = false;
        for (s, rows) in self.rows.values().enumerate() {
            for (bar, r) in rows {
                if !keep_row(r) {
                    continue;
                }
                let Some(&t) = row_to_idx.get(bar) else { continue };
                let i = t * n_len + s;
                open[i] = r.open;
                high[i] = r.high;
                low[i] = r.low;
                close[i] = r.close;
                volume[i] = if resampled.is_some() || r.volume.is_finite() { r.volume } else { 0.0 };
                let filled = resampled.is_none() && (!r.vwap.is_finite() || r.vwap <= 0.0);
                vwap[i] = if filled { r.close } else { r.vwap };
                if self.has_vwap && filled {
                    if vwap_filled.is_empty() { vwap_filled = vec![false; total]; }
                    vwap_filled[i] = true;
                } else if !vwap_filled.is_empty() {
                    vwap_filled[i] = false;
                }
                if r.dividend.is_finite() && r.dividend != 0.0 {
                    dividend[i] = r.dividend;
                    has_dividends = true;
                } else {
                    dividend[i] = 0.0;
                }
            }
        }

        let mut extra: BTreeMap<String, Vec<f64>> = self.extra_names.iter().map(|n| (n.clone(), vec![f64::NAN; total])).collect();
        for (s, (sym, rows)) in self.rows.iter().enumerate() {
            let Some(vals) = self.extra_rows.get(sym) else { continue };
            for ((bar, r), v) in rows.iter().zip(vals.iter()) {
                if !keep_row(r) {
                    continue;
                }
                let Some(&t) = row_to_idx.get(bar) else { continue };
                for (k, name) in self.extra_names.iter().enumerate() {
                    if let Some(x) = v.get(k) {
                        extra.get_mut(name).unwrap()[t * n_len + s] = *x;
                    }
                }
            }
        }

        let mut categorical = BTreeMap::new();
        for (name, column) in self.categorical {
            let mut codes = vec![MISSING_CATEGORY; total];
            for (s, (sym, rows)) in self.rows.iter().enumerate() {
                let Some(row_codes) = column.rows.get(sym) else { continue };
                for ((bar, r), &code) in rows.iter().zip(row_codes) {
                    if !keep_row(r) {
                        continue;
                    }
                    let Some(&t) = row_to_idx.get(bar) else { continue };
                    codes[t * n_len + s] = code;
                }
            }
            categorical.insert(name, CategoricalColumn { dict: column.dict, codes });
        }

        if !vwap_filled.iter().any(|&filled| filled) { vwap_filled = Vec::new(); }
        let (ret, open_to_next_open_ret, close_to_next_close_ret, adv20) = derive(&open, &close, &volume, &dividend, t_len, n_len);
        let mut panel = MarketPanel {
            source_id: source_id.to_string(),
            source_name: source_name.to_string(),
            universe_id: universe_id.to_string(),
            market: market.to_string(),
            price_adjusted,
            has_dividends: has_dividends || self.has_dividend_col,
            has_vwap: self.has_vwap,
            vwap_filled,
            quality_warnings,
            segments: Default::default(),
            split_adjustments: Vec::new(),
            bar_to_idx,
            symbol_to_idx: symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect(),
            bars,
            bar_ends,
            timeframe: self.timeframe,
            bars_per_year_override: None,
            timezone: "UTC".into(),
            symbols,
            member: vec![false; total],
            open,
            high,
            low,
            close,
            volume,
            vwap,
            dividend,
            ret,
            open_to_next_open_ret,
            close_to_next_close_ret,
            adv20,
            extra,
            categorical,
        };
        let dates: Vec<_> = match resampled {
            Some(timeline) => timeline.values().map(|bar| bar.member_date).collect(),
            None => (0..t_len).map(|t| panel.bar_date(t)).collect(),
        };
        for (t, date) in dates.iter().enumerate() {
            let date = date.to_string();
            for (s, symbol) in panel.symbols.iter().enumerate() {
                panel.member[t * n_len + s] = is_member(symbol, &date);
            }
        }
        Ok(panel)
    }
}

#[allow(clippy::type_complexity)]
fn derive(open: &[f64], close: &[f64], volume: &[f64], dividend: &[f64], t_len: usize, n_len: usize) -> (Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
    let total = t_len * n_len;
    let mut ret = vec![f64::NAN; total];
    let mut o2o = vec![f64::NAN; total];
    let mut c2c = vec![f64::NAN; total];
    let mut adv20 = vec![f64::NAN; total];
    for s in 0..n_len {
        let mut dv_buf = Vec::with_capacity(t_len);
        for t in 0..t_len {
            let i = t * n_len + s;
            if t > 0 {
                let prev = (t - 1) * n_len + s;
                if close[prev].is_finite() && close[prev] > 0.0 && close[i].is_finite() {
                    ret[i] = (close[i] + dividend[i]) / close[prev] - 1.0;
                }
            }
            if t + 1 < t_len {
                let next = (t + 1) * n_len + s;
                if open[i].is_finite() && open[i] > 0.0 && open[next].is_finite() {
                    o2o[i] = (open[next] + dividend[next]) / open[i] - 1.0;
                }
                if close[i].is_finite() && close[i] > 0.0 && close[next].is_finite() {
                    c2c[i] = (close[next] + dividend[next]) / close[i] - 1.0;
                }
            }
            let dv = if close[i].is_finite() && volume[i].is_finite() { close[i] * volume[i] } else { f64::NAN };
            dv_buf.push(dv);
            if t + 1 >= 20 {
                let (mut sum, mut cnt) = (0.0, 0usize);
                for &v in &dv_buf[(t + 1 - 20)..=t] {
                    if v.is_finite() {
                        sum += v;
                        cnt += 1;
                    }
                }
                if cnt >= 10 {
                    adv20[i] = sum / cnt as f64;
                }
            }
        }
    }
    (ret, o2o, c2c, adv20)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwritten_missing_vwap_releases_mask_and_preserves_hash() {
        use arrow_array::{ArrayRef, Date32Array, Float64Array, StringArray};
        use std::sync::Arc;

        let batch = RecordBatch::try_from_iter([
            ("symbol", Arc::new(StringArray::from(vec!["A", "A"])) as ArrayRef),
            ("ts", Arc::new(Date32Array::from(vec![1, 1])) as ArrayRef),
            ("close", Arc::new(Float64Array::from(vec![10.0, 10.0])) as ArrayRef),
            ("vwap", Arc::new(Float64Array::from(vec![None, Some(10.0)])) as ArrayRef),
        ]).unwrap();
        let mut builder = PanelBuilder::new();
        builder.add_batch(&batch).unwrap();
        let mut panel = builder.finish("s", "s", "u", "US", false, |_, _| true, 0).unwrap();
        assert_eq!(panel.vwap, vec![10.0]);
        assert_eq!(panel.vwap_filled.len(), 0);
        assert_eq!(panel.vwap_filled.capacity(), 0);
        let empty_hash = crate::hash::panel_snapshot_hash(&panel);
        panel.vwap_filled = vec![false; panel.vwap.len()];
        assert_eq!(empty_hash, crate::hash::panel_snapshot_hash(&panel));
    }

    #[test]
    fn native_vwap_fills_only_invalid_existing_rows() {
        use arrow_array::{ArrayRef, Date32Array, Float64Array, StringArray};
        use std::sync::Arc;
        let rows = [("A", 1, Some(10.0)), ("A", 2, None), ("A", 3, Some(0.0)),
            ("A", 4, Some(-1.0)), ("A", 5, Some(f64::NAN)), ("A", 6, Some(f64::INFINITY)),
            ("B", 1, Some(10.0))];
        let batch = RecordBatch::try_from_iter([
            ("symbol", Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.0))) as ArrayRef),
            ("ts", Arc::new(Date32Array::from_iter_values(rows.iter().map(|r| r.1))) as ArrayRef),
            ("close", Arc::new(Float64Array::from_iter_values(rows.iter().map(|_| 10.0))) as ArrayRef),
            ("vwap", Arc::new(Float64Array::from_iter(rows.iter().map(|r| r.2))) as ArrayRef),
        ]).unwrap();
        let mut builder = PanelBuilder::new();
        builder.add_batch(&batch).unwrap();
        let panel = builder.finish("s", "s", "u", "US", false, |_, _| true, 0).unwrap();
        assert!(!panel.is_vwap_filled(0));
        for t in 1..6 { assert!(panel.is_vwap_filled(t * 2)); assert_eq!(panel.vwap[t * 2], 10.0); }
        assert!(panel.vwap[3].is_nan());
        assert!(!panel.is_vwap_filled(3));
    }

    #[test]
    fn timeframe_serde_and_string_round_trip() {
        for (timeframe, label, json) in [
            (Timeframe::H4, "4h", r#""4h""#),
            (Timeframe::D1, "1d", r#""1d""#),
            (Timeframe::W1, "1w", r#""1w""#),
        ] {
            assert_eq!(timeframe.to_string(), label);
            assert_eq!(label.parse::<Timeframe>().unwrap(), timeframe);
            assert_eq!(serde_json::to_string(&timeframe).unwrap(), json);
            assert_eq!(serde_json::from_str::<Timeframe>(json).unwrap(), timeframe);
        }
        assert_eq!(Timeframe::default(), Timeframe::D1);
        assert!("1h".parse::<Timeframe>().unwrap_err().contains("1h"));
        assert!(serde_json::from_str::<Timeframe>(r#""1h""#).is_err());
    }

    #[test]
    fn annualized_bar_counts_by_market_and_timeframe() {
        use qb_schema::bars_per_year;
        for (market, daily, four_hour) in [
            ("CRYPTO", 365.0, 2190.0),
            ("CN", 242.0, 484.0),
            ("HK", 246.0, 492.0),
            ("US", 252.0, 504.0),
            ("OTHER", 252.0, 504.0),
        ] {
            assert_eq!(bars_per_year(market, Timeframe::D1), daily);
            assert_eq!(bars_per_year(market, Timeframe::W1), 52.0);
            assert_eq!(bars_per_year(market, Timeframe::H4), four_hour);
        }
    }

    fn timeline_panel(labels: [&str; 2]) -> MarketPanel {
        let dates = labels.into_iter().map(str::to_owned).collect();
        MarketPanel::from_prices(dates, vec![], vec![], vec![], vec![], vec![])
    }

    #[test]
    fn daily_and_weekly_labels_use_utc_dates() {
        let mut panel = timeline_panel(["1969-12-31", "1970-01-01"]);
        assert_eq!(panel.timeframe, Timeframe::D1);
        assert_eq!(panel.timezone, "UTC");
        assert_eq!(panel.bars, [-MILLIS_PER_DAY, 0]);
        assert_eq!(panel.n_dates(), 2);
        panel.timezone = "America/New_York".into();
        for timeframe in [Timeframe::D1, Timeframe::W1] {
            panel.timeframe = timeframe;
            assert_eq!(panel.bar_label(0), "1969-12-31");
            assert_eq!(panel.bar_label(1), "1970-01-01");
            assert_eq!(panel.bar_date(0), NaiveDate::from_ymd_opt(1969, 12, 31).unwrap());
            assert_eq!(panel.bar_index_for_label("1969-12-31"), Some(0));
            assert_eq!(panel.bar_index_for_label("1970-01-01T00:00:00Z"), Some(1));
        }
    }

    #[test]
    fn intraday_labels_round_trip_and_reject_invalid_dates() {
        let mut panel = timeline_panel(["1970-01-01", "1970-01-02"]);
        panel.timeframe = Timeframe::H4;
        panel.bars[1] = 4 * 3_600_000;
        panel.bar_to_idx = panel.bars.iter().enumerate().map(|(i, &bar)| (bar, i)).collect();
        assert_eq!(panel.bar_label(0), "1970-01-01T00:00:00Z");
        assert_eq!(panel.bar_label(1), "1970-01-01T04:00:00Z");
        assert_eq!(panel.bar_date(0), panel.bar_date(1));
        assert_eq!(panel.bar_index_for_label("1970-01-01"), Some(0));
        assert_eq!(panel.bar_index_for_label(&panel.bar_label(1)), Some(1));
        assert_eq!(panel.bar_index_for_label("1970-01-01T12:00:00+08:00"), Some(1));
        for label in ["", "day-0000", "1970-1-1", "1970-02-30", "1970-01-01T04:00:00", "1970-01-02"] {
            assert_eq!(panel.bar_index_for_label(label), None, "{label}");
        }
    }

    #[test]
    fn legacy_synthetic_day_numbers_still_construct_a_panel() {
        let panel = timeline_panel(["day-0000", "day-0002"]);
        assert_eq!(panel.bars, [0, 2 * MILLIS_PER_DAY]);
        assert_eq!(panel.bar_label(1), "1970-01-03");
    }

    #[test]
    fn total_return_includes_dividend() {
        // Close 100 -> 99 with a 2.00 dividend on day 1 is +1%, not -1%.
        let p = MarketPanel::from_prices(
            vec!["2024-01-02".into(), "2024-01-03".into()],
            vec!["US:A".into()],
            vec![100.0, 99.0],
            vec![100.0, 99.0],
            vec![0.0, 2.0],
            vec![true, true],
        );
        assert!((p.ret[1] - 0.01).abs() < 1e-12);
        assert!((p.open_to_next_open_ret[0] - 0.01).abs() < 1e-12);
        assert!(p.ret[0].is_nan(), "no return on the first day");
        assert!(p.open_to_next_open_ret[1].is_nan(), "no forward return on the last day");
    }

    #[test]
    fn membership_ranges_are_inclusive() {
        let r = vec![("2020-01-01".to_string(), Some("2020-06-30".to_string())), ("2021-01-01".to_string(), None)];
        assert!(!in_membership(&r, "2019-12-31"));
        assert!(in_membership(&r, "2020-01-01"));
        assert!(in_membership(&r, "2020-06-30"));
        assert!(!in_membership(&r, "2020-07-01"));
        assert!(!in_membership(&r, "2020-12-31"));
        assert!(in_membership(&r, "2021-01-01"));
        assert!(in_membership(&r, "2030-01-01"), "open-ended range stays a member");
        assert!(!in_membership(&[], "2020-01-01"));
    }

    use qb_adapter_sdk::{Adapter, Bar, BarSink, InstrumentEntry, NaturalOrder, ReadRequest, SourceDescription, Ts, read_collect};

    /// Two symbols, five days; BBB has no bar on day 3 and no vwap anywhere; AAA pays a dividend on day 4.
    struct ToyAdapter;

    impl Adapter for ToyAdapter {
        fn describe(&self) -> anyhow::Result<SourceDescription> {
            Ok(SourceDescription {
                kind: Default::default(),
                market: "US".into(),
                frequency: "1d".into(),
                timezone: "America/New_York".into(),
                currency: "USD".into(),
                adjustment: "split".into(),
                fields: ["open", "high", "low", "close", "volume", "vwap", "dividend", "book"].iter().map(|s| s.to_string()).collect(),
                categorical_fields: vec![],
                natural_order: NaturalOrder::BySymbol,
                memberships: vec![],
            })
        }
        fn instruments(&self) -> anyhow::Result<Vec<InstrumentEntry>> {
            Ok(vec![])
        }
        fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> anyhow::Result<()> {
            for sym in ["US:AAA", "US:BBB"] {
                if !req.wants_symbol(sym) {
                    continue;
                }
                for d in 1..=5u32 {
                    let ts = Ts::date(2024, 1, d + 1);
                    if !req.wants_date_str(&format!("2024-01-{:02}", d + 1)) || (sym == "US:BBB" && d == 3) {
                        continue;
                    }
                    let px = if sym == "US:AAA" { 100.0 + d as f64 } else { 50.0 };
                    let mut bar = Bar::ohlcv(px, px, px, px, 1000.0);
                    if sym == "US:AAA" {
                        bar.vwap = Some(px);
                        bar.dividend = Some(if d == 4 { 1.0 } else { 0.0 });
                    }
                    // `book` is a source field: AAA reports it from day 2 on, BBB never.
                    let book = if sym == "US:AAA" && d >= 2 { Some(px * 2.0) } else { None };
                    sink.push_with(sym, ts, &bar, |f| if f == "book" { book } else { None })?;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn adapter_stream_builds_aligned_panel() {
        let a = ToyAdapter;
        let desc = a.describe().unwrap();
        let req = ReadRequest { symbols: None, start: Some("2024-01-03".into()), end: None, fields: vec![] };
        let batches = read_collect(&a, &desc, &req).unwrap();
        let mut b = PanelBuilder::new();
        for batch in &batches {
            b.add_batch(batch).unwrap();
        }
        // BBB joins the universe from 2024-01-05.
        let p = b.finish("toy", "Toy", "u", "US", true, |sym, date| sym == "US:AAA" || date >= "2024-01-05", 0).unwrap();

        let labels: Vec<_> = (0..p.n_dates()).map(|t| p.bar_label(t)).collect();
        assert_eq!(labels, ["2024-01-03", "2024-01-04", "2024-01-05", "2024-01-06"], "start is pushed down");
        assert_eq!(p.timeframe, Timeframe::D1);
        assert_eq!(p.timezone, "UTC");
        assert_eq!(p.symbols, vec!["US:AAA", "US:BBB"]);
        let (aaa, bbb) = (0, 1);
        // BBB's missing day is a gap, not a carried-forward price.
        let t4 = p.bar_index_for_label("2024-01-04").unwrap();
        assert!(p.close[p.idx(t4, bbb)].is_nan());
        assert!(p.ret[p.idx(t4 + 1, bbb)].is_nan(), "no return across a missing bar");
        // Missing vwap falls back to close; dividend enters total return.
        assert_eq!(p.vwap[p.idx(0, bbb)], p.close[p.idx(0, bbb)]);
        assert!(p.has_dividends);
        let t5 = p.bar_index_for_label("2024-01-05").unwrap();
        assert!((p.ret[p.idx(t5, aaa)] - ((104.0 + 1.0) / 103.0 - 1.0)).abs() < 1e-12);
        // Membership mask follows the closure, date by date.
        assert!(!p.is_member(0, bbb) && !p.is_member(t4, bbb));
        assert!(p.is_member(t5, bbb));
        assert!(p.is_member(0, aaa));
    }

    #[test]
    fn source_fields_reach_the_panel() {
        let a = ToyAdapter;
        let desc = a.describe().unwrap();
        let req = ReadRequest { fields: vec!["open".into(), "high".into(), "low".into(), "close".into(), "volume".into(), "book".into()], ..Default::default() };
        let mut b = PanelBuilder::new();
        for batch in &read_collect(&a, &desc, &req).unwrap() {
            b.add_batch(batch).unwrap();
        }
        let p = b.finish("toy", "Toy", "u", "US", true, |_, _| true, 0).unwrap();
        assert!(p.available_fields().contains(&"book".to_string()));
        let book = p.field("book").unwrap();
        let t = p.bar_index_for_label("2024-01-04").unwrap();
        assert_eq!(book[p.idx(t, 0)], 2.0 * 103.0);
        assert!(book[p.idx(0, 0)].is_nan(), "not yet reported");
        assert!(book[p.idx(t, 1)].is_nan(), "BBB never reports");
        assert!(p.field("eps").is_none());
    }

    #[test]
    fn adapter_reads_only_requested_symbols_and_fields() {
        let a = ToyAdapter;
        let desc = a.describe().unwrap();
        let req = ReadRequest {
            symbols: Some(vec!["US:BBB".into()]),
            start: None,
            end: Some("2024-01-03".into()),
            fields: vec!["close".into(), "vwap".into()],
        };
        let batches = read_collect(&a, &desc, &req).unwrap();
        let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
        assert_eq!(rows, 2);
        let schema = batches[0].schema();
        let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, vec!["symbol", "ts", "close", "vwap"]);
        assert_eq!(batches[0].column(3).null_count(), 2, "absent vwap is null, not NaN or 0");

        let bad = ReadRequest { fields: vec!["open_interest".into()], ..Default::default() };
        assert!(read_collect(&a, &desc, &bad).is_err(), "unknown field is refused");
    }

    #[test]
    fn categorical_columns_share_codes_and_follow_bar_alignment() {
        use arrow_array::{ArrayRef, Date32Array, Float64Array, StringArray};
        use std::sync::Arc;

        let jan_2 =
            qb_adapter_sdk::days_since_epoch(chrono::NaiveDate::from_ymd_opt(2024, 1, 2).unwrap());
        let batch = |rows: &[(&str, i32, f64, Option<f64>, Option<&str>)]| {
            let symbol = StringArray::from_iter_values(rows.iter().map(|row| row.0));
            let ts = Date32Array::from_iter_values(rows.iter().map(|row| jan_2 + row.1));
            let close = Float64Array::from_iter_values(rows.iter().map(|row| row.2));
            let book = Float64Array::from_iter(rows.iter().map(|row| row.3));
            let sector = StringArray::from_iter(rows.iter().map(|row| row.4));
            RecordBatch::try_from_iter([
                ("symbol", Arc::new(symbol) as ArrayRef),
                ("ts", Arc::new(ts) as ArrayRef),
                ("close", Arc::new(close) as ArrayRef),
                ("book", Arc::new(book) as ArrayRef),
                ("sector", Arc::new(sector) as ArrayRef),
            ])
            .unwrap()
        };

        let mut builder = PanelBuilder::new();
        builder
            .add_batch(&batch(&[
                ("US:A", 0, 10.0, Some(11.0), Some("Tech")),
                ("US:A", 1, 10.0, Some(12.0), Some("Tech")),
            ]))
            .unwrap();
        builder
            .add_batch(&batch(&[
                ("US:B", 0, 21.0, Some(21.0), Some("Tech")),
                ("US:B", 1, 20.0, None, None),
                ("US:A", 2, f64::INFINITY, Some(900.0), Some("Filtered")),
                ("US:B", 2, 22.0, Some(23.0), Some("")),
                ("US:A", 3, 10.0, Some(13.0), Some("Tech")),
            ]))
            .unwrap();
        let mut panel = builder
            .finish("toy", "Toy", "u", "US", true, |_, _| true, 0)
            .unwrap();

        assert_eq!(
            (0..panel.n_dates()).map(|t| panel.bar_label(t)).collect::<Vec<_>>(),
            ["2024-01-02", "2024-01-03", "2024-01-04", "2024-01-05"]
        );
        assert_eq!(panel.symbols, ["US:A", "US:B"]);
        let sector = panel.categorical_field("sector").unwrap();
        let book = panel.field("book").unwrap();
        let tech = sector.codes[0];
        let empty = sector.codes[5];
        assert_ne!(tech, empty);
        assert_eq!(
            sector.codes,
            [
                tech,
                tech,
                tech,
                MISSING_CATEGORY,
                MISSING_CATEGORY,
                empty,
                tech,
                MISSING_CATEGORY
            ]
        );
        let cells = [
            (Some("Tech"), Some(11.0)),
            (Some("Tech"), Some(21.0)),
            (Some("Tech"), Some(12.0)),
            (None, None), // Explicit nulls on B.
            (None, None), // Non-finite close on A.
            (Some(""), Some(23.0)),
            (Some("Tech"), Some(13.0)),
            (None, None), // Missing bar on B.
        ];
        for (idx, (category, numeric)) in cells.into_iter().enumerate() {
            assert_eq!(sector.get(idx), category, "sector at cell {idx}");
            match numeric {
                Some(value) => assert_eq!(book[idx], value, "book at cell {idx}"),
                None => assert!(book[idx].is_nan(), "book at cell {idx}"),
            }
        }

        let category_bytes = sector.approx_bytes();
        let total_bytes = panel.approx_bytes();
        panel.categorical.clear();
        assert!(category_bytes > 0);
        assert_eq!(total_bytes, panel.approx_bytes() + category_bytes);
    }

    fn artifact_fixture_panel(timeframe: Timeframe, bars: Vec<i64>) -> MarketPanel {
        let n = bars.len();
        let mut panel = MarketPanel::from_prices(
            (0..n).map(|i| format!("day-{i}")).collect(),
            vec!["US:AAA".into()],
            vec![1.0; n],
            vec![1.0; n],
            vec![0.0; n],
            vec![true; n],
        );
        panel.timeframe = timeframe;
        panel.bar_to_idx = bars.iter().enumerate().map(|(i, &bar)| (bar, i)).collect();
        panel.bars = bars;
        panel
    }

    fn write_artifact_times(path: &Path, times: arrow_array::ArrayRef) {
        use arrow_array::{Float64Array, StringArray};
        use arrow_schema::{Field, Schema};
        use parquet::arrow::ArrowWriter;
        use std::sync::Arc;

        let schema = Arc::new(Schema::new(vec![
            Field::new("date", times.data_type().clone(), false),
            Field::new("symbol", DataType::Utf8, false),
            Field::new("score", DataType::Float64, false),
        ]));
        let batch = RecordBatch::try_new(schema.clone(), vec![
            times,
            Arc::new(StringArray::from(vec!["US:AAA"; 2])),
            Arc::new(Float64Array::from(vec![1.0, 2.0])),
        ]).unwrap();
        let mut writer = ArrowWriter::try_new(fs::File::create(path).unwrap(), schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
    }

    #[test]
    fn daily_and_weekly_arrow_timestamps_floor_to_utc_dates() {
        use arrow_array::{
            ArrayRef, Date32Array, TimestampMicrosecondArray,
            TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray,
        };
        use std::sync::Arc;

        let path = std::env::temp_dir().join(format!("qb-artifact-daily-{}.parquet", std::process::id()));
        let arrays: [ArrayRef; 5] = [
            Arc::new(Date32Array::from(vec![-1, 0])),
            Arc::new(TimestampSecondArray::from(vec![-1, 1])),
            Arc::new(TimestampMillisecondArray::from(vec![-1, 1]).with_timezone("UTC")),
            Arc::new(TimestampMicrosecondArray::from(vec![-1, 1])),
            Arc::new(TimestampNanosecondArray::from(vec![-1, 1])),
        ];
        for times in arrays {
            write_artifact_times(&path, times);
            for timeframe in [Timeframe::D1, Timeframe::W1] {
                let panel = artifact_fixture_panel(timeframe, vec![-MILLIS_PER_DAY, 0]);
                assert_eq!(panel.load_artifact(&path, "date", "symbol", "score").unwrap(), (vec![1.0, 2.0], 0));
            }
            let coverage = scan_artifact_coverage(&path, "date", "symbol").unwrap();
            assert_eq!(coverage.date_range, ["1969-12-31", "1970-01-01"]);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn daily_and_weekly_parquet_text_retains_legacy_date_prefixes() {
        use arrow_array::{ArrayRef, LargeStringArray, StringArray};
        use std::sync::Arc;

        let jan2 = daily_bar_millis("2024-01-02").unwrap();
        let path = std::env::temp_dir().join(format!("qb-artifact-text-dates-{}.parquet", std::process::id()));
        let csv = path.with_extension("csv");
        let texts = ["2024-01-02 00:00:00", "2024-01-02T20:00:00-05:00"];
        for times in [
            Arc::new(StringArray::from(texts.to_vec())) as ArrayRef,
            Arc::new(LargeStringArray::from(texts.to_vec())),
        ] {
            write_artifact_times(&path, times);
            let coverage = scan_artifact_coverage(&path, "date", "symbol").unwrap();
            assert_eq!(coverage.symbols, 1);
            assert_eq!(coverage.date_range, ["2024-01-02", "2024-01-02"]);
            for timeframe in [Timeframe::D1, Timeframe::W1] {
                let panel = artifact_fixture_panel(timeframe, vec![jan2, jan2 + MILLIS_PER_DAY]);
                let (matrix, outside) = panel.load_artifact(&path, "date", "symbol", "score").unwrap();
                // Both rows match January 2, so the second row overwrites the first.
                assert_eq!((matrix[0], outside), (2.0, 0));
                assert!(matrix[1].is_nan());
            }
        }
        for times in [
            Arc::new(StringArray::from(vec!["2024-01-02", "123456789é"])) as ArrayRef,
            Arc::new(LargeStringArray::from(vec!["2024-01-02", "短"])),
        ] {
            write_artifact_times(&path, times);
            let panel = artifact_fixture_panel(Timeframe::D1, vec![jan2, jan2 + MILLIS_PER_DAY]);
            let (matrix, outside) = panel.load_artifact(&path, "date", "symbol", "score").unwrap();
            assert_eq!((matrix[0], outside), (1.0, 1));
            assert!(matrix[1].is_nan());
            assert_eq!(scan_artifact_coverage(&path, "date", "symbol").unwrap().date_range, ["2024-01-02", "2024-01-02"]);
        }
        fs::write(&csv, format!("date,symbol,score\n{},US:AAA,1\n{},US:AAA,2\n", texts[0], texts[1])).unwrap();
        for timeframe in [Timeframe::D1, Timeframe::W1] {
            let panel = artifact_fixture_panel(timeframe, vec![jan2, jan2 + MILLIS_PER_DAY]);
            let (matrix, outside) = panel.load_artifact(&csv, "date", "symbol", "score").unwrap();
            assert_eq!((matrix[0], outside), (2.0, 0));
            assert!(matrix[1].is_nan());
        }
        fs::remove_file(path).unwrap();
        fs::remove_file(csv).unwrap();
    }

    #[test]
    fn four_hour_artifact_ignores_outside_times_and_rejects_misaligned_or_invalid_times() {
        use arrow_array::{ArrayRef, Date32Array, StringArray, TimestampMicrosecondArray, TimestampMillisecondArray};
        use std::sync::Arc;

        let panel = artifact_fixture_panel(Timeframe::H4, vec![-14_400_000, 0]);
        let empty = artifact_fixture_panel(Timeframe::H4, vec![]);
        let parquet = std::env::temp_dir().join(format!("qb-artifact-four-hour-{}.parquet", std::process::id()));
        let csv = parquet.with_extension("csv");
        write_artifact_times(&parquet, Arc::new(TimestampMillisecondArray::from(vec![-14_400_000, 0]).with_timezone("UTC")));
        fs::write(&csv, "date,symbol,score\n1970-01-01T01:00:00+05:00,US:AAA,1\n1970-01-01T00:00:00.0000000000Z,US:AAA,2\n").unwrap();
        for path in [&parquet, &csv] {
            assert_eq!(panel.load_artifact(path, "date", "symbol", "score").unwrap(), (vec![1.0, 2.0], 0));
            assert_eq!(empty.load_artifact(path, "date", "symbol", "score").unwrap(), (vec![], 2));
        }

        // A valid instant one millisecond beyond either edge is outside the panel.
        write_artifact_times(&parquet, Arc::new(TimestampMillisecondArray::from(vec![-14_400_001, 1])));
        fs::write(&csv, "date,symbol,score\n1969-12-31T19:59:59.999Z,US:AAA,1\n1970-01-01T00:00:00.001Z,US:AAA,2\n").unwrap();
        for path in [&parquet, &csv] {
            let (matrix, outside) = panel.load_artifact(path, "date", "symbol", "score").unwrap();
            assert_eq!(outside, 2);
            assert!(matrix.iter().all(|value| value.is_nan()));
        }

        write_artifact_times(&parquet, Arc::new(TimestampMillisecondArray::from(vec![-14_400_000, -1])));
        fs::write(&csv, "date,symbol,score\n1969-12-31T20:01:00Z,US:AAA,1\n").unwrap();
        for path in [&parquet, &csv] {
            let err = panel.load_artifact(path, "date", "symbol", "score").unwrap_err();
            assert!(err.to_string().contains("is not aligned to a panel bar start"), "{err}");
        }

        for text in [
            "1969-12-31",
            "1969-12-31T20:00:00",
            "1969-12-31T20:00:00.000001Z",
            "1969-12-31T20:00:00.0000000001Z",
            "1970-01-01T00:00:00.001001Z",
            "2016-12-31T23:59:60Z",
        ] {
            fs::write(&csv, format!("date,symbol,score\n{text},US:AAA,1\n")).unwrap();
            for panel in [&panel, &empty] {
                let err = panel.load_artifact(&csv, "date", "symbol", "score").unwrap_err();
                assert!(err.to_string().contains(H4_ARTIFACT_TIME), "{text}: {err}");
            }
        }
        for times in [
            Arc::new(Date32Array::from(vec![-1, 0])) as ArrayRef,
            Arc::new(StringArray::from(vec!["1969-12-31", "1970-01-01T00:00:00Z"])),
            Arc::new(TimestampMicrosecondArray::from(vec![-14_400_000_000, 1])),
        ] {
            write_artifact_times(&parquet, times);
            for panel in [&panel, &empty] {
                let err = panel.load_artifact(&parquet, "date", "symbol", "score").unwrap_err();
                assert!(err.to_string().contains(H4_ARTIFACT_TIME), "{err}");
            }
        }
        fs::remove_file(parquet).unwrap();
        fs::remove_file(csv).unwrap();
    }

    #[test]
    fn loads_parquet_factor_artifact() {
        use arrow_array::{Date32Array, Float64Array, StringArray};
        use arrow_schema::{Field, Schema};
        use parquet::arrow::ArrowWriter;
        use qb_adapter_sdk::days_since_epoch;
        use std::sync::Arc;

        let panel = MarketPanel::from_prices(
            vec!["2024-01-02".into(), "2024-01-03".into()],
            vec!["US:AAA".into(), "US:BBB".into()],
            vec![100.0; 4],
            vec![100.0; 4],
            vec![0.0; 4],
            vec![true; 4],
        );

        let path = std::env::temp_dir().join(format!("qb_factor_test_{}.parquet", std::process::id()));
        let schema = Arc::new(Schema::new(vec![
            Field::new("date", DataType::Date32, false),
            Field::new("symbol", DataType::Utf8, false),
            Field::new("score", DataType::Float64, true),
        ]));
        let d0 = days_since_epoch(chrono::NaiveDate::from_ymd_opt(2024, 1, 2).unwrap());
        let d1 = days_since_epoch(chrono::NaiveDate::from_ymd_opt(2024, 1, 3).unwrap());
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Date32Array::from(vec![d0, d0, d1])),
                Arc::new(StringArray::from(vec!["US:AAA", "BBB", "US:AAA"])),
                Arc::new(Float64Array::from(vec![Some(1.25), Some(-0.75), None])),
            ],
        )
        .unwrap();
        {
            let file = fs::File::create(&path).unwrap();
            let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }

        let cov = scan_artifact_coverage(&path, "date", "symbol").unwrap();
        assert_eq!(cov.symbols, 2);
        assert_eq!(cov.date_range, ["2024-01-02".to_string(), "2024-01-03".to_string()]);

        let (mat, outside) = panel.load_artifact(&path, "date", "symbol", "score").unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(outside, 0);
        assert!((mat[0] - 1.25).abs() < 1e-12);
        assert!((mat[1] - (-0.75)).abs() < 1e-12, "bare code BBB resolved to US:BBB");
        assert!(mat[2].is_nan());
    }
}
