use super::{
    BinOp, DslError, Expr, Function, IntradayReducer, Timeframe, Window, check_arity,
    extract_positive_window, parse_duration, parse_with_bindings, truth,
};
use qb_data::MarketPanel;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

pub trait StateVars {
    fn pos(&self, symbol_idx: usize, name: &str) -> f64;
    fn portfolio(&self, name: &str) -> f64;
    fn portfolio_window(&self, name: &str, n: usize) -> f64;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StateVar(StateVarKind);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum StateVarKind {
    Pos(String),
    Portfolio(String),
    PortfolioWindow(String, Window),
}

impl StateVar {
    pub(super) fn parse(scope: &str, name: String, window: Option<Expr>) -> Result<Self, DslError> {
        let var = match (scope, name.as_str(), window) {
            (
                "pos",
                "side" | "units" | "entry_price" | "last_entry_price" | "avg_price" | "peak_price"
                | "trough_price" | "return" | "bars_held" | "mfe" | "mae" | "mfe_atr" | "mae_atr",
                None,
            ) => StateVarKind::Pos(name),
            ("portfolio", "nav" | "drawdown" | "gross" | "net", None) => {
                StateVarKind::Portfolio(name)
            }
            ("portfolio", "ret" | "vol", Some(arg)) => {
                let qualified = format!("{scope}.{name}");
                let arg = match arg {
                    Expr::Str(literal) => parse_duration(&qualified, &literal)?,
                    other => other,
                };
                StateVarKind::PortfolioWindow(name, extract_positive_window(&qualified, &arg)?)
            }
            _ => return Err(DslError::UnknownSymbol(format!("{scope}.{name}"))),
        };
        Ok(Self(var))
    }

    pub(super) fn is_pos(&self) -> bool {
        matches!(self.0, StateVarKind::Pos(_))
    }
}

fn pointwise_arity(name: &str) -> Option<usize> {
    match Function::from_name(name)? {
        Function::UnaryPlus | Function::UnaryMath => Some(1),
        Function::BinaryMath => Some(2),
        Function::TernaryMath => Some(3),
        _ => None,
    }
}

pub(super) fn validate_locations(expr: &Expr, allowed: bool) -> Result<(), DslError> {
    match expr {
        Expr::State(_) if !allowed => Err(DslError::StateInPanelOperator),
        Expr::UnaryNeg(inner) | Expr::UnaryNot(inner) => validate_locations(inner, allowed),
        Expr::Binary { lhs, rhs, .. } => {
            validate_locations(lhs, allowed)?;
            validate_locations(rhs, allowed)
        }
        Expr::Tf { child, .. } | Expr::Intraday { child, .. } => validate_locations(child, false),
        Expr::Call { name, args } => {
            let allowed = allowed && pointwise_arity(name).is_some();
            args.iter()
                .try_for_each(|arg| validate_locations(arg, allowed))
        }
        _ => Ok(()),
    }
}

/// Check shape and window conversions against source metadata without opening
/// any bars. Categorical columns can only appear in the corresponding operands.
pub fn validate_strategy_expression(
    input: &str,
    market: &str,
    timeframe: Timeframe,
    categorical: &[String],
) -> Result<(), DslError> {
    let parsed = parse_with_bindings(
        input,
        categorical.iter().map(String::as_str).collect(),
        false,
    )?;
    let numeric = |what: &str| DslError::InvalidArgs {
        func: what.into(),
        msg: "expected a numeric value; found a categorical field".into(),
    };
    let check_bindings = |names: &[String]| {
        if let Some(name) = names.iter().find(|name| categorical.contains(name)) {
            return Err(DslError::Parse(format!(
                "let binding '{name}' conflicts with a panel field"
            )));
        }
        Ok(())
    };
    fn visit(
        expr: &Expr,
        market: &str,
        timeframe: Timeframe,
        categorical: &[String],
        check_bindings: &impl Fn(&[String]) -> Result<(), DslError>,
    ) -> Result<bool, DslError> {
        let kind = |expr| visit(expr, market, timeframe, categorical, check_bindings);
        let required = |arg, func: &str, expected| {
            if kind(arg)? == expected {
                Ok(())
            } else {
                let msg = if expected {
                    "expected a categorical field"
                } else {
                    "expected a numeric value; found a categorical field"
                };
                Err(DslError::InvalidArgs {
                    func: func.into(),
                    msg: msg.into(),
                })
            }
        };
        match expr {
            Expr::Field(name) => return Ok(categorical.contains(name)),
            Expr::State(StateVar(StateVarKind::PortfolioWindow(name, window))) => {
                window.clone().resolve(name, timeframe, market)?;
            }
            Expr::UnaryNeg(arg) | Expr::UnaryNot(arg) => required(arg, "unary operator", false)?,
            Expr::Binary { lhs, rhs, .. } => {
                required(lhs, "binary operator", false)?;
                required(rhs, "binary operator", false)?;
            }
            Expr::Tf {
                target,
                child,
                bindings,
            } => {
                super::validate_tf_target(timeframe, *target)?;
                check_bindings(bindings)?;
                if visit(child, market, *target, categorical, check_bindings)? {
                    return Err(DslError::InvalidArgs {
                        func: "tf".into(),
                        msg: "expected a numeric value".into(),
                    });
                }
            }
            Expr::Intraday {
                child, bindings, ..
            } => {
                check_bindings(bindings)?;
                required(child, "intraday", false)?;
            }
            Expr::Call { name, args } => {
                let function = Function::from_name(name)
                    .ok_or_else(|| DslError::UnknownSymbol(name.clone()))?;
                if matches!(function, Function::ClassicRolling) {
                    let (window, _) = super::classic::rolling_args(name, args)?;
                    window.resolve(name, timeframe, market)?;
                    required(&args[0], name, false)?;
                } else if matches!(function, Function::Scale) {
                    super::classic::scale_args(name, args)?;
                    required(&args[0], name, false)?;
                } else if let Some(arity) = function.window_arity() {
                    super::classic::check_window_arity(name, args, arity)?;
                    extract_positive_window(name, &args[arity - 1])?
                        .resolve(name, timeframe, market)?;
                    for arg in &args[..arity - 1] {
                        required(arg, name, false)?;
                    }
                } else if let Some(arity) = pointwise_arity(name) {
                    check_arity(name, args, arity)?;
                    for arg in args {
                        required(arg, name, false)?;
                    }
                } else {
                    match function {
                        Function::Ref => required(super::ref_arguments(args)?.1, name, false)?,
                        Function::CrossSection(_) => {
                            check_arity(name, args, 1)?;
                            required(&args[0], name, false)?;
                        }
                        Function::Group(_) => {
                            check_arity(name, args, 2)?;
                            required(&args[0], name, false)?;
                            required(&args[1], name, true)?;
                        }
                        Function::Neutralize if args.len() >= 2 => {
                            required(&args[0], name, false)?;
                            for arg in &args[1..] {
                                kind(arg)?;
                            }
                        }
                        Function::Neutralize => {
                            return Err(DslError::InvalidArgs {
                                func: name.into(),
                                msg: "expected a numeric response and at least one regressor"
                                    .into(),
                            });
                        }
                        _ => unreachable!(),
                    }
                }
            }
            _ => {}
        }
        Ok(false)
    }
    check_bindings(&parsed.bindings)?;
    if visit(
        &parsed.expr,
        market,
        timeframe,
        categorical,
        &check_bindings,
    )? {
        return Err(numeric("formula result"));
    }
    Ok(())
}

#[derive(Debug)]
pub struct StatefulExpr {
    /// Standalone DSL formulas for the maximal panel-dependent, state-free subtrees.
    pub slots: Vec<String>,
    pub uses_pos: bool,
    pub uses_portfolio: bool,
    bindings: Vec<String>,
    root: Scalar,
}

#[derive(Debug)]
enum Scalar {
    Constant(f64),
    Slot(usize),
    Pos(String),
    Portfolio(String),
    PortfolioWindow(String, usize),
    Neg(Box<Self>),
    Not(Box<Self>),
    Binary(BinOp, Box<Self>, Box<Self>),
    Math(String, Vec<Self>),
}

impl StatefulExpr {
    pub fn validate_main_bindings(&self, panel: &MarketPanel) -> Result<(), DslError> {
        super::check_bindings(panel, &self.bindings)
    }

    pub fn eval_scalar(
        &self,
        t: usize,
        s: Option<usize>,
        slot_matrices: &[&[f64]],
        n_symbols: usize,
        state: &dyn StateVars,
    ) -> f64 {
        self.root
            .eval(s, s.map(|s| t * n_symbols + s), slot_matrices, state)
    }
}

impl Scalar {
    fn eval(
        &self,
        symbol: Option<usize>,
        index: Option<usize>,
        slots: &[&[f64]],
        state: &dyn StateVars,
    ) -> f64 {
        let value = |node: &Self| node.eval(symbol, index, slots, state);
        match self {
            Self::Constant(v) => *v,
            Self::Slot(slot) => index.map_or(f64::NAN, |i| slots[*slot][i]),
            Self::Pos(name) => symbol.map_or(f64::NAN, |s| state.pos(s, name)),
            Self::Portfolio(name) => state.portfolio(name),
            Self::PortfolioWindow(name, n) => state.portfolio_window(name, *n),
            Self::Neg(child) => -value(child),
            Self::Not(child) => f64::from(!truth(value(child))),
            Self::Binary(op, lhs, rhs) => op.eval(value(lhs), value(rhs)),
            Self::Math(name, args) => {
                let mut values = [0.0; 3];
                for (out, arg) in values.iter_mut().zip(args) {
                    *out = value(arg);
                }
                let [a, b, c] = values;
                match name.as_str() {
                    "+" => a,
                    "abs" => a.abs(),
                    "sqrt" => a.sqrt(),
                    "exp" => super::finite_exp(a),
                    "tanh" => a.tanh(),
                    "pow" => super::safe_pow(a, b),
                    "log" if a > 0.0 => a.ln(),
                    "sign" if a.is_finite() => f64::from(a > 0.0) - f64::from(a < 0.0),
                    "min" => a.min(b),
                    "max" => a.max(b),
                    "clip" if a.is_finite() => a.max(b).min(c),
                    "where" if a.is_finite() => {
                        if a > 0.0 {
                            b
                        } else {
                            c
                        }
                    }
                    _ => f64::NAN,
                }
            }
        }
    }
}

pub fn compile_stateful(
    input: &str,
    market: &str,
    timeframe: Timeframe,
) -> Result<StatefulExpr, DslError> {
    let parsed = parse_with_bindings(input, HashSet::new(), true)?;
    let mut compiler = Compiler {
        market,
        timeframe,
        slots: Vec::new(),
        indices: HashMap::new(),
    };
    let root = compiler.compile(&parsed.expr)?;
    Ok(StatefulExpr {
        slots: compiler.slots,
        uses_pos: parsed.uses_pos,
        uses_portfolio: parsed.uses_portfolio,
        bindings: parsed.bindings,
        root,
    })
}

struct Compiler<'a, 'e> {
    market: &'a str,
    timeframe: Timeframe,
    slots: Vec<String>,
    indices: HashMap<&'e Expr, usize>,
}

impl<'e> Compiler<'_, 'e> {
    fn compile(&mut self, expr: &'e Expr) -> Result<Scalar, DslError> {
        if deps(expr) == (false, true) {
            let index = *self.indices.entry(expr).or_insert_with(|| {
                let mut formula = String::new();
                render(expr, &mut formula);
                self.slots.push(formula);
                self.slots.len() - 1
            });
            return Ok(Scalar::Slot(index));
        }

        Ok(match expr {
            Expr::Number(value) => Scalar::Constant(*value),
            Expr::Bool(value) => Scalar::Constant(f64::from(*value)),
            Expr::State(var) => match &var.0 {
                StateVarKind::Pos(name) => Scalar::Pos(name.clone()),
                StateVarKind::Portfolio(name) => Scalar::Portfolio(name.clone()),
                StateVarKind::PortfolioWindow(name, window) => {
                    let n = window.clone().resolve(name, self.timeframe, self.market)?;
                    Scalar::PortfolioWindow(name.clone(), n)
                }
            },
            Expr::UnaryNeg(child) => Scalar::Neg(Box::new(self.compile(child)?)),
            Expr::UnaryNot(child) => Scalar::Not(Box::new(self.compile(child)?)),
            Expr::Binary { op, lhs, rhs } => Scalar::Binary(
                *op,
                Box::new(self.compile(lhs)?),
                Box::new(self.compile(rhs)?),
            ),
            Expr::Call { name, args } => {
                let arity =
                    pointwise_arity(name).ok_or_else(|| DslError::UnknownSymbol(name.clone()))?;
                check_arity(name, args, arity)?;
                Scalar::Math(
                    name.clone(),
                    args.iter()
                        .map(|arg| self.compile(arg))
                        .collect::<Result<_, _>>()?,
                )
            }
            _ => unreachable!("non-scalar expression belongs in a panel slot"),
        })
    }
}

fn deps(expr: &Expr) -> (bool, bool) {
    let combine = |(state, panel): (bool, bool), (other_state, other_panel)| {
        (state || other_state, panel || other_panel)
    };
    match expr {
        Expr::State(_) => (true, false),
        Expr::Field(_) | Expr::Tf { .. } | Expr::Intraday { .. } => (false, true),
        Expr::UnaryNeg(child) | Expr::UnaryNot(child) => deps(child),
        Expr::Binary { lhs, rhs, .. } => combine(deps(lhs), deps(rhs)),
        Expr::Call { name, args } if pointwise_arity(name).is_some() => {
            args.iter().map(deps).fold((false, false), combine)
        }
        Expr::Call { .. } => (false, true),
        _ => (false, false),
    }
}

// Render the expanded AST with explicit grouping. Duration and string nodes have
// different syntax from fields. Local binding names retain collision checks on
// the supplying panel even after all of their uses have been expanded.
fn render(expr: &Expr, out: &mut String) {
    let quoted = |s: &str, out: &mut String| {
        let quote = if s.contains('"') { '\'' } else { '"' };
        write!(out, "{quote}{s}{quote}").unwrap();
    };
    let render_body = |child: &Expr, bindings: &[String], out: &mut String| {
        for name in bindings {
            write!(out, "let {name} = 0; ").unwrap();
        }
        render(child, out);
    };
    match expr {
        Expr::Number(v) if v.is_infinite() => out.push_str("1e309"),
        Expr::Number(v) => write!(out, "{v}").unwrap(),
        Expr::Bool(v) => write!(out, "{v}").unwrap(),
        Expr::Duration { n, unit } => {
            let suffix = match unit {
                super::DurationUnit::Day => 'd',
                super::DurationUnit::Week => 'w',
            };
            write!(out, "\"{n}{suffix}\"").unwrap();
        }
        Expr::Str(s) => quoted(s, out),
        Expr::Field(name) => out.push_str(name),
        Expr::UnaryNeg(child) | Expr::UnaryNot(child) => {
            out.push_str(if matches!(expr, Expr::UnaryNeg(_)) {
                "-("
            } else {
                "not("
            });
            render(child, out);
            out.push(')');
        }
        Expr::Binary { op, lhs, rhs } => {
            let operator = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Gt => ">",
                BinOp::Ge => ">=",
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Eq => "==",
                BinOp::Ne => "!=",
                BinOp::And => "and",
                BinOp::Or => "or",
            };
            out.push('(');
            render(lhs, out);
            write!(out, " {operator} ").unwrap();
            render(rhs, out);
            out.push(')');
        }
        Expr::Call { name, args } => {
            write!(out, "{name}(").unwrap();
            for (i, arg) in args.iter().enumerate() {
                if i != 0 {
                    out.push_str(", ");
                }
                render(arg, out);
            }
            out.push(')');
        }
        Expr::Tf {
            target,
            child,
            bindings,
        } => {
            write!(out, "tf(\"{target}\", ").unwrap();
            render_body(child, bindings, out);
            out.push(')');
        }
        Expr::Intraday {
            fine,
            child,
            reducer,
            bindings,
        } => {
            let reducer = match reducer {
                IntradayReducer::Sum => "sum",
                IntradayReducer::Mean => "mean",
                IntradayReducer::Std => "std",
                IntradayReducer::Last => "last",
                IntradayReducer::First => "first",
            };
            write!(out, "intraday(\"{fine}\", ").unwrap();
            render_body(child, bindings, out);
            write!(out, ", \"{reducer}\")").unwrap();
        }
        Expr::State(_) => unreachable!("compiled slots are state-free"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvalContext, analyze, eval, eval_with_context};

    fn panel() -> MarketPanel {
        let close: Vec<_> = (0..30).map(|t| 100.0 + f64::from(t)).collect();
        let mut panel = MarketPanel::from_prices(
            (0..30).map(|t| format!("2025-01-{:02}", t + 1)).collect(),
            vec!["US:AAA".into()],
            close.clone(),
            close,
            vec![0.0; 30],
            vec![true; 30],
        );
        panel.high = panel.close.iter().map(|close| close + 2.0).collect();
        panel.low = panel.close.iter().map(|close| close - 1.0).collect();
        panel
    }

    struct TestState;

    impl StateVars for TestState {
        fn pos(&self, s: usize, name: &str) -> f64 {
            assert_eq!((s, name), (0, "side"));
            1.0
        }

        fn portfolio(&self, name: &str) -> f64 {
            assert_eq!(name, "nav");
            100.0
        }

        fn portfolio_window(&self, name: &str, n: usize) -> f64 {
            assert_eq!((name, n), ("ret", 10));
            0.2
        }
    }

    #[test]
    fn wilder_atr_windows_lag_and_refs() {
        let panel = panel();
        let expected = qb_data::wilder_atr(&panel, 20);
        for formula in [
            "atr(20)",
            "atr(20d)",
            "atr('20d')",
            "ref('US:AAA', atr(20))",
        ] {
            let analysis = analyze(formula).unwrap();
            assert_eq!(analysis.requires, ["close", "high", "low"]);
            assert_eq!(analysis.fields, analysis.requires);
            let actual = eval(&panel, formula).unwrap();
            assert!(
                actual
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "{formula}"
            );
        }
        let lagged = eval(&panel, "atr(20)[1]").unwrap();
        assert!(lagged[0].is_nan());
        assert!(
            lagged[1..]
                .iter()
                .zip(&expected)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
        assert_eq!(
            analyze("tf('1w', atr(20))").unwrap().coarse_refs[0].fields,
            ["close", "high", "low"]
        );
        let intraday = analyze("intraday('5m', atr(20), 'last')").unwrap();
        assert_eq!(intraday.intraday_refs[0].warmup_bars, 20);
        assert_eq!(intraday.intraday_refs[0].requires, ["close", "high", "low"]);
    }

    #[test]
    fn logic_precedence_and_nan() {
        let panel = panel();
        for (formula, expected) in [
            ("1 OR 0 aNd 0", 1.0),
            ("0 and 1 or 1", 1.0),
            ("not 2 + 1 == 1 and not (0 / 0)", 1.0),
            ("not -1 and -not 0 < 0", 1.0),
            ("(0 / 0) and 1", 0.0),
            ("(0 / 0) or 2", 1.0),
            ("not close[1]", 1.0),
        ] {
            assert_eq!(eval(&panel, formula).unwrap()[0], expected, "{formula}");
        }
    }

    #[test]
    fn stateful_slots_and_scalar_windows() {
        let panel = panel();
        let compiled = compile_stateful(
            "let baseline = ts_mean(close, 20) + 0.5 * atr(20d);
             pos.side == 1 and close > baseline",
            "US",
            Timeframe::D1,
        )
        .unwrap();
        assert!(compiled.uses_pos && !compiled.uses_portfolio);
        assert_eq!(compiled.slots.len(), 1);
        let matrix = eval(&panel, &compiled.slots[0]).unwrap();
        let atr = qb_data::wilder_atr(&panel, 20);
        for t in 0..30 {
            let expected = t >= 19 && panel.close[t] > (panel.close[t] - 9.5) + atr[t] * 0.5;
            assert_eq!(
                compiled.eval_scalar(t, Some(0), &[&matrix], 1, &TestState),
                f64::from(expected)
            );
        }

        let compiled = compile_stateful(
            "portfolio.nav > 90 and portfolio.ret(2w) >= .2",
            "US",
            Timeframe::D1,
        )
        .unwrap();
        assert!(compiled.slots.is_empty());
        assert_eq!(compiled.eval_scalar(0, None, &[], 0, &TestState), 1.0);
        let compiled =
            compile_stateful("min(portfolio.nav, 100) + abs(-2)", "US", Timeframe::D1).unwrap();
        assert_eq!(compiled.eval_scalar(0, None, &[], 0, &TestState), 102.0);
    }

    #[test]
    fn new_math_evaluates_state() {
        for (formula, expected) in [
            ("sqrt(portfolio.nav)", 10.0),
            ("exp(pos.side)", 1.0_f64.exp()),
            ("tanh(pos.side)", 1.0_f64.tanh()),
            ("pow(pos.side + 1, 3)", 8.0),
            ("pow(-pos.side, 0.5)", f64::NAN),
            ("pow(sqrt(-pos.side), 0)", f64::NAN),
            ("pow(1, sqrt(-pos.side))", f64::NAN),
            ("pow(sqrt(-pos.side), sqrt(-pos.side))", f64::NAN),
            ("exp(portfolio.nav * 100)", f64::NAN),
        ] {
            let expr = compile_stateful(formula, "US", Timeframe::D1).unwrap();
            let result = expr.eval_scalar(0, Some(0), &[], 1, &TestState);
            assert!(result == expected || result.is_nan() && expected.is_nan(), "{formula}: {result}");
        }
    }

    #[test]
    fn forbidden_state_locations_and_direct_eval() {
        for formula in [
            "ts_mean(pos.return, 5)",
            "ts_decay_linear(pos.return, 5)",
            "ts_argmax(pos.return, 5)",
            "ts_argmin(pos.return, 5)",
            "cs_rank(pos.mfe)",
            "group_rank(pos.return, sector)",
            "tf(\"1w\", portfolio.nav)",
            "intraday(\"5m\", pos.return, \"last\")",
            "pos.return[1]",
            "pos.return[0]",
            "atr(pos.bars_held)",
            "ref(\"US:SPY\", pos.return)",
            "let x = pos.mfe; ts_max(x, 2)",
            "tf('1w', let x = pos.mfe; close)",
        ] {
            assert!(
                matches!(analyze(formula), Err(DslError::StateInPanelOperator)),
                "{formula}"
            );
        }
        for formula in ["pos.bogus", "portfolio.bogus"] {
            assert!(
                matches!(analyze(formula), Err(DslError::UnknownSymbol(_))),
                "{formula}"
            );
        }
        for formula in [
            "pos.side == 1",
            "portfolio.nav",
            "portfolio.vol(20d)",
            "let x = pos.side; 1",
        ] {
            assert!(
                matches!(eval(&panel(), formula), Err(DslError::StateRequired)),
                "{formula}"
            );
            assert!(
                matches!(
                    eval_with_context(&panel(), formula, &EvalContext::default()),
                    Err(DslError::StateRequired)
                ),
                "{formula}"
            );
        }
    }
}
