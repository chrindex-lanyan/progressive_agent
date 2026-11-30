//! Bounded per-source throttle for failed authentication attempts.
use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

/// Failed attempts allowed inside one window before a source is throttled.
pub(crate) const LOGIN_MAX_FAILURES: u32 = 5;
/// Window length for failed attempts.
pub(crate) const LOGIN_WINDOW: Duration = Duration::from_secs(60);
/// Hard bound on tracked sources; expired entries are pruned first.
pub(crate) const LOGIN_MAX_SOURCES: usize = 1024;

#[derive(Clone, Copy)]
struct Attempts {
    started: Instant,
    failures: u32,
}

impl Attempts {
    fn retry_after(&self, window: Duration, now: Instant) -> Duration {
        window
            .saturating_sub(now.saturating_duration_since(self.started))
            .max(Duration::from_secs(1))
    }
}

/// Counts authentication attempts, not only token comparisons: one attempt is
/// reserved before the digest is compared, so concurrent guesses cannot exceed
/// the limit. A successful login removes the source's record. The table is
/// bounded by both the window and a hard source cap.
pub(crate) struct LoginLimiter {
    window: Duration,
    max_failures: u32,
    max_sources: usize,
    sources: HashMap<IpAddr, Attempts>,
}

impl LoginLimiter {
    pub(crate) fn new(window: Duration, max_failures: u32, max_sources: usize) -> Self {
        Self {
            window,
            max_failures: max_failures.max(1),
            max_sources: max_sources.max(1),
            sources: HashMap::new(),
        }
    }

    pub(crate) fn standard() -> Self {
        Self::new(LOGIN_WINDOW, LOGIN_MAX_FAILURES, LOGIN_MAX_SOURCES)
    }

    /// Reserve one attempt for `source`. `Some(retry_after)` denies admission
    /// because the source is over the limit or the table is full of locked
    /// sources. In either case no token comparison may happen.
    pub(crate) fn begin(&mut self, source: IpAddr, now: Instant) -> Option<Duration> {
        self.prune(now);
        match self.sources.get_mut(&source) {
            Some(attempts) => {
                if attempts.failures >= self.max_failures {
                    return Some(attempts.retry_after(self.window, now));
                }
                attempts.failures += 1;
                None
            }
            None => {
                if self.sources.len() >= self.max_sources
                    && let Some(retry_after) = self.make_room(now)
                {
                    return Some(retry_after);
                }
                self.sources.insert(
                    source,
                    Attempts {
                        started: now,
                        failures: 1,
                    },
                );
                None
            }
        }
    }

    /// A successful authentication clears the source's failure history.
    pub(crate) fn success(&mut self, source: IpAddr) {
        self.sources.remove(&source);
    }

    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        self.sources.len()
    }

    fn prune(&mut self, now: Instant) {
        let window = self.window;
        self.sources
            .retain(|_, attempts| now.saturating_duration_since(attempts.started) < window);
    }

    fn make_room(&mut self, now: Instant) -> Option<Duration> {
        let (&source, attempts) = self.sources.iter().min_by_key(|(_, attempts)| {
            (attempts.failures >= self.max_failures, attempts.started)
        })?;
        // Prefer the oldest unlocked entry. When all are locked, the oldest
        // window ends first; don't evict it just to admit an untracked source.
        if attempts.failures >= self.max_failures {
            return Some(attempts.retry_after(self.window, now));
        }
        self.sources.remove(&source);
        None
    }
}
