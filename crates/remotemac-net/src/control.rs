//! Length-framed, optionally encrypted message channel over one TCP connection.
//! Carries the handshake, input events, cursor shapes and stream negotiation.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::{Buf, BytesMut};
use remotemac_core::{ControlMessage, Handshake, Opener, PeerRole, Sealer, SessionKeys};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::sync::mpsc;

use crate::{ServiceType, set_service_type};

/// The largest frame either end accepts.
pub const MAX_FRAME_SIZE: usize = 8 * 1024 * 1024;
/// How long a connection may take to be made.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    RemoteClosed,
    AuthenticationFailed,
    ProtocolViolation,
    Network(String),
    Local,
}

impl std::fmt::Display for CloseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloseReason::RemoteClosed => f.write_str("the other end closed the connection"),
            CloseReason::AuthenticationFailed => f.write_str("wrong access key"),
            CloseReason::ProtocolViolation => f.write_str("the other end is not speaking RemoteMac"),
            CloseReason::Network(what) => f.write_str(what),
            CloseReason::Local => f.write_str("closed"),
        }
    }
}

impl std::error::Error for CloseReason {}

impl From<io::Error> for CloseReason {
    fn from(error: io::Error) -> Self {
        CloseReason::Network(error.to_string())
    }
}

/// The reading half: one frame at a time, opened if the keys are in.
pub struct ControlReader {
    half: OwnedReadHalf,
    buffer: BytesMut,
    opener: Option<Opener>,
}

impl ControlReader {
    pub fn install_key(&mut self, receive: &[u8; 32]) {
        self.opener = Some(Opener::new(receive, 0, true));
    }

    /// The next frame, decrypted. May be dropped part-way and called again: nothing is lost.
    pub async fn read_frame(&mut self) -> Result<Vec<u8>, CloseReason> {
        loop {
            if self.buffer.len() >= 4 {
                let length = u32::from_be_bytes(self.buffer[..4].try_into().unwrap()) as usize;
                if length > MAX_FRAME_SIZE {
                    return Err(CloseReason::ProtocolViolation);
                }
                if self.buffer.len() >= 4 + length {
                    self.buffer.advance(4);
                    let body = self.buffer.split_to(length);
                    return match &mut self.opener {
                        // The only way a frame fails to open on an intact TCP stream is a key mismatch.
                        Some(opener) => opener.open(&body).map_err(|_| CloseReason::AuthenticationFailed),
                        None => Ok(body.to_vec()),
                    };
                }
                self.buffer.reserve(4 + length - self.buffer.len());
            }
            if self.half.read_buf(&mut self.buffer).await? == 0 {
                return Err(CloseReason::RemoteClosed);
            }
        }
    }

    /// The next frame as a message. One this version doesn't know is passed over.
    pub async fn read_message(&mut self) -> Result<ControlMessage, CloseReason> {
        loop {
            match ControlMessage::decode(&self.read_frame().await?) {
                Ok(message) => return Ok(message),
                Err(remotemac_core::WireError::UnknownType) => continue,
                Err(_) => return Err(CloseReason::ProtocolViolation),
            }
        }
    }
}

/// The writing half.
pub struct ControlWriter {
    half: OwnedWriteHalf,
    sealer: Option<Sealer>,
}

impl ControlWriter {
    pub fn install_key(&mut self, send: &[u8; 32]) {
        self.sealer = Some(Sealer::new(send, 0));
    }

    fn framed(&mut self, payload: &[u8], into: &mut Vec<u8>) {
        match &mut self.sealer {
            Some(sealer) => {
                let sealed = sealer.seal(payload);
                into.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
                into.extend_from_slice(&sealed);
            }
            None => {
                into.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                into.extend_from_slice(payload);
            }
        }
    }

    pub async fn write_frame(&mut self, payload: &[u8]) -> Result<(), CloseReason> {
        let mut framed = Vec::with_capacity(payload.len() + 4 + Sealer::OVERHEAD);
        self.framed(payload, &mut framed);
        self.half.write_all(&framed).await?;
        Ok(())
    }

    pub async fn write_message(&mut self, message: &ControlMessage) -> Result<(), CloseReason> {
        self.write_frame(&message.encoded()).await
    }

    /// Hand the writing over to a task, so that messages can be sent from any thread without waiting.
    pub fn into_sender(mut self) -> ControlSender {
        let (tx, mut rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
        crate::runtime().spawn(async move {
            let mut framed = Vec::new();
            'writing: while let Some(first) = rx.recv().await {
                // Whatever else is waiting goes out in the same write.
                framed.clear();
                let mut next = Some(first);
                let mut closing = false;
                while let Some(item) = next {
                    match item {
                        Some(payload) => self.framed(&payload, &mut framed),
                        None => {
                            closing = true;
                            break;
                        }
                    }
                    next = rx.try_recv().ok();
                }
                if !framed.is_empty() && self.half.write_all(&framed).await.is_err() {
                    break 'writing;
                }
                if closing {
                    break;
                }
            }
            let _ = self.half.shutdown().await;
        });
        ControlSender { tx }
    }
}

/// Sends messages down a control channel from anywhere. They go out in the order they were sent.
#[derive(Clone)]
pub struct ControlSender {
    tx: mpsc::UnboundedSender<Option<Vec<u8>>>,
}

impl ControlSender {
    pub fn send(&self, message: &ControlMessage) {
        let _ = self.tx.send(Some(message.encoded()));
    }

    pub fn send_frame(&self, payload: Vec<u8>) {
        let _ = self.tx.send(Some(payload));
    }

    /// Send what has been queued, then close the connection.
    pub fn close(&self) {
        let _ = self.tx.send(None);
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// One TCP connection between a viewer and a host.
pub struct ControlChannel {
    pub reader: ControlReader,
    pub writer: ControlWriter,
    peer: Option<SocketAddr>,
}

impl ControlChannel {
    /// Take a connection that has been made (the host's side: one it has accepted).
    pub fn new(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let socket = socket2::SockRef::from(&stream);
        let keepalive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(5)).with_interval(Duration::from_secs(2));
        #[cfg(not(target_os = "windows"))]
        let keepalive = keepalive.with_retries(3);
        let _ = socket.set_tcp_keepalive(&keepalive);
        set_service_type(&stream, ServiceType::ResponsiveData);
        let peer = stream.peer_addr().ok();
        let (read, write) = stream.into_split();
        Self { reader: ControlReader { half: read, buffer: BytesMut::with_capacity(16 * 1024), opener: None }, writer: ControlWriter { half: write, sealer: None }, peer }
    }

    /// Connect to a host (the viewer's side). Every address the name stands for is tried.
    pub async fn connect(address: impl ToSocketAddrs) -> Result<Self, CloseReason> {
        let connecting = async {
            let mut last = io::Error::new(io::ErrorKind::NotFound, "no address for that name");
            for candidate in tokio::net::lookup_host(address).await? {
                match TcpStream::connect(candidate).await {
                    Ok(stream) => return Ok(stream),
                    Err(error) => last = error,
                }
            }
            Err(last)
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
            Ok(Ok(stream)) => Ok(Self::new(stream)),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err(CloseReason::Network("the connection timed out".into())),
        }
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    /// Switch to authenticated encryption for everything that follows, in both directions.
    pub fn install_keys(&mut self, keys: &SessionKeys) {
        self.reader.install_key(&keys.receive);
        self.writer.install_key(&keys.send);
    }

    /// The viewer's half of the greeting: send a nonce, take the host's, and from the two and
    /// the access key derive the session's keys. Everything after is sealed.
    pub async fn greet_as_client(&mut self, access_key: &str) -> Result<SessionKeys, CloseReason> {
        let ours = Handshake::random_nonce();
        self.writer.write_frame(&Handshake::greeting(&ours)).await?;
        let theirs = Handshake::parse_greeting(&self.reader.read_frame().await?).map_err(|_| CloseReason::ProtocolViolation)?;
        let keys = SessionKeys::derive(access_key, &ours, &theirs, PeerRole::Client);
        self.install_keys(&keys);
        Ok(keys)
    }

    /// The host's half: take the viewer's nonce, answer with one in the clear — the last thing
    /// sent that way — and switch to the session's keys.
    pub async fn greet_as_host(&mut self, access_key: &str) -> Result<SessionKeys, CloseReason> {
        let theirs = Handshake::parse_greeting(&self.reader.read_frame().await?).map_err(|_| CloseReason::ProtocolViolation)?;
        let ours = Handshake::random_nonce();
        self.writer.write_frame(&Handshake::greeting(&ours)).await?;
        let keys = SessionKeys::derive(access_key, &theirs, &ours, PeerRole::Host);
        self.install_keys(&keys);
        Ok(keys)
    }

    pub fn split(self) -> (ControlReader, ControlWriter) {
        (self.reader, self.writer)
    }
}
