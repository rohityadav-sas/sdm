# SDM - architecture (for whoever works on it next, human or AI)

Rust workspace with three crates, plus a browser extension that is compiled into the app. One shipped binary: `sdm`. It is the GUI, the browser's native-messaging host, and the install/update CLI.

```
crates/engine    the download engine (no UI, no globals); example `get` runs it from a terminal
crates/app       Slint UI + glue, IPC, native-messaging host mode, installer, self-updater (lib "sdm_app", bin "sdm")
crates/testkit   shared test support (dev-dependency of engine and app)
extension/       Chromium (MV3) WebExtension; embedded into the binary with include_bytes!
packaging/       .desktop, icons, install.sh, RPM spec
scripts/         install.sh, install.ps1, package-release.sh, pack-extension.sh
.github/workflows/ci.yml  tests on Linux/Windows; on a new version on main a release (platform ZIPs + SHA256SUMS) and an RPM
```

## engine (`crates/engine`)
Entry point: `engine::download(&Client, &Request, &Arc<Stats>, &CancellationToken) -> Result<Outcome>`.

- `engine::client()` builds the HTTP client: HTTP/1.1 only on purpose (HTTP/2 multiplexes everything over one TCP connection, which defeats multi-connection downloading), up to 10 redirects, connect/read timeouts.
- `Request { url, target, connections (1..=32, default 8), headers, limiter }`. `Target::Dir` picks the name from the server; `Target::File` is an exact path (resuming a known download). `headers` carries cookies/referer (credentials are dropped after a cross-origin redirect). `filename` is a preferred name (from the browser).
- `Stats` is shared atomics (downloaded, received, live connections) plus `Info` (final path, file name, total) once the server has been probed. The UI reads it; the engine never calls back.
- `Outcome::Done(path)` or `Outcome::Paused`.

Flow:
1. `probe.rs` sends `GET Range: bytes=0-` (HEAD is unreliable): size, range support, ETag, Last-Modified, file name. 416 means an empty file.
2. `state.rs` claims the target path: the one this URL already owns, else a free `name (N).ext`, reserved by creating its `.part.json` atomically. If partial data exists and the server no longer answers with ranges, the download fails with `Error::NoResume` and keeps the data.
3. Multi-connection path (`multi.rs`) when the server supports ranges and the size is known:
   - the file is preallocated; the initial split is `min(connections, total / 1 MiB)` segments (at least one),
   - each worker owns a byte range `Seg` and writes with positional writes from a 512 KiB buffer (flushed at least every 250 ms),
   - dynamic splitting: an idle worker takes half of the largest remaining segment (only if >= 512 KiB remain),
   - `Busy` (429/503 with `Retry-After` capped at 30 s) makes the worker give its segment back and exit, so the pool shrinks when a server limits connections (it grows back after 5 s without pushback; a worker that exhausts its retries also exits while others remain); other transient errors are retried up to `MAX_RETRIES`,
   - a 200 reply to a Range request (`RangeIgnored`) or a wrong `Content-Range` (`WrongRange`) is fatal,
   - state (`.part.json`: URL, size, ETag, Last-Modified, remaining ranges) is saved every 5 s and on pause; if URL, size or validators no longer match, the old partial data is not reused.
4. Fallback single-connection path (`single.rs`): unknown size or no range support.
5. `RateLimiter` (shared, bytes/s) can cap all downloads together.

Cancelling the token = pause (state is saved, `Outcome::Paused`). Any error leaves the partial data so a retry resumes. `engine::discard(dest)` deletes a partial.

## app (`crates/app`)
- `main.rs` handles browser native messaging, command-line options and GUI startup. It forwards URLs and show requests to an existing instance. On Linux, SDM uses native Wayland by default when `WAYLAND_DISPLAY` or `WAYLAND_SOCKET` is set and uses X11 on X11-only desktops. To use XWayland for a session, quit SDM completely and launch `SDM_NATIVE_WAYLAND=0 sdm` with an X display available.
- On Wayland, winit cannot tell whether an unfocused window is minimized or restore it directly. When asked to present that window, SDM hides and shows the same Slint component to create a new native surface. Downloads and dialog state stay in the running process. The compositor decides where the window appears and whether to focus it.
- `ui/*.slint`: all visuals, libadwaita-like (flat colours, boxed lists, sidebar). `theme.slint` holds the palette and follows the system light/dark setting, `components.slint` the widgets and the `Icons` global, `row.slint` a download row, `pages.slint` Preferences and Browser Extension, `overlays.slint` the New Download dialog and toast, `app.slint` the window, `types.slint` the shared enums/structs (`Status`, `FileKind`, `UpdateState`, `ExtState`, `DownloadItem`, ...). Icons are SVGs in `ui/icons`, recoloured at runtime. `build.rs` compiles the UI (fluent style) and bakes the fixed Chromium extension ID from `extension/EXTENSION_ID` into the binary.
- `app.rs` is the controller and the only glue. It owns the download list on the UI thread (`Item`, `State::{Queued, Running(Job), Paused, Done, Failed}`; a `Job` is stats + cancel token + task handle). Downloads run as tasks on a 2-worker tokio runtime and publish progress into `engine::Stats`; a UI timer, running only while something downloads, turns that into list rows (so idle CPU is zero). A finished task posts its result back with `slint::invoke_from_event_loop` (`Ctl::on_end`). Up to `max_active` (1-8, default 4) downloads run at once, the rest are `Queued`. Closing the window keeps downloading when "background mode" is on. The sidebar filters are a `slint::FilterModel` over one list (`App::install`). Clipboard goes through the window's own clipboard path in `app.slint`, which works on Wayland and X11.
- `ipc.rs`: local control channel (see below). `host.rs`: native-messaging host mode. `install.rs`: desktop integration. `update.rs`: self-update from GitHub Releases (one ZIP per platform plus `SHA256SUMS`. SDM verifies the archive before extracting its single executable and replacing the running copy). `store.rs`: settings and history as JSON. `sys.rs`: open files/folders, notifications. `format.rs`: text shown in the UI.

State lives in the data dir, `~/.config/sdm` (`SDM_DATA_DIR` overrides it): `settings.json`, `downloads.json` (may hold cookies, so it is written with restricted permissions), `sdm.sock` (Unix; a named pipe on Windows), `sdm.lock`, `host.log`, `extension/` (unpacked extension), `.last_update_check`.

## browser integration
Extension (`extension/common.js`, `background.js`) -> `connectNative("com.sdm.host")` -> the browser starts `sdm chrome-extension://<id>/` -> `host.rs` (stdin/stdout, 4-byte native-endian length + JSON, 1 MiB max) -> local socket `sdm.sock` -> the running app. The host starts the app if it is not running (`SDM_APP_PATH` overrides which executable).

- `ipc.rs` protocol: one JSON line request, one JSON line reply. Requests are `ping`, `show` (raise the window) and `add { url, headers, filename }`, tagged with a `source` (`extension` or `cli`). The socket is reachable only by the user, and `sdm.lock` makes sure a single app instance listens. Requests arrive on another thread and are executed on the UI thread (`dispatch_to_ui`).
- The browser's own download is cancelled only after SDM accepted it (`captureDownload`), and the cancelled entry is then erased from the browser's list.
- `sdm --install` (also "Set Up" on the Browser Extension page) writes the native-messaging manifests (Chromium `allowed_origins` uses the fixed extension ID; Windows uses HKCU registry keys), the desktop entry and icons on Linux, and unpacks the embedded extension into `<data dir>/extension`. `sdm --uninstall` undoes it.

## Testing and tooling
- Everything, as CI does: `cargo test --workspace` and `node --test extension/test/common.test.js`.
- Integration tests live in each crate's `tests/` directory; `crates/testkit` holds the shared test support.
- Engine from a terminal (benchmarking, debugging): `cargo run --release -p engine --example get -- [-d DIR] [-c N] [--limit MB/s] [-H 'Name: value'] [--discard] URL`.
- Screenshots without a display (software renderer): `cargo run -p sdm-app --example shot -- /tmp/shots`.
- Pack the extension for the Chrome Web Store: `scripts/pack-extension.sh` (writes `dist/sdm-chromium.zip`).
