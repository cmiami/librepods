use crate::bluetooth::aacp::ControlCommandIdentifiers;
use crate::bluetooth::aacp::{
    AACPEvent, AACPManager, AirPodsLEKeys, ProximityKeyType, StemPressType,
};
use crate::bluetooth::aacp::{AudioSourceType, BatteryStatus};
use crate::devices::enums::DeviceInformation;
use crate::devices::model_map::AirPodsModel;
use crate::media_controller::{MediaController, TakeoverPauseCommand, TakeoverPauseStatus};
use crate::ui::messages::BluetoothUIMessage;
use crate::ui::messages::DeviceSessionId;
use crate::ui::tray::MyTray;
use crate::utils::{load_app_settings, load_device_preferences, load_devices, log_device_label};
use bluer::Address;
use ksni::Handle;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct TraySessionState {
    session_id: DeviceSessionId,
    device_mac: String,
    model: Option<AirPodsModel>,
    battery_headphone: Option<u8>,
    battery_headphone_status: Option<BatteryStatus>,
    battery_l: Option<u8>,
    battery_l_status: Option<BatteryStatus>,
    battery_r: Option<u8>,
    battery_r_status: Option<BatteryStatus>,
    battery_c: Option<u8>,
    battery_c_status: Option<BatteryStatus>,
    listening_mode: Option<u8>,
    allow_off_option: Option<u8>,
    conversation_detect_enabled: Option<bool>,
    command_tx: tokio::sync::mpsc::UnboundedSender<(ControlCommandIdentifiers, Vec<u8>)>,
    takeover_tx: tokio::sync::mpsc::UnboundedSender<TakeoverPauseCommand>,
    takeover_pause_status: TakeoverPauseStatus,
}

impl TraySessionState {
    fn apply_to(&self, tray: &mut MyTray) {
        tray.active_device_mac = Some(self.device_mac.clone());
        tray.connected = true;
        tray.model = self.model;
        tray.battery_headphone = self.battery_headphone;
        tray.battery_headphone_status = self.battery_headphone_status;
        tray.battery_l = self.battery_l;
        tray.battery_l_status = self.battery_l_status;
        tray.battery_r = self.battery_r;
        tray.battery_r_status = self.battery_r_status;
        tray.battery_c = self.battery_c;
        tray.battery_c_status = self.battery_c_status;
        tray.listening_mode = self.listening_mode;
        tray.allow_off_option = self.allow_off_option;
        tray.conversation_detect_enabled = self.conversation_detect_enabled;
        tray.command_tx = Some(self.command_tx.clone());
        tray.takeover_tx = Some(self.takeover_tx.clone());
        tray.takeover_pause_status = self.takeover_pause_status.clone();
    }
}

#[derive(Default)]
struct TraySessionRegistry {
    sessions: HashMap<DeviceSessionId, TraySessionState>,
    activation_order: Vec<DeviceSessionId>,
    active_session_id: Option<DeviceSessionId>,
}

enum TrayRemoval {
    Unchanged,
    Activate(TraySessionState),
    Clear,
}

impl TraySessionRegistry {
    fn register(&mut self, state: TraySessionState) -> TraySessionState {
        let replaced_sessions = self
            .sessions
            .iter()
            .filter_map(|(session_id, existing)| {
                (existing.device_mac.eq_ignore_ascii_case(&state.device_mac)
                    || *session_id == state.session_id)
                    .then_some(*session_id)
            })
            .collect::<Vec<_>>();
        for session_id in &replaced_sessions {
            self.sessions.remove(session_id);
        }
        self.activation_order
            .retain(|session_id| !replaced_sessions.contains(session_id));
        self.activation_order.push(state.session_id);
        self.active_session_id = Some(state.session_id);
        self.sessions.insert(state.session_id, state.clone());
        state
    }

    fn update(
        &mut self,
        session_id: DeviceSessionId,
        update: impl FnOnce(&mut TraySessionState),
    ) -> Option<TraySessionState> {
        let state = self.sessions.get_mut(&session_id)?;
        update(state);
        (self.active_session_id == Some(session_id)).then(|| state.clone())
    }

    fn remove(&mut self, session_id: DeviceSessionId) -> TrayRemoval {
        if self.sessions.remove(&session_id).is_none() {
            return TrayRemoval::Unchanged;
        }
        self.activation_order
            .retain(|candidate| *candidate != session_id);
        if self.active_session_id != Some(session_id) {
            return TrayRemoval::Unchanged;
        }

        self.active_session_id = self.activation_order.last().copied();
        self.active_session_id
            .and_then(|fallback| self.sessions.get(&fallback).cloned())
            .map_or(TrayRemoval::Clear, TrayRemoval::Activate)
    }
}

fn tray_session_registry() -> &'static tokio::sync::Mutex<TraySessionRegistry> {
    static REGISTRY: OnceLock<tokio::sync::Mutex<TraySessionRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| tokio::sync::Mutex::new(TraySessionRegistry::default()))
}

fn clear_tray(tray: &mut MyTray) {
    tray.active_device_mac = None;
    tray.connected = false;
    tray.model = None;
    tray.battery_headphone = None;
    tray.battery_headphone_status = None;
    tray.battery_l = None;
    tray.battery_l_status = None;
    tray.battery_r = None;
    tray.battery_r_status = None;
    tray.battery_c = None;
    tray.battery_c_status = None;
    tray.listening_mode = None;
    tray.allow_off_option = None;
    tray.conversation_detect_enabled = None;
    tray.command_tx = None;
    tray.takeover_tx = None;
    tray.takeover_pause_status = TakeoverPauseStatus::default();
}

async fn register_tray_session(tray_handle: &Option<Handle<MyTray>>, state: TraySessionState) {
    let Some(handle) = tray_handle else { return };
    // Serialize the registry mutation and tray publication so a late update
    // from an older session cannot overwrite the newly active session.
    let mut registry = tray_session_registry().lock().await;
    let active = registry.register(state);
    handle
        .update(move |tray: &mut MyTray| active.apply_to(tray))
        .await;
}

async fn update_tray_session(
    tray_handle: &Option<Handle<MyTray>>,
    session_id: DeviceSessionId,
    update: impl FnOnce(&mut TraySessionState),
) {
    let Some(handle) = tray_handle else { return };
    let mut registry = tray_session_registry().lock().await;
    if let Some(active) = registry.update(session_id, update) {
        handle
            .update(move |tray: &mut MyTray| active.apply_to(tray))
            .await;
    }
}

async fn remove_tray_session(tray_handle: &Option<Handle<MyTray>>, session_id: DeviceSessionId) {
    let Some(handle) = tray_handle else { return };
    let mut registry = tray_session_registry().lock().await;
    match registry.remove(session_id) {
        TrayRemoval::Unchanged => {}
        TrayRemoval::Activate(fallback) => {
            handle
                .update(move |tray: &mut MyTray| fallback.apply_to(tray))
                .await;
        }
        TrayRemoval::Clear => {
            handle.update(clear_tray).await;
        }
    }
}

pub struct AirPodsDevice {
    pub aacp_manager: AACPManager,
    pub media_controller: MediaController,
    pub takeover_tx: tokio::sync::mpsc::UnboundedSender<TakeoverPauseCommand>,
    publication_tx: tokio::sync::watch::Sender<bool>,
}

impl AirPodsDevice {
    pub fn into_parts(
        self,
    ) -> (
        AACPManager,
        MediaController,
        tokio::sync::mpsc::UnboundedSender<TakeoverPauseCommand>,
        tokio::sync::watch::Sender<bool>,
    ) {
        (
            self.aacp_manager,
            self.media_controller,
            self.takeover_tx,
            self.publication_tx,
        )
    }
}

async fn publish_takeover_pause_status(
    tray_handle: &Option<Handle<MyTray>>,
    ui_tx: &tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    expected_takeover_tx: &tokio::sync::mpsc::UnboundedSender<TakeoverPauseCommand>,
    mac: &str,
    session_id: DeviceSessionId,
    status: TakeoverPauseStatus,
) {
    let status_for_tray = status.clone();
    let expected_takeover_tx = expected_takeover_tx.clone();
    update_tray_session(tray_handle, session_id, move |state| {
        if state.takeover_tx.same_channel(&expected_takeover_tx) {
            state.takeover_pause_status = status_for_tray;
        }
    })
    .await;

    let _ = ui_tx.send(BluetoothUIMessage::TakeoverPauseStatusChanged {
        session_id,
        device_mac: mac.to_string(),
        status,
    });
}

async fn subscribe_tray_control(
    aacp: &AACPManager,
    tray: Option<Handle<MyTray>>,
    session_id: DeviceSessionId,
    id: ControlCommandIdentifiers,
    token: CancellationToken,
    update: impl Fn(&mut TraySessionState, &[u8]) + Send + Sync + 'static,
) {
    let mut rx = aacp.subscribe_to_control_command(id).await;
    let tray_handle_clone = tray.clone();
    tokio::spawn(async move {
        let initial = rx.borrow_and_update().clone();
        if let Some(value) = initial {
            update_tray_session(&tray_handle_clone, session_id, |state| {
                update(state, &value)
            })
            .await;
        }
        loop {
            tokio::select! {
                () = token.cancelled() => break,
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    if token.is_cancelled() {
                        break;
                    }
                    let value = rx.borrow_and_update().clone();
                    if let Some(value) = value {
                        update_tray_session(
                            &tray_handle_clone,
                            session_id,
                            |state| update(state, &value),
                        )
                        .await;
                    }
                }
            }
        }
    });
}

async fn reconcile_ownership_state(
    media_controller: &MediaController,
    device_mac: &str,
    value: &[u8],
) {
    let is_owned_locally = value.first().copied().unwrap_or(0) != 0;
    if is_owned_locally {
        return;
    }

    let takeover_enabled = load_device_preferences()
        .get(device_mac)
        .is_some_and(|preferences| preferences.switch_audio_on_connect);
    match media_controller
        // This is state reconciliation, not edge reconstruction. Passing a
        // local predecessor makes a current `false` report release an active
        // route even if intermediate reports were coalesced by the watch.
        .release_route_after_confirmed_ownership_loss(true, false, takeover_enabled)
        .await
    {
        Ok(true) => info!("Restored the previous audio route after confirmed ownership loss"),
        Ok(false) => {
            // A route activation can still be in flight before it becomes the
            // active snapshot checked above. Deactivation cancels an operation
            // owned by this device and is a no-op for every other device.
            if let Err(error) = media_controller.deactivate_a2dp_profile().await {
                warn!("Could not reconcile audio after confirmed ownership loss: {error}");
            }
        }
        Err(error) => warn!("Could not restore audio after confirmed ownership loss: {error}"),
    }
}

impl AirPodsDevice {
    pub async fn new(
        mac_address: Address,
        tray_handle: Option<Handle<MyTray>>,
        ui_tx: tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
        session_id: DeviceSessionId,
    ) -> bluer::Result<Self> {
        info!(
            "Creating a new AirPods session for {}",
            log_device_label(&mac_address.to_string())
        );
        debug!("AirPods session transport address: {mac_address}");

        // Complete local preflight before opening a device transport. A failure here
        // must not leave a live AACP task or publish a phantom tray connection.
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        let local_mac = adapter.address().await?.to_string();

        let mut aacp_manager = AACPManager::new();
        aacp_manager.connect(mac_address).await?;

        // Subscribe before requesting initial state so fast responses cannot be lost.
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let (disconnect_tx, mut disconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        aacp_manager.set_event_channel(tx).await;
        aacp_manager.subscribe_disconnect(disconnect_tx).await;

        info!("Sending handshake");
        aacp_manager.send_handshake().await?;

        // Some firmware needs time to commit each initialization stage before
        // it will reliably accept the next command.
        sleep(Duration::from_millis(300)).await;

        info!("Setting feature flags");
        aacp_manager.send_set_feature_flags_packet().await?;

        sleep(Duration::from_millis(300)).await;

        info!("Requesting notifications");
        aacp_manager.send_notification_request().await?;

        info!("Sending notification registration");
        aacp_manager.send_notification_registration().await?;

        info!("Requesting Proximity Keys: IRK and ENC_KEY");
        aacp_manager
            .send_proximity_keys_request(vec![ProximityKeyType::Irk, ProximityKeyType::EncKey])
            .await?;

        if load_app_settings().stem_control {
            info!("Enabling opt-in AirPods stem track-control reports");
            aacp_manager.enable_stem_track_controls().await?;
        }

        let media_controller = MediaController::new(mac_address.to_string(), local_mac.clone());
        let mc_clone = media_controller.clone();
        let (command_tx, mut command_rx) =
            tokio::sync::mpsc::unbounded_channel::<(ControlCommandIdentifiers, Vec<u8>)>();
        let (takeover_tx, mut takeover_rx) = tokio::sync::mpsc::unbounded_channel();

        let token = aacp_manager.cancellation_token();

        let aacp_manager_clone = aacp_manager.clone();
        let token_cmd = token.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = token_cmd.cancelled() => break,
                    cmd = command_rx.recv() => {
                        let Some((id, value)) = cmd else { break };
                        if let Err(e) = aacp_manager_clone.send_control_command(id, &value).await {
                            log::error!("Failed to send control command: {e}");
                        }
                    }
                }
            }
        });

        let media_controller_takeover = media_controller.clone();
        let tray_handle_takeover = tray_handle.clone();
        let ui_tx_takeover = ui_tx.clone();
        let mac_takeover = mac_address.to_string();
        let token_takeover = token.clone();
        let takeover_tx_for_publish = takeover_tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = token_takeover.cancelled() => break,
                    command = takeover_rx.recv() => {
                        let Some(command) = command else { break };
                        let status = match command {
                            TakeoverPauseCommand::Pause { duration } => {
                                let status = media_controller_takeover.pause_takeover(duration).await;
                                if let Some(duration) = duration {
                                    let controller = media_controller_takeover.clone();
                                    let tray = tray_handle_takeover.clone();
                                    let ui_tx = ui_tx_takeover.clone();
                                    let mac = mac_takeover.clone();
                                    let token = token_takeover.clone();
                                    let takeover_tx = takeover_tx_for_publish.clone();
                                    tokio::spawn(async move {
                                        tokio::select! {
                                            () = token.cancelled() => {}
                                            () = sleep(duration) => {
                                                let status = controller.takeover_pause_status().await;
                                                publish_takeover_pause_status(&tray, &ui_tx, &takeover_tx, &mac, session_id, status).await;
                                            }
                                        }
                                    });
                                }
                                status
                            }
                            TakeoverPauseCommand::Resume => {
                                media_controller_takeover.resume_takeover().await
                            }
                        };
                        publish_takeover_pause_status(
                            &tray_handle_takeover,
                            &ui_tx_takeover,
                            &takeover_tx_for_publish,
                            &mac_takeover,
                            session_id,
                            status,
                        )
                        .await;
                    }
                }
            }
        });

        // The tray is process-global. Register a complete per-session snapshot
        // before state watchers start so their initial values cannot race past
        // the registry. The most recently connected session is shown first;
        // older live sessions remain available as disconnect fallbacks.
        let device_mac = mac_address.to_string();
        let initial_model =
            load_devices()
                .get(&device_mac)
                .and_then(|device| match &device.information {
                    Some(DeviceInformation::AirPods(info)) => {
                        AirPodsModel::from_model_number(&info.model_number)
                    }
                    _ => None,
                });
        register_tray_session(
            &tray_handle,
            TraySessionState {
                session_id,
                device_mac,
                model: initial_model,
                battery_headphone: None,
                battery_headphone_status: None,
                battery_l: None,
                battery_l_status: None,
                battery_r: None,
                battery_r_status: None,
                battery_c: None,
                battery_c_status: None,
                listening_mode: None,
                allow_off_option: None,
                conversation_detect_enabled: None,
                command_tx: command_tx.clone(),
                takeover_tx: takeover_tx.clone(),
                takeover_pause_status: TakeoverPauseStatus::default(),
            },
        )
        .await;

        subscribe_tray_control(
            &aacp_manager,
            tray_handle.clone(),
            session_id,
            ControlCommandIdentifiers::ListeningMode,
            token.clone(),
            |tray, value| {
                let Some(mode) = value.first().copied() else {
                    warn!("Ignoring empty listening mode control value");
                    return;
                };
                tray.listening_mode = Some(mode);
            },
        )
        .await;

        subscribe_tray_control(
            &aacp_manager,
            tray_handle.clone(),
            session_id,
            ControlCommandIdentifiers::AllowOffOption,
            token.clone(),
            |tray, value| {
                let Some(allow_off) = value.first().copied() else {
                    warn!("Ignoring empty allow-off control value");
                    return;
                };
                tray.allow_off_option = Some(allow_off);
            },
        )
        .await;

        subscribe_tray_control(
            &aacp_manager,
            tray_handle.clone(),
            session_id,
            ControlCommandIdentifiers::ConversationDetectConfig,
            token.clone(),
            |tray, value| {
                let Some(enabled) = value.first().copied() else {
                    warn!("Ignoring empty conversation detection control value");
                    return;
                };
                tray.conversation_detect_enabled = Some(enabled == 0x01);
            },
        )
        .await;

        let mut owns_connection_rx = aacp_manager
            .subscribe_to_control_command(ControlCommandIdentifiers::OwnsConnection)
            .await;
        let mc_clone_owns = media_controller.clone();
        let token_owns = token.clone();
        let ownership_mac = mac_address.to_string();
        tokio::spawn(async move {
            let initial = owns_connection_rx.borrow_and_update().clone();
            if let Some(value) = initial {
                reconcile_ownership_state(&mc_clone_owns, &ownership_mac, &value).await;
            }
            loop {
                tokio::select! {
                    () = token_owns.cancelled() => break,
                    changed = owns_connection_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let value = owns_connection_rx.borrow_and_update().clone();
                        if let Some(value) = value {
                            reconcile_ownership_state(&mc_clone_owns, &ownership_mac, &value).await;
                        }
                    }
                }
            }
        });

        // The transport can deliver buffered state immediately. Hold every UI-facing
        // task behind this gate until main has published both the manager and the
        // session generation. This makes DeviceConnected the first message for the
        // session without throwing away an early ownership or battery event.
        let (publication_tx, publication_rx) = tokio::sync::watch::channel(false);
        let publication_rx_disconnect = publication_rx.clone();

        let aacp_manager_clone_events = aacp_manager.clone();
        let local_mac_events = local_mac.clone();
        let ui_tx_clone = ui_tx.clone();
        let command_tx_clone = command_tx.clone();
        let token_events = token.clone();
        let tray_handle_events = tray_handle.clone();
        let tray_handle_disconnect = tray_handle.clone();
        let mc_disconnect = media_controller.clone();
        tokio::spawn(async move {
            let mut publication_rx = publication_rx_disconnect;
            if publication_rx
                .wait_for(|published| *published)
                .await
                .is_err()
            {
                // Construction succeeded far enough to register the tray, but
                // main never published the session. Roll that provisional
                // registration back instead of leaving a phantom connection.
                remove_tray_session(&tray_handle_disconnect, session_id).await;
                return;
            }
            // A remote disconnect sends Some(()); local cancellation closes
            // the channel. Both terminate this session and must retire its
            // tray snapshot.
            let _ = disconnect_rx.recv().await;

            remove_tray_session(&tray_handle_disconnect, session_id).await;

            if let Err(error) = mc_disconnect.deactivate_a2dp_profile().await {
                warn!("Failed to deactivate A2DP during disconnect cleanup: {error}");
            }

            let _ = ui_tx.send(BluetoothUIMessage::DeviceDisconnected {
                session_id,
                device_mac: mac_address.to_string(),
            });
        });
        tokio::spawn(async move {
            let mut publication_rx = publication_rx;
            if publication_rx
                .wait_for(|published| *published)
                .await
                .is_err()
            {
                return;
            }
            loop {
                let event = tokio::select! {
                    () = token_events.cancelled() => break,
                    ev = rx.recv() => match ev {
                        Some(ev) => ev,
                        None => break,
                    },
                };
                if token_events.is_cancelled() {
                    break;
                }
                let event_clone = event.clone();
                match event {
                    AACPEvent::EarDetection(old_status, new_status) => {
                        debug!(
                            "Received EarDetection event: old_status={old_status:?}, new_status={new_status:?}"
                        );
                        mc_clone.handle_ear_detection(old_status, new_status).await;
                    }
                    AACPEvent::BatteryInfo(battery_info) => {
                        debug!("Received BatteryInfo event: {battery_info:?}");
                        update_tray_session(&tray_handle_events, session_id, |tray| {
                            for b in &battery_info {
                                match b.component as u8 {
                                    0x01 => {
                                        tray.battery_headphone = Some(b.level);
                                        tray.battery_headphone_status = Some(b.status);
                                    }
                                    0x02 => {
                                        tray.battery_r = Some(b.level);
                                        tray.battery_r_status = Some(b.status);
                                    }
                                    0x04 => {
                                        tray.battery_l = Some(b.level);
                                        tray.battery_l_status = Some(b.status);
                                    }
                                    0x08 => {
                                        tray.battery_c = Some(b.level);
                                        tray.battery_c_status = Some(b.status);
                                    }
                                    _ => {}
                                }
                            }
                        })
                        .await;
                        debug!("Updated tray with new battery info");

                        let _ = ui_tx_clone.send(BluetoothUIMessage::AACPUIEvent {
                            session_id,
                            device_mac: mac_address.to_string(),
                            event: event_clone,
                        });
                        debug!("Sent BatteryInfo event to UI");
                    }
                    AACPEvent::ModelNumber(model_number) => {
                        update_tray_session(&tray_handle_events, session_id, |tray| {
                            tray.model = AirPodsModel::from_model_number(&model_number);
                        })
                        .await;
                        let _ = ui_tx_clone.send(BluetoothUIMessage::AACPUIEvent {
                            session_id,
                            device_mac: mac_address.to_string(),
                            event: event_clone,
                        });
                    }
                    AACPEvent::ControlCommand(status) => {
                        debug!("Received ControlCommand event: {status:?}");
                        let _ = ui_tx_clone.send(BluetoothUIMessage::AACPUIEvent {
                            session_id,
                            device_mac: mac_address.to_string(),
                            event: event_clone,
                        });
                        debug!("Sent ControlCommand event to UI");
                    }
                    AACPEvent::ConversationalAwareness(status) => {
                        debug!("Received ConversationalAwareness event: {status}");
                        mc_clone.handle_conversational_awareness(status).await;
                    }
                    AACPEvent::AudioSource(ref audio_source) => {
                        if audio_source.mac == local_mac_events {
                            let _ = ui_tx_clone.send(BluetoothUIMessage::ClearSwitchPrompt {
                                session_id,
                                device_mac: mac_address.to_string(),
                            });
                        } else {
                            let source_type = match audio_source.r#type {
                                AudioSourceType::Call => Some("call"),
                                AudioSourceType::Media => Some("media"),
                                AudioSourceType::None => None,
                            };

                            if let Some(source_type) = source_type {
                                let device_name = crate::utils::load_devices()
                                    .get(&mac_address.to_string())
                                    .map_or_else(
                                        || "Your AirPods".to_string(),
                                        |device| device.name.clone(),
                                    );

                                let _ = ui_tx_clone.send(BluetoothUIMessage::ShowSwitchPrompt {
                                    session_id,
                                    device_mac: mac_address.to_string(),
                                    device_name,
                                    source_mac: audio_source.mac.clone(),
                                    source_type: source_type.to_string(),
                                });
                            } else {
                                let _ = ui_tx_clone.send(BluetoothUIMessage::ClearSwitchPrompt {
                                    session_id,
                                    device_mac: mac_address.to_string(),
                                });
                            }
                        }

                        let _ = ui_tx_clone.send(BluetoothUIMessage::AACPUIEvent {
                            session_id,
                            device_mac: mac_address.to_string(),
                            event: event_clone,
                        });
                        debug!("Forwarded AudioSource event to UI");
                    }
                    AACPEvent::ConnectedDevices(old_devices, new_devices) => {
                        let local_mac = local_mac_events.clone();
                        let new_devices_filtered = new_devices.iter().filter(|new_device| {
                            let not_in_old = old_devices
                                .iter()
                                .all(|old_device| old_device.mac != new_device.mac);
                            let not_local = new_device.mac != local_mac;
                            not_in_old && not_local
                        });

                        for device in new_devices_filtered {
                            info!(
                                "New AirPods routing peer observed (info1: {}, info2: {})",
                                device.info1, device.info2
                            );
                            info!(
                                "Sending routing metadata to {}",
                                log_device_label(&device.mac)
                            );
                            let aacp_manager_clone = aacp_manager_clone_events.clone();
                            let local_mac_clone = local_mac.clone();
                            let device_mac_clone = device.mac.clone();
                            tokio::spawn(async move {
                                if let Err(e) = aacp_manager_clone
                                    .send_media_information_new_device(
                                        &local_mac_clone,
                                        &device_mac_clone,
                                    )
                                    .await
                                {
                                    error!("Failed to send media info new device: {e}");
                                }
                                if let Err(e) = aacp_manager_clone
                                    .send_add_tipi_device(&local_mac_clone, &device_mac_clone)
                                    .await
                                {
                                    error!("Failed to send add tipi device: {e}");
                                }
                            });
                        }
                    }
                    AACPEvent::OwnershipToFalseRequest => {
                        info!("Received an AirPods ownership-release request");
                        let _ = command_tx_clone
                            .send((ControlCommandIdentifiers::OwnsConnection, vec![0x00]));
                        // This packet asks us to release ownership; it does not prove
                        // that the AirPods accepted the change. Route restoration is
                        // performed only by the OwnsConnection true -> false observer.
                    }
                    AACPEvent::StemPress(press, bud) => {
                        if !load_app_settings().stem_control {
                            debug!("Ignoring {press:?} from {bud:?}; stem controls are disabled");
                            continue;
                        }

                        let result = match press {
                            StemPressType::DoublePress => mc_clone.next_track().await,
                            StemPressType::TriplePress => mc_clone.previous_track().await,
                            StemPressType::SinglePress | StemPressType::LongPress => continue,
                        };
                        match result {
                            Ok(service) => debug!("Handled {press:?} from {bud:?} via {service}"),
                            Err(error) => warn!("Could not handle {press:?} from {bud:?}: {error}"),
                        }
                    }
                }
            }
        });

        Ok(AirPodsDevice {
            aacp_manager,
            media_controller,
            takeover_tx,
            publication_tx,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AirPodsInformation {
    pub name: String,
    pub model_number: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub version1: String,
    pub version2: String,
    pub hardware_revision: String,
    pub updater_identifier: String,
    pub left_serial_number: String,
    pub right_serial_number: String,
    pub version3: String,
    pub le_keys: AirPodsLEKeys,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tray_session(session_id: DeviceSessionId, device_mac: &str) -> TraySessionState {
        let (command_tx, _command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (takeover_tx, _takeover_rx) = tokio::sync::mpsc::unbounded_channel();
        TraySessionState {
            session_id,
            device_mac: device_mac.to_string(),
            model: None,
            battery_headphone: None,
            battery_headphone_status: None,
            battery_l: None,
            battery_l_status: None,
            battery_r: None,
            battery_r_status: None,
            battery_c: None,
            battery_c_status: None,
            listening_mode: None,
            allow_off_option: None,
            conversation_detect_enabled: None,
            command_tx,
            takeover_tx,
            takeover_pause_status: TakeoverPauseStatus::default(),
        }
    }

    #[test]
    fn active_disconnect_falls_back_to_previous_live_tray_session() {
        let mut registry = TraySessionRegistry::default();
        registry.register(tray_session(1, "AA:BB:CC:DD:EE:01"));
        registry.update(1, |state| state.battery_l = Some(61));
        registry.register(tray_session(2, "AA:BB:CC:DD:EE:02"));

        let TrayRemoval::Activate(fallback) = registry.remove(2) else {
            panic!("active disconnect should activate a fallback");
        };
        assert_eq!(fallback.session_id, 1);
        assert_eq!(fallback.device_mac, "AA:BB:CC:DD:EE:01");
        assert_eq!(fallback.battery_l, Some(61));
        assert_eq!(registry.active_session_id, Some(1));
    }

    #[test]
    fn stale_same_device_disconnect_does_not_clear_new_session() {
        let mut registry = TraySessionRegistry::default();
        registry.register(tray_session(10, "AA:BB:CC:DD:EE:FF"));
        registry.register(tray_session(11, "AA:BB:CC:DD:EE:FF"));

        assert!(!registry.sessions.contains_key(&10));
        assert!(matches!(registry.remove(10), TrayRemoval::Unchanged));
        assert_eq!(registry.active_session_id, Some(11));
        assert!(registry.sessions.contains_key(&11));
    }
}
