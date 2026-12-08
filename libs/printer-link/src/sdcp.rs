/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! SDCP v3, the LAN protocol of ELEGOO's network resin printers (boards by
//! CBD), written from CBD's published specification "SDCP (Smart Device
//! Control Protocol) V3.0.0". Section names below are that document's.
//!
//! - Finding printers: the string `M99999` over UDP to port 3000; each board
//!   answers with a JSON description of itself ("Device Discovery
//!   Description").
//! - Commands: JSON frames over a WebSocket at `ws://<ip>:3030/websocket`,
//!   sent on the topic `sdcp/request/<MainboardID>`; the board answers on
//!   `sdcp/response/...` and reports its state on `sdcp/status/...`
//!   ("Connecting Device Description", "Topic", "Request Message").
//! - Files: a multipart POST of the file in packets to
//!   `http://<ip>:3030/uploadFile/upload` ("Mainboard HTTP Server Interface
//!   Definition").
//!
//! Every call blocks and opens its own connection: callers run them on a
//! worker, and a printer is asked something every few seconds at most.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use md5::{Digest, Md5};
use serde_json::{Value, json};
use tungstenite::Message;

use crate::http::{self, Field, FilePart};

/// The UDP port a board listens on for the discovery string.
pub const DISCOVERY_PORT: u16 = 3000;
/// The port of a board's WebSocket and of its HTTP file server.
pub const SERVICE_PORT: u16 = 3030;
/// What a client broadcasts to be answered by every board.
const DISCOVERY_PROBE: &[u8] = b"M99999";
/// The path of the board's WebSocket.
const WEBSOCKET_PATH: &str = "/websocket";
/// The path the file packets go to.
const UPLOAD_PATH: &str = "/uploadFile/upload";
/// How much of the file goes in one packet. The specification says a packet
/// is "1MB" (the Chinese text: at most 1 Mb a packet). A million bytes fits
/// under either reading of a megabyte; the packets carry their offset, so
/// their size is the client's to choose below that.
const PACKET_BYTES: usize = 1_000_000;
/// How long opening a connection to a board may take.
const CONNECT_WAIT: Duration = Duration::from_secs(5);
/// How long a board may take to answer a command.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// How long a board may take over one packet, both ways: it writes each one
/// to its storage, and checks the whole file against its MD5 after the last.
const PACKET_WAIT: Duration = Duration::from_secs(60);
/// How long to listen for discovery answers between looks at the clock.
const LISTEN_SLICE: Duration = Duration::from_millis(50);
/// "From" of every request: a PC program on the local network
/// ("SDCP_FROM_PC").
const FROM_PC: u8 = 0;
/// The longest name a file gets on the printer, in bytes, extension included.
const LONGEST_FILE_NAME: usize = 120;

/// A printer that answered on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printer {
    /// Where it is: its `MainboardIP`.
    pub ip: Ipv4Addr,
    /// The id of its board (`MainboardID`): what tells one printer from
    /// another when its address changes.
    pub mainboard_id: String,
    /// The name it was given (`Name`).
    pub name: String,
    /// Its model (`MachineName`).
    pub model: String,
    /// Its firmware's version (`FirmwareVersion`).
    pub firmware: String,
}

impl Printer {
    /// The address of its WebSocket and its file server.
    pub fn service(&self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(self.ip, SERVICE_PORT))
    }
}

/// What a printer is busy with: its `CurrentStatus` ("Machine Status
/// Description").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Machine {
    /// Doing nothing (0).
    Idle,
    /// Printing (1).
    Printing,
    /// Taking a file (2).
    Receiving,
    /// Running an exposure test (3).
    Testing,
    /// Checking its own devices (4).
    SelfCheck,
    /// A state the specification does not name.
    Other(i64),
}

impl Machine {
    /// The state of a `CurrentStatus` code.
    fn of_code(code: i64) -> Self {
        match code {
            0 => Self::Idle,
            1 => Self::Printing,
            2 => Self::Receiving,
            3 => Self::Testing,
            4 => Self::SelfCheck,
            other => Self::Other(other),
        }
    }

    /// The state a printer is in when `codes` all hold at once: what it is
    /// busy with before idle, printing before anything else.
    fn of_codes(codes: &[i64]) -> Self {
        if codes.is_empty() {
            return Self::Idle;
        }
        for code in [1, 2, 3, 4] {
            if codes.contains(&code) {
                return Self::of_code(code);
            }
        }
        codes
            .iter()
            .copied()
            .find(|&code| code != 0)
            .map_or(Self::Idle, Self::of_code)
    }
}

/// What a printer reported it is doing ("Status Information").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// What it is busy with.
    pub machine: Machine,
    /// The layer it is on and how many the print has, when it has a print.
    pub layers: Option<(u32, u32)>,
    /// The file it prints or printed last.
    pub file: Option<String>,
}

/// Why a printer refused to start a print: the `Ack` of "Start Printing
/// (Cmd: 128)".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// It is busy (1).
    Busy,
    /// It has no file of that name (2).
    NotFound,
    /// The file does not match its MD5 (3).
    Damaged,
    /// It could not read the file (4).
    Unreadable,
    /// The file is for another screen resolution (5).
    Resolution,
    /// It does not know the file's format (6).
    Format,
    /// The file is for another model (7).
    Model,
    /// A code the specification does not name.
    Other(i64),
}

impl Refusal {
    /// The refusal of a non-zero `Ack`.
    fn of_ack(ack: i64) -> Self {
        match ack {
            1 => Self::Busy,
            2 => Self::NotFound,
            3 => Self::Damaged,
            4 => Self::Unreadable,
            5 => Self::Resolution,
            6 => Self::Format,
            7 => Self::Model,
            other => Self::Other(other),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("the printer is busy"),
            Self::NotFound => f.write_str("the printer does not find the file"),
            Self::Damaged => f.write_str("the file does not match its MD5"),
            Self::Unreadable => f.write_str("the printer could not read the file"),
            Self::Resolution => f.write_str("the file is for another screen resolution"),
            Self::Format => f.write_str("the printer does not know the file's format"),
            Self::Model => f.write_str("the file is for another printer model"),
            Self::Other(code) => write!(f, "the printer refused (code {code})"),
        }
    }
}

/// Why talking to a printer failed.
#[derive(Debug)]
pub enum Error {
    /// The caller stopped it.
    Cancelled,
    /// The printer took too long to answer.
    Timeout,
    /// The printer could not be reached, or the connection broke.
    Unreachable(io::Error),
    /// The file server refused a packet: the HTTP status and what it said.
    Upload(u16, String),
    /// The printer answered something this does not read.
    Protocol(String),
    /// The printer refused to start the print.
    Refused(Refusal),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("stopped"),
            Self::Timeout => f.write_str("the printer did not answer in time"),
            Self::Unreachable(err) => write!(f, "the printer could not be reached: {err}"),
            Self::Upload(status, said) => {
                write!(f, "the printer refused the file (HTTP {status}): {said}")
            }
            Self::Protocol(what) => write!(f, "the printer answered something unexpected: {what}"),
            Self::Refused(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// A failed read or write, as a timeout when it is one.
    fn of_io(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Self::Timeout,
            _ => Self::Unreachable(err),
        }
    }
}

/// How a file went to a printer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// How long it took, from the first packet to the answer to the last.
    pub elapsed: Duration,
    /// How many packets it went in.
    pub chunks: usize,
    /// How many connections they went over.
    pub connections: usize,
    /// How long the packets took to go out, all together.
    pub writing: Duration,
    /// How long the printer took to answer them, all together.
    pub waiting: Duration,
}

/// The answer to "Enable/Disable Video Stream (Cmd: 386)".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoAnswer {
    /// 0 success, 1 too many streams already, 2 no camera, 3 unknown error.
    pub ack: i64,
    /// `VideoUrl`, as the printer wrote it, when it wrote one.
    pub url: Option<String>,
}

impl VideoAnswer {
    /// The RTSP address to read the stream at: the printer's `VideoUrl`,
    /// with `rtsp://` in front when it wrote the address without a scheme
    /// (the specification calls it "the RTSP protocol address"). `None` when
    /// it gave no address: nothing is guessed.
    pub fn stream_url(&self) -> Option<String> {
        let url = self.url.as_deref()?.trim();
        if url.is_empty() {
            None
        } else if url.contains("://") {
            Some(url.to_owned())
        } else {
            Some(format!("rtsp://{url}"))
        }
    }
}

/// Every printer that answers a broadcast on any of this machine's networks
/// within `wait`, each once.
pub fn discover(wait: Duration) -> Vec<Printer> {
    let mut sockets = Vec::new();
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    for interface in interfaces {
        let if_addrs::IfAddr::V4(v4) = interface.addr else {
            continue;
        };
        if v4.is_loopback() {
            continue;
        }
        // From each interface's own address to its own broadcast address: a
        // broadcast to 255.255.255.255 leaves by one interface only.
        let to = v4.broadcast.unwrap_or(Ipv4Addr::BROADCAST);
        if let Some(socket) = broadcast_socket(v4.ip) {
            sockets.push((
                socket,
                SocketAddr::V4(SocketAddrV4::new(to, DISCOVERY_PORT)),
            ));
        }
    }
    if sockets.is_empty()
        && let Some(socket) = broadcast_socket(Ipv4Addr::UNSPECIFIED)
    {
        let to = SocketAddrV4::new(Ipv4Addr::BROADCAST, DISCOVERY_PORT);
        sockets.push((socket, SocketAddr::V4(to)));
    }
    probe(&sockets, wait)
}

/// The printer at `ip`, if it answers the discovery string within `wait`:
/// for a printer on another network, or one a broadcast does not reach.
pub fn ask(ip: Ipv4Addr, wait: Duration) -> Option<Printer> {
    ask_at(SocketAddr::V4(SocketAddrV4::new(ip, DISCOVERY_PORT)), wait)
}

/// The printer answering the discovery string at `at`, if any does.
pub(crate) fn ask_at(at: SocketAddr, wait: Duration) -> Option<Printer> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe(&[(socket, at)], wait).into_iter().next()
}

/// A UDP socket on `ip` that may broadcast.
fn broadcast_socket(ip: Ipv4Addr) -> Option<UdpSocket> {
    let socket = UdpSocket::bind((ip, 0)).ok()?;
    socket.set_broadcast(true).ok()?;
    Some(socket)
}

/// Sends the discovery string from each socket to its target, and gathers
/// the answers that come to any of them within `wait`, a printer once.
pub(crate) fn probe(sockets: &[(UdpSocket, SocketAddr)], wait: Duration) -> Vec<Printer> {
    let mut found: Vec<Printer> = Vec::new();
    let mut listening = Vec::new();
    for (socket, to) in sockets {
        if socket.send_to(DISCOVERY_PROBE, to).is_ok()
            && socket.set_read_timeout(Some(LISTEN_SLICE)).is_ok()
        {
            listening.push(socket);
        }
    }
    if listening.is_empty() {
        return found;
    }
    let deadline = Instant::now() + wait;
    let mut buffer = [0u8; 4096];
    while Instant::now() < deadline {
        for socket in &listening {
            // Every answer waiting on this socket, then the next socket.
            while let Ok((len, from)) = socket.recv_from(&mut buffer) {
                let SocketAddr::V4(from) = from else {
                    continue;
                };
                let Ok(reply) = serde_json::from_slice::<Value>(&buffer[..len]) else {
                    continue;
                };
                if let Some(printer) = printer_of_reply(&reply, *from.ip())
                    && !found.iter().any(|p| p.mainboard_id == printer.mainboard_id)
                {
                    found.push(printer);
                }
            }
        }
    }
    found
}

/// The printer a discovery answer describes. Its address is its
/// `MainboardIP`; the address the answer came from when that is missing or
/// does not read. No `MainboardID`, no printer: it is what names it.
pub(crate) fn printer_of_reply(reply: &Value, from: Ipv4Addr) -> Option<Printer> {
    let data = reply.get("Data")?;
    let text = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let mainboard_id = text("MainboardID");
    if mainboard_id.is_empty() {
        return None;
    }
    Some(Printer {
        ip: text("MainboardIP").parse().unwrap_or(from),
        mainboard_id,
        name: text("Name"),
        model: text("MachineName"),
        firmware: text("FirmwareVersion"),
    })
}

/// A request frame of command `cmd` to the board `mainboard_id`, with
/// `request_id` to find its answer by ("Request Message").
pub(crate) fn request_frame(mainboard_id: &str, cmd: u32, data: Value, request_id: &str) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    json!({
        "Id": new_id(),
        "Data": {
            "Cmd": cmd,
            "Data": data,
            "RequestID": request_id,
            "MainboardID": mainboard_id,
            "TimeStamp": now,
            "From": FROM_PC,
        },
        "Topic": format!("sdcp/request/{mainboard_id}"),
    })
}

/// A fresh 32-digit hexadecimal id, as the specification's ids look.
fn new_id() -> String {
    format!("{:016x}{:016x}", http::random_u64(), http::random_u64())
}

/// The `Data` of the board's answer to the request `request_id`, when
/// `frame` is that answer.
fn answer_data<'a>(frame: &'a Value, request_id: &str) -> Option<&'a Value> {
    let data = frame.get("Data")?;
    if data.get("RequestID").and_then(Value::as_str) != Some(request_id) {
        return None;
    }
    data.get("Data")
}

/// The `Ack` of the board's answer to `request_id`, when `frame` is that
/// answer.
pub(crate) fn ack_of(frame: &Value, request_id: &str) -> Option<i64> {
    answer_data(frame, request_id)?
        .get("Ack")
        .and_then(Value::as_i64)
}

/// The answer to the camera request `request_id`, when `frame` is it.
pub fn video_of(frame: &Value, request_id: &str) -> Option<VideoAnswer> {
    let data = answer_data(frame, request_id)?;
    let ack = data.get("Ack").and_then(Value::as_i64)?;
    let url = data
        .get("VideoUrl")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .map(str::to_owned);
    Some(VideoAnswer { ack, url })
}

/// The status a status frame ("Status Information") reports.
pub(crate) fn status_of(frame: &Value) -> Option<Status> {
    let topic = frame.get("Topic").and_then(Value::as_str)?;
    if !topic.starts_with("sdcp/status/") {
        return None;
    }
    let status = frame.get("Status")?;
    // A list of codes; a board that writes the one code it is in is read the
    // same.
    let codes: Vec<i64> = match status.get("CurrentStatus") {
        Some(Value::Array(codes)) => codes.iter().filter_map(Value::as_i64).collect(),
        Some(code) => code.as_i64().into_iter().collect(),
        None => Vec::new(),
    };
    let info = status.get("PrintInfo");
    let number = |key: &str| {
        info.and_then(|info| info.get(key))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    let layers = match (number("CurrentLayer"), number("TotalLayer")) {
        (Some(layer), Some(layers)) if layers > 0 => Some((layer, layers)),
        _ => None,
    };
    let file = info
        .and_then(|info| info.get("Filename"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    Some(Status {
        machine: Machine::of_codes(&codes),
        layers,
        file,
    })
}

/// Sends command `cmd` with `data` to the board at `service` and reads the
/// frames it sends back until `wanted` finds what it waits for in one.
fn command<T>(
    service: SocketAddr,
    mainboard_id: &str,
    cmd: u32,
    data: Value,
    mut wanted: impl FnMut(&Value, &str) -> Option<T>,
) -> Result<T, Error> {
    let stream = TcpStream::connect_timeout(&service, CONNECT_WAIT).map_err(Error::of_io)?;
    stream.set_nodelay(true).map_err(Error::of_io)?;
    stream
        .set_read_timeout(Some(ANSWER_WAIT))
        .map_err(Error::of_io)?;
    stream
        .set_write_timeout(Some(ANSWER_WAIT))
        .map_err(Error::of_io)?;
    let url = format!("ws://{service}{WEBSOCKET_PATH}");
    let (mut socket, _) = tungstenite::client(url.as_str(), stream).map_err(|err| match err {
        tungstenite::HandshakeError::Failure(tungstenite::Error::Io(io)) => Error::of_io(io),
        other => Error::Protocol(format!("the WebSocket did not open: {other}")),
    })?;
    let request_id = new_id();
    let request = request_frame(mainboard_id, cmd, data, &request_id);
    socket
        .send(Message::text(request.to_string()))
        .map_err(ws_error)?;
    let deadline = Instant::now() + ANSWER_WAIT;
    let found = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(Error::Timeout);
        }
        let _ = socket.get_ref().set_read_timeout(Some(left));
        match socket.read() {
            Ok(Message::Text(text)) => {
                // Heartbeats and anything else that is not JSON pass by.
                if let Ok(frame) = serde_json::from_str::<Value>(text.as_str())
                    && let Some(found) = wanted(&frame, &request_id)
                {
                    break Ok(found);
                }
            }
            Ok(Message::Close(_)) => {
                break Err(Error::Protocol(
                    "the printer closed the connection before it answered".into(),
                ));
            }
            Ok(_) => {}
            Err(err) => break Err(ws_error(err)),
        }
    };
    // Best effort: the board drops a connection that goes quiet anyway.
    let _ = socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(200)));
    let _ = socket.close(None);
    let _ = socket.flush();
    found
}

/// A WebSocket failure as an [`Error`].
fn ws_error(err: tungstenite::Error) -> Error {
    match err {
        tungstenite::Error::Io(io) => Error::of_io(io),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            Error::Protocol("the printer closed the connection before it answered".into())
        }
        other => Error::Protocol(other.to_string()),
    }
}

/// What the printer at `service` is doing: "Request for status refresh
/// message (Cmd: 0)" makes the board report its status, which is read.
pub fn status(service: SocketAddr, mainboard_id: &str) -> Result<Status, Error> {
    command(
        service,
        mainboard_id,
        0,
        json!({}),
        |frame, request_id| match ack_of(frame, request_id) {
            Some(ack) if ack != 0 => Some(Err(Error::Protocol(format!(
                "the printer refused to report its status (code {ack})"
            )))),
            _ => status_of(frame).map(Ok),
        },
    )?
}

/// Starts printing `file_name`, already on the printer, from its first
/// layer ("Start Printing (Cmd: 128)").
pub fn start_print(service: SocketAddr, mainboard_id: &str, file_name: &str) -> Result<(), Error> {
    let data = json!({ "Filename": file_name, "StartLayer": 0 });
    let ack = command(service, mainboard_id, 128, data, |frame, request_id| {
        ack_of(frame, request_id)
    })?;
    match ack {
        0 => Ok(()),
        ack => Err(Error::Refused(Refusal::of_ack(ack))),
    }
}

/// Turns the camera's stream on (`enable`) or off ("Enable/Disable Video
/// Stream (Cmd: 386)"). The `Ack` is the caller's to read: a stream the
/// printer cannot give is an answer, not a failure.
pub fn video(service: SocketAddr, mainboard_id: &str, enable: bool) -> Result<VideoAnswer, Error> {
    let data = json!({ "Enable": u8::from(enable) });
    command(service, mainboard_id, 386, data, |frame, request_id| {
        video_of(frame, request_id)
    })
}

/// The hexadecimal MD5 of `data`, as `S-File-MD5` carries it.
pub(crate) fn md5_hex(data: &[u8]) -> String {
    Md5::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Sends `data` to the printer at `service` as `file_name`, in packets
/// ("Send File Interface"). `progress` hears the bytes sent and the total
/// before the first packet and after each; `cancel` stops it between
/// packets.
///
/// `Check` is `1`: the board checks the whole file against the MD5 sent
/// with every packet, so a file that came damaged is caught on the printer
/// (it refuses to print it, `Ack` 3) instead of printed. The MD5 is the
/// file's real one, which makes the check worth having.
///
/// A send stopped half way leaves the board with a partial transfer: it has
/// a command to end one ("Terminate File Transfer (Cmd: 255)"), but it
/// needs the board's id, which a send is not given.
pub fn upload(
    service: SocketAddr,
    file_name: &str,
    data: &[u8],
    progress: &mut dyn FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Result<Sent, Error> {
    let total = data.len() as u64;
    let md5 = md5_hex(data);
    let uuid = new_id();
    let total_text = total.to_string();
    let mut connection = http::Connection::new(service, PACKET_WAIT);
    let start = Instant::now();
    let mut sent = Sent {
        elapsed: Duration::ZERO,
        chunks: 0,
        connections: 0,
        writing: Duration::ZERO,
        waiting: Duration::ZERO,
    };
    progress(0, total);
    // An empty file is still one (empty) packet: the board learns of it.
    let mut packets: Vec<&[u8]> = data.chunks(PACKET_BYTES).collect();
    if packets.is_empty() {
        packets.push(&[]);
    }
    let mut offset = 0u64;
    for packet in packets {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let offset_text = offset.to_string();
        let fields = [
            Field {
                name: "S-File-MD5",
                value: &md5,
            },
            Field {
                name: "Check",
                value: "1",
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
            data: packet,
        };
        let response = connection
            .post_multipart(UPLOAD_PATH, &fields, &file)
            .map_err(Error::of_io)?;
        sent.writing += response.writing;
        sent.waiting += response.waiting;
        sent.chunks += 1;
        check_packet_answer(response.status, &response.body)?;
        offset += packet.len() as u64;
        progress(offset, total);
    }
    sent.elapsed = start.elapsed();
    sent.connections = connection.opened;
    Ok(sent)
}

/// Whether the file server took a packet: an HTTP success whose JSON says
/// `"success": true`. A refusal carries what the server said: its error
/// codes (-1 offset below 0, -2 offset not the file's, -3 file not opened,
/// -4 unknown) and its field messages.
pub(crate) fn check_packet_answer(status: u16, body: &[u8]) -> Result<(), Error> {
    let text = String::from_utf8_lossy(body);
    let parsed = serde_json::from_slice::<Value>(body).ok();
    if !(200..300).contains(&status) {
        let said = parsed
            .as_ref()
            .map(packet_messages)
            .filter(|said| !said.is_empty())
            .unwrap_or_else(|| text.trim().to_owned());
        return Err(Error::Upload(status, said));
    }
    let Some(answer) = parsed else {
        return Err(Error::Protocol(format!(
            "the file server's answer is not JSON: {}",
            text.trim()
        )));
    };
    match answer.get("success").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        Some(false) => Err(Error::Upload(status, packet_messages(&answer))),
        None => Err(Error::Protocol(format!(
            "the file server's answer has no \"success\": {}",
            text.trim()
        ))),
    }
}

/// What a file server's answer says went wrong, as one line.
fn packet_messages(answer: &Value) -> String {
    let mut said: Vec<String> = Vec::new();
    if let Some(messages) = answer.get("messages").and_then(Value::as_array) {
        for message in messages {
            let field = message
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let what = match message.get("message") {
                Some(Value::String(text)) => text.clone(),
                Some(other) if !other.is_null() => other.to_string(),
                _ => continue,
            };
            if field == "common_field" {
                said.push(match what.as_str() {
                    "-1" => "the offset is below 0 (-1)".to_owned(),
                    "-2" => "the offset is not where the file is (-2)".to_owned(),
                    "-3" => "the file could not be opened (-3)".to_owned(),
                    "-4" => "unknown error (-4)".to_owned(),
                    code => format!("error {code}"),
                });
            } else if field.is_empty() {
                said.push(what);
            } else {
                said.push(format!("{field}: {what}"));
            }
        }
    }
    if said.is_empty()
        && let Some(code) = answer.get("code").and_then(Value::as_str)
    {
        said.push(format!("code {code}"));
    }
    said.join("; ")
}

/// `name` made safe to store on the printer and to show on its screen:
///
/// - only ASCII letters, digits, `.`, `_` and `-` stay; every other
///   character (spaces, accents, slashes, quotes, anything a board's file
///   system or its screen's font may not take) becomes one `_`;
/// - no leading dots, so the file is never hidden;
/// - at most 120 bytes, cut from the stem so the extension stays;
/// - nothing left of the stem gives `print`.
pub fn printer_file_name(name: &str) -> String {
    let safe: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_start_matches('.');
    // The extension: after the last dot, when that dot is not the first
    // character.
    let (stem, extension) = match safe.rfind('.') {
        Some(at) if at > 0 => (&safe[..at], &safe[at..]),
        _ => (safe, ""),
    };
    let extension = if extension.len() >= LONGEST_FILE_NAME {
        ""
    } else {
        extension
    };
    let room = LONGEST_FILE_NAME - extension.len();
    // Every character is ASCII now: any byte is a boundary.
    let stem = &stem[..stem.len().min(room)];
    let stem = if stem.trim_matches(['.', '_']).is_empty() {
        "print"
    } else {
        stem
    };
    format!("{stem}{extension}")
}
