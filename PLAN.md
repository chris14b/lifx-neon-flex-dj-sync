# LIFX Neon Flex DJ Sync — Implementation Plan

See `GEMINI.md` for project context, Codebase Map, constraints, and sandbox test commands. Remove each ticket completely from this document once completed and keep the Codebase Map in `GEMINI.md` up to date.

> **Session Tip:** Check each ticket's **Touchpoints** first rather than scanning unrelated modules. Tickets with overlapping Touchpoints (e.g., `T7` + `T8`) can share a session (use `/compact` if context grows large).

## Tickets

### T11 — Configuration Persistence & User Authoring Schema
- **Depends on:** T7, T8, T9, T10
- **Touchpoints:** `src/config/mod.rs`, `RuleSpec` / `RuleScene` / `RuleEffect` (`src/engine/rules.rs`), `KeyMap` (`src/input/keyboard.rs`), MIDI/OSC/audio configs, `src/ui/` (load/save UI)
- **Goal:** Persist all user bindings, device settings, audio band definitions, and user-authored scene/override configurations in clean config files.
- **Scope:**
  - Define versioned TOML/JSON config schemas for: cached LIFX device IP/MAC, pacer rate limits, keyboard/MIDI/OSC bindings, audio band definitions, and user-authored scene/override slots.
  - Implement load/save from the UI and optional file-watch hot-reload so the user can iterate on their custom lighting definitions without restarting the app.
- **Verify:** `cargo clippy --all-targets` + config roundtrip & hot-reload tests (`cargo test --lib config`).
- **Done When:** Restarting the app restores all hardware, MIDI, OSC, audio, and user scene configurations intact, and edits to the config file reload cleanly.

---

### T12 — End-to-End Latency Profiling & Live Set Stress Test
- **Depends on:** T11
- **Touchpoints:** `src/input/`, `src/engine/runner.rs`, `src/lifx/pacer.rs`, `src/audio/`, `README.md`
- **Goal:** Measure and tune real-world end-to-end latency and Wi-Fi stability using the full DJ setup.
- **Scope:**
  - Add timestamped latency instrumentation across key paths: MIDI-to-UDP, Key-to-UDP, Link-phase-to-UDP, `rkbx_link`-OSC-to-UDP, and Audio-to-UDP.
  - Run a sustained stress test with Rekordbox + DDJ-400 + 5m LIFX Neon Flex (rapid tempo slider sweeps, continuous audio playback, repeated rapid momentary overrides).
  - Tune audio buffer sizes, FFT hop size, and T3 pacer guard intervals based on measured packet loss/jitter on the target Wi-Fi network.
  - Document optimal macOS/Wi-Fi/Rekordbox operating checklist in the repository `README.md`.
- **Verify:** End-to-end latency benchmark & sustained live-hardware soak test.
- **Done When:** Measured software pipeline latency (input/beat event to UDP send) is verified consistently low, no firmware buffer stalls occur under rapid triggering, and the operating checklist is documented.
