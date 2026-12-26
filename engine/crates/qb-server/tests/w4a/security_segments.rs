use super::*;
use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use std::{fs, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn daily_reuse_flows_from_adapter_to_dsl_and_chart() {
    let (root, state) = TestWorkspace::open();
    let adapter = root.0.join("segments");
    fs::write(&adapter,r#"#!/bin/sh
while IFS= read -r request; do
 case "$request" in
 *'"op":"describe"'*) echo '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"raw","natural_order":"by_time","fields":["open","high","low","close","volume"]}}' ;;
 *'"op":"instruments"'*) echo '{"ok":true,"result":[{"symbol":"US:ANT","start":"2024-01-02","end":"2024-06-01"},{"symbol":"US:SPY","start":"2024-01-02","end":"2024-06-01"}]}' ;;
 *'"op":"read"'*) echo '{"ok":true,"stream":true}'
 case "$request" in
 *'"start":"2024-04-12"'*) /bin/cat "$3/crop" ;;
 *'"start":"2024-04-'*) /bin/cat "$3/new" ;;
 *'"end":"2024-01-04"'*) /bin/cat "$3/old" ;;
 *'"symbols":["US:ANT"]'*) /bin/cat "$3/one" ;;
 *) /bin/cat "$3/all" ;;
 esac ;;
 *) exit 1 ;;
 esac
done
"#).unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    let dates: Vec<_> = NaiveDate::from_ymd_opt(2024, 1, 2)
        .unwrap()
        .iter_days()
        .filter(|d| qb_data::segments::session(*d))
        .take(89)
        .collect();
    for (all, first, last, file) in [
        (false, 0, 89, "one"),
        (true, 0, 89, "all"),
        (false, 67, 89, "new"),
        (false, 70, 79, "crop"),
        (false, 0, 3, "old"),
    ] {
        let mut names = vec![];
        let mut ts = vec![];
        let mut values = vec![];
        for (i, day) in dates.iter().enumerate().take(last).skip(first) {
            if !(3..67).contains(&i) {
                names.push("US:ANT");
                ts.push(day.to_epoch_days());
                values.push(if i < 3 { 100.0 } else { 5.0 });
            }
            if all {
                names.push("US:SPY");
                ts.push(day.to_epoch_days());
                values.push(50.0);
            }
        }
        let nums = Arc::new(Float64Array::from(values)) as ArrayRef;
        let batch = RecordBatch::try_from_iter(vec![
            ("symbol", Arc::new(StringArray::from(names)) as ArrayRef),
            ("ts", Arc::new(Date32Array::from(ts)) as ArrayRef),
            ("open", nums.clone()),
            ("high", nums.clone()),
            ("low", nums.clone()),
            ("close", nums.clone()),
            ("volume", nums),
        ])
        .unwrap();
        let f = fs::File::create(root.0.join(file)).unwrap();
        let mut writer = StreamWriter::try_new(f, &batch.schema()).unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
    }
    state.data.update_registry(|reg|{
 reg.sources.insert("daily".into(),serde_json::from_value(json!({"name":"Demo","market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"raw","path":root.0,"adapter":adapter}))?);
 Ok(())}).unwrap();
    let crop = |data: &DataManager| {
        data.panel(
            "daily",
            &UniverseSel::Symbols(vec!["US:ANT".into()]),
            Some(&dates[70].to_string()),
            Some(&dates[78].to_string()),
            &[],
        )
        .unwrap()
    };
    let cold = crop(&state.data);
    assert_eq!(cold.n_dates(), 9);
    let key = cold
        .segment(0)
        .expect("cold projection lost identity")
        .segment_id
        .clone();
    assert!(Arc::ptr_eq(&cold, &crop(&state.data)));
    let catalog = state.data.segment_index("daily").unwrap();
    assert_eq!(key, catalog.items["US:ANT"].segment_id);
    let restarted = DataManager::open(state.data.registry_path()).unwrap();
    for view in [crop(&state.data), crop(&restarted)] {
        assert_eq!(view.segment(0).unwrap().segment_id, key);
        assert_eq!(view.close, vec![5.; 9]);
        assert!(view.member.iter().all(|&v| v));
        assert_eq!(
            qb_dsl::eval(&view, &format!("ref_segment('{key}',close)")).unwrap(),
            view.close
        );
    }
    let p = state
        .data
        .panel(
            "daily",
            &UniverseSel::Symbols(vec!["US:ANT".into()]),
            None,
            None,
            &[],
        )
        .unwrap();
    let mut adjusted = (*p).clone();
    adjusted.price_adjusted = true;
    assert!(
        adjusted
            .check_adjustment()
            .unwrap_err()
            .to_string()
            .contains("adjustment_unverifiable")
    );
    adjusted.segments.segment_adjusted = true;
    adjusted.check_adjustment().unwrap();
    assert_eq!(p.n_symbols(), 2);
    assert_eq!(p.n_dates(), 89);
    assert_eq!(p.symbol_candles("US:ANT").unwrap().len(), 22);
    let old = p
        .segments
        .items
        .values()
        .find(|s| s.start == dates[0])
        .unwrap();
    assert_eq!(old.exit.as_ref().unwrap().day, dates[66]);
    let literal = qb_dsl::eval(&p, "ref('US:ANT',close)").unwrap();
    assert_eq!((literal[0], literal[67 * 2]), (100., 5.));
    let pinned = qb_dsl::eval(&p, &format!("ref_segment('{}',close)", old.segment_id)).unwrap();
    assert_eq!(pinned[0], 100.);
    assert!(pinned[67 * 2].is_nan());
    let ma = qb_dsl::eval(&p, "ts_mean(ref('US:ANT',close),60)").unwrap();
    assert!(ma[67 * 2..].iter().all(|v| v.is_nan()));
    let ema = qb_dsl::eval(&p, "ts_ema(ref('US:ANT', close) + 1,3)").unwrap();
    assert_eq!(ema[69 * 2], 6.);
    let ext = state
        .data
        .panel(
            "daily",
            &UniverseSel::Symbols(vec!["US:SPY".into()]),
            None,
            None,
            &[old.segment_id.clone()],
        )
        .unwrap();
    let mut scoped = (*ext).clone();
    scoped.price_adjusted = true;
    scoped.check_adjustment().unwrap();
    assert!(
        scoped
            .check_adjustment_for(&[old.segment_id.clone()], 0..3)
            .is_err()
    );
    scoped
        .check_adjustment_for(&["US:ANT".into()], 67..89)
        .unwrap();
    let values = qb_dsl::eval(&ext, &format!("ref_segment('{}',close)", old.segment_id)).unwrap();
    assert_eq!(values[0], 100.);
    assert!(values[67 * ext.n_symbols()].is_nan());
    let idx = state.data.segment_index("daily").unwrap();
    assert_eq!(idx.items.len(), 3);
    for (start, end, expected) in [
        (Some(dates[67].to_string()), None, &idx.items["US:ANT"]),
        (None, Some(dates[2].to_string()), old),
    ] {
        let cropped = state
            .data
            .panel(
                "daily",
                &UniverseSel::Symbols(vec!["US:ANT".into()]),
                start.as_deref(),
                end.as_deref(),
                &[],
            )
            .unwrap();
        assert_eq!(cropped.n_symbols(), 1);
        assert_eq!(
            cropped.segment(0).map(|s| &s.segment_id),
            Some(&expected.segment_id)
        );
        let mut adjusted = (*cropped).clone();
        adjusted.price_adjusted = true;
        assert_eq!(adjusted.check_adjustment().is_err(), start.is_none());
    }
    let same = state.data.segment_index("daily").unwrap();
    assert!(Arc::ptr_eq(&same, &idx));
    state.data.clear_read_cache().unwrap();
    let refreshed = state.data.segment_index("daily").unwrap();
    assert!(!Arc::ptr_eq(&idx, &refreshed));
    assert_eq!(idx.snapshot, refreshed.snapshot);
    assert_eq!(
        idx.items["US:ANT"].segment_id,
        refreshed.items["US:ANT"].segment_id
    );
    let q = segments::QueryArgs::default();
    let Json(search) = segments::search(
        State(state.clone()),
        AxPath("daily".into()),
        Query(serde_json::from_value(json!({"q":"ANT"})).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(search["items"].as_array().unwrap().len(), 2);
    assert_eq!(search["default_segment_id"], idx.items["US:ANT"].segment_id);
    let Json(chart) = segments::chart(
        State(state.clone()),
        AxPath(("daily".into(), old.segment_id.clone())),
        Query(q),
    )
    .await
    .unwrap();
    assert_eq!(chart["candles"].as_array().unwrap().len(), 3);
    let Json(page) = segments::search(
        State(state.clone()),
        AxPath("daily".into()),
        Query(serde_json::from_value(json!({"q":"ANT","limit":1})).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(page["items"][0]["matched_symbol"], "US:ANT");
    assert_eq!(page["items"][0]["frequencies"], json!(["1d", "1w"]));
    let stale = segments::search(
        State(state.clone()),
        AxPath("daily".into()),
        Query(
            serde_json::from_value(json!({"q":"SPY","limit":1,"cursor":page["next_cursor"]}))
                .unwrap(),
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(stale.0, StatusCode::CONFLICT);
    let Json(gaps) = segments::gaps(
        State(state.clone()),
        AxPath("daily".into()),
        Query(serde_json::from_value(json!({"symbol":"US:ANT"})).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(gaps["gaps"][0]["missing_sessions"], 64);
    let entry = state.data.source_entry("daily").unwrap();
    state
        .data
        .update_registry(|reg| {
            reg.sources.remove("daily");
            Ok(())
        })
        .unwrap();
    state
        .data
        .update_registry(|reg| {
            reg.sources.insert("daily".into(), entry);
            Ok(())
        })
        .unwrap();
    let registered = state.data.segment_index("daily").unwrap();
    assert_ne!(
        registered.items["US:ANT"].segment_id,
        idx.items["US:ANT"].segment_id
    );
    assert_ne!(registered.snapshot, idx.snapshot);
}

#[test]
fn fixed_reference_survives_rename_and_reuse() {
    use qb_data::segments::{Alias, Index};
    let days: Vec<_> = NaiveDate::from_ymd_opt(2024, 1, 2)
        .unwrap()
        .iter_days()
        .filter(|d| qb_data::segments::session(*d))
        .take(6)
        .collect();
    let all = days.iter().copied().collect();
    let mut idx = Index::scan("daily", "US:NEW", &all, &all, &[], 63).unwrap();
    let seg = idx.items.get_mut("US:NEW").unwrap();
    let key = seg.segment_id.clone();
    seg.aliases = vec![
        Alias {
            symbol: "US:OLD".into(),
            start: days[0],
            end: days[2],
        },
        Alias {
            symbol: "US:NEW".into(),
            start: days[3],
            end: days[5],
        },
    ];
    idx.items.extend(
        Index::scan(
            "daily",
            "US:OLD",
            &all,
            &days[4..].iter().copied().collect(),
            &[],
            63,
        )
        .unwrap()
        .items,
    );
    let v = vec![
        1.,
        f64::NAN,
        2.,
        f64::NAN,
        3.,
        f64::NAN,
        4.,
        f64::NAN,
        5.,
        99.,
        6.,
        100.,
    ];
    let mut p = qb_data::MarketPanel::from_prices(
        days.iter().map(ToString::to_string).collect(),
        vec!["US:NEW".into(), "US:OLD".into()],
        v.clone(),
        v,
        vec![1.; 12],
        vec![true; 12],
    );
    p.segments = idx;
    let old = qb_dsl::eval(&p, "ref('US:OLD',close)").unwrap();
    assert!(old[6].is_nan());
    assert_eq!(old[8], 99.);
    for op in ["ts_mean", "ts_ema"] {
        let fixed = qb_dsl::eval(&p, &format!("{op}(ref_segment('{key}',close),3)")).unwrap();
        let local = qb_dsl::eval(&p, &format!("{op}(close,3)")).unwrap();
        assert_eq!(fixed[6], local[6], "{op}");
    }
}
