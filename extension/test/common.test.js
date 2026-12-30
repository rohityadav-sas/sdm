'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');

// ---- a tiny fake of the Chrome (callback style) extension API --------------
function makeChrome(opts = {}) {
  const calls = { events: [], native: [], pause: [], resume: [], cancel: [], erase: [], cookies: [] };
  const store = Object.assign({}, opts.storage || {});
  const erased = new Set();
  const chrome = {
    runtime: {
      id: 'test-id',
      lastError: null,
      sendNativeMessage(host, msg, cb) {
        calls.events.push('native');
        calls.native.push({ host, msg });
        setImmediate(() => {
          if (opts.nativeError) { chrome.runtime.lastError = { message: opts.nativeError }; cb(undefined); chrome.runtime.lastError = null; }
          else cb(opts.reply || { ok: true, version: '0.7.0' });
        });
      },
    },
    storage: { local: {
      get(defaults, cb) { cb(Object.assign({}, defaults, store)); },
      set(patch, cb) { Object.assign(store, patch); cb && cb(); },
    } },
    cookies: { getAll(q, cb) { calls.cookies.push(q); cb(typeof opts.cookies === 'function' ? opts.cookies(q) : (opts.cookies || [])); } },
    downloads: {
      pause(id, cb) { calls.events.push('pause'); calls.pause.push(id); cb(); },
      resume(id, cb) { calls.events.push('resume'); calls.resume.push(id); cb(); },
      cancel(id, cb) { calls.events.push('cancel'); calls.cancel.push(id); cb(); },
      search(q, cb) { cb(erased.has(q.id) ? [] : [{ id: q.id, danger: opts.danger || 'safe' }]); },
      erase(q, cb) {
        calls.events.push('erase');
        calls.erase.push(q);
        if (!opts.stickyEraseUntil || calls.erase.length >= opts.stickyEraseUntil) erased.add(q.id);
        cb([q.id]);
      },
    },
  };
  return { chrome, calls, store };
}

function load(opts) {
  const env = makeChrome(opts);
  global.chrome = env.chrome;
  Object.defineProperty(globalThis, 'navigator', { value: { userAgent: 'TestAgent/1.0' }, configurable: true, writable: true });
  delete require.cache[require.resolve('../common.js')];
  const V = require('../common.js');
  return Object.assign({ V }, env);
}

test('hands an http download to SDM, cancels, and erases the browser entry', async () => {
  const { V, calls, store } = load({ cookies: [{ name: 'sid', value: 'abc' }, { name: 'x', value: '1' }] });
  const ok = await V.captureDownload({ id: 7, url: 'https://example.com/file.zip', referrer: 'https://example.com/page', filename: '/home/u/Downloads/file.zip', fileSize: 5000000, mime: 'application/zip' }, { eraseDelayMs: 0 });
  assert.equal(ok, true);
  assert.equal(calls.native.length, 1);
  const m = calls.native[0];
  assert.equal(m.host, 'com.sdm.host');
  assert.equal(m.msg.type, 'add');
  assert.equal(m.msg.url, 'https://example.com/file.zip');
  assert.equal(m.msg.headers.Cookie, 'sid=abc; x=1');
  assert.equal(m.msg.headers.Referer, 'https://example.com/page');
  assert.equal(m.msg.headers['User-Agent'], 'TestAgent/1.0');
  assert.equal(m.msg.filename, 'file.zip');
  assert.equal(m.msg.intercept, true);
  assert.equal(m.msg.verified, true);
  assert.deepEqual(calls.pause, [7]);
  assert.deepEqual(calls.resume, []);
  assert.deepEqual(calls.cancel, [7]);
  assert.deepEqual(calls.erase, [{ id: 7 }]);
  assert.deepEqual(calls.events, ['pause', 'native', 'cancel', 'erase']);
  assert.equal(store.lastStatus.ok, true);
});

test('never cancels the browser download when SDM is unreachable', async () => {
  const { V, calls, store } = load({ nativeError: 'Specified native messaging host not found.' });
  const ok = await V.captureDownload({ id: 1, url: 'https://example.com/a.iso' });
  assert.equal(ok, false);
  assert.deepEqual(calls.pause, [1]);
  assert.deepEqual(calls.resume, [1]);
  assert.deepEqual(calls.cancel, []);
  assert.deepEqual(calls.erase, []);
  assert.equal(store.lastStatus.ok, false);
  assert.match(store.lastStatus.error, /not found/);
});

test('never cancels when SDM answers with an error', async () => {
  const { V, calls, store } = load({ reply: { ok: false, error: 'Not a web link' } });
  assert.equal(await V.captureDownload({ id: 2, url: 'https://example.com/a.iso' }), false);
  assert.deepEqual(calls.pause, [2]);
  assert.deepEqual(calls.resume, [2]);
  assert.deepEqual(calls.cancel, []);
  assert.equal(store.lastStatus.error, 'Not a web link');
});

test('leaves blob:, data:, file: and local Service Worker decrypt downloads to the browser', async () => {
  const { V, calls } = load();
  for (const url of [
    'blob:https://x/1',
    'data:text/plain,hi',
    'file:///tmp/a',
    'ftp://x/a',
    'https://limewire.com/decrypt/download?downloadId=9b346972-dc44-4792-9e06-9eac717b1b48',
  ]) {
    assert.equal(await V.captureDownload({ id: 3, url }), false, url);
  }
  assert.equal(
    await V.captureDownload({ id: 4, url: 'https://example.com/redir', finalUrl: 'https://limewire.com/decrypt/download?downloadId=1' }),
    false
  );
  assert.equal(calls.pause.length, 0);
  assert.equal(calls.native.length, 0);
});

test('does nothing while capture is switched off', async () => {
  const { V, calls } = load({ storage: { enabled: false } });
  assert.equal(await V.captureDownload({ id: 4, url: 'https://example.com/a.zip' }), false);
  assert.equal(calls.native.length, 0);
});

test('leaves incognito downloads in the browser', async () => {
  const { V, calls } = load();
  assert.equal(await V.captureDownload({ id: 10, url: 'https://example.com/private.zip', incognito: true }), false);
  assert.equal(calls.native.length, 0);
  assert.equal(calls.pause.length, 0);
});

test('skips files below the minimum size, but not unknown sizes', async () => {
  const { V, calls } = load({ storage: { minSizeMB: 10 } });
  assert.equal(await V.captureDownload({ id: 5, url: 'https://example.com/small.zip', fileSize: 2 * 1048576 }), false);
  assert.equal(calls.native.length, 0);
  assert.equal(await V.captureDownload({ id: 6, url: 'https://example.com/unknown.zip', fileSize: -1 }, { eraseDelayMs: 0 }), true);
  assert.equal(await V.captureDownload({ id: 8, url: 'https://example.com/big.zip', fileSize: 50 * 1048576 }, { eraseDelayMs: 0 }), true);
});

test('right-click "Download with SDM" sends the link with the page as referer', async () => {
  const { V, calls } = load();
  assert.equal(await V.captureLink('https://example.com/f.bin', 'https://example.com/downloads'), true);
  assert.equal(calls.native[0].msg.headers.Referer, 'https://example.com/downloads');
  assert.deepEqual(calls.cancel, []);
  assert.equal(await V.captureLink('javascript:alert(1)', ''), false);
  assert.equal(await V.captureLink('https://example.com/secret.bin', 'https://example.com/', { incognito: true }), false);
  assert.equal(calls.native.length, 1);
});

test('ping reports the version, or the reason it failed', async () => {
  let env = load();
  assert.deepEqual(await env.V.ping(), { ok: true, version: '0.7.0' });
  env = load({ nativeError: 'host not found' });
  const r = await env.V.ping();
  assert.equal(r.ok, false);
  assert.match(r.error, /host not found/);
});

test('captureDownload prefers finalUrl, defers suggest until cancel/decline, and erases immediately', async () => {
  const { V, calls } = load({ reply: { ok: true } });
  const suggestCalls = [];
  const ok = await V.captureDownload({
    id: 11,
    url: 'https://example.com/redir',
    finalUrl: 'https://cdn.example.com/app.zip',
    referrer: 'https://example.com/',
  }, {
    prePaused: true,
    suggest: () => { calls.events.push('suggest'); suggestCalls.push(true); },
  });
  assert.equal(ok, true);
  assert.equal(calls.native[0].msg.url, 'https://cdn.example.com/app.zip');
  assert.deepEqual(calls.pause, []);
  assert.deepEqual(calls.cancel, [11]);
  assert.deepEqual(calls.erase, [{ id: 11 }]);
  assert.deepEqual(suggestCalls, [true]);
  assert.deepEqual(calls.events, ['native', 'cancel', 'suggest', 'erase']);

  const env2 = load({ reply: { ok: false, error: 'Rejected' } });
  const ok2 = await env2.V.captureDownload({ id: 12, url: 'https://example.com/fail.zip' }, {
    prePaused: true,
    suggest: () => env2.calls.events.push('suggest'),
  });
  assert.equal(ok2, false);
  assert.deepEqual(env2.calls.resume, [12]);
  assert.deepEqual(env2.calls.cancel, []);
  assert.deepEqual(env2.calls.events, ['native', 'resume', 'suggest']);
});

test('connectNative reuses a persistent port, auto-disconnects on idle, and reconnects cleanly', async () => {
  const { V, calls, chrome } = load();
  const ports = [];
  chrome.runtime.connectNative = (host) => {
    const msgListeners = [];
    const discListeners = [];
    const p = {
      host,
      posted: [],
      disconnected: false,
      onMessage: { addListener: (fn) => msgListeners.push(fn) },
      onDisconnect: { addListener: (fn) => discListeners.push(fn) },
      postMessage(m) {
        if (p.disconnected) throw new Error('disconnected');
        calls.native.push({ host, msg: m });
        p.posted.push(m);
        setImmediate(() => msgListeners.forEach((fn) => fn({ ok: true, version: '1.0.7' })));
      },
      disconnect() { p.disconnected = true; },
      simulateCrash(msg) {
        p.disconnected = true;
        chrome.runtime.lastError = { message: msg };
        discListeners.forEach((fn) => fn());
        chrome.runtime.lastError = null;
      },
    };
    ports.push(p);
    return p;
  };
  V.setIdleDisconnectMs(30);
  assert.equal((await V.ping()).ok, true);
  assert.equal((await V.ping()).ok, true);
  assert.equal(ports.length, 1, 'second message reuses open native port');
  assert.equal(ports[0].posted.length, 2);

  await new Promise((r) => setTimeout(r, 60));
  assert.equal(ports[0].disconnected, true, 'idle timer disconnects port');

  assert.equal((await V.ping()).ok, true);
  assert.equal(ports.length, 2, 'reconnects transparently after idle disconnect');
  V.disconnectNative();
});

test('does not disable Chrome download UI so non-SDM downloads still show completion popup', async () => {
  const { V, chrome } = load();
  const uiCalls = [];
  chrome.downloads.setUiOptions = (opts, cb) => {
    uiCalls.push(opts);
    cb && cb();
  };
  chrome.downloads.setShelfEnabled = (enabled) => {
    uiCalls.push({ enabled });
  };
  await V.getSettings();
  await V.setSettings({ enabled: true });
  assert.deepEqual(uiCalls, []);
});

test('skips images, web pages, Save As assets, and Chrome PDF viewer downloads', async () => {
  const { V, calls } = load();
  const skipped = [
    { id: 20, url: 'https://example.com/get?id=1', mime: 'image/jpeg', filename: '/tmp/photo.jpg' },
    { id: 21, url: 'https://example.com/avatar', mime: 'image/webp' },
    { id: 22, url: 'https://example.com/img?raw=1', mime: 'application/octet-stream', filename: 'pic.png' },
    { id: 23, url: 'https://example.com/photo.avif' },
    { id: 24, url: 'https://example.com/article', mime: 'text/html; charset=utf-8', filename: 'article.html' },
    { id: 25, url: 'https://example.com/saved.mhtml', mime: 'multipart/related' },
    { id: 26, url: 'https://example.com/doc.pdf', byExtensionId: 'mhjfbmdgcfjbbpaeojofohoefgiehjai' },
    { id: 27, url: 'https://example.com/export.json', byExtensionId: 'other-extension-id' },
  ];
  for (const item of skipped) {
    assert.equal(await V.captureDownload(item), false, JSON.stringify(item));
  }
  assert.equal(calls.pause.length, 0);
  assert.equal(calls.native.length, 0);

  // Disk .img and archives from .html downloaders (with real zip filename/mime) still capture.
  assert.equal(await V.captureDownload({ id: 28, url: 'https://example.com/ubuntu.img', mime: 'application/octet-stream' }, { eraseDelayMs: 0 }), true);
  assert.equal(await V.captureDownload({ id: 29, url: 'https://example.com/download.html?id=1', mime: 'application/zip', filename: 'bundle.zip' }, { eraseDelayMs: 0 }), true);
});

test('isDirectDownloadLink and captureClick intercept direct downloads and skip viewer/inline/image URLs', async () => {
  const { V, calls, store } = load({ cookies: [{ name: 'c', value: '1' }], reply: { ok: true } });
  assert.equal(V.isDirectDownloadLink('https://example.com/app.zip?dl=1', false), true);
  assert.equal(V.isDirectDownloadLink('https://example.com/setup.exe', false), true);
  assert.equal(V.isDirectDownloadLink('https://example.com/ubuntu.img', false), true);
  assert.equal(V.isDirectDownloadLink('https://github.com/org/repo/blob/main/foo.zip', false), false);
  assert.equal(V.isDirectDownloadLink('https://example.com/export', true), true);
  assert.equal(V.isDirectDownloadLink('https://example.com/export', true, 'report.csv'), true);
  assert.equal(V.isDirectDownloadLink('https://example.com/photo.png', true), false);
  assert.equal(V.isDirectDownloadLink('https://example.com/avatar', true, 'avatar.webp'), false);
  assert.equal(V.isDirectDownloadLink('https://example.com/page.html', true), false);
  assert.equal(V.isDirectDownloadLink('https://example.com/doc.pdf', false), false);
  assert.equal(V.isDirectDownloadLink('https://example.com/video.mp4', false), false);
  assert.equal(V.isDirectDownloadLink('https://limewire.com/decrypt/download?id=1', true), false);
  assert.equal(V.isDirectDownloadLink('blob:https://example.com/123', true), false);

  const ok = await V.captureClick('https://example.com/file.zip', 'https://example.com/index.html', { filename: 'custom.zip' });
  assert.equal(ok, true);
  assert.equal(calls.native[0].msg.type, 'add');
  assert.equal(calls.native[0].msg.intercept, true);
  assert.equal(calls.native[0].msg.verified, undefined);
  assert.equal(calls.native[0].msg.filename, 'custom.zip');
  assert.equal(calls.native[0].msg.headers.Cookie, 'c=1');
  assert.equal(store.lastStatus.ok, true);
});

test('background listeners skip Save Image As and defer suggest until SDM answers', async () => {
  const { chrome, calls } = load({ reply: { ok: true } });
  const listeners = { created: [], determining: [], message: [], installed: [], startup: [], menuClicked: [] };
  chrome.runtime.onMessage = { addListener: (fn) => listeners.message.push(fn) };
  chrome.runtime.onInstalled = { addListener: (fn) => listeners.installed.push(fn) };
  chrome.runtime.onStartup = { addListener: (fn) => listeners.startup.push(fn) };
  chrome.contextMenus = { removeAll: (cb) => cb && cb(), create: () => {}, onClicked: { addListener: (fn) => listeners.menuClicked.push(fn) } };
  chrome.downloads.onCreated = { addListener: (fn) => listeners.created.push(fn) };
  chrome.downloads.onDeterminingFilename = { addListener: (fn) => listeners.determining.push(fn) };

  delete require.cache[require.resolve('../background.js')];
  require('../background.js');
  await new Promise((r) => setImmediate(r));
  const addCalls = () => calls.native.filter((c) => c.msg.type === 'add');

  // 1) Mark an extensionless image URL via contextmenu ("Save image as...")
  listeners.message[0]({ type: 'sdm-mark-save-as', urls: ['https://cdn.example.com/media/12345'] }, {}, () => {});
  let suggested = false;
  const ret1 = listeners.determining[0]({
    id: 50,
    url: 'https://cdn.example.com/media/12345',
    mime: 'application/octet-stream',
    state: 'in_progress',
  }, () => { suggested = true; });
  assert.equal(ret1, undefined);
  assert.equal(suggested, true);
  assert.equal(addCalls().length, 0);

  // 2) Normal small download waits for SDM before suggest(), then cancels & erases
  let smallSuggested = false;
  const ret2 = listeners.determining[0]({
    id: 51,
    url: 'https://example.com/download?id=9',
    mime: 'application/zip',
    filename: 'small.zip',
    state: 'in_progress',
  }, () => { smallSuggested = true; });
  assert.equal(ret2, true);
  assert.equal(smallSuggested, false, 'must defer suggest until SDM accepts');
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(smallSuggested, true);
  assert.equal(addCalls().length, 1);
  assert.deepEqual(calls.cancel, [51]);
  assert.deepEqual(calls.erase, [{ id: 51 }]);

  // 3) onCreated skips forced-path saves (e.g. Save Page As with filename already set)
  listeners.created[0]({
    id: 52,
    url: 'https://example.com/page.html',
    filename: '/home/u/Downloads/page.html',
    state: 'in_progress',
  });
  assert.equal(calls.pause.length, 1); // only id 51 from test 2
  assert.equal(addCalls().length, 1);

  // 4) Pre-paused download whose MIME turns out to be image/png is resumed and suggested
  listeners.created[0]({
    id: 53,
    url: 'https://example.com/get-asset?id=7',
    mime: 'application/octet-stream',
    state: 'in_progress',
  });
  let imgSuggested = false;
  const ret4 = listeners.determining[0]({
    id: 53,
    url: 'https://example.com/get-asset?id=7',
    mime: 'image/png',
    filename: 'avatar.png',
    state: 'in_progress',
  }, () => { imgSuggested = true; });
  assert.equal(ret4, undefined);
  assert.equal(imgSuggested, true);
  assert.deepEqual(calls.resume, [53]);
  assert.equal(addCalls().length, 1);
});

test('syncExtractors and isSupportedVideoPage detect yt-dlp sites in O(1) and wire 1-click action', async () => {
  const { V, calls, chrome } = load({
    cookies: [{ name: 'sid', value: 'secret' }],
    reply: {
      ok: true,
      stamp: 'v-new',
      domains: ['youtube.com', '24tv.ua'],
      names: ['pornhub', 'xvideos', 'futurenewsite'],
    },
  });
  const actionState = { popups: [], titles: [], clicked: [] };
  const listeners = { created: [], determining: [], message: [], installed: [], startup: [], menuClicked: [] };
  chrome.runtime.onMessage = { addListener: (fn) => listeners.message.push(fn) };
  chrome.runtime.onInstalled = { addListener: (fn) => listeners.installed.push(fn) };
  chrome.runtime.onStartup = { addListener: (fn) => listeners.startup.push(fn) };
  chrome.contextMenus = { removeAll: (cb) => cb && cb(), create: () => {}, onClicked: { addListener: (fn) => listeners.menuClicked.push(fn) } };
  chrome.downloads.onCreated = { addListener: (fn) => listeners.created.push(fn) };
  chrome.downloads.onDeterminingFilename = { addListener: (fn) => listeners.determining.push(fn) };
  chrome.action = {
    setPopup: (o) => actionState.popups.push(o),
    setTitle: (o) => actionState.titles.push(o),
    onClicked: { addListener: (fn) => actionState.clicked.push(fn) },
  };

  assert.equal(await V.syncExtractors(), true);
  assert.equal(V.isSupportedVideoPage('https://www.pornhub.com/view_video.php?viewkey=6ad755e88a4c8'), true);
  assert.equal(V.isSupportedVideoPage('https://www.youtube.com/watch?v=NiVVvkUCWZo'), true);
  assert.equal(V.isSupportedVideoPage('https://www.youtube.com/'), false);
  assert.equal(V.isSupportedVideoPage('https://www.futurenewsite.io/watch/99'), true);
  assert.equal(V.isSupportedVideoPage('https://24tv.ua/news/1'), true);
  assert.equal(V.isSupportedVideoPage('https://www.pornhub.com/'), false);
  assert.equal(V.isSupportedVideoPage('https://www.dropbox.com/s/123/file'), false);
  assert.equal(V.isSupportedVideoPage('https://example.com/movie.mp4'), false);

  assert.equal(await V.openInSdm('https://www.pornhub.com/view_video.php?viewkey=1', { incognito: false }), true);
  assert.equal(calls.native.at(-1).msg.open_dialog, true);
  assert.equal(calls.native.at(-1).msg.headers.Cookie, 'sid=secret');

  assert.equal(await V.openInSdm('https://www.pornhub.com/view_video.php?viewkey=2', { incognito: true }), true);
  assert.equal(calls.native.at(-1).msg.open_dialog, true);
  assert.equal(calls.native.at(-1).msg.headers.Cookie, undefined);

  const tabListeners = { updated: [], activated: [] };
  chrome.tabs = {
    onRemoved: { addListener: () => {} },
    onUpdated: { addListener: (fn) => tabListeners.updated.push(fn) },
    onActivated: { addListener: (fn) => tabListeners.activated.push(fn) },
    get: (id, cb) => cb({ id, url: 'https://www.youtube.com/watch?v=NiVVvkUCWZo' }),
  };

  delete require.cache[require.resolve('../background.js')];
  require('../background.js');
  await new Promise((r) => setTimeout(r, 30));

  listeners.message[0]({ type: 'sdm-tab-url', url: 'https://www.pornhub.com/view_video.php?viewkey=abc' }, { tab: { id: 10 } }, () => {});
  assert.deepEqual(actionState.popups.at(-1), { tabId: 10, popup: '' });
  assert.deepEqual(actionState.titles.at(-1), { tabId: 10, title: 'Open in SDM' });

  // Reloading / navigating a second supported URL on the same tab must re-apply setPopup (never skip due to stale cache).
  const countBefore = actionState.popups.length;
  listeners.message[0]({ type: 'sdm-tab-url', url: 'https://www.youtube.com/watch?v=NiVVvkUCWZo' }, { tab: { id: 10 } }, () => {});
  assert.equal(actionState.popups.length, countBefore + 1);
  assert.deepEqual(actionState.popups.at(-1), { tabId: 10, popup: '' });

  // tabs.onUpdated and tabs.onActivated also re-apply per-tab popup after Chrome resets it.
  tabListeners.updated[0](10, { status: 'complete' }, { id: 10, url: 'https://www.youtube.com/watch?v=NiVVvkUCWZo' });
  assert.equal(actionState.popups.length, countBefore + 2);
  assert.deepEqual(actionState.popups.at(-1), { tabId: 10, popup: '' });

  tabListeners.activated[0]({ tabId: 10 });
  assert.equal(actionState.popups.length, countBefore + 3);
  assert.deepEqual(actionState.popups.at(-1), { tabId: 10, popup: '' });

  listeners.message[0]({ type: 'sdm-tab-url', url: 'https://github.com/rust-lang/rust' }, { tab: { id: 10 } }, () => {});
  assert.deepEqual(actionState.popups.at(-1), { tabId: 10, popup: 'popup.html' });
  assert.deepEqual(actionState.titles.at(-1), { tabId: 10, title: 'SDM' });

  actionState.clicked[0]({ id: 10, url: 'https://www.pornhub.com/view_video.php?viewkey=abc', incognito: false });
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(calls.native.at(-1).msg.type, 'add');
  assert.equal(calls.native.at(-1).msg.open_dialog, true);
  assert.equal(calls.native.at(-1).msg.url, 'https://www.pornhub.com/view_video.php?viewkey=abc');
});

test('captures embedded HLS/video streams from arbitrary sites via webRequest and frame title hints', async () => {
  const { V, calls, chrome } = load({
    cookies: [{ name: 'cf_clearance', value: 'ok123' }],
    reply: { ok: true },
  });
  assert.equal(V.isStreamManifestUrl('https://cdn.justfingram.com/hls/123/master.m3u8?x=1'), true);
  assert.equal(V.isStreamManifestUrl('https://cdn.example.com/movie.mp4'), false);
  assert.equal(V.isVideoStreamUrl('https://segments.justfingram.com/hls/123/seg_0000.ts'), false);
  assert.equal(V.isVideoStreamUrl('https://rr1---sn.googlevideo.com/videoplayback?mime=video/mp4'), false);
  assert.equal(V.cleanTitleHint('Redirecting...'), '');
  assert.equal(V.cleanTitleHint('  Bigg Boss 20  17th December 2026  '), 'Bigg Boss 20 17th December 2026');

  const best = V.pickBestMedia([
    V.classifyMediaCandidate({ url: 'https://cdn.example.com/teaser.mp4', contentLength: 200000, ts: 1 }),
    V.classifyMediaCandidate({ url: 'https://cdn.justfingram.com/hls/123/master.m3u8', frameId: 5, referer: 'https://justfingram.com/', ts: 2 }),
    V.classifyMediaCandidate({ url: 'https://cdn.justfingram.com/hls/123/level0.m3u8', frameId: 5, referer: 'https://justfingram.com/', ts: 3 }),
  ]);
  assert.equal(best.url, 'https://cdn.justfingram.com/hls/123/master.m3u8');

  const actionState = { popups: [], titles: [], clicked: [] };
  const listeners = { message: [], beforeReq: [], sendHdrs: [], recvHdrs: [], updated: [] };
  chrome.runtime.onMessage = { addListener: (fn) => listeners.message.push(fn) };
  chrome.runtime.onInstalled = { addListener: () => {} };
  chrome.runtime.onStartup = { addListener: () => {} };
  chrome.downloads.onCreated = { addListener: () => {} };
  chrome.downloads.onDeterminingFilename = { addListener: () => {} };
  chrome.tabs = {
    onRemoved: { addListener: () => {} },
    onUpdated: { addListener: (fn) => listeners.updated.push(fn) },
    onActivated: { addListener: () => {} },
  };
  chrome.action = {
    setPopup: (o) => actionState.popups.push(o),
    setTitle: (o) => actionState.titles.push(o),
    onClicked: { addListener: (fn) => actionState.clicked.push(fn) },
  };
  chrome.webRequest = {
    onBeforeRequest: { addListener: (fn, filter) => listeners.beforeReq.push({ fn, types: filter.types }) },
    onBeforeSendHeaders: { addListener: (fn) => listeners.sendHdrs.push(fn) },
    onHeadersReceived: { addListener: (fn) => listeners.recvHdrs.push(fn) },
  };

  delete require.cache[require.resolve('../background.js')];
  require('../background.js');
  await new Promise((r) => setTimeout(r, 20));

  const mainBefore = listeners.beforeReq.find((l) => l.types.includes('main_frame')).fn;
  const subBefore = listeners.beforeReq.find((l) => l.types.includes('xmlhttprequest')).fn;

  // 1. User opens cloaked host mediagraming.com -> initially popup.html.
  mainBefore({ tabId: 42, url: 'https://mediagraming.com/article/' });
  assert.deepEqual(actionState.popups.at(-1), { tabId: 42, popup: 'popup.html' });

  // 2. Iframe frameId=7 reports its real title, then loads master.m3u8 with Referer.
  listeners.message[0](
    { type: 'sdm-frame-media', title: 'Bigg Boss 20 17th December 2026', frameUrl: 'https://justfingram.com/play.php?id=abc', mediaUrls: [] },
    { tab: { id: 42 }, frameId: 7 },
    () => {},
  );
  subBefore({
    requestId: 'r-1',
    tabId: 42,
    frameId: 7,
    url: 'https://cdn.justfingram.com/hls/1902889f/master.m3u8',
    initiator: 'https://justfingram.com',
  });
  assert.deepEqual(actionState.popups.at(-1), { tabId: 42, popup: '' });
  assert.deepEqual(actionState.titles.at(-1), { tabId: 42, title: 'Open in SDM' });

  listeners.sendHdrs[0]({
    requestId: 'r-1',
    tabId: 42,
    frameId: 7,
    url: 'https://cdn.justfingram.com/hls/1902889f/master.m3u8',
    requestHeaders: [{ name: 'Referer', value: 'https://justfingram.com/' }],
  });
  listeners.recvHdrs[0]({
    requestId: 'r-1',
    tabId: 42,
    frameId: 7,
    statusCode: 200,
    url: 'https://cdn.justfingram.com/hls/1902889f/master.m3u8',
    responseHeaders: [{ name: 'Content-Type', value: 'application/vnd.apple.mpegurl' }],
  });

  // 3. Clicking the extension captures master.m3u8 with frame Referer and episode title.
  actionState.clicked[0]({ id: 42, url: 'https://mediagraming.com/article/', title: 'PE Article', incognito: false });
  await new Promise((r) => setTimeout(r, 30));
  const msg = calls.native.at(-1).msg;
  assert.equal(msg.url, 'https://cdn.justfingram.com/hls/1902889f/master.m3u8');
  assert.equal(msg.open_dialog, true);
  assert.equal(msg.media, true);
  assert.equal(msg.filename, 'Bigg Boss 20 17th December 2026');
  assert.equal(msg.headers.Referer, 'https://justfingram.com/');
  assert.equal(msg.headers.Cookie, 'cf_clearance=ok123');

  // 4. Extensionless video response detected purely via Content-Type: video/mp4 also captures cleanly.
  mainBefore({ tabId: 42, url: 'https://example.com/blog-post' });
  assert.deepEqual(actionState.popups.at(-1), { tabId: 42, popup: 'popup.html' });
  subBefore({ requestId: 'r-2', tabId: 42, frameId: 0, url: 'https://cdn.example.com/stream?id=99' });
  listeners.sendHdrs[0]({
    requestId: 'r-2',
    tabId: 42,
    frameId: 0,
    url: 'https://cdn.example.com/stream?id=99',
    requestHeaders: [{ name: 'Referer', value: 'https://example.com/blog-post' }, { name: 'Origin', value: 'https://example.com' }],
  });
  listeners.recvHdrs[0]({
    requestId: 'r-2',
    tabId: 42,
    frameId: 0,
    statusCode: 200,
    url: 'https://cdn.example.com/stream?id=99',
    responseHeaders: [{ name: 'Content-Type', value: 'video/mp4' }, { name: 'Content-Length', value: '50000000' }],
  });
  assert.deepEqual(actionState.popups.at(-1), { tabId: 42, popup: '' });
  actionState.clicked[0]({ id: 42, url: 'https://example.com/blog-post', title: 'My Video Title', incognito: false });
  await new Promise((r) => setTimeout(r, 30));
  const msg2 = calls.native.at(-1).msg;
  assert.equal(msg2.url, 'https://cdn.example.com/stream?id=99');
  assert.equal(msg2.media, true);
  assert.equal(msg2.filename, 'My Video Title');
  assert.equal(msg2.headers.Referer, 'https://example.com/blog-post');
  assert.equal(msg2.headers.Origin, 'https://example.com');

  // 5. Disguised .html / text/html HLS master manifest reported via hook.js preserves Referer & stays sticky.
  mainBefore({ tabId: 42, url: 'https://embed.example.net/watch/tt999' });
  assert.deepEqual(actionState.popups.at(-1), { tabId: 42, popup: 'popup.html' });
  subBefore({ requestId: 'r-m', tabId: 42, frameId: 0, url: 'https://cdn.example.net/range/abc123.html' });
  listeners.sendHdrs[0]({
    requestId: 'r-m',
    tabId: 42,
    frameId: 0,
    url: 'https://cdn.example.net/range/abc123.html',
    requestHeaders: [{ name: 'Referer', value: 'https://embed.example.net/' }, { name: 'Origin', value: 'https://embed.example.net' }],
  });
  listeners.recvHdrs[0]({
    requestId: 'r-m',
    tabId: 42,
    frameId: 0,
    statusCode: 200,
    url: 'https://cdn.example.net/range/abc123.html',
    responseHeaders: [{ name: 'Content-Type', value: 'text/html; charset=utf-8' }],
  });
  assert.deepEqual(actionState.popups.at(-1), { tabId: 42, popup: 'popup.html' });

  listeners.message[0](
    { type: 'sdm-detected-manifest', url: 'https://cdn.example.net/range/abc123.html', kind: 'hls', isMaster: true },
    { tab: { id: 42 }, frameId: 0 },
    () => {},
  );
  assert.deepEqual(actionState.popups.at(-1), { tabId: 42, popup: '' });
  assert.deepEqual(actionState.titles.at(-1), { tabId: 42, title: 'Open in SDM' });

  // External subtitles discovered via DOM <track>, webRequest Content-Type, or hook.js attach cleanly,
  // while sprite/thumbnail VTTs (#xywh= or thumbnails.vtt) are ignored or evicted.
  listeners.recvHdrs[0]({
    requestId: 'r-sub-sprite',
    tabId: 42,
    frameId: 0,
    statusCode: 200,
    url: 'https://cdn.example.net/vtt/sprites_01.vtt',
    responseHeaders: [{ name: 'Content-Type', value: 'text/vtt' }],
  });
  listeners.recvHdrs[0]({
    requestId: 'r-sub-thumb',
    tabId: 42,
    frameId: 0,
    statusCode: 200,
    url: 'https://cdn.example.net/vtt/thumbnails.vtt',
    responseHeaders: [{ name: 'Content-Type', value: 'text/vtt' }],
  });
  listeners.message[0](
    { type: 'sdm-detected-subtitle', url: 'https://cdn.example.net/vtt/sprites_01.vtt', ignore: true },
    { tab: { id: 42 }, frameId: 0 },
    () => {},
  );
  listeners.message[0](
    {
      type: 'sdm-frame-media',
      title: 'Sample Movie — Watch',
      frameUrl: 'https://embed.example.net/watch/tt999',
      mediaUrls: [],
      subtitles: [{ url: 'https://cdn.example.net/sub/english.vtt', lang: 'en', name: 'English', ext: 'vtt' }],
    },
    { tab: { id: 42 }, frameId: 0 },
    () => {},
  );
  listeners.message[0](
    { type: 'sdm-detected-subtitle', url: 'https://cdn.example.net/sub/spanish_es.txt', ext: 'srt' },
    { tab: { id: 42 }, frameId: 0 },
    () => {},
  );

  // Child playlist and subsequent text/html header callbacks must not replace or evict the verified master.
  listeners.message[0](
    { type: 'sdm-detected-manifest', url: 'https://cdn.example.net/range/v720.js', kind: 'hls', isMaster: false },
    { tab: { id: 42 }, frameId: 0 },
    () => {},
  );
  listeners.recvHdrs[0]({
    requestId: 'r-m2',
    tabId: 42,
    frameId: 0,
    statusCode: 200,
    url: 'https://cdn.example.net/range/abc123.html',
    responseHeaders: [{ name: 'Content-Type', value: 'text/html' }],
  });

  actionState.clicked[0]({ id: 42, url: 'https://embed.example.net/watch/tt999', title: 'Sample Movie — Watch', incognito: false });
  await new Promise((r) => setTimeout(r, 30));
  const msg3 = calls.native.at(-1).msg;
  assert.equal(msg3.url, 'https://cdn.example.net/range/abc123.html');
  assert.equal(msg3.media, true);
  assert.equal(msg3.filename, 'Sample Movie — Watch');
  assert.equal(msg3.headers.Referer, 'https://embed.example.net/');
  assert.equal(msg3.headers.Origin, 'https://embed.example.net');
  assert.deepEqual(msg3.subtitles, [
    { url: 'https://cdn.example.net/sub/english.vtt', lang: 'en', name: 'English', ext: 'vtt' },
    { url: 'https://cdn.example.net/sub/spanish_es.txt', lang: 'es', name: 'ES', ext: 'srt' },
  ]);

  assert.equal(SdmCommon.classifySubtitleCandidate({ url: 'https://cdn.example.com/thumbs/thumbnails.vtt' }), null);
  assert.deepEqual(
    (() => {
      const s = SdmCommon.classifySubtitleCandidate({ url: 'https://cdn.example.com/sub/cc_english.vtt', contentType: 'text/vtt; charset=utf-8' });
      return s && { lang: s.lang, ext: s.ext };
    })(),
    { lang: 'en', ext: 'vtt' },
  );
});

test('hook.js observes disguised HLS and DASH responses via XHR and fetch without duplicates', async () => {
  const prevWindow = global.window;
  const prevDocument = global.document;
  const prevCustomEvent = global.CustomEvent;
  const events = [];

  class MockXHR {
    constructor() {
      this._listeners = [];
      this.status = 200;
      this.responseType = '';
      this.responseURL = '';
      this.responseText = '';
      this.response = null;
    }
    addEventListener(type, fn) {
      if (type === 'load') this._listeners.push(fn);
    }
    send() {
      for (const fn of this._listeners) fn.call(this);
    }
  }

  let nextFetchRes = null;
  const mockWindow = {
    XMLHttpRequest: MockXHR,
    fetch: async () => nextFetchRes,
  };
  global.window = mockWindow;
  global.CustomEvent = class CustomEvent {
    constructor(type, init) {
      this.type = type;
      this.detail = init && init.detail;
    }
  };
  global.document = {
    dispatchEvent(ev) {
      events.push({ type: ev.type, detail: JSON.parse(ev.detail) });
    },
  };

  try {
    delete require.cache[require.resolve('../hook.js')];
    require('../hook.js');

    // 1. Disguised .html HLS master over XHR text + duplicate suppression.
    for (let i = 0; i < 2; i++) {
      const xhr = new MockXHR();
      xhr.responseURL = 'https://cdn.example.net/range/master.html';
      xhr.responseText = '#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2500000\nv0.js\n';
      xhr.send();
    }
    assert.equal(events.length, 1);
    assert.deepEqual(events[0], {
      type: '__sdm_manifest__',
      detail: { url: 'https://cdn.example.net/range/master.html', kind: 'hls', isMaster: true },
    });

    // 2. XHR arraybuffer variant playlist.
    const xhrBuf = new MockXHR();
    xhrBuf.responseType = 'arraybuffer';
    xhrBuf.responseURL = 'https://cdn.example.net/range/v0.js';
    xhrBuf.response = new TextEncoder().encode('#EXTM3U\n#EXTINF:6.0,\nseg0.css\n').buffer;
    xhrBuf.send();
    assert.equal(events.length, 2);
    assert.deepEqual(events[1].detail, {
      url: 'https://cdn.example.net/range/v0.js',
      kind: 'hls',
      isMaster: false,
    });

    // 3. Regular HTML over XHR is ignored.
    const xhrHtml = new MockXHR();
    xhrHtml.responseURL = 'https://example.com/page.html';
    xhrHtml.responseText = '<!doctype html><html><body>Hello</body></html>';
    xhrHtml.send();
    assert.equal(events.length, 2);

    // 4. Disguised .png DASH MPD over fetch stream.
    let dashCanceled = false;
    const mpdChunk = new TextEncoder().encode('<?xml version="1.0"?><MPD type="static"><Period/></MPD>');
    const makeRes = (url, chunk, onCancel) => ({
      ok: true,
      url,
      headers: { get: () => String(chunk.byteLength) },
      clone() {
        let read = false;
        return {
          body: {
            getReader() {
              return {
                async read() {
                  if (read) return { done: true, value: undefined };
                  read = true;
                  return { done: false, value: chunk };
                },
                async cancel() {
                  if (onCancel) onCancel();
                },
              };
            },
          },
        };
      },
    });
    nextFetchRes = makeRes('https://cdn.example.net/dash/manifest.png', mpdChunk, () => { dashCanceled = true; });
    await mockWindow.fetch('https://cdn.example.net/dash/manifest.png');
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(dashCanceled, true);
    assert.equal(events.length, 3);
    assert.deepEqual(events[2].detail, {
      url: 'https://cdn.example.net/dash/manifest.png',
      kind: 'dash',
      isMaster: true,
    });

    // 5. HTML over fetch cancels early and emits nothing.
    let htmlCanceled = false;
    nextFetchRes = makeRes('https://example.com/api.html', new TextEncoder().encode('<html><body>no</body></html>'), () => { htmlCanceled = true; });
    await mockWindow.fetch('https://example.com/api.html');
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(htmlCanceled, true);
    assert.equal(events.length, 3);

    // 6. WEBVTT and SRT subtitle capture (skipping storyboard #xywh= VTT sprites).
    const xhrVtt = new MockXHR();
    xhrVtt.responseURL = 'https://cdn.example.net/subs/en.vtt';
    xhrVtt.responseText = 'WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nHello world\n';
    xhrVtt.send();
    assert.equal(events.length, 4);
    assert.deepEqual(events[3], {
      type: '__sdm_subtitle__',
      detail: { url: 'https://cdn.example.net/subs/en.vtt', ext: 'vtt' },
    });

    const xhrSprite = new MockXHR();
    xhrSprite.responseURL = 'https://cdn.example.net/subs/seek.vtt';
    xhrSprite.responseText = 'WEBVTT\n\n00:00:00.000 --> 00:00:05.000\n/sprites/s0.jpg#xywh=0,0,160,90\n';
    xhrSprite.send();
    assert.equal(events.length, 5);
    assert.deepEqual(events[4], {
      type: '__sdm_subtitle__',
      detail: { url: 'https://cdn.example.net/subs/seek.vtt', ignore: true },
    });

    const xhrSrt = new MockXHR();
    xhrSrt.responseURL = 'https://cdn.example.net/subs/track.txt';
    xhrSrt.responseText = '1\r\n00:00:01,000 --> 00:00:03,000\r\nLine 1\r\n';
    xhrSrt.send();
    assert.equal(events.length, 6);
    assert.deepEqual(events[5], {
      type: '__sdm_subtitle__',
      detail: { url: 'https://cdn.example.net/subs/track.txt', ext: 'srt' },
    });
  } finally {
    global.window = prevWindow;
    global.document = prevDocument;
    global.CustomEvent = prevCustomEvent;
  }
});

test('buildPayload does not leak referrer host-only cookies onto sibling download subdomains', async () => {
  const { V, calls } = load({
    cookies: (query) => {
      if (query.url.startsWith('https://contribution.usercontent.google.com/')) {
        return [{ name: 'SID', value: 'shared' }];
      }
      if (query.url.startsWith('https://gemini.google.com/')) {
        return [
          { name: 'SID', value: 'shared' },
          { name: 'OSID', value: 'gemini-only' },
          { name: '__Secure-OSID', value: 'gemini-secure' },
          { name: 'COMPASS', value: 'gemini-compass' },
        ];
      }
      return [];
    },
  });
  const payload = await V.buildPayload('https://contribution.usercontent.google.com/download?id=1', {
    referrer: 'https://gemini.google.com/',
    filename: 'landscape_images.zip',
    intercept: true,
    verified: true,
  });
  assert.equal(payload.headers.Cookie, 'SID=shared');
  assert.equal(payload.headers.Referer, 'https://gemini.google.com/');
  assert.equal(calls.cookies.length, 1);

  // Explicit cookieUrl (used by embedded media capture) still merges same-site cookies.
  const mediaPayload = await V.buildPayload('https://contribution.usercontent.google.com/stream.m3u8', {
    referrer: 'https://gemini.google.com/',
    cookieUrl: 'https://gemini.google.com/',
    media: true,
  });
  assert.equal(mediaPayload.headers.Cookie, 'SID=shared; OSID=gemini-only; __Secure-OSID=gemini-secure; COMPASS=gemini-compass');
});

test('cleanTitleHint strips generic site branding while preserving real subtitles', () => {
  const { V } = load();

  // Trailing & leading site branding matching hostname or og:site_name.
  assert.equal(
    V.cleanTitleHint('Cosmic Samson — HDPlay4u', { pageUrl: 'https://hdplay4u.net/watch/tt39139918' }),
    'Cosmic Samson',
  );
  assert.equal(
    V.cleanTitleHint('Cosmic Samson—HDPlay4u', { pageUrl: 'https://hdplay4u.net/watch/tt39139918' }),
    'Cosmic Samson',
  );
  assert.equal(
    V.cleanTitleHint('Cosmic Samson | Watch Free on HDPlay4u', { pageUrl: 'https://www.hdplay4u.net/watch/1' }),
    'Cosmic Samson',
  );
  assert.equal(
    V.cleanTitleHint('HDPlay4u — Cosmic Samson', { pageUrl: 'https://hdplay4u.net/watch/1' }),
    'Cosmic Samson',
  );
  assert.equal(
    V.cleanTitleHint('Inception - Official Trailer | ExampleStream', { pageUrl: 'https://examplestream.co.uk/v/1' }),
    'Inception - Official Trailer',
  );
  assert.equal(
    V.cleanTitleHint('Documentary Ep 1 · BrandHub', { pageUrl: 'https://video.other.org/v/1', siteName: 'BrandHub' }),
    'Documentary Ep 1',
  );
  assert.equal(
    V.cleanTitleHint('Cool Lecture - example.net', { pageUrl: 'https://foo.org/v/1' }),
    'Cool Lecture',
  );

  // Legitimate movie/video titles with hyphens or em-dashes MUST NOT be mangled.
  assert.equal(
    V.cleanTitleHint('Mission: Impossible — Dead Reckoning', { pageUrl: 'https://hdplay4u.net/watch/1' }),
    'Mission: Impossible — Dead Reckoning',
  );
  assert.equal(
    V.cleanTitleHint('Spider-Man: No Way Home - Part 1', { pageUrl: 'https://hdplay4u.net/watch/1' }),
    'Spider-Man: No Way Home - Part 1',
  );
  assert.equal(
    V.cleanTitleHint('Avatar - The Way of Water — HDPlay4u', { pageUrl: 'https://hdplay4u.net/watch/1' }),
    'Avatar - The Way of Water',
  );
});

test('buildPayload and sanitizeThumbnailUrl forward valid poster URLs and reject invalid ones', async () => {
  const { V } = load();
  assert.equal(V.sanitizeThumbnailUrl('https://img.example.com/posters/123.jpg'), 'https://img.example.com/posters/123.jpg');
  assert.equal(V.sanitizeThumbnailUrl('data:image/png;base64,AAAA'), '');
  assert.equal(V.sanitizeThumbnailUrl('blob:https://example.com/abc'), '');
  assert.equal(V.sanitizeThumbnailUrl('https://img.example.com/logo.svg'), '');

  const payload = await V.buildPayload('https://cdn.example.net/range/abc', {
    referrer: 'https://hdplay4u.net/watch/tt39139918',
    filename: 'Cosmic Samson',
    openDialog: true,
    media: true,
    thumbnail: 'https://img.example.com/posters/cosmic.jpg',
  });
  assert.equal(payload.thumbnail, 'https://img.example.com/posters/cosmic.jpg');
  assert.equal(payload.filename, 'Cosmic Samson');

  const noThumb = await V.buildPayload('https://cdn.example.net/range/abc', {
    openDialog: true,
    media: true,
    thumbnail: 'https://img.example.com/icon.svg',
  });
  assert.equal('thumbnail' in noThumb, false);
});

test('isOpaqueMachineToken and sanitizeThumbnailPayload reject opaque tokens and bound data URIs', async () => {
  const { V } = load();

  // Opaque CDN/base64/UUID/hex tokens are rejected as title hints.
  const longToken = 'Ad_PL5ZpMPQ40qdGDO04d5Q8I5dWm3_DO7EowKYTtWXYPqy3J2kp6QcRWFWdI9CbPWGfnp0Zaxsuc96HoU_RBzRN9EU';
  assert.equal(V.isOpaqueMachineToken(longToken), true);
  assert.equal(V.isOpaqueMachineToken('550e8400-e29b-41d4-a716-446655440000'), true);
  assert.equal(V.isOpaqueMachineToken('a3f9c02b4e8d1a7c9f0123456789abcd'), true);
  assert.equal(V.cleanTitleHint(longToken, { pageUrl: 'https://miruro.tv/watch/1' }), '');

  // Real human titles & filenames are NOT treated as opaque tokens.
  assert.equal(V.isOpaqueMachineToken('My_Vacation_Video_2026_1080p'), false);
  assert.equal(V.isOpaqueMachineToken('S01E02_Detective_Conan_1080p_BluRay_x265'), false);
  assert.equal(V.isOpaqueMachineToken('Spider-Man'), false);
  assert.equal(
    V.cleanTitleHint('Watch Detective Conan Episode 1225 - Miruro', { pageUrl: 'https://miruro.tv/watch/1' }),
    'Watch Detective Conan Episode 1225',
  );

  // sanitizeThumbnailUrl stays strictly HTTP(S); sanitizeThumbnailPayload also accepts bounded data:image/jpeg|png|webp.
  const validData = 'data:image/jpeg;base64,/9j/4AAQSkZJRg==';
  assert.equal(V.sanitizeThumbnailUrl(validData), '');
  assert.equal(V.sanitizeThumbnailPayload(validData), validData);
  assert.equal(V.sanitizeThumbnailPayload('data:image/svg+xml;base64,PHN2Zz4='), '');
  assert.equal(V.sanitizeThumbnailPayload('data:image/jpeg;base64,' + 'A'.repeat(70000)), '');

  const dataPayload = await V.buildPayload('https://cdn.example.net/m/' + longToken, {
    openDialog: true,
    media: true,
    thumbnail: validData,
  });
  assert.equal(dataPayload.thumbnail, validData);
});
