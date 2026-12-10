//! Bonjour: a host that announces itself is found, and can be reached where it says.
#![cfg(target_vendor = "apple")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use remotemac_net::{Advertiser, Browser, DiscoveredHost};

#[test]
fn an_announced_host_is_found_and_resolved() {
    let name = format!("rm-test-{}", std::process::id());
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let advertiser = Advertiser::start(Some(&name), port).unwrap();
    let _hidden = Advertiser::start(Some(&format!("{name}-self")), port).unwrap();

    let found: Arc<Mutex<Vec<DiscoveredHost>>> = Arc::default();
    let theirs = found.clone();
    let browser = Browser::start(Some(format!("{name}-self")), move |hosts| *theirs.lock().unwrap() = hosts).unwrap();
    let sees = |found: &Arc<Mutex<Vec<DiscoveredHost>>>| found.lock().unwrap().iter().any(|h| h.name == name);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sees(&found) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sees(&found), "not found: {:?}", found.lock().unwrap());
    assert!(!found.lock().unwrap().iter().any(|h| h.name.ends_with("-self")), "the name to leave out was listed");

    let host = found.lock().unwrap().iter().find(|h| h.name == name).cloned().unwrap();
    let addresses = remotemac_net::runtime().block_on(remotemac_net::discovery::resolve(&host.name, &host.domain)).unwrap();
    assert!(!addresses.is_empty());
    assert!(addresses.iter().all(|a| a.port() == port), "{addresses:?}");

    // Once it stops announcing, it goes from the list.
    drop(advertiser);
    let deadline = Instant::now() + Duration::from_secs(10);
    while sees(&found) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!sees(&found), "still listed after it stopped announcing");
    drop(browser);

    let missing = remotemac_net::runtime().block_on(remotemac_net::discovery::resolve("rm-test-nobody-by-this-name", "local."));
    assert!(missing.is_err());
}
