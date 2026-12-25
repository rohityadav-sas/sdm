use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const INTERNAL_ACTIVE_NS: u64 = 2_000_000_000;

/// RAII guard registering an external subprocess downloader (such as `yt-dlp`)
/// that enforces its own `--limit-rate` share of a [`RateLimiter`].
pub struct ExternalLimitGuard {
    limiter: Arc<RateLimiter>,
}

impl Drop for ExternalLimitGuard {
    fn drop(&mut self) {
        self.limiter.external.fetch_sub(1, Release);
        self.limiter.wake.notify_waiters();
    }
}

/// Shared bandwidth limiter (bytes per second, 0 = unlimited). One instance can
/// be shared by every connection of every download (including `yt-dlp`
/// subprocesses) to enforce a global cap.
pub struct RateLimiter {
    rate: AtomicU64,
    next: Mutex<Instant>,
    wake: Notify,
    external: AtomicUsize,
    origin: Instant,
    last_internal_ns: AtomicU64,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Arc<Self> {
        Arc::new(Self {
            rate: AtomicU64::new(bytes_per_sec),
            next: Mutex::new(Instant::now()),
            wake: Notify::new(),
            external: AtomicUsize::new(0),
            origin: Instant::now(),
            last_internal_ns: AtomicU64::new(0),
        })
    }

    fn now_ns(&self) -> u64 {
        self.origin.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Release);
        *self.next.lock().unwrap() = Instant::now();
        self.wake.notify_waiters();
    }

    /// Configured global cap in bytes per second (`0` = unlimited).
    pub fn rate(&self) -> u64 {
        self.rate.load(Acquire)
    }

    /// Register an external subprocess downloader (e.g. `yt-dlp`) that will
    /// honor [`Self::subprocess_rate`] and react to [`Self::wait_change`].
    pub fn register_external(self: &Arc<Self>) -> ExternalLimitGuard {
        self.external.fetch_add(1, Release);
        self.wake.notify_waiters();
        ExternalLimitGuard { limiter: self.clone() }
    }

    /// Per-process cap in bytes per second for an external subprocess downloader
    /// (`0` = unlimited), split fairly across active subprocesses and any active
    /// in-process downloads.
    pub fn subprocess_rate(&self) -> u64 {
        let global = self.rate.load(Acquire);
        if global == 0 {
            return 0;
        }
        let ext = self.external.load(Acquire).max(1);
        let last = self.last_internal_ns.load(Relaxed);
        let internal = last > 0 && self.now_ns().saturating_sub(last) <= INTERNAL_ACTIVE_NS;
        let shares = (ext + usize::from(internal)) as u64;
        (global / shares).max(1)
    }

    fn effective_internal_rate(&self) -> u64 {
        let global = self.rate.load(Acquire);
        if global == 0 {
            return 0;
        }
        let ext = self.external.load(Acquire);
        if ext == 0 {
            global
        } else {
            (global / (ext as u64 + 1)).max(1)
        }
    }

    /// Wait until the configured rate or active external subprocess count changes.
    pub async fn wait_change(&self) {
        let notified = self.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        notified.await;
    }

    /// Maximum slice size to pace in one step (~15 ms at the active limit) so
    /// capped transfers advance smoothly across UI ticks instead of in large jumps.
    pub fn slice_len(&self, total: usize) -> usize {
        let rate = self.effective_internal_rate();
        if rate == 0 || total <= 4096 {
            return total;
        }
        total.min((rate / 64).clamp(4096, 65_536) as usize)
    }

    /// Wait until `n` more bytes may be processed.
    pub async fn acquire(&self, n: usize) {
        let rate = self.effective_internal_rate();
        if rate == 0 {
            return;
        }
        let now_ns = self.now_ns().max(1);
        let prev = self.last_internal_ns.swap(now_ns, Relaxed);
        if self.external.load(Acquire) > 0 && (prev == 0 || now_ns.saturating_sub(prev) > INTERNAL_ACTIVE_NS) {
            self.wake.notify_waiters();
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

    #[tokio::test]
    async fn external_subprocess_shares_global_cap_fairly() {
        let lim = RateLimiter::new(1 << 20);
        assert_eq!(lim.subprocess_rate(), 1 << 20);
        let g1 = lim.register_external();
        assert_eq!(lim.subprocess_rate(), 1 << 20);
        {
            let _g2 = lim.register_external();
            assert_eq!(lim.subprocess_rate(), (1 << 20) / 2);
        }
        assert_eq!(lim.subprocess_rate(), 1 << 20);
        // Active in-process downloader splits the global cap 50/50 with the subprocess.
        lim.acquire(1024).await;
        assert_eq!(lim.subprocess_rate(), (1 << 20) / 2);
        assert_eq!(lim.effective_internal_rate(), (1 << 20) / 2);
        drop(g1);
        assert_eq!(lim.effective_internal_rate(), 1 << 20);
    }
}
