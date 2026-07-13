use log::{debug, info, warn};

use super::pulse::{
    get_sink_name_by_mac, get_sink_volume_snapshot_by_name_sync, set_sink_volume_snapshot_sync,
};
use super::{MediaController, bounded_blocking};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VolumeRecoveryDecision {
    Restore,
    PreserveUserChange,
    ClearWithoutRestore,
    RetryRead,
}

fn volume_recovery_decision(
    applied: Option<&super::pulse::SinkVolumeSnapshot>,
    current: Option<&super::pulse::SinkVolumeSnapshot>,
) -> VolumeRecoveryDecision {
    let Some(applied) = applied else {
        return VolumeRecoveryDecision::ClearWithoutRestore;
    };
    match current {
        None => VolumeRecoveryDecision::RetryRead,
        Some(current) if current == applied => VolumeRecoveryDecision::Restore,
        Some(_) => VolumeRecoveryDecision::PreserveUserChange,
    }
}

fn clear_recovery_state(state: &mut super::MediaControllerState) {
    state.conv_original_volume = None;
    state.conv_applied_volume = None;
    state.conv_conversation_started = false;
    state.conv_user_overrode_volume = false;
}

fn target_percent(status: u8, original_percent: u32) -> Option<u32> {
    match status {
        1 | 3 => Some(original_percent.min(25)),
        2 => Some(original_percent.min(15)),
        _ => None,
    }
}

fn can_initialize_recovery(status: u8) -> bool {
    matches!(status, 1 | 2)
}

impl MediaController {
    /// Restores the exact pre-conversation channels only while the current
    /// volume still matches the app's confirmed attenuation. A newer user
    /// adjustment wins and clears the stale recovery snapshot without a write.
    pub(crate) async fn restore_conversational_awareness_volume(&self) -> bool {
        let _volume_guard = self.volume_gate.lock().await;
        self.restore_conversational_awareness_volume_inner().await
    }

    async fn restore_conversational_awareness_volume_inner(&self) -> bool {
        let (mac, original, applied, user_overrode) = {
            let state = self.state.lock().await;
            if !state.conv_conversation_started {
                return true;
            }
            (
                state.connected_device_mac.clone(),
                state.conv_original_volume.clone(),
                state.conv_applied_volume.clone(),
                state.conv_user_overrode_volume,
            )
        };

        if user_overrode {
            let mut state = self.state.lock().await;
            clear_recovery_state(&mut state);
            info!("Preserved a user volume change made during conversational awareness");
            return true;
        }

        let Some(original) = original else {
            warn!("Conversation recovery is active without a volume snapshot; retaining state");
            return false;
        };
        if mac.is_empty() {
            warn!("Cannot restore conversation volume without a connected device");
            return false;
        }
        let Some(sink) = get_sink_name_by_mac(&mac).await else {
            warn!("Could not find the conversation audio sink; recovery will be retried later");
            return false;
        };
        let read_sink = sink.clone();
        let current = bounded_blocking("read conversational-awareness volume", move || {
            get_sink_volume_snapshot_by_name_sync(&read_sink)
        })
        .await
        .ok()
        .flatten();
        match volume_recovery_decision(applied.as_ref(), current.as_ref()) {
            VolumeRecoveryDecision::RetryRead => {
                warn!("Could not verify conversation volume; recovery will be retried later");
                return false;
            }
            VolumeRecoveryDecision::PreserveUserChange => {
                let mut state = self.state.lock().await;
                clear_recovery_state(&mut state);
                info!("Preserved a newer user-selected volume instead of restoring stale state");
                return true;
            }
            VolumeRecoveryDecision::ClearWithoutRestore => {
                let mut state = self.state.lock().await;
                clear_recovery_state(&mut state);
                debug!("Conversation ended without a confirmed app volume mutation");
                return true;
            }
            VolumeRecoveryDecision::Restore => {}
        }
        let restore_sink = sink.clone();
        let restored = bounded_blocking("restore conversational-awareness volume", move || {
            set_sink_volume_snapshot_sync(&restore_sink, &original)
        })
        .await;
        if !matches!(restored, Ok(true)) {
            warn!("Conversational-awareness volume restore was not confirmed for the target sink");
            return false;
        }

        let mut state = self.state.lock().await;
        clear_recovery_state(&mut state);
        info!("Restored the pre-conversation per-channel volume snapshot");
        true
    }

    pub async fn handle_conversational_awareness(&self, status: u8) {
        let _volume_guard = self.volume_gate.lock().await;
        match status {
            1..=3 => self.apply_conversation_attenuation(status).await,
            4 | 6 | 7 => {
                if !self.restore_conversational_awareness_volume_inner().await {
                    warn!("Conversation ended, but volume recovery remains pending");
                }
            }
            _ => debug!("Ignoring unknown conversational-awareness status {status}"),
        }
    }

    async fn apply_conversation_attenuation(&self, status: u8) {
        let mac = self.state.lock().await.connected_device_mac.clone();
        if mac.is_empty() {
            debug!("No connected device; ignoring conversational-awareness attenuation");
            return;
        }
        let Some(sink) = get_sink_name_by_mac(&mac).await else {
            warn!("Could not find the conversation audio sink; leaving volume unchanged");
            return;
        };

        let (existing_snapshot, expected_current, user_overrode) = {
            let state = self.state.lock().await;
            (
                state.conv_original_volume.clone(),
                state
                    .conv_applied_volume
                    .clone()
                    .or_else(|| state.conv_original_volume.clone()),
                state.conv_user_overrode_volume,
            )
        };
        if user_overrode {
            debug!("Conversation volume is user-controlled; skipping further attenuation");
            return;
        }
        let original = if let Some(snapshot) = existing_snapshot {
            let read_sink = sink.clone();
            let current = bounded_blocking("verify conversational-awareness volume", move || {
                get_sink_volume_snapshot_by_name_sync(&read_sink)
            })
            .await
            .ok()
            .flatten();
            let Some(expected) = expected_current else {
                warn!("Conversation recovery state is incomplete; leaving volume unchanged");
                return;
            };
            let Some(current) = current else {
                warn!("Could not verify current volume; leaving conversation volume unchanged");
                return;
            };
            if current != expected {
                let mut state = self.state.lock().await;
                state.conv_original_volume = None;
                state.conv_applied_volume = None;
                state.conv_user_overrode_volume = true;
                info!(
                    "Detected a user volume change; conversational awareness relinquished control"
                );
                return;
            }
            snapshot
        } else {
            if !can_initialize_recovery(status) {
                debug!(
                    "Ignoring conversational-awareness status {status} without a prior start snapshot"
                );
                return;
            }
            let read_sink = sink.clone();
            let snapshot = bounded_blocking("capture conversational-awareness volume", move || {
                get_sink_volume_snapshot_by_name_sync(&read_sink)
            })
            .await;
            let Some(snapshot) = snapshot.ok().flatten() else {
                warn!("Could not read current volume; conversation attenuation was not applied");
                return;
            };
            let mut state = self.state.lock().await;
            if state.conv_original_volume.is_none() {
                state.conv_original_volume = Some(snapshot.clone());
            }
            state.conv_applied_volume = None;
            state.conv_conversation_started = true;
            state.conv_user_overrode_volume = false;
            snapshot
        };

        // An earlier start may have recorded the snapshot before this event.
        self.state.lock().await.conv_conversation_started = true;
        let Some(original_percent) = original.average_percent() else {
            warn!("Captured an empty volume snapshot; leaving volume unchanged");
            return;
        };
        let Some(target_percent) = target_percent(status, original_percent) else {
            return;
        };
        if target_percent == original_percent {
            debug!("Conversation volume is already at or below the {target_percent}% ceiling");
            return;
        }

        let target = original.scaled_to_average_percent(target_percent);
        let applied_target = target.clone();
        let write_sink = sink.clone();
        let applied = bounded_blocking("set conversational-awareness volume", move || {
            set_sink_volume_snapshot_sync(&write_sink, &target)
        })
        .await;
        if matches!(applied, Ok(true)) {
            self.state.lock().await.conv_applied_volume = Some(applied_target);
            info!(
                "Applied conversational-awareness attenuation to {target_percent}% while preserving channel balance"
            );
        } else {
            let mut state = self.state.lock().await;
            state.conv_original_volume = None;
            state.conv_applied_volume = None;
            state.conv_user_overrode_volume = true;
            warn!(
                "Conversational-awareness attenuation was not confirmed; relinquishing volume control"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_targets_only_attenuate_never_amplify() {
        assert_eq!(target_percent(1, 80), Some(25));
        assert_eq!(target_percent(2, 80), Some(15));
        assert_eq!(target_percent(3, 80), Some(25));
        assert_eq!(target_percent(1, 10), Some(10));
        assert_eq!(target_percent(2, 10), Some(10));
    }

    #[test]
    fn terminal_and_unknown_statuses_do_not_define_attenuation() {
        for status in [0, 4, 5, 6, 7, 255] {
            assert_eq!(target_percent(status, 80), None);
        }
    }

    #[test]
    fn partial_increase_cannot_initialize_recovery_from_an_already_changed_volume() {
        assert!(can_initialize_recovery(1));
        assert!(can_initialize_recovery(2));
        assert!(!can_initialize_recovery(3));
    }

    #[test]
    fn recovery_restores_only_the_exact_snapshot_applied_by_the_app() {
        let applied = super::super::pulse::SinkVolumeSnapshot::for_test(vec![16_384, 8_192]);
        let same = applied.clone();
        let user_change = super::super::pulse::SinkVolumeSnapshot::for_test(vec![20_000, 10_000]);

        assert_eq!(
            volume_recovery_decision(Some(&applied), Some(&same)),
            VolumeRecoveryDecision::Restore
        );
        assert_eq!(
            volume_recovery_decision(Some(&applied), Some(&user_change)),
            VolumeRecoveryDecision::PreserveUserChange
        );
        assert_eq!(
            volume_recovery_decision(Some(&applied), None),
            VolumeRecoveryDecision::RetryRead
        );
    }

    #[test]
    fn no_confirmed_app_write_never_triggers_a_restore() {
        let current = super::super::pulse::SinkVolumeSnapshot::for_test(vec![32_768, 32_768]);
        assert_eq!(
            volume_recovery_decision(None, Some(&current)),
            VolumeRecoveryDecision::ClearWithoutRestore
        );
    }
}
