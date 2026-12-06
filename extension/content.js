// Direct download-link interceptor: catches unambiguous file links and
// `<a download>` clicks in the page before Chrome creates a download item.
(function () {
  'use strict';

  const api = typeof browser !== 'undefined' ? browser : (typeof chrome !== 'undefined' ? chrome : null);
  if (!api || !api.runtime || (api.extension && api.extension.inIncognitoContext)) return;

  const LOCAL_DECRYPT_URL_RE = /^https?:\/\/(?:[^/]+\.)?limewire\.com\/decrypt\//i;
  const DIRECT_DOWNLOAD_EXT_RE = /\.(?:zip|7z|rar|tar|gz|tgz|bz2|tbz2|xz|txz|zst|lz4|exe|msi|msix|dmg|pkg|deb|rpm|appimage|apk|xapk|iso|img|cab|whl|jar|xpi|crx|ova|ovf|vdi|vmdk|nupkg|flatpak|snap)$/i;
  const WEB_VIEWER_PATH_RE = /\/(?:blob|tree|commit|commits|compare|pull|issues|wiki|edit|blame)\//i;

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

  function isDirectDownloadLink(url, hasDownloadAttr) {
    if (!isCapturableUrl(url)) return false;
    if (hasDownloadAttr) return true;
    try {
      const pathname = new URL(url).pathname;
      if (WEB_VIEWER_PATH_RE.test(pathname)) return false;
      return DIRECT_DOWNLOAD_EXT_RE.test(pathname);
    } catch (_) {
      return false;
    }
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

  document.addEventListener('click', (e) => {
    if (bypassNextClick || e.defaultPrevented || e.button !== 0) return;
    if (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    if (!settings.enabled || settings.minSizeMB > 0) return;

    const a = e.target && e.target.closest ? e.target.closest('a[href]') : null;
    if (!a) return;
    const href = typeof a.href === 'string' ? a.href : (a.href && a.href.baseVal) || '';
    const hasDownload = a.hasAttribute('download');
    if (!isDirectDownloadLink(href, hasDownload)) return;

    e.preventDefault();
    e.stopPropagation();

    sendToBackground({
      type: 'sdm-capture-click',
      url: href,
      referrer: location.href,
      filename: hasDownload ? (a.getAttribute('download') || '') : '',
    }).then((res) => {
      if (!res || !res.ok) {
        fallbackClick(a, href);
      }
    });
  }, false);
})();
