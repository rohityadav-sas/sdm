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
            // Permit a tiny (25 ms) catch-up window so OS sleep overshoot and
            // handler wakeups cannot accumulate permanent downward drift.
            let floor = now.checked_sub(Duration::from_millis(25)).unwrap_or(now);
            let start = (*next).max(floor);
            *next = start + Duration::from_secs_f64(n as f64 / rate as f64);
            start.saturating_duration_since(now)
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

    #[tokio::test]
    async fn acquire_holds_target_rate_accurately_under_jitter() {
        let rate = 512 * 1024;
        let lim = RateLimiter::new(rate);
        let slice = lim.slice_len(64 * 1024);
        let started = Instant::now();
        let mut total = 0usize;
        // 48 slices of 8 KiB = 384 KiB (~0.75s at 512 KiB/s), with 2 ms simulated work per slice.
        for _ in 0..48 {
            lim.acquire(slice).await;
            total += slice;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let elapsed = started.elapsed().as_secs_f64();
        let actual_rate = total as f64 / elapsed;
        let err_ratio = (actual_rate - rate as f64).abs() / rate as f64;
        assert!(err_ratio < 0.05, "expected ~{} B/s, got {:.1} B/s (err={:.2}%)", rate, actual_rate, err_ratio * 100.0);
    }
}
