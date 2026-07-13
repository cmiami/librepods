use crate::ui::messages::BluetoothUIMessage;
use std::fs::Permissions;
use std::hash::Hasher;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

const OPEN_MESSAGE: &[u8] = b"OPEN";
const WAKE_MESSAGE: &[u8] = b"WAKE";
// Linux reserves 108 bytes for `sockaddr_un.sun_path`, including its trailing NUL.
// Leave a little room so this remains portable across Unix implementations.
const MAX_SOCKET_PATH_BYTES: usize = 100;

pub fn socket_path() -> PathBuf {
    let preferred = if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(runtime_dir)
            .join("librepods")
            .join("librepods.sock")
    } else {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join(".cache")
            .join("librepods")
            .join("runtime")
            .join("librepods.sock")
    };

    bounded_socket_path(preferred)
}

fn bounded_socket_path(preferred: PathBuf) -> PathBuf {
    if preferred.as_os_str().as_bytes().len() < MAX_SOCKET_PATH_BYTES {
        return preferred;
    }

    // Long Nix/build paths can exceed `sun_path`. Hash the complete preferred
    // path so the listener and subsequent invocations select the same short,
    // private runtime directory without exposing the original path.
    let mut hasher = StablePathHasher::default();
    hasher.write(preferred.as_os_str().as_bytes());
    PathBuf::from("/tmp")
        .join(format!("librepods-runtime-{:016x}", hasher.finish()))
        .join("librepods.sock")
}

#[derive(Default)]
struct StablePathHasher(u64);

impl Hasher for StablePathHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        // FNV-1a is sufficient here: this is a stable path abbreviation, not a
        // cryptographic identity or authorization boundary.
        let mut hash = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}

pub fn request_open() -> io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    socket.connect(socket_path())?;
    let sent = socket.send(OPEN_MESSAGE)?;
    if sent != OPEN_MESSAGE.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "incomplete activation message",
        ));
    }
    Ok(())
}

pub struct ActivationListener {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ActivationListener {
    pub fn start(ui_tx: UnboundedSender<BluetoothUIMessage>) -> io::Result<Self> {
        Self::start_at(socket_path(), ui_tx)
    }

    fn start_at(path: PathBuf, ui_tx: UnboundedSender<BluetoothUIMessage>) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("activation socket has no parent directory"))?;
        std::fs::create_dir_all(parent)?;
        if std::fs::symlink_metadata(parent)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "activation socket directory must not be a symbolic link",
            ));
        }
        // This also fails closed when a different user pre-created the hashed
        // fallback directory: only its owner can chmod it.
        std::fs::set_permissions(parent, Permissions::from_mode(0o700))?;

        remove_stale_socket(&path)?;
        let socket = UnixDatagram::bind(&path)?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        socket.set_read_timeout(Some(Duration::from_millis(250)))?;

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("librepods-activation".to_string())
            .spawn(move || {
                let mut buffer = [0_u8; 16];
                while !thread_stop.load(Ordering::Acquire) {
                    match socket.recv(&mut buffer) {
                        Ok(size) if &buffer[..size] == OPEN_MESSAGE => {
                            let _ = ui_tx.send(BluetoothUIMessage::OpenApp);
                        }
                        Ok(_) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            path,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ActivationListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(socket) = UnixDatagram::unbound()
            && socket.connect(&self.path).is_ok()
        {
            let _ = socket.send(WAKE_MESSAGE);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{ActivationListener, MAX_SOCKET_PATH_BYTES, OPEN_MESSAGE, bounded_socket_path};
    use crate::ui::messages::BluetoothUIMessage;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::sync::mpsc::unbounded_channel;

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn a_second_instance_can_request_the_window() {
        let test_dir = std::path::PathBuf::from("/tmp").join(format!(
            "lp-act-{}-{}",
            std::process::id(),
            TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let socket_path = test_dir.join("app.sock");
        let (ui_tx, mut ui_rx) = unbounded_channel();
        let listener = ActivationListener::start_at(socket_path.clone(), ui_tx).unwrap();

        let client = UnixDatagram::unbound().unwrap();
        client.connect(&socket_path).unwrap();
        client.send(OPEN_MESSAGE).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            if matches!(ui_rx.try_recv(), Ok(BluetoothUIMessage::OpenApp)) {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }

        drop(listener);
        assert!(!socket_path.exists());
        let _ = std::fs::remove_dir_all(test_dir);
    }

    #[test]
    fn long_runtime_paths_use_a_stable_bounded_fallback() {
        let preferred = std::path::PathBuf::from("/very-long-runtime-directory")
            .join("segment".repeat(32))
            .join("librepods.sock");

        let first = bounded_socket_path(preferred.clone());
        let second = bounded_socket_path(preferred);

        assert_eq!(first, second);
        assert!(
            first
                .to_string_lossy()
                .starts_with("/tmp/librepods-runtime-")
        );
        assert!(first.as_os_str().as_bytes().len() < MAX_SOCKET_PATH_BYTES);
    }
}
