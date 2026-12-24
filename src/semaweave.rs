//! Semaweave `PORTABLE_PROGRAM_V1` bytecode decoder and evaluator.
//!
//! Newer `.mxc` model files store animation expressions as an
//! `EncodedProgram { format = 1, payload = ... }` instead of Molang source
//! text. The payload is Semaweave's portable node-tree encoding (not JVM
//! bytecode), produced by `dev.semaweave.program.PortableProgramV1Codec`:
//!
//! - a `uvarint` root count, then a preorder stream of nodes;
//! - each node starts with a tag byte (1..=18), followed by its scalar fields
//!   and its child nodes in natural order;
//! - strings are `uvarint` byte length + UTF-8 (`writeText`);
//! - symbol refs are `domain: u8`, `name: text`.
//!
//! This module decodes that format and evaluates the expression subset used by
//! animation keyframes against the same `molang::Vars` context as Molang text,
//! so a bytecode-only `.mxc` animates without the Java Semaweave engine.

use crate::molang::{self, Vars};

/// One decoded program: its root expressions (usually one).
#[derive(Clone, Debug)]
pub struct Program {
    pub roots: Vec<Node>,
}

#[derive(Clone, Debug)]
pub enum Node {
    F32(f32),
    Bool(bool),
    Str(String),
    Unset,
    /// `Symbol(domain, name, access_form, arguments)`, where `access_form` is
    /// 0 = READ and 1 = INVOKE.
    Symbol(u8, String, u8, Vec<Node>),
    Member(Box<Node>, String),
    Index(Box<Node>, Box<Node>),
    Unary(u8, Box<Node>),
    Binary(u8, Box<Node>, Box<Node>),
    Math(u8, Vec<Node>),
    Coalesce(Box<Node>, Box<Node>),
    Conditional(Box<Node>, Box<Node>, Box<Node>),
    Assignment(Box<Node>, Box<Node>),
    Block(Vec<Node>),
    Control(u8, Option<Box<Node>>),
    Loop(Box<Node>, Box<Node>),
    ForEach(u8, String, Box<Node>, Box<Node>),
    WithContext(Box<Node>, Box<Node>),
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn byte(&mut self) -> Result<u8, String> {
        let b = *self.data.get(self.pos).ok_or("semaweave: truncated")?;
        self.pos += 1;
        Ok(b)
    }
    fn uvarint(&mut self) -> Result<u32, String> {
        let mut value = 0u32;
        let mut shift = 0;
        for _ in 0..5 {
            let b = self.byte()?;
            value |= u32::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err("semaweave: uvarint overflow".into())
    }
    fn u32_le(&mut self) -> Result<u32, String> {
        let start = self.pos;
        let end = start + 4;
        let slice = self.data.get(start..end).ok_or("semaweave: truncated")?;
        self.pos = end;
        Ok(u32::from_le_bytes(slice.try_into().unwrap()))
    }
    fn text(&mut self) -> Result<String, String> {
        let len = self.uvarint()? as usize;
        if len > 4096 {
            return Err("semaweave: text too long".into());
        }
        let end = self.pos.checked_add(len).ok_or("semaweave: bad text length")?;
        let slice = self.data.get(self.pos..end).ok_or("semaweave: truncated text")?;
        self.pos = end;
        String::from_utf8(slice.to_vec()).map_err(|_| "semaweave: invalid UTF-8".into())
    }
    fn symbol_ref(&mut self) -> Result<(u8, String), String> {
        let domain = self.byte()?;
        if !(1..=4).contains(&domain) {
            return Err(format!("semaweave: bad symbol domain {domain}"));
        }
        let name = self.text()?;
        Ok((domain, name))
    }
    fn node(&mut self, depth: usize) -> Result<Node, String> {
        if depth > 64 {
            return Err("semaweave: node nesting too deep".into());
        }
        let tag = self.byte()?;
        let node = match tag {
            1 => Node::F32(f32::from_bits(self.u32_le()?)),
            2 => Node::Bool(self.byte()? != 0),
            3 => Node::Str(self.text()?),
            4 => Node::Unset,
            5 => {
                let (domain, name) = self.symbol_ref()?;
                let access = self.byte()?;
                let args = if access == 1 {
                    let count = self.uvarint()?.min(64);
                    let mut out = Vec::with_capacity(count as usize);
                    for _ in 0..count {
                        out.push(self.node(depth + 1)?);
                    }
                    out
                } else {
                    Vec::new()
                };
                Node::Symbol(domain, name, access, args)
            }
            6 => Node::Member(Box::new(self.node(depth + 1)?), self.text()?),
            7 => {
                let index = self.node(depth + 1)?;
                let target = self.node(depth + 1)?;
                Node::Index(Box::new(target), Box::new(index))
            }
            8 => {
                let op = self.byte()?;
                Node::Unary(op, Box::new(self.node(depth + 1)?))
            }
            9 => {
                let op = self.byte()?;
                let left = self.node(depth + 1)?;
                let right = self.node(depth + 1)?;
                Node::Binary(op, Box::new(left), Box::new(right))
            }
            10 => {
                let left = self.node(depth + 1)?;
                let right = self.node(depth + 1)?;
                Node::Coalesce(Box::new(left), Box::new(right))
            }
            11 => {
                let cond = self.node(depth + 1)?;
                let if_true = self.node(depth + 1)?;
                let if_false = self.node(depth + 1)?;
                Node::Conditional(Box::new(cond), Box::new(if_true), Box::new(if_false))
            }
            12 => {
                let target = self.node(depth + 1)?;
                let value = self.node(depth + 1)?;
                Node::Assignment(Box::new(target), Box::new(value))
            }
            13 => {
                let count = self.uvarint()?.min(256);
                let mut children = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    children.push(self.node(depth + 1)?);
                }
                Node::Block(children)
            }
            14 => {
                let op = self.byte()?;
                let value = if op == 1 && self.byte()? != 0 {
                    Some(Box::new(self.node(depth + 1)?))
                } else {
                    None
                };
                Node::Control(op, value)
            }
            15 => {
                let count = self.node(depth + 1)?;
                let body = self.node(depth + 1)?;
                Node::Loop(Box::new(count), Box::new(body))
            }
            16 => {
                let (domain, name) = self.symbol_ref()?;
                let iterable = self.node(depth + 1)?;
                let body = self.node(depth + 1)?;
                Node::ForEach(domain, name, Box::new(iterable), Box::new(body))
            }
            17 => {
                let subject = self.node(depth + 1)?;
                let body = self.node(depth + 1)?;
                Node::WithContext(Box::new(subject), Box::new(body))
            }
            18 => {
                let op = self.byte()?;
                let count = self.uvarint()?.min(64);
                let mut args = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    args.push(self.node(depth + 1)?);
                }
                Node::Math(op, args)
            }
            other => return Err(format!("semaweave: unknown node tag {other}")),
        };
        Ok(node)
    }
}

/// Decodes a `PORTABLE_PROGRAM_V1` payload (the `bytes payload` field of
/// `expression.program.EncodedProgram`, which carries `format = 1`).
pub fn decode(payload: &[u8]) -> Result<Program, String> {
    let mut reader = Reader::new(payload);
    let root_count = reader.uvarint()?.min(64);
    let mut roots = Vec::with_capacity(root_count as usize);
    for _ in 0..root_count {
        roots.push(reader.node(0)?);
    }
    Ok(Program { roots })
}

fn truthy(value: f64) -> bool {
    value != 0.0
}

fn num(node: &Node, vars: &mut Vars<'_>) -> f64 {
    eval(node, vars).unwrap_or(0.0)
}

fn arg(args: &[f64], index: usize) -> f64 {
    args.get(index).copied().unwrap_or(0.0)
}

fn math(name: &str, args: &[f64]) -> f64 {
    match name {
        "abs" => arg(args, 0).abs(),
        "clamp" => arg(args, 0).clamp(arg(args, 1), arg(args, 2)),
        "cos_degrees" => molang::call("cos", args),
        "exp" => arg(args, 0).exp(),
        "floor" => arg(args, 0).floor(),
        "lerp" => molang::call("lerp", args),
        "max" => molang::call("max", args),
        "wrap_degrees" => { let d = arg(args, 0) % 360.0; if d < 0.0 { d + 360.0 } else { d } },
        "min" => molang::call("min", args),
        "remainder" => arg(args, 0) % arg(args, 1),
        "pow" => molang::call("pow", args),
        "round" => arg(args, 0).round(),
        "sin_degrees" => molang::call("sin", args),
        "sqrt" => arg(args, 0).sqrt(),
        _ => molang::call(name, args),
    }
}

const MATH_NAMES: [&str; 14] = [
    "abs", "clamp", "cos_degrees", "exp", "floor", "lerp", "max", "wrap_degrees",
    "min", "remainder", "pow", "round", "sin_degrees", "sqrt",
];

/// Evaluates a decoded node tree in the same variable context as Molang text.
pub fn eval(node: &Node, vars: &mut Vars<'_>) -> Result<f64, String> {
    match node {
        Node::F32(value) => Ok(f64::from(*value)),
        Node::Bool(value) => Ok(f64::from(*value)),
        Node::Str(_) | Node::Unset => Ok(0.0),
        Node::Symbol(domain, name, access, args) => {
            let bare = name.rsplit(':').next().unwrap_or(name);
            let eval_args: Vec<f64> = args.iter().map(|a| num(a, vars)).collect();
            // EXTERNAL(3) names are `namespace:name`, e.g. `minecraft:query.anim_time`.
            if *domain == 3 && !eval_args.is_empty() {
                return Ok(math(bare, &eval_args));
            }
            if *access == 1 {
                return Ok(math(bare, &eval_args));
            }
            // Map `query:...` / `variable:...` / `math:...` to the flat Molang
            // variable names `Vars` understands.
            let short = bare.rsplit('.').next().unwrap_or(bare);
            Ok(match short {
                "pi" => std::f64::consts::PI,
                "true" => 1.0,
                "false" => 0.0,
                _ => vars.get(short),
            })
        }
        Node::Member(target, member) => {
            let _ = num(target, vars);
            let short = member.rsplit('.').next().unwrap_or(member);
            Ok(vars.get(short))
        }
        Node::Index(target, index) => {
            let _ = num(target, vars);
            Ok(num(index, vars))
        }
        Node::Unary(op, operand) => {
            let value = num(operand, vars);
            Ok(match op {
                1 => f64::from(!truthy(value)), // LOGICAL_NOT
                2 => -value,                   // NEGATE
                _ => value,                    // POSITIVE
            })
        }
        Node::Binary(op, left, right) => {
            if *op == 1 {
                return Ok(f64::from(truthy(num(left, vars)) && truthy(num(right, vars))));
            }
            if *op == 2 {
                return Ok(f64::from(truthy(num(left, vars)) || truthy(num(right, vars))));
            }
            let a = num(left, vars);
            let b = num(right, vars);
            Ok(match op {
                3 => f64::from(a < b),
                4 => f64::from(a <= b),
                5 => f64::from(a > b),
                6 => f64::from(a >= b),
                7 => f64::from(a == b),
                8 => f64::from(a != b),
                9 => a + b,
                10 => a - b,
                11 => a * b,
                12 => a / b,
                _ => 0.0,
            })
        }
        Node::Math(op, args) => {
            let values: Vec<f64> = args.iter().map(|a| num(a, vars)).collect();
            let name = op.checked_sub(1).and_then(|i| MATH_NAMES.get(i as usize)).copied().unwrap_or("");
            Ok(math(name, &values))
        }
        Node::Coalesce(left, right) => {
            let a = num(left, vars);
            if a.is_finite() && a != 0.0 { Ok(a) } else { Ok(num(right, vars)) }
        }
        Node::Conditional(cond, yes, no) => {
            if truthy(num(cond, vars)) { Ok(num(yes, vars)) } else { Ok(num(no, vars)) }
        }
        Node::Assignment(target, value) => {
            let v = num(value, vars);
            if let Node::Symbol(_, name, _, _) = target.as_ref() {
                let bare = name.rsplit(':').next().unwrap_or(name);
                let short = bare.rsplit('.').next().unwrap_or(bare);
                vars.set(short, v);
            }
            Ok(v)
        }
        Node::Block(children) => {
            let mut last = 0.0;
            for child in children {
                last = num(child, vars);
            }
            Ok(last)
        }
        Node::Control(op, value) => {
            if *op == 1 && let Some(v) = value {
                return Ok(num(v, vars));
            }
            Ok(0.0)
        }
        Node::Loop(count, body) => {
            let n = num(count, vars).clamp(0.0, 256.0) as usize;
            let mut last = 0.0;
            for _ in 0..n {
                last = num(body, vars);
            }
            Ok(last)
        }
        Node::ForEach(_, _, iterable, body) => {
            let n = num(iterable, vars).clamp(0.0, 64.0) as usize;
            let mut last = 0.0;
            for _ in 0..n {
                last = num(body, vars);
            }
            Ok(last)
        }
        Node::WithContext(subject, body) => {
            let _ = num(subject, vars);
            Ok(num(body, vars))
        }
    }
}

impl Program {
    /// Evaluates the first root expression (the usual animation value).
    pub fn eval(&self, vars: &mut Vars<'_>) -> f64 {
        self.roots.first().map_or(0.0, |root| num(root, vars))
    }
}
