//! Cost control for an open endpoint (#239). A QUIC endpoint hears from anyone: a stranger can
//! start handshakes by the thousand before the peer list ever sees its key. This module decides,
//! from the cheapest signals first, whether to spend anything on an incoming attempt.
//!
//! - An address that has not proved it can receive traffic gets a stateless `Retry` and nothing
//!   else: no state is kept for it, so spoofed sources cost one packet each and never fill a table.
//! - A validated source gets a token bucket (steady rate plus a burst). Over it, the attempt is
//!   ignored without answering.
//! - A global bucket caps handshakes per second whatever the sources, and the per-source table has
//!   a fixed size, so memory and CPU stay bounded under any flood.
//!
//! Pure logic with an injected clock: no sockets, tested without a network.
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AcceptLimits {
    /// Handshakes per second one validated source may start, once its burst is spent.
    pub per_source_rate: f64,
    pub per_source_burst: f64,
    /// Handshakes per second across all sources.
    pub global_rate: f64,
    pub global_burst: f64,
    /// Stateless retries per second. A retry is one small packet, so this is generous.
    pub retry_rate: f64,
    pub retry_burst: f64,
    /// Sources remembered at once.
    pub max_sources: usize,
}

impl Default for AcceptLimits {
    fn default() -> Self {
        Self {
            per_source_rate: 2.0,
            per_source_burst: 8.0,
            global_rate: 50.0,
            global_burst: 100.0,
            retry_rate: 2000.0,
            retry_burst: 4000.0,
            max_sources: 4096,
        }
    }
}

/// Who is knocking: a UDP address, or a machine that arrived through a relay.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Ip(IpAddr),
    Relay(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    /// Ask the sender to prove its address (or, over a relay, to repeat the attempt).
    Retry,
    /// Say nothing.
    Ignore,
}

#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn full(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            at: now,
        }
    }

    fn take(&mut self, rate: f64, burst: f64, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

pub struct Limiter {
    limits: AcceptLimits,
    sources: HashMap<Source, Bucket>,
    global: Bucket,
    retries: Bucket,
    last_sweep: Instant,
}

impl Limiter {
    pub fn new(limits: AcceptLimits, now: Instant) -> Self {
        Self {
            limits,
            sources: HashMap::new(),
            global: Bucket::full(limits.global_burst, now),
            retries: Bucket::full(limits.retry_burst, now),
            last_sweep: now,
        }
    }

    /// Decide one incoming attempt. `validated` says the sender already answered a retry.
    pub fn judge(&mut self, source: Source, validated: bool, now: Instant) -> Verdict {
        let l = self.limits;
        if !validated {
            return if self.retries.take(l.retry_rate, l.retry_burst, now) {
                Verdict::Retry
            } else {
                Verdict::Ignore
            };
        }
        if !self.sources.contains_key(&source) && self.sources.len() >= l.max_sources {
            // Sweeping scans the table, so do it at most once a second: a full table must not
            // turn every new attempt into a scan.
            if now.saturating_duration_since(self.last_sweep) >= Duration::from_secs(1) {
                self.last_sweep = now;
                self.forget_idle(now);
            }
            if self.sources.len() >= l.max_sources {
                return Verdict::Ignore;
            }
        }
        let bucket = self
            .sources
            .entry(source)
            .or_insert_with(|| Bucket::full(l.per_source_burst, now));
        if !bucket.take(l.per_source_rate, l.per_source_burst, now) {
            return Verdict::Ignore;
        }
        if self.global.take(l.global_rate, l.global_burst, now) {
            Verdict::Accept
        } else {
            Verdict::Ignore
        }
    }

    /// Drop sources that have refilled to a full burst: forgetting them changes nothing.
    fn forget_idle(&mut self, now: Instant) {
        let l = self.limits;
        let full_after =
            Duration::from_secs_f64(l.per_source_burst / l.per_source_rate.max(f64::MIN_POSITIVE));
        self.sources
            .retain(|_, b| now.saturating_duration_since(b.at) < full_after);
    }

    pub fn tracked_sources(&self) -> usize {
        self.sources.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u32) -> Source {
        Source::Ip(IpAddr::from(n.to_be_bytes()))
    }

    fn secs(t0: Instant, s: f64) -> Instant {
        t0 + Duration::from_secs_f64(s)
    }

    #[test]
    fn an_unvalidated_address_gets_a_retry_and_leaves_no_state() {
        let t0 = Instant::now();
        let limits = AcceptLimits::default();
        let mut l = Limiter::new(limits, t0);
        // Thousands of spoofed sources: one retry each, nothing remembered.
        for n in 0..3000u32 {
            assert_eq!(l.judge(ip(n), false, t0), Verdict::Retry);
        }
        assert_eq!(l.tracked_sources(), 0);
        // Past the retry budget even the retries stop, still without keeping anything.
        let mut ignored = 0;
        for n in 3000..20_000u32 {
            if l.judge(ip(n), false, t0) == Verdict::Ignore {
                ignored += 1;
            }
        }
        assert!(ignored > 10_000, "{ignored}");
        assert_eq!(l.tracked_sources(), 0);
    }

    #[test]
    fn a_validated_source_gets_its_burst_then_its_rate() {
        let t0 = Instant::now();
        let limits = AcceptLimits::default();
        let mut l = Limiter::new(limits, t0);
        let burst = limits.per_source_burst as usize;
        for _ in 0..burst {
            assert_eq!(l.judge(ip(1), true, t0), Verdict::Accept);
        }
        assert_eq!(l.judge(ip(1), true, t0), Verdict::Ignore);
        // Another source is not affected.
        assert_eq!(l.judge(ip(2), true, t0), Verdict::Accept);
        // One second later the first source has earned `per_source_rate` more attempts.
        let later = secs(t0, 1.0);
        assert_eq!(l.judge(ip(1), true, later), Verdict::Accept);
        assert_eq!(l.judge(ip(1), true, later), Verdict::Accept);
        assert_eq!(l.judge(ip(1), true, later), Verdict::Ignore);
    }

    #[test]
    fn a_thousand_attempts_a_second_for_ten_seconds_cost_a_few_dozen_handshakes() {
        let t0 = Instant::now();
        let limits = AcceptLimits::default();
        let mut l = Limiter::new(limits, t0);
        let mut accepted = 0;
        for i in 0..10_000u32 {
            let now = secs(t0, i as f64 / 1000.0);
            if l.judge(ip(7), true, now) == Verdict::Accept {
                accepted += 1;
            }
        }
        let ceiling = limits.per_source_burst + limits.per_source_rate * 10.0;
        assert!(
            (accepted as f64) <= ceiling + 1.0,
            "{accepted} handshakes started, ceiling {ceiling}"
        );
        assert!(accepted >= 20, "the source was starved: {accepted}");
    }

    #[test]
    fn many_sources_together_cannot_pass_the_global_cap() {
        let t0 = Instant::now();
        let limits = AcceptLimits::default();
        let mut l = Limiter::new(limits, t0);
        let mut accepted = 0;
        // 2000 distinct validated sources in one second.
        for n in 0..2000u32 {
            if l.judge(ip(n), true, secs(t0, n as f64 / 2000.0)) == Verdict::Accept {
                accepted += 1;
            }
        }
        let ceiling = limits.global_burst + limits.global_rate * 1.0;
        assert!((accepted as f64) <= ceiling + 1.0, "{accepted} > {ceiling}");
    }

    #[test]
    fn the_table_never_grows_past_its_size_and_frees_idle_sources() {
        let t0 = Instant::now();
        let limits = AcceptLimits {
            max_sources: 100,
            global_rate: 1e9,
            global_burst: 1e9,
            ..Default::default()
        };
        let mut l = Limiter::new(limits, t0);
        for n in 0..100u32 {
            assert_eq!(l.judge(ip(n), true, t0), Verdict::Accept);
        }
        assert_eq!(l.tracked_sources(), 100);
        // Full and nobody idle yet: a newcomer is ignored, the table does not grow.
        assert_eq!(l.judge(ip(1000), true, t0), Verdict::Ignore);
        assert_eq!(l.tracked_sources(), 100);
        // After the buckets refill the idle entries are forgotten and a newcomer fits.
        let later = secs(t0, 10.0);
        assert_eq!(l.judge(ip(1000), true, later), Verdict::Accept);
        assert!(l.tracked_sources() <= 100);
    }

    #[test]
    fn relay_sources_are_limited_like_addresses() {
        let t0 = Instant::now();
        let limits = AcceptLimits::default();
        let mut l = Limiter::new(limits, t0);
        let who = || Source::Relay("a".repeat(64));
        for _ in 0..limits.per_source_burst as usize {
            assert_eq!(l.judge(who(), true, t0), Verdict::Accept);
        }
        assert_eq!(l.judge(who(), true, t0), Verdict::Ignore);
        assert_eq!(
            l.judge(Source::Relay("b".repeat(64)), false, t0),
            Verdict::Retry
        );
    }

    #[test]
    fn deciding_is_cheap_even_in_a_debug_build() {
        let t0 = Instant::now();
        let mut l = Limiter::new(AcceptLimits::default(), t0);
        let started = Instant::now();
        for n in 0..1_000_000u32 {
            l.judge(ip(n % 5000), n % 3 != 0, t0);
        }
        // A million decisions, a mix of retries and validated sources, in well under two seconds.
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}
