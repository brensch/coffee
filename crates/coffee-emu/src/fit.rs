//! Replay a real (or emulated) engine log open-loop through the model and fit
//! model parameters so the simulated sensors match the logged ones.
//!
//! The log is the binary `.clog` written by `coffee-engine --log` and streamed by
//! the firmware. Tick i holds the sensors the engine saw and the actuators it
//! commanded; replay feeds the actuators to the model and compares sensors.

use anyhow::{Context, Result, bail};
use coffee_io::{SensorFrame, input, typek};
use coffee_physics::{Actuators, Machine, ModelConfig};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct Row {
    pub t: f64,
    pub act: Actuators,
    pub inputs: u8,
    pub tc: Option<f64>,
    pub p: Option<f64>,
    pub scale: Option<f64>,
}

/// Converts raw sensor values to deg C / bar with a *fixed* sensor model (the
/// base model's), applied to the log and to the simulation alike. Fitting
/// `thermocouple.*` or `pressure_sensor.*` then moves only the simulated side.
#[derive(Clone, Debug)]
pub struct Decoder {
    tc: coffee_physics::config::Thermocouple,
    ps: coffee_physics::config::PressureSensor,
}

/// The last thermocouple conversion and cold-junction reading seen in a frame stream: the ADC
/// converts every ~16th tick, and the decoded temperature holds between conversions.
#[derive(Clone, Copy, Debug, Default)]
pub struct TcHold {
    tc_uv: Option<i32>,
    cj_cc: Option<i16>,
}

impl Decoder {
    pub fn new(cfg: &ModelConfig) -> Self {
        Self {
            tc: cfg.thermocouple.clone(),
            ps: cfg.pressure_sensor.clone(),
        }
    }
    /// Probe temperature, holding the last conversion. None before the first conversion and for
    /// open/reversed probes.
    pub fn temp_c(&self, hold: &mut TcHold, s: &SensorFrame) -> Option<f64> {
        hold.tc_uv = s.tc_uv.or(hold.tc_uv);
        hold.cj_cc = s.cj_cc.or(hold.cj_cc);
        let (uv, cc) = (hold.tc_uv?, hold.cj_cc?);
        if !(-1_500..15_000).contains(&uv) {
            return None;
        }
        Some(typek::hot_junction_c(uv as f64 / 1000.0 / self.tc.input_gain, cc as f64 / 100.0))
    }
    /// None when disconnected.
    pub fn bar(&self, mv: u16) -> Option<f64> {
        let v = mv as f64 / self.ps.divider;
        (mv >= 200).then(|| {
            (v - self.ps.v_zero_mv) / (self.ps.v_full_mv - self.ps.v_zero_mv) * self.ps.range_bar
        })
    }
}

/// Read a `.clog` (from `coffee-engine --log` or `coffee-emu capture`). Sensor
/// values are converted with `dec`.
pub fn load_log(path: &Path, dec: &Decoder) -> Result<Vec<Row>> {
    let mut hold = TcHold::default();
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let frames = coffee_node::tlog::read(&data);
    if frames.is_empty() {
        bail!("{} contains no log chunks", path.display());
    }
    let t0 = frames[0].0.t_us;
    Ok(frames
        .iter()
        .map(|(s, o)| Row {
            t: (s.t_us - t0) as f64 * 1e-6,
            act: Actuators {
                heater: o.heater,
                // .clog keeps one heater bit: the SSR only fires with the relay closed and
                // settled, so a logged heater cycle had its relay closed (replay can't see
                // the relay's idle closed time, which doesn't heat anything).
                heater_enable: o.heater,
                pump: o.pump,
                valve: o.valve,
            },
            inputs: s.inputs,
            tc: dec.temp_c(&mut hold, s),
            p: dec.bar(s.pressure_mv),
            scale: (s.inputs & input::SCALE_OK != 0).then(|| s.scale_mg as f64 / 1000.0),
        })
        .collect())
}

#[derive(Clone, Debug, Default)]
pub struct Simulated {
    pub tc: Vec<Option<f64>>,
    pub p: Vec<Option<f64>>,
    pub scale: Vec<Option<f64>>,
}

pub fn simulate(cfg: &ModelConfig, dec: &Decoder, rows: &[Row], seed: u64) -> Simulated {
    let mut cfg = cfg.clone();
    if let Some(t0) = rows.iter().find_map(|r| r.tc) {
        // The log reads the probe, which carries the placement offset.
        cfg.sim.initial_temp_c = t0 - cfg.thermocouple.offset_c;
    }
    let mut hold = TcHold::default();
    let mut m = Machine::new(cfg.clone(), seed);
    let mut out = Simulated::default();
    for r in rows {
        m.switch_brew = r.inputs & input::BREW != 0;
        m.switch_steam = r.inputs & input::STEAM != 0;
        m.switch_water = r.inputs & input::WATER != 0;
        let s = m.sensor_frame();
        out.tc.push(dec.temp_c(&mut hold, &s));
        out.p.push(dec.bar(s.pressure_mv));
        out.scale
            .push((s.inputs & input::SCALE_OK != 0).then(|| s.scale_mg as f64 / 1000.0));
        m.step_cycle(r.act);
    }
    out
}

#[derive(Clone, Copy, Debug)]
pub struct Weights {
    pub temp: f64,
    pub pressure: f64,
    pub weight: f64,
}

fn rmse(a: &[Option<f64>], b: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let mut s = 0.0;
    let mut n = 0usize;
    for (x, y) in a.iter().zip(b) {
        if let (Some(x), Some(y)) = (x, y) {
            s += (x - y) * (x - y);
            n += 1;
        }
    }
    (n > 0).then(|| (s / n as f64).sqrt())
}

/// Per-signal RMSE (C, bar, g) and the weighted normalised cost.
pub fn score(sim: &Simulated, rows: &[Row], w: Weights) -> (f64, [Option<f64>; 3]) {
    let et = rmse(&sim.tc, rows.iter().map(|r| r.tc));
    let ep = rmse(&sim.p, rows.iter().map(|r| r.p));
    let ew = rmse(&sim.scale, rows.iter().map(|r| r.scale));
    let mut cost = 0.0;
    let mut wsum = 0.0;
    for (e, wt, unit) in [
        (et, w.temp, 1.0),
        (ep, w.pressure, 0.2),
        (ew, w.weight, 1.0),
    ] {
        if let Some(e) = e
            && wt > 0.0
        {
            cost += wt * e / unit;
            wsum += wt;
        }
    }
    (
        if wsum > 0.0 {
            cost / wsum
        } else {
            f64::INFINITY
        },
        [et, ep, ew],
    )
}

/// Downhill simplex. Minimises `f` starting at `x0` with initial step `step`.
pub fn nelder_mead(
    f: &mut dyn FnMut(&[f64]) -> f64,
    x0: &[f64],
    step: f64,
    iters: usize,
    mut on_iter: impl FnMut(usize, f64),
) -> (Vec<f64>, f64) {
    let n = x0.len();
    let mut simplex: Vec<(Vec<f64>, f64)> = vec![];
    simplex.push((x0.to_vec(), f(x0)));
    for i in 0..n {
        let mut x = x0.to_vec();
        x[i] += step;
        let fx = f(&x);
        simplex.push((x, fx));
    }
    for it in 0..iters {
        simplex.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        on_iter(it, simplex[0].1);
        let spread = simplex[n].1 - simplex[0].1;
        if spread.abs() < 1e-6 {
            break;
        }
        let centroid: Vec<f64> = (0..n)
            .map(|j| simplex[..n].iter().map(|s| s.0[j]).sum::<f64>() / n as f64)
            .collect();
        let worst = simplex[n].clone();
        let lerp = |t: f64| -> Vec<f64> {
            (0..n)
                .map(|j| centroid[j] + t * (worst.0[j] - centroid[j]))
                .collect()
        };
        let xr = lerp(-1.0);
        let fr = f(&xr);
        if fr < simplex[0].1 {
            let xe = lerp(-2.0);
            let fe = f(&xe);
            simplex[n] = if fe < fr { (xe, fe) } else { (xr, fr) };
        } else if fr < simplex[n - 1].1 {
            simplex[n] = (xr, fr);
        } else {
            let (xc, fc) = if fr < worst.1 {
                let x = lerp(-0.5);
                let fx = f(&x);
                (x, fx)
            } else {
                let x = lerp(0.5);
                let fx = f(&x);
                (x, fx)
            };
            if fc < worst.1.min(fr) {
                simplex[n] = (xc, fc);
            } else {
                // shrink towards best
                let best = simplex[0].0.clone();
                for s in simplex.iter_mut().skip(1) {
                    for (x, b) in s.0.iter_mut().zip(&best) {
                        *x = b + 0.5 * (*x - b);
                    }
                    s.1 = f(&s.0);
                }
            }
        }
    }
    simplex.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    simplex.swap_remove(0)
}

pub struct FitResult {
    pub cfg: ModelConfig,
    pub before: (f64, [Option<f64>; 3]),
    pub after: (f64, [Option<f64>; 3]),
    pub params: Vec<(String, f64, f64)>,
}

/// Fit `params` (dotted model paths). Positive parameters are searched in log
/// space, so the simplex steps are relative (+/-25%).
pub fn fit(
    base: &ModelConfig,
    rows: &[Row],
    params: &[String],
    w: Weights,
    iters: usize,
    seed: u64,
    verbose: bool,
) -> Result<FitResult> {
    let init: Vec<f64> = params
        .iter()
        .map(|p| base.get_path(p))
        .collect::<Result<_>>()?;
    for (p, v) in params.iter().zip(&init) {
        if *v <= 0.0 {
            bail!("parameter `{p}` = {v}: only positive parameters can be fitted");
        }
    }
    let dec = Decoder::new(base);
    let before = score(&simulate(base, &dec, rows, seed), rows, w);
    let make = |x: &[f64]| -> Result<ModelConfig> {
        let mut c = base.clone();
        for ((p, v0), xi) in params.iter().zip(&init).zip(x) {
            c.set_path(p, v0 * xi.exp())?;
        }
        Ok(c)
    };
    let mut evals = 0usize;
    let mut f = |x: &[f64]| -> f64 {
        evals += 1;
        match make(x) {
            Ok(c) => score(&simulate(&c, &dec, rows, seed), rows, w).0,
            Err(_) => f64::INFINITY,
        }
    };
    let x0 = vec![0.0; params.len()];
    let (xbest, _) = nelder_mead(&mut f, &x0, 0.25, iters, |it, best| {
        if verbose {
            eprintln!("  iter {it:3}  cost {best:.4}");
        }
    });
    let cfg = make(&xbest)?;
    let after = score(&simulate(&cfg, &dec, rows, seed), rows, w);
    let params = params
        .iter()
        .zip(&init)
        .zip(&xbest)
        .map(|((p, v0), x)| (p.clone(), *v0, v0 * x.exp()))
        .collect();
    Ok(FitResult {
        cfg,
        before,
        after,
        params,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nelder_mead_finds_quadratic_min() {
        let mut f = |x: &[f64]| (x[0] - 1.0).powi(2) + 10.0 * (x[1] + 2.0).powi(2);
        let (x, fx) = nelder_mead(&mut f, &[0.0, 0.0], 0.5, 300, |_, _| {});
        assert!(fx < 1e-6, "{fx}");
        assert!((x[0] - 1.0).abs() < 1e-2 && (x[1] + 2.0).abs() < 1e-2);
    }

    /// Generate a synthetic "real" log from a known model, perturb the model, and
    /// check the fit recovers the true parameters.
    #[test]
    fn recovers_thermal_parameters() {
        let mut truth = ModelConfig::default();
        truth.thermal.boiler_mass_kg = 1.6;
        truth.thermal.loss_boiler_w_k = 0.8;
        // Bang-bang heater schedule: 90 s on, then 60 s off, then 30 s on.
        let mut rows = vec![];
        let dt = 1.0 / truth.mains.frequency_hz;
        let n = (180.0 / dt) as usize;
        for i in 0..n {
            let t = i as f64 * dt;
            let heater = t < 90.0 || (150.0..180.0).contains(&t);
            rows.push(Row {
                t,
                act: Actuators {
                    heater,
                    heater_enable: heater,
                    pump: false,
                    valve: false,
                },
                inputs: 0,
                tc: None,
                p: None,
                scale: None,
            });
        }
        let sim = simulate(&truth, &Decoder::new(&truth), &rows, 7);
        for (r, tc) in rows.iter_mut().zip(sim.tc) {
            r.tc = tc;
        }
        let mut guess = truth.clone();
        guess.thermal.boiler_mass_kg = 1.1;
        guess.thermal.loss_boiler_w_k = 0.5;
        let w = Weights {
            temp: 1.0,
            pressure: 0.0,
            weight: 0.0,
        };
        let r = fit(
            &guess,
            &rows,
            &[
                "thermal.boiler_mass_kg".into(),
                "thermal.loss_boiler_w_k".into(),
            ],
            w,
            60,
            7,
            false,
        )
        .unwrap();
        assert!(
            r.after.0 < r.before.0 * 0.3,
            "before {:?} after {:?}",
            r.before,
            r.after
        );
        let mass = r.cfg.thermal.boiler_mass_kg;
        assert!((mass - 1.6).abs() < 0.15, "fitted mass {mass}");
    }

    /// A front end whose gain is off (the ADC's input impedance varies part to part) and a
    /// probe that lags more than assumed show up in the thermocouple channel and are
    /// recoverable from a heat-up log.
    #[test]
    fn recovers_thermocouple_parameters() {
        let mut truth = ModelConfig::default();
        truth.thermocouple.input_gain = 0.96;
        truth.thermocouple.tau_s = 6.0;
        let dt = 1.0 / truth.mains.frequency_hz;
        let mut rows: Vec<Row> = (0..(150.0 / dt) as usize)
            .map(|i| Row {
                t: i as f64 * dt,
                act: Actuators {
                    heater: i as f64 * dt < 70.0,
                    heater_enable: i as f64 * dt < 70.0,
                    pump: false,
                    valve: false,
                },
                inputs: 0,
                tc: None,
                p: None,
                scale: None,
            })
            .collect();
        let dec = Decoder::new(&ModelConfig::default());
        let sim = simulate(&truth, &dec, &rows, 3);
        for (r, tc) in rows.iter_mut().zip(sim.tc) {
            r.tc = tc;
        }
        let mut guess = truth.clone();
        guess.thermocouple.input_gain = 0.993;
        guess.thermocouple.tau_s = 2.5;
        let w = Weights {
            temp: 1.0,
            pressure: 0.0,
            weight: 0.0,
        };
        let r = fit(
            &guess,
            &rows,
            &["thermocouple.input_gain".into(), "thermocouple.tau_s".into()],
            w,
            60,
            3,
            false,
        )
        .unwrap();
        let gain = r.cfg.thermocouple.input_gain;
        let tau = r.cfg.thermocouple.tau_s;
        assert!((gain - 0.96).abs() < 0.008, "gain {gain}");
        assert!((tau - 6.0).abs() < 1.5, "tau {tau}");
    }
}
