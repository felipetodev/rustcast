//! Local HTTP relay between the TV and the site hosting the video.
//!
//! TVs fetch streams themselves, but most sites only serve them to requests that
//! look like they come from their own page (Referer, Origin, cookies) and rarely
//! send the CORS headers a Chromecast insists on. The TV is therefore pointed at
//! this relay, which fetches each playlist and segment on its behalf with the
//! right headers and rewrites playlists so follow-up requests come back here.
//!
//! Each stream handed to a TV is registered first and gets a short id. The TV is
//! then given one of two URLs (kept short on purpose: TVs choke on long ones):
//!
//! - `/<token>/relay/<stream>/<name>`: the stream as it is (a video file, or an
//!   HLS playlist whose entries are rewritten to `/<token>/fetch/<stream>/...`).
//! - `/<token>/linear/<stream>/<name>`: an HLS stream flattened into one endless
//!   download by sending its segments back to back, for the many TVs (most DLNA
//!   renderers) that cannot play HLS at all.
//!
//! The random token keeps other machines on the network from using the relay.

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
    routing::any,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use url::Url;

use crate::{hls, remux::Transmuxer};

const MAX_STREAMS: usize = 8;
const MAX_PLAYLIST_BYTES: usize = 8 * 1024 * 1024;
const HLS_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";

/// A linear stream starts this many segments before the newest one, so the TV
/// has something to buffer right away.
const LIVE_EDGE_SEGMENTS: usize = 3;
/// A live stream that publishes nothing new for this long is considered over.
/// Size of the pieces a repackaged segment is sent in: whole 188-byte packets.
const REPACKAGED_CHUNK: usize = 188 * 348;
/// How long the TV is given to come back for the broadcast after an advert
/// break before the stream simply carries on.
const ADVERT_RESTART_WAIT: Duration = Duration::from_secs(12);
const LIVE_STALL_LIMIT: Duration = Duration::from_secs(60);
const MAX_PLAYLIST_FAILURES: u32 = 5;

/// DLNA renderers ask how a resource may be consumed; these are the answers for
/// "seekable file" and "stream to play as it arrives".
const DLNA_FILE_FEATURES: &str = "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";
const DLNA_STREAM_FEATURES: &str = "DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// Set `RUSTCAST_DEBUG=1` to log what TVs ask the relay for.
pub fn debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RUSTCAST_DEBUG").is_some())
}

fn log_request(kind: &str, method: &Method, headers: &HeaderMap) {
    if debug_enabled() {
        let range = headers.get(header::RANGE).and_then(|range| range.to_str().ok()).unwrap_or("-");
        eprintln!("[proxy] {kind} {method} range={range}");
    }
}

/// How the origin expects to be asked for a stream.
#[derive(Clone, Debug, Default)]
pub struct StreamContext {
    pub user_agent: Option<String>,
    /// Page (or frame) the video was playing in.
    pub referer: Option<String>,
    /// `(host, Cookie header)` captured from the browser, only sent to that host.
    pub cookies: Option<(String, String)>,
}

/// A stream a TV has been pointed at.
struct Stream {
    context: StreamContext,
    target: Url,
    /// For linear playback: the variant picked from the master playlist, so the
    /// TV's repeated probing requests do not re-download it every time.
    linear_source: Mutex<Option<LinearSource>>,
}

#[derive(Clone)]
struct LinearSource {
    playlist_url: Url,
}

#[derive(Default)]
struct Streams {
    by_id: HashMap<String, Arc<Stream>>,
    order: VecDeque<String>,
}

pub struct Proxy {
    port: u16,
    token: String,
    http: reqwest::Client,
    streams: Mutex<Streams>,
    advert_watcher: Mutex<Option<AdvertWatcher>>,
}

/// What happens with adverts in a stream a TV is playing through the relay.
#[derive(Clone, Debug, PartialEq)]
pub enum AdvertEvent {
    /// An advert break is being sent to the TV; `ends` is when the broadcaster
    /// says it finishes (seconds since the Unix epoch), if it says.
    Started { ends: Option<f64> },
    /// The break is over and the broadcast is about to resume.
    Ended,
}

/// Told about the adverts of the stream with the given id. Answering `true` to
/// [`AdvertEvent::Ended`] means the TV is going to be restarted on the
/// broadcast, so the relay holds the rest of the stream back for it.
pub type AdvertWatcher = Arc<dyn Fn(&str, AdvertEvent) -> bool + Send + Sync>;

impl Proxy {
    /// Starts the relay on a random port, reachable from the local network.
    pub async fn start() -> std::io::Result<Arc<Self>> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(std::io::Error::other)?;
        let proxy = Arc::new(Self {
            port: listener.local_addr()?.port(),
            token: uuid::Uuid::new_v4().simple().to_string(),
            http,
            streams: Mutex::default(),
            advert_watcher: Mutex::default(),
        });

        let app = Router::new()
            .route("/{token}/relay/{stream}/{name}", any(relay_entry))
            .route("/{token}/fetch/{stream}/{target}/{name}", any(relay_fetch))
            .route("/{token}/linear/{stream}/{name}", any(linear))
            .with_state(proxy.clone());
        tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                eprintln!("[proxy] server stopped: {err}");
            }
        });
        Ok(proxy)
    }

    /// Registers a stream and the headers its origin expects, returning its id.
    /// Only the most recent streams are kept.
    pub fn register(&self, context: StreamContext, target: Url) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let mut streams = self.streams.lock().unwrap();
        streams.by_id.insert(id.clone(), Arc::new(Stream { context, target, linear_source: Mutex::new(None) }));
        streams.order.push_back(id.clone());
        while streams.order.len() > MAX_STREAMS {
            if let Some(old) = streams.order.pop_front() {
                streams.by_id.remove(&old);
            }
        }
        id
    }

    /// URL a device on the network can use to fetch the stream through the relay.
    /// `local_ip` must be this machine's address as seen by that device.
    pub fn relay_url(&self, local_ip: IpAddr, stream_id: &str, name: &str) -> String {
        self.entry_url(local_ip, "relay", stream_id, name)
    }

    /// Like [`Self::relay_url`], but the stream must be HLS and the result is a
    /// single continuous download of its segments, for TVs without HLS support.
    pub fn linear_url(&self, local_ip: IpAddr, stream_id: &str, name: &str) -> String {
        self.entry_url(local_ip, "linear", stream_id, name)
    }

    fn entry_url(&self, local_ip: IpAddr, kind: &str, stream_id: &str, name: &str) -> String {
        let authority = std::net::SocketAddr::new(local_ip, self.port);
        format!("http://{authority}/{}/{kind}/{stream_id}/{name}", self.token)
    }

    /// Downloads a playlist, returning its text and its URL after redirects.
    pub async fn fetch_playlist(&self, context: &StreamContext, url: &Url) -> Result<(String, Url), String> {
        let response = self.request(context, url).send().await.map_err(|err| err.to_string())?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        let final_url = response.url().clone();
        let text = response.text().await.map_err(|err| err.to_string())?;
        if !hls::looks_like_playlist(&text) {
            return Err("not an HLS playlist".into());
        }
        Ok((text, final_url))
    }

    /// Builds a request to the origin the way the site's own player would.
    pub fn request(&self, context: &StreamContext, url: &Url) -> reqwest::RequestBuilder {
        let mut request = self.http.get(url.clone()).header(header::ACCEPT, "*/*");
        if let Some(user_agent) = &context.user_agent {
            request = request.header(header::USER_AGENT, user_agent);
        }
        if let Some(referer) = context.referer.as_deref().and_then(|referer| Url::parse(referer).ok()) {
            // Same defaults as a browser: full referrer within a site, origin only across sites.
            let origin = referer.origin().ascii_serialization();
            if referer.origin() == url.origin() {
                request = request.header(header::REFERER, referer.as_str());
            } else {
                request = request.header(header::REFERER, format!("{origin}/")).header(header::ORIGIN, origin);
            }
        }
        if let Some((host, cookies)) = &context.cookies {
            if url.host_str() == Some(host.as_str()) {
                request = request.header(header::COOKIE, cookies);
            }
        }
        request
    }

    /// The stream a request refers to, if its token and id are valid.
    pub fn watch_adverts(&self, watcher: AdvertWatcher) {
        *self.advert_watcher.lock().unwrap() = Some(watcher);
    }

    fn report_adverts(&self, stream_id: &str, event: AdvertEvent) -> bool {
        let watcher = self.advert_watcher.lock().unwrap().clone();
        watcher.is_some_and(|watcher| watcher(stream_id, event))
    }

    fn stream(&self, token: &str, id: &str) -> Option<Arc<Stream>> {
        if token != self.token {
            return None;
        }
        self.streams.lock().unwrap().by_id.get(id).cloned()
    }
}

/// This machine's address on the network that reaches `device`.
pub fn local_ip_towards(device: IpAddr) -> std::io::Result<IpAddr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // Connecting a UDP socket sends nothing; it only selects the route.
    socket.connect((device, 9))?;
    Ok(socket.local_addr()?.ip())
}

/// URL under `prefix` that makes the relay fetch `target`. The trailing name is
/// only there so players that go by file extension see a familiar one.
fn fetch_url(prefix: &str, target: &Url) -> String {
    let name: String = target
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let name = if name.is_empty() { "stream" } else { &name };
    format!("{prefix}/{}/{name}", URL_SAFE_NO_PAD.encode(target.as_str()))
}

fn decode_target(encoded: &str) -> Option<Url> {
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let url = Url::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// Rejects anything but GET/HEAD; answers CORS preflights.
fn preflight(method: &Method) -> Option<Response> {
    if method == Method::OPTIONS {
        Some(with_cors(empty(StatusCode::NO_CONTENT)))
    } else if method != Method::GET && method != Method::HEAD {
        Some(empty(StatusCode::METHOD_NOT_ALLOWED))
    } else {
        None
    }
}

/// The stream itself.
async fn relay_entry(
    State(proxy): State<Arc<Proxy>>,
    Path((token, stream_id, _name)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    log_request("relay", &method, &headers);
    if let Some(response) = preflight(&method) {
        return response;
    }
    let Some(stream) = proxy.stream(&token, &stream_id) else { return empty(StatusCode::NOT_FOUND) };
    let target = stream.target.clone();
    relay(&proxy, &stream_id, &stream, &target, &method, &headers).await
}

/// Something the stream's playlist refers to: a variant, a segment, a key...
async fn relay_fetch(
    State(proxy): State<Arc<Proxy>>,
    Path((token, stream_id, target, _name)): Path<(String, String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = preflight(&method) {
        return response;
    }
    let Some(stream) = proxy.stream(&token, &stream_id) else { return empty(StatusCode::NOT_FOUND) };
    let Some(target) = decode_target(&target) else { return empty(StatusCode::BAD_REQUEST) };
    relay(&proxy, &stream_id, &stream, &target, &method, &headers).await
}

async fn relay(
    proxy: &Proxy,
    stream_id: &str,
    stream: &Stream,
    target: &Url,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    // HEAD is answered from a GET whose body is dropped: plenty of origins refuse HEAD.
    let mut request = proxy.request(&stream.context, target);
    if let Some(range) = headers.get(header::RANGE) {
        request = request.header(header::RANGE, range);
    }
    let upstream = match request.send().await {
        Ok(upstream) => upstream,
        Err(err) => {
            eprintln!("[proxy] {target}: {err}");
            return with_cors(empty(StatusCode::BAD_GATEWAY));
        }
    };

    let status = upstream.status();
    let final_url = upstream.url().clone();
    let mut response = Response::builder()
        .status(status)
        .header("transfermode.dlna.org", "Streaming")
        .header("contentfeatures.dlna.org", DLNA_FILE_FEATURES);
    for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES] {
        if let Some(value) = upstream.headers().get(&name) {
            response = response.header(name, value);
        }
    }
    if method == Method::HEAD {
        return with_cors(response.body(Body::empty()).unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY)));
    }
    if !status.is_success() {
        let body = Body::from_stream(upstream.bytes_stream());
        return with_cors(response.body(body).unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY)));
    }

    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut body = upstream.bytes_stream();
    // Peek at the first bytes: sites often mislabel playlists and segments.
    let first = match body.next().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(err)) => {
            eprintln!("[proxy] {target}: {err}");
            return with_cors(empty(StatusCode::BAD_GATEWAY));
        }
        None => Bytes::new(),
    };

    let is_playlist = content_type.contains("mpegurl") || hls::looks_like_playlist(&String::from_utf8_lossy(&first));
    if is_playlist {
        let mut text = first.to_vec();
        while let Some(chunk) = body.next().await {
            let Ok(chunk) = chunk else { return with_cors(empty(StatusCode::BAD_GATEWAY)) };
            text.extend_from_slice(&chunk);
            if text.len() > MAX_PLAYLIST_BYTES {
                return with_cors(empty(StatusCode::BAD_GATEWAY));
            }
        }
        // Send follow-up requests back to whatever address the TV used to reach us.
        let host = headers.get(header::HOST).and_then(|host| host.to_str().ok()).unwrap_or("localhost");
        let prefix = format!("http://{host}/{}/fetch/{stream_id}", proxy.token);
        let rewritten =
            hls::rewrite_playlist(&String::from_utf8_lossy(&text), &final_url, &|url| fetch_url(&prefix, url));
        let response = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, HLS_CONTENT_TYPE)
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(rewritten));
        return with_cors(response.unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY)));
    }

    // MPEG-TS segments disguised as images or text confuse TVs; label them properly.
    let is_mpeg_ts = first.first() == Some(&0x47) && first.get(188).is_none_or(|byte| *byte == 0x47);
    if is_mpeg_ts && !content_type.starts_with("video/") {
        if let Some(headers) = response.headers_mut() {
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
        }
    }

    let body = Body::from_stream(futures_util::stream::iter([Ok(first)]).chain(body));
    with_cors(response.body(body).unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY)))
}

/// Serves an HLS stream as one continuous download.
async fn linear(
    State(proxy): State<Arc<Proxy>>,
    Path((token, stream_id, _name)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    log_request("linear", &method, &headers);
    if let Some(response) = preflight(&method) {
        return response;
    }
    let Some(stream) = proxy.stream(&token, &stream_id) else { return empty(StatusCode::NOT_FOUND) };

    let failed = |err: String| {
        eprintln!("[proxy] {}: {err}", stream.target);
        let unsupported = err == ENCRYPTED;
        empty(if unsupported { StatusCode::UNSUPPORTED_MEDIA_TYPE } else { StatusCode::BAD_GATEWAY })
    };

    // TVs probe a stream with several HEAD and GET requests before playing it;
    // only the first one pays for walking the master playlist.
    let known = stream.linear_source.lock().unwrap().clone();
    let (source, playlist) = match (known, method == Method::HEAD) {
        (Some(source), true) => (source, None),
        (Some(source), false) => match proxy.fetch_playlist(&stream.context, &source.playlist_url).await {
            Ok((text, url)) => (source, Some(hls::parse_media_playlist(&text, &url))),
            Err(err) => return failed(err),
        },
        (None, _) => match resolve_linear_source(&proxy, &stream).await {
            Ok((source, playlist)) => (source, Some(playlist)),
            Err(err) => return failed(err),
        },
    };

    let response = Response::builder()
        // Always a transport stream: fragmented-MP4 segments are repackaged as one.
        .header(header::CONTENT_TYPE, "video/mpeg")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("transfermode.dlna.org", "Streaming")
        .header("contentfeatures.dlna.org", DLNA_STREAM_FEATURES);

    let body = match playlist {
        Some(playlist) if method == Method::GET => {
            // A small buffer: segments are downloaded only as fast as the TV consumes them.
            let (chunks, receiver) = mpsc::channel(8);
            let pump = pump_segments(proxy.clone(), stream.clone(), stream_id, source.playlist_url, playlist, chunks);
            tokio::spawn(pump);
            Body::from_stream(futures_util::stream::unfold(receiver, |mut receiver| async {
                receiver.recv().await.map(|chunk| (chunk, receiver))
            }))
        }
        // HEAD: the body is never sent, but it must not look like a zero-byte
        // file. A TV that reads `Content-Length: 0` gives up on the stream.
        _ => Body::from_stream(futures_util::stream::empty::<Chunk>()),
    };
    response.body(body).unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY))
}

const ENCRYPTED: &str = "encrypted HLS cannot be flattened";

/// Follows a master playlist to the variant worth playing and remembers it.
async fn resolve_linear_source(proxy: &Proxy, stream: &Stream) -> Result<(LinearSource, hls::MediaPlaylist), String> {
    let (mut text, mut url) = proxy.fetch_playlist(&stream.context, &stream.target).await?;
    let info = hls::inspect_playlist(&text, &url);
    if info.is_master {
        let variant = info.best_variant().ok_or("master playlist without variants")?;
        (text, url) = proxy.fetch_playlist(&stream.context, &variant.url).await?;
    }
    let playlist = hls::parse_media_playlist(&text, &url);
    if playlist.encrypted {
        return Err(ENCRYPTED.into());
    }
    let source = LinearSource { playlist_url: url };
    *stream.linear_source.lock().unwrap() = Some(source.clone());
    Ok((source, playlist))
}

type Chunk = Result<Bytes, std::io::Error>;

/// Feeds the segments of a media playlist into `chunks`, in order, polling the
/// playlist for new ones while the stream is live. Ends when the stream does or
/// when the TV stops listening.
async fn pump_segments(
    proxy: Arc<Proxy>,
    stream: Arc<Stream>,
    stream_id: String,
    playlist_url: Url,
    mut playlist: hls::MediaPlaylist,
    chunks: mpsc::Sender<Chunk>,
) {
    let live_edge = |playlist: &hls::MediaPlaylist| {
        playlist.media_sequence + playlist.segments.len().saturating_sub(LIVE_EDGE_SEGMENTS) as u64
    };
    // Sequence number of the next segment to send. An advert break that is
    // already over is not worth starting on: join the broadcast after it.
    let after_adverts = match playlist.adverts.iter().rposition(|advert| *advert) {
        Some(last) if last + 1 < playlist.segments.len() => playlist.media_sequence + last as u64 + 1,
        _ => 0,
    };
    let mut next = if playlist.ended { playlist.media_sequence } else { live_edge(&playlist).max(after_adverts) };
    // The latest advert break reported, while one is being sent.
    let mut advert_break: Option<Option<f64>> = None;

    let mut repackager = Repackager::default();

    let mut last_progress = Instant::now();
    loop {
        let listed_until = playlist.media_sequence + playlist.segments.len() as u64;
        if next < playlist.media_sequence {
            // Fell behind: the segments in between are gone.
            next = playlist.media_sequence;
        } else if next > listed_until + 30 {
            // The numbering restarted (the broadcast was restarted).
            next = live_edge(&playlist);
        }

        let fresh = playlist.segments.iter().enumerate().skip((next - playlist.media_sequence) as usize);
        let mut sent_any = false;
        for (index, segment) in fresh {
            if playlist.adverts.get(index).copied().unwrap_or(false) {
                if advert_break != Some(playlist.adverts_end) {
                    advert_break = Some(playlist.adverts_end);
                    proxy.report_adverts(&stream_id, AdvertEvent::Started { ends: playlist.adverts_end });
                }
            } else if advert_break.take().is_some() && proxy.report_adverts(&stream_id, AdvertEvent::Ended) {
                // TVs tend to choke on the cut back to the broadcast, so the TV
                // is being restarted on it: wait for it to drop this connection.
                if tokio::time::timeout(ADVERT_RESTART_WAIT, chunks.closed()).await.is_ok() {
                    return;
                }
            }
            let sent = match playlist.init_for(index) {
                // Fragmented MP4: TVs want a transport stream.
                Some(init) => repackager.forward(&proxy, &stream.context, init, segment, &chunks).await,
                None => forward(&proxy, &stream.context, segment, &chunks).await,
            };
            if sent.is_err() {
                return;
            }
            next += 1;
            sent_any = true;
        }

        if playlist.ended || chunks.is_closed() {
            return;
        }
        if sent_any {
            last_progress = Instant::now();
        } else if last_progress.elapsed() > LIVE_STALL_LIMIT {
            return;
        } else {
            tokio::time::sleep(Duration::from_secs_f64((playlist.target_duration / 2.0).clamp(0.5, 3.0))).await;
        }

        let mut failures = 0;
        playlist = loop {
            match proxy.fetch_playlist(&stream.context, &playlist_url).await {
                Ok((text, url)) => break hls::parse_media_playlist(&text, &url),
                Err(err) => {
                    failures += 1;
                    if failures >= MAX_PLAYLIST_FAILURES || chunks.is_closed() {
                        eprintln!("[proxy] {playlist_url}: {err}");
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };
    }
}

/// Streams one segment to the TV. `Err` means the TV went away; a segment the
/// origin refuses is skipped, which the TV shows as a brief glitch.
async fn forward(proxy: &Proxy, context: &StreamContext, url: &Url, chunks: &mpsc::Sender<Chunk>) -> Result<(), ()> {
    let response = match proxy.request(context, url).send().await {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            eprintln!("[proxy] {url}: HTTP {}", response.status().as_u16());
            return Ok(());
        }
        Err(err) => {
            eprintln!("[proxy] {url}: {err}");
            return Ok(());
        }
    };
    let mut body = response.bytes_stream();
    let mut sent = 0;
    while let Some(chunk) = body.next().await {
        let Ok(chunk) = chunk else { break };
        sent += chunk.len();
        chunks.send(Ok(chunk)).await.map_err(drop)?;
    }
    if debug_enabled() {
        eprintln!("[proxy] sent {sent} bytes of {}", url.path());
    }
    Ok(())
}

/// Sends fragmented-MP4 segments to the TV as a transport stream.
#[derive(Default)]
struct Repackager {
    /// The initialization section in use and the converter set up from it.
    current: Option<(Url, Transmuxer)>,
    /// An initialization section that could not be used: its segments are skipped.
    unusable: Option<Url>,
}

impl Repackager {
    /// Like [`forward`], for a segment that needs the initialization section `init`.
    async fn forward(
        &mut self,
        proxy: &Proxy,
        context: &StreamContext,
        init: &Url,
        segment: &Url,
        chunks: &mpsc::Sender<Chunk>,
    ) -> Result<(), ()> {
        if self.unusable.as_ref() == Some(init) {
            return Ok(());
        }
        if self.current.as_ref().is_none_or(|(current, _)| current != init) {
            let Some(section) = download(proxy, context, init).await else { return Ok(()) };
            let prepared = match &mut self.current {
                // Different content spliced into the stream (an advert, say).
                Some((current, transmuxer)) => transmuxer.splice(&section).map(|()| *current = init.clone()),
                None => Transmuxer::new(&section).map(|transmuxer| self.current = Some((init.clone(), transmuxer))),
            };
            if let Err(err) = prepared {
                eprintln!("[proxy] {init}: {err}");
                self.unusable = Some(init.clone());
                // Nothing playable so far: there is no point in keeping the TV waiting.
                return if self.current.is_some() { Ok(()) } else { Err(()) };
            }
        }
        let Some((_, transmuxer)) = &mut self.current else { return Ok(()) };
        let Some(data) = download(proxy, context, segment).await else { return Ok(()) };
        let packets = Bytes::from(transmuxer.push(&data));
        if debug_enabled() {
            eprintln!("[proxy] repackaged {} bytes of {} into {}", data.len(), segment.path(), packets.len());
        }
        // In pieces, so the TV's pace decides how far ahead segments are downloaded.
        for start in (0..packets.len()).step_by(REPACKAGED_CHUNK) {
            let end = (start + REPACKAGED_CHUNK).min(packets.len());
            chunks.send(Ok(packets.slice(start..end))).await.map_err(drop)?;
        }
        Ok(())
    }
}

/// Downloads a whole segment. `None` when the origin refuses it.
async fn download(proxy: &Proxy, context: &StreamContext, url: &Url) -> Option<Bytes> {
    let response = match proxy.request(context, url).send().await {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            eprintln!("[proxy] {url}: HTTP {}", response.status().as_u16());
            return None;
        }
        Err(err) => {
            eprintln!("[proxy] {url}: {err}");
            return None;
        }
    };
    response.bytes().await.ok()
}

fn empty(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

fn with_cors(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, HEAD, OPTIONS"));
    headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("*"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Length, Content-Range, Accept-Ranges"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    const PAGE: &str = "https://site.example/watch/1";
    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// A fake video site that only serves requests coming "from its own page".
    async fn spawn_origin() -> Url {
        fn from_site(headers: &HeaderMap) -> bool {
            headers.get(header::REFERER).is_some_and(|v| v == "https://site.example/")
                && headers.get(header::ORIGIN).is_some_and(|v| v == "https://site.example")
        }
        async fn playlist(headers: HeaderMap) -> Response {
            if !from_site(&headers) {
                return empty(StatusCode::FORBIDDEN);
            }
            // Mislabelled on purpose.
            Response::builder()
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from("#EXTM3U\n#EXTINF:2.0,\nseg1.png?t=9\n"))
                .unwrap()
        }
        async fn segment(headers: HeaderMap) -> Response {
            if !from_site(&headers) || headers.get(header::COOKIE).is_none_or(|v| v != "session=1") {
                return empty(StatusCode::FORBIDDEN);
            }
            let mut packet = vec![0u8; 376];
            packet[0] = 0x47;
            packet[188] = 0x47;
            Response::builder().header(header::CONTENT_TYPE, "image/png").body(Body::from(packet)).unwrap()
        }
        async fn video(method: Method, headers: HeaderMap) -> Response {
            // Like many real origins, this one does not answer HEAD.
            if method != Method::GET {
                return empty(StatusCode::METHOD_NOT_ALLOWED);
            }
            match headers.get(header::RANGE) {
                Some(range) if range == "bytes=2-4" => Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, "video/mp4")
                    .header(header::CONTENT_RANGE, "bytes 2-4/10")
                    .body(Body::from("234"))
                    .unwrap(),
                _ => Response::builder()
                    .header(header::CONTENT_TYPE, "video/mp4")
                    .header(header::ACCEPT_RANGES, "bytes")
                    .body(Body::from("0123456789"))
                    .unwrap(),
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/live/index.m3u8", get(playlist))
            .route("/live/seg1.png", get(segment))
            .route("/video.mp4", any(video));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Url::parse(&format!("http://{address}/")).unwrap()
    }

    /// Headers a browser on the fake site's page would cause.
    fn site_context(origin: &Url) -> StreamContext {
        StreamContext {
            user_agent: Some("TestAgent/1.0".into()),
            referer: Some(PAGE.into()),
            cookies: Some((origin.host_str().unwrap().to_owned(), "session=1".into())),
        }
    }

    #[tokio::test]
    async fn relays_hls_with_site_headers_and_rewrites_the_playlist() {
        let origin = spawn_origin().await;
        let proxy = Proxy::start().await.unwrap();
        let stream = proxy.register(site_context(&origin), origin.join("live/index.m3u8").unwrap());
        let entry = proxy.relay_url(LOCALHOST, &stream, "stream.m3u8");
        assert_eq!(entry, format!("http://127.0.0.1:{}/{}/relay/{stream}/stream.m3u8", proxy.port, proxy.token));

        let response = reqwest::get(&entry).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()[header::CONTENT_TYPE], HLS_CONTENT_TYPE);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let playlist = response.text().await.unwrap();

        // The segment line now points back at the relay...
        let segment_url = playlist.lines().find(|line| !line.starts_with('#')).unwrap();
        assert!(segment_url.starts_with(&format!("http://127.0.0.1:{}/{}/fetch/{stream}/", proxy.port, proxy.token)));
        assert!(segment_url.ends_with("/seg1.png"));

        // ...and fetching it returns the origin's bytes, relabelled as MPEG-TS.
        let segment = reqwest::get(segment_url).await.unwrap();
        assert_eq!(segment.status(), 200);
        assert_eq!(segment.headers()[header::CONTENT_TYPE], "video/mp2t");
        let bytes = segment.bytes().await.unwrap();
        assert_eq!((bytes.len(), bytes[0]), (376, 0x47));
    }

    /// A fake live broadcast: the playlist advances every time it is fetched and
    /// ends on the third fetch. Segments contain their own name.
    async fn spawn_live_origin() -> Url {
        use std::sync::atomic::{AtomicUsize, Ordering};

        async fn master() -> &'static str {
            "#EXTM3U\n\
             #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360\nlow/index.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\nhigh/index.m3u8\n"
        }
        async fn segment(Path((quality, name)): Path<(String, String)>) -> String {
            format!("[{quality}/{name}]")
        }

        let fetches = Arc::new(AtomicUsize::new(0));
        let playlist = move || {
            let fetches = fetches.clone();
            async move {
                match fetches.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n\
                          #EXTINF:1,\ns10.ts\n#EXTINF:1,\ns11.ts\n#EXTINF:1,\ns12.ts\n#EXTINF:1,\ns13.ts\n"
                    }
                    // Nothing new yet.
                    1 => {
                        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:11\n\
                          #EXTINF:1,\ns11.ts\n#EXTINF:1,\ns12.ts\n#EXTINF:1,\ns13.ts\n"
                    }
                    _ => {
                        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:12\n\
                          #EXTINF:1,\ns12.ts\n#EXTINF:1,\ns13.ts\n#EXTINF:1,\ns14.ts\n#EXT-X-ENDLIST\n"
                    }
                }
            }
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/master.m3u8", get(master))
            .route("/high/index.m3u8", get(playlist))
            .route("/{quality}/{name}", get(segment));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Url::parse(&format!("http://{address}/")).unwrap()
    }

    #[tokio::test]
    async fn flattens_live_hls_into_one_continuous_stream() {
        let origin = spawn_live_origin().await;
        let proxy = Proxy::start().await.unwrap();
        let stream = proxy.register(StreamContext::default(), origin.join("master.m3u8").unwrap());
        let url = proxy.linear_url(LOCALHOST, &stream, "stream.ts");

        let response = reqwest::get(&url).await.unwrap();

        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mpeg");
        assert_eq!(response.headers()["transfermode.dlna.org"], "Streaming");
        // Best variant, starting three segments before the live edge, each new
        // segment exactly once, until the broadcast ends.
        assert_eq!(response.text().await.unwrap(), "[high/s11.ts][high/s12.ts][high/s13.ts][high/s14.ts]");
    }

    #[tokio::test]
    async fn repackages_fragmented_mp4_streams_as_a_transport_stream() {
        use crate::remux::tests::{fragment, init, nal_units};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                        #EXTINF:2,\n1.m4s\n#EXTINF:2,\n2.m4s\n#EXT-X-ENDLIST\n";
        let segment = |time: u64| fragment(1, time, 3000, &[&nal_units(&[&[0x65, 1, 2, 3]])]);
        let app = Router::new()
            .route("/index.m3u8", get(move || async move { ([(header::CONTENT_TYPE, HLS_CONTENT_TYPE)], playlist) }))
            .route("/init.mp4", get(|| async { init() }))
            .route("/1.m4s", get(move || async move { segment(0) }))
            .route("/2.m4s", get(move || async move { segment(3000) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let proxy = Proxy::start().await.unwrap();
        let target = Url::parse(&format!("http://{address}/index.m3u8")).unwrap();
        let stream = proxy.register(StreamContext::default(), target);
        let response = reqwest::get(proxy.linear_url(LOCALHOST, &stream, "stream.ts")).await.unwrap();

        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mpeg");
        let body = response.bytes().await.unwrap();
        // Per segment: the two tables twice (at the start and before the key frame) and the frame.
        assert_eq!(body.len(), 2 * 5 * 188);
        assert!(body.chunks(188).all(|packet| packet[0] == 0x47));
    }

    #[tokio::test]
    async fn linear_probes_do_not_look_like_empty_files() {
        let origin = spawn_live_origin().await;
        let proxy = Proxy::start().await.unwrap();
        let stream = proxy.register(StreamContext::default(), origin.join("master.m3u8").unwrap());
        let url = proxy.linear_url(LOCALHOST, &stream, "stream.ts");
        let client = reqwest::Client::new();

        // TVs send HEAD both before and after their first GET.
        for _ in 0..2 {
            let head = client.head(&url).send().await.unwrap();
            assert_eq!(head.status(), 200);
            assert_eq!(head.headers()[header::CONTENT_TYPE], "video/mpeg");
            assert_eq!(head.headers().get(header::CONTENT_LENGTH), None);
        }
        // Probing must not consume the broadcast: playback still starts at the live edge.
        let body = client.get(&url).send().await.unwrap().text().await.unwrap();
        assert!(body.starts_with("[high/s11.ts]"), "{body}");
    }

    #[tokio::test]
    async fn linear_streams_need_a_real_playlist() {
        let origin = spawn_origin().await;
        let proxy = Proxy::start().await.unwrap();
        let stream = proxy.register(site_context(&origin), origin.join("video.mp4").unwrap());
        let url = proxy.linear_url(LOCALHOST, &stream, "stream.ts");
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 502);
    }

    #[tokio::test]
    async fn relays_files_with_ranges_and_answers_head_itself() {
        let origin = spawn_origin().await;
        let proxy = Proxy::start().await.unwrap();
        let stream = proxy.register(site_context(&origin), origin.join("video.mp4").unwrap());
        let url = proxy.relay_url(LOCALHOST, &stream, "video.mp4");
        let client = reqwest::Client::new();

        let ranged = client.get(&url).header(header::RANGE, "bytes=2-4").send().await.unwrap();
        assert_eq!(ranged.status(), 206);
        assert_eq!(ranged.headers()[header::CONTENT_RANGE], "bytes 2-4/10");
        assert_eq!(ranged.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(ranged.text().await.unwrap(), "234");

        // The origin refuses HEAD; the TV still gets the file's size and type.
        let head = client.head(&url).send().await.unwrap();
        assert_eq!(head.status(), 200);
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "10");
        assert_eq!(head.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(head.headers()["contentfeatures.dlna.org"], DLNA_FILE_FEATURES);
    }

    #[tokio::test]
    async fn rejects_unknown_tokens_streams_and_targets() {
        let origin = spawn_origin().await;
        let proxy = Proxy::start().await.unwrap();
        let stream = proxy.register(site_context(&origin), origin.join("video.mp4").unwrap());
        let good = proxy.relay_url(LOCALHOST, &stream, "video.mp4");
        assert_eq!(reqwest::get(&good).await.unwrap().status(), 200);

        let wrong_token = good.replace(&proxy.token, "0000");
        assert_eq!(reqwest::get(&wrong_token).await.unwrap().status(), 404);

        let wrong_stream = good.replace(&stream, "0000");
        assert_eq!(reqwest::get(&wrong_stream).await.unwrap().status(), 404);

        let prefix = format!("http://127.0.0.1:{}/{}/fetch/{stream}", proxy.port, proxy.token);
        let not_http = fetch_url(&prefix, &Url::parse("file:///etc/hosts").unwrap());
        assert_eq!(reqwest::get(&not_http).await.unwrap().status(), 400);
    }

    #[tokio::test]
    async fn forgets_old_streams() {
        let proxy = Proxy::start().await.unwrap();
        let target = Url::parse("http://127.0.0.1:9/video.mp4").unwrap();
        let first = proxy.register(StreamContext::default(), target.clone());
        for _ in 0..MAX_STREAMS {
            proxy.register(StreamContext::default(), target.clone());
        }
        assert!(proxy.stream(&proxy.token, &first).is_none());
    }

    #[tokio::test]
    async fn passes_origin_errors_through() {
        let origin = spawn_origin().await;
        let proxy = Proxy::start().await.unwrap();
        // No referer registered: the fake site refuses.
        let stream = proxy.register(StreamContext::default(), origin.join("live/index.m3u8").unwrap());
        let url = proxy.relay_url(LOCALHOST, &stream, "stream.m3u8");
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 403);
    }
}
