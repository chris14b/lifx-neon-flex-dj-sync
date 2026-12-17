# LIFX Neon Flex DJ Sync

Low-latency lighting controller syncing a **5m LIFX Neon Flex** (60 addressable zones) to **Rekordbox** with a **Pioneer DDJ-400** on **macOS**.

## Quick Start

### Option 1: One-Command Terminal Startup (Recommended)
1. Make sure **Rekordbox** is already open with a track loaded (re-signed with `get-task-allow` — see [docs/rkbx_link_macos.md](docs/rkbx_link_macos.md)).
2. Run:
   ```sh
   ./scripts/start.sh
   ```
   This checks if `rkbx_link` is running, starts `sudo ~/Tools/rkbx_link/target/release/rkbx_link` in the background if needed, runs `cargo run --release`, and stops `rkbx_link` when you exit.

---

### Option 2: Manual Startup (Two Terminals)
1. **Open Rekordbox** (do **not** enable Rekordbox's built-in Ableton Link mode, which locks out the DDJ-400 tempo sliders).
2. **Start `rkbx_link`** (requires `sudo` on macOS for `task_for_pid()`):
   ```sh
   cd ~/Tools/rkbx_link
   sudo ./target/release/rkbx_link
   ```
3. **Start the lighting controller:**
   ```sh
   cargo run --release
   ```

---

## Documentation
- [SHOW_RULES.md](SHOW_RULES.md) — Scene slots (`Basic Warm White Strip`, `Passthrough`, `Transition`, `Music`), active deck election, phrase release/brightness, and chorus automation.
- [docs/rkbx_link_macos.md](docs/rkbx_link_macos.md) — `rkbx_link` macOS setup, Rekordbox re-signing, offsets, and OSC config.
- [docs/ddj400_midi_macos.md](docs/ddj400_midi_macos.md) — Pioneer DDJ-400 CoreMIDI mapping alongside Rekordbox.
