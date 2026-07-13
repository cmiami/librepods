# Contribution Strategy for LibrePods Linux-Rust

## Situation Analysis

- **PR #241** ("Add new linux app") is a **draft PR by the maintainer (kavishdevar)** targeting `main` from `linux/rust`
- The `linux/rust` branch has **54 commits** with contributions from multiple people
- We have **+3,072 / -2,270 lines of uncommitted changes** across 19 modified files + 4 new files/directories
- The maintainer has **paused development until May 17, 2026** (JEE exam)
- There are **22 open PRs** already waiting for review
- Other contributors have successfully merged PRs into `linux/rust` (e.g. #371, #443, #447)

## Recommended Approach

### Target Branch: `linux/rust` (NOT `main`)

PRs should target the `linux/rust` branch, since:
- That's where all linux-rust development happens
- PR #241 will eventually merge `linux/rust` → `main`
- Other contributors (#371, #443, #447) have already done this

### Split Into Focused PRs

A single 3,000+ line PR is unreviewable, especially for a paused maintainer. Split into **5 logical PRs** ordered by dependency (each builds on the previous):

## PR Plan

### PR 1: `feat(linux-rust): add device persistence and settings system`
**Files:** `utils.rs`, `devices/enums.rs`, `Cargo.toml`, `Cargo.lock`
**Scope:** ~400 lines
- Device persistence to disk (load/save JSON)
- Legacy config migration from old paths
- Per-device preferences (auto-connect settings)
- App-wide settings (theme, tray text mode, auto-switch audio)
- Auto-connect throttling with `consume_recent_auto_connect()`
- Tests included

**Why first:** This is foundational infrastructure that other PRs depend on.

### PR 2: `feat(linux-rust): add AirPods model detection and artwork`
**Files:** `devices/model_map.rs` (new), `ui/battery_view.rs` (new), `assets/airpods/*` (new), `assets/pod.png` (new)
**Scope:** ~400 lines + image assets
- AirPodsModel enum with model number mapping
- Per-model artwork loading (buds + case PNGs for AirPods 1-4, Pro 1-3)
- Battery view widget with image trimming and charging indicator
- Image cache with OnceLock for efficiency

**Why second:** Provides the model/artwork system used by UI PRs.

### PR 3: `refactor(linux-rust): improve BLE scanning and media controller`
**Files:** `bluetooth/le.rs`, `bluetooth/managers.rs`, `bluetooth/aacp.rs`, `bluetooth/att.rs`, `media_controller.rs`
**Scope:** ~1,200 lines
- Refactored LE scanner with better RPA resolution
- Improved PulseAudio sink management and error recovery
- Prevent pulseaudio panic from crashing app (extends #443)
- Better auto-connect and device switching logic
- Minor AACP/ATT protocol fixes

**Why third:** Backend improvements that the UI layer consumes.

### PR 4: `feat(linux-rust): redesign UI with model-specific views`
**Files:** `ui/window.rs`, `ui/airpods.rs`, `ui/nothing.rs`, `ui/messages.rs`, `ui/mod.rs`
**Scope:** ~1,200 lines
- Refactored main window with device management (add/rename/delete)
- Model-specific AirPods artwork in UI
- Improved device selection and state display
- Updated message routing for new features

**Why fourth:** Depends on persistence (PR1), models (PR2), and backend (PR3).

### PR 5: `feat(linux-rust): enhanced tray and app initialization`
**Files:** `ui/tray.rs`, `main.rs`, `devices/airpods.rs`, `devices/nothing.rs`, `devices/mod.rs`
**Scope:** ~500 lines
- Enhanced tray icon with per-model battery display
- Improved app initialization with `wait_for_airpods_ready()` polling
- Refactored logging with `env_logger::Builder`
- Device initialization improvements

**Why last:** Ties everything together.

## Before Submitting

### Code Quality Fixes Needed
1. **Remove panics in `att.rs` lines 46-47** — return `Result` instead
2. **Add `.expect()` messages** to bare `.unwrap()` calls in `le.rs` and `aacp.rs`
3. **Run `cargo clippy`** on each PR branch to ensure zero warnings
4. **Run `cargo test`** — all 6 tests currently pass

### Etiquette
- Each PR should have a clear description of what changed and why
- Reference PR #241 in each PR description for context
- Mark PRs as targeting `linux/rust` branch
- Keep each PR self-contained and independently reviewable
- Don't rush — the maintainer is paused, so quality > speed
- Enable "allow maintainer edits" on all PRs

## Fork Setup

```bash
# Fork on GitHub first, then:
git remote add myfork git@github.com:YOUR_USERNAME/librepods.git
git fetch myfork

# Create branches from current linux/rust state
git checkout pr-241-linux-rust
git checkout -b pr/device-persistence
# ... stage only relevant files, commit, push to fork
git push myfork pr/device-persistence

# Repeat for each PR branch
```
