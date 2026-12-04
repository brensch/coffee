//! Shot profiles: a list of phases, each with a pressure or flow target, a
//! transition, an optional limit and exit conditions.
//!
//! ```json
//! {
//!   "name": "Classic 9 bar",
//!   "temperature_c": 93,
//!   "phases": [
//!     { "name": "fill", "target": { "flow": 6.0 }, "limit": 2.0,
//!       "exit": [ { "pressure_above": 1.5 }, { "time_s": 10 } ] },
//!     { "name": "ramp", "target": { "pressure": 9.0 },
//!       "transition": { "curve": "ease_in_out", "over_s": 4 }, "exit": [ { "time_s": 4 } ] },
//!     { "name": "extract", "target": { "pressure": 9.0 }, "limit": 3.5 }
//!   ],
//!   "stop": { "weight_g": 36, "max_time_s": 60 }
//! }
//! ```
//!
//! `limit` means *max flow (ml/s)* on a pressure phase and *max pressure (bar)* on
//! a flow phase.

use alloc::string::String;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};

/// Highest pressure a profile may ask for (target, or limit on a flow phase). At the default
/// 11 bar over-pressure trip; the engine further clamps what it runs to 0.5 bar under the
/// configured `safety.max_pressure_bar`, so a profile can never drive the machine into the trip.
pub const MAX_PROFILE_PRESSURE_BAR: f32 = 11.0;
/// Phase indices travel as a u8 with 0xFF meaning "not brewing".
pub const MAX_PHASES: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Brew temperature; falls back to the engine config when absent.
    #[serde(default)]
    pub temperature_c: Option<f32>,
    pub phases: Vec<Phase>,
    #[serde(default)]
    pub stop: Stop,
    /// Expected mean puck resistance (bar per ml/s) for a well-dialled shot on
    /// this profile. Used for grind advice.
    #[serde(default)]
    pub target_resistance: Option<f32>,
    /// How fine this profile wants the coffee, relative to your normal espresso
    /// grind: 1.0 = normal, >1 finer, <1 coarser. Same scale as the emulator's
    /// `puck.grind` (a puck-resistance multiplier). None = not specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grind: Option<f32>,
    /// Who made it (imported community profiles keep their attribution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Pressure(f32),
    Flow(f32),
}

impl Target {
    pub fn value(self) -> f32 {
        match self {
            Target::Pressure(v) | Target::Flow(v) => v,
        }
    }
    pub fn same_kind(self, other: Target) -> bool {
        matches!(
            (self, other),
            (Target::Pressure(_), Target::Pressure(_)) | (Target::Flow(_), Target::Flow(_))
        )
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Curve {
    #[default]
    Instant,
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
}

impl Curve {
    /// Map progress 0..1 to eased progress 0..1.
    pub fn apply(self, x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        match self {
            Curve::Instant => 1.0,
            Curve::Linear => x,
            Curve::EaseIn => x * x,
            Curve::EaseOut => 1.0 - (1.0 - x) * (1.0 - x),
            Curve::EaseInOut => x * x * (3.0 - 2.0 * x),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Transition {
    pub curve: Curve,
    pub over_s: f32,
    /// Start the ramp from the *measured* value at phase entry instead of the
    /// previous phase's setpoint.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub adaptive: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Exit {
    TimeS(f32),
    PressureAbove(f32),
    PressureBelow(f32),
    FlowAbove(f32),
    FlowBelow(f32),
    WeightAbove(f32),
    PumpedAbove(f32),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Phase {
    pub name: String,
    pub target: Target,
    #[serde(default)]
    pub transition: Transition,
    #[serde(default)]
    pub limit: Option<f32>,
    /// Any one of these ends the phase. Empty = runs until the shot stops.
    #[serde(default)]
    pub exit: Vec<Exit>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Stop {
    /// Stop when the (latency-compensated) cup weight reaches this.
    pub weight_g: Option<f32>,
    pub max_time_s: Option<f32>,
    /// Stop after this much water has been pumped (ml): the fallback without a
    /// scale, and how Decent's volumetric profiles end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_ml: Option<f32>,
    /// Count `volume_ml` from the start of this phase (0-based), so
    /// preinfusion water doesn't count towards the cup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_from_phase: Option<u8>,
}

/// Inputs used to evaluate exit conditions.
#[derive(Clone, Copy, Debug, Default)]
pub struct Observed {
    pub phase_time_s: f32,
    pub pressure_bar: f32,
    pub flow_ml_s: f32,
    pub weight_g: Option<f32>,
    /// Water pumped since the phase started (ml).
    pub pumped_ml: f32,
}

impl Exit {
    pub fn met(self, o: &Observed) -> bool {
        match self {
            Exit::TimeS(t) => o.phase_time_s >= t,
            Exit::PressureAbove(p) => o.pressure_bar >= p,
            Exit::PressureBelow(p) => o.pressure_bar <= p,
            Exit::FlowAbove(f) => o.flow_ml_s >= f,
            Exit::FlowBelow(f) => o.flow_ml_s <= f,
            Exit::WeightAbove(w) => o.weight_g.is_some_and(|g| g >= w),
            Exit::PumpedAbove(v) => o.pumped_ml >= v,
        }
    }
}

impl Phase {
    /// Setpoint `t` seconds into the phase, starting from `start`.
    pub fn setpoint(&self, start: f32, t: f32) -> f32 {
        let end = self.target.value();
        let tr = self.transition;
        // (written so a NaN ramp time or start value falls back to the target, never NaN)
        if tr.curve == Curve::Instant || !(tr.over_s > 0.0) || !start.is_finite() {
            return end;
        }
        let v = start + (end - start) * tr.curve.apply(t / tr.over_s);
        if v.is_finite() { v } else { end }
    }
}

impl Profile {
    pub fn classic_9bar() -> Self {
        serde_default_profile()
    }

    pub const FLUSH_NAME: &'static str = "Flush";

    /// Warm-up / cleaning flush: steady flow through an empty basket.
    pub fn flush(seconds: f32) -> Self {
        use alloc::string::ToString;
        Profile {
            name: Self::FLUSH_NAME.to_string(),
            description: "Water through the empty portafilter".to_string(),
            temperature_c: None,
            phases: alloc::vec![Phase {
                name: "flush".to_string(),
                target: Target::Flow(6.0),
                transition: Transition::default(),
                limit: Some(3.0),
                exit: alloc::vec![Exit::TimeS(seconds)],
            }],
            stop: Stop {
                weight_g: None,
                max_time_s: Some(seconds + 1.0),
                volume_ml: None,
                volume_from_phase: None,
            },
            target_resistance: None,
            grind: None,
            author: None,
        }
    }

    /// Every number in a profile is range-checked and must be finite: profiles arrive from the
    /// API, flash and community imports, and a NaN or infinity would otherwise reach the pump loop
    /// (a NaN ramp time makes a NaN setpoint), the stop conditions (a NaN exit never fires) or
    /// grind advice (a zero target resistance divides by zero). Pressures stay at or under
    /// [`MAX_PROFILE_PRESSURE_BAR`]; the engine also clamps them under the configured trip.
    pub fn validate(&self) -> Result<(), &'static str> {
        fn r(v: f32, lo: f32, hi: f32) -> bool {
            v.is_finite() && v >= lo && v <= hi
        }
        /// Present values must be in range; absent is fine.
        fn ro(v: Option<f32>, lo: f32, hi: f32) -> bool {
            v.is_none_or(|v| r(v, lo, hi))
        }
        const P: f32 = MAX_PROFILE_PRESSURE_BAR;
        if !ro(self.temperature_c, 60.0, 105.0) {
            return Err("profile temperature out of range 60..105");
        }
        if self.phases.is_empty() {
            return Err("profile has no phases");
        }
        if self.phases.len() > MAX_PHASES {
            return Err("profile has more than 64 phases");
        }
        for p in &self.phases {
            let v = p.target.value();
            match p.target {
                Target::Pressure(_) if !r(v, 0.0, P) => {
                    return Err("pressure target out of range 0..11 bar");
                }
                Target::Flow(_) if !r(v, 0.0, 12.0) => {
                    return Err("flow target out of range 0..12 ml/s");
                }
                _ => {}
            }
            // `limit` is the max flow on a pressure phase and the max pressure on a flow phase
            let limit_ok = match p.target {
                Target::Pressure(_) => ro(p.limit, 0.0, 20.0),
                Target::Flow(_) => ro(p.limit, 0.0, P),
            };
            if !limit_ok {
                return Err("phase limit out of range (flow 0..20 ml/s, pressure 0..11 bar)");
            }
            if !r(p.transition.over_s, 0.0, 300.0) {
                return Err("phase transition over_s out of range 0..300 s");
            }
            for e in &p.exit {
                let ok = match *e {
                    Exit::TimeS(v) => r(v, 0.0, 600.0),
                    Exit::PressureAbove(v) | Exit::PressureBelow(v) => r(v, 0.0, 15.0),
                    Exit::FlowAbove(v) | Exit::FlowBelow(v) => r(v, 0.0, 20.0),
                    Exit::WeightAbove(v) => r(v, 0.0, 1000.0),
                    Exit::PumpedAbove(v) => r(v, 0.0, 2000.0),
                };
                if !ok {
                    return Err("phase exit condition out of range or not finite");
                }
            }
        }
        let s = &self.stop;
        let positive = |v: Option<f32>, hi: f32| v.is_none_or(|v| v.is_finite() && v > 0.0 && v <= hi);
        if !positive(s.weight_g, 1000.0) {
            return Err("stop.weight_g out of range 0..1000 g");
        }
        if !positive(s.max_time_s, 600.0) {
            return Err("stop.max_time_s out of range 0..600 s");
        }
        if !positive(s.volume_ml, 2000.0) {
            return Err("stop.volume_ml out of range 0..2000 ml");
        }
        if s.volume_from_phase.is_some_and(|i| i as usize >= self.phases.len()) {
            return Err("stop.volume_from_phase names a phase the profile doesn't have");
        }
        // grind advice takes the log of measured / target: zero, negative or non-finite never ends well
        if !self.target_resistance.is_none_or(|v| r(v, 0.01, 1000.0)) {
            return Err("target_resistance out of range 0.01..1000 bar per ml/s");
        }
        if !self.grind.is_none_or(|v| r(v, 0.05, 20.0)) {
            return Err("grind out of range 0.05..20");
        }
        Ok(())
    }
}

fn serde_default_profile() -> Profile {
    use alloc::string::ToString;
    use alloc::vec;
    Profile {
        name: "Classic 9 bar".to_string(),
        description: "Gentle fill, ramp to 9 bar, hold. Stops at 36 g.".to_string(),
        temperature_c: Some(93.0),
        phases: vec![
            Phase {
                name: "fill".to_string(),
                target: Target::Flow(6.0),
                transition: Transition::default(),
                limit: Some(2.0),
                exit: vec![Exit::PressureAbove(1.8), Exit::TimeS(12.0)],
            },
            Phase {
                name: "soak".to_string(),
                target: Target::Pressure(2.0),
                transition: Transition::default(),
                limit: Some(1.0),
                exit: vec![Exit::TimeS(4.0), Exit::WeightAbove(1.0)],
            },
            Phase {
                name: "ramp".to_string(),
                target: Target::Pressure(9.0),
                transition: Transition {
                    curve: Curve::EaseInOut,
                    over_s: 4.0,
                    adaptive: false,
                },
                limit: None,
                exit: vec![Exit::TimeS(4.0)],
            },
            Phase {
                name: "extract".to_string(),
                target: Target::Pressure(9.0),
                transition: Transition::default(),
                limit: Some(4.0),
                exit: vec![],
            },
        ],
        stop: Stop {
            weight_g: Some(36.0),
            max_time_s: Some(60.0),
            volume_ml: None,
            volume_from_phase: None,
        },
        target_resistance: None,
        grind: Some(1.0),
        author: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip_and_shape() {
        let p = Profile::classic_9bar();
        let s = serde_json::to_string(&p).unwrap();
        assert!(s.contains("\"flow\":6.0"));
        assert!(s.contains("\"pressure_above\":1.8"));
        let back: Profile = serde_json::from_str(&s).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn transition_curve() {
        let ph = Phase {
            name: "r".into(),
            target: Target::Pressure(9.0),
            transition: Transition {
                curve: Curve::Linear,
                over_s: 4.0,
                adaptive: false,
            },
            limit: None,
            exit: alloc::vec![],
        };
        assert_eq!(ph.setpoint(1.0, 0.0), 1.0);
        assert_eq!(ph.setpoint(1.0, 2.0), 5.0);
        assert_eq!(ph.setpoint(1.0, 10.0), 9.0);
        // a NaN ramp time or start value is the target, never NaN
        let mut nan = ph.clone();
        nan.transition.over_s = f32::NAN;
        assert_eq!(nan.setpoint(1.0, 2.0), 9.0);
        assert_eq!(ph.setpoint(f32::NAN, 2.0), 9.0);
    }

    #[test]
    fn validate_rejects_every_bad_number() {
        let ok = Profile::classic_9bar();
        ok.validate().unwrap();
        Profile::flush(10.0).validate().unwrap();
        let bad: &[(&str, fn(&mut Profile))] = &[
            ("target_resistance 0", |p| p.target_resistance = Some(0.0)),
            ("target_resistance -1", |p| p.target_resistance = Some(-1.0)),
            ("target_resistance NaN", |p| p.target_resistance = Some(f32::NAN)),
            ("target_resistance inf", |p| p.target_resistance = Some(f32::INFINITY)),
            ("grind 0", |p| p.grind = Some(0.0)),
            ("grind NaN", |p| p.grind = Some(f32::NAN)),
            ("pressure 12 (over the 11 bar trip)", |p| p.phases[2].target = Target::Pressure(12.0)),
            ("pressure NaN", |p| p.phases[2].target = Target::Pressure(f32::NAN)),
            ("flow-phase pressure limit 12", |p| p.phases[0].limit = Some(12.0)),
            ("flow limit NaN", |p| p.phases[3].limit = Some(f32::NAN)),
            ("over_s NaN", |p| p.phases[2].transition.over_s = f32::NAN),
            ("over_s -1", |p| p.phases[2].transition.over_s = -1.0),
            ("over_s inf", |p| p.phases[2].transition.over_s = f32::INFINITY),
            ("exit time NaN", |p| p.phases[0].exit[1] = Exit::TimeS(f32::NAN)),
            ("exit pressure inf", |p| p.phases[0].exit[0] = Exit::PressureAbove(f32::INFINITY)),
            ("exit weight -1", |p| p.phases[1].exit[1] = Exit::WeightAbove(-1.0)),
            ("stop weight 0", |p| p.stop.weight_g = Some(0.0)),
            ("stop weight NaN", |p| p.stop.weight_g = Some(f32::NAN)),
            ("stop max_time inf", |p| p.stop.max_time_s = Some(f32::INFINITY)),
            ("stop volume -5", |p| p.stop.volume_ml = Some(-5.0)),
            ("volume_from_phase 9", |p| p.stop.volume_from_phase = Some(9)),
        ];
        for (why, f) in bad {
            let mut p = ok.clone();
            f(&mut p);
            assert!(p.validate().is_err(), "accepted: {why}");
        }
    }
}
