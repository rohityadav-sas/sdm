# Changelog

## v4.0.1

- **Windows 10/11 custom-frame click alignment**: Default Windows custom-frame mode to Slint's CPU software renderer (while still honoring explicit `SLINT_BACKEND` and `SDM_SYSTEM_TITLEBAR` overrides), eliminating the Windows 10 OpenGL/WGL `(8 px, 31 px)` non-client presentation offset on Intel and other WGL drivers without increasing binary size.
- **Windows custom header window controls**: Added matching Minimize and Maximize/Restore buttons (with tooltips) alongside Close in both the main window and standalone Video Download Options window on Windows, with centered dialog header titles, double-click-to-maximize, and deferred maximized/squared corner & resize-grip synchronization.
- **Reliable `Esc` dismissal for modal dialogs**: Fixed an animation-frame visibility race (`visible: root.open || root.p > 0.001`) that prevented `AddDialog` and other modal overlays from receiving keyboard focus on open, and restored main-window keyboard focus on close so `Ctrl+N` / `Esc` work consistently.

## v4.0.0

- **Breaking — Removed pre-4.0 legacy compatibility**:
  - Dropped legacy unrecorded track ownership (`TrackOwnership::Legacy`), directory-scanning fallback (`DirTrackIndex`, `discover_paused_tracks`), pre-3.0 `.sdm-v.<ext>` track adoption (`adopt_legacy_track`), empty legacy `.sdm-lock` cleanup, and tri-state `Option<Vec<String>>` track persistence. All multi-track downloads now use strict explicit `temp_tracks: Vec<String>` ownership with zero startup directory scans.
- **Complete software-renderer dynamic text coverage**: Wrapped the remaining 6 dynamic `Text` declarations in `overlays.slint` (playlist numbered titles, audio/subtitle selection counts, and video-tools setup modal status/badge labels) with `Theme.paint(...)`.
- **Win32 drag & Deno checksum hardening**: Unified `PointerExited` grab-state cleanup across all paths in `start_windows_nc_drag`, and tightened `parse_single_sha256` to require explicit `Algorithm : SHA256` in PowerShell Format-List files, reject conflicting duplicate hashes, and match strict BSD `SHA256 (...) =` / `SHA256 =` prefixes.

## v3.0.5

- **Reliable Windows frameless drag & 8-edge resize**: Bypass `winit 0.30.13`'s broken Windows `drag_window()` / `drag_resize_window()` (which passed a stack pointer address instead of packed `MAKELPARAM(x, y)` and left `dragging` permanently stuck when a drag didn't enter `WM_EXITSIZEMOVE`) with direct Win32 `ReleaseCapture` + `PostMessageW(WM_NCLBUTTONDOWN, ...)` for both the main window and standalone Video Download Options window.
- **Instant dynamic text repaints under Windows software rendering**: Work around a Slint 1.18.1 `SoftwareRenderer` + `ReusedBuffer` bug where `TextLayoutCache::sweep()` severed `PartialRenderer`'s dependency on idle `Text` elements (causing stale category headings and same-width sidebar counts), and always refresh sidebar stats immediately on standalone extension video/playlist submissions.
- **Windows Deno checksum & player spawn polish**: Parse Deno's Windows PowerShell `Get-FileHash | Format-List` `.sha256sum` format (`Hash : <hex>`) in `parse_single_sha256` alongside GNU and BSD formats, and apply `CREATE_NO_WINDOW` when spawning external preview players (`mpv`/`vlc`/`ffplay`) on Windows.

## v3.0.4

- **Windows software-renderer fallback**: Enable Slint's CPU software renderer (`renderer-software` + `software-renderer-systemfonts`) as an automatic fallback on Windows when hardware OpenGL 2.0+ is unavailable (such as RDP sessions, Basic Display Adapter, or VMs without GPU passthrough), while keeping GPU-accelerated FemtoVG on systems with OpenGL 2.0+.
- **Visible Windows startup errors**: Display a native Windows error dialog (`MessageBoxW`) if GUI startup ever fails outside `--background`, preventing silent exits.

## v3.0.3

- **Self-contained Windows builds**: Statically link the MSVC C runtime (`+crt-static`) in Windows releases so `sdm.exe` installs and runs cleanly on fresh Windows 10/11 systems without requiring the Visual C++ Redistributable (`VCRUNTIME140.dll`), with improved exit-code reporting in `install.ps1` and an automated PE import-table check in CI.
- **Auto-sorted download categories**: In Group by Type view, completed category cards (and items within each category/date section) automatically sort by most recently finished download while keeping `Active` pinned at the top.
- **Accurate offline errors**: Report `No internet connection` when no Wi-Fi, Ethernet, or USB tethering route is available (instead of `Can't find that server`).
- **Compact playlist header**: Prevent the playlist title/quality card in Playlist Download Options from stretching vertically so the entry list gets the full remaining height.

## v3.0.2

- **Generic video thumbnails across streaming sites**: The browser extension now discovers page posters (`<video poster>`, player container images/backgrounds, open Shadow DOM/iframe layouts, title-matched main-column posters, `og:image`/`twitter:image`/JSON-LD, and a bounded live video frame fallback when no poster exists) and forwards them to SDM's Video Download Options dialog and download list without duplicate fetches.
- **Cleaner generic video titles**: Automatically strips site-branding suffixes/prefixes derived from the hosting domain or `og:site_name` while preserving legitimate subtitles, and replaces long or opaque CDN URL tokens (`should_apply_title_hint`) with the cleaned page title.
- **Hotlink & format resilience**: Thumbnail fetches send a WebP/PNG/JPEG `Accept` header, strictly isolate cookies, and retry once without `Referer` on cross-origin `401`/`403` rejections.

## v3.0.1

- Linux and Windows releases now ship as smaller ZIP downloads. Quick Install verifies the archive, extracts SDM, and registers it with your desktop and browsers.
- **Upgrading from v3.0.0 or earlier?** Quit SDM and run [Quick Install](https://github.com/rohityadav-sas/sdm#-installation) once. Future in-app updates and `sdm --update` handle ZIPs automatically.
- Removed obsolete setup steps for the retired GNOME indicator and Firefox integration, and simplified the download grouping setting.

## v3.0.0

- **Preview incomplete videos**: Hover a downloading or paused video thumbnail and click Play to stream verified downloaded parts in MPV while SDM continues downloading (supports direct HTTP/DASH, dual-track video + audio without remuxing, and live growing HLS fMP4 via an on-demand token-authenticated localhost server with playback-aware download prioritization).
- **Instant thumbnails & media metadata**: Show thumbnails immediately for active, paused, and completed videos, audio, and images using cached PNGs, dialog/metadata thumbnails, and in-FFmpeg scaled frame extraction with bounded streaming limits and process-group timeouts.
- **Playlist downloads**: Paste a YouTube playlist URL to browse, select/deselect entries, choose quality, optionally create a subfolder and numbered filenames, and insert entries in one deduplicated batch.
- **Redesigned calm-cards UI & grouping**: Group downloads by Type or Date (`Today`, `Yesterday`, etc.) with animated collapsible sections, extension and quality (`1440p` / `2160p`) pills, video duration overlays, optional category subfolders, and an inline paste button.
- **Major speed, memory, and responsiveness optimizations**:
  - O(1) download and grouped-row indexing, active-only UI ticks, cached row formatting, collapsed-group row release, deferred background-mode updates, and a two-lane viewport-prioritized media scheduler so cached thumbnails appear instantly without waiting behind slow network fetches.
  - Header-only HLS pending progress restoration and streaming resume loading, async startup reconciliation with single-pass directory indexing, shared immutable metadata JSON buffers across quality options, dirty-checked background settings/history persistence, and reusable 256 KiB preview streaming buffers.
  - Dedicated OS HLS writer threads with 32 MiB byte-bounded queues (eliminating Tokio blocking-pool starvation under many concurrent HLS downloads), cancellation-safe FIFO bandwidth limiting, immediate multi-track failure recovery preserving track and audio-language ordering, and `opt-level = 2` release builds.
- **Hardened file safety & reliability**: Exclusive OS file locking across both HTTP and native HLS tracks, destination-relative temporary track ownership tracking, file-identity-bound asynchronous deletion, URL-verified HTTP partial cleanup, propagated HLS checkpoint errors across single- and multi-track downloads, and strict cookie isolation for unauthenticated YouTube streaming clients.

## v2.1.7

- Prevent multi-connection livelocks on stalled or failing servers by pausing worker ramping during failures or 0 B/s stalls and failing fast once retries are exhausted.
- Move HLS disk writes, flushes, and resume metadata checkpoints onto a dedicated background writer task, add repeated fresh-connection head-of-line hedges, and avoid pinning `TotalStabilizer` at `100%` when an earlier size estimate was smaller than the real download.
- Fix HLS progress accounting so winning hedges never wipe other in-flight sockets' bytes, skip saving/counting unresumable in-flight partials for YouTube HLS segments, reset `base_len` on HTTP `200` fallbacks, and propagate writer flush errors on pause.
- Preserve `Cookie` and `User-Agent` headers in `format_headers()` for native HTTP probes/downloads and forward per-format `cookies` fields returned by `yt-dlp`.

## v2.1.6

- Preserve full multi-connection speed on short-expiry signed URLs (such as AWS S3 `X-Amz-Expires=30`) by launching parallel open-ended range requests upfront, freezing late splits, adopting nearby dropped segments without re-opening HTTP requests, and automatically resuming when a refreshed link is clicked.
- Apply speed limit changes live to `yt-dlp` subprocess downloads (debounced respawn preserving progress without speed spikes) and share the global speed limit across concurrent `yt-dlp` and in-process downloads.

## v2.1.5

- Fix HTTP 403 errors on sibling-subdomain downloads (such as Google Gemini downloads on `contribution.usercontent.google.com`) by stopping the browser extension from leaking referrer host-only cookies.
- Eliminate Windows compiler warnings and prevent duplicate GitHub Actions release runs.

## v2.1.4

- Animate progress bar transitions smoothly (including large jumps) while keeping window resizing instant.

## v2.1.3

- Show canonical YouTube quality labels (such as `2160p` instead of `2000p` for `3000×2000` 3:2 videos) by propagating `qualityLabel` tiers from `adaptiveFormats` and matching sibling formats with identical dimensions.

## v2.1.2

- Fix the lingering busy cursor and delay when reopening SDM on GNOME while downloads continue in the background.
- Refresh the Linux desktop launcher for existing installations.

## v2.1.1

- Harden HTTP `416` and `206` range validation so incomplete or misaligned responses are never marked as completed downloads.
- Validate resume segment metadata against overlaps and out-of-bounds ranges while preserving valid unordered dynamic splits.
- Prevent concurrent same-URL download collisions with exclusive OS file locking and atomic no-overwrite file completion.
- Fix HLS playlist redirect resolution, segment resume truncation checks, and disk synchronization before updating or clearing recovery state.
- Move settings and download history persistence off the UI thread with serialized writes, shutdown flushing, and failure notifications, optimize Clear Completed to a single pass, and cap HLS size probing with adaptive sampling.

## v2.1.0

- Fix Video Download Options opening as a black screen or hanging on Linux XWayland while a download is running behind the browser.
- Cut main-window CPU usage during active downloads by removing continuous full-window progress bar repaints.
- Show standard 2160p/1440p/1080p/720p quality labels for ultrawide and portrait HLS streams.
- Fix multi-audio YouTube HLS downloads corrupting audio tracks or failing with write/mux errors when multiple languages share an itag.

## v2.0.12

- List YouTube video qualities in under a second using a fast native extractor with automatic yt-dlp fallback.
- Highlight and select the downloaded file when clicking Show in Folder on Linux, Windows, and macOS.
- Prioritize the default language audio track when choosing YouTube audio streams.

## v2.0.11

- Capture embedded video streams and subtitles from any website automatically.
- Select multiple audio tracks, video qualities, and subtitles with checkboxes.
- Show accurate video sizes up front without fluctuating totals during HLS downloads.
- Keep full multi-connection speed on resumed HLS downloads and near completion.
- Display specific post-download progress labels while merging or converting streams.
- Optimize HTTP connection pooling and buffering for full ISP speed utilization.
- Silence harmless browser extension tab errors on closed or prerendered tabs.

## v2.0.10

- Capture embedded HLS/DASH streams and subtitle tracks across websites.
- Add multi-audio and subtitle checkbox selection in Video Download Options.
- Stabilize HLS size probing, resume recovery, and tail download speeds.
- Fix an HLS resume bug that could drop downloads to a single connection.
