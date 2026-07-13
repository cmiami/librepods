# LibrePods for Linux (Rust)

> **Unofficial fork:** This Rust port is maintained independently by cmiami.
> It is not affiliated with or endorsed by the official LibrePods project or
> its maintainers. The artwork in `assets/source` is original to this fork and
> is not the official LibrePods logo.

This application integrates AirPods controls, battery status, ear detection,
media controls, and audio handoff with Linux desktops. Bluetooth and audio
behavior varies by AirPods generation, BlueZ version, adapter, and sound stack;
hardware validation is required before a release.

## Requirements

- Rust 1.88 or newer;
- BlueZ with a working system D-Bus service;
- PulseAudio or PipeWire's PulseAudio compatibility layer;
- `pactl` on `PATH`; and
- D-Bus development headers and `pkg-config` when building from source.

On Debian or Ubuntu, the native build packages are:

```sh
sudo apt-get install appstream dbus desktop-file-utils just libdbus-1-dev pkg-config
```

## Build and validate

```sh
cargo build --release --locked
just check
```

`just check` runs formatting, warnings-as-errors Clippy, all-target tests, and
desktop/AppStream validation. CI additionally audits RustSec advisories,
dependency licenses and dependency sources with `cargo-deny`.

Run `target/release/librepods --help` for tray, headless, logging, and Bluetooth
advertisement-source options. Debug Bluetooth logs can expose device metadata;
only enable them while troubleshooting and review logs before sharing them.
On Ayatana/AppIndicator-compatible tray hosts, a connected device also shows a
live `L82% R67%`-style left/right battery label beside the icon. Other
StatusNotifierItem hosts still receive the battery-aware icon and full
left/right/case tooltip.
AirPods LE proximity payloads are encrypted but do not include an integrity
tag, so decrypting their private battery block is not sender authentication.
Automatic connection is off by default and additionally requires explicit
per-device opt-in, a remembered address or IRK/RPA match, a saved encryption
key, in-ear status, and a nearby RSSI; the paired classic-Bluetooth connection
performs authentication.

## Packages

- `just build-appimage` creates `dist/librepods-x86_64.AppImage`. The recipe
  requires pinned `linuxdeploy` and `appimagetool` executables on `PATH`,
  `PATCHELF` pointing to a pinned patchelf 0.19.1 executable, and
  `APPIMAGE_RUNTIME_FILE` pointing to a checksum-verified type-2 runtime. CI is
  the reference for the pinned downloads and checksums. CI builds on Ubuntu
  22.04 (glibc 2.35) so the binary does not inherit a newer runner baseline.
- See [`flatpak/README.md`](flatpak/README.md) for the offline Flatpak build,
  repository export, and single-file bundle.
- `just tarball <version>` creates and verifies a deterministic, vendored source
  archive from a clean committed tree. Verification runs the full test suite
  and release build frozen and offline from the archive.
- `nix build` creates a desktop-complete package with the launcher, raster and
  scalable icons, AppStream metadata, and license.

CI publishes SHA-256 checksum files beside each downloadable package.

Artwork provenance and its reproducible render workflow are documented in
[`assets/README.md`](assets/README.md).

AirPods, AirPods Pro, and AirPods Max are trademarks of Apple Inc. This
software is not affiliated with or endorsed by Apple Inc.
