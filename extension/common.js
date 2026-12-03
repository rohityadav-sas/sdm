// Shared by the background script and the popup. Works with both the Chrome
// (callback) and Firefox (promise) flavours of the WebExtension APIs.
(function (root) {
  'use strict';

  const HOST = 'com.sdm.host';
  const DEFAULTS = { enabled: true, minSizeMB: 0 };
  const ERASE_DELAY_MS = 800;
  const api = () => (typeof browser !== 'undefined' ? browser : chrome);
  const isPromiseApi = () => typeof browser !== 'undefined';
  let settingsCache = null;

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
        const err = chrome.runtime && chrome.runtime.lastError;
        if (err) reject(new Error(err.message));
        else resolve(result);
      });
    });
  }

  function call(ns, method, ...args) {
    return invoke(api()[ns], method, ...args);
  }

  function sendNative(message) {
    return invoke(api().runtime, 'sendNativeMessage', HOST, message);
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

  function isCapturableUrl(url) {
    return /^https?:\/\//i.test(url || '') && !LOCAL_DECRYPT_URL_RE.test(url);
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
    if (delayMs > 0) await sleep(delayMs);
    if (typeof dl.search === 'function') {
      for (let i = 0; i < 3; i++) {
        try {
          const found = await call('downloads', 'search', { id });
          const entry = Array.isArray(found) ? found[0] : null;
          if (!entry) return;
          if (entry.danger !== 'asyncScanning') break;
        } catch (_) { break; }
        if (delayMs <= 0) break;
        await sleep(delayMs);
      }
    }
    try { await call('downloads', 'erase', { id }); } catch (_) { /* already erased */ }
  }

  /**
   * Hand a browser download over to SDM.
   * Returns true when SDM accepted it and the browser's own download was cancelled.
   * Pauses the browser download immediately so it doesn't waste bandwidth or
   * burn single-use links while SDM is contacted, and resumes it if SDM does
   * not accept the download. Erases the canceled entry once Safe Browsing
   * settles so the browser does not show a lingering "Canceled" item.
   */
  async function captureDownload(item, opts) {
    const settings = await getSettings();
    // Incognito downloads stay in the browser: SDM would write them to its history.
    if (!settings.enabled || item.incognito) return false;
    const url = item.url || item.finalUrl || '';
    if (!isCapturableUrl(url) || (item.finalUrl && !isCapturableUrl(item.finalUrl))) return false; // blob:, SW decrypt streams, etc. stay with the browser
    if (settings.minSizeMB > 0 && item.fileSize > 0 && item.fileSize < settings.minSizeMB * 1048576) return false;

    let paused = false;
    try {
      await call('downloads', 'pause', item.id);
      paused = true;
    } catch (_) {
      // A file the browser has already finished must not be fetched a second time.
      try {
        const [entry] = await call('downloads', 'search', { id: item.id });
        if (entry && entry.state === 'complete') return false;
      } catch (_) { /* cannot tell: let SDM have it */ }
    }

    const resumeIfPaused = async () => {
      if (!paused) return;
      try { await call('downloads', 'resume', item.id); } catch (_) { /* already finished/cancelled */ }
    };

    const payload = await buildPayload(url, {
      referrer: item.referrer, filename: item.filename, intercept: true,
    });
    let reply;
    try {
      reply = await sendNative(payload);
    } catch (e) {
      await resumeIfPaused();
      await remember({ ok: false, error: e && e.message ? e.message : String(e) });
      return false;
    }
    if (!reply || !reply.ok) {
      await resumeIfPaused();
      await remember({ ok: false, error: (reply && reply.error) || 'SDM did not accept the download' });
      return false;
    }
    await remember({ ok: true, url });
    try { await call('downloads', 'cancel', item.id); } catch (_) { /* already finished/cancelled */ }
    const delayMs = opts && typeof opts.eraseDelayMs === 'number' ? opts.eraseDelayMs : ERASE_DELAY_MS;
    await eraseAfterSettle(item.id, delayMs);
    return true;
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

  const exported = { HOST, DEFAULTS, getSettings, setSettings, isCapturableUrl, captureDownload, captureLink, ping, buildPayload, basename };
  if (typeof module !== 'undefined' && module.exports) module.exports = exported;
  root.SdmCommon = exported;
})(typeof globalThis !== 'undefined' ? globalThis : this);
