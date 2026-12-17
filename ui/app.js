// RustCast interface. All state lives in the Rust side; this file draws it and
// forwards what the user does. Page titles and URLs come from the web, so they
// are only ever inserted as text, never as HTML.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const state = {
  devices: [],
  media: [],
  favorites: [],
  playback: null,
  // The advert break on the TV, if any: { ends } in seconds since the Unix epoch.
  advertBreak: null,
  page: { open: false, url: '', title: '', loading: false },
  selectedDevice: localStorage.getItem('device'),
  panelOpen: localStorage.getItem('panel') !== 'closed',
  // Id of the video being sent to the TV, while the request is in flight.
  casting: null,
  // When the last playback status arrived, to keep the clock moving in between.
  playbackAt: 0,
};

const $ = (id) => document.getElementById(id);

/** Creates an element. Children may be nodes or strings (inserted as text). */
function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (key === 'class') node.className = value;
    else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
    else if (value !== false && value != null) node.setAttribute(key, value === true ? '' : value);
  }
  node.append(...children.filter((child) => child != null));
  return node;
}

function icon(path) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  const shape = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  shape.setAttribute('d', path);
  svg.append(shape);
  return svg;
}

const ICONS = {
  play: 'M8 5l11 7-11 7z',
  pause: 'M8 5v14M16 5v14',
  stop: 'M7 7h10v10H7z',
  refresh: 'M19 12a7 7 0 1 1-2.1-5M19 4v4h-4',
};

function host(url) {
  try {
    return new URL(url).hostname.replace(/^www\./, '');
  } catch (_) {
    return '';
  }
}

function clock(seconds) {
  const total = Math.max(0, Math.floor(seconds));
  const pad = (n) => String(n).padStart(2, '0');
  const hours = Math.floor(total / 3600);
  const rest = `${pad(Math.floor(total / 60) % 60)}:${pad(total % 60)}`;
  return hours ? `${hours}:${rest}` : rest;
}

let toastTimer;
function toast(message, isError = false) {
  const box = $('toast');
  box.textContent = message;
  box.classList.toggle('error', isError);
  box.hidden = false;
  if (!state.panelOpen) setPanel(true);
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (box.hidden = true), isError ? 7000 : 3500);
}

/** Runs a command, showing its error message if it fails. */
async function run(command, args) {
  try {
    return await invoke(command, args);
  } catch (error) {
    toast(String(error), true);
    return undefined;
  }
}

// ---- Toolbar and browser area ----------------------------------------------

function renderPage() {
  const { page } = state;
  $('home-view').hidden = page.open;
  $('browser-slot').hidden = !page.open;
  $('progress').hidden = !(page.open && page.loading);
  for (const id of ['back', 'forward', 'reload']) $(id).disabled = !page.open;

  const address = $('address');
  if (document.activeElement !== address) address.value = page.open ? page.url : '';

  const favorite = $('favorite');
  const saved = page.open && state.favorites.some((item) => item.url === page.url);
  favorite.disabled = !page.open;
  favorite.classList.toggle('active', saved);
  favorite.title = saved ? 'Quitar de favoritos' : 'Guardar en favoritos';

  syncBrowserBounds();
}

/** Tells the app where the browser should sit: exactly over its slot. */
function syncBrowserBounds() {
  if (!state.page.open) return;
  const rect = $('browser-slot').getBoundingClientRect();
  if (rect.width < 1 || rect.height < 1) return;
  invoke('set_browser_bounds', {
    x: rect.left,
    y: rect.top,
    width: rect.width,
    height: rect.height,
    viewportHeight: window.innerHeight,
  }).catch(() => {});
}

function setPanel(open) {
  state.panelOpen = open;
  localStorage.setItem('panel', open ? 'open' : 'closed');
  document.body.classList.toggle('panel-closed', !open);
  $('panel-toggle').classList.toggle('active', open);
  syncBrowserBounds();
}

// The panel's width is dragged from its left edge and kept between launches.
const PANEL_WIDTH = { initial: 340, min: 280, max: 640, stageMin: 320, step: 16 };

function setPanelWidth(width, save = true) {
  const most = Math.max(PANEL_WIDTH.min, Math.min(PANEL_WIDTH.max, window.innerWidth - PANEL_WIDTH.stageMin));
  const fitted = Math.round(Math.min(most, Math.max(PANEL_WIDTH.min, width)));
  document.documentElement.style.setProperty('--panel-width', `${fitted}px`);
  $('panel-resizer').setAttribute('aria-valuenow', String(fitted));
  if (save) localStorage.setItem('panel-width', String(fitted));
}

function panelWidth() {
  return $('panel').getBoundingClientRect().width;
}

function setUpPanelResizer() {
  const resizer = $('panel-resizer');
  resizer.setAttribute('aria-valuemin', String(PANEL_WIDTH.min));
  resizer.setAttribute('aria-valuemax', String(PANEL_WIDTH.max));
  setPanelWidth(Number(localStorage.getItem('panel-width')) || PANEL_WIDTH.initial, false);

  // A press must not leave the edge focused: its focus mark is for the keyboard.
  resizer.addEventListener('mousedown', (event) => event.preventDefault());

  // Where on the edge it was grabbed, so the edge does not jump to the pointer.
  let grip = 0;
  resizer.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) return;
    event.preventDefault();
    // Keeps the drag coming here while the pointer is over the embedded browser.
    resizer.setPointerCapture(event.pointerId);
    resizer.classList.add('dragging');
    grip = panelWidth() - (window.innerWidth - event.clientX);
  });
  resizer.addEventListener('pointermove', (event) => {
    if (resizer.hasPointerCapture(event.pointerId)) setPanelWidth(window.innerWidth - event.clientX + grip, false);
  });
  const finish = (event) => {
    if (!resizer.hasPointerCapture(event.pointerId)) return;
    resizer.releasePointerCapture(event.pointerId);
    resizer.classList.remove('dragging');
    setPanelWidth(panelWidth());
  };
  resizer.addEventListener('pointerup', finish);
  resizer.addEventListener('pointercancel', finish);
  resizer.addEventListener('lostpointercapture', () => resizer.classList.remove('dragging'));
  resizer.addEventListener('dblclick', () => setPanelWidth(PANEL_WIDTH.initial));
  resizer.addEventListener('keydown', (event) => {
    const steps = { ArrowLeft: PANEL_WIDTH.step, ArrowRight: -PANEL_WIDTH.step };
    if (event.key === 'Home') setPanelWidth(PANEL_WIDTH.max);
    else if (event.key === 'End') setPanelWidth(PANEL_WIDTH.min);
    else if (steps[event.key]) setPanelWidth(panelWidth() + steps[event.key]);
    else return;
    event.preventDefault();
  });
  // A narrower window may leave less room than the width that was chosen.
  window.addEventListener('resize', () => setPanelWidth(Number(localStorage.getItem('panel-width')) || PANEL_WIDTH.initial, false));
}

async function openAddress(input) {
  const outcome = await run('navigate', { input });
  if (outcome === 'media') {
    $('address').value = state.page.open ? state.page.url : '';
    setPanel(true);
    toast('Enlace directo agregado a los videos detectados.');
  }
  $('address').blur();
}

// ---- Home: favorites --------------------------------------------------------

function renderFavorites() {
  const grid = $('favorites');
  grid.replaceChildren();
  if (state.favorites.length === 0) {
    grid.append(el('div', { class: 'empty' }, 'Aún no tienes favoritos. Abre una página y pulsa la estrella para guardarla.'));
    return;
  }
  for (const favorite of state.favorites) {
    const letter = el('span', {}, (favorite.title[0] || '?').toUpperCase());
    const image = el('img', { alt: '', hidden: true });
    image.addEventListener('load', () => {
      image.hidden = false;
      letter.hidden = true;
    });
    try {
      image.src = new URL('/favicon.ico', favorite.url).href;
    } catch (_) {}

    grid.append(
      el(
        'div',
        { class: 'favorite', title: favorite.url, onclick: () => openAddress(favorite.url) },
        el('div', { class: 'icon' }, image, letter),
        el('div', { class: 'name' }, favorite.title),
        el('div', { class: 'host' }, host(favorite.url)),
        el(
          'button',
          {
            class: 'remove',
            title: 'Quitar de favoritos',
            onclick: async (event) => {
              event.stopPropagation();
              const favorites = await run('remove_favorite', { id: favorite.id });
              if (favorites) setFavorites(favorites);
            },
          },
          '×'
        )
      )
    );
  }
}

function setFavorites(favorites) {
  state.favorites = favorites;
  renderFavorites();
  renderPage();
}

async function toggleFavorite() {
  const { page } = state;
  if (!page.open) return;
  const existing = state.favorites.find((item) => item.url === page.url);
  const favorites = existing
    ? await run('remove_favorite', { id: existing.id })
    : await run('add_favorite', { title: page.title, url: page.url });
  if (favorites) {
    setFavorites(favorites);
    toast(existing ? 'Quitado de favoritos.' : 'Guardado en favoritos.');
  }
}

// ---- Panel: TVs --------------------------------------------------------------

function selectedDevice() {
  return state.devices.find((device) => device.id === state.selectedDevice) || null;
}

function renderDevices() {
  // With a single TV around there is nothing to choose.
  if (!selectedDevice() && state.devices.length === 1) {
    state.selectedDevice = state.devices[0].id;
  }
  const list = $('devices');
  list.replaceChildren();
  if (state.devices.length === 0) {
    list.append(
      el('li', { class: 'empty' }, 'Buscando televisores… El TV debe estar encendido y en la misma red que este equipo.')
    );
  }
  for (const device of state.devices) {
    const kind = device.kind === 'chromecast' ? 'Chromecast' : 'DLNA';
    list.append(
      el(
        'li',
        {
          class: `device${device.id === state.selectedDevice ? ' selected' : ''}`,
          onclick: () => {
            state.selectedDevice = device.id;
            localStorage.setItem('device', device.id);
            renderDevices();
          },
        },
        el('span', { class: 'dot' }),
        el(
          'div',
          { class: 'info' },
          el('div', { class: 'name' }, device.name),
          el('div', { class: 'detail' }, [device.model, device.ip].filter(Boolean).join(' · '))
        ),
        el('span', { class: 'tag' }, kind)
      )
    );
  }
  renderMedia();
}

// ---- Panel: detected videos --------------------------------------------------

const KIND_LABELS = { hls: 'HLS', dash: 'DASH', file: 'VIDEO' };

function renderMedia() {
  const count = $('media-count');
  count.hidden = state.media.length === 0;
  count.textContent = String(state.media.length);

  const list = $('media');
  list.replaceChildren();
  if (state.media.length === 0) {
    const hint = state.page.open
      ? 'Aún no hay videos. Pon a reproducir el video en la página y aparecerá aquí.'
      : 'Abre una página y reproduce un video para enviarlo al TV. También puedes pegar un enlace directo (.m3u8, .mp4) en la barra de direcciones.';
    list.append(el('li', { class: 'empty' }, hint));
    return;
  }

  const device = selectedDevice();
  for (const item of state.media) {
    const tags = [el('span', { class: 'tag' }, KIND_LABELS[item.kind] || item.kind)];
    if (item.height) tags.push(el('span', { class: 'tag' }, `${item.height}p`));
    if (item.live) tags.push(el('span', { class: 'tag live' }, 'EN VIVO'));

    const busy = state.casting === item.id;
    list.append(
      el(
        'li',
        { class: 'media' },
        el(
          'div',
          { class: 'info' },
          el('div', { class: 'tags' }, ...tags),
          el('div', { class: 'name' }, item.title || item.site),
          el('div', { class: 'detail' }, host(item.url))
        ),
        el(
          'button',
          {
            class: 'primary',
            disabled: !device || state.casting !== null,
            title: device ? `Enviar a ${device.name}` : 'Elige primero un televisor',
            onclick: () => castTo(device, item),
          },
          busy ? 'Enviando…' : 'Transmitir'
        )
      )
    );
  }
}

async function castTo(device, item) {
  state.casting = item.id;
  renderMedia();
  await run('cast', { deviceId: device.id, mediaId: item.id });
  state.casting = null;
  renderMedia();
}

// ---- Panel: what is on the TV ------------------------------------------------

const STATE_LABELS = {
  connecting: 'Conectando…',
  buffering: 'Cargando…',
  playing: 'Reproduciendo',
  paused: 'En pausa',
  stopped: 'Detenido',
};

function currentPosition() {
  const { playback } = state;
  if (!playback) return 0;
  const elapsed = playback.state === 'playing' ? (Date.now() - state.playbackAt) / 1000 : 0;
  const position = playback.position + elapsed;
  return playback.duration ? Math.min(position, playback.duration) : position;
}

function control(action, value) {
  return run('playback_control', { action, value });
}

// The panel is rebuilt only when its layout changes; position and volume are
// updated in place so sliders are not replaced while they are being used.
let playbackLayout = '';
let volumeTimer;
let volumeTouchedAt = 0;

function renderPlayback() {
  const { playback } = state;
  const section = $('now-playing');
  const finished = !playback || (playback.state === 'stopped' && !playback.error);
  section.hidden = finished;
  if (finished) {
    playbackLayout = '';
    return;
  }

  const seekable = Boolean(playback.duration && !playback.live);
  const layout = JSON.stringify([
    playback.device_id,
    playback.title,
    playback.state,
    playback.error,
    playback.volume != null,
    seekable && Math.floor(playback.duration),
  ]);
  if (layout !== playbackLayout) {
    playbackLayout = layout;
    buildPlayback(playback, seekable);
  }

  const volume = $('volume');
  // Leave the slider alone right after the user moved it: the TV takes a moment to report the new level.
  if (volume && playback.volume != null && Date.now() - volumeTouchedAt > 4000) {
    volume.value = String(Math.round(playback.volume * 100));
  }
  updateClock();
}

function buildPlayback(playback, seekable) {
  const box = $('playback');
  box.replaceChildren();

  const failed = Boolean(playback.error);
  const waiting = playback.state === 'connecting' || playback.state === 'buffering';
  box.append(
    el('div', { class: 'name' }, playback.title || 'Video'),
    el('div', { class: 'detail' }, playback.device_name),
    el(
      'div',
      { class: `status${failed ? ' error' : playback.state === 'playing' ? ' playing' : ''}` },
      failed ? playback.error : STATE_LABELS[playback.state] || playback.state
    )
  );
  box.append(
    el('div', {
      id: 'advert-break',
      class: 'advert',
      hidden: true,
      title: 'Al terminar los anuncios, la señal se reinicia sola en el TV.',
    })
  );
  if (waiting) {
    box.append(el('div', { class: 'hint' }, 'Si es la primera vez, acepta la conexión en la pantalla del TV.'));
  }

  // Starts the same video again on a new connection, for when it got stuck.
  const reconnect = el(
    'button',
    {
      class: 'icon-button',
      title: 'Reconectar: vuelve a pedir el video y a conectar con el TV',
      'aria-label': 'Reconectar',
      onclick: async () => {
        reconnect.disabled = true;
        reconnect.classList.add('busy');
        await run('reconnect');
        reconnect.disabled = false;
        reconnect.classList.remove('busy');
      },
    },
    icon(ICONS.refresh)
  );
  if (failed) {
    box.append(el('div', { class: 'controls' }, reconnect));
    return;
  }

  const playing = playback.state === 'playing';
  const toggle = el(
    'button',
    {
      class: 'icon-button',
      title: playing ? 'Pausar' : 'Reproducir',
      'aria-label': playing ? 'Pausar' : 'Reproducir',
      disabled: waiting,
      onclick: () => control(playing ? 'pause' : 'play'),
    },
    icon(playing ? ICONS.pause : ICONS.play)
  );
  const stop = el(
    'button',
    { class: 'icon-button stop', title: 'Detener', 'aria-label': 'Detener', onclick: () => control('stop') },
    icon(ICONS.stop)
  );
  const controls = el('div', { class: 'controls' }, toggle, stop, reconnect);
  if (playback.volume != null) {
    const volume = el('input', {
      id: 'volume',
      type: 'range',
      min: '0',
      max: '100',
      title: 'Volumen del TV',
      'aria-label': 'Volumen del TV',
    });
    volume.value = String(Math.round(playback.volume * 100));
    volume.addEventListener('input', () => {
      volumeTouchedAt = Date.now();
      clearTimeout(volumeTimer);
      volumeTimer = setTimeout(() => control('volume', Number(volume.value) / 100), 150);
    });
    controls.append(volume);
  }
  box.append(controls);

  if (seekable) {
    const seek = el('input', {
      id: 'seek',
      type: 'range',
      min: '0',
      max: String(Math.floor(playback.duration)),
      'aria-label': 'Posición',
    });
    seek.addEventListener('input', () => (seekTouchedAt = Date.now()));
    seek.addEventListener('change', () => control('seek', Number(seek.value)));
    box.append(
      el('div', { class: 'slider-row' }, el('span', { id: 'position' }), seek, el('span', {}, clock(playback.duration)))
    );
  } else if (!waiting) {
    box.append(el('div', { class: 'slider-row' }, el('span', { id: 'position' })));
  }
}

let seekTouchedAt = 0;

// The streamer's advert break, with the time the broadcaster says is left.
function updateAdvertBreak() {
  const notice = $('advert-break');
  if (!notice) return;
  const advert = state.advertBreak;
  notice.hidden = !advert;
  if (!advert) return;
  const left = advert.ends ? Math.ceil(advert.ends - Date.now() / 1000) : null;
  if (left === null) notice.textContent = 'Pausa publicitaria en curso';
  else if (left > 0) notice.textContent = `Pausa publicitaria · este anuncio termina en unos ${left} s`;
  else notice.textContent = 'Pausa publicitaria · cambiando de anuncio o terminando…';
}

function updateClock() {
  updateAdvertBreak();
  const position = $('position');
  if (position) position.textContent = clock(currentPosition());
  const seek = $('seek');
  if (seek && Date.now() - seekTouchedAt > 4000) seek.value = String(Math.floor(currentPosition()));
}

// ---- Wiring ---------------------------------------------------------------------

$('address-form').addEventListener('submit', (event) => {
  event.preventDefault();
  openAddress($('address').value);
});
$('address').addEventListener('focus', () => $('address').select());
$('address').addEventListener('blur', renderPage);
$('home').addEventListener('click', () => run('go_home'));
$('back').addEventListener('click', () => run('browser_back'));
$('forward').addEventListener('click', () => run('browser_forward'));
$('reload').addEventListener('click', () => run('browser_reload'));
$('favorite').addEventListener('click', toggleFavorite);
$('panel-toggle').addEventListener('click', () => setPanel(!state.panelOpen));
$('rescan').addEventListener('click', () => {
  run('rescan_devices');
  toast('Buscando televisores en la red…');
});

new ResizeObserver(syncBrowserBounds).observe($('browser-slot'));
window.addEventListener('resize', syncBrowserBounds);
setInterval(updateClock, 1000);

listen('devices', ({ payload }) => {
  state.devices = payload;
  renderDevices();
});
listen('media', ({ payload }) => {
  // The first video found on a page is worth pointing out.
  if (state.media.length === 0 && payload.length > 0 && !state.panelOpen) setPanel(true);
  state.media = payload;
  renderMedia();
});
listen('playback', ({ payload }) => {
  state.playback = payload;
  state.playbackAt = Date.now();
  renderPlayback();
});
listen('advert_break', ({ payload }) => {
  state.advertBreak = payload;
  updateAdvertBreak();
});
listen('page', ({ payload }) => {
  const wasOpen = state.page.open;
  state.page = payload;
  renderPage();
  if (wasOpen !== payload.open) renderMedia();
});

setUpPanelResizer();

(async () => {
  const snapshot = await invoke('get_state');
  Object.assign(state, {
    devices: snapshot.devices,
    media: snapshot.media,
    favorites: snapshot.favorites,
    playback: snapshot.playback,
    advertBreak: snapshot.advert_break,
    page: snapshot.page,
    playbackAt: Date.now(),
  });
  setPanel(state.panelOpen);
  renderFavorites();
  renderDevices();
  renderPlayback();
  renderPage();
})();
