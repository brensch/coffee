//! Replay a real (or emulated) engine log open-loop through the model and fit
//! model parameters so the simulated sensors match the logged ones.
//!
//! The log is the binary `.clog` written by `coffee-engine --log` and streamed by
//! the firmware. Tick i holds the sensors the engine saw and the actuators it
//! commanded; replay feeds the actuators to the model and compares sensors.
//! Tick timestamps are honoured: a gap in the log (a late control loop, a dropped chunk) is
//! stepped as the real number of mains cycles with the last actuators latched (see
//! [`simulate`]). The fit searches within physically valid bounds ([`param_bounds`]), treats a
//! NaN/inf cost as +inf, and reports a finite-difference [`Sensitivity`] at the result so
//! parameters the log cannot identify are visible.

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
    /// Model time at which each row's sensors were read (s); equals the row's log time when
    /// the gaps were honoured.
    pub t: Vec<f64>,
    pub tc: Vec<Option<f64>>,
    pub p: Vec<Option<f64>>,
    pub scale: Vec<Option<f64>>,
}

/// Whole mains cycles between two log timestamps (at least 1: a repeated or backwards
/// timestamp is treated as the next cycle).
pub fn cycle_gap(t_prev: f64, t: f64, mains_hz: f64) -> u64 {
    let g = ((t - t_prev) * mains_hz).round();
    if g.is_finite() && g >= 1.0 { g as u64 } else { 1 }
}

/// Number of log gaps (more than one cycle between consecutive rows) and the longest (cycles).
pub fn log_gaps(rows: &[Row], mains_hz: f64) -> (usize, u64) {
    let mut n = 0;
    let mut longest = 0;
    for w in rows.windows(2) {
        let g = cycle_gap(w[0].t, w[1].t, mains_hz);
        if g > 1 {
            n += 1;
            longest = longest.max(g);
        }
    }
    (n, longest)
}

/// Replay `rows` open-loop through the model.
///
/// Timestamps are honoured: between row i and row i+1 the model steps
/// [`cycle_gap`]`(t_i, t_{i+1})` mains cycles, all with row i's actuators latched. That is the
/// firmware's contract for a late control loop: missed cycles are not replayed, the previous
/// ActuatorFrame stays on the outputs until the next frame is decided. The sensor frames of the
/// skipped cycles are generated (the ADCs keep converting) but discarded, as the log never had
/// them.
pub fn simulate(cfg: &ModelConfig, dec: &Decoder, rows: &[Row], seed: u64) -> Simulated {
    let mut cfg = cfg.clone();
    if let Some(t0) = rows.iter().find_map(|r| r.tc) {
        // The log reads the probe, which carries the placement offset.
        cfg.sim.initial_temp_c = t0 - cfg.thermocouple.offset_c;
    }
    let hz = cfg.mains.frequency_hz.max(1.0);
    let mut hold = TcHold::default();
    let mut m = Machine::new(cfg.clone(), seed);
    let mut out = Simulated::default();
    let mut prev: Option<&Row> = None;
    for r in rows {
        if let Some(p) = prev {
            let gap = cycle_gap(p.t, r.t, hz);
            for k in 0..gap {
                if k > 0 {
                    // a cycle the log skipped: the machine's sensors still sample it
                    m.sensor_frame();
                }
                m.step_cycle(p.act);
            }
        }
        m.switch_brew = r.inputs & input::BREW != 0;
        m.switch_steam = r.inputs & input::STEAM != 0;
        m.switch_water = r.inputs & input::WATER != 0;
        let s = m.sensor_frame();
        out.t.push(m.t);
        out.tc.push(dec.temp_c(&mut hold, &s));
        out.p.push(dec.bar(s.pressure_mv));
        out.scale
            .push((s.inputs & input::SCALE_OK != 0).then(|| s.scale_mg as f64 / 1000.0));
        prev = Some(r);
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

/// A cost the optimiser can order: NaN and infinities (a model that blew up, a parameter
/// set the config rejects) are +inf, never "equal" to a real cost.
pub fn sane_cost(c: f64) -> f64 {
    if c.is_finite() { c } else { f64::INFINITY }
}

fn by_cost(a: &(Vec<f64>, f64), b: &(Vec<f64>, f64)) -> std::cmp::Ordering {
    sane_cost(a.1).total_cmp(&sane_cost(b.1))
}

#[derive(Clone, Debug)]
pub struct NmResult {
    pub x: Vec<f64>,
    pub f: f64,
    /// Simplex iterations run (stops early when the simplex's costs agree to 1e-6).
    pub iters: usize,
    pub evals: usize,
    pub converged: bool,
}

/// Downhill simplex. Minimises `f` starting at `x0` with initial step `step`. Every point is
/// clamped into `bounds` (per coordinate, `(lo, hi)`) before it is evaluated, and every cost
/// goes through [`sane_cost`].
pub fn nelder_mead(
    f: &mut dyn FnMut(&[f64]) -> f64,
    x0: &[f64],
    step: f64,
    bounds: Option<&[(f64, f64)]>,
    iters: usize,
    mut on_iter: impl FnMut(usize, f64),
) -> NmResult {
    let n = x0.len();
    let mut evals = 0usize;
    let mut eval = |x: &mut Vec<f64>| -> f64 {
        if let Some(b) = bounds {
            for (xi, (lo, hi)) in x.iter_mut().zip(b) {
                *xi = xi.clamp(*lo, *hi);
            }
        }
        evals += 1;
        sane_cost(f(x))
    };
    let mut simplex: Vec<(Vec<f64>, f64)> = vec![];
    let mut x = x0.to_vec();
    let fx = eval(&mut x);
    simplex.push((x, fx));
    for i in 0..n {
        let mut x = x0.to_vec();
        x[i] += step;
        // A start on the upper bound: step the other way so the simplex isn't degenerate.
        if let Some(b) = bounds
            && x[i] > b[i].1
        {
            x[i] = x0[i] - step;
        }
        let fx = eval(&mut x);
        simplex.push((x, fx));
    }
    let mut it_done = 0;
    let mut converged = false;
    for it in 0..iters {
        simplex.sort_by(by_cost);
        on_iter(it, simplex[0].1);
        let spread = simplex[n].1 - simplex[0].1;
        if spread.is_finite() && spread.abs() < 1e-6 {
            converged = true;
            break;
        }
        it_done = it + 1;
        let centroid: Vec<f64> = (0..n)
            .map(|j| simplex[..n].iter().map(|s| s.0[j]).sum::<f64>() / n as f64)
            .collect();
        let worst = simplex[n].clone();
        let lerp = |t: f64| -> Vec<f64> {
            (0..n)
                .map(|j| centroid[j] + t * (worst.0[j] - centroid[j]))
                .collect()
        };
        let mut xr = lerp(-1.0);
        let fr = eval(&mut xr);
        if fr < simplex[0].1 {
            let mut xe = lerp(-2.0);
            let fe = eval(&mut xe);
            simplex[n] = if fe < fr { (xe, fe) } else { (xr, fr) };
        } else if fr < simplex[n - 1].1 {
            simplex[n] = (xr, fr);
        } else {
            let mut xc = if fr < worst.1 { lerp(-0.5) } else { lerp(0.5) };
            let fc = eval(&mut xc);
            if fc < worst.1.min(fr) {
                simplex[n] = (xc, fc);
            } else {
                // shrink towards best
                let best = simplex[0].0.clone();
                for s in simplex.iter_mut().skip(1) {
                    for (x, b) in s.0.iter_mut().zip(&best) {
                        *x = b + 0.5 * (*x - b);
                    }
                    s.1 = eval(&mut s.0);
                }
            }
        }
    }
    simplex.sort_by(by_cost);
    let (x, f) = simplex.swap_remove(0);
    NmResult {
        x,
        f,
        iters: it_done,
        evals,
        converged,
    }
}

/// Physically valid range of a model parameter (in its own units). Exact paths first, then
/// suffix rules; anything else with a positive start value is bounded to be positive.
pub fn param_bounds(path: &str, init: f64) -> (f64, f64) {
    let exact: &[(&str, (f64, f64))] = &[
        ("pump.wear", (0.1, 1.5)),
        ("thermocouple.input_gain", (0.5, 1.5)),
        ("thermocouple.board_rise_frac", (0.0, 1.0)),
        ("thermocouple.offset_c", (-30.0, 30.0)),
        ("thermocouple.noise_uv", (0.0, 1000.0)),
        ("thermal.boiler_capacity_ml", (20.0, 3000.0)),
        ("heater.power_w", (100.0, 5000.0)),
        ("hydraulics.compliance_ml_per_bar", (0.01, 50.0)),
        ("hydraulics.opv_crack_bar", (1.0, 16.0)),
        ("hydraulics.opv_softness_bar", (0.01, 5.0)),
        ("pressure_sensor.offset_bar", (-3.0, 3.0)),
        ("pressure_sensor.divider", (0.1, 1.0)),
        ("puck.grind", (0.05, 1000.0)),
        ("puck.swell_amp", (0.0, 5.0)),
        ("puck.absorb_g_per_g", (0.0, 5.0)),
        ("puck.solids_c0", (0.0, 1.0)),
        ("mains.voltage_v", (50.0, 300.0)),
        ("mains.frequency_hz", (45.0, 65.0)),
    ];
    if let Some((_, b)) = exact.iter().find(|(p, _)| *p == path) {
        return *b;
    }
    let leaf = path.rsplit('.').next().unwrap_or(path);
    let suffix: &[(&str, (f64, f64))] = &[
        ("_kg", (1e-3, 50.0)),
        ("_cp", (100.0, 5000.0)),     // J/(kg K): ~130 (lead) .. 4186 (water)
        ("_w_k", (0.0, 1e4)),         // conductances, losses: >= 0
        ("_w_k_per_ml_s", (0.0, 1e3)),
        ("tau_s", (1e-4, 7200.0)),    // time constants > 0
        ("_frac", (0.0, 1.0)),
        ("_c", (-50.0, 400.0)),       // temperatures
    ];
    if let Some((_, b)) = suffix.iter().find(|(s, _)| leaf.ends_with(s)) {
        return *b;
    }
    if init > 0.0 {
        (0.0, f64::INFINITY)
    } else {
        (f64::NEG_INFINITY, f64::INFINITY)
    }
}

/// One fitted parameter: where it starts, its bounds, and how the optimiser's coordinate maps
/// onto it. Positive parameters (lower bound >= 0) are searched in log space so steps are
/// relative; the rest linearly.
#[derive(Clone, Debug)]
pub struct Param {
    pub path: String,
    pub init: f64,
    pub lo: f64,
    pub hi: f64,
    log: bool,
    /// Linear coordinates only: units per optimiser unit.
    scale: f64,
}

impl Param {
    pub fn new(path: &str, init: f64) -> Self {
        let (lo, hi) = param_bounds(path, init);
        let log = init > 0.0 && lo >= 0.0;
        let scale = if init != 0.0 {
            init.abs()
        } else if (hi - lo).is_finite() {
            (hi - lo) * 0.1
        } else {
            1.0
        };
        Self {
            path: path.to_string(),
            init,
            lo,
            hi,
            log,
            scale,
        }
    }
    pub fn value(&self, x: f64) -> f64 {
        let v = if self.log {
            self.init * x.exp()
        } else {
            self.init + x * self.scale
        };
        v.clamp(self.lo, self.hi)
    }
    /// The optimiser-space box equivalent to `[lo, hi]`.
    pub fn x_bounds(&self) -> (f64, f64) {
        if self.log {
            let lo = if self.lo > 0.0 {
                (self.lo / self.init).ln()
            } else {
                // a ">= 0" bound: 1e-6 of the start value is as close to zero as we search
                (1e-6f64).ln()
            };
            (lo, (self.hi / self.init).ln())
        } else {
            (
                (self.lo - self.init) / self.scale,
                (self.hi - self.init) / self.scale,
            )
        }
    }
    /// Optimiser-space step for a +-`rel` relative change of the value at `x`.
    fn x_step(&self, x: f64, rel: f64) -> f64 {
        if self.log {
            (1.0 + rel).ln()
        } else {
            (self.value(x).abs().max(self.scale * 0.1) * rel) / self.scale
        }
    }
}

/// Crude identifiability report at the fitted point.
#[derive(Clone, Debug)]
pub struct Sensitivity {
    /// Per parameter: relative cost change at -5% and +5% of the value.
    pub rel_change: Vec<(f64, f64)>,
    /// Finite-difference Hessian of the cost in optimiser coordinates (per 5% step squared).
    pub hessian: Vec<Vec<f64>>,
    /// Pairs whose curvature correlation |H_ij| / sqrt(H_ii H_jj) exceeds 0.95: the cost
    /// only constrains a combination of them.
    pub collinear: Vec<(usize, usize, f64)>,
    /// Parameters the cost barely sees (a 5% change moves it by < 0.1%) or with non-positive
    /// curvature (not at a minimum along that axis).
    pub flat: Vec<usize>,
}

/// Finite-difference sensitivity of `f` at `x` with steps `h` (optimiser coordinates, one
/// per parameter, each worth ~5% of the value).
pub fn sensitivity(f: &mut dyn FnMut(&[f64]) -> f64, x: &[f64], h: &[f64]) -> Sensitivity {
    let n = x.len();
    let at = |f: &mut dyn FnMut(&[f64]) -> f64, d: &[(usize, f64)]| {
        let mut y = x.to_vec();
        for &(i, s) in d {
            y[i] += s;
        }
        sane_cost(f(&y))
    };
    let f0 = at(f, &[]);
    let mut rel_change = vec![];
    let mut fp = vec![0.0; n];
    let mut fm = vec![0.0; n];
    let mut hessian = vec![vec![0.0; n]; n];
    for i in 0..n {
        fp[i] = at(f, &[(i, h[i])]);
        fm[i] = at(f, &[(i, -h[i])]);
        let rel = |c: f64| (c - f0) / f0.abs().max(1e-12);
        rel_change.push((rel(fm[i]), rel(fp[i])));
        hessian[i][i] = (fp[i] - 2.0 * f0 + fm[i]) / (h[i] * h[i]);
    }
    for i in 0..n {
        for j in i + 1..n {
            let pp = at(f, &[(i, h[i]), (j, h[j])]);
            let pm = at(f, &[(i, h[i]), (j, -h[j])]);
            let mp = at(f, &[(i, -h[i]), (j, h[j])]);
            let mm = at(f, &[(i, -h[i]), (j, -h[j])]);
            let hij = (pp - pm - mp + mm) / (4.0 * h[i] * h[j]);
            hessian[i][j] = hij;
            hessian[j][i] = hij;
        }
    }
    let mut collinear = vec![];
    let mut flat = vec![];
    for i in 0..n {
        let (a, b) = rel_change[i];
        let tiny = a.abs().max(b.abs()) < 1e-3;
        if tiny || !(hessian[i][i] > 0.0) {
            flat.push(i);
        }
        for j in i + 1..n {
            let d = hessian[i][i] * hessian[j][j];
            if d > 0.0 {
                let r = hessian[i][j] / d.sqrt();
                if r.abs() > 0.95 {
                    collinear.push((i, j, r));
                }
            }
        }
    }
    Sensitivity {
        rel_change,
        hessian,
        collinear,
        flat,
    }
}

/// Whether a fit result is worth writing: a finite cost strictly (by more than rounding)
/// below the starting cost.
pub fn fit_improved(before: f64, after: f64) -> bool {
    after.is_finite() && (!before.is_finite() || after < before - 1e-9 * before.abs().max(1.0))
}

pub struct FitResult {
    pub cfg: ModelConfig,
    pub before: (f64, [Option<f64>; 3]),
    pub after: (f64, [Option<f64>; 3]),
    /// (path, start, fitted, (lo, hi))
    pub params: Vec<(String, f64, f64, (f64, f64))>,
    pub iters: usize,
    pub evals: usize,
    pub converged: bool,
    pub improved: bool,
    pub sens: Sensitivity,
}

/// Fit `params` (dotted model paths) within [`param_bounds`].
pub fn fit(
    base: &ModelConfig,
    rows: &[Row],
    params: &[String],
    w: Weights,
    iters: usize,
    seed: u64,
    verbose: bool,
) -> Result<FitResult> {
    let ps: Vec<Param> = params
        .iter()
        .map(|p| Ok(Param::new(p, base.get_path(p)?)))
        .collect::<Result<_>>()?;
    for p in &ps {
        if !(p.lo..=p.hi).contains(&p.init) {
            eprintln!(
                "warning: `{}` = {} is outside its valid range [{}, {}]; starting from the nearest bound",
                p.path, p.init, p.lo, p.hi
            );
        }
    }
    let dec = Decoder::new(base);
    let before = score(&simulate(base, &dec, rows, seed), rows, w);
    let make = |x: &[f64]| -> Result<ModelConfig> {
        let mut c = base.clone();
        for (p, xi) in ps.iter().zip(x) {
            c.set_path(&p.path, p.value(*xi))?;
        }
        Ok(c)
    };
    let mut f = |x: &[f64]| -> f64 {
        match make(x) {
            Ok(c) => score(&simulate(&c, &dec, rows, seed), rows, w).0,
            Err(_) => f64::INFINITY,
        }
    };
    let bounds: Vec<(f64, f64)> = ps.iter().map(|p| p.x_bounds()).collect();
    let x0: Vec<f64> = bounds.iter().map(|(lo, hi)| 0f64.clamp(*lo, *hi)).collect();
    let nm = nelder_mead(&mut f, &x0, 0.25, Some(&bounds), iters, |it, best| {
        if verbose {
            eprintln!("  iter {it:3}  cost {best:.4}");
        }
    });
    if verbose {
        eprintln!("  best cost {:.4} after {} iterations ({} model runs)", nm.f, nm.iters, nm.evals);
    }
    let h: Vec<f64> = ps.iter().zip(&nm.x).map(|(p, x)| p.x_step(*x, 0.05)).collect();
    let sens = sensitivity(&mut f, &nm.x, &h);
    let cfg = make(&nm.x)?;
    let after = score(&simulate(&cfg, &dec, rows, seed), rows, w);
    let improved = fit_improved(before.0, after.0);
    let params = ps
        .iter()
        .zip(&nm.x)
        .map(|(p, x)| (p.path.clone(), p.init, p.value(*x), (p.lo, p.hi)))
        .collect();
    Ok(FitResult {
        cfg,
        before,
        after,
        params,
        iters: nm.iters,
        evals: nm.evals,
        converged: nm.converged,
        improved,
        sens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nelder_mead_finds_quadratic_min() {
        let mut f = |x: &[f64]| (x[0] - 1.0).powi(2) + 10.0 * (x[1] + 2.0).powi(2);
        let r = nelder_mead(&mut f, &[0.0, 0.0], 0.5, None, 300, |_, _| {});
        let (x, fx) = (r.x, r.f);
        assert!(fx < 1e-6, "{fx}");
        assert!(r.converged && r.iters > 0 && r.evals > r.iters);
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

    #[test]
    fn nan_and_inf_costs_sort_last() {
        assert_eq!(sane_cost(f64::NAN), f64::INFINITY);
        assert_eq!(sane_cost(f64::NEG_INFINITY), f64::INFINITY);
        let mut v = vec![
            (vec![0.0], f64::NAN),
            (vec![1.0], 3.0),
            (vec![2.0], f64::INFINITY),
            (vec![3.0], 1.0),
        ];
        v.sort_by(by_cost);
        assert_eq!(v[0].1, 1.0);
        assert_eq!(v[1].1, 3.0);
        // A minimiser whose start's neighbours are NaN must not take NaN for a minimum.
        let mut f = |x: &[f64]| if x[0] > 0.3 { f64::NAN } else { (x[0] + 1.0).powi(2) };
        let r = nelder_mead(&mut f, &[0.0], 0.5, None, 200, |_, _| {});
        assert!(r.f.is_finite() && r.f < 1e-6, "{r:?}");
        assert!((r.x[0] + 1.0).abs() < 1e-2);
    }

    #[test]
    fn bounds_are_enforced() {
        // The unconstrained minimum (x = 5) lies outside the box: the optimiser stops at the wall
        // and never evaluates outside it.
        let mut outside = false;
        let mut f = |x: &[f64]| {
            outside |= !(-1.0..=1.0).contains(&x[0]);
            (x[0] - 5.0).powi(2)
        };
        let r = nelder_mead(&mut f, &[0.0], 0.5, Some(&[(-1.0, 1.0)]), 200, |_, _| {});
        assert!(!outside);
        assert!((r.x[0] - 1.0).abs() < 1e-6, "{r:?}");

        assert_eq!(param_bounds("pump.wear", 1.0), (0.1, 1.5));
        assert_eq!(param_bounds("thermal.boiler_mass_kg", 1.3).0, 1e-3);
        assert_eq!(param_bounds("thermal.loss_boiler_w_k", 0.5).0, 0.0);
        assert_eq!(param_bounds("thermocouple.board_rise_frac", 0.2), (0.0, 1.0));
        assert!(param_bounds("thermocouple.tau_s", 2.5).0 > 0.0);
        assert_eq!(param_bounds("puck.something_new", 3.0), (0.0, f64::INFINITY));
        // Mapped values never leave the bounds, however far the optimiser wanders.
        let p = Param::new("pump.wear", 1.0);
        assert_eq!(p.value(10.0), 1.5);
        assert_eq!(p.value(-10.0), 0.1);
        let (lo, hi) = p.x_bounds();
        assert!((p.value(lo) - 0.1).abs() < 1e-12 && (p.value(hi) - 1.5).abs() < 1e-12);
        // Zero-start or signed parameters are searched linearly within their range.
        let o = Param::new("thermocouple.offset_c", 0.0);
        assert_eq!(o.value(1e9), 30.0);
        assert!(o.value(0.1) > 0.0);
    }

    fn heater_rows(dt: f64, secs: f64) -> Vec<Row> {
        (0..(secs / dt) as usize)
            .map(|i| Row {
                t: i as f64 * dt,
                act: Actuators {
                    heater: true,
                    pump: false,
                    valve: false,
                },
                inputs: 0,
                tc: None,
                p: None,
                scale: None,
            })
            .collect()
    }

    #[test]
    fn replay_honours_log_timestamps() {
        let cfg = ModelConfig::default();
        let dt = 1.0 / cfg.mains.frequency_hz;
        let dec = Decoder::new(&cfg);
        let full = heater_rows(dt, 20.0);
        // Drop a 300 ms stall and a 2 s gap: the model must still sit at each row's time, and
        // the heater (latched on through the gaps, per the firmware contract) must deliver the
        // same heat, so the readings agree with the gap-free replay.
        let gappy: Vec<Row> = full
            .iter()
            .enumerate()
            .filter(|(i, _)| !(300..318).contains(i) && !(600..720).contains(i))
            .map(|(_, r)| r.clone())
            .collect();
        let hz = cfg.mains.frequency_hz;
        let (n_gaps, longest) = log_gaps(&gappy, hz);
        assert_eq!(n_gaps, 2);
        assert_eq!(longest, 121);
        let a = simulate(&cfg, &dec, &full, 1);
        let b = simulate(&cfg, &dec, &gappy, 1);
        for (r, t) in gappy.iter().zip(&b.t) {
            assert!((r.t - t).abs() < 1e-6, "row at {} simulated at {t}", r.t);
        }
        let last_a = a.tc.iter().rev().find_map(|x| *x).unwrap();
        let last_b = b.tc.iter().rev().find_map(|x| *x).unwrap();
        assert!((last_a - last_b).abs() < 0.2, "{last_a} vs {last_b}");
        assert_eq!(cycle_gap(1.0, 1.0, 60.0), 1);
        assert_eq!(cycle_gap(1.0, 0.5, 60.0), 1);
        assert_eq!(cycle_gap(0.0, 0.3, 60.0), 18);
    }

    #[test]
    fn no_improvement_is_not_written() {
        assert!(fit_improved(1.0, 0.5));
        assert!(!fit_improved(1.0, 1.0));
        assert!(!fit_improved(1.0, 1.2));
        assert!(!fit_improved(1.0, f64::NAN));
        assert!(!fit_improved(1.0, f64::INFINITY));
        assert!(fit_improved(f64::INFINITY, 3.0));
    }

    #[test]
    fn sensitivity_flags_collinear_and_flat_parameters() {
        let h = [0.05, 0.05, 0.05];
        // Only x0 + x1 matters; x2 does nothing.
        let mut f = |x: &[f64]| 1.0 + (x[0] + x[1]).powi(2) * 100.0;
        let s = sensitivity(&mut f, &[0.0, 0.0, 0.0], &h);
        assert!(s.collinear.iter().any(|&(i, j, r)| (i, j) == (0, 1) && r > 0.99), "{s:?}");
        assert_eq!(s.flat, vec![2]);
        // Independent parameters: neither flagged.
        let mut g = |x: &[f64]| 1.0 + x[0].powi(2) * 100.0 + x[1].powi(2) * 50.0 + x[2].powi(2);
        let s = sensitivity(&mut g, &[0.0, 0.0, 0.0], &h);
        assert!(s.collinear.is_empty() && s.flat.is_empty(), "{s:?}");
        assert!((s.hessian[0][0] - 200.0).abs() < 1e-6);
        assert!(s.rel_change[0].0 > 0.2 && s.rel_change[0].1 > 0.2);
    }

    #[test]
    fn fit_reports_iterations_and_sensitivity() {
        let truth = ModelConfig::default();
        let dt = 1.0 / truth.mains.frequency_hz;
        let mut rows = heater_rows(dt, 60.0);
        let sim = simulate(&truth, &Decoder::new(&truth), &rows, 5);
        for (r, tc) in rows.iter_mut().zip(sim.tc) {
            r.tc = tc;
        }
        let w = Weights {
            temp: 1.0,
            pressure: 0.0,
            weight: 0.0,
        };
        // A heat-up log sees the heater power but not the grind: the grind comes out flat.
        let r = fit(
            &truth,
            &rows,
            &["heater.power_w".into(), "puck.grind".into()],
            w,
            8,
            5,
            false,
        )
        .unwrap();
        assert!(r.iters > 0 && r.evals > r.iters);
        assert_eq!(r.sens.rel_change.len(), 2);
        assert_eq!(r.sens.flat, vec![1], "{:?}", r.sens);
        // Fitting only what the log can't see cannot improve it, so nothing is written.
        let r = fit(&truth, &rows, &["puck.grind".into()], w, 8, 5, false).unwrap();
        assert!(!r.improved, "{} -> {}", r.before.0, r.after.0);
    }
}
