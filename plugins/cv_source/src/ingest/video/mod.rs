//! Compressed video: decoders for H.264 and H.265 access units (Annex B, with
//! the parameter sets in front of each key frame), tried in a preference
//! chain, hardware first: a V4L2 memory-to-memory decoder (Linux), Cisco's
//! OpenH264 (H.264, loaded at run time), then the GStreamer helper.

pub mod gst;
#[cfg(feature = "openh264")]
mod openh264;
#[cfg(all(target_os = "linux", feature = "v4l2-m2m"))]
pub mod v4l2m2m;
pub mod wire;

use super::IngestError;
use crate::frame::Frame;
use serde::Deserialize;
use std::fmt;
use std::path::PathBuf;

/// A compressed video format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
        })
    }
}

/// Which decoder a node uses.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DecoderChoice {
    /// The first that works: V4L2, OpenH264, GStreamer.
    #[default]
    Auto,
    /// A V4L2 memory-to-memory decoder (Linux hardware: Raspberry Pi 3 / 4
    /// H.264, Rockchip, …).
    V4l2,
    /// Cisco's OpenH264 library, loaded at run time (H.264 only).
    Openh264,
    /// The GStreamer helper (the host's GStreamer and its decoders).
    Gstreamer,
}

impl fmt::Display for DecoderChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::V4l2 => "v4l2",
            Self::Openh264 => "openh264",
            Self::Gstreamer => "gstreamer",
        })
    }
}

/// Turns access units into frames.
pub trait Decoder {
    /// Feeds one access unit; returns the frames it completes (a decoder
    /// may hold frames back, so none is no error).
    fn decode(&mut self, unit: &[u8]) -> Result<Vec<Frame>, String>;

    /// For logs: which decoder, on what.
    fn describe(&self) -> String;
}

/// Where the decoders' outside parts are.
#[derive(Clone, Debug, Default)]
pub struct DecoderEnv {
    /// Cisco's OpenH264 library, or a folder holding it.
    pub openh264: Option<PathBuf>,
    /// The GStreamer helper executable.
    pub helper: Option<PathBuf>,
}

/// The decoders `choice` tries, in order.
fn chain(choice: DecoderChoice) -> Vec<DecoderChoice> {
    match choice {
        DecoderChoice::Auto => vec![
            DecoderChoice::V4l2,
            DecoderChoice::Openh264,
            DecoderChoice::Gstreamer,
        ],
        one => vec![one],
    }
}

/// The first decoder of the chain that opens for `codec`, or why none did.
pub fn open(
    codec: Codec,
    choice: DecoderChoice,
    env: &DecoderEnv,
) -> Result<Box<dyn Decoder>, IngestError> {
    let mut why = vec![];
    for one in chain(choice) {
        match open_one(codec, one, env) {
            Ok(decoder) => return Ok(decoder),
            Err(e) => why.push(format!("{one}: {e}")),
        }
    }
    Err(IngestError::fatal(format!(
        "no {codec} decoder ({})",
        why.join("; ")
    )))
}

/// Whether some decoder of the chain opens, for H.264 or H.265 (what a
/// camera sends is known only once connected): the configurator's check.
/// The error says why each failed.
pub fn probe(choice: DecoderChoice, env: &DecoderEnv) -> Result<(), String> {
    let mut why = vec![];
    for one in chain(choice) {
        for codec in [Codec::H264, Codec::H265] {
            match open_one(codec, one, env) {
                Ok(_) => return Ok(()),
                Err(e) => why.push(format!("{one} ({codec}): {e}")),
            }
        }
    }
    Err(format!("no video decoder works here: {}", why.join("; ")))
}

fn open_one(
    codec: Codec,
    choice: DecoderChoice,
    env: &DecoderEnv,
) -> Result<Box<dyn Decoder>, String> {
    match choice {
        DecoderChoice::Auto => Err("not a decoder".into()),
        DecoderChoice::V4l2 => {
            #[cfg(all(target_os = "linux", feature = "v4l2-m2m"))]
            {
                v4l2m2m::open(codec)
            }
            #[cfg(not(all(target_os = "linux", feature = "v4l2-m2m")))]
            {
                let _ = codec;
                Err("not in this build (Linux only)".into())
            }
        }
        DecoderChoice::Openh264 => {
            if codec != Codec::H264 {
                return Err(format!("decodes H.264 only, not {codec}"));
            }
            #[cfg(feature = "openh264")]
            {
                openh264::open(env.openh264.as_deref())
            }
            #[cfg(not(feature = "openh264"))]
            {
                let _ = env;
                Err("not in this build".into())
            }
        }
        DecoderChoice::Gstreamer => gst::Decoding::open(codec, env.helper.as_deref()),
    }
}

/// I420 planes (each with its row stride, in bytes) to a frame, as decoders
/// give them: video range, the matrix conventional for the height.
#[cfg(feature = "openh264")]
pub(crate) fn convert_i420(
    y: (&[u8], usize),
    u: (&[u8], usize),
    v: (&[u8], usize),
    w: u32,
    h: u32,
) -> Result<Frame, String> {
    let stride = |s: usize| u32::try_from(s).map_err(|_| format!("a row stride of {s}"));
    super::convert::i420(
        (y.0, stride(y.1)?),
        (u.0, stride(u.1)?),
        (v.0, stride(v.1)?),
        w,
        h,
        super::convert::Colour::video(h),
    )
}

/// What a decoder says per bad unit before a reopen: frames that won't decode
/// in a row.
pub const MAX_BAD_UNITS: u32 = 30;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_tries_hardware_first_and_says_why_each_failed() {
        assert_eq!(
            chain(DecoderChoice::Auto),
            [
                DecoderChoice::V4l2,
                DecoderChoice::Openh264,
                DecoderChoice::Gstreamer
            ]
        );
        assert_eq!(chain(DecoderChoice::Openh264), [DecoderChoice::Openh264]);
        // No helper and H.265: every link of the chain fails, each named.
        let env = DecoderEnv {
            openh264: None,
            helper: Some("/nonexistent/flwrs-cv-gst".into()),
        };
        let e = open(Codec::H265, DecoderChoice::Auto, &env)
            .err()
            .unwrap()
            .message;
        assert!(e.starts_with("no H.265 decoder ("), "{e}");
        assert!(e.contains("openh264: decodes H.264 only"), "{e}");
        assert!(e.contains("gstreamer:"), "{e}");
    }
}
