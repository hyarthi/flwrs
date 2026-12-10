//! The GStreamer helper's wire format, shared by the plugin and the helper
//! (which includes this file, so it links nothing of the plugin's). All
//! integers little-endian.
//! - plugin → helper, decode mode: per access unit, `u32` length + bytes.
//! - helper → plugin: records of a 4-byte tag + `u32` length + body:
//!   `FRAM` (`u32` width, `u32` height, then width × height × 3 bytes of
//!   RGB, rows packed), `FAIL` (a UTF-8 message; the helper then exits),
//!   `DONE` (the stream ended; empty body), `NOTE` (a UTF-8 line for the
//!   plugin's log, e.g. the decoder GStreamer picked).

use std::io::{Read, Write};

pub const FRAME: &[u8; 4] = b"FRAM";
pub const FAIL: &[u8; 4] = b"FAIL";
pub const DONE: &[u8; 4] = b"DONE";
pub const NOTE: &[u8; 4] = b"NOTE";

/// Writes a note for the plugin's log.
pub fn write_note(out: &mut impl Write, note: &str) -> std::io::Result<()> {
    out.write_all(NOTE)?;
    out.write_all(&(note.len() as u32).to_le_bytes())?;
    out.write_all(note.as_bytes())?;
    out.flush()
}

/// Writes a frame record.
pub fn write_frame(
    out: &mut impl Write,
    width: u32,
    height: u32,
    rgb: &[u8],
) -> std::io::Result<()> {
    let len =
        u32::try_from(8 + rgb.len()).map_err(|_| std::io::Error::other("a frame too large"))?;
    out.write_all(FRAME)?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(&width.to_le_bytes())?;
    out.write_all(&height.to_le_bytes())?;
    out.write_all(rgb)?;
    out.flush()
}

/// Writes a failure (`Some`) or end (`None`) record.
pub fn write_end(out: &mut impl Write, failure: Option<&str>) -> std::io::Result<()> {
    let (tag, body) = match failure {
        Some(message) => (FAIL, message.as_bytes()),
        None => (DONE, &b""[..]),
    };
    out.write_all(tag)?;
    out.write_all(&(body.len() as u32).to_le_bytes())?;
    out.write_all(body)?;
    out.flush()
}

/// A record's tag and body.
pub type Raw = ([u8; 4], Vec<u8>);

/// Reads one record's tag and body (at most `max` bytes); `Ok(None)` at the
/// end of the stream.
pub fn read_raw(input: &mut impl Read, max: usize) -> Result<Option<Raw>, String> {
    let mut head = [0u8; 8];
    match input.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(format!("reading: {e}")),
    }
    let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if len > max {
        return Err(format!("a record of {len} bytes"));
    }
    let mut body = vec![0u8; len];
    input
        .read_exact(&mut body)
        .map_err(|e| format!("reading: {e}"))?;
    Ok(Some(([head[0], head[1], head[2], head[3]], body)))
}

/// Writes one access unit (the plugin's side, decode mode).
pub fn write_unit(out: &mut impl Write, unit: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(unit.len()).map_err(|_| std::io::Error::other("a unit too large"))?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(unit)?;
    out.flush()
}

/// Reads one access unit (the helper's side); `Ok(None)` at the end.
pub fn read_unit(input: &mut impl Read, max: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > max {
        return Err(std::io::Error::other(format!("a unit of {len} bytes")));
    }
    let mut unit = vec![0u8; len];
    input.read_exact(&mut unit)?;
    Ok(Some(unit))
}
