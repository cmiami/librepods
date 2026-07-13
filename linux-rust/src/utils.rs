use crate::devices::enums::DeviceData;
use aes::Aes128;
use aes::cipher::{Block, BlockEncrypt, KeyInit};
use fs2::FileExt;
use iced::Theme;
use log::{error, warn};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// Returns a process-local, non-identifying label for logs. Stable Bluetooth
/// addresses and RPAs must never appear at the default INFO/WARN/ERROR levels;
/// explicit debug/LE-debug logging remains the opt-in diagnostic surface.
pub fn log_device_label(identifier: &str) -> String {
    static LABELS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    let labels = LABELS.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut labels) = labels.lock() else {
        return "device".to_string();
    };
    let next = labels.len() + 1;
    let label = *labels.entry(identifier.to_string()).or_insert(next);
    format!("device#{label}")
}

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

pub fn get_devices_path() -> PathBuf {
    let data_dir = std::env::var("XDG_DATA_HOME")
        .unwrap_or_else(|_| format!("{}/.local/share", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(data_dir)
        .join("librepods")
        .join("devices.json")
}

fn legacy_devices_path() -> PathBuf {
    PathBuf::from(
        std::env::var("HOME")
            .map(|home| format!("{home}/.local/share"))
            .unwrap_or_default(),
    )
    .join("librepods")
    .join("devices.json")
}

fn legacy_config_path(file_name: &str) -> PathBuf {
    PathBuf::from(
        std::env::var("HOME")
            .map(|home| format!("{home}/.local/share"))
            .unwrap_or_default(),
    )
    .join("librepods")
    .join(file_name)
}

fn read_json_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let contents = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&contents) {
        Ok(parsed) => Some(parsed),
        Err(err) => {
            warn!("Failed to parse JSON file {path:?}: {err}");
            None
        }
    }
}

fn ensure_private_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path)?;
    Ok(())
}

struct TempFileCleanup {
    path: PathBuf,
    armed: bool,
}

impl TempFileCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn write_string_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_directory(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("librepods.json");
    let temp_id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{}.{temp_id}.tmp", std::process::id(),));

    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&tmp_path)?;
    let mut cleanup = TempFileCleanup::new(tmp_path.clone());
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    drop(file);

    std::fs::rename(&tmp_path, path)?;
    cleanup.disarm();
    // The rename is the commit point. A directory-fsync failure cannot be
    // rolled back truthfully, so retain the committed in-memory state and log
    // that crash durability could not be confirmed.
    match std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        Ok(()) => {}
        Err(error) => warn!(
            "Settings were committed, but directory durability could not be confirmed: {error}"
        ),
    }

    Ok(())
}

fn with_store_lock<R>(
    path: &Path,
    operation: impl FnOnce() -> std::io::Result<R>,
) -> std::io::Result<R> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_directory(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store");
    let lock_path = parent.join(format!(".{file_name}.lock"));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let lock_file = options.open(lock_path)?;
    #[cfg(unix)]
    lock_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    lock_file.lock_exclusive()?;
    let result = operation();
    let unlock_result = FileExt::unlock(&lock_file);
    match (result, unlock_result) {
        (Err(error), _) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) => Err(error),
    }
}

fn migrate_if_needed(path: &PathBuf, legacy_path: &PathBuf) {
    if path.exists() || !legacy_path.exists() {
        return;
    }
    #[cfg(unix)]
    if let Err(error) =
        std::fs::set_permissions(legacy_path, std::fs::Permissions::from_mode(0o600))
    {
        error!(
            "Refusing to migrate legacy settings that could not be made private at {legacy_path:?}: {error}"
        );
        return;
    }
    if let Some(parent) = path.parent()
        && let Err(err) = ensure_private_directory(parent)
    {
        error!("Failed to create migration directory {parent:?}: {err}");
        return;
    }
    let migration = std::fs::read_to_string(legacy_path)
        .and_then(|contents| write_string_atomically(path, &contents));
    if let Err(err) = migration {
        error!("Failed to migrate settings from {legacy_path:?} to {path:?}: {err}");
        return;
    }
    if let Err(error) = std::fs::remove_file(legacy_path) {
        warn!(
            "Settings were migrated, but the private legacy copy at {legacy_path:?} could not be removed: {error}"
        );
    } else if let Some(parent) = legacy_path.parent()
        && let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all())
    {
        warn!("Legacy settings were removed, but directory durability failed: {error}");
    }
}

fn harden_existing_store(path: &Path) {
    let Some(parent) = path.parent() else { return };
    if let Err(error) = ensure_private_directory(parent) {
        warn!("Failed to harden settings directory {parent:?}: {error}");
    }
    #[cfg(unix)]
    if path.exists()
        && let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    {
        warn!("Failed to harden settings file {path:?}: {error}");
    }
}

fn devices_write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn preferences_write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn app_settings_write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn validate_devices(devices: &HashMap<String, DeviceData>) -> std::io::Result<()> {
    for (mac, device) in devices {
        let valid_mac = mac.split(':').count() == 6
            && mac
                .split(':')
                .all(|octet| octet.len() == 2 && u8::from_str_radix(octet, 16).is_ok());
        if !valid_mac {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stored device key is not a valid six-octet MAC address",
            ));
        }
        if !device.is_consistent() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stored device has information for the wrong device type",
            ));
        }
        if let Some(crate::devices::enums::DeviceInformation::AirPods(information)) =
            &device.information
        {
            for (name, key) in [
                ("IRK", information.le_keys.irk.as_str()),
                ("encryption key", information.le_keys.enc_key.as_str()),
            ] {
                if !key.is_empty()
                    && (key.len() != 32 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()))
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("stored AirPods device has an invalid {name}"),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn serialize_json<T: Serialize>(value: &T) -> std::io::Result<String> {
    serde_json::to_string(value).map_err(std::io::Error::other)
}

fn devices_cache() -> &'static RwLock<Arc<HashMap<String, DeviceData>>> {
    static DEVICES: OnceLock<RwLock<Arc<HashMap<String, DeviceData>>>> = OnceLock::new();
    DEVICES.get_or_init(|| {
        let path = get_devices_path();
        let legacy_path = legacy_devices_path();
        migrate_if_needed(&path, &legacy_path);
        harden_existing_store(&path);
        let devices = read_json_file(&path)
            .or_else(|| read_json_file(&legacy_path))
            .unwrap_or_default();
        RwLock::new(Arc::new(devices))
    })
}

pub fn load_devices() -> Arc<HashMap<String, DeviceData>> {
    devices_cache()
        .read()
        .map(|devices| Arc::clone(&devices))
        .unwrap_or_else(|_| {
            error!("Falling back to empty devices list");
            Arc::new(HashMap::new())
        })
}

/// Applies a read-modify-write transaction against the latest in-process device snapshot.
/// The cache is only published after the durable atomic rename succeeds.
pub fn update_devices<R>(
    update: impl FnOnce(&mut HashMap<String, DeviceData>) -> R,
) -> std::io::Result<R> {
    let _guard = devices_write_lock()
        .lock()
        .map_err(|_| std::io::Error::other("devices write lock poisoned"))?;
    let path = get_devices_path();
    with_store_lock(&path, || {
        let mut next =
            read_json_file(&path).unwrap_or_else(|| Arc::unwrap_or_clone(load_devices()));
        let result = update(&mut next);
        validate_devices(&next)?;
        let serialized = serialize_json(&next)?;
        write_string_atomically(&path, &serialized)?;
        let mut cached = devices_cache()
            .write()
            .map_err(|_| std::io::Error::other("devices cache lock poisoned"))?;
        *cached = Arc::new(next);
        Ok(result)
    })
}

pub fn get_preferences_path() -> PathBuf {
    let config_dir = std::env::var("XDG_CONFIG_HOME")
        .unwrap_or_else(|_| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(config_dir)
        .join("librepods")
        .join("preferences.json")
}

pub fn get_app_settings_path() -> PathBuf {
    let config_dir = std::env::var("XDG_CONFIG_HOME")
        .unwrap_or_else(|_| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(config_dir)
        .join("librepods")
        .join("app_settings.json")
}

fn app_settings_cache() -> &'static RwLock<Arc<AppSettings>> {
    static APP_SETTINGS: OnceLock<RwLock<Arc<AppSettings>>> = OnceLock::new();
    APP_SETTINGS.get_or_init(|| {
        let path = get_app_settings_path();
        let legacy_path = legacy_config_path("app_settings.json");
        migrate_if_needed(&path, &legacy_path);
        harden_existing_store(&path);
        let settings = read_json_file(&path)
            .or_else(|| read_json_file(&legacy_path))
            .unwrap_or_default();
        RwLock::new(Arc::new(settings))
    })
}

fn device_preferences_cache() -> &'static RwLock<Arc<HashMap<String, DevicePreferences>>> {
    static DEVICE_PREFERENCES: OnceLock<RwLock<Arc<HashMap<String, DevicePreferences>>>> =
        OnceLock::new();
    DEVICE_PREFERENCES.get_or_init(|| {
        let path = get_preferences_path();
        let legacy_path = legacy_config_path("preferences.json");
        migrate_if_needed(&path, &legacy_path);
        harden_existing_store(&path);
        let preferences = read_json_file(&path)
            .or_else(|| read_json_file(&legacy_path))
            .unwrap_or_default();
        RwLock::new(Arc::new(preferences))
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub theme: MyTheme,
    pub tray_text_mode: bool,
    #[serde(default)]
    pub stem_control: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: MyTheme::Dark,
            tray_text_mode: false,
            stem_control: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DevicePreferences {
    #[serde(rename = "autoConnect")]
    pub auto_connect: bool,
    #[serde(rename = "switchAudioOnConnect")]
    pub switch_audio_on_connect: bool,
}

pub fn load_app_settings() -> Arc<AppSettings> {
    app_settings_cache()
        .read()
        .map(|settings| Arc::clone(&settings))
        .unwrap_or_else(|_| {
            error!("Falling back to default app settings");
            Arc::new(AppSettings::default())
        })
}

pub fn update_app_settings<R>(update: impl FnOnce(&mut AppSettings) -> R) -> std::io::Result<R> {
    let _guard = app_settings_write_lock()
        .lock()
        .map_err(|_| std::io::Error::other("app settings write lock poisoned"))?;
    let path = get_app_settings_path();
    with_store_lock(&path, || {
        let mut next =
            read_json_file(&path).unwrap_or_else(|| Arc::unwrap_or_clone(load_app_settings()));
        let result = update(&mut next);
        let serialized = serialize_json(&next)?;
        write_string_atomically(&path, &serialized)?;
        let mut cached = app_settings_cache()
            .write()
            .map_err(|_| std::io::Error::other("app settings cache lock poisoned"))?;
        *cached = Arc::new(next);
        Ok(result)
    })
}

pub fn load_device_preferences() -> Arc<HashMap<String, DevicePreferences>> {
    device_preferences_cache()
        .read()
        .map(|preferences| Arc::clone(&preferences))
        .unwrap_or_else(|_| {
            error!("Falling back to empty device preferences");
            Arc::new(HashMap::new())
        })
}

pub fn update_device_preferences<R>(
    update: impl FnOnce(&mut HashMap<String, DevicePreferences>) -> R,
) -> std::io::Result<R> {
    let _guard = preferences_write_lock()
        .lock()
        .map_err(|_| std::io::Error::other("device preferences write lock poisoned"))?;
    let path = get_preferences_path();
    with_store_lock(&path, || {
        let mut next = read_json_file(&path)
            .unwrap_or_else(|| Arc::unwrap_or_clone(load_device_preferences()));
        let result = update(&mut next);
        let serialized = serialize_json(&next)?;
        write_string_atomically(&path, &serialized)?;
        let mut cached = device_preferences_cache()
            .write()
            .map_err(|_| std::io::Error::other("device preferences cache lock poisoned"))?;
        *cached = Arc::new(next);
        Ok(result)
    })
}

fn recent_auto_connects() -> &'static Mutex<HashMap<String, Instant>> {
    static RECENT_AUTO_CONNECTS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    RECENT_AUTO_CONNECTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn recent_connect_attempts() -> &'static Mutex<HashMap<String, Instant>> {
    static RECENT_CONNECT_ATTEMPTS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    RECENT_CONNECT_ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn mark_recent_auto_connect(mac: &str) {
    if let Ok(mut recent) = recent_auto_connects().lock() {
        recent.insert(mac.to_string(), Instant::now());
    }
}

pub fn consume_recent_auto_connect(mac: &str, max_age: Duration) -> bool {
    let Ok(mut recent) = recent_auto_connects().lock() else {
        return false;
    };

    let now = Instant::now();
    recent.retain(|_, timestamp| now.duration_since(*timestamp) <= max_age);

    match recent.get(mac).copied() {
        Some(timestamp) if now.duration_since(timestamp) <= max_age => {
            recent.remove(mac);
            true
        }
        Some(_) => {
            recent.remove(mac);
            false
        }
        None => false,
    }
}

pub fn should_throttle_connect_attempt(mac: &str, min_interval: Duration) -> bool {
    let Ok(mut attempts) = recent_connect_attempts().lock() else {
        return false;
    };

    let now = Instant::now();
    attempts.retain(|_, timestamp| now.duration_since(*timestamp) <= min_interval);

    if let Some(last_attempt) = attempts.get(mac).copied()
        && now.duration_since(last_attempt) < min_interval
    {
        return true;
    }

    attempts.insert(mac.to_string(), now);
    false
}

fn e(key: &[u8; 16], data: &[u8; 16]) -> [u8; 16] {
    let mut swapped_key = *key;
    swapped_key.reverse();
    let mut swapped_data = *data;
    swapped_data.reverse();
    let cipher = Aes128::new(&swapped_key.into());
    let mut block = Block::<Aes128>::from(swapped_data);
    cipher.encrypt_block(&mut block);
    let mut result: [u8; 16] = block.into();
    result.reverse();
    result
}

pub fn ah(k: &[u8; 16], r: &[u8; 3]) -> [u8; 3] {
    let mut r_padded = [0u8; 16];
    r_padded[..3].copy_from_slice(r);
    let encrypted = e(k, &r_padded);
    let mut hash = [0u8; 3];
    hash.copy_from_slice(&encrypted[..3]);
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum MyTheme {
    Light,
    Dark,
    Dracula,
    Nord,
    SolarizedLight,
    SolarizedDark,
    GruvboxLight,
    GruvboxDark,
    CatppuccinLatte,
    CatppuccinFrappe,
    CatppuccinMacchiato,
    CatppuccinMocha,
    TokyoNight,
    TokyoNightStorm,
    TokyoNightLight,
    KanagawaWave,
    KanagawaDragon,
    KanagawaLotus,
    Moonfly,
    Nightfly,
    Oxocarbon,
    Ferra,
}

impl std::fmt::Display for MyTheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Light => "Light",
            Self::Dark => "Dark",
            Self::Dracula => "Dracula",
            Self::Nord => "Nord",
            Self::SolarizedLight => "Solarized Light",
            Self::SolarizedDark => "Solarized Dark",
            Self::GruvboxLight => "Gruvbox Light",
            Self::GruvboxDark => "Gruvbox Dark",
            Self::CatppuccinLatte => "Catppuccin Latte",
            Self::CatppuccinFrappe => "Catppuccin Frappé",
            Self::CatppuccinMacchiato => "Catppuccin Macchiato",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::TokyoNight => "Tokyo Night",
            Self::TokyoNightStorm => "Tokyo Night Storm",
            Self::TokyoNightLight => "Tokyo Night Light",
            Self::KanagawaWave => "Kanagawa Wave",
            Self::KanagawaDragon => "Kanagawa Dragon",
            Self::KanagawaLotus => "Kanagawa Lotus",
            Self::Moonfly => "Moonfly",
            Self::Nightfly => "Nightfly",
            Self::Oxocarbon => "Oxocarbon",
            Self::Ferra => "Ferra",
        })
    }
}

impl From<MyTheme> for Theme {
    fn from(my_theme: MyTheme) -> Self {
        match my_theme {
            MyTheme::Light => Theme::Light,
            MyTheme::Dark => Theme::Dark,
            MyTheme::Dracula => Theme::Dracula,
            MyTheme::Nord => Theme::Nord,
            MyTheme::SolarizedLight => Theme::SolarizedLight,
            MyTheme::SolarizedDark => Theme::SolarizedDark,
            MyTheme::GruvboxLight => Theme::GruvboxLight,
            MyTheme::GruvboxDark => Theme::GruvboxDark,
            MyTheme::CatppuccinLatte => Theme::CatppuccinLatte,
            MyTheme::CatppuccinFrappe => Theme::CatppuccinFrappe,
            MyTheme::CatppuccinMacchiato => Theme::CatppuccinMacchiato,
            MyTheme::CatppuccinMocha => Theme::CatppuccinMocha,
            MyTheme::TokyoNight => Theme::TokyoNight,
            MyTheme::TokyoNightStorm => Theme::TokyoNightStorm,
            MyTheme::TokyoNightLight => Theme::TokyoNightLight,
            MyTheme::KanagawaWave => Theme::KanagawaWave,
            MyTheme::KanagawaDragon => Theme::KanagawaDragon,
            MyTheme::KanagawaLotus => Theme::KanagawaLotus,
            MyTheme::Moonfly => Theme::Moonfly,
            MyTheme::Nightfly => Theme::Nightfly,
            MyTheme::Oxocarbon => Theme::Oxocarbon,
            MyTheme::Ferra => Theme::Ferra,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::enums::{DeviceType, NothingAncMode};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn test_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("librepods-tests-{name}-{nanos}"))
    }

    #[test]
    fn devices_round_trip_through_disk() {
        let _guard = env_lock().lock().unwrap();
        let dir = test_dir("devices");
        unsafe { std::env::set_var("XDG_DATA_HOME", &dir) };

        let mut devices = HashMap::new();
        devices.insert(
            "AA:BB:CC:DD:EE:FF".to_string(),
            DeviceData {
                name: "Nothing Ear".to_string(),
                type_: DeviceType::Nothing,
                information: None,
            },
        );

        update_devices(|current| *current = devices).expect("save devices");
        let loaded = load_devices();

        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded
                .get("AA:BB:CC:DD:EE:FF")
                .map(|device| device.name.as_str()),
            Some("Nothing Ear")
        );

        let mut external_snapshot = Arc::unwrap_or_clone(loaded);
        external_snapshot.insert(
            "00:11:22:33:44:55".to_string(),
            DeviceData {
                name: "External writer".to_string(),
                type_: DeviceType::Nothing,
                information: None,
            },
        );
        write_string_atomically(
            &get_devices_path(),
            &serde_json::to_string(&external_snapshot).expect("serialize external snapshot"),
        )
        .expect("simulate external writer");
        update_devices(|current| {
            current.insert(
                "11:22:33:44:55:66".to_string(),
                DeviceData {
                    name: "Transactional writer".to_string(),
                    type_: DeviceType::Nothing,
                    information: None,
                },
            );
        })
        .expect("transactional update");
        let final_snapshot: HashMap<String, DeviceData> =
            read_json_file(&get_devices_path()).expect("final snapshot");
        assert_eq!(final_snapshot.len(), 3, "external update must be preserved");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_cleans_temp() {
        let dir = test_dir("atomic-write");
        std::fs::create_dir_all(&dir).expect("test dir");
        let path = dir.join("settings.json");

        write_string_atomically(&path, "{\"version\":1}").expect("first write");
        write_string_atomically(&path, "{\"version\":2}").expect("second write");

        assert_eq!(
            std::fs::read_to_string(&path).expect("read written file"),
            "{\"version\":2}"
        );
        let temp_files = std::fs::read_dir(&dir)
            .expect("read test dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(temp_files, 0);

        #[cfg(unix)]
        {
            assert_eq!(
                std::fs::metadata(&path)
                    .expect("file metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&dir)
                    .expect("dir metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uncommitted_temp_cleanup_removes_sensitive_payloads() {
        let dir = test_dir("temp-cleanup");
        std::fs::create_dir_all(&dir).expect("test dir");
        let temp = dir.join(".devices.json.secret.tmp");
        std::fs::write(&temp, "secret-key-material").expect("seed temp file");
        {
            let _cleanup = TempFileCleanup::new(temp.clone());
        }
        assert!(!temp.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn successful_migration_removes_the_legacy_secret_store() {
        let dir = test_dir("migration-success");
        let legacy = dir.join("legacy/devices.json");
        let destination = dir.join("xdg/devices.json");
        std::fs::create_dir_all(legacy.parent().expect("legacy parent"))
            .expect("create legacy parent");
        std::fs::write(&legacy, "{\"secret\":true}").expect("seed legacy store");

        migrate_if_needed(&destination, &legacy);

        assert_eq!(
            std::fs::read_to_string(&destination).expect("migrated store"),
            "{\"secret\":true}"
        );
        assert!(!legacy.exists());
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&destination)
                .expect("destination metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_migration_preserves_the_hardened_legacy_store() {
        let dir = test_dir("migration-failure");
        let legacy = dir.join("legacy/devices.json");
        let blocked_parent = dir.join("not-a-directory");
        let destination = blocked_parent.join("devices.json");
        std::fs::create_dir_all(legacy.parent().expect("legacy parent"))
            .expect("create legacy parent");
        std::fs::write(&legacy, "{\"secret\":true}").expect("seed legacy store");
        std::fs::write(&blocked_parent, "block directory creation").expect("seed blocker");

        migrate_if_needed(&destination, &legacy);

        assert_eq!(
            std::fs::read_to_string(&legacy).expect("preserved legacy store"),
            "{\"secret\":true}"
        );
        assert!(!destination.exists());
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&legacy)
                .expect("legacy metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recent_auto_connect_is_consumed_once() {
        mark_recent_auto_connect("AA:BB");

        assert!(consume_recent_auto_connect("AA:BB", Duration::from_secs(1)));
        assert!(!consume_recent_auto_connect(
            "AA:BB",
            Duration::from_secs(1)
        ));
    }

    #[test]
    fn connect_attempts_are_throttled_within_interval() {
        assert!(!should_throttle_connect_attempt(
            "11:22",
            Duration::from_millis(200)
        ));
        assert!(should_throttle_connect_attempt(
            "11:22",
            Duration::from_millis(200)
        ));
    }

    #[test]
    fn new_preferences_are_safe_by_default_but_explicit_values_survive() {
        let defaults: DevicePreferences = serde_json::from_str("{}").expect("defaults");
        assert!(!defaults.auto_connect);
        assert!(!defaults.switch_audio_on_connect);

        let explicit: DevicePreferences =
            serde_json::from_str(r#"{"autoConnect":true,"switchAudioOnConnect":true}"#)
                .expect("explicit values");
        assert!(explicit.auto_connect);
        assert!(explicit.switch_audio_on_connect);

        let app: AppSettings = serde_json::from_str("{}").expect("app defaults");
        assert!(!app.stem_control);
    }

    #[test]
    fn inconsistent_device_information_is_rejected_before_write() {
        use crate::devices::airpods::AirPodsInformation;

        let devices = HashMap::from([(
            "AA:BB:CC:DD:EE:FF".to_string(),
            DeviceData {
                name: "bad".to_string(),
                type_: DeviceType::Nothing,
                information: Some(crate::devices::enums::DeviceInformation::AirPods(
                    AirPodsInformation {
                        name: String::new(),
                        model_number: String::new(),
                        manufacturer: String::new(),
                        serial_number: String::new(),
                        version1: String::new(),
                        version2: String::new(),
                        hardware_revision: String::new(),
                        updater_identifier: String::new(),
                        left_serial_number: String::new(),
                        right_serial_number: String::new(),
                        version3: String::new(),
                        le_keys: crate::bluetooth::aacp::AirPodsLEKeys {
                            irk: String::new(),
                            enc_key: String::new(),
                        },
                    },
                )),
            },
        )]);

        assert_eq!(
            validate_devices(&devices).expect_err("mismatch").kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn device_validation_errors_do_not_disclose_stable_identifiers() {
        const SECRET_MAC: &str = "AA:BB:CC:DD:EE:FF";
        let invalid_key = HashMap::from([(
            SECRET_MAC.replace("FF", "not-an-octet"),
            DeviceData {
                name: "private device".to_string(),
                type_: DeviceType::Nothing,
                information: None,
            },
        )]);
        let error = validate_devices(&invalid_key).expect_err("invalid key");
        assert!(!error.to_string().contains("AA:BB:CC:DD:EE"));

        let invalid_type = HashMap::from([(
            SECRET_MAC.to_string(),
            DeviceData {
                name: "private device".to_string(),
                type_: DeviceType::Nothing,
                information: Some(crate::devices::enums::DeviceInformation::AirPods(
                    crate::devices::airpods::AirPodsInformation {
                        name: String::new(),
                        model_number: String::new(),
                        manufacturer: String::new(),
                        serial_number: String::new(),
                        version1: String::new(),
                        version2: String::new(),
                        hardware_revision: String::new(),
                        updater_identifier: String::new(),
                        left_serial_number: String::new(),
                        right_serial_number: String::new(),
                        version3: String::new(),
                        le_keys: crate::bluetooth::aacp::AirPodsLEKeys {
                            irk: String::new(),
                            enc_key: String::new(),
                        },
                    },
                )),
            },
        )]);
        let error = validate_devices(&invalid_type).expect_err("invalid type");
        assert!(!error.to_string().contains(SECRET_MAC));
    }

    #[test]
    fn ah_matches_known_sample() {
        let key = [0u8; 16];
        let prand = [1u8, 2u8, 3u8];

        assert_eq!(ah(&key, &prand), [0x15, 0xfe, 0x4f]);
    }

    #[test]
    fn nothing_anc_mode_conversion_covers_known_values() {
        assert!(matches!(
            NothingAncMode::from_byte(0x07),
            Some(NothingAncMode::Transparency)
        ));
        assert!(matches!(
            NothingAncMode::from_byte(0x05),
            Some(NothingAncMode::Off)
        ));
    }
}
