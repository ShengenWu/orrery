use arrow_schema::{DataType, Schema, TimeUnit};
use chrono::{Datelike, NaiveDate};
use parquet::basic::{
    ColumnOrder, ConvertedType, LogicalType, SortOrder, TimeUnit as ParquetTimeUnit, Type,
};
use parquet::file::metadata::{ColumnChunkMetaData, ParquetMetaData};
use parquet::file::statistics::Statistics;
use parquet::schema::types::ColumnDescriptor;
use qb_adapter_sdk::{ReadRequest, days_since_epoch};

pub(crate) fn kept_groups(
    metadata: &ParquetMetaData,
    schema: &Schema,
    req: &ReadRequest,
    long: bool,
) -> Vec<usize> {
    let file = metadata.file_metadata();
    let index = |name: &str| {
        file.schema_descr()
            .columns()
            .iter()
            .position(|col| col.path().parts() == [name])
    };
    let time = index("ts").and_then(|i| {
        let data_type = schema.field_with_name("ts").ok()?.data_type();
        let col = file.schema_descr().column(i);
        TimeBounds::for_request(req, data_type, &col).map(|bounds| (i, bounds))
    });
    let symbol = index("symbol").filter(|&i| {
        long && req.symbols.is_some()
            && schema
                .field_with_name("symbol")
                .is_ok_and(|f| f.data_type() == &DataType::Utf8)
            && file.column_order(i) == ColumnOrder::TYPE_DEFINED_ORDER(SortOrder::UNSIGNED)
    });
    metadata
        .row_groups()
        .iter()
        .enumerate()
        .filter_map(|(i, group)| {
            let time_outside = time.as_ref().is_some_and(|(column, bounds)| {
                bounds.excludes(group.column(*column), file.column_order(*column))
            });
            let symbol_outside = symbol.is_some_and(|column| {
                excludes_symbols(group.column(column), req.symbols.as_deref().unwrap())
            });
            (!time_outside && !symbol_outside).then_some(i)
        })
        .collect()
}

fn stats_without_nulls(col: &ColumnChunkMetaData) -> Option<&Statistics> {
    let stats = col.statistics()?;
    // The existing row reader can observe an Arrow value slot even for nulls.
    // Keep any group whose stats omit potentially visible rows.
    (col.column_descr().max_def_level() == 0 || stats.null_count_opt() == Some(0)).then_some(stats)
}

fn excludes_symbols(col: &ColumnChunkMetaData, symbols: &[String]) -> bool {
    let Some(statistics) = stats_without_nulls(col) else {
        return false;
    };
    if statistics.is_min_max_deprecated() {
        return false;
    }
    let Statistics::ByteArray(stats) = statistics else {
        return false;
    };
    let (Some(min), Some(max)) = (stats.min_opt(), stats.max_opt()) else {
        return false;
    };
    let (Ok(lower), Ok(upper)) = (min.as_utf8(), max.as_utf8()) else {
        return false;
    };
    if lower > upper {
        return false;
    }
    // The lower bound may be a prefix of the true minimum. A non-exact
    // upper bound is ignored, so a truncated prefix can never exclude a match.
    symbols
        .iter()
        .all(|symbol| symbol.as_str() < lower || (stats.max_is_exact() && symbol.as_str() > upper))
}

#[derive(Clone)]
enum TimeColumn {
    Date,
    Timestamp(TimeUnit),
}

struct TimeBounds {
    kind: TimeColumn,
    start: Option<i64>,
    end_exclusive: Option<i64>,
}

impl TimeBounds {
    fn for_request(
        req: &ReadRequest,
        data_type: &DataType,
        col: &ColumnDescriptor,
    ) -> Option<Self> {
        let logical = col.logical_type_ref();
        let converted = col.converted_type();
        let kind = match (data_type, col.physical_type()) {
            (DataType::Date32, Type::INT32)
                if logical == Some(&LogicalType::Date)
                    || (logical.is_none() && converted == ConvertedType::DATE) =>
            {
                TimeColumn::Date
            }
            (DataType::Timestamp(unit, _), Type::INT64)
                if timestamp_unit_matches(unit, logical, converted) =>
            {
                TimeColumn::Timestamp(unit.clone())
            }
            _ => return None,
        };
        let bound = |text: &str, end: bool| {
            let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
            if !standard_year(date) || date.format("%Y-%m-%d").to_string() != text {
                return None;
            }
            let days = i64::from(days_since_epoch(date));
            match &kind {
                TimeColumn::Date => Some(days + i64::from(end)),
                TimeColumn::Timestamp(unit) => {
                    let days = days + if end { 2 } else { -1 };
                    days.checked_mul(86_400)?
                        .checked_mul(units_per_second(unit))
                }
            }
        };
        // A malformed or out-of-range endpoint uses the exact string filter only.
        let start = match req.start.as_deref() {
            Some(text) => Some(bound(text, false)?),
            None => None,
        };
        let end_exclusive = match req.end.as_deref() {
            Some(text) => Some(bound(text, true)?),
            None => None,
        };
        if start.is_none() && end_exclusive.is_none() {
            return None;
        }
        Some(Self {
            kind,
            start,
            end_exclusive,
        })
    }

    fn excludes(&self, column: &ColumnChunkMetaData, order: ColumnOrder) -> bool {
        let Some(stats) = stats_without_nulls(column) else {
            return false;
        };
        if order != ColumnOrder::TYPE_DEFINED_ORDER(SortOrder::SIGNED)
            && !(order == ColumnOrder::UNDEFINED && stats.is_min_max_deprecated())
        {
            return false;
        }
        let (min, max) = match (&self.kind, stats) {
            (TimeColumn::Date, Statistics::Int32(stats)) => (
                stats.min_opt().map(|&n| i64::from(n)),
                stats.max_opt().map(|&n| i64::from(n)),
            ),
            (TimeColumn::Timestamp(_), Statistics::Int64(stats)) => {
                (stats.min_opt().copied(), stats.max_opt().copied())
            }
            _ => return false,
        };
        let (Some(min), Some(max)) = (min, max) else {
            return false;
        };
        // A footer's integer values are bounds. parquet 60 does not
        // retain the individual exact flags for integer extrema.
        if min > max || !self.standard_date(min) || !self.standard_date(max) {
            return false;
        }
        self.start.is_some_and(|start| max < start)
            || self.end_exclusive.is_some_and(|end| min >= end)
    }

    fn standard_date(&self, value: i64) -> bool {
        let date = match &self.kind {
            TimeColumn::Date => NaiveDate::from_ymd_opt(1970, 1, 1)
                .unwrap()
                .checked_add_signed(chrono::Duration::days(value)),
            TimeColumn::Timestamp(unit) => {
                // Match the row reader's integer scaling, including pre-epoch dates.
                let millis = match unit {
                    TimeUnit::Second => value.checked_mul(1000),
                    TimeUnit::Millisecond => Some(value),
                    TimeUnit::Microsecond => Some(value / 1000),
                    TimeUnit::Nanosecond => Some(value / 1_000_000),
                };
                millis
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|dt| dt.date_naive())
            }
        };
        date.is_some_and(standard_year)
    }
}

fn standard_year(date: NaiveDate) -> bool {
    (0..=9999).contains(&date.year())
}

fn units_per_second(unit: &TimeUnit) -> i64 {
    match unit {
        TimeUnit::Second => 1,
        TimeUnit::Millisecond => 1000,
        TimeUnit::Microsecond => 1_000_000,
        TimeUnit::Nanosecond => 1_000_000_000,
    }
}

fn timestamp_unit_matches(
    unit: &TimeUnit,
    logical: Option<&LogicalType>,
    converted: ConvertedType,
) -> bool {
    match (unit, logical, converted) {
        (TimeUnit::Second, None, ConvertedType::NONE) => true, // Arrow schema records the unit.
        (TimeUnit::Millisecond, None, ConvertedType::TIMESTAMP_MILLIS)
        | (TimeUnit::Microsecond, None, ConvertedType::TIMESTAMP_MICROS) => true,
        (unit, Some(LogicalType::Timestamp(ts)), _) => matches!(
            (unit, ts.unit),
            (TimeUnit::Millisecond, ParquetTimeUnit::MILLIS)
                | (TimeUnit::Microsecond, ParquetTimeUnit::MICROS)
                | (TimeUnit::Nanosecond, ParquetTimeUnit::NANOS)
        ),
        _ => false,
    }
}
