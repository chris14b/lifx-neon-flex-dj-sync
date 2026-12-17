# Show & Lighting Rules

Living reference of all custom lighting, mixer, and phrase-automation behaviors implemented in `lights`.

---

## 1. Active Deck Election (`Bass → Fader → RB Master`)
Implemented in `src/engine/runner.rs` (`DeckElectionState`), `src/input/midi.rs`, and `src/input/osc.rs`.

When mixing with a **Pioneer DDJ-400** over CoreMIDI, the active deck driving phrases and rules is elected automatically before Rekordbox flips its Master flag:
1. **Solo Audible Deck:** If one deck's effective fader (`channel_fader × crossfader_weight`) is `> 15%` and the other is `<= 10%`, the audible deck wins immediately.
2. **Bass EQ (Primary during blends):** Compares DDJ-400 Low EQ (`Ch 1/2 CC 15`) with an `8%` deadband.
3. **Channel / Crossfader (Fallback):** If Bass EQ is tied, compares effective faders (`Ch 1/2 CC 19` × `Ch 7 CC 31`) with an `8%` deadband.
4. **Rekordbox Master Deck (Final Fallback):** Used when both Bass and Faders are tied, or when no DDJ-400 MIDI is connected.

> **Note:** Per-deck early switching requires `rkbx_link` to send `/deck/1/...` and `/deck/2/...` OSC messages; otherwise `OscProcessor` uses `/master/...`.

---

## 2. Phrase Normalization
Implemented in `src/config/mod.rs` (`PhraseCategory::from_label`).

Incoming `rkbx_link` phrase labels are trimmed, lowercased, and stripped of trailing digits/separators (e.g., `"Up 1"`, `"up 2"` → `Up`; `"Chorus 1"` → `Chorus`) into 8 canonical buckets:
- `Intro`, `Verse`, `Up`, `Chorus`, `Down`, `Bridge`, `Outro`, `Default`

---

## 3. Per-Phrase Release & Brightness
Implemented in `src/config/mod.rs`, `src/ui/app.rs`, `src/main.rs`, and `src/types.rs`.

- **Phrase Release (`[phrase_release]` in `lights.toml`):**
  - Each canonical phrase has a saved `release_ms` (`20–2000 ms`).
  - Multiplied by the ephemeral live **Release Scale** (`0.25×–2.50×`, resets to `1.00×` on launch) and clamped to `20–2000 ms`.
- **Phrase & Strobe Brightness (`[phrase_brightness]` in `lights.toml`):**
  - Each canonical phrase has a brightness multiplier (`0%–100%`), plus a dedicated **Strobe** multiplier (`0%–100%`).
  - **Master Dimmer** (defaults to `50%` on startup) multiplies on top:
    - Normal scenes: `Master Dimmer × Active Phrase %` *(or `× 100%` if `Phrase Auto` is off)*
    - Strobe flashes: `Master Dimmer × Strobe %`
    - Blackout: `0%`
- **Background Sync & Persistence:**
  - Phrase updates sync immediately in a background Tokio task even when the UI window is minimized or behind Rekordbox.
  - **Save Defaults** writes `[phrase_release]` and `[phrase_brightness]` to `lights.toml`; **Reset** reverts unsaved tweaks.

---

## 4. Automated Phrase & Transition Rules
- **Pre-Chorus 2-Beat Blackout** (`src/engine/runner.rs` — `is_pre_chorus_blackout`):
  - Triggers an automatic blackout (`ZoneFrame::off()`) when current phrase is **`Up`**, `next_label` is **`Chorus`**, and `count_in_beats` is **`1` or `2`**.
  - Releases automatically as soon as the Chorus hits (does not trigger the manual-dark `+120°` hue jump).
  - *(Requires `rkbx_link` to send `phrase/next` and `phrase/countin`.)*
- **`Up → Chorus` Hue Jump** (`src/main.rs`, `src/engine/runner.rs`):
  - Transitioning from **`Up`** to **`Chorus`** rotates all registered scenes' hues by **`+120°`**.
- **Manual Dark / Blackout Hue Jump** (`src/engine/runner.rs`):
  - Engaging manual Blackout or Scene Dark rotates scene hues by **`+120°`** (with a 4-bar cooldown).

---

## 5. Scene Slots & `BandSplitScene` (`Music`)
Implemented in `src/main.rs`, `src/ui/app.rs`, and `src/engine/scene.rs`.

- **UI Scene Slots (in display order):**
  1. **`Basic Warm White Strip`** (`WarmGlowScene` in `src/engine/scene.rs`): Soft, organic, non-flickery warm-white glow (`2250 K–2750 K` over wide spatial regions, `sat = 0.0`, slow multi-wave breathing between `0%–100%` of Warm Strip Brightness so deepest valleys dim off along the strip) across all 60 zones. Non-reactive to audio, phrase/deck changes, or Pre-Chorus Blackout; uses **Warm Strip Brightness** (`0%–100%`, defaults to `50%`) multiplied by **Master Dimmer**. Manual Blackout still turns the strip off.
  2. **`Passthrough`** *(default on startup)* (`PASSTHROUGH_SCENE_ID` in `src/engine/runner.rs`): Holds `SetExtendedColorZones` frame transmission (`zone_hold = true`) so you can control the strip externally (e.g., from the official LIFX app) without being overwritten. Ignores Pre-Chorus 2-Beat Blackout; only manual Blackout turns the strip off.
  3. **`Transition`** (`TransitionScene` in `src/engine/scene.rs`, auto-switch in `src/engine/runner.rs`):
     - Selectable from **any** scene slot:
       - From **`Basic Warm White Strip`**: continues running the soft warm-white glow while waiting and during the 14-beat glitch/drop-off.
       - From **`Passthrough`**: keeps `zone_hold = true` so the external/LIFX app scene continues uninterrupted until **16 beats** before `Chorus`, then queries `GetExtendedColorZones` (`511`) to capture the strip's live 60-zone colors (`StateExtendedColorZones`, `512`) and freezes/glitches that snapshot off.
       - From **`Music`** or any other internal scene: snapshots the last rendered 60-zone frame and holds it until the 16-beat countdown.
     - At **16 beats** before **`Chorus`**, zones start flickering and fall off on a quadratic ease-in curve over **14 beats** (`count_in` `16 → 2`) — gradual at first, accelerating toward the end.
     - Holds completely dark (`0%`) for the final **2 beats** (`count_in` `2 → 1`).
     - As soon as **`Chorus`** starts (entering `Chorus` from a non-`Chorus` phrase, so selecting **`Transition`** mid-`Chorus` waits for the next `Chorus` rather than switching immediately), automatically switches the active scene to **`Music`**.
  4. **`Music`** (`AUDIO_BAND_SPLIT_SCENE_ID`): Audio-reactive 3-band strip visualizer (`BandSplitScene`).
  5. **`Music (Manual)`** (`MUSIC_MANUAL_SCENE_ID`): Same audio-reactive 3-band strip visualizer (`BandSplitScene` with `ignore_phrases = true`), but ignores all Rekordbox/`rkbx_link` phrases, `phrase_brightness` (`MasterOnly`), and Pre-Chorus 2-Beat Blackout. Mode (`Default`, `Chorus`, or `Down`) is controlled manually via the DDJ-400 Sampler bottom-row pads 1–3 (`0x34`–`0x36`) or the UI buttons (MIDI pads only apply when `Music (Manual)` is active).
  6. **`Off [0]`**: Clears the active scene (`Action::ClearScene`).

- **Default Hues (`Music`):** `[0°, 60°, 120°]` (`Low = 0°`, `Mid = 60°`, `High = 120°`), rotating `360°` every 5 minutes.
- **Repeating `2, 4, 2, 4` Layout (60 zones total, 5 consecutive 12-zone cycles across `0..=59`):**
  - `0..=1` (mod 12): **High** (2 zones)
  - `2..=5` (mod 12): **Low** (4 zones)
  - `6..=7` (mod 12): **Mid** (2 zones)
  - `8..=11` (mod 12): **Low / Bass** (4 zones)
  - Continues straight along the strip with no mirroring (`2.5` cycles in `0..=29`, `2.5` cycles in `30..=59`).
- **Chorus Beat-Stepped Chase:**
  - During **`Chorus`**, all three bands light **1 zone per 4-beat cycle**, stepping forward along the strip on each beat (`clock.quantum_phase % 4`):
    - **Low / Bass (4-zone sections):** steps `0 → 1 → 2 → 3` within each 4-zone block.
    - **High & Mid (2-zone sections):** pairs consecutive 12-zone blocks (`0, 1, 12, 13` for High; `6, 7, 18, 19` for Mid) so they also step `0 → 1 → 2 → 3`.
- **`Down` & `Outro` Phrase Warm-White Wash:**
  - During **`Down`** and **`Outro`**, the entire 60-zone strip renders uniform warm white (`2700 K`, saturation `0.0`) with brightness driven by the whole-track amplitude (`ctx.audio.peak_level`) rather than individual frequency bands.
