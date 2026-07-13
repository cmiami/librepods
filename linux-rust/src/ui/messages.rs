use crate::bluetooth::aacp::AACPEvent;
use crate::media_controller::TakeoverPauseStatus;

pub type DeviceSessionId = u64;

#[derive(Debug, Clone)]
pub enum BluetoothUIMessage {
    OpenApp,
    ShowSwitchPrompt {
        session_id: DeviceSessionId,
        device_mac: String,
        device_name: String,
        source_mac: String,
        source_type: String,
    },
    ClearSwitchPrompt {
        session_id: DeviceSessionId,
        device_mac: String,
    },
    TakeoverPauseStatusChanged {
        session_id: DeviceSessionId,
        device_mac: String,
        status: TakeoverPauseStatus,
    },
    DeviceConnected {
        session_id: DeviceSessionId,
        device_mac: String,
    },
    DeviceDisconnected {
        session_id: DeviceSessionId,
        device_mac: String,
    },
    AACPUIEvent {
        session_id: DeviceSessionId,
        device_mac: String,
        event: AACPEvent,
    },
    ATTNotification {
        session_id: DeviceSessionId,
        device_mac: String,
        handle: u16,
        value: Vec<u8>,
    },
    BackendStopped(String),
    ShutdownComplete(Result<(), String>),
    Quit,
}
