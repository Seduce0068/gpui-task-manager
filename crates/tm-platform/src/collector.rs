use std::time::{Duration, Instant};

/// Why a section of the snapshot currently has no entries.
///
/// An empty *available* collector is real evidence that the machine reports no
/// interfaces/disks/users. A collector that could not be created is merely
/// *unavailable*: a later refresh may still recover it. Keeping the two apart
/// (R2-PLATFORM-01) means capability flags can follow recovery instead of being
/// frozen at the failure observed during construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollectorAvailability {
    /// Collector exists; an empty section is an observed empty result.
    Empty,
    /// Collector could not be created; a delayed retry is pending.
    Unavailable,
}

/// Backoff schedule used when rebuilding a failed optional collector.
#[derive(Debug, Default)]
pub(crate) struct CollectorRetry {
    /// Number of consecutive failed construction attempts.
    failures: u32,
    /// Earliest instant at which another attempt is allowed.
    next_attempt: Option<Instant>,
}

impl CollectorRetry {
    /// First retry after one sample interval; capped at one minute.
    pub(crate) const BASE_DELAY: Duration = Duration::from_secs(1);
    const MAX_DELAY: Duration = Duration::from_secs(60);

    /// Delays after `failures` consecutive failures (exponential, capped).
    fn delay(failures: u32) -> Duration {
        let shifts = failures.saturating_sub(1).min(6);
        Self::BASE_DELAY
            .saturating_mul(1u32 << shifts)
            .min(Self::MAX_DELAY)
    }

    /// Starts a backoff at `now` after a first construction failure.
    fn failed_at(now: Instant) -> Self {
        let mut retry = Self::default();
        retry.note_failure(now);
        retry
    }

    /// Records another failed attempt and schedules the next one.
    fn note_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.next_attempt = Some(now + Self::delay(self.failures));
    }

    /// Clears the backoff after a successful reconstruction.
    fn note_success(&mut self) {
        self.failures = 0;
        self.next_attempt = None;
    }

    /// Whether the backoff has elapsed.
    fn is_due(&self, now: Instant) -> bool {
        self.next_attempt.is_some_and(|due| now >= due)
    }
}

/// An optional `sysinfo` collector with delayed retry after a failure.
#[derive(Debug)]
pub(crate) struct RetryableCollector<T> {
    collector: Option<T>,
    retry: CollectorRetry,
}

impl<T> RetryableCollector<T> {
    /// Wraps a construction result, starting a backoff when it failed.
    pub(crate) fn from_option(collector: Option<T>, now: Instant) -> Self {
        let retry = if collector.is_some() {
            CollectorRetry::default()
        } else {
            CollectorRetry::failed_at(now)
        };
        Self { collector, retry }
    }

    /// Distinguishes an observed empty section from an unavailable collector.
    pub(crate) fn availability(&self) -> CollectorAvailability {
        if self.collector.is_some() {
            CollectorAvailability::Empty
        } else {
            CollectorAvailability::Unavailable
        }
    }

    pub(crate) fn as_ref(&self) -> Option<&T> {
        self.collector.as_ref()
    }

    pub(crate) fn as_mut(&mut self) -> Option<&mut T> {
        self.collector.as_mut()
    }

    #[cfg(test)]
    pub(crate) fn is_some(&self) -> bool {
        self.collector.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_none(&self) -> bool {
        self.collector.is_none()
    }

    /// Attempts one delayed reconstruction. Returns `true` on recovery.
    ///
    /// Once the collector exists it is never rebuilt: normal refresh handles
    /// live data, and the backoff exists only to recover from a construction
    /// failure that was observed at startup or during a previous refresh.
    pub(crate) fn retry_if_due<F: FnOnce() -> Option<T>>(
        &mut self,
        now: Instant,
        rebuild: F,
    ) -> bool {
        if self.collector.is_some() || !self.retry.is_due(now) {
            return false;
        }
        match rebuild() {
            Some(collector) => {
                self.collector = Some(collector);
                self.retry.note_success();
                true
            }
            None => {
                self.retry.note_failure(now);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R2-PLATFORM-01: the backoff grows exponentially but stays bounded.
    #[test]
    fn collector_retry_backoff_is_exponential_and_capped() {
        let delays = (1..=12)
            .map(CollectorRetry::delay)
            .collect::<Vec<Duration>>();
        assert_eq!(delays[0], CollectorRetry::BASE_DELAY);
        assert_eq!(delays[1], CollectorRetry::BASE_DELAY * 2);
        assert_eq!(delays[2], CollectorRetry::BASE_DELAY * 4);
        assert_eq!(delays[6], CollectorRetry::MAX_DELAY);
        assert!(
            delays
                .iter()
                .all(|delay| *delay <= CollectorRetry::MAX_DELAY),
            "a long outage must not schedule a retry in the far future"
        );
    }

    /// R2-PLATFORM-01: a failure is not an empty section, and recovery flips
    /// capability back on at the next due refresh.
    #[test]
    fn failed_collector_retries_after_backoff_and_recovers() {
        let now = Instant::now();
        let mut collector = RetryableCollector::<u8>::from_option(None, now);
        assert_eq!(collector.availability(), CollectorAvailability::Unavailable);
        assert!(collector.is_none());

        // Too early: no rebuild attempt, so the section stays unavailable.
        assert!(!collector.retry_if_due(now, || Some(7)));
        assert_eq!(collector.availability(), CollectorAvailability::Unavailable);

        let due = now + CollectorRetry::BASE_DELAY;
        assert!(collector.retry_if_due(due, || Some(7)));
        assert_eq!(collector.availability(), CollectorAvailability::Empty);
        assert_eq!(collector.as_ref(), Some(&7));
        // The wrapper is never rebuilt after recovery; normal refresh owns it.
        assert!(!collector.retry_if_due(due + CollectorRetry::MAX_DELAY, || Some(9)));

        // An available collector with no stored entries is an observed empty,
        // which is a different state from an unavailable one.
        let empty = RetryableCollector::<u8>::from_option(None, now);
        assert_ne!(collector.availability(), empty.availability());
    }

    #[test]
    fn repeated_collector_failure_extends_the_backoff_then_success_resets_it() {
        let now = Instant::now();
        let mut collector = RetryableCollector::<u8>::from_option(None, now);
        let first_due = now + CollectorRetry::BASE_DELAY;
        assert!(!collector.retry_if_due(first_due, || None));
        assert_eq!(collector.retry.failures, 2);
        // The second failure is recorded at `first_due`, so its delay is
        // measured from that instant: now + 1s + 2s (the backoff genuinely
        // extends rather than staying pinned to the initial failure time).
        assert_eq!(
            collector.retry.next_attempt,
            Some(first_due + CollectorRetry::BASE_DELAY * 2)
        );
        assert!(!collector.retry_if_due(first_due + CollectorRetry::BASE_DELAY, || Some(1)));

        let second_due = first_due + CollectorRetry::BASE_DELAY * 2;
        assert!(collector.retry_if_due(second_due, || Some(3)));
        assert_eq!(collector.retry.failures, 0);
        assert_eq!(collector.retry.next_attempt, None);
        assert_eq!(collector.as_ref(), Some(&3));
    }
}
