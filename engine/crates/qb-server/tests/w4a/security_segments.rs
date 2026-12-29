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
    // Without a directory of its own this would empty the user's cache.
    assert!(std::env::var_os("QB_READ_CACHE_DIR").is_some());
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

fn dated_fixture(kind: &str, shock: f64) -> (TestWorkspace, Arc<EngineState>) {
    dated_history(kind, shock, 20)
}

fn dated_history(kind: &str, shock: f64, length: usize) -> (TestWorkspace, Arc<EngineState>) {
    let (root, state) = TestWorkspace::open();
    let adapter = root.0.join("clock");
    fs::write(
        &adapter,
        r#"#!/bin/sh
while IFS= read -r request; do
 case "$request" in
 *'"op":"describe"'*) cat "$3/desc" ;;
 *'"op":"instruments"'*) cat "$3/list" ;;
 *'"op":"membership"'*) echo '{"ok":true,"result":[{"symbol":"US:OLD","start":"2024-04-01"}]}' ;;
 *'"op":"read"'*) echo '{"ok":true,"stream":true}'; cat "$3/bars" ;;
 *) exit 1 ;;
 esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    let days: Vec<_> = NaiveDate::from_ymd_opt(2024, 4, 1)
        .unwrap()
        .iter_days()
        .filter(|d| qb_data::segments::session(*d))
        .take(length)
        .collect();
    for (id, freq) in [("daily", "1d"), ("fine", "4h"), ("linked", "4h")] {
        let dir = root.0.join(id);
        fs::create_dir(&dir).unwrap();
        let mut names = vec![];
        let mut values = vec![];
        let mut times = vec![];
        for (i, d) in days.iter().enumerate() {
            for h in if freq == "1d" { vec![0] } else { vec![13, 17] } {
                names.push(if matches!(kind, "rename" | "reuse") {
                    match i {
                        0..=4 => "US:OLD",
                        5..=9 => "US:NEW",
                        _ => "US:NEXT",
                    }
                } else {
                    "US:ANT"
                });
                times.push(
                    d.and_hms_opt(h, if h == 0 { 0 } else { 30 }, 0)
                        .unwrap()
                        .and_utc()
                        .timestamp_millis(),
                );
                values.push(match i {
                    9 => 90.,
                    11 => 125.,
                    12 if h == 13 => 131.,
                    12.. => 5.,
                    3..=7 => shock,
                    _ => 100.,
                });
                if kind == "peer" {
                    names.push("US:SAFE");
                    values.push(38.);
                    times.push(*times.last().unwrap());
                }
                if kind == "reuse" && i >= 12 {
                    names.push("US:OLD");
                    values.push(999.);
                    times.push(*times.last().unwrap());
                }
            }
        }
        let nums = Arc::new(Float64Array::from(values)) as ArrayRef;
        let ts = if freq == "1d" {
            Arc::new(Date32Array::from_iter_values(
                times.iter().map(|ms| (*ms / 86_400_000) as i32),
            )) as ArrayRef
        } else {
            Arc::new(arrow_array::TimestampMillisecondArray::from(times).with_timezone("UTC"))
                as ArrayRef
        };
        let batch = RecordBatch::try_from_iter(vec![
            ("symbol", Arc::new(StringArray::from(names)) as ArrayRef),
            ("ts", ts),
            ("open", nums.clone()),
            ("high", nums.clone()),
            ("low", nums.clone()),
            ("close", nums.clone()),
            (
                "volume",
                Arc::new(Float64Array::from_value(1000., nums.len())) as ArrayRef,
            ),
        ])
        .unwrap();
        let mut writer =
            StreamWriter::try_new(fs::File::create(dir.join("bars")).unwrap(), &batch.schema())
                .unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
        let point = |i: usize, uuid: &str| json!({"symbol":"US:ANT","source":id,"alpaca_asset_id":uuid,"observed_at":format!("{}T22:00:00Z",days[i]),"known_at":format!("{}T22:00:00Z",days[i])});
        let a = point(2, "12345678-1234-4123-8123-123456789abc");
        let facts = match kind {
            "midpoint" | "adjacent" => {
                let a = if kind == "adjacent" {
                    point(6, "12345678-1234-4123-8123-123456789abc")
                } else {
                    a
                };
                let mut b = point(7, "12345678-1234-4123-8123-123456789abd");
                for k in ["known_at", "observed_at"] {
                    b[k] = json!(format!("{}T17:30:00Z", days[7]));
                }
                json!([a, b])
            }
            "late_confirm" => json!([a, point(7, "12345678-1234-4123-8123-123456789abd"),
                {"event":"security_change","valid_from":days[6],"known_at":format!("{}T17:00:00Z",days[37])}]),
            "points" | "peer" => json!([a, point(7, "12345678-1234-4123-8123-123456789abd")]),
            "prefix" => json!([a]),
            "straddle" => {
                json!([{"event":"security_change","valid_from":"2024-04-16T18:30:00Z","known_at":"2024-04-17T16:45:00Z"}])
            }
            "revoked" => {
                let mut b = point(7, "12345678-1234-4123-8123-123456789abd");
                b["revoked"] = json!(true);
                json!([a, b])
            }
            _ => {
                json!([{"event":"security_change","valid_from":days[12],"known_at":"2024-04-17T17:30:00Z"}])
            }
        };
        let listing = if matches!(kind, "rename" | "reuse") {
            json!([{"symbol":"US:OLD","start":days[0],"end":if kind=="reuse"{days[19]}else{days[4]},"identity_evidence":if kind=="reuse"{facts}else{json!([])}},{"symbol":"US:NEW","start":days[5],"end":days[9],"identity_evidence":[{"event":"rename","valid_from":days[5],"known_at":"2024-03-01","previous_symbol":"US:OLD"}]},{"symbol":"US:NEXT","start":days[10],"end":days[19],"identity_evidence":[{"event":"rename","valid_from":days[10],"known_at":"2024-03-01","previous_symbol":"US:NEW"}]}])
        } else {
            let mut listing = json!([{"symbol":"US:ANT","start":days[0],"end":days[length-1],"identity_evidence":facts}]);
            if kind == "peer" {
                listing
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"symbol":"US:SAFE","start":days[0],"end":days[19]}));
            }
            listing
        };
        fs::write(
            dir.join("list"),
            format!("{}\n", json!({"ok":true,"result":listing})),
        )
        .unwrap();
        fs::write(dir.join("desc"),format!("{}\n",json!({"ok":true,"result":{"market":"US","frequency":freq,"timezone":"UTC","currency":"USD","adjustment":"raw","natural_order":"by_time","fields":["open","high","low","close","volume"]}}))).unwrap();
        state.data.update_registry(|r|{let mut entry=json!({"name":"Fixture","market":"US","frequency":freq,"timezone":"UTC","currency":"USD","adjustment":"raw","path":dir,"adapter":adapter});
 if id=="linked"{entry["segment_daily_source"]=json!("daily");}
 r.sources.insert(id.into(),serde_json::from_value(entry)?);Ok(())}).unwrap();
    }
    if kind == "reuse" {
        state
            .data
            .update_registry(|r| {
                r.universes.insert(
                    "pit".into(),
                    serde_json::from_value(
                        json!({"type":"membership","market":"US","source":"daily"}),
                    )?,
                );
                Ok(())
            })
            .unwrap();
    }
    (root, state)
}

fn scheduled(
    p: &MarketPanel,
    s: usize,
    account: bool,
    signal: usize,
) -> qb_backtest::BacktestOutput {
    scheduled_weight(p, s, account, signal, 0.5)
}

fn scheduled_weight(
    p: &MarketPanel,
    s: usize,
    account: bool,
    signal: usize,
    weight: f64,
) -> qb_backtest::BacktestOutput {
    let mut execution = ExecutionConfig::preset("US");
    execution.boundary_rules = Some(2);
    execution.commission_bps = 10.;
    execution.slippage_bps = 0.;
    execution.spread_bps = 0.;
    if account {
        execution.account = Some(qb_schema::AccountConfig {
            initial_capital: 10000.,
            initial_margin_rate: None,
            maintenance_margin_rate: None,
        });
    }
    let ctx = qb_backtest::RunContext {
        window: qb_schema::RunWindow {
            in_sample: [p.bar_label(0), p.bar_label(p.n_dates() - 1)],
            ..Default::default()
        },
        benchmark: p.symbols[s].clone(),
        execution,
        cost_sensitivity_bps: vec![],
    };
    let mut schedule = vec![false; p.n_dates()];
    schedule[signal] = true;
    let mut weights = vec![0.; p.close.len()];
    weights[p.idx(signal, s)] = weight;
    qb_backtest::run_from_weights_scheduled(
        p,
        &weights,
        Some(&schedule),
        &[],
        &preview_fixture(&panel()).summary.spec,
        &ctx,
        "fixture",
        0,
        vec![],
        None,
    )
    .unwrap()
}

#[test]
fn r4_weekly_native_exit() {
    let (_root, st) = dated_fixture("change", 100.);
    let p = st
        .data
        .factor_panel_at(
            "daily",
            &UniverseSel::Symbols(vec!["US:ANT".into()]),
            None,
            None,
            &[],
            &[],
            Some(Timeframe::W1),
        )
        .unwrap();
    let old = (0..p.n_symbols())
        .find(|&s| p.segment(s).unwrap().exit.is_some())
        .unwrap();
    assert_eq!(p.close[p.idx(2, old)], 125.);
    for account in [false, true] {
        let out = scheduled(&p, old, account, 0);
        assert_eq!(out.trades.len(), 2);
        let exit = &out.trades[1];
        assert_eq!(exit.price, 125.);
        assert_eq!(json!(exit.side), "sell");
        assert_eq!(exit.reason, "data_end_liquidation");
        assert_eq!(out.trades[0].segment.as_ref().unwrap().stale_sessions, 0);
        assert_eq!(exit.date, "2024-04-17");
        assert_eq!(p.fill_label(2, old, false), p.bar_label(2));
        assert_eq!(p.segment_fill(2, old, 0., false).unwrap().stale_sessions, 0);
        let m = exit.segment.as_ref().unwrap();
        assert_eq!(m.price_date, "2024-04-16");
        assert_eq!(m.stale_sessions, 1);
        assert!(m.fee > 0.);
        assert!(out.equity_curve.last().unwrap().equity > 1.05);
    }
}

#[test]
fn r4_intraday_publication() {
    let (_root, st) = dated_fixture("change", 100.);
    for id in ["fine", "linked"] {
        let p = st
            .data
            .panel(
                id,
                &UniverseSel::Symbols(vec!["US:ANT".into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        let old = (0..p.n_symbols())
            .find(|&s| p.segment(s).unwrap().exit.is_some())
            .unwrap();
        assert_eq!(p.close[p.idx(24, old)], 131., "{id}");
        assert!(p.close[p.idx(25, old)].is_nan());
        assert!(p.is_member(24, old));
        assert!(!p.is_member(25, old));
        let new = p.resolve_symbol_at("US:ANT", 25).unwrap();
        assert_ne!(old, new);
        assert!(!p.is_member(24, new));
        let mean = qb_dsl::eval(&p, "ts_mean(ref('US:ANT',close),2)").unwrap();
        assert_eq!(mean[p.idx(24, old)], 128.);
        assert!(mean[p.idx(25, new)].is_nan());
        for account in [false, true] {
            let out = scheduled(&p, old, account, 0);
            assert_eq!(out.trades[1].price, 131.);
            assert_eq!(out.trades[1].date, p.bar_label(25));
            assert_eq!(
                out.trades[1].segment.as_ref().unwrap().price_date,
                p.bar_label(24)
            );
            assert!(scheduled(&p, old, account, 24).trades.is_empty());
        }
    }
}

#[tokio::test]
async fn r4_points_reset_at_knowledge() {
    for kind in ["prefix", "revoked", "points"] {
        for shock in [100., 5000.] {
            let (_root, st) = dated_fixture(kind, shock);
            let p = st
                .data
                .panel(
                    "daily",
                    &UniverseSel::Symbols(vec!["US:ANT".into()]),
                    None,
                    None,
                    &[],
                )
                .unwrap();
            let values = qb_dsl::eval(&p, "ts_mean(ref('US:ANT', close),3)").unwrap();
            assert_eq!(
                values[p.idx(7, p.resolve_symbol_at("US:ANT", 7).unwrap())],
                shock
            );
            if kind != "points" {
                assert_eq!(p.n_symbols(), 1);
            } else {
                assert!(
                    p.segments
                        .gaps
                        .iter()
                        .any(|g| g["reason"] == "boundary_unknown")
                );
                assert!(values[8 * p.n_symbols()].is_nan());
                assert_eq!(values[10 * p.n_symbols()], (100. + 90. + 100.) / 3.);
                let old = p.resolve_symbol_at("US:ANT", 7).unwrap();
                let Json(chart) = segments::chart(
                    State(st.clone()),
                    AxPath(("daily".into(), p.segment(old).unwrap().segment_id.clone())),
                    Query(serde_json::from_value(json!({})).unwrap()),
                )
                .await
                .unwrap();
                assert_eq!(chart["candles"].as_array().unwrap().len(), 3);
                assert!(p.segment(old).unwrap().exit.is_none());
                assert_ne!(old, p.resolve_symbol_at("US:ANT", 8).unwrap());
                for account in [false, true] {
                    assert!(scheduled(&p, old, account, 7).trades.is_empty());
                }
            }
        }
    }
}
#[test]
fn r4_rename_pending() {
    let (_root, st) = dated_fixture("rename", 100.);
    for sym in ["US:OLD", "US:NEXT"] {
        let p = st
            .data
            .panel(
                "daily",
                &UniverseSel::Symbols(vec![sym.into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        assert_eq!(p.n_symbols(), 1);
        assert_eq!(p.symbol_candles(sym).unwrap().len(), 20);
        let key = &p.segment(0).unwrap().segment_id;
        assert_eq!(
            qb_dsl::eval(&p, &format!("ts_mean(ref_segment('{key}',close),3)")).unwrap()[5],
            100.
        );
        for account in [false, true] {
            let out = scheduled(&p, 0, account, 4);
            assert_eq!(out.trades[0].symbol, "US:NEW");
        }
    }
}

#[test]
fn r4_chain_reuse_member() {
    let (_root, st) = dated_fixture("reuse", 100.);
    let p = st
        .data
        .panel(
            "daily",
            &UniverseSel::Registered("pit".into()),
            None,
            None,
            &[],
        )
        .unwrap();
    let s = p.resolve_symbol_at("US:OLD", 0).unwrap();
    let other = p.resolve_symbol_at("US:OLD", 12).unwrap();
    assert_ne!(s, other);
    assert!(p.is_member(12, s));
    assert!(!p.is_member(12, other));
    let key = &p.segment(s).unwrap().segment_id;
    let fixed = qb_dsl::eval(&p, &format!("ref_segment('{key}',close)")).unwrap();
    let literal = qb_dsl::eval(&p, "ref('US:OLD',close)").unwrap();
    assert_eq!(fixed[p.idx(12, s)], 5.);
    assert_eq!(literal[p.idx(12, s)], 999.);
    for account in [false, true] {
        for (signal, alias) in [(4, "US:NEW"), (9, "US:NEXT")] {
            let out = scheduled(&p, s, account, signal);
            assert_eq!(out.trades[0].symbol, alias);
            assert_eq!(&out.trades[0].segment.as_ref().unwrap().segment_id, key);
        }
    }
}

#[test]
fn r4_peer_and_disputed_returns() {
    let (_root, st) = dated_fixture("peer", 5000.);
    for id in ["daily", "fine", "linked"] {
        let p = st
            .data
            .panel(
                id,
                &UniverseSel::Symbols(vec!["US:ANT".into(), "US:SAFE".into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        let cut = if id == "daily" { 8 } else { 16 };
        let old = p.resolve_symbol_at("US:ANT", cut - 1).unwrap();
        let new = p.resolve_symbol_at("US:ANT", cut).unwrap();
        assert_ne!(old, new);
        let peer = p.resolve_symbol_at("US:SAFE", cut).unwrap();
        assert_eq!(p.resolve_symbol_at("US:SAFE", 0), Some(peer));
        assert!(p.open_to_next_open_ret[p.idx(cut - 1, old)].is_nan());
        assert!(p.ret[p.idx(cut, new)].is_nan());
        let m = qb_dsl::eval(&p, "ts_mean(close,3)").unwrap();
        assert_eq!(m[p.idx(cut, peer)], 38.);
        assert!(m[p.idx(cut, new)].is_nan());
        let mut adjusted = (*p).clone();
        adjusted.price_adjusted = true;
        adjusted
            .check_adjustment_for(&[], cut..p.n_dates())
            .unwrap();
        assert!(adjusted.check_adjustment_for(&[], 0..cut).is_err());
        if id == "daily" {
            for account in [false, true] {
                let held = scheduled(&p, old, account, 0);
                assert_eq!(held.trades.len(), 1);
                assert_eq!(
                    held.trades[0].segment.as_ref().unwrap().segment_id,
                    p.segment(old).unwrap().segment_id
                );
            }
        }
    }
}

#[test]
fn r4_straddling_bar_is_ambiguous() {
    let (_root, st) = dated_fixture("straddle", 100.);
    for id in ["fine", "linked"] {
        let p = st
            .data
            .panel(
                id,
                &UniverseSel::Symbols(vec!["US:ANT".into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        let old = p.resolve_symbol_at("US:ANT", 23).unwrap();
        assert_eq!(p.resolve_symbol_at("US:ANT", 24), None);
        assert_ne!(p.resolve_symbol_at("US:ANT", 25), Some(old));
        for account in [false, true] {
            let out = scheduled(&p, old, account, 0);
            assert_eq!(out.trades[1].price, 125.);
            assert_eq!(out.trades[1].date, p.bar_label(25));
        }
    }
}

#[test]
fn r5_continuous_dispute_clock() {
    let run = |kind: &str, count: usize| {
        let (_root, st) = dated_history(kind, 120., count);
        st.data
            .panel(
                "daily",
                &UniverseSel::Symbols(vec!["US:ANT".into()]),
                None,
                None,
                &[],
            )
            .unwrap()
    };
    let prefix = run("prefix", 8);
    let freeze = run("points", 71);
    let full = run("points", 78);
    let confirmed = run("late_confirm", 78);
    for account in [false, true] {
        for weight in [0.5, -0.5] {
            let simulate = |p: &MarketPanel| {
                scheduled_weight(
                    p,
                    p.resolve_symbol_at("US:ANT", 0).unwrap(),
                    account,
                    0,
                    weight,
                )
            };
            let original = simulate(&prefix);
            let pending = simulate(&freeze);
            assert_eq!(pending.trades.len(), 1);
            let audit = pending
                .execution_limitations
                .iter()
                .find(|m| m.contains("segment_identity_disputed"))
                .expect("freeze reason");
            assert!(audit.contains(&full.bar_label(2)) && audit.contains("100"));
            assert!(
                pending.equity_curve[8..]
                    .iter()
                    .all(|p| p.gross_exposure > 0.)
            );
            assert!(
                (pending.equity_curve[8].equity - pending.equity_curve[1].equity).abs() < 1e-12,
                "{account} {weight} {:?} {:?}",
                pending.equity_curve[8],
                pending.equity_curve[1]
            );
            for (p, day, reason) in [
                (&full, 71, "segment_gap_liquidation"),
                (&confirmed, 37, "data_end_liquidation"),
            ] {
                let out = simulate(p);
                assert_eq!(out.trades.len(), 2);
                assert_eq!(
                    serde_json::to_vec(&original.trades).unwrap(),
                    serde_json::to_vec(&out.trades[..1]).unwrap()
                );
                assert_eq!(
                    serde_json::to_vec(&original.equity_curve).unwrap(),
                    serde_json::to_vec(&out.equity_curve[..8]).unwrap()
                );
                let exit = &out.trades[1];
                assert_eq!(exit.price, 100.);
                assert_eq!(exit.reason, reason);
                assert_eq!(exit.date, p.bar_label(day));
                assert_eq!(exit.weight_after, 0.);
                let m = exit.segment.as_ref().unwrap();
                assert_eq!(m.price_date, p.bar_label(2));
                assert_eq!(m.stale_sessions, day - 2);
                assert!(m.fee > 0.);
                assert_eq!(json!(exit.side), if weight > 0. { "sell" } else { "buy" });
                if day == 71 {
                    assert_eq!(m.missing_streak, 64);
                }
                assert!(out.equity_curve[day].equity < out.equity_curve[day - 1].equity);
                assert!(
                    out.equity_curve[day..]
                        .iter()
                        .all(|pt| pt.gross_exposure == 0.)
                );
                assert!(
                    out.equity_curve[day..]
                        .iter()
                        .all(|pt| pt.equity == out.equity_curve[day].equity)
                );
            }
        }
    }
}

#[test]
fn r5_classic_reference_matches_independent_prefix() {
    let (_root, st) = dated_fixture("peer", 5000.);
    let p = st
        .data
        .panel(
            "daily",
            &UniverseSel::Symbols(vec!["US:ANT".into(), "US:SAFE".into()]),
            None,
            None,
            &[],
        )
        .unwrap();
    let peer = p.resolve_symbol_at("US:SAFE", 8).unwrap();
    let fresh = MarketPanel::from_prices(
        (8..11).map(|i| p.bar_label(i)).collect(),
        vec!["US:ANT".into()],
        vec![100., 90., 100.],
        vec![100., 90., 100.],
        vec![1.; 3],
        vec![true; 3],
    );
    for expr in [
        "ts_corr(close,close,3,'qlib')",
        "ts_corr(close,close,3)",
        "ts_mean(close,3,'qlib')",
        "ts_mean(close,3)",
        "ts_argmax(close,3,'qlib')",
        "ts_argmin(close,3,'first')",
        "ts_slope(close,3)",
        "ts_slope(close,3,'full')",
        "ts_resi(close,3)",
        "ts_rsquare(close,3)",
        "ts_quantile(close,3,0.25)",
        "ts_rank(close,3,'qlib')",
        "ts_std(close,3,'qlib')",
        "ts_sum(close,3,'qlib')",
    ] {
        let actual = qb_dsl::eval(&p, &expr.replace("close", "ref('US:ANT',close)")).unwrap();
        let expected = qb_dsl::eval(&fresh, expr).unwrap();
        for (i, want) in expected.into_iter().enumerate() {
            let got = actual[p.idx(i + 8, peer)];
            assert!(
                (got.is_nan() && want.is_nan()) || (got - want).abs() < 1e-9,
                "{expr} {i} {got} vs {want}"
            );
        }
    }
}

fn point_source(
    first: &str,
    second: &str,
    stop: usize,
    extra: Option<&str>,
) -> (TestWorkspace, Arc<EngineState>) {
    let (root, st) = TestWorkspace::open();
    let path = root.0.join("bars");
    fs::create_dir(&path).unwrap();
    let dates = NaiveDate::from_ymd_opt(
        2024,
        if first.starts_with("2024-07") { 7 } else { 1 },
        if first.starts_with("2024-07") { 1 } else { 2 },
    )
    .unwrap()
    .iter_days()
    .filter(|d| qb_data::segments::session(*d))
    .take(82);
    let mut csv = "symbol,ts,open,high,low,close,volume\n".to_owned();
    for (i, d) in dates.enumerate() {
        if (stop == 9 && (i < 8 || i >= 74)) || (stop != 9 && i < stop) {
            let p = match i {
                0 | 1 => 100,
                2 => 120,
                3..=7 => 170,
                _ => 5,
            };
            csv += &format!("US:ANT,{d},{p},{p},{p},{p},1000\n");
        }
        csv += &format!("US:SAFE,{d},41,41,41,41,1000\n");
    }
    fs::write(path.join("bars.csv"), csv).unwrap();
    let mut facts = String::new();
    for (at, id) in extra
        .into_iter()
        .chain([first, second])
        .map(|at| (at, if at == second { "abd" } else { "abc" }))
    {
        let row = json!({"symbol":"US:ANT","source":"daily","origin":"alpaca:/v2/assets","observed_at":at,"known_at":at,"alpaca_asset_id":format!("12345678-1234-4123-8123-123456789{id}")});
        facts += &format!("{row}\n");
    }
    fs::write(path.join("identity_observations.v1.jsonl"), facts).unwrap();
    st.data.update_registry(|r|{
        r.sources.insert("daily".into(),serde_json::from_value(json!({"name":"daily","market":"US","frequency":"1d","timezone":"America/New_York","currency":"USD","adjustment":"raw","path":path,"adapter":"standard","layout":"long","gap_threshold_sessions":63}))?);Ok(())
    }).unwrap();
    (root, st)
}

#[tokio::test]
async fn r6_point_times() {
    for (a, b, anchor, exit, freeze) in [
        (13, 22, 1, 71, 8),
        (16, 22, 1, 71, 8),
        (13, 13, 1, 70, 7),
        (16, 16, 1, 71, 7),
        (22, 16, 2, 71, 7),
        (22, 22, 2, 71, 8),
    ] {
        let (_root, st) = point_source(
            &format!("2024-01-04T{a}:00:00Z"),
            &format!("2024-01-11T{b}:00:00Z"),
            82,
            Some("2024-01-04T12:00:00Z"),
        );
        let Json(api) = segments::search(
            State(st.clone()),
            AxPath("daily".into()),
            Query(serde_json::from_value(json!({"q":"SAFE"})).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(api["items"].as_array().unwrap().len(), 1);
        let p = st
            .data
            .panel(
                "daily",
                &UniverseSel::Symbols(vec!["US:ANT".into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        let old = p.resolve_symbol_at("US:ANT", 0).unwrap();
        assert!(
            !p.segments
                .gaps
                .iter()
                .any(|g| g["hint"] == "security_change")
        );
        let seg = p.segment(old).unwrap();
        assert_eq!(seg.dispute.as_ref().unwrap().day, p.bar_date(freeze));
        for account in [false, true] {
            let out = scheduled(&p, old, account, 0);
            assert_eq!(out.trades.len(), 2);
            let trade = &out.trades[1];
            assert_eq!(trade.date, p.bar_label(exit));
            assert_eq!(trade.price, if anchor == 1 { 100. } else { 120. });
            assert_eq!(trade.reason, "segment_gap_liquidation");
            let audit = trade.segment.as_ref().unwrap();
            assert_eq!(audit.price_date, p.bar_label(anchor));
            assert_eq!(audit.missing_streak, 64);
            assert!(audit.fee > 0.);
            assert!(
                (out.equity_curve[freeze].equity - out.equity_curve[freeze + 1].equity).abs()
                    < 1e-12
            );
            // Next-open weights drift on gross returns, while the account books a fixed entry fee.
            let expected = if anchor == 2 {
                1.0995
            } else if account {
                0.9995
            } else {
                1.0995 / 1.1
            };
            assert!(
                (out.equity_curve[freeze].equity - expected).abs() < 1e-12,
                "{a} {b} {account} {:?}",
                out.equity_curve[freeze]
            );
            assert!(scheduled(&p, old, account, freeze - 1).trades.is_empty());
        }
    }
}

#[test]
fn r6_tail_without_recovery() {
    for account in [false, true] {
        let mut previous = None;
        for count in [8, 9, 82] {
            let (_root, st) =
                point_source("2024-01-04T22:00:00Z", "2024-01-11T22:00:00Z", count, None);
            let p = st
                .data
                .panel(
                    "daily",
                    &UniverseSel::Symbols(vec!["US:ANT".into(), "US:SAFE".into()]),
                    None,
                    None,
                    &[],
                )
                .unwrap();
            assert!(p.resolve_symbol_at("US:SAFE", 71).is_some());
            let s = p.resolve_symbol_at("US:ANT", 0).unwrap();
            let out = scheduled(&p, s, account, 0);
            assert_eq!(out.trades.len(), 2);
            let t = &out.trades[1];
            assert_eq!(t.price, 120.);
            assert_eq!(t.date, p.bar_label(71));
            assert_eq!(t.segment.as_ref().unwrap().stale_sessions, 69);
            assert!(t.segment.as_ref().unwrap().fee > 0.);
            let ledger = serde_json::to_vec(&(
                &out.trades,
                out.equity_curve
                    .iter()
                    .map(|p| p.equity)
                    .collect::<Vec<_>>(),
            ))
            .unwrap();
            if let Some(old) = previous {
                assert_eq!(old, ledger);
            }
            previous = Some(ledger);
        }
    }
}

#[test]
fn r6_intraday_freeze() {
    let (_root, st) = dated_history("midpoint", 120., 78);
    let (_prefix_root, before) = dated_history("prefix", 120., 8);
    for id in ["fine", "linked"] {
        let p = st
            .data
            .panel(
                id,
                &UniverseSel::Symbols(vec!["US:ANT".into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        let old = p.resolve_symbol_at("US:ANT", 0).unwrap();
        assert_eq!(p.resolve_symbol_at("US:ANT", 14), Some(old));
        assert_ne!(p.resolve_symbol_at("US:ANT", 15), Some(old));
        for account in [false, true] {
            let out = scheduled(&p, old, account, 0);
            let prefix = before
                .data
                .panel(
                    id,
                    &UniverseSel::Symbols(vec!["US:ANT".into()]),
                    None,
                    None,
                    &[],
                )
                .unwrap();
            let original = scheduled(&prefix, 0, account, 0);
            assert_eq!(
                serde_json::to_vec(&original.trades[..1]).unwrap(),
                serde_json::to_vec(&out.trades[..1]).unwrap()
            );
            assert_eq!(
                serde_json::to_vec(&original.equity_curve[..15]).unwrap(),
                serde_json::to_vec(&out.equity_curve[..15]).unwrap()
            );
            assert!(out.equity_curve[14].equity > 1.05);
            assert!((out.equity_curve[15].equity - 0.9995).abs() < 1e-10);
            assert_eq!(out.trades[1].date, p.bar_label(143));
            assert_eq!(out.trades[1].price, 100.);
            assert!(scheduled(&p, old, account, 14).trades.is_empty());
        }
    }
}

#[test]
fn r6_half_day_and_missing_anchor() {
    for (hour, price) in [(16, 100.), (17, 120.)] {
        let (_root, st) = point_source(
            &format!("2024-07-03T{hour}:00:00Z"),
            "2024-07-11T22:00:00Z",
            82,
            None,
        );
        let idx = st.data.segment_index("daily").unwrap();
        let d = idx.items.values().find_map(|s| s.dispute.as_ref()).unwrap();
        assert_eq!(d.price, Some(price));
    }
    let (_root, st) = point_source("2024-01-02T13:00:00Z", "2024-01-11T16:00:00Z", 82, None);
    let load = |sym: &str| {
        st.data.panel(
            "daily",
            &UniverseSel::Symbols(vec![sym.to_string()]),
            None,
            None,
            &[],
        )
    };
    assert_eq!(load("US:SAFE").unwrap().close[0], 41.);
    assert!(
        load("US:ANT")
            .err()
            .unwrap()
            .to_string()
            .contains("identity_conflict")
    );
}

#[tokio::test]
async fn r7_adjacent_points() {
    for (hour, exit) in [(13, 70), (16, 71)] {
        for mode in ["distinct", "repeat", "same", "revoked"] {
            let (root, st) = point_source(
                "2024-01-10T22:00:00Z",
                &format!("2024-01-11T{hour}:00:00Z"),
                82,
                (mode == "repeat").then_some("2024-01-04T22:00:00Z"),
            );
            let path = root.0.join("bars");
            let bars = path.join("bars.csv");
            fs::write(
                &bars,
                fs::read_to_string(&bars)
                    .unwrap()
                    .replace("2024-01-10,170,170,170,170", "2024-01-10,160,160,160,160"),
            )
            .unwrap();
            let facts = path.join("identity_observations.v1.jsonl");
            let text = fs::read_to_string(&facts).unwrap();
            match mode {
                "same" => fs::write(&facts, text.replace("789abd", "789abc")).unwrap(),
                "revoked" => fs::write(
                    &facts,
                    text.replace("789abd\"", "789abd\",\"revoked\":true"),
                )
                .unwrap(),
                _ => {}
            }
            let p = st
                .data
                .panel(
                    "daily",
                    &UniverseSel::Symbols(vec!["US:ANT".into()]),
                    None,
                    None,
                    &[],
                )
                .unwrap();
            let old = p.resolve_symbol_at("US:ANT", 6).unwrap();
            let new = p.resolve_symbol_at("US:ANT", 7).unwrap();
            let seg = p.segment(old).unwrap();
            if matches!(mode, "same" | "revoked") {
                assert_eq!(old, new);
                assert!(seg.dispute.is_none() && seg.exit.is_none());
                continue;
            }
            assert_ne!(old, new);
            let gap = p
                .segments
                .gaps
                .iter()
                .find(|g| g["reason"] == "boundary_unknown")
                .unwrap();
            assert!(gap["start"].is_null() && gap["end"].is_null());
            for (s, n) in [(old, 7), (new, 75)] {
                let Json(chart) = segments::chart(
                    State(st.clone()),
                    AxPath(("daily".into(), p.segment(s).unwrap().segment_id.clone())),
                    Query(serde_json::from_value(json!({})).unwrap()),
                )
                .await
                .unwrap();
                assert_eq!(chart["candles"].as_array().unwrap().len(), n);
            }
            let rolling = qb_dsl::eval(&p, "ts_mean(ref('US:ANT',close),3)").unwrap();
            assert!(rolling[p.idx(7, new)].is_nan() && rolling[p.idx(8, new)].is_nan());
            assert_eq!(rolling[p.idx(9, new)], 60.);
            let pinned =
                qb_dsl::eval(&p, &format!("ref_segment('{}',close)", seg.segment_id)).unwrap();
            assert_eq!(pinned[p.idx(6, old)], 160.);
            assert!(pinned[p.idx(7, new)].is_nan());
            for account in [false, true] {
                assert!(scheduled(&p, old, account, 6).trades.is_empty());
                let out = scheduled(&p, old, account, 0);
                assert_eq!(out.trades.len(), 2);
                let t = &out.trades[1];
                assert_eq!(t.date, p.bar_label(exit));
                assert_eq!(t.price, 160.);
                assert_eq!(t.reason, "segment_gap_liquidation");
                let audit = t.segment.as_ref().unwrap();
                assert_eq!(audit.missing_streak, 64);
                assert_eq!(audit.price_date, p.bar_label(6));
                assert!(audit.fee > 0.);
                assert_eq!(out.equity_curve[6].equity, out.equity_curve[7].equity);
            }
        }
    }
}

#[test]
fn r7_adjacent_linked_intraday() {
    let (_root, st) = dated_history("adjacent", 120., 78);
    for id in ["linked", "fine"] {
        let p = st
            .data
            .panel(
                id,
                &UniverseSel::Symbols(vec!["US:ANT".into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        let old = p.resolve_symbol_at("US:ANT", 14).unwrap();
        let new = p.resolve_symbol_at("US:ANT", 15).unwrap();
        assert_ne!(old, new);
        assert_eq!(p.resolve_symbol_at("US:ANT", 13), Some(old));
        let rolling = qb_dsl::eval(&p, "ts_mean(ref('US:ANT',close),2)").unwrap();
        assert!(rolling[p.idx(15, new)].is_nan());
        assert_eq!(rolling[p.idx(16, new)], 110.);
        for account in [false, true] {
            assert!(scheduled(&p, old, account, 14).trades.is_empty());
            let out = scheduled(&p, old, account, 0);
            assert_eq!(out.trades[1].price, 120.);
            assert_eq!(out.trades[1].date, p.bar_label(143));
        }
    }
}

#[test]
fn r7_adjacent_minutes() {
    let (root, st) = point_source("2024-01-10T22:00:00Z", "2024-01-11T18:30:00Z", 82, None);
    let path = root.0.join("minutes.csv");
    let mut csv = "symbol,ts,open,high,low,close,volume\n".to_owned();
    for day in NaiveDate::from_ymd_opt(2024, 1, 2)
        .unwrap()
        .iter_days()
        .filter(|d| qb_data::segments::session(*d))
        .take(10)
    {
        for i in 0..26 {
            let t = day.and_hms_opt(14, 30, 0).unwrap() + chrono::Duration::minutes(i * 15);
            let price = if t < NaiveDate::from_ymd_opt(2024, 1, 11)
                .unwrap()
                .and_hms_opt(18, 30, 0)
                .unwrap()
            {
                170
            } else {
                5
            };
            csv += &format!(
                "US:ANT,{}Z,{price},{price},{price},{price},1000\n",
                t.format("%FT%T")
            );
        }
    }
    fs::write(&path, csv).unwrap();
    st.data.update_registry(|r|{
        r.sources.insert("minutes".into(),serde_json::from_value(json!({"name":"minutes","market":"US","frequency":"15m","timezone":"America/New_York","currency":"USD","adjustment":"raw","path":path,"adapter":"standard","layout":"long","segment_daily_source":"daily"}))?);Ok(())
    }).unwrap();
    let p = st
        .data
        .factor_panel_at(
            "minutes",
            &UniverseSel::Symbols(vec!["US:ANT".into()]),
            None,
            None,
            &[],
            &[],
            Some(qb_schema::Timeframe::H4),
        )
        .unwrap();
    let old = p.resolve_symbol_at("US:ANT", 14).unwrap();
    let new = p.resolve_symbol_at("US:ANT", 15).unwrap();
    assert_ne!(old, new);
    let values = qb_dsl::eval(&p, "ref('US:ANT',close)").unwrap();
    assert_eq!(values[p.idx(14, old)], 170.);
    assert_eq!(values[p.idx(15, new)], 5.);
}

#[test]
fn r7_adjacent_tail_and_prefix() {
    let mut baseline = None;
    for mode in ["prefix", "continuous", "stopped"] {
        let (root, st) = point_source(
            "2024-01-10T22:00:00Z",
            "2024-01-11T16:00:00Z",
            if mode == "stopped" { 7 } else { 82 },
            None,
        );
        if mode == "prefix" {
            let file = root.0.join("bars/identity_observations.v1.jsonl");
            let contents = fs::read_to_string(&file).unwrap();
            fs::write(file, contents.lines().next().unwrap()).unwrap();
        }
        let p = st
            .data
            .panel(
                "daily",
                &UniverseSel::Symbols(vec!["US:ANT".into(), "US:SAFE".into()]),
                None,
                None,
                &[],
            )
            .unwrap();
        let old = p.resolve_symbol_at("US:ANT", 6).unwrap();
        assert!(p.resolve_symbol_at("US:SAFE", 71).is_some());
        let mut prefix = vec![];
        for account in [false, true] {
            let out = scheduled(&p, old, account, 0);
            prefix.push(serde_json::to_vec(&(&out.trades[..1], &out.equity_curve[..7])).unwrap());
            if mode != "prefix" {
                assert_eq!(out.trades.len(), 2);
                let t = &out.trades[1];
                assert_eq!(t.date, p.bar_label(71));
                assert_eq!(t.segment.as_ref().unwrap().price_date, p.bar_label(6));
                assert_eq!(t.reason, "segment_gap_liquidation");
            }
        }
        assert_eq!(&prefix, baseline.get_or_insert_with(|| prefix.clone()));
    }
}
