use crate::bluetooth::aacp::{AACPEvent, BatteryStatus, ControlCommandIdentifiers};
use crate::ui::messages::BluetoothUIMessage;
use crate::utils::log_device_label;
use log::{info, warn};
use tokio::sync::mpsc::UnboundedReceiver;

pub async fn run(mut messages: UnboundedReceiver<BluetoothUIMessage>) {
    while let Some(message) = messages.recv().await {
        match message {
            BluetoothUIMessage::DeviceConnected { device_mac, .. } => {
                info!("Device connected: {}", log_device_label(&device_mac));
            }
            BluetoothUIMessage::DeviceDisconnected { device_mac, .. } => {
                info!("Device disconnected: {}", log_device_label(&device_mac));
            }
            BluetoothUIMessage::ShowSwitchPrompt {
                device_name,
                source_type,
                ..
            } => warn!(
                "{device_name} is active on another device ({source_type}); interactive handoff approval is unavailable in --headless mode—restart without --headless to approve it"
            ),
            BluetoothUIMessage::AACPUIEvent {
                device_mac, event, ..
            } => {
                if let Some(status) = describe_aacp_event(&event) {
                    info!("{}: {status}", log_device_label(&device_mac));
                }
            }
            BluetoothUIMessage::Quit => break,
            BluetoothUIMessage::ShutdownComplete(result) => {
                if let Err(error) = result {
                    warn!("Shutdown cleanup was incomplete: {error}");
                }
                break;
            }
            BluetoothUIMessage::BackendStopped(error) => warn!("{error}"),
            BluetoothUIMessage::OpenApp => warn!(
                "This LibrePods process is running with --headless; stop it with Ctrl-C, then restart without --headless to open the GUI"
            ),
            BluetoothUIMessage::ClearSwitchPrompt { .. }
            | BluetoothUIMessage::TakeoverPauseStatusChanged { .. }
            | BluetoothUIMessage::ATTNotification { .. } => {}
        }
    }
}

fn describe_aacp_event(event: &AACPEvent) -> Option<String> {
    match event {
        AACPEvent::BatteryInfo(components) => {
            let values = components
                .iter()
                .map(|battery| {
                    let status = match battery.status {
                        BatteryStatus::Charging => "charging",
                        BatteryStatus::NotCharging => "not charging",
                        BatteryStatus::Disconnected => "disconnected",
                    };
                    format!("{:?} {}% ({status})", battery.component, battery.level)
                })
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!("battery: {values}"))
        }
        AACPEvent::ModelNumber(model) => Some(format!("model: {model}")),
        AACPEvent::ControlCommand(status)
            if status.identifier == ControlCommandIdentifiers::ListeningMode =>
        {
            status
                .value
                .first()
                .map(|value| format!("listening mode: 0x{value:02X}"))
        }
        AACPEvent::AudioSource(source) => Some(format!("audio source: {:?}", source.r#type)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::describe_aacp_event;
    use crate::bluetooth::aacp::{AACPEvent, BatteryComponent, BatteryInfo, BatteryStatus};

    #[test]
    fn headless_battery_output_is_human_readable() {
        let text = describe_aacp_event(&AACPEvent::BatteryInfo(vec![BatteryInfo {
            component: BatteryComponent::Left,
            level: 72,
            status: BatteryStatus::Charging,
        }]))
        .unwrap();
        assert!(text.contains("Left 72% (charging)"));
    }
}
