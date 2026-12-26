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
pub(super) async fn search(
    State(st): State<Arc<EngineState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<QueryArgs>,
) -> Result<Json<Value>, ApiError> {
    let idx = index(&st, &id, &q).await?;
    let query = q.q.unwrap_or_default().to_uppercase();
    let mut items: Vec<_> = idx
        .items
        .values()
        .filter(|item| {
            item.aliases.iter().any(|a| {
                a.symbol.starts_with(&query)
                    || a.symbol
                        .split_once(':')
                        .is_some_and(|(_, s)| s.starts_with(&query))
            }) || item
                .display_symbol
                .split_once(':')
                .is_some_and(|(_, s)| s.starts_with(&query))
        })
        .collect();
    items.sort_by_key(|item| (&item.display_symbol, std::cmp::Reverse(item.end)));
    let default = items
        .iter()
        .find(|item| {
            item.aliases.iter().any(|a| {
                a.symbol == query || a.symbol.split_once(':').is_some_and(|(_, s)| s == query)
            }) || item
                .display_symbol
                .split_once(':')
                .is_some_and(|(_, s)| s == query)
        })
        .map(|i| &i.segment_id);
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
        .map(|item| {
            let mut v = json!(item);
            v["frequencies"] = json!(["1d"]);
            v
        })
        .collect();
    Ok(Json(
        json!({"source":id,"snapshot":idx.snapshot,"default_segment_id":default,"items":items,"next_cursor":next_cursor}),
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
    if !idx.items.contains_key(&symbol) {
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
    let idx = index(&st, &id, &q).await?;
    if q.timeframe.as_deref().is_some_and(|tf| tf != "1d") {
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
    let symbol = item.display_symbol.clone();
    let column = column.clone();
    let (start, end) = (item.start, item.end);
    let snapshot = idx.snapshot.clone();
    let v = blocking(&st, move |st| {
        let p = st.data.panel(
            &id,
            &UniverseSel::Symbols(vec![symbol.clone()]),
            None,
            None,
            &[],
        )?;
        let mut candles = p.symbol_candles(&column)?;
        let keep = |time: &str| {
            time.parse::<NaiveDate>().is_ok_and(|day| {
                day >= start
                    && day <= end
                    && q.start.is_none_or(|d| d <= day)
                    && q.end.is_none_or(|d| day <= d)
            })
        };
        candles.retain(|c| keep(&c.time));
        let risk = p.price_adjusted && !p.segments.segment_adjusted && column != symbol;
        let mut annotations = vec![];
        if let Some(run) = q.run_id {
            let summary = st.store.get_run(&run)?.context("unknown run")?;
            ensure!(summary.source_id == id, "snapshot_mismatch");
            let evidence = evidence::verified_evidence(&st.store, &run)?;
            ensure!(
                evidence
                    .segmentation
                    .as_ref()
                    .and_then(|v| v["items"].as_object())
                    .is_some_and(|items| items.values().any(|s| s["segment_id"] == key)),
                "snapshot_mismatch"
            );
            let (trades, _) = st
                .store
                .query_trades_page(&run, None, None, None, 0, 2000)?;
            annotations.extend(trades.into_iter().filter(|t| {
                t.segment.as_ref().is_some_and(|m| m.segment_id == key)
                    && q.start.is_none_or(|d| t.date >= d.to_string())
                    && q.end.is_none_or(|d| t.date <= d.to_string())
            }));
        }
        let mut series = vec![];
        if let Some(factor) = q.factor_id {
            ensure!(!risk, "adjustment_unverifiable {symbol} {start}..{end}");
            let bundle = st.build_chart_bundle(&column, Some(&id), None, None, Some(&factor))?;
            for mut line in bundle.sub_series {
                line.points.retain(|p| keep(&p.date));
                series.push(line);
            }
        }
        ensure!(
            st.data.segment_index(&id)?.snapshot == snapshot,
            "snapshot_mismatch"
        );
        Ok(json!({
            "source":id,"snapshot":snapshot,"segment_id":key,"timeframe":"1d",
            "adjustment":st.data.registry().source(&id)?.adjustment,
            "isolation":if risk{"adjustment_scope_unknown"}else{"verified"},
            "candles":candles,"annotations":annotations,"sub_series":series
        }))
    })
    .await?;
    Ok(Json(v))
}
