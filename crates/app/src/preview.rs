//! On-demand localhost HTTP Range streaming server for previewing incomplete
//! video downloads in MPV, plus safe verified-prefix thumbnail extraction.

use crate::{tools, ytdlp};
use engine::{CancellationToken, DownloadedRanges, Stats};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// One media track (video or audio) served by the localhost preview bridge.
#[derive(Clone)]
pub struct PreviewTrack {
    pub is_video: bool,
    /// True for sequential segmented streams (HLS / fMP4) that cannot serve
    /// arbitrary future byte ranges while actively downloading.
    pub is_hls: bool,
    pub final_path: PathBuf,
    pub part_path: PathBuf,
    pub ext: String,
    pub lang: Option<String>,
    /// Present while the download is actively running; `None` for paused downloads.
    pub live_stats: Option<Arc<Stats>>,
    /// Cancel token of the parent active download (so waiting at frontier stops if paused).
    pub download_cancel: Option<CancellationToken>,
    /// Verified ranges snapshot for paused downloads.
    pub paused_ranges: DownloadedRanges,
    /// Open read-only file handle kept alive for the preview session so `rename(.part -> final)`
    /// and post-merge `remove_file(temp_track)` never interrupt playback or reopen per chunk.
    open_file: Arc<std::sync::Mutex<Option<Arc<std::fs::File>>>>,
}

impl PreviewTrack {
    fn new_open_slot(part_path: &Path, final_path: &Path) -> Arc<std::sync::Mutex<Option<Arc<std::fs::File>>>> {
        let opened = std::fs::File::open(part_path)
            .or_else(|_| std::fs::File::open(final_path))
            .ok()
            .map(Arc::new);
        Arc::new(std::sync::Mutex::new(opened))
    }

    fn from_active(h: engine::TrackHandle, dl_cancel: CancellationToken) -> Self {
        let part_path = with_suffix(&h.path, ".part");
        let open_file = Self::new_open_slot(&part_path, &h.path);
        Self {
            is_video: h.is_video,
            is_hls: h.is_hls,
            final_path: h.path,
            part_path,
            ext: h.ext,
            lang: h.lang,
            live_stats: Some(h.stats),
            download_cancel: Some(dl_cancel),
            paused_ranges: DownloadedRanges::default(),
            open_file,
        }
    }

    fn from_single_active(dest: PathBuf, stats: Arc<Stats>, dl_cancel: CancellationToken) -> Self {
        let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_ascii_lowercase();
        let part_path = with_suffix(&dest, ".part");
        let open_file = Self::new_open_slot(&part_path, &dest);
        Self {
            is_video: true,
            is_hls: false,
            final_path: dest,
            part_path,
            ext,
            lang: None,
            live_stats: Some(stats),
            download_cancel: Some(dl_cancel),
            paused_ranges: DownloadedRanges::default(),
            open_file,
        }
    }

    fn from_paused(is_video: bool, path: PathBuf, ext: String, ranges: DownloadedRanges) -> Self {
        let part_path = with_suffix(&path, ".part");
        let open_file = Self::new_open_slot(&part_path, &path);
        Self {
            is_video,
            is_hls: false,
            final_path: path,
            part_path,
            ext,
            lang: None,
            live_stats: None,
            download_cancel: None,
            paused_ranges: ranges,
            open_file,
        }
    }

    /// Return the cached read-only file handle, opening `part_path` or `final_path`
    /// lazily if the file wasn't created yet when the track was constructed.
    fn get_or_open_file(&self) -> std::io::Result<Arc<std::fs::File>> {
        let mut guard = self.open_file.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref f) = *guard {
            return Ok(f.clone());
        }
        let f = if self.is_completed_file() {
            std::fs::File::open(&self.final_path).or_else(|_| std::fs::File::open(&self.part_path))?
        } else {
            std::fs::File::open(&self.part_path).or_else(|_| std::fs::File::open(&self.final_path))?
        };
        let arc = Arc::new(f);
        *guard = Some(arc.clone());
        Ok(arc)
    }

    /// True if the track has completed and been renamed to `final_path`.
    fn is_completed_file(&self) -> bool {
        self.final_path.is_file() && !self.part_path.exists()
    }

    /// Snapshot of currently verified ranges + known exact total (if any).
    fn snapshot(&self) -> (DownloadedRanges, bool) {
        if self.is_completed_file()
            && let Ok(meta) = std::fs::metadata(&self.final_path)
        {
            let mut r = DownloadedRanges::new(Some(meta.len()));
            r.mark_complete(meta.len());
            return (r, true);
        }
        if let Some(ref st) = self.live_stats {
            let r = st.ranges_snapshot();
            let done = r.complete || self.download_cancel.as_ref().is_some_and(CancellationToken::is_cancelled);
            return (r, done);
        }
        (self.paused_ranges.clone(), true)
    }

    fn mime(&self) -> &'static str {
        match self.ext.as_str() {
            "mp4" | "m4v" => "video/mp4",
            "webm" => "video/webm",
            "mkv" => "video/x-matroska",
            "mov" => "video/quicktime",
            "ts" | "m2ts" => "video/mp2t",
            "avi" => "video/x-msvideo",
            "m4a" | "aac" => "audio/mp4",
            "opus" | "ogg" => "audio/ogg",
            "mp3" => "audio/mpeg",
            _ => "application/octet-stream",
        }
    }
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Return `true` if `dest` has a verified playable video track on disk
/// (at least 64 KiB contiguous from byte 0, or a completed video track).
/// Never treats an audio-only track as a playable video.
pub fn has_playable_paused_video(dest: &Path) -> bool {
    const MIN_PLAYABLE: u64 = 64 * 1024;
    ytdlp::discover_paused_tracks(dest)
        .into_iter()
        .any(|(is_video, _, _, ranges)| is_video && (ranges.complete || ranges.contiguous_prefix() >= MIN_PLAYABLE))
}

/// Indexed variant of [`has_playable_paused_video`] that reuses a pre-scanned
/// [`ytdlp::DirTrackIndex`] so startup reconciliation over many items in one folder
/// performs only one directory scan per unique folder.
pub fn has_playable_paused_video_indexed(dest: &Path, index: &ytdlp::DirTrackIndex) -> bool {
    const MIN_PLAYABLE: u64 = 64 * 1024;
    ytdlp::discover_paused_tracks_indexed(dest, index)
        .into_iter()
        .any(|(is_video, _, _, ranges)| is_video && (ranges.complete || ranges.contiguous_prefix() >= MIN_PLAYABLE))
}

/// Ownership-enforced check for whether `dest` has a verified playable video track on disk
/// belonging to `(ownership, source_url)`, reusing [`ytdlp::discover_owned_paused_tracks_indexed`].
pub fn has_playable_paused_video_owned(
    dest: &Path,
    ownership: ytdlp::TrackOwnership<'_>,
    source_url: Option<&str>,
    index: Option<&ytdlp::DirTrackIndex>,
) -> bool {
    const MIN_PLAYABLE: u64 = 64 * 1024;
    ytdlp::discover_owned_paused_tracks_indexed(dest, ownership, source_url, index)
        .into_iter()
        .any(|(is_video, _, _, ranges)| is_video && (ranges.complete || ranges.contiguous_prefix() >= MIN_PLAYABLE))
}

/// Return `true` when verified ranges include the final byte of the file
/// (needed to locate a trailing MP4 `moov` atom).
pub fn has_verified_tail(ranges: &DownloadedRanges) -> bool {
    ranges
        .total
        .filter(|&t| t > 0)
        .is_some_and(|t| ranges.contiguous_end_at(t - 1) == Some(t))
}

/// Return `(contiguous_prefix, has_verified_tail)` for the video track of an active download.
pub fn active_video_playability(stats: &Stats) -> (u64, bool) {
    let tracks = stats.tracks();
    let ranges = if let Some(vt) = tracks.iter().find(|t| t.is_video) {
        vt.stats.ranges_snapshot()
    } else if tracks.is_empty() {
        stats.ranges_snapshot()
    } else {
        return (0, false);
    };
    (ranges.contiguous_prefix(), has_verified_tail(&ranges))
}

/// Resolve all verified playable tracks for an active or paused video download.
/// Returns tracks with the video track first (if any), followed by audio tracks.
pub fn resolve_preview_tracks(
    dest: &Path,
    live_stats: Option<&Arc<Stats>>,
    dl_cancel: Option<&CancellationToken>,
) -> Vec<PreviewTrack> {
    if let (Some(st), Some(cancel)) = (live_stats, dl_cancel) {
        let handles = st.tracks();
        if !handles.is_empty() {
            let mut out: Vec<PreviewTrack> = handles
                .into_iter()
                .map(|h| PreviewTrack::from_active(h, cancel.clone()))
                .collect();
            out.sort_by(|a, b| b.is_video.cmp(&a.is_video));
            return out;
        }
        return vec![PreviewTrack::from_single_active(dest.to_path_buf(), st.clone(), cancel.clone())];
    }
    ytdlp::discover_paused_tracks(dest)
        .into_iter()
        .map(|(is_video, path, ext, ranges)| PreviewTrack::from_paused(is_video, path, ext, ranges))
        .collect()
}

/// Ownership-enforced variant of [`resolve_preview_tracks`] that applies the exact same
/// validated track selection as startup progress restoration and `can_preview`.
pub fn resolve_preview_tracks_owned(
    dest: &Path,
    ownership: ytdlp::TrackOwnership<'_>,
    source_url: Option<&str>,
    live_stats: Option<&Arc<Stats>>,
    dl_cancel: Option<&CancellationToken>,
) -> Vec<PreviewTrack> {
    if let (Some(st), Some(cancel)) = (live_stats, dl_cancel) {
        let handles = st.tracks();
        if !handles.is_empty() {
            let mut out: Vec<PreviewTrack> = handles
                .into_iter()
                .map(|h| PreviewTrack::from_active(h, cancel.clone()))
                .collect();
            out.sort_by(|a, b| b.is_video.cmp(&a.is_video));
            return out;
        }
        return vec![PreviewTrack::from_single_active(dest.to_path_buf(), st.clone(), cancel.clone())];
    }
    ytdlp::discover_owned_paused_tracks_indexed(dest, ownership, source_url, None)
        .into_iter()
        .map(|(is_video, path, ext, ranges)| PreviewTrack::from_paused(is_video, path, ext, ranges))
        .collect()
}

fn find_ffmpeg() -> Option<PathBuf> {
    tools::find_tool("ffmpeg").or_else(|| find_in_path("ffmpeg"))
}

#[cfg(unix)]
fn set_process_group(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(windows)]
fn set_process_group(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(any(unix, windows)))]
fn set_process_group(_cmd: &mut std::process::Command) {}

fn kill_process_group(child: &mut std::process::Child, child_reaped: bool) {
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if !child_reaped {
        let _ = child.kill();
    }
}

/// Run an external inspection/thumbnail subprocess in its own process group with
/// optional concurrent `stdin` feeding, concurrent bounded `stdout` draining,
/// suppressed `stderr`, and a single overall `timeout` (+ optional `cancel` token)
/// covering BOTH process execution AND pipe draining (so descendants inheriting
/// `stdout` can never stall past the deadline).
pub(crate) fn run_command_with_timeout(
    mut cmd: std::process::Command,
    stdin_data: Option<Vec<u8>>,
    timeout: Duration,
    max_stdout_bytes: usize,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<u8>> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    set_process_group(&mut cmd);
    cmd.stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;

    if let Some(input) = stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        std::thread::spawn(move || {
            let _ = std::io::Write::write_all(&mut stdin, &input);
        });
    }

    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<Vec<u8>>>(1);
    let cap = max_stdout_bytes.saturating_add(1) as u64;
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let ok = stdout.take(cap).read_to_end(&mut buf).is_ok() && buf.len() <= max_stdout_bytes;
        let _ = tx.send(ok.then_some(buf));
    });

    let deadline = std::time::Instant::now() + timeout;
    let mut status: Option<std::process::ExitStatus> = None;
    let mut stdout_res: Option<Option<Vec<u8>>> = None;

    loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => status = Some(st),
                Ok(None) => {}
                Err(_) => {
                    kill_process_group(&mut child, false);
                    let _ = child.wait();
                    return None;
                }
            }
        }
        if stdout_res.is_none() {
            match rx.try_recv() {
                Ok(res) => stdout_res = Some(res),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => stdout_res = Some(None),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if status.is_some_and(|s| !s.success()) || matches!(stdout_res, Some(None)) {
            kill_process_group(&mut child, status.is_some());
            if status.is_none() {
                let _ = child.wait();
            }
            return None;
        }
        if status.is_some() && stdout_res.is_some() {
            return stdout_res.flatten();
        }
        let now = std::time::Instant::now();
        if cancel.is_some_and(CancellationToken::is_cancelled) || now >= deadline {
            kill_process_group(&mut child, status.is_some());
            if status.is_none() {
                let _ = child.wait();
            }
            return None;
        }
        let remaining = deadline.saturating_duration_since(now);
        let step = remaining.min(Duration::from_millis(10));
        if status.is_some() {
            match rx.recv_timeout(step) {
                Ok(res) => stdout_res = Some(res),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => stdout_res = Some(None),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            std::thread::sleep(step);
        }
    }
}

/// Run FFmpeg on an in-memory verified prefix with concurrent stdin writing,
/// concurrent stdout reading (preventing pipe deadlock on large 4 MiB inputs),
/// in-FFmpeg scaling to 144x80, process-group cleanup, and a strict 5-second timeout.
fn run_ffmpeg_pipe_thumb(ffmpeg: &Path, input: Vec<u8>, cancel: Option<&CancellationToken>) -> Option<Vec<u8>> {
    const TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_OUT: usize = 4 * 1024 * 1024;

    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args([
        "-v",
        "error",
        "-nostdin",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-frames:v",
        "1",
        "-an",
        "-vf",
        "scale=144:80:force_original_aspect_ratio=increase,crop=144:80",
        "-f",
        "image2pipe",
        "-vcodec",
        "png",
        "-",
    ]);
    run_command_with_timeout(cmd, Some(input), TIMEOUT, MAX_OUT, cancel).filter(|png| !png.is_empty())
}

/// Resolve the verified video track's `(base_path, readable_path, ext, ranges)` once,
/// enforcing Batch 2's ownership rules (`TrackOwnership` + `source_url`) and reusing
/// a pre-scanned [`ytdlp::DirTrackIndex`] when provided (zero extra `read_dir` calls).
fn resolve_video_snapshot_owned(
    dest: &Path,
    ownership: ytdlp::TrackOwnership<'_>,
    source_url: Option<&str>,
    index: Option<&ytdlp::DirTrackIndex>,
    live_stats: Option<&Arc<Stats>>,
) -> Option<(PathBuf, PathBuf, String, DownloadedRanges)> {
    if let Some(st) = live_stats {
        let tracks = st.tracks();
        if let Some(vt) = tracks.into_iter().find(|t| t.is_video) {
            let part = with_suffix(&vt.path, ".part");
            if vt.path.is_file() && !part.exists() {
                let len = std::fs::metadata(&vt.path).ok()?.len();
                let mut r = DownloadedRanges::new(Some(len));
                r.mark_complete(len);
                return Some((vt.path.clone(), vt.path, vt.ext, r));
            }
            return Some((vt.path, part, vt.ext, vt.stats.ranges_snapshot()));
        }
        if !st.tracks().is_empty() {
            return None;
        }
        let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_ascii_lowercase();
        let part = with_suffix(dest, ".part");
        if dest.is_file() && !part.exists() {
            let len = std::fs::metadata(dest).ok()?.len();
            let mut r = DownloadedRanges::new(Some(len));
            r.mark_complete(len);
            return Some((dest.to_path_buf(), dest.to_path_buf(), ext, r));
        }
        return Some((dest.to_path_buf(), part, ext, st.ranges_snapshot()));
    }
    let (_, path, ext, ranges) = ytdlp::discover_owned_paused_tracks_indexed(dest, ownership, source_url, index)
        .into_iter()
        .find(|t| t.0)?;
    let part = with_suffix(&path, ".part");
    let rp = if path.is_file() && !part.exists() { path.clone() } else { part };
    Some((path, rp, ext, ranges))
}

/// Resolve the verified video track's `(base_path, readable_path, ext, ranges)`.
fn resolve_video_snapshot(dest: &Path, live_stats: Option<&Arc<Stats>>) -> Option<(PathBuf, PathBuf, String, DownloadedRanges)> {
    if live_stats.is_some() {
        return resolve_video_snapshot_owned(dest, ytdlp::TrackOwnership::Legacy, None, None, live_stats);
    }
    let (_, path, ext, ranges) = ytdlp::discover_paused_tracks(dest).into_iter().find(|t| t.0)?;
    let part = with_suffix(&path, ".part");
    let rp = if path.is_file() && !part.exists() { path.clone() } else { part };
    Some((path, rp, ext, ranges))
}

fn extract_verified_prefix_png_from_snapshot(
    read_path: &Path,
    ranges: &DownloadedRanges,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<u8>> {
    const MIN_PREFIX: u64 = 128 * 1024;
    const MAX_PREFIX: usize = 4 * 1024 * 1024;

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    let prefix_len = ranges.contiguous_prefix();
    if prefix_len < MIN_PREFIX || !read_path.is_file() {
        return None;
    }

    let take = (prefix_len as usize).min(MAX_PREFIX);
    let mut f = std::fs::File::open(read_path).ok()?;
    let mut buf = vec![0u8; take];
    let mut got = 0usize;
    while got < take {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return None,
        }
    }
    buf.truncate(got);
    if buf.len() < MIN_PREFIX as usize {
        return None;
    }

    let ffmpeg = find_ffmpeg()?;
    run_ffmpeg_pipe_thumb(&ffmpeg, buf, cancel)
}

/// Extract a single PNG frame from ONLY the verified contiguous prefix starting
/// at byte 0 of an incomplete video (never reading unverified sparse holes).
/// Safe against pipe deadlocks and bounded by a 5-second timeout.
pub fn extract_verified_prefix_png(dest: &Path, live_stats: Option<&Arc<Stats>>) -> Option<Vec<u8>> {
    let (_, read_path, _, ranges) = resolve_video_snapshot(dest, live_stats)?;
    extract_verified_prefix_png_from_snapshot(&read_path, &ranges, None)
}

async fn extract_partial_video_png_from_snapshot(
    snapshot: Option<(PathBuf, PathBuf, String, DownloadedRanges)>,
    prefix_png: Option<Vec<u8>>,
    cancel: Option<CancellationToken>,
) -> Option<Vec<u8>> {
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    if let Some(png) = prefix_png {
        return Some(png);
    }
    let (base_path, _, ext, ranges) = snapshot?;
    if !matches!(ext.as_str(), "mp4" | "mov" | "m4v")
        || ranges.contiguous_prefix() < 128 * 1024
        || !has_verified_tail(&ranges)
    {
        return None;
    }
    let ffmpeg = find_ffmpeg()?;
    let track = PreviewTrack::from_paused(true, base_path, ext, ranges);
    let srv_cancel = CancellationToken::new();
    let srv = start_server(vec![track], srv_cancel.clone()).await.ok()?;
    let video_url = srv.video_url.clone();

    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(ffmpeg);
        cmd.args([
            "-v",
            "error",
            "-nostdin",
            "-i",
            &video_url,
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-an",
            "-vf",
            "scale=144:80:force_original_aspect_ratio=increase,crop=144:80",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ]);
        run_command_with_timeout(cmd, None, Duration::from_secs(5), 4 * 1024 * 1024, cancel.as_ref())
            .filter(|png| !png.is_empty())
    })
    .await
    .ok()
    .flatten();
    srv_cancel.cancel();
    out
}

/// Extract a thumbnail PNG from an incomplete video, resolving the track snapshot ONCE:
/// 1. Fast pipe extraction from the verified contiguous prefix (faststart MP4, MKV, WebM, HLS).
/// 2. If that fails on an MP4/MOV whose verified ranges include both a head prefix and the
///    file's trailing bytes (non-faststart MP4 with `moov` at EOF), serves the verified ranges
///    momentarily over an ephemeral loopback server so FFmpeg can seek to `moov` safely.
pub async fn extract_partial_video_png(dest: PathBuf, live_stats: Option<Arc<Stats>>) -> Option<Vec<u8>> {
    extract_partial_video_png_cancellable(dest, live_stats, None).await
}

/// Cancellable variant of [`extract_partial_video_png`].
pub async fn extract_partial_video_png_cancellable(
    dest: PathBuf,
    live_stats: Option<Arc<Stats>>,
    cancel: Option<CancellationToken>,
) -> Option<Vec<u8>> {
    let cancel_bg = cancel.clone();
    let (snapshot, prefix_png) = tokio::task::spawn_blocking(move || {
        if cancel_bg.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return (None, None);
        }
        let snap = resolve_video_snapshot(&dest, live_stats.as_ref());
        let png = snap
            .as_ref()
            .and_then(|(_, rp, _, r)| extract_verified_prefix_png_from_snapshot(rp, r, cancel_bg.as_ref()));
        (snap, png)
    })
    .await
    .ok()?;
    extract_partial_video_png_from_snapshot(snapshot, prefix_png, cancel).await
}

/// Ownership-enforced, indexed variant of [`extract_partial_video_png`]:
/// - Enforces Batch 2's `TrackOwnership` + `source_url` checks (never extracting
///   thumbnails from foreign video IDs, locked tracks, or invalid explicit `temp_tracks`).
/// - Reuses a pre-scanned [`ytdlp::DirTrackIndex`] so startup thumbnail extraction
///   performs zero repeated directory scans.
/// - Resolves the video track snapshot at most ONCE per attempt.
pub async fn extract_partial_video_png_owned(
    dest: PathBuf,
    temp_tracks: Vec<String>,
    temp_tracks_explicit: bool,
    source_url: Option<String>,
    index: Option<Arc<ytdlp::DirTrackIndex>>,
    live_stats: Option<Arc<Stats>>,
) -> Option<Vec<u8>> {
    extract_partial_video_png_owned_cancellable(
        dest,
        temp_tracks,
        temp_tracks_explicit,
        source_url,
        index,
        live_stats,
        None,
    )
    .await
}

/// Cancellable variant of [`extract_partial_video_png_owned`].
pub async fn extract_partial_video_png_owned_cancellable(
    dest: PathBuf,
    temp_tracks: Vec<String>,
    temp_tracks_explicit: bool,
    source_url: Option<String>,
    index: Option<Arc<ytdlp::DirTrackIndex>>,
    live_stats: Option<Arc<Stats>>,
    cancel: Option<CancellationToken>,
) -> Option<Vec<u8>> {
    let cancel_bg = cancel.clone();
    let (snapshot, prefix_png) = tokio::task::spawn_blocking(move || {
        if cancel_bg.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return (None, None);
        }
        let ownership = if temp_tracks_explicit || !temp_tracks.is_empty() {
            ytdlp::TrackOwnership::Explicit(&temp_tracks)
        } else {
            ytdlp::TrackOwnership::Legacy
        };
        let snap = resolve_video_snapshot_owned(
            &dest,
            ownership,
            source_url.as_deref(),
            index.as_deref(),
            live_stats.as_ref(),
        );
        let png = snap
            .as_ref()
            .and_then(|(_, rp, _, r)| extract_verified_prefix_png_from_snapshot(rp, r, cancel_bg.as_ref()));
        (snap, png)
    })
    .await
    .ok()?;
    extract_partial_video_png_from_snapshot(snapshot, prefix_png, cancel).await
}

/// Unpredictable 256-bit hex token for temporary localhost preview routes.
fn generate_token() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let mut hasher = Sha256::new();
    let mut rand_bytes = [0u8; 32];
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut rand_bytes);
    }
    #[cfg(not(unix))]
    {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        for chunk in rand_bytes.chunks_exact_mut(8) {
            chunk.copy_from_slice(&RandomState::new().build_hasher().finish().to_le_bytes());
        }
    }
    hasher.update(rand_bytes);
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(SEQ.fetch_add(1, Relaxed).to_le_bytes());
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// RAII guard that activates preview mode on all live track `Stats` and
/// automatically restores normal scheduling when the preview session ends.
struct PreviewActiveGuard {
    stats: Vec<Arc<Stats>>,
}

impl PreviewActiveGuard {
    fn new(tracks: &[PreviewTrack]) -> Self {
        let mut stats = Vec::new();
        for t in tracks {
            if let Some(ref st) = t.live_stats {
                st.set_priority_offset(0);
                st.set_preview_active(true);
                stats.push(st.clone());
            }
        }
        Self { stats }
    }
}

impl Drop for PreviewActiveGuard {
    fn drop(&mut self) {
        for st in &self.stats {
            st.set_preview_active(false);
        }
    }
}

pub struct PreviewServer {
    pub port: u16,
    pub token: String,
    pub cancel: CancellationToken,
    pub video_url: String,
    pub audio_urls: Vec<String>,
}

/// Start an on-demand loopback-only HTTP/1.1 Range server for `tracks`.
/// Shuts down automatically when `cancel` is triggered.
pub async fn start_server(tracks: Vec<PreviewTrack>, cancel: CancellationToken) -> std::io::Result<PreviewServer> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = generate_token();
    let video_url = format!("http://127.0.0.1:{port}/{token}/v");
    let audio_count = tracks.iter().skip(1).filter(|t| !t.is_video).count();
    let audio_urls: Vec<String> = (0..audio_count)
        .map(|i| format!("http://127.0.0.1:{port}/{token}/a/{i}"))
        .collect();

    let tracks = Arc::new(tracks);
    let token_srv = token.clone();
    let cancel_srv = cancel.clone();
    tokio::spawn(async move {
        let _guard = PreviewActiveGuard::new(&tracks);
        loop {
            let conn = tokio::select! {
                biased;
                _ = cancel_srv.cancelled() => break,
                res = listener.accept() => match res {
                    Ok((stream, _)) => stream,
                    Err(_) => break,
                },
            };
            let t = tracks.clone();
            let tok = token_srv.clone();
            let c = cancel_srv.clone();
            tokio::spawn(async move {
                let _ = handle_connection(conn, t, tok, c).await;
            });
        }
    });

    Ok(PreviewServer { port, token, cancel, video_url, audio_urls })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteRange {
    /// `bytes=start-end` (inclusive) or `bytes=start-` (`end = None`)
    FromTo(u64, Option<u64>),
    /// `bytes=-suffix` (last `suffix` bytes of the file)
    Suffix(u64),
}

fn parse_range_header(val: &str) -> Option<ByteRange> {
    let rest = val.trim().strip_prefix("bytes=")?.trim();
    let first = rest.split(',').next()?.trim();
    let (a, b) = first.split_once('-')?;
    if a.is_empty() {
        let suf: u64 = b.trim().parse().ok()?;
        (suf > 0).then_some(ByteRange::Suffix(suf))
    } else if b.trim().is_empty() {
        Some(ByteRange::FromTo(a.trim().parse().ok()?, None))
    } else {
        let s: u64 = a.trim().parse().ok()?;
        let e: u64 = b.trim().parse().ok()?;
        (s <= e).then_some(ByteRange::FromTo(s, Some(e)))
    }
}

async fn write_simple_response(stream: &mut TcpStream, status: &str, body: &[u8]) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

/// Chunk size for localhost preview streaming. Empirically benchmarked across 64/128/256/512 KiB:
/// 256 KiB reduces `spawn_blocking` dispatches 4× over 64 KiB while capping per-connection buffer RAM.
const PREVIEW_STREAM_CHUNK_BYTES: usize = 256 * 1024;

#[cfg(unix)]
fn read_exact_or_eof_into(f: &std::fs::File, offset: u64, len: usize, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    if buf.len() < len {
        buf.resize(len, 0);
    }
    let mut got = 0usize;
    while got < len {
        match f.read_at(&mut buf[got..len], offset + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

#[cfg(windows)]
fn read_exact_or_eof_into(f: &std::fs::File, offset: u64, len: usize, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    if buf.len() < len {
        buf.resize(len, 0);
    }
    let mut got = 0usize;
    while got < len {
        match f.seek_read(&mut buf[got..len], offset + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

async fn read_track_chunk_into(
    track: &PreviewTrack,
    offset: u64,
    len: usize,
    mut buf: Vec<u8>,
) -> Option<(Vec<u8>, usize)> {
    let file = track.get_or_open_file().ok()?;
    match tokio::task::spawn_blocking(move || {
        let n = read_exact_or_eof_into(&file, offset, len, &mut buf)?;
        Ok::<_, std::io::Error>((buf, n))
    })
    .await
    {
        Ok(Ok((b, n))) if n > 0 => Some((b, n)),
        _ => None,
    }
}

async fn wait_for_verified_byte(
    track: &PreviewTrack,
    offset: u64,
    server_cancel: &CancellationToken,
) -> Option<(u64, DownloadedRanges, bool)> {
    const STALL_TIMEOUT: Duration = Duration::from_secs(30);
    let mut last_activity = tokio::time::Instant::now();
    let mut last_received = track.live_stats.as_ref().map(|s| s.received()).unwrap_or(0);
    loop {
        let (ranges, stopped) = track.snapshot();
        if let Some(avail_end) = ranges.contiguous_end_at(offset) {
            return Some((avail_end, ranges, stopped));
        }
        if stopped || server_cancel.is_cancelled() {
            return None;
        }
        if let Some(ref st) = track.live_stats {
            let recv = st.received();
            if recv > last_received {
                last_received = recv;
                last_activity = tokio::time::Instant::now();
            }
            st.set_priority_offset(offset);
            let notified = st.wait_for_progress();
            // Re-check after registering waiter so we never miss a wakeup.
            let (ranges2, stopped2) = track.snapshot();
            if let Some(avail_end) = ranges2.contiguous_end_at(offset) {
                return Some((avail_end, ranges2, stopped2));
            }
            if stopped2 {
                return None;
            }
            let elapsed = last_activity.elapsed();
            if elapsed >= STALL_TIMEOUT {
                return None;
            }
            let wait_for = (STALL_TIMEOUT - elapsed).min(Duration::from_millis(500));
            tokio::select! {
                biased;
                _ = server_cancel.cancelled() => return None,
                _ = notified => {}
                _ = tokio::time::sleep(wait_for) => {}
            }
        } else {
            return None;
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    tracks: Arc<Vec<PreviewTrack>>,
    expected_token: String,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    let n = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        r = reader.read_line(&mut req_line) => r?,
    };
    if n == 0 {
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let is_head = method.eq_ignore_ascii_case("HEAD");
    let is_get = method.eq_ignore_ascii_case("GET");

    let mut range_hdr: Option<ByteRange> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("range")
        {
            range_hdr = parse_range_header(v);
        }
    }

    let mut stream = reader.into_inner();
    if !is_get && !is_head {
        return write_simple_response(&mut stream, "405 Method Not Allowed", b"").await;
    }

    // Strict token validation: `/{token}/v` or `/{token}/a/{idx}`
    let Some(after_slash) = path.strip_prefix('/') else {
        return write_simple_response(&mut stream, "403 Forbidden", b"").await;
    };
    let Some((tok, route)) = after_slash.split_once('/') else {
        return write_simple_response(&mut stream, "403 Forbidden", b"").await;
    };
    if tok != expected_token {
        return write_simple_response(&mut stream, "403 Forbidden", b"").await;
    }

    let track: Option<&PreviewTrack> = if route == "v" {
        tracks.first()
    } else if let Some(idx_s) = route.strip_prefix("a/") {
        idx_s
            .parse::<usize>()
            .ok()
            .and_then(|idx| tracks.iter().skip(1).filter(|t| !t.is_video).nth(idx))
    } else {
        None
    };
    let Some(track) = track else {
        return write_simple_response(&mut stream, "404 Not Found", b"").await;
    };

    let (mut init_ranges, mut init_stopped) = track.snapshot();
    if !track.is_hls && init_ranges.total.is_none() && !init_stopped && track.live_stats.is_some() && init_ranges.contiguous_prefix() == 0 {
        let _ = wait_for_verified_byte(track, 0, &cancel).await;
        (init_ranges, init_stopped) = track.snapshot();
    }
    let mime = track.mime();

    // Active fragmented HLS tracks append sequentially and may carry an estimated or
    // `clen` total before later fragments exist on disk. Serve them as growing,
    // unknown-length streams so MPV/FFmpeg starts playing immediately instead of
    // scanning future `moof` fragments across the full file length.
    let stream_growing_hls = track.is_hls && track.live_stats.is_some() && !init_ranges.complete && !init_stopped;

    // Case 1: Known exact total (direct HTTP, YouTube DASH, paused/completed track).
    if !stream_growing_hls
        && let Some(total) = init_ranges.total.filter(|&t| t > 0)
    {
        let (req_start, req_end) = match range_hdr {
            None => (0u64, total - 1),
            Some(ByteRange::FromTo(s, Some(e))) => (s, e.min(total - 1)),
            Some(ByteRange::FromTo(s, None)) => (s, total - 1),
            Some(ByteRange::Suffix(suf)) => (total.saturating_sub(suf), total - 1),
        };
        if req_start >= total || req_start > req_end {
            let hdr = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            stream.write_all(hdr.as_bytes()).await?;
            return stream.flush().await;
        }
        if is_head {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(hdr.as_bytes()).await?;
            return stream.flush().await;
        }

        // Wait for the starting byte to be verified (or reject immediately on paused gaps).
        let Some((mut avail_end, _, _)) = wait_for_verified_byte(track, req_start, &cancel).await else {
            let hdr = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            stream.write_all(hdr.as_bytes()).await?;
            return stream.flush().await;
        };

        // For paused downloads, clamp the response strictly to the verified contiguous
        // range starting at `req_start` so MPV never waits or reads into sparse holes.
        let resp_end = if init_stopped && track.live_stats.is_none() {
            req_end.min(avail_end.saturating_sub(1))
        } else {
            req_end
        };
        let content_len = resp_end - req_start + 1;
        let hdr = if range_hdr.is_some() {
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {req_start}-{resp_end}/{total}\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
            )
        };
        stream.write_all(hdr.as_bytes()).await?;

        let mut cursor = req_start;
        let mut chunk_buf = Vec::new();
        while cursor <= resp_end && !cancel.is_cancelled() {
            if cursor >= avail_end {
                match wait_for_verified_byte(track, cursor, &cancel).await {
                    Some((new_end, _, _)) => avail_end = new_end,
                    None => break,
                }
            }
            let readable_end = avail_end.min(resp_end + 1);
            let want = (readable_end - cursor).min(PREVIEW_STREAM_CHUNK_BYTES as u64) as usize;
            if want == 0 {
                break;
            }
            if let Some(ref st) = track.live_stats {
                let (snap, _) = track.snapshot();
                if let Some(next_gap) = snap.next_gap_from(cursor) {
                    st.set_priority_offset(next_gap);
                }
            }
            let Some((buf, n)) = read_track_chunk_into(track, cursor, want, chunk_buf).await else {
                break;
            };
            if stream.write_all(&buf[..n]).await.is_err() {
                break;
            }
            chunk_buf = buf;
            cursor += n as u64;
        }
        let _ = stream.flush().await;
        return Ok(());
    }

    // Case 2: Growing/unknown total (active HLS fMP4 or paused HLS track without exact total).
    let avail = init_ranges.contiguous_prefix();
    if is_head {
        let hdr = if init_stopped && avail > 0 {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {avail}\r\nConnection: close\r\n\r\n"
            )
        } else {
            format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n")
        };
        stream.write_all(hdr.as_bytes()).await?;
        return stream.flush().await;
    }

    // Paused HLS: exact Content-Length / Range over verified contiguous prefix `[0..avail)`.
    if init_stopped && track.live_stats.is_none() {
        if avail == 0 {
            return write_simple_response(&mut stream, "416 Range Not Satisfiable", b"").await;
        }
        let (req_start, req_end) = match range_hdr {
            None => (0u64, avail - 1),
            Some(ByteRange::FromTo(s, Some(e))) => (s, e.min(avail - 1)),
            Some(ByteRange::FromTo(s, None)) => (s, avail - 1),
            Some(ByteRange::Suffix(suf)) => (avail.saturating_sub(suf), avail - 1),
        };
        if req_start >= avail || req_start > req_end {
            let hdr = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{avail}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            stream.write_all(hdr.as_bytes()).await?;
            return stream.flush().await;
        }
        let content_len = req_end - req_start + 1;
        let hdr = if range_hdr.is_some() {
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {req_start}-{req_end}/{avail}\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
            )
        };
        stream.write_all(hdr.as_bytes()).await?;
        let mut cursor = req_start;
        let mut chunk_buf = Vec::new();
        while cursor <= req_end && !cancel.is_cancelled() {
            let want = (req_end - cursor + 1).min(PREVIEW_STREAM_CHUNK_BYTES as u64) as usize;
            let Some((buf, n)) = read_track_chunk_into(track, cursor, want, chunk_buf).await else {
                break;
            };
            if stream.write_all(&buf[..n]).await.is_err() {
                break;
            }
            chunk_buf = buf;
            cursor += n as u64;
        }
        let _ = stream.flush().await;
        return Ok(());
    }

    // Active growing HLS: always serve a RFC-compliant 200 OK linear chunked stream
    // starting at byte 0 (`Accept-Ranges: none`) so MPV begins playback immediately
    // from already-downloaded fragments and keeps playing seamlessly as new segments arrive.
    let end_opt = match range_hdr {
        Some(ByteRange::FromTo(0, Some(e))) => Some(e),
        _ => None,
    };
    let Some((mut avail_end, _, _)) = wait_for_verified_byte(track, 0, &cancel).await else {
        return write_simple_response(&mut stream, "503 Service Unavailable", b"").await;
    };
    let hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: none\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(hdr.as_bytes()).await?;

    let mut cursor = 0u64;
    let mut chunk_buf = Vec::new();
    while !cancel.is_cancelled() {
        if end_opt.is_some_and(|e| cursor > e) {
            break;
        }
        if cursor >= avail_end {
            match wait_for_verified_byte(track, cursor, &cancel).await {
                Some((new_end, _, _)) => avail_end = new_end,
                None => break,
            }
        }
        let max_end = end_opt.map_or(avail_end, |e| avail_end.min(e + 1));
        let want = max_end.saturating_sub(cursor).min(PREVIEW_STREAM_CHUNK_BYTES as u64) as usize;
        if want == 0 {
            break;
        }
        let Some((buf, n)) = read_track_chunk_into(track, cursor, want, chunk_buf).await else {
            break;
        };
        let mut hdr_buf = [0u8; 24];
        let hdr_len = {
            use std::io::Write;
            let mut cur = std::io::Cursor::new(&mut hdr_buf[..]);
            let _ = write!(cur, "{n:x}\r\n");
            cur.position() as usize
        };
        if stream.write_all(&hdr_buf[..hdr_len]).await.is_err()
            || stream.write_all(&buf[..n]).await.is_err()
            || stream.write_all(b"\r\n").await.is_err()
        {
            break;
        }
        chunk_buf = buf;
        cursor += n as u64;
    }
    let _ = stream.write_all(b"0\r\n\r\n").await;
    let _ = stream.flush().await;
    Ok(())
}

/// Locate an executable on the system `PATH`, standard Unix bin directories, or
/// SDM's managed tools directory.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if let Some(p) = tools::find_tool_in(&dir, name) {
                return Some(p);
            }
        }
    }
    #[cfg(unix)]
    for fallback in ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
        if let Some(p) = tools::find_tool_in(Path::new(fallback), name) {
            return Some(p);
        }
    }
    tools::find_tool(name)
}

/// Find the best installed external video player (`mpv` preferred, then `vlc`, `ffplay`).
pub fn find_player() -> Option<(String, PathBuf)> {
    for name in ["mpv", "vlc", "ffplay"] {
        if let Some(p) = find_in_path(name) {
            return Some((name.to_string(), p));
        }
    }
    None
}

/// Launch the external player pointed at the localhost preview URL(s).
/// Returns the child handle so the caller can stop the server when the player closes.
pub fn spawn_player(
    player_name: &str,
    player_bin: &Path,
    title: &str,
    video_url: &str,
    audio_urls: &[String],
) -> std::io::Result<tokio::process::Child> {
    let mut cmd = tokio::process::Command::new(player_bin);
    match player_name {
        "mpv" => {
            cmd.args([
                "--force-window=immediate",
                "--keep-open=yes",
                "--cache=yes",
                &format!("--title={title} (Preview)"),
            ]);
            for a in audio_urls {
                cmd.arg(format!("--audio-file={a}"));
            }
            cmd.arg(video_url);
        }
        "vlc" => {
            cmd.arg(format!("--meta-title={title} (Preview)"));
            for a in audio_urls {
                cmd.arg(format!("--input-slave={a}"));
            }
            cmd.arg(video_url);
        }
        _ => {
            // ffplay
            cmd.args(["-window_title", &format!("{title} (Preview)"), video_url]);
        }
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use tokio::io::AsyncReadExt;

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(parse_range_header("bytes=0-1023"), Some(ByteRange::FromTo(0, Some(1023))));
        assert_eq!(parse_range_header("bytes=512-"), Some(ByteRange::FromTo(512, None)));
        assert_eq!(parse_range_header("bytes=-4096"), Some(ByteRange::Suffix(4096)));
        assert_eq!(parse_range_header("bytes=100-50"), None);
        assert_eq!(parse_range_header("items=0-10"), None);
    }

    async fn http_get(port: u16, path: &str, range: Option<&str>) -> (String, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        if let Some(r) = range {
            req.push_str(&format!("Range: {r}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let hdr = String::from_utf8_lossy(&raw[..split]).into_owned();
        let body = raw[split + 4..].to_vec();
        (hdr, body)
    }

    #[tokio::test]
    async fn preview_server_enforces_token_and_serves_only_verified_ranges() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("clip.mp4");
        let part = with_suffix(&dest, ".part");
        // 100-byte sparse file: [0..40) and [80..100) verified, [40..80) unverified zeros.
        let mut data = vec![0u8; 100];
        for i in 0..40 {
            data[i] = (i as u8) + 1;
        }
        for i in 80..100 {
            data[i] = (i as u8) + 1;
        }
        std::fs::write(&part, &data).unwrap();

        let ranges = DownloadedRanges::from_remaining(100, &[[40, 80]]);
        let track = PreviewTrack::from_paused(true, dest, "mp4".into(), ranges);
        let cancel = CancellationToken::new();
        let srv = start_server(vec![track], cancel.clone()).await.unwrap();

        // Wrong token must be rejected with 403.
        let (hdr, _) = http_get(srv.port, "/wrong-token/v", Some("bytes=0-10")).await;
        assert!(hdr.starts_with("HTTP/1.1 403"), "got {hdr}");

        // Request across the boundary [0..99] on paused download clamps strictly to verified [0..39].
        let (hdr, body) = http_get(srv.port, &format!("/{}/v", srv.token), Some("bytes=0-99")).await;
        assert!(hdr.starts_with("HTTP/1.1 206"), "got {hdr}");
        assert!(hdr.contains("Content-Range: bytes 0-39/100"), "got {hdr}");
        assert_eq!(body, &data[0..40]);

        // Requesting inside unverified hole [40..60] returns 416 (never serving zeros).
        let (hdr, _) = http_get(srv.port, &format!("/{}/v", srv.token), Some("bytes=40-60")).await;
        assert!(hdr.starts_with("HTTP/1.1 416"), "got {hdr}");

        // Suffix request for trailing verified tail [80..99] succeeds (e.g. MP4 moov atom).
        let (hdr, body) = http_get(srv.port, &format!("/{}/v", srv.token), Some("bytes=-20")).await;
        assert!(hdr.starts_with("HTTP/1.1 206"), "got {hdr}");
        assert!(hdr.contains("Content-Range: bytes 80-99/100"), "got {hdr}");
        assert_eq!(body, &data[80..100]);

        cancel.cancel();
    }

    #[tokio::test]
    async fn active_preview_streams_live_bytes_and_updates_priority_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("live.mp4");
        let part = with_suffix(&dest, ".part");
        let mut data = vec![0u8; 64];
        for i in 0..32 {
            data[i] = b'A';
        }
        std::fs::write(&part, &data).unwrap();

        let stats = Arc::new(Stats::default());
        stats.set_total(64);
        stats.mark_range(0, 32);
        let dl_cancel = CancellationToken::new();
        let track = PreviewTrack::from_single_active(dest, stats.clone(), dl_cancel.clone());
        let srv_cancel = CancellationToken::new();
        let srv = start_server(vec![track], srv_cancel.clone()).await.unwrap();

        // Feed the remaining [32..64) while the HTTP GET is reading live.
        let part_w = part.clone();
        let stats_w = stats.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let mut f = std::fs::OpenOptions::new().write(true).open(&part_w).unwrap();
            f.seek(SeekFrom::Start(32)).unwrap();
            std::io::Write::write_all(&mut f, &[b'B'; 32]).unwrap();
            stats_w.mark_range(32, 64);
        });

        let (hdr, body) = http_get(srv.port, &format!("/{}/v", srv.token), Some("bytes=0-63")).await;
        assert!(hdr.starts_with("HTTP/1.1 206"), "got {hdr}");
        assert_eq!(body.len(), 64);
        assert_eq!(&body[..32], &[b'A'; 32]);
        assert_eq!(&body[32..], &[b'B'; 32]);

        srv_cancel.cancel();
        // Wait briefly for server task drop to clear preview_active.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!stats.is_preview_active());
    }

    #[tokio::test]
    async fn partial_video_thumbnail_and_live_mpv_dual_track_playback() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let vid_full = tmp.path().join("full_v.mp4");
        let aud_full = tmp.path().join("full_a.m4a");

        // Synthesize a 3-second faststart MP4 (>160KB) and matching M4A audio track.
        let v_ok = std::process::Command::new(&ffmpeg)
            .args([
                "-v", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=3",
                "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "1200k",
                "-movflags", "+faststart",
            ])
            .arg(&vid_full)
            .status()
            .is_ok_and(|s| s.success());
        let a_ok = std::process::Command::new(&ffmpeg)
            .args([
                "-v", "error", "-y",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=3",
                "-c:a", "aac", "-b:a", "128k",
                "-movflags", "+faststart",
            ])
            .arg(&aud_full)
            .status()
            .is_ok_and(|s| s.success());
        assert!(v_ok && a_ok, "ffmpeg failed to synthesize test media");

        let v_bytes = std::fs::read(&vid_full).unwrap();
        let a_bytes = std::fs::read(&aud_full).unwrap();
        let v_total = v_bytes.len() as u64;
        let v_half = (v_total * 2 / 3).max(150 * 1024).min(v_total);

        // Simulate a paused multi-connection sparse `.part` where only [0..v_half) is verified.
        let dest = tmp.path().join("Sample.mp4");
        let v_part = with_suffix(&dest, ".part");
        let mut sparse = vec![0u8; v_bytes.len()];
        sparse[..v_half as usize].copy_from_slice(&v_bytes[..v_half as usize]);
        std::fs::write(&v_part, &sparse).unwrap();
        let meta = serde_json::json!({
            "url": "https://example.com/Sample.mp4",
            "total": v_total,
            "etag": "\"abc\"",
            "last_modified": null,
            "segments": [[v_half, v_total]],
        });
        std::fs::write(with_suffix(&dest, ".part.json"), serde_json::to_vec(&meta).unwrap()).unwrap();

        // 1) Partial thumbnail extraction reads ONLY the verified prefix and yields a 144x80 PNG.
        let png = extract_verified_prefix_png(&dest, None).expect("partial mp4 thumbnail should extract");
        let img = image::load_from_memory(&png).expect("valid png");
        assert_eq!((img.width(), img.height()), (144, 80));

        // 2) Live MPV playback discovered via system PATH (not just managed tools dir!).
        let player = find_player();
        if Path::new("/usr/bin/mpv").is_file() {
            assert_eq!(player.as_ref().map(|(n, _)| n.as_str()), Some("mpv"), "find_player must discover /usr/bin/mpv");
        }
        if let Some((ref name, ref mpv)) = player
            && name == "mpv"
        {
            let v_ranges = DownloadedRanges::from_remaining(v_total, &[[v_half, v_total]]);
            let mut a_ranges = DownloadedRanges::new(Some(a_bytes.len() as u64));
            a_ranges.mark_complete(a_bytes.len() as u64);
            let tracks = vec![
                PreviewTrack::from_paused(true, dest.clone(), "mp4".into(), v_ranges),
                PreviewTrack::from_paused(false, aud_full.clone(), "m4a".into(), a_ranges),
            ];
            let cancel = CancellationToken::new();
            let srv = start_server(tracks, cancel.clone()).await.unwrap();
            let status = tokio::process::Command::new(mpv)
                .args([
                    "--vo=null",
                    "--ao=null",
                    "--no-config",
                    "--end=0.5",
                    "--msg-level=all=error",
                    &format!("--audio-file={}", srv.audio_urls[0]),
                    &srv.video_url,
                ])
                .status()
                .await
                .unwrap();
            cancel.cancel();
            assert!(status.success(), "mpv failed to play dual-track preview: {status}");
        }
    }

    #[tokio::test]
    async fn large_1080p_pipe_never_deadlocks_and_trailing_moov_mp4_extracts_thumb() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();

        // 1) 4+ MiB 1080p faststart MP4 piped into FFmpeg must complete rapidly without pipe deadlock.
        let hd_mp4 = tmp.path().join("hd1080.mp4");
        let ok = std::process::Command::new(&ffmpeg)
            .args([
                "-v", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=3",
                "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "14000k",
                "-movflags", "+faststart",
            ])
            .arg(&hd_mp4)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "failed to synthesize 1080p test video");
        let hd_bytes = std::fs::read(&hd_mp4).unwrap();
        assert!(hd_bytes.len() >= 4 * 1024 * 1024, "test video should be >= 4 MiB, got {}", hd_bytes.len());

        let dest_hd = tmp.path().join("Big1080.mp4");
        std::fs::write(with_suffix(&dest_hd, ".part"), &hd_bytes).unwrap();
        let meta_hd = serde_json::json!({
            "url": "https://example.com/Big1080.mp4",
            "total": hd_bytes.len() as u64,
            "etag": "\"hd\"",
            "last_modified": null,
            "segments": [],
        });
        std::fs::write(with_suffix(&dest_hd, ".part.json"), serde_json::to_vec(&meta_hd).unwrap()).unwrap();
        let t0 = std::time::Instant::now();
        let png = extract_verified_prefix_png(&dest_hd, None).expect("4 MiB 1080p thumbnail must succeed without deadlock");
        assert!(t0.elapsed() < Duration::from_secs(4), "1080p extraction took too long: {:?}", t0.elapsed());
        let img = image::load_from_memory(&png).unwrap();
        assert_eq!((img.width(), img.height()), (144, 80));

        // 2) Non-faststart MP4 (`moov` at EOF) with verified head + verified tail and zero-filled middle.
        let tail_mp4 = tmp.path().join("tail_moov.mp4");
        let ok_tail = std::process::Command::new(&ffmpeg)
            .args([
                "-v", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=4",
                "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "1500k",
            ])
            .arg(&tail_mp4)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok_tail);
        let tail_bytes = std::fs::read(&tail_mp4).unwrap();
        let total = tail_bytes.len() as u64;
        let head_len = (256 * 1024u64).min(total / 3);
        let tail_start = total.saturating_sub(128 * 1024).max(head_len + 1024);
        assert!(head_len < tail_start);

        let dest_tail = tmp.path().join("TrailingMoov.mp4");
        let mut sparse = vec![0u8; tail_bytes.len()];
        sparse[..head_len as usize].copy_from_slice(&tail_bytes[..head_len as usize]);
        sparse[tail_start as usize..].copy_from_slice(&tail_bytes[tail_start as usize..]);
        std::fs::write(with_suffix(&dest_tail, ".part"), &sparse).unwrap();
        let meta_tail = serde_json::json!({
            "url": "https://example.com/TrailingMoov.mp4",
            "total": total,
            "etag": "\"tail\"",
            "last_modified": null,
            "segments": [[head_len, tail_start]],
        });
        std::fs::write(with_suffix(&dest_tail, ".part.json"), serde_json::to_vec(&meta_tail).unwrap()).unwrap();

        let png_tail = extract_partial_video_png(dest_tail, None)
            .await
            .expect("non-faststart MP4 with verified head+tail should extract thumbnail");
        let img_tail = image::load_from_memory(&png_tail).unwrap();
        assert_eq!((img_tail.width(), img_tail.height()), (144, 80));

        // 3) Paused multi-track with ONLY audio downloaded (no verified video track) must NOT be treated as playable video.
        let dest_aud_only = tmp.path().join("AudioOnlyPaused.mp4");
        let audio_track = tmp.path().join("AudioOnlyPaused.mp4.sdm-a-140.m4a");
        std::fs::write(&audio_track, vec![1u8; 128 * 1024]).unwrap();
        assert!(!has_playable_paused_video(&dest_aud_only), "audio-only paused track must not count as playable video");
        let resolved = resolve_preview_tracks(&dest_aud_only, None, None);
        assert!(resolved.first().filter(|t| t.is_video).is_none());
    }

    #[tokio::test]
    async fn preview_continues_serving_after_track_rename_and_merge_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let track_final = tmp.path().join("Video.mp4.sdm-v-299.mp4");
        let track_part = with_suffix(&track_final, ".part");
        let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
        std::fs::write(&track_part, &payload).unwrap();

        let stats = Arc::new(Stats::default());
        stats.set_total(payload.len() as u64);
        stats.mark_range(0, 2048);
        let dl_cancel = CancellationToken::new();
        let handle = engine::TrackHandle {
            is_video: true,
            is_hls: false,
            path: track_final.clone(),
            ext: "mp4".into(),
            lang: None,
            stats: stats.clone(),
        };
        let track = PreviewTrack::from_active(handle, dl_cancel);
        let srv_cancel = CancellationToken::new();
        let srv = start_server(vec![track], srv_cancel.clone()).await.unwrap();

        // Stage 1: Downloading (.part exists, first 2048 bytes verified)
        let (hdr1, b1) = http_get(srv.port, &format!("/{}/v", srv.token), Some("bytes=0-1023")).await;
        assert!(hdr1.starts_with("HTTP/1.1 206"), "got {hdr1}");
        assert_eq!(b1, &payload[0..1024]);

        // Stage 2: Track finishes (renamed .part -> track_final, marked complete)
        std::fs::rename(&track_part, &track_final).unwrap();
        stats.mark_complete(payload.len() as u64);
        let (hdr2, b2) = http_get(srv.port, &format!("/{}/v", srv.token), Some("bytes=1024-2047")).await;
        assert!(hdr2.starts_with("HTTP/1.1 206"), "got {hdr2}");
        assert_eq!(b2, &payload[1024..2048]);

        // Stage 3: Final YouTube mux deletes temporary track file from disk
        std::fs::remove_file(&track_final).unwrap();
        assert!(!track_final.exists() && !track_part.exists());
        let (hdr3, b3) = http_get(srv.port, &format!("/{}/v", srv.token), Some("bytes=2048-3071")).await;
        assert!(hdr3.starts_with("HTTP/1.1 206"), "got {hdr3}");
        assert_eq!(b3, &payload[2048..3072], "open file descriptor must keep serving after merge cleanup");

        srv_cancel.cancel();
    }

    #[tokio::test]
    async fn active_hls_fmp4_streams_growing_without_stall_and_continues_on_new_segments() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let vid_full = tmp.path().join("fmp4_v.mp4");
        let aud_full = tmp.path().join("fmp4_a.m4a");

        // Synthesize fragmented MP4 video + AAC fMP4 audio (matching YouTube VisionOS HLS).
        let v_ok = std::process::Command::new(&ffmpeg)
            .args([
                "-v", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=4",
                "-c:v", "libx264", "-preset", "ultrafast", "-g", "30", "-b:v", "1200k",
                "-movflags", "+frag_keyframe+empty_moov+default_base_moof",
            ])
            .arg(&vid_full)
            .status()
            .is_ok_and(|s| s.success());
        let a_ok = std::process::Command::new(&ffmpeg)
            .args([
                "-v", "error", "-y",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=4",
                "-c:a", "aac", "-b:a", "128k",
                "-movflags", "+frag_keyframe+empty_moov+default_base_moof",
            ])
            .arg(&aud_full)
            .status()
            .is_ok_and(|s| s.success());
        assert!(v_ok && a_ok, "ffmpeg failed to synthesize fMP4 test tracks");

        let v_bytes = std::fs::read(&vid_full).unwrap();
        let a_bytes = std::fs::read(&aud_full).unwrap();
        let v_split = v_bytes.len() / 2;
        let a_split = a_bytes.len() / 2;

        let v_path = tmp.path().join("LiveHls.mp4.sdm-v-312.mp4");
        let a_path = tmp.path().join("LiveHls.mp4.sdm-a-234.m4a");
        let v_part = with_suffix(&v_path, ".part");
        let a_part = with_suffix(&a_path, ".part");
        std::fs::write(&v_part, &v_bytes[..v_split]).unwrap();
        std::fs::write(&a_part, &a_bytes[..a_split]).unwrap();

        // Populate exact full `total` (just like `youtube_clen` on YouTube HLS!) with `is_hls: true`.
        let v_stats = Arc::new(Stats::default());
        v_stats.set_total(v_bytes.len() as u64);
        v_stats.mark_range(0, v_split as u64);
        let a_stats = Arc::new(Stats::default());
        a_stats.set_total(a_bytes.len() as u64);
        a_stats.mark_range(0, a_split as u64);

        let dl_cancel = CancellationToken::new();
        let tracks = vec![
            PreviewTrack::from_active(
                engine::TrackHandle {
                    is_video: true,
                    is_hls: true,
                    path: v_path.clone(),
                    ext: "mp4".into(),
                    lang: None,
                    stats: v_stats.clone(),
                },
                dl_cancel.clone(),
            ),
            PreviewTrack::from_active(
                engine::TrackHandle {
                    is_video: false,
                    is_hls: true,
                    path: a_path.clone(),
                    ext: "m4a".into(),
                    lang: Some("en".into()),
                    stats: a_stats.clone(),
                },
                dl_cancel.clone(),
            ),
        ];
        let srv_cancel = CancellationToken::new();
        let srv = start_server(tracks, srv_cancel.clone()).await.unwrap();

        // First verify HEAD advertises `Accept-Ranges: none` and omits `Content-Length`
        // (so MPV never pre-scans future `moof` fragments across the full file).
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        let req = format!("HEAD /{}/v HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", srv.token);
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head_raw = Vec::new();
        s.read_to_end(&mut head_raw).await.unwrap();
        let head_str = String::from_utf8_lossy(&head_raw);
        assert!(head_str.starts_with("HTTP/1.1 200"), "got {head_str}");
        assert!(head_str.contains("Accept-Ranges: none"), "active HLS must advertise Accept-Ranges: none, got {head_str}");
        assert!(!head_str.contains("Content-Length:"), "active HLS must omit Content-Length, got {head_str}");

        // Stream the remaining second half of both tracks asynchronously while MPV plays!
        let (vp_bg, ap_bg, vs_bg, as_bg, vb_bg, ab_bg) = (
            v_part.clone(),
            a_part.clone(),
            v_stats.clone(),
            a_stats.clone(),
            v_bytes.clone(),
            a_bytes.clone(),
        );
        let feeder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let mut vf = std::fs::OpenOptions::new().append(true).open(&vp_bg).unwrap();
            std::io::Write::write_all(&mut vf, &vb_bg[v_split..]).unwrap();
            vs_bg.mark_range(0, vb_bg.len() as u64);
            vs_bg.mark_complete(vb_bg.len() as u64);

            let mut af = std::fs::OpenOptions::new().append(true).open(&ap_bg).unwrap();
            std::io::Write::write_all(&mut af, &ab_bg[a_split..]).unwrap();
            as_bg.mark_range(0, ab_bg.len() as u64);
            as_bg.mark_complete(ab_bg.len() as u64);
        });

        // Verify real MPV plays cleanly past the initial half into the newly arrived fragments!
        if let Some((ref name, ref mpv)) = find_player()
            && name == "mpv"
        {
            let t0 = std::time::Instant::now();
            let status = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new(mpv)
                    .args([
                        "--vo=null",
                        "--ao=null",
                        "--no-config",
                        "--end=3.0",
                        "--msg-level=all=error",
                        &format!("--audio-file={}", srv.audio_urls[0]),
                        &srv.video_url,
                    ])
                    .status(),
            )
            .await
            .expect("mpv must not stall waiting on active HLS fMP4")
            .unwrap();
            assert!(status.success(), "mpv failed on active growing HLS fMP4: {status}");
            assert!(t0.elapsed() < Duration::from_secs(8), "active HLS preview took too long: {:?}", t0.elapsed());
        }
        feeder.await.unwrap();
        srv_cancel.cancel();
    }

    #[tokio::test]
    #[ignore]
    async fn bench_preview_throughput_overhead() {
        use std::time::Instant;
        // 48 MiB payload served over localhost with Range support (16 connections).
        let payload = Arc::new(vec![0x5Au8; 48 * 1024 * 1024]);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let p_srv = payload.clone();
        let srv_tok = CancellationToken::new();
        let srv_tok_bg = srv_tok.clone();
        tokio::spawn(async move {
            loop {
                let conn = tokio::select! {
                    _ = srv_tok_bg.cancelled() => break,
                    r = listener.accept() => match r { Ok((s, _)) => s, Err(_) => break },
                };
                let data = p_srv.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(conn);
                    let mut req = String::new();
                    if r.read_line(&mut req).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut range: Option<ByteRange> = None;
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("range")
                        {
                            range = parse_range_header(v);
                        }
                    }
                    let mut s = r.into_inner();
                    let total = data.len() as u64;
                    let (start, end) = match range {
                        Some(ByteRange::FromTo(a, Some(b))) => (a, b.min(total - 1)),
                        Some(ByteRange::FromTo(a, None)) => (a, total - 1),
                        _ => (0, total - 1),
                    };
                    let len = end - start + 1;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\nETag: \"bench\"\r\nConnection: close\r\n\r\n"
                    );
                    if s.write_all(hdr.as_bytes()).await.is_ok() {
                        let _ = s.write_all(&data[start as usize..=end as usize]).await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let url = format!("http://127.0.0.1:{port}/video.mp4");

        // Run 1: Normal download (preview OFF)
        let tmp1 = tempfile::tempdir().unwrap();
        let dest1 = tmp1.path().join("normal.mp4");
        let stats1 = Arc::new(Stats::default());
        let c1 = CancellationToken::new();
        let mut req1 = engine::Request::new(&url, engine::Target::File(dest1));
        req1.connections = 16;
        let t0 = Instant::now();
        engine::download(&client, &req1, &stats1, &c1).await.unwrap();
        let dt_normal = t0.elapsed();

        // Run 2: Download with active preview server + live sequential consumer
        let tmp2 = tempfile::tempdir().unwrap();
        let dest2 = tmp2.path().join("preview.mp4");
        let stats2 = Arc::new(Stats::default());
        let c2 = CancellationToken::new();
        let track = PreviewTrack::from_single_active(dest2.clone(), stats2.clone(), c2.clone());
        let pv_cancel = CancellationToken::new();
        let pv_srv = start_server(vec![track], pv_cancel.clone()).await.unwrap();

        let pv_port = pv_srv.port;
        let pv_path = format!("/{}/v", pv_srv.token);
        let reader_task = tokio::spawn(async move {
            let mut s = TcpStream::connect(("127.0.0.1", pv_port)).await.unwrap();
            let req = format!("GET {pv_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-4194303\r\n\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf).await;
            buf.len()
        });

        let mut req2 = engine::Request::new(&url, engine::Target::File(dest2));
        req2.connections = 16;
        let t1 = Instant::now();
        engine::download(&client, &req2, &stats2, &c2).await.unwrap();
        let dt_preview = t1.elapsed();
        let read_bytes = reader_task.await.unwrap();
        pv_cancel.cancel();
        srv_tok.cancel();

        let mb = payload.len() as f64 / (1024.0 * 1024.0);
        println!(
            "BENCH 48 MiB (16 conns): normal={:.1}ms ({:.1} MiB/s) | preview_on={:.1}ms ({:.1} MiB/s, streamed {} bytes)",
            dt_normal.as_secs_f64() * 1000.0,
            mb / dt_normal.as_secs_f64(),
            dt_preview.as_secs_f64() * 1000.0,
            mb / dt_preview.as_secs_f64(),
            read_bytes,
        );
        assert!(read_bytes >= 4 * 1024 * 1024);
    }

    #[tokio::test]
    #[ignore = "manual benchmark"]
    async fn bench_batch4_paused_video_thumbs_dir_scans() {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path();
        for i in 0..5000 {
            let _ = std::fs::File::create(dl_dir.join(format!("unrelated_{i:04}.dat")));
        }
        let mut dests = Vec::with_capacity(50);
        for i in 0..50 {
            let dest = dl_dir.join(format!("paused_{i:02}.mp4"));
            let tr_part = dl_dir.join(format!("paused_{i:02}.mp4.sdm-v.312.mp4.part"));
            let tr_hls = dl_dir.join(format!("paused_{i:02}.mp4.sdm-v.312.mp4.hls.json"));
            std::fs::write(&tr_part, vec![0u8; 32 * 1024]).unwrap();
            std::fs::write(
                &tr_hls,
                format!(
                    "{{\"key\":\"ytdlp:vid{i:08}:312:v\",\"total_segs\":10,\"next_seg\":1,\"written\":32768,\"init_bytes\":0,\"media_done\":1,\"media_bytes\":32768,\"media_secs\":2.0}}"
                ),
            )
            .unwrap();
            dests.push((dest, format!("https://www.youtube.com/watch?v=vid{i:08}")));
        }

        let t0 = std::time::Instant::now();
        let idx = Arc::new(ytdlp::DirTrackIndex::scan(dl_dir));
        for (dest, url) in &dests {
            let _ = extract_partial_video_png_owned(
                dest.clone(),
                Vec::new(),
                false,
                Some(url.clone()),
                Some(Arc::clone(&idx)),
                None,
            )
            .await;
        }
        let dt = t0.elapsed();
        eprintln!(
            "[BENCH paused_video_thumbs 50videos/5000files] time={:.3}ms",
            dt.as_secs_f64() * 1000.0
        );
    }

    #[tokio::test]
    async fn partial_video_thumbnail_enforces_ownership_and_reuses_dir_index() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Generate a tiny real faststart MP4 video (>= 128 KiB so prefix extraction triggers).
        let dest = dir.join("owned.mp4");
        let track_v = dir.join("owned.mp4.sdm-v.312.mp4");
        let track_part = with_suffix(&track_v, ".part");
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
            .arg(&track_part)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg sample generation failed");
        let file_len = std::fs::metadata(&track_part).unwrap().len();
        assert!(file_len >= 128 * 1024, "sample must be >= 128 KiB, got {file_len}");

        let url_a = "https://www.youtube.com/watch?v=123456789ab";
        let url_b = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        std::fs::write(
            with_suffix(&track_v, ".part.json"),
            format!(
                "{{\"url\":\"ytdlp:123456789ab:312:v\",\"total\":{file_len},\"segments\":[]}}"
            ),
        )
        .unwrap();

        let idx = Arc::new(ytdlp::DirTrackIndex::scan(dir));

        // 1. Foreign video ID MUST return None (never leak another video's thumbnail!).
        let foreign = extract_partial_video_png_owned(
            dest.clone(),
            Vec::new(),
            false,
            Some(url_b.into()),
            Some(Arc::clone(&idx)),
            None,
        )
        .await;
        assert!(foreign.is_none(), "foreign video ID must not extract thumbnail");

        // 2. Invalid explicit temp_tracks (filtered to empty with explicit=true) MUST return None!
        let invalid_explicit = extract_partial_video_png_owned(
            dest.clone(),
            Vec::new(),
            true,
            Some(url_a.into()),
            Some(Arc::clone(&idx)),
            None,
        )
        .await;
        assert!(invalid_explicit.is_none(), "invalid explicit temp_tracks must not fall back to legacy discovery");

        // 3. Matching owned video with shared DirTrackIndex extracts a valid 144x80 PNG.
        let valid = extract_partial_video_png_owned(
            dest,
            vec!["owned.mp4.sdm-v.312.mp4".into()],
            true,
            Some(url_a.into()),
            Some(Arc::clone(&idx)),
            None,
        )
        .await
        .expect("owned paused video should extract 144x80 PNG");
        let img = image::load_from_memory(&valid).unwrap();
        assert_eq!((img.width(), img.height()), (144, 80));
    }

    #[tokio::test]
    async fn paused_bare_dest_without_metadata_is_rejected_while_single_stream_and_completed_temp_tracks_work() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Synthesize a valid faststart MP4 (>= 128 KiB).
        let sample = dir.join("sample_src.mp4");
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
            .arg(&sample)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg sample generation failed");
        let len = std::fs::metadata(&sample).unwrap().len();
        assert!(len >= 128 * 1024);

        // Case 1: Foreign bare `dest` MP4 with NO recovery metadata at all.
        let bare_dest = dir.join("unrelated.mp4");
        std::fs::copy(&sample, &bare_dest).unwrap();
        let url_yt = "https://www.youtube.com/watch?v=123456789ab";

        // 1a. Rejected / missing explicit temp track -> MUST reject bare `dest`.
        let rejected_explicit = vec!["unrelated.mp4.sdm-v.999.mp4".to_string()];
        assert!(
            !has_playable_paused_video_owned(
                &bare_dest,
                ytdlp::TrackOwnership::Explicit(&rejected_explicit),
                Some(url_yt),
                None,
            ),
            "rejected explicit temp track must not fall back to bare dest"
        );
        assert!(
            resolve_preview_tracks_owned(
                &bare_dest,
                ytdlp::TrackOwnership::Explicit(&rejected_explicit),
                Some(url_yt),
                None,
                None,
            )
            .is_empty(),
            "playback resolver must not select bare dest for rejected explicit temp track"
        );
        assert!(
            extract_partial_video_png_owned(
                bare_dest.clone(),
                rejected_explicit,
                true,
                Some(url_yt.into()),
                None,
                None,
            )
            .await
            .is_none(),
            "thumbnail extractor must reject bare dest for rejected explicit temp track"
        );

        // 1b. Explicitly empty ownership (`temp_tracks_explicit = true, []`) -> MUST reject bare `dest`.
        assert!(
            !has_playable_paused_video_owned(&bare_dest, ytdlp::TrackOwnership::Explicit(&[]), Some(url_yt), None),
            "explicitly empty ownership must not fall back to bare dest"
        );
        assert!(
            resolve_preview_tracks_owned(&bare_dest, ytdlp::TrackOwnership::Explicit(&[]), Some(url_yt), None, None)
                .is_empty(),
            "playback resolver must reject bare dest for explicitly empty ownership"
        );
        assert!(
            extract_partial_video_png_owned(bare_dest.clone(), Vec::new(), true, Some(url_yt.into()), None, None)
                .await
                .is_none(),
            "thumbnail extractor must reject bare dest for explicitly empty ownership"
        );

        // 1c. Legacy ownership with bare `dest` and NO `.part.json`/`.hls.json` -> MUST also reject bare `dest`.
        assert!(
            !has_playable_paused_video_owned(&bare_dest, ytdlp::TrackOwnership::Legacy, Some(url_yt), None),
            "legacy paused download must not treat bare dest without recovery metadata as owned"
        );
        assert!(
            extract_partial_video_png_owned(bare_dest, Vec::new(), false, Some(url_yt.into()), None, None)
                .await
                .is_none(),
            "thumbnail extractor must reject bare dest without recovery metadata"
        );

        // Case 2: Legitimate single-stream paused HTTP video (`.part` + `.part.json`) -> MUST work.
        let single_dest = dir.join("single_http.mp4");
        let single_url = "https://example.com/videos/single_http.mp4";
        std::fs::copy(&sample, with_suffix(&single_dest, ".part")).unwrap();
        std::fs::write(
            with_suffix(&single_dest, ".part.json"),
            format!(r#"{{"url":"{single_url}","total":{len},"segments":[]}}"#),
        )
        .unwrap();
        assert!(
            has_playable_paused_video_owned(&single_dest, ytdlp::TrackOwnership::Legacy, Some(single_url), None),
            "legitimate single-stream paused HTTP video must remain playable"
        );
        assert_eq!(
            resolve_preview_tracks_owned(&single_dest, ytdlp::TrackOwnership::Legacy, Some(single_url), None, None)
                .len(),
            1
        );
        let single_png = extract_partial_video_png_owned(
            single_dest,
            Vec::new(),
            false,
            Some(single_url.into()),
            None,
            None,
        )
        .await
        .expect("legitimate single-stream paused HTTP video must extract thumbnail");
        let single_img = image::load_from_memory(&single_png).unwrap();
        assert_eq!((single_img.width(), single_img.height()), (144, 80));

        // Case 3: Legitimate completed temporary video track alongside paused audio -> MUST work.
        let multi_dest = dir.join("multi_done_v.mp4");
        let temp_v = dir.join("multi_done_v.mp4.sdm-v.312.mp4");
        let temp_a = dir.join("multi_done_v.mp4.sdm-a.234.m4a");
        std::fs::copy(&sample, &temp_v).unwrap();
        std::fs::File::create(with_suffix(&temp_a, ".part")).unwrap().set_len(65536).unwrap();
        std::fs::write(
            with_suffix(&temp_a, ".part.json"),
            r#"{"url":"ytdlp:123456789ab:234:a","total":65536,"segments":[[16384,65536]]}"#,
        )
        .unwrap();
        let owned = vec![
            "multi_done_v.mp4.sdm-v.312.mp4".to_string(),
            "multi_done_v.mp4.sdm-a.234.m4a".to_string(),
        ];
        assert!(
            has_playable_paused_video_owned(&multi_dest, ytdlp::TrackOwnership::Explicit(&owned), Some(url_yt), None),
            "legitimate completed temporary video track must remain playable"
        );
        let resolved = resolve_preview_tracks_owned(
            &multi_dest,
            ytdlp::TrackOwnership::Explicit(&owned),
            Some(url_yt),
            None,
            None,
        );
        assert_eq!(resolved.len(), 2);
        assert!(resolved[0].is_video);
        let multi_png = extract_partial_video_png_owned(
            multi_dest,
            owned,
            true,
            Some(url_yt.into()),
            None,
            None,
        )
        .await
        .expect("legitimate completed temporary video track must extract thumbnail");
        let multi_img = image::load_from_memory(&multi_png).unwrap();
        assert_eq!((multi_img.width(), multi_img.height()), (144, 80));
    }

    #[tokio::test]
    async fn preview_reused_buffer_streams_exact_bytes_across_known_total_and_growing_hls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = tempfile::tempdir().unwrap();
        let total = 700 * 1024usize; // crosses 256 KiB chunk boundaries with non-aligned tail
        let payload: Vec<u8> = (0..total).map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8).collect();
        let path = tmp.path().join("pattern.mp4");
        let part = tmp.path().join("pattern.mp4.part");
        std::fs::write(&part, &payload).unwrap();
        std::fs::write(
            tmp.path().join("pattern.mp4.part.json"),
            format!(r#"{{"url":"http://example.invalid/pattern.mp4","total":{total},"segments":[]}}"#),
        )
        .unwrap();

        // 1) Known-total Case 1: full 200 OK and mid-file 206 Range crossing chunk boundaries.
        let tracks = resolve_preview_tracks(&path, None, None);
        assert_eq!(tracks.len(), 1);
        let cancel = CancellationToken::new();
        let srv = start_server(tracks, cancel.clone()).await.unwrap();

        let fetch_body = |port: u16, token: String, range: Option<String>| async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let range_line = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
            let req = format!("GET /{token}/v HTTP/1.1\r\nHost: 127.0.0.1\r\n{range_line}Connection: close\r\n\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            s.read_to_end(&mut raw).await.unwrap();
            let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            (String::from_utf8_lossy(&raw[..split]).into_owned(), raw[split + 4..].to_vec())
        };

        let (hdr_full, body_full) = fetch_body(srv.port, srv.token.clone(), None).await;
        assert!(hdr_full.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(body_full, payload);

        let r_start = 123_456usize;
        let r_end = 612_345usize;
        let (hdr_range, body_range) =
            fetch_body(srv.port, srv.token.clone(), Some(format!("bytes={r_start}-{r_end}"))).await;
        assert!(hdr_range.starts_with("HTTP/1.1 206 Partial Content"));
        assert_eq!(body_range, payload[r_start..=r_end]);
        cancel.cancel();

        // 2) Active growing HLS Case 2: first half available initially, second half arrives mid-stream.
        let hls_path = tmp.path().join("growing.mp4");
        let hls_part = tmp.path().join("growing.mp4.part");
        let half = 300 * 1024usize;
        std::fs::write(&hls_part, &payload[..half]).unwrap();
        let stats = Arc::new(Stats::default());
        let track_stats = Arc::new(Stats::default());
        track_stats.set_total(total as u64);
        track_stats.mark_range(0, half as u64);
        stats.set_tracks(vec![engine::TrackHandle {
            is_video: true,
            is_hls: true,
            path: hls_path.clone(),
            ext: "mp4".into(),
            lang: None,
            stats: track_stats.clone(),
        }]);
        let dl_cancel = CancellationToken::new();
        let hls_tracks = resolve_preview_tracks(&hls_path, Some(&stats), Some(&dl_cancel));
        assert_eq!(hls_tracks.len(), 1);
        let hls_cancel = CancellationToken::new();
        let hls_srv = start_server(hls_tracks, hls_cancel.clone()).await.unwrap();

        let writer_part = hls_part.clone();
        let writer_stats = track_stats.clone();
        let writer_payload = payload.clone();
        let appender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&writer_part).unwrap();
            f.write_all(&writer_payload[half..]).unwrap();
            f.flush().unwrap();
            writer_stats.mark_range(0, writer_payload.len() as u64);
            writer_stats.mark_complete(writer_payload.len() as u64);
        });

        let (hdr_hls, chunked_raw) = fetch_body(hls_srv.port, hls_srv.token.clone(), None).await;
        appender.await.unwrap();
        assert!(hdr_hls.starts_with("HTTP/1.1 200 OK"));
        assert!(hdr_hls.contains("Transfer-Encoding: chunked"));

        // Decode HTTP/1.1 chunked body and verify byte-for-byte identity across the growth boundary.
        let mut decoded = Vec::with_capacity(total);
        let mut pos = 0usize;
        loop {
            let crlf = chunked_raw[pos..].windows(2).position(|w| w == b"\r\n").unwrap();
            let sz = usize::from_str_radix(std::str::from_utf8(&chunked_raw[pos..pos + crlf]).unwrap().trim(), 16)
                .unwrap();
            pos += crlf + 2;
            if sz == 0 {
                break;
            }
            decoded.extend_from_slice(&chunked_raw[pos..pos + sz]);
            pos += sz + 2;
        }
        assert_eq!(decoded, payload);
        hls_cancel.cancel();
        dl_cancel.cancel();
    }
}
