# Changelog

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
