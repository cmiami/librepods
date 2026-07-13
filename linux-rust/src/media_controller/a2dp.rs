use log::{debug, info};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use super::pulse::*;
use super::{
    ActiveAudioRoute, AudioRouteAttempt, BlockingAudioError, MediaController, SinkInputOrigin,
    bounded_blocking,
};

const CARD_READY_ATTEMPTS: usize = 8;
const SINK_READY_ATTEMPTS: usize = 16;
const DEFAULT_SINK_ATTEMPTS: usize = 12;
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(250);
const ROUTE_OPERATION_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug)]
pub enum AudioRouteError {
    NoConnectedDevice,
    NoAudioCard,
    ProfileSnapshotUnavailable,
    ProfileActivationFailed(String),
    ProfileRestoreFailed { profile: String },
    SinkUnavailable,
    SinkInputSnapshotUnavailable,
    SinkInputSwitchFailed { index: u32 },
    DefaultSinkUnavailable,
    DefaultSinkSwitchFailed,
    PreviousSinkRestoreFailed,
    PactlUnavailable,
    TimedOut(&'static str),
    WorkerFailed(&'static str),
    Cancelled,
    RollbackFailed { operation: String, rollback: String },
    DeactivationFailed(String),
}

impl std::fmt::Display for AudioRouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoConnectedDevice => f.write_str("no connected AirPods MAC is available"),
            Self::NoAudioCard => f.write_str("no Pulse/PipeWire audio card found for AirPods"),
            Self::ProfileSnapshotUnavailable => {
                f.write_str("could not capture the current Bluetooth profile for AirPods")
            }
            Self::ProfileActivationFailed(profile) => {
                write!(f, "failed to activate audio profile {profile}")
            }
            Self::ProfileRestoreFailed { profile } => {
                write!(f, "failed to restore Bluetooth profile {profile}")
            }
            Self::SinkUnavailable => f.write_str("no AirPods audio sink appeared"),
            Self::SinkInputSnapshotUnavailable => {
                f.write_str("could not capture current application audio routes")
            }
            Self::SinkInputSwitchFailed { index } => {
                write!(
                    f,
                    "failed to move application audio stream {index} to the requested sink"
                )
            }
            Self::DefaultSinkUnavailable => {
                f.write_str("could not capture the current default sink for safe rollback")
            }
            Self::DefaultSinkSwitchFailed => {
                f.write_str("failed to confirm the target Bluetooth sink as the default")
            }
            Self::PreviousSinkRestoreFailed => {
                f.write_str("failed to restore the previous default sink")
            }
            Self::PactlUnavailable => f.write_str("pactl is unavailable"),
            Self::TimedOut(operation) => write!(f, "{operation} timed out"),
            Self::WorkerFailed(operation) => write!(f, "{operation} worker failed"),
            Self::Cancelled => f.write_str("audio route operation was cancelled"),
            Self::RollbackFailed {
                operation,
                rollback,
            } => write!(
                f,
                "audio route failed ({operation}); rollback also failed ({rollback})"
            ),
            Self::DeactivationFailed(reason) => {
                write!(f, "audio route deactivation was incomplete: {reason}")
            }
        }
    }
}

impl std::error::Error for AudioRouteError {}

impl From<BlockingAudioError> for AudioRouteError {
    fn from(value: BlockingAudioError) -> Self {
        match value {
            BlockingAudioError::TimedOut(operation) => Self::TimedOut(operation),
            BlockingAudioError::WorkerFailed(operation) => Self::WorkerFailed(operation),
        }
    }
}

struct RouteCancellation {
    internal: CancellationToken,
    external: Option<CancellationToken>,
    deadline: tokio::time::Instant,
}

impl RouteCancellation {
    fn new(attempt: &AudioRouteAttempt, external: Option<&CancellationToken>) -> Self {
        Self {
            internal: attempt.cancellation.clone(),
            external: external.cloned(),
            deadline: tokio::time::Instant::now() + ROUTE_OPERATION_TIMEOUT,
        }
    }

    fn terminal_error(&self) -> Option<AudioRouteError> {
        if tokio::time::Instant::now() >= self.deadline {
            return Some(AudioRouteError::TimedOut("audio route operation"));
        }
        (self.internal.is_cancelled()
            || self
                .external
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled))
        .then_some(AudioRouteError::Cancelled)
    }

    async fn stopped(&self) -> AudioRouteError {
        if let Some(external) = &self.external {
            tokio::select! {
                () = self.internal.cancelled() => AudioRouteError::Cancelled,
                () = external.cancelled() => AudioRouteError::Cancelled,
                () = tokio::time::sleep_until(self.deadline) => AudioRouteError::TimedOut("audio route operation"),
            }
        } else {
            tokio::select! {
                () = self.internal.cancelled() => AudioRouteError::Cancelled,
                () = tokio::time::sleep_until(self.deadline) => AudioRouteError::TimedOut("audio route operation"),
            }
        }
    }

    async fn sleep(&self, duration: Duration) -> Result<(), AudioRouteError> {
        tokio::select! {
            error = self.stopped() => Err(error),
            () = tokio::time::sleep(duration) => Ok(()),
        }
    }

    fn check(&self) -> Result<(), AudioRouteError> {
        self.terminal_error().map_or(Ok(()), Err)
    }
}

#[derive(Debug)]
struct PreparedProfile {
    active: String,
    original: String,
}

#[derive(Debug)]
struct RoutePreparationError {
    error: AudioRouteError,
    original_profile: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RouteMutationSnapshot {
    default_sink: String,
    input_routes: Vec<SinkInputRoute>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct RouteMutationOwnership {
    default_sink: Option<String>,
    input_routes: HashMap<u32, String>,
}

impl RouteMutationOwnership {
    fn is_empty(&self) -> bool {
        self.default_sink.is_none() && self.input_routes.is_empty()
    }

    fn confirm_default_sink(&mut self, sink: &str) {
        self.default_sink = Some(sink.to_string());
    }

    fn confirm_input_route(&mut self, index: u32, sink: &str) {
        self.input_routes.insert(index, sink.to_string());
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RouteMutationTransaction {
    snapshot: RouteMutationSnapshot,
    ownership: RouteMutationOwnership,
}

impl RouteMutationTransaction {
    fn new(snapshot: RouteMutationSnapshot) -> Self {
        Self {
            snapshot,
            ownership: RouteMutationOwnership::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OwnedValueRestoreDecision {
    Restore,
    AlreadyRestored,
    Superseded,
    Unavailable,
}

/// A rollback may only write over the last value that this transaction
/// successfully set and confirmed. Any third value belongs to a newer desktop
/// policy or user action and must win the race.
fn owned_value_restore_decision(
    current: Option<&str>,
    previous: &str,
    owned: Option<&str>,
) -> OwnedValueRestoreDecision {
    let Some(current) = current else {
        return OwnedValueRestoreDecision::Unavailable;
    };
    if current == previous {
        return OwnedValueRestoreDecision::AlreadyRestored;
    }
    if owned == Some(current) {
        OwnedValueRestoreDecision::Restore
    } else {
        OwnedValueRestoreDecision::Superseded
    }
}

fn extend_route_snapshot_for_current_inputs(
    snapshot: &RouteMutationSnapshot,
    current: &[SinkInputRoute],
    target_sink: &str,
) -> RouteMutationSnapshot {
    let original = snapshot
        .input_routes
        .iter()
        .map(|route| (route.index, route.sink_name.as_str()))
        .collect::<HashMap<_, _>>();
    let mut input_routes = current
        .iter()
        .map(|route| SinkInputRoute {
            index: route.index,
            sink_name: original
                .get(&route.index)
                .copied()
                .unwrap_or_else(|| {
                    if route.sink_name == target_sink {
                        snapshot.default_sink.as_str()
                    } else {
                        route.sink_name.as_str()
                    }
                })
                .to_string(),
        })
        .collect::<Vec<_>>();
    input_routes.sort_by_key(|route| route.index);
    RouteMutationSnapshot {
        default_sink: snapshot.default_sink.clone(),
        input_routes,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DefaultSinkRestoreDecision {
    Restore,
    AlreadyRestored,
    Superseded,
}

fn default_sink_restore_decision(
    current: Option<&str>,
    previous: &str,
    owned_sink: &str,
) -> DefaultSinkRestoreDecision {
    let Some(current) = current else {
        return DefaultSinkRestoreDecision::Restore;
    };
    if current == previous {
        return DefaultSinkRestoreDecision::AlreadyRestored;
    }
    if current == owned_sink {
        DefaultSinkRestoreDecision::Restore
    } else {
        DefaultSinkRestoreDecision::Superseded
    }
}

fn is_a2dp_profile(profile: &str) -> bool {
    profile.starts_with("a2dp-sink")
}

/// Carries the first known destination for each stream through A -> B route
/// handoffs. Streams created while A owns the route are restored to the
/// process baseline, not to A's sink after A's profile has been restored.
fn merge_input_origins(
    previous: Option<&ActiveAudioRoute>,
    routes_before_switch: &[SinkInputRoute],
    baseline_sink: &str,
) -> Vec<SinkInputOrigin> {
    let existing = previous
        .into_iter()
        .flat_map(|active| active.sink_input_origins.iter())
        .map(|origin| (origin.index, origin.sink_name.clone()))
        .collect::<HashMap<_, _>>();
    let previous_sink = previous.map(|active| active.sink_name.as_str());
    let mut origins = routes_before_switch
        .iter()
        .map(|route| SinkInputOrigin {
            index: route.index,
            sink_name: existing.get(&route.index).cloned().unwrap_or_else(|| {
                if previous_sink == Some(route.sink_name.as_str()) {
                    baseline_sink.to_string()
                } else {
                    route.sink_name.clone()
                }
            }),
        })
        .collect::<Vec<_>>();
    origins.sort_by_key(|origin| origin.index);
    origins
}

/// Only streams that still follow the app-owned sink are restored. A stream
/// manually moved by the user is deliberately left where the user put it.
fn input_restore_plan(
    active: &ActiveAudioRoute,
    current: &[SinkInputRoute],
) -> Vec<SinkInputRoute> {
    let origins = active
        .sink_input_origins
        .iter()
        .map(|origin| (origin.index, origin.sink_name.as_str()))
        .collect::<HashMap<_, _>>();
    let mut plan = current
        .iter()
        .filter(|route| route.sink_name == active.sink_name)
        .filter_map(|route| {
            let target = origins
                .get(&route.index)
                .copied()
                .unwrap_or(active.original_default_sink.as_str());
            (target != route.sink_name).then(|| SinkInputRoute {
                index: route.index,
                sink_name: target.to_string(),
            })
        })
        .collect::<Vec<_>>();
    plan.sort_by_key(|route| route.index);
    plan
}

fn deactivation_target_snapshot(
    active: &ActiveAudioRoute,
    current_default: &str,
    current_inputs: &[SinkInputRoute],
) -> RouteMutationSnapshot {
    let restore_plan = input_restore_plan(active, current_inputs)
        .into_iter()
        .map(|route| (route.index, route.sink_name))
        .collect::<HashMap<_, _>>();
    let input_routes = current_inputs
        .iter()
        .map(|route| SinkInputRoute {
            index: route.index,
            sink_name: restore_plan
                .get(&route.index)
                .cloned()
                .unwrap_or_else(|| route.sink_name.clone()),
        })
        .collect();
    let default_sink = match default_sink_restore_decision(
        Some(current_default),
        &active.original_default_sink,
        &active.sink_name,
    ) {
        DefaultSinkRestoreDecision::Restore => active.original_default_sink.clone(),
        DefaultSinkRestoreDecision::AlreadyRestored | DefaultSinkRestoreDecision::Superseded => {
            current_default.to_string()
        }
    };
    RouteMutationSnapshot {
        default_sink,
        input_routes,
    }
}

fn should_release_after_ownership_change(
    was_owned_locally: bool,
    is_owned_locally: bool,
    active_owner: Option<&str>,
    device_mac: &str,
) -> bool {
    was_owned_locally && !is_owned_locally && active_owner == Some(device_mac)
}

impl MediaController {
    /// Applies a confirmed local -> remote AirPods ownership edge. Duplicate
    /// `false` events, startup state, and events from an inactive remembered
    /// device are intentionally no-ops. Acquisition policy only gates the
    /// MPRIS pause; an already-owned route is always released to avoid silence.
    pub async fn release_route_after_confirmed_ownership_loss(
        &self,
        was_owned_locally: bool,
        is_owned_locally: bool,
        takeover_enabled: bool,
    ) -> Result<bool, AudioRouteError> {
        let device_mac = self.state.lock().await.connected_device_mac.clone();
        let active = self.route_coordinator.active_route();
        if !should_release_after_ownership_change(
            was_owned_locally,
            is_owned_locally,
            active.as_ref().map(|route| route.owner_mac.as_str()),
            &device_mac,
        ) {
            return Ok(false);
        }

        if takeover_enabled {
            self.pause_all_media().await;
        }
        self.deactivate_a2dp_profile().await?;
        Ok(true)
    }

    pub async fn ensure_a2dp_route(&self) -> Result<(), AudioRouteError> {
        self.ensure_a2dp_route_with_token(None).await
    }

    pub async fn ensure_a2dp_route_until_cancelled(
        &self,
        token: &CancellationToken,
    ) -> Result<(), AudioRouteError> {
        self.ensure_a2dp_route_with_token(Some(token)).await
    }

    async fn ensure_a2dp_route_with_token(
        &self,
        external: Option<&CancellationToken>,
    ) -> Result<(), AudioRouteError> {
        let mac = self.state.lock().await.connected_device_mac.clone();
        if mac.is_empty() {
            return Err(AudioRouteError::NoConnectedDevice);
        }
        let attempt = self.route_coordinator.begin_activation(&mac);
        let cancellation = RouteCancellation::new(&attempt, external);
        let result = async {
            let _guard = self.acquire_route_gate(&cancellation).await?;
            cancellation.check()?;
            self.activate_route_inner(&mac, &cancellation).await
        }
        .await;
        let replacement = result.as_ref().ok().cloned();
        self.route_coordinator
            .finish(&attempt, result.is_ok(), replacement);
        result.map(|_| ())
    }

    async fn acquire_route_gate(
        &self,
        cancellation: &RouteCancellation,
    ) -> Result<OwnedMutexGuard<()>, AudioRouteError> {
        let gate = self.route_coordinator.gate().lock_owned();
        tokio::pin!(gate);
        tokio::select! {
            error = cancellation.stopped() => Err(error),
            guard = &mut gate => Ok(guard),
        }
    }

    async fn activate_route_inner(
        &self,
        mac: &str,
        cancellation: &RouteCancellation,
    ) -> Result<ActiveAudioRoute, AudioRouteError> {
        debug!("Starting serialized A2DP route activation");
        let pactl_ok = bounded_blocking("check pactl availability", pactl_is_available).await?;
        cancellation.check()?;
        if !pactl_ok {
            return Err(AudioRouteError::PactlUnavailable);
        }

        let previous_active = self.route_coordinator.active_route();
        // Capture process-global state before activating a profile. PulseAudio's
        // switch-on-connect policy may change the default or move streams as
        // soon as an A2DP sink appears.
        let route_before_profile = self.capture_route_snapshot(cancellation).await?;
        let mut route_mutation = RouteMutationTransaction::new(route_before_profile);
        let prepared = match self.prepare_a2dp_profile(mac, cancellation).await {
            Ok(profile) => profile,
            Err(failure) => {
                let mut rollback = Vec::new();
                if let Some(original) = failure.original_profile
                    && !self.restore_profile(mac, &original).await
                {
                    rollback.push(format!("could not restore profile {original}"));
                }
                rollback.extend(self.restore_route_snapshot(&route_mutation).await);
                return Err(combine_rollback(failure.error, rollback));
            }
        };

        let sink = match self
            .wait_for_sink_after_profile_activation(mac, cancellation)
            .await
        {
            Ok(Some(sink)) => sink,
            Ok(None) => {
                let operation = self
                    .rollback_profile_error(
                        mac,
                        &prepared.original,
                        AudioRouteError::SinkUnavailable,
                    )
                    .await;
                let rollback = self.restore_route_snapshot(&route_mutation).await;
                return Err(combine_rollback(operation, rollback));
            }
            Err(error) => {
                let operation = self
                    .rollback_profile_error(mac, &prepared.original, error)
                    .await;
                let rollback = self.restore_route_snapshot(&route_mutation).await;
                return Err(combine_rollback(operation, rollback));
            }
        };

        match self
            .switch_default_and_inputs(&sink, &mut route_mutation, cancellation)
            .await
        {
            Ok(()) => {}
            Err(error) => {
                let operation = self
                    .rollback_profile_error(mac, &prepared.original, error)
                    .await;
                let rollback = self.restore_route_snapshot(&route_mutation).await;
                return Err(combine_rollback(operation, rollback));
            }
        }

        if let Some(outgoing) = previous_active
            .as_ref()
            .filter(|active| active.owner_mac != mac)
            && !self
                .restore_profile(&outgoing.owner_mac, &outgoing.original_profile)
                .await
        {
            let operation = AudioRouteError::ProfileRestoreFailed {
                profile: outgoing.original_profile.clone(),
            };
            let mut rollback = self.restore_route_snapshot(&route_mutation).await;
            if !self.restore_profile(mac, &prepared.original).await {
                rollback.push(format!(
                    "could not restore incoming profile {}",
                    prepared.original
                ));
            }
            if !self
                .restore_profile(&outgoing.owner_mac, &outgoing.active_profile)
                .await
            {
                rollback.push(format!(
                    "could not reassert outgoing profile {}",
                    outgoing.active_profile
                ));
            }
            rollback.extend(self.restore_route_snapshot(&route_mutation).await);
            return Err(combine_rollback(operation, rollback));
        }

        if let Some(outgoing) = previous_active
            .as_ref()
            .filter(|active| active.owner_mac != mac)
        {
            match self
                .switch_default_and_inputs(&sink, &mut route_mutation, cancellation)
                .await
            {
                Ok(()) => {}
                Err(operation) => {
                    let mut rollback = Vec::new();
                    if !self.restore_profile(mac, &prepared.original).await {
                        rollback.push(format!(
                            "could not restore incoming profile {}",
                            prepared.original
                        ));
                    }
                    if !self
                        .restore_profile(&outgoing.owner_mac, &outgoing.active_profile)
                        .await
                    {
                        rollback.push(format!(
                            "could not reassert outgoing profile {}",
                            outgoing.active_profile
                        ));
                    }
                    rollback.extend(self.restore_route_snapshot(&route_mutation).await);
                    return Err(combine_rollback(operation, rollback));
                }
            }
        }

        if let Err(operation) = cancellation.check() {
            let mut rollback = self.restore_route_snapshot(&route_mutation).await;
            let target_profile = previous_active
                .as_ref()
                .filter(|active| active.owner_mac == mac)
                .map(|active| active.active_profile.as_str())
                .unwrap_or(prepared.original.as_str());
            if !self.restore_profile(mac, target_profile).await {
                rollback.push(format!(
                    "could not restore incoming profile {target_profile}"
                ));
            }
            if let Some(outgoing) = previous_active
                .as_ref()
                .filter(|active| active.owner_mac != mac)
                && !self
                    .restore_profile(&outgoing.owner_mac, &outgoing.active_profile)
                    .await
            {
                rollback.push(format!(
                    "could not reassert outgoing profile {}",
                    outgoing.active_profile
                ));
            }
            rollback.extend(self.restore_route_snapshot(&route_mutation).await);
            return Err(combine_rollback(operation, rollback));
        }

        let original_default_sink = previous_active
            .as_ref()
            .map(|active| active.original_default_sink.clone())
            .unwrap_or_else(|| route_mutation.snapshot.default_sink.clone());
        let original_profile = previous_active
            .as_ref()
            .filter(|active| active.owner_mac == mac)
            .map(|active| active.original_profile.clone())
            .unwrap_or_else(|| prepared.original.clone());
        let sink_input_origins = merge_input_origins(
            previous_active.as_ref(),
            &route_mutation.snapshot.input_routes,
            &original_default_sink,
        );
        info!(
            "A2DP route is ready using profile {}; default sink and active streams were confirmed",
            prepared.active
        );
        Ok(ActiveAudioRoute {
            owner_mac: mac.to_string(),
            sink_name: sink,
            active_profile: prepared.active,
            original_default_sink,
            original_profile,
            sink_input_origins,
        })
    }

    async fn prepare_a2dp_profile(
        &self,
        mac: &str,
        cancellation: &RouteCancellation,
    ) -> Result<PreparedProfile, RoutePreparationError> {
        let mut card_name = None;
        for _ in 0..CARD_READY_ATTEMPTS {
            if let Err(error) = cancellation.check() {
                return Err(RoutePreparationError {
                    error,
                    original_profile: None,
                });
            }
            let owned_mac = mac.to_string();
            card_name = bounded_blocking("find Bluetooth audio card", move || {
                get_card_name_by_mac_sync(&owned_mac)
            })
            .await
            .map_err(|error| RoutePreparationError {
                error: error.into(),
                original_profile: None,
            })?;
            if card_name.is_some() {
                break;
            }
            cancellation
                .sleep(READINESS_POLL_INTERVAL)
                .await
                .map_err(|error| RoutePreparationError {
                    error,
                    original_profile: None,
                })?;
        }
        if card_name.is_none() {
            return Err(RoutePreparationError {
                error: AudioRouteError::NoAudioCard,
                original_profile: None,
            });
        }

        let profile_mac = mac.to_string();
        let original = bounded_blocking("capture Bluetooth audio profile", move || {
            get_card_active_profile_by_mac_sync(&profile_mac)
        })
        .await
        .map_err(|error| RoutePreparationError {
            error: error.into(),
            original_profile: None,
        })?
        .ok_or(RoutePreparationError {
            error: AudioRouteError::ProfileSnapshotUnavailable,
            original_profile: None,
        })?;

        let mut profiles = Vec::with_capacity(2);
        if is_a2dp_profile(&original) {
            profiles.push(original.clone());
        }
        if !profiles.iter().any(|profile| profile == "a2dp-sink") {
            profiles.push("a2dp-sink".to_string());
        }

        let mut failed_profiles = Vec::new();
        for profile in profiles {
            cancellation
                .check()
                .map_err(|error| RoutePreparationError {
                    error,
                    original_profile: Some(original.clone()),
                })?;
            let activated = if profile == original {
                true
            } else {
                let owned_mac = mac.to_string();
                let owned_profile = profile.clone();
                bounded_blocking("activate A2DP profile", move || {
                    set_card_profile_for_mac_sync(&owned_mac, &owned_profile)
                })
                .await
                .map_err(|error| RoutePreparationError {
                    error: error.into(),
                    original_profile: Some(original.clone()),
                })?
            };
            cancellation
                .check()
                .map_err(|error| RoutePreparationError {
                    error,
                    original_profile: Some(original.clone()),
                })?;
            if !activated {
                failed_profiles.push(profile);
                continue;
            }
            if self
                .wait_for_sink_after_profile_activation(mac, cancellation)
                .await
                .map_err(|error| RoutePreparationError {
                    error,
                    original_profile: Some(original.clone()),
                })?
                .is_some()
            {
                return Ok(PreparedProfile {
                    active: profile,
                    original,
                });
            }
        }

        Err(RoutePreparationError {
            error: if failed_profiles.is_empty() {
                AudioRouteError::SinkUnavailable
            } else {
                AudioRouteError::ProfileActivationFailed(failed_profiles.join(", "))
            },
            original_profile: Some(original),
        })
    }

    async fn wait_for_sink_after_profile_activation(
        &self,
        mac: &str,
        cancellation: &RouteCancellation,
    ) -> Result<Option<String>, AudioRouteError> {
        for _ in 0..SINK_READY_ATTEMPTS {
            cancellation.check()?;
            if let Some(sink) = get_sink_name_by_mac(mac).await {
                return Ok(Some(sink));
            }
            cancellation.sleep(READINESS_POLL_INTERVAL).await?;
        }
        Ok(None)
    }

    async fn capture_route_snapshot(
        &self,
        cancellation: &RouteCancellation,
    ) -> Result<RouteMutationSnapshot, AudioRouteError> {
        cancellation.check()?;
        let default_sink = bounded_blocking("read default sink", get_default_sink_sync)
            .await?
            .ok_or(AudioRouteError::DefaultSinkUnavailable)?;
        cancellation.check()?;
        let input_routes = bounded_blocking("capture application audio routes", || {
            get_sink_input_routes_sync()
        })
        .await?
        .ok_or(AudioRouteError::SinkInputSnapshotUnavailable)?;
        cancellation.check()?;
        Ok(RouteMutationSnapshot {
            default_sink,
            input_routes,
        })
    }

    async fn switch_default_and_inputs(
        &self,
        sink: &str,
        transaction: &mut RouteMutationTransaction,
        cancellation: &RouteCancellation,
    ) -> Result<(), AudioRouteError> {
        let current_inputs = bounded_blocking("refresh application audio routes", || {
            get_sink_input_routes_sync()
        })
        .await?
        .ok_or(AudioRouteError::SinkInputSnapshotUnavailable)?;
        transaction.snapshot =
            extend_route_snapshot_for_current_inputs(&transaction.snapshot, &current_inputs, sink);

        // A profile activation can make PulseAudio's switch-on-connect policy
        // move streams before our explicit routing pass. Once observed at this
        // operation's target, those values are safe rollback compare-points.
        for route in current_inputs
            .iter()
            .filter(|route| route.sink_name == sink)
        {
            transaction.ownership.confirm_input_route(route.index, sink);
        }

        let mut switched = false;
        for _ in 0..DEFAULT_SINK_ATTEMPTS {
            if let Err(operation) = cancellation.check() {
                let rollback = self.restore_route_snapshot(transaction).await;
                return Err(combine_rollback(operation, rollback));
            }
            let owned_sink = sink.to_string();
            let switch_result = bounded_blocking("set and confirm default sink", move || {
                set_default_sink_sync(&owned_sink)
            })
            .await;
            match switch_result {
                Ok(true) => {
                    transaction.ownership.confirm_default_sink(sink);
                    switched = true;
                    break;
                }
                Ok(false) => {}
                Err(error) => {
                    let rollback = self.restore_route_snapshot(transaction).await;
                    return Err(combine_rollback(error.into(), rollback));
                }
            }
            if let Err(operation) = cancellation.sleep(READINESS_POLL_INTERVAL).await {
                let rollback = self.restore_route_snapshot(transaction).await;
                return Err(combine_rollback(operation, rollback));
            }
        }
        if !switched {
            let operation = AudioRouteError::DefaultSinkSwitchFailed;
            let rollback = self.restore_route_snapshot(transaction).await;
            return Err(combine_rollback(operation, rollback));
        }
        if let Err(operation) = cancellation.check() {
            let rollback = self.restore_route_snapshot(transaction).await;
            return Err(combine_rollback(operation, rollback));
        }

        for route in current_inputs
            .iter()
            .filter(|route| route.sink_name != sink)
        {
            let index = route.index;
            let owned_sink = sink.to_string();
            let moved = bounded_blocking("move application audio stream", move || {
                move_sink_input_sync(index, &owned_sink)
            })
            .await;
            let operation = match moved {
                Ok(true) => {
                    transaction.ownership.confirm_input_route(index, sink);
                    if let Err(error) = cancellation.check() {
                        error
                    } else {
                        continue;
                    }
                }
                Ok(false) => AudioRouteError::SinkInputSwitchFailed { index },
                Err(error) => error.into(),
            };
            let rollback = self.restore_route_snapshot(transaction).await;
            return Err(combine_rollback(operation, rollback));
        }
        if let Err(operation) = cancellation.check() {
            let rollback = self.restore_route_snapshot(transaction).await;
            return Err(combine_rollback(operation, rollback));
        }
        Ok(())
    }

    async fn restore_route_snapshot(&self, transaction: &RouteMutationTransaction) -> Vec<String> {
        if transaction.ownership.is_empty() {
            return Vec::new();
        }

        let mut failures = Vec::new();
        for route in &transaction.snapshot.input_routes {
            let Some(owned_sink) = transaction.ownership.input_routes.get(&route.index) else {
                continue;
            };
            let index = route.index;
            let previous_sink = route.sink_name.clone();
            let owned_sink = owned_sink.clone();
            match bounded_blocking(
                "conditionally restore application audio stream",
                move || {
                    let current_routes = get_sink_input_routes_sync()?;
                    let current_sink = current_routes
                        .iter()
                        .find(|route| route.index == index)
                        .map(|route| route.sink_name.as_str());
                    let decision = owned_value_restore_decision(
                        current_sink,
                        &previous_sink,
                        Some(&owned_sink),
                    );
                    Some(
                        decision != OwnedValueRestoreDecision::Restore
                            || move_sink_input_sync(index, &previous_sink),
                    )
                },
            )
            .await
            {
                Ok(Some(true)) => {}
                Ok(Some(false)) => {
                    failures.push(format!("could not restore stream {}", route.index));
                }
                Ok(None) => {
                    failures.push("could not inspect application audio streams".to_string());
                }
                Err(error) => failures.push(error.to_string()),
            }
        }

        if let Some(owned_sink) = &transaction.ownership.default_sink {
            let previous_sink = transaction.snapshot.default_sink.clone();
            let owned_sink = owned_sink.clone();
            match bounded_blocking("conditionally restore default sink", move || {
                let current_sink = get_default_sink_sync()?;
                let decision = owned_value_restore_decision(
                    Some(&current_sink),
                    &previous_sink,
                    Some(&owned_sink),
                );
                Some(
                    decision != OwnedValueRestoreDecision::Restore
                        || set_default_sink_sync(&previous_sink),
                )
            })
            .await
            {
                Ok(Some(true)) => {}
                Ok(Some(false)) => {
                    failures.push("could not restore the prior default sink".to_string());
                }
                Ok(None) => failures.push("could not inspect the default sink".to_string()),
                Err(error) => failures.push(error.to_string()),
            }
        }
        failures
    }

    async fn restore_profile(&self, mac: &str, profile: &str) -> bool {
        let mac = mac.to_string();
        let profile = profile.to_string();
        bounded_blocking("restore Bluetooth audio profile", move || {
            set_card_profile_for_mac_sync(&mac, &profile)
        })
        .await
        .unwrap_or(false)
    }

    async fn rollback_profile_error(
        &self,
        mac: &str,
        profile: &str,
        operation: AudioRouteError,
    ) -> AudioRouteError {
        let rollback = (!self.restore_profile(mac, profile).await)
            .then(|| format!("could not restore profile {profile}"))
            .into_iter()
            .collect();
        combine_rollback(operation, rollback)
    }

    pub async fn deactivate_a2dp_profile(&self) -> Result<(), AudioRouteError> {
        {
            let mut state = self.state.lock().await;
            state.ear_debounce_generation = state.ear_debounce_generation.wrapping_add(1);
            state.pending_in_ear_data = None;
        }
        let volume_restored = self.restore_conversational_awareness_volume().await;
        let mac = self.state.lock().await.connected_device_mac.clone();
        let Some(attempt) = self.route_coordinator.begin_deactivation(&mac) else {
            if volume_restored {
                debug!("Ignoring route deactivation from a device that is not the active owner");
                return Ok(());
            }
            return Err(AudioRouteError::DeactivationFailed(
                "conversational-awareness volume was not restored".to_string(),
            ));
        };
        let cancellation = RouteCancellation::new(&attempt, None);
        let result = async {
            let _guard = self.acquire_route_gate(&cancellation).await?;
            cancellation.check()?;
            self.deactivate_route_inner(&mac, &cancellation).await
        }
        .await;
        self.route_coordinator
            .finish(&attempt, result.is_ok(), None);
        result?;
        if volume_restored {
            Ok(())
        } else {
            Err(AudioRouteError::DeactivationFailed(
                "route was released, but conversational-awareness volume was not restored"
                    .to_string(),
            ))
        }
    }

    async fn deactivate_route_inner(
        &self,
        mac: &str,
        cancellation: &RouteCancellation,
    ) -> Result<(), AudioRouteError> {
        let Some(active) = self.route_coordinator.active_route() else {
            return Ok(());
        };
        if active.owner_mac != mac {
            return Ok(());
        }

        let current_default = bounded_blocking(
            "read default sink before deactivation",
            get_default_sink_sync,
        )
        .await?
        .ok_or(AudioRouteError::DefaultSinkUnavailable)?;
        let current_inputs = bounded_blocking("capture application audio routes", || {
            get_sink_input_routes_sync()
        })
        .await?
        .ok_or(AudioRouteError::SinkInputSnapshotUnavailable)?;
        let mut before = RouteMutationTransaction::new(RouteMutationSnapshot {
            default_sink: current_default.clone(),
            input_routes: current_inputs.clone(),
        });
        let desired = deactivation_target_snapshot(&active, &current_default, &current_inputs);

        for route in desired.input_routes.iter().filter(|desired| {
            current_inputs.iter().any(|current| {
                current.index == desired.index && current.sink_name != desired.sink_name
            })
        }) {
            if let Err(operation) = cancellation.check() {
                let rollback = self.restore_route_snapshot(&before).await;
                return Err(combine_rollback(operation, rollback));
            }
            let index = route.index;
            let sink = route.sink_name.clone();
            let restored = bounded_blocking("restore application audio stream", move || {
                move_sink_input_sync(index, &sink)
            })
            .await?;
            if !restored {
                let operation = AudioRouteError::SinkInputSwitchFailed { index };
                let rollback = self.restore_route_snapshot(&before).await;
                return Err(combine_rollback(operation, rollback));
            }
            before
                .ownership
                .confirm_input_route(index, &route.sink_name);
        }

        if desired.default_sink != current_default {
            let sink = desired.default_sink.clone();
            let restored =
                bounded_blocking("restore and confirm previous default sink", move || {
                    set_default_sink_sync(&sink)
                })
                .await?;
            if !restored {
                let operation = AudioRouteError::PreviousSinkRestoreFailed;
                let rollback = self.restore_route_snapshot(&before).await;
                return Err(combine_rollback(operation, rollback));
            }
            before.ownership.confirm_default_sink(&desired.default_sink);
        }
        if let Err(operation) = cancellation.check() {
            let rollback = self.restore_route_snapshot(&before).await;
            return Err(combine_rollback(operation, rollback));
        }

        if !self
            .restore_profile(&active.owner_mac, &active.original_profile)
            .await
        {
            let operation = AudioRouteError::ProfileRestoreFailed {
                profile: active.original_profile.clone(),
            };
            let mut rollback = Vec::new();
            if !self
                .restore_profile(&active.owner_mac, &active.active_profile)
                .await
            {
                rollback.push(format!(
                    "could not reassert active profile {}",
                    active.active_profile
                ));
            }
            rollback.extend(self.restore_route_snapshot(&before).await);
            return Err(combine_rollback(operation, rollback));
        }
        let desired = RouteMutationTransaction {
            snapshot: desired,
            ownership: before.ownership.clone(),
        };
        let final_restore = self.restore_route_snapshot(&desired).await;
        if !final_restore.is_empty() {
            let operation = AudioRouteError::DeactivationFailed(
                "the restored profile changed the intended desktop route".to_string(),
            );
            let mut rollback = final_restore;
            if !self
                .restore_profile(&active.owner_mac, &active.active_profile)
                .await
            {
                rollback.push(format!(
                    "could not reassert active profile {}",
                    active.active_profile
                ));
            }
            rollback.extend(self.restore_route_snapshot(&before).await);
            return Err(combine_rollback(operation, rollback));
        }
        info!(
            "A2DP route was deactivated and the previous default, streams, profile, and volume were restored"
        );
        Ok(())
    }
}

fn combine_rollback(operation: AudioRouteError, failures: Vec<String>) -> AudioRouteError {
    if failures.is_empty() {
        operation
    } else {
        AudioRouteError::RollbackFailed {
            operation: operation.to_string(),
            rollback: failures.join("; "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(owner: &str, sink: &str, original: &str) -> ActiveAudioRoute {
        ActiveAudioRoute {
            owner_mac: owner.to_string(),
            sink_name: sink.to_string(),
            active_profile: "a2dp-sink".to_string(),
            original_default_sink: original.to_string(),
            original_profile: "off".to_string(),
            sink_input_origins: vec![SinkInputOrigin {
                index: 7,
                sink_name: original.to_string(),
            }],
        }
    }

    #[test]
    fn cancellation_combines_internal_and_external_sources() {
        let coordinator = super::super::AudioRouteCoordinator::new();
        let external = CancellationToken::new();
        let attempt = coordinator.begin_activation("AA:BB:CC:DD:EE:FF");
        let cancellation = RouteCancellation::new(&attempt, Some(&external));
        assert!(cancellation.terminal_error().is_none());
        external.cancel();
        assert!(matches!(
            cancellation.terminal_error(),
            Some(AudioRouteError::Cancelled)
        ));
    }

    #[test]
    fn route_errors_never_format_as_success() {
        let error = AudioRouteError::RollbackFailed {
            operation: "default sink switch failed".into(),
            rollback: "previous sink unavailable".into(),
        };
        let message = error.to_string();
        assert!(message.contains("default sink switch failed"));
        assert!(message.contains("previous sink unavailable"));
    }

    #[test]
    fn restore_plan_respects_a_newer_user_selected_sink() {
        assert_eq!(
            default_sink_restore_decision(
                Some("bluez_output.AA_BB_CC_DD_EE_FF.1"),
                "alsa_output.speakers",
                "bluez_output.AA_BB_CC_DD_EE_FF.1"
            ),
            DefaultSinkRestoreDecision::Restore
        );
        assert_eq!(
            default_sink_restore_decision(
                Some("alsa_output.speakers"),
                "alsa_output.speakers",
                "bluez_output.AA_BB_CC_DD_EE_FF.1"
            ),
            DefaultSinkRestoreDecision::AlreadyRestored
        );
        assert_eq!(
            default_sink_restore_decision(
                Some("alsa_output.user_selected_hdmi"),
                "alsa_output.speakers",
                "bluez_output.AA_BB_CC_DD_EE_FF.1"
            ),
            DefaultSinkRestoreDecision::Superseded
        );
        assert_eq!(
            default_sink_restore_decision(
                Some("bluez_output.AA_BB_CC_DD_EE_FF.headset"),
                "alsa_output.speakers",
                "bluez_output.AA_BB_CC_DD_EE_FF.1"
            ),
            DefaultSinkRestoreDecision::Superseded,
            "a user-selected sink on the same device is not app-owned"
        );
    }

    #[test]
    fn rollback_does_not_overwrite_a_concurrent_default_sink_change() {
        let previous = "alsa_output.speakers";
        let app_target = "bluez_output.AA_BB_CC_DD_EE_FF.1";

        assert_eq!(
            owned_value_restore_decision(Some(app_target), previous, Some(app_target)),
            OwnedValueRestoreDecision::Restore,
            "the transaction may roll back the default while it still owns it"
        );
        assert_eq!(
            owned_value_restore_decision(
                Some("alsa_output.user_selected_hdmi"),
                previous,
                Some(app_target)
            ),
            OwnedValueRestoreDecision::Superseded,
            "a concurrent user-selected default must win"
        );
    }

    #[test]
    fn rollback_does_not_overwrite_a_concurrent_stream_route_change() {
        let previous = "alsa_output.speakers";
        let app_target = "bluez_output.AA_BB_CC_DD_EE_FF.1";

        assert_eq!(
            owned_value_restore_decision(Some(app_target), previous, Some(app_target)),
            OwnedValueRestoreDecision::Restore,
            "the transaction may restore a stream that still follows its target"
        );
        assert_eq!(
            owned_value_restore_decision(
                Some("alsa_output.user_selected_usb"),
                previous,
                Some(app_target)
            ),
            OwnedValueRestoreDecision::Superseded,
            "a stream moved by the user during rollback must remain untouched"
        );
        assert_eq!(
            owned_value_restore_decision(Some(app_target), previous, None),
            OwnedValueRestoreDecision::Superseded,
            "an unconfirmed stream target is never safe to overwrite"
        );
    }

    #[test]
    fn handoff_keeps_first_origins_and_uses_baseline_for_new_streams() {
        let active_a = route(
            "AA:AA:AA:AA:AA:AA",
            "bluez_output.AA",
            "alsa_output.speakers",
        );
        let origins = merge_input_origins(
            Some(&active_a),
            &[
                SinkInputRoute {
                    index: 7,
                    sink_name: "bluez_output.AA".to_string(),
                },
                SinkInputRoute {
                    index: 8,
                    sink_name: "bluez_output.AA".to_string(),
                },
                SinkInputRoute {
                    index: 9,
                    sink_name: "alsa_output.hdmi".to_string(),
                },
            ],
            "alsa_output.speakers",
        );
        assert_eq!(
            origins,
            [
                SinkInputOrigin {
                    index: 7,
                    sink_name: "alsa_output.speakers".to_string(),
                },
                SinkInputOrigin {
                    index: 8,
                    sink_name: "alsa_output.speakers".to_string(),
                },
                SinkInputOrigin {
                    index: 9,
                    sink_name: "alsa_output.hdmi".to_string(),
                }
            ]
        );
    }

    #[test]
    fn pre_profile_snapshot_survives_server_side_auto_switching() {
        let before_profile = RouteMutationSnapshot {
            default_sink: "alsa_output.speakers".to_string(),
            input_routes: vec![SinkInputRoute {
                index: 7,
                sink_name: "alsa_output.hdmi".to_string(),
            }],
        };
        let extended = extend_route_snapshot_for_current_inputs(
            &before_profile,
            &[
                SinkInputRoute {
                    index: 7,
                    sink_name: "bluez_output.AA".to_string(),
                },
                SinkInputRoute {
                    index: 8,
                    sink_name: "bluez_output.AA".to_string(),
                },
            ],
            "bluez_output.AA",
        );
        assert_eq!(extended.default_sink, "alsa_output.speakers");
        assert_eq!(
            extended.input_routes,
            [
                SinkInputRoute {
                    index: 7,
                    sink_name: "alsa_output.hdmi".to_string(),
                },
                SinkInputRoute {
                    index: 8,
                    sink_name: "alsa_output.speakers".to_string(),
                }
            ]
        );
    }

    #[test]
    fn deactivation_restores_only_streams_still_on_the_owned_sink() {
        let active = route(
            "BB:BB:BB:BB:BB:BB",
            "bluez_output.BB",
            "alsa_output.speakers",
        );
        let plan = input_restore_plan(
            &active,
            &[
                SinkInputRoute {
                    index: 7,
                    sink_name: "bluez_output.BB".to_string(),
                },
                SinkInputRoute {
                    index: 8,
                    sink_name: "bluez_output.BB".to_string(),
                },
                SinkInputRoute {
                    index: 9,
                    sink_name: "alsa_output.user_selected_hdmi".to_string(),
                },
            ],
        );
        assert_eq!(
            plan,
            [
                SinkInputRoute {
                    index: 7,
                    sink_name: "alsa_output.speakers".to_string(),
                },
                SinkInputRoute {
                    index: 8,
                    sink_name: "alsa_output.speakers".to_string(),
                }
            ]
        );
    }

    #[test]
    fn deactivation_target_is_complete_and_preserves_newer_user_routes() {
        let active = route(
            "BB:BB:BB:BB:BB:BB",
            "bluez_output.BB_BB_BB_BB_BB_BB.1",
            "alsa_output.speakers",
        );
        let current = [
            SinkInputRoute {
                index: 7,
                sink_name: active.sink_name.clone(),
            },
            SinkInputRoute {
                index: 8,
                sink_name: active.sink_name.clone(),
            },
            SinkInputRoute {
                index: 9,
                sink_name: "alsa_output.user_selected_hdmi".to_string(),
            },
        ];
        let desired = deactivation_target_snapshot(&active, active.sink_name.as_str(), &current);
        assert_eq!(desired.default_sink, "alsa_output.speakers");
        assert_eq!(
            desired.input_routes,
            [
                SinkInputRoute {
                    index: 7,
                    sink_name: "alsa_output.speakers".to_string(),
                },
                SinkInputRoute {
                    index: 8,
                    sink_name: "alsa_output.speakers".to_string(),
                },
                SinkInputRoute {
                    index: 9,
                    sink_name: "alsa_output.user_selected_hdmi".to_string(),
                }
            ]
        );

        let superseded =
            deactivation_target_snapshot(&active, "alsa_output.user_selected_hdmi", &current);
        assert_eq!(superseded.default_sink, "alsa_output.user_selected_hdmi");
    }

    #[test]
    fn a2dp_profile_detection_does_not_treat_headset_mode_as_high_quality_audio() {
        assert!(is_a2dp_profile("a2dp-sink"));
        assert!(is_a2dp_profile("a2dp-sink-sbc_xq"));
        assert!(!is_a2dp_profile("headset-head-unit"));
        assert!(!is_a2dp_profile("off"));
    }

    #[test]
    fn ownership_loss_requires_a_confirmed_edge_and_route_owner() {
        let mac = "AA:BB:CC:DD:EE:FF";
        assert!(should_release_after_ownership_change(
            true,
            false,
            Some(mac),
            mac
        ));
        assert!(!should_release_after_ownership_change(
            false,
            false,
            Some(mac),
            mac
        ));
        assert!(!should_release_after_ownership_change(
            true,
            true,
            Some(mac),
            mac
        ));
        assert!(!should_release_after_ownership_change(
            true,
            false,
            Some("11:22:33:44:55:66"),
            mac
        ));
    }
}
