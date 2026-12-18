//! Regular trading hours. All regular sessions fit within a single UTC date.

use anyhow::{Result, bail};
use chrono::{DateTime, Datelike, Days, NaiveDate, Weekday};
use std::ops::Range;

pub(crate) const MINUTE: i64 = 60_000;
pub(crate) const FOUR_HOURS: i64 = 240 * MINUTE;
const UNSUPPORTED: &str = "v1 只支持 US/CN/HK/CRYPTO 的时段锚定";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exchange {
    Us,
    Cn,
    Hk,
    Crypto,
}

impl Exchange {
    pub(crate) fn from_market(market: &str) -> Result<Self> {
        Ok(match market {
            "US" => Self::Us,
            "CN" => Self::Cn,
            "HK" => Self::Hk,
            "CRYPTO" => Self::Crypto,
            _ => bail!("{UNSUPPORTED} ({market})"),
        })
    }

    pub(crate) fn check_intraday(self, date: NaiveDate) -> Result<()> {
        if self == Self::Us && date.year() < 1987 {
            bail!("{UNSUPPORTED}（US 日内数据从 1987 年起支持，收到 {date}）");
        }
        Ok(())
    }

    pub(crate) fn sessions(self, date: NaiveDate) -> impl Iterator<Item = Range<i64>> {
        let (offset, local): (i64, &[(i64, i64)]) = match self {
            Self::Us => (us_offset_minutes(date), &[(570, 960)]),
            Self::Cn => (480, &[(570, 690), (780, 900)]),
            Self::Hk => (480, &[(570, 720), (780, 960)]),
            Self::Crypto => (0, &[(0, 1440)]),
        };
        let midnight = midnight(date);
        local.iter().map(move |&(open, close)| {
            midnight + (open - offset) * MINUTE..midnight + (close - offset) * MINUTE
        })
    }

    pub(crate) fn close(self, date: NaiveDate) -> i64 {
        self.sessions(date).last().unwrap().end
    }

    pub(crate) fn week_close(self, monday: NaiveDate) -> i64 {
        let days = if self == Self::Crypto { 6 } else { 4 };
        self.close(monday.checked_add_days(Days::new(days)).unwrap())
    }
}

fn us_offset_minutes(date: NaiveDate) -> i64 {
    let year = date.year();
    if year < 1987 {
        // Daily sources can predate the supported intraday rules.
        return -300;
    }
    // The transitions (07:00Z in spring, 06:00Z in autumn) precede the
    // regular session, so the local date decides the offset for both edges.
    let (start, end) = if year >= 2007 {
        (sunday(year, 3, 2), sunday(year, 11, 1))
    } else {
        (sunday(year, 4, 1), sunday(year, 11, 1) - Days::new(7))
    };
    if (start..end).contains(&date) {
        -240
    } else {
        -300
    }
}

fn sunday(year: i32, month: u32, n: u8) -> NaiveDate {
    NaiveDate::from_weekday_of_month_opt(year, month, Weekday::Sun, n).unwrap()
}

pub(crate) fn midnight(date: NaiveDate) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

pub(crate) fn four_hour_bucket(bar: i64, session: Range<i64>) -> Range<i64> {
    let start = session.start + (bar - session.start) / FOUR_HOURS * FOUR_HOURS;
    start..(start + FOUR_HOURS).min(session.end)
}

/// A native bar keeps its original start. Outside the known sessions, use its nominal duration.
pub fn native_bar_end(market: &str, timeframe: qb_schema::Timeframe, bar: i64) -> i64 {
    use qb_schema::Timeframe::{D1, H4, W1};
    let exchange = Exchange::from_market(market).ok();
    let date = DateTime::from_timestamp_millis(bar).unwrap().date_naive();
    match timeframe {
        D1 => exchange.map_or(bar + 1440 * MINUTE, |exchange| exchange.close(date)),
        H4 => exchange
            .filter(|exchange| exchange.check_intraday(date).is_ok())
            .and_then(|exchange| {
                exchange
                    .sessions(date)
                    .find(|session| session.contains(&bar))
            })
            .map_or(bar + FOUR_HOURS, |session| {
                (bar + FOUR_HOURS).min(session.end)
            }),
        W1 => exchange.map_or(bar + 7 * 1440 * MINUTE, |exchange| {
            exchange.week_close(date - Days::new(date.weekday().num_days_from_monday().into()))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn bounds(exchange: Exchange, text: &str) -> Vec<Range<i64>> {
        exchange
            .sessions(date(text))
            .flat_map(|session| {
                (session.start..session.end)
                    .step_by(FOUR_HOURS as usize)
                    .map(move |bar| four_hour_bucket(bar, session.clone()))
            })
            .collect()
    }

    #[test]
    fn us_dst_transitions_anchor_four_hour_and_daily_bars() {
        for (day, open) in [
            ("2024-03-09", 870),
            ("2024-03-10", 810),
            ("2024-11-02", 810),
            ("2024-11-03", 870),
            ("2006-04-01", 870),
            ("2006-04-02", 810),
            ("2006-10-28", 810),
            ("2006-10-29", 870),
            ("1987-04-04", 870),
            ("1987-04-05", 810),
            ("2007-03-10", 870),
            ("2007-03-11", 810),
        ] {
            let bar = midnight(date(day));
            let at = |minute: i64| bar + minute * MINUTE;
            assert_eq!(
                bounds(Exchange::Us, day),
                vec![at(open)..at(open + 240), at(open + 240)..at(open + 390),]
            );
            assert_eq!(Exchange::Us.close(date(day)), at(open + 390));
            assert_eq!(
                native_bar_end("US", qb_schema::Timeframe::D1, bar),
                at(open + 390)
            );
        }
    }

    #[test]
    fn unsupported_market_and_pre_1987_us_intraday_report_session_error() {
        assert!(
            Exchange::from_market("OTHER")
                .err()
                .unwrap()
                .to_string()
                .contains(UNSUPPORTED)
        );
        assert!(
            Exchange::Us
                .check_intraday(date("1986-12-31"))
                .unwrap_err()
                .to_string()
                .contains(UNSUPPORTED)
        );
        assert!(Exchange::Us.check_intraday(date("1987-01-01")).is_ok());
    }

    #[test]
    fn synthetic_daily_panels_include_session_ends_in_their_size() {
        let mut panel = crate::MarketPanel::from_prices(
            vec!["2024-01-02".into(), "2024-07-01".into()],
            vec!["US:A".into()],
            vec![10.0; 2],
            vec![11.0; 2],
            vec![0.0; 2],
            vec![true; 2],
        );
        assert_eq!(
            panel.bar_ends,
            [
                panel.bars[0] + 21 * 60 * MINUTE,
                panel.bars[1] + 20 * 60 * MINUTE,
            ]
        );
        assert_eq!(
            native_bar_end("OTHER", qb_schema::Timeframe::D1, panel.bars[0]),
            panel.bars[0] + 1440 * MINUTE
        );
        let bytes = panel.approx_bytes();
        let ends = std::mem::take(&mut panel.bar_ends);
        assert_eq!(
            bytes - panel.approx_bytes(),
            ends.capacity() * size_of::<i64>()
        );
    }

    #[test]
    fn china_and_hong_kong_split_at_lunch_and_crypto_trades_all_day() {
        let day = "2024-07-05";
        let at = |minute: i64| midnight(date(day)) + minute * MINUTE;
        assert_eq!(
            bounds(Exchange::Cn, day),
            vec![at(90)..at(210), at(300)..at(420)]
        );
        assert_eq!(
            bounds(Exchange::Hk, day),
            vec![at(90)..at(240), at(300)..at(480)]
        );
        assert_eq!(
            bounds(Exchange::Crypto, day),
            (0..6)
                .map(|i| at(240 * i)..at(240 * (i + 1)))
                .collect::<Vec<_>>()
        );
        assert_eq!(Exchange::Crypto.close(date(day)), at(1440));
    }
}
