//! Full-market backtest timing: `cargo bench -p qb-backtest`.
//!
//! Prints the median of five runs per accounting mode, then fails when security segments make a run more than
//! twice as slow as the same panel without them. The ratio holds on any machine; the milliseconds do not.

use std::{collections::HashMap, time::Instant};

use qb_backtest::{RunContext, run_backtest};
use qb_data::{MarketPanel, segments::Segment};
use qb_schema::{ExecutionConfig, RunWindow, StrategySpec};

const SYMBOLS: usize = 3000;
const DATES: usize = 1250;

fn panel() -> MarketPanel {
    let mut day = chrono::NaiveDate::from_ymd_opt(2019, 1, 2).unwrap();
    let mut dates = Vec::with_capacity(DATES);
    while dates.len() < DATES {
        if qb_data::segments::session(day) {
            dates.push(day.to_string());
        }
        day = day.succ_opt().unwrap();
    }
    let symbols: Vec<_> = (0..SYMBOLS).map(|s| format!("US:S{s:04}")).collect();
    let mut state = 1_u64;
    let mut noise = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % 10_000) as f64 / 10_000.0 - 0.5
    };
    let mut open = vec![0.0; DATES * SYMBOLS];
    let mut close = open.clone();
    for s in 0..SYMBOLS {
        let mut price = 20.0 + s as f64 / 20.0;
        for t in 0..DATES {
            open[t * SYMBOLS + s] = price;
            price *= 1.0 + noise() * 0.03;
            close[t * SYMBOLS + s] = price;
        }
    }
    let cells = DATES * SYMBOLS;
    let mut panel = MarketPanel::from_prices(dates, symbols, open, close, vec![0.0; cells], vec![true; cells]);
    panel.volume = vec![1e6; cells];
    panel
}

fn with_segments(mut panel: MarketPanel) -> MarketPanel {
    let day = |label: String| label.parse::<chrono::NaiveDate>().unwrap();
    let (start, end) = (day(panel.bar_label(0)), day(panel.bar_label(DATES - 1)));
    for symbol in &panel.symbols {
        let segment: Segment = serde_json::from_value(serde_json::json!({
            "segment_id": format!("{symbol}#1"), "display_symbol": symbol,
            "aliases": [{"symbol": symbol, "start": start, "end": end}],
            "security_id": null, "evidence_ids": [], "start": start, "end": end,
            "identity": {}, "confidence": "high", "reason": "first", "exit": null
        }))
        .unwrap();
        panel.segments.items.insert(symbol.clone(), segment);
    }
    panel
}

fn median_ms(panel: &MarketPanel, factors: &HashMap<String, Vec<f64>>, accounting: Option<&str>) -> f64 {
    let mut spec = serde_json::json!({
        "spec_version": 2, "id": "bench", "name": "bench",
        "signals": [{"factor_id": "f", "weight": 1.0}],
        "portfolio": {
            "select": {"type": "rank", "long": {"type": "top_n", "n": 50}},
            "sizing": {"type": "equal"},
            "rebalance_config": {"schedule": {"type": "calendar", "period": "week", "nth_bar": 1}}
        }
    });
    if let Some(mode) = accounting {
        spec["execution_overrides"] = serde_json::json!({"accounting": mode});
    }
    let spec: StrategySpec = serde_json::from_value(spec).unwrap();
    let ctx = RunContext {
        window: RunWindow { in_sample: [panel.bar_label(0), panel.bar_label(DATES - 1)], ..Default::default() },
        benchmark: panel.symbols[0].clone(),
        execution: ExecutionConfig::preset("US"),
        cost_sensitivity_bps: vec![0.0, 5.0, 10.0, 20.0],
    };
    let mut times: Vec<_> = (0..5)
        .map(|_| {
            let start = Instant::now();
            std::hint::black_box(run_backtest(panel, factors, &spec, &ctx, "bench", 0).unwrap());
            start.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    times.sort_by(f64::total_cmp);
    times[2]
}

fn main() {
    let plain = panel();
    let factors = HashMap::from([(
        "f".to_owned(),
        (0..DATES * SYMBOLS)
            .map(|i| if i < SYMBOLS { f64::NAN } else { plain.close[i] / plain.close[i - SYMBOLS] - 1.0 })
            .collect::<Vec<_>>(),
    )]);
    let segmented = with_segments(plain.clone());
    println!("{SYMBOLS} symbols x {DATES} dates, median of 5");
    let mut slow = false;
    for (name, accounting) in [("weights", None), ("shares", Some("shares"))] {
        let base = median_ms(&plain, &factors, accounting);
        let full = median_ms(&segmented, &factors, accounting);
        println!("{name:<8} plain {base:7.1} ms   segmented {full:7.1} ms   {:.2}x", full / base);
        slow |= full > base * 2.0;
    }
    assert!(!slow, "security segments more than double the backtest time");
}
