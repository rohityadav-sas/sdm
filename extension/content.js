// Direct download-link interceptor: catches unambiguous file links and
// `<a download>` clicks in the page before Chrome creates a download item.
(function () {
  'use strict';

  const api = typeof browser !== 'undefined' ? browser : (typeof chrome !== 'undefined' ? chrome : null);
  if (!api || !api.runtime) return;
  const inIncognito = Boolean(api.extension && api.extension.inIncognitoContext);

  const LOCAL_DECRYPT_URL_RE = /^https?:\/\/(?:[^/]+\.)?limewire\.com\/decrypt\//i;
  const DIRECT_DOWNLOAD_EXT_RE = /\.(?:zip|7z|rar|tar|gz|tgz|bz2|tbz2|xz|txz|zst|lz4|exe|msi|msix|dmg|pkg|deb|rpm|appimage|apk|xapk|iso|img|cab|whl|jar|xpi|crx|ova|ovf|vdi|vmdk|nupkg|flatpak|snap)$/i;
  const WEB_VIEWER_PATH_RE = /\/(?:blob|tree|commit|commits|compare|pull|issues|wiki|edit|blame)\//i;
  const BROWSER_EXT_RE = /\.(?:png|jpe?g|jpe|jfif|gif|webp|svgz?|avif|bmp|ico|cur|tiff?|heic|heif|jxl|apng|html?|xhtml|mhtml?|shtml)$/i;

  const settings = { enabled: true, minSizeMB: 0 };
  let bypassNextClick = false;

  try {
    if (api.storage && api.storage.local) {
      const defaults = { enabled: true, minSizeMB: 0 };
      if (typeof browser !== 'undefined') {
        Promise.resolve(api.storage.local.get(defaults)).then((v) => {
          if (v) Object.assign(settings, v);
        }).catch(() => {});
      } else {
        api.storage.local.get(defaults, (v) => {
          void api.runtime.lastError;
          if (v) Object.assign(settings, v);
        });
      }
      if (api.storage.onChanged) {
        api.storage.onChanged.addListener((changes, area) => {
          if (area !== 'local') return;
          if ('enabled' in changes) settings.enabled = !!changes.enabled.newValue;
          if ('minSizeMB' in changes) settings.minSizeMB = Number(changes.minSizeMB.newValue) || 0;
        });
      }
    }
  } catch (_) { /* ignore */ }

  function isCapturableUrl(url) {
    return /^https?:\/\//i.test(url || '') && !LOCAL_DECRYPT_URL_RE.test(url);
  }

  function isBrowserAssetName(name) {
    return !!name && BROWSER_EXT_RE.test(String(name).split(/[\\/]/).pop().trim());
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

  function notifyBackground(msg) {
    try {
      if (typeof browser !== 'undefined') {
        Promise.resolve(api.runtime.sendMessage(msg)).catch(() => {});
      } else {
        api.runtime.sendMessage(msg, () => {
          void (api.runtime && api.runtime.lastError);
        });
      }
    } catch (_) { /* ignore */ }
  }

  function collectMediaUrls(target) {
    if (!target || typeof target.closest !== 'function') return [];
    const urls = new Set();
    const add = (u) => {
      if (typeof u === 'string' && isCapturableUrl(u)) urls.add(u);
    };
    const img = target.closest('img, input[type="image"]');
    if (img) {
      add(img.currentSrc);
      add(img.src);
      const pic = img.closest('picture');
      if (pic) {
        for (const s of pic.querySelectorAll('source[srcset]')) {
          for (const part of String(s.getAttribute('srcset') || '').split(',')) {
            const raw = part.trim().split(/\s+/)[0];
            if (!raw) continue;
            try { add(new URL(raw, location.href).href); } catch (_) { /* ignore */ }
          }
        }
      }
    }
    const media = target.closest('video, audio');
    if (media) {
      add(media.currentSrc);
      add(media.src);
      for (const s of media.querySelectorAll('source[src]')) {
        add(s.src || s.getAttribute('src'));
      }
    }
    return Array.from(urls);
  }

  function sendToBackground(msg) {
    if (typeof browser !== 'undefined') {
      return Promise.resolve(api.runtime.sendMessage(msg)).catch(() => null);
    }
    return new Promise((resolve) => {
      try {
        api.runtime.sendMessage(msg, (res) => {
          if (api.runtime.lastError) resolve(null);
          else resolve(res || null);
        });
      } catch (_) {
        resolve(null);
      }
    });
  }

  function fallbackClick(anchor, href) {
    const tmp = document.createElement('a');
    tmp.href = href;
    if (anchor.hasAttribute('download')) {
      tmp.setAttribute('download', anchor.getAttribute('download') || '');
    }
    const target = anchor.getAttribute('target');
    if (target) tmp.setAttribute('target', target);
    const rel = anchor.getAttribute('rel');
    if (rel) tmp.setAttribute('rel', rel);
    tmp.style.display = 'none';
    const host = document.body || document.documentElement;
    if (!host) {
      location.assign(href);
      return;
    }
    host.appendChild(tmp);
    bypassNextClick = true;
    try {
      tmp.click();
    } finally {
      bypassNextClick = false;
      tmp.remove();
    }
  }

  let lastSentUrl = '';
  function reportTopUrl(force) {
    if (window !== window.top) return;
    const u = location.href;
    if (!u || (!force && u === lastSentUrl)) return;
    lastSentUrl = u;
    notifyBackground({ type: 'sdm-tab-url', url: u });
  }

  reportTopUrl(true);
  if (window === window.top) {
    if (typeof navigation !== 'undefined' && typeof navigation.addEventListener === 'function') {
      navigation.addEventListener('navigatesuccess', () => reportTopUrl(false));
    }
    window.addEventListener('DOMContentLoaded', () => reportTopUrl(true), true);
    window.addEventListener('pageshow', () => reportTopUrl(true), true);
    window.addEventListener('popstate', () => reportTopUrl(false), true);
    window.addEventListener('hashchange', () => reportTopUrl(false), true);
    window.addEventListener('yt-navigate-finish', () => reportTopUrl(true), true);
  }

  if (inIncognito) return;

  document.addEventListener('contextmenu', (e) => {
    if (!settings.enabled) return;
    const urls = collectMediaUrls(e.target);
    if (urls.length > 0) {
      notifyBackground({ type: 'sdm-mark-save-as', urls });
    }
  }, true);

  document.addEventListener('click', (e) => {
    if (bypassNextClick || e.defaultPrevented || e.button !== 0) return;
    if (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    if (!settings.enabled || settings.minSizeMB > 0) return;

    const a = e.target && e.target.closest ? e.target.closest('a[href]') : null;
    if (!a) return;
    const href = typeof a.href === 'string' ? a.href : (a.href && a.href.baseVal) || '';
    const hasDownload = a.hasAttribute('download');
    const downloadName = hasDownload ? (a.getAttribute('download') || '') : '';
    if (!isDirectDownloadLink(href, hasDownload, downloadName)) return;

    e.preventDefault();
    e.stopPropagation();

    sendToBackground({
      type: 'sdm-capture-click',
      url: href,
      referrer: location.href,
      filename: downloadName,
    }).then((res) => {
      if (!res || !res.ok) {
        fallbackClick(a, href);
      }
    });
  }, false);
})();
