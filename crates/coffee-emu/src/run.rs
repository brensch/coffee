//! Batch scenario runs: as fast as the engine can answer.

use crate::link::EngineLink;
use crate::world::Sim;
use anyhow::{Context, Result};
use coffee_physics::{Actuators, Machine, ModelConfig};
use coffee_scenario::{Outcome, Report, Runner, World};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_TRACE: &[&str] = &[
    "time",
    "boiler.temp",
    "boiler.water_temp",
    "probe.temp",
    "brew.water_temp",
    "portafilter.temp",
    "hydraulics.pressure",
    "pump.flow",
    "puck.flow",
    "cup.mass",
    "heater.power",
    "engine.state",
    "engine.faults",
    "engine.temp",
    "engine.setpoint",
    "engine.pressure",
    "engine.target_pressure",
    "engine.flow",
    "engine.weight",
    "engine.phase",
];

pub struct RunOpts {
    pub engine: PathBuf,
    pub trace: Option<PathBuf>,
    pub default_model: PathBuf,
    pub verbose_engine: bool,
}

pub fn load_model(
    scenario_path: &Path,
    machine: Option<&str>,
    default_model: &Path,
) -> Result<ModelConfig> {
    let path = match machine {
        Some(m) => {
            let rel = scenario_path.parent().unwrap_or(Path::new(".")).join(m);
            if rel.exists() { rel } else { PathBuf::from(m) }
        }
        None => default_model.to_path_buf(),
    };
    ModelConfig::load(&path)
}

/// Run a scenario file once per variant (its `sweep` lines, and `seeds` if given, which
/// replaces any `sweep seed`). Returns (variant label, report); the label is empty for a
/// scenario without sweeps.
pub fn run_file_variants(
    path: &Path,
    opts: &RunOpts,
    seeds: Option<&[u64]>,
) -> Result<Vec<(String, Result<Report>)>> {
    let src =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut sc = coffee_scenario::parse(&src).with_context(|| format!("in {}", path.display()))?;
    if let Some(seeds) = seeds {
        sc.sweeps.retain(|s| s.path.is_some());
        sc.sweeps.insert(
            0,
            coffee_scenario::ast::Sweep {
                path: None,
                values: seeds.iter().map(|&s| s as f64).collect(),
            },
        );
    }
    let variants = sc.variants();
    let many = variants.len() > 1;
    let mut out = vec![];
    for (i, (label, seed, model)) in variants.into_iter().enumerate() {
        let mut v = sc.clone();
        v.seed = seed;
        v.model = model;
        v.sweeps.clear();
        if many {
            v.name = format!("{} [{label}]", v.name);
        }
        let trace = opts.trace.as_ref().map(|t| {
            if many {
                let stem = t.file_stem().unwrap_or_default().to_string_lossy();
                t.with_file_name(format!("{stem}.v{i}.csv"))
            } else {
                t.clone()
            }
        });
        let o = RunOpts {
            engine: opts.engine.clone(),
            trace,
            default_model: opts.default_model.clone(),
            verbose_engine: opts.verbose_engine,
        };
        out.push((label, run_scenario(path, v, &o)));
    }
    Ok(out)
}

fn spawn(opts: &RunOpts, args: &[String], sim: &Sim) -> Result<EngineLink> {
    EngineLink::spawn(
        &opts.engine,
        args,
        !opts.verbose_engine,
        sim.m.cfg.mains.frequency_hz.round() as u8,
    )
}

/// Small deterministic generator for random stalls (xorshift64*).
struct Jitter(u64);
impl Jitter {
    fn next_f64(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
    }
}

pub fn run_scenario(path: &Path, sc: coffee_scenario::Scenario, opts: &RunOpts) -> Result<Report> {
    let mut cfg = load_model(path, sc.machine.as_deref(), &opts.default_model)?;
    for (p, v) in &sc.model {
        cfg.set_path(p, *v)
            .with_context(|| format!("model override `{p}`"))?;
    }
    let mut sim = Sim::new(Machine::new(cfg, sc.seed));
    let mut jitter = Jitter(sc.seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let trace_cols: Vec<String> = if sc.trace.is_empty() {
        DEFAULT_TRACE.iter().map(|s| s.to_string()).collect()
    } else {
        sc.trace.clone()
    };
    let trace_every = sc.trace_every_s;
    let duration = sc.duration_s;
    let engine_args = sc.engine_args.clone();
    let mut runner = Runner::new(sc, &sim)?;

    let mut trace = match &opts.trace {
        Some(p) => {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d).ok();
            }
            let mut f = std::io::BufWriter::new(std::fs::File::create(p)?);
            writeln!(f, "{}", trace_cols.join(","))?;
            Some(f)
        }
        None => None,
    };

    let mut link = Some(spawn(opts, &engine_args, &sim)?);
    sim.engine_connected = true;
    // Actions at 0 s set the scene the controller boots into (a rocker left on through a power
    // cut is already closed in the first sensor frame, a position rather than a request).
    runner.step(0.0, &mut sim)?;
    let mut next_trace = 0.0;
    // The engine's own cycle counter and clock start at its boot (a restart resets them).
    let mut base_cycle: u32 = 0;
    let mut base_us: u64 = 0;
    let mut latched = Actuators::default();
    loop {
        let mut s = sim.m.sensor_frame();
        let hz = sim.m.cfg.mains.frequency_hz;
        let now = sim.m.t;
        let tm = &mut sim.timing;
        // Warm restart: the engine process dies; the outputs drop (gate pull-downs) for the
        // boot time, then a fresh process starts against the hot machine.
        if let Some(boot_s) = tm.restart.take() {
            // dropping the link kills the process
            link = None;
            tm.booting_left = ((boot_s * hz).round() as u32).max(1);
            tm.restarts += 1;
            tm.stall_left = 0;
            latched = Actuators::default();
            sim.engine_connected = false;
        }
        // Periodic and random stalls start on this cycle.
        if tm.every_s > 0.0 && tm.len_s > 0.0 && now >= tm.next_periodic_t {
            tm.next_periodic_t += tm.every_s;
            tm.stall_left = tm.stall_left.max((tm.len_s * hz).round().max(1.0) as u32);
            tm.stalls += 1;
        }
        if tm.jitter_prob > 0.0 && tm.stall_left == 0 && jitter.next_f64() < tm.jitter_prob {
            let n = tm.jitter_max_cycles.max(1) as f64;
            tm.stall_left = 1 + (jitter.next_f64() * n).floor().min(n - 1.0) as u32;
            tm.stalls += 1;
        }
        let act = if tm.booting_left > 0 {
            tm.booting_left -= 1;
            tm.missed_cycles += 1;
            if tm.booting_left == 0 {
                // the new boot counts from its first frame, the next cycle
                base_cycle = sim.m.cycle.wrapping_add(1);
                base_us = ((now + sim.m.period_s()) * 1e6).round() as u64;
                link = Some(spawn(opts, &engine_args, &sim)?);
                sim.engine_connected = true;
                sim.status = Default::default();
            }
            Actuators::default()
        } else if tm.stall_left > 0 {
            // Late control loop: this cycle's frame is never delivered and the last
            // ActuatorFrame stays latched.
            tm.stall_left -= 1;
            tm.missed_cycles += 1;
            latched
        } else {
            s.cycle = s.cycle.wrapping_sub(base_cycle).wrapping_add(tm.cycle_offset);
            s.t_us = s.t_us.saturating_sub(base_us);
            let l = link.as_mut().expect("engine link");
            let a = l.exchange(s)?;
            sim.status = a.status;
            latched = Actuators {
                heater: a.heater,
                pump: a.pump,
                valve: a.valve,
            };
            latched
        };
        sim.m.step_cycle(act);
        let t = sim.m.t;
        runner.step(t, &mut sim)?;
        if let Some(f) = trace.as_mut()
            && t >= next_trace
        {
            next_trace = t + trace_every;
            let row: Vec<String> = trace_cols
                .iter()
                .map(|c| match sim.get(c) {
                    Some(v) if v.is_finite() => format!("{v:.4}"),
                    _ => String::new(),
                })
                .collect();
            writeln!(f, "{}", row.join(","))?;
        }
        if runner.ended || t >= duration {
            break;
        }
    }
    if let Some(l) = link {
        l.close();
    }
    let t = sim.m.t;
    Ok(runner.finish(t))
}

pub fn print_report(path: &Path, r: &Report, show_events: bool) {
    let mark = if r.passed() { "PASS" } else { "FAIL" };
    let name = if r.name.is_empty() {
        path.display().to_string()
    } else {
        r.name.clone()
    };
    println!("{mark}  {name}  ({:.0}s simulated)", r.sim_time_s);
    for e in &r.expects {
        match &e.outcome {
            Outcome::Pass => println!("   ok    L{:<3} {}", e.line, e.source),
            Outcome::Fail(why) => {
                println!("   FAIL  L{:<3} {}\n           {why}", e.line, e.source)
            }
            Outcome::Pending => println!("   ??    L{:<3} {}", e.line, e.source),
        }
    }
    if show_events {
        for (t, ev) in &r.events {
            println!("   {t:8.2}s  {ev}");
        }
    }
}

pub fn collect_scenarios(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = vec![];
    for p in paths {
        if p.is_dir() {
            let mut v: Vec<PathBuf> = std::fs::read_dir(p)?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "scn"))
                .collect();
            v.sort();
            out.extend(v);
        } else {
            out.push(p.clone());
        }
    }
    Ok(out)
}
