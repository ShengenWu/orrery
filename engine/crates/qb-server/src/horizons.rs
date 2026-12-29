use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use qb_factor::{HorizonEvaluation, newey_west};
use qb_schema::{
    Actor, DateValuePoint, FactorEvalRequest, FactorEvaluation, QuantileCurve, Timeframe,
    sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};

use super::{ApiError, EngineState, FactorEvalInputs, blocking, research::RequestActor};

const HORIZON_CACHE_VERSION: u32 = 1;

fn default_horizons() -> Vec<usize> {
    vec![1, 5, 10, 20]
}

fn default_five() -> usize {
    5
}

#[derive(Deserialize)]
struct HorizonRequest {
    universe_id: Option<String>,
    source_id: Option<String>,
    timeframe: Option<Timeframe>,
    window: Option<[String; 2]>,
    hypothesis_id: Option<String>,
    #[serde(default = "default_five")]
    quantiles: usize,
    #[serde(default = "default_horizons")]
    horizons: Vec<usize>,
    #[serde(default = "default_five")]
    primary_horizon: usize,
}

#[derive(Serialize)]
struct HorizonResponse {
    factor_id: String,
    universe_id: String,
    source_id: String,
    timeframe: Timeframe,
    window: [String; 2],
    quantiles: usize,
    primary_horizon: usize,
    trial: Trial,
    horizons: Vec<HorizonItem>,
    warnings: Vec<&'static str>,
}

#[derive(Default, Serialize)]
struct Trial {
    counted: bool,
    primary_eval_id: Option<String>,
}

#[derive(Serialize)]
struct HorizonItem {
    horizon: usize,
    is_primary: bool,
    #[serde(flatten)]
    stats: RawStats,
}

// Keep the encoded numbers through cache hits. Deserializing them to f64 can change an ULP.
type RawStats = BTreeMap<String, Box<RawValue>>;

#[derive(Serialize, Deserialize)]
struct CachedHorizon {
    legacy_available: bool,
    stats: RawStats,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum CurveMethod {
    Daily,
    Staggered,
}

#[derive(Serialize)]
struct HorizonStats {
    ic: Option<f64>,
    rank_ic: Option<f64>,
    icir: Option<f64>,
    rank_icir: Option<f64>,
    ic_t_stat_nw: Option<f64>,
    rank_ic_t_stat_nw: Option<f64>,
    nw_lag: usize,
    ic_points: usize,
    ic_positive_ratio: Option<f64>,
    ic_series: Vec<DateValuePoint>,
    rank_ic_series: Vec<DateValuePoint>,
    curve_method: CurveMethod,
    quantile_curves: Vec<QuantileCurve>,
    quantile_annual: Vec<f64>,
    long_short_annual: Option<f64>,
    turnover: Option<f64>,
    warmup_bars: usize,
    warnings: Vec<&'static str>,
    error: Option<String>,
}

impl From<HorizonEvaluation> for HorizonStats {
    fn from(result: HorizonEvaluation) -> Self {
        let evaluation = result.legacy.as_ref().ok();
        let ic_series = evaluation.map_or_else(Vec::new, |eval| eval.ic_series.clone());
        // Each statistic reads the lag its own series supports. The response reports the
        // Pearson one, which is min(horizon - 1, ic_points - 1).
        let (ic_t_stat_nw, nw_lag) = newey_west(&ic_series, result.horizon);
        let (rank_ic_t_stat_nw, _) = newey_west(&result.rank_ic_series, result.horizon);
        let mut stats = Self {
            ic: evaluation.map(|eval| eval.mean_ic),
            rank_ic: evaluation.map(|eval| eval.mean_rank_ic),
            icir: evaluation.map(|eval| eval.icir),
            rank_icir: evaluation.map(|eval| eval.rank_icir),
            ic_t_stat_nw,
            rank_ic_t_stat_nw,
            nw_lag,
            ic_points: ic_series.len(),
            ic_positive_ratio: evaluation.map(|eval| eval.ic_positive_ratio),
            ic_series,
            rank_ic_series: result.rank_ic_series,
            curve_method: CurveMethod::Daily,
            quantile_curves: Vec::new(),
            quantile_annual: Vec::new(),
            long_short_annual: None,
            turnover: None,
            warmup_bars: result.horizon - 1,
            warnings: Vec::new(),
            error: None,
        };
        match result.staggered {
            Some(curve) => {
                stats.curve_method = CurveMethod::Staggered;
                match curve {
                    Ok(curve) => {
                        stats.quantile_curves = curve.quantile_curves;
                        stats.quantile_annual = curve.quantile_annual;
                        stats.long_short_annual = Some(curve.long_short_annual);
                        stats.turnover = Some(curve.turnover);
                        if curve.cohorts <= result.horizon {
                            stats.warnings.push("few_cohorts");
                        }
                    }
                    Err(error) => stats.error = Some(error.to_string()),
                }
            }
            None => match result.legacy {
                Ok(eval) => {
                    stats.quantile_curves = eval.quantile_curves;
                    stats.quantile_annual = eval.quantile_cagr;
                    stats.long_short_annual = Some(eval.long_short_cagr);
                    stats.turnover = Some(eval.avg_daily_turnover);
                }
                Err(error) => stats.error = Some(error.to_string()),
            },
        }
        stats
    }
}

pub(super) fn router() -> Router<Arc<EngineState>> {
    Router::new().route(
        "/api/v1/factors/{id}/evaluate_horizons",
        post(evaluate_horizons),
    )
}

async fn evaluate_horizons(
    State(state): State<Arc<EngineState>>,
    Path(id): Path<String>,
    RequestActor(actor): RequestActor,
    body: Option<Json<HorizonRequest>>,
) -> Result<Json<HorizonResponse>, ApiError> {
    let request = body
        .map(|Json(request)| request)
        .unwrap_or_else(|| HorizonRequest {
            universe_id: None,
            source_id: None,
            timeframe: None,
            window: None,
            hypothesis_id: None,
            quantiles: default_five(),
            horizons: default_horizons(),
            primary_horizon: default_five(),
        });
    blocking(&state, move |state| evaluate(state, &id, request, actor))
        .await
        .map(Json)
}

fn evaluate(
    state: &EngineState,
    factor_id: &str,
    request: HorizonRequest,
    actor: Actor,
) -> Result<HorizonResponse> {
    let HorizonRequest {
        universe_id,
        source_id,
        timeframe,
        window,
        hypothesis_id,
        quantiles,
        mut horizons,
        primary_horizon,
    } = request;
    horizons.sort_unstable();
    horizons.dedup();
    ensure!(
        !horizons.is_empty()
            && horizons.len() <= 4
            && horizons.iter().all(|n| (1..=60).contains(n)),
        "horizons must contain one to four distinct values in 1..=60"
    );
    let primary_index = horizons
        .binary_search(&primary_horizon)
        .ok()
        .context("primary_horizon must be in horizons")?;
    let quantiles = if quantiles == 0 {
        default_five()
    } else {
        quantiles
    };
    let single = FactorEvalRequest {
        universe_id,
        source_id,
        timeframe,
        window,
        hypothesis_id,
        forward_days: primary_horizon,
        quantiles,
    };
    // Uses the single-horizon trial check, including actor and hypothesis, without OOS access.
    state.with_factor_eval_inputs(
        factor_id,
        &single,
        actor,
        |_| Ok(None),
        |inputs, remember| {
            let mut batch_scope = inputs.scope.clone();
            batch_scope.as_object_mut().unwrap().remove("forward_days");
            let logical_key = sha256_hex(&serde_json::to_vec(&json!([
                &batch_scope,
                &horizons,
                quantiles
            ]))?);
            let cache_key = sha256_hex(&serde_json::to_vec(&json!([
                &logical_key,
                HORIZON_CACHE_VERSION
            ]))?);

            let cached = state
                .store
                .cached_factor_horizons(&logical_key, &cache_key)?
                .map(|encoded| serde_json::from_str::<Vec<CachedHorizon>>(&encoded))
                .transpose()?;
            let mut legacy_primary = None;
            let cache_miss = cached.is_none();
            let rows = if let Some(rows) = cached {
                ensure!(rows.len() == horizons.len(), "invalid horizon cache entry");
                rows
            } else {
                qb_factor::evaluate_factor_horizons(
                    &inputs.panel,
                    &inputs.matrix,
                    factor_id,
                    &horizons,
                    quantiles,
                    inputs.window(),
                )
                .into_iter()
                .map(|evaluation| {
                    let legacy_available = evaluation.legacy.is_ok();
                    // Save the primary's original statistics, independently of the staggered response.
                    if evaluation.horizon == primary_horizon
                        && let Ok(legacy) = &evaluation.legacy
                    {
                        // The response owns the dated data; retain a copy only for the formal record.
                        legacy_primary = Some(legacy.clone());
                    }
                    let stats = HorizonStats::from(evaluation);
                    Ok(CachedHorizon {
                        legacy_available,
                        stats: serde_json::from_slice(&serde_json::to_vec(
                            &serde_json::to_value(stats)?,
                        )?)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?
            };
            let trial = if rows[primary_index].legacy_available {
                primary_trial(state, &inputs, &single, actor, factor_id, legacy_primary)?
            } else {
                Trial::default()
            };
            if trial.primary_eval_id.is_some() {
                remember(&inputs.scope_key);
            }
            if cache_miss {
                state.store.save_factor_horizons(
                    &logical_key,
                    &cache_key,
                    &serde_json::to_string(&rows)?,
                )?;
            }
            Ok(HorizonResponse {
                factor_id: factor_id.to_owned(),
                universe_id: inputs.panel.universe_id.clone(),
                source_id: inputs.panel.source_id.clone(),
                timeframe: inputs.panel.timeframe,
                window: inputs.window,
                quantiles,
                primary_horizon,
                trial,
                horizons: horizons
                    .into_iter()
                    .zip(rows)
                    .map(|(horizon, row)| HorizonItem {
                        horizon,
                        is_primary: horizon == primary_horizon,
                        stats: row.stats,
                    })
                    .collect(),
                warnings: Vec::new(),
            })
        },
    )
}

fn primary_trial(
    state: &EngineState,
    inputs: &FactorEvalInputs,
    request: &FactorEvalRequest,
    actor: Actor,
    factor_id: &str,
    legacy: Option<FactorEvaluation>,
) -> Result<Trial> {
    let lookup = || {
        state
            .store
            .scoped_factor_eval_id(&inputs.scope_key, request.hypothesis_id.as_deref())
    };
    if let Some(eval_id) = lookup()? {
        return Ok(Trial {
            counted: false,
            primary_eval_id: Some(eval_id),
        });
    }
    let evaluation = match legacy {
        Some(evaluation) => evaluation,
        None => qb_factor::evaluate_factor(
            &inputs.panel,
            &inputs.matrix,
            factor_id,
            request.forward_days,
            request.quantiles,
            inputs.window(),
        )?,
    };
    let record = inputs.research_record(&evaluation, request, actor)?;
    let winner = state
        .store
        .save_scoped_factor_eval(&record, &inputs.scope_key)?;
    if winner.is_none() {
        Ok(Trial {
            // Reading a factor outside a hypothesis is recorded but is not a trial.
            counted: request.hypothesis_id.is_some(),
            primary_eval_id: Some(record.eval_id),
        })
    } else {
        let eval_id = lookup()?.context("winning factor evaluation is missing")?;
        Ok(Trial {
            counted: false,
            primary_eval_id: Some(eval_id),
        })
    }
}
