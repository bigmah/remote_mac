//! The media transport over real threads, timers and sockets (RemoteMacKit's
//! `MediaTransportTests`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotemac_core::link::{Datagram, DatagramLink};
use remotemac_core::transport::MediaEvent;
use remotemac_core::*;
use remotemac_net::{MediaTransport, UdpLink};

fn frame(id: usize, size: usize) -> Vec<u8> {
    (0..size).map(|i| (i.wrapping_mul(31).wrapping_add(id)) as u8).collect()
}

fn keys() -> (SessionKeys, SessionKeys) {
    let (cn, hn) = (Handshake::random_nonce(), Handshake::random_nonce());
    let key = "ABCDE-FGHJK-LMNPQ-RSTUV";
    (SessionKeys::derive(key, &cn, &hn, PeerRole::Host), SessionKeys::derive(key, &cn, &hn, PeerRole::Client))
}

fn wait_for(what: impl Fn() -> bool, seconds: f64) -> bool {
    let deadline = Clock::now() + seconds;
    while !what() {
        if Clock::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

#[derive(Default)]
struct Seen {
    frames: Vec<(u32, Vec<u8>)>,
    audio: Vec<(u32, u32, usize)>,
    key_requests: usize,
    pending_key: bool,
}

fn collect(seen: &Arc<Mutex<Seen>>) -> impl FnMut(MediaEvent) + Send + 'static {
    let seen = seen.clone();
    move |event| {
        let mut seen = seen.lock().unwrap();
        match event {
            MediaEvent::VideoFrame(f) => seen.frames.push((f.id, f.data)),
            MediaEvent::Audio { seq, timestamp, payload } => seen.audio.push((seq, timestamp, payload.len())),
            MediaEvent::NeedKeyframe => {
                seen.key_requests += 1;
                seen.pending_key = true;
            }
            MediaEvent::SessionPacket { .. } => {}
        }
    }
}

/// Streams `count` frames at 120 fps over the links and checks every one arrives intact and in
/// order. Returns (keyframe requests, retransmitted packets).
fn stream_over(host_link: Arc<dyn DatagramLink>, viewer_link: Arc<dyn DatagramLink>, count: usize) -> (usize, u32) {
    let (host_keys, viewer_keys) = keys();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let host = MediaTransport::start(host_link, &host_keys, |_| {});
    let viewer = MediaTransport::start(viewer_link, &viewer_keys, collect(&seen));
    let mut sent = Vec::new();
    for i in 0..count {
        // Mix of small delta frames and big ones that need pacing.
        let size = if i == 0 {
            180_000
        } else if i % 25 == 0 {
            90_000
        } else {
            6_000 + (i * 977) % 30_000
        };
        let key = i == 0 || std::mem::take(&mut seen.lock().unwrap().pending_key);
        let f = frame(i, size);
        sent.push(f.clone());
        host.send_video_frame(f, key);
        std::thread::sleep(Duration::from_millis(8));
    }
    let last = count as u32 - 1;
    assert!(wait_for(|| seen.lock().unwrap().frames.last().is_some_and(|f| f.0 == last), 10.0), "the last frame never arrived");
    let seen = seen.lock().unwrap();
    let ids: Vec<u32> = seen.frames.iter().map(|f| f.0).collect();
    if seen.key_requests == 0 {
        assert_eq!(ids, (0..count as u32).collect::<Vec<_>>(), "frames out of order or missing");
    } else {
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "frames out of order");
    }
    for (id, data) in &seen.frames {
        assert!(*data == sent[*id as usize], "frame {id} corrupted");
    }
    let result = (seen.key_requests, host.stats().retransmitted_packets);
    host.close();
    viewer.close();
    result
}

fn stream(count: usize, impairment: LoopbackImpairment) -> (usize, u32) {
    let (a, b) = LoopbackLink::pair(impairment);
    let result = stream_over(a.clone(), b, count);
    if impairment.loss_rate > 0.0 {
        assert!(a.dropped() > 0);
    }
    result
}

#[test]
fn clean_link_delivers_everything_without_repair() {
    let (key_requests, retransmits) = stream(150, LoopbackImpairment::default());
    assert_eq!(key_requests, 0);
    assert_eq!(retransmits, 0);
}

#[test]
fn jitter_without_loss_causes_no_retransmits() {
    let (key_requests, retransmits) = stream(150, LoopbackImpairment { delay: 0.003, jitter: 0.004, ..Default::default() });
    assert_eq!(key_requests, 0);
    // A packet held back longer than the tail timeout can trigger an early (harmless) repair,
    // but jitter must not be mistaken for loss wholesale: ~3000 packets are sent here.
    assert!(retransmits < 60, "in-order jitter must not look like loss: {retransmits} retransmits");
}

#[test]
fn five_percent_loss_is_repaired_by_retransmission() {
    let (key_requests, retransmits) = stream(200, LoopbackImpairment { loss_rate: 0.05, delay: 0.002, jitter: 0.002, ..Default::default() });
    assert_eq!(key_requests, 0, "NACKs should repair 5% loss without falling back to keyframes");
    assert!(retransmits > 0);
}

#[test]
fn heavy_loss_with_reordering_still_delivers_in_order() {
    stream(150, LoopbackImpairment { loss_rate: 0.20, delay: 0.002, jitter: 0.003, allow_reordering: true });
}

#[test]
fn audio_and_clock_sync() {
    let (a, b) = LoopbackLink::pair(LoopbackImpairment { delay: 0.004, ..Default::default() });
    let (host_keys, viewer_keys) = keys();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let host = MediaTransport::start(a, &host_keys, |_| {});
    let viewer = MediaTransport::start(b, &viewer_keys, collect(&seen));
    for i in 0..50u32 {
        host.send_audio(&[i as u8; 960], i * 240);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(wait_for(|| seen.lock().unwrap().audio.len() == 50, 5.0));
    assert_eq!(seen.lock().unwrap().audio, (0..50).map(|i| (i, i * 240, 960)).collect::<Vec<_>>());
    std::thread::sleep(Duration::from_millis(300));
    // 4 ms each way.
    assert!((viewer.rtt() - 0.008).abs() < 0.004, "rtt {}", viewer.rtt());
    // Same machine, same clock: the estimated offset must be ~0.
    assert!(viewer.remote_clock_offset_micros().abs() < 2_000, "offset {}", viewer.remote_clock_offset_micros());
    assert!(viewer.silence() < 0.5);
    host.close();
    viewer.close();
}

#[test]
fn forged_and_foreign_datagrams_are_ignored() {
    let (a, b) = LoopbackLink::pair(LoopbackImpairment::default());
    let (host_keys, viewer_keys) = keys();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let host = MediaTransport::start(a.clone(), &host_keys, |_| {});
    let viewer = MediaTransport::start(b, &viewer_keys, collect(&seen));
    std::thread::sleep(Duration::from_millis(50));
    // Inject junk straight into the viewer's link, as an off-path attacker could.
    for size in [0usize, 1, 24, 200, 1200] {
        a.send(&[Datagram::from(vec![0x41; size])]);
    }
    host.send_video_frame(frame(0, 3000), true);
    assert!(wait_for(|| !seen.lock().unwrap().frames.is_empty(), 3.0));
    assert!(viewer.stats().undecryptable >= 4);
    host.close();
    viewer.close();
}

/// The same stream over two UDP sockets on this machine: what a session really uses.
#[test]
fn streams_over_udp_sockets() {
    let any = "127.0.0.1:0".parse().unwrap();
    let host_socket = Arc::new(remotemac_net::udp::bind(any).unwrap());
    let viewer_socket = remotemac_net::udp::bind(any).unwrap();
    let host_address = host_socket.local_addr().unwrap();
    let viewer_address = viewer_socket.local_addr().unwrap();
    let viewer_link = remotemac_net::runtime().block_on(UdpLink::connected(viewer_socket, host_address)).unwrap();
    // The host has one socket for whoever comes: it reads it, and hands each peer its own.
    let host_link = UdpLink::to_peer(host_socket.clone(), viewer_address, Some(host_address));
    let reading = host_link.clone();
    remotemac_net::runtime().spawn(async move {
        let mut buffer = vec![0u8; 2048];
        while let Ok((n, from)) = host_socket.recv_from(&mut buffer).await {
            if from == viewer_address {
                reading.deliver(Datagram::copy_from_slice(&buffer[..n]));
            }
        }
    });
    let (key_requests, _) = stream_over(host_link.clone(), viewer_link.clone(), 120);
    assert_eq!(key_requests, 0);
    assert_eq!(host_link.unsent(), 0, "the socket's buffer takes a keyframe's burst");
    assert_eq!(viewer_link.unsent(), 0);
}

/// A host's one socket is on every address it has. What it sends a viewer comes from the one the
/// viewer reached, and not from the one the system would have picked.
#[test]
fn a_host_answers_from_the_address_it_was_reached_at() {
    // An address of this machine's network, which nothing sent to 127.0.0.1 comes from by itself.
    // (Connecting a UDP socket sends nothing.) Without a network there is none to try with.
    let asking = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let ours = asking.connect("192.0.2.1:9").and_then(|()| asking.local_addr()).map(|address| address.ip()).ok();
    for (all, viewer_at, reached) in [
        ("[::]:0", "127.0.0.1:0", Some("127.0.0.1".parse().unwrap())),
        ("[::]:0", "127.0.0.1:0", ours),
        ("0.0.0.0:0", "127.0.0.1:0", ours),
        ("[::]:0", "[::1]:0", Some("::1".parse().unwrap())),
    ] {
        let Some(reached) = reached else { continue };
        let host_socket = Arc::new(remotemac_net::udp::bind(all.parse().unwrap()).unwrap());
        let port = host_socket.local_addr().unwrap().port();
        let viewer = std::net::UdpSocket::bind(viewer_at).unwrap();
        viewer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        // As the host's sockets, for both families, say it: IPv4 within IPv6.
        let both = |address: std::net::SocketAddr| match address {
            std::net::SocketAddr::V4(v4) if all.starts_with('[') => (v4.ip().to_ipv6_mapped(), v4.port()).into(),
            address => address,
        };
        let from = both((reached, port).into());
        let link = UdpLink::to_peer(host_socket, both(viewer.local_addr().unwrap()), Some(from));
        link.send(&[Datagram::from_static(b"picture")]);
        assert_eq!(link.unsent(), 0);
        let mut buffer = [0u8; 16];
        let (length, sender) = viewer.recv_from(&mut buffer).unwrap();
        assert_eq!((&buffer[..length], sender), (&b"picture"[..], (reached, port).into()));
    }
}

/// A viewer's socket goes with its link, though the host never sent a thing to it.
#[test]
fn a_closed_link_lets_go_of_its_socket() {
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    for close in [true, false] {
        let socket = remotemac_net::udp::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let link = remotemac_net::runtime().block_on(UdpLink::connected(socket, silent.local_addr().unwrap())).unwrap();
        assert!(std::net::UdpSocket::bind(address).is_err(), "the link has it");
        if close {
            link.close();
        }
        drop(link);
        assert!(wait_for(|| std::net::UdpSocket::bind(address).is_ok(), 2.0), "closed: {close}");
    }
}
