# Flatpak packaging

The manifest builds the currently checked-out `linux-rust` directory. Cargo
dependencies are downloaded by Flatpak from checksummed crates.io archives and
the Rust build itself runs frozen and offline.

Refresh the generated source list whenever `Cargo.lock` changes:

```sh
just flatpak-sources
git diff --check
```

Build, export, and bundle locally from this directory with:

```sh
flatpak remote-add --user --if-not-exists flathub \
  https://flathub.org/repo/flathub.flatpakrepo
flatpak-builder --user --force-clean --disable-rofiles-fuse \
  --install-deps-from=flathub --default-branch=stable \
  --repo=repo build-dir flatpak/io.github.cmiami.librepods.yaml
flatpak build-bundle repo dist/io.github.cmiami.librepods.flatpak \
  io.github.cmiami.librepods stable
```

The runtime permissions are intentionally limited to:

- Wayland or fallback X11 for the window, with shared IPC required by X11;
- the PulseAudio socket for routing and volume control;
- BlueZ on the system bus and the Flatpak Bluetooth device allowance;
- the host network namespace, which Flatpak requires for direct
  `AF_BLUETOOTH` sockets (LibrePods contains no IP-network client or server);
- MPRIS player names for playback integration; and
- StatusNotifierItem names for the tray icon.

The application does not receive unrestricted session-bus access. Flatpak's
Bluetooth design necessarily grants the network namespace together with the
Bluetooth feature; this is a sandbox permission, not an application networking
feature. Build-time crates.io traffic is handled by Flatpak before the
sandboxed Cargo build and is verified against `Cargo.lock` checksums.

Inside Flatpak, the tray registers with its unique D-Bus connection name rather
than trying to own a process-derived `org.kde.StatusNotifierItem-*` name. The
manifest therefore only grants access to the StatusNotifierWatcher service.
