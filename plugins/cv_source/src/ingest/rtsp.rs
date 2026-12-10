//! IP cameras over RTSP (`retina`, pure Rust): H.264 or H.265 video, decoded
//! by the first decoder of the chain that can (`video`). Read on the ingest
//! thread through a runtime of its own; a lost connection is retryable, so
//! the source reconnects with the ingest's backoff.

use super::config::{RtspInput, RtspTransport};
use super::video::{self, Codec, Decoder, DecoderEnv, MAX_BAD_UNITS};
use super::{Captured, FrameSource, IngestError};
use crate::frame::Frame;
use futures_util::StreamExt;
use retina::client::{
    Credentials, Demuxed, PlayOptions, Session, SessionOptions, SetupOptions, TcpTransportOptions,
    Transport, UdpTransportOptions,
};
use retina::codec::{CodecItem, FrameFormat};
use std::collections::VecDeque;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

pub use super::PASSWORD_ENV;

/// How long connecting (DESCRIBE, SETUP, PLAY) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct RtspSource {
    runtime: tokio::runtime::Runtime,
    /// `None` only while dropping: the session's TEARDOWN is spawned on the
    /// runtime, so the stream goes first, inside its context.
    stream: Option<Pin<Box<Demuxed>>>,
    decoder: Box<dyn Decoder>,
    /// Frames decoded but not handed out yet.
    pending: VecDeque<Frame>,
    /// Nothing is decoded before the first key frame.
    keyed: bool,
    bad: u32,
    what: String,
}

/// The URL without credentials, for logs.
fn shown(url: &url::Url) -> String {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.to_string()
}

/// The URL and the credentials to use: a password in the URL is refused
/// (settings are no place for secrets); the user name may be in either.
fn parse(
    input: &RtspInput,
    password: Option<String>,
) -> Result<(url::Url, Option<Credentials>), IngestError> {
    let mut url = url::Url::parse(&input.url)
        .map_err(|e| IngestError::fatal(format!("the RTSP URL: {e}")))?;
    if !matches!(url.scheme(), "rtsp" | "rtsps") {
        return Err(IngestError::fatal(format!(
            "the RTSP URL must start with rtsp://, not {}://",
            url.scheme()
        )));
    }
    if url.password().is_some() {
        return Err(IngestError::fatal(
            "the RTSP URL holds a password: put it in the node's secret `input_password` instead",
        ));
    }
    let in_url = (!url.username().is_empty()).then(|| url.username().to_string());
    let _ = url.set_username("");
    let username = input.username.clone().or(in_url);
    let creds = match (username, password.filter(|p| !p.is_empty())) {
        (Some(username), Some(password)) => Some(Credentials { username, password }),
        (Some(username), None) => Some(Credentials {
            username,
            password: String::new(),
        }),
        (None, Some(_)) => {
            return Err(IngestError::fatal(
                "`input_password` is set but the RTSP input has no `username`",
            ));
        }
        (None, None) => None,
    };
    Ok((url, creds))
}

/// The video stream to play: the one asked for, else the first H.264 / H.265.
fn pick_stream(
    streams: &[retina::client::Stream],
    wanted: Option<usize>,
) -> Result<(usize, Codec), IngestError> {
    let codec = |s: &retina::client::Stream| {
        (s.media() == "video")
            .then(|| match s.encoding_name().to_ascii_lowercase().as_str() {
                "h264" => Some(Codec::H264),
                "h265" => Some(Codec::H265),
                _ => None,
            })
            .flatten()
    };
    let listed = || {
        streams
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{i}: {} {}", s.media(), s.encoding_name()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match wanted {
        Some(i) => {
            let s = streams.get(i).ok_or_else(|| {
                IngestError::fatal(format!("the camera has no stream {i} ({})", listed()))
            })?;
            codec(s).map(|c| (i, c)).ok_or_else(|| {
                IngestError::fatal(format!(
                    "stream {i} is {} {}, not H.264 or H.265 video",
                    s.media(),
                    s.encoding_name()
                ))
            })
        }
        None => streams
            .iter()
            .enumerate()
            .find_map(|(i, s)| codec(s).map(|c| (i, c)))
            .ok_or_else(|| {
                IngestError::fatal(format!(
                    "the camera offers no H.264 or H.265 video ({})",
                    listed()
                ))
            }),
    }
}

/// A failed DESCRIBE. Refused credentials stop the node: retrying them would
/// lock the account on many cameras.
fn refused(what: &str, e: &retina::Error) -> IngestError {
    match e.status_code() {
        Some(401 | 403) => IngestError::fatal(format!(
            "{what}: the camera refused the credentials (check `username` and the secret `input_password`): {e}"
        )),
        _ => IngestError::retryable(format!("{what}: {e}")),
    }
}

impl RtspSource {
    pub fn open(
        input: &RtspInput,
        password: Option<String>,
        env: &DecoderEnv,
    ) -> Result<Self, IngestError> {
        let (url, creds) = parse(input, password)?;
        let what = format!("RTSP {}", shown(&url));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| IngestError::fatal(format!("a runtime: {e}")))?;
        let transport = match input.transport {
            RtspTransport::Tcp => Transport::Tcp(TcpTransportOptions::default()),
            RtspTransport::Udp => Transport::Udp(UdpTransportOptions::default()),
        };
        let connect = async {
            let options = SessionOptions::default()
                .creds(creds)
                .user_agent(format!("flwrs-cv-source/{}", env!("CARGO_PKG_VERSION")));
            let mut session = Session::describe(url.clone(), options)
                .await
                .map_err(|e| refused(&what, &e))?;
            let (i, codec) = pick_stream(session.streams(), input.stream)?;
            // Before SETUP: without a decoder there's nothing to play.
            let decoder = video::open(codec, input.decoder, env)?;
            session
                .setup(
                    i,
                    SetupOptions::default()
                        .transport(transport)
                        .frame_format(FrameFormat::SIMPLE),
                )
                .await
                .map_err(|e| IngestError::retryable(format!("{what}: {e}")))?;
            let playing = session
                .play(PlayOptions::default())
                .await
                .map_err(|e| IngestError::retryable(format!("{what}: {e}")))?;
            let demuxed = playing
                .demuxed()
                .map_err(|e| IngestError::retryable(format!("{what}: {e}")))?;
            Ok::<_, IngestError>((demuxed, codec, decoder))
        };
        let (demuxed, codec, decoder) = runtime
            .block_on(async { tokio::time::timeout(CONNECT_TIMEOUT, connect).await })
            .map_err(|_| {
                IngestError::retryable(format!(
                    "{what}: no answer within {} s",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })??;
        log::info!("Input: {what}, {codec} through {}", decoder.describe());
        Ok(Self {
            runtime,
            stream: Some(Box::pin(demuxed)),
            decoder,
            pending: VecDeque::new(),
            keyed: false,
            bad: 0,
            what,
        })
    }
}

impl Drop for RtspSource {
    fn drop(&mut self) {
        let _context = self.runtime.enter();
        self.stream.take();
    }
}

impl FrameSource for RtspSource {
    fn next_frame(&mut self) -> Result<Option<Captured>, IngestError> {
        let timeout = super::camera::FRAME_TIMEOUT;
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Ok(Some(Captured {
                    frame,
                    capture_time: SystemTime::now(),
                }));
            }
            let Some(stream) = self.stream.as_mut() else {
                return Ok(None);
            };
            let mut stream = stream.as_mut();
            let item = self
                .runtime
                .block_on(async { tokio::time::timeout(timeout, stream.next()).await })
                .map_err(|_| {
                    IngestError::retryable(format!(
                        "{}: no video for {} s",
                        self.what,
                        timeout.as_secs()
                    ))
                })?;
            let unit = match item {
                Some(Ok(CodecItem::VideoFrame(unit))) => unit,
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(IngestError::retryable(format!("{}: {e}", self.what))),
                None => {
                    return Err(IngestError::retryable(format!(
                        "{}: the stream ended",
                        self.what
                    )));
                }
            };
            // A loss breaks the references of what follows: wait for the
            // next key frame.
            if unit.loss() > 0 && !unit.is_random_access_point() {
                self.keyed = false;
            }
            if !self.keyed {
                if !unit.is_random_access_point() {
                    continue;
                }
                self.keyed = true;
            }
            match self.decoder.decode(unit.data()) {
                Ok(frames) => {
                    self.bad = 0;
                    self.pending.extend(frames);
                }
                Err(e) => {
                    self.bad += 1;
                    self.keyed = false;
                    if self.bad >= MAX_BAD_UNITS {
                        return Err(IngestError::retryable(format!(
                            "{}: {} units in a row didn't decode, the last: {e}",
                            self.what, self.bad
                        )));
                    }
                    log::debug!("Input: {}: a unit didn't decode: {e}", self.what);
                }
            }
        }
    }

    fn describe(&self) -> String {
        format!("{} ({})", self.what, self.decoder.describe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(url: &str, username: Option<&str>) -> RtspInput {
        RtspInput {
            url: url.into(),
            username: username.map(Into::into),
            ..RtspInput::default()
        }
    }

    #[test]
    fn credentials_come_from_settings_not_the_url() {
        let (url, creds) = parse(
            &input("rtsp://cam.local:554/stream1", Some("viewer")),
            Some("s3cret".into()),
        )
        .unwrap();
        assert_eq!(url.as_str(), "rtsp://cam.local:554/stream1");
        let creds = creds.unwrap();
        assert_eq!(
            (creds.username.as_str(), creds.password.as_str()),
            ("viewer", "s3cret")
        );
        // A user name in the URL is taken (and left out of it).
        let (url, creds) =
            parse(&input("rtsp://viewer@cam.local/s", None), Some("p".into())).unwrap();
        assert_eq!(
            (url.as_str(), creds.unwrap().username.as_str()),
            ("rtsp://cam.local/s", "viewer")
        );
        // A password in the URL, a password without a user, another scheme.
        assert!(
            parse(&input("rtsp://u:p@cam.local/s", None), None)
                .unwrap_err()
                .message
                .contains("input_password")
        );
        assert!(parse(&input("rtsp://cam.local/s", None), Some("p".into())).is_err());
        assert!(parse(&input("http://cam.local/s", None), None).is_err());
        assert_eq!(
            parse(&input("rtsp://cam.local/s", None), None)
                .unwrap()
                .1
                .map(|c| c.username),
            None
        );
    }
}
