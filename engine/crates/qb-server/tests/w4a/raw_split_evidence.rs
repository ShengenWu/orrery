use super::*;
use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use std::os::unix::fs::PermissionsExt;

const WARMUP: &str = "2024-01-01";
const START: &str = "2024-01-02";
const END: &str = "2024-01-05";
const SYMBOL: &str = "US:SPY";

#[test]
fn raw_split_is_adjusted_without_changing_the_panel_hash() {
    raw_split_fixture(false,false);
}

#[test]
fn frozen_raw_split_preserves_the_warning_and_panel_hash() {
    raw_split_fixture(true,false);
}

#[test]
fn rework_short_run_is_causal() {
    raw_split_fixture(false,true);
}

fn raw_split_fixture(legacy: bool,fresh:bool) {
    let (workspace, mut state) = TestWorkspace::open();
    if !fresh { Arc::get_mut(&mut state).unwrap().data.use_legacy_segments(); }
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
            if [ -f "$3/list" ]; then /bin/cat "$3/list"; continue; fi
            printf '%s\n' '{"ok":true,"result":[{"symbol":"US:SPY","start":"2024-01-01","end":"2024-01-05"}]}' ;;
        *'"op":"read"'*)
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"symbols":null'*) if [ -f "$3/all" ]; then /bin/cat "$3/all"; else /bin/cat "$3/../none/bars.arrow"; fi ;;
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
        ("invalid", Some(vec![1.0, 0.0, -1.0, f64::NAN, 1.0])),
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
    for (fixture, adjustment, invalid) in [
        ("none", "raw", 0),
        ("split", "raw", 2),
        ("invalid", "raw", 3),
        ("ones", "raw", 0),
        ("split", "total_return", 0),
    ] {
        if legacy && (fixture != "split" || adjustment != "raw") {
            continue;
        }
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
            // Same Arrow stream on f2ee27e7, including its warmup row.
            assert_eq!(loaded.snapshot_hash().total_sha256,
                "ac6c87a5595809019b0cbe4d0953006d238a7ea7cafc081270c2427b468511e9");
            assert_eq!(loaded.snapshot_hash().symbol_sha256[SYMBOL],
                "a433cf3b6a43c380afb03e4d27beb24b439c258058caa3a626d1054c60c3063c");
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
            assert_eq!(loaded.splits_at(2), &[(2, 0, 2.0)]);
            assert_eq!(loaded.open[2] * 2.0, loaded.open[1]);
        }

        let run = state.execute_backtest(request.clone()).unwrap();
        if fresh {
            assert_eq!(run.execution.boundary_rules,Some(2));
            let ev=evidence::verified_evidence(&state.store,&run.run_id).unwrap();
            assert_eq!(ev.schema_version,2);
            let seg=ev.segmentation.unwrap();
            assert_eq!(seg["version"],2);
            let raw:Value=serde_json::from_str(&state.store.get_run_replay_json(&run.run_id).unwrap().unwrap()).unwrap();
            assert_eq!(raw["replay_inputs"]["segmentation"],seg);
            assert_eq!(seg["panel_digest"],ev.data_hash.total_sha256);
            assert_eq!(seg["gap_threshold_sessions"],63);
            let mut saved=run.clone();
            saved.run_id="long-trade-history".into();
            let trades:Vec<qb_schema::TradeRecord>=(0..5001).map(|i|serde_json::from_value(json!({
                "id":format!("t{i:05}"),"run_id":saved.run_id,"date":"2024-01-03","symbol":SYMBOL,
                "side":"buy","price":1.0,"weight_before":0.0,"weight_after":1.0,"weight_delta":1.0,
                "reason":"entry","segment":{"segment_id":"seg_test","price_date":"2024-01-03","source":run.source_id,
                "stale_sessions":0,"missing_streak":0,"fee":0.1}
            })).unwrap()).collect();
            state.store.save_run(&saved,&[],&trades).unwrap();
            let rows=state.store.read_trades(&saved.run_id).unwrap().unwrap();
            assert_eq!(rows.len(),5001);
            assert_eq!(rows[5000].segment.as_ref().unwrap().segment_id,"seg_test");
            let previous=state.data.segment_index("daily").unwrap();
            let mut entry=state.data.source_entry("daily").unwrap();
            entry.adapter_args.insert("gap_threshold_sessions".into(),63_i64.into());
            state.data.update_registry(|reg|{reg.sources.remove("daily");Ok(())}).unwrap();
            state.data.update_registry(|reg|{reg.sources.insert("daily".into(),entry);Ok(())}).unwrap();
            let rotated=state.data.segment_index("daily").unwrap();
            assert_ne!(previous.items[SYMBOL].segment_id,rotated.items[SYMBOL].segment_id);
            let latest=state.execute_backtest(request.clone()).unwrap();
            let replay=crate::evidence::replay(&state,&latest.run_id,Default::default(),qb_schema::Actor::Human).unwrap();
            assert!(replay.reproduced && replay.evidence_verified);
            let mut summary=latest.clone();
            summary.run_id="http-history".into();
            let mut proof=evidence::verified_evidence(&state.store,&latest.run_id).unwrap();
            proof.run_id=summary.run_id.clone();
            let key=&rotated.items[SYMBOL].segment_id;
            let mut rows=rows;
            for row in &mut rows {
                row.run_id=summary.run_id.clone();
                row.segment.as_mut().unwrap().segment_id=key.clone();
            }
            let raw:Value=serde_json::from_str(&state.store.get_run_replay_json(&latest.run_id).unwrap().unwrap()).unwrap();
            state.store.save_run_with_evidence(&mut summary,&[],&rows,None,&serde_json::to_vec(&proof).unwrap(),&raw["replay_inputs"]).unwrap();
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                async fn get(mut service:impl axum::ServiceExt<axum::extract::Request,Response=Response,Error=std::convert::Infallible>,uri:String)->Response {
                    std::future::poll_fn(|cx|service.poll_ready(cx)).await.unwrap();
                    service.call(axum::extract::Request::get(uri).body(axum::body::Body::empty()).unwrap()).await.unwrap()
                }
                let uri=format!("/api/v2/sources/daily/segments/{key}/chart?run_id=http-history");
                let response=get(build_router(state.clone()),uri.clone()).await;
                let status=response.status();
                let body=body_json(response).await;
                assert_eq!(status,StatusCode::OK,"{body}");
                assert_eq!(body["annotations"].as_array().unwrap().len(),5001);
                let empty=body_json(get(build_router(state.clone()),format!("{uri}&start=2025-01-01")).await).await;
                assert_eq!(empty["annotations"],json!([]));
                assert_eq!(empty["candles"],json!([]));
            });
            drop(state);
            let dir=root.join("none");
            let restart=||EngineState::load_with_registry(root,&root.join("registry.toml")).unwrap();
            let check=|st:&Arc<EngineState>,run:&str,key:&str|{
                st.register_factor(serde_json::from_value(json!({"id":"close","name":"Live changed","source":{"type":"dsl","expression":"close * 9"}})).unwrap()).unwrap();
                let result=evidence::replay(st,run,Default::default(),qb_schema::Actor::Human).unwrap();
                assert!(result.reproduced && result.evidence_verified);
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                    let Json(chart)=segments::chart(State(st.clone()),AxPath(("daily".into(),key.to_owned())),
                        Query(serde_json::from_value(json!({"run_id":run,"factor_id":"close"})).unwrap())).await.unwrap();
                    let bars=chart["candles"].as_array().unwrap();
                    assert!(!bars.is_empty() && bars.len()<=5);
                    assert_eq!(chart["sub_series"][0]["name"],"Close");
                    assert_eq!(chart["sub_series"][0]["points"][0]["value"],bars[0]["close"]);
                });
            };
            for stage in 0..=3 {
                let mut prices=vec![100.,100.,50.,51.,52.];
                if stage==2 {prices[1]=999.;}
                let mut times:Vec<_>=(first..first+5).collect();
                let mut names=vec![SYMBOL;5];
                let write=|file:&str,names:Vec<&str>,times:Vec<i32>,prices:Vec<f64>|{
                    let v=Arc::new(Float64Array::from(prices)) as ArrayRef;
                    let batch=RecordBatch::try_from_iter(vec![("symbol",Arc::new(StringArray::from(names)) as ArrayRef),
                        ("ts",Arc::new(Date32Array::from(times)) as ArrayRef),("open",v.clone()),("high",v.clone()),("low",v.clone()),("close",v.clone()),
                        ("volume",Arc::new(Float64Array::from_value(1000.,v.len())) as ArrayRef)]).unwrap();
                    let mut writer=StreamWriter::try_new(std::fs::File::create(dir.join(file)).unwrap(),&batch.schema()).unwrap();
                    writer.write(&batch).unwrap();writer.finish().unwrap();
                };
                write("bars.arrow",names.clone(),times.clone(),prices.clone());
                names.push("US:OTHER");times.push(first+4);prices.push(42.);
                if stage>=1 {names.push(SYMBOL);times.push(first+7);prices.push(70.);}
                write("all",names,times,prices);
                let facts=if stage==3 {json!([{"event":"security_change","valid_from":"2024-01-04","known_at":"2024-01-03"}])} else {json!([])};
                std::fs::write(dir.join("list"),format!("{}\n",json!({"ok":true,"result":[
                    {"symbol":SYMBOL,"start":WARMUP,"end":if stage==0{END}else{"2024-01-08"},"identity_evidence":facts},
                    {"symbol":"US:OTHER","start":END,"end":END}]}))).unwrap();
                let st=restart();
                assert_ne!(st.data.segment_index("daily").unwrap().snapshot,rotated.snapshot);
                if stage<2 {check(&st,&latest.run_id,key);}
                else {
                    let err=evidence::replay(&st,&latest.run_id,Default::default(),qb_schema::Actor::Human).err().unwrap();
                    assert!(format!("{err:#}").contains("replay_unavailable"),"{err:#}");
                    if stage==3 {
                        st.register_factor(serde_json::from_value(json!({"id":"close","name":"Close","source":{"type":"dsl","expression":"close"}})).unwrap()).unwrap();
                        let corrected=st.execute_backtest(request.clone()).unwrap();
                        let idx=st.data.segment_index("daily").unwrap();
                        assert_eq!(idx.items.values().filter(|s|s.display_symbol==SYMBOL).count(),2);
                        drop(st);
                        check(&restart(),&corrected.run_id,&idx.items[SYMBOL].segment_id);
                    }
                }
            }
            return;
        }
        let message = "原始价格未复权：区间内有 1 次拆股，持仓股数与价格未做调整，收益可能失真";
        assert_eq!(run.execution.boundary_rules, Some(1));
        assert_eq!(run.execution.short_rebate_rate_annual, Some(0.0));
        let (bytes, _) = state.store.load_run_evidence(&run.run_id).unwrap().unwrap();
        let mut evidence: qb_schema::RunEvidence = serde_json::from_slice(&bytes).unwrap();
        if legacy {
            let raw = state.store.get_run_replay_json(&run.run_id).unwrap().unwrap();
            let stored: Value = serde_json::from_str(&raw).unwrap();
            // Restore the f2ee27e7 parameter digest and assumptions, retaining
            // this fixture's temporary adapter path and verified panel hash.
            evidence.run_id = "raw-legacy".into();
            evidence.params_sha256 = "214453eaad47dbdecd9231690263387407235b15d3e3a98d4df9dc1ad38d476d".into();
            let full = &mut evidence.execution_assumptions;
            full.execution = serde_json::from_value(json!({
                "signal_lag_bars":1, "fill_price":"next_open", "commission_bps":0.0,
                "slippage_bps":5.0, "spread_bps":2.0, "cash_rate_annual":0.0
            })).unwrap();
            full.known_limitations = vec!["市价单与条件单价格不按 tick_size 取整".into(),
                "v1 不支持期货换月".into(), "权重路径不模拟股数、现金、保证金或强平".into(), message.into()];
            let ctx = qb_backtest::RunContext {
                window: run.window.clone(), benchmark: SYMBOL.into(), execution: full.execution.clone(),
                cost_sensitivity_bps: request.cost_sensitivity_bps.clone(),
            };
            let factors = HashMap::from([("close".into(), &loaded.close)]);
            let mut old = qb_backtest::run_backtest(&loaded, &factors, &run.spec, &ctx, &evidence.run_id, 0).unwrap();
            old.summary.execution_assumptions = run.execution_assumptions;
            old.summary.execution_assumptions.as_mut().unwrap().known_limitations = full.known_limitations.clone();
            state.store.save_run_with_evidence(&mut old.summary, &old.equity_curve, &old.trades,
                None, &serde_json::to_vec(&evidence).unwrap(), &stored["replay_inputs"]).unwrap();
            let replay = crate::evidence::replay(&state, &evidence.run_id, Default::default(), qb_schema::Actor::Human).unwrap();
            assert!(replay.reproduced);
            assert_eq!(replay.summary.execution.boundary_rules, None);
            let (bytes, _) = state.store.load_run_evidence(&replay.replay_run_id).unwrap().unwrap();
            let saved: qb_schema::RunEvidence = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(saved.data_hash, evidence.data_hash);
            assert_eq!(saved.execution_assumptions.known_limitations, evidence.execution_assumptions.known_limitations);
            assert_eq!(replay.summary.execution_assumptions.unwrap().known_limitations, evidence.execution_assumptions.known_limitations);
        } else {
            let limitations = run.execution_assumptions.unwrap().known_limitations;
            assert_eq!(limitations, evidence.execution_assumptions.known_limitations);
            assert!(!limitations.iter().any(|w| w.contains("未做调整")));
            let warnings: Vec<_> = limitations.iter().filter(|w| w.starts_with("invalid split_ratio")).collect();
            assert_eq!(warnings.len(), usize::from(invalid > 0));
            if invalid > 0 {
                assert_eq!(warnings[0], &format!("invalid split_ratio {invalid} 处"));
            }
            if fixture == "split" && adjustment == "raw" {
                let curve = state.store.get_equity_curve(&run.run_id).unwrap();
                assert_eq!(curve[0].benchmark_equity, 1.0);
                let mut rebate = request.clone();
                rebate.strategy.execution_overrides.short_rebate_rate_annual = Some(0.03);
                let run = state.execute_backtest(rebate).unwrap();
                let assumptions = run.execution_assumptions.unwrap();
                assert_eq!(run.execution.short_rebate_rate_annual, Some(0.03));
                assert!(assumptions.has_financing);
                assert!(assumptions.known_limitations.iter().any(|w| w.contains("区间内无空头仓位")));
            }
        }
    }
}
