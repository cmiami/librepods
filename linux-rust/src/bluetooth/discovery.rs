use bluer::Adapter;
use log::{debug, error};
use std::io::Error;
use std::time::Duration;

pub const AIRPODS_SERVICE_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";

pub(crate) async fn find_connected_airpods(adapter: &Adapter) -> bluer::Result<Vec<bluer::Device>> {
    let target_uuid = uuid::Uuid::parse_str(AIRPODS_SERVICE_UUID).map_err(|err| {
        error!("Failed to parse AirPods service UUID {AIRPODS_SERVICE_UUID}: {err}");
        bluer::Error::from(Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid AirPods service UUID",
        ))
    })?;

    let mut found = Vec::new();
    for attempt in 1..=24 {
        found.clear();
        let mut waiting_for_services = false;
        let addrs = adapter.device_addresses().await?;
        for addr in addrs {
            let device = adapter.device(addr)?;
            if !device.is_connected().await.unwrap_or(false) {
                continue;
            }
            if let Ok(uuids) = device.uuids().await
                && let Some(uuids) = uuids
                && uuids.iter().any(|uuid| *uuid == target_uuid)
            {
                found.push(device);
                continue;
            }
            waiting_for_services |= !device.is_services_resolved().await.unwrap_or(false);
        }

        // Once BlueZ has resolved every connected candidate, this is the
        // complete startup snapshot. Do not return after the first AirPods
        // match; multiple connected sessions must all be initialized.
        if !waiting_for_services {
            break;
        }

        if attempt == 1 || attempt % 6 == 0 {
            debug!(
                "Waiting for connected AirPods services during startup discovery (attempt {attempt})"
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if found.is_empty() {
        Err(bluer::Error::from(Error::new(
            std::io::ErrorKind::NotFound,
            "No connected AirPods found",
        )))
    } else {
        Ok(found)
    }
}

pub async fn find_other_managed_devices(
    adapter: &Adapter,
    managed_macs: &[String],
) -> bluer::Result<Vec<bluer::Device>> {
    let addrs = adapter.device_addresses().await?;
    let mut devices = Vec::new();
    for addr in addrs {
        let device = adapter.device(addr)?;
        let device_mac = device.address().to_string();
        let connected = device.is_connected().await.unwrap_or(false);
        debug!("Checking device: {device_mac}, connected: {connected}");
        if connected && managed_macs.contains(&device_mac) {
            debug!("Found managed device: {device_mac}");
            devices.push(device);
        }
    }
    if !devices.is_empty() {
        return Ok(devices);
    }
    debug!("No other managed devices found");
    Err(bluer::Error::from(Error::new(
        std::io::ErrorKind::NotFound,
        "No other managed devices found",
    )))
}
