//! One connection from this Mac to a host: receives and shows its screen, plays its sound,
//! sends keyboard and pointer input, and (when wanted) this Mac's camera and microphone.
//! (Port of `ViewerSession` in `App/Sources/Viewer/ViewerSession.swift`, with reconnection, and
//! with the tile and expanded ways of being shown.)

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use remotemac_core::{
    Clock, ControlMessage, DelayEstimator, Hello, HostReport, InputEvent, MediaEvent, ReceiverReport, RemoteDisplayChoice, RollingStat, ScreensAsk,
    StreamInfo, VideoRequest, Welcome,
};
use remotemac_macos::codec::{VideoDecoder, VideoFrameInfo};
use remotemac_macos::presenter::{Presented, Surface};
use remotemac_macos::system;
use remotemac_macos::view::Viewport;
use remotemac_net::{CloseReason, ControlChannel, ControlSender, MediaTransport, UdpLink, discovery};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{Event, Inner, Mode, Reason, SessionId, State, Stats, Target, Uplink, ViewerSettings};

enum Command {
    Close,
    /// The host answered on the media flow.
    MediaBound,
    /// The expanded picture's request is due (see [`Session::set_mode`]).
    SendRequest,
}

/// How one attempt at a connection ended.
enum Outcome {
    /// For good.
    Closed(Reason),
    /// Worth trying again. `was_live`: it had got as far as showing a picture.
    Lost { why: String, was_live: bool },
}

/// A connection that is up: what is needed to send on it.
struct Link {
    control: ControlSender,
    transport: Arc<MediaTransport>,
}

struct Shared {
    mode: Mode,
    hidden: bool,
    /// The room the screen has, as its view last said.
    viewport: Option<Viewport>,
    camera_mode: Uplink,
    mic_mode: Uplink,
    host_has_camera: bool,
    host_has_mic: bool,
    host_takes_asks: bool,
    host_wants_camera: bool,
    host_wants_mic: bool,
    /// What the host was last told is being sent.
    reported: (bool, bool),
    live: bool,
    link: Option<Link>,
    last_sent_request: Option<VideoRequest>,
    stream: Option<StreamInfo>,
    /// The expanded picture's first request is waiting for its view to say how much room it has.
    expanding: bool,
}

/// What the presenting thread and the statistics share.
struct Counters {
    frame_count: usize,
    decoded_count: usize,
    hitch_count: usize,
    latency: RollingStat,
    decode_times: RollingStat,
    waits: RollingStat,
    intervals: RollingStat,
    last_glass: f64,
    last_shown_capture: f64,
    refresh_period: f64,
    clock_offset_micros: i64,
    host_report: Option<HostReport>,
    pending_width: usize,
    pending_height: usize,
}

pub(crate) struct Session {
    id: u64,
    target: Target,
    /// Which of the Mac's screens: 0 its desktop, 1 and up a screen of its own beside it.
    screen: u8,
    access_key: String,
    viewer: Weak<Inner>,
    surface: Surface,
    shared: Mutex<Shared>,
    counters: Mutex<Counters>,
    commands: mpsc::UnboundedSender<Command>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<Command>>>,
    closing: AtomicBool,
}

/// What one attempt at a connection needs while it lasts.
struct Attempt {
    transport: OnceLock<Arc<MediaTransport>>,
    decoder: OnceLock<VideoDecoder>,
    delay: Mutex<DelayEstimator>,
}

impl Session {
    /// On the main thread (it makes the layer the picture appears in).
    pub(crate) fn new(id: u64, target: Target, access_key: String, screen: u8, viewer: &Arc<Inner>) -> Arc<Session> {
        let (commands, receiver) = mpsc::unbounded_channel();
        let settings = viewer.settings();
        Arc::new_cyclic(|weak: &Weak<Session>| {
            let (presented, failed) = (weak.clone(), weak.clone());
            let surface = viewer.presenter().surface(
                move |shown| {
                    if let Some(session) = presented.upgrade() {
                        session.frame_presented(shown);
                    }
                },
                move || {
                    if let Some(session) = failed.upgrade() {
                        session.request_keyframe();
                    }
                },
            );
            surface.set_smooth(settings.smooth_playout);
            Session {
                id,
                target,
                screen,
                access_key,
                viewer: Arc::downgrade(viewer),
                surface,
                shared: Mutex::new(Shared {
                    mode: Mode::Tile,
                    hidden: true,
                    viewport: None,
                    camera_mode: Uplink::Auto,
                    mic_mode: Uplink::Auto,
                    host_has_camera: false,
                    host_has_mic: false,
                host_takes_asks: false,
                    host_wants_camera: false,
                    host_wants_mic: false,
                    reported: (false, false),
                    live: false,
                    link: None,
                    last_sent_request: None,
                    stream: None,
                    expanding: false,
                }),
                counters: Mutex::new(Counters {
                    frame_count: 0,
                    decoded_count: 0,
                    hitch_count: 0,
                    latency: RollingStat::new(240),
                    decode_times: RollingStat::new(240),
                    waits: RollingStat::new(240),
                    intervals: RollingStat::new(240),
                    last_glass: 0.0,
                    last_shown_capture: 0.0,
                    refresh_period: 0.0,
                    clock_offset_micros: 0,
                    host_report: None,
                    pending_width: 0,
                    pending_height: 0,
                }),
                commands,
                receiver: Mutex::new(Some(receiver)),
                closing: AtomicBool::new(false),
            }
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn surface(&self) -> &Surface {
        &self.surface
    }

    pub(crate) fn mode(&self) -> Mode {
        self.shared.lock().unwrap().mode
    }

    pub(crate) fn is_live(&self) -> bool {
        self.shared.lock().unwrap().live
    }

    pub(crate) fn transport(&self) -> Option<Arc<MediaTransport>> {
        let shared = self.shared.lock().unwrap();
        if !shared.live {
            return None;
        }
        shared.link.as_ref().map(|link| link.transport.clone())
    }

    fn emit(&self, event: Event) {
        if let Some(viewer) = self.viewer.upgrade() {
            viewer.emit(SessionId(self.id), event);
        }
    }

    fn send(&self, message: &ControlMessage) {
        if let Some(link) = &self.shared.lock().unwrap().link {
            link.control.send(message);
        }
    }

    /// Begin connecting.
    pub(crate) fn start(self: &Arc<Self>) {
        let Some(receiver) = self.receiver.lock().unwrap().take() else { return };
        remotemac_net::runtime().spawn(self.clone().run(receiver));
    }

    /// End the session. From any thread.
    pub(crate) fn close(&self) {
        self.closing.store(true, Ordering::Release);
        let _ = self.commands.send(Command::Close);
    }

    // MARK: How it is shown

    /// Whether anyone can see the picture: it is somewhere, and the stage it is on is in sight.
    fn in_sight(&self, shared: &Shared) -> bool {
        !shared.hidden && !self.viewer.upgrade().is_none_or(|viewer| viewer.is_hidden())
    }

    /// What to ask the host for, as things are.
    fn current_request(&self, shared: &Shared, settings: &ViewerSettings) -> VideoRequest {
        let room = shared.viewport;
        let scale = room.map(|room| room.scale.clamp(1, 255) as u8).unwrap_or(2);
        let idle = !self.in_sight(shared);
        match shared.mode {
            Mode::Expanded => {
                let (wide, high) = room.map(|room| (room.pixels_wide, room.pixels_high)).unwrap_or((1920, 1080));
                // Automatic: every frame this screen can show. And never more than it can show,
                // whatever was chosen: the extra frames would only be thrown away here, unevenly.
                let shows = room.map(|room| room.display_fps).unwrap_or(60).clamp(30, 120);
                let fps = if settings.max_fps == 0 { shows } else { settings.max_fps.clamp(15, shows) };
                VideoRequest {
                    viewport_width: wide.min(u16::MAX as usize) as u16,
                    viewport_height: high.min(u16::MAX as usize) as u16,
                    max_fps: fps as u8,
                    max_bitrate_kbps: (settings.max_bitrate_mbps * 1000) as u32,
                    prefer_444: settings.chroma444,
                    client_side_cursor: true,
                    max_long_edge: settings.max_long_edge,
                    viewport_scale: scale,
                    display: settings.display,
                    system_audio: settings.play_audio,
                    idle,
                    screen: self.screen,
                }
            }
            // A tile: a small picture a few times a second, with the pointer drawn into it (it
            // is to be looked at), and no sound. The host shows its own display until the tile
            // has been opened up once, and after that leaves whichever it was showing.
            Mode::Tile => VideoRequest {
                viewport_width: settings.tile_long_edge.max(64),
                viewport_height: settings.tile_long_edge.max(64),
                max_fps: settings.tile_fps.clamp(1, 14),
                max_bitrate_kbps: settings.tile_bitrate_kbps.max(250),
                prefer_444: false,
                client_side_cursor: false,
                max_long_edge: settings.tile_long_edge.max(64),
                viewport_scale: scale,
                display: RemoteDisplayChoice::HostsOwn,
                system_audio: false,
                idle,
                screen: self.screen,
            },
        }
    }

    /// Tell the host what is wanted now, if that is not what it was last told. `fresh`: ask for
    /// a whole new picture with it (it is about to be looked at again, or looked at larger).
    fn send_request_if_changed(&self, fresh: bool) {
        let Some(viewer) = self.viewer.upgrade() else { return };
        let settings = viewer.settings();
        let mut shared = self.shared.lock().unwrap();
        if shared.link.is_none() || shared.expanding {
            return;
        }
        let request = self.current_request(&shared, &settings);
        if shared.last_sent_request == Some(request) {
            return;
        }
        shared.last_sent_request = Some(request);
        if let Some(link) = &shared.link {
            link.control.send(&ControlMessage::VideoRequest(request));
            if fresh {
                link.control.send(&ControlMessage::RequestKeyframe);
            }
        }
    }

    /// Keep the picture going only while it can be seen.
    fn show_or_rest(&self) {
        let in_sight = self.in_sight(&self.shared.lock().unwrap());
        if in_sight { self.surface.start() } else { self.surface.stop() }
    }

    pub(crate) fn set_hidden(&self, hidden: bool) {
        {
            let mut shared = self.shared.lock().unwrap();
            if shared.hidden == hidden {
                return;
            }
            shared.hidden = hidden;
        }
        self.show_or_rest();
        self.send_request_if_changed(!hidden);
    }

    /// The whole stage has come into sight or gone out of it.
    pub(crate) fn visibility_changed(&self) {
        self.show_or_rest();
        let in_sight = self.in_sight(&self.shared.lock().unwrap());
        self.send_request_if_changed(in_sight);
    }

    pub(crate) fn set_mode(self: &Arc<Self>, mode: Mode) {
        {
            let mut shared = self.shared.lock().unwrap();
            if shared.mode == mode {
                return;
            }
            shared.mode = mode;
            // Opening a tile up, its view is about to be given more room, and says how much a
            // moment after it has it: the request waits for that, rather than asking the host
            // for a display the shape of a tile first. (Not for ever: the room may not change.)
            shared.expanding = mode == Mode::Expanded;
        }
        if mode == Mode::Expanded {
            let commands = self.commands.clone();
            remotemac_net::runtime().spawn(async move {
                tokio::time::sleep(Duration::from_millis(350)).await;
                let _ = commands.send(Command::SendRequest);
            });
        } else {
            self.send_request_if_changed(true);
        }
    }

    /// The screen's view says how much room it has (already debounced).
    pub(crate) fn viewport_changed(&self, room: Viewport) {
        if room.pixels_wide < 64 || room.pixels_high < 64 {
            return;
        }
        let was_expanding = {
            let mut shared = self.shared.lock().unwrap();
            shared.viewport = Some(room);
            std::mem::take(&mut shared.expanding)
        };
        self.send_request_if_changed(was_expanding);
    }

    pub(crate) fn settings_changed(&self, old: &ViewerSettings, new: &ViewerSettings) {
        if old.smooth_playout != new.smooth_playout {
            self.surface.set_smooth(new.smooth_playout);
        }
        self.send_request_if_changed(false);
    }

    pub(crate) fn request_keyframe(&self) {
        self.send(&ControlMessage::RequestKeyframe);
    }

    // MARK: Input and clipboard

    /// Something typed, clicked or moved on the expanded picture. Main thread.
    pub(crate) fn send_input(&self, event: InputEvent) {
        let viewer = self.viewer.upgrade();
        let view_only = viewer.as_ref().is_none_or(|viewer| viewer.settings().view_only);
        {
            let shared = self.shared.lock().unwrap();
            if !shared.live || view_only || shared.mode != Mode::Expanded {
                return;
            }
        }
        // A key or a button going down may be a paste: what was copied here goes ahead of it.
        // (Not under the lock: sending the text takes it.)
        if let Some(viewer) = &viewer
            && matches!(event, InputEvent::Key { down: true, .. } | InputEvent::MouseButton { down: true, .. })
        {
            viewer.clipboard_before_input(self.id);
        }
        let shared = self.shared.lock().unwrap();
        if let Some(link) = &shared.link {
            link.control.send(&ControlMessage::Input(event));
        }
    }

    pub(crate) fn ask(&self, ask: ScreensAsk) -> bool {
        let shared = self.shared.lock().unwrap();
        match &shared.link {
            Some(link) if shared.live && shared.host_takes_asks => {
                link.control.send(&ControlMessage::Ask(ask));
                true
            }
            _ => false,
        }
    }

    pub(crate) fn send_clipboard(&self, text: String) {
        if self.is_live() {
            self.send(&ControlMessage::Clipboard(text));
        }
    }

    // MARK: Camera and microphone

    pub(crate) fn set_uplink_modes(&self, camera: Uplink, mic: Uplink) {
        let mut shared = self.shared.lock().unwrap();
        shared.camera_mode = camera;
        shared.mic_mode = mic;
    }

    fn wants(mode: Uplink, host_demand: bool, available: bool, live: bool) -> bool {
        if !available || !live {
            return false;
        }
        match mode {
            Uplink::Auto => host_demand,
            Uplink::On => true,
            Uplink::Off => false,
        }
    }

    pub(crate) fn wants_camera(&self) -> bool {
        let shared = self.shared.lock().unwrap();
        Self::wants(shared.camera_mode, shared.host_wants_camera, shared.host_has_camera, shared.live)
    }

    pub(crate) fn wants_mic(&self) -> bool {
        let shared = self.shared.lock().unwrap();
        Self::wants(shared.mic_mode, shared.host_wants_mic, shared.host_has_mic, shared.live)
    }

    /// The camera or the microphone has started or stopped, or who wants them has changed:
    /// tell the host what it is being sent, if that is news.
    pub(crate) fn report_uplink(&self, camera_live: bool, mic_live: bool) {
        let now = (camera_live && self.wants_camera(), mic_live && self.wants_mic());
        {
            let mut shared = self.shared.lock().unwrap();
            if !shared.live || shared.reported == now {
                return;
            }
            shared.reported = now;
            if let Some(link) = &shared.link {
                link.control.send(&ControlMessage::UplinkState { camera: now.0, microphone: now.1 });
            }
        }
        self.emit(Event::Uplink { camera: now.0, mic: now.1 });
    }

    // MARK: The session's task

    async fn run(self: Arc<Self>, mut commands: mpsc::UnboundedReceiver<Command>) {
        self.emit(Event::State(State::Connecting));
        let mut wait = 1.0f64;
        loop {
            let outcome = if self.closing.load(Ordering::Acquire) { Outcome::Closed(Reason::Local) } else { self.attempt(&mut commands).await };
            self.disconnected();
            match outcome {
                Outcome::Closed(reason) => {
                    self.emit(Event::State(State::Closed(reason)));
                    break;
                }
                Outcome::Lost { why, was_live } => {
                    if was_live {
                        wait = 1.0;
                    }
                    self.emit(Event::State(State::Reconnecting { why }));
                    // Try again, less and less often — unless it is closed meanwhile.
                    let again = tokio::time::sleep(Duration::from_secs_f64(wait));
                    tokio::pin!(again);
                    let closed = loop {
                        tokio::select! {
                            _ = &mut again => break false,
                            command = commands.recv() => match command {
                                Some(Command::Close) | None => break true,
                                Some(_) => {}
                            },
                        }
                    };
                    if closed {
                        self.emit(Event::State(State::Closed(Reason::Local)));
                        break;
                    }
                    wait = (wait * 2.0).min(30.0);
                }
            }
        }
        self.surface.stop();
        if let Some(viewer) = self.viewer.upgrade() {
            viewer.session_closed(self.id);
        }
    }

    /// The connection is gone: nothing more can be sent on it.
    fn disconnected(&self) {
        let (link, was_live) = {
            let mut shared = self.shared.lock().unwrap();
            let was_live = std::mem::take(&mut shared.live);
            shared.reported = (false, false);
            shared.host_wants_camera = false;
            shared.host_wants_mic = false;
            shared.last_sent_request = None;
            (shared.link.take(), was_live)
        };
        if let Some(link) = link {
            link.transport.close();
            link.control.close();
        }
        if let Some(viewer) = self.viewer.upgrade() {
            if was_live {
                self.emit(Event::Uplink { camera: false, mic: false });
                viewer.with_screen(self.id, |screen| screen.set_sends_input(false));
            }
            viewer.liveness_changed();
        }
    }

    /// Where the target is, as an address to connect to.
    async fn resolve(&self) -> Result<Vec<SocketAddr>, String> {
        match &self.target {
            Target::Address { host, port } => {
                let found = tokio::net::lookup_host((host.as_str(), *port)).await.map_err(|error| error.to_string())?;
                // IPv4 first: the address most likely to be reachable on a home network.
                let mut all: Vec<SocketAddr> = found.collect();
                all.sort_by_key(|address| !address.is_ipv4());
                if all.is_empty() { Err("no address for that name".to_string()) } else { Ok(all) }
            }
            Target::Found(found) => discovery::resolve(&found.name, &found.domain).await.map_err(|error| error.to_string()),
        }
    }

    /// One connection, from making it to losing it.
    async fn attempt(self: &Arc<Self>, commands: &mut mpsc::UnboundedReceiver<Command>) -> Outcome {
        let Some(viewer) = self.viewer.upgrade() else { return Outcome::Closed(Reason::Local) };
        let lost = |why: String| Outcome::Lost { why, was_live: false };

        let addresses = match self.resolve().await {
            Ok(addresses) => addresses,
            Err(error) => return lost(format!("Couldn't find the host: {error}")),
        };
        let mut channel = match ControlChannel::connect(&addresses[..]).await {
            Ok(channel) => channel,
            Err(error) => return lost(format!("Couldn't reach the host: {error}")),
        };
        let Some(peer) = channel.peer_addr() else { return lost("Couldn't work out the host's address.".to_string()) };
        let keys = match tokio::time::timeout(Duration::from_secs(10), channel.greet_as_client(&self.access_key)).await {
            Ok(Ok(keys)) => keys,
            Ok(Err(CloseReason::ProtocolViolation)) => return lost("That doesn't look like a RemoteMac host.".to_string()),
            Ok(Err(error)) => return lost(format!("Couldn't reach the host: {error}")),
            Err(_) => return lost("Timed out connecting to the host.".to_string()),
        };
        let (mut reader, writer) = channel.split();
        let control = writer.into_sender();

        let settings = viewer.settings();
        let request = {
            let mut shared = self.shared.lock().unwrap();
            shared.expanding = false;
            let request = self.current_request(&shared, &settings);
            shared.last_sent_request = Some(request);
            request
        };
        let client_name = settings.client_name.clone().unwrap_or_else(system::computer_name);
        control.send(&ControlMessage::Hello(Hello { client_name, app_version: env!("CARGO_PKG_VERSION").to_string(), video: request }));

        // The welcome, within ten seconds of starting.
        let deadline = Instant::now() + Duration::from_secs(10);
        let welcome = loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    control.close();
                    return lost("Timed out connecting to the host.".to_string());
                }
                command = commands.recv() => if matches!(command, Some(Command::Close) | None) {
                    control.close();
                    return Outcome::Closed(Reason::Local);
                },
                message = reader.read_message() => match message {
                    Ok(ControlMessage::Welcome(welcome)) => break welcome,
                    Ok(ControlMessage::Reject { reason }) => return Outcome::Closed(Reason::Host(reason)),
                    Ok(ControlMessage::Bye { reason }) => return self.said_goodbye(reason, false),
                    Ok(_) => {}
                    // The host drops the connection without a word when it can't authenticate us.
                    Err(CloseReason::RemoteClosed) | Err(CloseReason::AuthenticationFailed) => return Outcome::Closed(Reason::WrongKey),
                    Err(CloseReason::ProtocolViolation) => return lost("The host sent something unexpected.".to_string()),
                    Err(error) => return lost(format!("Couldn't reach the host: {error}")),
                },
            }
        };
        {
            let mut shared = self.shared.lock().unwrap();
            shared.host_has_camera = welcome.has_virtual_camera;
            shared.host_has_mic = welcome.has_virtual_mic;
            shared.host_takes_asks = welcome.takes_asks;
        }
        self.emit(Event::Host {
            name: welcome.host_name.clone(),
            has_camera: welcome.has_virtual_camera,
            has_microphone: welcome.has_virtual_mic,
            extra_screens: welcome.extra_screens,
            takes_asks: welcome.takes_asks,
        });
        self.emit(Event::Trouble(None));
        if welcome.takes_asks {
            control.send(&ControlMessage::Ask(ScreensAsk::Trouble));
        }
        // A host from before a Mac had screens beside its desktop took no notice of which was
        // asked for, and would show its desktop a second time.
        if self.screen > welcome.extra_screens {
            control.send(&ControlMessage::Bye { reason: "The viewer asked for a screen this host hasn't".to_string() });
            control.close();
            return Outcome::Closed(Reason::Host(match welcome.extra_screens {
                0 => "That Mac shows only its desktop. Update what shares it there to have screens beside it.".to_string(),
                most => format!("That Mac shows {most} screens beside its desktop, and no more."),
            }));
        }

        // Media: the same address the control connection reached, on the host's media port.
        let attempt = Arc::new(Attempt { transport: OnceLock::new(), decoder: OnceLock::new(), delay: Mutex::new(DelayEstimator::new(10.0)) });
        let transport = match self.open_media(&attempt, &control, &keys, peer, &welcome).await {
            Ok(transport) => transport,
            Err(error) => {
                control.close();
                return lost(format!("Media connection failed: {error}"));
            }
        };
        self.shared.lock().unwrap().link = Some(Link { control: control.clone(), transport: transport.clone() });

        // Knock until the host answers on this flow.
        let mut knock = tokio::time::interval(Duration::from_millis(80));
        let mut bound = false;
        let mut status = tokio::time::interval_at(Instant::now() + Duration::from_millis(250), Duration::from_millis(250));
        status.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut tally = Tally { last_bytes: 0, last_time: Clock::now(), last_skipped: 0 };
        loop {
            tokio::select! {
                _ = knock.tick(), if !bound => transport.send_session_packet(6, &welcome.session_token),
                _ = tokio::time::sleep_until(deadline), if !bound => {
                    return lost(format!("Connected, but no video arrived. UDP port {} may be blocked by a firewall.", welcome.udp_port));
                }
                _ = status.tick(), if bound => {
                    if transport.silence() > 6.0 {
                        return Outcome::Lost { why: "The host stopped responding.".to_string(), was_live: true };
                    }
                    self.stats_tick(&attempt, &transport, &control, &mut tally);
                }
                command = commands.recv() => match command {
                    Some(Command::Close) | None => {
                        control.send(&ControlMessage::Bye { reason: "bye".to_string() });
                        return Outcome::Closed(Reason::Local);
                    }
                    Some(Command::MediaBound) => if !bound {
                        bound = true;
                        self.media_ready(&viewer);
                    },
                    Some(Command::SendRequest) => {
                        let was_expanding = std::mem::take(&mut self.shared.lock().unwrap().expanding);
                        if was_expanding {
                            self.send_request_if_changed(true);
                        }
                    }
                },
                message = reader.read_message() => match message {
                    Ok(message) => if let Some(outcome) = self.handle(&viewer, message, bound) {
                        return outcome;
                    },
                    Err(reason) => {
                        let why = match reason {
                            CloseReason::Local => return Outcome::Closed(Reason::Local),
                            CloseReason::AuthenticationFailed => return Outcome::Closed(Reason::WrongKey),
                            CloseReason::RemoteClosed => "The host closed the connection.".to_string(),
                            CloseReason::ProtocolViolation => "The host sent something unexpected.".to_string(),
                            CloseReason::Network(message) => format!("Connection lost: {message}"),
                        };
                        return Outcome::Lost { why, was_live: bound };
                    }
                },
            }
        }
    }

    /// What a goodbye from the host means for the session.
    fn said_goodbye(&self, reason: String, was_live: bool) -> Outcome {
        match reason.as_str() {
            "Another viewer connected" => Outcome::Closed(Reason::Replaced),
            ScreensAsk::REMOVED => Outcome::Closed(Reason::Host(reason)),
            "Disconnected by the host" | "Screen Recording permission is needed on the host" => Outcome::Closed(Reason::Host(reason)),
            "bye" => Outcome::Lost { why: "The host closed the connection.".to_string(), was_live },
            _ => Outcome::Lost { why: reason, was_live },
        }
    }

    async fn open_media(
        self: &Arc<Self>,
        attempt: &Arc<Attempt>,
        control: &ControlSender,
        keys: &remotemac_core::SessionKeys,
        peer: SocketAddr,
        welcome: &Welcome,
    ) -> std::io::Result<Arc<MediaTransport>> {
        let host = SocketAddr::new(peer.ip(), welcome.udp_port);
        let local: SocketAddr = if host.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (Ipv6Addr::UNSPECIFIED, 0).into() };
        let link = UdpLink::connected(remotemac_net::udp::bind(local)?, host).await?;

        // The decoder first: frames may follow the host's answer at once.
        let (decoded, failed, failed_control) = (Arc::downgrade(self), Arc::downgrade(attempt), control.clone());
        let decoder = VideoDecoder::new(
            None,
            move |frame| {
                let Some(session) = decoded.upgrade() else { return };
                {
                    let mut counters = session.counters.lock().unwrap();
                    if !frame.still {
                        counters.decoded_count += 1;
                    }
                    counters.decode_times.add(frame.decode_millis);
                }
                session.surface.enqueue(frame);
            },
            move || {
                if let Some(attempt) = failed.upgrade()
                    && let Some(transport) = attempt.transport.get()
                {
                    transport.resync_incoming_video();
                }
                failed_control.send(&ControlMessage::RequestKeyframe);
            },
        );
        let _ = attempt.decoder.set(decoder);

        let (session, during, control, commands) = (Arc::downgrade(self), attempt.clone(), control.clone(), self.commands.clone());
        let transport = Arc::new(MediaTransport::start(link, keys, move |event| match event {
            MediaEvent::SessionPacket { kind: 7, .. } => {
                let _ = commands.send(Command::MediaBound);
            }
            MediaEvent::SessionPacket { .. } => {}
            MediaEvent::VideoFrame(frame) => {
                if let (Some(capture), Some(transport)) = (VideoFrameInfo::capture_time_micros(&frame.data), during.transport.get()) {
                    let host_now = Clock::now_micros() as i64 + transport.remote_clock_offset_micros();
                    during.delay.lock().unwrap().add((host_now - capture as i64) as f64 / 1000.0, Clock::now());
                }
                if let Some(decoder) = during.decoder.get() {
                    decoder.decode(&frame.data);
                }
            }
            MediaEvent::NeedKeyframe => control.send(&ControlMessage::RequestKeyframe),
            MediaEvent::Audio { seq, payload, .. } => {
                if let Some(session) = session.upgrade()
                    && let Some(viewer) = session.viewer.upgrade()
                    && viewer.is_front(session.id)
                    && viewer.settings.lock().unwrap().play_audio
                {
                    viewer.audio().playback().push_i16(seq, &payload);
                }
            }
        }));
        let _ = attempt.transport.set(transport.clone());
        Ok(transport)
    }

    /// The host has answered on the media flow: the session is live.
    fn media_ready(self: &Arc<Self>, viewer: &Arc<Inner>) {
        let view_only = viewer.settings().view_only;
        self.shared.lock().unwrap().live = true;
        self.show_or_rest();
        viewer.with_screen(self.id, move |screen| screen.set_sends_input(!view_only));
        self.emit(Event::State(State::Live));
        viewer.liveness_changed();
    }

    /// A message from the host. `Some` if it ends the connection.
    fn handle(self: &Arc<Self>, viewer: &Arc<Inner>, message: ControlMessage, live: bool) -> Option<Outcome> {
        match message {
            ControlMessage::Reject { reason } => return Some(Outcome::Closed(Reason::Host(reason))),
            ControlMessage::Bye { reason } => return Some(self.said_goodbye(reason, live)),
            ControlMessage::StreamInfo(info) => {
                self.shared.lock().unwrap().stream = Some(info);
                viewer.with_screen(self.id, move |screen| screen.set_stream(&info));
                self.emit(Event::StreamSize {
                    width: info.width,
                    height: info.height,
                    display_width: info.display_points_width,
                    display_height: info.display_points_height,
                });
            }
            ControlMessage::CursorShape(shape) => viewer.with_screen(self.id, move |screen| screen.set_cursor(&shape)),
            ControlMessage::DeviceDemand { camera, microphone } => {
                {
                    let mut shared = self.shared.lock().unwrap();
                    shared.host_wants_camera = camera;
                    shared.host_wants_mic = microphone;
                }
                self.emit(Event::DeviceDemand { camera, mic: microphone });
                viewer.apply_uplink();
            }
            ControlMessage::HostReport(report) => self.counters.lock().unwrap().host_report = Some(report),
            ControlMessage::RequestKeyframe => viewer.camera_keyframe_wanted(),
            ControlMessage::Clipboard(text) => viewer.clipboard_arrived(self.id, &text),
            ControlMessage::Trouble(text) => self.emit(Event::Trouble((!text.is_empty()).then_some(text))),
            ControlMessage::Log(text) => self.emit(Event::Log(text)),
            _ => {}
        }
        None
    }

    // MARK: Statistics

    /// A frame has been handed to the screen, for the refresh it says. Called on the presenting
    /// thread, in order.
    fn frame_presented(&self, shown: Presented) {
        let mut counters = self.counters.lock().unwrap();
        counters.pending_width = shown.width;
        counters.pending_height = shown.height;
        counters.refresh_period = shown.refresh_period;
        counters.waits.add(shown.waited * 1000.0);
        let latency_ms = (shown.glass - shown.capture) * 1000.0 + counters.clock_offset_micros as f64 / 1000.0;
        if latency_ms > -50.0 && latency_ms < 5000.0 {
            counters.latency.add(latency_ms.max(0.0));
        }
        // Cadence is about motion: a still picture being sharpened has none, and neither has the
        // first frame after a pause.
        if shown.still {
            counters.last_glass = 0.0;
            return;
        }
        counters.frame_count += 1;
        let captured = shown.capture - counters.last_shown_capture;
        if counters.last_glass > 0.0 && captured > 0.0 && captured <= 0.05 {
            let spacing = shown.glass - counters.last_glass;
            counters.intervals.add(spacing * 1000.0);
            // On screen as far apart as they were captured, to within half a refresh: even. (A
            // frame that was skipped leaves the ones around it evenly placed: it is counted as
            // skipped.)
            if (spacing - captured).abs() > shown.refresh_period * 0.5 {
                counters.hitch_count += 1;
            }
        }
        counters.last_glass = shown.glass;
        counters.last_shown_capture = shown.capture;
    }

    fn stats_tick(&self, attempt: &Attempt, transport: &MediaTransport, control: &ControlSender, tally: &mut Tally) {
        let seen = transport.stats();
        let clock_offset = transport.remote_clock_offset_micros();
        self.counters.lock().unwrap().clock_offset_micros = clock_offset;
        control.send(&ControlMessage::ReceiverReport(ReceiverReport {
            frames_delivered: seen.receive.frames_delivered,
            packets_received: seen.receive.packets_received,
            packets_lost: seen.receive.packets_nacked,
            keyframe_requests: seen.receive.keyframe_requests,
            excess_delay_ms: attempt.delay.lock().unwrap().excess_ms() as f32,
            rtt_ms: (transport.rtt() * 1000.0) as f32,
        }));
        let now = Clock::now();
        let elapsed = now - tally.last_time;
        if elapsed < 1.0 {
            return;
        }
        let skipped_so_far = self.surface.pacing().skipped;
        let stream = self.shared.lock().unwrap().stream;
        let mut stats = Stats::default();
        {
            let mut counters = self.counters.lock().unwrap();
            stats.fps = counters.frame_count as f64 / elapsed;
            stats.received_fps = counters.decoded_count as f64 / elapsed;
            stats.latency_ms = counters.latency.percentile(0.5);
            stats.latency_p95_ms = counters.latency.percentile(0.95);
            stats.decode_ms = counters.decode_times.percentile(0.5);
            stats.width = counters.pending_width;
            stats.height = counters.pending_height;
            // What waiting for the right refresh cost the frames of this second.
            stats.playout_delay_ms = counters.waits.percentile(0.5);
            counters.waits.reset();
            stats.frame_interval_p95_ms = counters.intervals.percentile(0.95);
            stats.frame_interval_max_ms = counters.intervals.max();
            stats.hitches = (counters.hitch_count as f64 / elapsed).round() as usize;
            stats.skipped = (skipped_so_far.saturating_sub(tally.last_skipped) as f64 / elapsed).round() as usize;
            stats.display_hz = if counters.refresh_period > 0.0 { 1.0 / counters.refresh_period } else { 0.0 };
            stats.host = counters.host_report;
            // Per-second figures: a hitch shows up in the second it happened and nowhere else.
            counters.intervals.reset();
            counters.latency.reset();
            counters.decode_times.reset();
            counters.frame_count = 0;
            counters.decoded_count = 0;
            counters.hitch_count = 0;
        }
        tally.last_skipped = skipped_so_far;
        stats.bitrate_mbps = seen.bytes_received.wrapping_sub(tally.last_bytes) as f64 * 8.0 / elapsed / 1e6;
        stats.rtt_ms = transport.rtt() * 1000.0;
        stats.lost_packets = seen.receive.packets_nacked;
        stats.keyframe_requests = seen.receive.keyframe_requests;
        stats.audio_packets = seen.audio_packets_received;
        if let Some(viewer) = self.viewer.upgrade()
            && viewer.is_front(self.id)
        {
            stats.audio_buffer_ms = viewer.audio().playback().stats().buffered_ms;
        }
        if let Some(stream) = stream {
            stats.chroma444 = stream.chroma_444;
            stats.stream_fps = stream.fps;
            stats.remote_display_hz = stream.display_refresh;
            stats.display_made_for_viewer = stream.display_made_for_viewer;
        }
        tally.last_bytes = seen.bytes_received;
        tally.last_time = now;
        self.emit(Event::Stats(stats));
    }
}

/// What the statistics were at the last count.
struct Tally {
    last_bytes: u64,
    last_time: f64,
    last_skipped: usize,
}
