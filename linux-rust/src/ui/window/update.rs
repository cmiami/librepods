#![allow(clippy::too_many_lines, clippy::uninlined_format_args)]

use super::{
    AACPEvent, AirPodsNoiseControlMode, App, Arc, BluetoothUIMessage,
    ConnectionGenerationAcceptance, ControlCommandIdentifiers, DeviceAction,
    DeviceSessionGeneration, DeviceState, DeviceType, FeedbackKind, KeyboardShortcut, Message,
    PendingAction, SwitchPrompt, Tab, Task, UiFeedback, app_window_settings, build_airpods_state,
    combo_box, connection_generation_acceptance, debug, default_nothing_state,
    ensure_airpods_state, error, load_device_entry, parse_nothing_anc_mode_packet,
    persist_app_settings, wait_for_message, window,
};
use crate::utils::{log_device_label, update_device_preferences, update_devices};
use log::warn;
use std::time::Duration;

const PERSISTENCE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, PartialEq, Eq)]
enum SettingSaveOutcome {
    Saved,
    Failed(String),
    Stale,
}

fn complete_setting_save<T: Copy + PartialEq>(
    pending: &mut Option<T>,
    committed: &mut T,
    target: T,
    result: Result<(), String>,
) -> SettingSaveOutcome {
    if *pending != Some(target) {
        return SettingSaveOutcome::Stale;
    }
    *pending = None;
    match result {
        Ok(()) => {
            *committed = target;
            SettingSaveOutcome::Saved
        }
        Err(error) => SettingSaveOutcome::Failed(error),
    }
}

async fn run_blocking_persistence<R, F>(operation: F) -> Result<R, String>
where
    R: Send + 'static,
    F: FnOnce() -> std::io::Result<R> + Send + 'static,
{
    run_blocking_persistence_with_timeout(operation, PERSISTENCE_TIMEOUT).await
}

async fn run_blocking_persistence_with_timeout<R, F>(
    operation: F,
    timeout: Duration,
) -> Result<R, String>
where
    R: Send + 'static,
    F: FnOnce() -> std::io::Result<R> + Send + 'static,
{
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(operation)).await {
        Ok(Ok(Ok(value))) => Ok(value),
        Ok(Ok(Err(error))) => Err(error.to_string()),
        Ok(Err(error)) => Err(format!("settings worker failed: {error}")),
        Err(_) => Err(format!(
            "settings storage did not respond within {} seconds",
            timeout.as_secs()
        )),
    }
}

impl App {
    #[allow(clippy::field_reassign_with_default)]
    pub(super) fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::NoOp => Task::none(),
            Message::KeyboardShortcut(shortcut) => self.perform_keyboard_shortcut(shortcut),
            Message::WindowOpened(id) => {
                self.window = Some(id);
                Task::none()
            }
            Message::WindowClosed(id) => {
                if self.window == Some(id) {
                    self.window = None;
                }
                if self.exit_on_window_close {
                    self.begin_shutdown()
                } else {
                    Task::none()
                }
            }
            Message::SelectTab(tab) => {
                self.selected_tab = tab;
                Task::none()
            }
            Message::DeviceSelected(mac) => {
                self.selected_device = Some(mac);
                self.selected_tab = Tab::Device;
                Task::none()
            }
            Message::ThemeSelected(theme) => {
                if self.theme_write_pending.is_some() {
                    self.feedback = Some(UiFeedback {
                        kind: FeedbackKind::Info,
                        message: "An appearance preference is already being saved.".to_string(),
                    });
                    return Task::none();
                }
                if self.selected_theme == theme {
                    return Task::none();
                }
                self.theme_write_pending = Some(theme);
                self.feedback = Some(UiFeedback {
                    kind: FeedbackKind::Info,
                    message: format!("Saving the {theme} appearance…"),
                });
                Task::perform(
                    run_blocking_persistence(move || {
                        persist_app_settings(|settings| settings.theme = theme)
                    }),
                    move |result| Message::ThemeSaveResult { theme, result },
                )
            }
            Message::ThemeSaveResult { theme, result } => {
                match complete_setting_save(
                    &mut self.theme_write_pending,
                    &mut self.selected_theme,
                    theme,
                    result,
                ) {
                    SettingSaveOutcome::Saved => {
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Success,
                            message: "Appearance preference saved.".to_string(),
                        });
                    }
                    SettingSaveOutcome::Failed(error) => {
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Error,
                            message: format!("Could not save appearance preference: {error}"),
                        });
                    }
                    SettingSaveOutcome::Stale => {
                        debug!("Ignoring a stale theme persistence result");
                    }
                }
                Task::none()
            }
            Message::StemControlChanged(enabled) => {
                if self.stem_control_write_pending.is_some() {
                    self.feedback = Some(UiFeedback {
                        kind: FeedbackKind::Info,
                        message: "The stem-control preference is already being saved.".to_string(),
                    });
                    return Task::none();
                }
                if self.stem_control == enabled {
                    return Task::none();
                }
                self.stem_control_write_pending = Some(enabled);
                self.feedback = Some(UiFeedback {
                    kind: FeedbackKind::Info,
                    message: "Saving the stem-control preference…".to_string(),
                });
                Task::perform(
                    run_blocking_persistence(move || {
                        persist_app_settings(|settings| settings.stem_control = enabled)
                    }),
                    move |result| Message::StemControlSaveResult { enabled, result },
                )
            }
            Message::StemControlSaveResult { enabled, result } => {
                match complete_setting_save(
                    &mut self.stem_control_write_pending,
                    &mut self.stem_control,
                    enabled,
                    result,
                ) {
                    SettingSaveOutcome::Saved if enabled => {
                        let managers = self
                            .device_managers
                            .read()
                            .ok()
                            .map(|managers| {
                                managers
                                    .values()
                                    .filter_map(
                                        crate::bluetooth::managers::DeviceManagers::get_aacp,
                                    )
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if !managers.is_empty() {
                            self.feedback = Some(UiFeedback {
                                kind: FeedbackKind::Info,
                                message: "Enabling stem reports on connected AirPods…".to_string(),
                            });
                            return Task::perform(
                                async move {
                                    let mut enabled_count = 0;
                                    for manager in managers {
                                        manager
                                            .enable_stem_track_controls()
                                            .await
                                            .map_err(|error| error.to_string())?;
                                        enabled_count += 1;
                                    }
                                    Ok(enabled_count)
                                },
                                Message::StemControlEnableResult,
                            );
                        }
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Success,
                            message: "Stem track controls enabled. Disable them if your desktop handles AirPods AVRCP directly."
                                .to_string(),
                        });
                    }
                    SettingSaveOutcome::Saved => {
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Success,
                            message: "Stem track controls disabled.".to_string(),
                        });
                    }
                    SettingSaveOutcome::Failed(error) => {
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Error,
                            message: format!("Could not save stem-control preference: {error}"),
                        });
                    }
                    SettingSaveOutcome::Stale => {
                        debug!("Ignoring a stale stem-control persistence result");
                    }
                }
                Task::none()
            }
            Message::StemControlEnableResult(result) => {
                self.feedback = Some(match result {
                    Ok(count) => UiFeedback {
                        kind: FeedbackKind::Success,
                        message: format!(
                            "Stem track controls enabled on {count} connected AirPods session(s)."
                        ),
                    },
                    Err(error) => UiFeedback {
                        kind: FeedbackKind::Error,
                        message: format!(
                            "The preference was saved, but stem reports could not be enabled on the current connection: {error}"
                        ),
                    },
                });
                Task::none()
            }
            Message::CopyToClipboard(data) => {
                self.feedback = Some(UiFeedback {
                    kind: FeedbackKind::Success,
                    message: "Copied to the clipboard.".to_string(),
                });
                iced::clipboard::write(data)
            }
            Message::BluetoothMessage(ui_message) => match ui_message {
                BluetoothUIMessage::OpenApp => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    debug!("Opening app window...");
                    if let Some(window_id) = self.window {
                        Task::batch(vec![
                            window::minimize(window_id, false),
                            window::gain_focus(window_id),
                            wait_task,
                        ])
                    } else {
                        let (new_window_task, open_task) = window::open(app_window_settings());
                        self.window = Some(new_window_task);
                        Task::batch(vec![open_task.map(Message::WindowOpened), wait_task])
                    }
                }
                BluetoothUIMessage::ShowSwitchPrompt {
                    session_id,
                    device_mac,
                    device_name,
                    source_mac,
                    source_type,
                } => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    if !self.is_current_device_session(&device_mac, session_id) {
                        debug!("Ignoring a switch prompt from a stale device session");
                        return Task::batch(vec![wait_task]);
                    }
                    let preserve_in_flight = self.switch_prompt.as_ref().is_some_and(|prompt| {
                        prompt.device_mac == device_mac
                            && prompt.source_mac == source_mac
                            && prompt.switching
                    });
                    if !preserve_in_flight {
                        if let Some(previous) = self.switch_prompt.take() {
                            previous.cancellation.cancel();
                        }
                        self.switch_prompt = Some(SwitchPrompt {
                            device_mac,
                            device_name,
                            source_mac,
                            source_type,
                            switching: false,
                            error: None,
                            attempt_id: None,
                            cancellation: tokio_util::sync::CancellationToken::new(),
                        });
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Info,
                            message: "Your AirPods are active on another device.".to_string(),
                        });
                    }
                    if let Some(window_id) = self.window {
                        Task::batch(vec![
                            window::minimize(window_id, false),
                            window::gain_focus(window_id),
                            wait_task,
                        ])
                    } else {
                        let (new_window_id, open_task) = window::open(app_window_settings());
                        self.window = Some(new_window_id);
                        Task::batch(vec![open_task.map(Message::WindowOpened), wait_task])
                    }
                }
                BluetoothUIMessage::ClearSwitchPrompt {
                    session_id,
                    device_mac,
                } => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    if !self.is_current_device_session(&device_mac, session_id) {
                        debug!("Ignoring switch-prompt cleanup from a stale device session");
                        return Task::batch(vec![wait_task]);
                    }
                    if self
                        .switch_prompt
                        .as_ref()
                        .is_some_and(|prompt| should_clear_switch_prompt(prompt, &device_mac))
                        && let Some(prompt) = self.switch_prompt.take()
                    {
                        prompt.cancellation.cancel();
                    }
                    Task::batch(vec![wait_task])
                }
                BluetoothUIMessage::TakeoverPauseStatusChanged {
                    session_id,
                    device_mac: mac,
                    status,
                } => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    if !self.is_current_device_session(&mac, session_id) {
                        debug!("Ignoring takeover state from a stale device session");
                        return Task::batch(vec![wait_task]);
                    }
                    let status = self
                        .device_managers
                        .read()
                        .ok()
                        .and_then(|managers| {
                            managers
                                .get(&mac)
                                .and_then(|manager| manager.get_media_controller())
                        })
                        .map_or(status, |controller| controller.takeover_pause_status_now());
                    if let Some(DeviceState::AirPods(state)) = self.device_states.get_mut(&mac) {
                        state.takeover_pause_status = status;
                    }
                    Task::batch(vec![wait_task])
                }
                BluetoothUIMessage::DeviceConnected {
                    session_id,
                    device_mac: mac,
                } => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    let acceptance = connection_generation_acceptance(
                        self.device_sessions.get(&mac).copied(),
                        session_id,
                    );
                    if acceptance == ConnectionGenerationAcceptance::Stale {
                        debug!("Ignoring a delayed connection from a stale device session");
                        return Task::batch(vec![wait_task]);
                    }
                    let replacing_session =
                        acceptance == ConnectionGenerationAcceptance::NewGeneration;
                    self.device_sessions.insert(
                        mac.clone(),
                        DeviceSessionGeneration {
                            session_id,
                            connected: true,
                        },
                    );
                    if replacing_session {
                        self.device_states.remove(&mac);
                        self.clear_device_session_actions(&mac);
                        if self
                            .switch_prompt
                            .as_ref()
                            .is_some_and(|prompt| prompt.device_mac == mac)
                            && let Some(prompt) = self.switch_prompt.take()
                        {
                            prompt.cancellation.cancel();
                        }
                    }
                    debug!(
                        "Device connected: {}. Adding to connected devices list",
                        mac
                    );
                    if !self.bluetooth_state.connected_devices.contains(&mac) {
                        self.bluetooth_state.connected_devices.push(mac.clone());
                    }
                    if self.selected_device.is_none() {
                        self.selected_device = Some(mac.clone());
                    }

                    let type_ = load_device_entry(&mac).map(|device| device.type_);
                    match type_ {
                        Some(DeviceType::AirPods) => {
                            if let Some(state) = build_airpods_state(&mac, &self.device_managers) {
                                debug!("AACP manager found for AirPods device {}", mac);
                                self.device_states
                                    .insert(mac.clone(), DeviceState::AirPods(state));
                            } else {
                                error!(
                                    "AirPods {} connected before its manager was ready",
                                    log_device_label(&mac)
                                );
                            }
                        }
                        Some(DeviceType::Nothing) => {
                            self.device_states
                                .insert(mac.clone(), DeviceState::Nothing(default_nothing_state()));
                        }
                        _ => {}
                    }

                    Task::batch(vec![wait_task])
                }
                BluetoothUIMessage::Quit => self.begin_shutdown(),
                BluetoothUIMessage::ShutdownComplete(result) => {
                    if let Err(error) = result {
                        error!("Shutdown cleanup was incomplete: {error}");
                    }
                    iced::exit()
                }
                BluetoothUIMessage::BackendStopped(message) => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    self.backend_running = false;
                    self.feedback = Some(UiFeedback {
                        kind: FeedbackKind::Error,
                        message,
                    });
                    Task::batch(vec![wait_task])
                }
                BluetoothUIMessage::DeviceDisconnected {
                    session_id,
                    device_mac: mac,
                } => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    if !self.is_current_device_session(&mac, session_id) {
                        debug!("Ignoring a disconnect from a stale device session");
                        return Task::batch(vec![wait_task]);
                    }
                    debug!("Device disconnected: {}", mac);

                    let stale_disconnect = match load_device_entry(&mac).map(|device| device.type_)
                    {
                        Some(DeviceType::AirPods) => {
                            self.aacp_manager_for(&mac).is_some_and(|aacp_manager| {
                                connection_token_is_active(&aacp_manager.cancellation_token())
                            })
                        }
                        Some(DeviceType::Nothing) => self
                            .att_manager_for(&mac)
                            .is_some_and(|manager| manager.is_connected_now()),
                        None => false,
                    };
                    if stale_disconnect {
                        debug!(
                            "Ignoring stale disconnect for {}; a replacement manager is active",
                            mac
                        );
                        return Task::batch(vec![wait_task]);
                    }

                    self.bluetooth_state
                        .connected_devices
                        .retain(|connected_mac| connected_mac != &mac);
                    self.device_states.remove(&mac);
                    if let Some(generation) = self.device_sessions.get_mut(&mac) {
                        generation.connected = false;
                    }
                    self.clear_device_session_actions(&mac);
                    if self
                        .switch_prompt
                        .as_ref()
                        .is_some_and(|prompt| prompt.device_mac == mac)
                        && let Some(prompt) = self.switch_prompt.take()
                    {
                        prompt.cancellation.cancel();
                    }
                    Task::batch(vec![wait_task])
                }
                BluetoothUIMessage::AACPUIEvent {
                    session_id,
                    device_mac: mac,
                    event,
                } => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    if !self.is_current_device_session(&mac, session_id) {
                        debug!("Ignoring an AACP event from a stale device session");
                        return Task::batch(vec![wait_task]);
                    }
                    debug!("AACP UI event for {mac}: {}", aacp_event_name(&event));
                    ensure_airpods_state(&mac, &mut self.device_states, &self.device_managers);
                    match event {
                        AACPEvent::ControlCommand(status) => match status.identifier {
                            ControlCommandIdentifiers::ListeningMode => {
                                let Some(mode) = status
                                    .value
                                    .first()
                                    .copied()
                                    .map(AirPodsNoiseControlMode::from_byte)
                                else {
                                    error!("Ignoring empty listening mode value");
                                    return Task::batch(vec![wait_task]);
                                };
                                if let Some(DeviceState::AirPods(state)) =
                                    self.device_states.get_mut(&mac)
                                {
                                    state.noise_control_mode = mode;
                                }
                                self.confirm_action(
                                    &mac,
                                    DeviceAction::ListeningMode,
                                    &status.value,
                                );
                            }
                            ControlCommandIdentifiers::ConversationDetectConfig => {
                                let Some(is_enabled) = parse_enabled_control(&status.value) else {
                                    error!(
                                        "Ignoring invalid conversation-awareness value: {:?}",
                                        status.value
                                    );
                                    return Task::batch(vec![wait_task]);
                                };
                                if let Some(DeviceState::AirPods(state)) =
                                    self.device_states.get_mut(&mac)
                                {
                                    state.conversation_awareness_enabled = Some(is_enabled);
                                }
                                self.confirm_action(
                                    &mac,
                                    DeviceAction::ConversationAwareness,
                                    &status.value,
                                );
                            }
                            ControlCommandIdentifiers::AdaptiveVolumeConfig => {
                                let Some(is_enabled) = parse_enabled_control(&status.value) else {
                                    error!(
                                        "Ignoring invalid personalized-volume value: {:?}",
                                        status.value
                                    );
                                    return Task::batch(vec![wait_task]);
                                };
                                if let Some(DeviceState::AirPods(state)) =
                                    self.device_states.get_mut(&mac)
                                {
                                    state.personalized_volume_enabled = Some(is_enabled);
                                }
                                self.confirm_action(
                                    &mac,
                                    DeviceAction::PersonalizedVolume,
                                    &status.value,
                                );
                            }
                            ControlCommandIdentifiers::AllowOffOption => {
                                let Some(is_enabled) = parse_enabled_control(&status.value) else {
                                    error!("Ignoring invalid allow-Off value: {:?}", status.value);
                                    return Task::batch(vec![wait_task]);
                                };
                                if let Some(DeviceState::AirPods(state)) =
                                    self.device_states.get_mut(&mac)
                                {
                                    state.allow_off_mode = Some(is_enabled);
                                    state.noise_control_state = combo_box::State::new({
                                        let mut modes = vec![
                                            AirPodsNoiseControlMode::Transparency,
                                            AirPodsNoiseControlMode::NoiseCancellation,
                                            AirPodsNoiseControlMode::Adaptive,
                                        ];
                                        if is_enabled {
                                            modes.insert(0, AirPodsNoiseControlMode::Off);
                                        }
                                        modes
                                    });
                                }
                                self.confirm_action(
                                    &mac,
                                    DeviceAction::AllowOffMode,
                                    &status.value,
                                );
                            }
                            _ => {
                                debug!("Unhandled Control Command Status: {:?}", status);
                            }
                        },
                        AACPEvent::BatteryInfo(battery_info) => {
                            if let Some(DeviceState::AirPods(state)) =
                                self.device_states.get_mut(&mac)
                            {
                                state.battery = battery_info;
                                debug!("Updated battery info for {}: {:?}", mac, state.battery);
                            }
                        }
                        AACPEvent::ModelNumber(_) => {
                            let stored = load_device_entry(&mac);
                            if let Some(DeviceState::AirPods(state)) =
                                self.device_states.get_mut(&mac)
                            {
                                state.device_name =
                                    refreshed_device_name(&state.device_name, stored.as_ref());
                            }
                        }
                        _ => {}
                    }
                    Task::batch(vec![wait_task])
                }
                BluetoothUIMessage::ATTNotification {
                    session_id,
                    device_mac: mac,
                    handle,
                    value,
                } => {
                    let ui_rx = Arc::clone(&self.ui_rx);
                    let wait_task = Task::perform(wait_for_message(ui_rx), |msg| msg);
                    if !self.is_current_device_session(&mac, session_id) {
                        debug!("Ignoring an ATT event from a stale device session");
                        return Task::batch(vec![wait_task]);
                    }
                    debug!(
                        "ATT notification for {mac}: handle=0x{handle:04X}, {} bytes",
                        value.len()
                    );
                    if handle == crate::bluetooth::att::ATTHandles::NothingEverythingRead as u16
                        && let Some(mode) = parse_nothing_anc_mode_packet(&value)
                        && let Some(DeviceState::Nothing(state)) = self.device_states.get_mut(&mac)
                    {
                        state.anc_mode = Some(mode);
                        self.confirm_action(&mac, DeviceAction::NothingAnc, &[mode.to_byte()]);
                    }

                    Task::batch(vec![wait_task])
                }
            },
            Message::SwitchAudioToThisDevice(device_mac, source_mac) => {
                let Some(prompt) = self.switch_prompt.as_mut().filter(|prompt| {
                    prompt.device_mac == device_mac && prompt.source_mac == source_mac
                }) else {
                    self.feedback = Some(UiFeedback {
                        kind: FeedbackKind::Error,
                        message: "That handoff request is no longer current.".to_string(),
                    });
                    return Task::none();
                };

                prompt.cancellation.cancel();
                prompt.cancellation = tokio_util::sync::CancellationToken::new();
                prompt.switching = true;
                prompt.error = None;
                self.next_handoff_attempt = self.next_handoff_attempt.wrapping_add(1);
                let attempt_id = self.next_handoff_attempt;
                prompt.attempt_id = Some(attempt_id);
                let cancellation = prompt.cancellation.clone();

                let session = self.device_managers.read().ok().and_then(|managers| {
                    let manager = managers.get(&device_mac)?;
                    Some((manager.get_aacp()?, manager.get_media_controller()?))
                });
                let Some((aacp_manager, media_controller)) = session else {
                    prompt.switching = false;
                    prompt.error = Some("No complete AirPods session is available.".to_string());
                    self.feedback = Some(UiFeedback {
                        kind: FeedbackKind::Error,
                        message: "No complete AirPods session is available.".to_string(),
                    });
                    return Task::none();
                };

                let result_mac = device_mac.clone();
                Task::perform(
                    async move {
                        // Confirm AirPods ownership before changing the process-global
                        // desktop route. Registering the AACP waiter first also prevents
                        // a fast AudioSource response from racing the handoff transaction.
                        let local_mac = media_controller.local_mac().await;
                        aacp_manager
                            .request_ownership_and_wait(
                                &source_mac,
                                &local_mac,
                                Duration::from_secs(12),
                                &cancellation,
                            )
                            .await
                            .map_err(|error| {
                                format!("AirPods did not confirm the handoff: {error}")
                            })?;

                        if let Err(route_error) = media_controller
                            .ensure_a2dp_route_until_cancelled(&cancellation)
                            .await
                        {
                            let ownership_rollback = aacp_manager.release_ownership().await;
                            return Err(match ownership_rollback {
                                Ok(()) => {
                                    format!(
                                        "Could not prepare the local audio route: {route_error}"
                                    )
                                }
                                Err(rollback_error) => format!(
                                    "Could not prepare the local audio route ({route_error}); AirPods ownership rollback also failed: {rollback_error}"
                                ),
                            });
                        }
                        if cancellation.is_cancelled() {
                            let route_rollback = media_controller.deactivate_a2dp_profile().await;
                            let ownership_rollback = aacp_manager.release_ownership().await;
                            return Err(match (route_rollback, ownership_rollback) {
                                (Ok(()), Ok(())) => {
                                    "Handoff was cancelled and rolled back.".to_string()
                                }
                                (route, ownership) => format!(
                                    "Handoff was cancelled; rollback was incomplete (audio: {route:?}, ownership: {ownership:?})."
                                ),
                            });
                        }
                        Ok(())
                    },
                    move |result| Message::SwitchAudioResult {
                        device_mac: result_mac,
                        attempt_id,
                        result,
                    },
                )
            }
            Message::SwitchAudioResult {
                device_mac,
                attempt_id,
                result,
            } => {
                let is_current = self.switch_prompt.as_ref().is_some_and(|prompt| {
                    prompt.device_mac == device_mac
                        && prompt.attempt_id == Some(attempt_id)
                        && prompt.switching
                });
                if !is_current {
                    return Task::none();
                }

                match result {
                    Ok(()) => {
                        self.switch_prompt = None;
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Success,
                            message:
                                "AirPods confirmed this computer and the audio route is ready."
                                    .to_string(),
                        });
                    }
                    Err(message) => {
                        if let Some(prompt) = self.switch_prompt.as_mut() {
                            prompt.switching = false;
                            prompt.error = Some(message.clone());
                        }
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Error,
                            message,
                        });
                    }
                }
                Task::none()
            }
            Message::DismissSwitchPrompt => {
                if let Some(prompt) = self.switch_prompt.take() {
                    prompt.cancellation.cancel();
                }
                Task::none()
            }
            Message::SetNoiseControlMode { device_mac, mode } => {
                let pending = PendingAction {
                    device_mac: device_mac.clone(),
                    action: DeviceAction::ListeningMode,
                };
                let Some(operation_id) = self.begin_action(pending.clone()) else {
                    return Task::none();
                };
                let aacp_manager = self.aacp_manager_for(&device_mac);
                if let Some(aacp_manager) = aacp_manager {
                    let Some(mode_byte) = mode.to_byte() else {
                        self.finish_action(
                            &pending,
                            FeedbackKind::Error,
                            "Unknown listening modes cannot be sent to the device.",
                        );
                        return Task::none();
                    };
                    self.expect_action_value(&pending, vec![mode_byte]);
                    return Task::perform(
                        async move {
                            aacp_manager
                                .send_control_command(
                                    ControlCommandIdentifiers::ListeningMode,
                                    &[mode_byte],
                                )
                                .await
                                .map_err(|err| format!("Failed to set listening mode: {err}"))
                        },
                        move |result| Message::DeviceCommandResult {
                            pending,
                            operation_id,
                            result,
                        },
                    );
                }
                self.finish_action(
                    &pending,
                    FeedbackKind::Error,
                    "No active AirPods control session is available.",
                );
                Task::none()
            }
            Message::SetTakeoverPause {
                device_mac,
                duration_secs,
            } => {
                let command = crate::media_controller::TakeoverPauseCommand::Pause {
                    duration: duration_secs.map(Duration::from_secs),
                };
                if let Some(tx) = self.takeover_tx_for(&device_mac) {
                    if let Err(err) = tx.send(command) {
                        warn!("Failed to send takeover pause command: {}", err);
                    }
                } else {
                    warn!(
                        "No takeover command channel found for AirPods {}",
                        log_device_label(&device_mac)
                    );
                }
                Task::none()
            }
            Message::ResumeTakeover(device_mac) => {
                if let Some(tx) = self.takeover_tx_for(&device_mac) {
                    if let Err(err) = tx.send(crate::media_controller::TakeoverPauseCommand::Resume)
                    {
                        warn!("Failed to send takeover resume command: {}", err);
                    }
                } else {
                    warn!(
                        "No takeover command channel found for AirPods {}",
                        log_device_label(&device_mac)
                    );
                }
                Task::none()
            }
            Message::AutoConnectChanged {
                device_mac,
                enabled,
            } => {
                let pending = PendingAction {
                    device_mac: device_mac.clone(),
                    action: DeviceAction::AutoConnect,
                };
                let Some(operation_id) = self.begin_action(pending.clone()) else {
                    return Task::none();
                };
                Task::perform(
                    run_blocking_persistence(move || {
                        update_device_preferences(|preferences| {
                            preferences.entry(device_mac).or_default().auto_connect = enabled;
                        })
                    }),
                    move |result| Message::DevicePreferenceSaveResult {
                        pending,
                        operation_id,
                        enabled,
                        result,
                    },
                )
            }
            Message::SwitchAudioOnConnectChanged {
                device_mac,
                enabled,
            } => {
                let pending = PendingAction {
                    device_mac: device_mac.clone(),
                    action: DeviceAction::SwitchAudioOnConnect,
                };
                let Some(operation_id) = self.begin_action(pending.clone()) else {
                    return Task::none();
                };
                Task::perform(
                    run_blocking_persistence(move || {
                        update_device_preferences(|preferences| {
                            preferences
                                .entry(device_mac)
                                .or_default()
                                .switch_audio_on_connect = enabled;
                        })
                    }),
                    move |result| Message::DevicePreferenceSaveResult {
                        pending,
                        operation_id,
                        enabled,
                        result,
                    },
                )
            }
            Message::DevicePreferenceSaveResult {
                pending,
                operation_id,
                enabled,
                result,
            } => {
                if !self.is_current_action(&pending, operation_id) {
                    debug!("Ignoring a stale device-preference persistence result");
                    return Task::none();
                }
                match result {
                    Ok(()) => {
                        self.device_preferences = crate::utils::load_device_preferences();
                        let message = match (pending.action, enabled) {
                            (DeviceAction::AutoConnect, true) => {
                                "Auto-connect enabled for this device."
                            }
                            (DeviceAction::AutoConnect, false) => {
                                "Auto-connect disabled for this device."
                            }
                            (DeviceAction::SwitchAudioOnConnect, true) => {
                                "Audio will switch after a confirmed connection."
                            }
                            (DeviceAction::SwitchAudioOnConnect, false) => {
                                "Connections will no longer change the default audio output."
                            }
                            _ => "Device preference saved.",
                        };
                        self.finish_action(&pending, FeedbackKind::Success, message);
                    }
                    Err(error) => {
                        self.finish_action(
                            &pending,
                            FeedbackKind::Error,
                            format!("Could not save {}: {error}", pending.action.label()),
                        );
                    }
                }
                Task::none()
            }
            Message::AdaptiveVolumeChanged {
                device_mac,
                enabled,
            } => {
                let manager = self.aacp_manager_for(&device_mac);
                send_airpods_control_command(
                    self,
                    device_mac,
                    manager,
                    ControlCommandIdentifiers::AdaptiveVolumeConfig,
                    enabled,
                    DeviceAction::PersonalizedVolume,
                )
            }
            Message::ConversationAwarenessChanged {
                device_mac,
                enabled,
            } => {
                let manager = self.aacp_manager_for(&device_mac);
                send_airpods_control_command(
                    self,
                    device_mac,
                    manager,
                    ControlCommandIdentifiers::ConversationDetectConfig,
                    enabled,
                    DeviceAction::ConversationAwareness,
                )
            }
            Message::AllowOffModeChanged {
                device_mac,
                enabled,
            } => {
                let manager = self.aacp_manager_for(&device_mac);
                send_airpods_control_command(
                    self,
                    device_mac,
                    manager,
                    ControlCommandIdentifiers::AllowOffOption,
                    enabled,
                    DeviceAction::AllowOffMode,
                )
            }
            Message::SetNothingAncMode { device_mac, mode } => {
                let pending = PendingAction {
                    device_mac: device_mac.clone(),
                    action: DeviceAction::NothingAnc,
                };
                let Some(operation_id) = self.begin_action(pending.clone()) else {
                    return Task::none();
                };
                let mode_byte = mode.to_byte();
                self.expect_action_value(&pending, vec![mode_byte]);
                let Some(att_manager) = self.att_manager_for(&device_mac) else {
                    self.finish_action(
                        &pending,
                        FeedbackKind::Error,
                        "No active Nothing control session is available.",
                    );
                    return Task::none();
                };
                Task::perform(
                    async move {
                        att_manager
                            .write(
                                crate::bluetooth::att::ATTHandles::NothingEverything,
                                &[
                                    0x55, 0x60, 0x01, 0x0F, 0xF0, 0x03, 0x00, 0x00, 0x01,
                                    mode_byte, 0x00, 0x00, 0x00,
                                ],
                            )
                            .await
                            .map_err(|err| format!("Failed to set noise cancellation mode: {err}"))
                    },
                    move |result| Message::DeviceCommandResult {
                        pending,
                        operation_id,
                        result,
                    },
                )
            }
            Message::RenameInput {
                device_mac,
                new_name,
            } => {
                let pending = PendingAction {
                    device_mac: device_mac.clone(),
                    action: DeviceAction::Rename,
                };
                if self.pending_actions.contains(&pending) {
                    return Task::none();
                }
                if let Some(DeviceState::AirPods(state)) = self.device_states.get_mut(&device_mac) {
                    self.rename_original_names
                        .entry(device_mac)
                        .or_insert_with(|| state.device_name.clone());
                    state.device_name = new_name;
                }
                Task::none()
            }
            Message::RenameDevice {
                device_mac,
                new_name,
            } => {
                let new_name = new_name.trim().to_string();
                if new_name.is_empty() || new_name.chars().count() > 64 || new_name.len() > 255 {
                    self.feedback = Some(UiFeedback {
                        kind: FeedbackKind::Error,
                        message: "Device names must contain 1–64 characters and fit in the AirPods protocol packet."
                            .to_string(),
                    });
                    return Task::none();
                }
                let pending = PendingAction {
                    device_mac: device_mac.clone(),
                    action: DeviceAction::Rename,
                };
                let Some(operation_id) = self.begin_action(pending.clone()) else {
                    return Task::none();
                };
                let aacp_manager = self.aacp_manager_for(&device_mac);
                if let Some(aacp_manager) = aacp_manager {
                    let name = new_name.clone();
                    let persistence_mac = device_mac;
                    return Task::perform(
                        async move {
                            aacp_manager
                                .send_rename_packet(&name)
                                .await
                                .map_err(|err| format!("Failed to send rename request: {err}"))?;
                            run_blocking_persistence(move || {
                                update_devices(|devices| {
                                    let Some(device) = devices.get_mut(&persistence_mac) else {
                                        return Err(std::io::Error::new(
                                            std::io::ErrorKind::NotFound,
                                            "the renamed device is no longer in local storage",
                                        ));
                                    };
                                    device.name.clone_from(&name);
                                    Ok(())
                                })?
                            })
                            .await
                            .map_err(|error| {
                                format!(
                                    "AirPods received the rename request, but the local name could not be saved: {error}"
                                )
                            })
                        },
                        move |result| Message::RenameResult {
                            pending,
                            operation_id,
                            new_name,
                            result,
                        },
                    );
                }
                let original_name = self
                    .rename_original_names
                    .remove(&pending.device_mac)
                    .or_else(|| load_device_entry(&pending.device_mac).map(|device| device.name));
                if let Some(DeviceState::AirPods(state)) =
                    self.device_states.get_mut(&pending.device_mac)
                    && let Some(original_name) = original_name
                {
                    state.device_name = original_name;
                }
                self.finish_action(
                    &pending,
                    FeedbackKind::Error,
                    "No active AirPods control session is available.",
                );
                Task::none()
            }
            Message::DeviceCommandResult {
                pending,
                operation_id,
                result,
            } => {
                if !self.is_current_action(&pending, operation_id) {
                    debug!("Ignoring a device-command result from an ended session");
                    return Task::none();
                }
                match result {
                    Ok(()) => {
                        self.feedback = Some(UiFeedback {
                            kind: FeedbackKind::Info,
                            message: format!(
                                "Request sent. Waiting for the device to confirm the new {}…",
                                pending.action.label()
                            ),
                        });
                        return Task::perform(
                            async move { tokio::time::sleep(Duration::from_secs(8)).await },
                            move |()| Message::DeviceCommandTimeout {
                                pending,
                                operation_id,
                            },
                        );
                    }
                    Err(err) => {
                        self.finish_action(&pending, FeedbackKind::Error, err);
                    }
                }
                Task::none()
            }
            Message::DeviceCommandTimeout {
                pending,
                operation_id,
            } => {
                if self.is_current_action(&pending, operation_id) {
                    self.finish_action(
                        &pending,
                        FeedbackKind::Error,
                        format!(
                            "The device did not confirm the new {}. Its previous state is still shown.",
                            pending.action.label()
                        ),
                    );
                }
                Task::none()
            }
            Message::ShutdownTimeout => {
                error!("Timed out waiting for backend audio cleanup; forcing application exit");
                iced::exit()
            }
            Message::RenameResult {
                pending,
                operation_id,
                new_name,
                result,
            } => {
                if !self.is_current_action(&pending, operation_id) {
                    debug!("Ignoring a rename result from an ended session");
                    return Task::none();
                }
                match result {
                    Ok(()) => {
                        self.rename_original_names.remove(&pending.device_mac);
                        if let Some(DeviceState::AirPods(state)) =
                            self.device_states.get_mut(&pending.device_mac)
                        {
                            state.device_name = new_name;
                        }
                        self.finish_action(
                            &pending,
                            FeedbackKind::Success,
                            "Rename request sent and the local device name was saved.",
                        );
                    }
                    Err(err) => {
                        let original_name = self
                            .rename_original_names
                            .remove(&pending.device_mac)
                            .or_else(|| {
                                load_device_entry(&pending.device_mac).map(|device| device.name)
                            });
                        if let Some(DeviceState::AirPods(state)) =
                            self.device_states.get_mut(&pending.device_mac)
                            && let Some(original_name) = original_name
                        {
                            state.device_name = original_name;
                        }
                        self.finish_action(&pending, FeedbackKind::Error, err);
                    }
                }
                Task::none()
            }
        }
    }
}

impl App {
    fn perform_keyboard_shortcut(&mut self, shortcut: KeyboardShortcut) -> Task<Message> {
        match shortcut {
            KeyboardShortcut::DeviceTab => self.update(Message::SelectTab(Tab::Device)),
            KeyboardShortcut::SettingsTab => self.update(Message::SelectTab(Tab::Settings)),
            KeyboardShortcut::PreviousDevice | KeyboardShortcut::NextDevice => {
                let mut devices = crate::utils::load_devices()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                devices.sort();
                let forward = shortcut == KeyboardShortcut::NextDevice;
                if let Some(device) =
                    cycle_device_selection(&devices, self.selected_device.as_deref(), forward)
                {
                    self.update(Message::DeviceSelected(device))
                } else {
                    self.shortcut_unavailable("No saved devices are available to select.")
                }
            }
            KeyboardShortcut::DismissHandoff => {
                let Some(prompt) = self.switch_prompt.as_ref() else {
                    return Task::none();
                };
                if prompt.switching {
                    return self.shortcut_unavailable(
                        "The handoff is already in progress and cannot be dismissed safely.",
                    );
                }
                self.update(Message::DismissSwitchPrompt)
            }
            KeyboardShortcut::AcceptHandoff => {
                let Some((device_mac, source_mac)) = self
                    .switch_prompt
                    .as_ref()
                    .filter(|prompt| !prompt.switching)
                    .map(|prompt| (prompt.device_mac.clone(), prompt.source_mac.clone()))
                else {
                    return Task::none();
                };
                self.update(Message::SwitchAudioToThisDevice(device_mac, source_mac))
            }
            KeyboardShortcut::ToggleStemControls => {
                if self.selected_tab != Tab::Settings {
                    return self.shortcut_unavailable(
                        "Open Settings before changing stem track controls.",
                    );
                }
                if self.stem_control_write_pending.is_some() {
                    return self.shortcut_unavailable(
                        "The stem-control preference is already being saved.",
                    );
                }
                self.update(Message::StemControlChanged(!self.stem_control))
            }
            shortcut => {
                if self.selected_tab != Tab::Device {
                    return self.shortcut_unavailable(
                        "Open the device tab before using a device shortcut.",
                    );
                }
                let Some(device_mac) = self.selected_device.clone() else {
                    return self.shortcut_unavailable("Select a connected device first.");
                };
                let message = match self.device_shortcut_message(&device_mac, shortcut) {
                    Ok(message) => message,
                    Err(message) => return self.shortcut_unavailable(message),
                };
                self.update(message)
            }
        }
    }

    fn device_shortcut_message(
        &self,
        device_mac: &str,
        shortcut: KeyboardShortcut,
    ) -> Result<Message, &'static str> {
        let Some(state) = self.device_states.get(device_mac) else {
            return Err("The selected device is not ready for controls.");
        };
        let device_mac = device_mac.to_string();
        match (shortcut, state) {
            (KeyboardShortcut::CycleListeningMode, DeviceState::AirPods(state)) => {
                let Some(mode) = next_airpods_mode(
                    &state.noise_control_mode,
                    state.allow_off_mode == Some(true),
                ) else {
                    return Err("Wait for AirPods to report their listening mode first.");
                };
                Ok(Message::SetNoiseControlMode { device_mac, mode })
            }
            (KeyboardShortcut::CycleListeningMode, DeviceState::Nothing(state)) => {
                let Some(mode) = state.anc_mode.map(next_nothing_anc_mode) else {
                    return Err("Wait for the device to report its noise control mode first.");
                };
                Ok(Message::SetNothingAncMode { device_mac, mode })
            }
            (KeyboardShortcut::ToggleAutoConnect, DeviceState::AirPods(_)) => {
                let enabled = !self
                    .device_preferences
                    .get(&device_mac)
                    .is_some_and(|preferences| preferences.auto_connect);
                Ok(Message::AutoConnectChanged {
                    device_mac,
                    enabled,
                })
            }
            (KeyboardShortcut::ToggleAudioSwitching, DeviceState::AirPods(_)) => {
                let enabled = !self
                    .device_preferences
                    .get(&device_mac)
                    .is_some_and(|preferences| preferences.switch_audio_on_connect);
                Ok(Message::SwitchAudioOnConnectChanged {
                    device_mac,
                    enabled,
                })
            }
            (KeyboardShortcut::ToggleConversationAwareness, DeviceState::AirPods(state)) => {
                let Some(enabled) = state.conversation_awareness_enabled.map(|value| !value) else {
                    return Err("Wait for AirPods to report conversation awareness first.");
                };
                Ok(Message::ConversationAwarenessChanged {
                    device_mac,
                    enabled,
                })
            }
            (KeyboardShortcut::TogglePersonalizedVolume, DeviceState::AirPods(state)) => {
                let Some(enabled) = state.personalized_volume_enabled.map(|value| !value) else {
                    return Err("Wait for AirPods to report personalized volume first.");
                };
                Ok(Message::AdaptiveVolumeChanged {
                    device_mac,
                    enabled,
                })
            }
            (KeyboardShortcut::ToggleAllowOffMode, DeviceState::AirPods(state)) => {
                let Some(enabled) = state.allow_off_mode.map(|value| !value) else {
                    return Err("Wait for AirPods to report the Off-mode setting first.");
                };
                Ok(Message::AllowOffModeChanged {
                    device_mac,
                    enabled,
                })
            }
            (KeyboardShortcut::ToggleTakeoverPause, DeviceState::AirPods(state)) => {
                if state.takeover_pause_status.is_paused() {
                    Ok(Message::ResumeTakeover(device_mac))
                } else {
                    Ok(Message::SetTakeoverPause {
                        device_mac,
                        duration_secs: None,
                    })
                }
            }
            (
                KeyboardShortcut::ToggleAutoConnect
                | KeyboardShortcut::ToggleAudioSwitching
                | KeyboardShortcut::ToggleConversationAwareness
                | KeyboardShortcut::TogglePersonalizedVolume
                | KeyboardShortcut::ToggleAllowOffMode
                | KeyboardShortcut::ToggleTakeoverPause,
                DeviceState::Nothing(_),
            ) => Err("That shortcut is available for AirPods controls only."),
            _ => Err("That shortcut is not available in the current view."),
        }
    }

    fn shortcut_unavailable(&mut self, message: &'static str) -> Task<Message> {
        self.feedback = Some(UiFeedback {
            kind: FeedbackKind::Info,
            message: message.to_string(),
        });
        Task::none()
    }

    fn clear_device_session_actions(&mut self, device_mac: &str) {
        let had_pending = self
            .pending_actions
            .iter()
            .any(|pending| pending.device_mac == device_mac);
        self.pending_actions
            .retain(|pending| pending.device_mac != device_mac);
        self.pending_expected_values
            .retain(|pending, _| pending.device_mac != device_mac);
        self.pending_action_operations
            .retain(|pending, _| pending.device_mac != device_mac);
        self.rename_original_names.remove(device_mac);
        if had_pending {
            self.feedback = Some(UiFeedback {
                kind: FeedbackKind::Info,
                message: "The device session changed before it confirmed a pending update."
                    .to_string(),
            });
        }
    }
}

fn cycle_device_selection(
    devices: &[String],
    selected: Option<&str>,
    forward: bool,
) -> Option<String> {
    if devices.is_empty() {
        return None;
    }
    let index = selected.and_then(|selected| devices.iter().position(|item| item == selected));
    let next = match (index, forward) {
        (Some(index), true) => (index + 1) % devices.len(),
        (Some(0), false) => devices.len() - 1,
        (Some(index), false) => index - 1,
        (None, true) => 0,
        (None, false) => devices.len() - 1,
    };
    devices.get(next).cloned()
}

fn next_airpods_mode(
    current: &AirPodsNoiseControlMode,
    allow_off: bool,
) -> Option<AirPodsNoiseControlMode> {
    match current {
        AirPodsNoiseControlMode::Off => Some(AirPodsNoiseControlMode::Transparency),
        AirPodsNoiseControlMode::Transparency => Some(AirPodsNoiseControlMode::Adaptive),
        AirPodsNoiseControlMode::Adaptive => Some(AirPodsNoiseControlMode::NoiseCancellation),
        AirPodsNoiseControlMode::NoiseCancellation if allow_off => {
            Some(AirPodsNoiseControlMode::Off)
        }
        AirPodsNoiseControlMode::NoiseCancellation => Some(AirPodsNoiseControlMode::Transparency),
        AirPodsNoiseControlMode::Unknown(_) => None,
    }
}

const fn next_nothing_anc_mode(
    mode: crate::devices::enums::NothingAncMode,
) -> crate::devices::enums::NothingAncMode {
    use crate::devices::enums::NothingAncMode;
    match mode {
        NothingAncMode::Off => NothingAncMode::LowNoiseCancellation,
        NothingAncMode::LowNoiseCancellation => NothingAncMode::MidNoiseCancellation,
        NothingAncMode::MidNoiseCancellation => NothingAncMode::HighNoiseCancellation,
        NothingAncMode::HighNoiseCancellation => NothingAncMode::AdaptiveNoiseCancellation,
        NothingAncMode::AdaptiveNoiseCancellation => NothingAncMode::Transparency,
        NothingAncMode::Transparency => NothingAncMode::Off,
    }
}

fn refreshed_device_name(
    current: &str,
    stored: Option<&crate::devices::enums::DeviceData>,
) -> String {
    stored
        .map(|device| device.name.as_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(current)
        .to_string()
}

fn send_airpods_control_command(
    app: &mut App,
    device_mac: String,
    aacp_manager: Option<std::sync::Arc<crate::bluetooth::aacp::AACPManager>>,
    identifier: ControlCommandIdentifiers,
    enabled: bool,
    action: DeviceAction,
) -> Task<Message> {
    let pending = PendingAction { device_mac, action };
    let Some(operation_id) = app.begin_action(pending.clone()) else {
        return Task::none();
    };
    let value = if enabled { vec![0x01] } else { vec![0x02] };
    app.expect_action_value(&pending, value.clone());
    let Some(aacp_manager) = aacp_manager else {
        app.finish_action(
            &pending,
            FeedbackKind::Error,
            "No active AirPods control session is available.",
        );
        return Task::none();
    };
    Task::perform(
        async move {
            aacp_manager
                .send_control_command(identifier, &value)
                .await
                .map_err(|err| format!("Failed to update {}: {err}", action.label()))
        },
        move |result| Message::DeviceCommandResult {
            pending,
            operation_id,
            result,
        },
    )
}

fn parse_enabled_control(value: &[u8]) -> Option<bool> {
    match value {
        [0x01] => Some(true),
        [0x02] => Some(false),
        _ => None,
    }
}

fn should_clear_switch_prompt(prompt: &SwitchPrompt, device_mac: &str) -> bool {
    prompt.device_mac == device_mac && !prompt.switching
}

fn connection_token_is_active(token: &tokio_util::sync::CancellationToken) -> bool {
    !token.is_cancelled()
}

fn aacp_event_name(event: &AACPEvent) -> &'static str {
    match event {
        AACPEvent::BatteryInfo(_) => "battery",
        AACPEvent::ModelNumber(_) => "model number",
        AACPEvent::ControlCommand(_) => "control command",
        AACPEvent::EarDetection(_, _) => "ear detection",
        AACPEvent::ConversationalAwareness(_) => "conversation awareness",
        AACPEvent::AudioSource(_) => "audio source",
        AACPEvent::ConnectedDevices(_, _) => "connected devices",
        AACPEvent::OwnershipToFalseRequest => "ownership release",
        AACPEvent::StemPress(..) => "stem press",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SettingSaveOutcome, complete_setting_save, connection_token_is_active,
        cycle_device_selection, next_airpods_mode, next_nothing_anc_mode, parse_enabled_control,
        refreshed_device_name, run_blocking_persistence_with_timeout, should_clear_switch_prompt,
    };
    use crate::devices::enums::{AirPodsNoiseControlMode, DeviceData, DeviceType, NothingAncMode};
    use crate::ui::window::SwitchPrompt;
    use std::time::Duration;

    #[test]
    fn enabled_controls_are_strict() {
        assert_eq!(parse_enabled_control(&[0x01]), Some(true));
        assert_eq!(parse_enabled_control(&[0x02]), Some(false));
        assert_eq!(parse_enabled_control(&[0x00]), None);
        assert_eq!(parse_enabled_control(&[0x01, 0x00]), None);
        assert_eq!(parse_enabled_control(&[]), None);
    }

    #[test]
    fn settings_commit_only_after_the_matching_save_succeeds() {
        let mut pending = Some(true);
        let mut committed = false;
        assert_eq!(
            complete_setting_save(&mut pending, &mut committed, false, Ok(())),
            SettingSaveOutcome::Stale
        );
        assert_eq!(pending, Some(true));
        assert!(!committed);

        assert_eq!(
            complete_setting_save(
                &mut pending,
                &mut committed,
                true,
                Err("disk full".to_string()),
            ),
            SettingSaveOutcome::Failed("disk full".to_string())
        );
        assert_eq!(pending, None);
        assert!(!committed);

        pending = Some(true);
        assert_eq!(
            complete_setting_save(&mut pending, &mut committed, true, Ok(())),
            SettingSaveOutcome::Saved
        );
        assert_eq!(pending, None);
        assert!(committed);
    }

    #[tokio::test]
    async fn persistence_work_runs_off_thread_and_propagates_errors() {
        let value = run_blocking_persistence_with_timeout(
            || Ok::<_, std::io::Error>(42),
            Duration::from_secs(1),
        )
        .await
        .expect("blocking persistence should succeed");
        assert_eq!(value, 42);

        let error = run_blocking_persistence_with_timeout(
            || Err::<(), _>(std::io::Error::other("write failed")),
            Duration::from_secs(1),
        )
        .await
        .expect_err("persistence errors must reach the UI");
        assert_eq!(error, "write failed");

        let timeout_error = run_blocking_persistence_with_timeout(
            || {
                std::thread::sleep(Duration::from_millis(30));
                Ok::<_, std::io::Error>(())
            },
            Duration::from_millis(1),
        )
        .await
        .expect_err("a stuck storage operation must not leave the UI task waiting forever");
        assert!(timeout_error.contains("did not respond"));
    }

    #[test]
    fn ownership_event_does_not_finish_an_in_flight_route_transaction() {
        let mut prompt = SwitchPrompt {
            device_mac: "AA:BB:CC:DD:EE:FF".to_string(),
            device_name: "AirPods".to_string(),
            source_mac: "11:22:33:44:55:66".to_string(),
            source_type: "media".to_string(),
            switching: true,
            error: None,
            attempt_id: Some(1),
            cancellation: tokio_util::sync::CancellationToken::new(),
        };
        assert!(!should_clear_switch_prompt(&prompt, "AA:BB:CC:DD:EE:FF"));

        prompt.switching = false;
        assert!(should_clear_switch_prompt(&prompt, "AA:BB:CC:DD:EE:FF"));
        assert!(!should_clear_switch_prompt(&prompt, "00:00:00:00:00:00"));
    }

    #[test]
    fn active_session_detection_does_not_depend_on_state_lock_availability() {
        let token = tokio_util::sync::CancellationToken::new();
        assert!(connection_token_is_active(&token));
        token.cancel();
        assert!(!connection_token_is_active(&token));
    }

    #[test]
    fn keyboard_device_selection_wraps_without_guessing_unknown_selection() {
        let devices = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(
            cycle_device_selection(&devices, Some("a"), false).as_deref(),
            Some("c")
        );
        assert_eq!(
            cycle_device_selection(&devices, Some("c"), true).as_deref(),
            Some("a")
        );
        assert_eq!(
            cycle_device_selection(&devices, Some("missing"), true).as_deref(),
            Some("a")
        );
        assert_eq!(cycle_device_selection(&[], None, true), None);
    }

    #[test]
    fn keyboard_mode_cycles_only_from_confirmed_state() {
        assert_eq!(
            next_airpods_mode(&AirPodsNoiseControlMode::Transparency, false),
            Some(AirPodsNoiseControlMode::Adaptive)
        );
        assert_eq!(
            next_airpods_mode(&AirPodsNoiseControlMode::NoiseCancellation, true),
            Some(AirPodsNoiseControlMode::Off)
        );
        assert_eq!(
            next_airpods_mode(&AirPodsNoiseControlMode::Unknown(0xFE), true),
            None
        );
        assert_eq!(
            next_nothing_anc_mode(NothingAncMode::Transparency),
            NothingAncMode::Off
        );
    }

    #[test]
    fn model_information_refreshes_the_initial_placeholder_name() {
        let stored = DeviceData {
            name: "Casey's AirPods".to_string(),
            type_: DeviceType::AirPods,
            information: None,
        };
        assert_eq!(
            refreshed_device_name("Unknown Device", Some(&stored)),
            "Casey's AirPods"
        );
        assert_eq!(refreshed_device_name("Current", None), "Current");
    }
}
