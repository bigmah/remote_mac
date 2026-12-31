//! Getting through to a Mac that may be in one of two places: where it was found, and where
//! else it is known to be (see [`Viewer::set_elsewhere`](super::Viewer::set_elsewhere)).

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use remotemac_net::{ControlChannel, discovery};

use super::Target;

/// How long the first place has to itself. A Mac on this network answers well within it, and is
/// then reached directly; one that isn't there takes seconds to be given up on.
const HEAD_START: Duration = Duration::from_millis(1500);

/// Where a target is, as addresses to connect to.
async fn resolve(target: &Target) -> Result<Vec<SocketAddr>, String> {
    match target {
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

async fn connect(target: &Target) -> Result<ControlChannel, String> {
    let addresses = resolve(target).await.map_err(|error| format!("Couldn't find the host: {error}"))?;
    ControlChannel::connect(&addresses[..]).await.map_err(|error| format!("Couldn't reach the host: {error}"))
}

/// A connection to the Mac at `target`, or `elsewhere` if that is where it answers.
pub(super) async fn reach(target: &Target, elsewhere: Option<&Target>) -> Result<ControlChannel, String> {
    match elsewhere {
        None => connect(target).await,
        Some(elsewhere) => either(connect(target), connect(elsewhere), HEAD_START)
            .await
            .map_err(|(first, second)| format!("{first}. At {}: {second}", elsewhere.name())),
    }
}

/// The first of the two to succeed. `second` is started once `first` has failed, or has taken
/// longer than `head_start`. Why each failed, if both do.
async fn either<T, E>(first: impl Future<Output = Result<T, E>>, second: impl Future<Output = Result<T, E>>, head_start: Duration) -> Result<T, (E, E)> {
    tokio::pin!(first, second);
    let (mut first_failed, mut second_failed) = (None, None);
    tokio::select! {
        result = &mut first => match result {
            Ok(reached) => return Ok(reached),
            Err(error) => first_failed = Some(error),
        },
        _ = tokio::time::sleep(head_start) => {}
    }
    loop {
        match (first_failed, second_failed) {
            (Some(first), Some(second)) => return Err((first, second)),
            failed => (first_failed, second_failed) = failed,
        }
        tokio::select! {
            result = &mut first, if first_failed.is_none() => match result {
                Ok(reached) => return Ok(reached),
                Err(error) => first_failed = Some(error),
            },
            result = &mut second, if second_failed.is_none() => match result {
                Ok(reached) => return Ok(reached),
                Err(error) => second_failed = Some(error),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    const HEAD: Duration = Duration::from_millis(60);

    fn run<T>(test: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(test)
    }

    async fn after(millis: u64, result: Result<u8, &'static str>) -> Result<u8, &'static str> {
        tokio::time::sleep(Duration::from_millis(millis)).await;
        result
    }

    #[test]
    fn the_first_place_is_used_alone_when_it_answers_in_time() {
        let tried = AtomicBool::new(false);
        let second = async {
            tried.store(true, Ordering::Relaxed);
            Ok(2)
        };
        assert_eq!(run(either(after(5, Ok(1)), second, HEAD)), Ok(1));
        assert!(!tried.load(Ordering::Relaxed));
    }

    #[test]
    fn the_second_is_tried_when_the_first_fails_or_is_slow() {
        // At once after a failure, without waiting the head start out.
        assert_eq!(run(either(after(1, Err("no")), after(1, Ok(2)), Duration::from_secs(3600))), Ok(2));
        assert_eq!(run(either(after(60_000, Ok(1)), after(1, Ok(2)), HEAD)), Ok(2));
        // Slow, but there, where the second isn't.
        assert_eq!(run(either(after(150, Ok(1)), after(1, Err("no")), HEAD)), Ok(1));
    }

    #[test]
    fn both_say_why_when_neither_answers() {
        assert_eq!(run(either(after(1, Err("a")), after(1, Err("b")), HEAD)), Err(("a", "b")));
        assert_eq!(run(either(after(150, Err("a")), after(1, Err("b")), HEAD)), Err(("a", "b")));
    }

    /// Over real sockets: nothing listens at the first place, and the second is connected to.
    #[test]
    fn a_mac_that_is_elsewhere_is_connected_to_there() {
        run(async {
            let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let nowhere = gone.local_addr().unwrap().port();
            drop(gone);
            let there = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = there.local_addr().unwrap();
            let target = |port: u16| Target::Address { host: "127.0.0.1".into(), port };
            let channel = reach(&target(nowhere), Some(&target(at.port()))).await.unwrap();
            assert_eq!(channel.peer_addr(), Some(at));
            assert!(reach(&target(nowhere), None).await.is_err());
        });
    }
}
