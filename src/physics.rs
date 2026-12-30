//! Spring physics, multi-node chains, named collision groups and angle limits
//! for model variables. Values are written into Molang `variable.*` bindings
//! before animation channels are sampled.
//!
//! `first_order` / `second_order` springs keep the legacy YSM layout; `chains`
//! and `collision_groups` add YSM 3.0-style visual physics: a chain is a
//! sequence of linked nodes hanging from a named bone (`anchor`), with mass
//! load, per-joint angle limits, and ordering against other chains in the same
//! collision group.

use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub enum Spring {
    FirstOrder {
        speed: f64,
        value: f64,
    },
    SecondOrder {
        stiffness: f64,
        damping: f64,
        value: f64,
        velocity: f64,
    },
}

impl Spring {
    pub fn step(&mut self, target: f64, dt: f64) -> f64 {
        let dt = dt.clamp(0.0, 0.1);
        match self {
            Spring::FirstOrder { speed, value } => {
                let t = (*speed * dt).clamp(0.0, 1.0);
                *value += (target - *value) * t;
                *value
            }
            Spring::SecondOrder {
                stiffness,
                damping,
                value,
                velocity,
            } => {
                let accel = (target - *value) * *stiffness - *velocity * *damping;
                *velocity = (*velocity + accel * dt).clamp(-1.0e6, 1.0e6);
                *value = (*value + *velocity * dt).clamp(-1.0e6, 1.0e6);
                *value
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChainNode {
    pub value: f64,
    pub velocity: f64,
    pub angle: f64,
}

#[derive(Clone, Debug)]
pub struct Chain {
    pub name: String,
    pub anchor: String,
    pub variable: String,
    pub collision_group: String,
    pub stiffness: f64,
    pub damping: f64,
    pub angle_limit: f64,
    pub mass: f64,
    pub nodes: Vec<ChainNode>,
}

impl Chain {
    fn step(&mut self, target: f64, dt: f64) {
        let dt = dt.clamp(0.0, 0.1);
        let mass = self.mass.max(0.05);
        let stiffness = self.stiffness / mass;
        let damping = self.damping / mass.sqrt();
        for index in 0..self.nodes.len() {
            // Each node follows the previous one (or the Molang target for
            // the root), so a load propagates down the chain with lag.
            let goal = if index == 0 {
                target
            } else {
                self.nodes[index - 1].value
            };
            let node = &mut self.nodes[index];
            let accel = (goal - node.value) * stiffness - node.velocity * damping;
            node.velocity = (node.velocity + accel * dt).clamp(-1.0e6, 1.0e6);
            node.value = (node.value + node.velocity * dt).clamp(-1.0e6, 1.0e6);
            let limit = self.angle_limit.max(0.0);
            let angle = if limit > 0.0 {
                node.velocity.clamp(-limit, limit)
            } else {
                node.velocity
            };
            node.angle = angle;
            if limit > 0.0 {
                node.velocity = angle;
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CollisionGroup {
    pub radius: f64,
    pub separation: f64,
}

#[derive(Clone, Debug, Default)]
pub struct PhysicsBank {
    springs: HashMap<String, Spring>,
    chains: Vec<Chain>,
    groups: HashMap<String, CollisionGroup>,
    last_age: Option<f64>,
}

fn num(value: Option<&Value>, key: &str, default: f64) -> f64 {
    value
        .and_then(|v| v.get(key))
        .and_then(Value::as_f64)
        .unwrap_or(default)
}

fn text<'a>(value: Option<&'a Value>, key: &str, default: &'a str) -> &'a str {
    value
        .and_then(|v| v.get(key))
        .and_then(Value::as_str)
        .unwrap_or(default)
}

impl PhysicsBank {
    pub fn parse(json: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(&crate::geo::strip_json_comments(json))
            .map_err(|e| format!("physics JSON: {e}"))?;
        let mut bank = Self::default();
        for (key, cfg) in root.get("first_order").and_then(Value::as_object).into_iter().flatten() {
            bank.springs.insert(
                key.clone(),
                Spring::FirstOrder {
                    speed: num(Some(cfg), "speed", 10.0).max(0.0),
                    value: num(Some(cfg), "initial", 0.0),
                },
            );
        }
        for (key, cfg) in root.get("second_order").and_then(Value::as_object).into_iter().flatten() {
            bank.springs.insert(
                key.clone(),
                Spring::SecondOrder {
                    stiffness: num(Some(cfg), "stiffness", 120.0),
                    damping: num(Some(cfg), "damping", 18.0),
                    value: num(Some(cfg), "initial", 0.0),
                    velocity: 0.0,
                },
            );
        }
        for (name, cfg) in root.get("collision_groups").and_then(Value::as_object).into_iter().flatten() {
            bank.groups.insert(
                name.clone(),
                CollisionGroup {
                    radius: num(Some(cfg), "radius", 0.25).max(0.0),
                    separation: num(Some(cfg), "separation", 0.1).max(0.0),
                },
            );
        }
        for cfg in root.get("chains").and_then(Value::as_array).into_iter().flatten() {
            let name = text(Some(cfg), "name", "chain").to_owned();
            let count = num(Some(cfg), "length", 3.0).round().clamp(1.0, 16.0) as usize;
            let initial = num(Some(cfg), "initial", 0.0);
            bank.chains.push(Chain {
                name,
                anchor: text(Some(cfg), "anchor", "Body").to_owned(),
                variable: text(Some(cfg), "variable", "custom.chain").to_owned(),
                collision_group: text(Some(cfg), "collision_group", "default").to_owned(),
                stiffness: num(Some(cfg), "stiffness", 90.0).max(0.0),
                damping: num(Some(cfg), "damping", 16.0).max(0.0),
                angle_limit: num(Some(cfg), "angle_limit", 40.0).max(0.0),
                mass: num(Some(cfg), "mass", 1.0).max(0.05),
                nodes: vec![
                    ChainNode {
                        value: initial,
                        velocity: 0.0,
                        angle: 0.0,
                    };
                    count
                ],
            });
        }
        Ok(bank)
    }

    pub fn is_empty(&self) -> bool {
        self.springs.is_empty() && self.chains.is_empty()
    }

    /// Steps all springs and chains towards their `target` bindings and
    /// returns the resulting `(variable name, value)` pairs for Molang.
    pub fn step(&mut self, target: &dyn Fn(&str) -> f64, dt: f64) -> Vec<(String, f64)> {
        let mut out = Vec::with_capacity(self.springs.len() + self.chains.len() * 4);
        for (name, spring) in &mut self.springs {
            let value = spring.step(target(name), dt);
            out.push((name.clone(), value));
        }
        for chain in &mut self.chains {
            // The chain's target comes from its `variable` binding, falling
            // back to a `variable.<name>` binding or a zero idle target.
            let goal = target(&chain.variable);
            chain.step(goal, dt);
        }
        self.resolve_collisions(dt);
        for chain in &self.chains {
            for (index, node) in chain.nodes.iter().enumerate() {
                out.push((format!("variable.{}_{}", chain.name, index), node.value));
                out.push((format!("{}_{}", chain.name, index), node.value));
                out.push((format!("variable.{}_angle_{}", chain.name, index), node.angle));
                out.push((format!("{}_angle_{}", chain.name, index), node.angle));
            }
            out.push((format!("variable.{}_load", chain.name), chain.mass));
        }
        out
    }

    /// Keeps chains in the same collision group from occupying the same space:
    /// nodes at the same index repel each other when closer than the group's
    /// separation radius. Only same-group chains with matching `anchor` can
    /// collide, which bounds the work to a few pairs per frame.
    fn resolve_collisions(&mut self, dt: f64) {
        let mut indices: Vec<usize> = (0..self.chains.len()).collect();
        indices.sort_by(|a, b| self.chains[*a].collision_group.cmp(&self.chains[*b].collision_group));
        for i in 0..indices.len() {
            let mut j = i + 1;
            while j < indices.len()
                && self.chains[indices[j]].collision_group == self.chains[indices[i]].collision_group
            {
                let (a, b) = (indices[i], indices[j]);
                if self.chains[a].anchor == self.chains[b].anchor {
                    let group = self.groups.get(&self.chains[a].collision_group).cloned().unwrap_or_default();
                    let min_gap = (group.radius * 2.0).max(group.separation);
                    let count = self.chains[a].nodes.len().min(self.chains[b].nodes.len());
                    for index in 0..count {
                        let delta = self.chains[b].nodes[index].value - self.chains[a].nodes[index].value;
                        if delta.abs() < min_gap {
                            let push = (min_gap - delta.abs()) * 0.5 * dt.clamp(0.0, 0.1);
                            let sign = if delta >= 0.0 { 1.0 } else { -1.0 };
                            self.chains[a].nodes[index].value -= sign * push;
                            self.chains[b].nodes[index].value += sign * push;
                        }
                    }
                }
                j += 1;
            }
        }
    }

    /// One JSON line describing the current state, for offline recording and
    /// diagnostic comparison (collision proxies, chain angles, loads).
    /// Steps using real frame delta from the entity's render age (ticks), so a
    /// persistent world physics bank stays stable at any frame rate; the first
    /// call only records the age, and a reset clock restarts without a jump.
    pub fn step_at_age(&mut self, target: &dyn Fn(&str) -> f64, age: f64) -> Vec<(String, f64)> {
        let dt = match self.last_age {
            Some(previous) if age >= previous => ((age - previous) / 20.0).clamp(0.0, 0.1),
            _ => 0.0,
        };
        self.last_age = Some(age);
        self.step(target, dt)
    }

    pub fn snapshot(&self, tick: f64) -> Value {
        let springs: serde_json::Map<String, Value> = self
            .springs
            .iter()
            .map(|(name, spring)| {
                let value = match spring {
                    Spring::FirstOrder { value, .. } => *value,
                    Spring::SecondOrder { value, .. } => *value,
                };
                (name.clone(), json!(value))
            })
            .collect();
        let chains: Vec<Value> = self
            .chains
            .iter()
            .map(|chain| {
                json!({
                    "name": chain.name,
                    "anchor": chain.anchor,
                    "group": chain.collision_group,
                    "load": chain.mass,
                    "nodes": chain.nodes.iter().map(|n| json!({"value": n.value, "angle": n.angle})).collect::<Vec<_>>(),
                })
            })
            .collect();
        json!({"tick": tick, "springs": springs, "chains": chains})
    }
}
