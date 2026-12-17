# `rkbx_link` macOS Setup & Verification Guide

This controller uses **`rkbx_link`** (Ableton Link + OSC) rather than Rekordbox's built-in Ableton Link mode because Rekordbox's native Link mode locks out the **Pioneer DDJ-400** hardware tempo sliders. With `rkbx_link`, Ableton Link provides continuous sub-millisecond tempo/phase tracking while OSC delivers Rekordbox **phrase labels**, **phrase count-ins**, **beat triggers**, and **master deck metadata** into `ShowState`.

## 1. Check Your Installed Rekordbox Version & Offsets Compatibility

Verify your exact installed Rekordbox version and bundle path before installing or running `rkbx_link`:

```sh
ls -d /Applications/rekordbox*
defaults read "/Applications/rekordbox 7/rekordbox.app/Contents/Info.plist" CFBundleShortVersionString
```

### Important macOS Offset Matrix (`grufkork/rkbx_link`, Apple Silicon `arm64` only)

macOS support in `rkbx_link` is **community-supported and experimental**. Unlike Windows, macOS offsets are read from `data/offsets-macos` rather than fetched from the license server. As of upstream `grufkork/rkbx_link` `master`:

- **`v1.2.0` (`rkbx_link_macos.zip`)** ships macOS offsets for **`7.2.8`** only.
- **`master` (`data/offsets-macos`)** ships macOS offsets for **`7.2.8`**, **`7.2.17`**, and **`7.2.18`**.
- **Verified `7.2.14.0323` (`arm64`) offsets** (scanned via `coliniuliano/rkbx_link` `offset-finder`; ensure **at least two trailing blank lines** follow the block in `data/offsets-macos` because `rkbx_link` only flushes an entry after 2+ empty lines):

```text
7.2.14
# Master deck index
4E514D8 20 278 124

# Deck 1
4E0BFE0 0 2C8 188
4E0BFE0 0 2C8 120
4E0BFE0 0 270 38 88 28 F0 6
4E51F08 8 3F0 0

# Deck 2
4E0BFE0 8 2C8 188
4E0BFE0 8 2C8 120
4E0BFE0 8 270 38 70 28 F0 6
4E51F08 10 3F0 0

# Deck 3
4E0BFE0 10 2C8 188
4E0BFE0 10 2C8 120
4E0BFE0 10 270 38 48 28 F0 6
4E51F08 18 3F0 0

# Deck 4
4E0BFE0 18 2C8 188
4E0BFE0 18 2C8 120
4E0BFE0 18 270 38 48 28 F0 6
4E51F08 20 3F0 0
```

## 2. macOS Entitlements & Re-signing (`get-task-allow`)

Because `rkbx_link` reads Rekordbox's process memory via `task_for_pid()`:

1. Apple-notarized Rekordbox builds reject memory reads by default (even under `sudo`).
2. `rkbx_link` provides `resign_rekordbox.sh` to:
   - Extract Rekordbox's existing entitlements (`audio-input`, `camera`, etc.),
   - Inject `com.apple.security.get-task-allow = true`,
   - Strip Apple's notarization signature and ad-hoc re-sign `/Applications/rekordbox 7/rekordbox.app` (`sudo codesign ...`).
3. **Caveats:**
   - Back up `/Applications/rekordbox 7/rekordbox.app` first.
   - On newer macOS versions, `codesign --deep` can fail on nested universal dylibs (`libssl.3.dylib`); re-sign the main bundle without `--deep` (valid because Rekordbox already has `com.apple.security.cs.disable-library-validation`), and grant your terminal/editor **App Management** permission in **System Settings → Privacy & Security → App Management** if `codesign` reports `Operation not permitted`.
   - After re-signing, Rekordbox is no longer Apple-notarized; on first launch right-click → **Open** (or allow in **System Settings → Privacy & Security**).
   - Running `rkbx_link` on macOS requires `sudo ./rkbx_link` with SIP still enabled.
   - Disable automatic updates in Rekordbox once you have a matching version + `offsets-macos` entry working.

## 3. Recommended `rkbx_link` Configuration (`config`)

`rkbx_link` uses a space-separated key-value file named **`config`** (not `config.toml`) in the same directory as the `rkbx_link` binary. Set `keeper.rekordbox_version` to match your installed Rekordbox version (`7.2.18`, `7.2.17`, or `7.2.8`) and point `osc.destination` at `127.0.0.1:9000` (matching `osc_port = 9000` in `lights.toml`):

```text
app.licensekey evaluation
app.auto_update false

keeper.rekordbox_version 7.2.18
keeper.decks 2

link.enabled true
link.cumulative_error_tolerance 0.05

osc.enabled true
osc.source 127.0.0.1:4450
osc.destination 127.0.0.1:9000
osc.send_every_nth 2
osc.phrase_output_format string
osc.trigger_autorelease true

osc.msg.master/phrase true
osc.msg.master/beat/trigger 1
osc.msg.master/beat/subdiv 4
```

> **Note on Beat Triggers vs Ableton Link:** By default `lights` leaves `osc_forward_beat_triggers = false` in `lights.toml` so `AbletonLinkClock` beat crossings are not double-triggered. You can either bind `HookTrigger::BeatTrigger("1")` to your own actions or set `osc_forward_beat_triggers = true` in `lights.toml` to drive `Action::TriggerBeat` from `/master/beat/trigger/1`.

## 4. Supported OSC Addresses & Hook Bindings

The receiver (`src/input/osc.rs`) parses both deck-first (`/master/...`, `/deck/<n>/...`, `/<n>/...`) and category-first (`/phrase/master/...`) layouts:

| OSC Address | Value Type(s) | Updates `ShowState.phrase` | Fires `ActionRouter` Hook(s) |
| :--- | :--- | :--- | :--- |
| `/master/phrase/current` (or `/master/phrase`) | String, Int, or Float | `label` | `HookTrigger::AnyPhraseChange`, `HookTrigger::PhraseLabel(label)` |
| `/master/phrase/next` | String, Int, or Float | `next_label` | — |
| `/master/phrase/countin` | Int or Float | `count_in_beats` | `HookTrigger::PhraseCountIn(beats)` |
| `/master/beat/trigger/<subdiv>` | Float / Int / Bool (`> 0` rising edge) | — | `HookTrigger::BeatTrigger(subdiv)` (and `Action::TriggerBeat` if `osc_forward_beat_triggers = true`) |
| `/master/beat` / `/master/beat/in_bar` | Int / Float (`1..=16`) | `beat_in_bar` | — |
| `/master/deck` or `/deck/<n>/master` | Int / Bool | `master_deck` | — |
| `/master/track/title`, `/master/track/artist`, `/master/bpm/current` | String / Float | `track_title`, `track_artist`, `master_bpm` | — |

## 5. Live Verification Checklist (Rekordbox + DDJ-400 + `lights`)

1. Launch **Rekordbox** with your **DDJ-400** connected (ensure Rekordbox's built-in **LINK** button stays **OFF**).
2. Start `sudo ./rkbx_link` and confirm it attaches to Rekordbox without offset/entitlement errors.
3. Launch `cargo run` (`lights`):
   - **DDJ-400 Tempo Slider Check:** Play a track on Deck 1 and move the physical DDJ-400 tempo fader; confirm Rekordbox BPM changes smoothly and is **not** locked out.
   - **Ableton Link Check:** Confirm the UI **Clock & Beat Sync** panel shows `Ableton Link` selected, `Peers: 1` (or higher), and matching BPM/phase.
   - **OSC Phrase & Count-In Check:** Confirm the OSC bar under **Clock & Beat Sync** shows `OSC 127.0.0.1:9000` with incrementing packet counts (`pkts`), live `Phrase:` / `→ Next:` labels, and `Count-in: N beats` updates before phrase boundaries.
