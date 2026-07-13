mod a2dp;
mod conversational_awareness;
mod ear_detection;
mod playback;
pub(crate) mod pulse;

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use pulse::SinkVolumeSnapshot;

// Some helpers intentionally perform a pactl mutation followed by a pactl
// confirmation read. Each child has its own three-second kill deadline, so the
// worker deadline must cover both while remaining finite.
const BLOCKING_AUDIO_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AudioRouteTarget {
    Connected,
    Disconnected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AudioRoutePhase {
    Idle,
    Activating,
    Active,
    Deactivating,
    Failed,
}

#[derive(Debug)]
struct CurrentRouteOperation {
    id: u64,
    owner_mac: String,
    target: AudioRouteTarget,
    cancellation: CancellationToken,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SinkInputOrigin {
    pub(crate) index: u32,
    pub(crate) sink_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActiveAudioRoute {
    pub(crate) owner_mac: String,
    pub(crate) sink_name: String,
    pub(crate) active_profile: String,
    pub(crate) original_default_sink: String,
    pub(crate) original_profile: String,
    pub(crate) sink_input_origins: Vec<SinkInputOrigin>,
}

#[derive(Debug)]
struct AudioRouteRuntime {
    next_id: u64,
    current: Option<CurrentRouteOperation>,
    active: Option<ActiveAudioRoute>,
    phase: AudioRoutePhase,
}

#[derive(Debug)]
pub(crate) struct AudioRouteAttempt {
    pub(crate) id: u64,
    pub(crate) owner_mac: String,
    pub(crate) target: AudioRouteTarget,
    pub(crate) cancellation: CancellationToken,
}

#[derive(Debug)]
pub(crate) struct AudioRouteCoordinator {
    gate: Arc<Mutex<()>>,
    runtime: StdMutex<AudioRouteRuntime>,
}

impl AudioRouteCoordinator {
    fn new() -> Self {
        Self {
            gate: Arc::new(Mutex::new(())),
            runtime: StdMutex::new(AudioRouteRuntime {
                next_id: 0,
                current: None,
                active: None,
                phase: AudioRoutePhase::Idle,
            }),
        }
    }

    pub(crate) fn begin_activation(&self, owner_mac: &str) -> AudioRouteAttempt {
        let mut runtime = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(current) = runtime.current.take() {
            current.cancellation.cancel();
        }
        runtime.next_id = runtime.next_id.wrapping_add(1);
        let cancellation = CancellationToken::new();
        let id = runtime.next_id;
        runtime.phase = AudioRoutePhase::Activating;
        runtime.current = Some(CurrentRouteOperation {
            id,
            owner_mac: owner_mac.to_string(),
            target: AudioRouteTarget::Connected,
            cancellation: cancellation.clone(),
        });
        AudioRouteAttempt {
            id,
            owner_mac: owner_mac.to_string(),
            target: AudioRouteTarget::Connected,
            cancellation,
        }
    }

    /// Starts a disconnect only when `owner_mac` owns the process-global route.
    /// A remembered but inactive device disconnecting must not cancel an
    /// activation or route owned by another device.
    pub(crate) fn begin_deactivation(&self, owner_mac: &str) -> Option<AudioRouteAttempt> {
        let mut runtime = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        if runtime
            .current
            .as_ref()
            .is_some_and(|current| current.owner_mac != owner_mac)
        {
            return None;
        }
        let owns_active = runtime
            .active
            .as_ref()
            .is_some_and(|active| active.owner_mac == owner_mac);
        let owns_operation = runtime.current.as_ref().is_some_and(|current| {
            current.owner_mac == owner_mac && current.target == AudioRouteTarget::Connected
        });
        if !owns_active && !owns_operation {
            return None;
        }
        if let Some(current) = runtime.current.take() {
            current.cancellation.cancel();
        }
        runtime.next_id = runtime.next_id.wrapping_add(1);
        let cancellation = CancellationToken::new();
        let id = runtime.next_id;
        runtime.phase = AudioRoutePhase::Deactivating;
        runtime.current = Some(CurrentRouteOperation {
            id,
            owner_mac: owner_mac.to_string(),
            target: AudioRouteTarget::Disconnected,
            cancellation: cancellation.clone(),
        });
        Some(AudioRouteAttempt {
            id,
            owner_mac: owner_mac.to_string(),
            target: AudioRouteTarget::Disconnected,
            cancellation,
        })
    }

    pub(crate) fn gate(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.gate)
    }

    pub(crate) fn active_route(&self) -> Option<ActiveAudioRoute> {
        self.runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .active
            .clone()
    }

    pub(crate) fn finish(
        &self,
        attempt: &AudioRouteAttempt,
        succeeded: bool,
        replacement: Option<ActiveAudioRoute>,
    ) {
        let mut runtime = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        let is_current = runtime
            .current
            .as_ref()
            .is_some_and(|current| current.id == attempt.id);
        if !is_current {
            return;
        }
        runtime.current = None;
        if succeeded {
            match attempt.target {
                AudioRouteTarget::Connected => {
                    if let Some(active) = replacement {
                        debug_assert_eq!(active.owner_mac, attempt.owner_mac);
                        runtime.active = Some(active);
                    }
                }
                AudioRouteTarget::Disconnected => {
                    if runtime
                        .active
                        .as_ref()
                        .is_some_and(|active| active.owner_mac == attempt.owner_mac)
                    {
                        runtime.active = None;
                    }
                }
            }
        }
        runtime.phase = if runtime.active.is_some() {
            AudioRoutePhase::Active
        } else if succeeded {
            AudioRoutePhase::Idle
        } else {
            AudioRoutePhase::Failed
        };
    }

    #[cfg(test)]
    fn phase(&self) -> AudioRoutePhase {
        self.runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .phase
    }

    #[cfg(test)]
    fn install_active_for_test(&self, active: ActiveAudioRoute) {
        let mut runtime = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        runtime.active = Some(active);
        runtime.phase = AudioRoutePhase::Active;
    }
}

#[derive(Debug)]
pub(crate) enum BlockingAudioError {
    TimedOut(&'static str),
    WorkerFailed(&'static str),
}

impl std::fmt::Display for BlockingAudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut(operation) => write!(f, "{operation} timed out"),
            Self::WorkerFailed(operation) => write!(f, "{operation} worker failed"),
        }
    }
}

impl std::error::Error for BlockingAudioError {}

pub(crate) async fn bounded_blocking<T, F>(
    operation: &'static str,
    task: F,
) -> Result<T, BlockingAudioError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match tokio::time::timeout(BLOCKING_AUDIO_TIMEOUT, tokio::task::spawn_blocking(task)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(BlockingAudioError::WorkerFailed(operation)),
        Err(_) => Err(BlockingAudioError::TimedOut(operation)),
    }
}

pub(crate) struct MediaControllerState {
    pub(crate) connected_device_mac: String,
    pub(crate) local_mac: String,
    pub(crate) is_playing: bool,
    pub(crate) paused_by_app_services: Vec<String>,
    pub(crate) old_in_ear_data: Vec<bool>,
    pub(crate) pending_in_ear_data: Option<Vec<bool>>,
    pub(crate) ear_debounce_generation: u64,
    pub(crate) i_paused_the_media: bool,
    pub(crate) ear_detection_enabled: bool,
    pub(crate) conv_original_volume: Option<SinkVolumeSnapshot>,
    pub(crate) conv_applied_volume: Option<SinkVolumeSnapshot>,
    pub(crate) conv_conversation_started: bool,
    pub(crate) conv_user_overrode_volume: bool,
    pub(crate) takeover_in_progress: bool,
    pub(crate) takeover_paused: bool,
    pub(crate) takeover_paused_until: Option<Instant>,
}

impl MediaControllerState {
    fn new() -> Self {
        MediaControllerState {
            connected_device_mac: String::new(),
            local_mac: String::new(),
            is_playing: false,
            paused_by_app_services: Vec::new(),
            old_in_ear_data: Vec::new(),
            pending_in_ear_data: None,
            ear_debounce_generation: 0,
            i_paused_the_media: false,
            ear_detection_enabled: true,
            conv_original_volume: None,
            conv_applied_volume: None,
            conv_conversation_started: false,
            conv_user_overrode_volume: false,
            takeover_in_progress: false,
            takeover_paused: false,
            takeover_paused_until: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TakeoverPauseStatus {
    pub paused: bool,
    pub paused_until: Option<Instant>,
}

impl TakeoverPauseStatus {
    pub fn active(paused_until: Option<Instant>) -> Self {
        Self {
            paused: true,
            paused_until,
        }
    }

    pub fn resumed() -> Self {
        Self {
            paused: false,
            paused_until: None,
        }
    }

    pub fn is_paused(&self) -> bool {
        if !self.paused {
            return false;
        }
        self.paused_until.is_none_or(|until| until > Instant::now())
    }

    pub fn remaining(&self) -> Option<Duration> {
        if !self.paused {
            return None;
        }
        self.paused_until
            .and_then(|until| until.checked_duration_since(Instant::now()))
    }
}

impl Default for TakeoverPauseStatus {
    fn default() -> Self {
        Self::resumed()
    }
}

#[derive(Clone, Debug)]
pub enum TakeoverPauseCommand {
    Pause { duration: Option<Duration> },
    Resume,
}

#[derive(Clone)]
pub struct MediaController {
    pub(crate) state: Arc<Mutex<MediaControllerState>>,
    pub(crate) route_coordinator: Arc<AudioRouteCoordinator>,
    pub(crate) volume_gate: Arc<Mutex<()>>,
}

fn global_route_coordinator() -> Arc<AudioRouteCoordinator> {
    static COORDINATOR: OnceLock<Arc<AudioRouteCoordinator>> = OnceLock::new();
    Arc::clone(COORDINATOR.get_or_init(|| Arc::new(AudioRouteCoordinator::new())))
}

fn global_volume_gate() -> Arc<Mutex<()>> {
    static GATE: OnceLock<Arc<Mutex<()>>> = OnceLock::new();
    Arc::clone(GATE.get_or_init(|| Arc::new(Mutex::new(()))))
}

impl MediaController {
    pub fn new(connected_mac: String, local_mac: String) -> Self {
        let mut state = MediaControllerState::new();
        state.connected_device_mac = connected_mac;
        state.local_mac = local_mac;
        MediaController {
            state: Arc::new(Mutex::new(state)),
            // Default sink, Bluetooth profiles, and desktop volume are process-global
            // resources even when multiple AirPods sessions are connected.
            route_coordinator: global_route_coordinator(),
            volume_gate: global_volume_gate(),
        }
    }

    fn refresh_takeover_pause(state: &mut MediaControllerState) {
        if state.takeover_paused
            && state
                .takeover_paused_until
                .is_some_and(|until| until <= Instant::now())
        {
            state.takeover_paused = false;
            state.takeover_paused_until = None;
        }
    }

    fn takeover_pause_status_from_state(state: &MediaControllerState) -> TakeoverPauseStatus {
        if state.takeover_paused {
            TakeoverPauseStatus::active(state.takeover_paused_until)
        } else {
            TakeoverPauseStatus::resumed()
        }
    }

    pub async fn pause_takeover(&self, duration: Option<Duration>) -> TakeoverPauseStatus {
        let mut state = self.state.lock().await;
        state.takeover_paused = true;
        state.takeover_paused_until = duration.map(|duration| Instant::now() + duration);
        Self::takeover_pause_status_from_state(&state)
    }

    pub async fn resume_takeover(&self) -> TakeoverPauseStatus {
        let mut state = self.state.lock().await;
        state.takeover_paused = false;
        state.takeover_paused_until = None;
        Self::takeover_pause_status_from_state(&state)
    }

    pub async fn takeover_pause_status(&self) -> TakeoverPauseStatus {
        let mut state = self.state.lock().await;
        Self::refresh_takeover_pause(&mut state);
        Self::takeover_pause_status_from_state(&state)
    }

    pub fn takeover_pause_status_now(&self) -> TakeoverPauseStatus {
        match self.state.try_lock() {
            Ok(mut state) => {
                Self::refresh_takeover_pause(&mut state);
                Self::takeover_pause_status_from_state(&state)
            }
            Err(_) => TakeoverPauseStatus::default(),
        }
    }

    pub(crate) async fn local_mac(&self) -> String {
        self.state.lock().await.local_mac.clone()
    }

    pub(crate) async fn takeover_is_paused(&self) -> bool {
        self.takeover_pause_status().await.is_paused()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(owner: &str) -> ActiveAudioRoute {
        ActiveAudioRoute {
            owner_mac: owner.to_string(),
            sink_name: format!("bluez_output.{owner}"),
            active_profile: "a2dp-sink".to_string(),
            original_default_sink: "alsa_output.speakers".to_string(),
            original_profile: "off".to_string(),
            sink_input_origins: Vec::new(),
        }
    }

    #[test]
    fn newer_route_attempt_cancels_and_supersedes_older_attempt() {
        let coordinator = AudioRouteCoordinator::new();
        let first = coordinator.begin_activation("AA");
        assert_eq!(coordinator.phase(), AudioRoutePhase::Activating);

        let second = coordinator.begin_activation("BB");
        assert!(first.cancellation.is_cancelled());
        assert!(!second.cancellation.is_cancelled());
        assert_eq!(coordinator.phase(), AudioRoutePhase::Activating);

        coordinator.finish(&first, true, Some(active("AA")));
        assert_eq!(coordinator.phase(), AudioRoutePhase::Activating);
        coordinator.finish(&second, true, Some(active("BB")));
        assert_eq!(coordinator.phase(), AudioRoutePhase::Active);
        assert_eq!(
            coordinator.active_route().map(|route| route.owner_mac),
            Some("BB".to_string())
        );
    }

    #[test]
    fn route_state_records_failure_without_overwriting_newer_operation() {
        let coordinator = AudioRouteCoordinator::new();
        let attempt = coordinator.begin_activation("AA");
        coordinator.finish(&attempt, false, None);
        assert_eq!(coordinator.phase(), AudioRoutePhase::Failed);
    }

    #[test]
    fn unrelated_disconnect_neither_cancels_nor_clears_current_owner() {
        let coordinator = AudioRouteCoordinator::new();
        coordinator.install_active_for_test(active("BB"));
        assert!(coordinator.begin_deactivation("AA").is_none());
        assert_eq!(
            coordinator.active_route().map(|route| route.owner_mac),
            Some("BB".to_string())
        );

        let incoming = coordinator.begin_activation("CC");
        assert!(coordinator.begin_deactivation("BB").is_none());
        assert!(!incoming.cancellation.is_cancelled());
        coordinator.finish(&incoming, true, Some(active("CC")));
        assert_eq!(
            coordinator.active_route().map(|route| route.owner_mac),
            Some("CC".to_string())
        );
    }

    #[test]
    fn failed_handoff_preserves_outgoing_owner_and_its_restore_snapshots() {
        let coordinator = AudioRouteCoordinator::new();
        let mut outgoing = active("AA");
        outgoing.original_default_sink = "alsa_output.hdmi".to_string();
        outgoing.original_profile = "headset-head-unit".to_string();
        coordinator.install_active_for_test(outgoing.clone());

        let incoming = coordinator.begin_activation("BB");
        coordinator.finish(&incoming, false, None);

        assert_eq!(coordinator.active_route(), Some(outgoing));
        assert_eq!(coordinator.phase(), AudioRoutePhase::Active);
    }

    #[test]
    fn successful_handoff_has_one_owner_and_old_owner_cannot_release_it() {
        let coordinator = AudioRouteCoordinator::new();
        coordinator.install_active_for_test(active("AA"));
        let incoming = coordinator.begin_activation("BB");
        let mut replacement = active("BB");
        replacement.original_default_sink = "alsa_output.speakers".to_string();
        replacement.original_profile = "headset-head-unit".to_string();
        coordinator.finish(&incoming, true, Some(replacement.clone()));

        assert_eq!(coordinator.active_route(), Some(replacement));
        assert!(coordinator.begin_deactivation("AA").is_none());
        assert_eq!(
            coordinator.active_route().map(|route| route.owner_mac),
            Some("BB".to_string())
        );
    }

    #[test]
    fn owner_disconnect_cancels_its_inflight_activation() {
        let coordinator = AudioRouteCoordinator::new();
        let activation = coordinator.begin_activation("AA");
        let deactivation = coordinator
            .begin_deactivation("AA")
            .expect("same owner can cancel activation");
        assert!(activation.cancellation.is_cancelled());
        coordinator.finish(&activation, true, Some(active("AA")));
        assert_eq!(coordinator.phase(), AudioRoutePhase::Deactivating);
        coordinator.finish(&deactivation, true, None);
        assert_eq!(coordinator.phase(), AudioRoutePhase::Idle);
    }

    #[test]
    fn device_sessions_share_process_global_audio_mutation_guards() {
        let first = MediaController::new("AA:AA:AA:AA:AA:AA".into(), "11:11:11:11:11:11".into());
        let second = MediaController::new("BB:BB:BB:BB:BB:BB".into(), "11:11:11:11:11:11".into());

        assert!(Arc::ptr_eq(
            &first.route_coordinator,
            &second.route_coordinator
        ));
        assert!(Arc::ptr_eq(&first.volume_gate, &second.volume_gate));
    }
}
