# Linux Rust release checklist

LibrePods changes Bluetooth ownership and the user's active audio route. A green
unit-test run is necessary but not sufficient for a release.

## Release blockers

- All CI jobs pass from a clean checkout on the release commit.
- Every bundled asset has documented redistribution permission; see
  [`assets/README.md`](assets/README.md).
- `cargo-deny` reports no reachable vulnerability. Every advisory exception in
  `deny.toml` is rechecked against the current dependency graph.
- The hardware matrix below has evidence recorded in the release issue.

## Prepare the version

1. Update the package version in `Cargo.toml` and refresh `Cargo.lock`.
2. Add a matching dated entry to the AppStream `<releases>` section.
3. Document user-visible Rust-port changes and migration notes. The
   `linux-v<version>` tag must exactly match the Cargo package version.
4. Run:

   ```sh
   just check
   cargo-deny check
   cargo-machete --with-metadata
   just build-appimage
   flatpak-builder --force-clean build-dir flatpak/io.github.cmiami.librepods.yaml
   ```

5. Test the AppImage and Flatpak on a clean user account. Confirm tray startup,
   window activation, headless startup, settings persistence, and clean exit.

## Hardware-in-loop matrix

Record the AirPods model/firmware, BlueZ version, desktop, audio stack, and logs
for each run. At minimum verify:

- first pairing, reconnect, rename, battery and listening-mode updates;
- visible left/right battery labels update and clear correctly on an
  Ayatana/AppIndicator-compatible tray host;
- single-, double-, and triple-stem controls where supported;
- handoff acceptance, rejection, timeout, and ownership confirmation;
- no automatic takeover for an unidentified, stale, or weak advertisement;
- A2DP setup failure and disconnect both restore the previous default sink;
- ear detection and Conversational Awareness preserve channel balance and the
  user's original volume;
- tray-host failure leaves a visible/recoverable window; and
- shutdown leaves no Bluetooth discovery session, worker task, or audio route
  owned by LibrePods.

Test at least one classic AirPods model, one AirPods Pro generation, and AirPods
Max when Max support changes. Test both PulseAudio and PipeWire-Pulse, and both
Wayland and X11 when UI or packaging changes.

## Publish

Create an annotated `linux-v<version>` tag on the verified commit. The GitHub
workflow rebuilds the locked binary and glibc-2.35 AppImage, builds and installs
the Flatpak bundle, evaluates and builds the Nix package, verifies the vendored
source archive offline, and publishes those exact artifacts. The release body
is explicitly scoped to the Linux Rust port; it does not publish another
monorepo target. Verify the attached SHA-256 checksum files after downloading a
package. Never reuse or move a published release tag.
