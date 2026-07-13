## PR Title
`feat(linux-rust): add AirPods model detection and per-model artwork`

## Target Branch
`linux/rust`

## Depends On
PR 1 (device persistence)

## Body

```markdown
## Summary

Adds AirPods model identification and per-model artwork display to the linux-rust app.

- **AirPodsModel enum**: Maps Apple model numbers to human-readable names (AirPods 1-4, Pro 1-3)
- **Per-model assets**: Separate buds and case PNG artwork for each AirPods generation
- **Battery view widget**: Dedicated `battery_view` module with:
  - Transparent pixel trimming for clean image display
  - Charging indicator overlay (⚡)
  - Component-level battery display (left bud, right bud, case)
  - Image handle caching via `OnceLock` for performance
- **Generic fallback**: `pod.png` used when model is unrecognized

## Test plan

- [ ] Build with `cargo build --release`
- [ ] Connect different AirPods models — verify correct artwork displays
- [ ] Verify battery percentages and charging indicators render correctly
- [ ] Check that unknown models gracefully fall back to generic artwork

## Context

Part 2 of a series building on PR #241. Depends on device persistence (PR 1) for model data storage.

🤖 Generated with [Claude Code](https://claude.com/claude-code)
```
