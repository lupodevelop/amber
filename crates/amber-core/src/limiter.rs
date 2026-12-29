//! Token-bucket I/O rate limiting (Firecracker-shaped, simplified).
//!
//! A bucket holds up to one second of rate as burst and refills continuously.
//! Two consumption styles match the two device paths: `debit` always takes them and
//! says how long to wait (guest-visible backpressure: the device just looks slow),
//! `try_take` never blocks (receive paths defer the frame and retry on the next
//! pump instead). Unset knobs mean unlimited; rate limiting is opt-in.

use std::time::{Duration, Instant};

pub struct TokenBucket {
    /// Refill rate in bytes/second; the burst capacity is one second of it.
    rate: f64,
    /// Current tokens, never above the burst capacity.
    tokens: f64,
    /// When `tokens` was last brought up to date. In the future while a debt is unpaid.
    last: Instant,
}

impl TokenBucket {
    pub fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        Self { rate, tokens: rate, last: Instant::now() }
    }

    /// A bucket from an env knob like `AMBER_DISK_BPS=50M` (bytes/second,
    /// optional K/M/G suffix). None if unset or unparseable (= unlimited).
    pub fn from_env(var: &str) -> Option<Self> {
        let v = std::env::var(var).ok()?;
        let v = v.trim();
        let (num, mult) = match v.as_bytes().last()? {
            b'K' | b'k' => (&v[..v.len() - 1], 1u64 << 10),
            b'M' | b'm' => (&v[..v.len() - 1], 1 << 20),
            b'G' | b'g' => (&v[..v.len() - 1], 1 << 30),
            _ => (v, 1),
        };
        let n: u64 = num.parse().ok()?;
        (n > 0).then(|| Self::new(n.saturating_mul(mult)))
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * self.rate).min(self.rate);
        self.last = self.last.max(now);
    }

    /// Take `bytes` now if the bucket has them; false defers the I/O.
    pub fn try_take(&mut self, bytes: u64) -> bool {
        self.refill();
        if self.tokens >= bytes as f64 {
            self.tokens -= bytes as f64;
            true
        } else {
            false
        }
    }

    /// Take `bytes` and return how long the caller must wait to clear the deficit
    /// (None if the bucket covered it). Does NOT sleep — the caller sleeps once it
    /// has released any locks it holds. `last` is advanced to when the debt clears
    /// so a later refill doesn't double-credit the wait. Debts add up: the latest
    /// result covers the earlier ones too.
    pub fn debit(&mut self, bytes: u64) -> Option<Duration> {
        self.refill();
        self.tokens -= bytes as f64;
        if self.tokens < 0.0 {
            self.last += Duration::from_secs_f64(-self.tokens / self.rate);
            self.tokens = 0.0;
            Some(self.last.saturating_duration_since(Instant::now()))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_then_deny_then_refill() {
        let mut b = TokenBucket::new(100 * 1024); // 100 KiB/s
        assert!(b.try_take(100 * 1024)); // full burst available immediately
        assert!(!b.try_take(10 * 1024)); // empty now
        std::thread::sleep(Duration::from_millis(120));
        assert!(b.try_take(4 * 1024)); // ~12 KiB refilled
    }

    #[test]
    fn debit_returns_wait_without_sleeping() {
        // M1: debit must report the deficit as a Duration and return immediately,
        // so the caller can sleep after releasing its locks.
        let mut b = TokenBucket::new(1000); // 1000 B/s, starts full
        let t0 = Instant::now();
        let wait = b.debit(3000); // 1000 on hand, 2000 short -> ~2 s wait
        assert!(t0.elapsed() < Duration::from_millis(100), "debit slept: {:?}", t0.elapsed());
        assert!(wait.expect("a deficit") >= Duration::from_secs(1));
        // A within-budget debit reports no wait.
        let mut b = TokenBucket::new(10_000);
        assert!(b.debit(100).is_none());
    }

    #[test]
    fn debts_add_up_when_nobody_slept_in_between() {
        let mut b = TokenBucket::new(1000);
        b.debit(1000);
        let first = b.debit(500).unwrap();
        let both = b.debit(500).unwrap();
        assert!(first <= Duration::from_millis(500));
        assert!(both > Duration::from_millis(900), "{both:?}");
        assert!(!b.try_take(1), "a debt not slept off yet gives no credit");
    }

    #[test]
    fn env_parsing() {
        std::env::set_var("TB_TEST_A", "50M");
        std::env::set_var("TB_TEST_B", "512k");
        std::env::set_var("TB_TEST_C", "1048576");
        std::env::set_var("TB_TEST_D", "nope");
        std::env::set_var("TB_TEST_E", "0");
        assert!(TokenBucket::from_env("TB_TEST_A").is_some());
        assert!(TokenBucket::from_env("TB_TEST_B").is_some());
        assert!(TokenBucket::from_env("TB_TEST_C").is_some());
        assert!(TokenBucket::from_env("TB_TEST_D").is_none());
        assert!(TokenBucket::from_env("TB_TEST_E").is_none()); // 0 = nonsense, not "block forever"
        assert!(TokenBucket::from_env("TB_TEST_MISSING").is_none());
    }
}
