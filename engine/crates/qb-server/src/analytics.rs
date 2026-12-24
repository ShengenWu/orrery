use crate::{ApiError, EngineState, err_resp};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    routing::get,
};
use chrono::{Datelike, NaiveDate};
use qb_data::{Registry, panel::bar_window_bound};
use qb_schema::{BacktestRunSummary, EquityPoint, bars_per_year};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub(crate) fn router() -> Router<Arc<EngineState>> {
    Router::new().route("/api/v1/runs/{id}/analytics", get(analytics))
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Segment {
    #[default]
    Full,
    InSample,
    OutOfSample,
}

#[derive(Deserialize)]
struct AnalyticsQuery {
    #[serde(default)]
    segment: Segment,
    rolling_bars: Option<usize>,
}

#[derive(Serialize)]
struct Analytics {
    run_id: String,
    segment: Segment,
    bars_per_year: f64,
    annualization: &'static str,
    rf_annual: f64,
    rolling_bars: usize,
    monthly_returns: Vec<MonthlyReturn>,
    rolling: Rolling,
    relative: Relative,
    underwater: Underwater,
    warnings: Vec<&'static str>,
}

#[derive(Serialize)]
struct MonthlyReturn {
    year: i32,
    month: u32,
    #[serde(rename = "return")]
    strategy_return: Option<f64>,
    benchmark_return: Option<f64>,
    excess: Option<f64>,
    bars: usize,
    partial: bool,
}

#[derive(Default, Serialize)]
struct Rolling {
    dates: Vec<String>,
    sharpe: Vec<Option<f64>>,
    excess_return: Vec<Option<f64>>,
    tracking_error: Vec<Option<f64>>,
    information_ratio: Vec<Option<f64>>,
}

#[derive(Default, Serialize)]
struct Relative {
    tracking_error: Option<f64>,
    information_ratio: Option<f64>,
    active_return_annual: Option<f64>,
}

#[derive(Default, Serialize)]
struct Underwater {
    max_duration_bars: Option<usize>,
    max_duration_start: Option<String>,
    max_duration_end: Option<String>,
    recovered: Option<bool>,
    current_duration_bars: Option<usize>,
    periods: Vec<UnderwaterPeriod>,
}

#[derive(Serialize)]
struct UnderwaterPeriod {
    start: String,
    trough: String,
    end: String,
    depth: f64,
    duration_bars: usize,
}

async fn analytics(
    State(state): State<Arc<EngineState>>,
    Path(id): Path<String>,
    query: Result<Query<AnalyticsQuery>, QueryRejection>,
) -> Result<Json<Analytics>, ApiError> {
    let Query(query) = query.map_err(|e| invalid_request(e.body_text()))?;
    tokio::task::spawn_blocking(move || read_analytics(&state, &id, query))
        .await
        .map_err(internal_error)?
        .map(Json)
}

fn internal_error(error: impl ToString) -> ApiError {
    err_resp(StatusCode::INTERNAL_SERVER_ERROR, error)
}

fn invalid_request(error: impl ToString) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error_code":"invalid_request","error":error.to_string()})),
    )
}

fn read_analytics(
    state: &EngineState,
    id: &str,
    query: AnalyticsQuery,
) -> Result<Analytics, ApiError> {
    let run = state
        .store
        .get_run(id)
        .map_err(internal_error)?
        .ok_or_else(|| err_resp(StatusCode::NOT_FOUND, "run not found"))?;
    let window = match query.segment {
        Segment::Full => None,
        Segment::InSample => Some(&run.window.in_sample),
        Segment::OutOfSample if run.window.has_oos() => Some(&run.window.out_of_sample),
        Segment::OutOfSample => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(
                    serde_json::json!({"error_code":"segment_unavailable","error":"run has no out-of-sample segment"}),
                ),
            ));
        }
    };
    let registry = state.data.registry();
    let (annualizer, annualization) = annualization(&registry, &run);
    let min_window = 20;
    let max_window = (5.0 * annualizer).floor() as usize;
    let invalid_window = || {
        invalid_request(format!(
            "rolling_bars must be between {min_window} and {max_window}"
        ))
    };
    let rolling_bars = match query.rolling_bars {
        Some(bars) if (min_window..=max_window).contains(&bars) => bars,
        None if min_window <= max_window => {
            ((annualizer / 2.0).round() as usize).clamp(min_window, max_window)
        }
        _ => return Err(invalid_window()),
    };
    let equity = state.store.get_equity_curve(id).map_err(internal_error)?;
    let (points, anchor) = segment(&equity, window).map_err(internal_error)?;
    let has_benchmark = !run.benchmark.trim().is_empty()
        && !run
            .snooping_guard
            .compliance_warnings
            .iter()
            .any(|warning| {
                warning.starts_with("benchmark ") && warning.contains(" could not be loaded from ")
            });
    let enough_bars = points.len() >= 2;
    let mut warnings = Vec::new();
    if annualization == "fallback" {
        warnings.push("annualization_fallback");
    }
    if !enough_bars {
        warnings.push("insufficient_bars");
    }
    if !has_benchmark {
        warnings.push("no_benchmark");
    }

    let rf_annual = run.execution.cash_rate_annual;
    let rf_bar = if rf_annual.abs() > 1e-12 {
        (1.0 + rf_annual).max(1e-9).powf(1.0 / annualizer) - 1.0
    } else {
        0.0
    };
    // Both NAVs are stored on the same EquityPoint. Each interval belongs to
    // its ending bar, including the first interval crossing a segment boundary.
    let anchor_offset = usize::from(anchor.is_none() && !points.is_empty());
    let mut returns = Vec::with_capacity(points.len() - anchor_offset);
    let mut benchmark = Vec::new();
    if has_benchmark {
        benchmark.reserve(returns.capacity());
    }
    for (previous, current) in anchor
        .into_iter()
        .chain(points)
        .zip(points.iter().skip(anchor_offset))
    {
        returns.push(nav_return(previous.equity, current.equity));
        if has_benchmark {
            benchmark.push(nav_return(
                previous.benchmark_equity,
                current.benchmark_equity,
            ));
        }
    }
    let benchmark = has_benchmark.then_some(benchmark.as_slice());
    let mut monthly_returns = Vec::new();
    let mut rolling = Rolling::default();
    let mut month_start = 0;
    for month in points.chunk_by(|a, b| a.date.get(..7) == b.date.get(..7)) {
        let date = month[0]
            .date
            .get(..10)
            .and_then(|label| NaiveDate::parse_from_str(label, "%Y-%m-%d").ok())
            .ok_or_else(|| internal_error("invalid equity date label"))?;
        let month_end = month_start + month.len();
        let range =
            month_start.saturating_sub(anchor_offset)..month_end.saturating_sub(anchor_offset);
        let strategy_return = enough_bars.then(|| compounded(&returns[range.clone()]) - 1.0);
        let benchmark_return = benchmark
            .filter(|_| enough_bars)
            .map(|b| compounded(&b[range]) - 1.0);
        monthly_returns.push(MonthlyReturn {
            year: date.year(),
            month: date.month(),
            strategy_return,
            benchmark_return,
            excess: strategy_return.zip(benchmark_return).map(|(r, b)| r - b),
            bars: month.len(),
            partial: month_start == 0 || month_end == points.len(),
        });
        month_start = month_end;
    }
    for (index, point) in points.iter().enumerate() {
        let end = (index + 1).saturating_sub(anchor_offset);
        let (sharpe, excess, relative) = match end.checked_sub(rolling_bars) {
            Some(start) => {
                let strategy = &returns[start..end];
                let b = benchmark.map(|b| &b[start..end]);
                (
                    Some(sharpe(strategy, rf_bar, annualizer)),
                    b.map(|b| compounded(strategy) / compounded(b) - 1.0),
                    relative(strategy, b, annualizer),
                )
            }
            None => (None, None, Relative::default()),
        };
        rolling.dates.push(point.date.clone());
        rolling.sharpe.push(sharpe);
        rolling.excess_return.push(excess);
        rolling.tracking_error.push(relative.tracking_error);
        rolling.information_ratio.push(relative.information_ratio);
    }
    Ok(Analytics {
        run_id: run.run_id,
        segment: query.segment,
        bars_per_year: annualizer,
        annualization,
        rf_annual,
        rolling_bars,
        monthly_returns,
        rolling,
        relative: if enough_bars {
            relative(&returns, benchmark, annualizer)
        } else {
            Relative::default()
        },
        underwater: if enough_bars {
            underwater(points, anchor)
        } else {
            Underwater::default()
        },
        warnings,
    })
}

fn annualization(registry: &Registry, run: &BacktestRunSummary) -> (f64, &'static str) {
    let timeframe = run.timeframe.unwrap_or_default();
    let source = registry.sources.get(&run.source_id);
    let market = source
        .map(|entry| entry.market.as_str())
        .or_else(|| run.benchmark.split_once(':').map(|(market, _)| market))
        .unwrap_or("US");
    match source {
        Some(entry) => match entry.bars_per_year.get(&timeframe) {
            Some(&bpy) => (bpy, "source_override"),
            None => (bars_per_year(market, timeframe), "market_default"),
        },
        None => (bars_per_year(market, timeframe), "fallback"),
    }
}

fn segment<'a>(
    equity: &'a [EquityPoint],
    window: Option<&[String; 2]>,
) -> anyhow::Result<(&'a [EquityPoint], Option<&'a EquityPoint>)> {
    let Some([start, end]) = window.filter(|[start, end]| !start.is_empty() && !end.is_empty())
    else {
        return Ok((equity, None));
    };
    let bounds = qb_data::panel::bar_window_bounds(start, end)?;
    let mut first = None;
    let mut after = equity.len();
    for (index, point) in equity.iter().enumerate() {
        let time = bar_window_bound(&point.date, false)?;
        if time >= bounds.end {
            after = index;
            break;
        }
        if time >= bounds.start {
            first.get_or_insert(index);
        }
    }
    let Some(first) = first else {
        return Ok((&[], None));
    };
    Ok((
        &equity[first..after],
        first.checked_sub(1).map(|i| &equity[i]),
    ))
}

fn nav_return(previous: f64, current: f64) -> f64 {
    if previous > 0.0 {
        current / previous - 1.0
    } else {
        0.0
    }
}

fn compounded(returns: &[f64]) -> f64 {
    returns.iter().map(|&r| 1.0 + r).product()
}

fn sample_std(returns: impl Iterator<Item = f64>, mean: f64, n: f64) -> f64 {
    (returns.map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0)).sqrt()
}

fn sharpe(returns: &[f64], rf_bar: f64, bpy: f64) -> f64 {
    let n = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / n;
    let mean_excess = returns.iter().map(|&r| r - rf_bar).sum::<f64>() / n;
    let volatility = sample_std(returns.iter().copied(), mean, n) * bpy.sqrt();
    if !volatility.is_finite() {
        f64::NAN
    } else if volatility > 1e-12 {
        (mean_excess * bpy) / volatility
    } else {
        0.0
    }
}

fn relative(returns: &[f64], benchmark: Option<&[f64]>, bpy: f64) -> Relative {
    let Some(benchmark) = benchmark.filter(|_| returns.len() >= 2) else {
        return Relative::default();
    };
    let active = returns.iter().zip(benchmark).map(|(r, b)| r - b);
    let n = returns.len() as f64;
    let mean = active.clone().sum::<f64>() / n;
    let tracking_error = sample_std(active, mean, n) * bpy.sqrt();
    let annual = mean * bpy;
    Relative {
        active_return_annual: Some(annual),
        tracking_error: Some(tracking_error),
        information_ratio: (tracking_error >= 1e-12 && tracking_error.is_finite())
            .then(|| annual / tracking_error),
    }
}

fn underwater(points: &[EquityPoint], anchor: Option<&EquityPoint>) -> Underwater {
    let offset = usize::from(anchor.is_some());
    let curve: Vec<_> = anchor.into_iter().chain(points).collect();
    let mut peak = 0;
    let mut peak_nav = curve[0].equity;
    if curve[0].cash.is_some() && peak_nav <= 0.0 {
        peak_nav = 1.0;
    }
    let mut trough = None;
    let mut result = Underwater {
        max_duration_bars: Some(0),
        current_duration_bars: Some(0),
        ..Default::default()
    };
    for (index, point) in curve.iter().enumerate().skip(1) {
        let recovered = point.equity >= peak_nav;
        if !recovered && trough.is_none_or(|low: usize| point.equity < curve[low].equity) {
            trough = Some(index);
        }
        let last = index + 1 == points.len() + offset;
        if (recovered || last)
            && let Some(low) = trough.take()
        {
            let duration = index - peak;
            if duration > result.max_duration_bars.unwrap_or(0) {
                result.max_duration_bars = Some(duration);
                result.max_duration_start = Some(curve[peak].date.clone());
                result.max_duration_end = Some(point.date.clone());
                result.recovered = Some(recovered);
            }
            if !recovered {
                result.current_duration_bars = Some(duration);
            }
            result.periods.push(UnderwaterPeriod {
                start: curve[peak].date.clone(),
                trough: curve[low].date.clone(),
                end: point.date.clone(),
                depth: curve[low].equity / peak_nav - 1.0,
                duration_bars: duration,
            });
        }
        if recovered {
            peak = index;
            peak_nav = point.equity;
        }
    }
    result.periods.sort_by(|a, b| a.depth.total_cmp(&b.depth));
    result.periods.truncate(5);
    result
}
