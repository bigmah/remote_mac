//! Which frame goes up at which refresh (RemoteMacKit's `PacerTests`).

use std::collections::{HashMap, HashSet};

use remotemac_core::*;

/// Deterministic random numbers, so a simulated network behaves the same on every run.
struct SeededRandom(u64);

impl SeededRandom {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A host streaming to a display through a network, in simulated time: frames are captured on
/// the host's clock, take a while to arrive, and a display asks the pacer for a frame at every
/// refresh.
#[derive(Clone)]
struct Simulation {
    display_hz: f64,
    stream_hz: f64,
    seconds: f64,
    /// The host's clock runs this much fast (parts per million) and started this far ahead.
    host_clock_ppm: f64,
    host_clock_ahead: f64,
    /// Quickest transit, and how much longer a frame may take (uniform), in seconds.
    transit: f64,
    jitter: f64,
    /// Every so often the network holds everything for a while (seconds between, seconds held).
    stall_every: f64,
    stall_length: f64,
    /// Where the first refresh falls relative to the first frame's arrival: the phase to be unlucky with.
    phase: f64,
    /// How unevenly the refresh callback itself runs.
    callback_noise: f64,
    /// A constant shift applied to every transit from this time on (the path got slower).
    shift_at: f64,
    shift: f64,
    smooth: bool,
    seed: u64,
}

impl Default for Simulation {
    fn default() -> Self {
        Self {
            display_hz: 120.0,
            stream_hz: 120.0,
            seconds: 30.0,
            host_clock_ppm: 0.0,
            host_clock_ahead: 1234.5,
            transit: 0.006,
            jitter: 0.0,
            stall_every: 0.0,
            stall_length: 0.0,
            phase: 0.0,
            callback_noise: 0.0003,
            shift_at: f64::INFINITY,
            shift: 0.0,
            smooth: true,
            seed: 1,
        }
    }
}

#[derive(Default)]
struct Outcome {
    /// For every frame shown: its number, the refresh it went up at, and how long capture → glass took.
    shown: Vec<(usize, usize, f64)>,
    stats: PacerStats,
    final_wait: f64,
    frames_sent: usize,
}

impl Outcome {
    /// Frames whose spacing on screen differs from their spacing at capture by a refresh or more,
    /// counted from `after` seconds in: what the eye sees as a hitch.
    fn hitches(&self, after: f64, display_hz: f64, stream_hz: f64) -> usize {
        let per_frame = display_hz / stream_hz;
        self.shown
            .windows(2)
            .filter(|w| w[0].1 as f64 / display_hz >= after)
            .filter(|w| {
                let expected = (w[1].0 - w[0].0) as f64 * per_frame;
                ((w[1].1 - w[0].1) as f64 - expected).abs() > 0.5
            })
            .count()
    }

    fn never_shown(&self, after: f64, stream_hz: f64) -> usize {
        let first = (after * stream_hz) as usize;
        let seen: HashSet<usize> = self.shown.iter().map(|s| s.0).collect();
        (first..first.max(self.frames_sent.saturating_sub(20))).filter(|f| !seen.contains(f)).count()
    }

    fn median_latency(&self, after: f64, display_hz: f64) -> f64 {
        let mut values: Vec<f64> = self.shown.iter().filter(|s| s.1 as f64 / display_hz >= after).map(|s| s.2).collect();
        values.sort_by(f64::total_cmp);
        if values.is_empty() { 0.0 } else { values[values.len() / 2] }
    }
}

impl Simulation {
    fn run(&self) -> Outcome {
        let mut rng = SeededRandom::new(self.seed);
        let mut pacer = FramePacer::<usize>::new(PacerSettings { smooth: self.smooth, ..PacerSettings::default() });
        let mut result = Outcome::default();

        // Every frame's arrival, in order (a network never reorders whole frames here).
        let frame_period = 1.0 / self.stream_hz;
        let count = (self.seconds * self.stream_hz) as usize;
        let mut arrivals: Vec<(f64, f64, f64)> = Vec::with_capacity(count); // (capture, true capture, ready)
        let mut last_ready = f64::NEG_INFINITY;
        for i in 0..count {
            let true_capture = i as f64 * frame_period;
            let host_time = self.host_clock_ahead + true_capture * (1.0 + self.host_clock_ppm / 1e6);
            let mut ready = true_capture + self.transit + rng.unit() * self.jitter;
            if true_capture >= self.shift_at {
                ready += self.shift;
            }
            if self.stall_every > 0.0 {
                let since_stall = true_capture % self.stall_every;
                if true_capture > self.stall_every && since_stall < self.stall_length {
                    ready = true_capture - since_stall + self.stall_length + self.transit;
                }
            }
            ready = ready.max(last_ready + 0.00002);
            last_ready = ready;
            arrivals.push((host_time, true_capture, ready));
        }
        result.frames_sent = count;

        let period = 1.0 / self.display_hz;
        let to_glass = 1.5 * period;
        let mut next = 0;
        let mut refresh = 0usize;
        let mut true_capture_of: HashMap<usize, f64> = HashMap::new();
        loop {
            let run = self.transit + self.phase + refresh as f64 * period + rng.unit() * self.callback_noise;
            if run > self.seconds + 0.5 {
                break;
            }
            while next < arrivals.len() && arrivals[next].2 <= run {
                pacer.push(next, arrivals[next].0, arrivals[next].2, false);
                true_capture_of.insert(next, arrivals[next].1);
                next += 1;
            }
            let grid = self.transit + self.phase + refresh as f64 * period + to_glass;
            if let Some(shown) = pacer.take(grid, run, period) {
                result.shown.push((shown.payload, refresh, grid - true_capture_of[&shown.payload]));
            }
            refresh += 1;
        }
        result.stats = pacer.stats();
        result.final_wait = pacer.current_wait();
        result
    }
}

/// A perfect network, whatever the phase between frames and refreshes — including the unlucky
/// ones where a frame lands right on a refresh: every frame on its own refresh, nothing repeated
/// or lost.
#[test]
fn every_frame_gets_its_own_refresh_at_any_phase() {
    for step in 0..24u64 {
        let sim = Simulation { seconds: 12.0, phase: step as f64 / 24.0 / 120.0, jitter: 0.0004, seed: step, ..Simulation::default() };
        let r = sim.run();
        assert_eq!(r.hitches(1.0, 120.0, 120.0), 0, "phase step {step}");
        assert_eq!(r.never_shown(1.0, 120.0), 0, "phase step {step}");
        // Half a refresh waiting to fall due, a refresh and a half to the glass, and a little.
        assert!(r.median_latency(2.0, 120.0) < sim.transit + 0.0245, "phase step {step}");
    }
}

/// Wi-Fi: every frame up to 5 ms late, independently. Shown as they arrive that is judder on
/// most frames; paced, it is an even cadence a few milliseconds behind.
#[test]
fn wifi_jitter_is_absorbed() {
    for seed in 1..=6u64 {
        let sim = Simulation { jitter: 0.005, seed, phase: seed as f64 * 0.0013, ..Simulation::default() };
        let r = sim.run();
        let hitches = r.hitches(2.0, 120.0, 120.0);
        assert!(hitches <= 6, "seed {seed}: {hitches} hitches, {:?}", r.stats); // of 3360 frames
        assert!(r.median_latency(3.0, 120.0) < sim.transit + 0.005 + 0.027, "seed {seed}");
    }
    // The same network without pacing, for contrast.
    let raw = Simulation { jitter: 0.005, phase: 0.0025, smooth: false, ..Simulation::default() };
    assert!(raw.run().hitches(2.0, 120.0, 120.0) > 400);
}

/// Heavier jitter needs a longer wait; it is found, and given back when the network calms down.
#[test]
fn wait_grows_with_jitter_and_shrinks_again() {
    let rough = Simulation { jitter: 0.016, seconds: 20.0, ..Simulation::default() };
    let r = rough.run();
    assert!(r.final_wait > 0.010);
    assert!(r.hitches(6.0, 120.0, 120.0) <= 12, "{:?}", r.stats);

    // Rough for a while, then calm: simulated as a stream whose first part is jittery.
    let mut pacer = FramePacer::<usize>::default();
    let mut rng = SeededRandom::new(9);
    let period = 1.0 / 120.0;
    let mut pushed = 0usize;
    let mut refresh = 0usize;
    let mut waits = Vec::new();
    while refresh as f64 * period < 24.0 {
        let run = 0.006 + refresh as f64 * period;
        while pushed as f64 * period + 0.004 + (if (pushed as f64 * period) < 8.0 { 0.016 } else { 0.001 }) <= run + 0.02 {
            let capture = pushed as f64 * period;
            let ready = capture + 0.004 + rng.unit() * if capture < 8.0 { 0.016 } else { 0.001 };
            if ready > run {
                break;
            }
            pacer.push(pushed, capture + 99.0, ready, false);
            pushed += 1;
        }
        pacer.take(run + 0.012, run, period);
        if refresh.is_multiple_of(120) {
            waits.push(pacer.current_wait());
        }
        refresh += 1;
    }
    assert!(waits[7] > 0.010, "{waits:?}");
    assert!(*waits.last().unwrap() < 0.0075, "{waits:?}");
}

/// Two Macs' clocks never agree exactly. A host running a little fast produces a frame too many
/// every so often: exactly that many are dropped, one at a time, and nothing else is disturbed.
#[test]
fn clock_drift_costs_one_frame_at_a_time() {
    for ppm in [-400.0, 400.0] {
        // Frames really come this much faster or slower.
        let sim = Simulation { stream_hz: 120.0 * (1.0 + ppm / 1e6), seconds: 60.0, jitter: 0.001, ..Simulation::default() };
        let r = sim.run();
        // 400 ppm over 60 s is 2.9 frames more or fewer than refreshes.
        let hitches = r.hitches(2.0, 120.0, sim.stream_hz);
        assert!((2..=5).contains(&hitches), "ppm {ppm}: {hitches} hitches, {:?}", r.stats);
        assert!(r.median_latency(40.0, 120.0) < sim.transit + 0.030, "ppm {ppm}");
    }
    // A clock that merely reads differently (and drifts) changes nothing that is shown.
    let skewed = Simulation { host_clock_ppm: 80.0, host_clock_ahead: -5000.0, seconds: 40.0, ..Simulation::default() };
    assert_eq!(skewed.run().hitches(2.0, 120.0, 120.0), 0);
}

/// 60 fps on a 120 Hz display: every frame up for exactly two refreshes, never one and three.
#[test]
fn half_rate_stream_is_shown_evenly() {
    for seed in 1..=4u64 {
        let sim = Simulation { stream_hz: 60.0, jitter: 0.005, seed, phase: seed as f64 * 0.0021, ..Simulation::default() };
        let r = sim.run();
        assert!(r.hitches(2.0, 120.0, 60.0) <= 3, "seed {seed}: {:?}", r.stats);
        assert_eq!(r.never_shown(2.0, 60.0), 0, "seed {seed}");
    }
    // And 30 fps video in a window, on a 60 Hz display.
    let video = Simulation { display_hz: 60.0, stream_hz: 30.0, jitter: 0.006, ..Simulation::default() };
    assert!(video.run().hitches(2.0, 60.0, 30.0) <= 3);
}

/// A network that stalls for 60 ms every few seconds: the picture jumps to the present each time
/// (those frames are gone either way), but the stalls do not make everything else wait longer.
#[test]
fn stalls_are_skipped_over_not_waited_for() {
    let sim = Simulation { jitter: 0.003, stall_every: 2.5, stall_length: 0.060, seconds: 40.0, ..Simulation::default() };
    let r = sim.run();
    assert!(r.final_wait < 0.012, "{:?}", r.stats);
    assert!(r.median_latency(5.0, 120.0) < sim.transit + 0.003 + 0.027);
    // 15 stalls of about 7 frames each; everything between them is even.
    let stalls = 15;
    assert!(r.hitches(2.0, 120.0, 120.0) <= stalls * 3, "{:?}", r.stats);
    assert!(r.never_shown(2.0, 120.0) <= stalls * 9, "{:?}", r.stats);
}

/// The path becomes 25 ms slower for good: a moment of disorder, then even again at the new delay.
#[test]
fn follows_a_lasting_change_in_transit() {
    let sim = Simulation { jitter: 0.002, shift_at: 10.0, shift: 0.025, seconds: 30.0, ..Simulation::default() };
    let r = sim.run();
    assert_eq!(r.hitches(13.0, 120.0, 120.0), 0, "{:?}", r.stats);
    assert!(r.median_latency(20.0, 120.0) < sim.transit + 0.025 + 0.002 + 0.027);
}

/// Smooth motion off: the newest frame at every refresh, nothing held.
#[test]
fn unpaced_shows_newest_frame_at_each_refresh() {
    let mut pacer = FramePacer::<usize>::new(PacerSettings { smooth: false, ..PacerSettings::default() });
    pacer.push(1, 10.000, 0.001, false);
    pacer.push(2, 10.008, 0.002, false);
    let shown = pacer.take(0.010, 0.003, 1.0 / 120.0).unwrap();
    assert_eq!(shown.payload, 2);
    assert!(!shown.paced);
    assert!(pacer.take(0.018, 0.011, 1.0 / 120.0).is_none());
    assert_eq!(pacer.stats().skipped, 1);
}

/// The echo of a keystroke, and the passes that sharpen a still picture, go up at the next
/// refresh however long motion is being held for.
#[test]
fn isolated_updates_and_stills_are_not_held() {
    let mut pacer = FramePacer::<usize>::default();
    let period = 1.0 / 120.0;
    let mut rng = SeededRandom::new(3);
    // A jittery motion first, so that there is a wait to be held for.
    let mut refresh = 0usize;
    let mut pushed = 0usize;
    while refresh < 600 {
        let run = 0.004 + refresh as f64 * period;
        loop {
            let capture = pushed as f64 * period;
            let ready = capture + 0.003 + rng.unit() * 0.012;
            if ready > run {
                break;
            }
            pacer.push(pushed, capture, ready, false);
            pushed += 1;
        }
        pacer.take(run + 0.012, run, period);
        refresh += 1;
    }
    assert!(pacer.current_wait() > 0.006);
    let mut t = 0.004 + refresh as f64 * period;
    while pacer.take(t + 0.012, t, period).is_some() {
        t += period;
    }

    // A key is pressed a second later.
    t += 1.0;
    let capture = pushed as f64 * period + 1.0;
    pacer.push(9001, capture, t + 0.0001, false);
    let echo = pacer.take(t + 0.001 + 0.012, t + 0.001, period).unwrap();
    assert_eq!(echo.payload, 9001);
    assert!(!echo.paced);

    // Then the picture is re-encoded to sharpen it.
    pacer.push(9002, capture + 0.2, t + 0.2, true);
    let still = pacer.take(t + 0.201 + 0.012, t + 0.201, period).unwrap();
    assert_eq!(still.payload, 9002);
    assert!(still.still);
}

/// Nobody asks for frames while the window is hidden: the newest is kept, the pile does not
/// grow, and the pause is not mistaken for a slow network.
#[test]
fn hidden_window_keeps_only_recent_frames() {
    let mut pacer = FramePacer::<usize>::default();
    let period = 1.0 / 120.0;
    for i in 0..240 {
        let t = i as f64 * period;
        pacer.push(i, t + 50.0, t + 0.004, false);
        pacer.take(t + 0.016, t + 0.0045, period);
    }
    let wait_before = pacer.current_wait();
    for i in 240..600 {
        pacer.push(i, i as f64 * period + 50.0, i as f64 * period + 0.004, false);
    }
    let t = 600.0 * period;
    let shown = pacer.take(t + 0.016, t + 0.0045, period).unwrap();
    assert_eq!(shown.payload, 599);
    assert!(pacer.take(t + period + 0.016, t + period + 0.0045, period).is_none());
    assert!((pacer.current_wait() - wait_before).abs() < 0.003);
}
