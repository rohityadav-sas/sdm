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
use crate::{DownloadItem, ExtState, MainWindow, ResizeDir, Status, Theme, UpdateState, install, ipc, sys, update};
use engine::{CancellationToken, Outcome, RateLimiter, Stats, Target};
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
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
    /// Resolves to "finished the download".
    handle: tokio::task::JoinHandle<bool>,
    /// Pause requested; the task is still winding down.
    pausing: bool,
    /// ...and the user wants it back as soon as it has stopped.
    resume: bool,
}

enum State {
    Queued,
    Running(Job),
    Paused,
    Done { at: u64 },
    Failed(String),
}

const SPEED_WINDOW: Duration = Duration::from_secs(2);
const SPEED_SMOOTH_TAU: f64 = 0.45;

struct Item {
    id: i32,
    url: String,
    name: String,
    dir: PathBuf,
    path: Option<PathBuf>,
    total: u64,
    done: u64,
    conns: i32,
    /// Cookies / referer from the browser (needed again to resume).
    headers: Vec<(String, String)>,
    state: State,
    speed: f64,
    samples: VecDeque<(Instant, u64)>,
    notify_capture: bool,
}

impl Item {
    fn job(&self) -> Option<&Job> {
        match &self.state {
            State::Running(j) => Some(j),
            _ => None,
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
        self.samples.clear();
    }

    /// Update the displayed speed using a 2-second sliding window of received
    /// bytes plus a light time-constant EWMA so transient TCP bursts don't
    /// make the readout flicker.
    fn update_speed(&mut self, now: Instant, received: u64, pausing: bool) {
        if pausing {
            self.reset_speed();
            return;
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
        let span = now.duration_since(old_t).as_secs_f64();
        if span < 0.05 {
            return;
        }
        let window_rate = received.saturating_sub(old_b) as f64 / span;
        let dt = prev_t.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(span).max(0.001);
        if self.speed < 1.0 {
            self.speed = window_rate;
        } else {
            let alpha = 1.0 - (-dt / SPEED_SMOOTH_TAU).exp();
            self.speed += alpha * (window_rate - self.speed);
        }
    }

    /// Take over what the engine has learned so far. Returns the resolved name
    /// once when a browser-captured item finishes probing.
    fn absorb(&mut self, s: &Stats) -> Option<String> {
        let info = s.info()?;
        if self.path.as_ref() != Some(&info.path) {
            self.name.clone_from(&info.filename);
            self.path = Some(info.path.clone());
        }
        if let Some(t) = info.total {
            self.total = t;
        }
        self.done = s.downloaded();
        if self.notify_capture {
            self.notify_capture = false;
            Some(self.name.clone())
        } else {
            None
        }
    }

    fn row(&self) -> DownloadItem {
        let progress = if self.total == 0 { 0.0 } else { (self.done as f32 / self.total as f32).min(1.0) };
        let percent = fmt_percent(progress);
        let status = self.status();
        let (speed, detail) = match (&self.state, status) {
            (State::Running(job), Status::Downloading) => {
                let detail = if self.done == 0 && self.speed < 1.0 {
                    "Connecting…".to_string()
                } else {
                    let n = job.stats.connections().max(1);
                    let conns = if n == 1 { "1 connection".to_string() } else { format!("{n} connections") };
                    if self.total > 0 && self.speed > 1.0 {
                        format!("{conns} · {}", fmt_eta((self.total.saturating_sub(self.done) as f64 / self.speed) as u64))
                    } else {
                        conns
                    }
                };
                (fmt_speed(self.speed), detail)
            }
            (State::Queued, _) => (String::new(), "Queued".into()),
            (State::Done { at }, _) => (String::new(), format!("Finished {}", fmt_ago(now_secs().saturating_sub(*at)))),
            (State::Failed(e), _) => (String::new(), e.clone()),
            _ => (String::new(), format!("Paused at {percent}")),
        };
        DownloadItem {
            id: self.id,
            name: self.name.as_str().into(),
            kind: kind_of(&self.name),
            status,
            progress,
            percent: percent.into(),
            downloaded: if self.total == 0 && self.done == 0 { "Unknown size".into() } else { fmt_size(self.done).into() },
            total: if self.total > 0 { fmt_size(self.total).into() } else { SharedString::new() },
            speed: speed.into(),
            detail: detail.into(),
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
        }
    }

    fn from_saved(s: Saved) -> Self {
        Item {
            id: s.id,
            name: s.name,
            dir: PathBuf::from(s.dir),
            path: s.path.map(PathBuf::from),
            total: s.total,
            done: s.done,
            conns: s.connections,
            state: if s.complete { State::Done { at: s.finished.unwrap_or_else(now_secs) } } else { State::Paused },
            url: s.url,
            headers: s.headers,
            speed: 0.0,
            samples: VecDeque::new(),
            notify_capture: false,
        }
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Added {
    New,
    Existing,
    Invalid,
}

pub(crate) struct Ctl {
    ui: slint::Weak<MainWindow>,
    rt: tokio::runtime::Handle,
    client: engine::Client,
    limiter: Arc<RateLimiter>,
    items: Vec<Item>,
    model: Rc<VecModel<DownloadItem>>,
    next_id: i32,
    cfg: Config,
    tick: Timer,
    save: Timer,
    settings: Timer,
    update_timer: Timer,
    /// The window was closed while downloads keep running.
    background: bool,
    /// Recent total speed (bytes/s), for the sparkline.
    speeds: VecDeque<f32>,
    last_sample: Instant,
    pending_update: Option<update::UpdateInfo>,
    /// Start the (updated) executable again once the event loop has ended.
    restart: bool,
    /// Last sensible window size (a minimised window reports a tiny one).
    win_size: (i32, i32),
}

thread_local! {
    static CTL: RefCell<Weak<RefCell<Ctl>>> = const { RefCell::new(Weak::new()) };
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

/// Ask the window manager to bring the window forward and focus it.
fn bring_to_front(ui: &MainWindow) {
    // show() does not raise a window that is already mapped. On X11
    // focus_window brings it forward; on Wayland it is a no-op, so also
    // request attention (which uses xdg-activation there).
    ui.window().with_winit_window(|w| {
        w.focus_window();
        w.request_user_attention(Some(winit::window::UserAttentionType::Informational));
    });
}

/// IPC thread -> UI thread, and wait for the answer.
fn dispatch_to_ui(msg: ipc::Message) -> ipc::Reply {
    let (tx, rx) = std::sync::mpsc::channel();
    let queued = slint::invoke_from_event_loop(move || {
        with_ctl(move |c| {
            let _ = tx.send(c.handle_ipc(msg));
        })
    });
    if queued.is_err() {
        return ipc::Reply::err("SDM is shutting down");
    }
    rx.recv_timeout(Duration::from_secs(8)).unwrap_or_else(|e| match e {
        std::sync::mpsc::RecvTimeoutError::Timeout => ipc::Reply::err("SDM did not answer in time"),
        std::sync::mpsc::RecvTimeoutError::Disconnected => ipc::Reply::err("SDM is shutting down"),
    })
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

    fn idx(&self, id: i32) -> Option<usize> {
        self.items.iter().position(|i| i.id == id)
    }

    fn sync_row(&self, i: usize) {
        let row = self.items[i].row();
        if self.model.row_data(i).as_ref() != Some(&row) {
            self.model.set_row_data(i, row);
        }
    }

    fn sync_all(&self) {
        (0..self.items.len()).for_each(|i| self.sync_row(i));
    }

    /// Sidebar counters and the header's total speed. Returns the total speed.
    fn refresh_stats(&self) -> f64 {
        let (mut speed, mut active, mut done, mut busy, mut stopped) = (0.0, 0, 0, 0, 0);
        for it in &self.items {
            match it.status() {
                Status::Downloading => {
                    speed += it.speed;
                    active += 1;
                    busy += 1;
                }
                Status::Queued => busy += 1,
                Status::Done => done += 1,
                Status::Paused | Status::Error => stopped += 1,
            }
        }
        if let Some(ui) = self.ui.upgrade() {
            // Slint ignores sets that don't change the value, so no need to compare first.
            ui.set_total_speed(fmt_speed(speed).into());
            ui.set_active_count(active);
            ui.set_done_count(done);
            ui.set_count_all(self.items.len() as i32);
            ui.set_count_busy(busy);
            ui.set_count_stopped(stopped);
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
        self.save.start(TimerMode::SingleShot, Duration::from_millis(500), || with_ctl(|c| c.save_now()));
    }

    fn save_now(&self) {
        store::save_history(&self.cfg.data_dir, &self.items.iter().map(Item::saved).collect::<Vec<_>>());
    }

    fn settings_from_ui(&mut self, ui: &MainWindow) -> Settings {
        let size = ui.window().size();
        let f = ui.window().scale_factor().max(0.5);
        let (w, h) = ((size.width as f32 / f) as i32, (size.height as f32 / f) as i32);
        if w >= 760 && h >= 560 {
            self.win_size = (w, h);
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
            system_titlebar: ui.get_system_titlebar(),
            window_width: self.win_size.0,
            window_height: self.win_size.1,
        }
    }

    fn save_settings(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            let s = self.settings_from_ui(&ui);
            store::save_settings(&self.cfg.data_dir, &s);
        }
    }

    fn ensure_tick(&self) {
        if !self.tick.running() {
            self.tick.start(TimerMode::Repeated, Duration::from_millis(120), || with_ctl(|c| c.tick()));
        }
    }

    // ---- downloads ----------------------------------------------------------

    fn start(&mut self, i: usize) {
        let it = &mut self.items[i];
        let target = match &it.path {
            Some(p) => Target::File(p.clone()),
            None => Target::Dir(it.dir.clone()),
        };
        let req = engine::Request {
            // A name that differs from the URL's own was supplied by the browser.
            filename: (it.name != engine::name_from_url(&it.url)).then(|| it.name.clone()),
            connections: it.conns.clamp(1, 32) as usize,
            headers: engine::header_map(it.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
            limiter: Some(self.limiter.clone()),
            ..engine::Request::new(&it.url, target)
        };
        let (stats, cancel) = (Arc::new(Stats::default()), CancellationToken::new());
        let (s, t, client, id) = (stats.clone(), cancel.clone(), self.client.clone(), it.id);
        let handle = self.rt.spawn(async move {
            let res = engine::download(&client, &req, &s, &t).await;
            let finished = matches!(res, Ok(Outcome::Done(_)));
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_end(id, &s, res)));
            finished
        });
        it.state = State::Running(Job { stats, cancel, handle, pausing: false, resume: false });
        it.reset_speed();
        self.ensure_tick();
        self.sync_row(i);
        self.refresh_stats();
    }

    fn notify_captured(&self, name: &str) {
        self.toast(&format!("Captured {name} from your browser"));
        if self.notifications() {
            sys::notify("SDM captured a download", name);
        }
    }

    /// A download task finished, paused or failed.
    fn on_end(&mut self, id: i32, stats: &Arc<Stats>, res: engine::Result<Outcome>) {
        let Some(i) = self.idx(id) else { return };
        let it = &mut self.items[i];
        // Ignore results of tasks this item no longer runs (removed and re-added, shut down, ...).
        let Some(job) = it.job().filter(|j| Arc::ptr_eq(&j.stats, stats)) else { return };
        let resume = job.pausing && job.resume;
        let captured = it.absorb(stats);
        it.notify_capture = false;
        it.reset_speed();
        let (mut finished, mut failed) = (None, None);
        it.state = match res {
            Ok(Outcome::Done(path)) => {
                it.path = Some(path);
                it.total = it.total.max(it.done);
                it.done = it.total;
                it.headers.clear(); // cookies are only needed to resume
                finished = Some(it.name.clone());
                State::Done { at: now_secs() }
            }
            Ok(Outcome::Paused) if resume => State::Queued,
            Ok(Outcome::Paused) => State::Paused,
            Err(e) => {
                let why = friendly(&e);
                failed = Some(format!("{}: {why}", it.name));
                State::Failed(why)
            }
        };
        self.sync_row(i);
        if let Some(name) = captured {
            self.notify_captured(&name);
        }
        if let Some(name) = finished {
            self.toast(&format!("Finished {name}"));
            if self.notifications() {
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
            if self.notifications() {
                sys::notify("SDM finished", "Nothing left to download.");
            }
            self.quit();
        }
    }

    /// Runs on the UI thread while at least one download is active.
    fn tick(&mut self) {
        let now = Instant::now();
        let mut captured = Vec::new();
        let mut resolved = false;
        for i in 0..self.items.len() {
            let it = &mut self.items[i];
            let Some(job) = it.job() else { continue };
            let (stats, pausing) = (job.stats.clone(), job.pausing);
            let unnamed = it.path.is_none();
            if let Some(name) = it.absorb(&stats) {
                captured.push(name);
            }
            resolved |= unnamed && it.path.is_some();
            it.update_speed(now, stats.received(), pausing);
            self.sync_row(i);
        }
        for name in captured {
            self.notify_captured(&name);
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

    fn add(&mut self, url: &str, dir: Option<PathBuf>, conns: Option<i32>, headers: Vec<(String, String)>, name: Option<String>) -> Added {
        let url = url.trim();
        let Some(ui) = self.ui.upgrade() else { return Added::Invalid };
        if !is_http_link(url) {
            self.toast(if url.is_empty() { "Nothing to download yet" } else { "That doesn't look like a web link" });
            return Added::Invalid;
        }
        if let Some(i) = self.items.iter().position(|i| i.url == url && !matches!(i.state, State::Done { .. })) {
            if !headers.is_empty() {
                self.items[i].headers = headers; // fresher cookies
            }
            if self.items[i].job().is_none() {
                self.start(i);
                self.toast("Resuming download");
            } else {
                self.toast("That download is already in your list");
            }
            return Added::Existing;
        }
        let item = Item {
            id: self.next_id,
            url: url.to_string(),
            name: name.filter(|n| !n.is_empty()).unwrap_or_else(|| engine::name_from_url(url)),
            dir: dir.filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| ui.get_download_folder().as_str().into()),
            path: None,
            total: 0,
            done: 0,
            conns: conns.unwrap_or_else(|| ui.get_default_conns()),
            headers,
            state: State::Queued,
            speed: 0.0,
            samples: VecDeque::new(),
            notify_capture: false,
        };
        self.next_id += 1;
        self.model.insert(0, item.row());
        self.items.insert(0, item);
        if self.running_count() < self.max_active() {
            self.start(0);
        } else {
            self.toast("Added to the queue");
        }
        self.refresh_stats();
        self.save_soon();
        Added::New
    }

    fn add_quick(&mut self, url: &str) {
        if self.add(url, None, None, Vec::new(), None) == Added::New
            && let Some(ui) = self.ui.upgrade()
        {
            ui.set_link_text(SharedString::new());
        }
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

    /// Start waiting downloads (oldest first) while there are free slots.
    fn pump_queue(&mut self) {
        while self.running_count() < self.max_active() {
            let Some(i) = self.items.iter().rposition(|i| matches!(i.state, State::Queued)) else { break };
            self.start(i);
        }
    }

    fn remove(&mut self, id: i32) {
        let Some(i) = self.idx(id) else { return };
        let it = self.items.remove(i);
        self.model.remove(i);
        // Unfinished downloads take their partial files with them; finished files stay.
        match it.state {
            State::Running(job) => {
                job.cancel.cancel();
                self.rt.spawn(async move {
                    let _ = job.handle.await;
                    if let Some(p) = it.path.or_else(|| job.stats.info().map(|i| i.path.clone())) {
                        engine::discard(&p);
                    }
                });
            }
            State::Done { .. } => {}
            _ => it.path.iter().for_each(|p| engine::discard(p)),
        }
        self.pump_queue();
        self.refresh_stats();
        self.save_soon();
    }

    /// Remove finished downloads from the list (the files stay on disk).
    fn clear_done(&mut self) {
        let mut n = 0;
        for i in (0..self.items.len()).rev() {
            if matches!(self.items[i].state, State::Done { .. }) {
                self.items.remove(i);
                self.model.remove(i);
                n += 1;
            }
        }
        self.refresh_stats();
        self.save_soon();
        self.toast(&if n == 0 { "Nothing to clear".to_string() } else { format!("Cleared {n} completed") });
    }

    fn apply_limits(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            self.limiter.set_rate(speed_limit(ui.get_speed_limit()));
        }
        self.pump_queue();
    }

    // ---- row actions ----------------------------------------------------------

    fn open_folder(&self, id: i32) {
        let Some(it) = self.idx(id).map(|i| &self.items[i]) else { return };
        let dir = it.path.as_ref().and_then(|p| p.parent()).unwrap_or(&it.dir);
        if dir.exists() { sys::open(dir) } else { self.toast("That folder doesn't exist yet") }
    }

    fn open_file(&self, id: i32) {
        match self.idx(id).and_then(|i| self.items[i].path.as_ref()) {
            Some(p) if p.exists() => sys::open(p),
            _ => self.toast("The file is no longer there"),
        }
    }

    fn copy_link(&self, id: i32) {
        if let (Some(i), Some(ui)) = (self.idx(id), self.ui.upgrade()) {
            ui.invoke_write_clipboard(self.items[i].url.as_str().into());
            self.toast("Link copied");
        }
    }

    fn paste(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let links = links_in(&ui.invoke_read_clipboard());
        if links.is_empty() {
            self.toast("No download link found in the clipboard");
            return;
        }
        let added: Vec<String> =
            links.iter().filter(|l| self.add(l, None, None, Vec::new(), None) == Added::New).map(|l| engine::name_from_url(l)).collect();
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
            sys::open(&dir);
        }
    }

    fn browse_folder(&self, for_dialog: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let start = if for_dialog { ui.get_dialog_folder() } else { ui.get_download_folder() };
        let w = self.ui.clone();
        self.rt.spawn(async move {
            let pick = rfd::AsyncFileDialog::new().set_title("Choose download folder").set_directory(start.as_str()).pick_folder().await;
            let _ = w.upgrade_in_event_loop(move |ui| {
                if let Some(f) = pick {
                    let f: SharedString = f.path().to_string_lossy().as_ref().into();
                    if for_dialog { ui.set_dialog_folder(f) } else { ui.set_download_folder(f) }
                }
            });
        });
    }

    // ---- browser extension / IPC ------------------------------------------------

    fn handle_ipc(&mut self, msg: ipc::Message) -> ipc::Reply {
        let from_extension = msg.source == Some(ipc::Source::Extension);
        if from_extension && let Some(ui) = self.ui.upgrade() {
            ui.set_ext_state(ExtState::Connected);
        }
        match msg.req {
            ipc::Request::Ping => ipc::Reply { ok: true, version: Some(ipc::VERSION.into()), ..Default::default() },
            ipc::Request::Show => {
                self.raise();
                ipc::Reply::ok()
            }
            ipc::Request::Add { url, headers, filename } => {
                // A download started in the browser should show SDM, even when
                // it is already running behind the browser.
                if from_extension {
                    self.raise();
                }
                // Chrome restores interrupted downloads when it starts after a
                // crash and offers them to the extension again. If SDM already
                // finished this URL and the file is still there, keep the
                // existing copy instead of downloading it a second time.
                if from_extension
                    && let Some(i) = self.items.iter().position(|it| {
                        it.url == url.trim()
                            && matches!(it.state, State::Done { .. })
                            && it.path.as_ref().is_some_and(|p| p.exists())
                    })
                {
                    let name = self.items[i].name.clone();
                    self.toast(&format!("Already downloaded {name}"));
                    return ipc::Reply::ok();
                }
                let has_name = filename.as_deref().is_some_and(|n| !n.is_empty());
                match self.add(&url, None, None, headers.into_iter().collect(), filename) {
                    Added::Invalid => ipc::Reply::err("Not a web link"),
                    Added::Existing => ipc::Reply::ok(),
                    Added::New => {
                        if from_extension {
                            if has_name || !matches!(self.items[0].state, State::Running(_)) {
                                let name = self.items[0].name.clone();
                                self.notify_captured(&name);
                            } else {
                                // Wait for probe() to resolve Content-Disposition filename.
                                self.items[0].notify_capture = true;
                            }
                        }
                        ipc::Reply::ok()
                    }
                }
            }
        }
    }

    fn raise(&mut self) {
        self.background = false;
        self.sync_all();
        self.refresh_stats();
        if let Some(ui) = self.ui.upgrade() {
            ui.window().set_minimized(false);
            let _ = ui.show();
            bring_to_front(&ui);
            // show() only queues the map, and winit will not focus a window
            // that is not visible yet. Retry once the compositor has mapped
            // it, so a capture also surfaces a window hidden in background
            // mode.
            let weak = self.ui.clone();
            Timer::single_shot(Duration::from_millis(100), move || {
                if let Some(ui) = weak.upgrade() {
                    bring_to_front(&ui);
                }
            });
        }
    }

    /// Register SDM with the installed browsers and unpack the extension.
    fn setup_extension(&mut self) {
        let Ok(exe) = update::exe() else { return };
        let names = match install::install_native_host(exe) {
            Ok(n) if n.is_empty() => return self.toast("No supported browser found. Open one once, then try again"),
            Ok(n) => n,
            Err(e) => return self.toast(&format!("Setup failed: {e}")),
        };
        let dir = self.cfg.data_dir.join("extension");
        if let Err(e) = install::extract_extension(&dir) {
            return self.toast(&format!("Couldn't write the extension files: {e}"));
        }
        if let Some(ui) = self.ui.upgrade()
            && ui.get_ext_state() == ExtState::NotSetUp
        {
            ui.set_ext_state(ExtState::Ready);
        }
        sys::open(&dir);
        self.toast(&format!("Linked with {}. Now load the extension", names.join(", ")));
    }

    // ---- window lifecycle ----------------------------------------------------------

    /// The window was closed: keep downloading in the background, or quit.
    fn on_window_close(&mut self) {
        self.save_settings();
        if self.ui.upgrade().is_some_and(|u| u.get_background_mode()) && self.busy() {
            self.background = true;
            if self.notifications() {
                sys::notify("SDM keeps downloading", "Open SDM again to see progress. It quits when everything is done.");
            }
        } else {
            self.quit();
        }
    }

    fn restart(&mut self) {
        self.restart = true;
        self.quit();
    }

    fn quit(&mut self) {
        self.save_settings();
        self.shutdown();
        let _ = slint::quit_event_loop();
    }

    /// Pause everything and wait (briefly) for the engine to persist its state.
    fn shutdown(&mut self) {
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
        self.save_now();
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

    fn check_update(&mut self, silent: bool) {
        if !silent {
            self.set_update(UpdateState::Checking, "Checking for updates…");
        }
        let client = self.client.clone();
        self.rt.spawn(async move {
            let res = update::check(&client).await.map_err(|e| format!("{e:#}"));
            let _ = slint::invoke_from_event_loop(move || with_ctl(move |c| c.on_update_checked(res, silent)));
        });
    }

    fn on_update_checked(&mut self, res: Result<update::UpdateInfo, String>, silent: bool) {
        if res.is_ok() {
            update::touch_update_check(&self.cfg.data_dir);
        }
        match res {
            Ok(info) if info.is_newer => {
                self.set_update(UpdateState::Available, &format!("Update v{} is available!", info.latest));
                if !silent {
                    self.toast(&format!("SDM v{} is available!", info.latest));
                }
                self.pending_update = Some(info);
            }
            _ if silent => {}
            Ok(_) => {
                self.set_update(UpdateState::Idle, &format!("SDM is up to date (v{})", update::CURRENT));
                self.toast("SDM is up to date");
            }
            Err(e) => {
                self.set_update(UpdateState::Failed, &format!("Check failed: {e}"));
                self.toast(&format!("Update check failed: {e}"));
            }
        }
    }

    fn apply_update(&mut self) {
        let Some(info) = self.pending_update.clone() else { return self.check_update(false) };
        self.set_update(UpdateState::Updating, &format!("Downloading v{}…", info.latest));
        let client = self.client.clone();
        self.rt.spawn(async move {
            let res = update::apply(&client, &info).await.map_err(|e| format!("{e:#}"));
            let _ = slint::invoke_from_event_loop(move || {
                with_ctl(move |c| match res {
                    Ok(()) => c.set_update(UpdateState::Updated, &format!("Updated to v{}! Restart to apply.", info.latest)),
                    Err(e) => {
                        c.set_update(UpdateState::Failed, &format!("Update failed: {e}"));
                        c.toast(&format!("Update failed: {e}"));
                    }
                })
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
    _ipc: Option<ipc::Server>,
    _rt: tokio::runtime::Runtime,
}

impl App {
    /// Connect `ui` to a new controller. With `cfg.ipc`, fails with `AddrInUse`
    /// if another SDM instance owns the data directory.
    pub fn install(ui: &MainWindow, cfg: Config) -> std::io::Result<App> {
        let ipc_server = if cfg.ipc {
            match ipc::Server::start(&cfg.data_dir, Arc::new(dispatch_to_ui)) {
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
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(workers).max_blocking_threads(16).enable_all().build()?;

        // ---- settings -> UI ---------------------------------------------------
        let s = store::load_settings(&cfg.data_dir);
        ui.set_download_folder(s.download_folder.as_str().into());
        ui.set_default_conns(s.connections.clamp(1, 32));
        ui.set_max_active(s.max_active.clamp(1, 8));
        ui.set_speed_limit(s.speed_limit.clamp(0, SPEED_LIMITS.len() as i32 - 1));
        ui.set_clipboard_capture(s.clipboard);
        ui.set_notifications(s.notifications);
        ui.set_background_mode(s.keep_running);
        ui.set_system_titlebar(s.system_titlebar);
        // SDM draws its own header bar unless asked not to (setting, or SDM_SYSTEM_TITLEBAR=1
        // as an escape hatch should a compositor misbehave).
        ui.set_custom_frame(!(s.system_titlebar || std::env::var_os("SDM_SYSTEM_TITLEBAR").is_some()));
        ui.set_version(ipc::VERSION.into());
        if s.window_width >= 760 && s.window_height >= 560 {
            ui.window().set_size(slint::LogicalSize::new(s.window_width as f32, s.window_height as f32));
        }
        ui.global::<Theme>().set_mode(s.theme.clamp(0, 2));
        ui.set_ext_state(if install::is_installed() { ExtState::Ready } else { ExtState::NotSetUp });

        // ---- history: one model, the sidebar pages are filtered views of it ---------
        let items: Vec<Item> = store::load_history(&cfg.data_dir).into_iter().map(Item::from_saved).collect();
        let model = Rc::new(VecModel::from(items.iter().map(Item::row).collect::<Vec<_>>()));
        let page = Rc::new(Cell::new(0));
        let filtered = Rc::new(slint::FilterModel::new(model.clone(), {
            let page = page.clone();
            move |d: &DownloadItem| match page.get() {
                1 => matches!(d.status, Status::Downloading | Status::Queued),
                2 => d.status == Status::Done,
                3 => matches!(d.status, Status::Paused | Status::Error),
                _ => true,
            }
        }));
        ui.set_downloads(ModelRc::from(filtered.clone()));
        ui.on_page_changed(move |p| {
            page.set(p);
            filtered.reset();
        });

        let check_updates = cfg.ipc && update::should_check_background(&cfg.data_dir);
        let ctl = Rc::new(RefCell::new(Ctl {
            ui: ui.as_weak(),
            rt: rt.handle().clone(),
            client: engine::client().map_err(std::io::Error::other)?,
            limiter: RateLimiter::new(speed_limit(s.speed_limit)),
            next_id: items.iter().map(|i| i.id).max().unwrap_or(0) + 1,
            items,
            model,
            cfg,
            tick: Timer::default(),
            save: Timer::default(),
            settings: Timer::default(),
            update_timer: Timer::default(),
            background: false,
            speeds: VecDeque::new(),
            last_sample: Instant::now(),
            pending_update: None,
            restart: false,
            win_size: (s.window_width, s.window_height),
        }));
        CTL.with(|c| *c.borrow_mut() = Rc::downgrade(&ctl));
        ctl.borrow().refresh_stats();
        if check_updates {
            ctl.borrow().update_timer.start(TimerMode::SingleShot, Duration::from_secs(4), || with_ctl(|c| c.check_update(true)));
        }

        // ---- UI callbacks -------------------------------------------------------
        ui.on_add_advanced(|url, folder, conns| {
            let dir = (!folder.trim().is_empty()).then(|| PathBuf::from(folder.as_str()));
            CTL.with(|c| {
                c.borrow()
                    .upgrade()
                    .is_some_and(|rc| rc.borrow_mut().add(&url, dir, Some(conns), Vec::new(), None) != Added::Invalid)
            })
        });
        bind!(ui,
            on_add_quick => |c, url| c.add_quick(&url);
            on_paste_requested => |c| c.paste();
            on_toggle => |c, id| c.toggle(id);
            on_remove => |c, id| c.remove(id);
            on_open_folder => |c, id| c.open_folder(id);
            on_open_file => |c, id| c.open_file(id);
            on_copy_link => |c, id| c.copy_link(id);
            on_browse_folder => |c, for_dialog| c.browse_folder(for_dialog);
            on_setup_extension => |c| c.setup_extension();
            on_limits_changed => |c| c.apply_limits();
            on_pause_all => |c| c.pause_all();
            on_resume_all => |c| c.resume_all();
            on_clear_done => |c| c.clear_done();
            on_open_download_folder => |c| c.open_download_folder();
            on_quit_requested => |c| c.quit();
            on_check_update => |c| c.check_update(false);
            on_apply_update => |c| c.apply_update();
            on_restart_app => |c| c.restart();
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
        ui.on_begin_drag(with_win(|win| drop(win.drag_window())));
        ui.on_toggle_maximize(with_win(|win| win.set_maximized(!win.is_maximized())));
        ui.on_begin_resize({
            let w = ui.as_weak();
            move |dir| {
                use winit::window::ResizeDirection as D;
                let d = match dir {
                    ResizeDir::N => D::North,
                    ResizeDir::S => D::South,
                    ResizeDir::E => D::East,
                    ResizeDir::W => D::West,
                    ResizeDir::Ne => D::NorthEast,
                    ResizeDir::Nw => D::NorthWest,
                    ResizeDir::Se => D::SouthEast,
                    ResizeDir::Sw => D::SouthWest,
                };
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
        ui.on_frame_changed({
            let w = ui.as_weak();
            move || {
                if let Some(ui) = w.upgrade() {
                    // Maximised / fullscreen windows have square corners and no edge grips.
                    let squared = ui.window().with_winit_window(|win| win.is_maximized() || win.fullscreen().is_some()).unwrap_or(false);
                    ui.set_squared(squared);
                }
            }
        });

        // Keep "Finished 4 minutes ago" fresh.
        let slow = Timer::default();
        slow.start(TimerMode::Repeated, Duration::from_secs(30), || with_ctl(|c| c.sync_all()));

        Ok(App { ctl, _slow: slow, _ipc: ipc_server, _rt: rt })
    }

    /// Did the user ask for a restart (after an update)?
    pub fn restart_requested(&self) -> bool {
        self.ctl.borrow().restart
    }

    /// Start a download from outside the UI (command line).
    pub fn add_url(&self, url: &str) {
        self.ctl.borrow_mut().add(url, None, None, Vec::new(), None);
    }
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
            done: 0,
            conns: 8,
            headers: Vec::new(),
            state: State::Queued,
            speed: 0.0,
            samples: VecDeque::new(),
            notify_capture: false,
        }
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
}
