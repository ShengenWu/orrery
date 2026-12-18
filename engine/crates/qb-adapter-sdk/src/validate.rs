//! Standard-format validation of adapter output, shared by `<adapter> test`, `qb source test`
//! and the engine's per-batch checks.

use crate::{
    Adapter, InstrumentEntry, MARKETS, REQUIRED_FIELDS, ReadRequest, SourceDescription, SourceKind, date_from_days, is_reserved_field,
    read_collect, split_symbol,
};
use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::types::{Date32Type, Float64Type, TimestampMillisecondType};
use arrow_array::{Array, RecordBatch};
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
        desc.frequency = "1w".into();
        let issues = validate_description(&desc);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].rule, "frequency");
        assert_eq!(issues[0].expected, "1d / 4h / 1h / 5m / 1m");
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
        SourceKind::Bars => &["1d", "4h", "1h", "5m", "1m"],
        SourceKind::Events => &["events", ""],
    };
    if !frequencies.contains(&desc.frequency.as_str()) {
        let expected = if desc.kind.is_bars() { "1d / 4h / 1h / 5m / 1m" } else { "events or empty" };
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
    pub issues: Vec<Issue>,
    pub rows: usize,
}

impl StreamValidator {
    pub fn check_batch(&mut self, desc: &SourceDescription, req: &ReadRequest, batch: &RecordBatch) {
        if self.issues.len() >= MAX_ISSUES {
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
            if let Some(&prev) = self.last_ts.get(sym) {
                if ts <= prev {
                    self.issues.push(issue("order", Some(sym), Some(fmt_ts(ts)), Some("ts"), format!("strictly after {}", fmt_ts(prev)), if ts == prev { "a duplicate".into() } else { "an earlier timestamp".to_string() }));
                }
            }
            self.last_ts.insert(sym.to_string(), ts);

            let get = |a: Option<&arrow_array::PrimitiveArray<Float64Type>>| -> Option<f64> {
                a.and_then(|a| if a.is_null(i) { None } else { Some(a.value(i)) })
            };
            let (o, h, l, c, v) = (get(open), get(high), get(low), get(close), get(volume));
            for (name, val) in [("open", o), ("high", h), ("low", l), ("close", c)] {
                match val {
                    Some(x) if x.is_finite() && x > 0.0 => {}
                    Some(x) => self.issues.push(issue("price_positive", Some(sym), Some(fmt_ts(ts)), Some(name), "a finite price > 0", format!("{}", x))),
                    None if schema.field_with_name(name).is_ok() => self.issues.push(issue("price_missing", Some(sym), Some(fmt_ts(ts)), Some(name), "a value", "null")),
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
    for sym in sample_symbols(&instruments, opts.get("symbols").map(String::as_str)) {
        let req = ReadRequest { symbols: Some(vec![sym.clone()]), fields: fields.clone(), ..Default::default() };
        let t = Instant::now();
        let batches = read_collect(adapter, &desc, &req)?;
        let (rows, issues) = validate_batches(&desc, &req, &batches);
        eprintln!("read {} full history: {} rows in {:.0} ms", sym, rows, t.elapsed().as_secs_f64() * 1e3);
        if rows == 0 {
            ok = false;
            eprintln!("  ISSUE [empty]: expected bars for {}, got none", sym);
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
            let batches = read_collect(adapter, &desc, &req)?;
            let (rows, issues) = validate_batches(&desc, &req, &batches);
            eprintln!("read all symbols {}..{}: {} rows in {:.0} ms", start, last_end, rows, t.elapsed().as_secs_f64() * 1e3);
            for i in &issues {
                ok = false;
                eprintln!("  ISSUE {}", i);
            }
        }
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
