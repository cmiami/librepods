use log::{debug, warn};
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PACTL_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const PULSE_VOLUME_NORMAL: u32 = 65_536;
const PULSE_VOLUME_MAX: u32 = u32::MAX / 2;

fn new_pactl_command() -> Command {
    let mut command = Command::new("pactl");
    // The text parsers below intentionally target pactl's stable C-locale
    // labels. Never inherit a localized desktop session for this protocol.
    command.env("LC_ALL", "C").env("LANG", "C");
    command
}

/// Exact software-volume values for every Pulse channel.
///
/// Storing raw channel values, instead of one averaged percentage, allows
/// conversational awareness to restore left/right balance without drift.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SinkVolumeSnapshot {
    raw_channels: Vec<u32>,
}

impl SinkVolumeSnapshot {
    #[cfg(test)]
    pub(crate) fn for_test(raw_channels: Vec<u32>) -> Self {
        Self { raw_channels }
    }

    pub(crate) fn average_percent(&self) -> Option<u32> {
        if self.raw_channels.is_empty() {
            return None;
        }
        let average = self
            .raw_channels
            .iter()
            .map(|value| *value as f64)
            .sum::<f64>()
            / self.raw_channels.len() as f64;
        Some(((average / PULSE_VOLUME_NORMAL as f64) * 100.0).round() as u32)
    }

    pub(crate) fn scaled_to_average_percent(&self, target_percent: u32) -> Self {
        if self.raw_channels.is_empty() {
            return self.clone();
        }
        let current_average = self
            .raw_channels
            .iter()
            .map(|value| *value as f64)
            .sum::<f64>()
            / self.raw_channels.len() as f64;
        if current_average <= f64::EPSILON {
            return self.clone();
        }
        let target_average = PULSE_VOLUME_NORMAL as f64 * target_percent as f64 / 100.0;
        let scale = target_average / current_average;
        let raw_channels = self
            .raw_channels
            .iter()
            .map(|value| {
                ((*value as f64 * scale).round() as u64).min(PULSE_VOLUME_MAX as u64) as u32
            })
            .collect();
        Self { raw_channels }
    }
}

struct PactlOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
}

impl PactlOutput {
    fn success(&self) -> bool {
        self.status.success()
    }
}

fn read_pipe(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// Runs pactl as a supervised subprocess. All blocking Pulse/PipeWire work is
/// isolated from the async runtime and from this process's `panic=abort`
/// policy, and a wedged audio server cannot hold a worker forever.
fn run_pactl(args: &[&str]) -> Option<PactlOutput> {
    let command = args.first().copied().unwrap_or("unknown");
    let mut child = new_pactl_command()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout_reader = child.stdout.take().map(read_pipe);
    let stderr_reader = child.stderr.take().map(read_pipe);
    let deadline = Instant::now() + PACTL_TIMEOUT;

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            Ok(None) => {
                warn!("pactl {command} timed out; terminating subprocess");
                let _ = child.kill();
                break child.wait().ok()?;
            }
            Err(error) => {
                warn!("Failed while waiting for pactl {command}: {error}");
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };

    let stdout = stdout_reader
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    if let Some(reader) = stderr_reader {
        let _ = reader.join();
    }
    Some(PactlOutput { status, stdout })
}

pub(crate) fn normalized_mac_variants(mac: &str) -> [String; 3] {
    let lower = mac.to_ascii_lowercase();
    let underscored = lower.replace(':', "_");
    let with_dev = format!("dev_{underscored}");
    [lower, underscored, with_dev]
}

pub(crate) fn pactl_is_available() -> bool {
    run_pactl(&["--version"]).is_some_and(|output| output.success())
}

pub(crate) fn get_default_sink_sync() -> Option<String> {
    let output = run_pactl(&["get-default-sink"])?;
    if !output.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

pub(crate) fn set_default_sink_sync(sink_name: &str) -> bool {
    let Some(output) = run_pactl(&["set-default-sink", sink_name]) else {
        return false;
    };
    if !output.success() {
        warn!("pactl set-default-sink failed");
        return false;
    }
    get_default_sink_sync().is_some_and(|current| current == sink_name)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SinkInputRoute {
    pub(crate) index: u32,
    pub(crate) sink_name: String,
}

fn parse_indexed_names(stdout: &[u8]) -> HashMap<u32, String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.parse().ok()?, parts.next()?.to_string()))
        })
        .collect()
}

fn parse_sink_input_routes(sink_inputs_stdout: &[u8], sinks_stdout: &[u8]) -> Vec<SinkInputRoute> {
    let sinks = parse_indexed_names(sinks_stdout);
    let mut routes = String::from_utf8_lossy(sink_inputs_stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let index = parts.next()?.parse().ok()?;
            let sink_index = parts.next()?.parse::<u32>().ok()?;
            Some(SinkInputRoute {
                index,
                sink_name: sinks.get(&sink_index)?.clone(),
            })
        })
        .collect::<Vec<_>>();
    routes.sort_by_key(|route| route.index);
    routes
}

pub(crate) fn get_sink_input_routes_sync() -> Option<Vec<SinkInputRoute>> {
    let sinks = run_pactl(&["list", "sinks", "short"])?;
    let inputs = run_pactl(&["list", "sink-inputs", "short"])?;
    if !sinks.success() || !inputs.success() {
        return None;
    }
    Some(parse_sink_input_routes(&inputs.stdout, &sinks.stdout))
}

pub(crate) fn move_sink_input_sync(index: u32, sink_name: &str) -> bool {
    let index_arg = index.to_string();
    let command_succeeded = run_pactl(&["move-sink-input", &index_arg, sink_name])
        .is_some_and(|output| output.success());
    let Some(routes) = get_sink_input_routes_sync() else {
        warn!("Could not verify the sink-input route after attempting a move");
        return false;
    };
    let converged = sink_input_is_at_target_or_gone(&routes, index, sink_name);
    if !command_succeeded && !converged {
        warn!("pactl move-sink-input failed while the stream was still active");
    }
    converged
}

fn sink_input_is_at_target_or_gone(routes: &[SinkInputRoute], index: u32, sink_name: &str) -> bool {
    routes
        .iter()
        .find(|route| route.index == index)
        .is_none_or(|route| route.sink_name == sink_name)
}

fn parse_named_index(stdout: &[u8], mac: &str) -> Option<(u32, String)> {
    let variants = normalized_mac_variants(mac);
    String::from_utf8_lossy(stdout).lines().find_map(|line| {
        let lower = line.to_ascii_lowercase();
        if !variants.iter().any(|variant| lower.contains(variant)) {
            return None;
        }
        let mut parts = line.split_whitespace();
        Some((parts.next()?.parse().ok()?, parts.next()?.to_string()))
    })
}

pub(crate) fn get_card_name_by_mac_sync(mac: &str) -> Option<String> {
    let output = run_pactl(&["list", "cards", "short"])?;
    output
        .success()
        .then(|| parse_named_index(&output.stdout, mac))
        .flatten()
        .map(|(_, name)| name)
}

fn parse_active_card_profile(stdout: &[u8], card_name: &str) -> Option<String> {
    String::from_utf8_lossy(stdout)
        .split("\nCard #")
        .find(|block| {
            block
                .lines()
                .any(|line| line.trim().strip_prefix("Name: ") == Some(card_name))
        })?
        .lines()
        .find_map(|line| line.trim().strip_prefix("Active Profile: "))
        .map(str::to_string)
}

pub(crate) fn get_card_active_profile_by_mac_sync(mac: &str) -> Option<String> {
    let card_name = get_card_name_by_mac_sync(mac)?;
    let output = run_pactl(&["list", "cards"])?;
    output
        .success()
        .then(|| parse_active_card_profile(&output.stdout, &card_name))
        .flatten()
}

pub(crate) fn get_sink_name_by_mac_sync(mac: &str) -> Option<String> {
    let output = run_pactl(&["list", "sinks", "short"])?;
    output
        .success()
        .then(|| parse_named_index(&output.stdout, mac))
        .flatten()
        .map(|(_, name)| name)
}

pub(crate) fn set_card_profile_for_mac_sync(mac: &str, profile_name: &str) -> bool {
    let Some(card_name) = get_card_name_by_mac_sync(mac) else {
        return false;
    };
    let Some(output) = run_pactl(&["set-card-profile", &card_name, profile_name]) else {
        return false;
    };
    if !output.success() {
        warn!("pactl failed to set profile {profile_name}");
    }
    output.success() && get_card_active_profile_by_mac_sync(mac).as_deref() == Some(profile_name)
}

fn parse_sink_volume(stdout: &[u8]) -> Option<SinkVolumeSnapshot> {
    let text = String::from_utf8_lossy(stdout);
    let volume_line = text
        .lines()
        .find(|line| line.contains('/') && line.contains(':'))?;
    let raw_channels = volume_line
        .split(',')
        .filter_map(|channel| {
            let before_percent = channel.split('/').next()?.trim();
            before_percent
                .rsplit(':')
                .next()?
                .trim()
                .parse::<u32>()
                .ok()
        })
        .collect::<Vec<_>>();
    (!raw_channels.is_empty()).then_some(SinkVolumeSnapshot { raw_channels })
}

pub(crate) fn get_sink_volume_snapshot_by_name_sync(sink_name: &str) -> Option<SinkVolumeSnapshot> {
    let output = run_pactl(&["get-sink-volume", sink_name])?;
    output
        .success()
        .then(|| parse_sink_volume(&output.stdout))
        .flatten()
}

pub(crate) fn set_sink_volume_snapshot_sync(
    sink_name: &str,
    snapshot: &SinkVolumeSnapshot,
) -> bool {
    if snapshot.raw_channels.is_empty() {
        return false;
    }
    let values = snapshot
        .raw_channels
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let mut args = vec!["set-sink-volume", sink_name];
    args.extend(values.iter().map(String::as_str));
    let Some(output) = run_pactl(&args) else {
        return false;
    };
    if !output.success() {
        warn!("pactl set-sink-volume failed");
        return false;
    }
    get_sink_volume_snapshot_by_name_sync(sink_name).as_ref() == Some(snapshot)
}

pub(crate) async fn get_sink_name_by_mac(mac: &str) -> Option<String> {
    if mac.is_empty() {
        return None;
    }
    let mac = mac.to_string();
    super::bounded_blocking("find Bluetooth audio sink", move || {
        get_sink_name_by_mac_sync(&mac)
    })
    .await
    .ok()
    .flatten()
    .inspect(|_| debug!("Found Bluetooth audio sink through pactl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_variants_cover_bluez_and_pulse_names() {
        assert_eq!(
            normalized_mac_variants("AA:BB:CC:DD:EE:FF"),
            [
                "aa:bb:cc:dd:ee:ff",
                "aa_bb_cc_dd_ee_ff",
                "dev_aa_bb_cc_dd_ee_ff"
            ]
        );
    }

    #[test]
    fn pactl_runner_pins_the_parser_locale() {
        let command = new_pactl_command();
        let environment = command
            .get_envs()
            .filter_map(|(key, value)| Some((key.to_str()?, value?.to_str()?)))
            .collect::<HashMap<_, _>>();
        assert_eq!(environment.get("LC_ALL"), Some(&"C"));
        assert_eq!(environment.get("LANG"), Some(&"C"));
    }

    #[test]
    fn parses_pactl_rows_without_matching_unrelated_devices() {
        let rows = b"41\talsa_output.pci-0000_00_1f.3\tmodule-alsa-card.c\n72\tbluez_output.AA_BB_CC_DD_EE_FF.1\tmodule-bluez5-device.c\n";
        assert_eq!(
            parse_named_index(rows, "AA:BB:CC:DD:EE:FF"),
            Some((72, "bluez_output.AA_BB_CC_DD_EE_FF.1".to_string()))
        );
        assert_eq!(parse_named_index(rows, "11:22:33:44:55:66"), None);
    }

    #[test]
    fn parses_active_profile_only_from_the_matching_card_block() {
        let cards = br#"Card #41
        Name: alsa_card.pci-0000_00_1f.3
        Active Profile: output:analog-stereo
Card #72
        Name: bluez_card.AA_BB_CC_DD_EE_FF
        Active Profile: a2dp-sink
"#;
        assert_eq!(
            parse_active_card_profile(cards, "bluez_card.AA_BB_CC_DD_EE_FF"),
            Some("a2dp-sink".to_string())
        );
        assert_eq!(
            parse_active_card_profile(cards, "bluez_card.11_22_33_44_55_66"),
            None
        );
    }

    #[test]
    fn maps_sink_input_indices_to_names_deterministically() {
        let sinks = b"2\talsa_output.hdmi\tmodule.c\n0\talsa_output.speakers\tmodule.c\n7\tbluez_output.AA_BB.1\tmodule.c\n";
        let inputs = b"44\t7\t101\tprotocol-native.c\n12\t0\t99\tprotocol-native.c\n";
        assert_eq!(
            parse_sink_input_routes(inputs, sinks),
            vec![
                SinkInputRoute {
                    index: 12,
                    sink_name: "alsa_output.speakers".to_string(),
                },
                SinkInputRoute {
                    index: 44,
                    sink_name: "bluez_output.AA_BB.1".to_string(),
                }
            ]
        );
    }

    #[test]
    fn a_vanished_sink_input_is_not_a_route_failure() {
        let routes = vec![SinkInputRoute {
            index: 12,
            sink_name: "alsa_output.speakers".to_string(),
        }];
        assert!(sink_input_is_at_target_or_gone(
            &routes,
            44,
            "bluez_output.AA_BB.1"
        ));
        assert!(sink_input_is_at_target_or_gone(
            &routes,
            12,
            "alsa_output.speakers"
        ));
        assert!(!sink_input_is_at_target_or_gone(
            &routes,
            12,
            "bluez_output.AA_BB.1"
        ));
    }

    #[test]
    fn parses_exact_per_channel_pactl_volume() {
        let output = b"Volume: front-left: 65536 / 100% / 0.00 dB,   front-right: 32768 /  50% / -18.06 dB\n        balance -0.33\n";
        assert_eq!(
            parse_sink_volume(output),
            Some(SinkVolumeSnapshot {
                raw_channels: vec![65_536, 32_768]
            })
        );
    }

    #[test]
    fn scaling_preserves_channel_balance_and_snapshot_is_exact() {
        let original = SinkVolumeSnapshot {
            raw_channels: vec![PULSE_VOLUME_NORMAL, PULSE_VOLUME_NORMAL / 2],
        };
        let attenuated = original.scaled_to_average_percent(30);
        assert_eq!(attenuated.raw_channels[0], attenuated.raw_channels[1] * 2);
        assert_eq!(attenuated.average_percent(), Some(30));
        assert_eq!(original.raw_channels, vec![65_536, 32_768]);
    }

    #[test]
    fn zero_volume_is_not_increased_during_scaling() {
        let muted = SinkVolumeSnapshot {
            raw_channels: vec![0, 0],
        };
        assert_eq!(muted.scaled_to_average_percent(25), muted);
    }
}
