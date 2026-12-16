//! Google Cast (Chromecast, Google TV, Android TV) sender.
//!
//! The Cast v2 protocol is a TLS socket on port 8009 carrying length-prefixed
//! protobuf envelopes whose payloads are JSON messages, grouped by namespace.
//! Playback uses Google's stock "Default Media Receiver" app on the TV.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use prost::Message;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
    sync::mpsc,
};
use tokio_rustls::{
    client::TlsStream,
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::CryptoProvider,
        pki_types::{CertificateDer, ServerName, UnixTime},
        DigitallySignedStruct, SignatureScheme,
    },
    TlsConnector,
};

use crate::{
    devices::Device,
    playback::{Command, MediaSpec, PlayerState, StatusReporter},
};

const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";

const SENDER_ID: &str = "sender-0";
const PLATFORM_ID: &str = "receiver-0";
const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const SILENCE_LIMIT: Duration = Duration::from_secs(20);
const MAX_FRAME_BYTES: u32 = 1024 * 1024;

const LOST_CONNECTION: &str = "Se perdió la conexión con el TV.";
const CANNOT_PLAY: &str = "El TV no pudo reproducir este video.";

/// Envelope from Google's `cast_channel.proto` (proto2, hence the `required` fields).
#[derive(Clone, PartialEq, prost::Message)]
struct CastMessage {
    #[prost(int32, required, tag = "1")]
    protocol_version: i32,
    #[prost(string, required, tag = "2")]
    source_id: String,
    #[prost(string, required, tag = "3")]
    destination_id: String,
    #[prost(string, required, tag = "4")]
    namespace: String,
    /// 0 = string payload, 1 = binary payload.
    #[prost(int32, required, tag = "5")]
    payload_type: i32,
    #[prost(string, optional, tag = "6")]
    payload_utf8: Option<String>,
    #[prost(bytes = "vec", optional, tag = "7")]
    payload_binary: Option<Vec<u8>>,
}

fn encode_frame(namespace: &str, destination: &str, payload: &Value) -> Vec<u8> {
    let message = CastMessage {
        protocol_version: 0,
        source_id: SENDER_ID.to_owned(),
        destination_id: destination.to_owned(),
        namespace: namespace.to_owned(),
        payload_type: 0,
        payload_utf8: Some(payload.to_string()),
        payload_binary: None,
    };
    let body = message.encode_to_vec();
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend(body);
    frame
}

struct Incoming {
    namespace: String,
    source: String,
    payload: Value,
}

/// The receiver app able to play our media, as reported by the TV.
#[derive(Clone, Debug, PartialEq)]
struct ReceiverApp {
    transport_id: String,
    session_id: String,
}

#[derive(Debug, Default, PartialEq)]
struct ReceiverState {
    volume: Option<f64>,
    muted: bool,
    app: Option<ReceiverApp>,
}

fn parse_receiver_status(payload: &Value) -> ReceiverState {
    let status = &payload["status"];
    let app = status["applications"].as_array().and_then(|apps| {
        apps.iter().find(|app| app["appId"] == DEFAULT_MEDIA_RECEIVER).and_then(|app| {
            Some(ReceiverApp {
                transport_id: app["transportId"].as_str()?.to_owned(),
                session_id: app["sessionId"].as_str()?.to_owned(),
            })
        })
    });
    ReceiverState {
        volume: status["volume"]["level"].as_f64(),
        muted: status["volume"]["muted"].as_bool().unwrap_or(false),
        app,
    }
}

#[derive(Debug, PartialEq)]
struct MediaState {
    session_id: i64,
    player_state: String,
    idle_reason: Option<String>,
    position: f64,
    duration: Option<f64>,
}

fn parse_media_status(payload: &Value) -> Option<MediaState> {
    let status = payload["status"].as_array()?.first()?;
    Some(MediaState {
        session_id: status["mediaSessionId"].as_i64()?,
        player_state: status["playerState"].as_str().unwrap_or_default().to_owned(),
        idle_reason: status["idleReason"].as_str().map(str::to_owned),
        position: status["currentTime"].as_f64().unwrap_or(0.0),
        duration: status["media"]["duration"].as_f64().filter(|duration| duration.is_finite() && *duration > 0.0),
    })
}

fn load_request(media: &MediaSpec, session_id: &str, request_id: i64) -> Value {
    let mut info = json!({
        "contentId": media.url,
        "contentUrl": media.url,
        "contentType": media.content_type,
        "streamType": if media.live { "LIVE" } else { "BUFFERED" },
        "metadata": { "metadataType": 0, "title": media.title },
    });
    if media.hls_fmp4 {
        info["hlsSegmentFormat"] = json!("fmp4");
        info["hlsVideoSegmentFormat"] = json!("fmp4");
    }
    json!({
        "type": "LOAD",
        "requestId": request_id,
        "sessionId": session_id,
        "media": info,
        "autoplay": true,
        "currentTime": media.start_at,
    })
}

/// Cast devices present a self-signed certificate, so there is no chain to
/// validate; like other Cast senders we accept it and only check that the
/// handshake signature is well-formed. The connection never leaves the LAN.
#[derive(Debug)]
struct AcceptDeviceCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptDeviceCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

async fn connect(device: &Device) -> std::io::Result<TlsStream<TcpStream>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptDeviceCertificate(provider)))
        .with_no_client_auth();
    let tcp = TcpStream::connect((device.ip, device.port)).await?;
    tcp.set_nodelay(true)?;
    TlsConnector::from(Arc::new(config)).connect(ServerName::IpAddress(device.ip.into()), tcp).await
}

async fn read_messages(mut reader: ReadHalf<TlsStream<TcpStream>>, incoming: mpsc::UnboundedSender<Incoming>) {
    while let Ok(length) = reader.read_u32().await {
        if length > MAX_FRAME_BYTES {
            break;
        }
        let mut frame = vec![0u8; length as usize];
        if reader.read_exact(&mut frame).await.is_err() {
            break;
        }
        let Ok(message) = CastMessage::decode(frame.as_slice()) else { continue };
        let Some(payload) = message.payload_utf8.and_then(|text| serde_json::from_str(&text).ok()) else { continue };
        if incoming.send(Incoming { namespace: message.namespace, source: message.source_id, payload }).is_err() {
            break;
        }
    }
}

struct Sender {
    writer: WriteHalf<TlsStream<TcpStream>>,
    status: StatusReporter,
    request_id: i64,
    /// The media receiver app, once the TV reports it running.
    app: Option<ReceiverApp>,
    /// Transport id of the app we opened a virtual connection to.
    joined: Option<String>,
    /// Stream waiting for the receiver app to be ready.
    pending: Option<MediaSpec>,
    /// A launch was requested and its result has not arrived yet.
    launching: bool,
    media_session: Option<i64>,
}

/// Whether the session should keep running after handling an event.
type Flow = std::io::Result<bool>;

impl Sender {
    async fn send(&mut self, namespace: &str, destination: &str, payload: Value) -> std::io::Result<()> {
        self.writer.write_all(&encode_frame(namespace, destination, &payload)).await?;
        self.writer.flush().await
    }

    fn next_request_id(&mut self) -> i64 {
        self.request_id += 1;
        self.request_id
    }

    async fn send_media(&mut self, kind: &str, mut extra: Value) -> std::io::Result<()> {
        let (Some(app), Some(media_session)) = (self.app.clone(), self.media_session) else { return Ok(()) };
        extra["type"] = json!(kind);
        extra["mediaSessionId"] = json!(media_session);
        extra["requestId"] = json!(self.next_request_id());
        self.send(NS_MEDIA, &app.transport_id, extra).await
    }

    async fn set_volume(&mut self, volume: Value) -> std::io::Result<()> {
        let request_id = self.next_request_id();
        self.send(NS_RECEIVER, PLATFORM_ID, json!({ "type": "SET_VOLUME", "volume": volume, "requestId": request_id }))
            .await
    }

    async fn load_pending(&mut self) -> std::io::Result<()> {
        let (Some(app), Some(media)) = (self.app.clone(), self.pending.take()) else { return Ok(()) };
        let request = load_request(&media, &app.session_id, self.next_request_id());
        self.send(NS_MEDIA, &app.transport_id, request).await
    }

    async fn on_command(&mut self, command: Command) -> Flow {
        match command {
            Command::Load(media) => {
                self.status.loading(&media);
                self.pending = Some(media);
                if self.app.is_some() {
                    self.load_pending().await?;
                } else {
                    self.launching = true;
                    let request_id = self.next_request_id();
                    let launch = json!({ "type": "LAUNCH", "appId": DEFAULT_MEDIA_RECEIVER, "requestId": request_id });
                    self.send(NS_RECEIVER, PLATFORM_ID, launch).await?;
                }
            }
            Command::Play => self.send_media("PLAY", json!({})).await?,
            Command::Pause => self.send_media("PAUSE", json!({})).await?,
            Command::Seek(position) => self.send_media("SEEK", json!({ "currentTime": position })).await?,
            Command::SetVolume(level) => self.set_volume(json!({ "level": level.clamp(0.0, 1.0) })).await?,
            Command::SetMuted(muted) => self.set_volume(json!({ "muted": muted })).await?,
            Command::Stop => {
                if let Some(app) = self.app.take() {
                    let request_id = self.next_request_id();
                    let stop = json!({ "type": "STOP", "sessionId": app.session_id, "requestId": request_id });
                    self.send(NS_RECEIVER, PLATFORM_ID, stop).await?;
                }
                self.status.update(|status| status.state = PlayerState::Stopped);
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn on_message(&mut self, message: Incoming) -> Flow {
        let kind = message.payload["type"].as_str().unwrap_or_default();
        match (message.namespace.as_str(), kind) {
            (NS_HEARTBEAT, "PING") => self.send(NS_HEARTBEAT, PLATFORM_ID, json!({ "type": "PONG" })).await?,
            (NS_CONNECTION, "CLOSE") => {
                if message.source == PLATFORM_ID {
                    self.status.fail(LOST_CONNECTION);
                    return Ok(false);
                }
                if self.joined.as_deref() == Some(message.source.as_str()) {
                    self.forget_app();
                }
            }
            (NS_RECEIVER, "RECEIVER_STATUS") => {
                self.on_receiver_status(parse_receiver_status(&message.payload)).await?
            }
            (NS_RECEIVER, "LAUNCH_ERROR") => {
                self.launching = false;
                self.pending = None;
                self.status.fail("El TV no pudo abrir el reproductor.");
            }
            (NS_MEDIA, "MEDIA_STATUS") => {
                if let Some(media) = parse_media_status(&message.payload) {
                    self.on_media_status(media);
                }
            }
            // A cancelled load means a newer one replaced it: not a failure.
            (NS_MEDIA, "LOAD_FAILED" | "INVALID_REQUEST") => self.status.fail(CANNOT_PLAY),
            _ => {}
        }
        Ok(true)
    }

    async fn on_receiver_status(&mut self, receiver: ReceiverState) -> std::io::Result<()> {
        self.status.update(|status| {
            status.volume = receiver.volume;
            status.muted = receiver.muted;
        });

        match receiver.app {
            Some(app) => {
                self.launching = false;
                if self.joined.as_deref() != Some(app.transport_id.as_str()) {
                    self.send(NS_CONNECTION, &app.transport_id, json!({ "type": "CONNECT" })).await?;
                    self.joined = Some(app.transport_id.clone());
                    self.media_session = None;
                }
                self.app = Some(app);
                self.load_pending().await?;
            }
            // While launching, the TV still reports whatever was running before.
            None if self.launching => {}
            None => {
                if self.app.is_some() {
                    // Someone closed our player or started casting something else.
                    self.status.update(|status| status.state = PlayerState::Stopped);
                }
                self.forget_app();
            }
        }
        Ok(())
    }

    fn on_media_status(&mut self, media: MediaState) {
        self.media_session = Some(media.session_id);
        let state = match media.player_state.as_str() {
            "PLAYING" => PlayerState::Playing,
            "PAUSED" => PlayerState::Paused,
            "BUFFERING" | "LOADING" => PlayerState::Buffering,
            "IDLE" => match media.idle_reason.as_deref() {
                Some("ERROR") => {
                    self.media_session = None;
                    return self.status.fail(CANNOT_PLAY);
                }
                Some("FINISHED" | "CANCELLED") => {
                    self.media_session = None;
                    PlayerState::Stopped
                }
                // Idle between loads: keep showing the previous state.
                _ => return,
            },
            _ => return,
        };
        self.status.update(|status| {
            status.state = state;
            status.position = media.position;
            if media.duration.is_some() {
                status.duration = media.duration;
            }
        });
    }

    fn forget_app(&mut self) {
        self.app = None;
        self.joined = None;
        self.media_session = None;
    }
}

/// Drives one Cast device until the session is stopped, dropped or disconnected.
pub async fn run(device: Device, mut commands: mpsc::UnboundedReceiver<Command>, mut status: StatusReporter) {
    let stream = match tokio::time::timeout(CONNECT_TIMEOUT, connect(&device)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => return status.fail(format!("No se pudo conectar con {}: {err}", device.name)),
        Err(_) => return status.fail(format!("{} no responde.", device.name)),
    };
    let (reader, writer) = tokio::io::split(stream);
    let (incoming_tx, mut incoming) = mpsc::unbounded_channel();
    let reader_task = tokio::spawn(read_messages(reader, incoming_tx));

    let mut sender = Sender {
        writer,
        status,
        request_id: 0,
        app: None,
        joined: None,
        pending: None,
        launching: false,
        media_session: None,
    };

    let result: std::io::Result<()> = async {
        sender.send(NS_CONNECTION, PLATFORM_ID, json!({ "type": "CONNECT" })).await?;
        let request_id = sender.next_request_id();
        sender.send(NS_RECEIVER, PLATFORM_ID, json!({ "type": "GET_STATUS", "requestId": request_id })).await?;

        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
        let mut last_heard = Instant::now();
        loop {
            let keep_going = tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => sender.on_command(command).await?,
                    // The app let go of this session; leave the TV playing.
                    None => false,
                },
                message = incoming.recv() => match message {
                    Some(message) => {
                        last_heard = Instant::now();
                        sender.on_message(message).await?
                    }
                    None => return Err(std::io::ErrorKind::ConnectionAborted.into()),
                },
                _ = heartbeat.tick() => {
                    if last_heard.elapsed() > SILENCE_LIMIT {
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                    sender.send(NS_HEARTBEAT, PLATFORM_ID, json!({ "type": "PING" })).await?;
                    // Keeps the playback position fresh.
                    sender.send_media("GET_STATUS", json!({})).await?;
                    true
                }
            };
            if !keep_going {
                return Ok(());
            }
        }
    }
    .await;

    if result.is_err() {
        sender.status.fail(LOST_CONNECTION);
    }
    let _ = sender.send(NS_CONNECTION, PLATFORM_ID, json!({ "type": "CLOSE" })).await;
    let _ = sender.writer.shutdown().await;
    reader_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for a Chromecast: speaks just enough of the protocol to launch
    /// the media receiver, accept a stream and obey transport controls.
    /// Everything the sender says is forwarded to `heard`.
    async fn spawn_fake_receiver(heard: mpsc::UnboundedSender<(String, String, Value)>) -> std::net::SocketAddr {
        use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

        let certified = rcgen::generate_simple_self_signed(vec!["chromecast.local".to_owned()]).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()));
        let config =
            rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certified.cert.der().clone()], key)
                .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();

            fn frame(namespace: &str, source: &str, payload: Value) -> Vec<u8> {
                let message = CastMessage {
                    protocol_version: 0,
                    source_id: source.to_owned(),
                    destination_id: "*".to_owned(),
                    namespace: namespace.to_owned(),
                    payload_type: 0,
                    payload_utf8: Some(payload.to_string()),
                    payload_binary: None,
                };
                let body = message.encode_to_vec();
                let mut frame = (body.len() as u32).to_be_bytes().to_vec();
                frame.extend(body);
                frame
            }
            let receiver_status = |running: bool| {
                let applications = if running {
                    json!([{ "appId": DEFAULT_MEDIA_RECEIVER, "sessionId": "session-1", "transportId": "web-1" }])
                } else {
                    json!([])
                };
                json!({
                    "type": "RECEIVER_STATUS",
                    "status": { "applications": applications, "volume": { "level": 0.5, "muted": false } },
                })
            };
            let media_status = |player_state: &str| {
                json!({
                    "type": "MEDIA_STATUS",
                    "status": [{
                        "mediaSessionId": 1,
                        "playerState": player_state,
                        "currentTime": 3.0,
                        "media": { "duration": 60.0 },
                    }],
                })
            };

            while let Ok(length) = tls.read_u32().await {
                let mut body = vec![0u8; length as usize];
                if tls.read_exact(&mut body).await.is_err() {
                    break;
                }
                let message = CastMessage::decode(body.as_slice()).unwrap();
                let payload: Value = serde_json::from_str(message.payload_utf8.as_deref().unwrap()).unwrap();
                let kind = payload["type"].as_str().unwrap().to_owned();
                let _ = heard.send((message.namespace.clone(), message.destination_id.clone(), payload));

                let reply = match (message.namespace.as_str(), kind.as_str()) {
                    (NS_HEARTBEAT, "PING") => Some(frame(NS_HEARTBEAT, PLATFORM_ID, json!({ "type": "PONG" }))),
                    (NS_RECEIVER, "GET_STATUS") => Some(frame(NS_RECEIVER, PLATFORM_ID, receiver_status(false))),
                    (NS_RECEIVER, "LAUNCH") => Some(frame(NS_RECEIVER, PLATFORM_ID, receiver_status(true))),
                    (NS_RECEIVER, "STOP") => Some(frame(NS_RECEIVER, PLATFORM_ID, receiver_status(false))),
                    (NS_MEDIA, "LOAD") => Some(frame(NS_MEDIA, "web-1", media_status("PLAYING"))),
                    (NS_MEDIA, "PAUSE") => Some(frame(NS_MEDIA, "web-1", media_status("PAUSED"))),
                    _ => None,
                };
                if let Some(reply) = reply {
                    // The sender may hang up without waiting for an answer to its
                    // last request; what it sent before that is still to be read.
                    if tls.write_all(&reply).await.is_ok() {
                        let _ = tls.flush().await;
                    }
                }
            }
        });
        address
    }

    #[tokio::test]
    async fn launches_the_receiver_then_loads_and_controls_playback() {
        use crate::{devices::DeviceKind, playback::Session};

        let (heard_tx, mut heard) = mpsc::unbounded_channel();
        let address = spawn_fake_receiver(heard_tx).await;
        let device = Device {
            id: "cast:test".into(),
            name: "Living Room TV".into(),
            model: "Chromecast".into(),
            kind: DeviceKind::Chromecast,
            ip: address.ip(),
            port: address.port(),
            dlna: None,
        };
        let (status_tx, mut statuses) = mpsc::unbounded_channel();
        let session = Session::start(device, Arc::new(move |status| drop(status_tx.send(status.clone()))));

        // Waits (bounded) for the session to report a given player state.
        async fn until(
            statuses: &mut mpsc::UnboundedReceiver<crate::playback::PlaybackStatus>,
            state: PlayerState,
        ) -> crate::playback::PlaybackStatus {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let status = statuses.recv().await.expect("session ended early");
                    if status.state == state {
                        return status;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("never reached {state:?}"))
        }

        let media = MediaSpec {
            url: "http://192.168.1.2:4000/t/c/x/stream.m3u8".into(),
            content_type: "application/x-mpegURL".into(),
            title: "Final".into(),
            live: false,
            hls_fmp4: false,
            start_at: 0.0,
        };
        assert!(session.send(Command::Load(media.clone())));

        let playing = until(&mut statuses, PlayerState::Playing).await;
        assert_eq!(playing.device_name, "Living Room TV");
        assert_eq!(playing.title, "Final");
        assert_eq!((playing.position, playing.duration), (3.0, Some(60.0)));
        assert_eq!(playing.volume, Some(0.5));

        session.send(Command::Pause);
        until(&mut statuses, PlayerState::Paused).await;

        session.send(Command::Stop);
        let stopped = until(&mut statuses, PlayerState::Stopped).await;
        assert_eq!(stopped.error, None);

        // What the "TV" was told, in order (heartbeats and status polls aside).
        let mut said = Vec::new();
        while let Ok(Some((namespace, destination, payload))) =
            tokio::time::timeout(Duration::from_millis(300), heard.recv()).await
        {
            let kind = payload["type"].as_str().unwrap().to_owned();
            if namespace != NS_HEARTBEAT && !(namespace == NS_MEDIA && kind == "GET_STATUS") {
                said.push((kind, destination, payload));
            }
        }
        let summary: Vec<(&str, &str)> = said.iter().map(|(kind, to, _)| (kind.as_str(), to.as_str())).collect();
        assert_eq!(
            summary,
            [
                ("CONNECT", PLATFORM_ID),
                ("GET_STATUS", PLATFORM_ID),
                ("LAUNCH", PLATFORM_ID),
                ("CONNECT", "web-1"),
                ("LOAD", "web-1"),
                ("PAUSE", "web-1"),
                ("STOP", PLATFORM_ID),
                ("CLOSE", PLATFORM_ID),
            ]
        );
        let load = &said[4].2;
        assert_eq!(load["sessionId"], "session-1");
        assert_eq!(load["media"]["contentId"], media.url);
        assert_eq!(said[5].2["mediaSessionId"], 1);
        assert_eq!(said[6].2["sessionId"], "session-1");
    }

    #[tokio::test]
    async fn reports_unreachable_devices() {
        use crate::{devices::DeviceKind, playback::Session};

        // A port nothing listens on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let device = Device {
            id: "cast:gone".into(),
            name: "Ghost TV".into(),
            model: String::new(),
            kind: DeviceKind::Chromecast,
            ip: address.ip(),
            port: address.port(),
            dlna: None,
        };
        let (status_tx, mut statuses) = mpsc::unbounded_channel();
        let _session = Session::start(device, Arc::new(move |status| drop(status_tx.send(status.clone()))));

        let failed = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let status = statuses.recv().await.expect("no failure reported");
                if status.error.is_some() {
                    return status;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(failed.state, PlayerState::Stopped);
        assert!(failed.error.unwrap().contains("Ghost TV"));
    }

    #[test]
    fn frames_messages_as_length_prefixed_protobuf() {
        let frame = encode_frame("ns", "receiver-0", &json!({ "type": "PING" }));
        let payload = r#"{"type":"PING"}"#;

        // Hand-assembled wire format; zero-valued required fields must still be written.
        let mut expected = vec![0x08, 0x00];
        expected.extend([0x12, SENDER_ID.len() as u8]);
        expected.extend(SENDER_ID.as_bytes());
        expected.extend([0x1a, 10]);
        expected.extend(b"receiver-0");
        expected.extend([0x22, 2]);
        expected.extend(b"ns");
        expected.extend([0x28, 0x00]);
        expected.extend([0x32, payload.len() as u8]);
        expected.extend(payload.as_bytes());

        assert_eq!(&frame[..4], (expected.len() as u32).to_be_bytes());
        assert_eq!(&frame[4..], expected);

        let decoded = CastMessage::decode(&frame[4..]).unwrap();
        assert_eq!(decoded.payload_utf8.as_deref(), Some(payload));
    }

    #[test]
    fn finds_the_media_receiver_in_receiver_status() {
        let payload = json!({
            "type": "RECEIVER_STATUS",
            "status": {
                "applications": [
                    { "appId": "OTHER", "sessionId": "s0", "transportId": "t0" },
                    { "appId": DEFAULT_MEDIA_RECEIVER, "sessionId": "s1", "transportId": "t1" },
                ],
                "volume": { "level": 0.4, "muted": true },
            },
        });
        assert_eq!(
            parse_receiver_status(&payload),
            ReceiverState {
                volume: Some(0.4),
                muted: true,
                app: Some(ReceiverApp { transport_id: "t1".into(), session_id: "s1".into() }),
            }
        );

        let idle = json!({ "type": "RECEIVER_STATUS", "status": { "volume": { "level": 1.0, "muted": false } } });
        assert_eq!(parse_receiver_status(&idle).app, None);
    }

    #[test]
    fn reads_media_status() {
        let payload = json!({
            "type": "MEDIA_STATUS",
            "status": [{
                "mediaSessionId": 7,
                "playerState": "PLAYING",
                "currentTime": 12.5,
                "media": { "duration": 90.0 },
            }],
        });
        assert_eq!(
            parse_media_status(&payload),
            Some(MediaState {
                session_id: 7,
                player_state: "PLAYING".into(),
                idle_reason: None,
                position: 12.5,
                duration: Some(90.0),
            })
        );
        assert_eq!(parse_media_status(&json!({ "type": "MEDIA_STATUS", "status": [] })), None);
    }

    #[test]
    fn describes_live_fmp4_hls_in_load_requests() {
        let media = MediaSpec {
            url: "http://192.168.1.2:4000/a/b/c/stream.m3u8".into(),
            content_type: "application/x-mpegURL".into(),
            title: "Partido".into(),
            live: true,
            hls_fmp4: true,
            start_at: 0.0,
        };
        let request = load_request(&media, "s1", 3);
        assert_eq!(request["type"], "LOAD");
        assert_eq!(request["sessionId"], "s1");
        assert_eq!(request["media"]["streamType"], "LIVE");
        assert_eq!(request["media"]["contentId"], media.url);
        assert_eq!(request["media"]["hlsVideoSegmentFormat"], "fmp4");
        assert_eq!(request["media"]["metadata"]["title"], "Partido");
    }
}
