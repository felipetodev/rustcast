// Runs in every page and frame opened in RustCast's embedded browser, before the
// page's own scripts. It watches for video streams being loaded and reports their
// URLs to the app so they can be sent to a TV. It never reads or changes page
// content beyond that.
(() => {
  if (window.__rustcast) return;
  window.__rustcast = true;

  const isTop = window.top === window;
  const nativeFetch = typeof window.fetch === 'function' ? window.fetch.bind(window) : null;
  const reported = new Set();
  // Set on pages whose stream the app looks up itself (see the end of this
  // file). Whatever else plays there is decoration, not the video of the page.
  let ownsPageVideo = false;

  // ---- Reporting -----------------------------------------------------------

  // Only the top frame can talk to the app; frames hand their findings to it.
  function send(report) {
    if (isTop) {
      deliver(report, 0);
    } else {
      try {
        window.top.postMessage({ __rustcast: report }, '*');
      } catch (_) {}
    }
  }

  function deliver(report, attempt) {
    const tauri = window.__TAURI_INTERNALS__;
    if (!tauri || typeof tauri.invoke !== 'function') {
      if (attempt < 20) setTimeout(() => deliver(report, attempt + 1), 250);
      return;
    }
    tauri.invoke('browser_report', { report }).catch(() => {});
  }

  function kindOf(url, contentType) {
    const type = (contentType || '').toLowerCase();
    if (type.includes('mpegurl')) return 'hls';
    if (type.includes('dash+xml')) return 'dash';
    const path = url.pathname.toLowerCase();
    if (path.endsWith('.m3u8')) return 'hls';
    if (path.endsWith('.mpd')) return 'dash';
    if (/\.(mp4|m4v|webm|mov|mkv)$/.test(path)) return 'file';
    if (/^video\/(mp4|webm|quicktime|x-matroska)/.test(type)) return 'file';
    return null;
  }

  // `direct` means the URL was given to a <video> element as-is. Video files
  // fetched by scripts are almost always chunks of a stream, not the video.
  function found(rawUrl, { contentType, direct, key } = {}) {
    let url;
    try {
      url = new URL(rawUrl, location.href);
    } catch (_) {
      return;
    }
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return;
    const kind = kindOf(url, contentType);
    if (!kind || (kind === 'file' && !direct)) return;
    if (ownsPageVideo && !key) return;
    if (reported.has(url.href)) return;
    reported.add(url.href);
    send({ type: 'media', url: url.href, contentType: contentType || null, frameUrl: location.href, key: key || null });
  }

  // ---- Watching what the page loads ---------------------------------------

  if (nativeFetch) {
    window.fetch = function (input, init) {
      const url = typeof input === 'string' ? input : input && input.url ? input.url : String(input);
      found(url);
      const response = nativeFetch(input, init);
      response.then(
        (res) => found(res.url || url, { contentType: res.headers.get('content-type') }),
        () => {}
      );
      return response;
    };
  }

  const xhrOpen = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function (method, url) {
    try {
      found(url);
      this.addEventListener('load', () => {
        found(this.responseURL || url, { contentType: this.getResponseHeader('content-type') });
      });
    } catch (_) {}
    return xhrOpen.apply(this, arguments);
  };

  try {
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) {
        found(entry.name, { direct: entry.initiatorType === 'video' });
      }
    }).observe({ type: 'resource', buffered: true });
  } catch (_) {}

  function scanMediaElements() {
    for (const element of document.querySelectorAll('video, audio, video source')) {
      const src = element.currentSrc || element.src;
      if (src) found(src, { direct: true, contentType: element.type });
    }
  }
  setInterval(scanMediaElements, 1500);

  // ---- Page behaviour ------------------------------------------------------

  // The app has a single view: links meant for a new window open in place.
  document.addEventListener(
    'click',
    (event) => {
      const link = event.target && event.target.closest ? event.target.closest('a[target]') : null;
      if (link && /^_(blank|new)$/i.test(link.target)) link.target = '_top';
    },
    true
  );

  // When casting starts the app asks the page to stop playing locally.
  window.addEventListener('message', (event) => {
    const data = event.data;
    if (!data || typeof data !== 'object') return;

    if (data.__rustcastPause) {
      for (const element of document.querySelectorAll('video, audio')) {
        try {
          element.pause();
        } catch (_) {}
      }
      for (let i = 0; i < window.frames.length; i++) {
        try {
          window.frames[i].postMessage({ __rustcastPause: true }, '*');
        } catch (_) {}
      }
    }

    // A frame reporting a stream it found.
    const report = data.__rustcast;
    const wanted = isTop && !ownsPageVideo;
    if (wanted && report && report.type === 'media' && typeof report.url === 'string' && report.url.length < 8192) {
      deliver(
        {
          type: 'media',
          url: report.url,
          contentType: typeof report.contentType === 'string' ? report.contentType : null,
          frameUrl: typeof report.frameUrl === 'string' ? report.frameUrl : null,
          key: null,
        },
        0
      );
    }
  });

  if (!isTop) return;

  // ---- Sites whose players hide their requests ----------------------------
  // Twitch and Kick play through a web worker, which page scripts cannot
  // observe, so the stream URL is requested the same way their players do.
  // On those pages that stream is the only video offered: channels overlay
  // animated stickers, alerts and adverts that are videos too.

  const TWITCH_CLIENT_ID = 'kimne78kx3ncx6brgo4mv6wki5h1ko'; // Twitch's own public web client id
  const TWITCH_QUERY =
    'query PlaybackAccessToken($login: String!, $isLive: Boolean!, $vodID: ID!, $isVod: Boolean!, $playerType: String!) {' +
    ' streamPlaybackAccessToken(channelName: $login, params: {platform: "web", playerBackend: "mediaplayer", playerType: $playerType}) @include(if: $isLive) { value signature }' +
    ' videoPlaybackAccessToken(id: $vodID, params: {platform: "web", playerBackend: "mediaplayer", playerType: $playerType}) @include(if: $isVod) { value signature } }';
  const NOT_CHANNELS = new Set([
    'directory', 'videos', 'settings', 'subscriptions', 'inventory', 'drops', 'wallet', 'search', 'downloads',
    'jobs', 'turbo', 'store', 'prime', 'p', 'friends', 'messages', 'popout', 'moderator', 'u', 'user', 'team',
    'following', 'privacy', 'legal', 'login', 'signup', 'browse', 'categories', 'category', 'video', 'clips',
    'dashboard', 'terms-of-service', 'privacy-policy', 'community-guidelines', 'dmca-policy',
  ]);

  async function resolveTwitch(parts) {
    let variables;
    if (parts[0] === 'videos' && /^\d+$/.test(parts[1] || '')) {
      variables = { isLive: false, login: '', isVod: true, vodID: parts[1], playerType: 'site' };
    } else if (parts.length === 1 && !NOT_CHANNELS.has(parts[0].toLowerCase())) {
      variables = { isLive: true, login: parts[0].toLowerCase(), isVod: false, vodID: '', playerType: 'site' };
    } else {
      return;
    }
    ownsPageVideo = true;
    const page = location.href;
    const response = await nativeFetch('https://gql.twitch.tv/gql', {
      method: 'POST',
      headers: { 'Client-ID': TWITCH_CLIENT_ID, 'Content-Type': 'text/plain;charset=UTF-8' },
      body: JSON.stringify({ operationName: 'PlaybackAccessToken', query: TWITCH_QUERY, variables }),
    });
    const data = (await response.json()).data || {};
    const token = variables.isVod ? data.videoPlaybackAccessToken : data.streamPlaybackAccessToken;
    // The answer can arrive after moving on to another channel: it is not
    // the stream of the page being shown any more.
    if (!token || location.href !== page) return;
    const query = new URLSearchParams({
      client_id: TWITCH_CLIENT_ID,
      token: token.value,
      sig: token.signature,
      allow_source: 'true',
      allow_audio_only: 'true',
      player_backend: 'mediaplayer',
      playlist_include_framerate: 'true',
      supported_codecs: 'h264',
      p: String(Math.floor(Math.random() * 9999999)),
    });
    const playlist = variables.isVod
      ? `https://usher.ttvnw.net/vod/${variables.vodID}.m3u8`
      : `https://usher.ttvnw.net/api/channel/hls/${variables.login}.m3u8`;
    found(`${playlist}?${query}`, {
      contentType: 'application/vnd.apple.mpegurl',
      key: `twitch:${variables.isVod ? variables.vodID : variables.login}`,
    });
  }

  async function resolveKick(parts) {
    if (parts.length !== 1 || NOT_CHANNELS.has(parts[0].toLowerCase())) return;
    ownsPageVideo = true;
    const page = location.href;
    const response = await nativeFetch(`/api/v2/channels/${encodeURIComponent(parts[0])}`, {
      headers: { Accept: 'application/json' },
    });
    if (!response.ok) return;
    const channel = await response.json();
    if (location.href !== page) return;
    if (channel && typeof channel.playback_url === 'string') {
      found(channel.playback_url, { contentType: 'application/vnd.apple.mpegurl', key: `kick:${parts[0].toLowerCase()}` });
    }
  }

  function resolveSite() {
    if (!nativeFetch) return;
    const host = location.hostname;
    const parts = location.pathname.split('/').filter(Boolean);
    ownsPageVideo = false;
    if (parts.length === 0) return;
    let resolving = null;
    if (/(^|\.)twitch\.tv$/.test(host)) resolving = resolveTwitch(parts);
    else if (/(^|\.)kick\.com$/.test(host)) resolving = resolveKick(parts);
    // Posts on X are looked up by the app itself (the page is not allowed to
    // call the endpoint that lists their video files): tell it one is open.
    else if (/(^|\.)(x|twitter)\.com$/.test(host) && parts.includes('status')) send({ type: 'page' });
    if (resolving) resolving.catch(() => {});
  }

  // Single-page sites change page without loading one: tell the app, start over.
  let currentPage = location.href;
  setInterval(() => {
    if (location.href === currentPage) return;
    currentPage = location.href;
    reported.clear();
    send({ type: 'page' });
    resolveSite();
  }, 1000);

  resolveSite();
  // Stream URLs carry tokens that expire; keep a fresh one on offer.
  setInterval(resolveSite, 5 * 60 * 1000);
})();
