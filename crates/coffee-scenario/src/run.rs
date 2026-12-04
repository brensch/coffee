//! Executes a parsed scenario against anything that implements [`World`].

use crate::ast::*;
use anyhow::{Result, anyhow, bail};
use coffee_io::{EngineState, fault};
use std::collections::{HashMap, VecDeque};

/// What a scenario can see and poke. Implemented by the emulator.
pub trait World {
    /// Read a signal (physics truth, sensor, or `engine.*` status).
    fn get(&self, name: &str) -> Option<f64>;
    /// Set a knob, fault or model parameter.
    fn set(&mut self, path: &str, v: &Value) -> Result<()>;
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Pending,
    Pass,
    Fail(String),
}

#[derive(Clone, Debug)]
pub struct ExpectResult {
    pub line: usize,
    pub source: String,
    pub outcome: Outcome,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub name: String,
    pub sim_time_s: f64,
    pub expects: Vec<ExpectResult>,
    pub events: Vec<(f64, String)>,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.expects.iter().all(|e| e.outcome == Outcome::Pass)
    }
}

struct Ramp {
    path: String,
    from: f64,
    to: f64,
    t0: f64,
    over: f64,
}

/// How far back (seconds) a label-relative time may reach (`at done-1s`, `until done-1s`).
/// Expectations are evaluated against recorded samples, so a negative offset is honoured
/// exactly; the samples are kept for this long.
pub const MAX_LOOKBACK_S: f64 = 120.0;

/// One recorded sample of every signal the expectations read.
struct Sample {
    seq: u64,
    t: f64,
    vals: Vec<f64>,
}

/// A read-only view of a recorded sample, for evaluating conditions after the fact.
struct Snap<'a> {
    idx: &'a HashMap<String, usize>,
    vals: &'a [f64],
}

impl World for Snap<'_> {
    fn get(&self, name: &str) -> Option<f64> {
        self.idx.get(name).map(|&i| self.vals[i])
    }
    fn set(&mut self, path: &str, _: &Value) -> Result<()> {
        bail!("cannot set `{path}` on a recorded sample")
    }
}

/// Per-expectation progress through the recorded samples.
#[derive(Clone, Debug, Default)]
struct Progress {
    /// Next sample (by sequence number) to classify.
    next_seq: u64,
    /// Samples evaluated inside the window.
    evaluated: u64,
    /// Some evaluated sample had a NaN operand.
    nan_seen: bool,
    /// Description of the last evaluation (for "never happened" messages).
    last_desc: String,
}

/// A window bound as known at the current time.
#[derive(Clone, Copy, Debug)]
enum Bound {
    /// No bound given.
    Open,
    /// Resolved to a time.
    At(f64),
    /// The label has not fired yet: the bound is later than this time.
    After(f64),
    /// The label never fired and never will (end of the run).
    Never,
}

/// Where a sample falls relative to a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Before,
    In,
    After,
    Undecided,
}

const EPS: f64 = 1e-9;

fn place(ts: f64, from: Bound, until: Bound) -> Place {
    let f = match from {
        Bound::Open => Place::In,
        Bound::At(f) => {
            if ts >= f - EPS {
                Place::In
            } else {
                Place::Before
            }
        }
        Bound::After(l) => {
            if ts <= l {
                Place::Before
            } else {
                Place::Undecided
            }
        }
        Bound::Never => Place::Before,
    };
    if f == Place::Before {
        return Place::Before;
    }
    let u = match until {
        Bound::Open | Bound::Never => Place::In,
        Bound::At(u) => {
            if ts <= u + EPS {
                Place::In
            } else {
                Place::After
            }
        }
        Bound::After(l) => {
            if ts <= l {
                Place::In
            } else {
                Place::Undecided
            }
        }
    };
    match (f, u) {
        (_, Place::After) => Place::After,
        (Place::Undecided, _) | (_, Place::Undecided) => Place::Undecided,
        _ => Place::In,
    }
}

pub struct Runner {
    pub sc: Scenario,
    labels: HashMap<String, f64>,
    fired: Vec<bool>,
    hold_since: Vec<Option<f64>>,
    ramps: Vec<Ramp>,
    outcomes: Vec<Outcome>,
    progress: Vec<Progress>,
    /// Signals the expectations read, and their column in a sample.
    sig_idx: HashMap<String, usize>,
    sig_names: Vec<String>,
    samples: VecDeque<Sample>,
    next_seq: u64,
    /// Time of the newest sample dropped from the buffer.
    trimmed_to: f64,
    /// How long samples are kept (the largest negative label offset, plus margin).
    keep_s: f64,
    pub events: Vec<(f64, String)>,
    pub ended: bool,
}

fn word_value(other: Option<&str>, w: &str) -> Result<f64> {
    if let Some(name) = other {
        if name == "engine.state" {
            return EngineState::from_name(w)
                .map(|s| s as u8 as f64)
                .ok_or_else(|| anyhow!("unknown engine state `{w}`"));
        }
        if name == "engine.faults" {
            return fault::from_name(w)
                .map(|b| b as f64)
                .ok_or_else(|| anyhow!("unknown fault `{w}`"));
        }
    }
    match w {
        "on" | "true" | "open" | "yes" => Ok(1.0),
        "off" | "false" | "closed" | "no" | "none" => Ok(0.0),
        _ => bail!("cannot compare with word `{w}`"),
    }
}

fn operand(world: &dyn World, o: &Operand, other: &Operand) -> Result<f64> {
    let other_name = match other {
        Operand::Signal(s) => Some(s.as_str()),
        _ => None,
    };
    match o {
        Operand::Num(n) => Ok(*n),
        Operand::Signal(s) => world.get(s).ok_or_else(|| anyhow!("unknown signal `{s}`")),
        Operand::Word(w) => word_value(other_name, w),
    }
}

/// Result of evaluating a condition: its truth value, whether any comparison had a NaN
/// (undefined) operand, and a human description of the operands for failure messages.
#[derive(Clone, Debug)]
pub struct Eval {
    pub value: bool,
    pub nan: bool,
    pub desc: String,
}

impl Eval {
    /// True only when the condition holds and every operand was defined.
    pub fn holds(&self) -> bool {
        self.value && !self.nan
    }
}

/// Evaluate a condition, keeping track of NaN operands. A comparison with a NaN operand is
/// false and flags `nan`; the flag propagates through `and`, `or` and `not`, so `not (x > 1)`
/// with x = NaN is still flagged rather than silently true.
pub fn eval_full(world: &dyn World, c: &Cond) -> Result<Eval> {
    Ok(match c {
        Cond::Cmp(a, op, b) => {
            let x = operand(world, a, b)?;
            let y = operand(world, b, a)?;
            let nan = x.is_nan() || y.is_nan();
            let r = !nan
                && match op {
                    CmpOp::Lt => x < y,
                    CmpOp::Le => x <= y,
                    CmpOp::Gt => x > y,
                    CmpOp::Ge => x >= y,
                    CmpOp::Eq => (x - y).abs() < 1e-9,
                    CmpOp::Ne => (x - y).abs() >= 1e-9,
                    CmpOp::Has => (x as u64) & (y as u64) != 0,
                };
            let name = match a {
                Operand::Signal(s) => s.clone(),
                _ => "lhs".into(),
            };
            let shown = match (a, x) {
                (_, x) if x.is_nan() => "NaN".to_string(),
                (Operand::Signal(s), x) if s == "engine.state" => {
                    EngineState::from_u8(x as u8).name().to_string()
                }
                (Operand::Signal(s), x) if s == "engine.faults" => fault_names(x as u16),
                _ => format!("{x:.3}"),
            };
            let mut desc = format!("{name}={shown}");
            if y.is_nan() {
                desc.push_str(", rhs=NaN");
            }
            Eval {
                value: r,
                nan,
                desc,
            }
        }
        Cond::And(a, b) => {
            let x = eval_full(world, a)?;
            let y = eval_full(world, b)?;
            Eval {
                value: x.value && y.value,
                nan: x.nan || y.nan,
                desc: format!("{}, {}", x.desc, y.desc),
            }
        }
        Cond::Or(a, b) => {
            let x = eval_full(world, a)?;
            let y = eval_full(world, b)?;
            Eval {
                value: x.value || y.value,
                nan: x.nan || y.nan,
                desc: format!("{}, {}", x.desc, y.desc),
            }
        }
        Cond::Not(a) => {
            let x = eval_full(world, a)?;
            Eval {
                value: !x.value,
                nan: x.nan,
                desc: x.desc,
            }
        }
    })
}

/// Evaluate a condition. Returns the truth value (false whenever an operand is NaN) and a
/// human description of the operands for failure messages.
pub fn eval(world: &dyn World, c: &Cond) -> Result<(bool, String)> {
    let e = eval_full(world, c)?;
    Ok((e.holds(), e.desc))
}

pub fn fault_names(mask: u16) -> String {
    let v: Vec<&str> = fault::NAMES
        .iter()
        .filter(|(b, _)| mask & b != 0)
        .map(|(_, n)| *n)
        .collect();
    if v.is_empty() {
        "none".into()
    } else {
        v.join("|")
    }
}

fn signals_in(c: &Cond, out: &mut Vec<String>) {
    match c {
        Cond::Cmp(a, _, b) => {
            for o in [a, b] {
                if let Operand::Signal(s) = o {
                    out.push(s.clone());
                }
            }
        }
        Cond::And(a, b) | Cond::Or(a, b) => {
            signals_in(a, out);
            signals_in(b, out);
        }
        Cond::Not(a) => signals_in(a, out),
    }
}

impl Runner {
    /// Validate signal names against the world and prepare to run.
    pub fn new(sc: Scenario, world: &dyn World) -> Result<Self> {
        let mut sigs = vec![];
        for r in &sc.rules {
            if let Trigger::When { cond, .. } = &r.trigger {
                signals_in(cond, &mut sigs);
            }
        }
        for e in &sc.expects {
            signals_in(&e.cond, &mut sigs);
        }
        sigs.extend(sc.trace.iter().cloned());
        for s in sigs {
            if world.get(&s).is_none() {
                bail!("unknown signal `{s}`");
            }
        }
        // Signals recorded per sample: everything the expectations read.
        let mut sig_names = vec![];
        for e in &sc.expects {
            signals_in(&e.cond, &mut sig_names);
        }
        sig_names.sort();
        sig_names.dedup();
        let sig_idx = sig_names
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), i))
            .collect();
        // Look-back: the most negative label-relative offset an expectation uses.
        let mut look_back: f64 = 0.0;
        for e in &sc.expects {
            let refs: Vec<&TimeRef> = match &e.kind {
                ExpectKind::Always { from, until } | ExpectKind::Never { from, until } => {
                    [from, until].into_iter().flatten().collect()
                }
                ExpectKind::Eventually { from, by } => [from, by].into_iter().flatten().collect(),
                ExpectKind::At(t) => vec![t],
            };
            for r in refs {
                if r.label.is_some() && r.offset_s < 0.0 {
                    if -r.offset_s > MAX_LOOKBACK_S {
                        bail!(
                            "line {}: `{}` looks back {:.1}s before its label; at most {MAX_LOOKBACK_S:.0}s is kept",
                            e.line,
                            e.source,
                            -r.offset_s
                        );
                    }
                    look_back = look_back.max(-r.offset_s);
                }
            }
        }
        let n = sc.rules.len();
        let m = sc.expects.len();
        Ok(Self {
            sc,
            labels: HashMap::new(),
            fired: vec![false; n],
            hold_since: vec![None; n],
            ramps: vec![],
            outcomes: vec![Outcome::Pending; m],
            progress: vec![Progress::default(); m],
            sig_idx,
            sig_names,
            samples: VecDeque::new(),
            next_seq: 0,
            trimmed_to: f64::NEG_INFINITY,
            keep_s: look_back + 1.0,
            events: vec![],
            ended: false,
        })
    }

    /// A window bound as known now (`now` = time of the newest sample; `done` = the run is over,
    /// so labels that have not fired never will).
    fn bound(&self, t: &Option<TimeRef>, now: f64, done: bool) -> Bound {
        match t {
            None => Bound::Open,
            Some(tr) => match self.resolve(tr) {
                Some(x) => Bound::At(x),
                None if done => Bound::Never,
                // The label fires at a later step, so the bound is after now + offset.
                None => Bound::After(now + tr.offset_s),
            },
        }
    }

    /// Classify and evaluate recorded samples for every pending expectation.
    fn evaluate(&mut self, now: f64, done: bool) -> Result<()> {
        for i in 0..self.sc.expects.len() {
            if self.outcomes[i] != Outcome::Pending {
                continue;
            }
            let e = self.sc.expects[i].clone();
            if let ExpectKind::At(tr) = &e.kind {
                let Some(at) = self.resolve(tr) else { continue };
                if at <= self.trimmed_to {
                    self.outcomes[i] = Outcome::Fail(format!(
                        "t={at:.2}s is before the oldest kept sample (look-back over {:.0}s)",
                        self.keep_s
                    ));
                    continue;
                }
                let Some(s) = self.samples.iter().find(|s| s.t >= at - EPS) else {
                    continue;
                };
                let ev = eval_full(
                    &Snap {
                        idx: &self.sig_idx,
                        vals: &s.vals,
                    },
                    &e.cond,
                )?;
                self.outcomes[i] = if ev.nan {
                    Outcome::Fail(format!("at t={:.2}s: NaN operand ({})", s.t, ev.desc))
                } else if ev.value {
                    Outcome::Pass
                } else {
                    Outcome::Fail(format!("at t={:.2}s: {}", s.t, ev.desc))
                };
                continue;
            }
            let (from, until) = match &e.kind {
                ExpectKind::Always { from, until } | ExpectKind::Never { from, until } => {
                    (from, until)
                }
                ExpectKind::Eventually { from, by } => (from, by),
                ExpectKind::At(_) => unreachable!(),
            };
            let fb = self.bound(from, now, done);
            let ub = self.bound(until, now, done);
            let start = self.progress[i].next_seq;
            let first = self.samples.front().map_or(self.next_seq, |s| s.seq);
            let mut k = start.max(first) - first;
            while let Some(s) = self.samples.get(k as usize) {
                let p = place(s.t, fb, ub);
                if p == Place::Undecided {
                    break;
                }
                k += 1;
                self.progress[i].next_seq = s.seq + 1;
                match p {
                    Place::Before | Place::Undecided => continue,
                    Place::After => {
                        if let ExpectKind::Eventually { .. } = e.kind {
                            let Bound::At(b) = ub else { unreachable!() };
                            let pr = &self.progress[i];
                            let nan = if pr.nan_seen { "; NaN operand seen" } else { "" };
                            self.outcomes[i] = Outcome::Fail(if pr.evaluated == 0 {
                                format!("window closed at t={b:.2}s before it opened")
                            } else {
                                format!("not met by t={b:.2}s ({}{nan})", pr.last_desc)
                            });
                            break;
                        }
                        continue;
                    }
                    Place::In => {}
                }
                let ev = eval_full(
                    &Snap {
                        idx: &self.sig_idx,
                        vals: &s.vals,
                    },
                    &e.cond,
                )?;
                let pr = &mut self.progress[i];
                pr.evaluated += 1;
                pr.nan_seen |= ev.nan;
                pr.last_desc = ev.desc.clone();
                let ts = s.t;
                match &e.kind {
                    ExpectKind::Always { .. } if ev.nan => {
                        self.outcomes[i] =
                            Outcome::Fail(format!("NaN operand at t={ts:.2}s ({})", ev.desc));
                    }
                    ExpectKind::Always { .. } if !ev.value => {
                        self.outcomes[i] =
                            Outcome::Fail(format!("violated at t={ts:.2}s ({})", ev.desc));
                    }
                    ExpectKind::Never { .. } if ev.nan => {
                        self.outcomes[i] =
                            Outcome::Fail(format!("NaN operand at t={ts:.2}s ({})", ev.desc));
                    }
                    ExpectKind::Never { .. } if ev.value => {
                        self.outcomes[i] =
                            Outcome::Fail(format!("happened at t={ts:.2}s ({})", ev.desc));
                    }
                    ExpectKind::Eventually { .. } if ev.holds() => {
                        self.outcomes[i] = Outcome::Pass;
                        self.events.push((ts, format!("satisfied: {}", e.source)));
                    }
                    _ => {}
                }
                if self.outcomes[i] != Outcome::Pending {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Record the expectation signals at time `t`, then drop samples nobody needs any more.
    fn record(&mut self, t: f64, world: &dyn World) {
        let vals = self
            .sig_names
            .iter()
            .map(|n| world.get(n).unwrap_or(f64::NAN))
            .collect();
        self.samples.push_back(Sample {
            seq: self.next_seq,
            t,
            vals,
        });
        self.next_seq += 1;
    }

    fn trim(&mut self, now: f64) {
        // Every pending window expectation has classified everything before its cursor.
        let min_cursor = (0..self.sc.expects.len())
            .filter(|&i| {
                self.outcomes[i] == Outcome::Pending
                    && !matches!(self.sc.expects[i].kind, ExpectKind::At(_))
            })
            .map(|i| self.progress[i].next_seq)
            .min()
            .unwrap_or(u64::MAX);
        while let Some(s) = self.samples.front() {
            if s.t < now - self.keep_s && s.seq < min_cursor {
                self.trimmed_to = s.t;
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn resolve(&self, t: &TimeRef) -> Option<f64> {
        match &t.label {
            None => Some(t.offset_s),
            Some(l) => self.labels.get(l).map(|base| base + t.offset_s),
        }
    }

    pub fn label_time(&self, label: &str) -> Option<f64> {
        self.labels.get(label).copied()
    }

    fn apply(&mut self, t: f64, actions: &[Action], world: &mut dyn World) -> Result<()> {
        for a in actions {
            match a {
                Action::Set(path, v) => {
                    world.set(path, v)?;
                    let shown = match v {
                        Value::Num(n) => format!("{n}"),
                        Value::Word(w) => w.clone(),
                    };
                    self.events.push((t, format!("set {path} = {shown}")));
                }
                Action::Ramp { path, to, over_s } => {
                    let from = world
                        .get(path)
                        .ok_or_else(|| anyhow!("cannot ramp `{path}`: not readable"))?;
                    self.ramps.retain(|r| &r.path != path);
                    self.ramps.push(Ramp {
                        path: path.clone(),
                        from,
                        to: *to,
                        t0: t,
                        over: over_s.max(1e-6),
                    });
                    self.events
                        .push((t, format!("ramp {path} {from} -> {to} over {over_s}s")));
                }
                Action::Mark(text) => self.events.push((t, format!("mark: {text}"))),
                Action::End => {
                    self.events.push((t, "end".into()));
                    self.ended = true;
                }
            }
        }
        Ok(())
    }

    /// Call once per simulation step, after the world advanced to time `t`.
    pub fn step(&mut self, t: f64, world: &mut dyn World) -> Result<()> {
        // Rules.
        for i in 0..self.sc.rules.len() {
            if self.fired[i] {
                continue;
            }
            let rule = self.sc.rules[i].clone();
            let fire = match &rule.trigger {
                Trigger::At(tr) => self.resolve(tr).is_some_and(|at| t >= at),
                Trigger::When { cond, hold_s, from } => {
                    let armed = from
                        .as_ref()
                        .is_none_or(|f| self.resolve(f).is_some_and(|ft| t >= ft));
                    let (ok, _) = if armed {
                        eval(world, cond)?
                    } else {
                        (false, String::new())
                    };
                    if ok {
                        let since = *self.hold_since[i].get_or_insert(t);
                        t - since >= *hold_s
                    } else {
                        self.hold_since[i] = None;
                        false
                    }
                }
            };
            if fire {
                self.fired[i] = true;
                if let Some(l) = &rule.label {
                    self.labels.insert(l.clone(), t);
                    self.events.push((t, format!("label {l}")));
                }
                self.apply(t, &rule.actions, world)?;
            }
        }

        // Ramps.
        let mut done = vec![];
        for (i, r) in self.ramps.iter().enumerate() {
            let x = ((t - r.t0) / r.over).clamp(0.0, 1.0);
            world.set(&r.path, &Value::Num(r.from + (r.to - r.from) * x))?;
            if x >= 1.0 {
                done.push(i);
            }
        }
        for i in done.into_iter().rev() {
            self.ramps.remove(i);
        }

        // Expectations: evaluated against the recorded sample, so a window bound or an `at` time
        // relative to a label that fires later (`until done-1s`, `at done-1s`) is honoured exactly.
        self.record(t, world);
        self.evaluate(t, false)?;
        self.trim(t);
        Ok(())
    }

    /// Close out the run: anything still pending is resolved. A window that never opened, or
    /// opened but was never evaluated, fails: a check that never ran is not a pass.
    pub fn finish(mut self, t: f64) -> Report {
        // Labels that have not fired never will: settle every remaining sample.
        if let Err(e) = self.evaluate(t, true) {
            for o in self.outcomes.iter_mut() {
                if *o == Outcome::Pending {
                    *o = Outcome::Fail(format!("evaluation error: {e:#}"));
                }
            }
        }
        for (i, e) in self.sc.expects.iter().enumerate() {
            if self.outcomes[i] != Outcome::Pending {
                continue;
            }
            let unfired = |f: &Option<TimeRef>| {
                f.as_ref()
                    .and_then(|f| f.label.clone())
                    .filter(|l| !self.labels.contains_key(l))
            };
            let pr = &self.progress[i];
            let never_ran = |from: &Option<TimeRef>| match unfired(from) {
                Some(l) => format!("window never started (label `{l}` never fired)"),
                None => format!(
                    "window never evaluated: it does not overlap the run (ended at t={t:.2}s)"
                ),
            };
            self.outcomes[i] = match &e.kind {
                ExpectKind::Always { from, .. } | ExpectKind::Never { from, .. } => {
                    if pr.evaluated == 0 {
                        Outcome::Fail(never_ran(from))
                    } else {
                        Outcome::Pass
                    }
                }
                ExpectKind::Eventually { from, .. } => {
                    if pr.evaluated == 0 {
                        Outcome::Fail(never_ran(from))
                    } else if pr.nan_seen {
                        Outcome::Fail(format!(
                            "never happened (ran to t={t:.1}s; NaN operand seen, last {})",
                            pr.last_desc
                        ))
                    } else {
                        Outcome::Fail(format!(
                            "never happened (ran to t={t:.1}s; last {})",
                            pr.last_desc
                        ))
                    }
                }
                ExpectKind::At(tr) => Outcome::Fail(match unfired(&Some(tr.clone())) {
                    Some(l) => format!("time never reached (label `{l}` never fired)"),
                    None => format!("time never reached (run ended at t={t:.2}s)"),
                }),
            };
        }
        Report {
            name: self.sc.name.clone(),
            sim_time_s: t,
            expects: self
                .sc
                .expects
                .iter()
                .zip(self.outcomes)
                .map(|(e, o)| ExpectResult {
                    line: e.line,
                    source: e.source.clone(),
                    outcome: o,
                })
                .collect(),
            events: self.events,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;

    struct Toy {
        t: f64,
        temp: f64,
        heater: f64,
        state: f64,
    }
    impl World for Toy {
        fn get(&self, n: &str) -> Option<f64> {
            match n {
                "time" => Some(self.t),
                "boiler.temp" => Some(self.temp),
                "heater.power" => Some(self.heater),
                "engine.state" => Some(self.state),
                _ => None,
            }
        }
        fn set(&mut self, p: &str, v: &Value) -> Result<()> {
            match (p, v) {
                ("heater.power", Value::Num(n)) => self.heater = *n,
                _ => bail!("nope"),
            }
            Ok(())
        }
    }

    #[test]
    fn runs_triggers_ramps_and_expectations() {
        let sc = parse(
            r#"
at 1s: set heater.power = 1000
when boiler.temp > 50 for 2s as hot: ramp heater.power to 0 over 1s
expect always boiler.temp < 200
expect eventually engine.state == ready by 20s
expect at hot+1.5s: heater.power < 600
expect never boiler.temp > 90
"#,
        )
        .unwrap();
        let mut w = Toy {
            t: 0.0,
            temp: 20.0,
            heater: 0.0,
            state: 1.0,
        };
        let mut r = Runner::new(sc, &w).unwrap();
        while w.t < 30.0 {
            w.t += 0.01;
            w.temp += w.heater * 0.01 * 0.01;
            if w.temp > 60.0 {
                w.state = EngineState::Ready as u8 as f64;
            }
            r.step(w.t, &mut w).unwrap();
        }
        let rep = r.finish(w.t);
        for e in &rep.expects {
            assert_eq!(e.outcome, Outcome::Pass, "{}", e.source);
        }
    }

    #[test]
    fn unknown_signal_is_rejected() {
        let sc = parse("expect always bogus.signal < 1").unwrap();
        let w = Toy {
            t: 0.0,
            temp: 0.0,
            heater: 0.0,
            state: 0.0,
        };
        assert!(Runner::new(sc, &w).is_err());
    }

    /// Runs `src` for `secs` at 100 Hz. `temp` is a step: 0 until `step_at`, then 100;
    /// `heater.power` is NaN throughout when `nan_heater`; `engine.state` becomes `brew_done`
    /// (label `done` in the scripts) at `step_at`.
    fn run_toy(src: &str, secs: f64, step_at: f64, nan_heater: bool) -> Report {
        let sc = parse(src).unwrap();
        let mut w = Toy {
            t: 0.0,
            temp: 0.0,
            heater: if nan_heater { f64::NAN } else { 0.0 },
            state: EngineState::Brewing as u8 as f64,
        };
        let mut r = Runner::new(sc, &w).unwrap();
        r.step(0.0, &mut w).unwrap();
        let n = (secs * 100.0).round() as usize;
        for k in 1..=n {
            w.t = k as f64 / 100.0;
            if w.t >= step_at - 1e-9 {
                w.temp = 100.0;
                w.state = EngineState::BrewDone as u8 as f64;
            }
            r.step(w.t, &mut w).unwrap();
        }
        r.finish(w.t)
    }

    fn outcome(rep: &Report, i: usize) -> &Outcome {
        &rep.expects[i].outcome
    }

    fn failed_with(rep: &Report, i: usize, needle: &str) {
        match outcome(rep, i) {
            Outcome::Fail(m) => assert!(m.contains(needle), "`{m}` lacks `{needle}`"),
            o => panic!("{}: expected failure, got {o:?}", rep.expects[i].source),
        }
    }

    #[test]
    fn always_window_starting_after_the_end_fails() {
        let rep = run_toy("expect always boiler.temp < 1000 from 30s", 20.0, 100.0, false);
        failed_with(&rep, 0, "never evaluated");
    }

    #[test]
    fn always_window_entirely_after_the_end_fails() {
        let rep = run_toy(
            "expect always boiler.temp < 1000 from 25s until 26s",
            20.0,
            100.0,
            false,
        );
        failed_with(&rep, 0, "never evaluated");
    }

    #[test]
    fn never_window_beyond_the_end_after_a_label_fails() {
        let src = "when engine.state == brew_done as done:\n\
                   expect never boiler.temp > 1000 from done+1min";
        let rep = run_toy(src, 20.0, 10.0, false);
        failed_with(&rep, 0, "never evaluated");
        // and a label that never fires says so
        let rep = run_toy(src, 20.0, 100.0, false);
        failed_with(&rep, 0, "label `done` never fired");
    }

    #[test]
    fn eventually_window_never_opened_fails() {
        let rep = run_toy("expect eventually boiler.temp > 50 from 30s", 20.0, 5.0, false);
        failed_with(&rep, 0, "never evaluated");
    }

    #[test]
    fn nan_operands_always_fail() {
        let src = "expect never heater.power > -1000\n\
                   expect always heater.power > -1000\n\
                   expect always not (heater.power < -1000)\n\
                   expect never heater.power != 5\n\
                   expect at 1s: heater.power != 5\n\
                   expect eventually heater.power > -1000";
        let rep = run_toy(src, 3.0, 100.0, true);
        for i in 0..5 {
            failed_with(&rep, i, "NaN");
        }
        failed_with(&rep, 5, "NaN operand seen");
        // A defined signal still passes the same shapes.
        let rep = run_toy(
            "expect never heater.power > 1000\nexpect always not (heater.power < -1000)",
            3.0,
            100.0,
            false,
        );
        assert!(rep.passed(), "{:?}", rep.expects);
    }

    #[test]
    fn at_label_minus_offset_sees_the_state_before_the_label() {
        // `temp` steps 0 -> 100 at 10 s, when `done` fires.
        let src = "when engine.state == brew_done as done:\n\
                   expect at done-1s: boiler.temp < 1\n\
                   expect at done-1s: time > 8.995 and time < 9.005\n\
                   expect at done: boiler.temp > 99\n\
                   expect at done+1s: boiler.temp > 99";
        let rep = run_toy(src, 20.0, 10.0, false);
        assert!(rep.passed(), "{:?}", rep.expects);
    }

    #[test]
    fn until_label_minus_offset_excludes_the_last_second() {
        let src = "when engine.state == brew_done as done:\n\
                   expect always boiler.temp < 1 until done-1s\n\
                   expect always boiler.temp < 1 from 2s until done-0.3s\n\
                   expect always boiler.temp < 1 until done\n\
                   expect never boiler.temp > 1 from done-3s until done-1s";
        // temp steps at 10 s; shift the step 0.5 s earlier than `done` to land inside
        // (done-1s, done].
        let sc = parse(src).unwrap();
        let mut w = Toy {
            t: 0.0,
            temp: 0.0,
            heater: 0.0,
            state: EngineState::Brewing as u8 as f64,
        };
        let mut r = Runner::new(sc, &w).unwrap();
        for k in 0..=2000 {
            w.t = k as f64 / 100.0;
            if w.t >= 9.6 {
                w.temp = 100.0;
            }
            if w.t >= 10.0 {
                w.state = EngineState::BrewDone as u8 as f64;
            }
            r.step(w.t, &mut w).unwrap();
        }
        let rep = r.finish(w.t);
        assert_eq!(*outcome(&rep, 0), Outcome::Pass, "{:?}", rep.expects[0]);
        assert_eq!(*outcome(&rep, 1), Outcome::Fail("violated at t=9.60s (boiler.temp=100.000)".into()));
        failed_with(&rep, 2, "violated at t=9.60s");
        assert_eq!(*outcome(&rep, 3), Outcome::Pass, "{:?}", rep.expects[3]);
    }

    #[test]
    fn from_label_minus_offset_looks_back() {
        // temp is 100 from 10 s; the window starts 2 s before `done` (fires at 15 s).
        let src = "when time > 15 as done:\n\
                   expect never boiler.temp > 1 from done-2s\n\
                   expect eventually boiler.temp > 1 from done-6s by done-4.5s";
        let sc = parse(src).unwrap();
        let mut w = Toy {
            t: 0.0,
            temp: 0.0,
            heater: 0.0,
            state: 0.0,
        };
        let mut r = Runner::new(sc, &w).unwrap();
        for k in 0..=2000 {
            w.t = k as f64 / 100.0;
            if w.t >= 10.0 {
                w.temp = 100.0;
            }
            r.step(w.t, &mut w).unwrap();
        }
        let rep = r.finish(w.t);
        failed_with(&rep, 0, "happened at t=13.0");
        assert_eq!(*outcome(&rep, 1), Outcome::Pass, "{:?}", rep.expects[1]);
    }

    #[test]
    fn look_back_beyond_the_buffer_is_rejected() {
        let sc = parse("when engine.state == brew_done as done:\nexpect at done-3min: boiler.temp < 1")
            .unwrap();
        let w = Toy {
            t: 0.0,
            temp: 0.0,
            heater: 0.0,
            state: 0.0,
        };
        let e = Runner::new(sc, &w).err().expect("should be rejected");
        assert!(format!("{e:#}").contains("looks back"), "{e:#}");
    }

    #[test]
    fn long_runs_keep_a_bounded_buffer() {
        let sc = parse(
            "when engine.state == brew_done as done:\nexpect always boiler.temp < 1000 until done-1s",
        )
        .unwrap();
        let mut w = Toy {
            t: 0.0,
            temp: 0.0,
            heater: 0.0,
            state: 0.0,
        };
        let mut r = Runner::new(sc, &w).unwrap();
        for k in 0..60_000 {
            w.t = k as f64 / 100.0;
            r.step(w.t, &mut w).unwrap();
        }
        assert!(r.samples.len() < 400, "{} samples kept", r.samples.len());
        assert!(r.finish(w.t).passed());
    }
}
