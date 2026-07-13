#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AirPodsModel {
    AirPods1,
    AirPods2,
    AirPods3,
    AirPods4,
    AirPods4Anc,
    AirPodsPro1,
    AirPodsPro2,
    AirPodsPro3,
    AirPodsMax,
}

impl AirPodsModel {
    pub fn from_model_number(model_number: &str) -> Option<Self> {
        match model_number {
            "A1523" | "A1722" => Some(Self::AirPods1),
            "A2032" | "A2031" => Some(Self::AirPods2),
            "A2565" | "A2564" => Some(Self::AirPods3),
            "A3053" | "A3050" | "A3054" => Some(Self::AirPods4),
            "A3056" | "A3055" | "A3057" => Some(Self::AirPods4Anc),
            "A2084" | "A2083" => Some(Self::AirPodsPro1),
            "A2931" | "A2699" | "A2698" | "A3047" | "A3048" | "A3049" => Some(Self::AirPodsPro2),
            "A3063" | "A3064" | "A3065" => Some(Self::AirPodsPro3),
            "A2096" | "A3184" => Some(Self::AirPodsMax),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::AirPods1 => "AirPods (1st generation)",
            Self::AirPods2 => "AirPods (2nd generation)",
            Self::AirPods3 => "AirPods 3rd Generation",
            Self::AirPods4 => "AirPods 4",
            Self::AirPods4Anc => "AirPods 4 with Active Noise Cancellation",
            Self::AirPodsPro1 => "AirPods Pro (1st generation)",
            Self::AirPodsPro2 => "AirPods Pro (2nd generation)",
            Self::AirPodsPro3 => "AirPods Pro (3rd generation)",
            Self::AirPodsMax => "AirPods Max",
        }
    }

    pub fn buds_image_bytes(&self) -> &'static [u8] {
        match self {
            Self::AirPods1
            | Self::AirPods2
            | Self::AirPods3
            | Self::AirPods4
            | Self::AirPods4Anc
            | Self::AirPodsPro1
            | Self::AirPodsPro2
            | Self::AirPodsPro3 => {
                include_bytes!("../../assets/airpods/airpods_buds.png")
            }
            Self::AirPodsMax => include_bytes!("../../assets/airpods/headphones.png"),
        }
    }

    pub fn case_image_bytes(&self) -> &'static [u8] {
        match self {
            Self::AirPods1
            | Self::AirPods2
            | Self::AirPods3
            | Self::AirPods4
            | Self::AirPods4Anc
            | Self::AirPodsPro1
            | Self::AirPodsPro2
            | Self::AirPodsPro3 => {
                include_bytes!("../../assets/airpods/airpods_case.png")
            }
            Self::AirPodsMax => include_bytes!("../../assets/airpods/headphones.png"),
        }
    }

    pub const fn is_headphones(self) -> bool {
        matches!(self, Self::AirPodsMax)
    }
}

#[cfg(test)]
mod tests {
    use super::AirPodsModel;

    #[test]
    fn maps_known_airpods_max_models() {
        assert_eq!(
            AirPodsModel::from_model_number("A2096"),
            Some(AirPodsModel::AirPodsMax)
        );
        assert_eq!(
            AirPodsModel::from_model_number("A3184"),
            Some(AirPodsModel::AirPodsMax)
        );
    }

    #[test]
    fn unknown_models_do_not_guess_capabilities() {
        assert_eq!(AirPodsModel::from_model_number("A0000"), None);
    }

    #[test]
    fn every_model_has_nonempty_artwork() {
        let models = [
            AirPodsModel::AirPods1,
            AirPodsModel::AirPods2,
            AirPodsModel::AirPods3,
            AirPodsModel::AirPods4,
            AirPodsModel::AirPods4Anc,
            AirPodsModel::AirPodsPro1,
            AirPodsModel::AirPodsPro2,
            AirPodsModel::AirPodsPro3,
            AirPodsModel::AirPodsMax,
        ];

        for model in models {
            assert!(!model.buds_image_bytes().is_empty());
            assert!(!model.case_image_bytes().is_empty());
        }
    }
}
