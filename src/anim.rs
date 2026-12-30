//! YSM animation files (Bedrock animation JSON) as `geckolib3` reads them: keyframes in
//! seconds, sampled in ticks with linear/step easing and Molang values.
use crate::molang::{self, Program, Vars};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopKind {
    Loop,
    PlayOnce,
    Hold,
}

#[derive(Clone, Debug)]
pub enum ValueSource {
    Const(f64),
    Expr(Program),
    Bytecode(crate::semaweave::Program),
}

impl ValueSource {
    fn eval(&self, vars: &mut Vars<'_>) -> f64 {
        match self {
            Self::Const(value) => *value,
            Self::Expr(program) => program.eval(vars),
            Self::Bytecode(program) => program.eval(vars),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Easing {
    Linear,
    Step,
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub length: f64,
    pub easing: Easing,
    pub easing_args: Vec<f64>,
    pub start: [ValueSource; 3],
    pub end: [ValueSource; 3],
}

#[derive(Clone, Debug, Default)]
pub struct Channel {
    frames: Vec<Frame>,
    pub total: f64,
    // Only long channels need an index. End times are accumulated in the
    // same order as the former linear sampler, preserving f64 rounding.
    ends: Box<[f64]>,
}

impl Channel {
    pub(crate) fn new(frames: Vec<Frame>, total: f64) -> Self {
        let mut ends = Vec::new();
        if frames.len() >= 16 {
            ends.reserve_exact(frames.len());
            let mut cursor = 0.0;
            for frame in &frames {
                if !frame.length.is_finite() || frame.length < 0.0 {
                    ends.clear();
                    break;
                }
                cursor += frame.length;
                if !cursor.is_finite() {
                    ends.clear();
                    break;
                }
                ends.push(cursor);
            }
        }
        Self { frames, total, ends: ends.into_boxed_slice() }
    }

    fn locate_linear(&self, tick: f64) -> (usize, f64) {
        let mut cursor = 0.0;
        for (index, frame) in self.frames.iter().enumerate() {
            let next = cursor + frame.length;
            if next > tick {
                return (index, tick - cursor);
            }
            cursor = next;
        }
        let last = self.frames.len() - 1;
        (last, self.frames[last].length)
    }

    fn locate(&self, tick: f64) -> (usize, f64) {
        if self.ends.is_empty() {
            return self.locate_linear(tick);
        }
        // Strictly greater, not >=: duplicate/zero length keyframes at the
        // exact boundary have always been skipped by the linear sampler.
        let index = self.ends.partition_point(|end| !(*end > tick));
        if index >= self.frames.len() {
            let last = self.frames.len() - 1;
            (last, self.frames[last].length)
        } else {
            let start = if index == 0 { 0.0 } else { self.ends[index - 1] };
            (index, tick - start)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Samples the channel at `tick`; rotations are converted from degrees to radians with
    /// YSM's sign convention (`-x, -y, z`).
    pub fn sample(&self, tick: f64, rotation: bool, vars: &mut Vars<'_>) -> [f32; 3] {
        if self.frames.is_empty() {
            return [0.0; 3];
        }
        let (chosen, local) = self.locate(tick);
        let frame = &self.frames[chosen];
        let progress = if local >= frame.length || frame.length <= 0.0 {
            1.0
        } else {
            let t = local / frame.length;
            match frame.easing {
                Easing::Linear => t,
                Easing::Step => {
                    let steps = frame
                        .easing_args
                        .first()
                        .copied()
                        .unwrap_or(2.0)
                        .max(1.0);
                    ((t * steps).floor() / steps).clamp(0.0, 1.0)
                }
            }
        };
        let mut out = [0.0f32; 3];
        for axis in 0..3 {
            let start = frame.start[axis].eval(vars);
            let end = frame.end[axis].eval(vars);
            let value = if progress >= 1.0 {
                end
            } else {
                start + (end - start) * progress
            };
            out[axis] = if rotation {
                let degrees = value;
                let radians = degrees.to_radians();
                match axis {
                    0 | 1 => -radians,
                    _ => radians,
                }
            } else {
                value
            } as f32;
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct BoneAnim {
    pub bone: String,
    pub rotation: Channel,
    pub position: Channel,
    pub scale: Channel,
}

#[derive(Clone, Debug)]
pub struct Animation {
    pub name: String,
    /// `(tick, effect name)` cues from Bedrock `sound_effects` / `particle_effects`.
    pub sound_effects: Vec<(f64, String)>,
    pub particle_effects: Vec<(f64, String)>,
    /// Molang statements fired at local ticks from Bedrock `timeline`.
    pub timeline: Vec<(f64, Vec<String>)>,
    pub length: f64,
    pub looping: bool,
    pub hold: bool,
    pub bones: Vec<BoneAnim>,
}

#[derive(Clone, Debug, Default)]
pub struct AnimFile {
    pub animations: HashMap<String, Animation>,
}

impl AnimFile {
    pub fn get(&self, name: &str) -> Option<&Animation> {
        self.animations.get(name)
    }
}

fn parse_loop(value: Option<&Value>) -> LoopKind {
    let Some(value) = value else {
        return LoopKind::PlayOnce;
    };
    if let Some(flag) = value.as_bool() {
        return if flag {
            LoopKind::Loop
        } else {
            LoopKind::PlayOnce
        };
    }
    if let Some(text) = value.as_str() {
        match text.to_ascii_lowercase().as_str() {
            "true" => return LoopKind::Loop,
            "false" => return LoopKind::PlayOnce,
            "hold_on_last_frame" => return LoopKind::Hold,
            "loop" => return LoopKind::Loop,
            _ => {}
        }
    }
    LoopKind::PlayOnce
}

fn parse_value(element: &Value) -> ValueSource {
    match element {
        Value::Number(number) => ValueSource::Const(number.as_f64().unwrap_or(0.0)),
        Value::String(text) => {
            if let Ok(value) = text.trim().parse::<f64>() {
                ValueSource::Const(value)
            } else {
                match molang::parse(text) {
                    Ok(program) => ValueSource::Expr(program),
                    Err(_) => ValueSource::Const(0.0),
                }
            }
        }
        _ => ValueSource::Const(0.0),
    }
}

fn vector(value: &Value) -> Option<[ValueSource; 3]> {
    // Bedrock accepts a scalar constant/expression as a uniform vector.
    // Without this path a scalar scale=0 silently lost the hide animation.
    if value.is_number() || value.is_string() {
        let v=parse_value(value);
        return Some([v.clone(),v.clone(),v]);
    }
    let array = if let Some(items) = value.as_array() {
        items
    } else if let Some(items) = value.get("vector").and_then(Value::as_array) {
        items
    } else {
        return None;
    };
    Some([
        parse_value(array.first().unwrap_or(&Value::Null)),
        parse_value(array.get(1).unwrap_or(&Value::Null)),
        parse_value(array.get(2).unwrap_or(&Value::Null)),
    ])
}

/// The keyframe object of one bone channel (`rotation`/`position`/`scale`): time (seconds)
/// strings in order, with optional `post`, `easing` and `easingArgs`.
fn parse_channel(holder: &Value, key: &str) -> Channel {
    let Some(raw) = holder.get(key) else {
        return Channel::default();
    };
    if raw.is_null() {
        return Channel::default();
    }
    let mut entries: Vec<(f64, &Value)> = Vec::new();
    if let Some(array) = raw.as_array() {
        // A single value at time 0.
        entries.push((0.0, raw));
        let _ = array;
    } else if raw.is_object() {
        if let Some(object) = raw.as_object() {
            for (time_key, value) in object {
                if time_key == "easing" || time_key == "easingArgs" {
                    continue;
                }
                let Ok(time) = time_key.parse::<f64>() else {
                    continue;
                };
                entries.push((time, value));
            }
        }
    } else if let Some(number) = raw.as_f64() {
        // A bare number: all three axes at time 0.
        entries.push((0.0, raw));
        let _ = number;
    } else if let Some(text) = raw.as_str() {
        entries.push((0.0, raw));
        let _ = text;
    }
    entries.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if entries.is_empty() {
        return Channel::default();
    }
    let mut frames = Vec::new();
    let mut previous_time = 0.0;
    let mut previous: Option<[ValueSource; 3]> = None;
    for (time, raw_value) in entries {
        let (value_element, easing, easing_args) = if raw_value.is_object() {
            let post = raw_value.get("post").unwrap_or(raw_value);
            let easing = match raw_value.get("easing").and_then(Value::as_str) {
                Some("step") => Easing::Step,
                _ => Easing::Linear,
            };
            let args = raw_value
                .get("easingArgs")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            (post, easing, args)
        } else {
            (raw_value, Easing::Linear, Vec::new())
        };
        let Some(current) = vector(value_element) else {
            continue;
        };
        let length = ((time - previous_time) * 20.0).max(0.0);
        previous_time = time;
        let start = match &previous {
            Some(prev) => [prev[0].clone(), prev[1].clone(), prev[2].clone()],
            None => [current[0].clone(), current[1].clone(), current[2].clone()],
        };
        frames.push(Frame {
            length,
            easing,
            easing_args,
            start,
            end: current.clone(),
        });
        previous = Some(current);
    }
    let total: f64 = frames.iter().map(|frame| frame.length).sum();
    Channel::new(frames, total)
}

fn parse_bones(holder: &Value) -> Vec<BoneAnim> {
    let Some(bones) = holder.get("bones").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, bone) in bones {
        if !bone.is_object() {
            continue;
        }
        out.push(BoneAnim {
            bone: name.clone(),
            rotation: parse_channel(bone, "rotation"),
            position: parse_channel(bone, "position"),
            scale: parse_channel(bone, "scale"),
        });
    }
    out
}

/// Bedrock `timeline`: `{ "<seconds>": "expr;" | ["expr;", ...] }`.
fn parse_timeline(holder: &Value) -> Vec<(f64, Vec<String>)> {
    let Some(map) = holder.get("timeline").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out: Vec<(f64, Vec<String>)> = Vec::new();
    for (time_key, value) in map {
        let Ok(seconds) = time_key.parse::<f64>() else {
            continue;
        };
        let mut events = Vec::new();
        match value {
            Value::String(text) if !text.trim().is_empty() => events.push(text.clone()),
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.as_str() {
                        if !text.trim().is_empty() {
                            events.push(text.to_owned());
                        }
                    }
                }
            }
            Value::Object(script) => {
                for key in ["pre", "post"] {
                    if let Some(text) = script.get(key).and_then(Value::as_str) {
                        if !text.trim().is_empty() {
                            events.push(text.to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
        if !events.is_empty() {
            out.push((seconds * 20.0, events));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

/// Parses an animation JSON (`main.animation.json`).
pub fn parse(json: &str) -> Result<AnimFile, String> {
    let root: Value = serde_json::from_str(&crate::geo::strip_json_comments(json))
        .map_err(|e| format!("animation JSON: {e}"))?;
    let Some(animations) = root.get("animations").and_then(Value::as_object) else {
        return Ok(AnimFile::default());
    };
    let mut file = AnimFile::default();
    for (name, holder) in animations {
        if !holder.is_object() {
            continue;
        }
        let bones = parse_bones(holder);
        let timeline = parse_timeline(holder);
        let declared = holder
            .get("animation_length")
            .and_then(Value::as_f64)
            .map(|seconds| seconds * 20.0);
        let length = match declared {
            Some(value) => value,
            None => {
                let longest = bones
                    .iter()
                    .map(|bone| {
                        bone.rotation
                            .total
                            .max(bone.position.total)
                            .max(bone.scale.total)
                    })
                    .chain(timeline.iter().map(|(at, _)| *at))
                    .fold(0.0f64, f64::max);
                if longest <= 0.0 { 1.0e9 } else { longest }
            }
        };
        let loop_kind = parse_loop(holder.get("loop"));
        let cues = |key: &str| -> Vec<(f64, String)> {
            let Some(map) = holder.get(key).and_then(Value::as_object) else {
                return Vec::new();
            };
            let mut out: Vec<(f64, String)> = map
                .iter()
                .filter_map(|(tick, value)| {
                    let tick = tick.parse::<f64>().ok()?;
                    let effect = value.get("effect").and_then(Value::as_str)?;
                    Some((tick, effect.to_owned()))
                })
                .collect();
            out.sort_by(|a, b| a.0.total_cmp(&b.0));
            out
        };
        file.animations.insert(
            name.clone(),
            Animation {
                name: name.clone(),
                sound_effects: cues("sound_effects"),
                particle_effects: cues("particle_effects"),
                timeline,
                length,
                looping: loop_kind == LoopKind::Loop,
                hold: loop_kind == LoopKind::Hold,
                bones,
            },
        );
    }
    Ok(file)
}

#[test]fn scalar_bedrock_channel_is_uniform_including_zero_scale(){
 let f=parse(r#"{"animations":{"hide":{"bones":{"Hat":{"scale":0}}},"turn":{"bones":{"Hat":{"rotation":"2+3"}}}}}"#).unwrap();
 let mut vars=Vars::new(&[]);
 assert_eq!(f.get("hide").unwrap().bones[0].scale.sample(0.,false,&mut vars),[0.;3]);
 let value=f.get("turn").unwrap().bones[0].rotation.sample(0.,true,&mut vars);
 assert!((value[0]+5f32.to_radians()).abs()<1e-6);
 assert!((value[1]+5f32.to_radians()).abs()<1e-6);
 assert!((value[2]-5f32.to_radians()).abs()<1e-6);
}


#[test]
fn long_keyframe_index_preserves_every_boundary_and_sample() {
    let frames: Vec<_> = (0..513).map(|i| Frame {
        length: if i % 7 == 0 { 0.0 } else { (i % 13 + 1) as f64 * 0.17 },
        easing: if i % 3 == 0 { Easing::Step } else { Easing::Linear },
        easing_args: vec![3.0],
        start: std::array::from_fn(|axis| ValueSource::Const((i + axis) as f64)),
        end: std::array::from_fn(|axis| ValueSource::Const((i + axis + 1) as f64)),
    }).collect();
    let total = frames.iter().map(|f| f.length).sum();
    let indexed = Channel::new(frames.clone(), total);
    assert_eq!(indexed.ends.len(), frames.len());
    let linear = Channel { frames, total, ends: Box::new([]) };
    let mut ticks = vec![-1.0, 0.0, indexed.total + 1.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN];
    for &end in indexed.ends.iter() {
        ticks.extend([end-1e-9, end, end+1e-9]);
    }
    let mut a = Vars::new(&[]);
    let mut b = Vars::new(&[]);
    for tick in ticks {
        let (ia, la) = indexed.locate(tick);
        let (ib, lb) = linear.locate(tick);
        assert_eq!((ia, la.to_bits()), (ib, lb.to_bits()), "{tick}");
        for rotation in [false, true] {
            assert_eq!(
                indexed.sample(tick, rotation, &mut a).map(f32::to_bits),
                linear.sample(tick, rotation, &mut b).map(f32::to_bits),
                "{tick}",
            );
        }
    }
}

#[test]
fn long_keyframe_index_falls_back_for_invalid_lengths() {
    let make = |i| Frame { length: if i==3 { f64::INFINITY } else { 1.0 },
        easing: Easing::Linear, easing_args: vec![],
        start: std::array::from_fn(|_| ValueSource::Const(0.0)),
        end: std::array::from_fn(|_| ValueSource::Const(1.0)) };
    let channel = Channel::new((0..20).map(make).collect(), f64::INFINITY);
    assert!(channel.ends.is_empty());
    assert_eq!(channel.locate(5.0), channel.locate_linear(5.0));
}
