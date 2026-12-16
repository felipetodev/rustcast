//! Sites whose videos are better fetched another way than the one their player uses.
//!
//! X (Twitter) plays posts as HLS with the sound in a separate playlist, which
//! most TVs cannot play. Every video also exists as a plain MP4 file, listed by
//! the public endpoint that embedded posts use.

use std::{sync::OnceLock, time::Duration};

use serde_json::Value;
use url::Url;

use crate::browser::USER_AGENT;

/// A video attached to a post on X, as a plain MP4 file.
#[derive(Clone, Debug, PartialEq)]
pub struct PostVideo {
    pub url: Url,
    /// The "p" of its resolution (1080 for 1920x1080 and for 1080x1920).
    pub height: Option<u32>,
    /// URL prefix shared by every other version (HLS playlists) of this video.
    pub supersedes: Option<String>,
}

/// The post a page on X shows, if it shows one: `x.com/<user>/status/<id>`.
pub fn x_post_id(page: &Url) -> Option<String> {
    let host = page.host_str()?.trim_start_matches("www.").trim_start_matches("mobile.");
    if !matches!(host, "x.com" | "twitter.com") {
        return None;
    }
    let mut segments = page.path_segments()?.skip_while(|segment| *segment != "status");
    segments.next()?;
    let id = segments.next()?;
    (!id.is_empty() && id.len() <= 25 && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_owned())
}

/// Asks X for the videos attached to a post.
pub async fn x_post_videos(post_id: &str) -> Result<Vec<PostVideo>, String> {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    let http = HTTP.get_or_init(|| {
        reqwest::Client::builder().user_agent(USER_AGENT).timeout(Duration::from_secs(10)).build().unwrap_or_default()
    });
    // The endpoint wants a token but accepts any.
    let url = format!("https://cdn.syndication.twimg.com/tweet-result?id={post_id}&token=0");
    let response = http.get(url).send().await.map_err(|err| err.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let text = response.text().await.map_err(|err| err.to_string())?;
    let post: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    Ok(post_videos(&post))
}

/// Picks, for each video of a post, the best MP4 a TV can be expected to decode.
fn post_videos(post: &Value) -> Vec<PostVideo> {
    let media = post.get("mediaDetails").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    media.iter().filter_map(|media| best_mp4(media.get("video_info")?.get("variants")?.as_array()?)).collect()
}

fn best_mp4(variants: &[Value]) -> Option<PostVideo> {
    struct Candidate {
        url: Url,
        bitrate: u64,
        size: Option<(u32, u32)>,
    }
    let candidates: Vec<Candidate> = variants
        .iter()
        .filter(|variant| variant.get("content_type").and_then(Value::as_str) == Some("video/mp4"))
        .filter_map(|variant| {
            let url = Url::parse(variant.get("url")?.as_str()?).ok()?;
            let bitrate = variant.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
            let size = frame_size(&url);
            (url.scheme() == "https").then_some(Candidate { url, bitrate, size })
        })
        .collect();

    // Up to 1080p in either orientation; failing that, the lightest one.
    let fits = |candidate: &&Candidate| candidate.size.is_none_or(|(width, height)| width.max(height) <= 1920);
    let best = candidates
        .iter()
        .filter(fits)
        .max_by_key(|candidate| candidate.bitrate)
        .or_else(|| candidates.iter().min_by_key(|candidate| candidate.bitrate))?;

    let supersedes = best.url.as_str().split_once("/vid/").map(|(prefix, _)| format!("{prefix}/"));
    Some(PostVideo { url: best.url.clone(), height: best.size.map(|(width, height)| width.min(height)), supersedes })
}

/// The `1920x1080` of `.../vid/avc1/1920x1080/name.mp4`.
fn frame_size(url: &Url) -> Option<(u32, u32)> {
    url.path_segments()?.find_map(|segment| {
        let (width, height) = segment.split_once('x')?;
        Some((width.parse().ok()?, height.parse().ok()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_post_pages() {
        let post = |url: &str| x_post_id(&Url::parse(url).unwrap());
        assert_eq!(post("https://x.com/someone/status/2132525640993702398").as_deref(), Some("2132525640993702398"));
        assert_eq!(post("https://twitter.com/i/status/123/video/1?s=20").as_deref(), Some("123"));
        assert_eq!(post("https://mobile.x.com/someone/status/123").as_deref(), Some("123"));
        assert_eq!(post("https://x.com/someone"), None);
        assert_eq!(post("https://x.com/someone/status/not-a-number"), None);
        assert_eq!(post("https://example.com/someone/status/123"), None);
    }

    #[test]
    fn picks_the_best_mp4_of_each_video() {
        let post = serde_json::json!({
            "mediaDetails": [
                { "type": "photo" },
                { "video_info": { "variants": [
                    { "content_type": "application/x-mpegURL", "url": "https://video.twimg.com/amplify_video/42/pl/m.m3u8" },
                    { "content_type": "video/mp4", "bitrate": 2176000, "url": "https://video.twimg.com/amplify_video/42/vid/avc1/1280x720/b.mp4" },
                    { "content_type": "video/mp4", "bitrate": 10368000, "url": "https://video.twimg.com/amplify_video/42/vid/avc1/1920x1080/a.mp4?tag=21" },
                    { "content_type": "video/mp4", "bitrate": 25000000, "url": "https://video.twimg.com/amplify_video/42/vid/avc1/3840x2160/c.mp4" }
                ] } }
            ]
        });
        assert_eq!(
            post_videos(&post),
            [PostVideo {
                url: Url::parse("https://video.twimg.com/amplify_video/42/vid/avc1/1920x1080/a.mp4?tag=21").unwrap(),
                height: Some(1080),
                supersedes: Some("https://video.twimg.com/amplify_video/42/".into()),
            }]
        );
    }

    #[test]
    fn posts_without_video_have_none() {
        assert!(post_videos(&serde_json::json!({ "text": "hello" })).is_empty());
        assert!(post_videos(&serde_json::json!({ "mediaDetails": [{ "type": "photo" }] })).is_empty());
    }

    /// Asks X for a real post: `cargo test x_post -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn x_post_lookup() {
        let post = std::env::var("RUSTCAST_TEST_POST").unwrap_or_else(|_| "2132525640993702398".into());
        let videos = x_post_videos(&post).await.unwrap();
        println!("{videos:#?}");
        assert!(!videos.is_empty());
    }
}
