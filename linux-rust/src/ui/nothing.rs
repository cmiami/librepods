use crate::devices::enums::NothingState;
use crate::devices::nothing::NothingInformation;
use crate::ui::window::{DeviceAction, Message, PendingAction};
use iced::border::Radius;
use iced::overlay::menu;
use iced::widget::combo_box;
use iced::widget::text_input;
use iced::widget::{Space, column, container, text};
use iced::{Background, Border, Length, Padding, Theme};
use std::collections::HashSet;

#[allow(clippy::field_reassign_with_default)]
pub fn nothing_view<'a>(
    mac: &'a str,
    nothing_info: Option<NothingInformation>,
    state: &'a NothingState,
    pending_actions: &HashSet<PendingAction>,
) -> iced::widget::Container<'a, Message> {
    let mut information_col = iced::widget::column![];
    let mac = mac.to_string();
    if let Some(nothing_info) = nothing_info {
        information_col = information_col
            .push(text("Device Information").size(18).style(|theme: &Theme| {
                let mut style = text::Style::default();
                style.color = Some(theme.palette().primary);
                style
            }))
            .push(Space::new().height(iced::Length::from(10)))
            .push(iced::widget::row![
                text("Serial Number").size(16).style(|theme: &Theme| {
                    let mut style = text::Style::default();
                    style.color = Some(theme.palette().text);
                    style
                }),
                Space::new().width(Length::Fill),
                text(masked_serial(&nothing_info.serial_number)).size(16)
            ])
            .push(iced::widget::row![
                text("Firmware Version").size(16).style(|theme: &Theme| {
                    let mut style = text::Style::default();
                    style.color = Some(theme.palette().text);
                    style
                }),
                Space::new().width(Length::Fill),
                text(nothing_info.firmware_version).size(16)
            ]);
    } else {
        information_col =
            information_col.push(text("Device information not available yet").size(16));
    }

    let pending = pending_actions.contains(&PendingAction {
        device_mac: mac.clone(),
        action: DeviceAction::NothingAnc,
    });
    let picker: iced::Element<'_, Message> = if let Some(current_mode) = state.anc_mode.as_ref() {
        let mac = mac.clone();
        combo_box(
            &state.anc_mode_state,
            "Select noise cancellation mode",
            Some(current_mode),
            move |mode| {
                if pending {
                    Message::NoOp
                } else {
                    Message::SetNothingAncMode {
                        device_mac: mac.clone(),
                        mode,
                    }
                }
            },
        )
        .width(Length::Fill)
        .input_style(|theme: &Theme, _status| text_input::Style {
            background: Background::Color(theme.palette().primary.scale_alpha(0.14)),
            border: Border {
                width: 1.0,
                color: theme.palette().text.scale_alpha(0.4),
                radius: Radius::from(6.0),
            },
            icon: Default::default(),
            placeholder: theme.palette().text,
            value: theme.palette().text,
            selection: Default::default(),
        })
        .padding(Padding::from([10.0, 12.0]))
        .menu_style(|theme: &Theme| menu::Style {
            background: Background::Color(theme.palette().background),
            border: Border {
                width: 1.0,
                color: theme.palette().text,
                radius: Radius::from(6.0),
            },
            text_color: theme.palette().text,
            selected_text_color: theme.palette().text,
            selected_background: Background::Color(theme.palette().primary.scale_alpha(0.3)),
            shadow: Default::default(),
        })
        .into()
    } else {
        container(text("Waiting for device state…").size(14))
            .padding(Padding::from([10.0, 12.0]))
            .width(Length::Fill)
            .style(|theme: &Theme| container::Style {
                background: Some(Background::Color(theme.palette().primary.scale_alpha(0.08))),
                border: Border {
                    width: 1.0,
                    color: theme.palette().text.scale_alpha(0.25),
                    radius: Radius::from(6.0),
                },
                text_color: Some(theme.palette().text.scale_alpha(0.72)),
                ..Default::default()
            })
            .into()
    };
    let noise_control_mode = container(
        column![
            text("Noise Cancellation Mode")
                .size(16)
                .style(|theme: &Theme| {
                    let mut style = text::Style::default();
                    style.color = Some(theme.palette().text);
                    style
                }),
            picker,
            if pending {
                text("Updating…").size(13)
            } else {
                text("").size(13)
            }
        ]
        .spacing(8),
    )
    .padding(iced::Padding {
        top: 5.0,
        bottom: 5.0,
        left: 18.0,
        right: 18.0,
    })
    .style(|theme: &Theme| {
        let mut style = container::Style::default();
        style.background = Some(Background::Color(theme.palette().primary.scale_alpha(0.1)));
        let mut border = Border::default();
        border.color = theme.palette().primary.scale_alpha(0.5);
        style.border = border.rounded(8);
        style
    });

    container(column![
        noise_control_mode,
        Space::new().height(Length::from(20)),
        container(information_col)
            .style(|theme: &Theme| {
                let mut style = container::Style::default();
                style.background =
                    Some(Background::Color(theme.palette().primary.scale_alpha(0.1)));
                let mut border = Border::default();
                border.color = theme.palette().text;
                style.border = border.rounded(8);
                style
            })
            .padding(20)
    ])
    .padding(20)
    .center_x(Length::Fill)
}

fn masked_serial(serial: &str) -> String {
    let suffix: String = serial
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if serial.chars().count() <= 4 {
        suffix
    } else {
        format!("••••{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::masked_serial;

    #[test]
    fn masks_serial_numbers() {
        assert_eq!(masked_serial("123456789"), "••••6789");
    }
}
