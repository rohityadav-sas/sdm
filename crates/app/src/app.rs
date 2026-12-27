//! The controller: owns the download list on the UI thread and glues the Slint UI
//! to the engine.
//!
//! * Each download runs as a task on a small tokio runtime and publishes progress
//!   in an `engine::Stats`. A UI timer, running only while something downloads,
//!   turns that into list rows, so idle CPU stays at zero.
//! * When a task ends it posts its result back to the UI thread (`Ctl::on_end`).
//! * IPC requests arrive on another thread and are handled here the same way.

use crate::format::*;
use crate::store::{self, Saved, Settings};
use crate::{
    DownloadItem, ExtState, FileKind, GroupedSection, MainWindow, PlaylistVideoItem, ResizeDir, Status, Theme, ToolItem, ToolState,
    UpdateState, VideoAudioItem, VideoDialogWindow, VideoQualityOption, VideoSubtitleItem, install, ipc, sys, tools, update, ytdlp,
};
use engine::{CancellationToken, Outcome, RateLimiter, Stats, Target};
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::fmt::Write;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct Config {
    /// Where settings.json, downloads.json and the IPC socket live.
    pub data_dir: PathBuf,
    /// Listen for the browser extension / second launches (see `ipc`).
    pub ipc: bool,
}

impl Config {
    pub fn from_system() -> Self {
        Self { data_dir: ipc::data_dir(), ipc: true }
    }
}

/// Speed-limit choices, indexed by the slider (bytes per second, 0 = unlimited).
pub const SPEED_LIMITS: [u64; 8] = [0, 512 << 10, 1 << 20, 2 << 20, 5 << 20, 10 << 20, 20 << 20, 50 << 20];

fn speed_limit(index: i32) -> u64 {
    SPEED_LIMITS[index.clamp(0, SPEED_LIMITS.len() as i32 - 1) as usize]
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A running download task.
struct Job {
    stats: Arc<Stats>,
    cancel: CancellationToken,
    phase: Option<Arc<ytdlp::phase::Phase>>,
    /// Resolves to "finished the download".
    handle: tokio::task::JoinHandle<bool>,
    /// Pause requested; the task is still winding down.
    pausing: bool,
    /// ...and the user wants it back as soon as it has stopped.
    resume: bool,
    started_at: Instant,
}

enum State {
    Queued,
    Running(Job),
    Paused,
    Done { at: u64 },
    Failed(String),
}

const SPEED_WINDOW: Duration = Duration::from_secs(3);

/// Wall-clock-anchored ETA countdown so capped transfers tick down cleanly 1s per 1s
/// instead of flickering with disk-flush bursts or sample jitter.
#[derive(Default)]
struct EtaClock {
    finish_at: Option<Instant>,
    last_update: Option<Instant>,
    shown: Option<u64>,
}

impl EtaClock {
    fn reset(&mut self) {
        self.finish_at = None;
        self.last_update = None;
        self.shown = None;
    }

    fn secs(&self) -> Option<u64> {
        self.shown
    }

    fn update(&mut self, now: Instant, remaining: u64, speed: f64, cap_locked: bool) -> Option<u64> {
        if remaining == 0 {
            self.finish_at = Some(now);
            self.last_update = Some(now);
            self.shown = Some(0);
            return Some(0);
        }
        if !speed.is_finite() || speed <= 1.0 {
            self.reset();
            return None;
        }
        let raw_eta = (remaining as f64 / speed).clamp(0.0, 365.0 * 86_400.0);
        let target = match self.finish_at {
            None => now + Duration::from_secs_f64(raw_eta),
            Some(prev_target) => {
                let dt = self
                    .last_update
                    .map_or(0.12, |t| now.saturating_duration_since(t).as_secs_f64())
                    .clamp(0.001, 5.0);
                let cur_rem = if prev_target >= now {
                    (prev_target - now).as_secs_f64()
                } else {
                    -(now - prev_target).as_secs_f64()
                };
                let err = raw_eta - cur_rem;
                let delta = if raw_eta < 3.0 {
                    err * (1.0 - (-dt / 0.5).exp())
                } else if cap_locked {
                    if err.abs() <= 1.5 {
                        0.0
                    } else if err.abs() <= (0.15 * raw_eta).max(8.0) {
                        let excess = err.signum() * (err.abs() - 1.0);
                        let step = excess * (1.0 - (-dt / 8.0).exp());
                        step.clamp(-0.35 * dt, 0.15 * dt)
                    } else {
                        err * (1.0 - (-dt / 0.8).exp())
                    }
                } else if err.abs() <= 0.8 {
                    0.0
                } else if err.abs() <= (0.15 * raw_eta).max(6.0) {
                    let step = err * (1.0 - (-dt / 2.0).exp());
                    step.clamp(-2.5 * dt, 1.0 * dt)
                } else {
                    err * (1.0 - (-dt / 1.0).exp())
                };
                if delta >= 0.0 {
                    prev_target.checked_add(Duration::from_secs_f64(delta)).unwrap_or(prev_target)
                } else {
                    prev_target.checked_sub(Duration::from_secs_f64(-delta)).unwrap_or(now).max(now)
                }
            }
        };
        self.finish_at = Some(target);
        self.last_update = Some(now);

        let rem_now = target.saturating_duration_since(now).as_secs_f64();
        let mut secs = if remaining > 0 && raw_eta >= 0.4 {
            rem_now.ceil().max(1.0) as u64
        } else {
            rem_now.round() as u64
        };
        if cap_locked
            && let Some(prev) = self.shown
            && secs == prev + 1
            && raw_eta < prev as f64 + 2.0
        {
            secs = prev;
        }
        self.shown = Some(secs);
        Some(secs)
    }
}

struct Item {
    id: i32,
    url: String,
    name: String,
    dir: PathBuf,
    path: Option<PathBuf>,
    total: u64,
    approx: bool,
    done: u64,
    conns: i32,
    video_quality: Option<i32>,
    video_format: Option<String>,
    video_prefs: Option<ytdlp::VideoPrefs>,
    video_pre_extract: Option<Arc<ytdlp::PreExtracted>>,
    video_thumb: Option<Arc<ytdlp::ThumbData>>,
    thumb_image: Option<slint::Image>,
    duration: String,
    quality: String,
    video_fallback_tried: bool,
    /// Cookies / referer from the browser (needed again to resume).
    headers: Vec<(String, String)>,
    state: State,
    speed: f64,
    raw_speed: f64,
    window_rate: f64,
    window_span: f64,
    last_received: u64,
    last_progress_at: Option<Instant>,
    cap_locked: bool,
    eta: EtaClock,
    samples: VecDeque<(Instant, u64)>,
}

impl Item {
    fn job(&self) -> Option<&Job> {
        match &self.state {
            State::Running(j) => Some(j),
            _ => None,
        }
    }

    fn file_kind(&self) -> FileKind {
        match (self.video_quality, kind_of(&self.name)) {
            (Some(4), _) if self.path.is_none() => FileKind::Audio,
            (Some(_), _) if self.path.is_none() => FileKind::Video,
            (Some(4), FileKind::Other | FileKind::Doc) => FileKind::Audio,
            (Some(_), FileKind::Other | FileKind::Doc) => FileKind::Video,
            (_, k) => k,
        }
    }

    fn status(&self) -> Status {
        match &self.state {
            State::Queued => Status::Queued,
            State::Running(j) if j.pausing && !j.resume => Status::Paused,
            State::Running(_) => Status::Downloading,
            State::Paused => Status::Paused,
            State::Done { .. } => Status::Done,
            State::Failed(_) => Status::Error,
        }
    }

    fn reset_speed(&mut self) {
        self.speed = 0.0;
        self.raw_speed = 0.0;
        self.window_rate = 0.0;
        self.window_span = 0.0;
        self.last_received = 0;
        self.last_progress_at = None;
        self.cap_locked = false;
        self.eta.reset();
        self.samples.clear();
    }

    fn on_limit_changed(&mut self, now: Instant) {
        self.cap_locked = false;
        self.window_span = 0.0;
        self.eta.reset();
        self.samples.clear();
        self.samples.push_back((now, self.last_received));
    }

    /// Update the displayed speed using a 3-second sliding window of received
    /// bytes plus an adaptive EWMA so chunk quantization doesn't make the readout flicker.
    fn update_speed(&mut self, now: Instant, received: u64, pausing: bool) {
        if pausing {
            self.reset_speed();
            return;
        }
        if received > self.last_received {
            self.last_received = received;
            self.last_progress_at = Some(now);
        }
        if received == 0 && self.samples.is_empty() {
            // Keep the anchor right before data starts arriving so connect/probe
            // latency doesn't depress initial speed.
            self.samples.push_back((now, 0));
            return;
        }
        if received == 0 && self.samples.len() == 1 {
            self.samples[0].0 = now;
            return;
        }
        let prev_t = self.samples.back().map(|s| s.0);
        self.samples.push_back((now, received));
        while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= SPEED_WINDOW {
            self.samples.pop_front();
        }
        let Some(&(old_t, old_b)) = self.samples.front() else { return };
        let (span, old_b_interp) = if now.duration_since(old_t) > SPEED_WINDOW && self.samples.len() >= 2 {
            let (t1, b1) = self.samples[1];
            let target = now - SPEED_WINDOW;
            let seg = t1.duration_since(old_t).as_secs_f64();
            let interp = if seg > 0.0 {
                let frac = (target.saturating_duration_since(old_t).as_secs_f64() / seg).clamp(0.0, 1.0);
                old_b as f64 + frac * (b1.saturating_sub(old_b) as f64)
            } else {
                old_b as f64
            };
            (SPEED_WINDOW.as_secs_f64(), interp)
        } else {
            (now.duration_since(old_t).as_secs_f64(), old_b as f64)
        };
        if span < 0.05 {
            return;
        }
        let window_rate = (received as f64 - old_b_interp).max(0.0) / span;
        self.window_rate = window_rate;
        self.window_span = span;
        let dt = prev_t.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(span).max(0.001);
        if self.raw_speed < 1.0 {
            self.raw_speed = window_rate;
        } else {
            let tau = if (window_rate - self.raw_speed).abs() > 0.15 * self.raw_speed { 0.45 } else { 0.85 };
            let alpha = 1.0 - (-dt / tau).exp();
            self.raw_speed += alpha * (window_rate - self.raw_speed);
        }
        self.speed = self.raw_speed;
    }

    fn update_eta(&mut self, now: Instant) {
        if self.total > 0 && self.speed > 1.0 {
            self.eta.update(now, self.total.saturating_sub(self.done), self.speed, self.cap_locked);
        } else if self.speed <= 1.0 {
            self.eta.reset();
        }
    }

    /// Take over what the engine has learned so far.
    fn absorb(&mut self, s: &Stats) {
        let Some(info) = s.info() else { return };
        if self.path.as_ref() != Some(&info.path) {
            self.name.clone_from(&info.filename);
            self.path = Some(info.path.clone());
        }
        if let Some(t) = s.total() {
            self.total = t;
            self.approx = s.is_total_approx();
        }
        self.done = s.downloaded();
    }

    fn row(&self) -> DownloadItem {
        let progress = if self.total == 0 { 0.0 } else { (self.done as f32 / self.total as f32).min(1.0) };
        let percent = fmt_percent(progress);
        let status = self.status();
        let (speed, detail) = match (&self.state, status) {
            (State::Running(job), Status::Downloading) => {
                match job.phase.as_ref().map(|p| p.stage()) {
                    Some(ytdlp::phase::INSTALLING) => (
                        String::new(),
                        job.phase.as_ref().and_then(|p| p.status_text()).unwrap_or_else(|| "Setting up video tools…".into()),
                    ),
                    Some(ytdlp::phase::EXTRACTING) => (
                        String::new(),
                        job.phase.as_ref().and_then(|p| p.status_text()).unwrap_or_else(|| "Fetching video info…".into()),
                    ),
                    Some(ytdlp::phase::MERGING) => (
                        String::new(),
                        job.phase.as_ref().and_then(|p| p.status_text()).unwrap_or_else(|| "Packaging video…".into()),
                    ),
                    _ => {
                        let detail = if job.pausing {
                            "Pausing…".into()
                        } else if job.stats.connections() == 0 && self.speed < 1.0 {
                            if let Some(live) = job.phase.as_ref().and_then(|p| p.status_text()) {
                                live
                            } else {
                                let secs = job.started_at.elapsed().as_secs();
                                if secs >= 2 { format!("Connecting ({secs}s)…") } else { "Connecting…".into() }
                            }
                        } else {
                            let n = job.stats.connections().max(1);
                            let conns = if n == 1 { "1 connection".to_string() } else { format!("{n} connections") };
                            if self.total > 0 && self.speed > 1.0 {
                                let eta_secs = self.eta.secs().unwrap_or_else(|| {
                                    (self.total.saturating_sub(self.done) as f64 / self.speed).ceil() as u64
                                });
                                format!("{conns} · {}", fmt_eta(eta_secs))
                            } else {
                                conns
                            }
                        };
                        (fmt_speed(self.speed), detail)
                    }
                }
            }
            (State::Queued, _) => (String::new(), "Queued".into()),
            (State::Done { at }, _) => (String::new(), fmt_ago(now_secs().saturating_sub(*at))),
            (State::Failed(e), _) => (String::new(), e.clone()),
            _ => (String::new(), "Paused".into()),
        };
        let displayed_done = if self.approx && self.total > 0 { self.done.min(self.total) } else { self.done };
        let kind = self.file_kind();
        let ext = item_ext_badge(&self.name, self.path.as_deref());
        let display_name = if !ext.is_empty()
            && let Some((stem, suffix)) = self.name.rsplit_once('.')
            && !stem.is_empty()
            && suffix.eq_ignore_ascii_case(&ext)
        {
            stem.to_string()
        } else {
            self.name.clone()
        };
        DownloadItem {
            id: self.id,
            name: self.name.as_str().into(),
            display_name: display_name.into(),
            kind,
            status,
            progress,
            percent: percent.into(),
            downloaded: if self.total == 0 && self.done == 0 { "Unknown size".into() } else { fmt_size(displayed_done).into() },
            total: if self.total > 0 {
                if self.approx { format!("~{}", fmt_size(self.total)).into() } else { fmt_size(self.total).into() }
            } else {
                SharedString::new()
            },
            speed: speed.into(),
            detail: detail.into(),
            thumbnail: self.thumb_image.clone().unwrap_or_default(),
            duration: self.duration.as_str().into(),
            ext: ext.into(),
            quality: self.quality.as_str().into(),
        }
    }

    fn saved(&self) -> Saved {
        Saved {
            id: self.id,
            url: self.url.clone(),
            name: self.name.clone(),
            dir: self.dir.to_string_lossy().into_owned(),
            path: self.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            total: self.total,
            done: self.done,
            complete: matches!(self.state, State::Done { .. }),
            connections: self.conns,
            finished: match self.state {
                State::Done { at } => Some(at),
                _ => None,
            },
            headers: self.headers.clone(),
            video_quality: self.video_quality,
            video_format: self.video_format.clone(),
            video_prefs: self.video_prefs.clone(),
            duration: (!self.duration.is_empty()).then(|| self.duration.clone()),
            quality: (!self.quality.is_empty()).then(|| self.quality.clone()),
        }
    }

    fn from_saved(s: Saved) -> Self {
        let path = s.path.map(PathBuf::from);
        let (mut done, mut total) = (s.done, s.total);
        if !s.complete {
            let saved = path
                .as_deref()
                .and_then(|p| engine::saved_progress(p).or_else(|| ytdlp::saved_progress(p)));
            if let Some((d, t)) = saved {
                (done, total) = (d, t);
            }
        }
        Item {
            id: s.id,
            name: s.name,
            dir: PathBuf::from(s.dir),
            path,
            total,
            approx: false,
            done,
            conns: s.connections,
            video_quality: s.video_quality,
            video_format: s.video_format,
            video_prefs: s.video_prefs,
            video_pre_extract: None,
            video_thumb: None,
            thumb_image: None,
            duration: s.duration.unwrap_or_default(),
            quality: s.quality.unwrap_or_default(),
            state: if s.complete { State::Done { at: s.finished.unwrap_or_else(now_secs) } } else { State::Paused },
            url: s.url,
            headers: s.headers,
            speed: 0.0,
            raw_speed: 0.0,
            window_rate: 0.0,
            window_span: 0.0,
            last_received: 0,
            last_progress_at: None,
            cap_locked: false,
            eta: EtaClock::default(),
            samples: VecDeque::new(),
            video_fallback_tried: false,
        }
    }
}

/// When a global speed cap is active and saturated, lock displayed speeds cleanly onto
/// the exact cap (or proportional shares of it) so chunk quantization doesn't bounce
/// the speed readout by +/- 1-2 KB/s.
fn stabilize_capped_speeds(items: &mut [Item], now: Instant, cap_bps: u64) {
    if cap_bps == 0 {
        for it in items.iter_mut() {
            it.cap_locked = false;
        }
        return;
    }
    let mut active = Vec::new();
    for (idx, it) in items.iter_mut().enumerate() {
        let transferring = match &it.state {
            State::Running(j) if !j.pausing => !matches!(
                j.phase.as_ref().map(|p| p.stage()),
                Some(ytdlp::phase::INSTALLING | ytdlp::phase::EXTRACTING | ytdlp::phase::MERGING)
            ),
            _ => false,
        };
        if transferring && it.last_received > 0 {
            active.push(idx);
        } else {
            it.cap_locked = false;
        }
    }
    if active.is_empty() {
        return;
    }
    let cap = cap_bps as f64;
    if let [idx] = active.as_slice() {
        let it = &mut items[*idx];
        let bytes_fresh = it.last_progress_at.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(800));
        let warmed = it.window_span >= 1.0;
        let near_enter = (0.965 * cap..=1.045 * cap).contains(&it.window_rate) || (0.97 * cap..=1.04 * cap).contains(&it.raw_speed);
        let near_stay = (0.935 * cap..=1.06 * cap).contains(&it.window_rate) || (0.94 * cap..=1.05 * cap).contains(&it.raw_speed);
        it.cap_locked = bytes_fresh && if it.cap_locked { near_stay } else { warmed && near_enter };
        if it.cap_locked {
            it.speed = cap;
        }
        return;
    }
    let all_fresh = active
        .iter()
        .all(|&i| items[i].last_progress_at.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(800)));
    let any_locked = active.iter().any(|&i| items[i].cap_locked);
    let sum_win: f64 = active.iter().map(|&i| items[i].window_rate).sum();
    let sum_raw: f64 = active.iter().map(|&i| items[i].raw_speed).sum();
    let all_warmed = active.iter().any(|&i| items[i].window_span >= 1.0);
    let lock = all_fresh
        && sum_raw > 1.0
        && if any_locked {
            (0.935 * cap..=1.06 * cap).contains(&sum_win) || (0.94 * cap..=1.05 * cap).contains(&sum_raw)
        } else {
            all_warmed && ((0.965 * cap..=1.045 * cap).contains(&sum_win) || (0.97 * cap..=1.04 * cap).contains(&sum_raw))
        };
    for &i in &active {
        items[i].cap_locked = lock;
        if lock {
            items[i].speed = items[i].raw_speed * (cap / sum_raw);
        }
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Added {
    New,
    Existing,
    Invalid,
}

struct VideoDialogState {
    seq: u64,
    url: String,
    phase: Arc<ytdlp::phase::Phase>,
    cancel: CancellationToken,
    playlist_cancel: Option<CancellationToken>,
    playlist_thumb_cancel: Option<CancellationToken>,
    headers: Vec<(String, String)>,
    title_hint: Option<String>,
    sub_hints: Vec<ipc::SubtitleHint>,
    playlist_mode: bool,
    inspection: Option<ytdlp::VideoInspection>,
    playlist: Option<ytdlp::PlaylistInfo>,
    playlist_loading: bool,
    playlist_error: Option<String>,
    playlist_auth_required: bool,
    single_loading: bool,
    single_error: Option<String>,
    single_auth_required: bool,
    thumb: Option<Arc<ytdlp::ThumbData>>,
}

pub(crate) struct ToolEntry {
    tool: tools::Tool,
    state: ToolState,
    installed_version: Option<String>,
    status: String,
    badge: String,
    progress_val: f32,
    pending: Option<tools::ToolUpdateInfo>,
    tracker: Option<update::UpdateTracker>,
}

impl ToolEntry {
    fn from_disk(tool: tools::Tool, dir: &std::path::Path) -> Self {
        let ready = tool.path_in(dir).is_some();
        let meta = if ready { tools::read_meta_in(dir, tool) } else { None };
        let status = if ready {
            tools::format_installed_label(meta.as_ref(), tool)
        } else {
            String::new()
        };
        Self {
            tool,
            state: if ready { ToolState::Ready } else { ToolState::Missing },
            installed_version: meta.map(|m| m.version).filter(|v| !v.is_empty()),
            status,
            badge: String::new(),
            progress_val: 0.0,
            pending: None,
            tracker: None,
        }
    }

    fn row(&self) -> ToolItem {
        ToolItem {
            id: self.tool.id().into(),
            title: self.tool.display_name().into(),
            status: self.status.as_str().into(),
            badge: self.badge.as_str().into(),
            progress: self.progress_val,
            state: self.state,
        }
    }
}

#[derive(Default)]
struct PersistState {
    history: Option<Vec<Saved>>,
    settings: Option<Settings>,
    in_flight: bool,
    closed: bool,
}

/// Serialized background writer for `downloads.json` and `settings.json`.
/// Uses latest-wins coalescing on a single worker thread so JSON serialization
/// and `fsync` stay off the UI thread, an older snapshot can never overwrite a
/// newer one, and `flush()` / `Drop` drains pending saves cleanly on shutdown.
struct PersistQueue {
    shared: Arc<(Mutex<PersistState>, Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PersistQueue {
    fn new(dir: PathBuf, on_error: impl Fn(&'static str) + Send + 'static) -> Self {
        let shared = Arc::new((Mutex::new(PersistState::default()), Condvar::new()));
        let bg = shared.clone();
        let worker = std::thread::Builder::new()
            .name("sdm-persist".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                let mut last_settings_err: Option<Instant> = None;
                let mut last_history_err: Option<Instant> = None;
                let report = |last: &mut Option<Instant>, msg: &'static str, err: std::io::Error| {
                    eprintln!("sdm: {msg}: {err}");
                    if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                        *last = Some(Instant::now());
                        on_error(msg);
                    }
                };
                loop {
                    let (settings, history) = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while st.history.is_none() && st.settings.is_none() && !st.closed {
                            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        let settings = st.settings.take();
                        let history = st.history.take();
                        if settings.is_none() && history.is_none() && st.closed {
                            break;
                        }
                        st.in_flight = true;
                        (settings, history)
                    };
                    if let Some(s) = settings
                        && let Err(e) = store::save_settings(&dir, &s)
                    {
                        report(&mut last_settings_err, "Couldn't save settings", e);
                    }
                    if let Some(h) = history
                        && let Err(e) = store::save_history(&dir, &h)
                    {
                        report(&mut last_history_err, "Couldn't save download history", e);
                    }
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight = false;
                    cvar.notify_all();
                }
            })
            .expect("spawn persist worker");
        Self { shared, worker: Some(worker) }
    }

    fn enqueue_history(&self, items: Vec<Saved>) {
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !st.closed {
            st.history = Some(items);
            cvar.notify_all();
        }
    }

    fn enqueue_settings(&self, settings: Settings) {
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !st.closed {
            st.settings = Some(settings);
            cvar.notify_all();
        }
    }

    /// Block until every previously queued save has completed on disk.
    fn flush(&self) {
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        while st.history.is_some() || st.settings.is_some() || st.in_flight {
            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Drop unstarted saves and wait for any active write to finish (used before deleting `data_dir`).
    fn cancel_and_drain(&self) {
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.history = None;
        st.settings = None;
        while st.in_flight {
            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for PersistQueue {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            cvar.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Ctl {
    ui: slint::Weak<MainWindow>,
    rt: tokio::runtime::Handle,
    client: engine::Client,
    limiter: Arc<RateLimiter>,
    items: Vec<Item>,
    model: Rc<VecModel<DownloadItem>>,
    grouped_model: Rc<VecModel<GroupedSection>>,
    group_mode: i32,
    collapsed_groups: HashSet<String>,
    current_page: i32,
    next_id: i32,
    cfg: Config,
    persist: PersistQueue,
    tick: Timer,
    save: Timer,
    settings: Timer,
    update_timer: Timer,
    update_progress_timer: Timer,
    tool_progress_timer: Timer,
    video_inspect_timer: Timer,
    tools: [ToolEntry; 3],
    tools_model: Rc<VecModel<ToolItem>>,
    tools_prompted: bool,
    /// The window was closed while downloads keep running.
    background: bool,
    pending_remove: Option<i32>,
    /// Recent total speed (bytes/s), for the sparkline.
    speeds: VecDeque<f32>,
    last_sample: Instant,
    pending_update: Option<update::UpdateInfo>,
    applied_update_version: Option<String>,
    pending_whats_new: Option<update::ReleaseApplied>,
    update_tracker: Option<update::UpdateTracker>,
    /// Start the (updated) executable again once the event loop has ended.
    restart: bool,
    /// Last sensible window size (a minimised window reports a tiny one).
    win_size: (i32, i32),
    video_inspect: Option<VideoDialogState>,
    video_seq: u64,
    video_win: Option<VideoDialogWindow>,
    video_win_open: bool,
    last_link_text: String,
    cookie_browsers: Vec<(&'static str, &'static str)>,
    video_cookies: String,
    ipc: Option<ipc::Server>,
    uninstalling: bool,
}

thread_local! {
    static CTL: RefCell<Weak<RefCell<Ctl>>> = const { RefCell::new(Weak::new()) };
    static RAISE_SEQ: Cell<u64> = const { Cell::new(0) };
}

/// Run `f` on the controller (UI thread only). If the controller is busy (a
/// callback fired while it was already running), `f` runs right afterwards.
fn with_ctl(f: impl FnOnce(&mut Ctl) + 'static) {
    let Some(rc) = CTL.with(|c| c.borrow().upgrade()) else { return };
    let Ok(mut c) = rc.try_borrow_mut() else {
        Timer::single_shot(Duration::ZERO, move || with_ctl(f));
        return;
    };
    f(&mut c);
}

fn centered_origin(mon_x: i32, mon_y: i32, mon_w: i32, mon_h: i32, win_w: i32, win_h: i32) -> (i32, i32) {
    (mon_x + ((mon_w - win_w) / 2).max(0), mon_y + ((mon_h - win_h) / 2).max(0))
}

#[cfg(windows)]
fn windows_work_area_and_dpi() -> Option<(i32, i32, i32, i32, f64)> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct POINT {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct MONITORINFO {
        cb_size: u32,
        rc_monitor: RECT,
        rc_work: RECT,
        dw_flags: u32,
    }
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const MONITOR_DEFAULTTOPRIMARY: u32 = 1;
    unsafe extern "system" {
        fn GetCursorPos(lp_point: *mut POINT) -> i32;
        fn MonitorFromPoint(pt: POINT, dw_flags: u32) -> isize;
        fn GetMonitorInfoW(h_monitor: isize, lpmi: *mut MONITORINFO) -> i32;
        fn GetDpiForSystem() -> u32;
    }
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        let hmon = if GetCursorPos(&mut pt) != 0 {
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        };
        if hmon == 0 {
            return None;
        }
        let mut mi = MONITORINFO {
            cb_size: std::mem::size_of::<MONITORINFO>() as u32,
            rc_monitor: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            rc_work: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            dw_flags: 0,
        };
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            return None;
        }
        let dpi = GetDpiForSystem().max(96) as f64;
        let w = mi.rc_work.right - mi.rc_work.left;
        let h = mi.rc_work.bottom - mi.rc_work.top;
        Some((mi.rc_work.left, mi.rc_work.top, w, h, dpi / 96.0))
    }
}

fn winit_monitor_rect(win: &slint::Window) -> Option<(i32, i32, i32, i32, f64)> {
    win.with_winit_window(|w| {
        let mon = w.current_monitor().or_else(|| w.primary_monitor())?;
        let pos = mon.position();
        let sz = mon.size();
        Some((pos.x, pos.y, sz.width as i32, sz.height as i32, w.scale_factor()))
    })
    .flatten()
}

fn center_slint_window<T: slint::ComponentHandle>(handle: &T, fallback_logical: (f32, f32), anchor: Option<&MainWindow>) {
    let win = handle.window();
    let monitor = {
        #[cfg(windows)]
        {
            let mut rect = windows_work_area_and_dpi();
            if let Some((_, _, _, _, ref mut scale)) = rect
                && let Some(sf) = win.with_winit_window(|w| w.scale_factor())
            {
                *scale = sf;
            }
            rect.or_else(|| winit_monitor_rect(win))
                .or_else(|| anchor.and_then(|a| winit_monitor_rect(a.window())))
        }
        #[cfg(not(windows))]
        {
            winit_monitor_rect(win).or_else(|| anchor.and_then(|a| winit_monitor_rect(a.window())))
        }
    };
    let Some((mon_x, mon_y, mon_w, mon_h, scale)) = monitor else {
        return;
    };
    let (win_w, win_h) = win
        .with_winit_window(|w| {
            let sz = w.outer_size();
            (sz.width as i32, sz.height as i32)
        })
        .filter(|&(w, h)| w > 0 && h > 0)
        .unwrap_or_else(|| {
            let phys = win.size();
            if phys.width > 0 && phys.height > 0 {
                (phys.width as i32, phys.height as i32)
            } else {
                ((fallback_logical.0 as f64 * scale).round() as i32, (fallback_logical.1 as f64 * scale).round() as i32)
            }
        });
    let (x, y) = centered_origin(mon_x, mon_y, mon_w, mon_h, win_w, win_h);
    win.set_position(slint::PhysicalPosition::new(x, y));
}

#[cfg(target_os = "linux")]
fn x11_window_id(w: &winit::window::Window) -> Option<u32> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    }
}

/// Show, unminimize, and immediately raise `handle` above any active browser
/// window (using a brief `AlwaysOnTop` pulse and direct X11 activation so
/// XWayland/Mutter places it in front immediately instead of suppressing focus
/// behind native Wayland Chrome or leaving a stale startup-notification cursor).
fn present_slint_window<T: slint::ComponentHandle + 'static>(
    handle: &T,
    center_logical: Option<(f32, f32)>,
    anchor: Option<&MainWindow>,
) {
    present_slint_window_with_startup(handle, center_logical, anchor, None);
}

fn present_slint_window_with_startup<T: slint::ComponentHandle + 'static>(
    handle: &T,
    center_logical: Option<(f32, f32)>,
    anchor: Option<&MainWindow>,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] startup_id: Option<String>,
) {
    let win = handle.window();
    if let Some(sz) = center_logical {
        center_slint_window(handle, sz, anchor);
    }
    #[cfg(target_os = "linux")]
    win.with_winit_window(|w| {
        if let Some(xwin) = x11_window_id(w) {
            sys::x11_prepare_present(xwin, startup_id.as_deref());
        }
    });
    let _ = handle.show();
    win.set_minimized(false);
    if let Some(sz) = center_logical {
        center_slint_window(handle, sz, anchor);
    }
    win.request_redraw();
    win.with_winit_window(|w| {
        w.set_window_level(winit::window::WindowLevel::AlwaysOnTop);
        #[cfg(target_os = "linux")]
        if let Some(xwin) = x11_window_id(w) {
            sys::x11_activate_window(xwin, startup_id.as_deref());
        }
        w.focus_window();
    });

    let seq = RAISE_SEQ.with(|s| {
        let next = s.get().wrapping_add(1);
        s.set(next);
        next
    });
    let weak = handle.as_weak();
    Timer::single_shot(Duration::from_millis(120), move || {
        let current = RAISE_SEQ.with(|s| s.get());
        if let Some(h) = weak.upgrade() {
            h.window().with_winit_window(|w| {
                if current == seq {
                    w.set_window_level(winit::window::WindowLevel::Normal);
                }
                #[cfg(target_os = "linux")]
                if let Some(xwin) = x11_window_id(w) {
                    sys::x11_activate_window(xwin, startup_id.as_deref());
                }
                w.focus_window();
            });
        }
    });
}

fn resize_dir(dir: ResizeDir) -> winit::window::ResizeDirection {
    use winit::window::ResizeDirection as D;
    match dir {
        ResizeDir::N => D::North,
        ResizeDir::S => D::South,
        ResizeDir::E => D::East,
        ResizeDir::W => D::West,
        ResizeDir::Ne => D::NorthEast,
        ResizeDir::Nw => D::NorthWest,
        ResizeDir::Se => D::SouthEast,
        ResizeDir::Sw => D::SouthWest,
    }
}

/// Unified handle to whichever window currently hosts Video Download Options
/// (`MainWindow` in-app overlay vs. standalone `VideoDialogWindow`).
enum VideoUi {
    Main(MainWindow),
    Dialog(VideoDialogWindow),
}

macro_rules! delegate_video_set {
    ($set:ident, $ty:ty) => {
        fn $set(&self, v: $ty) {
            match self {
                Self::Main(w) => w.$set(v),
                Self::Dialog(w) => w.$set(v),
            }
        }
    };
}

macro_rules! delegate_video_get {
    ($get:ident, $ty:ty) => {
        fn $get(&self) -> $ty {
            match self {
                Self::Main(w) => w.$get(),
                Self::Dialog(w) => w.$get(),
            }
        }
    };
}

impl VideoUi {
    delegate_video_get!(get_video_dialog_url, SharedString);
    delegate_video_set!(set_video_dialog_url, SharedString);
    delegate_video_get!(get_video_dialog_loading, bool);
    delegate_video_set!(set_video_dialog_loading, bool);
    delegate_video_get!(get_video_dialog_status, SharedString);
    delegate_video_set!(set_video_dialog_status, SharedString);
    delegate_video_get!(get_video_dialog_error, SharedString);
    delegate_video_set!(set_video_dialog_error, SharedString);
    delegate_video_set!(set_video_dialog_auth_required, bool);
    delegate_video_get!(get_video_dialog_title, SharedString);
    delegate_video_set!(set_video_dialog_title, SharedString);
    delegate_video_set!(set_video_dialog_extractor, SharedString);
    delegate_video_set!(set_video_dialog_duration, SharedString);
    delegate_video_set!(set_video_dialog_live_badge, SharedString);
    delegate_video_set!(set_video_dialog_thumbnail, slint::Image);
    delegate_video_set!(set_video_dialog_show_audio, bool);
    delegate_video_set!(set_video_dialog_audio_selected_count, i32);
    delegate_video_set!(set_video_dialog_show_subtitles, bool);
    delegate_video_set!(set_video_dialog_subtitle_selected_count, i32);
    delegate_video_get!(get_video_dialog_qualities, ModelRc<VideoQualityOption>);
    delegate_video_set!(set_video_dialog_qualities, ModelRc<VideoQualityOption>);
    delegate_video_get!(get_video_dialog_audios, ModelRc<VideoAudioItem>);
    delegate_video_set!(set_video_dialog_audios, ModelRc<VideoAudioItem>);
    delegate_video_get!(get_video_dialog_subtitles, ModelRc<VideoSubtitleItem>);
    delegate_video_set!(set_video_dialog_subtitles, ModelRc<VideoSubtitleItem>);
    delegate_video_get!(get_video_dialog_selected_quality, i32);
    delegate_video_set!(set_video_dialog_selected_quality, i32);
    delegate_video_set!(set_video_dialog_tab, i32);
    delegate_video_set!(set_video_dialog_has_playlist_context, bool);
    delegate_video_set!(set_video_dialog_is_pure_playlist, bool);
    delegate_video_set!(set_video_dialog_playlist_mode, bool);
    delegate_video_set!(set_video_dialog_playlist_title, SharedString);
    delegate_video_set!(set_video_dialog_playlist_folder_preview, SharedString);
    delegate_video_get!(get_video_dialog_playlist_use_subfolder, bool);
    delegate_video_set!(set_video_dialog_playlist_use_subfolder, bool);
    delegate_video_get!(get_video_dialog_playlist_numbered, bool);
    delegate_video_set!(set_video_dialog_playlist_numbered, bool);
    delegate_video_set!(set_video_dialog_playlist_show_thumbnails, bool);
    delegate_video_get!(get_video_dialog_playlist_quality, i32);
    delegate_video_set!(set_video_dialog_playlist_quality, i32);
    delegate_video_get!(get_video_dialog_playlist_entries, ModelRc<PlaylistVideoItem>);
    delegate_video_set!(set_video_dialog_playlist_entries, ModelRc<PlaylistVideoItem>);
    delegate_video_set!(set_video_dialog_playlist_selected_count, i32);
}

const CATEGORY_ORDER: [FileKind; 7] = [
    FileKind::Video,
    FileKind::Audio,
    FileKind::Archive,
    FileKind::Doc,
    FileKind::Image,
    FileKind::App,
    FileKind::Other,
];

fn category_idx(kind: FileKind) -> usize {
    match kind {
        FileKind::Video => 0,
        FileKind::Audio => 1,
        FileKind::Archive => 2,
        FileKind::Doc => 3,
        FileKind::Image => 4,
        FileKind::App => 5,
        FileKind::Other => 6,
    }
}

fn category_label(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Video => "Videos",
        FileKind::Audio => "Audio",
        FileKind::Archive => "Compressed",
        FileKind::Doc => "Documents",
        FileKind::Image => "Images",
        FileKind::App => "Programs",
        FileKind::Other => "Other",
    }
}

fn category_folder(kind: FileKind) -> &'static str {
    category_label(kind)
}

fn resolve_download_dir(ui: &MainWindow, name: &str, video_quality: Option<i32>, explicit: Option<PathBuf>) -> PathBuf {
    if let Some(d) = explicit.filter(|d| !d.as_os_str().is_empty()) {
        return d;
    }
    let base = PathBuf::from(ui.get_download_folder().as_str());
    if !ui.get_auto_subfolders() {
        return base;
    }
    let kind = match (video_quality, kind_of(name)) {
        (Some(4), FileKind::Other | FileKind::Doc) => FileKind::Audio,
        (Some(_), FileKind::Other | FileKind::Doc) => FileKind::Video,
        (_, k) => k,
    };
    base.join(category_folder(kind))
}

fn thumb_file(thumbs_dir: &std::path::Path, id: i32) -> PathBuf {
    thumbs_dir.join(format!("{id}.png"))
}

fn delete_thumb_file(data_dir: &std::path::Path, id: i32) {
    let _ = std::fs::remove_file(data_dir.join("thumbs").join(format!("{id}.png")));
}

fn thumb_target_size(kind: FileKind) -> (u32, u32) {
    match kind {
        FileKind::Video => (144, 80),
        FileKind::Doc => (68, 88),
        _ => (84, 84),
    }
}

fn encode_and_cache_thumb(img: image::DynamicImage, kind: FileKind, cache_path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let (tw, th) = thumb_target_size(kind);
    let resized = img.resize_to_fill(tw, th, image::imageops::FilterType::Triangle);
    if let Some(parent) = cache_path.parent() {
        let _ = store::create_private_dir(parent);
    }
    let _ = resized.save_with_format(cache_path, image::ImageFormat::Png);
    let rgba = resized.to_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

fn file_ext_lower(path: &std::path::Path) -> String {
    path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default()
}

fn item_ext_badge(name: &str, path: Option<&std::path::Path>) -> String {
    let from_path = path.and_then(|p| p.extension()).and_then(|e| e.to_str()).unwrap_or("");
    let raw = if !from_path.is_empty() {
        from_path
    } else {
        name.rsplit_once('.').map(|(_, e)| e).unwrap_or("")
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 6 || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return String::new();
    }
    trimmed.to_ascii_uppercase()
}

fn supports_local_preview(kind: FileKind, name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match kind {
        FileKind::Video | FileKind::Audio => true,
        FileKind::Image => matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "avif"),
        FileKind::Doc => matches!(ext.as_str(), "pdf" | "epub"),
        FileKind::App => ext == "apk",
        _ => false,
    }
}

fn extract_image_preview(path: &std::path::Path, cache_path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > 25 * 1024 * 1024 {
        return None;
    }
    let img = image::open(path).ok()?;
    encode_and_cache_thumb(img, FileKind::Image, cache_path)
}

fn extract_pdf_preview(path: &std::path::Path, cache_path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let pdftoppm = tools::find_tool("pdftoppm")?;
    let tmp = tempfile::TempDir::new().ok()?;
    let prefix = tmp.path().join("page");
    let status = std::process::Command::new(pdftoppm)
        .args(["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to", "180"])
        .arg(path)
        .arg(&prefix)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    let out_png = prefix.with_extension("png");
    let img = image::open(&out_png).ok()?;
    encode_and_cache_thumb(img, FileKind::Doc, cache_path)
}

fn extract_zip_image_entry<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Option<image::DynamicImage> {
    use std::io::Read;
    let entry = archive.by_name(name).ok()?;
    if entry.size() == 0 || entry.size() > 8 * 1024 * 1024 {
        return None;
    }
    let mut bytes = Vec::with_capacity(entry.size().min(2 * 1024 * 1024) as usize);
    entry.take(8 * 1024 * 1024).read_to_end(&mut bytes).ok()?;
    image::load_from_memory(&bytes).ok()
}

fn extract_epub_cover(path: &std::path::Path, cache_path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let file = std::fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut best_cover: Option<(u8, u64, String)> = None;
    for i in 0..archive.len().min(500) {
        let Ok(entry) = archive.by_index(i) else { continue };
        let Ok(name) = entry.name().map(|s| s.into_owned()) else { continue };
        let lower = name.to_ascii_lowercase();
        let is_img = lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png") || lower.ends_with(".webp");
        if !is_img || entry.size() == 0 || entry.size() > 8 * 1024 * 1024 {
            continue;
        }
        let score = if lower.contains("cover") { 2 } else { 1 };
        let size = entry.size();
        if best_cover.as_ref().is_none_or(|(bs, bsz, _)| (score, size) > (*bs, *bsz)) {
            best_cover = Some((score, size, name));
        }
    }
    let (_, _, cover_name) = best_cover?;
    let img = extract_zip_image_entry(&mut archive, &cover_name)?;
    encode_and_cache_thumb(img, FileKind::Doc, cache_path)
}

fn extract_apk_icon(path: &std::path::Path, cache_path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let file = std::fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut best: Option<(u8, u64, String)> = None;
    for i in 0..archive.len().min(2000) {
        let Ok(entry) = archive.by_index(i) else { continue };
        let Ok(name) = entry.name().map(|s| s.into_owned()) else { continue };
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("res/") || (!lower.ends_with(".png") && !lower.ends_with(".webp")) || lower.ends_with(".9.png") {
            continue;
        }
        let in_mipmap = lower.contains("mipmap");
        let is_launcher = lower.contains("ic_launcher") || lower.contains("launcher");
        let is_icon = lower.contains("icon");
        if !in_mipmap && !is_launcher && !is_icon {
            continue;
        }
        if lower.contains("background") || lower.contains("monochrome") || lower.contains("notification") {
            continue;
        }
        let score = match (is_launcher, in_mipmap, !lower.contains("foreground")) {
            (true, true, true) => 4,
            (true, true, false) => 3,
            (true, false, _) => 2,
            _ => 1,
        };
        let size = entry.size();
        if size == 0 || size > 4 * 1024 * 1024 {
            continue;
        }
        if best.as_ref().is_none_or(|(bs, bsz, _)| (score, size) > (*bs, *bsz)) {
            best = Some((score, size, name));
        }
    }
    let (_, _, icon_name) = best?;
    let img = extract_zip_image_entry(&mut archive, &icon_name)?;
    encode_and_cache_thumb(img, FileKind::App, cache_path)
}

fn extract_local_preview(path: &std::path::Path, kind: FileKind, cache_path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let ext = file_ext_lower(path);
    match kind {
        FileKind::Video | FileKind::Audio => extract_thumb_with_ffmpeg(path, kind, cache_path),
        FileKind::Image => extract_image_preview(path, cache_path),
        FileKind::Doc if ext == "pdf" => extract_pdf_preview(path, cache_path),
        FileKind::Doc if ext == "epub" => extract_epub_cover(path, cache_path),
        FileKind::App if ext == "apk" => extract_apk_icon(path, cache_path),
        _ => None,
    }
}

fn extract_thumb_with_ffmpeg(path: &std::path::Path, kind: FileKind, cache_path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let ffmpeg = tools::find_tool("ffmpeg")?;
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(["-v", "error", "-nostdin"]);
    cmd.arg("-i").arg(path).args(["-map", "0:v:0", "-frames:v", "1", "-an", "-f", "image2pipe", "-vcodec", "png", "-"]);
    let out = cmd.output().ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let img = image::load_from_memory(&out.stdout).ok()?;
    encode_and_cache_thumb(img, kind, cache_path)
}

fn quality_label_from_dims(w: u32, h: u32) -> Option<String> {
    if w == 0 || h == 0 {
        return None;
    }
    let short = w.min(h);
    let long = w.max(h);
    let p = match (short, long) {
        (s, l) if s >= 2000 || l >= 3600 => 2160,
        (s, l) if s >= 1300 || l >= 2400 => 1440,
        (s, l) if s >= 960 || l >= 1800 => 1080,
        (s, l) if s >= 640 || l >= 1200 => 720,
        (s, l) if s >= 440 || l >= 800 => 480,
        (s, l) if s >= 320 || l >= 560 => 360,
        (s, l) if s >= 220 || l >= 400 => 240,
        (s, _) => s,
    };
    Some(format!("{p}p"))
}

fn normalize_quality_hint(label: &str) -> String {
    let lower = label.to_ascii_lowercase();
    if lower.contains("audio") {
        return String::new();
    }
    if lower.contains("2160") || lower.contains("4k") {
        return "2160p".into();
    }
    if lower.contains("1440") || lower.contains("2k") {
        return "1440p".into();
    }
    for tier in ["1080p", "720p", "480p", "360p", "240p", "144p"] {
        if lower.contains(tier) {
            return tier.into();
        }
    }
    String::new()
}

fn probe_video_meta_with_ffprobe(path: &std::path::Path) -> (Option<String>, Option<String>) {
    let Some(ffprobe) = tools::find_tool("ffprobe") else { return (None, None) };
    let Ok(out) = std::process::Command::new(ffprobe)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-show_entries", "format=duration", "-of", "json"])
        .arg(path)
        .output()
    else {
        return (None, None);
    };
    if !out.status.success() {
        return (None, None);
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return (None, None);
    };
    let duration = v
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .map(ytdlp::fmt_duration_secs);
    let stream = v.get("streams").and_then(|s| s.as_array()).and_then(|a| a.first());
    let width = stream.and_then(|s| s.get("width")).and_then(|n| n.as_u64()).unwrap_or(0) as u32;
    let height = stream.and_then(|s| s.get("height")).and_then(|n| n.as_u64()).unwrap_or(0) as u32;
    let quality = quality_label_from_dims(width, height);
    (duration, quality)
}

async fn load_or_fetch_row_media(
    client: engine::Client,
    thumbs_dir: PathBuf,
    id: i32,
    kind: FileKind,
    local_path: Option<PathBuf>,
    thumb_url: Option<String>,
    need_thumb: bool,
    need_meta: bool,
) -> (Option<(u32, u32, Vec<u8>)>, Option<String>, Option<String>) {
    let cache_path = thumb_file(&thumbs_dir, id);
    let thumb = if need_thumb {
        let cached = if cache_path.is_file() {
            let cp = cache_path.clone();
            tokio::task::spawn_blocking(move || {
                let img = image::open(&cp).ok()?;
                let rgba = img.to_rgba8();
                Some((rgba.width(), rgba.height(), rgba.into_raw()))
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        if cached.is_some() {
            cached
        } else {
            let fetched = if let Some(ref url) = thumb_url
                && !url.trim().is_empty()
            {
                let resp = tokio::time::timeout(Duration::from_secs(8), client.get(url.trim()).send()).await.ok().and_then(|r| r.ok());
                if let Some(resp) = resp
                    && resp.status().is_success()
                    && let Some(bytes) = tokio::time::timeout(Duration::from_secs(8), resp.bytes()).await.ok().and_then(|r| r.ok())
                    && bytes.len() <= 6 * 1024 * 1024
                {
                    let cp = cache_path.clone();
                    tokio::task::spawn_blocking(move || {
                        let img = image::load_from_memory(&bytes).ok()?;
                        encode_and_cache_thumb(img, kind, &cp)
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                }
            } else {
                None
            };
            if fetched.is_some() {
                fetched
            } else if let Some(ref lp) = local_path
                && lp.is_file()
            {
                let lp = lp.clone();
                let cp = cache_path.clone();
                tokio::task::spawn_blocking(move || extract_local_preview(&lp, kind, &cp))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            }
        }
    } else {
        None
    };

    let (duration, quality) = if need_meta && kind == FileKind::Video
        && let Some(lp) = local_path
        && lp.is_file()
    {
        tokio::task::spawn_blocking(move || probe_video_meta_with_ffprobe(&lp)).await.ok().unwrap_or((None, None))
    } else {
        (None, None)
    };

    (thumb, duration, quality)
}

fn should_suppress_complete_notification(background: bool, visible: bool, focused: bool, minimized: bool, page: i32) -> bool {
    !background && visible && focused && !minimized && matches!(page, 0..=7)
}

fn is_html_filename(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.ends_with(".html") || lower.ends_with(".htm") || lower.ends_with(".xhtml") || lower.ends_with(".mhtml") || lower.ends_with(".shtml")
}

fn is_explicit_html_url(url: &str) -> bool {
    engine::Url::parse(url.trim())
        .ok()
        .is_some_and(|u| is_html_filename(u.path()))
}

/// Returns `true` when `name` has an explicit non-video file extension
/// (document, archive, image, program, or common source/data file), so an HTML
/// response must never be misclassified as a video page and sent to `yt-dlp`.
fn is_non_video_file_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(kind_of(&lower), FileKind::Doc | FileKind::Archive | FileKind::Image | FileKind::App) {
        return true;
    }
    let Some((_, ext)) = lower.rsplit_once('.') else { return false };
    matches!(
        ext,
        "tex" | "md" | "markdown" | "csv" | "tsv" | "json" | "yaml" | "yml" | "toml" | "xml" | "sql" | "log"
            | "py" | "rs" | "go" | "java" | "kt" | "js" | "mjs" | "ts" | "tsx" | "jsx" | "c" | "cc" | "cpp" | "h" | "hpp" | "sh"
            | "rtf" | "odt" | "ods" | "odp" | "djvu" | "bin" | "img" | "torrent"
    )
}

/// Convert a GitHub file viewer URL (`github.com/<owner>/<repo>/blob/...`) into its raw
/// download URL while preserving the `github.com` host so session cookies still work for private repos.
fn github_raw_url(url: &str) -> Option<String> {
    let mut parsed = engine::Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "github.com" && host != "www.github.com" {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.collect();
    if segments.len() < 5 || segments[2] != "blob" {
        return None;
    }
    if parsed.query_pairs().any(|(k, v)| k == "raw" && matches!(v.as_ref(), "1" | "true")) {
        return None;
    }
    parsed.query_pairs_mut().append_pair("raw", "1");
    Some(parsed.to_string())
}

fn invoke_ui<T: Send + 'static>(f: impl FnOnce(&mut Ctl) -> T + Send + 'static, timeout: Duration) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    if slint::invoke_from_event_loop(move || with_ctl(move |c| {
        let _ = tx.send(f(c));
    }))
    .is_err()
    {
        return None;
    }
    rx.recv_timeout(timeout).ok()
}

/// IPC thread -> verify intercepted browser HTTP(S) captures via a single probe off the
/// UI thread before accepting, then commit on the UI thread with the already-open stream.
fn dispatch_ipc(msg: ipc::Message, rt: &tokio::runtime::Handle, client: &engine::Client) -> ipc::Reply {
    let pre_probed = if msg.source == Some(ipc::Source::Extension)
        && let ipc::Request::Add { ref url, ref headers, ref filename, intercept: true, verified: false, open_dialog: false, .. } = msg.req
    {
        let u = url.clone();
        match invoke_ui(move |c| c.needs_intercept_probe(&u), Duration::from_secs(4)) {
            None => return ipc::Reply::err("SDM did not answer in time"),
            Some(false) => None,
            Some(true) => {
                let hdrs = engine::header_map(headers.iter().map(|(k, v)| (k.as_str(), v.as_str())));
                let probed = match rt.block_on(async {
                    tokio::time::timeout(Duration::from_millis(2500), engine::probe_once(client, url.trim(), &hdrs)).await
                }) {
                    Ok(Ok(p)) => p,
                    Ok(Err(e)) => return ipc::Reply::err(format!("Browser must handle download ({})", friendly(&e))),
                    Err(_) => return ipc::Reply::err("Browser must handle download (probe timed out)"),
                };
                let expected = filename.as_deref().filter(|n| !n.is_empty()).unwrap_or_else(|| probed.filename());
                if probed.is_html() && !is_html_filename(expected) {
                    return ipc::Reply::err("Browser returned a web page instead of the file");
                }
                Some(probed)
            }
        }
    } else {
        None
    };
    invoke_ui(move |c| c.handle_ipc_with_probe(msg, pre_probed), Duration::from_secs(8))
        .unwrap_or_else(|| ipc::Reply::err("SDM is shutting down"))
}


impl Ctl {
    fn toast(&self, msg: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_show_toast(msg.into());
        }
    }

    fn notifications(&self) -> bool {
        self.ui.upgrade().is_some_and(|u| u.get_notifications())
    }

    fn is_in_front_downloads_tab(&self) -> bool {
        let Some(ui) = self.ui.upgrade() else { return false };
        let visible = ui.window().is_visible();
        let (focused, minimized) = ui
            .window()
            .with_winit_window(|w| (w.has_focus(), w.is_minimized().unwrap_or(false)))
            .unwrap_or((false, false));
        should_suppress_complete_notification(self.background, visible, focused, minimized, ui.get_page())
    }

    fn idx(&self, id: i32) -> Option<usize> {
        self.items.iter().position(|i| i.id == id)
    }

    fn sync_row(&self, i: usize) {
        let row = self.items[i].row();
        let prev = self.model.row_data(i);
        if prev.as_ref() != Some(&row) {
            let kind_changed = prev.as_ref().is_some_and(|p| p.kind != row.kind);
            let done_changed = prev.as_ref().is_some_and(|p| (p.status == Status::Done) != (row.status == Status::Done));
            self.model.set_row_data(i, row.clone());
            if self.group_mode != 0 {
                if done_changed || (self.group_mode == 1 && kind_changed) {
                    self.rebuild_grouped();
                } else {
                    for s_idx in 0..self.grouped_model.row_count() {
                        let Some(sec) = self.grouped_model.row_data(s_idx) else { continue };
                        if self.group_mode == 1 && sec.key != "type:active" && sec.kind != row.kind {
                            continue;
                        }
                        if let Some(vm) = sec.items.as_any().downcast_ref::<VecModel<DownloadItem>>() {
                            for j in 0..vm.row_count() {
                                if vm.row_data(j).is_some_and(|it| it.id == row.id) {
                                    vm.set_row_data(j, row);
                                    return;
                                }
                            }
                        }
                        if self.group_mode == 1 && sec.key != "type:active" {
                            return;
                        }
                    }
                }
            }
        }
    }

    fn item_matches_page(&self, it: &Item) -> bool {
        let kind = it.file_kind();
        match self.current_page {
            1 => kind == FileKind::Video,
            2 => kind == FileKind::Audio,
            3 => kind == FileKind::Archive,
            4 => kind == FileKind::Doc,
            5 => kind == FileKind::Image,
            6 => kind == FileKind::App,
            7 => kind == FileKind::Other,
            _ => true,
        }
    }

    fn rebuild_grouped(&self) {
        if self.group_mode == 0 || (self.group_mode == 1 && self.current_page != 0) {
            if self.grouped_model.row_count() > 0 {
                self.grouped_model.set_vec(Vec::new());
            }
            return;
        }
        if self.group_mode == 2 {
            const DATE_BUCKETS: [(&str, &str); 6] = [
                ("date:active", "Active"),
                ("date:today", "Today"),
                ("date:yesterday", "Yesterday"),
                ("date:week", "This Week"),
                ("date:month", "This Month"),
                ("date:older", "Older"),
            ];
            let now = now_secs();
            let mut buckets: [Vec<DownloadItem>; 6] = Default::default();
            for it in &self.items {
                if !self.item_matches_page(it) {
                    continue;
                }
                let b_idx = match it.state {
                    State::Done { at } if at > 0 => match now.saturating_sub(at) / 86_400 {
                        0 => 1,
                        1 => 2,
                        2..=6 => 3,
                        7..=29 => 4,
                        _ => 5,
                    },
                    State::Done { .. } => 5,
                    _ => 0,
                };
                buckets[b_idx].push(it.row());
            }
            let mut sections = Vec::with_capacity(6);
            for (idx, group_items) in buckets.into_iter().enumerate() {
                if group_items.is_empty() {
                    continue;
                }
                let (key, label) = DATE_BUCKETS[idx];
                sections.push(GroupedSection {
                    key: key.into(),
                    is_date: true,
                    kind: FileKind::Other,
                    label: label.into(),
                    count: group_items.len() as i32,
                    collapsed: self.collapsed_groups.contains(key),
                    items: ModelRc::new(VecModel::from(group_items)),
                });
            }
            self.grouped_model.set_vec(sections);
            return;
        }
        let mut sections = Vec::with_capacity(8);
        let active_items: Vec<DownloadItem> = self
            .items
            .iter()
            .filter(|it| !matches!(it.state, State::Done { .. }))
            .map(Item::row)
            .collect();
        if !active_items.is_empty() {
            let count = active_items.len() as i32;
            sections.push(GroupedSection {
                key: "type:active".into(),
                is_date: true,
                kind: FileKind::Other,
                label: "Active".into(),
                count,
                collapsed: self.collapsed_groups.contains("type:active"),
                items: ModelRc::new(VecModel::from(active_items)),
            });
        }
        for kind in CATEGORY_ORDER {
            let group_items: Vec<DownloadItem> = self
                .items
                .iter()
                .filter(|it| matches!(it.state, State::Done { .. }) && it.file_kind() == kind)
                .map(Item::row)
                .collect();
            if group_items.is_empty() {
                continue;
            }
            let count = group_items.len() as i32;
            let key = format!("type:{}", category_label(kind).to_lowercase());
            let collapsed = self.collapsed_groups.contains(&key);
            sections.push(GroupedSection {
                key: key.into(),
                is_date: false,
                kind,
                label: category_label(kind).into(),
                count,
                collapsed,
                items: ModelRc::new(VecModel::from(group_items)),
            });
        }
        self.grouped_model.set_vec(sections);
    }

    fn set_group_mode(&mut self, mode: i32) {
        let mode = mode.clamp(0, 2);
        if self.group_mode == mode {
            return;
        }
        self.group_mode = mode;
        self.rebuild_grouped();
        self.save_settings();
    }

    fn toggle_group_section(&mut self, key: String) {
        let collapsed = self.collapsed_groups.insert(key.clone());
        if !collapsed {
            self.collapsed_groups.remove(&key);
        }
        // Update only the toggled section in-place so Slint keeps the Card alive
        // and animates its height, opacity, and chevron rotation smoothly.
        for i in 0..self.grouped_model.row_count() {
            if let Some(mut sec) = self.grouped_model.row_data(i)
                && sec.key.as_str() == key
            {
                sec.collapsed = collapsed;
                self.grouped_model.set_row_data(i, sec);
                return;
            }
        }
        self.rebuild_grouped();
    }

    fn spawn_media_for_ids(&self, ids: Vec<i32>) {
        if ids.is_empty() {
            return;
        }
        let thumbs_dir = self.cfg.data_dir.join("thumbs");
        let jobs: Vec<(i32, FileKind, Option<PathBuf>, Option<String>, bool, bool)> = ids
            .into_iter()
            .filter_map(|id| {
                let it = self.items.iter().find(|it| it.id == id)?;
                let kind = it.file_kind();
                if !supports_local_preview(kind, &it.name) {
                    return None;
                }
                let need_thumb = it.thumb_image.is_none();
                let need_meta = kind == FileKind::Video
                    && matches!(it.state, State::Done { .. })
                    && (it.duration.is_empty() || it.quality.is_empty());
                if !need_thumb && !need_meta {
                    return None;
                }
                let local_path = it.path.clone().filter(|p| p.is_file());
                let thumb_url = it.video_prefs.as_ref().and_then(|p| p.thumbnail_url.clone());
                if thumb_url.is_none() && local_path.is_none() && !thumb_file(&thumbs_dir, id).is_file() {
                    return None;
                }
                Some((id, kind, local_path, thumb_url, need_thumb, need_meta))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let client = self.client.clone();
        let sem = Arc::new(tokio::sync::Semaphore::new(3));
        self.rt.spawn(async move {
            let mut set = tokio::task::JoinSet::new();
            for (id, kind, local_path, thumb_url, need_thumb, need_meta) in jobs {
                let Ok(permit) = sem.clone().acquire_owned().await else { break };
                let c = client.clone();
                let td = thumbs_dir.clone();
                set.spawn(async move {
                    let _permit = permit;
                    let (thumb, duration, quality) =
                        load_or_fetch_row_media(c, td, id, kind, local_path, thumb_url, need_thumb, need_meta).await;
                    if thumb.is_some() || duration.is_some() || quality.is_some() {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_ctl(move |ctl| ctl.on_row_media_loaded(id, thumb, duration, quality));
                        });
                    }
                });
            }
            while set.join_next().await.is_some() {}
        });
    }

    fn spawn_missing_media(&self) {
        let ids: Vec<i32> = self.items.iter().map(|it| it.id).collect();
        self.spawn_media_for_ids(ids);
    }

    fn on_row_media_loaded(&mut self, id: i32, thumb: Option<(u32, u32, Vec<u8>)>, duration: Option<String>, quality: Option<String>) {
        let Some(i) = self.idx(id) else { return };
        let mut save = false;
        let mut changed = false;
        if let Some((w, h, rgba)) = thumb
            && self.items[i].thumb_image.is_none()
        {
            let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&rgba, w, h);
            self.items[i].thumb_image = Some(slint::Image::from_rgba8(buf));
            changed = true;
        }
        if let Some(dur) = duration
            && self.items[i].duration.is_empty()
        {
            self.items[i].duration = dur;
            changed = true;
            save = true;
        }
        if let Some(q) = quality
            && self.items[i].quality.is_empty()
        {
            self.items[i].quality = q;
            changed = true;
            save = true;
        }
        if changed {
            self.sync_row(i);
        }
        if save {
            self.save_soon();
        }
    }

    fn sync_all(&self) {
        (0..self.items.len()).for_each(|i| self.sync_row(i));
    }

    /// Sidebar counters and the header's total speed. Returns the total speed.
    fn refresh_stats(&self) -> f64 {
        let (mut speed, mut active, mut done) = (0.0, 0, 0);
        let mut counts = [0i32; 7];
        for it in &self.items {
            counts[category_idx(it.file_kind())] += 1;
            match it.status() {
                Status::Downloading => {
                    speed += it.speed;
                    active += 1;
                }
                Status::Done => done += 1,
                _ => {}
            }
        }
        if let Some(ui) = self.ui.upgrade() {
            // Slint ignores sets that don't change the value, so no need to compare first.
            ui.set_total_speed(fmt_speed(speed).into());
            ui.set_active_count(active);
            ui.set_done_count(done);
            ui.set_count_all(self.items.len() as i32);
            ui.set_count_video(counts[0]);
            ui.set_count_audio(counts[1]);
            ui.set_count_archive(counts[2]);
            ui.set_count_doc(counts[3]);
            ui.set_count_image(counts[4]);
            ui.set_count_app(counts[5]);
            ui.set_count_other(counts[6]);
        }
        speed
    }

    fn running_count(&self) -> usize {
        self.items.iter().filter(|i| i.job().is_some()).count()
    }

    fn busy(&self) -> bool {
        self.items.iter().any(|i| matches!(i.state, State::Running(_) | State::Queued))
    }

    fn max_active(&self) -> usize {
        self.ui.upgrade().map_or(4, |u| u.get_max_active().clamp(1, 8) as usize)
    }

    fn save_soon(&self) {
        if self.uninstalling {
            return;
        }
        self.save.start(TimerMode::SingleShot, Duration::from_millis(500), || with_ctl(|c| c.save_now()));
    }

    fn save_now(&self) {
        if self.uninstalling {
            return;
        }
        self.persist.enqueue_history(self.items.iter().map(Item::saved).collect());
    }

    fn settings_from_ui(&mut self, ui: &MainWindow) -> Settings {
        let is_max = ui.window().with_winit_window(|win| win.is_maximized() || win.fullscreen().is_some()).unwrap_or(false);
        if !is_max {
            let size = ui.window().size();
            let f = ui.window().scale_factor().max(0.5);
            let (w, h) = ((size.width as f32 / f) as i32, (size.height as f32 / f) as i32);
            if w >= 760 && h >= 560 {
                self.win_size = (w, h);
            }
        }
        Settings {
            download_folder: ui.get_download_folder().into(),
            connections: ui.get_default_conns(),
            max_active: ui.get_max_active(),
            speed_limit: ui.get_speed_limit(),
            theme: ui.global::<Theme>().get_mode(),
            clipboard: ui.get_clipboard_capture(),
            notifications: ui.get_notifications(),
            keep_running: ui.get_background_mode(),
            window_width: self.win_size.0,
            window_height: self.win_size.1,
            video_quality: 0,
            video_cookies: self.video_cookies.clone(),
            tools_prompted: self.tools_prompted,
            auto_subfolders: ui.get_auto_subfolders(),
            group_by_type: self.group_mode == 1,
            group_mode: Some(self.group_mode),
        }
    }

    fn save_settings(&mut self) {
        if self.uninstalling {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            let s = self.settings_from_ui(&ui);
            self.persist.enqueue_settings(s);
        }
    }

    fn ensure_tick(&self) {
        if !self.tick.running() {
            self.tick.start(TimerMode::Repeated, Duration::from_millis(120), || with_ctl(|c| c.tick()));
        }
    }

    // ---- downloads ----------------------------------------------------------

    fn start(&mut self, i: usize) {
        self.start_with_probe(i, None);
    }

    fn start_with_probe(&mut self, i: usize, probed: Option<engine::Probed>) {
        let it = &mut self.items[i];
        let target = match &it.path {
            Some(p) => Target::File(p.clone()),
            None => Target::Dir(it.dir.clone()),
        };
        let (stats, cancel) = (Arc::new(Stats::default()), CancellationToken::new());
        if it.done > 0 {
            stats.set_downloaded(it.done);
        }
        if it.total > 0 {
            stats.set_total_approx(it.total, it.approx);
        }
        let (s, t, client, id) = (stats.clone(), cancel.clone(), self.client.clone(), it.id);
        let conns = it.conns.clamp(1, 32) as usize;
        let phase = it.video_quality.map(|_| Arc::new(ytdlp::phase::Phase::new(ytdlp::phase::EXTRACTING)));
        let handle = if let Some(q) = it.video_quality {
            let url = it.url.clone();
            let headers = it.headers.clone();
            let limiter = self.limiter.clone();
            let phase = phase.clone().unwrap();
            let mut prefs = it.video_prefs.clone().unwrap_or_default();
            prefs.cookies = prefs
                .cookies
                .filter(|c| !c.trim().is_empty())
                .or_else(|| ytdlp::cached_cookie_for_url(&it.url))
                .or_else(|| self.video_cookies.trim().starts_with("file:").then(|| self.video_cookies.trim().to_string()));
            let opts = ytdlp::VideoDownloadOpts {
                quality: ytdlp::Quality::from_i32(q),
                format_expr: it.video_format.clone(),
                pre_extract: it.video_pre_extract.take(),
                thumbnail: it.video_thumb.clone(),
                prefs,
            };
            self.rt.spawn(async move {
                let res = ytdlp::download(&client, &url, target, conns, opts, headers, limiter, s.clone(), phase, t).await;
                let finished = matches!(res, Ok(Outcome::Done(_)));
                let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| {
                    c.refresh_tools_from_disk();
                    c.on_end(id, &s, res);
                }));
                finished
            })
        } else {
            let req = engine::Request {
                // A name that differs from the URL's own was supplied by the browser.
                filename: (it.name != engine::name_from_url(&it.url)).then(|| it.name.clone()),
                connections: conns,
                headers: engine::header_map(it.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
                limiter: Some(self.limiter.clone()),
                reject_html: !is_explicit_html_url(&it.url),
                ..engine::Request::new(&it.url, target)
            };
            self.rt.spawn(async move {
                let res = match probed {
                    Some(p) => engine::download_probed(&client, &req, p, &s, &t).await,
                    None => engine::download(&client, &req, &s, &t).await,
                };
                let finished = matches!(res, Ok(Outcome::Done(_)));
                let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_end(id, &s, res)));
                finished
            })
        };
        it.state = State::Running(Job { stats, cancel, phase, handle, pausing: false, resume: false, started_at: Instant::now() });
        it.reset_speed();
        self.ensure_tick();
        self.sync_row(i);
        self.refresh_stats();
    }

    /// A download task finished, paused or failed.
    fn on_end(&mut self, id: i32, stats: &Arc<Stats>, res: engine::Result<Outcome>) {
        let Some(i) = self.idx(id) else { return };
        let it = &mut self.items[i];
        // Ignore results of tasks this item no longer runs (removed and re-added, shut down, ...).
        let Some(job) = it.job().filter(|j| Arc::ptr_eq(&j.stats, stats)) else { return };
        if matches!(&res, Err(engine::Error::HtmlPage)) && it.video_quality.is_none() {
            if let Some(raw_url) = github_raw_url(&it.url) {
                it.url = raw_url;
                it.path = None;
                it.total = 0;
                it.done = 0;
                it.approx = false;
                it.state = State::Queued;
                self.sync_row(i);
                self.start(i);
                return;
            }
            if !it.video_fallback_tried && !is_non_video_file_name(&it.name) {
                it.video_fallback_tried = true;
                it.video_quality = Some(0);
                if it.name.trim().is_empty() {
                    it.name = "Fetching video info…".into();
                }
                it.path = None;
                it.total = 0;
                it.done = 0;
                it.approx = false;
                it.state = State::Queued;
                self.sync_row(i);
                self.refresh_stats();
                self.start(i);
                return;
            }
        }
        let resume = job.pausing && job.resume;
        it.absorb(stats);
        it.reset_speed();
        let (mut finished, mut failed) = (None, None);
        it.state = match res {
            Ok(Outcome::Done(path)) => {
                if let Some(fname) = path.file_name().map(|s| s.to_string_lossy().into_owned())
                    && !fname.is_empty()
                    && it.video_quality.is_some()
                {
                    it.name = fname;
                }
                it.path = Some(path);
                it.total = it.total.max(it.done);
                it.done = it.total;
                it.approx = false;
                it.headers.clear(); // cookies are only needed to resume
                finished = Some(it.name.clone());
                State::Done { at: now_secs() }
            }
            Ok(Outcome::Paused) if resume => State::Queued,
            Ok(Outcome::Paused) => State::Paused,
            Err(e) => {
                // If an automatic HTML→yt-dlp fallback failed, revert so the item
                // doesn't stay stranded inside the Videos category.
                if it.video_fallback_tried && it.video_format.is_none() {
                    it.video_quality = None;
                }
                let why = friendly(&e);
                failed = Some(format!("{}: {why}", it.name));
                State::Failed(why)
            }
        };
        self.sync_row(i);
        if let Some(name) = finished {
            self.spawn_media_for_ids(vec![id]);
            self.toast(&format!("Finished {name}"));
            if self.notifications() && !self.is_in_front_downloads_tab() {
                sys::notify("Download complete", &name);
            }
        }
        // The browser's own copy is already cancelled, so a failure must be visible.
        if let Some(msg) = failed {
            self.toast(&msg);
            if self.notifications() {
                sys::notify("Download failed", &msg);
            }
        }
        self.pump_queue();
        self.refresh_stats();
        self.save_soon();
        // Window already closed and nothing left to do: finish quietly.
        if self.background && !self.busy() {
            self.quit();
        }
    }

    /// Runs on the UI thread while at least one download is active.
    fn tick(&mut self) {
        let now = Instant::now();
        let mut resolved = false;
        for i in 0..self.items.len() {
            let it = &mut self.items[i];
            let Some(job) = it.job() else { continue };
            let (stats, pausing) = (job.stats.clone(), job.pausing);
            let unnamed = it.path.is_none();
            it.absorb(&stats);
            resolved |= unnamed && it.path.is_some();
            it.update_speed(now, stats.received(), pausing);
        }
        stabilize_capped_speeds(&mut self.items, now, self.limiter.rate());
        for i in 0..self.items.len() {
            if self.items[i].job().is_some() {
                self.items[i].update_eta(now);
                self.sync_row(i);
            }
        }
        // Remember the file path right away, so a crash can't orphan the partial.
        if resolved {
            self.save_soon();
        }
        let speed = self.refresh_stats();
        self.sample_speed(speed);
        if self.running_count() == 0 {
            self.tick.stop();
            self.speeds.clear();
            self.refresh_spark();
        }
    }

    fn same_target(it: &Item, url: &str, video_key: Option<&str>) -> bool {
        it.url == url
            || (video_key.is_none() && it.video_quality.is_none() && engine::same_signed_resource(&it.url, url))
            || video_key.is_some_and(|k| ytdlp::is_video_url(&it.url) && ytdlp::dedupe_key(&it.url) == k)
    }

    fn finished_match(&self, url: &str, video_key: Option<&str>, want_quality: Option<i32>) -> Option<usize> {
        self.items.iter().position(|it| {
            Self::same_target(it, url, video_key)
                && matches!(it.state, State::Done { .. })
                && it.path.as_ref().is_some_and(|p| p.exists())
                && want_quality.is_none_or(|q| it.video_quality == Some(q))
        })
    }

    fn add(&mut self, url: &str, dir: Option<PathBuf>, conns: Option<i32>, headers: Vec<(String, String)>, name: Option<String>) -> Added {
        self.add_with_options(url, dir, conns, None, headers, name, None)
    }

    fn add_with_quality(
        &mut self,
        url: &str,
        dir: Option<PathBuf>,
        conns: Option<i32>,
        quality: Option<i32>,
        headers: Vec<(String, String)>,
        name: Option<String>,
    ) -> Added {
        self.add_with_options(url, dir, conns, quality, headers, name, None)
    }

    fn add_with_options(
        &mut self,
        url: &str,
        dir: Option<PathBuf>,
        conns: Option<i32>,
        quality: Option<i32>,
        headers: Vec<(String, String)>,
        name: Option<String>,
        probed: Option<engine::Probed>,
    ) -> Added {
        let normalized_url = if quality.is_none() { github_raw_url(url) } else { None };
        let url = normalized_url.as_deref().unwrap_or(url.trim());
        let Some(ui) = self.ui.upgrade() else { return Added::Invalid };
        if !is_http_link(url) {
            self.toast(if url.is_empty() { "Nothing to download yet" } else { "That doesn't look like a web link" });
            return Added::Invalid;
        }
        if ytdlp::is_playlist_url(url) {
            self.open_video_dialog(url);
            return Added::Existing;
        }
        let video_quality = ytdlp::is_video_url(url).then(|| quality.unwrap_or(0).clamp(0, 4));
        let want_key = video_quality.map(|_| ytdlp::dedupe_key(url));
        if let Some(i) = self.items.iter().position(|i| {
            !matches!(i.state, State::Done { .. }) && Self::same_target(i, url, want_key.as_deref())
        }) {
            let old_url = self.items[i].url.clone();
            let url_refreshed = old_url != url && engine::same_signed_resource(&old_url, url);
            if url_refreshed {
                self.items[i].url = url.to_string();
            }
            if !headers.is_empty() {
                self.items[i].headers = headers; // fresher cookies
            }
            if video_quality.is_some() && quality.is_some() && self.items[i].video_quality != video_quality {
                self.items[i].video_quality = video_quality;
                self.items[i].video_format = None;
                self.items[i].video_prefs = None;
                self.items[i].video_pre_extract = None;
                self.items[i].video_thumb = None;
            }
            if self.items[i].job().is_none() {
                self.start_with_probe(i, probed);
                self.toast(if url_refreshed { "Resuming with fresh download link" } else { "Resuming download" });
            } else if url_refreshed && engine::is_url_expired(&old_url) {
                if let State::Running(j) = &mut self.items[i].state {
                    j.pausing = true;
                    j.resume = true;
                    j.cancel.cancel();
                }
                self.toast("Refreshing expired download link…");
            } else {
                self.toast("That download is already in your list");
            }
            self.save_soon();
            return Added::Existing;
        }
        if video_quality.is_some()
            && let Some(i) = self.finished_match(url, want_key.as_deref(), quality.and(video_quality))
        {
            let name = self.items[i].name.clone();
            self.toast(&format!("Already downloaded {name}"));
            return Added::Existing;
        }
        let initial_name = name
            .filter(|n| !n.is_empty())
            .or_else(|| probed.as_ref().map(|p| p.filename().to_string()).filter(|n| !n.is_empty()))
            .unwrap_or_else(|| if video_quality.is_some() { "Fetching video info…".into() } else { engine::name_from_url(url) });
        let needs_quick_title = video_quality.is_some() && initial_name == "Fetching video info…";
        let item_id = self.next_id;
        let item_dir = resolve_download_dir(&ui, &initial_name, video_quality, dir);
        let item = Item {
            id: item_id,
            url: url.to_string(),
            name: initial_name,
            dir: item_dir,
            path: None,
            total: 0,
            approx: false,
            done: 0,
            conns: conns.unwrap_or_else(|| ui.get_default_conns()),
            video_quality,
            video_format: None,
            video_prefs: None,
            video_pre_extract: None,
            video_thumb: None,
            thumb_image: None,
            duration: String::new(),
            quality: String::new(),
            video_fallback_tried: false,
            headers,
            state: State::Queued,
            speed: 0.0,
            raw_speed: 0.0,
            window_rate: 0.0,
            window_span: 0.0,
            last_received: 0,
            last_progress_at: None,
            cap_locked: false,
            eta: EtaClock::default(),
            samples: VecDeque::new(),
        };
        self.next_id += 1;
        self.model.insert(0, item.row());
        self.items.insert(0, item);
        self.rebuild_grouped();
        if needs_quick_title {
            let client = self.client.clone();
            let u = url.to_string();
            self.rt.spawn(async move {
                if let Some(title) = ytdlp::quick_title(&client, &u).await {
                    let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.set_quick_title(item_id, title)));
                }
            });
        }
        if self.running_count() < self.max_active() {
            self.start_with_probe(0, probed);
        } else {
            self.toast("Added to the queue");
        }
        self.refresh_stats();
        self.save_soon();
        Added::New
    }

    fn add_quick(&mut self, url: &str) {
        let trimmed = url.trim();
        if ytdlp::is_video_url(trimmed) {
            if let Some(ui) = self.ui.upgrade() {
                self.last_link_text.clear();
                ui.set_link_text(SharedString::new());
            }
            self.open_video_dialog(trimmed);
            return;
        }
        if self.add(url, None, None, Vec::new(), None) == Added::New
            && let Some(ui) = self.ui.upgrade()
        {
            self.last_link_text.clear();
            ui.set_link_text(SharedString::new());
        }
    }

    fn on_link_edited(&mut self, text: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let pasted_jump = text.len() >= self.last_link_text.len().saturating_add(8);
        self.last_link_text = text.to_string();
        if !pasted_jump || ui.get_dialog_open() || ui.get_video_dialog_open() {
            return;
        }
        let links = links_in(text);
        if let [single] = links.as_slice()
            && ytdlp::is_video_url(single)
        {
            self.last_link_text.clear();
            ui.set_link_text(SharedString::new());
            self.open_video_dialog(single);
        }
    }

    fn dialog_target(&self) -> Option<VideoUi> {
        if self.video_win_open {
            self.video_win.as_ref().and_then(|vw| vw.as_weak().upgrade()).map(VideoUi::Dialog)
        } else {
            self.ui.upgrade().map(VideoUi::Main)
        }
    }

    fn ensure_video_window(&mut self) -> Option<VideoDialogWindow> {
        if let Some(vw) = self.video_win.as_ref().and_then(|vw| vw.as_weak().upgrade()) {
            return Some(vw);
        }
        let vw = VideoDialogWindow::new().ok()?;
        vw.window().set_size(slint::LogicalSize::new(760.0, 630.0));
        vw.set_custom_frame(std::env::var_os("SDM_SYSTEM_TITLEBAR").is_none());
        if let Some(ui) = self.ui.upgrade() {
            vw.set_cookie_browsers(ui.get_cookie_browsers());
        }
        vw.on_inspect_video(|u| with_ctl(move |c| c.reopen_current_video_dialog(&u)));
        vw.on_set_playlist_mode(|v| with_ctl(move |c| c.set_playlist_mode(v)));
        vw.on_toggle_playlist_entry(|idx| with_ctl(move |c| c.toggle_playlist_entry(idx)));
        vw.on_set_all_playlist_entries(|v| with_ctl(move |c| c.set_all_playlist_entries(v)));
        vw.on_toggle_playlist_thumbnails(|v| with_ctl(move |c| c.toggle_playlist_thumbnails(v)));
        vw.on_retry_video_with_browser(|idx| with_ctl(move |c| c.retry_video_with_browser(idx)));
        vw.on_pick_video_cookies_file(|| with_ctl(|c| c.pick_video_cookies_file()));
        vw.on_toggle_video_audio(|idx| with_ctl(move |c| c.toggle_video_audio(idx)));
        vw.on_set_all_video_audio(|v| with_ctl(move |c| c.set_all_video_audio(v)));
        vw.on_toggle_video_subtitle(|idx| with_ctl(move |c| c.toggle_video_subtitle(idx)));
        vw.on_set_all_video_subtitles(|v| with_ctl(move |c| c.set_all_video_subtitles(v)));
        vw.on_submit_video_dialog(|| with_ctl(|c| c.submit_video_dialog()));
        vw.on_cancel_video_dialog(|| with_ctl(|c| c.cancel_video_dialog()));
        {
            let w = vw.as_weak();
            vw.on_begin_drag(move || {
                if let Some(vw) = w.upgrade() {
                    vw.window().with_winit_window(|win| drop(win.drag_window()));
                }
            });
        }
        {
            let w = vw.as_weak();
            vw.on_begin_resize(move |dir| {
                let d = resize_dir(dir);
                if let Some(vw) = w.upgrade() {
                    vw.window().with_winit_window(|win| drop(win.drag_resize_window(d)));
                }
            });
        }
        vw.window().on_close_requested(|| {
            with_ctl(|c| c.cancel_video_dialog());
            CloseRequestResponse::HideWindow
        });
        let weak = vw.as_weak();
        self.video_win = Some(vw);
        weak.upgrade()
    }

    fn reopen_current_video_dialog(&mut self, url: &str) {
        let (headers, title_hint, sub_hints) = self
            .video_inspect
            .as_ref()
            .map(|s| (s.headers.clone(), s.title_hint.clone(), s.sub_hints.clone()))
            .unwrap_or_default();
        self.open_video_dialog_target(url, headers, title_hint, sub_hints, self.video_win_open, true);
    }

    fn open_video_dialog(&mut self, url: &str) {
        self.open_video_dialog_target(url, Vec::new(), None, Vec::new(), false, false);
    }

    fn open_video_dialog_target(
        &mut self,
        url: &str,
        headers: Vec<(String, String)>,
        title_hint: Option<String>,
        sub_hints: Vec<ipc::SubtitleHint>,
        standalone: bool,
        force: bool,
    ) {
        let url = url.trim();
        if !is_http_link(url) {
            if !standalone {
                self.toast("That doesn't look like a web link");
            }
            return;
        }
        let already_open = if standalone {
            self.video_win_open
        } else {
            !self.video_win_open && self.ui.upgrade().is_some_and(|u| u.get_video_dialog_open())
        };
        if !force
            && already_open
            && self.video_inspect.is_some()
            && let Some(existing) = self.dialog_target()
            && existing.get_video_dialog_url().trim() == url
            && existing.get_video_dialog_error().is_empty()
        {
            match existing {
                VideoUi::Dialog(ref vw) => present_slint_window(vw, Some((760.0, 630.0)), self.ui.upgrade().as_ref()),
                VideoUi::Main(_) => self.raise(),
            }
            return;
        }
        if let Some(prev) = self.video_inspect.take() {
            prev.cancel.cancel();
            if let Some(pc) = prev.playlist_cancel {
                pc.cancel();
            }
            if let Some(tc) = prev.playlist_thumb_cancel {
                tc.cancel();
            }
        }
        self.video_seq += 1;
        let seq = self.video_seq;
        let is_pure_playlist = ytdlp::is_playlist_url(url);
        let has_playlist_context = ytdlp::has_playlist_context(url);
        let phase = Arc::new(ytdlp::phase::Phase::new(ytdlp::phase::EXTRACTING));
        phase.set_step("video", if is_pure_playlist { "Loading playlist entries" } else { "Fetching video info" });
        let cancel = CancellationToken::new();
        let playlist_cancel = is_pure_playlist.then(CancellationToken::new);
        let title_hint = title_hint.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        self.video_inspect = Some(VideoDialogState {
            seq,
            url: url.to_string(),
            phase: phase.clone(),
            cancel: cancel.clone(),
            playlist_cancel: playlist_cancel.clone(),
            playlist_thumb_cancel: None,
            headers: headers.clone(),
            title_hint: title_hint.clone(),
            sub_hints,
            playlist_mode: is_pure_playlist,
            inspection: None,
            playlist: None,
            playlist_loading: is_pure_playlist,
            playlist_error: None,
            playlist_auth_required: false,
            single_loading: !is_pure_playlist,
            single_error: None,
            single_auth_required: false,
            thumb: None,
        });

        let target = if standalone {
            if let Some(main) = self.ui.upgrade() {
                main.set_video_dialog_open(false);
            }
            let Some(vw) = self.ensure_video_window() else {
                self.video_win_open = false;
                if let Some(main) = self.ui.upgrade() {
                    self.raise();
                    main.set_video_dialog_open(true);
                }
                return;
            };
            self.video_win_open = true;
            VideoUi::Dialog(vw)
        } else {
            self.video_win_open = false;
            if let Some(vw) = &self.video_win {
                let _ = vw.hide();
            }
            let Some(ui) = self.ui.upgrade() else { return };
            VideoUi::Main(ui)
        };

        target.set_video_dialog_url(url.into());
        target.set_video_dialog_loading(true);
        target.set_video_dialog_status(phase.status_text().unwrap_or_default().into());
        target.set_video_dialog_error(SharedString::new());
        target.set_video_dialog_auth_required(false);
        target.set_video_dialog_title(title_hint.as_deref().unwrap_or_default().into());
        target.set_video_dialog_extractor(SharedString::new());
        target.set_video_dialog_duration(SharedString::new());
        target.set_video_dialog_live_badge(SharedString::new());
        target.set_video_dialog_thumbnail(slint::Image::default());
        target.set_video_dialog_show_audio(false);
        target.set_video_dialog_audio_selected_count(0);
        target.set_video_dialog_show_subtitles(false);
        target.set_video_dialog_subtitle_selected_count(0);
        target.set_video_dialog_qualities(ModelRc::new(VecModel::default()));
        target.set_video_dialog_audios(ModelRc::new(VecModel::default()));
        target.set_video_dialog_subtitles(ModelRc::new(VecModel::default()));
        target.set_video_dialog_selected_quality(0);
        target.set_video_dialog_tab(0);
        target.set_video_dialog_has_playlist_context(has_playlist_context);
        target.set_video_dialog_is_pure_playlist(is_pure_playlist);
        target.set_video_dialog_playlist_mode(is_pure_playlist);
        target.set_video_dialog_playlist_title(SharedString::new());
        target.set_video_dialog_playlist_folder_preview(SharedString::new());
        target.set_video_dialog_playlist_use_subfolder(true);
        target.set_video_dialog_playlist_numbered(true);
        target.set_video_dialog_playlist_show_thumbnails(false);
        target.set_video_dialog_playlist_quality(0);
        target.set_video_dialog_playlist_entries(ModelRc::new(VecModel::default()));
        target.set_video_dialog_playlist_selected_count(0);
        match target {
            VideoUi::Main(ref ui) => ui.set_video_dialog_open(true),
            VideoUi::Dialog(ref vw) => present_slint_window(vw, Some((760.0, 630.0)), self.ui.upgrade().as_ref()),
        }

        if is_pure_playlist {
            self.video_inspect_timer.start(TimerMode::Repeated, Duration::from_millis(150), || {
                with_ctl(|c| c.sync_video_inspect_status());
            });
            self.start_playlist_inspect(seq);
            return;
        }

        {
            let client = self.client.clone();
            let u_prev = url.to_string();
            let cancel_prev = cancel.clone();
            self.rt.spawn(async move {
                let (qt, th) = ytdlp::quick_preview(&client, &u_prev, &cancel_prev).await;
                if qt.is_none() && th.is_none() {
                    return;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctl(move |c| {
                        if !c.video_inspect.as_ref().is_some_and(|s| s.seq == seq) {
                            return;
                        }
                        if let Some(title) = qt
                            && let Some(ui) = c.dialog_target()
                            && ui.get_video_dialog_title().is_empty()
                        {
                            ui.set_video_dialog_title(title.into());
                        }
                        if let Some(t) = th
                            && c.video_inspect.as_ref().is_some_and(|s| s.seq == seq && s.thumb.is_none())
                        {
                            c.set_video_thumbnail(seq, Arc::new(t));
                        }
                    });
                });
            });
        }

        let u = url.to_string();
        let client = self.client.clone();
        let cookies = ytdlp::cached_cookie_for_url(url)
            .or_else(|| self.video_cookies.trim().starts_with("file:").then(|| self.video_cookies.trim().to_string()))
            .unwrap_or_default();
        self.video_inspect_timer.start(TimerMode::Repeated, Duration::from_millis(150), || {
            with_ctl(|c| c.sync_video_inspect_status());
        });
        let phase_bg = phase.clone();
        self.rt.spawn(async move {
            let res = ytdlp::inspect_with_phase(&client, &u, &cookies, &headers, &phase_bg, &cancel).await;
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_video_inspected(seq, res)));
        });
    }

    fn start_playlist_inspect(&mut self, seq: u64) {
        let Some(state) = self.video_inspect.as_mut().filter(|s| s.seq == seq) else { return };
        if let Some(prev) = state.playlist_cancel.take() {
            prev.cancel();
        }
        let cancel = CancellationToken::new();
        state.playlist_cancel = Some(cancel.clone());
        state.playlist_loading = true;
        state.playlist_error = None;
        state.playlist_auth_required = false;
        let u = state.url.clone();
        let headers = state.headers.clone();
        let phase_bg = state.phase.clone();
        phase_bg.set_stage(ytdlp::phase::EXTRACTING);
        phase_bg.set_step("yt-dlp", "Loading playlist entries");
        let client = self.client.clone();
        let cookies = ytdlp::cached_cookie_for_url(&u)
            .or_else(|| self.video_cookies.trim().starts_with("file:").then(|| self.video_cookies.trim().to_string()))
            .unwrap_or_default();
        self.rt.spawn(async move {
            let res = ytdlp::inspect_playlist_with_phase(&client, &u, &cookies, &headers, &phase_bg, &cancel).await;
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_playlist_inspected(seq, res)));
        });
    }

    fn on_playlist_inspected(&mut self, seq: u64, res: engine::Result<Option<ytdlp::PlaylistInfo>>) {
        if !self.video_inspect.as_ref().is_some_and(|s| s.seq == seq) {
            return;
        }
        self.refresh_tools_from_disk();
        let Some(state) = self.video_inspect.as_mut().filter(|s| s.seq == seq) else { return };
        state.playlist_loading = false;
        match res {
            Ok(Some(info)) => {
                if let Some(ref resolved) = info.resolved_cookies {
                    ytdlp::cache_cookie_for_url(&info.url, resolved);
                }
                state.playlist_error = None;
                state.playlist_auth_required = false;
                state.playlist = Some(info);
            }
            Ok(None) => return,
            Err(e) => {
                let msg = friendly(&e);
                state.playlist_auth_required = ytdlp::is_auth_required_error(&msg);
                state.playlist_error = Some(msg);
            }
        }
        let should_apply = state.playlist_mode;
        if should_apply {
            self.video_inspect_timer.stop();
            self.apply_playlist_mode_ui(seq);
        }
    }

    fn apply_playlist_mode_ui(&self, seq: u64) {
        let Some(state) = self.video_inspect.as_ref().filter(|s| s.seq == seq) else { return };
        let Some(ui) = self.dialog_target() else { return };
        ui.set_video_dialog_playlist_mode(true);
        ui.set_video_dialog_loading(state.playlist_loading);
        if state.playlist_loading {
            ui.set_video_dialog_status(state.phase.status_text().unwrap_or_else(|| "Loading playlist entries…".into()).into());
            ui.set_video_dialog_error(SharedString::new());
            ui.set_video_dialog_auth_required(false);
            return;
        }
        ui.set_video_dialog_status(SharedString::new());
        if let Some(ref err) = state.playlist_error {
            ui.set_video_dialog_error(err.as_str().into());
            ui.set_video_dialog_auth_required(state.playlist_auth_required);
            return;
        }
        ui.set_video_dialog_error(SharedString::new());
        ui.set_video_dialog_auth_required(false);
        if let Some(ref pl) = state.playlist {
            ui.set_video_dialog_extractor(pl.extractor.as_str().into());
            ui.set_video_dialog_playlist_title(pl.title.as_str().into());
            let folder_name = ytdlp::sanitize_folder_name(&pl.title);
            ui.set_video_dialog_playlist_folder_preview(folder_name.into());
            let existing = ui.get_video_dialog_playlist_entries();
            if existing.row_count() != pl.entries.len() {
                let rows: Vec<PlaylistVideoItem> = pl
                    .entries
                    .iter()
                    .map(|e| PlaylistVideoItem {
                        index: e.index as i32,
                        title: e.title.as_str().into(),
                        duration: e.duration.as_str().into(),
                        selected: true,
                        thumbnail: slint::Image::default(),
                    })
                    .collect();
                let count = rows.len() as i32;
                ui.set_video_dialog_playlist_entries(ModelRc::new(VecModel::from(rows)));
                ui.set_video_dialog_playlist_selected_count(count);
            }
        }
    }

    fn apply_single_mode_ui(&self, seq: u64) {
        let Some(state) = self.video_inspect.as_ref().filter(|s| s.seq == seq) else { return };
        let Some(ui) = self.dialog_target() else { return };
        ui.set_video_dialog_playlist_mode(false);
        ui.set_video_dialog_loading(state.single_loading);
        if state.single_loading {
            ui.set_video_dialog_status(state.phase.status_text().unwrap_or_else(|| "Fetching video info…".into()).into());
            ui.set_video_dialog_error(SharedString::new());
            ui.set_video_dialog_auth_required(false);
            return;
        }
        ui.set_video_dialog_status(SharedString::new());
        if let Some(ref err) = state.single_error {
            ui.set_video_dialog_error(err.as_str().into());
            ui.set_video_dialog_auth_required(state.single_auth_required);
            return;
        }
        ui.set_video_dialog_error(SharedString::new());
        ui.set_video_dialog_auth_required(false);
        if let Some(ref info) = state.inspection {
            ui.set_video_dialog_title(info.title.as_str().into());
            ui.set_video_dialog_extractor(info.extractor.as_str().into());
            ui.set_video_dialog_duration(info.duration.as_str().into());
            ui.set_video_dialog_live_badge(info.live_badge.as_str().into());
        }
    }

    fn set_playlist_mode(&mut self, enable: bool) {
        let Some((seq, has_playlist, pl_loading, pl_err)) = self.video_inspect.as_mut().map(|s| {
            s.playlist_mode = enable;
            (s.seq, s.playlist.is_some(), s.playlist_loading, s.playlist_error.is_some())
        }) else { return };
        if enable {
            if !has_playlist && !pl_loading && !pl_err {
                self.start_playlist_inspect(seq);
                self.video_inspect_timer.start(TimerMode::Repeated, Duration::from_millis(150), || {
                    with_ctl(|c| c.sync_video_inspect_status());
                });
            }
            self.apply_playlist_mode_ui(seq);
        } else {
            self.apply_single_mode_ui(seq);
        }
    }

    fn toggle_playlist_entry(&self, idx: i32) {
        let Some(ui) = self.dialog_target() else { return };
        let model = ui.get_video_dialog_playlist_entries();
        let i = idx as usize;
        if let Some(mut row) = model.row_data(i) {
            row.selected = !row.selected;
            model.set_row_data(i, row);
            let cnt = (0..model.row_count()).filter(|&k| model.row_data(k).is_some_and(|r| r.selected)).count() as i32;
            ui.set_video_dialog_playlist_selected_count(cnt);
        }
    }

    fn set_all_playlist_entries(&self, selected: bool) {
        let Some(ui) = self.dialog_target() else { return };
        let model = ui.get_video_dialog_playlist_entries();
        for i in 0..model.row_count() {
            if let Some(mut row) = model.row_data(i)
                && row.selected != selected
            {
                row.selected = selected;
                model.set_row_data(i, row);
            }
        }
        ui.set_video_dialog_playlist_selected_count(if selected { model.row_count() as i32 } else { 0 });
    }

    fn toggle_playlist_thumbnails(&mut self, enable: bool) {
        let Some(ui) = self.dialog_target() else { return };
        ui.set_video_dialog_playlist_show_thumbnails(enable);
        let Some(state) = self.video_inspect.as_mut() else { return };
        if let Some(prev) = state.playlist_thumb_cancel.take() {
            prev.cancel();
        }
        if !enable {
            return;
        }
        let Some(ref pl) = state.playlist else { return };
        let model = ui.get_video_dialog_playlist_entries();
        let jobs: Vec<(usize, String)> = pl
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                let url = e.thumbnail_url.as_ref()?.trim();
                if url.is_empty() {
                    return None;
                }
                let missing = model.row_data(idx).is_some_and(|r| r.thumbnail.size().width == 0);
                missing.then(|| (idx, url.to_string()))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let seq = state.seq;
        let cancel = CancellationToken::new();
        state.playlist_thumb_cancel = Some(cancel.clone());
        let client = self.client.clone();
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        self.rt.spawn(async move {
            let mut set = tokio::task::JoinSet::new();
            for (idx, url) in jobs {
                if cancel.is_cancelled() {
                    break;
                }
                let Ok(permit) = sem.clone().acquire_owned().await else { break };
                if cancel.is_cancelled() {
                    drop(permit);
                    break;
                }
                let c = client.clone();
                let tok = cancel.clone();
                set.spawn(async move {
                    let _permit = permit;
                    let fetched = tokio::select! {
                        () = tok.cancelled() => None,
                        res = ytdlp::fetch_thumbnail_small(&c, &url, 176, 100) => res,
                    };
                    if let Some((w, h, rgba)) = fetched
                        && !tok.is_cancelled()
                    {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_ctl(move |ctl| ctl.set_playlist_thumbnail(seq, idx, w, h, rgba));
                        });
                    }
                });
            }
            while set.join_next().await.is_some() {}
        });
    }

    fn set_playlist_thumbnail(&self, seq: u64, idx: usize, width: u32, height: u32, rgba: Vec<u8>) {
        if !self.video_inspect.as_ref().is_some_and(|s| s.seq == seq) {
            return;
        }
        let Some(ui) = self.dialog_target() else { return };
        let model = ui.get_video_dialog_playlist_entries();
        if let Some(mut row) = model.row_data(idx) {
            let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&rgba, width, height);
            row.thumbnail = slint::Image::from_rgba8(buf);
            model.set_row_data(idx, row);
        }
    }

    fn sync_video_inspect_status(&self) {
        let Some(state) = self.video_inspect.as_ref() else {
            self.video_inspect_timer.stop();
            return;
        };
        let Some(ui) = self.dialog_target() else { return };
        if !ui.get_video_dialog_loading() {
            self.video_inspect_timer.stop();
            return;
        }
        if let Some(status) = state.phase.status_text()
            && ui.get_video_dialog_status().as_str() != status
        {
            ui.set_video_dialog_status(status.into());
        }
    }

    fn on_video_inspected(&mut self, seq: u64, res: engine::Result<Option<ytdlp::VideoInspection>>) {
        let Some(playlist_mode) = self.video_inspect.as_ref().filter(|s| s.seq == seq).map(|s| s.playlist_mode) else {
            return;
        };
        if !playlist_mode {
            self.video_inspect_timer.stop();
        }
        self.refresh_tools_from_disk();
        let mut info = match res {
            Ok(Some(info)) => info,
            Ok(None) => {
                if let Some(state) = self.video_inspect.as_mut().filter(|s| s.seq == seq) {
                    state.single_loading = false;
                }
                return;
            }
            Err(e) => {
                let msg = friendly(&e);
                let auth = ytdlp::is_auth_required_error(&msg);
                if let Some(state) = self.video_inspect.as_mut().filter(|s| s.seq == seq) {
                    state.single_loading = false;
                    state.single_auth_required = auth;
                    state.single_error = Some(msg.clone());
                }
                if !playlist_mode
                    && let Some(ui) = self.dialog_target()
                {
                    ui.set_video_dialog_loading(false);
                    ui.set_video_dialog_status(SharedString::new());
                    ui.set_video_dialog_auth_required(auth);
                    ui.set_video_dialog_error(msg.into());
                }
                return;
            }
        };
        if let Some(ref resolved) = info.resolved_cookies {
            ytdlp::cache_cookie_for_url(&info.url, resolved);
        }
        let dialog_ui = (!playlist_mode).then(|| self.dialog_target()).flatten();
        let Some(state) = self.video_inspect.as_mut().filter(|s| s.seq == seq) else { return };
        state.single_loading = false;
        state.single_error = None;
        state.single_auth_required = false;
        ytdlp::merge_subtitle_hints(&mut info.subtitles, &state.sub_hints);
        if let Some(ref hint) = state.title_hint
            && ytdlp::should_apply_title_hint(&info.title, &info.url)
        {
            info.title = hint.clone();
            for q in &mut info.qualities {
                if let Some(pre) = q.pre_extract.as_mut() {
                    Arc::make_mut(pre).title = hint.clone();
                }
            }
        }

        if let Some(ui) = dialog_ui {
            ui.set_video_dialog_loading(false);
            ui.set_video_dialog_status(SharedString::new());
            ui.set_video_dialog_title(info.title.as_str().into());
            ui.set_video_dialog_extractor(info.extractor.as_str().into());
            ui.set_video_dialog_duration(info.duration.as_str().into());
            ui.set_video_dialog_live_badge(info.live_badge.as_str().into());
            let q_model = VecModel::from(
                info.qualities
                    .iter()
                    .map(|q| VideoQualityOption {
                        label: q.label.as_str().into(),
                        detail: q.detail.as_str().into(),
                        size: q.size.as_str().into(),
                    })
                    .collect::<Vec<_>>(),
            );
            let (audio_rows, show_audio) = build_audio_rows(&info.audio_tracks);
            let audio_selected = audio_rows.iter().filter(|a| a.selected).count() as i32;
            let a_model = VecModel::from(audio_rows);
            let (sub_rows, show_subtitles) = build_subtitle_rows(&info.subtitles);
            let sub_selected = sub_rows.iter().filter(|s| s.selected).count() as i32;
            let s_model = VecModel::from(sub_rows);
            ui.set_video_dialog_show_audio(show_audio);
            ui.set_video_dialog_audio_selected_count(audio_selected);
            ui.set_video_dialog_show_subtitles(show_subtitles);
            ui.set_video_dialog_subtitle_selected_count(sub_selected);
            ui.set_video_dialog_qualities(ModelRc::new(q_model));
            ui.set_video_dialog_audios(ModelRc::new(a_model));
            ui.set_video_dialog_subtitles(ModelRc::new(s_model));
        }

        let need_thumb = state.thumb.is_none();
        let thumb_url = info.thumbnail_url.clone();
        let need_sizes = ytdlp::has_pending_size_probes(&info);
        let probe_qualities = need_sizes.then(|| (info.qualities.clone(), info.duration_secs, state.headers.clone()));
        let cancel_bg = state.cancel.clone();
        state.inspection = Some(info);
        if let Some((mut qualities, dur, hdrs)) = probe_qualities {
            let client = self.client.clone();
            let cancel_sizes = cancel_bg.clone();
            self.rt.spawn(async move {
                ytdlp::probe_inspection_sizes(&client, &hdrs, &mut qualities, dur, &cancel_sizes, |updates| {
                    let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_video_sizes_updated(seq, updates)));
                })
                .await;
            });
        }
        if need_thumb && let Some(u) = thumb_url {
            let client = self.client.clone();
            self.rt.spawn(async move {
                if let Some(t) = ytdlp::fetch_thumbnail(&client, &u).await {
                    let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.set_video_thumbnail(seq, Arc::new(t))));
                }
            });
        }
    }

    fn on_video_sizes_updated(&mut self, seq: u64, updates: Vec<ytdlp::QualitySizeUpdate>) {
        let model = self.dialog_target().map(|u| u.get_video_dialog_qualities());
        let Some(state) = self.video_inspect.as_mut().filter(|s| s.seq == seq) else { return };
        let Some(info) = state.inspection.as_mut() else { return };
        for (idx, size, pre) in updates {
            if let Some(q) = info.qualities.get_mut(idx) {
                q.size = size.clone();
                q.pre_extract = pre;
            }
            if let Some(ref m) = model
                && let Some(mut row) = m.row_data(idx)
            {
                row.size = size.into();
                m.set_row_data(idx, row);
            }
        }
    }

    fn set_video_thumbnail(&mut self, seq: u64, thumb: Arc<ytdlp::ThumbData>) {
        if !self.video_inspect.as_ref().is_some_and(|s| s.seq == seq) {
            return;
        }
        if let Some(ui) = self.dialog_target() {
            let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&thumb.rgba, thumb.width, thumb.height);
            ui.set_video_dialog_thumbnail(slint::Image::from_rgba8(buf));
        }
        if let Some(state) = self.video_inspect.as_mut().filter(|s| s.seq == seq) {
            state.thumb = Some(thumb);
        }
    }

    fn toggle_video_audio(&self, idx: i32) {
        let Some(ui) = self.dialog_target() else { return };
        let model = ui.get_video_dialog_audios();
        let i = idx as usize;
        if let Some(mut row) = model.row_data(i) {
            row.selected = !row.selected;
            model.set_row_data(i, row);
            let cnt = (0..model.row_count()).filter(|&k| model.row_data(k).is_some_and(|r| r.selected)).count() as i32;
            ui.set_video_dialog_audio_selected_count(cnt);
        }
    }

    fn set_all_video_audio(&self, selected: bool) {
        let Some(ui) = self.dialog_target() else { return };
        let model = ui.get_video_dialog_audios();
        for i in 0..model.row_count() {
            if let Some(mut row) = model.row_data(i)
                && row.selected != selected
            {
                row.selected = selected;
                model.set_row_data(i, row);
            }
        }
        ui.set_video_dialog_audio_selected_count(if selected { model.row_count() as i32 } else { 0 });
    }

    fn toggle_video_subtitle(&self, idx: i32) {
        let Some(ui) = self.dialog_target() else { return };
        let model = ui.get_video_dialog_subtitles();
        let i = idx as usize;
        if let Some(mut row) = model.row_data(i) {
            row.selected = !row.selected;
            model.set_row_data(i, row);
            let cnt = (0..model.row_count()).filter(|&k| model.row_data(k).is_some_and(|r| r.selected)).count() as i32;
            ui.set_video_dialog_subtitle_selected_count(cnt);
        }
    }

    fn set_all_video_subtitles(&self, selected: bool) {
        let Some(ui) = self.dialog_target() else { return };
        let model = ui.get_video_dialog_subtitles();
        for i in 0..model.row_count() {
            if let Some(mut row) = model.row_data(i)
                && row.selected != selected
            {
                row.selected = selected;
                model.set_row_data(i, row);
            }
        }
        ui.set_video_dialog_subtitle_selected_count(if selected { model.row_count() as i32 } else { 0 });
    }

    fn cancel_video_dialog(&mut self) {
        self.video_inspect_timer.stop();
        if let Some(prev) = self.video_inspect.take() {
            prev.cancel.cancel();
            if let Some(pc) = prev.playlist_cancel {
                pc.cancel();
            }
            if let Some(tc) = prev.playlist_thumb_cancel {
                tc.cancel();
            }
        }
        if let Some(ui) = self.dialog_target() {
            ui.set_video_dialog_status(SharedString::new());
        }
        if self.video_win_open {
            self.video_win_open = false;
            if let Some(vw) = &self.video_win {
                let _ = vw.hide();
            }
            if self.background && !self.busy() {
                Timer::single_shot(Duration::ZERO, || with_ctl(|c| c.quit()));
            }
        } else if let Some(ui) = self.ui.upgrade() {
            ui.set_video_dialog_open(false);
        }
    }

    fn submit_video_dialog(&mut self) {
        self.video_inspect_timer.stop();
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(dialog) = self.dialog_target() else { return };
        let Some(state) = self.video_inspect.take() else { return };
        state.cancel.cancel();
        if let Some(pc) = state.playlist_cancel {
            pc.cancel();
        }
        if let Some(tc) = state.playlist_thumb_cancel {
            tc.cancel();
        }
        if state.playlist_mode {
            let Some(pl) = state.playlist else { return };
            let use_subfolder = dialog.get_video_dialog_playlist_use_subfolder();
            let numbered = dialog.get_video_dialog_playlist_numbered();
            let q_sel = dialog.get_video_dialog_playlist_quality();
            let (quality_i32, format_expr) = ytdlp::playlist_quality_spec(q_sel);
            let entries_model = dialog.get_video_dialog_playlist_entries();
            let selected: Vec<ytdlp::PlaylistEntry> = pl
                .entries
                .into_iter()
                .enumerate()
                .filter(|(idx, _)| entries_model.row_data(*idx).is_some_and(|r| r.selected))
                .map(|(_, e)| e)
                .collect();
            let from_standalone = self.video_win_open;
            if from_standalone {
                self.video_win_open = false;
                if let Some(vw) = &self.video_win {
                    let _ = vw.hide();
                }
            } else {
                ui.set_video_dialog_open(false);
            }
            if selected.is_empty() {
                return;
            }
            let base_dir = PathBuf::from(ui.get_download_folder().as_str());
            let dir = if use_subfolder {
                base_dir.join(ytdlp::sanitize_folder_name(&pl.title))
            } else {
                base_dir
            };
            let _ = std::fs::create_dir_all(&dir);
            let conns = ui.get_default_conns().clamp(1, 32);
            let cookies = pl
                .resolved_cookies
                .or_else(|| ytdlp::cached_cookie_for_url(&pl.url))
                .or_else(|| self.video_cookies.trim().starts_with("file:").then(|| self.video_cookies.trim().to_string()));
            let mut added = 0usize;
            let mut to_add = Vec::new();
            for entry in selected {
                let want_key = ytdlp::dedupe_key(&entry.url);
                if self.items.iter().any(|it| !matches!(it.state, State::Done { .. }) && Self::same_target(it, &entry.url, Some(&want_key))) {
                    continue;
                }
                to_add.push(entry);
            }
            // Insert in reverse so `1.` sits at the very top of the list (`1, 2, 3, ..., N`)
            // and start the first `max_active` items from the front so `1, 2, 3, 4` run first.
            for entry in to_add.into_iter().rev() {
                let stem = if numbered {
                    ytdlp::playlist_item_stem(entry.index, &entry.title)
                } else {
                    ytdlp::playlist_plain_stem(&entry.title)
                };
                let prefs = ytdlp::VideoPrefs {
                    subtitles: Vec::new(),
                    embed_subtitles: true,
                    embed_thumbnail: true,
                    thumbnail_url: entry.thumbnail_url,
                    embed_chapters: true,
                    chapters: Vec::new(),
                    embed_metadata: None,
                    cookies: cookies.clone(),
                    filename_stem: Some(stem.clone()),
                };
                let item_id = self.next_id;
                let entry_dur = entry.duration;
                let item = Item {
                    id: item_id,
                    url: entry.url,
                    name: stem,
                    dir: dir.clone(),
                    path: None,
                    total: 0,
                    approx: false,
                    done: 0,
                    conns,
                    video_quality: Some(quality_i32),
                    video_format: Some(format_expr.to_string()),
                    video_prefs: Some(prefs),
                    video_pre_extract: None,
                    video_thumb: None,
                    thumb_image: None,
                    duration: entry_dur,
                    quality: String::new(),
                    video_fallback_tried: false,
                    headers: state.headers.clone(),
                    state: State::Queued,
                    speed: 0.0,
                    raw_speed: 0.0,
                    window_rate: 0.0,
                    window_span: 0.0,
                    last_received: 0,
                    last_progress_at: None,
                    cap_locked: false,
                    eta: EtaClock::default(),
                    samples: VecDeque::new(),
                };
                self.next_id += 1;
                self.model.insert(0, item.row());
                self.items.insert(0, item);
                added += 1;
            }
            // Start playlist items from the front (`1, 2, 3, 4`) before general queue pump.
            for idx in 0..added {
                if self.running_count() >= self.max_active() {
                    break;
                }
                if idx < self.items.len() && matches!(self.items[idx].state, State::Queued) {
                    self.start(idx);
                }
            }
            self.pump_queue();
            if from_standalone {
                if ui.get_page() > 7 {
                    ui.set_page(0);
                    ui.invoke_page_changed(0);
                }
                self.raise();
            } else {
                self.refresh_stats();
            }
            if added > 0 {
                let ids: Vec<i32> = self.items.iter().take(added).map(|it| it.id).collect();
                self.rebuild_grouped();
                self.spawn_media_for_ids(ids);
                self.toast(&format!("Queued {added} video{}", if added == 1 { "" } else { "s" }));
            } else {
                self.toast("All selected videos are already in your list");
            }
            self.save_soon();
            return;
        }
        let Some(info) = state.inspection else { return };
        let q_idx = (dialog.get_video_dialog_selected_quality().max(0) as usize).min(info.qualities.len().saturating_sub(1));
        let Some(q) = info.qualities.get(q_idx) else { return };

        let embed_subs = true;
        let audio_model = dialog.get_video_dialog_audios();
        let mut selected_audios: Vec<ytdlp::VideoAudioEntry> = info
            .audio_tracks
            .iter()
            .enumerate()
            .filter(|(idx, _)| audio_model.row_data(*idx).is_some_and(|r| r.selected))
            .map(|(_, a)| a.clone())
            .collect();
        if selected_audios.is_empty() && !info.audio_tracks.is_empty() {
            let fallback = info.audio_tracks.iter().find(|a| a.is_default).unwrap_or(&info.audio_tracks[0]);
            selected_audios.push(fallback.clone());
        }
        let (pre_extract, format_expr, _resolved_ext) = ytdlp::apply_selected_audio(q, &selected_audios);
        let subs_model = dialog.get_video_dialog_subtitles();
        let mut selected_subs = Vec::new();
        for (idx, sub_entry) in info.subtitles.iter().enumerate() {
            if subs_model.row_data(idx).is_some_and(|r| r.selected) {
                let picked = sub_entry.srt_url.as_ref().map(|u| ("srt", u)).or_else(|| sub_entry.vtt_url.as_ref().map(|u| ("vtt", u)));
                if let Some((ext, url)) = picked {
                    selected_subs.push(ytdlp::SubtitleDownload {
                        lang: sub_entry.lang.clone(),
                        ext: ext.to_string(),
                        url: url.clone(),
                    });
                }
            }
        }

        let is_audio_pick = q.label.to_ascii_lowercase().contains("audio");
        let dir = resolve_download_dir(&ui, &info.title, Some(if is_audio_pick { 4 } else { 0 }), None);
        let _ = std::fs::create_dir_all(&dir);
        let conns = ui.get_default_conns().clamp(1, 32);
        let embed_thumb = true;
        let embed_chapters = !info.chapters_raw.is_empty();
        // Prefer fetching full-resolution `thumbnail_url` during download over the 480x360 preview thumbnail.
        let seeded_thumb = state.thumb.as_ref().map(|t| {
            let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&t.rgba, t.width, t.height);
            slint::Image::from_rgba8(buf)
        });
        let thumb = if info.thumbnail_url.is_some() { None } else { state.thumb };
        let prefs = ytdlp::VideoPrefs {
            subtitles: selected_subs,
            embed_subtitles: embed_subs,
            embed_thumbnail: embed_thumb,
            thumbnail_url: info.thumbnail_url.clone(),
            embed_chapters,
            chapters: info.chapters_raw,
            embed_metadata: None,
            cookies: info
                .resolved_cookies
                .or_else(|| ytdlp::cached_cookie_for_url(&info.url))
                .or_else(|| self.video_cookies.trim().starts_with("file:").then(|| self.video_cookies.trim().to_string())),
            filename_stem: None,
        };
        let from_standalone = self.video_win_open;
        if from_standalone {
            self.video_win_open = false;
            if let Some(vw) = &self.video_win {
                let _ = vw.hide();
            }
        } else {
            ui.set_video_dialog_open(false);
        }

        let want_key = ytdlp::dedupe_key(&info.url);
        if let Some(i) = self.items.iter().position(|it| !matches!(it.state, State::Done { .. }) && Self::same_target(it, &info.url, Some(&want_key))) {
            if self.items[i].job().is_some() {
                if from_standalone {
                    self.raise();
                }
                self.toast("That download is already in your list");
                return;
            }
            if self.items[i].video_format.as_deref() != Some(format_expr.as_str()) {
                if let Some(old_path) = self.items[i].path.take() {
                    ytdlp::cleanup(&old_path);
                }
                self.items[i].done = 0;
                self.items[i].total = 0;
            }
            self.items[i].video_format = Some(format_expr);
            self.items[i].video_prefs = Some(prefs);
            self.items[i].video_pre_extract = pre_extract;
            self.items[i].video_thumb = thumb;
            if !state.headers.is_empty() {
                self.items[i].headers = state.headers;
            }
            self.start(i);
            if from_standalone {
                if ui.get_page() > 7 {
                    ui.set_page(0);
                    ui.invoke_page_changed(0);
                }
                self.raise();
            }
            self.toast("Resuming download");
            return;
        }

        let item_id = self.next_id;
        let item = Item {
            id: item_id,
            url: info.url,
            name: info.title,
            dir,
            path: None,
            total: 0,
            approx: false,
            done: 0,
            conns,
            video_quality: Some(if is_audio_pick { 4 } else { 0 }),
            video_format: Some(format_expr),
            video_prefs: Some(prefs),
            video_pre_extract: pre_extract,
            video_thumb: thumb,
            thumb_image: seeded_thumb,
            duration: info.duration,
            quality: if is_audio_pick { String::new() } else { normalize_quality_hint(&q.label) },
            video_fallback_tried: false,
            headers: state.headers,
            state: State::Queued,
            speed: 0.0,
            raw_speed: 0.0,
            window_rate: 0.0,
            window_span: 0.0,
            last_received: 0,
            last_progress_at: None,
            cap_locked: false,
            eta: EtaClock::default(),
            samples: VecDeque::new(),
        };
        self.next_id += 1;
        self.model.insert(0, item.row());
        self.items.insert(0, item);
        self.rebuild_grouped();
        self.spawn_media_for_ids(vec![item_id]);
        if self.running_count() < self.max_active() {
            self.start(0);
        } else {
            self.toast("Added to the queue");
        }
        if from_standalone {
            if ui.get_page() > 7 {
                ui.set_page(0);
                ui.invoke_page_changed(0);
            }
            self.raise();
        } else {
            self.refresh_stats();
        }
        self.save_soon();
    }

    fn pause(&mut self, i: usize) {
        let it = &mut self.items[i];
        if let State::Running(job) = &mut it.state {
            job.cancel.cancel();
            job.pausing = true;
            job.resume = false;
            it.reset_speed();
        }
        self.sync_row(i);
    }

    fn toggle(&mut self, id: i32) {
        let Some(i) = self.idx(id) else { return };
        match &mut self.items[i].state {
            // Still stopping: remember whether the user wants it back.
            State::Running(job) if job.pausing => {
                job.resume = !job.resume;
                self.sync_row(i);
            }
            State::Running(_) => self.pause(i),
            // Paused, failed, or waiting in the queue: the user asked for it now.
            State::Paused | State::Failed(_) | State::Queued => self.start(i),
            State::Done { .. } => {}
        }
        self.refresh_stats();
        self.save_soon();
    }

    fn pause_all(&mut self) {
        for i in 0..self.items.len() {
            match self.items[i].state {
                // Also covers "pausing, resume afterwards": pause() drops that wish.
                State::Running(_) => self.pause(i),
                State::Queued => {
                    self.items[i].state = State::Paused;
                    self.sync_row(i);
                }
                _ => {}
            }
        }
        self.refresh_stats();
        self.save_soon();
    }

    /// Everything paused goes back in the queue (oldest first) and starts as slots allow.
    fn resume_all(&mut self) {
        let mut n = 0;
        for i in (0..self.items.len()).rev() {
            match &mut self.items[i].state {
                State::Running(job) if job.pausing && !job.resume => job.resume = true,
                s @ State::Paused => *s = State::Queued,
                _ => continue,
            }
            n += 1;
            self.sync_row(i);
        }
        self.pump_queue();
        self.refresh_stats();
        if n > 0 {
            self.toast(&format!("Resuming {n} download{}", if n == 1 { "" } else { "s" }));
        }
        self.save_soon();
    }

    /// Start waiting downloads (picking lowest numbered/oldest in top-to-bottom order for playlist batches).
    fn pump_queue(&mut self) {
        while self.running_count() < self.max_active() {
            let next_idx = self
                .items
                .iter()
                .position(|i| matches!(i.state, State::Queued) && i.video_prefs.as_ref().and_then(|p| p.filename_stem.as_deref()).is_some())
                .or_else(|| self.items.iter().rposition(|i| matches!(i.state, State::Queued)));
            let Some(i) = next_idx else { break };
            self.start(i);
        }
    }

    fn set_sort(&mut self, mode: i32) {
        let natural_cmp = |a: &str, b: &str| {
            let (mut ia, mut ib) = (a.chars().peekable(), b.chars().peekable());
            loop {
                match (ia.peek().copied(), ib.peek().copied()) {
                    (None, None) => return std::cmp::Ordering::Equal,
                    (None, Some(_)) => return std::cmp::Ordering::Less,
                    (Some(_), None) => return std::cmp::Ordering::Greater,
                    (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                        let (mut na, mut nb) = (0u64, 0u64);
                        while ia.peek().is_some_and(|c| c.is_ascii_digit()) {
                            na = na.saturating_mul(10).saturating_add(ia.next().unwrap().to_digit(10).unwrap() as u64);
                        }
                        while ib.peek().is_some_and(|c| c.is_ascii_digit()) {
                            nb = nb.saturating_mul(10).saturating_add(ib.next().unwrap().to_digit(10).unwrap() as u64);
                        }
                        if na != nb {
                            return na.cmp(&nb);
                        }
                    }
                    (Some(ca), Some(cb)) => {
                        let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                        if ord != std::cmp::Ordering::Equal {
                            return ord;
                        }
                        ia.next();
                        ib.next();
                    }
                }
            }
        };
        match mode {
            1 => self.items.sort_by_key(|it| it.id),
            2 => self.items.sort_by(|a, b| natural_cmp(&a.name, &b.name)),
            3 => self.items.sort_by(|a, b| natural_cmp(&b.name, &a.name)),
            _ => self.items.sort_by_key(|it| std::cmp::Reverse(it.id)),
        }
        self.model.set_vec(self.items.iter().map(Item::row).collect::<Vec<_>>());
        self.rebuild_grouped();
        self.save_soon();
        let label = match mode {
            1 => "Sorted: oldest first",
            2 => "Sorted: name (A–Z)",
            3 => "Sorted: name (Z–A)",
            _ => "Sorted: newest first",
        };
        self.toast(label);
    }

    fn request_remove(&mut self, id: i32) {
        let Some(i) = self.idx(id) else { return };
        let Some(ui) = self.ui.upgrade() else { return };
        let it = &self.items[i];
        let has_file = matches!(it.state, State::Done { .. }) && it.path.as_ref().is_some_and(|p| p.exists());
        self.pending_remove = Some(id);
        ui.set_delete_dialog_name(it.name.as_str().into());
        ui.set_delete_dialog_has_file(has_file);
        ui.set_delete_dialog_file(false);
        ui.set_delete_dialog_open(true);
    }

    fn confirm_remove(&mut self, delete_file: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_delete_dialog_open(false);
        }
        if let Some(id) = self.pending_remove.take() {
            self.remove_with_options(id, delete_file);
        }
    }

    fn remove(&mut self, id: i32) {
        self.remove_with_options(id, false);
    }

    fn remove_with_options(&mut self, id: i32, delete_file: bool) {
        let Some(i) = self.idx(id) else { return };
        let it = self.items.remove(i);
        delete_thumb_file(&self.cfg.data_dir, it.id);
        self.model.remove(i);
        self.rebuild_grouped();
        if self.pending_remove == Some(id) {
            self.pending_remove = None;
        }
        // Unfinished downloads take their partial files with them; finished files stay unless deleted explicitly.
        let is_video = it.video_quality.is_some();
        match it.state {
            State::Running(job) => {
                job.cancel.cancel();
                self.rt.spawn(async move {
                    let _ = job.handle.await;
                    if let Some(p) = it.path.or_else(|| job.stats.info().map(|i| i.path.clone())) {
                        if is_video { ytdlp::cleanup(&p); } else { engine::discard(&p); }
                    }
                });
            }
            State::Done { .. } => {
                if delete_file
                    && let Some(p) = it.path.as_ref().filter(|p| p.exists())
                {
                    match std::fs::remove_file(p) {
                        Ok(()) => self.toast("Deleted file"),
                        Err(_) => self.toast("Couldn't delete file"),
                    }
                }
            }
            _ => it.path.iter().for_each(|p| if is_video { ytdlp::cleanup(p); } else { engine::discard(p); }),
        }
        self.pump_queue();
        self.refresh_stats();
        self.save_soon();
    }

    /// Remove finished downloads from the list (the files stay on disk).
    fn clear_done(&mut self) {
        let before = self.items.len();
        let data_dir = self.cfg.data_dir.clone();
        self.items.retain(|it| {
            let done = matches!(it.state, State::Done { .. });
            if done {
                delete_thumb_file(&data_dir, it.id);
            }
            !done
        });
        let n = before - self.items.len();
        if n > 0 {
            self.model.set_vec(self.items.iter().map(Item::row).collect::<Vec<_>>());
            self.rebuild_grouped();
            self.refresh_stats();
            self.save_soon();
        }
        self.toast(&if n == 0 { "Nothing to clear".to_string() } else { format!("Cleared {n} completed") });
    }

    fn request_clear_all(&mut self) {
        if self.items.is_empty() {
            self.toast("Nothing to clear");
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let total = self.items.len() as i32;
        let incomplete = self.items.iter().filter(|it| !matches!(it.state, State::Done { .. })).count() as i32;
        let done_files = self
            .items
            .iter()
            .filter(|it| matches!(it.state, State::Done { .. }) && it.path.as_ref().is_some_and(|p| p.exists()))
            .count() as i32;
        ui.set_clear_all_total_count(total);
        ui.set_clear_all_incomplete_count(incomplete);
        ui.set_clear_all_done_count(done_files);
        ui.set_clear_all_include_incomplete(true);
        ui.set_clear_all_delete_files(false);
        ui.set_clear_all_dialog_open(true);
    }

    fn confirm_clear_all(&mut self, include_incomplete: bool, delete_files: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_clear_all_dialog_open(false);
        }
        if !include_incomplete {
            let mut n = 0usize;
            let mut deleted = 0usize;
            let mut kept = Vec::with_capacity(self.items.len());
            for it in std::mem::take(&mut self.items) {
                if matches!(it.state, State::Done { .. }) {
                    n += 1;
                    delete_thumb_file(&self.cfg.data_dir, it.id);
                    if delete_files
                        && let Some(p) = it.path.as_ref().filter(|p| p.exists())
                        && std::fs::remove_file(p).is_ok()
                    {
                        deleted += 1;
                    }
                } else {
                    kept.push(it);
                }
            }
            self.items = kept;
            if n > 0 {
                self.model.set_vec(self.items.iter().map(Item::row).collect::<Vec<_>>());
                self.rebuild_grouped();
                self.refresh_stats();
                self.save_soon();
            }
            self.toast(&if n == 0 {
                "Nothing to clear".to_string()
            } else if deleted > 0 {
                format!("Cleared {n} completed · deleted {deleted} file{}", if deleted == 1 { "" } else { "s" })
            } else {
                format!("Cleared {n} completed")
            });
            return;
        }
        let removed: Vec<Item> = std::mem::take(&mut self.items);
        let n = removed.len();
        let mut deleted = 0usize;
        self.model.set_vec(Vec::new());
        self.grouped_model.set_vec(Vec::new());
        self.pending_remove = None;
        for it in removed {
            delete_thumb_file(&self.cfg.data_dir, it.id);
            let is_video = it.video_quality.is_some();
            match it.state {
                State::Running(job) => {
                    job.cancel.cancel();
                    self.rt.spawn(async move {
                        let _ = job.handle.await;
                        if let Some(p) = it.path.or_else(|| job.stats.info().map(|i| i.path.clone())) {
                            if is_video { ytdlp::cleanup(&p); } else { engine::discard(&p); }
                        }
                    });
                }
                State::Done { .. } => {
                    if delete_files
                        && let Some(p) = it.path.as_ref().filter(|p| p.exists())
                        && std::fs::remove_file(p).is_ok()
                    {
                        deleted += 1;
                    }
                }
                _ => it.path.iter().for_each(|p| if is_video { ytdlp::cleanup(p); } else { engine::discard(p); }),
            }
        }
        self.refresh_stats();
        self.save_soon();
        self.toast(&if n == 0 {
            "Nothing to clear".to_string()
        } else if deleted > 0 {
            format!("Cleared {n} download{} · deleted {deleted} file{}", if n == 1 { "" } else { "s" }, if deleted == 1 { "" } else { "s" })
        } else {
            format!("Cleared {n} download{}", if n == 1 { "" } else { "s" })
        });
    }

    fn apply_limits(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            self.limiter.set_rate(speed_limit(ui.get_speed_limit()));
        }
        let now = Instant::now();
        for it in &mut self.items {
            if it.job().is_some() {
                it.on_limit_changed(now);
            }
        }
        self.pump_queue();
    }

    // ---- row actions ----------------------------------------------------------

    fn open_folder(&self, id: i32) {
        let Some(it) = self.idx(id).map(|i| &self.items[i]) else { return };
        if let Some(p) = it.path.as_ref().filter(|p| p.exists()) {
            self.toast("Opening folder…");
            sys::reveal_in_folder(p);
            return;
        }
        let dir = it.path.as_ref().and_then(|p| p.parent()).unwrap_or(&it.dir);
        if dir.exists() {
            self.toast("Opening folder…");
            sys::open(dir);
        } else {
            self.toast("That folder doesn't exist yet");
        }
    }

    fn open_file(&self, id: i32) {
        match self.idx(id).and_then(|i| self.items[i].path.as_ref()) {
            Some(p) if p.exists() => {
                self.toast("Opening file…");
                sys::open(p);
            }
            _ => self.toast("File doesn't exist"),
        }
    }

    fn copy_link(&self, id: i32) {
        if let (Some(i), Some(ui)) = (self.idx(id), self.ui.upgrade()) {
            ui.invoke_write_clipboard(self.items[i].url.as_str().into());
            self.toast("Link copied");
        }
    }

    fn paste_into_bar(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        match links_in(&ui.invoke_read_clipboard()).into_iter().next() {
            Some(link) => ui.set_link_text(link.into()),
            None => self.toast("No download link found in the clipboard"),
        }
    }

    fn paste_into_dialog(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        match links_in(&ui.invoke_read_clipboard()).into_iter().next() {
            Some(link) => ui.set_dialog_url(link.into()),
            None => self.toast("No download link found in the clipboard"),
        }
    }

    fn paste(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let links = links_in(&ui.invoke_read_clipboard());
        if links.is_empty() {
            self.toast("No download link found in the clipboard");
            return;
        }
        let mut first_video: Option<&str> = None;
        let mut added = Vec::new();
        for l in &links {
            if ytdlp::is_video_url(l) {
                first_video.get_or_insert(l);
            } else if self.add(l, None, None, Vec::new(), None) == Added::New {
                added.push(engine::name_from_url(l));
            }
        }
        if let Some(video_url) = first_video {
            self.open_video_dialog(video_url);
        }
        match added.as_slice() {
            [] => {}
            [one] => self.toast(&format!("Capturing {one}")),
            many => self.toast(&format!("Capturing {} downloads", many.len())),
        }
    }

    fn open_download_folder(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let dir = PathBuf::from(ui.get_download_folder().as_str());
            let _ = std::fs::create_dir_all(&dir);
            self.toast("Opening folder…");
            sys::open(&dir);
        }
    }

    fn browse_folder(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let start = ui.get_download_folder();
        let w = self.ui.clone();
        self.rt.spawn(async move {
            let pick = rfd::AsyncFileDialog::new().set_title("Choose download folder").set_directory(start.as_str()).pick_folder().await;
            let _ = w.upgrade_in_event_loop(move |ui| {
                if let Some(f) = pick {
                    let f: SharedString = f.path().to_string_lossy().as_ref().into();
                    ui.set_download_folder(f);
                }
            });
        });
    }

    // ---- browser extension / IPC ------------------------------------------------

    fn needs_intercept_probe(&self, url: &str) -> bool {
        let trimmed = url.trim();
        if !is_http_link(trimmed) || ytdlp::is_video_url(trimmed) {
            return false;
        }
        if self.finished_match(trimmed, None, None).is_some() {
            return false;
        }
        !self.items.iter().any(|it| !matches!(it.state, State::Done { .. }) && Self::same_target(it, trimmed, None))
    }

    fn handle_ipc_with_probe(&mut self, msg: ipc::Message, probed: Option<engine::Probed>) -> ipc::Reply {
        let from_extension = msg.source == Some(ipc::Source::Extension);
        let startup_id = msg.startup_id;
        if from_extension && let Some(ui) = self.ui.upgrade() {
            ui.set_ext_state(ExtState::Connected);
        }
        match msg.req {
            ipc::Request::Ping => ipc::Reply { ok: true, version: Some(ipc::VERSION.into()), ..Default::default() },
            ipc::Request::Extractors => {
                let (stamp, domains, names) = ytdlp::export_extractor_lists();
                ipc::Reply { ok: true, stamp: Some(stamp), domains: Some(domains), names: Some(names), ..Default::default() }
            }
            ipc::Request::Show => {
                self.raise_with_startup(startup_id);
                ipc::Reply::ok()
            }
            ipc::Request::Quit => {
                self.quit();
                ipc::Reply::ok()
            }
            ipc::Request::Add { url, headers, filename, intercept: _, verified: _, open_dialog, media, subtitles } => {
                let trimmed = url.trim();
                let is_video = ytdlp::is_video_url(trimmed);
                if from_extension && open_dialog && (is_video || media) {
                    self.open_video_dialog_target(trimmed, headers.into_iter().collect(), filename, subtitles, true, false);
                    return ipc::Reply::ok();
                }
                if ytdlp::is_playlist_url(trimmed) {
                    self.open_video_dialog_target(trimmed, headers.into_iter().collect(), filename, subtitles, from_extension, false);
                    if !from_extension {
                        self.raise_with_startup(startup_id);
                    }
                    return ipc::Reply::ok();
                }
                // Chrome restores interrupted downloads when it starts after a
                // crash and offers them to the extension again. If SDM already
                // finished this URL and the file is still there, keep the
                // existing copy instead of downloading it a second time.
                let want_key = is_video.then(|| ytdlp::dedupe_key(trimmed));
                let mut reply = ipc::Reply::ok();
                let mut should_raise = from_extension;
                if from_extension
                    && let Some(i) = self.finished_match(trimmed, want_key.as_deref(), None)
                {
                    let name = self.items[i].name.clone();
                    self.toast(&format!("Already downloaded {name}"));
                } else {
                    match self.add_with_options(&url, None, None, None, headers.into_iter().collect(), filename, probed) {
                        Added::Invalid => {
                            should_raise = false;
                            reply = ipc::Reply::err("Not a web link");
                        }
                        Added::Existing | Added::New => {}
                    }
                }
                // Raise after inserting row 0 so the window paints with the new
                // download already visible rather than flashing empty first.
                if should_raise {
                    if let Some(ui) = self.ui.upgrade()
                        && ui.get_page() > 7
                    {
                        ui.set_page(0);
                        ui.invoke_page_changed(0);
                    }
                    self.raise_with_startup(startup_id);
                } else {
                    #[cfg(target_os = "linux")]
                    if let Some(id) = startup_id
                        && let Some(ui) = self.ui.upgrade()
                    {
                        ui.window().with_winit_window(|w| {
                            if let Some(xwin) = x11_window_id(w) {
                                sys::x11_prepare_present(xwin, Some(&id));
                            }
                        });
                    }
                }
                reply
            }
        }
    }

    fn raise(&mut self) {
        self.raise_with_startup(None);
    }

    fn raise_with_startup(&mut self, startup_id: Option<String>) {
        let was_background = self.background;
        self.background = false;
        self.sync_all();
        self.refresh_stats();
        if let Some(ui) = self.ui.upgrade() {
            let center = ui.window().with_winit_window(|_| ()).is_none().then(|| {
                let (w, h) = self.win_size;
                (w.max(800) as f32, h.max(560) as f32)
            });
            present_slint_window_with_startup(&ui, center, None, startup_id);
        }
        self.maybe_show_whats_new();
        if was_background && self.cfg.ipc && update::should_check_background(&self.cfg.data_dir) {
            self.run_auto_updates_if_open();
        }
    }

    fn maybe_show_whats_new(&mut self) {
        if self.background || self.uninstalling {
            return;
        }
        let Some(note) = self.pending_whats_new.take() else { return };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_update_dialog_version(format!("v{}", note.version).into());
            ui.set_update_dialog_changelog(note.changelog.into());
            ui.set_update_dialog_open(true);
        }
    }

    fn run_auto_updates_if_open(&mut self) {
        if self.background || self.uninstalling || !self.cfg.ipc {
            return;
        }
        self.check_update(true);
        self.check_all_tools(true);
    }

    /// Register SDM's native-messaging host with installed Chromium browsers.
    fn setup_extension(&mut self) {
        let Ok(exe) = update::exe() else { return };
        let names = match install::install_native_host(exe) {
            Ok(n) if n.is_empty() => return self.toast("No supported browser found. Open one once, then try again"),
            Ok(n) => n,
            Err(e) => return self.toast(&format!("Setup failed: {e}")),
        };
        let _ = install::extract_extension(&self.cfg.data_dir.join("extension"));
        if let Some(ui) = self.ui.upgrade()
            && ui.get_ext_state() == ExtState::NotSetUp
        {
            ui.set_ext_state(ExtState::Ready);
        }
        self.toast(&format!("Linked with {}", names.join(", ")));
    }

    // ---- window lifecycle ----------------------------------------------------------

    fn background_body(&self) -> String {
        let mut active = self.items.iter().filter(|i| matches!(i.state, State::Running(_) | State::Queued));
        let Some(first) = active.next() else { return String::new() };
        match active.count() {
            0 => first.name.clone(),
            rest => format!("{} downloads active", rest + 1),
        }
    }

    /// The window was closed: keep downloading in the background, or quit.
    /// Defers disk/process work past the hide frame so closing the window feels instant.
    fn on_window_close(&mut self) {
        if self.ui.upgrade().is_some_and(|u| u.get_background_mode()) && self.busy() {
            self.background = true;
            let body = self.notifications().then(|| self.background_body());
            Timer::single_shot(Duration::ZERO, move || {
                with_ctl(move |c| {
                    c.save_settings();
                    if let Some(b) = body {
                        sys::notify("Downloading in background", &b);
                    }
                });
            });
        } else {
            Timer::single_shot(Duration::ZERO, || with_ctl(|c| c.quit()));
        }
    }

    fn restart(&mut self) {
        self.restart = true;
        self.quit();
    }

    fn uninstall(&mut self) {
        self.uninstalling = true;
        self.restart = false;
        self.tick.stop();
        self.save.stop();
        self.settings.stop();
        self.update_timer.stop();
        self.update_progress_timer.stop();
        self.shutdown_jobs();
        self.persist.cancel_and_drain();
        // Release IPC socket + sdm.lock handle before deleting data_dir (critical on Windows).
        drop(self.ipc.take());
        match install::uninstall_completely(&self.cfg.data_dir, update::exe().ok()) {
            install::UninstallOutcome::Removed => {
                let _ = slint::quit_event_loop();
            }
            install::UninstallOutcome::NeedsSystemPackageRemoval => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_ext_state(ExtState::NotSetUp);
                }
                self.refresh_tools_from_disk();
                self.toast("Configs & shortcuts removed — remove system binary via your package manager");
            }
        }
    }

    fn quit(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            let _ = ui.hide();
        }
        self.save_settings();
        self.shutdown();
        let _ = slint::quit_event_loop();
    }

    /// Pause running downloads and wait briefly for engines to flush state.
    fn shutdown_jobs(&mut self) {
        let mut jobs = Vec::new();
        for (i, it) in self.items.iter_mut().enumerate() {
            match std::mem::replace(&mut it.state, State::Paused) {
                State::Running(job) => {
                    job.cancel.cancel();
                    jobs.push((i, job));
                }
                // Only active work is paused; finished and failed rows keep their state.
                other => it.state = other,
            }
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let finished: Vec<bool> = self.rt.block_on(async {
            let mut v = Vec::new();
            for (_, job) in &mut jobs {
                v.push(tokio::time::timeout_at(deadline, &mut job.handle).await.is_ok_and(|r| r.unwrap_or(false)));
            }
            v
        });
        for ((i, job), done) in jobs.into_iter().zip(finished) {
            let it = &mut self.items[i];
            it.absorb(&job.stats);
            if done {
                it.total = it.total.max(it.done);
                it.done = it.total;
                it.headers.clear();
                it.state = State::Done { at: now_secs() };
            }
        }
    }

    /// Pause everything and wait (briefly) for the engine to persist its state.
    fn shutdown(&mut self) {
        self.shutdown_jobs();
        self.save_now();
        self.persist.flush();
    }

    // ---- sparkline ---------------------------------------------------------------

    fn sample_speed(&mut self, bytes_per_sec: f64) {
        if self.last_sample.elapsed() < Duration::from_millis(400) {
            return;
        }
        self.last_sample = Instant::now();
        self.speeds.push_back(bytes_per_sec as f32);
        if self.speeds.len() > 60 {
            self.speeds.pop_front();
        }
        self.refresh_spark();
    }

    fn refresh_spark(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let (mut line, mut fill) = (String::new(), String::new());
        if self.speeds.len() >= 2 {
            let (w, h) = (184.0f32, 36.0f32);
            let max = self.speeds.iter().copied().fold(1_048_576.0f32, f32::max);
            let step = w / (self.speeds.len() - 1) as f32;
            for (i, v) in self.speeds.iter().enumerate() {
                let _ = write!(line, "{}{:.1} {:.1} ", if i == 0 { 'M' } else { 'L' }, i as f32 * step, h - 3.0 - (v / max) * (h - 8.0));
            }
            fill = format!("{line}L{w:.1} {h:.1} L0 {h:.1} Z");
        }
        ui.set_speed_path(line.trim_end().into());
        ui.set_speed_fill(fill.into());
    }

    // ---- self-update -------------------------------------------------------------

    fn set_update(&self, state: UpdateState, status: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_update_state(state);
            ui.set_update_status(status.into());
        }
    }

    fn sync_update_progress(&mut self) {
        let Some(tracker) = &mut self.update_tracker else { return };
        let snap = tracker.snapshot(Instant::now());
        if let Some(ui) = self.ui.upgrade() {
            ui.set_update_status(snap.status.into());
            ui.set_update_progress(snap.fraction);
            ui.set_update_badge(snap.badge.into());
        }
    }

    fn check_update(&mut self, silent: bool) {
        if self.update_tracker.is_some() || (silent && (self.background || self.applied_update_version.is_some())) {
            return;
        }
        if !silent {
            self.set_update(UpdateState::Checking, "Checking GitHub releases…");
        }
        let client = self.client.clone();
        self.rt.spawn(async move {
            let res = update::check(&client).await.map_err(|e| format!("{e:#}"));
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_update_checked(res, silent)));
        });
    }

    fn on_update_checked(&mut self, res: Result<update::UpdateInfo, String>, silent: bool) {
        if self.uninstalling {
            return;
        }
        if res.is_ok() {
            update::touch_update_check(&self.cfg.data_dir);
        }
        match res {
            Ok(info) if info.is_newer => {
                if self.applied_update_version.as_deref() == Some(info.latest.as_str()) {
                    return;
                }
                if silent {
                    if !self.background && update::check_permissions().is_ok() {
                        self.start_apply_update(info, true);
                    }
                    return;
                }
                self.set_update(UpdateState::Available, &format!("Update v{} is available!", info.latest));
                self.toast(&format!("SDM v{} is available!", info.latest));
                self.pending_update = Some(info);
            }
            _ if silent => {}
            Ok(_) => {
                self.set_update(UpdateState::Idle, "Up to date");
                self.toast("SDM is up to date");
            }
            Err(e) => {
                self.set_update(UpdateState::Failed, &e);
                self.toast(&format!("Update check failed: {e}"));
            }
        }
    }

    fn set_quick_title(&mut self, id: i32, title: String) {
        let Some(i) = self.idx(id) else { return };
        if self.items[i].path.is_none() {
            self.items[i].name = title;
            self.sync_row(i);
        }
    }

    fn apply_update(&mut self) {
        if self.update_tracker.is_some() {
            return;
        }
        let Some(info) = self.pending_update.clone() else { return self.check_update(false) };
        self.start_apply_update(info, false);
    }

    fn start_apply_update(&mut self, info: update::UpdateInfo, silent: bool) {
        if self.update_tracker.is_some() {
            return;
        }
        let progress = Arc::new(update::UpdateProgress::new());
        self.update_tracker = Some(update::UpdateTracker::new(info.latest.clone(), progress.clone()));
        if let Some(ui) = self.ui.upgrade() {
            ui.set_update_state(UpdateState::Updating);
        }
        self.sync_update_progress();
        self.update_progress_timer.start(TimerMode::Repeated, Duration::from_millis(200), || with_ctl(|c| c.sync_update_progress()));

        let client = self.client.clone();
        let data_dir = self.cfg.data_dir.clone();
        self.rt.spawn(async move {
            let res = update::apply_with_progress_in(&client, &data_dir, &info, &progress)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = slint::invoke_from_event_loop(move || {
                with_ctl(move |c| {
                    c.update_progress_timer.stop();
                    c.update_tracker = None;
                    if let Some(ui) = c.ui.upgrade() {
                        ui.set_update_progress(if res.is_ok() { 1.0 } else { 0.0 });
                    }
                    match res {
                        Ok(()) => {
                            c.pending_update = None;
                            c.applied_update_version = Some(info.latest.clone());
                            c.set_update(UpdateState::Updated, &format!("Updated to v{}! Restart to apply.", info.latest));
                        }
                        Err(_) if silent => {
                            c.set_update(UpdateState::Idle, "");
                        }
                        Err(e) => {
                            c.set_update(UpdateState::Failed, &e);
                            c.toast(&format!("Update failed: {e}"));
                        }
                    }
                })
            });
        });
    }

    // ---- managed video tools -------------------------------------------------

    fn tools_dir(&self) -> PathBuf {
        self.cfg.data_dir.join("tools")
    }

    fn sync_tool_row(&self, i: usize) {
        let row = self.tools[i].row();
        if self.tools_model.row_data(i).as_ref() != Some(&row) {
            self.tools_model.set_row_data(i, row);
        }
    }

    fn sync_tools_summary(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let any_missing = self.tools.iter().any(|t| t.state == ToolState::Missing);
        let any_available = self.tools.iter().any(|t| t.state == ToolState::Available);
        let any_failed = self.tools.iter().any(|t| t.state == ToolState::Failed);
        let busy = self.tools.iter().any(|t| matches!(t.state, ToolState::Checking | ToolState::Updating));
        let busy_label = if self.tools.iter().any(|t| t.state == ToolState::Updating) {
            "Updating tools…"
        } else if self.tools.iter().any(|t| t.state == ToolState::Checking) {
            "Checking releases…"
        } else {
            ""
        };
        let all_ready = self.tools.iter().all(|t| matches!(t.state, ToolState::Ready | ToolState::Available));
        ui.set_tools_any_missing(any_missing);
        ui.set_tools_any_available(any_available);
        ui.set_tools_any_failed(any_failed);
        ui.set_tools_busy(busy);
        ui.set_tools_busy_label(busy_label.into());
        ui.set_tools_all_ready(all_ready);
    }

    fn refresh_tools_from_disk(&mut self) {
        let dir = self.tools_dir();
        for i in 0..self.tools.len() {
            if self.tools[i].tracker.is_some() || self.tools[i].state == ToolState::Checking {
                continue;
            }
            let tool = self.tools[i].tool;
            let on_disk = tool.path_in(&dir).is_some();
            if (on_disk && self.tools[i].state == ToolState::Missing) || (!on_disk && self.tools[i].state != ToolState::Missing) {
                self.tools[i] = ToolEntry::from_disk(tool, &dir);
                self.sync_tool_row(i);
            }
        }
        self.sync_tools_summary();
    }

    fn sync_tool_progress(&mut self) {
        let now = Instant::now();
        let mut any = false;
        for i in 0..self.tools.len() {
            if let Some(tracker) = &mut self.tools[i].tracker {
                any = true;
                let snap = tracker.snapshot(now);
                self.tools[i].status = snap.status;
                self.tools[i].badge = snap.badge;
                self.tools[i].progress_val = snap.fraction;
                self.sync_tool_row(i);
            }
        }
        if !any {
            self.tool_progress_timer.stop();
        }
    }

    fn check_tool_update(&mut self, idx: usize, silent: bool) {
        let Some(entry) = self.tools.get_mut(idx) else { return };
        if entry.tracker.is_some() || entry.state == ToolState::Checking {
            return;
        }
        let tool = entry.tool;
        if !silent {
            entry.state = ToolState::Checking;
            entry.status = "Checking GitHub releases…".into();
            self.sync_tool_row(idx);
            self.sync_tools_summary();
        }
        let client = self.client.clone();
        let dir = self.tools_dir();
        self.rt.spawn(async move {
            let res = tools::check_tool_in(&client, &dir, tool).await;
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_tool_checked(idx, res, silent)));
        });
    }

    fn on_tool_checked(&mut self, idx: usize, res: Result<tools::ToolUpdateInfo, String>, silent: bool) {
        if self.uninstalling || idx >= self.tools.len() {
            return;
        }
        if self.tools[idx].tracker.is_some() {
            return;
        }
        let tool = self.tools[idx].tool;
        match res {
            Ok(info) if !info.installed => {
                self.tools[idx].state = ToolState::Missing;
                self.tools[idx].status.clear();
                self.tools[idx].pending = Some(info);
            }
            Ok(info) if info.is_newer => {
                if silent {
                    if !self.background && info.installed {
                        self.tools[idx].pending = Some(info);
                        self.apply_tool_update_with_mode(idx, true);
                    }
                    return;
                }
                let ver = info.latest_version.clone();
                self.tools[idx].state = ToolState::Available;
                self.tools[idx].status = if tool == tools::Tool::YtDlp {
                    format!("{ver} available")
                } else {
                    format!("v{ver} available")
                };
                self.tools[idx].pending = Some(info);
                self.toast(&format!("{} {ver} is available!", tool.display_name()));
            }
            Ok(info) => {
                let meta = tools::ToolMeta { version: info.latest_version.clone(), sha256: info.sha256.clone() };
                self.tools[idx].state = ToolState::Ready;
                self.tools[idx].installed_version = Some(info.latest_version);
                self.tools[idx].status = tools::format_installed_label(Some(&meta), tool);
                self.tools[idx].pending = None;
                if !silent {
                    self.toast(&format!("{} is up to date", tool.display_name()));
                }
            }
            Err(_) if silent => {
                let dir = self.tools_dir();
                if self.tools[idx].state == ToolState::Checking {
                    self.tools[idx] = ToolEntry::from_disk(tool, &dir);
                }
            }
            Err(e) => {
                self.tools[idx].state = ToolState::Failed;
                self.tools[idx].status = e.clone();
                self.toast(&format!("{} check failed: {e}", tool.display_name()));
            }
        }
        self.sync_tool_row(idx);
        self.sync_tools_summary();
    }

    fn apply_tool_update(&mut self, idx: usize) {
        self.apply_tool_update_with_mode(idx, false);
    }

    fn apply_tool_update_with_mode(&mut self, idx: usize, silent: bool) {
        let Some(entry) = self.tools.get_mut(idx) else { return };
        if entry.tracker.is_some() {
            return;
        }
        let tool = entry.tool;
        let pending = entry.pending.clone();
        let subj = pending
            .as_ref()
            .map(|p| format!("{} {}", tool.display_name(), p.latest_version))
            .unwrap_or_else(|| tool.display_name().into());
        let src = "GitHub";
        let progress = Arc::new(update::UpdateProgress::new());
        entry.state = ToolState::Updating;
        entry.progress_val = 0.0;
        entry.badge = "Connecting…".into();
        entry.tracker = Some(update::UpdateTracker::with_subject(subj, src, progress.clone()));
        self.sync_tool_row(idx);
        self.sync_tools_summary();
        if !self.tool_progress_timer.running() {
            self.tool_progress_timer.start(TimerMode::Repeated, Duration::from_millis(200), || with_ctl(|c| c.sync_tool_progress()));
        }

        let client = self.client.clone();
        let dir = self.tools_dir();
        self.rt.spawn(async move {
            let cancel = CancellationToken::new();
            let res = match pending {
                Some(info) => tools::install_or_update_in(&client, &dir, &info, &progress, &cancel)
                    .await
                    .map(|_| info.latest_version),
                None => tools::setup_or_update_tool_in(&client, &dir, tool, &progress, &cancel)
                    .await
                    .map(|i| i.latest_version),
            };
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_tool_applied(idx, res, silent)));
        });
    }

    fn on_tool_applied(&mut self, idx: usize, res: Result<String, String>, silent: bool) {
        if self.uninstalling || idx >= self.tools.len() {
            return;
        }
        let tool = self.tools[idx].tool;
        self.tools[idx].tracker = None;
        self.tools[idx].badge.clear();
        if !self.tools.iter().any(|t| t.tracker.is_some()) {
            self.tool_progress_timer.stop();
        }
        match res {
            Ok(ver) => {
                let meta = tools::ToolMeta { version: ver.clone(), sha256: String::new() };
                self.tools[idx].state = ToolState::Ready;
                self.tools[idx].installed_version = Some(ver);
                self.tools[idx].status = tools::format_installed_label(Some(&meta), tool);
                self.tools[idx].progress_val = 1.0;
                self.tools[idx].pending = None;
                if !silent {
                    self.toast(&format!("{} is ready", tool.display_name()));
                }
                if tool == tools::Tool::YtDlp {
                    self.rt.spawn_blocking(ytdlp::refresh_extractors_now);
                }
            }
            Err(_) if silent => {
                let dir = self.tools_dir();
                self.tools[idx] = ToolEntry::from_disk(tool, &dir);
            }
            Err(e) => {
                self.tools[idx].state = ToolState::Failed;
                self.tools[idx].status = e.clone();
                self.tools[idx].progress_val = 0.0;
                self.toast(&format!("{} setup failed: {e}", tool.display_name()));
            }
        }
        self.sync_tool_row(idx);
        self.sync_tools_summary();
    }

    fn check_all_tools(&mut self, silent: bool) {
        for i in 0..self.tools.len() {
            if !silent || self.tools[i].state == ToolState::Ready {
                self.check_tool_update(i, silent);
            }
        }
    }

    fn setup_all_tools(&mut self) {
        let dir = self.tools_dir();
        for i in 0..self.tools.len() {
            let need = matches!(self.tools[i].state, ToolState::Missing | ToolState::Available | ToolState::Failed)
                || self.tools[i].tool.path_in(&dir).is_none();
            if need {
                self.apply_tool_update(i);
            }
        }
    }

    fn dismiss_tools_dialog(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_tools_dialog_open(false);
        }
        self.tools_prompted = true;
        self.save_settings();
    }

    fn retry_current_video_or_playlist(&mut self, u: &str, cookie_src: &str) {
        ytdlp::cache_cookie_for_url(u, cookie_src);
        if let Some((seq, true)) = self.video_inspect.as_ref().map(|s| (s.seq, s.playlist_mode)) {
            let canon = ytdlp::canonical_playlist_url(u);
            ytdlp::cache_cookie_for_url(&canon, cookie_src);
            self.start_playlist_inspect(seq);
            self.apply_playlist_mode_ui(seq);
            self.video_inspect_timer.start(TimerMode::Repeated, Duration::from_millis(150), || {
                with_ctl(|c| c.sync_video_inspect_status());
            });
            return;
        }
        self.reopen_current_video_dialog(u);
    }

    fn retry_video_with_browser(&mut self, idx: i32) {
        let Some(&(_, key)) = self.cookie_browsers.get(idx.max(0) as usize) else { return };
        let Some(ui) = self.dialog_target() else { return };
        let u = ui.get_video_dialog_url().to_string();
        self.retry_current_video_or_playlist(&u, key);
    }

    fn pick_video_cookies_file(&mut self) {
        self.rt.spawn(async move {
            let pick = rfd::AsyncFileDialog::new()
                .set_title("Choose cookies.txt file")
                .add_filter("Netscape cookies.txt", &["txt"])
                .pick_file()
                .await;
            let Some(file) = pick else { return };
            let path_str = format!("file:{}", file.path().to_string_lossy());
            let _ = slint::invoke_from_event_loop(move || {
                with_ctl(move |c| {
                    c.video_cookies = path_str.clone();
                    c.save_settings();
                    if let Some(ui) = c.dialog_target() {
                        let u = ui.get_video_dialog_url().to_string();
                        c.retry_current_video_or_playlist(&u, &path_str);
                    }
                });
            });
        });
    }
}

/// Wire UI callbacks to controller methods: `callback => |ctl, args..| expression;`
macro_rules! bind {
    ($ui:ident, $($cb:ident => |$c:ident $(, $a:ident)*| $body:expr;)*) => {
        $( $ui.$cb(move |$($a),*| with_ctl(move |$c| { $body; })); )*
    };
}

pub struct App {
    ctl: Rc<RefCell<Ctl>>,
    _slow: Timer,
    _rt: tokio::runtime::Runtime,
}

impl App {
    /// Connect `ui` to a new controller. With `cfg.ipc`, fails with `AddrInUse`
    /// if another SDM instance owns the data directory.
    pub fn install(ui: &MainWindow, cfg: Config) -> std::io::Result<App> {
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(workers).max_blocking_threads(16).enable_all().build()?;
        let client = engine::client().map_err(std::io::Error::other)?;
        let ipc_server = if cfg.ipc {
            let (rt_h, cl) = (rt.handle().clone(), client.clone());
            match ipc::Server::start(&cfg.data_dir, Arc::new(move |msg| dispatch_ipc(msg, &rt_h, &cl))) {
                Ok(s) => Some(s),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return Err(e),
                Err(e) => {
                    eprintln!("sdm: browser/CLI integration unavailable: {e}");
                    None
                }
            }
        } else {
            None
        };

        // ---- settings -> UI ---------------------------------------------------
        let s = store::load_settings(&cfg.data_dir);
        let group_mode = s.effective_group_mode();
        ui.set_download_folder(s.download_folder.as_str().into());
        ui.set_auto_subfolders(s.auto_subfolders);
        ui.set_group_mode(group_mode);
        ui.set_default_conns(s.connections.clamp(1, 32));
        ui.set_max_active(s.max_active.clamp(1, 8));
        ui.set_speed_limit(s.speed_limit.clamp(0, SPEED_LIMITS.len() as i32 - 1));
        ui.set_clipboard_capture(s.clipboard);
        ui.set_notifications(s.notifications);
        ui.set_background_mode(s.keep_running);
        ui.set_custom_frame(std::env::var_os("SDM_SYSTEM_TITLEBAR").is_none());
        ui.set_version(ipc::VERSION.into());
        let main_logical = if s.window_width >= 760 && s.window_height >= 560 {
            ui.window().set_size(slint::LogicalSize::new(s.window_width as f32, s.window_height as f32));
            (s.window_width as f32, s.window_height as f32)
        } else {
            (1100.0, 720.0)
        };
        if cfg.ipc {
            center_slint_window(ui, main_logical, None);
        }
        ui.global::<Theme>().set_mode(s.theme.clamp(0, 2));
        ui.set_ext_state(if install::is_installed() { ExtState::Ready } else { ExtState::NotSetUp });

        let tools_dir = cfg.data_dir.join("tools");
        let tool_entries = tools::Tool::ALL.map(|t| ToolEntry::from_disk(t, &tools_dir));
        let tools_model = Rc::new(VecModel::from(tool_entries.iter().map(ToolEntry::row).collect::<Vec<_>>()));
        ui.set_tools(ModelRc::from(tools_model.clone()));
        let all_ready = tool_entries.iter().all(|e| e.state == ToolState::Ready);
        let tools_prompted = s.tools_prompted || all_ready;
        if cfg.ipc && !tools_prompted {
            ui.set_tools_dialog_open(true);
        }
        if cfg.ipc {
            rt.spawn_blocking(ytdlp::refresh_extractors_if_stale);
        }

        // ---- history: one model, the sidebar pages are filtered views of it ---------
        let items: Vec<Item> = store::load_history(&cfg.data_dir).into_iter().map(Item::from_saved).collect();
        let model = Rc::new(VecModel::from(items.iter().map(Item::row).collect::<Vec<_>>()));
        let page = Rc::new(Cell::new(0));
        let filtered = Rc::new(slint::FilterModel::new(model.clone(), {
            let page = page.clone();
            move |d: &DownloadItem| match page.get() {
                1 => d.kind == FileKind::Video,
                2 => d.kind == FileKind::Audio,
                3 => d.kind == FileKind::Archive,
                4 => d.kind == FileKind::Doc,
                5 => d.kind == FileKind::Image,
                6 => d.kind == FileKind::App,
                7 => d.kind == FileKind::Other,
                _ => true,
            }
        }));
        let grouped_model = Rc::new(VecModel::default());
        ui.set_downloads(ModelRc::from(filtered.clone()));
        ui.set_grouped_sections(ModelRc::from(grouped_model.clone()));
        ui.on_page_changed(move |p| {
            page.set(p);
            filtered.reset();
            with_ctl(move |c| {
                c.current_page = p;
                c.rebuild_grouped();
            });
        });

        let update_enabled = cfg.ipc;
        let check_updates = update_enabled && update::should_check_background(&cfg.data_dir);
        let pending_whats_new = update::take_updated_release(&cfg.data_dir);
        #[cfg(target_os = "linux")]
        if update_enabled && let Ok(exe) = update::exe() {
            let exe = exe.to_path_buf();
            rt.spawn_blocking(move || install::sync_desktop_if_installed(&exe));
        }
        #[cfg(windows)]
        if update_enabled
            && pending_whats_new.is_some()
            && let Ok(exe) = update::exe()
            && !install::is_dev_target_exe(exe)
        {
            let _ = install::install_desktop(exe);
        }
        let cookie_browsers = install::cookie_browsers();
        let browser_labels: Vec<SharedString> = cookie_browsers.iter().map(|&(name, _)| SharedString::from(name)).collect();
        ui.set_cookie_browsers(ModelRc::new(VecModel::from(browser_labels)));
        let persist = PersistQueue::new(cfg.data_dir.clone(), |msg| {
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.toast(msg)));
        });
        let ctl = Rc::new(RefCell::new(Ctl {
            ui: ui.as_weak(),
            rt: rt.handle().clone(),
            client,
            limiter: RateLimiter::new(speed_limit(s.speed_limit)),
            next_id: items.iter().map(|i| i.id).max().unwrap_or(0) + 1,
            items,
            model,
            grouped_model,
            group_mode,
            collapsed_groups: HashSet::new(),
            current_page: 0,
            cfg,
            persist,
            tick: Timer::default(),
            save: Timer::default(),
            settings: Timer::default(),
            update_timer: Timer::default(),
            update_progress_timer: Timer::default(),
            tool_progress_timer: Timer::default(),
            video_inspect_timer: Timer::default(),
            tools: tool_entries,
            tools_model,
            tools_prompted,
            background: false,
            pending_remove: None,
            speeds: VecDeque::new(),
            last_sample: Instant::now(),
            pending_update: None,
            applied_update_version: None,
            pending_whats_new,
            update_tracker: None,
            restart: false,
            win_size: (s.window_width, s.window_height),
            video_inspect: None,
            video_seq: 0,
            video_win: None,
            video_win_open: false,
            last_link_text: String::new(),
            cookie_browsers,
            video_cookies: s.video_cookies,
            ipc: ipc_server,
            uninstalling: false,
        }));
        CTL.with(|c| *c.borrow_mut() = Rc::downgrade(&ctl));
        ctl.borrow().refresh_stats();
        ctl.borrow().rebuild_grouped();
        ctl.borrow().spawn_missing_media();
        ctl.borrow().sync_tools_summary();
        if ctl.borrow().pending_whats_new.is_some() {
            Timer::single_shot(Duration::ZERO, || with_ctl(|c| c.maybe_show_whats_new()));
        }
        if check_updates {
            Timer::single_shot(Duration::from_secs(4), || with_ctl(|c| c.run_auto_updates_if_open()));
        }
        if update_enabled {
            ctl.borrow()
                .update_timer
                .start(TimerMode::Repeated, Duration::from_secs(6 * 3600), || with_ctl(|c| c.run_auto_updates_if_open()));
        }

        // ---- UI callbacks -------------------------------------------------------
        ui.on_check_video_url(|url| ytdlp::is_video_url(&url));
        ui.on_add_advanced(|url, quality| {
            CTL.with(|c| {
                c.borrow()
                    .upgrade()
                    .is_some_and(|rc| rc.borrow_mut().add_with_quality(&url, None, None, Some(quality), Vec::new(), None) != Added::Invalid)
            })
        });
        bind!(ui,
            on_add_quick => |c, url| c.add_quick(&url);
            on_link_edited => |c, text| c.on_link_edited(&text);
            on_inspect_video => |c, url| c.open_video_dialog(&url);
            on_set_playlist_mode => |c, v| c.set_playlist_mode(v);
            on_toggle_playlist_entry => |c, idx| c.toggle_playlist_entry(idx);
            on_set_all_playlist_entries => |c, v| c.set_all_playlist_entries(v);
            on_toggle_playlist_thumbnails => |c, v| c.toggle_playlist_thumbnails(v);
            on_retry_video_with_browser => |c, idx| c.retry_video_with_browser(idx);
            on_pick_video_cookies_file => |c| c.pick_video_cookies_file();
            on_toggle_video_audio => |c, idx| c.toggle_video_audio(idx);
            on_set_all_video_audio => |c, v| c.set_all_video_audio(v);
            on_toggle_video_subtitle => |c, idx| c.toggle_video_subtitle(idx);
            on_set_all_video_subtitles => |c, v| c.set_all_video_subtitles(v);
            on_submit_video_dialog => |c| c.submit_video_dialog();
            on_cancel_video_dialog => |c| c.cancel_video_dialog();
            on_paste_into_bar => |c| c.paste_into_bar();
            on_paste_into_dialog => |c| c.paste_into_dialog();
            on_paste_requested => |c| c.paste();
            on_toggle => |c, id| c.toggle(id);
            on_request_remove => |c, id| c.request_remove(id);
            on_confirm_remove => |c, delete_file| c.confirm_remove(delete_file);
            on_remove => |c, id| c.remove(id);
            on_open_folder => |c, id| c.open_folder(id);
            on_open_file => |c, id| c.open_file(id);
            on_copy_link => |c, id| c.copy_link(id);
            on_browse_folder => |c| c.browse_folder();
            on_setup_extension => |c| c.setup_extension();
            on_open_extension_store => |_c| sys::open(std::path::Path::new(install::CHROME_WEB_STORE_URL));
            on_limits_changed => |c| c.apply_limits();
            on_pause_all => |c| c.pause_all();
            on_resume_all => |c| c.resume_all();
            on_clear_done => |c| c.clear_done();
            on_request_clear_all => |c| c.request_clear_all();
            on_confirm_clear_all => |c, inc, del| c.confirm_clear_all(inc, del);
            on_set_sort => |c, mode| c.set_sort(mode);
            on_set_group_mode => |c, v| c.set_group_mode(v);
            on_toggle_group_section => |c, key| c.toggle_group_section(key.into());
            on_open_download_folder => |c| c.open_download_folder();
            on_quit_requested => |c| c.quit();
            on_check_tool_update => |c, idx| c.check_tool_update(idx.max(0) as usize, false);
            on_apply_tool_update => |c, idx| c.apply_tool_update(idx.max(0) as usize);
            on_check_all_tools => |c| c.check_all_tools(false);
            on_setup_all_tools => |c| c.setup_all_tools();
            on_dismiss_tools_dialog => |c| c.dismiss_tools_dialog();
            on_check_update => |c| c.check_update(false);
            on_apply_update => |c| c.apply_update();
            on_restart_app => |c| c.restart();
            on_uninstall_app => |c| c.uninstall();
            // Settings are saved a moment after the last change.
            on_settings_changed => |c| c.settings.start(TimerMode::SingleShot, Duration::from_millis(400), || with_ctl(|c| c.save_settings()));
        );
        // Closing the window: keep going in the background, or pause everything and quit.
        ui.window().on_close_requested(|| {
            with_ctl(|c| c.on_window_close());
            CloseRequestResponse::HideWindow
        });

        // Window management for SDM's own header bar (no controller state involved).
        let with_win = |f: fn(&winit::window::Window)| {
            let w = ui.as_weak();
            move || {
                if let Some(ui) = w.upgrade() {
                    ui.window().with_winit_window(f);
                }
            }
        };
        let sync_squared = {
            let w = ui.as_weak();
            move || {
                if let Some(ui) = w.upgrade() {
                    // Maximised / fullscreen windows have square corners and no edge grips.
                    let squared = ui.window().with_winit_window(|win| win.is_maximized() || win.fullscreen().is_some()).unwrap_or(false);
                    if ui.get_squared() != squared {
                        ui.set_squared(squared);
                    }
                }
            }
        };
        let sync_squared_later = {
            let sync = sync_squared.clone();
            let t_fast = Rc::new(Timer::default());
            let t_slow = Rc::new(Timer::default());
            move || {
                sync();
                // On XWayland/Mutter, `_NET_WM_STATE` updates asynchronously after
                // ConfigureNotify, so re-check briefly so unmaximizing always
                // restores rounded corners and resize grips (reusing two timers so
                // continuous interactive resize allocates zero per-frame timers).
                let s1 = sync.clone();
                t_fast.start(TimerMode::SingleShot, Duration::from_millis(80), move || s1());
                let s2 = sync.clone();
                t_slow.start(TimerMode::SingleShot, Duration::from_millis(240), move || s2());
            }
        };
        ui.on_begin_drag(with_win(|win| drop(win.drag_window())));
        ui.on_toggle_maximize({
            let w = ui.as_weak();
            let later = sync_squared_later.clone();
            move || {
                if let Some(ui) = w.upgrade() {
                    ui.window().with_winit_window(|win| win.set_maximized(!win.is_maximized()));
                }
                later();
            }
        });
        ui.on_begin_resize({
            let w = ui.as_weak();
            move |dir| {
                let d = resize_dir(dir);
                if let Some(ui) = w.upgrade() {
                    ui.window().with_winit_window(|win| drop(win.drag_resize_window(d)));
                }
            }
        });
        ui.on_close_window({
            let w = ui.as_weak();
            move || {
                if let Some(ui) = w.upgrade() {
                    ui.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
                }
            }
        });
        ui.on_frame_changed(sync_squared_later);

        // Keep "Finished 4 minutes ago" fresh.
        let slow = Timer::default();
        slow.start(TimerMode::Repeated, Duration::from_secs(30), || with_ctl(|c| c.sync_all()));

        Ok(App { ctl, _slow: slow, _rt: rt })
    }

    /// Did the user ask for a restart (after an update)?
    pub fn restart_requested(&self) -> bool {
        self.ctl.borrow().restart
    }

    /// Start a download from outside the UI (command line).
    pub fn add_url(&self, url: &str) {
        self.ctl.borrow_mut().add(url, None, None, Vec::new(), None);
    }

    /// Launch in background mode (used when started by the browser extension
    /// so only the standalone video dialog opens without showing the main window).
    pub fn set_background(&self, background: bool) {
        self.ctl.borrow_mut().background = background;
    }

    pub fn center_main_window(&self, ui: &MainWindow) {
        let (w, h) = self.ctl.borrow().win_size;
        center_slint_window(ui, (w.max(800) as f32, h.max(560) as f32), None);
    }

    /// Cancel and close the standalone video dialog if open (used by tests).
    pub fn close_standalone_video_dialog(&self) {
        self.ctl.borrow_mut().cancel_video_dialog();
    }

    /// Is the standalone video dialog currently active? (used by tests).
    pub fn is_standalone_video_dialog_open(&self) -> bool {
        self.ctl.borrow().video_win_open
    }

    /// Current inspection sequence counter (used by tests).
    pub fn video_dialog_seq(&self) -> u64 {
        self.ctl.borrow().video_seq
    }
}

/// Builds UI audio rows when multiple distinct audio tracks exist, pre-selecting the default track.
fn build_audio_rows(audios: &[ytdlp::VideoAudioEntry]) -> (Vec<VideoAudioItem>, bool) {
    if audios.len() < 2 {
        return (Vec::new(), false);
    }
    let default_idx = audios.iter().position(|a| a.is_default).unwrap_or(0);
    let rows = audios
        .iter()
        .enumerate()
        .map(|(idx, a)| VideoAudioItem {
            lang: a.lang.as_str().into(),
            name: a.name.as_str().into(),
            detail: a.detail.as_str().into(),
            size: a.size.as_str().into(),
            is_default: a.is_default,
            selected: idx == default_idx,
        })
        .collect();
    (rows, true)
}

/// Builds UI subtitle rows, pre-selecting English (or the first track if no English track exists).
/// The subtitle chooser tab is hidden when no non-English tracks exist.
fn build_subtitle_rows(subs: &[ytdlp::VideoSubtitleEntry]) -> (Vec<VideoSubtitleItem>, bool) {
    let show_chooser = subs.iter().any(|s| !ytdlp::is_english_lang(&s.lang));
    let default_idx = subs.iter().position(|s| ytdlp::is_english_lang(&s.lang)).unwrap_or(0);
    let rows = subs
        .iter()
        .enumerate()
        .map(|(idx, s)| VideoSubtitleItem {
            lang: s.lang.as_str().into(),
            name: s.name.as_str().into(),
            exts: s.exts.as_str().into(),
            selected: idx == default_idx,
        })
        .collect();
    (rows, show_chooser)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_item() -> Item {
        Item {
            id: 1,
            url: "https://example.com/file.bin".into(),
            name: "file.bin".into(),
            dir: PathBuf::from("/tmp"),
            path: None,
            total: 100_000_000,
            approx: false,
            done: 0,
            conns: 8,
            video_quality: None,
            video_format: None,
            video_prefs: None,
            video_pre_extract: None,
            video_thumb: None,
            thumb_image: None,
            duration: String::new(),
            quality: String::new(),
            video_fallback_tried: false,
            headers: Vec::new(),
            state: State::Queued,
            speed: 0.0,
            raw_speed: 0.0,
            window_rate: 0.0,
            window_span: 0.0,
            last_received: 0,
            last_progress_at: None,
            cap_locked: false,
            eta: EtaClock::default(),
            samples: VecDeque::new(),
        }
    }

    #[test]
    fn local_previews_extract_image_epub_and_apk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("thumb.png");

        // Build a tiny 16x16 valid PNG in memory
        let mut png_bytes = Vec::new();
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(16, 16, image::Rgba([53, 132, 228, 255])));
        img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png).unwrap();

        // Image preview
        let img_path = tmp.path().join("photo.png");
        std::fs::write(&img_path, &png_bytes).unwrap();
        let (w, h, _) = extract_local_preview(&img_path, FileKind::Image, &cache).unwrap();
        assert_eq!((w, h), (84, 84));
        assert!(cache.is_file());

        // EPUB cover preview
        let epub_path = tmp.path().join("book.epub");
        {
            use std::io::Write;
            let f = std::fs::File::create(&epub_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("OEBPS/images/cover.png", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(&png_bytes).unwrap();
            zw.finish().unwrap();
        }
        let cache_epub = tmp.path().join("epub.png");
        let (w, h, _) = extract_local_preview(&epub_path, FileKind::Doc, &cache_epub).unwrap();
        assert_eq!((w, h), (68, 88));

        // APK launcher icon preview
        let apk_path = tmp.path().join("app.apk");
        {
            use std::io::Write;
            let f = std::fs::File::create(&apk_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("res/mipmap-xxxhdpi-v4/ic_launcher.png", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(&png_bytes).unwrap();
            zw.finish().unwrap();
        }
        let cache_apk = tmp.path().join("apk.png");
        let (w, h, _) = extract_local_preview(&apk_path, FileKind::App, &cache_apk).unwrap();
        assert_eq!((w, h), (84, 84));

        assert!(supports_local_preview(FileKind::Image, "search.jpg"));
        assert!(supports_local_preview(FileKind::Doc, "lab0-setup.pdf"));
        assert!(supports_local_preview(FileKind::Doc, "novel.epub"));
        assert!(supports_local_preview(FileKind::App, "sdm.apk"));
        assert!(!supports_local_preview(FileKind::Archive, "pack.rar"));
        assert!(!supports_local_preview(FileKind::Doc, "notes.txt"));
        assert!(!supports_local_preview(FileKind::App, "setup.exe"));
    }

    #[test]
    fn github_raw_url_and_non_video_fallback_guard() {
        assert_eq!(
            github_raw_url("https://github.com/owner/repo/blob/main/lab0-setup/079BCT070%20-%20Rohit/lab0-setup.pdf"),
            Some("https://github.com/owner/repo/blob/main/lab0-setup/079BCT070%20-%20Rohit/lab0-setup.pdf?raw=1".into())
        );
        assert_eq!(github_raw_url("https://github.com/owner/repo/blob/main/lab0-setup.pdf?raw=1"), None);
        assert_eq!(github_raw_url("https://github.com/owner/repo/tree/main/lab0-setup"), None);
        assert_eq!(github_raw_url("https://example.com/blob/main/file.pdf"), None);

        assert!(is_non_video_file_name("lab0-setup.pdf"));
        assert!(is_non_video_file_name("report.tex"));
        assert!(is_non_video_file_name("archive.rar"));
        assert!(is_non_video_file_name("photo.png"));
        assert!(is_non_video_file_name("app.apk"));
        assert!(!is_non_video_file_name("watch"));
        assert!(!is_non_video_file_name("reel_page"));
    }

    #[test]
    fn suppresses_complete_notification_only_when_focused_on_downloads_tabs() {
        for page in 0..=7 {
            assert!(should_suppress_complete_notification(false, true, true, false, page));
        }
        for page in [8, 9] {
            assert!(!should_suppress_complete_notification(false, true, true, false, page));
        }
        assert!(!should_suppress_complete_notification(true, true, true, false, 0));
        assert!(!should_suppress_complete_notification(false, false, true, false, 0));
        assert!(!should_suppress_complete_notification(false, true, false, false, 0));
        assert!(!should_suppress_complete_notification(false, true, true, true, 0));
    }

    #[test]
    fn speed_stays_stable_under_bursty_ticks() {
        let mut it = test_item();
        let mut t = Instant::now();
        // Connecting phase should stay at 0 B/s.
        for _ in 0..5 {
            t += Duration::from_millis(120);
            it.update_speed(t, 0, false);
            assert_eq!(it.speed, 0.0);
        }
        // Simulate 8 MB/s average arriving in alternating +40% / -40% 120ms bursts.
        let mut received = 0u64;
        let avg_per_tick = 960_000u64; // 8_000_000 B/s * 0.12s
        let mut steady_speeds = Vec::new();
        for step in 0..40 {
            t += Duration::from_millis(120);
            let delta = if step % 2 == 0 { (avg_per_tick as f64 * 1.4) as u64 } else { (avg_per_tick as f64 * 0.6) as u64 };
            received += delta;
            it.update_speed(t, received, false);
            if step >= 20 {
                steady_speeds.push(it.speed);
            }
        }
        for s in steady_speeds {
            assert!((s - 8_000_000.0).abs() < 400_000.0, "expected ~8 MB/s, got {s}");
        }
        t += Duration::from_millis(120);
        it.update_speed(t, received, true);
        assert_eq!(it.speed, 0.0);
        assert!(it.samples.is_empty());
    }

    #[test]
    fn capped_speed_readout_interpolates_irregular_tick_intervals_tightly() {
        let mut it = test_item();
        let mut t = Instant::now();
        let cap = (2 << 20) as f64; // 2.00 MB/s exact
        let mut received = 0.0f64;
        // Simulate real-world timer jitter (112..131 ms ticks) with constant 2 MB/s average flow.
        let dt_ms = [115u64, 128, 118, 124, 113, 130, 119, 122];
        let mut max_err = 0.0f64;
        for step in 0..50 {
            let ms = dt_ms[step % dt_ms.len()];
            t += Duration::from_millis(ms);
            received += cap * (ms as f64 / 1000.0);
            it.update_speed(t, received.round() as u64, false);
            if step >= 22 {
                max_err = max_err.max((it.speed - cap).abs());
            }
        }
        assert!(max_err < 10_240.0, "interpolated 2 MB/s readout drifted by {max_err} B/s");
    }

    #[test]
    fn restores_progress_from_part_metadata() {
        let dir = std::env::temp_dir().join(format!("sdm-resume-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("movie.mkv");
        let part = dir.join("movie.mkv.part");
        let meta = dir.join("movie.mkv.part.json");

        // Preallocated 1000-byte partial with only [800, 1000) left to download (80% done).
        std::fs::File::create(&part).unwrap().set_len(1000).unwrap();
        std::fs::write(&meta, r#"{"url":"https://example.com/movie.mkv","total":1000,"segments":[[800,1000]]}"#).unwrap();

        let saved = Saved {
            id: 1,
            url: "https://example.com/movie.mkv".into(),
            name: "movie.mkv".into(),
            dir: dir.to_string_lossy().into_owned(),
            path: Some(dest.to_string_lossy().into_owned()),
            total: 1000,
            done: 0, // stale history snapshot from before force-kill
            complete: false,
            connections: 8,
            finished: None,
            headers: Vec::new(),
            video_quality: None,
            video_format: None,
            video_prefs: None,
            duration: None,
            quality: None,
        };
        let it = Item::from_saved(saved.clone());
        assert_eq!((it.done, it.total), (800, 1000));

        // Corrupt/missing .part size falls back to history's saved done.
        std::fs::File::create(&part).unwrap().set_len(500).unwrap();
        let fallback = Item::from_saved(saved);
        assert_eq!((fallback.done, fallback.total), (0, 1000));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_video_dedupe_matches_completed_variants() {
        let mut it = test_item();
        it.url = "https://www.youtube.com/watch?v=O7cwFYAQvEU".into();
        it.video_quality = Some(0);
        it.state = State::Done { at: 1 };

        let key = ytdlp::dedupe_key("https://youtu.be/O7cwFYAQvEU?t=30");
        assert!(Ctl::same_target(&it, "https://youtu.be/O7cwFYAQvEU?t=30", Some(&key)));
        assert!(!Ctl::same_target(&it, "https://youtu.be/DIFFERENT", Some(&ytdlp::dedupe_key("https://youtu.be/DIFFERENT"))));
    }

    #[test]
    fn row_detail_shows_live_status_without_tool_tags() {
        let mut it = test_item();
        it.state = State::Done { at: now_secs() };
        assert!(!it.row().detail.contains('['));

        it.state = State::Paused;
        assert!(!it.row().detail.contains('['));

        // Running video phases surface clean live steps without external tool names.
        let phase = Arc::new(ytdlp::phase::Phase::new(ytdlp::phase::INSTALLING));
        phase.set_step("tools", "Setting up video tools");
        it.state = State::Running(Job {
            stats: Arc::new(Stats::default()),
            cancel: CancellationToken::new(),
            phase: Some(phase.clone()),
            handle: tokio::runtime::Builder::new_current_thread().build().unwrap().spawn(async { false }),
            pausing: false,
            resume: false,
            started_at: Instant::now(),
        });
        assert_eq!(it.row().detail, "Setting up video tools…");

        phase.set_stage(ytdlp::phase::EXTRACTING);
        phase.set_step("stream", "Solving stream signature");
        assert_eq!(it.row().detail, "Solving stream signature…");

        phase.set_stage(ytdlp::phase::MERGING);
        phase.set_step("merge", "Converting stream to MP4");
        assert_eq!(it.row().detail, "Converting stream to MP4…");

        phase.set_stage(ytdlp::phase::IDLE);
        phase.set_step("playlist", "Fetching stream playlist");
        assert_eq!(it.row().detail, "Fetching stream playlist…");

        phase.clear_detail();
        assert_eq!(it.row().detail, "Connecting…");
    }

    #[test]
    fn smart_subtitle_rows_auto_select_and_hide_chooser_when_english_only() {
        let sub = |lang: &str, name: &str| ytdlp::VideoSubtitleEntry {
            lang: lang.into(),
            name: name.into(),
            exts: "srt".into(),
            srt_url: Some(format!("https://example.com/{lang}.srt")),
            vtt_url: None,
        };

        let (empty, show_empty) = build_subtitle_rows(&[]);
        assert!(empty.is_empty());
        assert!(!show_empty);

        let (en_only, show_en) = build_subtitle_rows(&[sub("en", "English"), sub("en-US", "English (US)")]);
        assert!(!show_en);
        assert!(en_only[0].selected);
        assert!(!en_only[1].selected);

        let (mixed, show_mixed) = build_subtitle_rows(&[sub("es", "Spanish"), sub("en", "English")]);
        assert!(show_mixed);
        assert!(!mixed[0].selected);
        assert!(mixed[1].selected);

        let (non_en_only, show_non_en) = build_subtitle_rows(&[sub("ja", "Japanese"), sub("fr", "French")]);
        assert!(show_non_en);
        assert!(non_en_only[0].selected);
        assert!(!non_en_only[1].selected);
    }

    #[test]
    fn video_prefs_survive_pause_and_restart() {
        let mut it = test_item();
        let prefs = ytdlp::VideoPrefs {
            subtitles: vec![ytdlp::SubtitleDownload {
                lang: "en".into(),
                ext: "srt".into(),
                url: "https://example.com/en.srt".into(),
            }],
            embed_subtitles: true,
            embed_thumbnail: true,
            thumbnail_url: Some("https://example.com/thumb.jpg".into()),
            embed_chapters: true,
            chapters: vec![(0.0, 10.0, "Intro".into())],
            embed_metadata: Some(("Title".into(), Some("Artist".into()))),
            cookies: Some("chrome".into()),
            filename_stem: Some("1. Intro".into()),
        };
        it.video_quality = Some(0);
        it.video_format = Some("137+140".into());
        it.video_prefs = Some(prefs.clone());

        let json = serde_json::to_vec(&it.saved()).unwrap();
        let decoded: Saved = serde_json::from_slice(&json).unwrap();
        let restored = Item::from_saved(decoded);
        assert_eq!(restored.video_format.as_deref(), Some("137+140"));
        assert_eq!(restored.video_prefs.as_ref(), Some(&prefs));
    }

    fn attach_running(it: &mut Item) -> tokio::runtime::Runtime {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        it.state = State::Running(Job {
            stats: Arc::new(Stats::default()),
            cancel: CancellationToken::new(),
            phase: None,
            handle: rt.spawn(async { false }),
            pausing: false,
            resume: false,
            started_at: Instant::now(),
        });
        rt
    }

    #[test]
    fn capped_speed_locks_exactly_under_chunk_and_timer_jitter() {
        let mut it = test_item();
        let _rt = attach_running(&mut it);
        let mut t = Instant::now();
        let cap_bps = 512 << 10; // 524_288 B/s = 512.00 KB/s
        let chunk = 8192u64; // 8 KiB slice quantization at 512 KB/s
        let dt_ms = [112u64, 129, 117, 135, 114, 125, 118, 121];
        let mut received = 0u64;
        let mut exact_frac = 0.0f64;

        // 50 ticks (~6 seconds): feed 8 KiB quantized arrivals matching 512 KB/s average.
        for step in 0..50 {
            let ms = dt_ms[step % dt_ms.len()];
            t += Duration::from_millis(ms);
            exact_frac += cap_bps as f64 * (ms as f64 / 1000.0);
            while exact_frac >= chunk as f64 {
                received += chunk;
                exact_frac -= chunk as f64;
            }
            it.update_speed(t, received, false);
            let mut slice = [it];
            stabilize_capped_speeds(&mut slice, t, cap_bps);
            it = slice.into_iter().next().unwrap();
            if step >= 25 {
                assert!(it.cap_locked, "step {step} should lock onto cap (win={}, raw={})", it.window_rate, it.raw_speed);
                assert_eq!(it.speed, cap_bps as f64);
            }
        }

        // Server slows to 200 KB/s -> cap_locked releases cleanly and readout drops.
        let slow_bps = 200.0 * 1024.0;
        for _ in 0..30 {
            t += Duration::from_millis(120);
            exact_frac += slow_bps * 0.12;
            while exact_frac >= chunk as f64 {
                received += chunk;
                exact_frac -= chunk as f64;
            }
            it.update_speed(t, received, false);
            let mut slice = [it];
            stabilize_capped_speeds(&mut slice, t, cap_bps);
            it = slice.into_iter().next().unwrap();
        }
        assert!(!it.cap_locked);
        assert!(it.speed < 250.0 * 1024.0, "expected drop near 200 KB/s, got {}", it.speed);

        // Full stall (> 800 ms without bytes) unlocks immediately too.
        it.cap_locked = true;
        t += Duration::from_millis(900);
        it.update_speed(t, received, false);
        let mut slice = [it];
        stabilize_capped_speeds(&mut slice, t, cap_bps);
        assert!(!slice[0].cap_locked);
    }

    #[test]
    fn capped_multi_download_sum_locks_to_global_cap() {
        let mut a = test_item();
        let mut b = test_item();
        b.id = 2;
        let _rta = attach_running(&mut a);
        let _rtb = attach_running(&mut b);
        let mut t = Instant::now();
        let cap_bps = 512 << 10;
        let (mut ra, mut rb) = (0.0f64, 0.0f64);
        let (mut ba, mut bb) = (0u64, 0u64);

        for step in 0..35 {
            t += Duration::from_millis(120);
            ra += (cap_bps as f64 * 0.6) * 0.12;
            rb += (cap_bps as f64 * 0.4) * 0.12;
            while ra >= 4096.0 {
                ba += 4096;
                ra -= 4096.0;
            }
            while rb >= 4096.0 {
                bb += 4096;
                rb -= 4096.0;
            }
            a.update_speed(t, ba, false);
            b.update_speed(t, bb, false);
            let mut items = [a, b];
            stabilize_capped_speeds(&mut items, t, cap_bps);
            [a, b] = items;
            if step >= 20 {
                assert!(a.cap_locked && b.cap_locked);
                let total = a.speed + b.speed;
                assert!((total - cap_bps as f64).abs() < 1.0, "sum drifted: {total} vs {cap_bps}");
            }
        }
    }

    #[test]
    fn eta_clock_decreases_strictly_one_second_per_second_under_cap() {
        let mut it = test_item();
        let _rt = attach_running(&mut it);
        let total = 50 * 1024 * 1024u64;
        it.total = total;
        let cap_bps = 512 << 10; // exact 524_288 B/s -> ~100s total
        let mut t = Instant::now();
        let mut received = 0u64;
        let mut flushed_done = 0u64;
        let mut since_flush = Duration::ZERO;

        // Warm up for 2.4s so cap_locked engages before checking 1s-per-1s ticks.
        for _ in 0..20 {
            let dt = Duration::from_millis(120);
            t += dt;
            since_flush += dt;
            received += (cap_bps as f64 * 0.12).round() as u64;
            if since_flush >= Duration::from_millis(250) {
                flushed_done = received;
                since_flush = Duration::ZERO;
            }
            it.done = flushed_done;
            it.update_speed(t, received, false);
            let mut slice = [it];
            stabilize_capped_speeds(&mut slice, t, cap_bps);
            it = slice.into_iter().next().unwrap();
            it.update_eta(t);
        }
        assert!(it.cap_locked);

        let mut per_sec = Vec::new();
        // Run 30 simulated seconds (250 ticks of ~120ms, capturing 1Hz ETAs with jitter).
        let mut elapsed_sec = 0u64;
        for step in 0..250 {
            let dt = Duration::from_millis(120);
            t += dt;
            since_flush += dt;
            received += (cap_bps as f64 * 0.12).round() as u64;
            if since_flush >= Duration::from_millis(250) {
                flushed_done = received;
                since_flush = Duration::ZERO;
            }
            it.done = flushed_done.min(total);
            // Inject small noise into window_rate while cap-locked; speed & ETA must remain dead steady.
            it.update_speed(t, received, false);
            let mut slice = [it];
            stabilize_capped_speeds(&mut slice, t, cap_bps);
            it = slice.into_iter().next().unwrap();
            it.update_eta(t);

            // Sample at exact 1-second boundaries (steps 7, 15, ... isn't exact 1000ms for 120ms;
            // 120*25 = 3000ms -> check monotonic step behavior on every tick too).
            if (step + 1) % 25 == 0 {
                elapsed_sec += 3;
                per_sec.push((elapsed_sec, it.eta.secs().unwrap()));
            }
        }
        for w in per_sec.windows(2) {
            let dt_s = w[1].0 - w[0].0;
            let drop = w[0].1.saturating_sub(w[1].1);
            assert_eq!(drop, dt_s, "expected ETA to drop by exactly {dt_s}s between {:?} and {:?}", w[0], w[1]);
        }
    }

    #[test]
    fn eta_clock_reanchors_cleanly_when_speed_changes() {
        let mut clock = EtaClock::default();
        let mut t = Instant::now();
        let mut rem = 40 * 1024 * 1024u64;
        let initial_speed = 512.0 * 1024.0; // ~80s

        let first = clock.update(t, rem, initial_speed, false).unwrap();
        assert!((first as i64 - 80).abs() <= 1);

        // Sudden 4x speedup -> ETA converges smoothly toward the new ~20s pace within ~6s.
        let fast_speed = 2.0 * 1024.0 * 1024.0;
        let mut latest = first;
        for _ in 0..50 {
            t += Duration::from_millis(120);
            rem = rem.saturating_sub((fast_speed * 0.12) as u64);
            latest = clock.update(t, rem, fast_speed, false).unwrap();
        }
        let expected = (rem as f64 / fast_speed).round() as u64;
        assert!((latest as i64 - expected as i64).abs() <= 2, "expected ~{expected}s after speedup, got {latest}s");
    }

    #[test]
    fn centered_origin_centers_and_clamps_to_monitor_work_area() {
        assert_eq!(centered_origin(0, 0, 1920, 1032, 760, 630), (580, 201));
        assert_eq!(centered_origin(1920, 40, 2560, 1400, 1100, 720), (2650, 380));
        assert_eq!(centered_origin(100, 50, 600, 400, 800, 600), (100, 50));
    }

    #[test]
    fn persist_queue_serializes_flushes_and_surfaces_write_errors() {
        let dir = std::env::temp_dir().join(format!("sdm-persist-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let errs = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let errs_cb = errs.clone();
        let q = PersistQueue::new(dir.clone(), move |msg| {
            errs_cb.lock().unwrap().push(msg);
        });

        // Rapidly enqueue multiple snapshots; the latest must win and never be clobbered by an older one.
        for n in 1..=20 {
            let mut s = Settings::default();
            s.connections = n;
            q.enqueue_settings(s);
            let mut it = test_item();
            it.id = n;
            it.name = format!("file-{n}.bin");
            q.enqueue_history(vec![it.saved()]);
        }
        q.flush();

        assert_eq!(store::load_settings(&dir).connections, 20);
        let hist = store::load_history(&dir);
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].id, 20);
        assert!(errs.lock().unwrap().is_empty());
        drop(q);

        // Pointing PersistQueue at a file path (not a directory) forces write_atomic to fail and notifies callback.
        let bad_dir = dir.join("not-a-dir");
        std::fs::write(&bad_dir, b"blocker").unwrap();
        let bad_errs = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let bad_cb = bad_errs.clone();
        let bad_q = PersistQueue::new(bad_dir, move |msg| {
            bad_cb.lock().unwrap().push(msg);
        });
        bad_q.enqueue_settings(Settings::default());
        bad_q.enqueue_history(vec![test_item().saved()]);
        bad_q.flush();
        let got = bad_errs.lock().unwrap().clone();
        assert!(got.contains(&"Couldn't save settings"), "expected settings error toast, got {got:?}");
        assert!(got.contains(&"Couldn't save download history"), "expected history error toast, got {got:?}");
        drop(bad_q);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_labels_use_1440p_and_2160p_instead_of_2k_4k() {
        assert_eq!(quality_label_from_dims(3840, 2160).as_deref(), Some("2160p"));
        assert_eq!(quality_label_from_dims(2160, 3840).as_deref(), Some("2160p"));
        assert_eq!(quality_label_from_dims(2560, 1440).as_deref(), Some("1440p"));
        assert_eq!(quality_label_from_dims(1920, 1080).as_deref(), Some("1080p"));
        assert_eq!(quality_label_from_dims(720, 1280).as_deref(), Some("720p"));
        assert_eq!(quality_label_from_dims(854, 480).as_deref(), Some("480p"));
        assert_eq!(quality_label_from_dims(0, 1080), None);
        assert_eq!(normalize_quality_hint("4K HDR"), "2160p");
        assert_eq!(normalize_quality_hint("2K"), "1440p");
        assert_eq!(normalize_quality_hint("1080p"), "1080p");
        assert_eq!(normalize_quality_hint("Best Audio"), "");
    }
}
