use crate::devices::airpods::AirPodsInformation;
use crate::devices::enums::{AirPodsNoiseControlMode, AirPodsState};
use crate::devices::model_map::AirPodsModel;
use crate::ui::battery_view::battery_view;
use crate::ui::window::{DeviceAction, Message, PendingAction};
use crate::utils::DevicePreferences;
use iced::widget::button::Style;
use iced::widget::{Row, button, column, container, row, text, text_input, toggler};
use iced::{Background, Border, Center, Color, Length, Padding, Theme};
use log::debug;
use std::collections::{HashMap, HashSet};

// ── shared constants ─────────────────────────────────────────────────
const CONTENT_MAX_WIDTH: f32 = 620.0;
const CARD_RADIUS: f32 = 8.0;
const LABEL_SIZE: f32 = 15.0;
const SECTION_LABEL_SIZE: f32 = 13.0;

#[allow(clippy::field_reassign_with_default)]
pub fn airpods_view<'a>(
    mac: &'a str,
    airpods_info: Option<AirPodsInformation>,
    state: &'a AirPodsState,
    device_preferences: &HashMap<String, DevicePreferences>,
    pending_actions: &HashSet<PendingAction>,
) -> iced::widget::Container<'a, Message> {
    let mac = mac.to_string();
    let model_number = airpods_info.as_ref().map(|info| info.model_number.as_str());

    // ── hero: device image + battery ──────────────────────────────
    let hero: iced::Element<'_, Message> =
        match model_number.and_then(AirPodsModel::from_model_number) {
            Some(model) => container(
                column![
                    text(state.device_name.clone()).size(20),
                    battery_view(&state.battery, model),
                ]
                .spacing(16)
                .align_x(Center),
            )
            .width(Length::Fill)
            .max_width(CONTENT_MAX_WIDTH)
            .padding(Padding::from([8.0, 0.0]))
            .center_x(Length::Fill)
            .into(),
            None => {
                let label = model_number.unwrap_or("Unknown");
                debug!("No AirPods artwork mapping found for model number {label} on device {mac}");
                container(
                    column![
                        text(state.device_name.clone()).size(20),
                        text(format!("Model {label} · artwork not available")).size(LABEL_SIZE),
                    ]
                    .spacing(6)
                    .align_x(Center),
                )
                .width(Length::Fill)
                .max_width(CONTENT_MAX_WIDTH)
                .padding(16)
                .style(card_style)
                .into()
            }
        };

    // ── name (rename on Enter) ────────────────────────────────────
    let rename_pending = action_is_pending(pending_actions, &mac, DeviceAction::Rename);
    let rename_input = text_input("Device name", &state.device_name)
        .padding(Padding::from([10.0, 8.0]))
        .style(|theme: &Theme, _status| text_input::Style {
            background: Background::Color(Color::TRANSPARENT),
            border: Border::default(),
            icon: Default::default(),
            placeholder: theme.palette().text.scale_alpha(0.72),
            value: theme.palette().text,
            selection: theme.palette().primary,
        })
        .width(Length::Fill);
    let rename_input = if rename_pending {
        rename_input
    } else {
        rename_input
            .on_input({
                let mac = mac.clone();
                move |new_name| Message::RenameInput {
                    device_mac: mac.clone(),
                    new_name,
                }
            })
            .on_submit({
                let mac = mac.clone();
                let name = state.device_name.clone();
                Message::RenameDevice {
                    device_mac: mac,
                    new_name: name,
                }
            })
    };
    let rename_row = card(
        row![
            text("Name").size(LABEL_SIZE),
            rename_input,
            text(if rename_pending {
                "Saving…"
            } else {
                "Press Enter"
            })
            .size(12)
            .style(|theme: &Theme| text::Style {
                color: Some(theme.palette().text.scale_alpha(0.72)),
            }),
        ]
        .align_y(Center)
        .spacing(12),
    );

    // ── listening mode ────────────────────────────────────────────
    let mut mode_row = Row::new().spacing(4).width(Length::Fill);
    let mut modes = vec![
        AirPodsNoiseControlMode::Transparency,
        AirPodsNoiseControlMode::Adaptive,
        AirPodsNoiseControlMode::NoiseCancellation,
    ];
    if state.allow_off_mode == Some(true) {
        modes.insert(0, AirPodsNoiseControlMode::Off);
    }
    for mode in modes {
        mode_row = mode_row.push(listening_mode_button(
            &mac,
            state,
            mode,
            action_is_pending(pending_actions, &mac, DeviceAction::ListeningMode),
        ));
    }
    let listening_mode_section = column![
        section_label("Listening Mode"),
        container(mode_row)
            .padding(Padding::from([4.0, 4.0]))
            .style(card_style)
    ]
    .spacing(6);

    // ── audio ─────────────────────────────────────────────────────
    let audio_section = column![
        section_label("Audio"),
        card(
            column![
                device_toggle_row(
                    "Personalized Volume",
                    state.personalized_volume_enabled,
                    action_is_pending(pending_actions, &mac, DeviceAction::PersonalizedVolume),
                    {
                        let mac = mac.clone();
                        move |is_enabled| Message::AdaptiveVolumeChanged {
                            device_mac: mac.clone(),
                            enabled: is_enabled,
                        }
                    }
                ),
                divider(),
                device_toggle_row(
                    "Conversation Awareness",
                    state.conversation_awareness_enabled,
                    action_is_pending(pending_actions, &mac, DeviceAction::ConversationAwareness),
                    {
                        let mac = mac.clone();
                        move |is_enabled| Message::ConversationAwarenessChanged {
                            device_mac: mac.clone(),
                            enabled: is_enabled,
                        }
                    }
                ),
            ]
            .spacing(10),
        ),
    ]
    .spacing(6);

    // ── takeover ─────────────────────────────────────────────────
    let takeover_section = column![
        section_label("Takeover"),
        card(takeover_controls(
            mac.clone(),
            state.takeover_pause_status.is_paused(),
            state.takeover_pause_status.remaining(),
        )),
    ]
    .spacing(6);

    // ── behavior ──────────────────────────────────────────────────
    let behavior_section = column![
        section_label("Behavior"),
        card(
            column![
                toggle_row(
                    "Auto-connect When In Ear",
                    device_preferences
                        .get(&mac)
                        .map(|prefs| prefs.auto_connect)
                        .unwrap_or(false),
                    action_is_pending(pending_actions, &mac, DeviceAction::AutoConnect),
                    {
                        let mac = mac.clone();
                        move |is_enabled| Message::AutoConnectChanged {
                            device_mac: mac.clone(),
                            enabled: is_enabled,
                        }
                    }
                ),
                divider(),
                toggle_row(
                    "Switch Audio After Connect",
                    device_preferences
                        .get(&mac)
                        .map(|prefs| prefs.switch_audio_on_connect)
                        .unwrap_or(false),
                    action_is_pending(pending_actions, &mac, DeviceAction::SwitchAudioOnConnect,),
                    {
                        let mac = mac.clone();
                        move |is_enabled| Message::SwitchAudioOnConnectChanged {
                            device_mac: mac.clone(),
                            enabled: is_enabled,
                        }
                    }
                ),
                divider(),
                device_toggle_row(
                    "Allow Off Mode",
                    state.allow_off_mode,
                    action_is_pending(pending_actions, &mac, DeviceAction::AllowOffMode),
                    {
                        let mac = mac.clone();
                        move |is_enabled| Message::AllowOffModeChanged {
                            device_mac: mac.clone(),
                            enabled: is_enabled,
                        }
                    }
                ),
            ]
            .spacing(10),
        ),
    ]
    .spacing(6);

    // ── details ───────────────────────────────────────────────────
    let details = build_details_card(airpods_info);

    // ── assemble ──────────────────────────────────────────────────
    let content = column![
        hero,
        rename_row,
        listening_mode_section,
        audio_section,
        takeover_section,
        behavior_section,
        details,
    ]
    .width(Length::Fill)
    .max_width(CONTENT_MAX_WIDTH)
    .spacing(12)
    .align_x(Center);

    container(content).padding(16).center_x(Length::Fill)
}

// ── details card ─────────────────────────────────────────────────────

fn build_details_card<'a>(
    airpods_info: Option<AirPodsInformation>,
) -> iced::widget::Container<'a, Message> {
    let mut rows = column![].spacing(10);

    if let Some(info) = airpods_info {
        let serial_label = masked_serial(&info.serial_number);
        rows = rows
            .push(info_row(
                "Model",
                text(info.model_number).size(LABEL_SIZE).into(),
            ))
            .push(divider())
            .push(info_row(
                "Manufacturer",
                text(info.manufacturer).size(LABEL_SIZE).into(),
            ))
            .push(divider())
            .push(info_row(
                "Serial",
                button(text(format!("{serial_label}  Copy")).size(LABEL_SIZE))
                    .style(tertiary_button_style)
                    .padding(Padding::from([8.0, 10.0]))
                    .on_press(Message::CopyToClipboard(info.serial_number))
                    .into(),
            ));
    } else {
        rows = rows.push(text("Device information not available yet").size(LABEL_SIZE));
    }

    container(column![section_label("Details"), card(rows)].spacing(6))
}

// ── listening mode button ────────────────────────────────────────────

fn listening_mode_button(
    mac: &str,
    state: &AirPodsState,
    mode: AirPodsNoiseControlMode,
    pending: bool,
) -> iced::widget::Button<'static, Message> {
    let selected = state.noise_control_mode == mode;
    let label = match mode {
        AirPodsNoiseControlMode::NoiseCancellation => "Noise\nCancellation",
        AirPodsNoiseControlMode::Transparency => "Transparency",
        AirPodsNoiseControlMode::Adaptive => "Adaptive",
        AirPodsNoiseControlMode::Off => "Off",
        AirPodsNoiseControlMode::Unknown(_) => "Unknown",
    };
    let mac = mac.to_string();
    let control = button(
        text(label)
            .size(SECTION_LABEL_SIZE)
            .align_x(Center)
            .width(Length::Fill),
    )
    .style(move |theme: &Theme, status| pill_style(theme, status, selected))
    .padding(Padding::from([12.0, 8.0]))
    .width(Length::FillPortion(1));
    if pending {
        control
    } else {
        control.on_press(Message::SetNoiseControlMode {
            device_mac: mac,
            mode,
        })
    }
}

fn takeover_controls(
    mac: String,
    paused: bool,
    remaining: Option<std::time::Duration>,
) -> iced::Element<'static, Message> {
    if paused {
        return row![
            text(takeover_status_label(remaining))
                .size(LABEL_SIZE)
                .width(Length::Fill),
            button(text("Resume").size(LABEL_SIZE))
                .style(primary_button_style)
                .padding(Padding::from([8.0, 12.0]))
                .on_press(Message::ResumeTakeover(mac))
        ]
        .align_y(Center)
        .spacing(12)
        .into();
    }

    column![
        row![
            text("Automatic Takeover")
                .size(LABEL_SIZE)
                .width(Length::Fill),
            button(text("Pause").size(LABEL_SIZE))
                .style(secondary_button_style)
                .padding(Padding::from([8.0, 12.0]))
                .on_press(Message::SetTakeoverPause {
                    device_mac: mac.clone(),
                    duration_secs: None,
                })
        ]
        .align_y(Center)
        .spacing(12),
        divider(),
        row![
            pause_interval_button(&mac, "1m", 60),
            pause_interval_button(&mac, "5m", 5 * 60),
            pause_interval_button(&mac, "15m", 15 * 60),
            pause_interval_button(&mac, "1hr", 60 * 60),
        ]
        .spacing(6)
    ]
    .spacing(10)
    .into()
}

fn pause_interval_button(
    mac: &str,
    label: &'static str,
    duration_secs: u64,
) -> iced::widget::Button<'static, Message> {
    button(text(label).size(SECTION_LABEL_SIZE).align_x(Center))
        .style(secondary_button_style)
        .padding(Padding::from([8.0, 6.0]))
        .width(Length::FillPortion(1))
        .on_press(Message::SetTakeoverPause {
            device_mac: mac.to_string(),
            duration_secs: Some(duration_secs),
        })
}

fn takeover_status_label(remaining: Option<std::time::Duration>) -> String {
    match remaining {
        Some(duration) => format!("Paused ({} left)", format_duration(duration)),
        None => "Paused".to_string(),
    }
}

fn format_duration(duration: std::time::Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 60 * 60 {
        let hours = secs.div_ceil(60 * 60);
        format!("{hours}h")
    } else if secs >= 60 {
        let minutes = secs.div_ceil(60);
        format!("{minutes}m")
    } else {
        format!("{secs}s")
    }
}

// ── reusable primitives ──────────────────────────────────────────────

fn toggle_row<'a>(
    label: &'a str,
    enabled: bool,
    pending: bool,
    on_toggle: impl Fn(bool) -> Message + 'a,
) -> iced::Element<'a, Message> {
    let toggle = toggler(enabled).spacing(0).size(24);
    let toggle = if pending {
        toggle
    } else {
        toggle.on_toggle(on_toggle)
    };
    row![
        column![
            text(label).size(LABEL_SIZE),
            if pending {
                text("Updating…").size(12)
            } else {
                text("").size(12)
            }
        ]
        .spacing(2)
        .width(Length::Fill),
        toggle
    ]
    .align_y(Center)
    .spacing(12)
    .into()
}

fn device_toggle_row<'a>(
    label: &'a str,
    enabled: Option<bool>,
    pending: bool,
    on_toggle: impl Fn(bool) -> Message + 'a,
) -> iced::Element<'a, Message> {
    let toggle = toggler(enabled.unwrap_or(false)).spacing(0).size(24);
    let toggle = if pending || enabled.is_none() {
        toggle
    } else {
        toggle.on_toggle(on_toggle)
    };
    let status = if pending {
        "Updating…"
    } else if enabled.is_none() {
        "Waiting for device…"
    } else {
        ""
    };
    row![
        column![text(label).size(LABEL_SIZE), text(status).size(12)]
            .spacing(2)
            .width(Length::Fill),
        toggle
    ]
    .align_y(Center)
    .spacing(12)
    .into()
}

fn info_row<'a>(label: &'a str, value: iced::Element<'a, Message>) -> iced::Element<'a, Message> {
    row![text(label).size(LABEL_SIZE).width(Length::Fill), value]
        .align_y(Center)
        .into()
}

fn section_label<'a>(label: &'a str) -> iced::Element<'a, Message> {
    text(label)
        .size(SECTION_LABEL_SIZE)
        .style(|theme: &Theme| text::Style {
            color: Some(theme.palette().text.scale_alpha(0.76)),
        })
        .into()
}

fn divider<'a>() -> iced::Element<'a, Message> {
    container("")
        .height(1)
        .width(Length::Fill)
        .style(|theme: &Theme| container::Style {
            background: Some(Background::Color(theme.palette().text.scale_alpha(0.08))),
            ..Default::default()
        })
        .into()
}

/// Wraps content in a standard card container — same look everywhere.
fn card<'a>(content: impl Into<iced::Element<'a, Message>>) -> container::Container<'a, Message> {
    container(content)
        .padding(Padding::from([12.0, 14.0]))
        .style(card_style)
}

// ── styles ───────────────────────────────────────────────────────────

fn card_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme.palette().primary.scale_alpha(0.12))),
        border: Border {
            width: 0.0,
            color: Color::TRANSPARENT,
            radius: CARD_RADIUS.into(),
        },
        ..Default::default()
    }
}

fn pill_style(theme: &Theme, status: button::Status, selected: bool) -> button::Style {
    let interaction_alpha: f32 = match status {
        button::Status::Hovered => 0.08,
        button::Status::Pressed => 0.14,
        button::Status::Disabled => -0.04,
        button::Status::Active => 0.0,
    };
    if selected {
        button::Style {
            text_color: theme.palette().text,
            background: Some(Background::Color(
                theme
                    .palette()
                    .primary
                    .scale_alpha((0.28 + interaction_alpha).max(0.08)),
            )),
            border: Border {
                width: 0.0,
                color: Color::TRANSPARENT,
                radius: 10.0.into(),
            },
            ..Default::default()
        }
    } else {
        button::Style {
            text_color: theme.palette().text.scale_alpha(
                if matches!(status, button::Status::Disabled) {
                    0.5
                } else {
                    0.82
                },
            ),
            background: Some(Background::Color(
                theme
                    .palette()
                    .primary
                    .scale_alpha(interaction_alpha.max(0.0)),
            )),
            border: Border {
                width: 0.0,
                color: Color::TRANSPARENT,
                radius: 10.0.into(),
            },
            ..Default::default()
        }
    }
}

fn primary_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered => theme.palette().primary.scale_alpha(0.88),
        button::Status::Pressed => theme.palette().primary.scale_alpha(0.72),
        button::Status::Disabled => theme.palette().primary.scale_alpha(0.35),
        button::Status::Active => theme.palette().primary,
    };
    button::Style {
        text_color: theme.palette().background,
        background: Some(Background::Color(background)),
        border: Border {
            width: 0.0,
            color: Color::TRANSPARENT,
            radius: 10.0.into(),
        },
        ..Default::default()
    }
}

fn secondary_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let alpha = match status {
        button::Status::Hovered => 0.24,
        button::Status::Pressed => 0.30,
        button::Status::Disabled => 0.06,
        button::Status::Active => 0.16,
    };
    button::Style {
        text_color: theme.palette().text.scale_alpha(
            if matches!(status, button::Status::Disabled) {
                0.55
            } else {
                1.0
            },
        ),
        background: Some(Background::Color(
            theme.palette().primary.scale_alpha(alpha),
        )),
        border: Border {
            width: 0.0,
            color: Color::TRANSPARENT,
            radius: 10.0.into(),
        },
        ..Default::default()
    }
}

fn tertiary_button_style(theme: &Theme, status: button::Status) -> Style {
    Style {
        text_color: theme.palette().text.scale_alpha(
            if matches!(status, button::Status::Disabled) {
                0.55
            } else {
                1.0
            },
        ),
        background: Some(Background::Color(theme.palette().primary.scale_alpha(
            match status {
                button::Status::Hovered => 0.16,
                button::Status::Pressed => 0.22,
                button::Status::Disabled => 0.0,
                button::Status::Active => 0.08,
            },
        ))),
        border: Border::default().rounded(8),
        ..Default::default()
    }
}

fn action_is_pending(
    pending_actions: &HashSet<PendingAction>,
    device_mac: &str,
    action: DeviceAction,
) -> bool {
    pending_actions.contains(&PendingAction {
        device_mac: device_mac.to_string(),
        action,
    })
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
        return suffix;
    }
    format!("••••{suffix}")
}

#[cfg(test)]
mod tests {
    use super::{format_duration, masked_serial};
    use std::time::Duration;

    #[test]
    fn serials_are_masked_without_breaking_unicode() {
        assert_eq!(masked_serial("ABCDEFGHIJ"), "••••GHIJ");
        assert_eq!(masked_serial("耳机12"), "耳机12");
    }

    #[test]
    fn pause_duration_rounds_up_for_clear_feedback() {
        assert_eq!(format_duration(Duration::from_secs(61)), "2m");
        assert_eq!(format_duration(Duration::from_secs(3601)), "2h");
    }
}
