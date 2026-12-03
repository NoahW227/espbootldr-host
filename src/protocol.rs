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
//! It protects each frame in transit. The image as a whole is checked with
//! the SHA-256 hash sent in START.
//!
//! Device -> host response: a single byte, ACK (0x06) or NACK (0x15).
//! Any other bytes the device sends are treated as log text and printed.

use sha2::{Digest, Sha256};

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
    /// Payload: image_size u32 || image_sha256 [u8; 32]. Device prepares to receive.
    Start = 0x02,
    /// Payload: offset u32 || data bytes. Device writes data at flash 0x110000 + offset.
    Data = 0x03,
    /// No payload. Device checks size + SHA-256 of everything it received.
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

/// CRC-32 used for the per-frame checksum.
pub fn crc32(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// SHA-256 used for the whole-image check in START.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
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

pub fn start_payload(size: u32, hash: &[u8; 32]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + 32);
    p.extend_from_slice(&size.to_le_bytes());
    p.extend_from_slice(hash);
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

    fn unhex(s: &str) -> Vec<u8> {
        s.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect()
    }

    #[test]
    fn crc_matches_standard_check_value() {
        // Standard check value for CRC-32/ISO-HDLC.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn sha256_matches_standard_test_vector() {
        // FIPS 180-2 test vector.
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// These exact bytes are printed in PROTOCOL.md; keep them in sync.
    #[test]
    fn documented_example_frames() {
        let img = b"hello";
        assert_eq!(encode_frame(Cmd::Hello, &[]), unhex("a5 5a 01 00 00 25 b3 83 fe"));
        assert_eq!(
            encode_frame(Cmd::Start, &start_payload(img.len() as u32, &sha256(img))),
            unhex(
                "a5 5a 02 24 00 05 00 00 00
                 2c f2 4d ba 5f b0 a3 0e 26 e8 3b 2a c5 b9 e2 9e
                 1b 16 1e 5c 1f a7 42 5e 73 04 33 62 93 8b 98 24
                 40 2b 1e 46"
            )
        );
        assert_eq!(
            encode_frame(Cmd::Data, &data_payload(0, img)),
            unhex("a5 5a 03 09 00 00 00 00 00 68 65 6c 6c 6f 81 7b 34 87")
        );
        assert_eq!(encode_frame(Cmd::End, &[]), unhex("a5 5a 04 00 00 ce 71 48 f8"));
        assert_eq!(encode_frame(Cmd::Boot, &[]), unhex("a5 5a 05 00 00 f9 1b 8a f9"));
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
        let mut f = encode_frame(Cmd::Start, &start_payload(3, &sha256(b"abc")));
        f[6] ^= 1;
        assert!(decode(&f).is_none());
    }
}
