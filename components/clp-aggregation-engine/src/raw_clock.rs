//! The clock that the statistics use.

use rustix::time::ClockId;

// `std::time::Instant` uses `CLOCK_MONOTONIC` on Linux, whose rate the kernel may adjust, by more
// than 5% under WSL2.
#[cfg(target_os = "linux")]
const CLOCK_ID: ClockId = ClockId::MonotonicRaw;
#[cfg(not(target_os = "linux"))]
const CLOCK_ID: ClockId = ClockId::Monotonic;

/// A point in time of a clock whose rate isn't adjusted.
#[derive(Clone, Copy, Debug)]
pub struct RawInstant {
    nanos: u64,
}

impl RawInstant {
    /// # Returns
    ///
    /// The current time.
    #[must_use]
    pub fn now() -> Self {
        const NANOS_PER_SEC: u64 = 1_000_000_000;

        let time = rustix::time::clock_gettime(CLOCK_ID);
        Self {
            nanos: u64::try_from(time.tv_sec).unwrap_or_default() * NANOS_PER_SEC
                + u64::try_from(time.tv_nsec).unwrap_or_default(),
        }
    }

    /// # Returns
    ///
    /// The nanoseconds since `self`.
    #[must_use]
    pub fn elapsed_nanos(&self) -> u64 {
        Self::now().nanos.saturating_sub(self.nanos)
    }
}
