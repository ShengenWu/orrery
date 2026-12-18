use qb_data::{CategoricalColumn, MISSING_CATEGORY, MarketPanel};
use qb_dsl::{DslError, analyze, eval, parse};

const TOL: f64 = 1e-10;
const NA: f64 = f64::NAN;
const MISSING: u32 = MISSING_CATEGORY;

fn panel(n: usize, close: &[f64]) -> MarketPanel {
    MarketPanel::from_prices(
        (0..close.len() / n)
            .map(|t| format!("2024-01-{:02}", t + 1))
            .collect(),
        (0..n).map(|s| format!("US:S{s}")).collect(),
        close.to_vec(),
        close.to_vec(),
        vec![0.0; close.len()],
        vec![true; close.len()],
    )
}

fn category(p: &mut MarketPanel, name: &str, levels: usize, codes: &[u32]) {
    p.categorical.insert(
        name.into(),
        CategoricalColumn {
            dict: (0..levels).map(|i| format!("level-{i}")).collect(),
            codes: codes.to_vec(),
        },
    );
}

fn assert_values(actual: &[f64], expected: &[f64]) {
    assert_eq!(actual.len(), expected.len());
    for (i, (&a, &e)) in actual.iter().zip(expected).enumerate() {
        assert!(
            (e.is_nan() && a.is_nan()) || (a - e).abs() < TOL,
            "cell {i}: got {a}, expected {e}"
        );
    }
}

#[test]
fn let_expands_sequentially_without_leaking_bindings() {
    let p = panel(2, &[1.0, 2.0, 3.0, 4.0]);
    let expression = "let a = close + 1; let b = a * 2; let window = 1; ts_delay(b, window) + a";
    assert_eq!(
        parse(expression).unwrap(),
        parse("ts_delay((close + 1) * 2, 1) + (close + 1)").unwrap()
    );
    let analysis = analyze(expression).unwrap();
    assert_eq!(analysis.fields, ["close"]);
    assert_eq!(analysis.requires, ["close"]);
    assert!(!analysis.cross_sectional);
    assert_values(&eval(&p, expression).unwrap(), &[NA, NA, 8.0, 11.0]);
    assert_eq!(
        parse("let unused = volume; close").unwrap(),
        parse("close").unwrap()
    );
}

#[test]
fn let_rejects_invalid_syntax_and_names() {
    for (expression, reason) in [
        ("let a = b; let b = close; a", "before its definition"),
        ("let a = b; let b = close; 1", "before its definition"),
        ("let a = a; close", "before its definition"),
        ("let a = 1; let A = 2; a", "duplicate"),
        ("let let = 1; close", "reserved"),
        ("let close = 1; close", "reserved"),
        ("let adv20 = 1; close", "reserved"),
        ("let vwap = 1; close", "reserved"),
        ("let a = 1", "expected ';'"),
        ("let a = 1;", "unexpected token Eof"),
        ("let a == 1; close", "expected '='"),
        ("abs(let a = 1; a)", "must precede"),
        ("let a = (let b = 1; b); a", "must precede"),
        ("let a = ts_delay(close, -1); 1", "lookahead"),
    ] {
        assert!(
            parse(expression).unwrap_err().to_string().contains(reason),
            "{expression}: expected {reason}"
        );
    }
    for builtin in [
        "abs",
        "log",
        "sign",
        "min",
        "max",
        "clip",
        "where",
        "ts_delay",
        "ts_delta",
        "ts_ret",
        "ts_mean",
        "ts_ema",
        "ts_std",
        "ts_sum",
        "ts_min",
        "ts_max",
        "ts_rank",
        "ts_corr",
        "cs_demean",
        "cs_zscore",
        "cs_rank",
        "cs_neutralize",
        "group_demean",
        "group_zscore",
        "group_rank",
    ] {
        assert!(matches!(
            parse(&format!("let {builtin} = 1; close")),
            Err(DslError::Parse(msg)) if msg.contains("reserved")
        ));
    }
}

#[test]
fn let_budget_counts_expanded_nodes_before_cloning() {
    let mut expression = String::from("let a0 = close + close; ");
    for i in 1..32 {
        expression.push_str(&format!("let a{i} = a{} + a{}; ", i - 1, i - 1));
    }
    expression.push_str("a31");
    assert!(matches!(parse(&expression), Err(DslError::Parse(msg)) if msg.contains("10000")));

    // Three nodes in the definition, one in the call, and three per expanded argument.
    let with_args = |n| format!("let a = close + close; f({})", vec!["a"; n].join(","));
    assert!(parse(&with_args(3_332)).is_ok());
    assert!(matches!(parse(&with_args(3_333)), Err(DslError::Parse(msg)) if msg.contains("10000")));
}

#[test]
fn let_checks_panel_field_conflicts_and_resolves_group_aliases() {
    let mut p = panel(4, &[1.0, 3.0, 6.0, 10.0]);
    p.extra.insert("market_cap".into(), vec![1e12; 4]);
    category(&mut p, "sector", 2, &[0, 0, 1, 1]);
    for field in ["market_cap", "sector"] {
        let expression = format!("let {field} = 1; close");
        assert!(parse(&expression).is_ok());
        let error = eval(&p, &expression).unwrap_err().to_string();
        assert!(
            error.contains(field) && error.contains("panel field"),
            "{error}"
        );
    }

    let expression = "let g = sector; group_demean(close, g)";
    let analysis = analyze(expression).unwrap();
    assert_eq!(analysis.fields, ["close", "sector"]);
    assert_eq!(analysis.requires, ["close", "sector"]);
    assert!(analysis.cross_sectional);
    assert_values(&eval(&p, expression).unwrap(), &[-1.0, 1.0, -2.0, 2.0]);
}

#[test]
fn categorical_values_are_rejected_outside_supported_argument_positions() {
    let mut p = panel(2, &[1.0, 2.0]);
    category(&mut p, "sector", 1, &[0, 0]);
    for expression in [
        "sector + 1",
        "sector == sector",
        "-sector",
        "abs(sector)",
        "min(close, sector)",
        "clip(close, 0, sector)",
        "where(sector, 1, 0)",
        "where(1, sector, 0)",
        "cs_rank(sector)",
        "ts_delay(sector, 1)",
        "ts_delay(close, sector)",
        "ts_sum(sector, 2)",
        "ts_rank(sector, 2)",
        "ts_corr(close, sector, 2)",
        "sector",
        "let g = sector; g",
        "group_demean(sector, sector)",
        "group_demean(close, volume)",
        "group_demean(close, 1)",
        "group_demean(close, +sector)",
        "let g = +sector; group_rank(close, g)",
        "cs_neutralize(sector, volume)",
        "cs_neutralize(close, +sector)",
    ] {
        assert!(
            matches!(eval(&p, expression), Err(DslError::InvalidArgs { .. })),
            "{expression} should reject a wrongly typed value"
        );
    }
    for expression in [
        "group_demean(close)",
        "group_rank(close, sector, sector)",
        "group_zscore()",
        "cs_neutralize(close)",
    ] {
        assert!(
            matches!(eval(&p, expression), Err(DslError::InvalidArgs { .. })),
            "{expression}"
        );
    }
}

#[test]
fn group_ops_match_independent_statistics_and_mask_each_date() {
    let mut p = panel(
        10,
        &[
            0.0,
            1.0,
            1.0,
            90.0,
            4.0,
            4.0,
            5.0,
            8.0,
            -1e6,
            f64::INFINITY,
            2.0,
            6.0,
            10.0,
            12.0,
            NA,
            6.0,
            7.0,
            8.0,
            1e6,
            5.0,
        ],
    );
    category(
        &mut p,
        "sector",
        4,
        &[
            0, 0, 0, 0, 1, 1, 2, MISSING, 0, 1, 1, 1, 0, 0, 1, 2, MISSING, MISSING, 1, 3,
        ],
    );
    p.member[8] = false;
    p.member[18] = false;

    // The first group has median 1 and MAD 0.5. The largest value is clipped before z-scoring.
    let clipped = [0.0, 1.0, 1.0, 1.0 + 3.0 * 1.4826 * 0.5];
    let mean = clipped.iter().sum::<f64>() / 4.0;
    let sd = (clipped.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / 3.0).sqrt();
    let [z0, z1, z2, z3] = clipped.map(|v| (v - mean) / sd);
    let z = 1.0 / 2.0_f64.sqrt();
    for (op, expected) in [
        (
            "group_demean",
            [
                -23.0, -22.0, -22.0, 67.0, 0.0, 0.0, NA, NA, NA, NA, -2.0, 2.0, -1.0, 1.0, NA, NA,
                NA, NA, NA, NA,
            ],
        ),
        (
            "group_rank",
            [
                0.125, 0.375, 0.625, 0.875, 0.25, 0.75, NA, NA, NA, NA, 0.25, 0.75, 0.25, 0.75, NA,
                NA, NA, NA, NA, NA,
            ],
        ),
        (
            "group_zscore",
            [
                z0, z1, z2, z3, NA, NA, NA, NA, NA, NA, -z, z, -z, z, NA, NA, NA, NA, NA, NA,
            ],
        ),
    ] {
        let expression = format!("{op}(close, sector)");
        assert!(analyze(&expression).unwrap().cross_sectional);
        assert_values(&eval(&p, &expression).unwrap(), &expected);
    }
    category(&mut p, "empty", 0, &[MISSING; 20]);
    assert_values(&eval(&p, "group_demean(1, empty)").unwrap(), &[NA; 20]);
}

#[test]
fn neutralize_matches_single_numeric_ols_and_single_category_demeaning() {
    let x = [2.0, 7.0, 1.0, 6.0, 5.0, 8.0];
    let y = [9.0, 9.0, 3.0, 7.0, 2.0, 11.0];
    let mut p = panel(6, &y);
    p.extra.insert("size".into(), x.to_vec());
    category(&mut p, "sector", 3, &[1, 2, 1, 2, 1, 2]);

    let mx = x.iter().sum::<f64>() / x.len() as f64;
    let my = y.iter().sum::<f64>() / y.len() as f64;
    let b = x
        .iter()
        .zip(y)
        .map(|(x, y)| (x - mx) * (y - my))
        .sum::<f64>()
        / x.iter().map(|x| (x - mx).powi(2)).sum::<f64>();
    let a = my - b * mx;
    let expected = std::array::from_fn::<_, 6, _>(|i| y[i] - (a + b * x[i]));
    let expression = "cs_neutralize(close, size)";
    assert!(analyze(expression).unwrap().cross_sectional);
    assert_values(&eval(&p, expression).unwrap(), &expected);
    assert_values(
        &eval(&p, "cs_neutralize(close, sector)").unwrap(),
        &eval(&p, "group_demean(close, sector)").unwrap(),
    );
    assert_values(
        &eval(&p, "cs_neutralize(close, 1, 0, 1e-15 * size)").unwrap(),
        &y.map(|v| v - my),
    );
}

#[test]
fn neutralize_projects_away_mixed_exposures_with_rank_deficiency_and_large_scale() {
    let mut p = panel(6, &[4.0, 1.0, 8.0, 9.0, 6.0, 13.0]);
    let size = [1.0, 3.0, 5.0, 2.0, 4.0, 6.0];
    p.extra.insert("size".into(), size.to_vec());
    p.extra
        .insert("market_cap".into(), size.map(|v| 1e12 + v).to_vec());
    category(&mut p, "sector", 5, &[1, 1, 1, 3, 3, 3]);
    let simple = eval(&p, "cs_neutralize(close, sector, size)").unwrap();
    assert_values(
        &simple,
        &[
            5.0 / 3.0,
            -10.0 / 3.0,
            5.0 / 3.0,
            5.0 / 3.0,
            -10.0 / 3.0,
            5.0 / 3.0,
        ],
    );
    for exposure in [[1.0; 6], [0.0, 0.0, 0.0, 1.0, 1.0, 1.0], size] {
        let dot = simple.iter().zip(exposure).map(|(u, v)| u * v).sum::<f64>();
        assert!(
            dot.abs() < TOL,
            "exposure {exposure:?}: residual dot product {dot}"
        );
    }
    for formula in [
        "cs_neutralize(close, 2 * size + 3, size, sector, sector, 1)",
        "let cap = market_cap; cs_neutralize(close, sector, cap)",
        "cs_neutralize(close + 1e12, sector, market_cap)",
    ] {
        assert_values(&eval(&p, formula).unwrap(), &simple);
    }
}

#[test]
fn neutralize_masks_invalid_samples_and_dates_without_residual_degrees_of_freedom() {
    let mut p = panel(
        8,
        &[
            1.0, 3.0, 5.0, 10.0, NA, 7.0, 11.0, 12.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 1.0,
            2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0,
        ],
    );
    p.extra.insert(
        "size".into(),
        [
            0.0, 1.0, 2.0, 0.0, 1.0, NA, 2.0, 3.0, 0.0, 1.0, 2.0, NA, NA, NA, NA, NA, 0.0, NA, NA,
            NA, NA, NA, NA, NA,
        ]
        .to_vec(),
    );
    category(
        &mut p,
        "sector",
        4,
        &[
            2, 2, 2, 3, 2, 2, MISSING, 2, 0, 1, 3, 3, 3, 3, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    p.member[7] = false;
    let mut expected = [NA; 24];
    expected[..4].fill(0.0);
    assert_values(
        &eval(&p, "cs_neutralize(close, size, sector)").unwrap(),
        &expected,
    );
}

#[test]
fn neutralize_checks_combined_dictionary_cardinality_before_evaluating() {
    let mut p = panel(3, &[1.0, 2.0, 3.0]);
    category(&mut p, "too_wide", 257, &[0, 0, 0]);
    category(&mut p, "at_limit", 256, &[0, 0, 0]);
    category(&mut p, "small", 2, &[0, 0, 0]);

    assert_values(
        &eval(&p, "cs_neutralize(close, at_limit)").unwrap(),
        &[-1.0, 0.0, 1.0],
    );
    for (formula, message) in [
        (
            "let g = too_wide; cs_neutralize(abs(unknown), g)",
            "'too_wide' (257 levels)",
        ),
        (
            "cs_neutralize(close, at_limit, 1)",
            "'at_limit' (256 levels)",
        ),
        (
            "cs_neutralize(close, at_limit, small)",
            "'small' (2 levels)",
        ),
    ] {
        assert!(
            matches!(
                eval(&p, formula),
                Err(DslError::InvalidArgs { func, msg }) if func == "cs_neutralize"
                    && msg.contains(message) && msg.contains("exceeds 256")
            ),
            "{formula}"
        );
    }
    let args = vec!["1"; 257].join(",");
    assert!(matches!(
        eval(&p, &format!("cs_neutralize(close, {args})")),
        Err(DslError::InvalidArgs { msg, .. }) if msg.contains("257 numeric columns")
            && msg.contains("cardinality 257")
    ));
}
