//! Videos found on the page being browsed.

use std::{collections::HashSet, sync::Mutex};

use serde::Serialize;
use url::Url;

use crate::{
    hls,
    proxy::{Proxy, StreamContext},
};

const MAX_ITEMS: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    /// HLS playlist (`.m3u8`): what most live streams use.
    Hls,
    /// MPEG-DASH manifest (`.mpd`).
    Dash,
    /// A plain video file.
    File,
}

impl MediaKind {
    /// Recognises a video by its response type or, failing that, its extension.
    pub fn of(url: &Url, content_type: Option<&str>) -> Option<Self> {
        let content_type = content_type.unwrap_or_default().to_ascii_lowercase();
        if content_type.contains("mpegurl") {
            return Some(Self::Hls);
        }
        if content_type.contains("dash+xml") {
            return Some(Self::Dash);
        }
        let path = url.path().to_ascii_lowercase();
        let extension = path.rsplit_once('.').map(|(_, extension)| extension).unwrap_or_default();
        match extension {
            "m3u8" => Some(Self::Hls),
            "mpd" => Some(Self::Dash),
            "mp4" | "m4v" | "webm" | "mov" | "mkv" => Some(Self::File),
            _ if ["video/mp4", "video/webm", "video/quicktime", "video/x-matroska"]
                .iter()
                .any(|known| content_type.starts_with(known)) =>
            {
                Some(Self::File)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DetectedMedia {
    pub id: String,
    pub url: String,
    pub kind: MediaKind,
    /// Title of the page it was found on.
    pub title: String,
    /// Site it was found on.
    pub site: String,
    /// What is known about the stream ("1080p", live or not) once it has been inspected.
    pub height: Option<u32>,
    pub live: Option<bool>,
    /// Identifies "the stream of this page" for sites where the URL is renewed
    /// periodically, so a fresh one replaces the old one instead of piling up.
    #[serde(skip)]
    pub key: Option<String>,
    #[serde(skip)]
    pub context: StreamContext,
}

/// What inspecting an HLS stream revealed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HlsProbe {
    pub live: bool,
    pub fmp4: bool,
    pub encrypted: bool,
    pub height: Option<u32>,
    /// The sound comes in a playlist of its own, separate from the picture.
    pub separate_audio: bool,
    /// Quality variants and audio tracks of a master playlist; they are parts
    /// of the same video.
    pub variants: Vec<String>,
}

/// Downloads a playlist (and, for a master playlist, its best variant) to learn
/// what kind of stream it is. Fails when the stream cannot be fetched at all.
pub async fn probe_hls(proxy: &Proxy, context: &StreamContext, url: &Url) -> Result<HlsProbe, String> {
    let (text, final_url) = proxy.fetch_playlist(context, url).await?;
    let info = hls::inspect_playlist(&text, &final_url);
    let mut probe = HlsProbe {
        height: info.max_height,
        separate_audio: info.has_separate_audio(),
        variants: info
            .variants
            .iter()
            .map(|variant| &variant.url)
            .chain(&info.renditions)
            .map(Url::to_string)
            .collect(),
        ..Default::default()
    };

    let (media_text, media_url) = match info.best_variant() {
        Some(variant) => proxy.fetch_playlist(context, &variant.url).await?,
        None if info.is_master => return Err("master playlist without variants".into()),
        None => (text, final_url),
    };
    let media_info = hls::inspect_playlist(&media_text, &media_url);
    let playlist = hls::parse_media_playlist(&media_text, &media_url);
    probe.live = media_info.live;
    probe.fmp4 = media_info.fmp4 || playlist.init.is_some();
    probe.encrypted = playlist.encrypted;
    Ok(probe)
}

#[derive(Default)]
struct Library {
    /// Page the items were found on; a different page starts a new list.
    page: String,
    /// Newest first.
    items: Vec<DetectedMedia>,
    /// URLs known to be duplicates (variants of a listed stream) or dead.
    ignored: HashSet<String>,
    /// URL prefixes of streams for which a better version is already listed.
    superseded: Vec<String>,
    /// Site lookups already started for this page.
    claimed: HashSet<String>,
}

/// The list of videos offered for casting.
#[derive(Default)]
pub struct MediaLibrary {
    library: Mutex<Library>,
}

impl MediaLibrary {
    /// Declares which page is being browsed. Moving to another page empties the
    /// list; returns `true` when that happened.
    pub fn set_page(&self, page: &str) -> bool {
        let page = page.split('#').next().unwrap_or(page);
        let mut library = self.library.lock().unwrap();
        if library.page == page {
            return false;
        }
        let had_items = !library.items.is_empty();
        *library = Library { page: page.to_owned(), ..Default::default() };
        had_items
    }

    /// Empties the list. Returns `true` when there was something in it.
    pub fn clear(&self) -> bool {
        let mut library = self.library.lock().unwrap();
        let had_items = !library.items.is_empty();
        library.items.clear();
        library.ignored.clear();
        library.superseded.clear();
        library.claimed.clear();
        had_items
    }

    /// The page the list belongs to.
    pub fn page(&self) -> String {
        self.library.lock().unwrap().page.clone()
    }

    /// Marks a one-off task for the current page as taken. Returns `false`
    /// when it already was, so the task runs once per page.
    pub fn claim(&self, task: &str) -> bool {
        self.library.lock().unwrap().claimed.insert(task.to_owned())
    }

    /// Adds a video unless it is already known. Returns `true` when the list changed.
    pub fn add(&self, media: DetectedMedia) -> bool {
        let mut library = self.library.lock().unwrap();
        if library.ignored.contains(&media.url)
            || library.superseded.iter().any(|prefix| media.url.starts_with(prefix))
            || library.items.iter().any(|item| item.url == media.url)
        {
            return false;
        }
        if media.key.is_some() {
            library.items.retain(|item| item.key != media.key);
        }
        library.items.insert(0, media);
        library.items.truncate(MAX_ITEMS);
        true
    }

    /// Lists a video that replaces every other version of it: streams whose
    /// URL starts with `supersedes` are dropped and no longer accepted.
    pub fn add_preferred(&self, media: DetectedMedia, supersedes: Option<String>) {
        let mut library = self.library.lock().unwrap();
        library.items.retain(|item| {
            item.url != media.url
                && (media.key.is_none() || item.key != media.key)
                && !supersedes.as_ref().is_some_and(|prefix| item.url.starts_with(prefix))
        });
        library.superseded.extend(supersedes);
        library.items.insert(0, media);
        library.items.truncate(MAX_ITEMS);
    }

    pub fn get(&self, id: &str) -> Option<DetectedMedia> {
        self.library.lock().unwrap().items.iter().find(|item| item.id == id).cloned()
    }

    /// The version of a video currently on offer: the same entry, or the one
    /// that renewed it (streams whose address expires are replaced over time).
    pub fn current_version(&self, media: &DetectedMedia) -> Option<DetectedMedia> {
        let library = self.library.lock().unwrap();
        let renewed = |item: &&DetectedMedia| media.key.is_some() && item.key == media.key;
        library.items.iter().find(renewed).or_else(|| library.items.iter().find(|item| item.id == media.id)).cloned()
    }

    pub fn list(&self) -> Vec<DetectedMedia> {
        self.library.lock().unwrap().items.clone()
    }

    /// Records what inspecting a stream revealed. Its quality variants stop
    /// being listed separately.
    pub fn describe(&self, id: &str, probe: &HlsProbe) {
        let mut library = self.library.lock().unwrap();
        let library = &mut *library;
        library.ignored.extend(probe.variants.iter().cloned());
        library.items.retain(|item| item.id == id || !library.ignored.contains(&item.url));
        if let Some(item) = library.items.iter_mut().find(|item| item.id == id) {
            item.height = probe.height;
            item.live = Some(probe.live);
        }
    }

    /// Gives the listed videos the title of their page, which is often known
    /// only after they were found: streams are spotted before the page has a
    /// title, and single-page sites keep the previous page's title for a while.
    /// Returns `true` when any of them changed.
    pub fn retitle(&self, title: &str) -> bool {
        if title.is_empty() {
            return false;
        }
        let mut library = self.library.lock().unwrap();
        let mut changed = false;
        for item in library.items.iter_mut().filter(|item| item.title != title) {
            item.title = title.to_owned();
            changed = true;
        }
        changed
    }

    /// Drops a stream that turned out not to be playable.
    pub fn discard(&self, id: &str) {
        let mut library = self.library.lock().unwrap();
        if let Some(index) = library.items.iter().position(|item| item.id == id) {
            let item = library.items.remove(index);
            library.ignored.insert(item.url);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(url: &str) -> DetectedMedia {
        DetectedMedia {
            id: format!("id:{url}"),
            url: url.to_owned(),
            kind: MediaKind::Hls,
            title: "Page".into(),
            site: "example.com".into(),
            height: None,
            live: None,
            key: None,
            context: StreamContext::default(),
        }
    }

    #[test]
    fn recognises_videos_by_type_or_extension() {
        let kind = |url: &str, content_type: Option<&str>| MediaKind::of(&Url::parse(url).unwrap(), content_type);

        assert_eq!(kind("https://a.com/live/index.m3u8?token=1", None), Some(MediaKind::Hls));
        assert_eq!(kind("https://a.com/play?id=1", Some("application/vnd.apple.mpegURL")), Some(MediaKind::Hls));
        assert_eq!(kind("https://a.com/manifest.mpd", None), Some(MediaKind::Dash));
        assert_eq!(kind("https://a.com/movie.MP4", None), Some(MediaKind::File));
        assert_eq!(kind("https://a.com/download", Some("video/mp4")), Some(MediaKind::File));
        // Stream segments and everything else are not videos to offer.
        assert_eq!(kind("https://a.com/seg1.ts", Some("video/mp2t")), None);
        assert_eq!(kind("https://a.com/app.js", Some("text/javascript")), None);
    }

    #[test]
    fn lists_each_video_once_newest_first() {
        let library = MediaLibrary::default();
        assert!(library.add(media("https://a.com/1.m3u8")));
        assert!(library.add(media("https://a.com/2.m3u8")));
        assert!(!library.add(media("https://a.com/1.m3u8")));

        let urls: Vec<String> = library.list().into_iter().map(|item| item.url).collect();
        assert_eq!(urls, ["https://a.com/2.m3u8", "https://a.com/1.m3u8"]);
    }

    #[test]
    fn folds_quality_variants_into_their_master_playlist() {
        let library = MediaLibrary::default();
        library.add(media("https://a.com/720.m3u8"));
        library.add(media("https://a.com/master.m3u8"));
        let probe = HlsProbe {
            live: true,
            height: Some(1080),
            variants: vec!["https://a.com/720.m3u8".into(), "https://a.com/1080.m3u8".into()],
            ..Default::default()
        };

        library.describe("id:https://a.com/master.m3u8", &probe);

        let items = library.list();
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].height, items[0].live), (Some(1080), Some(true)));
        // A variant seen later is not listed either.
        assert!(!library.add(media("https://a.com/1080.m3u8")));
    }

    #[test]
    fn a_preferred_version_replaces_the_other_versions_of_a_video() {
        let library = MediaLibrary::default();
        library.add(media("https://video.example/clip/42/pl/master.m3u8"));
        library.add(media("https://video.example/clip/7/pl/master.m3u8"));

        let prefix = "https://video.example/clip/42/".to_owned();
        library.add_preferred(media("https://video.example/clip/42/vid/1080.mp4"), Some(prefix));
        assert!(!library.add(media("https://video.example/clip/42/pl/audio.m3u8")));

        let urls: Vec<String> = library.list().into_iter().map(|item| item.url).collect();
        assert_eq!(urls, ["https://video.example/clip/42/vid/1080.mp4", "https://video.example/clip/7/pl/master.m3u8"]);
    }

    #[test]
    fn page_tasks_are_claimed_once_per_page() {
        let library = MediaLibrary::default();
        library.set_page("https://a.com/one");
        assert!(library.claim("lookup"));
        assert!(!library.claim("lookup"));
        library.set_page("https://a.com/two");
        assert!(library.claim("lookup"));
    }

    #[test]
    fn renewed_urls_replace_the_stream_they_renew() {
        let library = MediaLibrary::default();
        let keyed = |url: &str| DetectedMedia { key: Some("twitch:somebody".into()), ..media(url) };
        library.add(keyed("https://a.com/live.m3u8?token=old"));
        library.add(media("https://a.com/other.m3u8"));
        library.add(keyed("https://a.com/live.m3u8?token=new"));

        let urls: Vec<String> = library.list().into_iter().map(|item| item.url).collect();
        assert_eq!(urls, ["https://a.com/live.m3u8?token=new", "https://a.com/other.m3u8"]);
    }

    #[test]
    fn finds_the_version_of_a_video_currently_on_offer() {
        let library = MediaLibrary::default();
        let keyed = |url: &str| DetectedMedia { key: Some("twitch:somebody".into()), ..media(url) };
        let old = keyed("https://a.com/live.m3u8?token=old");
        library.add(old.clone());
        library.add(keyed("https://a.com/live.m3u8?token=new"));
        assert_eq!(library.current_version(&old).unwrap().url, "https://a.com/live.m3u8?token=new");

        let plain = media("https://a.com/video.mp4");
        library.add(plain.clone());
        assert_eq!(library.current_version(&plain).unwrap().url, plain.url);
        assert!(library.current_version(&media("https://a.com/gone.mp4")).is_none());
    }

    #[test]
    fn a_new_page_starts_a_new_list() {
        let library = MediaLibrary::default();
        library.set_page("https://a.com/watch/1");
        library.add(media("https://a.com/1.m3u8"));

        // Same page (only the fragment changed): the list stays.
        assert!(!library.set_page("https://a.com/watch/1#comments"));
        assert_eq!(library.list().len(), 1);

        assert!(library.set_page("https://a.com/watch/2"));
        assert!(library.list().is_empty());
    }

    #[test]
    fn videos_follow_the_title_of_their_page() {
        let library = MediaLibrary::default();
        library.add(DetectedMedia { title: String::new(), ..media("https://a.com/early.m3u8") });
        library.add(DetectedMedia { title: "Previous channel".into(), ..media("https://a.com/late.m3u8") });

        assert!(library.retitle("Final en vivo"));

        let titles: Vec<String> = library.list().into_iter().map(|item| item.title).collect();
        assert_eq!(titles, ["Final en vivo", "Final en vivo"]);
        // Nothing left to rename, and a page without a title renames nothing.
        assert!(!library.retitle("Final en vivo"));
        assert!(!library.retitle(""));
    }

    #[test]
    fn discarded_streams_do_not_come_back() {
        let library = MediaLibrary::default();
        library.add(media("https://a.com/dead.m3u8"));
        library.discard("id:https://a.com/dead.m3u8");
        assert!(library.list().is_empty());
        assert!(!library.add(media("https://a.com/dead.m3u8")));
    }
}
