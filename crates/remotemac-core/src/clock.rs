//! The clock everything that timestamps media reads.

/// A monotonic clock. On macOS it is the timebase of `mach_absolute_time` and
/// `CACurrentMediaTime`, so it lines up with ScreenCaptureKit's and Core Audio's host times.
pub struct Clock;

impl Clock {
    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn now_nanos() -> u64 {
        unsafe extern "C" {
            fn clock_gettime_nsec_np(clock_id: libc::clockid_t) -> u64;
        }
        // SAFETY: no arguments to get wrong; the call cannot fail for this clock.
        unsafe { clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW) }
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[inline]
    pub fn now_nanos() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `ts` is a valid place to write the time to.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    #[cfg(not(unix))]
    #[inline]
    pub fn now_nanos() -> u64 {
        use std::sync::OnceLock;
        use std::time::Instant;
        static START: OnceLock<Instant> = OnceLock::new();
        // Never zero, so that "0" can go on meaning "not yet".
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1_000_000_000
    }

    #[inline]
    pub fn now_micros() -> u64 {
        Self::now_nanos() / 1000
    }

    /// Seconds.
    #[inline]
    pub fn now() -> f64 {
        Self::now_nanos() as f64 / 1e9
    }
}
