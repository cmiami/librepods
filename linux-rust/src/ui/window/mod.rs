#![allow(clippy::uninlined_format_args)]

mod update;
mod view;

use crate::bluetooth::aacp::{AACPEvent, ControlCommandIdentifiers};
use crate::bluetooth::managers::DeviceManagers;
use crate::devices::enums::{
    AirPodsNoiseControlMode, AirPodsState, DeviceData, DeviceState, DeviceType, NothingAncMode,
    NothingState,
};
use crate::ui::airpods::airpods_view;
use crate::ui::messages::BluetoothUIMessage;
use crate::ui::nothing::nothing_view;
use crate::utils::{
    DevicePreferences, MyTheme, load_app_settings, load_device_preferences, load_devices,
    update_app_settings as persist_app_settings,
};
use iced::widget::{Space, button, combo_box, container, pick_list, row, scrollable, text};
use iced::{
    Background, Border, Center, Element, Length, Padding, Size, Subscription, Task, Theme, daemon,
    keyboard, window,
};
use log::{debug, error, warn};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;
use tokio::sync::mpsc::UnboundedReceiver;

pub(super) const APP_INITIAL_WIDTH: f32 = 560.0;
pub(super) const CONTENT_MAX_WIDTH: f32 = 720.0;

pub(super) fn app_window_settings() -> window::Settings {
    window::Settings {
        min_size: Some(Size::new(360.0, 420.0)),
        size: Size::new(APP_INITIAL_WIDTH, 760.0),
        icon: app_icon(),
        platform_specific: window::settings::PlatformSpecific {
            application_id: "io.github.cmiami.librepods".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn app_icon() -> Option<window::Icon> {
    let rgba = ::image::load_from_memory(include_bytes!("../../../assets/icon.png"))
        .ok()?
        .into_rgba8();
    let (width, height) = rgba.dimensions();
    window::icon::from_rgba(rgba.into_raw(), width, height).ok()
}

fn default_nothing_state() -> NothingState {
    NothingState {
        anc_mode: None,
        anc_mode_state: combo_box::State::new(vec![
            NothingAncMode::Off,
            NothingAncMode::Transparency,
            NothingAncMode::AdaptiveNoiseCancellation,
            NothingAncMode::LowNoiseCancellation,
            NothingAncMode::MidNoiseCancellation,
            NothingAncMode::HighNoiseCancellation,
        ]),
    }
}

fn load_device_entry(mac: &str) -> Option<DeviceData> {
    load_devices().get(mac).cloned()
}

fn parse_nothing_anc_mode_packet(value: &[u8]) -> Option<NothingAncMode> {
    if value.len() != 13 || !matches!(value.get(0..4), Some([0x55, 0x20 | 0x60, 0x01, 0x0F])) {
        return None;
    }
    NothingAncMode::from_byte(value[9])
}

fn build_airpods_state(
    mac: &str,
    device_managers: &Arc<RwLock<HashMap<String, DeviceManagers>>>,
) -> Option<AirPodsState> {
    let device_name = load_device_entry(mac)
        .map(|device| device.name)
        .unwrap_or_else(|| "Unknown Device".to_string());
    let device_managers = device_managers.read().ok()?;
    let device_manager = device_managers.get(mac)?;
    let aacp_manager = device_manager.get_aacp()?;
    let aacp_manager_state = aacp_manager.state.clone();
    let takeover_pause_status = device_managers
        .get(mac)
        .and_then(DeviceManagers::get_media_controller)
        .map_or_else(Default::default, |controller| {
            controller.takeover_pause_status_now()
        });
    let state = match aacp_manager_state.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            warn!("Could not acquire AACP state lock in build_airpods_state");
            return None;
        }
    };
    let control_value = |identifier| {
        state
            .control_command_status_list
            .iter()
            .find(|status| status.identifier == identifier)
            .and_then(|status| match status.value.as_slice() {
                [0x01] => Some(true),
                [0x02] => Some(false),
                _ => None,
            })
    };
    let allow_off_mode = control_value(ControlCommandIdentifiers::AllowOffOption);
    let mut modes = vec![
        AirPodsNoiseControlMode::Transparency,
        AirPodsNoiseControlMode::NoiseCancellation,
        AirPodsNoiseControlMode::Adaptive,
    ];
    if allow_off_mode == Some(true) {
        modes.insert(0, AirPodsNoiseControlMode::Off);
    }
    Some(AirPodsState {
        device_name,
        battery: state.battery_info.clone(),
        noise_control_mode: state
            .control_command_status_list
            .iter()
            .find_map(|status| {
                if status.identifier == ControlCommandIdentifiers::ListeningMode {
                    status
                        .value
                        .first()
                        .copied()
                        .map(AirPodsNoiseControlMode::from_byte)
                } else {
                    None
                }
            })
            .unwrap_or(AirPodsNoiseControlMode::Unknown(0)),
        noise_control_state: combo_box::State::new(modes),
        conversation_awareness_enabled: control_value(
            ControlCommandIdentifiers::ConversationDetectConfig,
        ),
        personalized_volume_enabled: control_value(ControlCommandIdentifiers::AdaptiveVolumeConfig),
        allow_off_mode,
        takeover_pause_status,
    })
}

fn ensure_airpods_state(
    mac: &str,
    device_states: &mut HashMap<String, DeviceState>,
    device_managers: &Arc<RwLock<HashMap<String, DeviceManagers>>>,
) {
    if device_states.contains_key(mac) {
        return;
    }
    if let Some(state) = build_airpods_state(mac, device_managers) {
        device_states.insert(mac.to_string(), DeviceState::AirPods(state));
    }
}

pub fn start_ui(
    ui_rx: UnboundedReceiver<BluetoothUIMessage>,
    start_minimized: bool,
    exit_on_window_close: bool,
    device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
    shutdown: tokio_util::sync::CancellationToken,
) -> iced::Result {
    let ui_rx = Arc::new(Mutex::new(ui_rx));
    daemon(
        move || {
            App::new(
                Arc::clone(&ui_rx),
                start_minimized,
                exit_on_window_close,
                Arc::clone(&device_managers),
                shutdown.clone(),
            )
        },
        App::update,
        App::view,
    )
    .title(App::title)
    .subscription(App::subscription)
    .theme(App::theme)
    .run()
}

pub struct App {
    pub(super) window: Option<window::Id>,
    pub(super) selected_tab: Tab,
    pub(super) selected_device: Option<String>,
    pub(super) theme_state: combo_box::State<MyTheme>,
    pub(super) selected_theme: MyTheme,
    pub(super) stem_control: bool,
    pub(super) theme_write_pending: Option<MyTheme>,
    pub(super) stem_control_write_pending: Option<bool>,
    pub(super) ui_rx: Arc<Mutex<UnboundedReceiver<BluetoothUIMessage>>>,
    pub(super) bluetooth_state: BluetoothState,
    pub(super) device_states: HashMap<String, DeviceState>,
    pub(super) device_sessions: HashMap<String, DeviceSessionGeneration>,
    pub(super) device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
    pub(super) switch_prompt: Option<SwitchPrompt>,
    pub(super) device_preferences: Arc<HashMap<String, DevicePreferences>>,
    pub(super) feedback: Option<UiFeedback>,
    pub(super) pending_actions: HashSet<PendingAction>,
    pub(super) pending_expected_values: HashMap<PendingAction, Vec<u8>>,
    pub(super) pending_action_operations: HashMap<PendingAction, DeviceOperationId>,
    pub(super) rename_original_names: HashMap<String, String>,
    pub(super) next_device_operation: u64,
    pub(super) next_handoff_attempt: u64,
    pub(super) exit_on_window_close: bool,
    pub(super) backend_running: bool,
    pub(super) shutting_down: bool,
    pub(super) shutdown: tokio_util::sync::CancellationToken,
}

pub struct BluetoothState {
    pub(super) connected_devices: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct SwitchPrompt {
    pub(super) device_mac: String,
    pub(super) device_name: String,
    pub(super) source_mac: String,
    pub(super) source_type: String,
    pub(super) switching: bool,
    pub(super) error: Option<String>,
    pub(super) attempt_id: Option<u64>,
    pub(super) cancellation: tokio_util::sync::CancellationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FeedbackKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub(super) struct UiFeedback {
    pub(super) kind: FeedbackKind,
    pub(super) message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DeviceAction {
    ListeningMode,
    PersonalizedVolume,
    ConversationAwareness,
    AllowOffMode,
    Rename,
    NothingAnc,
    AutoConnect,
    SwitchAudioOnConnect,
}

impl DeviceAction {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::ListeningMode => "listening mode",
            Self::PersonalizedVolume => "personalized volume",
            Self::ConversationAwareness => "conversation awareness",
            Self::AllowOffMode => "Off listening mode",
            Self::Rename => "device name",
            Self::NothingAnc => "noise cancellation mode",
            Self::AutoConnect => "auto-connect",
            Self::SwitchAudioOnConnect => "automatic audio switching",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PendingAction {
    pub(super) device_mac: String,
    pub(super) action: DeviceAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeviceOperationId(u64);

const fn operation_is_current(
    current: Option<DeviceOperationId>,
    result: DeviceOperationId,
) -> bool {
    matches!(current, Some(current) if current.0 == result.0)
}

/// The latest backend session observed for a Bluetooth address. Disconnected
/// generations stay in this map as tombstones so a delayed duplicate
/// `DeviceConnected` cannot resurrect a session that already ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeviceSessionGeneration {
    pub(super) session_id: crate::ui::messages::DeviceSessionId,
    pub(super) connected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConnectionGenerationAcceptance {
    NewGeneration,
    CurrentGeneration,
    Stale,
}

pub(super) const fn connection_generation_acceptance(
    current: Option<DeviceSessionGeneration>,
    incoming: crate::ui::messages::DeviceSessionId,
) -> ConnectionGenerationAcceptance {
    match current {
        None => ConnectionGenerationAcceptance::NewGeneration,
        Some(current) if incoming > current.session_id => {
            ConnectionGenerationAcceptance::NewGeneration
        }
        Some(current) if incoming == current.session_id && current.connected => {
            ConnectionGenerationAcceptance::CurrentGeneration
        }
        Some(_) => ConnectionGenerationAcceptance::Stale,
    }
}

pub(super) const fn session_generation_is_current(
    current: Option<DeviceSessionGeneration>,
    incoming: crate::ui::messages::DeviceSessionId,
) -> bool {
    matches!(
        current,
        Some(DeviceSessionGeneration {
            session_id,
            connected: true,
        }) if session_id == incoming
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyboardShortcut {
    DeviceTab,
    SettingsTab,
    PreviousDevice,
    NextDevice,
    DismissHandoff,
    AcceptHandoff,
    CycleListeningMode,
    ToggleAutoConnect,
    ToggleAudioSwitching,
    ToggleConversationAwareness,
    TogglePersonalizedVolume,
    ToggleAllowOffMode,
    ToggleTakeoverPause,
    ToggleStemControls,
}

impl BluetoothState {
    pub fn new() -> Self {
        Self {
            connected_devices: Vec::new(),
        }
    }
}

fn keyboard_shortcut_message(event: keyboard::Event) -> Option<Message> {
    let keyboard::Event::KeyPressed {
        key,
        physical_key,
        modifiers,
        repeat: false,
        ..
    } = event
    else {
        return None;
    };
    let latin_key = key
        .to_latin(physical_key)
        .map(|key| key.to_ascii_lowercase());
    classify_keyboard_shortcut(key.as_ref(), latin_key, modifiers).map(Message::KeyboardShortcut)
}

fn classify_keyboard_shortcut(
    key: keyboard::Key<&str>,
    latin_key: Option<char>,
    modifiers: keyboard::Modifiers,
) -> Option<KeyboardShortcut> {
    use iced::keyboard::key::Named;

    match (key, modifiers) {
        (keyboard::Key::Named(Named::Escape), keyboard::Modifiers::NONE) => {
            return Some(KeyboardShortcut::DismissHandoff);
        }
        (keyboard::Key::Named(Named::Enter), modifiers)
            if modifiers == keyboard::Modifiers::COMMAND =>
        {
            return Some(KeyboardShortcut::AcceptHandoff);
        }
        (keyboard::Key::Named(Named::ArrowUp), keyboard::Modifiers::ALT) => {
            return Some(KeyboardShortcut::PreviousDevice);
        }
        (keyboard::Key::Named(Named::ArrowDown), keyboard::Modifiers::ALT) => {
            return Some(KeyboardShortcut::NextDevice);
        }
        _ => {}
    }

    if modifiers == keyboard::Modifiers::COMMAND {
        return match latin_key {
            Some('1') => Some(KeyboardShortcut::DeviceTab),
            Some('2') => Some(KeyboardShortcut::SettingsTab),
            _ => None,
        };
    }
    if modifiers != keyboard::Modifiers::ALT {
        return None;
    }
    match latin_key {
        Some('m') => Some(KeyboardShortcut::CycleListeningMode),
        Some('a') => Some(KeyboardShortcut::ToggleAutoConnect),
        Some('s') => Some(KeyboardShortcut::ToggleAudioSwitching),
        Some('c') => Some(KeyboardShortcut::ToggleConversationAwareness),
        Some('p') => Some(KeyboardShortcut::TogglePersonalizedVolume),
        Some('o') => Some(KeyboardShortcut::ToggleAllowOffMode),
        Some('r') => Some(KeyboardShortcut::ToggleTakeoverPause),
        Some('t') => Some(KeyboardShortcut::ToggleStemControls),
        _ => None,
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::enum_variant_names)]
pub(super) enum Message {
    WindowOpened(window::Id),
    WindowClosed(window::Id),
    KeyboardShortcut(KeyboardShortcut),
    SelectTab(Tab),
    DeviceSelected(String),
    ThemeSelected(MyTheme),
    ThemeSaveResult {
        theme: MyTheme,
        result: Result<(), String>,
    },
    StemControlChanged(bool),
    StemControlSaveResult {
        enabled: bool,
        result: Result<(), String>,
    },
    StemControlEnableResult(Result<usize, String>),
    NoOp,
    CopyToClipboard(String),
    BluetoothMessage(BluetoothUIMessage),
    SwitchAudioToThisDevice(String, String),
    SwitchAudioResult {
        device_mac: String,
        attempt_id: u64,
        result: Result<(), String>,
    },
    DismissSwitchPrompt,
    SetNoiseControlMode {
        device_mac: String,
        mode: AirPodsNoiseControlMode,
    },
    SetTakeoverPause {
        device_mac: String,
        duration_secs: Option<u64>,
    },
    ResumeTakeover(String),
    AutoConnectChanged {
        device_mac: String,
        enabled: bool,
    },
    SwitchAudioOnConnectChanged {
        device_mac: String,
        enabled: bool,
    },
    DevicePreferenceSaveResult {
        pending: PendingAction,
        operation_id: DeviceOperationId,
        enabled: bool,
        result: Result<(), String>,
    },
    AdaptiveVolumeChanged {
        device_mac: String,
        enabled: bool,
    },
    ConversationAwarenessChanged {
        device_mac: String,
        enabled: bool,
    },
    AllowOffModeChanged {
        device_mac: String,
        enabled: bool,
    },
    SetNothingAncMode {
        device_mac: String,
        mode: NothingAncMode,
    },
    RenameDevice {
        device_mac: String,
        new_name: String,
    },
    RenameInput {
        device_mac: String,
        new_name: String,
    },
    DeviceCommandResult {
        pending: PendingAction,
        operation_id: DeviceOperationId,
        result: Result<(), String>,
    },
    DeviceCommandTimeout {
        pending: PendingAction,
        operation_id: DeviceOperationId,
    },
    ShutdownTimeout,
    RenameResult {
        pending: PendingAction,
        operation_id: DeviceOperationId,
        new_name: String,
        result: Result<(), String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Tab {
    Device,
    Settings,
}

impl App {
    #[allow(clippy::field_reassign_with_default)]
    fn new(
        ui_rx: Arc<Mutex<UnboundedReceiver<BluetoothUIMessage>>>,
        start_minimized: bool,
        exit_on_window_close: bool,
        device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> (Self, Task<Message>) {
        let wait_task = Task::perform(wait_for_message(Arc::clone(&ui_rx)), |msg| msg);

        let (window, open_task) = if start_minimized {
            (None, Task::none())
        } else {
            let (id, open) = window::open(app_window_settings());
            (Some(id), open.map(Message::WindowOpened))
        };

        let settings = load_app_settings();
        let selected_theme = settings.theme;
        let stem_control = settings.stem_control;
        let bluetooth_state = BluetoothState::new();

        let device_states = HashMap::new();
        (
            Self {
                window,
                selected_tab: Tab::Device,
                selected_device: None,
                theme_state: combo_box::State::new(vec![
                    MyTheme::Light,
                    MyTheme::Dark,
                    MyTheme::Dracula,
                    MyTheme::Nord,
                    MyTheme::SolarizedLight,
                    MyTheme::SolarizedDark,
                    MyTheme::GruvboxLight,
                    MyTheme::GruvboxDark,
                    MyTheme::CatppuccinLatte,
                    MyTheme::CatppuccinFrappe,
                    MyTheme::CatppuccinMacchiato,
                    MyTheme::CatppuccinMocha,
                    MyTheme::TokyoNight,
                    MyTheme::TokyoNightStorm,
                    MyTheme::TokyoNightLight,
                    MyTheme::KanagawaWave,
                    MyTheme::KanagawaDragon,
                    MyTheme::KanagawaLotus,
                    MyTheme::Moonfly,
                    MyTheme::Nightfly,
                    MyTheme::Oxocarbon,
                    MyTheme::Ferra,
                ]),
                selected_theme,
                stem_control,
                theme_write_pending: None,
                stem_control_write_pending: None,
                ui_rx,
                bluetooth_state,
                device_states,
                device_sessions: HashMap::new(),
                device_managers,
                switch_prompt: None,
                device_preferences: load_device_preferences(),
                feedback: None,
                pending_actions: HashSet::new(),
                pending_expected_values: HashMap::new(),
                pending_action_operations: HashMap::new(),
                rename_original_names: HashMap::new(),
                next_device_operation: 0,
                next_handoff_attempt: 0,
                exit_on_window_close,
                backend_running: true,
                shutting_down: false,
                shutdown,
            },
            Task::batch(vec![open_task, wait_task]),
        )
    }

    fn title(&self, _id: window::Id) -> String {
        "LibrePods".to_string()
    }

    fn theme(&self, _id: window::Id) -> Theme {
        self.selected_theme.into()
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            window::close_events().map(Message::WindowClosed),
            keyboard::listen().filter_map(keyboard_shortcut_message),
        ])
    }

    pub(super) fn aacp_manager_for(
        &self,
        device_mac: &str,
    ) -> Option<Arc<crate::bluetooth::aacp::AACPManager>> {
        self.device_managers
            .read()
            .ok()
            .and_then(|managers| managers.get(device_mac).and_then(DeviceManagers::get_aacp))
    }

    pub(super) fn is_current_device_session(
        &self,
        device_mac: &str,
        session_id: crate::ui::messages::DeviceSessionId,
    ) -> bool {
        session_generation_is_current(self.device_sessions.get(device_mac).copied(), session_id)
    }

    pub(super) fn att_manager_for(
        &self,
        device_mac: &str,
    ) -> Option<Arc<crate::bluetooth::att::ATTManager>> {
        self.device_managers
            .read()
            .ok()
            .and_then(|managers| managers.get(device_mac).and_then(DeviceManagers::get_att))
    }

    pub(super) fn takeover_tx_for(
        &self,
        device_mac: &str,
    ) -> Option<tokio::sync::mpsc::UnboundedSender<crate::media_controller::TakeoverPauseCommand>>
    {
        self.device_managers.read().ok().and_then(|managers| {
            managers
                .get(device_mac)
                .and_then(DeviceManagers::get_takeover_tx)
        })
    }

    pub(super) fn begin_action(&mut self, pending: PendingAction) -> Option<DeviceOperationId> {
        if !self.pending_actions.insert(pending.clone()) {
            self.feedback = Some(UiFeedback {
                kind: FeedbackKind::Info,
                message: format!("Already updating {}.", pending.action.label()),
            });
            return None;
        }
        self.next_device_operation = self.next_device_operation.wrapping_add(1);
        let operation_id = DeviceOperationId(self.next_device_operation);
        self.pending_action_operations
            .insert(pending.clone(), operation_id);
        self.feedback = Some(UiFeedback {
            kind: FeedbackKind::Info,
            message: format!("Updating {}…", pending.action.label()),
        });
        Some(operation_id)
    }

    pub(super) fn is_current_action(
        &self,
        pending: &PendingAction,
        operation_id: DeviceOperationId,
    ) -> bool {
        self.pending_actions.contains(pending)
            && operation_is_current(
                self.pending_action_operations.get(pending).copied(),
                operation_id,
            )
    }

    pub(super) fn finish_action(
        &mut self,
        pending: &PendingAction,
        kind: FeedbackKind,
        message: impl Into<String>,
    ) {
        self.pending_actions.remove(pending);
        self.pending_expected_values.remove(pending);
        self.pending_action_operations.remove(pending);
        self.feedback = Some(UiFeedback {
            kind,
            message: message.into(),
        });
    }

    pub(super) fn expect_action_value(&mut self, pending: &PendingAction, value: Vec<u8>) {
        self.pending_expected_values.insert(pending.clone(), value);
    }

    pub(super) fn confirm_action(
        &mut self,
        device_mac: &str,
        action: DeviceAction,
        actual_value: &[u8],
    ) {
        let pending = PendingAction {
            device_mac: device_mac.to_string(),
            action,
        };
        let matches_expected = self
            .pending_expected_values
            .get(&pending)
            .is_some_and(|expected| expected == actual_value);
        if !matches_expected {
            return;
        }
        if self.pending_actions.remove(&pending) {
            self.pending_expected_values.remove(&pending);
            self.pending_action_operations.remove(&pending);
            self.feedback = Some(UiFeedback {
                kind: FeedbackKind::Success,
                message: format!("AirPods confirmed the new {}.", action.label()),
            });
        }
    }

    pub(super) fn begin_shutdown(&mut self) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        self.shutting_down = true;
        if !self.backend_running {
            self.shutdown.cancel();
            return iced::exit();
        }
        self.feedback = Some(UiFeedback {
            kind: FeedbackKind::Info,
            message: "Restoring audio and closing Bluetooth sessions…".to_string(),
        });
        self.shutdown.cancel();
        Task::perform(
            async { tokio::time::sleep(std::time::Duration::from_secs(22)).await },
            |()| Message::ShutdownTimeout,
        )
    }
}

async fn wait_for_message(ui_rx: Arc<Mutex<UnboundedReceiver<BluetoothUIMessage>>>) -> Message {
    let mut rx = ui_rx.lock().await;
    match rx.recv().await {
        Some(msg) => Message::BluetoothMessage(msg),
        None => {
            error!("UI message channel closed");
            Message::BluetoothMessage(BluetoothUIMessage::Quit)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConnectionGenerationAcceptance, DeviceOperationId, DeviceSessionGeneration,
        KeyboardShortcut, classify_keyboard_shortcut, connection_generation_acceptance,
        operation_is_current, parse_nothing_anc_mode_packet, session_generation_is_current,
    };
    use crate::devices::enums::NothingAncMode;
    use iced::keyboard::{Key, Modifiers, key};

    #[test]
    fn nothing_anc_packet_requires_the_full_protocol_frame() {
        let packet = [
            0x55, 0x60, 0x01, 0x0F, 0xF0, 0x03, 0x00, 0x00, 0x01, 0x07, 0x00, 0x00, 0x00,
        ];
        assert!(matches!(
            parse_nothing_anc_mode_packet(&packet),
            Some(NothingAncMode::Transparency)
        ));

        assert!(parse_nothing_anc_mode_packet(&packet[..10]).is_none());
        let mut wrong_command = packet;
        wrong_command[3] = 0x42;
        assert!(parse_nothing_anc_mode_packet(&wrong_command).is_none());
    }

    #[test]
    fn disconnected_generations_are_tombstones() {
        let connected = DeviceSessionGeneration {
            session_id: 7,
            connected: true,
        };
        let disconnected = DeviceSessionGeneration {
            connected: false,
            ..connected
        };

        assert_eq!(
            connection_generation_acceptance(None, 7),
            ConnectionGenerationAcceptance::NewGeneration
        );
        assert_eq!(
            connection_generation_acceptance(Some(connected), 7),
            ConnectionGenerationAcceptance::CurrentGeneration
        );
        assert_eq!(
            connection_generation_acceptance(Some(connected), 6),
            ConnectionGenerationAcceptance::Stale
        );
        assert_eq!(
            connection_generation_acceptance(Some(disconnected), 7),
            ConnectionGenerationAcceptance::Stale,
            "a delayed duplicate connection must not resurrect a disconnected session"
        );
        assert_eq!(
            connection_generation_acceptance(Some(disconnected), 8),
            ConnectionGenerationAcceptance::NewGeneration
        );
        assert!(session_generation_is_current(Some(connected), 7));
        assert!(!session_generation_is_current(Some(disconnected), 7));
        assert!(!session_generation_is_current(Some(connected), 6));
    }

    #[test]
    fn keyboard_shortcuts_require_deliberate_modifiers() {
        assert_eq!(
            classify_keyboard_shortcut(Key::Character("1"), Some('1'), Modifiers::COMMAND,),
            Some(KeyboardShortcut::DeviceTab)
        );
        assert_eq!(
            classify_keyboard_shortcut(Key::Named(key::Named::ArrowDown), None, Modifiers::ALT,),
            Some(KeyboardShortcut::NextDevice)
        );
        assert_eq!(
            classify_keyboard_shortcut(Key::Character("m"), Some('m'), Modifiers::ALT),
            Some(KeyboardShortcut::CycleListeningMode)
        );
        assert_eq!(
            classify_keyboard_shortcut(Key::Character("m"), Some('m'), Modifiers::NONE),
            None,
            "plain typing must never trigger a device action"
        );
        assert_eq!(
            classify_keyboard_shortcut(
                Key::Character("m"),
                Some('m'),
                Modifiers::ALT | Modifiers::CTRL,
            ),
            None,
            "AltGr-like combinations must not trigger shortcuts"
        );
    }

    #[test]
    fn late_operation_results_cannot_complete_a_replacement_operation() {
        let ended_operation = DeviceOperationId(41);
        let replacement_operation = DeviceOperationId(42);
        assert!(operation_is_current(
            Some(replacement_operation),
            replacement_operation
        ));
        assert!(!operation_is_current(
            Some(replacement_operation),
            ended_operation
        ));
        assert!(!operation_is_current(None, ended_operation));
    }
}
