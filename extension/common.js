// Shared by the background script and the popup. Works with both the Chrome
// (callback) and Firefox (promise) flavours of the WebExtension APIs.
(function (root) {
  'use strict';

  const HOST = 'com.sdm.host';
  const DEFAULTS = { enabled: true, minSizeMB: 0 };
  const ERASE_BACKOFF_MS = [150, 300, 600];
  let idleDisconnectMs = 30000;
  const api = () => (typeof browser !== 'undefined' ? browser : chrome);
  const isPromiseApi = () => typeof browser !== 'undefined';
  let settingsCache = null;
  let nativePort = null;
  let idleTimer = null;
  const pendingNative = [];

  function consumeLastError() {
    try {
      const r = api().runtime;
      return r && r.lastError ? r.lastError : null;
    } catch (_) {
      return null;
    }
  }

  try {
    const st = api().storage;
    if (st && st.onChanged) {
      st.onChanged.addListener((changes, area) => {
        if (area !== 'local' || !settingsCache) return;
        for (const k of Object.keys(changes)) {
          settingsCache[k] = changes[k].newValue;
        }
      });
    }
  } catch (_) { /* ignore */ }

  // Invoke target[method](...args) and always return a Promise.
  function invoke(target, method, ...args) {
    if (isPromiseApi()) return Promise.resolve(target[method](...args));
    return new Promise((resolve, reject) => {
      target[method](...args, (result) => {
        const err = consumeLastError();
        if (err) reject(new Error(err.message));
        else resolve(result);
      });
    });
  }

  function call(ns, method, ...args) {
    return invoke(api()[ns], method, ...args);
  }

  function clearIdleTimer() {
    if (idleTimer !== null) {
      clearTimeout(idleTimer);
      idleTimer = null;
    }
  }

  function disconnectNative() {
    clearIdleTimer();
    const port = nativePort;
    nativePort = null;
    if (port) {
      try { port.disconnect(); } catch (_) { /* ignore */ }
    }
  }

  function scheduleIdleDisconnect() {
    clearIdleTimer();
    if (!nativePort || pendingNative.length > 0 || idleDisconnectMs <= 0) return;
    idleTimer = setTimeout(() => {
      idleTimer = null;
      if (pendingNative.length === 0) disconnectNative();
    }, idleDisconnectMs);
  }

  function openNativePort() {
    const rt = api().runtime;
    const port = rt.connectNative(HOST);
    port.onMessage.addListener((reply) => {
      const waiter = pendingNative.shift();
      if (waiter) waiter.resolve(reply);
      if (pendingNative.length === 0) scheduleIdleDisconnect();
    });
    port.onDisconnect.addListener(() => {
      const err = consumeLastError();
      const reason = (err && err.message) || (port.error && port.error.message) || 'Native host disconnected';
      if (nativePort === port) nativePort = null;
      clearIdleTimer();
      while (pendingNative.length > 0) {
        pendingNative.shift().reject(new Error(reason));
      }
    });
    nativePort = port;
    return port;
  }

  function sendNative(message) {
    const rt = api().runtime;
    if (!rt || typeof rt.connectNative !== 'function') {
      return invoke(rt, 'sendNativeMessage', HOST, message);
    }
    return new Promise((resolve, reject) => {
      clearIdleTimer();
      const post = (allowRetry) => {
        let port = nativePort || openNativePort();
        const waiter = { resolve, reject };
        pendingNative.push(waiter);
        try {
          port.postMessage(message);
        } catch (e) {
          const idx = pendingNative.indexOf(waiter);
          if (idx !== -1) pendingNative.splice(idx, 1);
          disconnectNative();
          if (allowRetry) {
            post(false);
          } else {
            reject(e);
          }
        }
      };
      post(true);
    });
  }

  function setIdleDisconnectMs(ms) {
    idleDisconnectMs = Math.max(0, Number(ms) || 0);
  }

  function getSettingsSync() {
    return settingsCache;
  }

  async function getSettings() {
    if (settingsCache) return settingsCache;
    try {
      const v = await invoke(api().storage.local, 'get', DEFAULTS);
      settingsCache = Object.assign({}, DEFAULTS, v || {});
    } catch (_) {
      settingsCache = Object.assign({}, DEFAULTS);
    }
    return settingsCache;
  }

  async function setSettings(patch) {
    if (settingsCache) Object.assign(settingsCache, patch);
    try {
      await invoke(api().storage.local, 'set', patch);
    } catch (_) { /* ignore */ }
  }

  // Browser Service Worker decryption streams exist only inside the tab's SW
  // (external fetches hit 404 on the origin server and pausing aborts them).
  const LOCAL_DECRYPT_URL_RE = /^https?:\/\/(?:[^/]+\.)?limewire\.com\/decrypt\//i;
  const DIRECT_DOWNLOAD_EXT_RE = /\.(?:zip|7z|rar|tar|gz|tgz|bz2|tbz2|xz|txz|zst|lz4|exe|msi|msix|dmg|pkg|deb|rpm|appimage|apk|xapk|iso|img|cab|whl|jar|xpi|crx|ova|ovf|vdi|vmdk|nupkg|flatpak|snap)$/i;
  const WEB_VIEWER_PATH_RE = /\/(?:blob|tree|commit|commits|compare|pull|issues|wiki|edit|blame)\//i;
  const BROWSER_MIME_RE = /^(?:image\/|(?:text\/html|application\/xhtml\+xml|multipart\/related|application\/x-mimearchive|message\/rfc822)(?:\s*;|$))/i;
  const BROWSER_EXT_RE = /\.(?:png|jpe?g|jpe|jfif|gif|webp|svgz?|avif|bmp|ico|cur|tiff?|heic|heif|jxl|apng|html?|xhtml|mhtml?|shtml)$/i;
  const CHROME_PDF_EXT_ID = 'mhjfbmdgcfjbbpaeojofohoefgiehjai';

  function isCapturableUrl(url) {
    return /^https?:\/\//i.test(url || '') && !LOCAL_DECRYPT_URL_RE.test(url);
  }

  function isBrowserAssetName(name) {
    return !!name && BROWSER_EXT_RE.test(basename(name).trim());
  }

  function isBrowserAssetUrl(url) {
    if (!url) return false;
    try {
      return BROWSER_EXT_RE.test(new URL(url).pathname);
    } catch (_) {
      return BROWSER_EXT_RE.test(String(url).split(/[?#]/)[0]);
    }
  }

  /**
   * Downloads the browser itself should handle (Save Image As, Save Page As,
   * inline images/HTML pages, Chrome's PDF viewer save, other extensions' saves).
   */
  function isBrowserHandledDownload(item) {
    if (!item) return false;
    if (item.byExtensionId) {
      let ownId = '';
      try { ownId = (api().runtime && api().runtime.id) || ''; } catch (_) { /* ignore */ }
      if (item.byExtensionId === CHROME_PDF_EXT_ID || (ownId && item.byExtensionId !== ownId)) {
        return true;
      }
    }
    if (item.mime && BROWSER_MIME_RE.test(String(item.mime).trim())) {
      return true;
    }
    if (item.filename) {
      return isBrowserAssetName(item.filename);
    }
    return isBrowserAssetUrl(item.finalUrl || item.url);
  }

  function isDirectDownloadLink(url, hasDownloadAttr, downloadFilename) {
    if (!isCapturableUrl(url)) return false;
    if (downloadFilename && isBrowserAssetName(downloadFilename)) return false;
    try {
      const pathname = new URL(url).pathname;
      if (hasDownloadAttr) {
        return !(!downloadFilename && BROWSER_EXT_RE.test(pathname));
      }
      if (WEB_VIEWER_PATH_RE.test(pathname) || BROWSER_EXT_RE.test(pathname)) return false;
      return DIRECT_DOWNLOAD_EXT_RE.test(pathname);
    } catch (_) {
      return false;
    }
  }

  async function cookieHeader(url) {
    try {
      const cookies = await invoke(api().cookies, 'getAll', { url });
      return (cookies || []).map((c) => c.name + '=' + c.value).join('; ');
    } catch (_) {
      return '';
    }
  }

  function basename(p) {
    if (!p) return '';
    return String(p).split(/[\\/]/).pop();
  }

  async function buildPayload(url, extra) {
    const headers = {};
    const cookie = await cookieHeader(url);
    if (cookie) headers['Cookie'] = cookie;
    if (extra && extra.referrer) headers['Referer'] = extra.referrer;
    if (typeof navigator !== 'undefined' && navigator.userAgent) headers['User-Agent'] = navigator.userAgent;
    const payload = { type: 'add', url, headers, source: 'extension' };
    if (extra && extra.filename) payload.filename = basename(extra.filename);
    if (extra && extra.intercept) payload.intercept = true;
    return payload;
  }

  async function remember(status) {
    await setSettings({ lastStatus: Object.assign({ at: Date.now() }, status) });
  }

  function sleep(ms) {
    return new Promise((r) => setTimeout(r, ms));
  }

  async function eraseAfterSettle(id, delayMs) {
    const dl = api().downloads;
    if (!dl || typeof dl.erase !== 'function') return;
    try { await call('downloads', 'erase', { id }); } catch (_) { /* ignore */ }
    if (delayMs === 0 || typeof dl.search !== 'function') return;
    const delays = typeof delayMs === 'number' && delayMs > 0 ? [delayMs] : ERASE_BACKOFF_MS;
    for (const ms of delays) {
      try {
        const found = await call('downloads', 'search', { id });
        const entry = Array.isArray(found) ? found[0] : null;
        if (!entry) return;
      } catch (_) { return; }
      await sleep(ms);
      try { await call('downloads', 'erase', { id }); } catch (_) { /* already erased */ }
    }
  }

  /**
   * Hand a browser download over to SDM.
   * Returns true when SDM accepted it and the browser's own download was cancelled.
   * Pauses the browser download immediately (unless already pre-paused by the
   * caller) and defers any `opts.suggest` callback until SDM accepts or declines
   * so Chrome cannot finalize small files before interception completes.
   */
  async function captureDownload(item, opts) {
    let suggested = false;
    const finishSuggest = () => {
      if (suggested || !opts || typeof opts.suggest !== 'function') return;
      suggested = true;
      try { opts.suggest(); } catch (_) { /* ignore */ }
    };

    let paused = !!(opts && opts.prePaused);
    const resumeIfPaused = async () => {
      if (!paused) return;
      try { await call('downloads', 'resume', item.id); } catch (_) { /* already finished/cancelled */ }
    };

    const settings = await getSettings();
    // Incognito downloads stay in the browser: SDM would write them to its history.
    if (!settings.enabled || item.incognito) {
      await resumeIfPaused();
      finishSuggest();
      return false;
    }
    if ((item.url && !isCapturableUrl(item.url)) || (item.finalUrl && !isCapturableUrl(item.finalUrl))) {
      await resumeIfPaused();
      finishSuggest();
      return false; // blob:, SW decrypt streams, etc. stay with the browser
    }
    if (isBrowserHandledDownload(item)) {
      await resumeIfPaused();
      finishSuggest();
      return false;
    }
    const url = (item.finalUrl && isCapturableUrl(item.finalUrl)) ? item.finalUrl : (item.url || '');
    if (!isCapturableUrl(url)) {
      await resumeIfPaused();
      finishSuggest();
      return false;
    }
    if (settings.minSizeMB > 0 && item.fileSize > 0 && item.fileSize < settings.minSizeMB * 1048576) {
      await resumeIfPaused();
      finishSuggest();
      return false;
    }

    if (!paused) {
      try {
        await call('downloads', 'pause', item.id);
        paused = true;
      } catch (_) {
        // A file the browser has already finished must not be fetched a second time.
        try {
          const [entry] = await call('downloads', 'search', { id: item.id });
          if (entry && entry.state === 'complete') {
            finishSuggest();
            return false;
          }
        } catch (_) { /* cannot tell: let SDM have it */ }
      }
    }

    const payload = await buildPayload(url, {
      referrer: item.referrer, filename: item.filename, intercept: true,
    });
    let reply;
    try {
      reply = await sendNative(payload);
    } catch (e) {
      await resumeIfPaused();
      finishSuggest();
      await remember({ ok: false, error: e && e.message ? e.message : String(e) });
      return false;
    }
    if (!reply || !reply.ok) {
      await resumeIfPaused();
      finishSuggest();
      await remember({ ok: false, error: (reply && reply.error) || 'SDM did not accept the download' });
      return false;
    }
    try { await call('downloads', 'cancel', item.id); } catch (_) { /* already finished/cancelled */ }
    finishSuggest();
    const delayMs = opts && typeof opts.eraseDelayMs === 'number' ? opts.eraseDelayMs : undefined;
    await eraseAfterSettle(item.id, delayMs);
    await remember({ ok: true, url });
    return true;
  }

  /** Direct link click intercepted before Chrome creates a download item. */
  async function captureClick(url, pageUrl, opts) {
    const settings = await getSettings();
    if (!settings.enabled || (opts && opts.incognito)) return false;
    if (!isCapturableUrl(url)) return false;
    const payload = await buildPayload(url, {
      referrer: pageUrl,
      filename: opts && opts.filename,
      intercept: true,
    });
    try {
      const reply = await sendNative(payload);
      const ok = !!(reply && reply.ok);
      await remember(ok ? { ok: true, url } : { ok: false, error: (reply && reply.error) || 'SDM did not accept the download' });
      return ok;
    } catch (e) {
      await remember({ ok: false, error: e && e.message ? e.message : String(e) });
      return false;
    }
  }

  /** "Download with SDM" from the right-click menu. */
  async function captureLink(url, pageUrl, opts) {
    if (!/^https?:\/\//i.test(url || '')) return false;
    if (opts && opts.incognito) return false;
    const payload = await buildPayload(url, { referrer: pageUrl });
    try {
      const reply = await sendNative(payload);
      const ok = !!(reply && reply.ok);
      await remember(ok ? { ok: true, url } : { ok: false, error: (reply && reply.error) || 'SDM did not accept the link' });
      return ok;
    } catch (e) {
      await remember({ ok: false, error: e && e.message ? e.message : String(e) });
      return false;
    }
  }

  async function ping() {
    try {
      const reply = await sendNative({ type: 'ping', source: 'extension' });
      return reply && reply.ok ? { ok: true, version: reply.version || '' } : { ok: false, error: (reply && reply.error) || 'No answer from SDM' };
    } catch (e) {
      return { ok: false, error: e && e.message ? e.message : String(e) };
    }
  }

  const exported = {
    HOST, DEFAULTS, getSettings, getSettingsSync, setSettings,
    isCapturableUrl, isBrowserHandledDownload, isDirectDownloadLink,
    captureDownload, captureClick, captureLink,
    ping, buildPayload, basename, disconnectNative, setIdleDisconnectMs,
  };
  if (typeof module !== 'undefined' && module.exports) module.exports = exported;
  root.SdmCommon = exported;
})(typeof globalThis !== 'undefined' ? globalThis : this);
