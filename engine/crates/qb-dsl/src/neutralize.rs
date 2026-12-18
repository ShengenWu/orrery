use crate::{DslError, Expr, MISSING_CATEGORY, MarketPanel, NumericValue, Value};
use rayon::prelude::*;

const MAX_REGRESSOR_CARDINALITY: usize = 256;

pub(super) fn check_cardinality(panel: &MarketPanel, args: &[Expr]) -> Result<(), DslError> {
    // After let expansion, a categorical value can only originate from a field.
    let categories = args.iter().filter_map(|arg| match arg {
        Expr::Field(name) if panel.field(name).is_none() => panel
            .categorical_field(name)
            .map(|column| (name, column.dict.len())),
        _ => None,
    });
    let (categorical_count, levels) = categories
        .clone()
        .fold((0, 0usize), |(count, sum), (_, levels)| {
            (count + 1, sum.saturating_add(levels))
        });
    let numeric = args.len() - categorical_count;
    let total = numeric.saturating_add(levels);
    if total <= MAX_REGRESSOR_CARDINALITY {
        return Ok(());
    }

    let mut running = numeric;
    let crossing = if numeric > MAX_REGRESSOR_CARDINALITY {
        None
    } else {
        categories.into_iter().find(|&(_, levels)| {
            running = running.saturating_add(levels);
            running > MAX_REGRESSOR_CARDINALITY
        })
    };
    let field = crossing.map_or_else(String::new, |(name, levels)| {
        format!(" after including categorical field '{name}' ({levels} levels)")
    });
    Err(DslError::InvalidArgs {
        func: "cs_neutralize".into(),
        msg: format!(
            "regressor cardinality {total} exceeds {MAX_REGRESSOR_CARDINALITY} ({numeric} numeric columns){field}"
        ),
    })
}

pub(super) fn residuals(
    panel: &MarketPanel,
    y: &NumericValue<'_>,
    regressors: &[Value<'_>],
) -> Vec<f64> {
    let n = panel.n_symbols();
    let mut out = vec![f64::NAN; panel.n_dates() * n];
    if n == 0 {
        return out;
    }
    out.par_chunks_mut(n)
        .enumerate()
        .for_each_init(Vec::new, |valid, (t, row)| {
            let start = t * n;
            valid.clear();
            valid.extend((start..start + n).filter(|&i| {
                panel.member[i]
                    && y.at(i).is_finite()
                    && regressors.iter().all(|arg| match arg {
                        Value::Numeric(x) => x.at(i).is_finite(),
                        Value::Categorical(group) => group.codes[i] != MISSING_CATEGORY,
                    })
            }));
            if valid.len() < 2 {
                return;
            }

            // Column-major storage keeps pivoting and applying reflectors contiguous.
            let mut columns = vec![vec![1.0; valid.len()]];
            for arg in regressors {
                match arg {
                    Value::Numeric(x) => {
                        let mut column: Vec<_> = valid.iter().map(|&i| x.at(i)).collect();
                        standardize(&mut column);
                        columns.push(column);
                    }
                    Value::Categorical(group) => {
                        let mut levels: Vec<_> = valid.iter().map(|&i| group.codes[i]).collect();
                        levels.sort_unstable();
                        levels.dedup();
                        for code in levels.into_iter().skip(1) {
                            columns.push(
                                valid
                                    .iter()
                                    .map(|&i| f64::from(group.codes[i] == code))
                                    .collect(),
                            );
                        }
                    }
                }
            }
            let mut response: Vec<_> = valid.iter().map(|&i| y.at(i)).collect();
            // With an intercept, translating y leaves the residual unchanged. Remove
            // its large common offset and scale only when a reflector could overflow.
            let max_abs = response.iter().map(|v| v.abs()).fold(0.0, f64::max);
            let scale = if max_abs > f64::MAX / (4.0 * valid.len() as f64) {
                max_abs
            } else {
                1.0
            };
            let origin = response[0] / scale;
            for value in &mut response {
                *value = *value / scale - origin;
            }
            if project_residual(&mut columns, &mut response) {
                for (&i, value) in valid.iter().zip(response) {
                    row[i - start] = value * scale;
                }
            }
        });
    out
}

fn standardize(column: &mut [f64]) {
    let scale = column.iter().map(|v| v.abs()).fold(0.0, f64::max);
    if scale == 0.0 {
        return;
    }
    // Subtract an observed value first to retain precision for large, closely spaced values.
    let origin = column[0];
    if scale <= f64::MAX / 2.0 {
        for v in column.iter_mut() {
            *v = (*v - origin) / scale;
        }
    } else {
        for v in column.iter_mut() {
            *v = *v / scale - origin / scale;
        }
    }
    let mean = column.iter().sum::<f64>() / column.len() as f64;
    for v in column.iter_mut() {
        *v -= mean;
    }
    let std = (column.iter().map(|v| v * v).sum::<f64>() / (column.len() - 1) as f64).sqrt();
    if std > 1e-12 / scale {
        for v in column {
            *v /= std;
        }
    } else {
        column.fill(0.0);
    }
}

/// Project y onto the orthogonal complement of the design using column-pivoted Householder QR.
/// Returns false when there are zero residual degrees of freedom.
fn project_residual(columns: &mut [Vec<f64>], y: &mut [f64]) -> bool {
    let (n, p) = (y.len(), columns.len());
    let mut tau = Vec::with_capacity(n.min(p));
    let mut tol = 0.0;
    for k in 0..n.min(p) {
        let (pivot, norm_sq) = (k..p)
            .map(|j| (j, columns[j][k..].iter().map(|v| v * v).sum::<f64>()))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        let norm = norm_sq.sqrt();
        if k == 0 {
            tol = n.max(p) as f64 * f64::EPSILON * norm;
        }
        // The pivot is the largest remaining diagonal candidate.
        if norm <= tol {
            break;
        }

        columns.swap(k, pivot);
        let (fixed, rest) = columns.split_at_mut(k + 1);
        let (head, tail) = fixed[k][k..].split_first_mut().unwrap();
        let diagonal = -norm.copysign(*head);
        let coefficient = (diagonal - *head) / diagonal;
        let denominator = *head - diagonal;
        for v in tail.iter_mut() {
            *v /= denominator;
        }
        *head = diagonal;
        for col in rest {
            reflect(coefficient, tail, &mut col[k..]);
        }
        reflect(coefficient, tail, &mut y[k..]);
        tau.push(coefficient);
    }

    let rank = tau.len();
    if n <= rank {
        return false;
    }
    // y holds Q^T y. Drop its fitted components, then apply Q in reverse reflector order.
    y[..rank].fill(0.0);
    for (k, coefficient) in tau.into_iter().enumerate().rev() {
        reflect(coefficient, &columns[k][k + 1..], &mut y[k..]);
    }
    true
}

fn reflect(coefficient: f64, tail: &[f64], values: &mut [f64]) {
    let (head, rest) = values.split_first_mut().unwrap();
    let dot = tail
        .iter()
        .zip(rest.iter())
        .fold(*head, |sum, (&a, &b)| a.mul_add(b, sum));
    let scale = coefficient * dot;
    *head -= scale;
    for (v, &u) in rest.iter_mut().zip(tail) {
        *v = (-scale).mul_add(u, *v);
    }
}
