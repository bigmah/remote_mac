//! Figures for the statistics overlay.

use std::collections::VecDeque;

/// The last so many samples of something, for a mean or a percentile.
#[derive(Debug, Clone)]
pub struct RollingStat {
    samples: VecDeque<f64>,
    capacity: usize,
}

impl Default for RollingStat {
    fn default() -> Self {
        Self::new(240)
    }
}

impl RollingStat {
    pub fn new(capacity: usize) -> Self {
        Self { samples: VecDeque::with_capacity(capacity + 1), capacity }
    }

    pub fn add(&mut self, v: f64) {
        self.samples.push_back(v);
        while self.samples.len() > self.capacity {
            self.samples.pop_front();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn mean(&self) -> f64 {
        if self.samples.is_empty() { 0.0 } else { self.samples.iter().sum::<f64>() / self.samples.len() as f64 }
    }

    pub fn percentile(&self, p: f64) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let mut s: Vec<f64> = self.samples.iter().copied().collect();
        s.sort_by(f64::total_cmp);
        s[(s.len() - 1).min((s.len() as f64 * p) as usize)]
    }

    pub fn max(&self) -> f64 {
        self.samples.iter().copied().fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v)))).unwrap_or(0.0)
    }

    pub fn min(&self) -> f64 {
        self.samples.iter().copied().fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.min(v)))).unwrap_or(0.0)
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }
}
