/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! The SDCP client against a printer played on this machine: a UDP
//! responder for discovery, a WebSocket for commands and an HTTP server for
//! file packets, each on a port of its own on localhost.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tungstenite::Message;
use tungstenite::handshake::server::{Request, Response};

use crate::sdcp::*;

/// A board's discovery answer.
fn hello(id: &str, ip: &str, name: &str) -> Vec<u8> {
    json!({
        "Id": "0123456789abcdef0123456789abcdef",
        "Data": {
            "Name": name,
            "MachineName": "ELEGOO Saturn 4 Ultra",
            "BrandName": "ELEGOO",
            "MainboardIP": ip,
            "MainboardID": id,
            "ProtocolVersion": "V3.0.0",
            "FirmwareVersion": "V1.4.2"
        }
    })
    .to_string()
    .into_bytes()
}

/// A UDP responder that answers each `M99999` with every one of `replies`.
fn udp_board(replies: Vec<Vec<u8>>) -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    thread::spawn(move || {
        let mut buffer = [0u8; 64];
        while let Ok((len, from)) = socket.recv_from(&mut buffer) {
            if &buffer[..len] == b"M99999" {
                for reply in &replies {
                    socket.send_to(reply, from).unwrap();
                }
            }
        }
    });
    addr
}

fn local_socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

#[test]
fn a_broadcast_finds_each_board_once_and_passes_over_noise() {
    let first = udp_board(vec![
        hello("board-a", "192.168.7.20", "Left"),
        b"not json at all".to_vec(),
        json!({ "Data": { "Name": "no id" } })
            .to_string()
            .into_bytes(),
        hello("board-a", "192.168.7.20", "Left"),
    ]);
    let second = udp_board(vec![hello("board-b", "192.168.7.21", "Right")]);
    let found = probe(
        &[(local_socket(), first), (local_socket(), second)],
        Duration::from_millis(400),
    );
    let mut ids: Vec<&str> = found.iter().map(|p| p.mainboard_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["board-a", "board-b"]);
    let left = found.iter().find(|p| p.mainboard_id == "board-a").unwrap();
    assert_eq!(
        *left,
        Printer {
            ip: Ipv4Addr::new(192, 168, 7, 20),
            mainboard_id: "board-a".into(),
            name: "Left".into(),
            model: "ELEGOO Saturn 4 Ultra".into(),
            firmware: "V1.4.2".into(),
        }
    );
    assert_eq!(
        left.service(),
        "192.168.7.20:3030".parse::<SocketAddr>().unwrap()
    );
}

#[test]
fn one_address_asked_answers_with_its_board() {
    let board = udp_board(vec![hello("board-c", "10.1.2.3", "Bench")]);
    let printer = ask_at(board, Duration::from_millis(400)).expect("it answers");
    assert_eq!(printer.mainboard_id, "board-c");
    assert_eq!(printer.ip, Ipv4Addr::new(10, 1, 2, 3));

    // A board that leaves its address out is where its answer came from.
    let quiet_about_ip = udp_board(vec![
        json!({ "Data": { "MainboardID": "board-d", "Name": "Shelf" } })
            .to_string()
            .into_bytes(),
    ]);
    let printer = ask_at(quiet_about_ip, Duration::from_millis(400)).expect("it answers");
    assert_eq!(printer.ip, Ipv4Addr::LOCALHOST);
    assert_eq!(printer.model, "");
}

#[test]
fn an_address_where_nothing_answers_gives_no_printer() {
    // Bound, so the datagram is not refused, but never answered.
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = silent.local_addr().unwrap();
    assert_eq!(ask_at(at, Duration::from_millis(200)), None);
}

/// One file packet as the server saw it: its text fields and its file.
#[derive(Debug, Clone)]
struct Packet {
    fields: HashMap<String, String>,
    file_name: String,
    data: Vec<u8>,
    path: String,
}

/// An HTTP server that keeps its connections open, records every packet
/// and answers each with `answer(index)`: a status and a body.
fn http_board(
    answer: impl Fn(usize) -> (u16, String) + Send + Sync + 'static,
) -> (SocketAddr, Arc<Mutex<Vec<Packet>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let packets = Arc::new(Mutex::new(Vec::new()));
    let keep = packets.clone();
    let answer = Arc::new(answer);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let (keep, answer) = (keep.clone(), answer.clone());
            thread::spawn(move || serve_http(stream, &keep, &*answer));
        }
    });
    (addr, packets)
}

fn serve_http(
    mut stream: TcpStream,
    packets: &Mutex<Vec<Packet>>,
    answer: &(dyn Fn(usize) -> (u16, String) + Send + Sync),
) {
    let mut pending = Vec::new();
    let mut buffer = [0u8; 65536];
    loop {
        // The head.
        let split = loop {
            if let Some(at) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                break at;
            }
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(n) => pending.extend_from_slice(&buffer[..n]),
            }
        };
        let head = String::from_utf8_lossy(&pending[..split]).to_string();
        let mut lines = head.split("\r\n");
        let path = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default()
            .to_owned();
        let mut length = 0;
        let mut boundary = String::new();
        for line in lines {
            let lower = line.to_ascii_lowercase();
            if let Some(n) = lower.strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
            if lower.starts_with("content-type:")
                && let Some(at) = line.find("boundary=")
            {
                boundary = line[at + "boundary=".len()..].trim().to_owned();
            }
        }
        pending.drain(..split + 4);
        while pending.len() < length {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(n) => pending.extend_from_slice(&buffer[..n]),
            }
        }
        let body: Vec<u8> = pending.drain(..length).collect();
        let mut packet = multipart(&body, &boundary);
        packet.path = path;
        let index = {
            let mut packets = packets.lock().unwrap();
            packets.push(packet);
            packets.len() - 1
        };
        let (status, text) = answer(index);
        let reply = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        );
        if stream.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

/// The parts of a multipart body.
fn multipart(body: &[u8], boundary: &str) -> Packet {
    let marker = format!("--{boundary}");
    let mut packet = Packet {
        fields: HashMap::new(),
        file_name: String::new(),
        data: Vec::new(),
        path: String::new(),
    };
    let mut starts = Vec::new();
    let mut at = 0;
    while let Some(found) = body[at..]
        .windows(marker.len())
        .position(|w| w == marker.as_bytes())
    {
        starts.push(at + found);
        at += found + marker.len();
    }
    for pair in starts.windows(2) {
        let part = &body[pair[0] + marker.len() + 2..pair[1] - 2];
        let split = part.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let headers = String::from_utf8_lossy(&part[..split]).to_string();
        let content = &part[split + 4..];
        let quoted = |key: &str| {
            let start = headers.find(&format!("{key}=\""))? + key.len() + 2;
            let end = headers[start..].find('"')? + start;
            Some(headers[start..end].to_owned())
        };
        let name = quoted("name").unwrap();
        if let Some(file_name) = quoted("filename") {
            assert_eq!(name, "File");
            packet.file_name = file_name;
            packet.data = content.to_vec();
        } else {
            packet
                .fields
                .insert(name, String::from_utf8_lossy(content).to_string());
        }
    }
    packet
}

fn accepted() -> (u16, String) {
    (
        200,
        json!({ "code": "000000", "messages": null, "data": {}, "success": true }).to_string(),
    )
}

/// Bytes that are not all alike, so a packet out of place shows.
fn sample_file(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

#[test]
fn the_md5_sent_is_the_files_own() {
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
}

#[test]
fn a_large_file_goes_in_numbered_packets_that_rebuild_it() {
    let (addr, packets) = http_board(|_| accepted());
    let data = sample_file(2_500_000);
    let mut heard = Vec::new();
    let sent = upload(
        addr,
        "Bracket v2.goo",
        &data,
        &mut |at, of| heard.push((at, of)),
        &AtomicBool::new(false),
    )
    .expect("the board takes every packet");
    assert_eq!(sent.chunks, 3);
    assert_eq!(sent.connections, 1, "one connection kept for all");
    let total = data.len() as u64;
    assert_eq!(
        heard,
        [
            (0, total),
            (1_000_000, total),
            (2_000_000, total),
            (total, total)
        ]
    );

    let packets = packets.lock().unwrap().clone();
    assert_eq!(packets.len(), 3);
    let mut rebuilt = vec![0u8; data.len()];
    for packet in &packets {
        assert_eq!(packet.path, "/uploadFile/upload");
        assert_eq!(packet.file_name, "Bracket v2.goo");
        assert_eq!(packet.fields["S-File-MD5"], md5_hex(&data));
        assert_eq!(packet.fields["Check"], "0");
        assert_eq!(packet.fields["TotalSize"], total.to_string());
        assert_eq!(packet.fields["Uuid"], packets[0].fields["Uuid"]);
        assert_eq!(packet.fields["Uuid"].len(), 32);
        let offset: usize = packet.fields["Offset"].parse().unwrap();
        rebuilt[offset..offset + packet.data.len()].copy_from_slice(&packet.data);
    }
    let offsets: Vec<&str> = packets
        .iter()
        .map(|p| p.fields["Offset"].as_str())
        .collect();
    assert_eq!(offsets, ["0", "1000000", "2000000"]);
    assert_eq!(rebuilt, data);
}

#[test]
fn a_send_stopped_after_its_first_packet_sends_no_more() {
    let (addr, packets) = http_board(|_| accepted());
    let data = sample_file(3_200_000);
    let stop = AtomicBool::new(false);
    let result = upload(
        addr,
        "long.ctb",
        &data,
        &mut |at, _| {
            if at > 0 {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        },
        &stop,
    );
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert_eq!(packets.lock().unwrap().len(), 1);

    // Stopped before it starts: nothing goes.
    let (addr, packets) = http_board(|_| accepted());
    let result = upload(addr, "a.goo", &data, &mut |_, _| {}, &AtomicBool::new(true));
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(packets.lock().unwrap().is_empty());
}

#[test]
fn a_packet_the_board_turns_down_says_what_it_said() {
    let (addr, packets) = http_board(|index| {
        if index == 0 {
            accepted()
        } else {
            (
                200,
                json!({
                    "code": "111111",
                    "messages": [
                        { "field": "common_field", "message": -2 },
                        { "field": "filename", "message": "Cannot be empty" }
                    ],
                    "data": null,
                    "success": false
                })
                .to_string(),
            )
        }
    });
    let data = sample_file(1_500_000);
    let err = upload(
        addr,
        "x.goo",
        &data,
        &mut |_, _| {},
        &AtomicBool::new(false),
    )
    .unwrap_err();
    let Error::Upload(200, said) = &err else {
        panic!("{err:?}");
    };
    assert!(said.contains("(-2)"), "{said}");
    assert!(said.contains("filename: Cannot be empty"), "{said}");
    assert_eq!(packets.lock().unwrap().len(), 2);

    let (addr, _) = http_board(|_| (507, "storage full".to_owned()));
    let err = upload(
        addr,
        "y.goo",
        b"abc",
        &mut |_, _| {},
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Upload(507, said) if said == "storage full"),
        "{err:?}"
    );

    let (addr, _) = http_board(|_| (200, "<html>ok</html>".to_owned()));
    let err = upload(
        addr,
        "z.goo",
        b"abc",
        &mut |_, _| {},
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Protocol(_)), "{err:?}");
}

#[test]
fn a_file_server_that_is_not_there_is_unreachable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = upload(
        addr,
        "a.goo",
        b"abc",
        &mut |_, _| {},
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "{err:?}");
}

/// What a WebSocket board saw: the path it was asked on and each request.
#[derive(Debug, Default)]
struct Asked {
    paths: Vec<String>,
    requests: Vec<Value>,
}

/// A board's WebSocket that answers each request with the text frames
/// `reply` gives for it, then waits for the client to go.
fn ws_board(
    reply: impl Fn(&Value) -> Vec<String> + Send + Sync + 'static,
) -> (SocketAddr, Arc<Mutex<Asked>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let asked = Arc::new(Mutex::new(Asked::default()));
    let keep = asked.clone();
    let reply = Arc::new(reply);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let (keep, reply) = (keep.clone(), reply.clone());
            thread::spawn(move || {
                let path_keep = keep.clone();
                // The callback's shape is tungstenite's: its error is an HTTP response.
                #[allow(clippy::result_large_err)]
                let callback = move |request: &Request, response: Response| {
                    path_keep
                        .lock()
                        .unwrap()
                        .paths
                        .push(request.uri().path().to_owned());
                    Ok(response)
                };
                let Ok(mut socket) = tungstenite::accept_hdr(stream, callback) else {
                    return;
                };
                loop {
                    let message = match socket.read() {
                        Ok(message) => message,
                        Err(_) => return,
                    };
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(text.as_str()).unwrap();
                    keep.lock().unwrap().requests.push(request.clone());
                    for frame in reply(&request) {
                        if socket.send(Message::text(frame)).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (addr, asked)
}

/// The board's answer to `request`, with `data` in it.
fn answer_to(request: &Value, data: Value) -> String {
    json!({
        "Id": "0123456789abcdef0123456789abcdef",
        "Data": {
            "Cmd": request["Data"]["Cmd"],
            "Data": data,
            "RequestID": request["Data"]["RequestID"],
            "MainboardID": "board-e",
            "TimeStamp": 1_765_000_000
        },
        "Topic": "sdcp/response/board-e"
    })
    .to_string()
}

#[test]
fn starting_a_print_names_the_file_and_reads_every_refusal() {
    let (addr, asked) = ws_board(|request| {
        let ack = request["Data"]["Data"]["Filename"]
            .as_str()
            .and_then(|name| name.strip_prefix("ack"))
            .and_then(|code| code.parse::<i64>().ok())
            .unwrap_or(0);
        // Things that are not the answer come first and are passed over.
        let mut elsewhere = request.clone();
        elsewhere["Data"]["RequestID"] = json!("someone-else");
        vec![
            "pong".to_owned(),
            answer_to(&elsewhere, json!({ "Ack": 1 })),
            answer_to(request, json!({ "Ack": ack })),
        ]
    });
    start_print(addr, "board-e", "ack0").expect("it starts");
    let cases = [
        (1, Refusal::Busy),
        (2, Refusal::NotFound),
        (3, Refusal::Damaged),
        (4, Refusal::Unreadable),
        (5, Refusal::Resolution),
        (6, Refusal::Format),
        (7, Refusal::Model),
        (42, Refusal::Other(42)),
    ];
    for (ack, refusal) in cases {
        let err = start_print(addr, "board-e", &format!("ack{ack}")).unwrap_err();
        assert!(
            matches!(err, Error::Refused(got) if got == refusal),
            "ack {ack}: {err:?}"
        );
    }

    let asked = asked.lock().unwrap();
    assert!(asked.paths.iter().all(|path| path == "/websocket"));
    let first = &asked.requests[0];
    assert_eq!(first["Topic"], "sdcp/request/board-e");
    assert_eq!(first["Data"]["Cmd"], 128);
    assert_eq!(first["Data"]["MainboardID"], "board-e");
    assert_eq!(first["Data"]["From"], 0);
    assert_eq!(first["Data"]["Data"]["Filename"], "ack0");
    assert_eq!(first["Data"]["Data"]["StartLayer"], 0);
    assert!(first["Data"]["TimeStamp"].as_u64().unwrap() > 1_700_000_000);
    assert_ne!(
        asked.requests[0]["Data"]["RequestID"], asked.requests[1]["Data"]["RequestID"],
        "each request its own id"
    );
}

#[test]
fn a_board_that_hangs_up_before_answering_is_a_protocol_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        let _ = socket.read();
        let _ = socket.close(None);
        let _ = socket.flush();
        thread::sleep(Duration::from_millis(500));
    });
    let err = start_print(addr, "board-e", "a.goo").unwrap_err();
    assert!(matches!(err, Error::Protocol(_)), "{err:?}");
}

#[test]
fn nothing_listening_for_commands_is_unreachable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = status(addr, "board-e").unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "{err:?}");
}

#[test]
fn the_status_is_the_report_that_follows_a_refresh() {
    let (addr, asked) = ws_board(|request| {
        vec![
            answer_to(request, json!({ "Ack": 0 })),
            json!({
                "Status": {
                    "CurrentStatus": [1],
                    "PreviousStatus": 0,
                    "PrintInfo": {
                        "Status": 3,
                        "CurrentLayer": 120,
                        "TotalLayer": 1463,
                        "Filename": "mini.goo",
                        "ErrorNumber": 0,
                        "TaskId": "t"
                    }
                },
                "MainboardID": "board-e",
                "TimeStamp": 1_765_000_000,
                "Topic": "sdcp/status/board-e"
            })
            .to_string(),
        ]
    });
    let got = status(addr, "board-e").expect("it reports");
    assert_eq!(
        got,
        Status {
            machine: Machine::Printing,
            layers: Some((120, 1463)),
            file: Some("mini.goo".into()),
        }
    );
    let asked = asked.lock().unwrap();
    assert_eq!(asked.requests[0]["Data"]["Cmd"], 0);
    assert_eq!(asked.requests[0]["Data"]["Data"], json!({}));
}

#[test]
fn a_status_refresh_the_board_refuses_is_said() {
    let (addr, _) = ws_board(|request| vec![answer_to(request, json!({ "Ack": 9 }))]);
    let err = status(addr, "board-e").unwrap_err();
    assert!(
        matches!(&err, Error::Protocol(what) if what.contains('9')),
        "{err:?}"
    );
}

#[test]
fn status_reports_read_each_machine_state() {
    let frame = |codes: Value, info: Value| {
        json!({
            "Status": { "CurrentStatus": codes, "PrintInfo": info },
            "Topic": "sdcp/status/b"
        })
    };
    let idle = status_of(&frame(
        json!([0]),
        json!({ "TotalLayer": 0, "Filename": "" }),
    ));
    assert_eq!(
        idle,
        Some(Status {
            machine: Machine::Idle,
            layers: None,
            file: None
        })
    );
    for (codes, machine) in [
        (json!([]), Machine::Idle),
        (json!([2]), Machine::Receiving),
        (json!([0, 3]), Machine::Testing),
        (json!([4]), Machine::SelfCheck),
        (json!([2, 1]), Machine::Printing),
        (json!([7]), Machine::Other(7)),
        (json!(1), Machine::Printing),
    ] {
        assert_eq!(
            status_of(&frame(codes.clone(), json!({}))).unwrap().machine,
            machine,
            "{codes}"
        );
    }
    // Another topic is not a status report.
    assert_eq!(
        status_of(&json!({ "Status": {}, "Topic": "sdcp/attributes/b" })),
        None
    );
}

#[test]
fn the_camera_turns_on_and_hands_back_the_address_it_was_given() {
    let (addr, asked) = ws_board(|request| {
        let on = request["Data"]["Data"]["Enable"] == 1;
        vec![answer_to(
            request,
            if on {
                json!({ "Ack": 0, "VideoUrl": "rtsp://192.168.7.20:554/live" })
            } else {
                json!({ "Ack": 0 })
            },
        )]
    });
    let on = video(addr, "board-e", true).unwrap();
    assert_eq!(
        on,
        VideoAnswer {
            ack: 0,
            url: Some("rtsp://192.168.7.20:554/live".into())
        }
    );
    assert_eq!(
        on.stream_url().as_deref(),
        Some("rtsp://192.168.7.20:554/live")
    );
    let off = video(addr, "board-e", false).unwrap();
    assert_eq!(off, VideoAnswer { ack: 0, url: None });
    assert_eq!(off.stream_url(), None, "no address is made up");

    let asked = asked.lock().unwrap();
    assert_eq!(asked.requests[0]["Data"]["Cmd"], 386);
    assert_eq!(asked.requests[0]["Data"]["Data"]["Enable"], 1);
    assert_eq!(asked.requests[1]["Data"]["Data"]["Enable"], 0);
}

#[test]
fn a_camera_refusal_is_its_ack() {
    let (addr, _) = ws_board(|request| vec![answer_to(request, json!({ "Ack": 2 }))]);
    assert_eq!(
        video(addr, "board-e", true).unwrap(),
        VideoAnswer { ack: 2, url: None }
    );
}

#[test]
fn a_stream_address_without_a_scheme_is_read_as_rtsp() {
    let answer = VideoAnswer {
        ack: 0,
        url: Some("10.0.0.9:554/cam".into()),
    };
    assert_eq!(
        answer.stream_url().as_deref(),
        Some("rtsp://10.0.0.9:554/cam")
    );
    let blank = VideoAnswer {
        ack: 0,
        url: Some("  ".into()),
    };
    assert_eq!(blank.stream_url(), None);
}

#[test]
fn a_camera_answer_is_read_only_for_its_own_request() {
    let frame = json!({
        "Data": { "RequestID": "mine", "Data": { "Ack": 1, "VideoUrl": "" } }
    });
    assert_eq!(video_of(&frame, "theirs"), None);
    assert_eq!(
        video_of(&frame, "mine"),
        Some(VideoAnswer { ack: 1, url: None })
    );
    assert_eq!(
        video_of(
            &json!({ "Data": { "RequestID": "mine", "Data": {} } }),
            "mine"
        ),
        None,
        "an answer with no Ack is not read"
    );
}

#[test]
fn file_names_are_made_safe_for_the_printer() {
    assert_eq!(printer_file_name("Dental 3.goo"), "Dental_3.goo");
    assert_eq!(printer_file_name("Dragón.ctb"), "Drag_n.ctb");
    assert_eq!(
        printer_file_name("  part-2_final.goo  "),
        "part-2_final.goo"
    );
    assert_eq!(printer_file_name("../../etc/x.ctb"), "_.._etc_x.ctb");
    assert_eq!(printer_file_name(".hidden.goo"), "hidden.goo");
    assert_eq!(printer_file_name("a\"b:c*d?.goo"), "a_b_c_d_.goo");
    assert_eq!(printer_file_name(".goo"), "goo");
    assert_eq!(printer_file_name("日本.goo"), "print.goo");
    assert_eq!(printer_file_name(""), "print");
    let long = printer_file_name(&format!("{}.goo", "x".repeat(300)));
    assert_eq!(long.len(), 120);
    assert!(long.ends_with("x.goo"));
}
