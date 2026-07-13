mod activation;
mod bluetooth;
mod devices;
mod headless;
mod media_controller;
mod ui;
mod utils;

use crate::bluetooth::discovery::{
    AIRPODS_SERVICE_UUID, find_connected_airpods, find_other_managed_devices,
};
use crate::bluetooth::le::{
    AdvertisementSourceKind, AutoConnectPolicy, start_le_service_until_cancelled,
};
use crate::bluetooth::managers::DeviceManagers;
use crate::devices::airpods::AirPodsInformation;
use crate::devices::enums::{DeviceData, DeviceInformation, DeviceType};
use crate::devices::model_map::AirPodsModel;
use crate::ui::messages::BluetoothUIMessage;
use crate::ui::tray::MyTray;
use crate::utils::{
    consume_recent_auto_connect, load_device_preferences, load_devices, log_device_label,
};
use bluer::{Address, InternalErrorKind};
use clap::Parser;
use dbus::arg::{RefArg, Variant};
use dbus::blocking::Connection;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::message::MatchRule;
use devices::airpods::AirPodsDevice;
use fs2::FileExt;
use ksni::TrayMethods;
use log::LevelFilter;
use log::{debug, info, warn};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock};
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug)]
enum AirPodsConnectionSource {
    Startup,
    Bluez,
    LeAutoConnect,
}

impl std::fmt::Display for AirPodsConnectionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Startup => "startup discovery",
            Self::Bluez => "BlueZ connection",
            Self::LeAutoConnect => "LE auto-connect",
        })
    }
}

fn recent_airpods_initializations() -> &'static StdMutex<HashMap<String, std::time::Instant>> {
    static RECENT_AIRPODS_INITIALIZATIONS: OnceLock<StdMutex<HashMap<String, std::time::Instant>>> =
        OnceLock::new();
    RECENT_AIRPODS_INITIALIZATIONS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn next_device_session_id() -> crate::ui::messages::DeviceSessionId {
    static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
}

fn should_skip_airpods_initialization(addr: &str, min_interval: Duration) -> bool {
    let Ok(mut recent) = recent_airpods_initializations().lock() else {
        return false;
    };
    let now = std::time::Instant::now();
    recent.retain(|_, seen_at| now.duration_since(*seen_at) < min_interval);
    if recent.contains_key(addr) {
        return true;
    }
    recent.insert(addr.to_string(), now);
    false
}

fn active_device_initializations() -> &'static StdMutex<HashSet<String>> {
    static ACTIVE_DEVICE_INITIALIZATIONS: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();
    ACTIVE_DEVICE_INITIALIZATIONS.get_or_init(|| StdMutex::new(HashSet::new()))
}

struct ActiveDeviceInitialization {
    addr: String,
}

impl ActiveDeviceInitialization {
    fn try_start(addr: &str) -> Option<Self> {
        let mut active = active_device_initializations()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !active.insert(addr.to_string()) {
            return None;
        }
        Some(Self {
            addr: addr.to_string(),
        })
    }
}

impl Drop for ActiveDeviceInitialization {
    fn drop(&mut self) {
        active_device_initializations()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.addr);
    }
}

#[derive(Parser)]
struct Args {
    #[arg(long, short = 'd', help = "Enable debug logging")]
    debug: bool,
    #[arg(
        long,
        help = "Disable system tray, useful if your environment doesn't support AppIndicator or StatusNotifier"
    )]
    no_tray: bool,
    #[arg(
        long,
        conflicts_with_all = ["no_tray", "start_minimized"],
        help = "Run without a graphical window or tray; device state is written to the log"
    )]
    headless: bool,
    #[arg(
        long,
        help = "Start with the window hidden; the tray remains available"
    )]
    start_minimized: bool,
    #[arg(
        long,
        help = "Enable Bluetooth LE debug logging. Only use when absolutely necessary; this produces a lot of logs."
    )]
    le_debug: bool,
    #[arg(
        long,
        value_enum,
        default_value_t = AdvertisementSourceKind::BluezDutyCycle,
        help = "Select the BLE advertisement source to use for AirPods auto-connect. bluez-duty-cycle avoids persistent Bluetooth discovery; bluez-active is fastest but can interfere with other Bluetooth devices."
    )]
    le_source: AdvertisementSourceKind,
    #[arg(long, short = 'v', help = "Show application version and exit")]
    version: bool,
}

fn single_instance_lock_path() -> PathBuf {
    if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime_dir)
            .join("librepods")
            .join("librepods.lock");
    }

    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home)
            .join(".cache")
            .join("librepods")
            .join("runtime")
            .join("librepods.lock");
    }

    let uid = std::fs::metadata("/proc/self")
        .map(|metadata| metadata.uid())
        .unwrap_or(std::process::id());
    env::temp_dir()
        .join(format!("librepods-{uid}"))
        .join("librepods.lock")
}

fn acquire_single_instance_lock() -> io::Result<Option<File>> {
    let lock_path = single_instance_lock_path();
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }

    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;

    match file.try_lock_exclusive() {
        Ok(()) => {
            file.set_len(0)?;
            writeln!(file, "{}", std::process::id())?;
            file.sync_data()?;
            Ok(Some(file))
        }
        Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

fn main() -> iced::Result {
    let args = Args::parse();

    if args.version {
        println!(
            "You are running LibrePods version {}",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }

    let _single_instance_lock = match acquire_single_instance_lock() {
        Ok(Some(file)) => file,
        Ok(None) => {
            match activation::request_open() {
                Ok(()) => eprintln!("LibrePods is already running; opened its window."),
                Err(err) => eprintln!(
                    "LibrePods is already running, but its window could not be activated: {err}. If the existing process uses --headless, stop it with Ctrl-C before starting the GUI."
                ),
            }
            return Ok(());
        }
        Err(err) => {
            eprintln!("Failed to acquire LibrePods single-instance lock: {err}");
            return Ok(());
        }
    };

    let wayland_display = env::var("WAYLAND_DISPLAY").is_ok();
    if wayland_display && env::var("WGPU_BACKEND").is_err() {
        // Safety: called before any threads are spawned
        unsafe { env::set_var("WGPU_BACKEND", "gl") };
    }

    if env::var("RUST_LOG").is_err() {
        let base_level = if args.debug {
            LevelFilter::Debug
        } else {
            LevelFilter::Info
        };
        let le_level = if args.le_debug {
            LevelFilter::Debug
        } else {
            LevelFilter::Warn
        };
        env_logger::Builder::new()
            .filter_level(base_level)
            .filter_module("winit", LevelFilter::Warn)
            .filter_module("tracing", LevelFilter::Warn)
            .filter_module("iced_wgpu", LevelFilter::Warn)
            .filter_module("wgpu_hal", LevelFilter::Warn)
            .filter_module("wgpu_core", LevelFilter::Warn)
            .filter_module("cosmic_text", LevelFilter::Warn)
            .filter_module("naga", LevelFilter::Warn)
            .filter_module("iced_winit", LevelFilter::Warn)
            .filter_module("librepods::bluetooth::le", le_level)
            .init();
    } else {
        env_logger::init();
    }

    let (ui_tx, ui_rx) = unbounded_channel::<BluetoothUIMessage>();
    let shutdown = CancellationToken::new();

    let no_tray = args.no_tray;

    let device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>> =
        Arc::new(RwLock::new(HashMap::new()));
    if args.headless {
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(err) => {
                eprintln!("Failed to create LibrePods runtime: {err}");
                return Ok(());
            }
        };
        let shutdown_for_backend = shutdown.clone();
        let result = runtime.block_on(async move {
            tokio::spawn(headless::run(ui_rx));
            async_main(
                ui_tx,
                device_managers,
                true,
                args.le_source,
                shutdown_for_backend,
            )
            .await
        });
        if let Err(err) = result {
            eprintln!("LibrePods headless runtime stopped: {err}");
        }
        return Ok(());
    }

    let _activation_listener = match activation::ActivationListener::start(ui_tx.clone()) {
        Ok(listener) => Some(listener),
        Err(err) => {
            log::error!("Failed to start single-instance activation listener: {err}");
            None
        }
    };

    let device_managers_clone = device_managers.clone();
    let le_source = args.le_source;
    let backend_ui_tx = ui_tx.clone();
    let backend_shutdown = shutdown.clone();
    std::thread::spawn(move || match tokio::runtime::Runtime::new() {
        Ok(rt) => {
            if let Err(err) = rt.block_on(async_main(
                ui_tx,
                device_managers_clone,
                no_tray,
                le_source,
                backend_shutdown,
            )) {
                log::error!("Background runtime exited with error: {err}");
                let _ = backend_ui_tx.send(BluetoothUIMessage::BackendStopped(format!(
                    "Bluetooth service stopped: {err}"
                )));
            }
        }
        Err(err) => {
            log::error!("Failed to create background runtime: {err}");
            let _ = backend_ui_tx.send(BluetoothUIMessage::BackendStopped(format!(
                "Bluetooth runtime could not start: {err}"
            )));
        }
    });

    ui::window::start_ui(
        ui_rx,
        args.start_minimized,
        no_tray,
        device_managers,
        shutdown,
    )
}

async fn wait_for_airpods_ready(adapter: &bluer::Adapter, addr: Address) -> bluer::Result<()> {
    let device_label = log_device_label(&addr.to_string());
    let device = adapter.device(addr)?;
    for attempt in 1..=20 {
        let connected = device.is_connected().await.unwrap_or(false);
        let services_resolved = device.is_services_resolved().await.unwrap_or(false);
        if connected && services_resolved {
            if attempt > 1 {
                info!("AirPods transport ready after {attempt} attempts for {device_label}");
            }
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    warn!("AirPods transport was not fully ready before initialization for {device_label}");
    Err(bluer::Error::from(io::Error::new(
        ErrorKind::TimedOut,
        format!("AirPods transport did not become ready for {device_label}"),
    )))
}

async fn spawn_nothing_device(
    addr: Address,
    ui_tx: tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
) {
    let addr_str = addr.to_string();
    let device_label = log_device_label(&addr_str);
    debug!("Initializing Nothing transport for {addr_str}");
    let Some(_active_initialization) = ActiveDeviceInitialization::try_start(&addr_str) else {
        debug!("Skipping {device_label}; device initialization is already in progress");
        return;
    };
    let existing_att = device_managers
        .read()
        .ok()
        .and_then(|managers| managers.get(&addr_str).and_then(DeviceManagers::get_att));
    if let Some(existing_att) = existing_att {
        if existing_att.is_connected_now() {
            debug!("Skipping initialization for {device_label}; ATT manager is already active");
            return;
        }
        if let Ok(mut managers) = device_managers.write()
            && let Some(manager) = managers.get_mut(&addr_str)
        {
            manager.clear_att_if_same(&existing_att);
            if manager.is_empty() {
                managers.remove(&addr_str);
            }
        }
    }
    let mut dev = None;
    let mut last_error = String::new();
    for attempt in 1..=3 {
        let session_id = next_device_session_id();
        match devices::nothing::NothingDevice::new(addr, ui_tx.clone(), session_id).await {
            Ok(created) => {
                dev = Some((created, session_id));
                break;
            }
            Err(error) => {
                last_error = error.to_string();
                if attempt < 3 {
                    warn!("Initialization attempt {attempt}/3 failed for {device_label}; retrying");
                    tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                }
            }
        }
    }
    let Some((dev, session_id)) = dev else {
        log::error!("Failed to initialize {device_label} after 3 attempts: {last_error}");
        return;
    };
    let (att_manager, publication_tx) = dev.into_parts();
    let att_manager = Arc::new(att_manager);
    let (cleanup_disconnect_tx, mut cleanup_disconnect_rx) = tokio::sync::mpsc::unbounded_channel();
    att_manager
        .subscribe_disconnect(cleanup_disconnect_tx)
        .await;
    {
        let Ok(mut managers) = device_managers.write() else {
            log::error!("Failed to acquire device managers write lock for Nothing device");
            return;
        };
        match managers.entry(addr_str.clone()) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().set_att(Arc::clone(&att_manager));
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(DeviceManagers::with_att(Arc::clone(&att_manager)));
            }
        }
    }

    let cleanup_managers = Arc::clone(&device_managers);
    let cleanup_addr = addr_str.clone();
    let cleanup_att_manager = Arc::clone(&att_manager);
    tokio::spawn(async move {
        if cleanup_disconnect_rx.recv().await.is_none() {
            return;
        }
        let Ok(mut managers) = cleanup_managers.write() else {
            log::error!("Failed to acquire device managers write lock during Nothing cleanup");
            return;
        };
        if let Some(manager) = managers.get_mut(&cleanup_addr) {
            manager.clear_att_if_same(&cleanup_att_manager);
            if manager.is_empty() {
                managers.remove(&cleanup_addr);
            }
        }
    });

    if let Err(err) = ui_tx.send(BluetoothUIMessage::DeviceConnected {
        session_id,
        device_mac: addr_str,
    }) {
        log::error!("Failed to notify UI about device connection: {err}");
        return;
    }
    if publication_tx.send(true).is_err() {
        warn!("Nothing session event workers ended before publication for {device_label}");
        return;
    }
    if let Err(error) = devices::nothing::NothingDevice::request_initial_state(&att_manager).await {
        warn!("Could not query initial state for {device_label}: {error}");
    }
}

async fn spawn_airpods_device(
    addr: Address,
    adapter: &bluer::Adapter,
    tray_handle: Option<ksni::Handle<MyTray>>,
    ui_tx: tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
    source: AirPodsConnectionSource,
) {
    let addr_str = addr.to_string();
    let device_label = log_device_label(&addr_str);
    debug!("Initializing AirPods transport for {addr_str}");
    let existing_aacp = device_managers
        .read()
        .ok()
        .and_then(|managers| managers.get(&addr_str).and_then(DeviceManagers::get_aacp));
    if let Some(existing_aacp) = existing_aacp {
        if existing_aacp.state.lock().await.sender.is_some() {
            info!("Skipping initialization for {device_label}; AACP manager already exists");
            return;
        }

        if let Ok(mut managers) = device_managers.write()
            && let Some(manager) = managers.get_mut(&addr_str)
        {
            manager.clear_aacp_if_same(&existing_aacp);
            if manager.is_empty() {
                managers.remove(&addr_str);
            }
        }
    }
    if should_skip_airpods_initialization(&addr_str, Duration::from_secs(5)) {
        info!("Skipping duplicate AirPods initialization attempt for {device_label}");
        return;
    }
    let Some(_active_initialization) = ActiveDeviceInitialization::try_start(&addr_str) else {
        info!(
            "Skipping AirPods initialization for {device_label}; initialization already in progress"
        );
        return;
    };
    if let Err(err) = wait_for_airpods_ready(adapter, addr).await {
        warn!("Skipping AirPods initialization for {device_label}: {err}");
        return;
    }
    let auto_connect_requested = consume_recent_auto_connect(&addr_str, Duration::from_secs(20));
    let mut airpods_device = None;
    let mut last_error = String::new();
    for attempt in 1..=3 {
        let session_id = next_device_session_id();
        match AirPodsDevice::new(addr, tray_handle.clone(), ui_tx.clone(), session_id).await {
            Ok(created) => {
                airpods_device = Some((created, session_id));
                break;
            }
            Err(error) => {
                last_error = error.to_string();
                if attempt < 3 {
                    let still_connected = match adapter.device(addr) {
                        Ok(device) => device.is_connected().await.unwrap_or(false),
                        Err(_) => false,
                    };
                    if !still_connected {
                        break;
                    }
                    warn!("Initialization attempt {attempt}/3 failed for {device_label}; retrying");
                    tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                }
            }
        }
    }
    let Some((airpods_device, session_id)) = airpods_device else {
        log::error!("Failed to initialize {device_label} after retries: {last_error}");
        return;
    };
    let (aacp_manager, media_controller, takeover_tx, publication_tx) = airpods_device.into_parts();
    let manager_media_controller = media_controller.clone();
    let playback_media_controller = media_controller.clone();
    let route_token = aacp_manager.cancellation_token();
    let source = if auto_connect_requested {
        AirPodsConnectionSource::LeAutoConnect
    } else {
        source
    };
    let aacp_manager = Arc::new(aacp_manager);
    spawn_airpods_audio_route(
        media_controller,
        Arc::clone(&aacp_manager),
        addr_str.clone(),
        source,
        route_token.clone(),
    );
    let (cleanup_disconnect_tx, mut cleanup_disconnect_rx) = tokio::sync::mpsc::unbounded_channel();
    aacp_manager
        .subscribe_disconnect(cleanup_disconnect_tx)
        .await;
    {
        let Ok(mut managers) = device_managers.write() else {
            log::error!("Failed to acquire device managers write lock for AirPods device");
            return;
        };
        match managers.entry(addr_str.clone()) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().set_aacp(
                    aacp_manager.clone(),
                    manager_media_controller,
                    takeover_tx,
                );
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(DeviceManagers::with_aacp(
                    aacp_manager.clone(),
                    manager_media_controller,
                    takeover_tx,
                ));
            }
        }
    }

    let cleanup_managers = device_managers.clone();
    let cleanup_addr = addr_str.clone();
    let cleanup_aacp_manager = aacp_manager.clone();
    tokio::spawn(async move {
        if cleanup_disconnect_rx.recv().await.is_none() {
            return;
        }
        let Ok(mut managers) = cleanup_managers.write() else {
            log::error!("Failed to acquire device managers write lock during AirPods cleanup");
            return;
        };
        if let Some(manager) = managers.get_mut(&cleanup_addr) {
            manager.clear_aacp_if_same(&cleanup_aacp_manager);
            if manager.is_empty() {
                managers.remove(&cleanup_addr);
            }
        }
    });

    if aacp_manager.state.lock().await.sender.is_none() {
        info!("{device_label} disconnected before initialization could be published");
        return;
    }

    if let Err(err) = ui_tx.send(BluetoothUIMessage::DeviceConnected {
        session_id,
        device_mac: addr_str,
    }) {
        log::error!("Failed to notify UI about AirPods connection: {err}");
        return;
    }
    if publication_tx.send(true).is_err() {
        warn!("AirPods session event workers ended before publication for {device_label}");
        return;
    }
    playback_media_controller
        .start_playback_listener((*aacp_manager).clone(), route_token)
        .await;
}

fn spawn_airpods_audio_route(
    media_controller: crate::media_controller::MediaController,
    aacp_manager: Arc<crate::bluetooth::aacp::AACPManager>,
    mac: String,
    source: AirPodsConnectionSource,
    token: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        let device_label = log_device_label(&mac);
        let preferences = load_device_preferences();
        let switch_audio = preferences
            .get(&mac)
            .map(|prefs| prefs.switch_audio_on_connect)
            .unwrap_or(false);
        if !switch_audio {
            info!("Audio auto-switch disabled for {device_label}, leaving current default sink");
            return;
        }

        info!(
            "AirPods connected via {source}, ensuring A2DP route and default sink for {device_label}"
        );
        let local_mac = media_controller.local_mac().await;
        let mut audio_source = None;
        for _ in 0..25 {
            if token.is_cancelled() {
                return;
            }
            audio_source = aacp_manager.state.lock().await.audio_source.clone();
            if audio_source.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let Some(audio_source) = audio_source else {
            warn!(
                "Did not receive a current AirPods ownership report for {device_label}; leaving the desktop route unchanged"
            );
            return;
        };
        let ownership_acquired = if audio_source.mac.eq_ignore_ascii_case(&local_mac) {
            false
        } else if audio_source.r#type == crate::bluetooth::aacp::AudioSourceType::None {
            warn!(
                "AirPods reported no active owner for {device_label}; leaving the desktop route unchanged"
            );
            return;
        } else {
            if let Err(error) = aacp_manager
                .request_ownership_and_wait(
                    &audio_source.mac,
                    &local_mac,
                    Duration::from_secs(8),
                    &token,
                )
                .await
            {
                warn!("Could not confirm automatic ownership for {device_label}: {error}");
                return;
            }
            true
        };
        if let Err(err) = media_controller
            .ensure_a2dp_route_until_cancelled(&token)
            .await
        {
            log::warn!("Failed to route audio to {device_label}: {err}");
            if ownership_acquired && let Err(release_error) = aacp_manager.release_ownership().await
            {
                warn!(
                    "Failed to release AirPods ownership after route failure for {device_label}: {release_error}"
                );
            }
        }
    });
}

async fn init_bluetooth(
    ui_tx: &tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    no_tray: bool,
    le_source: AdvertisementSourceKind,
    shutdown: CancellationToken,
) -> bluer::Result<(
    bluer::Adapter,
    Option<ksni::Handle<MyTray>>,
    Arc<HashMap<String, DeviceData>>,
    Vec<String>,
)> {
    let devices_list = load_devices();
    let last_airpods_model = remembered_airpods_model(&devices_list);
    let mut managed_devices_mac: Vec<String> = Vec::new();
    for (mac, device_data) in devices_list.iter() {
        if device_data.type_ == devices::enums::DeviceType::Nothing {
            managed_devices_mac.push(mac.clone());
        }
    }

    let tray_handle = if no_tray {
        None
    } else {
        let mut tray_handle = None;
        for attempt in 1..=15 {
            let tray = MyTray {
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
                model: last_airpods_model,
                listening_mode: None,
                allow_off_option: None,
                command_tx: None,
                takeover_tx: None,
                takeover_pause_status: Default::default(),
                ui_tx: Some(ui_tx.clone()),
            };
            // Flatpak does not allow wildcard ownership of the legacy
            // StatusNotifierItem bus name. ksni can register by object path
            // alone in a sandbox, while native installs retain the name.
            let sandboxed = Path::new("/.flatpak-info").exists();
            match tray.disable_dbus_name(sandboxed).spawn().await {
                Ok(handle) => {
                    if attempt > 1 {
                        info!("Tray registration succeeded on attempt {attempt}");
                    }
                    tray_handle = Some(handle);
                    break;
                }
                Err(err) => {
                    warn!("Failed to spawn tray on attempt {attempt}: {err}");
                    if attempt < 15 {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }
        tray_handle
    };

    if !no_tray && tray_handle.is_none() {
        warn!("Tray registration failed; keeping the application window visible");
        let _ = ui_tx.send(BluetoothUIMessage::OpenApp);
    }

    let session = bluer::Session::new().await?;
    let adapter = session.default_adapter().await?;
    adapter.set_powered(true).await?;

    let le_tray_clone = tray_handle.clone();
    tokio::spawn(async move {
        if let Err(e) = start_le_service_until_cancelled(
            le_tray_clone,
            le_source,
            AutoConnectPolicy::default(),
            shutdown,
        )
        .await
        {
            log::error!("LE AirPods service error: {e}");
        }
    });

    Ok((adapter, tray_handle, devices_list, managed_devices_mac))
}

fn remembered_airpods_model(devices: &HashMap<String, DeviceData>) -> Option<AirPodsModel> {
    devices
        .values()
        .find_map(|device| match (&device.type_, &device.information) {
            (
                DeviceType::AirPods,
                Some(DeviceInformation::AirPods(AirPodsInformation { model_number, .. })),
            ) => AirPodsModel::from_model_number(model_number),
            _ => None,
        })
}

async fn connected_device_type_after_ready(
    adapter: &bluer::Adapter,
    addr: Address,
    managed_devices_mac: &[String],
) -> bluer::Result<Option<DeviceType>> {
    let addr_str = addr.to_string();
    if managed_devices_mac.contains(&addr_str)
        && let Some(device) = load_devices().get(&addr_str)
    {
        return Ok(Some(device.type_));
    }

    let target_uuid = match uuid::Uuid::parse_str(AIRPODS_SERVICE_UUID) {
        Ok(uuid) => uuid,
        Err(err) => {
            log::error!("Failed to parse AirPods service UUID {AIRPODS_SERVICE_UUID}: {err}");
            return Ok(None);
        }
    };

    let device = adapter.device(addr)?;
    for attempt in 1..=24 {
        if !device.is_connected().await.unwrap_or(false) {
            return Ok(None);
        }

        if let Ok(Some(uuids)) = device.uuids().await
            && uuids.iter().any(|uuid| *uuid == target_uuid)
        {
            return Ok(Some(DeviceType::AirPods));
        }

        if device.is_services_resolved().await.unwrap_or(false) {
            debug!("Connected device {addr_str} services resolved without AirPods UUID");
            return Ok(None);
        }

        if attempt == 1 || attempt % 6 == 0 {
            debug!(
                "Waiting for BlueZ services before classifying connected device {addr_str} (attempt {attempt})"
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    Ok(None)
}

async fn handle_bluez_connected_device(
    adapter: bluer::Adapter,
    addr: Address,
    tray_handle: Option<ksni::Handle<MyTray>>,
    managed_devices_mac: Vec<String>,
    ui_tx: tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
) {
    let addr_str = addr.to_string();
    let device_type =
        match connected_device_type_after_ready(&adapter, addr, &managed_devices_mac).await {
            Ok(Some(device_type)) => device_type,
            Ok(None) => return,
            Err(err) => {
                log::warn!(
                    "Failed to classify connected {}: {}",
                    log_device_label(&addr_str),
                    err
                );
                return;
            }
        };

    match device_type {
        DeviceType::AirPods => {
            info!(
                "AirPods connected; initializing {}",
                log_device_label(&addr_str)
            );
            spawn_airpods_device(
                addr,
                &adapter,
                tray_handle,
                ui_tx,
                device_managers,
                AirPodsConnectionSource::Bluez,
            )
            .await;
        }
        DeviceType::Nothing => {
            info!(
                "Managed device connected; initializing {}",
                log_device_label(&addr_str)
            );
            spawn_nothing_device(addr, ui_tx, device_managers).await;
        }
    }
}

async fn discover_existing_devices(
    adapter: &bluer::Adapter,
    tray_handle: &Option<ksni::Handle<MyTray>>,
    devices_list: &HashMap<String, DeviceData>,
    managed_devices_mac: &[String],
    ui_tx: &tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    device_managers: &Arc<RwLock<HashMap<String, DeviceManagers>>>,
) -> bluer::Result<()> {
    info!("Checking for connected devices...");
    match find_connected_airpods(adapter).await {
        Ok(devices) => {
            info!(
                "Found {} connected AirPods session(s); initializing",
                devices.len()
            );
            for device in devices {
                spawn_airpods_device(
                    device.address(),
                    adapter,
                    tray_handle.clone(),
                    ui_tx.clone(),
                    device_managers.clone(),
                    AirPodsConnectionSource::Startup,
                )
                .await;
            }
        }
        Err(_) => {
            info!("No connected AirPods found.");
        }
    }

    match find_other_managed_devices(adapter, managed_devices_mac).await {
        Ok(devices) => {
            for device in devices {
                let addr_str = device.address().to_string();
                info!(
                    "Found connected managed device; initializing {}.",
                    log_device_label(&addr_str)
                );
                let Some(type_) = devices_list.get(&addr_str).map(|device| device.type_) else {
                    log::warn!(
                        "Managed {} disappeared from configuration",
                        log_device_label(&addr_str)
                    );
                    continue;
                };
                if type_ == devices::enums::DeviceType::Nothing {
                    let ui_tx_clone = ui_tx.clone();
                    let device_managers = device_managers.clone();
                    let addr = device.address();
                    tokio::spawn(async move {
                        spawn_nothing_device(addr, ui_tx_clone, device_managers).await;
                    });
                }
            }
        }
        Err(e) => {
            log::debug!("type of error: {:?}", e.kind);
            if e.kind
                != bluer::ErrorKind::Internal(InternalErrorKind::Io(std::io::ErrorKind::NotFound))
            {
                log::error!("Error finding other managed devices: {e}");
            } else {
                info!("No other managed devices found.");
            }
        }
    }

    Ok(())
}

fn run_dbus_event_loop(
    adapter: bluer::Adapter,
    tray_handle: Option<ksni::Handle<MyTray>>,
    managed_devices_mac: Vec<String>,
    ui_tx: tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
    shutdown: CancellationToken,
    ready_tx: oneshot::Sender<Result<(), String>>,
) -> bluer::Result<()> {
    let conn = match Connection::new_system() {
        Ok(connection) => connection,
        Err(error) => {
            let _ = ready_tx.send(Err(error.to_string()));
            return Err(error.into());
        }
    };
    let rule = MatchRule::new_signal("org.freedesktop.DBus.Properties", "PropertiesChanged");
    if let Err(error) = conn.add_match(rule, move |_: (), conn, msg| {
        let Some(path) = msg.path() else {
            return true;
        };
        if !path.contains("/org/bluez/hci") || !path.contains("/dev_") {
            return true;
        }
        let Ok((iface, changed, _)) =
            msg.read3::<String, HashMap<String, Variant<Box<dyn RefArg>>>, Vec<String>>()
        else {
            return true;
        };
        if iface != "org.bluez.Device1" {
            return true;
        }
        let Some(connected_var) = changed.get("Connected") else {
            return true;
        };
        let Some(is_connected) = connected_var.0.as_ref().as_u64() else {
            return true;
        };
        if is_connected == 0 {
            return true;
        }
        let proxy = conn.with_proxy("org.bluez", path, std::time::Duration::from_millis(5000));
        let Ok(addr_str) = proxy.get::<String>("org.bluez.Device1", "Address") else {
            return true;
        };
        let Ok(addr) = addr_str.parse::<Address>() else {
            return true;
        };

        let handle_clone = tray_handle.clone();
        let ui_tx_clone = ui_tx.clone();
        let device_managers = device_managers.clone();
        let adapter_clone = adapter.clone();
        let managed_devices_mac = managed_devices_mac.clone();
        tokio::spawn(async move {
            handle_bluez_connected_device(
                adapter_clone,
                addr,
                handle_clone,
                managed_devices_mac,
                ui_tx_clone,
                device_managers,
            )
            .await;
        });
        true
    }) {
        let _ = ready_tx.send(Err(error.to_string()));
        return Err(error.into());
    }

    let _ = ready_tx.send(Ok(()));
    info!("Listening for Bluetooth connections via D-Bus...");
    while !shutdown.is_cancelled() {
        conn.process(std::time::Duration::from_millis(250))?;
    }
    Ok(())
}

async fn start_dbus_event_worker(
    adapter: bluer::Adapter,
    tray_handle: Option<ksni::Handle<MyTray>>,
    managed_devices_mac: Vec<String>,
    ui_tx: tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
    shutdown: CancellationToken,
) -> bluer::Result<tokio::task::JoinHandle<bluer::Result<()>>> {
    let worker_shutdown = shutdown.child_token();
    let worker_shutdown_for_task = worker_shutdown.clone();
    let (ready_tx, ready_rx) = oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || {
        run_dbus_event_loop(
            adapter,
            tray_handle,
            managed_devices_mac,
            ui_tx,
            device_managers,
            worker_shutdown_for_task,
            ready_tx,
        )
    });
    match tokio::time::timeout(Duration::from_secs(5), ready_rx).await {
        Ok(Ok(Ok(()))) => Ok(worker),
        Ok(Ok(Err(error))) => {
            worker_shutdown.cancel();
            let _ = worker.await;
            Err(bluer::Error::from(io::Error::other(format!(
                "could not install the BlueZ D-Bus signal match: {error}"
            ))))
        }
        Ok(Err(_)) => {
            worker_shutdown.cancel();
            let detail = match worker.await {
                Ok(Err(error)) => error.to_string(),
                Ok(Ok(())) => "worker exited before reporting readiness".to_string(),
                Err(error) => error.to_string(),
            };
            Err(bluer::Error::from(io::Error::other(format!(
                "BlueZ D-Bus worker stopped during startup: {detail}"
            ))))
        }
        Err(_) => {
            worker_shutdown.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(1), worker).await;
            Err(bluer::Error::from(io::Error::new(
                ErrorKind::TimedOut,
                "BlueZ D-Bus signal match was not installed before its deadline",
            )))
        }
    }
}

fn install_shutdown_signal_handler(shutdown: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
            match terminate {
                Ok(mut terminate) => {
                    tokio::select! {
                        result = tokio::signal::ctrl_c() => {
                            if let Err(error) = result {
                                warn!("Could not listen for Ctrl-C: {error}");
                                return;
                            }
                        }
                        _ = terminate.recv() => {}
                    }
                }
                Err(error) => {
                    warn!("Could not listen for SIGTERM: {error}");
                    if tokio::signal::ctrl_c().await.is_err() {
                        return;
                    }
                }
            }
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        info!("Shutdown signal received; restoring managed audio state");
        shutdown.cancel();
    });
}

async fn cleanup_device_managers(
    device_managers: &Arc<RwLock<HashMap<String, DeviceManagers>>>,
) -> Result<(), String> {
    let sessions = device_managers
        .read()
        .map_err(|_| "device manager lock was poisoned during shutdown".to_string())?
        .values()
        .map(|manager| {
            (
                manager.get_aacp(),
                manager.get_att(),
                manager.get_media_controller(),
            )
        })
        .collect::<Vec<_>>();

    // Stop producers first, then make audio restoration the final mutation.
    for (aacp, att, _) in &sessions {
        if let Some(manager) = aacp {
            manager.cancel();
        }
        if let Some(manager) = att {
            manager.cancel();
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut errors = Vec::new();
    for (_, _, media) in sessions {
        let Some(media) = media else { continue };
        if !media.restore_conversational_awareness_volume().await {
            errors.push("could not restore a conversation-awareness volume snapshot".to_string());
        }
        if let Err(error) = media.deactivate_a2dp_profile().await {
            errors.push(format!("could not restore an audio route: {error}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

async fn async_main(
    ui_tx: tokio::sync::mpsc::UnboundedSender<BluetoothUIMessage>,
    device_managers: Arc<RwLock<HashMap<String, DeviceManagers>>>,
    no_tray: bool,
    le_source: AdvertisementSourceKind,
    shutdown: CancellationToken,
) -> bluer::Result<()> {
    install_shutdown_signal_handler(shutdown.clone());
    let (adapter, tray_handle, devices_list, managed_devices_mac) =
        init_bluetooth(&ui_tx, no_tray, le_source, shutdown.clone()).await?;

    // Install the signal match before taking the startup snapshot. A device
    // that connects while reconciliation is initializing another session must
    // not lose its only BlueZ Connected edge.
    let mut dbus_worker = start_dbus_event_worker(
        adapter.clone(),
        tray_handle.clone(),
        managed_devices_mac.clone(),
        ui_tx.clone(),
        device_managers.clone(),
        shutdown.clone(),
    )
    .await?;
    info!("Listening for new connections.");

    if let Err(error) = discover_existing_devices(
        &adapter,
        &tray_handle,
        &devices_list,
        &managed_devices_mac,
        &ui_tx,
        &device_managers,
    )
    .await
    {
        log::error!("Initial connected-device reconciliation failed: {error}");
    }

    let mut reconcile = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(30),
    );
    while !shutdown.is_cancelled() {
        tokio::select! {
            () = shutdown.cancelled() => {
                let _ = dbus_worker.await;
                break;
            }
            result = &mut dbus_worker => {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => log::error!("Bluetooth D-Bus event loop failed: {err}"),
                    Err(err) => log::error!("Bluetooth D-Bus event-loop worker failed: {err}"),
                }
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                loop {
                    match start_dbus_event_worker(
                        adapter.clone(),
                        tray_handle.clone(),
                        managed_devices_mac.clone(),
                        ui_tx.clone(),
                        device_managers.clone(),
                        shutdown.clone(),
                    ).await {
                        Ok(worker) => {
                            dbus_worker = worker;
                            break;
                        }
                        Err(error) => {
                            log::error!("Could not restart Bluetooth D-Bus listener: {error}");
                            tokio::select! {
                                () = shutdown.cancelled() => break,
                                () = tokio::time::sleep(Duration::from_secs(2)) => {}
                            }
                            if shutdown.is_cancelled() {
                                break;
                            }
                        }
                    }
                }
                if shutdown.is_cancelled() {
                    break;
                }
            }
            _ = reconcile.tick() => {
                if let Err(error) = discover_existing_devices(
                    &adapter,
                    &tray_handle,
                    &devices_list,
                    &managed_devices_mac,
                    &ui_tx,
                    &device_managers,
                ).await {
                    log::warn!("Connected-device reconciliation failed: {error}");
                }
            }
        }
    }

    let cleanup_result = match tokio::time::timeout(
        Duration::from_secs(20),
        cleanup_device_managers(&device_managers),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err("audio cleanup exceeded its 20-second shutdown deadline".to_string()),
    };
    let _ = ui_tx.send(BluetoothUIMessage::ShutdownComplete(cleanup_result));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ActiveDeviceInitialization;

    #[test]
    fn device_initialization_is_exclusive_per_address() {
        let address = "test-device-initialization-address";
        let first = ActiveDeviceInitialization::try_start(address)
            .expect("first initialization should acquire the address");
        assert!(ActiveDeviceInitialization::try_start(address).is_none());
        drop(first);
        assert!(ActiveDeviceInitialization::try_start(address).is_some());
    }
}
