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
    UpdateState, VideoAudioItem, VideoDialogWindow, VideoQualityOption, VideoSubtitleItem, install, ipc, preview, sys, tools, update, ytdlp,
};
use engine::{CancellationToken, Outcome, RateLimiter, Stats, Target};
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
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
    /// Historical `done` value pre-seeded into `stats` at launch so `on_end()` can
    /// distinguish stale seeded history from authoritative engine progress.
    seeded_done: u64,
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

#[derive(Default)]
struct RowCache {
    name_key: String,
    path_ext_key: String,
    video_quality_key: Option<i32>,
    kind: FileKind,
    name: SharedString,
    display_name: SharedString,
    ext: SharedString,
    total_key: (u64, bool),
    total_str: SharedString,
    done_key: (u64, bool),
    done_str: SharedString,
    pct_bp: i32,
    pct_str: SharedString,
    dur_src: String,
    dur_str: SharedString,
    qual_src: String,
    qual_str: SharedString,
    initialized: bool,
}

#[derive(Default, Clone, Copy)]
struct SidebarCounters {
    total: i32,
    active: i32,
    done: i32,
    counts: [i32; 7],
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
    /// 0 = untried, 1 = tried >=256KiB prefix, 2 = tried >=2MiB prefix, 3 = tried with verified tail (non-faststart MP4).
    thumb_partial_stage: u8,
    /// True if a remote `thumbnail_url` fetch failed, allowing fallback to local frame extraction.
    remote_thumb_failed: bool,
    /// True once verified playable video bytes exist at byte 0 (so the hover play button only appears when playable).
    playable_prefix: bool,
    /// Validated destination-relative temporary track filenames owned by this item.
    temp_tracks: Vec<String>,
    /// True when `temp_tracks` came from an explicit stored/runtime list (even if every
    /// persisted entry was invalid and filtered out), preventing fallback to legacy scans.
    temp_tracks_explicit: bool,
    /// Monotonic per-item mutation generation used to reject stale async startup reconciliation updates.
    reconcile_gen: u64,
    /// True once startup disk reconciliation (or live download activity) has finalized this item's state.
    reconciled: bool,
    /// Monotonic thumbnail ownership generation used to prevent removed/replaced items from publishing `<id>.png`.
    thumb_gen: u64,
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
    row_cache: RowCache,
}

impl Item {
    fn track_ownership(&self) -> ytdlp::TrackOwnership<'_> {
        if self.temp_tracks_explicit || !self.temp_tracks.is_empty() {
            ytdlp::TrackOwnership::Explicit(&self.temp_tracks)
        } else {
            ytdlp::TrackOwnership::Legacy
        }
    }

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
        let path_changed = self.path.as_ref() != Some(&info.path);
        if path_changed {
            self.name.clone_from(&info.filename);
            self.path = Some(info.path.clone());
            // Destination changed (e.g. `.mp4` -> `.mkv` container switch): drop stale old-dest names.
            self.temp_tracks.clear();
            self.temp_tracks_explicit = false;
        }
        if let Some(t) = s.total() {
            self.total = t;
            self.approx = s.is_total_approx();
        }
        self.done = s.downloaded();
        if let Some(ref dest) = self.path {
            let live_tracks = s.tracks();
            if !live_tracks.is_empty() {
                let mut next_owned: Vec<String> = Vec::with_capacity(live_tracks.len());
                for th in &live_tracks {
                    if let Some(fname) = ytdlp::owned_temp_track_name(dest, &th.path)
                        && !next_owned.contains(&fname)
                    {
                        next_owned.push(fname);
                    }
                }
                if !next_owned.is_empty() {
                    self.temp_tracks = next_owned;
                    self.temp_tracks_explicit = true;
                } else if live_tracks.len() == 1 && live_tracks[0].path == *dest {
                    // Authoritative single-stream transition at the same destination:
                    // clear obsolete multi-track ownership so destination-level recovery
                    // metadata (`.part.json`/`.hls.json`) drives pause, restart, preview,
                    // stale history reconciliation, and thumbnail regeneration.
                    self.temp_tracks.clear();
                    self.temp_tracks_explicit = false;
                }
            }
        }
    }

    fn row_dynamic(&self) -> (f32, Status, String, String, u64) {
        let progress = if self.total == 0 { 0.0 } else { (self.done as f32 / self.total as f32).min(1.0) };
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
        (progress, status, speed, detail, displayed_done)
    }

    /// Build a `DownloadItem` reusing cached static metadata (`kind`, `name`, `display_name`,
    /// `ext`, `duration`, `quality`) and formatted `total`/`downloaded`/`percent` `SharedString`s
    /// so active 120 ms ticks avoid redundant string allocations and filename re-parsing.
    fn row_mut(&mut self) -> DownloadItem {
        let (progress, status, speed, detail, displayed_done) = self.row_dynamic();
        let path_ext = self
            .path
            .as_deref()
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if !self.row_cache.initialized
            || self.row_cache.name_key != self.name
            || self.row_cache.path_ext_key != path_ext
            || self.row_cache.video_quality_key != self.video_quality
        {
            let kind = self.file_kind();
            let ext = item_ext_badge(&self.name, self.path.as_deref());
            let display_name = if !ext.is_empty()
                && let Some((stem, suffix)) = self.name.rsplit_once('.')
                && !stem.is_empty()
                && suffix.eq_ignore_ascii_case(&ext)
            {
                SharedString::from(stem)
            } else {
                SharedString::from(self.name.as_str())
            };
            self.row_cache.name_key.clone_from(&self.name);
            self.row_cache.path_ext_key.clear();
            self.row_cache.path_ext_key.push_str(path_ext);
            self.row_cache.video_quality_key = self.video_quality;
            self.row_cache.kind = kind;
            self.row_cache.name = SharedString::from(self.name.as_str());
            self.row_cache.display_name = display_name;
            self.row_cache.ext = SharedString::from(ext);
        }
        let total_key = (self.total, self.approx);
        if !self.row_cache.initialized || self.row_cache.total_key != total_key {
            self.row_cache.total_key = total_key;
            self.row_cache.total_str = if self.total > 0 {
                if self.approx {
                    SharedString::from(format!("~{}", fmt_size(self.total)))
                } else {
                    SharedString::from(fmt_size(self.total))
                }
            } else {
                SharedString::new()
            };
        }
        let done_key = (displayed_done, self.total == 0 && self.done == 0);
        if !self.row_cache.initialized || self.row_cache.done_key != done_key {
            self.row_cache.done_key = done_key;
            self.row_cache.done_str = if done_key.1 {
                SharedString::from("Unknown size")
            } else {
                SharedString::from(fmt_size(displayed_done))
            };
        }
        let pct_bp = (progress * 10_000.0).round() as i32;
        if !self.row_cache.initialized || self.row_cache.pct_bp != pct_bp {
            self.row_cache.pct_bp = pct_bp;
            self.row_cache.pct_str = SharedString::from(fmt_percent(progress));
        }
        if !self.row_cache.initialized || self.row_cache.dur_src != self.duration {
            self.row_cache.dur_src.clone_from(&self.duration);
            self.row_cache.dur_str = SharedString::from(self.duration.as_str());
        }
        if !self.row_cache.initialized || self.row_cache.qual_src != self.quality {
            self.row_cache.qual_src.clone_from(&self.quality);
            self.row_cache.qual_str = SharedString::from(self.quality.as_str());
        }
        self.row_cache.initialized = true;

        let kind = self.row_cache.kind;
        let can_preview = kind == FileKind::Video
            && matches!(status, Status::Downloading | Status::Paused)
            && self.playable_prefix;
        DownloadItem {
            id: self.id,
            name: self.row_cache.name.clone(),
            display_name: self.row_cache.display_name.clone(),
            kind,
            status,
            progress,
            percent: self.row_cache.pct_str.clone(),
            downloaded: self.row_cache.done_str.clone(),
            total: self.row_cache.total_str.clone(),
            speed: speed.into(),
            detail: detail.into(),
            thumbnail: self.thumb_image.clone().unwrap_or_default(),
            duration: self.row_cache.dur_str.clone(),
            ext: self.row_cache.ext.clone(),
            quality: self.row_cache.qual_str.clone(),
            can_preview,
        }
    }

    fn row(&self) -> DownloadItem {
        let (progress, status, speed, detail, displayed_done) = self.row_dynamic();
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
        let can_preview = kind == FileKind::Video
            && matches!(status, Status::Downloading | Status::Paused)
            && self.playable_prefix;
        DownloadItem {
            id: self.id,
            name: self.name.as_str().into(),
            display_name: display_name.into(),
            kind,
            status,
            progress,
            percent: fmt_percent(progress).into(),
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
            can_preview,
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
            temp_tracks: if matches!(self.state, State::Done { .. }) {
                None
            } else if self.temp_tracks_explicit || !self.temp_tracks.is_empty() {
                Some(self.temp_tracks.clone())
            } else {
                None
            },
        }
    }

    fn from_saved(s: Saved) -> Self {
        let path = s.path.map(PathBuf::from);
        let temp_tracks_explicit = !s.complete && s.temp_tracks.is_some();
        let temp_tracks = if s.complete {
            Vec::new()
        } else if let Some(raw_tracks) = s.temp_tracks
            && let Some(ref dest) = path
            && let Some(parent) = dest.parent()
        {
            raw_tracks
                .into_iter()
                .filter_map(|raw| {
                    let p = PathBuf::from(&raw);
                    if p.is_absolute() {
                        ytdlp::owned_temp_track_name(dest, &p)
                    } else {
                        ytdlp::owned_temp_track_name(dest, &parent.join(&raw))
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let reconciled = s.complete || path.is_none();
        Item {
            id: s.id,
            name: s.name,
            dir: PathBuf::from(s.dir),
            path,
            total: s.total,
            approx: false,
            done: s.done,
            conns: s.connections,
            video_quality: s.video_quality,
            video_format: s.video_format,
            video_prefs: s.video_prefs,
            video_pre_extract: None,
            video_thumb: None,
            thumb_image: None,
            thumb_partial_stage: 0,
            remote_thumb_failed: false,
            playable_prefix: false,
            temp_tracks,
            temp_tracks_explicit,
            reconcile_gen: 0,
            reconciled,
            thumb_gen: 0,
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
            row_cache: RowCache::default(),
        }
    }
}

fn filter_new_playlist_entries(
    existing_items: &[Item],
    selected: Vec<ytdlp::PlaylistEntry>,
) -> Vec<ytdlp::PlaylistEntry> {
    let mut existing_urls: HashSet<&str> = HashSet::new();
    let mut existing_keys: HashSet<String> = HashSet::new();
    for it in existing_items {
        if matches!(it.state, State::Done { .. }) {
            continue;
        }
        existing_urls.insert(it.url.as_str());
        if ytdlp::is_video_url(&it.url) {
            existing_keys.insert(ytdlp::dedupe_key(&it.url));
        }
    }
    let mut batch_urls: HashSet<String> = HashSet::with_capacity(selected.len());
    let mut to_add = Vec::with_capacity(selected.len());
    for entry in selected {
        let key = ytdlp::dedupe_key(&entry.url);
        let is_video = ytdlp::is_video_url(&entry.url);
        if existing_urls.contains(entry.url.as_str())
            || batch_urls.contains(&entry.url)
            || existing_keys.contains(&key)
        {
            continue;
        }
        batch_urls.insert(entry.url.clone());
        if is_video {
            existing_keys.insert(key);
        }
        to_add.push(entry);
    }
    to_add
}

struct StartupReconcileTarget {
    id: i32,
    expected_gen: u64,
    path: PathBuf,
    url: String,
    temp_tracks: Vec<String>,
    temp_tracks_explicit: bool,
    is_video: bool,
    is_media_download: bool,
}

impl StartupReconcileTarget {
    fn ownership(&self) -> ytdlp::TrackOwnership<'_> {
        if self.temp_tracks_explicit || !self.temp_tracks.is_empty() {
            ytdlp::TrackOwnership::Explicit(&self.temp_tracks)
        } else {
            ytdlp::TrackOwnership::Legacy
        }
    }
}

struct StartupReconcileUpdate {
    id: i32,
    expected_gen: u64,
    expected_path: PathBuf,
    progress: Option<(u64, Option<u64>)>,
    playable_prefix: bool,
}

fn collect_startup_reconcile_targets(items: &[Item]) -> Vec<StartupReconcileTarget> {
    items
        .iter()
        .filter(|it| matches!(it.state, State::Paused))
        .filter_map(|it| {
            let path = it.path.clone()?;
            Some(StartupReconcileTarget {
                id: it.id,
                expected_gen: it.reconcile_gen,
                path,
                url: it.url.clone(),
                temp_tracks: it.temp_tracks.clone(),
                temp_tracks_explicit: it.temp_tracks_explicit,
                is_video: it.file_kind() == FileKind::Video,
                is_media_download: it.video_quality.is_some() || it.temp_tracks_explicit || !it.temp_tracks.is_empty(),
            })
        })
        .collect()
}

fn collect_startup_reconcile_targets_for_ids(items: &[Item], ids: &[i32]) -> Vec<StartupReconcileTarget> {
    let want: HashSet<i32> = ids.iter().copied().collect();
    items
        .iter()
        .filter(|it| want.contains(&it.id) && matches!(it.state, State::Paused))
        .filter_map(|it| {
            let path = it.path.clone()?;
            Some(StartupReconcileTarget {
                id: it.id,
                expected_gen: it.reconcile_gen,
                path,
                url: it.url.clone(),
                temp_tracks: it.temp_tracks.clone(),
                temp_tracks_explicit: it.temp_tracks_explicit,
                is_video: it.file_kind() == FileKind::Video,
                is_media_download: it.video_quality.is_some() || it.temp_tracks_explicit || !it.temp_tracks.is_empty(),
            })
        })
        .collect()
}

fn run_startup_reconcile_with_indexes(
    targets: Vec<StartupReconcileTarget>,
    dir_indexes: &mut HashMap<PathBuf, Arc<ytdlp::DirTrackIndex>>,
) -> Vec<StartupReconcileUpdate> {
    let mut out = Vec::with_capacity(targets.len());
    for t in targets {
        let ownership = t.ownership();
        let need_dir_index = matches!(ownership, ytdlp::TrackOwnership::Legacy) && (t.is_video || t.is_media_download);
        let dir_key = if need_dir_index { t.path.parent().map(std::path::Path::to_path_buf) } else { None };
        if let Some(ref parent) = dir_key {
            dir_indexes
                .entry(parent.clone())
                .or_insert_with(|| Arc::new(ytdlp::DirTrackIndex::scan(parent)));
        }
        let dir_index = dir_key.as_ref().and_then(|k| dir_indexes.get(k)).map(Arc::as_ref);

        let dest_progress = if !matches!(ownership, ytdlp::TrackOwnership::Legacy)
            || ytdlp::dest_metadata_contradicts(&t.path, Some(&t.url))
        {
            None
        } else {
            engine::saved_progress(&t.path)
                .map(|(d, tot)| (d, (tot > 0).then_some(tot)))
                .or_else(|| ytdlp::saved_hls_progress_opt(&t.path))
        };
        let progress = dest_progress.or_else(|| {
            if t.is_video || t.is_media_download {
                ytdlp::saved_multi_track_progress_indexed(&t.path, ownership, Some(&t.url), dir_index)
            } else {
                None
            }
        });

        let playable_prefix = if t.is_video {
            preview::has_playable_paused_video_owned(&t.path, ownership, Some(&t.url), dir_index)
        } else {
            false
        };
        out.push(StartupReconcileUpdate {
            id: t.id,
            expected_gen: t.expected_gen,
            expected_path: t.path,
            progress,
            playable_prefix,
        });
    }
    out
}

fn run_startup_reconcile(targets: Vec<StartupReconcileTarget>) -> Vec<StartupReconcileUpdate> {
    let mut dir_indexes: HashMap<PathBuf, Arc<ytdlp::DirTrackIndex>> = HashMap::new();
    run_startup_reconcile_with_indexes(targets, &mut dir_indexes)
}

fn apply_startup_reconcile_to_item(it: &mut Item, upd: &StartupReconcileUpdate) -> (bool, bool) {
    if it.id != upd.id
        || it.reconcile_gen != upd.expected_gen
        || !matches!(it.state, State::Paused)
        || it.path.as_deref() != Some(upd.expected_path.as_path())
    {
        return (false, false);
    }
    it.reconciled = true;
    let mut row_changed = false;
    let mut progress_changed = false;
    if let Some((done, maybe_total)) = upd.progress {
        let next_total = match maybe_total {
            Some(t) if t > 0 => t.max(done),
            _ if it.total > 0 => it.total.max(done),
            _ => 0,
        };
        if it.done != done || it.total != next_total {
            it.done = done;
            it.total = next_total;
            row_changed = true;
            progress_changed = true;
        }
    }
    let playable = it.file_kind() == FileKind::Video && upd.playable_prefix;
    if it.playable_prefix != playable {
        it.playable_prefix = playable;
        row_changed = true;
    }
    (row_changed, progress_changed)
}

/// O(K) variant of [`stabilize_capped_speeds`] that inspects only `running_indices`
/// instead of scanning the entire download history on every 120 ms tick.
fn stabilize_capped_speeds_indexed(items: &mut [Item], running_indices: &[usize], now: Instant, cap_bps: u64) {
    if cap_bps == 0 {
        for &idx in running_indices {
            items[idx].cap_locked = false;
        }
        return;
    }
    let mut active = Vec::with_capacity(running_indices.len());
    for &idx in running_indices {
        let it = &mut items[idx];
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

/// When a global speed cap is active and saturated, lock displayed speeds cleanly onto
/// the exact cap (or proportional shares of it) so chunk quantization doesn't bounce
/// the speed readout by +/- 1-2 KB/s.
#[cfg(test)]
fn stabilize_capped_speeds(items: &mut [Item], now: Instant, cap_bps: u64) {
    let all_indices: Vec<usize> = (0..items.len()).collect();
    stabilize_capped_speeds_indexed(items, &all_indices, now, cap_bps);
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
    thumb_hint: Option<String>,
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
    invalidate_cache: bool,
    in_flight: bool,
    closed: bool,
}

/// Serialized background writer for `downloads.json` and `settings.json`.
/// Uses latest-wins coalescing and dirty-checking on a single worker thread so
/// unchanged snapshots skip JSON serialization and `fsync`, an older snapshot
/// can never overwrite a newer one, failed writes are retried rather than cached,
/// and `flush()` / `Drop` drains pending saves cleanly on shutdown.
struct PersistQueue {
    shared: Arc<(Mutex<PersistState>, Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PersistQueue {
    #[cfg(test)]
    fn new(dir: PathBuf, on_error: impl Fn(&'static str) + Send + 'static) -> Self {
        Self::with_initial(dir, None, None, on_error)
    }

    fn with_initial(
        dir: PathBuf,
        initial_settings: Option<Settings>,
        initial_history: Option<Vec<Saved>>,
        on_error: impl Fn(&'static str) + Send + 'static,
    ) -> Self {
        let shared = Arc::new((Mutex::new(PersistState::default()), Condvar::new()));
        let bg = shared.clone();
        let worker = std::thread::Builder::new()
            .name("sdm-persist".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                let mut last_persisted_settings = initial_settings;
                let mut last_persisted_history = initial_history;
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
                    let (settings, history, invalidate) = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while st.history.is_none() && st.settings.is_none() && !st.invalidate_cache && !st.closed {
                            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        let invalidate = std::mem::take(&mut st.invalidate_cache);
                        let settings = st.settings.take();
                        let history = st.history.take();
                        if !invalidate && settings.is_none() && history.is_none() && st.closed {
                            break;
                        }
                        st.in_flight = true;
                        (settings, history, invalidate)
                    };
                    if invalidate {
                        last_persisted_settings = None;
                        last_persisted_history = None;
                    }
                    if let Some(s) = settings
                        && last_persisted_settings.as_ref() != Some(&s)
                    {
                        match store::save_settings(&dir, &s) {
                            Ok(()) => last_persisted_settings = Some(s),
                            Err(e) => report(&mut last_settings_err, "Couldn't save settings", e),
                        }
                    }
                    if let Some(h) = history
                        && last_persisted_history.as_ref() != Some(&h)
                    {
                        match store::save_history(&dir, &h) {
                            Ok(()) => last_persisted_history = Some(h),
                            Err(e) => report(&mut last_history_err, "Couldn't save download history", e),
                        }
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
        while st.history.is_some() || st.settings.is_some() || st.invalidate_cache || st.in_flight {
            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Drop unstarted saves and wait for any active write to finish (used before deleting `data_dir`).
    fn cancel_and_drain(&self) {
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.history = None;
        st.settings = None;
        st.invalidate_cache = true;
        cvar.notify_all();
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
    /// O(1) lookup from download `id` to index in `self.items` / `self.model`.
    id_to_idx: HashMap<i32, usize>,
    /// IDs of items currently in `State::Running(_)` (iterated on each 120 ms tick in O(K)).
    running_ids: Vec<i32>,
    model: Rc<VecModel<DownloadItem>>,
    grouped_model: Rc<VecModel<GroupedSection>>,
    /// O(1) lookup from download `id` to `(section_idx, row_idx)` inside `grouped_section_models`.
    grouped_index: HashMap<i32, (usize, usize)>,
    /// Direct handles to each section's `VecModel<DownloadItem>` (avoids `downcast_ref` and scans).
    grouped_section_models: Vec<Rc<VecModel<DownloadItem>>>,
    /// Lightweight item IDs belonging to each grouped section (preserved when collapsed rows are released).
    grouped_section_item_ids: Vec<Vec<i32>>,
    /// O(1) lookup from section key to index inside `grouped_model`.
    grouped_section_keys: HashMap<String, usize>,
    /// Per-section toggle generation invalidating stale 260 ms post-collapse release timers on rapid toggle.
    collapse_gen: HashMap<String, u64>,
    group_mode: i32,
    collapsed_groups: HashSet<String>,
    current_page: i32,
    /// Cached sidebar counters avoiding full-history scans on every 120 ms tick.
    stats_cache: SidebarCounters,
    /// Rows modified while `self.background == true`, flushed incrementally on `raise()`.
    dirty_ui_rows: HashSet<i32>,
    all_rows_dirty: bool,
    grouped_dirty: bool,
    stats_dirty: bool,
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
    viewport_timer: Timer,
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
    active_previews: HashMap<i32, CancellationToken>,
    media_sem: Arc<tokio::sync::Semaphore>,
    media_scheduler: MediaScheduler,
    thumbs: ThumbRegistry,
    delete_guard: PendingFileDeletes,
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

/// Present the requested window without restarting the controller or its jobs.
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
    #[cfg(target_os = "linux")]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let wayland_focus = win.with_winit_window(|w| {
            matches!(w.window_handle().ok()?.as_raw(), RawWindowHandle::Wayland(_))
                .then(|| w.has_focus())
        }).flatten();
        // winit cannot detect or undo minimization on Wayland. For an explicit
        // presentation request, let the compositor place an unfocused window
        // again. Slint keeps the component and its state across hide/show.
        if let Some(focused) = wayland_focus {
            if win.is_visible() && !focused {
                let _ = handle.hide();
            }
            let _ = handle.show();
            win.request_redraw();
            return;
        }
    }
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

#[cfg(not(windows))]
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

/// Start a native frameless window move or edge/corner resize.
///
/// On Windows, `winit 0.30.13`'s `drag_window()` / `drag_resize_window()` has two bugs:
/// 1. It passes `&points as *const _ as LPARAM` (a stack pointer address) instead of
///    packed `MAKELPARAM(pt.x, pt.y)` to `PostMessageW(hwnd, WM_NCLBUTTONDOWN, ...)`.
/// 2. It sets `window_state.dragging = true` and only clears it in `WM_EXITSIZEMOVE`,
///    so any drag that doesn't enter the modal size/move loop permanently disables all
///    subsequent moves and resizes until restart.
///
/// Calling `ReleaseCapture` + `PostMessageW(hwnd, WM_NCLBUTTONDOWN, hit_test, MAKELPARAM)`
/// directly avoids both bugs and keeps all 8 edges/corners and title-bar dragging working.
#[cfg(windows)]
fn start_windows_nc_drag(
    win: &winit::window::Window,
    hit_test: usize,
    clear_slint_press: impl FnOnce() + Send + 'static,
) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    const VK_LBUTTON: i32 = 0x01;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn GetKeyState(n_virt_key: i32) -> i16;
        fn ReleaseCapture() -> i32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    }
    let Ok(handle) = win.window_handle() else { return };
    let RawWindowHandle::Win32(h) = handle.as_raw() else { return };
    let hwnd = h.hwnd.get();
    unsafe {
        if GetKeyState(VK_LBUTTON) >= 0 {
            let _ = slint::invoke_from_event_loop(clear_slint_press);
            return;
        }
        let mut pt = Point { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            return;
        }
        let lparam = (((pt.y as u16) as usize) << 16 | ((pt.x as u16) as usize)) as isize;
        ReleaseCapture();
        PostMessageW(hwnd, WM_NCLBUTTONDOWN, hit_test, lparam);
    }
    // Windows's modal move/resize loop swallows the matching WM_LBUTTONUP, so clear
    // Slint's TouchArea grab state cleanly outside the current pointer-event dispatch.
    let _ = slint::invoke_from_event_loop(clear_slint_press);
}

#[cfg(windows)]
fn windows_resize_hit_test(dir: ResizeDir) -> usize {
    match dir {
        ResizeDir::W => 10,  // HTLEFT
        ResizeDir::E => 11,  // HTRIGHT
        ResizeDir::N => 12,  // HTTOP
        ResizeDir::Nw => 13, // HTTOPLEFT
        ResizeDir::Ne => 14, // HTTOPRIGHT
        ResizeDir::S => 15,  // HTBOTTOM
        ResizeDir::Sw => 16, // HTBOTTOMLEFT
        ResizeDir::Se => 17, // HTBOTTOMRIGHT
    }
}

fn begin_window_drag<W: slint::ComponentHandle + 'static>(handle: &W) {
    #[cfg(windows)]
    {
        let weak = handle.as_weak();
        handle.window().with_winit_window(|win| {
            start_windows_nc_drag(win, 2 /* HTCAPTION */, move || {
                if let Some(w) = weak.upgrade() {
                    w.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
                }
            });
        });
    }
    #[cfg(not(windows))]
    {
        handle.window().with_winit_window(|win| drop(win.drag_window()));
    }
}

fn begin_window_resize<W: slint::ComponentHandle + 'static>(handle: &W, dir: ResizeDir) {
    #[cfg(windows)]
    {
        let ht = windows_resize_hit_test(dir);
        let weak = handle.as_weak();
        handle.window().with_winit_window(|win| {
            start_windows_nc_drag(win, ht, move || {
                if let Some(w) = weak.upgrade() {
                    w.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
                }
            });
        });
    }
    #[cfg(not(windows))]
    {
        let d = resize_dir(dir);
        handle.window().with_winit_window(|win| drop(win.drag_resize_window(d)));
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

#[derive(Default)]
struct ThumbIoState {
    cleaned_gen: u64,
}

struct ThumbSlot {
    gen_id: u64,
    cancel: CancellationToken,
    io_lock: Arc<std::sync::Mutex<ThumbIoState>>,
    /// `false` for newly created downloads until their own PNG is published so a reused
    /// ID can never read a pre-existing orphaned `<id>.png` before background deletion finishes.
    allow_existing_cache: bool,
}

/// Immutable on-disk identity of a regular file captured at the moment deletion is
/// requested, preventing asynchronous background deletion from ever unlinking a
/// replacement file (whether created atomically or overwritten in place).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mtime_sec: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl FileIdentity {
    fn capture(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: meta.len(),
                dev: meta.dev(),
                ino: meta.ino(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self { len: meta.len(), modified: meta.modified().ok() })
        }
    }
}

struct PendingDeleteTable {
    gens: HashMap<PathBuf, u64>,
    locks: HashMap<PathBuf, std::sync::Weak<std::sync::Mutex<()>>>,
    next_prune_at: usize,
    next_gen: u64,
}

impl Default for PendingDeleteTable {
    fn default() -> Self {
        Self {
            gens: HashMap::new(),
            locks: HashMap::new(),
            next_prune_at: 256,
            next_gen: 0,
        }
    }
}

/// Coordinates asynchronous finished-file deletions against destination reuse and
/// external replacement. Lock order: per-path `Mutex<()>` -> `PendingDeleteTable`.
#[derive(Clone, Default)]
struct PendingFileDeletes {
    inner: Arc<std::sync::Mutex<PendingDeleteTable>>,
}

impl PendingFileDeletes {
    fn lock_for(&self, path: &std::path::Path) -> Arc<std::sync::Mutex<()>> {
        let mut t = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = t.locks.get(path).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        if t.locks.len() >= t.next_prune_at {
            t.locks.retain(|_, w| w.strong_count() > 0);
            t.next_prune_at = t.locks.len().saturating_mul(2).max(256);
        }
        let fresh = Arc::new(std::sync::Mutex::new(()));
        t.locks.insert(path.to_path_buf(), Arc::downgrade(&fresh));
        fresh
    }

    /// Bind a queued background deletion for `path` to its current on-disk identity.
    fn queue(&self, path: PathBuf) -> Option<(PathBuf, FileIdentity, u64)> {
        let ident = FileIdentity::capture(&path)?;
        let mut t = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        t.next_gen = t.next_gen.wrapping_add(1).max(1);
        let del_gen = t.next_gen;
        t.gens.insert(path.clone(), del_gen);
        Some((path, ident, del_gen))
    }

    /// Invalidate any pending background deletion for `path` (e.g. when a new download
    /// claims or writes to that destination).
    fn protect(&self, path: &std::path::Path) {
        let lock = self.lock_for(path);
        let _io = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut t = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        t.gens.remove(path);
    }

    /// Delete `path` ONLY if this deletion token is still current, no active download
    /// holds `.part.lock` on `path`, and the on-disk file still matches `expected`.
    fn remove_if_unchanged(&self, path: &std::path::Path, expected: FileIdentity, del_gen: u64) -> std::io::Result<bool> {
        let lock = self.lock_for(path);
        let _io = lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let t = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if t.gens.get(path).copied() != Some(del_gen) {
                return Ok(false);
            }
        }
        if engine::is_locked(path) {
            return Ok(false);
        }
        let Some(current) = FileIdentity::capture(path) else {
            let mut t = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if t.gens.get(path).copied() == Some(del_gen) {
                t.gens.remove(path);
            }
            return Ok(false);
        };
        if current != expected {
            let mut t = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if t.gens.get(path).copied() == Some(del_gen) {
                t.gens.remove(path);
            }
            return Ok(false);
        }
        let res = match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        };
        let mut t = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if t.gens.get(path).copied() == Some(del_gen) {
            t.gens.remove(path);
        }
        res
    }
}

struct IoLockTable {
    map: HashMap<i32, std::sync::Weak<std::sync::Mutex<ThumbIoState>>>,
    next_prune_at: usize,
}

impl Default for IoLockTable {
    fn default() -> Self {
        Self { map: HashMap::new(), next_prune_at: 256 }
    }
}

/// Serializes per-ID thumbnail cancellation, off-UI `<id>.png` deletion, and lock-free-registry
/// cache publishing so removing a download while FFmpeg/network work is in flight can never
/// recreate `<id>.png` afterward, reusing an ID can never inherit an orphan, startup orphan
/// sweeps never race with newly created/reused IDs, and neither the UI thread nor the global
/// registry mutex ever blocks on disk I/O.
#[derive(Clone, Default)]
struct ThumbRegistry {
    /// Held ONLY for nanosecond HashMap operations — NEVER held during filesystem I/O.
    inner: Arc<std::sync::Mutex<HashMap<i32, ThumbSlot>>>,
    /// Shared per-ID I/O locks (weakly held, pruned with a geometric threshold for O(1)
    /// amortized registration) guaranteeing strict serialization across registration,
    /// cache writes, deletion, and orphan sweeps.
    /// Lock ordering: `io_lock` -> `inner` -> `io_locks`.
    io_locks: Arc<std::sync::Mutex<IoLockTable>>,
    next_gen: Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Clone)]
struct ThumbWriteGate {
    registry: ThumbRegistry,
    id: i32,
    gen_id: u64,
    cancel: CancellationToken,
    io_lock: Arc<std::sync::Mutex<ThumbIoState>>,
    allow_existing_cache: bool,
}

impl ThumbRegistry {
    fn io_lock_for(&self, id: i32) -> Arc<std::sync::Mutex<ThumbIoState>> {
        let mut table = self.io_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = table.map.get(&id).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        if table.map.len() >= table.next_prune_at {
            table.map.retain(|_, w| w.strong_count() > 0);
            table.next_prune_at = table.map.len().saturating_mul(2).max(256);
        }
        let fresh = Arc::new(std::sync::Mutex::new(ThumbIoState::default()));
        table.map.insert(id, Arc::downgrade(&fresh));
        fresh
    }

    fn register_existing(&self, id: i32) -> u64 {
        let io_lock = self.io_lock_for(id);
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let gen_id = self.next_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let io_lock = map.get(&id).map(|s| Arc::clone(&s.io_lock)).unwrap_or(io_lock);
        if let Some(old) = map.insert(
            id,
            ThumbSlot {
                gen_id,
                cancel: CancellationToken::new(),
                io_lock,
                allow_existing_cache: true,
            },
        ) {
            old.cancel.cancel();
        }
        gen_id
    }

    fn register_fresh(&self, id: i32, data_dir: &std::path::Path, rt: Option<&tokio::runtime::Handle>) -> u64 {
        let shared_io = self.io_lock_for(id);
        let (gen_id, io_lock) = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let gen_id = self.next_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let io_lock = map.get(&id).map(|s| Arc::clone(&s.io_lock)).unwrap_or(shared_io);
            if let Some(old) = map.insert(
                id,
                ThumbSlot {
                    gen_id,
                    cancel: CancellationToken::new(),
                    io_lock: Arc::clone(&io_lock),
                    allow_existing_cache: false,
                },
            ) {
                old.cancel.cancel();
            }
            (gen_id, io_lock)
        };
        // Delete any pre-existing orphaned `<id>.png` off the UI thread and outside the global lock.
        let path = thumb_file(&data_dir.join("thumbs"), id);
        let do_delete = move || {
            let mut io = io_lock.lock().unwrap_or_else(|e| e.into_inner());
            if io.cleaned_gen < gen_id {
                let _ = std::fs::remove_file(&path);
                io.cleaned_gen = gen_id;
            }
        };
        if let Some(rt) = rt {
            rt.spawn_blocking(do_delete);
        } else {
            do_delete();
        }
        gen_id
    }

    fn gate_for(&self, id: i32, expected_gen: u64) -> Option<ThumbWriteGate> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.get(&id)?;
        if slot.gen_id != expected_gen || slot.cancel.is_cancelled() {
            return None;
        }
        Some(ThumbWriteGate {
            registry: self.clone(),
            id,
            gen_id: expected_gen,
            cancel: slot.cancel.clone(),
            io_lock: Arc::clone(&slot.io_lock),
            allow_existing_cache: slot.allow_existing_cache,
        })
    }

    fn invalidate_and_delete(&self, id: i32, data_dir: &std::path::Path, rt: Option<&tokio::runtime::Handle>) {
        self.invalidate_and_delete_batch(vec![id], data_dir, rt);
    }

    fn invalidate_and_delete_batch(&self, ids: Vec<i32>, data_dir: &std::path::Path, rt: Option<&tokio::runtime::Handle>) {
        if ids.is_empty() {
            return;
        }
        let raw_entries: Vec<(i32, u64, Option<Arc<std::sync::Mutex<ThumbIoState>>>)> = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let tombstone_gen = self.next_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let io_lock = map.remove(&id).map(|old| {
                    old.cancel.cancel();
                    old.io_lock
                });
                out.push((id, tombstone_gen, io_lock));
            }
            out
        };
        let entries: Vec<(i32, u64, Arc<std::sync::Mutex<ThumbIoState>>)> = raw_entries
            .into_iter()
            .map(|(id, tombstone_gen, io_lock)| (id, tombstone_gen, io_lock.unwrap_or_else(|| self.io_lock_for(id))))
            .collect();
        let reg = self.clone();
        let thumbs_dir = data_dir.join("thumbs");
        let do_delete = move || {
            for (id, tombstone_gen, io_lock) in entries {
                let mut io = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                let superseded = {
                    let map = reg.inner.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(&id).is_some_and(|s| s.gen_id > tombstone_gen && !s.cancel.is_cancelled())
                };
                if !superseded {
                    let _ = std::fs::remove_file(thumb_file(&thumbs_dir, id));
                    io.cleaned_gen = io.cleaned_gen.max(tombstone_gen);
                }
            }
        };
        if let Some(rt) = rt {
            rt.spawn_blocking(do_delete);
        } else {
            do_delete();
        }
    }

    /// Delete stale orphaned `<id>.png` files in `<data_dir>/thumbs/` that do not belong
    /// to any registered download. Acquires each candidate ID's shared `io_lock` and
    /// re-checks the live registry before unlinking so it can never race with newly created
    /// or reused download IDs.
    fn cleanup_orphans_sync(&self, data_dir: &std::path::Path) -> usize {
        let thumbs_dir = data_dir.join("thumbs");
        let Ok(rd) = std::fs::read_dir(&thumbs_dir) else {
            return 0;
        };
        let mut removed = 0usize;
        for entry in rd.flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".png") else {
                continue;
            };
            if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(id) = stem.parse::<i32>() else {
                continue;
            };
            {
                let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if map.contains_key(&id) {
                    continue;
                }
            }
            let io_lock = self.io_lock_for(id);
            let _io = io_lock.lock().unwrap_or_else(|e| e.into_inner());
            let still_orphan = {
                let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                !map.contains_key(&id)
            };
            if still_orphan && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    fn spawn_orphan_cleanup(&self, data_dir: &std::path::Path, rt: &tokio::runtime::Handle) {
        let reg = self.clone();
        let dir = data_dir.to_path_buf();
        rt.spawn_blocking(move || {
            let _ = reg.cleanup_orphans_sync(&dir);
        });
    }

    fn cancel_all(&self) {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for slot in map.values() {
            slot.cancel.cancel();
        }
    }
}

impl ThumbWriteGate {
    fn is_live(&self) -> bool {
        !self.cancel.is_cancelled()
    }

    fn allow_existing_cache(&self) -> bool {
        self.allow_existing_cache
    }

    fn is_live_in_registry(&self) -> bool {
        let map = self.registry.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&self.id)
            .is_some_and(|s| s.gen_id == self.gen_id && !s.cancel.is_cancelled())
    }

    fn write_png(&self, cache_path: &std::path::Path, png: &[u8]) -> bool {
        let mut io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_live_in_registry() {
            return false;
        }
        // Global `ThumbRegistry::inner` lock is NOT held during filesystem writes.
        if let Some(parent) = cache_path.parent() {
            let _ = store::create_private_dir(parent);
        }
        let _ = std::fs::write(cache_path, png);
        io.cleaned_gen = io.cleaned_gen.max(self.gen_id);
        let still_live = {
            let mut map = self.registry.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = map.get_mut(&self.id)
                && slot.gen_id == self.gen_id
                && !slot.cancel.is_cancelled()
            {
                slot.allow_existing_cache = true;
                true
            } else {
                false
            }
        };
        if !still_live {
            let _ = std::fs::remove_file(cache_path);
            return false;
        }
        true
    }
}

fn thumb_target_size(kind: FileKind) -> (u32, u32) {
    match kind {
        FileKind::Video => (144, 80),
        FileKind::Doc => (68, 88),
        _ => (84, 84),
    }
}

fn write_thumb_png(cache_path: &std::path::Path, png: &[u8], gate: Option<&ThumbWriteGate>) -> bool {
    if let Some(g) = gate {
        return g.write_png(cache_path, png);
    }
    if let Some(parent) = cache_path.parent() {
        let _ = store::create_private_dir(parent);
    }
    let _ = std::fs::write(cache_path, png);
    true
}

fn encode_and_cache_thumb(
    img: image::DynamicImage,
    kind: FileKind,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
    let (tw, th) = thumb_target_size(kind);
    let resized = img.resize_to_fill(tw, th, image::imageops::FilterType::Triangle);
    let mut png = Vec::new();
    if resized.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).is_ok() {
        if !write_thumb_png(cache_path, &png, gate) {
            return None;
        }
    } else if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
    let rgba = resized.to_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

/// Cache a PNG that FFmpeg has already scaled to `thumb_target_size(kind)`, avoiding a
/// redundant resize and second PNG re-encode in Rust while validating decodability.
fn cache_prescaled_png(
    png: &[u8],
    kind: FileKind,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
    let img = image::load_from_memory(png).ok()?;
    let (tw, th) = thumb_target_size(kind);
    if img.width() == tw && img.height() == th {
        if !write_thumb_png(cache_path, png, gate) {
            return None;
        }
        let rgba = img.to_rgba8();
        Some((rgba.width(), rgba.height(), rgba.into_raw()))
    } else {
        encode_and_cache_thumb(img, kind, cache_path, gate)
    }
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

fn extract_image_preview(
    path: &std::path::Path,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > 25 * 1024 * 1024 {
        return None;
    }
    let img = image::open(path).ok()?;
    encode_and_cache_thumb(img, FileKind::Image, cache_path, gate)
}

fn extract_pdf_preview(
    path: &std::path::Path,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
    let pdftoppm = tools::find_tool("pdftoppm")?;
    let tmp = tempfile::TempDir::new().ok()?;
    let prefix = tmp.path().join("page");
    let mut cmd = std::process::Command::new(pdftoppm);
    cmd.args(["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to", "180"])
        .arg(path)
        .arg(&prefix);
    let cancel = gate.map(|g| &g.cancel);
    preview::run_command_with_timeout(cmd, None, Duration::from_secs(5), 64 * 1024, cancel)?;
    let out_png = prefix.with_extension("png");
    let img = image::open(&out_png).ok()?;
    encode_and_cache_thumb(img, FileKind::Doc, cache_path, gate)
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

fn extract_epub_cover(
    path: &std::path::Path,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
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
    encode_and_cache_thumb(img, FileKind::Doc, cache_path, gate)
}

fn extract_apk_icon(
    path: &std::path::Path,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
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
    encode_and_cache_thumb(img, FileKind::App, cache_path, gate)
}

fn extract_local_preview(
    path: &std::path::Path,
    kind: FileKind,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    let ext = file_ext_lower(path);
    match kind {
        FileKind::Video | FileKind::Audio => extract_thumb_with_ffmpeg(path, kind, cache_path, gate),
        FileKind::Image => extract_image_preview(path, cache_path, gate),
        FileKind::Doc if ext == "pdf" => extract_pdf_preview(path, cache_path, gate),
        FileKind::Doc if ext == "epub" => extract_epub_cover(path, cache_path, gate),
        FileKind::App if ext == "apk" => extract_apk_icon(path, cache_path, gate),
        _ => None,
    }
}

fn extract_thumb_with_ffmpeg(
    path: &std::path::Path,
    kind: FileKind,
    cache_path: &std::path::Path,
    gate: Option<&ThumbWriteGate>,
) -> Option<(u32, u32, Vec<u8>)> {
    if gate.is_some_and(|g| !g.is_live()) {
        return None;
    }
    let ffmpeg = tools::find_tool("ffmpeg").or_else(|| preview::find_in_path("ffmpeg"))?;
    let (tw, th) = thumb_target_size(kind);
    let vf = format!("scale={tw}:{th}:force_original_aspect_ratio=increase,crop={tw}:{th}");
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(["-v", "error", "-nostdin"])
        .arg("-i")
        .arg(path)
        .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-vf", &vf, "-f", "image2pipe", "-vcodec", "png", "-"]);
    let cancel = gate.map(|g| &g.cancel);
    let png = preview::run_command_with_timeout(cmd, None, Duration::from_secs(5), 4 * 1024 * 1024, cancel)?;
    if png.is_empty() {
        return None;
    }
    cache_prescaled_png(&png, kind, cache_path, gate)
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

fn probe_video_meta_with_ffprobe(
    path: &std::path::Path,
    cancel: Option<&CancellationToken>,
) -> (Option<String>, Option<String>) {
    let Some(ffprobe) = tools::find_tool("ffprobe").or_else(|| preview::find_in_path("ffprobe")) else {
        return (None, None);
    };
    let mut cmd = std::process::Command::new(ffprobe);
    cmd.args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-show_entries", "format=duration", "-of", "json"])
        .arg(path);
    let Some(stdout) = preview::run_command_with_timeout(cmd, None, Duration::from_secs(5), 512 * 1024, cancel) else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&stdout) else {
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

const MAX_REMOTE_THUMB_BYTES: usize = 6 * 1024 * 1024;

struct MediaJob {
    id: i32,
    thumb_gen: u64,
    gate: ThumbWriteGate,
    is_done: bool,
    kind: FileKind,
    dest: Option<PathBuf>,
    url: String,
    temp_tracks: Vec<String>,
    temp_tracks_explicit: bool,
    thumb_url: Option<String>,
    allow_partial_video: bool,
    need_thumb: bool,
    need_meta: bool,
    /// 0 = currently visible in viewport (expanded), 1 = expanded off-screen, 2 = collapsed or off-page.
    priority_tier: u8,
    /// Vertical distance in logical px from the visible viewport (tie-breaker within a tier).
    viewport_distance: u32,
}

struct RowMediaUpdate {
    id: i32,
    thumb_gen: u64,
    thumb: Option<(u32, u32, Vec<u8>)>,
    duration: Option<String>,
    quality: Option<String>,
    remote_failed: bool,
}

async fn load_or_fetch_row_media_uncached(
    client: engine::Client,
    thumbs_dir: PathBuf,
    job: MediaJob,
    completed_file: bool,
    dir_index: Option<Arc<ytdlp::DirTrackIndex>>,
) -> RowMediaUpdate {
    let id = job.id;
    let thumb_gen = job.thumb_gen;
    let gate = job.gate;
    if !gate.is_live() {
        return RowMediaUpdate { id, thumb_gen, thumb: None, duration: None, quality: None, remote_failed: false };
    }
    let kind = job.kind;
    let cache_path = thumb_file(&thumbs_dir, id);
    let had_remote_url = job.thumb_url.as_deref().is_some_and(|u| !u.trim().is_empty());

    let thumb = if job.need_thumb {
        let fetched = if let Some(ref url) = job.thumb_url
            && !url.trim().is_empty()
            && let Some(bytes) = ytdlp::fetch_bounded_bytes_cancellable(
                &client,
                url,
                MAX_REMOTE_THUMB_BYTES,
                Duration::from_secs(8),
                Some(&gate.cancel),
            )
            .await
        {
            let cp = cache_path.clone();
            let g = gate.clone();
            tokio::task::spawn_blocking(move || {
                let img = image::load_from_memory(&bytes).ok()?;
                encode_and_cache_thumb(img, kind, &cp, Some(&g))
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        if fetched.is_some() {
            fetched
        } else if completed_file
            && let Some(ref lp) = job.dest
        {
            // Only completed downloads may use unrestricted local-file extraction.
            let lp = lp.clone();
            let cp = cache_path.clone();
            let g = gate.clone();
            tokio::task::spawn_blocking(move || extract_local_preview(&lp, kind, &cp, Some(&g)))
                .await
                .ok()
                .flatten()
        } else if kind == FileKind::Video
            && !job.is_done
            && job.allow_partial_video
            && let Some(ref pp) = job.dest
        {
            // Incomplete / paused videos always go through ownership-validated resolution,
            // even if another download later created a file at `job.dest`.
            let pp = pp.clone();
            let cp = cache_path.clone();
            let g = gate.clone();
            if let Some(png) = preview::extract_partial_video_png_owned_cancellable(
                pp,
                job.temp_tracks,
                job.temp_tracks_explicit,
                Some(job.url),
                dir_index,
                None,
                Some(g.cancel.clone()),
            )
            .await
            {
                tokio::task::spawn_blocking(move || cache_prescaled_png(&png, FileKind::Video, &cp, Some(&g)))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let (duration, quality) = if gate.is_live()
        && job.need_meta
        && kind == FileKind::Video
        && completed_file
        && let Some(lp) = job.dest
    {
        let cancel = gate.cancel.clone();
        tokio::task::spawn_blocking(move || probe_video_meta_with_ffprobe(&lp, Some(&cancel)))
            .await
            .ok()
            .unwrap_or((None, None))
    } else {
        (None, None)
    };

    let remote_failed = gate.is_live() && job.need_thumb && had_remote_url && thumb.is_none();
    RowMediaUpdate { id, thumb_gen, thumb, duration, quality, remote_failed }
}

#[cfg(test)]
fn prioritize_media_jobs(jobs: &mut Vec<MediaJob>) {
    // Stable sort prioritizes actual viewport-visible rows first (tier 0), then nearest
    // expanded off-screen rows (tier 1), and finally collapsed groups / other pages (tier 2).
    jobs.sort_by_key(|j| (j.priority_tier, j.viewport_distance));
}

struct PendingMediaEntry {
    job: MediaJob,
    seq: u64,
    version: u64,
}

#[derive(Debug, Eq, PartialEq)]
struct MediaHeapItem {
    /// Min-heap order via `Reverse`: lowest `(priority_tier, viewport_distance, seq)` pops first.
    rank: std::cmp::Reverse<(u8, u32, u64)>,
    key: (i32, u64),
    version: u64,
}

impl Ord for MediaHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank
            .cmp(&other.rank)
            .then_with(|| other.key.cmp(&self.key))
            .then_with(|| other.version.cmp(&self.version))
    }
}

impl PartialOrd for MediaHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn merge_media_job(existing: &mut MediaJob, incoming: MediaJob) {
    let old_rank = (existing.priority_tier, existing.viewport_distance);
    let new_rank = (incoming.priority_tier, incoming.viewport_distance);
    if new_rank < old_rank {
        existing.priority_tier = incoming.priority_tier;
        existing.viewport_distance = incoming.viewport_distance;
    }
    existing.need_thumb |= incoming.need_thumb;
    existing.need_meta |= incoming.need_meta;
    existing.allow_partial_video |= incoming.allow_partial_video;
    existing.is_done |= incoming.is_done;
    if incoming.dest.is_some() {
        existing.dest = incoming.dest;
    }
    if incoming.thumb_url.is_some() {
        existing.thumb_url = incoming.thumb_url;
    }
    if !incoming.temp_tracks.is_empty() || incoming.temp_tracks_explicit {
        existing.temp_tracks = incoming.temp_tracks;
        existing.temp_tracks_explicit = incoming.temp_tracks_explicit;
    }
}

#[derive(Default)]
struct MediaQueueState {
    /// Fast local cache-check lane (independent of slow network/FFmpeg workers).
    cache_pending: HashMap<(i32, u64), PendingMediaEntry>,
    cache_heap: std::collections::BinaryHeap<MediaHeapItem>,
    /// Slow network / FFmpeg / FFprobe lane (bounded by 3 workers + `media_sem`).
    pending: HashMap<(i32, u64), PendingMediaEntry>,
    pending_heap: std::collections::BinaryHeap<MediaHeapItem>,
    /// Jobs currently executing in either lane (preventing duplicate concurrent work).
    in_flight: HashSet<(i32, u64)>,
    /// Updated requirements arriving while a job for `(id, thumb_gen)` is already in flight
    /// (e.g. a download completes while its remote thumbnail fetch is still running).
    deferred: HashMap<(i32, u64), MediaJob>,
    next_seq: u64,
    next_ver: u64,
    /// Cached legacy folder scans shared across paused-video thumbnail jobs.
    dir_indexes: HashMap<PathBuf, Arc<ytdlp::DirTrackIndex>>,
    /// Latest viewport/page/collapsed priority snapshot so newly enqueued jobs inherit it.
    latest_priorities: Option<HashMap<i32, (u8, u32)>>,
    started: bool,
}

impl MediaQueueState {
    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        s
    }

    fn alloc_ver(&mut self) -> u64 {
        self.next_ver = self.next_ver.wrapping_add(1);
        self.next_ver
    }

    fn push_cache_job(&mut self, mut job: MediaJob) {
        if !job.gate.is_live() {
            return;
        }
        if let Some(ref latest) = self.latest_priorities {
            let (tier, dist) = latest.get(&job.id).copied().unwrap_or((job.priority_tier, job.viewport_distance));
            job.priority_tier = tier;
            job.viewport_distance = dist;
        }
        let key = (job.id, job.thumb_gen);
        let ver = self.alloc_ver();
        if let Some(existing) = self.cache_pending.get_mut(&key) {
            merge_media_job(&mut existing.job, job);
            existing.version = ver;
            let rank = std::cmp::Reverse((existing.job.priority_tier, existing.job.viewport_distance, existing.seq));
            self.cache_heap.push(MediaHeapItem { rank, key, version: ver });
        } else {
            let seq = self.alloc_seq();
            let rank = std::cmp::Reverse((job.priority_tier, job.viewport_distance, seq));
            self.cache_pending.insert(key, PendingMediaEntry { job, seq, version: ver });
            self.cache_heap.push(MediaHeapItem { rank, key, version: ver });
        }
    }

    fn push_slow_job(&mut self, mut job: MediaJob) {
        if !job.gate.is_live() {
            return;
        }
        if let Some(ref latest) = self.latest_priorities {
            let (tier, dist) = latest.get(&job.id).copied().unwrap_or((job.priority_tier, job.viewport_distance));
            job.priority_tier = tier;
            job.viewport_distance = dist;
        }
        let key = (job.id, job.thumb_gen);
        let ver = self.alloc_ver();
        if let Some(existing) = self.pending.get_mut(&key) {
            merge_media_job(&mut existing.job, job);
            existing.version = ver;
            let rank = std::cmp::Reverse((existing.job.priority_tier, existing.job.viewport_distance, existing.seq));
            self.pending_heap.push(MediaHeapItem { rank, key, version: ver });
        } else {
            let seq = self.alloc_seq();
            let rank = std::cmp::Reverse((job.priority_tier, job.viewport_distance, seq));
            self.pending.insert(key, PendingMediaEntry { job, seq, version: ver });
            self.pending_heap.push(MediaHeapItem { rank, key, version: ver });
        }
    }

    fn pop_next_cache(&mut self) -> Option<((i32, u64), MediaJob)> {
        while let Some(item) = self.cache_heap.pop() {
            let matches = self
                .cache_pending
                .get(&item.key)
                .is_some_and(|e| e.version == item.version);
            if !matches {
                continue;
            }
            let Some(entry) = self.cache_pending.remove(&item.key) else { continue };
            if !entry.job.gate.is_live() {
                continue;
            }
            self.in_flight.insert(item.key);
            return Some((item.key, entry.job));
        }
        None
    }

    fn pop_next_slow(&mut self) -> Option<((i32, u64), MediaJob)> {
        while let Some(item) = self.pending_heap.pop() {
            let matches = self
                .pending
                .get(&item.key)
                .is_some_and(|e| e.version == item.version);
            if !matches {
                continue;
            }
            let Some(entry) = self.pending.remove(&item.key) else { continue };
            if !entry.job.gate.is_live() {
                continue;
            }
            self.in_flight.insert(item.key);
            return Some((item.key, entry.job));
        }
        None
    }

    /// Finish an in-flight job and schedule any deferred requirements that arrived while it
    /// was running (subtracting work already completed so successful thumbnail fetches are
    /// never repeated and failed remote fetches fall back to local extraction on completion).
    fn complete_in_flight(
        &mut self,
        key: (i32, u64),
        got_thumb: bool,
        got_meta_complete: bool,
        remote_failed: bool,
    ) -> (bool, bool) {
        self.in_flight.remove(&key);
        let Some(mut follow) = self.deferred.remove(&key) else {
            return (false, false);
        };
        if !follow.gate.is_live() {
            return (false, false);
        }
        if got_thumb {
            follow.need_thumb = false;
        }
        if got_meta_complete {
            follow.need_meta = false;
        }
        if remote_failed {
            // Remote thumbnail already failed; do not re-fetch it — allow local extraction instead.
            follow.thumb_url = None;
        }
        if !follow.need_thumb && !follow.need_meta {
            return (false, false);
        }
        if follow.need_thumb && follow.gate.allow_existing_cache() {
            self.push_cache_job(follow);
            (true, false)
        } else {
            self.push_slow_job(follow);
            (false, true)
        }
    }
}

/// Shared, deduplicated, two-lane, dynamically reprioritizable thumbnail/media scheduler:
/// - **Cache lane**: independent async worker that immediately decodes already-cached PNGs
///   in viewport priority order without ever blocking behind slow network or FFmpeg work.
/// - **Slow lane**: 3-worker pool (sharing `media_sem`) for remote fetches, FFmpeg, and FFprobe.
/// - **O(log N) priority heaps** rebuilt in O(N) on debounced scroll / page / group changes.
/// - **Deferred requirement coalescing** so download completions arriving while a thumbnail
///   request is in flight never lose local thumbnail fallback or FFprobe duration/quality.
#[derive(Clone, Default)]
struct MediaScheduler {
    state: Arc<std::sync::Mutex<MediaQueueState>>,
    cache_notify: Arc<tokio::sync::Notify>,
    slow_notify: Arc<tokio::sync::Notify>,
    shutdown: CancellationToken,
}

struct InFlightGuard {
    state: Arc<std::sync::Mutex<MediaQueueState>>,
    key: (i32, u64),
    finished: bool,
}

impl InFlightGuard {
    fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.in_flight.remove(&self.key);
            st.deferred.remove(&self.key);
        }
    }
}

impl MediaScheduler {
    fn has_pending(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.pending.is_empty() || !st.cache_pending.is_empty()
    }

    fn stop(&self) {
        self.shutdown.cancel();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cache_pending.clear();
        st.cache_heap.clear();
        st.pending.clear();
        st.pending_heap.clear();
        st.deferred.clear();
        self.cache_notify.notify_waiters();
        self.slow_notify.notify_waiters();
    }

    fn reprioritize(&self, priorities: HashMap<i32, (u8, u32)>) {
        let (wake_cache, wake_slow) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cache_pending.retain(|_, entry| entry.job.gate.is_live());
            st.pending.retain(|_, entry| entry.job.gate.is_live());
            st.deferred.retain(|_, job| job.gate.is_live());

            let next_ver = st.alloc_ver();
            let mut cache_items = Vec::with_capacity(st.cache_pending.len());
            for (&key, entry) in st.cache_pending.iter_mut() {
                let (tier, dist) = priorities.get(&entry.job.id).copied().unwrap_or((2, u32::MAX));
                entry.job.priority_tier = tier;
                entry.job.viewport_distance = dist;
                entry.version = next_ver;
                cache_items.push(MediaHeapItem {
                    rank: std::cmp::Reverse((tier, dist, entry.seq)),
                    key,
                    version: next_ver,
                });
            }
            st.cache_heap = std::collections::BinaryHeap::from(cache_items);

            let mut slow_items = Vec::with_capacity(st.pending.len());
            for (&key, entry) in st.pending.iter_mut() {
                let (tier, dist) = priorities.get(&entry.job.id).copied().unwrap_or((2, u32::MAX));
                entry.job.priority_tier = tier;
                entry.job.viewport_distance = dist;
                entry.version = next_ver;
                slow_items.push(MediaHeapItem {
                    rank: std::cmp::Reverse((tier, dist, entry.seq)),
                    key,
                    version: next_ver,
                });
            }
            st.pending_heap = std::collections::BinaryHeap::from(slow_items);

            for job in st.deferred.values_mut() {
                let (tier, dist) = priorities.get(&job.id).copied().unwrap_or((2, u32::MAX));
                job.priority_tier = tier;
                job.viewport_distance = dist;
            }
            st.latest_priorities = Some(priorities);
            (!st.cache_pending.is_empty(), !st.pending.is_empty())
        };
        if wake_cache {
            self.cache_notify.notify_waiters();
        }
        if wake_slow {
            self.slow_notify.notify_waiters();
        }
    }

    fn enqueue(
        &self,
        rt: &tokio::runtime::Handle,
        client: engine::Client,
        sem: Arc<tokio::sync::Semaphore>,
        thumbs_dir: PathBuf,
        jobs: Vec<MediaJob>,
        pre_indexes: Option<Arc<HashMap<PathBuf, Arc<ytdlp::DirTrackIndex>>>>,
    ) {
        if jobs.is_empty() && pre_indexes.is_none() {
            return;
        }
        let (start_workers, wake_cache, wake_slow) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref pre) = pre_indexes {
                for (dir, idx) in pre.iter() {
                    st.dir_indexes.entry(dir.clone()).or_insert_with(|| Arc::clone(idx));
                }
            }
            for mut job in jobs {
                if !job.gate.is_live() {
                    continue;
                }
                if let Some(ref latest) = st.latest_priorities {
                    let (tier, dist) = latest.get(&job.id).copied().unwrap_or((job.priority_tier, job.viewport_distance));
                    job.priority_tier = tier;
                    job.viewport_distance = dist;
                }
                let key = (job.id, job.thumb_gen);
                if st.in_flight.contains(&key) {
                    // Coalesce updated requirements (e.g. download completion + need_meta)
                    // so they run right after the current in-flight job finishes.
                    if let Some(existing) = st.deferred.get_mut(&key) {
                        merge_media_job(existing, job);
                    } else {
                        st.deferred.insert(key, job);
                    }
                    continue;
                }
                if st.cache_pending.contains_key(&key) {
                    st.push_cache_job(job);
                } else if st.pending.contains_key(&key) {
                    st.push_slow_job(job);
                } else if job.need_thumb && job.gate.allow_existing_cache() {
                    st.push_cache_job(job);
                } else {
                    st.push_slow_job(job);
                }
            }
            let any_queued = !st.cache_pending.is_empty() || !st.pending.is_empty();
            let start = if !st.started && any_queued && !self.shutdown.is_cancelled() {
                st.started = true;
                true
            } else {
                false
            };
            (start, !st.cache_pending.is_empty(), !st.pending.is_empty())
        };

        if start_workers {
            self.spawn_worker_pool(rt, client, sem, thumbs_dir);
        }
        if wake_cache {
            self.cache_notify.notify_waiters();
        }
        if wake_slow {
            self.slow_notify.notify_waiters();
        }
    }

    fn spawn_worker_pool(
        &self,
        rt: &tokio::runtime::Handle,
        client: engine::Client,
        sem: Arc<tokio::sync::Semaphore>,
        thumbs_dir: PathBuf,
    ) {
        const SLOW_WORKERS: usize = 3;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RowMediaUpdate>();
        // Coalesce completed media updates in small batches (<= 8 items or 30ms window)
        // so visible thumbnails paint promptly without flooding the UI event loop.
        rt.spawn(async move {
            const MAX_BATCH: usize = 8;
            const FLUSH_WINDOW: Duration = Duration::from_millis(30);
            while let Some(first) = rx.recv().await {
                let mut batch = Vec::with_capacity(MAX_BATCH);
                batch.push(first);
                let deadline = tokio::time::Instant::now() + FLUSH_WINDOW;
                while batch.len() < MAX_BATCH {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Some(upd)) => batch.push(upd),
                        _ => break,
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctl(move |ctl| ctl.on_row_media_batch(batch));
                });
            }
        });

        // 1. Dedicated fast local cache-loading lane (never blocked by slow network or FFmpeg).
        {
            let state = Arc::clone(&self.state);
            let cache_notify = Arc::clone(&self.cache_notify);
            let slow_notify = Arc::clone(&self.slow_notify);
            let shutdown = self.shutdown.clone();
            let thumbs_dir = thumbs_dir.clone();
            let tx = tx.clone();
            rt.spawn(async move {
                loop {
                    let popped = loop {
                        if shutdown.is_cancelled() {
                            return;
                        }
                        let notified = cache_notify.notified();
                        let next_job = {
                            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                            st.pop_next_cache()
                        };
                        if let Some(pair) = next_job {
                            break pair;
                        }
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return,
                            _ = notified => {}
                        }
                    };

                    let (key, mut job) = popped;
                    let mut guard = InFlightGuard { state: Arc::clone(&state), key, finished: false };
                    let td = thumbs_dir.clone();
                    let Ok((job_out, cached_thumb)) = tokio::task::spawn_blocking(move || {
                        let mut cached: Option<(u32, u32, Vec<u8>)> = None;
                        if job.need_thumb && job.gate.allow_existing_cache() && job.gate.is_live() {
                            let cp = thumb_file(&td, job.id);
                            if cp.is_file()
                                && let Ok(img) = image::open(&cp)
                                && job.gate.is_live()
                            {
                                let rgba = img.to_rgba8();
                                cached = Some((rgba.width(), rgba.height(), rgba.into_raw()));
                                job.need_thumb = false;
                            }
                        }
                        (job, cached)
                    })
                    .await
                    else {
                        continue;
                    };

                    let got_thumb = cached_thumb.is_some();
                    if let Some(thumb) = cached_thumb {
                        let _ = tx.send(RowMediaUpdate {
                            id: job_out.id,
                            thumb_gen: job_out.thumb_gen,
                            thumb: Some(thumb),
                            duration: None,
                            quality: None,
                            remote_failed: false,
                        });
                    }

                    let (wake_cache, wake_slow) = {
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.mark_finished();
                        if (job_out.need_thumb || job_out.need_meta) && job_out.gate.is_live() {
                            // Cache miss (or still needs ffprobe metadata): merge any deferred
                            // updates that arrived during the cache probe and forward to slow lane.
                            let mut next = job_out;
                            if let Some(mut def) = st.deferred.remove(&key) {
                                if got_thumb {
                                    def.need_thumb = false;
                                }
                                merge_media_job(&mut next, def);
                            }
                            st.in_flight.remove(&key);
                            if next.need_thumb || next.need_meta {
                                st.push_slow_job(next);
                                (false, true)
                            } else {
                                (false, false)
                            }
                        } else {
                            st.complete_in_flight(key, got_thumb, false, false)
                        }
                    };
                    if wake_cache {
                        cache_notify.notify_waiters();
                    }
                    if wake_slow {
                        slow_notify.notify_waiters();
                    }
                }
            });
        }

        // 2. Three-worker slow lane for remote thumbnail fetches, FFmpeg, and FFprobe.
        for _ in 0..SLOW_WORKERS {
            let state = Arc::clone(&self.state);
            let cache_notify = Arc::clone(&self.cache_notify);
            let slow_notify = Arc::clone(&self.slow_notify);
            let shutdown = self.shutdown.clone();
            let client = client.clone();
            let sem = Arc::clone(&sem);
            let thumbs_dir = thumbs_dir.clone();
            let tx = tx.clone();
            rt.spawn(async move {
                loop {
                    let popped = loop {
                        if shutdown.is_cancelled() {
                            return;
                        }
                        let notified = slow_notify.notified();
                        let next_job = {
                            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                            st.pop_next_slow()
                        };
                        if let Some(pair) = next_job {
                            break pair;
                        }
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return,
                            _ = notified => {}
                        }
                    };

                    let (key, job) = popped;
                    let mut guard = InFlightGuard { state: Arc::clone(&state), key, finished: false };
                    let permit = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return,
                        p = sem.clone().acquire_owned() => match p {
                            Ok(p) => p,
                            Err(_) => return,
                        }
                    };

                    let mut got_thumb = false;
                    let mut got_meta_complete = false;
                    let mut remote_failed = false;

                    if job.gate.is_live() {
                        let state_dir = Arc::clone(&state);
                        let prep = tokio::task::spawn_blocking(move || {
                            let completed_file = job.is_done && job.dest.as_deref().is_some_and(|p| p.is_file());
                            let dir_index = if job.need_thumb
                                && job.kind == FileKind::Video
                                && !job.is_done
                                && job.allow_partial_video
                                && !job.temp_tracks_explicit
                                && job.temp_tracks.is_empty()
                                && let Some(parent) = job.dest.as_deref().and_then(std::path::Path::parent)
                            {
                                let existing = {
                                    let st = state_dir.lock().unwrap_or_else(|e| e.into_inner());
                                    st.dir_indexes.get(parent).cloned()
                                };
                                Some(existing.unwrap_or_else(|| {
                                    let scanned = Arc::new(ytdlp::DirTrackIndex::scan(parent));
                                    let mut st = state_dir.lock().unwrap_or_else(|e| e.into_inner());
                                    st.dir_indexes
                                        .entry(parent.to_path_buf())
                                        .or_insert_with(|| Arc::clone(&scanned))
                                        .clone()
                                }))
                            } else {
                                None
                            };
                            (job, completed_file, dir_index)
                        })
                        .await;

                        if let Ok((job, completed_file, dir_index)) = prep {
                            let has_source = job.thumb_url.as_deref().is_some_and(|u| !u.trim().is_empty())
                                || completed_file
                                || (job.kind == FileKind::Video
                                    && !job.is_done
                                    && job.allow_partial_video
                                    && job.dest.is_some());
                            if has_source && job.gate.is_live() {
                                let upd = load_or_fetch_row_media_uncached(
                                    client.clone(),
                                    thumbs_dir.clone(),
                                    job,
                                    completed_file,
                                    dir_index,
                                )
                                .await;
                                got_thumb = upd.thumb.is_some();
                                got_meta_complete = upd.duration.is_some() && upd.quality.is_some();
                                remote_failed = upd.remote_failed;
                                if upd.thumb.is_some()
                                    || upd.duration.is_some()
                                    || upd.quality.is_some()
                                    || upd.remote_failed
                                {
                                    let _ = tx.send(upd);
                                }
                            }
                        }
                    }

                    drop(permit);
                    let (wake_cache, wake_slow) = {
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.mark_finished();
                        st.complete_in_flight(key, got_thumb, got_meta_complete, remote_failed)
                    };
                    if wake_cache {
                        cache_notify.notify_waiters();
                    }
                    if wake_slow {
                        slow_notify.notify_waiters();
                    }
                }
            });
        }
    }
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


fn download_row_eq(a: &DownloadItem, b: &DownloadItem) -> bool {
    // Work around Slint 1.18 `ImageInner::None != ImageInner::None` so unchanged rows
    // without a thumbnail don't needlessly mutate Slint models on every tick/sync_all.
    let thumb_eq = (a.thumbnail.size().width == 0 && b.thumbnail.size().width == 0)
        || a.thumbnail == b.thumbnail;
    thumb_eq
        && a.id == b.id
        && a.status == b.status
        && a.kind == b.kind
        && a.progress == b.progress
        && a.can_preview == b.can_preview
        && a.percent == b.percent
        && a.downloaded == b.downloaded
        && a.total == b.total
        && a.speed == b.speed
        && a.detail == b.detail
        && a.name == b.name
        && a.display_name == b.display_name
        && a.ext == b.ext
        && a.duration == b.duration
        && a.quality == b.quality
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
        self.id_to_idx.get(&id).copied()
    }

    fn rebuild_item_index(&mut self) {
        self.id_to_idx.clear();
        self.id_to_idx.reserve(self.items.len());
        self.running_ids.clear();
        let mut stats = SidebarCounters::default();
        stats.total = self.items.len() as i32;
        for (idx, it) in self.items.iter().enumerate() {
            self.id_to_idx.insert(it.id, idx);
            if it.job().is_some() {
                self.running_ids.push(it.id);
            }
            stats.counts[category_idx(it.file_kind())] += 1;
            match it.status() {
                Status::Downloading => stats.active += 1,
                Status::Done => stats.done += 1,
                _ => {}
            }
        }
        self.stats_cache = stats;
    }

    fn mark_running(&mut self, id: i32) {
        if !self.running_ids.contains(&id) {
            self.running_ids.push(id);
        }
    }

    fn unmark_running(&mut self, id: i32) {
        if let Some(pos) = self.running_ids.iter().position(|&x| x == id) {
            self.running_ids.swap_remove(pos);
        }
    }

    fn recompute_stats_cache(&mut self) -> f64 {
        let mut stats = SidebarCounters { total: self.items.len() as i32, ..Default::default() };
        let mut speed = 0.0;
        for it in &self.items {
            stats.counts[category_idx(it.file_kind())] += 1;
            match it.status() {
                Status::Downloading => {
                    speed += it.speed;
                    stats.active += 1;
                }
                Status::Done => stats.done += 1,
                _ => {}
            }
        }
        self.stats_cache = stats;
        speed
    }

    fn push_stats_to_ui(&mut self, speed: f64) {
        if self.background {
            self.stats_dirty = true;
            return;
        }
        self.stats_dirty = false;
        if let Some(ui) = self.ui.upgrade() {
            let s = self.stats_cache;
            ui.set_total_speed(fmt_speed(speed).into());
            ui.set_active_count(s.active);
            ui.set_done_count(s.done);
            ui.set_count_all(s.total);
            ui.set_count_video(s.counts[0]);
            ui.set_count_audio(s.counts[1]);
            ui.set_count_archive(s.counts[2]);
            ui.set_count_doc(s.counts[3]);
            ui.set_count_image(s.counts[4]);
            ui.set_count_app(s.counts[5]);
            ui.set_count_other(s.counts[6]);
        }
    }

    fn sync_row(&mut self, i: usize) {
        if i >= self.items.len() {
            return;
        }
        if self.background {
            self.dirty_ui_rows.insert(self.items[i].id);
            return;
        }
        let row = self.items[i].row_mut();
        let prev = self.model.row_data(i);
        if prev.as_ref().is_none_or(|p| !download_row_eq(p, &row)) {
            let kind_changed = prev.as_ref().is_some_and(|p| p.kind != row.kind);
            let done_changed = prev.as_ref().is_some_and(|p| (p.status == Status::Done) != (row.status == Status::Done));
            self.model.set_row_data(i, row.clone());
            if kind_changed {
                let speed = self.recompute_stats_cache();
                self.push_stats_to_ui(speed);
            }
            if self.group_mode != 0 {
                // Invalidate grouped membership whenever completion changes OR when file kind
                // changes under category grouping or a category-filtered date-grouped page.
                let grouped_membership_changed = done_changed
                    || (kind_changed && (self.group_mode == 1 || (self.group_mode == 2 && self.current_page != 0)));
                if grouped_membership_changed {
                    self.rebuild_grouped();
                } else if let Some(&(s_idx, r_idx)) = self.grouped_index.get(&row.id)
                    && let Some(vm) = self.grouped_section_models.get(s_idx)
                    && r_idx < vm.row_count()
                {
                    vm.set_row_data(r_idx, row);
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

    fn item_section_key(&self, it: &Item, now: u64) -> Option<String> {
        if self.group_mode == 0 || (self.group_mode == 1 && self.current_page != 0) {
            return None;
        }
        if self.group_mode == 2 {
            if !self.item_matches_page(it) {
                return None;
            }
            let key = match it.state {
                State::Done { at } if at > 0 => match now.saturating_sub(at) / 86_400 {
                    0 => "date:today",
                    1 => "date:yesterday",
                    2..=6 => "date:week",
                    7..=29 => "date:month",
                    _ => "date:older",
                },
                State::Done { .. } => "date:older",
                _ => "date:active",
            };
            return Some(key.into());
        }
        if !matches!(it.state, State::Done { .. }) {
            Some("type:active".into())
        } else {
            Some(format!("type:{}", category_label(it.file_kind()).to_lowercase()))
        }
    }

    fn row_from_model_or_item(&self, i: usize) -> DownloadItem {
        self.model.row_data(i).unwrap_or_else(|| self.items[i].row())
    }

    fn rebuild_grouped(&mut self) {
        if self.background {
            self.grouped_dirty = true;
            return;
        }
        self.grouped_dirty = false;
        self.grouped_index.clear();
        self.grouped_section_models.clear();
        self.grouped_section_item_ids.clear();
        self.grouped_section_keys.clear();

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
            let mut bucket_entries: [Vec<(usize, i32, u64)>; 6] = Default::default();
            for (idx, it) in self.items.iter().enumerate() {
                if !self.item_matches_page(it) {
                    continue;
                }
                let (b_idx, done_at) = match it.state {
                    State::Done { at } if at > 0 => (
                        match now.saturating_sub(at) / 86_400 {
                            0 => 1,
                            1 => 2,
                            2..=6 => 3,
                            7..=29 => 4,
                            _ => 5,
                        },
                        at,
                    ),
                    State::Done { .. } => (5, 0),
                    _ => (0, 0),
                };
                bucket_entries[b_idx].push((idx, it.id, done_at));
            }
            let mut sections = Vec::with_capacity(6);
            for (b_idx, mut entries) in bucket_entries.into_iter().enumerate() {
                let count = entries.len();
                if count == 0 {
                    continue;
                }
                if b_idx > 0 {
                    entries.sort_by_key(|&(idx, _, at)| (std::cmp::Reverse(at), idx));
                }
                let (key, label) = DATE_BUCKETS[b_idx];
                let collapsed = self.collapsed_groups.contains(key);
                let ids: Vec<i32> = entries.iter().map(|&(_, id, _)| id).collect();
                let group_items: Vec<DownloadItem> = if collapsed {
                    Vec::new()
                } else {
                    entries.iter().map(|&(idx, _, _)| self.row_from_model_or_item(idx)).collect()
                };
                let s_idx = sections.len();
                if !collapsed {
                    for (r_idx, row) in group_items.iter().enumerate() {
                        self.grouped_index.insert(row.id, (s_idx, r_idx));
                    }
                }
                let vm = Rc::new(if collapsed { VecModel::default() } else { VecModel::from(group_items) });
                self.grouped_section_models.push(vm.clone());
                self.grouped_section_item_ids.push(ids);
                self.grouped_section_keys.insert(key.to_string(), s_idx);
                sections.push(GroupedSection {
                    key: key.into(),
                    is_date: true,
                    kind: FileKind::Other,
                    label: label.into(),
                    count: count as i32,
                    collapsed,
                    items: ModelRc::from(vm),
                });
            }
            self.grouped_model.set_vec(sections);
            return;
        }

        // Single-pass category bucketing (group_mode == 1) reusing cached `self.model` rows,
        // auto-sorting completed categories (and items within each category) by most recent
        // download first while keeping `Active` pinned at the top and collapsed sections empty.
        let mut active_ids = Vec::new();
        let mut active_rows = Vec::new();
        let active_collapsed = self.collapsed_groups.contains("type:active");
        let mut cat_entries: [Vec<(usize, i32, u64)>; 7] = Default::default();
        let cat_keys: [String; 7] = std::array::from_fn(|k| format!("type:{}", category_label(CATEGORY_ORDER[k]).to_lowercase()));
        let cat_collapsed: [bool; 7] = std::array::from_fn(|k| self.collapsed_groups.contains(&cat_keys[k]));

        for (idx, it) in self.items.iter().enumerate() {
            match it.state {
                State::Done { at } => {
                    let k = category_idx(it.file_kind());
                    cat_entries[k].push((idx, it.id, at));
                }
                _ => {
                    active_ids.push(it.id);
                    if !active_collapsed {
                        active_rows.push(self.row_from_model_or_item(idx));
                    }
                }
            }
        }

        let mut sections = Vec::with_capacity(8);
        if !active_ids.is_empty() {
            let active_count = active_ids.len();
            let s_idx = sections.len();
            if !active_collapsed {
                for (r_idx, row) in active_rows.iter().enumerate() {
                    self.grouped_index.insert(row.id, (s_idx, r_idx));
                }
            }
            let vm = Rc::new(if active_collapsed { VecModel::default() } else { VecModel::from(active_rows) });
            self.grouped_section_models.push(vm.clone());
            self.grouped_section_item_ids.push(active_ids);
            self.grouped_section_keys.insert("type:active".to_string(), s_idx);
            sections.push(GroupedSection {
                key: "type:active".into(),
                is_date: true,
                kind: FileKind::Other,
                label: "Active".into(),
                count: active_count as i32,
                collapsed: active_collapsed,
                items: ModelRc::from(vm),
            });
        }

        let mut ordered_cats: Vec<(usize, u64, usize, Vec<(usize, i32, u64)>)> = cat_entries
            .into_iter()
            .enumerate()
            .filter_map(|(k, mut entries)| {
                if entries.is_empty() {
                    return None;
                }
                entries.sort_by_key(|&(idx, _, at)| (std::cmp::Reverse(at), idx));
                let (first_idx, _, latest_at) = entries[0];
                Some((k, latest_at, first_idx, entries))
            })
            .collect();
        ordered_cats.sort_by_key(|&(k, latest_at, first_idx, _)| (std::cmp::Reverse(latest_at), first_idx, k));

        for (k, _, _, entries) in ordered_cats {
            let count = entries.len();
            let kind = CATEGORY_ORDER[k];
            let key = &cat_keys[k];
            let collapsed = cat_collapsed[k];
            let ids: Vec<i32> = entries.iter().map(|&(_, id, _)| id).collect();
            let group_items: Vec<DownloadItem> = if collapsed {
                Vec::new()
            } else {
                entries.iter().map(|&(idx, _, _)| self.row_from_model_or_item(idx)).collect()
            };
            let s_idx = sections.len();
            if !collapsed {
                for (r_idx, row) in group_items.iter().enumerate() {
                    self.grouped_index.insert(row.id, (s_idx, r_idx));
                }
            }
            let vm = Rc::new(if collapsed { VecModel::default() } else { VecModel::from(group_items) });
            self.grouped_section_models.push(vm.clone());
            self.grouped_section_item_ids.push(ids);
            self.grouped_section_keys.insert(key.clone(), s_idx);
            sections.push(GroupedSection {
                key: key.as_str().into(),
                is_date: false,
                kind,
                label: category_label(kind).into(),
                count: count as i32,
                collapsed,
                items: ModelRc::from(vm),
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
        if let Some(ui) = self.ui.upgrade() {
            ui.set_list_scroll_y(0.0);
        }
        self.rebuild_grouped();
        self.reprioritize_media_queue();
        self.save_settings();
    }

    fn schedule_viewport_reprioritize(&mut self) {
        if !self.media_scheduler.has_pending() {
            return;
        }
        self.viewport_timer
            .start(TimerMode::SingleShot, Duration::from_millis(50), || {
                with_ctl(|c| c.reprioritize_media_queue());
            });
    }

    fn reprioritize_media_queue(&mut self) {
        self.viewport_timer.stop();
        let priorities = self.compute_viewport_priorities();
        self.media_scheduler.reprioritize(priorities);
    }

    fn release_collapsed_section(&mut self, key: &str, expected_gen: u64) {
        if !self.collapsed_groups.contains(key) || self.collapse_gen.get(key) != Some(&expected_gen) {
            return;
        }
        let Some(&s_idx) = self.grouped_section_keys.get(key) else { return };
        let Some(vm) = self.grouped_section_models.get(s_idx) else { return };
        if vm.row_count() == 0 {
            return;
        }
        for r_idx in 0..vm.row_count() {
            if let Some(row) = vm.row_data(r_idx) {
                self.grouped_index.remove(&row.id);
            }
        }
        vm.set_vec(Vec::new());
    }

    fn toggle_group_section(&mut self, key: String) {
        let collapsed = self.collapsed_groups.insert(key.clone());
        if !collapsed {
            self.collapsed_groups.remove(&key);
        }
        let next_gen = {
            let entry = self.collapse_gen.entry(key.clone()).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        let Some(&s_idx) = self.grouped_section_keys.get(&key) else {
            self.rebuild_grouped();
            self.reprioritize_media_queue();
            return;
        };
        let Some(mut sec) = self.grouped_model.row_data(s_idx) else {
            self.rebuild_grouped();
            self.reprioritize_media_queue();
            return;
        };
        if collapsed {
            // Keep existing rows intact while the 240 ms closing animation runs,
            // then release them once collapsed so hidden groups hold zero visual rows.
            sec.collapsed = true;
            self.grouped_model.set_row_data(s_idx, sec);
            self.reprioritize_media_queue();
            let k_bg = key;
            Timer::single_shot(Duration::from_millis(260), move || {
                with_ctl(move |c| c.release_collapsed_section(&k_bg, next_gen));
            });
        } else {
            // In date-grouped mode, if any preserved member ID crossed a 24-hour date
            // boundary while collapsed, reconcile all affected date sections and counts
            // together instead of expanding an empty stale section.
            let stored_ids = self.grouped_section_item_ids.get(s_idx).cloned().unwrap_or_default();
            if self.group_mode == 2 {
                let now = now_secs();
                let boundary_crossed = stored_ids.iter().any(|&id| {
                    self.idx(id)
                        .and_then(|i| self.items.get(i))
                        .is_none_or(|it| self.item_section_key(it, now).as_deref() != Some(key.as_str()))
                });
                if boundary_crossed {
                    self.rebuild_grouped();
                    self.reprioritize_media_queue();
                    let missing: Vec<i32> = stored_ids
                        .into_iter()
                        .filter(|&id| {
                            self.idx(id)
                                .and_then(|i| self.items.get(i))
                                .is_some_and(|it| it.thumb_image.is_none())
                        })
                        .collect();
                    if !missing.is_empty() {
                        self.spawn_media_for_ids(missing);
                    }
                    return;
                }
            }

            // Restore rows from preserved lightweight section IDs BEFORE starting the
            // 240 ms opening animation if they were released after a previous collapse.
            let mut missing_thumbs = Vec::new();
            if let Some(vm) = self.grouped_section_models.get(s_idx).cloned()
                && vm.row_count() == 0
            {
                let mut rows = Vec::with_capacity(stored_ids.len());
                for id in stored_ids {
                    let Some(i) = self.idx(id) else { continue };
                    let r_idx = rows.len();
                    let row = self.row_from_model_or_item(i);
                    self.grouped_index.insert(row.id, (s_idx, r_idx));
                    if self.items[i].thumb_image.is_none() {
                        missing_thumbs.push(id);
                    }
                    rows.push(row);
                }
                vm.set_vec(rows);
            }
            sec.collapsed = false;
            self.grouped_model.set_row_data(s_idx, sec);
            self.reprioritize_media_queue();
            if !missing_thumbs.is_empty() {
                self.spawn_media_for_ids(missing_thumbs);
            }
        }
    }

    /// Compute `(priority_tier, viewport_distance_px)` for items based on actual viewport
    /// scroll position, window height, active sidebar page, and collapsed sections:
    /// - Tier 0: expanded row currently intersecting the visible viewport (+ small lookahead)
    /// - Tier 1: expanded row on the active page currently scrolled off-screen
    /// - Tier 2: row inside a collapsed section or belonging to another sidebar page
    fn compute_viewport_priorities(&self) -> HashMap<i32, (u8, u32)> {
        const ROW_H: f32 = 87.0;
        const HDR_H: f32 = 38.0;
        const SEP_H: f32 = 1.0;
        const GAP_H: f32 = 16.0;

        let (scroll_y, vp_h) = self
            .ui
            .upgrade()
            .map(|u| (u.get_list_scroll_y().max(0.0), u.get_list_viewport_h().max(200.0)))
            .unwrap_or((0.0, 600.0));
        let vp_top = (scroll_y - ROW_H).max(0.0);
        let vp_bot = scroll_y + vp_h + ROW_H * 2.0;

        let score_y = |row_y: f32| -> (u8, u32) {
            let row_bot = row_y + ROW_H;
            if row_bot >= vp_top && row_y <= vp_bot {
                (0, (row_y - scroll_y).abs().round() as u32)
            } else {
                let dist = if row_bot < vp_top { vp_top - row_bot } else { row_y - vp_bot };
                (1, dist.round() as u32)
            }
        };

        let show_grouped = !self.items.is_empty()
            && (self.group_mode == 2 || (self.group_mode == 1 && self.current_page == 0));
        let mut out = HashMap::with_capacity(self.items.len());
        if !show_grouped {
            let mut y = 0.0f32;
            for it in &self.items {
                if self.item_matches_page(it) {
                    out.insert(it.id, score_y(y));
                    y += ROW_H;
                } else {
                    out.insert(it.id, (2, u32::MAX));
                }
            }
            return out;
        }

        // Grouped mode: walk visible sections in exact layout order.
        let mut y = 0.0f32;
        for s_idx in 0..self.grouped_model.row_count() {
            let Some(sec) = self.grouped_model.row_data(s_idx) else { continue };
            if sec.collapsed {
                y += HDR_H + GAP_H;
                continue;
            }
            y += HDR_H + SEP_H;
            if let Some(ids) = self.grouped_section_item_ids.get(s_idx) {
                for &id in ids {
                    out.insert(id, score_y(y));
                    y += ROW_H;
                }
            } else {
                y += (sec.count.max(0) as f32) * ROW_H;
            }
            y += GAP_H;
        }
        out
    }

    fn collect_media_jobs_for_ids(&self, ids: &[i32]) -> Vec<MediaJob> {
        if ids.is_empty() {
            return Vec::new();
        }
        let priorities = self.compute_viewport_priorities();
        let mut seen: HashSet<i32> = HashSet::with_capacity(ids.len());
        let mut jobs = Vec::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let Some(it) = self.idx(id).and_then(|i| self.items.get(i)) else { continue };
            let kind = it.file_kind();
            if !supports_local_preview(kind, &it.name) {
                continue;
            }
            let is_done = matches!(it.state, State::Done { .. });
            let need_thumb = it.thumb_image.is_none();
            let need_meta = kind == FileKind::Video
                && is_done
                && (it.duration.is_empty() || it.quality.is_empty());
            if !need_thumb && !need_meta {
                continue;
            }
            let Some(gate) = self.thumbs.gate_for(id, it.thumb_gen) else { continue };
            let allow_partial_video = kind == FileKind::Video
                && !matches!(it.state, State::Running(_) | State::Done { .. })
                && it.thumb_partial_stage < 3;
            let thumb_url = it.video_prefs.as_ref().and_then(|p| p.thumbnail_url.clone());
            let (priority_tier, viewport_distance) = priorities.get(&id).copied().unwrap_or((2, u32::MAX));
            // Zero synchronous filesystem checks (`is_file()`) on the UI thread;
            // cache and local file existence are checked inside the background task.
            jobs.push(MediaJob {
                id,
                thumb_gen: it.thumb_gen,
                gate,
                is_done,
                kind,
                dest: it.path.clone(),
                url: it.url.clone(),
                temp_tracks: it.temp_tracks.clone(),
                temp_tracks_explicit: it.temp_tracks_explicit,
                thumb_url,
                allow_partial_video,
                need_thumb,
                need_meta,
                priority_tier,
                viewport_distance,
            });
        }
        jobs
    }

    fn spawn_media_for_ids(&self, ids: Vec<i32>) {
        let jobs = self.collect_media_jobs_for_ids(&ids);
        self.media_scheduler.enqueue(
            &self.rt,
            self.client.clone(),
            self.media_sem.clone(),
            self.cfg.data_dir.join("thumbs"),
            jobs,
            None,
        );
    }

    fn spawn_partial_video_thumb(&self, id: i32, dest: PathBuf, stats: Arc<Stats>) {
        let Some(i) = self.idx(id) else { return };
        let thumb_gen = self.items[i].thumb_gen;
        let Some(gate) = self.thumbs.gate_for(id, thumb_gen) else { return };
        let cache_path = thumb_file(&self.cfg.data_dir.join("thumbs"), id);
        let sem = self.media_sem.clone();
        self.rt.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else { return };
            if !gate.is_live() {
                return;
            }
            let thumb = if let Some(png) = preview::extract_partial_video_png_cancellable(
                dest,
                Some(stats),
                Some(gate.cancel.clone()),
            )
            .await
            {
                let g = gate.clone();
                tokio::task::spawn_blocking(move || cache_prescaled_png(&png, FileKind::Video, &cache_path, Some(&g)))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            if thumb.is_some() && gate.is_live() {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctl(move |ctl| {
                        ctl.on_row_media_batch(vec![RowMediaUpdate {
                            id,
                            thumb_gen,
                            thumb,
                            duration: None,
                            quality: None,
                            remote_failed: false,
                        }])
                    });
                });
            }
        });
    }

    /// Combined startup reconciliation + media loading: scans each unique legacy folder
    /// at most ONCE and shares the resulting [`ytdlp::DirTrackIndex`] across both
    /// progress/preview reconciliation and startup paused-video thumbnail extraction.
    fn spawn_startup_reconcile_and_media(&self) {
        let targets = collect_startup_reconcile_targets(&self.items);
        let ids: Vec<i32> = self.items.iter().map(|it| it.id).collect();
        let media_jobs = self.collect_media_jobs_for_ids(&ids);
        if targets.is_empty() {
            self.media_scheduler.enqueue(
                &self.rt,
                self.client.clone(),
                self.media_sem.clone(),
                self.cfg.data_dir.join("thumbs"),
                media_jobs,
                None,
            );
            return;
        }
        let rt = self.rt.clone();
        let client = self.client.clone();
        let sem = self.media_sem.clone();
        let scheduler = self.media_scheduler.clone();
        let thumbs_dir = self.cfg.data_dir.join("thumbs");
        self.rt.spawn(async move {
            let (updates, shared_indexes) = tokio::task::spawn_blocking(move || {
                let mut indexes: HashMap<PathBuf, Arc<ytdlp::DirTrackIndex>> = HashMap::new();
                let updates = run_startup_reconcile_with_indexes(targets, &mut indexes);
                (updates, Arc::new(indexes))
            })
            .await
            .unwrap_or_else(|_| (Vec::new(), Arc::new(HashMap::new())));

            if !updates.is_empty() {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctl(move |ctl| ctl.apply_startup_reconcile(updates));
                });
            }
            if !media_jobs.is_empty() {
                scheduler.enqueue(&rt, client, sem, thumbs_dir, media_jobs, Some(shared_indexes));
            }
        });
    }

    fn spawn_startup_reconcile_for_ids(&self, ids: &[i32]) {
        self.spawn_startup_reconcile_targets(collect_startup_reconcile_targets_for_ids(&self.items, ids));
    }

    fn spawn_startup_reconcile_targets(&self, targets: Vec<StartupReconcileTarget>) {
        if targets.is_empty() {
            return;
        }
        self.rt.spawn_blocking(move || {
            let updates = run_startup_reconcile(targets);
            if !updates.is_empty() {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctl(move |ctl| ctl.apply_startup_reconcile(updates));
                });
            }
        });
    }

    fn apply_startup_reconcile(&mut self, updates: Vec<StartupReconcileUpdate>) {
        let mut any_changed = false;
        let mut any_progress = false;
        for upd in updates {
            let Some(i) = self.idx(upd.id) else { continue };
            let (row_changed, progress_changed) = apply_startup_reconcile_to_item(&mut self.items[i], &upd);
            if row_changed {
                self.sync_row(i);
                any_changed = true;
            }
            if progress_changed {
                any_progress = true;
            }
        }
        if any_changed {
            self.refresh_stats();
        }
        if any_progress {
            self.save_soon();
        }
    }

    fn on_row_media_batch(&mut self, updates: Vec<RowMediaUpdate>) {
        if updates.is_empty() {
            return;
        }
        let mut save = false;
        for upd in updates {
            let Some(i) = self.idx(upd.id) else { continue };
            if self.items[i].thumb_gen != upd.thumb_gen {
                continue;
            }
            let mut changed = false;
            if upd.remote_failed {
                self.items[i].remote_thumb_failed = true;
            }
            if let Some((w, h, rgba)) = upd.thumb
                && self.items[i].thumb_image.is_none()
            {
                let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&rgba, w, h);
                self.items[i].thumb_image = Some(slint::Image::from_rgba8(buf));
                changed = true;
            }
            if let Some(dur) = upd.duration
                && self.items[i].duration.is_empty()
            {
                self.items[i].duration = dur;
                changed = true;
                save = true;
            }
            if let Some(q) = upd.quality
                && self.items[i].quality.is_empty()
            {
                self.items[i].quality = q;
                changed = true;
                save = true;
            }
            if changed {
                self.sync_row(i);
            }
        }
        if save {
            self.save_soon();
        }
    }

    fn sync_all(&mut self) {
        if self.background {
            self.all_rows_dirty = true;
            return;
        }
        self.all_rows_dirty = false;
        self.dirty_ui_rows.clear();
        for i in 0..self.items.len() {
            self.sync_row(i);
        }
    }

    /// Recompute sidebar counters and header total speed (called on structural/state changes,
    /// NOT on every 120 ms tick). Returns the total speed.
    fn refresh_stats(&mut self) -> f64 {
        let speed = self.recompute_stats_cache();
        self.push_stats_to_ui(speed);
        speed
    }

    fn running_count(&self) -> usize {
        self.running_ids.len()
    }

    fn busy(&self) -> bool {
        !self.running_ids.is_empty() || self.items.iter().any(|i| matches!(i.state, State::Queued))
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
            group_mode: self.group_mode,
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
            Some(p) => {
                self.delete_guard.protect(p);
                Target::File(p.clone())
            }
            None => {
                self.delete_guard.protect(&it.dir.join(&it.name));
                Target::Dir(it.dir.clone())
            }
        };
        let (stats, cancel) = (Arc::new(Stats::default()), CancellationToken::new());
        let seeded_done = it.done;
        if seeded_done > 0 {
            stats.set_downloaded(seeded_done);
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
        it.reconcile_gen = it.reconcile_gen.wrapping_add(1);
        it.state = State::Running(Job { stats, cancel, phase, handle, pausing: false, resume: false, started_at: Instant::now(), seeded_done });
        it.reset_speed();
        self.mark_running(id);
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
                self.unmark_running(id);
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
                self.unmark_running(id);
                self.sync_row(i);
                self.refresh_stats();
                self.start(i);
                return;
            }
        }
        let resume = job.pausing && job.resume;
        // Distinguish authoritative engine progress from the historical `seeded_done`
        // pre-populated at launch; if cancelled before the engine established real
        // progress, treat as un-reconciled and schedule fresh disk reconciliation.
        let had_live_progress = stats.received() > 0 || (stats.info().is_some() && stats.downloaded() != job.seeded_done);
        it.reconcile_gen = it.reconcile_gen.wrapping_add(1);
        it.absorb(stats);
        it.reset_speed();
        let is_video_kind = it.file_kind() == FileKind::Video;
        let mut needs_reconcile = false;
        let (mut finished, mut failed) = (None, None);
        it.state = match res {
            Ok(Outcome::Done(path)) => {
                it.reconciled = true;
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
                it.temp_tracks.clear();
                it.temp_tracks_explicit = false;
                finished = Some(it.name.clone());
                State::Done { at: now_secs() }
            }
            Ok(Outcome::Paused) if resume => {
                if had_live_progress {
                    it.reconciled = true;
                }
                it.playable_prefix = is_video_kind
                    && it.path.as_deref().is_some_and(|p| {
                        preview::has_playable_paused_video_owned(p, it.track_ownership(), Some(&it.url), None)
                    });
                State::Queued
            }
            Ok(Outcome::Paused) => {
                if had_live_progress {
                    it.reconciled = true;
                } else if !it.reconciled {
                    needs_reconcile = true;
                }
                it.playable_prefix = is_video_kind
                    && it.path.as_deref().is_some_and(|p| {
                        preview::has_playable_paused_video_owned(p, it.track_ownership(), Some(&it.url), None)
                    });
                State::Paused
            }
            Err(e) => {
                if had_live_progress {
                    it.reconciled = true;
                }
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
        self.unmark_running(id);
        self.sync_row(i);
        if needs_reconcile {
            self.spawn_startup_reconcile_for_ids(&[id]);
        }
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
        if !needs_reconcile {
            self.save_soon();
        }
        // Window already closed and nothing left to do: finish quietly.
        if self.background && !self.busy() {
            self.quit();
        }
    }

    /// Runs on the UI thread while at least one download is active — O(K) in the number
    /// of active downloads rather than scanning the entire history on every 120 ms tick.
    fn tick(&mut self) {
        let now = Instant::now();
        let mut resolved = false;
        let mut need_url_thumbs: Vec<i32> = Vec::new();
        let mut need_partial_thumbs: Vec<(i32, PathBuf, Arc<Stats>)> = Vec::new();
        let mut running_indices: Vec<usize> = Vec::with_capacity(self.running_ids.len());
        self.running_ids.retain(|&id| {
            if let Some(idx) = self.id_to_idx.get(&id).copied()
                && self.items.get(idx).is_some_and(|it| it.job().is_some())
            {
                running_indices.push(idx);
                true
            } else {
                false
            }
        });

        for &i in &running_indices {
            let it = &mut self.items[i];
            let Some(job) = it.job() else { continue };
            let (stats, pausing) = (job.stats.clone(), job.pausing);
            let unnamed = it.path.is_none();
            it.absorb(&stats);
            resolved |= unnamed && it.path.is_some();
            it.update_speed(now, stats.received(), pausing);
            if it.file_kind() == FileKind::Video {
                let (prefix, has_tail) = preview::active_video_playability(&stats);
                it.playable_prefix = prefix >= 64 * 1024;
                if it.thumb_image.is_none() {
                    if !it.remote_thumb_failed
                        && let Some(u) = stats.thumb_url()
                    {
                        let has_url = it.video_prefs.as_ref().and_then(|p| p.thumbnail_url.as_ref()).is_some();
                        if !has_url {
                            let prefs = it.video_prefs.get_or_insert_with(|| ytdlp::VideoPrefs {
                                subtitles: Vec::new(),
                                embed_subtitles: false,
                                embed_thumbnail: true,
                                thumbnail_url: None,
                                embed_chapters: false,
                                chapters: Vec::new(),
                                embed_metadata: None,
                                cookies: None,
                                filename_stem: None,
                                audio_langs: Vec::new(),
                            });
                            prefs.thumbnail_url = Some(u);
                            need_url_thumbs.push(it.id);
                        }
                    } else if let Some(ref dest) = it.path {
                        // Bounded staged retries (at most 3 attempts total):
                        // stage 1: >= 256 KiB prefix (faststart MP4/MKV/WebM/HLS)
                        // stage 2: >= 2 MiB prefix (higher-bitrate streams needing more header/GOP)
                        // stage 3: >= 256 KiB prefix + verified tail (non-faststart MP4 with trailing `moov`)
                        let next_stage = if it.thumb_partial_stage < 3 && prefix >= 256 * 1024 && has_tail {
                            Some(3)
                        } else if it.thumb_partial_stage < 2 && prefix >= 2 * 1024 * 1024 {
                            Some(2)
                        } else if it.thumb_partial_stage == 0 && prefix >= 256 * 1024 {
                            Some(1)
                        } else {
                            None
                        };
                        if let Some(st_num) = next_stage {
                            it.thumb_partial_stage = st_num;
                            need_partial_thumbs.push((it.id, dest.clone(), stats));
                        }
                    }
                }
            } else if it.thumb_image.is_none()
                && let Some(u) = stats.thumb_url()
            {
                let has_url = it.video_prefs.as_ref().and_then(|p| p.thumbnail_url.as_ref()).is_some();
                if !has_url {
                    let prefs = it.video_prefs.get_or_insert_with(|| ytdlp::VideoPrefs {
                        subtitles: Vec::new(),
                        embed_subtitles: false,
                        embed_thumbnail: true,
                        thumbnail_url: None,
                        embed_chapters: false,
                        chapters: Vec::new(),
                        embed_metadata: None,
                        cookies: None,
                        filename_stem: None,
                        audio_langs: Vec::new(),
                    });
                    prefs.thumbnail_url = Some(u);
                    need_url_thumbs.push(it.id);
                }
            }
        }
        stabilize_capped_speeds_indexed(&mut self.items, &running_indices, now, self.limiter.rate());
        let mut speed = 0.0f64;
        for &i in &running_indices {
            self.items[i].update_eta(now);
            if self.items[i].status() == Status::Downloading {
                speed += self.items[i].speed;
            }
            self.sync_row(i);
        }
        if !need_url_thumbs.is_empty() {
            self.spawn_media_for_ids(need_url_thumbs);
        }
        for (id, dest, st) in need_partial_thumbs {
            self.spawn_partial_video_thumb(id, dest, st);
        }
        // Remember the file path right away, so a crash can't orphan the partial.
        if resolved {
            self.save_soon();
            self.recompute_stats_cache();
            self.push_stats_to_ui(speed);
        } else if self.background {
            self.stats_dirty = true;
        } else if let Some(ui) = self.ui.upgrade() {
            ui.set_total_speed(fmt_speed(speed).into());
        }
        self.sample_speed(speed);
        if self.running_ids.is_empty() {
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
        let thumb_gen = self.thumbs.register_fresh(item_id, &self.cfg.data_dir, Some(&self.rt));
        let item_dir = resolve_download_dir(&ui, &initial_name, video_quality, dir);
        let mut item = Item {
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
            thumb_partial_stage: 0,
            remote_thumb_failed: false,
            playable_prefix: false,
            temp_tracks: Vec::new(),
            temp_tracks_explicit: false,
            reconcile_gen: 0,
            reconciled: true,
            thumb_gen,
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
            row_cache: RowCache::default(),
        };
        self.next_id += 1;
        self.model.insert(0, item.row_mut());
        self.items.insert(0, item);
        self.rebuild_item_index();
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
                    begin_window_drag(&vw);
                }
            });
        }
        {
            let w = vw.as_weak();
            vw.on_begin_resize(move |dir| {
                if let Some(vw) = w.upgrade() {
                    begin_window_resize(&vw, dir);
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
        let (headers, title_hint, thumb_hint, sub_hints) = self
            .video_inspect
            .as_ref()
            .map(|s| (s.headers.clone(), s.title_hint.clone(), s.thumb_hint.clone(), s.sub_hints.clone()))
            .unwrap_or_default();
        self.open_video_dialog_target(url, headers, title_hint, thumb_hint, sub_hints, self.video_win_open, true);
    }

    fn open_video_dialog(&mut self, url: &str) {
        self.open_video_dialog_target(url, Vec::new(), None, None, Vec::new(), false, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn open_video_dialog_target(
        &mut self,
        url: &str,
        headers: Vec<(String, String)>,
        title_hint: Option<String>,
        thumb_hint: Option<String>,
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
        let referer = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
            .map(|(_, v)| v.as_str());
        let title_hint = title_hint
            .map(|t| ytdlp::clean_title_hint(&t, referer))
            .filter(|t| !t.is_empty());
        let thumb_hint = thumb_hint
            .map(|t| t.trim().to_string())
            .filter(|t| (t.len() <= 2048 && is_http_link(t)) || ytdlp::is_valid_data_thumb(t));
        self.video_inspect = Some(VideoDialogState {
            seq,
            url: url.to_string(),
            phase: phase.clone(),
            cancel: cancel.clone(),
            playlist_cancel: playlist_cancel.clone(),
            playlist_thumb_cancel: None,
            headers: headers.clone(),
            title_hint: title_hint.clone(),
            thumb_hint: thumb_hint.clone(),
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
            let hdrs_prev = headers.clone();
            let thumb_hint_prev = thumb_hint.clone();
            let cancel_prev = cancel.clone();
            self.rt.spawn(async move {
                let (qt, th, resolved_thumb_url) = ytdlp::quick_preview_with_headers(
                    &client,
                    &u_prev,
                    &hdrs_prev,
                    thumb_hint_prev.as_deref(),
                    &cancel_prev,
                )
                .await;
                if qt.is_none() && th.is_none() {
                    return;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctl(move |c| {
                        if !c.video_inspect.as_ref().is_some_and(|s| s.seq == seq) {
                            return;
                        }
                        if let Some(title) = qt {
                            let mut apply_to_ui = false;
                            if let Some(st) = c.video_inspect.as_mut().filter(|s| s.seq == seq) {
                                if st.title_hint.is_none() {
                                    st.title_hint = Some(title.clone());
                                }
                                if let Some(insp) = st.inspection.as_mut()
                                    && ytdlp::should_apply_title_hint(&insp.title, &insp.url)
                                {
                                    insp.title = title.clone();
                                    for q in &mut insp.qualities {
                                        if let Some(pre) = q.pre_extract.as_mut() {
                                            Arc::make_mut(pre).title = title.clone();
                                        }
                                    }
                                    apply_to_ui = true;
                                }
                            }
                            if let Some(ui) = c.dialog_target()
                                && (apply_to_ui || ui.get_video_dialog_title().is_empty())
                            {
                                ui.set_video_dialog_title(title.into());
                            }
                        }
                        if let Some(ref resolved) = resolved_thumb_url
                            && is_http_link(resolved)
                            && let Some(st) = c.video_inspect.as_mut().filter(|s| s.seq == seq)
                            && st.thumb_hint.as_deref().is_none_or(|h| !is_http_link(h))
                        {
                            st.thumb_hint = Some(resolved.clone());
                            if let Some(insp) = st.inspection.as_mut()
                                && insp.thumbnail_url.is_none()
                            {
                                insp.thumbnail_url = Some(resolved.clone());
                            }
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

        if info.thumbnail_url.is_none()
            && let Some(ref hint) = state.thumb_hint
            && is_http_link(hint)
        {
            info.thumbnail_url = Some(hint.clone());
        }
        let need_thumb = state.thumb.is_none();
        let thumb_url = info
            .thumbnail_url
            .clone()
            .filter(|u| state.thumb_hint.as_deref() != Some(u.as_str()));
        let need_sizes = ytdlp::has_pending_size_probes(&info);
        let probe_qualities = need_sizes.then(|| (info.qualities.clone(), info.duration_secs, state.headers.clone()));
        let thumb_headers = state.headers.clone();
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
            let cancel_th = cancel_bg.clone();
            self.rt.spawn(async move {
                if let Some(t) = ytdlp::fetch_thumbnail_with_headers(&client, &u, &thumb_headers, Some(&cancel_th)).await {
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
            let to_add = filter_new_playlist_entries(&self.items, selected);
            let added = to_add.len();
            if added > 0 {
                let base_id = self.next_id;
                self.next_id += added as i32;
                let mut new_items: Vec<Item> = Vec::with_capacity(added);
                // Preserve newest-first ID order so `entry 1` sits at index 0 with the
                // highest ID in the batch (`1, 2, 3, ..., N`) while avoiding O(N^2) shifts.
                for (offset, entry) in to_add.into_iter().enumerate() {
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
                        audio_langs: Vec::new(),
                    };
                    let item_id = base_id + (added - 1 - offset) as i32;
                    let thumb_gen = self.thumbs.register_fresh(item_id, &self.cfg.data_dir, Some(&self.rt));
                    let entry_dur = entry.duration;
                    new_items.push(Item {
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
                        thumb_partial_stage: 0,
                        remote_thumb_failed: false,
                        playable_prefix: false,
                        temp_tracks: Vec::new(),
                        temp_tracks_explicit: false,
                        reconcile_gen: 0,
                        reconciled: true,
                        thumb_gen,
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
                        row_cache: RowCache::default(),
                    });
                }
                let new_rows: Vec<DownloadItem> = new_items.iter_mut().map(Item::row_mut).collect();
                let old_items = std::mem::replace(&mut self.items, new_items);
                self.items.extend(old_items);
                self.rebuild_item_index();

                let mut all_rows: Vec<DownloadItem> = Vec::with_capacity(self.items.len());
                all_rows.extend(new_rows);
                all_rows.extend(self.model.iter());
                self.model.set_vec(all_rows);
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
            self.refresh_stats();
            if from_standalone {
                if ui.get_page() > 7 {
                    ui.set_page(0);
                    ui.invoke_page_changed(0);
                }
                self.raise();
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
        // Reuse the already-decoded dialog thumbnail immediately in the row, and cache it on disk
        // so restarts never need to re-fetch it; still fetch full-res `thumbnail_url` for embedding.
        let seeded_thumb = state.thumb.as_ref().map(|t| {
            let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&t.rgba, t.width, t.height);
            slint::Image::from_rgba8(buf)
        });
        let cache_dialog_thumb = state.thumb.clone();
        // Reuse the already-downloaded dialog thumbnail directly when it came from the same
        // URL as `info.thumbnail_url` (avoiding duplicate fetches & preserving hotlink-protected
        // posters), while still letting YouTube fetch full-res `maxresdefault` when URLs differ.
        let same_thumb_source = info.thumbnail_url.is_some() && info.thumbnail_url == state.thumb_hint;
        let thumb = if same_thumb_source || info.thumbnail_url.is_none() { state.thumb } else { None };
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
            audio_langs: ytdlp::pre_extract_audio_langs(pre_extract.as_deref()),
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
                    let owned = std::mem::take(&mut self.items[i].temp_tracks);
                    let was_explicit = std::mem::replace(&mut self.items[i].temp_tracks_explicit, false);
                    let ownership = if was_explicit || !owned.is_empty() {
                        ytdlp::TrackOwnership::Explicit(&owned)
                    } else {
                        ytdlp::TrackOwnership::Legacy
                    };
                    ytdlp::cleanup_with_ownership(&old_path, ownership, Some(&self.items[i].url));
                }
                self.items[i].done = 0;
                self.items[i].total = 0;
                self.items[i].playable_prefix = false;
                self.items[i].reconcile_gen = self.items[i].reconcile_gen.wrapping_add(1);
                self.items[i].reconciled = true;
            }
            self.items[i].video_format = Some(format_expr);
            self.items[i].video_prefs = Some(prefs);
            self.items[i].video_pre_extract = pre_extract;
            self.items[i].video_thumb = thumb;
            if self.items[i].thumb_image.is_none() && seeded_thumb.is_some() {
                self.items[i].thumb_image = seeded_thumb;
            }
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
        let thumb_gen = self.thumbs.register_fresh(item_id, &self.cfg.data_dir, Some(&self.rt));
        let mut item = Item {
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
            thumb_partial_stage: 0,
            remote_thumb_failed: false,
            playable_prefix: false,
            temp_tracks: Vec::new(),
            temp_tracks_explicit: false,
            reconcile_gen: 0,
            reconciled: true,
            thumb_gen,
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
            row_cache: RowCache::default(),
        };
        self.next_id += 1;
        self.model.insert(0, item.row_mut());
        self.items.insert(0, item);
        self.rebuild_item_index();
        self.rebuild_grouped();
        if let Some(dt) = cache_dialog_thumb
            && let Some(gate) = self.thumbs.gate_for(item_id, thumb_gen)
        {
            let cp = thumb_file(&self.cfg.data_dir.join("thumbs"), item_id);
            let kind = if is_audio_pick { FileKind::Audio } else { FileKind::Video };
            self.rt.spawn_blocking(move || {
                if gate.is_live()
                    && !cp.is_file()
                    && let Some(buf) = image::RgbaImage::from_raw(dt.width, dt.height, dt.rgba.clone())
                {
                    let _ = encode_and_cache_thumb(image::DynamicImage::ImageRgba8(buf), kind, &cp, Some(&gate));
                }
            });
        }
        self.spawn_media_for_ids(vec![item_id]);
        if self.running_count() < self.max_active() {
            self.start(0);
        } else {
            self.toast("Added to the queue");
        }
        self.refresh_stats();
        if from_standalone {
            if ui.get_page() > 7 {
                ui.set_page(0);
                ui.invoke_page_changed(0);
            }
            self.raise();
        }
        self.save_soon();
    }

    fn pause(&mut self, i: usize) {
        let it = &mut self.items[i];
        it.reconcile_gen = it.reconcile_gen.wrapping_add(1);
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
        let mut re_reconcile = Vec::new();
        for i in 0..self.items.len() {
            match self.items[i].state {
                // Also covers "pausing, resume afterwards": pause() drops that wish.
                State::Running(_) => self.pause(i),
                State::Queued => {
                    self.items[i].reconcile_gen = self.items[i].reconcile_gen.wrapping_add(1);
                    self.items[i].state = State::Paused;
                    if !self.items[i].reconciled {
                        re_reconcile.push(self.items[i].id);
                    }
                    self.sync_row(i);
                }
                _ => {}
            }
        }
        if !re_reconcile.is_empty() {
            self.spawn_startup_reconcile_for_ids(&re_reconcile);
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
            self.items[i].reconcile_gen = self.items[i].reconcile_gen.wrapping_add(1);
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
        self.rebuild_item_index();
        self.model.set_vec(self.items.iter_mut().map(Item::row_mut).collect::<Vec<_>>());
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
        if let Some(tok) = self.active_previews.remove(&id) {
            tok.cancel();
        }
        let it = self.items.remove(i);
        self.rebuild_item_index();
        self.dirty_ui_rows.remove(&it.id);
        self.thumbs.invalidate_and_delete(it.id, &self.cfg.data_dir, Some(&self.rt));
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
                let mut owned = it.temp_tracks;
                let was_explicit = it.temp_tracks_explicit;
                let url = it.url;
                let old_path = it.path;
                self.rt.spawn(async move {
                    let _ = job.handle.await;
                    // Prefer the latest engine destination after job exit (e.g. if a container
                    // switch `.mp4` -> `.mkv` happened right before removal), falling back to UI path.
                    let latest = job.stats.info().map(|i| i.path);
                    let target = latest.clone().or_else(|| old_path.clone());
                    if let Some(ref p) = target {
                        for th in job.stats.tracks() {
                            if let Some(fname) = ytdlp::owned_temp_track_name(p, &th.path)
                                && !owned.contains(&fname)
                            {
                                owned.push(fname);
                            }
                        }
                        let ownership = if was_explicit || !owned.is_empty() {
                            ytdlp::TrackOwnership::Explicit(&owned)
                        } else {
                            ytdlp::TrackOwnership::Legacy
                        };
                        if is_video {
                            ytdlp::cleanup_with_ownership(p, ownership, Some(&url));
                        } else {
                            engine::discard_for_url(p, &url);
                        }
                    }
                    if let (Some(old_p), Some(new_p)) = (&old_path, &latest)
                        && old_p != new_p
                    {
                        let ownership = if was_explicit || !owned.is_empty() {
                            ytdlp::TrackOwnership::Explicit(&owned)
                        } else {
                            ytdlp::TrackOwnership::Legacy
                        };
                        if is_video {
                            ytdlp::cleanup_with_ownership(old_p, ownership, Some(&url));
                        } else {
                            engine::discard_for_url(old_p, &url);
                        }
                    }
                });
            }
            State::Done { .. } => {
                if delete_file
                    && let Some(p) = it.path
                    && let Some((path, ident, del_gen)) = self.delete_guard.queue(p)
                {
                    let guard = self.delete_guard.clone();
                    self.rt.spawn_blocking(move || {
                        match guard.remove_if_unchanged(&path, ident, del_gen) {
                            Ok(true) => {
                                let _ = slint::invoke_from_event_loop(|| with_ctl(|c| c.toast("Deleted file")));
                            }
                            Ok(false) => {}
                            Err(_) => {
                                let _ = slint::invoke_from_event_loop(|| with_ctl(|c| c.toast("Couldn't delete file")));
                            }
                        }
                    });
                }
            }
            _ => {
                if let Some(p) = it.path {
                    let temp_tracks = it.temp_tracks;
                    let temp_tracks_explicit = it.temp_tracks_explicit;
                    let url = it.url;
                    self.rt.spawn_blocking(move || {
                        let ownership = if temp_tracks_explicit || !temp_tracks.is_empty() {
                            ytdlp::TrackOwnership::Explicit(&temp_tracks)
                        } else {
                            ytdlp::TrackOwnership::Legacy
                        };
                        if is_video {
                            ytdlp::cleanup_with_ownership(&p, ownership, Some(&url));
                        } else {
                            engine::discard_for_url(&p, &url);
                        }
                    });
                }
            }
        }
        self.pump_queue();
        self.refresh_stats();
        self.save_soon();
    }

    /// Remove finished downloads from the list (the files stay on disk).
    fn clear_done(&mut self) {
        let before = self.items.len();
        let mut removed_ids = Vec::new();
        self.items.retain(|it| {
            let done = matches!(it.state, State::Done { .. });
            if done {
                removed_ids.push(it.id);
            }
            !done
        });
        let n = before - self.items.len();
        if n > 0 {
            self.thumbs.invalidate_and_delete_batch(removed_ids, &self.cfg.data_dir, Some(&self.rt));
            self.rebuild_item_index();
            self.model.set_vec(self.items.iter_mut().map(Item::row_mut).collect::<Vec<_>>());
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
            let mut removed_ids = Vec::new();
            let mut files_to_delete = Vec::new();
            let mut kept = Vec::with_capacity(self.items.len());
            for it in std::mem::take(&mut self.items) {
                if matches!(it.state, State::Done { .. }) {
                    n += 1;
                    removed_ids.push(it.id);
                    if delete_files
                        && let Some(p) = it.path
                        && let Some(entry) = self.delete_guard.queue(p)
                    {
                        files_to_delete.push(entry);
                    }
                } else {
                    kept.push(it);
                }
            }
            self.items = kept;
            if n > 0 {
                self.thumbs.invalidate_and_delete_batch(removed_ids, &self.cfg.data_dir, Some(&self.rt));
                self.rebuild_item_index();
                self.model.set_vec(self.items.iter_mut().map(Item::row_mut).collect::<Vec<_>>());
                self.rebuild_grouped();
                self.refresh_stats();
                self.save_soon();
            }
            if n == 0 {
                self.toast("Nothing to clear");
            } else if files_to_delete.is_empty() {
                self.toast(&format!("Cleared {n} completed"));
            } else {
                let guard = self.delete_guard.clone();
                self.rt.spawn_blocking(move || {
                    let mut deleted = 0usize;
                    for (p, ident, del_gen) in files_to_delete {
                        if matches!(guard.remove_if_unchanged(&p, ident, del_gen), Ok(true)) {
                            deleted += 1;
                        }
                    }
                    let msg = if deleted > 0 {
                        format!(
                            "Cleared {n} completed · deleted {deleted} file{}",
                            if deleted == 1 { "" } else { "s" }
                        )
                    } else {
                        format!("Cleared {n} completed")
                    };
                    let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.toast(&msg)));
                });
            }
            return;
        }
        let removed: Vec<Item> = std::mem::take(&mut self.items);
        self.rebuild_item_index();
        self.dirty_ui_rows.clear();
        self.all_rows_dirty = false;
        self.grouped_index.clear();
        self.grouped_section_models.clear();
        self.grouped_section_item_ids.clear();
        self.grouped_section_keys.clear();
        for (_, tok) in self.active_previews.drain() {
            tok.cancel();
        }
        let n = removed.len();
        self.model.set_vec(Vec::new());
        self.grouped_model.set_vec(Vec::new());
        self.pending_remove = None;
        let removed_ids: Vec<i32> = removed.iter().map(|it| it.id).collect();
        self.thumbs.invalidate_and_delete_batch(removed_ids, &self.cfg.data_dir, Some(&self.rt));
        let mut files_to_delete = Vec::new();
        let mut inactive_cleanups = Vec::new();
        for it in removed {
            let is_video = it.video_quality.is_some();
            match it.state {
                State::Running(job) => {
                    job.cancel.cancel();
                    let mut owned = it.temp_tracks;
                    let was_explicit = it.temp_tracks_explicit;
                    let url = it.url;
                    let old_path = it.path;
                    self.rt.spawn(async move {
                        let _ = job.handle.await;
                        let latest = job.stats.info().map(|i| i.path);
                        let target = latest.clone().or_else(|| old_path.clone());
                        if let Some(ref p) = target {
                            for th in job.stats.tracks() {
                                if let Some(fname) = ytdlp::owned_temp_track_name(p, &th.path)
                                    && !owned.contains(&fname)
                                {
                                    owned.push(fname);
                                }
                            }
                            let ownership = if was_explicit || !owned.is_empty() {
                                ytdlp::TrackOwnership::Explicit(&owned)
                            } else {
                                ytdlp::TrackOwnership::Legacy
                            };
                            if is_video {
                                ytdlp::cleanup_with_ownership(p, ownership, Some(&url));
                            } else {
                                engine::discard_for_url(p, &url);
                            }
                        }
                        if let (Some(old_p), Some(new_p)) = (&old_path, &latest)
                            && old_p != new_p
                        {
                            let ownership = if was_explicit || !owned.is_empty() {
                                ytdlp::TrackOwnership::Explicit(&owned)
                            } else {
                                ytdlp::TrackOwnership::Legacy
                            };
                            if is_video {
                                ytdlp::cleanup_with_ownership(old_p, ownership, Some(&url));
                            } else {
                                engine::discard_for_url(old_p, &url);
                            }
                        }
                    });
                }
                State::Done { .. } => {
                    if delete_files
                        && let Some(p) = it.path
                        && let Some(entry) = self.delete_guard.queue(p)
                    {
                        files_to_delete.push(entry);
                    }
                }
                _ => {
                    if let Some(p) = it.path {
                        inactive_cleanups.push((p, is_video, it.temp_tracks, it.temp_tracks_explicit, it.url));
                    }
                }
            }
        }
        self.refresh_stats();
        self.save_soon();
        let report_deleted = !files_to_delete.is_empty();
        if !files_to_delete.is_empty() || !inactive_cleanups.is_empty() {
            let guard = self.delete_guard.clone();
            self.rt.spawn_blocking(move || {
                let mut deleted = 0usize;
                for (p, ident, del_gen) in files_to_delete {
                    if matches!(guard.remove_if_unchanged(&p, ident, del_gen), Ok(true)) {
                        deleted += 1;
                    }
                }
                for (p, is_video, temp_tracks, temp_tracks_explicit, url) in inactive_cleanups {
                    let ownership = if temp_tracks_explicit || !temp_tracks.is_empty() {
                        ytdlp::TrackOwnership::Explicit(&temp_tracks)
                    } else {
                        ytdlp::TrackOwnership::Legacy
                    };
                    if is_video {
                        ytdlp::cleanup_with_ownership(&p, ownership, Some(&url));
                    } else {
                        engine::discard_for_url(&p, &url);
                    }
                }
                if report_deleted {
                    let msg = if deleted > 0 {
                        format!(
                            "Cleared {n} download{} · deleted {deleted} file{}",
                            if n == 1 { "" } else { "s" },
                            if deleted == 1 { "" } else { "s" }
                        )
                    } else {
                        format!("Cleared {n} download{}", if n == 1 { "" } else { "s" })
                    };
                    let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.toast(&msg)));
                }
            });
        }
        if !report_deleted {
            self.toast(&if n == 0 {
                "Nothing to clear".to_string()
            } else {
                format!("Cleared {n} download{}", if n == 1 { "" } else { "s" })
            });
        }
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

    fn preview_file(&mut self, id: i32) {
        let Some(i) = self.idx(id) else { return };
        let it = &self.items[i];
        if matches!(it.state, State::Done { .. }) {
            self.open_file(id);
            return;
        }
        if it.file_kind() != FileKind::Video {
            return;
        }
        let Some(dest) = it.path.clone() else {
            self.toast("Preparing preview…");
            return;
        };
        let Some((player_name, player_bin)) = preview::find_player() else {
            self.toast("Install mpv to preview incomplete videos");
            return;
        };

        let (live_stats, dl_cancel) = match &it.state {
            State::Running(job) => (Some(job.stats.clone()), Some(job.cancel.clone())),
            _ => (None, None),
        };
        let tracks = preview::resolve_preview_tracks_owned(
            &dest,
            it.track_ownership(),
            Some(&it.url),
            live_stats.as_ref(),
            dl_cancel.as_ref(),
        );
        let Some(video_track) = tracks.first().filter(|t| t.is_video) else {
            self.toast(if live_stats.is_some() { "Preparing preview…" } else { "Download a little more to preview" });
            return;
        };

        // For paused downloads, require verified video bytes starting at byte 0 before launching MPV.
        if live_stats.is_none() {
            let prefix = video_track.paused_ranges.contiguous_prefix();
            if prefix < 64 * 1024 && !video_track.paused_ranges.complete {
                self.toast("Download a little more to preview");
                return;
            }
        }

        if let Some(prev) = self.active_previews.remove(&id) {
            prev.cancel();
        }
        let srv_cancel = CancellationToken::new();
        self.active_previews.insert(id, srv_cancel.clone());
        let title = it.name.clone();
        let active_wait = live_stats.is_some() && {
            let p = video_track
                .live_stats
                .as_ref()
                .map(|s| s.ranges_snapshot().contiguous_prefix())
                .unwrap_or(0);
            p < 64 * 1024
        };
        self.toast(if active_wait { "Preparing preview…" } else { "Opening preview…" });

        let cancel_for_task = srv_cancel.clone();
        self.rt.spawn(async move {
            let Ok(srv) = preview::start_server(tracks, cancel_for_task.clone()).await else {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctl(move |ctl| {
                        ctl.active_previews.remove(&id);
                        ctl.toast("Couldn't start preview");
                    });
                });
                return;
            };
            match preview::spawn_player(&player_name, &player_bin, &title, &srv.video_url, &srv.audio_urls) {
                Ok(mut child) => {
                    tokio::select! {
                        _ = child.wait() => {}
                        _ = cancel_for_task.cancelled() => {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                        }
                    }
                    srv.cancel.cancel();
                    let _ = slint::invoke_from_event_loop(move || {
                        with_ctl(move |ctl| {
                            if ctl.active_previews.get(&id).is_some_and(|c| c.is_cancelled()) {
                                ctl.active_previews.remove(&id);
                            }
                        });
                    });
                }
                Err(_) => {
                    srv.cancel.cancel();
                    let _ = slint::invoke_from_event_loop(move || {
                        with_ctl(move |ctl| {
                            ctl.active_previews.remove(&id);
                            ctl.toast("Couldn't launch video player");
                        });
                    });
                }
            }
        });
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
            ipc::Request::Add { url, headers, filename, intercept: _, verified: _, open_dialog, media, subtitles, thumbnail } => {
                let trimmed = url.trim();
                let is_video = ytdlp::is_video_url(trimmed);
                if from_extension && open_dialog && (is_video || media) {
                    self.open_video_dialog_target(trimmed, headers.into_iter().collect(), filename, thumbnail, subtitles, true, false);
                    return ipc::Reply::ok();
                }
                if ytdlp::is_playlist_url(trimmed) {
                    self.open_video_dialog_target(trimmed, headers.into_iter().collect(), filename, thumbnail, subtitles, from_extension, false);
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
        // Incrementally refresh ONLY rows/structures that actually changed while hidden
        // instead of reconstructing the entire history model on every window raise.
        if self.all_rows_dirty {
            self.sync_all();
        } else if !self.dirty_ui_rows.is_empty() {
            let dirty: Vec<i32> = self.dirty_ui_rows.drain().collect();
            for id in dirty {
                if let Some(i) = self.idx(id) {
                    self.sync_row(i);
                }
            }
        }
        if self.grouped_dirty {
            self.rebuild_grouped();
        }
        if self.stats_dirty || was_background {
            self.refresh_stats();
        }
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
        for (_, tok) in self.active_previews.drain() {
            tok.cancel();
        }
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
                it.temp_tracks.clear();
                it.temp_tracks_explicit = false;
                it.state = State::Done { at: now_secs() };
            }
        }
        self.running_ids.clear();
    }

    /// Pause everything and wait (briefly) for the engine and dedicated HLS writers
    /// to flush and persist their state.
    fn shutdown(&mut self) {
        self.viewport_timer.stop();
        self.media_scheduler.stop();
        self.thumbs.cancel_all();
        self.shutdown_jobs();
        let _ = ytdlp::wait_for_hls_writers(Duration::from_secs(5));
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
        let loaded_settings = store::try_load_settings(&cfg.data_dir);
        let s = loaded_settings.clone().unwrap_or_default();
        let group_mode = s.group_mode.clamp(0, 2);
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
        let history_outcome = store::load_history_outcome(&cfg.data_dir);
        let has_bad_history = cfg.data_dir.join("downloads.json.bad").exists();
        let (loaded_history, safe_to_sweep_orphans) = match history_outcome {
            store::LoadOutcome::Loaded(h) => (Some(h), !has_bad_history),
            store::LoadOutcome::Missing => (None, !has_bad_history),
            store::LoadOutcome::Failed => (None, false),
        };
        let mut items: Vec<Item> = loaded_history
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(Item::from_saved)
            .collect();
        let model = Rc::new(VecModel::from(items.iter_mut().map(Item::row_mut).collect::<Vec<_>>()));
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
                if let Some(u) = c.ui.upgrade() {
                    u.set_list_scroll_y(0.0);
                }
                c.rebuild_grouped();
                c.reprioritize_media_queue();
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
        let persist = PersistQueue::with_initial(
            cfg.data_dir.clone(),
            loaded_settings,
            loaded_history,
            |msg| {
                let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.toast(msg)));
            },
        );
        let thumbs = ThumbRegistry::default();
        for it in &mut items {
            it.thumb_gen = thumbs.register_existing(it.id);
        }
        if safe_to_sweep_orphans {
            thumbs.spawn_orphan_cleanup(&cfg.data_dir, rt.handle());
        }
        let ctl = Rc::new(RefCell::new(Ctl {
            ui: ui.as_weak(),
            rt: rt.handle().clone(),
            client,
            limiter: RateLimiter::new(speed_limit(s.speed_limit)),
            next_id: items.iter().map(|i| i.id).max().unwrap_or(0) + 1,
            items,
            id_to_idx: HashMap::new(),
            running_ids: Vec::new(),
            model,
            grouped_model,
            grouped_index: HashMap::new(),
            grouped_section_models: Vec::new(),
            grouped_section_item_ids: Vec::new(),
            grouped_section_keys: HashMap::new(),
            collapse_gen: HashMap::new(),
            group_mode,
            collapsed_groups: HashSet::new(),
            current_page: 0,
            stats_cache: SidebarCounters::default(),
            dirty_ui_rows: HashSet::new(),
            all_rows_dirty: false,
            grouped_dirty: false,
            stats_dirty: false,
            cfg,
            persist,
            tick: Timer::default(),
            save: Timer::default(),
            settings: Timer::default(),
            update_timer: Timer::default(),
            update_progress_timer: Timer::default(),
            tool_progress_timer: Timer::default(),
            video_inspect_timer: Timer::default(),
            viewport_timer: Timer::default(),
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
            active_previews: HashMap::new(),
            media_sem: Arc::new(tokio::sync::Semaphore::new(3)),
            media_scheduler: MediaScheduler::default(),
            thumbs,
            delete_guard: PendingFileDeletes::default(),
        }));
        CTL.with(|c| *c.borrow_mut() = Rc::downgrade(&ctl));
        {
            let mut c = ctl.borrow_mut();
            c.rebuild_item_index();
            c.refresh_stats();
            c.rebuild_grouped();
            c.spawn_startup_reconcile_and_media();
            c.sync_tools_summary();
        }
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
            on_preview_file => |c, id| c.preview_file(id);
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
            on_viewport_changed => |c| c.schedule_viewport_reprioritize();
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
        ui.on_begin_drag({
            let w = ui.as_weak();
            move || {
                if let Some(ui) = w.upgrade() {
                    begin_window_drag(&ui);
                }
            }
        });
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
                if let Some(ui) = w.upgrade() {
                    begin_window_resize(&ui, dir);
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
            thumb_partial_stage: 0,
            remote_thumb_failed: false,
            playable_prefix: false,
            temp_tracks: Vec::new(),
            temp_tracks_explicit: false,
            reconcile_gen: 0,
            reconciled: true,
            thumb_gen: 0,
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
            row_cache: RowCache::default(),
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
        let (w, h, _) = extract_local_preview(&img_path, FileKind::Image, &cache, None).unwrap();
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
        let (w, h, _) = extract_local_preview(&epub_path, FileKind::Doc, &cache_epub, None).unwrap();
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
        let (w, h, _) = extract_local_preview(&apk_path, FileKind::App, &cache_apk, None).unwrap();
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
            temp_tracks: None,
        };
        let mut it = Item::from_saved(saved.clone());
        // Startup `from_saved` performs zero synchronous disk I/O.
        assert_eq!((it.done, it.total), (0, 1000));
        let updates = run_startup_reconcile(collect_startup_reconcile_targets(std::slice::from_ref(&it)));
        assert_eq!(updates.len(), 1);
        let (row_changed, prog_changed) = apply_startup_reconcile_to_item(&mut it, &updates[0]);
        assert!(row_changed && prog_changed);
        assert_eq!((it.done, it.total), (800, 1000));

        // Corrupt/missing .part size falls back to history's saved done.
        std::fs::File::create(&part).unwrap().set_len(500).unwrap();
        let mut fallback = Item::from_saved(saved);
        let fb_updates = run_startup_reconcile(collect_startup_reconcile_targets(std::slice::from_ref(&fallback)));
        let (_, fb_prog) = apply_startup_reconcile_to_item(&mut fallback, &fb_updates[0]);
        assert!(!fb_prog);
        assert_eq!((fallback.done, fallback.total), (0, 1000));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playlist_dedupe_filters_existing_and_intra_batch_duplicates_preserving_order() {
        let mut done_item = test_item();
        done_item.id = 1;
        done_item.url = "https://www.youtube.com/watch?v=doneVid0001".into();
        done_item.video_quality = Some(0);
        done_item.state = State::Done { at: 100 };

        let mut active_item = test_item();
        active_item.id = 2;
        active_item.url = "https://www.youtube.com/watch?v=busyVid0002&list=PLold".into();
        active_item.video_quality = Some(0);
        active_item.state = State::Paused;

        let mk_entry = |index: usize, url: &str, title: &str| ytdlp::PlaylistEntry {
            index,
            id: None,
            url: url.into(),
            title: title.into(),
            duration: "3:00".into(),
            duration_secs: Some(180.0),
            thumbnail_url: None,
        };

        let selected = vec![
            mk_entry(1, "https://youtu.be/doneVid0001?t=10", "Completed Can Redownload"),
            mk_entry(2, "https://youtu.be/busyVid0002?t=5", "Duplicate Of Unfinished"),
            mk_entry(3, "https://www.youtube.com/watch?v=freshVid003&list=PL1", "Fresh First"),
            mk_entry(4, "https://youtu.be/freshVid003?si=dup", "Intra-batch Canonical Dup"),
            mk_entry(5, "https://www.youtube.com/watch?v=freshVid004", "Fresh Second"),
        ];

        let kept = filter_new_playlist_entries(&[done_item, active_item], selected);
        let kept_titles: Vec<&str> = kept.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(
            kept_titles,
            vec!["Completed Can Redownload", "Fresh First", "Fresh Second"],
            "must allow completed redownload, skip unfinished canonical match, dedupe within batch, and preserve order"
        );
    }

    #[test]
    fn startup_reconcile_skips_non_video_preview_and_rejects_stale_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path();

        // 1. Non-video `.zip` with >64 KiB downloaded: progress reconciles, playable_prefix MUST stay false.
        let zip_dest = dl_dir.join("archive.zip");
        let zip_part = dl_dir.join("archive.zip.part");
        let zip_meta = dl_dir.join("archive.zip.part.json");
        std::fs::File::create(&zip_part).unwrap().set_len(1_000_000).unwrap();
        std::fs::write(
            &zip_meta,
            r#"{"url":"https://example.com/archive.zip","total":1000000,"segments":[[500000,1000000]]}"#,
        )
        .unwrap();

        // 2. Paused video with >=64 KiB HLS track: playable_prefix MUST become true.
        let vid_dest = dl_dir.join("clip.mp4");
        let vid_track_part = dl_dir.join("clip.mp4.sdm-v.312.mp4.part");
        let vid_track_hls = dl_dir.join("clip.mp4.sdm-v.312.mp4.hls.json");
        std::fs::write(&vid_track_part, vec![0u8; 128 * 1024]).unwrap();
        std::fs::write(
            &vid_track_hls,
            r#"{"key":"ytdlp:vid00000001:312:v","total_segs":10,"next_seg":1,"written":131072,"init_bytes":0,"media_done":1,"media_bytes":131072,"media_secs":5.0}"#,
        )
        .unwrap();

        let mk_saved = |id: i32, name: &str, dest: &std::path::Path, is_vid: bool| Saved {
            id,
            url: format!("https://example.com/{name}"),
            name: name.into(),
            dir: dl_dir.to_string_lossy().into_owned(),
            path: Some(dest.to_string_lossy().into_owned()),
            total: 1_000_000,
            done: 0,
            complete: false,
            connections: 8,
            finished: None,
            headers: Vec::new(),
            video_quality: is_vid.then_some(0),
            video_format: None,
            video_prefs: None,
            duration: None,
            quality: None,
            temp_tracks: None,
        };

        let mut items = vec![
            Item::from_saved(mk_saved(1, "archive.zip", &zip_dest, false)),
            Item::from_saved(mk_saved(2, "clip.mp4", &vid_dest, true)),
        ];
        let targets = collect_startup_reconcile_targets(&items);
        assert!(!targets[0].is_video, "non-video archive must skip preview discovery");
        assert!(targets[1].is_video, "video item must enable preview discovery");
        let updates = run_startup_reconcile(targets);
        assert_eq!(updates.len(), 2);

        // Apply to untouched items.
        let (rc0, pc0) = apply_startup_reconcile_to_item(&mut items[0], &updates[0]);
        assert!(rc0 && pc0);
        assert_eq!((items[0].done, items[0].total), (500_000, 1_000_000));
        assert!(!items[0].playable_prefix, "non-video .zip must never become playable_prefix");

        let (rc1, _) = apply_startup_reconcile_to_item(&mut items[1], &updates[1]);
        assert!(rc1);
        assert!(items[1].playable_prefix, "paused video with >=64KiB track must become playable_prefix");

        // Stale case A: item was resumed and paused again (ABA back to Paused with newer progress & bumped gen).
        let mut aba = Item::from_saved(mk_saved(1, "archive.zip", &zip_dest, false));
        aba.done = 900_000;
        aba.reconcile_gen = aba.reconcile_gen.wrapping_add(1);
        let (rc_aba, pc_aba) = apply_startup_reconcile_to_item(&mut aba, &updates[0]);
        assert!(!rc_aba && !pc_aba, "ABA generation mismatch must reject stale update");
        assert_eq!(aba.done, 900_000);

        // Stale case B: item is now Running.
        let mut running = Item::from_saved(mk_saved(1, "archive.zip", &zip_dest, false));
        running.done = 750_000;
        let _rt = attach_running(&mut running);
        let (rc_run, pc_run) = apply_startup_reconcile_to_item(&mut running, &updates[0]);
        assert!(!rc_run && !pc_run, "Running item must reject stale update");
        assert_eq!(running.done, 750_000);

        // Stale case C: item path changed (e.g. container switch .mp4 -> .mkv).
        let mut moved = Item::from_saved(mk_saved(2, "clip.mp4", &vid_dest, true));
        moved.path = Some(dl_dir.join("clip.mkv"));
        let (rc_mov, _) = apply_startup_reconcile_to_item(&mut moved, &updates[1]);
        assert!(!rc_mov, "path change must reject stale update");
        assert!(!moved.playable_prefix);

        // Stale case D: item completed before reconcile returned.
        let mut finished = Item::from_saved(mk_saved(1, "archive.zip", &zip_dest, false));
        finished.done = 1_000_000;
        finished.state = State::Done { at: 123 };
        let (rc_done, _) = apply_startup_reconcile_to_item(&mut finished, &updates[0]);
        assert!(!rc_done, "completed item must reject stale update");
        assert_eq!(finished.done, 1_000_000);

        // Multi-track YouTube restore: 64 KiB video + 64 KiB audio => 128 KiB / 640 KiB (20%) + playable preview.
        let yt_dest = dl_dir.join("yt_multi.mp4");
        let yt_v = dl_dir.join("yt_multi.mp4.sdm-v.312.mp4");
        let yt_a = dl_dir.join("yt_multi.mp4.sdm-a.234.m4a");
        std::fs::File::create(dl_dir.join("yt_multi.mp4.sdm-v.312.mp4.part")).unwrap().set_len(512 * 1024).unwrap();
        std::fs::write(
            dl_dir.join("yt_multi.mp4.sdm-v.312.mp4.part.json"),
            r#"{"url":"ytdlp:123456789ab:312:v","total":524288,"segments":[[65536,524288]]}"#,
        )
        .unwrap();
        std::fs::File::create(dl_dir.join("yt_multi.mp4.sdm-a.234.m4a.part")).unwrap().set_len(128 * 1024).unwrap();
        std::fs::write(
            dl_dir.join("yt_multi.mp4.sdm-a.234.m4a.part.json"),
            r#"{"url":"ytdlp:123456789ab:234:a","total":131072,"segments":[[65536,131072]]}"#,
        )
        .unwrap();
        let _ = (yt_v, yt_a);
        let mut yt_saved = mk_saved(3, "yt_multi.mp4", &yt_dest, true);
        yt_saved.url = "https://www.youtube.com/watch?v=123456789ab".into();
        yt_saved.total = 0;
        yt_saved.done = 0;
        yt_saved.temp_tracks = Some(vec!["yt_multi.mp4.sdm-v.312.mp4".into(), "yt_multi.mp4.sdm-a.234.m4a".into()]);
        let mut yt_item = Item::from_saved(yt_saved);
        assert!(!yt_item.reconciled);
        let yt_updates = run_startup_reconcile(collect_startup_reconcile_targets(std::slice::from_ref(&yt_item)));
        let (rc_yt, pc_yt) = apply_startup_reconcile_to_item(&mut yt_item, &yt_updates[0]);
        assert!(rc_yt && pc_yt && yt_item.reconciled);
        assert_eq!((yt_item.done, yt_item.total), (128 * 1024, 640 * 1024));
        assert!(yt_item.playable_prefix);

        // When combined total cannot be determined, preserve existing `it.total` (and never turn 0 into 100%).
        let mut preserve_total = Item::from_saved(mk_saved(4, "yt_multi.mp4", &yt_dest, true));
        preserve_total.total = 900_000;
        preserve_total.done = 0;
        let partial_upd = StartupReconcileUpdate {
            id: 4,
            expected_gen: 0,
            expected_path: yt_dest.clone(),
            progress: Some((128 * 1024, None)),
            playable_prefix: true,
        };
        apply_startup_reconcile_to_item(&mut preserve_total, &partial_upd);
        assert_eq!((preserve_total.done, preserve_total.total), (128 * 1024, 900_000));

        // Ownership consistency #1: different YouTube video ID must disable progress, `can_preview`, AND paused playback resolver.
        let mut wrong_vid_saved = mk_saved(5, "yt_multi.mp4", &yt_dest, true);
        wrong_vid_saved.url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into();
        wrong_vid_saved.total = 640 * 1024;
        wrong_vid_saved.done = 0;
        let mut wrong_vid_item = Item::from_saved(wrong_vid_saved);
        let wv_updates = run_startup_reconcile(collect_startup_reconcile_targets(std::slice::from_ref(&wrong_vid_item)));
        apply_startup_reconcile_to_item(&mut wrong_vid_item, &wv_updates[0]);
        assert_eq!(wrong_vid_item.done, 0, "foreign video ID must not restore progress");
        assert!(!wrong_vid_item.playable_prefix, "foreign video ID must not enable preview");
        assert!(
            preview::resolve_preview_tracks_owned(
                &yt_dest,
                wrong_vid_item.track_ownership(),
                Some(&wrong_vid_item.url),
                None,
                None,
            )
            .is_empty(),
            "foreign video ID must not return foreign tracks to preview playback"
        );

        // Ownership consistency #2: invalid explicit `temp_tracks` filtered to empty MUST NOT fall back to legacy discovery,
        // AND must persist that explicit empty ownership across save -> reload -> remove!
        let mut invalid_explicit_saved = mk_saved(6, "yt_multi.mp4", &yt_dest, true);
        invalid_explicit_saved.url = "https://www.youtube.com/watch?v=123456789ab".into();
        invalid_explicit_saved.total = 640 * 1024;
        invalid_explicit_saved.done = 0;
        invalid_explicit_saved.temp_tracks = Some(vec!["../outside.mp4".into(), "yt_multi.mp4".into()]);
        let mut invalid_explicit_item = Item::from_saved(invalid_explicit_saved);
        assert!(invalid_explicit_item.temp_tracks_explicit);
        assert!(invalid_explicit_item.temp_tracks.is_empty());
        let ie_updates =
            run_startup_reconcile(collect_startup_reconcile_targets(std::slice::from_ref(&invalid_explicit_item)));
        apply_startup_reconcile_to_item(&mut invalid_explicit_item, &ie_updates[0]);
        assert_eq!(invalid_explicit_item.done, 0, "invalid explicit temp_tracks must not fall back to legacy tracks");
        assert!(!invalid_explicit_item.playable_prefix, "invalid explicit temp_tracks must not enable preview");
        assert!(
            preview::resolve_preview_tracks_owned(
                &yt_dest,
                invalid_explicit_item.track_ownership(),
                Some(&invalid_explicit_item.url),
                None,
                None,
            )
            .is_empty(),
            "invalid explicit temp_tracks must not resolve tracks for playback"
        );

        // Save -> JSON round-trip -> restart -> verify still Explicit([]) -> remove -> unowned tracks survive!
        let serialized = serde_json::to_vec(&invalid_explicit_item.saved()).unwrap();
        let reloaded_saved: Saved = serde_json::from_slice(&serialized).unwrap();
        assert_eq!(reloaded_saved.temp_tracks, Some(Vec::new()), "explicit empty temp_tracks must persist as Some([])");
        let mut restarted = Item::from_saved(reloaded_saved);
        assert!(restarted.temp_tracks_explicit, "restarted item must preserve explicit ownership flag");
        assert!(restarted.temp_tracks.is_empty());
        let rs_updates = run_startup_reconcile(collect_startup_reconcile_targets(std::slice::from_ref(&restarted)));
        apply_startup_reconcile_to_item(&mut restarted, &rs_updates[0]);
        assert_eq!(restarted.done, 0, "restarted item must still not fall back to legacy tracks");
        assert!(!restarted.playable_prefix, "restarted item must still not enable preview");
        ytdlp::cleanup_with_ownership(&yt_dest, restarted.track_ownership(), Some(&restarted.url));
        assert!(dl_dir.join("yt_multi.mp4.sdm-v.312.mp4.part").exists(), "unowned video .part must survive post-restart remove");
        assert!(dl_dir.join("yt_multi.mp4.sdm-v.312.mp4.part.json").exists(), "unowned video .part.json must survive post-restart remove");
        assert!(dl_dir.join("yt_multi.mp4.sdm-a.234.m4a.part").exists(), "unowned audio .part must survive post-restart remove");
        assert!(dl_dir.join("yt_multi.mp4.sdm-a.234.m4a.part.json").exists(), "unowned audio .part.json must survive post-restart remove");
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
            seeded_done: 0,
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
            audio_langs: vec!["en".into(), "es".into()],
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
            seeded_done: 0,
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

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch2_startup_history() {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("Downloads");
        std::fs::create_dir_all(&dl_dir).unwrap();
        // Populate 5,000 unrelated files in the shared downloads directory.
        for i in 0..5000 {
            let _ = std::fs::File::create(dl_dir.join(format!("unrelated_{i:04}.dat")));
        }

        // Build 1,000 history items: 900 completed, 50 unfinished non-videos, 50 unfinished videos.
        let mut history = Vec::with_capacity(1000);
        for i in 0..900 {
            history.push(Saved {
                id: i + 1,
                url: format!("https://example.com/done_{i}.zip"),
                name: format!("done_{i}.zip"),
                dir: dl_dir.to_string_lossy().into_owned(),
                path: Some(dl_dir.join(format!("done_{i}.zip")).to_string_lossy().into_owned()),
                total: 10_000_000,
                done: 10_000_000,
                complete: true,
                connections: 8,
                finished: Some(1_700_000_000 + i as u64),
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: None,
            });
        }
        for i in 0..50 {
            let dest = dl_dir.join(format!("archive_{i:02}.zip"));
            let part = dl_dir.join(format!("archive_{i:02}.zip.part"));
            let meta = dl_dir.join(format!("archive_{i:02}.zip.part.json"));
            std::fs::File::create(&part).unwrap().set_len(1_000_000).unwrap();
            std::fs::write(
                &meta,
                format!("{{\"url\":\"https://example.com/archive_{i:02}.zip\",\"total\":1000000,\"etag\":null,\"last_modified\":null,\"segments\":[[500000,1000000]]}}"),
            )
            .unwrap();
            history.push(Saved {
                id: 901 + i,
                url: format!("https://example.com/archive_{i:02}.zip"),
                name: format!("archive_{i:02}.zip"),
                dir: dl_dir.to_string_lossy().into_owned(),
                path: Some(dest.to_string_lossy().into_owned()),
                total: 1_000_000,
                done: 0,
                complete: false,
                connections: 8,
                finished: None,
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: None,
            });
        }
        for i in 0..50 {
            let dest = dl_dir.join(format!("clip_{i:02}.mp4"));
            if i < 5 {
                let tr_part = dl_dir.join(format!("clip_{i:02}.mp4.sdm-v.312.mp4.part"));
                let tr_hls = dl_dir.join(format!("clip_{i:02}.mp4.sdm-v.312.mp4.hls.json"));
                std::fs::write(&tr_part, vec![0u8; 128 * 1024]).unwrap();
                std::fs::write(
                    &tr_hls,
                    format!("{{\"key\":\"ytdlp:vid{i:08}:312:v\",\"total_segs\":10,\"next_seg\":1,\"written\":131072,\"init_bytes\":0,\"media_done\":1,\"media_bytes\":131072,\"media_secs\":5.0}}"),
                )
                .unwrap();
            }
            history.push(Saved {
                id: 951 + i,
                url: format!("https://www.youtube.com/watch?v=vid{i:08}"),
                name: format!("clip_{i:02}.mp4"),
                dir: dl_dir.to_string_lossy().into_owned(),
                path: Some(dest.to_string_lossy().into_owned()),
                total: 10_000_000,
                done: 131_072,
                complete: false,
                connections: 8,
                finished: None,
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: Some("312+234".into()),
                video_prefs: None,
                duration: None,
                quality: Some("1080p".into()),
                temp_tracks: None,
            });
        }

        let t0 = Instant::now();
        let mut items: Vec<Item> = history.into_iter().map(Item::from_saved).collect();
        let ui_dt = t0.elapsed();

        let t1 = Instant::now();
        let targets = collect_startup_reconcile_targets(&items);
        let updates = run_startup_reconcile(targets);
        let bg_dt = t1.elapsed();

        let t2 = Instant::now();
        for upd in &updates {
            if let Some(it) = items.iter_mut().find(|x| x.id == upd.id) {
                apply_startup_reconcile_to_item(it, upd);
            }
        }
        let apply_dt = t2.elapsed();

        let playable_cnt = items.iter().filter(|it| it.playable_prefix).count();
        let reconciled_zips = items.iter().filter(|it| it.name.ends_with(".zip") && !matches!(it.state, State::Done { .. }) && it.done == 500_000).count();
        assert_eq!(playable_cnt, 5, "only the 5 paused videos should be playable");
        assert_eq!(reconciled_zips, 50);
        eprintln!(
            "[BENCH startup_history 1000items/5000files] ui_from_saved={:.3}ms bg_reconcile={:.3}ms apply={:.3}ms playable={playable_cnt} zips_reconciled={reconciled_zips}",
            ui_dt.as_secs_f64() * 1000.0,
            bg_dt.as_secs_f64() * 1000.0,
            apply_dt.as_secs_f64() * 1000.0
        );
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch3_playlist_dedupe_and_insert() {
        let mut existing: Vec<Item> = (0..500)
            .map(|i| {
                let mut it = test_item();
                it.id = i + 1;
                it.url = format!("https://www.youtube.com/watch?v=ex{i:09}&list=PLexist");
                it.name = format!("Existing {i}");
                it.video_quality = Some(0);
                it.state = State::Paused;
                it
            })
            .collect();

        let mut selected: Vec<ytdlp::PlaylistEntry> = Vec::with_capacity(200);
        for i in 0..180 {
            selected.push(ytdlp::PlaylistEntry {
                index: i + 1,
                id: Some(format!("nw{i:09}")),
                url: format!("https://www.youtube.com/watch?v=nw{i:09}&list=PLnew"),
                title: format!("Playlist Video {}", i + 1),
                duration: "10:00".into(),
                duration_secs: Some(600.0),
                thumbnail_url: None,
            });
        }
        // 10 matching existing unfinished downloads (via youtu.be canonical variant)
        for i in 0..10 {
            selected.push(ytdlp::PlaylistEntry {
                index: 181 + i,
                id: Some(format!("ex{i:09}")),
                url: format!("https://youtu.be/ex{i:09}?t=42"),
                title: format!("Dup Existing {i}"),
                duration: "5:00".into(),
                duration_secs: Some(300.0),
                thumbnail_url: None,
            });
        }
        // 10 duplicates within the incoming batch itself
        for i in 0..10 {
            selected.push(ytdlp::PlaylistEntry {
                index: 191 + i,
                id: Some(format!("nw{i:09}")),
                url: format!("https://youtu.be/nw{i:09}?si=abc"),
                title: format!("Dup Batch {i}"),
                duration: "10:00".into(),
                duration_secs: Some(600.0),
                thumbnail_url: None,
            });
        }

        let t0 = Instant::now();
        let to_add = filter_new_playlist_entries(&existing, selected);
        let dedupe_dt = t0.elapsed();

        let t1 = Instant::now();
        let added = to_add.len();
        let base_id = 501;
        let mut new_items: Vec<Item> = Vec::with_capacity(added);
        for (offset, entry) in to_add.into_iter().enumerate() {
            let mut it = test_item();
            it.id = base_id + (added - 1 - offset) as i32;
            it.url = entry.url;
            it.name = entry.title;
            it.video_quality = Some(0);
            new_items.push(it);
        }
        let old = std::mem::replace(&mut existing, new_items);
        existing.extend(old);
        let insert_dt = t1.elapsed();
        assert_eq!(existing.len(), 680, "must dedupe both existing matches and intra-batch duplicates");
        eprintln!(
            "[BENCH playlist 200vs500] dedupe={:.3}ms insert={:.3}ms total={:.3}ms final_len={}",
            dedupe_dt.as_secs_f64() * 1000.0,
            insert_dt.as_secs_f64() * 1000.0,
            (dedupe_dt + insert_dt).as_secs_f64() * 1000.0,
            existing.len()
        );
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch4_ffmpeg_completed_thumb() {
        let Some(ffmpeg) = tools::find_tool("ffmpeg").or_else(|| preview::find_in_path("ffmpeg")) else {
            eprintln!("[BENCH ffmpeg_thumb] skipped (ffmpeg missing)");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        for (label, size) in [("1080p", "1920x1080"), ("4k", "3840x2160")] {
            let vid = tmp.path().join(format!("sample_{label}.mp4"));
            let ok = std::process::Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size={size}:rate=24:duration=1"),
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+faststart",
                ])
                .arg(&vid)
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "failed to generate {label} sample");

            let cache = tmp.path().join(format!("thumb_{label}.png"));
            let iters = 5usize;
            let t0 = Instant::now();
            let mut last = None;
            for _ in 0..iters {
                let _ = std::fs::remove_file(&cache);
                last = extract_thumb_with_ffmpeg(&vid, FileKind::Video, &cache, None);
            }
            let dt = t0.elapsed();
            let (w, h, _) = last.expect("thumb extracted");
            let cached_bytes = std::fs::metadata(&cache).map(|m| m.len()).unwrap_or(0);
            assert_eq!((w, h), (144, 80));
            eprintln!(
                "[BENCH ffmpeg_thumb {label} iters={iters}] avg={:.3}ms cached_png={cached_bytes}B dims={w}x{h}",
                dt.as_secs_f64() * 1000.0 / iters as f64
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_kills_process_group_and_descendants_within_deadline() {
        // 1. Direct sleeping process.
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 2"]);
        let t0 = Instant::now();
        let out = preview::run_command_with_timeout(cmd, None, Duration::from_millis(120), 64 * 1024, None);
        let dt = t0.elapsed();
        assert!(out.is_none(), "direct sleeping subprocess must return None");
        assert!(dt < Duration::from_millis(700), "direct sleeping subprocess took too long: {dt:?}");

        // 2. Child with sleeping descendant holding stdout.
        let mut cmd2 = std::process::Command::new("sh");
        cmd2.args(["-c", "sleep 2 & wait"]);
        let t1 = Instant::now();
        let out2 = preview::run_command_with_timeout(cmd2, None, Duration::from_millis(120), 64 * 1024, None);
        let dt2 = t1.elapsed();
        assert!(out2.is_none(), "child with sleeping descendant must return None");
        assert!(dt2 < Duration::from_millis(700), "child with sleeping descendant stalled past deadline: {dt2:?}");

        // 3. Parent exits immediately while sleeping descendant inherits stdout.
        let mut cmd3 = std::process::Command::new("sh");
        cmd3.args(["-c", "sleep 2 & exit 0"]);
        let t2 = Instant::now();
        let out3 = preview::run_command_with_timeout(cmd3, None, Duration::from_millis(120), 64 * 1024, None);
        let dt3 = t2.elapsed();
        assert!(out3.is_none(), "exited parent with stdout-retaining descendant must time out");
        assert!(
            dt3 < Duration::from_millis(700),
            "exited parent with stdout-retaining descendant stalled past deadline: {dt3:?}"
        );

        // 4. CancellationToken aborts a running subprocess early.
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cancel_bg.cancel();
        });
        let mut cmd4 = std::process::Command::new("sh");
        cmd4.args(["-c", "sleep 2 & wait"]);
        let t3 = Instant::now();
        let out4 = preview::run_command_with_timeout(
            cmd4,
            None,
            Duration::from_secs(5),
            64 * 1024,
            Some(&cancel),
        );
        let dt4 = t3.elapsed();
        assert!(out4.is_none(), "cancelled subprocess must return None");
        assert!(dt4 < Duration::from_millis(700), "cancelled subprocess took too long: {dt4:?}");
    }

    #[tokio::test]
    async fn fetch_bounded_bytes_enforces_limit_across_all_thumbnail_paths() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let bytes_sent_chunked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bytes_sent_srv = bytes_sent_chunked.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let sent = bytes_sent_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/too-big-cl" {
                        let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 10485760\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(hdr.as_bytes()).await;
                    } else if path == "/too-big-chunked" {
                        let hdr = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                        if s.write_all(hdr.as_bytes()).await.is_ok() {
                            let block = vec![b'A'; 64 * 1024];
                            // Attempt to stream 16 MiB chunked; every thumbnail path MUST abort early!
                            for _ in 0..256 {
                                let frame_hdr = format!("{:x}\r\n", block.len());
                                if s.write_all(frame_hdr.as_bytes()).await.is_err()
                                    || s.write_all(&block).await.is_err()
                                    || s.write_all(b"\r\n").await.is_err()
                                {
                                    break;
                                }
                                sent.fetch_add(block.len(), std::sync::atomic::Ordering::Relaxed);
                                tokio::task::yield_now().await;
                            }
                            let _ = s.write_all(b"0\r\n\r\n").await;
                        }
                    } else if let Some(sz_str) = path.strip_prefix("/exact/") {
                        if let Ok(sz) = sz_str.parse::<usize>() {
                            let hdr = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                            if s.write_all(hdr.as_bytes()).await.is_ok() {
                                let block = vec![b'B'; 64 * 1024];
                                let mut rem = sz;
                                while rem > 0 {
                                    let n = rem.min(block.len());
                                    let frame_hdr = format!("{n:x}\r\n");
                                    if s.write_all(frame_hdr.as_bytes()).await.is_err()
                                        || s.write_all(&block[..n]).await.is_err()
                                        || s.write_all(b"\r\n").await.is_err()
                                    {
                                        break;
                                    }
                                    rem -= n;
                                }
                                let _ = s.write_all(b"0\r\n\r\n").await;
                            }
                        }
                    } else {
                        let body = b"small-ok-thumb";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(body).await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let ok = ytdlp::fetch_bounded_bytes(&client, &format!("http://{addr}/ok"), MAX_REMOTE_THUMB_BYTES, Duration::from_secs(5))
            .await;
        assert_eq!(ok.as_deref(), Some(&b"small-ok-thumb"[..]));

        // 1. Declared Content-Length > 6 MiB is rejected immediately.
        let big_cl = ytdlp::fetch_bounded_bytes(
            &client,
            &format!("http://{addr}/too-big-cl"),
            MAX_REMOTE_THUMB_BYTES,
            Duration::from_secs(5),
        )
        .await;
        assert!(big_cl.is_none(), "Content-Length > 6 MiB must be rejected immediately");

        // 2. Exact deterministic boundary checks (`limit` accepted vs `limit + 1` rejected)
        //    across all three configured thumbnail byte limits (4 MiB, 6 MiB, 8 MiB).
        for limit in [4 * 1024 * 1024usize, MAX_REMOTE_THUMB_BYTES, 8 * 1024 * 1024usize] {
            let at_limit = ytdlp::fetch_bounded_bytes(
                &client,
                &format!("http://{addr}/exact/{limit}"),
                limit,
                Duration::from_secs(5),
            )
            .await;
            assert_eq!(at_limit.as_ref().map(Vec::len), Some(limit), "exact {limit} B response must succeed");

            let over_by_one = ytdlp::fetch_bounded_bytes(
                &client,
                &format!("http://{addr}/exact/{}", limit + 1),
                limit,
                Duration::from_secs(5),
            )
            .await;
            assert!(over_by_one.is_none(), "limit+1 ({}) B response must be rejected", limit + 1);
        }

        // 3. Download row path (6 MiB) aborts 16 MiB chunked stream before EOF.
        bytes_sent_chunked.store(0, std::sync::atomic::Ordering::Relaxed);
        let big_row = ytdlp::fetch_bounded_bytes(
            &client,
            &format!("http://{addr}/too-big-chunked"),
            MAX_REMOTE_THUMB_BYTES,
            Duration::from_secs(5),
        )
        .await;
        assert!(big_row.is_none(), "row chunked stream > 6 MiB must abort mid-stream");
        let sent_row = bytes_sent_chunked.load(std::sync::atomic::Ordering::Relaxed);
        assert!(sent_row < 16 * 1024 * 1024, "row fetch streamed entire 16 MiB body: {sent_row} B");

        // 4. Playlist thumbnail path (4 MiB) aborts 16 MiB chunked stream before EOF.
        bytes_sent_chunked.store(0, std::sync::atomic::Ordering::Relaxed);
        let big_pl = ytdlp::fetch_thumbnail_small(&client, &format!("http://{addr}/too-big-chunked"), 144, 80).await;
        assert!(big_pl.is_none(), "playlist thumbnail > 4 MiB must abort mid-stream");
        let sent_pl = bytes_sent_chunked.load(std::sync::atomic::Ordering::Relaxed);
        assert!(sent_pl < 16 * 1024 * 1024, "playlist fetch streamed entire 16 MiB body: {sent_pl} B");

        // 5. Video dialog / embedding thumbnail path (8 MiB) aborts 16 MiB chunked stream before EOF.
        bytes_sent_chunked.store(0, std::sync::atomic::Ordering::Relaxed);
        let big_dlg = ytdlp::fetch_thumbnail(&client, &format!("http://{addr}/too-big-chunked")).await;
        assert!(big_dlg.is_none(), "dialog thumbnail > 8 MiB must abort mid-stream");
        let sent_dlg = bytes_sent_chunked.load(std::sync::atomic::Ordering::Relaxed);
        assert!(sent_dlg < 16 * 1024 * 1024, "dialog fetch streamed entire 16 MiB body: {sent_dlg} B");
        srv.abort();
    }

    #[tokio::test]
    async fn paused_video_thumbnail_enforces_ownership_even_when_dest_file_exists() {
        let Some(ffmpeg) = tools::find_tool("ffmpeg").or_else(|| preview::find_in_path("ffmpeg")) else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("downloads");
        let thumbs_dir = tmp.path().join("thumbs");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&thumbs_dir).unwrap();

        // Create a real playable video at `dest` (simulating another download reusing `dest`),
        // plus contradictory recovery metadata belonging to a DIFFERENT YouTube video ID.
        let dest = dl_dir.join("reused.mp4");
        let ok = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=24:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
            ])
            .arg(&dest)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "failed to create test video");
        let len = std::fs::metadata(&dest).unwrap().len();
        std::fs::copy(&dest, dl_dir.join("reused.mp4.part")).unwrap();
        std::fs::write(
            dl_dir.join("reused.mp4.part.json"),
            format!(r#"{{"url":"ytdlp:othervid123:312:v","total":{len},"segments":[]}}"#),
        )
        .unwrap();

        let reg = ThumbRegistry::default();
        let gen_id = reg.register_existing(77);
        let gate = reg.gate_for(77, gen_id).unwrap();
        let client = engine::client().unwrap();

        // Paused download (`is_done: false`) MUST NOT bypass ownership via `dest.is_file()`.
        let job_paused = MediaJob {
            id: 77,
            thumb_gen: gen_id,
            gate: gate.clone(),
            is_done: false,
            kind: FileKind::Video,
            dest: Some(dest.clone()),
            url: "https://www.youtube.com/watch?v=expected123".into(),
            temp_tracks: Vec::new(),
            temp_tracks_explicit: false,
            thumb_url: None,
            allow_partial_video: true,
            need_thumb: true,
            need_meta: false,
            priority_tier: 0,
            viewport_distance: 0,
        };
        let completed_file = job_paused.is_done && job_paused.dest.as_deref().is_some_and(|p| p.is_file());
        assert!(!completed_file, "paused download must never be treated as a completed file");
        let upd = load_or_fetch_row_media_uncached(client.clone(), thumbs_dir.clone(), job_paused, completed_file, None).await;
        assert!(upd.thumb.is_none(), "paused download with foreign dest/metadata must not extract thumbnail");
        assert!(
            !thumb_file(&thumbs_dir, 77).exists(),
            "cached PNG must not be created for rejected paused download"
        );

        // Completed download (`is_done: true`) legitimately extracts its own local thumbnail.
        let gen_done = reg.register_existing(78);
        let gate_done = reg.gate_for(78, gen_done).unwrap();
        let job_done = MediaJob {
            id: 78,
            thumb_gen: gen_done,
            gate: gate_done,
            is_done: true,
            kind: FileKind::Video,
            dest: Some(dest),
            url: "https://www.youtube.com/watch?v=othervid123".into(),
            temp_tracks: Vec::new(),
            temp_tracks_explicit: false,
            thumb_url: None,
            allow_partial_video: false,
            need_thumb: true,
            need_meta: false,
            priority_tier: 0,
            viewport_distance: 0,
        };
        let upd_done = load_or_fetch_row_media_uncached(client, thumbs_dir.clone(), job_done, true, None).await;
        let (w, h, _) = upd_done.thumb.expect("completed video should extract local thumbnail");
        assert_eq!((w, h), (144, 80));
        assert!(thumb_file(&thumbs_dir, 78).is_file());
    }

    #[test]
    fn thumb_registry_blocks_late_writes_after_removal_and_clears_orphans_on_reuse() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let thumbs_dir = data_dir.join("thumbs");
        let cache = thumb_file(&thumbs_dir, 51);

        let reg = ThumbRegistry::default();
        let g1 = reg.register_existing(51);
        let gate1 = reg.gate_for(51, g1).unwrap();

        // Build a valid 144x80 PNG in memory.
        let mut png = Vec::new();
        let img = image::RgbaImage::from_pixel(144, 80, image::Rgba([20, 120, 220, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        // Remove item 51 while worker still holds `gate1`.
        reg.invalidate_and_delete(51, data_dir, None);
        assert!(!gate1.is_live());
        assert!(
            cache_prescaled_png(&png, FileKind::Video, &cache, Some(&gate1)).is_none(),
            "late worker must not publish thumbnail after removal"
        );
        assert!(!cache.exists(), "removed download's 51.png must never be recreated");

        // Simulate an orphaned 51.png left on disk from an earlier crash, then reuse ID 51.
        std::fs::create_dir_all(&thumbs_dir).unwrap();
        std::fs::write(&cache, &png).unwrap();
        assert!(cache.is_file());
        let g2 = reg.register_fresh(51, data_dir, None);
        assert_ne!(g1, g2);
        assert!(!cache.exists(), "register_fresh must delete orphaned 51.png before reusing ID");
        assert!(
            !reg.gate_for(51, g2).unwrap().allow_existing_cache(),
            "freshly registered ID must not read pre-existing cached PNG before its own write"
        );
    }

    #[tokio::test]
    async fn multi_track_to_single_stream_transition_preserves_pause_restart_reconcile_preview_and_thumb() {
        let Some(ffmpeg) = tools::find_tool("ffmpeg").or_else(|| preview::find_in_path("ffmpeg")) else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("downloads");
        let thumbs_dir = tmp.path().join("thumbs");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&thumbs_dir).unwrap();

        // Synthesize a valid faststart MP4 (>= 128 KiB) as the single-stream partial file.
        let dest = dl_dir.join("fallback.mp4");
        let dest_part = dl_dir.join("fallback.mp4.part");
        let ok = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=24:duration=2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-b:v",
                "1200k",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
            ])
            .arg(&dest_part)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg sample generation failed");
        let partial_len = std::fs::metadata(&dest_part).unwrap().len();
        assert!(partial_len >= 128 * 1024);

        let total_len = partial_len + 512 * 1024;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dest_part)
            .unwrap()
            .set_len(total_len)
            .unwrap();
        let yt_url = "https://www.youtube.com/watch?v=123456789ab";
        std::fs::write(
            dl_dir.join("fallback.mp4.part.json"),
            format!(
                r#"{{"url":"ytdlp:123456789ab:single:22","total":{total_len},"segments":[[{partial_len},{total_len}]]}}"#
            ),
        )
        .unwrap();

        // Even leave obsolete multi-track partial files on disk from the earlier attempt.
        let old_v = dl_dir.join("fallback.mp4.sdm-v.312.mp4.part");
        std::fs::File::create(&old_v).unwrap().set_len(200_000).unwrap();
        std::fs::write(
            dl_dir.join("fallback.mp4.sdm-v.312.mp4.part.json"),
            r#"{"url":"ytdlp:123456789ab:312:v","total":200000,"segments":[[1024,200000]]}"#,
        )
        .unwrap();

        // Start from a paused item with explicit multi-track ownership.
        let mut item = Item::from_saved(Saved {
            id: 91,
            url: yt_url.into(),
            name: "fallback.mp4".into(),
            dir: dl_dir.to_string_lossy().into_owned(),
            path: Some(dest.to_string_lossy().into_owned()),
            total: total_len,
            done: 1024,
            complete: false,
            connections: 4,
            finished: None,
            headers: Vec::new(),
            video_quality: Some(0),
            video_format: Some("312+234".into()),
            video_prefs: None,
            duration: None,
            quality: Some("720p".into()),
            temp_tracks: Some(vec![
                "fallback.mp4.sdm-v.312.mp4".into(),
                "fallback.mp4.sdm-a.234.m4a".into(),
            ]),
        });
        assert!(item.temp_tracks_explicit);
        assert_eq!(item.temp_tracks.len(), 2);

        // Engine resumes and switches to an authoritative single-stream download at the same `dest`.
        let stats = Arc::new(Stats::default());
        stats.set_info(engine::Info {
            path: dest.clone(),
            filename: "fallback.mp4".into(),
            total: Some(total_len),
        });
        stats.set_downloaded(partial_len);
        stats.set_tracks(vec![engine::TrackHandle {
            is_video: true,
            is_hls: false,
            path: dest.clone(),
            ext: "mp4".into(),
            lang: None,
            stats: Arc::new(Stats::default()),
        }]);

        item.absorb(&stats);
        assert!(!item.temp_tracks_explicit, "single-stream transition must clear temp_tracks_explicit");
        assert!(item.temp_tracks.is_empty(), "single-stream transition must clear obsolete temp_tracks");

        // 1. Preview immediately after pause MUST work and resolve to `dest`.
        assert!(
            preview::has_playable_paused_video_owned(&dest, item.track_ownership(), Some(&item.url), None),
            "preview must remain available after multi->single pause"
        );
        let paused_tracks = preview::resolve_preview_tracks_owned(&dest, item.track_ownership(), Some(&item.url), None, None);
        assert_eq!(paused_tracks.len(), 1);
        assert_eq!(paused_tracks[0].final_path, dest);

        // 2. Persist -> simulate stale history (`done = 0`) -> restart -> reconcile.
        let mut saved = item.saved();
        assert_eq!(saved.temp_tracks, None, "single-stream item must not persist stale temp_tracks");
        saved.done = 0;
        let mut restarted = Item::from_saved(saved);
        let updates = run_startup_reconcile(collect_startup_reconcile_targets(std::slice::from_ref(&restarted)));
        assert_eq!(updates.len(), 1);
        apply_startup_reconcile_to_item(&mut restarted, &updates[0]);
        assert_eq!(restarted.done, partial_len, "stale history must reconcile back to full single-stream bytes");
        assert!(restarted.playable_prefix, "preview must remain available after restart");

        // 3. Regenerating a missing thumbnail after restart MUST succeed.
        let reg = ThumbRegistry::default();
        let gen_id = reg.register_existing(restarted.id);
        let gate = reg.gate_for(restarted.id, gen_id).unwrap();
        let job = MediaJob {
            id: restarted.id,
            thumb_gen: gen_id,
            gate,
            is_done: false,
            kind: FileKind::Video,
            dest: restarted.path.clone(),
            url: restarted.url.clone(),
            temp_tracks: restarted.temp_tracks.clone(),
            temp_tracks_explicit: restarted.temp_tracks_explicit,
            thumb_url: None,
            allow_partial_video: true,
            need_thumb: true,
            need_meta: false,
            priority_tier: 0,
            viewport_distance: 0,
        };
        let upd = load_or_fetch_row_media_uncached(engine::client().unwrap(), thumbs_dir.clone(), job, false, None).await;
        let (w, h, _) = upd.thumb.expect("missing thumbnail must regenerate for multi->single paused download");
        assert_eq!((w, h), (144, 80));
        assert!(thumb_file(&thumbs_dir, restarted.id).is_file());
    }

    #[test]
    fn media_job_prioritization_orders_viewport_then_expanded_then_collapsed_preserving_order() {
        let reg = ThumbRegistry::default();
        let mk = |id: i32, tier: u8, dist: u32| {
            let gen_id = reg.register_existing(id);
            let gate = reg.gate_for(id, gen_id).unwrap();
            MediaJob {
                id,
                thumb_gen: gen_id,
                gate,
                is_done: false,
                kind: FileKind::Video,
                dest: None,
                url: String::new(),
                temp_tracks: Vec::new(),
                temp_tracks_explicit: false,
                thumb_url: None,
                allow_partial_video: false,
                need_thumb: true,
                need_meta: false,
                priority_tier: tier,
                viewport_distance: dist,
            }
        };
        let mut jobs = vec![
            mk(1, 2, u32::MAX), // collapsed group
            mk(2, 1, 500),      // expanded off-screen far
            mk(3, 0, 174),      // visible in viewport (row 2)
            mk(4, 1, 87),       // expanded off-screen near
            mk(5, 0, 0),        // visible in viewport (row 0)
            mk(6, 2, u32::MAX), // another collapsed group
        ];
        prioritize_media_jobs(&mut jobs);
        let ids: Vec<i32> = jobs.iter().map(|j| j.id).collect();
        assert_eq!(ids, vec![5, 3, 4, 2, 1, 6]);
    }

    #[test]
    fn row_cache_matches_unmodified_row_and_invalidates_on_changes() {
        let mut it = Item::from_saved(Saved {
            id: 1,
            url: "https://example.com/lecture_01.mp4".into(),
            name: "lecture_01.mp4".into(),
            dir: "/tmp".into(),
            path: None,
            total: 10_485_760,
            done: 2_621_440,
            complete: false,
            connections: 8,
            finished: None,
            headers: Vec::new(),
            video_quality: None,
            video_format: None,
            video_prefs: None,
            duration: Some("12:34".into()),
            quality: Some("1080p".into()),
            temp_tracks: None,
        });
        assert!(download_row_eq(&it.row_mut(), &it.row()));

        // Changing done updates downloaded & percent while preserving static fields.
        it.done = 5_242_880;
        assert!(download_row_eq(&it.row_mut(), &it.row()));

        // Changing name & extension invalidates static cache cleanly.
        it.name = "archive_01.zip".into();
        it.approx = true;
        assert!(download_row_eq(&it.row_mut(), &it.row()));
    }

    #[test]
    fn media_heap_item_ord_consistent_with_eq() {
        let a = MediaHeapItem {
            rank: std::cmp::Reverse((0, 100, 5)),
            key: (7, 1),
            version: 1,
        };
        let b = MediaHeapItem {
            rank: std::cmp::Reverse((0, 100, 5)),
            key: (7, 1),
            version: 2,
        };
        assert_ne!(a, b);
        assert_ne!(a.cmp(&b), std::cmp::Ordering::Equal);
        assert_eq!(a.cmp(&a), std::cmp::Ordering::Equal);
    }

    #[test]
    fn persist_queue_skips_unchanged_and_retries_after_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("data");
        std::fs::create_dir_all(&dir).unwrap();

        let errs = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let errs_cb = errs.clone();
        let q = PersistQueue::new(dir.clone(), move |msg| {
            errs_cb.lock().unwrap().push(msg);
        });

        let mut s = Settings::default();
        s.connections = 12;
        let mut it = test_item();
        it.id = 7;
        let h = vec![it.saved()];

        // First save writes both files.
        q.enqueue_settings(s.clone());
        q.enqueue_history(h.clone());
        q.flush();

        let s_path = dir.join("settings.json");
        let h_path = dir.join("downloads.json");
        #[cfg(unix)]
        let (s_ino1, h_ino1) = {
            use std::os::unix::fs::MetadataExt;
            (
                std::fs::metadata(&s_path).unwrap().ino(),
                std::fs::metadata(&h_path).unwrap().ino(),
            )
        };
        let (s_mod1, h_mod1) = (
            std::fs::metadata(&s_path).unwrap().modified().unwrap(),
            std::fs::metadata(&h_path).unwrap().modified().unwrap(),
        );

        // Enqueue identical snapshots 10 times; write_atomic would replace inodes/mtimes if called.
        for _ in 0..10 {
            q.enqueue_settings(s.clone());
            q.enqueue_history(h.clone());
            q.flush();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&s_path).unwrap().ino(), s_ino1, "unchanged settings must not rewrite");
            assert_eq!(std::fs::metadata(&h_path).unwrap().ino(), h_ino1, "unchanged history must not rewrite");
        }
        assert_eq!(std::fs::metadata(&s_path).unwrap().modified().unwrap(), s_mod1);
        assert_eq!(std::fs::metadata(&h_path).unwrap().modified().unwrap(), h_mod1);

        // Modified snapshot MUST persist.
        s.connections = 16;
        it.done = 500;
        let h2 = vec![it.saved()];
        q.enqueue_settings(s.clone());
        q.enqueue_history(h2.clone());
        q.flush();
        assert_eq!(store::load_settings(&dir).connections, 16);
        assert_eq!(store::load_history(&dir)[0].done, 500);
        drop(q);

        // with_initial() skips unchanged initial snapshot, and retries after write failure!
        let fail_dir = tmp.path().join("retry-data");
        std::fs::write(&fail_dir, b"not a dir").unwrap();
        let retry_errs = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let retry_cb = retry_errs.clone();
        let rq = PersistQueue::with_initial(fail_dir.clone(), None, None, move |msg| {
            retry_cb.lock().unwrap().push(msg);
        });
        rq.enqueue_history(h2.clone());
        rq.flush();
        assert!(!retry_errs.lock().unwrap().is_empty(), "expected write error when data dir is a file");

        // Now fix the directory and re-enqueue the EXACT SAME snapshot: must retry and succeed!
        std::fs::remove_file(&fail_dir).unwrap();
        std::fs::create_dir_all(&fail_dir).unwrap();
        rq.enqueue_history(h2.clone());
        rq.flush();
        assert_eq!(store::load_history(&fail_dir), h2, "failed write must not be cached as persisted");

        // cancel_and_drain() invalidates cached snapshots so subsequent writes persist cleanly.
        rq.cancel_and_drain();
        std::fs::remove_file(fail_dir.join("downloads.json")).unwrap();
        rq.enqueue_history(h2.clone());
        rq.flush();
        assert_eq!(store::load_history(&fail_dir), h2, "cancel_and_drain must invalidate persisted cache");
        drop(rq);
    }

    #[test]
    fn thumb_registry_orphan_cleanup_is_race_safe() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let thumbs_dir = data_dir.join("thumbs");
        std::fs::create_dir_all(&thumbs_dir).unwrap();

        // Setup: 1.png (registered existing), 999.png (orphan), 51.png (orphan about to be reused),
        // notes.txt (non-thumbnail file).
        std::fs::write(thumbs_dir.join("1.png"), b"keep-existing").unwrap();
        std::fs::write(thumbs_dir.join("999.png"), b"stale-orphan").unwrap();
        std::fs::write(thumbs_dir.join("51.png"), b"old-51").unwrap();
        std::fs::write(thumbs_dir.join("notes.txt"), b"unrelated").unwrap();

        let reg = ThumbRegistry::default();
        let _g1 = reg.register_existing(1);

        // Hold ID 51's per-ID io_lock while `cleanup_orphans_sync` scans `thumbs/` (so it sees 51.png
        // while 51 is still absent from `inner` and blocks on `io51`).
        let io51 = reg.io_lock_for(51);
        let guard51 = io51.lock().unwrap();
        let reg_bg = reg.clone();
        let dir_bg = data_dir.to_path_buf();
        let cleaner = std::thread::spawn(move || reg_bg.cleanup_orphans_sync(&dir_bg));

        // While cleaner is blocked on `io51`, register fresh ID 51 (async production path) and
        // release `guard51`: cleaner MUST re-check `inner` under `io51`, see 51 is now live, and
        // skip deleting it; then `gate.write_png` publishes the new thumbnail cleanly.
        std::thread::sleep(Duration::from_millis(25));
        let g51 = reg.register_fresh(51, data_dir, Some(rt.handle()));
        drop(guard51);
        let removed = cleaner.join().unwrap();

        let gate51 = reg.gate_for(51, g51).unwrap();
        assert!(gate51.write_png(&thumbs_dir.join("51.png"), b"new-51-png"));

        assert_eq!(removed, 1, "only orphan 999.png must be deleted");
        assert_eq!(std::fs::read(thumbs_dir.join("1.png")).unwrap(), b"keep-existing");
        assert!(!thumbs_dir.join("999.png").exists(), "orphan 999.png must be deleted");
        assert_eq!(std::fs::read(thumbs_dir.join("51.png")).unwrap(), b"new-51-png");
        assert_eq!(std::fs::read(thumbs_dir.join("notes.txt")).unwrap(), b"unrelated");
    }

    #[test]
    fn thumb_registry_large_history_registration_is_linear_and_prunes_dead_entries() {
        let reg = ThumbRegistry::default();
        let t0 = Instant::now();
        for id in 1..=10_000i32 {
            let _ = reg.register_existing(id);
        }
        let dt = t0.elapsed();
        assert!(
            dt < Duration::from_millis(500),
            "registering 10,000 IDs must be O(N), not O(N^2): took {dt:?}"
        );
        {
            let table = reg.io_locks.lock().unwrap();
            assert_eq!(table.map.len(), 10_000);
            assert!(table.next_prune_at >= 10_000);
        }

        // Remove all 10,000 entries and register 16,385 more temporary lookups -> weak table prunes cleanly.
        let tmp = tempfile::tempdir().unwrap();
        reg.invalidate_and_delete_batch((1..=10_000i32).collect(), tmp.path(), None);
        for id in 20_001..=36_500i32 {
            let _ = reg.io_lock_for(id);
        }
        let table = reg.io_locks.lock().unwrap();
        assert!(
            table.map.len() < 10_000,
            "dead weak entries must be pruned once geometric threshold is reached (len={})",
            table.map.len()
        );
    }

    #[test]
    fn pending_file_deletes_protects_replaced_reused_and_locked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let guard = PendingFileDeletes::default();

        // 1) Unchanged file is deleted cleanly.
        let f_ok = dir.join("ok.bin");
        std::fs::write(&f_ok, b"original").unwrap();
        let (p, id, g) = guard.queue(f_ok.clone()).unwrap();
        assert!(guard.remove_if_unchanged(&p, id, g).unwrap());
        assert!(!f_ok.exists());

        // 2) Atomically replaced file is preserved.
        let f_atomic = dir.join("atomic.bin");
        std::fs::write(&f_atomic, b"old-content").unwrap();
        let (p, id, g) = guard.queue(f_atomic.clone()).unwrap();
        let f_tmp = dir.join("atomic.tmp");
        std::fs::write(&f_tmp, b"replacement-atomic").unwrap();
        std::fs::rename(&f_tmp, &f_atomic).unwrap();
        assert!(!guard.remove_if_unchanged(&p, id, g).unwrap());
        assert_eq!(std::fs::read(&f_atomic).unwrap(), b"replacement-atomic");

        // 3) In-place overwritten file is preserved.
        let f_inplace = dir.join("inplace.bin");
        std::fs::write(&f_inplace, b"aaaa").unwrap();
        let (p, id, g) = guard.queue(f_inplace.clone()).unwrap();
        std::fs::write(&f_inplace, b"bbbb-new").unwrap();
        assert!(!guard.remove_if_unchanged(&p, id, g).unwrap());
        assert_eq!(std::fs::read(&f_inplace).unwrap(), b"bbbb-new");

        // 4) Destination protected by `protect()` (SDM reuse) is preserved even if unchanged on disk.
        let f_reused = dir.join("reused.bin");
        std::fs::write(&f_reused, b"keep-me").unwrap();
        let (p, id, g) = guard.queue(f_reused.clone()).unwrap();
        guard.protect(&f_reused);
        assert!(!guard.remove_if_unchanged(&p, id, g).unwrap());
        assert_eq!(std::fs::read(&f_reused).unwrap(), b"keep-me");

        // 5) Destination holding an active engine lock is preserved.
        let f_locked = dir.join("locked.bin");
        std::fs::write(&f_locked, b"locked-file").unwrap();
        let (p, id, g) = guard.queue(f_locked.clone()).unwrap();
        let lock = engine::ActiveLock::try_acquire_path(&f_locked).unwrap().unwrap();
        assert!(!guard.remove_if_unchanged(&p, id, g).unwrap());
        assert_eq!(std::fs::read(&f_locked).unwrap(), b"locked-file");
        drop(lock);
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch6_persist_queue_unchanged_500_items() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("data");
        let dl = tmp.path().join("dl");
        std::fs::create_dir_all(&dir).unwrap();
        let saved: Vec<Saved> = (1..=500i32)
            .map(|i| {
                let name = format!("video_{i:04}.mp4");
                Saved {
                    id: i,
                    url: format!("https://example.invalid/watch?v={i:011}"),
                    name: name.clone(),
                    dir: dl.to_string_lossy().into_owned(),
                    path: Some(dl.join(&name).to_string_lossy().into_owned()),
                    total: 100_000_000,
                    done: 100_000_000,
                    complete: true,
                    connections: 8,
                    finished: Some(1_750_000_000),
                    headers: Vec::new(),
                    video_quality: Some(1),
                    video_format: Some("1080p".into()),
                    video_prefs: None,
                    duration: Some("10:00".into()),
                    quality: Some("1080p".into()),
                    temp_tracks: None,
                }
            })
            .collect();
        store::save_history(&dir, &saved).unwrap();
        let q = PersistQueue::with_initial(dir.clone(), None, Some(saved.clone()), |_| {});
        let t0 = Instant::now();
        for _ in 0..20 {
            q.enqueue_history(saved.clone());
            q.flush();
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("BENCH6 persist_queue_dirty_checked_500x20: {ms:.3} ms ({:.3} ms/enqueue)", ms / 20.0);
        drop(q);
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch6_thumb_registry_10k() {
        for &n in &[500i32, 1000, 2000, 5000, 10_000] {
            let mut times = Vec::with_capacity(5);
            for _ in 0..5 {
                let reg = ThumbRegistry::default();
                let t0 = Instant::now();
                for id in 1..=n {
                    let _ = reg.register_existing(id);
                }
                times.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            times.sort_by(|a, b| a.total_cmp(b));
            println!("BENCH6 thumb_registry_register_existing n={n}: median={:.3} ms", times[2]);
        }
    }
}
