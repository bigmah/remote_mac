//! The same bytes from Rust and from Swift.
//!
//! Everything either app puts on the wire is written here from fixed inputs — every control
//! message, the greeting, the session's keys, sealed frames, a video frame cut into datagrams —
//! and compared with the files in `tests/fixtures/`: `rust/` is what this code writes, `swift/`
//! what the Swift app writes from the same inputs
//! (`Packages/RemoteMacKit/Tests/FixtureTests`, which does the same from its side). A difference
//! in either is a change to the wire format.
//!
//! To write `rust/` afresh after changing the format on purpose:
//!
//! ```sh
//! RM_WRITE_FIXTURES=1 cargo test -p remotemac-core --test fixtures
//! RM_WRITE_FIXTURES=1 swift test --package-path Packages/RemoteMacKit --filter FixtureTests
//! ```

use std::path::PathBuf;

use remotemac_core::*;

const ACCESS_KEY: &str = "ABCDE-FGHJK-LMNPQ-RSTUV";

fn client_nonce() -> Vec<u8> {
    (0..16).collect()
}

fn host_nonce() -> Vec<u8> {
    (16..32).collect()
}

fn token() -> Vec<u8> {
    (0..16).map(|i| 0xA0 + i).collect()
}

fn video() -> VideoRequest {
    VideoRequest {
        max_fps: 120,
        max_bitrate_kbps: 60_000,
        prefer_444: true,
        client_side_cursor: true,
        max_long_edge: 2560,
        viewport_scale: 2,
        display: RemoteDisplayChoice::Matched,
        ..VideoRequest::new(3024, 1964)
    }
}

/// A tile in a grid of Macs that nobody is looking at.
fn tile() -> VideoRequest {
    VideoRequest {
        max_fps: 8,
        max_bitrate_kbps: 1000,
        prefer_444: false,
        client_side_cursor: false,
        max_long_edge: 480,
        viewport_scale: 2,
        display: RemoteDisplayChoice::HostsOwn,
        system_audio: false,
        idle: true,
        ..VideoRequest::new(3024, 1964)
    }
}

fn hello() -> ControlMessage {
    ControlMessage::Hello(Hello { client_name: "MacBook Pro — ünïcode".into(), app_version: "1.0".into(), video: video() })
}

fn welcome() -> ControlMessage {
    ControlMessage::Welcome(Welcome {
        host_name: "mini".into(),
        app_version: "1.0".into(),
        udp_port: 47823,
        session_token: token(),
        has_virtual_camera: true,
        has_virtual_mic: false,
        extra_screens: 0,
        takes_asks: false,
    })
}

fn mouse_move() -> ControlMessage {
    ControlMessage::Input(InputEvent::MouseMove { x: 0.25, y: 0.75, dx: -3.0, dy: 4.5 })
}

fn messages() -> Vec<ControlMessage> {
    vec![
        hello(),
        welcome(),
        ControlMessage::Reject { reason: "busy".into() },
        mouse_move(),
        ControlMessage::Input(InputEvent::MouseButton { button: 1, down: true, x: 0.1, y: 0.9, click_count: 2, modifiers: 0x100000 }),
        ControlMessage::Input(InputEvent::Scroll { dx: 0.0, dy: -12.5, phase: 2, momentum_phase: 0, continuous: true, x: 0.5, y: 0.5, modifiers: 0 }),
        ControlMessage::Input(InputEvent::Key { code: 36, down: true, is_repeat: false, modifiers: 0x20000 }),
        ControlMessage::Input(InputEvent::FlagsChanged { code: 55, modifiers: 0x100000 }),
        ControlMessage::Input(InputEvent::Magnify { delta: 0.03, phase: 4 }),
        ControlMessage::VideoRequest(video()),
        ControlMessage::VideoRequest(tile()),
        ControlMessage::StreamInfo(StreamInfo {
            width: 2560,
            height: 1440,
            display_points_width: 2560,
            display_points_height: 1440,
            fps: 60,
            codec: VideoCodec::H264,
            chroma_444: true,
            cursor_in_video: true,
            display_refresh: 0,
            display_made_for_viewer: false,
        }),
        ControlMessage::StreamInfo(StreamInfo {
            width: 3456,
            height: 2160,
            display_points_width: 1728,
            display_points_height: 1080,
            fps: 120,
            codec: VideoCodec::Hevc,
            chroma_444: false,
            cursor_in_video: false,
            display_refresh: 120,
            display_made_for_viewer: true,
        }),
        ControlMessage::RequestKeyframe,
        ControlMessage::CursorShape(CursorShape {
            id: 0xDEAD_BEEF_0000_0001,
            hot_x: 4.0,
            hot_y: 4.5,
            width: 17.0,
            height: 23.0,
            png: (0..300u32).map(|i| i.wrapping_mul(7) as u8).collect(),
        }),
        ControlMessage::CursorVisible(false),
        ControlMessage::CursorVisible(true),
        ControlMessage::DeviceDemand { camera: true, microphone: false },
        ControlMessage::UplinkState { camera: false, microphone: true },
        ControlMessage::ReceiverReport(ReceiverReport {
            frames_delivered: 600,
            packets_received: 20000,
            packets_lost: 12,
            keyframe_requests: 1,
            excess_delay_ms: 3.5,
            rtt_ms: 2.25,
        }),
        ControlMessage::Clipboard("hello\nworld 🌍".into()),
        ControlMessage::Bye { reason: "user".into() },
        ControlMessage::HostReport(HostReport { captured_fps: 118.5, sent_fps: 117.0, lost_fps: 1.5, encode_ms: 6.25, capture_gaps: 2.0 }),
    ]
}

fn frame() -> Vec<u8> {
    (0..2500u32).map(|i| i.wrapping_mul(7).wrapping_add(3) as u8).collect()
}

fn framed(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut w = ByteWriter::new();
    for part in parts {
        w.blob(part);
    }
    w.into_inner()
}

fn unframed(data: &[u8]) -> Vec<Vec<u8>> {
    let mut r = ByteReader::new(data);
    let mut parts = Vec::new();
    while r.remaining() > 0 {
        parts.push(r.blob().expect("a whole part").to_vec());
    }
    parts
}

/// Every fixture, by file name.
fn build() -> Vec<(&'static str, Vec<u8>)> {
    let client = SessionKeys::derive(ACCESS_KEY, &client_nonce(), &host_nonce(), PeerRole::Client);
    let host = SessionKeys::derive("abcde fghjk lmnpq rstuv", &client_nonce(), &host_nonce(), PeerRole::Host);
    let packets = VideoPacketizer::packetize(&frame(), 0x0102_0304, true, VideoPacketizer::DEFAULT_MAX_PAYLOAD);

    let mut client_control = Sealer::new(&client.send, 0);
    let mut host_control = Sealer::new(&host.send, 0);
    let mut host_media = Sealer::new(&host.send, 1);
    let mut client_media = Sealer::new(&client.send, 1);
    let sealed_hello = client_control.seal(&hello().encoded());
    let sealed = vec![
        sealed_hello.clone(),
        client_control.seal(&mouse_move().encoded()),
        host_control.seal(&welcome().encoded()),
        host_media.seal(&packets[0]),
        client_media.seal_parts(&[&[PacketKind::Hello as u8], &token()]),
    ];
    // What a viewer sends down the control connection to start a session: its greeting in the
    // clear, then (once the host's greeting has given it the keys) its hello, sealed. Each is
    // length-framed.
    let greeting = Handshake::greeting(&client_nonce());
    vec![
        ("messages.bin", framed(&messages().iter().map(ControlMessage::encoded).collect::<Vec<_>>())),
        ("greeting.bin", greeting.clone()),
        ("keys.bin", [client.send, client.receive].concat()),
        ("sealed.bin", framed(&sealed)),
        ("video_packets.bin", framed(&packets)),
        ("control_stream.bin", framed(&[greeting, sealed_hello])),
    ]
}

fn directory(whose: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(whose)
}

fn read(whose: &str, name: &str) -> Vec<u8> {
    let path = directory(whose).join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn rust_writes_what_is_in_the_fixtures() {
    if std::env::var_os("RM_WRITE_FIXTURES").is_some() {
        std::fs::create_dir_all(directory("rust")).unwrap();
        for (name, data) in build() {
            std::fs::write(directory("rust").join(name), data).unwrap();
        }
    }
    for (name, data) in build() {
        assert!(read("rust", name) == data, "{name} is not what this code writes any more");
    }
}

#[test]
fn swift_writes_the_same_bytes() {
    for (name, data) in build() {
        assert!(read("swift", name) == data, "{name}: the Swift app writes something else");
    }
}

/// And what Swift wrote is understood here: every message, the greeting, the sealed frames.
#[test]
fn swift_fixtures_are_read_back() {
    let decoded: Vec<ControlMessage> = unframed(&read("swift", "messages.bin")).iter().map(|m| ControlMessage::decode(m).unwrap()).collect();
    assert_eq!(decoded, messages());

    assert_eq!(Handshake::parse_greeting(&read("swift", "greeting.bin")).unwrap(), client_nonce());

    let host = SessionKeys::derive(ACCESS_KEY, &client_nonce(), &host_nonce(), PeerRole::Host);
    let client = SessionKeys::derive(ACCESS_KEY, &client_nonce(), &host_nonce(), PeerRole::Client);
    assert_eq!(read("swift", "keys.bin"), [host.receive, host.send].concat());
    let sealed = unframed(&read("swift", "sealed.bin"));
    assert_eq!(sealed.len(), 5);
    let mut host_control = Opener::new(&host.receive, 0, true);
    assert_eq!(ControlMessage::decode(&host_control.open(&sealed[0]).unwrap()).unwrap(), hello());
    assert_eq!(ControlMessage::decode(&host_control.open(&sealed[1]).unwrap()).unwrap(), mouse_move());
    assert_eq!(ControlMessage::decode(&Opener::new(&client.receive, 0, true).open(&sealed[2]).unwrap()).unwrap(), welcome());
    let packets = unframed(&read("swift", "video_packets.bin"));
    assert_eq!(Opener::new(&client.receive, 1, false).open(&sealed[3]).unwrap(), packets[0]);
    assert_eq!(Opener::new(&host.receive, 1, false).open(&sealed[4]).unwrap(), [vec![6], token()].concat());

    // The control connection's first bytes: the greeting in the clear, the hello sealed.
    let stream = unframed(&read("swift", "control_stream.bin"));
    assert_eq!(Handshake::parse_greeting(&stream[0]).unwrap(), client_nonce());
    assert_eq!(ControlMessage::decode(&Opener::new(&host.receive, 0, true).open(&stream[1]).unwrap()).unwrap(), hello());

    // The datagrams go back together into the frame they were cut from.
    let mut assembler = FrameAssembler::new();
    for packet in &packets {
        assembler.ingest(packet, 0.0);
    }
    let out = assembler.process(0.0);
    assert_eq!(out.frames, [Frame { id: 0x0102_0304, keyframe: true, data: frame() }]);
}
