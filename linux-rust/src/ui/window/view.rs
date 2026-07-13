#![allow(clippy::too_many_lines, clippy::uninlined_format_args)]

use super::{
    App, Background, Border, CONTENT_MAX_WIDTH, Center, DeviceData, DeviceState, DeviceType,
    Element, FeedbackKind, Length, Message, Padding, Space, SwitchPrompt, Tab, Theme, airpods_view,
    button, container, load_devices, nothing_view, pick_list, row, scrollable, text, window,
};
use iced::border::Radius;
use iced::overlay::menu;
use iced::widget::column;
use iced::widget::{combo_box, text_input, toggler};
use std::collections::HashMap;

impl App {
    #[allow(clippy::field_reassign_with_default)]
    pub(super) fn view(&self, _id: window::Id) -> Element<'_, Message> {
        let devices_list = load_devices();

        // Build device picker options
        let mut device_options: Vec<String> = devices_list.keys().cloned().collect();
        device_options.sort();

        let mut name_counts = HashMap::<String, usize>::new();
        for mac in &device_options {
            let name = devices_list
                .get(mac)
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "Unnamed device".to_string());
            *name_counts.entry(name).or_default() += 1;
        }

        let mut name_ordinals = HashMap::<String, usize>::new();
        let device_display_names: Vec<String> = device_options
            .iter()
            .map(|mac| {
                let name = devices_list
                    .get(mac)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| "Unnamed device".to_string());
                let connected = self.bluetooth_state.connected_devices.contains(mac);
                let label = if name_counts.get(&name).copied().unwrap_or_default() > 1 {
                    let ordinal = name_ordinals.entry(name.clone()).or_default();
                    *ordinal += 1;
                    format!("{name} (paired device {ordinal})")
                } else {
                    name
                };
                if connected {
                    format!("{label} (connected)")
                } else {
                    label
                }
            })
            .collect();

        let selected_index = self
            .selected_device
            .as_ref()
            .and_then(|sel| device_options.iter().position(|m| m == sel));

        let selected_label = selected_index.map(|i| device_display_names[i].clone());

        let device_picker: Element<'_, Message> = if device_display_names.is_empty() {
            text("No devices").size(14).into()
        } else {
            pick_list(
                device_display_names.clone(),
                selected_label,
                move |selected_name| {
                    let idx = device_display_names
                        .iter()
                        .position(|n| *n == selected_name)
                        .unwrap_or(0);
                    Message::DeviceSelected(device_options[idx].clone())
                },
            )
            .text_size(16)
            .width(Length::Shrink)
            .into()
        };

        let navigation_button = match self.selected_tab {
            Tab::Device => button(text("Settings").size(14))
                .style(secondary_button_style)
                .padding(Padding::from([10.0, 14.0]))
                .on_press(Message::SelectTab(Tab::Settings)),
            Tab::Settings => button(text("Back to device").size(14))
                .style(secondary_button_style)
                .padding(Padding::from([10.0, 14.0]))
                .on_press(Message::SelectTab(Tab::Device)),
        };

        let top_bar = container(
            row![
                device_picker,
                Space::new().width(Length::Fill),
                navigation_button,
            ]
            .align_y(Center)
            .spacing(12),
        )
        .width(Length::Fill)
        .max_width(CONTENT_MAX_WIDTH)
        .padding(Padding::from([12.0, 16.0]));

        let content: Element<'_, Message> = match &self.selected_tab {
            Tab::Device => {
                match &self.selected_device {
                    None => {
                        // No device selected - show placeholder
                        container(
                            column![
                                text("No device selected").size(20),
                                Space::new().height(8),
                                text(
                                    "Connect your AirPods or select a device from the picker above."
                                )
                                .size(14)
                                .style(|theme: &Theme| {
                                    let mut style = text::Style::default();
                                    style.color = Some(theme.palette().text.scale_alpha(0.78));
                                    style
                                }),
                            ]
                            .align_x(Center),
                        )
                        .center_x(Length::Fill)
                        .into()
                    }
                    Some(id) => self.render_device_content(id, &devices_list),
                }
            }
            Tab::Settings => self.render_settings_view(),
        };

        let mut body = column![].width(Length::Fill).spacing(12);
        if let Some(feedback) = &self.feedback {
            body = body.push(self.render_feedback(feedback.kind, &feedback.message));
        }
        if let Some(prompt) = &self.switch_prompt {
            body = body.push(self.render_switch_prompt(prompt));
        }
        body = body.push(content);

        let keyboard_help = container(
            text(
                "Keyboard: Ctrl+1/2 tabs · Alt+↑/↓ device · Alt+M mode · Alt+A/S/C/P/O toggles · Alt+R takeover · Alt+T stem controls",
            )
            .size(11)
            .width(Length::Fill)
            .align_x(Center)
            .style(|theme: &Theme| text::Style {
                color: Some(theme.palette().text.scale_alpha(0.72)),
            }),
        )
        .width(Length::Fill)
        .max_width(CONTENT_MAX_WIDTH)
        .padding(Padding {
            top: 4.0,
            right: 16.0,
            bottom: 10.0,
            left: 16.0,
        });

        let main_view = column![
            top_bar,
            container(scrollable(body).height(Length::Fill))
                .width(Length::Fill)
                .max_width(CONTENT_MAX_WIDTH)
                .padding(Padding {
                    top: 0.0,
                    right: 16.0,
                    bottom: 16.0,
                    left: 16.0,
                }),
            keyboard_help,
        ]
        .align_x(Center);

        container(main_view)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    #[allow(clippy::field_reassign_with_default)]
    fn render_device_content<'a>(
        &'a self,
        id: &'a str,
        devices_list: &HashMap<String, DeviceData>,
    ) -> Element<'a, Message> {
        let device_type = devices_list.get(id).map(|d| d.type_);
        let device_state = self.device_states.get(id);
        let device_name = devices_list
            .get(id)
            .map(|device| device.name.clone())
            .unwrap_or_else(|| "Unknown Device".to_string());
        let is_connected = self
            .bluetooth_state
            .connected_devices
            .contains(&id.to_string());

        let aacp_manager = self.aacp_manager_for(id);
        let has_manager_entry = self
            .device_managers
            .read()
            .ok()
            .is_some_and(|managers| managers.contains_key(id));

        match device_type {
            Some(DeviceType::AirPods) => {
                device_state
                    .and_then(|state| match state {
                        DeviceState::AirPods(state) => {
                            aacp_manager.as_ref().map(|_| {
                                let airpods_info = devices_list.get(id).and_then(|device| {
                                    match &device.information {
                                        Some(crate::devices::enums::DeviceInformation::AirPods(info)) => Some(info.clone()),
                                        _ => None,
                                    }
                                });
                                airpods_view(
                                    id,
                                    airpods_info,
                                    state,
                                    &self.device_preferences,
                                    &self.pending_actions,
                                )
                                .into()
                            })
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| {
                        let (title, description) = if !is_connected {
                            (
                                format!("{} is not connected right now", device_name),
                                "Open the case, put the buds in your ears, or let auto-connect wake it up.".to_string(),
                            )
                        } else if !has_manager_entry {
                            (
                                format!("{} is still being set up", device_name),
                                "LibrePods has not finished creating the control session yet.".to_string(),
                            )
                        } else {
                            (
                                format!("{} is connected, but controls are still loading", device_name),
                                "Battery and control data are not ready yet.".to_string(),
                            )
                        };
                        container(
                            column![
                                text(title).size(18),
                                text(description)
                                    .size(14)
                                    .style(|theme: &Theme| {
                                        let mut style = text::Style::default();
                                        style.color = Some(theme.palette().text.scale_alpha(0.75));
                                        style
                                    })
                                    .width(Length::Fill)
                            ]
                            .spacing(8),
                        )
                        .padding(24)
                        .center_x(Length::Fill)
                        .into()
                    })
            }
            Some(DeviceType::Nothing) => {
                if let Some(DeviceState::Nothing(state)) = device_state
                    && self.att_manager_for(id).is_some()
                {
                    let nothing_info = devices_list.get(id).and_then(|device| {
                        match &device.information {
                            Some(crate::devices::enums::DeviceInformation::Nothing(info)) => Some(info.clone()),
                            _ => None,
                        }
                    });
                    return nothing_view(id, nothing_info, state, &self.pending_actions).into();
                }
                container(text("Nothing device is not ready yet").size(16))
                    .center_x(Length::Fill)
                    .into()
            }
            _ => {
                container(text("Unknown device type").size(16))
                    .center_x(Length::Fill)
                    .into()
            }
        }
    }

    #[allow(clippy::field_reassign_with_default)]
    fn render_settings_view(&self) -> Element<'_, Message> {
        let theme_control: Element<'_, Message> = if let Some(theme) = self.theme_write_pending {
            container(text(format!("Saving {theme}…")).size(14))
                .padding(Padding::from([11.0, 12.0]))
                .width(Length::FillPortion(2))
                .style(|theme: &Theme| container::Style {
                    background: Some(Background::Color(theme.palette().primary.scale_alpha(0.12))),
                    border: Border {
                        width: 1.0,
                        color: theme.palette().text.scale_alpha(0.24),
                        radius: Radius::from(4.0),
                    },
                    text_color: Some(theme.palette().text.scale_alpha(0.72)),
                    ..Default::default()
                })
                .into()
        } else {
            combo_box(
                &self.theme_state,
                "Select theme",
                Some(&self.selected_theme),
                Message::ThemeSelected,
            )
            .input_style(|theme: &Theme, _status| text_input::Style {
                background: Background::Color(theme.palette().primary.scale_alpha(0.2)),
                border: Border {
                    width: 1.0,
                    color: theme.palette().text.scale_alpha(0.3),
                    radius: Radius::from(4.0),
                },
                icon: Default::default(),
                placeholder: theme.palette().text,
                value: theme.palette().text,
                selection: Default::default(),
            })
            .menu_style(|theme: &Theme| menu::Style {
                background: Background::Color(theme.palette().background),
                border: Border {
                    width: 1.0,
                    color: theme.palette().text,
                    radius: Radius::from(4.0),
                },
                text_color: theme.palette().text,
                selected_text_color: theme.palette().text,
                selected_background: Background::Color(theme.palette().primary.scale_alpha(0.3)),
                shadow: Default::default(),
            })
            .padding(Padding {
                top: 5.0,
                bottom: 5.0,
                left: 10.0,
                right: 10.0,
            })
            .width(Length::FillPortion(2))
            .into()
        };

        let appearance_settings_col = column![
            container(text("Appearance").size(20).style(|theme: &Theme| {
                let mut style = text::Style::default();
                style.color = Some(theme.palette().primary);
                style
            }))
            .padding(Padding {
                top: 0.0,
                bottom: 0.0,
                left: 18.0,
                right: 18.0,
            }),
            container(
                row![
                    text("Theme").size(16),
                    Space::new().width(Length::Fill),
                    theme_control,
                ]
                .align_y(Center),
            )
            .padding(Padding {
                top: 5.0,
                bottom: 5.0,
                left: 18.0,
                right: 18.0,
            })
            .style(|theme: &Theme| {
                let mut style = container::Style::default();
                style.background =
                    Some(Background::Color(theme.palette().primary.scale_alpha(0.1)));
                let mut border = Border::default();
                border.color = theme.palette().primary.scale_alpha(0.5);
                style.border = border.rounded(16);
                style
            })
        ]
        .spacing(12);

        let stem_toggle = toggler(self.stem_control).size(24);
        let stem_toggle = if self.stem_control_write_pending.is_some() {
            stem_toggle
        } else {
            stem_toggle.on_toggle(Message::StemControlChanged)
        };
        let stem_status = if self.stem_control_write_pending.is_some() {
            "Saving…"
        } else {
            "Double press for next track; triple press for previous track. Turn this off if your desktop already handles AirPods AVRCP events."
        };

        let controls_settings_col = column![
            container(text("Controls").size(20).style(|theme: &Theme| {
                let mut style = text::Style::default();
                style.color = Some(theme.palette().primary);
                style
            }))
            .padding(Padding::from([0.0, 18.0])),
            container(column![
                row![
                    column![
                        text("Stem track controls").size(16),
                        text(stem_status)
                            .size(13)
                            .style(|theme: &Theme| text::Style {
                                color: Some(theme.palette().text.scale_alpha(0.78)),
                            })
                            .width(Length::Fill),
                    ]
                    .spacing(4)
                    .width(Length::Fill),
                    stem_toggle,
                ]
                .spacing(16)
                .align_y(Center),
            ],)
            .padding(Padding::from([12.0, 18.0]))
            .style(|theme: &Theme| container::Style {
                background: Some(Background::Color(theme.palette().primary.scale_alpha(0.1))),
                border: Border::default().rounded(12),
                ..Default::default()
            }),
        ]
        .spacing(12);

        container(column![appearance_settings_col, controls_settings_col].spacing(24))
            .padding(20)
            .width(Length::Fill)
            .into()
    }

    #[allow(clippy::field_reassign_with_default)]
    fn render_switch_prompt<'a>(&self, prompt: &SwitchPrompt) -> Element<'a, Message> {
        let source_label = if prompt.source_type == "call" {
            "a call"
        } else {
            "media"
        };
        let status_text = if prompt.switching {
            "Switching..."
        } else {
            "Switch them to this computer?"
        };

        let mut info_col = column![
            text(format!(
                "{} is active on another device",
                prompt.device_name
            ))
            .size(17),
            text(format!(
                "AirPods are currently routing {} from another paired device. {}",
                source_label, status_text
            ))
            .size(13)
            .style(|theme: &Theme| {
                let mut style = text::Style::default();
                style.color = Some(theme.palette().text.scale_alpha(0.78));
                style
            })
        ];
        if let Some(err) = &prompt.error {
            info_col = info_col.push(text(err.clone()).size(12).style(|theme: &Theme| {
                let mut style = text::Style::default();
                style.color = Some(theme.palette().danger);
                style
            }));
        }

        let mut not_now_btn = button("Not now (Esc)")
            .style(|theme: &Theme, _status| {
                let mut style = button::Style::default();
                style.text_color = theme.palette().text;
                style.background =
                    Some(Background::Color(theme.palette().primary.scale_alpha(0.08)));
                style.border = Border {
                    width: 1.0,
                    color: theme.palette().primary.scale_alpha(0.25),
                    radius: Radius::from(10.0),
                };
                style
            })
            .padding(Padding::from([10.0, 14.0]));

        let switch_label = if prompt.switching {
            "Switching..."
        } else {
            "Switch here (Ctrl+Enter)"
        };
        let mut switch_btn = button(switch_label)
            .style(|theme: &Theme, _status| {
                let mut style = button::Style::default();
                style.text_color = theme.palette().background;
                style.background = Some(Background::Color(theme.palette().primary));
                style.border = Border {
                    width: 1.0,
                    color: theme.palette().primary,
                    radius: Radius::from(10.0),
                };
                style
            })
            .padding(Padding::from([10.0, 14.0]));

        if !prompt.switching {
            not_now_btn = not_now_btn.on_press(Message::DismissSwitchPrompt);
            switch_btn = switch_btn.on_press(Message::SwitchAudioToThisDevice(
                prompt.device_mac.clone(),
                prompt.source_mac.clone(),
            ));
        }

        let prompt_banner = container(
            column![
                info_col.width(Length::Fill),
                row![not_now_btn, switch_btn].spacing(10).align_y(Center)
            ]
            .spacing(14),
        )
        .padding(16)
        .style(|theme: &Theme| {
            let mut style = container::Style::default();
            style.background = Some(Background::Color(theme.palette().primary.scale_alpha(0.12)));
            style.border = Border {
                width: 1.0,
                color: theme.palette().primary.scale_alpha(0.4),
                radius: Radius::from(12.0),
            };
            style
        });

        prompt_banner.width(Length::Fill).into()
    }

    fn render_feedback<'a>(&self, kind: FeedbackKind, message: &'a str) -> Element<'a, Message> {
        let (prefix, is_error) = match kind {
            FeedbackKind::Info => ("Info", false),
            FeedbackKind::Success => ("Done", false),
            FeedbackKind::Error => ("Action failed", true),
        };
        container(
            row![
                text(prefix)
                    .size(14)
                    .style(move |theme: &Theme| text::Style {
                        color: Some(if is_error {
                            theme.palette().danger
                        } else {
                            theme.palette().primary
                        }),
                    }),
                text(message).size(14).width(Length::Fill),
            ]
            .spacing(10)
            .align_y(Center),
        )
        .padding(Padding::from([10.0, 12.0]))
        .width(Length::Fill)
        .style(move |theme: &Theme| container::Style {
            background: Some(Background::Color(if is_error {
                theme.palette().danger.scale_alpha(0.12)
            } else {
                theme.palette().primary.scale_alpha(0.12)
            })),
            border: Border::default().rounded(8),
            ..Default::default()
        })
        .into()
    }
}

fn secondary_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let alpha = match status {
        button::Status::Hovered => 0.20,
        button::Status::Pressed => 0.26,
        button::Status::Disabled => 0.05,
        button::Status::Active => 0.12,
    };
    button::Style {
        text_color: if matches!(status, button::Status::Disabled) {
            theme.palette().text.scale_alpha(0.55)
        } else {
            theme.palette().text
        },
        background: Some(Background::Color(
            theme.palette().primary.scale_alpha(alpha),
        )),
        border: Border::default().rounded(8),
        ..Default::default()
    }
}
