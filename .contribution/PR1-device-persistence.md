## PR Title
`feat(linux-rust): add device persistence and settings system`

## Target Branch
`linux/rust`

## Body

```markdown
## Summary

Adds a persistent device and settings system to the linux-rust app, building on the foundation in PR #241.

- **Device persistence**: Save/load known devices to `$XDG_DATA_HOME/librepods/devices.json` with in-memory cache (RwLock + OnceLock)
- **Legacy migration**: Automatically migrates config from old `~/.local/share/librepods/` paths to XDG-compliant locations
- **Per-device preferences**: Auto-connect toggle per device stored alongside device data
- **App-wide settings**: Theme selection, tray text mode, auto-switch audio sink — persisted to `settings.json`
- **Auto-connect throttling**: Prevents rapid reconnection storms with `consume_recent_auto_connect()` using timestamp tracking
- **Noise control mode mapping**: `ANCMode` ↔ `AirPodsNoiseControlMode` conversion utilities

All new utility code includes unit tests (5 tests covering persistence, ANC conversion, crypto, and throttling).

## Test plan

- [ ] Build with `cargo build --release` — no errors or warnings
- [ ] Run `cargo test` — all tests pass
- [ ] Run `cargo clippy` — clean
- [ ] Launch app, connect a device, close and reopen — device persists
- [ ] Change settings (theme, tray mode) — persists across restart
- [ ] Verify XDG path compliance: data goes to `$XDG_DATA_HOME/librepods/`

## Context

Part of a series of PRs contributing improvements developed on top of PR #241.
This is the foundational PR — subsequent PRs for model detection, BLE improvements, UI redesign, and tray enhancements build on this.

🤖 Generated with [Claude Code](https://claude.com/claude-code)
```
