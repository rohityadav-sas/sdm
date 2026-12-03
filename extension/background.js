// Chromium (MV3 service worker) loads common.js through importScripts;
// Firefox lists common.js before this file in its manifest.
if (typeof importScripts === 'function' && typeof SdmCommon === 'undefined') {
  importScripts('common.js');
}

(function () {
  'use strict';
  const api = typeof browser !== 'undefined' ? browser : chrome;
  const V = SdmCommon;

  // Warm settings cache so capture checks have zero storage-read latency.
  V.getSettings().catch(() => {});

  const pending = new Map();
  const handled = new Set();

  function launchCapture(item) {
    if (!item || handled.has(item.id)) return;
    handled.add(item.id);
    const timer = pending.get(item.id);
    if (timer) {
      clearTimeout(timer);
      pending.delete(item.id);
    }
    V.captureDownload(item)
      .catch(() => {})
      .finally(() => setTimeout(() => handled.delete(item.id), 5000));
  }

  // On Chromium, onDeterminingFilename provides the resolved Content-Disposition
  // filename (whereas onCreated often sees an empty filename and a hash URL).
  const canCapture = (item) =>
    V.isCapturableUrl(item && (item.url || item.finalUrl))
    && (!item.finalUrl || V.isCapturableUrl(item.finalUrl));

  if (api.downloads.onDeterminingFilename) {
    api.downloads.onCreated.addListener((item) => {
      if (!item || (item.state && item.state !== 'in_progress')) return;
      if (!canCapture(item)) return;
      if (item.filename) {
        launchCapture(item);
        return;
      }
      const timer = setTimeout(() => {
        pending.delete(item.id);
        launchCapture(item);
      }, 250);
      pending.set(item.id, timer);
    });

    api.downloads.onDeterminingFilename.addListener((item, suggest) => {
      try { suggest(); } catch (_) { /* ignore */ }
      if (!item || (item.state && item.state !== 'in_progress')) return;
      if (canCapture(item)) {
        launchCapture(item);
      }
    });
  } else {
    api.downloads.onCreated.addListener((item) => {
      if (canCapture(item)) V.captureDownload(item).catch(() => {});
    });
  }

  function setupMenu() {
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
