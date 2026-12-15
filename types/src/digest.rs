//! Hashes, checksums and the text encodings of bytes (hex, base64), shared by
//! edge mappings (copy rules, templates) and the Lua sandbox's `hash`,
//! `base64` and `hex` libraries.

use aws_lc_rs::digest;
use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::{Deserialize, Serialize};

/// A hash or checksum.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    Sha256,
    Sha384,
    Sha512,
    /// CRC-32 (IEEE, as zlib and gzip): a checksum, not a secure hash.
    Crc32,
    /// xxHash64, seed 0: fast, not a secure hash.
    Xxh64,
    /// XXH3 64-bit, seed 0: fast, not a secure hash.
    Xxh3_64,
}

impl Algorithm {
    pub const ALL: [Algorithm; 6] = [
        Algorithm::Sha256,
        Algorithm::Sha384,
        Algorithm::Sha512,
        Algorithm::Crc32,
        Algorithm::Xxh64,
        Algorithm::Xxh3_64,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Algorithm::Sha256 => "sha256",
            Algorithm::Sha384 => "sha384",
            Algorithm::Sha512 => "sha512",
            Algorithm::Crc32 => "crc32",
            Algorithm::Xxh64 => "xxh64",
            Algorithm::Xxh3_64 => "xxh3_64",
        }
    }

    /// The checksums, which also come as numbers: their width in bits.
    pub fn number_bits(self) -> Option<u32> {
        match self {
            Algorithm::Crc32 => Some(32),
            Algorithm::Xxh64 | Algorithm::Xxh3_64 => Some(64),
            _ => None,
        }
    }

    /// The digest's bytes (the checksums big-endian, as their hex is
    /// usually written).
    pub fn digest(self, data: &[u8]) -> Vec<u8> {
        let sha = |a| digest::digest(a, data).as_ref().to_vec();
        match self {
            Algorithm::Sha256 => sha(&digest::SHA256),
            Algorithm::Sha384 => sha(&digest::SHA384),
            Algorithm::Sha512 => sha(&digest::SHA512),
            Algorithm::Crc32 => crc32fast::hash(data).to_be_bytes().to_vec(),
            Algorithm::Xxh64 => twox_hash::XxHash64::oneshot(0, data).to_be_bytes().to_vec(),
            Algorithm::Xxh3_64 => twox_hash::XxHash3_64::oneshot(data).to_be_bytes().to_vec(),
        }
    }

    /// A checksum as a number; `None` for the secure hashes.
    pub fn number(self, data: &[u8]) -> Option<u64> {
        match self {
            Algorithm::Crc32 => Some(crc32fast::hash(data).into()),
            Algorithm::Xxh64 => Some(twox_hash::XxHash64::oneshot(0, data)),
            Algorithm::Xxh3_64 => Some(twox_hash::XxHash3_64::oneshot(data)),
            _ => None,
        }
    }
}

impl std::str::FromStr for Algorithm {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Algorithm::ALL
            .into_iter()
            .find(|a| a.name() == s)
            .ok_or_else(|| {
                let names: Vec<_> = Algorithm::ALL.iter().map(|a| a.name()).collect();
                format!("unknown hash {s:?} (one of {})", names.join(", "))
            })
    }
}

/// A text encoding of bytes.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextEncoding {
    /// Lowercase hex (read in either case).
    Hex,
    /// Standard base64, written with padding.
    Base64,
    /// URL-safe base64, written without padding.
    Base64url,
}

/// Both base64 alphabets read with or without padding.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
const BASE64_URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

impl TextEncoding {
    pub fn name(self) -> &'static str {
        match self {
            TextEncoding::Hex => "hex",
            TextEncoding::Base64 => "base64",
            TextEncoding::Base64url => "base64url",
        }
    }

    pub fn encode(self, bytes: &[u8]) -> String {
        match self {
            TextEncoding::Hex => {
                const DIGITS: &[u8; 16] = b"0123456789abcdef";
                let mut out = String::with_capacity(bytes.len() * 2);
                for b in bytes {
                    out.push(DIGITS[(b >> 4) as usize] as char);
                    out.push(DIGITS[(b & 15) as usize] as char);
                }
                out
            }
            TextEncoding::Base64 => BASE64.encode(bytes),
            TextEncoding::Base64url => BASE64_URL.encode(bytes),
        }
    }

    /// Text back into bytes (spaces around it ignored).
    pub fn decode(self, text: &[u8]) -> Result<Vec<u8>, String> {
        let text = text.trim_ascii();
        match self {
            TextEncoding::Hex => {
                if !text.len().is_multiple_of(2) {
                    return Err("not hex: an odd number of digits".into());
                }
                let digit = |c: u8| match c {
                    b'0'..=b'9' => Ok(c - b'0'),
                    b'a'..=b'f' => Ok(c - b'a' + 10),
                    b'A'..=b'F' => Ok(c - b'A' + 10),
                    _ => Err(format!("not hex: {:?} isn't a hex digit", c as char)),
                };
                text.chunks(2)
                    .map(|pair| Ok(digit(pair[0])? << 4 | digit(pair[1])?))
                    .collect()
            }
            TextEncoding::Base64 => BASE64.decode(text).map_err(|e| format!("not base64: {e}")),
            TextEncoding::Base64url => BASE64_URL
                .decode(text)
                .map_err(|e| format!("not URL-safe base64: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests() {
        let hex = |a: Algorithm, d: &[u8]| TextEncoding::Hex.encode(&a.digest(d));
        assert_eq!(
            hex(Algorithm::Sha256, b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(&hex(Algorithm::Sha384, b"abc")[..16], "cb00753f45a35e8b");
        assert_eq!(&hex(Algorithm::Sha512, b"abc")[..16], "ddaf35a193617aba");
        assert_eq!(hex(Algorithm::Crc32, b"123456789"), "cbf43926");
        assert_eq!(Algorithm::Crc32.number(b"123456789"), Some(0xcbf43926));
        assert_eq!(Algorithm::Xxh64.number(b""), Some(0xef46db3751d8e999));
        assert_eq!(hex(Algorithm::Xxh3_64, b""), "2d06800538d394c2");
        assert_eq!(Algorithm::Sha256.number(b""), None);
        assert_eq!("xxh3_64".parse(), Ok(Algorithm::Xxh3_64));
        assert!(
            "md5"
                .parse::<Algorithm>()
                .unwrap_err()
                .contains("one of sha256")
        );
    }

    #[test]
    fn encodings_round_trip() {
        let bytes = [0xfbu8, 0xff, 0x00, 0x10];
        assert_eq!(TextEncoding::Hex.encode(&bytes), "fbff0010");
        assert_eq!(TextEncoding::Base64.encode(&bytes), "+/8AEA==");
        assert_eq!(TextEncoding::Base64url.encode(&bytes), "-_8AEA");
        for e in [
            TextEncoding::Hex,
            TextEncoding::Base64,
            TextEncoding::Base64url,
        ] {
            assert_eq!(e.decode(e.encode(&bytes).as_bytes()).unwrap(), bytes);
        }
        assert_eq!(TextEncoding::Hex.decode(b" FBff0010\n").unwrap(), bytes);
        assert_eq!(TextEncoding::Base64.decode(b"+/8AEA").unwrap(), bytes);
        assert!(
            TextEncoding::Hex
                .decode(b"abc")
                .unwrap_err()
                .contains("odd")
        );
        assert!(TextEncoding::Hex.decode(b"zz").unwrap_err().contains("'z'"));
        assert!(TextEncoding::Base64.decode(b"-_8AEA").is_err());
    }
}
