//! Tiny length-prefixed binary protocol used between the engine and the emulator
//! (over stdio pipes or TCP), and available to firmware for a USB "hardware bridge".
//!
//! Frame: `u16 LE payload length | u8 kind | payload`. All integers little-endian,
//! floats IEEE-754 LE. The protocol is lockstep: the emulator sends `Sensors`, the
//! engine answers with exactly one `Actuators` carrying the same `cycle`.

use crate::{ActuatorFrame, EngineState, EngineStatus, SensorFrame};

pub const PROTOCOL_VERSION: u16 = 5;   // v3: thermocouple + cold junction replace the NTC; v4: pressure ripple; v5: power input, standby countdown
// (v5 Actuators grew two trailing u32s, missed cycles and frame anomalies: an additive change. The
// decoder accepts the frame with or without them, so the version stays 5.)
pub const MAX_FRAME: usize = 3 + 96;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Message {
    /// Opens a session. Sent by the machine side (emulator, or the PC end of a
    /// hardware bridge) with the mains frequency its frames are ticked at; the
    /// engine side answers with its own Hello.
    Hello {
        version: u16,
        mains_hz: u8,
    },
    Sensors(SensorFrame),
    Actuators(ActuatorFrame),
    Bye,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// Not enough bytes yet for a whole frame.
    Incomplete,
    UnknownKind(u8),
    BadLength,
}

const TC_NONE: i32 = i32::MIN;
const CJ_NONE: i16 = i16::MIN;

const K_HELLO: u8 = 1;
const K_SENSORS: u8 = 2;
const K_ACTUATORS: u8 = 3;
const K_BYE: u8 = 4;

struct W<'a> {
    buf: &'a mut [u8],
    pos: usize,
}
impl W<'_> {
    fn put(&mut self, b: &[u8]) {
        self.buf[self.pos..self.pos + b.len()].copy_from_slice(b);
        self.pos += b.len();
    }
    fn u8(&mut self, v: u8) {
        self.put(&[v]);
    }
    fn u16(&mut self, v: u16) {
        self.put(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.put(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.put(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.put(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.put(&v.to_le_bytes());
    }
}

struct R<'a> {
    buf: &'a [u8],
    pos: usize,
}
impl R<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let s = self
            .buf
            .get(self.pos..self.pos + N)
            .ok_or(WireError::BadLength)?;
        self.pos += N;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.take()?))
    }
    fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn i32(&mut self) -> Result<i32, WireError> {
        Ok(i32::from_le_bytes(self.take()?))
    }
    fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn f32(&mut self) -> Result<f32, WireError> {
        Ok(f32::from_le_bytes(self.take()?))
    }
}

/// Encode into `out` (must be at least [`MAX_FRAME`] bytes). Returns bytes written.
pub fn encode(msg: &Message, out: &mut [u8]) -> usize {
    let mut w = W { buf: out, pos: 3 };
    let kind = match msg {
        Message::Hello { version, mains_hz } => {
            w.u16(*version);
            w.u8(*mains_hz);
            K_HELLO
        }
        Message::Sensors(s) => {
            w.u32(s.cycle);
            w.u64(s.t_us);
            // `None` travels as the type's minimum: no real reading gets there (-2.1 V, -327 C).
            w.i32(s.tc_uv.unwrap_or(TC_NONE));
            w.u16(s.cj_cc.unwrap_or(CJ_NONE) as u16);
            w.u16(s.pressure_mv);
            w.u16(s.pressure_pp_mv);
            w.i32(s.scale_mg);
            w.u8(s.inputs);
            K_SENSORS
        }
        Message::Actuators(a) => {
            w.u32(a.cycle);
            w.u8((a.heater as u8) | (a.pump as u8) << 1 | (a.valve as u8) << 2
                | (a.lamps[0] as u8) << 3 | (a.lamps[1] as u8) << 4 | (a.lamps[2] as u8) << 5);
            let s = &a.status;
            w.u8(s.state as u8);
            w.u16(s.faults);
            w.u8(s.phase);
            for v in [
                s.temp_c,
                s.setpoint_c,
                s.pressure_bar,
                s.target_pressure_bar,
                s.flow_ml_s,
                s.target_flow_ml_s,
                s.weight_g,
                s.shot_time_s,
                s.heater_duty,
                s.pump_duty,
                s.boost_c,
                s.heat_soak,
                s.water_c,
                s.group_c,
                s.standby_in_s,
            ] {
                w.f32(v);
            }
            w.u32(s.missed_cycles);
            w.u32(s.frame_anomalies);
            K_ACTUATORS
        }
        Message::Bye => K_BYE,
    };
    let end = w.pos;
    let len = end - 3;
    out[0..2].copy_from_slice(&(len as u16).to_le_bytes());
    out[2] = kind;
    end
}

/// Try to decode one frame from the front of `buf`. Returns the message and the
/// number of bytes consumed.
pub fn decode(buf: &[u8]) -> Result<(Message, usize), WireError> {
    if buf.len() < 3 {
        return Err(WireError::Incomplete);
    }
    let len = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    if len > MAX_FRAME - 3 {
        return Err(WireError::BadLength);
    }
    if buf.len() < 3 + len {
        return Err(WireError::Incomplete);
    }
    let mut r = R {
        buf: &buf[3..3 + len],
        pos: 0,
    };
    let msg = match buf[2] {
        K_HELLO => Message::Hello {
            version: r.u16()?,
            mains_hz: r.u8()?,
        },
        K_SENSORS => Message::Sensors(SensorFrame {
            cycle: r.u32()?,
            t_us: r.u64()?,
            tc_uv: Some(r.i32()?).filter(|&v| v != TC_NONE),
            cj_cc: Some(r.u16()? as i16).filter(|&v| v != CJ_NONE),
            pressure_mv: r.u16()?,
            pressure_pp_mv: r.u16()?,
            scale_mg: r.i32()?,
            inputs: r.u8()?,
        }),
        K_ACTUATORS => {
            let cycle = r.u32()?;
            let flags = r.u8()?;
            let state = EngineState::from_u8(r.u8()?);
            let faults = r.u16()?;
            let phase = r.u8()?;
            let mut f = [0f32; 15];
            for v in f.iter_mut() {
                *v = r.f32()?;
            }
            // trailing counters (added within v5): absent from older engines' frames
            let (missed_cycles, frame_anomalies) = if r.pos < len { (r.u32()?, r.u32()?) } else { (0, 0) };
            Message::Actuators(ActuatorFrame {
                cycle,
                heater: flags & 1 != 0,
                pump: flags & 2 != 0,
                valve: flags & 4 != 0,
                lamps: [flags & 8 != 0, flags & 16 != 0, flags & 32 != 0],
                status: EngineStatus {
                    state,
                    faults,
                    phase,
                    temp_c: f[0],
                    setpoint_c: f[1],
                    pressure_bar: f[2],
                    target_pressure_bar: f[3],
                    flow_ml_s: f[4],
                    target_flow_ml_s: f[5],
                    weight_g: f[6],
                    shot_time_s: f[7],
                    heater_duty: f[8],
                    pump_duty: f[9],
                    boost_c: f[10],
                    heat_soak: f[11],
                    water_c: f[12],
                    group_c: f[13],
                    standby_in_s: f[14],
                    missed_cycles,
                    frame_anomalies,
                },
            })
        }
        K_BYE => Message::Bye,
        k => return Err(WireError::UnknownKind(k)),
    };
    if r.pos != len {
        return Err(WireError::BadLength);
    }
    Ok((msg, 3 + len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all() {
        let msgs = [
            Message::Hello {
                version: PROTOCOL_VERSION,
                mains_hz: 60,
            },
            Message::Sensors(SensorFrame {
                cycle: 7,
                t_us: 123_456_789,
                tc_uv: Some(-2_140),
                cj_cc: None,
                pressure_mv: 3001,
                pressure_pp_mv: 412,
                scale_mg: 36_100,
                inputs: 0b1001,
            }),
            Message::Sensors(SensorFrame {
                cycle: 8,
                tc_uv: None,
                cj_cc: Some(-1_234),
                ..Default::default()
            }),
            Message::Actuators(ActuatorFrame {
                cycle: 7,
                heater: true,
                pump: false,
                valve: true,
                lamps: [true, false, true],
                status: EngineStatus {
                    state: EngineState::Brewing,
                    standby_in_s: 3_599.5,
                    faults: 3,
                    phase: 2,
                    temp_c: 93.5,
                    target_flow_ml_s: f32::NAN,
                    missed_cycles: 70_000,
                    frame_anomalies: 3,
                    ..Default::default()
                },
            }),
            Message::Bye,
        ];
        let mut buf = [0u8; MAX_FRAME];
        for m in msgs {
            let n = encode(&m, &mut buf);
            let (d, used) = decode(&buf[..n]).unwrap();
            assert_eq!(used, n);
            match (m, d) {
                (Message::Actuators(a), Message::Actuators(b)) => {
                    assert_eq!(a.status.temp_c, b.status.temp_c);
                    assert!(b.status.target_flow_ml_s.is_nan());
                    assert_eq!(a.valve, b.valve);
                    assert_eq!(a.status.standby_in_s, b.status.standby_in_s);
                    assert_eq!(a.lamps, b.lamps);
                    assert_eq!(a.status.missed_cycles, b.status.missed_cycles);
                    assert_eq!(a.status.frame_anomalies, b.status.frame_anomalies);
                }
                (a, b) => assert_eq!(a, b),
            }
            assert_eq!(decode(&buf[..n - 1]), Err(WireError::Incomplete));
        }
    }

    #[test]
    fn decodes_actuators_without_the_trailing_counters() {
        // an engine built before the counters: 8 bytes shorter, still decodes, counters 0
        let a = ActuatorFrame {
            cycle: 9,
            heater: true,
            status: EngineStatus { missed_cycles: 5, frame_anomalies: 1, temp_c: 90.0, ..Default::default() },
            ..Default::default()
        };
        let mut buf = [0u8; MAX_FRAME];
        let n = encode(&Message::Actuators(a), &mut buf);
        let old_len = (n - 3 - 8) as u16;
        buf[0..2].copy_from_slice(&old_len.to_le_bytes());
        let (d, used) = decode(&buf[..n - 8]).unwrap();
        assert_eq!(used, n - 8);
        let Message::Actuators(b) = d else { panic!("{d:?}") };
        assert!(b.heater && b.status.temp_c == 90.0);
        assert_eq!((b.status.missed_cycles, b.status.frame_anomalies), (0, 0));
    }
}
