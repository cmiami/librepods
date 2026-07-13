# Third-party dependency patches

## `ksni` 0.3.5

`ksni` is copied from the crates.io `ksni-0.3.5.crate` archive, whose SHA-256
is `da9eeb3f510b6148ae68f963af2c1fbb0de4d9e4e05f82813cfb319837c3ad2b`.
The upstream source is unlicensed under the Unlicense; see `ksni/UNLICENSE`.

LibrePods carries one narrow compatibility extension: the optional
`XAyatanaLabel` and `XAyatanaLabelGuide` StatusNotifierItem properties. They
let AppIndicator-compatible desktops show live left/right AirPods battery
percentages beside the tray icon. Core StatusNotifierItem hosts ignore these
additional read-only properties. The fork also removes the upstream manifest's
unused optional `futures-lite` dependency so the repository-wide unused-direct-
dependency gate remains effective.

When upgrading, replace this directory from the exact crates.io archive,
verify its checksum and license, then reapply the property additions in:

- `src/lib.rs`
- `src/dbus_interface.rs`
- `src/service.rs`
- `Cargo.toml` and `Cargo.toml.orig`

Run the workspace tests plus the vendored crate's own test suite afterward.
