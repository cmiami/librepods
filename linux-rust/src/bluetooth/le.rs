#![allow(clippy::too_many_lines)]

use crate::bluetooth::aacp::BatteryStatus;
use crate::devices::enums::{DeviceData, DeviceInformation, DeviceType};
use crate::ui::tray::MyTray;
use crate::utils::{
    ah, load_device_preferences, load_devices, log_device_label, mark_recent_auto_connect,
    should_throttle_connect_attempt,
};
use aes::Aes128;
use aes::cipher::{Block, BlockDecrypt, KeyInit};
use bluer::{Adapter, Address, Session};
use log::{debug, info, trace, warn};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;

mod source;
pub use source::AdvertisementSourceKind;

const APPLE_MANUFACTURER_ID: u16 = 76;
const CONTINUITY_PROXIMITY_TYPE: u8 = 0x07;
const CONTINUITY_HEADER_LEN: usize = 2;
const PROXIMITY_PAIRING_PAYLOAD_LEN: usize = 25;
const PROXIMITY_PUBLIC_PAYLOAD_LEN: usize = 9;
const ENCRYPTED_PAYLOAD_LEN: usize = 16;
const PUBLIC_STATUS_INDEX: usize = 3;
const PUBLIC_CONNECTION_STATE_INDEX: usize = 8;
const DECRYPTED_LEFT_INDEX: usize = 1;
const DECRYPTED_RIGHT_INDEX: usize = 2;
const DECRYPTED_CASE_INDEX: usize = 3;
const DISCONNECTED_BATTERY: i32 = 0xFF;
const CHARGING_FLAG: u8 = 0x80;
const BATTERY_LEVEL_MASK: u8 = 0x7F;
const CONNECTION_STATE_DISCONNECTED: u8 = 0x00;
const VERIFIED_ADDRESS_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
// A negative RPA match can become stale as soon as a newly connected device
// persists its IRK. Keep misses short-lived so key enrollment does not leave
// auto-connect disabled for half an hour.
const FAILED_ADDRESS_CACHE_TTL: Duration = Duration::from_secs(5);
const AUTO_CONNECT_COOLDOWN: Duration = Duration::from_secs(30);
const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(8);
const LE_EVENT_QUEUE_CAPACITY: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoConnectPolicy {
    /// Reject weak/distant advertisements to avoid stealing audio across rooms.
    pub minimum_rssi: i16,
    /// Require a saved encryption key so the private battery block is available.
    ///
    /// AirPods proximity advertisements do not carry an integrity tag. AES block
    /// decryption is therefore not sender authentication; identity evidence
    /// comes from an IRK/RPA match or a remembered stable Bluetooth address.
    pub require_saved_encryption_key: bool,
}

impl Default for AutoConnectPolicy {
    fn default() -> Self {
        Self {
            minimum_rssi: -70,
            require_saved_encryption_key: true,
        }
    }
}

impl AutoConnectPolicy {
    fn permits(self, rssi: Option<i16>, has_saved_encryption_key: bool) -> bool {
        let strong_enough = rssi.is_some_and(|value| value >= self.minimum_rssi);
        strong_enough && (!self.require_saved_encryption_key || has_saved_encryption_key)
    }
}

#[derive(Debug)]
struct AirPodsAdvertisement {
    public: [u8; PROXIMITY_PUBLIC_PAYLOAD_LEN],
    private: Option<[u8; ENCRYPTED_PAYLOAD_LEN]>,
}

#[derive(Debug)]
struct EarAdvertisementStatus {
    is_left_in_ear: bool,
    is_right_in_ear: bool,
    is_one_pod_in_case: bool,
    are_both_pods_in_case: bool,
    is_this_pod_in_case: bool,
    primary_left: bool,
}

fn parse_battery_component(raw: u8) -> Option<(u8, BatteryStatus)> {
    if i32::from(raw) == DISCONNECTED_BATTERY {
        return None;
    }
    let charging = raw & CHARGING_FLAG != 0;
    let level = raw & BATTERY_LEVEL_MASK;
    if level > 100 {
        return None;
    }
    let status = if charging {
        BatteryStatus::Charging
    } else {
        BatteryStatus::NotCharging
    };
    Some((level, status))
}

fn decrypt(key: &[u8; 16], data: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new(&(*key).into());
    let mut block = Block::<Aes128>::from(*data);
    cipher.decrypt_block(&mut block);
    block.into()
}

fn battery_status_or_disconnected(parsed: Option<(u8, BatteryStatus)>) -> BatteryStatus {
    parsed.map_or(BatteryStatus::Disconnected, |(_, status)| status)
}

fn battery_component_text(parsed: Option<(u8, BatteryStatus)>) -> String {
    parsed.map_or_else(
        || "disconnected".to_string(),
        |(level, status)| format!("{level}% ({status:?})"),
    )
}

fn proximity_pairing_payload(data: &HashMap<u16, Vec<u8>>) -> Option<&[u8]> {
    let apple_data = data.get(&APPLE_MANUFACTURER_ID)?;
    let mut cursor = apple_data.as_slice();

    while cursor.len() >= CONTINUITY_HEADER_LEN {
        let message_type = cursor[0];
        let message_len = cursor[1] as usize;
        let message_total_len = CONTINUITY_HEADER_LEN + message_len;

        if cursor.len() < message_total_len {
            if message_type == CONTINUITY_PROXIMITY_TYPE {
                warn!(
                    "Ignoring malformed AirPods proximity payload: type=0x{message_type:02x}, len={message_len}, available={}",
                    cursor.len().saturating_sub(CONTINUITY_HEADER_LEN)
                );
            } else {
                trace!(
                    "Ignoring non-AirPods Apple continuity payload: type=0x{message_type:02x}, len={message_len}, available={}",
                    cursor.len().saturating_sub(CONTINUITY_HEADER_LEN)
                );
            }
            return None;
        }

        let payload = &cursor[CONTINUITY_HEADER_LEN..message_total_len];
        if message_type == CONTINUITY_PROXIMITY_TYPE
            && payload.len() == PROXIMITY_PAIRING_PAYLOAD_LEN
        {
            return Some(payload);
        }

        cursor = &cursor[message_total_len..];
    }

    if !cursor.is_empty() {
        trace!(
            "Ignoring trailing malformed Apple continuity byte: {}",
            hex::encode(cursor)
        );
    }

    None
}

fn parse_airpods_advertisement(
    data: &HashMap<u16, Vec<u8>>,
    enc_key: Option<[u8; ENCRYPTED_PAYLOAD_LEN]>,
) -> Option<AirPodsAdvertisement> {
    let payload = proximity_pairing_payload(data)?;
    let public = payload[..PROXIMITY_PUBLIC_PAYLOAD_LEN].try_into().ok()?;
    let private = enc_key.map(|key| {
        let encrypted = payload[payload.len() - ENCRYPTED_PAYLOAD_LEN..]
            .try_into()
            .expect("proximity payload length guarantees encrypted tail length");
        decrypt(&key, encrypted)
    });

    Some(AirPodsAdvertisement { public, private })
}

fn decode_ear_status(
    public_payload: &[u8; PROXIMITY_PUBLIC_PAYLOAD_LEN],
) -> EarAdvertisementStatus {
    let status = public_payload[PUBLIC_STATUS_INDEX];
    let primary_left = status & (1 << 5) != 0;
    let values_flipped = !primary_left;
    let is_this_pod_in_case = status & (1 << 6) != 0;
    let pod_specific_values_flipped = values_flipped ^ is_this_pod_in_case;

    let (is_left_in_ear, is_right_in_ear) = if pod_specific_values_flipped {
        (status & (1 << 3) != 0, status & (1 << 1) != 0)
    } else {
        (status & (1 << 1) != 0, status & (1 << 3) != 0)
    };

    EarAdvertisementStatus {
        is_left_in_ear,
        is_right_in_ear,
        is_one_pod_in_case: status & (1 << 4) != 0,
        are_both_pods_in_case: status & (1 << 2) != 0,
        is_this_pod_in_case,
        primary_left,
    }
}

fn verify_rpa(addr: &str, irk: &[u8; 16]) -> bool {
    let rpa: Vec<u8> = match addr
        .split(':')
        .map(|s| u8::from_str_radix(s, 16))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(bytes) => bytes.into_iter().rev().collect(),
        Err(_) => return false,
    };
    if rpa.len() != 6 {
        return false;
    }
    let Some(prand): Option<[u8; 3]> = rpa[3..6].try_into().ok() else {
        return false;
    };
    let Some(hash): Option<[u8; 3]> = rpa[0..3].try_into().ok() else {
        return false;
    };
    let computed_hash = ah(irk, &prand);
    trace!("Verifying RPA: addr={addr}, hash={hash:?}, computed_hash={computed_hash:?}");
    hash == computed_hash
}

fn remembered_airpods_mac_for_address(
    addr_str: &str,
    all_devices: &HashMap<String, DeviceData>,
) -> Option<String> {
    all_devices
        .iter()
        .find(|(airpods_mac, device_data)| {
            device_data.type_ == DeviceType::AirPods && airpods_mac.eq_ignore_ascii_case(addr_str)
        })
        .map(|(airpods_mac, _)| airpods_mac.clone())
}

async fn resolve_device_match(
    addr: Address,
    verified_macs: &Arc<RwLock<HashMap<Address, TimedValue<String>>>>,
    failed_macs: &Arc<RwLock<HashMap<Address, Instant>>>,
) -> (Option<String>, Option<[u8; 16]>, bool) {
    let all_devices = load_devices();
    let addr_str = addr.to_string();
    prune_address_caches(verified_macs, failed_macs).await;

    if let Some(airpods_mac) = remembered_airpods_mac_for_address(&addr_str, &all_devices) {
        trace!("Matched remembered AirPods stable address {addr_str}");
        return (
            Some(airpods_mac.clone()),
            airpods_enc_key(&all_devices, &airpods_mac),
            false,
        );
    }

    let matched_airpods_mac = {
        let verified_read = verified_macs.read().await;
        if let Some(entry) = verified_read.get(&addr) {
            Some(entry.value.clone())
        } else {
            drop(verified_read);
            let failed_read = failed_macs.read().await;
            if failed_read.contains_key(&addr) {
                None
            } else {
                drop(failed_read);
                trace!("Checking RPA for device: {addr_str}");
                let mut found_mac = None;
                for (airpods_mac, device_data) in all_devices.iter() {
                    if device_data.type_ == DeviceType::AirPods
                        && let Some(DeviceInformation::AirPods(info)) = &device_data.information
                        && let Ok(irk_bytes) = hex::decode(&info.le_keys.irk)
                        && irk_bytes.len() == 16
                    {
                        let Some(irk) = irk_bytes.as_slice().try_into().ok() else {
                            continue;
                        };
                        trace!("Verifying RPA {addr_str} against a remembered AirPods identity");
                        if verify_rpa(&addr_str, &irk) {
                            info!(
                                "Matched an RPA to {} using its saved IRK",
                                log_device_label(airpods_mac)
                            );
                            verified_macs.write().await.insert(
                                addr,
                                TimedValue {
                                    value: airpods_mac.clone(),
                                    seen_at: Instant::now(),
                                },
                            );
                            found_mac = Some(airpods_mac.clone());
                            break;
                        }
                    }
                }

                if found_mac.is_none() {
                    failed_macs.write().await.insert(addr, Instant::now());
                    trace!("Device {addr} did not match any of our irks");
                }

                found_mac
            }
        }
    };

    let matched_enc_key = matched_airpods_mac
        .as_ref()
        .and_then(|mac| airpods_enc_key(&all_devices, mac));

    let rpa_verified = matched_airpods_mac.is_some();
    (matched_airpods_mac, matched_enc_key, rpa_verified)
}

fn airpods_enc_key(
    all_devices: &HashMap<String, DeviceData>,
    mac: &str,
) -> Option<[u8; ENCRYPTED_PAYLOAD_LEN]> {
    all_devices
        .get(mac)
        .and_then(|device_data| match &device_data.information {
            Some(DeviceInformation::AirPods(info)) => Some(info),
            _ => None,
        })
        .and_then(|info| hex::decode(&info.le_keys.enc_key).ok())
        .and_then(|enc_key_bytes: Vec<u8>| {
            if enc_key_bytes.len() == 16 {
                enc_key_bytes.as_slice().try_into().ok()
            } else {
                None
            }
        })
}

async fn process_manufacturer_data(
    context: &AdvertisementPipelineContext,
    addr: Address,
    matched_airpods_mac: &str,
    matched_enc_key: Option<[u8; 16]>,
    rpa_verified: bool,
    data: &HashMap<u16, Vec<u8>>,
    rssi: Option<i16>,
) {
    let addr_str = addr.to_string();
    if let Some(advertisement) = parse_airpods_advertisement(data, matched_enc_key) {
        if advertisement.private.is_some() {
            trace!("Decoded private battery data using the remembered AirPods encryption key");
        } else {
            trace!(
                "AirPods advertisement from {addr_str} has public status data but no saved encryption key for its private battery block"
            );
        }

        let connection_state = advertisement.public[PUBLIC_CONNECTION_STATE_INDEX];
        let ear_status = decode_ear_status(&advertisement.public);
        trace!(
            "AirPods public status from {addr_str}: status=0b{:08b}, connection_state={connection_state}, rssi={rssi:?}, primary_left={}, this_pod_in_case={}, one_pod_in_case={}, both_pods_in_case={}",
            advertisement.public[PUBLIC_STATUS_INDEX],
            ear_status.primary_left,
            ear_status.is_this_pod_in_case,
            ear_status.is_one_pod_in_case,
            ear_status.are_both_pods_in_case
        );

        let preferences = load_device_preferences();
        let auto_connect = preferences
            .get(matched_airpods_mac)
            .map(|prefs| prefs.auto_connect)
            .unwrap_or(false);
        debug!("Auto-connect preference for {matched_airpods_mac}: {auto_connect}");
        // The user-facing preference explicitly promises in-ear activation.
        // Opening a case or removing a bud without wearing it must not mutate
        // Bluetooth/audio state.
        let should_trigger_connect = ear_status.is_left_in_ear || ear_status.is_right_in_ear;

        let policy_permits = context
            .auto_connect_policy
            .permits(rssi, advertisement.private.is_some());

        if auto_connect && should_trigger_connect && policy_permits {
            if airpods_connected_locally(&context.adapter, matched_airpods_mac).await {
                trace!(
                    "Skipping auto-connect for {matched_airpods_mac}: already connected locally"
                );
            } else {
                let reason = if connection_state == CONNECTION_STATE_DISCONNECTED {
                    if rpa_verified {
                        "IRK-verified in-ear LE advertisement".to_string()
                    } else {
                        "remembered-address in-ear LE advertisement".to_string()
                    }
                } else {
                    let identity_evidence = if rpa_verified {
                        "IRK-verified"
                    } else {
                        "remembered-address"
                    };
                    format!(
                        "{identity_evidence} in-ear LE advertisement with non-local connection state {connection_state}"
                    )
                };
                let matched_airpods_mac = matched_airpods_mac.to_string();
                let connecting_macs = Arc::clone(&context.connecting_macs);
                let adapter = context.adapter.clone();
                trigger_airpods_connect(&matched_airpods_mac, &reason, connecting_macs, adapter)
                    .await;
            }
        } else {
            info!(
                "Skipping auto-connect for {} (enabled: {auto_connect}, in_ear: {should_trigger_connect}, policy_permits: {policy_permits}, rssi: {rssi:?}, saved_encryption_key: {})",
                log_device_label(matched_airpods_mac),
                advertisement.private.is_some()
            );
        }

        let Some(decrypted) = advertisement.private else {
            return;
        };

        let is_flipped = !ear_status.primary_left;

        let left_byte_index = if is_flipped {
            DECRYPTED_RIGHT_INDEX
        } else {
            DECRYPTED_LEFT_INDEX
        };
        let right_byte_index = if is_flipped {
            DECRYPTED_LEFT_INDEX
        } else {
            DECRYPTED_RIGHT_INDEX
        };

        let left_raw = decrypted[left_byte_index];
        let right_raw = decrypted[right_byte_index];
        let case_raw = decrypted[DECRYPTED_CASE_INDEX];

        let left_parsed = parse_battery_component(left_raw);
        let right_parsed = parse_battery_component(right_raw);
        let case_parsed = parse_battery_component(case_raw);

        if let Some(handle) = &context.tray_handle {
            handle
                .update(|tray: &mut MyTray| {
                    if tray.active_device_mac.as_deref() != Some(matched_airpods_mac) {
                        return;
                    }
                    tray.battery_l = left_parsed.map(|(level, _)| level);
                    tray.battery_l_status = Some(battery_status_or_disconnected(left_parsed));
                    tray.battery_r = right_parsed.map(|(level, _)| level);
                    tray.battery_r_status = Some(battery_status_or_disconnected(right_parsed));
                    tray.battery_c = case_parsed.map(|(level, _)| level);
                    tray.battery_c_status = Some(battery_status_or_disconnected(case_parsed));
                })
                .await;
        }

        trace!(
            "Battery status: Left: {}, Right: {}, Case: {}, InEar: L:{} R:{}",
            battery_component_text(left_parsed),
            battery_component_text(right_parsed),
            battery_component_text(case_parsed),
            ear_status.is_left_in_ear,
            ear_status.is_right_in_ear
        );
    }
}

async fn airpods_connected_locally(adapter: &Adapter, matched_airpods_mac: &str) -> bool {
    let Ok(target_addr) = Address::from_str(matched_airpods_mac) else {
        return false;
    };
    let Ok(device) = adapter.device(target_addr) else {
        return false;
    };
    device.is_connected().await.unwrap_or(false)
}

async fn trigger_airpods_connect(
    matched_airpods_mac: &str,
    reason: &str,
    connecting_macs: Arc<Mutex<HashSet<String>>>,
    adapter: Adapter,
) {
    let connect_key = matched_airpods_mac.to_string();
    let mut cm = connecting_macs.lock().await;
    if cm.contains(&connect_key) {
        info!(
            "Already connecting to {}, skipping duplicate trigger ({reason}).",
            log_device_label(matched_airpods_mac)
        );
        return;
    }
    if should_throttle_connect_attempt(matched_airpods_mac, AUTO_CONNECT_COOLDOWN) {
        info!(
            "Recently attempted auto-connect for {}, skipping duplicate trigger ({reason}).",
            log_device_label(matched_airpods_mac)
        );
        return;
    }
    cm.insert(connect_key.clone());
    mark_recent_auto_connect(matched_airpods_mac);
    info!(
        "AirPods are disconnected; attempting to connect to {} ({reason})",
        log_device_label(matched_airpods_mac)
    );
    drop(cm);

    let matched_airpods_mac = matched_airpods_mac.to_string();
    let reason = reason.to_string();
    tokio::spawn(async move {
        let result = async {
            let target_addr =
                Address::from_str(&matched_airpods_mac).map_err(|err| err.to_string())?;
            let device = adapter.device(target_addr).map_err(|err| err.to_string())?;
            match tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT, device.connect()).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(err.to_string()),
                Err(_) => Err(format!(
                    "timed out after {}s",
                    CONNECT_ATTEMPT_TIMEOUT.as_secs()
                )),
            }
        }
        .await;

        match result {
            Ok(()) => info!(
                "Successfully connected to AirPods {} ({reason})",
                log_device_label(&matched_airpods_mac)
            ),
            Err(err) => {
                info!(
                    "Failed to connect to AirPods {} ({reason}): {err}",
                    log_device_label(&matched_airpods_mac)
                );
            }
        }

        connecting_macs.lock().await.remove(&connect_key);
    });
}

async fn process_advertisement_event(
    context: &AdvertisementPipelineContext,
    event: source::AdvertisementEvent,
) {
    if proximity_pairing_payload(&event.manufacturer_data).is_none() {
        trace!(
            "Ignoring Apple manufacturer advertisement from {} without AirPods proximity payload",
            event.address
        );
        return;
    }

    let (matched_airpods_mac, matched_enc_key, rpa_verified) =
        resolve_device_match(event.address, &context.verified_macs, &context.failed_macs).await;

    let Some(matched_airpods_mac) = matched_airpods_mac else {
        trace!(
            "Ignoring AirPods-shaped advertisement from {}; it did not match a remembered AirPods identity",
            event.address
        );
        return;
    };

    trace!(
        "Processing AirPods advertisement from {} via {} for {}",
        event.address, context.source_kind, matched_airpods_mac
    );
    process_manufacturer_data(
        context,
        event.address,
        &matched_airpods_mac,
        matched_enc_key,
        rpa_verified,
        &event.manufacturer_data,
        event.rssi,
    )
    .await;
}

#[derive(Clone)]
struct AdvertisementPipelineContext {
    adapter: Adapter,
    source_kind: AdvertisementSourceKind,
    verified_macs: Arc<RwLock<HashMap<Address, TimedValue<String>>>>,
    failed_macs: Arc<RwLock<HashMap<Address, Instant>>>,
    tray_handle: Option<ksni::Handle<MyTray>>,
    connecting_macs: Arc<Mutex<HashSet<String>>>,
    auto_connect_policy: AutoConnectPolicy,
}

async fn run_airpods_advertisement_pipeline(
    context: AdvertisementPipelineContext,
    shutdown: CancellationToken,
) -> bluer::Result<()> {
    let (events_tx, mut events_rx) = mpsc::channel(LE_EVENT_QUEUE_CAPACITY);
    let source_adapter = context.adapter.clone();
    let source_token = CancellationToken::new();
    let mut source_task = tokio::spawn(source::run(
        source_adapter,
        context.source_kind,
        events_tx,
        source_token.clone(),
    ));

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                source_token.cancel();
                match tokio::time::timeout(Duration::from_secs(3), &mut source_task).await {
                    Ok(Ok(result)) => result?,
                    Ok(Err(error)) => {
                        return Err(bluer::Error::from(std::io::Error::other(error.to_string())));
                    }
                    Err(_) => {
                        source_task.abort();
                        warn!("BLE advertisement source did not stop before its shutdown deadline");
                    }
                }
                return Ok(());
            }
            source_result = &mut source_task => {
                source_token.cancel();
                return source_result
                    .map_err(|error| bluer::Error::from(std::io::Error::other(error.to_string())))?;
            }
            event = events_rx.recv() => {
                let Some(event) = event else {
                    source_token.cancel();
                    let source_result = source_task.await
                        .map_err(|error| bluer::Error::from(std::io::Error::other(error.to_string())))?;
                    source_result?;
                    warn!("BLE advertisement pipeline ended because the source channel closed");
                    return Ok(());
                };
                process_advertisement_event(&context, event).await;
            }
        }
    }
}

#[derive(Clone)]
struct TimedValue<T> {
    value: T,
    seen_at: Instant,
}

async fn prune_address_caches(
    verified_macs: &Arc<RwLock<HashMap<Address, TimedValue<String>>>>,
    failed_macs: &Arc<RwLock<HashMap<Address, Instant>>>,
) {
    let verified_cutoff = Instant::now() - VERIFIED_ADDRESS_CACHE_TTL;
    let failed_cutoff = Instant::now() - FAILED_ADDRESS_CACHE_TTL;
    verified_macs
        .write()
        .await
        .retain(|_, entry| entry.seen_at >= verified_cutoff);
    failed_macs
        .write()
        .await
        .retain(|_, seen_at| *seen_at >= failed_cutoff);
}

pub async fn start_le_service_until_cancelled(
    tray_handle: Option<ksni::Handle<MyTray>>,
    source_kind: AdvertisementSourceKind,
    auto_connect_policy: AutoConnectPolicy,
    shutdown: CancellationToken,
) -> bluer::Result<()> {
    let session = Session::new().await?;
    let adapter = session.default_adapter().await?;
    adapter.set_powered(true).await?;

    let verified_macs: Arc<RwLock<HashMap<Address, TimedValue<String>>>> =
        Arc::new(RwLock::new(HashMap::new()));
    let failed_macs: Arc<RwLock<HashMap<Address, Instant>>> = Arc::new(RwLock::new(HashMap::new()));
    let connecting_macs = Arc::new(Mutex::new(HashSet::<String>::new()));

    info!("Starting LE AirPods service with {source_kind} advertisement source");
    while !shutdown.is_cancelled() {
        let context = AdvertisementPipelineContext {
            adapter: adapter.clone(),
            source_kind,
            verified_macs: Arc::clone(&verified_macs),
            failed_macs: Arc::clone(&failed_macs),
            tray_handle: tray_handle.clone(),
            connecting_macs: Arc::clone(&connecting_macs),
            auto_connect_policy,
        };
        match run_airpods_advertisement_pipeline(context, shutdown.clone()).await {
            Ok(()) => warn!("BLE advertisement pipeline stopped; restarting in 2s"),
            Err(err) => warn!("BLE advertisement pipeline failed: {err}; restarting in 2s"),
        }
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_battery_component_handles_disconnected_and_charging_bits() {
        assert_eq!(parse_battery_component(0xFF), None);
        assert_eq!(parse_battery_component(101), None);
        assert_eq!(parse_battery_component(0x80 | 127), None);
        assert_eq!(
            parse_battery_component(0x85),
            Some((5, BatteryStatus::Charging))
        );
        assert_eq!(
            parse_battery_component(0x05),
            Some((5, BatteryStatus::NotCharging))
        );
    }

    #[test]
    fn parses_proximity_pairing_message_from_continuity_payload() {
        let payload = [
            0x07, 0x19, 0x07, 0x02, 0x20, 0x75, 0xaa, 0x30, 0x01, 0x00, 0x00, 0x45, 0x12, 0x12,
            0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let data = HashMap::from([(APPLE_MANUFACTURER_ID, payload.to_vec())]);

        let proximity_payload = proximity_pairing_payload(&data).expect("proximity payload");

        assert_eq!(proximity_payload.len(), PROXIMITY_PAIRING_PAYLOAD_LEN);
        assert_eq!(proximity_payload[PUBLIC_STATUS_INDEX], 0x75);
    }

    #[test]
    fn parses_public_status_without_private_key() {
        let payload = [
            0x07, 0x19, 0x07, 0x02, 0x20, 0x75, 0xaa, 0x30, 0x01, 0x00, 0x00, 0x45, 0x12, 0x12,
            0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let data = HashMap::from([(APPLE_MANUFACTURER_ID, payload.to_vec())]);

        let advertisement =
            parse_airpods_advertisement(&data, None).expect("airpods advertisement");

        assert_eq!(advertisement.public[PUBLIC_STATUS_INDEX], 0x75);
        assert!(advertisement.private.is_none());
    }

    #[test]
    fn decodes_dual_pod_ear_status_with_primary_orientation() {
        let mut public = [0u8; PROXIMITY_PUBLIC_PAYLOAD_LEN];
        public[PUBLIC_STATUS_INDEX] = 0b0010_0010;

        let status = decode_ear_status(&public);

        assert!(status.primary_left);
        assert!(status.is_left_in_ear);
        assert!(!status.is_right_in_ear);

        public[PUBLIC_STATUS_INDEX] = 0b0000_1000;
        let status = decode_ear_status(&public);

        assert!(!status.primary_left);
        assert!(status.is_left_in_ear);
        assert!(!status.is_right_in_ear);
    }

    #[test]
    fn remembered_airpods_stable_address_matches_without_rpa_resolution() {
        let devices = HashMap::from([(
            "74:77:86:05:08:54".to_string(),
            DeviceData {
                name: "AirPods".to_string(),
                type_: DeviceType::AirPods,
                information: None,
            },
        )]);

        assert_eq!(
            remembered_airpods_mac_for_address("74:77:86:05:08:54", &devices).as_deref(),
            Some("74:77:86:05:08:54")
        );
        assert_eq!(
            remembered_airpods_mac_for_address("74:77:86:05:08:55", &devices),
            None
        );
    }

    #[test]
    fn auto_connect_policy_requires_nearby_saved_encryption_key() {
        let policy = AutoConnectPolicy::default();

        assert!(policy.permits(Some(-55), true));
        assert!(!policy.permits(Some(-80), true));
        assert!(!policy.permits(None, true));
        assert!(!policy.permits(Some(-55), false));
    }
}
