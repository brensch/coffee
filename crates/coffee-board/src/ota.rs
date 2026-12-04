//! Checks an uploaded ESP app image as it streams in, before and while it is written to
//! the other OTA slot (`espflash save-image` output, ESP-IDF image format).
//!
//! ```text
//! header   := magic 0xE9, segment_count, spi_mode, spi_speed_size, entry:u32, wp_pin,
//!             spi_pin_drv[3], chip_id:u16, min_chip_rev, min_rev_full:u16, max_rev_full:u16,
//!             reserved[4], hash_appended                                  (24 bytes)
//! segment  := load_addr:u32 data_len:u32 data[data_len]
//! trailer  := zero padding, then the checksum byte (0xEF ^ every segment data byte) as the
//!             last byte of a 16-byte block; then a SHA-256 of all of it if hash_appended
//! ```
//!
//! The first segment starts with the app descriptor (`esp_app_desc_t`, magic 0xABCD5432),
//! whose `project_name` tells a machine build from a `bridge` build. The bootloader checks the
//! checksum and hash again at boot (and falls back to the other slot if they fail); this check
//! is about refusing the wrong file early, before the old image's slot-mate is overwritten.

use alloc::string::String;

pub const IMAGE_MAGIC: u8 = 0xE9;
/// `esp_chip_id_t` of the ESP32-C6.
pub const CHIP_ID_ESP32C6: u16 = 0x000D;
pub const APP_DESC_MAGIC: u32 = 0xABCD_5432;
/// `project_name` of a machine build (the crate name, the default of `esp_app_desc!`).
pub const PROJECT_MACHINE: &str = "coffee-firmware";
/// `project_name` of a `bridge` build: never accepted by a machine's OTA.
pub const PROJECT_BRIDGE: &str = "coffee-firmware-bridge";

const HEADER: usize = 24;
const SEGMENT_HEADER: usize = 8;
const MAX_SEGMENTS: u8 = 16;
/// magic, secure_version, reserved[2], version[32], project_name[32].
const DESC_NEEDED: usize = 4 + 4 + 8 + 32 + 32;
const PROJECT_AT: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    NotAnImage,
    WrongChip(u16),
    BadSegments,
    NoAppDescriptor,
    WrongProject(String),
    /// The image (as its headers describe it) doesn't fit the slot.
    TooLarge,
    BadChecksum,
    /// The upload ended before the image did.
    Truncated,
}

impl core::fmt::Display for ImageError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ImageError::NotAnImage => write!(f, "not an ESP app image (use espflash save-image, without --merge)"),
            ImageError::WrongChip(c) => write!(f, "image is for chip id {c:#06x}, not the ESP32-C6 ({CHIP_ID_ESP32C6:#06x})"),
            ImageError::BadSegments => write!(f, "image segment table is invalid"),
            ImageError::NoAppDescriptor => write!(f, "image has no app descriptor"),
            ImageError::WrongProject(p) if p == PROJECT_BRIDGE => {
                write!(f, "that is a bridge (hardware-in-the-loop) build; build without --features bridge")
            }
            ImageError::WrongProject(p) => write!(f, "image is project {p:?}, not {PROJECT_MACHINE:?}"),
            ImageError::TooLarge => write!(f, "image does not fit the OTA slot"),
            ImageError::BadChecksum => write!(f, "image checksum mismatch (corrupt upload?)"),
            ImageError::Truncated => write!(f, "upload ended before the image did"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Header,
    SegmentHeader,
    SegmentData,
    Padding,
    Hash,
    Done,
}

/// Streaming validator: `feed` every byte of the upload in order (in any pieces), then
/// `finish`. Errors are sticky.
pub struct ImageCheck {
    project: &'static str,
    slot_size: usize,
    state: State,
    /// Bytes consumed so far.
    pos: usize,
    buf: [u8; HEADER],
    have: usize,
    segments: u8,
    segment: u8,
    seg_left: usize,
    hash_appended: bool,
    checksum: u8,
    desc: [u8; DESC_NEEDED],
    desc_have: usize,
    hash_left: usize,
    error: Option<ImageError>,
}

impl ImageCheck {
    pub fn new(project: &'static str, slot_size: usize) -> Self {
        Self {
            project,
            slot_size,
            state: State::Header,
            pos: 0,
            buf: [0; HEADER],
            have: 0,
            segments: 0,
            segment: 0,
            seg_left: 0,
            hash_appended: false,
            checksum: 0xEF,
            desc: [0; DESC_NEEDED],
            desc_have: 0,
            hash_left: 0,
            error: None,
        }
    }

    /// Check the next bytes. Once the header and the app descriptor have passed (the first
    /// ~130 bytes), the image is known to be the right kind; later errors mean corruption.
    pub fn feed(&mut self, mut data: &[u8]) -> Result<(), ImageError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        while !data.is_empty() {
            let used = match self.step(data) {
                Ok(n) => n,
                Err(e) => {
                    self.error = Some(e.clone());
                    return Err(e);
                }
            };
            self.pos += used;
            data = &data[used..];
        }
        Ok(())
    }

    /// Bytes of image (as its headers describe it), once complete.
    pub fn image_len(&self) -> Option<usize> {
        (self.state == State::Done).then_some(self.pos)
    }

    /// The whole upload was fed: the image must be complete and valid.
    pub fn finish(&self) -> Result<usize, ImageError> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        self.image_len().ok_or(ImageError::Truncated)
    }

    fn collect(&mut self, data: &[u8], need: usize) -> usize {
        let n = (need - self.have).min(data.len());
        self.buf[self.have..self.have + n].copy_from_slice(&data[..n]);
        self.have += n;
        n
    }

    fn step(&mut self, data: &[u8]) -> Result<usize, ImageError> {
        match self.state {
            State::Header => {
                let n = self.collect(data, HEADER);
                if self.have >= 1 && self.buf[0] != IMAGE_MAGIC {
                    return Err(ImageError::NotAnImage);
                }
                if self.have == HEADER {
                    let b = self.buf;
                    self.segments = b[1];
                    if !(1..=MAX_SEGMENTS).contains(&self.segments) {
                        return Err(ImageError::BadSegments);
                    }
                    let chip = u16::from_le_bytes([b[12], b[13]]);
                    if chip != CHIP_ID_ESP32C6 {
                        return Err(ImageError::WrongChip(chip));
                    }
                    self.hash_appended = b[23] == 1;
                    self.have = 0;
                    self.state = State::SegmentHeader;
                }
                Ok(n)
            }
            State::SegmentHeader => {
                let n = self.collect(data, SEGMENT_HEADER);
                if self.have == SEGMENT_HEADER {
                    let len = u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
                    if len % 4 != 0 {
                        return Err(ImageError::BadSegments);
                    }
                    if self.pos + n + len + 16 + 32 > self.slot_size {
                        return Err(ImageError::TooLarge);
                    }
                    if self.segment == 0 && len < DESC_NEEDED {
                        return Err(ImageError::NoAppDescriptor);
                    }
                    self.seg_left = len;
                    self.have = 0;
                    self.state = State::SegmentData;
                    if len == 0 {
                        self.end_segment();
                    }
                }
                Ok(n)
            }
            State::SegmentData => {
                let n = self.seg_left.min(data.len());
                let d = &data[..n];
                for &b in d {
                    self.checksum ^= b;
                }
                if self.segment == 0 && self.desc_have < DESC_NEEDED {
                    let k = (DESC_NEEDED - self.desc_have).min(n);
                    self.desc[self.desc_have..self.desc_have + k].copy_from_slice(&d[..k]);
                    self.desc_have += k;
                    if self.desc_have == DESC_NEEDED {
                        self.check_desc()?;
                    }
                }
                self.seg_left -= n;
                if self.seg_left == 0 {
                    self.end_segment();
                }
                Ok(n)
            }
            State::Padding => {
                // the checksum is the byte that ends a 16-byte block
                if self.pos % 16 != 15 {
                    let n = (15 - self.pos % 16).min(data.len());
                    return Ok(n);
                }
                if data[0] != self.checksum {
                    return Err(ImageError::BadChecksum);
                }
                self.hash_left = if self.hash_appended { 32 } else { 0 };
                self.state = if self.hash_appended { State::Hash } else { State::Done };
                Ok(1)
            }
            State::Hash => {
                let n = self.hash_left.min(data.len());
                self.hash_left -= n;
                if self.hash_left == 0 {
                    self.state = State::Done;
                }
                Ok(n)
            }
            // trailing bytes after a complete image (padding some tools add): ignored
            State::Done => Ok(data.len()),
        }
    }

    fn end_segment(&mut self) {
        self.segment += 1;
        self.state = if self.segment == self.segments { State::Padding } else { State::SegmentHeader };
    }

    fn check_desc(&self) -> Result<(), ImageError> {
        let d = &self.desc;
        if u32::from_le_bytes([d[0], d[1], d[2], d[3]]) != APP_DESC_MAGIC {
            return Err(ImageError::NoAppDescriptor);
        }
        let name = &d[PROJECT_AT..PROJECT_AT + 32];
        let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(32)];
        if name != self.project.as_bytes() {
            return Err(ImageError::WrongProject(String::from_utf8_lossy(name).into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// A synthetic image laid out the way espflash writes one.
    fn image(project: &str, chip: u16, hash: bool) -> Vec<u8> {
        let mut desc = alloc::vec![0u8; 256];
        desc[..4].copy_from_slice(&APP_DESC_MAGIC.to_le_bytes());
        desc[16..21].copy_from_slice(b"0.1.0");
        desc[PROJECT_AT..PROJECT_AT + project.len()].copy_from_slice(project.as_bytes());
        let segs: [(u32, Vec<u8>); 3] = [
            (0x4200_0020, desc.iter().copied().chain((0..1000u32).map(|i| (i * 7) as u8)).collect()),
            (0x4080_0000, (0..2048u32).map(|i| (i * 13 + 1) as u8).collect()),
            (0x4203_0020, (0..5000u32).map(|i| (i ^ 0x5a) as u8).collect()),
        ];
        let mut out = alloc::vec![IMAGE_MAGIC, segs.len() as u8, 2, 0x20];
        out.extend_from_slice(&0x4080_0400u32.to_le_bytes());
        out.extend_from_slice(&[0xEE, 0, 0, 0]);
        out.extend_from_slice(&chip.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0xFF, 0xFF, 0, 0, 0, 0]);
        out.push(hash as u8);
        assert_eq!(out.len(), HEADER);
        let mut ck = 0xEFu8;
        for (addr, data) in &segs {
            let mut d = data.clone();
            d.resize(d.len().next_multiple_of(4), 0);
            out.extend_from_slice(&addr.to_le_bytes());
            out.extend_from_slice(&(d.len() as u32).to_le_bytes());
            for b in &d {
                ck ^= b;
            }
            out.extend_from_slice(&d);
        }
        while out.len() % 16 != 15 {
            out.push(0);
        }
        out.push(ck);
        if hash {
            out.extend_from_slice(&[0xAB; 32]);
        }
        out
    }

    fn check(img: &[u8], piece: usize) -> Result<usize, ImageError> {
        let mut c = ImageCheck::new(PROJECT_MACHINE, 0x1A_0000);
        for p in img.chunks(piece) {
            c.feed(p)?;
        }
        c.finish()
    }

    #[test]
    fn accepts_a_machine_image_in_any_pieces() {
        for hash in [false, true] {
            let img = image(PROJECT_MACHINE, CHIP_ID_ESP32C6, hash);
            for piece in [1, 7, 1460, 4096, img.len()] {
                assert_eq!(check(&img, piece), Ok(img.len()), "piece {piece}");
            }
        }
    }

    #[test]
    fn refuses_the_wrong_file() {
        let good = image(PROJECT_MACHINE, CHIP_ID_ESP32C6, true);
        // a bridge build, another chip, another project, not an image at all
        let e = check(&image(PROJECT_BRIDGE, CHIP_ID_ESP32C6, true), 4096).unwrap_err();
        assert_eq!(e, ImageError::WrongProject(PROJECT_BRIDGE.into()));
        assert!(alloc::format!("{e}").contains("bridge"));
        assert_eq!(check(&image(PROJECT_MACHINE, 0x0005, true), 4096), Err(ImageError::WrongChip(5)));
        assert!(matches!(check(&image("other-app", CHIP_ID_ESP32C6, true), 4096), Err(ImageError::WrongProject(_))));
        assert_eq!(check(b"PK\x03\x04 zip file", 4096), Err(ImageError::NotAnImage));
        // corrupted data, a truncated upload, a lying segment table
        let mut bad = good.clone();
        bad[3000] ^= 1;
        assert_eq!(check(&bad, 4096), Err(ImageError::BadChecksum));
        assert_eq!(check(&good[..good.len() - 40], 4096), Err(ImageError::Truncated));
        let mut bad = good.clone();
        bad[HEADER + 4..HEADER + 8].copy_from_slice(&0x0100_0000u32.to_le_bytes());
        assert_eq!(check(&bad, 4096), Err(ImageError::TooLarge));
        let mut bad = good.clone();
        bad[1] = 0;
        assert_eq!(check(&bad, 4096), Err(ImageError::BadSegments));
        // the verdict on the kind of file comes from the first sector alone
        let mut c = ImageCheck::new(PROJECT_MACHINE, 0x1A_0000);
        assert!(c.feed(&image(PROJECT_BRIDGE, CHIP_ID_ESP32C6, true)[..4096]).is_err());
        let mut c = ImageCheck::new(PROJECT_MACHINE, 0x1A_0000);
        assert!(c.feed(&good[..4096]).is_ok());
    }
}
