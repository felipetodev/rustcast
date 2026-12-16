//! Minimal HLS playlist handling: just enough to relay a stream and describe it.

use url::Url;

/// Rewrites every URL in a playlist (variants, segments, keys, init sections)
/// through `map`, resolving relative ones against `base` first.
pub fn rewrite_playlist(body: &str, base: &Url, map: &dyn Fn(&Url) -> String) -> String {
    let resolve = |reference: &str| {
        base.join(reference).ok().filter(|url| matches!(url.scheme(), "http" | "https")).map(|url| map(&url))
    };

    let mut out = String::with_capacity(body.len() * 2);
    for line in body.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            out.push_str(&rewrite_uri_attributes(line, &resolve));
        } else if !line.is_empty() {
            out.push_str(&resolve(line).unwrap_or_else(|| line.to_owned()));
        }
        out.push('\n');
    }
    out
}

/// Rewrites `URI="..."` attributes inside a tag line (EXT-X-KEY, EXT-X-MAP, EXT-X-MEDIA...).
fn rewrite_uri_attributes(line: &str, resolve: &dyn Fn(&str) -> Option<String>) -> String {
    const MARKER: &str = "URI=\"";
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find(MARKER) {
        let value_start = start + MARKER.len();
        let Some(value_len) = rest[value_start..].find('"') else { break };
        let value = &rest[value_start..value_start + value_len];
        out.push_str(&rest[..value_start]);
        out.push_str(&resolve(value).unwrap_or_else(|| value.to_owned()));
        rest = &rest[value_start + value_len..];
    }
    out.push_str(rest);
    out
}

/// What a playlist says about its stream.
#[derive(Debug, Default, PartialEq)]
pub struct PlaylistInfo {
    /// A master playlist lists quality variants instead of media segments.
    pub is_master: bool,
    /// Variant playlists referenced by a master playlist.
    pub variants: Vec<Url>,
    /// Tallest video resolution announced by a master playlist.
    pub max_height: Option<u32>,
    /// A media playlist without an end marker is a live stream.
    pub live: bool,
    /// Segments are fragmented MP4 rather than MPEG-TS.
    pub fmp4: bool,
}

pub fn looks_like_playlist(text: &str) -> bool {
    text.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U")
}

pub fn inspect_playlist(body: &str, base: &Url) -> PlaylistInfo {
    let mut info = PlaylistInfo::default();
    let mut ended = false;
    let mut expect_variant = false;

    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            info.is_master = true;
            expect_variant = true;
            if let Some(height) = resolution_height(attributes) {
                info.max_height = info.max_height.max(Some(height));
            }
        } else if line.starts_with("#EXT-X-MAP:") {
            info.fmp4 = true;
        } else if line.starts_with("#EXT-X-ENDLIST") {
            ended = true;
        } else if !line.starts_with('#') {
            if expect_variant {
                info.variants.extend(base.join(line).ok());
                expect_variant = false;
            } else {
                let path = line.split(['?', '#']).next().unwrap_or(line).to_ascii_lowercase();
                if path.ends_with(".m4s") || path.ends_with(".mp4") || path.ends_with(".cmfv") {
                    info.fmp4 = true;
                }
            }
        }
    }

    info.live = !info.is_master && !ended;
    info
}

fn resolution_height(attributes: &str) -> Option<u32> {
    let value = attributes.split("RESOLUTION=").nth(1)?;
    let value = value.split(',').next()?;
    value.split(['x', 'X']).nth(1)?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tagged(url: &Url) -> String {
        format!("proxy<{url}>")
    }

    #[test]
    fn rewrites_segments_and_uri_attributes() {
        let base = Url::parse("https://cdn.example.com/live/chan/index.m3u8?token=abc").unwrap();
        let playlist = "#EXTM3U\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x01\n\
            #EXT-X-MAP:URI=\"/init.mp4\"\n\
            #EXTINF:2.0,\n\
            seg1.ts?x=1\n\
            #EXTINF:2.0,\n\
            https://other.example.net/seg2.ts\n";

        let rewritten = rewrite_playlist(playlist, &base, &tagged);

        assert_eq!(
            rewritten,
            "#EXTM3U\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"proxy<https://cdn.example.com/live/chan/key.bin>\",IV=0x01\n\
             #EXT-X-MAP:URI=\"proxy<https://cdn.example.com/init.mp4>\"\n\
             #EXTINF:2.0,\n\
             proxy<https://cdn.example.com/live/chan/seg1.ts?x=1>\n\
             #EXTINF:2.0,\n\
             proxy<https://other.example.net/seg2.ts>\n"
        );
    }

    #[test]
    fn leaves_non_http_uris_alone() {
        let base = Url::parse("https://cdn.example.com/a.m3u8").unwrap();
        let playlist = "#EXTM3U\n#EXT-X-SESSION-DATA:DATA-ID=\"x\",URI=\"data:text/plain,hi\"\n";
        assert_eq!(rewrite_playlist(playlist, &base, &tagged), playlist);
    }

    #[test]
    fn inspects_master_playlist() {
        let base = Url::parse("https://cdn.example.com/master.m3u8").unwrap();
        let playlist = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"avc1\"\n\
            1080/index.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720\n\
            720/index.m3u8\n";

        let info = inspect_playlist(playlist, &base);

        assert!(info.is_master);
        assert!(!info.live);
        assert_eq!(info.max_height, Some(1080));
        assert_eq!(
            info.variants.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://cdn.example.com/1080/index.m3u8", "https://cdn.example.com/720/index.m3u8"]
        );
    }

    #[test]
    fn tells_live_from_on_demand_and_ts_from_fmp4() {
        let base = Url::parse("https://cdn.example.com/index.m3u8").unwrap();

        let live_ts = inspect_playlist("#EXTM3U\n#EXTINF:2,\nseg1.ts\n", &base);
        assert!(live_ts.live && !live_ts.fmp4 && !live_ts.is_master);

        let vod_fmp4 = inspect_playlist("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nseg1.m4s\n#EXT-X-ENDLIST\n", &base);
        assert!(!vod_fmp4.live && vod_fmp4.fmp4);
    }

    #[test]
    fn recognises_playlists_by_content() {
        assert!(looks_like_playlist("\u{feff}#EXTM3U\n"));
        assert!(!looks_like_playlist("<html>"));
    }
}
