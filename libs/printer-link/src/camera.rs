/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! A printer's camera, watched live. The printer turns its stream on with an
//! SDCP command and serves it over RTSP; this reads it in-process (`retina`)
//! and decodes its pictures (H.264 with OpenH264, or JPEG), so nothing is
//! downloaded or run besides the app.
//!
//! A printer streams to only a few viewers at once, and each connection it
//! refuses costs it: a refusal is said, never retried in a loop, and the
//! stream is torn down and turned off when the view closes.
//!
//! A printer serves only a few streams at once (its status reports how many,
//! "MaximumVideoStreamAllowed"), and a stream dropped without its TEARDOWN
//! (the app closed, the network went) may keep its place. In RTSP a session
//! is named by its `Session` header, not by the connection that opened it
//! (RFC 2326, 12.37), so the session id of each stream is handed out
//! ([`Event::Leased`]) and a later watch tears the stale ones down first
//! ([`reclaim`]).

use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use retina::client::{
    PlayOptions, ReceiverReportPolicy, Session, SessionGroup, SessionOptions, SetupOptions,
    TeardownPolicy, Transport,
};
use retina::codec::{CodecItem, FrameFormat, ParametersRef};

use crate::sdcp::{self, Printer};

/// How long the printer may take to describe its stream.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// How long the first picture may take to come.
const FIRST_PICTURE_TIMEOUT: Duration = Duration::from_secs(12);
/// How long the first picture may take over UDP before TCP is tried: a
/// firewall that drops the datagrams shows as nothing coming.
const FIRST_UDP_PICTURE_TIMEOUT: Duration = Duration::from_secs(6);
/// How long the stream may go quiet once it has shown something.
const QUIET_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the stream is looked at for a stop.
const CANCEL_POLL: Duration = Duration::from_millis(200);
/// How long a closing stream waits for its TEARDOWN: a printer serves few
/// streams at once, so ending each one properly is worth the wait.
const TEARDOWN_WAIT: Duration = Duration::from_secs(5);
/// Pictures handed on at most this often (about 15 a second): every one is
/// decoded, since each H.264 picture builds on the ones before.
const SHOW_EVERY: Duration = Duration::from_millis(66);
/// Pictures that may fail to decode in a row before the stream is given up.
const MAX_BAD_PICTURES: usize = 60;
/// How long tearing a stale session down may take, to connect and to answer.
const RECLAIM_WAIT: Duration = Duration::from_secs(3);
/// The port a camera streams on when its address names none.
const RTSP_PORT: u16 = 554;

/// A stream the printer may still keep a video slot for: where it streamed
/// and the session id it gave at SETUP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub url: String,
    pub session: String,
}

/// One picture, as rows of RGBA pixels from the top.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Picture({}x{})", self.width, self.height)
    }
}

/// What watching a camera gives, as it comes.
#[derive(Debug)]
pub enum Event {
    /// The printer is streaming: where from and what.
    Playing {
        url: String,
        /// How the pictures come: `"udp"` or `"tcp"`.
        transport: &'static str,
        codec: String,
        width: u32,
        height: u32,
    },
    /// The latest picture.
    Picture(Picture),
    /// The printer gave this stream a session: until [`Event::Released`],
    /// it keeps a video slot for it.
    Leased(Lease),
    /// The stream was torn down: the printer has its slot back.
    Released(Lease),
    /// A stale session was torn down before the stream opened (`freed`), or
    /// the printer no longer knew it.
    Reclaimed { lease: Lease, freed: bool },
}

/// Why the camera could not be watched, or stopped.
#[derive(Debug)]
pub enum CameraError {
    /// The printer says it has no camera.
    NoCamera,
    /// The printer already streams to as many viewers as it allows.
    TooManyViewers,
    /// It refused for a reason this does not know (the command's `Ack`).
    Refused(i64),
    /// The command to turn the stream on failed.
    Printer(sdcp::Error),
    /// The stream could not be opened or broke.
    Stream(String),
    /// The stream carries no video this reads: what it offers.
    NoVideo(Vec<String>),
    /// Its pictures do not decode.
    Codec(String),
    /// Nothing came for too long.
    Silent,
}

impl fmt::Display for CameraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCamera => f.write_str("the printer has no camera"),
            Self::TooManyViewers => {
                f.write_str("the printer already streams to as many viewers as it allows")
            }
            Self::Refused(ack) => write!(f, "the printer refused the camera (code {ack})"),
            Self::Printer(err) => write!(f, "{err}"),
            Self::Stream(what) => write!(f, "the camera stream failed: {what}"),
            Self::NoVideo(offered) => write!(
                f,
                "the camera stream has no video this reads (it offers {})",
                if offered.is_empty() {
                    "nothing".to_owned()
                } else {
                    offered.join(", ")
                }
            ),
            Self::Codec(what) => write!(f, "the camera's pictures do not decode: {what}"),
            Self::Silent => f.write_str("the camera sent nothing for too long"),
        }
    }
}

impl std::error::Error for CameraError {}

/// Watches `printer`'s camera until `cancel` is set or the stream ends,
/// handing every event to `on_event`. Blocks: run it on a worker. The
/// sessions in `stale`, of streams that never said they were torn down, are
/// torn down first, so their video slots are free. The stream is turned off
/// again on the way out, whatever happened.
pub fn watch(
    printer: &Printer,
    stale: &[Lease],
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<(), CameraError> {
    for lease in stale {
        // At the printer's address now: it may have moved.
        let here = at_address(&lease.url, printer.ip);
        if let Ok(freed) = reclaim(&here, &lease.session) {
            on_event(Event::Reclaimed {
                lease: lease.clone(),
                freed,
            });
        }
    }
    let answer = sdcp::video(printer.service(), &printer.mainboard_id, true)
        .map_err(CameraError::Printer)?;
    match answer.ack {
        0 => {}
        1 => return Err(CameraError::TooManyViewers),
        2 => return Err(CameraError::NoCamera),
        other => return Err(CameraError::Refused(other)),
    }
    let Some(url) = answer.stream_url() else {
        // Nothing is guessed: without the address it gave, there is no stream.
        let _ = sdcp::video(printer.service(), &printer.mainboard_id, false);
        return Err(CameraError::Stream(
            "the printer turned its camera on but did not say where it streams".into(),
        ));
    };
    let watched = watch_stream(&url, cancel, on_event);
    // Best effort: the printer drops the stream on its own when nobody reads it.
    let _ = sdcp::video(printer.service(), &printer.mainboard_id, false);
    watched
}

/// Watches the RTSP stream at `url` until `cancel` is set or it ends.
pub fn watch_stream(
    url: &str,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<(), CameraError> {
    let parsed = url::Url::parse(url).map_err(|err| CameraError::Stream(err.to_string()))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CameraError::Stream(err.to_string()))?;
    let group = Arc::new(SessionGroup::default());
    // UDP first: the printers' boards (Chitu) stream only that way, and answer
    // a request for TCP without the channels to read it on. TCP once after,
    // for a camera that serves only TCP or a network that drops datagrams.
    let mut udp_failure = None;
    for (transport, first_picture) in [
        (
            Transport::Udp(Default::default()),
            FIRST_UDP_PICTURE_TIMEOUT,
        ),
        (Transport::Tcp(Default::default()), FIRST_PICTURE_TIMEOUT),
    ] {
        let mut leased = None;
        let attempt = runtime.block_on(play(
            parsed.clone(),
            group.clone(),
            transport,
            first_picture,
            cancel,
            &mut |event| {
                if let Event::Leased(lease) = &event {
                    leased = Some(lease.clone());
                }
                on_event(event);
            },
        ));
        // The session sends its TEARDOWN as it drops: give it the time to go,
        // so a printer with few slots has this one back before the next.
        let torn_down = runtime.block_on(async {
            tokio::time::timeout(TEARDOWN_WAIT, group.await_teardown())
                .await
                .is_ok()
        });
        if torn_down && let Some(lease) = leased {
            on_event(Event::Released(lease));
        }
        match attempt {
            Ok(()) => return Ok(()),
            Err(Attempt::Final(err)) => return Err(err),
            Err(Attempt::OtherTransport(err)) => match udp_failure.take() {
                None => udp_failure = Some(err),
                Some(udp) => {
                    // Both ways, first lines first; what each said in full
                    // under them, for the log.
                    let (tcp, udp) = (stream_text(&err), stream_text(&udp));
                    return Err(CameraError::Stream(format!(
                        "over UDP: {}; over TCP: {}

over UDP: {udp}

over TCP: {tcp}",
                        first_line(&udp),
                        first_line(&tcp),
                    )));
                }
            },
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
    }
    Err(udp_failure.unwrap_or(CameraError::Silent))
}

/// `url` with its host made `ip`.
fn at_address(url: &str, ip: std::net::Ipv4Addr) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    match parsed.set_host(Some(&ip.to_string())) {
        Ok(()) => parsed.to_string(),
        Err(_) => url.to_owned(),
    }
}

/// Tears down the session `session` of the stream at `url`, from a
/// connection of its own (RFC 2326 names a session by its id), and closes
/// it: the printer can serve another stream in its place. `true` when it did, `false` when it no longer knew the
/// session (it was gone already); an error when the camera did not answer.
pub fn reclaim(url: &str, session: &str) -> Result<bool, CameraError> {
    let failed = CameraError::Stream;
    let parsed = url::Url::parse(url).map_err(|err| failed(err.to_string()))?;
    let host = parsed.host_str().ok_or_else(|| failed("no host".into()))?;
    let at = (host, parsed.port().unwrap_or(RTSP_PORT))
        .to_socket_addrs()
        .map_err(|err| failed(err.to_string()))?
        .next()
        .ok_or_else(|| failed("no address".into()))?;
    let mut stream =
        TcpStream::connect_timeout(&at, RECLAIM_WAIT).map_err(|err| failed(err.to_string()))?;
    stream
        .set_read_timeout(Some(RECLAIM_WAIT))
        .and_then(|()| stream.set_write_timeout(Some(RECLAIM_WAIT)))
        .map_err(|err| failed(err.to_string()))?;
    let request = format!(
        "TEARDOWN {url} RTSP/1.0\r\nCSeq: 1\r\nSession: {session}\r\n\
         User-Agent: Breadslicer\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|err| failed(err.to_string()))?;
    // The status line is all that matters; the head is read to its end so
    // the reply is whole before the connection closes.
    let mut head = Vec::new();
    let mut chunk = [0u8; 256];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => head.extend_from_slice(&chunk[..n]),
            Err(err) if head.is_empty() => return Err(failed(err.to_string())),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&head);
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            failed(format!(
                "an answer this does not read: {}",
                first_line(&text)
            ))
        })?;
    Ok(status == 200)
}

/// What an error says, without its own heading.
fn stream_text(err: &CameraError) -> String {
    match err {
        CameraError::Stream(what) => what.clone(),
        other => other.to_string(),
    }
}

/// The first line of what an error says: the stream's own errors go on
/// with where and when, and a dump of what was read.
pub fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text).trim_end()
}

/// How one way of reading the stream ended badly.
enum Attempt {
    /// Nothing the other way would change.
    Final(CameraError),
    /// The printer described its stream but this way gave no picture.
    OtherTransport(CameraError),
}

async fn play(
    url: url::Url,
    group: Arc<SessionGroup>,
    transport: Transport,
    first_picture: Duration,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<(), Attempt> {
    let transport_name = match transport {
        Transport::Udp(_) => "udp",
        _ => "tcp",
    };
    let fin = Attempt::Final;
    let other = Attempt::OtherTransport;
    let stream_error = |err: retina::Error| CameraError::Stream(err.to_string());
    let text = url.to_string();
    let options = SessionOptions::default()
        .user_agent("Breadslicer".to_owned())
        .session_group(group)
        // Always, over TCP too: a session that failed after SETUP still
        // counts against the printer's few streams until torn down.
        .teardown(TeardownPolicy::Always)
        .receiver_reports(ReceiverReportPolicy::Always);
    let mut session = tokio::time::timeout(CONNECT_TIMEOUT, Session::describe(url, options))
        .await
        .map_err(|_| fin(CameraError::Silent))?
        .map_err(|err| fin(stream_error(err)))?;
    let offered: Vec<String> = session
        .streams()
        .iter()
        .map(|s| format!("{}/{}", s.media(), s.encoding_name()))
        .collect();
    let Some((index, codec)) = session.streams().iter().enumerate().find_map(|(i, s)| {
        (s.media() == "video")
            .then(|| Codec::of(s.encoding_name()))
            .flatten()
            .map(|codec| (i, codec))
    }) else {
        return Err(fin(CameraError::NoVideo(offered)));
    };
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        session.setup(
            index,
            SetupOptions::default()
                .frame_format(FrameFormat::SIMPLE)
                .transport(transport),
        ),
    )
    .await
    .map_err(|_| other(CameraError::Silent))?
    .map_err(|err| other(stream_error(err)))?;
    // From SETUP on, the printer keeps a slot for the session.
    if let Some(id) = session.session_id() {
        on_event(Event::Leased(Lease {
            url: text.clone(),
            session: id.to_owned(),
        }));
    }
    let playing = tokio::time::timeout(CONNECT_TIMEOUT, session.play(PlayOptions::default()))
        .await
        .map_err(|_| other(CameraError::Silent))?
        .map_err(|err| other(stream_error(err)))?;
    let mut demuxed = playing.demuxed().map_err(|err| fin(stream_error(err)))?;

    let mut pictures = Pictures::new(codec).map_err(fin)?;
    let started = Instant::now();
    let mut last_heard = Instant::now();
    let mut last_shown: Option<Instant> = None;
    let mut playing_told = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !playing_told && started.elapsed() > first_picture {
            return Err(other(CameraError::Silent));
        }
        if last_heard.elapsed() > QUIET_TIMEOUT {
            return Err(fin(CameraError::Silent));
        }
        let item = match tokio::time::timeout(CANCEL_POLL, demuxed.next()).await {
            Err(_) => continue,
            Ok(None) if playing_told => return Ok(()),
            Ok(None) => return Err(other(CameraError::Silent)),
            Ok(Some(Ok(item))) => item,
            Ok(Some(Err(err))) if playing_told => return Err(fin(stream_error(err))),
            Ok(Some(Err(err))) => return Err(other(stream_error(err))),
        };
        let CodecItem::VideoFrame(frame) = item else {
            continue;
        };
        last_heard = Instant::now();
        let due = last_shown.is_none_or(|at| at.elapsed() >= SHOW_EVERY);
        let Some(picture) = pictures.push(frame.data(), due).map_err(fin)? else {
            continue;
        };
        if !playing_told {
            playing_told = true;
            let codec = match demuxed.streams()[index].parameters() {
                Some(ParametersRef::Video(params)) => params.rfc6381_codec().to_owned(),
                _ => codec.name().to_owned(),
            };
            on_event(Event::Playing {
                url: text.clone(),
                transport: transport_name,
                codec,
                width: picture.width,
                height: picture.height,
            });
        }
        last_shown = Some(Instant::now());
        on_event(Event::Picture(picture));
    }
}

/// What a camera's video is coded in, of what this reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Jpeg,
}

impl Codec {
    fn of(encoding_name: &str) -> Option<Self> {
        match encoding_name {
            "h264" => Some(Self::H264),
            "jpeg" => Some(Self::Jpeg),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Jpeg => "jpeg",
        }
    }
}

/// Turns a stream's frames into pictures.
pub struct Pictures {
    codec: Codec,
    h264: Option<Decoder>,
    bad_in_a_row: usize,
}

impl fmt::Debug for Pictures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pictures({:?})", self.codec)
    }
}

impl Pictures {
    pub fn new(codec: Codec) -> Result<Self, CameraError> {
        let h264 = match codec {
            Codec::H264 => Some(Decoder::new().map_err(|err| CameraError::Codec(err.to_string()))?),
            Codec::Jpeg => None,
        };
        Ok(Self {
            codec,
            h264,
            bad_in_a_row: 0,
        })
    }

    /// Decodes one frame (H.264 in Annex B with its parameter sets, or one
    /// JPEG) and, when `wanted`, gives its picture. A frame that does not
    /// decode is skipped; too many in a row end the stream.
    pub fn push(&mut self, frame: &[u8], wanted: bool) -> Result<Option<Picture>, CameraError> {
        let decoded = match self.codec {
            Codec::H264 => {
                let decoder = self.h264.as_mut().expect("an H.264 decoder");
                match decoder.decode(frame) {
                    Ok(None) => Ok(None),
                    Ok(Some(yuv)) if wanted => {
                        let (width, height) = yuv.dimensions();
                        let mut rgba = vec![0u8; width * height * 4];
                        yuv.write_rgba8(&mut rgba);
                        Ok(Some(Picture {
                            width: width as u32,
                            height: height as u32,
                            rgba,
                        }))
                    }
                    Ok(Some(_)) => Ok(None),
                    Err(err) => Err(err.to_string()),
                }
            }
            Codec::Jpeg if !wanted => Ok(None),
            Codec::Jpeg => image::load_from_memory_with_format(frame, image::ImageFormat::Jpeg)
                .map(|picture| {
                    let rgba = picture.to_rgba8();
                    Some(Picture {
                        width: rgba.width(),
                        height: rgba.height(),
                        rgba: rgba.into_raw(),
                    })
                })
                .map_err(|err| err.to_string()),
        };
        match decoded {
            Ok(picture) => {
                self.bad_in_a_row = 0;
                Ok(picture)
            }
            Err(what) => {
                self.bad_in_a_row += 1;
                if self.bad_in_a_row > MAX_BAD_PICTURES {
                    Err(CameraError::Codec(what))
                } else {
                    Ok(None)
                }
            }
        }
    }
}
