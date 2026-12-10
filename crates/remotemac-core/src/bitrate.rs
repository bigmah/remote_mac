//! How many bits a second the encoder may use, from what the receiver reports.

use std::collections::VecDeque;

/// Turns receiver feedback into an encoder bitrate. Backs off quickly when the path shows loss
/// or queueing delay (latency is what the user feels).
///
/// Going back up, it climbs fast while it is well below any rate that has caused trouble — a
/// clean path reaches its ceiling within seconds — but once it nears the rate at which the path
/// last choked it waits and then creeps, because every probe past the limit is a visible hitch.
#[derive(Debug, Clone)]
pub struct BitrateController {
    current: i64,
    pub minimum: i64,
    pub maximum: i64,
    /// After congestion, how long to sit just below the rate that caused it before probing past it.
    pub hold_below_knee: f64,
    /// Trouble older than this says nothing about the path as it is now.
    pub knee_memory: f64,
    last_decrease: f64,
    last_increase: f64,
    /// The rate at which the path last showed congestion.
    knee: Option<i64>,
}

impl BitrateController {
    pub fn new(start: i64, minimum: i64, maximum: i64) -> Self {
        let maximum = minimum.max(maximum);
        Self {
            current: start.max(minimum).min(maximum),
            minimum,
            maximum,
            hold_below_knee: 10.0,
            knee_memory: 40.0,
            last_decrease: f64::NEG_INFINITY,
            last_increase: f64::NEG_INFINITY,
            knee: None,
        }
    }

    pub fn current(&self) -> i64 {
        self.current
    }

    pub fn set_maximum(&mut self, value: i64) {
        self.maximum = self.minimum.max(value);
        self.current = self.current.min(self.maximum);
    }

    /// Returns the new bitrate if it changed.
    pub fn update(&mut self, loss_fraction: f64, excess_delay_ms: f64, now: f64) -> Option<i64> {
        let before = self.current;
        let congested = loss_fraction > 0.03 || excess_delay_ms > 35.0;
        let clear = loss_fraction < 0.005 && excess_delay_ms < 12.0;
        if congested {
            if now - self.last_decrease > 0.6 {
                self.knee = Some(self.current);
                let factor = if loss_fraction > 0.10 || excess_delay_ms > 120.0 { 0.6 } else { 0.8 };
                self.current = self.minimum.max((self.current as f64 * factor) as i64);
                self.last_decrease = now;
            }
        } else if clear && now - self.last_decrease > 2.0 && now - self.last_increase > 0.5 {
            let since_trouble = now - self.last_decrease;
            let near_knee = since_trouble < self.knee_memory && self.knee.is_some_and(|k| self.current as f64 >= k as f64 * 0.85);
            if !near_knee {
                self.current = self.maximum.min((self.current as f64 * 1.15) as i64 + 250_000);
                self.last_increase = now;
            } else if since_trouble > self.hold_below_knee {
                self.current = self.maximum.min((self.current as f64 * 1.02) as i64 + 50_000);
                self.last_increase = now;
            }
        }
        (self.current != before).then_some(self.current)
    }
}

/// Tracks how much longer frames take to arrive than the best the path has shown, i.e. queueing
/// delay building up somewhere between capture and reassembly.
#[derive(Debug, Clone)]
pub struct DelayEstimator {
    window: VecDeque<(f64, f64)>,
    smoothed: f64,
    window_seconds: f64,
}

impl Default for DelayEstimator {
    fn default() -> Self {
        Self::new(10.0)
    }
}

impl DelayEstimator {
    pub fn new(window_seconds: f64) -> Self {
        Self { window: VecDeque::new(), smoothed: 0.0, window_seconds }
    }

    /// `transit_ms` = arrival time − capture time, with both on the same clock.
    pub fn add(&mut self, transit_ms: f64, now: f64) {
        self.window.push_back((now, transit_ms));
        while self.window.front().is_some_and(|f| now - f.0 > self.window_seconds) {
            self.window.pop_front();
        }
        let base = self.window.iter().map(|w| w.1).fold(f64::INFINITY, f64::min);
        let excess = (transit_ms - base).max(0.0);
        self.smoothed = self.smoothed * 0.9 + excess * 0.1;
    }

    pub fn excess_ms(&self) -> f64 {
        self.smoothed
    }

    pub fn baseline_ms(&self) -> f64 {
        if self.window.is_empty() { 0.0 } else { self.window.iter().map(|w| w.1).fold(f64::INFINITY, f64::min) }
    }
}
