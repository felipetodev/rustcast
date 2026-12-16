//! Local HTTP relay between the TV and the site hosting the video.
//!
//! TVs fetch streams themselves, but most sites only serve them to requests that
//! look like they come from their own page (Referer, Origin, cookies) and rarely
//! send the CORS headers a Chromecast insists on. The TV is therefore pointed at
//! this relay, which fetches each playlist and segment on its behalf with the
//! right headers and rewrites playlists so follow-up requests come back here.
//!
//! URLs look like `http://<lan-ip>:<port>/<token>/<context>/<base64 target>/<name>`.
//! The random token keeps other machines on the network from using the relay.

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::Duration,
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
use url::Url;

use crate::hls;

const MAX_CONTEXTS: usize = 8;
const MAX_PLAYLIST_BYTES: usize = 8 * 1024 * 1024;
const HLS_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";

/// How the origin expects to be asked for a stream.
#[derive(Clone, Debug, Default)]
pub struct StreamContext {
    pub user_agent: Option<String>,
    /// Page (or frame) the video was playing in.
    pub referer: Option<String>,
    /// `(host, Cookie header)` captured from the browser, only sent to that host.
    pub cookies: Option<(String, String)>,
}

#[derive(Default)]
struct Contexts {
    by_id: HashMap<String, Arc<StreamContext>>,
    order: VecDeque<String>,
}

pub struct Proxy {
    port: u16,
    token: String,
    http: reqwest::Client,
    contexts: Mutex<Contexts>,
}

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
            contexts: Mutex::default(),
        });

        let app = Router::new().route("/{token}/{context}/{target}/{name}", any(relay)).with_state(proxy.clone());
        tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                eprintln!("[proxy] server stopped: {err}");
            }
        });
        Ok(proxy)
    }

    /// Registers the headers to use for a stream and returns its context id.
    /// Only the most recent contexts are kept.
    pub fn register(&self, context: StreamContext) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut contexts = self.contexts.lock().unwrap();
        contexts.by_id.insert(id.clone(), Arc::new(context));
        contexts.order.push_back(id.clone());
        while contexts.order.len() > MAX_CONTEXTS {
            if let Some(old) = contexts.order.pop_front() {
                contexts.by_id.remove(&old);
            }
        }
        id
    }

    /// URL a device on the network can use to fetch `target` through the relay.
    /// `local_ip` must be this machine's address as seen by that device.
    pub fn url_for(&self, local_ip: IpAddr, context_id: &str, target: &Url, name: &str) -> String {
        let authority = std::net::SocketAddr::new(local_ip, self.port);
        relay_url(&format!("http://{authority}/{}/{context_id}", self.token), target, Some(name))
    }

    /// Builds a request to the origin the way the site's own player would.
    pub fn request(&self, context: &StreamContext, method: Method, url: &Url) -> reqwest::RequestBuilder {
        let mut request = self.http.request(method, url.clone()).header(header::ACCEPT, "*/*");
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

    fn context(&self, id: &str) -> Option<Arc<StreamContext>> {
        self.contexts.lock().unwrap().by_id.get(id).cloned()
    }
}

/// This machine's address on the network that reaches `device`.
pub fn local_ip_towards(device: IpAddr) -> std::io::Result<IpAddr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // Connecting a UDP socket sends nothing; it only selects the route.
    socket.connect((device, 9))?;
    Ok(socket.local_addr()?.ip())
}

fn relay_url(prefix: &str, target: &Url, name: Option<&str>) -> String {
    let fallback = target.path_segments().and_then(|mut segments| segments.next_back()).unwrap_or_default();
    let name: String = name
        .unwrap_or(fallback)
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

async fn relay(
    State(proxy): State<Arc<Proxy>>,
    Path((token, context_id, target, _name)): Path<(String, String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if method == Method::OPTIONS {
        return with_cors(empty(StatusCode::NO_CONTENT));
    }
    if method != Method::GET && method != Method::HEAD {
        return empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    if token != proxy.token {
        return empty(StatusCode::NOT_FOUND);
    }
    let Some(context) = proxy.context(&context_id) else { return empty(StatusCode::NOT_FOUND) };
    let Some(target) = decode_target(&target) else { return empty(StatusCode::BAD_REQUEST) };

    let mut request = proxy.request(&context, method.clone(), &target);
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
    let mut response = Response::builder().status(status);
    for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES] {
        if let Some(value) = upstream.headers().get(&name) {
            response = response.header(name, value);
        }
    }
    if method == Method::HEAD || !status.is_success() {
        let body = if method == Method::HEAD { Body::empty() } else { Body::from_stream(upstream.bytes_stream()) };
        return with_cors(response.body(body).unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY)));
    }

    let content_type =
        upstream.headers().get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    let mut stream = upstream.bytes_stream();
    // Peek at the first bytes: sites often mislabel playlists and segments.
    let first = match stream.next().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(err)) => {
            eprintln!("[proxy] {target}: {err}");
            return with_cors(empty(StatusCode::BAD_GATEWAY));
        }
        None => Bytes::new(),
    };

    let is_playlist = content_type.contains("mpegurl") || hls::looks_like_playlist(&String::from_utf8_lossy(&first));
    if is_playlist {
        let mut body = first.to_vec();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else { return with_cors(empty(StatusCode::BAD_GATEWAY)) };
            body.extend_from_slice(&chunk);
            if body.len() > MAX_PLAYLIST_BYTES {
                return with_cors(empty(StatusCode::BAD_GATEWAY));
            }
        }
        // Send follow-up requests back to whatever address the TV used to reach us.
        let host = headers.get(header::HOST).and_then(|host| host.to_str().ok()).unwrap_or("localhost");
        let prefix = format!("http://{host}/{}/{context_id}", proxy.token);
        let rewritten =
            hls::rewrite_playlist(&String::from_utf8_lossy(&body), &final_url, &|url| relay_url(&prefix, url, None));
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

    let body = Body::from_stream(futures_util::stream::iter([Ok(first)]).chain(stream));
    with_cors(response.body(body).unwrap_or_else(|_| empty(StatusCode::BAD_GATEWAY)))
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
        async fn video(headers: HeaderMap) -> Response {
            match headers.get(header::RANGE) {
                Some(range) if range == "bytes=2-4" => Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, "video/mp4")
                    .header(header::CONTENT_RANGE, "bytes 2-4/10")
                    .body(Body::from("234"))
                    .unwrap(),
                _ => Response::builder().header(header::CONTENT_TYPE, "video/mp4").body(Body::from("0123456789")).unwrap(),
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/live/index.m3u8", get(playlist))
            .route("/live/seg1.png", get(segment))
            .route("/video.mp4", get(video));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Url::parse(&format!("http://{address}/")).unwrap()
    }

    async fn spawn_proxy(origin: &Url) -> (Arc<Proxy>, String) {
        let proxy = Proxy::start().await.unwrap();
        let context = proxy.register(StreamContext {
            user_agent: Some("TestAgent/1.0".into()),
            referer: Some(PAGE.into()),
            cookies: Some((origin.host_str().unwrap().to_owned(), "session=1".into())),
        });
        (proxy, context)
    }

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    #[tokio::test]
    async fn relays_hls_with_site_headers_and_rewrites_the_playlist() {
        let origin = spawn_origin().await;
        let (proxy, context) = spawn_proxy(&origin).await;
        let entry = proxy.url_for(LOCALHOST, &context, &origin.join("live/index.m3u8").unwrap(), "stream.m3u8");
        assert!(entry.ends_with("/stream.m3u8"));

        let response = reqwest::get(&entry).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()[header::CONTENT_TYPE], HLS_CONTENT_TYPE);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let playlist = response.text().await.unwrap();

        // The segment line now points back at the relay...
        let segment_url = playlist.lines().find(|line| !line.starts_with('#')).unwrap();
        assert!(segment_url.starts_with(&format!("http://127.0.0.1:{}/{}/{context}/", proxy.port, proxy.token)));
        assert!(segment_url.ends_with("/seg1.png"));

        // ...and fetching it returns the origin's bytes, relabelled as MPEG-TS.
        let segment = reqwest::get(segment_url).await.unwrap();
        assert_eq!(segment.status(), 200);
        assert_eq!(segment.headers()[header::CONTENT_TYPE], "video/mp2t");
        let bytes = segment.bytes().await.unwrap();
        assert_eq!((bytes.len(), bytes[0]), (376, 0x47));
    }

    #[tokio::test]
    async fn forwards_range_requests() {
        let origin = spawn_origin().await;
        let (proxy, context) = spawn_proxy(&origin).await;
        let url = proxy.url_for(LOCALHOST, &context, &origin.join("video.mp4").unwrap(), "video.mp4");

        let response = reqwest::Client::new().get(&url).header(header::RANGE, "bytes=2-4").send().await.unwrap();

        assert_eq!(response.status(), 206);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-4/10");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(response.text().await.unwrap(), "234");
    }

    #[tokio::test]
    async fn rejects_unknown_tokens_contexts_and_targets() {
        let origin = spawn_origin().await;
        let (proxy, context) = spawn_proxy(&origin).await;
        let target = origin.join("video.mp4").unwrap();
        let good = proxy.url_for(LOCALHOST, &context, &target, "video.mp4");

        let wrong_token = good.replace(&proxy.token, "0000");
        assert_eq!(reqwest::get(&wrong_token).await.unwrap().status(), 404);

        let wrong_context = good.replace(&context, "0000");
        assert_eq!(reqwest::get(&wrong_context).await.unwrap().status(), 404);

        let not_http = relay_url(
            &format!("http://127.0.0.1:{}/{}/{context}", proxy.port, proxy.token),
            &Url::parse("file:///etc/hosts").unwrap(),
            Some("x"),
        );
        assert_eq!(reqwest::get(&not_http).await.unwrap().status(), 400);
    }

    #[tokio::test]
    async fn passes_origin_errors_through() {
        let origin = spawn_origin().await;
        let proxy = Proxy::start().await.unwrap();
        // No referer registered: the fake site refuses.
        let context = proxy.register(StreamContext::default());
        let url = proxy.url_for(LOCALHOST, &context, &origin.join("live/index.m3u8").unwrap(), "stream.m3u8");
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 403);
    }
}
