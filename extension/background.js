// Chromium (MV3 service worker) loads common.js through importScripts.
if (typeof importScripts === 'function' && typeof SdmCommon === 'undefined') {
  importScripts('common.js');
}

(function () {
  'use strict';
  const api = chrome;
  const V = SdmCommon;

  // Warm settings + extractor cache on wake so tab checks are O(1); only refresh over native host if stale.
  V.getSettings().catch(() => {});
  const extractorsReady = V.loadExtractors()
    .then(() => (V.isExtractorsStale() ? V.syncExtractors() : false))
    .catch(() => false);

  const actionApi = api.action;
  const tabUrls = new Map();
  const tabMedia = new Map();
  const tabSubtitles = new Map();
  const ignoredSubUrls = new Set();
  const frameMeta = new Map();
  const reqMeta = new Map();
  const recentUrlHeaders = new Map();
  const MAX_MEDIA_PER_TAB = 24;
  const MAX_SUBTITLES_PER_TAB = 20;
  const MAX_TRACKED_TABS = 60;
  const MAX_REQ_META = 200;
  let sessionSaveTimer = null;

  function stripHash(url) {
    if (!url) return '';
    const idx = url.indexOf('#');
    return idx === -1 ? url : url.slice(0, idx);
  }

  function hasCapturedMedia(tabId) {
    const list = tabMedia.get(tabId);
    return Array.isArray(list) && list.length > 0;
  }

  function pruneOldest(map, maxSize) {
    while (map.size > maxSize) {
      const oldest = map.keys().next().value;
      if (oldest === undefined) break;
      map.delete(oldest);
    }
  }

  function scheduleSessionSave() {
    const session = api.storage && api.storage.session;
    if (!session || typeof session.set !== 'function') return;
    if (sessionSaveTimer !== null) return;
    sessionSaveTimer = setTimeout(() => {
      sessionSaveTimer = null;
      const mediaOut = [];
      for (const [tid, list] of tabMedia) {
        if (Array.isArray(list) && list.length > 0) mediaOut.push([tid, list.slice(0, 8)]);
      }
      const framesOut = [];
      for (const [tid, fMap] of frameMeta) {
        if (fMap && fMap.size > 0) framesOut.push([tid, Array.from(fMap.entries()).slice(0, 12)]);
      }
      const subsOut = [];
      for (const [tid, list] of tabSubtitles) {
        if (Array.isArray(list) && list.length > 0) subsOut.push([tid, list.slice(0, MAX_SUBTITLES_PER_TAB)]);
      }
      try {
        session.set({ sdmTabMedia: mediaOut, sdmFrameMeta: framesOut, sdmTabSubs: subsOut }, () => {
          void (api.runtime && api.runtime.lastError);
        });
      } catch (_) { /* ignore */ }
    }, 150);
  }

  const mediaReady = (() => {
    const session = api.storage && api.storage.session;
    if (!session || typeof session.get !== 'function') return Promise.resolve();
    return new Promise((resolve) => {
      try {
        session.get({ sdmTabMedia: [], sdmFrameMeta: [], sdmTabSubs: [] }, (res) => {
          void (api.runtime && api.runtime.lastError);
          if (res && Array.isArray(res.sdmTabMedia)) {
            for (const [tid, list] of res.sdmTabMedia) {
              if (typeof tid === 'number' && Array.isArray(list) && !tabMedia.has(tid)) {
                tabMedia.set(tid, list);
              }
            }
          }
          if (res && Array.isArray(res.sdmFrameMeta)) {
            for (const [tid, entries] of res.sdmFrameMeta) {
              if (typeof tid === 'number' && Array.isArray(entries) && !frameMeta.has(tid)) {
                frameMeta.set(tid, new Map(entries));
              }
            }
          }
          if (res && Array.isArray(res.sdmTabSubs)) {
            for (const [tid, list] of res.sdmTabSubs) {
              if (typeof tid === 'number' && Array.isArray(list) && !tabSubtitles.has(tid)) {
                tabSubtitles.set(tid, list);
              }
            }
          }
          resolve();
        });
      } catch (_) {
        resolve();
      }
    });
  })();

  function clearTabMedia(tabId) {
    if (typeof tabId !== 'number' || tabId < 0) return;
    const hadMedia = tabMedia.delete(tabId);
    const hadFrames = frameMeta.delete(tabId);
    const hadSubs = tabSubtitles.delete(tabId);
    if (hadMedia || hadFrames || hadSubs) scheduleSessionSave();
  }

  function recordMediaCandidate(tabId, rawInfo) {
    if (typeof tabId !== 'number' || tabId < 0) return false;
    const cand = V.classifyMediaCandidate(rawInfo);
    if (!cand) return false;
    let list = tabMedia.get(tabId);
    const wasEmpty = !list || list.length === 0;
    if (!list) {
      list = [];
      tabMedia.set(tabId, list);
      pruneOldest(tabMedia, MAX_TRACKED_TABS);
    }
    const existing = list.find((item) => item.url === cand.url);
    if (existing) {
      if (cand.score > existing.score) existing.score = cand.score;
      if (cand.verifiedManifest) existing.verifiedManifest = true;
      if (cand.isMaster) existing.isMaster = true;
      if (cand.kind && (!existing.kind || cand.verifiedManifest)) existing.kind = cand.kind;
      if (cand.contentLength > existing.contentLength) existing.contentLength = cand.contentLength;
      if (cand.referer) existing.referer = cand.referer;
      if (cand.origin) existing.origin = cand.origin;
      if (cand.documentUrl && !existing.documentUrl) existing.documentUrl = cand.documentUrl;
      if (cand.frameId >= 0) existing.frameId = cand.frameId;
      existing.ts = Math.max(existing.ts || 0, cand.ts || 0);
    } else {
      list.push(cand);
    }
    list.sort((a, b) => (b.score - a.score) || ((b.ts || 0) - (a.ts || 0)));
    if (list.length > MAX_MEDIA_PER_TAB) list.length = MAX_MEDIA_PER_TAB;
    scheduleSessionSave();
    if (wasEmpty) applyTabAction(tabId);
    return true;
  }

  function removeMediaCandidate(tabId, url) {
    const list = tabMedia.get(tabId);
    if (!list || !url) return;
    const idx = list.findIndex((item) => item.url === url);
    if (idx === -1 || list[idx].verifiedManifest) return;
    list.splice(idx, 1);
    if (list.length === 0) tabMedia.delete(tabId);
    scheduleSessionSave();
    applyTabAction(tabId);
  }

  function recordSubtitleCandidate(tabId, rawInfo) {
    if (typeof tabId !== 'number' || tabId < 0) return false;
    if (rawInfo && rawInfo.url && ignoredSubUrls.has(tabId + '\n' + rawInfo.url)) return false;
    const cand = V.classifySubtitleCandidate(rawInfo);
    if (!cand) return false;
    let list = tabSubtitles.get(tabId);
    if (!list) {
      list = [];
      tabSubtitles.set(tabId, list);
      pruneOldest(tabSubtitles, MAX_TRACKED_TABS);
    }
    const existing = list.find((item) => item.url === cand.url);
    if (existing) {
      if (cand.verifiedSubtitle) existing.verifiedSubtitle = true;
      if (cand.lang && cand.lang !== 'und' && (!existing.lang || existing.lang === 'und')) existing.lang = cand.lang;
      if (cand.name && !existing.name) existing.name = cand.name;
      if (cand.ext && !existing.ext) existing.ext = cand.ext;
      if (cand.frameId >= 0) existing.frameId = cand.frameId;
      existing.ts = Math.max(existing.ts || 0, cand.ts || 0);
    } else {
      list.push(cand);
      if (list.length > MAX_SUBTITLES_PER_TAB) list.length = MAX_SUBTITLES_PER_TAB;
    }
    scheduleSessionSave();
    return true;
  }

  function removeSubtitleCandidate(tabId, url) {
    if (typeof tabId !== 'number' || tabId < 0 || !url) return;
    if (ignoredSubUrls.size > 200) ignoredSubUrls.clear();
    ignoredSubUrls.add(tabId + '\n' + url);
    const list = tabSubtitles.get(tabId);
    if (!list) return;
    const idx = list.findIndex((item) => item.url === url);
    if (idx === -1) return;
    list.splice(idx, 1);
    if (list.length === 0) tabSubtitles.delete(tabId);
    scheduleSessionSave();
  }

  function subtitlesForTab(tabId) {
    const list = tabSubtitles.get(tabId);
    if (!Array.isArray(list) || list.length === 0) return undefined;
    return list.map(({ url, lang, name, ext }) => ({ url, lang, name, ext }));
  }

  function mergeFrameMeta(tabId, frameId, patch) {
    if (typeof tabId !== 'number' || tabId < 0 || typeof frameId !== 'number') return;
    let fMap = frameMeta.get(tabId);
    if (!fMap) {
      fMap = new Map();
      frameMeta.set(tabId, fMap);
      pruneOldest(frameMeta, MAX_TRACKED_TABS);
    }
    const rawPrev = fMap.get(frameId) || {};
    const nextUrl = (patch && patch.url) || '';
    const urlChanged = Boolean(nextUrl && rawPrev.url && stripHash(nextUrl) !== stripHash(rawPrev.url));
    const prev = urlChanged ? {} : rawPrev;
    // Keep only HTTP(S) thumbnail URLs in session-persisted frameMeta (never `data:` URIs).
    const cleanThumb = V.sanitizeThumbnailUrl((patch && patch.thumbnail) || '');
    fMap.set(frameId, {
      title: (patch && patch.title) || prev.title || '',
      url: nextUrl || prev.url || '',
      siteName: (patch && patch.siteName) || prev.siteName || '',
      thumbnail: cleanThumb || prev.thumbnail || '',
    });
  }

  function resolveTitleHint(tab, entry) {
    const fMap = frameMeta.get(tab.id);
    const topMeta = fMap ? fMap.get(0) : null;
    if (fMap && entry && typeof entry.frameId === 'number') {
      const f = fMap.get(entry.frameId);
      const cleanFrameTitle = V.cleanTitleHint(f && f.title, {
        pageUrl: (f && f.url) || '',
        tabUrl: tab && tab.url,
        siteName: (f && f.siteName) || (topMeta && topMeta.siteName) || '',
      });
      if (cleanFrameTitle) return cleanFrameTitle;
    }
    return V.cleanTitleHint(tab && tab.title, {
      pageUrl: tab && tab.url,
      siteName: (topMeta && topMeta.siteName) || '',
    });
  }

  function resolveThumbnailHint(tab, entry) {
    const fMap = frameMeta.get(tab.id);
    if (!fMap) return '';
    if (entry && typeof entry.frameId === 'number') {
      const f = fMap.get(entry.frameId);
      const u = V.sanitizeThumbnailUrl(f && f.thumbnail);
      if (u) return u;
    }
    const topMeta = fMap.get(0);
    return V.sanitizeThumbnailUrl(topMeta && topMeta.thumbnail);
  }

  function probeFrameLive(tabId, frameId, allowFrameCapture) {
    if (!api.tabs || typeof api.tabs.sendMessage !== 'function') return Promise.resolve(null);
    return new Promise((resolve) => {
      let done = false;
      const finish = (val) => {
        if (done) return;
        done = true;
        resolve(val);
      };
      const timer = setTimeout(() => finish(null), 150);
      try {
        const opts = typeof frameId === 'number' ? { frameId } : undefined;
        api.tabs.sendMessage(tabId, { type: 'sdm-probe-frame', allowFrameCapture: Boolean(allowFrameCapture) }, opts, (res) => {
          clearTimeout(timer);
          if (api.runtime && api.runtime.lastError) finish(null);
          else finish(res || null);
        });
      } catch (_) {
        clearTimeout(timer);
        finish(null);
      }
    });
  }

  async function ensureTabFrameThumbnail(tab, best) {
    // Always probe live frames in parallel on explicit user action (150ms cap, ~3ms typical)
    // so client-side SPAs return their current rendered poster/title rather than stale initial data.
    const frames = [];
    if (best && typeof best.frameId === 'number' && best.frameId !== 0) frames.push(best.frameId);
    frames.push(0);
    const results = await Promise.all(frames.map((fid) => probeFrameLive(tab.id, fid, true)));
    let fallbackDataThumb = '';
    for (let i = 0; i < frames.length; i++) {
      const fid = frames[i];
      const probed = results[i];
      if (!probed) continue;
      mergeFrameMeta(tab.id, fid, {
        title: probed.title || '',
        url: probed.frameUrl || '',
        siteName: probed.siteName || '',
        thumbnail: probed.thumbnail || '',
      });
      if (!fallbackDataThumb && probed.thumbnail && !V.sanitizeThumbnailUrl(probed.thumbnail)) {
        fallbackDataThumb = V.sanitizeThumbnailPayload(probed.thumbnail);
      }
    }
    // Any valid HTTP(S) poster URL from either frame beats a `<canvas>` data-URI frame capture.
    return resolveThumbnailHint(tab, best) || fallbackDataThumb;
  }

  function swallowError() {
    void (api.runtime && api.runtime.lastError);
  }

  function safeCall(fn, arg) {
    if (typeof fn !== 'function') return;
    try {
      const ret = fn.call(actionApi, arg, swallowError);
      if (ret && typeof ret.catch === 'function') ret.catch(() => {});
    } catch (_) { /* ignore */ }
  }

  function applyTabAction(tabId, url) {
    if (!actionApi || typeof tabId !== 'number' || tabId < 0) return;
    if (url) {
      pruneOldest(tabUrls, 200);
      tabUrls.set(tabId, url);
    }
    const targetUrl = url || tabUrls.get(tabId) || '';
    const supported = V.isSupportedVideoPage(targetUrl) || hasCapturedMedia(tabId);
    // Always re-apply without skipping: Chrome resets per-tab popup/title
    // state back to default on every navigation commit.
    // Pass a callback + swallow promise rejections because prerendered or
    // just-closed tabs reject with "No tab with id: ...".
    safeCall(actionApi.setPopup, { tabId, popup: supported ? '' : 'popup.html' });
    safeCall(actionApi.setBadgeText, { tabId, text: '' });
    safeCall(actionApi.setTitle, { tabId, title: supported ? 'Open in SDM' : 'SDM' });
  }

  if (api.tabs) {
    if (api.tabs.onRemoved) {
      api.tabs.onRemoved.addListener((tabId) => {
        tabUrls.delete(tabId);
        clearTabMedia(tabId);
      });
    }
    if (api.tabs.onUpdated) {
      api.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
        if (!changeInfo || (!changeInfo.status && !changeInfo.url)) return;
        const prevUrl = tabUrls.get(tabId) || '';
        const url = changeInfo.url || (tab && tab.url) || prevUrl;
        if (changeInfo.url && prevUrl && stripHash(changeInfo.url) !== stripHash(prevUrl)) {
          clearTabMedia(tabId);
        }
        if (url) applyTabAction(tabId, url);
      });
    }
    if (api.tabs.onActivated) {
      api.tabs.onActivated.addListener((info) => {
        if (!info || typeof info.tabId !== 'number' || typeof api.tabs.get !== 'function') return;
        try {
          api.tabs.get(info.tabId, (tab) => {
            void (api.runtime && api.runtime.lastError);
            if (tab && tab.url) {
              applyTabAction(tab.id, tab.url);
              mediaReady.then(() => {
                if (hasCapturedMedia(tab.id)) applyTabAction(tab.id, tab.url);
              }).catch(() => {});
            }
          });
        } catch (_) { /* ignore */ }
      });
    }
  }
  if (actionApi && actionApi.onClicked) {
    actionApi.onClicked.addListener(async (tab) => {
      if (!tab || !V.isCapturableUrl(tab.url)) return;
      const incognito = Boolean(tab.incognito);
      if (V.isSupportedVideoPage(tab.url)) {
        await mediaReady.catch(() => {});
        V.openInSdm(tab.url, { incognito, subtitles: subtitlesForTab(tab.id) }).catch(() => {});
        return;
      }
      await mediaReady.catch(() => {});
      const best = V.pickBestMedia(tabMedia.get(tab.id));
      if (!best) return;
      const thumbnail = await ensureTabFrameThumbnail(tab, best);
      const titleHint = resolveTitleHint(tab, best);
      V.openInSdm(best.url, {
        incognito,
        referrer: best.referer || best.documentUrl || tab.url,
        origin: best.origin || '',
        cookieUrl: best.referer || best.documentUrl || '',
        filename: titleHint,
        media: true,
        subtitles: subtitlesForTab(tab.id),
        thumbnail,
      }).catch(() => {});
    });
  }

  if (api.webRequest) {
    const streamFilter = { urls: ['http://*/*', 'https://*/*'], types: ['xmlhttprequest', 'media', 'other', 'object'] };
    if (api.webRequest.onBeforeRequest) {
      api.webRequest.onBeforeRequest.addListener((details) => {
        if (details && details.tabId >= 0) {
          clearTabMedia(details.tabId);
          applyTabAction(details.tabId, details.url);
        }
      }, { urls: ['http://*/*', 'https://*/*'], types: ['main_frame'] });

      api.webRequest.onBeforeRequest.addListener((details) => {
        if (!details || details.tabId < 0 || !V.isCapturableUrl(details.url)) return;
        const docUrl = details.documentUrl || details.initiator || '';
        const info = {
          url: details.url,
          tabId: details.tabId,
          frameId: details.frameId,
          documentUrl: docUrl,
          referer: '',
          origin: '',
          ts: Date.now(),
        };
        if (reqMeta.size >= MAX_REQ_META) pruneOldest(reqMeta, MAX_REQ_META - 1);
        reqMeta.set(details.requestId, info);
        if (V.isVideoStreamUrl(details.url)) {
          recordMediaCandidate(details.tabId, info);
        }
      }, streamFilter);
    }

    if (api.webRequest.onBeforeSendHeaders) {
      const onSendHeaders = (details) => {
        if (!details || details.tabId < 0) return;
        let referer = '';
        let origin = '';
        for (const h of details.requestHeaders || []) {
          const name = (h && h.name ? h.name : '').toLowerCase();
          if (name === 'referer' && h.value) referer = h.value;
          else if (name === 'origin' && h.value) origin = h.value;
        }
        if (!referer && !origin) return;
        const meta = reqMeta.get(details.requestId);
        if (meta) {
          if (referer) meta.referer = referer;
          if (origin) meta.origin = origin;
        } else {
          if (reqMeta.size >= MAX_REQ_META) pruneOldest(reqMeta, MAX_REQ_META - 1);
          reqMeta.set(details.requestId, {
            url: details.url,
            tabId: details.tabId,
            frameId: details.frameId,
            documentUrl: details.documentUrl || details.initiator || '',
            referer,
            origin,
            ts: Date.now(),
          });
        }
        if (recentUrlHeaders.size >= MAX_REQ_META) pruneOldest(recentUrlHeaders, MAX_REQ_META - 1);
        recentUrlHeaders.set(details.tabId + '\n' + details.url, {
          referer,
          origin,
          documentUrl: details.documentUrl || details.initiator || '',
          frameId: details.frameId,
          ts: Date.now(),
        });
        const list = tabMedia.get(details.tabId);
        const existing = list && list.find((item) => item.url === details.url);
        if (existing) {
          if (referer) existing.referer = referer;
          if (origin) existing.origin = origin;
          scheduleSessionSave();
        }
      };
      try {
        api.webRequest.onBeforeSendHeaders.addListener(onSendHeaders, streamFilter, ['requestHeaders', 'extraHeaders']);
      } catch (_) {
        api.webRequest.onBeforeSendHeaders.addListener(onSendHeaders, streamFilter, ['requestHeaders']);
      }
    }

    if (api.webRequest.onHeadersReceived) {
      api.webRequest.onHeadersReceived.addListener((details) => {
        const meta = reqMeta.get(details.requestId);
        reqMeta.delete(details.requestId);
        if (!details || details.tabId < 0) return;
        if (typeof details.statusCode === 'number' && details.statusCode >= 400) return;
        let contentType = '';
        let contentLength = 0;
        for (const h of details.responseHeaders || []) {
          const name = (h && h.name ? h.name : '').toLowerCase();
          if (name === 'content-type' && h.value) contentType = h.value;
          else if (name === 'content-length' && h.value) contentLength = Number(h.value) || 0;
        }
        const ct = contentType.toLowerCase().split(';')[0].trim();
        if (ct === 'text/vtt' || ct === 'text/srt' || ct === 'application/x-subrip' || ct === 'application/srt'
            || (V.classifySubtitleCandidate({ url: details.url, contentType }) && (!ct || ct === 'text/plain' || ct === 'application/octet-stream'))) {
          removeMediaCandidate(details.tabId, details.url);
          recordSubtitleCandidate(details.tabId, {
            url: details.url,
            contentType,
            frameId: details.frameId,
            ts: (meta && meta.ts) || Date.now(),
          });
          return;
        }
        if (ct && /^(?:text\/(?:html|plain|css|vtt)|image\/|application\/(?:javascript|json|font-)|font\/)/.test(ct)) {
          removeMediaCandidate(details.tabId, details.url);
          return;
        }
        if (contentLength > 0 && contentLength < 150 * 1024 && !V.isStreamManifestUrl(details.url) && ct !== 'application/vnd.apple.mpegurl' && ct !== 'application/x-mpegurl' && ct !== 'application/dash+xml') {
          removeMediaCandidate(details.tabId, details.url);
          return;
        }
        recordMediaCandidate(details.tabId, {
          url: details.url,
          contentType,
          contentLength,
          frameId: details.frameId,
          referer: (meta && meta.referer) || '',
          origin: (meta && meta.origin) || '',
          documentUrl: (meta && meta.documentUrl) || details.documentUrl || details.initiator || '',
          ts: (meta && meta.ts) || Date.now(),
        });
      }, streamFilter, ['responseHeaders']);
    }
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
        const prevUrl = typeof tabId === 'number' ? (tabUrls.get(tabId) || '') : '';
        if (typeof tabId === 'number' && url && prevUrl && stripHash(url) !== stripHash(prevUrl)) {
          clearTabMedia(tabId);
        }
        applyTabAction(tabId, url);
        extractorsReady
          .then(() => (V.isExtractorsStale() ? V.syncExtractors() : false))
          .then((changed) => {
            if (changed) applyTabAction(tabId, url);
          })
          .catch(() => {});
        sendResponse({ ok: true });
        return;
      }
      if (msg.type === 'sdm-frame-media') {
        const tabId = sender && sender.tab && sender.tab.id;
        const frameId = sender && typeof sender.frameId === 'number' ? sender.frameId : 0;
        if (typeof tabId === 'number' && tabId >= 0) {
          mergeFrameMeta(tabId, frameId, {
            title: msg.title || '',
            url: msg.frameUrl || (sender && sender.url) || '',
            siteName: msg.siteName || '',
            thumbnail: msg.thumbnail || '',
          });
          if (Array.isArray(msg.mediaUrls)) {
            for (const u of msg.mediaUrls) {
              recordMediaCandidate(tabId, {
                url: u,
                frameId,
                referer: msg.frameUrl || (sender && sender.url) || '',
                documentUrl: msg.frameUrl || (sender && sender.url) || '',
                ts: Date.now(),
              });
            }
          }
          if (Array.isArray(msg.subtitles)) {
            for (const s of msg.subtitles) {
              if (s && s.url) {
                recordSubtitleCandidate(tabId, {
                  url: s.url,
                  lang: s.lang || '',
                  name: s.name || '',
                  ext: s.ext || '',
                  verifiedSubtitle: true,
                  frameId,
                  ts: Date.now(),
                });
              }
            }
          }
          scheduleSessionSave();
        }
        sendResponse({ ok: true });
        return;
      }
      if (msg.type === 'sdm-detected-subtitle') {
        const tabId = sender && sender.tab && sender.tab.id;
        const frameId = sender && typeof sender.frameId === 'number' ? sender.frameId : 0;
        if (typeof tabId === 'number' && tabId >= 0 && V.isCapturableUrl(msg.url)) {
          if (msg.ignore) {
            removeSubtitleCandidate(tabId, msg.url);
          } else {
            recordSubtitleCandidate(tabId, {
              url: msg.url,
              ext: msg.ext || '',
              lang: msg.lang || '',
              name: msg.name || '',
              verifiedSubtitle: true,
              frameId,
              ts: Date.now(),
            });
          }
        }
        sendResponse({ ok: true });
        return;
      }
      if (msg.type === 'sdm-detected-manifest') {
        const tabId = sender && sender.tab && sender.tab.id;
        const frameId = sender && typeof sender.frameId === 'number' ? sender.frameId : 0;
        if (typeof tabId === 'number' && tabId >= 0 && V.isCapturableUrl(msg.url)) {
          if (msg.title || msg.frameUrl || msg.thumbnail || msg.siteName) {
            mergeFrameMeta(tabId, frameId, {
              title: msg.title || '',
              url: msg.frameUrl || (sender && sender.url) || '',
              siteName: msg.siteName || '',
              thumbnail: msg.thumbnail || '',
            });
          }
          const hdrs = recentUrlHeaders.get(tabId + '\n' + msg.url);
          const fallbackDoc = msg.frameUrl || (sender && sender.url) || '';
          recordMediaCandidate(tabId, {
            url: msg.url,
            kind: msg.kind === 'dash' ? 'dash' : 'hls',
            verifiedManifest: true,
            isMaster: !!msg.isMaster,
            frameId: hdrs && typeof hdrs.frameId === 'number' ? hdrs.frameId : frameId,
            referer: (hdrs && hdrs.referer) || fallbackDoc,
            origin: (hdrs && hdrs.origin) || '',
            documentUrl: (hdrs && hdrs.documentUrl) || fallbackDoc,
            ts: Date.now(),
          });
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
  }

  function setupMenu() {
    V.getSettings().catch(() => {});
    V.syncExtractors().catch(() => {});
    try {
      api.contextMenus.removeAll(() => {
        swallowError();
        api.contextMenus.create({
          id: 'sdm-download',
          title: 'Download with SDM',
          contexts: ['page', 'link', 'video', 'audio', 'image'],
        }, swallowError);
      });
    } catch (_) { /* menus unavailable */ }
  }
  if (api.runtime.onInstalled) api.runtime.onInstalled.addListener(setupMenu);
  if (api.runtime.onStartup) api.runtime.onStartup.addListener(setupMenu);

  if (api.contextMenus && api.contextMenus.onClicked) {
    api.contextMenus.onClicked.addListener(async (info, tab) => {
      if (info.menuItemId !== 'sdm-download') return;
      if (tab && tab.incognito) return;
      const target = [info.linkUrl, info.srcUrl, info.pageUrl].find(V.isCapturableUrl);
      if (!target) return;
      if (target === info.pageUrl && !V.isSupportedVideoPage(target) && tab && typeof tab.id === 'number') {
        await mediaReady.catch(() => {});
        const best = V.pickBestMedia(tabMedia.get(tab.id));
        if (best) {
          const thumbnail = await ensureTabFrameThumbnail(tab, best);
          const titleHint = resolveTitleHint(tab, best);
          V.openInSdm(best.url, {
            incognito: false,
            referrer: best.referer || best.documentUrl || tab.url,
            origin: best.origin || '',
            cookieUrl: best.referer || best.documentUrl || '',
            filename: titleHint,
            media: true,
            subtitles: subtitlesForTab(tab.id),
            thumbnail,
          }).catch(() => {});
          return;
        }
      }
      V.captureLink(target, info.pageUrl, {
        incognito: false,
        openDialog: target === info.pageUrl || V.isSupportedVideoPage(target) || V.isStreamManifestUrl(target),
      }).catch(() => {});
    });
  }
})();
