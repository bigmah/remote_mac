//! The messages of the control channel (TCP): the hello, input, what to stream and how it is going.
//!
//! Fields are only ever added at the end of a message. A reader stops where its own version ends,
//! and takes the defaults for anything a shorter (older) message leaves out, so either end can be
//! the newer one.

use crate::bytes::{ByteReader, ByteWriter, Truncated};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    UnknownType,
    Malformed,
    Truncated,
}

impl From<Truncated> for WireError {
    fn from(_: Truncated) -> Self {
        WireError::Truncated
    }
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            WireError::UnknownType => "unknown message type",
            WireError::Malformed => "malformed message",
            WireError::Truncated => "truncated message",
        })
    }
}

impl std::error::Error for WireError {}

// ---------------------------------------------------------------- input

/// Keyboard and pointer events sent from the viewer to the host.
/// Positions are normalised to the captured display (0…1, origin top-left).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    MouseMove { x: f32, y: f32, dx: f32, dy: f32 },
    /// button: 0 left, 1 right, 2+ other.
    MouseButton { button: u8, down: bool, x: f32, y: f32, click_count: u8, modifiers: u32 },
    /// Pixel-precise scroll with the trackpad's gesture and momentum phases kept, so the host
    /// gets the same inertial scrolling a local trackpad would produce.
    Scroll { dx: f32, dy: f32, phase: u8, momentum_phase: u8, continuous: bool, x: f32, y: f32, modifiers: u32 },
    Key { code: u16, down: bool, is_repeat: bool, modifiers: u32 },
    FlagsChanged { code: u16, modifiers: u32 },
    /// Trackpad pinch (a magnification delta) with its gesture phase.
    Magnify { delta: f32, phase: u8 },
}

impl InputEvent {
    fn encode(&self, w: &mut ByteWriter) {
        match *self {
            InputEvent::MouseMove { x, y, dx, dy } => {
                w.u8(1);
                w.f32(x);
                w.f32(y);
                w.f32(dx);
                w.f32(dy);
            }
            InputEvent::MouseButton { button, down, x, y, click_count, modifiers } => {
                w.u8(2);
                w.u8(button);
                w.bool(down);
                w.f32(x);
                w.f32(y);
                w.u8(click_count);
                w.u32(modifiers);
            }
            InputEvent::Scroll { dx, dy, phase, momentum_phase, continuous, x, y, modifiers } => {
                w.u8(3);
                w.f32(dx);
                w.f32(dy);
                w.u8(phase);
                w.u8(momentum_phase);
                w.bool(continuous);
                w.f32(x);
                w.f32(y);
                w.u32(modifiers);
            }
            InputEvent::Key { code, down, is_repeat, modifiers } => {
                w.u8(4);
                w.u16(code);
                w.bool(down);
                w.bool(is_repeat);
                w.u32(modifiers);
            }
            InputEvent::FlagsChanged { code, modifiers } => {
                w.u8(5);
                w.u16(code);
                w.u32(modifiers);
            }
            InputEvent::Magnify { delta, phase } => {
                w.u8(6);
                w.f32(delta);
                w.u8(phase);
            }
        }
    }

    fn decode(r: &mut ByteReader<'_>) -> Result<InputEvent, WireError> {
        Ok(match r.u8()? {
            1 => InputEvent::MouseMove { x: r.f32()?, y: r.f32()?, dx: r.f32()?, dy: r.f32()? },
            2 => InputEvent::MouseButton {
                button: r.u8()?,
                down: r.bool()?,
                x: r.f32()?,
                y: r.f32()?,
                click_count: r.u8()?,
                modifiers: r.u32()?,
            },
            3 => InputEvent::Scroll {
                dx: r.f32()?,
                dy: r.f32()?,
                phase: r.u8()?,
                momentum_phase: r.u8()?,
                continuous: r.bool()?,
                x: r.f32()?,
                y: r.f32()?,
                modifiers: r.u32()?,
            },
            4 => InputEvent::Key { code: r.u16()?, down: r.bool()?, is_repeat: r.bool()?, modifiers: r.u32()? },
            5 => InputEvent::FlagsChanged { code: r.u16()?, modifiers: r.u32()? },
            6 => InputEvent::Magnify { delta: r.f32()?, phase: r.u8()? },
            _ => return Err(WireError::UnknownType),
        })
    }
}

// ---------------------------------------------------------------- session setup

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VideoCodec {
    Hevc = 1,
    H264 = 2,
}

impl VideoCodec {
    pub fn from_raw(v: u8) -> Option<Self> {
        match v {
            1 => Some(VideoCodec::Hevc),
            2 => Some(VideoCodec::H264),
            _ => None,
        }
    }
}

/// Which of the host's displays the viewer is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum RemoteDisplayChoice {
    /// A display made for this viewer if the host has no monitor of its own (a Mac mini in a
    /// cupboard); otherwise the host's.
    #[default]
    Automatic = 0,
    /// Always a display made for this viewer: the size and sharpness of its window, the refresh
    /// rate of its screen. Monitors attached to the host mirror it while the viewer is connected.
    Matched = 1,
    /// Always the host's own display, whatever it is.
    HostsOwn = 2,
}

impl RemoteDisplayChoice {
    pub fn from_raw(v: u8) -> Option<Self> {
        match v {
            0 => Some(RemoteDisplayChoice::Automatic),
            1 => Some(RemoteDisplayChoice::Matched),
            2 => Some(RemoteDisplayChoice::HostsOwn),
            _ => None,
        }
    }
}

/// What the viewer would like the host to stream. Sent in the hello, and again whenever the
/// viewer's picture changes size, the user changes a quality setting, or the picture goes from a
/// tile in a grid to the whole panel and back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoRequest {
    /// Viewer drawable size in pixels. The host never streams more pixels than this.
    pub viewport_width: u16,
    pub viewport_height: u16,
    pub max_fps: u8,
    pub max_bitrate_kbps: u32,
    /// Ask for 4:4:4 chroma (sharper coloured text) when both ends support it.
    pub prefer_444: bool,
    /// The viewer draws the pointer itself (no network delay); the host leaves it out of the video.
    pub client_side_cursor: bool,
    /// Cap on the long edge of the stream in pixels (0 = no cap beyond the viewport).
    pub max_long_edge: u16,
    /// Pixels per point on the viewer's screen (2 on a Retina display), so a display made for the
    /// viewer is as sharp as its window. 0 = not said (a viewer from before this field existed).
    pub viewport_scale: u8,
    pub display: RemoteDisplayChoice,
    /// Send the host's sound as well. A tile in a grid is silent: only the Mac that fills the
    /// panel is heard. (From a viewer that doesn't say: yes.)
    pub system_audio: bool,
    /// Nobody is looking (the panel is hidden): about a frame a second is plenty, and no sound.
    pub idle: bool,
    /// Which of the host's screens: 0 is its desktop, and 1 and up are screens of their own
    /// beside it, each a display the host makes (see [`Welcome::extra_screens`]). Said in the
    /// hello and the same for as long as the connection lasts: a viewer that shows two of a
    /// Mac's screens is connected to it twice.
    pub screen: u8,
}

impl VideoRequest {
    pub fn new(viewport_width: u16, viewport_height: u16) -> Self {
        Self {
            viewport_width,
            viewport_height,
            max_fps: 60,
            max_bitrate_kbps: 40_000,
            prefer_444: false,
            client_side_cursor: true,
            max_long_edge: 0,
            viewport_scale: 0,
            display: RemoteDisplayChoice::Automatic,
            system_audio: true,
            idle: false,
            screen: 0,
        }
    }

    fn encode(&self, w: &mut ByteWriter) {
        w.u16(self.viewport_width);
        w.u16(self.viewport_height);
        w.u8(self.max_fps);
        w.u32(self.max_bitrate_kbps);
        w.bool(self.prefer_444);
        w.bool(self.client_side_cursor);
        w.u16(self.max_long_edge);
        w.u8(self.viewport_scale);
        w.u8(self.display as u8);
        w.bool(self.system_audio);
        w.bool(self.idle);
        w.u8(self.screen);
    }

    fn decode(r: &mut ByteReader<'_>) -> Result<VideoRequest, WireError> {
        let mut v = VideoRequest::new(r.u16()?, r.u16()?);
        v.max_fps = r.u8()?;
        v.max_bitrate_kbps = r.u32()?;
        v.prefer_444 = r.bool()?;
        v.client_side_cursor = r.bool()?;
        v.max_long_edge = r.u16()?;
        if r.remaining() >= 2 {
            v.viewport_scale = r.u8()?;
            // A choice this version doesn't know is one it can't honour: show the host's own display.
            v.display = RemoteDisplayChoice::from_raw(r.u8()?).unwrap_or(RemoteDisplayChoice::HostsOwn);
        }
        if r.remaining() >= 2 {
            v.system_audio = r.bool()?;
            v.idle = r.bool()?;
        }
        if r.remaining() >= 1 {
            v.screen = r.u8()?;
        }
        Ok(v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub client_name: String,
    pub app_version: String,
    pub video: VideoRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub host_name: String,
    pub app_version: String,
    pub udp_port: u16,
    /// Random token the viewer echoes in its first UDP datagram to bind the media flow.
    pub session_token: Vec<u8>,
    pub has_virtual_camera: bool,
    pub has_virtual_mic: bool,
    /// How many screens beside its desktop the host will show ([`VideoRequest::screen`] 1 to
    /// this many). 0 from one that has only its desktop, or is from before there were any.
    pub extra_screens: u8,
    /// Whether the host does what a [`ScreensAsk`] asks. False from one from before there were
    /// any, which would take the message for nonsense and end the connection: it is not sent one.
    pub takes_asks: bool,
}

/// What a viewer asks of the host about its screens, over any of its connections to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreensAsk {
    /// Tell this viewer what is wrong with the displays, when something is
    /// ([`ControlMessage::Trouble`]): it knows the message, as one from before doesn't.
    Trouble,
    /// This screen beside the desktop (1 and up) is not wanted any more: take it away. Left
    /// where it is if another viewer is being shown it.
    Remove(u8),
    /// Take away every display that was made here, end the sessions that were shown them, and
    /// start over.
    Reset,
    /// Send what the host has written down of what it did ([`ControlMessage::Log`]).
    Log,
}

impl ScreensAsk {
    /// Why a session ends whose screen was taken away ([`ScreensAsk::Remove`]): the viewer is not
    /// to connect to it again by itself, which would have it made anew.
    pub const REMOVED: &str = "This screen was removed";
    /// Why sessions end when a host starts over ([`ScreensAsk::Reset`]): their viewers come back.
    pub const STARTING_OVER: &str = "Its screens are starting over";
}

impl Welcome {
    /// The most screens beside its desktop a host shows.
    pub const MOST_EXTRA_SCREENS: u8 = 3;
}

/// Describes the stream the host is currently producing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    pub width: u16,
    pub height: u16,
    pub display_points_width: u16,
    pub display_points_height: u16,
    pub fps: u8,
    pub codec: VideoCodec,
    pub chroma_444: bool,
    /// True when the host is compositing the pointer into the video (the viewer should hide its own).
    pub cursor_in_video: bool,
    /// How often the display being shown refreshes (Hz): the most frames per second there can be,
    /// whatever was asked for. 0 = not said.
    pub display_refresh: u8,
    /// The display was made for this viewer (see [`RemoteDisplayChoice`]) rather than being the host's own.
    pub display_made_for_viewer: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CursorShape {
    pub id: u64,
    pub hot_x: f32,
    pub hot_y: f32,
    /// Size in points.
    pub width: f32,
    pub height: f32,
    /// PNG data; empty when the viewer is expected to have `id` cached already.
    pub png: Vec<u8>,
}

/// Periodic feedback from whichever side is receiving a video stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReceiverReport {
    pub frames_delivered: u32,
    pub packets_received: u32,
    pub packets_lost: u32,
    pub keyframe_requests: u32,
    /// Smoothed queueing delay above the path's observed minimum, in ms.
    pub excess_delay_ms: f32,
    pub rtt_ms: f32,
}

/// What the host's end of the stream did over the last second, for the viewer's statistics: when
/// the picture is not as smooth as it should be, this says whether the frames were ever there to send.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostReport {
    /// Frames the screen capture delivered: how often the picture on the host actually changed,
    /// up to the stream's frame rate.
    pub captured_fps: f32,
    /// Frames that were encoded and sent.
    pub sent_fps: f32,
    /// Frames captured but never sent: the encoder was still busy with earlier ones, or dropped them.
    pub lost_fps: f32,
    /// Median time a frame spent in the encoder.
    pub encode_ms: f32,
    /// Captured frames that came a refresh or more later than the one before had led to expect,
    /// while the screen was changing on every refresh: the host's own display stuttering.
    pub capture_gaps: f32,
}

// ---------------------------------------------------------------- control messages

#[derive(Debug, Clone, PartialEq)]
pub enum ControlMessage {
    Hello(Hello),
    Welcome(Welcome),
    Reject { reason: String },
    Input(InputEvent),
    VideoRequest(VideoRequest),
    StreamInfo(StreamInfo),
    /// The receiver of a video stream asks its sender for a fresh keyframe.
    RequestKeyframe,
    CursorShape(CursorShape),
    CursorVisible(bool),
    /// The host tells the viewer whether an app there has the virtual camera / microphone open.
    DeviceDemand { camera: bool, microphone: bool },
    /// The viewer tells the host what it is currently sending.
    UplinkState { camera: bool, microphone: bool },
    ReceiverReport(ReceiverReport),
    Clipboard(String),
    Bye { reason: String },
    /// The host tells the viewer how its end of the stream is doing (about once a second).
    HostReport(HostReport),
    /// To a host that takes them only ([`Welcome::takes_asks`]).
    Ask(ScreensAsk),
    /// The end of the host's log, for a viewer that asked for it.
    Log(String),
    /// What is wrong with the host's displays, in words for whoever is looking. Empty: nothing
    /// any more. To a viewer that asked to be told only.
    Trouble(String),
}

impl ControlMessage {
    pub fn encoded(&self) -> Vec<u8> {
        let mut w = ByteWriter::with_capacity(64);
        match self {
            ControlMessage::Hello(h) => {
                w.u8(1);
                w.string(&h.client_name);
                w.string(&h.app_version);
                h.video.encode(&mut w);
            }
            ControlMessage::Welcome(m) => {
                w.u8(2);
                w.string(&m.host_name);
                w.string(&m.app_version);
                w.u16(m.udp_port);
                w.blob(&m.session_token);
                w.bool(m.has_virtual_camera);
                w.bool(m.has_virtual_mic);
                w.u8(m.extra_screens);
                w.bool(m.takes_asks);
            }
            ControlMessage::Reject { reason } => {
                w.u8(3);
                w.string(reason);
            }
            ControlMessage::Input(e) => {
                w.u8(4);
                e.encode(&mut w);
            }
            ControlMessage::VideoRequest(v) => {
                w.u8(5);
                v.encode(&mut w);
            }
            ControlMessage::StreamInfo(s) => {
                w.u8(6);
                w.u16(s.width);
                w.u16(s.height);
                w.u16(s.display_points_width);
                w.u16(s.display_points_height);
                w.u8(s.fps);
                w.u8(s.codec as u8);
                w.bool(s.chroma_444);
                w.bool(s.cursor_in_video);
                w.u8(s.display_refresh);
                w.bool(s.display_made_for_viewer);
            }
            ControlMessage::RequestKeyframe => w.u8(7),
            ControlMessage::CursorShape(c) => {
                w.u8(8);
                w.u64(c.id);
                w.f32(c.hot_x);
                w.f32(c.hot_y);
                w.f32(c.width);
                w.f32(c.height);
                w.blob(&c.png);
            }
            ControlMessage::CursorVisible(v) => {
                w.u8(9);
                w.bool(*v);
            }
            ControlMessage::DeviceDemand { camera, microphone } => {
                w.u8(10);
                w.bool(*camera);
                w.bool(*microphone);
            }
            ControlMessage::UplinkState { camera, microphone } => {
                w.u8(11);
                w.bool(*camera);
                w.bool(*microphone);
            }
            ControlMessage::ReceiverReport(r) => {
                w.u8(12);
                w.u32(r.frames_delivered);
                w.u32(r.packets_received);
                w.u32(r.packets_lost);
                w.u32(r.keyframe_requests);
                w.f32(r.excess_delay_ms);
                w.f32(r.rtt_ms);
            }
            ControlMessage::Clipboard(s) => {
                w.u8(13);
                w.blob(s.as_bytes());
            }
            ControlMessage::Bye { reason } => {
                w.u8(14);
                w.string(reason);
            }
            ControlMessage::HostReport(h) => {
                w.u8(15);
                w.f32(h.captured_fps);
                w.f32(h.sent_fps);
                w.f32(h.lost_fps);
                w.f32(h.encode_ms);
                w.f32(h.capture_gaps);
            }
            ControlMessage::Ask(ask) => {
                w.u8(16);
                let (kind, screen) = match ask {
                    ScreensAsk::Trouble => (0, 0),
                    ScreensAsk::Remove(screen) => (1, *screen),
                    ScreensAsk::Reset => (2, 0),
                    ScreensAsk::Log => (3, 0),
                };
                w.u8(kind);
                w.u8(screen);
            }
            ControlMessage::Log(text) => {
                w.u8(17);
                w.blob(text.as_bytes());
            }
            ControlMessage::Trouble(text) => {
                w.u8(18);
                w.blob(text.as_bytes());
            }
        }
        w.into_inner()
    }

    pub fn decode(data: &[u8]) -> Result<ControlMessage, WireError> {
        let mut r = ByteReader::new(data);
        Ok(match r.u8()? {
            1 => ControlMessage::Hello(Hello {
                client_name: r.string()?,
                app_version: r.string()?,
                video: VideoRequest::decode(&mut r)?,
            }),
            2 => ControlMessage::Welcome(Welcome {
                host_name: r.string()?,
                app_version: r.string()?,
                udp_port: r.u16()?,
                session_token: r.blob()?.to_vec(),
                has_virtual_camera: r.bool()?,
                has_virtual_mic: r.bool()?,
                extra_screens: if r.remaining() >= 1 { r.u8()? } else { 0 },
                takes_asks: r.remaining() >= 1 && r.bool()?,
            }),
            3 => ControlMessage::Reject { reason: r.string()? },
            4 => ControlMessage::Input(InputEvent::decode(&mut r)?),
            5 => ControlMessage::VideoRequest(VideoRequest::decode(&mut r)?),
            6 => {
                let (width, height, pw, ph, fps) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?, r.u8()?);
                let codec = VideoCodec::from_raw(r.u8()?).ok_or(WireError::Malformed)?;
                let mut info = StreamInfo {
                    width,
                    height,
                    display_points_width: pw,
                    display_points_height: ph,
                    fps,
                    codec,
                    chroma_444: r.bool()?,
                    cursor_in_video: r.bool()?,
                    display_refresh: 0,
                    display_made_for_viewer: false,
                };
                if r.remaining() >= 2 {
                    info.display_refresh = r.u8()?;
                    info.display_made_for_viewer = r.bool()?;
                }
                ControlMessage::StreamInfo(info)
            }
            7 => ControlMessage::RequestKeyframe,
            8 => ControlMessage::CursorShape(CursorShape {
                id: r.u64()?,
                hot_x: r.f32()?,
                hot_y: r.f32()?,
                width: r.f32()?,
                height: r.f32()?,
                png: r.blob()?.to_vec(),
            }),
            9 => ControlMessage::CursorVisible(r.bool()?),
            10 => ControlMessage::DeviceDemand { camera: r.bool()?, microphone: r.bool()? },
            11 => ControlMessage::UplinkState { camera: r.bool()?, microphone: r.bool()? },
            12 => ControlMessage::ReceiverReport(ReceiverReport {
                frames_delivered: r.u32()?,
                packets_received: r.u32()?,
                packets_lost: r.u32()?,
                keyframe_requests: r.u32()?,
                excess_delay_ms: r.f32()?,
                rtt_ms: r.f32()?,
            }),
            13 => ControlMessage::Clipboard(String::from_utf8_lossy(r.blob()?).into_owned()),
            14 => ControlMessage::Bye { reason: r.string()? },
            15 => ControlMessage::HostReport(HostReport {
                captured_fps: r.f32()?,
                sent_fps: r.f32()?,
                lost_fps: r.f32()?,
                encode_ms: r.f32()?,
                capture_gaps: r.f32()?,
            }),
            16 => ControlMessage::Ask(match (r.u8()?, r.u8()?) {
                (0, _) => ScreensAsk::Trouble,
                (1, screen) => ScreensAsk::Remove(screen),
                (2, _) => ScreensAsk::Reset,
                (3, _) => ScreensAsk::Log,
                _ => return Err(WireError::UnknownType),
            }),
            17 => ControlMessage::Log(String::from_utf8_lossy(r.blob()?).into_owned()),
            18 => ControlMessage::Trouble(String::from_utf8_lossy(r.blob()?).into_owned()),
            _ => return Err(WireError::UnknownType),
        })
    }
}
