use qb_data::{CategoricalColumn, MISSING_CATEGORY, MarketPanel, Timeframe};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use thiserror::Error;

mod classic;
mod guide;
mod neutralize;
mod state;

pub use guide::{OPERATORS, OperatorDoc, OperatorKind, factor_dsl_guide};
pub use state::{StateVar, StateVars, StatefulExpr, compile_stateful, validate_strategy_expression};

#[derive(Debug, Error)]
pub enum DslError {
    #[error("lex error at position {pos}: {msg}")]
    Lex { pos: usize, msg: String },
    #[error("parse error: {0}")]
    Parse(String),
    #[error("lookahead forbidden: {0}")]
    LookaheadForbidden(String),
    #[error("unknown identifier or function: {0}")]
    UnknownSymbol(String),
    #[error("unknown identifier or function: {0} (bar fields: open, high, low, close, volume, vwap, dividend, ret, adv20; or a field the source declares)")]
    UnknownFieldName(String),
    #[error("invalid arguments for '{func}': {msg}")]
    InvalidArgs { func: String, msg: String },
    #[error("invalid arguments for '{func}': expected {expected} argument(s), got {got}")]
    Arity { func: String, expected: usize, got: usize },
    #[error("invalid arguments for '{func}': window/lag must be a positive integer or a duration literal")]
    WindowArgumentType { func: String },
    #[error("状态变量不能用于时序/截面/多周期算子中")]
    StateInPanelOperator,
    #[error("含状态变量的表达式需要组合或持仓状态")]
    StateRequired,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Let,
    And,
    Or,
    Not,
    Bool(bool),
    Ident(String),
    Number { value: f64, digits_only: bool },
    Str(String),
    BareDuration(String),
    Dot,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Plus,
    Minus,
    Star,
    Slash,
    Gt,
    Ge,
    Lt,
    Le,
    Assign,
    Semicolon,
    EqEq,
    Ne,
    Eof,
}

fn tokenize(input: &str) -> Result<Vec<Token>, DslError> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => { out.push(Token::LParen); i += 1; }
            ')' => { out.push(Token::RParen); i += 1; }
            '[' => { out.push(Token::LBracket); i += 1; }
            ']' => { out.push(Token::RBracket); i += 1; }
            ',' => { out.push(Token::Comma); i += 1; }
            ';' => { out.push(Token::Semicolon); i += 1; }
            '+' => { out.push(Token::Plus); i += 1; }
            '-' => { out.push(Token::Minus); i += 1; }
            '*' => { out.push(Token::Star); i += 1; }
            '/' => { out.push(Token::Slash); i += 1; }
            '>' => {
                if i + 1 < bytes.len() && bytes[i + 1] as char == '=' {
                    out.push(Token::Ge);
                    i += 2;
                } else {
                    out.push(Token::Gt);
                    i += 1;
                }
            }
            '<' => {
                if i + 1 < bytes.len() && bytes[i + 1] as char == '=' {
                    out.push(Token::Le);
                    i += 2;
                } else {
                    out.push(Token::Lt);
                    i += 1;
                }
            }
            '=' => {
                if i + 1 < bytes.len() && bytes[i + 1] as char == '=' {
                    out.push(Token::EqEq);
                    i += 2;
                } else {
                    out.push(Token::Assign);
                    i += 1;
                }
            }
            '!' => {
                if i + 1 < bytes.len() && bytes[i + 1] as char == '=' {
                    out.push(Token::Ne);
                    i += 2;
                } else {
                    return Err(DslError::Lex { pos: i, msg: "expected '!='".into() });
                }
            }
            '"' | '\'' => {
                let start = i;
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i == bytes.len() {
                    return Err(DslError::Lex {
                        pos: start,
                        msg: "unterminated string literal".into(),
                    });
                }
                out.push(Token::Str(input[start + 1..i].into()));
                i += 1;
            }
            '.' if !bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                out.push(Token::Dot);
                i += 1;
            }
            c if c.is_ascii_digit() || c == '.' => {
                let start = i;
                while i < bytes.len() {
                    let ch = bytes[i] as char;
                    if ch.is_ascii_digit() || ch == '.' || ch == 'e' || ch == 'E' {
                        i += 1;
                        if (ch == 'e' || ch == 'E')
                            && i < bytes.len()
                            && (bytes[i] as char == '+' || bytes[i] as char == '-')
                        {
                            i += 1;
                        }
                    } else {
                        break;
                    }
                }
                let s = &input[start..i];
                let digits_only = s.bytes().all(|b| b.is_ascii_digit());
                if digits_only && matches!(bytes.get(i), Some(b'd' | b'w'))
                    && !bytes.get(i + 1).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                {
                    i += 1;
                    out.push(Token::BareDuration(input[start..i].into()));
                    continue;
                }
                let val: f64 = s.parse().map_err(|_| DslError::Lex {
                    pos: start,
                    msg: format!("invalid number '{}'", s),
                })?;
                out.push(Token::Number {
                    value: val,
                    digits_only,
                });
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                while i < bytes.len() {
                    let ch = bytes[i] as char;
                    if ch.is_ascii_alphanumeric() || ch == '_' {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let name = input[start..i].to_lowercase();
                out.push(match name.as_str() {
                    "let" => Token::Let,
                    "and" => Token::And,
                    "or" => Token::Or,
                    "not" => Token::Not,
                    "true" => Token::Bool(true),
                    "false" => Token::Bool(false),
                    _ => Token::Ident(name),
                });
            }
            _ => {
                return Err(DslError::Lex {
                    pos: i,
                    msg: format!("unexpected character '{}'", c),
                });
            }
        }
    }
    out.push(Token::Eof);
    Ok(out)
}

#[derive(Debug, Clone)]
pub enum Expr {
    Number(f64),
    Bool(bool),
    Duration { n: usize, unit: DurationUnit },
    Str(String),
    Field(String),
    State(StateVar),
    UnaryNeg(Box<Expr>),
    UnaryNot(Box<Expr>),
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
    Tf {
        target: Timeframe,
        child: Box<Expr>,
        bindings: Vec<String>,
    },
    Intraday {
        fine: String,
        child: Box<Expr>,
        reducer: IntradayReducer,
        bindings: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DurationUnit {
    Day,
    Week,
}

impl PartialEq for Expr {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.to_bits() == b.to_bits(),
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Duration { n, unit }, Self::Duration { n: other_n, unit: other_unit }) => {
                n == other_n && unit == other_unit
            }
            (Self::Field(a), Self::Field(b)) | (Self::Str(a), Self::Str(b)) => a == b,
            (Self::State(a), Self::State(b)) => a == b,
            (Self::UnaryNeg(a), Self::UnaryNeg(b)) | (Self::UnaryNot(a), Self::UnaryNot(b)) => a == b,
            (Self::Binary { op, lhs, rhs }, Self::Binary { op: b, lhs: bl, rhs: br }) => {
                op == b && lhs == bl && rhs == br
            }
            (Self::Call { name, args }, Self::Call { name: b, args: ba }) => name == b && args == ba,
            (
                Self::Tf { target, child, bindings },
                Self::Tf { target: other_target, child: other_child, bindings: other_bindings },
            ) => target == other_target && child == other_child && bindings == other_bindings,
            (
                Self::Intraday { fine, child, reducer, bindings },
                Self::Intraday { fine: other_fine, child: other_child, reducer: other_reducer, bindings: other_bindings },
            ) => fine == other_fine && child == other_child && reducer == other_reducer && bindings == other_bindings,
            _ => false,
        }
    }
}

impl Eq for Expr {}

impl Hash for Expr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Number(v) => v.to_bits().hash(state),
            Self::Bool(v) => v.hash(state),
            Self::Duration { n, unit } => {
                n.hash(state);
                unit.hash(state);
            }
            Self::Field(name) | Self::Str(name) => name.hash(state),
            Self::State(var) => var.hash(state),
            Self::UnaryNeg(inner) | Self::UnaryNot(inner) => inner.hash(state),
            Self::Binary { op, lhs, rhs } => {
                op.hash(state);
                lhs.hash(state);
                rhs.hash(state);
            }
            Self::Call { name, args } => {
                name.hash(state);
                args.hash(state);
            }
            Self::Tf { target, child, bindings } => {
                target.hash(state);
                child.hash(state);
                bindings.hash(state);
            }
            Self::Intraday { fine, child, reducer, bindings } => {
                fine.hash(state);
                child.hash(state);
                reducer.hash(state);
                bindings.hash(state);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
    Ne,
    And,
    Or,
}

#[derive(Clone, Copy)]
enum CsOp {
    Rank,
    Demean,
    Zscore,
    Scale(f64),
}

#[derive(Clone, Copy)]
enum Function {
    UnaryPlus,
    UnaryMath,
    BinaryMath,
    TernaryMath,
    Lag,
    Rolling,
    ClassicRolling,
    Scale,
    TimeRank,
    TimeCorr,
    Atr,
    Ref,
    CrossSection(CsOp),
    Group(CsOp),
    Neutralize,
}

impl Function {
    fn from_name(name: &str) -> Option<Self> {
        if name == "ref_segment" { return Some(Self::Ref); }
        OPERATORS.iter().find(|operator| operator.name == name).map(|operator| operator.function)
    }

    fn window_arity(&self) -> Option<usize> {
        match self {
            Self::Lag | Self::Rolling | Self::TimeRank => Some(2),
            Self::TimeCorr => Some(3),
            Self::Atr => Some(1),
            _ => None,
        }
    }
}

const MAX_LET_NODES: usize = 10_000;

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    bindings: HashMap<String, (Expr, usize)>,
    unbound_fields: HashSet<String>,
    categorical_fields: HashSet<&'a str>,
    preserve_field_plus: bool,
    uses_pos: bool,
    uses_portfolio: bool,
    literal_count: u32,
    inside_intraday: bool,
    tf_target: Option<Timeframe>,
    // The budget includes every expanded binding RHS and the expanded body.
    expanded_nodes: Option<usize>,
}

impl Parser<'_> {
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn bump(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn add_nodes(&mut self, count: usize) -> Result<(), DslError> {
        if let Some(total) = &mut self.expanded_nodes {
            *total = total
                .checked_add(count)
                .filter(|&n| n <= MAX_LET_NODES)
                .ok_or_else(|| {
                    DslError::Parse(format!("let expansion exceeds {MAX_LET_NODES} nodes"))
                })?;
        }
        Ok(())
    }

    fn parse_binding(&mut self) -> Result<String, DslError> {
        self.bump(); // let
        let name = match self.bump() {
            Token::Ident(name) => name,
            Token::Let => return Err(DslError::Parse("'let' is a reserved binding name".into())),
            _ => return Err(DslError::Parse("expected a binding name after 'let'".into())),
        };
        if matches!(name.as_str(), "tf" | "intraday") || Function::from_name(&name).is_some() || qb_data::field_requirements(&name).is_some() {
            return Err(DslError::Parse(format!("reserved binding name '{name}'")));
        }
        if self.bindings.contains_key(&name) {
            return Err(DslError::Parse(format!("duplicate let binding '{name}'")));
        }
        if !matches!(self.bump(), Token::Assign) {
            return Err(DslError::Parse(format!("expected '=' after binding '{name}'")));
        }

        let before = self.expanded_nodes.unwrap_or_default();
        let expr = self.parse_expr()?;
        if !matches!(self.bump(), Token::Semicolon) {
            return Err(DslError::Parse(format!("expected ';' after binding '{name}'")));
        }
        if self.unbound_fields.contains(&name) {
            return Err(DslError::Parse(format!(
                "let binding '{name}' is referenced before its definition"
            )));
        }
        state::validate_locations(&expr, self.tf_target.is_none() && !self.inside_intraday)?;
        validate_no_lookahead(&expr, false, self.tf_target, self.inside_intraday)?;
        let size = self.expanded_nodes.unwrap_or_default() - before;
        self.bindings.insert(name.clone(), (expr, size));
        Ok(name)
    }

    fn parse_tf(&mut self) -> Result<Expr, DslError> {
        let invalid = |msg: &str| DslError::InvalidArgs {
            func: "tf".into(),
            msg: msg.into(),
        };
        let Token::Str(literal) = self.bump() else {
            return Err(invalid("first argument must be a timeframe string literal"));
        };
        let target = literal.parse().map_err(|msg: String| invalid(&msg))?;
        if !matches!(self.bump(), Token::Comma) || matches!(self.peek(), Token::RParen) {
            return Err(invalid("expected 2 arguments"));
        }
        self.add_nodes(1)?; // target literal

        // A tf body can start with local bindings. Outer bindings expand where used,
        // so each expansion reads the fields of the panel on which it is evaluated.
        let outer_unbound = std::mem::take(&mut self.unbound_fields);
        let mut bindings = Vec::new();
        let outer_tf = self.tf_target.replace(target);
        while matches!(self.peek(), Token::Let) {
            bindings.push(self.parse_binding()?);
        }
        let child = Box::new(self.parse_expr()?);
        self.tf_target = outer_tf;
        if !matches!(self.bump(), Token::RParen) {
            return Err(invalid("expected ')' after the second argument"));
        }
        for name in &bindings {
            self.bindings.remove(name);
        }
        self.unbound_fields.extend(outer_unbound);
        bindings.sort_unstable();
        Ok(Expr::Tf {
            target,
            child,
            bindings,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr, DslError> {
        self.parse_logical(Token::Or, BinOp::Or, |parser| {
            parser.parse_logical(Token::And, BinOp::And, Self::parse_cmp)
        })
    }

    fn parse_logical(
        &mut self,
        token: Token,
        op: BinOp,
        next: impl Fn(&mut Self) -> Result<Expr, DslError>,
    ) -> Result<Expr, DslError> {
        let mut lhs = next(self)?;
        while self.peek() == &token {
            self.bump();
            self.add_nodes(1)?;
            let rhs = next(self)?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_intraday(&mut self) -> Result<Expr, DslError> {
        if self.tf_target.is_some() {
            return Err(invalid_intraday("intraday is forbidden inside tf"));
        }
        let Token::Str(fine) = self.bump() else {
            return Err(invalid_intraday("first argument must be a fine frequency string literal"));
        };
        if !matches!(fine.as_str(), "1m" | "5m" | "15m" | "1h") {
            return Err(invalid_intraday("fine frequency must be '1m', '5m', '15m' or '1h'"));
        }
        if !matches!(self.bump(), Token::Comma) || matches!(self.peek(), Token::RParen) {
            return Err(invalid_intraday("expected 3 arguments"));
        }
        self.add_nodes(2)?;
        let outer_unbound = std::mem::take(&mut self.unbound_fields);
        let mut bindings = Vec::new();
        self.inside_intraday = true;
        while matches!(self.peek(), Token::Let) {
            bindings.push(self.parse_binding()?);
        }
        let mut child = Box::new(self.parse_expr()?);
        normalize_intraday_child(&mut child);
        self.inside_intraday = false;
        for name in &bindings {
            self.bindings.remove(name);
        }
        self.unbound_fields.extend(outer_unbound);
        bindings.sort_unstable();

        if !matches!(self.bump(), Token::Comma) {
            return Err(invalid_intraday("expected 3 arguments"));
        }
        let Token::Str(literal) = self.bump() else {
            return Err(invalid_intraday("third argument must be a reducer string literal"));
        };
        let reducer = match literal.as_str() {
            "sum" => IntradayReducer::Sum,
            "mean" => IntradayReducer::Mean,
            "std" => IntradayReducer::Std,
            "last" => IntradayReducer::Last,
            "first" => IntradayReducer::First,
            _ => return Err(invalid_intraday("reducer must be 'sum', 'mean', 'std', 'last' or 'first'")),
        };
        if !matches!(self.bump(), Token::RParen) {
            return Err(invalid_intraday("expected ')' after the third argument"));
        }
        Ok(Expr::Intraday { fine, child, reducer, bindings })
    }

    fn parse_cmp(&mut self) -> Result<Expr, DslError> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek() {
                Token::Gt => BinOp::Gt,
                Token::Ge => BinOp::Ge,
                Token::Lt => BinOp::Lt,
                Token::Le => BinOp::Le,
                Token::EqEq => BinOp::Eq,
                Token::Ne => BinOp::Ne,
                _ => break,
            };
            self.bump();
            self.add_nodes(1)?;
            let rhs = self.parse_add()?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, DslError> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek() {
                Token::Plus => BinOp::Add,
                Token::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            self.add_nodes(1)?;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, DslError> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Token::Star => BinOp::Mul,
                Token::Slash => BinOp::Div,
                _ => break,
            };
            self.bump();
            self.add_nodes(1)?;
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, DslError> {
        let mut negations = 0;
        let mut has_plus = false;
        while matches!(self.peek(), Token::Minus | Token::Plus) {
            if matches!(self.bump(), Token::Minus) {
                self.add_nodes(1)?;
                negations += 1;
            } else {
                has_plus = true;
            }
        }

        let mut expr = if matches!(self.peek(), Token::Not) {
            self.bump();
            self.add_nodes(1)?;
            Expr::UnaryNot(Box::new(self.parse_unary()?))
        } else {
            self.parse_postfix()?
        };
        // Retain unary plus on strings and fields that are categorical on any
        // evaluation panel. Bindings can expand onto a different panel.
        if has_plus
            && negations == 0
            && (matches!(&expr, Expr::Str(_))
                || matches!(&expr, Expr::Field(name) if !self.inside_intraday
                    && (self.preserve_field_plus || self.categorical_fields.contains(name.as_str()))))
        {
            self.add_nodes(1)?;
            expr = Expr::Call {
                name: "+".into(),
                args: vec![expr],
            };
        }
        for _ in 0..negations {
            expr = Expr::UnaryNeg(Box::new(expr));
        }
        Ok(expr)
    }

    fn parse_postfix(&mut self) -> Result<Expr, DslError> {
        let mut expr = self.parse_primary()?;
        while matches!(self.peek(), Token::LBracket) {
            state::validate_locations(&expr, false)?;
            self.bump();
            let lag = match self.bump() {
                Token::Number { value, digits_only: true } if value.is_finite() => Expr::Number(value),
                Token::Str(_) if self.inside_intraday => return Err(invalid_intraday(INTRADAY_INTEGER_WINDOW)),
                Token::Str(value) => parse_duration("[]", &value)?,
                _ => return Err(DslError::Parse(
                    "lag index must be a non-negative integer or a duration literal".into(),
                )),
            };
            self.literal_count += 1;
            if !matches!(self.bump(), Token::RBracket) {
                return Err(DslError::Parse("expected ']' after lag index literal".into()));
            }
            if lag != Expr::Number(0.0) {
                self.add_nodes(2)?;
                expr = Expr::Call { name: "ts_delay".into(), args: vec![expr, lag] };
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, DslError> {
        match self.bump() {
            Token::Number { value, .. } => {
                self.add_nodes(1)?;
                self.literal_count += 1;
                Ok(Expr::Number(value))
            }
            Token::Bool(value) => {
                self.add_nodes(1)?;
                Ok(Expr::Bool(value))
            }
            Token::Str(value) => {
                self.add_nodes(1)?;
                Ok(Expr::Str(value))
            }
            Token::Ident(scope) if matches!(self.peek(), Token::Dot) => {
                self.bump();
                let Token::Ident(name) = self.bump() else {
                    return Err(DslError::Parse("expected a state variable name after '.'".into()));
                };
                self.add_nodes(1)?;
                let window = if matches!(self.peek(), Token::LParen) {
                    self.bump();
                    let arg = if let Token::BareDuration(literal) = self.peek() {
                        let literal = parse_duration(&name, literal)?;
                        self.bump();
                        self.add_nodes(1)?;
                        literal
                    } else {
                        self.parse_expr()?
                    };
                    if !matches!(self.bump(), Token::RParen) {
                        return Err(DslError::Parse(format!("expected ')' after {scope}.{name}")));
                    }
                    state::validate_locations(&arg, false)?;
                    if matches!(arg, Expr::Duration { .. } | Expr::Str(_)) {
                        self.literal_count += 1;
                    }
                    Some(arg)
                } else {
                    None
                };
                let var = StateVar::parse(&scope, name, window)?;
                self.uses_pos |= var.is_pos();
                self.uses_portfolio |= !var.is_pos();
                Ok(Expr::State(var))
            }
            Token::Ident(name) => {
                if matches!(self.peek(), Token::LParen) {
                    self.add_nodes(1)?;
                    self.bump();
                    if self.inside_intraday && matches!(name.as_str(), "tf" | "intraday") {
                        return Err(invalid_intraday("tf and nested intraday are forbidden inside intraday"));
                    }
                    if name == "tf" {
                        return self.parse_tf();
                    }
                    if name == "intraday" {
                        return self.parse_intraday();
                    }
                    let function = Function::from_name(&name);
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Token::RParen) {
                        loop {
                            if matches!(function, Some(Function::Atr)) && let Token::BareDuration(literal) = self.peek() {
                                args.push(parse_duration(&name, literal)?);
                                self.bump();
                                self.add_nodes(1)?;
                                self.literal_count += 1;
                            } else {
                                args.push(self.parse_expr()?);
                            }
                            if matches!(self.peek(), Token::Comma) {
                                self.bump();
                            } else {
                                break;
                            }
                        }
                    }
                    if !matches!(self.bump(), Token::RParen) {
                        return Err(DslError::Parse(format!("expected ')' after call to '{}'", name)));
                    }
                    let window = function.and_then(|function| {
                        if matches!(function, Function::ClassicRolling) {
                            return Some(1);
                        }
                        function.window_arity()
                            .filter(|&arity| args.len() == arity || classic::uses_qlib_window(&name, &args, arity))
                            .map(|arity| arity - 1)
                    });
                    if let Some(index) = window
                        && let Some(Expr::Str(value)) = args.get(index)
                    {
                        if self.inside_intraday {
                            return Err(invalid_intraday(INTRADAY_INTEGER_WINDOW));
                        }
                        args[index] = parse_duration(&name, value)?;
                        self.literal_count += 1;
                    }
                    Ok(Expr::Call { name, args })
                } else if let Some(size) = self.bindings.get(&name).map(|(_, size)| *size) {
                    self.add_nodes(size)?;
                    Ok(self.bindings[&name].0.clone())
                } else {
                    self.add_nodes(1)?;
                    if self.expanded_nodes.is_some() {
                        self.unbound_fields.insert(name.clone());
                    }
                    Ok(Expr::Field(name))
                }
            }
            Token::Let => Err(DslError::Parse("let bindings must precede the formula body".into())),
            Token::LParen => {
                let expr = self.parse_expr()?;
                if !matches!(self.bump(), Token::RParen) {
                    return Err(DslError::Parse("expected ')'".into()));
                }
                Ok(expr)
            }
            other => Err(DslError::Parse(format!("unexpected token {:?}", other))),
        }
    }
}

pub fn parse(expression: &str) -> Result<Expr, DslError> {
    parse_with_bindings(expression, HashSet::new(), false).map(|parsed| parsed.expr)
}

struct Parsed {
    expr: Expr,
    bindings: Vec<String>,
    uses_pos: bool,
    uses_portfolio: bool,
    literal_count: u32,
}

fn parse_with_bindings(
    expression: &str,
    categorical_fields: HashSet<&str>,
    preserve_field_plus: bool,
) -> Result<Parsed, DslError> {
    let tokens = tokenize(expression)?;
    let mut parser = Parser {
        expanded_nodes: tokens.contains(&Token::Let).then_some(0),
        tokens,
        pos: 0,
        bindings: HashMap::new(),
        unbound_fields: HashSet::new(),
        categorical_fields,
        preserve_field_plus,
        uses_pos: false,
        uses_portfolio: false,
        literal_count: 0,
        inside_intraday: false,
        tf_target: None,
    };
    while matches!(parser.peek(), Token::Let) {
        parser.parse_binding()?;
    }
    let expr = parser.parse_expr()?;
    if !matches!(parser.peek(), Token::Eof) {
        return Err(DslError::Parse(format!("trailing token {:?}", parser.peek())));
    }
    state::validate_locations(&expr, true)?;
    validate_no_lookahead(&expr, false, None, false)?;
    let mut names: Vec<_> = parser.bindings.into_keys().collect();
    names.sort_unstable();
    Ok(Parsed {
        expr, bindings: names, uses_pos: parser.uses_pos, uses_portfolio: parser.uses_portfolio,
        literal_count: parser.literal_count,
    })
}

fn parse_duration(func: &str, literal: &str) -> Result<Expr, DslError> {
    let (digits, unit) = if let Some(prefix) = literal.strip_suffix('d') {
        (prefix, DurationUnit::Day)
    } else if let Some(prefix) = literal.strip_suffix('w') {
        (prefix, DurationUnit::Week)
    } else {
        return Err(DslError::InvalidArgs {
            func: func.into(),
            msg: format!(
                "invalid duration '{literal}': v1 supports only 'd' and 'w'; for hours ('h') or other units, use an integer bar count"
            ),
        });
    };
    let n = digits
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0 && digits.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| DslError::InvalidArgs {
            func: func.into(),
            msg: format!("duration '{literal}' requires a positive integer that fits in usize"),
        })?;
    Ok(Expr::Duration { n, unit })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Window {
    Bars(usize),
    Duration { n: usize, unit: DurationUnit },
}

impl Window {
    fn in_bars(self, func: &str, panel: &MarketPanel) -> Result<usize, DslError> {
        self.resolve(func, panel.timeframe, &panel.market)
    }

    fn resolve(self, func: &str, timeframe: Timeframe, market: &str) -> Result<usize, DslError> {
        let (n, unit) = match self {
            Self::Bars(n) => return Ok(n),
            Self::Duration { n, unit } => (n, unit),
        };
        let suffix = match unit {
            DurationUnit::Day => 'd',
            DurationUnit::Week => 'w',
        };
        timeframe.parse_window_bars(&format!("{n}{suffix}"), market)
            .map_err(|msg| DslError::InvalidArgs { func: func.into(), msg })
    }
}

fn extract_positive_window(func: &str, arg: &Expr) -> Result<Window, DslError> {
    match arg {
        Expr::Number(v) => {
            if *v <= 0.0 || v.fract() != 0.0 {
                return Err(DslError::LookaheadForbidden(format!(
                    "{} requires positive integer window/lag, got {}",
                    func, v
                )));
            }
            Ok(Window::Bars(*v as usize))
        }
        Expr::Duration { n, unit } => Ok(Window::Duration { n: *n, unit: *unit }),
        Expr::UnaryNeg(_) => Err(DslError::LookaheadForbidden(format!(
            "{} forbids negative window/lag (lookahead)",
            func
        ))),
        Expr::Bool(_) => Err(DslError::WindowArgumentType { func: func.into() }),
        _ => Err(DslError::InvalidArgs {
            func: func.into(),
            msg: "window/lag must be a positive integer or a duration literal".into(),
        }),
    }
}

fn ref_arguments(args: &[Expr]) -> Result<(&str, &Expr), DslError> {
    check_arity("ref", args, 2)?;
    match args {
        [Expr::Str(symbol), expr] if !symbol.trim().is_empty() => Ok((symbol, expr)),
        _ => Err(DslError::InvalidArgs {
            func: "ref".into(),
            msg: "first argument must be a non-empty symbol string literal".into(),
        }),
    }
}

/// A `tf` target must be strictly coarser than the panel timeframe (4h < 1d < 1w).
pub fn validate_tf_target(current: Timeframe, target: Timeframe) -> Result<(), DslError> {
    if target <= current {
        return Err(DslError::InvalidArgs {
            func: "tf".into(),
            msg: format!(
                "target timeframe {target} must be strictly coarser than panel timeframe {current}"
            ),
        });
    }
    Ok(())
}

const INTRADAY_INTEGER_WINDOW: &str = "intraday 内窗口必须以细粒度 bar 整数指定";

fn invalid_intraday(msg: impl Into<String>) -> DslError {
    DslError::InvalidArgs { func: "intraday".into(), msg: msg.into() }
}

fn normalize_intraday_child(expr: &mut Expr) {
    match expr {
        Expr::Call { name, args } if name == "+" => {
            *expr = args.pop().unwrap();
            normalize_intraday_child(expr);
        }
        Expr::Call { args, .. } => args.iter_mut().for_each(normalize_intraday_child),
        Expr::UnaryNeg(child) | Expr::UnaryNot(child) => normalize_intraday_child(child),
        Expr::Binary { lhs, rhs, .. } => {
            normalize_intraday_child(lhs);
            normalize_intraday_child(rhs);
        }
        _ => {}
    }
}

fn validate_no_lookahead(
    expr: &Expr,
    inside_ref: bool,
    timeframe: Option<Timeframe>,
    inside_intraday: bool,
) -> Result<(), DslError> {
    match expr {
        Expr::Number(_) | Expr::Bool(_) | Expr::Field(_) | Expr::State(_) => Ok(()),
        Expr::Duration { .. } | Expr::Str(_) if inside_intraday => {
            Err(invalid_intraday(INTRADAY_INTEGER_WINDOW))
        }
        Expr::Duration { .. } | Expr::Str(_) => Err(DslError::Parse(
            "string literals are allowed only as durations in windows and lag indices or as designated arguments to ref, tf or intraday".into(),
        )),
        Expr::UnaryNeg(inner) | Expr::UnaryNot(inner) => {
            validate_no_lookahead(inner, inside_ref, timeframe, inside_intraday)
        }
        Expr::Binary { lhs, rhs, .. } => {
            validate_no_lookahead(lhs, inside_ref, timeframe, inside_intraday)?;
            validate_no_lookahead(rhs, inside_ref, timeframe, inside_intraday)
        }
        Expr::Tf { target, child, .. } => {
            if inside_intraday {
                return Err(invalid_intraday("tf is forbidden inside intraday"));
            }
            if let Some(current) = timeframe {
                validate_tf_target(current, *target)?;
            }
            validate_no_lookahead(child, inside_ref, Some(*target), false)
        }
        Expr::Intraday { child, .. } => {
            if timeframe.is_some() || inside_intraday {
                return Err(invalid_intraday("intraday is forbidden inside tf or intraday"));
            }
            validate_no_lookahead(child, inside_ref, None, true)
        }
        Expr::Call { name, args } => {
            if (inside_ref || inside_intraday) && (name.starts_with("cs_") || name.starts_with("group_")) {
                let func = if inside_intraday { "intraday" } else { "ref" };
                return Err(DslError::InvalidArgs { func: func.into(), msg: format!("cross-sectional function '{name}' is forbidden inside {func}") });
            }
            let Some(function) = Function::from_name(name) else {
                // Keep the generic call AST, but report unknown calls before literal-position errors.
                return args.iter().try_for_each(|arg| {
                    validate_no_lookahead(arg, inside_ref, timeframe, inside_intraday)
                        .map_err(|_| DslError::UnknownSymbol(name.clone()))
                });
            };
            if matches!(function, Function::Ref) {
                let (_, child) = ref_arguments(args)?;
                return validate_no_lookahead(child, true, timeframe, inside_intraday);
            }
            if inside_intraday {
                match function {
                    Function::UnaryPlus | Function::UnaryMath => check_arity(name, args, 1)?,
                    Function::BinaryMath => check_arity(name, args, 2)?,
                    Function::TernaryMath => check_arity(name, args, 3)?,
                    _ => {}
                }
            }
            let series = if matches!(function, Function::ClassicRolling) {
                let (window, _) = classic::rolling_args(name, args)?;
                if inside_intraday && matches!(window, Window::Duration { .. }) {
                    return Err(invalid_intraday(INTRADAY_INTEGER_WINDOW));
                }
                &args[..1]
            } else if matches!(function, Function::Scale) {
                classic::scale_args(name, args)?;
                &args[..1]
            } else if let Some(arity) = function.window_arity() {
                classic::check_window_arity(name, args, arity)?;
                let window = extract_positive_window(name, &args[arity - 1])?;
                if inside_intraday && matches!(window, Window::Duration { .. }) {
                    return Err(invalid_intraday(INTRADAY_INTEGER_WINDOW));
                }
                &args[..arity - 1]
            } else {
                args.as_slice()
            };
            series.iter().try_for_each(|arg| validate_no_lookahead(arg, inside_ref, timeframe, inside_intraday))
        }
    }
}

/// What an expression needs from the data, derived from its AST.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// Count of numeric and duration literals in the parsed AST (used for M8 parameter counting).
    pub literal_count: u32,
    pub uses_pos: bool,
    pub uses_portfolio: bool,
    pub uses_state: bool,
    /// Panel fields the expression reads, sorted (e.g. `["close", "volume"]`).
    pub fields: Vec<String>,
    /// Raw source fields those need (`ret` needs `close`, `adv20` needs `close` and `volume`).
    pub requires: Vec<String>,
    /// True when the expression uses a `cs_*` or `group_*` operator and needs a universe.
    pub cross_sectional: bool,
    /// Symbols referenced by `ref`, sorted and deduplicated.
    pub extra_symbols: Vec<String>,
    /// Dependencies of `tf` bodies, sorted by timeframe from finer to coarser.
    pub coarse_refs: Vec<CoarseRef>,
    /// Independent fine-panel expressions, deduplicated by their expanded AST.
    pub intraday_refs: Vec<IntradayRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoarseRef {
    pub timeframe: Timeframe,
    pub fields: Vec<String>,
    pub requires: Vec<String>,
    pub extra_symbols: Vec<String>,
}

pub type IntradayKey = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntradayReducer {
    Sum,
    Mean,
    Std,
    Last,
    First,
}

impl IntradayReducer {
    /// Reduce values in timestamp order. Only finite observations participate.
    pub fn reduce(self, values: impl IntoIterator<Item = f64>) -> f64 {
        let mut finite = values.into_iter().filter(|v| v.is_finite());
        match self {
            Self::First => finite.next().unwrap_or(f64::NAN),
            Self::Last => finite.last().unwrap_or(f64::NAN),
            Self::Std => {
                let mut variance = Variance::default();
                for v in finite {
                    variance.push(v);
                }
                variance.std_with(Variance::default(), 2)
            }
            Self::Mean | Self::Sum => {
                let mut state = RollingSum::default();
                for v in finite {
                    state.count += 1;
                    state.add(v);
                }
                match (state.count, self) {
                    (0, _) => f64::NAN,
                    (count, Self::Mean) => (state.sum + state.correction) / count as f64 / state.scale,
                    _ => (state.sum + state.correction) / state.scale,
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntradayRef {
    pub key: IntradayKey,
    pub fine: String,
    pub expr: Expr,
    pub reducer: IntradayReducer,
    pub fields: Vec<String>,
    pub requires: Vec<String>,
    pub extra_symbols: Vec<String>,
    pub warmup_bars: usize,
    bindings: BTreeSet<String>,
}

fn intraday_key(fine: &str, child: &Expr, reducer: IntradayReducer) -> IntradayKey {
    format!("{fine}:{reducer:?}:{child:?}")
}

fn intraday_warmup(expr: &Expr) -> Result<usize, DslError> {
    match expr {
        Expr::Field(name) => Ok(match name.as_str() {
            "ret" => 1,
            "adv20" => 20,
            _ => 0,
        }),
        Expr::UnaryNeg(child) | Expr::UnaryNot(child) => intraday_warmup(child),
        Expr::Binary { lhs, rhs, .. } => Ok(intraday_warmup(lhs)?.max(intraday_warmup(rhs)?)),
        Expr::Call { name, args } => {
            let function = Function::from_name(name);
            let window_arg = if matches!(function, Some(Function::ClassicRolling)) {
                Some(1)
            } else {
                function.and_then(|f| f.window_arity()).map(|arity| arity - 1)
            };
            let window = match window_arg {
                Some(index) => match extract_positive_window(name, &args[index])? {
                    Window::Bars(w) => w,
                    Window::Duration { .. } => return Err(invalid_intraday(INTRADAY_INTEGER_WINDOW)),
                },
                None => 0,
            };
            let lookback = args.iter().try_fold(0, |max: usize, expr| {
                Ok(max.max(intraday_warmup(expr)?))
            })?;
            Ok(window.saturating_add(lookback))
        }
        _ => Ok(0),
    }
}

/// Count numeric and duration literals before expanding bindings, including in stateful expressions.
pub fn literal_count(expression: &str) -> Result<u32, DslError> {
    parse_with_bindings(expression, HashSet::new(), true).map(|parsed| parsed.literal_count)
}

/// Parse an expression and derive its data requirements, scope and reference symbols.
pub fn analyze(expression: &str) -> Result<Analysis, DslError> {
    let parsed = parse_with_bindings(expression, HashSet::new(), false)?;
    let mut walk = AnalysisWalk::default();
    walk.visit(&parsed.expr, None, &mut Vec::new())?;
    let main = walk.panels.remove(&None).unwrap_or_default();
    Ok(Analysis {
        literal_count: parsed.literal_count,
        uses_pos: parsed.uses_pos,
        uses_portfolio: parsed.uses_portfolio,
        uses_state: parsed.uses_pos || parsed.uses_portfolio,
        requires: main.requirements(),
        fields: main.fields.into_iter().collect(),
        cross_sectional: walk.cross_sectional,
        extra_symbols: main.extra_symbols.into_iter().collect(),
        coarse_refs: walk
            .panels
            .into_iter()
            .map(|(timeframe, reads)| CoarseRef {
                timeframe: timeframe.unwrap(),
                requires: reads.requirements(),
                fields: reads.fields.into_iter().collect(),
                extra_symbols: reads.extra_symbols.into_iter().collect(),
            })
            .collect(),
        intraday_refs: walk.intraday.into_values().collect(),
    })
}

#[derive(Default)]
struct PanelReads {
    fields: BTreeSet<String>,
    extra_symbols: BTreeSet<String>,
}

impl PanelReads {
    fn requirements(&self) -> Vec<String> {
        let mut requires = BTreeSet::new();
        for field in &self.fields {
            let name = field.as_str();
            requires.extend(
                qb_data::field_requirements(name)
                    .unwrap_or(&[name])
                    .iter()
                    .copied(),
            );
        }
        requires.into_iter().map(str::to_string).collect()
    }
}

#[derive(Default)]
struct AnalysisWalk {
    panels: BTreeMap<Option<Timeframe>, PanelReads>,
    cross_sectional: bool,
    intraday: BTreeMap<IntradayKey, IntradayRef>,
}

impl AnalysisWalk {
    fn visit<'e>(
        &mut self,
        e: &'e Expr,
        timeframe: Option<Timeframe>,
        refs: &mut Vec<&'e str>,
    ) -> Result<(), DslError> {
        match e {
            Expr::Number(_) | Expr::Bool(_) | Expr::Duration { .. } | Expr::Str(_) => Ok(()),
            Expr::Field(name) => {
                let ident = name
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_lowercase())
                    .unwrap_or(false)
                    && name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
                if qb_data::field_requirements(name).is_none() && !ident {
                    return Err(DslError::UnknownFieldName(name.clone()));
                }
                self.panels
                    .entry(timeframe)
                    .or_default()
                    .fields
                    .insert(name.clone());
                Ok(())
            }
            Expr::State(_) => Ok(()),
            Expr::UnaryNeg(inner) | Expr::UnaryNot(inner) => self.visit(inner, timeframe, refs),
            Expr::Binary { lhs, rhs, .. } => {
                self.visit(lhs, timeframe, refs)?;
                self.visit(rhs, timeframe, refs)
            }
            Expr::Tf { target, child, .. } => {
                let timeframe = Some(*target);
                // A ref around tf still needs its symbol in the panel that supplies its values.
                self.panels
                    .entry(timeframe)
                    .or_default()
                    .extra_symbols
                    .extend(refs.iter().map(|s| s.to_string()));
                self.visit(child, timeframe, refs)
            }
            Expr::Intraday { fine, child, reducer, bindings } => {
                let key = intraday_key(fine, child, *reducer);
                if !self.intraday.contains_key(&key) {
                    let mut walk = Self::default();
                    walk.visit(child, None, &mut Vec::new())?;
                    let reads = walk.panels.remove(&None).unwrap_or_default();
                    self.intraday.insert(key.clone(), IntradayRef {
                        key: key.clone(),
                        fine: fine.clone(),
                        expr: (**child).clone(),
                        reducer: *reducer,
                        requires: reads.requirements(),
                        fields: reads.fields.into_iter().collect(),
                        extra_symbols: reads.extra_symbols.into_iter().collect(),
                        warmup_bars: intraday_warmup(child)?,
                        bindings: BTreeSet::new(),
                    });
                }
                let read = self.intraday.get_mut(&key).unwrap();
                read.bindings.extend(bindings.iter().cloned());
                read.extra_symbols.extend(refs.iter().map(|s| s.to_string()));
                read.extra_symbols.sort_unstable();
                read.extra_symbols.dedup();
                Ok(())
            }
            Expr::Call { name, args } => {
                match Function::from_name(name) {
                    Some(Function::Ref) => {
                        let (symbol, child) = ref_arguments(args)?;
                        if name == "ref_segment" {
                            self.panels.entry(timeframe).or_default().extra_symbols.insert(symbol.into());
                            return self.visit(child, timeframe, refs);
                        }
                        self.panels
                            .entry(timeframe)
                            .or_default()
                            .extra_symbols
                            .insert(symbol.into());
                        refs.push(symbol);
                        self.visit(child, timeframe, refs)?;
                        refs.pop();
                        return Ok(());
                    }
                    Some(Function::CrossSection(_) | Function::Group(_) | Function::Neutralize | Function::Scale) => {
                        self.cross_sectional = true;
                    }
                    Some(Function::Atr) => self.panels.entry(timeframe).or_default().fields
                        .extend(["high".into(), "low".into(), "close".into()]),
                    Some(_) => {}
                    None => return Err(DslError::UnknownSymbol(name.clone())),
                }
                for a in args {
                    self.visit(a, timeframe, refs)?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Default)]
pub struct EvalContext<'a> {
    pub coarse_panels: BTreeMap<Timeframe, &'a MarketPanel>,
    pub intraday_results: BTreeMap<IntradayKey, &'a [f64]>,
}

/// Evaluate the expanded expression directly on the fine panel using finite trailing windows.
pub fn eval_intraday_expr(panel: &MarketPanel, reference: &IntradayRef) -> Result<Vec<f64>, DslError> {
    check_bindings(panel, &reference.bindings)?;
    let ctx = EvalContext::default();
    let mut evaluator = Evaluator::new(panel, &ctx, &reference.expr);
    evaluator.intraday = true;
    Ok(evaluator.eval_numeric(&reference.expr, "intraday")?
        .into_vec(panel.n_dates() * panel.n_symbols()))
}

/// Evaluate a DSL expression against a MarketPanel, producing a [T x N] row-major Vec<f64>.
pub fn eval(panel: &MarketPanel, expression: &str) -> Result<Vec<f64>, DslError> {
    eval_with_context(panel, expression, &EvalContext::default())
}

/// Evaluate with the panels needed by `tf`, aligning completed bars to the current panel.
pub fn eval_with_context(
    panel: &MarketPanel,
    expression: &str,
    ctx: &EvalContext<'_>,
) -> Result<Vec<f64>, DslError> {
    let categorical_fields = std::iter::once(panel)
        .chain(ctx.coarse_panels.values().copied())
        .flat_map(|p| p.categorical.keys().filter(|name| p.field(name).is_none()))
        .map(String::as_str)
        .collect();
    let parsed = parse_with_bindings(expression, categorical_fields, false)?;
    if parsed.uses_pos || parsed.uses_portfolio {
        return Err(DslError::StateRequired);
    }
    check_bindings(panel, &parsed.bindings)?;
    Ok(Evaluator::new(panel, ctx, &parsed.expr)
        .eval_numeric(&parsed.expr, "formula result")?
        .into_vec(panel.n_dates() * panel.n_symbols()))
}

fn check_bindings<'a>(panel: &MarketPanel, bindings: impl IntoIterator<Item = &'a String>) -> Result<(), DslError> {
    for name in bindings {
        if panel.field(name).is_some() || panel.categorical_field(name).is_some() {
            return Err(DslError::Parse(format!(
                "let binding '{name}' conflicts with a panel field"
            )));
        }
    }
    Ok(())
}

#[derive(Clone)]
enum Value<'a> {
    Numeric(NumericValue<'a>),
    Categorical(&'a CategoricalColumn),
}

#[derive(Clone)]
enum NumericValue<'a> {
    Scalar(f64),
    Field(&'a [f64]),
    Computed(Arc<Vec<f64>>),
}

impl NumericValue<'_> {
    fn as_slice(&self) -> Option<&[f64]> {
        match self {
            Self::Scalar(_) => None,
            Self::Field(v) => Some(v),
            Self::Computed(v) => Some(v),
        }
    }

    #[inline]
    fn at(&self, i: usize) -> f64 {
        match self {
            Self::Scalar(v) => *v,
            Self::Field(v) => v[i],
            Self::Computed(v) => v[i],
        }
    }

    fn into_vec(self, total: usize) -> Vec<f64> {
        match self {
            Self::Scalar(v) => vec![v; total],
            Self::Field(v) => v.to_vec(),
            Self::Computed(v) => Arc::unwrap_or_clone(v),
        }
    }
}

impl From<Vec<f64>> for NumericValue<'_> {
    fn from(values: Vec<f64>) -> Self {
        Self::Computed(Arc::new(values))
    }
}

impl<'a> From<NumericValue<'a>> for Value<'a> {
    fn from(value: NumericValue<'a>) -> Self {
        Self::Numeric(value)
    }
}

impl From<Vec<f64>> for Value<'_> {
    fn from(values: Vec<f64>) -> Self {
        Self::Numeric(values.into())
    }
}

fn unary<'a>(x: &NumericValue<'a>, f: impl Fn(f64) -> f64 + Sync) -> NumericValue<'a> {
    match x.as_slice() {
        Some(values) => values.par_iter().map(|&v| f(v)).collect::<Vec<_>>().into(),
        None => NumericValue::Scalar(f(x.at(0))),
    }
}

fn binary<'a>(
    a: &NumericValue<'a>,
    b: &NumericValue<'a>,
    f: impl Fn(f64, f64) -> f64 + Sync,
) -> NumericValue<'a> {
    match (a.as_slice(), b.as_slice()) {
        (Some(a), Some(b)) => a
            .par_iter()
            .zip(b)
            .map(|(&x, &y)| f(x, y))
            .collect::<Vec<_>>()
            .into(),
        (Some(a), None) => {
            let y = b.at(0);
            a.par_iter().map(|&x| f(x, y)).collect::<Vec<_>>().into()
        }
        (None, Some(b)) => {
            let x = a.at(0);
            b.par_iter().map(|&y| f(x, y)).collect::<Vec<_>>().into()
        }
        (None, None) => NumericValue::Scalar(f(a.at(0), b.at(0))),
    }
}

fn ternary<'a>(
    a: &NumericValue<'a>,
    b: &NumericValue<'a>,
    c: &NumericValue<'a>,
    total: usize,
    f: impl Fn(f64, f64, f64) -> f64 + Sync,
) -> NumericValue<'a> {
    if matches!(
        (a, b, c),
        (NumericValue::Scalar(_), NumericValue::Scalar(_), NumericValue::Scalar(_))
    ) {
        NumericValue::Scalar(f(a.at(0), b.at(0), c.at(0)))
    } else {
        (0..total)
            .into_par_iter()
            .map(|i| f(a.at(i), b.at(i), c.at(i)))
            .collect::<Vec<_>>()
            .into()
    }
}

struct Node<'a> {
    remaining: usize,
    value: Option<Value<'a>>,
}

struct Evaluator<'a, 'e, 'c> {
    panel: &'a MarketPanel,
    ctx: &'c EvalContext<'a>,
    nodes: HashMap<&'e Expr, Node<'a>>,
    intraday: bool,
}

impl<'a, 'e, 'c> Evaluator<'a, 'e, 'c> {
    fn new(panel: &'a MarketPanel, ctx: &'c EvalContext<'a>, expr: &'e Expr) -> Self {
        let mut evaluator = Self { panel, ctx, nodes: HashMap::new(), intraday: false };
        evaluator.visit(expr);
        evaluator
    }

    // Parsing already normalizes grouping, unary plus, identifier case and literal spelling.
    // Structural keys preserve evaluation order and the exact bits of numeric literals.
    fn visit(&mut self, expr: &'e Expr) {
        if let Some(node) = self.nodes.get_mut(expr) {
            node.remaining += 1;
            return;
        }
        self.nodes.insert(
            expr,
            Node {
                remaining: 1,
                value: None,
            },
        );
        match expr {
            // Each tf body gets its own evaluator and expression cache.
            Expr::Number(_) | Expr::Bool(_) | Expr::Duration { .. } | Expr::Str(_) | Expr::Field(_) | Expr::Tf { .. }
            | Expr::Intraday { .. } | Expr::State(_) => {}
            Expr::UnaryNeg(inner) | Expr::UnaryNot(inner) => self.visit(inner),
            Expr::Binary { lhs, rhs, .. } => {
                self.visit(lhs);
                self.visit(rhs);
            }
            Expr::Call { args, .. } => {
                for arg in args {
                    self.visit(arg);
                }
            }
        }
    }

    fn eval(&mut self, expr: &'e Expr) -> Result<Value<'a>, DslError> {
        let node = self.nodes.get_mut(expr).unwrap();
        node.remaining -= 1;
        let reused = node.remaining != 0;
        if let Some(value) = if reused {
            node.value.clone()
        } else {
            node.value.take()
        } {
            return Ok(value);
        }

        let value = match expr {
            Expr::Number(v) => NumericValue::Scalar(*v).into(),
            Expr::Bool(v) => NumericValue::Scalar(f64::from(*v)).into(),
            Expr::Duration { .. } | Expr::Str(_) => unreachable!("literal positions are validated when parsing"),
            Expr::Field(name) => {
                if let Some(values) = self.panel.field(name) {
                    NumericValue::Field(values).into()
                } else if let Some(column) = self.panel.categorical_field(name) {
                    Value::Categorical(column)
                } else {
                    return Err(DslError::UnknownSymbol(name.clone()));
                }
            }
            Expr::UnaryNeg(inner) => unary(&self.eval_numeric(inner, "unary '-'")?, |v| -v).into(),
            Expr::UnaryNot(inner) => unary(&self.eval_numeric(inner, "not")?, |v| f64::from(!truth(v))).into(),
            Expr::State(_) => return Err(DslError::StateRequired),
            Expr::Binary { op, lhs, rhs } => {
                let a = self.eval_numeric(lhs, "binary operator")?;
                let b = self.eval_numeric(rhs, "binary operator")?;
                binary(&a, &b, |x, y| op.eval(x, y)).into()
            }
            Expr::Call { name, args } => {
                let result = self.call(name, args)?;
                if self.panel.segments.items.is_empty() {
                    result
                } else if let Some(op) = Function::from_name(name).filter(|op| op.window_arity().is_some_and(|arity|!classic::uses_qlib_window(name,args,arity)))
                    && let Value::Numeric(ref values) = result
                {
                    let pos = op.window_arity().unwrap()-1;
                    let w = extract_positive_window(name, &args[pos])?.in_bars(name, self.panel)?;
                    let distance = if matches!(op, Function::Lag) { w } else { w - 1 };
                    let n = self.panel.n_symbols();
                    let starts: Vec<_> = (0..n).map(|s| self.panel.segment(s).map_or(0, |seg|
                        self.panel.bars.partition_point(|&bar| bar < seg.start.and_hms_opt(0,0,0).unwrap().and_utc().timestamp_millis()))).collect();
                    let cuts=reference_cuts(self.panel,args);
                    let mut out: Vec<_> = (0..n*self.panel.n_dates()).map(|i| {
                        let t = i/n;
                        if t < starts[i%n].saturating_add(distance) { f64::NAN } else { values.at(i) }
                    }).collect();
                    for t in cuts {
                        let end = (t+distance).min(self.panel.n_dates());
                        out[t*n..end*n].fill(f64::NAN);
                    }
                    out.into()
                } else { result }
            },
            Expr::Tf { target, child, bindings } => self.eval_tf(*target, child, bindings)?.into(),
            Expr::Intraday { fine, child, reducer, .. } => {
                let key = intraday_key(fine, child, *reducer);
                let result = self.ctx.intraday_results.get(&key)
                    .ok_or_else(|| invalid_intraday("调用方未提供盘中聚合结果"))?;
                if result.len() != self.panel.n_dates() * self.panel.n_symbols() {
                    return Err(invalid_intraday("盘中聚合结果长度必须等于主面板的 T × N"));
                }
                NumericValue::Field(result).into()
            }
        };
        if reused {
            self.nodes.get_mut(expr).unwrap().value = Some(value.clone());
        }
        Ok(value)
    }

    fn eval_numeric(&mut self, expr: &'e Expr, func: &str) -> Result<NumericValue<'a>, DslError> {
        match self.eval(expr)? {
            Value::Numeric(value) => Ok(value),
            Value::Categorical(_) => Err(DslError::InvalidArgs {
                func: func.into(),
                msg: "expected a numeric value; found a categorical field".into(),
            }),
        }
    }

    fn eval_tf(
        &self,
        target: Timeframe,
        child: &'e Expr,
        bindings: &[String],
    ) -> Result<Vec<f64>, DslError> {
        let panel = self.panel;
        validate_tf_target(panel.timeframe, target)?;
        let invalid = |msg| DslError::InvalidArgs {
            func: "tf".into(),
            msg,
        };
        let coarse = self
            .ctx
            .coarse_panels
            .get(&target)
            .copied()
            .ok_or_else(|| {
                invalid(format!(
                    "evaluation context did not provide a {target} panel"
                ))
            })?;
        if coarse.timeframe != target {
            return Err(invalid(format!(
                "evaluation context supplied a {} panel for target {target}",
                coarse.timeframe
            )));
        }
        for p in [panel, coarse] {
            if p.bar_ends.len() != p.n_dates() {
                return Err(invalid(format!(
                    "{} panel bar_ends length must match its bar count",
                    p.timeframe
                )));
            }
        }
        check_bindings(coarse, bindings)?;
        let values = Evaluator::new(coarse, self.ctx, child).eval_numeric(child, "tf")?;
        let mut out = vec![f64::NAN; panel.n_dates() * panel.n_symbols()];
        if out.is_empty() {
            return Ok(out);
        }
        let coarse_symbols: Vec<_> = panel
            .symbols
            .iter()
            .enumerate()
            .map(|(s,symbol)| {
                if let Some(seg)=panel.segment(s) {
                    (0..coarse.n_symbols()).find(|&k|coarse.segment(k)
                        .is_some_and(|other|other.segment_id==seg.segment_id))
                } else {coarse.resolve_symbol(symbol)}
            })
            .collect();
        for (&end, row) in panel
            .bar_ends
            .iter()
            .zip(out.chunks_exact_mut(panel.n_symbols()))
        {
            let index = coarse
                .bar_ends
                .partition_point(|&coarse_end| coarse_end <= end);
            if let Some(c) = index.checked_sub(1) {
                let offset = c * coarse.n_symbols();
                for (cell, &symbol) in row.iter_mut().zip(&coarse_symbols) {
                    if let Some(s) = symbol {
                        *cell = values.at(offset + s);
                    }
                }
            }
        }
        Ok(out)
    }

    fn call(&mut self, name: &str, args: &'e [Expr]) -> Result<Value<'a>, DslError> {
        let panel = self.panel;
        let t_len = panel.n_dates();
        let n_len = panel.n_symbols();
        let total = t_len * n_len;

        let function =
            Function::from_name(name).ok_or_else(|| DslError::UnknownSymbol(name.into()))?;
        match function {
            Function::UnaryPlus => Ok(self.eval_numeric(&args[0], "unary '+'")?.into()),
            Function::Atr => {
                let window = extract_positive_window(name, &args[0])?.in_bars(name, panel)?;
                Ok(qb_data::wilder_atr(panel, window).into())
            }
            Function::UnaryMath => {
                check_arity(name, args, 1)?;
                let x = self.eval_numeric(&args[0], name)?;
                let result = match name {
                    "abs" => unary(&x, f64::abs),
                    "sqrt" => unary(&x, f64::sqrt),
                    "exp" => unary(&x, finite_exp),
                    "tanh" => unary(&x, f64::tanh),
                    "log" => unary(&x, |x| if x > 0.0 { x.ln() } else { f64::NAN }),
                    _ => unary(&x, |x| {
                        if !x.is_finite() {
                            f64::NAN
                        } else if x > 0.0 {
                            1.0
                        } else if x < 0.0 {
                            -1.0
                        } else {
                            0.0
                        }
                    }),
                };
                Ok(result.into())
            }
            Function::BinaryMath => {
                check_arity(name, args, 2)?;
                let a = self.eval_numeric(&args[0], name)?;
                let b = self.eval_numeric(&args[1], name)?;
                let result = match name {
                    "min" => binary(&a, &b, f64::min),
                    "pow" => binary(&a, &b, safe_pow),
                    _ => binary(&a, &b, f64::max),
                };
                Ok(result.into())
            }
            Function::TernaryMath => {
                check_arity(name, args, 3)?;
                let a = self.eval_numeric(&args[0], name)?;
                let b = self.eval_numeric(&args[1], name)?;
                let c = self.eval_numeric(&args[2], name)?;
                let result = if name == "clip" {
                    ternary(&a, &b, &c, total, |v, lo, hi| {
                        if v.is_finite() {
                            v.max(lo).min(hi)
                        } else {
                            f64::NAN
                        }
                    })
                } else {
                    ternary(&a, &b, &c, total, |c, x, y| {
                        if !c.is_finite() {
                            f64::NAN
                        } else if c > 0.0 {
                            x
                        } else {
                            y
                        }
                    })
                };
                Ok(result.into())
            }
            Function::Lag => {
                let w = extract_positive_window(name, &args[1])?.in_bars(name, panel)?;
                let x = self.eval_numeric(&args[0], name)?;
                let mut out = vec![f64::NAN; total];
                for i in (w.min(t_len) * n_len)..total {
                    let prev = x.at(i - w * n_len);
                    out[i] = match name {
                        "ts_delay" => prev,
                        "ts_delta" => x.at(i) - prev,
                        _ => {
                            let cur = x.at(i);
                            if prev.is_finite() && prev.abs() > 1e-12 && cur.is_finite() {
                                cur / prev - 1.0
                            } else {
                                f64::NAN
                            }
                        }
                    };
                }
                Ok(out.into())
            }
            Function::ClassicRolling => {
                let (window, operation) = classic::rolling_args(name, args)?;
                let w = window.in_bars(name, panel)?;
                let x = self.eval_numeric(&args[0], name)?;
                let values = match operation {
                    classic::Operation::LegacyExtreme => rolling(name, &x, t_len, n_len, w),
                    _ => classic::rolling(operation, &x, t_len, n_len, w, &classic::Starts::new(panel,args)),
                };
                Ok(values.into())
            }
            Function::Scale => {
                let amount = classic::scale_args(name, args)?;
                let x = self.eval_numeric(&args[0], name)?;
                Ok(cross_section(CsOp::Scale(amount), panel, &x).into())
            }
            Function::Rolling => {
                let w = extract_positive_window(name, &args[1])?.in_bars(name, panel)?;
                let x = self.eval_numeric(&args[0], name)?;
                // Broadcast references may change their underlying security even
                // when the destination column has no discontinuity. Restart kernels,
                // including recursive EMA and compensated sums, at each such cut.
                if classic::uses_qlib_window(name,args,2) {
                    return Ok(classic::qlib_rolling(name,&x,t_len,n_len,w,&classic::Starts::new(panel,args)).into());
                }
                let kernel=if self.intraday {rolling_intraday} else {rolling};
                let cuts=reference_cuts(panel,args);
                let values = if cuts.is_empty() {
                    kernel(name,&x,t_len,n_len,w)
                } else {
                    let mut values=Vec::with_capacity(total);
                    let mut first=0;
                    for end in cuts.into_iter().chain([t_len]) {
                        let input=match x.as_slice(){
                            Some(v)=>NumericValue::Field(&v[first*n_len..end*n_len]),
                            None=>NumericValue::Scalar(x.at(0)),
                        };
                        values.extend(kernel(name,&input,end-first,n_len,w));
                        first=end;
                    }
                    values
                };
                Ok(values.into())
            }
            Function::TimeRank => {
                let w = extract_positive_window(name, &args[1])?.in_bars(name, panel)?;
                let x = self.eval_numeric(&args[0], name)?;
                if classic::uses_qlib_window(name, args, 2) {
                    return Ok(classic::qlib_rolling(name, &x, t_len, n_len, w, &classic::Starts::new(panel,args)).into());
                }
                let cols: Vec<Vec<f64>> = (0..n_len)
                    .into_par_iter()
                    .map(|s| {
                        let mut col = vec![f64::NAN; t_len];
                        for t in (w - 1)..t_len {
                            let start = t + 1 - w;
                            let cur = x.at(t * n_len + s);
                            if cur.is_finite() {
                                let mut less = 0usize;
                                let mut eq = 0usize;
                                let mut cnt = 0usize;
                                for k in start..=t {
                                    let v = x.at(k * n_len + s);
                                    if v.is_finite() {
                                        cnt += 1;
                                        if v < cur {
                                            less += 1;
                                        } else if (v - cur).abs() < 1e-12 {
                                            eq += 1;
                                        }
                                    }
                                }
                                if cnt >= 2 {
                                    col[t] = (less as f64 + 0.5 * eq as f64) / cnt as f64;
                                }
                            }
                        }
                        col
                    })
                    .collect();
                let mut out = vec![f64::NAN; total];
                for (s, col) in cols.into_iter().enumerate() {
                    for t in 0..t_len {
                        out[t * n_len + s] = col[t];
                    }
                }
                Ok(out.into())
            }
            Function::TimeCorr => {
                let w = extract_positive_window(name, &args[2])?.in_bars(name, panel)?;
                let x = self.eval_numeric(&args[0], name)?;
                let y = self.eval_numeric(&args[1], name)?;
                if classic::uses_qlib_window(name, args, 3) {
                    return Ok(classic::qlib_corr(&x, &y, t_len, n_len, w, &classic::Starts::new(panel,args)).into());
                }
                let cols: Vec<Vec<f64>> = (0..n_len)
                    .into_par_iter()
                    .map(|s| {
                        let mut col = vec![f64::NAN; t_len];
                        for t in (w - 1)..t_len {
                            let start = t + 1 - w;
                            let mut sx = 0.0;
                            let mut sy = 0.0;
                            let mut cnt = 0usize;
                            for k in start..=t {
                                let vx = x.at(k * n_len + s);
                                let vy = y.at(k * n_len + s);
                                if vx.is_finite() && vy.is_finite() {
                                    sx += vx;
                                    sy += vy;
                                    cnt += 1;
                                }
                            }
                            if cnt >= 3 {
                                let mx = sx / cnt as f64;
                                let my = sy / cnt as f64;
                                let (mut cov, mut vx2, mut vy2) = (0.0, 0.0, 0.0);
                                for k in start..=t {
                                    let vx = x.at(k * n_len + s);
                                    let vy = y.at(k * n_len + s);
                                    if vx.is_finite() && vy.is_finite() {
                                        let dx = vx - mx;
                                        let dy = vy - my;
                                        cov += dx * dy;
                                        vx2 += dx * dx;
                                        vy2 += dy * dy;
                                    }
                                }
                                let denom = (vx2 * vy2).sqrt();
                                if denom > 1e-12 {
                                    col[t] = cov / denom;
                                }
                            }
                        }
                        col
                    })
                    .collect();
                let mut out = vec![f64::NAN; total];
                for (s, col) in cols.into_iter().enumerate() {
                    for t in 0..t_len {
                        out[t * n_len + s] = col[t];
                    }
                }
                Ok(out.into())
            }
            Function::Ref => {
                let (symbol, child) = ref_arguments(args)?;
                let value = self.eval_numeric(child, name)?;
                let fixed = name == "ref_segment";
                let candidates: Vec<_> = (0..n_len).filter(|&s| {
                    if fixed {
                        panel.segment(s).is_some_and(|seg| seg.segment_id == symbol)
                    } else {
                        panel.resolve_symbol(symbol).is_some_and(|i| panel.display(i) == panel.display(s))
                                || panel.segment(s).is_some_and(|seg|seg.aliases.iter().any(|a|a.symbol==symbol))
                    }
                }).collect();
                if candidates.is_empty() {
                    return Err(DslError::InvalidArgs {
                        func: name.into(),
                        msg: if fixed { format!("selection_not_known: {symbol}") }
                            else { format!("reference symbol '{symbol}' is missing from the panel") },
                    });
                }
                let mut out = vec![f64::NAN; total];
                for (t, row) in out.chunks_exact_mut(n_len).enumerate() {
                    for &s in &candidates {
                        let i = t * n_len + s;
                        if !fixed && symbol.contains(':') && panel.display_at(t,s)!=symbol {continue}
                        if panel.segment(s).is_none() || panel.close[i].is_finite() {
                            row.fill(value.at(i));
                            break;
                        }
                    }
                }
                Ok(out.into())
            }
            Function::CrossSection(op) => {
                check_arity(name, args, 1)?;
                let x = self.eval_numeric(&args[0], name)?;
                Ok(cross_section(op, panel, &x).into())
            }
            Function::Group(op) => {
                check_arity(name, args, 2)?;
                let x = self.eval_numeric(&args[0], name)?;
                let Value::Categorical(group) = self.eval(&args[1])? else {
                    return Err(DslError::InvalidArgs {
                        func: name.into(),
                        msg: "second argument must be a categorical field".into(),
                    });
                };
                Ok(group_section(op, panel, &x, group).into())
            }
            Function::Neutralize => {
                if args.len() < 2 {
                    return Err(DslError::InvalidArgs {
                        func: name.into(),
                        msg: "expected a numeric response and at least one regressor".into(),
                    });
                }
                neutralize::check_cardinality(panel, &args[1..])?;
                let y = self.eval_numeric(&args[0], name)?;
                let regressors = args[1..]
                    .iter()
                    .map(|arg| self.eval(arg))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(neutralize::residuals(panel, &y, &regressors).into())
            }
        }
    }
}

fn reference_cuts(panel:&MarketPanel,args:&[Expr])->Vec<usize>{
    if panel.segments.items.is_empty(){return Vec::new()}
    let mut refs=HashSet::new();
    for arg in args {collect_refs(arg,&mut refs);}
    let mut cuts=Vec::new();
    for seg in panel.segments.items.values(){
        for a in &seg.aliases {
            if refs.contains(a.symbol.as_str()) || (a.start==seg.start && refs.contains(seg.segment_id.as_str()))
                || a.symbol.split_once(':').is_some_and(|(_,raw)|refs.contains(raw)) {
                let start=a.start.and_hms_opt(0,0,0).unwrap().and_utc().timestamp_millis();
                let mut t=panel.bars.partition_point(|&bar|bar<start);
                if panel.timeframe==Timeframe::H4 && let Some(s)=panel.symbols.iter().position(|k|
                    panel.segments.items.get(k).is_some_and(|v|v.segment_id==seg.segment_id)) {
                    while t<panel.n_dates() && panel.bar_date(t)==a.start && !panel.close[panel.idx(t,s)].is_finite(){t+=1;}
                }
                if t>0 && t<panel.n_dates(){cuts.push(t);}
            }
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}
fn collect_refs<'a>(expr: &'a Expr, refs: &mut HashSet<&'a str>) {
    match expr {
        Expr::Call { name, args } => {
            if matches!(name.as_str(),"ref"|"ref_segment") && let Some(Expr::Str(symbol)) = args.first() { refs.insert(symbol); }
            for arg in args { collect_refs(arg, refs); }
        }
        Expr::UnaryNeg(x) | Expr::UnaryNot(x) | Expr::Tf { child:x, .. } | Expr::Intraday { child:x, .. } => collect_refs(x, refs),
        Expr::Binary { lhs, rhs, .. } => { collect_refs(lhs, refs); collect_refs(rhs, refs); }
        _ => {}
    }
}

fn truth(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

impl BinOp {
    fn eval(self, x: f64, y: f64) -> f64 {
        let compare = |test| if x.is_finite() && y.is_finite() {
            f64::from(test)
        } else {
            f64::NAN
        };
        match self {
            Self::Add => x + y,
            Self::Sub => x - y,
            Self::Mul => x * y,
            Self::Div if y == 0.0 => f64::NAN,
            Self::Div => x / y,
            Self::Gt => compare(x > y),
            Self::Ge => compare(x >= y),
            Self::Lt => compare(x < y),
            Self::Le => compare(x <= y),
            Self::Eq => compare((x - y).abs() < 1e-12),
            Self::Ne => compare((x - y).abs() >= 1e-12),
            Self::And => f64::from(truth(x) && truth(y)),
            Self::Or => f64::from(truth(x) || truth(y)),
        }
    }
}

fn finite_exp(x: f64) -> f64 {
    let result = x.exp();
    if result.is_finite() { result } else { f64::NAN }
}

fn safe_pow(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() { return f64::NAN; }
    if (x < 0.0 && y.fract() != 0.0) || (x == 0.0 && y < 0.0) {
        return f64::NAN;
    }
    let result = x.powf(y);
    if result.is_finite() { result } else { f64::NAN }
}

// Direct per-cell accumulation is O(T × N × n) and preserves bitwise results across Rayon partitions.
fn rolling_decay(x: &NumericValue<'_>, dates: usize, symbols: usize, window: usize) -> Vec<f64> {
    (0..dates * symbols).into_par_iter().map(|i| {
        let t = i / symbols;
        if t + 1 < window { return f64::NAN; }
        let mut sum = 0.0;
        for k in 0..window {
            let v = x.at((t - k) * symbols + i % symbols);
            if v.is_nan() { return f64::NAN; }
            sum += v * (window - k) as f64;
        }
        sum / ((window as f64) * (window as f64 + 1.0) / 2.0)
    }).collect()
}

fn rolling_intraday(name: &str, x: &NumericValue<'_>, dates: usize, symbols: usize, window: usize) -> Vec<f64> {
    // A window must produce the same bits regardless of the fine panel's start
    // or Rayon partition. Start each accumulator at the first bar of its window.
    if matches!(name, "ts_min" | "ts_max" | "ts_argmin" | "ts_argmax" | "ts_decay_linear") {
        return rolling(name, x, dates, symbols, window);
    }
    let alpha = 2.0 / (window as f64 + 1.0);
    (0..dates * symbols).into_par_iter().map(|i| {
        let t = i / symbols;
        let start = (t + 1).saturating_sub(window);
        let values = (start..=t).map(|k| x.at(k * symbols + i % symbols));
        if name == "ts_ema" {
            if !x.at(i).is_finite() {
                return f64::NAN;
            }
            return values.filter(|v| v.is_finite()).reduce(|ema, v| {
                alpha * v + (1.0 - alpha) * ema
            }).unwrap_or(f64::NAN);
        }
        if t + 1 < window {
            return f64::NAN;
        }
        let min_samples = window.div_ceil(2);
        if name == "ts_std" {
            let mut state = Variance::default();
            for v in values.filter(|v| v.is_finite()) {
                state.push(v);
            }
            state.std_with(Variance::default(), min_samples.max(2))
        } else {
            let mut state = RollingSum::default();
            for v in values.filter(|v| v.is_finite()) {
                state.count += 1;
                state.add(v);
            }
            if state.count < min_samples {
                return f64::NAN;
            }
            let sum = (state.sum + state.correction) / state.scale;
            if name == "ts_mean" { sum / state.count as f64 } else { sum }
        }
    }).collect()
}

fn rolling(name: &str, x: &NumericValue<'_>, dates: usize, symbols: usize, window: usize) -> Vec<f64> {
    if name == "ts_decay_linear" { return rolling_decay(x, dates, symbols, window); }
    let mut out = vec![f64::NAN; dates * symbols];
    if out.is_empty() {
        return out;
    }
    if name == "ts_ema" {
        let alpha = 2.0 / (window as f64 + 1.0);
        let mut state = vec![f64::NAN; symbols];
        for (t, row) in out.chunks_exact_mut(symbols).enumerate() {
            for (s, (dst, ema)) in row.iter_mut().zip(&mut state).enumerate() {
                let v = x.at(t * symbols + s);
                if v.is_finite() {
                    *ema = if ema.is_finite() {
                        alpha * v + (1.0 - alpha) * *ema
                    } else {
                        v
                    };
                    *dst = *ema;
                }
            }
        }
        return out;
    }
    if window > dates {
        return out;
    }
    let Some(input) = x.as_slice() else {
        let v = x.at(0);
        if v.is_finite() && (name != "ts_std" || window >= 2) {
            let result = match name {
                "ts_sum" => (0..window).fold(0.0, |sum, _| sum + v),
                "ts_mean" => (0..window).fold(0.0, |sum, _| sum + v) / window as f64,
                "ts_std" => 0.0,
                "ts_argmin" | "ts_argmax" => 0.0,
                _ => v,
            };
            out[(window - 1) * symbols..].fill(result);
        }
        return out;
    };

    if name == "ts_std" {
        rolling_std(input, &mut out, symbols, window);
        return out;
    }

    // Each parallel block reads at most one block of preceding history. Output rows are disjoint.
    let block = dates.div_ceil(rayon::current_num_threads()).max(window);
    out.par_chunks_mut(block * symbols)
        .enumerate()
        .for_each(|(idx, rows)| {
            let first = idx * block;
            let history = first.saturating_sub(window - 1);
            match name {
                "ts_min" => rolling_extreme(input, rows, symbols, window, first, history, f64::min, false),
                "ts_max" => rolling_extreme(input, rows, symbols, window, first, history, f64::max, false),
                "ts_argmin" => rolling_extreme(input, rows, symbols, window, first, history, f64::min, true),
                "ts_argmax" => rolling_extreme(input, rows, symbols, window, first, history, f64::max, true),
                _ => rolling_sum(
                    input,
                    rows,
                    symbols,
                    window,
                    first,
                    history,
                    name == "ts_mean",
                ),
            }
        });
    out
}

#[derive(Clone)]
struct RollingSum {
    count: usize,
    sum: f64,
    correction: f64,
    scale: f64,
}

impl Default for RollingSum {
    fn default() -> Self {
        Self { count: 0, sum: 0.0, correction: 0.0, scale: 1.0 }
    }
}

impl RollingSum {
    #[inline]
    fn add(&mut self, value: f64) {
        let mut value = value * self.scale;
        let mut next = self.sum + value;
        if next.is_infinite() {
            // Keep a finite accumulator so later windows recover after an overflowing sum.
            self.scale *= 0.5;
            self.sum *= 0.5;
            self.correction *= 0.5;
            value *= 0.5;
            next = self.sum + value;
        }
        // Neumaier compensation also retains small values when a large value leaves the window.
        self.correction += if self.sum.abs() >= value.abs() {
            (self.sum - next) + value
        } else {
            (value - next) + self.sum
        };
        self.sum = next;
    }
}

fn rolling_sum(
    input: &[f64],
    out: &mut [f64],
    symbols: usize,
    window: usize,
    first: usize,
    history: usize,
    mean: bool,
) {
    let min_samples = window.div_ceil(2);
    let mut state = vec![RollingSum::default(); symbols];
    for t in history..first + out.len() / symbols {
        let row = &input[t * symbols..(t + 1) * symbols];
        if t - history >= window {
            let old = (t - window) * symbols;
            for (m, &v) in state.iter_mut().zip(&input[old..old + symbols]) {
                if v.is_finite() {
                    m.count -= 1;
                    if m.count == 0 {
                        *m = RollingSum::default();
                    } else {
                        m.add(-v);
                    }
                }
            }
        }
        for (m, &v) in state.iter_mut().zip(row) {
            if v.is_finite() {
                m.count += 1;
                m.add(v);
            }
        }
        if t >= first && t + 1 >= window {
            let offset = (t - first) * symbols;
            for (dest, m) in out[offset..offset + symbols].iter_mut().zip(&state) {
                if m.count >= min_samples {
                    let sum = (m.sum + m.correction) / m.scale;
                    *dest = if mean { sum / m.count as f64 } else { sum };
                }
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Variance {
    count: usize,
    anchor: f64,
    mean: f64,
    m2: f64,
}

impl Variance {
    #[inline]
    fn push(&mut self, value: f64) {
        if self.count == 0 {
            self.anchor = value;
        }
        self.count += 1;
        let shifted = value - self.anchor;
        let delta = shifted - self.mean;
        if delta.is_infinite() {
            self.m2 = f64::INFINITY;
            return;
        }
        self.mean += delta / self.count as f64;
        self.m2 += delta * (shifted - self.mean);
    }

    #[inline]
    fn std_with(self, other: Self, min_samples: usize) -> f64 {
        let count = self.count + other.count;
        if count < min_samples {
            return f64::NAN;
        }
        let mut m2 = self.m2 + other.m2;
        if m2.is_infinite() {
            return m2;
        }
        if self.count != 0 && other.count != 0 {
            let delta = (self.anchor - other.anchor) + (self.mean - other.mean);
            m2 += delta * delta * (self.count as f64 * other.count as f64 / count as f64);
        }
        (m2 / (count - 1) as f64).sqrt()
    }
}

fn rolling_std(input: &[f64], out: &mut [f64], symbols: usize, window: usize) {
    if window < 2 {
        return;
    }
    let min_samples = window.div_ceil(2).max(2);
    let block_size = symbols * window;
    let empty = Variance::default();
    // Each full window is a suffix of the preceding block and a prefix of the current block.
    // Merge centered Welford states without subtracting a departing outlier from the variance.
    out.par_chunks_mut(block_size).enumerate().for_each_init(
        || (vec![empty; symbols], Vec::new()),
        |(state, suffix), (block, rows)| {
            let start = block * block_size;
            if block > 0 {
                suffix.resize(block_size - symbols, empty);
                state.fill(empty);
                let previous = &input[start - block_size + symbols..start];
                for (src, dst) in previous
                    .chunks_exact(symbols)
                    .zip(suffix.chunks_exact_mut(symbols))
                    .rev()
                {
                    for ((m, &v), slot) in state.iter_mut().zip(src).zip(dst) {
                        if v.is_finite() {
                            m.push(v);
                        }
                        *slot = *m;
                    }
                }
            }
            state.fill(empty);
            for (t, row) in rows.chunks_exact_mut(symbols).enumerate() {
                let offset = t * symbols;
                let current = &input[start + offset..start + offset + symbols];
                for (s, ((m, &v), dst)) in state.iter_mut().zip(current).zip(row).enumerate() {
                    if v.is_finite() {
                        m.push(v);
                    }
                    if t + 1 == window {
                        *dst = m.std_with(empty, min_samples);
                    } else if block > 0 {
                        *dst = m.std_with(suffix[offset + s], min_samples);
                    }
                }
            }
        },
    );
}

fn rolling_extreme(
    input: &[f64],
    out: &mut [f64],
    symbols: usize,
    window: usize,
    first: usize,
    history: usize,
    extreme: impl Fn(f64, f64) -> f64,
    return_offset: bool,
) {
    let min_samples = window.div_ceil(2);
    let mut queues = vec![VecDeque::<(usize, f64)>::new(); symbols];
    let mut counts = vec![0; symbols];
    let mut rows = out.chunks_exact_mut(symbols);
    for t in history..first + rows.len() {
        let row = &input[t * symbols..(t + 1) * symbols];
        let expired = (t - history >= window).then(|| t - window);
        let old_row = expired.map(|old| &input[old * symbols..(old + 1) * symbols]);
        let mut output = (t >= first).then(|| rows.next().unwrap());
        for (s, (&v, (queue, count))) in row
            .iter()
            .zip(queues.iter_mut().zip(&mut counts))
            .enumerate()
        {
            if let Some(old) = old_row {
                *count -= usize::from(old[s].is_finite());
                if queue.front().is_some_and(|&(k, _)| Some(k) == expired) {
                    queue.pop_front();
                }
            }
            if v.is_finite() {
                *count += 1;
                // Reuse the operator's tie behavior, including the sign of a zero.
                while queue
                    .back()
                    .is_some_and(|&(_, old)| (return_offset && old == v) || extreme(old, v).to_bits() == v.to_bits())
                {
                    queue.pop_back();
                }
                queue.push_back((t, v));
            }
            if t + 1 >= window && *count >= min_samples {
                if let Some(row) = &mut output {
                    let &(index, value) = queue.front().unwrap();
                    row[s] = if return_offset { (t - index) as f64 } else { value };
                }
            }
        }
    }
}

fn cross_section(op: CsOp, panel: &MarketPanel, x: &NumericValue<'_>) -> Vec<f64> {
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
            valid.extend(
                panel.member[start..start + n]
                    .iter()
                    .enumerate()
                    .filter_map(|(s, &member)| {
                        let v = x.at(start + s);
                        (member && v.is_finite()).then_some((s, v))
                    }),
            );
            apply_cs_op(op, valid, row);
        });
    out
}

fn group_section(
    op: CsOp,
    panel: &MarketPanel,
    x: &NumericValue<'_>,
    group: &CategoricalColumn,
) -> Vec<f64> {
    let n = panel.n_symbols();
    let mut out = vec![f64::NAN; panel.n_dates() * n];
    if n == 0 || group.dict.is_empty() {
        return out;
    }
    out.par_chunks_mut(n).enumerate().for_each_init(
        || vec![Vec::new(); group.dict.len()],
        |buckets, (t, row)| {
            for bucket in buckets.iter_mut() {
                bucket.clear();
            }
            let start = t * n;
            for s in 0..n {
                let i = start + s;
                let v = x.at(i);
                let code = group.codes[i];
                if panel.member[i] && v.is_finite() && code != MISSING_CATEGORY {
                    buckets[code as usize].push((s, v));
                }
            }
            for bucket in buckets {
                apply_cs_op(op, bucket, row);
            }
        },
    );
    out
}

fn apply_cs_op(op: CsOp, valid: &mut [(usize, f64)], row: &mut [f64]) {
    if valid.is_empty() || (valid.len() < 2 && !matches!(op, CsOp::Scale(_))) {
        return;
    }
    match op {
        CsOp::Scale(amount) => {
            let max = valid.iter().map(|(_, v)| v.abs()).fold(0.0, f64::max);
            if max > 0.0 {
                let norm: f64 = valid.iter().map(|(_, v)| v.abs() / max).sum();
                for &(idx, v) in valid.iter() {
                    row[idx] = ((v / max) / norm) * amount;
                }
            }
        }
        CsOp::Rank => {
            valid.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            let m = valid.len() as f64;
            for (rank, &(idx, _)) in valid.iter().enumerate() {
                row[idx] = (rank as f64 + 0.5) / m;
            }
        }
        CsOp::Demean => {
            let mean = valid.iter().map(|(_, v)| *v).sum::<f64>() / valid.len() as f64;
            for &(idx, v) in valid.iter() {
                row[idx] = v - mean;
            }
        }
        CsOp::Zscore => {
            if valid.len() >= 4 {
                let mut vals: Vec<f64> = valid.iter().map(|(_, v)| *v).collect();
                vals.sort_unstable_by(f64::total_cmp);
                let med = median_sorted(&vals);
                let mut devs: Vec<f64> = vals.iter().map(|v| (v - med).abs()).collect();
                devs.sort_unstable_by(f64::total_cmp);
                let sigma_mad = 1.4826 * median_sorted(&devs);
                if sigma_mad > 1e-12 {
                    let lo = med - 3.0 * sigma_mad;
                    let hi = med + 3.0 * sigma_mad;
                    for (_, v) in valid.iter_mut() {
                        *v = v.clamp(lo, hi);
                    }
                }
            }
            let m = valid.len() as f64;
            let mean = valid.iter().map(|(_, v)| *v).sum::<f64>() / m;
            let var = valid
                .iter()
                .map(|(_, v)| {
                    let d = v - mean;
                    d * d
                })
                .sum::<f64>()
                / (m - 1.0);
            let std = var.sqrt();
            if std > 1e-12 {
                for &(idx, v) in valid.iter() {
                    row[idx] = ((v - mean) / std).clamp(-3.0, 3.0);
                }
            }
        }
    }
}

fn median_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n == 0 {
        f64::NAN
    } else if n % 2 == 1 {
        sorted[n / 2]
    } else {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    }
}

fn check_arity(func: &str, args: &[Expr], expected: usize) -> Result<(), DslError> {
    if args.len() != expected {
        return Err(DslError::InvalidArgs {
            func: func.into(),
            msg: format!("expected {} argument(s), got {}", expected, args.len()),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_count_tracks_source_expressions_before_expansion() {
        for (expression, expected) in [
            ("close", 0),
            ("ts_mean(close, 20)", 1),
            ("let w = 20; ts_mean(close, w) + ts_std(close, w)", 1),
            ("ts_mean(close, '60d') + close[5] * 0.5", 3),
            ("ref('US:SPY', ts_mean(close, 10))", 1),
            ("tf('1w', let w = 2; ts_mean(close, w) + ts_std(close, w))", 1),
            ("intraday('5m', close[0] * 2, 'mean')", 2),
            ("let unused = ts_mean(close, '60d'); close['1w']", 2),
        ] {
            let analysis = analyze(expression).unwrap_or_else(|err| panic!("{expression}: {err}"));
            assert_eq!(analysis.literal_count, expected, "{expression}");
        }
    }

    #[test]
    fn literal_count_accepts_inline_state_and_excludes_strings_and_booleans() {
        let expression = r#"let threshold = 0.5;
            (portfolio.ret("20d") > threshold and pos.return > threshold)
                or (atr(10) > ref("US:SPY", close) and not FALSE)"#;
        assert_eq!(literal_count(expression).unwrap(), 3);
    }

    #[test]
    fn state_atr_logic_and_reference_literals_preserve_source_counts() {
        for (expression, expected) in [
            ("atr(20) + atr(20d) + atr('20d')", 3),
            ("portfolio.ret(2) or portfolio.vol(2w) or portfolio.ret('5d')", 3),
            ("let w = 20; let rule = atr(w) > .5; (rule and pos.side >= 1) or (rule and portfolio.vol(w) > 0)", 4),
            ("tf('1w', let a = atr('2w'); a[1] > 0) or intraday('5m', atr(10) > 0, 'last')", 5),
            ("ref('Tech', close) > close and not FALSE or TRUE and portfolio.nav > pos.avg_price", 0),
            ("let inactive = portfolio.ret('20d'); not false and true", 1),
        ] {
            let analysis = analyze(expression).unwrap_or_else(|error| panic!("{expression}: {error}"));
            assert_eq!(analysis.literal_count, expected, "{expression}");
        }
        let pure = analyze("true and not false").unwrap();
        assert!(pure.fields.is_empty());
        assert!(analyze("atr(true)").is_err());
        assert!(analyze("portfolio.vol(false)").is_err());
    }

    #[test]
    fn intraday_dependencies_expand_bindings_and_deduplicate() {
        let analysis = analyze(
            "let a = custom + ref('US:SPY', ret); +             open + ref('US:QQQ', volume) + intraday('5m', a, 'mean') +             + intraday('5m', let b = custom; b + ref('US:SPY', ret), 'mean')",
        ).unwrap();
        assert_eq!(analysis.fields, ["open", "volume"]);
        assert_eq!(analysis.requires, ["open", "volume"]);
        assert_eq!(analysis.extra_symbols, ["US:QQQ"]);
        assert!(!analysis.cross_sectional);
        let [reference] = analysis.intraday_refs.as_slice() else { panic!("{analysis:?}") };
        assert_eq!(reference.fine, "5m");
        assert_eq!(reference.fields, ["custom", "ret"]);
        assert_eq!(reference.requires, ["close", "custom"]);
        assert_eq!(reference.extra_symbols, ["US:SPY"]);
        assert_eq!(reference.warmup_bars, 1);

        let panel = tf_panel(Timeframe::H4, &[1, 2, 3], &["US:A"], &[2.0, 4.0, 8.0]);
        let expression = "let a = close; intraday('5m', a, 'mean') + intraday('5m', close, 'mean')";
        let reference = analyze(expression).unwrap().intraday_refs.remove(0);
        assert_eq!(eval_intraday_expr(&panel, &reference).unwrap(), [2.0, 4.0, 8.0]);
        let mut context = EvalContext::default();
        context.intraday_results.insert(reference.key.clone(), &[1.0]);
        assert!(eval_with_context(&panel, expression, &context).unwrap_err().to_string().contains("T × N"));
        context.intraday_results.insert(reference.key, &[1.0, 2.0, 3.0]);
        assert_eq!(eval_with_context(&panel, expression, &context).unwrap(), [2.0, 4.0, 6.0]);
    }

    #[test]
    fn intraday_validates_fine_reducer_arity_and_expanded_child() {
        for (reducer, expected) in [
            ("mean", IntradayReducer::Mean), ("sum", IntradayReducer::Sum),
            ("std", IntradayReducer::Std), ("last", IntradayReducer::Last), ("first", IntradayReducer::First),
        ] {
            let analysis = analyze(&format!("intraday('5m', close, '{reducer}')")).unwrap();
            assert_eq!(analysis.intraday_refs[0].reducer, expected);
        }
        for expression in [
            "intraday('2m', close, 'mean')",
            "intraday('4h', close, 'mean')",
            "intraday(close, close, 'mean')",
            "intraday('5m', close, close)",
            "intraday('5m', close, 'median')",
            "intraday('5m', close)",
            "intraday('5m', close, 'mean', 2)",
            "intraday('5m', abs(), 'mean')",
            "intraday('5m', cs_rank(close), 'mean')",
            "let a = group_demean(close, sector); intraday('5m', a, 'mean')",
            "intraday('5m', tf('1d', close), 'mean')",
            "let a = tf('1d', close); intraday('5m', a, 'mean')",
            "intraday('5m', intraday('1m', close, 'mean'), 'mean')",
            "tf('1d', intraday('5m', close, 'mean'))",
            "let a = intraday('5m', close, 'mean'); tf('1d', a)",
            "let a = intraday('5m', close, 'mean'); tf('1d', let b = a; close)",
        ] {
            assert!(matches!(parse(expression), Err(DslError::InvalidArgs { func, .. }) if func == "intraday" || func == "abs"), "{expression}");
        }
        for expression in [
            "intraday('5m', ts_mean(close, '5d'), 'mean')",
            "intraday('5m', close['5d'], 'mean')",
            "let a = ts_sum(close, '5d'); intraday('5m', a, 'mean')",
        ] {
            assert!(parse(expression).unwrap_err().to_string().contains(INTRADAY_INTEGER_WINDOW));
        }
    }

    #[test]
    fn intraday_warmup_includes_each_finite_window_and_derived_field() {
        for (child, expected) in [
            ("ret", 1), ("adv20", 20), ("close[2]", 2), ("ts_mean(close, 5)", 5),
            ("ts_mean(ts_delay(close, 3), 5)", 8),
            ("ts_corr(ts_max(ret, 4), ref('US:B', adv20), 10)", 30),
        ] {
            let analysis = analyze(&format!("intraday('1h', {child}, 'mean')")).unwrap();
            assert_eq!(analysis.intraday_refs[0].warmup_bars, expected, "{child}");
        }
    }

    #[test]
    fn intraday_sample_std_ignores_nonfinite_values() {
        let std = IntradayReducer::Std;
        assert!(std.reduce([]).is_nan());
        assert!(std.reduce([f64::NAN, 7.0, f64::INFINITY]).is_nan());
        assert_eq!(std.reduce([1e15 + 1.0, 1e15 + 2.0, f64::NEG_INFINITY, 1e15 + 3.0]), 1.0);
        assert_eq!(std.reduce([1.0, 3.0]), 2.0_f64.sqrt());
    }

    fn tf_panel(
        timeframe: Timeframe,
        ends: &[i64],
        symbols: &[&str],
        close: &[f64],
    ) -> MarketPanel {
        let mut panel = MarketPanel::from_prices(
            (0..ends.len()).map(|t| format!("day-{t}")).collect(),
            symbols.iter().map(|s| s.to_string()).collect(),
            close.to_vec(),
            close.to_vec(),
            vec![0.0; close.len()],
            vec![true; close.len()],
        );
        panel.timeframe = timeframe;
        panel.bar_ends = ends.to_vec();
        panel
    }

    #[test]
    fn tf_validates_literal_arity_and_strictly_coarser_targets() {
        use Timeframe::{D1, H4, W1};

        let h = tf_panel(H4, &[4], &["US:A"], &[1.0]);
        let d = tf_panel(D1, &[4], &["US:A"], &[2.0]);
        let w = tf_panel(W1, &[4], &["US:A"], &[3.0]);
        let ctx = EvalContext {
            coarse_panels: BTreeMap::from([(H4, &h), (D1, &d), (W1, &w)]),
            ..Default::default()
        };
        for (panel, target, expected) in [(&h, D1, 2.0), (&h, W1, 3.0), (&d, W1, 3.0)] {
            let expression = format!("tf('{target}', close)");
            assert_eq!(
                eval_with_context(panel, &expression, &ctx).unwrap(),
                [expected]
            );
        }
        for (panel, target) in [(&h, H4), (&d, D1), (&d, H4), (&w, W1), (&w, D1), (&w, H4)] {
            let expression = format!("tf('{target}', close)");
            assert!(matches!(eval_with_context(panel, &expression, &ctx),
                Err(DslError::InvalidArgs { func, msg }) if func == "tf" && msg.contains("strictly coarser")));
        }
        for expression in [
            "tf('1d', tf('4h', close))",
            "tf('1w', tf('1w', close))",
            "tf('2h', close)",
            "tf(close, close)",
            "tf('1d')",
            "tf('1d', close, open)",
        ] {
            assert!(
                matches!(analyze(expression), Err(DslError::InvalidArgs { func, .. }) if func == "tf"),
                "{expression}"
            );
        }
    }

    #[test]
    fn tf_analysis_separates_panel_dependencies_and_merges_same_targets() {
        use Timeframe::{D1, W1};

        let analysis = analyze(
            "open + ref('US:QQQ', low) + tf('1d', tf('1w', high)) + \
             tf('1w', cs_rank(ref('US:SPY', adv20) + ret)) + tf('1w', ref('US:SPY', high)) + \
             ref('US:DIA', tf('1d', close))",
        )
        .unwrap();
        assert_eq!(analysis.fields, ["low", "open"]);
        assert_eq!(analysis.requires, ["low", "open"]);
        assert_eq!(analysis.extra_symbols, ["US:DIA", "US:QQQ"]);
        assert!(analysis.cross_sectional);
        assert_eq!(
            analysis.coarse_refs,
            [
                CoarseRef {
                    timeframe: D1,
                    fields: vec!["close".into()],
                    requires: vec!["close".into()],
                    extra_symbols: vec!["US:DIA".into()],
                },
                CoarseRef {
                    timeframe: W1,
                    fields: vec!["adv20".into(), "high".into(), "ret".into()],
                    requires: vec!["close".into(), "high".into(), "volume".into()],
                    extra_symbols: vec!["US:SPY".into()],
                },
            ]
        );
        let nested = analyze("tf('1d', tf('1w', close))").unwrap();
        assert!(nested.requires.is_empty());
        assert!(nested.coarse_refs[0].requires.is_empty());
        assert_eq!(nested.coarse_refs[1].requires, ["close"]);
    }

    #[test]
    fn tf_aligns_last_completed_bar_and_matches_symbols() {
        use Timeframe::{D1, W1};

        let mut daily = tf_panel(
            D1,
            &[9, 10, 19, 20, 25],
            &["US:A", "US:B", "US:C"],
            &[0.0; 15],
        );
        let mut weekly = tf_panel(W1, &[10, 20], &["US:B", "US:A"], &[2.0, 1.0, 4.0, 3.0]);
        let expression = "tf('1w', close)";
        assert!(
            matches!(eval(&daily, expression), Err(DslError::InvalidArgs { func, msg })
            if func == "tf" && msg.contains("did not provide a 1w panel"))
        );
        let ctx = EvalContext {
            coarse_panels: BTreeMap::from([(W1, &weekly)]),
            ..Default::default()
        };
        let nan = f64::NAN;
        assert_cells(
            &eval_with_context(&daily, expression, &ctx).unwrap(),
            &[
                nan, nan, nan, 1.0, 2.0, nan, 1.0, 2.0, nan, 3.0, 4.0, nan, 3.0, 4.0, nan,
            ],
            expression,
        );

        let empty = tf_panel(W1, &[], &["US:A"], &[]);
        let empty_ctx = EvalContext {
            coarse_panels: BTreeMap::from([(W1, &empty)]),
            ..Default::default()
        };
        assert_cells(
            &eval_with_context(&daily, expression, &empty_ctx).unwrap(),
            &[nan; 15],
            "empty coarse panel",
        );

        daily.bar_ends.pop();
        assert!(matches!(eval_with_context(&daily, expression, &ctx),
            Err(DslError::InvalidArgs { msg, .. }) if msg.contains("1d panel bar_ends")));
        daily.bar_ends.push(25);
        weekly.bar_ends.pop();
        let ctx = EvalContext {
            coarse_panels: BTreeMap::from([(W1, &weekly)]),
            ..Default::default()
        };
        assert!(matches!(eval_with_context(&daily, expression, &ctx),
            Err(DslError::InvalidArgs { msg, .. }) if msg.contains("1w panel bar_ends")));
    }

    #[test]
    fn tf_evaluates_nested_bodies_bindings_and_durations_on_their_own_panels() {
        use Timeframe::{D1, H4, W1};

        let h = tf_panel(
            H4,
            &[9, 10, 11, 20, 30],
            &["US:A"],
            &[100.0, 200.0, 300.0, 400.0, 500.0],
        );
        let d = tf_panel(D1, &[9, 11, 20, 30], &["US:A"], &[12.0, 14.0, 16.0, 18.0]);
        let w = tf_panel(W1, &[10, 30], &["US:A"], &[4.0, 8.0]);
        let ctx = EvalContext {
            coarse_panels: BTreeMap::from([(D1, &d), (W1, &w)]),
            ..Default::default()
        };
        let nan = f64::NAN;
        for (expression, expected) in [
            ("tf('1d', tf('1w', close))", [nan, nan, 4.0, 4.0, 8.0]),
            (
                "let x = close + 1; x + tf('1d', let y = x + 1; y) + tf('1w', x)",
                [nan, 220.0, 322.0, 424.0, 530.0],
            ),
            (
                "tf('1d', close['1d'] + ts_mean(close, '2d'))",
                [nan, nan, 25.0, 29.0, 33.0],
            ),
            ("tf('1w', close['1w'])", [nan, nan, nan, nan, 4.0]),
        ] {
            assert_cells(
                &eval_with_context(&h, expression, &ctx).unwrap(),
                &expected,
                expression,
            );
        }
    }

    #[test]
    fn tf_cross_section_and_group_operators_use_coarse_membership() {
        let symbols = ["US:A", "US:B", "US:C"];
        let mut daily = tf_panel(Timeframe::D1, &[10], &symbols, &[9.0, 8.0, 7.0]);
        daily.member = vec![false, true, true];
        let mut weekly = tf_panel(Timeframe::W1, &[10], &symbols, &[2.0, 6.0, 100.0]);
        weekly.member = vec![true, true, false];
        weekly.categorical.insert(
            "group_id".into(),
            CategoricalColumn {
                dict: vec!["same".into()],
                codes: vec![0, 0, 0],
            },
        );
        let ctx = EvalContext {
            coarse_panels: BTreeMap::from([(Timeframe::W1, &weekly)]),
            ..Default::default()
        };
        for (expression, expected) in [
            ("tf('1w', cs_rank(close))", [0.25, 0.75, f64::NAN]),
            (
                "tf('1w', group_demean(close, group_id))",
                [-2.0, 2.0, f64::NAN],
            ),
        ] {
            assert!(analyze(expression).unwrap().cross_sectional);
            assert_cells(
                &eval_with_context(&daily, expression, &ctx).unwrap(),
                &expected,
                expression,
            );
        }
        let expression = "let g = +group_id; tf('1w', group_demean(close, g))";
        assert!(matches!(eval_with_context(&daily, expression, &ctx),
            Err(DslError::InvalidArgs { func, msg }) if func == "unary '+'" && msg.contains("categorical")));
    }

    #[test]
    fn rejects_negative_lookahead() {
        assert!(matches!(
            parse("ts_delay(close, -1)"),
            Err(DslError::LookaheadForbidden(_))
        ));
        assert!(matches!(
            parse("ts_mean(close, 0)"),
            Err(DslError::LookaheadForbidden(_))
        ));
    }

    #[test]
    fn state_variables_are_recognized_only_in_code() {
        for (expr, flags) in [
            ("pos.return > 0", (true, false, true)),
            ("portfolio.nav > 0", (false, true, true)),
        ] {
            let analysis = analyze(expr).unwrap();
            assert_eq!((analysis.uses_pos, analysis.uses_portfolio, analysis.uses_state), flags);
        }
        assert!(matches!(analyze("let x = POS . qty; x"), Err(DslError::UnknownSymbol(_))));
        let analysis = analyze(r#"ref("pos.x", close) + ref('portfolio.nav', close) + 1.5"#).unwrap();
        assert_eq!(analysis.extra_symbols, ["portfolio.nav", "pos.x"]);
        assert!(!analysis.uses_state);
        assert!(!analyze("let pos = 1.5; pos > .5").unwrap().uses_state);
    }

    #[test]
    fn analyze_derives_requires_and_scope() {
        let a = analyze("cs_zscore(ts_ret(close, 20) / (ts_std(ret, 20) + 1e-6))").unwrap();
        assert_eq!(a.fields, vec!["close".to_string(), "ret".to_string()]);
        assert_eq!(a.requires, vec!["close".to_string()]);
        assert!(a.cross_sectional);
        let b = analyze("(close - ts_min(low, 80)) / (ts_max(high, 80) - ts_min(low, 80) + 0.0001) * adv20").unwrap();
        assert_eq!(b.requires, vec!["close", "high", "low", "volume"]);
        assert!(!b.cross_sectional);
        // Names beyond bar fields are source fields: required as-is, checked against the source later.
        let c = analyze("cs_rank(net_inc / equity)").unwrap();
        assert_eq!(c.requires, vec!["equity", "net_inc"]);
        assert!(c.cross_sectional);
    }

    #[test]
    fn parses_complex_expression() {
        let ast = parse("cs_zscore(ts_ret(close, 20) / (ts_std(ret, 20) + 1e-6))");
        assert!(ast.is_ok());
    }

    fn reference_panel(n: usize, close: Vec<f64>, member: Vec<bool>) -> MarketPanel {
        MarketPanel::from_prices(
            (0..close.len() / n)
                .map(|t| format!("day-{t:04}"))
                .collect(),
            (0..n).map(|s| format!("US:S{s}")).collect(),
            close.clone(),
            close.clone(),
            vec![0.0; close.len()],
            member,
        )
    }

    fn assert_cells(actual: &[f64], expected: &[f64], context: &str) {
        assert_eq!(actual.len(), expected.len(), "{context}");
        for (i, (&a, &e)) in actual.iter().zip(expected).enumerate() {
            assert!(
                a == e || (a.is_nan() && e.is_nan()) || ((a - e).abs() <= 2e-12 * e.abs().max(1.0)),
                "{context} cell {i}: actual {a}, expected {e}",
            );
            if e == 0.0 {
                assert_eq!(a.to_bits(), e.to_bits(), "{context} zero at cell {i}");
            }
        }
    }

    fn reference_rolling(panel: &MarketPanel, operator: &str, w: usize) -> Vec<f64> {
        let n = panel.n_symbols();
        let mut out = vec![f64::NAN; panel.close.len()];
        for s in 0..n {
            let mut ema = f64::NAN;
            for t in 0..panel.n_dates() {
                let i = t * n + s;
                if operator == "ts_ema" {
                    let v = panel.close[i];
                    if v.is_finite() {
                        let alpha = 2.0 / (w as f64 + 1.0);
                        ema = if ema.is_finite() {
                            alpha * v + (1.0 - alpha) * ema
                        } else {
                            v
                        };
                        out[i] = ema;
                    }
                    continue;
                }
                if t + 1 < w {
                    continue;
                }
                let vals: Vec<_> = (t + 1 - w..=t)
                    .map(|k| panel.close[k * n + s])
                    .filter(|v| v.is_finite())
                    .collect();
                let c = vals.len();
                if c < w.div_ceil(2) {
                    continue;
                }
                out[i] = match operator {
                    "ts_sum" => vals.iter().fold(0.0, |sum, v| sum + v),
                    "ts_mean" => vals.iter().fold(0.0, |sum, v| sum + v) / c as f64,
                    "ts_min" => vals.into_iter().fold(f64::INFINITY, f64::min),
                    "ts_max" => vals.into_iter().fold(f64::NEG_INFINITY, f64::max),
                    "ts_std" if c >= 2 => {
                        let base = vals[0];
                        let mean = vals.iter().map(|v| v - base).sum::<f64>() / c as f64;
                        let squares = vals
                            .iter()
                            .map(|v| ((v - base) - mean).powi(2))
                            .sum::<f64>();
                        (squares / (c - 1) as f64).sqrt()
                    }
                    _ => f64::NAN,
                };
            }
        }
        out
    }

    #[test]
    fn new_operators_match_independent_references() {
        let values = vec![-4.0, 1.0, 3.0, 2.0, 3.0, f64::NAN, 1.0, 3.0,
            2.0, 0.0, 2.0, 4.0, 1.0, 4.0, 5.0, 1.0, 2.0, 3.0];
        let p = reference_panel(2, values.clone(), vec![true; values.len()]);
        for (name, reference) in [
            ("sqrt", f64::sqrt as fn(f64) -> f64),
            ("exp", |x: f64| { let v = x.exp(); if v.is_finite() { v } else { f64::NAN } }),
            ("tanh", f64::tanh),
        ] {
            let expected: Vec<_> = values.iter().copied().map(reference).collect();
            assert_cells(&eval(&p, &format!("{name}(close)")).unwrap(), &expected, name);
        }
        let expected: Vec<_> = values.iter().map(|x| x * x).collect();
        assert_cells(&eval(&p, "pow(close, 2)").unwrap(), &expected, "pow");
        for name in ["ts_decay_linear", "ts_argmax", "ts_argmin"] {
            for w in [1_usize, 2, 3, 5, 10] {
                let mut expected = vec![f64::NAN; values.len()];
                for t in w - 1..p.n_dates() {
                    for symbol in 0..2 {
                        let window: Vec<_> = (0..w).map(|age| values[(t-age)*2+symbol]).collect();
                        expected[t*2+symbol] = if name == "ts_decay_linear" {
                            if window.iter().any(|v| v.is_nan()) { f64::NAN } else {
                                window.iter().enumerate().map(|(age, v)| v * (w-age) as f64).sum::<f64>() / ((w as f64) * (w as f64+1.0) / 2.0)
                            }
                        } else {
                            let valid: Vec<_> = window.iter().enumerate().filter(|(_,v)| v.is_finite()).collect();
                            if valid.len() < w.div_ceil(2) { f64::NAN } else {
                                let mut best = valid[0];
                                for &candidate in &valid[1..] {
                                    if (name == "ts_argmax" && candidate.1 > best.1) || (name == "ts_argmin" && candidate.1 < best.1) { best = candidate; }
                                }
                                best.0 as f64
                            }
                        };
                    }
                }
                let expr = format!("{name}(close, {w})");
                assert_cells(&eval(&p, &expr).unwrap(), &expected, &expr);
                let duration = format!("{name}(close, '{w}d')");
                assert_cells(&eval(&p, &duration).unwrap(), &expected, &duration);
            }
            for formula in [format!("{name}(close, -1)"), format!("{name}(ts_delay(close, -1), 2)")] {
                assert!(matches!(parse(&formula), Err(DslError::LookaheadForbidden(_))), "{formula}");
            }
        }
    }

    #[test]
    fn new_rolling_supports_timeframe_windows() {
        let daily = tf_panel(Timeframe::D1, &[1, 2, 3, 4, 5, 6], &["US:A"], &[1.0, 3.0, 2.0, 3.0, 1.0, 4.0]);
        let weekly = tf_panel(Timeframe::W1, &[1, 2, 3, 4, 5, 6], &["US:A"], &[1.0, 3.0, 2.0, 3.0, 1.0, 4.0]);
        let ctx = EvalContext { coarse_panels: BTreeMap::from([(Timeframe::W1, &weekly)]), ..Default::default() };
        for name in ["ts_decay_linear", "ts_argmax", "ts_argmin"] {
            assert_cells(&eval(&daily, &format!("{name}(close, '1w')")).unwrap(),
                &eval(&daily, &format!("{name}(close, 5)")).unwrap(), name);
            assert_cells(&eval_with_context(&daily, &format!("tf('1w', {name}(close, '2w'))"), &ctx).unwrap(),
                &eval_with_context(&daily, &format!("tf('1w', {name}(close, 2))"), &ctx).unwrap(), name);
        }
    }

    #[test]
    fn new_math_domain_boundaries() {
        let p = reference_panel(1, vec![1.0], vec![true]);
        for formula in ["sqrt(-1)", "exp(1000)", "pow(-2, 0.5)", "pow(0, -1)", "pow(1e200, 2)", "pow(-1e200, 3)", "pow(sqrt(-1), 0)", "pow(1, sqrt(-1))", "pow(sqrt(-1), sqrt(-1))"] {
            assert!(eval(&p, formula).unwrap()[0].is_nan(), "{formula}");
        }
        for (formula, expected) in [("sqrt(0)", 0.0), ("pow(-2, 3)", -8.0), ("pow(0, 0)", 1.0), ("exp(0)", 1.0)] {
            assert_eq!(eval(&p, formula).unwrap()[0], expected, "{formula}");
        }
    }

    #[test]
    fn sliding_operators_match_window_reference() {
        let n = 6;
        let values: Vec<_> = (0..37)
            .flat_map(|t| {
                [
                    match t % 6 {
                        0 => f64::NAN,
                        1 => f64::INFINITY,
                        2 => t as f64,
                        _ => f64::NEG_INFINITY,
                    },
                    (t * 17 % 23) as f64 - 7.0,
                    1e8 + (t * 11 % 5) as f64 / 1000.0,
                    if t % 2 == 0 { -0.0 } else { 0.0 },
                    if t < 5 { t as f64 } else { 3.25 },
                    if t == 7 { 1e20 } else { 1.0 },
                ]
            })
            .collect();
        let p = reference_panel(n, values, vec![true; n * 37]);
        for operator in ["ts_sum", "ts_mean", "ts_std", "ts_min", "ts_max", "ts_ema"] {
            for w in [1, 2, 4, 5, 13, 37, 38] {
                let expr = format!("{operator}(close, {w})");
                assert_cells(
                    &eval(&p, &expr).unwrap(),
                    &reference_rolling(&p, operator, w),
                    &expr,
                );
            }
        }
    }

    #[test]
    fn sliding_sum_recovers_when_finite_overflow_leaves_the_window() {
        let p = reference_panel(1, vec![f64::MAX, f64::MAX, 1.0, 2.0, 3.0], vec![true; 5]);
        assert_cells(&eval(&p, "ts_sum(close, 2)").unwrap(),
            &[f64::NAN, f64::INFINITY, f64::MAX, 3.0, 5.0], "overflowing sum");
        assert_cells(&eval(&p, "ts_mean(close, 2)").unwrap(),
            &[f64::NAN, f64::INFINITY, f64::MAX / 2.0, 1.5, 2.5], "overflowing mean");
    }

    #[test]
    fn cross_sections_match_row_reference() {
        let n = 8;
        let values = vec![
            3.0,
            1.0,
            1.0,
            -1.0,
            3.0,
            499.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            20.0,
            100.0,
            3.0,
            -0.0,
            0.0,
            2.0,
            5000.0,
            1.0,
            f64::NAN,
            2.0,
            3.0,
            4.0,
            5.0,
            f64::NEG_INFINITY,
            8.0,
            2.5,
            2.5,
            2.5,
            2.5,
            2.5,
            2.5,
            2.5,
            2.5,
        ];
        let membership = vec![
            true, true, true, true, true, true, true, true, true, true, false, true, true, true,
            false, false, false, true, false, false, false, false, true, true, true, true, true,
            true, true, true, true, true,
        ];
        let p = reference_panel(n, values, membership);
        for operator in ["cs_rank", "cs_demean", "cs_zscore"] {
            let mut expected = vec![f64::NAN; p.close.len()];
            for t in 0..p.n_dates() {
                let eligible: Vec<_> = (t * n..(t + 1) * n)
                    .filter(|&i| p.member[i] && p.close[i].is_finite())
                    .collect();
                let count = eligible.len();
                if count < 2 {
                    continue;
                }
                if operator == "cs_rank" {
                    for &i in &eligible {
                        let rank = eligible
                            .iter()
                            .filter(|&&j| p.close[j].total_cmp(&p.close[i]).then(j.cmp(&i)).is_lt())
                            .count();
                        expected[i] = (rank as f64 + 0.5) / count as f64;
                    }
                    continue;
                }
                let mut vals: Vec<_> = eligible.iter().map(|&i| p.close[i]).collect();
                if operator == "cs_zscore" && count >= 4 {
                    let median = |mut v: Vec<f64>| {
                        v.sort_by(f64::total_cmp);
                        (v[(v.len() - 1) / 2] + v[v.len() / 2]) / 2.0
                    };
                    let center = median(vals.clone());
                    let sigma = 1.4826 * median(vals.iter().map(|v| (v - center).abs()).collect());
                    if sigma > 1e-12 {
                        for v in &mut vals {
                            *v = v.clamp(center - 3.0 * sigma, center + 3.0 * sigma);
                        }
                    }
                }
                let avg = vals.iter().sum::<f64>() / count as f64;
                let sd = (vals.iter().map(|v| (v - avg).powi(2)).sum::<f64>() / (count - 1) as f64)
                    .sqrt();
                for (i, v) in eligible.into_iter().zip(vals) {
                    expected[i] = if operator == "cs_demean" {
                        v - avg
                    } else if sd > 1e-12 {
                        ((v - avg) / sd).clamp(-3.0, 3.0)
                    } else {
                        f64::NAN
                    };
                }
            }
            let expr = format!("{operator}(close)");
            assert_cells(&eval(&p, &expr).unwrap(), &expected, &expr);
        }
    }

    #[test]
    fn scalars_broadcast_and_cse_reuses_the_same_allocation() {
        let p = reference_panel(
            2,
            vec![2.0, -0.0, f64::INFINITY, f64::NAN, 3.0, -4.0],
            vec![true; 6],
        );
        let ast = parse("ts_mean(CLOSE, 2.0) + (ts_mean(+close, 2))").unwrap();
        let Expr::Binary { lhs, rhs, .. } = &ast else {
            unreachable!()
        };
        let ctx = EvalContext::default();
        let mut evaluator = Evaluator::new(&p, &ctx, &ast);
        let (Value::Numeric(NumericValue::Computed(a)), Value::Numeric(NumericValue::Computed(b))) =
            (evaluator.eval(lhs).unwrap(), evaluator.eval(rhs).unwrap())
        else {
            unreachable!()
        };
        assert!(Arc::ptr_eq(&a, &b));
        let expression = "ts_mean(CLOSE, 2.0) + (ts_mean(+close, 2))";
        let expected: Vec<_> = reference_rolling(&p, "ts_mean", 2)
            .into_iter()
            .map(|v| v + v)
            .collect();
        assert_cells(&eval(&p, expression).unwrap(), &expected, expression);
        let expected = [3.0, 0.0, f64::INFINITY, f64::NAN, 4.5, -6.0];
        assert_cells(
            &eval(&p, "close * (3 / 2) + 0").unwrap(),
            &expected,
            "matrix and scalar",
        );
        let expected = [f64::NAN, f64::NAN, 4.0, 4.0, 4.0, 4.0];
        assert_cells(
            &eval(&p, "ts_sum(2, 2)").unwrap(),
            &expected,
            "scalar into window",
        );
        assert_cells(&eval(&p, "-0").unwrap(), &[-0.0; 6], "scalar signed zero");
        assert_cells(
            &eval(&p, "-0 + 0").unwrap(),
            &[0.0; 6],
            "distinct zero values",
        );
        assert_cells(
            &eval(&p, "where(close > 0, -0, 0)").unwrap(),
            &[-0.0, 0.0, f64::NAN, f64::NAN, -0.0, 0.0],
            "mixed zero broadcast",
        );
        assert!(eval(&p, "close / -0").unwrap().iter().all(|x| x.is_nan()));
    }

    #[test]
    fn cs_zscore_winsorizes_extreme_outlier_before_scaling() {
        // 10 normal symbols (1..=10) plus 1 extreme corrupted outlier (1_000_000).
        // Without MAD pre-winsorization, std explodes to ~301_510 and compresses all 10 normal symbols to ~-0.30.
        let n = 11usize;
        let symbols: Vec<String> = (0..n).map(|i| format!("US:S{:02}", i)).collect();
        let mut close = vec![0.0; n];
        for i in 0..10 {
            close[i] = (i + 1) as f64;
        }
        close[10] = 1_000_000.0;
        let panel = MarketPanel::from_prices(
            vec!["2024-01-02".into()],
            symbols,
            close.clone(),
            close,
            vec![0.0; n],
            vec![true; n],
        );
        let z = eval(&panel, "cs_zscore(close)").unwrap();
        let spread_normal = z[9] - z[0];
        assert!(
            spread_normal > 1.2,
            "normal cross-section was squashed by outlier (z[0]={}, z[9]={}, z[10]={})",
            z[0],
            z[9],
            z[10]
        );
        assert!(z[10] > z[9] && z[10] <= 3.0);
    }
}
