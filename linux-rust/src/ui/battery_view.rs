use crate::bluetooth::aacp::{BatteryInfo, BatteryStatus};
use crate::devices::model_map::AirPodsModel;
use iced::widget::{Space, column, container, image, row, text};
use iced::{Center, Element, Length};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use super::window::Message;

pub fn battery_view<'a>(battery: &[BatteryInfo], model: AirPodsModel) -> Element<'a, Message> {
    let buds_width = 132.0;
    let case_width = 112.0;

    let left = battery
        .iter()
        .find(|b| b.component as u8 == 0x04)
        .filter(|b| should_show_bud_battery(b));
    let right = battery
        .iter()
        .find(|b| b.component as u8 == 0x02)
        .filter(|b| should_show_bud_battery(b));
    let case = battery
        .iter()
        .find(|b| b.component as u8 == 0x08)
        .filter(|b| should_show_case_percent(b));
    let headphone = battery
        .iter()
        .find(|b| b.component as u8 == 0x01)
        .filter(|b| should_show_bud_battery(b));

    let (buds_handle, case_handle) = cached_handles(model);

    if model.is_headphones() {
        let content = column![
            image(buds_handle)
                .height(Length::Fixed(116.0))
                .content_fit(iced::ContentFit::Contain),
            battery_component("Headphones", headphone),
        ]
        .spacing(10)
        .align_x(Center);

        return container(content)
            .padding(16)
            .width(Length::Fill)
            .center_x(Length::Fill)
            .into();
    }

    let buds_img = image(buds_handle)
        .width(Length::Fixed(buds_width))
        .content_fit(iced::ContentFit::Contain);

    let buds_battery: Element<'a, Message> = if left.is_some() || right.is_some() {
        row![
            battery_component("Left", left).width(Length::FillPortion(1)),
            battery_component("Right", right).width(Length::FillPortion(1)),
        ]
        .width(Length::Fixed(buds_width))
        .align_y(Center)
        .into()
    } else if let Some(headphones) = headphone {
        battery_component("Headphones", Some(headphones)).into()
    } else {
        Space::new().height(30).into()
    };

    let buds_column: Element<'a, Message> =
        container(column![buds_img, Space::new().height(8), buds_battery].align_x(Center))
            .width(Length::Shrink)
            .into();

    let case_img = image(case_handle)
        .width(Length::Fixed(case_width))
        .content_fit(iced::ContentFit::Contain);
    let case_column: Element<'a, Message> = container(
        column![
            case_img,
            Space::new().height(8),
            battery_component("Case", case)
        ]
        .align_x(Center),
    )
    .width(Length::Shrink)
    .into();

    container(
        row![buds_column, case_column]
            .spacing(12)
            .align_y(Center)
            .width(Length::Shrink)
            .padding(16),
    )
    .width(Length::Shrink)
    .center_x(Length::Shrink)
    .into()
}

fn battery_component<'a>(
    component: &'a str,
    battery: Option<&BatteryInfo>,
) -> iced::widget::Container<'a, Message> {
    let value = battery
        .map(battery_label)
        .unwrap_or_else(|| "—".to_string());
    container(
        column![
            text(component).size(13),
            text(value).size(20).align_x(Center).width(Length::Shrink),
        ]
        .spacing(2)
        .align_x(Center),
    )
    .width(Length::Shrink)
    .height(46)
    .center_x(Length::Shrink)
    .center_y(Length::Shrink)
}

fn battery_label(battery: &BatteryInfo) -> String {
    let suffix = if battery.status == BatteryStatus::Charging {
        " \u{26A1}"
    } else {
        ""
    };
    format!("{}%{}", battery.level, suffix)
}

fn should_show_bud_battery(battery: &BatteryInfo) -> bool {
    battery.status != BatteryStatus::Disconnected && battery.level <= 100
}

fn should_show_case_percent(battery: &BatteryInfo) -> bool {
    should_show_bud_battery(battery)
}

fn cached_handles(model: AirPodsModel) -> (image::Handle, image::Handle) {
    static CACHE: OnceLock<Mutex<HashMap<AirPodsModel, (image::Handle, image::Handle)>>> =
        OnceLock::new();

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut cache) = cache.lock() else {
        return handles_from_embedded_images(model);
    };

    cache
        .entry(model)
        .or_insert_with(|| handles_from_embedded_images(model))
        .clone()
}

fn handles_from_embedded_images(model: AirPodsModel) -> (image::Handle, image::Handle) {
    (
        image::Handle::from_bytes(model.buds_image_bytes().to_vec()),
        image::Handle::from_bytes(model.case_image_bytes().to_vec()),
    )
}

#[cfg(test)]
mod tests {
    use super::{battery_label, should_show_case_percent};
    use crate::bluetooth::aacp::{BatteryComponent, BatteryInfo, BatteryStatus};

    fn battery(level: u8, status: BatteryStatus) -> BatteryInfo {
        BatteryInfo {
            component: BatteryComponent::Case,
            level,
            status,
        }
    }

    #[test]
    fn zero_percent_case_is_visible() {
        assert!(should_show_case_percent(&battery(
            0,
            BatteryStatus::NotCharging
        )));
    }

    #[test]
    fn charging_state_is_not_color_only() {
        assert_eq!(
            battery_label(&battery(42, BatteryStatus::Charging)),
            "42% ⚡"
        );
    }
}
