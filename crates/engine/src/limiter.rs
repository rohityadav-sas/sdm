use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Shared bandwidth limiter (bytes per second, 0 = unlimited). One instance can
/// be shared by every connection of every download to enforce a global cap.
pub struct RateLimiter {
    rate: AtomicU64,
    next: Mutex<Instant>,
    wake: Notify,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Arc<Self> {
        Arc::new(Self {
            rate: AtomicU64::new(bytes_per_sec),
            next: Mutex::new(Instant::now()),
            wake: Notify::new(),
        })
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Relaxed);
        *self.next.lock().unwrap() = Instant::now();
        self.wake.notify_waiters();
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Relaxed)
    }

    /// Maximum slice size to pace in one step (~15 ms at the active limit) so
    /// capped transfers advance smoothly across UI ticks instead of in large jumps.
    pub fn slice_len(&self, total: usize) -> usize {
        let rate = self.rate.load(Relaxed);
        if rate == 0 || total <= 4096 {
            return total;
        }
        total.min((rate / 64).clamp(4096, 65_536) as usize)
    }

    /// Wait until `n` more bytes may be processed.
    pub async fn acquire(&self, n: usize) {
        let rate = self.rate.load(Relaxed);
        if rate == 0 {
            return;
        }
        let notified = self.wake.notified();
        let wait = {
            let mut next = self.next.lock().unwrap();
            let now = Instant::now();
            let start = (*next).max(now);
            *next = start + Duration::from_secs_f64(n as f64 / rate as f64);
            start - now
        };
        if !wait.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = notified => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_len_scales_with_rate_and_skips_when_unlimited() {
        let unlimited = RateLimiter::new(0);
        assert_eq!(unlimited.slice_len(256 * 1024), 256 * 1024);

        let cap_512k = RateLimiter::new(512 << 10);
        assert_eq!(cap_512k.slice_len(256 * 1024), 8192);

        let cap_2m = RateLimiter::new(2 << 20);
        assert_eq!(cap_2m.slice_len(256 * 1024), 32_768);
        assert_eq!(cap_2m.slice_len(12_000), 12_000);

        let cap_50m = RateLimiter::new(50 << 20);
        assert_eq!(cap_50m.slice_len(256 * 1024), 65_536);
    }
}
