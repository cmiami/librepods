use crate::bluetooth::aacp::EarDetectionStatus;
use log::{debug, info, warn};
use std::time::Duration;

use super::{MediaController, MediaControllerState};

const DEBOUNCE_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WearState {
    AllOut,
    Partial,
    AllIn,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EarTransition {
    Inserted,
    RemovedAll,
    RemovedOne,
    ReinsertedAll,
    NoAction,
}

fn wear_state(values: &[bool]) -> WearState {
    if values.is_empty() {
        WearState::Unknown
    } else if values.iter().all(|value| !value) {
        WearState::AllOut
    } else if values.iter().all(|value| *value) {
        WearState::AllIn
    } else {
        WearState::Partial
    }
}

fn classify_transition(old: &[bool], new: &[bool]) -> EarTransition {
    match (wear_state(old), wear_state(new)) {
        (WearState::AllOut, WearState::Partial | WearState::AllIn) => EarTransition::Inserted,
        (WearState::Partial | WearState::AllIn, WearState::AllOut) => EarTransition::RemovedAll,
        (WearState::AllIn, WearState::Partial) => EarTransition::RemovedOne,
        (WearState::Partial, WearState::AllIn) => EarTransition::ReinsertedAll,
        _ => EarTransition::NoAction,
    }
}

fn queue_snapshot(state: &mut MediaControllerState, values: Vec<bool>) -> u64 {
    state.ear_debounce_generation = state.ear_debounce_generation.wrapping_add(1);
    state.pending_in_ear_data = Some(values);
    state.ear_debounce_generation
}

fn take_snapshot_if_current(
    state: &mut MediaControllerState,
    generation: u64,
) -> Option<(Vec<bool>, Vec<bool>)> {
    if state.ear_debounce_generation != generation {
        return None;
    }
    let new = state.pending_in_ear_data.take()?;
    let old = std::mem::replace(&mut state.old_in_ear_data, new.clone());
    Some((old, new))
}

fn should_restore_route_after_insertion(app_paused_media: bool, takeover_paused: bool) -> bool {
    app_paused_media && !takeover_paused
}

impl MediaController {
    /// Coalesces sensor chatter and applies only the final stable snapshot.
    /// The caller is never held for the debounce interval, so subsequent AACP
    /// events can supersede the pending transition.
    pub async fn handle_ear_detection(
        &self,
        old_statuses: Vec<EarDetectionStatus>,
        new_statuses: Vec<EarDetectionStatus>,
    ) {
        let old_from_event = old_statuses
            .iter()
            .map(|status| *status == EarDetectionStatus::InEar)
            .collect::<Vec<_>>();
        let new = new_statuses
            .iter()
            .map(|status| *status == EarDetectionStatus::InEar)
            .collect::<Vec<_>>();

        let generation = {
            let mut state = self.state.lock().await;
            if !state.ear_detection_enabled {
                state.old_in_ear_data = new;
                state.pending_in_ear_data = None;
                debug!("Ear detection is disabled; refreshed baseline only");
                return;
            }
            if state.old_in_ear_data.is_empty() {
                if old_from_event.is_empty() {
                    state.old_in_ear_data = new;
                    info!("Established the initial ear-detection baseline");
                    return;
                }
                state.old_in_ear_data = old_from_event;
            }
            queue_snapshot(&mut state, new)
        };

        let controller = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(DEBOUNCE_INTERVAL).await;
            controller.apply_debounced_ear_snapshot(generation).await;
        });
    }

    async fn apply_debounced_ear_snapshot(&self, generation: u64) {
        let snapshot = {
            let mut state = self.state.lock().await;
            if !state.ear_detection_enabled {
                state.pending_in_ear_data = None;
                return;
            }
            take_snapshot_if_current(&mut state, generation)
        };
        let Some((old, new)) = snapshot else {
            debug!("Discarded a superseded ear-detection snapshot");
            return;
        };

        let transition = classify_transition(&old, &new);
        debug!("Applying stable ear transition {transition:?}: {old:?} -> {new:?}");
        match transition {
            EarTransition::Inserted | EarTransition::ReinsertedAll => {
                let app_paused_media = self.state.lock().await.i_paused_the_media;
                let takeover_paused = self.takeover_is_paused().await;
                if !should_restore_route_after_insertion(app_paused_media, takeover_paused) {
                    debug!(
                        "Ear insertion left audio routing unchanged (app_paused_media={app_paused_media}, takeover_paused={takeover_paused})"
                    );
                    return;
                }
                if let Err(error) = self.ensure_a2dp_route().await {
                    warn!("Ear insertion did not produce a confirmed audio route: {error}");
                    return;
                }
                if self.resume().await {
                    self.state.lock().await.i_paused_the_media = false;
                }
            }
            EarTransition::RemovedAll => {
                if self.pause().await {
                    self.state.lock().await.i_paused_the_media = true;
                }
            }
            EarTransition::RemovedOne => {
                if self.pause().await {
                    self.state.lock().await.i_paused_the_media = true;
                }
            }
            EarTransition::NoAction => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_classification_handles_real_wear_states() {
        assert_eq!(
            classify_transition(&[false, false], &[true, false]),
            EarTransition::Inserted
        );
        assert_eq!(
            classify_transition(&[true, false], &[false, false]),
            EarTransition::RemovedAll
        );
        assert_eq!(
            classify_transition(&[true, true], &[true, false]),
            EarTransition::RemovedOne
        );
        assert_eq!(
            classify_transition(&[true, false], &[true, true]),
            EarTransition::ReinsertedAll
        );
        assert_eq!(classify_transition(&[], &[]), EarTransition::NoAction);
    }

    #[test]
    fn debounce_keeps_only_the_latest_snapshot_without_advancing_baseline_early() {
        let mut state = MediaControllerState::new();
        state.old_in_ear_data = vec![true, true];
        let stale = queue_snapshot(&mut state, vec![false, true]);
        let current = queue_snapshot(&mut state, vec![false, false]);

        assert_eq!(take_snapshot_if_current(&mut state, stale), None);
        assert_eq!(state.old_in_ear_data, vec![true, true]);
        assert_eq!(
            take_snapshot_if_current(&mut state, current),
            Some((vec![true, true], vec![false, false]))
        );
        assert_eq!(state.old_in_ear_data, vec![false, false]);
    }

    #[test]
    fn insertion_only_restores_a_route_the_app_previously_paused() {
        assert!(should_restore_route_after_insertion(true, false));
        assert!(!should_restore_route_after_insertion(false, false));
        assert!(!should_restore_route_after_insertion(true, true));
        assert!(!should_restore_route_after_insertion(false, true));
    }
}
