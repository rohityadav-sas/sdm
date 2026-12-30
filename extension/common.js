// Shared by the background script and the popup (Chromium MV3).
(function (root) {
  'use strict';

  const HOST = 'com.sdm.host';
  const DEFAULTS = { enabled: true, minSizeMB: 0 };
  const ERASE_BACKOFF_MS = [150, 300, 600];
  let idleDisconnectMs = 30000;
  const api = () => chrome;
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
  const DIRECT_EXT_SET = new Set([
    'zip', 'rar', '7z', 'tar', 'gz', 'xz', 'bz2', 'zst', 'iso', 'img', 'exe', 'msi', 'dmg', 'deb', 'rpm', 'appimage', 'apk', 'pdf',
    'doc', 'docx', 'xls', 'xlsx', 'ppt', 'pptx', 'epub', 'mp4', 'mkv', 'avi', 'mov', 'webm', 'flv', 'ts', 'mp3', 'flac', 'wav',
    'ogg', 'm4a', 'aac', 'opus', 'png', 'jpg', 'jpeg', 'gif', 'webp', 'svg', 'json', 'csv', 'txt', 'bin',
  ]);
  const SEED_VIDEO_HOSTS = new Set([
    'youtube.com', 'youtu.be', 'youtube-nocookie.com', 'vimeo.com', 'twitch.tv', 'dailymotion.com', 'dai.ly', 'tiktok.com',
    'soundcloud.com', 'bandcamp.com', 'rumble.com', 'kick.com', 'streamable.com', 'loom.com', 'odysee.com', 'bilibili.com',
    'b23.tv', 'fb.watch', 'v.redd.it',
  ]);
  const SKIP_EXTRACTOR_TOKENS = new Set([
    'generic', 'html5', 'rtmp', 'blob', 'testurl', 'commonmistakes', 'viewsource', 'unicodebom', 'drm', 'piracy',
    'href.li', 'video.google', 'wikimedia.org', 'dropbox', 'googledrive', 'box', 'sharepoint', 'owncloud', 'yandexdisk',
    'apple', 'ebay', 'alibaba', 'steam', 'linkedin', 'pinterest', 'twitter', 'reddit', 'instagram', 'facebook',
  ]);
  const TWO_PART_CCTLD_SECOND = new Set(['co', 'com', 'org', 'net', 'edu', 'gov', 'ac', 'ne', 'or', 'go', 'tv']);
  let extractorStamp = '';
  let extractorLastSyncAt = 0;
  let extractorDomains = new Set(SEED_VIDEO_HOSTS);
  let extractorNames = new Set();

  function applyExtractorLists(data) {
    if (!data) return false;
    const prevStamp = extractorStamp;
    if (data.stamp) extractorStamp = String(data.stamp);
    if (typeof data.syncedAt === 'number' && data.syncedAt > 0) {
      extractorLastSyncAt = Math.max(extractorLastSyncAt, data.syncedAt);
    }
    const nextDomains = new Set(SEED_VIDEO_HOSTS);
    if (Array.isArray(data.domains)) {
      for (const d of data.domains) {
        const s = String(d || '').toLowerCase();
        if (s && !SKIP_EXTRACTOR_TOKENS.has(s)) nextDomains.add(s);
      }
    }
    const nextNames = new Set();
    if (Array.isArray(data.names)) {
      for (const n of data.names) {
        const s = String(n || '').toLowerCase();
        if (s.length >= 4 && !SKIP_EXTRACTOR_TOKENS.has(s)) nextNames.add(s);
      }
    }
    extractorDomains = nextDomains;
    extractorNames = nextNames;
    return extractorStamp !== prevStamp;
  }

  async function loadExtractors() {
    try {
      const v = await invoke(api().storage.local, 'get', { extractors: null });
      if (v && v.extractors) applyExtractorLists(v.extractors);
    } catch (_) { /* ignore */ }
  }

  function isExtractorsStale() {
    return Date.now() - extractorLastSyncAt > 5 * 60 * 1000;
  }

  async function syncExtractors() {
    extractorLastSyncAt = Date.now();
    try {
      const reply = await sendNative({ type: 'extractors', source: 'extension' });
      if (!reply || !reply.ok || (!Array.isArray(reply.domains) && !Array.isArray(reply.names))) return false;
      const payload = { stamp: reply.stamp || '', syncedAt: extractorLastSyncAt, domains: reply.domains || [], names: reply.names || [] };
      const changed = applyExtractorLists(payload);
      await setSettings({ extractors: payload });
      return changed;
    } catch (_) {
      return false;
    }
  }

  function hostMatchesSet(host, set) {
    if (set.has(host)) return true;
    let idx = host.indexOf('.');
    while (idx !== -1) {
      const parent = host.slice(idx + 1);
      if (set.has(parent)) return true;
      idx = host.indexOf('.', idx + 1);
    }
    return false;
  }

  function hostMatchesDomain(host, domain) {
    return host === domain || host.endsWith('.' + domain);
  }

  function hostRegistrableLabel(host) {
    const labels = host.split('.').filter(Boolean);
    if (labels.length < 2) return '';
    const last = labels[labels.length - 1];
    const second = labels[labels.length - 2];
    if (last.length === 2 && TWO_PART_CCTLD_SECOND.has(second) && labels.length >= 3) {
      return labels[labels.length - 3];
    }
    return second;
  }

  /** Fast O(1) check matching SDM's Rust `ytdlp::is_video_url` rules + dynamic extractor list. */
  function isSupportedVideoPage(url) {
    if (!isCapturableUrl(url)) return false;
    let u;
    try {
      u = new URL(url.trim());
    } catch (_) {
      return false;
    }
    const host = (u.hostname || '').toLowerCase();
    if (!host) return false;
    const path = (u.pathname || '/').toLowerCase();
    if (path === '/' && !u.search) return false;
    const lastSeg = path.slice(path.lastIndexOf('/') + 1);
    const dot = lastSeg.lastIndexOf('.');
    if (dot !== -1 && DIRECT_EXT_SET.has(lastSeg.slice(dot + 1))) {
      return false;
    }
    if (hostMatchesSet(host, SEED_VIDEO_HOSTS)) return true;
    if ((hostMatchesDomain(host, 'x.com') || hostMatchesDomain(host, 'twitter.com')) && path.includes('/status/')) return true;
    if (hostMatchesDomain(host, 'reddit.com') && (path.includes('/comments/') || path.includes('/s/'))) return true;
    if (hostMatchesDomain(host, 'instagram.com') && (path.startsWith('/reel') || path.startsWith('/p/') || path.startsWith('/tv/'))) return true;
    if (hostMatchesDomain(host, 'facebook.com') && (path.startsWith('/watch') || path.startsWith('/reel') || path.includes('/videos/'))) return true;
    if (hostMatchesSet(host, extractorDomains)) return true;
    const label = hostRegistrableLabel(host).replace(/[^a-z0-9]/g, '');
    return label.length >= 4 && extractorNames.has(label);
  }

  function isCapturableUrl(url) {
    return /^https?:\/\//i.test(url || '') && !LOCAL_DECRYPT_URL_RE.test(url);
  }

  const MEDIA_MANIFEST_EXT_RE = /\.(?:m3u8|mpd)$/i;
  const MEDIA_VIDEO_EXT_RE = /\.(?:mp4|m4v|webm|mkv|mov|flv)$/i;
  const SUBTITLE_EXT_RE = /\.(vtt|srt)(?:$)/i;
  const SUBTITLE_ANY_EXT_RE = /\.[a-z0-9]{1,6}$/i;
  const SUBTITLE_IGNORE_PATH_RE = /(?:^|[\/_-])(?:thumb(?:nail)?s?|sprites?|storyboard|previews?|scrubber)(?:[\/_.-]|$)/i;
  const NON_LANG_TOKENS = new Set(['txt', 'sub', 'vtt', 'srt', 'ass', 'ssa', 'cc', 'sdh', 'hd', 'sd', 'tv', 'av', 'ok', 'go', 'id', 'bin', 'raw', 'dat', 'key', 'hls', 'mp4', 'm4s', 'ts', 'js', 'css', 'php', 'asp', 'xml', 'end', 'seg', 'vid']);
  const SUBTITLE_LANG_MAP = {
    english: 'en', eng: 'en', en: 'en',
    spanish: 'es', espanol: 'es', spa: 'es', es: 'es',
    french: 'fr', francais: 'fr', fre: 'fr', fra: 'fr', fr: 'fr',
    german: 'de', deutsch: 'de', ger: 'de', deu: 'de', de: 'de',
    hindi: 'hi', hin: 'hi', hi: 'hi',
    urdu: 'ur', urd: 'ur', ur: 'ur',
    punjabi: 'pa', pan: 'pa', pa: 'pa',
    bengali: 'bn', ben: 'bn', bn: 'bn',
    tamil: 'ta', tam: 'ta', ta: 'ta',
    telugu: 'te', tel: 'te', te: 'te',
    marathi: 'mr', mar: 'mr', mr: 'mr',
    gujarati: 'gu', guj: 'gu', gu: 'gu',
    kannada: 'kn', kan: 'kn', kn: 'kn',
    malayalam: 'ml', mal: 'ml', ml: 'ml',
    nepali: 'ne', nep: 'ne', ne: 'ne',
    arabic: 'ar', ara: 'ar', ar: 'ar',
    persian: 'fa', fas: 'fa', per: 'fa', fa: 'fa',
    hebrew: 'he', heb: 'he', he: 'he',
    portuguese: 'pt', por: 'pt', pt: 'pt',
    japanese: 'ja', jpn: 'ja', ja: 'ja',
    korean: 'ko', kor: 'ko', ko: 'ko',
    chinese: 'zh', chi: 'zh', zho: 'zh', zh: 'zh',
    russian: 'ru', rus: 'ru', ru: 'ru',
    ukrainian: 'uk', ukr: 'uk', uk: 'uk',
    italian: 'it', ita: 'it', it: 'it',
    turkish: 'tr', tur: 'tr', tr: 'tr',
    dutch: 'nl', nld: 'nl', nl: 'nl',
    polish: 'pl', pol: 'pl', pl: 'pl',
    vietnamese: 'vi', vie: 'vi', vi: 'vi',
    thai: 'th', tha: 'th', th: 'th',
    indonesian: 'id', ind: 'id',
    swedish: 'sv', swe: 'sv', sv: 'sv',
    norwegian: 'no', nor: 'no', no: 'no',
    danish: 'da', dan: 'da', da: 'da',
    finnish: 'fi', fin: 'fi', fi: 'fi',
    czech: 'cs', ces: 'cs', cs: 'cs',
    romanian: 'ro', ron: 'ro', ro: 'ro',
    hungarian: 'hu', hun: 'hu', hu: 'hu',
    greek: 'el', ell: 'el', el: 'el',
  };
  const SEGMENT_EXT_RE = /\.(?:ts|m2ts|m4s|vtt|srt|ass|png|jpe?g|webp|gif|svg|css|js|woff2?|json)$/i;
  const IGNORED_STREAM_HOST_RE = /(?:^|\.)(?:googlevideo\.com|doubleclick\.net|googlesyndication\.com|google-analytics\.com|googletagmanager\.com|sharethis\.com|cloudflareinsights\.com)$/i;
  const GENERIC_TITLES_RE = /^(?:redirecting\.{0,3}|loading\.{0,3}|player|video player|embed|untitled|about:blank)$/i;
  const TITLE_SEP_RE = /(?:\s*(?:—|–|\||·|•|::|»)\s*|\s+(?:-|\/\/)\s+)/;
  const COMMON_SUBDOMAINS_RE = /^(?:www\d*|m|mobile|watch|play|player|app|en|embed|stream|video|videos|tv|hd|cdn)$/i;
  const SECOND_LEVEL_TLDS = new Set(['co', 'com', 'net', 'org', 'gov', 'edu', 'ac', 'ne', 'or']);
  const BARE_DOMAIN_RE = /^(?:[a-z0-9-]+\.)+[a-z]{2,12}$/i;
  const NON_THUMB_EXT_RE = /\.(?:svgz?|ico|cur)(?:$|[?#])/i;
  const DATA_THUMB_RE = /^data:image\/(?:jpeg|jpg|png|webp);base64,[A-Za-z0-9+/=]+$/i;
  const MAX_DATA_THUMB_LEN = 65536;
  const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
  const HEX_TOKEN_RE = /^[0-9a-f]{16,}$/i;

  function isOpaqueMachineToken(s) {
    if (typeof s !== 'string') return false;
    const t = s.trim();
    if (!t || /\s/.test(t)) return false;
    if (UUID_RE.test(t) || HEX_TOKEN_RE.test(t)) return true;
    if (t.length < 24 || !/^[A-Za-z0-9._-]+$/.test(t)) return false;
    let hasUpper = false;
    let hasLower = false;
    let hasDigit = false;
    let transitions = 0;
    const charClass = (ch) => {
      if (ch >= 'a' && ch <= 'z') return 1;
      if (ch >= 'A' && ch <= 'Z') return 2;
      if (ch >= '0' && ch <= '9') return 3;
      return 0;
    };
    let prev = 0;
    let runPos = 0;
    for (let i = 0; i < t.length; i++) {
      const cls = charClass(t[i]);
      if (cls === 0) {
        prev = 0;
        runPos = 0;
        continue;
      }
      if (cls === 1) hasLower = true;
      else if (cls === 2) hasUpper = true;
      else if (cls === 3) hasDigit = true;
      if (prev !== 0 && prev !== cls) {
        // Ignore normal TitleCase (`A` -> `a` at the start of a word).
        if (!(runPos === 1 && prev === 2 && cls === 1)) {
          transitions++;
        }
      }
      prev = cls;
      runPos++;
    }
    return hasUpper && hasLower && hasDigit && transitions >= 8;
  }

  function normalizeBrandToken(s) {
    return String(s || '').toLowerCase().replace(/[^a-z0-9]/g, '');
  }

  function extractHostBrands(url) {
    const out = [];
    if (typeof url !== 'string' || !url) return out;
    let host = '';
    try {
      host = new URL(url).hostname.toLowerCase().replace(/\.+$/, '');
    } catch (_) {
      return out;
    }
    if (!host || /^\d+(?:\.\d+)+$/.test(host) || host === 'localhost') return out;
    const fullNorm = normalizeBrandToken(host);
    if (fullNorm) out.push(fullNorm);
    const parts = host.split('.').filter(Boolean);
    if (parts.length >= 2) {
      let idx = parts.length - 2;
      if (parts.length >= 3 && SECOND_LEVEL_TLDS.has(parts[idx]) && parts[parts.length - 1].length === 2) {
        idx = parts.length - 3;
      }
      const brand = normalizeBrandToken(parts[idx]);
      if (brand && !out.includes(brand)) out.push(brand);
      // Also include first non-generic subdomain label if distinct (e.g. `foo.site.net`).
      const first = parts[0];
      if (idx > 0 && !COMMON_SUBDOMAINS_RE.test(first)) {
        const subNorm = normalizeBrandToken(first);
        if (subNorm && subNorm.length >= 4 && !out.includes(subNorm)) out.push(subNorm);
      }
    }
    return out;
  }

  function isSiteBrandSegment(seg, brands) {
    const trimmed = seg.trim();
    if (!trimmed) return true;
    if (BARE_DOMAIN_RE.test(trimmed)) return true;
    if (!brands || brands.length === 0) return false;
    const norm = normalizeBrandToken(trimmed);
    if (!norm) return true;
    const words = trimmed.split(/\s+/).length;
    for (const b of brands) {
      if (!b) continue;
      if (norm === b) return true;
      if (b.length >= 4 && trimmed.length <= 40 && words <= 5 && norm.includes(b)) {
        return true;
      }
    }
    return false;
  }

  function sanitizeThumbnailUrl(raw) {
    if (typeof raw !== 'string') return '';
    const trimmed = raw.trim();
    if (!trimmed || trimmed.length > 2048 || !isCapturableUrl(trimmed)) return '';
    if (NON_THUMB_EXT_RE.test(trimmed)) return '';
    return trimmed;
  }

  function sanitizeThumbnailPayload(raw) {
    const httpUrl = sanitizeThumbnailUrl(raw);
    if (httpUrl) return httpUrl;
    if (typeof raw !== 'string') return '';
    const trimmed = raw.trim();
    if (trimmed.length > 0 && trimmed.length <= MAX_DATA_THUMB_LEN && DATA_THUMB_RE.test(trimmed)) {
      return trimmed;
    }
    return '';
  }

  function urlPathname(url) {
    if (!url) return '';
    try {
      return new URL(url).pathname || '';
    } catch (_) {
      return String(url).split(/[?#]/)[0];
    }
  }

  function isStreamManifestUrl(url) {
    return isCapturableUrl(url) && MEDIA_MANIFEST_EXT_RE.test(urlPathname(url));
  }

  function isVideoStreamUrl(url) {
    if (!isCapturableUrl(url)) return false;
    let u;
    try {
      u = new URL(url);
    } catch (_) {
      return false;
    }
    const host = (u.hostname || '').toLowerCase();
    const path = u.pathname || '';
    if (!host || IGNORED_STREAM_HOST_RE.test(host) || SEGMENT_EXT_RE.test(path)) return false;
    return MEDIA_MANIFEST_EXT_RE.test(path) || MEDIA_VIDEO_EXT_RE.test(path);
  }

  function cleanTitleHint(raw, ctx) {
    if (typeof raw !== 'string') return '';
    let s = raw.replace(/\s+/g, ' ').trim();
    if (!s || /^https?:\/\//i.test(s) || GENERIC_TITLES_RE.test(s)) return '';

    const brands = [];
    const addBrand = (b) => {
      if (b && !brands.includes(b)) brands.push(b);
    };
    if (typeof ctx === 'string') {
      for (const b of extractHostBrands(ctx)) addBrand(b);
    } else if (ctx && typeof ctx === 'object') {
      for (const b of extractHostBrands(ctx.pageUrl)) addBrand(b);
      for (const b of extractHostBrands(ctx.tabUrl)) addBrand(b);
      if (ctx.siteName) addBrand(normalizeBrandToken(ctx.siteName));
    }

    if (brands.length > 0 && TITLE_SEP_RE.test(s)) {
      // Preserve original separators between kept inner segments by tokenizing with capturing group.
      const tokens = s.split(/(\s*(?:—|–|\||·|•|::|»)\s*|\s+(?:-|\/\/)\s+)/);
      // tokens = [seg0, sep0, seg1, sep1, seg2, ...]
      let start = 0;
      let end = tokens.length - 1;
      while (end - start >= 2 && isSiteBrandSegment(tokens[end], brands)) {
        end -= 2;
      }
      while (end - start >= 2 && isSiteBrandSegment(tokens[start], brands)) {
        start += 2;
      }
      const stripped = tokens.slice(start, end + 1).join('').trim();
      if (stripped && !GENERIC_TITLES_RE.test(stripped)) {
        s = stripped;
      }
    }
    if (!s || GENERIC_TITLES_RE.test(s) || isOpaqueMachineToken(s)) return '';
    return s.length > 160 ? s.slice(0, 159).trimEnd() + '…' : s;
  }

  function classifyMediaCandidate(info) {
    const url = info && info.url;
    if (!isCapturableUrl(url)) return null;
    let u;
    try {
      u = new URL(url);
    } catch (_) {
      return null;
    }
    const host = (u.hostname || '').toLowerCase();
    const path = u.pathname || '';
    if (!host || IGNORED_STREAM_HOST_RE.test(host)) return null;

    const verifiedManifest = Boolean(info && info.verifiedManifest);
    if (verifiedManifest) {
      const kind = info.kind === 'dash' ? 'dash' : 'hls';
      const isMaster = Boolean(info.isMaster);
      return {
        url,
        kind,
        verifiedManifest: true,
        isMaster,
        score: kind === 'dash' ? 420 : (isMaster ? 500 : 310),
        contentLength: 0,
        frameId: typeof (info && info.frameId) === 'number' ? info.frameId : 0,
        referer: (info && info.referer) || '',
        origin: (info && info.origin) || '',
        documentUrl: (info && info.documentUrl) || '',
        ts: Number(info && info.ts) || Date.now(),
      };
    }

    if (SEGMENT_EXT_RE.test(path)) return null;

    const ct = String((info && info.contentType) || '').toLowerCase().split(';')[0].trim();
    if (ct && /^(?:text\/(?:html|plain|css|vtt)|image\/|application\/(?:javascript|json|font-)|font\/)/.test(ct)) {
      return null;
    }

    let kind = '';
    if (MEDIA_MANIFEST_EXT_RE.test(path)) {
      kind = path.toLowerCase().endsWith('.mpd') ? 'dash' : 'hls';
    } else if (ct === 'application/vnd.apple.mpegurl' || ct === 'application/x-mpegurl' || ct === 'audio/mpegurl') {
      kind = 'hls';
    } else if (ct === 'application/dash+xml') {
      kind = 'dash';
    } else if (MEDIA_VIDEO_EXT_RE.test(path) || ct.startsWith('video/')) {
      kind = 'video';
    }
    if (!kind) return null;

    const size = Number(info && info.contentLength) || 0;
    // Skip tiny ad bumpers/beacons when direct video length is known.
    if (kind === 'video' && size > 0 && size < 150 * 1024) return null;

    const lowerBase = basename(path).toLowerCase();
    let score = 150;
    if (kind === 'hls') {
      score = /(?:master|playlist|index)\.m3u8$/i.test(lowerBase) ? 400 : 300;
    } else if (kind === 'dash') {
      score = 350;
    } else if (size >= 2 * 1024 * 1024) {
      score = 260 + Math.min(40, Math.floor(Math.log10(size)));
    } else if (size > 0) {
      score = 200;
    }

    return {
      url,
      kind,
      verifiedManifest: false,
      isMaster: false,
      score,
      contentLength: size,
      frameId: typeof (info && info.frameId) === 'number' ? info.frameId : 0,
      referer: (info && info.referer) || '',
      origin: (info && info.origin) || '',
      documentUrl: (info && info.documentUrl) || '',
      ts: Number(info && info.ts) || Date.now(),
    };
  }

  function normalizeSubLangToken(raw, strictCode) {
    if (!raw) return '';
    const cleaned = String(raw).trim().replace(/_/g, '-');
    if (!cleaned) return '';
    const lower = cleaned.toLowerCase();
    const baseLower = lower.split('-')[0];
    if (NON_LANG_TOKENS.has(baseLower)) return '';
    if (SUBTITLE_LANG_MAP[lower]) return SUBTITLE_LANG_MAP[lower];
    const re = strictCode ? /^[a-z]{2}(?:-[a-z0-9]{2,4})?$/i : /^[a-z]{2,3}(?:-[a-z0-9]{2,8})?$/i;
    if (re.test(cleaned)) {
      const mapped = SUBTITLE_LANG_MAP[baseLower] || baseLower;
      return cleaned.includes('-') ? mapped + '-' + cleaned.slice(cleaned.indexOf('-') + 1) : mapped;
    }
    return '';
  }

  function classifySubtitleCandidate(info) {
    const url = info && info.url;
    if (!isCapturableUrl(url)) return null;
    let u;
    try {
      u = new URL(url);
    } catch (_) {
      return null;
    }
    const host = (u.hostname || '').toLowerCase();
    const path = u.pathname || '';
    if (!host || IGNORED_STREAM_HOST_RE.test(host) || SUBTITLE_IGNORE_PATH_RE.test(path)) return null;

    const rawName = cleanTitleHint(info && info.name ? String(info.name) : '');
    if (rawName && SUBTITLE_IGNORE_PATH_RE.test('/' + rawName)) return null;

    const verifiedSubtitle = Boolean(info && info.verifiedSubtitle);
    const ct = String((info && info.contentType) || '').toLowerCase().split(';')[0].trim();
    if (!verifiedSubtitle && ct && /^(?:text\/(?:html|css)|image\/|video\/|audio\/|application\/(?:javascript|json|font-|vnd\.apple\.mpegurl|x-mpegurl|dash\+xml)|font\/)/.test(ct)) {
      return null;
    }

    let ext = (info && typeof info.ext === 'string') ? info.ext.toLowerCase().trim() : '';
    if (ext !== 'vtt' && ext !== 'srt') {
      const m = path.match(SUBTITLE_EXT_RE);
      if (m) ext = m[1].toLowerCase();
      else if (ct === 'text/vtt') ext = 'vtt';
      else if (ct === 'text/srt' || ct === 'application/x-subrip' || ct === 'application/srt') ext = 'srt';
      else ext = '';
    }
    if (!ext) return null;

    let lang = normalizeSubLangToken(info && info.lang);
    if (!lang && u.searchParams) {
      for (const key of ['lang', 'language', 'srclang', 'locale']) {
        lang = normalizeSubLangToken(u.searchParams.get(key));
        if (lang) break;
      }
    }
    if (!lang && rawName) {
      for (const part of rawName.split(/[\s(),\[\]\/_-]+/)) {
        lang = normalizeSubLangToken(part);
        if (lang) break;
      }
    }
    if (!lang) {
      const stem = basename(path).replace(SUBTITLE_ANY_EXT_RE, '');
      const parts = stem.split(/[._-]+/).filter(Boolean);
      for (let i = parts.length - 1; i >= 0; i--) {
        lang = normalizeSubLangToken(parts[i], true);
        if (lang) break;
      }
    }

    return {
      url,
      lang: lang || 'und',
      name: rawName || (lang ? lang.toUpperCase() : ''),
      ext,
      verifiedSubtitle,
      frameId: typeof (info && info.frameId) === 'number' ? info.frameId : 0,
      ts: Number(info && info.ts) || Date.now(),
    };
  }

  function sanitizeSubtitlesForPayload(list) {
    if (!Array.isArray(list) || list.length === 0) return [];
    const byUrl = new Map();
    for (const item of list) {
      if (!item || !isCapturableUrl(item.url)) continue;
      const ext = (item.ext === 'vtt' || item.ext === 'srt') ? item.ext : '';
      const lang = String(item.lang || '').trim();
      const name = String(item.name || '').trim();
      const prev = byUrl.get(item.url);
      if (!prev) {
        byUrl.set(item.url, {
          url: item.url,
          lang: lang || undefined,
          name: name || undefined,
          ext: ext || undefined,
        });
      } else {
        if ((!prev.lang || prev.lang === 'und') && lang && lang !== 'und') prev.lang = lang;
        if (!prev.name && name) prev.name = name;
        if (!prev.ext && ext) prev.ext = ext;
      }
      if (byUrl.size >= 20) break;
    }
    return Array.from(byUrl.values());
  }

  function pickBestMedia(entries) {
    if (!Array.isArray(entries) || entries.length === 0) return null;
    let best = null;
    for (const entry of entries) {
      if (!entry || !entry.url) continue;
      if (!best) {
        best = entry;
        continue;
      }
      if ((entry.score || 0) !== (best.score || 0)) {
        if ((entry.score || 0) > (best.score || 0)) best = entry;
        continue;
      }
      if ((entry.referer ? 1 : 0) !== (best.referer ? 1 : 0)) {
        if (entry.referer) best = entry;
        continue;
      }
      if ((entry.ts || 0) > (best.ts || 0)) best = entry;
    }
    return best;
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

  async function cookieHeaderForRequest(url, extraUrl) {
    try {
      const cookies = await invoke(api().cookies, 'getAll', { url });
      const seen = new Map();
      for (const c of cookies || []) {
        if (c && c.name) seen.set(c.name, c.value || '');
      }
      if (extraUrl && isCapturableUrl(extraUrl)) {
        try {
          const uHost = new URL(url).hostname.toLowerCase();
          const eHost = new URL(extraUrl).hostname.toLowerCase();
          // Merge host-only cookies only when stream and embed frame share the same site.
          if (uHost && eHost && hostRegistrableLabel(uHost) && hostRegistrableLabel(uHost) === hostRegistrableLabel(eHost)) {
            const extraCookies = await invoke(api().cookies, 'getAll', { url: extraUrl });
            for (const c of extraCookies || []) {
              if (c && c.name && !seen.has(c.name)) seen.set(c.name, c.value || '');
            }
          }
        } catch (_) { /* ignore */ }
      }
      return Array.from(seen.entries()).map(([k, v]) => k + '=' + v).join('; ');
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
    if (!(extra && extra.skipCookies)) {
      // Only merge `extra.cookieUrl` when explicitly requested (embedded media capture).
      // Never merge `extra.referrer` cookies onto sibling download subdomains (e.g.
      // `gemini.google.com` -> `contribution.usercontent.google.com`), as host-only
      // service cookies like `OSID`/`__Secure-OSID` cause HTTP 403 rejections.
      const cookie = await cookieHeaderForRequest(url, extra && extra.cookieUrl);
      if (cookie) headers['Cookie'] = cookie;
    }
    if (extra && extra.referrer) headers['Referer'] = extra.referrer;
    if (extra && extra.origin) headers['Origin'] = extra.origin;
    if (typeof navigator !== 'undefined' && navigator.userAgent) headers['User-Agent'] = navigator.userAgent;
    const payload = { type: 'add', url, headers, source: 'extension' };
    if (extra && extra.filename) payload.filename = extra.media ? String(extra.filename).trim() : basename(extra.filename);
    if (extra && extra.intercept) payload.intercept = true;
    if (extra && extra.verified) payload.verified = true;
    if (extra && extra.openDialog) payload.open_dialog = true;
    if (extra && extra.media) payload.media = true;
    const subtitles = sanitizeSubtitlesForPayload(extra && extra.subtitles);
    if (subtitles.length > 0) payload.subtitles = subtitles;
    const thumbnail = sanitizeThumbnailPayload(extra && extra.thumbnail);
    if (thumbnail) payload.thumbnail = thumbnail;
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

    // Chrome's onDeterminingFilename already received non-HTML response headers (MIME / size);
    // forwarding `verified` lets SDM accept and display the download immediately without a
    // redundant blocking HTTP probe (which can stall 2-3s or break single-use links).
    const verified = Boolean((item.mime && !/^(?:text\/html|application\/xhtml\+xml)/i.test(String(item.mime).trim())) || item.fileSize > 0);
    const payload = await buildPayload(url, {
      referrer: item.referrer, filename: item.filename, intercept: true, verified,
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
    const payload = await buildPayload(url, { referrer: pageUrl, openDialog: !!(opts && opts.openDialog) });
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

  /** Explicit 1-click toolbar action: open the active video/media page in SDM. */
  async function openInSdm(url, opts) {
    if (!isCapturableUrl(url)) return false;
    const incognito = !!(opts && opts.incognito);
    const payload = await buildPayload(url, {
      referrer: opts && opts.referrer,
      origin: opts && opts.origin,
      cookieUrl: opts && opts.cookieUrl,
      filename: opts && opts.filename,
      openDialog: true,
      media: !!(opts && opts.media),
      subtitles: opts && opts.subtitles,
      thumbnail: opts && opts.thumbnail,
      skipCookies: incognito,
    });
    try {
      const reply = await sendNative(payload);
      return !!(reply && reply.ok);
    } catch (_) {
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
    isCapturableUrl, isBrowserHandledDownload, isDirectDownloadLink, isSupportedVideoPage,
    isStreamManifestUrl, isVideoStreamUrl, classifyMediaCandidate, pickBestMedia, cleanTitleHint,
    isOpaqueMachineToken, sanitizeThumbnailUrl, sanitizeThumbnailPayload, classifySubtitleCandidate,
    applyExtractorLists, loadExtractors, syncExtractors, isExtractorsStale,
    captureDownload, captureClick, captureLink, openInSdm,
    ping, buildPayload, basename, disconnectNative, setIdleDisconnectMs,
  };
  if (typeof module !== 'undefined' && module.exports) module.exports = exported;
  root.SdmCommon = exported;
})(typeof globalThis !== 'undefined' ? globalThis : this);
