//! [`DatagramLink`] over a UDP socket.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::BytesMut;
use remotemac_core::link::{Datagram, DatagramLink, Receiver};
use tokio::net::UdpSocket;
use tokio::sync::Notify;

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
    /// Which of this machine's addresses to send from. `None`: the system's choice.
    from: Option<SocketAddr>,
    receiver: Mutex<Option<Receiver>>,
    closed: AtomicBool,
    /// Told when the link is closed or dropped: whoever reads its socket lets go of it.
    done: Arc<Notify>,
    /// Datagrams the system would not take (its buffer was full): lost, as on any network.
    unsent: AtomicU64,
}

impl UdpLink {
    /// Connect `socket` to `peer` and read what comes from it.
    pub async fn connected(socket: UdpSocket, peer: SocketAddr) -> io::Result<Arc<Self>> {
        socket.connect(peer).await?;
        let link = Arc::new(Self { socket: Arc::new(socket), peer: None, from: None, receiver: Mutex::new(None), closed: AtomicBool::new(false), done: Arc::default(), unsent: AtomicU64::new(0) });
        let reading = Arc::downgrade(&link);
        let (socket, done) = (link.socket.clone(), link.done.clone());
        crate::runtime().spawn(async move {
            let mut buffer = BytesMut::with_capacity(64 * 1024);
            loop {
                buffer.reserve(LARGEST_DATAGRAM);
                // (The end is waited for as well: from a host that never answers nothing comes
                // to wake this, and the socket would be kept for good.)
                let received = tokio::select! {
                    _ = done.notified() => return,
                    received = socket.recv_buf(&mut buffer) => received,
                };
                match received {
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
    ///
    /// `from` is the address of this machine that the peer reached it at, which is where what's
    /// sent then comes from, by the interface that has it. Left to itself the system sends by
    /// its default route, and with two VPNs up that can be the other one: the peer hears nothing.
    pub fn to_peer(socket: Arc<UdpSocket>, peer: SocketAddr, from: Option<SocketAddr>) -> Arc<Self> {
        Arc::new(Self { socket, peer: Some(peer), from, receiver: Mutex::new(None), closed: AtomicBool::new(false), done: Arc::default(), unsent: AtomicU64::new(0) })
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
            let sent = match (&peer, self.from) {
                (Some(peer), Some(from)) => match send_from(&self.socket, datagram, peer, from) {
                    // Not an address the system will send from: by its own choice, then.
                    Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EADDRNOTAVAIL | libc::ENXIO)) => socket.send_to(datagram, peer),
                    sent => sent,
                },
                (Some(peer), None) => socket.send_to(datagram, peer),
                (None, _) => socket.send(datagram),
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
        self.done.notify_one();
    }
}

impl Drop for UdpLink {
    fn drop(&mut self) {
        self.done.notify_one();
    }
}

/// Send one datagram from the address `from` of this machine (its port is the socket's own).
fn send_from(socket: &UdpSocket, datagram: &[u8], peer: &socket2::SockAddr, from: SocketAddr) -> io::Result<usize> {
    // Aligned for a header, and room for one with either family's address in it.
    let mut control = [0u64; 8];
    let mut data = libc::iovec { iov_base: datagram.as_ptr().cast_mut().cast(), iov_len: datagram.len() };
    // SAFETY: all zeroes is a valid `msghdr`: no name, no data, no control.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_name = peer.as_ptr().cast_mut().cast();
    message.msg_namelen = peer.len();
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();

    /// Makes `info` the message's one piece of control data.
    ///
    /// # Safety
    /// `message.msg_control` is aligned for a `cmsghdr`, with room for one that holds a `T`.
    unsafe fn put<T>(message: &mut libc::msghdr, level: libc::c_int, kind: libc::c_int, info: T) {
        let size = size_of::<T>() as u32;
        unsafe {
            message.msg_controllen = libc::CMSG_SPACE(size) as _;
            let header = libc::CMSG_FIRSTHDR(message);
            (*header).cmsg_level = level;
            (*header).cmsg_type = kind;
            (*header).cmsg_len = libc::CMSG_LEN(size) as _;
            libc::CMSG_DATA(header).cast::<T>().write_unaligned(info);
        }
    }
    // An IPv4 address on a socket for both families is still IPv4's to be told of.
    match (from.ip().to_canonical(), from) {
        (IpAddr::V4(address), _) => {
            let address = libc::in_addr { s_addr: u32::from(address).to_be() };
            let info = libc::in_pktinfo { ipi_ifindex: 0, ipi_spec_dst: address, ipi_addr: libc::in_addr { s_addr: 0 } };
            // SAFETY: `control` is 64 bytes, aligned to 8: more than a header and either `info`.
            unsafe { put(&mut message, libc::IPPROTO_IP, libc::IP_PKTINFO, info) };
        }
        (IpAddr::V6(address), from) => {
            // A link-local address is one interface's: which one is part of it.
            let interface = if let SocketAddr::V6(from) = from { from.scope_id() } else { 0 };
            let info = libc::in6_pktinfo { ipi6_addr: libc::in6_addr { s6_addr: address.octets() }, ipi6_ifindex: interface };
            // SAFETY: as above.
            unsafe { put(&mut message, libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, info) };
        }
    }
    // SAFETY: everything `message` points to outlives the call, which only reads it.
    let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &message, 0) };
    if sent < 0 { Err(io::Error::last_os_error()) } else { Ok(sent as usize) }
}
