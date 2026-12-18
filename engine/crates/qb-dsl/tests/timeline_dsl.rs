use qb_data::{CategoricalColumn, MarketPanel, Timeframe};
use qb_dsl::{DslError, DurationUnit, Expr, analyze, eval, parse};
use std::collections::HashSet;

fn panel(market: &str, timeframe: Timeframe) -> MarketPanel {
    let dates = 50;
    let prices: Vec<f64> = (0..dates)
        .flat_map(|t| [100.0 + 2.0 * t as f64, 20.0 + t as f64])
        .collect();
    let mut panel = MarketPanel::from_prices(
        (0..dates).map(|t| format!("day-{t:04}")).collect(),
        vec![format!("{market}:AAA"), format!("{market}:SPY")],
        prices.clone(),
        prices,
        vec![0.0; dates * 2],
        [true, false].repeat(dates),
    );
    panel.market = market.into();
    panel.timeframe = timeframe;
    let hours = match timeframe {
        Timeframe::H4 => 4,
        Timeframe::D1 => 24,
        Timeframe::W1 => 168,
    };
    for (t, bar) in panel.bars.iter_mut().enumerate() {
        *bar = t as i64 * hours * 3_600_000;
    }
    panel.bar_to_idx = panel
        .bars
        .iter()
        .enumerate()
        .map(|(t, &bar)| (bar, t))
        .collect();
    panel
}

fn assert_same_values(panel: &MarketPanel, actual: &str, expected: &str) {
    let actual_values = eval(panel, actual).unwrap();
    let expected_values = eval(panel, expected).unwrap();
    assert_eq!(actual_values.len(), expected_values.len());
    for (i, (&a, &b)) in actual_values.iter().zip(&expected_values).enumerate() {
        assert!(
            a == b || (a.is_nan() && b.is_nan()),
            "{actual} vs {expected}, cell {i}: {a} vs {b}"
        );
    }
}

#[test]
fn lag_index_desugars_before_unary_and_supports_chaining() {
    let panel = panel("US", Timeframe::D1);
    for (indexed, explicit) in [
        ("close[0]", "close"),
        ("close[1]", "ts_delay(close, 1)"),
        ("-close[1]", "-(close[1])"),
        ("-close[1]", "-ts_delay(close, 1)"),
        ("ts_max(high, 20)[1]", "ts_delay(ts_max(high, 20), 1)"),
        ("close[1][2]", "ts_delay(ts_delay(close, 1), 2)"),
        (r#"close["5d"]"#, "ts_delay(close, '5d')"),
        (
            "let p = close[0]; (p + open)[2]",
            "ts_delay(close + open, 2)",
        ),
    ] {
        assert_eq!(
            parse(indexed).unwrap(),
            parse(explicit).unwrap(),
            "{indexed}"
        );
        assert_same_values(&panel, indexed, explicit);
    }
    assert_ne!(
        parse("-close[1]").unwrap(),
        parse("ts_delay(-close, 1)").unwrap()
    );
    assert_same_values(&panel, "-close[1]", "ts_delay(-close, 1)");
    let Expr::Call { args, .. } = parse(r#"close["5d"]"#).unwrap() else {
        panic!("expected ts_delay")
    };
    assert_eq!(
        args[1],
        Expr::Duration {
            n: 5,
            unit: DurationUnit::Day
        }
    );
}

#[test]
fn lag_index_rejects_non_literals_and_unclosed_brackets() {
    for expression in [
        "close[-1]",
        "close[+1]",
        "close[1.5]",
        "close[1.0]",
        "close[1e0]",
        "close[1 + 2]",
        "close[open]",
        "close[(1)]",
        "close[1",
        "close[",
        "close[]",
        "let k = 1; close[k]",
    ] {
        assert!(
            matches!(parse(expression), Err(DslError::Parse(_))),
            "{expression}"
        );
    }
    assert!(
        parse("close[1")
            .unwrap_err()
            .to_string()
            .contains("expected ']'")
    );
}

#[test]
fn durations_convert_for_every_market_and_timeframe() {
    for (market, day_h4, week_d1, week_h4) in [
        ("US", 2, 5, 10),
        ("CN", 2, 5, 10),
        ("HK", 2, 5, 10),
        ("CRYPTO", 6, 7, 42),
    ] {
        for (timeframe, day, week) in [
            (Timeframe::D1, Some(1), week_d1),
            (Timeframe::H4, Some(day_h4), week_h4),
            (Timeframe::W1, None, 1),
        ] {
            let panel = panel(market, timeframe);
            assert_same_values(
                &panel,
                r#"ts_mean(close, "1w")"#,
                &format!("ts_mean(close, {week})"),
            );
            assert_same_values(
                &panel,
                r#"close["1w"]"#,
                &format!("ts_delay(close, {week})"),
            );
            if let Some(bars) = day {
                assert_same_values(
                    &panel,
                    r#"ts_max(high, "5d")"#,
                    &format!("ts_max(high, {})", 5 * bars),
                );
                assert_same_values(
                    &panel,
                    "close['5d']",
                    &format!("ts_delay(close, {})", 5 * bars),
                );
            } else {
                let error = eval(&panel, r#"ts_max(high, "5d")"#)
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("finer than the 1w panel"),
                    "{market}: {error}"
                );
                assert_same_values(&panel, "close['2w']", "ts_delay(close, 2)");
            }
        }
    }
}

#[test]
fn durations_work_in_each_window_position() {
    let panel = panel("US", Timeframe::H4);
    for (with_duration, with_bars) in [
        ("ts_ret(close, '2d')", "ts_ret(close, 4)"),
        ("ts_rank(close, '2d')", "ts_rank(close, 4)"),
        ("ts_corr(close, high, '2d')", "ts_corr(close, high, 4)"),
        ("ts_ema(close, '2d')", "ts_ema(close, 4)"),
    ] {
        assert_same_values(&panel, with_duration, with_bars);
    }
}

#[test]
fn duration_errors_cover_units_literals_positions_and_overflow() {
    for unit in ["8h", "5m", "2q"] {
        let expr = format!("ts_mean(close, '{unit}')");
        let error = parse(&expr).unwrap_err().to_string();
        assert!(
            error.contains("v1 supports only 'd' and 'w'")
                && error.contains("use an integer bar count"),
            "{error}"
        );
    }
    for literal in ["0d", "-1d", "+1d", "1.5d", "d"] {
        for expression in [
            format!("ts_mean(close, '{literal}')"),
            format!("close['{literal}']"),
        ] {
            assert!(
                parse(&expression)
                    .unwrap_err()
                    .to_string()
                    .contains("positive integer"),
                "{expression}"
            );
        }
    }
    for expression in [
        "'5d'",
        "-'5d'",
        "'5d' + close",
        "close > '5d'",
        "abs('5d')",
        "where(close, '5d', 0)",
        "ts_mean('5d', 3)",
        "ts_mean(close, +'5d')",
        "ts_corr(close, '5d', 3)",
        "ts_mean(close, '5d' + 1)",
        "let d = '5d'; close",
        "ref('US:SPY', '5d')",
        "close['5d'][1] + 'SPY'",
    ] {
        assert!(parse(expression).is_err(), "{expression}");
        assert!(analyze(expression).is_err(), "{expression}");
    }
    let h4 = panel("CRYPTO", Timeframe::H4);
    for unit in ["d", "w"] {
        let expression = format!("close['{}{unit}']", usize::MAX);
        assert!(parse(&expression).is_ok());
        assert!(
            eval(&h4, &expression)
                .unwrap_err()
                .to_string()
                .contains("overflows the bar count")
        );
    }
    assert!(parse(&format!("close['{}0d']", usize::MAX)).is_err());
}

#[test]
fn ref_broadcasts_the_non_member_column_and_composes_with_windows() {
    let panel = panel("US", Timeframe::D1);
    for expression in [
        r#"ref("US:SPY", close)"#,
        "ref('US:SPY', close)",
        "ref('spy', close)",
    ] {
        let actual = eval(&panel, expression).unwrap();
        let expected: Vec<_> = panel
            .close
            .chunks_exact(2)
            .flat_map(|row| [row[1]; 2])
            .collect();
        assert_eq!(actual, expected);
    }
    assert_same_values(
        &panel,
        r#"ts_mean(ref("US:SPY", close), 3)"#,
        r#"ref("US:SPY", ts_mean(close, 3))"#,
    );
    assert_same_values(
        &panel,
        r#"ref("US:SPY", ts_mean(close, "3d"))"#,
        r#"ref("US:SPY", ts_mean(close, 3))"#,
    );
}

#[test]
fn ref_rejects_invalid_arguments_cross_sections_and_missing_symbols() {
    let mut panel = panel("US", Timeframe::D1);
    panel.categorical.insert(
        "sector".into(),
        CategoricalColumn {
            dict: vec!["a".into()],
            codes: vec![0; panel.close.len()],
        },
    );
    let error = eval(&panel, "ref('US:MISSING', close)")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("US:MISSING") && error.contains("missing from the panel"),
        "{error}"
    );
    assert!(
        eval(&panel, "ref('US:SPY', sector)")
            .unwrap_err()
            .to_string()
            .contains("categorical")
    );
    for expression in [
        "ref(close, close)",
        "ref(1, close)",
        "ref('', close)",
        "ref('  ', close)",
        "ref('US:SPY')",
        "ref('US:SPY', close, open)",
        "ref(+'US:SPY', close)",
    ] {
        assert!(
            matches!(parse(expression), Err(DslError::InvalidArgs { .. })),
            "{expression}"
        );
    }
    for expression in [
        "ref('US:SPY', cs_rank(close))",
        "ref('US:SPY', ts_mean(group_demean(close, sector), 3))",
        "let ranked = cs_rank(close); ref('US:SPY', -ranked)",
        "ref('US:SPY', ref('US:AAA', cs_neutralize(close, sector)))",
    ] {
        assert!(
            parse(expression)
                .unwrap_err()
                .to_string()
                .contains("cross-sectional"),
            "{expression}"
        );
    }
    for expression in ["ref('US:SPY, close)", "ref(\"US:SPY, close)"] {
        assert!(
            matches!(parse(expression), Err(DslError::Lex { msg, .. }) if msg.contains("unterminated string literal"))
        );
    }
}

#[test]
fn ref_analysis_and_cse_follow_expanded_bindings() {
    let expression = "let s = ref('US:SPY', adv20['2d']); let a = ref('US:AAA', ret); s + a + s";
    let analysis = analyze(expression).unwrap();
    assert_eq!(analysis.extra_symbols, ["US:AAA", "US:SPY"]);
    assert_eq!(analysis.fields, ["adv20", "ret"]);
    assert_eq!(analysis.requires, ["close", "volume"]);
    assert!(!analysis.cross_sectional);
    assert!(
        analyze("cs_rank(ref('US:SPY', close) + close)")
            .unwrap()
            .cross_sectional
    );
    assert!(
        analyze("let unused = ref('US:SPY', close); close")
            .unwrap()
            .extra_symbols
            .is_empty()
    );

    let panel = panel("US", Timeframe::D1);
    assert_same_values(
        &panel,
        r#"let s = ref('US:SPY', close["2d"]); s + s + ref("US:SPY", ts_delay(close, '2d'))"#,
        "ref('US:SPY', ts_delay(close, 2)) * 3",
    );
    let keys: HashSet<_> = [
        r#"ref("US:SPY", close["2d"])"#,
        "ref('US:SPY', ts_delay(close, '02d'))",
        "ref('US:SPY', close['2w'])",
        "ref('US:AAA', close['2d'])",
    ]
    .into_iter()
    .map(|e| parse(e).unwrap())
    .collect();
    assert_eq!(keys.len(), 3);

    let budget = |n| {
        format!(
            "let a = ref('US:SPY', close['2d']); f({})",
            vec!["a"; n].join(",")
        )
    };
    assert!(parse(&budget(1_998)).is_ok());
    assert!(matches!(parse(&budget(1_999)), Err(DslError::Parse(msg)) if msg.contains("10000")));
}

#[test]
fn unimplemented_timeline_functions_report_unknown_function_before_literal_errors() {
    let panel = panel("US", Timeframe::D1);
    let expression = r#"tf("1d", close)"#;
    assert!(parse(expression).is_ok());
    assert!(analyze(expression).is_ok());
    assert!(matches!(
        eval(&panel, expression),
        Err(DslError::InvalidArgs { func, msg })
            if func == "tf" && msg.contains("strictly coarser")
    ));
    let intraday = r#"intraday("5m", close, "mean")"#;
    assert!(matches!(parse(intraday), Ok(Expr::Intraday { .. })));
    assert_eq!(analyze(intraday).unwrap().intraday_refs.len(), 1);
    assert!(matches!(
        eval(&panel, intraday),
        Err(DslError::InvalidArgs { func, msg })
            if func == "intraday" && msg.contains("调用方未提供盘中聚合结果")
    ));
    for (expression, name) in [
        ("unregistered('8h', close)", "unregistered"),
    ] {
        assert!(
            matches!(parse(expression), Err(DslError::UnknownSymbol(symbol)) if symbol == name)
        );
        assert!(
            matches!(analyze(expression), Err(DslError::UnknownSymbol(symbol)) if symbol == name)
        );
        assert!(
            matches!(eval(&panel, expression), Err(DslError::UnknownSymbol(symbol)) if symbol == name)
        );
    }
}
