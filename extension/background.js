// Chromium (MV3 service worker) loads common.js through importScripts;
// Firefox lists common.js before this file in its manifest.
if (typeof importScripts === 'function' && typeof SdmCommon === 'undefined') {
  importScripts('common.js');
}

(function () {
  'use strict';
  const api = typeof browser !== 'undefined' ? browser : chrome;
  const V = SdmCommon;

  // Warm settings cache and hide Chrome's download bubble when capture is enabled.
  V.getSettings().then((s) => V.syncDownloadUi(s.enabled)).catch(() => {});

  const pending = new Map();
  const pendingSuggests = new Map();
  const handled = new Set();
  const inFlight = new Set();
  const prePaused = new Set();
  const bypassUrls = new Map();
  const BYPASS_TTL_MS = 15000;

  function markBypass(url) {
    if (!url) return;
    const now = Date.now();
    for (const [k, exp] of bypassUrls) {
      if (exp <= now) bypassUrls.delete(k);
    }
    bypassUrls.set(url, now + BYPASS_TTL_MS);
  }

  function isBypassed(url) {
    if (!url) return false;
    const exp = bypassUrls.get(url);
    if (!exp) return false;
    if (exp <= Date.now()) {
      bypassUrls.delete(url);
      return false;
    }
    return true;
  }

  function resumePrePaused(id) {
    if (!prePaused.delete(id)) return;
    try {
      api.downloads.resume(id, () => {
        void (api.runtime && api.runtime.lastError);
      });
    } catch (_) { /* ignore */ }
  }

  function flushSuggest(id, opts) {
    if (opts && typeof opts.suggest === 'function') opts.suggest();
    const pendingFn = pendingSuggests.get(id);
    if (pendingFn) {
      pendingSuggests.delete(id);
      pendingFn();
    }
  }

  function launchCapture(item, opts) {
    if (!item || handled.has(item.id)) {
      flushSuggest(item && item.id, opts);
      return;
    }
    handled.add(item.id);
    const timer = pending.get(item.id);
    if (timer) {
      clearTimeout(timer);
      pending.delete(item.id);
    }
    const wasPrePaused = prePaused.delete(item.id) || !!(opts && opts.prePaused);
    const finishSuggest = () => flushSuggest(item.id, opts);
    inFlight.add(item.id);
    V.captureDownload(item, Object.assign({}, opts, { prePaused: wasPrePaused, suggest: finishSuggest }))
      .catch(() => {
        finishSuggest();
      })
      .finally(() => {
        inFlight.delete(item.id);
        setTimeout(() => handled.delete(item.id), 5000);
      });
  }

  // On Chromium, onDeterminingFilename provides the resolved Content-Disposition
  // filename (whereas onCreated often sees an empty filename and a hash URL).
  const canCapture = (item) =>
    V.isCapturableUrl(item && (item.finalUrl || item.url))
    && (!item.finalUrl || V.isCapturableUrl(item.finalUrl))
    && (!item.url || V.isCapturableUrl(item.url));

  const syncBlockedBySettings = (item) => {
    const s = V.getSettingsSync();
    if (!s) return false;
    if (!s.enabled) return true;
    return s.minSizeMB > 0 && item.fileSize > 0 && item.fileSize < s.minSizeMB * 1048576;
  };

  if (api.runtime && api.runtime.onMessage) {
    api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
      if (!msg || msg.type !== 'sdm-capture-click') return;
      const incognito = Boolean(sender && sender.tab && sender.tab.incognito);
      if (incognito) {
        sendResponse({ ok: false });
        return;
      }
      const referrer = msg.referrer || (sender && sender.tab && sender.tab.url) || '';
      V.captureClick(msg.url, referrer, { filename: msg.filename, incognito: false })
        .then((ok) => {
          if (!ok) markBypass(msg.url);
          sendResponse({ ok });
        })
        .catch(() => {
          markBypass(msg.url);
          sendResponse({ ok: false });
        });
      return true;
    });
  }

  if (api.downloads.onDeterminingFilename) {
    api.downloads.onCreated.addListener((item) => {
      if (!item || (item.state && item.state !== 'in_progress') || item.incognito) return;
      if (handled.has(item.id) || !canCapture(item)) return;
      if (isBypassed(item.url) || isBypassed(item.finalUrl) || syncBlockedBySettings(item)) return;

      prePaused.add(item.id);
      try {
        api.downloads.pause(item.id, () => {
          const err = api.runtime && api.runtime.lastError;
          if (err) prePaused.delete(item.id);
        });
      } catch (_) {
        prePaused.delete(item.id);
      }

      if (item.filename) {
        launchCapture(item);
        return;
      }
      const timer = setTimeout(() => {
        pending.delete(item.id);
        launchCapture(item);
      }, 150);
      pending.set(item.id, timer);
    });

    api.downloads.onDeterminingFilename.addListener((item, suggest) => {
      let suggested = false;
      const doneSuggest = () => {
        if (suggested) return;
        suggested = true;
        try { suggest(); } catch (_) { /* ignore */ }
      };

      if (!item || (item.state && item.state !== 'in_progress') || item.incognito
          || !canCapture(item) || isBypassed(item.url) || isBypassed(item.finalUrl) || syncBlockedBySettings(item)) {
        resumePrePaused(item && item.id);
        doneSuggest();
        return;
      }
      if (inFlight.has(item.id)) {
        const guard = setTimeout(doneSuggest, 12000);
        pendingSuggests.set(item.id, () => {
          clearTimeout(guard);
          doneSuggest();
        });
        return true;
      }
      if (handled.has(item.id)) {
        doneSuggest();
        return;
      }

      const timer = pending.get(item.id);
      if (timer) {
        clearTimeout(timer);
        pending.delete(item.id);
      }
      const wasPrePaused = prePaused.has(item.id);
      if (!wasPrePaused) {
        prePaused.add(item.id);
        try {
          api.downloads.pause(item.id, () => {
            const err = api.runtime && api.runtime.lastError;
            if (err) prePaused.delete(item.id);
          });
        } catch (_) {
          prePaused.delete(item.id);
        }
      }
      const guard = setTimeout(doneSuggest, 12000);
      launchCapture(item, {
        prePaused: wasPrePaused,
        suggest: () => {
          clearTimeout(guard);
          doneSuggest();
        },
      });
      return true;
    });
  } else {
    api.downloads.onCreated.addListener((item) => {
      if (!item || item.incognito || !canCapture(item) || isBypassed(item.url) || isBypassed(item.finalUrl)) return;
      V.captureDownload(item).catch(() => {});
    });
  }

  function setupMenu() {
    V.getSettings().then((s) => V.syncDownloadUi(s.enabled)).catch(() => {});
    try {
      api.contextMenus.removeAll(() => {
        api.contextMenus.create({
          id: 'sdm-download',
          title: 'Download with SDM',
          contexts: ['link', 'video', 'audio', 'image'],
        });
      });
    } catch (_) { /* menus unavailable */ }
  }
  if (api.runtime.onInstalled) api.runtime.onInstalled.addListener(setupMenu);
  if (api.runtime.onStartup) api.runtime.onStartup.addListener(setupMenu);

  if (api.contextMenus && api.contextMenus.onClicked) {
    api.contextMenus.onClicked.addListener((info, tab) => {
      if (info.menuItemId !== 'sdm-download') return;
      if (tab && tab.incognito) return;
      const target = [info.linkUrl, info.srcUrl, info.pageUrl].find(V.isCapturableUrl);
      if (target) V.captureLink(target, info.pageUrl, { incognito: Boolean(tab && tab.incognito) }).catch(() => {});
    });
  }
})();
