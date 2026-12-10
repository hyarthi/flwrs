//! Hardware decoding through a V4L2 memory-to-memory ("stateful") decoder:
//! the Raspberry Pi 3 / 4 H.264 block (`bcm2835-codec`), Rockchip, Amlogic,
//! some Intel and Qualcomm parts. A kernel interface, so nothing is needed on
//! the host beyond the driver. Built on `v4l2r`'s stateful decoder, which
//! runs the capture side on a thread of its own; decoded frames come back
//! over a channel.

use super::Decoder;
use crate::frame::Frame;
use crate::ingest::convert::{self, Colour};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use v4l2r::decoder::stateful::{Decoder as V4l2Decoder, Decoding};
use v4l2r::decoder::{CompletedInputBuffer, DecoderEvent, FormatChangedReply};
use v4l2r::device::queue::FormatBuilder;
use v4l2r::device::queue::handles_provider::MmapProvider;
use v4l2r::memory::{MemoryType, MmapHandle};
use v4l2r::{Format, PixelFormat, PlaneLayout, Rect};

type Handles = Vec<MmapHandle>;
type InputDone = Box<dyn Fn(CompletedInputBuffer<Handles>)>;
type EventCb = Box<dyn FnMut(DecoderEvent<MmapProvider>) + Send>;
type FormatCb = Box<
    dyn Fn(FormatBuilder, Rect, usize) -> anyhow::Result<FormatChangedReply<MmapProvider>> + Send,
>;
type Running = V4l2Decoder<Decoding<Handles, MmapProvider, InputDone, EventCb, FormatCb>>;

/// Input buffers: enough to keep the decoder busy, few enough to stay near
/// real time.
const INPUT_BUFFERS: usize = 4;
/// One access unit's room: a 4K key frame fits.
const INPUT_BYTES: u32 = 4 << 20;

/// The pixel formats taken from the decoder, preferred first.
const NV12: [u8; 4] = *b"NV12";
const NM12: [u8; 4] = *b"NM12";
const YU12: [u8; 4] = *b"YU12";

/// The codec's V4L2 code.
fn fourcc(codec: super::Codec) -> [u8; 4] {
    match codec {
        super::Codec::H264 => *b"H264",
        super::Codec::H265 => *b"HEVC",
    }
}

/// The video nodes that are multi-planar memory-to-memory devices (the
/// decoders this takes), in device order, and the single-planar ones.
fn m2m_nodes() -> (Vec<PathBuf>, Vec<PathBuf>) {
    use v4l::capability::Flags;
    let (mut multi, mut single) = (vec![], vec![]);
    for node in v4l::context::enum_devices() {
        let caps = v4l::Device::with_path(node.path()).and_then(|d| d.query_caps());
        let Ok(caps) = caps else { continue };
        if caps.capabilities.contains(Flags::VIDEO_M2M_MPLANE) {
            multi.push(node.path().to_path_buf());
        } else if caps.capabilities.contains(Flags::VIDEO_M2M) {
            single.push(node.path().to_path_buf());
        }
    }
    multi.sort();
    single.sort();
    (multi, single)
}

/// The first memory-to-memory device that decodes `codec`.
pub(super) fn open(codec: super::Codec) -> Result<Box<dyn Decoder>, String> {
    let (nodes, single) = m2m_nodes();
    let mut why: Vec<String> = single
        .iter()
        .map(|n| format!("{}: single-planar, not supported", n.display()))
        .collect();
    if nodes.is_empty() && why.is_empty() {
        return Err("no V4L2 memory-to-memory device".into());
    }
    for node in &nodes {
        match V4l2M2m::open(node, fourcc(codec)) {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => why.push(format!("{}: {e}", node.display())),
        }
    }
    Err(format!("no device decodes {codec} ({})", why.join("; ")))
}

/// The decoded frames' layout, as the capture side was set up.
#[derive(Clone, Debug)]
struct Layout {
    format: Format,
    visible: Rect,
}

pub struct V4l2M2m {
    decoder: Option<Running>,
    frames: mpsc::Receiver<Result<Frame, String>>,
    what: String,
}

impl V4l2M2m {
    /// A decoder on `node` for the compressed format `fourcc` (also the
    /// tests' way to drive `vicodec`'s FWHT decoder).
    pub fn open(node: &Path, fourcc: [u8; 4]) -> Result<Self, String> {
        let wanted = PixelFormat::from(&fourcc);
        let layout: Arc<Mutex<Option<Layout>>> = Arc::new(Mutex::new(None));
        let (tx, frames) = mpsc::channel();

        let seen = Arc::clone(&layout);
        let event_cb: EventCb = Box::new(move |event| {
            let DecoderEvent::FrameDecoded(buffer) = event else {
                return;
            };
            if *buffer.data.get_first_plane().bytesused == 0 {
                return;
            }
            let Some(layout) = seen.lock().clone() else {
                return;
            };
            let planes: Vec<Vec<u8>> = (0..buffer.data.num_planes())
                .filter_map(|i| buffer.get_plane_mapping(i).map(|m| m.to_vec()))
                .collect();
            let _ = tx.send(to_frame(&layout, &planes));
        });
        let chosen = Arc::clone(&layout);
        let format_cb: FormatCb = Box::new(move |builder: FormatBuilder, visible, min_buffers| {
            let format: Format = builder.set_pixelformat(&NV12).apply()?;
            anyhow::ensure!(
                [NV12, NM12, YU12]
                    .iter()
                    .any(|c| format.pixelformat == PixelFormat::from(c)),
                "the decoder gives {}, not NV12 or I420",
                format.pixelformat
            );
            *chosen.lock() = Some(Layout {
                format: format.clone(),
                visible,
            });
            Ok(FormatChangedReply {
                provider: MmapProvider::new(&format),
                mem_type: MemoryType::Mmap,
                num_buffers: min_buffers + 2,
            })
        });
        let input_done: InputDone = Box::new(|_| ());

        let decoder = V4l2Decoder::open(node)
            .map_err(|e| chain(&e))?
            .set_output_format(|f| {
                let format: Format = f
                    .set_pixelformat(wanted)
                    .set_planes_layout(vec![PlaneLayout {
                        sizeimage: INPUT_BYTES,
                        ..Default::default()
                    }])
                    .apply()?;
                anyhow::ensure!(
                    format.pixelformat == wanted,
                    "doesn't decode {wanted} (it took {})",
                    format.pixelformat
                );
                Ok(())
            })
            .map_err(|e| e.to_string())?
            .allocate_output_buffers::<Handles>(INPUT_BUFFERS)
            .map_err(|e| chain(&e))?
            .start(input_done, event_cb, format_cb)
            .map_err(|e| chain(&e))?;
        Ok(Self {
            decoder: Some(decoder),
            frames,
            what: format!("V4L2 {wanted} decoder {}", node.display()),
        })
    }
}

/// An error with its causes.
fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        text.push_str(&format!(": {c}"));
        cause = c.source();
    }
    text
}

/// A decoded buffer's planes to a frame, cut to the visible rectangle.
fn to_frame(layout: &Layout, planes: &[Vec<u8>]) -> Result<Frame, String> {
    let f = &layout.format;
    let is = |code: &[u8; 4]| f.pixelformat == PixelFormat::from(code);
    let bpl = |i: usize| f.plane_fmt.get(i).map_or(f.width, |p| p.bytesperline) as usize;
    let (w, h) = (layout.visible.width, layout.visible.height);
    let (left, top) = (
        layout.visible.left.max(0) as usize,
        layout.visible.top.max(0) as usize,
    );
    let coded_h = f.height as usize;
    let plane = |i: usize| {
        planes
            .get(i)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("plane {i} missing"))
    };
    let colour = Colour::video(h);
    if is(&NV12) || is(&NM12) {
        let stride = bpl(0);
        let (y, uv) = if is(&NM12) {
            (plane(0)?, plane(1)?)
        } else {
            let all = plane(0)?;
            let split = (stride * coded_h).min(all.len());
            all.split_at(split)
        };
        let uv_stride = if is(&NM12) { bpl(1) } else { stride };
        convert::nv12(
            (window(y, stride, top, left), stride as u32),
            (window(uv, uv_stride, top / 2, left & !1), uv_stride as u32),
            w,
            h,
            colour,
        )
    } else {
        let stride = bpl(0);
        let all = plane(0)?;
        let chroma = stride / 2;
        let y_len = (stride * coded_h).min(all.len());
        let c_len = chroma * coded_h.div_ceil(2);
        let (y, rest) = all.split_at(y_len);
        let (u, v) = rest.split_at(c_len.min(rest.len()));
        convert::i420(
            (window(y, stride, top, left), stride as u32),
            (window(u, chroma, top / 2, left / 2), chroma as u32),
            (window(v, chroma, top / 2, left / 2), chroma as u32),
            w,
            h,
            colour,
        )
    }
}

/// The visible window inside a plane: rows from `top`, columns from `left`.
fn window(data: &[u8], stride: usize, top: usize, left: usize) -> &[u8] {
    data.get(top * stride + left..).unwrap_or(&[])
}

impl Decoder for V4l2M2m {
    fn decode(&mut self, unit: &[u8]) -> Result<Vec<Frame>, String> {
        let decoder = self.decoder.as_mut().ok_or("the decoder stopped")?;
        if unit.len() > INPUT_BYTES as usize {
            return Err(format!("a unit of {} bytes", unit.len()));
        }
        let buffer = decoder.get_buffer().map_err(|e| e.to_string())?;
        {
            let mut mapping = buffer
                .get_plane_mapping(0)
                .ok_or("no mapping of an input buffer")?;
            mapping
                .get_mut(..unit.len())
                .ok_or("an input buffer too small")?
                .copy_from_slice(unit);
        }
        buffer.queue(&[unit.len()]).map_err(|e| e.to_string())?;
        // Input buffers it finished go back now, so the next unit finds one.
        let _ = decoder.kick();
        self.frames.try_iter().collect()
    }

    fn describe(&self) -> String {
        self.what.clone()
    }
}

impl Drop for V4l2M2m {
    fn drop(&mut self) {
        if let Some(decoder) = self.decoder.take() {
            let _ = decoder.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes an FWHT stream on the kernel's virtual codec (`modprobe
    /// vicodec`), the same interface as a hardware H.264 decoder. The
    /// stream: `gst-launch-1.0 videotestsrc pattern=smpte num-buffers=60 !
    /// video/x-raw,width=640,height=480,format=I420 ! v4l2fwhtenc !
    /// filesink location=test.fwht`, named by `FLWRS_CV_FWHT`.
    #[test]
    #[ignore = "needs vicodec and FLWRS_CV_FWHT"]
    fn decodes_on_a_memory_to_memory_device() {
        let path = std::env::var("FLWRS_CV_FWHT").expect("FLWRS_CV_FWHT");
        let (nodes, _) = m2m_nodes();
        let tried: Vec<_> = nodes
            .iter()
            .map(|n| (n.clone(), V4l2M2m::open(n, *b"FWHT").map(|_| ())))
            .collect();
        let node = tried
            .iter()
            .find(|(_, r)| r.is_ok())
            .map(|(n, _)| n.clone())
            .unwrap_or_else(|| panic!("no vicodec decoder: {tried:?}"));
        // vicodec decodes no H.264: the search says so per device.
        let err = open(super::super::Codec::H264).err().expect("no H.264");
        assert!(err.contains("no device decodes H.264"), "{err}");

        let mut decoder = V4l2M2m::open(&node, *b"FWHT").unwrap();
        let stream = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let units = v4l2r::decoder::format::fwht::FwhtFrameParser::new(stream).expect("FWHT");
        let mut frames = vec![];
        for unit in units {
            frames.extend(decoder.decode(&unit).unwrap());
        }
        // The last frames come out as later input arrives; give it a moment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while frames.len() < 60 && std::time::Instant::now() < deadline {
            frames.extend(decoder.frames.try_iter().map(Result::unwrap));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(frames.len() >= 55, "{} frames", frames.len());
        let f = &frames[10];
        if let Ok(dump) = std::env::var("FLWRS_CV_DUMP") {
            let mut ppm = format!("P6 {} {} 255\n", f.width(), f.height()).into_bytes();
            ppm.extend_from_slice(f.rgb());
            std::fs::write(dump, ppm).unwrap();
        }
        assert_eq!((f.width(), f.height()), (640, 480));
        let px = |x: usize| {
            let i = (40 * f.width() as usize + x) * 3;
            [f.rgb()[i], f.rgb()[i + 1], f.rgb()[i + 2]]
        };
        // videotestsrc's SMPTE bars are 100 % bars: white, then yellow.
        let (white, yellow) = (px(40), px(130));
        assert!(white.iter().all(|c| *c >= 240), "{white:?}");
        assert!(
            yellow[0] >= 240 && yellow[1] >= 240 && yellow[2] <= 20,
            "{yellow:?}"
        );
    }
}
