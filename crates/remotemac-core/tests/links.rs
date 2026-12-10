//! The in-process links (RemoteMacKit's `ImpairedLinkTests`, and the loopback link itself).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotemac_core::*;

fn collect(link: &dyn DatagramLink) -> Arc<Mutex<Vec<(u8, f64)>>> {
    let received = Arc::new(Mutex::new(Vec::new()));
    let theirs = received.clone();
    link.set_receiver(Some(Arc::new(move |d: Datagram| theirs.lock().unwrap().push((d[0], Clock::now())))));
    received
}

fn wait_for(what: impl Fn() -> bool, seconds: f64) {
    let deadline = Clock::now() + seconds;
    while !what() && Clock::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn loopback_delivers_in_order_both_ways() {
    let (a, b) = LoopbackLink::pair(LoopbackImpairment::default());
    let (at_a, at_b) = (collect(&*a), collect(&*b));
    let batch: Vec<Datagram> = (0..100u8).map(|i| Datagram::from(vec![i])).collect();
    a.send(&batch);
    b.send(&batch[..10]);
    b.flush(Duration::from_secs(2));
    a.flush(Duration::from_secs(2));
    assert_eq!(at_b.lock().unwrap().iter().map(|r| r.0).collect::<Vec<_>>(), (0..100).collect::<Vec<u8>>());
    assert_eq!(at_a.lock().unwrap().len(), 10);
    assert_eq!((a.sent(), a.dropped()), (100, 0));
    // Nothing after it is closed.
    b.close();
    a.send(&batch);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(at_b.lock().unwrap().len(), 100);
}

#[test]
fn loopback_delay_holds_datagrams_back_without_reordering() {
    let (a, b) = LoopbackLink::pair(LoopbackImpairment { delay: 0.02, jitter: 0.01, ..Default::default() });
    let at_b = collect(&*b);
    let start = Clock::now();
    for i in 0..50u8 {
        a.send(&[Datagram::from(vec![i])]);
    }
    wait_for(|| at_b.lock().unwrap().len() == 50, 3.0);
    let received = at_b.lock().unwrap();
    assert_eq!(received.iter().map(|r| r.0).collect::<Vec<_>>(), (0..50).collect::<Vec<u8>>());
    assert!(received[0].1 - start >= 0.019, "arrived after {}", received[0].1 - start);
}

/// What it holds back still arrives, all of it and in the order it was sent — unevenly, as over Wi-Fi.
#[test]
fn impaired_link_delays_without_reordering_or_losing() {
    let (a, b) = LoopbackLink::pair(LoopbackImpairment::default());
    let impaired = ImpairedLink::new(b, Impairment { jitter: 0.004, stall: 0.03, stall_every: 0.1, ..Default::default() });
    let received = collect(&*impaired);
    let start = Clock::now();
    for i in 0..200u8 {
        a.send(&[Datagram::from(vec![i])]);
        std::thread::sleep(Duration::from_millis(1));
    }
    wait_for(|| received.lock().unwrap().len() == 200, 5.0);
    let received = received.lock().unwrap();
    assert_eq!(received.iter().map(|r| r.0).collect::<Vec<_>>(), (0..200).collect::<Vec<u8>>());
    // Sent a millisecond apart; a stall shows as a silence several times that, followed by a rush.
    let longest = received.windows(2).map(|w| w[1].1 - w[0].1).fold(0.0, f64::max);
    assert!(longest > 0.015, "longest gap {longest}");
    assert!(received.last().unwrap().1 - start < 1.5);
}

#[test]
fn impaired_link_drops_about_the_share_asked() {
    let (a, b) = LoopbackLink::pair(LoopbackImpairment::default());
    let incoming = b.clone();
    let impaired = ImpairedLink::new(b, Impairment { loss_rate: 0.2, ..Default::default() });
    let received = collect(&*impaired);
    a.send(&(0..2000).map(|i| Datagram::from(vec![i as u8])).collect::<Vec<_>>());
    incoming.flush(Duration::from_secs(5));
    impaired.flush(Duration::from_secs(5));
    let count = received.lock().unwrap().len();
    assert!((1450..1750).contains(&count), "{count} of 2000 arrived");
    // What it is asked to send goes out untouched.
    let at_a = collect(&*a);
    impaired.send(&[Datagram::from_static(b"x")]);
    a.flush(Duration::from_secs(2));
    assert_eq!(at_a.lock().unwrap().len(), 1);
}
