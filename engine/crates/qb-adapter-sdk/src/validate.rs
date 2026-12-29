//! Standard-format validation of adapter output, shared by `<adapter> test`, `qb source test`
//! and the engine's per-batch checks.

use crate::{
    Adapter, InstrumentEntry, MARKETS, REQUIRED_FIELDS, ReadRequest, SourceDescription, SourceKind, collect_read, date_from_days,
    event_timestamp_type, is_reserved_field, resolve_fields, split_symbol,
};
use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::types::{Date32Type, Float64Type, TimestampMillisecondType};
use arrow_array::{Array, RecordBatch, StringArray, TimestampMillisecondArray};
use arrow_schema::DataType;
use chrono::{Datelike, Weekday};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// One actionable problem found in adapter output.
#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    pub rule: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub expected: String,
    pub actual: String,
}

impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}]", self.rule)?;
        if let Some(s) = &self.symbol {
            write!(f, " {}", s)?;
        }
        if let Some(t) = &self.ts {
            write!(f, " @ {}", t)?;
        }
        if let Some(c) = &self.column {
            write!(f, " column '{}'", c)?;
        }
        write!(f, ": expected {}, got {}", self.expected, self.actual)
    }
}

const MAX_ISSUES: usize = 50;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventSink, EventValue, FLUSH_ROWS};
    use arrow_array::{ArrayRef, Float64Array};
    use std::sync::Arc;

    fn event_description() -> SourceDescription {
        serde_json::from_value(serde_json::json!({
            "kind": "events", "market": "US", "timezone": "UTC", "currency": "USD",
            "adjustment": "raw", "fields": ["eps"], "categorical_fields": ["rating"],
            "natural_order": "by_time"
        }))
        .unwrap()
    }

    #[test]
    fn native_four_hour_is_intraday_and_weekly_is_rejected() {
        let mut desc = SourceDescription {
            kind: Default::default(),
            market: "CRYPTO".into(),
            frequency: "4h".into(),
            timezone: "UTC".into(),
            currency: "USD".into(),
            adjustment: "raw".into(),
            fields: REQUIRED_FIELDS.iter().map(|&field| field.to_string()).collect(),
            categorical_fields: vec![],
            natural_order: crate::NaturalOrder::BySymbol,
            memberships: vec![],
        };
        assert!(validate_description(&desc).is_empty());
        assert!(!desc.is_daily());
        for frequency in ["1w", "15m"] {
            desc.frequency = frequency.into();
            assert!(validate_description(&desc).is_empty());
            assert_eq!(desc.is_daily(), frequency == "1w");
        }
        desc.frequency = "2w".into();
        let issues = validate_description(&desc);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].rule, "frequency");
        assert_eq!(issues[0].expected, "1w / 1d / 4h / 1h / 15m / 5m / 1m");
    }

    #[test]
    fn event_declarations_are_nonempty_disjoint_and_use_unreserved_names() {
        let mut desc: SourceDescription = serde_json::from_value(serde_json::json!({
            "kind": "events", "market": "US", "timezone": "UTC", "currency": "USD",
            "adjustment": "raw", "fields": [], "categorical_fields": ["rating"], "natural_order": "by_time"
        })).unwrap();
        assert!(validate_description(&desc).is_empty());
        for field in ["rating", "rating_count", "available_at", "event_time", "close", "member", "symbol"] {
            desc.fields = vec![field.into()];
            assert_eq!(validate_description(&desc)[0].rule, "event_field", "{field}");
        }
        desc.fields.clear();
        desc.categorical_fields.clear();
        assert_eq!(validate_description(&desc)[0].rule, "event_field");
    }

    #[test]
    fn event_sink_projects_requested_fields_and_counts_across_flushes() {
        let desc = event_description();
        let req = ReadRequest {
            fields: vec!["rating".into(), "eps".into()],
            ..Default::default()
        };
        let mut sink = EventSink::new(&desc, resolve_fields(&desc, &req).unwrap());
        assert_eq!(sink.fields(), ["rating", "eps"]);
        for _ in 0..=FLUSH_ROWS {
            sink.push(
                "US:A",
                10,
                Some(20),
                &[
                    ("eps", EventValue::Null),
                    ("rating", EventValue::Category("buy")),
                ],
            )
            .unwrap();
        }
        let (schema, batches) = sink.finish().unwrap();
        let names: Vec<_> = schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(
            names,
            ["symbol", "event_time", "available_at", "rating", "eps"]
        );
        assert_eq!(
            batches
                .iter()
                .map(RecordBatch::num_rows)
                .collect::<Vec<_>>(),
            [FLUSH_ROWS, 1]
        );
        for batch in &batches {
            assert_eq!(batch.schema(), schema);
            assert_eq!(batch.column(3).as_string::<i32>().value(0), "buy");
            assert!(batch.column(4).is_null(0));
        }
        let (rows, issues) = validate_batches(&desc, &req, &batches);
        assert_eq!(rows, FLUSH_ROWS + 1);
        assert!(issues.is_empty());
    }

    #[test]
    fn event_sink_rejects_bad_rows_without_committing_availability_or_values() {
        let desc = event_description();
        let req = ReadRequest {
            fields: vec!["eps".into()],
            ..Default::default()
        };
        let mut sink = EventSink::new(&desc, resolve_fields(&desc, &req).unwrap());
        let good = [("eps", EventValue::Number(4.0))];
        assert!(sink.push("US:A", 10, Some(20), &[]).is_err());
        assert!(
            sink.push(
                "US:A",
                10,
                Some(20),
                &[("eps", EventValue::Null), ("rating", EventValue::Null)]
            )
            .is_err()
        );
        assert!(
            sink.push("US:A", 10, Some(20), &[("rating", EventValue::Null)])
                .is_err()
        );
        assert!(
            sink.push(
                "US:A",
                10,
                Some(20),
                &[("eps", EventValue::Category("bad"))]
            )
            .is_err()
        );
        assert!(sink.push("US:A", 10, Some(9), &good).is_err());
        sink.push("US:A", 10, None, &good).unwrap();
        assert!(sink.push("US:A", 10, Some(20), &good).is_err());
        let (schema, batches) = sink.finish().unwrap();
        assert!(schema.index_of("available_at").is_err());
        assert_eq!(batches[0].num_rows(), 1);
        assert_eq!(
            batches[0].column(2).as_primitive::<Float64Type>().value(0),
            4.0
        );
        assert!(validate_batches(&desc, &req, &batches).1.is_empty());

        let fields = resolve_fields(&desc, &ReadRequest::default()).unwrap();
        assert_eq!(fields, ["eps", "rating"]);
        let mut empty = EventSink::new(&desc, fields);
        empty.omit_available_at().unwrap();
        let (schema, batches) = empty.finish().unwrap();
        assert!(schema.index_of("available_at").is_err());
        assert!(batches.is_empty());
    }

    fn event_batch(availability: Option<Option<i64>>, bar_key: bool) -> RecordBatch {
        let mut columns: Vec<(&str, ArrayRef)> = vec![
            ("symbol", Arc::new(StringArray::from(vec!["US:A"]))),
            (
                "event_time",
                Arc::new(TimestampMillisecondArray::from(vec![10]).with_timezone("UTC")),
            ),
            ("eps", Arc::new(Float64Array::from(vec![2.0]))),
        ];
        if let Some(time) = availability {
            columns.push((
                "available_at",
                Arc::new(TimestampMillisecondArray::from(vec![time]).with_timezone("UTC")),
            ));
        }
        if bar_key {
            columns.push((
                "ts",
                Arc::new(TimestampMillisecondArray::from(vec![10]).with_timezone("UTC")),
            ));
        }
        RecordBatch::try_from_iter(columns).unwrap()
    }

    #[test]
    fn event_validation_rejects_null_early_or_mixed_availability_and_bar_keys() {
        let desc = event_description();
        let req = ReadRequest {
            fields: vec!["eps".into()],
            ..Default::default()
        };
        let valid = event_batch(Some(Some(20)), false);
        let absent = event_batch(None, false);
        for batch in [&valid, &absent] {
            let (rows, issues) = validate_batches(&desc, &req, std::slice::from_ref(batch));
            assert_eq!(rows, 1);
            assert!(issues.is_empty());
        }
        for (batches, field, detail) in [
            (
                vec![event_batch(Some(None), false)],
                "available_at",
                "contains null",
            ),
            (
                vec![event_batch(Some(Some(9)), false)],
                "available_at",
                "at or after event_time",
            ),
            (
                vec![event_batch(Some(Some(20)), true)],
                "ts",
                "unexpected column",
            ),
            (
                vec![absent, valid],
                "available_at",
                "changed between batches",
            ),
        ] {
            let (_, issues) = validate_batches(&desc, &req, &batches);
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].column.as_deref(), Some(field));
            assert!(issues[0].to_string().contains(detail));
        }
    }
}

fn issue(rule: &str, symbol: Option<&str>, ts: Option<String>, column: Option<&str>, expected: impl Into<String>, actual: impl Into<String>) -> Issue {
    Issue {
        rule: rule.into(),
        symbol: symbol.map(str::to_string),
        ts,
        column: column.map(str::to_string),
        expected: expected.into(),
        actual: actual.into(),
    }
}

/// Checks on the description itself.
pub fn validate_description(desc: &SourceDescription) -> Vec<Issue> {
    let mut out = Vec::new();
    if !MARKETS.contains(&desc.market.as_str()) {
        out.push(issue("market", None, None, None, format!("one of {:?}", MARKETS), desc.market.clone()));
    }
    let frequencies: &[&str] = match desc.kind {
        SourceKind::Bars => &["1w", "1d", "4h", "1h", "15m", "5m", "1m"],
        SourceKind::Events => &["events", ""],
    };
    if !frequencies.contains(&desc.frequency.as_str()) {
        let expected = if desc.kind.is_bars() { "1w / 1d / 4h / 1h / 15m / 5m / 1m" } else { "events or empty" };
        out.push(issue("frequency", None, None, None, expected, desc.frequency.clone()));
    }
    if !["raw", "split", "total_return"].contains(&desc.adjustment.as_str()) {
        out.push(issue("adjustment", None, None, None, "raw / split / total_return", desc.adjustment.clone()));
    }
    if desc.kind == SourceKind::Events {
        let mut names = HashSet::new();
        for name in desc.fields.iter().chain(&desc.categorical_fields) {
            if name.is_empty() || is_reserved_field(name) || matches!(name.as_str(), "event_time" | "available_at" | "member") || name.ends_with("_count") {
                out.push(issue("event_field", None, None, Some(name), "a non-reserved event field without a _count suffix", "invalid name"));
            } else if !names.insert(name) {
                out.push(issue("event_field", None, None, Some(name), "a unique event field", "a duplicate declaration"));
            }
        }
        if desc.fields.is_empty() && desc.categorical_fields.is_empty() {
            out.push(issue("event_field", None, None, None, "at least one event field", "none declared"));
        }
        return out;
    }
    for f in REQUIRED_FIELDS {
        if !desc.fields.iter().any(|x| x == f) {
            out.push(issue("required_field", None, None, Some(f), "field declared in describe().fields", "missing"));
        }
    }
    let mut names = HashSet::new();
    for name in &desc.fields {
        if matches!(name.as_str(), "symbol" | "ts") {
            out.push(issue("categorical_field", None, None, Some(name), "a numeric field distinct from symbol and ts", "a reserved column"));
        } else if !names.insert(name) {
            out.push(issue("categorical_field", None, None, Some(name), "a unique numeric field", "a duplicate declaration"));
        }
    }
    for name in &desc.categorical_fields {
        if is_reserved_field(name) {
            out.push(issue("categorical_field", None, None, Some(name), "a non-reserved categorical field", "a reserved column"));
        } else if !names.insert(name) {
            out.push(issue("categorical_field", None, None, Some(name), "a unique categorical field disjoint from numeric fields", "a duplicate declaration"));
        }
    }
    out
}

/// Tracks per-symbol ordering across batches.
#[derive(Default)]
pub struct StreamValidator {
    last_ts: HashMap<String, i64>,
    event_availability: Option<bool>,
    pub issues: Vec<Issue>,
    pub rows: usize,
}

impl StreamValidator {
    pub fn check_batch(&mut self, desc: &SourceDescription, req: &ReadRequest, batch: &RecordBatch) {
        if self.issues.len() >= MAX_ISSUES {
            return;
        }
        if desc.kind == SourceKind::Events {
            self.check_event_batch(desc, req, batch);
            return;
        }
        let schema = batch.schema();
        let daily = desc.is_daily();
        // Columns and types
        let Some(sym_col) = batch.column_by_name("symbol") else {
            self.issues.push(issue("column", None, None, Some("symbol"), "Utf8 column", "missing"));
            return;
        };
        let Some(ts_col) = batch.column_by_name("ts") else {
            self.issues.push(issue("column", None, None, Some("ts"), "timestamp column", "missing"));
            return;
        };
        let want_ts = if daily { "Date32" } else { "Timestamp(ms, UTC)" };
        let ts_ok = match ts_col.data_type() {
            DataType::Date32 => daily,
            DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, _) => !daily,
            _ => false,
        };
        if !ts_ok {
            self.issues.push(issue("column_type", None, None, Some("ts"), want_ts, format!("{:?}", ts_col.data_type())));
            return;
        }
        for f in schema.fields().iter().skip(2) {
            let expected = if desc.categorical_fields.iter().any(|c| c == f.name()) {
                DataType::Utf8
            } else {
                DataType::Float64
            };
            if f.data_type() != &expected {
                self.issues.push(issue("column_type", None, None, Some(f.name()), format!("{:?}", expected), format!("{:?}", f.data_type())));
            }
        }
        let syms = sym_col.as_string::<i32>();
        let ts_vals: Vec<i64> = if daily {
            ts_col.as_primitive::<Date32Type>().values().iter().map(|&d| d as i64).collect()
        } else {
            ts_col.as_primitive::<TimestampMillisecondType>().values().to_vec()
        };
        let fmt_ts = |v: i64| -> String {
            if daily {
                date_from_days(v as i32).format("%Y-%m-%d").to_string()
            } else {
                chrono::DateTime::from_timestamp_millis(v).map(|d| d.to_rfc3339()).unwrap_or_default()
            }
        };
        let col = |name: &str| batch.column_by_name(name).and_then(|c| c.as_primitive_opt::<Float64Type>());
        let (open, high, low, close, volume) = (col("open"), col("high"), col("low"), col("close"), col("volume"));

        let priced = ["open", "high", "low", "close"].map(|name| (name, batch.column_by_name(name).is_some()));

        for i in 0..batch.num_rows() {
            if self.issues.len() >= MAX_ISSUES {
                return;
            }
            self.rows += 1;
            let sym = syms.value(i);
            let ts = ts_vals[i];
            match split_symbol(sym) {
                Some((m, _)) if m == desc.market => {}
                Some((m, _)) => {
                    self.issues.push(issue("symbol_market", Some(sym), Some(fmt_ts(ts)), Some("symbol"), format!("market prefix '{}:'", desc.market), format!("'{}:'", m)));
                }
                None => {
                    self.issues.push(issue("symbol_format", Some(sym), Some(fmt_ts(ts)), Some("symbol"), format!("'{}:CODE'", desc.market), format!("'{}'", sym)));
                }
            }
            if !req.wants_symbol(sym) {
                self.issues.push(issue("pushdown_symbol", Some(sym), Some(fmt_ts(ts)), None, "only requested symbols", "an unrequested symbol"));
            }
            if daily {
                let d = date_from_days(ts as i32);
                if !req.wants_date(d) {
                    self.issues.push(issue("pushdown_range", Some(sym), Some(fmt_ts(ts)), Some("ts"), format!("within {:?}..{:?}", req.start, req.end), "outside the requested range"));
                }
                if desc.market != "CRYPTO" && matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
                    self.issues.push(issue("calendar", Some(sym), Some(fmt_ts(ts)), Some("ts"), "a trading day", format!("{:?}", d.weekday())));
                }
            }
            let previous = self.last_ts.get_mut(sym).map(|last| std::mem::replace(last, ts));
            if let Some(prev) = previous {
                if ts <= prev {
                    self.issues.push(issue("order", Some(sym), Some(fmt_ts(ts)), Some("ts"), format!("strictly after {}", fmt_ts(prev)), if ts == prev { "a duplicate".into() } else { "an earlier timestamp".to_string() }));
                }
            }
            if previous.is_none() {
                self.last_ts.insert(sym.to_string(), ts);
            }

            let get = |a: Option<&arrow_array::PrimitiveArray<Float64Type>>| -> Option<f64> {
                a.and_then(|a| if a.is_null(i) { None } else { Some(a.value(i)) })
            };
            let (o, h, l, c, v) = (get(open), get(high), get(low), get(close), get(volume));
            for ((name, present), val) in priced.into_iter().zip([o, h, l, c]) {
                match val {
                    Some(x) if x.is_finite() && x > 0.0 => {}
                    Some(x) => self.issues.push(issue("price_positive", Some(sym), Some(fmt_ts(ts)), Some(name), "a finite price > 0", format!("{}", x))),
                    None if present => self.issues.push(issue("price_missing", Some(sym), Some(fmt_ts(ts)), Some(name), "a value", "null")),
                    None => {}
                }
            }
            if let (Some(o), Some(h), Some(l), Some(c)) = (o, h, l, c) {
                let eps = 1e-6 * h.abs().max(1.0);
                if h + eps < o.max(c) {
                    self.issues.push(issue("high_low", Some(sym), Some(fmt_ts(ts)), Some("high"), format!(">= max(open, close) = {}", o.max(c)), format!("{}", h)));
                }
                if l - eps > o.min(c) {
                    self.issues.push(issue("high_low", Some(sym), Some(fmt_ts(ts)), Some("low"), format!("<= min(open, close) = {}", o.min(c)), format!("{}", l)));
                }
            }
            if let Some(v) = v {
                if !(v >= 0.0) {
                    self.issues.push(issue("volume", Some(sym), Some(fmt_ts(ts)), Some("volume"), ">= 0", format!("{}", v)));
                }
            }
        }
    }

    fn check_event_batch(
        &mut self,
        desc: &SourceDescription,
        req: &ReadRequest,
        batch: &RecordBatch,
    ) {
        let columns = match EventColumns::read(desc, req, batch) {
            Ok(columns) => columns,
            Err(problem) => {
                self.issues.push(problem);
                return;
            }
        };
        let available = columns.available_at.is_some();
        if *self.event_availability.get_or_insert(available) != available {
            self.issues.push(issue(
                "column",
                None,
                None,
                Some("available_at"),
                "the same layout in every event batch",
                "availability column changed between batches",
            ));
            return;
        }
        self.rows += batch.num_rows();
        for row in 0..batch.num_rows() {
            if self.issues.len() >= MAX_ISSUES {
                return;
            }
            let symbol = columns.symbol.value(row);
            let event_time = columns.event_time.value(row);
            let visible = columns
                .available_at
                .map_or(event_time, |column| column.value(row));
            if visible < event_time {
                self.issues.push(issue(
                    "event_availability",
                    Some(symbol),
                    Some(event_time.to_string()),
                    Some("available_at"),
                    "at or after event_time",
                    visible.to_string(),
                ));
            }
            if !matches!(split_symbol(symbol), Some((market, _)) if market == desc.market) {
                self.issues.push(issue(
                    "symbol_format",
                    Some(symbol),
                    None,
                    Some("symbol"),
                    format!("{}:CODE", desc.market),
                    symbol,
                ));
            }
            if !req.wants_symbol(symbol) {
                self.issues.push(issue(
                    "pushdown_symbol",
                    Some(symbol),
                    None,
                    None,
                    "only requested symbols",
                    "an unrequested symbol",
                ));
            }
            if (req.start.is_some() || req.end.is_some())
                && chrono::DateTime::from_timestamp_millis(visible)
                    .is_none_or(|ts| !req.wants_date(ts.date_naive()))
            {
                let key = if available {
                    "available_at"
                } else {
                    "event_time"
                };
                self.issues.push(issue(
                    "pushdown_range",
                    Some(symbol),
                    Some(visible.to_string()),
                    Some(key),
                    format!("within {:?}..{:?}", req.start, req.end),
                    "outside the requested UTC date range",
                ));
            }
        }
    }
}

struct EventColumns<'a> {
    symbol: &'a StringArray,
    event_time: &'a TimestampMillisecondArray,
    available_at: Option<&'a TimestampMillisecondArray>,
}

impl<'a> EventColumns<'a> {
    fn read(
        desc: &SourceDescription,
        req: &ReadRequest,
        batch: &'a RecordBatch,
    ) -> std::result::Result<Self, Issue> {
        let fields = resolve_fields(desc, req).map_err(|error| {
            issue(
                "column",
                None,
                None,
                None,
                "a valid event projection",
                error.to_string(),
            )
        })?;
        let schema = batch.schema();
        let mut seen = HashSet::new();
        for field in schema.fields() {
            let name = field.name();
            if !seen.insert(name.as_str()) {
                return Err(issue(
                    "column",
                    None,
                    None,
                    Some(name),
                    "a unique column",
                    "duplicate",
                ));
            }
            if name == "ts"
                || (!matches!(name.as_str(), "symbol" | "event_time" | "available_at")
                    && !fields.contains(name))
            {
                return Err(issue(
                    "column",
                    None,
                    None,
                    Some(name),
                    "only event keys and projected fields",
                    "unexpected column",
                ));
            }
        }
        let symbol = event_column(batch, "symbol", &DataType::Utf8, false)?.as_string::<i32>();
        let timestamp = |name| {
            event_column(batch, name, &event_timestamp_type(), false)
                .map(|column| column.as_primitive::<TimestampMillisecondType>())
        };
        let event_time = timestamp("event_time")?;
        let available_at = seen
            .contains("available_at")
            .then(|| timestamp("available_at"))
            .transpose()?;
        for field in fields {
            let expected = if desc.categorical_fields.contains(&field) {
                DataType::Utf8
            } else {
                DataType::Float64
            };
            event_column(batch, &field, &expected, true)?;
        }
        Ok(Self {
            symbol,
            event_time,
            available_at,
        })
    }
}

fn event_column<'a>(
    batch: &'a RecordBatch,
    name: &str,
    expected: &DataType,
    nullable: bool,
) -> std::result::Result<&'a dyn Array, Issue> {
    let column = batch.column_by_name(name).ok_or_else(|| {
        issue(
            "column",
            None,
            None,
            Some(name),
            format!("{expected:?}"),
            "missing",
        )
    })?;
    if column.data_type() != expected {
        return Err(issue(
            "column_type",
            None,
            None,
            Some(name),
            format!("{expected:?}"),
            format!("{:?}", column.data_type()),
        ));
    }
    if !nullable && column.null_count() != 0 {
        return Err(issue(
            "column",
            None,
            None,
            Some(name),
            "a non-null column",
            "contains null",
        ));
    }
    Ok(column.as_ref())
}

/// Validate a list of batches for one request.
pub fn validate_batches(desc: &SourceDescription, req: &ReadRequest, batches: &[RecordBatch]) -> (usize, Vec<Issue>) {
    let mut v = StreamValidator::default();
    for b in batches {
        v.check_batch(desc, req, b);
    }
    (v.rows, v.issues)
}

/// Pick sample symbols: first, middle and last instrument, plus any explicitly requested.
pub fn sample_symbols(instruments: &[InstrumentEntry], explicit: Option<&str>) -> Vec<String> {
    if let Some(list) = explicit {
        return list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    }
    let n = instruments.len();
    let mut idx = vec![0, n / 2, n.saturating_sub(1)];
    idx.dedup();
    idx.into_iter().filter(|&i| i < n).map(|i| instruments[i].symbol.clone()).collect()
}

/// `<adapter> test`: describe, list instruments, sample reads by symbol and by date, validate, time it.
/// Returns `true` if no issues were found. Output is human- and agent-readable on stderr.
pub fn self_test<A: Adapter + ?Sized>(adapter: &A, opts: &HashMap<String, String>) -> Result<bool> {
    let mut ok = true;
    let t0 = Instant::now();
    let desc = adapter.describe()?;
    eprintln!("describe ({:.0} ms): {}", t0.elapsed().as_secs_f64() * 1e3, serde_json::to_string(&desc)?);
    for i in validate_description(&desc) {
        ok = false;
        eprintln!("  ISSUE {}", i);
    }

    let t1 = Instant::now();
    let instruments = adapter.instruments()?;
    eprintln!("instruments ({:.0} ms): {} instruments", t1.elapsed().as_secs_f64() * 1e3, instruments.len());
    if instruments.is_empty() {
        eprintln!("  ISSUE [instruments]: expected at least one instrument, got none");
        return Ok(false);
    }
    for e in instruments.iter().take(3) {
        eprintln!("  e.g. {} {}..{}", e.symbol, e.start, e.end);
    }

    // 1) Full history of a few symbols.
    let fields: Vec<String> = desc.fields.iter().chain(&desc.categorical_fields).cloned().collect();
    let mut omitted_availability = false;
    for sym in sample_symbols(&instruments, opts.get("symbols").map(String::as_str)) {
        let req = ReadRequest { symbols: Some(vec![sym.clone()]), fields: fields.clone(), ..Default::default() };
        let t = Instant::now();
        let (schema, batches) = collect_read(adapter, &desc, &req)?;
        omitted_availability |= desc.kind == SourceKind::Events && schema.index_of("available_at").is_err();
        let (rows, issues) = validate_batches(&desc, &req, &batches);
        eprintln!("read {} full history: {} rows in {:.0} ms", sym, rows, t.elapsed().as_secs_f64() * 1e3);
        if rows == 0 {
            ok = false;
            let rows = if desc.kind.is_bars() { "bars" } else { "events" };
            eprintln!("  ISSUE [empty]: expected {rows} for {sym}, got none");
        }
        for i in &issues {
            ok = false;
            eprintln!("  ISSUE {}", i);
        }
    }

    // 2) Cross-section of the last few days across all symbols (exercises by-time reads).
    if let Some(last_end) = instruments.iter().map(|e| e.end.as_str()).max() {
        if let Ok(end) = chrono::NaiveDate::parse_from_str(last_end, "%Y-%m-%d") {
            let start = end - chrono::Duration::days(7);
            let req = ReadRequest {
                symbols: None,
                start: Some(start.format("%Y-%m-%d").to_string()),
                end: Some(last_end.to_string()),
                fields,
            };
            let t = Instant::now();
            let (schema, batches) = collect_read(adapter, &desc, &req)?;
            omitted_availability |= desc.kind == SourceKind::Events && schema.index_of("available_at").is_err();
            let (rows, issues) = validate_batches(&desc, &req, &batches);
            eprintln!("read all symbols {}..{}: {} rows in {:.0} ms", start, last_end, rows, t.elapsed().as_secs_f64() * 1e3);
            for i in &issues {
                ok = false;
                eprintln!("  ISSUE {}", i);
            }
        }
    }

    if omitted_availability {
        eprintln!("  NOTE: available_at is omitted. The engine accepts this event stream only with a positive registry delay.");
    }

    for name in &desc.memberships {
        let t = Instant::now();
        match adapter.membership(name) {
            Ok(rows) => eprintln!("membership '{}': {} rows in {:.0} ms", name, rows.len(), t.elapsed().as_secs_f64() * 1e3),
            Err(e) => {
                ok = false;
                eprintln!("  ISSUE [membership] '{}': {:#}", name, e);
            }
        }
    }

    eprintln!("{}", if ok { "RESULT: PASS" } else { "RESULT: FAIL" });
    Ok(ok)
}
