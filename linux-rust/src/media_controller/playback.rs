use crate::bluetooth::aacp::EarDetectionStatus;
use crate::utils::log_device_label;
use dbus::blocking::Connection;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use log::{debug, error, info, warn};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::{MediaController, bounded_blocking};

const DBUS_CALL_TIMEOUT: Duration = Duration::from_millis(750);
const MPRIS_STATUS_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_MPRIS_CANDIDATES: usize = 4;
const MAX_MPRIS_INSPECTIONS: usize = 16;

#[derive(Clone, Copy, Debug)]
enum TrackDirection {
    Next,
    Previous,
}

impl TrackDirection {
    fn method(self) -> &'static str {
        match self {
            Self::Next => "Next",
            Self::Previous => "Previous",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MprisCandidate {
    service: String,
    playback_status: String,
}

#[derive(Clone)]
struct PlaybackSession {
    registration_id: u64,
    device_mac: String,
    controller: MediaController,
    aacp_manager: crate::bluetooth::aacp::AACPManager,
    cancellation: CancellationToken,
}

struct GlobalPlaybackRuntime {
    next_registration_id: u64,
    sessions: HashMap<String, PlaybackSession>,
    monitor_cancellation: Option<CancellationToken>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PlaybackCandidate {
    device_mac: String,
    registration_id: u64,
    in_ear: bool,
    locally_owned: bool,
    takeover_paused: bool,
}

fn global_playback_runtime() -> Arc<AsyncMutex<GlobalPlaybackRuntime>> {
    static RUNTIME: OnceLock<Arc<AsyncMutex<GlobalPlaybackRuntime>>> = OnceLock::new();
    Arc::clone(RUNTIME.get_or_init(|| {
        Arc::new(AsyncMutex::new(GlobalPlaybackRuntime {
            next_registration_id: 0,
            sessions: HashMap::new(),
            monitor_cancellation: None,
        }))
    }))
}

fn elected_playback_candidate(
    candidates: &[PlaybackCandidate],
    active_route_owner: Option<&str>,
) -> Option<String> {
    candidates
        .iter()
        .filter(|candidate| candidate.in_ear && !candidate.takeover_paused)
        .max_by_key(|candidate| {
            (
                active_route_owner == Some(candidate.device_mac.as_str()),
                candidate.locally_owned,
                candidate.registration_id,
            )
        })
        .map(|candidate| candidate.device_mac.clone())
}

fn ordered_track_targets(mut candidates: Vec<MprisCandidate>) -> Vec<String> {
    candidates.retain(|candidate| {
        candidate.service.starts_with("org.mpris.MediaPlayer2.")
            && !MediaController::is_kdeconnect_service(&candidate.service)
            && matches!(candidate.playback_status.as_str(), "Playing" | "Paused")
    });
    candidates.sort_by(|left, right| {
        let rank = |status: &str| if status == "Playing" { 0 } else { 1 };
        rank(&left.playback_status)
            .cmp(&rank(&right.playback_status))
            .then_with(|| left.service.cmp(&right.service))
    });
    candidates
        .into_iter()
        .take(MAX_MPRIS_CANDIDATES)
        .map(|candidate| candidate.service)
        .collect()
}

#[derive(Debug)]
pub enum TrackControlError {
    SessionBus(String),
    PlayerEnumeration(String),
    NoEligiblePlayer,
    CommandRejected {
        command: &'static str,
        attempted_services: Vec<String>,
    },
    Worker(String),
}

impl std::fmt::Display for TrackControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionBus(error) => write!(f, "could not connect to the session bus: {error}"),
            Self::PlayerEnumeration(error) => {
                write!(f, "could not enumerate MPRIS players: {error}")
            }
            Self::NoEligiblePlayer => f.write_str("no playing or paused MPRIS player is available"),
            Self::CommandRejected {
                command,
                attempted_services,
            } => write!(
                f,
                "every MPRIS player rejected {command} (attempted {})",
                attempted_services.join(", ")
            ),
            Self::Worker(error) => write!(f, "media-control worker failed: {error}"),
        }
    }
}

impl std::error::Error for TrackControlError {}

impl MediaController {
    pub async fn next_track(&self) -> Result<String, TrackControlError> {
        self.change_track(TrackDirection::Next).await
    }

    pub async fn previous_track(&self) -> Result<String, TrackControlError> {
        self.change_track(TrackDirection::Previous).await
    }

    async fn change_track(&self, direction: TrackDirection) -> Result<String, TrackControlError> {
        bounded_blocking("send MPRIS track command", move || {
            Self::change_track_sync(direction)
        })
        .await
        .map_err(|error| TrackControlError::Worker(error.to_string()))?
    }

    fn change_track_sync(direction: TrackDirection) -> Result<String, TrackControlError> {
        let connection = Connection::new_session()
            .map_err(|error| TrackControlError::SessionBus(error.to_string()))?;
        let bus = connection.with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            DBUS_CALL_TIMEOUT,
        );
        let (mut names,): (Vec<String>,) = bus
            .method_call("org.freedesktop.DBus", "ListNames", ())
            .map_err(|error: dbus::Error| {
                TrackControlError::PlayerEnumeration(error.to_string())
            })?;
        names.sort();

        let candidates = names
            .into_iter()
            .filter(|service| {
                service.starts_with("org.mpris.MediaPlayer2.")
                    && !Self::is_kdeconnect_service(service)
            })
            // Inspect a bounded window, but do not spend the candidate budget
            // on stopped or broken players. With 200 ms status reads and four
            // 750 ms commands this remains below the outer worker deadline.
            .take(MAX_MPRIS_INSPECTIONS)
            .filter_map(|service| {
                let proxy = connection.with_proxy(
                    &service,
                    "/org/mpris/MediaPlayer2",
                    MPRIS_STATUS_TIMEOUT,
                );
                proxy
                    .get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
                    .ok()
                    .map(|playback_status| MprisCandidate {
                        service,
                        playback_status,
                    })
            })
            .collect();
        let targets = ordered_track_targets(candidates);
        if targets.is_empty() {
            return Err(TrackControlError::NoEligiblePlayer);
        }

        for service in &targets {
            let proxy =
                connection.with_proxy(service, "/org/mpris/MediaPlayer2", DBUS_CALL_TIMEOUT);
            if proxy
                .method_call::<(), _, &str, &str>(
                    "org.mpris.MediaPlayer2.Player",
                    direction.method(),
                    (),
                )
                .is_ok()
            {
                info!("Sent MPRIS {} to {service}", direction.method());
                return Ok(service.clone());
            }
        }
        Err(TrackControlError::CommandRejected {
            command: direction.method(),
            attempted_services: targets,
        })
    }

    /// Registers this device with the single process-wide MPRIS monitor.
    /// A local Play edge elects exactly one eligible AirPods session, preventing
    /// two connected pairs from racing independent ownership requests.
    pub async fn start_playback_listener(
        &self,
        aacp_manager: crate::bluetooth::aacp::AACPManager,
        token: CancellationToken,
    ) {
        let device_mac = self.state.lock().await.connected_device_mac.clone();
        let runtime = global_playback_runtime();
        let (registration_id, monitor_to_start) = {
            let mut runtime_guard = runtime.lock().await;
            runtime_guard.next_registration_id = runtime_guard.next_registration_id.wrapping_add(1);
            let registration_id = runtime_guard.next_registration_id;
            runtime_guard.sessions.insert(
                device_mac.clone(),
                PlaybackSession {
                    registration_id,
                    device_mac: device_mac.clone(),
                    controller: self.clone(),
                    aacp_manager,
                    cancellation: token.clone(),
                },
            );
            let monitor_to_start = if runtime_guard.monitor_cancellation.is_none() {
                let cancellation = CancellationToken::new();
                runtime_guard.monitor_cancellation = Some(cancellation.clone());
                Some(cancellation)
            } else {
                None
            };
            (registration_id, monitor_to_start)
        };

        if let Some(monitor_cancellation) = monitor_to_start {
            let runtime = Arc::clone(&runtime);
            tokio::spawn(async move {
                Self::playback_listener_loop(runtime, monitor_cancellation).await;
                info!("Global playback listener stopped");
            });
        }

        tokio::spawn(async move {
            token.cancelled().await;
            let monitor_to_cancel = {
                let mut runtime_guard = runtime.lock().await;
                if runtime_guard
                    .sessions
                    .get(&device_mac)
                    .is_some_and(|session| session.registration_id == registration_id)
                {
                    runtime_guard.sessions.remove(&device_mac);
                }
                if runtime_guard.sessions.is_empty() {
                    runtime_guard.monitor_cancellation.take()
                } else {
                    None
                }
            };
            if let Some(monitor_cancellation) = monitor_to_cancel {
                monitor_cancellation.cancel();
            }
        });
    }

    async fn playback_listener_loop(
        runtime: Arc<AsyncMutex<GlobalPlaybackRuntime>>,
        monitor_cancellation: CancellationToken,
    ) {
        info!("Starting process-wide playback listener loop");
        while !monitor_cancellation.is_cancelled() {
            // Playback edges are level-triggered for our purposes. Capacity one
            // coalesces a signal storm while a takeover is already being handled.
            let (playback_started_tx, mut playback_started_rx) = tokio::sync::mpsc::channel(1);
            let monitor_token = monitor_cancellation.child_token();
            let monitor_loop_token = monitor_token.clone();
            let monitor = tokio::task::spawn_blocking(move || {
                Self::playback_signal_loop(playback_started_tx, monitor_loop_token);
            });

            loop {
                tokio::select! {
                    () = monitor_cancellation.cancelled() => {
                        info!("Playback listener cancelled");
                        break;
                    }
                    event = playback_started_rx.recv() => {
                        if event.is_none() || monitor_cancellation.is_cancelled() {
                            break;
                        }
                        if let Some(session) = Self::select_playback_session(&runtime).await {
                            session
                                .controller
                                .handle_playback_started(
                                    &session.aacp_manager,
                                    &session.cancellation,
                                )
                                .await;
                        } else {
                            info!("Local playback started, but no eligible in-ear AirPods session was elected");
                        }
                    }
                }
            }
            monitor_token.cancel();
            if tokio::time::timeout(Duration::from_secs(2), monitor)
                .await
                .is_err()
            {
                error!("Playback DBus monitor did not stop before its deadline");
            }
            if monitor_cancellation.is_cancelled() {
                break;
            }
            warn!("Playback DBus monitor stopped unexpectedly; restarting in two seconds");
            tokio::select! {
                () = monitor_cancellation.cancelled() => break,
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }

    async fn select_playback_session(
        runtime: &Arc<AsyncMutex<GlobalPlaybackRuntime>>,
    ) -> Option<PlaybackSession> {
        let sessions = runtime
            .lock()
            .await
            .sessions
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let active_route_owner = sessions.first().and_then(|session| {
            session
                .controller
                .route_coordinator
                .active_route()
                .map(|route| route.owner_mac)
        });
        let mut candidates = Vec::with_capacity(sessions.len());
        for session in &sessions {
            if session.cancellation.is_cancelled() {
                continue;
            }
            let takeover_paused = session.controller.takeover_is_paused().await;
            let local_mac = session.controller.local_mac().await;
            let aacp_state = session.aacp_manager.state.lock().await;
            candidates.push(PlaybackCandidate {
                device_mac: session.device_mac.clone(),
                registration_id: session.registration_id,
                in_ear: aacp_state
                    .ear_detection_status
                    .contains(&EarDetectionStatus::InEar),
                locally_owned: aacp_state
                    .audio_source
                    .as_ref()
                    .is_some_and(|source| source.mac.eq_ignore_ascii_case(&local_mac)),
                takeover_paused,
            });
        }
        let elected = elected_playback_candidate(&candidates, active_route_owner.as_deref())?;
        sessions
            .into_iter()
            .find(|session| session.device_mac == elected && !session.cancellation.is_cancelled())
    }

    fn playback_signal_loop(
        playback_started_tx: tokio::sync::mpsc::Sender<()>,
        token: CancellationToken,
    ) {
        let conn = match Connection::new_session() {
            Ok(conn) => conn,
            Err(err) => {
                error!("Failed to connect to session bus for playback listener: {err}");
                return;
            }
        };

        let was_playing = Arc::new(StdMutex::new(Self::check_if_playing()));
        let reconcile_tx = playback_started_tx.clone();
        let properties_tx = playback_started_tx.clone();
        let properties_was_playing = Arc::clone(&was_playing);
        let properties_rule = dbus::message::MatchRule::new_signal(
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        );
        if let Err(err) = conn.add_match(properties_rule, move |_: (), _, msg| {
            if msg
                .path()
                .is_some_and(|path| path == "/org/mpris/MediaPlayer2")
            {
                Self::emit_playback_started_if_transition(&properties_tx, &properties_was_playing);
            }
            true
        }) {
            error!("Failed to subscribe to MPRIS PropertiesChanged: {err}");
            return;
        }

        let names_tx = playback_started_tx;
        let names_was_playing = Arc::clone(&was_playing);
        let names_rule =
            dbus::message::MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged");
        if let Err(err) = conn.add_match(names_rule, move |_: (), _, msg| {
            if let Ok((name, _, _)) = msg.read3::<String, String, String>()
                && name.starts_with("org.mpris.MediaPlayer2.")
            {
                Self::emit_playback_started_if_transition(&names_tx, &names_was_playing);
            }
            true
        }) {
            error!("Failed to subscribe to DBus NameOwnerChanged: {err}");
            return;
        }

        // Close the startup gap between the initial level sample and match
        // installation. A player may have entered Playing before either
        // subscription became active, so reconcile once before processing.
        Self::emit_playback_started_if_transition(&reconcile_tx, &was_playing);

        while !token.is_cancelled() {
            if let Err(err) = conn.process(Duration::from_millis(1000)) {
                error!("Playback DBus listener failed: {err}");
                break;
            }
        }
    }

    fn emit_playback_started_if_transition(
        tx: &tokio::sync::mpsc::Sender<()>,
        was_playing: &Arc<StdMutex<bool>>,
    ) {
        let is_playing = Self::check_if_playing();
        let Ok(mut previous) = was_playing.lock() else {
            return;
        };
        if !*previous && is_playing {
            let _ = tx.try_send(());
        }
        *previous = is_playing;
    }

    async fn handle_playback_started(
        &self,
        aacp_manager: &crate::bluetooth::aacp::AACPManager,
        token: &CancellationToken,
    ) {
        let local_mac = {
            let mut state = self.state.lock().await;
            state.is_playing = true;
            state.local_mac.clone()
        };

        if self.takeover_is_paused().await {
            info!("Media playback started, but automatic takeover is paused");
            return;
        }

        let (ear_detection_status, audio_source, remote_macs) = {
            let aacp_state = aacp_manager.state.lock().await;
            let remote_macs = aacp_state
                .connected_devices
                .iter()
                .filter(|d| !d.mac.eq_ignore_ascii_case(&local_mac))
                .map(|d| d.mac.clone())
                .collect::<Vec<_>>();
            (
                aacp_state.ear_detection_status.clone(),
                aacp_state.audio_source.clone(),
                remote_macs,
            )
        };

        if !ear_detection_status.contains(&EarDetectionStatus::InEar) {
            info!("Media playback started but buds not in ear, skipping takeover");
            return;
        }

        let already_owned_locally = audio_source
            .as_ref()
            .is_some_and(|source| source.mac.eq_ignore_ascii_case(&local_mac));
        if audio_source
            .as_ref()
            .is_some_and(|source| !source.mac.eq_ignore_ascii_case(&local_mac))
        {
            info!(
                "Media playback started locally while another source owns the AirPods; beginning confirmed handoff"
            );
        }

        {
            let mut state = self.state.lock().await;
            if state.takeover_in_progress {
                info!("Media playback takeover is already in progress, skipping duplicate event");
                return;
            }
            state.takeover_in_progress = true;
        }

        let ownership_target = audio_source
            .as_ref()
            .filter(|source| !source.mac.eq_ignore_ascii_case(&local_mac))
            .map(|source| source.mac.as_str())
            .or_else(|| remote_macs.first().map(String::as_str));
        let ownership_acquired = if already_owned_locally {
            false
        } else if let Some(target) = ownership_target {
            match aacp_manager
                .request_ownership_and_wait(target, &local_mac, Duration::from_secs(6), token)
                .await
            {
                Ok(()) => true,
                Err(error) => {
                    error!("AirPods ownership handoff was not confirmed: {error}");
                    self.finish_takeover_attempt().await;
                    return;
                }
            }
        } else {
            error!("Cannot confirm AirPods ownership because no current remote source is known");
            self.finish_takeover_attempt().await;
            return;
        };

        if let Err(err) = self.ensure_a2dp_route_until_cancelled(token).await {
            error!("Failed to activate A2DP route during playback takeover: {err}");
            if ownership_acquired && let Err(release_error) = aacp_manager.release_ownership().await
            {
                error!(
                    "Failed to release AirPods ownership after audio-route failure: {release_error}"
                );
            }
            self.finish_takeover_attempt().await;
            return;
        }
        if token.is_cancelled() {
            warn!("Playback takeover was cancelled after route activation; rolling back route");
            if let Err(error) = self.deactivate_a2dp_profile().await {
                error!("Cancelled playback takeover route could not be rolled back: {error}");
            }
            if ownership_acquired && let Err(error) = aacp_manager.release_ownership().await {
                error!("Cancelled playback takeover ownership could not be released: {error}");
            }
            self.finish_takeover_attempt().await;
            return;
        }

        let mut remote_failures = 0usize;
        for device_mac in &remote_macs {
            let device_label = log_device_label(device_mac);
            match tokio::time::timeout(
                Duration::from_secs(3),
                aacp_manager.send_media_information(&local_mac, device_mac, true),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    error!("Failed to send media information to {device_label}: {error}");
                    remote_failures += 1;
                }
                Err(_) => {
                    error!("Timed out sending media information to {device_label}");
                    remote_failures += 1;
                }
            }
            match tokio::time::timeout(
                Duration::from_secs(3),
                aacp_manager.send_smart_routing_show_ui(device_mac),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    error!("Failed to request smart-routing UI for {device_label}: {error}");
                    remote_failures += 1;
                }
                Err(_) => {
                    error!("Timed out requesting smart-routing UI for {device_label}");
                    remote_failures += 1;
                }
            }
        }

        if token.is_cancelled() {
            warn!("Playback takeover was cancelled after ownership processing; rolling back");
            if let Err(error) = self.deactivate_a2dp_profile().await {
                error!("Incomplete handoff route could not be rolled back: {error}");
            }
            if ownership_acquired && let Err(error) = aacp_manager.release_ownership().await {
                error!("Incomplete handoff ownership could not be released: {error}");
            }
            self.finish_takeover_attempt().await;
            return;
        }

        if remote_failures == 0 {
            info!("Playback route and AirPods ownership were both confirmed");
        } else {
            warn!(
                "Playback route and ownership are confirmed, but {remote_failures} optional handoff metadata operation(s) failed"
            );
        }
        self.finish_takeover_attempt().await;
    }

    async fn finish_takeover_attempt(&self) {
        let mut state = self.state.lock().await;
        state.takeover_in_progress = false;
    }

    pub(crate) fn for_each_playing_mpris(
        mut f: impl FnMut(&str, &dbus::blocking::Proxy<&Connection>) -> bool,
    ) -> bool {
        let conn = match Connection::new_session() {
            Ok(c) => c,
            Err(_) => return false,
        };
        let bus_proxy = conn.with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            DBUS_CALL_TIMEOUT,
        );
        let (mut names,): (Vec<String>,) =
            match bus_proxy.method_call("org.freedesktop.DBus", "ListNames", ()) {
                Ok(n) => n,
                Err(_) => return false,
            };
        names.sort();
        let mut found_any = false;
        let mut inspected = 0usize;
        let mut matched = 0usize;
        for service in &names {
            if !service.starts_with("org.mpris.MediaPlayer2.")
                || Self::is_kdeconnect_service(service)
            {
                continue;
            }
            if inspected == MAX_MPRIS_INSPECTIONS || matched == MAX_MPRIS_CANDIDATES {
                break;
            }
            inspected += 1;
            let proxy = conn.with_proxy(service, "/org/mpris/MediaPlayer2", MPRIS_STATUS_TIMEOUT);
            if let Ok(status) =
                proxy.get::<String>("org.mpris.MediaPlayer2.Player", "PlaybackStatus")
                && status == "Playing"
            {
                matched += 1;
                found_any = true;
                if !f(service, &proxy) {
                    break;
                }
            }
        }
        found_any
    }

    pub(crate) fn check_if_playing() -> bool {
        Self::for_each_playing_mpris(|_, _| false)
    }

    pub(crate) fn is_kdeconnect_service(service: &str) -> bool {
        service.starts_with("org.mpris.MediaPlayer2.kdeconnect.mpris_")
    }

    pub(super) async fn pause(&self) -> bool {
        debug!("Pausing playback");

        let paused_services = bounded_blocking("pause active media players", || {
            let mut paused_services = Vec::new();
            Self::for_each_playing_mpris(|service, proxy| {
                debug!("Service {service} is playing, attempting to pause");
                if proxy
                    .method_call::<(), _, &str, &str>("org.mpris.MediaPlayer2.Player", "Pause", ())
                    .is_ok()
                {
                    info!("Paused playback for: {service}");
                    paused_services.push(service.to_string());
                } else {
                    error!("Failed to pause {service}");
                }
                true
            });
            paused_services
        })
        .await
        .unwrap_or_else(|err| {
            error!("Pause task failed: {err}");
            Vec::new()
        });

        if !paused_services.is_empty() {
            info!("Paused {} media player(s) via DBus", paused_services.len());
            let mut state = self.state.lock().await;
            state.paused_by_app_services = paused_services;
            state.is_playing = false;
            true
        } else {
            debug!("No playing media players found to pause");
            false
        }
    }

    pub async fn pause_all_media(&self) {
        debug!("Pausing all media (without tracking for resume)");

        let paused_count = bounded_blocking("pause all active media players", || {
            let mut count = 0usize;
            Self::for_each_playing_mpris(|service, proxy| {
                debug!("Service {service} is playing, attempting to pause");
                if proxy
                    .method_call::<(), _, &str, &str>("org.mpris.MediaPlayer2.Player", "Pause", ())
                    .is_ok()
                {
                    info!("Paused playback for: {service}");
                    count += 1;
                } else {
                    error!("Failed to pause {service}");
                }
                true
            });
            count
        })
        .await
        .unwrap_or_else(|err| {
            error!("Pause-all task failed: {err}");
            0
        });

        if paused_count > 0 {
            info!("Paused {paused_count} media player(s) due to ownership loss");
            let mut state = self.state.lock().await;
            state.is_playing = false;
        } else {
            debug!("No playing media players found to pause");
        }
    }

    pub(super) async fn resume(&self) -> bool {
        debug!("Entering resume method");
        debug!("Resuming playback");
        let state = self.state.lock().await;
        let services = state.paused_by_app_services.clone();
        drop(state);

        if services.is_empty() {
            debug!("No services to resume");
            return true;
        }

        let retry_services = services.clone();
        let outcome = bounded_blocking("resume media players", move || {
            let conn = match Connection::new_session() {
                Ok(conn) => conn,
                Err(err) => {
                    error!("Failed to connect to session bus for resume: {err}");
                    return (0, services);
                }
            };
            let mut resumed_count = 0;
            let mut remaining = Vec::new();
            for service in services {
                if Self::is_kdeconnect_service(&service) {
                    debug!("Skipping kdeconnect service: {service}");
                    continue;
                }

                debug!("Attempting to resume service: {service}");
                let proxy = conn.with_proxy(&service, "/org/mpris/MediaPlayer2", DBUS_CALL_TIMEOUT);
                if proxy
                    .method_call::<(), _, &str, &str>("org.mpris.MediaPlayer2.Player", "Play", ())
                    .is_ok()
                {
                    info!("Resumed playback for: {service}");
                    resumed_count += 1;
                } else {
                    debug!("Failed to resume service: {service}");
                    log::warn!("Failed to resume {service}");
                    remaining.push(service);
                }
            }
            (resumed_count, remaining)
        })
        .await
        .unwrap_or_else(|err| {
            error!("Resume task failed: {err}");
            (0, retry_services)
        });
        let (resumed_count, remaining) = outcome;

        {
            let mut state = self.state.lock().await;
            state.paused_by_app_services = remaining.clone();
            if resumed_count > 0 {
                state.is_playing = remaining.is_empty();
            }
        }
        if resumed_count > 0 {
            debug!("Resumed {resumed_count} services");
            info!("Resumed {resumed_count} media player(s) via DBus");
        } else if !remaining.is_empty() {
            debug!("Failed to resume any services");
            error!("Failed to resume any media players via DBus");
        }
        remaining.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(service: &str, playback_status: &str) -> MprisCandidate {
        MprisCandidate {
            service: service.to_string(),
            playback_status: playback_status.to_string(),
        }
    }

    #[test]
    fn track_targets_prefer_playing_then_sort_deterministically() {
        let targets = ordered_track_targets(vec![
            candidate("org.mpris.MediaPlayer2.zeta", "Playing"),
            candidate("org.mpris.MediaPlayer2.alpha", "Paused"),
            candidate("org.mpris.MediaPlayer2.beta", "Playing"),
        ]);
        assert_eq!(
            targets,
            [
                "org.mpris.MediaPlayer2.beta",
                "org.mpris.MediaPlayer2.zeta",
                "org.mpris.MediaPlayer2.alpha"
            ]
        );
    }

    #[test]
    fn track_targets_exclude_proxies_stopped_players_and_unrelated_names() {
        let targets = ordered_track_targets(vec![
            candidate("org.mpris.MediaPlayer2.kdeconnect.mpris_phone", "Playing"),
            candidate("org.mpris.MediaPlayer2.stopped", "Stopped"),
            candidate("org.example.NotAPlayer", "Playing"),
            candidate("org.mpris.MediaPlayer2.real", "Paused"),
        ]);
        assert_eq!(targets, ["org.mpris.MediaPlayer2.real"]);
    }

    #[test]
    fn stopped_players_do_not_consume_the_candidate_budget() {
        let targets = ordered_track_targets(vec![
            candidate("org.mpris.MediaPlayer2.01", "Stopped"),
            candidate("org.mpris.MediaPlayer2.02", "Stopped"),
            candidate("org.mpris.MediaPlayer2.03", "Stopped"),
            candidate("org.mpris.MediaPlayer2.04", "Stopped"),
            candidate("org.mpris.MediaPlayer2.05", "Playing"),
        ]);
        assert_eq!(targets, ["org.mpris.MediaPlayer2.05"]);
    }

    #[test]
    fn eligible_players_are_ranked_then_bounded() {
        let targets = ordered_track_targets(vec![
            candidate("org.mpris.MediaPlayer2.05", "Paused"),
            candidate("org.mpris.MediaPlayer2.04", "Paused"),
            candidate("org.mpris.MediaPlayer2.03", "Playing"),
            candidate("org.mpris.MediaPlayer2.02", "Playing"),
            candidate("org.mpris.MediaPlayer2.01", "Playing"),
        ]);
        assert_eq!(
            targets,
            [
                "org.mpris.MediaPlayer2.01",
                "org.mpris.MediaPlayer2.02",
                "org.mpris.MediaPlayer2.03",
                "org.mpris.MediaPlayer2.04"
            ]
        );
    }

    #[test]
    fn track_direction_maps_to_standard_mpris_methods() {
        assert_eq!(TrackDirection::Next.method(), "Next");
        assert_eq!(TrackDirection::Previous.method(), "Previous");
    }

    fn playback_candidate(
        device_mac: &str,
        registration_id: u64,
        in_ear: bool,
        locally_owned: bool,
        takeover_paused: bool,
    ) -> PlaybackCandidate {
        PlaybackCandidate {
            device_mac: device_mac.to_string(),
            registration_id,
            in_ear,
            locally_owned,
            takeover_paused,
        }
    }

    #[test]
    fn playback_election_requires_positive_in_ear_evidence_and_respects_pause() {
        let candidates = [
            playback_candidate("older", 1, false, true, false),
            playback_candidate("newer", 2, true, false, true),
        ];
        assert_eq!(elected_playback_candidate(&candidates, None), None);
    }

    #[test]
    fn active_route_owner_wins_multi_device_playback_election() {
        let candidates = [
            playback_candidate("active", 1, true, false, false),
            playback_candidate("newer", 2, true, true, false),
        ];
        assert_eq!(
            elected_playback_candidate(&candidates, Some("active")),
            Some("active".to_string())
        );
    }

    #[test]
    fn playback_election_is_deterministic_without_an_active_route() {
        let candidates = [
            playback_candidate("older-local", 1, true, true, false),
            playback_candidate("newer-remote", 3, true, false, false),
            playback_candidate("newer-local", 2, true, true, false),
        ];
        assert_eq!(
            elected_playback_candidate(&candidates, None),
            Some("newer-local".to_string())
        );
    }

    #[tokio::test]
    async fn global_playback_registration_never_self_deadlocks() {
        let controller = MediaController::new(
            "AA:BB:CC:DD:EE:01".to_string(),
            "AA:BB:CC:DD:EE:02".to_string(),
        );
        let cancellation = CancellationToken::new();
        tokio::time::timeout(
            Duration::from_secs(1),
            controller.start_playback_listener(
                crate::bluetooth::aacp::AACPManager::new(),
                cancellation.clone(),
            ),
        )
        .await
        .expect("session registration should not await its own registry lock");

        cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !global_playback_runtime()
                    .lock()
                    .await
                    .sessions
                    .contains_key("AA:BB:CC:DD:EE:01")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled session should unregister promptly");
    }
}
