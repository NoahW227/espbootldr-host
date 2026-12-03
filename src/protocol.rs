//! Wire protocol spoken between this host tool and the bootloader.
//! See PROTOCOL.md for the full description given to students.
//!
//! Host -> device frame (all integers little-endian):
//!
//! ```text
//! +------+------+-----+---------+-------------------+---------+
//! | 0xA5 | 0x5A | cmd | len u16 | payload[len]      | crc u32 |
//! +------+------+-----+---------+-------------------+---------+
//! ```
//!
//! `crc` is CRC-32 (IEEE 802.3 / zlib / "CRC-32/ISO-HDLC") over
//! `cmd || len || payload` (everything except the two magic bytes and the crc).
//!
//! Device -> host response: a single byte, ACK (0x06) or NACK (0x15).
//! Any other bytes the device sends are treated as log text and printed.

pub const MAGIC: [u8; 2] = [0xA5, 0x5A];
pub const ACK: u8 = 0x06;
pub const NACK: u8 = 0x15;

/// Largest payload a frame may carry. Devices must accept frames up to this size.
pub const MAX_PAYLOAD: usize = 4096;
/// Bytes of a DATA payload used by the offset field.
pub const DATA_HEADER_LEN: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cmd {
    /// No payload. "Are you there?" Device replies ACK.
    Hello = 0x01,
    /// Payload: image_size u32 || image_crc32 u32. Device prepares to receive.
    Start = 0x02,
    /// Payload: offset u32 || data bytes. Device writes data at flash 0x110000 + offset.
    Data = 0x03,
    /// No payload. Device checks size + CRC of everything it received.
    End = 0x04,
    /// No payload. Device replies ACK (the image is never actually run).
    Boot = 0x05,
}

impl Cmd {
    pub fn name(self) -> &'static str {
        match self {
            Cmd::Hello => "HELLO",
            Cmd::Start => "START",
            Cmd::Data => "DATA",
            Cmd::End => "END",
            Cmd::Boot => "BOOT",
        }
    }
}

pub fn crc32(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// Build a complete frame ready to write to the serial port.
pub fn encode_frame(cmd: Cmd, payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= MAX_PAYLOAD, "payload too large");
    let mut f = Vec::with_capacity(2 + 1 + 2 + payload.len() + 4);
    f.extend_from_slice(&MAGIC);
    f.push(cmd as u8);
    f.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    f.extend_from_slice(payload);
    let crc = crc32(&f[2..]);
    f.extend_from_slice(&crc.to_le_bytes());
    f
}

pub fn start_payload(image: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8);
    p.extend_from_slice(&(image.len() as u32).to_le_bytes());
    p.extend_from_slice(&crc32(image).to_le_bytes());
    p
}

pub fn data_payload(offset: u32, chunk: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(DATA_HEADER_LEN + chunk.len());
    p.extend_from_slice(&offset.to_le_bytes());
    p.extend_from_slice(chunk);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal reference parser, used only to check the encoder.
    fn decode(f: &[u8]) -> Option<(u8, Vec<u8>)> {
        if f.len() < 9 || f[0..2] != MAGIC {
            return None;
        }
        let len = u16::from_le_bytes([f[3], f[4]]) as usize;
        if f.len() != 5 + len + 4 {
            return None;
        }
        let crc = u32::from_le_bytes(f[5 + len..].try_into().unwrap());
        (crc == crc32(&f[2..5 + len])).then(|| (f[2], f[5..5 + len].to_vec()))
    }

    #[test]
    fn crc_matches_standard_check_value() {
        // Standard check value for CRC-32/ISO-HDLC.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn hello_frame_bytes() {
        let f = encode_frame(Cmd::Hello, &[]);
        let crc = crc32(&[0x01, 0x00, 0x00]).to_le_bytes();
        assert_eq!(f, [0xA5, 0x5A, 0x01, 0x00, 0x00, crc[0], crc[1], crc[2], crc[3]]);
    }

    fn hex(s: &str) -> Vec<u8> {
        s.split(' ').map(|b| u8::from_str_radix(b, 16).unwrap()).collect()
    }

    /// These exact bytes are printed in PROTOCOL.md; keep them in sync.
    #[test]
    fn documented_example_frames() {
        let img = b"hello";
        assert_eq!(encode_frame(Cmd::Hello, &[]), hex("a5 5a 01 00 00 25 b3 83 fe"));
        assert_eq!(
            encode_frame(Cmd::Start, &start_payload(img)),
            hex("a5 5a 02 08 00 05 00 00 00 86 a6 10 36 40 09 63 f8")
        );
        assert_eq!(
            encode_frame(Cmd::Data, &data_payload(0, img)),
            hex("a5 5a 03 09 00 00 00 00 00 68 65 6c 6c 6f 81 7b 34 87")
        );
        assert_eq!(encode_frame(Cmd::End, &[]), hex("a5 5a 04 00 00 ce 71 48 f8"));
        assert_eq!(encode_frame(Cmd::Boot, &[]), hex("a5 5a 05 00 00 f9 1b 8a f9"));
    }

    #[test]
    fn round_trip_data() {
        let chunk: Vec<u8> = (0..=255).collect();
        let f = encode_frame(Cmd::Data, &data_payload(0x1234, &chunk));
        let (cmd, p) = decode(&f).unwrap();
        assert_eq!(cmd, Cmd::Data as u8);
        assert_eq!(&p[..4], &0x1234u32.to_le_bytes());
        assert_eq!(&p[4..], &chunk[..]);
    }

    #[test]
    fn corrupted_frame_fails_crc() {
        let mut f = encode_frame(Cmd::Start, &start_payload(b"abc"));
        f[6] ^= 1;
        assert!(decode(&f).is_none());
    }
}
