//! Rolling telemetry history: a fixed-size ring of compact samples so a UI that
//! (re)connects can draw the last few minutes immediately.
//!
//! 24 bytes per sample. At 5 Hz: 10 min = 72 KB (PC), 4 min = 29 KB (ESP32).
//!
//! Sample times are milliseconds relative to a 64-bit base, so an always-on controller
//! never saturates them (the base moves up to the oldest sample every ~49 days).
//!
//! `/api/telemetry/history` is served from a [`HistorySnapshot`]: a copy of the raw ring
//! rows (24 bytes each, allocated once at its exact size), encoded to JSON piece by piece
//! by [`HistoryJson`], so a caller can stream the reply without ever holding the whole
//! (several times larger) document or a column-of-`Vec`s intermediate.

use alloc::vec::Vec;
use coffee_io::{ActuatorFrame, EngineState};

const NONE: i16 = i16::MIN;

#[derive(Clone, Copy, Default)]
struct Sample {
    /// Milliseconds after `History::base_ms`.
    t_ms: u32,
    temp: i16,     // 0.1 C (probe)
    water: i16,    // 0.1 C (estimate)
    setpoint: i16, // 0.1 C
    pressure: i16, // 0.01 bar
    tgt_p: i16,    // 0.01 bar
    flow: i16,     // 0.01 ml/s
    tgt_f: i16,    // 0.01 ml/s
    weight: i16,   // 0.1 g
    heater: u8,    // %
    pump: u8,      // %
    state: u8,
    phase: u8,
}

fn q(x: f32, s: f32) -> i16 {
    let v = x * s;
    if v.is_finite() {
        (if v >= 0.0 { v + 0.5 } else { v - 0.5 }).clamp(-32767.0, 32767.0) as i16
    } else {
        NONE
    }
}

fn dq(v: i16, s: f32) -> Option<f32> {
    (v != NONE).then(|| v as f32 / s)
}

/// Phase marker recorded while a flush runs.
pub const PHASE_FLUSH: u8 = 0xFD;

pub struct History {
    buf: Vec<Sample>,
    cap: usize,
    head: usize,
    len: usize,
    period_s: f64,
    last_t: f64,
    /// Absolute time (ms) the samples' `t_ms` count from.
    base_ms: u64,
}

/// Column-oriented JSON for `/api/telemetry/history` (nulls where unknown): the reference
/// the streamed encoding ([`HistoryJson`]) is tested against.
#[cfg(test)]
#[derive(serde::Serialize, Default)]
pub struct HistoryColumns {
    pub t: Vec<f64>,
    pub temp: Vec<Option<f32>>,
    pub water: Vec<Option<f32>>,
    pub setpoint: Vec<Option<f32>>,
    pub pressure: Vec<Option<f32>>,
    pub target_pressure: Vec<Option<f32>>,
    pub flow: Vec<Option<f32>>,
    pub target_flow: Vec<Option<f32>>,
    pub weight: Vec<Option<f32>>,
    pub heater: Vec<u8>,
    pub pump: Vec<u8>,
    pub state: Vec<&'static str>,
    pub phase: Vec<Option<u8>>,
}

impl History {
    pub fn new(capacity: usize, hz: f32) -> Self {
        Self {
            buf: alloc::vec![Sample::default(); capacity.max(1)],
            cap: capacity.max(1),
            head: 0,
            len: 0,
            period_s: 1.0 / hz.max(0.1) as f64,
            last_t: f64::NEG_INFINITY,
            base_ms: 0,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
        self.last_t = f64::NEG_INFINITY;
        self.base_ms = 0;
    }

    fn start(&self) -> usize {
        (self.head + self.cap - self.len) % self.cap
    }

    /// `abs_ms` as an offset from the base. When the offset no longer fits a u32 (every ~49
    /// days of uptime) the base moves up to the oldest sample and the stored offsets with it.
    fn rel(&mut self, abs_ms: u64) -> u32 {
        if self.len == 0 {
            self.base_ms = abs_ms;
        }
        let abs_ms = abs_ms.max(self.base_ms); // time only moves forward here (see observe)
        if abs_ms - self.base_ms > u32::MAX as u64 {
            let start = self.start();
            let shift = self.buf[start].t_ms;
            for i in 0..self.len {
                let j = (start + i) % self.cap;
                self.buf[j].t_ms -= shift;
            }
            self.base_ms += shift as u64;
            // A ring spanning more than ~49 days (a sample rate far below one a day) can't be
            // represented: start over rather than store a wrong time.
            if abs_ms - self.base_ms > u32::MAX as u64 {
                self.len = 0;
                self.head = 0;
                self.base_ms = abs_ms;
            }
        }
        (abs_ms - self.base_ms) as u32
    }

    pub fn observe(&mut self, t: f64, a: &ActuatorFrame, flushing: bool) {
        if t < self.last_t {
            self.clear(); // clock went backwards: new session
        }
        if t - self.last_t < self.period_s {
            return;
        }
        self.last_t = t;
        let t_ms = self.rel((t.max(0.0) * 1000.0) as u64);
        let s = &a.status;
        self.buf[self.head] = Sample {
            t_ms,
            temp: q(s.temp_c, 10.0),
            water: q(s.water_c, 10.0),
            setpoint: q(s.setpoint_c, 10.0),
            pressure: q(s.pressure_bar, 100.0),
            tgt_p: q(s.target_pressure_bar, 100.0),
            flow: q(s.flow_ml_s, 100.0),
            tgt_f: q(s.target_flow_ml_s, 100.0),
            weight: q(s.weight_g, 10.0),
            heater: (s.heater_duty.clamp(0.0, 1.0) * 100.0) as u8,
            pump: (s.pump_duty.clamp(0.0, 1.0) * 100.0) as u8,
            state: s.state as u8,
            // Flushes reuse phase 0 of a one-phase profile: mark them so charts can say "flush".
            phase: if flushing && s.phase != 0xFF { PHASE_FLUSH } else { s.phase },
        };
        self.head = (self.head + 1) % self.cap;
        self.len = (self.len + 1).min(self.cap);
    }

    /// The samples of the last `seconds`, oldest first: a compact copy (24 bytes a row,
    /// allocated once at its exact size) for [`HistorySnapshot::json`] to encode later,
    /// outside whatever holds the node.
    pub fn snapshot(&self, seconds: f64) -> HistorySnapshot {
        let start = self.start();
        let cutoff_ms = ((self.last_t - seconds).max(0.0) * 1000.0) as u64;
        let base = self.base_ms;
        let keep = move |s: &Sample| base + s.t_ms as u64 >= cutoff_ms;
        let rows_iter = (0..self.len).map(|i| self.buf[(start + i) % self.cap]);
        let n = rows_iter.clone().filter(keep).count();
        let mut rows = Vec::with_capacity(n);
        rows.extend(rows_iter.filter(keep));
        HistorySnapshot { base_ms: base, rows }
    }

    /// The last `seconds` of history as columns (the reference encoding, for tests).
    #[cfg(test)]
    pub fn columns(&self, seconds: f64) -> HistoryColumns {
        let snap = self.snapshot(seconds);
        let mut c = HistoryColumns::default();
        for s in &snap.rows {
            c.t.push((snap.base_ms + s.t_ms as u64) as f64 / 1000.0);
            c.temp.push(dq(s.temp, 10.0));
            c.water.push(dq(s.water, 10.0));
            c.setpoint.push(dq(s.setpoint, 10.0));
            c.pressure.push(dq(s.pressure, 100.0));
            c.target_pressure.push(dq(s.tgt_p, 100.0));
            c.flow.push(dq(s.flow, 100.0));
            c.target_flow.push(dq(s.tgt_f, 100.0));
            c.weight.push(dq(s.weight, 10.0));
            c.heater.push(s.heater);
            c.pump.push(s.pump);
            c.state.push(EngineState::from_u8(s.state).name());
            c.phase.push((s.phase != 0xFF).then_some(s.phase));
        }
        c
    }
}

/// A copy of history rows, waiting to be encoded as `/api/telemetry/history` JSON.
pub struct HistorySnapshot {
    base_ms: u64,
    rows: Vec<Sample>,
}

/// The JSON columns, in the order the reply has always had them.
const COLUMNS: [&str; 13] = [
    "t",
    "temp",
    "water",
    "setpoint",
    "pressure",
    "target_pressure",
    "flow",
    "target_flow",
    "weight",
    "heater",
    "pump",
    "state",
    "phase",
];

impl HistorySnapshot {
    pub fn rows(&self) -> usize {
        self.rows.len()
    }

    /// Bytes of heap the snapshot holds.
    pub fn heap_bytes(&self) -> usize {
        self.rows.capacity() * core::mem::size_of::<Sample>()
    }

    /// A streaming encoder for the reply.
    pub fn json(&self) -> HistoryJson<'_> {
        HistoryJson { snap: self, item: 0 }
    }

    /// Exact length of the JSON reply (encodes it once through a small scratch buffer).
    pub fn json_len(&self) -> usize {
        let mut enc = self.json();
        let mut scratch = Vec::with_capacity(320);
        let mut n = 0;
        loop {
            let more = enc.fill(&mut scratch, 256);
            n += scratch.len();
            scratch.clear();
            if !more {
                return n;
            }
        }
    }

    /// The whole reply in one buffer, allocated once at its exact size.
    pub fn to_json(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.json_len());
        let mut enc = self.json();
        while enc.fill(&mut out, usize::MAX) {}
        out
    }

    /// The values of column `col` for `rows`, comma-separated (no brackets). serde_json
    /// formats them (a batch at a time), so numbers come out exactly as they did when the
    /// reply was one serialized struct.
    fn values(&self, col: usize, rows: core::ops::Range<usize>, out: &mut Vec<u8>) {
        fn emit<T: serde::Serialize>(out: &mut Vec<u8>, vals: &[T]) {
            if let Ok(v) = serde_json::to_vec(vals) {
                out.extend_from_slice(&v[1..v.len() - 1]); // strip the [ ]
            }
        }
        let rows = &self.rows[rows];
        let t = |s: &Sample| (self.base_ms + s.t_ms as u64) as f64 / 1000.0;
        let f = |s: &Sample| match col {
            1 => dq(s.temp, 10.0),
            2 => dq(s.water, 10.0),
            3 => dq(s.setpoint, 10.0),
            4 => dq(s.pressure, 100.0),
            5 => dq(s.tgt_p, 100.0),
            6 => dq(s.flow, 100.0),
            7 => dq(s.tgt_f, 100.0),
            _ => dq(s.weight, 10.0),
        };
        let mut buf = [0u8; BATCH];
        match col {
            0 => emit(out, &core::array::from_fn::<f64, BATCH, _>(|i| rows.get(i).map_or(0.0, t))[..rows.len()]),
            1..=8 => emit(out, &core::array::from_fn::<Option<f32>, BATCH, _>(|i| rows.get(i).and_then(f))[..rows.len()]),
            9 | 10 => {
                for (b, s) in buf.iter_mut().zip(rows) {
                    *b = if col == 9 { s.heater } else { s.pump };
                }
                emit(out, &buf[..rows.len()])
            }
            11 => emit(out, &core::array::from_fn::<&str, BATCH, _>(|i| rows.get(i).map_or("", |s| EngineState::from_u8(s.state).name()))[..rows.len()]),
            _ => emit(out, &core::array::from_fn::<Option<u8>, BATCH, _>(|i| rows.get(i).and_then(|s| (s.phase != 0xFF).then_some(s.phase)))[..rows.len()]),
        }
    }
}

/// Rows encoded per step of [`HistoryJson`].
const BATCH: usize = 32;

/// Resumable encoder of a [`HistorySnapshot`]: `{"t":[...],"temp":[...],...,"phase":[...]}`.
pub struct HistoryJson<'a> {
    snap: &'a HistorySnapshot,
    /// Position in the item sequence: per column an opening, one item per `BATCH` rows and
    /// a closing; then the final `}`.
    item: usize,
}

impl HistoryJson<'_> {
    /// Append the next part of the JSON to `out`, stopping as soon as `out` holds at least
    /// `min` bytes (one batch of values, < 500 bytes, at most past it). Returns `false` once
    /// the document is complete.
    pub fn fill(&mut self, out: &mut Vec<u8>, min: usize) -> bool {
        let n = self.snap.rows.len();
        let batches = n.div_ceil(BATCH);
        let per_col = batches + 2;
        let total = COLUMNS.len() * per_col + 1;
        while self.item < total {
            if out.len() >= min {
                return true;
            }
            let (col, k) = (self.item / per_col, self.item % per_col);
            if col == COLUMNS.len() {
                out.push(b'}');
            } else if k == 0 {
                out.push(if col == 0 { b'{' } else { b',' });
                out.push(b'"');
                out.extend_from_slice(COLUMNS[col].as_bytes());
                out.extend_from_slice(b"\":[");
            } else if k <= batches {
                if k > 1 {
                    out.push(b',');
                }
                let from = (k - 1) * BATCH;
                self.snap.values(col, from..(from + BATCH).min(n), out);
            } else {
                out.push(b']');
            }
            self.item += 1;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(i: u32) -> ActuatorFrame {
        let mut a = ActuatorFrame::default();
        let s = &mut a.status;
        s.temp_c = 90.0 + (i % 13) as f32 * 0.37;
        s.water_c = if i % 5 == 0 { f32::NAN } else { 91.25 };
        s.setpoint_c = 93.0;
        s.pressure_bar = (i % 90) as f32 * 0.1;
        s.weight_g = if i % 3 == 0 { f32::NAN } else { i as f32 * 0.123 };
        s.heater_duty = 0.33;
        s.pump_duty = (i % 2) as f32;
        s.state = if i % 7 == 0 { EngineState::Brewing } else { EngineState::Ready };
        s.phase = if i % 4 == 0 { 0xFF } else { 2 };
        a
    }

    #[test]
    fn streamed_json_matches_the_column_encoding() {
        let mut h = History::new(300, 5.0);
        for i in 0..2000u32 {
            h.observe(1234.5 + i as f64 * 0.05, &frame(i), i % 11 == 0);
        }
        for secs in [0.0, 2.0, 30.0, 600.0] {
            let reference = serde_json::to_vec(&h.columns(secs)).unwrap();
            let snap = h.snapshot(secs);
            assert_eq!(snap.json_len(), reference.len());
            let whole = snap.to_json();
            assert_eq!(whole, reference, "{secs} s");
            assert_eq!(whole.capacity(), whole.len(), "allocated exactly");
            // in small pieces, as the firmware streams it
            let mut enc = snap.json();
            let (mut out, mut piece) = (Vec::new(), Vec::new());
            while enc.fill(&mut piece, 100) {
                assert!(piece.len() < 100 + 600);
                out.extend_from_slice(&piece);
                piece.clear();
            }
            out.extend_from_slice(&piece);
            assert_eq!(out, reference);
        }
        // a full ring: 300 rows of 24 bytes
        let full = h.snapshot(1e9);
        assert_eq!(full.rows(), 300);
        assert_eq!(full.heap_bytes(), 300 * 24);
        // an empty history is still the same JSON
        let empty = History::new(10, 5.0).snapshot(600.0).to_json();
        assert_eq!(empty, serde_json::to_vec(&HistoryColumns::default()).unwrap());
    }

    #[test]
    fn times_survive_months_of_uptime() {
        let mut h = History::new(50, 5.0);
        let a = frame(1);
        let day = 86_400.0;
        let mut t = 0.0;
        // sparse samples (every 6 h) to cover 120 days quickly, then a dense tail
        while t < 120.0 * day {
            h.observe(t, &a, false);
            t += 6.0 * 3600.0;
        }
        for i in 0..20 {
            h.observe(t + i as f64 * 0.2, &a, false);
        }
        let last = t + 19.0 * 0.2;
        let c = h.columns(2.0);
        let got = *c.t.last().unwrap();
        assert!((got - last).abs() < 0.002, "{got} vs {last}");
        assert!(c.t.len() >= 5 && c.t.windows(2).all(|w| w[1] > w[0]));
        assert!(got > u32::MAX as f64 / 1000.0, "past the old u32 ms limit");
    }
}
