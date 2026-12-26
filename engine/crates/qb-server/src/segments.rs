//! Snapshot-bound, read-only segment views.
use super::*;
use chrono::NaiveDate;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
pub(super) struct QueryArgs {
    q: Option<String>,
    symbol: Option<String>,
    snapshot: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
    timeframe: Option<String>,
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
    run_id: Option<String>,
    factor_id: Option<String>,
}

fn error(status: StatusCode, code: &str) -> ApiError {
    (status, Json(json!({"error":{"code":code}})))
}
async fn index(
    st: &Arc<EngineState>,
    id: &str,
    q: &QueryArgs,
) -> Result<Arc<qb_data::segments::Index>, ApiError> {
    let source = id.to_owned();
    if !st.data.registry().sources.contains_key(id) {
        return Err(error(StatusCode::NOT_FOUND, "unknown_source"));
    }
    let idx = blocking(st, move |st| st.data.segment_index(&source)).await?;
    if q.snapshot.as_ref().is_some_and(|s| s != &idx.snapshot) {
        return Err(error(StatusCode::CONFLICT, "snapshot_mismatch"));
    }
    Ok(idx)
}
fn available(native: &str) -> Vec<&str> {
    match native {
        "1w" => vec!["1w"],
        "1d" => vec!["1d", "1w"],
        "4h" => vec!["4h", "1d", "1w"],
        _ => vec![native, "4h", "1d", "1w"],
    }
}

pub(super) async fn search(
    State(st): State<Arc<EngineState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<QueryArgs>,
) -> Result<Json<Value>, ApiError> {
    let idx = index(&st, &id, &q).await?;
    let query = q.q.unwrap_or_default().to_uppercase();
    let entry = st.data.source_entry(&id).map_err(operation_error)?;
    let frequencies = available(&entry.frequency);
    let mut items: Vec<_> = idx
        .items
        .values()
        .filter_map(|item| {
            let alias = item
                .aliases
                .iter()
                .filter(|a| {
                    a.symbol.starts_with(&query)
                        || a.symbol
                            .split_once(':')
                            .is_some_and(|(_, s)| s.starts_with(&query))
                })
                .max_by_key(|a| a.end)?;
            Some((alias, item))
        })
        .collect();
    items.sort_by_key(|(a, item)| (std::cmp::Reverse(a.end), &a.symbol, &item.segment_id));
    let mut exact = items.iter().filter(|(a, _)| {
        a.symbol == query || a.symbol.split_once(':').is_some_and(|(_, s)| s == query)
    });
    let first = exact.next();
    let ambiguous = first
        .zip(exact.next())
        .is_some_and(|(a, b)| a.0.end == b.0.end);
    let default = first.filter(|_| !ambiguous).map(|(_, i)| &i.segment_id);
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let filter = qb_schema::sha256_hex(format!("{}:{query}:{limit}", idx.snapshot).as_bytes());
    let offset = if let Some(cursor) = q.cursor {
        cursor
            .split_once('.')
            .filter(|(key, _)| *key == filter)
            .and_then(|(_, pos)| pos.parse::<usize>().ok())
            .filter(|&pos| pos <= items.len())
            .ok_or_else(|| error(StatusCode::CONFLICT, "snapshot_mismatch"))?
    } else {
        0
    };
    let next_cursor =
        (offset + limit < items.len()).then(|| format!("{filter}.{}", offset + limit));
    let items: Vec<_> = items
        .iter()
        .skip(offset)
        .take(limit)
        .map(|(a, item)| {
            let mut v = json!(item);
            v["matched_symbol"] = json!(a.symbol);
            v["matched_start"] = json!(a.start);
            v["matched_end"] = json!(a.end);
            v["observations"] = json!(idx.observations.get(&a.symbol));
            v["conflicts"] = json!(idx.conflicts.get(&a.symbol));
            v["source"] = json!(id);
            v["frequencies"] = json!(frequencies);
            v
        })
        .collect();
    Ok(Json(
        json!({"source":id,"snapshot":idx.snapshot,"default_segment_id":default,"ambiguous":ambiguous,"items":items,"next_cursor":next_cursor}),
    ))
}
pub(super) async fn gaps(
    State(st): State<Arc<EngineState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<QueryArgs>,
) -> Result<Json<Value>, ApiError> {
    let idx = index(&st, &id, &q).await?;
    let symbol = q
        .symbol
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "missing_symbol"))?;
    if !idx
        .items
        .values()
        .any(|s| s.aliases.iter().any(|a| a.symbol == symbol))
    {
        return Err(error(StatusCode::NOT_FOUND, "unknown_symbol"));
    }
    let gaps: Vec<_> = idx.gaps.iter().filter(|g| g["symbol"] == symbol).collect();
    Ok(Json(
        json!({"snapshot":idx.snapshot,"symbol":symbol,"gaps":gaps}),
    ))
}
pub(super) async fn chart(
    State(st): State<Arc<EngineState>>,
    AxPath((id, key)): AxPath<(String, String)>,
    Query(q): Query<QueryArgs>,
) -> Result<Json<Value>, ApiError> {
    // Authenticate the historical binding before accessing any live source.
    let requested_factor = q.factor_id.clone();
    let frozen = if let Some(run) = q.run_id.clone() {
        let src = id.clone();
        let wanted = key.clone();
        Some(
            blocking(&st, move |st| {
                let summary = st.store.get_run(&run)?.context("replay_unavailable")?;
                ensure!(summary.source_id == src, "snapshot_mismatch");
                let ev = evidence::verified_evidence(&st.store, &run)?;
                let binding = ev.segmentation.as_ref().context("replay_unavailable")?;
                ensure!(
                    binding["items"]
                        .as_object()
                        .is_some_and(|items| items.values().any(|v| v["segment_id"] == wanted)),
                    "snapshot_mismatch"
                );
                let factor = if let Some(fid) = requested_factor {
                    Some(
                        evidence::frozen_signal_factors(&st.store, &run)?
                            .into_iter()
                            .find(|f| f.id == fid)
                            .context("replay_unavailable")?,
                    )
                } else {
                    None
                };
                let p = evidence::chart_panel(st, &run, &ev).context("replay_unavailable")?;
                Ok((p, factor))
            })
            .await?,
        )
    } else {
        None
    };
    let idx = if let Some((panel, _)) = &frozen {
        if q.snapshot
            .as_ref()
            .is_some_and(|s| s != &panel.segments.snapshot)
        {
            return Err(error(StatusCode::CONFLICT, "snapshot_mismatch"));
        }
        Arc::new(panel.segments.clone())
    } else {
        index(&st, &id, &q).await?
    };
    let entry = st.data.source_entry(&id).map_err(operation_error)?;
    let frequency = q.timeframe.clone().unwrap_or_else(|| {
        frozen
            .as_ref()
            .map_or_else(|| entry.frequency.clone(), |(p, _)| p.timeframe.to_string())
    });
    if !available(&entry.frequency).contains(&frequency.as_str()) {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "frequency_unavailable",
        ));
    }
    if q.start.zip(q.end).is_some_and(|(a, b)| a > b) {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_range"));
    }
    if let Some(candidates) = idx.retired.get(&key) {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error":{"code":"segment_superseded",
            "candidates":candidates,"snapshot":idx.snapshot}})),
        ));
    }
    let (column, item) = idx
        .items
        .iter()
        .find(|(_, i)| i.segment_id == key)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "unknown_segment"))?;
    let disputed: Vec<_> = idx
        .gaps
        .iter()
        .filter(|g| {
            g["reason"] == "boundary_unknown"
                && item.aliases.iter().any(|a| g["symbol"] == a.symbol)
        })
        .filter_map(|g| {
            Some((
                g["start"].as_str()?.parse::<NaiveDate>().ok()?,
                g["end"].as_str()?.parse::<NaiveDate>().ok()?,
            ))
        })
        .collect();
    let symbol = item.display_symbol.clone();
    let column = column.clone();
    let (start, end) = (item.start, item.end);
    let snapshot = idx.snapshot.clone();
    let aliases = item.aliases.clone();
    let risk = entry.adjustment != "raw" && !idx.segment_adjusted && item.adjustment_risk;
    let v = blocking(&st, move |st| {
        let target = frequency.parse::<Timeframe>().ok();
        let mut candles = if let Some((p,_))=&frozen{
            ensure!(target==Some(p.timeframe),"frequency_unavailable");
            p.symbol_candles(&column)?
        }else if let Some(tf) = target {
            let p = st.data.factor_panel_at(
                &id,
                &UniverseSel::Symbols(vec![symbol.clone()]),
                None,
                None,
                &[],
                &[],
                Some(tf),
            )?;
            p.symbol_candles(&column)?
        } else {
            ensure!(q.factor_id.is_none(), "frequency_unavailable");
            let mut bars = Vec::new();
            for a in &aliases {
                bars.extend(st.data.intraday_range(&id, &a.symbol, a.start, a.end)?);
            }
            bars
        };
        let keep = |time: &str| {
            time.parse::<NaiveDate>()
                .ok()
                .or_else(|| {
                    time.parse::<i64>()
                        .ok()
                        .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                        .map(|dt| dt.date_naive())
                })
                .or_else(|| time.get(..10)?.parse().ok())
                .is_some_and(|day| {
                    !disputed.iter().any(|(a,b)|*a<=day && day<=*b) && day >= start
                        && day <= end
                        && q.start.is_none_or(|d| d <= day)
                        && q.end.is_none_or(|d| day <= d)
                })
        };
        candles.retain(|c| keep(&c.time));
        for bar in &mut candles {
            if let Ok(ts) = bar.time.parse::<i64>()
                && let Some(t) = chrono::DateTime::from_timestamp(ts, 0)
            {
                bar.time = t.to_rfc3339();
            }
        }

        let mut annotations = vec![];
        if let Some(run) = q.run_id {
            let trades = st.store.read_trades(&run)?.unwrap_or_default();
            annotations.extend(trades.into_iter().filter(|t| {
                t.segment.as_ref().is_some_and(|m| m.segment_id == key)
                    && q.start.is_none_or(|d| t.date >= d.to_string())
                    && q.end.is_none_or(|d| t.date <= d.to_string())
            }));
        }
        let mut series = vec![];
        if let Some(factor) = q.factor_id {
            ensure!(!risk, "adjustment_unverifiable {symbol} {start}..{end}");
            let lines=if let Some((p,Some(spec)))=&frozen{
                let qb_schema::FactorSource::Dsl{expression}=&spec.source else {anyhow::bail!("replay_unavailable")};
                let mat=qb_dsl::eval(p,expression).context("replay_unavailable")?;
                let s=p.symbol_to_idx[&column];
                let points=candles.iter().filter_map(|c|{
                    let t=p.bar_index_for_label(&c.time)?;
                    let v=mat[p.idx(t,s)];
                    Some(ChartValuePoint{date:c.time.clone(),value:v.is_finite().then_some(v)})
                }).collect();
                vec![SubSeries{id:spec.id.clone(),name:spec.name.clone(),points}]
            }else{
                st.build_chart_bundle_at(&column, Some(&id), None, None, Some(&factor), target)?.sub_series
            };
            for mut line in lines {
                line.points.retain(|p| keep(&p.date));
                series.push(line);
            }
        }
        ensure!(
            frozen.is_some() || st.data.segment_index(&id)?.snapshot == snapshot,
            "snapshot_mismatch"
        );
        Ok(json!({
            "source":id,"snapshot":snapshot,"segment_id":key,"timeframe":frequency,
            "adjustment":st.data.registry().source(&id)?.adjustment,
            "isolation":if risk{"adjustment_scope_unknown"}else{"verified"},
            "disputed_ranges":disputed,"candles":candles,"annotations":annotations,"sub_series":series
        }))
    })
    .await?;
    Ok(Json(v))
}
