//! Causal daily security boundaries. No decision depends on the next observation.
use crate::{MarketPanel, PanelBuilder};
use anyhow::{Result, ensure};
use chrono::{Datelike, Days, Months, NaiveDate as Date, Weekday};
use qb_schema::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Index {
    pub snapshot: String,
    #[serde(default)]
    pub input_digest: String,
    /// Source-clock proofs restricted to aliases actually present in this panel.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub incarnation: Option<String>,
    #[serde(default)]
    pub coverage: BTreeSet<Date>,
    #[serde(default)]
    pub conflicts: BTreeMap<String, BTreeSet<Date>>,
    #[serde(default)]
    pub observations: BTreeMap<String, Vec<Value>>,
    pub threshold: usize,
    pub items: BTreeMap<String, Segment>,
    pub gaps: Vec<Value>,
    #[serde(default)]
    pub retired: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub segment_adjusted: bool,
}
pub const SEGMENTATION_VERSION: u32 = 2;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Dispute {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_ms: Option<i64>,
    pub day: Date,
    pub price_day: Date,
    pub price: Option<f64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Segment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispute: Option<Dispute>,
    pub segment_id: String,
    pub display_symbol: String,
    pub aliases: Vec<Alias>,
    pub security_id: Option<String>,
    pub evidence_ids: Vec<String>,
    pub start: Date,
    pub end: Date,
    pub identity: Value,
    pub confidence: String,
    pub reason: String,
    #[serde(default)]
    pub adjustment_risk: bool,
    pub exit: Option<Exit>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Alias {
    pub symbol: String,
    pub start: Date,
    pub end: Date,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Exit {
    pub day: Date,
    pub stale: usize,
    pub streak: usize,
    pub confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_ms: Option<i64>,
}
impl Default for Index {
    fn default() -> Self {
        Self {
            coverage: BTreeSet::new(),
            conflicts: BTreeMap::new(),
            observations: BTreeMap::new(),
            input_digest: String::new(),
            dependencies: BTreeMap::new(),
            incarnation: None,
            threshold: 63,
            items: BTreeMap::new(),
            gaps: vec![],
            retired: BTreeMap::new(),
            segment_adjusted: false,
            snapshot: String::new(),
        }
    }
}
impl Exit {
    pub fn trigger(&self) -> i64 {
        self.known_ms.unwrap_or_else(|| us_close(self.day))
    }
    pub fn reason(&self) -> &'static str {
        if self.confirmed {
            "data_end_liquidation"
        } else {
            "segment_gap_liquidation"
        }
    }
}
impl Dispute {
    pub fn freeze_bar(&self, panel: &MarketPanel) -> usize {
        if panel.timeframe == qb_schema::Timeframe::H4
            && let Some(at) = self.known_ms
        {
            panel.bars.partition_point(|&start| start < at)
        } else {
            panel
                .bar_ends
                .partition_point(|&end| end < us_close(self.day))
        }
    }
}
impl MarketPanel {
    pub fn segment(&self, s: usize) -> Option<&Segment> {
        self.segments.items.get(&self.symbols[s])
    }
    /// `segment` for every column. Loops over dates and symbols use this to look each symbol up once.
    pub fn segments_by_column(&self) -> Vec<Option<&Segment>> {
        (0..self.symbols.len()).map(|s| self.segment(s)).collect()
    }
    pub fn display(&self, s: usize) -> &str {
        self.segment(s)
            .map_or(&self.symbols[s], |v| &v.display_symbol)
    }
    pub fn display_at(&self, t: usize, s: usize) -> &str {
        self.segment(s)
            .and_then(|seg| {
                seg.aliases
                    .iter()
                    .find(|alias| alias.start <= self.bar_date(t) && self.bar_date(t) <= alias.end)
            })
            .map_or_else(|| self.display(s), |a| a.symbol.as_str())
    }
    /// Attribution uses the date when the record became available, including
    /// non-trading dates inside the alias validity interval.
    pub fn attribute_at(&self, symbol: &str, millis: i64) -> Option<usize> {
        if self.segments.items.is_empty() {
            return self.symbol_to_idx.get(symbol).copied();
        }
        let day = chrono::DateTime::from_timestamp_millis(millis)?.date_naive();
        let mut candidates = self.segments.items.iter().filter(|(_, seg)| {
            seg.aliases
                .iter()
                .any(|a| a.symbol == symbol && a.start <= day && day <= a.end)
        });
        let (key, _) = candidates.next()?;
        candidates.next().is_none().then(|| self.symbol_to_idx[key])
    }

    pub fn check_adjustment(&self) -> Result<()> {
        self.check_adjustment_for(&[], 0..self.n_dates())
    }
    pub fn check_adjustment_for(
        &self,
        refs: &[String],
        range: std::ops::Range<usize>,
    ) -> Result<()> {
        if self.price_adjusted && !self.segments.segment_adjusted {
            for (column, seg) in &self.segments.items {
                if seg.adjustment_risk
                    && self.symbol_to_idx.get(column).is_some_and(|&s| {
                        range.clone().any(|t| {
                            self.close[self.idx(t, s)].is_finite()
                                && (self.is_member(t, s)
                                    || refs.iter().any(|r| {
                                        r == &seg.segment_id
                                            || r == self.display_at(t, s)
                                            || self
                                                .display_at(t, s)
                                                .split_once(':')
                                                .is_some_and(|(_, sym)| r == sym)
                                    }))
                        })
                    })
                {
                    anyhow::bail!(
                        "adjustment_unverifiable {} {} {}..{}",
                        seg.display_symbol,
                        seg.segment_id,
                        seg.start,
                        seg.end
                    );
                }
            }
        }
        Ok(())
    }
    pub fn fill_label(&self, t: usize, s: usize, forced: bool) -> String {
        if forced
            && self.timeframe == qb_schema::Timeframe::W1
            && let Some(exit) = self.segment(s).and_then(|seg| seg.exit.as_ref())
            && self.bars[t] <= us_close(exit.day)
            && us_close(exit.day) <= self.bar_ends[t]
        {
            return exit.day.to_string();
        }
        self.bar_label(t)
    }
    pub fn segment_fill(
        &self,
        t: usize,
        s: usize,
        fee: f64,
        forced: bool,
    ) -> Option<qb_schema::SegmentFill> {
        let seg = self.segment(s)?;
        let e = seg.exit.as_ref().filter(|_| forced);
        Some(qb_schema::SegmentFill {
            source: self.source_id.clone(),
            segment_id: seg.segment_id.clone(),
            price_date: if forced && let Some(d) = &seg.dispute {
                d.price_day.to_string()
            } else if self.timeframe == qb_schema::Timeframe::H4
                && e.is_some_and(|e| e.known_ms.is_some())
                && t > 0
            {
                (0..t)
                    .rev()
                    .find(|&i| self.close[self.idx(i, s)].is_finite())
                    .map_or_else(|| seg.end.to_string(), |i| self.bar_label(i))
            } else if e.is_some() {
                seg.end.to_string()
            } else {
                self.bar_label(t)
            },
            stale_sessions: e.map_or(0, |x| x.stale),
            missing_streak: e.map_or(0, |x| x.streak),
            fee,
        })
    }
}

// US exchange closures. Early closes still count as one session.
pub fn early_close(d: Date) -> bool {
    matches!((d.month(), d.day()), (7, 3) | (12, 24))
        || d.month() == 11 && (23..=29).contains(&d.day()) && d.weekday() == Weekday::Fri
}
pub fn us_close(d: Date) -> i64 {
    crate::sessions::Exchange::Us.close(d) - if early_close(d) { 10_800_000 } else { 0 }
}
pub fn session(d: Date) -> bool {
    use Weekday::*;
    let (m, n, w, y) = (d.month(), d.day(), d.weekday(), d.year());
    if matches!(w, Sat | Sun)
        || matches!(
            (y, m, n),
            (2001, 9, 11..=14)
                | (2004, 6, 11)
                | (2007, 1, 2)
                | (2012, 10, 29..=30)
                | (2018, 12, 5)
                | (2025, 1, 9)
        )
    {
        return false;
    }
    if (m == 1 && (n == 1 || n == 2 && w == Mon))
        || w == Mon && matches!((m, n), (1 | 2, 15..=21) | (5, 25..=31) | (9, 1..=7))
        || m == 11 && w == Thu && (22..=28).contains(&n)
    {
        return false;
    }
    for (month, day) in [(6, 19), (7, 4), (12, 25)] {
        if month == 6 && y < 2022 {
            continue;
        }
        if m == month && (n == day || n + 1 == day && w == Fri || n == day + 1 && w == Mon) {
            return false;
        }
    }
    // Gregorian computus, Good Friday.
    let a = y % 19;
    let b = y / 100;
    let c = y % 100;
    let h = (19 * a + b - b / 4 - (b - (b + 8) / 25 + 1) / 3 + 15) % 30;
    let l = (32 + 2 * (b % 4) + 2 * (c / 4) - h - c % 4) % 7;
    let k = h + l - 7 * ((a + 11 * h + 22 * l) / 451) + 114;
    Date::from_ymd_opt(y, (k / 31) as u32, (k % 31 + 1) as u32)
        .and_then(|e| e.checked_sub_days(Days::new(2)))
        != Some(d)
}
pub(crate) fn date(ms: i64) -> Date {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .date_naive()
}
fn moment(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|x| x.timestamp_millis())
}
/// A bound written either as a session date or as an instant.
#[derive(Clone, Copy)]
enum Bound {
    Day(Date),
    At(i64),
}
impl Bound {
    fn parse(value: &Value) -> Option<Self> {
        let text = value.as_str()?;
        text.parse()
            .map(Self::Day)
            .ok()
            .or_else(|| moment(text).map(Self::At))
    }
}
/// When one piece of evidence applies. Parsed once, because every session asks.
enum Life {
    Never,
    Bars { from: i64, to: i64 },
    /// A directory observation annotates only the close of its own day.
    Point { day: Date, seen: i64 },
    Span { known: Bound, from: Bound, to: Option<Bound> },
}
struct Validity {
    revoked_at: Option<i64>,
    life: Life,
}
impl Validity {
    fn new(v: &Value) -> Self {
        Self {
            revoked_at: v["revoked_at"].as_str().and_then(moment),
            life: Self::life(v).unwrap_or(Life::Never),
        }
    }
    fn life(v: &Value) -> Option<Life> {
        if v["revoked"] == true || v["status"] == "revoked" || v["event"] == "revoke" {
            return None;
        }
        if v["origin"] == "alpaca:bars" {
            return Some(Life::Bars {
                from: v["valid_from"].as_str().and_then(moment)?,
                to: v["valid_to"].as_str().and_then(moment)?,
            });
        }
        let known = v["known_at"].as_str()?;
        if !v["valid_from"].is_string() {
            // Never extrapolate a current UUID into earlier bars.
            let observed = v["observed_at"]
                .as_str()
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .filter(|_| v["valid_to"].is_null())?;
            return Some(Life::Point {
                day: observed.date_naive(),
                seen: observed.timestamp_millis().max(moment(known)?),
            });
        }
        Some(Life::Span {
            known: Bound::parse(&v["known_at"])?,
            from: Bound::parse(&v["valid_from"])?,
            to: match &v["valid_to"] {
                Value::Null => None,
                to => Some(Bound::parse(to)?),
            },
        })
    }
    /// `close` is `us_close(d)`.
    fn active(&self, d: Date, close: i64) -> bool {
        if self.revoked_at.is_some_and(|ts| ts <= close) {
            return false;
        }
        match self.life {
            Life::Never => false,
            // Incomplete downloads cannot certify absences, including historical backfills.
            Life::Bars { from, to } => {
                from <= close
                    && to
                        >= crate::sessions::Exchange::Us
                            .sessions(d)
                            .next()
                            .unwrap()
                            .start
            }
            Life::Point { day, seen } => day == d && seen <= close,
            Life::Span { known, from, to } => {
                (match known {
                    Bound::Day(day) => day < d,
                    Bound::At(ts) => ts <= close,
                }) && (match from {
                    Bound::Day(day) => day <= d,
                    Bound::At(ts) => ts <= close,
                }) && to.is_none_or(|to| match to {
                    Bound::Day(day) => day > d,
                    Bound::At(ts) => ts > close,
                })
            }
        }
    }
}
fn active(v: &Value, d: Date) -> bool {
    Validity::new(v).active(d, us_close(d))
}
fn security(v: &Value) -> Option<String> {
    if let Some(id) = v["composite_figi"].as_str().filter(|x| {
        x.len() == 12
            && x.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && x.starts_with("BBG")
    }) {
        return Some(format!("figi:{id}"));
    }
    asset(v)
}
fn asset(v: &Value) -> Option<String> {
    let id = v["alpaca_asset_id"].as_str()?;
    (id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
        && id.bytes().any(|b| b != b'0' && b != b'-'))
    .then(|| format!("alpaca:{}", id.to_ascii_lowercase()))
}
fn issuer(v: &Value) -> Option<String> {
    v["cik"]
        .as_str()
        .filter(|s| s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .map(|n| format!("{n:010}"))
}
fn identities(facts: &[&Value]) -> Result<BTreeMap<String, String>> {
    let mut ids = BTreeMap::new();
    for fact in facts {
        for id in [security(fact), asset(fact)].into_iter().flatten() {
            let namespace = id.split_once(':').unwrap().0.to_owned();
            ensure!(
                ids.insert(namespace, id.clone())
                    .is_none_or(|prev| prev == id),
                "identity_conflict"
            );
        }
    }
    Ok(ids)
}
impl Index {
    pub(crate) fn bind_dependencies(&mut self, catalog: &Self) {
        self.coverage.clone_from(&catalog.coverage);
        for alias in self.items.values().flat_map(|s| &s.aliases) {
            if let Some(digest) = catalog.dependencies.get(&alias.symbol) {
                self.dependencies
                    .insert(alias.symbol.clone(), digest.clone());
            }
        }
    }
    pub(crate) fn rekey(&mut self, domain: &str) {
        let remap = |id: &str| format!("seg_{}", sha256_hex(format!("{domain}/{id}").as_bytes()));
        self.items = std::mem::take(&mut self.items)
            .into_iter()
            .map(|(key, mut s)| {
                s.segment_id = remap(&s.segment_id);
                s.security_id = s
                    .security_id
                    .map(|id| sha256_hex(format!("{domain}/{id}").as_bytes()));
                let key = if key == s.display_symbol {
                    key
                } else {
                    format!("{}@{}", s.display_symbol, s.segment_id)
                };
                (key, s)
            })
            .collect();
        for gap in &mut self.gaps {
            for field in ["left_id", "right_id"] {
                if let Some(id) = gap[field].as_str() {
                    gap[field] = json!(remap(id));
                }
            }
        }
    }

    // Reconcile by interval overlap within a literal listing. Keep one-to-one
    // extensions stable, but never redirect a split or merge silently.
    pub(crate) fn reconcile(&mut self, previous: &Index) {
        let mut candidates = BTreeMap::<&str, Vec<&Segment>>::new();
        for old in previous.items.values() {
            candidates.entry(&old.display_symbol).or_default().push(old);
        }
        let mut links = BTreeMap::<String, Vec<String>>::new();
        let mut reverse = BTreeMap::<String, Vec<String>>::new();
        for next in self.items.values() {
            for old in candidates
                .get(next.display_symbol.as_str())
                .into_iter()
                .flatten()
            {
                if next.start <= old.end && next.end >= old.start {
                    links
                        .entry(old.segment_id.clone())
                        .or_default()
                        .push(next.segment_id.clone());
                    reverse
                        .entry(next.segment_id.clone())
                        .or_default()
                        .push(old.segment_id.clone());
                }
            }
        }
        let mut mapping = BTreeMap::new();
        for next in self.items.values_mut() {
            let raw = next.segment_id.clone();
            if let Some(old) = reverse.get(&raw) {
                next.segment_id = if old.len() == 1 && links[&old[0]].len() == 1 {
                    old[0].clone()
                } else {
                    format!(
                        "seg_{}",
                        sha256_hex(format!("{}:{raw}", self.snapshot).as_bytes())
                    )
                };
            } else if previous.items.contains_key(&next.display_symbol) {
                next.segment_id = format!(
                    "seg_{}",
                    sha256_hex(format!("{}:{raw}", self.snapshot).as_bytes())
                );
            }
            mapping.insert(raw, next.segment_id.clone());
        }
        self.items = std::mem::take(&mut self.items)
            .into_iter()
            .map(|(key, seg)| {
                let key = if key == seg.display_symbol {
                    key
                } else {
                    format!("{}@{}", seg.display_symbol, seg.segment_id)
                };
                (key, seg)
            })
            .collect();
        self.retired = previous.retired.clone();
        for old in previous.items.values() {
            let targets: Vec<_> = links
                .get(&old.segment_id)
                .into_iter()
                .flatten()
                .map(|k| mapping[k].clone())
                .collect();
            if targets.as_slice() != std::slice::from_ref(&old.segment_id) {
                self.retired.insert(old.segment_id.clone(), targets);
            }
        }
        for gap in &mut self.gaps {
            for k in ["left_id", "right_id"] {
                if let Some(id) = gap[k].as_str().and_then(|id| mapping.get(id)) {
                    gap[k] = json!(id);
                }
            }
        }
    }

    /// Only a dated, already disclosed rename may bridge different literal tickers.
    pub(crate) fn apply_renames(
        &mut self,
        source: &str,
        entries: &[qb_adapter_sdk::InstrumentEntry],
        mut panel: Option<&mut PanelBuilder>,
    ) -> Result<()> {
        let mut links = Vec::new();
        for row in entries {
            for v in &row.identity_evidence {
                if v["event"] != "rename"
                    || v.get("source").is_some_and(|s| s != source)
                    || v.get("symbol").is_some_and(|s| s != row.symbol.as_str())
                {
                    continue;
                }
                let (Some(previous), Some(start)) =
                    (v["previous_symbol"].as_str(), v["valid_from"].as_str())
                else {
                    continue;
                };
                let Ok(day) = start.parse::<Date>() else {
                    continue;
                };
                if previous != row.symbol && active(v, day) {
                    links.push((day, previous, &row.symbol));
                }
            }
        }
        links.sort_unstable();
        for (day, previous, symbol) in links {
            let Some(old_key) = self
                .items
                .iter()
                .filter(|(_, s)| s.display_symbol == previous && s.end < day)
                .max_by_key(|(_, s)| s.end)
                .map(|(k, _)| k.clone())
            else {
                continue;
            };
            let Some(new_key) = self
                .items
                .iter()
                .find(|(_, s)| &s.display_symbol == symbol && s.start == day)
                .map(|(k, _)| k.clone())
            else {
                continue;
            };
            let prior = &self.items[&old_key];
            let next = &self.items[&new_key];
            if self
                .items
                .values()
                .any(|s| s.display_symbol == previous && s.start <= day && day <= s.end)
                || prior.exit.as_ref().is_some_and(|e| e.day < day)
            {
                continue;
            }
            if ["composite_figi", "alpaca_asset_id"].iter().any(|&ns| {
                !prior.identity[ns].is_null()
                    && !next.identity[ns].is_null()
                    && prior.identity[ns] != next.identity[ns]
            }) {
                self.conflicts
                    .entry(symbol.clone())
                    .or_default()
                    .insert(day);
                continue;
            }
            let old = self.items.remove(&old_key).unwrap();
            let next = self.items.get_mut(&new_key).unwrap();
            let replaced = std::mem::replace(&mut next.segment_id, old.segment_id);
            next.start = old.start;
            next.reason = "rename".into();
            next.aliases.splice(0..0, old.aliases);
            next.evidence_ids.extend(old.evidence_ids);
            next.security_id = next.security_id.take().or(old.security_id);
            if old.confidence == "unverified" {
                next.confidence = old.confidence
            }
            self.gaps
                .retain(|g| g["left_id"] != next.segment_id || !g["right_id"].is_null());
            for gap in &mut self.gaps {
                for k in ["left_id", "right_id"] {
                    if gap[k] == replaced {
                        gap[k] = json!(next.segment_id)
                    }
                }
            }
            if let Some(b) = panel.as_deref_mut() {
                fn prepend<T>(map: &mut BTreeMap<String, Vec<T>>, old: &str, new: &str) {
                    if let Some(mut prior) = map.remove(old) {
                        prior.extend(map.remove(new).unwrap_or_default());
                        map.insert(new.to_owned(), prior);
                    }
                }
                prepend(&mut b.rows, &old_key, &new_key);
                prepend(&mut b.extra_rows, &old_key, &new_key);
                for cat in b.categorical.values_mut() {
                    prepend(&mut cat.rows, &old_key, &new_key)
                }
            }
        }
        Ok(())
    }

    pub fn scan(
        source: &str,
        symbol: &str,
        coverage: &BTreeSet<Date>,
        prices: &BTreeSet<Date>,
        evidence: &[Value],
        threshold: usize,
    ) -> Result<Self> {
        let idx = Self::catalog(source, symbol, coverage, prices, evidence, threshold)?;
        ensure!(idx.conflicts.is_empty(), "identity_conflict {symbol}");
        Ok(idx)
    }
    pub(crate) fn catalog(
        source: &str,
        symbol: &str,
        coverage: &BTreeSet<Date>,
        prices: &BTreeSet<Date>,
        evidence: &[Value],
        threshold: usize,
    ) -> Result<Self> {
        let mut index = Self {
            threshold,
            ..Default::default()
        };
        let (Some(&first), Some(&last)) =
            (prices.first(), coverage.last().or_else(|| prices.last()))
        else {
            return Ok(index);
        };
        let mut boundaries = BTreeMap::<Date, Vec<usize>>::new();
        let mut points:Vec<_>=evidence.iter().filter(|v|v["source"]==source && v["symbol"]==symbol
            && v["valid_from"].is_null() && v["valid_to"].is_null() && asset(v).is_some()
            && v["revoked"] != true && v["status"] != "revoked" && v["event"] != "revoke"
            && v["observed_at"].as_str().and_then(moment).zip(v["known_at"].as_str().and_then(moment)).is_some_and(|(a,b)|a<=b))
            .map(|v|json!({"id":v["id"],"revoked_at":v["revoked_at"],"alpaca_asset_id":v["alpaca_asset_id"],"observed_at":v["observed_at"],"known_at":v["known_at"]})).collect();
        if !points.is_empty() {
            points.sort_by_key(|v| v["observed_at"].as_str().and_then(moment));
            points.dedup();
            for pair in points.windows(2) {
                if pair[0]["alpaca_asset_id"] == pair[1]["alpaca_asset_id"] {
                    continue;
                }
                let known = pair
                    .iter()
                    .filter_map(|v| v["known_at"].as_str().and_then(moment))
                    .max()
                    .unwrap();
                if pair.iter().any(|point| {
                    point["revoked_at"]
                        .as_str()
                        .and_then(moment)
                        .is_some_and(|t| t <= known)
                        || point["id"].as_str().is_some_and(|id| {
                            evidence.iter().any(|v| {
                                v["supersedes"] == id
                                    && v.get("symbol").is_none_or(|s| s == symbol)
                                    && v.get("source").is_none_or(|s| s == source)
                                    && v["known_at"]
                                        .as_str()
                                        .and_then(moment)
                                        .is_some_and(|t| t <= known)
                            })
                        })
                }) {
                    continue;
                }
                let left = pair[0]["observed_at"].as_str().and_then(moment).unwrap();
                let right = pair[1]["observed_at"].as_str().and_then(moment).unwrap();
                let trusted = prices
                    .range(..=date(left))
                    .rev()
                    .find(|&&d| us_close(d) <= left)
                    .copied();
                // A publication separates owners even when no close falls between
                // observations. Only the retrospective chart/label mask needs bars.
                let mut uncertain = prices
                    .range(date(left)..=date(right))
                    .filter(|&&d| left < us_close(d) && us_close(d) < right);
                let start = uncertain.next();
                let end = uncertain.next_back().or(start);
                if start.is_none() && known > us_close(last) {
                    // No retrospective range and no session has seen the news yet.
                    continue;
                }
                if let Some(&day) = prices.range(date(known)..).find(|&&d| us_close(d) >= known) {
                    boundaries.entry(day).or_default().push(index.gaps.len());
                }
                index.gaps.push(json!({"symbol":symbol,"reason":"boundary_unknown","hint":"boundary_unknown",
                    "confidence":"unverified","price_day":trusted,"start":start,"end":end,"known_at":chrono::DateTime::from_timestamp_millis(known).unwrap().to_rfc3339()}));
            }
            index.observations.insert(symbol.into(), points);
        }
        let mut items: Vec<Segment> = vec![];
        let mut owner = BTreeMap::<String, String>::new();
        let mut prior_issuer = None;
        let mut cause = "coverage_unknown";
        let mut revoked = BTreeSet::new();
        let mut applied_changes = BTreeSet::new();
        let mut streak = 0;
        let mut stale = 0;
        let mut exempt = false;
        let scoped: Vec<&Value> = evidence
            .iter()
            .filter(|v| {
                v.get("symbol").is_none_or(|s| s == symbol)
                    && v.get("source").is_none_or(|s| s == source)
            })
            .collect();
        let superseding: Vec<&Value> = scoped
            .iter()
            .copied()
            .filter(|v| v["supersedes"].is_string())
            .collect();
        // A point records an observation, not an ownership interval.
        let standing: Vec<(&Value, Validity)> = scoped
            .iter()
            .copied()
            .filter(|v| !(v["valid_from"].is_null() && v["valid_to"].is_null() && asset(v).is_some()))
            .map(|v| (v, Validity::new(v)))
            .collect();
        // Evidence rarely changes between sessions, so derive from it only when it does.
        let mut applied: Option<Vec<usize>> = None;
        let mut facts: Vec<&Value> = vec![];
        let mut found = Ok(BTreeMap::new());
        let mut cited = false;
        for day in first.iter_days().take_while(|d| *d <= last) {
            let quoted = prices.contains(&day);
            if !session(day) && !quoted {
                continue;
            }
            let close = us_close(day);
            for event in superseding.iter().filter(|v| {
                v["known_at"].as_str().is_some_and(|k| {
                        moment(k).map_or_else(
                            || k.parse::<Date>().is_ok_and(|x| x < day),
                            |t| t <= close,
                        )
                    })
            }) {
                if let Some(id) = event["supersedes"].as_str() {
                    revoked.insert(id);
                }
            }
            let now: Vec<usize> = (0..standing.len())
                .filter(|&i| {
                    let (v, validity) = &standing[i];
                    validity.active(day, close)
                        && !v["id"].as_str().is_some_and(|id| revoked.contains(id))
                })
                .collect();
            if applied.as_ref() != Some(&now) {
                facts = now.iter().map(|&i| standing[i].0).collect();
                found = identities(&facts);
                cited = false;
                applied = Some(now);
            }
            let Ok(ids) = &found else {
                index
                    .conflicts
                    .entry(symbol.into())
                    .or_default()
                    .insert(day);
                streak = 0;
                exempt = true;
                continue;
            };
            let current = ids.get("figi").or_else(|| ids.get("alpaca")).cloned();
            let cik = facts.iter().find_map(|v| issuer(v));
            // A late event becomes actionable at its first active session, including
            // releases after the previous close. A standing fact acts only once.
            let mut changed = ids
                .iter()
                .any(|(ns, id)| owner.get(ns).is_some_and(|old| old != id));
            for v in &facts {
                if v["event"] == "security_change" && !v["valid_from"].is_null() {
                    changed |= applied_changes.insert(v.to_string());
                }
            }
            let continuous = ids.iter().any(|(ns, id)| {
                owner.get(ns) == Some(id)
                    && facts.iter().any(|v| {
                        !v["valid_from"].is_null()
                            && (security(v).as_ref() == Some(id) || asset(v).as_ref() == Some(id))
                    })
            });
            let halt = facts.iter().any(|v| {
                matches!(
                    v["status"].as_str(),
                    Some("halted" | "incomplete" | "out_of_scope")
                )
            });
            if let Some(seg) = items.last_mut() {
                stale += usize::from(session(day));
                if !quoted {
                    if halt || !coverage.contains(&day) || continuous {
                        cause = if facts.iter().any(|v| v["status"] == "halted") {
                            "halted"
                        } else if continuous {
                            "continuity"
                        } else {
                            "coverage_unknown"
                        };
                        streak = 0;
                        exempt = true
                    } else {
                        streak += 1
                    }
                }
                if seg.exit.is_none() && (changed || streak > threshold) {
                    seg.exit = Some(Exit {
                        day,
                        stale,
                        streak,
                        confirmed: changed,
                        known_ms: changed
                            .then(|| {
                                facts
                                    .iter()
                                    .filter(|v| {
                                        v["event"] == "security_change" || security(v).is_some()
                                    })
                                    .flat_map(|v| {
                                        ["valid_from", "known_at"]
                                            .map(|k| v[k].as_str().and_then(moment))
                                    })
                                    .flatten()
                                    .filter(|&t| date(t) == day && t < us_close(day))
                                    .max()
                            })
                            .flatten(),
                    });
                }
            }
            if !quoted {
                continue;
            }
            let cuts = boundaries.get(&day);
            let isolate = cuts.is_some() && items.last().is_some_and(|s| s.exit.is_none());
            if let (Some(indices), Some(old)) = (cuts, items.last()) {
                for &i in indices {
                    index.gaps[i]["left_id"] = json!(old.segment_id);
                }
            }
            let new = isolate || items.last().is_none_or(|s| s.exit.is_some());
            let changed = items
                .last()
                .and_then(|s| s.exit.as_ref())
                .map_or(changed, |e| e.confirmed);
            let gap_before = !isolate && !items.is_empty() && (stale > 1 || new);
            if let Some(seg) = items.last().filter(|_| gap_before) {
                let start = seg.end.succ_opt().unwrap();
                let mut months =
                    (day.year() - start.year()) * 12 + day.month() as i32 - start.month() as i32;
                if start
                    .checked_add_months(Months::new(months as u32))
                    .is_some_and(|d| d > day)
                {
                    months -= 1
                }
                index.gaps.push(json!({"symbol":symbol,"left_id":seg.segment_id,"last_session":seg.end,"next_session":day,"missing_calendar_days":(day-start).num_days(),"missing_sessions":stale.saturating_sub(1),"eligible_streak":streak,"threshold":threshold,"whole_months":months,"hint":if changed{"security_change"}else if new{"possible_reuse"}else if exempt{cause}else{"short_gap"}}));
            }
            if new {
                let reason = if isolate {
                    "boundary_unknown"
                } else if changed {
                    "security_change"
                } else if !items.is_empty() {
                    "gap_gt_threshold"
                } else if current.is_some() {
                    "continuity"
                } else {
                    "insufficient_evidence"
                };
                let anchor = items
                    .last()
                    .and_then(|s| s.exit.as_ref())
                    .map(|e| e.day)
                    .or(isolate.then_some(day));
                let id = sha256_hex(format!("{source}\0{symbol}\0{anchor:?}").as_bytes());
                let share = facts
                    .iter()
                    .filter_map(|v| v["share_class_figi"].as_str())
                    .find(|id| {
                        id.len() == 12
                            && id.starts_with("BBG")
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
                    });
                let identity = if current.is_none() && cik.is_none() && share.is_none() {
                    Value::Null
                } else {
                    json!({"composite_figi":ids.get("figi").and_then(|s|s.strip_prefix("figi:")),
                        "alpaca_asset_id":ids.get("alpaca").and_then(|s|s.strip_prefix("alpaca:")),
                        "cik":cik,"share_class_figi":share})
                };
                items.push(Segment {
                    dispute: None,
                    adjustment_risk: false,
                    segment_id: format!("seg_{id}"),
                    display_symbol: symbol.into(),
                    start: day,
                    end: day,
                    identity,
                    security_id: current
                        .as_ref()
                        .map(|id| sha256_hex(format!("{source}/{id}").as_bytes())),
                    evidence_ids: facts
                        .iter()
                        .map(|v| sha256_hex(v.to_string().as_bytes()))
                        .collect(),
                    aliases: vec![],
                    confidence: if current.is_some() {
                        "confirmed"
                    } else {
                        "unverified"
                    }
                    .into(),
                    reason: reason.into(),
                    exit: None,
                });
                owner.clear();
            }
            let seg = items.last_mut().unwrap();
            seg.end = day;
            if let Some(indices) = cuts {
                for &i in indices {
                    index.gaps[i]["right_id"] = json!(seg.segment_id);
                }
            }
            // A new segment already cites every fact it starts with.
            if !cited && !new {
                for fact in &facts {
                    let hash = sha256_hex(fact.to_string().as_bytes());
                    if !seg.evidence_ids.contains(&hash) {
                        seg.evidence_ids.push(hash);
                    }
                }
            }
            cited = true;
            if current.is_none() {
                seg.confidence = "unverified".into()
            }
            if gap_before && let Some(gap) = index.gaps.last_mut() {
                gap["right_id"] = json!(seg.segment_id);
                gap["confidence"] = json!(if changed { "confirmed" } else { "unverified" });
                gap["reason"] = json!(seg.reason);
                gap["issuer_relation"] = json!(match (&prior_issuer, &cik) {
                    (Some(a), Some(b)) if a == b => "same",
                    (Some(_), Some(_)) => "different",
                    _ => "unknown",
                });
            }
            if new || cik.is_some() {
                prior_issuer = cik;
            }
            owner.extend(ids.clone());
            streak = 0;
            stale = 0;
            exempt = false;
        }
        if stale > 0
            && let Some(seg) = items.last()
        {
            index.gaps.push(
                json!({"symbol":symbol,"left_id":seg.segment_id,"right_id":null,
                "last_session":seg.end,"next_session":null,"as_of":last,"missing_sessions":stale,
                "eligible_streak":streak,"threshold":threshold,"whole_months":null,
                "hint":"missing_data","confidence":"unverified"}),
            );
        }
        // The last announcement can arrive after the last quote. Preserve the
        // retrospective range even when there is no successor bar yet.
        for gap in &mut index.gaps {
            if gap["reason"] == "boundary_unknown"
                && gap["left_id"].is_null()
                && let Some(end) = gap["end"]
                    .as_str()
                    .or_else(|| gap["price_day"].as_str())
                    .and_then(|s| s.parse::<Date>().ok())
                && let Some(left) = items.iter().find(|s| s.start <= end && end <= s.end)
            {
                gap["left_id"] = json!(left.segment_id);
            }
        }
        // A continuous stream under the reused ticker never certifies a price for
        // the frozen owner. Its own coverage clock starts after publication.
        for gap in &index.gaps {
            if gap["reason"] != "boundary_unknown" {
                continue;
            }
            let Some(known) = gap["known_at"].as_str().and_then(moment) else {
                continue;
            };
            let Some(price_day) = gap["price_day"]
                .as_str()
                .and_then(|d| d.parse::<Date>().ok())
            else {
                continue;
            };
            let Some(old) = items.iter_mut().find(|s| gap["left_id"] == s.segment_id) else {
                continue;
            };
            if old.exit.as_ref().is_some_and(|e| e.trigger() <= known) {
                continue;
            }
            // Replace a provisional tail timeout with the disputed owner's own
            // clock, even when this window ends before its 64th eligible day.
            if old.exit.as_ref().is_some_and(|e| !e.confirmed) {
                old.exit = None;
            }
            let mut count = 0;
            let mut age = 0;
            for d in price_day
                .iter_days()
                .skip(1)
                .take_while(|d| *d <= last)
                .filter(|d| session(*d))
            {
                age += 1;
                let open = crate::sessions::Exchange::Us
                    .sessions(d)
                    .next()
                    .unwrap()
                    .start;
                if us_close(d) < known {
                    continue;
                }
                old.dispute.get_or_insert(Dispute {
                    known_ms: Some(known.max(open)),
                    day: d,
                    price_day,
                    price: None,
                });
                let facts = evidence.iter().filter(|v| {
                    v.get("symbol").is_none_or(|s| s == symbol)
                        && v.get("source").is_none_or(|s| s == source)
                        && active(v, d)
                });
                let confirmed = facts.clone().find(|v| {
                    v["event"] == "security_change"
                        && v["known_at"].as_str().and_then(moment).map_or_else(
                            || {
                                v["known_at"]
                                    .as_str()
                                    .and_then(|d| d.parse::<Date>().ok())
                                    .is_some_and(|day| day >= date(known))
                            },
                            |ts| ts >= known,
                        )
                });
                if open < known && confirmed.is_none() {
                    continue;
                }
                if coverage.contains(&d)
                    && !index
                        .conflicts
                        .get(symbol)
                        .is_some_and(|days| days.contains(&d))
                    && !facts.into_iter().any(|v| {
                        matches!(
                            v["status"].as_str(),
                            Some("halted" | "incomplete" | "out_of_scope")
                        )
                    })
                {
                    count += 1;
                } else {
                    count = 0
                }
                if confirmed.is_some() || count > threshold {
                    old.exit = Some(Exit {
                        day: d,
                        stale: age,
                        streak: count,
                        confirmed: confirmed.is_some(),
                        known_ms: confirmed
                            .and_then(|v| v["known_at"].as_str().and_then(moment))
                            .filter(|&t| date(t) == d),
                    });
                    break;
                }
            }
        }
        for (i, mut seg) in items.into_iter().rev().enumerate() {
            seg.adjustment_risk = i > 0;
            seg.aliases.push(Alias {
                symbol: symbol.into(),
                start: seg.start,
                end: seg.end,
            });
            let key = if i == 0 {
                symbol.into()
            } else {
                format!("{symbol}@{}", seg.segment_id)
            };
            index.items.insert(key, seg);
        }
        index.snapshot = sha256_hex(&serde_json::to_vec(&(&index, evidence))?);
        Ok(index)
    }
}
impl PanelBuilder {
    pub(crate) fn quarantine_publications(&mut self, index: &Index, step: i64) {
        // Native bars spanning a release have no unique attribution. Remove aligned
        // auxiliary values as well, leaving the market's coverage clock untouched.
        for seg in index.items.values() {
            let Some(at) = seg
                .dispute
                .as_ref()
                .and_then(|d| d.known_ms)
                .or_else(|| seg.exit.as_ref().and_then(|e| e.known_ms))
            else {
                continue;
            };
            let sym = &seg.display_symbol;
            let Some(rows) = self.rows.get_mut(sym) else {
                continue;
            };
            if let Some(i) = rows.iter().position(|(ms, _)| *ms < at && at < *ms + step) {
                rows.remove(i);
                if let Some(extra) = self.extra_rows.get_mut(sym) {
                    extra.remove(i);
                }
                for cat in self.categorical.values_mut() {
                    if let Some(values) = cat.rows.get_mut(sym) {
                        values.remove(i);
                    }
                }
            }
        }
    }
    pub(crate) fn partition_segments(
        &mut self,
        index: &Index,
        end_exclusive: Option<i64>,
    ) -> Result<()> {
        // A missing anchor blocks only a request reaching the disputed owner
        // after publication. The catalog and independent listings remain readable.
        for gap in &index.gaps {
            if gap["reason"] == "boundary_unknown"
                && gap["known_at"]
                    .as_str()
                    .and_then(moment)
                    .is_some_and(|at| end_exclusive.is_none_or(|end| at < end))
                && let Some(old) = index
                    .items
                    .values()
                    .find(|seg| gap["left_id"] == seg.segment_id)
            {
                ensure!(
                    !gap["price_day"].is_null()
                        && old.dispute.as_ref().is_none_or(|d| d.price.is_some()),
                    "identity_conflict missing dispute price {}",
                    old.display_symbol
                );
            }
        }
        for (symbol, rows) in &self.rows {
            ensure!(
                rows.windows(2).all(|w| w[0].0 < w[1].0),
                "identity_conflict duplicate or out-of-order bars {symbol}"
            );
        }
        // Move each raw listing interval exactly once. Prepend older aliases in
        // reverse date order, keeping every auxiliary column aligned with prices.
        fn move_range<T>(
            map: &mut BTreeMap<String, Vec<T>>,
            sym: &str,
            key: &str,
            cut: usize,
            end: usize,
        ) {
            if let Some(values) = map.get_mut(sym) {
                let mut moved: Vec<_> = values.drain(cut..end).collect();
                moved.extend(map.remove(key).unwrap_or_default());
                map.insert(key.into(), moved);
            }
        }
        for (key, seg) in &index.items {
            for alias in seg.aliases.iter().rev() {
                let sym = &alias.symbol;
                if sym == key {
                    continue;
                }
                let Some(rows) = self.rows.get(sym) else {
                    continue;
                };
                let cut = rows.partition_point(|(bar, _)| date(*bar) < alias.start);
                let end = rows.partition_point(|(bar, _)| {
                    date(*bar) <= alias.end
                        && (self.timeframe != qb_schema::Timeframe::H4
                            || (seg.exit.as_ref().is_none_or(|e| *bar < e.trigger())
                                && seg
                                    .dispute
                                    .as_ref()
                                    .and_then(|d| d.known_ms)
                                    .is_none_or(|at| *bar < at)))
                });
                if cut == end {
                    continue;
                }
                move_range(&mut self.rows, sym, key, cut, end);
                move_range(&mut self.extra_rows, sym, key, cut, end);
                for cat in self.categorical.values_mut() {
                    move_range(&mut cat.rows, sym, key, cut, end);
                }
            }
        }
        self.rows.retain(|_, rows| !rows.is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Vec<Date> {
        Date::from_ymd_opt(2024, 1, 2)
            .unwrap()
            .iter_days()
            .filter(|d| session(*d))
            .take(132)
            .collect()
    }
    #[test]
    fn exact_threshold_and_interrupted_coverage() {
        let days = sample();
        for (n, threshold, count) in [
            (63, 63, 1),
            (64, 63, 2),
            (1, 0, 2),
            (126, 126, 1),
            (127, 126, 2),
        ] {
            let coverage = days[..n + 2].iter().copied().collect();
            let prices = BTreeSet::from([days[0], days[n + 1]]);
            let index =
                Index::scan("daily", "US:META", &coverage, &prices, &[], threshold).unwrap();
            assert_eq!(index.items.len(), count);
            assert_eq!(index.gaps[0]["missing_sessions"], n);
        }
        let mut coverage: BTreeSet<_> = days[..83].iter().copied().collect();
        let prices = BTreeSet::from([days[0], days[82]]);
        coverage.remove(&days[41]);
        let idx = Index::scan("daily", "US:NLST", &coverage, &prices, &[], 63).unwrap();
        assert_eq!(idx.items.len(), 1);
        assert_eq!(idx.gaps[0]["eligible_streak"], 40);
        coverage.insert(days[41]);
        let halt = json!({"status":"halted","valid_from":days[1],"valid_to":days[82],"known_at":"2023-12-31"});
        assert_eq!(
            Index::scan("daily", "US:RSX", &coverage, &prices, &[halt], 63)
                .unwrap()
                .items
                .len(),
            1
        );
    }
    #[test]
    fn independent_namespaces_and_issuer_change() {
        let days = sample();
        let c = days[..4].iter().copied().collect();
        let a = json!({"valid_from":days[0],"valid_to":days[2],"known_at":"2023-12-01","composite_figi":"BBG000000001","cik":"121"});
        let b = json!({"valid_from":days[0],"valid_to":days[2],"known_at":"2023-12-01","alpaca_asset_id":"12345678-1234-4123-8123-123456789abc"});
        let d = json!({"valid_from":days[2],"known_at":"2023-12-01","composite_figi":"BBG000000002","cik":"567"});
        let idx = Index::scan("daily", "US:ANT", &c, &c, &[a, b, d], 63).unwrap();
        assert_eq!(idx.items.len(), 2);
        assert_eq!(idx.gaps[0]["issuer_relation"], "different");
        let early = Date::from_ymd_opt(2024, 11, 29).unwrap();
        assert_eq!(
            us_close(early),
            early
                .and_hms_opt(18, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_millis()
        );
    }
    #[test]
    fn late_evidence_conflicts_and_point_observations() {
        let days = sample();
        let coverage = days[..6].iter().copied().collect();
        let prior = json!({"composite_figi":"BBG000000001","valid_from":days[0],"valid_to":days[2],"known_at":"2023-12-31"});
        let next = json!({"composite_figi":"BBG000000002","valid_from":days[2],"known_at":format!("{}T10:30:00Z",days[4])});
        let index = Index::scan(
            "daily",
            "US:ANT",
            &coverage,
            &coverage,
            &[prior.clone(), next.clone()],
            63,
        )
        .unwrap();
        assert_eq!(index.items.len(), 2);
        let old = index.items.values().find(|i| i.start == days[0]).unwrap();
        assert_eq!(old.exit.as_ref().unwrap().day, days[4]);
        assert_eq!(old.exit.as_ref().unwrap().reason(), "data_end_liquidation");
        let mut conflict = prior.clone();
        conflict["valid_to"] = Value::Null;
        assert!(
            Index::scan(
                "daily",
                "US:ANT",
                &coverage,
                &coverage,
                &[conflict, next],
                63
            )
            .is_err()
        );
        let obs = json!({"alpaca_asset_id":"12345678-1234-4123-8123-123456789abc","known_at":"2024-01-02T21:35:00Z","observed_at":"2024-01-02T21:35:00Z","valid_from":null,"valid_to":null});
        assert!(!active(&obs, days[0]) && !active(&obs, days[1]));
        let mut point = obs;
        point["source"] = json!("daily");
        point["symbol"] = json!("US:ANT");
        let idx = Index::catalog("daily", "US:ANT", &coverage, &coverage, &[point], 63).unwrap();
        assert_eq!(idx.observations["US:ANT"].len(), 1);
        assert!(idx.items["US:ANT"].security_id.is_none());
        assert!(security(&json!({"cik":"0000000001","alpaca_asset_id":"invalid"})).is_none());
    }
    #[test]
    fn backfill_extensions_and_corrections_preserve_or_retire_keys() {
        let days = sample();
        let coverage = days[..70].iter().copied().collect();
        let base = Index::scan(
            "daily",
            "US:ANT",
            &coverage,
            &BTreeSet::from([days[1], days[69]]),
            &[],
            126,
        )
        .unwrap();
        let mut extended = Index::scan(
            "daily",
            "US:ANT",
            &coverage,
            &BTreeSet::from([days[0], days[1], days[69]]),
            &[],
            126,
        )
        .unwrap();
        extended.reconcile(&base);
        let id = &base.items["US:ANT"].segment_id;
        assert_eq!(&extended.items["US:ANT"].segment_id, id);
        let mut split = Index::scan(
            "daily",
            "US:ANT",
            &coverage,
            &BTreeSet::from([days[0], days[1], days[69]]),
            &[],
            63,
        )
        .unwrap();
        split.reconcile(&extended);
        assert_eq!(split.retired[id].len(), 2);
        assert!(split.items.values().all(|s| &s.segment_id != id));
    }

    #[test]
    fn rename_follows_security_not_issuer() {
        let days = sample();
        let coverage = days[..6].iter().copied().collect();
        let mut index = Index::scan(
            "daily",
            "US:FB",
            &coverage,
            &days[..3].iter().copied().collect(),
            &[],
            63,
        )
        .unwrap();
        let old = index.items["US:FB"].segment_id.clone();
        let entry:qb_adapter_sdk::InstrumentEntry=serde_json::from_value(json!({"symbol":"US:META","start":days[3],"end":days[5],
 "identity_evidence":[{"event":"rename","previous_symbol":"US:FB","known_at":"2023-12-31","valid_from":days[3]}]})).unwrap();
        index.items.extend(
            Index::scan(
                "daily",
                "US:META",
                &coverage,
                &days[3..6].iter().copied().collect(),
                &entry.identity_evidence,
                63,
            )
            .unwrap()
            .items,
        );
        index.apply_renames("daily", &[entry], None).unwrap();
        assert_eq!(index.items.len(), 1);
        let next = &index.items["US:META"];
        assert_eq!(next.segment_id, old);
        assert_eq!(next.aliases.len(), 2);
        assert_eq!(next.reason, "rename");
    }
    #[test]
    fn superseded_observation_and_conflicting_days_are_scoped() {
        let days = sample();
        let c = days[..5].iter().copied().collect();
        let a = json!({"id":"a","valid_from":days[0],"known_at":"2023-12-01","composite_figi":"BBG000000001"});
        let b = json!({"id":"b","valid_from":days[2],"known_at":"2023-12-01","composite_figi":"BBG000000002"});
        let revoke =
            json!({"event":"revoke","supersedes":"a","known_at":format!("{}T14:00:00Z",days[3])});
        let idx = Index::catalog("daily", "US:ANT", &c, &c, &[a, b, revoke], 63).unwrap();
        assert_eq!(idx.conflicts["US:ANT"], BTreeSet::from([days[2]]));
        assert_eq!(idx.items["US:ANT"].start, days[3]);
    }
    #[test]
    fn sparse_points_mark_unknown_without_backdating() {
        let d = sample();
        let c = d[..5].iter().copied().collect();
        let point = |i: usize, asset: &str| {
            json!({"symbol":"US:ANT","source":"daily","alpaca_asset_id":asset,
            "observed_at":format!("{}T22:00:00Z",d[i]),"known_at":format!("{}T22:00:00Z",d[i])})
        };
        let idx = Index::catalog(
            "daily",
            "US:ANT",
            &c,
            &c,
            &[
                point(0, "12345678-1234-4123-8123-123456789abc"),
                point(3, "12345678-1234-4123-8123-123456789abd"),
            ],
            63,
        )
        .unwrap();
        assert!(idx.gaps.iter().any(|g| g["reason"] == "boundary_unknown"));
        assert!(idx.items["US:ANT"].security_id.is_none());
    }
    #[test]
    fn missing_day_change_keeps_reason() {
        let d = sample();
        let c = d[..5].iter().copied().collect();
        let change = json!({"event":"security_change","valid_from":d[1],"known_at":"2023-12-31"});
        let idx = Index::scan("daily", "US:ANT", &c, &[d[0], d[4]].into(), &[change], 63).unwrap();
        assert_eq!(idx.items["US:ANT"].reason, "security_change");
        assert_eq!(idx.gaps[0]["confidence"], "confirmed");
    }
    #[test]
    fn ant_calendar_reproduces_historical_gap() {
        let a = "2006-06-08".parse::<Date>().unwrap();
        let b = "2026-11-19".parse::<Date>().unwrap();
        let coverage = a
            .iter_days()
            .take_while(|d| *d <= b)
            .filter(|d| session(*d))
            .collect();
        let idx = Index::scan(
            "daily",
            "US:ANT",
            &coverage,
            &BTreeSet::from([a, b]),
            &[],
            63,
        )
        .unwrap();
        assert_eq!(idx.gaps[0]["missing_sessions"], 5144);
        assert_eq!(idx.gaps[0]["whole_months"], 245);
        assert_eq!(idx.gaps[0]["missing_calendar_days"], 7468);
    }
}
