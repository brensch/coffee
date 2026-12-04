//! The LP core publishes to the HP core through one fixed block of LP RAM. Every field is a
//! 32-bit word written only by the LP core with volatile stores (no atomics: LR/SC across the LP bus is not something to
//! rely on), and the sensor record is guarded by a sequence lock so the HP core never sees half an
//! update.

use core::cell::UnsafeCell;
use core::sync::atomic::{Ordering, fence};

/// LP RAM is 0x5000_0000..0x5000_4000. The mailbox takes the last 256 bytes; the LP program's
/// linker script (firmware/lp/link-coffee-lp.x) ends its RAM, and so its stack, below it.
pub const ADDR: usize = 0x5000_3F00;
pub const RESERVED: usize = 0x100;
/// Written by the LP core once it is running this layout.
pub const MAGIC: u32 = 0xC0FF_EE1F;
pub const LAYOUT: u32 = 1;

/// One 32-bit word with volatile access.
#[repr(transparent)]
pub struct Word(UnsafeCell<u32>);

// One writer per word, 32-bit aligned volatile accesses are single bus transactions.
unsafe impl Sync for Word {}

impl Word {
    pub const fn new() -> Self {
        Self(UnsafeCell::new(0))
    }
    #[inline(always)]
    pub fn get(&self) -> u32 {
        unsafe { self.0.get().read_volatile() }
    }
    #[inline(always)]
    pub fn set(&self, v: u32) {
        unsafe { self.0.get().write_volatile(v) }
    }
    #[inline(always)]
    pub fn get_i32(&self) -> i32 {
        self.get() as i32
    }
    #[inline(always)]
    pub fn set_i32(&self, v: i32) {
        self.set(v as u32)
    }
}

impl Default for Word {
    fn default() -> Self {
        Self::new()
    }
}

#[repr(C)]
#[derive(Default)]
pub struct Mailbox {
    // ---- written by the LP core ----
    /// [`MAGIC`] once the LP program is running.
    pub magic: Word,
    /// [`LAYOUT`].
    pub layout: Word,
    /// LP uptime, ms (wraps after 49.7 days; only differences are used).
    pub lp_ms: Word,
    /// Sequence lock over the sensor record below: odd while the LP core is writing it.
    pub seq: Word,
    /// Latest thermocouple EMF across the MCP3421, uV.
    pub tc_uv: Word,
    /// Count of fresh MCP3421 conversions (changes when `tc_uv` is new).
    pub tc_count: Word,
    /// Latest cold junction (TMP117), centi-degrees C.
    pub cj_cc: Word,
    /// Count of fresh TMP117 readings.
    pub cj_count: Word,
    /// I2C transactions that failed or timed out, total.
    pub i2c_errors: Word,
    /// [`crate::cutout::Reason`] as u32: 0 while `ARM` is high.
    pub reason: Word,
    /// Times `ARM` dropped since the LP core started.
    pub trips: Word,
}

const _: () = assert!(core::mem::size_of::<Mailbox>() <= RESERVED);
const _: () = assert!(ADDR + RESERVED == 0x5000_4000);

/// One consistent sensor record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub tc_uv: i32,
    pub tc_count: u32,
    pub cj_cc: i32,
    pub cj_count: u32,
}

impl Mailbox {
    pub const fn new() -> Self {
        Self {
            magic: Word::new(),
            layout: Word::new(),
            lp_ms: Word::new(),
            seq: Word::new(),
            tc_uv: Word::new(),
            tc_count: Word::new(),
            cj_cc: Word::new(),
            cj_count: Word::new(),
            i2c_errors: Word::new(),
            reason: Word::new(),
            trips: Word::new(),
        }
    }

    /// The mailbox in LP RAM.
    ///
    /// # Safety
    /// Only on the ESP32-C6 (either core), and only while nothing else uses the top of LP RAM.
    pub unsafe fn at_lp_ram() -> &'static Mailbox {
        unsafe { &*(ADDR as *const Mailbox) }
    }

    /// LP side: publish a sensor record.
    pub fn write_sample(&self, s: Sample) {
        let q = self.seq.get();
        self.seq.set(q.wrapping_add(1) | 1);
        fence(Ordering::SeqCst);
        self.tc_uv.set_i32(s.tc_uv);
        self.tc_count.set(s.tc_count);
        self.cj_cc.set_i32(s.cj_cc);
        self.cj_count.set(s.cj_count);
        fence(Ordering::SeqCst);
        self.seq.set((q | 1).wrapping_add(1));
    }

    /// HP side: read a consistent sensor record, or `None` if the LP core kept writing through
    /// every attempt (it writes a few words every ~10 ms, so this needs a stuck-odd sequence).
    pub fn read_sample(&self) -> Option<Sample> {
        for _ in 0..8 {
            let a = self.seq.get();
            if a & 1 == 1 {
                continue;
            }
            fence(Ordering::SeqCst);
            let s = Sample {
                tc_uv: self.tc_uv.get_i32(),
                tc_count: self.tc_count.get(),
                cj_cc: self.cj_cc.get_i32(),
                cj_count: self.cj_count.get(),
            };
            fence(Ordering::SeqCst);
            if self.seq.get() == a {
                return Some(s);
            }
        }
        None
    }

    /// Is an LP program with this layout running?
    pub fn lp_present(&self) -> bool {
        self.magic.get() == MAGIC && self.layout.get() == LAYOUT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seqlock_round_trip() {
        let m = Mailbox::new();
        assert_eq!(m.read_sample(), Some(Sample { tc_uv: 0, tc_count: 0, cj_cc: 0, cj_count: 0 }));
        let s = Sample { tc_uv: -1234, tc_count: 7, cj_cc: 2512, cj_count: 3 };
        m.write_sample(s);
        assert_eq!(m.seq.get() & 1, 0);
        assert_eq!(m.read_sample(), Some(s));
    }

    #[test]
    fn seqlock_refuses_a_torn_record() {
        let m = Mailbox::new();
        m.seq.set(5); // writer mid-update (or died there)
        assert_eq!(m.read_sample(), None);
    }

    #[test]
    fn seqlock_survives_wrap() {
        let m = Mailbox::new();
        m.seq.set(u32::MAX - 1);
        m.write_sample(Sample { tc_uv: 1, tc_count: 1, cj_cc: 1, cj_count: 1 });
        assert_eq!(m.seq.get() & 1, 0);
        assert!(m.read_sample().is_some());
    }

    #[test]
    fn fits_in_reserved_block() {
        assert!(core::mem::size_of::<Mailbox>() <= RESERVED);
        assert_eq!(core::mem::size_of::<Mailbox>() % 4, 0);
    }
}
