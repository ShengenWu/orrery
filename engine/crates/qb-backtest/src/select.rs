use qb_data::MarketPanel;
use qb_schema::{SelectionRule, WeightingScheme};

use crate::sizing::assign_weights;

pub(super) fn rank_candidates(
    panel: &MarketPanel,
    composite: &[f64],
    filter_matrices: &[&[f64]],
    t: usize,
) -> Vec<(usize, f64)> {
    let n_len = panel.n_symbols();
    let mut candidates: Vec<(usize, f64)> = Vec::new();
    for s in 0..n_len {
        if !panel.is_member(t, s) {
            continue;
        }
        let i = t * n_len + s;
        let v = composite[i];
        if v.is_finite() && panel.close[i].is_finite() && filter_matrices.iter().all(|fm| {
            let fv = fm[i];
            fv.is_finite() && fv > 0.0
        }) {
            candidates.push((s, v));
        }
    }
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    candidates
}

pub(super) fn select_long(candidates: &[(usize, f64)], rule: &SelectionRule) -> Vec<(usize, f64, usize)> {
    let m = candidates.len();
    match rule {
        SelectionRule::TopN { n } => candidates
            .iter()
            .take((*n).min(m))
            .enumerate()
            .map(|(r, &(s, v))| (s, v, r + 1))
            .collect(),
        SelectionRule::TopPct { pct } => {
            let k = ((m as f64 * pct.clamp(0.01, 1.0)).ceil() as usize).max(1).min(m);
            candidates
                .iter()
                .take(k)
                .enumerate()
                .map(|(r, &(s, v))| (s, v, r + 1))
                .collect()
        }
        SelectionRule::Threshold { min_score } => candidates
            .iter()
            .enumerate()
            .filter(|(_, (_, v))| *v >= *min_score)
            .map(|(r, &(s, v))| (s, v, r + 1))
            .collect(),
        SelectionRule::TopNBuffer { .. } => unreachable!("buffered candidates are resolved in simulation"),
    }
}

pub(super) fn select_matched_short(candidates: &[(usize, f64)], n_long: usize) -> Vec<(usize, f64, usize)> {
    let m = candidates.len();
    let k = n_long.min(m / 2).max(1);
    candidates
        .iter()
        .rev()
        .take(k)
        .enumerate()
        .map(|(r, &(s, v))| (s, v, m - r))
        .collect()
}

pub(super) struct BufferPlan<'a> {
    pub(super) entry_n: usize,
    pub(super) keep_n: usize,
    pub(super) candidates: Vec<Vec<(usize, f64)>>,
    pub(super) weighting: &'a WeightingScheme,
    pub(super) leg_budget: f64,
    pub(super) effective_cap: f64,
    pub(super) vol20: &'a [f64],
}

pub(super) struct BufferOrder {
    pub(super) weights: Vec<f64>,
    pub(super) retained: Vec<bool>,
}

impl BufferPlan<'_> {
    pub(super) fn order(&self, src_t: usize, drifted: &[f64]) -> BufferOrder {
        let candidates = &self.candidates[src_t];
        let mut selected = Vec::new();
        let mut retained = vec![false; drifted.len()];
        for (rank, &(s, score)) in candidates.iter().take(self.keep_n).enumerate() {
            if drifted[s] > 0.0 {
                retained[s] = true;
                selected.push((s, score, rank + 1));
                if selected.len() == self.entry_n {
                    break;
                }
            }
        }
        let vacancies = self.entry_n - selected.len();
        selected.extend(candidates.iter().enumerate()
            .filter(|(_, (s, _))| !retained[*s])
            .take(vacancies)
            .map(|(rank, &(s, score))| (s, score, rank + 1)));

        let mut weights = vec![0.0; drifted.len()];
        assign_weights(&selected, 1.0, self.leg_budget, self.weighting, self.effective_cap,
            self.vol20, src_t, drifted.len(), &mut weights);
        BufferOrder { weights, retained }
    }
}
