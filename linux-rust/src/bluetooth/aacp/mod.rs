mod handlers;
mod packets;

use crate::devices::airpods::AirPodsInformation;
use crate::devices::enums::{DeviceData, DeviceInformation, DeviceType};
use crate::utils::log_device_label;
use bluer::{
    Address, AddressType, Error, Result,
    l2cap::{Security, SecurityLevel, SeqPacket, Socket, SocketAddr},
};
use log::{debug, error, info};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

const PSM: u16 = 0x1001;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const SEND_QUEUE_TIMEOUT: Duration = Duration::from_secs(2);
const HEADER_BYTES: [u8; 4] = [0x04, 0x00, 0x04, 0x00];

pub mod opcodes {
    pub const SET_FEATURE_FLAGS: u8 = 0x4D;
    pub const REQUEST_NOTIFICATIONS: u8 = 0x0F;
    pub const BATTERY_INFO: u8 = 0x04;
    pub const CONTROL_COMMAND: u8 = 0x09;
    pub const EAR_DETECTION: u8 = 0x06;
    pub const CONVERSATION_AWARENESS: u8 = 0x4B;
    pub const INFORMATION: u8 = 0x1D;
    pub const RENAME: u8 = 0x1A;
    pub const PROXIMITY_KEYS_REQ: u8 = 0x30;
    pub const PROXIMITY_KEYS_RSP: u8 = 0x31;
    pub const STEM_PRESS: u8 = 0x19;
    pub const EQ_DATA: u8 = 0x53;
    pub const CONNECTED_DEVICES: u8 = 0x2E;
    pub const AUDIO_SOURCE: u8 = 0x0E;
    pub const SMART_ROUTING: u8 = 0x10;
    pub const SMART_ROUTING_RESP: u8 = 0x11;
    #[allow(dead_code)]
    pub const SEND_CONNECTED_MAC: u8 = 0x14;
    #[allow(dead_code)]
    pub const HEADTRACKING: u8 = 0x17;
    #[allow(dead_code)]
    pub const TIPI_3: u8 = 0x0C;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ControlCommandStatus {
    pub identifier: ControlCommandIdentifiers,
    pub value: Vec<u8>,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlCommandIdentifiers {
    MicMode = 0x01,
    ButtonSendMode = 0x05,
    VoiceTrigger = 0x12,
    SingleClickMode = 0x14,
    DoubleClickMode = 0x15,
    ClickHoldMode = 0x16,
    DoubleClickInterval = 0x17,
    ClickHoldInterval = 0x18,
    ListeningModeConfigs = 0x1A,
    OneBudAncMode = 0x1B,
    CrownRotationDirection = 0x1C,
    ListeningMode = 0x0D,
    AutoAnswerMode = 0x1E,
    ChimeVolume = 0x1F,
    VolumeSwipeInterval = 0x23,
    CallManagementConfig = 0x24,
    VolumeSwipeMode = 0x25,
    AdaptiveVolumeConfig = 0x26,
    SoftwareMuteConfig = 0x27,
    ConversationDetectConfig = 0x28,
    Ssl = 0x29,
    HearingAid = 0x2C,
    AutoAncStrength = 0x2E,
    HpsGainSwipe = 0x2F,
    HrmState = 0x30,
    InCaseToneConfig = 0x31,
    SiriMultitoneConfig = 0x32,
    HearingAssistConfig = 0x33,
    AllowOffOption = 0x34,
    StemConfig = 0x39,
    SleepDetectionConfig = 0x35,
    AllowAutoConnect = 0x36,
    EarDetectionConfig = 0x0A,
    AutomaticConnectionConfig = 0x20,
    OwnsConnection = 0x06,
}

impl ControlCommandIdentifiers {
    pub(super) fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x01 => Some(Self::MicMode),
            0x05 => Some(Self::ButtonSendMode),
            0x12 => Some(Self::VoiceTrigger),
            0x14 => Some(Self::SingleClickMode),
            0x15 => Some(Self::DoubleClickMode),
            0x16 => Some(Self::ClickHoldMode),
            0x17 => Some(Self::DoubleClickInterval),
            0x18 => Some(Self::ClickHoldInterval),
            0x1A => Some(Self::ListeningModeConfigs),
            0x1B => Some(Self::OneBudAncMode),
            0x1C => Some(Self::CrownRotationDirection),
            0x0D => Some(Self::ListeningMode),
            0x1E => Some(Self::AutoAnswerMode),
            0x1F => Some(Self::ChimeVolume),
            0x23 => Some(Self::VolumeSwipeInterval),
            0x24 => Some(Self::CallManagementConfig),
            0x25 => Some(Self::VolumeSwipeMode),
            0x26 => Some(Self::AdaptiveVolumeConfig),
            0x27 => Some(Self::SoftwareMuteConfig),
            0x28 => Some(Self::ConversationDetectConfig),
            0x29 => Some(Self::Ssl),
            0x2C => Some(Self::HearingAid),
            0x2E => Some(Self::AutoAncStrength),
            0x2F => Some(Self::HpsGainSwipe),
            0x30 => Some(Self::HrmState),
            0x31 => Some(Self::InCaseToneConfig),
            0x32 => Some(Self::SiriMultitoneConfig),
            0x33 => Some(Self::HearingAssistConfig),
            0x34 => Some(Self::AllowOffOption),
            0x39 => Some(Self::StemConfig),
            0x35 => Some(Self::SleepDetectionConfig),
            0x36 => Some(Self::AllowAutoConnect),
            0x0A => Some(Self::EarDetectionConfig),
            0x20 => Some(Self::AutomaticConnectionConfig),
            0x06 => Some(Self::OwnsConnection),
            _ => None,
        }
    }
}

impl std::fmt::Display for ControlCommandIdentifiers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            ControlCommandIdentifiers::MicMode => "Mic Mode",
            ControlCommandIdentifiers::ButtonSendMode => "Button Send Mode",
            ControlCommandIdentifiers::VoiceTrigger => "Voice Trigger",
            ControlCommandIdentifiers::SingleClickMode => "Single Click Mode",
            ControlCommandIdentifiers::DoubleClickMode => "Double Click Mode",
            ControlCommandIdentifiers::ClickHoldMode => "Click Hold Mode",
            ControlCommandIdentifiers::DoubleClickInterval => "Double Click Interval",
            ControlCommandIdentifiers::ClickHoldInterval => "Click Hold Interval",
            ControlCommandIdentifiers::ListeningModeConfigs => "Listening Mode Configs",
            ControlCommandIdentifiers::OneBudAncMode => "One Bud ANC Mode",
            ControlCommandIdentifiers::CrownRotationDirection => "Crown Rotation Direction",
            ControlCommandIdentifiers::ListeningMode => "Listening Mode",
            ControlCommandIdentifiers::AutoAnswerMode => "Auto Answer Mode",
            ControlCommandIdentifiers::ChimeVolume => "Chime Volume",
            ControlCommandIdentifiers::VolumeSwipeInterval => "Volume Swipe Interval",
            ControlCommandIdentifiers::CallManagementConfig => "Call Management Config",
            ControlCommandIdentifiers::VolumeSwipeMode => "Volume Swipe Mode",
            ControlCommandIdentifiers::AdaptiveVolumeConfig => "Adaptive Volume Config",
            ControlCommandIdentifiers::SoftwareMuteConfig => "Software Mute Config",
            ControlCommandIdentifiers::ConversationDetectConfig => "Conversation Detect Config",
            ControlCommandIdentifiers::Ssl => "SSL",
            ControlCommandIdentifiers::HearingAid => "Hearing Aid",
            ControlCommandIdentifiers::AutoAncStrength => "Auto ANC Strength",
            ControlCommandIdentifiers::HpsGainSwipe => "HPS Gain Swipe",
            ControlCommandIdentifiers::HrmState => "HRM State",
            ControlCommandIdentifiers::InCaseToneConfig => "In Case Tone Config",
            ControlCommandIdentifiers::SiriMultitoneConfig => "Siri Multitone Config",
            ControlCommandIdentifiers::HearingAssistConfig => "Hearing Assist Config",
            ControlCommandIdentifiers::AllowOffOption => "Allow Off Option",
            ControlCommandIdentifiers::StemConfig => "Stem Config",
            ControlCommandIdentifiers::SleepDetectionConfig => "Sleep Detection Config",
            ControlCommandIdentifiers::AllowAutoConnect => "Allow Auto Connect",
            ControlCommandIdentifiers::EarDetectionConfig => "Ear Detection Config",
            ControlCommandIdentifiers::AutomaticConnectionConfig => "Automatic Connection Config",
            ControlCommandIdentifiers::OwnsConnection => "Owns Connection",
        };
        write!(f, "{name}")
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum ProximityKeyType {
    Irk = 0x01,
    EncKey = 0x04,
}

impl ProximityKeyType {
    pub(super) fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x01 => Some(Self::Irk),
            0x04 => Some(Self::EncKey),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum StemPressType {
    SinglePress = 0x05,
    DoublePress = 0x06,
    TriplePress = 0x07,
    LongPress = 0x08,
}

impl StemPressType {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x05 => Some(Self::SinglePress),
            0x06 => Some(Self::DoublePress),
            0x07 => Some(Self::TriplePress),
            0x08 => Some(Self::LongPress),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StemPressBudType {
    Left = 0x01,
    Right = 0x02,
}

impl StemPressBudType {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x01 => Some(Self::Left),
            0x02 => Some(Self::Right),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSourceType {
    None = 0x00,
    Call = 0x01,
    Media = 0x02,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryComponent {
    Headphone = 1,
    Left = 4,
    Right = 2,
    Case = 8,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryStatus {
    Charging = 1,
    NotCharging = 2,
    Disconnected = 4,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarDetectionStatus {
    InEar = 0x00,
    OutOfEar = 0x01,
    InCase = 0x02,
    Disconnected = 0x03,
}

impl EarDetectionStatus {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x00 => Some(Self::InEar),
            0x01 => Some(Self::OutOfEar),
            0x02 => Some(Self::InCase),
            0x03 => Some(Self::Disconnected),
            _ => None,
        }
    }
}

impl AudioSourceType {
    pub(super) fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x00 => Some(Self::None),
            0x01 => Some(Self::Call),
            0x02 => Some(Self::Media),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSource {
    pub mac: String,
    pub r#type: AudioSourceType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatteryInfo {
    pub component: BatteryComponent,
    pub level: u8,
    pub status: BatteryStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedDevice {
    pub mac: String,
    pub info1: u8,
    pub info2: u8,
    pub r#type: Option<String>,
}

#[derive(Debug, Clone)]
pub enum AACPEvent {
    BatteryInfo(Vec<BatteryInfo>),
    /// Privacy-minimized information update used to refresh model-specific UI
    /// without placing serial numbers or keys on the event bus.
    ModelNumber(String),
    ControlCommand(ControlCommandStatus),
    EarDetection(Vec<EarDetectionStatus>, Vec<EarDetectionStatus>),
    ConversationalAwareness(u8),
    AudioSource(AudioSource),
    ConnectedDevices(Vec<ConnectedDevice>, Vec<ConnectedDevice>),
    OwnershipToFalseRequest,
    StemPress(StemPressType, StemPressBudType),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AirPodsLEKeys {
    pub irk: String,
    pub enc_key: String,
}

impl std::fmt::Debug for AirPodsLEKeys {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AirPodsLEKeys")
            .field("irk", &"[REDACTED]")
            .field("enc_key", &"[REDACTED]")
            .finish()
    }
}

pub struct AACPManagerState {
    pub sender: Option<mpsc::Sender<Vec<u8>>>,
    pub control_command_status_list: Vec<ControlCommandStatus>,
    pub control_command_subscribers:
        HashMap<ControlCommandIdentifiers, Vec<watch::Sender<Option<Vec<u8>>>>>,
    pub disconnect_subscribers: Vec<mpsc::UnboundedSender<()>>,
    pub owns: bool,
    pub old_connected_devices: Vec<ConnectedDevice>,
    pub connected_devices: Vec<ConnectedDevice>,
    pub audio_source: Option<AudioSource>,
    pub battery_info: Vec<BatteryInfo>,
    pub conversational_awareness_status: u8,
    pub old_ear_detection_status: Vec<EarDetectionStatus>,
    pub ear_detection_status: Vec<EarDetectionStatus>,
    pub(super) event_tx: Option<mpsc::Sender<AACPEvent>>,
    pub airpods_mac: Option<Address>,
    ownership_waiters: Vec<OwnershipWaiter>,
    audio_source_generation: u64,
    next_ownership_waiter_id: u64,
}

struct OwnershipWaiter {
    id: u64,
    expected_local_mac: String,
    minimum_generation: u64,
    confirmation_tx: oneshot::Sender<()>,
}

impl AACPManagerState {
    fn new() -> Self {
        AACPManagerState {
            sender: None,
            control_command_status_list: Vec::new(),
            control_command_subscribers: HashMap::new(),
            disconnect_subscribers: Vec::new(),
            owns: false,
            old_connected_devices: Vec::new(),
            connected_devices: Vec::new(),
            audio_source: None,
            battery_info: Vec::new(),
            conversational_awareness_status: 0,
            old_ear_detection_status: Vec::new(),
            ear_detection_status: Vec::new(),
            event_tx: None,
            airpods_mac: None,
            ownership_waiters: Vec::new(),
            audio_source_generation: 0,
            next_ownership_waiter_id: 0,
        }
    }
}

#[derive(Clone)]
pub struct AACPManager {
    pub state: Arc<Mutex<AACPManagerState>>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    cancellation_token: CancellationToken,
    owns_task_set: bool,
}

fn parse_mac_bytes(mac: &str) -> Option<Vec<u8>> {
    let bytes = mac
        .split(':')
        .map(|s| u8::from_str_radix(s, 16))
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    (bytes.len() == 6).then_some(bytes)
}

fn reversed_mac_bytes(mac: &str) -> Option<Vec<u8>> {
    let mut bytes = parse_mac_bytes(mac)?;
    bytes.reverse();
    Some(bytes)
}

impl AACPManager {
    pub fn new() -> Self {
        AACPManager {
            state: Arc::new(Mutex::new(AACPManagerState::new())),
            tasks: Arc::new(Mutex::new(JoinSet::new())),
            cancellation_token: CancellationToken::new(),
            owns_task_set: true,
        }
    }

    pub fn cancel(&self) {
        self.cancellation_token.cancel();
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.clone()
    }

    fn worker_clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            tasks: Arc::new(Mutex::new(JoinSet::new())),
            cancellation_token: self.cancellation_token.clone(),
            owns_task_set: false,
        }
    }

    pub async fn connect(&mut self, addr: Address) -> Result<()> {
        info!(
            "AACPManager connecting to {} on PSM {PSM:#06X}...",
            log_device_label(&addr.to_string())
        );
        debug!("AACP transport address: {addr}");
        let target_sa = SocketAddr::new(addr, AddressType::BrEdr, PSM);

        {
            let mut state = self.state.lock().await;
            state.airpods_mac = Some(addr);
        }

        let socket = match Socket::new_seq_packet() {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to create L2CAP socket: {e}");
                return Err(Error::from(e));
            }
        };
        socket.set_security(Security {
            level: SecurityLevel::Medium,
            key_size: 0,
        })?;

        let seq_packet =
            match tokio::time::timeout(CONNECT_TIMEOUT, socket.connect(target_sa)).await {
                Ok(Ok(s)) => Arc::new(s),
                Ok(Err(e)) => {
                    error!("L2CAP connect failed: {e}");
                    return Err(Error::from(e));
                }
                Err(_) => {
                    error!("L2CAP connect timed out");
                    return Err(Error::from(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "AACP L2CAP connect timed out",
                    )));
                }
            };

        // Wait for connection to be fully established
        let start = Instant::now();
        loop {
            match seq_packet.peer_addr() {
                Ok(peer) if peer.cid != 0 => break,
                Ok(_) => { /* still waiting */ }
                Err(e) => {
                    if e.raw_os_error() == Some(107) {
                        // ENOTCONN
                        error!("Peer has disconnected during connection setup.");
                        return Err(Error::from(std::io::Error::new(
                            std::io::ErrorKind::NotConnected,
                            "AACP peer disconnected during connection setup",
                        )));
                    }
                    error!("Error getting peer address: {e}");
                }
            }
            if start.elapsed() >= CONNECT_TIMEOUT {
                error!("Timed out waiting for L2CAP connection to be fully established.");
                return Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "AACP L2CAP peer address was not ready before timeout",
                )));
            }
            sleep(POLL_INTERVAL).await;
        }

        info!(
            "AACP L2CAP connection established with {}",
            log_device_label(&addr.to_string())
        );

        let (tx, rx) = mpsc::channel(128);

        let manager_recv = self.worker_clone();
        let manager_send = self.worker_clone();
        {
            let mut state = self.state.lock().await;
            state.sender = Some(tx);
        }

        let mut tasks = self.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(recv_thread(manager_recv, seq_packet.clone()));
        tasks.spawn(send_thread(
            manager_send,
            rx,
            seq_packet,
            self.cancellation_token.clone(),
        ));

        Ok(())
    }

    pub(super) async fn send_packet(&self, data: &[u8]) -> Result<()> {
        let sender = self.state.lock().await.sender.clone();
        if let Some(sender) = sender {
            tokio::select! {
                () = self.cancellation_token.cancelled() => Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "AACP connection cancelled",
                ))),
                result = tokio::time::timeout(SEND_QUEUE_TIMEOUT, sender.send(data.to_vec())) => match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => {
                        error!("Failed to send packet to channel: {error}");
                        Err(Error::from(std::io::Error::new(
                            std::io::ErrorKind::NotConnected,
                            "L2CAP send channel closed",
                        )))
                    }
                    Err(_) => Err(Error::from(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "AACP send queue remained full",
                    ))),
                },
            }
        } else {
            error!("Cannot send packet, sender is not available.");
            Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "L2CAP stream not connected",
            )))
        }
    }

    pub(super) async fn send_data_packet(&self, data: &[u8]) -> Result<()> {
        let packet = [HEADER_BYTES.as_slice(), data].concat();
        self.send_packet(&packet).await
    }

    pub async fn set_event_channel(&self, tx: mpsc::Sender<AACPEvent>) {
        let mut state = self.state.lock().await;
        state.event_tx = Some(tx);
    }

    /// Subscribes to the latest confirmed value for a stateful control command.
    ///
    /// A watch channel is intentional here: slow consumers may coalesce
    /// intermediate reports, but they can never miss the current device state
    /// because of a full bounded queue.
    pub async fn subscribe_to_control_command(
        &self,
        identifier: ControlCommandIdentifiers,
    ) -> watch::Receiver<Option<Vec<u8>>> {
        let mut state = self.state.lock().await;
        let initial = state
            .control_command_status_list
            .iter()
            .find(|status| status.identifier == identifier)
            .map(|status| status.value.clone());
        let (tx, rx) = watch::channel(initial);
        state
            .control_command_subscribers
            .entry(identifier)
            .or_default()
            .push(tx);
        rx
    }

    pub async fn subscribe_disconnect(&self, tx: mpsc::UnboundedSender<()>) {
        let mut state = self.state.lock().await;
        let disconnected = state.sender.is_none();
        state.disconnect_subscribers.push(tx.clone());
        drop(state);

        if disconnected {
            let _ = tx.send(());
        }
    }

    pub async fn receive_packet(&self, packet: &[u8]) {
        if !packet.starts_with(&HEADER_BYTES) {
            debug!(
                "Ignoring {}-byte packet with an invalid AACP header",
                packet.len()
            );
            return;
        }
        if packet.len() < 5 {
            debug!("Ignoring {}-byte truncated AACP packet", packet.len());
            return;
        }

        let opcode = packet[4];
        let payload = &packet[4..];

        match opcode {
            opcodes::BATTERY_INFO => self.handle_battery_info(payload).await,
            opcodes::CONTROL_COMMAND => self.handle_control_command(payload).await,
            opcodes::EAR_DETECTION => self.handle_ear_detection(packet).await,
            opcodes::CONVERSATION_AWARENESS => self.handle_conversation_awareness(packet).await,
            opcodes::INFORMATION => self.handle_information(payload).await,
            opcodes::PROXIMITY_KEYS_RSP => self.handle_proximity_keys_response(payload).await,
            opcodes::STEM_PRESS => self.handle_stem_press(payload).await,
            opcodes::AUDIO_SOURCE => self.handle_audio_source(payload).await,
            opcodes::CONNECTED_DEVICES => self.handle_connected_devices(payload).await,
            opcodes::SMART_ROUTING_RESP => self.handle_smart_routing_response(payload).await,
            opcodes::EQ_DATA => debug!("Received EQ Data"),
            _ => debug!("Received unknown packet with opcode {opcode:#04x}"),
        }
    }

    /// Requests smart-routing ownership and waits for a fresh AudioSource report
    /// naming this host. Registration happens before the packet is queued so a
    /// fast response cannot race the waiter.
    pub async fn request_ownership_and_wait(
        &self,
        target_device_mac: &str,
        expected_local_mac: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        if parse_mac_bytes(target_device_mac).is_none()
            || parse_mac_bytes(expected_local_mac).is_none()
        {
            return Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ownership request requires two six-byte MAC addresses",
            )));
        }

        let (confirmation_tx, confirmation_rx) = oneshot::channel();
        let waiter_id = {
            let mut state = self.state.lock().await;
            let id = state.next_ownership_waiter_id;
            state.next_ownership_waiter_id = state.next_ownership_waiter_id.wrapping_add(1);
            let minimum_generation = state.audio_source_generation.wrapping_add(1);
            state.ownership_waiters.push(OwnershipWaiter {
                id,
                expected_local_mac: expected_local_mac.to_ascii_uppercase(),
                minimum_generation,
                confirmation_tx,
            });
            id
        };

        if let Err(error) = self
            .send_control_command(ControlCommandIdentifiers::OwnsConnection, &[0x01])
            .await
        {
            self.remove_ownership_waiter(waiter_id).await;
            return Err(error);
        }
        if let Err(error) = self.send_hijack_request(target_device_mac).await {
            self.remove_ownership_waiter(waiter_id).await;
            self.release_ownership_best_effort().await;
            return Err(error);
        }

        let result = tokio::select! {
            () = cancellation.cancelled() => Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "ownership request cancelled by caller",
            ))),
            () = self.cancellation_token.cancelled() => Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "AACP connection closed while waiting for ownership",
            ))),
            response = tokio::time::timeout(timeout, confirmation_rx) => match response {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "AACP ownership waiter closed before confirmation",
                ))),
                Err(_) => Err(Error::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for AirPods ownership confirmation",
                ))),
            },
        };
        self.remove_ownership_waiter(waiter_id).await;
        if result.is_err() {
            self.release_ownership_best_effort().await;
        }
        result
    }

    async fn remove_ownership_waiter(&self, waiter_id: u64) {
        self.state
            .lock()
            .await
            .ownership_waiters
            .retain(|waiter| waiter.id != waiter_id);
    }

    /// Relinquishes smart-routing ownership after a later local handoff step
    /// fails. Callers receive the protocol write result so they can report a
    /// complete rollback failure instead of silently leaving ownership set.
    pub async fn release_ownership(&self) -> Result<()> {
        self.send_control_command(ControlCommandIdentifiers::OwnsConnection, &[0x00])
            .await
    }

    async fn release_ownership_best_effort(&self) {
        if let Err(error) = self.release_ownership().await {
            debug!("Could not release unconfirmed AirPods ownership: {error}");
        }
    }
}

fn confirm_ownership_waiters(state: &mut AACPManagerState) {
    let Some(source) = state.audio_source.as_ref() else {
        return;
    };
    if source.r#type == AudioSourceType::None {
        return;
    }
    let source_mac = source.mac.to_ascii_uppercase();
    let generation = state.audio_source_generation;
    let mut pending = Vec::with_capacity(state.ownership_waiters.len());
    for waiter in std::mem::take(&mut state.ownership_waiters) {
        if generation >= waiter.minimum_generation && waiter.expected_local_mac == source_mac {
            let _ = waiter.confirmation_tx.send(());
        } else {
            pending.push(waiter);
        }
    }
    state.ownership_waiters = pending;
}

impl Drop for AACPManager {
    fn drop(&mut self) {
        if self.owns_task_set && Arc::strong_count(&self.tasks) == 1 {
            self.cancellation_token.cancel();
            if let Ok(mut tasks) = self.tasks.try_lock() {
                tasks.abort_all();
            }
        }
    }
}

async fn recv_thread(manager: AACPManager, sp: Arc<SeqPacket>) {
    let token = manager.cancellation_token();
    let mut buf = vec![0u8; 1024];
    let mut notify_disconnect = false;
    loop {
        tokio::select! {
            () = token.cancelled() => {
                info!("Recv thread cancelled.");
                break;
            }
            result = sp.recv(&mut buf) => {
                match result {
                    Ok(0) => {
                        info!("Remote closed the connection.");
                        notify_disconnect = true;
                        break;
                    }
                    Ok(n) => {
                        let data = &buf[..n];
                        debug!("Received {n}-byte AACP packet");
                        manager.receive_packet(data).await;
                    }
                    Err(e) => {
                        error!("Read error: {e}");
                        notify_disconnect = true;
                        break;
                    }
                }
            }
        }
    }
    finalize_connection(&manager, notify_disconnect).await;
}

async fn finalize_connection(manager: &AACPManager, notify_disconnect: bool) {
    let disconnect_subscribers = {
        let mut state = manager.state.lock().await;
        if state.sender.is_none() {
            return;
        }

        if notify_disconnect {
            debug!(
                "Connection ended, clearing AACP state variables (owns=false, connected_devices=empty, control_command_status_list=empty)."
            );
        }

        state.sender = None;
        state.owns = false;
        state.audio_source = None;
        state.connected_devices.clear();
        state.control_command_status_list.clear();
        state.control_command_subscribers.clear();
        state.event_tx = None;
        state.ownership_waiters.clear();

        if notify_disconnect {
            std::mem::take(&mut state.disconnect_subscribers)
        } else {
            state.disconnect_subscribers.clear();
            Vec::new()
        }
    };

    manager.cancellation_token.cancel();
    for subscriber in disconnect_subscribers {
        let _ = subscriber.send(());
    }
}

async fn send_thread(
    manager: AACPManager,
    mut rx: mpsc::Receiver<Vec<u8>>,
    sp: Arc<SeqPacket>,
    token: CancellationToken,
) {
    let mut notify_disconnect = false;
    loop {
        tokio::select! {
            () = token.cancelled() => {
                info!("Send thread cancelled.");
                break;
            }
            data = rx.recv() => {
                let Some(data) = data else { break };
                let mut attempt = 1usize;
                loop {
                    let result = tokio::select! {
                        () = token.cancelled() => break,
                        result = sp.send(&data) => result,
                    };
                    match result {
                        Ok(_) => {
                            debug!("Sent {}-byte AACP packet", data.len());
                            break;
                        }
                        Err(error)
                            if is_transient_not_connected(&error)
                                && attempt < MAX_TRANSIENT_SEND_ATTEMPTS =>
                        {
                            warn_transient_send_retry(attempt);
                            let backoff = SEND_RETRY_BASE_DELAY.saturating_mul(attempt as u32);
                            tokio::select! {
                                () = token.cancelled() => break,
                                () = sleep(backoff) => {}
                            }
                            attempt += 1;
                        }
                        Err(error) => {
                            error!("Failed to send data after {attempt} attempt(s): {error}");
                            notify_disconnect = true;
                            break;
                        }
                    }
                }
                if notify_disconnect || token.is_cancelled() {
                    break;
                }
            }
        }
    }
    finalize_connection(&manager, notify_disconnect).await;
    info!("Send thread finished.");
}

const MAX_TRANSIENT_SEND_ATTEMPTS: usize = 10;
const SEND_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);

fn is_transient_not_connected(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotConnected || error.raw_os_error() == Some(107)
}

fn warn_transient_send_retry(attempt: usize) {
    log::warn!(
        "AACP transport is not connected yet; retrying send ({}/{})",
        attempt + 1,
        MAX_TRANSIENT_SEND_ATTEMPTS
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_parser_requires_exactly_six_octets() {
        assert_eq!(parse_mac_bytes("11:22:33:44:55:66").unwrap().len(), 6);
        assert!(parse_mac_bytes("11:22:33:44:55").is_none());
        assert!(parse_mac_bytes("11:22:33:44:55:66:77").is_none());
        assert!(parse_mac_bytes("11:22:33:44:55:GG").is_none());
    }

    #[test]
    fn recognizes_typed_and_linux_not_connected_errors() {
        assert!(is_transient_not_connected(&std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "not ready"
        )));
        assert!(is_transient_not_connected(
            &std::io::Error::from_raw_os_error(107)
        ));
        assert!(!is_transient_not_connected(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied"
        )));
    }

    #[tokio::test]
    async fn ownership_waiter_requires_fresh_matching_audio_source() {
        let manager = AACPManager::new();
        let (send_tx, mut send_rx) = mpsc::channel(2);
        manager.state.lock().await.sender = Some(send_tx);
        let cancellation = CancellationToken::new();
        let request_manager = manager.clone();
        let request_cancellation = cancellation.clone();
        let request = tokio::spawn(async move {
            request_manager
                .request_ownership_and_wait(
                    "AA:BB:CC:DD:EE:FF",
                    "11:22:33:44:55:66",
                    Duration::from_secs(1),
                    &request_cancellation,
                )
                .await
        });

        let queued_packet = send_rx.recv().await.expect("hijack packet queued");
        assert!(queued_packet.starts_with(&HEADER_BYTES));
        manager
            .handle_audio_source(&[0x0E, 0x00, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x02])
            .await;

        request.await.expect("request task").expect("confirmation");
        assert!(manager.state.lock().await.ownership_waiters.is_empty());
    }

    #[tokio::test]
    async fn ownership_waiter_does_not_accept_wrong_source() {
        let manager = AACPManager::new();
        let (send_tx, mut send_rx) = mpsc::channel(2);
        manager.state.lock().await.sender = Some(send_tx);
        let cancellation = CancellationToken::new();
        let request_manager = manager.clone();
        let request_cancellation = cancellation.clone();
        let request = tokio::spawn(async move {
            request_manager
                .request_ownership_and_wait(
                    "AA:BB:CC:DD:EE:FF",
                    "11:22:33:44:55:66",
                    Duration::from_millis(25),
                    &request_cancellation,
                )
                .await
        });

        let _ = send_rx.recv().await.expect("hijack packet queued");
        manager
            .handle_audio_source(&[0x0E, 0x00, 0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA, 0x02])
            .await;

        assert!(request.await.expect("request task").is_err());
        assert!(manager.state.lock().await.ownership_waiters.is_empty());
    }

    #[tokio::test]
    async fn disconnect_is_marked_inactive_before_subscribers_are_notified() {
        let manager = AACPManager::new();
        let (sender, _receiver) = mpsc::channel(1);
        manager.state.lock().await.sender = Some(sender);
        let (disconnect_tx, mut disconnect_rx) = mpsc::unbounded_channel();
        manager.subscribe_disconnect(disconnect_tx).await;

        finalize_connection(&manager, true).await;

        disconnect_rx.recv().await.expect("disconnect notification");
        assert!(manager.cancellation_token().is_cancelled());
    }
}
