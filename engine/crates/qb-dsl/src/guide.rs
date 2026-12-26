use std::fmt::Write as _;

use qb_data::panel::BAR_FIELDS;

use super::{CsOp, Function};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorKind {
    Syntax,
    Elementwise,
    TimeSeries,
    Reference,
    CrossSection,
    Group,
}

impl OperatorKind {
    fn label(self) -> &'static str {
        match self {
            Self::Syntax => "语法",
            Self::Elementwise => "逐元素",
            Self::TimeSeries => "时序",
            Self::Reference => "参照标的",
            Self::CrossSection => "截面",
            Self::Group => "分组截面",
        }
    }
}

pub struct OperatorDoc {
    pub name: &'static str,
    pub kind: OperatorKind,
    pub signature: &'static str,
    pub summary: &'static str,
    pub example: &'static str,
    pub(super) function: Function,
}

impl OperatorDoc {
    const fn new(
        name: &'static str,
        function: Function,
        signature: &'static str,
        summary: &'static str,
        example: &'static str,
    ) -> Self {
        let kind = match function {
            Function::UnaryPlus => OperatorKind::Syntax,
            Function::UnaryMath | Function::BinaryMath | Function::TernaryMath => {
                OperatorKind::Elementwise
            }
            Function::Lag
            | Function::Rolling
            | Function::ClassicRolling
            | Function::TimeRank
            | Function::TimeCorr
            | Function::Atr => OperatorKind::TimeSeries,
            Function::Ref => OperatorKind::Reference,
            Function::CrossSection(_) | Function::Neutralize | Function::Scale => OperatorKind::CrossSection,
            Function::Group(_) => OperatorKind::Group,
        };
        Self {
            name,
            kind,
            signature,
            summary,
            example,
            function,
        }
    }
}

use Function::{
    Atr, BinaryMath, ClassicRolling, CrossSection, Group, Lag, Neutralize, Ref, Rolling, Scale, TernaryMath, TimeCorr,
    TimeRank, UnaryMath, UnaryPlus,
};

/// Operators recognized by the factor DSL's function lookup, including prefix `+`.
pub const OPERATORS: &[OperatorDoc] = &[
    OperatorDoc::new("+", UnaryPlus, "+x", "一元正号，保留数值 `x`。", "+close"),
    OperatorDoc::new("sqrt", UnaryMath, "sqrt(x)", "平方根，负值返回 `NaN`。", "sqrt(close)"),
    OperatorDoc::new("exp", UnaryMath, "exp(x)", "指数函数，非有限结果返回 `NaN`。", "exp(ret)"),
    OperatorDoc::new("tanh", UnaryMath, "tanh(x)", "双曲正切。", "tanh(ret)"),
    OperatorDoc::new("pow", BinaryMath, "pow(x, y)", "幂函数，定义域错误或非有限结果返回 `NaN`。", "pow(close, 2)"),
    OperatorDoc::new("ts_decay_linear", Rolling, "ts_decay_linear(x, n)", "最近窗口线性加权均值，最近值权重最大；窗口含缺失值时返回 `NaN`。", "ts_decay_linear(close, 20)"),
    OperatorDoc::new("ts_argmax", ClassicRolling, "ts_argmax(x, n[, mode])", "最大值距今的根数。双参数延续最近并列值，`'first'` 取最早并列值；两者满窗且有效值达到半窗才输出。`'qlib'` 返回可用窗口内从 1 起的最早下标，有有效值时优先返回首个缺失位置。", "ts_argmax(close, 20)"),
    OperatorDoc::new("ts_argmin", ClassicRolling, "ts_argmin(x, n[, mode])", "最小值的位置，窗口、缺失值与并列规则同 `ts_argmax`。", "ts_argmin(close, 20)"),
    OperatorDoc::new("ts_slope", ClassicRolling, "ts_slope(x, n[, 'full'])", "对窗口内 K 线序号做最小二乘回归，斜率单位为 x 每根 K 线。保留缺失位置，至少两点；`'full'` 要求满窗且全部有效。", "ts_slope(close, 20)"),
    OperatorDoc::new("ts_rsquare", ClassicRolling, "ts_rsquare(x, n[, min_std])", "时间回归的决定系数，无量纲。至少两点，样本标准差须大于 min_std（默认 0）。", "ts_rsquare(close, 20, 2e-5)"),
    OperatorDoc::new("ts_resi", ClassicRolling, "ts_resi(x, n)", "最近值减时间回归拟合值，单位与 x 相同。最新值须有效，至少两点。", "ts_resi(close, 20)"),
    OperatorDoc::new("ts_quantile", ClassicRolling, "ts_quantile(x, n, q)", "窗口内有限值的线性插值分位数，q 在 0 到 1 之间，至少一个有效值即可输出，单位与 x 相同。", "ts_quantile(close, 20, 0.8)"),
    OperatorDoc::new("cs_scale", Scale, "cs_scale(x[, a])", "池内有限值按绝对值和缩放至非负目标 a（默认 1），全零截面返回 NaN。", "cs_scale(ret)"),
    OperatorDoc::new("abs", UnaryMath, "abs(x)", "取绝对值。", "abs(ret)"),
    OperatorDoc::new(
        "log",
        UnaryMath,
        "log(x)",
        "取自然对数，非正值返回 `NaN`。",
        "log(close)",
    ),
    OperatorDoc::new(
        "sign",
        UnaryMath,
        "sign(x)",
        "正值、零、负值分别返回 1、0、−1，非有限值返回 `NaN`。",
        "sign(ret)",
    ),
    OperatorDoc::new(
        "min",
        BinaryMath,
        "min(x, y)",
        "逐元素取较小值。",
        "min(open, close)",
    ),
    OperatorDoc::new(
        "max",
        BinaryMath,
        "max(x, y)",
        "逐元素取较大值。",
        "max(open, close)",
    ),
    OperatorDoc::new(
        "clip",
        TernaryMath,
        "clip(x, lo, hi)",
        "先与下限 `lo` 取较大值，再与上限 `hi` 取较小值。非有限的 `x` 返回 `NaN`。",
        "clip(ret, -0.1, 0.1)",
    ),
    OperatorDoc::new(
        "where",
        TernaryMath,
        "where(cond, x, y)",
        "条件为有限正数时选 `x`，为有限非正数时选 `y`，非有限时返回 `NaN`。",
        "where(close > open, volume, 0)",
    ),
    OperatorDoc::new(
        "ts_delay",
        Lag,
        "ts_delay(x, n)",
        "取 `n` 根 K 线前的值。",
        "ts_delay(close, 1)",
    ),
    OperatorDoc::new(
        "ts_delta",
        Lag,
        "ts_delta(x, n)",
        "当前值减去 `n` 根 K 线前的值。",
        "ts_delta(close, 5)",
    ),
    OperatorDoc::new(
        "ts_ret",
        Lag,
        "ts_ret(x, n)",
        "当前值除以 `n` 根 K 线前的值再减 1。两个值须有限，且分母绝对值须大于 `1e-12`。",
        "ts_ret(close, 5)",
    ),
    OperatorDoc::new(
        "ts_mean",
        Rolling,
        "ts_mean(x, n[, 'qlib'])",
        "对最近 `n` 根 K 线的有效值取均值。",
        "ts_mean(close, 20)",
    ),
    OperatorDoc::new(
        "ts_sum",
        Rolling,
        "ts_sum(x, n[, 'qlib'])",
        "对最近 `n` 根 K 线的有效值求和。",
        "ts_sum(volume, 5)",
    ),
    OperatorDoc::new(
        "ts_std",
        Rolling,
        "ts_std(x, n[, 'qlib'])",
        "对最近 `n` 根 K 线的有效值计算样本标准差，至少需要两个有效值。",
        "ts_std(ret, 20)",
    ),
    OperatorDoc::new(
        "ts_min",
        Rolling,
        "ts_min(x, n[, 'qlib'])",
        "对最近 `n` 根 K 线的有效值取最小值。",
        "ts_min(low, 20)",
    ),
    OperatorDoc::new(
        "ts_max",
        Rolling,
        "ts_max(x, n[, 'qlib'])",
        "对最近 `n` 根 K 线的有效值取最大值。",
        "ts_max(high, 20)",
    ),
    OperatorDoc::new(
        "ts_ema",
        Rolling,
        "ts_ema(x, n)",
        "指数移动平均，平滑系数为 `2/(n+1)`。主面板从首个有效值递推，盘中聚合在最近 `n` 根细粒度 K 线内计算。",
        "ts_ema(close, 20)",
    ),
    OperatorDoc::new(
        "ts_rank",
        TimeRank,
        "ts_rank(x, n[, 'qlib'])",
        "当前值在最近 `n` 根 K 线中的分位排名，按较小值个数加一半同值个数、再除以有效值个数计算，至少需要两个有效值。",
        "ts_rank(volume, 20)",
    ),
    OperatorDoc::new(
        "ts_corr",
        TimeCorr,
        "ts_corr(x, y, n[, 'qlib'])",
        "最近 `n` 根 K 线的 Pearson 相关系数，至少需要三对有效值。",
        "ts_corr(ret, volume, 20)",
    ),
    OperatorDoc::new(
        "atr",
        Atr,
        "atr(n)",
        "Wilder 平均真实波幅，以 `high`、`low`、`close` 计算。",
        "atr(14d)",
    ),
    OperatorDoc::new(
        "ref",
        Ref,
        "ref(symbol, x)",
        "逐根 K 线取参照标的的 `x` 并广播。首参为非空字符串，请用当前数据源的全局标的 ID。`x` 内禁止截面与分组算子。",
        r#"ref("US:SPY", ret)"#,
    ),
    OperatorDoc::new(
        "cs_rank",
        CrossSection(CsOp::Rank),
        "cs_rank(x)",
        "对每根 K 线的池内有效值做分位排名，同值按面板标的顺序排列。",
        "cs_rank(ret)",
    ),
    OperatorDoc::new(
        "cs_demean",
        CrossSection(CsOp::Demean),
        "cs_demean(x)",
        "对每根 K 线的池内有效值去均值。",
        "cs_demean(ret)",
    ),
    OperatorDoc::new(
        "cs_zscore",
        CrossSection(CsOp::Zscore),
        "cs_zscore(x)",
        "池内截面标准化。有效样本至少四个且 `1.4826 × MAD` 大于 `1e-12` 时先按中位数 ± 3 倍该尺度缩尾，再用样本标准差标准化并限制在 `[-3, 3]`。",
        "cs_zscore(ret)",
    ),
    OperatorDoc::new(
        "group_rank",
        Group(CsOp::Rank),
        "group_rank(x, group)",
        "每根 K 线按分类字段分组，在组内计算 `cs_rank`。",
        "group_rank(ret, sector)",
    ),
    OperatorDoc::new(
        "group_demean",
        Group(CsOp::Demean),
        "group_demean(x, group)",
        "每根 K 线按分类字段分组，在组内计算 `cs_demean`。",
        "group_demean(ret, sector)",
    ),
    OperatorDoc::new(
        "group_zscore",
        Group(CsOp::Zscore),
        "group_zscore(x, group)",
        "每根 K 线按分类字段分组，在组内计算 `cs_zscore`。",
        "group_zscore(ret, sector)",
    ),
    OperatorDoc::new(
        "cs_neutralize",
        Neutralize,
        "cs_neutralize(y, x1, ...)",
        "每根 K 线对池内完整样本做带截距的最小二乘回归并返回残差，至少提供一个数值或分类自变量。",
        "cs_neutralize(ret, sector, log(market_cap))",
    ),
];

/// Generate the Markdown reference from the same tables the DSL uses for lookup.
pub fn factor_dsl_guide() -> String {
    let mut guide = String::from(
        r#"# 指南：Orrery 因子 DSL

因子公式在 K 线 × 标的面板上求值，输出每根 K 线、每个标的的数值。注册公式时，Orrery 会从表达式提取字段需求和计算范围。评估时再选择工作区的数据源、标的池、周期和窗口。

## 1. 写公式

- 直接使用字段名、数值（如 `0.05`、`1e-3`）或布尔字面量 `true`、`false`，可以用括号控制顺序。字段名、函数名和关键字不区分大小写。字符串字面量用单引号或双引号写在指定参数位置。
- 从高到低的优先级依次为后缀滞后 `[]`，一元 `+`、`-`、`not`，乘除 `* /`，加减 `+ -`，比较 `> >= < <= == !=`，以及 `and`、`or`。布尔值以 `1` 和 `0` 表示。
- 在公式开头依次写 `let 名称 = 表达式;`，最后写主体，例如 `let avg = ts_mean(close, 20); close / avg - 1`。绑定可以引用先前定义的名称，名称须避开内置函数和当前面板字段。
- `x[0]` 直接取 `x`，`x[1]` 等同 `ts_delay(x, 1)`。滞后索引使用非负整数字面量，也可写 `close["5d"]`。时序函数的 `n` 使用正整数 K 线数，或带引号的正整数时长，例如 `ts_mean(close, "20d")`。时长支持 `d`、`w`，按面板周期和市场换算。周线面板支持周级时长。`atr` 也接受 `atr(14d)` 这样的无引号时长。
- `tf(target, expr)` 是多周期语法，例如 `tf("1w", close)`。目标是严格更粗的 `"4h"`、`"1d"` 或 `"1w"`，逐根对齐到最近已完成的目标周期 K 线。
- `intraday(fine, expr, reducer)` 是盘中聚合语法，例如 `intraday("5m", ts_std(ret, 12), "last")`。`fine` 必须是源的原生频率 `"1m"`、`"5m"`、`"15m"` 或 `"1h"`，主面板选择更粗的周期。`reducer` 可用 `"sum"`、`"mean"`、`"std"`、`"last"`、`"first"`，在每根主 K 线内聚合有限值。盘中表达式只用整数窗口，禁止截面、分组和多周期语法。`tf` 内也禁止 `intraday`。
- `pos.*` 和 `portfolio.*` 状态变量只用于支持持仓或组合状态的策略表达式。

## 2. 算子

表中收录可调用的函数，以及前缀一元 `+`。其他语法见上一节。滚动均值、求和、标准差、最小值和最大值需要完整的 K 线窗口，至少一半观测值须有限。普通截面和组内统计只纳入当根 K 线的池内有效样本，每组至少两条有效观测。

| 类别 | 名称 | 签名 | 说明 | 示例 |
|---|---|---|---|---|
"#,
    );

    for operator in OPERATORS {
        writeln!(
            guide,
            "| {} | `{}` | `{}` | {} | `{}` |",
            operator.kind.label(),
            operator.name,
            operator.signature,
            operator.summary,
            operator.example,
        )
        .unwrap();
    }

    guide.push_str("\n## 3. 内置 K 线字段\n\n| 字段 | 所需源字段 | 说明 |\n|---|---|---|\n");
    for field in BAR_FIELDS {
        let requires = field.requires.join("`, `");
        writeln!(
            guide,
            "| `{}` | `{requires}` | {} |",
            field.name, field.summary
        )
        .unwrap();
    }

    guide.push_str(r#"
滚动均值、求和、标准差、最值、排名及相关系数的 `'qlib'` 参数启用 Alpha158 口径。该口径允许未满窗口并跳过缺失值，标准差使用样本口径，百分比排名使用平均名次除以有效样本数，相关至少需要两对且两个序列的样本标准差须大于 `2e-5`。缺省参数沿用各算子的原窗口规则。

## 4. 工作区字段与分类中性化

- 在目标工作区调用 MCP 的 `list_sources` 查看数据源和事件源。检查每个源的 `fields`、`categorical_fields` 和状态，再按字段名写公式。事件字段按可用时间对齐到行情 K 线，也可通过 `<字段>_count` 读取每根 K 线内该字段的有效事件数。
- 工作区单独注册的分类 Dataset 可通过 `GET /api/v1/datasets` 查看，公式使用返回的 `fields` 中的标签列名。分组和行业中性化需要当前面板可用的分类字段，例如源声明的 `sector`，或在本工作区用 `qb dataset register --id sectors --file labels.parquet` 注册的标签列。Dataset 至少提供全局标的 ID `symbol`、生效时间 `ts` 和一个字符串标签列。标签按标的和生效时间对齐，缺失标签的样本不参与分组或回归。
- `cs_neutralize` 的因变量必须为数值，自变量可混用数值和分类字段。分类水平会展开成指示列，保留一个参照水平。数值自变量个数与分类字段的完整字典大小之和最多为 256。可先核对工作区包含 `sector` 和数值字段 `market_cap`，再用 `cs_neutralize(ret, sector, log(market_cap))`。
"#);
    guide
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Expr, analyze, parse_with_bindings};
    use std::collections::HashSet;

    #[test]
    fn operator_reference_matches_the_parser() {
        let expected = HashSet::from([
            "+",
            "abs",
            "sqrt", "exp", "tanh", "pow", "ts_decay_linear", "ts_argmax", "ts_argmin",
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
            "ts_sum",
            "ts_std",
            "ts_min",
            "ts_max",
            "ts_ema",
            "ts_rank",
            "ts_corr",
            "ts_slope", "ts_rsquare", "ts_resi", "ts_quantile", "cs_scale",
            "atr",
            "ref",
            "cs_rank",
            "cs_demean",
            "cs_zscore",
            "group_rank",
            "group_demean",
            "group_zscore",
            "cs_neutralize",
        ]);
        let names: HashSet<_> = OPERATORS.iter().map(|operator| operator.name).collect();
        assert_eq!(names, expected);
        assert_eq!(names.len(), OPERATORS.len());

        let guide = factor_dsl_guide();
        for operator in OPERATORS {
            assert!(Function::from_name(operator.name).is_some());
            analyze(operator.example)
                .unwrap_or_else(|error| panic!("{}: {error}", operator.example));
            let parsed = parse_with_bindings(operator.example, HashSet::new(), true).unwrap();
            assert!(matches!(parsed.expr, Expr::Call { name, .. } if name == operator.name));
            let entry = format!(
                "| `{}` | `{}` | {} | `{}` |",
                operator.name, operator.signature, operator.summary, operator.example
            );
            assert_eq!(guide.matches(&entry).count(), 1, "{}", operator.name);
        }
        for unknown in ["ts_avg", "rank", "tf", "intraday"] {
            assert!(Function::from_name(unknown).is_none(), "{unknown}");
        }
        for typo in ["ts_avg(close, 5)", "rank(close)"] {
            assert!(matches!(
                analyze(typo),
                Err(crate::DslError::UnknownSymbol(_))
            ));
        }
    }

    #[test]
    fn bar_reference_matches_analysis_requirements() {
        let guide = factor_dsl_guide();
        let expected = HashSet::from([
            "open", "high", "low", "close", "volume", "vwap", "dividend", "ret", "adv20",
        ]);
        let names: HashSet<_> = BAR_FIELDS.iter().map(|field| field.name).collect();
        assert_eq!(names, expected);
        assert_eq!(names.len(), BAR_FIELDS.len());

        for field in BAR_FIELDS {
            let requires = field.requires.join("`, `");
            let row = format!("| `{}` | `{requires}` | {} |", field.name, field.summary);
            assert_eq!(guide.matches(&row).count(), 1, "{}", field.name);
            assert_eq!(analyze(field.name).unwrap().requires, field.requires);
        }
    }
}
