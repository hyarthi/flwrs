//! The operations on bytes: hashes, HMAC, authenticated encryption,
//! compression and the text encodings of bytes. No payloads here.

use aws_lc_rs::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::{digest, hmac};
use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::Deserialize;
use std::io::{Read, Write};

/// Standard base64: written with padding, read with or without.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
/// URL-safe base64: written without padding, read with or without.
const BASE64_URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// How bytes are written into a field, or read from one.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    /// As they are (a BYTES field).
    Bytes,
    /// Lowercase hex text (read in either case).
    Hex,
    /// Standard base64 text.
    Base64,
    /// URL-safe base64 text, without padding.
    Base64url,
    /// A number: CRC-32 (U32) and xxHash (U64) only.
    Number,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Bytes => "bytes",
            Encoding::Hex => "hex",
            Encoding::Base64 => "base64",
            Encoding::Base64url => "base64url",
            Encoding::Number => "number",
        }
    }

    /// Text (a STRING field), not bytes or a number.
    pub fn is_text(self) -> bool {
        matches!(self, Encoding::Hex | Encoding::Base64 | Encoding::Base64url)
    }

    /// Bytes as text; `None` for `bytes` and `number`.
    pub fn encode(self, bytes: &[u8]) -> Option<String> {
        match self {
            Encoding::Hex => Some(hex::encode(bytes)),
            Encoding::Base64 => Some(BASE64.encode(bytes)),
            Encoding::Base64url => Some(BASE64_URL.encode(bytes)),
            Encoding::Bytes | Encoding::Number => None,
        }
    }

    /// Text back into bytes (spaces around it ignored).
    pub fn decode(self, text: &[u8]) -> Result<Vec<u8>, String> {
        if matches!(self, Encoding::Bytes | Encoding::Number) {
            return Ok(text.to_vec());
        }
        let text = text.trim_ascii();
        match self {
            Encoding::Bytes | Encoding::Number => unreachable!(),
            Encoding::Hex => hex::decode(text).map_err(|e| format!("not hex: {e}")),
            Encoding::Base64 => BASE64.decode(text).map_err(|e| format!("not base64: {e}")),
            Encoding::Base64url => BASE64_URL
                .decode(text)
                .map_err(|e| format!("not URL-safe base64: {e}")),
        }
    }
}

/// A hash or checksum.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HashAlgorithm {
    #[default]
    Sha256,
    Sha384,
    Sha512,
    Sha512_256,
    /// CRC-32 (IEEE, as zlib and gzip): a checksum, not a secure hash.
    Crc32,
    /// xxHash64 (seed 0): fast, not a secure hash.
    Xxh64,
    /// XXH3 64-bit (seed 0): fast, not a secure hash.
    Xxh3_64,
}

impl HashAlgorithm {
    /// A checksum that may be written as a number: `Some(bits)`.
    pub fn number_bits(self) -> Option<u32> {
        match self {
            HashAlgorithm::Crc32 => Some(32),
            HashAlgorithm::Xxh64 | HashAlgorithm::Xxh3_64 => Some(64),
            _ => None,
        }
    }
}

/// A digest: its bytes (big-endian for the checksums), and as a number for
/// the checksums.
pub fn hash(algorithm: HashAlgorithm, data: &[u8]) -> (Vec<u8>, Option<u64>) {
    let sha = |a| digest::digest(a, data).as_ref().to_vec();
    match algorithm {
        HashAlgorithm::Sha256 => (sha(&digest::SHA256), None),
        HashAlgorithm::Sha384 => (sha(&digest::SHA384), None),
        HashAlgorithm::Sha512 => (sha(&digest::SHA512), None),
        HashAlgorithm::Sha512_256 => (sha(&digest::SHA512_256), None),
        HashAlgorithm::Crc32 => {
            let n = crc32fast::hash(data);
            (n.to_be_bytes().to_vec(), Some(n.into()))
        }
        HashAlgorithm::Xxh64 => {
            let n = twox_hash::XxHash64::oneshot(0, data);
            (n.to_be_bytes().to_vec(), Some(n))
        }
        HashAlgorithm::Xxh3_64 => {
            let n = twox_hash::XxHash3_64::oneshot(data);
            (n.to_be_bytes().to_vec(), Some(n))
        }
    }
}

/// HMAC's hash.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HmacAlgorithm {
    #[default]
    Sha256,
    Sha384,
    Sha512,
}

impl HmacAlgorithm {
    fn algorithm(self) -> hmac::Algorithm {
        match self {
            HmacAlgorithm::Sha256 => hmac::HMAC_SHA256,
            HmacAlgorithm::Sha384 => hmac::HMAC_SHA384,
            HmacAlgorithm::Sha512 => hmac::HMAC_SHA512,
        }
    }
}

pub fn hmac_sign(algorithm: HmacAlgorithm, key: &[u8], message: &[u8]) -> Vec<u8> {
    let key = hmac::Key::new(algorithm.algorithm(), key);
    hmac::sign(&key, message).as_ref().to_vec()
}

/// Whether `tag` is the message's HMAC under `key` (compared in constant
/// time).
pub fn hmac_verify(algorithm: HmacAlgorithm, key: &[u8], message: &[u8], tag: &[u8]) -> bool {
    let key = hmac::Key::new(algorithm.algorithm(), key);
    hmac::verify(&key, message, tag).is_ok()
}

/// An authenticated cipher; keys are 32 bytes.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AeadAlgorithm {
    #[default]
    Aes256Gcm,
    Chacha20Poly1305,
}

pub const AEAD_KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = aead::NONCE_LEN;
const TAG_BYTES: usize = 16;

impl AeadAlgorithm {
    fn algorithm(self) -> &'static aead::Algorithm {
        match self {
            AeadAlgorithm::Aes256Gcm => &aead::AES_256_GCM,
            AeadAlgorithm::Chacha20Poly1305 => &aead::CHACHA20_POLY1305,
        }
    }

    fn key(self, key: &[u8]) -> Result<LessSafeKey, String> {
        UnboundKey::new(self.algorithm(), key)
            .map(LessSafeKey::new)
            .map_err(|_| format!("a key must be {AEAD_KEY_BYTES} bytes, not {}", key.len()))
    }
}

/// `nonce (12 bytes) ‖ ciphertext ‖ tag (16 bytes)`, with a random nonce.
pub fn encrypt(
    algorithm: AeadAlgorithm,
    key: &[u8],
    plain: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, String> {
    let key = algorithm.key(key)?;
    let mut nonce = [0u8; NONCE_BYTES];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "the system's random generator failed".to_string())?;
    let mut sealed = plain.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad),
        &mut sealed,
    )
    .map_err(|_| "encryption failed".to_string())?;
    let mut out = Vec::with_capacity(NONCE_BYTES + sealed.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// The plaintext of [`encrypt`]'s output, or `None` when the key, the data
/// or the associated data don't match.
pub fn decrypt(
    algorithm: AeadAlgorithm,
    key: &[u8],
    sealed: &[u8],
    aad: &[u8],
) -> Result<Option<Vec<u8>>, String> {
    let key = algorithm.key(key)?;
    if sealed.len() < NONCE_BYTES + TAG_BYTES {
        return Err(format!(
            "{} bytes is too short for encrypted data (a nonce and a tag are {} bytes)",
            sealed.len(),
            NONCE_BYTES + TAG_BYTES
        ));
    }
    let (nonce, rest) = sealed.split_at(NONCE_BYTES);
    let nonce = Nonce::try_assume_unique_for_key(nonce).expect("12 bytes");
    let mut buffer = rest.to_vec();
    match key.open_in_place(nonce, Aad::from(aad), &mut buffer) {
        Ok(plain) => {
            let n = plain.len();
            buffer.truncate(n);
            Ok(Some(buffer))
        }
        Err(_) => Ok(None),
    }
}

/// A compression format.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Compression {
    #[default]
    Gzip,
    /// Raw DEFLATE (RFC 1951), no header.
    Deflate,
    /// DEFLATE in a zlib wrapper (RFC 1950).
    Zlib,
    Zstd,
    Brotli,
    /// The LZ4 frame format (as the `lz4` tool writes it).
    Lz4,
    /// Snappy's raw block format (as Kafka and Prometheus use it).
    Snappy,
}

impl Compression {
    /// The levels it takes, and its default.
    pub fn levels(self) -> Option<(i32, i32, i32)> {
        match self {
            Compression::Gzip | Compression::Deflate | Compression::Zlib => Some((0, 9, 6)),
            Compression::Zstd => Some((1, 22, 3)),
            Compression::Brotli => Some((0, 11, 5)),
            Compression::Lz4 | Compression::Snappy => None,
        }
    }
}

pub fn compress(
    algorithm: Compression,
    level: Option<i32>,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let level = level.or(algorithm.levels().map(|(_, _, d)| d)).unwrap_or(0);
    let io = |e: std::io::Error| format!("compression failed: {e}");
    let flate = flate2::Compression::new(level as u32);
    match algorithm {
        Compression::Gzip => {
            let mut w = flate2::write::GzEncoder::new(Vec::new(), flate);
            w.write_all(data).map_err(io)?;
            w.finish().map_err(io)
        }
        Compression::Deflate => {
            let mut w = flate2::write::DeflateEncoder::new(Vec::new(), flate);
            w.write_all(data).map_err(io)?;
            w.finish().map_err(io)
        }
        Compression::Zlib => {
            let mut w = flate2::write::ZlibEncoder::new(Vec::new(), flate);
            w.write_all(data).map_err(io)?;
            w.finish().map_err(io)
        }
        Compression::Zstd => zstd::bulk::compress(data, level).map_err(io),
        Compression::Brotli => {
            let mut w = brotli::CompressorWriter::new(Vec::new(), 4096, level as u32, 22);
            w.write_all(data).map_err(io)?;
            w.flush().map_err(io)?;
            Ok(w.into_inner())
        }
        Compression::Lz4 => {
            let mut w = lz4_flex::frame::FrameEncoder::new(Vec::new());
            w.write_all(data).map_err(io)?;
            w.finish().map_err(|e| format!("compression failed: {e}"))
        }
        Compression::Snappy => snap::raw::Encoder::new()
            .compress_vec(data)
            .map_err(|e| format!("compression failed: {e}")),
    }
}

/// The data decompressed, refused once it grows past `max` bytes (so a
/// small bomb can't fill the memory).
pub fn decompress(algorithm: Compression, data: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let name = format!("{algorithm:?}").to_lowercase();
    let limited = |reader: &mut dyn Read| -> Result<Vec<u8>, String> {
        let mut out = vec![];
        reader
            .take(max as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|e| format!("not {name} data: {e}"))?;
        if out.len() > max {
            return Err(format!(
                "decompresses to more than {max} bytes (max_output_bytes)"
            ));
        }
        Ok(out)
    };
    match algorithm {
        Compression::Gzip => limited(&mut flate2::read::MultiGzDecoder::new(data)),
        Compression::Deflate => limited(&mut flate2::read::DeflateDecoder::new(data)),
        Compression::Zlib => limited(&mut flate2::read::ZlibDecoder::new(data)),
        Compression::Zstd => {
            let mut reader = zstd::stream::read::Decoder::new(data)
                .map_err(|e| format!("not zstd data: {e}"))?;
            limited(&mut reader)
        }
        Compression::Brotli => limited(&mut brotli::Decompressor::new(data, 4096)),
        Compression::Lz4 => limited(&mut lz4_flex::frame::FrameDecoder::new(data)),
        Compression::Snappy => {
            let n = snap::raw::decompress_len(data).map_err(|e| format!("not snappy data: {e}"))?;
            if n > max {
                return Err(format!(
                    "decompresses to more than {max} bytes (max_output_bytes)"
                ));
            }
            snap::raw::Decoder::new()
                .decompress_vec(data)
                .map_err(|e| format!("not snappy data: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_known_values() {
        let hex_of = |a| hex::encode(hash(a, b"abc").0);
        assert_eq!(
            hex_of(HashAlgorithm::Sha256),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_of(HashAlgorithm::Sha512_256),
            "53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23"
        );
        assert_eq!(hash(HashAlgorithm::Crc32, b"123456789").1, Some(0xcbf43926));
        assert_eq!(hash(HashAlgorithm::Xxh64, b"").1, Some(0xef46db3751d8e999));
        assert_eq!(
            hash(HashAlgorithm::Xxh3_64, b"").1,
            Some(0x2d06800538d394c2)
        );
        assert_eq!(hex_of(HashAlgorithm::Crc32), "352441c2");
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // RFC 4231, test case 2.
        let tag = hmac_sign(
            HmacAlgorithm::Sha256,
            b"Jefe",
            b"what do ya want for nothing?",
        );
        assert_eq!(
            hex::encode(&tag),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert!(hmac_verify(
            HmacAlgorithm::Sha256,
            b"Jefe",
            b"what do ya want for nothing?",
            &tag
        ));
        assert!(!hmac_verify(
            HmacAlgorithm::Sha256,
            b"Jeff",
            b"what do ya want for nothing?",
            &tag
        ));
    }

    #[test]
    fn aead_round_trips_and_refuses_changes() {
        for a in [AeadAlgorithm::Aes256Gcm, AeadAlgorithm::Chacha20Poly1305] {
            let key = [7u8; 32];
            let sealed = encrypt(a, &key, b"secret", b"id-1").unwrap();
            assert_eq!(sealed.len(), 12 + 6 + 16);
            // A fresh nonce each time.
            assert_ne!(sealed, encrypt(a, &key, b"secret", b"id-1").unwrap());
            assert_eq!(
                decrypt(a, &key, &sealed, b"id-1").unwrap().unwrap(),
                b"secret"
            );
            assert_eq!(decrypt(a, &key, &sealed, b"id-2").unwrap(), None);
            assert_eq!(decrypt(a, &[8u8; 32], &sealed, b"id-1").unwrap(), None);
            let mut flipped = sealed.clone();
            flipped[14] ^= 1;
            assert_eq!(decrypt(a, &key, &flipped, b"id-1").unwrap(), None);
            assert!(
                decrypt(a, &key, &sealed[..20], b"")
                    .unwrap_err()
                    .contains("too short")
            );
            assert!(
                encrypt(a, &[1; 16], b"", b"")
                    .unwrap_err()
                    .contains("32 bytes, not 16")
            );
        }
    }

    #[test]
    fn compression_round_trips_and_is_limited() {
        let data = "flwrs ".repeat(1000).into_bytes();
        for a in [
            Compression::Gzip,
            Compression::Deflate,
            Compression::Zlib,
            Compression::Zstd,
            Compression::Brotli,
            Compression::Lz4,
            Compression::Snappy,
        ] {
            let packed = compress(a, None, &data).unwrap();
            assert!(packed.len() < data.len() / 10, "{a:?}: {}", packed.len());
            assert_eq!(decompress(a, &packed, 1 << 20).unwrap(), data, "{a:?}");
            let e = decompress(a, &packed, 100).unwrap_err();
            assert!(e.contains("more than 100 bytes"), "{a:?}: {e}");
            assert!(
                decompress(a, b"not compressed at all", 1 << 20).is_err(),
                "{a:?}"
            );
        }
        // gzip from the gzip tool's framing: several members read as one.
        let mut two = compress(Compression::Gzip, None, b"ab").unwrap();
        two.extend(compress(Compression::Gzip, Some(9), b"cd").unwrap());
        assert_eq!(decompress(Compression::Gzip, &two, 100).unwrap(), b"abcd");
    }

    #[test]
    fn encodings_round_trip() {
        let bytes = [0xfbu8, 0xff, 0x00, 0x10];
        for e in [Encoding::Hex, Encoding::Base64, Encoding::Base64url] {
            let text = e.encode(&bytes).unwrap();
            assert_eq!(e.decode(text.as_bytes()).unwrap(), bytes);
        }
        assert_eq!(Encoding::Base64.encode(&bytes).unwrap(), "+/8AEA==");
        assert_eq!(Encoding::Base64url.encode(&bytes).unwrap(), "-_8AEA");
        assert_eq!(Encoding::Base64url.decode(b"-_8AEA==").unwrap(), bytes);
        assert_eq!(Encoding::Hex.decode(b" FBFF0010\n").unwrap(), bytes);
        assert!(Encoding::Hex.decode(b"xyz").is_err());
        // Bytes stay as they are, spaces too.
        assert_eq!(Encoding::Bytes.decode(b" \n\x00 ").unwrap(), b" \n\x00 ");
    }
}
