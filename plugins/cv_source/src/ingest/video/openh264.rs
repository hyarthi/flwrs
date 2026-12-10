//! H.264 in software through Cisco's OpenH264, loaded at run time. Only
//! Cisco's own builds are loaded (their SHA-256 is checked): Cisco pays the
//! H.264 patent royalties for those, and only when the user downloads them
//! from Cisco, so the library isn't bundled.

use super::{Decoder, convert_i420};
use crate::frame::Frame;
use openh264::OpenH264API;
use openh264::decoder::{Decoder as H264, DecoderConfig};
use openh264::formats::YUVSource;
use std::path::{Path, PathBuf};

/// The versions the loader knows the hashes of.
const VERSIONS: [&str; 2] = ["2.7.0", "2.6.0"];

/// Where Cisco's binaries are downloaded from.
const CISCO: &str = "http://ciscobinary.openh264.org";

/// Cisco's file name for a version on this platform (`None`: no build).
fn file_name(version: &str) -> Option<String> {
    let platform = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-arm64"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "mac-arm64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "mac-x64"
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        "win64"
    } else if cfg!(all(windows, target_arch = "aarch64")) {
        "win-arm64"
    } else {
        return None;
    };
    Some(if cfg!(windows) {
        format!("openh264-{version}-{platform}.dll")
    } else if cfg!(target_os = "macos") {
        format!("libopenh264-{version}-{platform}.dylib")
    } else {
        format!("libopenh264-{version}-{platform}.8.so")
    })
}

/// Folders searched when no library is configured: `FLWRS_OPENH264` (a file
/// or a folder), then the usual library folders.
fn search_folders() -> Vec<PathBuf> {
    let mut folders = vec![];
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            folders.push(PathBuf::from(local).join("flwrs").join("openh264"));
        }
    } else {
        folders.push("/usr/local/lib/flwrs".into());
        folders.push("/usr/local/lib".into());
        folders.push("/opt/openh264".into());
    }
    folders
}

/// The library to load: `configured` (a file, or a folder to look in), else
/// `FLWRS_OPENH264`, else the search folders; Cisco's file names only.
fn find(configured: Option<&Path>) -> Result<PathBuf, String> {
    let names: Vec<String> = VERSIONS.iter().filter_map(|v| file_name(v)).collect();
    let Some(newest) = names.first().cloned() else {
        return Err("Cisco publishes no OpenH264 build for this platform".into());
    };
    let from_env = std::env::var_os("FLWRS_OPENH264").map(PathBuf::from);
    let places: Vec<PathBuf> = match configured.map(Path::to_path_buf).or(from_env) {
        Some(place) => vec![place],
        None => search_folders(),
    };
    for place in &places {
        if place.is_file() {
            return Ok(place.clone());
        }
        if let Some(found) = names.iter().map(|n| place.join(n)).find(|p| p.is_file()) {
            return Ok(found);
        }
    }
    let looked: Vec<String> = places.iter().map(|p| p.display().to_string()).collect();
    Err(format!(
        "Cisco's OpenH264 library isn't installed (looked in {}). Download it from Cisco \
         (that keeps the H.264 patent licence Cisco pays for), e.g. \
         `curl -O {CISCO}/{newest}.bz2 && bunzip2 {newest}.bz2`, into one of those \
         folders, or name it in the input's `openh264_library` or `FLWRS_OPENH264`",
        looked.join(", ")
    ))
}

pub(super) fn open(configured: Option<&Path>) -> Result<Box<dyn Decoder>, String> {
    let path = find(configured)?;
    let api = OpenH264API::from_blob_path(&path).map_err(|e| match e {
        e @ openh264_sys2::Error::InvalidHash(_) => format!(
            "{} isn't one of Cisco's OpenH264 {} builds ({e}): only those \
             are loaded",
            path.display(),
            VERSIONS.join(" / ")
        ),
        e => format!("loading {}: {e}", path.display()),
    })?;
    let decoder = H264::with_api_config(api, DecoderConfig::new())
        .map_err(|e| format!("starting OpenH264: {e}"))?;
    Ok(Box::new(OpenH264 {
        decoder,
        library: path,
    }))
}

struct OpenH264 {
    decoder: H264,
    library: PathBuf,
}

impl Decoder for OpenH264 {
    fn decode(&mut self, unit: &[u8]) -> Result<Vec<Frame>, String> {
        let Some(yuv) = self.decoder.decode(unit).map_err(|e| e.to_string())? else {
            return Ok(vec![]);
        };
        let (w, h) = yuv.dimensions();
        let (sy, su, sv) = yuv.strides();
        let frame = convert_i420(
            (yuv.y(), sy),
            (yuv.u(), su),
            (yuv.v(), sv),
            w as u32,
            h as u32,
        )?;
        Ok(vec![frame])
    }

    fn describe(&self) -> String {
        format!("OpenH264 ({})", self.library.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_library_says_how_to_get_it() {
        let dir = tempfile::tempdir().unwrap();
        let e = find(Some(dir.path())).unwrap_err();
        if file_name("2.7.0").is_some() {
            assert!(
                e.contains("curl -O http://ciscobinary.openh264.org/"),
                "{e}"
            );
            assert!(e.contains(&dir.path().display().to_string()), "{e}");
        }
        // A file that isn't Cisco's is refused by its hash.
        let fake = dir.path().join("libfake.so");
        std::fs::write(&fake, b"not a library").unwrap();
        let e = open(Some(&fake)).err().unwrap();
        assert!(e.contains("isn't one of Cisco's OpenH264"), "{e}");
    }
}
