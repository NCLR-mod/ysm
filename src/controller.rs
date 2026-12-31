//! Bedrock animation controllers (`controller/*.animation_controllers.json`):
//! a state machine whose transitions are Molang conditions. The controller
//! picks which animation plays; `render::choose` falls back to its fixed
//! priority order when a model has no controller.

use serde_json::Value;

use crate::molang::{self, Vars};

#[derive(Clone, Debug)]
pub struct Transition {
    pub to: String,
    pub condition: String,
    program: Option<molang::Program>,
}

impl Transition {
    /// Builds a transition and compiles its Molang condition once.
    pub fn build(to: String, condition: String) -> Self {
        let program = compile_condition(&condition);
        Self {
            to,
            condition,
            program,
        }
    }
}

/// One animation entry in a controller state. Bedrock allows either a plain
/// name or a map whose key is the animation and whose value is a Molang
/// condition (YSM models use `{"atk_idle": "ctrl.idle"}` heavily).
#[derive(Clone, Debug, Default)]
pub struct StateAnimation {
    pub name: String,
    pub condition: String,
    program: Option<molang::Program>,
}

impl StateAnimation {
    pub fn build(name: String, condition: Option<String>) -> Self {
        let condition = condition.unwrap_or_default();
        let program = if condition.trim().is_empty() {
            None
        } else {
            compile_condition(&condition)
        };
        Self {
            name,
            condition,
            program,
        }
    }

    pub fn active(&self, vars: &mut Vars<'_>) -> bool {
        if let Some(program) = &self.program {
            return program.eval(vars) != 0.0;
        }
        if self.condition.trim().is_empty() {
            return true;
        }
        molang::parse_cached(&normalize_condition(&self.condition))
            .is_ok_and(|p| p.eval(vars) != 0.0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub name: String,
    pub animations: Vec<StateAnimation>,
    pub transitions: Vec<Transition>,
    pub blend_transition: f64,
    pub on_entry: Vec<String>,
    pub on_exit: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Controller {
    pub name: String,
    pub initial_state: String,
    pub states: Vec<State>,
}

#[derive(Clone, Debug, Default)]
pub struct ControllerFile {
    pub controllers: Vec<Controller>,
}

/// Normalises the short Molang aliases controllers use (`q.`, `v.`, `c.`)
/// into the names `molang` resolves against `Vars`.
fn normalize_condition(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    for token in expr.split_inclusive(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.') {
        let trimmed = token.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.');
        let tail = &token[trimmed.len()..];
        let mapped = match trimmed {
            s if s.starts_with("q.") => format!("query.{}", &s[2..]),
            s if s.starts_with("v.") => format!("variable.{}", &s[2..]),
            s if s.starts_with("c.") => format!("ctrl.{}", &s[2..]),
            other => other.to_owned(),
        };
        out.push_str(&mapped);
        out.push_str(tail);
    }
    out
}

fn compile_condition(expr: &str) -> Option<molang::Program> {
    let normalized = normalize_condition(expr);
    molang::parse_cached(&normalized).ok()
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|item| match item {
                    Value::String(text) if !text.is_empty() => Some(text.clone()),
                    Value::Object(map) => map
                        .get("name")
                        .or_else(|| map.get("animation"))
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn state_animations(value: Option<&Value>) -> Vec<StateAnimation> {
    let Some(list) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in list {
        match item {
            Value::String(text) if !text.is_empty() => {
                out.push(StateAnimation::build(text.clone(), None));
            }
            Value::Object(map) => {
                if let Some(name) = map
                    .get("name")
                    .or_else(|| map.get("animation"))
                    .and_then(Value::as_str)
                {
                    if !name.is_empty() {
                        let condition = map
                            .get("condition")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        out.push(StateAnimation::build(name.to_owned(), condition));
                        continue;
                    }
                }
                for (name, condition) in map {
                    if name.is_empty() {
                        continue;
                    }
                    let condition = match condition {
                        Value::String(text) => Some(text.clone()),
                        Value::Bool(true) => None,
                        Value::Bool(false) => continue,
                        _ => continue,
                    };
                    out.push(StateAnimation::build(name.clone(), condition));
                }
            }
            _ => {}
        }
    }
    out
}

impl ControllerFile {
    pub fn parse(json: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(&crate::geo::strip_json_comments(json))
            .map_err(|e| format!("controller JSON: {e}"))?;
        let Some(map) = root.get("animation_controllers").and_then(Value::as_object) else {
            return Ok(Self::default());
        };
        let mut controllers = Vec::new();
        for (name, holder) in map {
            let Some(states) = holder.get("states").and_then(Value::as_object) else {
                continue;
            };
            let mut list = Vec::new();
            for (state_name, state) in states {
                let mut transitions = Vec::new();
                if let Some(array) = state.get("transitions").and_then(Value::as_array) {
                    for entry in array {
                        let Some(obj) = entry.as_object() else { continue };
                        for (to, condition) in obj {
                            let Some(cond) = condition.as_str() else { continue };
                            transitions.push(Transition::build(to.clone(), cond.to_owned()));
                        }
                    }
                }
                list.push(State {
                    name: state_name.clone(),
                    animations: state_animations(state.get("animations")),
                    transitions,
                    blend_transition: state
                        .get("blend_transition")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    on_entry: strings(state.get("on_entry")),
                    on_exit: strings(state.get("on_exit")),
                });
            }
            let initial_state = holder
                .get("initial_state")
                .and_then(Value::as_str)
                .filter(|name| list.iter().any(|state| state.name == *name))
                .map(str::to_owned)
                .or_else(|| list.first().map(|s| s.name.clone()))
                .unwrap_or_else(|| "default".into());
            controllers.push(Controller {
                name: name.clone(),
                initial_state,
                states: list,
            });
        }
        Ok(Self { controllers })
    }

    pub fn get(&self, name: &str) -> Option<&Controller> {
        self.controllers.iter().find(|c| c.name == name)
    }
}

/// The running state of one controller for one player.
#[derive(Clone, Debug)]
pub struct Runtime {
    pub controller: String,
    pub state: String,
    pub entered: f64,
}

impl Runtime {
    pub fn new(controller: &Controller, now: f64) -> Self {
        Self {
            controller: controller.name.clone(),
            state: controller.initial_state.clone(),
            entered: now,
        }
    }

    /// Evaluates transitions in declaration order and returns the chosen
    /// animation names, with their blend weight if a transition is blending.
    pub fn update(
        &mut self,
        file: &ControllerFile,
        vars: &mut Vars<'_>,
        now: f64,
        playing_extra: bool,
    ) -> (Vec<String>, f64) {
        let Some(controller) = file.get(&self.controller) else {
            return (Vec::new(), 0.0);
        };
        vars.set("ctrl.playing_extra_animation", f64::from(playing_extra));
        for _ in 0..8 {
            let Some(state) = controller.states.iter().find(|s| s.name == self.state) else {
                break;
            };
            let mut next = None;
            for transition in &state.transitions {
                let true_ = transition.program.as_ref().is_some_and(|p| p.eval(vars) != 0.0)
                    || transition.program.is_none()
                        && molang::parse_cached(&normalize_condition(&transition.condition))
                            .is_ok_and(|p| p.eval(vars) != 0.0);
                if true_ {
                    next = Some(&transition.to);
                    break;
                }
            }
            let Some(target) = next else {
                return (active_names(state, vars), 0.0);
            };
            let Some(next_state) = controller.states.iter().find(|s| s.name == *target) else {
                return (active_names(state, vars), 0.0);
            };
            for line in &state.on_exit {
                let _ = molang::parse_cached(&normalize_condition(line)).map(|p| p.eval(vars));
            }
            for line in &next_state.on_entry {
                let _ = molang::parse_cached(&normalize_condition(line)).map(|p| p.eval(vars));
            }
            let blend = if next_state.blend_transition > 0.0 {
                next_state.blend_transition
            } else {
                state.blend_transition
            };
            self.state = next_state.name.clone();
            self.entered = now;
            // A controller transitions at most once per tick. Chaining several
            // transitions in one update made 千咲's combo states (atk1_1start →
            // atk2_1 → atk3_1, all blend 0 and all guarded by v.swing_sword)
            // race through in a single frame.
            return (active_names(next_state, vars), blend.clamp(0.0, 1.0));
        }
        (Vec::new(), 0.0)
    }
}

fn active_names(state: &State, vars: &mut Vars<'_>) -> Vec<String> {
    state
        .animations
        .iter()
        .filter(|animation| animation.active(vars))
        .map(|animation| animation.name.clone())
        .collect()
}
