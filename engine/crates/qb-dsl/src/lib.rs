use qb_data::MarketPanel;
use rayon::prelude::*;
use thiserror::Error;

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
    #[error("invalid arguments for '{func}': {msg}")]
    InvalidArgs { func: String, msg: String },
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Number(f64),
    LParen,
    RParen,
    Comma,
    Plus,
    Minus,
    Star,
    Slash,
    Gt,
    Ge,
    Lt,
    Le,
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
            ',' => { out.push(Token::Comma); i += 1; }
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
                    return Err(DslError::Lex { pos: i, msg: "expected '=='".into() });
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
                let val: f64 = s.parse().map_err(|_| DslError::Lex {
                    pos: start,
                    msg: format!("invalid number '{}'", s),
                })?;
                out.push(Token::Number(val));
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
                out.push(Token::Ident(input[start..i].to_lowercase()));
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
    Field(String),
    UnaryNeg(Box<Expr>),
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
}

#[derive(Debug, Clone, Copy)]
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
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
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

    fn parse_expr(&mut self) -> Result<Expr, DslError> {
        self.parse_cmp()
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
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, DslError> {
        if matches!(self.peek(), Token::Minus) {
            self.bump();
            let inner = self.parse_unary()?;
            return Ok(Expr::UnaryNeg(Box::new(inner)));
        }
        if matches!(self.peek(), Token::Plus) {
            self.bump();
            return self.parse_unary();
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, DslError> {
        match self.bump() {
            Token::Number(v) => Ok(Expr::Number(v)),
            Token::Ident(name) => {
                if matches!(self.peek(), Token::LParen) {
                    self.bump();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Token::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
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
                    Ok(Expr::Call { name, args })
                } else {
                    Ok(Expr::Field(name))
                }
            }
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
    let tokens = tokenize(expression)?;
    let mut parser = Parser { tokens, pos: 0 };
    let expr = parser.parse_expr()?;
    if !matches!(parser.peek(), Token::Eof) {
        return Err(DslError::Parse(format!("trailing token {:?}", parser.peek())));
    }
    validate_no_lookahead(&expr)?;
    Ok(expr)
}

fn extract_positive_window(func: &str, arg: &Expr) -> Result<usize, DslError> {
    match arg {
        Expr::Number(v) => {
            if *v <= 0.0 || v.fract() != 0.0 {
                return Err(DslError::LookaheadForbidden(format!(
                    "{} requires positive integer window/lag, got {}",
                    func, v
                )));
            }
            Ok(*v as usize)
        }
        Expr::UnaryNeg(_) => Err(DslError::LookaheadForbidden(format!(
            "{} forbids negative window/lag (lookahead)",
            func
        ))),
        _ => Err(DslError::InvalidArgs {
            func: func.into(),
            msg: "window/lag must be a positive integer literal".into(),
        }),
    }
}

fn validate_no_lookahead(expr: &Expr) -> Result<(), DslError> {
    match expr {
        Expr::Number(_) | Expr::Field(_) => Ok(()),
        Expr::UnaryNeg(inner) => validate_no_lookahead(inner),
        Expr::Binary { lhs, rhs, .. } => {
            validate_no_lookahead(lhs)?;
            validate_no_lookahead(rhs)
        }
        Expr::Call { name, args } => {
            for a in args {
                validate_no_lookahead(a)?;
            }
            match name.as_str() {
                "ts_delay" | "ts_delta" | "ts_ret" | "ts_mean" | "ts_ema" | "ts_std"
                | "ts_sum" | "ts_min" | "ts_max" | "ts_rank" => {
                    if args.len() != 2 {
                        return Err(DslError::InvalidArgs {
                            func: name.clone(),
                            msg: "expected 2 arguments (series, window)".into(),
                        });
                    }
                    extract_positive_window(name, &args[1])?;
                }
                "ts_corr" => {
                    if args.len() != 3 {
                        return Err(DslError::InvalidArgs {
                            func: name.clone(),
                            msg: "expected 3 arguments (x, y, window)".into(),
                        });
                    }
                    extract_positive_window(name, &args[2])?;
                }
                _ => {}
            }
            Ok(())
        }
    }
}

/// What an expression needs from the data, derived from its AST.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// Panel fields the expression reads, sorted (e.g. `["close", "volume"]`).
    pub fields: Vec<String>,
    /// Raw source fields those need (`ret` needs `close`, `adv20` needs `close` and `volume`).
    pub requires: Vec<String>,
    /// True when the expression uses a `cs_*` operator and therefore needs a universe.
    pub cross_sectional: bool,
}

/// Parse an expression and derive `requires` and `scope` without touching any data.
pub fn analyze(expression: &str) -> Result<Analysis, DslError> {
    let ast = parse(expression)?;
    let mut fields = Vec::new();
    let mut cs = false;
    walk(&ast, &mut fields, &mut cs)?;
    fields.sort();
    fields.dedup();
    let mut requires: Vec<String> = fields
        .iter()
        .flat_map(|f| match qb_data::field_requirements(f) {
            Some(raw) => raw.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            // A source field (fundamentals, …): the source must declare it.
            None => vec![f.clone()],
        })
        .collect();
    requires.sort();
    requires.dedup();
    Ok(Analysis { fields, requires, cross_sectional: cs })
}

fn walk(e: &Expr, fields: &mut Vec<String>, cs: &mut bool) -> Result<(), DslError> {
    match e {
        Expr::Number(_) => Ok(()),
        Expr::Field(name) => {
            let ident = name.chars().next().map(|c| c.is_ascii_lowercase()).unwrap_or(false)
                && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if qb_data::field_requirements(name).is_none() && !ident {
                return Err(DslError::UnknownSymbol(format!(
                    "{} (bar fields: open, high, low, close, volume, vwap, dividend, ret, adv20; or a field the source declares)",
                    name
                )));
            }
            fields.push(name.clone());
            Ok(())
        }
        Expr::UnaryNeg(inner) => walk(inner, fields, cs),
        Expr::Binary { lhs, rhs, .. } => {
            walk(lhs, fields, cs)?;
            walk(rhs, fields, cs)
        }
        Expr::Call { name, args } => {
            if name.starts_with("cs_") {
                *cs = true;
            }
            for a in args {
                walk(a, fields, cs)?;
            }
            Ok(())
        }
    }
}

/// Evaluate a DSL expression against a MarketPanel, producing a [T x N] row-major Vec<f64>.
pub fn eval(panel: &MarketPanel, expression: &str) -> Result<Vec<f64>, DslError> {
    let ast = parse(expression)?;
    eval_ast(panel, &ast)
}

fn eval_ast(panel: &MarketPanel, expr: &Expr) -> Result<Vec<f64>, DslError> {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let total = t_len * n_len;

    match expr {
        Expr::Number(v) => Ok(vec![*v; total]),
        Expr::Field(name) => panel
            .field(name)
            .map(|s| s.to_vec())
            .ok_or_else(|| DslError::UnknownSymbol(name.clone())),
        Expr::UnaryNeg(inner) => {
            let mut v = eval_ast(panel, inner)?;
            for x in &mut v {
                *x = -*x;
            }
            Ok(v)
        }
        Expr::Binary { op, lhs, rhs } => {
            let a = eval_ast(panel, lhs)?;
            let b = eval_ast(panel, rhs)?;
            let out: Vec<f64> = a
                .iter()
                .zip(b.iter())
                .map(|(&x, &y)| match op {
                    BinOp::Add => x + y,
                    BinOp::Sub => x - y,
                    BinOp::Mul => x * y,
                    BinOp::Div => if y == 0.0 { f64::NAN } else { x / y },
                    BinOp::Gt => if x.is_finite() && y.is_finite() { if x > y { 1.0 } else { 0.0 } } else { f64::NAN },
                    BinOp::Ge => if x.is_finite() && y.is_finite() { if x >= y { 1.0 } else { 0.0 } } else { f64::NAN },
                    BinOp::Lt => if x.is_finite() && y.is_finite() { if x < y { 1.0 } else { 0.0 } } else { f64::NAN },
                    BinOp::Le => if x.is_finite() && y.is_finite() { if x <= y { 1.0 } else { 0.0 } } else { f64::NAN },
                    BinOp::Eq => if x.is_finite() && y.is_finite() { if (x - y).abs() < 1e-12 { 1.0 } else { 0.0 } } else { f64::NAN },
                    BinOp::Ne => if x.is_finite() && y.is_finite() { if (x - y).abs() >= 1e-12 { 1.0 } else { 0.0 } } else { f64::NAN },
                })
                .collect();
            Ok(out)
        }
        Expr::Call { name, args } => eval_call(panel, name, args),
    }
}

fn eval_call(panel: &MarketPanel, name: &str, args: &[Expr]) -> Result<Vec<f64>, DslError> {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let total = t_len * n_len;

    match name {
        "abs" => {
            check_arity(name, args, 1)?;
            Ok(eval_ast(panel, &args[0])?.into_iter().map(f64::abs).collect())
        }
        "log" => {
            check_arity(name, args, 1)?;
            Ok(eval_ast(panel, &args[0])?
                .into_iter()
                .map(|x| if x > 0.0 { x.ln() } else { f64::NAN })
                .collect())
        }
        "sign" => {
            check_arity(name, args, 1)?;
            Ok(eval_ast(panel, &args[0])?
                .into_iter()
                .map(|x| {
                    if !x.is_finite() {
                        f64::NAN
                    } else if x > 0.0 {
                        1.0
                    } else if x < 0.0 {
                        -1.0
                    } else {
                        0.0
                    }
                })
                .collect())
        }
        "min" => {
            check_arity(name, args, 2)?;
            let a = eval_ast(panel, &args[0])?;
            let b = eval_ast(panel, &args[1])?;
            Ok(a.into_iter().zip(b).map(|(x, y)| x.min(y)).collect())
        }
        "max" => {
            check_arity(name, args, 2)?;
            let a = eval_ast(panel, &args[0])?;
            let b = eval_ast(panel, &args[1])?;
            Ok(a.into_iter().zip(b).map(|(x, y)| x.max(y)).collect())
        }
        "clip" => {
            check_arity(name, args, 3)?;
            let x = eval_ast(panel, &args[0])?;
            let lo = eval_ast(panel, &args[1])?;
            let hi = eval_ast(panel, &args[2])?;
            Ok(x.into_iter()
                .zip(lo)
                .zip(hi)
                .map(|((v, l), h)| if v.is_finite() { v.max(l).min(h) } else { f64::NAN })
                .collect())
        }
        "where" => {
            check_arity(name, args, 3)?;
            let cond = eval_ast(panel, &args[0])?;
            let a = eval_ast(panel, &args[1])?;
            let b = eval_ast(panel, &args[2])?;
            Ok(cond
                .into_iter()
                .zip(a)
                .zip(b)
                .map(|((c, x), y)| if !c.is_finite() { f64::NAN } else if c > 0.0 { x } else { y })
                .collect())
        }
        "ts_delay" => {
            let w = extract_positive_window(name, &args[1])?;
            let x = eval_ast(panel, &args[0])?;
            let mut out = vec![f64::NAN; total];
            for t in w..t_len {
                let dst = t * n_len;
                let src = (t - w) * n_len;
                out[dst..dst + n_len].copy_from_slice(&x[src..src + n_len]);
            }
            Ok(out)
        }
        "ts_delta" => {
            let w = extract_positive_window(name, &args[1])?;
            let x = eval_ast(panel, &args[0])?;
            let mut out = vec![f64::NAN; total];
            for t in w..t_len {
                for s in 0..n_len {
                    out[t * n_len + s] = x[t * n_len + s] - x[(t - w) * n_len + s];
                }
            }
            Ok(out)
        }
        "ts_ret" => {
            let w = extract_positive_window(name, &args[1])?;
            let x = eval_ast(panel, &args[0])?;
            let mut out = vec![f64::NAN; total];
            for t in w..t_len {
                for s in 0..n_len {
                    let prev = x[(t - w) * n_len + s];
                    let cur = x[t * n_len + s];
                    if prev.is_finite() && prev.abs() > 1e-12 && cur.is_finite() {
                        out[t * n_len + s] = cur / prev - 1.0;
                    }
                }
            }
            Ok(out)
        }
        "ts_mean" | "ts_sum" | "ts_std" | "ts_min" | "ts_max" | "ts_rank" | "ts_ema" => {
            let w = extract_positive_window(name, &args[1])?;
            let x = eval_ast(panel, &args[0])?;
            let cols: Vec<Vec<f64>> = (0..n_len)
                .into_par_iter()
                .map(|s| {
                    let mut col = vec![f64::NAN; t_len];
                    if name == "ts_ema" {
                        let alpha = 2.0 / (w as f64 + 1.0);
                        let mut ema = f64::NAN;
                        for t in 0..t_len {
                            let v = x[t * n_len + s];
                            if v.is_finite() {
                                ema = if ema.is_finite() { alpha * v + (1.0 - alpha) * ema } else { v };
                                col[t] = ema;
                            }
                        }
                        return col;
                    }
                    for t in (w - 1)..t_len {
                        let start = t + 1 - w;
                        match name {
                            "ts_mean" | "ts_sum" => {
                                let mut sum = 0.0;
                                let mut cnt = 0usize;
                                for k in start..=t {
                                    let v = x[k * n_len + s];
                                    if v.is_finite() {
                                        sum += v;
                                        cnt += 1;
                                    }
                                }
                                if cnt >= (w + 1) / 2 {
                                    col[t] = if name == "ts_mean" { sum / cnt as f64 } else { sum };
                                }
                            }
                            "ts_std" => {
                                let mut sum = 0.0;
                                let mut cnt = 0usize;
                                for k in start..=t {
                                    let v = x[k * n_len + s];
                                    if v.is_finite() {
                                        sum += v;
                                        cnt += 1;
                                    }
                                }
                                if cnt >= 2 && cnt >= (w + 1) / 2 {
                                    let mean = sum / cnt as f64;
                                    let mut var = 0.0;
                                    for k in start..=t {
                                        let v = x[k * n_len + s];
                                        if v.is_finite() {
                                            let d = v - mean;
                                            var += d * d;
                                        }
                                    }
                                    col[t] = (var / (cnt as f64 - 1.0)).sqrt();
                                }
                            }
                            "ts_min" => {
                                let mut best = f64::INFINITY;
                                let mut cnt = 0usize;
                                for k in start..=t {
                                    let v = x[k * n_len + s];
                                    if v.is_finite() {
                                        best = best.min(v);
                                        cnt += 1;
                                    }
                                }
                                if cnt >= (w + 1) / 2 {
                                    col[t] = best;
                                }
                            }
                            "ts_max" => {
                                let mut best = f64::NEG_INFINITY;
                                let mut cnt = 0usize;
                                for k in start..=t {
                                    let v = x[k * n_len + s];
                                    if v.is_finite() {
                                        best = best.max(v);
                                        cnt += 1;
                                    }
                                }
                                if cnt >= (w + 1) / 2 {
                                    col[t] = best;
                                }
                            }
                            "ts_rank" => {
                                let cur = x[t * n_len + s];
                                if cur.is_finite() {
                                    let mut less = 0usize;
                                    let mut eq = 0usize;
                                    let mut cnt = 0usize;
                                    for k in start..=t {
                                        let v = x[k * n_len + s];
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
                            _ => {}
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
            Ok(out)
        }
        "ts_corr" => {
            let w = extract_positive_window(name, &args[2])?;
            let x = eval_ast(panel, &args[0])?;
            let y = eval_ast(panel, &args[1])?;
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
                            let vx = x[k * n_len + s];
                            let vy = y[k * n_len + s];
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
                                let vx = x[k * n_len + s];
                                let vy = y[k * n_len + s];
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
            Ok(out)
        }
        "cs_rank" | "cs_zscore" | "cs_demean" => {
            check_arity(name, args, 1)?;
            let x = eval_ast(panel, &args[0])?;
            let rows: Vec<Vec<f64>> = (0..t_len)
                .into_par_iter()
                .map(|t| {
                    let slice = &x[t * n_len..(t + 1) * n_len];
                    let mut row = vec![f64::NAN; n_len];
                    // Cross-sections only include instruments that are in the universe on date t.
                    let valid: Vec<(usize, f64)> = slice
                        .iter()
                        .copied()
                        .enumerate()
                        .filter(|(s, v)| v.is_finite() && panel.is_member(t, *s))
                        .collect();
                    if valid.len() < 2 {
                        return row;
                    }
                    match name {
                        "cs_rank" => {
                            let mut sorted = valid.clone();
                            sorted.sort_by(|a, b| a.1.total_cmp(&b.1));
                            let m = sorted.len() as f64;
                            for (rank, (idx, _)) in sorted.into_iter().enumerate() {
                                row[idx] = (rank as f64 + 0.5) / m;
                            }
                        }
                        "cs_demean" => {
                            let mean = valid.iter().map(|(_, v)| *v).sum::<f64>() / valid.len() as f64;
                            for (idx, v) in valid {
                                row[idx] = v - mean;
                            }
                        }
                        "cs_zscore" => {
                            let winsorized: Vec<(usize, f64)> = if valid.len() >= 4 {
                                let mut vals: Vec<f64> = valid.iter().map(|(_, v)| *v).collect();
                                vals.sort_by(|a, b| a.total_cmp(b));
                                let med = median_sorted(&vals);
                                let mut devs: Vec<f64> = vals.iter().map(|v| (v - med).abs()).collect();
                                devs.sort_by(|a, b| a.total_cmp(b));
                                let sigma_mad = 1.4826 * median_sorted(&devs);
                                if sigma_mad > 1e-12 {
                                    let lo = med - 3.0 * sigma_mad;
                                    let hi = med + 3.0 * sigma_mad;
                                    valid.into_iter().map(|(i, v)| (i, v.clamp(lo, hi))).collect()
                                } else {
                                    valid
                                }
                            } else {
                                valid
                            };
                            let m = winsorized.len() as f64;
                            let mean = winsorized.iter().map(|(_, v)| *v).sum::<f64>() / m;
                            let var = winsorized
                                .iter()
                                .map(|(_, v)| {
                                    let d = v - mean;
                                    d * d
                                })
                                .sum::<f64>()
                                / (m - 1.0);
                            let std = var.sqrt();
                            if std > 1e-12 {
                                for (idx, v) in winsorized {
                                    row[idx] = ((v - mean) / std).clamp(-3.0, 3.0);
                                }
                            }
                        }
                        _ => {}
                    }
                    row
                })
                .collect();
            Ok(rows.into_iter().flatten().collect())
        }
        _ => Err(DslError::UnknownSymbol(name.to_string())),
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
