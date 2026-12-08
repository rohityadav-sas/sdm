// Chromium (MV3 service worker) loads common.js through importScripts;
// Firefox lists common.js before this file in its manifest.
if (typeof importScripts === 'function' && typeof SdmCommon === 'undefined') {
  importScripts('common.js');
}

(function () {
  'use strict';
  const api = typeof browser !== 'undefined' ? browser : chrome;
  const V = SdmCommon;

  // Warm settings + extractor cache on wake so tab checks are O(1); only refresh over native host if stale.
  V.getSettings().catch(() => {});
  V.loadExtractors().then(() => (V.isExtractorsStale() ? V.syncExtractors() : false)).catch(() => {});

  const actionApi = api.action || api.browserAction;
  const tabUrls = new Map();

  function applyTabAction(tabId, url) {
    if (!actionApi || typeof tabId !== 'number' || tabId < 0) return;
    if (url) {
      if (tabUrls.size > 200) tabUrls.clear();
      tabUrls.set(tabId, url);
    }
    const targetUrl = url || tabUrls.get(tabId) || '';
    const supported = V.isSupportedVideoPage(targetUrl);
    // Always re-apply without skipping: Chrome resets per-tab popup/title
    // state back to default on every navigation commit.
    try {
      actionApi.setPopup({ tabId, popup: supported ? '' : 'popup.html' });
      if (typeof actionApi.setBadgeText === 'function') actionApi.setBadgeText({ tabId, text: '' });
      if (typeof actionApi.setTitle === 'function') actionApi.setTitle({ tabId, title: supported ? 'Open in SDM' : 'SDM' });
    } catch (_) { /* ignore */ }
  }

  if (api.tabs) {
    if (api.tabs.onRemoved) {
      api.tabs.onRemoved.addListener((tabId) => tabUrls.delete(tabId));
    }
    if (api.tabs.onUpdated) {
      api.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
        if (!changeInfo || (!changeInfo.status && !changeInfo.url)) return;
        const url = changeInfo.url || (tab && tab.url) || tabUrls.get(tabId) || '';
        if (url) applyTabAction(tabId, url);
      });
    }
    if (api.tabs.onActivated) {
      api.tabs.onActivated.addListener((info) => {
        if (!info || typeof info.tabId !== 'number' || typeof api.tabs.get !== 'function') return;
        try {
          api.tabs.get(info.tabId, (tab) => {
            void (api.runtime && api.runtime.lastError);
            if (tab && tab.url) applyTabAction(tab.id, tab.url);
          });
        } catch (_) { /* ignore */ }
      });
    }
  }
  if (actionApi && actionApi.onClicked) {
    actionApi.onClicked.addListener((tab) => {
      if (!tab || !V.isCapturableUrl(tab.url)) return;
      V.openInSdm(tab.url, { incognito: Boolean(tab.incognito) }).catch(() => {});
    });
  }

  const pendingResume = new Map();
  const pendingSuggests = new Map();
  const handled = new Set();
  const inFlight = new Set();
  const prePaused = new Set();
  const bypassUrls = new Map();
  const saveAsBypassUrls = new Map();
  const BYPASS_TTL_MS = 15000;
  const SAVE_AS_BYPASS_TTL_MS = 30000;

  function pruneMap(map, now) {
    for (const [k, exp] of map) {
      if (exp <= now) map.delete(k);
    }
  }

  function markBypass(url) {
    if (!url) return;
    const now = Date.now();
    pruneMap(bypassUrls, now);
    bypassUrls.set(url, now + BYPASS_TTL_MS);
  }

  function markSaveAsBypass(url) {
    if (!url) return;
    const now = Date.now();
    pruneMap(saveAsBypassUrls, now);
    saveAsBypassUrls.set(url, now + SAVE_AS_BYPASS_TTL_MS);
  }

  function hasLiveEntry(map, url) {
    if (!url) return false;
    const exp = map.get(url);
    if (!exp) return false;
    if (exp <= Date.now()) {
      map.delete(url);
      return false;
    }
    return true;
  }

  function isBypassed(url) {
    return hasLiveEntry(bypassUrls, url) || hasLiveEntry(saveAsBypassUrls, url);
  }

  function clearPendingResume(id) {
    const timer = pendingResume.get(id);
    if (timer) {
      clearTimeout(timer);
      pendingResume.delete(id);
    }
  }

  function resumePrePaused(id) {
    clearPendingResume(id);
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
    clearPendingResume(item.id);
    const wasPrePaused = prePaused.delete(item.id) || !!(opts && opts.prePaused);
    const finishSuggest = () => flushSuggest(item.id, opts);
    inFlight.add(item.id);
    V.captureDownload(item, Object.assign({}, opts, { prePaused: wasPrePaused, suggest: finishSuggest }))
      .catch(() => {
        finishSuggest();
      })
      .finally(() => {
        inFlight.delete(item.id);
        const t = setTimeout(() => handled.delete(item.id), 5000);
        if (t && typeof t.unref === 'function') t.unref();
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
      if (!msg) return;
      if (msg.type === 'sdm-tab-url') {
        const tabId = sender && sender.tab && sender.tab.id;
        const url = msg.url || (sender && sender.tab && sender.tab.url) || '';
        applyTabAction(tabId, url);
        if (V.isExtractorsStale()) {
          V.syncExtractors().then((changed) => {
            if (changed) applyTabAction(tabId, url);
          }).catch(() => {});
        }
        sendResponse({ ok: true });
        return;
      }
      if (msg.type === 'sdm-mark-save-as') {
        if (Array.isArray(msg.urls)) {
          for (const u of msg.urls) markSaveAsBypass(u);
        }
        sendResponse({ ok: true });
        return;
      }
      if (msg.type !== 'sdm-capture-click') return;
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
      // Forced-path saves (e.g. Save Page As / canvas Save Image As) already have a filename
      // at creation time; let onDeterminingFilename handle anything that still routes through it.
      if (item.filename) return;
      if (handled.has(item.id) || !canCapture(item) || V.isBrowserHandledDownload(item)) return;
      if (isBypassed(item.url) || isBypassed(item.finalUrl) || syncBlockedBySettings(item)) return;
      // Only pre-pause once response headers/metadata have arrived; pausing earlier
      // can stall response headers and delay onDeterminingFilename.
      if (!item.mime && !item.finalUrl && !(item.fileSize > 0)) return;

      prePaused.add(item.id);
      try {
        api.downloads.pause(item.id, () => {
          const err = api.runtime && api.runtime.lastError;
          if (err) {
            prePaused.delete(item.id);
            clearPendingResume(item.id);
          }
        });
      } catch (_) {
        prePaused.delete(item.id);
      }
      const timer = setTimeout(() => {
        pendingResume.delete(item.id);
        resumePrePaused(item.id);
      }, 3000);
      pendingResume.set(item.id, timer);
    });

    api.downloads.onDeterminingFilename.addListener((item, suggest) => {
      let suggested = false;
      const doneSuggest = () => {
        if (suggested) return;
        suggested = true;
        try { suggest(); } catch (_) { /* ignore */ }
      };

      if (!item || (item.state && item.state !== 'in_progress') || item.incognito
          || !canCapture(item) || V.isBrowserHandledDownload(item)
          || isBypassed(item.url) || isBypassed(item.finalUrl) || syncBlockedBySettings(item)) {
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

      clearPendingResume(item.id);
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
      if (!item || item.incognito || !canCapture(item) || V.isBrowserHandledDownload(item)
          || isBypassed(item.url) || isBypassed(item.finalUrl)) return;
      V.captureDownload(item).catch(() => {});
    });
  }

  function setupMenu() {
    V.getSettings().catch(() => {});
    V.syncExtractors().catch(() => {});
    try {
      api.contextMenus.removeAll(() => {
        api.contextMenus.create({
          id: 'sdm-download',
          title: 'Download with SDM',
          contexts: ['page', 'link', 'video', 'audio', 'image'],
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
      if (target) {
        V.captureLink(target, info.pageUrl, {
          incognito: Boolean(tab && tab.incognito),
          openDialog: target === info.pageUrl || V.isSupportedVideoPage(target),
        }).catch(() => {});
      }
    });
  }
})();
