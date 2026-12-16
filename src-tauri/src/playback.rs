//! What is playing on the TV, independent of the protocol used to reach it.

use std::sync::Arc;

use serde::Serialize;
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    cast,
    devices::{Device, DeviceKind},
    dlna,
};

/// A stream the TV is asked to play.
#[derive(Clone, Debug)]
pub struct MediaSpec {
    /// URL the TV will fetch (normally a relay URL on this machine).
    pub url: String,
    pub content_type: String,
    pub title: String,
    pub live: bool,
    /// HLS with fragmented-MP4 segments instead of MPEG-TS.
    pub hls_fmp4: bool,
    /// Where to start playing, in seconds; 0 is the beginning.
    pub start_at: f64,
}

pub enum Command {
    Load(MediaSpec),
    Play,
    Pause,
    Stop,
    /// Position in seconds.
    Seek(f64),
    /// Level between 0 and 1.
    SetVolume(f64),
    SetMuted(bool),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayerState {
    #[default]
    Connecting,
    Buffering,
    Playing,
    Paused,
    /// Nothing is playing any more; see `error` for the reason when it failed.
    Stopped,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PlaybackStatus {
    pub device_id: String,
    pub device_name: String,
    pub title: String,
    pub state: PlayerState,
    pub live: bool,
    /// Seconds.
    pub position: f64,
    pub duration: Option<f64>,
    pub volume: Option<f64>,
    pub muted: bool,
    pub error: Option<String>,
}

pub type StatusSink = Arc<dyn Fn(&PlaybackStatus) + Send + Sync>;

/// Holds the current status and publishes it whenever it changes.
pub struct StatusReporter {
    status: PlaybackStatus,
    sink: StatusSink,
}

impl StatusReporter {
    fn new(device: &Device, sink: StatusSink) -> Self {
        let status =
            PlaybackStatus { device_id: device.id.clone(), device_name: device.name.clone(), ..Default::default() };
        sink(&status);
        Self { status, sink }
    }

    pub fn update(&mut self, change: impl FnOnce(&mut PlaybackStatus)) {
        let before = self.status.clone();
        change(&mut self.status);
        if self.status != before {
            (self.sink)(&self.status);
        }
    }

    /// Marks playback as over because of `error`.
    pub fn fail(&mut self, error: impl Into<String>) {
        let error = error.into();
        self.update(|status| {
            status.state = PlayerState::Stopped;
            status.error = Some(error);
        });
    }

    /// A new stream is about to start.
    pub fn loading(&mut self, media: &MediaSpec) {
        self.update(|status| {
            status.title = media.title.clone();
            status.live = media.live;
            status.state = PlayerState::Buffering;
            status.position = 0.0;
            status.duration = None;
            status.error = None;
        });
    }
}

/// A connection to one TV. Dropping it disconnects.
pub struct Session {
    pub device_id: String,
    commands: mpsc::UnboundedSender<Command>,
    /// `None` once the session has been told to stop and left to finish by itself.
    task: Option<JoinHandle<()>>,
}

impl Session {
    pub fn start(device: Device, sink: StatusSink) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let reporter = StatusReporter::new(&device, sink);
        let device_id = device.id.clone();
        let task = match device.kind {
            DeviceKind::Chromecast => tokio::spawn(cast::run(device, receiver, reporter)),
            DeviceKind::Dlna => tokio::spawn(dlna::run(device, receiver, reporter)),
        };
        Self { device_id, commands, task: Some(task) }
    }

    /// Stops playback on the TV and ends the session.
    pub fn stop(mut self) {
        let _ = self.commands.send(Command::Stop);
        // Let the session deliver the command and close the connection itself
        // rather than being cut off when this handle is dropped.
        self.task.take();
    }

    /// Returns `false` when the connection to the TV is already gone.
    pub fn send(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }

    pub fn is_alive(&self) -> bool {
        self.task.as_ref().is_some_and(|task| !task.is_finished())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use url::Url;

    use super::*;
    use crate::{
        devices::DeviceRegistry,
        discovery::Discovery,
        proxy::{local_ip_towards, Proxy, StreamContext},
    };

    /// Plays a stream on a real TV for a few seconds, then stops it:
    ///
    /// `cargo test play_on_tv -- --ignored --nocapture`
    ///
    /// `RUSTCAST_TEST_URL` overrides the stream (HLS or a video file) and
    /// `RUSTCAST_TEST_DEVICE` picks a TV by (part of) its name.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn play_on_tv() {
        let url = std::env::var("RUSTCAST_TEST_URL")
            .unwrap_or_else(|_| "https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8".into());
        let url = Url::parse(&url).unwrap();
        let wanted = std::env::var("RUSTCAST_TEST_DEVICE").unwrap_or_default().to_lowercase();
        let seconds: u64 = std::env::var("RUSTCAST_TEST_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(20);

        let registry = Arc::new(DeviceRegistry::default());
        let _discovery = Discovery::start(registry.clone(), Arc::new(|| {}));
        tokio::time::sleep(Duration::from_secs(5)).await;
        let device = registry
            .list()
            .into_iter()
            .find(|device| device.name.to_lowercase().contains(&wanted))
            .expect("no matching TV found on the network");
        println!("TV: {} ({:?}) at {}", device.name, device.kind, device.ip);

        let proxy = Proxy::start().await.unwrap();
        let is_hls = url.path().ends_with(".m3u8");
        let stream = proxy.register(StreamContext::default(), url);
        let local_ip = local_ip_towards(device.ip).unwrap();
        let (url, content_type, live) = match (is_hls, device.kind) {
            (true, DeviceKind::Dlna) => (proxy.linear_url(local_ip, &stream, "stream.ts"), "video/mpeg", true),
            (true, DeviceKind::Chromecast) => {
                (proxy.relay_url(local_ip, &stream, "stream.m3u8"), "application/x-mpegURL", false)
            }
            (false, _) => (proxy.relay_url(local_ip, &stream, "video.mp4"), "video/mp4", false),
        };
        let media = MediaSpec {
            url,
            content_type: content_type.into(),
            title: "RustCast test".into(),
            live,
            hls_fmp4: false,
            start_at: 0.0,
        };
        println!("TV fetches: {}", media.url);

        let session = Session::start(
            device,
            Arc::new(|status| {
                println!(
                    "  {:?} position={:.0}s duration={:?} volume={:?} error={:?}",
                    status.state, status.position, status.duration, status.volume, status.error
                )
            }),
        );
        session.send(Command::Load(media));
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        session.stop();
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
