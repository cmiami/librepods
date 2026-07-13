use crate::bluetooth::aacp::BatteryInfo;
use crate::devices::airpods::AirPodsInformation;
use crate::devices::nothing::NothingInformation;
use crate::media_controller::TakeoverPauseStatus;
use iced::widget::combo_box;
use serde::{Deserialize, Serialize};
use std::fmt::Display;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum DeviceType {
    AirPods,
    Nothing,
}

impl Display for DeviceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceType::AirPods => write!(f, "AirPods"),
            DeviceType::Nothing => write!(f, "Nothing"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
#[allow(clippy::large_enum_variant)]
pub enum DeviceInformation {
    AirPods(AirPodsInformation),
    Nothing(NothingInformation),
}

impl DeviceInformation {
    pub fn device_type(&self) -> DeviceType {
        match self {
            Self::AirPods(_) => DeviceType::AirPods,
            Self::Nothing(_) => DeviceType::Nothing,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceData {
    pub name: String,
    pub type_: DeviceType,
    pub information: Option<DeviceInformation>,
}

impl DeviceData {
    pub fn is_consistent(&self) -> bool {
        self.information
            .as_ref()
            .is_none_or(|information| information.device_type() == self.type_)
    }
}

#[cfg(test)]
mod device_data_tests {
    use super::*;
    use crate::devices::nothing::NothingInformation;

    #[test]
    fn device_data_rejects_mismatched_information_variant() {
        let device = DeviceData {
            name: "mismatched".to_string(),
            type_: DeviceType::AirPods,
            information: Some(DeviceInformation::Nothing(NothingInformation {
                serial_number: String::new(),
                firmware_version: String::new(),
            })),
        };

        assert!(!device.is_consistent());
    }
}

#[derive(Clone, Debug)]
pub enum DeviceState {
    AirPods(AirPodsState),
    Nothing(NothingState),
}

impl Display for DeviceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceState::AirPods(_) => write!(f, "AirPods State"),
            DeviceState::Nothing(_) => write!(f, "Nothing State"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AirPodsState {
    pub device_name: String,
    pub noise_control_mode: AirPodsNoiseControlMode,
    pub noise_control_state: combo_box::State<AirPodsNoiseControlMode>,
    /// `None` means the AirPods have not reported this control yet. Keeping
    /// unknown distinct from `false` prevents the UI from presenting a guess
    /// as device state.
    pub conversation_awareness_enabled: Option<bool>,
    pub personalized_volume_enabled: Option<bool>,
    pub allow_off_mode: Option<bool>,
    pub takeover_pause_status: TakeoverPauseStatus,
    pub battery: Vec<BatteryInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AirPodsNoiseControlMode {
    Off,
    NoiseCancellation,
    Transparency,
    Adaptive,
    Unknown(u8),
}

impl Display for AirPodsNoiseControlMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AirPodsNoiseControlMode::Off => write!(f, "Off"),
            AirPodsNoiseControlMode::NoiseCancellation => write!(f, "Noise Cancellation"),
            AirPodsNoiseControlMode::Transparency => write!(f, "Transparency"),
            AirPodsNoiseControlMode::Adaptive => write!(f, "Adaptive"),
            AirPodsNoiseControlMode::Unknown(value) => {
                write!(f, "Unknown (0x{value:02X})")
            }
        }
    }
}

impl AirPodsNoiseControlMode {
    pub const fn from_byte(value: u8) -> Self {
        match value {
            0x01 => AirPodsNoiseControlMode::Off,
            0x02 => AirPodsNoiseControlMode::NoiseCancellation,
            0x03 => AirPodsNoiseControlMode::Transparency,
            0x04 => AirPodsNoiseControlMode::Adaptive,
            unknown => AirPodsNoiseControlMode::Unknown(unknown),
        }
    }
    pub fn to_byte(&self) -> Option<u8> {
        match self {
            AirPodsNoiseControlMode::Off => Some(0x01),
            AirPodsNoiseControlMode::NoiseCancellation => Some(0x02),
            AirPodsNoiseControlMode::Transparency => Some(0x03),
            AirPodsNoiseControlMode::Adaptive => Some(0x04),
            AirPodsNoiseControlMode::Unknown(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct NothingState {
    /// Populated only from a validated device notification.
    pub anc_mode: Option<NothingAncMode>,
    pub anc_mode_state: combo_box::State<NothingAncMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NothingAncMode {
    Off,
    LowNoiseCancellation,
    MidNoiseCancellation,
    HighNoiseCancellation,
    AdaptiveNoiseCancellation,
    Transparency,
}

impl Display for NothingAncMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NothingAncMode::Off => write!(f, "Off"),
            NothingAncMode::LowNoiseCancellation => write!(f, "Low Noise Cancellation"),
            NothingAncMode::MidNoiseCancellation => write!(f, "Mid Noise Cancellation"),
            NothingAncMode::HighNoiseCancellation => write!(f, "High Noise Cancellation"),
            NothingAncMode::AdaptiveNoiseCancellation => write!(f, "Adaptive Noise Cancellation"),
            NothingAncMode::Transparency => write!(f, "Transparency"),
        }
    }
}
impl NothingAncMode {
    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            0x03 => Some(NothingAncMode::LowNoiseCancellation),
            0x02 => Some(NothingAncMode::MidNoiseCancellation),
            0x01 => Some(NothingAncMode::HighNoiseCancellation),
            0x04 => Some(NothingAncMode::AdaptiveNoiseCancellation),
            0x07 => Some(NothingAncMode::Transparency),
            0x05 => Some(NothingAncMode::Off),
            _ => None,
        }
    }
    pub const fn to_byte(self) -> u8 {
        match self {
            NothingAncMode::LowNoiseCancellation => 0x03,
            NothingAncMode::MidNoiseCancellation => 0x02,
            NothingAncMode::HighNoiseCancellation => 0x01,
            NothingAncMode::AdaptiveNoiseCancellation => 0x04,
            NothingAncMode::Transparency => 0x07,
            NothingAncMode::Off => 0x05,
        }
    }
}

#[cfg(test)]
mod protocol_enum_tests {
    use super::*;

    #[test]
    fn noise_control_protocol_values_are_checked() {
        assert_eq!(
            AirPodsNoiseControlMode::from_byte(0x04),
            AirPodsNoiseControlMode::Adaptive
        );
        assert_eq!(
            AirPodsNoiseControlMode::from_byte(0xFF),
            AirPodsNoiseControlMode::Unknown(0xFF)
        );
        assert_eq!(AirPodsNoiseControlMode::Unknown(0xFF).to_byte(), None);
    }

    #[test]
    fn nothing_anc_protocol_values_are_checked() {
        assert!(matches!(
            NothingAncMode::from_byte(0x07),
            Some(NothingAncMode::Transparency)
        ));
        assert!(NothingAncMode::from_byte(0xFF).is_none());
    }
}
