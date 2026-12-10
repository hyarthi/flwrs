//! `flwrs-cv-gst`: the vision source's GStreamer helper. Links the host's
//! GStreamer so the plugin doesn't have to; started by the plugin for nodes
//! that use GStreamer (a pipeline input, libcamera, a decoder). Frames go to
//! standard output in the wire format of `ingest/video/wire.rs`.
//!
//! - `flwrs-cv-gst source --pipeline '<description>'`: runs the description
//!   (ending in video), converted to RGB.
//! - `flwrs-cv-gst decode --codec h264|h265`: decodes access units read from
//!   standard input with `decodebin` (the host's best decoder).
//! - `flwrs-cv-gst probe [--elements a,b] [--decoders h264|h265]`: what the
//!   host's GStreamer has, as JSON.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::io::{BufWriter, Write};

#[path = "../ingest/video/wire.rs"]
#[allow(dead_code, reason = "the plugin's side of the format is unused here")]
mod wire;

/// The largest access unit read (a 4K key frame is well under this).
const MAX_UNIT: usize = 64 << 20;

/// The conversion and sink appended to every pipeline; `sync`: frames leave
/// at their time (a file or test source plays at its rate, not as fast as it
/// decodes), else as soon as they're decoded.
fn tail(sync: bool) -> String {
    format!(
        "videoconvert ! video/x-raw,format=RGB ! appsink name=flwrs_out sync={sync} max-buffers=2 drop=false"
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = BufWriter::with_capacity(1 << 20, std::io::stdout().lock());
    let result = match args.first().map(String::as_str) {
        Some("source") => match value(&args, "--pipeline") {
            Some(p) => run(&format!("{p} ! {}", tail(true)), None, &mut out),
            None => Err("source needs --pipeline".into()),
        },
        Some("decode") => match value(&args, "--codec").as_deref() {
            Some(codec @ ("h264" | "h265")) => {
                let caps = format!("video/x-{codec},stream-format=byte-stream,alignment=au");
                let parse = if codec == "h264" { "h264parse" } else { "h265parse" };
                let desc = format!(
                    "appsrc name=flwrs_in is-live=true do-timestamp=true format=time caps={caps} ! {parse} ! decodebin ! {}",
                    tail(false)
                );
                run(&desc, Some(()), &mut out)
            }
            _ => Err("decode needs --codec h264 or h265".into()),
        },
        Some("probe") => probe(&args),
        _ => Err("usage: flwrs-cv-gst source --pipeline <description> | decode --codec h264|h265 | probe [--elements a,b] [--decoders h264|h265]".into()),
    };
    if let Err(message) = result {
        let _ = wire::write_end(&mut out, Some(&message));
        eprintln!("flwrs-cv-gst: {message}");
        std::process::exit(1);
    }
}

fn value(args: &[String], name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).cloned()
}

/// Runs the pipeline, writing each frame; feeds standard input to the
/// `flwrs_in` app source when `feed` is set.
fn run(description: &str, feed: Option<()>, out: &mut impl Write) -> Result<(), String> {
    gst::init().map_err(|e| format!("GStreamer: {e}"))?;
    let pipeline = gst::parse::launch(description)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Bin>()
        .map_err(|_| "not a pipeline".to_string())?;
    let sink = pipeline
        .by_name("flwrs_out")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or("no app sink")?;
    if feed.is_some() {
        let src = pipeline
            .by_name("flwrs_in")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .ok_or("no app source")?;
        std::thread::spawn(move || {
            let mut input = std::io::stdin().lock();
            while let Ok(Some(unit)) = wire::read_unit(&mut input, MAX_UNIT) {
                if src.push_buffer(gst::Buffer::from_mut_slice(unit)).is_err() {
                    return;
                }
            }
            let _ = src.end_of_stream();
        });
    }
    let bus = pipeline.bus().ok_or("no bus")?;
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|_| failure(&bus).unwrap_or_else(|| "the pipeline didn't start".into()))?;
    let result = pump(&pipeline, &sink, &bus, out);
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// The first error on the bus, if any.
fn failure(bus: &gst::Bus) -> Option<String> {
    let msg = bus.pop_filtered(&[gst::MessageType::Error])?;
    match msg.view() {
        gst::MessageView::Error(e) => Some(match e.debug() {
            Some(debug) => format!("{} ({debug})", e.error()),
            None => e.error().to_string(),
        }),
        _ => None,
    }
}

/// The decoders in `bin`, its sub-bins' too (what `decodebin` picked).
fn decoders(bin: &gst::Bin) -> Vec<String> {
    bin.iterate_recurse()
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| !e.is::<gst::Bin>())
        .filter_map(|e| e.factory())
        .filter(|f| f.has_type(gst::ElementFactoryType::DECODER))
        .map(|f| f.name().to_string())
        .collect()
}

fn pump(
    pipeline: &gst::Bin,
    sink: &gst_app::AppSink,
    bus: &gst::Bus,
    out: &mut impl Write,
) -> Result<(), String> {
    let mut rgb = vec![];
    let mut noted = false;
    loop {
        if let Some(message) = failure(bus) {
            return Err(message);
        }
        let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) else {
            if sink.is_eos() {
                // A reader that's gone doesn't need to hear the end.
                let _ = wire::write_end(out, None);
                return Ok(());
            }
            continue;
        };
        if !noted {
            noted = true;
            let found = decoders(pipeline);
            if !found.is_empty() {
                let _ = wire::write_note(out, &format!("decoding with {}", found.join(", ")));
            }
        }
        let caps = sample.caps().ok_or("a sample without caps")?;
        let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| e.to_string())?;
        let buffer = sample.buffer().ok_or("a sample without a buffer")?;
        let map = buffer.map_readable().map_err(|e| e.to_string())?;
        let (w, h) = (info.width() as usize, info.height() as usize);
        let stride = info.stride()[0] as usize;
        let offset = info.offset()[0];
        let row = w * 3;
        if stride < row || map.len() < offset + stride * (h - 1) + row {
            return Err(format!("a {w}x{h} frame of {} bytes", map.len()));
        }
        rgb.clear();
        for y in 0..h {
            let start = offset + y * stride;
            rgb.extend_from_slice(&map[start..start + row]);
        }
        // The plugin stopped reading: nothing more to do.
        if wire::write_frame(out, w as u32, h as u32, &rgb).is_err() {
            return Ok(());
        }
    }
}

/// What the host's GStreamer has: elements by name, and the decoders of a
/// codec (best first), as JSON.
fn probe(args: &[String]) -> Result<(), String> {
    gst::init().map_err(|e| format!("GStreamer: {e}"))?;
    let mut parts = vec![format!(
        "\"version\":{}",
        json_string(&gst::version_string())
    )];
    if let Some(list) = value(args, "--elements") {
        let found: Vec<String> = list
            .split(',')
            .filter(|n| !n.is_empty())
            .map(|n| {
                format!(
                    "{}:{}",
                    json_string(n),
                    gst::ElementFactory::find(n).is_some()
                )
            })
            .collect();
        parts.push(format!("\"elements\":{{{}}}", found.join(",")));
    }
    if let Some(codec) = value(args, "--decoders") {
        let caps = gst::Caps::builder(format!("video/x-{codec}")).build();
        let mut factories: Vec<gst::ElementFactory> = gst::ElementFactory::factories_with_type(
            gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_VIDEO,
            gst::Rank::MARGINAL,
        )
        .into_iter()
        .filter(|f| f.can_sink_any_caps(&caps))
        .collect();
        factories.sort_by_key(|f| std::cmp::Reverse(f.rank()));
        let names: Vec<String> = factories
            .iter()
            .map(|f| json_string(f.name().as_str()))
            .collect();
        parts.push(format!("\"decoders\":[{}]", names.join(",")));
    }
    println!("{{{}}}", parts.join(","));
    Ok(())
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
