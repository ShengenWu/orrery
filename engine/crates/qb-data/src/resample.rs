//! Resample sparse source rows before aligning them into a market panel.

use crate::panel::{MISSING_CATEGORY, PanelBuilder, Row};
use crate::registry::FieldAgg;
use crate::sessions::{Exchange, FOUR_HOURS, MINUTE, four_hour_bucket, midnight};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Days, NaiveDate};
use qb_schema::Timeframe;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

#[derive(Clone, Copy)]
pub(crate) enum NativeFrequency {
    Intraday(i64),
    H4,
    D1,
    W1,
}

impl NativeFrequency {
    pub(crate) fn parse(frequency: &str) -> Result<Self> {
        Ok(match frequency {
            "1m" => Self::Intraday(MINUTE),
            "5m" => Self::Intraday(5 * MINUTE),
            "15m" => Self::Intraday(15 * MINUTE),
            "1h" => Self::Intraday(60 * MINUTE),
            "4h" => Self::H4,
            "1d" => Self::D1,
            "1w" => Self::W1,
            _ => bail!("unsupported source frequency '{frequency}'"),
        })
    }

    pub(crate) fn timeframe(self) -> Option<Timeframe> {
        match self {
            Self::Intraday(_) => None,
            Self::H4 => Some(Timeframe::H4),
            Self::D1 => Some(Timeframe::D1),
            Self::W1 => Some(Timeframe::W1),
        }
    }
}

fn week_start(date: NaiveDate) -> NaiveDate {
    date.checked_sub_days(Days::new(date.weekday().num_days_from_monday().into()))
        .unwrap()
}

fn date_at(bar: i64) -> Result<NaiveDate> {
    Ok(DateTime::from_timestamp_millis(bar)
        .context("bar timestamp out of range")?
        .date_naive())
}

pub(crate) fn input_window_start(start: i64, target: Timeframe) -> Result<i64> {
    let date = date_at(start)?;
    Ok(midnight(if target == Timeframe::W1 {
        week_start(date)
    } else {
        date
    }))
}

pub(crate) struct BarCoverage {
    pub(crate) start: i64,
    pub(crate) end: i64,
    pub(crate) member_date: NaiveDate,
}

struct Bucket {
    coverage: BarCoverage,
    nominal_end: i64,
    observed_end: i64,
}

impl Bucket {
    fn merge(&mut self, other: &Self) {
        self.coverage.start = self.coverage.start.min(other.coverage.start);
        self.coverage.member_date = self.coverage.member_date.max(other.coverage.member_date);
        self.observed_end = self.observed_end.max(other.observed_end);
    }
}

struct TradingDay {
    date: NaiveDate,
    sessions: Vec<Range<i64>>,
    close: i64,
    week_start: i64,
    week_close: i64,
}

impl TradingDay {
    fn new(exchange: Exchange, bar: i64, native: NativeFrequency) -> Result<Self> {
        let date = date_at(bar)?;
        if !matches!(native, NativeFrequency::D1) {
            exchange.check_intraday(date)?;
        }
        let sessions: Vec<_> = exchange.sessions(date).collect();
        let monday = week_start(date);
        Ok(Self {
            date,
            close: sessions.last().unwrap().end,
            sessions,
            week_start: midnight(monday),
            week_close: exchange.week_close(monday),
        })
    }

    fn bucket(
        &self,
        bar: i64,
        native: NativeFrequency,
        target: Timeframe,
    ) -> Result<Option<(i64, Bucket)>> {
        let (actual_end, session) = match native {
            NativeFrequency::D1 => (self.close, None),
            NativeFrequency::W1 => unreachable!("native weekly bars do not resample"),
            native => {
                let Some(session) = self.sessions.iter().find(|session| session.contains(&bar))
                else {
                    return Ok(None);
                };
                let duration = match native {
                    NativeFrequency::Intraday(duration) => duration,
                    _ => FOUR_HOURS,
                };
                ((bar + duration).min(session.end), Some(session))
            }
        };
        let (key, start, nominal_end) = match target {
            Timeframe::H4 => {
                let Some(session) = session else {
                    return Ok(None);
                };
                let interval = four_hour_bucket(bar, session.clone());
                // A crossing source bar contains prices from after the target cutoff.
                if actual_end > interval.end {
                    let frequency = match native {
                        NativeFrequency::Intraday(ms) if ms == 60 * MINUTE => "1h".into(),
                        NativeFrequency::Intraday(ms) => format!("{}m", ms / MINUTE),
                        NativeFrequency::H4 => "4h".into(),
                        NativeFrequency::D1 | NativeFrequency::W1 => unreachable!("date bars cannot enter a 4h bucket"),
                    };
                    bail!(
                        "数据源 {frequency} bar 未与交易时段 4h 分桶边界对齐（美股需从 09:30 起算），请改用 5m/1m 数据源，或改用 1d/1w 目标周期"
                    );
                }
                (interval.start, interval.start, interval.end)
            }
            Timeframe::D1 => (midnight(self.date), midnight(self.date), self.close),
            Timeframe::W1 => (self.week_start, midnight(self.date), self.week_close),
        };
        Ok(Some((
            key,
            Bucket {
                coverage: BarCoverage {
                    start,
                    end: nominal_end,
                    member_date: self.date,
                },
                nominal_end,
                observed_end: actual_end,
            },
        )))
    }
}

pub(crate) struct IncompleteBar {
    pub(crate) index: usize,
    pub(crate) observed_end: i64,
    pub(crate) nominal_end: i64,
}

pub(crate) fn discard_incomplete_bar(observed_end: i64, nominal_end: i64, has_later_bar: bool) -> bool {
    observed_end < nominal_end && !has_later_bar
}

pub(crate) fn resample(
    builder: &mut PanelBuilder,
    market: &str,
    native: NativeFrequency,
    target: Timeframe,
    start: Option<i64>,
    field_aggregations: &BTreeMap<String, FieldAgg>,
    incomplete: &mut Vec<IncompleteBar>,
) -> Result<usize> {
    let exchange = Exchange::from_market(market)?;
    let mut timeline = BTreeMap::<i64, Bucket>::new();
    let mut days = HashMap::new();
    let mut warnings = 0;

    // A certified session supplies the clock, never prices. A selected security
    // can be absent for the entire bucket, including the liquidation session.
    for &bar in &builder.coverage_bars {
        let mut day=TradingDay::new(exchange,bar,native)?;
        if exchange==Exchange::Us {
            day.close=crate::segments::us_close(day.date);
            day.sessions.last_mut().unwrap().end=day.close;
        }
        if let Some((key,mut bucket))=day.bucket(bar,native,target)?{
            bucket.observed_end=if target==Timeframe::H4 {bucket.nominal_end}else{day.close};
            timeline.entry(key).and_modify(|current|current.merge(&bucket)).or_insert(bucket);
        }
        days.insert(bar.div_euclid(1440*MINUTE),day);
    }
    for (symbol, rows) in &mut builder.rows {
        let mut grouped = Vec::new();
        for (index, &(bar, ref row)) in rows.iter().enumerate() {
            let day = match days.entry(bar.div_euclid(1440 * MINUTE)) {
                std::collections::hash_map::Entry::Occupied(day) => day.into_mut(),
                std::collections::hash_map::Entry::Vacant(day) => {
                    day.insert(TradingDay::new(exchange, bar, native)?)
                }
            };
            let Some((key, bucket)) = day.bucket(bar, native, target)? else {
                warnings += 1;
                continue;
            };
            if [row.open, row.high, row.low, row.close]
                .into_iter()
                .any(f64::is_finite)
            {
                timeline
                    .entry(key)
                    .and_modify(|current| current.merge(&bucket))
                    .or_insert(bucket);
                grouped.push((key, bar, index, row));
            }
        }
        // Sorting the sparse rows preserves the source row indices of extra fields.
        grouped.sort_unstable_by_key(|&(key, bar, index, _)| (key, bar, index));
        let mut buckets = Vec::new();
        let extras = builder.extra_rows.entry(symbol.clone()).or_default();
        let mut aggregated_extras = Vec::new();
        let mut categories: Vec<_> = builder
            .categorical
            .values_mut()
            .map(|column| (column.rows.entry(symbol.clone()).or_default(), Vec::new()))
            .collect();
        for group in grouped.chunk_by(|left, right| left.0 == right.0) {
            let values = |field: fn(&Row) -> f64, agg| {
                aggregate(group.iter().map(|entry| field(entry.3)), agg)
            };
            let (weighted, weight) = group
                .iter()
                .map(|entry| (entry.3.vwap, entry.3.volume))
                .filter(|(vwap, volume)| vwap.is_finite() && volume.is_finite() && *volume > 0.0)
                .fold((0.0, 0.0), |(total, weight), (vwap, volume)| {
                    (total + vwap * volume, weight + volume)
                });
            let dividend = group
                .iter()
                .map(|entry| entry.3.dividend)
                .filter(|v| v.is_finite())
                .fold(0.0, |sum, value| sum + value);
            buckets.push((
                group[0].0,
                Row {
                    open: values(|row| row.open, FieldAgg::First),
                    high: values(|row| row.high, FieldAgg::Max),
                    low: values(|row| row.low, FieldAgg::Min),
                    close: values(|row| row.close, FieldAgg::Last),
                    volume: values(|row| row.volume, FieldAgg::Sum),
                    vwap: if weight > 0.0 {
                        weighted / weight
                    } else {
                        values(|row| row.vwap, FieldAgg::Last)
                    },
                    dividend,
                },
            ));
            if !builder.extra_names.is_empty() {
                aggregated_extras.push(
                    builder
                        .extra_names
                        .iter()
                        .enumerate()
                        .map(|(col, name)| {
                            let values = group
                                .iter()
                                .filter_map(|entry| extras.get(entry.2)?.get(col).copied());
                            match name.as_str() {
                                "split_ratio" => values.filter(|v| v.is_finite()).product(),
                                "amount" => aggregate(values, FieldAgg::Sum),
                                _ => aggregate(
                                    values,
                                    field_aggregations
                                        .get(name)
                                        .copied()
                                        .unwrap_or(if name == "funding_rate" { FieldAgg::Sum } else { FieldAgg::Last }),
                                ),
                            }
                        })
                        .collect(),
                );
            }
            for (codes, output) in &mut categories {
                let code = group
                    .iter()
                    .rev()
                    .filter_map(|entry| codes.get(entry.2).copied())
                    .find(|&code| code != MISSING_CATEGORY);
                output.push(code.unwrap_or(MISSING_CATEGORY));
            }
        }
        *rows = buckets;
        *extras = aggregated_extras;
        for (codes, output) in categories {
            *codes = output;
        }
    }

    // A later trading date closes the prior day even when the feed ended early.
    // For four-hour buckets followed by another bucket on the same day, keep the clock boundary.
    let mut next_date = if timeline
        .last_key_value()
        .is_some_and(|(_, bucket)| discard_incomplete_bar(bucket.observed_end, bucket.nominal_end, false))
    {
        timeline
            .pop_last()
            .map(|(_, bucket)| bucket.coverage.member_date)
    } else {
        None
    };
    for bucket in timeline.values_mut().rev() {
        let date = bucket.coverage.member_date;
        if target == Timeframe::W1 || next_date.is_some_and(|next| date < next) {
            bucket.coverage.end = bucket.observed_end.min(bucket.nominal_end);
        }
        next_date = Some(date);
    }
    timeline.retain(|_, bucket| start.is_none_or(|start| bucket.coverage.start >= start));
    // The timeline aggregates bounds across symbols. Keep only entries whose
    // terminal status would differ if a caller removed all later buckets.
    incomplete.extend(timeline.values().enumerate().filter_map(|(index, bucket)| {
        discard_incomplete_bar(bucket.observed_end, bucket.nominal_end, false).then_some(IncompleteBar {
            index,
            observed_end: bucket.observed_end,
            nominal_end: bucket.nominal_end,
        })
    }));
    builder.timeframe = target;
    builder.resampled = Some(
        timeline
            .into_iter()
            .map(|(key, bucket)| (key, bucket.coverage))
            .collect(),
    );
    Ok(warnings)
}

fn aggregate(values: impl DoubleEndedIterator<Item = f64>, agg: FieldAgg) -> f64 {
    let mut finite = values.filter(|v| v.is_finite());
    let value = match agg {
        FieldAgg::Last => finite.next_back(),
        FieldAgg::First => finite.next(),
        FieldAgg::Max => finite.reduce(f64::max),
        FieldAgg::Min => finite.reduce(f64::min),
        FieldAgg::Sum => finite.reduce(|sum, x| sum + x),
        FieldAgg::Mean => finite.next().map(|first| {
            let (sum, count) = finite.fold((first, 1), |(sum, count), x| (sum + x, count + 1));
            sum / f64::from(count)
        }),
    };
    value.unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MarketPanel, Registry};
    use arrow_array::{
        ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
    };
    use arrow_schema::{DataType, Field, Schema};
    use std::sync::Arc;

    const NAN: f64 = f64::NAN;
    const CORE: [&str; 7] = ["open", "high", "low", "close", "volume", "vwap", "dividend"];
    const EXTRAS: [&str; 13] = [
        "amount",
        "split_ratio",
        "last",
        "first",
        "sum",
        "mean",
        "max",
        "min",
        "default",
        "ret",
        "open_to_next_open_ret",
        "adv20",
        "funding_rate",
    ];

    #[derive(Clone, Copy)]
    struct Sample {
        bar: i64,
        symbol: &'static str,
        core: [f64; CORE.len()],
        extras: [f64; EXTRAS.len()],
        category: Option<&'static str>,
    }

    fn sample(time: &str, symbol: &'static str) -> Sample {
        Sample {
            bar: crate::panel::bar_window_bound(time, false).unwrap(),
            symbol,
            core: [10.0, 10.0, 10.0, 10.0, 1.0, NAN, NAN],
            extras: [NAN; EXTRAS.len()],
            category: None,
        }
    }

    fn build(
        market: &str,
        native: NativeFrequency,
        target: Timeframe,
        rows: &[Sample],
        aggs: &BTreeMap<String, FieldAgg>,
        member: impl Fn(&str, &str) -> bool,
    ) -> Result<MarketPanel> {
        let ts: ArrayRef = match native {
            NativeFrequency::D1 => Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|r| (r.bar / (1440 * MINUTE)) as i32),
            )),
            _ => Arc::new(
                TimestampMillisecondArray::from_iter_values(rows.iter().map(|r| r.bar))
                    .with_timezone("UTC"),
            ),
        };
        let mut fields = vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", ts.data_type().clone(), false),
        ];
        fields.extend(
            CORE.into_iter()
                .chain(EXTRAS)
                .map(|name| Field::new(name, DataType::Float64, true)),
        );
        fields.push(Field::new("sector", DataType::Utf8, true));
        let mut arrays: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.symbol))),
            ts,
        ];
        arrays.extend((0..CORE.len()).map(|i| {
            Arc::new(Float64Array::from_iter_values(
                rows.iter().map(|r| r.core[i]),
            )) as ArrayRef
        }));
        arrays.extend((0..EXTRAS.len()).map(|i| {
            Arc::new(Float64Array::from_iter_values(
                rows.iter().map(|r| r.extras[i]),
            )) as ArrayRef
        }));
        arrays.push(Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.category),
        )));
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).unwrap();
        let mut builder = PanelBuilder::for_timeframe(native.timeframe().unwrap_or(Timeframe::H4));
        builder.add_batch(&batch)?;
        let warnings = resample(&mut builder, market, native, target, None, aggs, &mut Vec::new())?;
        builder.finish(
            "fixture",
            "Fixture",
            "universe",
            market,
            false,
            member,
            warnings + 2,
        )
    }

    #[test]
    fn certified_half_day_clock_closes_without_fabricating_prices(){
        let mut b=PanelBuilder::for_timeframe(Timeframe::H4);
        let d=NaiveDate::from_ymd_opt(2024,11,29).unwrap();
        let open=Exchange::Us.sessions(d).next().unwrap().start;
        b.coverage_bars.insert(open);
        resample(&mut b,"US",NativeFrequency::Intraday(MINUTE),Timeframe::H4,None,&BTreeMap::new(),&mut vec![]).unwrap();
        let grid=b.resampled.unwrap();
        assert_eq!(grid.len(),1);
        assert_eq!(grid[&open].end,crate::segments::us_close(d));
        assert!(b.rows.is_empty());
    }

    #[test]
    fn out_of_session_rows_warn_and_empty_symbol_buckets_stay_missing() {
        let rows = [
            sample("2024-07-01T13:25:00Z", "US:A"),
            sample("2024-07-01T13:30:00Z", "US:A"),
            sample("2024-07-01T19:55:00Z", "US:A"),
            sample("2024-07-01T20:00:00Z", "US:A"),
            sample("2024-07-01T20:05:00Z", "US:A"),
            Sample {
                core: [NAN; CORE.len()],
                ..sample("2024-07-01T19:55:00Z", "US:B")
            },
        ];
        let panel = build(
            "US",
            NativeFrequency::Intraday(5 * MINUTE),
            Timeframe::D1,
            &rows,
            &BTreeMap::new(),
            |_, _| true,
        )
        .unwrap();
        assert_eq!(panel.quality_warnings, 5);
        assert_eq!(panel.bar_label(0), "2024-07-01");
        assert_eq!(panel.bar_ends, [rows[3].bar]);
        assert_eq!(panel.volume[0], 2.0);
        for field in [
            &panel.open,
            &panel.high,
            &panel.low,
            &panel.close,
            &panel.volume,
            &panel.vwap,
            &panel.dividend,
        ] {
            assert!(field[1].is_nan());
        }
        assert!(panel.extra.values().all(|values| values[1].is_nan()));
        assert_eq!(panel.categorical["sector"].codes[1], MISSING_CATEGORY);
    }

    #[test]
    fn half_day_is_retained_at_observed_close_when_a_later_day_is_present() {
        let rows = [
            sample("2024-11-29T14:30:00Z", "US:A"),
            sample("2024-11-29T17:55:00Z", "US:A"),
            sample("2024-12-02T14:30:00Z", "US:A"),
        ];
        let make_panel = |rows| {
            build(
                "US",
                NativeFrequency::Intraday(5 * MINUTE),
                Timeframe::H4,
                rows,
                &BTreeMap::new(),
                |_, _| true,
            )
            .unwrap()
        };
        let panel = make_panel(&rows);
        assert_eq!(panel.bars, [rows[0].bar]);
        assert_eq!(panel.bar_ends, [rows[1].bar + 5 * MINUTE]);
        assert!(make_panel(&rows[..2]).bars.is_empty());
    }

    #[test]
    fn only_the_incomplete_tail_is_dropped_and_empty_buckets_are_absent() {
        let rows = [
            sample("2024-07-01T00:00:00Z", "CRYPTO:A"),
            sample("2024-07-01T08:00:00Z", "CRYPTO:A"),
            sample("2024-07-01T11:55:00Z", "CRYPTO:A"),
            sample("2024-07-01T12:00:00Z", "CRYPTO:A"),
            Sample {
                core: [NAN; CORE.len()],
                ..sample("2024-07-01T23:55:00Z", "CRYPTO:A")
            },
        ];
        let panel = build(
            "CRYPTO",
            NativeFrequency::Intraday(5 * MINUTE),
            Timeframe::H4,
            &rows,
            &BTreeMap::new(),
            |_, _| true,
        )
        .unwrap();
        assert_eq!(panel.bars, [rows[0].bar, rows[1].bar]);
        assert_eq!(panel.bar_ends, [rows[0].bar + FOUR_HOURS, rows[3].bar]);
        assert_eq!(panel.volume, [1.0, 2.0]);
    }

    #[test]
    fn weekly_holiday_buckets_use_first_and_last_actual_trading_days_and_last_membership() {
        let rows = [
            sample("2024-01-02", "US:A"),
            sample("2024-01-02", "US:B"),
            sample("2024-01-04", "US:A"),
            sample("2024-01-09", "US:A"),
            sample("2024-01-12", "US:A"),
            sample("2024-01-16", "US:A"),
        ];
        let panel = build(
            "US",
            NativeFrequency::D1,
            Timeframe::W1,
            &rows,
            &BTreeMap::new(),
            |symbol, date| match symbol {
                "US:A" => date == "2024-01-04",
                _ => date == "2024-01-02",
            },
        )
        .unwrap();
        assert_eq!(panel.bars, [rows[0].bar, rows[3].bar]);
        let close = 21 * 60 * MINUTE;
        assert_eq!(panel.bar_ends, [rows[2].bar + close, rows[4].bar + close]);
        assert_eq!(panel.member, [true, false, false, false]);
    }

    #[test]
    fn weekly_iso_year_and_crypto_sunday_close() {
        let rows = [
            sample("2019-12-30", "CRYPTO:A"),
            sample("2020-01-01", "CRYPTO:A"),
            sample("2020-01-05", "CRYPTO:A"),
        ];
        let make_panel = |rows| {
            build(
                "CRYPTO",
                NativeFrequency::D1,
                Timeframe::W1,
                rows,
                &BTreeMap::new(),
                |_, _| true,
            )
            .unwrap()
        };
        let panel = make_panel(&rows);
        assert_eq!(panel.bars, [rows[0].bar]);
        assert_eq!(panel.bar_ends, [rows[2].bar + 1440 * MINUTE]);
        assert_eq!(panel.volume, [3.0]);
        assert!(make_panel(&rows[..2]).bars.is_empty());
    }

    #[test]
    fn ohlcv_and_source_fields_aggregate_and_returns_are_derived_again() {
        let aggs = BTreeMap::from([
            ("first".into(), FieldAgg::First),
            ("last".into(), FieldAgg::Last),
            ("sum".into(), FieldAgg::Sum),
            ("mean".into(), FieldAgg::Mean),
            ("max".into(), FieldAgg::Max),
            ("min".into(), FieldAgg::Min),
        ]);
        let start = sample("2024-01-02", "CRYPTO:A").bar;
        let mut rows = Vec::new();
        for day in 0..21 {
            let start = start + day * 1440 * MINUTE;
            let price = 10.0 + day as f64;
            let values =
                |x, amount, split| [amount, split, x, x, x, x, x, x, x, 1000.0, 1000.0, 1000.0, NAN];
            let row = |minutes, core, extras, category| Sample {
                bar: start + minutes * MINUTE,
                symbol: "CRYPTO:A",
                core,
                extras,
                category,
            };
            rows.extend([
                row(
                    1435,
                    [price + 1.0, NAN, price, price + 2.0, NAN, 800.0, NAN],
                    values(NAN, NAN, NAN),
                    None,
                ),
                row(
                    5,
                    [NAN, price + 8.0, price - 2.0, NAN, 3.0, 14.0, 2.0],
                    values(6.0, 7.0, 1.5),
                    Some("new"),
                ),
                row(
                    0,
                    [price, price + 4.0, price - 1.0, price + 1.0, 1.0, 10.0, 1.0],
                    values(2.0, 5.0, 2.0),
                    Some("old"),
                ),
                Sample {
                    bar: start,
                    symbol: "CRYPTO:B",
                    core: [price, price, price, price, 0.0, 30.0, NAN],
                    extras: [NAN; EXTRAS.len()],
                    category: None,
                },
                Sample {
                    bar: start + 5 * MINUTE,
                    symbol: "CRYPTO:B",
                    core: [price, price, price, price, 0.0, 40.0, NAN],
                    extras: [NAN; EXTRAS.len()],
                    category: None,
                },
                Sample {
                    bar: start,
                    symbol: "CRYPTO:C",
                    core: [price, price, price, price, f64::INFINITY, NAN, NAN],
                    extras: [NAN; EXTRAS.len()],
                    category: None,
                },
            ]);
        }
        let panel = build(
            "CRYPTO",
            NativeFrequency::Intraday(5 * MINUTE),
            Timeframe::D1,
            &rows,
            &aggs,
            |_, _| true,
        )
        .unwrap();
        assert_eq!(panel.n_dates(), 21);
        assert_eq!(
            [
                panel.open[0],
                panel.high[0],
                panel.low[0],
                panel.close[0],
                panel.volume[0],
                panel.vwap[0],
                panel.dividend[0]
            ],
            [10.0, 18.0, 8.0, 12.0, 4.0, 13.0, 3.0]
        );
        assert_eq!(panel.vwap[1], 40.0);
        assert_eq!(panel.dividend[1], 0.0);
        assert!(panel.volume[2].is_nan() && panel.vwap[2].is_nan());
        for (name, expected) in [
            ("amount", 12.0),
            ("split_ratio", 3.0),
            ("last", 6.0),
            ("first", 2.0),
            ("sum", 8.0),
            ("mean", 4.0),
            ("max", 6.0),
            ("min", 2.0),
            ("default", 6.0),
        ] {
            assert_eq!(panel.extra[name][0], expected, "{name}");
        }
        assert!(panel.extra["amount"][1].is_nan());
        assert_eq!(panel.extra["split_ratio"][1], 1.0);
        assert_eq!(panel.categorical["sector"].get(0), Some("new"));
        assert_eq!(panel.categorical["sector"].get(1), None);
        assert!(!panel.extra.contains_key("ret") && !panel.extra.contains_key("adv20"));
        assert_eq!(panel.ret[3], (13.0 + 3.0) / 12.0 - 1.0);
        assert_eq!(panel.open_to_next_open_ret[0], (11.0 + 3.0) / 10.0 - 1.0);
        assert_eq!(panel.close_to_next_close_ret[0], (13.0 + 3.0) / 12.0 - 1.0);
        assert!(panel.adv20[panel.idx(18, 0)].is_nan());
        assert_eq!(panel.adv20[panel.idx(19, 0)], 86.0);
    }

    #[test]
    fn funding_rates_sum_by_default_and_accept_an_explicit_aggregation() {
        let mut rows = ["00", "04", "08", "12", "16", "20"].map(|hour| {
            sample(&format!("2024-01-01T{hour}:00:00Z"), "CRYPTO:A")
        });
        let funding_col = EXTRAS.iter().position(|&name| name == "funding_rate").unwrap();
        for row in rows.iter_mut().step_by(2) {
            row.extras[funding_col] = 0.0001;
        }
        for (aggs, expected) in [
            (BTreeMap::new(), 0.0003),
            (BTreeMap::from([("funding_rate".into(), FieldAgg::Last)]), 0.0001),
        ] {
            let panel = build("CRYPTO", NativeFrequency::H4, Timeframe::D1, &rows, &aggs, |_, _| true).unwrap();
            assert_eq!(panel.n_dates(), 1);
            assert!((panel.extra["funding_rate"][0] - expected).abs() < 1e-12);
        }
    }

    #[test]
    fn misaligned_four_hour_bucket_reports_the_native_frequency() {
        for (frequency, bar) in [("1h", "17:00:00"), ("5m", "17:29:00"), ("1m", "17:29:30")] {
            let rows = [sample(&format!("2024-07-01T{bar}Z"), "US:A")];
            let error = build("US", NativeFrequency::parse(frequency).unwrap(), Timeframe::H4, &rows,
                &BTreeMap::new(), |_, _| true).err().unwrap();
            assert!(error.to_string().contains(&format!("数据源 {frequency} bar 未与交易时段 4h 分桶边界对齐")));
        }
    }

    #[test]
    fn registry_resample_settings_are_validated_and_stay_out_of_adapter_args() {
        let old = r#"
[sources.fine]
name = "Fine"
market = "US"
frequency = "5m"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = "/tmp/data"
adapter = "standard"
layout = "long"
"#;
        let legacy: Registry = toml::from_str(old).unwrap();
        legacy.validate().unwrap();
        let entry = &legacy.sources["fine"];
        assert!(entry.field_aggregations.is_empty() && entry.bars_per_year.is_empty());
        let legacy_toml = toml::to_string(entry).unwrap();
        assert!(
            !legacy_toml.contains("field_aggregations") && !legacy_toml.contains("bars_per_year")
        );

        let configured: Registry = toml::from_str(&format!(
            "{old}field_aggregations = {{ signal = \"mean\" }}
bars_per_year = {{ \"4h\" = 480.0, \"1w\" = 51.0 }}
"
        ))
        .unwrap();
        configured.validate().unwrap();
        let entry = &configured.sources["fine"];
        assert_eq!(entry.field_aggregations["signal"], FieldAgg::Mean);
        assert_eq!(entry.bars_per_year[&Timeframe::H4], 480.0);
        assert_eq!(entry.bars_per_year[&Timeframe::W1], 51.0);
        assert_eq!(entry.adapter_args, legacy.sources["fine"].adapter_args);
        assert_eq!(entry.process_args(), legacy.sources["fine"].process_args());
        assert_eq!(
            toml::from_str::<crate::SourceEntry>(&toml::to_string(entry).unwrap()).unwrap(),
            *entry
        );

        for bad_value in ["0.0", "-1.0", "inf", "nan"] {
            let invalid: Registry =
                toml::from_str(&format!("{old}bars_per_year = {{ \"1d\" = {bad_value} }}"))
                    .unwrap();
            assert!(
                invalid
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("bars_per_year")
            );
        }
    }
}
