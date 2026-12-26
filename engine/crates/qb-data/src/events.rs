//! Validation and point-in-time alignment for event streams.

use crate::panel::{CategoricalColumn, MISSING_CATEGORY, MarketPanel};
use crate::registry::{FieldAgg, SourceEntry};
use crate::sessions::{Exchange, FOUR_HOURS, four_hour_bucket};
use anyhow::{Context, Result, anyhow, ensure};
use arrow_array::{Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray};
use arrow_schema::{DataType, TimeUnit};
use chrono::{DateTime, Datelike, Days, NaiveDate};
use qb_adapter_sdk::{ReadRequest, SourceDescription};
use qb_schema::Timeframe;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

pub(crate) const COUNT_SUFFIX: &str = "_count";

/// All names a description owns in a panel or in the Dataset namespace.
pub(crate) fn declared_fields(desc: &SourceDescription) -> impl Iterator<Item = String> + '_ {
    desc.fields
        .iter()
        .chain(&desc.categorical_fields)
        .flat_map(|field| {
            std::iter::once(field.clone())
                .chain((!desc.kind.is_bars()).then(|| format!("{field}{COUNT_SUFFIX}")))
        })
}

#[derive(Clone, Copy)]
pub(crate) struct Field {
    pub(crate) categorical: bool,
    pub(crate) value: bool,
    pub(crate) count: bool,
}

pub(crate) type Projection = BTreeMap<String, Field>;

pub(crate) fn column<'a>(desc: &SourceDescription, name: &'a str) -> Option<(&'a str, bool, bool)> {
    let base = name.strip_suffix(COUNT_SUFFIX).unwrap_or(name);
    let count = base != name;
    if desc.fields.iter().any(|field| field == base) {
        Some((base, false, count))
    } else if desc.categorical_fields.iter().any(|field| field == base) {
        Some((base, true, count))
    } else {
        None
    }
}

/// The dates in a read are UTC availability dates. When a stream omits
/// available_at, the same request must also cover events dated before the delay.
pub(crate) struct Window {
    first: i64,
    last: i64,
    delay: Option<i64>,
    history: Option<History>,
}

impl Window {
    pub(crate) fn new(panel: &MarketPanel, entry: &SourceEntry) -> Result<Self> {
        let first = panel.bars[0];
        let last = *panel.bar_ends.last().unwrap();
        let history = entry
            .ffill_max_age
            .as_ref()
            .map(|age| {
                let max_age = panel
                    .timeframe
                    .parse_window_bars(age, &panel.market)
                    .map_err(|error| anyhow!("invalid ffill_max_age '{age}': {error}"))?;
                History::new(first, max_age, panel.timeframe, &panel.market)
            })
            .transpose()?;
        Ok(Self {
            first,
            last,
            delay: entry.delay_ms()?,
            history,
        })
    }

    pub(crate) fn request(&self, panel: &MarketPanel, fields: &Projection) -> Result<ReadRequest> {
        let lower = self
            .history
            .as_ref()
            .map_or(self.first, |history| history.cutoff + 1);
        let start = lower
            .checked_sub(self.delay.unwrap_or_default())
            .context("event read start overflows")?;
        Ok(ReadRequest {
            symbols: Some(if panel.segments.items.is_empty() { panel.symbols.clone() } else {
                panel.segments.items.values().flat_map(|seg|seg.aliases.iter().map(|a|a.symbol.clone()))
                    .collect::<std::collections::BTreeSet<_>>().into_iter().collect()
            }),
            start: Some(utc_date(start)?.to_string()),
            end: Some(utc_date(self.last)?.to_string()),
            fields: fields.keys().cloned().collect(),
        })
    }
}

fn utc_date(millis: i64) -> Result<NaiveDate> {
    Ok(DateTime::from_timestamp_millis(millis)
        .context("event read boundary is outside the UTC date range")?
        .date_naive())
}

/// Extend the panel backwards using the exchange's scheduled bar ends.
/// Real bars within the panel always use observed ends.
struct History {
    exchange: Exchange,
    timeframe: Timeframe,
    monday: NaiveDate,
    current_week: Vec<i64>,
    bars_per_week: usize,
    max_age: usize,
    cutoff: i64,
}

impl History {
    fn new(first: i64, max_age: usize, timeframe: Timeframe, market: &str) -> Result<Self> {
        let date = utc_date(first)?;
        let monday = date
            .checked_sub_days(Days::new(date.weekday().num_days_from_monday().into()))
            .context("event history exceeds UTC date range")?;
        let exchange = Exchange::from_market(market)?;
        let mut current_week = week_ends(exchange, timeframe, monday)?;
        let bars_per_week = current_week.len();
        current_week.retain(|&end| end <= first);
        let mut history = Self {
            exchange,
            timeframe,
            monday,
            current_week,
            bars_per_week,
            max_age,
            cutoff: 0,
        };
        history.cutoff = history
            .end_before(max_age)
            .context("ffill_max_age exceeds the supported history")?;
        Ok(history)
    }

    /// Index zero is the immediately preceding close.
    fn end_before(&self, index: usize) -> Result<i64> {
        if index < self.current_week.len() {
            return Ok(self.current_week[self.current_week.len() - 1 - index]);
        }
        let index = index - self.current_week.len();
        let days = (index / self.bars_per_week + 1)
            .checked_mul(7)
            .context("event history overflows")?;
        let monday = self
            .monday
            .checked_sub_days(Days::new(days as u64))
            .context("event history exceeds UTC date range")?;
        let ends = week_ends(self.exchange, self.timeframe, monday)?;
        Ok(ends[self.bars_per_week - 1 - index % self.bars_per_week])
    }

    fn age(&self, available: i64) -> Result<Option<usize>> {
        if available <= self.cutoff {
            return Ok(None);
        }
        let (mut start, mut end) = (0, self.max_age);
        while start < end {
            let mid = start + (end - start) / 2;
            if available <= self.end_before(mid)? {
                start = mid + 1;
            } else {
                end = mid;
            }
        }
        Ok(Some(start.max(1)))
    }
}

fn week_ends(exchange: Exchange, timeframe: Timeframe, monday: NaiveDate) -> Result<Vec<i64>> {
    let days = if exchange == Exchange::Crypto { 7 } else { 5 };
    // Validate the last date before asking the exchange for a weekly close.
    monday
        .checked_add_days(Days::new(days - 1))
        .context("event history exceeds UTC date range")?;
    if timeframe == Timeframe::W1 {
        return Ok(vec![exchange.week_close(monday)]);
    }
    let dates = (0..days).map(|day| monday + Days::new(day));
    if timeframe == Timeframe::D1 {
        return Ok(dates.map(|date| exchange.close(date)).collect());
    }
    Ok(dates
        .flat_map(|date| exchange.sessions(date))
        .flat_map(|session| {
            (session.start..session.end)
                .step_by(FOUR_HOURS as usize)
                .map(move |start| four_hour_bucket(start, session.clone()).end)
        })
        .collect())
}

struct EventBatch<'a> {
    symbols: &'a StringArray,
    time: &'a TimestampMillisecondArray,
    available: Option<&'a TimestampMillisecondArray>,
    delay: Option<i64>,
}

impl<'a> EventBatch<'a> {
    fn new(batch: &'a RecordBatch, delay: Option<i64>) -> Result<Self> {
        let symbols = batch
            .column_by_name("symbol")
            .and_then(|col| col.as_any().downcast_ref::<StringArray>())
            .context("event column 'symbol' must be Utf8")?;
        ensure!(
            symbols.null_count() == 0,
            "event column 'symbol' contains null"
        );
        let stamp = |name| -> Result<&TimestampMillisecondArray> {
            let col = batch
                .column_by_name(name)
                .with_context(|| format!("missing event column '{name}'"))?;
            let expected = DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()));
            ensure!(
                col.data_type() == &expected,
                "event column '{name}' must be Timestamp(Millisecond, UTC)"
            );
            ensure!(col.null_count() == 0, "event column '{name}' contains null");
            Ok(col
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .unwrap())
        };
        let time = stamp("event_time")?;
        let available = if batch.column_by_name("available_at").is_some() {
            Some(stamp("available_at")?)
        } else {
            ensure!(
                delay.is_some(),
                "事件型数据源缺少 available_at 列，且未显式声明 delay"
            );
            None
        };
        Ok(Self {
            symbols,
            time,
            available,
            delay,
        })
    }

    fn available_at(&self, row: usize) -> Result<i64> {
        match self.available {
            Some(available) => Ok(available.value(row)),
            None => self
                .time
                .value(row)
                .checked_add(self.delay.unwrap())
                .context("event_time + delay 超出时间戳范围"),
        }
    }
}

enum Values<'a> {
    Numeric(&'a Float64Array),
    Category(&'a StringArray),
}

fn values<'a>(batch: &'a RecordBatch, name: &str, categorical: bool) -> Result<Values<'a>> {
    let array = batch
        .column_by_name(name)
        .with_context(|| format!("missing event field '{name}'"))?;
    if categorical {
        array
            .as_any()
            .downcast_ref()
            .map(Values::Category)
            .with_context(|| format!("event field '{name}' must be Utf8"))
    } else {
        array
            .as_any()
            .downcast_ref()
            .map(Values::Numeric)
            .with_context(|| format!("event field '{name}' must be Float64"))
    }
}

/// Check complete batches before filtering rows. A null available_at also
/// fails when delay is configured.
pub(crate) fn validate_batches(
    batches: &[RecordBatch],
    desc: &SourceDescription,
    req: &ReadRequest,
    delay: Option<i64>,
) -> Result<()> {
    for batch in batches {
        let keys = EventBatch::new(batch, delay)?;
        for (index, symbol) in keys.symbols.iter().flatten().enumerate() {
            keys.available_at(index)?;
            ensure!(
                req.wants_symbol(symbol),
                "event stream returned unrequested symbol '{symbol}'"
            );
        }
        for name in desc.fields.iter().chain(&desc.categorical_fields) {
            if req.fields.is_empty()
                || req.fields.contains(name)
                || batch.column_by_name(name).is_some()
            {
                values(batch, name, desc.categorical_fields.contains(name))?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Bucket {
    History(Reverse<usize>),
    Bar(usize),
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Row {
    available: i64,
    time: i64,
    batch: usize,
    index: usize,
}

type Buckets = BTreeMap<(Bucket, usize), Vec<Row>>;

pub(crate) fn align_events(
    panel: &mut MarketPanel,
    entry: &SourceEntry,
    window: &Window,
    fields: &Projection,
    batches: &[RecordBatch],
) -> Result<()> {
    let mut buckets = Buckets::new();
    for (batch_index, batch) in batches.iter().enumerate() {
        let keys = EventBatch::new(batch, window.delay)?;
        for index in 0..batch.num_rows() {
            let available = keys.available_at(index)?;
            let Some(symbol) = panel.attribute_at(keys.symbols.value(index), available) else {
                continue;
            };
            let bucket = if available < window.first {
                let Some(history) = &window.history else {
                    continue;
                };
                let Some(age) = history.age(available)? else {
                    continue;
                };
                Bucket::History(Reverse(age))
            } else if available <= window.last {
                Bucket::Bar(panel.bar_ends.partition_point(|&end| end < available))
            } else {
                continue;
            };
            buckets.entry((bucket, symbol)).or_default().push(Row {
                available,
                time: keys.time.value(index),
                batch: batch_index,
                index,
            });
        }
    }
    for rows in buckets.values_mut() {
        rows.sort_unstable();
    }

    for (name, field) in fields {
        let columns = batches
            .iter()
            .map(|batch| values(batch, name, field.categorical))
            .collect::<Result<Vec<_>>>()?;
        let max_age = window.history.as_ref().map(|history| history.max_age);
        if field.categorical {
            align_categories(panel, name, *field, &columns, &buckets, max_age)?;
        } else {
            let agg = entry
                .field_aggregations
                .get(name)
                .copied()
                .unwrap_or(FieldAgg::Last);
            align_numeric(panel, name, *field, &columns, &buckets, max_age, agg);
        }
    }
    Ok(())
}

fn align_numeric(
    panel: &mut MarketPanel,
    name: &str,
    field: Field,
    columns: &[Values<'_>],
    buckets: &Buckets,
    max_age: Option<usize>,
    agg: FieldAgg,
) {
    let cells = panel.n_dates() * panel.n_symbols();
    let mut numeric = vec![f64::NAN; cells];
    let mut counts = vec![0.0; cells];
    let mut history = vec![None; panel.n_symbols()];
    for (&(bucket, symbol), rows) in buckets {
        let mut values = rows.iter().filter_map(|row| {
            let Values::Numeric(array) = columns[row.batch] else {
                unreachable!()
            };
            (!array.is_null(row.index))
                .then(|| array.value(row.index))
                .filter(|value| value.is_finite())
        });
        let Some(first) = values.next() else { continue };
        let (mut count, mut value) = (1, first);
        for next in values {
            count += 1;
            value = match agg {
                FieldAgg::First => value,
                FieldAgg::Last => next,
                FieldAgg::Sum | FieldAgg::Mean => value + next,
                FieldAgg::Max => value.max(next),
                FieldAgg::Min => value.min(next),
            };
        }
        if agg == FieldAgg::Mean {
            value /= count as f64;
        }
        match bucket {
            Bucket::Bar(bar) => {
                numeric[panel.idx(bar, symbol)] = value;
                counts[panel.idx(bar, symbol)] = count as f64;
            }
            Bucket::History(Reverse(age)) if !value.is_nan() => {
                history[symbol] = Some((age, value))
            }
            Bucket::History(_) => {}
        }
    }
    if let Some(max_age) = max_age {
        fill(
            &mut numeric,
            panel.n_symbols(),
            history,
            max_age,
            f64::is_nan,
        );
    }
    if field.value {
        panel.extra.insert(name.into(), numeric);
    }
    panel.extra.insert(format!("{name}{COUNT_SUFFIX}"), counts);
}

fn align_categories(
    panel: &mut MarketPanel,
    name: &str,
    field: Field,
    columns: &[Values<'_>],
    buckets: &Buckets,
    max_age: Option<usize>,
) -> Result<()> {
    let cells = panel.n_dates() * panel.n_symbols();
    let mut codes = vec![MISSING_CATEGORY; cells];
    let mut counts = field.count.then(|| vec![0.0; cells]);
    let mut history = vec![None; panel.n_symbols()];
    let mut dict = Vec::new();
    let mut index = HashMap::new();
    for (&(bucket, symbol), rows) in buckets {
        let mut count = 0;
        let value = rows
            .iter()
            .filter_map(|row| {
                let Values::Category(array) = columns[row.batch] else {
                    unreachable!()
                };
                (!array.is_null(row.index)).then(|| array.value(row.index))
            })
            .inspect(|_| count += 1)
            .last();
        let Some(value) = value else { continue };
        let code = match index.entry(value) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                ensure!(
                    dict.len() < MISSING_CATEGORY as usize,
                    "event categorical dictionary exhausted its u32 codes"
                );
                dict.push(value.to_owned());
                *entry.insert((dict.len() - 1) as u32)
            }
        };
        match bucket {
            Bucket::Bar(bar) => {
                let cell = panel.idx(bar, symbol);
                codes[cell] = code;
                if let Some(counts) = &mut counts {
                    counts[cell] = count as f64;
                }
            }
            Bucket::History(Reverse(age)) => history[symbol] = Some((age, code)),
        }
    }
    if let Some(max_age) = max_age {
        fill(&mut codes, panel.n_symbols(), history, max_age, |code| {
            code == MISSING_CATEGORY
        });
    }
    if field.value {
        panel
            .categorical
            .insert(name.into(), CategoricalColumn { dict, codes });
    }
    if let Some(counts) = counts {
        panel.extra.insert(format!("{name}{COUNT_SUFFIX}"), counts);
    }
    Ok(())
}

fn fill<T: Copy>(
    values: &mut [T],
    n_symbols: usize,
    mut previous: Vec<Option<(usize, T)>>,
    max_age: usize,
    missing: impl Fn(T) -> bool,
) {
    for row in values.chunks_exact_mut(n_symbols) {
        for (value, prior) in row.iter_mut().zip(&mut previous) {
            if !missing(*value) {
                *prior = Some((1, *value));
            } else if let Some((age, observed)) = *prior {
                if age <= max_age {
                    *value = observed;
                    *prior = age.checked_add(1).map(|age| (age, observed));
                } else {
                    *prior = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::ArrayRef;
    use std::sync::Arc;

    fn time(value: &str) -> i64 {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .timestamp_millis()
    }

    fn panel() -> MarketPanel {
        MarketPanel::from_prices(
            ["2024-01-08", "2024-01-09", "2024-01-10", "2024-01-11"]
                .map(str::to_owned)
                .to_vec(),
            vec!["US:A".into()],
            vec![1.0; 4],
            vec![1.0; 4],
            vec![0.0; 4],
            vec![true; 4],
        )
    }

    fn entry() -> SourceEntry {
        serde_json::from_value(serde_json::json!({
            "kind": "events", "name": "test", "market": "US", "currency": "USD", "timezone": "UTC",
            "adjustment": "raw", "path": "/fixture", "adapter": "/fixture/adapter"
        }))
        .unwrap()
    }

    type EventRow<'a> = (i64, Option<i64>, Option<f64>, Option<&'a str>);

    fn batch(rows: &[EventRow<'_>], explicit: bool) -> RecordBatch {
        let times = TimestampMillisecondArray::from_iter_values(rows.iter().map(|row| row.0))
            .with_timezone("UTC");
        let values = Float64Array::from_iter(rows.iter().map(|row| row.2));
        let category = StringArray::from_iter(rows.iter().map(|row| row.3));
        let mut columns: Vec<(&str, ArrayRef)> = vec![
            (
                "symbol",
                Arc::new(StringArray::from(vec!["US:A"; rows.len()])),
            ),
            ("event_time", Arc::new(times)),
            ("surprise", Arc::new(values)),
            ("rating", Arc::new(category)),
        ];
        if explicit {
            let available = TimestampMillisecondArray::from_iter(rows.iter().map(|row| row.1))
                .with_timezone("UTC");
            columns.push(("available_at", Arc::new(available)));
        }
        RecordBatch::try_from_iter(columns).unwrap()
    }

    fn projection(count_category: bool) -> Projection {
        BTreeMap::from([
            (
                "surprise".into(),
                Field {
                    categorical: false,
                    value: true,
                    count: true,
                },
            ),
            (
                "rating".into(),
                Field {
                    categorical: true,
                    value: true,
                    count: count_category,
                },
            ),
        ])
    }

    fn apply(panel: &mut MarketPanel, entry: &SourceEntry, batches: &[RecordBatch]) -> Result<()> {
        let window = Window::new(panel, entry)?;
        align_events(panel, entry, &window, &projection(true), batches)
    }

    #[test]
    fn revisions_are_visible_only_at_availability_and_later_events_are_discarded() {
        let mut panel = panel();
        let ends = &panel.bar_ends;
        let original = panel.bars[0] - 7 * 86_400_000;
        let batches = [
            batch(
                &[(original, Some(ends[3]), Some(7.0), Some("revised"))],
                true,
            ),
            batch(
                &[
                    (original, Some(ends[1]), Some(2.0), Some("initial")),
                    (original, Some(ends[3] + 1), Some(15.0), Some("future")),
                ],
                true,
            ),
        ];
        apply(&mut panel, &entry(), &batches).unwrap();
        let actual = &panel.extra["surprise"];
        assert_eq!([actual[1], actual[3]], [2.0, 7.0]);
        assert!(actual[0].is_nan() && actual[2].is_nan());
        assert_eq!(panel.extra["surprise_count"], [0.0, 1.0, 0.0, 1.0]);
        assert_eq!(panel.extra["rating_count"], [0.0, 1.0, 0.0, 1.0]);
        assert_eq!(panel.categorical["rating"].get(1), Some("initial"));
        assert_eq!(panel.categorical["rating"].get(3), Some("revised"));
    }

    #[test]
    fn buckets_are_left_open_right_closed_and_ordered_across_batches() {
        let template = panel();
        let ends = &template.bar_ends;
        let batches = [
            batch(
                &[
                    (3, Some(ends[1]), Some(3.0), Some("earlier row")),
                    (2, Some(ends[1]), Some(5.0), None),
                    (9, Some(ends[0]), Some(90.0), Some("previous")),
                    (1, Some(ends[1]), Some(f64::INFINITY), None),
                ],
                true,
            ),
            batch(
                &[
                    (
                        4,
                        Some(ends[1] - 1),
                        Some(4.0),
                        Some("earlier availability"),
                    ),
                    (3, Some(ends[1]), Some(8.0), Some("later row")),
                    (1, Some(ends[1]), None, None),
                ],
                true,
            ),
        ];
        for (agg, expected) in [
            (FieldAgg::First, 4.0),
            (FieldAgg::Last, 8.0),
            (FieldAgg::Sum, 20.0),
            (FieldAgg::Mean, 5.0),
            (FieldAgg::Max, 8.0),
            (FieldAgg::Min, 3.0),
        ] {
            let mut panel = template.clone();
            let mut entry = entry();
            entry.field_aggregations.insert("surprise".into(), agg);
            apply(&mut panel, &entry, &batches).unwrap();
            assert_eq!(panel.extra["surprise"][0..2], [90.0, expected], "{agg:?}");
            assert!(panel.extra["surprise"][2].is_nan());
            assert_eq!(panel.extra["surprise_count"], [1.0, 4.0, 0.0, 0.0]);
            assert_eq!(panel.extra["rating_count"], [1.0, 3.0, 0.0, 0.0]);
            assert_eq!(panel.categorical["rating"].get(1), Some("later row"));
        }
    }

    #[test]
    fn age_is_measured_from_the_last_observation_and_counts_stay_sparse() {
        let mut panel = panel();
        let mut entry = entry();
        entry.ffill_max_age = Some("2d".into());
        let first = panel.bars[0];
        let batches = [
            batch(&[(first, Some(first), Some(6.0), Some("initial"))], true),
            batch(&[(first, Some(panel.bar_ends[1]), None, None)], true),
        ];
        apply(&mut panel, &entry, &batches).unwrap();
        assert_eq!(panel.extra["surprise"][..3], [6.0; 3]);
        assert!(panel.extra["surprise"][3].is_nan());
        assert_eq!(panel.extra["surprise_count"], [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(panel.extra["rating_count"], [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(panel.categorical["rating"].get(2), Some("initial"));
        assert_eq!(panel.categorical["rating"].get(3), None);
    }

    #[test]
    fn prefetch_seeds_limits_across_weekends_without_incrementing_first_count() {
        let previous_thursday_close = time("2024-01-04T21:00:00Z");
        let batches = [batch(
            &[
                (
                    0,
                    Some(previous_thursday_close),
                    Some(12.0),
                    Some("Thursday"),
                ),
                (
                    0,
                    Some(previous_thursday_close - 1),
                    Some(8.0),
                    Some("Thursday morning"),
                ),
                (
                    0,
                    Some(time("2024-01-03T21:00:00Z")),
                    Some(99.0),
                    Some("too old"),
                ),
            ],
            true,
        )];
        let mut panel = panel();
        let mut entry = entry();
        apply(&mut panel, &entry, &batches).unwrap();
        assert!(panel.extra["surprise"][0].is_nan());

        entry.ffill_max_age = Some("2d".into());
        entry.delay = Some("1d".into());
        let window = Window::new(&panel, &entry).unwrap();
        let req = window.request(&panel, &projection(true)).unwrap();
        assert_eq!(req.start.as_deref(), Some("2024-01-02"));
        assert_eq!(req.end.as_deref(), Some("2024-01-11"));
        apply(&mut panel, &entry, &batches).unwrap();
        assert_eq!(panel.extra["surprise"][0], 12.0);
        assert!(panel.extra["surprise"][1].is_nan());
        assert_eq!(panel.extra["surprise_count"], [0.0; 4]);
        assert_eq!(panel.extra["rating_count"], [0.0; 4]);
        assert_eq!(panel.categorical["rating"].get(0), Some("Thursday"));
    }

    #[test]
    fn missing_available_at_requires_delay_and_explicit_null_always_fails() {
        let mut panel = panel();
        let mut entry = entry();
        let event = panel.bar_ends[0];
        let implicit = batch(&[(event, None, Some(2.0), None)], false);
        let explicit = batch(&[(event, None, Some(2.0), None)], true);
        let error = apply(&mut panel, &entry, std::slice::from_ref(&implicit)).unwrap_err();
        assert!(error.to_string().contains("available_at"));
        entry.delay = Some("1d".into());
        let error = apply(&mut panel, &entry, &[explicit]).unwrap_err();
        assert!(error.to_string().contains("available_at") && error.to_string().contains("null"));
        apply(&mut panel, &entry, &[implicit]).unwrap();
        assert!(panel.extra["surprise"][0].is_nan());
        assert_eq!(panel.extra["surprise"][1], 2.0);
        let overflow = batch(&[(i64::MAX, None, Some(2.0), None)], false);
        assert!(
            apply(&mut panel, &entry, &[overflow])
                .unwrap_err()
                .to_string()
                .contains("超出")
        );
    }

    #[test]
    fn invalid_key_types_and_nulls_fail_even_outside_the_window() {
        let mut panel = panel();
        let future = panel.bar_ends[3] + 1;
        let original = batch(&[(future, Some(future), Some(2.0), None)], true);
        for (name, replacement) in [
            (
                "symbol",
                Arc::new(StringArray::from(vec![None::<&str>])) as ArrayRef,
            ),
            (
                "event_time",
                Arc::new(TimestampMillisecondArray::from(vec![Some(future)])) as ArrayRef,
            ),
            (
                "available_at",
                Arc::new(
                    TimestampMillisecondArray::from(vec![Some(future)]).with_timezone("+00:00"),
                ) as ArrayRef,
            ),
        ] {
            let schema = original.schema();
            let malformed =
                RecordBatch::try_from_iter(schema.fields().iter().zip(original.columns()).map(
                    |(field, array)| {
                        let array = if field.name() == name {
                            &replacement
                        } else {
                            array
                        };
                        (field.name().as_str(), array.clone())
                    },
                ))
                .unwrap();
            assert!(
                apply(&mut panel, &entry(), &[malformed])
                    .unwrap_err()
                    .to_string()
                    .contains(name)
            );
        }
    }
}
