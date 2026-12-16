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
    pub variants: Vec<Variant>,
    /// Playlists of the alternative renditions (audio tracks, subtitles) of a
    /// master playlist. They are parts of the same video, not videos.
    pub renditions: Vec<Url>,
    /// Audio groups whose sound comes in a playlist of its own.
    pub separate_audio_groups: Vec<String>,
    /// Tallest video resolution announced by a master playlist.
    pub max_height: Option<u32>,
    /// A media playlist without an end marker is a live stream.
    pub live: bool,
    /// Segments are fragmented MP4 rather than MPEG-TS.
    pub fmp4: bool,
}

/// One quality level of a master playlist.
#[derive(Clone, Debug, PartialEq)]
pub struct Variant {
    pub url: Url,
    pub bandwidth: u64,
    pub height: Option<u32>,
    /// Audio group this variant plays along with, if any.
    pub audio_group: Option<String>,
}

impl PlaylistInfo {
    /// The best variant a TV can be expected to decode: the highest bitrate up
    /// to 1080p, or the smallest one above that when nothing else exists.
    pub fn best_variant(&self) -> Option<&Variant> {
        let fits = |variant: &&Variant| variant.height.is_none_or(|height| height <= 1080);
        self.variants
            .iter()
            .filter(fits)
            .max_by_key(|variant| variant.bandwidth)
            .or_else(|| self.variants.iter().min_by_key(|variant| variant.bandwidth))
    }

    /// Whether the best variant carries only the picture, with its sound in a
    /// separate playlist that a player has to fetch and play alongside.
    pub fn has_separate_audio(&self) -> bool {
        self.best_variant()
            .and_then(|variant| variant.audio_group.as_ref())
            .is_some_and(|group| self.separate_audio_groups.contains(group))
    }
}

pub fn looks_like_playlist(text: &str) -> bool {
    text.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U")
}

pub fn inspect_playlist(body: &str, base: &Url) -> PlaylistInfo {
    let mut info = PlaylistInfo::default();
    let mut ended = false;
    let mut pending_variant: Option<(u64, Option<u32>, Option<String>)> = None;

    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            info.is_master = true;
            let height = resolution_height(attributes);
            info.max_height = info.max_height.max(height);
            pending_variant = Some((bandwidth(attributes), height, quoted_attribute(attributes, "AUDIO")));
        } else if let Some(attributes) = line.strip_prefix("#EXT-X-MEDIA:") {
            let Some(url) = quoted_attribute(attributes, "URI").and_then(|uri| base.join(&uri).ok()) else {
                continue;
            };
            info.renditions.push(url);
            if attributes.contains("TYPE=AUDIO") {
                info.separate_audio_groups.extend(quoted_attribute(attributes, "GROUP-ID"));
            }
        } else if line.starts_with("#EXT-X-MAP:") {
            info.fmp4 = true;
        } else if line.starts_with("#EXT-X-ENDLIST") {
            ended = true;
        } else if !line.starts_with('#') {
            if let Some((bandwidth, height, audio_group)) = pending_variant.take() {
                info.variants.extend(base.join(line).ok().map(|url| Variant { url, bandwidth, height, audio_group }));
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

/// Value of a quoted attribute (`NAME="value"`) of a tag.
fn quoted_attribute(attributes: &str, name: &str) -> Option<String> {
    let marker = format!("{name}=\"");
    let mut search = attributes;
    loop {
        let start = search.find(&marker)?;
        // `URI=` must not match inside another name such as `FOO-URI=`.
        let at_boundary = start == 0 || search[..start].ends_with(',');
        let value = &search[start + marker.len()..];
        if at_boundary {
            return value.split('"').next().map(str::to_owned);
        }
        search = value;
    }
}

fn bandwidth(attributes: &str) -> u64 {
    // `AVERAGE-BANDWIDTH` also ends in `BANDWIDTH=`, so require a boundary before it.
    attributes
        .split(',')
        .find_map(|attribute| attribute.trim().strip_prefix("BANDWIDTH="))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

/// A media playlist: the actual list of segments to download.
#[derive(Debug, Default, PartialEq)]
pub struct MediaPlaylist {
    /// Sequence number of the first segment listed.
    pub media_sequence: u64,
    /// Longest segment duration, in seconds; also how often live playlists refresh.
    pub target_duration: f64,
    pub segments: Vec<Url>,
    /// Initialization section of fragmented-MP4 streams (the latest one listed).
    pub init: Option<Url>,
    /// Every initialization section listed, with the index of the first
    /// segment it applies to: spliced-in content (adverts) brings its own.
    pub inits: Vec<(usize, Url)>,
    /// No more segments will be added.
    pub ended: bool,
    /// Segments are encrypted and cannot simply be concatenated.
    pub encrypted: bool,
    /// For each segment, whether it is an advert stitched into the broadcast
    /// (Twitch marks them) rather than the broadcast itself.
    pub adverts: Vec<bool>,
    /// When the advert break under way ends, in seconds since the Unix epoch.
    pub adverts_end: Option<f64>,
}

impl MediaPlaylist {
    /// The initialization section the segment at `index` needs, if it needs one.
    pub fn init_for(&self, index: usize) -> Option<&Url> {
        self.inits.iter().rev().find(|(first, _)| *first <= index).map(|(_, url)| url)
    }
}

pub fn parse_media_playlist(body: &str, base: &Url) -> MediaPlaylist {
    let mut playlist = MediaPlaylist { target_duration: 4.0, ..Default::default() };
    // Twitch titles every segment with where it comes from: "live" or the advertiser.
    let marks_adverts = body.contains(STITCHED_ADVERT);
    let mut pending_advert = false;
    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            let title = value.split_once(',').map_or("", |(_, title)| title.trim());
            pending_advert = marks_adverts && !title.is_empty() && title != "live";
        } else if let Some(attributes) =
            line.strip_prefix("#EXT-X-DATERANGE:").filter(|line| line.contains(STITCHED_ADVERT))
        {
            let start = quoted_attribute(attributes, "START-DATE").and_then(|date| unix_time(&date));
            let duration = attribute(attributes, "DURATION").and_then(|duration| duration.parse::<f64>().ok());
            if let (Some(start), Some(duration)) = (start, duration) {
                playlist.adverts_end = Some(playlist.adverts_end.unwrap_or(0.0).max(start + duration));
            }
        } else if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            playlist.media_sequence = value.trim().parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            playlist.target_duration = value.trim().parse().unwrap_or(4.0);
        } else if let Some(attributes) = line.strip_prefix("#EXT-X-MAP:") {
            let uri = attributes.split("URI=\"").nth(1).and_then(|rest| rest.split('"').next());
            playlist.init = uri.and_then(|uri| base.join(uri).ok());
            playlist.inits.extend(playlist.init.clone().map(|init| (playlist.segments.len(), init)));
        } else if let Some(attributes) = line.strip_prefix("#EXT-X-KEY:") {
            playlist.encrypted = !attributes.contains("METHOD=NONE");
        } else if line.starts_with("#EXT-X-ENDLIST") {
            playlist.ended = true;
        } else if !line.starts_with('#') {
            if let Ok(segment) = base.join(line) {
                playlist.segments.push(segment);
                playlist.adverts.push(std::mem::take(&mut pending_advert));
            }
        }
    }
    playlist
}

/// How Twitch labels the date range of an advert it stitched into a broadcast.
const STITCHED_ADVERT: &str = "CLASS=\"twitch-stitched-ad\"";

/// Value of an unquoted attribute (`NAME=value`) of a tag.
fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    attributes.split(',').find_map(|attribute| attribute.trim().strip_prefix(name)?.strip_prefix('='))
}

/// Seconds since the Unix epoch of a UTC date such as `2026-12-16T18:44:08.203Z`.
fn unix_time(date: &str) -> Option<f64> {
    let (day, time) = date.strip_suffix('Z')?.split_once('T')?;
    let mut day = day.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (day.next()??, day.next()??, day.next()??);
    let mut time = time.split(':').map(|part| part.parse::<f64>().ok());
    let (hours, minutes, seconds) = (time.next()??, time.next()??, time.next()??);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days since 1970-01-01, counting years from March so leap days come last.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days as f64 * 86_400.0 + hours * 3600.0 + minutes * 60.0 + seconds)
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
            info.variants,
            [
                Variant {
                    url: base.join("1080/index.m3u8").unwrap(),
                    bandwidth: 6_000_000,
                    height: Some(1080),
                    audio_group: None
                },
                Variant {
                    url: base.join("720/index.m3u8").unwrap(),
                    bandwidth: 3_000_000,
                    height: Some(720),
                    audio_group: None
                },
            ]
        );
    }

    #[test]
    fn notices_sound_delivered_in_a_playlist_of_its_own() {
        let base = Url::parse("https://video.example/pl/master.m3u8").unwrap();
        let separate = inspect_playlist(
            "#EXTM3U\n\
             #EXT-X-MEDIA:NAME=\"Audio\",TYPE=AUDIO,GROUP-ID=\"audio-128000\",AUTOSELECT=YES,URI=\"/pl/mp4a/128000/a.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=5842902,RESOLUTION=1920x1080,CODECS=\"mp4a.40.2,avc1.640032\",AUDIO=\"audio-128000\"\n\
             /pl/avc1/1920x1080/v.m3u8\n",
            &base,
        );
        assert!(separate.has_separate_audio());
        assert_eq!(separate.renditions, [Url::parse("https://video.example/pl/mp4a/128000/a.m3u8").unwrap()]);

        // A rendition without a playlist of its own is inside the variant's segments.
        let muxed = inspect_playlist(
            "#EXTM3U\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"English\",DEFAULT=YES\n\
             #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,AUDIO=\"aac\"\n\
             720.m3u8\n",
            &base,
        );
        assert!(!muxed.has_separate_audio());
        assert!(muxed.renditions.is_empty());
    }

    #[test]
    fn picks_the_best_variant_a_tv_can_play() {
        let base = Url::parse("https://cdn.example.com/master.m3u8").unwrap();
        let master = |lines: &str| inspect_playlist(&format!("#EXTM3U\n{lines}"), &base);

        // Highest bitrate wins, but 4K is skipped when 1080p exists.
        let info = master(
            "#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1,BANDWIDTH=20000000,RESOLUTION=3840x2160\n4k.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080\n1080.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=160000,CODECS=\"mp4a.40.2\"\naudio.m3u8\n",
        );
        assert_eq!(info.best_variant().unwrap().url.path(), "/1080.m3u8");

        // Only 4K on offer: better than nothing.
        let info = master("#EXT-X-STREAM-INF:BANDWIDTH=20000000,RESOLUTION=3840x2160\n4k.m3u8\n");
        assert_eq!(info.best_variant().unwrap().url.path(), "/4k.m3u8");

        assert!(master("").best_variant().is_none());
    }

    #[test]
    fn parses_media_playlists() {
        let base = Url::parse("https://cdn.example.com/live/index.m3u8").unwrap();
        let playlist = parse_media_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:120\n\
             #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:6.0,\nseg120.m4s\n#EXTINF:6.0,\nseg121.m4s\n",
            &base,
        );
        assert_eq!(playlist.media_sequence, 120);
        assert_eq!(playlist.target_duration, 6.0);
        assert_eq!(playlist.init, Some(base.join("init.mp4").unwrap()));
        assert_eq!(playlist.init_for(1), Some(&base.join("init.mp4").unwrap()));
        assert_eq!(playlist.segments, [base.join("seg120.m4s").unwrap(), base.join("seg121.m4s").unwrap()]);
        assert!(!playlist.ended && !playlist.encrypted);

        let vod = parse_media_playlist(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n",
            &base,
        );
        assert!(vod.ended && vod.encrypted);
        assert_eq!(vod.init_for(0), None);

        // Spliced-in content has an initialization section of its own.
        let spliced = parse_media_playlist(
            "#EXTM3U\n#EXT-X-MAP:URI=\"show.mp4\"\n#EXTINF:2,\n1.m4s\n\
             #EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"advert.mp4\"\n#EXTINF:2,\n2.m4s\n#EXTINF:2,\n3.m4s\n",
            &base,
        );
        let inits: Vec<&str> = (0..3).map(|index| spliced.init_for(index).unwrap().path()).collect();
        assert_eq!(inits, ["/live/show.mp4", "/live/advert.mp4", "/live/advert.mp4"]);
    }

    #[test]
    fn spots_the_adverts_twitch_stitches_into_a_broadcast() {
        let base = Url::parse("https://cdn.example.com/live/index.m3u8").unwrap();
        let playlist = parse_media_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
             #EXT-X-DATERANGE:ID=\"stitched-ad-1\",CLASS=\"twitch-stitched-ad\",START-DATE=\"2026-12-16T18:44:08.203Z\",DURATION=30.235,X-TV-TWITCH-AD-POD-LENGTH=\"1\"\n\
             #EXTINF:2.000,Amazon|2474283100495.0\nad1.ts\n#EXTINF:2.000,Amazon|2474283100495.0\nad2.ts\n\
             #EXT-X-DISCONTINUITY\n#EXTINF:2.000,live\nlive1.ts\n",
            &base,
        );
        assert_eq!(playlist.adverts, [true, true, false]);
        // 2026-12-16T18:44:08.203Z, plus the 30.235 seconds the break lasts.
        assert_eq!(playlist.adverts_end, Some(1_797_446_648.203 + 30.235));

        // Titles mean nothing in a playlist that does not announce adverts.
        let plain = parse_media_playlist("#EXTM3U\n#EXTINF:2.000,Episode 1\na.ts\n", &base);
        assert_eq!(plain.adverts, [false]);
        assert_eq!(plain.adverts_end, None);
    }

    #[test]
    fn reads_utc_dates() {
        assert_eq!(unix_time("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(unix_time("2000-02-29T12:00:00.5Z"), Some(951_825_600.5));
        assert_eq!(unix_time("2026-12-16T18:44:08Z"), Some(1_797_446_648.0));
        assert_eq!(unix_time("yesterday"), None);
    }

    #[test]
    fn tells_live_from_on_demand_and_ts_from_fmp4() {
        let base = Url::parse("https://cdn.example.com/index.m3u8").unwrap();

        let live_ts = inspect_playlist("#EXTM3U\n#EXTINF:2,\nseg1.ts\n", &base);
        assert!(live_ts.live && !live_ts.fmp4 && !live_ts.is_master);

        let vod_fmp4 =
            inspect_playlist("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nseg1.m4s\n#EXT-X-ENDLIST\n", &base);
        assert!(!vod_fmp4.live && vod_fmp4.fmp4);
    }

    #[test]
    fn recognises_playlists_by_content() {
        assert!(looks_like_playlist("\u{feff}#EXTM3U\n"));
        assert!(!looks_like_playlist("<html>"));
    }
}
