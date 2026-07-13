use super::{
    AACPEvent, AACPManager, AirPodsInformation, AirPodsLEKeys, AudioSource, AudioSourceType,
    BatteryComponent, BatteryInfo, BatteryStatus, ConnectedDevice, ControlCommandIdentifiers,
    ControlCommandStatus, DeviceData, DeviceInformation, DeviceType, EarDetectionStatus,
    ProximityKeyType, confirm_ownership_waiters,
};
use crate::utils::{log_device_label, update_devices};
use log::{debug, error, info};
use tokio::sync::mpsc;

async fn publish_event(tx: &mpsc::Sender<AACPEvent>, event: AACPEvent) {
    // Keep the queue bounded, but apply transport backpressure instead of
    // silently losing state transitions when the consumer is briefly busy.
    if tx.send(event).await.is_err() {
        debug!("AACP event consumer has stopped");
    }
}

impl AACPManager {
    pub(super) async fn handle_battery_info(&self, payload: &[u8]) {
        if payload.len() < 3 {
            error!("Battery Info packet too short: {} bytes", payload.len());
            return;
        }
        let count = payload[2] as usize;
        let Some(expected_len) = count.checked_mul(5).and_then(|len| len.checked_add(3)) else {
            error!("Battery Info entry count overflow");
            return;
        };
        if payload.len() != expected_len {
            error!(
                "Battery Info packet length mismatch: expected {expected_len}, got {}",
                payload.len()
            );
            return;
        }
        let mut batteries = Vec::with_capacity(count);
        for i in 0..count {
            let base_index = 3 + i * 5;
            let component = match payload[base_index] {
                0x01 => BatteryComponent::Headphone,
                0x02 => BatteryComponent::Right,
                0x04 => BatteryComponent::Left,
                0x08 => BatteryComponent::Case,
                _ => {
                    error!("Unknown battery component: {:#04x}", payload[base_index]);
                    return;
                }
            };
            let level = payload[base_index + 2];
            if level > 100 && level != 0xFF {
                error!("Invalid battery level: {level}");
                return;
            }
            let status = match payload[base_index + 3] {
                0x01 => BatteryStatus::Charging,
                0x02 => BatteryStatus::NotCharging,
                0x04 => BatteryStatus::Disconnected,
                _ => {
                    error!("Unknown battery status: {:#04x}", payload[base_index + 3]);
                    return;
                }
            };
            if (level == 0xFF) != (status == BatteryStatus::Disconnected) {
                error!("Battery level/status combination is inconsistent");
                return;
            }
            batteries.push(BatteryInfo {
                component,
                level,
                status,
            });
        }
        let event_tx = {
            let mut state = self.state.lock().await;
            state.battery_info.clone_from(&batteries);
            state.event_tx.clone()
        };
        if let Some(tx) = event_tx {
            publish_event(&tx, AACPEvent::BatteryInfo(batteries.clone())).await;
        }
        info!("Received Battery Info: {batteries:?}");
    }

    pub(super) async fn handle_control_command(&self, payload: &[u8]) {
        if payload.len() != 7 {
            error!(
                "Control Command packet has invalid length: {}",
                payload.len()
            );
            return;
        }
        let identifier_byte = payload[2];
        let value_bytes = &payload[3..7];

        let last_non_zero = value_bytes.iter().rposition(|&b| b != 0);
        let value = match last_non_zero {
            Some(i) => value_bytes[..=i].to_vec(),
            None => vec![0],
        };

        if let Some(identifier) = ControlCommandIdentifiers::from_u8(identifier_byte) {
            let mut state = self.state.lock().await;
            // Update or insert the status list entry in-place
            if let Some(existing) = state
                .control_command_status_list
                .iter_mut()
                .find(|s| s.identifier == identifier)
            {
                existing.value.clone_from(&value);
            } else {
                state
                    .control_command_status_list
                    .push(ControlCommandStatus {
                        identifier,
                        value: value.clone(),
                    });
            }
            if identifier == ControlCommandIdentifiers::OwnsConnection {
                state.owns = value_bytes[0] != 0;
                confirm_ownership_waiters(&mut state);
            }
            if let Some(subscribers) = state.control_command_subscribers.get_mut(&identifier) {
                subscribers.retain(|subscriber| subscriber.send(Some(value.clone())).is_ok());
            }
            let event_tx = state.event_tx.clone();
            drop(state);
            info!(
                "Received Control Command: {identifier:?}, value: {}",
                hex::encode(&value)
            );
            if let Some(tx) = event_tx {
                publish_event(
                    &tx,
                    AACPEvent::ControlCommand(ControlCommandStatus { identifier, value }),
                )
                .await;
            }
        } else {
            error!("Unknown Control Command identifier: {identifier_byte:#04x}");
        }
    }

    pub(super) async fn handle_ear_detection(&self, packet: &[u8]) {
        if packet.len() != 8 {
            error!(
                "Ear Detection packet has invalid length: {} bytes",
                packet.len()
            );
            return;
        }

        let primary_status = packet[6];
        let secondary_status = packet[7];
        let Some(primary) = EarDetectionStatus::from_u8(primary_status) else {
            error!("Unknown ear detection status: {primary_status:#04x}");
            return;
        };
        let Some(secondary) = EarDetectionStatus::from_u8(secondary_status) else {
            error!("Unknown ear detection status: {secondary_status:#04x}");
            return;
        };
        let statuses = vec![primary, secondary];
        let (previous_statuses, new_statuses, event_tx) = {
            let mut state = self.state.lock().await;
            let previous_statuses = std::mem::replace(&mut state.ear_detection_status, statuses);
            state.old_ear_detection_status = previous_statuses.clone();
            (
                previous_statuses,
                state.ear_detection_status.clone(),
                state.event_tx.clone(),
            )
        };

        if let Some(tx) = event_tx {
            debug!(
                "Sending Ear Detection event: old: {previous_statuses:?}, new: {new_statuses:?}"
            );
            publish_event(
                &tx,
                AACPEvent::EarDetection(previous_statuses, new_statuses.clone()),
            )
            .await;
        }
        info!("Received Ear Detection Status: {new_statuses:?}");
    }

    pub(super) async fn handle_conversation_awareness(&self, packet: &[u8]) {
        if packet.len() == 10 {
            let status = packet[9];
            let event_tx = {
                let mut state = self.state.lock().await;
                state.conversational_awareness_status = status;
                state.event_tx.clone()
            };
            if let Some(tx) = event_tx {
                publish_event(&tx, AACPEvent::ConversationalAwareness(status)).await;
            }
            info!("Received Conversation Awareness: {status}");
        } else {
            info!(
                "Received Conversation Awareness packet with unexpected length: {}",
                packet.len()
            );
        }
    }

    pub(super) async fn handle_information(&self, payload: &[u8]) {
        if payload.len() < 4 {
            error!("Information packet too short: {} bytes", payload.len());
            return;
        }
        let Ok(strings) = parse_information_fields(payload) else {
            error!("Information packet has an invalid string schema");
            return;
        };
        // Drain into an iterator to move strings instead of cloning them
        let mut fields = strings.into_iter();
        let info_data = AirPodsInformation {
            name: fields.next().unwrap_or_default(),
            model_number: fields.next().unwrap_or_default(),
            manufacturer: fields.next().unwrap_or_default(),
            serial_number: fields.next().unwrap_or_default(),
            version1: fields.next().unwrap_or_default(),
            version2: fields.next().unwrap_or_default(),
            hardware_revision: fields.next().unwrap_or_default(),
            updater_identifier: fields.next().unwrap_or_default(),
            left_serial_number: fields.next().unwrap_or_default(),
            right_serial_number: fields.next().unwrap_or_default(),
            version3: fields.next().unwrap_or_default(),
            le_keys: AirPodsLEKeys {
                irk: String::new(),
                enc_key: String::new(),
            },
        };
        let airpods_mac = self.state.lock().await.airpods_mac;
        if let Some(mac) = airpods_mac {
            let mac_str = mac.to_string();
            let persist_mac = mac_str.clone();
            let persist_info = info_data.clone();
            let worker = tokio::task::spawn_blocking(move || {
                update_devices(|devices| {
                    let device_data =
                        devices
                            .entry(persist_mac.clone())
                            .or_insert_with(|| DeviceData {
                                name: persist_mac.clone(),
                                type_: DeviceType::AirPods,
                                information: None,
                            });
                    device_data.type_ = DeviceType::AirPods;
                    let mut new_info = persist_info;
                    if let Some(DeviceInformation::AirPods(existing)) = &device_data.information {
                        merge_airpods_information(&mut new_info, existing);
                    }
                    if !new_info.name.is_empty() {
                        device_data.name.clone_from(&new_info.name);
                    }
                    device_data.information = Some(DeviceInformation::AirPods(new_info));
                })
            });
            match tokio::time::timeout(std::time::Duration::from_secs(5), worker).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(err))) => error!("Failed to persist AirPods information: {err}"),
                Ok(Err(err)) => error!("AirPods information persistence worker failed: {err}"),
                Err(_) => error!("AirPods information persistence exceeded its deadline"),
            }
        }
        info!(
            "Received AirPods information (model={}, firmware fields present={})",
            info_data.model_number,
            [
                info_data.version1.as_str(),
                info_data.version2.as_str(),
                info_data.version3.as_str()
            ]
            .iter()
            .filter(|value| !value.is_empty())
            .count()
        );
        let event_tx = self.state.lock().await.event_tx.clone();
        if let Some(tx) = event_tx {
            publish_event(&tx, AACPEvent::ModelNumber(info_data.model_number)).await;
        }
    }

    pub(super) async fn handle_proximity_keys_response(&self, payload: &[u8]) {
        if payload.len() < 4 {
            error!(
                "Proximity Keys Response packet too short: {} bytes",
                payload.len()
            );
            return;
        }
        let key_count = payload[2] as usize;
        debug!("Proximity Keys Response contains {key_count} keys.");
        let mut offset = 3;
        let mut keys: Vec<(ProximityKeyType, [u8; 16])> = Vec::with_capacity(key_count);
        for _ in 0..key_count {
            if payload.len().saturating_sub(offset) < 4 {
                error!("Proximity Keys Response truncated in key header at offset {offset}");
                return;
            }
            let key_type = payload[offset];
            let key_length = payload[offset + 2] as usize;
            offset += 4;
            if offset + key_length > payload.len() {
                error!("Proximity Keys Response truncated in key data at offset {offset}");
                return;
            }
            let Some(parsed_type) = ProximityKeyType::from_u8(key_type) else {
                error!("Unknown proximity key type: {key_type:#04x}");
                return;
            };
            if key_length != 16 {
                error!(
                    "Rejecting {parsed_type:?} with invalid length {key_length}; expected 16 bytes"
                );
                return;
            }
            if keys.iter().any(|(existing, _)| *existing == parsed_type) {
                error!("Duplicate proximity key type: {parsed_type:?}");
                return;
            }
            let key_data = payload[offset..offset + key_length]
                .try_into()
                .expect("validated proximity key length");
            keys.push((parsed_type, key_data));
            offset += key_length;
        }
        if offset != payload.len() {
            error!("Proximity Keys Response has trailing bytes");
            return;
        }
        info!("Received {} validated proximity key(s)", keys.len());
        let airpods_mac = self.state.lock().await.airpods_mac;
        if let Some(mac) = airpods_mac {
            let mac_str = mac.to_string();
            let persist_mac = mac_str.clone();
            let persist_keys = keys;
            let worker = tokio::task::spawn_blocking(move || {
                update_devices(|devices| {
                    let device_data =
                        devices
                            .entry(persist_mac.clone())
                            .or_insert_with(|| DeviceData {
                                name: persist_mac.clone(),
                                type_: DeviceType::AirPods,
                                information: None,
                            });
                    device_data.type_ = DeviceType::AirPods;
                    // Ensure AirPodsInformation exists so keys are never dropped
                    let airpods_info = if let Some(DeviceInformation::AirPods(info)) =
                        &mut device_data.information
                    {
                        info
                    } else {
                        device_data.information =
                            Some(DeviceInformation::AirPods(AirPodsInformation {
                                name: device_data.name.clone(),
                                model_number: String::new(),
                                manufacturer: String::new(),
                                serial_number: String::new(),
                                version1: String::new(),
                                version2: String::new(),
                                hardware_revision: String::new(),
                                updater_identifier: String::new(),
                                left_serial_number: String::new(),
                                right_serial_number: String::new(),
                                version3: String::new(),
                                le_keys: AirPodsLEKeys {
                                    irk: String::new(),
                                    enc_key: String::new(),
                                },
                            }));
                        if let Some(DeviceInformation::AirPods(info)) = &mut device_data.information
                        {
                            info
                        } else {
                            unreachable!()
                        }
                    };
                    for (key_type, key_data) in &persist_keys {
                        match key_type {
                            ProximityKeyType::Irk => {
                                airpods_info.le_keys.irk = hex::encode(key_data);
                            }
                            ProximityKeyType::EncKey => {
                                airpods_info.le_keys.enc_key = hex::encode(key_data);
                            }
                        }
                    }
                })
            });
            match tokio::time::timeout(std::time::Duration::from_secs(5), worker).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(err))) => error!(
                    "Failed to persist proximity keys for {}: {err}",
                    log_device_label(&mac_str)
                ),
                Ok(Err(err)) => error!("Proximity-key persistence worker failed: {err}"),
                Err(_) => error!("Proximity-key persistence exceeded its deadline"),
            }
        }
    }

    pub(super) async fn handle_audio_source(&self, payload: &[u8]) {
        if payload.len() != 9 {
            error!(
                "Audio Source packet has invalid length: {} bytes",
                payload.len()
            );
            return;
        }
        let mac = format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            payload[7], payload[6], payload[5], payload[4], payload[3], payload[2]
        );
        let Some(typ) = AudioSourceType::from_u8(payload[8]) else {
            error!("Unknown Audio Source type: {:#04x}", payload[8]);
            return;
        };
        let audio_source = AudioSource { mac, r#type: typ };
        let (event_tx, audio_source_state) = {
            let mut state = self.state.lock().await;
            state.audio_source_generation = state.audio_source_generation.wrapping_add(1);
            state.audio_source = Some(audio_source.clone());
            confirm_ownership_waiters(&mut state);
            (state.event_tx.clone(), state.audio_source.clone())
        };
        if let Some(tx) = event_tx {
            publish_event(&tx, AACPEvent::AudioSource(audio_source)).await;
        }
        info!("Received AirPods audio-source state: {typ:?}");
        debug!("Full AirPods audio-source report: {audio_source_state:?}");
    }

    pub(super) async fn handle_connected_devices(&self, payload: &[u8]) {
        if payload.len() < 5 {
            error!(
                "Connected Devices packet too short: {} bytes",
                payload.len()
            );
            return;
        }
        let count = payload[4] as usize;
        const CONNECTED_DEVICE_LIST_OFFSET: usize = 5;
        const CONNECTED_DEVICE_ENTRY_LEN: usize = 8;
        let Some(expected_len) = count
            .checked_mul(CONNECTED_DEVICE_ENTRY_LEN)
            .and_then(|len| len.checked_add(CONNECTED_DEVICE_LIST_OFFSET))
        else {
            error!("Connected Devices entry count overflow");
            return;
        };
        if payload.len() != expected_len {
            error!(
                "Connected Devices packet length mismatch: expected {expected_len}, got {}",
                payload.len()
            );
            return;
        }
        let mut devices = Vec::with_capacity(count);
        for i in 0..count {
            let base = CONNECTED_DEVICE_LIST_OFFSET + i * CONNECTED_DEVICE_ENTRY_LEN;
            let mac = format!(
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                payload[base],
                payload[base + 1],
                payload[base + 2],
                payload[base + 3],
                payload[base + 4],
                payload[base + 5]
            );
            let info1 = payload[base + 6];
            let info2 = payload[base + 7];
            devices.push(ConnectedDevice {
                mac,
                info1,
                info2,
                r#type: None,
            });
        }
        let (previous_devices, new_devices, event_tx) = {
            let mut state = self.state.lock().await;
            let previous_devices = std::mem::replace(&mut state.connected_devices, devices);
            state.old_connected_devices = previous_devices.clone();
            (
                previous_devices,
                state.connected_devices.clone(),
                state.event_tx.clone(),
            )
        };
        if let Some(tx) = event_tx {
            publish_event(
                &tx,
                AACPEvent::ConnectedDevices(previous_devices, new_devices.clone()),
            )
            .await;
        }
        debug!("Received {} connected-device record(s)", new_devices.len());
    }

    pub(super) async fn handle_smart_routing_response(&self, payload: &[u8]) {
        if payload.len() < 2 {
            error!(
                "Smart Routing Response packet too short: {} bytes",
                payload.len()
            );
            return;
        }
        let body = &payload[2..];
        debug!("Received Smart Routing Response ({} bytes)", body.len());
        if contains_protocol_token(body, b"SetOwnershipToFalse") {
            info!("Received OwnershipToFalse request");
            let event_tx = self.state.lock().await.event_tx.clone();
            if let Some(tx) = event_tx {
                publish_event(&tx, AACPEvent::OwnershipToFalseRequest).await;
            }
        }
    }

    pub(super) async fn handle_stem_press(&self, payload: &[u8]) {
        if payload.len() != 4 {
            error!("Stem Press packet has invalid length: {}", payload.len());
            return;
        }
        let Some(press) = super::StemPressType::from_u8(payload[2]) else {
            error!("Unknown Stem Press type: {:#04x}", payload[2]);
            return;
        };
        let Some(bud) = super::StemPressBudType::from_u8(payload[3]) else {
            error!("Unknown Stem Press bud: {:#04x}", payload[3]);
            return;
        };
        let event_tx = self.state.lock().await.event_tx.clone();
        if let Some(tx) = event_tx {
            publish_event(&tx, AACPEvent::StemPress(press, bud)).await;
        }
        debug!("Received validated Stem Press: {press:?} on {bud:?}");
    }
}

fn merge_nonempty(target: &mut String, existing: &str) {
    if target.is_empty() {
        target.push_str(existing);
    }
}

fn parse_information_fields(payload: &[u8]) -> Result<Vec<String>, &'static str> {
    // The first two bytes are opcode/reserved. The following length/prefix segment
    // ends at NUL and is not a device-information field.
    let data = payload.get(2..).ok_or("missing information prefix")?;
    let prefix_end = data
        .iter()
        .position(|byte| *byte == 0)
        .ok_or("unterminated information prefix")?;
    let mut strings = Vec::new();
    for bytes in data[prefix_end + 1..]
        .split(|byte| *byte == 0)
        .filter(|bytes| !bytes.is_empty())
    {
        let value = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8")?;
        strings.push(value.to_string());
    }
    if strings.len() < 4 {
        return Err("missing required information fields");
    }
    strings.remove(0); // protocol metadata string preceding name/model/manufacturer
    Ok(strings)
}

fn merge_airpods_information(target: &mut AirPodsInformation, existing: &AirPodsInformation) {
    merge_nonempty(&mut target.name, &existing.name);
    merge_nonempty(&mut target.model_number, &existing.model_number);
    merge_nonempty(&mut target.manufacturer, &existing.manufacturer);
    merge_nonempty(&mut target.serial_number, &existing.serial_number);
    merge_nonempty(&mut target.version1, &existing.version1);
    merge_nonempty(&mut target.version2, &existing.version2);
    merge_nonempty(&mut target.hardware_revision, &existing.hardware_revision);
    merge_nonempty(&mut target.updater_identifier, &existing.updater_identifier);
    merge_nonempty(&mut target.left_serial_number, &existing.left_serial_number);
    merge_nonempty(
        &mut target.right_serial_number,
        &existing.right_serial_number,
    );
    merge_nonempty(&mut target.version3, &existing.version3);
    target.le_keys = existing.le_keys.clone();
}

fn contains_protocol_token(data: &[u8], token: &[u8]) -> bool {
    data.windows(token.len()).enumerate().any(|(start, value)| {
        if value != token {
            return false;
        }
        let is_token_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        let left_ok = start == 0 || !is_token_byte(data[start - 1]);
        let end = start + token.len();
        let right_ok = end == data.len() || !is_token_byte(data[end]);
        left_ok && right_ok
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bluetooth::aacp::{StemPressBudType, StemPressType, opcodes};

    #[tokio::test]
    async fn connected_devices_rejects_short_counted_payload() {
        let manager = AACPManager::new();

        manager
            .handle_connected_devices(&[opcodes::CONNECTED_DEVICES, 0x00, 0x01, 0x00, 0x00, 0xAA])
            .await;

        assert!(manager.state.lock().await.connected_devices.is_empty());
    }

    #[tokio::test]
    async fn connected_devices_uses_protocol_count_offset() {
        let manager = AACPManager::new();
        manager
            .handle_connected_devices(&[
                opcodes::CONNECTED_DEVICES,
                0x00,
                0x00,
                0x00,
                0x01,
                0x11,
                0x22,
                0x33,
                0x44,
                0x55,
                0x66,
                0xA0,
                0xB0,
            ])
            .await;

        let state = manager.state.lock().await;
        assert_eq!(state.connected_devices.len(), 1);
        assert_eq!(state.connected_devices[0].mac, "11:22:33:44:55:66");
        assert_eq!(state.connected_devices[0].info1, 0xA0);
    }

    #[tokio::test]
    async fn smart_routing_rejects_short_payload() {
        let manager = AACPManager::new();

        manager
            .handle_smart_routing_response(&[opcodes::SMART_ROUTING_RESP])
            .await;

        assert!(!manager.state.lock().await.owns);
    }

    #[tokio::test]
    async fn unknown_ear_status_is_non_destructive() {
        let manager = AACPManager::new();
        manager.state.lock().await.ear_detection_status =
            vec![EarDetectionStatus::InEar, EarDetectionStatus::InEar];

        manager
            .handle_ear_detection(&[0x04, 0x00, 0x04, 0x00, 0x06, 0x00, 0xFF, 0x00])
            .await;

        assert_eq!(
            manager.state.lock().await.ear_detection_status,
            vec![EarDetectionStatus::InEar, EarDetectionStatus::InEar]
        );
    }

    #[tokio::test]
    async fn stem_press_parser_emits_only_typed_valid_vector() {
        let manager = AACPManager::new();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        manager.set_event_channel(event_tx).await;

        manager
            .handle_stem_press(&[opcodes::STEM_PRESS, 0x00, 0x06, 0x02])
            .await;
        assert!(matches!(
            event_rx.try_recv(),
            Ok(AACPEvent::StemPress(
                StemPressType::DoublePress,
                StemPressBudType::Right
            ))
        ));

        manager
            .handle_stem_press(&[opcodes::STEM_PRESS, 0x00, 0xFF, 0x02])
            .await;
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn control_subscriber_coalesces_to_latest_confirmed_state() {
        let manager = AACPManager::new();
        let mut subscriber = manager
            .subscribe_to_control_command(ControlCommandIdentifiers::OwnsConnection)
            .await;

        for value in 0_u8..=200 {
            manager
                .handle_control_command(&[
                    opcodes::CONTROL_COMMAND,
                    0x00,
                    ControlCommandIdentifiers::OwnsConnection as u8,
                    value,
                    0x00,
                    0x00,
                    0x00,
                ])
                .await;
        }

        subscriber.changed().await.expect("latest control state");
        assert_eq!(subscriber.borrow_and_update().as_deref(), Some(&[200][..]));
    }

    #[tokio::test]
    async fn full_event_queue_applies_backpressure_without_dropping_state() {
        let manager = AACPManager::new();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(1);
        manager.set_event_channel(event_tx).await;
        manager
            .handle_battery_info(&[
                opcodes::BATTERY_INFO,
                0x00,
                0x01,
                0x04,
                0x00,
                25,
                0x02,
                0x00,
            ])
            .await;

        let blocked_manager = manager.clone();
        let mut blocked = tokio::spawn(async move {
            blocked_manager
                .handle_battery_info(&[
                    opcodes::BATTERY_INFO,
                    0x00,
                    0x01,
                    0x04,
                    0x00,
                    75,
                    0x02,
                    0x00,
                ])
                .await;
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut blocked)
                .await
                .is_err(),
            "second publisher must wait for bounded queue capacity"
        );

        assert!(matches!(
            event_rx.recv().await,
            Some(AACPEvent::BatteryInfo(ref batteries)) if batteries[0].level == 25
        ));
        blocked.await.expect("blocked publisher");
        assert!(matches!(
            event_rx.recv().await,
            Some(AACPEvent::BatteryInfo(ref batteries)) if batteries[0].level == 75
        ));
    }

    #[test]
    fn smart_routing_token_requires_field_boundaries() {
        assert!(contains_protocol_token(
            b"\x01SetOwnershipToFalse\x00",
            b"SetOwnershipToFalse"
        ));
        assert!(!contains_protocol_token(
            b"NotSetOwnershipToFalseYet",
            b"SetOwnershipToFalse"
        ));
    }

    #[test]
    fn information_parser_matches_cross_platform_wire_layout() {
        let payload = [
            0x1D, 0x00, 0x7F, 0x00, b'm', b'e', b't', b'a', 0x00, b'P', b'o', b'd', b's', 0x00,
            b'A', b'3', b'0', b'4', b'7', 0x00, b'A', b'p', b'p', b'l', b'e', 0x00,
        ];

        assert_eq!(
            parse_information_fields(&payload).expect("information fields"),
            ["Pods", "A3047", "Apple"]
        );
        let mut invalid = payload;
        invalid[9] = 0xFF;
        assert!(parse_information_fields(&invalid).is_err());
    }
}
