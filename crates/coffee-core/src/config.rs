use alloc::vec;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};

/// All tunables of the engine. Every field has a sensible default for a Gaggia
/// Classic (Pro) with an Ulka E5 pump, so a partial TOML/JSON file is fine.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    /// Mains frequency (Hz): always 60 (US 120 V / 60 Hz only). The engine ticks once per mains cycle, so this sets
    /// the control period `dt = 1 / mains_hz` and the volume of one pump stroke.
    pub mains_hz: f32,
    pub brew_temp_c: f32,
    pub steam_temp_c: f32,
    pub hot_water_temp_c: f32,
    /// Nominal heater power at nominal mains voltage. Used for feed-forward.
    pub heater_power_w: f32,
    /// Temperature of water entering the boiler (reservoir), for brew feed-forward.
    pub inlet_temp_c: f32,
    /// Water (estimate) must stay within [setpoint - ready_band_c,
    /// setpoint + ready_over_c] for `ready_hold_s` to report Ready.
    pub ready_band_c: f32,
    /// Allowed overshoot for Ready: right after a shot the water sits a degree
    /// or two hot, which is fine to brew on.
    pub ready_over_c: f32,
    /// Also wait for the estimated group/portafilter heat-soak.
    pub ready_requires_heat_soak: bool,
    /// Warm-up boost: run the boiler this much above setpoint while the group
    /// is cold, to push heat into the portafilter faster...
    pub warmup_boost_c: f32,
    /// ...until the heat-soak estimate reaches this (0..1), then return to the
    /// setpoint so the water is back on target when the group is ready.
    pub warmup_boost_until: f32,
    pub ready_hold_s: f32,

    pub temp_pid: PidGains,
    /// Pressure loop: output is a *flow command* in ml/s, linearised through the pump
    /// model into a stroke duty.
    pub pressure_pid: PidGains,
    pub thermocouple: ThermocoupleConfig,
    pub pressure_sensor: PressureSensorConfig,
    pub pump: PumpConfig,
    pub safety: SafetyConfig,
    /// Front power switch and standby (v50: the controller is always on).
    pub power: PowerConfig,
    /// Built-in drip-tray scale (two load cells, dual HX711). Read by the board firmware.
    pub scale: ScaleConfig,
    /// Scale + drip latency compensation: stop when weight + rate * lag >= target.
    pub weight_lag_s: f32,
    /// Duty used for the hot-water function.
    pub hot_water_pump_duty: f32,
    /// Hot water stops by itself after this long (s), even with the switch still on: the pump
    /// never runs unbounded. The water switch must be turned off and on again for more.
    pub hot_water_max_s: f32,
    /// Boiler body <-> water conductance (W/K) used to predict how much hotter the
    /// body (where the probe is) must run to keep the *water* at setpoint while
    /// cold water flows in. 0 disables the boost. Calibrate with `coffee-emu fit`.
    pub brew_boost_h_w_k: f32,
    pub max_boost_c: f32,
    /// Extra wall<->water conductance per ml/s of throughflow (forced convection).
    pub brew_boost_h_flow_gain: f32,
    /// Proportional gain multiplier for the temperature loop while water flows
    /// (the idle gains are tuned for gentle holding).
    pub flow_kp_scale: f32,
    /// Fade the boost out over the predicted last N seconds of a shot, so heat
    /// stored in the boiler body doesn't overshoot the water after the shot.
    pub boost_taper_s: f32,
    /// Heat capacity of the boiler water (J/K): 136 ml x 4.186.
    pub water_heat_capacity_j_k: f32,
    /// Extra body-target degrees per degree of estimated water error while
    /// flowing (outer loop of the cascade).
    pub water_loop_gain: f32,
    /// Pressure loop setpoint-rate feed-forward (ml per bar): flow needed to
    /// follow a ramp through system + puck compliance.
    pub pressure_ramp_ff_ml_per_bar: f32,
    /// Portafilter thermal model (same heat paths as the emulator; copy fitted
    /// values here after calibration): heat capacity, conductance to the boiler
    /// through the lugs, loss to the room, and exchange with water flowing through.
    pub group_heat_capacity_j_k: f32,
    pub group_h_boiler_w_k: f32,
    pub group_loss_w_k: f32,
    pub group_flow_ua_w_k: f32,
    /// "Warm" = within this of the portafilter's steady-state temperature.
    pub group_ready_band_c: f32,
    /// After a shot, keep updating the yield while drips land (s).
    pub yield_settle_s: f32,
    /// Pressure/flow based exit conditions are ignored for this long after a phase
    /// starts (the valve vents trapped boiler pressure when it opens).
    pub exit_holdoff_s: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PidGains {
    pub kp: f32,
    pub ki: f32,
    pub kd: f32,
    /// Derivative filter time constant (s).
    pub d_tau_s: f32,
    pub out_min: f32,
    pub out_max: f32,
    /// Only integrate while |error| is below this (prevents wind-up during
    /// large transients such as a cold start).
    pub i_zone: f32,
    /// Clamp on the integral term's contribution.
    pub i_max: f32,
}

impl Default for PidGains {
    fn default() -> Self {
        Self {
            kp: 0.0,
            ki: 0.0,
            kd: 0.0,
            d_tau_s: 0.5,
            out_min: 0.0,
            out_max: 1.0,
            i_zone: f32::MAX,
            i_max: f32::MAX,
        }
    }
}

/// Boiler thermocouple: an ungrounded K-type, M4 screw-in probe in the brew-thermostat seat, its own
/// wires crimped into the board's GH socket (J5). MCP3421 (PGA 8, 18 bit, 2 uV/LSB, 3.75 SPS) reads
/// the EMF; a TMP117 at the socket reads the cold junction. The engine sees both raw.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ThermocoupleConfig {
    /// Measured EMF / true EMF from the input network: the 1k + 1k filter resistors against the
    /// MCP3421's differential input impedance (2.25 MOhm / PGA, typical: 281k at PGA 8) => 0.993.
    pub input_gain: f32,
    /// Two-point calibration applied after the type-K conversion: `T = gain * T_tc + offset`.
    /// See docs/CALIBRATION.md (room temperature + boiling water).
    pub cal_gain: f32,
    pub cal_offset_c: f32,
    /// EMF above this => probe or wire open. Open, the board's 10 MOhm bias drives the input to
    /// ~90 mV; a K-type at the boiler's worst (the 184 C thermal fuse) makes ~7.5 mV against the board.
    pub open_uv: f32,
    /// EMF below this => probe wires swapped in the plug (a reversed probe reads its rise above
    /// the board as a fall). -1.5 mV is ~37 C colder than the board: a cold boiler under a board
    /// still warm from the last session gets to ~-1 mV (20 C against 45 C), nothing gets further.
    /// A reversed probe crosses it once the boiler is ~37 C over the board, well before brew heat.
    pub reversed_uv: f32,
    /// No fresh conversion for this long => TC_ADC (the ADC converts every ~0.27 s).
    pub stale_s: f32,
    /// Cold-junction reading older than this => COLD_JUNCTION.
    pub cj_stale_s: f32,
    /// Cold-junction readings outside this range => COLD_JUNCTION: the board sits inside the
    /// machine, between a cold kitchen and a hot case.
    pub cj_min_c: f32,
    pub cj_max_c: f32,
    /// Measurement filter time constant (s).
    pub filter_tau_s: f32,
    /// Probe time constant against the boiler body (s): control compensates this lag. An M4
    /// screw-in junction threaded into the boiler responds in a few seconds; refine it from a
    /// heat-up log (`coffee-emu fit`).
    pub probe_lag_s: f32,
    /// A fault reading must persist this long before a sensor fault is raised.
    pub fault_debounce_s: f32,
}

impl Default for ThermocoupleConfig {
    fn default() -> Self {
        Self {
            input_gain: 0.993,
            cal_gain: 1.0,
            cal_offset_c: 0.0,
            open_uv: 15_000.0,
            reversed_uv: -1_500.0,
            stale_s: 1.0,
            cj_stale_s: 2.0,
            cj_min_c: -10.0,
            cj_max_c: 90.0,
            filter_tau_s: 0.3,
            probe_lag_s: 2.5,
            fault_debounce_s: 0.5,
        }
    }
}

/// 0.5-4.5 V ratiometric transducer on 5 V, read through the 47k/100k divider (147k: the TE M3200 wants > 100k).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PressureSensorConfig {
    /// Transducer full scale (bar). Gaggiuino's 0-1.2 MPa part => 12 bar.
    pub range_bar: f32,
    /// Output at 0 bar and at full scale, at the transducer (millivolts).
    pub v_zero_mv: f32,
    pub v_full_mv: f32,
    /// Divider ratio between the transducer and the ADC pin.
    pub divider: f32,
    /// Install calibration: `bar = span_gain * nominal_bar - zero_offset_bar`.
    /// `zero_offset_bar` is the nominal reading with the system open to air.
    pub zero_offset_bar: f32,
    pub span_gain: f32,
    /// Power-on self-zero: the first `auto_zero_s` of readings are averaged and,
    /// if they sit within `auto_zero_band_bar` of the install zero *and* the boiler
    /// is cold (below `auto_zero_max_temp_c`), replace the install zero offset.
    /// 0 disables it. See `Engine::update_pressure` for why both gates are needed.
    pub auto_zero_s: f32,
    pub auto_zero_band_bar: f32,
    pub auto_zero_max_temp_c: f32,
    /// Below this pin voltage the sensor is disconnected (a live transducer never
    /// outputs less than ~0.5 V x 2/3 = 333 mV).
    pub fault_low_mv: f32,
    pub filter_tau_s: f32,
}

impl Default for PressureSensorConfig {
    fn default() -> Self {
        Self {
            range_bar: 12.0, // Gaggiuino's 0-1.2 MPa transducer (BUY.md 7)
            v_zero_mv: 500.0,
            v_full_mv: 4500.0,
            divider: 100.0 / 147.0,
            zero_offset_bar: 0.0,
            span_gain: 1.0,
            auto_zero_s: 0.5,
            auto_zero_band_bar: 0.3,
            auto_zero_max_temp_c: 50.0,
            fault_low_mv: 200.0,
            filter_tau_s: 0.03,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PumpConfig {
    /// (bar, cc/min) points of the pump curve at rated voltage/frequency.
    /// Default: Ulka E5 datasheet ("Family Pump E", average flow rate table).
    pub curve: Vec<(f32, f32)>,
    /// Multiplier applied to the curve (calibrate from a real flow measurement).
    pub flow_scale: f32,
    /// Over-pressure valve, as the emulator models it: bleed back to the tank
    /// `k * w * softplus((p - crack) / w)` ml/s. US 120 V units ship a 9 bar OPV
    /// that opens gradually from ~7.7 bar, so at brew pressure part of what the
    /// pump pushes never reaches the puck. Set `opv_k_ml_s_per_bar = 0` to ignore it.
    /// Defaults match `models/gaggia_classic_pro_e24_120v.toml`; fit with a blind basket.
    pub opv_crack_bar: f32,
    pub opv_softness_bar: f32,
    pub opv_k_ml_s_per_bar: f32,
}

impl Default for PumpConfig {
    fn default() -> Self {
        Self {
            curve: vec![
                (0.0, 650.0),
                (2.0, 520.0),
                (4.0, 420.0),
                (6.0, 350.0),
                (7.0, 330.0),
                (8.0, 300.0),
                (10.0, 210.0),
                (12.0, 140.0),
                (14.0, 60.0),
                (15.0, 0.0),
            ],
            flow_scale: 1.0,
            opv_crack_bar: 8.6,
            opv_softness_bar: 0.9,
            opv_k_ml_s_per_bar: 4.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    pub max_temp_c: f32,
    pub max_pressure_bar: f32,
    pub over_pressure_s: f32,
    /// A single reading jumping by more than this from the filtered value is
    /// treated as a glitch and dropped.
    pub max_temp_step_c: f32,
    /// Readings rejected continuously for longer than this => TEMP_IMPLAUSIBLE.
    pub max_rejected_s: f32,
    /// HEATER_INEFFECTIVE energy-balance window (s): see the engine's safety checks.
    pub heater_ineffective_s: f32,
    /// Upper bounds on the boiler's heat capacity (J/K) and heat loss (W) for that check. The
    /// model has ~1.1 kJ/K and ~85-140 W at brew temperature; warm-up times reported for the
    /// Gaggia Classic (boiler plus the group bolted to it) imply up to ~3.5 kJ/K. These bounds sit
    /// above both, so a real boiler always rises faster than the check demands.
    pub heater_check_c_max_j_k: f32,
    pub heater_check_loss_max_w: f32,
    /// HEATER_INEFFECTIVE, fast: the reading falls faster than this (C/s) for `falling_under_heat_s`
    /// while the heater runs above 70 % duty into a still boiler (a detached probe).
    pub falling_under_heat_c_s: f32,
    pub falling_under_heat_s: f32,
    /// Steam: the body is never controlled above this, whatever `steam_temp_c` says. The stock
    /// steam thermostat is a ~145 C disc with a +-5 C tolerance; a part at the low end opens at
    /// 140 C and only closes again ~15 C lower, so a setpoint at or past it would cycle the
    /// boiler off and leave the water ~15 C short.
    pub steam_body_max_c: f32,
    /// Steam: pressure this far under saturation at the setpoint means the wand is drawing:
    /// full heat until the body reaches the setpoint.
    pub steam_boost_sag_bar: f32,
    /// Temperature this far above setpoint, with the heater off and still rising
    /// => TEMP_RUNAWAY (shorted heater triac).
    pub runaway_margin_c: f32,
    /// NO_WATER (empty tank / lost prime): the pump strokes (stroke-count delivery of at least
    /// 0.5 ml/s by the pump curve), yet the pressure stays under `no_water_bar` for `no_water_s`
    /// *and* the strokes should have delivered `no_water_ml` meanwhile. Water through an empty
    /// basket or the wand makes some back-pressure; the volume allowance covers a slow fill of
    /// the group headspace and a dry puck, which runs near 0 bar.
    pub no_water_s: f32,
    pub no_water_bar: f32,
    pub no_water_ml: f32,
    /// Mid-shot: once a brew or hot-water run has reached `no_water_collapse_from_bar`, the
    /// threshold above becomes `no_water_collapse_bar`. A tank that runs dry mid-shot leaves the
    /// boiler's residual (and, hot, saturation) pressure behind, so the pressure collapses to a
    /// few tenths of a bar rather than to zero; a stroking pump that can't hold 1 bar against a
    /// puck it was holding 4+ bar against moments before has no water.
    pub no_water_collapse_from_bar: f32,
    pub no_water_collapse_bar: f32,
    /// Hard ceiling on a brew, regardless of profile.
    pub max_brew_s: f32,
    /// PUMP_STUCK_ON, with no stroke commanded for over 1 s: the pressure rises at least this
    /// much within 1 s (a stroking pump takes a sealed boiler to the OPV in ~1 s; heat moves it
    /// ~0.05 bar/s at most)...
    pub pump_stuck_rise_bar: f32,
    /// ...or, valve closed, it holds above the OPV's crack point + 0.3 bar this long (only a pump's
    /// ~3 ml/s can hold it there against the bleeding OPV; heat makes ~0.03 ml/s).
    pub pump_stuck_hold_s: f32,
}

/// What kind of switch sits in the power position, wired to [`coffee_io::input::POWER`].
///
/// The controller is fed upstream of the switch (v50), so the switch never carries mains: it only
/// asks the engine to wake or sleep. Either way the machine boots into Standby (a power cut never
/// starts an unattended heat-up), and drops back to Standby after `auto_standby_min` of nothing
/// happening.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSwitch {
    /// The stock latching rocker: turning it on wakes the machine, turning it off sends it to
    /// Standby. After an auto-standby the rocker is still on, so it's turned off and on again to
    /// wake (the power lamp being out says so).
    #[default]
    Latching,
    /// A momentary (spring-return) switch or button: a press wakes the machine; held for
    /// `momentary_hold_s` while awake, it sends it to Standby.
    Momentary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PowerConfig {
    pub switch: PowerSwitch,
    /// Drop to Standby after this long with nothing happening: no shot, flush or hot water, no
    /// switch moved, no command. Steam mode counts as idle, so a forgotten steam switch times out
    /// too. Clamped to 5..=240 min: there's no "never".
    pub auto_standby_min: f32,
    /// In Standby the heater is off, so the boiler only cools. A rise this far above the coolest
    /// reading since entering Standby means the element is powered anyway (the heater SSR failed
    /// shorted): TEMP_RUNAWAY, so it shows. Only cutting the mains (unplug, smart plug) stops it.
    pub standby_rise_c: f32,
    /// Momentary switch: how long a press while awake must be held to mean "off".
    pub momentary_hold_s: f32,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self { switch: PowerSwitch::Latching, auto_standby_min: 60.0, standby_rise_c: 10.0, momentary_hold_s: 1.5 }
    }
}

impl PowerConfig {
    pub fn auto_standby_s(&self) -> f64 {
        let m = if self.auto_standby_min.is_finite() { self.auto_standby_min } else { 60.0 };
        m.clamp(5.0, 240.0) as f64 * 60.0
    }
}

/// Drip-tray scale: two load cells, each on its own HX711 channel (gain 128). Weight =
/// sum of (raw - zero) x mg_per_count. A 750 g, 1 mV/V cell reads ~2,860 counts/g at any HX711
/// supply (the input range scales with it), so 0.35 mg/count is the uncalibrated default; the sign
/// depends on how the cell is mounted. Calibrate each cell with a known weight (CALIBRATION.md).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ScaleConfig {
    pub mg_per_count: [f32; 2],
    pub zero: [i32; 2],
}

impl Default for ScaleConfig {
    fn default() -> Self {
        Self { mg_per_count: [0.35, 0.35], zero: [0, 0] }
    }
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            max_temp_c: 165.0,
            // under the 12 bar full scale (a reading pinned at full scale is still a trip) and over
            // the 120 V machine's 9 bar OPV plus its ~1.5 bar of overshoot on a blind basket
            max_pressure_bar: 11.0,
            over_pressure_s: 0.3,
            max_temp_step_c: 12.0,
            max_rejected_s: 1.5,
            heater_ineffective_s: 120.0,
            heater_check_c_max_j_k: 5000.0,
            heater_check_loss_max_w: 200.0,
            runaway_margin_c: 15.0,
            falling_under_heat_c_s: 0.5,
            falling_under_heat_s: 3.0,
            steam_body_max_c: 138.0,
            steam_boost_sag_bar: 0.4,
            no_water_s: 6.0,
            no_water_bar: 0.15,
            no_water_ml: 40.0,
            no_water_collapse_from_bar: 4.0,
            no_water_collapse_bar: 1.0,
            max_brew_s: 120.0,
            pump_stuck_rise_bar: 2.0,
            pump_stuck_hold_s: 5.0,
        }
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            mains_hz: 60.0,
            brew_temp_c: 93.0,
            steam_temp_c: 138.0,
            hot_water_temp_c: 95.0,
            heater_power_w: 1370.0,
            inlet_temp_c: 22.0,
            ready_band_c: 1.5,
            ready_over_c: 2.5,
            ready_requires_heat_soak: false,
            warmup_boost_c: 0.0,
            warmup_boost_until: 0.7,
            ready_hold_s: 5.0,
            temp_pid: PidGains {
                kp: 0.06,
                ki: 0.0015,
                // D acts on the plain reading (Pid::update_split), not on the lag-compensated one:
                // a D term on top of the lead would amplify probe noise into net heat
                kd: 0.6,
                d_tau_s: 2.0,
                out_min: 0.0,
                out_max: 1.0,
                i_zone: 3.0,
                i_max: 0.3,
            },
            pressure_pid: PidGains {
                kp: 2.5,
                // 8 (was 2.5): after a ramp the integral must rebuild the puck's steady flow; at 2.5
                // the first 3 s of a 9 bar hold sat ~0.2 bar low (0.4 worst). 8 halves the ramp lag
                // and the post-ramp dip with the same +-0.03 bar ripple (emulator sweep, 2026-11-05).
                ki: 8.0,
                kd: 0.0,
                d_tau_s: 0.05,
                out_min: 0.0,
                out_max: 15.0,
                i_zone: f32::MAX,
                i_max: 15.0,
            },
            thermocouple: ThermocoupleConfig::default(),
            pressure_sensor: PressureSensorConfig::default(),
            pump: PumpConfig::default(),
            safety: SafetyConfig::default(),
            power: PowerConfig::default(),
            scale: ScaleConfig::default(),
            weight_lag_s: 0.8,
            hot_water_pump_duty: 0.6,
            hot_water_max_s: 90.0,
            brew_boost_h_w_k: 45.0,
            max_boost_c: 16.0,
            brew_boost_h_flow_gain: 4.0,
            flow_kp_scale: 4.0,
            boost_taper_s: 8.0,
            water_heat_capacity_j_k: 570.0,
            water_loop_gain: 3.0,
            pressure_ramp_ff_ml_per_bar: 1.5,
            group_heat_capacity_j_k: 190.0,
            group_h_boiler_w_k: 1.2,
            group_loss_w_k: 0.25,
            group_flow_ua_w_k: 3.0,
            group_ready_band_c: 3.0,
            yield_settle_s: 4.0,
            exit_holdoff_s: 0.5,
        }
    }
}

/// Hard limits on every setting that guards the heater or the pressure, so no config (from the
/// API, a file or flash) can switch a safety off. Out-of-range or non-finite values are rejected.
impl EngineConfig {
    pub fn check(&self) -> Result<(), &'static str> {
        fn r(v: f32, lo: f32, hi: f32) -> bool {
            v.is_finite() && v >= lo && v <= hi
        }
        fn gains(g: &PidGains) -> bool {
            [g.kp, g.ki, g.kd, g.d_tau_s, g.i_max].iter().all(|v| r(*v, 0.0, 1e4)) && g.i_zone >= 0.0 // i_zone may be f32::MAX (always on)
        }
        let s = &self.safety;
        let n = &self.thermocouple;
        let t = &self.temp_pid;
        let p = &self.pressure_sensor;
        // The whole reading chain (input gain and calibration together) must stay within 5 C of the
        // uncalibrated type-K reading over the working range: each field range-checked alone still
        // allows combinations far enough off to push OVER_TEMP past the thermal fuse.
        let probe_ok = [25.0f32, 93.0, 140.0, 165.0].iter().all(|&c| {
            let cj = 40.0;
            let emf_uv = ((coffee_io::typek::emf_mv(c as f64) - coffee_io::typek::emf_mv(cj)) * 993.0) as f32;
            let read = crate::sensors::thermocouple_c(n, emf_uv, cj as f32);
            r(read - c, -5.0, 5.0)
        });
        let checks: &[(bool, &'static str)] = &[
            (probe_ok, "thermocouple settings read more than 5 C off the uncalibrated type-K reading"),
            (self.mains_hz == 60.0, "mains_hz must be 60 (US 120 V / 60 Hz only)"),
            (r(self.brew_temp_c, 60.0, 105.0), "brew_temp_c out of 60..105"),
            // the stock steam thermostat opens at about 145 C: a higher setpoint is never reached
            (r(self.steam_temp_c, 110.0, 142.0), "steam_temp_c out of 110..142"),
            (r(self.hot_water_temp_c, 60.0, 110.0), "hot_water_temp_c out of 60..110"),
            (r(self.warmup_boost_c, 0.0, 15.0), "warmup_boost_c out of 0..15"),
            (r(self.max_boost_c, 0.0, 20.0), "max_boost_c out of 0..20"),
            // above the steam thermostat (~145 C), below the thermal fuse (184 C)
            (r(s.max_temp_c, 100.0, 175.0), "safety.max_temp_c out of 100..175"),
            (r(s.max_pressure_bar, 1.0, 15.0), "safety.max_pressure_bar out of 1..15"),
            // a trip at or over full scale could never fire: the reading clips there
            (s.max_pressure_bar < p.range_bar, "safety.max_pressure_bar must be under pressure_sensor.range_bar"),
            (r(s.over_pressure_s, 0.0, 5.0), "safety.over_pressure_s out of 0..5"),
            (r(s.pump_stuck_rise_bar, 0.5, 5.0) && r(s.pump_stuck_hold_s, 1.0, 30.0), "safety.pump_stuck_* out of 0.5..5 bar / 1..30 s"),
            (r(s.heater_ineffective_s, 30.0, 300.0), "safety.heater_ineffective_s out of 30..300"),
            (r(s.heater_check_c_max_j_k, 800.0, 10000.0), "safety.heater_check_c_max_j_k out of 800..10000"),
            (r(s.heater_check_loss_max_w, 50.0, 300.0), "safety.heater_check_loss_max_w out of 50..300"),
            (r(s.runaway_margin_c, 1.0, 20.0), "safety.runaway_margin_c out of 1..20"),
            (r(s.falling_under_heat_c_s, 0.1, 3.0) && r(s.falling_under_heat_s, 1.0, 30.0),
                "safety.falling_under_heat_* out of 0.1..3 C/s / 1..30 s"),
            (r(s.steam_body_max_c, 110.0, 140.0) && r(s.steam_boost_sag_bar, 0.1, 2.0),
                "safety.steam_body_max_c out of 110..140 C or steam_boost_sag_bar out of 0.1..2 bar"),
            (r(s.max_temp_step_c, 0.5, 30.0) && r(s.max_rejected_s, 0.1, 10.0), "safety glitch filter out of range"),
            (r(s.max_brew_s, 5.0, 300.0), "safety.max_brew_s out of 5..300"),
            // no_water_bar 0 would switch the check off (a reading never goes under 0)
            (r(s.no_water_s, 1.0, 30.0) && r(s.no_water_bar, 0.05, 2.0) && r(s.no_water_ml, 5.0, 200.0),
                "safety no-water check out of range (1..30 s, 0.05..2 bar, 5..200 ml)"),
            (r(s.no_water_collapse_bar, 0.2, 3.0) && r(s.no_water_collapse_from_bar, 2.0, 11.0)
                && s.no_water_collapse_from_bar >= s.no_water_collapse_bar + 1.0,
                "safety.no_water_collapse_* out of range (0.2..3 bar below 2..11 bar, 1 bar apart)"),
            (r(self.hot_water_max_s, 5.0, 300.0), "hot_water_max_s out of 5..300"),
            // the idle timeout is clamped where it's used as well; a stored value outside is refused
            (r(self.power.auto_standby_min, 5.0, 240.0), "power.auto_standby_min out of 5..240"),
            // the heater-off rise check: under 2 C is probe noise and lag, over 30 C is no check
            (r(self.power.standby_rise_c, 2.0, 30.0), "power.standby_rise_c out of 2..30"),
            (r(self.power.momentary_hold_s, 0.3, 10.0), "power.momentary_hold_s out of 0.3..10"),
            (r(n.open_uv, 9_000.0, 50_000.0) && r(n.reversed_uv, -3_000.0, -300.0), "thermocouple fault thresholds out of range"),
            (r(n.stale_s, 0.5, 3.0) && r(n.cj_stale_s, 0.5, 5.0), "thermocouple stale timeouts out of 0.5..3 / 0.5..5 s"),
            (r(n.cj_min_c, -20.0, 10.0) && r(n.cj_max_c, 60.0, 100.0), "thermocouple cold-junction limits out of range"),
            (r(n.fault_debounce_s, 0.05, 2.0), "thermocouple.fault_debounce_s out of 0.05..2"),
            (r(n.filter_tau_s, 0.0, 3.0), "thermocouple.filter_tau_s out of 0..3"),
            (r(n.probe_lag_s, 0.0, 60.0), "thermocouple.probe_lag_s out of 0..60"),
            (r(n.cal_gain, 0.8, 1.2) && r(n.cal_offset_c, -15.0, 15.0) && r(n.input_gain, 0.9, 1.05), "thermocouple calibration out of range"),
            // out_min must stay 0: anything else forces heat whatever the reading says.
            (t.out_min == 0.0 && r(t.out_max, 0.3, 1.0), "temp_pid: out_min must be 0, out_max 0.3..1"),
            (gains(t) && gains(&self.pressure_pid), "pid gains must be finite, 0..1e4"),
            (r(self.pressure_pid.out_min, 0.0, 15.0) && r(self.pressure_pid.out_max, 0.0, 15.0)
                && self.pressure_pid.out_min <= self.pressure_pid.out_max, "pressure_pid output limits out of 0..15 or min > max"),
            // every model field that reaches the heater or pump must be finite and physical: a NaN
            // or runaway estimate would disable the energy-balance and runaway checks
            (r(self.inlet_temp_c, 0.0, 40.0), "inlet_temp_c out of 0..40"),
            (r(self.hot_water_pump_duty, 0.0, 1.0), "hot_water_pump_duty out of 0..1"),
            (r(self.brew_boost_h_w_k, 0.0, 500.0) && r(self.brew_boost_h_flow_gain, 0.0, 50.0), "brew boost conductance out of range"),
            (r(self.flow_kp_scale, 0.0, 10.0), "flow_kp_scale out of 0..10"),
            (r(self.water_heat_capacity_j_k, 100.0, 5000.0) && r(self.water_loop_gain, 0.0, 20.0), "water model out of range"),
            (r(self.boost_taper_s, 0.0, 60.0) && r(self.weight_lag_s, 0.0, 5.0), "boost taper / weight lag out of range"),
            (r(self.group_heat_capacity_j_k, 10.0, 5000.0) && r(self.group_h_boiler_w_k, 0.0, 50.0)
                && r(self.group_loss_w_k, 0.0, 10.0) && r(self.group_flow_ua_w_k, 0.0, 50.0)
                && r(self.group_ready_band_c, 0.0, 20.0), "group model out of range"),
            (r(self.ready_band_c, 0.1, 10.0) && r(self.ready_over_c, 0.1, 10.0) && r(self.ready_hold_s, 0.0, 120.0)
                && r(self.warmup_boost_until, 0.0, 1.0), "ready band out of range"),
            (r(self.pump.flow_scale, 0.2, 5.0)
                && r(self.pump.opv_crack_bar, 5.0, 14.0) && r(self.pump.opv_softness_bar, 0.05, 3.0) && r(self.pump.opv_k_ml_s_per_bar, 0.0, 20.0),
                "pump model out of range"),
            // The curve is interpolated by pressure: unsorted, it reads 0 flow between points and
            // the pressure loop would then ask for full duty. It must start with real flow at
            // its lowest pressure, every point finite.
            ((2..=32).contains(&self.pump.curve.len())
                && self.pump.curve.iter().all(|(b, f)| r(*b, 0.0, 20.0) && r(*f, 0.0, 2000.0))
                && self.pump.curve.windows(2).all(|w| w[1].0 > w[0].0)
                && self.pump.curve[0].1 >= 60.0,
                "pump curve: 2..32 points, pressures strictly increasing in 0..20 bar, flows 0..2000 cc/min, >= 60 cc/min at the first point"),
            (r(p.range_bar, 5.0, 30.0) && r(p.v_zero_mv, 300.0, 700.0) && r(p.v_full_mv, 4000.0, 5000.0), "pressure_sensor range out of limits"),
            (r(p.divider, 0.5, 0.8) && r(p.span_gain, 0.8, 1.2) && r(p.zero_offset_bar, -1.0, 1.0), "pressure_sensor calibration out of limits"),
            (r(p.fault_low_mv, 50.0, 450.0) && r(p.filter_tau_s, 0.0, 0.5), "pressure_sensor fault/filter out of limits"),
            (r(p.auto_zero_s, 0.0, 10.0) && r(p.auto_zero_band_bar, 0.0, 1.0) && r(p.auto_zero_max_temp_c, 20.0, 60.0), "pressure_sensor auto-zero out of limits"),
            // the energy-balance check counts heat from this number: it must be the real element's
            (r(self.heater_power_w, 1000.0, 1600.0) && self.heater_power_w > 3.0 * s.heater_check_loss_max_w,
                "heater_power_w out of 1000..1600 (or not well above the loss bound)"),
            (self.scale.mg_per_count.iter().all(|k| k.is_finite() && k.abs() >= 0.01 && k.abs() <= 10.0),
                "scale.mg_per_count out of +-0.01..10"),
            (r(self.pressure_ramp_ff_ml_per_bar, 0.0, 20.0) && r(self.yield_settle_s, 0.0, 30.0)
                && r(self.exit_holdoff_s, 0.0, 10.0), "brew timing / pressure feed-forward out of range"),
        ];
        match checks.iter().find(|(ok, _)| !ok) {
            Some((_, why)) => Err(why),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod check_tests {
    use super::*;

    #[test]
    fn default_config_passes_check() {
        EngineConfig::default().check().unwrap();
    }

    #[test]
    fn check_rejects_unsafe_fields() {
        let mut c = EngineConfig::default();
        c.thermocouple.fault_debounce_s = 1e6;
        assert!(c.check().is_err());
        let mut c = EngineConfig::default();
        c.thermocouple.open_uv = 1e6; // an open probe would never be seen
        assert!(c.check().is_err());
        let mut c = EngineConfig::default();
        c.temp_pid.kp = f32::NAN;
        assert!(c.check().is_err());
        // fields that reach the heater through the water/portafilter models (review round 5)
        let mut c = EngineConfig::default();
        c.brew_boost_h_w_k = 1e5;
        assert!(c.check().is_err());
        let mut c = EngineConfig::default();
        c.inlet_temp_c = -5000.0;
        assert!(c.check().is_err());
        let mut c = EngineConfig::default();
        c.flow_kp_scale = -1.0;
        assert!(c.check().is_err());
        let mut c = EngineConfig::default();
        c.pressure_pid.out_min = 10.0;
        c.pressure_pid.out_max = 5.0;
        assert!(c.check().is_err());
        let mut c = EngineConfig::default();
        c.temp_pid.out_min = 1.0;
        assert!(c.check().is_err());
        // review round 6: each field in range, together reading far low (OVER_TEMP past the fuse)
        let mut c = EngineConfig::default();
        c.thermocouple.input_gain = 1.05;
        c.thermocouple.cal_gain = 0.8;
        c.thermocouple.cal_offset_c = -10.0;
        assert!(c.check().is_err());
        // the over-pressure trip must sit under the transducer's full scale
        let mut c = EngineConfig::default();
        c.safety.max_pressure_bar = 12.0;
        assert!(c.check().is_err());
        // a real two-point calibration (a degree or two) is still accepted
        let mut c = EngineConfig::default();
        c.thermocouple.cal_gain = 1.02;
        c.thermocouple.cal_offset_c = -1.5;
        c.check().unwrap();
    }

    #[test]
    fn check_rejects_bad_power_and_pump_curve() {
        let bad: &[(&str, fn(&mut EngineConfig))] = &[
            ("standby_rise_c 1e30", |c| c.power.standby_rise_c = 1e30),
            ("standby_rise_c inf", |c| c.power.standby_rise_c = f32::INFINITY),
            ("standby_rise_c -1", |c| c.power.standby_rise_c = -1.0),
            ("standby_rise_c NaN", |c| c.power.standby_rise_c = f32::NAN),
            ("momentary_hold_s -1", |c| c.power.momentary_hold_s = -1.0),
            ("momentary_hold_s NaN", |c| c.power.momentary_hold_s = f32::NAN),
            ("auto_standby_min NaN", |c| c.power.auto_standby_min = f32::NAN),
            ("auto_standby_min 0", |c| c.power.auto_standby_min = 0.0),
            ("hot_water_max_s inf", |c| c.hot_water_max_s = f32::INFINITY),
            ("no_water_bar 0", |c| c.safety.no_water_bar = 0.0),
            ("no_water_ml NaN", |c| c.safety.no_water_ml = f32::NAN),
            ("pump curve unsorted", |c| c.pump.curve.swap(1, 2)),
            ("pump curve duplicate pressure", |c| c.pump.curve[1].0 = 0.0),
            ("pump curve one point", |c| c.pump.curve.truncate(1)),
            ("pump curve NaN flow", |c| c.pump.curve[3].1 = f32::NAN),
            ("pump curve no flow at 0 bar", |c| c.pump.curve[0].1 = 0.0),
        ];
        for (why, f) in bad {
            let mut c = EngineConfig::default();
            f(&mut c);
            assert!(c.check().is_err(), "accepted: {why}");
        }
    }

    #[test]
    fn every_float_field_rejects_nan() {
        // Walk the config as JSON: set each number in turn to a value no field accepts
        // (JSON has no NaN; 1e30 plays non-finite) and the check must refuse every one.
        let base = serde_json::to_value(EngineConfig::default()).unwrap();
        let mut paths = alloc::vec::Vec::new();
        fn walk(v: &serde_json::Value, path: alloc::string::String, out: &mut alloc::vec::Vec<alloc::string::String>) {
            match v {
                serde_json::Value::Object(m) => {
                    for (k, x) in m {
                        walk(x, alloc::format!("{path}/{k}"), out);
                    }
                }
                serde_json::Value::Array(a) => {
                    for (i, x) in a.iter().enumerate() {
                        walk(x, alloc::format!("{path}/{i}"), out);
                    }
                }
                serde_json::Value::Number(_) => out.push(path),
                _ => {}
            }
        }
        walk(&base, alloc::string::String::new(), &mut paths);
        // integers and fields where any finite value is harmless (raw scale zero counts; i_zone
        // and i_max are integration gates already bounded by out_max)
        let exempt = ["/scale/zero/0", "/scale/zero/1", "/temp_pid/i_zone", "/pressure_pid/i_zone"];
        for path in paths.iter().filter(|p| !exempt.contains(&p.as_str())) {
            for bad in [1e30f64, -1e30] {
                let mut v = base.clone();
                *v.pointer_mut(path).unwrap() = serde_json::json!(bad);
                let c: EngineConfig = serde_json::from_value(v).unwrap();
                assert!(c.check().is_err(), "{path} = {bad} accepted");
            }
        }
    }
}
