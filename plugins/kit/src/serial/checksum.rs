//! Message checksums: the simple sums serial sensors use and the common CRCs.
//! Each sits at the end of its message, in the algorithm's usual byte order
//! unless the packet schema says otherwise.

use serde::Deserialize;

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    /// The low byte of the sum of the bytes (the GY sensor modules).
    Sum8,
    /// The two's complement of `sum8` (the bytes plus it add up to 0).
    Twos8,
    /// All bytes XORed together (NMEA's, in binary).
    Xor8,
    /// CRC-8 (polynomial 0x07, init 0).
    Crc8,
    /// CRC-8/MAXIM, Dallas 1-Wire (reflected 0x31).
    Crc8Maxim,
    /// CRC-16/MODBUS (reflected 0x8005, init 0xFFFF), little-endian.
    Crc16Modbus,
    /// CRC-16/CCITT-FALSE (0x1021, init 0xFFFF), big-endian.
    Crc16Ccitt,
    /// CRC-16/XMODEM (0x1021, init 0), big-endian.
    Crc16Xmodem,
    /// CRC-32 (the zlib / Ethernet one), little-endian.
    Crc32,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Endian {
    Le,
    Be,
}

impl Algorithm {
    /// Its size in bytes.
    pub fn size(self) -> usize {
        match self {
            Self::Sum8 | Self::Twos8 | Self::Xor8 | Self::Crc8 | Self::Crc8Maxim => 1,
            Self::Crc16Modbus | Self::Crc16Ccitt | Self::Crc16Xmodem => 2,
            Self::Crc32 => 4,
        }
    }

    /// The order it's usually sent in.
    pub fn default_endian(self) -> Endian {
        match self {
            Self::Crc16Ccitt | Self::Crc16Xmodem => Endian::Be,
            _ => Endian::Le,
        }
    }

    pub fn compute(self, data: &[u8]) -> u32 {
        match self {
            Self::Sum8 => u32::from(sum8(data)),
            Self::Twos8 => u32::from(sum8(data).wrapping_neg()),
            Self::Xor8 => u32::from(data.iter().fold(0u8, |a, b| a ^ b)),
            Self::Crc8 => u32::from(crc8(data, 0x07)),
            Self::Crc8Maxim => u32::from(crc8_reflected(data, 0x8C)),
            Self::Crc16Modbus => u32::from(crc16_reflected(data, 0xA001, 0xFFFF)),
            Self::Crc16Ccitt => u32::from(crc16(data, 0x1021, 0xFFFF)),
            Self::Crc16Xmodem => u32::from(crc16(data, 0x1021, 0)),
            Self::Crc32 => crc32(data),
        }
    }

    /// Whether `message` ends with the checksum of `message[from..end - size]`.
    pub fn verify(self, message: &[u8], from: usize, endian: Endian) -> bool {
        let size = self.size();
        if message.len() < from + size {
            return false;
        }
        let end = message.len() - size;
        let stored = &message[end..];
        let stored = match endian {
            Endian::Le => stored
                .iter()
                .rev()
                .fold(0u32, |a, b| (a << 8) | u32::from(*b)),
            Endian::Be => stored.iter().fold(0u32, |a, b| (a << 8) | u32::from(*b)),
        };
        stored == self.compute(&message[from..end])
    }
}

fn sum8(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |a, b| a.wrapping_add(*b))
}

fn crc8(data: &[u8], poly: u8) -> u8 {
    let mut crc = 0u8;
    for b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ poly
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn crc8_reflected(data: &[u8], poly: u8) -> u8 {
    let mut crc = 0u8;
    for b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ poly
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn crc16(data: &[u8], poly: u16, init: u16) -> u16 {
    let mut crc = init;
    for b in data {
        crc ^= u16::from(*b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ poly
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn crc16_reflected(data: &[u8], poly: u16, init: u16) -> u16 {
    let mut crc = init;
    for b in data {
        crc ^= u16::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ poly
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for b in data {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The catalogue's check values: each algorithm over "123456789".
    #[test]
    fn check_values() {
        let data = b"123456789";
        for (algorithm, check) in [
            (Algorithm::Sum8, 0xDD),
            (Algorithm::Twos8, 0x23),
            (Algorithm::Xor8, 0x31),
            (Algorithm::Crc8, 0xF4),
            (Algorithm::Crc8Maxim, 0xA1),
            (Algorithm::Crc16Modbus, 0x4B37),
            (Algorithm::Crc16Ccitt, 0x29B1),
            (Algorithm::Crc16Xmodem, 0x31C3),
            (Algorithm::Crc32, 0xCBF4_3926),
        ] {
            assert_eq!(algorithm.compute(data), check, "{algorithm:?}");
        }
    }

    #[test]
    fn verifies_in_either_order() {
        // A Modbus request: read 1 holding register at 0 from unit 1.
        let modbus = [0x01, 0x03, 0x00, 0x00, 0x00, 0x01, 0x84, 0x0A];
        assert!(Algorithm::Crc16Modbus.verify(&modbus, 0, Endian::Le));
        assert!(!Algorithm::Crc16Modbus.verify(&modbus, 0, Endian::Be));
        // The thermometer on the stand (sum over everything before it).
        let gy = [0x5A, 0x5A, 0x45, 0x04, 0x09, 0x74, 0x0A, 0x6B, 0xEF];
        assert!(Algorithm::Sum8.verify(&gy, 0, Endian::Le));
        assert!(!Algorithm::Sum8.verify(&gy, 2, Endian::Le));
        assert!(!Algorithm::Sum8.verify(&gy[..1], 0, Endian::Le));
    }
}
