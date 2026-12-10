//! The media transport over a link: [`MediaCore`] given a clock, timers and somewhere to send.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotemac_core::link::{Datagram, DatagramLink};
use remotemac_core::transport::{MediaCore, MediaEvent, MediaStats, PACE_INTERVAL, TICK_INTERVAL};
use remotemac_core::{Clock, SessionKeys};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};

enum Command {
    Video(Vec<u8>, bool),
    Audio(Vec<u8>, u32),
    Session(u8, Vec<u8>),
    Arrived(Datagram),
    Resync,
    BurstPackets(usize),
    Close,
}

#[derive(Default)]
struct Observed {
    stats: MediaStats,
    rtt: f64,
    clock_offset: i64,
    last_receive: f64,
}

/// The real-time media flow between host and viewer: encrypted datagrams carrying video frames
/// (with NACK-based repair), audio packets and clock-sync pings.
///
/// Symmetric: each side can send one video stream and one audio stream and receive one of each.
/// The host sends screen + system audio and receives camera + microphone.
///
/// Everything happens on one task; the send methods may be called from any thread and return at
/// once. What arrives is handed to the closure given to [`MediaTransport::start`], on that task.
pub struct MediaTransport {
    tx: mpsc::UnboundedSender<Command>,
    observed: Arc<Mutex<Observed>>,
}

impl MediaTransport {
    /// Start carrying media over `link`. `handler` is called with whatever arrives, in order.
    pub fn start(link: Arc<dyn DatagramLink>, keys: &SessionKeys, mut handler: impl FnMut(MediaEvent) + Send + 'static) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
        let observed = Arc::new(Mutex::new(Observed { last_receive: Clock::now(), ..Observed::default() }));
        let arrivals = tx.clone();
        link.set_receiver(Some(Arc::new(move |datagram| {
            let _ = arrivals.send(Command::Arrived(datagram));
        })));
        let mut core = MediaCore::new(keys, Clock::now());
        let seen = observed.clone();
        crate::runtime().spawn(async move {
            let mut tick = tokio::time::interval_at(Instant::now() + Duration::from_secs_f64(TICK_INTERVAL), Duration::from_secs_f64(TICK_INTERVAL));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut pace = tokio::time::interval(Duration::from_secs_f64(PACE_INTERVAL));
            pace.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut was_pacing = false;
            'running: loop {
                tokio::select! {
                    biased;
                    command = rx.recv() => {
                        // Whatever else has queued up meanwhile is handled in the same go.
                        let mut next = command;
                        loop {
                            let Some(command) = next else { break 'running };
                            match command {
                                Command::Video(frame, keyframe) => core.send_video_frame(&frame, keyframe, Clock::now()),
                                Command::Audio(payload, timestamp) => core.send_audio(&payload, timestamp),
                                Command::Session(kind, payload) => core.send_session_packet(kind, &payload),
                                Command::Arrived(datagram) => {
                                    let micros = Clock::now_micros();
                                    core.receive(&datagram, micros as f64 / 1e6, micros);
                                }
                                Command::Resync => core.resync_incoming_video(),
                                Command::BurstPackets(count) => core.burst_packets = count.max(1),
                                Command::Close => break 'running,
                            }
                            // Repairs and answers go out at once, and a frame that is complete is
                            // handed on, ahead of whatever is still queued.
                            if core.has_outgoing() {
                                link.send(&core.take_outgoing());
                            }
                            for event in core.take_events() {
                                handler(event);
                            }
                            next = rx.try_recv().ok();
                            if next.is_none() {
                                break;
                            }
                        }
                    }
                    _ = tick.tick() => {
                        let micros = Clock::now_micros();
                        core.tick(micros as f64 / 1e6, micros);
                    }
                    _ = pace.tick(), if core.is_pacing() => core.pace(),
                }
                if core.is_pacing() && !was_pacing {
                    // The first slot is now. The timer can't be asked for that: its soonest tick
                    // is over a millisecond off (1.15 ms, measured), which every frame of more
                    // than one slot would wait out. So the slot is taken here, and the timer's
                    // soonest is the second.
                    core.pace();
                    pace.reset_immediately();
                }
                was_pacing = core.is_pacing();
                if core.has_outgoing() {
                    link.send(&core.take_outgoing());
                }
                {
                    let mut seen = seen.lock().unwrap();
                    seen.stats = core.stats();
                    seen.rtt = core.rtt();
                    seen.clock_offset = core.remote_clock_offset_micros();
                    seen.last_receive = core.last_receive();
                }
                for event in core.take_events() {
                    handler(event);
                }
            }
            link.set_receiver(None);
            link.close();
        });
        Self { tx, observed }
    }

    /// Send one encoded frame. Frames are numbered in call order.
    pub fn send_video_frame(&self, frame: Vec<u8>, keyframe: bool) {
        let _ = self.tx.send(Command::Video(frame, keyframe));
    }

    /// Send one audio packet (already encoded PCM). `timestamp` is the sample-frame index of its first frame.
    pub fn send_audio(&self, payload: &[u8], timestamp: u32) {
        let _ = self.tx.send(Command::Audio(payload.to_vec(), timestamp));
    }

    /// Send a small session datagram (hello / helloAck) through the same encrypted flow.
    pub fn send_session_packet(&self, kind: u8, payload: &[u8]) {
        let _ = self.tx.send(Command::Session(kind, payload.to_vec()));
    }

    /// Drop what has arrived of the incoming video and wait for a keyframe (the decoder lost sync).
    pub fn resync_incoming_video(&self) {
        let _ = self.tx.send(Command::Resync);
    }

    /// Packets per millisecond when a frame is too big to send in one burst.
    pub fn set_burst_packets(&self, count: usize) {
        let _ = self.tx.send(Command::BurstPackets(count));
    }

    /// Stop, and close the link.
    pub fn close(&self) {
        let _ = self.tx.send(Command::Close);
    }

    pub fn stats(&self) -> MediaStats {
        self.observed.lock().unwrap().stats
    }

    /// Smoothed round-trip time in seconds (0 until the first pong).
    pub fn rtt(&self) -> f64 {
        self.observed.lock().unwrap().rtt
    }

    /// Add to a local `Clock::now_micros()` to get the peer's clock.
    pub fn remote_clock_offset_micros(&self) -> i64 {
        self.observed.lock().unwrap().clock_offset
    }

    /// Seconds since anything valid arrived from the peer.
    pub fn silence(&self) -> f64 {
        Clock::now() - self.observed.lock().unwrap().last_receive
    }
}

impl Drop for MediaTransport {
    fn drop(&mut self) {
        self.close();
    }
}
