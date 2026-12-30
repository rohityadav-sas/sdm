// Direct download-link interceptor: catches unambiguous file links and
// `<a download>` clicks in the page before Chrome creates a download item.
(function () {
  'use strict';

  const api = typeof chrome !== 'undefined' ? chrome : null;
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
      api.storage.local.get(defaults, (v) => {
        void api.runtime.lastError;
        if (v) Object.assign(settings, v);
      });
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
      api.runtime.sendMessage(msg, () => {
        void (api.runtime && api.runtime.lastError);
      });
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

  function collectPageMediaStreams() {
    const urls = [];
    const seen = new Set();
    const add = (raw) => {
      if (typeof raw !== 'string') return;
      let resolved = '';
      try {
        resolved = new URL(raw, location.href).href;
      } catch (_) {
        return;
      }
      if (!isCapturableUrl(resolved) || seen.has(resolved)) return;
      seen.add(resolved);
      urls.push(resolved);
    };
    for (const el of document.querySelectorAll('video, source')) {
      if (el.tagName === 'VIDEO') {
        add(el.currentSrc);
        add(el.src);
      } else if (el.closest('video')) {
        add(el.src || el.getAttribute('src'));
      }
    }
    return urls;
  }

  let lastFrameSig = '';
  function collectPageSubtitles() {
    const out = [];
    const seen = new Set();
    try {
      for (const el of document.querySelectorAll('track[src]')) {
        const kind = (el.getAttribute('kind') || '').trim().toLowerCase();
        if (kind && kind !== 'subtitles' && kind !== 'captions') continue;
        const src = el.src || el.getAttribute('src') || '';
        if (!isCapturableUrl(src) || seen.has(src)) continue;
        seen.add(src);
        const extMatch = src.split(/[?#]/)[0].match(/\.(vtt|srt)$/i);
        out.push({
          url: src,
          lang: (el.srclang || el.getAttribute('srclang') || '').trim(),
          name: (el.label || el.getAttribute('label') || '').trim(),
          ext: extMatch ? extMatch[1].toLowerCase() : '',
        });
        if (out.length >= 20) break;
      }
    } catch (_) { /* ignore */ }
    return out;
  }

  const NON_THUMB_URL_RE = /\.(?:svgz?|ico|cur)(?:$|[?#])/i;
  const AVIF_URL_RE = /\.avif(?:$|[?#])/i;
  const META_LOGO_PATH_RE = /(?:^|[\/_.-])(?:favicon|apple-touch-icon|site[-_]?logo|brand[-_]?logo|sprite|avatar)(?:[\/_.-]|$)/i;
  const SECONDARY_SECTION_RE = /\b(?:related|recommend\w*|similar|more[-_\s]?like|up[-_\s]?next|sidebar|aside|comment\w*|chat|footer|navbar|nav[-_]?bar|topbar|site[-_]?header|advert|sponsor)\b/i;
  const POSTER_HINT_RE = /\b(?:poster|cover|backdrop|artwork|keyart|thumb(?:nail)?|banner|hero)\b/i;
  const TITLE_STOPWORDS = new Set([
    'watch', 'episode', 'episodes', 'season', 'online', 'free', 'full', 'movie', 'series', 'anime',
    'video', 'stream', 'streaming', 'download', 'sub', 'dub', 'subbed', 'dubbed', 'eng', 'english',
    'hd', '1080p', '720p', '4k', 'the', 'and', 'for', 'with', 'from', 'part', 'official', 'trailer',
  ]);

  function resolveHttpUrl(raw) {
    if (typeof raw !== 'string') return '';
    const trimmed = raw.trim();
    if (!trimmed || trimmed.length > 2048 || /^(?:data|blob|javascript):/i.test(trimmed)) return '';
    try {
      const href = new URL(trimmed, location.href).href;
      return isCapturableUrl(href) ? href : '';
    } catch (_) {
      return '';
    }
  }

  function pickImgSrc(img) {
    const candidates = [
      img.currentSrc,
      img.src,
      img.getAttribute('data-src'),
      img.getAttribute('data-lazy-src'),
      img.getAttribute('data-original'),
    ];
    let avifFallback = '';
    for (const raw of candidates) {
      const u = resolveHttpUrl(raw || '');
      if (!u || NON_THUMB_URL_RE.test(u)) continue;
      if (AVIF_URL_RE.test(u)) {
        if (!avifFallback) avifFallback = u;
        continue;
      }
      return u;
    }
    const srcset = img.getAttribute('srcset') || '';
    if (srcset) {
      for (const part of srcset.split(',')) {
        const raw = part.trim().split(/\s+/)[0];
        const u = resolveHttpUrl(raw || '');
        if (u && !NON_THUMB_URL_RE.test(u) && !AVIF_URL_RE.test(u)) return u;
      }
    }
    return avifFallback;
  }

  function extractTitleTokens() {
    const parts = [];
    if (typeof document.title === 'string' && document.title.trim()) parts.push(document.title.trim());
    try {
      const h1 = document.querySelector('main h1, article h1, h1');
      if (h1 && h1.textContent) parts.push(h1.textContent.trim().slice(0, 160));
    } catch (_) { /* ignore */ }
    const tokens = new Set();
    for (const p of parts) {
      const words = p.toLowerCase().match(/[a-z0-9]{3,}/g) || [];
      for (const w of words) {
        if (!TITLE_STOPWORDS.has(w) && !/^\d+$/.test(w)) tokens.add(w);
        if (tokens.size >= 16) break;
      }
    }
    return tokens;
  }

  function countTokenOverlap(text, titleTokens) {
    if (!text || titleTokens.size === 0) return 0;
    const words = new Set(String(text).toLowerCase().match(/[a-z0-9]{3,}/g) || []);
    let hits = 0;
    for (const w of words) {
      if (titleTokens.has(w)) hits++;
    }
    return hits;
  }

  function isInSecondarySection(el) {
    let cur = el;
    for (let depth = 0; depth < 7 && cur && cur !== document.body && cur !== document.documentElement; depth++) {
      const tag = (cur.tagName || '').toUpperCase();
      if (tag === 'HEADER' || tag === 'NAV' || tag === 'FOOTER' || tag === 'ASIDE') return true;
      const cls = typeof cur.className === 'string' ? cur.className : '';
      const id = cur.id || '';
      const label = cur.getAttribute ? (cur.getAttribute('aria-label') || '') : '';
      if (SECONDARY_SECTION_RE.test(cls + ' ' + id + ' ' + label)) return true;
      cur = cur.parentElement;
    }
    return false;
  }

  function findVideosBounded() {
    const found = Array.from(document.querySelectorAll('video'));
    if (found.length > 0) return found;
    // Pierce up to 120 open Shadow DOM hosts (e.g. Vidstack / web-component players).
    try {
      const all = document.querySelectorAll('*');
      let scanned = 0;
      for (const el of all) {
        if (++scanned > 120) break;
        if (!el.shadowRoot) continue;
        for (const v of el.shadowRoot.querySelectorAll('video')) {
          found.push(v);
        }
        if (found.length > 0) break;
      }
    } catch (_) { /* ignore */ }
    return found;
  }

  function findPlayerRect(bestVideo) {
    if (bestVideo) {
      const r = bestVideo.getBoundingClientRect();
      if (r.width >= 160 && r.height >= 90) return r;
    }
    // Video may live inside a cross-origin iframe; use the largest visible iframe as player reference.
    let bestRect = null;
    let bestArea = 0;
    try {
      let checked = 0;
      for (const f of document.querySelectorAll('iframe')) {
        if (++checked > 16) break;
        const r = f.getBoundingClientRect();
        if (r.width >= 240 && r.height >= 135) {
          const area = r.width * r.height;
          if (area > bestArea) {
            bestArea = area;
            bestRect = r;
          }
        }
      }
    } catch (_) { /* ignore */ }
    return bestRect;
  }

  function collectMainContentPosters(playerRect) {
    const titleTokens = extractTitleTokens();
    let bestTitleMatch = '';
    let bestTitleScore = 0;
    let bestNearPlayer = '';
    let bestNearScore = 0;

    let checked = 0;
    for (const img of document.querySelectorAll('img')) {
      if (++checked > 80) break;
      const src = pickImgSrc(img);
      if (!src || META_LOGO_PATH_RE.test(src)) continue;
      const r = img.getBoundingClientRect();
      const w = r.width || img.naturalWidth || 0;
      const h = r.height || img.naturalHeight || 0;
      if (Math.min(w, h) < 64 || Math.max(w, h) < 100 || (w * h) < 8000) continue;
      const aspect = w / h;
      if (aspect > 3.5 || aspect < 0.28) continue;
      try {
        const st = getComputedStyle(img);
        if (st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity) === 0) continue;
      } catch (_) { /* ignore */ }
      if (isInSecondarySection(img)) continue;

      const alt = (img.getAttribute('alt') || '') + ' ' + (img.getAttribute('title') || '');
      const clsId = (typeof img.className === 'string' ? img.className : '') + ' ' + (img.id || '') + ' '
        + (img.parentElement && typeof img.parentElement.className === 'string' ? img.parentElement.className : '');
      const titleHits = countTokenOverlap(alt, titleTokens);

      let colBonus = 0;
      let vertBonus = 0;
      let inPlayerColumn = false;
      if (playerRect) {
        const overlapX = Math.min(r.right, playerRect.right) - Math.max(r.left, playerRect.left);
        if (overlapX > Math.min(w, playerRect.width) * 0.4) {
          inPlayerColumn = true;
          colBonus = 200;
        } else {
          colBonus = -250;
        }
        const dy = r.top >= playerRect.bottom
          ? r.top - playerRect.bottom
          : (playerRect.top >= r.bottom ? playerRect.top - r.bottom : 0);
        if (dy <= 650) vertBonus = Math.round(160 * (1 - dy / 700));
      }
      const semanticBonus = POSTER_HINT_RE.test(clsId) ? 90 : 0;
      const areaBonus = Math.min(90, Math.round(Math.sqrt(w * h) / 6));

      if (titleHits > 0 && (!playerRect || inPlayerColumn)) {
        const score = 400 + titleHits * 180 + colBonus + vertBonus + semanticBonus + areaBonus;
        if (score > bestTitleScore) {
          bestTitleScore = score;
          bestTitleMatch = src;
        }
      }
      if (inPlayerColumn && vertBonus > 20) {
        const score = colBonus + vertBonus + semanticBonus + areaBonus;
        if (score >= 280 && score > bestNearScore) {
          bestNearScore = score;
          bestNearPlayer = src;
        }
      }
    }
    return { titleMatch: bestTitleMatch, nearPlayer: bestNearPlayer };
  }

  function captureVideoFrame(video) {
    if (!video || video.readyState < 2) return '';
    const vw = video.videoWidth || 0;
    const vh = video.videoHeight || 0;
    if (vw < 64 || vh < 64) return '';
    try {
      const scale = Math.min(1, 320 / vw, 180 / vh);
      const cw = Math.max(32, Math.round(vw * scale));
      const ch = Math.max(18, Math.round(vh * scale));
      const canvas = document.createElement('canvas');
      canvas.width = cw;
      canvas.height = ch;
      const ctx = canvas.getContext('2d');
      if (!ctx) return '';
      ctx.drawImage(video, 0, 0, cw, ch);
      // Reject solid black / uniform fade frames via a cheap 16-point sample.
      const data = ctx.getImageData(0, 0, cw, ch).data;
      let minLuma = 255;
      let maxLuma = 0;
      let sumLuma = 0;
      let samples = 0;
      for (let gy = 1; gy <= 4; gy++) {
        for (let gx = 1; gx <= 4; gx++) {
          const x = Math.min(cw - 1, Math.floor((cw * gx) / 5));
          const y = Math.min(ch - 1, Math.floor((ch * gy) / 5));
          const idx = (y * cw + x) * 4;
          const luma = (data[idx] * 299 + data[idx + 1] * 587 + data[idx + 2] * 114) / 1000;
          if (luma < minLuma) minLuma = luma;
          if (luma > maxLuma) maxLuma = luma;
          sumLuma += luma;
          samples++;
        }
      }
      if (samples === 0 || (maxLuma - minLuma < 8 && (sumLuma / samples) < 16)) {
        return '';
      }
      const dataUrl = canvas.toDataURL('image/jpeg', 0.8);
      return dataUrl && dataUrl.length <= 65536 ? dataUrl : '';
    } catch (_) {
      return ''; // Tainted cross-origin video canvas: skip silently.
    }
  }

  function extractCssBgUrl(el) {
    try {
      const bg = getComputedStyle(el).backgroundImage || '';
      const m = bg.match(/url\(\s*(['"]?)(.*?)\1\s*\)/i);
      return m ? resolveHttpUrl(m[2]) : '';
    } catch (_) {
      return '';
    }
  }

  function collectPageSiteName() {
    try {
      const el = document.querySelector('meta[property="og:site_name" i], meta[name="application-name" i]');
      const v = el ? (el.getAttribute('content') || '').trim() : '';
      return v.length <= 80 ? v : '';
    } catch (_) {
      return '';
    }
  }

  function collectJsonLdThumbnail() {
    try {
      const scripts = document.querySelectorAll('script[type="application/ld+json"]');
      const extract = (node, depth) => {
        if (!node || depth > 4) return '';
        if (typeof node === 'string') return resolveHttpUrl(node);
        if (Array.isArray(node)) {
          for (const item of node) {
            const u = extract(item, depth + 1);
            if (u && !NON_THUMB_URL_RE.test(u)) return u;
          }
          return '';
        }
        if (typeof node === 'object') {
          for (const k of ['thumbnailUrl', 'thumbnail', 'image']) {
            if (node[k]) {
              const u = extract(node[k], depth + 1);
              if (u && !NON_THUMB_URL_RE.test(u) && !META_LOGO_PATH_RE.test(u)) return u;
            }
          }
          if (node.url && typeof node.url === 'string' && depth > 0) {
            const u = resolveHttpUrl(node.url);
            if (u && !NON_THUMB_URL_RE.test(u)) return u;
          }
          if (node['@graph']) return extract(node['@graph'], depth + 1);
        }
        return '';
      };
      let checked = 0;
      for (const s of scripts) {
        if (++checked > 5) break;
        const text = s.textContent || '';
        if (!text || text.length > 65536) continue;
        try {
          const parsed = JSON.parse(text);
          const found = extract(parsed, 0);
          if (found) return found;
        } catch (_) { /* ignore malformed JSON-LD */ }
      }
    } catch (_) { /* ignore */ }
    return '';
  }

  function collectPageThumbnail(allowFrameCapture) {
    try {
      // 1) Direct `<video poster="...">` (highest confidence, always current in SPAs and iframes).
      let bestVideo = null;
      let bestVideoArea = -1;
      let bestPoster = '';
      let bestPosterArea = -1;
      for (const v of findVideosBounded()) {
        const rect = v.getBoundingClientRect();
        const area = Math.max(0, rect.width) * Math.max(0, rect.height);
        if (area > bestVideoArea) {
          bestVideoArea = area;
          bestVideo = v;
        }
        const poster = resolveHttpUrl(v.poster || v.getAttribute('poster') || '');
        if (poster && !NON_THUMB_URL_RE.test(poster) && area >= bestPosterArea) {
          bestPosterArea = area;
          bestPoster = poster;
        }
      }
      if (bestPoster) return bestPoster;

      // 2) Visible poster/backdrop `<img>` or CSS `background-image` inside the video player container
      //    (handles custom JS players & SPAs that render a poster overlay rather than `<video poster>`).
      if (bestVideo) {
        let bestImg = '';
        let bestImgArea = 0;
        let container = bestVideo.parentElement;
        for (let depth = 0; depth < 4 && container && container !== document.body && container !== document.documentElement; depth++) {
          let checked = 0;
          for (const img of container.querySelectorAll('img')) {
            if (++checked > 24) break;
            const src = pickImgSrc(img);
            if (!src || META_LOGO_PATH_RE.test(src)) continue;
            const r = img.getBoundingClientRect();
            const w = r.width || img.naturalWidth || 0;
            const h = r.height || img.naturalHeight || 0;
            if (Math.min(w, h) < 72 || Math.max(w, h) < 110) continue;
            const area = w * h;
            if (area > bestImgArea) {
              bestImgArea = area;
              bestImg = src;
            }
          }
          if (!bestImg) {
            const bgCandidates = [container, ...Array.from(container.querySelectorAll('[class*="poster" i], [class*="backdrop" i], [class*="thumb" i], [style*="background" i]')).slice(0, 12)];
            for (const el of bgCandidates) {
              const bg = extractCssBgUrl(el);
              if (!bg || NON_THUMB_URL_RE.test(bg) || META_LOGO_PATH_RE.test(bg)) continue;
              const r = el.getBoundingClientRect();
              if (Math.min(r.width, r.height) >= 72 && Math.max(r.width, r.height) >= 110) {
                const area = r.width * r.height;
                if (area > bestImgArea) {
                  bestImgArea = area;
                  bestImg = bg;
                }
              }
            }
          }
          if (bestImg) return bestImg;
          container = container.parentElement;
        }
      }

      // 3) Main-content poster `<img>` whose alt/title matches the live page title (beats static
      //    site-wide `og:image` banners on client-side SPAs while excluding sidebars/related cards).
      const playerRect = findPlayerRect(bestVideo);
      const mainPosters = collectMainContentPosters(playerRect);
      if (mainPosters.titleMatch) return mainPosters.titleMatch;

      // 4) Standard OpenGraph / Twitter / JSON-LD page metadata.
      const metaSelectors = [
        'meta[property="og:image:secure_url" i]',
        'meta[property="og:image" i]',
        'meta[name="twitter:image" i]',
        'meta[name="twitter:image:src" i]',
        'link[rel="image_src" i]',
      ];
      for (const sel of metaSelectors) {
        const el = document.querySelector(sel);
        if (!el) continue;
        const raw = el.getAttribute('content') || el.getAttribute('href') || '';
        const u = resolveHttpUrl(raw);
        if (u && !NON_THUMB_URL_RE.test(u) && !META_LOGO_PATH_RE.test(u)) return u;
      }

      const ldThumb = collectJsonLdThumbnail();
      if (ldThumb) return ldThumb;

      // 5) Main-column poster directly near the video/iframe player when no `og:image` exists.
      if (mainPosters.nearPlayer) return mainPosters.nearPlayer;

      // 6) Last resort on explicit user click only: capture a bounded 320x180 JPEG frame from
      //    an already-playing MSE/CORS-accessible `<video>` element (zero network requests).
      if (allowFrameCapture && bestVideo) {
        const frameData = captureVideoFrame(bestVideo);
        if (frameData) return frameData;
      }
    } catch (_) { /* ignore */ }
    return '';
  }

  function reportFrameMedia(force) {
    const mediaUrls = collectPageMediaStreams();
    const subtitles = collectPageSubtitles();
    const title = typeof document.title === 'string' ? document.title.trim() : '';
    const siteName = collectPageSiteName();
    const thumbnail = collectPageThumbnail();
    const sig = title + '\n' + siteName + '\n' + thumbnail + '\n' + mediaUrls.join('\n') + '\n--\n' + subtitles.map((s) => s.url).join('\n');
    if (!force && sig === lastFrameSig) return;
    lastFrameSig = sig;
    if (!title && !thumbnail && mediaUrls.length === 0 && subtitles.length === 0) return;
    notifyBackground({
      type: 'sdm-frame-media',
      title,
      siteName,
      thumbnail,
      frameUrl: location.href,
      mediaUrls,
      subtitles,
    });
  }

  reportTopUrl(true);
  document.addEventListener('__sdm_manifest__', (e) => {
    try {
      const data = e && typeof e.detail === 'string' ? JSON.parse(e.detail) : null;
      if (!data || !isCapturableUrl(data.url)) return;
      notifyBackground({
        type: 'sdm-detected-manifest',
        url: data.url,
        kind: data.kind || 'hls',
        isMaster: !!data.isMaster,
        title: typeof document.title === 'string' ? document.title.trim() : '',
        siteName: collectPageSiteName(),
        thumbnail: collectPageThumbnail(),
        frameUrl: location.href,
      });
    } catch (_) { /* ignore */ }
  });
  document.addEventListener('__sdm_subtitle__', (e) => {
    try {
      const data = e && typeof e.detail === 'string' ? JSON.parse(e.detail) : null;
      if (!data || !isCapturableUrl(data.url)) return;
      notifyBackground({
        type: 'sdm-detected-subtitle',
        url: data.url,
        ext: data.ext || '',
        lang: data.lang || '',
        name: data.name || '',
        ignore: !!data.ignore,
        frameUrl: location.href,
      });
    } catch (_) { /* ignore */ }
  });
  if (window === window.top) {
    if (typeof navigation !== 'undefined' && typeof navigation.addEventListener === 'function') {
      navigation.addEventListener('navigatesuccess', () => reportTopUrl(false));
    }
    window.addEventListener('DOMContentLoaded', () => { reportTopUrl(true); reportFrameMedia(false); }, true);
    window.addEventListener('pageshow', () => { reportTopUrl(true); reportFrameMedia(false); }, true);
    window.addEventListener('popstate', () => reportTopUrl(false), true);
    window.addEventListener('hashchange', () => reportTopUrl(false), true);
    window.addEventListener('yt-navigate-finish', () => reportTopUrl(true), true);
  } else {
    window.addEventListener('DOMContentLoaded', () => reportFrameMedia(false), true);
    window.addEventListener('pageshow', () => reportFrameMedia(false), true);
  }
  document.addEventListener('loadedmetadata', (e) => {
    if (e && e.target && e.target.tagName === 'VIDEO') reportFrameMedia(false);
  }, true);
  document.addEventListener('play', (e) => {
    if (e && e.target && e.target.tagName === 'VIDEO') reportFrameMedia(false);
  }, true);
  document.addEventListener('canplay', (e) => {
    if (e && e.target && e.target.tagName === 'VIDEO') reportFrameMedia(false);
  }, true);

  if (api.runtime.onMessage) {
    api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
      if (!msg || msg.type !== 'sdm-probe-frame') return;
      sendResponse({
        title: typeof document.title === 'string' ? document.title.trim() : '',
        siteName: collectPageSiteName(),
        thumbnail: collectPageThumbnail(Boolean(msg.allowFrameCapture)),
        frameUrl: location.href,
        mediaUrls: collectPageMediaStreams(),
        subtitles: collectPageSubtitles(),
      });
    });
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
