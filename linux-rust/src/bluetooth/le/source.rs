use crate::utils::log_device_label;
use bluer::monitor::{Monitor, MonitorEvent, Pattern};
use bluer::{Adapter, AdapterEvent, Address, DeviceProperty, DiscoveryFilter, DiscoveryTransport};
use clap::ValueEnum;
use dbus::arg::{RefArg, Variant};
use dbus::blocking::SyncConnection;
use futures::StreamExt;
use log::{debug, info, trace, warn};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const APPLE_MANUFACTURER_ID_LE: [u8; 2] = [0x4C, 0x00];
const DUTY_CYCLE_SCAN_DURATION: Duration = Duration::from_secs(6);
const DUTY_CYCLE_IDLE_DURATION: Duration = Duration::from_secs(14);
const MAX_DEVICE_WATCHERS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum AdvertisementSourceKind {
    /// Disable BLE advertisement listening.
    Disabled,
    /// BlueZ active LE discovery in short windows to reduce reconnect interference.
    BluezDutyCycle,
    /// BlueZ active LE discovery with duplicate manufacturer-data events enabled.
    BluezActive,
    /// BlueZ Advertisement Monitor API. Requires adapter/kernel/BlueZ support.
    BluezMonitor,
}

impl std::fmt::Display for AdvertisementSourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "disabled",
            Self::BluezDutyCycle => "bluez-duty-cycle",
            Self::BluezActive => "bluez-active",
            Self::BluezMonitor => "bluez-monitor",
        })
    }
}

#[derive(Clone, Debug)]
pub struct AdvertisementEvent {
    pub address: Address,
    pub manufacturer_data: HashMap<u16, Vec<u8>>,
    pub rssi: Option<i16>,
}

pub async fn run(
    adapter: Adapter,
    kind: AdvertisementSourceKind,
    events_tx: mpsc::Sender<AdvertisementEvent>,
    cancellation_token: CancellationToken,
) -> bluer::Result<()> {
    let watched_devices = Arc::new(Mutex::new(HashSet::<Address>::new()));
    let mut watchers = JoinSet::new();
    let result = match kind {
        AdvertisementSourceKind::Disabled => {
            info!("BLE advertisement source disabled");
            cancellation_token.cancelled().await;
            Ok(())
        }
        AdvertisementSourceKind::BluezDutyCycle => {
            run_bluez_duty_cycle_source(
                adapter,
                events_tx,
                watched_devices,
                &mut watchers,
                &cancellation_token,
            )
            .await
        }
        AdvertisementSourceKind::BluezActive => {
            run_bluez_active_source(
                adapter,
                events_tx,
                watched_devices,
                &mut watchers,
                &cancellation_token,
            )
            .await
        }
        AdvertisementSourceKind::BluezMonitor => {
            run_bluez_monitor_source(
                adapter,
                events_tx,
                watched_devices,
                &mut watchers,
                &cancellation_token,
            )
            .await
        }
    };
    cancellation_token.cancel();
    while let Some(join_result) = watchers.join_next().await {
        if let Err(error) = join_result
            && !error.is_cancelled()
        {
            warn!("BLE device watcher failed: {error}");
        }
    }
    result
}

async fn run_bluez_duty_cycle_source(
    adapter: Adapter,
    events_tx: mpsc::Sender<AdvertisementEvent>,
    watched_devices: Arc<Mutex<HashSet<Address>>>,
    watchers: &mut JoinSet<()>,
    cancellation_token: &CancellationToken,
) -> bluer::Result<()> {
    warn!(
        "Started BLE advertisement source: BlueZ duty-cycled LE discovery; AirPods pickup can take up to {}s, use --le-source bluez-active for continuous scanning",
        DUTY_CYCLE_IDLE_DURATION.as_secs()
    );

    let discovery = BluezDiscoveryClient::new(adapter.name().to_string()).await?;
    loop {
        run_direct_bluez_discovery_window(
            &adapter,
            &discovery,
            &events_tx,
            &watched_devices,
            watchers,
            cancellation_token,
            DUTY_CYCLE_SCAN_DURATION,
        )
        .await?;
        tokio::select! {
            () = cancellation_token.cancelled() => return Ok(()),
            () = tokio::time::sleep(DUTY_CYCLE_IDLE_DURATION) => {}
        }
    }
}

async fn run_bluez_active_source(
    adapter: Adapter,
    events_tx: mpsc::Sender<AdvertisementEvent>,
    watched_devices: Arc<Mutex<HashSet<Address>>>,
    watchers: &mut JoinSet<()>,
    cancellation_token: &CancellationToken,
) -> bluer::Result<()> {
    warn!(
        "Started BLE advertisement source: BlueZ continuous LE discovery with duplicate data enabled; this can interfere with other Bluetooth reconnects"
    );
    run_bluez_discovery_loop(
        adapter,
        events_tx,
        watched_devices,
        watchers,
        cancellation_token,
    )
    .await
}

async fn run_direct_bluez_discovery_window(
    adapter: &Adapter,
    discovery: &BluezDiscoveryClient,
    events_tx: &mpsc::Sender<AdvertisementEvent>,
    watched_devices: &Arc<Mutex<HashSet<Address>>>,
    watchers: &mut JoinSet<()>,
    cancellation_token: &CancellationToken,
    duration: Duration,
) -> bluer::Result<()> {
    discovery.start().await?;

    if let Err(err) = watch_known_devices(
        adapter,
        events_tx,
        watched_devices,
        watchers,
        cancellation_token,
    )
    .await
    {
        let _ = discovery.stop().await;
        return Err(err);
    }

    let events = adapter.events().await;
    let mut events = match events {
        Ok(events) => events,
        Err(err) => {
            let _ = discovery.stop().await;
            return Err(err);
        }
    };

    let result: bluer::Result<()> = async {
        let timeout = tokio::time::sleep(duration);
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                () = &mut timeout => break Ok(()),
                () = cancellation_token.cancelled() => break Ok(()),
                event = events.next() => {
                    match event {
                        Some(AdapterEvent::DeviceAdded(addr)) => {
                            watch_device_manufacturer_data(
                                adapter,
                                addr,
                                events_tx,
                                watched_devices,
                                watchers,
                                cancellation_token,
                            ).await?;
                        }
                        Some(_) => {}
                        None => break Ok(()),
                    }
                }
            }
        }
    }
    .await;

    let stop_result = discovery.stop().await;
    result?;
    stop_result
}

async fn run_bluez_discovery_loop(
    adapter: Adapter,
    events_tx: mpsc::Sender<AdvertisementEvent>,
    watched_devices: Arc<Mutex<HashSet<Address>>>,
    watchers: &mut JoinSet<()>,
    cancellation_token: &CancellationToken,
) -> bluer::Result<()> {
    let discovery_filter = DiscoveryFilter {
        transport: DiscoveryTransport::Le,
        duplicate_data: true,
        ..Default::default()
    };
    adapter.set_discovery_filter(discovery_filter).await?;

    let mut device_events = adapter.discover_devices_with_changes().await?;
    loop {
        let event = tokio::select! {
            () = cancellation_token.cancelled() => return Ok(()),
            event = device_events.next() => event,
        };
        let Some(event) = event else { break };
        if let AdapterEvent::DeviceAdded(addr) = event {
            watch_device_manufacturer_data(
                &adapter,
                addr,
                &events_tx,
                &watched_devices,
                watchers,
                cancellation_token,
            )
            .await?;
        }
    }

    warn!("BlueZ LE discovery stream ended");
    Ok(())
}

async fn watch_known_devices(
    adapter: &Adapter,
    events_tx: &mpsc::Sender<AdvertisementEvent>,
    watched_devices: &Arc<Mutex<HashSet<Address>>>,
    watchers: &mut JoinSet<()>,
    cancellation_token: &CancellationToken,
) -> bluer::Result<()> {
    for addr in adapter.device_addresses().await? {
        watch_device_manufacturer_data(
            adapter,
            addr,
            events_tx,
            watched_devices,
            watchers,
            cancellation_token,
        )
        .await?;
    }
    Ok(())
}

enum DiscoveryAction {
    Start,
    Stop,
}

struct BluezDiscoveryClient {
    connection: Arc<SyncConnection>,
    adapter_name: String,
}

impl BluezDiscoveryClient {
    async fn new(adapter_name: String) -> bluer::Result<Self> {
        let connection = tokio::task::spawn_blocking(SyncConnection::new_system)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))?
            .map_err(std::io::Error::other)?;
        Ok(Self {
            connection: Arc::new(connection),
            adapter_name,
        })
    }

    async fn start(&self) -> bluer::Result<()> {
        self.call(DiscoveryAction::Start).await
    }

    async fn stop(&self) -> bluer::Result<()> {
        self.call(DiscoveryAction::Stop).await
    }

    async fn call(&self, action: DiscoveryAction) -> bluer::Result<()> {
        let connection = Arc::clone(&self.connection);
        let adapter_name = self.adapter_name.clone();
        tokio::task::spawn_blocking(move || {
            call_bluez_discovery_blocking(&connection, &adapter_name, action)
        })
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))?
        .map_err(bluer::Error::from)
    }
}

fn call_bluez_discovery_blocking(
    connection: &SyncConnection,
    adapter_name: &str,
    action: DiscoveryAction,
) -> Result<(), std::io::Error> {
    let path = format!("/org/bluez/{adapter_name}");
    let proxy = connection.with_proxy("org.bluez", path, Duration::from_secs(5));

    match action {
        DiscoveryAction::Start => {
            let mut filter: HashMap<&str, Variant<Box<dyn RefArg>>> = HashMap::new();
            filter.insert("Transport", Variant(Box::new("le".to_string())));
            filter.insert("DuplicateData", Variant(Box::new(true)));
            proxy
                .method_call::<(), _, _, _>("org.bluez.Adapter1", "SetDiscoveryFilter", (filter,))
                .map_err(std::io::Error::other)?;
            proxy
                .method_call::<(), _, _, _>("org.bluez.Adapter1", "StartDiscovery", ())
                .map_err(std::io::Error::other)?;
        }
        DiscoveryAction::Stop => {
            match proxy.method_call::<(), _, _, _>("org.bluez.Adapter1", "StopDiscovery", ()) {
                Ok(()) => {}
                Err(err) if err.name() == Some("org.bluez.Error.Failed") => {
                    trace!("StopDiscovery returned Failed; discovery was already stopped");
                }
                Err(err) => return Err(std::io::Error::other(err)),
            }
        }
    }

    Ok(())
}

async fn run_bluez_monitor_source(
    adapter: Adapter,
    events_tx: mpsc::Sender<AdvertisementEvent>,
    watched_devices: Arc<Mutex<HashSet<Address>>>,
    watchers: &mut JoinSet<()>,
    cancellation_token: &CancellationToken,
) -> bluer::Result<()> {
    let pattern = Pattern {
        data_type: 0xFF,
        start_position: 0,
        content: APPLE_MANUFACTURER_ID_LE.to_vec(),
    };

    let monitor_manager = adapter.monitor().await?;
    let mut monitor_handle = monitor_manager
        .register(Monitor {
            monitor_type: bluer::monitor::Type::OrPatterns,
            rssi_low_threshold: None,
            rssi_high_threshold: None,
            rssi_low_timeout: None,
            rssi_high_timeout: None,
            rssi_sampling_period: None,
            patterns: Some(vec![pattern]),
            ..Default::default()
        })
        .await?;

    info!("Started BLE advertisement source: BlueZ advertisement monitor");
    loop {
        let event = tokio::select! {
            () = cancellation_token.cancelled() => return Ok(()),
            event = monitor_handle.next() => event,
        };
        let Some(event) = event else { break };
        if let MonitorEvent::DeviceFound(device_id) = event {
            watch_device_manufacturer_data(
                &adapter,
                device_id.device,
                &events_tx,
                &watched_devices,
                watchers,
                cancellation_token,
            )
            .await?;
        }
    }

    warn!("BlueZ advertisement monitor stream ended");
    Ok(())
}

async fn watch_device_manufacturer_data(
    adapter: &Adapter,
    addr: Address,
    events_tx: &mpsc::Sender<AdvertisementEvent>,
    watched_devices: &Arc<Mutex<HashSet<Address>>>,
    watchers: &mut JoinSet<()>,
    cancellation_token: &CancellationToken,
) -> bluer::Result<()> {
    while watchers.try_join_next().is_some() {}
    {
        let mut watched = watched_devices.lock().await;
        if !watched.insert(addr) {
            trace!("Already watching LE manufacturer data for {addr}");
            return Ok(());
        }
        if watched.len() > MAX_DEVICE_WATCHERS {
            watched.remove(&addr);
            warn!(
                "Ignoring {}: LE watcher limit reached",
                log_device_label(&addr.to_string())
            );
            return Ok(());
        }
    }

    let device = match adapter.device(addr) {
        Ok(device) => device,
        Err(error) => {
            watched_devices.lock().await.remove(&addr);
            return Err(error);
        }
    };
    let mut last_rssi = device.rssi().await.unwrap_or(None);
    let mut last_data = device.manufacturer_data().await.unwrap_or(None);
    let mut last_emitted_rssi = None;
    if let Some(data) = last_data.clone() {
        emit_advertisement(addr, data, last_rssi, events_tx);
        last_emitted_rssi = last_rssi;
    }

    let mut events = match device.events().await {
        Ok(events) => events,
        Err(err) => {
            watched_devices.lock().await.remove(&addr);
            return Err(err);
        }
    };

    let events_tx = events_tx.clone();
    let watched_devices = Arc::clone(watched_devices);
    let cancellation_token = cancellation_token.clone();
    watchers.spawn(async move {
        loop {
            let event = tokio::select! {
                () = cancellation_token.cancelled() => break,
                event = events.next() => event,
            };
            let Some(event) = event else { break };
            match event {
                bluer::DeviceEvent::PropertyChanged(DeviceProperty::Rssi(rssi)) => {
                    last_rssi = Some(rssi);
                    if last_emitted_rssi != last_rssi
                        && let Some(data) = last_data.clone()
                    {
                        emit_advertisement(addr, data, last_rssi, &events_tx);
                        last_emitted_rssi = last_rssi;
                    }
                }
                bluer::DeviceEvent::PropertyChanged(DeviceProperty::ManufacturerData(data)) => {
                    if last_data.as_ref() == Some(&data) && last_emitted_rssi == last_rssi {
                        trace!("Coalesced duplicate LE advertisement from {addr}");
                        continue;
                    }
                    last_data = Some(data.clone());
                    emit_advertisement(addr, data, last_rssi, &events_tx);
                    last_emitted_rssi = last_rssi;
                }
                _ => {}
            }
        }
        watched_devices.lock().await.remove(&addr);
    });

    Ok(())
}

fn emit_advertisement(
    address: Address,
    manufacturer_data: HashMap<u16, Vec<u8>>,
    rssi: Option<i16>,
    events_tx: &mpsc::Sender<AdvertisementEvent>,
) {
    if !manufacturer_data.contains_key(&super::APPLE_MANUFACTURER_ID) {
        return;
    }

    if let Err(error) = events_tx.try_send(AdvertisementEvent {
        address,
        manufacturer_data,
        rssi,
    }) {
        match error {
            mpsc::error::TrySendError::Full(_) => {
                debug!("Dropped LE advertisement for {address}: bounded queue is full");
            }
            mpsc::error::TrySendError::Closed(_) => {
                debug!("Dropped LE advertisement for {address}: receiver is closed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[tokio::test]
    async fn advertisement_queue_is_bounded_and_carries_rssi() {
        let (tx, mut rx) = mpsc::channel(1);
        let address = Address::from_str("11:22:33:44:55:66").expect("address");
        let data = HashMap::from([(super::super::APPLE_MANUFACTURER_ID, vec![1, 2, 3])]);

        emit_advertisement(address, data.clone(), Some(-42), &tx);
        emit_advertisement(address, data, Some(-41), &tx);

        let event = rx.recv().await.expect("first event");
        assert_eq!(event.rssi, Some(-42));
        assert!(
            rx.try_recv().is_err(),
            "second event must be dropped at capacity"
        );
    }

    #[tokio::test]
    async fn non_apple_advertisements_are_filtered_before_queueing() {
        let (tx, mut rx) = mpsc::channel(1);
        let address = Address::from_str("11:22:33:44:55:66").expect("address");
        emit_advertisement(address, HashMap::from([(1, vec![1])]), Some(-42), &tx);
        assert!(rx.try_recv().is_err());
    }
}
