/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 *
 * Written from the published SDCP V3.0.0 specification (Shenzhen CBD
 * Technology, github.com/cbd-tech/SDCP-Smart-Device-Control-Protocol-V3.0.0).
 */

//! SDCP v3, the protocol ELEGOO's network printers speak: they answer
//! `M99999` on UDP port 3000, take a file in 1 MB pieces on their web server
//! (port 3030, `/uploadFile/upload`) and take JSON commands on a WebSocket on
//! the same port (`/websocket`), answering on topics named after their
//! mainboard.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

use crate::http::{Connection, Field, FilePart, random_u64};

/// The UDP port a printer listens for `M99999` on.
pub const DISCOVERY_PORT: u16 = 3000;
/// The port of a printer's web server and WebSocket.
pub const SERVICE_PORT: u16 = 3030;
/// How much of the file each upload request carries: the protocol's 1 MB.
pub const CHUNK_BYTES: usize = 1024 * 1024;
/// The port a printer's camera streams on, over RTSP.
pub const RTSP_PORT: u16 = 554;

/// How long one piece of the file may take: the printer writes it before it
/// answers.
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a command waits for the printer's answer.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
/// Where the printer's web server takes a file.
const UPLOAD_PATH: &str = "/uploadFile/upload";

/// A printer on the network, as it described itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Printer {
    pub ip: Ipv4Addr,
    /// What every command is addressed to.
    pub mainboard_id: String,
    /// The name the printer was given, or its model's.
    pub name: String,
    /// Its model, as it names it.
    pub model: String,
    pub firmware: String,
}

impl Printer {
    /// Its web server and WebSocket.
    pub fn service(&self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(self.ip, SERVICE_PORT))
    }
}

/// Why sending or printing failed.
#[derive(Debug)]
pub enum Error {
    /// The printer could not be reached or stopped answering.
    Unreachable(io::Error),
    /// Its web server refused the upload: the status and what it said.
    Upload(u16, String),
    /// It answered something this does not read.
    Protocol(String),
    /// It refused to start the print.
    Refused(Refusal),
    /// No answer in time.
    Timeout,
    /// Stopped on the way.
    Cancelled,
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout,
            _ => Error::Unreachable(error),
        }
    }
}

impl From<tungstenite::Error> for Error {
    fn from(error: tungstenite::Error) -> Self {
        match error {
            tungstenite::Error::Io(error) => error.into(),
            other => Error::Protocol(other.to_string()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unreachable(error) => write!(f, "the printer cannot be reached: {error}"),
            Error::Upload(status, said) => {
                write!(f, "the printer refused the file ({status}): {said}")
            }
            Error::Protocol(what) => write!(f, "the printer answered something unexpected: {what}"),
            Error::Refused(why) => write!(f, "the printer refused to print: {why:?}"),
            Error::Timeout => f.write_str("the printer did not answer in time"),
            Error::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for Error {}

/// Why a printer refused to start a print (the `Ack` of command 128).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is printing or busy.
    Busy,
    /// The file is not on it.
    NotFound,
    /// The file came damaged (its MD5 does not match).
    Damaged,
    /// It could not read the file.
    Unreadable,
    /// The file is for another screen.
    Resolution,
    /// It does not know the file's format.
    Format,
    /// The file is for another printer model.
    Model,
    /// A code this does not know.
    Other(i64),
}

impl Refusal {
    /// What an `Ack` says, or `None` when it says the print started.
    pub fn from_ack(ack: i64) -> Option<Self> {
        Some(match ack {
            0 => return None,
            1 => Refusal::Busy,
            2 => Refusal::NotFound,
            3 => Refusal::Damaged,
            4 => Refusal::Unreadable,
            5 => Refusal::Resolution,
            6 => Refusal::Format,
            7 => Refusal::Model,
            other => Refusal::Other(other),
        })
    }
}

/// What a printer is doing, as its status says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    Idle,
    Printing,
    /// Taking a file.
    Receiving,
    /// An exposure test.
    Testing,
    /// Checking itself.
    SelfCheck,
    Other(i64),
}

impl Machine {
    fn of(code: i64) -> Self {
        match code {
            0 => Machine::Idle,
            1 => Machine::Printing,
            2 => Machine::Receiving,
            3 => Machine::Testing,
            4 => Machine::SelfCheck,
            other => Machine::Other(other),
        }
    }
}

/// A printer's status: what it does, and the print on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub machine: Machine,
    /// The layer printed and the layers, while it prints.
    pub layers: Option<(u32, u32)>,
    /// The file it prints or printed last.
    pub file: Option<String>,
}

/// A fresh upload id, written as a UUID (version 4) is.
pub fn upload_id() -> String {
    let (high, low) = (random_u64(), random_u64());
    // Version 4 in the third group, the variant bits 10 in the fourth.
    let high = (high & !0xf000) | 0x4000;
    let low = (low & !(0b11 << 62)) | (0b10 << 62);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xffff,
        low >> 48,
        low & 0xffff_ffff_ffff
    )
}

/// The name a file goes onto the printer by: what its firmware takes,
/// letters, digits, dot, dash and underscore, its extension kept.
pub fn printer_file_name(name: &str) -> String {
    let clean = |text: &str| -> String {
        text.chars()
            .filter_map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => Some(c),
                // A letter with a mark drops its mark into an underscore;
                // a combining part of one goes.
                c if is_combining(c) => None,
                _ => Some('_'),
            })
            .collect()
    };
    let (stem, extension) = match name.rfind('.') {
        Some(dot) => (&name[..dot], Some(&name[dot + 1..])),
        None => (name, None),
    };
    let stem = clean(stem);
    let stem = stem.trim_start_matches(['_', '.']);
    let stem = if stem.is_empty() { "print" } else { stem };
    match extension {
        Some(extension) => format!("{stem}.{}", clean(extension)),
        None => stem.to_owned(),
    }
}

/// Unicode combining marks, which follow the letter they sit on.
fn is_combining(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff)
}

/// The printers that answer on the local network within `wait`.
pub fn discover(wait: Duration) -> Vec<Printer> {
    let mut targets: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| !interface.is_loopback())
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) => v4.broadcast,
            if_addrs::IfAddr::V6(_) => None,
        })
        .collect();
    targets.push(Ipv4Addr::BROADCAST);
    targets.sort();
    targets.dedup();
    shout(&targets, DISCOVERY_PORT, wait, usize::MAX)
}

/// The printer at `ip`, if it answers within `wait`: for an address typed by
/// hand.
pub fn ask(ip: Ipv4Addr, wait: Duration) -> Option<Printer> {
    ask_at(ip, DISCOVERY_PORT, wait)
}

/// [`ask`] on another port: for tests.
pub fn ask_at(ip: Ipv4Addr, port: u16, wait: Duration) -> Option<Printer> {
    shout(&[ip], port, wait, 1).into_iter().next()
}

/// Sends `M99999` to each of `targets` on `port`, and keeps the printers
/// that answer until `wait` passes or `enough` answered, each one once.
fn shout(targets: &[Ipv4Addr], port: u16, wait: Duration, enough: usize) -> Vec<Printer> {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = socket.set_broadcast(true);
    for target in targets {
        let _ = socket.send_to(b"M99999", (*target, port));
    }
    let deadline = Instant::now() + wait;
    let mut found: Vec<Printer> = Vec::new();
    let mut buffer = [0u8; 4096];
    while found.len() < enough {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
            break;
        }
        let Ok((size, from)) = socket.recv_from(&mut buffer) else {
            break;
        };
        let SocketAddr::V4(from) = from else {
            continue;
        };
        if let Some(printer) = parse_discovery(&buffer[..size], *from.ip())
            && !found.iter().any(|p| p.mainboard_id == printer.mainboard_id)
        {
            found.push(printer);
        }
    }
    found
}

/// A printer's answer to `M99999`, sent from `from`. Its fields sit in
/// `Data`, or at the top in older firmware. The address is the one it
/// answered from, which is the one that reaches it.
pub fn parse_discovery(raw: &[u8], from: Ipv4Addr) -> Option<Printer> {
    let answer: Value = serde_json::from_slice(raw).ok()?;
    let fields = answer
        .get("Data")
        .filter(|d| d.is_object())
        .unwrap_or(&answer);
    let text = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    let mainboard_id = text("MainboardID");
    if mainboard_id.is_empty() {
        return None;
    }
    let model = [text("MachineName"), text("Model")]
        .into_iter()
        .find(|m| !m.is_empty())
        .unwrap_or_default();
    let name = Some(text("Name"))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| model.clone());
    Some(Printer {
        ip: from,
        mainboard_id,
        name,
        model,
        firmware: text("FirmwareVersion"),
    })
}

/// How a file went to the printer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub elapsed: Duration,
    /// Of all chunks, the time spent sending and the time waiting for the
    /// printer's answer.
    pub writing: Duration,
    pub waiting: Duration,
    /// How many connections it took: one, unless the printer closed it.
    pub connections: usize,
    pub chunks: usize,
}

/// Sends `data` to the printer at `service` as `file_name`, a chunk at a
/// time in order (the printer refuses a chunk out of its place), all on one
/// connection kept open; tells `progress` the bytes sent and the total after
/// each; `cancel` stops it between chunks.
pub fn upload(
    service: SocketAddr,
    file_name: &str,
    data: &[u8],
    progress: &mut dyn FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Result<Sent, Error> {
    let started = Instant::now();
    let total = data.len() as u64;
    let total_text = total.to_string();
    let uuid = upload_id();
    let mut connection = Connection::new(service, CHUNK_TIMEOUT);
    let mut sent = Sent {
        elapsed: Duration::ZERO,
        writing: Duration::ZERO,
        waiting: Duration::ZERO,
        connections: 0,
        chunks: 0,
    };
    progress(0, total);
    // An empty file still goes, as one empty piece.
    let pieces: Vec<&[u8]> = if data.is_empty() {
        vec![data]
    } else {
        data.chunks(CHUNK_BYTES).collect()
    };
    let mut offset = 0u64;
    for piece in pieces {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let offset_text = offset.to_string();
        // No check: the printer's MD5 pass costs a reading of the whole file
        // and the file goes over TCP whole anyway.
        let fields = [
            Field {
                name: "S-File-MD5",
                value: "",
            },
            Field {
                name: "Check",
                value: "0",
            },
            Field {
                name: "Offset",
                value: &offset_text,
            },
            Field {
                name: "Uuid",
                value: &uuid,
            },
            Field {
                name: "TotalSize",
                value: &total_text,
            },
        ];
        let file = FilePart {
            field: "File",
            file_name,
            data: piece,
        };
        let answer = connection.post_multipart(UPLOAD_PATH, &fields, &file)?;
        sent.writing += answer.writing;
        sent.waiting += answer.waiting;
        sent.chunks += 1;
        let said = String::from_utf8_lossy(&answer.body).into_owned();
        let taken = answer.status == 200
            && serde_json::from_slice::<Value>(&answer.body)
                .ok()
                .and_then(|v| v.get("success").and_then(Value::as_bool))
                == Some(true);
        if !taken {
            return Err(Error::Upload(answer.status, said));
        }
        offset += piece.len() as u64;
        progress(offset, total);
    }
    sent.connections = connection.opened;
    sent.elapsed = started.elapsed();
    Ok(sent)
}

/// A WebSocket to the printer at `service`, each read bounded by what is
/// left of `deadline`.
fn open(service: SocketAddr, deadline: Instant) -> Result<WebSocket<TcpStream>, Error> {
    let left = deadline.saturating_duration_since(Instant::now());
    let stream = TcpStream::connect_timeout(&service, left.max(Duration::from_millis(1)))?;
    stream.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
    stream.set_write_timeout(Some(COMMAND_TIMEOUT))?;
    let url = format!("ws://{service}/websocket");
    let (socket, _) = tungstenite::client(url.as_str(), stream).map_err(|e| match e {
        tungstenite::HandshakeError::Failure(e) => Error::from(e),
        tungstenite::HandshakeError::Interrupted(_) => Error::Timeout,
    })?;
    Ok(socket)
}

/// Sends command `cmd` with `data` to the printer at `service`, then reads
/// the frames it sends until `wanted` makes something of one, or the time is
/// up. `wanted` sees every frame and the request's id.
fn command<T>(
    service: SocketAddr,
    mainboard_id: &str,
    cmd: u32,
    data: Value,
    mut wanted: impl FnMut(&Value, &str) -> Option<T>,
) -> Result<T, Error> {
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let mut socket = open(service, deadline)?;
    let request_id = format!("{:016x}{:016x}", random_u64(), random_u64());
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let request = json!({
        "Id": format!("{:016x}{:016x}", random_u64(), random_u64()),
        "Data": {
            "Cmd": cmd,
            "Data": data,
            "RequestID": request_id,
            "MainboardID": mainboard_id,
            "TimeStamp": stamp,
            "From": 0,
        },
        "Topic": format!("sdcp/request/{mainboard_id}"),
    });
    socket.send(Message::Text(request.to_string().into()))?;
    let result = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(Error::Timeout);
        }
        socket.get_ref().set_read_timeout(Some(left))?;
        let text = match socket.read() {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(_)) => {
                break Err(Error::Protocol("the printer closed the connection".into()));
            }
            Ok(_) => continue,
            Err(error) => break Err(error.into()),
        };
        // The heartbeat's "pong" and anything else not JSON is skipped.
        let Ok(frame) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(found) = wanted(&frame, &request_id) {
            break Ok(found);
        }
    };
    let _ = socket.close(None);
    let _ = socket.flush();
    result
}

/// The `Ack` of the answer to request `request_id`, when `frame` is it.
pub fn ack_of(frame: &Value, request_id: &str) -> Option<i64> {
    let data = answer_to(frame, request_id)?;
    data.get("Ack").and_then(Value::as_i64)
}

/// The `Data` of the answer to request `request_id`, when `frame` is it.
fn answer_to<'a>(frame: &'a Value, request_id: &str) -> Option<&'a Value> {
    let outer = frame.get("Data")?;
    (outer.get("RequestID").and_then(Value::as_str) == Some(request_id))
        .then(|| outer.get("Data"))
        .flatten()
}

/// Starts printing `file_name`, a file on the printer, from its first layer.
pub fn start_print(service: SocketAddr, mainboard_id: &str, file_name: &str) -> Result<(), Error> {
    let data = json!({ "Filename": file_name, "StartLayer": 0 });
    let ack = command(service, mainboard_id, 128, data, ack_of)?;
    match Refusal::from_ack(ack) {
        None => Ok(()),
        Some(why) => Err(Error::Refused(why)),
    }
}

/// What a printer answered when asked to turn its camera stream on or off
/// (command 386).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoAnswer {
    /// 0 done, 1 too many streams at once, 2 no camera, 3 something else.
    pub ack: i64,
    /// Where the stream is, when the printer says.
    pub url: Option<String>,
}

impl VideoAnswer {
    /// Where to read the stream from: what the printer said, or where these
    /// printers stream.
    pub fn stream_url(&self, ip: Ipv4Addr) -> String {
        self.url
            .clone()
            .unwrap_or_else(|| format!("rtsp://{ip}:{RTSP_PORT}/video"))
    }
}

/// Turns the printer's camera stream on or off.
pub fn video(service: SocketAddr, mainboard_id: &str, on: bool) -> Result<VideoAnswer, Error> {
    let data = json!({ "Enable": u8::from(on) });
    command(service, mainboard_id, 386, data, video_of)
}

/// The answer to a camera command, from the frame that answers `request_id`.
pub fn video_of(frame: &Value, request_id: &str) -> Option<VideoAnswer> {
    let data = answer_to(frame, request_id)?;
    let ack = data.get("Ack").and_then(Value::as_i64)?;
    let url = data
        .get("VideoUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|u| {
            if u.contains("://") {
                u.to_owned()
            } else {
                format!("rtsp://{u}")
            }
        });
    Some(VideoAnswer { ack, url })
}

/// The printer's status. It sends one on its status topic when asked
/// (command 0).
pub fn status(service: SocketAddr, mainboard_id: &str) -> Result<Status, Error> {
    command(service, mainboard_id, 0, json!({}), |frame, _| {
        status_of(frame)
    })
}

/// The status a status frame carries.
pub fn status_of(frame: &Value) -> Option<Status> {
    let topic = frame.get("Topic").and_then(Value::as_str).unwrap_or("");
    let status = frame
        .get("Status")
        .or_else(|| frame.get("Data").and_then(|d| d.get("Status")))?;
    if !topic.is_empty() && !topic.starts_with("sdcp/status/") {
        return None;
    }
    let current = status.get("CurrentStatus")?;
    let code = match current {
        Value::Array(codes) => codes.first().and_then(Value::as_i64).unwrap_or(0),
        other => other.as_i64()?,
    };
    let machine = Machine::of(code);
    let info = status.get("PrintInfo");
    let number = |key: &str| {
        info.and_then(|i| i.get(key))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    let layers = match (number("CurrentLayer"), number("TotalLayer")) {
        (Some(layer), Some(total)) if machine == Machine::Printing && total > 0 => {
            Some((layer, total))
        }
        _ => None,
    };
    let file = info
        .and_then(|i| i.get("Filename"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(str::to_owned);
    Some(Status {
        machine,
        layers,
        file,
    })
}
