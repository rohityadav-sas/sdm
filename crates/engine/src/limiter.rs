use std::collections::VecDeque;
use std::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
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
        self.limiter.wake_head();
        self.limiter.wake.notify_waiters();
    }
}

struct Waiter {
    id: u64,
    notify: Arc<Notify>,
}

struct FifoState {
    next: Instant,
    next_id: u64,
    queue: VecDeque<Waiter>,
}

/// Shared cancellation-safe FIFO bandwidth limiter (bytes per second, `0` = unlimited).
///
/// One instance can be shared by every connection of every download (including
/// `yt-dlp` subprocesses) to enforce a global cap:
/// - Unlimited mode (`0`) is lock-free and allocation-free on the fast path.
/// - Only the head waiter advances the bandwidth clock when it actually claims its slot,
///   so cancelling any waiting worker never charges unused bandwidth and never releases
///   other sleeping workers early.
pub struct RateLimiter {
    rate: AtomicU64,
    state: Mutex<FifoState>,
    /// Notifies external subprocess watchers (`wait_change`).
    wake: Notify,
    external: AtomicUsize,
    origin: Instant,
    last_internal_ns: AtomicU64,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Arc<Self> {
        Arc::new(Self {
            rate: AtomicU64::new(bytes_per_sec),
            state: Mutex::new(FifoState { next: Instant::now(), next_id: 1, queue: VecDeque::new() }),
            wake: Notify::new(),
            external: AtomicUsize::new(0),
            origin: Instant::now(),
            last_internal_ns: AtomicU64::new(0),
        })
    }

    fn now_ns(&self) -> u64 {
        self.origin.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    fn wake_head(&self) {
        let head = self.state.lock().unwrap().queue.front().map(|w| w.notify.clone());
        if let Some(h) = head {
            h.notify_one();
        }
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Release);
        let to_wake: Vec<Arc<Notify>> = {
            let mut st = self.state.lock().unwrap();
            st.next = Instant::now();
            if bytes_per_sec == 0 {
                // Unlimited: wake every queued waiter so all exit immediately.
                st.queue.iter().map(|w| w.notify.clone()).collect()
            } else {
                // New finite cap: wake the head waiter so it recalculates against the new rate.
                st.queue.front().map(|w| w.notify.clone()).into_iter().collect()
            }
        };
        for n in to_wake {
            n.notify_one();
        }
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
        self.wake_head();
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
    ///
    /// Cancellation-safe FIFO: only the head waiter claims bandwidth and advances
    /// the clock. Dropping a waiting future removes it from the queue without
    /// charging unused bandwidth and wakes the next eligible waiter if needed.
    pub async fn acquire(&self, n: usize) {
        // Lock-free, allocation-free fast path when unlimited.
        let initial_rate = self.effective_internal_rate();
        if initial_rate == 0 {
            return;
        }
        let now_ns = self.now_ns().max(1);
        let prev = self.last_internal_ns.swap(now_ns, Relaxed);
        if self.external.load(Acquire) > 0 && (prev == 0 || now_ns.saturating_sub(prev) > INTERNAL_ACTIVE_NS) {
            self.wake.notify_waiters();
        }

        // Fast path: if no one is waiting and bandwidth is already available, claim
        // immediately without allocating a Notify or pushing to the FIFO queue.
        let (my_id, my_notify) = {
            let mut st = self.state.lock().unwrap();
            if st.queue.is_empty() {
                let now = Instant::now();
                let floor = now.checked_sub(Duration::from_millis(25)).unwrap_or(now);
                let start = st.next.max(floor);
                if start <= now {
                    st.next = start + Duration::from_secs_f64(n as f64 / initial_rate as f64);
                    return;
                }
            }
            let id = st.next_id;
            st.next_id = st.next_id.wrapping_add(1).max(1);
            let notify = Arc::new(Notify::new());
            st.queue.push_back(Waiter { id, notify: notify.clone() });
            (id, notify)
        };

        struct FifoGuard<'a> {
            limiter: &'a RateLimiter,
            id: u64,
            active: bool,
        }
        impl FifoGuard<'_> {
            fn leave(&mut self) {
                if !self.active {
                    return;
                }
                self.active = false;
                let wake_next = {
                    let mut st = self.limiter.state.lock().unwrap();
                    let was_head = st.queue.front().is_some_and(|w| w.id == self.id);
                    if let Some(pos) = st.queue.iter().position(|w| w.id == self.id) {
                        st.queue.remove(pos);
                    }
                    if was_head {
                        st.queue.front().map(|w| w.notify.clone())
                    } else {
                        None
                    }
                };
                if let Some(next) = wake_next {
                    next.notify_one();
                }
            }
            fn commit(mut self) {
                self.active = false;
            }
        }
        impl Drop for FifoGuard<'_> {
            fn drop(&mut self) {
                self.leave();
            }
        }

        let mut guard = FifoGuard { limiter: self, id: my_id, active: true };
        loop {
            let rate = self.effective_internal_rate();
            if rate == 0 {
                guard.leave();
                return;
            }
            let notified = my_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let wait_opt = {
                let mut st = self.state.lock().unwrap();
                let is_head = st.queue.front().is_some_and(|w| w.id == my_id);
                if is_head {
                    let now = Instant::now();
                    let floor = now.checked_sub(Duration::from_millis(25)).unwrap_or(now);
                    let start = st.next.max(floor);
                    if start <= now {
                        st.next = start + Duration::from_secs_f64(n as f64 / rate as f64);
                        st.queue.pop_front();
                        let next_head = st.queue.front().map(|w| w.notify.clone());
                        drop(st);
                        guard.commit();
                        if let Some(nh) = next_head {
                            nh.notify_one();
                        }
                        return;
                    }
                    Some(start - now)
                } else {
                    None
                }
            };

            match wait_opt {
                Some(wait) => {
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep(wait) => {}
                        _ = notified => {}
                    }
                }
                None => {
                    notified.await;
                }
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
    async fn cancelling_one_waiter_does_not_release_other_31_waiters_early() {
        // Exact reviewer repro: 32 workers, 512 KiB/s limit, 8 KiB each (~15.6 ms/slot),
        // cancel 1 waiting worker after ~43 ms. Remaining 31 must still respect the cap!
        let lim = RateLimiter::new(512 * 1024);
        let granted = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..32 {
            let l = lim.clone();
            let g = granted.clone();
            handles.push(tokio::spawn(async move {
                l.acquire(8 * 1024).await;
                g.fetch_add(1, Relaxed);
            }));
        }
        tokio::time::sleep(Duration::from_millis(43)).await;
        // Abort one queued waiter in the middle/tail.
        let victim = handles.remove(20);
        victim.abort();
        let _ = victim.await;

        tokio::time::sleep(Duration::from_millis(20)).await;
        let within_63ms = granted.load(Relaxed);
        assert!(
            within_63ms <= 8,
            "cancelling one waiter must not release all other waiters early: got {within_63ms} grants in ~63 ms"
        );

        for h in handles {
            h.await.unwrap();
        }
        let total_ms = t0.elapsed().as_millis();
        assert_eq!(granted.load(Relaxed), 31);
        assert!(
            total_ms >= 380,
            "31 * 8 KiB at 512 KiB/s should take ~469 ms, finished too fast in {total_ms} ms"
        );
    }

    #[tokio::test]
    async fn cancelling_waiters_in_arbitrary_order_preserves_cap_and_reclaims_slots() {
        let lim = RateLimiter::new(512 * 1024);
        let granted = Arc::new(AtomicUsize::new(0));
        let mut handles: Vec<Option<tokio::task::JoinHandle<()>>> = (0..16)
            .map(|_| {
                let l = lim.clone();
                let g = granted.clone();
                Some(tokio::spawn(async move {
                    l.acquire(16 * 1024).await; // 31.25 ms each
                    g.fetch_add(1, Relaxed);
                }))
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Cancel head-ish, middle, and tail waiters in arbitrary order.
        for idx in [15, 7, 3, 12, 5, 2, 10, 4] {
            let h = handles[idx].take().unwrap();
            h.abort();
            let _ = h.await;
        }
        let t0 = Instant::now();
        for h in handles.into_iter().flatten() {
            h.await.unwrap();
        }
        let rem = granted.load(Relaxed);
        assert!(rem >= 8 && rem <= 10, "expected ~8 surviving grants, got {rem}");
        // Remaining ~7-8 slices * 31.25 ms should complete in ~200-350 ms (not ~500 ms with cancelled slots!).
        assert!(
            t0.elapsed() < Duration::from_millis(380),
            "cancelled arbitrary-order waiters leaked delay: {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn set_rate_and_switch_to_unlimited_update_pending_waiters_immediately() {
        // 1) Switching to unlimited releases all pending waiters immediately.
        let lim = RateLimiter::new(64 * 1024); // slow: 64 KiB/s -> 64 KiB = 1s per waiter
        lim.acquire(64 * 1024).await;
        let mut handles = Vec::new();
        for _ in 0..6 {
            let l = lim.clone();
            handles.push(tokio::spawn(async move {
                l.acquire(64 * 1024).await;
            }));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let t0 = Instant::now();
        lim.set_rate(0);
        for h in handles {
            h.await.unwrap();
        }
        assert!(
            t0.elapsed() < Duration::from_millis(60),
            "switching to unlimited should unblock all pending waiters immediately, took {:?}",
            t0.elapsed()
        );

        // 2) Raising the finite cap accelerates pending waiters immediately.
        lim.set_rate(64 * 1024);
        lim.acquire(64 * 1024).await; // queues 1s wait
        let l2 = lim.clone();
        let h = tokio::spawn(async move { l2.acquire(16 * 1024).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let t1 = Instant::now();
        lim.set_rate(1024 * 1024); // raise to 1 MiB/s -> reset clock, 16 KiB immediate
        h.await.unwrap();
        assert!(
            t1.elapsed() < Duration::from_millis(60),
            "raising rate should unblock pending head waiter immediately, took {:?}",
            t1.elapsed()
        );
    }

    #[tokio::test]
    async fn cancelled_reservations_are_reclaimed_immediately() {
        let lim = RateLimiter::new(512 * 1024);
        lim.acquire(32 * 1024).await; // ~62.5 ms initial slot
        let mut handles = Vec::new();
        for _ in 0..4 {
            let l = lim.clone();
            handles.push(tokio::spawn(async move {
                l.acquire(256 * 1024).await;
            }));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        for h in handles {
            h.abort();
            let _ = h.await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let t0 = Instant::now();
        lim.acquire(4 * 1024).await;
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(30),
            "cancelled reservations leaked into subsequent acquire: waited {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn acquire_holds_target_rate_accurately_under_jitter() {
        let cap: u64 = 1024 * 1024; // 1 MiB/s
        let lim = RateLimiter::new(cap);
        let bytes = Arc::new(AtomicU64::new(0));
        let stop = tokio_util::sync::CancellationToken::new();
        let mut joins = Vec::new();
        for _ in 0..4 {
            let (l, b, s) = (lim.clone(), bytes.clone(), stop.clone());
            joins.push(tokio::spawn(async move {
                while !s.is_cancelled() {
                    let step = l.slice_len(16 * 1024);
                    tokio::select! {
                        biased;
                        _ = s.cancelled() => break,
                        _ = l.acquire(step) => {
                            b.fetch_add(step as u64, Relaxed);
                        }
                    }
                }
            }));
        }
        let start = Instant::now();
        tokio::time::sleep(Duration::from_millis(700)).await;
        stop.cancel();
        for j in joins {
            let _ = j.await;
        }
        let elapsed = start.elapsed().as_secs_f64();
        let bps = bytes.load(Relaxed) as f64 / elapsed;
        let ratio = bps / cap as f64;
        assert!(
            (0.90..=1.10).contains(&ratio),
            "expected rate within +-10% of 1 MiB/s, got {:.1} KiB/s ({:.1}%)",
            bps / 1024.0,
            ratio * 100.0
        );
    }

    #[tokio::test]
    async fn external_subprocess_shares_global_cap_fairly() {
        let lim = RateLimiter::new(2 << 20);
        let _g1 = lim.register_external();
        assert_eq!(lim.subprocess_rate(), 2 << 20);
        {
            let _g2 = lim.register_external();
            assert_eq!(lim.subprocess_rate(), 1 << 20);
        }
        assert_eq!(lim.subprocess_rate(), 2 << 20);
        lim.acquire(8192).await;
        assert_eq!(lim.subprocess_rate(), 1 << 20);
    }
}
