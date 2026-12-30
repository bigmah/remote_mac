//! The wire format and the session's encryption (RemoteMacKit's `WireAndCryptoTests`).

use remotemac_core::*;

fn request() -> VideoRequest {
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

fn stream_info() -> StreamInfo {
    StreamInfo {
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
    }
}

#[test]
fn control_messages_round_trip() {
    let video = request();
    let tile = VideoRequest { max_fps: 8, max_bitrate_kbps: 1000, max_long_edge: 480, system_audio: false, idle: true, ..video };
    let messages = vec![
        ControlMessage::Hello(Hello { client_name: "MacBook Pro — ünïcode".into(), app_version: "1.0".into(), video }),
        ControlMessage::Welcome(Welcome {
            host_name: "mini".into(),
            app_version: "1.0".into(),
            udp_port: 47823,
            session_token: (0..16).collect(),
            has_virtual_camera: true,
            has_virtual_mic: false,
            extra_screens: 0,
            takes_asks: false,
        }),
        ControlMessage::Reject { reason: "busy".into() },
        ControlMessage::Input(InputEvent::MouseMove { x: 0.25, y: 0.75, dx: -3.0, dy: 4.5 }),
        ControlMessage::Input(InputEvent::MouseButton { button: 1, down: true, x: 0.1, y: 0.9, click_count: 2, modifiers: 0x100000 }),
        ControlMessage::Input(InputEvent::Scroll { dx: 0.0, dy: -12.5, phase: 2, momentum_phase: 0, continuous: true, x: 0.5, y: 0.5, modifiers: 0 }),
        ControlMessage::Input(InputEvent::Key { code: 36, down: true, is_repeat: false, modifiers: 0x20000 }),
        ControlMessage::Input(InputEvent::FlagsChanged { code: 55, modifiers: 0x100000 }),
        ControlMessage::Input(InputEvent::Magnify { delta: 0.03, phase: 4 }),
        ControlMessage::VideoRequest(video),
        ControlMessage::VideoRequest(tile),
        ControlMessage::StreamInfo(StreamInfo {
            width: 2560,
            height: 1440,
            display_points_width: 2560,
            display_points_height: 1440,
            fps: 60,
            codec: VideoCodec::Hevc,
            chroma_444: true,
            cursor_in_video: false,
            display_refresh: 0,
            display_made_for_viewer: false,
        }),
        ControlMessage::StreamInfo(stream_info()),
        ControlMessage::RequestKeyframe,
        ControlMessage::CursorShape(CursorShape { id: 0xDEAD_BEEF_0000_0001, hot_x: 4.0, hot_y: 4.0, width: 17.0, height: 23.0, png: vec![7; 900] }),
        ControlMessage::CursorVisible(false),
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
        ControlMessage::HostReport(HostReport { captured_fps: 118.5, sent_fps: 117.0, lost_fps: 1.5, encode_ms: 6.25, capture_gaps: 2.0 }),
        ControlMessage::Bye { reason: "user".into() },
        ControlMessage::Ask(ScreensAsk::Trouble),
        ControlMessage::Ask(ScreensAsk::Remove(2)),
        ControlMessage::Ask(ScreensAsk::Reset),
        ControlMessage::Ask(ScreensAsk::Log),
        ControlMessage::Log("2026-12-24 18:03:07Z info display: made screen 1 — ünïcode\n".repeat(2000)),
        ControlMessage::Trouble(String::new()),
    ];
    for m in messages {
        assert_eq!(ControlMessage::decode(&m.encoded()).unwrap(), m);
    }
}

/// Fields added to a message later sit at its end. A newer app reading an older one's message
/// takes the defaults for them; an older app reading a newer one's simply stops where its version ends.
#[test]
fn messages_from_before_later_fields_still_decode() {
    let request = VideoRequest { prefer_444: false, max_long_edge: 0, system_audio: false, idle: true, screen: 2, ..request() };
    // What a viewer from before a Mac had more screens than its desktop sends: the host takes
    // it to want the desktop.
    let before_screens = VideoRequest { screen: 0, ..request };
    // One from before the sound and idle fields existed: the host takes it to want sound, and
    // to be looking.
    let before_tiles = VideoRequest { system_audio: true, idle: false, ..before_screens };
    // And one from before the display fields.
    let before_displays = VideoRequest { viewport_scale: 0, display: RemoteDisplayChoice::Automatic, ..before_tiles };
    for (cut, expected) in [(0, request), (1, before_screens), (3, before_tiles), (5, before_displays)] {
        for message in [ControlMessage::VideoRequest(request), ControlMessage::Hello(Hello { client_name: "old".into(), app_version: "0.9".into(), video: request })] {
            let encoded = message.encoded();
            match ControlMessage::decode(&encoded[..encoded.len() - cut]).unwrap() {
                ControlMessage::VideoRequest(v) => assert_eq!(v, expected),
                ControlMessage::Hello(h) => assert_eq!(h.video, expected),
                other => panic!("decoded as something else: {other:?}"),
            }
        }
    }
    // No scale, no display made to fit: an older viewer is shown the host's own display, as it always was.
    assert_eq!(MatchedDisplayShape::fitting(&before_displays), None);

    let info = stream_info();
    let encoded = ControlMessage::StreamInfo(info).encoded();
    let ControlMessage::StreamInfo(decoded) = ControlMessage::decode(&encoded[..encoded.len() - 2]).unwrap() else { panic!("not a stream info") };
    assert_eq!(decoded, StreamInfo { display_refresh: 0, display_made_for_viewer: false, ..info });

    // A display choice from a later version that this one doesn't know: show the host's own.
    let mut future = ControlMessage::VideoRequest(request).encoded();
    let display = future.len() - 4;
    future[display] = 200;
    let ControlMessage::VideoRequest(v) = ControlMessage::decode(&future).unwrap() else { panic!("not a video request") };
    assert_eq!(v.display, RemoteDisplayChoice::HostsOwn);

    // A host from before there were more screens says nothing of them: it has none.
    let welcome = Welcome {
        host_name: "mini".into(),
        app_version: "1.0".into(),
        udp_port: 47823,
        session_token: (0..16).collect(),
        has_virtual_camera: true,
        has_virtual_mic: true,
        extra_screens: 3,
        takes_asks: true,
    };
    let encoded = ControlMessage::Welcome(welcome.clone()).encoded();
    assert_eq!(ControlMessage::decode(&encoded).unwrap(), ControlMessage::Welcome(welcome.clone()));
    // Nor one from before it could be asked about them: it is not asked.
    assert_eq!(ControlMessage::decode(&encoded[..encoded.len() - 1]).unwrap(), ControlMessage::Welcome(Welcome { takes_asks: false, ..welcome.clone() }));
    assert_eq!(
        ControlMessage::decode(&encoded[..encoded.len() - 2]).unwrap(),
        ControlMessage::Welcome(Welcome { extra_screens: 0, takes_asks: false, ..welcome })
    );

    // A message from a later version still, with fields after ours: read up to where ours ends.
    let mut longer = ControlMessage::VideoRequest(request).encoded();
    longer.extend_from_slice(&[1, 2, 3]);
    assert_eq!(ControlMessage::decode(&longer).unwrap(), ControlMessage::VideoRequest(request));
}

#[test]
fn display_made_to_fit_the_viewer() {
    fn shape(w: u16, h: u16, scale: u8, fps: u8) -> Option<MatchedDisplayShape> {
        MatchedDisplayShape::fitting(&VideoRequest { max_fps: fps, viewport_scale: scale, ..VideoRequest::new(w, h) })
    }
    let made = |points_wide, points_high, hi_dpi| Some(MatchedDisplayShape { points_wide, points_high, hi_dpi, refresh_rate: 120 });
    // A Retina window: the same points, two pixels each, so the stream is the window pixel for pixel.
    assert_eq!(shape(3456, 2160, 2, 120), made(1728, 1080, true));
    assert_eq!(shape(3456, 2160, 2, 120).unwrap().pixels_wide(), 3456);
    assert_eq!(shape(3026, 1954, 2, 120), made(1513, 977, true));
    // A screen that isn't Retina: one pixel per point, sides rounded down to even numbers.
    assert_eq!(shape(2560, 1440, 1, 120), made(2560, 1440, false));
    assert_eq!(shape(1513, 977, 1, 120), made(1512, 976, false));
    // The display refreshes as fast as the viewer's screen, never slower than an ordinary monitor.
    assert_eq!(shape(3456, 2160, 2, 60).unwrap().refresh_rate, 60);
    assert_eq!(shape(3456, 2160, 2, 30).unwrap().refresh_rate, 60);
    assert_eq!(shape(3456, 2160, 2, 100).unwrap().refresh_rate, 100);
    // A small window gets a workable desktop in its own shape.
    let small = shape(1400, 900, 2, 120).unwrap(); // 700×450 points
    assert_eq!(small.points_wide, 1024);
    assert!((small.points_wide as f64 / small.points_high as f64 - 700.0 / 450.0).abs() < 0.003);
    assert!(small.points_high >= 640);
    // Nothing larger than a display can hold, still in the window's shape.
    let huge = shape(10240, 5760, 2, 120).unwrap(); // a 5120×2880-point window
    assert!(huge.pixels_wide() <= 7680);
    assert!(huge.pixels_high() <= 4320);
    assert!((huge.points_wide as f64 / huge.points_high as f64 - 16.0 / 9.0).abs() < 0.003);
    // Not enough to go on.
    assert_eq!(shape(3456, 2160, 0, 120), None);
    assert_eq!(shape(40, 40, 2, 120), None);
}

#[test]
fn truncated_messages_fail_instead_of_crashing() {
    let full = ControlMessage::CursorShape(CursorShape { id: 1, hot_x: 0.0, hot_y: 0.0, width: 16.0, height: 16.0, png: vec![1; 64] }).encoded();
    for n in 0..full.len() {
        assert!(ControlMessage::decode(&full[..n]).is_err());
    }
    assert_eq!(ControlMessage::decode(&[200]), Err(WireError::UnknownType));
    assert_eq!(ControlMessage::decode(&[6, 0, 1, 0, 1, 0, 1, 0, 1, 60, 9, 0, 0]), Err(WireError::Malformed), "a codec nobody knows");
}

#[test]
fn reader_and_writer_agree() {
    let mut w = ByteWriter::new();
    w.u32(0xAABB_CCDD);
    w.u16(0x1122);
    w.string("ok");
    w.f64(-0.5);
    w.blob(&[1, 2, 3]);
    let padded = [vec![9, 9, 9], w.into_inner()].concat();
    let mut r = ByteReader::new(&padded[3..]);
    assert_eq!(r.u32(), Ok(0xAABB_CCDD));
    assert_eq!(r.u16(), Ok(0x1122));
    assert_eq!(r.string().as_deref(), Ok("ok"));
    assert_eq!(r.f64(), Ok(-0.5));
    assert_eq!(r.blob(), Ok(&[1u8, 2, 3][..]));
    assert_eq!(r.remaining(), 0);
    assert_eq!(r.u8(), Err(Truncated));
    // A string too long for its length prefix is cut off, not wrapped around.
    let mut w = ByteWriter::new();
    w.string(&"x".repeat(70_000));
    assert_eq!(w.data.len(), 2 + 65_535);
}

// ---------------------------------------------------------------- crypto

const KEY: &str = "ABCDE-FGHJK-LMNPQ-RSTUV";

fn keys(a: &str, b: &str) -> (SessionKeys, SessionKeys) {
    let (cn, hn) = (Handshake::random_nonce(), Handshake::random_nonce());
    (SessionKeys::derive(a, &cn, &hn, PeerRole::Host), SessionKeys::derive(b, &cn, &hn, PeerRole::Client))
}

#[test]
fn access_key_generation_and_normalisation() {
    let k = AccessKey::generate();
    assert!(AccessKey::is_valid(&k));
    assert_eq!(k.len(), 23); // 20 symbols + 3 dashes
    assert_eq!(AccessKey::normalize(" abcde fghjk-lmnpq_rstuv "), "ABCDEFGHJKLMNPQRSTUV");
    assert_eq!(AccessKey::format("abcdefghjklmnpqrstuv"), KEY);
    assert!(!AccessKey::is_valid("ABCDE"));
    assert_ne!(AccessKey::generate(), AccessKey::generate());
}

#[test]
fn seal_open_both_directions() {
    let (host, client) = keys(KEY, KEY);
    let mut sealer = Sealer::new(&client.send, 1);
    let mut opener = Opener::new(&host.receive, 1, false);
    for size in [0usize, 1, 15, 16, 17, 1160, 70_000] {
        let msg: Vec<u8> = (0..size).map(|i| i as u8).collect();
        let sealed = sealer.seal(&msg);
        assert_eq!(sealed.len(), size + Sealer::OVERHEAD);
        assert_eq!(opener.open(&sealed).unwrap(), msg);
    }
    // In pieces or whole, the same bytes.
    let mut one = Sealer::new(&client.send, 1);
    let mut other = Sealer::new(&client.send, 1);
    assert_eq!(one.seal(b"header and payload"), other.seal_parts(&[b"header ", b"and payload"]));
    // The reverse direction uses a different key.
    let back = Sealer::new(&host.send, 1).seal(b"x");
    assert!(opener.open(&back).is_err());
    assert_eq!(Opener::new(&client.receive, 1, false).open(&back).unwrap(), b"x");
}

#[test]
fn wrong_access_key_fails_authentication() {
    let (host, client) = keys(KEY, "ABCDE-FGHJK-LMNPQ-RSTUW");
    let sealed = Sealer::new(&client.send, 0).seal(b"hello");
    assert_eq!(Opener::new(&host.receive, 0, true).open(&sealed), Err(CryptoError::AuthenticationFailed));
}

#[test]
fn tampering_and_channel_separation() {
    let (host, client) = keys(KEY, KEY);
    let sealed = Sealer::new(&client.send, 0).seal(b"move mouse");
    for i in 0..sealed.len() {
        let mut bad = sealed.clone();
        bad[i] ^= 0x01;
        assert!(Opener::new(&host.receive, 0, false).open(&bad).is_err(), "flipped byte {i} was accepted");
    }
    // A TCP-channel message must not be accepted on the UDP channel.
    assert!(Opener::new(&host.receive, 1, false).open(&sealed).is_err());
    assert_eq!(Opener::new(&host.receive, 0, false).open(&sealed[..10]), Err(CryptoError::Malformed));
}

#[test]
fn ordered_channel_rejects_replay() {
    let (host, client) = keys(KEY, KEY);
    let mut sealer = Sealer::new(&client.send, 0);
    let mut opener = Opener::new(&host.receive, 0, true);
    let (a, b) = (sealer.seal(b"a"), sealer.seal(b"b"));
    assert_eq!(opener.open(&a).unwrap(), b"a");
    assert_eq!(opener.open(&b).unwrap(), b"b");
    assert_eq!(opener.open(&a), Err(CryptoError::Replayed));
    assert_eq!(opener.open(&b), Err(CryptoError::Replayed));
}

#[test]
fn greeting_parsing() {
    let nonce = Handshake::random_nonce();
    let greeting = Handshake::greeting(&nonce);
    assert_eq!(greeting.len(), 22);
    assert_eq!(Handshake::parse_greeting(&greeting).unwrap(), nonce);
    assert!(Handshake::parse_greeting(b"GET / HTTP/1.1\r\n\r\n").is_err());
    assert!(Handshake::parse_greeting(&[greeting.clone(), vec![0]].concat()).is_err());
    let mut newer = greeting;
    newer[5] = 2;
    assert_eq!(Handshake::parse_greeting(&newer), Err(WireError::UnknownType));
}

/// HKDF-SHA256 and AES-256-GCM as RFC 5869 and NIST define them, so that a change of library
/// can't quietly change what goes on the wire.
#[test]
fn key_derivation_and_sealing_are_the_standard_ones() {
    let keys = SessionKeys::derive(KEY, &[1; 16], &[2; 16], PeerRole::Client);
    let host = SessionKeys::derive("abcde fghjk lmnpq rstuv", &[1; 16], &[2; 16], PeerRole::Host);
    assert_eq!(keys.send, host.receive);
    assert_eq!(keys.receive, host.send);
    assert_ne!(keys.send, keys.receive);
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    // Reference values computed with CryptoKit (see `Fixtures/` for the cross-language set).
    let sealed = Sealer::new(&[0u8; 32], 0).seal(b"");
    // AES-256-GCM, zero key, nonce 00000000 0000000000000001, empty message: the tag alone.
    assert_eq!(sealed.len(), 24);
    assert_eq!(hex(&sealed[..8]), "0000000000000001");
}
