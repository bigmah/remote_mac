//! How much sound the buffer between the network and the audio device holds over time: every
//! millisecond of it is a millisecond between somebody speaking and being heard.

use std::collections::VecDeque;

use remotemac_core::*;

/// A link like the one a laptop has. Sound leaves in 5 ms packets, two at a time (a
/// microphone hands it over 10 ms at a go).
#[derive(Default)]
struct Link {
    /// Every this many seconds...
    stall_every: f64,
    /// ...nothing gets through for this long, after which all of it arrives at once...
    stall_ms: f64,
    /// ...until this many seconds in (0: for as long as it runs).
    stalls_until: f64,
    /// Every packet is late by up to this much, differently each time.
    jitter_ms: f64,
    /// The sender says nothing from here to there (seconds): the microphone switched off.
    silent: Option<(f64, f64)>,
    /// A voice, with the pauses speech has, and not one long tone.
    speech: bool,
}

impl Link {
    fn stalls(stall_every: f64, stall_ms: f64) -> Self {
        Self { stall_every, stall_ms, speech: true, ..Self::default() }
    }

    fn stalled(&self, at: f64) -> Option<f64> {
        if self.stall_every <= 0.0 || at < self.stall_every || (self.stalls_until > 0.0 && at >= self.stalls_until) {
            return None;
        }
        let into = at % self.stall_every;
        (into < self.stall_ms / 1000.0).then(|| at - into + self.stall_ms / 1000.0)
    }
}

struct Outcome {
    /// Milliseconds of sound waiting, at each pull.
    buffered: Vec<f64>,
    /// The target at each pull.
    target: Vec<f64>,
    /// How many times it had run dry by each pull.
    underruns: Vec<usize>,
    stats: JitterStats,
    /// Seconds per pull.
    step: f64,
}

impl Outcome {
    fn at(&self, seconds: f64) -> usize {
        ((seconds / self.step) as usize).min(self.buffered.len() - 1)
    }

    fn mean(&self, from: f64, to: f64) -> f64 {
        let (a, b) = (self.at(from), self.at(to));
        self.buffered[a..b].iter().sum::<f64>() / (b - a).max(1) as f64
    }

    fn worst(&self, from: f64, to: f64) -> f64 {
        self.buffered[self.at(from)..self.at(to)].iter().cloned().fold(0.0, f64::max)
    }

    fn ran_dry(&self, from: f64, to: f64) -> usize {
        self.underruns[self.at(to)] - self.underruns[self.at(from)]
    }
}

/// `seconds` of sound through `link` into a buffer that starts out holding `target_ms` and
/// that a device empties 256 frames at a time.
fn run(seconds: f64, target_ms: f64, link: &Link) -> Outcome {
    const PULL: usize = 256;
    let jb = AudioJitterBuffer::new(1, target_ms);
    let step = PULL as f64 / 48_000.0;
    let (mut buffered, mut target, mut underruns) = (Vec::new(), Vec::new(), Vec::new());
    let mut packet = [0f32; 240];
    let mut block = [0f32; PULL];
    let (mut seq, mut made, mut phase) = (0u32, 0usize, 0.0f64);
    // Packets on their way: when each arrives.
    let mut in_flight: VecDeque<(f64, u32, [f32; 240])> = VecDeque::new();
    for p in 0..(seconds / step) as usize {
        let now = p as f64 * step;
        // The sender has 10 ms more every 10 ms: two packets.
        while (made as f64) * 0.010 <= now {
            let sent_at = made as f64 * 0.010;
            made += 1;
            if link.silent.is_some_and(|(from, to)| sent_at >= from && sent_at < to) {
                continue;
            }
            for _ in 0..2 {
                // Speech: 300 ms of sound, 200 ms of quiet.
                let speaking = !link.speech || (seq as f64 * 0.005) % 0.5 < 0.3;
                for sample in packet.iter_mut() {
                    *sample = if speaking { (phase.sin() * 0.3) as f32 } else { 0.0 };
                    phase += 2.0 * std::f64::consts::PI * 220.0 / 48_000.0;
                }
                // (The same "random" lateness every run: a hash of the pair's number.)
                let late = ((made as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as f64 / (1u64 << 24) as f64 * link.jitter_ms / 1000.0;
                let arrives = link.stalled(sent_at).unwrap_or(sent_at + late);
                // What is late holds up what follows it: packets arrive in the order sent.
                let arrives = in_flight.back().map_or(arrives, |(before, ..)| arrives.max(*before));
                in_flight.push_back((arrives, seq, packet));
                seq += 1;
            }
        }
        while in_flight.front().is_some_and(|(arrives, ..)| *arrives <= now) {
            let (_, seq, packet) = in_flight.pop_front().unwrap();
            jb.push_f32(seq, &packet);
        }
        jb.pull(&mut block);
        let stats = jb.stats();
        buffered.push(stats.buffered_ms);
        target.push(stats.target_ms);
        underruns.push(stats.underruns);
    }
    Outcome { buffered, target, underruns, stats: jb.stats(), step }
}

#[test]
fn a_quiet_link_is_held_at_what_was_asked_for() {
    let o = run(60.0, 25.0, &Link { speech: true, ..Link::default() });
    assert_eq!(o.stats.underruns, 0);
    assert_eq!(o.stats.target_ms, 25.0);
    assert!(o.worst(1.0, 60.0) < 30.0, "{:?}", o.stats);
}

#[test]
fn what_a_stall_leaves_behind_is_played_off_in_seconds() {
    // One stall of 100 ms, ten seconds in: 100 ms of sound arrives at once after it.
    for speech in [true, false] {
        let o = run(40.0, 25.0, &Link { stall_every: 10.0, stall_ms: 100.0, stalls_until: 11.0, speech, ..Link::default() });
        assert_eq!(o.stats.underruns, 1, "a stall longer than what is held is heard");
        assert_eq!(o.stats.overflows, 0, "and what arrives after it is played, not thrown away");
        assert!(o.worst(10.1, 10.3) > 70.0, "the sound that arrived at once is all there to begin with");
        // A voice has pauses to pass over; a tone is played 3% fast, which takes longer.
        let caught_up = if speech { 11.0 } else { 14.0 };
        assert!(o.mean(caught_up, caught_up + 1.0) < 40.0, "speech {speech}: {} ms held {caught_up} s in", o.mean(caught_up, caught_up + 1.0));
        // One stall is nothing to hold everything back for.
        assert_eq!(o.target[o.at(39.0)], 25.0);
        assert!(o.mean(30.0, 40.0) < 27.0);
    }
}

#[test]
fn stalls_that_keep_coming_are_held_for_and_no_longer_once_they_stop() {
    // 60 ms every 5 s for forty seconds, then a link as good as new.
    let o = run(90.0, 25.0, &Link { stall_every: 5.0, stall_ms: 60.0, stalls_until: 41.0, speech: true, ..Link::default() });
    assert_eq!(o.ran_dry(0.0, 12.0), 2, "the first is heard, and the second, which says they keep coming");
    assert_eq!(o.ran_dry(12.0, 90.0), 0, "after which enough is held to see each through");
    let held = o.target[o.at(39.0)];
    assert!((62.0..75.0).contains(&held), "held {held} ms for stalls of 60");
    // The last stall is 40 s in. Twelve seconds on it is out of mind, and what was held for
    // it is played off.
    assert_eq!(o.target[o.at(53.0)], 25.0);
    assert!(o.mean(56.0, 90.0) < 27.0, "{} ms", o.mean(56.0, 90.0));
}

#[test]
fn a_link_that_is_always_uneven_is_held_for_as_much_as_it_is_uneven() {
    let o = run(120.0, 25.0, &Link { jitter_ms: 60.0, speech: true, ..Link::default() });
    assert!(o.ran_dry(20.0, 120.0) <= 2, "ran dry {} times", o.ran_dry(20.0, 120.0));
    assert!(o.stats.target_ms < 60.0, "{:?}", o.stats);
}

#[test]
fn a_sender_that_stops_or_a_stall_too_long_to_hold_for_changes_nothing() {
    // The microphone is switched off for five seconds...
    let o = run(40.0, 25.0, &Link { silent: Some((10.0, 15.0)), speech: true, ..Link::default() });
    assert_eq!(o.stats.target_ms, 25.0);
    assert!(o.mean(16.0, 40.0) < 27.0);
    // ...and a link that drops out for a quarter of a second at a time is not made up for
    // by holding a quarter of a second of everything.
    let o = run(60.0, 25.0, &Link::stalls(4.0, 250.0));
    assert_eq!(o.stats.target_ms, 25.0);
    assert!(o.mean(41.0, 44.0) < 30.0, "{} ms", o.mean(41.0, 44.0));
}

#[test]
#[ignore = "prints numbers: cargo test -p remotemac-core --test latency -- --ignored --nocapture"]
fn how_much_is_held() {
    for (name, link) in [
        ("a quiet link", Link::stalls(0.0, 0.0)),
        ("60 ms stall every 5 s", Link::stalls(5.0, 60.0)),
        ("120 ms stall every 8 s", Link::stalls(8.0, 120.0)),
        ("80 ms stall every 15 s", Link::stalls(15.0, 80.0)),
        ("250 ms stall every 20 s", Link::stalls(20.0, 250.0)),
        ("80 ms stall every 1.5 s", Link::stalls(1.5, 80.0)),
        ("100 ms/3 s for 30 s, then quiet", Link { stalls_until: 31.0, ..Link::stalls(3.0, 100.0) }),
        ("up to 30 ms late, always", Link { jitter_ms: 30.0, speech: true, ..Link::default() }),
        ("up to 60 ms late, always", Link { jitter_ms: 60.0, speech: true, ..Link::default() }),
    ] {
        let o = run(120.0, 25.0, &link);
        println!(
            "{name:>32}: mean {:5.1} ms, last 60 s {:5.1} ms, worst {:5.1} ms, target {:5.1} ms, underruns {}, overflows {}",
            o.mean(2.0, 120.0),
            o.mean(60.0, 120.0),
            o.worst(0.0, 120.0),
            o.stats.target_ms,
            o.stats.underruns,
            o.stats.overflows
        );
    }
}
