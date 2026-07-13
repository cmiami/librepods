## PR Title
`refactor(linux-rust): improve BLE scanning and PulseAudio reliability`

## Target Branch
`linux/rust`

## Depends On
PR 1 (device persistence)

## Body

```markdown
## Summary

Improves the Bluetooth LE scanning and PulseAudio media controller for better reliability and device management.

### BLE Improvements (`bluetooth/le.rs`)
- Refactored LE scanner with improved RPA (Resolvable Private Address) resolution
- Better encrypted BLE info parsing and device detection
- Improved auto-connect logic using device preferences from the persistence layer
- Cleaner error handling throughout

### Media Controller (`media_controller.rs`)
- More robust PulseAudio sink management with proper error recovery
- Extends #443 (prevent pulseaudio panic) with additional safety guards
- Better A2DP profile activation and audio routing
- Improved conversational awareness volume adjustment
- Auto-switch audio sink on device connect (uses app settings)

### Protocol Fixes
- Minor AACP protocol handling improvements (`bluetooth/aacp.rs`)
- ATT handle cleanup (`bluetooth/att.rs`)
- Removed unused manager code (`bluetooth/managers.rs`)

## Test plan

- [ ] Build and run `cargo clippy` — clean
- [ ] Connect AirPods via Bluetooth — verify stable connection
- [ ] Verify audio automatically routes to AirPods on connect
- [ ] Test noise control mode switching — no crashes
- [ ] Remove/reinsert earbuds — verify ear detection triggers play/pause
- [ ] Test with PulseAudio edge cases (no default sink, sink switching)

## Context

Part 3 of a series building on PR #241. Improves backend reliability that the UI redesign (PR 4) depends on.

🤖 Generated with [Claude Code](https://claude.com/claude-code)
```
