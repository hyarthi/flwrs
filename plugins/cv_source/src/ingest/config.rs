//! The `input` setting: where frames come from.

use super::video::DecoderChoice;
use serde::Deserialize;

/// Where a node's frames come from.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputConfig {
    /// A camera the OS knows: built-in, USB, CSI, virtual.
    Camera(CameraConfig),
    /// A folder of JPEG / PNG images, in name order.
    Images(FileInput),
    /// A file of concatenated JPEG frames.
    Mjpeg(FileInput),
    /// An IP camera over RTSP (H.264 or H.265).
    Rtsp(RtspInput),
    /// A GStreamer pipeline, through the GStreamer helper.
    Gstreamer(GstreamerInput),
}

/// An IP camera over RTSP. Its password is the node's secret
/// `input_password`, never part of these settings.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RtspInput {
    /// `rtsp://host[:port]/path`, without a password.
    pub url: String,
    pub username: Option<String>,
    #[serde(default)]
    pub transport: RtspTransport,
    /// Which of the camera's streams (as it lists them); left out: the first
    /// H.264 or H.265 video.
    pub stream: Option<usize>,
    #[serde(default)]
    pub decoder: DecoderChoice,
    /// Cisco's OpenH264 library, or a folder holding it.
    pub openh264_library: Option<String>,
    #[serde(default)]
    pub rotate: Rotate,
    #[serde(default)]
    pub flip: Flip,
}

/// How RTP packets travel.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RtspTransport {
    /// Inside the RTSP connection: works through NAT and firewalls.
    #[default]
    Tcp,
    /// UDP: less latency on a LAN; lost packets cost frames.
    Udp,
}

/// A GStreamer pipeline that ends in video; the helper adds the conversion to
/// RGB and the sink.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GstreamerInput {
    /// A `gst-launch-1.0` description, e.g. `rtspsrc location=… ! decodebin`.
    pub pipeline: String,
    #[serde(default)]
    pub rotate: Rotate,
    #[serde(default)]
    pub flip: Flip,
}

/// A camera and how to read it. What's left out is the camera's choice.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CameraConfig {
    /// An index, a device id or path, or part of the camera's name.
    pub device: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    #[serde(default)]
    pub format: CameraFormat,
    #[serde(default)]
    pub backend: CameraBackend,
    #[serde(default)]
    pub rotate: Rotate,
    #[serde(default)]
    pub flip: Flip,
}

/// The pixel format asked of the camera.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CameraFormat {
    #[default]
    Auto,
    Mjpeg,
    Yuyv,
    Uyvy,
    Nv12,
}

/// Which capture code reads the camera.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CameraBackend {
    /// The OS's own API; on macOS, `nokhwa` if that fails.
    #[default]
    Auto,
    /// The OS's own API, with no fallback.
    Native,
    /// `nokhwa` (macOS builds with the `camera-nokhwa` feature).
    Nokhwa,
    /// libcamera through the GStreamer helper (`libcamerasrc`): Raspberry Pi
    /// CSI cameras. `device` is libcamera's camera name.
    Libcamera,
}

/// A file input.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FileInput {
    /// A node file's name, or a path.
    pub path: String,
    /// Frames per second. Left out: every frame, as fast as they're taken
    /// (none dropped: the deterministic mode tests use).
    pub fps: Option<f32>,
    /// Start over at the end.
    #[serde(default, rename = "loop")]
    pub looped: bool,
    #[serde(default)]
    pub rotate: Rotate,
    #[serde(default)]
    pub flip: Flip,
}

/// A turn of every frame, clockwise, before anything else sees it: for a
/// camera mounted sideways or upside down.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(try_from = "i64")]
pub enum Rotate {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotate {
    pub fn degrees(self) -> u32 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }
}

impl TryFrom<i64> for Rotate {
    type Error = String;

    fn try_from(degrees: i64) -> Result<Self, String> {
        match degrees {
            0 => Ok(Self::Deg0),
            90 => Ok(Self::Deg90),
            180 => Ok(Self::Deg180),
            270 => Ok(Self::Deg270),
            _ => Err(format!(
                "rotate: {degrees}: must be 0, 90, 180 or 270 (degrees clockwise)"
            )),
        }
    }
}

/// A mirror of every frame, after the turn.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Flip {
    #[default]
    None,
    /// Left and right swapped.
    Horizontal,
    /// Top and bottom swapped.
    Vertical,
}

/// How frames are turned and mirrored as they're read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Orientation {
    pub rotate: Rotate,
    pub flip: Flip,
}

impl Orientation {
    /// Frames are passed on as read.
    pub fn is_identity(&self) -> bool {
        self.rotate == Rotate::Deg0 && self.flip == Flip::None
    }
}

impl std::fmt::Display for Orientation {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let flip = match self.flip {
            Flip::None => "",
            Flip::Horizontal => "mirrored left-right",
            Flip::Vertical => "mirrored top-bottom",
        };
        match (self.rotate, flip) {
            (Rotate::Deg0, "") => write!(f, "as read"),
            (Rotate::Deg0, flip) => write!(f, "{flip}"),
            (r, "") => write!(f, "turned {}°", r.degrees()),
            (r, flip) => write!(f, "turned {}°, then {flip}", r.degrees()),
        }
    }
}

impl InputConfig {
    /// How its frames are turned and mirrored.
    pub fn orientation(&self) -> Orientation {
        match self {
            Self::Camera(c) => Orientation {
                rotate: c.rotate,
                flip: c.flip,
            },
            Self::Images(f) | Self::Mjpeg(f) => Orientation {
                rotate: f.rotate,
                flip: f.flip,
            },
            Self::Rtsp(r) => Orientation {
                rotate: r.rotate,
                flip: r.flip,
            },
            Self::Gstreamer(g) => Orientation {
                rotate: g.rotate,
                flip: g.flip,
            },
        }
    }

    /// Replaces how its frames are turned and mirrored.
    pub fn set_orientation(&mut self, o: Orientation) {
        let (rotate, flip) = match self {
            Self::Camera(c) => (&mut c.rotate, &mut c.flip),
            Self::Images(f) | Self::Mjpeg(f) => (&mut f.rotate, &mut f.flip),
            Self::Rtsp(r) => (&mut r.rotate, &mut r.flip),
            Self::Gstreamer(g) => (&mut g.rotate, &mut g.flip),
        };
        (*rotate, *flip) = (o.rotate, o.flip);
    }

    /// A file read frame by frame, so a run repeats exactly.
    pub fn is_deterministic(&self) -> bool {
        matches!(self, Self::Images(f) | Self::Mjpeg(f) if f.fps.is_none())
    }

    /// Every problem with the settings.
    pub fn problems(&self) -> Vec<String> {
        let mut out = vec![];
        match self {
            Self::Camera(c) => {
                for (name, v, max) in [
                    ("width", c.width, crate::frame::MAX_FRAME_SIDE),
                    ("height", c.height, crate::frame::MAX_FRAME_SIDE),
                    ("fps", c.fps, 1000),
                ] {
                    if v.is_some_and(|v| v == 0 || v > max) {
                        out.push(format!("input.{name}: must be 1 to {max}"));
                    }
                }
                if c.width.is_some() != c.height.is_some() {
                    out.push("input: width and height go together".into());
                }
                if c.backend == CameraBackend::Libcamera && !cfg!(target_os = "linux") {
                    out.push("input.backend: libcamera is for Linux".into());
                }
                if c.backend == CameraBackend::Nokhwa
                    && !cfg!(all(target_os = "macos", feature = "camera-nokhwa"))
                {
                    out.push(
                        "input.backend: nokhwa isn't in this build (macOS, feature camera-nokhwa)"
                            .into(),
                    );
                }
            }
            Self::Images(f) | Self::Mjpeg(f) => {
                if f.path.is_empty() {
                    out.push("input.path: empty".into());
                }
                if f.fps.is_some_and(|v| !(0.1..=1000.0).contains(&v)) {
                    out.push("input.fps: must be 0.1 to 1000".into());
                }
            }
            Self::Rtsp(r) => {
                match url::Url::parse(&r.url) {
                    Err(e) => out.push(format!("input.url: {e}")),
                    Ok(u) if !matches!(u.scheme(), "rtsp" | "rtsps") => {
                        out.push("input.url: must start with rtsp:// or rtsps://".into());
                    }
                    Ok(u) if u.password().is_some() => out.push(
                        "input.url: holds a password; put it in the secret `input_password`".into(),
                    ),
                    Ok(_) => {}
                }
                if r.decoder == DecoderChoice::Openh264 && !cfg!(feature = "openh264") {
                    out.push("input.decoder: openh264 isn't in this build".into());
                }
                if r.decoder == DecoderChoice::V4l2
                    && !cfg!(all(target_os = "linux", feature = "v4l2-m2m"))
                {
                    out.push("input.decoder: v4l2 isn't in this build (Linux only)".into());
                }
                if !cfg!(feature = "rtsp") {
                    out.push("input: RTSP isn't in this build".into());
                }
            }
            Self::Gstreamer(g) => {
                if g.pipeline.trim().is_empty() {
                    out.push("input.pipeline: empty".into());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(v: serde_json::Value) -> Result<InputConfig, String> {
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    #[test]
    fn every_input_can_be_turned_and_mirrored() {
        let camera = parse(json!({"type": "camera", "rotate": 90, "flip": "horizontal"})).unwrap();
        assert_eq!(
            camera.orientation(),
            Orientation {
                rotate: Rotate::Deg90,
                flip: Flip::Horizontal
            }
        );
        assert_eq!(
            camera.orientation().to_string(),
            "turned 90°, then mirrored left-right"
        );
        for kind in ["images", "mjpeg"] {
            let file = parse(json!({"type": kind, "path": "x", "rotate": 270})).unwrap();
            assert_eq!(file.orientation().rotate, Rotate::Deg270);
            assert_eq!(file.orientation().flip, Flip::None);
        }
        let plain = parse(json!({"type": "camera"})).unwrap();
        assert!(plain.orientation().is_identity());
        assert_eq!(plain.orientation().to_string(), "as read");
    }

    #[test]
    fn rtsp_and_gstreamer_inputs_are_read_and_checked() {
        let rtsp = parse(
            json!({"type": "rtsp", "url": "rtsp://cam.local/s1", "username": "viewer",
            "decoder": "openh264", "transport": "udp", "rotate": 180}),
        )
        .unwrap();
        let InputConfig::Rtsp(r) = &rtsp else {
            panic!()
        };
        assert_eq!(
            (r.transport, r.decoder),
            (RtspTransport::Udp, DecoderChoice::Openh264)
        );
        assert_eq!(rtsp.orientation().rotate, Rotate::Deg180);
        let bad = parse(json!({"type": "rtsp", "url": "rtsp://u:pw@cam.local/s1"})).unwrap();
        assert!(
            bad.problems().iter().any(|p| p.contains("input_password")),
            "{:?}",
            bad.problems()
        );
        let bad = parse(json!({"type": "rtsp", "url": "http://cam.local/"})).unwrap();
        assert!(bad.problems().iter().any(|p| p.contains("rtsp://")));
        assert!(parse(json!({"type": "rtsp", "url": "rtsp://x", "password": "p"})).is_err());
        let gst =
            parse(json!({"type": "gstreamer", "pipeline": "videotestsrc", "flip": "vertical"}))
                .unwrap();
        assert_eq!(gst.orientation().flip, Flip::Vertical);
        let empty = parse(json!({"type": "gstreamer", "pipeline": " "})).unwrap();
        assert_eq!(empty.problems(), ["input.pipeline: empty"]);
        let cam = parse(json!({"type": "camera", "backend": "libcamera"})).unwrap();
        assert!(matches!(
            cam,
            InputConfig::Camera(CameraConfig {
                backend: CameraBackend::Libcamera,
                ..
            })
        ));
    }

    #[test]
    fn only_quarter_turns_are_taken() {
        for bad in [json!(45), json!(-90), json!(360), json!("90")] {
            assert!(
                parse(json!({"type": "camera", "rotate": bad})).is_err(),
                "{bad}"
            );
        }
        let e = parse(json!({"type": "camera", "rotate": 45})).unwrap_err();
        assert!(e.contains("0, 90, 180 or 270"), "{e}");
        assert!(parse(json!({"type": "camera", "flip": "both"})).is_err());
    }

    #[test]
    fn the_orientation_can_be_replaced() {
        let mut input = parse(json!({"type": "mjpeg", "path": "x", "rotate": 180})).unwrap();
        let o = Orientation {
            rotate: Rotate::Deg0,
            flip: Flip::Vertical,
        };
        input.set_orientation(o);
        assert_eq!(input.orientation(), o);
    }
}
