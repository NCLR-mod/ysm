//! A Molang subset, enough for YSM model animations: arithmetic, comparisons, ternary,
//! assignments, and the `math.*` functions the mod's geckolib uses.
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub enum Expr {
    Number(f64),
    Var(String),
    Unary(char, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Assign(String, Expr),
    Return(Expr),
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub struct Program {
    pub statements: std::sync::Arc<[Stmt]>,
}

/// Variables visible while evaluating an expression. Base query values are
/// indexed once per `Vars` instead of being linearly scanned (and re-allocated
/// through `canonical`) on every variable read.
pub struct Vars<'a> {
    pub values: &'a [(&'a str, f64)],
    base: HashMap<&'a str, f64>,
    pub locals: HashMap<String, f64>,
}

impl<'a> Vars<'a> {
    pub fn new(values: &'a [(&'a str, f64)]) -> Self {
        let mut base = HashMap::with_capacity(values.len());
        for &(key, value) in values {
            base.insert(key, value);
        }
        Self {
            values,
            base,
            locals: HashMap::new(),
        }
    }
    pub fn get(&self, name: &str) -> f64 {
        if let Some(v) = self.locals.get(name) {
            return *v;
        }
        if let Some(v) = self.base.get(name) {
            return *v;
        }
        // Callers outside the parser may still pass short aliases or mixed
        // case; keep the fully canonical fallback for them.
        let key = canonical(name);
        self.locals
            .get(&key)
            .copied()
            .or_else(|| self.base.get(key.as_str()).copied())
            .unwrap_or(0.0)
    }
    pub fn set(&mut self, name: &str, value: f64) {
        if let Some(slot) = self.locals.get_mut(name) {
            *slot = value;
            return;
        }
        self.locals.insert(canonical(name), value);
    }
}

/// Canonical Molang variable name: lowercase, with the short aliases
/// `q.`/`v.`/`c.`/`t.` expanded so assignments and reads always agree.
pub(crate) fn canonical(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("query.").or_else(|| lower.strip_prefix("q.")) {
        format!("query.{rest}")
    } else if let Some(rest) = lower.strip_prefix("variable.").or_else(|| lower.strip_prefix("v.")) {
        format!("variable.{rest}")
    } else if let Some(rest) = lower.strip_prefix("ctrl.").or_else(|| lower.strip_prefix("c.")) {
        format!("ctrl.{rest}")
    } else if let Some(rest) = lower.strip_prefix("temp.").or_else(|| lower.strip_prefix("t.")) {
        format!("temp.{rest}")
    } else {
        lower
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Op(String),
    LParen,
    RParen,
    Comma,
    Question,
    Colon,
    Semi,
    End,
}

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && i + 1 < bytes.len() && (bytes[i + 1] as char).is_ascii_digit()) {
            let start = i;
            while i < bytes.len()
                && ((bytes[i] as char).is_ascii_digit() || bytes[i] == b'.')
            {
                i += 1;
            }
            let text = &text[start..i];
            let value: f64 = text.parse().map_err(|_| format!("bad number {text}"))?;
            out.push(Token::Number(value));
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < bytes.len()
                && ((bytes[i] as char).is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || bytes[i] == b'.')
            {
                i += 1;
            }
            out.push(Token::Ident(text[start..i].to_ascii_lowercase()));
            continue;
        }
        // Two-char operators all start with an ASCII symbol, so only look at
        // them there; a raw slice at a multi-byte character would panic.
        let two = if i + 1 < bytes.len() && matches!(c, '=' | '!' | '<' | '>' | '&' | '|') {
            &text[i..i + 2]
        } else {
            ""
        };
        if matches!(two, "==" | "!=" | "<=" | ">=" | "&&" | "||") {
            out.push(Token::Op(two.to_owned()));
            i += 2;
            continue;
        }
        match c {
            '(' => out.push(Token::LParen),
            ')' => out.push(Token::RParen),
            ',' => out.push(Token::Comma),
            '?' => out.push(Token::Question),
            ':' => out.push(Token::Colon),
            ';' => out.push(Token::Semi),
            '+' | '-' | '*' | '/' | '%' | '<' | '>' | '=' | '!' => {
                out.push(Token::Op(c.to_string()))
            }
            _ => return Err(format!("unexpected character {c:?} in Molang")),
        }
        i += 1;
    }
    out.push(Token::End);
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.at]
    }
    fn next(&mut self) -> Token {
        let token = self.tokens[self.at].clone();
        if self.at + 1 < self.tokens.len() {
            self.at += 1;
        }
        token
    }
    fn eat_op(&mut self, op: &str) -> bool {
        if matches!(self.peek(), Token::Op(text) if text == op) {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, token: Token) -> Result<(), String> {
        if *self.peek() == token {
            self.next();
            Ok(())
        } else {
            Err(format!("expected {token:?}, got {:?}", self.peek()))
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.parse_ternary()
    }

    fn parse_ternary(&mut self) -> Result<Expr, String> {
        let cond = self.parse_or()?;
        if *self.peek() == Token::Question {
            self.next();
            let then = self.parse_expr()?;
            self.expect(Token::Colon)?;
            let other = self.parse_expr()?;
            return Ok(Expr::Ternary(
                Box::new(cond),
                Box::new(then),
                Box::new(other),
            ));
        }
        Ok(cond)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while self.eat_op("||") {
            let right = self.parse_and()?;
            left = Expr::Binary(BinOp::Or, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_compare()?;
        while self.eat_op("&&") {
            let right = self.parse_compare()?;
            left = Expr::Binary(BinOp::And, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_compare(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_add()?;
        loop {
            let op = match self.peek() {
                Token::Op(text) => match text.as_str() {
                    "==" => BinOp::Eq,
                    "!=" => BinOp::Ne,
                    "<" => BinOp::Lt,
                    "<=" => BinOp::Le,
                    ">" => BinOp::Gt,
                    ">=" => BinOp::Ge,
                    _ => break,
                },
                _ => break,
            };
            self.next();
            let right = self.parse_add()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_mul()?;
        loop {
            let op = if self.eat_op("+") {
                BinOp::Add
            } else if self.eat_op("-") {
                BinOp::Sub
            } else {
                break;
            };
            let right = self.parse_mul()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.eat_op("*") {
                BinOp::Mul
            } else if self.eat_op("/") {
                BinOp::Div
            } else if self.eat_op("%") {
                BinOp::Mod
            } else {
                break;
            };
            let right = self.parse_unary()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.eat_op("-") {
            return Ok(Expr::Unary('-', Box::new(self.parse_unary()?)));
        }
        if self.eat_op("!") {
            return Ok(Expr::Unary('!', Box::new(self.parse_unary()?)));
        }
        if self.eat_op("+") {
            return self.parse_unary();
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Token::Number(value) => Ok(Expr::Number(value)),
            Token::Ident(name) => {
                if *self.peek() == Token::LParen {
                    self.next();
                    let mut args = Vec::new();
                    if *self.peek() != Token::RParen {
                        loop {
                            args.push(self.parse_expr()?);
                            if *self.peek() == Token::Comma {
                                self.next();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(Token::RParen)?;
                    Ok(Expr::Call(name, args))
                } else {
                    Ok(Expr::Var(canonical(&name)))
                }
            }
            Token::LParen => {
                let inner = self.parse_expr()?;
                self.expect(Token::RParen)?;
                Ok(inner)
            }
            other => Err(format!("unexpected token {other:?} in Molang")),
        }
    }
}

/// Parses a Molang source string (`a = 1; return a * 2;` style included).
pub fn parse(text: &str) -> Result<Program, String> {
    let tokens = tokenize(text)?;
    let mut parser = Parser { tokens, at: 0 };
    let mut statements = Vec::new();
    loop {
        if *parser.peek() == Token::End {
            break;
        }
        // Assignment: ident '=' expr (only a bare identifier on the left).
        if let Token::Ident(name) = parser.peek().clone() {
            if parser.tokens.get(parser.at + 1) == Some(&Token::Op("=".into())) {
                parser.next();
                parser.next();
                let value = parser.parse_expr()?;
                statements.push(Stmt::Assign(canonical(&name), value));
            } else if name == "return" {
                parser.next();
                let value = parser.parse_expr()?;
                statements.push(Stmt::Return(value));
            } else {
                let value = parser.parse_expr()?;
                statements.push(Stmt::Expr(value));
            }
        } else {
            let value = parser.parse_expr()?;
            statements.push(Stmt::Expr(value));
        }
        if *parser.peek() == Token::Semi {
            parser.next();
        } else if *parser.peek() != Token::End {
            return Err(format!("unexpected {:?} after Molang statement", parser.peek()));
        }
    }
    Ok(Program { statements: statements.into() })
}

impl Program {
    pub fn eval(&self, vars: &mut Vars<'_>) -> f64 {
        let mut last = 0.0;
        for stmt in self.statements.iter() {
            match stmt {
                Stmt::Assign(name, expr) => {
                    let value = eval_expr(expr, vars);
                    vars.set(name, value);
                    last = value;
                }
                Stmt::Return(expr) => return eval_expr(expr, vars),
                Stmt::Expr(expr) => last = eval_expr(expr, vars),
            }
        }
        last
    }
}

fn truthy(value: f64) -> bool {
    value != 0.0
}

fn eval_expr(expr: &Expr, vars: &mut Vars<'_>) -> f64 {
    match expr {
        Expr::Number(value) => *value,
        Expr::Var(name) => match name.as_str() {
            "math.pi" | "pi" => std::f64::consts::PI,
            "true" => 1.0,
            "false" => 0.0,
            other => vars.get(other),
        },
        Expr::Unary(op, inner) => {
            let value = eval_expr(inner, vars);
            match op {
                '-' => -value,
                '!' => f64::from(!truthy(value)),
                _ => value,
            }
        }
        Expr::Binary(op, a, b) => {
            // Short-circuit logical operators.
            if *op == BinOp::And {
                return f64::from(truthy(eval_expr(a, vars)) && truthy(eval_expr(b, vars)));
            }
            if *op == BinOp::Or {
                return f64::from(truthy(eval_expr(a, vars)) || truthy(eval_expr(b, vars)));
            }
            let a = eval_expr(a, vars);
            let b = eval_expr(b, vars);
            match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => a / b,
                BinOp::Mod => a % b,
                BinOp::Eq => f64::from(a == b),
                BinOp::Ne => f64::from(a != b),
                BinOp::Lt => f64::from(a < b),
                BinOp::Le => f64::from(a <= b),
                BinOp::Gt => f64::from(a > b),
                BinOp::Ge => f64::from(a >= b),
                BinOp::And | BinOp::Or => unreachable!(),
            }
        }
        Expr::Ternary(cond, then, other) => {
            if truthy(eval_expr(cond, vars)) {
                eval_expr(then, vars)
            } else {
                eval_expr(other, vars)
            }
        }
        Expr::Call(name, args) => {
            // Almost every Molang call takes 0-3 arguments; use a stack buffer
            // instead of allocating a Vec on every evaluation.
            if args.len() <= 8 {
                let mut values = [0.0f64; 8];
                for (slot, arg) in args.iter().enumerate() {
                    values[slot] = eval_expr(arg, vars);
                }
                call(name, &values[..args.len()])
            } else {
                let values: Vec<f64> = args.iter().map(|arg| eval_expr(arg, vars)).collect();
                call(name, &values)
            }
        }
    }
}

fn arg(args: &[f64], index: usize) -> f64 {
    args.get(index).copied().unwrap_or(0.0)
}

pub(crate) fn call(name: &str, args: &[f64]) -> f64 {
    match name {
        // The parser remaps sin/cos to the degree-based functions (`SinDegrees`/`CosDegrees`).
        "sin" | "math.sin" => (arg(args, 0) / 180.0 * std::f64::consts::PI).sin(),
        "cos" | "math.cos" => (arg(args, 0) / 180.0 * std::f64::consts::PI).cos(),
        "tan" | "math.tan" => (arg(args, 0) / 180.0 * std::f64::consts::PI).tan(),
        "asin" | "math.asin" => arg(args, 0).asin(),
        "acos" | "math.acos" => arg(args, 0).acos(),
        "atan" | "math.atan" => arg(args, 0).atan(),
        "atan2" | "math.atan2" => arg(args, 0).atan2(arg(args, 1)),
        "abs" | "math.abs" => arg(args, 0).abs(),
        "ceil" | "math.ceil" => arg(args, 0).ceil(),
        "floor" | "math.floor" => arg(args, 0).floor(),
        "round" | "math.round" => arg(args, 0).round(),
        "trunc" | "math.trunc" => arg(args, 0).trunc(),
        "sqrt" | "math.sqrt" => arg(args, 0).sqrt(),
        "pow" | "math.pow" => arg(args, 0).powf(arg(args, 1)),
        "exp" | "math.exp" => arg(args, 0).exp(),
        "ln" | "math.ln" | "log" => arg(args, 0).ln(),
        "mod" | "math.mod" => arg(args, 0) % arg(args, 1),
        "min" | "math.min" => arg(args, 0).min(arg(args, 1)),
        "max" | "math.max" => arg(args, 0).max(arg(args, 1)),
        "clamp" | "math.clamp" => {
            let (v, lo, hi) = (arg(args, 0), arg(args, 1), arg(args, 2));
            v.max(lo).min(hi)
        }
        "lerp" | "math.lerp" => {
            let (a, b, t) = (arg(args, 0), arg(args, 1), arg(args, 2));
            a + (b - a) * t
        }
        "lerprotate" | "math.lerprotate" => {
            let (a, b, t) = (arg(args, 0), arg(args, 1), arg(args, 2));
            let a = wrap_degrees(a);
            let b = wrap_degrees(b);
            let delta = b - a;
            let delta = if delta > 180.0 {
                delta - 360.0
            } else if delta < -180.0 {
                delta + 360.0
            } else {
                delta
            };
            a + delta * t
        }
        "hermite_blend" | "math.hermite_blend" => {
            let t = arg(args, 0).ceil();
            (3.0 * t * t - 2.0 * t * t * t).floor()
        }
        "die_roll" | "math.die_roll" | "die_roll_integer" | "math.die_roll_integer" => {
            let count = arg(args, 0).max(0.0) as u32;
            let (lo, hi) = if args.len() >= 3 {
                (arg(args, 1), arg(args, 2))
            } else {
                (1.0, 6.0)
            };
            let mut total = 0.0;
            for _ in 0..count.min(64) {
                total += lo + random01() * (hi - lo);
            }
            if name.contains("integer") {
                total.floor()
            } else {
                total
            }
        }
        "random" | "math.random" => {
            let r = random01();
            if args.len() >= 2 {
                let lo = arg(args, 0).min(arg(args, 1));
                let hi = arg(args, 0).max(arg(args, 1));
                lo + r * (hi - lo)
            } else {
                r
            }
        }
        "random_integer" | "math.random_integer" => {
            let lo = arg(args, 0).ceil();
            let hi = arg(args, 1).floor();
            (random01() * (hi - lo) + lo).floor()
        }
        "smooth_step" | "math.smooth_step" => {
            let (edge0, edge1, x) = (arg(args, 0), arg(args, 1), arg(args, 2));
            let span = edge1 - edge0;
            if span.abs() < 1e-9 {
                0.0
            } else {
                let t = ((x - edge0) / span).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }
        }
        "sign" | "math.sign" => {
            let v = arg(args, 0);
            if v > 0.0 { 1.0 } else if v < 0.0 { -1.0 } else { 0.0 }
        }
        "step" | "math.step" => {
            if arg(args, 1) >= arg(args, 0) { 1.0 } else { 0.0 }
        }
        "sin_rad" | "math.sin_rad" => arg(args, 0).sin(),
        "cos_rad" | "math.cos_rad" => arg(args, 0).cos(),
        "tan_rad" | "math.tan_rad" => arg(args, 0).tan(),
        "atan2_deg" | "math.atan2_deg" => arg(args, 0).atan2(arg(args, 1)) / std::f64::consts::PI * 180.0,
        "sinh" | "math.sinh" => arg(args, 0).sinh(),
        "cosh" | "math.cosh" => arg(args, 0).cosh(),
        "tanh" | "math.tanh" => arg(args, 0).tanh(),
        _ => 0.0,
    }
}

fn wrap_degrees(angle: f64) -> f64 {
    let mut a = angle % 360.0;
    if a >= 180.0 {
        a -= 360.0;
    }
    if a < -180.0 {
        a += 360.0;
    }
    a
}

/// A tiny xorshift RNG for `math.random`; seeded from the clock once per process.
fn random01() -> f64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut state = STATE.load(Ordering::Relaxed);
    if state == 0 {
        state = 0x9E37_79B9_7F4A_7C15;
    }
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    STATE.store(state, Ordering::Relaxed);
    (state >> 11) as f64 / (1u64 << 53) as f64
}

/// Bounded expression cache: animations and controller transitions can reuse
/// the parsed AST instead of re-tokenizing the same string every frame.
pub fn parse_cached(text: &str) -> Result<Program, String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, Program>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Ok(mut map) = cache.lock() {
        if let Some(program) = map.get(text) {
            return Ok(program.clone());
        }
        let parsed = parse(text)?;
        if map.len() >= 512 {
            map.clear();
        }
        map.insert(text.to_owned(), parsed.clone());
        return Ok(parsed);
    }
    parse(text)
}


#[cfg(test)]
mod shared_program_tests {
    use super::*;

    #[test]
    fn cloned_program_shares_ast_and_keeps_assignment_semantics() {
        let program = parse("v.x = 1; v.x = v.x + 2; return v.x;").unwrap();
        let clone = program.clone();
        assert!(std::sync::Arc::ptr_eq(&program.statements, &clone.statements));
        assert_eq!(clone.eval(&mut Vars::new(&[])), 3.0);
    }
}
