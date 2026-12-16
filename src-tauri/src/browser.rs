//! The embedded browser: a second webview, stacked on top of the app's own
//! interface, where sites are opened and watched for video streams.

use serde::Serialize;
use tauri::{
    webview::{PageLoadEvent, WebviewBuilder},
    LogicalPosition, LogicalSize, Rect, Runtime, Webview, WebviewUrl, Window,
};
use url::Url;

pub const LABEL: &str = "browser";

/// WKWebView's default user agent lacks the Safari version, which makes many
/// sites treat it as an unsupported in-app browser.
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
                              (KHTML, like Gecko) Version/18.5 Safari/605.1.15";

const BLANK: &str = "about:blank";

/// What the address bar shows.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PageState {
    /// A site is open (as opposed to the home screen).
    pub open: bool,
    pub url: String,
    pub title: String,
    pub loading: bool,
}

pub enum BrowserEvent {
    /// A page started loading.
    Loading(Url),
    /// The page finished loading.
    Loaded(Url),
    Title(String),
}

/// Adds the (initially hidden) browser to `window`. `on_event` is told about
/// page loads and title changes.
pub fn create<R: Runtime>(
    window: &Window<R>,
    on_event: impl Fn(BrowserEvent) + Send + Sync + Clone + 'static,
) -> tauri::Result<Webview<R>> {
    let on_title = on_event.clone();
    let builder = WebviewBuilder::new(LABEL, WebviewUrl::External(BLANK.parse().expect("valid URL")))
        .user_agent(USER_AGENT)
        .initialization_script_for_all_frames(include_str!("inject.js"))
        // Pages may only take the browser to other web pages, never to app or
        // system URL schemes. Pop-up windows are refused by default.
        .on_navigation(|url| matches!(url.scheme(), "http" | "https" | "about" | "blob" | "data"))
        .on_page_load(move |_webview, payload| {
            let url = payload.url().clone();
            if url.as_str() == BLANK {
                return;
            }
            on_event(match payload.event() {
                PageLoadEvent::Started => BrowserEvent::Loading(url),
                PageLoadEvent::Finished => BrowserEvent::Loaded(url),
            });
        })
        .on_document_title_changed(move |_webview, title| on_title(BrowserEvent::Title(title)));

    let webview = window.add_child(builder, LogicalPosition::new(0.0, 0.0), LogicalSize::new(100.0, 100.0))?;
    webview.hide()?;
    Ok(webview)
}

/// Places the browser over the area the interface reserves for it.
pub fn set_bounds<R: Runtime>(webview: &Webview<R>, x: f64, y: f64, width: f64, height: f64) -> tauri::Result<()> {
    webview.set_bounds(Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(width.max(1.0), height.max(1.0)).into(),
    })
}

/// Leaves the current site (stopping whatever it was playing) and hides the browser.
pub fn close<R: Runtime>(webview: &Webview<R>) -> tauri::Result<()> {
    webview.hide()?;
    webview.navigate(BLANK.parse().expect("valid URL"))
}

/// Asks the page, and every frame in it, to stop playing video locally.
pub fn pause_playback<R: Runtime>(webview: &Webview<R>) {
    let _ = webview.eval("window.postMessage({ __rustcastPause: true }, '*')");
}

/// Turns what was typed in the address bar into a URL: an address is opened as
/// is, anything else becomes a web search.
pub fn resolve_input(input: &str) -> Option<Url> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if let Ok(url) = Url::parse(input) {
        if matches!(url.scheme(), "http" | "https") && url.host().is_some() {
            return Some(url);
        }
    }

    let host = input.split(['/', '?', '#']).next().unwrap_or(input);
    let host_name = host.rsplit_once(':').map_or(host, |(name, _port)| name);
    let looks_like_address = !input.contains(char::is_whitespace)
        && (host_name == "localhost"
            || (host_name.contains('.') && !host_name.starts_with('.') && !host_name.ends_with('.')));
    if looks_like_address {
        // Local devices rarely speak HTTPS.
        let local = host_name == "localhost" || host_name.parse::<std::net::Ipv4Addr>().is_ok();
        let scheme = if local { "http" } else { "https" };
        if let Ok(url) = Url::parse(&format!("{scheme}://{input}")) {
            return Some(url);
        }
    }

    let mut search = Url::parse("https://duckduckgo.com/").expect("valid URL");
    search.query_pairs_mut().append_pair("q", input);
    Some(search)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(input: &str) -> String {
        resolve_input(input).map(String::from).unwrap_or_default()
    }

    #[test]
    fn opens_addresses_as_typed() {
        assert_eq!(resolved("https://kick.com/alguien"), "https://kick.com/alguien");
        assert_eq!(resolved("  twitch.tv/alguien "), "https://twitch.tv/alguien");
        assert_eq!(resolved("www.example.com"), "https://www.example.com/");
    }

    #[test]
    fn uses_plain_http_for_local_addresses() {
        assert_eq!(resolved("localhost:3000/tv"), "http://localhost:3000/tv");
        assert_eq!(resolved("192.168.0.8:9197/dmr"), "http://192.168.0.8:9197/dmr");
    }

    #[test]
    fn searches_for_anything_else() {
        assert_eq!(resolved("futbol en vivo"), "https://duckduckgo.com/?q=futbol+en+vivo");
        assert_eq!(resolved("twitch"), "https://duckduckgo.com/?q=twitch");
        // Not something a browser should open.
        assert_eq!(resolved("file:///etc/passwd"), "https://duckduckgo.com/?q=file%3A%2F%2F%2Fetc%2Fpasswd");
        assert_eq!(resolved("   "), "");
    }
}
