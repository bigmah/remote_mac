//! Things that carry datagrams: the trait the media transport sends through, and the in-process
//! links used to try it without a network — or against a worse one than there is.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use crate::clock::Clock;

/// One datagram. Cheap to clone: a retransmission sends the bytes that are already there.
pub type Datagram = bytes::Bytes;

/// What a link hands arriving datagrams to.
pub type Receiver = Arc<dyn Fn(Datagram) + Send + Sync>;

/// Something that can carry unreliable datagrams. Real sessions use a UDP socket; tests use an
/// in-memory lossy link.
pub trait DatagramLink: Send + Sync {
    fn send(&self, datagrams: &[Datagram]);
    /// Set once before traffic starts. Called on a thread of the link's own.
    fn set_receiver(&self, receiver: Option<Receiver>);
    fn close(&self);
}

// ---------------------------------------------------------------- a thread that delivers at a time

struct Item {
    at: u64,
    seq: u64,
    datagram: Datagram,
}

impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Item {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.at, self.seq).cmp(&(other.at, other.seq))
    }
}

#[derive(Default)]
struct TimedState {
    heap: BinaryHeap<Reverse<Item>>,
    seq: u64,
    closed: bool,
    /// Being handed over right now: not in the heap any more, not yet delivered.
    busy: bool,
}

struct TimedShared {
    state: Mutex<TimedState>,
    wake: Condvar,
    idle: Condvar,
}

/// Hands datagrams over on its own thread, each at its time, in the order of their times (and of
/// their arrival, for equal times).
struct TimedDelivery {
    shared: Arc<TimedShared>,
}

impl TimedDelivery {
    fn new(name: &str, deliver: impl Fn(Datagram) + Send + 'static) -> Self {
        let shared = Arc::new(TimedShared { state: Mutex::new(TimedState::default()), wake: Condvar::new(), idle: Condvar::new() });
        let theirs = shared.clone();
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let mut state = theirs.state.lock().unwrap();
                loop {
                    if state.closed {
                        return;
                    }
                    let now = Clock::now_nanos();
                    match state.heap.peek().map(|item| item.0.at) {
                        Some(at) if at <= now => {
                            let item = state.heap.pop().unwrap().0;
                            state.busy = true;
                            drop(state);
                            deliver(item.datagram);
                            state = theirs.state.lock().unwrap();
                            state.busy = false;
                            if state.heap.is_empty() {
                                theirs.idle.notify_all();
                            }
                        }
                        Some(at) => {
                            state = theirs.wake.wait_timeout(state, Duration::from_nanos(at - now)).unwrap().0;
                        }
                        None => {
                            theirs.idle.notify_all();
                            state = theirs.wake.wait(state).unwrap();
                        }
                    }
                }
            })
            .expect("a thread to deliver datagrams on");
        Self { shared }
    }

    /// `at`: nanoseconds on [`Clock`]. Zero, or any time that has passed: as soon as possible.
    fn push(&self, at: u64, datagram: Datagram) {
        let mut state = self.shared.state.lock().unwrap();
        if state.closed {
            return;
        }
        state.seq += 1;
        let seq = state.seq;
        state.heap.push(Reverse(Item { at, seq, datagram }));
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Wait until everything pushed so far has been handed over (or `timeout` has passed).
    fn flush(&self, timeout: Duration) {
        let state = self.shared.state.lock().unwrap();
        let _ = self.shared.idle.wait_timeout_while(state, timeout, |s| !s.closed && (s.busy || !s.heap.is_empty())).unwrap();
    }

    fn close(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.closed = true;
        state.heap.clear();
        drop(state);
        self.shared.wake.notify_all();
        self.shared.idle.notify_all();
    }
}

impl Drop for TimedDelivery {
    fn drop(&mut self) {
        self.close();
    }
}

/// xorshift64*: enough randomness to lose packets with.
struct Random(u64);

impl Random {
    fn new() -> Self {
        let mut seed = [0u8; 8];
        let _ = getrandom::fill(&mut seed);
        Self(u64::from_le_bytes(seed) | 1)
    }

    /// 0 ≤ x < 1
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

// ---------------------------------------------------------------- loopback

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LoopbackImpairment {
    pub loss_rate: f64,
    pub delay: f64,
    pub jitter: f64,
    /// Real links add jitter without shuffling packets; set this to let them overtake each other.
    pub allow_reordering: bool,
}

struct LoopbackState {
    impairment: LoopbackImpairment,
    random: Random,
    last_delivery: f64,
}

/// In-process [`DatagramLink`] pair with configurable loss, delay and jitter.
/// Used by the tests and `rmbench` to exercise the transport without a network.
pub struct LoopbackLink {
    receiver: Arc<Mutex<Option<Receiver>>>,
    closed: Arc<AtomicBool>,
    /// What the peer sends arrives here, on this link's own thread.
    arrivals: TimedDelivery,
    peer: Mutex<Weak<LoopbackLink>>,
    state: Mutex<LoopbackState>,
    sent: AtomicUsize,
    dropped: AtomicUsize,
}

impl LoopbackLink {
    fn new(impairment: LoopbackImpairment, name: &str) -> Arc<Self> {
        let receiver: Arc<Mutex<Option<Receiver>>> = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let (theirs, is_closed) = (receiver.clone(), closed.clone());
        let arrivals = TimedDelivery::new(name, move |datagram| {
            if is_closed.load(Ordering::Acquire) {
                return;
            }
            let receiver = theirs.lock().unwrap().clone();
            if let Some(receiver) = receiver {
                receiver(datagram);
            }
        });
        Arc::new(Self {
            receiver,
            closed,
            arrivals,
            peer: Mutex::new(Weak::new()),
            state: Mutex::new(LoopbackState { impairment, random: Random::new(), last_delivery: 0.0 }),
            sent: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        })
    }

    /// Two ends: what one sends, the other receives.
    pub fn pair(impairment: LoopbackImpairment) -> (Arc<LoopbackLink>, Arc<LoopbackLink>) {
        let a = Self::new(impairment, "remotemac.loopback.a");
        let b = Self::new(impairment, "remotemac.loopback.b");
        *a.peer.lock().unwrap() = Arc::downgrade(&b);
        *b.peer.lock().unwrap() = Arc::downgrade(&a);
        (a, b)
    }

    pub fn set_impairment(&self, impairment: LoopbackImpairment) {
        self.state.lock().unwrap().impairment = impairment;
    }

    /// Datagrams handed to `send`, and how many of them were lost on purpose.
    pub fn sent(&self) -> usize {
        self.sent.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Wait until everything sent *to* this end so far (and due by now) has been handed to its receiver.
    pub fn flush(&self, timeout: Duration) {
        self.arrivals.flush(timeout);
    }
}

impl DatagramLink for LoopbackLink {
    fn send(&self, datagrams: &[Datagram]) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let Some(peer) = self.peer.lock().unwrap().upgrade() else { return };
        let mut state = self.state.lock().unwrap();
        let impairment = state.impairment;
        for d in datagrams {
            self.sent.fetch_add(1, Ordering::Relaxed);
            if impairment.loss_rate > 0.0 && state.random.unit() < impairment.loss_rate {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let mut wait = impairment.delay + if impairment.jitter > 0.0 { state.random.unit() * impairment.jitter } else { 0.0 };
            let now = Clock::now();
            if wait > 0.0 && !impairment.allow_reordering {
                let at = (now + wait).max(state.last_delivery + 0.000_001);
                state.last_delivery = at;
                wait = at - now;
            }
            peer.arrivals.push(if wait > 0.0 { ((now + wait) * 1e9) as u64 } else { 0 }, d.clone());
        }
    }

    fn set_receiver(&self, receiver: Option<Receiver>) {
        *self.receiver.lock().unwrap() = receiver;
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.arrivals.close();
    }
}

// ---------------------------------------------------------------- impaired

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Impairment {
    /// The chance that an arriving datagram is lost (0…1).
    pub loss_rate: f64,
    /// Each arriving datagram is held up by a random time up to this (seconds), without overtaking
    /// the one before it — so a frame's packets bunch up and frames arrive unevenly, as over Wi-Fi.
    pub jitter: f64,
    /// Every `stall_every` seconds nothing arrives for `stall` seconds, then everything at once.
    pub stall: f64,
    pub stall_every: f64,
}

impl Default for Impairment {
    fn default() -> Self {
        Self { loss_rate: 0.0, jitter: 0.0, stall: 0.0, stall_every: 2.5 }
    }
}

struct ImpairedState {
    random: Random,
    last_delivery: f64,
    stalled_until: f64,
    next_stall: f64,
}

struct ImpairedShared {
    impairment: Impairment,
    state: Mutex<ImpairedState>,
    receiver: Mutex<Option<Receiver>>,
    closed: AtomicBool,
}

/// A real link made to behave like a worse one: what arrives over it is held back, dropped or
/// stalled first. Lets the whole app be tried against Wi-Fi-like conditions on one Mac, where the
/// network between host and viewer is otherwise perfect.
pub struct ImpairedLink {
    link: Arc<dyn DatagramLink>,
    shared: Arc<ImpairedShared>,
    /// What is held back goes out from here, in the order it came in.
    held: Arc<TimedDelivery>,
}

impl ImpairedLink {
    pub fn new(link: Arc<dyn DatagramLink>, impairment: Impairment) -> Arc<Self> {
        let shared = Arc::new(ImpairedShared {
            impairment,
            state: Mutex::new(ImpairedState { random: Random::new(), last_delivery: 0.0, stalled_until: 0.0, next_stall: 0.0 }),
            receiver: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        let theirs = shared.clone();
        let held = Arc::new(TimedDelivery::new("remotemac.impaired", move |datagram| {
            if theirs.closed.load(Ordering::Acquire) {
                return;
            }
            let receiver = theirs.receiver.lock().unwrap().clone();
            if let Some(receiver) = receiver {
                receiver(datagram);
            }
        }));
        let (theirs, queue) = (shared.clone(), Arc::downgrade(&held));
        link.set_receiver(Some(Arc::new(move |datagram| {
            if theirs.closed.load(Ordering::Acquire) {
                return;
            }
            let Some(queue) = queue.upgrade() else { return };
            let impairment = theirs.impairment;
            let mut state = theirs.state.lock().unwrap();
            if impairment.loss_rate > 0.0 && state.random.unit() < impairment.loss_rate {
                return;
            }
            let now = Clock::now();
            if impairment.stall > 0.0 && now >= state.next_stall {
                if state.next_stall > 0.0 {
                    state.stalled_until = now + impairment.stall;
                }
                state.next_stall = now + impairment.stall_every;
            }
            let at = now + if impairment.jitter > 0.0 { state.random.unit() * impairment.jitter } else { 0.0 };
            // Never before the one ahead of it: nothing overtakes.
            let at = at.max(state.stalled_until).max(state.last_delivery);
            state.last_delivery = at;
            // Under the lock, so that two arrivals are queued in the order their times were given.
            queue.push((at * 1e9) as u64, datagram);
        })));
        Arc::new(Self { link, shared, held })
    }

    /// Wait until everything that has arrived (and is due by now) has been handed on.
    pub fn flush(&self, timeout: Duration) {
        self.held.flush(timeout);
    }
}

impl DatagramLink for ImpairedLink {
    fn send(&self, datagrams: &[Datagram]) {
        self.link.send(datagrams);
    }

    fn set_receiver(&self, receiver: Option<Receiver>) {
        *self.shared.receiver.lock().unwrap() = receiver;
    }

    fn close(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.held.close();
        self.link.close();
    }
}
