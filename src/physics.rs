//! First-order and second-order spring physics for model variables, matching
//! YSM's `FirstOrder` / `SecondOrder` physics steps. Physics values are written
//! into Molang `variable.*` bindings before animation channels are sampled.

use std::collections::HashMap;
use serde_json::Value;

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

#[derive(Clone, Debug, Default)]
pub struct PhysicsBank {
    springs: HashMap<String, Spring>,
}

impl PhysicsBank {
    pub fn parse(json: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(&crate::geo::strip_json_comments(json))
            .map_err(|e| format!("physics JSON: {e}"))?;
        let mut bank = Self::default();
        for (key, cfg) in root.get("first_order").and_then(Value::as_object).into_iter().flatten() {
            let speed = cfg.get("speed").and_then(Value::as_f64).unwrap_or(10.0);
            bank.springs.insert(
                key.clone(),
                Spring::FirstOrder {
                    speed: speed.max(0.0),
                    value: cfg.get("initial").and_then(Value::as_f64).unwrap_or(0.0),
                },
            );
        }
        for (key, cfg) in root.get("second_order").and_then(Value::as_object).into_iter().flatten() {
            bank.springs.insert(
                key.clone(),
                Spring::SecondOrder {
                    stiffness: cfg.get("stiffness").and_then(Value::as_f64).unwrap_or(120.0),
                    damping: cfg.get("damping").and_then(Value::as_f64).unwrap_or(18.0),
                    value: cfg.get("initial").and_then(Value::as_f64).unwrap_or(0.0),
                    velocity: 0.0,
                },
            );
        }
        Ok(bank)
    }

    pub fn is_empty(&self) -> bool {
        self.springs.is_empty()
    }

    /// Steps all springs towards their `target` bindings and returns the
    /// resulting `(variable name, value)` pairs for the Molang context.
    pub fn step(&mut self, target: &dyn Fn(&str) -> f64, dt: f64) -> Vec<(String, f64)> {
        let mut out = Vec::with_capacity(self.springs.len());
        for (name, spring) in &mut self.springs {
            let goal = target(name);
            let value = spring.step(goal, dt);
            out.push((name.clone(), value));
        }
        out
    }
}
