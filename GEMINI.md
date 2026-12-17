# LIFX Neon Flex DJ Sync

Low-latency lighting controller syncing a **5m LIFX Neon Flex** (60 addressable zones) to DJ sets in **Rekordbox** with a **Pioneer DDJ-400** on **macOS**.

## Stack & Protocols
- **Language / UI:** Rust with `eframe`/`egui`.
- **Lighting Transport:** LIFX LAN Protocol over UDP (`56700`), using `SetExtendedColorZones` (packet `510`) for single-packet 60-zone updates and `SetWaveform` (packet `103`) where needed. Live frames use `ack_required = false` and `res_required = false`, paced within the device's ~20–30 Hz UDP budget with priority preemption for beats and manual overrides.

## Key Constraints
- **Tempo slider must remain usable:** Do not depend on Rekordbox's native Ableton Link mode (it locks out the DDJ-400 hardware tempo slider). Timing sources are `rkbx_link` (Ableton Link + OSC), internal tap/nudge clock, and audio-derived beat tracking.
- **User owns all creative output:** Do not prescribe or hardcode colors, patterns, animations, or visual timings. Build programmable/configurable primitives (`[Hsbk; 60]` frame buffers, parameterized scene/override slots, and input/signal hooks) so the user has full creative control.

## Plan & Show Rules
- See `PLAN.md` for the ordered ticket list (`T8`–`T12`). When a ticket is completed, remove it completely from `PLAN.md` and update the Codebase Map below if public handles or modules changed.
- **Always keep `SHOW_RULES.md` up to date** whenever custom lighting, mixer, zone layout, or phrase-automation behaviors are added or modified.

## Codebase Map (Read `mod.rs` / `pub` signatures first; skip `#[cfg(test)]` blocks unless editing tests)
- `src/types.rs` (`src/lib.rs` re-exports): `Hsbk`, `ZoneFrame` (`ZONE_COUNT = 60`), `ClockSourceKind`, `ClockState` (`ClockSnapshot`), `PhraseState`, `AudioSignals`, `ShowState`, `Action`.
- `src/error.rs`: `LightsError`, `Result<T>`.
- `src/config/mod.rs`: `AppConfig` (`osc_port`, `osc_forward_beat_triggers`, `midi_port`, TOML load/save).
- `src/lifx/mod.rs`: `discovery` (`discover_devices`, `select_primary_device`, `DiscoveredDevice`), `protocol` (`SetExtendedColorZones`, `LifxTarget`, `MacAddress`, `encode_zone_frame_into`), `pacer` (`FramePacer`, `PacerHandle`, `PacerConfig`, `PacerTelemetry`, `FramePriority`, `PacketTransport`, `SwitchableUdpTransport`, `SwitchableTransportHandle`).
- `src/clock/mod.rs`: `ClockSource`, `ClockManager`, `SharedClock`, `InternalClock` (`internal.rs`), `AbletonLinkClock` (`link.rs`).
- `src/engine/mod.rs`: `Scene`, `Effect`, `RenderContext`, `BandSplitScene`, `BlankScene`, `SolidTestScene`, `ZoneIndexTestScene` (`scene.rs`); `RuleScene`, `RuleEffect`, `RuleSpec` (`rules.rs`); `Compositor`, `ModulationSlot`, `OverrideSlot` (`compositor.rs`); `RenderCore`, `RenderEngine`, `RenderEngineHandle`, `RenderTelemetry` (`runner.rs`).
- `src/input/mod.rs`: `KeyCode`, `KeyModifiers`, `KeyChord`, `KeyEvent`, `KeyBinding`, `KeyMap` (`keyboard.rs`); `MidiMessage`, `MidiNoteKey`, `MidiCcKey`, `MidiControl`, `MidiNoteBinding`, `MidiMap`, `MidiInputService`, `MidiHandle`, `MidiLearnTarget`, `install_default_midimap`, `list_midi_ports` (`midi.rs`); `ActionRouter`, `ContinuousTarget`, `HookTrigger`, `ActionOutcome`, `ActionRouterTelemetry` (`router.rs`); `OscProcessor`, `OscReceiver`, `OscReceiverHandle`, `OscReceiverConfig`, `OscTelemetry`, `OscDatagramSource` (`osc.rs`).
- `docs/ddj400_midi_macos.md`: Pioneer DDJ-400 CoreMIDI behavior alongside Rekordbox, Sampler top-row mapping, and fallback/MIDI Learn guide.
- `docs/rkbx_link_macos.md`: `rkbx_link` macOS setup, entitlements/offsets caveats, and OSC address/hook reference.
- `src/ui/mod.rs`: `LightsApp`, `TriggerPad`, `PadMode`, `PadActionKind`, `default_trigger_pads`, `install_default_keymap` (`app.rs`); `hsbk_to_color32`, `zone_frame_to_colors` (`color.rs`); `DeviceController`, `ConnectionState` (`controller.rs`); `dispatch_egui_keyboard` (`keys.rs`).
- `src/audio/mod.rs`: `FftAnalyzer`, `AudioAnalyzerConfig`, `FrequencyBand`, `SmoothingConfig`, `AgcConfig`, `AgcMode`, `OnsetConfig`, `AudioAnalysisFrame` (`analyzer.rs`); `AudioCaptureService`, `AudioHandle`, `AudioCaptureStatus`, `AudioInputDeviceInfo`, `AudioServiceState`, `AudioTelemetry`, `list_input_devices` (`capture.rs`).
- `src/main.rs`: CLI (`ui` / default `eframe` window, `discover`, `set-color`).

## Testing Notes
- In sandboxed environments (no real UDP/LAN sockets), run `cargo clippy --all-targets` and skip the 3 live-socket tests:
  `cargo test --lib -- --skip link_client_syncs_tempo_and_transport_from_external_peer --skip discover_devices_detects_mock_60_zone_neon_flex --skip connected_udp_socket_sends_valid_extended_color_zones_packets`
- Use `MockTransport` (as in `src/engine/runner.rs` and `tests/action_router_integration.rs`) for new async engine/pacer tests so they run offline.
