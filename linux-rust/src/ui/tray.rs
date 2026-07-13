#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    clippy::uninlined_format_args
)]

use ksni::{Icon, ToolTip};
use tokio::sync::mpsc::UnboundedSender;

use crate::bluetooth::aacp::{BatteryStatus, ControlCommandIdentifiers};
use crate::devices::model_map::AirPodsModel;
use crate::media_controller::{TakeoverPauseCommand, TakeoverPauseStatus};
use crate::ui::messages::BluetoothUIMessage;

#[derive(Debug)]
pub struct MyTray {
    /// MAC of the AirPods session currently represented by this singleton tray.
    /// Stale disconnect tasks must not clear a newer device's state.
    pub active_device_mac: Option<String>,
    pub conversation_detect_enabled: Option<bool>,
    pub battery_headphone: Option<u8>,
    pub battery_headphone_status: Option<BatteryStatus>,
    pub battery_l: Option<u8>,
    pub battery_l_status: Option<BatteryStatus>,
    pub battery_r: Option<u8>,
    pub battery_r_status: Option<BatteryStatus>,
    pub battery_c: Option<u8>,
    pub battery_c_status: Option<BatteryStatus>,
    pub connected: bool,
    pub model: Option<AirPodsModel>,
    pub listening_mode: Option<u8>,
    pub allow_off_option: Option<u8>,
    pub command_tx: Option<UnboundedSender<(ControlCommandIdentifiers, Vec<u8>)>>,
    pub takeover_tx: Option<UnboundedSender<TakeoverPauseCommand>>,
    pub takeover_pause_status: TakeoverPauseStatus,
    pub ui_tx: Option<UnboundedSender<BluetoothUIMessage>>,
}

impl ksni::Tray for MyTray {
    fn activate(&mut self, _x: i32, _y: i32) {
        self.open_app();
    }

    fn id(&self) -> String {
        env!("CARGO_PKG_NAME").into()
    }
    fn title(&self) -> String {
        "LibrePods".into()
    }
    fn x_ayatana_label(&self) -> String {
        if self.connected {
            self.display_battery_text()
        } else {
            String::new()
        }
    }
    fn x_ayatana_label_guide(&self) -> String {
        // Reserve enough panel width for the largest two-bud label so updates
        // do not make neighboring status icons jump around.
        "L100% R100%".into()
    }
    fn icon_name(&self) -> String {
        String::new()
    }
    fn icon_theme_path(&self) -> String {
        String::new()
    }
    fn icon_pixmap(&self) -> Vec<Icon> {
        let (left_level, right_level, any_bud_charging) = self.icon_state();
        vec![
            generate_icon(
                self.model,
                left_level,
                right_level,
                any_bud_charging,
                24,
                22,
            ),
            generate_icon(
                self.model,
                left_level,
                right_level,
                any_bud_charging,
                36,
                32,
            ),
            generate_icon(
                self.model,
                left_level,
                right_level,
                any_bud_charging,
                72,
                64,
            ),
        ]
    }
    fn tool_tip(&self) -> ToolTip {
        let format_component =
            |label: &str, level: Option<u8>, status: Option<BatteryStatus>| -> String {
                if status == Some(BatteryStatus::Disconnected) {
                    format!("{label}: -")
                } else {
                    let pct = level.map_or_else(|| "?".to_string(), |b| format!("{b}%"));
                    let suffix = if status == Some(BatteryStatus::Charging) {
                        "⚡"
                    } else {
                        ""
                    };
                    format!("{label}: {pct}{suffix}")
                }
            };

        let description = if self.battery_headphone.is_some() {
            format_component(
                "Headphones",
                self.battery_headphone,
                self.battery_headphone_status,
            )
        } else {
            let l = format_component("Left", self.battery_l, self.battery_l_status);
            let r = format_component("Right", self.battery_r, self.battery_r_status);
            let c = format_component("Case", self.battery_c, self.battery_c_status);
            format!("{l}  {r}  {c}")
        };

        ToolTip {
            icon_name: String::new(),
            icon_pixmap: vec![],
            title: match self.display_battery_text() {
                label if label.is_empty() => "LibrePods battery".to_string(),
                label => format!("LibrePods · {label}"),
            },
            description,
        }
    }
    #[allow(clippy::needless_update)]
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem};
        let mut items = vec![
            StandardItem {
                label: "Open App".into(),
                icon_name: "window-new".into(),
                activate: Box::new(|this: &mut Self| {
                    this.open_app();
                }),
                ..Default::default()
            }
            .into(),
        ];

        if !self.connected {
            items.extend([
                MenuItem::Separator,
                StandardItem {
                    label: "Not connected".into(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                tray_exit_item(),
            ]);
            return items;
        }

        let (Some(listening_mode), Some(allow_off_value)) =
            (self.listening_mode, self.allow_off_option)
        else {
            items.push(
                StandardItem {
                    label: "Listening mode: waiting for device".into(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
            items.extend([
                MenuItem::Separator,
                tray_conversation_awareness_item(self.conversation_detect_enabled),
                MenuItem::Separator,
            ]);
            append_takeover_and_exit(&mut items, self);
            return items;
        };
        let allow_off = allow_off_value == 0x01;
        let options = if allow_off {
            vec![
                ("Off", 0x01),
                ("Noise Cancellation", 0x02),
                ("Transparency", 0x03),
                ("Adaptive", 0x04),
            ]
        } else {
            vec![
                ("Noise Cancellation", 0x02),
                ("Transparency", 0x03),
                ("Adaptive", 0x04),
            ]
        };
        let Some(selected) = options.iter().position(|&(_, val)| val == listening_mode) else {
            items.push(
                StandardItem {
                    label: format!("Listening mode: unknown (0x{listening_mode:02X})"),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
            items.extend([
                MenuItem::Separator,
                tray_conversation_awareness_item(self.conversation_detect_enabled),
                MenuItem::Separator,
            ]);
            append_takeover_and_exit(&mut items, self);
            return items;
        };
        let options_clone = options.clone();
        items.push(
            RadioGroup {
                selected,
                select: Box::new(move |this: &mut Self, current| {
                    if let Some(tx) = &this.command_tx {
                        let value = options_clone
                            .get(current)
                            .map(|&(_, val)| val)
                            .unwrap_or(0x02);
                        let _ = tx.send((ControlCommandIdentifiers::ListeningMode, vec![value]));
                    }
                }),
                options: options
                    .into_iter()
                    .map(|(label, _)| {
                        #[allow(clippy::needless_update)]
                        RadioItem {
                            label: label.into(),
                            ..Default::default()
                        }
                    })
                    .collect(),
                ..Default::default()
            }
            .into(),
        );
        items.extend([
            MenuItem::Separator,
            tray_conversation_awareness_item(self.conversation_detect_enabled),
            MenuItem::Separator,
        ]);

        append_takeover_and_exit(&mut items, self);

        items
    }
}

fn tray_conversation_awareness_item(confirmed: Option<bool>) -> ksni::MenuItem<MyTray> {
    ksni::menu::CheckmarkItem {
        label: "Conversation Awareness".into(),
        checked: confirmed.unwrap_or(false),
        enabled: confirmed.is_some(),
        activate: Box::new(|this: &mut MyTray| {
            if let Some(tx) = &this.command_tx
                && let Some(is_enabled) = this.conversation_detect_enabled
            {
                let value = if is_enabled { 0x02 } else { 0x01 };
                // The subscribed AACP status report is the only place that
                // mutates tray state. This prevents a failed write from being
                // displayed as a successful toggle.
                let _ = tx.send((
                    ControlCommandIdentifiers::ConversationDetectConfig,
                    vec![value],
                ));
            }
        }),
        ..Default::default()
    }
    .into()
}

fn append_takeover_and_exit(items: &mut Vec<ksni::MenuItem<MyTray>>, tray: &MyTray) {
    use ksni::menu::{MenuItem, StandardItem, SubMenu};
    if tray.takeover_pause_status.is_paused() {
        items.push(
            StandardItem {
                label: takeover_resume_label(&tray.takeover_pause_status),
                icon_name: "media-playback-start".into(),
                enabled: tray.takeover_tx.is_some(),
                activate: Box::new(|this: &mut MyTray| {
                    if let Some(tx) = &this.takeover_tx {
                        let _ = tx.send(TakeoverPauseCommand::Resume);
                    }
                }),
                ..Default::default()
            }
            .into(),
        );
    } else {
        items.push(
            SubMenu {
                label: "Pause Takeover".into(),
                icon_name: "media-playback-pause".into(),
                enabled: tray.takeover_tx.is_some(),
                submenu: vec![
                    takeover_pause_indefinitely_item(),
                    MenuItem::Separator,
                    takeover_pause_interval_item("1 minute", 60),
                    takeover_pause_interval_item("5 minutes", 5 * 60),
                    takeover_pause_interval_item("15 minutes", 15 * 60),
                    takeover_pause_interval_item("1 hour", 60 * 60),
                ],
                ..Default::default()
            }
            .into(),
        );
    }

    items.extend([MenuItem::Separator, tray_exit_item()]);
}

fn tray_exit_item() -> ksni::MenuItem<MyTray> {
    ksni::menu::StandardItem {
        label: "Exit".into(),
        icon_name: "application-exit".into(),
        activate: Box::new(|this: &mut MyTray| {
            if let Some(tx) = &this.ui_tx {
                let _ = tx.send(BluetoothUIMessage::Quit);
            } else {
                std::process::exit(0);
            }
        }),
        ..Default::default()
    }
    .into()
}

fn takeover_pause_interval_item(label: &'static str, seconds: u64) -> ksni::MenuItem<MyTray> {
    ksni::menu::StandardItem {
        label: label.into(),
        activate: Box::new(move |this: &mut MyTray| {
            if let Some(tx) = &this.takeover_tx {
                let _ = tx.send(TakeoverPauseCommand::Pause {
                    duration: Some(std::time::Duration::from_secs(seconds)),
                });
            }
        }),
        ..Default::default()
    }
    .into()
}

fn takeover_pause_indefinitely_item() -> ksni::MenuItem<MyTray> {
    ksni::menu::StandardItem {
        label: "Indefinitely".into(),
        activate: Box::new(|this: &mut MyTray| {
            if let Some(tx) = &this.takeover_tx {
                let _ = tx.send(TakeoverPauseCommand::Pause { duration: None });
            }
        }),
        ..Default::default()
    }
    .into()
}

fn takeover_resume_label(status: &TakeoverPauseStatus) -> String {
    match status.remaining() {
        Some(remaining) => format!("Paused ({} left)", format_duration(remaining)),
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

impl MyTray {
    fn open_app(&self) {
        if let Some(tx) = &self.ui_tx {
            let _ = tx.send(BluetoothUIMessage::OpenApp);
        }
    }

    fn icon_state(&self) -> (Option<u8>, Option<u8>, bool) {
        let (left_level, right_level) = if let Some(h) = self.battery_headphone {
            if self.battery_headphone_status != Some(BatteryStatus::Disconnected) {
                (Some(h), Some(h))
            } else {
                (None, None)
            }
        } else {
            (
                self.battery_l
                    .filter(|_| self.battery_l_status != Some(BatteryStatus::Disconnected)),
                self.battery_r
                    .filter(|_| self.battery_r_status != Some(BatteryStatus::Disconnected)),
            )
        };
        let any_bud_charging = matches!(self.battery_l_status, Some(BatteryStatus::Charging))
            || matches!(self.battery_r_status, Some(BatteryStatus::Charging));
        (left_level, right_level, any_bud_charging)
    }

    fn display_battery_text(&self) -> String {
        if self.battery_headphone_status != Some(BatteryStatus::Disconnected)
            && let Some(level) = self.battery_headphone
        {
            return format!("H{level}%");
        }
        let (left_level, right_level, _) = self.icon_state();
        label_text(left_level, right_level)
    }
}

fn label_text(left_level: Option<u8>, right_level: Option<u8>) -> String {
    match (left_level, right_level) {
        (Some(left), Some(right)) => format!("L{left}% R{right}%"),
        (Some(level), None) => format!("L{level}%"),
        (None, Some(level)) => format!("R{level}%"),
        (None, None) => String::new(),
    }
}

fn generate_icon(
    model: Option<AirPodsModel>,
    left_level: Option<u8>,
    right_level: Option<u8>,
    charging: bool,
    width: u32,
    height: u32,
) -> Icon {
    let img = render_icon_image(model, left_level, right_level, charging, width, height);
    image_to_icon(img)
}

fn render_icon_image(
    model: Option<AirPodsModel>,
    left_level: Option<u8>,
    right_level: Option<u8>,
    charging: bool,
    width: u32,
    height: u32,
) -> image::ImageBuffer<image::Rgba<u8>, Vec<u8>> {
    use image::{ImageBuffer, Rgba};

    let mut img = ImageBuffer::from_fn(width, height, |_, _| Rgba([0u8, 0u8, 0u8, 0u8]));
    draw_airpods_tray_icon(&mut img, model, width, height);
    draw_battery_indicator(&mut img, left_level, right_level, charging);
    img
}

fn draw_battery_indicator(
    img: &mut image::ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    left_level: Option<u8>,
    right_level: Option<u8>,
    charging: bool,
) {
    use image::Rgba;

    let level = match (left_level, right_level) {
        (Some(left), Some(right)) => Some((u16::from(left) + u16::from(right)) / 2),
        (Some(level), None) | (None, Some(level)) => Some(u16::from(level)),
        (None, None) => None,
    };
    let Some(level) = level else { return };
    if img.width() < 8 || img.height() < 4 {
        return;
    }

    let y = img.height() - 2;
    let usable = img.width().saturating_sub(4);
    let filled = (u32::from(level.min(100)) * usable).div_ceil(100);
    for x in 2..2 + usable {
        let color = if x < 2 + filled {
            if level <= 15 {
                Rgba([230, 68, 68, 235])
            } else if charging {
                Rgba([73, 210, 112, 235])
            } else {
                Rgba([245, 245, 245, 220])
            }
        } else {
            Rgba([90, 90, 90, 150])
        };
        img.put_pixel(x, y, color);
    }
}

fn image_to_icon(img: image::ImageBuffer<image::Rgba<u8>, Vec<u8>>) -> Icon {
    let width = img.width();
    let height = img.height();
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for pixel in img.pixels() {
        data.push(pixel[3]);
        data.push(pixel[0]);
        data.push(pixel[1]);
        data.push(pixel[2]);
    }
    Icon {
        width: width as i32,
        height: height as i32,
        data,
    }
}

fn draw_airpods_tray_icon(
    img: &mut image::ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    model: Option<AirPodsModel>,
    width: u32,
    height: u32,
) {
    if width == 0 || height < 4 {
        return;
    }
    let white = image::Rgba([245, 245, 245, 245]);
    let shadow = image::Rgba([90, 90, 90, 220]);
    let usable_height = height.saturating_sub(3);
    let is_max = matches!(model, Some(AirPodsModel::AirPodsMax));
    if is_max {
        let cx = width as f32 / 2.0;
        let cy = usable_height as f32 * 0.52;
        let rx = width as f32 * 0.30;
        let ry = usable_height as f32 * 0.38;
        for step in 0..=48 {
            let angle = std::f32::consts::PI + std::f32::consts::PI * step as f32 / 48.0;
            draw_disc(
                img,
                cx + rx * angle.cos(),
                cy + ry * angle.sin(),
                (width.min(height) as f32 * 0.055).max(1.0),
                white,
            );
        }
        draw_ellipse(img, cx - rx, cy + ry * 0.20, rx * 0.28, ry * 0.42, white);
        draw_ellipse(img, cx + rx, cy + ry * 0.20, rx * 0.28, ry * 0.42, white);
        return;
    }

    let long_stem = matches!(model, Some(AirPodsModel::AirPods1 | AirPodsModel::AirPods2));
    let head_y = usable_height as f32 * 0.34;
    let stem_bottom = usable_height as f32 * if long_stem { 0.84 } else { 0.72 };
    for (cx, direction) in [
        (width as f32 * 0.34, 1.0_f32),
        (width as f32 * 0.66, -1.0_f32),
    ] {
        let radius = (width.min(usable_height) as f32 * 0.14).max(1.5);
        draw_ellipse(img, cx, head_y, radius, radius * 0.86, white);
        draw_line(
            img,
            cx + direction * radius * 0.24,
            head_y + radius * 0.55,
            cx + direction * radius * 0.42,
            stem_bottom,
            (radius * 0.42).max(1.0),
            white,
        );
        draw_ellipse(
            img,
            cx - direction * radius * 0.28,
            head_y - radius * 0.12,
            (radius * 0.22).max(0.8),
            (radius * 0.34).max(1.0),
            shadow,
        );
    }
}

fn draw_ellipse(
    img: &mut image::ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    color: image::Rgba<u8>,
) {
    if rx <= 0.0 || ry <= 0.0 {
        return;
    }
    let min_x = (cx - rx).floor().max(0.0) as u32;
    let max_x = (cx + rx).ceil().min(img.width().saturating_sub(1) as f32) as u32;
    let min_y = (cy - ry).floor().max(0.0) as u32;
    let max_y = (cy + ry).ceil().min(img.height().saturating_sub(1) as f32) as u32;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = (x as f32 + 0.5 - cx) / rx;
            let dy = (y as f32 + 0.5 - cy) / ry;
            if dx * dx + dy * dy <= 1.0 {
                img.put_pixel(x, y, color);
            }
        }
    }
}

fn draw_disc(
    img: &mut image::ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    cx: f32,
    cy: f32,
    radius: f32,
    color: image::Rgba<u8>,
) {
    draw_ellipse(img, cx, cy, radius, radius, color);
}

#[allow(clippy::too_many_arguments)]
fn draw_line(
    img: &mut image::ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    start_x: f32,
    start_y: f32,
    end_x: f32,
    end_y: f32,
    radius: f32,
    color: image::Rgba<u8>,
) {
    let steps = ((end_x - start_x).abs().max((end_y - start_y).abs()) * 2.0)
        .ceil()
        .max(1.0) as u32;
    for step in 0..=steps {
        let t = step as f32 / steps as f32;
        draw_disc(
            img,
            start_x + (end_x - start_x) * t,
            start_y + (end_y - start_y) * t,
            radius,
            color,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{MyTray, label_text, render_icon_image};
    use crate::bluetooth::aacp::BatteryStatus;
    use crate::ui::messages::BluetoothUIMessage;
    use ksni::Tray;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn tray_activation_opens_window() {
        let (ui_tx, mut ui_rx) = unbounded_channel();
        let mut tray = MyTray {
            active_device_mac: None,
            conversation_detect_enabled: None,
            battery_headphone: None,
            battery_headphone_status: None,
            battery_l: None,
            battery_l_status: None,
            battery_r: None,
            battery_r_status: None,
            battery_c: None,
            battery_c_status: None,
            connected: false,
            model: None,
            listening_mode: None,
            allow_off_option: None,
            command_tx: None,
            takeover_tx: None,
            takeover_pause_status: Default::default(),
            ui_tx: Some(ui_tx),
        };

        tray.activate(0, 0);
        assert!(matches!(ui_rx.try_recv(), Ok(BluetoothUIMessage::OpenApp)));

        tray.connected = true;
        tray.battery_l = Some(82);
        tray.battery_l_status = Some(BatteryStatus::NotCharging);
        tray.battery_r = Some(67);
        tray.battery_r_status = Some(BatteryStatus::Charging);
        assert_eq!(tray.x_ayatana_label(), "L82% R67%");
        assert_eq!(tray.x_ayatana_label_guide(), "L100% R100%");

        tray.connected = false;
        assert_eq!(tray.x_ayatana_label(), "");
    }

    #[test]
    fn battery_label_handles_partial_state() {
        assert_eq!(label_text(Some(80), None), "L80%");
        assert_eq!(label_text(None, Some(75)), "R75%");
        assert_eq!(label_text(None, None), "");
    }

    #[test]
    fn tray_icon_uses_battery_and_charging_state() {
        let empty = render_icon_image(None, None, None, false, 24, 22);
        let charged = render_icon_image(None, Some(80), Some(60), true, 24, 22);
        assert_ne!(empty.into_raw(), charged.into_raw());
    }
}
