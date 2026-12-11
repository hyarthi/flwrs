//! The GStreamer helper (`flwrs-cv-gst`, built with the `gstreamer-helper`
//! feature): a separate executable that links the host's GStreamer, so the
//! plugin itself never does. It runs a pipeline and writes RGB frames to its
//! standard output; in decode mode it reads access units from its standard
//! input. A missing helper or GStreamer only fails the nodes that use it.
//!
//! The wire format is in `wire.rs`.

use super::wire;
use super::{Codec, Decoder};
use crate::frame::{Frame, MAX_FRAME_SIDE};
use crate::ingest::{Captured, FrameSource, IngestError};
use std::io::{BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

/// The helper's file name.
pub const HELPER: &str = if cfg!(windows) {
    "flwrs-cv-gst.exe"
} else {
    "flwrs-cv-gst"
};

/// The helper beside this executable, else on `PATH`.
pub fn default_helper() -> Option<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join(HELPER)));
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(HELPER));
    beside.into_iter().chain(on_path).find(|p| p.is_file())
}

/// The helper to run: `configured`, else the default; an error says how to
/// get it.
fn find_helper(configured: Option<&Path>) -> Result<PathBuf, String> {
    match configured.map(Path::to_path_buf).or_else(default_helper) {
        Some(path) if path.is_file() => Ok(path),
        _ => Err(format!(
            "the GStreamer helper isn't installed: {HELPER} wasn't found beside the plugin or on PATH. \
             The Linux packages (glibc) carry it beside the plugin; this package doesn't"
        )),
    }
}

/// What to install when the helper can't load GStreamer.
pub const INSTALL_GSTREAMER: &str = "install GStreamer 1.x (Debian, Ubuntu, Raspberry Pi OS: \
     `apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav`; \
     libcamera cameras also need gstreamer1.0-libcamera)";

/// Why the helper ended before answering: GStreamer's libraries missing (the
/// dynamic loader's message, or its exit status), else its own message.
fn helper_failure(status: Option<std::process::ExitStatus>, stderr: &str) -> String {
    let stderr = stderr.trim();
    let not_loaded = stderr.contains("error while loading shared libraries")
        || stderr.contains("Library not loaded")
        || status.and_then(|s| s.code()) == Some(127)
        // Windows: STATUS_DLL_NOT_FOUND.
        || status.and_then(|s| s.code()) == Some(0xC000_0135_u32 as i32);
    if not_loaded {
        let detail = stderr
            .lines()
            .next()
            .unwrap_or("its libraries weren't found");
        format!("GStreamer isn't installed on this machine ({detail}): {INSTALL_GSTREAMER}")
    } else if stderr.is_empty() {
        format!(
            "the GStreamer helper failed ({})",
            status.map_or("no exit status".into(), |s| s.to_string())
        )
    } else {
        format!("the GStreamer helper failed: {stderr}")
    }
}

/// Runs the helper's `probe` with `args` (within 10 s) and returns its
/// answer. An error: no helper, or GStreamer doesn't start.
fn probe(helper: Option<&Path>, args: &[&str]) -> Result<serde_json::Value, String> {
    let path = find_helper(helper)?;
    let mut child = Command::new(&path)
        .arg("probe")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting {}: {e}", path.display()))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the GStreamer helper didn't answer within 10 s".into());
            }
        }
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(text.trim()).map_err(|_| {
        helper_failure(
            Some(output.status),
            &String::from_utf8_lossy(&output.stderr),
        )
    })
}

/// Asks the helper which of `elements` the host's GStreamer lacks (within
/// 10 s). An error: no helper, or GStreamer doesn't start.
pub fn missing_elements(helper: Option<&Path>, elements: &[&str]) -> Result<Vec<String>, String> {
    let answer = probe(helper, &["--elements", &elements.join(",")])?;
    Ok(elements
        .iter()
        .filter(|e| answer["elements"][**e] != serde_json::Value::Bool(true))
        .map(|e| (*e).to_string())
        .collect())
}

/// Whether the host's GStreamer can decode `codec` as the helper does: its
/// parser, and a decoder. The error says what's missing.
fn check_decoding(helper: Option<&Path>, codec: Codec) -> Result<(), String> {
    let parser = parser(codec);
    let answer = probe(
        helper,
        &["--elements", parser, "--decoders", codec_name(codec)],
    )?;
    if answer["elements"][parser] != serde_json::Value::Bool(true) {
        return Err(format!(
            "GStreamer lacks {parser} (in gstreamer1.0-plugins-bad on Debian and Ubuntu)"
        ));
    }
    if answer["decoders"].as_array().is_none_or(|d| d.is_empty()) {
        return Err(format!(
            "GStreamer has no {codec} decoder here (gstreamer1.0-libav has software ones)"
        ));
    }
    Ok(())
}

fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::H265 => "h265",
    }
}

/// The parser the helper puts before `decodebin` (`src/bin/gst.rs`).
fn parser(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264parse",
        Codec::H265 => "h265parse",
    }
}

/// One record from the helper.
#[derive(Debug, PartialEq)]
pub enum Record {
    Frame(Frame),
    Fail(String),
    Done,
    /// A line for the log; the reader logs it and passes it on no further.
    Note(String),
}

/// The largest record body read: a frame at the largest size.
const MAX_BODY: usize = 8 + (MAX_FRAME_SIDE as usize) * (MAX_FRAME_SIDE as usize) * 3;

/// Reads one record; `Ok(None)` at the end of the stream.
pub fn read_record(input: &mut impl Read) -> Result<Option<Record>, String> {
    let Some((tag, mut body)) =
        wire::read_raw(input, MAX_BODY).map_err(|e| format!("the helper's output: {e}"))?
    else {
        return Ok(None);
    };
    match &tag {
        wire::FRAME => {
            if body.len() < 8 {
                return Err("the helper sent a short frame".into());
            }
            let w = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            let h = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            body.drain(..8);
            Frame::new(w, h, body).map(|f| Some(Record::Frame(f)))
        }
        wire::FAIL => Ok(Some(Record::Fail(
            String::from_utf8_lossy(&body).into_owned(),
        ))),
        wire::DONE => Ok(Some(Record::Done)),
        wire::NOTE => Ok(Some(Record::Note(
            String::from_utf8_lossy(&body).into_owned(),
        ))),
        tag => Err(format!("the helper sent an unknown record {tag:?}")),
    }
}

/// A running helper: its records read on a thread of their own, so neither
/// side's pipe can fill up while the other waits.
struct Helper {
    child: Child,
    records: mpsc::Receiver<Result<Record, String>>,
    what: String,
}

impl Helper {
    fn start(
        helper: Option<&Path>,
        args: &[String],
        what: String,
    ) -> Result<(Self, Option<ChildStdin>), String> {
        let path = find_helper(helper)?;
        let mut child = Command::new(&path)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("starting {}: {e}", path.display()))?;
        let stdout = child.stdout.take().ok_or("no helper output")?;
        let stdin = child.stdin.take();
        let (tx, records) = mpsc::sync_channel(2);
        let label = what.clone();
        std::thread::Builder::new()
            .name("cv-gst-read".into())
            .spawn(move || {
                let mut input = BufReader::with_capacity(1 << 20, stdout);
                loop {
                    let record = read_record(&mut input);
                    if let Ok(Some(Record::Note(note))) = &record {
                        log::info!("{label}: {note}");
                        continue;
                    }
                    let last = !matches!(record, Ok(Some(Record::Frame(_))));
                    let sent = match record {
                        Ok(Some(r)) => tx.send(Ok(r)),
                        Ok(None) => tx.send(Err("the helper stopped".into())),
                        Err(e) => tx.send(Err(e)),
                    };
                    if last || sent.is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("starting a reader: {e}"))?;
        Ok((
            Self {
                child,
                records,
                what,
            },
            stdin,
        ))
    }

    /// The next record within `wait`, `Ok(None)` if none came.
    fn next(&self, wait: Duration) -> Result<Option<Record>, String> {
        match self.records.recv_timeout(wait) {
            Ok(r) => r.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the helper stopped".into()),
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A source: frames from a GStreamer pipeline description that ends in
/// video (`videotestsrc`, `libcamerasrc …`, `rtspsrc … ! decodebin`); the
/// helper adds the conversion to RGB and the sink.
pub struct PipelineSource {
    helper: Helper,
}

impl PipelineSource {
    pub fn open(helper: Option<&Path>, pipeline: &str, what: String) -> Result<Self, IngestError> {
        // GStreamer missing won't change by retrying.
        probe(helper, &[]).map_err(IngestError::fatal)?;
        let args = vec![
            "source".to_string(),
            "--pipeline".to_string(),
            pipeline.to_string(),
        ];
        let (helper, _stdin) = Helper::start(helper, &args, what).map_err(IngestError::fatal)?;
        Ok(Self { helper })
    }
}

impl FrameSource for PipelineSource {
    fn next_frame(&mut self) -> Result<Option<Captured>, IngestError> {
        let timeout = crate::ingest::camera::FRAME_TIMEOUT;
        match self.helper.next(timeout).map_err(IngestError::retryable)? {
            Some(Record::Frame(frame)) => Ok(Some(Captured {
                frame,
                capture_time: SystemTime::now(),
            })),
            Some(Record::Done) => Ok(None),
            Some(Record::Note(_)) => unreachable!("the reader logs notes"),
            // The pipeline refused: a missing element or device, bad syntax.
            Some(Record::Fail(message)) => {
                Err(IngestError::retryable(format!("GStreamer: {message}")))
            }
            None => Err(IngestError::retryable(format!(
                "{}: no frame for {} s",
                self.helper.what,
                timeout.as_secs()
            ))),
        }
    }

    fn describe(&self) -> String {
        self.helper.what.clone()
    }
}

/// A decoder: access units to the helper's `decodebin` (hardware decoders
/// the host's GStreamer has, e.g. the Raspberry Pi 5's HEVC block).
pub struct Decoding {
    helper: Helper,
    input: BufWriter<ChildStdin>,
}

impl Decoding {
    pub fn open(codec: Codec, helper: Option<&Path>) -> Result<Box<dyn Decoder>, String> {
        // GStreamer loads, with the parser and a decoder: else this decoder
        // doesn't open, and the chain says why.
        check_decoding(helper, codec)?;
        let args = vec![
            "decode".to_string(),
            "--codec".to_string(),
            codec_name(codec).to_string(),
        ];
        let (helper, stdin) = Helper::start(helper, &args, format!("GStreamer {codec} decoder"))?;
        let input = BufWriter::new(stdin.ok_or("no helper input")?);
        Ok(Box::new(Self { helper, input }))
    }
}

impl Decoder for Decoding {
    fn decode(&mut self, unit: &[u8]) -> Result<Vec<Frame>, String> {
        if let Err(e) = wire::write_unit(&mut self.input, unit) {
            // The helper ended: its own reason, if it sent one.
            if let Ok(Some(Record::Fail(m))) = self.helper.next(Duration::from_millis(500)) {
                return Err(format!("GStreamer: {m}"));
            }
            return Err(format!("writing to the helper: {e}"));
        }
        // Whatever the helper finished meanwhile; the rest comes with the
        // next units (decoders hold a few frames back anyway).
        let mut frames = vec![];
        while let Some(record) = self.helper.next(Duration::ZERO)? {
            match record {
                Record::Frame(f) => frames.push(f),
                Record::Fail(m) => return Err(format!("GStreamer: {m}")),
                Record::Done => return Err("the helper's decoder ended".into()),
                Record::Note(_) => unreachable!("the reader logs notes"),
            }
        }
        Ok(frames)
    }

    fn describe(&self) -> String {
        self.helper.what.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip() {
        let mut out = vec![];
        wire::write_frame(&mut out, 2, 1, &[1, 2, 3, 4, 5, 6]).unwrap();
        wire::write_end(&mut out, Some("no element \"libcamerasrc\"")).unwrap();
        wire::write_end(&mut out, None).unwrap();
        let mut input = out.as_slice();
        let Some(Record::Frame(f)) = read_record(&mut input).unwrap() else {
            panic!("not a frame");
        };
        assert_eq!(
            (f.width(), f.height(), f.rgb()),
            (2, 1, &[1, 2, 3, 4, 5, 6][..])
        );
        assert_eq!(
            read_record(&mut input).unwrap(),
            Some(Record::Fail("no element \"libcamerasrc\"".into()))
        );
        assert_eq!(read_record(&mut input).unwrap(), Some(Record::Done));
        assert_eq!(read_record(&mut input).unwrap(), None);
        // A frame whose size doesn't match its bytes, an unknown tag.
        let mut bad = vec![];
        wire::write_frame(&mut bad, 3, 3, &[0; 6]).unwrap();
        assert!(read_record(&mut bad.as_slice()).is_err());
        assert!(read_record(&mut &b"WHAT\0\0\0\0"[..]).is_err());
    }

    #[test]
    fn a_missing_gstreamer_says_what_to_install() {
        let e = helper_failure(
            None,
            "flwrs-cv-gst: error while loading shared libraries: libgstreamer-1.0.so.0: \
             cannot open shared object file: No such file or directory\n",
        );
        assert!(e.starts_with("GStreamer isn't installed"), "{e}");
        assert!(e.contains("libgstreamer-1.0.so.0"), "{e}");
        assert!(e.contains("apt install"), "{e}");
        let e = helper_failure(None, "GStreamer: could not initialise");
        assert_eq!(
            e,
            "the GStreamer helper failed: GStreamer: could not initialise"
        );
    }

    #[test]
    fn a_missing_helper_says_so() {
        let e = Decoding::open(Codec::H265, Some(Path::new("/nonexistent/flwrs-cv-gst")))
            .err()
            .unwrap();
        assert!(e.contains("helper isn't installed"), "{e}");
    }
}
