//! Sharing this Mac: listens for viewers, authenticates them and runs at most one session at a
//! time for each of its screens: its desktop, and the screens beside it that viewers ask for.
//! (Port of `HostServer` in `App/Sources/Host/HostSession.swift`, which has the desktop only.)

mod session;
mod source;

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use block2::RcBlock;
use bytes::Bytes;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::NSApplicationWillTerminateNotification;
use objc2_foundation::{NSNotification, NSNotificationCenter};
use remotemac_core::{ControlMessage, Handshake, InputEvent, ScreensAsk, VideoRequest, Welcome, info};
use remotemac_macos::display::HostDisplayManager;
use remotemac_macos::system::Activity;
use remotemac_net::{Advertiser, ControlChannel, UdpLink};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use session::Session;

/// Where the picture a host shares comes from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HostSource {
    /// This Mac's screen (or a display made to fit the viewer), and its sound.
    Screen,
    /// A moving picture made up for the purpose, for trying things out without sharing a
    /// screen: `width` × `height` pixels, coloured by `hue` (0…1) to tell several apart.
    TestPattern { width: usize, height: usize, hue: f32 },
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub access_key: String,
    /// What viewers see this Mac called.
    pub host_name: String,
    /// TCP for control and UDP for media, both on this port. 0: any that is free.
    pub port: u16,
    pub app_version: String,
    /// Mute this Mac's speakers while a viewer is connected (it hears the sound instead).
    pub mute_speakers: bool,
    /// Announce this Mac on the local network (Bonjour) so viewers can find it by name.
    pub advertise: bool,
    /// Act on what the viewer types and clicks. Off: it can only watch.
    pub inject_input: bool,
    pub sync_clipboard: bool,
    /// A pasteboard of this name in place of this Mac's clipboard: for trying the two ends'
    /// clipboards out without touching what the person at this Mac has copied.
    pub clipboard_name: Option<String>,
    /// Offer the viewer this Mac's virtual camera and microphone, where they are installed.
    pub uplink_devices: bool,
    /// Stand-ins for that camera and microphone, in place of any that are installed.
    pub stand_in_devices: Option<Arc<StandInDevices>>,
    pub source: HostSource,
}

/// In place of this Mac's virtual camera and microphone, for trying things out without them:
/// what an app here is said to have open, and a count of what the viewer sent for it. A host
/// given one says it has both devices, and touches neither that may really be installed.
#[derive(Debug, Default)]
pub struct StandInDevices {
    /// An app here has the camera, or the microphone, open.
    pub camera_wanted: AtomicBool,
    pub mic_wanted: AtomicBool,
    /// The viewer's camera pictures that arrived and decoded, and its microphone's packets.
    pub camera_frames: AtomicU64,
    pub mic_packets: AtomicU64,
}

impl HostConfig {
    /// Sharing this Mac's screen on the usual port, under this name and key.
    pub fn new(access_key: impl Into<String>, host_name: impl Into<String>) -> Self {
        Self {
            access_key: access_key.into(),
            host_name: host_name.into(),
            port: remotemac_core::DEFAULT_PORT,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            mute_speakers: false,
            advertise: true,
            inject_input: true,
            sync_clipboard: true,
            clipboard_name: None,
            uplink_devices: true,
            stand_in_devices: None,
            source: HostSource::Screen,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    Listening { port: u16 },
    Stopped,
    Failed(String),
    /// The port is another program's: as a rule one that shares this Mac already (the RemoteMac
    /// app, or another app with this crate in it), which has an access key of its own. A viewer
    /// that comes to this Mac reaches that one.
    PortTaken { port: u16 },
    /// A viewer (by the name it gave) has connected and holds the access key.
    ClientConnected(String),
    /// The viewer has gone, and why if there is a reason.
    ClientDisconnected(Option<String>),
}

/// What a viewer has sent to be typed, clicked and scrolled here, counted by kind and by
/// nothing else: not which key, nor where.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputCounts {
    /// The pointer moving, with or without a button down.
    pub moves: usize,
    /// Buttons going down and coming up.
    pub buttons: usize,
    /// Scrolling and pinching.
    pub scrolls: usize,
    /// Keys going down and coming up, the modifier keys among them.
    pub keys: usize,
}

impl InputCounts {
    pub(crate) fn count(&mut self, event: &InputEvent) {
        match event {
            InputEvent::MouseMove { .. } => self.moves += 1,
            InputEvent::MouseButton { .. } => self.buttons += 1,
            InputEvent::Scroll { .. } | InputEvent::Magnify { .. } => self.scrolls += 1,
            InputEvent::Key { .. } | InputEvent::FlagsChanged { .. } => self.keys += 1,
        }
    }

    pub fn total(&self) -> usize {
        self.moves + self.buttons + self.scrolls + self.keys
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostSessionStats {
    /// Frames of the screen changing. Passes that only sharpen a still picture are not
    /// counted: they say nothing about how smoothly anything moves.
    pub fps: f64,
    /// Frames the screen capture delivered, and those of them that never made it through the encoder.
    pub captured_fps: f64,
    pub lost_fps: f64,
    pub bitrate_mbps: f64,
    pub target_mbps: f64,
    pub encode_ms: f64,
    pub width: usize,
    pub height: usize,
    pub rtt_ms: f64,
    /// How often the display being shown refreshes: the most frames per second there can be.
    pub display_hz: usize,
    /// The display was made for this viewer rather than being this Mac's own.
    pub display_made_for_viewer: bool,
    pub camera_active: bool,
    pub mic_active: bool,
    /// Microphone audio received from the viewer: packets so far and the loudest recent sample (0…1).
    pub mic_packets: usize,
    pub mic_peak: f32,
    /// Keyboard and pointer events received from the viewer so far, whether or not this Mac
    /// acts on them.
    pub input: InputCounts,
}

type Events = Arc<dyn Fn(HostEvent) + Send + Sync>;

/// This Mac, shared. Events are delivered on a thread of the library's own.
pub struct Host {
    events: Events,
    running: Arc<Mutex<Option<Running>>>,
    quitting: Mutex<Option<QuitObserver>>,
}

/// Hears that the app is about to quit.
struct QuitObserver(Retained<ProtocolObject<dyn NSObjectProtocol>>);

// SAFETY: the token is only ever handed back to the notification centre, which may be used
// from any thread.
unsafe impl Send for QuitObserver {}
unsafe impl Sync for QuitObserver {}

/// How long an app that is quitting waits for a session to put this Mac back as it was.
const QUIT_SETTLE: Duration = Duration::from_millis(600);

struct Running {
    stop: watch::Sender<bool>,
    server: Arc<Server>,
    /// A Mac that is shared does not go to sleep on the viewer who may come. (Its display
    /// may: a session wakes it.)
    _awake: Activity,
}

impl Host {
    pub fn new(on_event: impl Fn(HostEvent) + Send + Sync + 'static) -> Self {
        Self { events: Arc::new(on_event), running: Arc::new(Mutex::new(None)), quitting: Mutex::new(None) }
    }

    /// An app that quits while its Mac is being viewed must not leave keys held down for the
    /// viewer or the speakers muted: the session is ended, and waited for, before it goes.
    fn stop_when_the_app_quits(&self) {
        let mut quitting = self.quitting.lock().unwrap();
        if quitting.is_some() {
            return;
        }
        let running: Weak<Mutex<Option<Running>>> = Arc::downgrade(&self.running);
        let block = RcBlock::new(move |_: NonNull<NSNotification>| {
            let Some(running) = running.upgrade() else { return };
            let taken = running.lock().unwrap().take();
            if let Some(taken) = taken {
                taken.shut_down_and_settle(QUIT_SETTLE);
            }
        });
        // SAFETY: a notification the app posts on its main thread; the block touches only what
        // any thread may, and the token is kept until the host is dropped.
        let token = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(Some(NSApplicationWillTerminateNotification), None, None, &block)
        };
        *quitting = Some(QuitObserver(token));
    }

    /// Start sharing (stopping first, if already sharing). Returns at once: `Listening`,
    /// `PortTaken` or `Failed` follows.
    pub fn start(&self, config: HostConfig) {
        self.stop_when_the_app_quits();
        let mut running = self.running.lock().unwrap();
        if let Some(previous) = running.take() {
            previous.shut_down();
        }
        let (stop, stopped) = watch::channel(false);
        let server = Arc::new(Server {
            config: Arc::new(config),
            events: self.events.clone(),
            active: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(0),
            flows: Mutex::new(HashMap::new()),
            port: Mutex::new(0),
        });
        if server.config.source == HostSource::Screen {
            HostDisplayManager::shared().set_sharing(true);
            let shown = Arc::downgrade(&server);
            HostDisplayManager::shared().on_change(move || {
                if let Some(server) = shown.upgrade() {
                    let sessions: Vec<Arc<Session>> = server.active.lock().unwrap().values().cloned().collect();
                    sessions.iter().for_each(|session| session.displays_changed());
                }
            });
        }
        remotemac_net::runtime().spawn(server.clone().serve(stopped));
        *running = Some(Running { stop, server, _awake: Activity::begin_sharing("RemoteMac is sharing this Mac") });
    }

    pub fn stop(&self) {
        let running = self.running.lock().unwrap().take();
        if let Some(running) = running {
            running.shut_down();
            (self.events)(HostEvent::Stopped);
        }
    }

    /// Stop sharing and wait, for as long as `within`, until a session that was running has put
    /// this Mac back as it was (keys let go, speakers back). For a program about to exit.
    pub fn stop_and_settle(&self, within: Duration) {
        let running = self.running.lock().unwrap().take();
        if let Some(running) = running {
            running.shut_down_and_settle(within);
            (self.events)(HostEvent::Stopped);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.lock().unwrap().is_some()
    }

    /// The port being listened on, once `Listening` has been said.
    pub fn port(&self) -> Option<u16> {
        let running = self.running.lock().unwrap();
        let port = *running.as_ref()?.server.port.lock().unwrap();
        (port != 0).then_some(port)
    }

    /// Send the viewers away, of every screen (they may come back).
    pub fn disconnect_client(&self) {
        let sessions: Vec<Arc<Session>> = match self.running.lock().unwrap().as_ref() {
            Some(running) => running.server.active.lock().unwrap().values().cloned().collect(),
            None => return,
        };
        for session in sessions {
            session.close(Some("Disconnected by the host".to_string()));
        }
    }

    /// The name the connected viewer gave, if one is connected: the desktop's, or failing
    /// that the viewer of the first screen beside it that has one.
    pub fn client(&self) -> Option<String> {
        let running = self.running.lock().unwrap();
        let active = running.as_ref()?.server.active.lock().unwrap();
        active.values().next().map(|session| session.client_name.clone())
    }

    /// How the session with the connected viewer is doing: the desktop's, or failing that
    /// the first screen's beside it that has one.
    pub fn stats(&self) -> Option<HostSessionStats> {
        self.screen_stats().into_iter().next().map(|(_, stats)| stats)
    }

    /// How each screen's session is doing, by the screen's number (0: the desktop).
    pub fn screen_stats(&self) -> Vec<(u8, HostSessionStats)> {
        let sessions: Vec<(u8, Arc<Session>)> = match self.running.lock().unwrap().as_ref() {
            Some(running) => running.server.active.lock().unwrap().iter().map(|(screen, session)| (*screen, session.clone())).collect(),
            None => return Vec::new(),
        };
        sessions.into_iter().map(|(screen, session)| (screen, session.stats())).collect()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(QuitObserver(token)) = self.quitting.lock().unwrap().take() {
            // SAFETY: the token this notification centre gave.
            unsafe { NSNotificationCenter::defaultCenter().removeObserver(token.as_ref()) };
        }
        let running = self.running.lock().unwrap().take();
        if let Some(running) = running {
            running.shut_down();
        }
    }
}

impl Running {
    /// Stops listening and ends the sessions, which are returned: each puts this Mac back as
    /// it was a moment later, on a thread of its own.
    fn shut_down(self) -> Vec<Arc<Session>> {
        let _ = self.stop.send(true);
        let sessions: Vec<Arc<Session>> = std::mem::take(&mut *self.server.active.lock().unwrap()).into_values().collect();
        for session in &sessions {
            session.close(Some("Host stopped sharing".to_string()));
        }
        if self.server.config.source == HostSource::Screen {
            HostDisplayManager::shared().set_sharing(false);
        }
        sessions
    }

    fn shut_down_and_settle(self, within: Duration) {
        let sessions = self.shut_down();
        let until = std::time::Instant::now() + within;
        while sessions.iter().any(|session| !session.is_settled()) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct Server {
    config: Arc<HostConfig>,
    events: Events,
    /// The session each screen has, by the screen's number (0: the desktop).
    active: Mutex<BTreeMap<u8, Arc<Session>>>,
    /// Connections that have not got as far as a session yet.
    pending: Mutex<usize>,
    /// Whose datagrams are whose: the media flows of sessions, by where they come from.
    flows: Mutex<HashMap<SocketAddr, Arc<UdpLink>>>,
    port: Mutex<u16>,
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// A listener and a media socket on the same port, for IPv6 and IPv4 both where the system
/// allows one socket for the two. A port that's asked for and is somebody's is nobody else's:
/// IPv4 alone is for a system without the other, not a way round whoever has the port.
fn bind(port: u16) -> io::Result<(TcpListener, UdpSocket, u16)> {
    // A program with only IPv4's side of the port leaves IPv6's free to take, and the two would
    // then each be reached by a part of the network, each with its own access key.
    if port != 0 {
        let probe = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
        probe.set_reuse_address(true)?;
        if let Err(error) = probe.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())
            && error.kind() == io::ErrorKind::AddrInUse
        {
            return Err(error);
        }
    }
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "no address to listen on");
    for address in [SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)), SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))] {
        // With no port asked for, the one TCP is given may be taken for UDP: try a few.
        for _ in 0..if port == 0 { 8 } else { 1 } {
            let domain = if address.is_ipv4() { socket2::Domain::IPV4 } else { socket2::Domain::IPV6 };
            let attempt = (|| {
                let socket = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
                if address.is_ipv6() {
                    let _ = socket.set_only_v6(false);
                }
                socket.set_reuse_address(true)?;
                socket.set_nonblocking(true)?;
                socket.bind(&address.into())?;
                socket.listen(16)?;
                let listener: std::net::TcpListener = socket.into();
                let bound = listener.local_addr()?;
                let udp = remotemac_net::udp::bind(SocketAddr::new(address.ip(), bound.port()))?;
                let _guard = remotemac_net::runtime().enter();
                Ok::<_, io::Error>((TcpListener::from_std(listener)?, udp, bound.port()))
            })();
            match attempt {
                Ok(bound) => return Ok(bound),
                Err(error) if port != 0 && error.kind() == io::ErrorKind::AddrInUse => return Err(error),
                Err(error) => last = error,
            }
        }
    }
    Err(last)
}

impl Server {
    fn emit(&self, event: HostEvent) {
        (self.events)(event);
    }

    async fn serve(self: Arc<Self>, mut stopped: watch::Receiver<bool>) {
        let (listener, socket, port) = match bind(self.config.port) {
            Ok(bound) => bound,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                self.emit(HostEvent::PortTaken { port: self.config.port });
                return;
            }
            Err(error) => {
                self.emit(HostEvent::Failed(error.to_string()));
                return;
            }
        };
        let socket = Arc::new(socket);
        *self.port.lock().unwrap() = port;
        // Kept for as long as this is listening: dropping it takes the name off the network.
        let _advertiser = if self.config.advertise {
            match Advertiser::start(Some(&self.config.host_name), port) {
                Ok(advertiser) => Some(advertiser),
                Err(error) => {
                    info!("could not announce this Mac on the network: {error}");
                    None
                }
            }
        } else {
            None
        };
        self.emit(HostEvent::Listening { port });

        let mut datagram = vec![0u8; 65536];
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => self.accept(stream, port),
                    Err(error) => {
                        // Out of descriptors, say: nothing to do but wait and listen again.
                        info!("could not accept a connection: {error}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                },
                received = socket.recv_from(&mut datagram) => {
                    let Ok((length, peer)) = received else { continue };
                    self.media_arrived(&socket, peer, &datagram[..length]);
                }
            }
        }
    }

    /// A datagram: for the session whose flow it belongs to, or the first of a new flow, which
    /// the session waiting for one takes if the datagram proves it comes from its viewer.
    /// Anything else is ignored.
    fn media_arrived(&self, socket: &Arc<UdpSocket>, peer: SocketAddr, datagram: &[u8]) {
        let known = self.flows.lock().unwrap().get(&peer).cloned();
        if let Some(link) = known {
            link.deliver(Bytes::copy_from_slice(datagram));
            return;
        }
        let waiting: Vec<Arc<Session>> = self.active.lock().unwrap().values().cloned().collect();
        for session in waiting {
            if let Some(link) = session.accept_media(socket, peer, datagram) {
                self.flows.lock().unwrap().insert(peer, link);
                return;
            }
        }
    }

    /// How many screens beside its desktop this Mac shows.
    fn extra_screens(&self) -> u8 {
        match self.config.source {
            HostSource::Screen => HostDisplayManager::extra_screens(),
            // Nobody's screen, as many times over as there can be.
            HostSource::TestPattern { .. } => Welcome::MOST_EXTRA_SCREENS,
        }
    }

    fn accept(self: &Arc<Self>, stream: TcpStream, port: u16) {
        {
            let mut pending = self.pending.lock().unwrap();
            if *pending >= 8 {
                return; // dropping the stream closes it
            }
            *pending += 1;
        }
        let server = self.clone();
        remotemac_net::runtime().spawn(async move {
            let started = Instant::now();
            let reached_at = stream.local_addr().ok();
            let greeted = tokio::time::timeout(Duration::from_secs(8), server.greet(stream)).await;
            *server.pending.lock().unwrap() -= 1;
            let Ok(Some((channel, keys, client_name, request))) = greeted else { return };
            let (reader, writer) = channel.split();
            let control = writer.into_sender();
            let (screen, screens) = (request.screen, server.extra_screens());
            if screen > screens {
                let reason = match screens {
                    0 => "This Mac can't be given a screen beside its desktop: that takes macOS 14 or later.".to_string(),
                    _ => format!("This Mac shows {screens} screens beside its desktop, and no more."),
                };
                control.send(&ControlMessage::Reject { reason });
                // (Long enough for it to be read before the connection goes.)
                tokio::time::sleep(Duration::from_millis(200)).await;
                return;
            }
            let (commands, receiver) = mpsc::unbounded_channel();
            let owner = Arc::downgrade(&server);
            let asked = owner.clone();
            let session = Session::new(
                NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
                client_name,
                request,
                server.config.clone(),
                screens,
                control.clone(),
                keys,
                Handshake::random_nonce(),
                reached_at,
                commands,
                Box::new(move |session, reason| {
                    if let Some(server) = owner.upgrade() {
                        server.session_closed(session, reason);
                    }
                }),
                Box::new(move |session, ask| {
                    if let Some(server) = asked.upgrade() {
                        server.asked(session, ask);
                    }
                }),
            );
            {
                // One controller of a screen at a time: the newest authenticated viewer wins.
                let mut active = server.active.lock().unwrap();
                if let Some(previous) = active.insert(screen, session.clone()) {
                    previous.close(Some("Another viewer connected".to_string()));
                }
            }
            server.emit(HostEvent::ClientConnected(session.client_name.clone()));
            control.send(&session.welcome(port));
            session.run(reader, receiver, started).await;
        });
    }

    /// The greeting and the hello. Getting as far as a hello that decrypts means the viewer
    /// holds the access key.
    async fn greet(&self, stream: TcpStream) -> Option<(ControlChannel, remotemac_core::SessionKeys, String, VideoRequest)> {
        let mut channel = ControlChannel::new(stream);
        let keys = channel.greet_as_host(&self.config.access_key).await.ok()?;
        match channel.reader.read_message().await.ok()? {
            ControlMessage::Hello(hello) => Some((channel, keys, hello.client_name, hello.video)),
            _ => None,
        }
    }

    /// A viewer asks for a screen to go, or for all of them to be started over. The sessions
    /// that show what goes are ended first, and what they had is let go of; then it goes.
    fn asked(self: &Arc<Self>, session: &Session, ask: ScreensAsk) {
        let ended = {
            let active = self.active.lock().unwrap();
            match ask {
                // The desktop is not a screen beside itself: it goes with a reset only.
                ScreensAsk::Remove(0) => return,
                ScreensAsk::Remove(screen) => {
                    let shown: Vec<Arc<Session>> = active.get(&screen).cloned().into_iter().collect();
                    if let Some(other) = shown.iter().find(|other| other.client_name != session.client_name) {
                        info!("screen {screen} stays: {} is being shown it, and {} asked for it to go", other.client_name, session.client_name);
                        return;
                    }
                    info!("{} asked for screen {screen} to go", session.client_name);
                    shown
                }
                ScreensAsk::Reset => {
                    info!("{} asked for the screens to be started over", session.client_name);
                    active.values().cloned().collect()
                }
                // The session's own to answer.
                ScreensAsk::Trouble | ScreensAsk::Log => return,
            }
        };
        let why = if ask == ScreensAsk::Reset { ScreensAsk::STARTING_OVER } else { ScreensAsk::REMOVED };
        for session in &ended {
            session.close(Some(why.to_string()));
        }
        if self.config.source != HostSource::Screen {
            return;
        }
        // (On a thread of its own: it waits, for the sessions and then for the system.)
        std::thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(1);
            while ended.iter().any(|session| !session.is_settled()) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            match ask {
                ScreensAsk::Remove(screen) => {
                    HostDisplayManager::shared().remove_extra(screen);
                }
                _ => HostDisplayManager::shared().reset(),
            }
        });
    }

    fn session_closed(&self, session: &Session, reason: Option<String>) {
        if let Some(peer) = session.media_peer() {
            self.flows.lock().unwrap().remove(&peer);
        }
        let (was_active, left) = {
            let mut active = self.active.lock().unwrap();
            let screen = active.iter().find(|(_, current)| current.id == session.id).map(|(screen, _)| *screen);
            if let Some(screen) = screen {
                active.remove(&screen);
            }
            (screen.is_some(), active.values().next().map(|other| other.client_name.clone()))
        };
        // (A viewer pushed aside by a newer one is no longer the active one: nothing to say.)
        if !was_active {
            return;
        }
        match left {
            // Somebody is still shown another of its screens: it is theirs that is connected.
            Some(other) => self.emit(HostEvent::ClientConnected(other)),
            None => self.emit(HostEvent::ClientDisconnected(reason)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A port another program listens on isn't shared with it, on either kind of address.
    #[test]
    fn a_port_that_is_taken_is_left_to_whoever_has_it() {
        for address in ["[::]:0", "0.0.0.0:0"] {
            let Ok(theirs) = std::net::TcpListener::bind(address) else { continue };
            let port = theirs.local_addr().unwrap().port();
            let error = bind(port).expect_err("the port is taken");
            assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{address}");
            // And it's there to take once they've gone.
            drop(theirs);
            assert_eq!(bind(port).expect("the port is free").2, port, "{address}");
        }
    }

    #[test]
    fn what_a_viewer_sends_is_counted_by_kind() {
        let mut counts = InputCounts::default();
        for event in [
            InputEvent::MouseMove { x: 0.5, y: 0.5, dx: 1.0, dy: 0.0 },
            InputEvent::MouseMove { x: 0.6, y: 0.5, dx: 1.0, dy: 0.0 },
            InputEvent::MouseButton { button: 0, down: true, x: 0.6, y: 0.5, click_count: 1, modifiers: 0 },
            InputEvent::MouseButton { button: 0, down: false, x: 0.6, y: 0.5, click_count: 1, modifiers: 0 },
            InputEvent::Scroll { dx: 0.0, dy: -3.0, phase: 0, momentum_phase: 0, continuous: true, x: 0.6, y: 0.5, modifiers: 0 },
            InputEvent::Magnify { delta: 0.1, phase: 1 },
            InputEvent::Key { code: 80, down: true, is_repeat: false, modifiers: 0 },
            InputEvent::Key { code: 80, down: false, is_repeat: false, modifiers: 0 },
            InputEvent::FlagsChanged { code: 56, modifiers: 1 << 17 },
        ] {
            counts.count(&event);
        }
        assert_eq!(counts, InputCounts { moves: 2, buttons: 2, scrolls: 2, keys: 3 });
        assert_eq!(counts.total(), 9);
    }
}
