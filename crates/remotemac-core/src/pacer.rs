//! Which decoded frame goes up at each refresh of the viewer's display.

use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq)]
pub struct PacerSettings {
    /// Hold frames to an even schedule. Off: every refresh shows the newest frame that has arrived.
    pub smooth: bool,
    /// The most a frame is ever held beyond the quickest recent transit (seconds). Past this,
    /// smoothness gives way to responsiveness.
    pub max_wait: f64,
    /// A frame captured this long after the one before is an isolated update, not part of a
    /// motion: even spacing would buy nothing, so it is shown at once.
    pub burst_gap: f64,
    /// With no frames for this long, the schedule is found afresh (the clocks drift, paths change).
    /// Through shorter pauses it is kept, so that a motion resumes on exactly the beat it left off.
    pub stale_after: f64,
    /// Frames kept waiting at most. More means nobody is asking (the window is hidden): old ones go.
    pub queue_limit: usize,
}

impl Default for PacerSettings {
    fn default() -> Self {
        Self { smooth: true, max_wait: 0.050, burst_gap: 0.050, stale_after: 20.0, queue_limit: 16 }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PacerStats {
    /// Frames handed to the display.
    pub shown: usize,
    /// Frames that were never shown: a newer one was due by the time they could have been.
    pub skipped: usize,
    /// Frames of a motion that arrived after the refresh they were meant for.
    pub late: usize,
    /// Times the schedule moved a refresh later (frames kept arriving late) or earlier (all early).
    pub slips_later: usize,
    pub slips_earlier: usize,
}

/// What [`FramePacer::take`] hands back.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown<P> {
    pub payload: P,
    /// When it was captured, on the sender's clock (seconds).
    pub capture: f64,
    pub still: bool,
    /// Part of a motion, held to the schedule (as opposed to an isolated update or a still).
    pub paced: bool,
    /// How long it waited here between arriving and being handed over (seconds).
    pub waited: f64,
}

struct Entry<P> {
    payload: P,
    capture: f64,
    ready: f64,
    due: f64,
    still: bool,
    paced: bool,
    /// Arrived on the heels of the frame before it, far closer than they were captured: they
    /// were held up together somewhere (a stall), which says nothing about ordinary jitter.
    clumped: bool,
}

/// Decides which decoded frame goes up at each refresh of the viewer's display.
///
/// A screen shows a new picture only when it refreshes — every 8.3 ms at 120 Hz. Frames leave the
/// host at an even cadence but arrive with a few milliseconds of jitter each (encode time, Wi-Fi,
/// scheduling), and handed to the screen as they arrive they land on its refreshes unevenly: two
/// in one interval (one is never seen), none in the next (the old one stays up twice as long). At
/// 120 fps that is constant judder even though every frame "arrived".
///
/// Here the viewer asks, just before each refresh, for the frame to show. Each frame of a motion
/// is due at its capture time plus a constant, so the host's cadence is reproduced exactly on the
/// refresh grid. The constant is the smallest that lets frames arrive in time, found from how the
/// frames actually fare:
///
/// * It is kept half a refresh away from the refreshes themselves (a phase lock), so that timing
///   noise and the slow drift between two Macs' clocks never flip a frame from one refresh to the
///   next.
/// * It grows by a refresh when frames keep arriving just after theirs has passed, and shrinks by
///   one when nearly every frame has been arriving more than a refresh early. Each change costs
///   one repeated or skipped frame, instead of the flurry of them an unlocked schedule produces.
///
/// A frame that still arrives too late is passed over for a newer one: after a network stall the
/// picture jumps to the present instead of replaying the past, and a stall does not make
/// everything after it wait longer. Isolated updates — the echo of a keystroke — and re-encodes
/// of a still picture go up at the next refresh.
///
/// The two Macs' clocks need not be synchronised: only differences are used.
pub struct FramePacer<P> {
    pub settings: PacerSettings,
    stats: PacerStats,
    queue: VecDeque<Entry<P>>,
    /// due = capture + offset, for frames of a motion. `None` until there is something to base it on.
    offset: Option<f64>,
    /// The quickest recent transit (ready − capture): the floor under `offset`.
    base: Option<f64>,
    /// (ready, transit)
    transits: Vec<(f64, f64)>,
    /// What `offset − base` settled at, kept across pauses: the path's jitter outlasts them.
    remembered_wait: f64,
    settling_until: f64,
    last_capture: f64,
    last_ready: f64,
    // The refresh before this one: its place on the refresh grid, and when it was actually served.
    previous_decision: f64,
    previous_run: f64,
    /// Smoothed distance from "now" to the grid time handed to `take` (see there).
    lead: Option<f64>,
    lead_outliers: u32,
    last_period: f64,
    /// How frames of a motion have fared: (when, time to spare before their refresh — negative: late by that much).
    spares: VecDeque<(f64, f64)>,
    late_run: u32,
    checks: u32,
    /// When the schedule was last found afresh, and whether it has been corrected since.
    anchored: f64,
    adjusted: bool,
    last_slip: f64,
    last_slip_later: f64,
}

impl<P> Default for FramePacer<P> {
    fn default() -> Self {
        Self::new(PacerSettings::default())
    }
}

impl<P> FramePacer<P> {
    pub fn new(settings: PacerSettings) -> Self {
        let queue = VecDeque::with_capacity(settings.queue_limit + 1);
        Self {
            settings,
            stats: PacerStats::default(),
            queue,
            offset: None,
            base: None,
            transits: Vec::new(),
            remembered_wait: 0.004,
            settling_until: f64::NEG_INFINITY,
            last_capture: f64::NEG_INFINITY,
            last_ready: f64::NEG_INFINITY,
            previous_decision: f64::NEG_INFINITY,
            previous_run: f64::NEG_INFINITY,
            lead: None,
            lead_outliers: 0,
            last_period: 0.008,
            spares: VecDeque::new(),
            late_run: 0,
            checks: 0,
            anchored: f64::NEG_INFINITY,
            adjusted: false,
            last_slip: f64::NEG_INFINITY,
            last_slip_later: f64::NEG_INFINITY,
        }
    }

    pub fn stats(&self) -> PacerStats {
        self.stats
    }

    /// How long frames of a motion are currently held beyond the quickest recent transit (seconds).
    pub fn current_wait(&self) -> f64 {
        (self.offset.unwrap_or(0.0) - self.base.unwrap_or(0.0)).max(0.0)
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Forget everything learned and drop what is waiting (a new stream, or a setting changed).
    pub fn reset(&mut self) {
        self.queue.clear();
        self.forget_schedule();
        self.remembered_wait = 0.004;
        self.last_capture = f64::NEG_INFINITY;
        self.last_ready = f64::NEG_INFINITY;
        self.previous_decision = f64::NEG_INFINITY;
        self.previous_run = f64::NEG_INFINITY;
        self.lead = None;
        self.lead_outliers = 0;
        self.anchored = f64::NEG_INFINITY;
        self.adjusted = false;
        self.last_slip = f64::NEG_INFINITY;
        self.last_slip_later = f64::NEG_INFINITY;
    }

    fn forget_schedule(&mut self) {
        self.transits.clear();
        self.spares.clear();
        self.offset = None;
        self.base = None;
        self.late_run = 0;
    }

    // ------------------------------------------------------------ frames in

    /// A frame has been decoded.
    ///
    /// * `capture`: when it was captured, on the sender's clock (seconds).
    /// * `ready`: when it became ready to show, on the local clock (seconds).
    /// * `still`: the sender marked it as a re-encode of the picture already on screen.
    pub fn push(&mut self, payload: P, capture: f64, ready: f64, still: bool) {
        let mut entry = Entry { payload, capture, ready, due: ready, still, paced: false, clumped: false };
        if !still && self.settings.smooth {
            let gap = capture - self.last_capture;
            let isolated = gap > self.settings.burst_gap || gap <= 0.0;
            if ready - self.last_ready > self.settings.stale_after {
                self.forget_schedule();
            }
            entry.clumped = !isolated && ready - self.last_ready < gap * 0.3;
            self.observe(ready - capture, ready);
            if !isolated && let Some(offset) = self.offset {
                entry.paced = true;
                entry.due = capture + offset;
            }
        }
        if !still {
            self.last_capture = capture;
            self.last_ready = ready;
        }
        self.queue.push_back(entry);
        if self.queue.len() > self.settings.queue_limit {
            let dropped = self.queue.pop_front().unwrap();
            if !dropped.still {
                self.stats.skipped += 1;
            }
        }
    }

    /// Take one more transit (ready − capture) into account: it may be the quickest yet.
    fn observe(&mut self, transit: f64, ready: f64) {
        self.transits.push((ready, transit));
        // The last couple of seconds — but always the last few frames, so that the first one after
        // a pause (usually slow: everything along the way was idle) is not all there is to go on.
        let horizon = ready - 2.5;
        if self.transits.first().is_some_and(|f| f.0 < horizon) || self.transits.len() > 512 {
            let keep = self.transits.len() as isize - 16;
            let mut index = 0isize;
            self.transits.retain(|entry| {
                let remove = index < keep && entry.0 < horizon;
                index += 1;
                !remove
            });
            if self.transits.len() > 512 {
                let excess = self.transits.len() - 512;
                self.transits.drain(..excess);
            }
        }
        let quickest = self.transits.iter().map(|t| t.1).fold(transit, f64::min);
        self.base = Some(quickest);
        let Some(current) = self.offset else {
            // Nothing to go on but this: start from the quickest transit seen plus the wait that
            // suited this path before, and let the first frames of the motion pull it down to
            // where it belongs (the very first after a pause is usually slow: everything along
            // the way was idle).
            self.offset = Some(quickest + self.remembered_wait);
            self.settling_until = ready + 0.25;
            self.anchored = ready;
            self.adjusted = false;
            return;
        };
        if ready < self.settling_until {
            self.offset = Some(current.min(quickest + self.remembered_wait));
        }
        self.clamp_offset();
    }

    fn clamp_offset(&mut self) {
        let (Some(base), Some(current)) = (self.base, self.offset) else { return };
        // No later than the longest wait allowed. And not much earlier than frames can arrive at
        // all: half a refresh of room is left below for the phase lock to do its centring in.
        // (With only a frame or two to judge by, "can arrive" is not known well enough to push
        // the schedule about.)
        let floor = if self.transits.len() >= 8 { base - self.last_period / 2.0 } else { f64::NEG_INFINITY };
        self.offset = Some(current.max(floor).min(base + self.settings.max_wait));
    }

    // ------------------------------------------------------------ frames out

    /// The display is about to refresh: which frame should it show? `None` means "keep what is up".
    ///
    /// * `grid`: this refresh's place on the display's own perfectly even timeline — the time it
    ///   will reach the glass, say. Any fixed reference will do as long as it is the same one
    ///   every call. Being exact where `now` jitters with scheduling, it is what the schedule is
    ///   locked to.
    /// * `now`: the local time of this call: the latest a frame may have arrived to be chosen.
    /// * `period`: the time between refreshes.
    pub fn take(&mut self, grid: f64, now: f64, period: f64) -> Option<Shown<P>> {
        if period > 0.0 {
            self.last_period = period;
        }
        // "Now" on the even timeline: the grid time less its usual distance from the call. One
        // call that comes late does not move it; a distance that has really changed (another
        // display) does.
        let distance = grid - now;
        match self.lead {
            Some(l) if (distance - l).abs() < period.max(0.004) => {
                self.lead = Some(l + 0.02 * (distance - l));
                self.lead_outliers = 0;
            }
            _ => {
                self.lead_outliers += 1;
                if self.lead.is_none() || self.lead_outliers > 20 {
                    self.lead = Some(distance);
                    self.lead_outliers = 0;
                }
            }
        }
        let decision = grid - self.lead.unwrap_or(distance);
        let result = self.choose(decision, now, period);
        self.previous_decision = decision;
        self.previous_run = now;
        result
    }

    fn choose(&mut self, decision: f64, now: f64, period: f64) -> Option<Shown<P>> {
        // The newest frame that is due wins. Anything before it was never going to be seen:
        // frames only ever go forwards, and one that is due at once (a still, an isolated update)
        // means whatever motion came before it is over.
        let index = self.queue.iter().rposition(|e| !e.paced || e.due <= decision)?;
        for _ in 0..index {
            let e = self.queue.pop_front().unwrap();
            if !e.still {
                self.stats.skipped += 1;
                if e.paced {
                    self.note(&e, false, decision, now, period);
                }
            }
        }
        let entry = self.queue.pop_front().unwrap();
        self.stats.shown += 1;
        if entry.paced {
            self.note(&entry, true, decision, now, period);
        }
        Some(Shown { capture: entry.capture, still: entry.still, paced: entry.paced, waited: (now - entry.ready).max(0.0), payload: entry.payload })
    }

    /// Learn from how one frame of a motion fared, and adjust the schedule.
    fn note(&mut self, e: &Entry<P>, shown: bool, decision: f64, now: f64, period: f64) {
        if period <= 0.0 || self.offset.is_none() {
            return;
        }
        // The refresh a frame is meant for is the first one at or after its due time. If that was
        // an earlier one than this, the frame was not here when it was served: it is late.
        let behind = decision - e.due;
        let refreshes_ago = (behind / period).floor() as i64;
        if refreshes_ago >= 1 {
            // Refreshes that were never served (the window was hidden, the app was held up) are
            // not the network's doing and say nothing.
            if !(e.ready > self.previous_run && now - self.previous_run < period * 1.6) {
                return;
            }
            self.stats.late += 1;
            self.late_run += 1;
            // Frames held up together and released together are one event, already counted with
            // the first of them.
            if e.clumped {
                return;
            }
            let its_refresh = self.previous_run - (refreshes_ago - 1) as f64 * period;
            self.spares.push_back((now, -(e.ready - its_refresh).max(0.0001)));
        } else {
            // Passed over although on time: the schedule itself just moved (see `adjust`).
            // Nothing to learn.
            if !(shown && behind >= 0.0) {
                return;
            }
            self.late_run = 0;
            self.spares.push_back((now, (now - e.ready).max(0.0)));
            // Phase lock: nudge the schedule so that frames fall due half-way between refreshes.
            // This changes nothing that is shown — the frame goes up at the same refresh either
            // way — but it keeps timing noise and clock drift from ever flipping one across a refresh.
            if let Some(offset) = self.offset.as_mut() {
                *offset += 0.08 * (behind - period / 2.0);
            }
            self.clamp_offset();
            if now >= self.settling_until && let (Some(base), Some(offset)) = (self.base, self.offset) {
                self.remembered_wait = (offset - base).max(0.0).min(self.settings.max_wait);
            }
        }
        while self.spares.len() > 600 {
            self.spares.pop_front();
        }
        self.adjust(now, period);
    }

    /// Move the whole schedule by a refresh when frames keep arriving late, or all arrive early.
    fn adjust(&mut self, now: f64, period: f64) {
        let (Some(base), Some(mut current)) = (self.base, self.offset) else { return };
        // Every frame late for a while: the path itself has become slower (or the clocks have
        // stepped). What was learned no longer holds; start again from what arrives now.
        if self.late_run >= 16 {
            self.forget_schedule();
            return;
        }
        // Later: two or more frames that missed their refresh in the last three quarters of a
        // second is a pattern, not an accident. Move by enough to save the nearer misses; a stall
        // that no reasonable wait would hide (a Wi-Fi dropout) is not worth holding every later
        // frame for.
        if now - self.last_slip_later > 0.15 && current < base + self.settings.max_wait {
            let mut misses: Vec<f64> = Vec::new();
            for &(time, spare) in self.spares.iter().rev() {
                if now - time > 0.75 {
                    break;
                }
                if spare < 0.0 {
                    misses.push(-spare);
                }
            }
            if misses.len() >= 2 {
                misses.sort_by(f64::total_cmp);
                let near = misses[misses.len() / 4];
                if near <= period * 2.5 {
                    current += ((near / period).ceil() as i64).max(1) as f64 * period;
                    self.offset = Some(current);
                    self.clamp_offset();
                    self.stats.slips_later += 1;
                    self.last_slip_later = now;
                    self.last_slip = now;
                    self.adjusted = true;
                    self.spares.clear(); // measured against the old schedule
                    return;
                }
            }
        }
        // Earlier: only after a quiet while, and only if nearly every frame of the last few
        // seconds would still have made the refresh before its own with a little to spare. A
        // schedule that has only just been found is a guess, and is corrected sooner. (Looked at
        // every few frames: it is the costlier check and nothing about it is urgent.)
        self.checks = self.checks.wrapping_add(1);
        let patience = if self.adjusted { 1.0 } else { 0.25 };
        if !(self.checks.is_multiple_of(8) && now - self.last_slip.max(self.anchored) > 2.0 * patience && current > base) {
            return;
        }
        let mut recent: Vec<f64> = Vec::new();
        let mut oldest = now;
        for &(time, spare) in self.spares.iter().rev() {
            if now - time > 3.0 {
                break;
            }
            recent.push(spare);
            oldest = time;
        }
        if !(recent.len() >= (90.0 * patience) as usize && now - oldest >= 1.5 * patience) {
            return;
        }
        recent.sort_by(f64::total_cmp);
        let low = recent[recent.len() / 50]; // the 2nd percentile
        let hysteresis = 0.0015f64.max(period / 5.0);
        if low <= period + hysteresis {
            return;
        }
        let steps = (((low - hysteresis) / period).floor() as i64).min(2);
        self.offset = Some(current - steps as f64 * period);
        self.clamp_offset();
        self.stats.slips_earlier += 1;
        self.last_slip = now;
        self.adjusted = true;
        self.spares.clear();
    }
}
