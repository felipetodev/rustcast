//! DLNA / UPnP AV control point, for smart TVs that do not speak Google Cast.
//!
//! Renderers are driven with SOAP calls to their AVTransport service (what to
//! play, transport controls) and RenderingControl service (volume).

use std::time::Duration;

use tokio::sync::mpsc;

use crate::{
    devices::Device,
    playback::{Command, MediaSpec, PlayerState, StatusReporter},
};

const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RENDERING_CONTROL: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How long the TV may sit idle after being told to play before giving up on it.
const START_TIMEOUT: Duration = Duration::from_secs(20);
const CANNOT_PLAY: &str = "El TV no pudo reproducir este video.";
/// Consecutive failed polls before the TV is considered gone.
const MAX_FAILED_POLLS: u32 = 5;

struct Renderer {
    http: reqwest::Client,
    av_transport: String,
    rendering_control: Option<String>,
}

impl Renderer {
    async fn transport(&self, action: &str, arguments: &[(&str, &str)]) -> Result<String, String> {
        soap(&self.http, &self.av_transport, AV_TRANSPORT, action, arguments).await
    }

    async fn rendering(&self, action: &str, arguments: &[(&str, &str)]) -> Result<String, String> {
        match &self.rendering_control {
            Some(url) => soap(&self.http, url, RENDERING_CONTROL, action, arguments).await,
            None => Err("volume control is not supported".into()),
        }
    }

    async fn load(&self, media: &MediaSpec) -> Result<(), String> {
        // Some TVs refuse a new URI while the previous one is still playing.
        let _ = self.transport("Stop", &[]).await;
        let metadata = didl_metadata(media);
        self.transport("SetAVTransportURI", &[("CurrentURI", &media.url), ("CurrentURIMetaData", &metadata)]).await?;
        self.transport("Play", &[("Speed", "1")]).await?;
        Ok(())
    }
}

/// Drives one DLNA renderer until the session is stopped or dropped.
pub async fn run(device: Device, mut commands: mpsc::UnboundedReceiver<Command>, mut status: StatusReporter) {
    let Some(endpoints) = device.dlna.clone() else {
        return status.fail("Dispositivo DLNA sin servicio de reproducción.");
    };
    let Ok(http) = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(8)).build() else {
        return status.fail("No se pudo iniciar la conexión con el TV.");
    };
    let renderer =
        Renderer { http, av_transport: endpoints.av_transport, rendering_control: endpoints.rendering_control };

    let mut poll = tokio::time::interval(POLL_INTERVAL);
    // Something was sent to the TV and its progress is being followed.
    let mut loaded = false;
    let mut loaded_at = tokio::time::Instant::now();
    // What the TV has done with it so far.
    let mut started_loading = false;
    let mut played = false;
    // Position to jump to once the TV starts playing (a reconnection resuming).
    let mut resume_at: Option<f64> = None;
    let mut failed_polls = 0;

    loop {
        tokio::select! {
            command = commands.recv() => {
                let result = match command {
                    None => return,
                    Some(Command::Load(media)) => {
                        status.loading(&media);
                        loaded = true;
                        loaded_at = tokio::time::Instant::now();
                        started_loading = false;
                        played = false;
                        resume_at = Some(media.start_at).filter(|position| *position > 0.0);
                        renderer.load(&media).await.map_err(|err| {
                            loaded = false;
                            eprintln!("[dlna] load failed: {err}");
                            CANNOT_PLAY.to_owned()
                        })
                    }
                    Some(Command::Play) => renderer.transport("Play", &[("Speed", "1")]).await.map(drop),
                    Some(Command::Pause) => renderer.transport("Pause", &[]).await.map(drop),
                    Some(Command::Seek(position)) => {
                        renderer.transport("Seek", &[("Unit", "REL_TIME"), ("Target", &format_time(position))]).await.map(drop)
                    }
                    Some(Command::SetVolume(level)) => {
                        let volume = ((level.clamp(0.0, 1.0) * 100.0).round() as u32).to_string();
                        renderer.rendering("SetVolume", &[("Channel", "Master"), ("DesiredVolume", &volume)]).await.map(drop)
                    }
                    Some(Command::SetMuted(muted)) => {
                        let muted = if muted { "1" } else { "0" };
                        renderer.rendering("SetMute", &[("Channel", "Master"), ("DesiredMute", muted)]).await.map(drop)
                    }
                    Some(Command::Stop) => {
                        let _ = renderer.transport("Stop", &[]).await;
                        status.update(|status| status.state = PlayerState::Stopped);
                        return;
                    }
                };
                if let Err(error) = result {
                    if loaded {
                        // A refused control (seek on a live stream, volume...) is not fatal.
                        eprintln!("[dlna] {error}");
                    } else {
                        status.fail(error);
                    }
                }
            }
            _ = poll.tick(), if loaded => {
                match renderer.transport("GetTransportInfo", &[]).await {
                    Ok(info) => {
                        failed_polls = 0;
                        let transport_state = xml_value(&info, "CurrentTransportState");
                        if crate::proxy::debug_enabled() {
                            eprintln!("[dlna] transport state: {transport_state:?}");
                        }
                        let state = match transport_state.as_deref().and_then(player_state) {
                            Some(PlayerState::Stopped) if played => {
                                // Finished, or stopped with the TV's remote.
                                loaded = false;
                                Some(PlayerState::Stopped)
                            }
                            Some(PlayerState::Stopped) if started_loading || loaded_at.elapsed() > START_TIMEOUT => {
                                // The TV tried and gave up, or never reacted.
                                loaded = false;
                                status.fail(CANNOT_PLAY);
                                continue;
                            }
                            // Not reacting yet: TVs take a moment, more so if they ask for permission.
                            Some(PlayerState::Stopped) => None,
                            Some(PlayerState::Buffering) => {
                                started_loading = true;
                                Some(PlayerState::Buffering)
                            }
                            Some(state) => {
                                played = true;
                                Some(state)
                            }
                            None => None,
                        };
                        if played {
                            if let Some(position) = resume_at.take() {
                                let target = format_time(position);
                                if let Err(err) = renderer.transport("Seek", &[("Unit", "REL_TIME"), ("Target", &target)]).await {
                                    eprintln!("[dlna] cannot resume at {target}: {err}");
                                }
                            }
                        }

                        let position = renderer.transport("GetPositionInfo", &[]).await.unwrap_or_default();
                        let volume = renderer.rendering("GetVolume", &[("Channel", "Master")]).await.ok();
                        status.update(|status| {
                            if let Some(state) = state {
                                status.state = state;
                            }
                            if let Some(seconds) = xml_value(&position, "RelTime").and_then(|t| parse_time(&t)) {
                                status.position = seconds;
                            }
                            if let Some(seconds) = xml_value(&position, "TrackDuration").and_then(|t| parse_time(&t)) {
                                status.duration = Some(seconds).filter(|seconds| *seconds > 0.0);
                            }
                            if let Some(level) = volume.and_then(|v| xml_value(&v, "CurrentVolume")).and_then(|v| v.parse::<f64>().ok()) {
                                status.volume = Some(level / 100.0);
                            }
                        });
                    }
                    Err(_) => {
                        failed_polls += 1;
                        if failed_polls >= MAX_FAILED_POLLS {
                            return status.fail("Se perdió la conexión con el TV.");
                        }
                    }
                }
            }
        }
    }
}

fn player_state(transport_state: &str) -> Option<PlayerState> {
    match transport_state {
        "PLAYING" => Some(PlayerState::Playing),
        "PAUSED_PLAYBACK" => Some(PlayerState::Paused),
        "TRANSITIONING" => Some(PlayerState::Buffering),
        "STOPPED" | "NO_MEDIA_PRESENT" => Some(PlayerState::Stopped),
        _ => None,
    }
}

async fn soap(
    http: &reqwest::Client,
    control_url: &str,
    service: &str,
    action: &str,
    arguments: &[(&str, &str)],
) -> Result<String, String> {
    let response = http
        .post(control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPACTION", format!("\"{service}#{action}\""))
        .body(soap_envelope(service, action, arguments))
        .send()
        .await
        .map_err(|err| format!("{action}: {err}"))?;
    let ok = response.status().is_success();
    let body = response.text().await.map_err(|err| format!("{action}: {err}"))?;
    if ok {
        Ok(body)
    } else {
        let reason = xml_value(&body, "errorDescription").or_else(|| xml_value(&body, "errorCode")).unwrap_or_default();
        Err(format!("{action} rejected by the TV: {reason}"))
    }
}

fn soap_envelope(service: &str, action: &str, arguments: &[(&str, &str)]) -> String {
    let arguments: String =
        arguments.iter().map(|(name, value)| format!("<{name}>{}</{name}>", xml_escape(value))).collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service}\"><InstanceID>0</InstanceID>{arguments}</u:{action}></s:Body>\
         </s:Envelope>"
    )
}

/// DIDL-Lite description of the stream; many TVs refuse to play without it.
fn didl_metadata(media: &MediaSpec) -> String {
    let protocol_info = if media.content_type.to_ascii_lowercase().contains("mpegurl") {
        "http-get:*:application/vnd.apple.mpegurl:*".to_owned()
    } else {
        // OP=01 advertises byte-range seeking, which a live stream cannot offer.
        let seek = if media.live { "00" } else { "01" };
        format!(
            "http-get:*:{}:DLNA.ORG_OP={seek};DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000",
            media.content_type
        )
    };
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\">\
         <dc:title>{}</dc:title>\
         <upnp:class>object.item.videoItem</upnp:class>\
         <res protocolInfo=\"{protocol_info}\">{}</res>\
         </item></DIDL-Lite>",
        xml_escape(&media.title),
        xml_escape(&media.url)
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// Text of the first element called `name`, ignoring namespaces.
fn xml_value(xml: &str, name: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    doc.descendants().find(|node| node.tag_name().name() == name)?.text().map(|text| text.trim().to_owned())
}

/// Parses UPnP durations such as `0:01:30` or `01:02:03.500`.
fn parse_time(text: &str) -> Option<f64> {
    let mut seconds = 0.0;
    let mut parts = 0;
    for part in text.split(':') {
        seconds = seconds * 60.0 + part.trim().parse::<f64>().ok()?;
        parts += 1;
    }
    (parts == 3).then_some(seconds)
}

fn format_time(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_upnp_times() {
        assert_eq!(parse_time("0:01:30"), Some(90.0));
        assert_eq!(parse_time("01:02:03.500"), Some(3723.5));
        assert_eq!(parse_time("NOT_IMPLEMENTED"), None);
        assert_eq!(format_time(3723.9), "01:02:03");
        assert_eq!(format_time(-5.0), "00:00:00");
    }

    #[test]
    fn builds_soap_envelopes_with_escaped_arguments() {
        let envelope = soap_envelope(AV_TRANSPORT, "SetAVTransportURI", &[("CurrentURI", "http://tv/a?x=1&y=<2>")]);
        assert!(envelope.contains("<u:SetAVTransportURI xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">"));
        assert!(envelope.contains("<InstanceID>0</InstanceID><CurrentURI>http://tv/a?x=1&amp;y=&lt;2&gt;</CurrentURI>"));
        // The result must itself be well-formed XML.
        assert_eq!(xml_value(&envelope, "CurrentURI").as_deref(), Some("http://tv/a?x=1&y=<2>"));
    }

    #[test]
    fn reads_values_from_soap_responses() {
        let response = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
            <u:GetTransportInfoResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
              <CurrentTransportState>PAUSED_PLAYBACK</CurrentTransportState>
            </u:GetTransportInfoResponse></s:Body></s:Envelope>"#;
        let state = xml_value(response, "CurrentTransportState").unwrap();
        assert_eq!(player_state(&state), Some(PlayerState::Paused));
    }

    #[test]
    fn describes_streams_in_didl_metadata() {
        let media = MediaSpec {
            url: "http://192.168.1.2:4000/t/c/x/stream.m3u8".into(),
            content_type: "application/x-mpegURL".into(),
            title: "Rock & Roll".into(),
            live: true,
            hls_fmp4: false,
            start_at: 0.0,
        };
        let metadata = didl_metadata(&media);
        assert_eq!(xml_value(&metadata, "title").as_deref(), Some("Rock & Roll"));
        assert_eq!(xml_value(&metadata, "res").as_deref(), Some(media.url.as_str()));
        assert!(metadata.contains("http-get:*:application/vnd.apple.mpegurl:*"));
    }
}
