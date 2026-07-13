use crate::bluetooth::att::{ATTHandles, ATTManager};
use crate::devices::enums::{DeviceData, DeviceInformation, DeviceType};
use crate::ui::messages::{BluetoothUIMessage, DeviceSessionId};
use crate::utils::{log_device_label, update_devices};
use bluer::Address;
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::sleep;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NothingInformation {
    pub serial_number: String,
    pub firmware_version: String,
}

pub struct NothingDevice {
    pub att_manager: ATTManager,
    publication_tx: tokio::sync::watch::Sender<bool>,
}

impl NothingDevice {
    pub fn into_parts(self) -> (ATTManager, tokio::sync::watch::Sender<bool>) {
        (self.att_manager, self.publication_tx)
    }
}

fn update_nothing_information(
    device_key: &str,
    update: impl FnOnce(&mut NothingInformation),
) -> std::io::Result<()> {
    update_devices(|devices| {
        let entry = devices.entry(device_key.to_string()).or_insert(DeviceData {
            name: "Nothing Device".to_string(),
            type_: DeviceType::Nothing,
            information: Some(DeviceInformation::Nothing(NothingInformation {
                serial_number: String::new(),
                firmware_version: String::new(),
            })),
        });

        let mut information = match entry.information.take() {
            Some(DeviceInformation::Nothing(info)) => info,
            _ => NothingInformation {
                serial_number: String::new(),
                firmware_version: String::new(),
            },
        };
        update(&mut information);
        entry.type_ = DeviceType::Nothing;
        entry.information = Some(DeviceInformation::Nothing(information));
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NothingInformationUpdate {
    Firmware(String),
    Serial(String),
}

async fn persist_information_update(
    device_key: String,
    update: NothingInformationUpdate,
) -> Result<(), String> {
    let worker = tokio::task::spawn_blocking(move || match update {
        NothingInformationUpdate::Firmware(firmware_version) => {
            update_nothing_information(&device_key, |info| {
                info.firmware_version = firmware_version;
            })
        }
        NothingInformationUpdate::Serial(serial_number) => {
            update_nothing_information(&device_key, |info| {
                info.serial_number = serial_number;
            })
        }
    });
    match tokio::time::timeout(Duration::from_secs(5), worker).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(error.to_string()),
        Ok(Err(error)) => Err(format!("persistence worker failed: {error}")),
        Err(_) => Err("persistence worker exceeded its five-second deadline".to_string()),
    }
}

fn parse_text_field(bytes: &[u8], _field: &'static str) -> Result<String, &'static str> {
    let end = bytes
        .iter()
        .position(|byte| matches!(byte, 0x00 | b'\n' | b'\r'))
        .unwrap_or(bytes.len());
    let value = std::str::from_utf8(&bytes[..end])
        .map_err(|_| "field was not valid UTF-8")?
        .trim();
    if value.is_empty() {
        return Err("field was empty");
    }
    if value.len() > 64 {
        return Err("field exceeded 64 bytes");
    }
    if !value
        .chars()
        .all(|character| !character.is_control() && character != '\u{7f}')
    {
        return Err("field contained control characters");
    }
    Ok(value.to_string())
}

fn parse_information_packet(data: &[u8]) -> Result<Option<NothingInformationUpdate>, &'static str> {
    const FIRMWARE_HEADER: &[u8] = &[0x55, 0x20, 0x01, 0x42, 0x40];
    const SERIAL_HEADER: &[u8] = &[0x55, 0x20, 0x01, 0x06, 0x40];

    if data.starts_with(FIRMWARE_HEADER) {
        let payload = data
            .get(8..)
            .ok_or("firmware packet was shorter than 8 bytes")?;
        return parse_text_field(payload, "firmware")
            .map(|value| Some(NothingInformationUpdate::Firmware(value)));
    }
    if data.starts_with(SERIAL_HEADER) {
        let payload = data
            .get(8..)
            .ok_or("serial packet was shorter than 8 bytes")?;
        let start = payload
            .windows(2)
            .position(|window| window == b"SH")
            .ok_or("serial packet did not contain the expected SH prefix")?;
        return parse_text_field(&payload[start..], "serial")
            .map(|value| Some(NothingInformationUpdate::Serial(value)));
    }
    Ok(None)
}

impl NothingDevice {
    pub async fn new(
        mac_address: Address,
        ui_tx: mpsc::UnboundedSender<BluetoothUIMessage>,
        session_id: DeviceSessionId,
    ) -> Result<Self, bluer::Error> {
        let mut att_manager = ATTManager::new();
        att_manager.connect(mac_address).await?;

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(32);
        let (disconnect_tx, mut disconnect_rx) = mpsc::unbounded_channel();
        let (publication_tx, publication_rx) = tokio::sync::watch::channel(false);
        let publication_rx_disconnect = publication_rx.clone();

        att_manager
            .register_listener(ATTHandles::NothingEverythingRead, tx)
            .await;
        att_manager.subscribe_disconnect(disconnect_tx).await;

        let device_key = mac_address.to_string();
        let device_label = log_device_label(&device_key);
        let device_key_disconnect = device_key.clone();
        let ui_tx_disconnect = ui_tx.clone();

        tokio::spawn(async move {
            let mut publication_rx = publication_rx;
            if publication_rx
                .wait_for(|published| *published)
                .await
                .is_err()
            {
                return;
            }
            while let Some(data) = rx.recv().await {
                let _ = ui_tx.send(BluetoothUIMessage::ATTNotification {
                    session_id,
                    device_mac: device_key.clone(),
                    handle: ATTHandles::NothingEverythingRead as u16,
                    value: data.clone(),
                });

                match parse_information_packet(&data) {
                    Ok(Some(NothingInformationUpdate::Firmware(firmware_version))) => {
                        info!("Received firmware version from {device_label}: {firmware_version}");
                        if let Err(error) = persist_information_update(
                            device_key.clone(),
                            NothingInformationUpdate::Firmware(firmware_version),
                        )
                        .await
                        {
                            warn!("Could not persist Nothing firmware information: {error}");
                        }
                    }
                    Ok(Some(NothingInformationUpdate::Serial(serial_number))) => {
                        info!("Received serial number from {device_label}");
                        if let Err(error) = persist_information_update(
                            device_key.clone(),
                            NothingInformationUpdate::Serial(serial_number),
                        )
                        .await
                        {
                            warn!("Could not persist Nothing serial information: {error}");
                        }
                    }
                    Ok(None) => debug!(
                        "Received an unrelated {}-byte Nothing notification from {mac_address}",
                        data.len()
                    ),
                    Err(error) => warn!(
                        "Ignoring malformed {}-byte Nothing information packet from {device_label}: {error}",
                        data.len()
                    ),
                }
            }
        });

        tokio::spawn(async move {
            let mut publication_rx = publication_rx_disconnect;
            if publication_rx
                .wait_for(|published| *published)
                .await
                .is_err()
            {
                return;
            }
            if disconnect_rx.recv().await.is_some() {
                let _ = ui_tx_disconnect.send(BluetoothUIMessage::DeviceDisconnected {
                    session_id,
                    device_mac: device_key_disconnect,
                });
            }
        });

        Ok(NothingDevice {
            att_manager,
            publication_tx,
        })
    }

    /// Requests device state only after the manager and UI session have been
    /// published. This ordering prevents a fast notification from arriving
    /// before the UI has a truthful loading state to update.
    pub async fn request_initial_state(att_manager: &ATTManager) -> Result<(), bluer::Error> {
        let queries = [
            (
                "firmware",
                // 0x42: firmware version
                [0x55, 0x20, 0x01, 0x42, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00],
            ),
            (
                "serial number",
                // 0x06: serial number
                [0x55, 0x20, 0x01, 0x06, 0xC0, 0x00, 0x00, 0x13, 0x00, 0x00],
            ),
            (
                "ANC mode",
                // 0x0F: current ANC mode
                [0x55, 0x20, 0x01, 0x0F, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00],
            ),
        ];
        let mut failures = Vec::new();
        for (query, packet) in queries {
            if let Err(error) = att_manager
                .write(ATTHandles::NothingEverything, &packet)
                .await
            {
                failures.push(format!("{query}: {error}"));
                // A valid ATT Error Response may mean only that this firmware
                // does not implement one optional query. Continue to ANC while
                // request correlation remains valid; stop only once the shared
                // transport has actually been cancelled.
                if !att_manager.is_connected_now() {
                    break;
                }
            }
            sleep(Duration::from_millis(100)).await;
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(bluer::Error::from(std::io::Error::other(format!(
                "Nothing initial-state query failures: {}",
                failures.join("; ")
            ))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NothingInformationUpdate, parse_information_packet};

    #[test]
    fn parses_bounded_firmware_and_serial_packets() {
        assert_eq!(
            parse_information_packet(&[0x55, 0x20, 0x01, 0x42, 0x40, 0, 0, 0, b'1', b'.', b'2', 0]),
            Ok(Some(NothingInformationUpdate::Firmware("1.2".into())))
        );
        assert_eq!(
            parse_information_packet(&[
                0x55, 0x20, 0x01, 0x06, 0x40, 0, 0, 0, b'X', b'S', b'H', b'1', b'2', b'3', b'\n'
            ]),
            Ok(Some(NothingInformationUpdate::Serial("SH123".into())))
        );
    }

    #[test]
    fn rejects_truncated_or_lossy_information() {
        assert!(parse_information_packet(&[0x55, 0x20, 0x01, 0x42, 0x40]).is_err());
        assert!(
            parse_information_packet(&[0x55, 0x20, 0x01, 0x06, 0x40, 0, 0, 0, b'S', b'H', 0xFF])
                .is_err()
        );
    }
}
