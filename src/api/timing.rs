use std::time::{Duration, Instant};

pub struct SampleClock {
    pub started_at: Instant,
    pub start_timestamp_us: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TimestampOverflow {
    Elapsed,
    Timestamp,
}

impl SampleClock {
    pub fn expired(&self, duration: Option<Duration>) -> bool {
        duration.is_some_and(|duration| self.started_at.elapsed() >= duration)
    }

    pub fn timestamp(&self) -> Result<u64, TimestampOverflow> {
        self.timestamp_after(self.started_at.elapsed())
    }

    pub fn saturating_timestamp(&self) -> u64 {
        self.timestamp().unwrap_or(u64::MAX)
    }

    fn timestamp_after(&self, elapsed: Duration) -> Result<u64, TimestampOverflow> {
        let elapsed_us =
            u64::try_from(elapsed.as_micros()).map_err(|_| TimestampOverflow::Elapsed)?;
        self.start_timestamp_us
            .checked_add(elapsed_us)
            .ok_or(TimestampOverflow::Timestamp)
    }
}

pub fn wait_until_deadline(deadline: Instant) {
    let sleep_for = deadline.saturating_duration_since(Instant::now());
    if !sleep_for.is_zero() {
        std::thread::sleep(sleep_for);
    }
}

pub fn advance_sample_deadline(deadline: Instant, now: Instant, interval: Duration) -> Instant {
    if interval.is_zero() {
        return now;
    }
    let elapsed_nanos = now.saturating_duration_since(deadline).as_nanos();
    let interval_nanos = interval.as_nanos();
    let skip_count = elapsed_nanos / interval_nanos;
    let Some(skip_nanos) = skip_count
        .checked_add(1)
        .and_then(|count| count.checked_mul(interval_nanos))
    else {
        return now;
    };
    let seconds = skip_nanos / 1_000_000_000;
    let nanos = skip_nanos % 1_000_000_000;
    let Some(skipped) = u64::try_from(seconds)
        .ok()
        .zip(u32::try_from(nanos).ok())
        .map(|(seconds, nanos)| Duration::new(seconds, nanos))
    else {
        return now;
    };
    deadline.checked_add(skipped).unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_preserve_epoch_and_distinguish_overflows() {
        let mut clock = SampleClock {
            started_at: Instant::now(),
            start_timestamp_us: 100,
        };
        assert_eq!(clock.timestamp_after(Duration::from_micros(25)), Ok(125));
        clock.start_timestamp_us = u64::MAX;
        assert_eq!(
            clock.timestamp_after(Duration::from_micros(1)),
            Err(TimestampOverflow::Timestamp)
        );
        assert_eq!(
            clock.timestamp_after(Duration::MAX),
            Err(TimestampOverflow::Elapsed)
        );
        assert_eq!(clock.saturating_timestamp(), u64::MAX);
        assert!(!clock.expired(None));
        assert!(clock.expired(Some(Duration::ZERO)));
    }
}
