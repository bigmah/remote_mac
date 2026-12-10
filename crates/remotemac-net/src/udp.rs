//! [`DatagramLink`] over a UDP socket.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::BytesMut;
use remotemac_core::link::{Datagram, DatagramLink, Receiver};
use tokio::net::UdpSocket;

use crate::{ServiceType, set_service_type};

/// Room for a keyframe's burst on the way out, and for one arriving while the reader is busy.
const SOCKET_BUFFER: usize = 4 * 1024 * 1024;
/// More than any datagram either end sends.
const LARGEST_DATAGRAM: usize = 2048;

/// A UDP socket for media: non-blocking, with buffers large enough for the stream, marked as
/// interactive video. `address` is what to bind to (port 0: any).
pub fn bind(address: SocketAddr) -> io::Result<UdpSocket> {
    let domain = if address.is_ipv4() { socket2::Domain::IPV4 } else { socket2::Domain::IPV6 };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    if address.is_ipv6() {
        // One socket for both families, where the system allows it.
        let _ = socket.set_only_v6(false);
    }
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    // As much as the system will give: it refuses sizes above its limit rather than clamping.
    for size in [SOCKET_BUFFER, SOCKET_BUFFER / 4, SOCKET_BUFFER / 16] {
        if socket.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in [SOCKET_BUFFER, SOCKET_BUFFER / 4, SOCKET_BUFFER / 16] {
        if socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    socket.bind(&address.into())?;
    set_service_type(&socket, ServiceType::InteractiveVideo);
    let _guard = crate::runtime().enter();
    UdpSocket::from_std(socket.into())
}

/// One peer's datagrams over a UDP socket.
///
/// A viewer's socket is its own, connected to the host ([`UdpLink::connected`]). A host has one
/// socket for every viewer that comes, and tells them apart by where their datagrams come from
/// ([`UdpLink::to_peer`], fed by whoever reads the socket).
pub struct UdpLink {
    socket: Arc<UdpSocket>,
    /// Where to send. `None`: the socket is connected.
    peer: Option<SocketAddr>,
    receiver: Mutex<Option<Receiver>>,
    closed: AtomicBool,
    /// Datagrams the system would not take (its buffer was full): lost, as on any network.
    unsent: AtomicU64,
}

impl UdpLink {
    /// Connect `socket` to `peer` and read what comes from it.
    pub async fn connected(socket: UdpSocket, peer: SocketAddr) -> io::Result<Arc<Self>> {
        socket.connect(peer).await?;
        let link = Arc::new(Self { socket: Arc::new(socket), peer: None, receiver: Mutex::new(None), closed: AtomicBool::new(false), unsent: AtomicU64::new(0) });
        let reading = Arc::downgrade(&link);
        let socket = link.socket.clone();
        crate::runtime().spawn(async move {
            let mut buffer = BytesMut::with_capacity(64 * 1024);
            loop {
                buffer.reserve(LARGEST_DATAGRAM);
                match socket.recv_buf(&mut buffer).await {
                    Ok(_) => {
                        let datagram = buffer.split().freeze();
                        let Some(link) = reading.upgrade() else { return };
                        if link.closed.load(Ordering::Acquire) {
                            return;
                        }
                        link.deliver(datagram);
                    }
                    // Nobody is listening there yet (ICMP port unreachable): the next one may get through.
                    Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    Err(_) => return,
                }
                if reading.strong_count() == 0 {
                    return;
                }
            }
        });
        Ok(link)
    }

    /// A link to one peer of a socket shared with others. What arrives from that peer is to be
    /// handed to [`deliver`](Self::deliver).
    pub fn to_peer(socket: Arc<UdpSocket>, peer: SocketAddr) -> Arc<Self> {
        Arc::new(Self { socket, peer: Some(peer), receiver: Mutex::new(None), closed: AtomicBool::new(false), unsent: AtomicU64::new(0) })
    }

    pub fn peer(&self) -> Option<SocketAddr> {
        self.peer
    }

    /// A datagram has arrived from this link's peer.
    pub fn deliver(&self, datagram: Datagram) {
        let receiver = self.receiver.lock().unwrap().clone();
        if let Some(receiver) = receiver {
            receiver(datagram);
        }
    }

    pub fn unsent(&self) -> u64 {
        self.unsent.load(Ordering::Relaxed)
    }
}

impl DatagramLink for UdpLink {
    fn send(&self, datagrams: &[Datagram]) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        // Straight to the socket, which never waits (it is the runtime's, so non-blocking).
        // The runtime's own `try_send` first asks whether it has seen the socket ready, and
        // says no for one it hasn't yet polled, or hasn't polled again since the buffer was
        // last full: a burst sent then would be thrown away without the system being asked.
        let socket = socket2::SockRef::from(&*self.socket);
        let peer = self.peer.map(socket2::SockAddr::from);
        for datagram in datagrams {
            let sent = match &peer {
                Some(peer) => socket.send_to(datagram, peer),
                None => socket.send(datagram),
            };
            if sent.is_err() {
                self.unsent.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn set_receiver(&self, receiver: Option<Receiver>) {
        *self.receiver.lock().unwrap() = receiver;
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        *self.receiver.lock().unwrap() = None;
    }
}
