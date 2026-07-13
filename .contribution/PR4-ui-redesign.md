## PR Title
`feat(linux-rust): redesign UI with device management and model-specific views`

## Target Branch
`linux/rust`

## Depends On
PRs 1-3

## Body

```markdown
## Summary

Major UI refactor for the linux-rust app, adding device management and model-aware display.

### Main Window (`ui/window.rs`)
- **Device management**: Add, rename, and delete known devices from the UI
- **Device selection**: Switch between multiple connected/known devices
- **Model-specific display**: Shows correct AirPods artwork per model
- **Improved state handling**: Better device connect/disconnect flow
- **Settings panel**: Theme selection, tray options, audio routing preferences

### AirPods UI (`ui/airpods.rs`)
- Redesigned AirPods view with per-model artwork
- Improved noise control mode picker
- Battery display using the new `battery_view` component
- Listening mode and hearing aid controls

### Nothing Device UI (`ui/nothing.rs`)
- Updated Nothing device view to match new architecture

### Message System (`ui/messages.rs`, `ui/mod.rs`)
- Extended message types for device management operations
- New module exports for battery_view

## Test plan

- [ ] Build with `cargo build --release`
- [ ] Launch app — verify main window renders correctly
- [ ] Connect AirPods — verify model-specific artwork appears
- [ ] Test device management: add a device name, rename it, delete it
- [ ] Switch between devices — verify UI updates
- [ ] Change theme in settings — verify it applies and persists
- [ ] Test with no devices connected — verify empty/welcome state

## Context

Part 4 of a series building on PR #241. This is the largest PR in the series — the UI refactor ties together persistence (PR 1), model detection (PR 2), and backend improvements (PR 3).

🤖 Generated with [Claude Code](https://claude.com/claude-code)
```
