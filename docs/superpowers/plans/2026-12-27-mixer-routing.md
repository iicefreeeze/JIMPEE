# Mixer Routing Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make every mixer routing control work, or say clearly that it is inactive.

**Architecture:** A new pure module `routing.rs` turns (config, devices, APO state) into an
`EnginePlan`. The engine executes it, the background worker compares plans and applies per-app
outputs and volumes, and the UI displays it.

**Tech Stack:** Rust 2021, `windows` 0.58, `egui` 0.31.

**Spec:** `docs/superpowers/specs/2026-12-27-mixer-routing-design.md`

## Global Constraints
- CI: `cargo fmt --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, tests.
- No new dependency. UI copy stays in English. Old config files must still load.

## Review Focus
- Saved headset absent at start, back later → plan falls back, then selects it again (Task 1).
- Windows default output is the cable → JIMPEE does not follow it (Task 1).
- Same device chosen for two channels, or equal to Master → one stream only (Task 2).
- An app refuses the move → one attempt per process, no retry loop (Task 3).
- User unassigns an app that was pinned → released once (Task 3).

### Task 1: Routing plan
**Files:** create `crates/audio-windows/src/routing.rs`; modify `crates/audio-core/src/model.rs`,
`crates/audio-windows/src/{devices,driver_setup,lib}.rs`.
**Produces:** `EndpointTarget { id, follow_default }`; `EnginePlan { virtual_map, channel_outputs,
personal, stream_out, mic_in }` with `resolve(&JimpeeConfig, &[AudioDeviceInfo], bool) -> Self` and
`same_routing(&self, &Self) -> bool`; `resolve_virtual_endpoints(&JimpeeConfig, &[AudioDeviceInfo], bool)`;
`JimpeeConfig::bind_virtual_endpoint(&str, Option<ChannelId>)`; `driver_status_from(&JimpeeConfig, &[AudioDeviceInfo], bool)`.
- [ ] Tests for explicit binding, APO rule, reserved devices, fallback and return of a saved device, virtual default, `same_routing`
- [ ] Implement, run, commit

### Task 2: Engine executes the plan
**Files:** modify `crates/audio-windows/src/engine.rs`, `routing.rs`.
**Produces:** `assign_output_buses(&EnginePlan) -> OutputBuses { devices, by_channel }` (bus 0 = Master);
`AudioEngine::plan()`, `AudioEngine::device_changes() -> DeviceChangeCounter`.
- [ ] Tests for bus sharing and Master de-duplication
- [ ] One render stream per extra bus; never follow a virtual Windows default; commit

### Task 3: Apps follow their channel
**Files:** modify `routing.rs`, `sessions.rs`, `policy.rs`, `crates/jimpee-app/src/main.rs`.
**Produces:** `AppRouter::plan(...) -> Vec<AppRouteAction>`, `sync_new_session_volumes`,
`clear_process_audio_endpoint`.
- [ ] Tests for move, release, single attempt, user choices kept
- [ ] Session worker applies outputs and new-session volumes, also in tray; device refresh; release on quit; commit

### Task 4: UI and docs
**Files:** modify `channel_dsp_view.rs`, `settings_modal.rs`, `setup_view.rs`, `main.rs`, `README.md`, `driver/README.md`.
- [ ] "Inactive" banner, cable → channel selector, corrected Discord advice, README; screenshots; commit
