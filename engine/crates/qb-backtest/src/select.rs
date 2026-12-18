use std::collections::{BTreeMap, HashSet};

use qb_data::{MISSING_CATEGORY, MarketPanel};
use qb_schema::SelectionRule;

use crate::resolve::{ResolvedSelect, ResolvedShort};

type Candidate = (usize, f64);
type Pick = (usize, f64, usize);

pub(super) struct Picks {
    pub long: Vec<Pick>,
    pub short: Vec<Pick>,
    pub retained: Option<Vec<bool>>,
    pub missing_categories: usize,
}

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
        if v.is_finite()
            && panel.close[i].is_finite()
            && filter_matrices.iter().all(|fm| {
                let fv = fm[i];
                fv.is_finite() && fv > 0.0
            })
        {
            candidates.push((s, v));
        }
    }
    rank(&mut candidates);
    candidates
}

fn rank(candidates: &mut [Candidate]) {
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

fn select_long(candidates: &[Candidate], rule: &SelectionRule) -> Vec<Pick> {
    let m = candidates.len();
    match rule {
        SelectionRule::TopN { n } => candidates
            .iter()
            .take((*n).min(m))
            .enumerate()
            .map(|(r, &(s, v))| (s, v, r + 1))
            .collect(),
        SelectionRule::TopPct { pct } => {
            let k = top_pct_count(*pct, m);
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
        SelectionRule::TopNBuffer { .. } => {
            unreachable!("buffered candidates are resolved in simulation")
        }
    }
}

fn top_pct_count(pct: f64, candidates: usize) -> usize {
    ((candidates as f64 * pct.clamp(0.01, 1.0)).ceil() as usize)
        .max(1)
        .min(candidates)
}

fn select_short(candidates: &[Candidate], rule: &SelectionRule) -> Vec<Pick> {
    let m = candidates.len();
    let count = match rule {
        SelectionRule::TopN { n } => *n,
        SelectionRule::TopPct { pct } => top_pct_count(*pct, m),
        SelectionRule::Threshold { .. } => m,
        SelectionRule::TopNBuffer { .. } => {
            unreachable!("buffered candidates are resolved in simulation")
        }
    };
    candidates
        .iter()
        .rev()
        .take(count)
        .enumerate()
        .filter(|(_, (_, score))| match rule {
            SelectionRule::Threshold { min_score } => -*score >= *min_score,
            _ => true,
        })
        .map(|(rank, &(s, score))| (s, score, m - rank))
        .collect()
}

fn select_matched_short(candidates: &[Candidate], n_long: usize) -> Vec<Pick> {
    let m = candidates.len();
    if m < 2 {
        return Vec::new();
    }
    let k = n_long.min(m / 2).max(1);
    candidates
        .iter()
        .rev()
        .take(k)
        .enumerate()
        .map(|(r, &(s, v))| (s, v, m - r))
        .collect()
}

impl ResolvedSelect {
    pub(super) fn uses_buffer(&self) -> bool {
        matches!(self.long, Some(SelectionRule::TopNBuffer { .. }))
            || matches!(
                self.short,
                Some(ResolvedShort::Rule(SelectionRule::TopNBuffer { .. }))
            )
    }
}

pub(super) fn select_sides(
    select: &ResolvedSelect,
    candidates: &[Candidate],
    codes: Option<&[u32]>,
    drifted: Option<&[f64]>,
) -> Picks {
    if let Some(grouping) = &select.grouping {
        return select_grouped(select, candidates, codes.unwrap(), grouping.per_group_n);
    }

    let mut retained = drifted.map(|weights| vec![false; weights.len()]);
    let long = match &select.long {
        Some(SelectionRule::TopNBuffer { entry_n, keep_n }) => select_buffered(
            candidates
                .iter()
                .enumerate()
                .map(|(r, &(s, v))| (s, v, r + 1)),
            *entry_n,
            *keep_n,
            |s| drifted.unwrap()[s] > 0.0,
            retained.as_mut().unwrap(),
        ),
        Some(rule) => select_long(candidates, rule),
        None => Vec::new(),
    };
    let short = match &select.short {
        Some(ResolvedShort::MatchLong) => select_matched_short(candidates, long.len()),
        Some(ResolvedShort::Rule(rule)) => {
            let selected: HashSet<_> = long.iter().map(|&(s, _, _)| s).collect();
            let remaining;
            let pool = if selected.is_empty() {
                candidates
            } else {
                remaining = candidates
                    .iter()
                    .copied()
                    .filter(|(s, _)| !selected.contains(s))
                    .collect::<Vec<_>>();
                &remaining
            };
            match rule {
                SelectionRule::TopNBuffer { entry_n, keep_n } => select_buffered(
                    pool.iter()
                        .rev()
                        .enumerate()
                        .map(|(r, &(s, v))| (s, v, pool.len() - r)),
                    *entry_n,
                    *keep_n,
                    |s| drifted.unwrap()[s] < 0.0,
                    retained.as_mut().unwrap(),
                ),
                _ => select_short(pool, rule),
            }
        }
        None => Vec::new(),
    };
    Picks {
        long,
        short,
        retained,
        missing_categories: 0,
    }
}

fn select_buffered(
    ranked: impl Iterator<Item = Pick> + Clone,
    entry_n: usize,
    keep_n: usize,
    holds_side: impl Fn(usize) -> bool,
    retained: &mut [bool],
) -> Vec<Pick> {
    let mut selected = Vec::new();
    for pick in ranked
        .clone()
        .take(keep_n)
        .filter(|&(s, _, _)| holds_side(s))
        .take(entry_n)
    {
        retained[pick.0] = true;
        selected.push(pick);
    }
    let vacancies = entry_n - selected.len();
    selected.extend(ranked.filter(|&(s, _, _)| !retained[s]).take(vacancies));
    selected
}

fn select_grouped(
    select: &ResolvedSelect,
    candidates: &[Candidate],
    codes: &[u32],
    per_group_n: usize,
) -> Picks {
    let mut groups = BTreeMap::<u32, Vec<Candidate>>::new();
    let mut missing_categories = 0;
    for &(s, score) in candidates {
        if codes[s] == MISSING_CATEGORY {
            missing_categories += 1;
        } else {
            groups.entry(codes[s]).or_default().push((s, score));
        }
    }
    let mut long_pool = Vec::new();
    let mut short_pool = Vec::new();
    for bucket in groups.values() {
        let long_n = if select.long.is_some() {
            per_group_n.min(bucket.len())
        } else {
            0
        };
        long_pool.extend_from_slice(&bucket[..long_n]);
        if select.short.is_some() {
            short_pool.extend(bucket[long_n..].iter().rev().take(per_group_n).copied());
        }
    }
    rank(&mut long_pool);
    rank(&mut short_pool);
    let long = select
        .long
        .as_ref()
        .map_or_else(Vec::new, |rule| select_long(&long_pool, rule));
    let short = match &select.short {
        Some(ResolvedShort::Rule(rule)) => select_short(&short_pool, rule),
        _ => Vec::new(),
    };
    Picks {
        long,
        short,
        retained: None,
        missing_categories,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::SelectionGrouping;

    fn ids(picks: &[Pick]) -> Vec<usize> {
        picks.iter().map(|&(s, _, _)| s).collect()
    }

    #[test]
    fn explicit_shorts_follow_long_selection_and_match_long_keeps_legacy_overlap() {
        let candidates = [(0, 3.0), (1, 2.0), (2, -1.0), (3, -3.0)];
        let mut select = ResolvedSelect {
            long: Some(SelectionRule::TopN { n: 3 }),
            short: Some(ResolvedShort::Rule(SelectionRule::TopN { n: 3 })),
            grouping: None,
        };
        let picks = select_sides(&select, &candidates, None, None);
        assert_eq!(ids(&picks.long), [0, 1, 2]);
        assert_eq!(ids(&picks.short), [3]);
        select.short = Some(ResolvedShort::Rule(SelectionRule::TopPct { pct: 0.5 }));
        select.long = Some(SelectionRule::TopN { n: 2 });
        assert_eq!(
            ids(&select_sides(&select, &candidates, None, None).short),
            [3]
        );
        select.short = Some(ResolvedShort::Rule(SelectionRule::Threshold {
            min_score: 0.0,
        }));
        select.long = Some(SelectionRule::TopN { n: 3 });
        assert_eq!(
            ids(&select_sides(&select, &candidates, None, None).short),
            [3]
        );

        select.short = Some(ResolvedShort::MatchLong);
        let picks = select_sides(&select, &candidates, None, None);
        assert_eq!(ids(&picks.short), [3, 2]);
        assert!(
            select_sides(&select, &candidates[..1], None, None)
                .short
                .is_empty()
        );
        assert!(select_sides(&select, &[], None, None).short.is_empty());
        select.long = Some(SelectionRule::TopN { n: 0 });
        assert_eq!(
            ids(&select_sides(&select, &candidates, None, None).short),
            [3]
        );
    }

    #[test]
    fn buffers_keep_same_side_incumbents_and_fill_from_remaining_ranks() {
        let candidates = [(0, 5.0), (1, 4.0), (2, 3.0), (3, 2.0), (4, 1.0), (5, 0.0)];
        let drifted = [0.0, -0.2, 0.2, -0.2, 0.0, 0.0];
        let mut select = ResolvedSelect {
            long: Some(SelectionRule::TopNBuffer {
                entry_n: 2,
                keep_n: 3,
            }),
            short: Some(ResolvedShort::Rule(SelectionRule::TopNBuffer {
                entry_n: 2,
                keep_n: 3,
            })),
            grouping: None,
        };
        let picks = select_sides(&select, &candidates, None, Some(&drifted));
        assert_eq!(ids(&picks.long), [2, 0]);
        assert_eq!(ids(&picks.short), [3, 5]);
        assert_eq!(
            picks.retained.unwrap(),
            [false, false, true, true, false, false]
        );
        select.long = Some(SelectionRule::TopN { n: 4 });
        let picks = select_sides(&select, &candidates, None, Some(&drifted));
        assert_eq!(ids(&picks.short), [5, 4]);
        assert!(!picks.retained.unwrap().iter().any(|&keep| keep));

        select.long = None;
        let picks = select_sides(&select, &candidates, None, Some(&drifted));
        assert!(picks.long.is_empty());
        assert_eq!(ids(&picks.short), [3, 5]);
        select.long = Some(SelectionRule::TopNBuffer {
            entry_n: 2,
            keep_n: 3,
        });
        select.short = Some(ResolvedShort::Rule(SelectionRule::TopN { n: 5 }));
        let picks = select_sides(&select, &candidates, None, Some(&drifted));
        assert_eq!(ids(&picks.long), [2, 0]);
        assert_eq!(ids(&picks.short), [5, 4, 3, 1]);
    }

    #[test]
    fn groups_reserve_longs_before_global_cut_and_skip_missing_candidates() {
        let candidates = [
            (0, 10.0),
            (1, 9.0),
            (2, 8.0),
            (3, 6.0),
            (4, 5.0),
            (5, 4.0),
            (6, 4.0),
            (7, -1.0),
            (8, -8.0),
        ];
        let codes = [MISSING_CATEGORY, 0, 0, 1, 0, 1, 1, 2, MISSING_CATEGORY];
        let mut select = ResolvedSelect {
            long: Some(SelectionRule::TopN { n: 1 }),
            short: Some(ResolvedShort::Rule(SelectionRule::TopN { n: 2 })),
            grouping: Some(SelectionGrouping {
                field: "sector".into(),
                per_group_n: 2,
            }),
        };
        let picks = select_sides(&select, &candidates, Some(&codes), None);
        assert_eq!(ids(&picks.long), [1]);
        assert_eq!(ids(&picks.short), [6, 4]);
        assert_eq!(picks.missing_categories, 2);
        select.long = None;
        let picks = select_sides(&select, &candidates, Some(&codes), None);
        assert_eq!(ids(&picks.short), [7, 6]);
    }
}
