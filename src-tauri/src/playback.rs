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
    task: JoinHandle<()>,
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
        Self { device_id, commands, task }
    }

    /// Returns `false` when the connection to the TV is already gone.
    pub fn send(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }

    pub fn is_alive(&self) -> bool {
        !self.task.is_finished()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}
