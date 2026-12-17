# Pioneer DDJ-400 CoreMIDI Integration on macOS

`lights` uses `midir` over macOS **CoreMIDI** to listen passively to the Pioneer DDJ-400 (or any secondary MIDI controller / virtual MIDI bus) while Rekordbox is running.

## macOS Multi-Client Behavior Alongside Rekordbox

On macOS, CoreMIDI allows multiple applications to open the same hardware MIDI input port simultaneously without exclusive locking. When the DDJ-400 is plugged in:

1. `lights` auto-detects any CoreMIDI input port whose name contains `DDJ-400` / `Pioneer` and connects automatically (with ~1s hot-reconnect if unplugged/replugged).
2. Rekordbox continues to receive all jog, fader, EQ, and pad messages normally.
3. Because `lights` shares the port passively, **using an unused pad bank/mode (such as `SAMPLER`)** lets you trigger lighting overrides without interfering with Hot Cue, Beat Loop, or Pad FX.
   - *Tip:* If you do not want Rekordbox's audio sampler slots 1–4 to play when hitting those pads, open Rekordbox **MIDI** settings, select the `DDJ-400` tab, and remove or disable the `Sampler` pad 1–4 bindings (or keep the Sampler volume fader / slot gain at `0`).

## Default DDJ-400 Sampler Top-Row Mapping (Both Decks)

By default (`install_default_midimap`), the top row (Pads 1–4) of the **SAMPLER** section on **both** decks is mapped identically as momentary hold controls:

| Pad (Top Row) | Note (Hex / Dec) | Deck 1 Status (Ch 8) | Deck 2 Status (Ch 10) | Action (Hold / Release) |
| --- | --- | --- | --- | --- |
| **Pad 1** | `0x30` / `48` | `0x97` / `0x87` | `0x99` / `0x89` | **Hold Dark** (`SetSceneDark(true)` / `false`) |
| **Pad 2** | `0x31` / `49` | `0x97` / `0x87` | `0x99` / `0x89` | **Strobe 1/2 Beat** (`SetStrobe(HalfBeat)` / `None`) |
| **Pad 3** | `0x32` / `50` | `0x97` / `0x87` | `0x99` / `0x89` | **Strobe 1/3 Beat** (`SetStrobe(ThirdBeat)` / `None`) |
| **Pad 4** | `0x33` / `51` | `0x97` / `0x87` | `0x99` / `0x89` | **Strobe 1/4 Beat** (`SetStrobe(QuarterBeat)` / `None`) |

### Default DDJ-400 Sampler Bottom-Row Mapping (Both Decks, `Music (Manual)` Only)

| Pad (Bottom Row) | Note (Hex / Dec) | Deck 1 Status (Ch 8) | Deck 2 Status (Ch 10) | Action (Trigger, active only when `Music (Manual)` is selected) |
| --- | --- | --- | --- | --- |
| **Pad 5** | `0x34` / `52` | `0x97` | `0x99` | **Default** (`SetManualMusicMode(Default)`) |
| **Pad 6** | `0x35` / `53` | `0x97` | `0x99` | **Chorus** (`SetManualMusicMode(Chorus)`) |
| **Pad 7** | `0x36` / `54` | `0x97` | `0x99` | **Down** (`SetManualMusicMode(Down)`) |

> Note: Hold Dark blanks the base scene while keeping strobes active on top, so you can hold Pad 1 with one finger and tap/hold Pads 2–4 for dark-room strobes.

## MIDI Learn & Secondary / Virtual Controller Fallback

In the **CoreMIDI / Pioneer DDJ-400** panel of the `lights` UI:

- **Port Selector:** Defaults to `Auto (DDJ-400 / Pioneer)`. Use the dropdown to select any secondary USB MIDI controller (e.g. Launchpad, MPD) or macOS **IAC Driver** virtual MIDI bus (configured in *Audio MIDI Setup → MIDI Studio*).
- **MIDI Learn:** Click any target button (e.g. `Hold Dark`, `Strobe 1/2`, `Strobe Flash`, `Tap Tempo`, `Master Dimmer CC`), then press a pad or move a fader/knob on your controller to bind it immediately.
- **Reset DDJ-400 Sampler Preset:** Restores the default Deck 1 + Deck 2 Sampler top-row bindings.
