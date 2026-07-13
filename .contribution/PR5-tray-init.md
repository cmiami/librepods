## PR Title
`feat(linux-rust): enhanced tray integration and app initialization`

## Target Branch
`linux/rust`

## Depends On
PRs 1-4

## Body

```markdown
## Summary

Improves system tray integration and application startup for the linux-rust app.

### Tray (`ui/tray.rs`)
- Enhanced tray icon with per-model battery display
- Improved tray menu with device-specific actions
- Better icon generation at multiple resolutions
- Tray text mode option (show/hide battery percentage text)

### App Initialization (`main.rs`)
- Refactored logging system using `env_logger::Builder` (replaces string concat)
- Improved async runtime creation with better error handling
- `wait_for_airpods_ready()` polling for reliable device initialization
- Cleaner CLI argument processing

### Device Initialization (`devices/airpods.rs`, `devices/nothing.rs`, `devices/mod.rs`)
- Improved AirPods initialization sequence (handshake → features → notifications → keys)
- Better device ready detection
- Module re-exports for model_map

## Test plan

- [ ] Build with `cargo build --release`
- [ ] Launch with `--start-minimized` — verify app starts in tray
- [ ] Verify tray icon shows battery levels after connecting
- [ ] Test tray menu — noise control mode switching works
- [ ] Launch with `--debug` — verify structured log output
- [ ] Verify `--version` prints correct version
- [ ] Connect/disconnect device — tray updates accordingly

## Context

Final PR in a 5-part series building on PR #241. Ties together all previous improvements into a polished user experience.

🤖 Generated with [Claude Code](https://claude.com/claude-code)
```
