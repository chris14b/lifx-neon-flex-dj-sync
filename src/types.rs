use std::collections::BTreeSet;
use std::ops::{Index, IndexMut};
use std::time::Instant;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Number of individually addressable zones on the 5m LIFX Neon Flex.
pub const ZONE_COUNT: usize = 60;

/// 16-bit HSBK color matching the LIFX LAN protocol color representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Hsbk {
    /// Hue in `[0, 65535]` mapping `[0°, 360°)`.
    pub hue: u16,
    /// Saturation in `[0, 65535]` mapping `[0.0, 1.0]`.
    pub saturation: u16,
    /// Brightness in `[0, 65535]` mapping `[0.0, 1.0]`.
    pub brightness: u16,
    /// Color temperature in Kelvin (typically `1500..=9000`).
    pub kelvin: u16,
}

impl Hsbk {
    /// Default neutral white color temperature (3500K).
    pub const DEFAULT_KELVIN: u16 = 3500;

    /// Off / black color at neutral Kelvin.
    pub const OFF: Self = Self {
        hue: 0,
        saturation: 0,
        brightness: 0,
        kelvin: Self::DEFAULT_KELVIN,
    };

    /// Creates a new raw 16-bit HSBK color.
    #[must_use]
    pub const fn new(hue: u16, saturation: u16, brightness: u16, kelvin: u16) -> Self {
        Self {
            hue,
            saturation,
            brightness,
            kelvin,
        }
    }

    /// Creates an [`Hsbk`] from normalized floats (`hue_deg` wrapped to `[0, 360)`,
    /// `saturation` and `brightness` clamped to `[0.0, 1.0]`).
    #[must_use]
    pub fn from_normalized(hue_deg: f32, saturation: f32, brightness: f32, kelvin: u16) -> Self {
        let hue_wrapped = if hue_deg.is_finite() {
            hue_deg.rem_euclid(360.0)
        } else {
            0.0
        };
        let sat_clamped = clamp_unit_f32(saturation);
        let bri_clamped = clamp_unit_f32(brightness);

        let hue = ((hue_wrapped / 360.0) * f32::from(u16::MAX))
            .round()
            .clamp(0.0, f32::from(u16::MAX)) as u16;
        let saturation = (sat_clamped * f32::from(u16::MAX)).round() as u16;
        let brightness = (bri_clamped * f32::from(u16::MAX)).round() as u16;

        Self {
            hue,
            saturation,
            brightness,
            kelvin,
        }
    }

    /// Converts this color to `(hue_deg, saturation, brightness, kelvin)`.
    #[must_use]
    pub fn to_normalized(self) -> (f32, f32, f32, u16) {
        let max = f32::from(u16::MAX);
        (
            (f32::from(self.hue) / max) * 360.0,
            f32::from(self.saturation) / max,
            f32::from(self.brightness) / max,
            self.kelvin,
        )
    }

    /// Returns a copy with brightness scaled by `factor` (clamped to `[0.0, 1.0]`).
    #[must_use]
    pub fn scaled_brightness(self, factor: f32) -> Self {
        let factor = clamp_unit_f32(factor);
        let scaled = (f32::from(self.brightness) * factor)
            .round()
            .clamp(0.0, f32::from(u16::MAX)) as u16;
        Self {
            brightness: scaled,
            ..self
        }
    }
}

impl Default for Hsbk {
    fn default() -> Self {
        Self::OFF
    }
}

/// Complete 60-zone color buffer for a single LIFX Neon Flex frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct ZoneFrame(pub [Hsbk; ZONE_COUNT]);

impl ZoneFrame {
    /// Returns a frame with all 60 zones turned off.
    #[must_use]
    pub const fn off() -> Self {
        Self([Hsbk::OFF; ZONE_COUNT])
    }

    /// Returns a frame filled uniformly with `color`.
    #[must_use]
    pub const fn filled(color: Hsbk) -> Self {
        Self([color; ZONE_COUNT])
    }

    /// Builds a frame by invoking `f(zone_index, normalized_position)` for each zone.
    /// `normalized_position` spans `[0.0, 1.0]` across zones `0..60`.
    #[must_use]
    pub fn from_fn<F>(mut f: F) -> Self
    where
        F: FnMut(usize, f32) -> Hsbk,
    {
        let mut zones = [Hsbk::OFF; ZONE_COUNT];
        let denom = (ZONE_COUNT.saturating_sub(1)).max(1) as f32;
        for (idx, zone) in zones.iter_mut().enumerate() {
            *zone = f(idx, idx as f32 / denom);
        }
        Self(zones)
    }

    /// Borrows the underlying 60-zone array.
    #[must_use]
    pub const fn zones(&self) -> &[Hsbk; ZONE_COUNT] {
        &self.0
    }

    /// Mutably borrows the underlying 60-zone array.
    pub fn zones_mut(&mut self) -> &mut [Hsbk; ZONE_COUNT] {
        &mut self.0
    }

    /// Scales brightness across all zones by `factor` (clamped to `[0.0, 1.0]`).
    pub fn scale_brightness(&mut self, factor: f32) {
        for zone in &mut self.0 {
            *zone = zone.scaled_brightness(factor);
        }
    }
}

impl Default for ZoneFrame {
    fn default() -> Self {
        Self::off()
    }
}

impl Index<usize> for ZoneFrame {
    type Output = Hsbk;

    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl IndexMut<usize> for ZoneFrame {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.0[index]
    }
}

impl Serialize for ZoneFrame {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ZoneFrame {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let vec = Vec::<Hsbk>::deserialize(deserializer)?;
        let array: [Hsbk; ZONE_COUNT] = vec.try_into().map_err(|v: Vec<Hsbk>| {
            serde::de::Error::invalid_length(v.len(), &"exactly 60 Hsbk zones")
        })?;
        Ok(Self(array))
    }
}

/// Active timing source driving beat and bar phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockSourceKind {
    /// Passive Ableton Link peer (e.g. synced with `rkbx_link`).
    #[default]
    AbletonLink,
    /// Built-in tap-tempo / manual BPM clock.
    Internal,
    /// Audio-derived beat/BPM estimator fallback.
    Audio,
}

/// Unified timing snapshot exposed to the render engine and UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockState {
    /// Clock source that produced this snapshot.
    pub source: ClockSourceKind,
    /// Tempo in beats per minute.
    pub bpm: f64,
    /// Continuous beat counter.
    pub beat: f64,
    /// Position within the current beat in `[0.0, 1.0)`.
    pub beat_phase: f64,
    /// Beats per bar/quantum (typically `4.0`).
    pub quantum: f64,
    /// Position within the current quantum in `[0.0, quantum)`.
    pub quantum_phase: f64,
    /// Whether transport playback is active.
    pub is_playing: bool,
    /// Number of connected Link peers (`0` for non-Link sources).
    pub link_peers: usize,
    /// Monotonic capture timestamp (not serialized).
    #[serde(skip)]
    pub timestamp: Option<Instant>,
}

/// Alias for [`ClockState`] used across [`crate::clock`] and [`crate::engine`].
pub type ClockSnapshot = ClockState;

impl Default for ClockState {
    fn default() -> Self {
        Self {
            source: ClockSourceKind::default(),
            bpm: 120.0,
            beat: 0.0,
            beat_phase: 0.0,
            quantum: 4.0,
            quantum_phase: 0.0,
            is_playing: false,
            link_peers: 0,
            timestamp: None,
        }
    }
}

impl ClockState {
    /// Default number of beats per bar/quantum.
    pub const DEFAULT_QUANTUM: f64 = 4.0;

    /// Builds a normalized timing snapshot from a continuous `beat` and `quantum`.
    ///
    /// Guarantees `beat_phase` is in `[0.0, 1.0)` and `quantum_phase` is in `[0.0, quantum)`.
    #[must_use]
    pub fn from_beat(
        source: ClockSourceKind,
        bpm: f64,
        beat: f64,
        quantum: f64,
        is_playing: bool,
        link_peers: usize,
        timestamp: Instant,
    ) -> Self {
        let safe_quantum = if quantum.is_finite() && quantum > 0.0 {
            quantum
        } else {
            Self::DEFAULT_QUANTUM
        };
        let safe_bpm = if bpm.is_finite() && bpm > 0.0 {
            bpm
        } else {
            120.0
        };
        let safe_beat = if beat.is_finite() { beat } else { 0.0 };

        Self {
            source,
            bpm: safe_bpm,
            beat: safe_beat,
            beat_phase: normalize_beat_phase(safe_beat),
            quantum: safe_quantum,
            quantum_phase: normalize_quantum_phase(safe_beat, safe_quantum),
            is_playing,
            link_peers,
            timestamp: Some(timestamp),
        }
    }

    /// Normalized bar phase in `[0.0, 1.0)`.
    #[must_use]
    pub fn bar_phase(&self) -> f64 {
        if self.quantum > 0.0 && self.quantum.is_finite() && self.quantum_phase.is_finite() {
            (self.quantum_phase / self.quantum).rem_euclid(1.0)
        } else {
            0.0
        }
    }

    /// Integer index of the current beat.
    #[must_use]
    pub fn beat_index(&self) -> i64 {
        if self.beat.is_finite() {
            self.beat.floor() as i64
        } else {
            0
        }
    }
}

/// Computes the fractional position within a beat wrapped strictly into `[0.0, 1.0)`.
#[must_use]
pub fn normalize_beat_phase(beat: f64) -> f64 {
    if !beat.is_finite() {
        return 0.0;
    }
    let phase = beat.rem_euclid(1.0);
    if !(0.0..1.0).contains(&phase) {
        0.0
    } else {
        phase
    }
}

/// Computes the position within a bar/quantum wrapped strictly into `[0.0, quantum)`.
#[must_use]
pub fn normalize_quantum_phase(beat: f64, quantum: f64) -> f64 {
    if !beat.is_finite() || !quantum.is_finite() || quantum <= 0.0 {
        return 0.0;
    }
    let phase = beat.rem_euclid(quantum);
    if !(0.0..quantum).contains(&phase) {
        0.0
    } else {
        phase
    }
}

/// Rekordbox phrase, beat-in-bar, and master deck metadata populated via `rkbx_link` OSC (T9).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PhraseState {
    /// Current phrase label reported by Rekordbox, if any (e.g., `"Intro"`, `"Chorus"`, `"Drop"`).
    pub label: Option<String>,
    /// Next upcoming phrase label reported by Rekordbox, if any.
    pub next_label: Option<String>,
    /// Remaining beats until the next phrase boundary, if reported.
    pub count_in_beats: Option<i32>,
    /// Beat index within the bar (`1..=4`), if reported.
    pub beat_in_bar: Option<u8>,
    /// Active master deck number (`1..=4`), if reported by Rekordbox.
    pub master_deck: Option<u8>,
    /// Elected lighting deck (`1..=4`) chosen by Bass -> Fader -> Master Deck fallback.
    pub active_deck: Option<u8>,
    /// Track title currently loaded on the master deck, if reported.
    pub track_title: Option<String>,
    /// Track artist currently loaded on the master deck, if reported.
    pub track_artist: Option<String>,
    /// Master deck tempo (BPM) reported over OSC, if any.
    pub master_bpm: Option<f64>,
}

/// Real-time audio analysis signals populated by the FFT analyzer (T10).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AudioSignals {
    /// Normalized `[0.0, 1.0]` energy for each user-configured frequency band.
    pub band_energies: Vec<f32>,
    /// True on frames where spectral-flux onset was detected.
    pub onset: bool,
    /// Normalized overall peak level in `[0.0, 1.0]`.
    pub peak_level: f32,
}

/// Fixed time-interval rate for strobe pulsing (matching 120 BPM subdivisions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrobeDivision {
    /// One pulse every 250 ms (4 Hz, equivalent to 1/2 beat at 120 BPM).
    HalfBeat = 2,
    /// One pulse every 167 ms (~6 Hz, equivalent to 1/3 beat at 120 BPM).
    ThirdBeat = 3,
    /// One pulse every 125 ms (8 Hz, equivalent to 1/4 beat at 120 BPM).
    QuarterBeat = 4,
}

impl StrobeDivision {
    /// All supported strobe rates in ascending frequency order.
    pub const ALL: [Self; 3] = [Self::HalfBeat, Self::ThirdBeat, Self::QuarterBeat];

    /// Time interval in milliseconds between consecutive strobe pulses.
    #[must_use]
    pub const fn interval_ms(self) -> u64 {
        match self {
            Self::HalfBeat => 250,
            Self::ThirdBeat => 167,
            Self::QuarterBeat => 125,
        }
    }

    /// Duration between consecutive strobe pulses.
    #[must_use]
    pub const fn interval(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.interval_ms())
    }

    /// Short display label for UI buttons.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::HalfBeat => "1/4",
            Self::ThirdBeat => "1/6",
            Self::QuarterBeat => "1/8",
        }
    }
}

/// Transport mechanism used to execute strobe flashes on the LIFX Neon Flex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrobeTransportMode {
    /// Dispatches hardware-timed single-cycle `SetWaveform(Pulse)` (`103`) packets on each pulse.
    Waveform,
    /// Streams paired ON/OFF `SetExtendedColorZones` (`510`) frames through the frame pacer.
    #[default]
    ZoneFrames,
}

/// Manual phrase mode for the `"Music (Manual)"` scene (ignores Rekordbox phrases).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualMusicMode {
    /// Standard 3-band mirrored audio split.
    #[default]
    Default,
    /// Beat-stepped Chorus chase.
    Chorus,
    /// Whole-track peak warm-white wash.
    Down,
}

impl ManualMusicMode {
    /// Human-readable label for UI display.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Chorus => "Chorus",
            Self::Down => "Down",
        }
    }
}

/// Live show state shared across the engine, input router, and UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowState {
    /// Current clock snapshot.
    pub clock: ClockState,
    /// User-defined scene slot ID (`None` means blank / pass-through).
    pub active_scene_id: Option<String>,
    /// Manual mode for `"Music (Manual)"` (only changed when `"Music (Manual)"` is active).
    #[serde(default)]
    pub manual_music_mode: ManualMusicMode,
    /// Currently active override slot IDs (momentary or latched).
    pub active_overrides: BTreeSet<String>,
    /// Active BPM-synced strobe subdivision (`None` when strobe is off).
    #[serde(default)]
    pub active_strobe: Option<StrobeDivision>,
    /// Pre-strobe scene blackout: blanks base/overrides underneath strobe while allowing strobe flashes through.
    #[serde(default)]
    pub scene_dark: bool,
    /// Global blackout flag; overrides scene/override output to off.
    pub blackout: bool,
    /// Global master dimmer in `[0.0, 1.0]`.
    pub master_brightness: f32,
    /// Per-phrase brightness multiplier in `[0.0, 1.0]` (defaults to `1.0`).
    #[serde(default = "default_unit_brightness")]
    pub phrase_brightness: f32,
    /// Strobe brightness multiplier in `[0.0, 1.0]` (defaults to `1.0`).
    #[serde(default = "default_unit_brightness")]
    pub strobe_brightness: f32,
    /// Rekordbox phrase metadata.
    pub phrase: PhraseState,
    /// Real-time audio band energies and onset flag.
    pub audio: AudioSignals,
    /// Most recent rendered 60-zone frame.
    pub last_frame: ZoneFrame,
}

const fn default_unit_brightness() -> f32 {
    1.0
}

impl Default for ShowState {
    fn default() -> Self {
        Self {
            clock: ClockState::default(),
            active_scene_id: None,
            manual_music_mode: ManualMusicMode::Default,
            active_overrides: BTreeSet::new(),
            active_strobe: None,
            scene_dark: false,
            blackout: false,
            master_brightness: 0.50,
            phrase_brightness: 1.0,
            strobe_brightness: 1.0,
            phrase: PhraseState::default(),
            audio: AudioSignals::default(),
            last_frame: ZoneFrame::off(),
        }
    }
}

impl ShowState {
    /// Effective scene brightness multiplier accounting for blackout, master dimmer, and phrase brightness.
    #[must_use]
    pub fn effective_brightness(&self) -> f32 {
        if self.blackout {
            0.0
        } else {
            clamp_unit_f32(self.master_brightness * self.phrase_brightness)
        }
    }

    /// Effective strobe brightness multiplier accounting for blackout, master dimmer, and strobe brightness.
    #[must_use]
    pub fn strobe_effective_brightness(&self) -> f32 {
        if self.blackout {
            0.0
        } else {
            clamp_unit_f32(self.master_brightness * self.strobe_brightness)
        }
    }

    /// Sets `master_brightness`, clamping to `[0.0, 1.0]`.
    pub fn set_master_brightness(&mut self, value: f32) {
        self.master_brightness = clamp_unit_f32(value);
    }

    /// Adjusts `master_brightness` by a signed `delta`, clamping to `[0.0, 1.0]`.
    pub fn adjust_master_brightness(&mut self, delta: f32) {
        if delta.is_finite() {
            self.master_brightness = clamp_unit_f32(self.master_brightness + delta);
        }
    }

    /// Sets an override slot active or inactive.
    pub fn set_override(&mut self, id: impl Into<String>, active: bool) {
        let id = id.into();
        if active {
            self.active_overrides.insert(id);
        } else {
            self.active_overrides.remove(&id);
        }
    }

    /// Toggles an override slot and returns its new active state.
    pub fn toggle_override(&mut self, id: &str) -> bool {
        if self.active_overrides.remove(id) {
            false
        } else {
            self.active_overrides.insert(id.to_owned());
            true
        }
    }
}

/// Discrete and continuous control actions routed from UI, keyboard, MIDI, or OSC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Action {
    /// Selects a user-defined scene slot by ID.
    ActivateScene(String),
    /// Selects the manual phrase mode for `"Music (Manual)"` (ignored unless `"Music (Manual)"` is active).
    SetManualMusicMode(ManualMusicMode),
    /// Clears the active scene slot (outputs blank/off base layer).
    ClearScene,
    /// Activates or releases a momentary override slot (e.g. hold-to-trigger).
    MomentaryOverride { id: String, active: bool },
    /// Toggles a latched override slot.
    ToggleOverride(String),
    /// Explicitly sets pre-strobe dark mode (blanks scene/overrides underneath strobe).
    SetSceneDark(bool),
    /// Toggles pre-strobe dark mode.
    ToggleSceneDark,
    /// Explicitly sets global blackout state.
    SetBlackout(bool),
    /// Toggles global blackout state.
    ToggleBlackout,
    /// Sets global master dimmer in `[0.0, 1.0]`.
    SetMasterBrightness(f32),
    /// Adjusts global master dimmer by a signed delta in `[-1.0, 1.0]`.
    AdjustMasterBrightness(f32),
    /// Enables or disables a modulation slot by ID.
    SetModulationEnabled { id: String, enabled: bool },
    /// Toggles a modulation slot by ID.
    ToggleModulation(String),
    /// Sets the active BPM-synced white strobe division (`None` stops strobing).
    SetStrobe(Option<StrobeDivision>),
    /// Toggles a BPM-synced white strobe division on/off.
    ToggleStrobe(StrobeDivision),
    /// Fires a single immediate brightest-white strobe flash.
    TriggerStrobeFlash,
    /// Selects how strobe flashes are dispatched (`Waveform` vs `ZoneFrames`).
    SetStrobeMode(StrobeTransportMode),
    /// Sets the target flash ON width in milliseconds (clamped to `[5, 100]`).
    SetStrobeFlashMs(u16),
    /// Records a manual tap-tempo event.
    TapTempo,
    /// Sets manual BPM directly.
    SetBpm(f64),
    /// Adjusts manual BPM by a signed delta.
    AdjustBpm(f64),
    /// Nudges beat phase by a signed beat fraction.
    NudgePhase(f64),
    /// Resynchronizes beat phase to zero (downbeat).
    ResyncPhase,
    /// Switches the active clock source.
    SetClockSource(ClockSourceKind),
    /// Starts or pauses clock transport playback (when supported by the active source).
    SetTransportPlaying(bool),
    /// Toggles clock transport playback (when supported by the active source).
    ToggleTransportPlaying,
    /// Signals an external/manual beat trigger pulse.
    TriggerBeat,
}

impl Action {
    /// Returns `true` if this action modifies live output state or triggers an immediate
    /// priority dispatch to the render engine and LIFX pacer.
    #[must_use]
    pub const fn is_high_priority(&self) -> bool {
        matches!(
            self,
            Self::ActivateScene(_)
                | Self::SetManualMusicMode(_)
                | Self::ClearScene
                | Self::MomentaryOverride { .. }
                | Self::ToggleOverride(_)
                | Self::SetSceneDark(_)
                | Self::ToggleSceneDark
                | Self::SetBlackout(_)
                | Self::ToggleBlackout
                | Self::SetMasterBrightness(_)
                | Self::AdjustMasterBrightness(_)
                | Self::SetModulationEnabled { .. }
                | Self::ToggleModulation(_)
                | Self::SetStrobe(_)
                | Self::ToggleStrobe(_)
                | Self::TriggerStrobeFlash
                | Self::SetClockSource(_)
                | Self::ResyncPhase
                | Self::TriggerBeat
        )
    }

    /// Returns `true` if this action targets the timing/clock subsystem.
    #[must_use]
    pub const fn is_clock_action(&self) -> bool {
        matches!(
            self,
            Self::TapTempo
                | Self::SetBpm(_)
                | Self::AdjustBpm(_)
                | Self::NudgePhase(_)
                | Self::ResyncPhase
                | Self::SetClockSource(_)
                | Self::SetTransportPlaying(_)
                | Self::ToggleTransportPlaying
                | Self::TriggerBeat
        )
    }
}

#[inline]
fn clamp_unit_f32(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsbk_normalized_wraps_hue_and_clamps_channels() {
        let c = Hsbk::from_normalized(-90.0, 1.5, -0.25, 4000);
        // -90 deg wraps to 270 deg -> 3/4 of 65535 = 49151.25 -> 49151
        assert_eq!(c.hue, 49151);
        assert_eq!(c.saturation, u16::MAX);
        assert_eq!(c.brightness, 0);
        assert_eq!(c.kelvin, 4000);

        let wrapped_360 = Hsbk::from_normalized(360.0, 0.5, 0.5, 3500);
        assert_eq!(wrapped_360.hue, 0);

        let nan_safe = Hsbk::from_normalized(f32::NAN, f32::NAN, f32::INFINITY, 3500);
        assert_eq!(nan_safe, Hsbk::OFF);
    }

    #[test]
    fn hsbk_scale_brightness_clamps_factor() {
        let c = Hsbk::new(1000, 65535, 40000, 3500);
        assert_eq!(c.scaled_brightness(0.5).brightness, 20000);
        assert_eq!(c.scaled_brightness(2.0).brightness, 40000);
        assert_eq!(c.scaled_brightness(-1.0).brightness, 0);
        assert_eq!(c.scaled_brightness(f32::NAN).brightness, 0);
    }

    #[test]
    fn zone_frame_has_60_zones_and_normalized_coords() {
        assert_eq!(ZONE_COUNT, 60);

        let frame = ZoneFrame::from_fn(|idx, norm| {
            assert!((0.0..=1.0).contains(&norm));
            if idx == 0 {
                assert_eq!(norm, 0.0);
            } else if idx == ZONE_COUNT - 1 {
                assert!((norm - 1.0).abs() < f32::EPSILON);
            }
            Hsbk::from_normalized(norm * 360.0, 1.0, 1.0, 3500)
        });

        assert_eq!(frame.zones().len(), 60);
        assert_eq!(frame[0].hue, 0);
        assert_eq!(frame[59].hue, 0); // 1.0 * 360.0 wraps to 0
    }

    #[test]
    fn zone_frame_scale_brightness_updates_all_zones() {
        let mut frame = ZoneFrame::filled(Hsbk::new(1234, 65535, 10000, 3500));
        frame.scale_brightness(0.25);
        assert!(frame.zones().iter().all(|z| z.brightness == 2500));
    }

    #[test]
    fn zone_frame_serde_roundtrip_and_length_validation() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Wrapper {
            frame: ZoneFrame,
        }

        let original = Wrapper {
            frame: ZoneFrame::from_fn(|idx, _| Hsbk::new(idx as u16 * 100, 50000, 25000, 3500)),
        };

        let encoded = toml::to_string(&original).expect("serialize ZoneFrame");
        let decoded: Wrapper = toml::from_str(&encoded).expect("deserialize ZoneFrame");
        assert_eq!(decoded, original);

        let invalid = "frame = []\n";
        let err = toml::from_str::<Wrapper>(invalid).expect_err("reject non-60 zone frame");
        assert!(err.to_string().contains("60"));
    }

    #[test]
    fn clock_state_bar_phase_and_beat_index() {
        let clock = ClockState {
            beat: 15.75,
            beat_phase: 0.75,
            quantum: 4.0,
            quantum_phase: 3.0,
            ..ClockState::default()
        };
        assert!((clock.bar_phase() - 0.75).abs() < 1e-9);
        assert_eq!(clock.beat_index(), 15);
    }

    #[test]
    fn show_state_overrides_and_blackout() {
        let mut state = ShowState::default();
        state.set_master_brightness(0.8);
        assert!((state.effective_brightness() - 0.8).abs() < f32::EPSILON);
        state.adjust_master_brightness(0.5);
        assert!((state.master_brightness - 1.0).abs() < f32::EPSILON);
        state.adjust_master_brightness(-1.5);
        assert_eq!(state.master_brightness, 0.0);
        state.adjust_master_brightness(f32::NAN);
        assert_eq!(state.master_brightness, 0.0);
        state.set_master_brightness(0.8);

        state.blackout = true;
        assert_eq!(state.effective_brightness(), 0.0);

        state.blackout = false;
        state.set_override("strobe", true);
        assert!(state.active_overrides.contains("strobe"));
        assert!(!state.toggle_override("strobe"));
        assert!(!state.active_overrides.contains("strobe"));
        assert!(state.toggle_override("strobe"));
        assert!(state.active_overrides.contains("strobe"));
    }

    #[test]
    fn action_serde_roundtrip() {
        let actions = vec![
            Action::ActivateScene("slot_1".to_owned()),
            Action::MomentaryOverride {
                id: "flash".to_owned(),
                active: true,
            },
            Action::SetMasterBrightness(0.65),
            Action::SetClockSource(ClockSourceKind::Internal),
            Action::NudgePhase(-0.05),
        ];

        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Batch {
            actions: Vec<Action>,
        }

        assert!(Action::MomentaryOverride {
            id: "flash".to_owned(),
            active: true,
        }
        .is_high_priority());
        assert!(Action::SetClockSource(ClockSourceKind::Internal).is_clock_action());
        assert!(!Action::TapTempo.is_high_priority());

        let batch = Batch { actions };
        let encoded = toml::to_string(&batch).expect("serialize actions");
        let decoded: Batch = toml::from_str(&encoded).expect("deserialize actions");
        assert_eq!(decoded, batch);
    }
}
