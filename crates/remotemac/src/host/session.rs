//! One viewer connected to this Mac: the control channel, the media transport, screen capture
//! and encoding, input injection and the camera and microphone the viewer sends back.
//! (Port of `HostSession` in `App/Sources/Host/HostSession.swift`.)
//!
//! Where the Swift has queues, this has:
//! - the session's task (control messages, timers, decisions about the stream): [`Session::run`];
//! - `capture_queue`, a thread on which frames are submitted to the encoder, one after another;
//! - `capture_work`, a thread on which the capture (and the display it shows) is started,
//!   changed and stopped, each of which takes a moment and must happen in the order asked for;
//! - `camera_queue`, a thread for the viewer's camera on its way to the virtual one.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use remotemac_core::{
    AudioJitterBuffer, BitrateController, Clock, ControlMessage, HostReport, InputEvent, MediaEvent, Opener, PcmPacketizer, ReceiverReport, RollingStat,
    ScreensAsk, SessionKeys, StreamInfo, VideoCodec, VideoRequest, Welcome, info,
};
use remotemac_macos::camera::VirtualCameraFeeder;
use remotemac_macos::capture::{CaptureConfig, CaptureHandlers, Geometry, ScreenCapturer, SystemAudio};
use remotemac_macos::clipboard::ClipboardSync;
use remotemac_macos::codec::{EncodedFrame, EncoderSettings, VideoDecoder, VideoEncoder};
use remotemac_macos::cursor::CursorMonitor;
use remotemac_macos::display::HostDisplayManager;
use remotemac_macos::input::InputInjector;
use remotemac_macos::mic::{AudioDeviceOutput, VirtualMic};
use remotemac_macos::system::Activity;
use remotemac_macos::util::{PIXEL_FORMAT_420V, PIXEL_FORMAT_BGRA};
use remotemac_macos::{PixelBuffer, Worker};
use remotemac_net::{CloseReason, ControlReader, ControlSender, MediaTransport, UdpLink};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::source::{FrameSource, TestPattern};
use super::{HostConfig, HostSessionStats, HostSource};

const AWAITING_MEDIA: u8 = 0;
const STREAMING: u8 = 1;
const CLOSED: u8 = 2;

/// The hardware encoder is pipelined: at high frame rates the next frame goes in before the
/// previous one is out. A third would only queue behind them — and once frames queue inside an
/// encoder that is near its limit they never drain, so everything after is late. It waits here
/// instead, where a newer frame can replace it.
const MAX_IN_FLIGHT: usize = 2;
/// Upper bound on re-encodes of one still picture (it normally settles after about 20).
const MAX_STILLS: usize = 40;
/// A viewer asking for fewer frames a second than this is watching, not working: it gets
/// exactly what it asks for, and a display made to fit it while it was working is left alone.
const WATCHING_BELOW_FPS: u8 = 15;
/// The least a viewer can hold the stream to.
const LEAST_BITRATE: i64 = 250_000;
/// The longest what the viewer types and clicks waits for text of its to reach the clipboard
/// (see [`HeldInput`]): past that the main thread is stuck, and waiting helps nobody.
const CLIPBOARD_WAIT: Duration = Duration::from_millis(500);
/// When the clipboard is looked at after the viewer did something that may have copied, ahead
/// of the timer's next turn: soon, for an app that copies at once, and again for a slow one.
const COPY_LOOKS: [Duration; 2] = [Duration::from_millis(70), Duration::from_millis(180)];
/// The most of the log a viewer is sent.
const LOG_SENT: usize = 96 * 1024;
/// ⌘ in an event's modifiers, and the keys that copy with it.
const COMMAND: u32 = 1 << 20;
const KEY_X: u16 = 7;
const KEY_C: u16 = 8;

/// What the viewer typed and clicked while text it sent was still on its way to the
/// clipboard, which is the main thread's to set. It is done once the text is there, in the
/// order it came: a paste typed right behind a copy pastes that copy, not the one before.
struct HeldInput {
    /// Texts still on their way.
    pending: usize,
    since: std::time::Instant,
    events: Vec<InputEvent>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    /// Fresh from the screen.
    Captured,
    /// The newest captured frame again: it was skipped while the encoder was busy.
    Retry,
    /// The picture the viewer already has, encoded again so it sharpens (or to carry a keyframe).
    Still,
}

pub(crate) enum Command {
    Close(Option<String>),
    BeginStreaming,
    LowerFrameRate,
    /// The displays have changed, and settled since.
    DisplaysChanged,
}

/// What several threads touch (the Swift's `stateLock`).
struct Shared {
    request: VideoRequest,
    encoder: Option<Arc<VideoEncoder>>,
    in_flight: usize,
    /// The newest captured frame is still waiting for the encoder.
    skipped_newest: bool,
    /// Re-encodes in a row that had nothing left to add.
    settled_stills: usize,
    want_keyframe_now: bool,
    /// Encode times of captured frames in the governor's current window.
    governor_encode_total: f64,
    governor_encode_count: usize,
    /// What the capture is currently asked to deliver.
    stream_fps: usize,
    bitrate: BitrateController,
    viewer_max_bitrate: i64,
    stream_max_bitrate: i64,
    stat_frames: usize,
    stat_captured: usize,
    stat_lost: usize,
    stat_gaps: usize,
    stat_bytes: usize,
    stat_encode: RollingStat,
    stat_window_start: f64,
    stats: HostSessionStats,
}

/// What only the capture queue touches.
struct Video {
    last_frame: Option<PixelBuffer>,
    last_frame_micros: u64,
    last_motion: f64,
    last_submit: f64,
    stills_left: usize,
    stream_info_sent: Option<StreamInfo>,
    /// Seconds between the last two captured frames.
    capture_spacing: f64,
    // The frame-rate governor: notices when the encoder can't keep up with the frame rate.
    governor_window_start: f64,
    governor_frames: usize,
    governor_lost: usize,
    /// Frames lost in each of the last few one-second windows.
    governor_lost_history: Vec<usize>,
    governor_slow_windows: usize,
}

/// What only the session's task touches.
struct Queue {
    request: VideoRequest,
    /// The request the display being shown was chosen for (see [`WATCHING_BELOW_FPS`]).
    display_request: Option<VideoRequest>,
    /// The cap on the frame rate, and the viewport it was found for (a smaller picture may
    /// manage more).
    fps_cap: Option<usize>,
    fps_cap_viewport: usize,
    /// When to try the full frame rate again (the encoder may only have been busy).
    fps_retry_at: Option<f64>,
    fps_retry_interval: f64,
    fps_retries_left: u32,
    fps_restored_at: f64,
    last_report: Option<ReceiverReport>,
    uplink_camera: bool,
    uplink_mic: bool,
    /// Whether the viewer says it is sending its camera, and its microphone.
    said_uplink: (bool, bool),
    /// Whether they are taken: this Mac takes one viewer's at a time (see [`devices`]).
    takes_devices: bool,
    last_demand: Option<(bool, bool)>,
    /// What the viewer was last told is wrong with the displays (nothing, to begin with), if
    /// it has asked to be.
    told_trouble: Option<String>,
    activity: Option<Activity>,
}

/// What a session calls when it is over, with why if the viewer was told.
type OnClosed = Box<dyn Fn(&Session, Option<String>) + Send + Sync>;
/// What a session calls when its viewer asks for something that isn't this session's alone.
type OnAsked = Box<dyn Fn(&Session, ScreensAsk) + Send + Sync>;

pub(crate) struct Session {
    pub(crate) id: u64,
    pub(crate) client_name: String,
    /// Which of this Mac's screens the viewer is shown: 0 its desktop, 1 and up a screen of
    /// its own beside it.
    screen: u8,
    /// How many screens beside its desktop this Mac shows.
    extra_screens: u8,
    config: Arc<HostConfig>,
    control: ControlSender,
    keys: SessionKeys,
    token: Vec<u8>,
    /// The address of this Mac that the viewer connected to: its media is sent from there.
    reached_at: Option<SocketAddr>,
    phase: AtomicU8,
    /// This Mac has been put back as it was before the session: keys let go, speakers back.
    settled: AtomicBool,
    transport: OnceLock<MediaTransport>,
    media_peer: OnceLock<SocketAddr>,
    commands: mpsc::UnboundedSender<Command>,
    on_closed: OnClosed,
    on_asked: OnAsked,

    shared: Mutex<Shared>,
    video: Mutex<Video>,
    client_cursor: AtomicBool,

    source: Box<dyn FrameSource>,
    capture_queue: Worker,
    capture_work: Worker,
    camera_queue: Worker,
    injector: InputInjector,
    cursor_monitor: CursorMonitor,
    /// This session is one of those the speakers are muted for (see [`speakers`]).
    muted: AtomicBool,
    clipboard: ClipboardSync,
    held_input: Mutex<Option<HeldInput>>,
    /// The clipboard is already about to be looked at early (see [`COPY_LOOKS`]).
    copy_looks: AtomicBool,

    audio_packetizer: Mutex<PcmPacketizer>,
    mic_jitter: Arc<AudioJitterBuffer>,
    mic_output: AudioDeviceOutput,
    camera_feeder: VirtualCameraFeeder,
    /// Whether an app here had the virtual camera open, the last time the camera's thread
    /// asked (asking closes the feed for a moment, which is that thread's to do).
    camera_wanted: AtomicBool,
    camera_decoder: Mutex<Option<VideoDecoder>>,
}

/// Enough for fast-scrolling text to stay clean at this size and frame rate: about 0.2 bits per
/// pixel per frame at 60 fps. Frames that follow each other more closely differ less, so 120 fps
/// needs well under twice that. A still screen uses a small fraction of it either way.
pub(crate) fn bitrate_ceiling(width: usize, height: usize, fps: usize) -> i64 {
    let per_second = (width * height) as f64 * 0.2 * 60.0;
    let rate_factor = if fps > 60 { 1.35 } else { (fps as f64 / 60.0).max(0.6) };
    ((per_second * rate_factor) as i64).max(8_000_000)
}

/// The most a viewer allows the stream to use.
fn viewer_ceiling(request: &VideoRequest) -> i64 {
    (request.max_bitrate_kbps as i64 * 1000).max(LEAST_BITRATE)
}

/// A rate controller for a stream that may use up to `maximum`, starting where a new stream starts.
fn fresh_bitrate(maximum: i64) -> BitrateController {
    BitrateController::new(20_000_000.min(maximum), 2_000_000.min(maximum), maximum)
}

/// Whether something the viewer did may have copied: ⌘C or ⌘X going down, or a mouse button
/// coming up (the click on a menu's Copy).
fn may_copy(event: &InputEvent) -> bool {
    match *event {
        InputEvent::Key { code, down: true, is_repeat: false, modifiers } => modifiers & COMMAND != 0 && (code == KEY_C || code == KEY_X),
        InputEvent::MouseButton { down: false, .. } => true,
        _ => false,
    }
}

/// This Mac's speakers, muted for as long as any session wants them to be. (Each session
/// muting and restoring for itself would have the first to leave turn the sound on under the
/// others, and the last put back the muting the one before it found.)
mod speakers {
    use std::sync::Mutex;

    use remotemac_macos::mic::SpeakerMuter;

    static MUTED: Mutex<(usize, Option<SpeakerMuter>)> = Mutex::new((0, None));

    /// One more session wants them muted.
    pub(super) fn mute() {
        let mut muted = MUTED.lock().unwrap();
        muted.0 += 1;
        if muted.0 == 1 {
            muted.1.get_or_insert_with(SpeakerMuter::new).mute();
        }
    }

    /// One of those that did no longer does.
    pub(super) fn restore() {
        let mut muted = MUTED.lock().unwrap();
        muted.0 = muted.0.saturating_sub(1);
        if muted.0 == 0
            && let Some(muter) = &muted.1
        {
            muter.restore();
        }
    }
}

/// Whose camera and microphone this Mac takes, of the viewers it is showing its screens to.
/// It has one of each for a viewer's to be, and two at once would be two voices in one
/// microphone, or one voice twice and a moment apart from a viewer that has two of its
/// screens. They are those of a viewer that has a screen opened up to work on, before one
/// that only watches, and of the lowest screen's first: the desktop's, where that is one.
mod devices {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// Each session that is shown a screen: whether it only watches, and which screen.
    static SHOWN: Mutex<BTreeMap<u64, (bool, u8)>> = Mutex::new(BTreeMap::new());

    /// `session` is shown `screen`, and only watches it or has it opened up. Says whether
    /// its viewer's are the ones taken, as things are.
    pub(super) fn taken_from(session: u64, screen: u8, watches: bool) -> bool {
        let mut shown = SHOWN.lock().unwrap();
        shown.insert(session, (watches, screen));
        first(&shown) == Some(session)
    }

    /// Whether `session`'s are the ones taken. (Not one that has yet to say what it is shown.)
    pub(super) fn are_taken_from(session: u64) -> bool {
        first(&SHOWN.lock().unwrap()) == Some(session)
    }

    /// `session` is shown nothing any more.
    pub(super) fn gone(session: u64) {
        SHOWN.lock().unwrap().remove(&session);
    }

    fn first(shown: &BTreeMap<u64, (bool, u8)>) -> Option<u64> {
        shown.iter().min_by_key(|(session, (watches, screen))| (*watches, *screen, **session)).map(|(session, _)| *session)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn one_viewers_camera_and_microphone_are_taken_at_a_time() {
            let shown = |sessions: &[(u64, bool, u8)]| sessions.iter().map(|(session, watches, screen)| (*session, (*watches, *screen))).collect::<BTreeMap<_, _>>();
            assert_eq!(first(&shown(&[])), None);
            // Tiles, all of them: the desktop's.
            assert_eq!(first(&shown(&[(7, true, 2), (8, true, 0), (9, true, 1)])), Some(8));
            // The one that's opened up, whichever screen it is.
            assert_eq!(first(&shown(&[(7, false, 2), (8, true, 0), (9, true, 1)])), Some(7));
            // Two viewers at work: the lower screen's.
            assert_eq!(first(&shown(&[(7, false, 2), (8, true, 0), (9, false, 1)])), Some(9));
            // With no desktop shown, the lowest screen there is.
            assert_eq!(first(&shown(&[(7, true, 2), (9, true, 1)])), Some(9));
        }
    }
}

fn clamp_u16(value: usize) -> u16 {
    value.min(u16::MAX as usize) as u16
}

fn clamp_u8(value: usize) -> u8 {
    value.min(u8::MAX as usize) as u8
}

impl Session {
    /// A session for a viewer that has shown it holds the access key and said hello.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: u64,
        client_name: String,
        request: VideoRequest,
        config: Arc<HostConfig>,
        extra_screens: u8,
        control: ControlSender,
        keys: SessionKeys,
        token: Vec<u8>,
        reached_at: Option<SocketAddr>,
        commands: mpsc::UnboundedSender<Command>,
        on_closed: OnClosed,
        on_asked: OnAsked,
    ) -> Arc<Self> {
        let mic_jitter = Arc::new(AudioJitterBuffer::new(1, 25.0));
        Arc::new_cyclic(|weak: &Weak<Session>| {
            let handlers = {
                let (frames, audio, stopped) = (weak.clone(), weak.clone(), weak.clone());
                CaptureHandlers {
                    on_frame: Box::new(move |buffer, micros| {
                        // Hop to our own thread so capture, idle refresh and encoder rebuilds are serialised.
                        if let Some(me) = frames.upgrade() {
                            let again = me.clone();
                            me.capture_queue.run(move || {
                                let mut video = again.video.lock().unwrap();
                                again.submit(&mut video, buffer, micros, FrameKind::Captured);
                            });
                        }
                    }),
                    on_audio: Box::new(move |sound| {
                        if let Some(me) = audio.upgrade() {
                            me.handle_system_audio(sound);
                        }
                    }),
                    on_stopped: Box::new(move |error| {
                        if let Some(me) = stopped.upgrade() {
                            me.close(Some(format!("Screen capture stopped: {error}")));
                        }
                    }),
                }
            };
            let source: Box<dyn FrameSource> = match config.source {
                HostSource::Screen => Box::new(ScreenCapturer::new(handlers)),
                // (Each screen its own colour, to tell them apart as hosts are.)
                HostSource::TestPattern { width, height, hue } => {
                    Box::new(TestPattern::new(width, height, (hue + 0.23 * f32::from(request.screen)).fract(), handlers))
                }
            };
            let ceiling = viewer_ceiling(&request);
            let clipboard = ClipboardSync::on(config.clipboard_name.as_deref());
            Session {
                id,
                client_name,
                screen: request.screen,
                extra_screens,
                config,
                control,
                keys,
                token,
                reached_at,
                phase: AtomicU8::new(AWAITING_MEDIA),
                settled: AtomicBool::new(false),
                transport: OnceLock::new(),
                media_peer: OnceLock::new(),
                commands,
                on_closed,
                on_asked,
                shared: Mutex::new(Shared {
                    request,
                    encoder: None,
                    in_flight: 0,
                    skipped_newest: false,
                    settled_stills: 0,
                    want_keyframe_now: false,
                    governor_encode_total: 0.0,
                    governor_encode_count: 0,
                    stream_fps: 60,
                    bitrate: fresh_bitrate(ceiling),
                    viewer_max_bitrate: ceiling,
                    stream_max_bitrate: ceiling,
                    stat_frames: 0,
                    stat_captured: 0,
                    stat_lost: 0,
                    stat_gaps: 0,
                    stat_bytes: 0,
                    stat_encode: RollingStat::new(120),
                    stat_window_start: Clock::now(),
                    stats: HostSessionStats::default(),
                }),
                video: Mutex::new(Video {
                    last_frame: None,
                    last_frame_micros: 0,
                    last_motion: 0.0,
                    last_submit: 0.0,
                    stills_left: 0,
                    stream_info_sent: None,
                    capture_spacing: 0.0,
                    governor_window_start: 0.0,
                    governor_frames: 0,
                    governor_lost: 0,
                    governor_lost_history: Vec::new(),
                    governor_slow_windows: 0,
                }),
                client_cursor: AtomicBool::new(false),
                source,
                capture_queue: Worker::new("remotemac.host.encode"),
                capture_work: Worker::new("remotemac.host.capture"),
                camera_queue: Worker::new("remotemac.host.camera"),
                injector: InputInjector::new(),
                cursor_monitor: CursorMonitor::new(),
                muted: AtomicBool::new(false),
                clipboard,
                held_input: Mutex::new(None),
                copy_looks: AtomicBool::new(false),
                audio_packetizer: Mutex::new(PcmPacketizer::new(2)),
                mic_output: AudioDeviceOutput::new(mic_jitter.clone()),
                mic_jitter,
                camera_feeder: VirtualCameraFeeder::new(),
                camera_wanted: AtomicBool::new(false),
                camera_decoder: Mutex::new(None),
            }
        })
    }

    pub(crate) fn stats(&self) -> HostSessionStats {
        self.shared.lock().unwrap().stats.clone()
    }

    pub(crate) fn media_peer(&self) -> Option<SocketAddr> {
        self.media_peer.get().copied()
    }

    /// Whether the session is over and has put this Mac back as it was.
    pub(crate) fn is_settled(&self) -> bool {
        self.settled.load(Ordering::Acquire)
    }

    fn phase(&self) -> u8 {
        self.phase.load(Ordering::Acquire)
    }

    fn streaming(&self) -> bool {
        self.phase() == STREAMING
    }

    /// End the session, telling the viewer why. From any thread.
    pub(crate) fn close(&self, reason: Option<String>) {
        let _ = self.commands.send(Command::Close(reason));
    }

    /// The displays have changed: what is captured, and where a click on it lands, may have too.
    pub(crate) fn displays_changed(&self) {
        let _ = self.commands.send(Command::DisplaysChanged);
    }

    /// What the viewer is told once it has said hello.
    pub(crate) fn welcome(&self, udp_port: u16) -> ControlMessage {
        ControlMessage::Welcome(Welcome {
            host_name: self.config.host_name.clone(),
            app_version: self.config.app_version.clone(),
            udp_port,
            session_token: self.token.clone(),
            has_virtual_camera: self.offers_devices() && (self.stands_in() || VirtualCameraFeeder::is_available()),
            has_virtual_mic: self.offers_devices() && (self.stands_in() || VirtualMic::is_available()),
            extra_screens: self.extra_screens,
            takes_asks: true,
        })
    }

    /// Whether the viewer's camera and microphone have anywhere to go here.
    fn offers_devices(&self) -> bool {
        self.config.uplink_devices || self.stands_in()
    }

    /// Whether stand-ins take the place of the camera and the microphone that may be installed.
    fn stands_in(&self) -> bool {
        self.config.stand_in_devices.is_some()
    }

    // MARK: The session's task

    /// Runs the session until it ends. `started` is when the viewer connected: it has eight
    /// seconds from then to be streaming.
    pub(crate) async fn run(self: Arc<Self>, mut reader: ControlReader, mut commands: mpsc::UnboundedReceiver<Command>, started: Instant) {
        let request = self.shared.lock().unwrap().request;
        let mut queue = Queue {
            request,
            display_request: None,
            fps_cap: None,
            fps_cap_viewport: 0,
            fps_retry_at: None,
            fps_retry_interval: 60.0,
            fps_retries_left: 4,
            fps_restored_at: f64::NEG_INFINITY,
            last_report: None,
            uplink_camera: false,
            uplink_mic: false,
            said_uplink: (false, false),
            takes_devices: false,
            last_demand: None,
            told_trouble: None,
            activity: None,
        };
        // Don't let half-open connections linger.
        let deadline = tokio::time::sleep_until(started + Duration::from_secs(8));
        tokio::pin!(deadline);
        let mut status: Option<tokio::time::Interval> = None;
        loop {
            tokio::select! {
                message = reader.read_message() => match message {
                    Ok(message) => self.handle(&mut queue, message),
                    Err(reason) => {
                        let text = match reason {
                            CloseReason::Local => None,
                            CloseReason::RemoteClosed => Some("Viewer disconnected".to_string()),
                            CloseReason::AuthenticationFailed => Some("Wrong access key".to_string()),
                            CloseReason::ProtocolViolation => Some("Protocol error".to_string()),
                            CloseReason::Network(message) => Some(message),
                        };
                        self.control.close();
                        self.teardown(&mut queue, text);
                    }
                },
                command = commands.recv() => match command {
                    Some(Command::Close(reason)) => self.finish(&mut queue, reason),
                    Some(Command::BeginStreaming) => {
                        self.begin_streaming(&mut queue);
                        let mut ticks = tokio::time::interval_at(Instant::now() + Duration::from_millis(250), Duration::from_millis(250));
                        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        status = Some(ticks);
                    }
                    Some(Command::LowerFrameRate) => self.lower_frame_rate(&mut queue),
                    Some(Command::DisplaysChanged) => self.reconfigure_capture(&mut queue),
                    None => self.finish(&mut queue, None),
                },
                _ = &mut deadline, if !self.streaming() => self.finish(&mut queue, Some("Handshake timed out".to_string())),
                _ = async { status.as_mut().expect("guarded").tick().await }, if status.is_some() => self.status_tick(&mut queue),
            }
            if self.phase() == CLOSED {
                break;
            }
        }
    }

    /// Say why (if there is a reason to give), close the connection behind it, and take
    /// everything down.
    fn finish(self: &Arc<Self>, queue: &mut Queue, reason: Option<String>) {
        if self.phase() == CLOSED {
            return;
        }
        if let Some(reason) = &reason {
            self.control.send(&ControlMessage::Bye { reason: reason.clone() });
        }
        // What has been queued is sent before the connection closes.
        self.control.close();
        self.teardown(queue, reason);
    }

    /// Offer a UDP flow to this session. If its first datagram proves it is this viewer's, the
    /// session takes the flow over, and the link for it is returned.
    pub(crate) fn accept_media(self: &Arc<Self>, socket: &Arc<UdpSocket>, peer: SocketAddr, first: &[u8]) -> Option<Arc<UdpLink>> {
        if self.phase() != AWAITING_MEDIA {
            return None;
        }
        let mut probe = Opener::new(&self.keys.receive, 1, false);
        let plain = probe.open(first).ok()?;
        if plain.len() != 1 + self.token.len() || plain[0] != 6 || plain[1..] != self.token[..] {
            return None;
        }
        self.phase.compare_exchange(AWAITING_MEDIA, STREAMING, Ordering::AcqRel, Ordering::Acquire).ok()?;
        let link = UdpLink::to_peer(socket.clone(), peer, self.reached_at);
        let _ = self.media_peer.set(peer);
        let weak = Arc::downgrade(self);
        let transport = MediaTransport::start(link.clone(), &self.keys, move |event| {
            if let Some(me) = weak.upgrade() {
                me.media_event(event);
            }
        });
        for _ in 0..3 {
            transport.send_session_packet(7, &[]);
        }
        let _ = self.transport.set(transport);
        let _ = self.commands.send(Command::BeginStreaming);
        Some(link)
    }

    /// What arrives from the viewer over the media transport: its camera and its microphone.
    fn media_event(self: &Arc<Self>, event: MediaEvent) {
        // Another viewer's are the ones this Mac takes: what this one sends is left.
        if matches!(event, MediaEvent::VideoFrame(_) | MediaEvent::Audio { .. }) && !devices::are_taken_from(self.id) {
            return;
        }
        match event {
            MediaEvent::VideoFrame(frame) => self.handle_camera_frame(frame.data),
            MediaEvent::NeedKeyframe => self.control.send(&ControlMessage::RequestKeyframe),
            MediaEvent::Audio { seq, payload, .. } => {
                self.mic_jitter.push_i16(seq, &payload);
                let mut peak: i16 = 0;
                for sample in payload.chunks_exact(2) {
                    let sample = i16::from_le_bytes([sample[0], sample[1]]);
                    peak = peak.max(if sample == i16::MIN { i16::MAX } else { sample.abs() });
                }
                if let Some(devices) = &self.config.stand_in_devices {
                    devices.mic_packets.fetch_add(1, Ordering::Relaxed);
                }
                let mut shared = self.shared.lock().unwrap();
                shared.stats.mic_packets += 1;
                shared.stats.mic_peak = (shared.stats.mic_peak * 0.98).max(peak as f32 / 32767.0);
            }
            MediaEvent::SessionPacket { .. } => {}
        }
    }

    // MARK: Input, and the clipboard it may depend on

    /// Does what the viewer typed, clicked or moved: now, or behind text of its that is still
    /// on its way to the clipboard. From the session's task.
    fn input(&self, event: InputEvent) {
        let mut held = self.held_input.lock().unwrap();
        match held.as_mut() {
            Some(waiting) if waiting.since.elapsed() < CLIPBOARD_WAIT => {
                waiting.events.push(event);
                return;
            }
            // Waited long enough: what was held goes first, as it came.
            Some(_) => {
                for event in held.take().map(|waiting| waiting.events).unwrap_or_default() {
                    self.inject(&event);
                }
            }
            None => {}
        }
        // Still under the lock, so nothing let go of meanwhile lands after this.
        self.inject(&event);
    }

    fn inject(&self, event: &InputEvent) {
        if self.config.inject_input {
            self.injector.handle(event);
        }
    }

    /// Text for the clipboard is on its way to the main thread: input waits behind it.
    fn hold_input(&self) {
        let mut held = self.held_input.lock().unwrap();
        match held.as_mut() {
            Some(waiting) => waiting.pending += 1,
            None => *held = Some(HeldInput { pending: 1, since: std::time::Instant::now(), events: Vec::new() }),
        }
    }

    /// The text is on the clipboard. Main thread.
    fn release_input(&self) {
        let mut held = self.held_input.lock().unwrap();
        let Some(waiting) = held.as_mut() else { return };
        waiting.pending = waiting.pending.saturating_sub(1);
        if waiting.pending == 0 {
            for event in held.take().map(|waiting| waiting.events).unwrap_or_default() {
                self.inject(&event);
            }
        }
    }

    /// The viewer may have copied something here (⌘C, ⌘X, a menu's Copy): it is looked for
    /// ahead of the timer, so that a paste on the viewer's Mac a moment later has it. From
    /// the session's task.
    fn look_for_a_copy(self: &Arc<Self>) {
        if !self.config.sync_clipboard || self.copy_looks.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            for wait in COPY_LOOKS {
                tokio::time::sleep(wait).await;
                let Some(me) = me.upgrade() else { return };
                if wait == COPY_LOOKS[COPY_LOOKS.len() - 1] {
                    me.copy_looks.store(false, Ordering::Release);
                }
                me.clipboard.look_soon();
            }
        });
    }

    // MARK: Control messages

    fn handle(self: &Arc<Self>, queue: &mut Queue, message: ControlMessage) {
        match message {
            ControlMessage::Input(event) => {
                self.shared.lock().unwrap().stats.input.count(&event);
                self.input(event);
                if may_copy(&event) {
                    self.look_for_a_copy();
                }
            }
            ControlMessage::RequestKeyframe => self.force_keyframe(),
            ControlMessage::VideoRequest(request) => {
                if request == queue.request {
                    return;
                }
                // A different picture may manage a frame rate the old one could not: let it try again.
                let viewport = request.viewport_width as usize * request.viewport_height as usize;
                let old = &queue.request;
                if queue.fps_cap.is_some()
                    && (request.max_fps != old.max_fps
                        || request.prefer_444 != old.prefer_444
                        || request.max_long_edge != old.max_long_edge
                        || request.display != old.display
                        || viewport * 10 < queue.fps_cap_viewport * 9)
                {
                    queue.fps_cap = None;
                    queue.fps_retry_at = None;
                    queue.fps_retry_interval = 60.0;
                    queue.fps_retries_left = 4;
                }
                queue.request = request;
                let ceiling = viewer_ceiling(&request);
                let raised = {
                    let mut shared = self.shared.lock().unwrap();
                    shared.request = request;
                    let raised = ceiling > shared.viewer_max_bitrate;
                    if raised {
                        // The viewer has gone from watching to working (a tile opened up): the
                        // stream starts over, as a new one does, instead of climbing from where a
                        // small picture left it. Refined once the new picture's size is known.
                        shared.viewer_max_bitrate = ceiling;
                        shared.stream_max_bitrate = ceiling;
                        shared.bitrate = fresh_bitrate(ceiling);
                    }
                    raised
                };
                if !raised {
                    self.set_bitrate_ceiling(Some(ceiling), None);
                }
                self.reconfigure_capture(queue);
            }
            ControlMessage::ReceiverReport(report) => self.handle_report(queue, report),
            ControlMessage::UplinkState { camera, microphone } => {
                queue.said_uplink = (camera, microphone);
                self.takes_devices(queue);
                self.set_uplink(queue, camera, microphone);
            }
            ControlMessage::Clipboard(text) => {
                if self.config.sync_clipboard {
                    self.hold_input();
                    let me = Arc::downgrade(self);
                    self.clipboard.apply_then(&text, move || {
                        if let Some(me) = me.upgrade() {
                            me.release_input();
                        }
                    });
                }
            }
            ControlMessage::Bye { .. } => self.finish(queue, Some("Viewer disconnected".to_string())),
            ControlMessage::Ask(ScreensAsk::Trouble) => queue.told_trouble = Some(String::new()),
            ControlMessage::Ask(ScreensAsk::Log) => {
                let log = remotemac_core::log::tail(LOG_SENT).unwrap_or_default();
                self.control.send(&ControlMessage::Log(log));
            }
            ControlMessage::Ask(ask) => (self.on_asked)(self, ask),
            _ => {}
        }
    }

    // MARK: Streaming

    fn capture_config(&self, queue: &Queue) -> CaptureConfig {
        let request = &queue.request;
        let (mut max_width, mut max_height) = (request.viewport_width as usize, request.viewport_height as usize);
        if request.max_long_edge > 0 {
            // Cap the long edge, keeping the viewport's aspect ratio.
            let long = max_width.max(max_height);
            if long > request.max_long_edge as usize {
                let factor = request.max_long_edge as f64 / long as f64;
                max_width = (max_width as f64 * factor) as usize;
                max_height = (max_height as f64 * factor) as usize;
            }
        }
        let client_cursor = request.client_side_cursor && CursorMonitor::is_supported();
        if client_cursor && !self.client_cursor.swap(client_cursor, Ordering::AcqRel) {
            // From now on the viewer draws the pointer, and has to be told what it looks like:
            // nothing it was "sent" while the pointer was in the picture ever went out.
            self.cursor_monitor.announce();
        } else {
            self.client_cursor.store(client_cursor, Ordering::Release);
        }
        // A viewer that asks for a few frames a second (a tile among many) gets a few; one that
        // is not looking at all gets the picture kept up to date and no more.
        let wanted = if request.max_fps < WATCHING_BELOW_FPS { (request.max_fps as usize).max(1) } else { (request.max_fps as usize).min(120) };
        let fps = if request.idle { 1 } else { wanted.min(queue.fps_cap.unwrap_or(120)) };
        self.shared.lock().unwrap().stream_fps = fps;
        CaptureConfig {
            max_width,
            max_height,
            fps,
            show_cursor: !client_cursor,
            pixel_format: if request.prefer_444 { PIXEL_FORMAT_BGRA } else { PIXEL_FORMAT_420V },
            audio: request.system_audio && !request.idle,
        }
    }

    /// The request to choose the display by. A viewer that goes from working to watching keeps
    /// the display that was made to fit it: it is the desktop it will come back to.
    fn display_request(&self, queue: &mut Queue) -> VideoRequest {
        if queue.request.max_fps >= WATCHING_BELOW_FPS || queue.display_request.is_none() {
            queue.display_request = Some(queue.request);
        }
        queue.display_request.expect("set just above")
    }

    /// Which display the viewer sees: this Mac's own (`None`), one made to fit the viewer,
    /// or, for a screen beside the desktop, the display that is that screen. An error if
    /// that one can't be made: there is nothing else to show in its place.
    fn prepare_display(&self, request: &VideoRequest, will_switch: &mut dyn FnMut()) -> Result<Option<u32>, String> {
        if !self.source.shows_a_display() {
            return Ok(None);
        }
        if self.screen == 0 {
            return Ok(HostDisplayManager::shared().prepare(request, self.id, will_switch));
        }
        // A viewer that is only watching says nothing of the room it would have.
        let fit = (request.max_fps >= WATCHING_BELOW_FPS).then_some(request);
        match HostDisplayManager::shared().prepare_extra(self.screen, fit, self.id) {
            Some(id) => Ok(Some(id)),
            None => Err(format!("This Mac couldn't make screen {} beside its desktop", self.screen + 1)),
        }
    }

    /// The most the stream may use: what the viewer allows, and no more than this picture can
    /// put to use.
    fn set_bitrate_ceiling(&self, viewer: Option<i64>, stream: Option<i64>) {
        let (current, encoder) = {
            let mut shared = self.shared.lock().unwrap();
            if let Some(viewer) = viewer {
                shared.viewer_max_bitrate = viewer;
            }
            if let Some(stream) = stream {
                shared.stream_max_bitrate = stream;
            }
            let maximum = shared.viewer_max_bitrate.min(shared.stream_max_bitrate);
            shared.bitrate.set_maximum(maximum);
            (shared.bitrate.current(), shared.encoder.clone())
        };
        if let Some(encoder) = encoder {
            encoder.set_bitrate(current);
        }
    }

    fn begin_streaming(self: &Arc<Self>, queue: &mut Queue) {
        queue.activity = Some(Activity::begin(&format!("RemoteMac session with {}", self.client_name)));
        if self.config.inject_input {
            self.injector.wake_display(); // a sleeping display captures as black
        }
        if self.config.mute_speakers {
            if !self.muted.swap(true, Ordering::AcqRel) {
                speakers::mute();
            }
        }

        let config = self.capture_config(queue);
        let request = self.display_request(queue);
        let me = self.clone();
        self.capture_work.run(move || {
            let display_id = match me.prepare_display(&request, &mut || {}) {
                Ok(display_id) => display_id,
                Err(why) => {
                    me.control.send(&ControlMessage::Bye { reason: why.clone() });
                    me.close(Some(why));
                    return;
                }
            };
            match me.source.start(config, display_id) {
                Ok(geometry) => {
                    me.injector.set_display_bounds(geometry.bounds);
                    info!("capture started {}x{} for {}", geometry.stream_width, geometry.stream_height, me.client_name);
                }
                Err(error) => {
                    me.control.send(&ControlMessage::Bye { reason: "Screen Recording permission is needed on the host".to_string() });
                    me.close(Some(format!("Screen capture failed: {error}")));
                }
            }
        });

        let shapes = Arc::downgrade(self);
        self.cursor_monitor.start(move |shape| {
            if let Some(me) = shapes.upgrade()
                && me.client_cursor.load(Ordering::Acquire)
            {
                me.control.send(&ControlMessage::CursorShape(shape));
            }
        });
        if self.config.sync_clipboard {
            let control = self.control.clone();
            self.clipboard.start(move |text| control.send(&ControlMessage::Clipboard(text)));
        }

        // Idle refresh: once the screen stops changing, keep re-encoding the last frame until
        // the encoder has nothing left to add, so text sharpens up to full quality instead of
        // staying at "motion" quality.
        let weak = Arc::downgrade(self);
        remotemac_net::runtime().spawn(async move {
            let mut ticks = tokio::time::interval_at(Instant::now() + Duration::from_millis(100), Duration::from_millis(30));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let Some(me) = weak.upgrade() else { break };
                if !me.streaming() {
                    break;
                }
                let again = me.clone();
                me.capture_queue.run(move || again.idle_tick());
            }
        });

        if self.config.uplink_devices
            && !self.stands_in()
            && let Some(feed) = VirtualMic::device(VirtualMic::FEED_UID)
        {
            let _ = self.mic_output.start(feed);
        }
    }

    fn reconfigure_capture(self: &Arc<Self>, queue: &mut Queue) {
        if !self.streaming() {
            return; // not capturing yet: the capture will be started to the request as it is then
        }
        let config = self.capture_config(queue);
        let request = self.display_request(queue);
        let me = self.clone();
        self.capture_work.run(move || {
            if !me.streaming() {
                return;
            }
            // A display made for the viewer follows its window.
            let mut restart = false;
            let prepared = me.prepare_display(&request, &mut || {
                // The desktop is moving to another display: the capture can't follow it across.
                me.source.stop();
                restart = true;
            });
            let display_id = match prepared {
                Ok(display_id) => display_id,
                Err(why) => {
                    me.control.send(&ControlMessage::Bye { reason: why.clone() });
                    me.close(Some(why));
                    return;
                }
            };
            let geometry = if restart {
                match me.source.start(config, display_id) {
                    Ok(geometry) => Some(geometry),
                    Err(error) => {
                        me.close(Some(format!("Screen capture failed: {error}")));
                        return;
                    }
                }
            } else {
                me.source.update(config, display_id).ok()
            };
            if let Some(geometry) = geometry {
                me.injector.set_display_bounds(geometry.bounds);
            }
            let again = me.clone();
            me.capture_queue.run(move || again.after_reconfigure(config));
        });
    }

    /// Capture queue: the capture has been changed. Before the first encoder exists there is
    /// nothing to change: it will be built to the request.
    fn after_reconfigure(self: &Arc<Self>, config: CaptureConfig) {
        let mut video = self.video.lock().unwrap();
        let Some(mut info) = video.stream_info_sent else { return };
        let (encoder, request) = {
            let shared = self.shared.lock().unwrap();
            (shared.encoder.clone(), shared.request)
        };
        let Some(encoder) = encoder else { return };
        if info.cursor_in_video == self.client_cursor.load(Ordering::Acquire) || encoder.settings().chroma444 != request.prefer_444 {
            // Chroma / cursor mode changed even if the size didn't: force a new encoder.
            drop(encoder);
            self.discard_encoder();
            if let Some(frame) = video.last_frame.clone() {
                self.submit(&mut video, frame, Clock::now_micros(), FrameKind::Still);
            }
            return;
        }
        // Same picture: no new encoder, but the viewer should know what changed around it — the
        // frame rate, or the display behind the picture. (A picture of a new size announces
        // itself with its first frame.)
        info.fps = clamp_u8(config.fps);
        if let Some(geometry) = self.source.geometry()
            && geometry.stream_width == info.width as usize
            && geometry.stream_height == info.height as usize
        {
            self.describe_display(&geometry, &mut info);
        }
        if video.stream_info_sent != Some(info) {
            video.stream_info_sent = Some(info);
            self.control.send(&ControlMessage::StreamInfo(info));
        }
        self.set_bitrate_ceiling(None, Some(bitrate_ceiling(info.width as usize, info.height as usize, config.fps)));
    }

    fn describe_display(&self, geometry: &Geometry, info: &mut StreamInfo) {
        info.display_points_width = clamp_u16(geometry.bounds.width as usize);
        info.display_points_height = clamp_u16(geometry.bounds.height as usize);
        info.display_refresh = clamp_u8(geometry.refresh_rate.round() as usize);
        info.display_made_for_viewer = self.made_for_viewer(geometry);
    }

    fn made_for_viewer(&self, geometry: &Geometry) -> bool {
        if !self.source.shows_a_display() {
            return false;
        }
        let made = match self.screen {
            0 => HostDisplayManager::current_id(),
            screen => HostDisplayManager::shared().extra_id(screen),
        };
        made != 0 && geometry.display_id == made
    }

    /// The encoder cannot keep up with the frames it is being given: go down to the next rate
    /// that divides the display's refresh evenly (120 → 60 → 40 → 30 on a 120 Hz display), so
    /// that frames arrive evenly spaced instead of being skipped here and there.
    fn lower_frame_rate(self: &Arc<Self>, queue: &mut Queue) {
        if !self.streaming() {
            return;
        }
        let refresh = self.source.geometry().map(|geometry| geometry.refresh_rate).unwrap_or(60.0);
        let current = (self.shared.lock().unwrap().stream_fps as f64).min(refresh);
        let divisor = ((refresh / current.max(1.0)).round() as usize).max(1) + 1;
        let next = (refresh / divisor as f64).round() as usize;
        if next < 24 {
            return;
        }
        queue.fps_cap = Some(next);
        queue.fps_cap_viewport = queue.request.viewport_width as usize * queue.request.viewport_height as usize;
        // Something else may just have been using the encoder (a video call, an export): try
        // the full rate again later — a few times, less and less often, then accept that this is
        // what the hardware does.
        let now = Clock::now();
        queue.fps_retry_interval = if now - queue.fps_restored_at < 20.0 { (queue.fps_retry_interval * 3.0).min(900.0) } else { 60.0 };
        queue.fps_retry_at = if queue.fps_retries_left > 0 { Some(now + queue.fps_retry_interval) } else { None };
        info!("encoder can't sustain {} fps at this size: streaming at {next} fps", current as usize);
        self.reconfigure_capture(queue);
    }

    /// From the status timer.
    fn retry_full_frame_rate_if_due(self: &Arc<Self>, queue: &mut Queue, now: f64) {
        if queue.fps_cap.is_none() {
            return;
        }
        let Some(at) = queue.fps_retry_at else { return };
        if now < at {
            return;
        }
        queue.fps_cap = None;
        queue.fps_retry_at = None;
        queue.fps_retries_left = queue.fps_retries_left.saturating_sub(1);
        queue.fps_restored_at = now;
        info!("trying the full frame rate again");
        self.reconfigure_capture(queue);
    }

    /// Tear the encoder down. Never while holding `shared`: invalidating waits for the
    /// encoder's output callback to finish, and that callback takes the lock.
    fn discard_encoder(&self) {
        let old = self.shared.lock().unwrap().encoder.take();
        if let Some(old) = old {
            old.invalidate();
        }
    }

    /// Capture queue.
    fn submit(self: &Arc<Self>, video: &mut Video, buffer: PixelBuffer, capture_micros: u64, kind: FrameKind) {
        if !self.streaming() {
            return;
        }
        if self.transport.get().is_none() {
            return;
        }
        let (width, height) = (buffer.width(), buffer.height());
        let now = Clock::now();
        if kind == FrameKind::Captured {
            // If the frame before this one is still waiting for the encoder, it never will go
            // in: it is lost.
            let (lost, stream_fps) = {
                let shared = self.shared.lock().unwrap();
                (shared.skipped_newest, shared.stream_fps)
            };
            self.governor_tick(video, now, lost);
            // The screen was changing on every frame and then missed a beat: the host's own
            // display (or the capture) stuttered, which no amount of care further along can undo.
            let spacing = if video.last_frame_micros > 0 { capture_micros.wrapping_sub(video.last_frame_micros) as f64 / 1e6 } else { 0.0 };
            let refresh = self.source.geometry().map(|geometry| geometry.refresh_rate).unwrap_or(60.0);
            let interval = 1.0 / (stream_fps as f64).min(refresh).max(1.0);
            let gap = video.capture_spacing > 0.0 && video.capture_spacing < interval * 1.4 && spacing > interval * 1.7 && spacing < 0.05;
            video.capture_spacing = spacing;
            {
                let mut shared = self.shared.lock().unwrap();
                shared.stat_captured += 1;
                if lost {
                    shared.stat_lost += 1;
                }
                if gap {
                    shared.stat_gaps += 1;
                }
            }
            video.last_frame = Some(buffer.clone());
            video.last_frame_micros = capture_micros;
            video.last_motion = now;
            video.stills_left = MAX_STILLS;
        }

        let mut current = self.shared.lock().unwrap().encoder.clone();
        let fits = current.as_ref().is_some_and(|encoder| {
            let settings = encoder.settings();
            settings.width == width && settings.height == height
        });
        if !fits {
            if let Some(old) = current.take() {
                old.invalidate();
            }
            let ceiling;
            let (fps, start_bitrate, prefer_444, viewer_max) = {
                let mut shared = self.shared.lock().unwrap();
                ceiling = bitrate_ceiling(width, height, shared.stream_fps);
                shared.stream_max_bitrate = ceiling;
                let maximum = shared.viewer_max_bitrate.min(ceiling);
                shared.bitrate.set_maximum(maximum);
                (shared.stream_fps, shared.bitrate.current(), shared.request.prefer_444, shared.viewer_max_bitrate)
            };
            let settings = EncoderSettings { width, height, fps, bitrate: start_bitrate, codec: VideoCodec::Hevc, chroma444: prefer_444 };
            // A re-encode this small means the encoder has nothing left to add: the picture is
            // as sharp as it gets.
            let settled_bytes = width * height / 2300 + 300;
            let (encoded, dropped) = (Arc::downgrade(self), Arc::downgrade(self));
            let fresh = VideoEncoder::new(
                settings,
                move |frame: EncodedFrame| {
                    let Some(me) = encoded.upgrade() else { return };
                    let (size, still, encode_millis) = (frame.payload.len(), frame.still, frame.encode_millis);
                    if let Some(transport) = me.transport.get() {
                        transport.send_video_frame(frame.payload, frame.keyframe);
                    }
                    let retry = {
                        let mut shared = me.shared.lock().unwrap();
                        shared.in_flight = shared.in_flight.saturating_sub(1);
                        if !still {
                            shared.stat_frames += 1;
                        }
                        shared.stat_bytes += size;
                        shared.stat_encode.add(encode_millis);
                        if still {
                            shared.settled_stills = if size <= settled_bytes { shared.settled_stills + 1 } else { 0 };
                        } else {
                            shared.governor_encode_total += encode_millis;
                            shared.governor_encode_count += 1;
                        }
                        shared.skipped_newest
                    };
                    if retry {
                        let again = me.clone();
                        me.capture_queue.run(move || again.retry_skipped());
                    }
                },
                move || {
                    let Some(me) = dropped.upgrade() else { return };
                    let retry = {
                        let mut shared = me.shared.lock().unwrap();
                        shared.in_flight = shared.in_flight.saturating_sub(1);
                        shared.stat_lost += 1;
                        shared.skipped_newest
                    };
                    if retry {
                        let again = me.clone();
                        me.capture_queue.run(move || again.retry_skipped());
                    }
                },
            );
            let fresh = match fresh {
                Ok(fresh) => Arc::new(fresh),
                Err(error) => {
                    remotemac_core::error!("could not create encoder for {width}x{height}: {error}");
                    self.shared.lock().unwrap().encoder = None;
                    return;
                }
            };
            {
                let mut shared = self.shared.lock().unwrap();
                shared.encoder = Some(fresh.clone());
                shared.in_flight = 0;
                shared.settled_stills = 0;
            }
            let mut info = StreamInfo {
                width: clamp_u16(width),
                height: clamp_u16(height),
                display_points_width: clamp_u16(width),
                display_points_height: clamp_u16(height),
                fps: clamp_u8(fps),
                codec: VideoCodec::Hevc,
                chroma_444: fresh.chroma444(),
                cursor_in_video: !self.client_cursor.load(Ordering::Acquire),
                display_refresh: 0,
                display_made_for_viewer: false,
            };
            if let Some(geometry) = self.source.geometry() {
                self.describe_display(&geometry, &mut info);
            }
            video.stream_info_sent = Some(info);
            self.control.send(&ControlMessage::StreamInfo(info));
            info!(
                "encoder {width}x{height} @{fps} 4:4:4={} bitrate={} kbps (up to {})",
                fresh.chroma444(),
                start_bitrate / 1000,
                viewer_max.min(ceiling) / 1000
            );
            current = Some(fresh);
        }
        let Some(encoder) = current else { return };

        // If the encoder is falling behind, skip this frame rather than queueing latency. The
        // newest skipped frame goes in as soon as there is room (see `retry_skipped`).
        let busy = {
            let mut shared = self.shared.lock().unwrap();
            if shared.in_flight >= MAX_IN_FLIGHT {
                if kind != FrameKind::Still {
                    shared.skipped_newest = true;
                }
                true
            } else {
                shared.in_flight += 1;
                if kind != FrameKind::Still {
                    shared.skipped_newest = false;
                    shared.settled_stills = 0;
                }
                shared.want_keyframe_now = false; // a requested keyframe rides on whatever is encoded next
                false
            }
        };
        if busy {
            return;
        }
        video.last_submit = now;
        if !encoder.encode(&buffer, capture_micros, kind == FrameKind::Still) {
            let mut shared = self.shared.lock().unwrap();
            shared.in_flight = shared.in_flight.saturating_sub(1);
        }
    }

    /// Capture queue, when the encoder has finished a frame while the newest one was waiting.
    fn retry_skipped(self: &Arc<Self>) {
        if !self.shared.lock().unwrap().skipped_newest {
            return;
        }
        let mut video = self.video.lock().unwrap();
        let Some(frame) = video.last_frame.clone() else { return };
        let micros = video.last_frame_micros;
        self.submit(&mut video, frame, micros, FrameKind::Retry);
    }

    /// Capture queue, for every captured frame, to notice a frame rate the encoder can't sustain
    /// at this picture size. Two signs: frames being lost second after second (the odd one is
    /// harmless), and frames spending well over a frame interval inside the encoder, which means
    /// they are queueing in it.
    fn governor_tick(&self, video: &mut Video, now: f64, lost: bool) {
        if video.governor_window_start == 0.0 {
            video.governor_window_start = now;
        }
        video.governor_frames += 1;
        if lost {
            video.governor_lost += 1;
        }
        let elapsed = now - video.governor_window_start;
        if elapsed < 1.0 {
            return;
        }
        let (encode_total, encode_count) = {
            let mut shared = self.shared.lock().unwrap();
            let taken = (shared.governor_encode_total, shared.governor_encode_count);
            shared.governor_encode_total = 0.0;
            shared.governor_encode_count = 0;
            taken
        };
        let interval = elapsed / video.governor_frames as f64 * 1000.0;
        let slow = video.governor_frames >= 20 && encode_count >= 20 && encode_total / encode_count as f64 > interval * 1.6;
        video.governor_slow_windows = if slow { video.governor_slow_windows + 1 } else { 0 };
        video.governor_lost_history.push(video.governor_lost);
        if video.governor_lost_history.len() > 10 {
            video.governor_lost_history.remove(0);
        }
        video.governor_window_start = now;
        video.governor_frames = 0;
        video.governor_lost = 0;

        let history = &video.governor_lost_history;
        let persistent = history.len() >= 2 && history[history.len() - 2..].iter().all(|&lost| lost >= 2);
        let chronic = history.iter().sum::<usize>() >= 6 && history.iter().filter(|&&lost| lost > 0).count() >= 4;
        if persistent || chronic || video.governor_slow_windows >= 2 {
            video.governor_lost_history.clear();
            video.governor_slow_windows = 0;
            let _ = self.commands.send(Command::LowerFrameRate);
        }
    }

    /// Capture queue.
    fn idle_tick(self: &Arc<Self>) {
        if !self.streaming() {
            return;
        }
        let mut video = self.video.lock().unwrap();
        let Some(frame) = video.last_frame.clone() else { return };
        let (key_now, encoder_idle, settled, nobody_looking) = {
            let shared = self.shared.lock().unwrap();
            (shared.want_keyframe_now, shared.in_flight == 0, shared.settled_stills, shared.request.idle)
        };
        let now = Clock::now();
        if key_now {
            // A keyframe was requested while the screen is static: nothing else would carry it.
            if now - video.last_submit > 0.03 {
                self.submit(&mut video, frame, Clock::now_micros(), FrameKind::Still);
            }
            return;
        }
        // The screen has stopped changing: encode the same picture again, one at a time, until
        // the encoder has nothing left to add. This is what brings text from "motion" quality to
        // pin sharp. (Not for a viewer that is not looking: it will ask for a keyframe when it is.)
        if nobody_looking || video.stills_left == 0 || !encoder_idle || now - video.last_motion <= 0.1 {
            return;
        }
        if settled >= 2 {
            video.stills_left = 0;
            return;
        }
        video.stills_left -= 1;
        self.submit(&mut video, frame, Clock::now_micros(), FrameKind::Still);
    }

    fn force_keyframe(&self) {
        let mut shared = self.shared.lock().unwrap();
        if let Some(encoder) = &shared.encoder {
            encoder.request_keyframe();
        }
        shared.want_keyframe_now = true;
    }

    /// On the capture's audio thread.
    fn handle_system_audio(&self, sound: SystemAudio<'_>) {
        if !self.streaming() {
            return;
        }
        let Some(transport) = self.transport.get() else { return };
        let mut packetizer = self.audio_packetizer.lock().unwrap();
        let emit = |data: &[u8], timestamp: u32| transport.send_audio(data, timestamp);
        match sound {
            SystemAudio::Planar(planes) => {
                let frames = planes.iter().map(|plane| plane.len()).min().unwrap_or(0);
                if frames > 0 {
                    packetizer.append_planar(planes, frames, emit);
                }
            }
            SystemAudio::Interleaved(samples) => {
                if !samples.is_empty() {
                    packetizer.append_interleaved(samples, emit);
                }
            }
        }
    }

    // MARK: Uplink (the viewer's camera and microphone)

    /// Whether this viewer's camera and microphone are the ones this Mac takes, as things are
    /// (see [`devices`]). When that changes, what it says it sends is taken up or let go.
    fn takes_devices(self: &Arc<Self>, queue: &mut Queue) -> bool {
        let takes = devices::taken_from(self.id, self.screen, queue.request.max_fps < WATCHING_BELOW_FPS);
        if takes != queue.takes_devices {
            queue.takes_devices = takes;
            let (camera, microphone) = queue.said_uplink;
            self.set_uplink(queue, camera, microphone);
        }
        takes
    }

    fn set_uplink(self: &Arc<Self>, queue: &mut Queue, camera: bool, microphone: bool) {
        // A viewer that sends what was not offered is not listened to, nor one that sends
        // while another's are taken.
        let taken = self.offers_devices() && queue.takes_devices;
        let (camera, microphone) = (camera && taken, microphone && taken);
        if camera != queue.uplink_camera {
            queue.uplink_camera = camera;
            let me = self.clone();
            self.camera_queue.run(move || {
                if camera {
                    if !me.stands_in() {
                        me.camera_feeder.start();
                    }
                } else {
                    me.camera_feeder.stop();
                    let decoder = me.camera_decoder.lock().unwrap().take();
                    if let Some(decoder) = decoder {
                        decoder.invalidate();
                    }
                }
            });
        }
        if microphone != queue.uplink_mic {
            queue.uplink_mic = microphone;
            if !microphone {
                self.mic_jitter.reset();
            }
        }
        let mut shared = self.shared.lock().unwrap();
        shared.stats.camera_active = camera;
        shared.stats.mic_active = microphone;
    }

    fn handle_camera_frame(self: &Arc<Self>, payload: Vec<u8>) {
        let me = self.clone();
        self.camera_queue.run(move || {
            let mut decoder = me.camera_decoder.lock().unwrap();
            if decoder.is_none() {
                let (decoded, failed) = (Arc::downgrade(&me), Arc::downgrade(&me));
                *decoder = Some(VideoDecoder::new(
                    Some(PIXEL_FORMAT_420V),
                    move |frame| {
                        if let Some(me) = decoded.upgrade() {
                            if let Some(devices) = &me.config.stand_in_devices {
                                devices.camera_frames.fetch_add(1, Ordering::Relaxed);
                                return;
                            }
                            let again = me.clone();
                            me.camera_queue.run(move || again.camera_feeder.send(&frame.pixel_buffer));
                        }
                    },
                    move || {
                        if let Some(me) = failed.upgrade() {
                            if let Some(transport) = me.transport.get() {
                                transport.resync_incoming_video();
                            }
                            me.control.send(&ControlMessage::RequestKeyframe);
                        }
                    },
                ));
            }
            if !me.stands_in() && !me.camera_feeder.start() {
                return; // extension not installed: nothing to feed
            }
            if let Some(decoder) = decoder.as_ref() {
                decoder.decode(&payload);
            }
        });
    }

    // MARK: Feedback

    fn handle_report(&self, queue: &mut Queue, report: ReceiverReport) {
        let last = queue.last_report.replace(report);
        let Some(last) = last else { return };
        let received = report.packets_received.wrapping_sub(last.packets_received) as f64;
        let lost = report.packets_lost.wrapping_sub(last.packets_lost) as f64;
        let loss = if received + lost > 20.0 { lost / (received + lost) } else { 0.0 };
        let (new_rate, encoder) = {
            let mut shared = self.shared.lock().unwrap();
            shared.stats.rtt_ms = report.rtt_ms as f64;
            (shared.bitrate.update(loss, report.excess_delay_ms as f64, Clock::now()), shared.encoder.clone())
        };
        if let (Some(rate), Some(encoder)) = (new_rate, encoder) {
            encoder.set_bitrate(rate);
        }
    }

    fn status_tick(self: &Arc<Self>, queue: &mut Queue) {
        if !self.streaming() {
            return;
        }
        if self.transport.get().is_some_and(|transport| transport.silence() > 6.0) {
            self.finish(queue, Some("Viewer stopped responding".to_string()));
            return;
        }
        let now = Clock::now();
        self.retry_full_frame_rate_if_due(queue, now);
        let geometry = self.source.geometry();
        let made_for_viewer = geometry.as_ref().is_some_and(|geometry| self.made_for_viewer(geometry));
        let report = {
            let mut shared = self.shared.lock().unwrap();
            let elapsed = now - shared.stat_window_start;
            if elapsed >= 1.0 {
                let report = HostReport {
                    captured_fps: (shared.stat_captured as f64 / elapsed) as f32,
                    sent_fps: (shared.stat_frames as f64 / elapsed) as f32,
                    lost_fps: (shared.stat_lost as f64 / elapsed) as f32,
                    encode_ms: shared.stat_encode.percentile(0.5) as f32,
                    capture_gaps: (shared.stat_gaps as f64 / elapsed) as f32,
                };
                shared.stats.fps = shared.stat_frames as f64 / elapsed;
                shared.stats.captured_fps = shared.stat_captured as f64 / elapsed;
                shared.stats.lost_fps = shared.stat_lost as f64 / elapsed;
                shared.stats.bitrate_mbps = shared.stat_bytes as f64 * 8.0 / elapsed / 1e6;
                shared.stats.encode_ms = shared.stat_encode.percentile(0.5);
                shared.stats.target_mbps = shared.bitrate.current() as f64 / 1e6;
                let (width, height) = shared.encoder.as_ref().map(|encoder| (encoder.settings().width, encoder.settings().height)).unwrap_or((0, 0));
                shared.stats.width = width;
                shared.stats.height = height;
                if let Some(geometry) = &geometry {
                    shared.stats.display_hz = geometry.refresh_rate.round() as usize;
                    shared.stats.display_made_for_viewer = made_for_viewer;
                }
                shared.stat_captured = 0;
                shared.stat_lost = 0;
                shared.stat_gaps = 0;
                shared.stat_frames = 0;
                shared.stat_bytes = 0;
                shared.stat_window_start = now;
                Some(report)
            } else {
                None
            }
        };
        if let Some(report) = report {
            self.control.send(&ControlMessage::HostReport(report));
        }
        if let Some(told) = &mut queue.told_trouble {
            let trouble = if self.source.shows_a_display() { HostDisplayManager::shared().trouble() } else { None }.unwrap_or_default();
            if *told != trouble {
                self.control.send(&ControlMessage::Trouble(trouble.clone()));
                *told = trouble;
            }
        }
        // Tell the viewer when an app here opens (or closes) the virtual camera / microphone,
        // so it can switch its real devices on only while they are wanted: of this viewer,
        // which they aren't while another's are the ones taken.
        let takes = self.takes_devices(queue);
        let demand = match &self.config.stand_in_devices {
            Some(devices) => (devices.camera_wanted.load(Ordering::Relaxed), devices.mic_wanted.load(Ordering::Relaxed)),
            None => {
                let offered = self.config.uplink_devices;
                if offered {
                    let me = self.clone();
                    self.camera_queue.run(move || me.camera_wanted.store(me.camera_feeder.is_wanted(), Ordering::Release));
                }
                (offered && self.camera_wanted.load(Ordering::Acquire), offered && VirtualMic::is_in_use())
            }
        };
        let demand = (demand.0 && takes, demand.1 && takes);
        if queue.last_demand != Some(demand) {
            queue.last_demand = Some(demand);
            self.control.send(&ControlMessage::DeviceDemand { camera: demand.0, microphone: demand.1 });
        }
    }

    // MARK: Teardown

    fn teardown(self: &Arc<Self>, queue: &mut Queue, reason: Option<String>) {
        let previous = self.phase.swap(CLOSED, Ordering::AcqRel);
        if previous == CLOSED {
            return;
        }
        if let Some(transport) = self.transport.get() {
            transport.close();
        }
        devices::gone(self.id);
        if previous == STREAMING {
            if self.config.inject_input {
                self.injector.release_all();
            }
            if self.muted.swap(false, Ordering::AcqRel) {
                speakers::restore();
            }
            self.mic_output.stop();
            let me = self.clone();
            self.capture_work.run(move || {
                me.source.stop();
                if me.source.shows_a_display() {
                    match me.screen {
                        0 => HostDisplayManager::shared().release(me.id),
                        screen => HostDisplayManager::shared().release_extra(screen, me.id),
                    }
                }
            });
            let me = self.clone();
            self.capture_queue.run(move || {
                me.discard_encoder();
                me.video.lock().unwrap().last_frame = None;
            });
            let me = self.clone();
            self.camera_queue.run(move || {
                me.camera_feeder.stop();
                let decoder = me.camera_decoder.lock().unwrap().take();
                if let Some(decoder) = decoder {
                    decoder.invalidate();
                }
            });
            self.cursor_monitor.stop();
            self.clipboard.stop();
        }
        queue.activity = None;
        self.settled.store(true, Ordering::Release);
        (self.on_closed)(self, reason);
    }
}
