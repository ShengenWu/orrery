use super::*;
use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use std::os::unix::fs::PermissionsExt;

const WARMUP: &str = "2024-01-01";
const START: &str = "2024-01-02";
const END: &str = "2024-01-05";
const SYMBOL: &str = "US:SPY";

#[test]
fn raw_split_warning_is_counted_in_evidence_without_changing_the_panel_hash() {
    let (workspace, state) = TestWorkspace::open();
    let root = &workspace.0;
    let adapter = root.join("fixture-adapter");
    std::fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*)
            fields='"open","high","low","close","volume"'
            if [ "${3##*/}" != none ]; then fields="$fields,\"split_ratio\""; fi
            printf '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"raw","natural_order":"by_time","fields":[%s]}}\n' "$fields" ;;
        *'"op":"instruments"'*)
            printf '%s\n' '{"ok":true,"result":[{"symbol":"US:SPY","start":"2024-01-01","end":"2024-01-05"}]}' ;;
        *'"op":"read"'*)
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"split_ratio"'*) /bin/cat "$3/bars.arrow" ;;
                *) /bin/cat "$3/../none/bars.arrow" ;;
            esac ;;
        *) exit 1 ;;
    esac
done
"#).unwrap();
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();

    let first = NaiveDate::parse_from_str(WARMUP, "%Y-%m-%d")
        .unwrap()
        .num_days_from_ce()
        - NaiveDate::from_ymd_opt(1970, 1, 1)
            .unwrap()
            .num_days_from_ce();
    for (fixture, ratios) in [
        ("none", None),
        ("split", Some(vec![3.0, 1.0, 2.0, f64::NAN, f64::INFINITY])),
        ("ones", Some(vec![1.0; 5])),
    ] {
        let price = Arc::new(Float64Array::from(vec![100.0, 100.0, 50.0, 51.0, 52.0]));
        let mut columns: Vec<(&str, ArrayRef)> = vec![
            ("symbol", Arc::new(StringArray::from(vec![SYMBOL; 5]))),
            (
                "ts",
                Arc::new(Date32Array::from_iter_values(first..first + 5)),
            ),
            ("open", price.clone()),
            ("high", price.clone()),
            ("low", price.clone()),
            ("close", price),
            ("volume", Arc::new(Float64Array::from_value(1_000.0, 5))),
        ];
        if let Some(ratios) = ratios {
            columns.push(("split_ratio", Arc::new(Float64Array::from(ratios))));
        }
        let batch = RecordBatch::try_from_iter(columns).unwrap();
        let directory = root.join(fixture);
        std::fs::create_dir(&directory).unwrap();
        let file = std::fs::File::create(directory.join("bars.arrow")).unwrap();
        let mut writer = StreamWriter::try_new(file, &batch.schema()).unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
    }

    state
        .register_factor(
            serde_json::from_value(json!({
                "id": "close", "name": "Close", "source": {"type": "dsl", "expression": "close"}
            }))
            .unwrap(),
        )
        .unwrap();
    let request: BacktestRequest = serde_json::from_value(json!({
        "source_id": "daily", "universe_id": "pool", "benchmark": SYMBOL,
        "window": {"in_sample": [START, END]},
        "strategy": preview_fixture(&panel()).summary.spec
    }))
    .unwrap();

    let mut baseline = None;
    for (fixture, adjustment, expected) in [
        ("none", "raw", 0),
        ("split", "raw", 1),
        ("ones", "raw", 0),
        ("split", "total_return", 0),
    ] {
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "daily".into(),
                    serde_json::from_value(json!({
                        "name": "Daily", "market": "US", "frequency": "1d", "timezone": "UTC",
                        "currency": "USD", "adjustment": adjustment, "path": root.join(fixture),
                        "adapter": adapter
                    }))?,
                );
                registry.universes.insert(
                    "pool".into(),
                    serde_json::from_value(json!({
                        "market": "US", "type": "static", "symbols": [SYMBOL]
                    }))?,
                );
                Ok(())
            })
            .unwrap();

        let universe = UniverseSel::Registered("pool".into());
        let loaded = state
            .data
            .factor_panel_at(
                "daily",
                &universe,
                Some(WARMUP),
                Some(END),
                &[],
                &[],
                Some(Timeframe::D1),
            )
            .unwrap();
        assert!(
            !loaded.extra.contains_key("split_ratio"),
            "{fixture}/{adjustment}"
        );
        if adjustment == "raw" {
            let reference = baseline.get_or_insert_with(|| loaded.snapshot_hash().clone());
            assert_eq!(loaded.snapshot_hash(), reference, "{fixture}");
        }
        if fixture == "split" && adjustment == "raw" {
            let retained = state
                .data
                .factor_panel_at(
                    "daily",
                    &universe,
                    Some(WARMUP),
                    Some(END),
                    &[],
                    &["split_ratio".into()],
                    Some(Timeframe::D1),
                )
                .unwrap();
            assert_eq!(retained.extra["split_ratio"][2], 2.0);
        }

        let run = state.execute_backtest(request.clone()).unwrap();
        let message = "原始价格未复权：区间内有 1 次拆股，持仓股数与价格未做调整，收益可能失真";
        let warnings = |limitations: &[String]| {
            let splits: Vec<_> = limitations
                .iter()
                .filter(|item| item.starts_with("原始价格未复权"))
                .collect();
            assert_eq!(
                splits.len(),
                expected,
                "{fixture}/{adjustment}: {limitations:?}"
            );
            if expected > 0 {
                assert_eq!(splits[0], message);
            }
        };
        warnings(&run.execution_assumptions.unwrap().known_limitations);
        let (bytes, _) = state.store.load_run_evidence(&run.run_id).unwrap().unwrap();
        let evidence: qb_schema::RunEvidence = serde_json::from_slice(&bytes).unwrap();
        warnings(&evidence.execution_assumptions.known_limitations);
    }
}
