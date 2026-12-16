//! Finds TVs on the local network.
//!
//! - Google Cast devices (Chromecast, Google TV, Android TV) announce themselves
//!   over mDNS as `_googlecast._tcp`.
//! - DLNA renderers (most other smart TVs) answer SSDP searches and describe
//!   their control endpoints in an XML document.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::{net::UdpSocket, sync::Notify};
use url::Url;

use crate::{
    devices::{Device, DeviceKind, DeviceRegistry, DlnaEndpoints},
    proxy::debug_enabled,
};

const CAST_SERVICE: &str = "_googlecast._tcp.local.";
const SSDP_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
const SSDP_SEARCH_TARGET: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const SSDP_LISTEN: Duration = Duration::from_secs(3);
const SSDP_INTERVAL: Duration = Duration::from_secs(30);
/// A DLNA device that stops answering searches for this long is dropped.
const DLNA_EXPIRY: Duration = Duration::from_secs(100);

/// Called whenever the device list changes.
pub type OnChange = Arc<dyn Fn() + Send + Sync>;

/// Handle to the running discovery tasks.
#[derive(Clone)]
pub struct Discovery {
    rescan: Arc<Notify>,
}

impl Discovery {
    /// Starts discovery in the background. Must be called inside a Tokio runtime.
    pub fn start(registry: Arc<DeviceRegistry>, on_change: OnChange) -> Self {
        let rescan = Arc::new(Notify::new());
        tokio::spawn(cast_loop(registry.clone(), on_change.clone()));
        tokio::spawn(dlna_loop(registry, on_change, rescan.clone()));
        Self { rescan }
    }

    /// Triggers an immediate DLNA search (Cast discovery is always live).
    pub fn rescan(&self) {
        self.rescan.notify_one();
    }
}

async fn cast_loop(registry: Arc<DeviceRegistry>, on_change: OnChange) {
    let daemon = match ServiceDaemon::new() {
        Ok(daemon) => daemon,
        Err(err) => {
            eprintln!("[discovery] mDNS unavailable: {err}");
            return;
        }
    };
    let events = match daemon.browse(CAST_SERVICE) {
        Ok(events) => events,
        Err(err) => {
            eprintln!("[discovery] cannot browse for Cast devices: {err}");
            return;
        }
    };

    // mDNS removals only carry the service name, so remember which device it was.
    let mut ids_by_fullname: HashMap<String, String> = HashMap::new();

    while let Ok(event) = events.recv_async().await {
        match event {
            ServiceEvent::ServiceResolved(service) => {
                let addresses: Vec<IpAddr> = service.addresses.iter().map(|ip| ip.to_ip_addr()).collect();
                let Some(ip) = addresses.iter().find(|ip| ip.is_ipv4()).or(addresses.first()).copied() else {
                    continue;
                };
                let txt = |key: &str| service.txt_properties.get_property_val_str(key).map(str::to_owned);
                let model = txt("md").unwrap_or_default();
                // Speaker groups cannot play video.
                if model == "Google Cast Group" {
                    continue;
                }
                let name = txt("fn").filter(|name| !name.is_empty()).unwrap_or_else(|| {
                    service.fullname.trim_end_matches(CAST_SERVICE).trim_end_matches('.').to_owned()
                });
                let id = format!("cast:{}", txt("id").unwrap_or_else(|| service.fullname.clone()));
                ids_by_fullname.insert(service.fullname.clone(), id.clone());

                let device =
                    Device { id, name, model, kind: DeviceKind::Chromecast, ip, port: service.port, dlna: None };
                if registry.upsert(device) {
                    on_change();
                }
            }
            ServiceEvent::ServiceRemoved(_, fullname) => {
                if let Some(id) = ids_by_fullname.remove(&fullname) {
                    if registry.remove(&id) {
                        on_change();
                    }
                }
            }
            _ => {}
        }
    }
}

async fn dlna_loop(registry: Arc<DeviceRegistry>, on_change: OnChange, rescan: Arc<Notify>) {
    let http = match reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(4)).build() {
        Ok(http) => http,
        Err(err) => {
            eprintln!("[discovery] cannot create HTTP client: {err}");
            return;
        }
    };
    let mut last_seen: HashMap<String, Instant> = HashMap::new();

    loop {
        let mut changed = false;
        for location in ssdp_search().await {
            let Some(device) = fetch_renderer(&http, &location).await else { continue };
            last_seen.insert(device.id.clone(), Instant::now());
            changed |= registry.upsert(device);
        }
        last_seen.retain(|id, seen| {
            let alive = seen.elapsed() < DLNA_EXPIRY;
            if !alive {
                changed |= registry.remove(id);
            }
            alive
        });
        if changed {
            on_change();
        }

        tokio::select! {
            _ = tokio::time::sleep(SSDP_INTERVAL) => {}
            _ = rescan.notified() => {}
        }
    }
}

/// Sends an SSDP search on every IPv4 interface and returns the description
/// URLs of the media renderers that answered.
async fn ssdp_search() -> Vec<Url> {
    let request = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {SSDP_SEARCH_TARGET}\r\n\r\n"
    );

    let mut interfaces: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .collect();
    if interfaces.is_empty() {
        interfaces.push(Ipv4Addr::UNSPECIFIED);
    }

    let searches = interfaces.into_iter().map(|ip| {
        let request = request.clone();
        async move {
            let mut locations = Vec::new();
            let socket = match UdpSocket::bind((ip, 0)).await {
                Ok(socket) => socket,
                Err(err) => {
                    if debug_enabled() {
                        eprintln!("[discovery] cannot search from {ip}: {err}");
                    }
                    return locations;
                }
            };
            // UDP is lossy: ask twice.
            for _ in 0..2 {
                // "No route to host" here usually means macOS is denying the
                // app access to the local network.
                if let Err(err) = socket.send_to(request.as_bytes(), SSDP_ADDR).await {
                    if debug_enabled() {
                        eprintln!("[discovery] cannot search from {ip}: {err}");
                    }
                }
            }
            let deadline = tokio::time::Instant::now() + SSDP_LISTEN;
            let mut buf = [0u8; 2048];
            while let Ok(Ok((len, _))) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
                if let Some(location) = parse_ssdp_location(&String::from_utf8_lossy(&buf[..len])) {
                    locations.push(location);
                }
            }
            locations
        }
    });

    let mut seen = HashSet::new();
    futures_util::future::join_all(searches)
        .await
        .into_iter()
        .flatten()
        .filter(|location| seen.insert(location.clone()))
        .collect()
}

fn parse_ssdp_location(response: &str) -> Option<Url> {
    response.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.trim().eq_ignore_ascii_case("location") {
            return None;
        }
        let url = Url::parse(value.trim()).ok()?;
        matches!(url.scheme(), "http" | "https").then_some(url)
    })
}

async fn fetch_renderer(http: &reqwest::Client, location: &Url) -> Option<Device> {
    let xml = http.get(location.clone()).send().await.ok()?.text().await.ok()?;
    parse_renderer(&xml, location)
}

/// Reads a UPnP device description and extracts what is needed to control it.
fn parse_renderer(xml: &str, location: &Url) -> Option<Device> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let text_of = |name: &str| {
        doc.descendants()
            .find(|node| node.tag_name().name() == name)
            .and_then(|node| node.text())
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };

    let base = text_of("URLBase").and_then(|base| Url::parse(&base).ok()).unwrap_or_else(|| location.clone());
    let control_url = |service_type: &str| {
        doc.descendants().filter(|node| node.tag_name().name() == "service").find_map(|service| {
            let child = |name: &str| {
                service
                    .children()
                    .find(|node| node.tag_name().name() == name)
                    .and_then(|node| node.text())
                    .map(str::trim)
            };
            if !child("serviceType")?.contains(service_type) {
                return None;
            }
            base.join(child("controlURL")?).ok().map(String::from)
        })
    };

    let av_transport = control_url(":AVTransport:")?;
    let rendering_control = control_url(":RenderingControl:");
    let ip = match location.host()? {
        url::Host::Ipv4(ip) => IpAddr::V4(ip),
        url::Host::Ipv6(ip) => IpAddr::V6(ip),
        url::Host::Domain(_) => return None,
    };

    Some(Device {
        id: format!("dlna:{}", text_of("UDN").unwrap_or_else(|| location.to_string())),
        name: text_of("friendlyName").unwrap_or_else(|| ip.to_string()),
        model: text_of("modelName").unwrap_or_default(),
        kind: DeviceKind::Dlna,
        ip,
        port: location.port_or_known_default().unwrap_or(80),
        dlna: Some(DlnaEndpoints { av_transport, rendering_control }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_location_header_case_insensitively() {
        let response =
            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nLocation: http://192.168.1.20:9197/dmr\r\nST: x\r\n\r\n";
        assert_eq!(parse_ssdp_location(response).unwrap().as_str(), "http://192.168.1.20:9197/dmr");
        assert!(parse_ssdp_location("HTTP/1.1 200 OK\r\nST: x\r\n\r\n").is_none());
    }

    #[test]
    fn parses_renderer_description() {
        let xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
    <friendlyName>[TV] Living Room</friendlyName>
    <modelName>UE55</modelName>
    <UDN>uuid:1234</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
        <controlURL>/upnp/control/RenderingControl1</controlURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <controlURL>/upnp/control/AVTransport1</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;
        let location = Url::parse("http://192.168.1.20:9197/dmr").unwrap();
        let device = parse_renderer(xml, &location).unwrap();
        assert_eq!(device.id, "dlna:uuid:1234");
        assert_eq!(device.name, "[TV] Living Room");
        assert_eq!(device.model, "UE55");
        assert_eq!(device.kind, DeviceKind::Dlna);
        let endpoints = device.dlna.unwrap();
        assert_eq!(endpoints.av_transport, "http://192.168.1.20:9197/upnp/control/AVTransport1");
        assert_eq!(
            endpoints.rendering_control.as_deref(),
            Some("http://192.168.1.20:9197/upnp/control/RenderingControl1")
        );
    }

    #[test]
    fn ignores_devices_without_av_transport() {
        let xml = "<root><device><friendlyName>Router</friendlyName></device></root>";
        assert!(parse_renderer(xml, &Url::parse("http://192.168.1.1/desc.xml").unwrap()).is_none());
    }

    /// Scans the real network: `cargo test scan_network -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn scan_network() {
        let registry = Arc::new(DeviceRegistry::default());
        let _discovery = Discovery::start(registry.clone(), Arc::new(|| {}));
        tokio::time::sleep(Duration::from_secs(6)).await;
        for device in registry.list() {
            println!("{:?}  {}  [{}]  {}:{}", device.kind, device.name, device.model, device.ip, device.port);
        }
        println!("{} device(s) found", registry.list().len());
    }
}
