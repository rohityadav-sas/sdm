// Passive MAIN-world manifest observer: detects HLS (#EXTM3U) and DASH (<MPD)
// responses already fetched by page players, including CDNs that disguise playlist
// URLs or Content-Type headers as .html, .js, .jpg, .png, or .css.
(function () {
  'use strict';
  if (typeof window === 'undefined') return;
  const HOOK_SYM = typeof Symbol === 'function' ? Symbol.for('__sdm_hook__') : '__sdmHookInstalled';
  if (window[HOOK_SYM]) return;
  try {
    Object.defineProperty(window, HOOK_SYM, { value: true, configurable: true });
  } catch (_) {
    window[HOOK_SYM] = true;
  }

  const EVENT_NAME = '__sdm_manifest__';
  const SUBTITLE_EVENT_NAME = '__sdm_subtitle__';
  const MAX_TEXT_BYTES = 2 * 1024 * 1024;
  const PEEK_BYTES = 32 * 1024;
  const SPRITE_URL_RE = /(?:^|[\/_-])(?:thumb(?:nail)?s?|sprites?|storyboard|previews?|scrubber)(?:[\/_.-]|$)/i;
  const SRT_HEAD_RE = /^\d+\r?\n\d{2}:\d{2}:\d{2}[.,]\d{3}\s+-->\s+\d{2}:\d{2}:\d{2}[.,]\d{3}/;
  const seen = new Set();
  const decoder = typeof TextDecoder === 'function' ? new TextDecoder('utf-8', { fatal: false }) : null;

  // 0-allocation byte-prefix check so binary video chunks (e.g. .ts/.m4s/.css) skip TextDecoder completely.
  function bytesLookLikeManifest(u8) {
    if (!u8 || u8.byteLength < 4) return false;
    let i = 0;
    if (u8.byteLength >= 3 && u8[0] === 0xef && u8[1] === 0xbb && u8[2] === 0xbf) i = 3;
    const lim = Math.min(u8.byteLength, 256);
    while (i < lim && u8[i] <= 0x20) i++;
    if (i + 4 > u8.byteLength) return false;
    const a = u8[i], b = u8[i + 1], c = u8[i + 2], d = u8[i + 3];
    // "#EXT" (#EXTM3U), "<MPD", "<?xm" (<?xml ... <MPD), "WEBV" (WEBVTT), or SRT "<digit>+\r?\n\d\d:"
    if ((a === 0x23 && b === 0x45 && c === 0x58 && d === 0x54)
      || (a === 0x3c && (b === 0x4d || b === 0x6d) && (c === 0x50 || c === 0x70) && (d === 0x44 || d === 0x64))
      || (a === 0x3c && b === 0x3f && (c === 0x78 || c === 0x58) && (d === 0x6d || d === 0x4d))
      || (a === 0x57 && b === 0x45 && c === 0x42 && d === 0x56)) {
      return true;
    }
    if (a >= 0x30 && a <= 0x39) {
      let j = i + 1;
      const scanLim = Math.min(u8.byteLength, i + 8);
      while (j < scanLim && u8[j] >= 0x30 && u8[j] <= 0x39) j++;
      if (j < scanLim && (u8[j] === 0x0a || (u8[j] === 0x0d && j + 1 < scanLim && u8[j + 1] === 0x0a))) {
        return true;
      }
    }
    return false;
  }

  function dispatchItem(eventName, detail) {
    try {
      document.dispatchEvent(new CustomEvent(eventName, { detail: JSON.stringify(detail) }));
    } catch (_) { /* ignore */ }
  }

  function emit(url, kind, isMaster) {
    if (!url || !/^https?:\/\//i.test(url)) return;
    const key = kind + '\n' + (isMaster ? '1' : '0') + '\n' + url;
    if (seen.has(key)) return;
    if (seen.size > 100) seen.clear();
    seen.add(key);
    dispatchItem(EVENT_NAME, { url, kind, isMaster: !!isMaster });
  }

  function emitSubtitle(url, ext, ignore) {
    if (!url || !/^https?:\/\//i.test(url)) return;
    let pathname = url;
    try { pathname = new URL(url).pathname || url; } catch (_) { /* ignore */ }
    if (!ignore && SPRITE_URL_RE.test(pathname)) return;
    const key = 'sub\n' + (ignore ? 'x' : ext) + '\n' + url;
    if (seen.has(key)) return;
    if (seen.size > 100) seen.clear();
    seen.add(key);
    dispatchItem(SUBTITLE_EVENT_NAME, ignore ? { url, ignore: true } : { url, ext });
  }

  function classifyText(url, text) {
    if (!text) return false;
    const head = text.slice(0, 512).trimStart();
    if (/^#EXTM3U(?:\r?\n|\s|$)/.test(head) && (text.includes('#EXT-X-') || text.includes('#EXTINF'))) {
      const isMaster = text.includes('#EXT-X-STREAM-INF') || text.includes('#EXT-X-MEDIA:');
      emit(url, 'hls', isMaster);
      return true;
    }
    if ((head.startsWith('<MPD') || (head.startsWith('<?xml') && head.includes('<MPD'))) && head.includes('<')) {
      emit(url, 'dash', true);
      return true;
    }
    if (/^WEBVTT(?:[\t \r\n]|$)/.test(head)) {
      if (/#xywh=\d+,\d+,\d+,\d+/i.test(text)) {
        emitSubtitle(url, 'vtt', true);
        return false;
      }
      if (text.includes('-->') || /\.vtt(?:[?#]|$)/i.test(url)) {
        emitSubtitle(url, 'vtt', false);
        return true;
      }
      return false;
    }
    if (SRT_HEAD_RE.test(head)) {
      emitSubtitle(url, 'srt', false);
      return true;
    }
    return false;
  }

  function decodeHead(buf) {
    if (!decoder || !(buf instanceof ArrayBuffer) || buf.byteLength < 7) return '';
    const view = new Uint8Array(buf, 0, Math.min(buf.byteLength, PEEK_BYTES));
    if (!bytesLookLikeManifest(view)) return '';
    try {
      return decoder.decode(view);
    } catch (_) {
      return '';
    }
  }

  const XHR = window.XMLHttpRequest;
  if (XHR && XHR.prototype && typeof XHR.prototype.send === 'function') {
    const origSend = XHR.prototype.send;
    XHR.prototype.send = function () {
      try {
        this.addEventListener('load', function () {
          try {
            if (this.status < 200 || this.status >= 300 || !this.responseURL) return;
            const rt = this.responseType || '';
            if (rt === '' || rt === 'text') {
              const txt = this.responseText;
              if (typeof txt === 'string' && txt.length >= 7 && txt.length <= MAX_TEXT_BYTES) {
                classifyText(this.responseURL, txt.slice(0, PEEK_BYTES));
              }
            } else if (rt === 'arraybuffer' && this.response instanceof ArrayBuffer && this.response.byteLength <= MAX_TEXT_BYTES) {
              const headText = decodeHead(this.response);
              if (headText) classifyText(this.responseURL, headText);
            } else if (rt === 'document' && this.response && this.response.documentElement) {
              if (this.response.documentElement.tagName === 'MPD') emit(this.responseURL, 'dash', true);
            }
          } catch (_) { /* ignore */ }
        }, { once: true });
      } catch (_) { /* ignore */ }
      return origSend.apply(this, arguments);
    };
  }

  if (typeof window.fetch === 'function') {
    const origFetch = window.fetch;
    window.fetch = function () {
      const p = origFetch.apply(this, arguments);
      p.then(async (res) => {
        try {
          if (!res || !res.ok || res.status === 204 || res.status === 304) return;
          if (res.type === 'opaque' || res.type === 'opaqueredirect' || res.body === null || res.bodyUsed) return;
          if (!res.url || !/^https?:\/\//i.test(res.url)) return;
          const cl = Number(res.headers && res.headers.get && res.headers.get('content-length')) || 0;
          if (cl > MAX_TEXT_BYTES) return;
          const clone = res.clone();
          if (!clone.body || typeof clone.body.getReader !== 'function') return;
          const reader = clone.body.getReader();
          let text = '';
          let total = 0;
          let checkedPrefix = false;
          let maybeManifest = false;
          while (total < PEEK_BYTES) {
            const { done, value } = await reader.read();
            if (done || !value) break;
            total += value.byteLength || 0;
            if (!checkedPrefix) {
              checkedPrefix = true;
              if (value.byteLength >= 4 && !bytesLookLikeManifest(value)) {
                break;
              }
            }
            text += decoder ? decoder.decode(value, { stream: true }) : '';
            if (!maybeManifest) {
              const head = text.slice(0, 256).trimStart();
              const looksSub = head.startsWith('WEBVTT') || SRT_HEAD_RE.test(head);
              if (head.length >= 24 && !head.startsWith('#EXTM3U') && !head.startsWith('<MPD') && !head.startsWith('<?xml') && !looksSub) {
                break;
              }
              if (head.startsWith('#EXTM3U') || head.startsWith('<MPD') || head.includes('<MPD') || looksSub) {
                maybeManifest = true;
              }
            }
            if (maybeManifest && (text.includes('#EXT-X-STREAM-INF') || text.includes('#EXT-X-MEDIA:') || text.includes('<MPD')
                || /#xywh=\d+,\d+,\d+,\d+/i.test(text)
                || ((text.startsWith('WEBVTT') || SRT_HEAD_RE.test(text.trimStart())) && text.length >= 2048 && text.includes('-->')))) {
              break;
            }
          }
          try { await reader.cancel(); } catch (_) { /* ignore */ }
          if (text) classifyText(res.url, text);
        } catch (_) { /* ignore */ }
      }).catch(() => {});
      return p;
    };
  }
})();
