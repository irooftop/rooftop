//! In-memory throttling of PIN guesses and visitor requests.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Failed PIN attempts with escalating lockouts, plus
/// fixed-window rate limits for guest actions.
#[derive(Default)]
pub struct Limiter {
    fails: HashMap<String, Fails>,
    windows: HashMap<String, Window>,
    /// Attempts being verified right now. They count against the limit, or parallel
    /// requests would all pass [`Limiter::check_locked`] before the first one fails.
    pending: HashMap<String, u32>,
}

/// Hits since `start`, which count until `length` has passed.
struct Window {
    start: Instant,
    length: Duration,
    hits: u32,
}

struct Fails {
    count: u32,
    since: Instant,
    locked_until: Option<Instant>,
    /// Number of lockouts so far, each one doubles the next.
    strikes: u32,
}

/// `max` failures lock a key out for `base`, doubling with every further lockout up to `cap`.
#[derive(Debug, Clone, Copy)]
pub struct Lockout {
    pub max: u32,
    pub base: Duration,
    pub cap: Duration,
}

/// Per client IP and link: 5 wrong PINs → 1 min, doubling up to 1 h.
pub const IP_FAILS: Lockout = Lockout { max: 5, base: Duration::from_secs(60), cap: Duration::from_secs(3600) };
/// Per link, all clients together (distributed guessing): 20 wrong PINs within
/// 15 min → 5 min, doubling up to 24 h.
pub const LINK_FAILS: Lockout = Lockout { max: 20, base: Duration::from_secs(300), cap: Duration::from_secs(86_400) };
/// Unknown session tokens per client IP: 20 → 1 min, doubling up to 1 h.
pub const TOKEN_FAILS: Lockout = Lockout { max: 20, base: Duration::from_secs(60), cap: Duration::from_secs(3600) };
const FAIL_WINDOW: Duration = Duration::from_secs(900);
/// Past lockouts are forgotten after this long (the longest one lasts a day).
const FORGET_AFTER: Duration = Duration::from_secs(2 * 86_400);
/// Keys remembered before outdated ones are dropped.
const MAX_KEYS: usize = 10_000;

impl Limiter {
    fn gc(&mut self, now: Instant) {
        if self.fails.len() > MAX_KEYS {
            self.fails.retain(|_, f| now.duration_since(f.since) < if f.strikes > 0 { FORGET_AFTER } else { FAIL_WINDOW });
        }
        if self.windows.len() > MAX_KEYS {
            self.windows.retain(|_, w| now.duration_since(w.start) < w.length);
        }
    }

    /// `Err(retry_after)` while `key` is locked out.
    pub fn check_locked(&self, key: &str) -> Result<(), Duration> {
        let now = Instant::now();
        match self.fails.get(key).and_then(|f| f.locked_until) {
            Some(until) if until > now => Err(until - now),
            _ => Ok(()),
        }
    }

    /// Records a failed attempt and returns the lockout if this one triggered it.
    pub fn fail(&mut self, key: &str, Lockout { max, base, cap }: Lockout) -> Option<Duration> {
        let now = Instant::now();
        self.gc(now);
        let f = self.fails.entry(key.to_string()).or_insert(Fails { count: 0, since: now, locked_until: None, strikes: 0 });
        if now.duration_since(f.since) > FAIL_WINDOW {
            f.count = 0;
            f.since = now;
        }
        f.count += 1;
        if f.count >= max {
            let d = base.saturating_mul(1u32 << f.strikes.min(16)).min(cap);
            f.strikes += 1;
            f.count = 0;
            f.since = now;
            f.locked_until = Some(now + d);
            return Some(d);
        }
        None
    }

    pub fn success(&mut self, key: &str) {
        self.fails.remove(key);
    }

    /// Starts an attempt that may end in [`Limiter::fail`]: `Err(retry_after)` while `key`
    /// is locked out, or when the attempts in progress could already reach `max`.
    /// Every `Ok` must be matched by [`Limiter::end_attempt`].
    pub fn begin_attempt(&mut self, key: &str, Lockout { max, .. }: Lockout) -> Result<(), Duration> {
        self.check_locked(key)?;
        let now = Instant::now();
        let failed = self.fails.get(key).filter(|f| now.duration_since(f.since) <= FAIL_WINDOW).map_or(0, |f| f.count);
        if failed + self.pending.get(key).copied().unwrap_or(0) >= max {
            return Err(Duration::from_secs(1));
        }
        *self.pending.entry(key.to_string()).or_insert(0) += 1;
        Ok(())
    }

    pub fn end_attempt(&mut self, key: &str) {
        if let Some(n) = self.pending.get_mut(key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.pending.remove(key);
            }
        }
    }

    /// Fixed window rate limit: at most `max` hits per `window`.
    pub fn hit(&mut self, key: &str, max: u32, window: Duration) -> Result<(), Duration> {
        let now = Instant::now();
        self.gc(now);
        let fresh = || Window { start: now, length: window, hits: 0 };
        let w = self.windows.entry(key.to_string()).or_insert_with(fresh);
        if now.duration_since(w.start) >= window {
            *w = fresh();
        }
        if w.hits >= max {
            return Err(window.saturating_sub(now.duration_since(w.start)));
        }
        w.hits += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockout_escalates() {
        let mut l = Limiter::default();
        let cfg = Lockout { max: 3, base: Duration::from_secs(60), cap: Duration::from_secs(3600) };
        assert!(l.fail("k", cfg).is_none());
        assert!(l.fail("k", cfg).is_none());
        assert_eq!(l.fail("k", cfg), Some(Duration::from_secs(60)));
        assert!(l.check_locked("k").is_err());
        assert!(l.check_locked("other").is_ok());
        for _ in 0..2 {
            l.fail("k", cfg);
        }
        assert_eq!(l.fail("k", cfg), Some(Duration::from_secs(120)));
        l.success("k");
        assert!(l.check_locked("k").is_ok());
    }

    #[test]
    fn parallel_attempts_count_against_the_limit() {
        let mut l = Limiter::default();
        let cfg = Lockout { max: 3, base: Duration::from_secs(60), cap: Duration::from_secs(3600) };
        l.fail("k", cfg);
        // One failure and two attempts in flight: a fourth guess must wait.
        assert!(l.begin_attempt("k", cfg).is_ok());
        assert!(l.begin_attempt("k", cfg).is_ok());
        assert!(l.begin_attempt("k", cfg).is_err());
        assert!(l.begin_attempt("other", cfg).is_ok());
        // The attempts fail: the lockout lands after them, with no extra guess let in.
        assert!(l.fail("k", cfg).is_none());
        l.end_attempt("k");
        assert!(l.begin_attempt("k", cfg).is_err());
        assert!(l.fail("k", cfg).is_some());
        l.end_attempt("k");
        assert!(l.begin_attempt("k", cfg).is_err());
        l.success("k");
        assert!(l.begin_attempt("k", cfg).is_ok());
        l.end_attempt("k");
        l.end_attempt("other");
        assert!(l.pending.is_empty());
    }

    #[test]
    fn rate_window() {
        let mut l = Limiter::default();
        for _ in 0..3 {
            assert!(l.hit("x", 3, Duration::from_secs(60)).is_ok());
        }
        assert!(l.hit("x", 3, Duration::from_secs(60)).is_err());
    }
}
