//! The media flow end to end: two transports against each other over a network that loses,
//! delays and shuffles datagrams — in simulated time, so every run is the same run.
//! (RemoteMacKit's `MediaTransportTests`; the same over real threads and sockets is in
//! `remotemac-net`.)

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use remotemac_core::transport::MediaCore;
use remotemac_core::*;

fn frame(id: usize, size: usize) -> Vec<u8> {
    (0..size).map(|i| (i.wrapping_mul(31).wrapping_add(id)) as u8).collect()
}

struct SeededRandom(u64);

impl SeededRandom {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Clone, Copy, Default)]
struct Network {
    loss_rate: f64,
    delay: f64,
    jitter: f64,
    allow_reordering: bool,
}

/// A datagram on its way: (arrival, order sent, to the viewer?, datagram).
type InFlight = (u64, u64, bool, Vec<u8>);

/// Two ends and what is in flight between them. Time is in microseconds.
struct World {
    now: u64,
    host: MediaCore,
    viewer: MediaCore,
    network: Network,
    random: SeededRandom,
    in_flight: BinaryHeap<Reverse<InFlight>>,
    sent: u64,
    dropped: u64,
    last_arrival: [u64; 2],
    /// The viewer's clock reads this much more than the host's (µs).
    viewer_clock_ahead: u64,
    viewer_events: Vec<MediaEvent>,
    host_events: Vec<MediaEvent>,
}

impl World {
    fn new(network: Network, seed: u64) -> Self {
        let (cn, hn) = (Handshake::random_nonce(), Handshake::random_nonce());
        let key = "ABCDE-FGHJK-LMNPQ-RSTUV";
        Self {
            now: 1_000_000,
            host: MediaCore::new(&SessionKeys::derive(key, &cn, &hn, PeerRole::Host), 1.0),
            viewer: MediaCore::new(&SessionKeys::derive(key, &cn, &hn, PeerRole::Client), 1.0),
            network,
            random: SeededRandom(seed),
            in_flight: BinaryHeap::new(),
            sent: 0,
            dropped: 0,
            last_arrival: [0; 2],
            viewer_clock_ahead: 0,
            viewer_events: Vec::new(),
            host_events: Vec::new(),
        }
    }

    fn seconds(&self) -> f64 {
        self.now as f64 / 1e6
    }

    /// Put on the wire whatever either end has to send.
    fn carry(&mut self) {
        for to_viewer in [true, false] {
            let outgoing = if to_viewer { self.host.take_outgoing() } else { self.viewer.take_outgoing() };
            for datagram in outgoing {
                self.inject(to_viewer, datagram.to_vec());
            }
        }
        self.viewer_events.extend(self.viewer.take_events());
        self.host_events.extend(self.host.take_events());
    }

    fn inject(&mut self, to_viewer: bool, datagram: Vec<u8>) {
        self.sent += 1;
        if self.network.loss_rate > 0.0 && self.random.unit() < self.network.loss_rate {
            self.dropped += 1;
            return;
        }
        let wait = self.network.delay + self.random.unit() * self.network.jitter;
        let mut at = self.now + (wait * 1e6) as u64;
        let last = &mut self.last_arrival[to_viewer as usize];
        if !self.network.allow_reordering {
            at = at.max(*last + 1);
            *last = at;
        }
        self.in_flight.push(Reverse((at, self.sent, to_viewer, datagram)));
    }

    /// Let `micros` go by, a millisecond at a time.
    fn run(&mut self, micros: u64) {
        let until = self.now + micros;
        while self.now < until {
            self.now += 1000;
            while self.in_flight.peek().is_some_and(|d| d.0.0 <= self.now) {
                let Reverse((at, _, to_viewer, datagram)) = self.in_flight.pop().unwrap();
                if to_viewer {
                    self.viewer.receive(&datagram, at as f64 / 1e6, at + self.viewer_clock_ahead);
                } else {
                    self.host.receive(&datagram, at as f64 / 1e6, at);
                }
                self.carry();
            }
            let now = self.seconds();
            if (self.now / 1000).is_multiple_of(4) {
                self.host.tick(now, self.now);
                self.viewer.tick(now, self.now + self.viewer_clock_ahead);
            }
            self.host.pace();
            self.viewer.pace();
            self.carry();
        }
    }
}

/// Streams `count` frames at 120 fps over an impaired network and checks every one arrives
/// intact and in order. Returns (keyframe requests, retransmitted packets).
fn stream(count: usize, network: Network, seed: u64) -> (usize, u32) {
    let mut world = World::new(network, seed);
    let mut sent: Vec<Vec<u8>> = Vec::new();
    let mut key_requests = 0;
    let mut pending_key = false;
    let mut handled = 0;
    for i in 0..count {
        // Mix of small delta frames and big ones that need pacing.
        let size = if i == 0 {
            180_000
        } else if i % 25 == 0 {
            90_000
        } else {
            6_000 + (i * 977) % 30_000
        };
        let f = frame(i, size);
        let now = world.seconds();
        world.host.send_video_frame(&f, i == 0 || pending_key, now);
        pending_key = false;
        sent.push(f);
        world.run(8_000);
        for event in &world.viewer_events[handled..] {
            if *event == MediaEvent::NeedKeyframe {
                key_requests += 1;
                pending_key = true;
            }
        }
        handled = world.viewer_events.len();
    }
    world.run(2_000_000);
    let received: Vec<&Frame> = world
        .viewer_events
        .iter()
        .filter_map(|e| match e {
            MediaEvent::VideoFrame(f) => Some(f),
            _ => None,
        })
        .collect();
    let ids: Vec<u32> = received.iter().map(|f| f.id).collect();
    if key_requests == 0 {
        assert_eq!(ids, (0..count as u32).collect::<Vec<_>>(), "frames out of order or missing");
    } else {
        // A keyframe that was asked for skips whatever could not be repaired: nothing out of
        // order, nothing twice, and the stream reaches its end.
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "frames out of order");
        assert_eq!(ids.last(), Some(&(count as u32 - 1)));
    }
    for f in received {
        assert!(f.data == sent[f.id as usize], "frame {} corrupted", f.id);
    }
    if network.loss_rate > 0.0 {
        assert!(world.dropped > 0);
    }
    let stats = world.viewer.stats();
    assert_eq!(stats.receive.frames_delivered as usize, ids.len());
    assert_eq!(stats.undecryptable, 0);
    assert_eq!(world.host.stats().video_frames_sent as usize, count);
    (key_requests, world.host.stats().retransmitted_packets)
}

#[test]
fn clean_link_delivers_everything_without_repair() {
    let (key_requests, retransmits) = stream(150, Network::default(), 1);
    assert_eq!(key_requests, 0);
    assert_eq!(retransmits, 0);
}

#[test]
fn jitter_without_loss_causes_no_retransmits() {
    for seed in 1..=4 {
        let (key_requests, retransmits) = stream(150, Network { delay: 0.003, jitter: 0.004, ..Network::default() }, seed);
        assert_eq!(key_requests, 0);
        // A packet held back longer than the tail timeout can trigger an early (harmless) repair,
        // but jitter must not be mistaken for loss wholesale: ~3000 packets are sent here.
        assert!(retransmits < 30, "in-order jitter must not look like loss: {retransmits} retransmits (seed {seed})");
    }
}

#[test]
fn five_percent_loss_is_repaired_by_retransmission() {
    for seed in 1..=4 {
        let (key_requests, retransmits) = stream(200, Network { loss_rate: 0.05, delay: 0.002, jitter: 0.002, ..Network::default() }, seed);
        assert_eq!(key_requests, 0, "NACKs should repair 5% loss without falling back to keyframes (seed {seed})");
        assert!(retransmits > 0);
    }
}

#[test]
fn heavy_loss_with_reordering_still_delivers_in_order() {
    for seed in 1..=4 {
        stream(150, Network { loss_rate: 0.20, delay: 0.002, jitter: 0.003, allow_reordering: true }, seed);
    }
}

#[test]
fn audio_and_clock_sync() {
    let mut world = World::new(Network { delay: 0.004, ..Network::default() }, 5);
    // Two Macs' clocks have nothing to do with each other.
    world.viewer_clock_ahead = 987_654_321;
    for i in 0..50u32 {
        world.host.send_audio(&[i as u8; 960], i * 240);
        world.run(2_000);
    }
    world.run(300_000);
    let audio: Vec<(u32, u32, usize)> = world
        .viewer_events
        .iter()
        .filter_map(|e| match e {
            MediaEvent::Audio { seq, timestamp, payload } => Some((*seq, *timestamp, payload.len())),
            _ => None,
        })
        .collect();
    assert_eq!(audio, (0..50).map(|i| (i, i * 240, 960)).collect::<Vec<_>>());
    assert_eq!(world.viewer.stats().audio_packets_received, 50);
    // 4 ms each way.
    assert!((world.viewer.rtt() - 0.008).abs() < 0.001, "rtt {}", world.viewer.rtt());
    assert!((world.host.rtt() - 0.008).abs() < 0.001);
    // What to add to the viewer's clock to read the host's, and the other way about.
    assert!((world.viewer.remote_clock_offset_micros() + 987_654_321).abs() < 1_000, "{}", world.viewer.remote_clock_offset_micros());
    assert!((world.host.remote_clock_offset_micros() - 987_654_321).abs() < 1_000);
    assert!(world.seconds() - world.viewer.last_receive() < 0.5);
}

#[test]
fn forged_and_foreign_datagrams_are_ignored() {
    let mut world = World::new(Network::default(), 6);
    world.run(50_000);
    // Junk straight into the viewer, as an off-path attacker could send it.
    for size in [0usize, 1, 24, 200, 1200] {
        world.inject(true, vec![0x41; size]);
    }
    // And something the host really sent, a second time.
    let now = world.seconds();
    world.host.send_video_frame(&frame(0, 3000), true, now);
    let genuine: Vec<Vec<u8>> = world.host.take_outgoing().iter().map(|d| d.to_vec()).collect();
    for d in genuine.iter().chain(genuine.iter()) {
        world.inject(true, d.clone());
    }
    world.run(100_000);
    let frames = world.viewer_events.iter().filter(|e| matches!(e, MediaEvent::VideoFrame(_))).count();
    assert_eq!(frames, 1, "delivered once however often it is replayed");
    assert!(world.viewer.stats().undecryptable >= 4);
    assert!(world.viewer.assembler().stats().duplicate_packets >= 3);
}

#[test]
fn session_packets_pass_through_and_a_lost_last_frame_is_found_by_the_heartbeat() {
    let mut world = World::new(Network { delay: 0.001, ..Network::default() }, 7);
    world.viewer.send_session_packet(PacketKind::Hello as u8, b"token");
    world.host.send_session_packet(PacketKind::HelloAck as u8, b"");
    world.run(10_000);
    assert_eq!(world.host_events, [MediaEvent::SessionPacket { kind: 6, payload: Datagram::from_static(b"token") }]);
    assert_eq!(world.viewer_events, [MediaEvent::SessionPacket { kind: 7, payload: Datagram::new() }]);
    world.viewer_events.clear();

    let now = world.seconds();
    world.host.send_video_frame(&frame(0, 500), true, now);
    world.run(20_000);
    // The screen changes once more and then goes idle; that last frame is lost on the way.
    let now = world.seconds();
    world.host.send_video_frame(&frame(1, 500), false, now);
    world.host.take_outgoing();
    world.run(1_000_000);
    let ids: Vec<u32> = world
        .viewer_events
        .iter()
        .filter_map(|e| match e {
            MediaEvent::VideoFrame(f) => Some(f.id),
            _ => None,
        })
        .collect();
    assert_eq!(ids, [0, 1], "the ping said there was a frame 1; it was asked for and sent again");
    assert_eq!(world.host.stats().retransmitted_packets, 1);
}

#[test]
fn big_frames_are_spread_over_a_few_milliseconds() {
    let (cn, hn) = (Handshake::random_nonce(), Handshake::random_nonce());
    let mut host = MediaCore::new(&SessionKeys::derive("ABCDE-FGHJK-LMNPQ-RSTUV", &cn, &hn, PeerRole::Host), 0.0);
    host.send_video_frame(&frame(0, 60 * 1160), false, 0.0);
    assert_eq!(host.take_outgoing().len(), 60, "what fits in a burst goes at once");
    assert!(!host.is_pacing());
    host.send_video_frame(&frame(1, 200 * 1160), false, 0.0);
    assert!(host.take_outgoing().is_empty());
    assert!(host.is_pacing());
    // A frame behind a paced one waits its turn, however small.
    host.send_video_frame(&frame(2, 100), false, 0.0);
    let mut slots = Vec::new();
    while host.is_pacing() {
        host.pace();
        slots.push(host.take_outgoing().len());
    }
    assert_eq!(slots, [64, 64, 64, 9]);
    // Every datagram fits the smallest MTU there is (IPv6's 1280, less IP and UDP headers).
    host.send_video_frame(&frame(3, 5000), true, 0.0);
    assert!(host.take_outgoing().iter().all(|d| d.len() <= 1232));
}
