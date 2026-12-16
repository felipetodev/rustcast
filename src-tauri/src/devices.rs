//! TVs and receivers found on the local network.

use std::{collections::HashMap, net::IpAddr, sync::Mutex};

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    /// Chromecast, Google TV, Android TV and anything else speaking Google Cast.
    Chromecast,
    /// Smart TVs exposing a UPnP/DLNA media renderer (Samsung, LG, Sony...).
    Dlna,
}

/// Control endpoints of a DLNA renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DlnaEndpoints {
    pub av_transport: String,
    pub rendering_control: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub model: String,
    pub kind: DeviceKind,
    pub ip: IpAddr,
    pub port: u16,
    #[serde(skip)]
    pub dlna: Option<DlnaEndpoints>,
}

#[derive(Default)]
pub struct DeviceRegistry {
    devices: Mutex<HashMap<String, Device>>,
}

impl DeviceRegistry {
    /// Adds or updates a device. Returns `true` when the list changed.
    pub fn upsert(&self, device: Device) -> bool {
        let mut devices = self.devices.lock().unwrap();
        if devices.get(&device.id) == Some(&device) {
            return false;
        }
        devices.insert(device.id.clone(), device);
        true
    }

    /// Removes a device. Returns `true` when it was present.
    pub fn remove(&self, id: &str) -> bool {
        self.devices.lock().unwrap().remove(id).is_some()
    }

    pub fn get(&self, id: &str) -> Option<Device> {
        self.devices.lock().unwrap().get(id).cloned()
    }

    pub fn list(&self) -> Vec<Device> {
        let mut list: Vec<Device> = self.devices.lock().unwrap().values().cloned().collect();
        list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        list
    }
}
