//! Stable digests of the aligned data consumed by factor and portfolio calculations.

use crate::MarketPanel;
use qb_schema::{PanelSnapshotHash, Sha256};
use rayon::prelude::*;
use std::collections::BTreeMap;

fn canonical_f64_bits(value: f64) -> u64 {
    if value.is_nan() {
        0x7ff8_0000_0000_0000
    } else if value == 0.0 {
        0
    } else {
        value.to_bits()
    }
}

fn count(hash: &mut Sha256, len: usize) {
    hash.update(&(len as u64).to_le_bytes());
}

fn string(hash: &mut Sha256, value: &str) {
    count(hash, value.len());
    hash.update(value.as_bytes());
}

/// Hash each symbol independently of its position or of the panel's category dictionary codes.
pub fn panel_snapshot_hash(panel: &MarketPanel) -> PanelSnapshotHash {
    panel_snapshot_hash_tiled(panel, SYMBOLS_PER_TILE)
}

fn panel_snapshot_hash_tiled(panel: &MarketPanel, tile_width: usize) -> PanelSnapshotHash {
    let timeline = timeline_hash(panel).finalize();
    let symbol_sha256: BTreeMap<_, _> = panel
        .symbols
        .par_chunks(tile_width)
        .enumerate()
        .map_init(Vec::new, |scratch, (tile, symbols)| {
            hash_tile(panel, tile * tile_width, symbols, &timeline, scratch)
        })
        .flatten_iter()
        .collect();
    finish_hash(panel, symbol_sha256)
}

fn timeline_hash(panel: &MarketPanel) -> Sha256 {
    let mut hash = Sha256::new();
    for axis in [&panel.bars, &panel.bar_ends] {
        count(&mut hash, axis.len());
        for time in axis {
            hash.update(&time.to_le_bytes());
        }
    }
    hash
}

fn finish_hash(panel: &MarketPanel, symbol_sha256: BTreeMap<String, String>) -> PanelSnapshotHash {
    let mut total = timeline_hash(panel);
    if !panel.segments.items.is_empty() {
        string(&mut total, &panel.segments.snapshot);
    }
    string(&mut total, &panel.timeframe.to_string());
    count(&mut total, symbol_sha256.len());
    for (symbol, digest) in &symbol_sha256 {
        string(&mut total, symbol);
        string(&mut total, digest);
    }
    PanelSnapshotHash {
        total_sha256: total.finalize_hex(),
        symbol_sha256,
    }
}

const SYMBOLS_PER_TILE: usize = 8;

fn hash_tile(
    panel: &MarketPanel,
    first: usize,
    symbols: &[String],
    timeline: &[u8; 32],
    scratch: &mut Vec<[u8; 8]>,
) -> Vec<(String, String)> {
    let width = panel.n_symbols();
    let mut hashes: Vec<_> = symbols
        .iter()
        .map(|symbol| {
            let mut hash = Sha256::new();
            string(&mut hash, symbol);
            hash.update(timeline);
            hash
        })
        .collect();
    let n_bars = panel.n_dates();
    // Gather whole fields before handing them to SHA-256. Each scratch
    // buffer is reused by the worker and only its initialized prefix is hashed.
    scratch.resize(symbols.len() * n_bars, [0; 8]);
    let members = &mut scratch.as_flattened_mut()[..symbols.len() * n_bars];
    for row in 0..n_bars {
        let idx = row * width + first;
        for (col, &member) in panel.member[idx..idx + symbols.len()].iter().enumerate() {
            members[col * n_bars + row] = u8::from(member);
        }
    }
    for (hash, bytes) in hashes.iter_mut().zip(members.chunks(n_bars.max(1))) {
        hash.update(bytes);
    }
    let mut numbers = |hashes: &mut [Sha256], values: &[f64]| {
        for row in 0..n_bars {
            let idx = row * width + first;
            for (col, &value) in values[idx..idx + symbols.len()].iter().enumerate() {
                scratch[col * n_bars + row] = canonical_f64_bits(value).to_le_bytes();
            }
        }
        for (hash, words) in hashes.iter_mut().zip(scratch.chunks(n_bars.max(1))) {
            hash.update(words.as_flattened());
        }
    };
    for values in [
        &panel.open,
        &panel.high,
        &panel.low,
        &panel.close,
        &panel.volume,
        &panel.vwap,
        &panel.dividend,
    ] {
        numbers(&mut hashes, values);
    }
    for hash in &mut hashes {
        count(hash, panel.extra.len());
    }
    for (name, values) in &panel.extra {
        for hash in &mut hashes {
            string(hash, name);
        }
        numbers(&mut hashes, values);
    }
    for (col, hash) in hashes.iter_mut().enumerate() {
        if !panel.vwap_filled.is_empty() && (0..n_bars).any(|row| panel.is_vwap_filled(row * width + first + col)) {
            string(hash, "vwap_filled");
            count(hash, n_bars);
            for row in 0..n_bars { hash.update(&[u8::from(panel.is_vwap_filled(row * width + first + col))]); }
        }
        count(hash, panel.categorical.len());
        for (name, values) in &panel.categorical {
            string(hash, name);
            for row in 0..n_bars {
                match values.get(row * width + first + col) {
                    Some(value) => {
                        hash.update(&[1]);
                        string(hash, value);
                    }
                    None => hash.update(&[0]),
                }
            }
        }
    }
    symbols
        .iter()
        .cloned()
        .zip(hashes.into_iter().map(Sha256::finalize_hex))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{DividendWarning, FactorCache, builder_for_source};
    use crate::{CategoricalColumn, MISSING_CATEGORY, SourceEntry, Timeframe};
    use arrow_array::{Float64Array, RecordBatch, StringArray, TimestampMillisecondArray};
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn vwap_mask_changes_only_the_filled_symbol() {
        let mut panel = MarketPanel::from_prices(
            vec!["2025-01-01".into()], vec!["US:A".into(), "US:B".into()],
            vec![1.0; 2], vec![1.0; 2], vec![0.0; 2], vec![true; 2]);
        let original = panel_snapshot_hash(&panel);
        panel.vwap_filled = vec![false; 2];
        assert_eq!(original, panel_snapshot_hash(&panel));
        panel.vwap_filled[0] = true;
        let filled = panel_snapshot_hash(&panel);
        assert_ne!(original.symbol_sha256["US:A"], filled.symbol_sha256["US:A"]);
        assert_eq!(original.symbol_sha256["US:B"], filled.symbol_sha256["US:B"]);
    }

    #[test]
    fn panel_hash_normalizes_float_and_category_encodings() {
        let mut panel = MarketPanel::from_prices(
            vec!["2025-01-01".into(), "2025-01-02".into()],
            vec!["US:A".into(), "US:B".into()],
            vec![1.0; 4],
            vec![1.0, 2.0, 3.0, 4.0],
            vec![0.0; 4],
            vec![true; 4],
        );
        panel.extra.insert(
            "extra".into(),
            vec![-0.0, f64::from_bits(0x7ff8_0000_0000_0001), 8.0, 9.0],
        );
        panel.categorical.insert(
            "sector".into(),
            CategoricalColumn {
                dict: vec!["A".into(), "B".into()],
                codes: vec![0, 1, 0, MISSING_CATEGORY],
            },
        );
        let original = panel_snapshot_hash(&panel);
        panel.extra.get_mut("extra").unwrap()[..2].copy_from_slice(&[0.0, f64::NAN]);
        panel.categorical.insert(
            "sector".into(),
            CategoricalColumn {
                dict: vec!["B".into(), "A".into()],
                codes: vec![1, 0, 1, MISSING_CATEGORY],
            },
        );
        assert_eq!(original, panel_snapshot_hash(&panel));

        panel.close[2] = panel.close[2].next_up();
        let modified = panel_snapshot_hash(&panel);
        assert_ne!(original.total_sha256, modified.total_sha256);
        assert_ne!(
            original.symbol_sha256["US:A"],
            modified.symbol_sha256["US:A"]
        );
        assert_eq!(
            original.symbol_sha256["US:B"],
            modified.symbol_sha256["US:B"]
        );

        panel.bar_ends[0] += 1;
        let shifted = panel_snapshot_hash(&panel);
        assert_ne!(
            shifted.symbol_sha256["US:A"],
            modified.symbol_sha256["US:A"]
        );
        assert_ne!(
            shifted.symbol_sha256["US:B"],
            modified.symbol_sha256["US:B"]
        );
    }

    #[test]
    fn serial_and_parallel_hashes_match_across_threads_and_tile_boundaries() {
        let n = 19;
        let panel = MarketPanel::from_prices(
            (1..=13).map(|day| format!("2025-01-{day:02}")).collect(),
            (0..n).map(|col| format!("US:S{col:03}")).collect(),
            (0..13 * n).map(|cell| 1.0 + cell as f64 * 0.1).collect(),
            vec![17.0; 13 * n],
            vec![0.0; 13 * n],
            (0..13 * n).map(|cell| cell % 3 != 0).collect(),
        );
        let timeline = timeline_hash(&panel).finalize();
        let mut scratch = Vec::new();
        let symbols = panel
            .symbols
            .chunks(1)
            .enumerate()
            .flat_map(|(first, symbol)| hash_tile(&panel, first, symbol, &timeline, &mut scratch))
            .collect();
        let serial = finish_hash(&panel, symbols);
        for threads in [1, 2, 4, 10] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            for tile_width in [1, 3, 8, 16] {
                assert_eq!(
                    serial,
                    pool.install(|| panel_snapshot_hash_tiled(&panel, tile_width)),
                    "threads {threads}, tile width {tile_width}"
                );
            }
        }
    }

    fn scoped_snapshot_hash(panel: &MarketPanel, threads: usize) -> PanelSnapshotHash {
        let timeline = timeline_hash(panel).finalize();
        let symbol_sha256 = std::thread::scope(|scope| {
            let shards: Vec<_> = (0..threads)
                .map(|shard| {
                    scope.spawn(move || {
                        let mut scratch = Vec::new();
                        panel
                            .symbols
                            .chunks(SYMBOLS_PER_TILE)
                            .enumerate()
                            .skip(shard)
                            .step_by(threads)
                            .flat_map(|(index, symbols)| {
                                hash_tile(
                                    panel,
                                    index * SYMBOLS_PER_TILE,
                                    symbols,
                                    &timeline,
                                    &mut scratch,
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            shards
                .into_iter()
                .flat_map(|shard| shard.join().unwrap())
                .collect()
        });
        finish_hash(panel, symbol_sha256)
    }

    #[test]
    #[ignore = "release measurement of the production Arrow-to-panel builder"]
    fn benchmark_cold_four_hour_snapshot_hash() {
        const SYMBOLS: usize = 500;
        const BARS: usize = 2_000;
        const H4_MS: i64 = 4 * 60 * 60 * 1_000;
        let timestamps =
            TimestampMillisecondArray::from_iter_values((0..BARS).map(|row| row as i64 * H4_MS))
                .with_timezone("UTC");
        let batches: Vec<_> = (0..SYMBOLS)
            .map(|col| {
                let symbol = format!("CRYPTO:S{col:03}");
                let symbols = StringArray::from_iter_values(std::iter::repeat_n(symbol, BARS));
                let price = Arc::new(Float64Array::from_iter_values(
                    (0..BARS).map(|row| 10.0 + ((row + col) % 100) as f64),
                ));
                let volume = Arc::new(Float64Array::from_value(300.0, BARS));
                RecordBatch::try_from_iter(vec![
                    ("symbol", Arc::new(symbols) as _),
                    ("ts", Arc::new(timestamps.clone()) as _),
                    ("open", price.clone() as _),
                    ("high", price.clone() as _),
                    ("low", price.clone() as _),
                    ("close", price.clone() as _),
                    ("volume", volume as _),
                    ("vwap", price as _),
                    (
                        "dividend",
                        Arc::new(Float64Array::from_value(0.0, BARS)) as _,
                    ),
                ])
                .unwrap()
            })
            .collect();
        let source: SourceEntry = serde_json::from_value(serde_json::json!({
            "name": "4h benchmark", "market": "CRYPTO", "frequency": "4h", "timezone": "UTC",
            "currency": "USD", "adjustment": "raw", "path": "", "adapter": "standard"
        }))
        .unwrap();
        let factors = FactorCache::from_env();
        let scoped_threads = std::env::var("QB_M82_BENCH_SCOPED_THREADS")
            .ok()
            .map(|value| {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .expect("positive comparison thread count")
            });
        eprintln!(
            "profile={} rayon_threads={} scoped_threads={scoped_threads:?} bars={BARS} symbols={SYMBOLS} cells={}",
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            rayon::current_num_threads(),
            SYMBOLS * BARS
        );
        for round in 1..=7 {
            let started = Instant::now();
            let (builder, warnings) = builder_for_source(
                "perf",
                &source,
                Timeframe::H4,
                &mut DividendWarning::default(),
                |builder| {
                    for batch in &batches {
                        builder.add_batch(batch)?;
                    }
                    Ok(())
                },
            )
            .unwrap();
            let panel = builder
                .finish(
                    "perf",
                    &source.name,
                    "all",
                    &source.market,
                    false,
                    |_, _| true,
                    warnings,
                )
                .unwrap();
            let panel = factors.snapshot(Arc::new(panel));
            let build = started.elapsed();
            let build_ms = build.as_secs_f64() * 1e3;
            assert_eq!((panel.n_dates(), panel.n_symbols()), (BARS, SYMBOLS));
            let started = Instant::now();
            let scoped =
                scoped_threads.map(|threads| black_box(scoped_snapshot_hash(&panel, threads)));
            let digest = scoped
                .as_ref()
                .unwrap_or_else(|| black_box(panel.snapshot_hash()));
            let cold = started.elapsed();
            let cold_ms = cold.as_secs_f64() * 1e3;
            let hit_ms = if scoped.is_none() {
                let started = Instant::now();
                let cached = black_box(panel.snapshot_hash());
                let hit_ms = started.elapsed().as_secs_f64() * 1e3;
                assert!(std::ptr::eq(digest, cached));
                format!("{hit_ms:.6}")
            } else {
                assert_eq!(digest, panel.snapshot_hash());
                "n/a".into()
            };
            if round == 1 {
                eprintln!("total_sha256={}", digest.total_sha256);
            }
            eprintln!(
                "round={round} build_ms={build_ms:.6} cold_ms={cold_ms:.6} ratio_pct={:.6} hit_ms={hit_ms} build_ns={} cold_ns={}",
                cold_ms / build_ms * 100.0,
                build.as_nanos(),
                cold.as_nanos()
            );
        }
    }
}
