//! The engine state machine. See the crate docs for the timing contract.

use crate::config::{EngineConfig, PowerSwitch};
use crate::control::{Lpf, Pid, SigmaDelta};
use crate::profile::{Observed, Profile, Target};
use crate::pump;
use crate::sensors::{self, PressureReading, TcReading};
use coffee_io::{ActuatorFrame, EngineState, EngineStatus, SensorFrame, fault, input};

/// Water specific heat, J/(g K).
const CP_WATER: f32 = 4.186;

/// Faults that stay active until [`Command::ClearFaults`] (or a reboot), even
/// after the condition that caused them goes away.
const LATCHING: u16 = fault::OVER_TEMP
    | fault::TEMP_RUNAWAY
    | fault::HEATER_INEFFECTIVE
    | fault::TEMP_IMPLAUSIBLE
    | fault::NO_WATER
    // a swapped plug never fixes itself, and a reversed reading goes "good" again as the boiler
    // cools back towards the board, which would heat it again: latch until cleared
    | fault::PROBE_REVERSED
    // the triac stays shorted: the fault must stay until the machine has been unplugged
    | fault::PUMP_STUCK_ON
    // the outputs ran unsupervised for a while: someone should look before it heats again
    | fault::CONTROL_STALL;

/// Latches that guard the heater itself. [`Command::ClearFaults`] clears them only while the
/// machine is in Standby (heater off): clearing one is then a deliberate off / clear / on, and
/// each retry is bounded because the energy-balance window keeps its evidence (it slides, and
/// isn't reset by a clear), so a still-stuck probe re-latches HEATER_INEFFECTIVE after ~25 s of
/// heat instead of a fresh 2-4 minutes. A shorted SSR re-latches TEMP_RUNAWAY as soon as the
/// boiler warms with the heater off again.
const HEATER_LATCHES: u16 = fault::HEATER_INEFFECTIVE | fault::TEMP_RUNAWAY;

/// A gap between frames longer than this (the control loop stalled) is [`fault::CONTROL_STALL`]:
/// the heater may have sat latched on, unsupervised, for that long.
pub const MAX_TICK_GAP_S: f32 = 0.5;

/// Samples in the heater energy-balance window (it slides by `heater_ineffective_s / (N - 1)`).
const HEATER_RING: usize = 25;

/// Requests from the UI / API (front-panel switches arrive in the sensor frame).
#[derive(Clone, Debug)]
pub enum Command {
    StartBrew,
    /// Run water through the (empty) portafilter for this long: warms it up,
    /// no weight stop, not a shot.
    Flush(f32),
    StopBrew,
    SetProfile(Profile),
    SetBrewTemp(f32),
    SetSteamTemp(f32),
    SetConfig(EngineConfig),
    ClearFaults,
    /// Leave Standby and heat (v50). The API's equivalent of the power switch.
    Wake,
    /// Go to Standby: heater, pump and valve off. Ends a shot in progress.
    Standby,
}

/// Why a brew ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrewEnd {
    ProfileComplete,
    TargetWeight,
    MaxTime,
    UserStop,
    Fault,
}

/// Summary of the last finished shot, used for history and grind advice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotSummary {
    pub duration_s: f32,
    pub weight_g: Option<f32>,
    pub pumped_ml: f32,
    pub end: BrewEnd,
    /// Mean hydraulic resistance (bar per ml/s) while pressure > 3 bar.
    /// Higher = finer grind / tighter puck. None if pressure never got there.
    pub mean_resistance: Option<f32>,
    pub peak_pressure_bar: f32,
}

#[derive(Clone, Debug)]
struct Brew {
    start_t: f64,
    phase: usize,
    phase_start_t: f64,
    phase_start_value: f32,
    phase_start_pumped: f32,
    /// Pumped volume when the volume-stop counting phase began.
    volume_base: Option<f32>,
    last_setpoint: f32,
    pumped_ml: f32,
    tare_g: Option<f32>,
    resistance_sum: f32,
    resistance_n: u32,
    peak_pressure: f32,
    started_by_switch: bool,
    ended: Option<(BrewEnd, f64)>,
}

pub struct Engine {
    pub cfg: EngineConfig,
    pub profile: Profile,
    state: EngineState,
    faults: u16,
    t: f64,
    /// Time of the first frame (power-on), for the pressure self-zero window.
    boot_t: Option<f64>,

    // temperature
    temp: Lpf,
    temp_rate: Lpf,
    temp_prev: Option<f32>,
    /// Time of the last thermocouple conversion the engine used (the ADC converts at 3.75 SPS,
    /// so the temperature filter and rate run on conversions, not ticks).
    tc_last_t: Option<f64>,
    /// Last in-range cold-junction reading, deg C, and when it arrived.
    cj: Option<(f32, f64)>,
    probe_bad_since: Option<f64>,
    /// The last three valid conversions (newest last), for the median-of-3.
    tc_recent: [Option<f32>; 3],
    /// Time between the last two conversions (s): the median's delay, compensated like the probe lag.
    tc_period: f32,
    rejected_since: Option<f64>,

    // pressure
    pressure_ctl: Lpf,
    pressure_disp: Lpf,
    /// Slower pressure for exit conditions and safety (vibratory pumps ripple).
    pressure_slow: Lpf,
    pressure_bad_since: Option<f64>,
    over_pressure_since: Option<f64>,
    /// Accepted power-on self-zero (nominal bar at atmospheric). None: the
    /// install calibration `pressure_sensor.zero_offset_bar` applies.
    self_zero: Option<f32>,
    /// Self-zero accumulator (sum of nominal bar, samples); None once decided.
    auto_zero: Option<(f32, u32)>,

    // pump / flow
    stroke_frac: Lpf,
    /// The stroke decision now being executed by the hardware (last tick's output).
    pump_on: bool,
    /// When the engine last commanded a stroke, and whether it holds the valve open.
    last_stroke_t: f64,
    valve_on: bool,
    /// Slow pressure sampled every 0.25 s over the last second (oldest first), for the
    /// stuck-pump rise check, and when the next sample is due.
    p_ring: [Option<f32>; 5],
    p_ring_next: f64,
    stuck_high_since: Option<f64>,
    /// Power-on self-test: cold and unpressurised, yet the transducer read far off its install
    /// zero. Held as PRESSURE_SENSOR until faults are cleared.
    zero_implausible: bool,
    flow_est: f32,

    // weight
    weight: Lpf,
    weight_rate: Lpf,
    weight_prev: Option<f32>,

    // control
    temp_pid: Pid,
    pressure_pid: Pid,
    heater: heat::Heater,
    pump_sd: SigmaDelta,
    heater_duty: f32,
    heater_duty_avg: Lpf,
    /// Heater duty over the last few seconds (the falling-under-heat check).
    heater_duty_fast: Lpf,
    /// Since when the reading has been falling under near-full heat, water still.
    falling_under_heat_since: Option<f64>,
    pump_duty: f32,
    flow_cmd: f32,
    target_pressure: f32,
    target_flow: f32,

    // state tracking
    prev_inputs: u8,
    /// The first frame's switch positions are a baseline, not edges: a rocker left on through a
    /// power cut must not wake the machine when mains comes back.
    inputs_seen: bool,

    // power (v50: always-on controller)
    /// The user wants the machine on. Cleared by Standby (switch, API or idle timeout); a fault
    /// doesn't clear it, so a transient fault mid-warm-up resumes heating once cleared.
    awake: bool,
    pending_wake: bool,
    pending_standby: bool,
    /// Momentary switch: when a press that started while awake began (held = off).
    power_press_t: Option<f64>,
    /// Last time anything happened, for auto-standby.
    last_activity_t: f64,
    /// Coolest reading since the heater lost its permit (Standby, any fault): warming well past
    /// it means the element is powered anyway (TEMP_RUNAWAY).
    heater_off_min_c: Option<f32>,
    /// Whether the heater had a permit on the last tick.
    heater_permitted: bool,
    /// The heater bit last sent: what stays latched if the next ticks are missed.
    last_heater_bit: bool,
    /// Missed-tick bookkeeping: the previous frame's cycle, the frame answered, and the counters.
    prev_cycle: Option<u32>,
    last_out: Option<ActuatorFrame>,
    missed_cycles: u32,
    frame_anomalies: u32,
    /// The water switch ran its `hot_water_max_s`: ignored until it's turned off.
    water_switch_spent: bool,
    hot_water_since: f64,
    /// The coffee switch was turned on and the shot waits for Ready (cleared when it starts or
    /// when the switch goes off): the switch never starts a shot on a machine still heating.
    brew_switch_waiting: bool,
    in_band_since: Option<f64>,
    brew: Option<Brew>,
    pending_start: bool,
    pending_stop: bool,
    last_shot: Option<ShotSummary>,
    shot_counter: u32,
    /// The user's profile while a flush runs on a temporary one.
    restore_profile: Option<Profile>,
    /// After a shot: keep updating its yield until this time (drips landing),
    /// with the shot's tare. Runs in the background; the machine is free.
    settle: Option<(f64, Option<f32>)>,
    /// The last shot's tare, kept after the settle window so the display keeps
    /// reading the shot until the cup comes off the scale.
    hold_tare: Option<f32>,

    group_est: Option<f32>,
    water_est: Option<f32>,
    prev_target: Option<f32>,

    // safety windows
    /// (time, reading, heater energy) samples over the last `heater_ineffective_s`, oldest first:
    /// the energy-balance window slides instead of restarting, so detection takes one window
    /// (plus a sample step), not up to two.
    heater_ring: [Option<(f64, f32, f64)>; HEATER_RING],
    heater_ring_next: f64,
    /// Heater energy actually delivered (J, after fault overrides), and the last time water moved.
    heater_energy_j: f64,
    last_flow_t: f64,
    runaway_since: Option<f64>,
    no_water_since: Option<f64>,
    /// Water the strokes should have delivered since `no_water_since` (ml).
    dry_ml: f32,
    /// Highest (slow) pressure of the current brew / hot-water run, for the mid-shot collapse rule.
    run_p_peak: f32,
}

impl Engine {
    pub fn new(cfg: EngineConfig, profile: Profile) -> Self {
        Self {
            cfg,
            profile,
            state: EngineState::Boot,
            faults: 0,
            t: 0.0,
            boot_t: None,
            temp: Lpf::default(),
            temp_rate: Lpf::default(),
            temp_prev: None,
            tc_last_t: None,
            cj: None,
            probe_bad_since: None,
            tc_recent: [None; 3],
            tc_period: 0.0,
            rejected_since: None,
            pressure_ctl: Lpf::default(),
            pressure_disp: Lpf::default(),
            pressure_slow: Lpf::default(),
            pressure_bad_since: None,
            over_pressure_since: None,
            self_zero: None,
            auto_zero: Some((0.0, 0)),
            stroke_frac: Lpf::default(),
            pump_on: false,
            last_stroke_t: 0.0,   // boot counts as a stroke: the check arms after the first second
            valve_on: false,
            p_ring: [None; 5],
            p_ring_next: 0.0,
            stuck_high_since: None,
            zero_implausible: false,
            flow_est: 0.0,
            weight: Lpf::default(),
            weight_rate: Lpf::default(),
            weight_prev: None,
            temp_pid: Pid::default(),
            pressure_pid: Pid::default(),
            heater: heat::Heater::default(),
            pump_sd: SigmaDelta::default(),
            heater_duty: 0.0,
            heater_duty_avg: Lpf::default(),
            heater_duty_fast: Lpf::default(),
            falling_under_heat_since: None,
            pump_duty: 0.0,
            flow_cmd: 0.0,
            target_pressure: f32::NAN,
            target_flow: f32::NAN,
            prev_inputs: 0,
            inputs_seen: false,
            awake: false,
            pending_wake: false,
            pending_standby: false,
            power_press_t: None,
            last_activity_t: 0.0,
            heater_off_min_c: None,
            heater_permitted: false,
            last_heater_bit: false,
            prev_cycle: None,
            last_out: None,
            missed_cycles: 0,
            frame_anomalies: 0,
            water_switch_spent: false,
            hot_water_since: 0.0,
            brew_switch_waiting: false,
            in_band_since: None,
            brew: None,
            pending_start: false,
            pending_stop: false,
            last_shot: None,
            shot_counter: 0,
            restore_profile: None,
            settle: None,
            hold_tare: None,
            group_est: None,
            water_est: None,
            prev_target: None,
            heater_ring: [None; HEATER_RING],
            heater_ring_next: 0.0,
            heater_energy_j: 0.0,
            last_flow_t: 0.0,
            runaway_since: None,
            no_water_since: None,
            dry_ml: 0.0,
            run_p_peak: 0.0,
        }
    }

    pub fn state(&self) -> EngineState {
        self.state
    }
    pub fn faults(&self) -> u16 {
        self.faults
    }
    /// Pressure zero offset in use (nominal bar at atmospheric).
    pub fn pressure_zero(&self) -> f32 {
        self.self_zero
            .unwrap_or(self.cfg.pressure_sensor.zero_offset_bar)
    }
    /// Control period: one mains cycle.
    pub fn dt(&self) -> f32 {
        1.0 / self.cfg.mains_hz.clamp(40.0, 70.0)
    }
    pub fn last_shot(&self) -> Option<(u32, ShotSummary)> {
        self.last_shot.map(|s| (self.shot_counter, s))
    }

    pub fn command(&mut self, cmd: Command) -> Result<(), &'static str> {
        match cmd {
            Command::StartBrew => {
                if !self.awake {
                    return Err("the machine is in standby: turn it on first");
                }
                self.pending_start = true;
            }
            Command::Wake => self.pending_wake = true,
            Command::Standby => self.pending_standby = true,
            Command::Flush(secs) => {
                if !matches!(self.state, EngineState::Heating | EngineState::Ready) {
                    return Err("can only flush while idle");
                }
                if !secs.is_finite() {
                    return Err("flush time must be a number of seconds");
                }
                // One at a time: a second flush (or one after a start request) before the tick
                // would park the flush profile as the "user's" profile, for good.
                if self.pending_start || self.restore_profile.is_some() || self.brew.is_some() {
                    return Err("a flush or shot is already starting");
                }
                let flush = Profile::flush(secs.clamp(1.0, 120.0));
                self.restore_profile = Some(core::mem::replace(&mut self.profile, flush));
                self.pending_start = true;
            }
            Command::StopBrew => self.pending_stop = true,
            Command::SetProfile(p) => {
                p.validate()?;
                if self.brew.is_some() {
                    return Err("cannot change profile while brewing");
                }
                match self.restore_profile.as_mut() {
                    // a flush is about to start on its temporary profile: this is what comes back after
                    Some(user) => *user = p,
                    None => self.profile = p,
                }
            }
            Command::SetBrewTemp(t) => {
                if !(80.0..=105.0).contains(&t) {
                    return Err("brew temperature out of range 80..105");
                }
                self.cfg.brew_temp_c = t;
                self.profile.temperature_c = None;
                if let Some(user) = self.restore_profile.as_mut() {
                    user.temperature_c = None;
                }
            }
            Command::SetSteamTemp(t) => {
                if !(110.0..=142.0).contains(&t) {
                    return Err("steam temperature out of range 110..142 (the steam thermostat opens ~145)");
                }
                self.cfg.steam_temp_c = t;
            }
            Command::SetConfig(c) => {
                if self.brew.is_some() {
                    return Err("cannot change config while brewing");
                }
                c.check()?;
                self.cfg = c;
            }
            Command::ClearFaults => {
                // The heater and runaway windows keep running: clearing must not reset the
                // evidence, or a client clearing faults on a timer would stop them ever latching.
                // The heater's own latches clear only in Standby (see HEATER_LATCHES).
                let held = if self.awake { self.faults & HEATER_LATCHES } else { 0 };
                self.faults &= !(LATCHING & !held);
                self.no_water_since = None;
                self.dry_ml = 0.0;
                // the user has looked at it (e.g. a machine switched off hot and restarted once cooled)
                self.zero_implausible = false;
                if held != 0 {
                    return Err("heater faults clear only in standby: turn the machine off, clear, then on again");
                }
            }
        }
        Ok(())
    }

    fn set_fault(&mut self, bit: u16, active: bool) {
        if active {
            self.faults |= bit;
        } else if bit & LATCHING == 0 {
            self.faults &= !bit;
        }
    }

    fn brew_setpoint(&self) -> f32 {
        // Clamped as well as validated: profiles also arrive from flash and imports.
        let t = self.profile.temperature_c.unwrap_or(self.cfg.brew_temp_c);
        if t.is_finite() { t.clamp(60.0, 105.0) } else { self.cfg.brew_temp_c }
    }

    fn setpoint(&self) -> f32 {
        match self.state {
            // never at or past the stock steam thermostat's low end (see SafetyConfig)
            EngineState::Steam => self.cfg.steam_temp_c.min(self.cfg.safety.steam_body_max_c),
            EngineState::HotWater => self.cfg.hot_water_temp_c,
            _ => self.brew_setpoint(),
        }
    }

    /// Setpoint the heater actually controls to (warm-up boost included). The
    /// target shown to the user and used for Ready stays `setpoint()`.
    fn control_setpoint(&self) -> f32 {
        let sp = self.setpoint();
        let warming = matches!(self.state, EngineState::Heating | EngineState::Boot);
        if warming
            && self.cfg.warmup_boost_c > 0.0
            && self.heat_soak() < self.cfg.warmup_boost_until
        {
            sp + self.cfg.warmup_boost_c
        } else {
            sp
        }
    }

    /// The probe sits on the boiler body. While cold water flows in, the water
    /// lags the body by roughly P_needed / h. Run the body that much hotter so the
    /// *water* stays at setpoint.
    fn body_setpoint(&self) -> f32 {
        let sp = self.control_setpoint();
        let flowing = matches!(self.state, EngineState::Brewing | EngineState::HotWater)
            && self.brew.as_ref().is_none_or(|b| b.ended.is_none());
        if !flowing || self.cfg.brew_boost_h_w_k <= 0.0 {
            return sp;
        }
        // Feed-forward: the wall-to-water gap needed to carry the inflow's heat,
        // plus the outer loop correcting the observed water error.
        let watts = self.flow_est * CP_WATER * (sp - self.cfg.inlet_temp_c).max(0.0);
        let water_err = sp - self.water_est.unwrap_or(sp);
        let boost = watts / self.h_eff() + self.cfg.water_loop_gain * water_err;
        sp + boost.clamp(0.0, self.cfg.max_boost_c) * self.boost_taper()
    }

    fn h_eff(&self) -> f32 {
        self.cfg.brew_boost_h_w_k + self.cfg.brew_boost_h_flow_gain * self.flow_est
    }

    /// 1.0 normally; fades to 0 over the predicted last `boost_taper_s` of a
    /// weight-stopped shot.
    fn boost_taper(&self) -> f32 {
        let (Some(target), Some(w)) = (self.profile.stop.weight_g, self.cup_weight()) else {
            return 1.0;
        };
        let rate = self.weight_rate.value.unwrap_or(0.0);
        if rate < 0.3 || self.cfg.boost_taper_s <= 0.0 {
            return 1.0;
        }
        let remaining = (target - w).max(0.0) / rate;
        (remaining / self.cfg.boost_taper_s).clamp(0.0, 1.0)
    }

    /// Advance one mains cycle. `s` describes the cycle that just ended; the
    /// returned frame is applied by the hardware to the next cycle.
    pub fn tick(&mut self, s: &SensorFrame) -> ActuatorFrame {
        // ---- frame timing (the missed-tick contract, see `coffee_io::SensorFrame`) ----
        // `cycles`: mains cycles since the previous frame, i.e. how many cycles the previous
        // decision was applied for. 1 normally; more when the control loop ran late.
        let period = self.dt();
        let mut cycles = 1u32;
        let mut stalled = false;
        if let Some(prev) = self.prev_cycle {
            let gap = s.cycle.wrapping_sub(prev);
            if gap == 0 {
                // the same cycle again: it has been answered; answering twice would count its
                // stroke, heat and time twice
                self.frame_anomalies = self.frame_anomalies.saturating_add(1);
                if let Some(mut a) = self.last_out {
                    a.status.frame_anomalies = self.frame_anomalies;
                    return a;
                }
            } else if gap > i32::MAX as u32 {
                // backwards: the frame source restarted or is confused. Nothing about the gap is
                // known; take it as one cycle and stop until someone looks.
                self.frame_anomalies = self.frame_anomalies.saturating_add(1);
                stalled = true;
            } else {
                cycles = gap;
            }
        }
        let missed = cycles - 1;
        self.missed_cycles = self.missed_cycles.saturating_add(missed);
        let dt_gap = cycles as f32 * period;
        if dt_gap > MAX_TICK_GAP_S {
            stalled = true;
        }
        // Engine time: the frame's crystal time, never backwards. (A frame whose clock went
        // backwards advances by its cycle count instead, so every timer keeps running.)
        let t_frame = s.t_us as f64 * 1e-6;
        self.t = match self.prev_cycle {
            None => t_frame,
            Some(_) if t_frame > self.t => t_frame,
            Some(_) => self.t + cycles as f64 * period as f64,
        };
        self.prev_cycle = Some(s.cycle);
        self.boot_t.get_or_insert(self.t);
        // The last outputs stayed latched over the missed cycles: their heat counts, their strokes
        // count (update_flow takes the whole gap), the pump was stroking until just now.
        if missed > 0 {
            let extra_s = missed as f32 * period;
            let on = if self.last_heater_bit { 1.0 } else { 0.0 };
            self.heater_energy_j += (on * self.cfg.heater_power_w * extra_s) as f64;
            self.heater_duty_avg.update(on, extra_s, 20.0);
            self.heater_duty_fast.update(on, extra_s, 3.0);
            if self.pump_on {
                self.last_stroke_t = self.t - period as f64;
            }
            // Nobody polled the sensors while the loop was stalled: their silence over the gap is
            // the loop's (CONTROL_STALL), not evidence against the thermocouple or cold junction.
            let extra = extra_s as f64;
            if let Some(at) = self.tc_last_t.as_mut() {
                *at = (*at + extra).min(self.t);
            }
            if let Some((_, at)) = self.cj.as_mut() {
                *at = (*at + extra).min(self.t);
            }
        }
        if stalled {
            self.set_fault(fault::CONTROL_STALL, true);
        }
        // Filters, PIDs and models integrate over the real elapsed time (capped: past a second
        // the engine is faulted and only the explicit model integrators could misbehave).
        let dt = dt_gap.min(1.0);

        self.update_temperature(s);
        let p = self.update_pressure(s.pressure_mv, dt);
        self.update_weight(s, dt);
        // the volume counts every stroke of the gap, uncapped
        self.update_flow(p, dt_gap);

        let inputs = s.inputs;
        if !self.inputs_seen {
            self.inputs_seen = true;
            self.prev_inputs = inputs;
        }
        let rising = inputs & !self.prev_inputs;
        let falling = !inputs & self.prev_inputs;
        self.prev_inputs = inputs;

        self.safety_checks(p, dt_gap);
        // v50: the controller is always on; the power switch, the API and the idle timeout decide
        // whether the machine is. A switch that wakes it does only that (no cold shot).
        let woke = self.power(inputs, rising, falling);
        if self.awake {
            self.state_machine(inputs, if woke { rising & !input::BREW } else { rising }, falling, p);
        } else {
            self.standby_state();
        }
        self.restore_user_profile();
        if let Some((until, _)) = self.settle {
            if self.t <= until {
                let w = self.cup_weight();
                if let Some(s) = self.last_shot.as_mut() {
                    s.weight_g = w.or(s.weight_g);
                }
            } else {
                self.hold_tare = self.settle.and_then(|s| s.1);
                self.settle = None;
            }
        }
        self.control(p, dt);

        // Faults override everything: heater, pump and valve off.
        // A non-finite duty (a model estimate gone bad) is no heat and no pumping, never NaN:
        // NaN would poison the duty average and energy totals and disable the checks below.
        if !self.heater_duty.is_finite() {
            self.heater_duty = 0.0;
        }
        if !self.pump_duty.is_finite() {
            self.pump_duty = 0.0;
        }
        self.heater_duty = self.heater_duty.clamp(0.0, 1.0);
        self.pump_duty = self.pump_duty.clamp(0.0, 1.0);
        if self.faults != 0 {
            self.pump_duty = 0.0;
        }
        // The heater's only way out: a permit (no fault, awake, a valid temperature) or no heat.
        // Burst firing: whole cycles, by sigma-delta.
        let permit = heat::permit(self.faults, self.awake, self.temp_valid());
        self.heater_permitted = permit.is_some();
        let (heater, delivered) = self.heater.fire(permit, self.heater_duty);
        self.heater_duty = delivered;
        self.last_heater_bit = heater;
        // What the heater really does (after the fault override): the duty average and the
        // energy balance must not count heat that was requested but never delivered.
        self.heater_duty_avg.update(self.heater_duty, period, 20.0);
        self.heater_duty_fast.update(self.heater_duty, period, 3.0);
        self.heater_energy_j += (self.heater_duty * self.cfg.heater_power_w * period) as f64;
        if self.flow_est >= 0.3 || self.pump_duty > 0.0 {
            self.last_flow_t = self.t;
        }
        let valve = self.faults == 0
            && matches!(self.state, EngineState::Brewing)
            && self.brew.as_ref().is_some_and(|b| b.ended.is_none());

        // One stroke per pump cycle.
        self.pump_on = self.pump_sd.next(self.pump_duty);
        if self.pump_on {
            self.last_stroke_t = self.t;
        }
        self.valve_on = valve;

        let status = self.status(p);
        let out = ActuatorFrame {
            cycle: s.cycle,
            heater,
            pump: self.pump_on,
            valve,
            // the front-panel lamps the board drives this cycle, on the sensor frame's crystal clock
            lamps: coffee_io::panel_leds(status.state, status.faults, status.temp_c, status.setpoint_c, s.t_us / 1000),
            status,
        };
        self.last_out = Some(out);
        out
    }

    /// Wherever a pending flush is dropped before it starts (a fault, a switch, standby) or a
    /// flush ends, the user's profile comes back: whenever no brew runs and none is pending, the
    /// temporary flush profile must not be the active one.
    fn restore_user_profile(&mut self) {
        if self.brew.is_none() && !self.pending_start {
            if let Some(p) = self.restore_profile.take() {
                self.profile = p;
            }
        }
    }

    /// Thermocouple and cold junction -> filtered boiler temperature, plus the four ways the
    /// reading can be lost (open, reversed, no conversions, no cold junction). Runs on every tick
    /// for the staleness checks; the filter and rate advance only on a fresh conversion.
    fn update_temperature(&mut self, s: &SensorFrame) {
        let now = self.t;
        let c = self.cfg.thermocouple.clone();
        let since_boot = now - self.boot_t.unwrap_or(now);
        // Cold junction: only in-range readings count, so a garbled I2C read is dropped and a
        // sensor that keeps reading nonsense goes stale like a missing one.
        if let Some(cc) = s.cj_cc {
            let cj = cc as f32 / 100.0;
            if (c.cj_min_c..=c.cj_max_c).contains(&cj) {
                self.cj = Some((cj, now));
            }
        }
        let cj_age = self.cj.map_or(since_boot, |(_, at)| now - at);
        let cj_lost = cj_age > c.cj_stale_s as f64;
        let tc_age = self.tc_last_t.map_or(since_boot, |at| now - at);
        let adc_lost = s.tc_uv.is_none() && tc_age > c.stale_s as f64;
        self.set_fault(fault::COLD_JUNCTION, cj_lost);
        self.set_fault(fault::TC_ADC, adc_lost);
        if cj_lost || adc_lost {
            self.temp.reset();
            self.temp_prev = None;
            self.tc_recent = [None; 3];
            if adc_lost {
                self.tc_last_t = None;
            }
        }
        let (Some(uv), Some((cj, _))) = (s.tc_uv, self.cj) else {
            return;
        };
        if cj_lost {
            return;
        }
        let dt = self.tc_last_t.map_or(0.0, |at| (now - at) as f32);
        self.tc_last_t = Some(now);
        let t = match sensors::thermocouple(&c, uv, cj) {
            TcReading::Celsius(t) => t,
            bad => {
                let since = *self.probe_bad_since.get_or_insert(now);
                if now - since >= c.fault_debounce_s as f64 {
                    let bit = if bad == TcReading::Open { fault::PROBE_OPEN } else { fault::PROBE_REVERSED };
                    self.set_fault(bit, true);
                    self.temp.reset();
                    self.temp_prev = None;
                    self.tc_recent = [None; 3];
                }
                return;
            }
        };
        self.probe_bad_since = None;
        self.set_fault(fault::PROBE_OPEN, false);
        self.set_fault(fault::PROBE_REVERSED, false);
        // Median of the last three conversions: a single corrupted conversion is gone whatever its
        // size. Each one averages 267 ms, so one EMI burst that lands in it biases a whole quarter
        // second, and the heater duty (clipped at 0) turns symmetric errors into net heat. Costs
        // one conversion of delay, against the probe's own ~2.5 s lag.
        self.tc_recent = [self.tc_recent[1], self.tc_recent[2], Some(t)];
        if dt > 0.0 && dt < 1.0 {
            self.tc_period = dt;
        }
        let t = match self.tc_recent {
            [Some(a), Some(b), Some(c)] => a.max(b).min(a.min(b).max(c)),
            _ => t,
        };
        if let Some(f) = self.temp.value {
            if (t - f).abs() > self.cfg.safety.max_temp_step_c {
                let since = *self.rejected_since.get_or_insert(now);
                if now - since > self.cfg.safety.max_rejected_s as f64 {
                    // Persistently far away: it is real (or the sensor is lying
                    // consistently). Flag it and re-seed.
                    self.set_fault(fault::TEMP_IMPLAUSIBLE, true);
                    self.temp.reset();
                    self.rejected_since = None;
                    // the reading re-seeds: its step is not the boiler warming
                    self.heater_off_min_c = None;
                } else {
                    return;
                }
            } else {
                self.rejected_since = None;
            }
        }
        let v = self.temp.update(t, dt, self.cfg.thermocouple.filter_tau_s);
        if let Some(prev) = self.temp_prev {
            if dt > 0.0 {
                let r = (v - prev) / dt;
                if r.is_finite() {
                    self.temp_rate.update(r, dt, 3.0);
                }
            }
        }
        self.temp_prev = Some(v);
    }

    /// Boiler body temperature for control: the probe reading plus its lag (first-order lead,
    /// `probe_lag_s` x the filtered rate). The probe trails the body by about lag x rate while the
    /// temperature moves. Safety checks use the plain reading.
    fn body_temp(&self) -> f32 {
        // clamped: at most 5 C of lead, so a burst of noise can't swing the control much
        // the median-of-3 delays the reading by one more conversion: part of the lag too
        let lead = (self.cfg.thermocouple.probe_lag_s + self.tc_period) * self.temp_rate.get();
        self.temp.get() + if lead.is_finite() { lead.clamp(-5.0, 5.0) } else { 0.0 }
    }

    fn temp_valid(&self) -> bool {
        self.temp.value.is_some() && self.faults & fault::TEMP_SENSOR == 0
    }

    /// Power-on pressure self-zero. Transducers drift a few tens of mbar with
    /// temperature and age, so re-zeroing at power-on is worthwhile, but the
    /// reading at power-on is only "zero" when the hydraulics are at atmospheric:
    ///
    /// * A hot boiler holds 2-4 bar behind the closed 3-way valve (thermal
    ///   expansion, the OPV seat) and bleeds down only slowly, so a quick power
    ///   cycle can leave anything from 0.1 to 4 bar on the gauge. Requiring a cold
    ///   boiler (NTC below `auto_zero_max_temp_c`) rules that out: cold water
    ///   has not expanded and the valve has had time to vent.
    /// * Even cold, a reading far from the install zero means a stuck valve or a
    ///   faulty sensor, not drift, so it must also sit within
    ///   `auto_zero_band_bar` of the install calibration.
    ///
    /// Only when both hold is the average of the first `auto_zero_s` adopted;
    /// otherwise the install calibration stays. Readings during the window use
    /// the install zero.
    fn auto_zero_step(&mut self, mv: u16) {
        let Some((sum, n)) = self.auto_zero.as_mut() else {
            return;
        };
        let c = &self.cfg.pressure_sensor;
        let elapsed = self.t - self.boot_t.unwrap_or(self.t);
        if c.auto_zero_s <= 0.0 {
            self.auto_zero = None;
            return;
        }
        if elapsed < c.auto_zero_s as f64 {
            if mv as f32 >= c.fault_low_mv {
                *sum += sensors::pressure_nominal_bar(c, mv as f32);
                *n += 1;
            }
            return;
        }
        let (sum, n) = (*sum, *n);
        self.auto_zero = None;
        if n == 0 {
            return;
        }
        let mean = sum / n as f32;
        let cold = self.temp_valid() && self.temp.get() < c.auto_zero_max_temp_c;
        if cold && (mean - c.zero_offset_bar).abs() <= c.auto_zero_band_bar {
            self.self_zero = Some(mean);
        }
        // Self-test: a cold boiler has nothing to hold pressure with (it contracted as it cooled),
        // so a cold reading more than 1 bar off the install zero is a damaged transducer (a zero
        // shift after an over-pressure is how cheap ones fail), and every pressure the brew loop
        // and the over-pressure trip see would be off by as much.
        if cold && (mean - c.zero_offset_bar).abs() > 1.0 {
            self.zero_implausible = true;
        }
    }

    fn update_pressure(&mut self, mv: u16, dt: f32) -> f32 {
        self.auto_zero_step(mv);
        match sensors::pressure(&self.cfg.pressure_sensor, mv, self.pressure_zero()) {
            PressureReading::Bar(b) => {
                self.pressure_bad_since = None;
                self.set_fault(fault::PRESSURE_SENSOR, self.zero_implausible);
                let tau = self.cfg.pressure_sensor.filter_tau_s;
                self.pressure_disp.update(b, dt, 0.15);
                self.pressure_slow.update(b, dt, 0.12);
                self.pressure_ctl.update(b, dt, tau)
            }
            PressureReading::Disconnected => {
                let since = *self.pressure_bad_since.get_or_insert(self.t);
                if self.t - since > 0.2 {
                    self.set_fault(fault::PRESSURE_SENSOR, true);
                }
                self.pressure_ctl.value.unwrap_or(0.0)
            }
        }
    }

    fn update_weight(&mut self, s: &SensorFrame, dt: f32) {
        if s.inputs & input::SCALE_OK == 0 {
            self.weight.reset();
            self.weight_rate.reset();
            self.weight_prev = None;
            return;
        }
        let g = s.scale_mg as f32 / 1000.0;
        let w = self.weight.update(g, dt, 0.1);
        // Cup lifted off (reading well below the held tare): back to raw weight.
        if self.hold_tare.is_some_and(|t| g < t - 2.0) {
            self.hold_tare = None;
        }
        if let Some(prev) = self.weight_prev {
            self.weight_rate.update((w - prev) / dt, dt, 0.6);
        }
        self.weight_prev = Some(w);
    }

    fn update_flow(&mut self, p: f32, dt: f32) {
        // One pump cycle is exactly one stroke, delivering curve(p) / mains_hz ml.
        let max_flow = pump::max_flow_ml_s(&self.cfg.pump, p);
        let stroke = if self.pump_on { 1.0 } else { 0.0 };
        let frac = self.stroke_frac.update(stroke, dt, 0.25);
        // What reaches the group: the pump's delivery less the OPV's bleed back to the tank.
        let bleed = pump::opv_bleed_ml_s(&self.cfg.pump, p);
        self.flow_est = (frac * max_flow - bleed).max(0.0);
        if let Some(b) = self.brew.as_mut()
            && b.ended.is_none()
        {
            b.pumped_ml = (b.pumped_ml + (stroke * max_flow - bleed) * dt).max(0.0);
            b.peak_pressure = b.peak_pressure.max(p);
            if p > 3.0 && self.flow_est > 0.2 {
                b.resistance_sum += p / self.flow_est;
                b.resistance_n += 1;
            }
        }
    }

    fn cup_weight(&self) -> Option<f32> {
        let w = self.weight.value?;
        let tare = self
            .brew
            .as_ref()
            .and_then(|b| b.tare_g)
            .or_else(|| self.settle.and_then(|s| s.1))
            .or(self.hold_tare)
            .unwrap_or(0.0);
        Some(w - tare)
    }

    /// `dt`: time since the previous frame (one cycle, or the whole gap after missed ticks).
    fn safety_checks(&mut self, p: f32, dt: f32) {
        let now = self.t;
        let sc = self.cfg.safety.clone();

        if self.temp_valid() {
            let temp = self.temp.get();
            if temp > sc.max_temp_c {
                self.set_fault(fault::OVER_TEMP, true);
            }

            // Heater without a permit (Standby, or any fault, asleep or awake): it is commanded off,
            // so the boiler can only cool. Warming well past the coolest reading since means the
            // element is powered anyway (the heater SSR failed shorted): software can't stop that.
            // The fault shows (power lamp, UI); the steam thermostat caps the boiler until the
            // machine is unplugged (or its smart plug turned off).
            if !self.heater_permitted {
                let min = self.heater_off_min_c.map_or(temp, |m| m.min(temp));
                self.heater_off_min_c = Some(min);
                if temp - min > self.cfg.power.standby_rise_c {
                    self.set_fault(fault::TEMP_RUNAWAY, true);
                }
            } else {
                self.heater_off_min_c = None;
            }

            // Heater ineffective, as an energy balance: over each window, the heat actually
            // delivered minus the most the boiler can lose (`heater_check_loss_max_w`), spread over
            // the most it can hold (`heater_check_c_max_j_k`), is the least the reading must rise.
            // A reading that rises less than half of that (minus 1 C) is wrong: a probe that is
            // open but under the open threshold, backed out of its seat, or stuck at any value
            // (the PID then keeps adding heat the reading never shows), or a heater that isn't
            // heating. At idle the duty is far below the loss allowance, so nothing is expected
            // and nothing is checked. Disarmed while water moves and for 90 s after (fresh cold
            // water absorbs heat unseen by the probe on the body), and in steam mode (steaming
            // holds the boiler flat at full power; the steam thermostat bounds that mode).
            //
            // The window slides: a sample every `heater_ineffective_s / (N - 1)`, and each new
            // sample is judged against the one a whole window older. So a fault is seen one
            // window (plus a step) after it starts, never two, and a ClearFaults doesn't buy a
            // fresh window: the evidence from before the clear still counts.
            let armed = self.state != EngineState::Steam && now - self.last_flow_t > 90.0;
            if armed {
                if now >= self.heater_ring_next {
                    let step = sc.heater_ineffective_s as f64 / (HEATER_RING - 1) as f64;
                    self.heater_ring_next = now + step;
                    self.heater_ring.copy_within(1.., 0);
                    self.heater_ring[HEATER_RING - 1] = Some((now, temp, self.heater_energy_j));
                    // full once the oldest sample is a window old
                    if let Some((t0, temp0, e0)) = self.heater_ring[0] {
                        let w = now - t0;
                        let net = (self.heater_energy_j - e0) - sc.heater_check_loss_max_w as f64 * w;
                        let expected = (net / sc.heater_check_c_max_j_k as f64) as f32;
                        if expected >= 1.5 && temp - temp0 < 0.5 * expected - 0.5 {
                            self.set_fault(fault::HEATER_INEFFECTIVE, true);
                        }
                    }
                }
            } else {
                self.heater_ring = [None; HEATER_RING];
                self.heater_ring_next = now;
            }

            // Falling under heat: the fast case of the above. Near-full heat into a still boiler
            // (no water moving for 90 s, not steaming) can only warm it, about +1 C/s at full
            // power. A reading falling at 0.5 C/s for 3 s is the probe leaving the boiler (it
            // cools toward the air in the case at ~2-3 C/s) or reading something else: caught in
            // seconds, before the steam thermostat opens, not a window later.
            let falling = armed
                && self.heater_duty_fast.get() > 0.7
                && self.temp_rate.get() < -sc.falling_under_heat_c_s;
            if falling {
                let since = *self.falling_under_heat_since.get_or_insert(now);
                if now - since > sc.falling_under_heat_s as f64 {
                    self.set_fault(fault::HEATER_INEFFECTIVE, true);
                }
            } else {
                self.falling_under_heat_since = None;
            }

            // Runaway: heater off, far above setpoint and still climbing.
            let sp = self.setpoint();
            let runaway = self.heater_duty_avg.get() < 0.05
                && temp > sp + sc.runaway_margin_c
                && self.temp_rate.get() > 0.1;
            if runaway {
                let since = *self.runaway_since.get_or_insert(now);
                if now - since > 10.0 {
                    self.set_fault(fault::TEMP_RUNAWAY, true);
                }
            } else {
                self.runaway_since = None;
            }
        }

        // Over-pressure, with hysteresis on clear.
        if p > sc.max_pressure_bar {
            let since = *self.over_pressure_since.get_or_insert(now);
            if now - since > sc.over_pressure_s as f64 {
                self.set_fault(fault::OVER_PRESSURE, true);
            }
        } else {
            self.over_pressure_since = None;
            if p < sc.max_pressure_bar - 2.0 {
                self.set_fault(fault::OVER_PRESSURE, false);
            }
        }

        self.pump_stuck_check(sc.clone());

        self.no_water_check(&sc, p, dt);
    }

    /// NO_WATER: the pump strokes, nothing comes back (empty tank, lost prime). Keyed on the
    /// strokes rather than the commanded duty, so it works at any duty (a slow flow phase, hot
    /// water at low duty) and whenever the tank runs dry, also mid-shot after pressure had built:
    /// stroking at a rate that delivers at least 0.5 ml/s by the pump curve, with the (slow)
    /// pressure under `no_water_bar`, for `no_water_s` and `no_water_ml` of would-be delivery.
    /// Water moving makes back-pressure: an empty basket ~0.3 bar at 6 ml/s, the wand ~0.6 bar
    /// per ml/s; what runs near 0 bar for a while is a slow fill of the group headspace and a dry
    /// puck, which the volume allowance covers.
    fn no_water_check(&mut self, sc: &crate::config::SafetyConfig, p: f32, dt: f32) {
        let p = self.pressure_slow.value.unwrap_or(p);
        let running = match self.state {
            EngineState::Brewing => self.valve_open(),
            EngineState::HotWater => true,
            _ => false,
        };
        self.run_p_peak = if running { self.run_p_peak.max(p) } else { 0.0 };
        // a run that has built pressure and lost it: the collapse threshold (see SafetyConfig)
        let floor = if self.run_p_peak >= sc.no_water_collapse_from_bar { sc.no_water_collapse_bar } else { sc.no_water_bar };
        let curve = pump::max_flow_ml_s(&self.cfg.pump, p);
        let stroking = self.stroke_frac.value.unwrap_or(0.0) * curve >= 0.5;
        if running && stroking && p < floor {
            let since = *self.no_water_since.get_or_insert(self.t);
            if self.pump_on {
                // the strokes of the cycle(s) just ended
                self.dry_ml += curve * dt;
            }
            // collapsing mid-run, the puck was already full: no fill allowance
            let allowance = if floor == sc.no_water_bar { sc.no_water_ml } else { 0.0 };
            if self.t - since > sc.no_water_s as f64 && self.dry_ml >= allowance {
                self.set_fault(fault::NO_WATER, true);
            }
        } else {
            self.no_water_since = None;
            self.dry_ml = 0.0;
        }
    }

    /// PUMP_STUCK_ON: water moving that the engine never asked for. The pump triac is on the board
    /// now, and a shorted triac strokes the pump every positive half-cycle. With no stroke commanded
    /// for over a second, two signatures that only a stroking pump makes:
    /// - the pressure rises by `pump_stuck_rise_bar` within a second (a stroking pump takes the
    ///   sealed boiler to the OPV in about one; heat moves it ~0.05 bar/s at most);
    /// - with the valve closed, it holds above the OPV's crack point + 0.3 bar for
    ///   `pump_stuck_hold_s` (the US OPV bleeds ~3 ml/s there; only a pump keeps up with that).
    ///   This is the case of a triac that fails while already pumping, at the end of a shot.
    fn pump_stuck_check(&mut self, sc: crate::config::SafetyConfig) {
        let now = self.t;
        let Some(p) = self.pressure_slow.value else { return };
        if self.faults & fault::PRESSURE_SENSOR != 0 {
            self.p_ring = [None; 5];
            self.stuck_high_since = None;
            return;
        }
        if now >= self.p_ring_next {
            self.p_ring = [self.p_ring[1], self.p_ring[2], self.p_ring[3], self.p_ring[4], Some(p)];
            self.p_ring_next = now + 0.25;
        }
        let quiet = now - self.last_stroke_t > 1.0;
        if !quiet {
            self.stuck_high_since = None;
            return;
        }
        let rise = match self.p_ring[0] {
            // only samples taken while quiet count: the line's own settling after the last stroke
            Some(p0) if now - self.last_stroke_t > 2.0 => p - p0,
            _ => 0.0,
        };
        let high = !self.valve_on && p > self.cfg.pump.opv_crack_bar + 0.3;
        let held = if high { now - *self.stuck_high_since.get_or_insert(now) } else {
            self.stuck_high_since = None;
            0.0
        };
        if rise >= sc.pump_stuck_rise_bar || held >= sc.pump_stuck_hold_s as f64 {
            self.set_fault(fault::PUMP_STUCK_ON, true);
        }
    }

    fn start_brew(&mut self, by_switch: bool, p: f32) {
        self.settle = None;
        self.hold_tare = None;
        self.temp_pid.integral += 0.0;
        self.pressure_pid.reset();
        self.pump_sd.reset();
        let start = match self.profile.phases[0].target {
            Target::Pressure(_) => p,
            Target::Flow(_) => 0.0,
        };
        self.brew = Some(Brew {
            start_t: self.t,
            phase: 0,
            phase_start_t: self.t,
            phase_start_value: start,
            phase_start_pumped: 0.0,
            volume_base: (self.profile.stop.volume_from_phase.unwrap_or(0) == 0).then_some(0.0),
            last_setpoint: start,
            pumped_ml: 0.0,
            tare_g: self.weight.value,
            resistance_sum: 0.0,
            resistance_n: 0,
            peak_pressure: 0.0,
            started_by_switch: by_switch,
            ended: None,
        });
        self.state = EngineState::Brewing;
    }

    fn end_brew(&mut self, why: BrewEnd) {
        let now = self.t;
        let weight = self.cup_weight();
        if let Some(b) = self.brew.as_mut() {
            if b.ended.is_some() {
                return;
            }
            b.ended = Some((why, now));
            self.settle = Some((now + self.cfg.yield_settle_s as f64, b.tare_g));
            self.shot_counter += 1;
            self.last_shot = Some(ShotSummary {
                duration_s: (now - b.start_t) as f32,
                weight_g: weight,
                pumped_ml: b.pumped_ml,
                end: why,
                mean_resistance: (b.resistance_n > 50)
                    .then(|| b.resistance_sum / b.resistance_n as f32),
                peak_pressure_bar: b.peak_pressure,
            });
        }
        self.state = EngineState::BrewDone;
    }

    fn state_machine(&mut self, inputs: u8, rising: u8, falling: u8, p: f32) {
        if rising & input::BREW != 0 {
            self.brew_switch_waiting = true;
        }
        if inputs & input::BREW == 0 {
            self.brew_switch_waiting = false;
        }
        if inputs & input::WATER == 0 {
            self.water_switch_spent = false;
        }
        // The coffee switch never starts a shot on a boiler still warming up: turned on while
        // heating, it waits for Ready (the coffee lamp blinks meanwhile). A boiler that is too hot
        // (after steaming) is another matter: running water through is how a Gaggia cools back
        // down, so then it starts at once. The UI's Brew is gated on Ready by the node unless forced.
        let too_hot = self.state == EngineState::Heating && self.temp.get() - self.setpoint() > self.cfg.ready_over_c;
        let switch_start = self.brew_switch_waiting && (self.state == EngineState::Ready || too_hot);
        let start_req = core::mem::take(&mut self.pending_start) || switch_start;
        let stop_req = core::mem::take(&mut self.pending_stop);

        if self.faults != 0 {
            if self.brew.as_ref().is_some_and(|b| b.ended.is_none()) {
                self.end_brew(BrewEnd::Fault);
            }
            self.brew = None;
            self.state = EngineState::Fault;
            return;
        }

        match self.state {
            EngineState::Boot | EngineState::Fault | EngineState::Standby => {
                if self.temp_valid() {
                    self.state = EngineState::Heating;
                    self.in_band_since = None;
                } else {
                    self.state = EngineState::Boot;
                }
            }
            EngineState::Heating | EngineState::Ready => {
                if inputs & input::STEAM != 0 {
                    self.state = EngineState::Steam;
                } else if inputs & input::WATER != 0 && !self.water_switch_spent {
                    self.state = EngineState::HotWater;
                    self.hot_water_since = self.t;
                } else if start_req {
                    self.start_brew(switch_start, p);
                    self.brew_switch_waiting = false;
                } else {
                    // Judge readiness on the water (what brews), not the wall probe.
                    let water = self.water_est.unwrap_or(self.temp.get());
                    let err = water - self.setpoint();
                    let c = &self.cfg;
                    let in_band = err > -c.ready_band_c && err < c.ready_over_c;
                    let soaked = !c.ready_requires_heat_soak || self.heat_soak() >= 1.0;
                    if in_band && soaked {
                        let since = *self.in_band_since.get_or_insert(self.t);
                        if self.t - since >= c.ready_hold_s as f64 {
                            self.state = EngineState::Ready;
                        }
                    } else {
                        self.in_band_since = None;
                        if err < -2.0 * c.ready_band_c || err > c.ready_over_c + 2.0 {
                            self.state = EngineState::Heating;
                        }
                    }
                }
            }
            EngineState::Brewing => {
                let switch_off = falling & input::BREW != 0;
                if stop_req || switch_off {
                    self.end_brew(BrewEnd::UserStop);
                } else {
                    self.advance_profile(p);
                }
            }
            EngineState::BrewDone => {
                let by_switch = self.brew.as_ref().is_some_and(|b| b.started_by_switch);
                let ended_at = self
                    .brew
                    .as_ref()
                    .and_then(|b| b.ended)
                    .map(|e| e.1)
                    .unwrap_or(self.t);
                let _ = ended_at;
                // A UI-started shot frees the machine at once (the yield keeps
                // settling in the background); the brew switch holds BrewDone
                // until it's turned off, as its position says.
                let release = !by_switch || inputs & input::BREW == 0;
                if release {
                    self.finish_brew_done();
                }
            }
            EngineState::Steam => {
                if inputs & input::STEAM == 0 {
                    self.state = EngineState::Heating;
                    self.in_band_since = None;
                }
            }
            EngineState::HotWater => {
                // bounded: a water switch left on stops after hot_water_max_s, and must be turned
                // off and on again for more
                let timed_out = self.t - self.hot_water_since >= self.cfg.hot_water_max_s as f64;
                if timed_out {
                    self.water_switch_spent = true;
                }
                if inputs & input::WATER == 0 || timed_out {
                    self.state = EngineState::Heating;
                    self.in_band_since = None;
                }
            }
        }
    }

    /// Wake and standby requests (power switch, API, idle timeout). Returns whether the machine
    /// woke this tick.
    fn power(&mut self, inputs: u8, rising: u8, falling: u8) -> bool {
        let pc = self.cfg.power.clone();
        let mut wake = core::mem::take(&mut self.pending_wake);
        let mut sleep = core::mem::take(&mut self.pending_standby);
        match pc.switch {
            PowerSwitch::Latching => {
                wake |= rising & input::POWER != 0;
                sleep |= falling & input::POWER != 0;
            }
            PowerSwitch::Momentary => {
                if rising & input::POWER != 0 {
                    if self.awake {
                        self.power_press_t = Some(self.t);
                    } else {
                        wake = true;
                    }
                }
                if inputs & input::POWER == 0 {
                    self.power_press_t = None;
                }
                if self.power_press_t.is_some_and(|t0| self.t - t0 >= pc.momentary_hold_s as f64) {
                    self.power_press_t = None;
                    sleep = true;
                }
            }
        }
        // In Standby the brew, steam and water switches wake the machine too: the brew switch
        // only wakes it (the caller drops its edge), a steam switch goes on into steam mode.
        if !self.awake && rising & (input::BREW | input::STEAM | input::WATER) != 0 {
            wake = true;
        }
        // Idle timeout. Steam mode isn't activity: a steam switch forgotten on times out too.
        let busy = self.busy();
        if wake || busy || (rising | falling) & !input::SCALE_OK != 0 {
            self.last_activity_t = self.t;
        }
        if self.awake && !busy && self.t - self.last_activity_t >= pc.auto_standby_s() {
            sleep = true;
        }
        if sleep {
            if self.awake {
                self.enter_standby();
            }
            return false;
        }
        if wake && !self.awake {
            self.awake = true;
            return true;
        }
        false
    }

    /// A shot, flush or hot water running, or a shot's yield still settling: never idle. A
    /// BrewDone held by a brew switch left on is idle once the yield has settled, so a forgotten
    /// switch doesn't hold the boiler at brew temperature forever. (Hot water is bounded by
    /// `hot_water_max_s`, a shot by `safety.max_brew_s`.)
    fn busy(&self) -> bool {
        match self.state {
            EngineState::Brewing | EngineState::HotWater => true,
            EngineState::BrewDone => self.settle.is_some(),
            _ => false,
        }
    }

    fn enter_standby(&mut self) {
        if self.brew.as_ref().is_some_and(|b| b.ended.is_none()) {
            self.end_brew(BrewEnd::UserStop);
        }
        if self.brew.is_some() {
            self.finish_brew_done();
        }
        self.awake = false;
        self.pending_start = false;
        self.brew_switch_waiting = false;
        self.power_press_t = None;
        self.standby_state();
    }

    /// Asleep: nothing runs. A fault still shows (it outranks standby until cleared).
    fn standby_state(&mut self) {
        self.pending_start = false;
        self.in_band_since = None;
        self.state = if self.faults != 0 { EngineState::Fault } else { EngineState::Standby };
    }

    fn finish_brew_done(&mut self) {
        if let Some(p) = self.restore_profile.take() {
            self.profile = p;
        }
        if let Some(b) = self.brew.take()
            && b.ended.is_some()
            && self.settle.is_none()
        {
            self.settle = Some((self.t + self.cfg.yield_settle_s as f64, b.tare_g));
        }
        // Straight back to Ready if the water is still in range: a shot doesn't
        // make the machine "unready" by itself.
        self.state = if self.ready_now() {
            EngineState::Ready
        } else {
            EngineState::Heating
        };
        self.in_band_since = None;
    }

    /// Ready criteria without the hold time.
    fn ready_now(&self) -> bool {
        if !self.temp_valid() {
            return false;
        }
        let c = &self.cfg;
        let err = self.water_est.unwrap_or(self.temp.get()) - self.brew_setpoint();
        let soaked = !c.ready_requires_heat_soak || self.heat_soak() >= 1.0;
        err > -c.ready_band_c && err < c.ready_over_c && soaked
    }

    fn observed(&self, b: &Brew, _p: f32) -> Observed {
        Observed {
            phase_time_s: (self.t - b.phase_start_t) as f32,
            pressure_bar: self.pressure_slow.value.unwrap_or(0.0),
            flow_ml_s: self.flow_est,
            weight_g: self.cup_weight(),
            pumped_ml: b.pumped_ml - b.phase_start_pumped,
        }
    }

    fn advance_profile(&mut self, p: f32) {
        let Some(b) = self.brew.as_ref() else { return };
        if b.ended.is_some() {
            return;
        }
        let shot_t = (self.t - b.start_t) as f32;

        // Global stops.
        let stop = self.profile.stop;
        if let (Some(target), Some(w)) = (stop.weight_g, self.cup_weight()) {
            let rate = self.weight_rate.value.unwrap_or(0.0).max(0.0);
            if w + rate * self.cfg.weight_lag_s >= target {
                self.end_brew(BrewEnd::TargetWeight);
                return;
            }
        }
        if let (Some(v), Some(base)) = (stop.volume_ml, b.volume_base) {
            if b.pumped_ml - base >= v {
                self.end_brew(BrewEnd::ProfileComplete);
                return;
            }
        }
        let max_t = stop
            .max_time_s
            .unwrap_or(f32::MAX)
            .min(self.cfg.safety.max_brew_s);
        if shot_t >= max_t {
            self.end_brew(BrewEnd::MaxTime);
            return;
        }

        // Phase exits. Sensor-based exits wait out the hold-off (trapped pressure
        // from the previous shot vents in the first few hundred ms).
        let obs = self.observed(b, p);
        let phase = &self.profile.phases[b.phase];
        let holdoff = obs.phase_time_s < self.cfg.exit_holdoff_s;
        let exit_now = phase
            .exit
            .iter()
            .any(|e| (!holdoff || matches!(e, crate::profile::Exit::TimeS(_))) && e.met(&obs));
        if exit_now {
            let next = b.phase + 1;
            if next >= self.profile.phases.len() {
                self.end_brew(BrewEnd::ProfileComplete);
                return;
            }
            let prev_target = phase.target;
            let next_target = self.profile.phases[next].target;
            let adaptive = self.profile.phases[next].transition.adaptive;
            let start_value = if prev_target.same_kind(next_target) && !adaptive {
                self.brew.as_ref().unwrap().last_setpoint
            } else {
                match next_target {
                    Target::Pressure(_) => p,
                    Target::Flow(_) => self.flow_est,
                }
            };
            if matches!(
                (prev_target, next_target),
                (Target::Flow(_), Target::Pressure(_))
            ) {
                // Bumpless hand-over: start the pressure loop at the current flow.
                self.pressure_pid.reset();
                self.pressure_pid.preload(self.flow_cmd);
            }
            let now = self.t;
            let b = self.brew.as_mut().unwrap();
            b.phase = next;
            b.phase_start_pumped = b.pumped_ml;
            if self.profile.stop.volume_from_phase == Some(next as u8) {
                b.volume_base = Some(b.pumped_ml);
            }
            b.phase_start_t = now;
            b.phase_start_value = start_value;
        }
    }

    fn control(&mut self, p: f32, dt: f32) {
        /// Saturation pressure of water, bar gauge (Antoine, 99..374 C; ~4 % low near 140 C,
        /// which only moves the steam boost threshold).
        fn p_sat_gauge(t_c: f32) -> f32 {
            let mmhg = libm::powf(10.0, 8.14019 - 1810.94 / (244.485 + t_c));
            (mmhg * 0.001_333_22 - 1.013_25).max(0.0)
        }
        // ---- temperature ----
        if !self.awake {
            self.heater_duty = 0.0;
            self.temp_pid.reset();
        } else if self.temp_valid() {
            let sp = self.body_setpoint();
            let flowing = matches!(self.state, EngineState::Brewing | EngineState::HotWater);
            let ff = if flowing {
                (self.flow_est * CP_WATER * (sp - self.cfg.inlet_temp_c).max(0.0))
                    / self.cfg.heater_power_w.max(1.0)
            } else {
                0.0
            };
            let mut gains = self.cfg.temp_pid.clone();
            if flowing {
                gains.kp *= self.cfg.flow_kp_scale;
            }
            self.heater_duty = self.temp_pid.update_split(&gains, sp, self.body_temp(), self.temp.get(), ff, dt);
            // Steam under load: the probe is on the body, which an open wand barely moves while
            // the water under it cools (the body-to-water gap carries the latent heat). The
            // pressure is the water's own temperature: sagging well under saturation at the
            // setpoint means a load, so heat flat out until the body reaches the setpoint.
            if self.state == EngineState::Steam
                && p_sat_gauge(sp) - p > self.cfg.safety.steam_boost_sag_bar
                && self.body_temp() < sp + 0.5
            {
                self.heater_duty = 1.0;
            }
        } else {
            self.heater_duty = 0.0;
            self.temp_pid.reset();
        }

        // Water observer: C_w dTw/dt = h (T_wall - Tw) - q c_p (Tw - T_in).
        if self.temp_valid() && self.cfg.brew_boost_h_w_k > 0.0 {
            let tb = self.body_temp();
            let tw = self.water_est.get_or_insert(tb);
            let q_in = if matches!(self.state, EngineState::Brewing | EngineState::HotWater) {
                self.flow_est
            } else {
                0.0
            };
            let h = self.cfg.brew_boost_h_w_k + self.cfg.brew_boost_h_flow_gain * q_in;
            let d = (h * (tb - *tw) - q_in * CP_WATER * (*tw - self.cfg.inlet_temp_c))
                / self.cfg.water_heat_capacity_j_k.max(1.0);
            *tw += d * dt;
            if !tw.is_finite() {
                self.water_est = None;   // an unstable estimate restarts from the wall reading
            }
        } else if !self.temp_valid() {
            self.water_est = None;
        }

        // Portafilter model: heated by the boiler through the lugs, by (or, if
        // it's hotter, cooling) the water flowing through it, losing heat to the
        // room. A flush therefore warms it, which a lag filter can't express.
        if self.temp_valid() {
            let c = &self.cfg;
            let wall = self.body_temp();
            let water = self.water_est.unwrap_or(wall);
            let g = *self.group_est.get_or_insert(wall);
            let flowing = matches!(self.state, EngineState::Brewing | EngineState::HotWater)
                && self.valve_open();
            let flow_w_k = if flowing && self.flow_est > 0.05 {
                let mcp = self.flow_est * CP_WATER;
                mcp * (1.0 - libm::expf(-c.group_flow_ua_w_k / mcp))
            } else {
                0.0
            };
            let q = c.group_h_boiler_w_k * (wall - g) + flow_w_k * (water - g)
                - c.group_loss_w_k * (g - c.inlet_temp_c);
            let ng = g + q / c.group_heat_capacity_j_k.max(1.0) * dt;
            self.group_est = if ng.is_finite() { Some(ng) } else { None };
        }

        // ---- pump ----
        self.target_pressure = f32::NAN;
        self.target_flow = f32::NAN;
        self.flow_cmd = 0.0;
        match self.state {
            EngineState::Brewing => {
                let Some(b) = self.brew.as_ref() else { return };
                if b.ended.is_some() {
                    self.pump_duty = 0.0;
                    return;
                }
                let phase = &self.profile.phases[b.phase];
                let t = (self.t - b.phase_start_t) as f32;
                let sp = phase.setpoint(b.phase_start_value, t);
                let gains = self.cfg.pressure_pid.clone();
                // never aim at (or over) the over-pressure trip, whatever the profile says
                let p_cap = (self.cfg.safety.max_pressure_bar - 0.5).max(0.0);
                let cmd = match phase.target {
                    Target::Pressure(_) => {
                        let sp = sp.min(p_cap);
                        self.target_pressure = sp;
                        let rate = match self.prev_target {
                            Some(prev) if dt > 0.0 => ((sp - prev) / dt).max(0.0),
                            _ => 0.0,
                        };
                        self.prev_target = Some(sp);
                        let ff = rate * self.cfg.pressure_ramp_ff_ml_per_bar;
                        let pid_out = self.pressure_pid.update(&gains, sp, p, ff, dt);
                        let lim = phase.limit.unwrap_or(f32::MAX);
                        let cmd = pid_out.min(lim);
                        // Back-calculation so the integrator doesn't wind past the limit.
                        self.pressure_pid.integral -= pid_out - cmd;
                        cmd
                    }
                    Target::Flow(_) => {
                        self.prev_target = None;
                        self.target_flow = sp;
                        match phase.limit {
                            Some(pmax) => {
                                let lim = self.pressure_pid.update(&gains, pmax.min(p_cap), p, 0.0, dt);
                                let cmd = sp.min(lim);
                                self.pressure_pid.integral -= lim - cmd;
                                cmd
                            }
                            None => sp,
                        }
                    }
                };
                self.brew.as_mut().unwrap().last_setpoint = sp;
                self.flow_cmd = cmd.max(0.0);
                self.pump_duty = pump::duty_for_flow(&self.cfg.pump, self.flow_cmd, p);
            }
            EngineState::HotWater => {
                self.pump_duty = self.cfg.hot_water_pump_duty;
            }
            _ => {
                self.pump_duty = 0.0;
                self.pressure_pid.reset();
                self.prev_target = None;
            }
        }
    }

    /// 0..1 group heat-soak: 1 when the estimate is within the ready band.
    fn heat_soak(&self) -> f32 {
        let (Some(g), true) = (self.group_est, self.temp_valid()) else {
            return 0.0;
        };
        let c = &self.cfg;
        let ta = c.inlet_temp_c;
        // Steady state with the boiler at setpoint and no flow.
        let g_ss = (c.group_h_boiler_w_k * self.brew_setpoint() + c.group_loss_w_k * ta)
            / (c.group_h_boiler_w_k + c.group_loss_w_k);
        let full = g_ss - c.group_ready_band_c;
        ((g - ta) / (full - ta)).clamp(0.0, 1.0)
    }

    fn valve_open(&self) -> bool {
        self.brew.as_ref().is_some_and(|b| b.ended.is_none())
    }

    fn status(&self, _p: f32) -> EngineStatus {
        let (phase, shot_t) = match &self.brew {
            Some(b) => {
                let end = b.ended.map(|e| e.1).unwrap_or(self.t);
                (b.phase as u8, (end - b.start_t) as f32)
            }
            None => (0xFF, 0.0),
        };
        EngineStatus {
            state: self.state,
            faults: self.faults,
            phase,
            temp_c: self.temp.get(),
            setpoint_c: self.setpoint(),
            pressure_bar: self.pressure_disp.value.unwrap_or(f32::NAN),
            target_pressure_bar: self.target_pressure,
            flow_ml_s: self.flow_est,
            target_flow_ml_s: self.target_flow,
            weight_g: self.cup_weight().unwrap_or(f32::NAN),
            shot_time_s: shot_t,
            heater_duty: self.heater_duty,
            pump_duty: self.pump_duty,
            boost_c: if self.temp_valid() {
                self.body_setpoint() - self.setpoint()
            } else {
                0.0
            },
            heat_soak: self.heat_soak(),
            water_c: self.water_est.unwrap_or(f32::NAN),
            group_c: self.group_est.unwrap_or(f32::NAN),
            standby_in_s: if self.awake && !self.busy() {
                (self.cfg.power.auto_standby_s() - (self.t - self.last_activity_t)).max(0.0) as f32
            } else {
                f32::NAN
            },
            missed_cycles: self.missed_cycles,
            frame_anomalies: self.frame_anomalies,
        }
    }
}

/// The heater output, behind a token. The heater bit in an [`ActuatorFrame`] comes only from
/// [`Heater::fire`], which needs a [`Permit`], and the only way to get a permit is [`permit`]:
/// no fault active, the machine awake (not in standby), and a valid boiler temperature. `Permit` has a private field,
/// so no code outside this module can make one: a new code path that forgets the safety checks
/// fails to compile instead of heating.
mod heat {
    use crate::control::SigmaDelta;

    /// Proof that the heater may run this cycle.
    pub struct Permit(());

    pub fn permit(faults: u16, awake: bool, temp_valid: bool) -> Option<Permit> {
        (faults == 0 && awake && temp_valid).then_some(Permit(()))
    }

    #[derive(Clone, Debug, Default)]
    pub struct Heater {
        sd: SigmaDelta,
    }

    impl Heater {
        /// This cycle's heater bit and the duty actually delivered. Without a permit: off, and the
        /// modulator restarts from zero, so no stored error can fire a cycle once heat is allowed.
        pub fn fire(&mut self, permit: Option<Permit>, duty: f32) -> (bool, f32) {
            match permit {
                Some(Permit(())) => {
                    let d = if duty.is_finite() { duty.clamp(0.0, 1.0) } else { 0.0 };
                    (self.sd.next(d), d)
                }
                None => {
                    self.sd.reset();
                    (false, 0.0)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensors::{pressure_to_mv, thermocouple_uv_for_c};

    /// The board's temperature in these tests (cold junction).
    const CJ_C: f32 = 35.0;

    /// An engine already switched on (the API's wake), as the tests before v50 assumed.
    fn awake(cfg: EngineConfig, profile: Profile) -> Engine {
        let mut e = Engine::new(cfg, profile);
        e.command(Command::Wake).unwrap();
        e
    }

    fn frame(cfg: &EngineConfig, k: u32, temp_c: f32, nominal_bar: f32, inputs: u8) -> SensorFrame {
        // `nominal_bar` is what the uncalibrated transfer function would read.
        let per_ns = (1e9 / cfg.mains_hz) as u64;
        SensorFrame {
            cycle: k,
            t_us: (k as u64 * per_ns + 500) / 1000,
            // the MCP3421 converts at 3.75 SPS: a fresh reading every 16th tick at 60 Hz
            tc_uv: (k % 16 == 0).then(|| thermocouple_uv_for_c(&cfg.thermocouple, temp_c, CJ_C).round() as i32),
            cj_cc: (k % 16 == 0).then_some((CJ_C * 100.0) as i16),
            pressure_mv: pressure_to_mv(&cfg.pressure_sensor, nominal_bar, 0.0).round() as u16,
            pressure_pp_mv: 15, // the ADC's sample noise: no strokes
            scale_mg: 0,
            inputs,
        }
    }

    #[test]
    fn stuck_reading_under_setpoint_latches_heater_ineffective() {
        // The reading freezes 4 C under setpoint: the PID keeps adding heat the reading never
        // shows. The energy balance must catch it; a real boiler would have risen far more.
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let hz = cfg.mains_hz as u32;
        let mut k = 0;
        for _ in 0..(400 * hz) {
            // pressure climbing as the sealed boiler heats (thermal expansion), as in the emulator
            let bar = (3.0 + k as f32 / hz as f32 * 0.012).min(8.0);
            e.tick(&frame(&cfg, k, 89.0, bar, 0));
            k += 1;
            if e.faults & fault::HEATER_INEFFECTIVE != 0 {
                break;
            }
        }
        assert!(e.faults & fault::HEATER_INEFFECTIVE != 0, "not latched after {} s, duty avg {}", k / hz, e.heater_duty_avg.get());
    }

    #[test]
    fn steady_at_setpoint_does_not_trip_heater_check() {
        // A reading sitting at setpoint with idle duty must never trip the energy balance.
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let hz = cfg.mains_hz as u32;
        for k in 0..(900 * hz) {
            e.tick(&frame(&cfg, k, cfg.brew_temp_c, 0.0, 0));
        }
        assert_eq!(e.faults & fault::HEATER_INEFFECTIVE, 0);
    }

    #[test]
    fn one_stroke_per_pump_cycle_and_flow_follows_stroke_fraction() {
        let cfg = EngineConfig {
            hot_water_pump_duty: 0.6,
            ..Default::default()
        };
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        for _ in 0..120 {
            e.tick(&frame(&cfg, k, 93.0, 0.0, 0));
            k += 1;
        }
        // Hot water: fixed duty, open wand (~0.5 bar of back-pressure).
        let mut strokes = 0;
        let mut last = ActuatorFrame::default();
        let n = 600;
        for _ in 0..n {
            last = e.tick(&frame(&cfg, k, 93.0, 0.5, input::WATER));
            strokes += last.pump as u32;
            k += 1;
        }
        assert_eq!(e.state(), EngineState::HotWater);
        // Sigma-delta: exactly duty x cycles, to within one stroke.
        assert!((strokes as i32 - 360).abs() <= 1, "{strokes} strokes");
        // Flow estimate = stroke fraction x pump curve at the line pressure.
        let expect = 0.6 * pump::max_flow_ml_s(&cfg.pump, 0.5);
        assert!(
            (last.status.flow_ml_s - expect).abs() < 0.05 * expect,
            "{} vs {expect}",
            last.status.flow_ml_s
        );
    }

    #[test]
    fn pumped_volume_counts_strokes() {
        // 60 Hz: each stroke at ~0 bar delivers curve(0)/60 ml.
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::flush(2.0));
        let mut k = 0;
        for _ in 0..100 {
            e.tick(&frame(&cfg, k, 93.0, 0.3, 0));
            k += 1;
        }
        e.command(Command::StartBrew).unwrap();
        let mut strokes = 0u32;
        let mut prev_pump = false;
        loop {
            let a = e.tick(&frame(&cfg, k, 93.0, 0.3, 0));
            // Strokes are executed the cycle after they are decided.
            strokes += prev_pump as u32;
            prev_pump = a.pump;
            k += 1;
            if a.status.state == EngineState::BrewDone || k > 1000 {
                break;
            }
        }
        let shot = e.last_shot().unwrap().1;
        let per_stroke = pump::max_flow_ml_s(&cfg.pump, 0.3) / cfg.mains_hz;
        let expect = strokes as f32 * per_stroke;
        assert!(strokes > 50, "{strokes}");
        assert!(
            (shot.pumped_ml - expect).abs() < per_stroke * 1.5,
            "{} vs {expect}",
            shot.pumped_ml
        );
    }

    #[test]
    fn brew_switch_waits_for_ready() {
        // Turned on while heating, the coffee switch arms the shot; it starts when the machine
        // reaches Ready, never before. Turned off while waiting, it cancels.
        let cfg = EngineConfig { ready_requires_heat_soak: false, ..Default::default() };
        let sp = cfg.brew_temp_c;
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        for _ in 0..120 {
            e.tick(&frame(&cfg, k, sp - 30.0, 0.0, 0));
            k += 1;
        }
        // switch on while cold: heating, no shot
        for _ in 0..600 {
            let a = e.tick(&frame(&cfg, k, sp - 30.0, 0.0, input::BREW));
            assert_ne!(a.status.state, EngineState::Brewing, "started while heating");
            k += 1;
        }
        // off and on again while still cold: still nothing
        e.tick(&frame(&cfg, k, sp - 30.0, 0.0, 0));
        k += 1;
        // switch held on while the boiler reaches the setpoint: the shot starts once Ready
        let mut seen_ready = false;
        let mut started = false;
        let mut temp = sp - 30.0;
        for _ in 0..(cfg.mains_hz as u32 * 600) {
            temp = (temp + 0.03).min(sp);   // ~2 C/s, like a real boiler heating
            let a = e.tick(&frame(&cfg, k, temp, 0.0, input::BREW));
            k += 1;
            match a.status.state {
                EngineState::Ready => seen_ready = true,
                EngineState::Brewing => {
                    assert!(seen_ready, "started before Ready");
                    started = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(started, "never started after Ready (seen_ready {seen_ready}, state {:?})", e.state());
        // a switch turned on and off while heating leaves nothing armed
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        for i in 0..200u32 {
            let on = (60..120).contains(&i);
            e.tick(&frame(&cfg, i, sp - 30.0, 0.0, if on { input::BREW } else { 0 }));
        }
        let mut k = 200;
        let mut temp = sp - 30.0;
        for _ in 0..(cfg.mains_hz as u32 * 600) {
            temp = (temp + 0.03).min(sp);
            let a = e.tick(&frame(&cfg, k, temp, 0.0, 0));
            k += 1;
            assert_ne!(a.status.state, EngineState::Brewing, "a cancelled switch still started a shot");
        }
    }

    fn zero_after_boot(temp_c: f32, nominal_bar: f32) -> f32 {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        for k in 0..60 {
            e.tick(&frame(&cfg, k, temp_c, nominal_bar, 0));
        }
        e.pressure_zero()
    }

    #[test]
    fn pressure_self_zero_only_when_physically_at_atmosphere() {
        // Cold, small drift: adopted.
        assert!((zero_after_boot(22.0, 0.2) - 0.2).abs() < 0.02);
        // Cold but 2 bar on the gauge: a stuck valve or bad sensor, not drift.
        assert_eq!(zero_after_boot(22.0, 2.0), 0.0);
        // Hot boiler after a quick power cycle: trapped pressure, refuse.
        assert_eq!(zero_after_boot(90.0, 0.2), 0.0);
        // Disabled.
        let cfg = EngineConfig {
            pressure_sensor: crate::config::PressureSensorConfig {
                auto_zero_s: 0.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        for k in 0..60 {
            e.tick(&frame(&cfg, k, 22.0, 0.2, 0));
        }
        assert_eq!(e.pressure_zero(), 0.0);
    }

    /// Ticks `e` from cycle `*k` for `secs`, with `f` editing each frame.
    fn run(e: &mut Engine, cfg: &EngineConfig, k: &mut u32, secs: f32, temp: f32, f: impl Fn(&mut SensorFrame)) {
        for _ in 0..(secs * cfg.mains_hz) as u32 {
            let mut fr = frame(cfg, *k, temp, 0.0, 0);
            f(&mut fr);
            e.tick(&fr);
            *k += 1;
        }
    }

    #[test]
    fn probe_faults_raise_after_debounce() {
        let cfg = EngineConfig::default();
        let open = |fr: &mut SensorFrame| fr.tc_uv = fr.tc_uv.map(|_| 90_000);
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run(&mut e, &cfg, &mut k, 1.0, 93.0, |_| {});
        assert!(e.temp_valid());
        // Under the 0.5 s debounce: no fault yet.
        run(&mut e, &cfg, &mut k, 0.3, 93.0, open);
        assert_eq!(e.faults() & fault::PROBE_OPEN, 0);
        run(&mut e, &cfg, &mut k, 0.6, 93.0, open);
        assert_ne!(e.faults() & fault::PROBE_OPEN, 0);
        assert_eq!(e.state(), EngineState::Fault);
        // fixed: clears on the next good conversion
        run(&mut e, &cfg, &mut k, 0.5, 93.0, |_| {});
        assert_eq!(e.faults() & fault::TEMP_SENSOR, 0);

        // Reversed: the probe's rise above the board reads as a fall.
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run(&mut e, &cfg, &mut k, 2.0, 93.0, |fr| fr.tc_uv = fr.tc_uv.map(|v| -v));
        assert_eq!(e.faults() & fault::TEMP_SENSOR, fault::PROBE_REVERSED);
    }

    #[test]
    fn heater_fires_only_with_a_permit() {
        let mut h = heat::Heater::default();
        // any fault, standby, or no valid temperature: no heat, even at full demand
        for (faults, awake, valid) in [(fault::OVER_PRESSURE, true, true), (0, false, true), (0, true, false)] {
            for _ in 0..10 {
                assert_eq!(h.fire(heat::permit(faults, awake, valid), 1.0), (false, 0.0));
            }
        }
        let (on, d) = h.fire(heat::permit(0, true, true), 1.0);
        assert!(on && d == 1.0);
        assert_eq!(h.fire(heat::permit(0, true, true), f32::NAN), (false, 0.0));
    }

    #[test]
    fn stuck_pump_from_pressure_rise_and_plateau() {
        let cfg = EngineConfig::default();
        let hz = cfg.mains_hz;
        let tick = |e: &mut Engine, k: &mut u32, bar: f32| {
            e.tick(&frame(&cfg, *k, 93.0, bar, 0));
            *k += 1;
        };
        // a slow thermal climb from 2 to 8 bar over a minute: no fault
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        for i in 0..(60.0 * hz) as u32 {
            tick(&mut e, &mut k, 2.0 + 6.0 * i as f32 / (60.0 * hz));
        }
        assert_eq!(e.faults() & fault::PUMP_STUCK_ON, 0);
        // 3 -> 9 bar in a second with no stroke commanded
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        for _ in 0..(5.0 * hz) as u32 {
            tick(&mut e, &mut k, 3.0);
        }
        for i in 0..(2.0 * hz) as u32 {
            tick(&mut e, &mut k, (3.0 + 6.0 * i as f32 / hz).min(9.2));
        }
        assert_ne!(e.faults() & fault::PUMP_STUCK_ON, 0);
        // already on the plateau (a triac that failed mid-shot): caught by the hold rule
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        for _ in 0..(4.0 * hz) as u32 {
            tick(&mut e, &mut k, 9.2);
        }
        assert_eq!(e.faults() & fault::PUMP_STUCK_ON, 0, "not before the hold time");
        for _ in 0..(3.0 * hz) as u32 {
            tick(&mut e, &mut k, 9.2);
        }
        assert_ne!(e.faults() & fault::PUMP_STUCK_ON, 0);
    }

    #[test]
    fn cold_boot_pressure_far_off_zero_is_a_sensor_fault() {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        for k in 0..120 {
            e.tick(&frame(&cfg, k, 22.0, 1.6, 0));
        }
        assert_ne!(e.faults() & fault::PRESSURE_SENSOR, 0);
        // a hot restart (boiler still holding pressure) is not judged
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        for k in 0..120 {
            e.tick(&frame(&cfg, k, 90.0, 1.6, 0));
        }
        assert_eq!(e.faults() & fault::PRESSURE_SENSOR, 0);
    }

    #[test]
    fn single_conversion_spikes_never_reach_the_reading() {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run(&mut e, &cfg, &mut k, 3.0, 93.0, |_| {});
        let before = e.temp.get();
        // every 4th conversion 10 C off (alternating sign): under the 12 C step filter
        for i in 0..40 {
            let spike = if i % 4 == 0 { if i % 8 == 0 { 10.0 } else { -10.0 } } else { 0.0 };
            run(&mut e, &cfg, &mut k, 16.0 / cfg.mains_hz, 93.0 + spike, |_| {});
            assert!((e.temp.get() - before).abs() < 0.05, "conversion {i}: {}", e.temp.get());
        }
    }

    #[test]
    fn lost_adc_or_cold_junction_faults_and_recovers() {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run(&mut e, &cfg, &mut k, 2.0, 93.0, |_| {});
        assert_eq!(e.faults(), 0);
        // MCP3421 stops answering: within ~1 s the temperature is invalid, heater off.
        run(&mut e, &cfg, &mut k, 0.8, 93.0, |fr| fr.tc_uv = None);
        assert_eq!(e.faults() & fault::TC_ADC, 0, "the ADC's own 0.27 s period is not a fault");
        run(&mut e, &cfg, &mut k, 0.5, 93.0, |fr| fr.tc_uv = None);
        assert_ne!(e.faults() & fault::TC_ADC, 0);
        assert!(!e.temp_valid());
        let a = e.tick(&frame(&cfg, k, 93.0, 0.0, 0));
        k += 1;
        assert!(!a.heater);
        run(&mut e, &cfg, &mut k, 0.6, 93.0, |_| {});
        assert_eq!(e.faults() & fault::TC_ADC, 0);
        assert!(e.temp_valid());
        // TMP117 missing...
        run(&mut e, &cfg, &mut k, 2.5, 93.0, |fr| fr.cj_cc = None);
        assert_ne!(e.faults() & fault::COLD_JUNCTION, 0);
        assert!(!e.temp_valid());
        run(&mut e, &cfg, &mut k, 0.6, 93.0, |_| {});
        assert_eq!(e.faults() & fault::COLD_JUNCTION, 0);
        // ...or reading nonsense (120 C: no board inside the machine gets there)
        run(&mut e, &cfg, &mut k, 2.5, 93.0, |fr| fr.cj_cc = fr.cj_cc.map(|_| 12_000));
        assert_ne!(e.faults() & fault::COLD_JUNCTION, 0);
    }

    #[test]
    fn shorted_probe_reads_the_board_and_heater_check_catches_it() {
        // Leads shorted at the plug: 0 uV, i.e. the probe "is" at the board's 35 C forever. The
        // PID runs flat out and the energy balance must flag it.
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        let hz = cfg.mains_hz as u32;
        for _ in 0..(300 * hz) {
            let mut fr = frame(&cfg, k, 0.0, 0.0, 0);
            fr.tc_uv = fr.tc_uv.map(|_| 0);
            e.tick(&fr);
            k += 1;
            if e.faults() & fault::HEATER_INEFFECTIVE != 0 {
                break;
            }
        }
        assert_ne!(e.faults() & fault::HEATER_INEFFECTIVE, 0, "not caught after {} s", k / hz);
        // the check arms 90 s after the last water flow (boot counts as flow), then needs one window
        assert!(k / hz <= 90 + cfg.safety.heater_ineffective_s as u32 + 5, "caught after {} s", k / hz);
    }


    // ---------------------------------------------------------------- v50 power / standby

    /// Run `secs` of frames at a fixed temperature and inputs; returns the last frame's output.
    fn run_for(e: &mut Engine, cfg: &EngineConfig, k: &mut u32, secs: f32, temp_c: f32, inputs: u8) -> ActuatorFrame {
        let mut a = ActuatorFrame::default();
        for _ in 0..((secs * cfg.mains_hz) as u32).max(1) {
            a = e.tick(&frame(cfg, *k, temp_c, 0.0, inputs));
            *k += 1;
        }
        a
    }

    fn assert_off(a: &ActuatorFrame, why: &str) {
        assert!(!a.heater && !a.pump && !a.valve, "output on: {why}");
        assert_eq!(a.lamps, [false; 3], "lamp on: {why}");
        assert_eq!(a.status.state, EngineState::Standby, "{why}");
    }

    #[test]
    fn boots_into_standby_whatever_the_switches_say() {
        // A power cut with every rocker left on: mains comes back and nothing may start.
        let cfg = EngineConfig { ready_requires_heat_soak: false, ..Default::default() };
        let all = input::POWER | input::BREW | input::STEAM;
        let mut e = Engine::new(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        // (hot to cold: a boiler warming in standby is a fault of its own, tested below)
        for t in [cfg.brew_temp_c, cfg.brew_temp_c - 5.0, cfg.brew_temp_c - 10.0] {
            for _ in 0..(cfg.mains_hz as u32 * 3) {
                let a = e.tick(&frame(&cfg, k, t, 0.0, all));
                k += 1;
                assert_off(&a, "switches on at boot");
            }
        }
        assert!(e.command(Command::StartBrew).is_err(), "start accepted in standby");
        run_for(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c - 10.0, all);
        // a start sent while off is not remembered for later
        let a = run_for(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c - 10.0, 0);
        assert_off(&a, "after the switches went off");
    }

    #[test]
    fn latching_rocker_wakes_and_sleeps() {
        let cfg = EngineConfig::default();
        let mut e = Engine::new(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        let a = run_for(&mut e, &cfg, &mut k, 2.0, 25.0, 0);
        assert_off(&a, "before the rocker");
        // rocker on: a cold boiler heats at once
        let a = run_for(&mut e, &cfg, &mut k, 0.5, 25.0, input::POWER);
        assert!(a.heater && a.status.state == EngineState::Heating);
        // rocker off: everything off at once
        let a = run_for(&mut e, &cfg, &mut k, 0.1, 25.0, 0);
        assert_off(&a, "rocker off");
        // back on wakes again
        let a = run_for(&mut e, &cfg, &mut k, 0.5, 25.0, input::POWER);
        assert!(a.heater && a.status.state == EngineState::Heating);
    }

    #[test]
    fn momentary_switch_press_wakes_hold_sleeps() {
        let mut cfg = EngineConfig::default();
        cfg.power.switch = PowerSwitch::Momentary;
        let mut e = Engine::new(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run_for(&mut e, &cfg, &mut k, 2.0, 25.0, 0);
        // a short press wakes
        run_for(&mut e, &cfg, &mut k, 0.2, 25.0, input::POWER);
        let a = run_for(&mut e, &cfg, &mut k, 1.0, 25.0, 0);
        assert_eq!(a.status.state, EngineState::Heating);
        // another short press while awake does nothing
        run_for(&mut e, &cfg, &mut k, 0.5, 25.0, input::POWER);
        let a = run_for(&mut e, &cfg, &mut k, 1.0, 25.0, 0);
        assert_eq!(a.status.state, EngineState::Heating);
        // held: off once the hold time has passed, and the release doesn't wake it again
        let a = run_for(&mut e, &cfg, &mut k, cfg.power.momentary_hold_s + 0.1, 25.0, input::POWER);
        assert_off(&a, "held press");
        let a = run_for(&mut e, &cfg, &mut k, 1.0, 25.0, 0);
        assert_off(&a, "after the release");
    }

    #[test]
    fn idle_timeout_drops_to_standby_even_in_steam_mode() {
        let mut cfg = EngineConfig { ready_requires_heat_soak: false, ..Default::default() };
        cfg.power.auto_standby_min = 5.0;
        let mut e = Engine::new(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        let hot = cfg.steam_temp_c;
        run_for(&mut e, &cfg, &mut k, 1.0, hot, 0);
        run_for(&mut e, &cfg, &mut k, 1.0, hot, input::POWER);
        // steam switch on and forgotten: still steaming at 4.5 min, asleep by 5 min
        let a = run_for(&mut e, &cfg, &mut k, 270.0, hot, input::POWER | input::STEAM);
        assert_eq!(a.status.state, EngineState::Steam);
        assert!(a.status.standby_in_s > 0.0 && a.status.standby_in_s <= 31.0, "countdown {}", a.status.standby_in_s);
        let a = run_for(&mut e, &cfg, &mut k, 31.0, hot, input::POWER | input::STEAM);
        assert_off(&a, "idle timeout in steam mode");
        // the rocker is still on: off and on again wakes it
        run_for(&mut e, &cfg, &mut k, 0.5, hot, input::STEAM);
        let a = run_for(&mut e, &cfg, &mut k, 0.5, hot, input::POWER | input::STEAM);
        assert_eq!(a.status.state, EngineState::Steam);
        // any switch moved restarts the countdown: 240 s, a steam blip, 120 s more is still awake
        run_for(&mut e, &cfg, &mut k, 240.0, hot, input::POWER);
        run_for(&mut e, &cfg, &mut k, 0.5, hot, input::POWER | input::STEAM);
        let a = run_for(&mut e, &cfg, &mut k, 120.0, hot, input::POWER);
        assert_ne!(a.status.state, EngineState::Standby, "a switch moving was activity");
        let a = run_for(&mut e, &cfg, &mut k, 181.0, hot, input::POWER);
        assert_off(&a, "5 min after the last switch");
    }

    #[test]
    fn brew_rocker_in_standby_wakes_without_arming_a_shot() {
        let cfg = EngineConfig { ready_requires_heat_soak: false, ..Default::default() };
        let mut e = Engine::new(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run_for(&mut e, &cfg, &mut k, 2.0, cfg.brew_temp_c, 0);
        // brew rocker on in standby, left on while the machine comes to temperature
        let a = run_for(&mut e, &cfg, &mut k, 60.0, cfg.brew_temp_c, input::BREW);
        assert!(a.status.state == EngineState::Ready || a.status.state == EngineState::Heating, "{:?}", a.status.state);
        assert!(!a.pump && !a.valve, "the waking brew rocker started a shot");
        // off and on again is a real brew request
        run_for(&mut e, &cfg, &mut k, 0.5, cfg.brew_temp_c, 0);
        let a = run_for(&mut e, &cfg, &mut k, 2.0, cfg.brew_temp_c, input::BREW);
        assert_eq!(a.status.state, EngineState::Brewing);
    }

    #[test]
    fn warming_in_standby_is_a_runaway() {
        // heater SSR failed shorted: the boiler warms with everything off
        let cfg = EngineConfig::default();
        let mut e = Engine::new(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run_for(&mut e, &cfg, &mut k, 5.0, 40.0, 0);
        let mut t = 40.0;
        let mut a = ActuatorFrame::default();
        for _ in 0..60 {
            t += 0.25;
            a = run_for(&mut e, &cfg, &mut k, 1.0, t, 0);
        }
        assert!(a.status.faults & fault::TEMP_RUNAWAY != 0, "15 C rise in standby not flagged");
        assert!(!a.heater);
    }

    #[test]
    fn api_wake_and_standby() {
        let cfg = EngineConfig::default();
        let mut e = Engine::new(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        run_for(&mut e, &cfg, &mut k, 2.0, 25.0, 0);
        e.command(Command::Wake).unwrap();
        let a = run_for(&mut e, &cfg, &mut k, 0.5, 25.0, 0);
        assert!(a.heater && a.status.state == EngineState::Heating);
        e.command(Command::Standby).unwrap();
        let a = run_for(&mut e, &cfg, &mut k, 0.5, 25.0, 0);
        assert_off(&a, "API standby");
    }
    // ---------------------------------------------------------------- audit fixes (v50 review)

    /// Awake and Ready at brew temperature, idle timeout 5 min.
    fn ready_engine(profile: Profile) -> (Engine, EngineConfig, u32) {
        let mut cfg = EngineConfig { ready_requires_heat_soak: false, ..Default::default() };
        cfg.power.auto_standby_min = 5.0;
        let mut e = awake(cfg.clone(), profile);
        let mut k = 0;
        let a = run_for(&mut e, &cfg, &mut k, 20.0, cfg.brew_temp_c, 0);
        assert_eq!(a.status.state, EngineState::Ready);
        (e, cfg, k)
    }

    fn tick_at(e: &mut Engine, cfg: &EngineConfig, k: &mut u32, secs: f32, temp: f32, bar: f32, inputs: u8) -> ActuatorFrame {
        let mut a = ActuatorFrame::default();
        for _ in 0..((secs * cfg.mains_hz) as u32).max(1) {
            a = e.tick(&frame(cfg, *k, temp, bar, inputs));
            *k += 1;
        }
        a
    }

    #[test]
    fn brew_switch_left_on_still_times_out_to_standby() {
        // A switch-started shot holds BrewDone while the switch stays on. That used to count as
        // busy forever: the boiler held brew temperature with nobody there.
        let mut pr = Profile::classic_9bar();
        pr.stop.max_time_s = Some(8.0);
        pr.stop.weight_g = None;
        let (mut e, cfg, mut k) = ready_engine(pr);
        let a = tick_at(&mut e, &cfg, &mut k, 2.0, cfg.brew_temp_c, 1.0, input::BREW);
        assert_eq!(a.status.state, EngineState::Brewing);
        let a = tick_at(&mut e, &cfg, &mut k, 10.0, cfg.brew_temp_c, 1.0, input::BREW);
        assert_eq!(a.status.state, EngineState::BrewDone);
        // the yield settles, then the idle countdown runs
        let a = tick_at(&mut e, &cfg, &mut k, cfg.yield_settle_s + 1.0, cfg.brew_temp_c, 0.0, input::BREW);
        assert!(a.status.standby_in_s.is_finite(), "no countdown after the yield settled");
        let a = tick_at(&mut e, &cfg, &mut k, 300.0, cfg.brew_temp_c, 0.0, input::BREW);
        assert_eq!(a.status.state, EngineState::Standby, "brew switch left on held the machine awake");
        assert!(!a.heater && !a.pump && !a.valve);
        // still on: stays asleep, no shot; off again: still asleep
        let a = tick_at(&mut e, &cfg, &mut k, 30.0, cfg.brew_temp_c, 0.0, input::BREW);
        assert_off(&a, "switch still on after the timeout");
        let a = tick_at(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c, 0.0, 0);
        assert_off(&a, "switch turned off in standby");
        // and turned on again it wakes the machine without pulling a shot
        let a = tick_at(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c, 0.0, input::BREW);
        assert!(!a.pump && !a.valve && a.status.state != EngineState::Standby);
    }

    #[test]
    fn flush_never_leaves_the_flush_profile_active() {
        let user = Profile::classic_9bar().name;
        // two flushes before a tick: the second is refused, the user's profile comes back
        let (mut e, cfg, mut k) = ready_engine(Profile::classic_9bar());
        e.command(Command::Flush(2.0)).unwrap();
        assert!(e.command(Command::Flush(2.0)).is_err());
        assert!(e.command(Command::Flush(f32::NAN)).is_err());
        tick_at(&mut e, &cfg, &mut k, 6.0, cfg.brew_temp_c, 0.5, 0);
        assert_ne!(e.state(), EngineState::Brewing);
        assert_eq!(e.profile.name, user);
        // a flush dropped before it starts: steam switch, fault, standby
        for case in 0..3 {
            let (mut e, cfg, mut k) = ready_engine(Profile::classic_9bar());
            e.command(Command::Flush(2.0)).unwrap();
            match case {
                0 => {
                    tick_at(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c, 0.0, input::STEAM);
                }
                1 => {
                    e.faults |= fault::NO_WATER;
                    tick_at(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c, 0.0, 0);
                }
                _ => {
                    e.command(Command::Standby).unwrap();
                    tick_at(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c, 0.0, 0);
                }
            }
            assert_ne!(e.state(), EngineState::Brewing, "case {case}");
            assert_eq!(e.profile.name, user, "case {case}: flush profile left active");
        }
        // a fault during a running flush
        let (mut e, cfg, mut k) = ready_engine(Profile::classic_9bar());
        e.command(Command::Flush(5.0)).unwrap();
        tick_at(&mut e, &cfg, &mut k, 1.0, cfg.brew_temp_c, 0.5, 0);
        assert_eq!(e.state(), EngineState::Brewing);
        e.faults |= fault::NO_WATER;
        tick_at(&mut e, &cfg, &mut k, 0.5, cfg.brew_temp_c, 0.5, 0);
        assert_eq!(e.profile.name, user, "fault mid-flush left the flush profile active");
        // a profile chosen while a flush is pending is the one that comes back
        let (mut e, cfg, mut k) = ready_engine(Profile::classic_9bar());
        e.command(Command::Flush(2.0)).unwrap();
        let mut other = Profile::classic_9bar();
        other.name = "other".into();
        e.command(Command::SetProfile(other)).unwrap();
        assert_eq!(e.profile.name, Profile::FLUSH_NAME);
        tick_at(&mut e, &cfg, &mut k, 6.0, cfg.brew_temp_c, 0.5, 0);
        assert_eq!(e.profile.name, "other");
    }

    #[test]
    fn dry_pump_is_caught_at_low_duty_and_mid_shot() {
        // hot water at 0.2 duty into an empty tank: the old check ignored any duty under 0.3
        let mut cfg = EngineConfig { hot_water_pump_duty: 0.2, ..Default::default() };
        cfg.power.auto_standby_min = 30.0;
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        tick_at(&mut e, &cfg, &mut k, 2.0, 93.0, 0.0, 0);
        let mut caught = None;
        for i in 0..(40 * 60) {
            let a = e.tick(&frame(&cfg, k, 93.0, 0.0, input::WATER));
            k += 1;
            if a.status.faults & fault::NO_WATER != 0 {
                caught = Some(i as f32 / 60.0);
                break;
            }
        }
        let t = caught.expect("dry pump at 0.2 duty not caught");
        assert!(t > cfg.safety.no_water_s, "{t}");
        // the same at the wand's real back-pressure (~0.6 bar per ml/s): no alarm
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        tick_at(&mut e, &cfg, &mut k, 2.0, 93.0, 0.0, 0);
        let a = tick_at(&mut e, &cfg, &mut k, 60.0, 93.0, 1.2, input::WATER);
        assert_eq!(a.status.faults & fault::NO_WATER, 0);
        // mid-shot: 9 bar built, then the tank runs dry and the line pressure collapses
        let mut pr = Profile::classic_9bar();
        pr.phases.drain(..3);
        pr.phases[0].limit = None;
        pr.stop.weight_g = None;
        let (mut e, cfg, mut k) = ready_engine(pr);
        e.command(Command::StartBrew).unwrap();
        let a = tick_at(&mut e, &cfg, &mut k, 15.0, cfg.brew_temp_c, 8.5, 0);
        assert_eq!(a.status.state, EngineState::Brewing);
        let a = tick_at(&mut e, &cfg, &mut k, 9.0, cfg.brew_temp_c, 0.0, 0);
        assert_ne!(a.status.faults & fault::NO_WATER, 0, "tank ran dry mid-shot, not caught");
        assert!(!a.pump && !a.valve);
    }

    #[test]
    fn slow_fill_at_low_pressure_is_not_dry() {
        // a 1.5 ml/s fill into a dry puck runs near 0 bar for ~20 s (headspace + absorption):
        // under the volume allowance, so no alarm
        let mut pr = Profile::classic_9bar();
        pr.phases[0].target = Target::Flow(1.5);
        pr.phases[0].exit = alloc::vec![crate::profile::Exit::TimeS(20.0)];
        let (mut e, cfg, mut k) = ready_engine(pr);
        e.command(Command::StartBrew).unwrap();
        let a = tick_at(&mut e, &cfg, &mut k, 20.0, cfg.brew_temp_c, 0.05, 0);
        assert_eq!(a.status.faults, 0);
        assert_eq!(a.status.state, EngineState::Brewing);
    }

    #[test]
    fn hot_water_stops_by_itself() {
        let mut cfg = EngineConfig { hot_water_max_s: 10.0, ..Default::default() };
        cfg.power.auto_standby_min = 30.0;
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        tick_at(&mut e, &cfg, &mut k, 2.0, 93.0, 0.0, 0);
        let a = tick_at(&mut e, &cfg, &mut k, 9.0, 93.0, 0.5, input::WATER);
        assert_eq!(a.status.state, EngineState::HotWater);
        let a = tick_at(&mut e, &cfg, &mut k, 1.5, 93.0, 0.5, input::WATER);
        assert_ne!(a.status.state, EngineState::HotWater, "hot water ran past hot_water_max_s");
        // switch still on: stays off
        let mut strokes = 0;
        for _ in 0..600 {
            let a = e.tick(&frame(&cfg, k, 93.0, 0.5, input::WATER));
            k += 1;
            strokes += a.pump as u32;
            assert_ne!(a.status.state, EngineState::HotWater);
        }
        assert_eq!(strokes, 0);
        // off and on again: more water
        tick_at(&mut e, &cfg, &mut k, 0.5, 93.0, 0.5, 0);
        let a = tick_at(&mut e, &cfg, &mut k, 1.0, 93.0, 0.5, input::WATER);
        assert_eq!(a.status.state, EngineState::HotWater);
    }

    #[test]
    fn heater_ineffective_clears_only_in_standby_and_relatches_fast() {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let hz = cfg.mains_hz as u32;
        let mut k = 0;
        // the reading frozen 4 C under setpoint (probe out of its seat)
        while e.faults & fault::HEATER_INEFFECTIVE == 0 {
            e.tick(&frame(&cfg, k, 89.0, 0.0, 0));
            k += 1;
            assert!(k < 400 * hz, "never latched");
        }
        // awake: refused, the latch stays
        assert!(e.command(Command::ClearFaults).is_err());
        e.tick(&frame(&cfg, k, 89.0, 0.0, 0));
        k += 1;
        assert_ne!(e.faults & fault::HEATER_INEFFECTIVE, 0);
        // off, clear, on: allowed; the still-stuck probe latches again well inside one window
        e.command(Command::Standby).unwrap();
        tick_at(&mut e, &cfg, &mut k, 1.0, 89.0, 0.0, 0);
        e.command(Command::ClearFaults).unwrap();
        e.command(Command::Wake).unwrap();
        let a = tick_at(&mut e, &cfg, &mut k, 1.0, 89.0, 0.0, 0);
        assert_eq!(a.status.state, EngineState::Heating);
        let woke = k;
        while e.faults & fault::HEATER_INEFFECTIVE == 0 {
            e.tick(&frame(&cfg, k, 89.0, 0.0, 0));
            k += 1;
            assert!(k - woke < 400 * hz, "never latched again");
        }
        let secs = (k - woke) / hz;
        assert!(secs < cfg.safety.heater_ineffective_s as u32 / 2, "relatched after {secs} s");
    }

    #[test]
    fn heater_check_window_slides() {
        // the fault starts mid-way through what used to be a fixed window: seen one window
        // later (plus a sample step), not at the end of the next fixed window
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let hz = cfg.mains_hz as u32;
        let mut k = 0;
        // 90 s arming, then healthy at setpoint (little heat) until just after where a fixed
        // window armed at 90 s would have restarted (210 s)
        let mut temp = 30.0f32;
        for _ in 0..(212 * hz) {
            temp = (temp + 1.0 / hz as f32).min(cfg.brew_temp_c);
            e.tick(&frame(&cfg, k, temp, 0.0, 0));
            k += 1;
        }
        assert_eq!(e.faults, 0);
        // probe falls out: the reading sticks 4 C low, the PID heats on
        let stuck_at = k;
        while e.faults & fault::HEATER_INEFFECTIVE == 0 {
            e.tick(&frame(&cfg, k, cfg.brew_temp_c - 4.0, 0.0, 0));
            k += 1;
            assert!(k - stuck_at < 400 * hz);
        }
        let secs = (k - stuck_at) as f32 / hz as f32;
        // a fixed window restarted at 210 s would only judge at 330 s (118 s in)
        assert!(secs < 0.75 * cfg.safety.heater_ineffective_s, "caught after {secs} s");
    }

    #[test]
    fn warming_with_the_heater_off_after_a_fault_is_a_runaway() {
        // the heater SSR shorted while the machine sits in a fault, awake: the old check ran in
        // Standby only
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        tick_at(&mut e, &cfg, &mut k, 5.0, 93.0, 0.0, 0);
        e.faults |= fault::NO_WATER;
        tick_at(&mut e, &cfg, &mut k, 2.0, 93.0, 0.0, 0);
        assert_eq!(e.state(), EngineState::Fault);
        let mut t = 93.0;
        // 13 C in a minute: under the steady-state runaway margin, over the heater-off rise
        for _ in 0..52 {
            t += 0.25;
            tick_at(&mut e, &cfg, &mut k, 1.0, t, 0.0, 0);
        }
        assert_ne!(e.faults & fault::TEMP_RUNAWAY, 0, "13 C rise with the heater off not flagged");
    }

    #[test]
    fn profile_pressure_is_held_under_the_trip() {
        let mut pr = Profile::classic_9bar();
        pr.phases = alloc::vec![crate::profile::Phase {
            name: "max".into(),
            target: Target::Pressure(11.0),
            transition: Default::default(),
            limit: None,
            exit: alloc::vec![],
        }];
        pr.validate().unwrap();
        let (mut e, cfg, mut k) = ready_engine(pr);
        e.command(Command::StartBrew).unwrap();
        let a = tick_at(&mut e, &cfg, &mut k, 2.0, cfg.brew_temp_c, 5.0, 0);
        assert!(a.status.target_pressure_bar <= cfg.safety.max_pressure_bar - 0.5, "{}", a.status.target_pressure_bar);
    }

    // ---------------------------------------------------------------- missed ticks

    #[test]
    fn missed_cycles_count_latched_strokes_and_time() {
        // Frames arrive every 3rd cycle (the loop late by 2 each time): every stroke of the gap
        // is counted, the shot clock runs on real time, the counter says so.
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::flush(4.0));
        let mut k = 0;
        tick_at(&mut e, &cfg, &mut k, 2.0, 93.0, 0.3, 0);
        e.command(Command::StartBrew).unwrap();
        let mut strokes = 0u32;
        let mut prev_pump = false;
        let start = k;
        let missed0 = e.missed_cycles;
        loop {
            let a = e.tick(&frame(&cfg, k, 93.0, 0.3, 0));
            if k > start {
                // the previous decision ran for the whole gap
                strokes += 3 * prev_pump as u32;
            }
            prev_pump = a.pump;
            if a.status.state == EngineState::BrewDone {
                break;
            }
            k += 3;
            assert!(k - start < 3000);
        }
        let shot = e.last_shot().unwrap().1;
        let per_stroke = pump::max_flow_ml_s(&cfg.pump, 0.3) / cfg.mains_hz;
        assert!(strokes > 50);
        assert!((shot.pumped_ml - strokes as f32 * per_stroke).abs() < per_stroke * 3.5, "{} vs {}", shot.pumped_ml, strokes as f32 * per_stroke);
        // the 4 s flush took 4 s of crystal time, not 4 s of ticks
        assert!((shot.duration_s - 4.0).abs() < 0.2, "{}", shot.duration_s);
        let ticks = (k - start) / 3;
        assert_eq!(e.missed_cycles - missed0, 2 * ticks);
        assert_eq!(e.faults, 0, "short gaps are not a stall");
    }

    #[test]
    fn missed_cycles_count_latched_heat() {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        let mut a = tick_at(&mut e, &cfg, &mut k, 2.0, 25.0, 0.0, 0);
        while !a.heater {
            a = e.tick(&frame(&cfg, k, 25.0, 0.0, 0));
            k += 1;
        }
        // the heater bit went out on; the loop is 20 cycles late
        let e0 = e.heater_energy_j;
        k += 19;
        e.tick(&frame(&cfg, k, 25.0, 0.0, 0));
        let got = e.heater_energy_j - e0;
        // 19 latched cycles at full power plus this tick's own decision
        let want = (19.0 + e.heater_duty) * cfg.heater_power_w / cfg.mains_hz;
        assert!((got as f32 - want).abs() < 1.0, "{got} vs {want}");
        assert_eq!(e.faults, 0);
    }

    #[test]
    fn long_gap_or_backwards_cycle_is_a_stall() {
        let cfg = EngineConfig::default();
        // 40 cycles (0.67 s) with nothing watching: heater off until someone clears it
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let mut k = 0;
        tick_at(&mut e, &cfg, &mut k, 2.0, 25.0, 0.0, 0);
        k += 40;
        let a = e.tick(&frame(&cfg, k, 25.0, 0.0, 0));
        assert_ne!(a.status.faults & fault::CONTROL_STALL, 0);
        assert!(!a.heater && !a.pump && !a.valve);
        assert_eq!(a.status.missed_cycles, 40);
        k += 1;
        let a = tick_at(&mut e, &cfg, &mut k, 1.0, 25.0, 0.0, 0);
        assert_ne!(a.status.faults & fault::CONTROL_STALL, 0, "the stall must latch");
        e.command(Command::ClearFaults).unwrap();
        let a = tick_at(&mut e, &cfg, &mut k, 0.5, 25.0, 0.0, 0);
        assert_eq!(a.status.faults, 0);
        assert!(a.heater);
        // a cycle count going backwards: flagged, no panic, time keeps moving forward
        let t_before = e.t;
        let a = e.tick(&frame(&cfg, k - 100, 25.0, 0.0, 0));
        assert_ne!(a.status.faults & fault::CONTROL_STALL, 0);
        assert_eq!(a.status.frame_anomalies, 1);
        assert!(e.t > t_before);
        assert!(!a.heater);
    }

    #[test]
    fn duplicate_frame_is_answered_once() {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::flush(4.0));
        let mut k = 0;
        tick_at(&mut e, &cfg, &mut k, 2.0, 93.0, 0.3, 0);
        e.command(Command::StartBrew).unwrap();
        tick_at(&mut e, &cfg, &mut k, 1.0, 93.0, 0.3, 0);
        let f = frame(&cfg, k, 93.0, 0.3, 0);
        let a = e.tick(&f);
        let pumped = e.brew.as_ref().unwrap().pumped_ml;
        let t = e.t;
        let b = e.tick(&f);
        assert_eq!((a.heater, a.pump, a.valve, a.cycle), (b.heater, b.pump, b.valve, b.cycle));
        assert_eq!(e.brew.as_ref().unwrap().pumped_ml, pumped);
        assert_eq!(e.t, t);
        assert_eq!(b.status.frame_anomalies, 1);
        assert_eq!(e.faults, 0);
    }

    #[test]
    fn cycle_counter_wraps_without_a_fault() {
        let cfg = EngineConfig::default();
        let mut e = awake(cfg.clone(), Profile::classic_9bar());
        let start = u32::MAX - 300;
        for i in 0..600u32 {
            let mut f = frame(&cfg, i, 93.0, 0.0, 0);
            f.cycle = start.wrapping_add(i);
            f.t_us += 1_000_000_000; // crystal time keeps counting up
            e.tick(&f);
        }
        assert_eq!(e.faults, 0);
        assert_eq!((e.missed_cycles, e.frame_anomalies), (0, 0));
    }
}
