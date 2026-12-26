//! A clock for measurements.

use std::time::Duration;

use rustix::time::ClockId;

// `std::time::Instant` uses `CLOCK_MONOTONIC` on Linux, whose rate the kernel may adjust, by more
// than 5% under WSL2.
#[cfg(target_os = "linux")]
const CLOCK_ID: ClockId = ClockId::MonotonicRaw;
#[cfg(not(target_os = "linux"))]
const CLOCK_ID: ClockId = ClockId::Monotonic;

/// A point in time of a clock whose rate isn't adjusted.
#[derive(Clone, Copy, Debug)]
pub struct RawInstant(Duration);

impl RawInstant {
    /// # Returns
    ///
    /// The current time.
    #[must_use]
    pub fn now() -> Self {
        let time = rustix::time::clock_gettime(CLOCK_ID);
        Self(
            Duration::from_secs(u64::try_from(time.tv_sec).unwrap_or_default())
                + Duration::from_nanos(u64::try_from(time.tv_nsec).unwrap_or_default()),
        )
    }

    /// # Returns
    ///
    /// The time since `self`.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        Self::now().0.saturating_sub(self.0)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::time::Duration;

    use rustix::time::ClockId;
    use rustix::time::clock_gettime;

    use super::RawInstant;

    #[test]
    fn measures_with_the_raw_clock() -> anyhow::Result<()> {
        let begin = clock_gettime(ClockId::MonotonicRaw);
        let start = RawInstant::now();
        std::thread::sleep(Duration::from_millis(50));
        let elapsed = start.elapsed();
        let end = clock_gettime(ClockId::MonotonicRaw);

        let expected = Duration::try_from(end - begin)?;
        assert!(elapsed <= expected, "{elapsed:?} > {expected:?}");
        assert!(
            elapsed + Duration::from_millis(20) > expected,
            "{elapsed:?}"
        );
        Ok(())
    }
}
