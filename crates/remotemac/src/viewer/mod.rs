//! Seeing and controlling other Macs, inside a window of the app that uses this.
//!
//! A [`Viewer`] lays a stage over a window's content and puts on it one live picture per remote
//! Mac. A picture is a *tile* (small, a few frames a second, silent, looked at but not touched)
//! or *expanded* (the Mac's full picture and sound, with the keyboard and pointer going to it).
//! Where each picture goes is for the app to say ([`Viewer::place`]): typically the rectangle of
//! an empty element in its own page.
//!
//! One camera, one microphone and one set of speakers serve every session: what the camera and
//! microphone pick up goes to every Mac that wants it, and the sound played is the expanded Mac's.

mod reach;
mod session;
mod standin;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use remotemac_core::{HostReport, InputEvent, RemoteDisplayChoice, ScreensAsk, VideoCodec};
use remotemac_macos::clipboard::ClipboardSync;
use remotemac_macos::codec::{EncoderSettings, VideoEncoder};
use remotemac_macos::presenter::FramePresenter;
use remotemac_macos::system::{self, Activity, Permission};
use remotemac_macos::uplink::{CameraCapturer, CameraDevice, ViewerAudio};
use remotemac_macos::util::{is_main_thread, on_main, on_main_sync};
use remotemac_macos::view::{Screen, ScreenHandlers, ScreenMode, Stage};
use remotemac_macos::{PixelBuffer, Rect};
use remotemac_net::{DiscoveredHost, MediaTransport};
use tokio::sync::mpsc;

use session::Session;
use standin::StandIns;
pub use remotemac_macos::view::SystemKeyMode;

/// One connection to a remote Mac, for as long as the viewer has it (through reconnections).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub u64);

/// A Mac to connect to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// By name or address.
    Address { host: String, port: u16 },
    /// One found on the local network (see [`discover`]).
    Found(DiscoveredHost),
}

impl Target {
    /// `host` or `host:port` (the usual port if none is given).
    pub fn parse(text: &str) -> Target {
        let text = text.trim();
        // A bare IPv6 address has colons of its own.
        if let Some((host, port)) = text.rsplit_once(':')
            && !host.contains(':')
            && let Ok(port) = port.parse()
        {
            return Target::Address { host: host.to_string(), port };
        }
        Target::Address { host: text.trim_matches(['[', ']']).to_string(), port: remotemac_core::DEFAULT_PORT }
    }

    pub fn name(&self) -> &str {
        match self {
            Target::Address { host, .. } => host,
            Target::Found(found) => &found.name,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// One of many, to look at.
    Tile,
    /// The one being worked on.
    Expanded,
}

/// Whether this Mac's camera (or microphone) is sent to a remote Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Uplink {
    /// Only while an app on the remote Mac is actually using it.
    #[default]
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Connecting,
    Live,
    /// The connection was lost, or could not be made, and is being tried again.
    Reconnecting { why: String },
    Closed(Reason),
}

/// Why a session ended for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// It was closed here.
    Local,
    WrongKey,
    /// Another viewer connected to that screen of that Mac: each shows one at a time.
    Replaced,
    /// The remote Mac ended it, in its words.
    Host(String),
}

/// How a session is doing. Everything about frames is about the glass of this Mac's display:
/// which refresh each frame went up at, not when it was decoded or queued.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    /// Frames of the remote screen changing that were shown. Passes that only sharpen a still
    /// picture are not counted.
    pub fps: f64,
    /// Frames that arrived and were decoded, shown or not.
    pub received_fps: f64,
    pub bitrate_mbps: f64,
    /// From capture on the host to the glass here.
    pub latency_ms: f64,
    pub latency_p95_ms: f64,
    pub decode_ms: f64,
    pub rtt_ms: f64,
    pub lost_packets: u32,
    pub keyframe_requests: u32,
    pub width: usize,
    pub height: usize,
    pub chroma444: bool,
    pub audio_buffer_ms: f64,
    pub audio_packets: u32,
    /// Time between consecutive frames of a motion on the glass. Even spacing is what looks smooth.
    pub frame_interval_p95_ms: f64,
    pub frame_interval_max_ms: f64,
    /// Frames of a motion that went up a refresh or more away from where the host's cadence
    /// put them: what the eye sees as a hitch. Per second.
    pub hitches: usize,
    /// Frames that were decoded but never shown (a newer one was due by then). Per second.
    pub skipped: usize,
    /// How long the typical frame of the last second waited for its refresh after being decoded.
    pub playout_delay_ms: f64,
    /// How often this Mac's display is refreshing (Hz).
    pub display_hz: f64,
    /// What the stream is: its frame rate, the remote display's refresh rate, and whether that
    /// display was made to fit this viewer.
    pub stream_fps: u8,
    pub remote_display_hz: u8,
    pub display_made_for_viewer: bool,
    /// What the host says about its end (`None` from a host that doesn't say).
    pub host: Option<HostReport>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State(State),
    /// The remote Mac has said who it is and what it has. `extra_screens`: how many screens
    /// beside its desktop it shows (see [`Viewer::connect_screen`]). `takes_asks`: whether it
    /// can be asked to remove one, start over or send its log (see [`Viewer::ask`]).
    Host { name: String, has_camera: bool, has_microphone: bool, extra_screens: u8, takes_asks: bool },
    /// The size of the picture being streamed (pixels) and of the remote display (points).
    StreamSize { width: u16, height: u16, display_width: u16, display_height: u16 },
    /// An app on the remote Mac has opened (or closed) the camera or microphone it is offered.
    DeviceDemand { camera: bool, mic: bool },
    /// What is being sent to the remote Mac now.
    Uplink { camera: bool, mic: bool },
    Stats(Stats),
    /// What is wrong with the remote Mac's displays, in words for whoever is looking, or that
    /// nothing is any more.
    Trouble(Option<String>),
    /// The end of the remote Mac's log, which was asked for. Empty if it keeps none.
    Log(String),
    /// ⌃⌥⎋ was pressed on the expanded picture: the app should make it a tile again.
    MinimizeRequested,
}

/// How the viewer shows Macs. One for all of a viewer's sessions.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewerSettings {
    /// Most frames a second for the expanded picture. 0: as many as this display can show.
    pub max_fps: usize,
    /// Ceiling only: the host uses what the picture needs and the network allows.
    pub max_bitrate_mbps: usize,
    /// Cap on the expanded picture's long edge in pixels. 0: pixel for pixel.
    pub max_long_edge: u16,
    pub chroma444: bool,
    pub echo_cancellation: bool,
    /// Play the expanded Mac's sound.
    pub play_audio: bool,
    /// Hold frames to an even schedule a few milliseconds behind, instead of showing each at
    /// the first refresh after it happens to arrive.
    pub smooth_playout: bool,
    /// Which of the host's displays to be shown when expanded: one made to fit when the host
    /// has no monitor of its own (the default), always one made to fit, or always the host's own.
    pub display: RemoteDisplayChoice,
    /// Watch without controlling: nothing typed or clicked here is sent.
    pub view_only: bool,
    pub sync_clipboard: bool,
    /// A pasteboard of this name in place of this Mac's clipboard: for trying the two ends'
    /// clipboards out without touching what the person at this Mac has copied.
    pub clipboard_name: Option<String>,
    pub camera_device_id: Option<String>,
    pub system_keys: SystemKeyMode,
    /// A tile's frames a second, long edge in pixels, and most kilobits a second.
    pub tile_fps: u8,
    pub tile_long_edge: u16,
    pub tile_bitrate_kbps: u32,
    /// The name this Mac gives when it connects.
    pub client_name: Option<String>,
    /// Send a drawn picture and a tone in place of this Mac's camera and microphone, which
    /// are then never switched on or asked for: for trying out what a host is sent, and
    /// when. To be set before the first Mac is added.
    pub stand_in_devices: bool,
}

impl Default for ViewerSettings {
    fn default() -> Self {
        Self {
            max_fps: 0,
            max_bitrate_mbps: 120,
            max_long_edge: 0,
            chroma444: false,
            echo_cancellation: true,
            play_audio: true,
            smooth_playout: true,
            display: RemoteDisplayChoice::Automatic,
            view_only: false,
            sync_clipboard: true,
            clipboard_name: None,
            camera_device_id: None,
            system_keys: SystemKeyMode::FullScreenOnly,
            tile_fps: 8,
            tile_long_edge: 480,
            tile_bitrate_kbps: 1000,
            client_name: None,
            stand_in_devices: false,
        }
    }
}

/// What a viewer has to say: which session, and what about it.
pub struct Events {
    receiver: mpsc::UnboundedReceiver<(SessionId, Event)>,
}

impl Events {
    /// The next event. `None` once the viewer is gone.
    pub async fn recv(&mut self) -> Option<(SessionId, Event)> {
        self.receiver.recv().await
    }

    /// The next event if there is one already.
    pub fn try_recv(&mut self) -> Option<(SessionId, Event)> {
        self.receiver.try_recv().ok()
    }

    /// Wait for the next event, on a thread that may wait.
    pub fn blocking_recv(&mut self) -> Option<(SessionId, Event)> {
        self.receiver.blocking_recv()
    }
}

/// Watching the local network for Macs that are sharing. Stops when dropped.
pub struct Discovery {
    _browser: remotemac_net::Browser,
}

/// Look for Macs sharing on the local network. `on_change` is called with all of them whenever
/// one comes or goes (on a thread of the library's own). `excluding`: a name to leave out — this
/// Mac's own, when it is sharing too.
pub fn discover(excluding: Option<String>, on_change: impl Fn(Vec<DiscoveredHost>) + Send + 'static) -> std::io::Result<Discovery> {
    Ok(Discovery { _browser: remotemac_net::Browser::start(excluding, on_change)? })
}

/// What belongs to the main thread: the stage and the screens on it.
struct MainState {
    stage: Stage,
    screens: HashMap<u64, Screen>,
}

/// Something only the main thread touches, inside something any thread may hold.
struct MainCell<T>(RefCell<Option<T>>);

// SAFETY: the contents are only ever reached through `with` and `take`, which check that they
// are on the main thread; if the cell is dropped anywhere else with something in it, that is
// leaked rather than dropped there.
unsafe impl<T> Send for MainCell<T> {}
unsafe impl<T> Sync for MainCell<T> {}

impl<T> MainCell<T> {
    fn with<R>(&self, work: impl FnOnce(&mut T) -> R) -> Option<R> {
        assert!(is_main_thread(), "only on the main thread");
        self.0.borrow_mut().as_mut().map(work)
    }

    fn put(&self, value: T) {
        assert!(is_main_thread(), "only on the main thread");
        *self.0.borrow_mut() = Some(value);
    }

    fn take(&self) -> Option<T> {
        assert!(is_main_thread(), "only on the main thread");
        self.0.borrow_mut().take()
    }
}

impl<T> Drop for MainCell<T> {
    fn drop(&mut self) {
        if !is_main_thread()
            && let Some(value) = self.0.get_mut().take()
        {
            std::mem::forget(value);
        }
    }
}

/// The camera, the microphone and where they are going.
#[derive(Default)]
struct UplinkState {
    camera_starting: bool,
    camera_live: bool,
    mic_live: bool,
    mic_asked: bool,
    camera_asked: bool,
    engine_running: bool,
}

pub(crate) struct Inner {
    events: mpsc::UnboundedSender<(SessionId, Event)>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<(SessionId, Event)>>>,
    sessions: Mutex<HashMap<u64, Arc<Session>>>,
    settings: Mutex<ViewerSettings>,
    presenter: Arc<FramePresenter>,
    main: MainCell<MainState>,
    next_id: AtomicU64,
    /// The whole stage is out of sight (the page that shows it is not being looked at).
    hidden: AtomicBool,
    /// The session whose sound is played and whose clipboard is shared: the expanded one. 0: none.
    front: AtomicU64,

    audio: ViewerAudio,
    camera: CameraCapturer,
    stand_ins: StandIns,
    camera_encoder: Mutex<Option<Arc<VideoEncoder>>>,
    /// Where the camera's and the microphone's packets go: the sessions that want them now.
    camera_sinks: Mutex<Vec<Arc<MediaTransport>>>,
    mic_sinks: Mutex<Vec<Arc<MediaTransport>>>,
    uplink: Mutex<UplinkState>,
    clipboard: ClipboardSync,
    clipboard_running: AtomicBool,
    /// The session the clipboard was last offered to: the one in front, once it has what was
    /// copied here before it came to the front. 0: none.
    clipboard_front: AtomicU64,
    activity: Mutex<Option<Activity>>,
}

/// Other Macs, shown in a window.
pub struct Viewer {
    inner: Arc<Inner>,
}

impl Viewer {
    /// A viewer whose pictures appear in `ns_window`, above what is in it.
    ///
    /// # Safety
    /// `ns_window` must be a valid `NSWindow *` that outlives the viewer, and this must be
    /// called on the main thread.
    pub unsafe fn new(ns_window: *mut c_void) -> Viewer {
        assert!(is_main_thread(), "a Viewer is made on the main thread");
        let (events, receiver) = mpsc::unbounded_channel();
        let presenter = FramePresenter::new();
        let inner = Arc::new_cyclic(|weak: &Weak<Inner>| {
            let (packets, mic_state, frames) = (weak.clone(), weak.clone(), weak.clone());
            Inner {
                events,
                receiver: Mutex::new(Some(receiver)),
                sessions: Mutex::new(HashMap::new()),
                settings: Mutex::new(ViewerSettings::default()),
                presenter: presenter.clone(),
                main: MainCell(RefCell::new(None)),
                next_id: AtomicU64::new(1),
                hidden: AtomicBool::new(false),
                front: AtomicU64::new(0),
                audio: ViewerAudio::new(
                    move |packet, timestamp| {
                        if let Some(inner) = packets.upgrade() {
                            for sink in inner.mic_sinks.lock().unwrap().iter() {
                                sink.send_audio(packet, timestamp);
                            }
                        }
                    },
                    move |on| {
                        if let Some(inner) = mic_state.upgrade() {
                            inner.uplink.lock().unwrap().mic_live = on;
                            inner.report_uplink();
                        }
                    },
                ),
                camera: CameraCapturer::new(move |buffer, micros| {
                    if let Some(inner) = frames.upgrade() {
                        inner.encode_camera(buffer, micros);
                    }
                }),
                stand_ins: StandIns::default(),
                camera_encoder: Mutex::new(None),
                camera_sinks: Mutex::new(Vec::new()),
                mic_sinks: Mutex::new(Vec::new()),
                uplink: Mutex::new(UplinkState::default()),
                clipboard: ClipboardSync::new(),
                clipboard_running: AtomicBool::new(false),
                clipboard_front: AtomicU64::new(0),
                activity: Mutex::new(None),
            }
        });
        // SAFETY: the caller's promise about the window and the thread.
        let stage = unsafe { Stage::attach(ns_window, presenter) };
        inner.main.put(MainState { stage, screens: HashMap::new() });
        Viewer { inner }
    }

    /// The viewer's events. There is one receiver: `None` after the first call.
    pub fn events(&self) -> Option<Events> {
        self.inner.receiver.lock().unwrap().take().map(|receiver| Events { receiver })
    }

    pub fn settings(&self) -> ViewerSettings {
        self.inner.settings.lock().unwrap().clone()
    }

    /// Change how Macs are shown. Takes effect on the sessions there are.
    pub fn set_settings(&self, settings: ViewerSettings) {
        let inner = self.inner.clone();
        let old = std::mem::replace(&mut *inner.settings.lock().unwrap(), settings.clone());
        if old == settings {
            return;
        }
        for session in inner.all_sessions() {
            session.settings_changed(&old, &settings);
        }
        if old.clipboard_name != settings.clipboard_name {
            inner.clipboard.keep(settings.clipboard_name.as_deref());
        }
        if !settings.play_audio {
            inner.audio.playback().reset();
        }
        inner.front_changed();
        inner.apply_uplink();
        inner.on_main(move |inner, main| {
            for (id, screen) in &main.screens {
                screen.set_system_key_mode(settings.system_keys);
                if let Some(session) = inner.session(*id) {
                    screen.set_sends_input(session.is_live() && !settings.view_only);
                }
            }
        });
    }

    /// Connect to a Mac. Its picture is a tile, hidden until it is given a place. The session
    /// reconnects by itself if the connection is lost, until it is closed.
    pub fn connect(&self, target: Target, access_key: &str) -> SessionId {
        self.connect_screen(target, access_key, 0)
    }

    /// Connect to one of a Mac's screens: 0 is its desktop, what [`connect`](Self::connect)
    /// shows, and 1 and up are screens of their own beside it, each a display the Mac makes
    /// for the purpose, as if another monitor had been plugged in to the right of the last.
    /// A screen is a session like any other, with a picture of its own, and a Mac may be
    /// connected to once for each: what is typed and clicked goes to the one opened up, and
    /// lands on that screen. How many a Mac shows it says when connected to
    /// ([`Event::Host`]); asking for one it hasn't ends the session with why.
    pub fn connect_screen(&self, target: Target, access_key: &str, screen: u8) -> SessionId {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (inner, key) = (self.inner.clone(), access_key.to_string());
        let session = on_main_sync(move || {
            let session = Session::new(id, target, key, screen, &inner);
            let handlers = {
                let (input, viewport, minimize) = (session.clone(), session.clone(), Arc::downgrade(&inner));
                ScreenHandlers {
                    on_input: Box::new(move |event: InputEvent| input.send_input(event)),
                    on_viewport: Box::new(move |room| viewport.viewport_changed(room)),
                    on_minimize: Box::new(move || {
                        if let Some(inner) = minimize.upgrade() {
                            inner.emit(SessionId(id), Event::MinimizeRequested);
                        }
                    }),
                }
            };
            let system_keys = inner.settings.lock().unwrap().system_keys;
            inner.main.with(|main| {
                let screen = main.stage.add_screen(&session.surface().layer(), handlers);
                screen.set_system_key_mode(system_keys);
                main.screens.insert(id, screen);
            });
            session
        });
        self.inner.sessions.lock().unwrap().insert(id, session.clone());
        session.start();
        SessionId(id)
    }

    /// Where else a session's Mac may be: its address on a VPN, say, for one that was found on
    /// a network this Mac may leave. Each time the session connects it looks at its target
    /// first, and there if the Mac doesn't answer soon. A session that is waiting to try again
    /// does so now.
    pub fn set_elsewhere(&self, id: SessionId, elsewhere: Option<Target>) {
        if let Some(session) = self.inner.session(id.0) {
            session.set_elsewhere(elsewhere);
        }
    }

    /// End a session and take its picture away. `Closed(Local)` follows.
    pub fn close(&self, id: SessionId) {
        if let Some(session) = self.inner.session(id.0) {
            session.close();
        }
        self.inner.on_main(move |_, main| {
            main.screens.remove(&id.0);
        });
    }

    /// Where a session's picture goes, and that it is to be seen: points, from the top-left
    /// corner of the window's content.
    pub fn place(&self, id: SessionId, rect: Rect) {
        if let Some(session) = self.inner.session(id.0) {
            session.set_hidden(false);
        }
        self.inner.on_main(move |_, main| {
            if let Some(screen) = main.screens.get(&id.0) {
                screen.set_frame(rect);
                screen.set_hidden(false);
            }
        });
    }

    /// Take a session's picture out of sight. The session stays connected, kept barely up to date.
    pub fn hide(&self, id: SessionId) {
        if let Some(session) = self.inner.session(id.0) {
            session.set_hidden(true);
        }
        self.inner.on_main(move |_, main| {
            if let Some(screen) = main.screens.get(&id.0) {
                screen.set_hidden(true);
            }
        });
    }

    /// Show every picture or none: none while the page they belong to is not being looked at.
    /// Hidden, the sessions stay connected, kept barely up to date.
    pub fn set_visible(&self, visible: bool) {
        let hidden = !visible;
        if self.inner.hidden.swap(hidden, Ordering::AcqRel) == hidden {
            return;
        }
        for session in self.inner.all_sessions() {
            session.visibility_changed();
        }
        self.inner.on_main(move |_, main| main.stage.set_hidden(!visible));
    }

    /// Make a session's picture a tile, or the one being worked on. One at a time is expanded:
    /// expanding one makes any other a tile.
    pub fn set_mode(&self, id: SessionId, mode: Mode) {
        let inner = &self.inner;
        let mut others = Vec::new();
        if mode == Mode::Expanded {
            for session in inner.all_sessions() {
                if session.id() != id.0 && session.mode() == Mode::Expanded {
                    session.set_mode(Mode::Tile);
                    others.push(session.id());
                }
            }
        }
        let Some(session) = inner.session(id.0) else { return };
        session.set_mode(mode);
        match mode {
            Mode::Expanded => inner.front.store(id.0, Ordering::Release),
            Mode::Tile => {
                let _ = inner.front.compare_exchange(id.0, 0, Ordering::AcqRel, Ordering::Acquire);
            }
        }
        inner.front_changed();
        inner.on_main(move |_, main| {
            for other in others {
                if let Some(screen) = main.screens.get(&other) {
                    screen.set_mode(ScreenMode::Tile);
                }
            }
            if let Some(screen) = main.screens.get(&id.0) {
                screen.set_mode(match mode {
                    Mode::Tile => ScreenMode::Tile,
                    Mode::Expanded => ScreenMode::Expanded,
                });
            }
        });
    }

    /// Whether this Mac's camera and microphone go to a session's Mac.
    pub fn set_uplink(&self, id: SessionId, camera: Uplink, mic: Uplink) {
        if let Some(session) = self.inner.session(id.0) {
            session.set_uplink_modes(camera, mic);
        }
        self.inner.apply_uplink();
    }

    /// Send a session's Mac something as if it had been typed or done on its expanded picture
    /// (which it must be, and not view-only).
    pub fn send_input(&self, id: SessionId, event: InputEvent) {
        if let Some(session) = self.inner.session(id.0) {
            session.send_input(event);
        }
    }

    /// Ask a session's host for a fresh picture.
    pub fn refresh(&self, id: SessionId) {
        if let Some(session) = self.inner.session(id.0) {
            session.request_keyframe();
        }
    }

    /// Ask a session's host about its screens: to take one away ([`ScreensAsk::Remove`]), to
    /// start over with all of them ([`ScreensAsk::Reset`]: its sessions end, and connect again by
    /// themselves), or for its log ([`Event::Log`] follows). Says whether it was sent: not while
    /// the session isn't live, nor to a host from before it could be asked.
    pub fn ask(&self, id: SessionId, ask: ScreensAsk) -> bool {
        self.inner.session(id.0).is_some_and(|session| session.ask(ask))
    }

    /// The cameras on this Mac that can be sent.
    pub fn cameras() -> Vec<CameraDevice> {
        CameraCapturer::available_devices()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        for session in self.inner.all_sessions() {
            session.close();
        }
        self.inner.audio.stop();
        self.inner.camera.stop();
        self.inner.clipboard.stop();
        let inner = self.inner.clone();
        let clear = move || {
            drop(inner.main.take());
        };
        if is_main_thread() { clear() } else { on_main(clear) }
    }
}

impl Inner {
    pub(crate) fn emit(&self, id: SessionId, event: Event) {
        let _ = self.events.send((id, event));
    }

    pub(crate) fn settings(&self) -> ViewerSettings {
        self.settings.lock().unwrap().clone()
    }

    pub(crate) fn presenter(&self) -> &Arc<FramePresenter> {
        &self.presenter
    }

    pub(crate) fn is_hidden(&self) -> bool {
        self.hidden.load(Ordering::Acquire)
    }

    pub(crate) fn is_front(&self, id: u64) -> bool {
        self.front.load(Ordering::Acquire) == id
    }

    pub(crate) fn audio(&self) -> &ViewerAudio {
        &self.audio
    }

    fn session(&self, id: u64) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(&id).cloned()
    }

    fn all_sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }

    /// Do something with what belongs to the main thread: now if this is it, soon if not.
    fn on_main(self: &Arc<Self>, work: impl FnOnce(&Arc<Inner>, &mut MainState) + Send + 'static) {
        let inner = self.clone();
        let run = move || {
            let again = inner.clone();
            inner.main.with(|main| work(&again, main));
        };
        if is_main_thread() { run() } else { on_main(run) }
    }

    /// Something about a session's screen is to change (its picture's shape, its pointer…).
    pub(crate) fn with_screen(self: &Arc<Self>, id: u64, work: impl FnOnce(&Screen) + Send + 'static) {
        self.on_main(move |_, main| {
            if let Some(screen) = main.screens.get(&id) {
                work(screen);
            }
        });
    }

    /// A session has ended for good.
    pub(crate) fn session_closed(self: &Arc<Self>, id: u64) {
        self.sessions.lock().unwrap().remove(&id);
        let _ = self.front.compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire);
        self.front_changed();
        self.apply_uplink();
        self.on_main(move |_, main| {
            main.screens.remove(&id);
        });
    }

    /// A session has come to life or lost its connection: what it was sent (or sending) is to
    /// be worked out again.
    pub(crate) fn liveness_changed(self: &Arc<Self>) {
        let any = self.all_sessions().iter().any(|session| session.is_live());
        {
            // Timers and threads here pace what reaches the screen: no App Nap, no timer coalescing.
            let mut activity = self.activity.lock().unwrap();
            if any && activity.is_none() {
                *activity = Some(Activity::begin_viewing("RemoteMac viewing"));
            } else if !any {
                *activity = None;
            }
        }
        self.front_changed();
        self.apply_uplink();
    }

    /// Which session is in front has changed, or whether it is live: its sound is the one
    /// played, and its clipboard the one shared.
    fn front_changed(self: &Arc<Self>) {
        let settings = self.settings();
        let front = self.session(self.front.load(Ordering::Acquire)).filter(|session| session.is_live());
        self.audio.playback().reset();
        let share = front.is_some() && settings.sync_clipboard;
        if share && !self.clipboard_running.swap(true, Ordering::AcqRel) {
            let weak = Arc::downgrade(self);
            self.clipboard.start(move |text| {
                if let Some(inner) = weak.upgrade()
                    && let Some(session) = inner.session(inner.front.load(Ordering::Acquire))
                {
                    session.send_clipboard(text);
                }
            });
        } else if !share && self.clipboard_running.swap(false, Ordering::AcqRel) {
            self.clipboard.stop();
        }
        // A Mac that has only now come to the front (or come back to life there) has none of
        // what was copied here before it did, which is as likely as anything to be what is
        // about to be pasted into it.
        let offered_to = front.as_ref().filter(|_| share).map_or(0, |session| session.id());
        if self.clipboard_front.swap(offered_to, Ordering::AcqRel) != offered_to && offered_to != 0 {
            self.clipboard.offer();
        }
        self.update_engine();
    }

    /// A key or a click is about to go to a session's Mac: if that Mac shares this one's
    /// clipboard, what was copied here since the last look goes first, so that a paste there
    /// has it however soon after the copy it is typed. Main thread (anywhere else, nothing).
    pub(crate) fn clipboard_before_input(&self, to: u64) {
        if is_main_thread() && self.clipboard_running.load(Ordering::Acquire) && self.is_front(to) {
            self.clipboard.look_now();
        }
    }

    /// Text copied on a remote Mac: taken if that Mac is the one in front.
    pub(crate) fn clipboard_arrived(&self, from: u64, text: &str) {
        if self.is_front(from) && self.settings.lock().unwrap().sync_clipboard {
            self.clipboard.apply(text);
        }
    }

    /// The audio engine runs while there is sound to play or a microphone to record.
    fn update_engine(&self) {
        let settings = self.settings();
        let front_live = self.session(self.front.load(Ordering::Acquire)).is_some_and(|session| session.is_live());
        let wanted = (front_live && settings.play_audio) || !self.mic_sinks.lock().unwrap().is_empty();
        let mut uplink = self.uplink.lock().unwrap();
        if wanted && !uplink.engine_running {
            uplink.engine_running = true;
            self.audio.start();
        } else if !wanted && uplink.engine_running {
            uplink.engine_running = false;
            self.audio.stop();
        }
    }

    // MARK: Camera and microphone

    /// Work out again who is sent the camera and the microphone, and switch each on or off to
    /// match: on while any session wants it. Asks for permission the first time one is wanted.
    pub(crate) fn apply_uplink(self: &Arc<Self>) {
        // Stand-ins are started and stopped right here, to match what this finds: one at a time.
        let _one_at_a_time = self.settings().stand_in_devices.then(|| self.stand_ins.applying());
        let sessions = self.all_sessions();
        let camera_sinks: Vec<_> = sessions.iter().filter(|session| session.wants_camera()).filter_map(|session| session.transport()).collect();
        let mic_sinks: Vec<_> = sessions.iter().filter(|session| session.wants_mic()).filter_map(|session| session.transport()).collect();
        let (want_camera, want_mic) = (!camera_sinks.is_empty(), !mic_sinks.is_empty());
        let newcomer = {
            let mut current = self.camera_sinks.lock().unwrap();
            let newcomer = camera_sinks.iter().any(|sink| !current.iter().any(|known| Arc::ptr_eq(known, sink)));
            *current = camera_sinks;
            newcomer
        };
        *self.mic_sinks.lock().unwrap() = mic_sinks;
        if newcomer && let Some(encoder) = self.camera_encoder.lock().unwrap().as_ref() {
            encoder.request_keyframe(); // someone new is watching the camera: it needs a whole picture to start from
        }
        let settings = self.settings();
        if settings.stand_in_devices {
            return self.apply_stand_ins(want_camera, want_mic);
        }

        enum Camera {
            Start,
            Ask,
            Stop,
            Leave,
        }
        let (camera, ask_mic) = {
            let mut uplink = self.uplink.lock().unwrap();
            let camera = if want_camera && !self.camera.is_running() && !uplink.camera_starting {
                match system::camera_permission() {
                    Permission::Granted => {
                        uplink.camera_starting = true;
                        Camera::Start
                    }
                    Permission::NotDetermined if !uplink.camera_asked => {
                        uplink.camera_asked = true;
                        Camera::Ask
                    }
                    _ => Camera::Leave,
                }
            } else if !want_camera && (self.camera.is_running() || uplink.camera_live) {
                uplink.camera_live = false;
                Camera::Stop
            } else {
                Camera::Leave
            };
            let ask_mic = want_mic && system::microphone_permission() == Permission::NotDetermined && !uplink.mic_asked;
            if ask_mic {
                uplink.mic_asked = true;
            }
            (camera, ask_mic)
        };
        match camera {
            Camera::Start => {
                let weak = Arc::downgrade(self);
                self.camera.start(settings.camera_device_id.as_deref(), move |running| {
                    if let Some(inner) = weak.upgrade() {
                        {
                            let mut uplink = inner.uplink.lock().unwrap();
                            uplink.camera_starting = false;
                            uplink.camera_live = running;
                        }
                        inner.report_uplink();
                        // The demand may have gone away while the camera was starting up.
                        inner.apply_uplink();
                    }
                });
            }
            Camera::Ask => {
                let weak = Arc::downgrade(self);
                system::request_camera(move |_| {
                    if let Some(inner) = weak.upgrade() {
                        inner.apply_uplink();
                    }
                });
            }
            Camera::Stop => {
                self.camera.stop();
                let encoder = self.camera_encoder.lock().unwrap().take();
                if let Some(encoder) = encoder {
                    encoder.invalidate();
                }
                self.report_uplink();
            }
            Camera::Leave => {}
        }

        if ask_mic {
            let weak = Arc::downgrade(self);
            system::request_microphone(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.apply_uplink();
                }
            });
        }
        // The microphone is only ever switched on with permission (the engine checks too).
        let mic_on = want_mic && system::microphone_permission() == Permission::Granted;
        self.update_engine();
        self.audio.set_microphone(mic_on, settings.echo_cancellation);
        self.report_uplink();
    }

    /// The same with stand-ins for the camera and the microphone: nothing of this Mac's is
    /// switched on, and nothing is asked.
    fn apply_stand_ins(self: &Arc<Self>, want_camera: bool, want_mic: bool) {
        if want_camera && !self.stand_ins.camera_is_running() {
            let weak = Arc::downgrade(self);
            self.stand_ins.start_camera(move |buffer, micros| {
                if let Some(inner) = weak.upgrade() {
                    inner.encode_camera(buffer, micros);
                }
            });
        } else if !want_camera && self.stand_ins.camera_is_running() {
            self.stand_ins.stop_camera();
            let encoder = self.camera_encoder.lock().unwrap().take();
            if let Some(encoder) = encoder {
                encoder.invalidate();
            }
        }
        if want_mic && !self.stand_ins.mic_is_running() {
            let weak = Arc::downgrade(self);
            self.stand_ins.start_mic(move |packet, timestamp| {
                if let Some(inner) = weak.upgrade() {
                    for sink in inner.mic_sinks.lock().unwrap().iter() {
                        sink.send_audio(packet, timestamp);
                    }
                }
            });
        } else if !want_mic && self.stand_ins.mic_is_running() {
            self.stand_ins.stop_mic();
        }
        {
            let mut uplink = self.uplink.lock().unwrap();
            uplink.camera_live = want_camera;
            uplink.mic_live = want_mic;
        }
        self.report_uplink();
    }

    /// Tell every session's host what it is being sent now.
    fn report_uplink(&self) {
        let (camera_live, mic_live) = {
            let uplink = self.uplink.lock().unwrap();
            (uplink.camera_live, uplink.mic_live)
        };
        for session in self.all_sessions() {
            session.report_uplink(camera_live, mic_live);
        }
    }

    /// A remote Mac lost its place in the camera's stream.
    pub(crate) fn camera_keyframe_wanted(&self) {
        if let Some(encoder) = self.camera_encoder.lock().unwrap().as_ref() {
            encoder.request_keyframe();
        }
    }

    /// On the camera's thread: one frame, encoded once, for every Mac that wants it.
    fn encode_camera(self: &Arc<Self>, buffer: PixelBuffer, micros: u64) {
        let (width, height) = (buffer.width(), buffer.height());
        let mut current = self.camera_encoder.lock().unwrap().clone();
        let fits = current.as_ref().is_some_and(|encoder| encoder.settings().width == width && encoder.settings().height == height);
        if !fits {
            if let Some(old) = current.take() {
                old.invalidate();
            }
            let bitrate = if width >= 1920 { 8_000_000 } else { 4_000_000 };
            let weak = Arc::downgrade(self);
            let settings = EncoderSettings { width, height, fps: 30, bitrate, codec: VideoCodec::Hevc, chroma444: false };
            let fresh = VideoEncoder::new(
                settings,
                move |frame| {
                    let Some(inner) = weak.upgrade() else { return };
                    let sinks = inner.camera_sinks.lock().unwrap().clone();
                    for sink in &sinks {
                        sink.send_video_frame(frame.payload.clone(), frame.keyframe);
                    }
                },
                || {},
            );
            let Ok(fresh) = fresh else { return };
            let fresh = Arc::new(fresh);
            *self.camera_encoder.lock().unwrap() = Some(fresh.clone());
            current = Some(fresh);
        }
        if let Some(encoder) = current {
            encoder.encode(&buffer, micros, false);
        }
    }
}
