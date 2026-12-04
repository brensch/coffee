//! The emulated world: physics plus the engine's last reported status.

use anyhow::{Result, bail};
use coffee_io::EngineStatus;
use coffee_physics::{Machine, Value as PValue};
use coffee_scenario::{Value, World};

pub struct Sim {
    pub m: Machine,
    pub status: EngineStatus,
    pub engine_connected: bool,
    pub timing: Timing,
}

/// Timing faults injected into the lockstep link, per the firmware contract: a late control
/// loop does not replay missed cycles. While the engine is stalled the physics keeps stepping
/// with the last ActuatorFrame latched and the engine receives nothing; the next SensorFrame it
/// gets carries the true (jumped, u32-wrapping) `cycle` and the true `t_us`.
#[derive(Clone, Debug, Default)]
pub struct Timing {
    /// Cycles left in the current stall.
    pub stall_left: u32,
    /// Periodic stalls: every `every_s` seconds, stall for `len_s` (0 = off).
    pub every_s: f64,
    pub len_s: f64,
    pub next_periodic_t: f64,
    /// Random stalls: probability per cycle, and the longest (uniform 1..=max cycles).
    pub jitter_prob: f64,
    pub jitter_max_cycles: u32,
    /// A requested warm restart of the engine process, with its boot time (s, outputs off).
    pub restart: Option<f64>,
    /// Added to the cycle counter the engine sees (to exercise u32 wrap-around).
    pub cycle_offset: u32,
    pub missed_cycles: u64,
    pub stalls: u64,
    pub restarts: u64,
    pub booting_left: u32,
}

pub const ENGINE_SIGNALS: &[(&str, &str)] = &[
    ("engine.state", "enum"),
    ("engine.faults", "bitmask"),
    ("engine.phase", "index"),
    ("engine.temp", "C"),
    ("engine.setpoint", "C"),
    ("engine.pressure", "bar"),
    ("engine.target_pressure", "bar"),
    ("engine.flow", "ml/s"),
    ("engine.target_flow", "ml/s"),
    ("engine.weight", "g"),
    ("engine.shot_time", "s"),
    ("engine.heater_duty", "0..1"),
    ("engine.pump_duty", "0..1"),
    ("engine.water", "C"),
    ("engine.heat_soak", "0..1"),
    ("engine.group", "C"),
    ("engine.connected", "bool"),
    ("engine.stalled", "bool (the link is withholding frames: a stall or a reboot)"),
    ("engine.missed_cycles", "count (cycles the engine never saw)"),
    ("engine.stalls", "count"),
    ("engine.restarts", "count"),
];

/// Timing-fault knobs (`set engine.x = v`; `stall engine` and `restart engine` are sugar).
pub const ENGINE_KNOBS: &[(&str, &str)] = &[
    ("engine.stall_s", "stall the engine this long now (latched actuators)"),
    ("engine.stall_cycles", "stall the engine this many mains cycles now"),
    ("engine.stall_every", "s between periodic stalls (0 = off)"),
    ("engine.stall_len", "s, length of each periodic stall"),
    ("engine.jitter", "probability per cycle of a random stall"),
    ("engine.jitter_max_cycles", "longest random stall, cycles (default 6)"),
    ("engine.restart", "warm-restart the engine process now; value = boot time, s"),
    ("engine.cycle_offset", "added to the cycle number the engine sees (u32 wrap tests)"),
];

impl Sim {
    pub fn new(m: Machine) -> Self {
        Self {
            m,
            status: EngineStatus::default(),
            engine_connected: false,
            timing: Timing {
                jitter_max_cycles: 6,
                ..Default::default()
            },
        }
    }

    pub fn all_signals() -> Vec<(&'static str, &'static str)> {
        Machine::SIGNALS
            .iter()
            .chain(ENGINE_SIGNALS.iter())
            .copied()
            .collect()
    }

    fn engine_signal(&self, name: &str) -> Option<f64> {
        let s = &self.status;
        Some(match name {
            "engine.state" => s.state as u8 as f64,
            "engine.faults" => s.faults as f64,
            "engine.phase" => s.phase as f64,
            "engine.temp" => s.temp_c as f64,
            "engine.setpoint" => s.setpoint_c as f64,
            "engine.pressure" => s.pressure_bar as f64,
            "engine.target_pressure" => s.target_pressure_bar as f64,
            "engine.flow" => s.flow_ml_s as f64,
            "engine.target_flow" => s.target_flow_ml_s as f64,
            "engine.weight" => s.weight_g as f64,
            "engine.shot_time" => s.shot_time_s as f64,
            "engine.heater_duty" => s.heater_duty as f64,
            "engine.pump_duty" => s.pump_duty as f64,
            "engine.water" => s.water_c as f64,
            "engine.heat_soak" => s.heat_soak as f64,
            "engine.group" => s.group_c as f64,
            "engine.connected" => self.engine_connected as u8 as f64,
            "engine.stalled" => {
                (self.timing.stall_left > 0 || self.timing.booting_left > 0) as u8 as f64
            }
            "engine.missed_cycles" => self.timing.missed_cycles as f64,
            "engine.stalls" => self.timing.stalls as f64,
            "engine.restarts" => self.timing.restarts as f64,
            "engine.stall_every" => self.timing.every_s,
            "engine.stall_len" => self.timing.len_s,
            "engine.jitter" => self.timing.jitter_prob,
            _ => return None,
        })
    }
}

impl Sim {
    fn set_timing(&mut self, path: &str, v: &Value) -> Result<()> {
        let x = match v {
            Value::Num(n) => *n,
            Value::Word(w) => bail!("`{path}` takes a number, got `{w}`"),
        };
        if !x.is_finite() || x < 0.0 {
            bail!("`{path}` must be >= 0");
        }
        let hz = self.m.cfg.mains.frequency_hz;
        let t = &mut self.timing;
        let cycles = |s: f64| (s * hz).round().max(1.0) as u32;
        match path {
            "engine.stall_s" => {
                t.stall_left = t.stall_left.max(cycles(x));
                t.stalls += 1;
            }
            "engine.stall_cycles" => {
                t.stall_left = t.stall_left.max(x.round().max(1.0) as u32);
                t.stalls += 1;
            }
            "engine.stall_every" => {
                t.every_s = x;
                t.next_periodic_t = self.m.t + x;
            }
            "engine.stall_len" => t.len_s = x,
            "engine.jitter" => t.jitter_prob = x.min(1.0),
            "engine.jitter_max_cycles" => t.jitter_max_cycles = (x.round() as u32).max(1),
            "engine.restart" => t.restart = Some(x),
            "engine.cycle_offset" => t.cycle_offset = x as u32,
            _ => bail!("unknown engine knob `{path}` (see `coffee-emu signals`)"),
        }
        Ok(())
    }
}

impl World for Sim {
    fn get(&self, name: &str) -> Option<f64> {
        self.m
            .signal(name)
            .or_else(|| self.engine_signal(name))
            .or_else(|| self.m.get_param(name))
    }
    fn set(&mut self, path: &str, v: &Value) -> Result<()> {
        if path.starts_with("engine.") {
            return self.set_timing(path, v);
        }
        let pv = match v {
            Value::Num(n) => PValue::Num(*n),
            Value::Word(w) => PValue::Word(w.clone()),
        };
        self.m.set(path, &pv)
    }
}
