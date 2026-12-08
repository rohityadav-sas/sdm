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
    cookies: { getAll(q, cb) { calls.cookies.push(q); cb(opts.cookies || []); } },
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
  delete global.browser;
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

test('Firefox-style promise API works too', async () => {
  const sent = [];
  global.browser = {
    runtime: { id: 'ff', sendNativeMessage: async (h, m) => { sent.push(m); return { ok: true, version: 'x' }; } },
    storage: { local: { get: async (d) => d, set: async () => {} } },
    cookies: { getAll: async () => [{ name: 'a', value: 'b' }] },
    downloads: { pause: async () => {}, resume: async () => {}, cancel: async () => {}, search: async () => [], erase: async () => [] },
  };
  delete global.chrome;
  delete require.cache[require.resolve('../common.js')];
  const V = require('../common.js');
  assert.equal(await V.captureDownload({ id: 9, url: 'https://example.com/z.zip' }, { eraseDelayMs: 0 }), true);
  assert.equal(sent[0].headers.Cookie, 'a=b');
  delete global.browser;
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
