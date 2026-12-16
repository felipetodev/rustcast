//! What the interface can ask the app to do, and the state behind it.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, Webview};
use url::Url;

use crate::{
    browser::{self, PageState},
    devices::{Device, DeviceKind, DeviceRegistry},
    discovery::Discovery,
    favorites::{Favorite, Favorites},
    media::{self, DetectedMedia, MediaKind, MediaLibrary},
    playback::{Command, MediaSpec, PlaybackStatus, Session},
    proxy::{debug_enabled, local_ip_towards, AdvertEvent, Proxy, StreamContext},
    sites,
};

/// Label of the webview showing the app's own interface.
pub const UI_LABEL: &str = "ui";

pub struct AppState {
    pub devices: Arc<DeviceRegistry>,
    pub discovery: Discovery,
    pub proxy: Arc<Proxy>,
    pub media: MediaLibrary,
    pub favorites: Favorites,
    pub page: Mutex<PageState>,
    session: Mutex<Option<Session>>,
    playback: Mutex<Option<PlaybackStatus>>,
    /// The TV, the video and the starting position (in seconds) of the latest
    /// cast, to be able to start it again.
    last_cast: Mutex<Option<(String, DetectedMedia, f64)>>,
    /// The relay stream the TV is playing as one continuous download, and
    /// what the TV was told to play: enough to start it again as it is.
    linear_cast: Mutex<Option<(String, MediaSpec)>>,
    /// The advert break being shown on the TV, if any.
    advert_break: Mutex<Option<AdvertBreak>>,
    /// Bumped for every new session, so a session being replaced cannot
    /// overwrite the status of its successor.
    session_generation: AtomicU64,
}

impl AppState {
    pub fn new(devices: Arc<DeviceRegistry>, discovery: Discovery, proxy: Arc<Proxy>, favorites: Favorites) -> Self {
        Self {
            devices,
            discovery,
            proxy,
            favorites,
            media: MediaLibrary::default(),
            page: Mutex::default(),
            session: Mutex::default(),
            playback: Mutex::default(),
            last_cast: Mutex::default(),
            linear_cast: Mutex::default(),
            advert_break: Mutex::default(),
            session_generation: AtomicU64::new(0),
        }
    }
}

impl AppState {
    /// Stops whatever is playing on the TV and lets go of it.
    pub fn stop_playback(&self) {
        if let Some(session) = self.session.lock().unwrap().take() {
            session.stop();
        }
    }
}

/// An advert break in the stream on the TV.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AdvertBreak {
    /// When it ends, in seconds since the Unix epoch, if the broadcaster says.
    ends: Option<f64>,
}

// ---- Events sent to the interface ------------------------------------------

pub fn emit_devices(app: &AppHandle) {
    let _ = app.emit("devices", app.state::<AppState>().devices.list());
}

fn set_advert_break(app: &AppHandle, advert_break: Option<AdvertBreak>) {
    let state = app.state::<AppState>();
    let mut current = state.advert_break.lock().unwrap();
    if *current != advert_break {
        *current = advert_break.clone();
        let _ = app.emit("advert_break", advert_break);
    }
}

/// Follows the adverts of the stream on the TV: shows the break in the
/// interface and, when it ends, starts the TV again on the broadcast (TVs tend
/// to stay black after the cut from advert to broadcast). Returns whether the
/// TV is being started again.
pub fn on_advert_event(app: &AppHandle, stream_id: &str, event: AdvertEvent) -> bool {
    let state = app.state::<AppState>();
    let playing = state.linear_cast.lock().unwrap().clone().filter(|(id, _)| id == stream_id);
    let Some((_, spec)) = playing else { return false };
    match event {
        AdvertEvent::Started { ends } => {
            set_advert_break(app, Some(AdvertBreak { ends }));
            false
        }
        AdvertEvent::Ended => {
            set_advert_break(app, None);
            // The same address again: the relay carries on with the same
            // broadcast session, now past the adverts.
            let session = state.session.lock().unwrap();
            session.as_ref().is_some_and(|session| session.is_alive() && session.send(Command::Load(spec)))
        }
    }
}

pub fn emit_media(app: &AppHandle) {
    let _ = app.emit("media", app.state::<AppState>().media.list());
}

pub fn emit_page(app: &AppHandle) {
    let page = app.state::<AppState>().page.lock().unwrap().clone();
    let _ = app.emit("page", page);
}

/// Applies a change to the address bar state and tells the interface about it.
pub fn update_page(app: &AppHandle, change: impl FnOnce(&mut PageState)) {
    change(&mut app.state::<AppState>().page.lock().unwrap());
    emit_page(app);
}

fn browser_webview(app: &AppHandle) -> Result<Webview, String> {
    app.get_webview(browser::LABEL).ok_or_else(|| "El navegador no está disponible.".to_owned())
}

// ---- Commands for the interface --------------------------------------------

#[derive(Serialize)]
pub struct Snapshot {
    devices: Vec<Device>,
    media: Vec<DetectedMedia>,
    favorites: Vec<Favorite>,
    playback: Option<PlaybackStatus>,
    advert_break: Option<AdvertBreak>,
    page: PageState,
}

/// Everything the interface needs to draw itself when it starts.
#[tauri::command]
pub fn get_state(state: State<'_, AppState>) -> Snapshot {
    Snapshot {
        devices: state.devices.list(),
        media: state.media.list(),
        favorites: state.favorites.list(),
        playback: state.playback.lock().unwrap().clone(),
        advert_break: state.advert_break.lock().unwrap().clone(),
        page: state.page.lock().unwrap().clone(),
    }
}

#[tauri::command]
pub fn rescan_devices(state: State<'_, AppState>) {
    state.discovery.rescan();
}

/// Opens what was typed in the address bar. A direct link to a video is not
/// opened as a page: it is offered for casting instead (`"media"`).
#[tauri::command]
pub fn navigate(app: AppHandle, input: String) -> Result<&'static str, String> {
    open(&app, &input)
}

/// See [`navigate`].
pub fn open(app: &AppHandle, input: &str) -> Result<&'static str, String> {
    let state = app.state::<AppState>();
    let url = browser::resolve_input(input).ok_or("Escribe una dirección o algo que buscar.")?;

    if let Some(kind) = MediaKind::of(&url, None) {
        let context = StreamContext { user_agent: Some(browser::USER_AGENT.into()), ..Default::default() };
        let item = detected(&url, kind, "Enlace directo".into(), None, context);
        state.media.add(item.clone());
        emit_media(app);
        inspect_in_background(app, item);
        return Ok("media");
    }

    let webview = browser_webview(app)?;
    webview.navigate(url.clone()).map_err(|err| err.to_string())?;
    update_page(app, |page| {
        *page = PageState { open: true, url: url.to_string(), title: String::new(), loading: true };
    });
    Ok("page")
}

#[tauri::command]
pub fn browser_back(app: AppHandle) -> Result<(), String> {
    browser_webview(&app)?.eval("history.back()").map_err(|err| err.to_string())
}

#[tauri::command]
pub fn browser_forward(app: AppHandle) -> Result<(), String> {
    browser_webview(&app)?.eval("history.forward()").map_err(|err| err.to_string())
}

#[tauri::command]
pub fn browser_reload(app: AppHandle) -> Result<(), String> {
    browser_webview(&app)?.reload().map_err(|err| err.to_string())
}

/// Back to the home screen.
#[tauri::command]
pub fn go_home(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    browser::close(&browser_webview(&app)?).map_err(|err| err.to_string())?;
    state.media.set_page("");
    state.media.clear();
    emit_media(&app);
    update_page(&app, |page| *page = PageState::default());
    Ok(())
}

/// The interface reserves an area for the browser and reports where it is, in
/// its own coordinates, along with the height of its viewport.
#[tauri::command]
pub fn set_browser_bounds(
    app: AppHandle,
    state: State<'_, AppState>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    viewport_height: f64,
) -> Result<(), String> {
    let webview = browser_webview(&app)?;

    // On macOS the window's content runs underneath the title bar and the
    // interface's webview pushes its page down to clear it, so the page's
    // coordinates are offset from the window's by that much.
    let title_bar_inset = app
        .get_webview(UI_LABEL)
        .and_then(|ui| {
            let scale = ui.window().scale_factor().ok()?;
            let view_height = ui.bounds().ok()?.size.to_logical::<f64>(scale).height;
            Some((view_height - viewport_height).max(0.0))
        })
        .unwrap_or(0.0);

    browser::set_bounds(&webview, x, y + title_bar_inset, width, height).map_err(|err| err.to_string())?;
    if state.page.lock().unwrap().open {
        webview.show().map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn add_favorite(state: State<'_, AppState>, title: String, url: String) -> Result<Vec<Favorite>, String> {
    state.favorites.add(&title, &url)
}

#[tauri::command]
pub fn remove_favorite(state: State<'_, AppState>, id: String) -> Result<Vec<Favorite>, String> {
    state.favorites.remove(&id)
}

#[tauri::command]
pub fn clear_media(app: AppHandle, state: State<'_, AppState>) {
    state.media.clear();
    emit_media(&app);
}

/// Sends a detected video to a TV.
#[tauri::command]
pub async fn cast(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    media_id: String,
) -> Result<(), String> {
    let device = state.devices.get(&device_id).ok_or("Ese TV ya no está disponible en la red.")?;
    let item = state.media.get(&media_id).ok_or("Ese video ya no está disponible. Recarga la página.")?;
    start_cast(&app, &state, device, item, 0.0, false).await
}

/// Starts over what is on the TV: a new connection to the TV and a new request
/// for the stream. For when either got stuck (a network hiccup, a streamer
/// whose broadcast dropped and came back...).
#[tauri::command]
pub async fn reconnect(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let (device_id, item, started_at) = state.last_cast.lock().unwrap().clone().ok_or("No hay nada que reconectar.")?;
    let device = state.devices.get(&device_id).ok_or("Ese TV ya no está disponible en la red.")?;

    // A live stream the relay is already following is picked up where it is:
    // asking the site for it again starts a new viewing session, which on
    // Twitch opens with another advert break. Unless that already failed.
    let failed = state.playback.lock().unwrap().as_ref().is_none_or(|status| status.error.is_some());
    let following = state.linear_cast.lock().unwrap().as_ref().map(|(_, spec)| spec.clone());
    if let (Some(spec), false) = (following, failed) {
        set_advert_break(&app, None);
        load_on_tv(&app, &state, device, spec, true);
        return Ok(());
    }

    // Stream addresses expire: use the one the page offers now, if it still offers one.
    let item = state.media.current_version(&item).unwrap_or(item);
    // A video (not a live stream) carries on from where it was, or from where
    // it was asked to start if the TV had not got that far yet.
    let resume_at = state
        .playback
        .lock()
        .unwrap()
        .as_ref()
        .filter(|status| !status.live && status.duration.is_some())
        .map_or(started_at, |status| status.position);
    start_cast(&app, &state, device, item, resume_at, true).await
}

/// Works out how to play `item` on `device` and starts it.
async fn start_cast(
    app: &AppHandle,
    state: &AppState,
    device: Device,
    item: DetectedMedia,
    start_at: f64,
    fresh: bool,
) -> Result<(), String> {
    let (mut spec, linear_stream) = prepare(state, &device, &item).await?;
    if !spec.live {
        spec.start_at = start_at;
    }
    *state.linear_cast.lock().unwrap() = linear_stream.map(|stream| (stream, spec.clone()));
    set_advert_break(app, None);
    *state.last_cast.lock().unwrap() = Some((device.id.clone(), item, spec.start_at));
    load_on_tv(app, state, device, spec, fresh);

    // The TV takes over: no need to keep playing (and downloading) it here too.
    if let Ok(webview) = browser_webview(app) {
        browser::pause_playback(&webview);
    }
    Ok(())
}

/// Tells the TV to play `spec`, connecting to it first if needed. `fresh`
/// drops the connection to the TV, if there is one, instead of reusing it.
fn load_on_tv(app: &AppHandle, state: &AppState, device: Device, spec: MediaSpec, fresh: bool) {
    {
        let mut session = state.session.lock().unwrap();
        let reusable =
            !fresh && session.as_ref().is_some_and(|session| session.device_id == device.id && session.is_alive());
        if !reusable {
            match session.take() {
                // The same TV is about to be told what to play: a "stop" from the
                // connection being replaced could arrive after that and stop it.
                Some(previous) if previous.device_id == device.id => drop(previous),
                Some(previous) => previous.stop(),
                None => {}
            }
            let generation = state.session_generation.fetch_add(1, Ordering::SeqCst) + 1;
            let app = app.clone();
            *session = Some(Session::start(
                device,
                Arc::new(move |status| {
                    let state = app.state::<AppState>();
                    if state.session_generation.load(Ordering::SeqCst) == generation {
                        *state.playback.lock().unwrap() = Some(status.clone());
                        let _ = app.emit("playback", status);
                    }
                }),
            ));
        }
        if let Some(session) = session.as_ref() {
            session.send(Command::Load(spec));
        }
    }
}

/// Works out what URL and format to hand to this particular TV.
/// Also returns the relay stream's id when the TV gets it as one continuous download.
async fn prepare(
    state: &AppState,
    device: &Device,
    item: &DetectedMedia,
) -> Result<(MediaSpec, Option<String>), String> {
    let url = Url::parse(&item.url).map_err(|_| "La dirección del video no es válida.".to_owned())?;
    let local_ip = local_ip_towards(device.ip).map_err(|err| format!("No hay ruta de red hacia el TV: {err}"))?;
    let title = if item.title.is_empty() { item.site.clone() } else { item.title.clone() };
    let spec = |url: String, content_type: &str, live: bool, hls_fmp4: bool| MediaSpec {
        url,
        content_type: content_type.to_owned(),
        title: title.clone(),
        live,
        hls_fmp4,
        start_at: 0.0,
    };

    match (item.kind, device.kind) {
        (MediaKind::Hls, kind) => {
            let probe = media::probe_hls(&state.proxy, &item.context, &url).await.map_err(|err| {
                format!("No se pudo abrir el stream ({err}). Recarga la página e inténtalo de nuevo.")
            })?;
            let stream = state.proxy.register(item.context.clone(), url);
            match kind {
                DeviceKind::Chromecast => {
                    let url = state.proxy.relay_url(local_ip, &stream, "stream.m3u8");
                    Ok((spec(url, "application/x-mpegURL", probe.live, probe.fmp4), None))
                }
                // DLNA TVs rarely play HLS: they get it as one continuous stream.
                DeviceKind::Dlna if probe.encrypted => {
                    Err("Este stream está cifrado y este TV no puede reproducirlo.".into())
                }
                // Only the picture would reach the TV.
                DeviceKind::Dlna if probe.separate_audio => {
                    Err("Este video trae el sonido por separado y este TV no puede reproducirlo.".into())
                }
                DeviceKind::Dlna => {
                    let url = state.proxy.linear_url(local_ip, &stream, "stream.ts");
                    Ok((spec(url, "video/mpeg", true, false), Some(stream)))
                }
            }
        }
        (MediaKind::File, _) => {
            let (name, content_type) =
                match url.path().rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()) {
                    Some(extension) if extension == "webm" => ("video.webm", "video/webm"),
                    Some(extension) if extension == "mkv" => ("video.mkv", "video/x-matroska"),
                    _ => ("video.mp4", "video/mp4"),
                };
            let stream = state.proxy.register(item.context.clone(), url);
            Ok((spec(state.proxy.relay_url(local_ip, &stream, name), content_type, false, false), None))
        }
        // DASH manifests cannot be relayed (yet); a Chromecast can fetch them itself.
        (MediaKind::Dash, DeviceKind::Chromecast) => {
            Ok((spec(item.url.clone(), "application/dash+xml", false, false), None))
        }
        (MediaKind::Dash, DeviceKind::Dlna) => Err("Este TV no puede reproducir streams DASH.".into()),
    }
}

/// Play, pause, seek, change volume, mute or stop what is on the TV.
#[tauri::command]
pub fn playback_control(
    app: AppHandle,
    state: State<'_, AppState>,
    action: String,
    value: Option<f64>,
) -> Result<(), String> {
    let session = state.session.lock().unwrap();
    let command = match (action.as_str(), value) {
        ("play", _) => Command::Play,
        ("pause", _) => Command::Pause,
        ("seek", Some(position)) => Command::Seek(position.max(0.0)),
        ("volume", Some(level)) => Command::SetVolume(level),
        ("mute", Some(muted)) => Command::SetMuted(muted != 0.0),
        ("stop", _) => {
            drop(session);
            state.stop_playback();
            *state.linear_cast.lock().unwrap() = None;
            set_advert_break(&app, None);
            return Ok(());
        }
        _ => return Err(format!("Acción desconocida: {action}")),
    };
    match session.as_ref() {
        Some(active) if active.send(command) => Ok(()),
        _ => Err("No hay nada reproduciéndose en el TV.".into()),
    }
}

// ---- Reports from the embedded browser -------------------------------------

/// What the script injected in web pages tells the app. This is the only
/// command web content is allowed to call, so nothing in it is trusted.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum BrowserReport {
    /// A video stream was requested by the page.
    #[serde(rename_all = "camelCase")]
    Media { url: String, content_type: Option<String>, frame_url: Option<String>, key: Option<String> },
    /// The page changed without a page load (single-page sites).
    Page,
}

#[tauri::command]
pub async fn browser_report(app: AppHandle, webview: Webview, report: BrowserReport) -> Result<(), String> {
    if webview.label() != browser::LABEL {
        return Err("not allowed".into());
    }
    let state = app.state::<AppState>();
    // Where the browser really is, rather than where the page claims to be.
    let page_url = webview.url().map_err(|err| err.to_string())?;
    if state.media.set_page(page_url.as_str()) {
        emit_media(&app);
    }
    look_up_post_videos(&app, &page_url);

    match report {
        BrowserReport::Page => update_page(&app, |page| {
            if page.open {
                page.url = page_url.to_string();
            }
        }),
        BrowserReport::Media { url, content_type, frame_url, key } => {
            let Ok(url) = Url::parse(&url) else { return Ok(()) };
            if !matches!(url.scheme(), "http" | "https") {
                return Ok(());
            }
            let Some(kind) = MediaKind::of(&url, content_type.as_deref()) else { return Ok(()) };

            // The stream is requested from the frame it plays in, which is often
            // a player embedded from another site.
            let referer = frame_url
                .and_then(|frame| Url::parse(&frame).ok())
                .filter(|frame| matches!(frame.scheme(), "http" | "https"))
                .unwrap_or_else(|| page_url.clone());
            let cookies = webview.cookies_for_url(url.clone()).ok().and_then(|cookies| {
                let header: Vec<String> =
                    cookies.iter().map(|cookie| format!("{}={}", cookie.name(), cookie.value())).collect();
                let host = url.host_str()?.to_owned();
                (!header.is_empty()).then(|| (host, header.join("; ")))
            });
            let context =
                StreamContext { user_agent: Some(browser::USER_AGENT.into()), referer: Some(referer.into()), cookies };

            let title = state.page.lock().unwrap().title.clone();
            let item = DetectedMedia { site: site_name(&page_url), ..detected(&url, kind, title, key, context) };
            if state.media.add(item.clone()) {
                emit_media(&app);
                inspect_in_background(&app, item);
            }
        }
    }
    Ok(())
}

/// On a post on X, lists its videos as plain MP4 files: unlike the stream the
/// page plays, any TV can play those. They take the place of that stream.
fn look_up_post_videos(app: &AppHandle, page_url: &Url) {
    let Some(post) = sites::x_post_id(page_url) else { return };
    let state = app.state::<AppState>();
    if !state.media.claim("x-post") {
        return;
    }
    let page = state.media.page();
    let (app, page_url) = (app.clone(), page_url.clone());
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let videos = match sites::x_post_videos(&post).await {
            Ok(videos) => videos,
            Err(err) => {
                if debug_enabled() {
                    eprintln!("[sites] cannot look up post {post} on X: {err}");
                }
                return;
            }
        };
        // The answer may arrive after the browser moved on.
        if videos.is_empty() || state.media.page() != page {
            return;
        }
        let title = state.page.lock().unwrap().title.clone();
        for (index, video) in videos.into_iter().enumerate() {
            let context = StreamContext {
                user_agent: Some(browser::USER_AGENT.into()),
                referer: Some(page_url.to_string()),
                cookies: None,
            };
            let key = Some(format!("x:{post}:{index}"));
            let item = DetectedMedia {
                site: site_name(&page_url),
                height: video.height,
                live: Some(false),
                ..detected(&video.url, MediaKind::File, title.clone(), key, context)
            };
            state.media.add_preferred(item, video.supersedes);
        }
        emit_media(&app);
    });
}

fn detected(url: &Url, kind: MediaKind, title: String, key: Option<String>, context: StreamContext) -> DetectedMedia {
    DetectedMedia {
        id: uuid::Uuid::new_v4().simple().to_string(),
        url: url.to_string(),
        kind,
        title,
        site: site_name(url),
        height: None,
        live: None,
        key,
        context,
    }
}

fn site_name(url: &Url) -> String {
    url.host_str().unwrap_or_default().trim_start_matches("www.").to_owned()
}

/// Looks into an HLS stream to describe it (quality, live or not) and to fold
/// its quality variants into one entry. Streams that cannot be fetched are
/// removed: the TV would not be able to play them either.
fn inspect_in_background(app: &AppHandle, item: DetectedMedia) {
    if item.kind != MediaKind::Hls {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let Ok(url) = Url::parse(&item.url) else { return };
        match media::probe_hls(&state.proxy, &item.context, &url).await {
            Ok(probe) => state.media.describe(&item.id, &probe),
            Err(_) => state.media.discard(&item.id),
        }
        emit_media(&app);
    });
}
