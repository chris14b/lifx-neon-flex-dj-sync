//! Core programmable traits (`Scene`, `Effect`), `RenderContext`, and neutral hardware-test generators.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::config::PhraseCategory;
use crate::types::{AudioSignals, ClockSnapshot, Hsbk, ManualMusicMode, PhraseState, ZONE_COUNT};

/// Precomputed normalized zone coordinates spanning `[0.0, 1.0]` across `0..ZONE_COUNT`.
pub const ZONE_COORDS: [f32; ZONE_COUNT] = build_zone_coords();

const fn build_zone_coords() -> [f32; ZONE_COUNT] {
    let mut coords = [0.0; ZONE_COUNT];
    let denom = if ZONE_COUNT > 1 {
        (ZONE_COUNT - 1) as f32
    } else {
        1.0
    };
    let mut idx = 0;
    while idx < ZONE_COUNT {
        coords[idx] = (idx as f32) / denom;
        idx += 1;
    }
    coords
}

/// Immutable per-tick inputs passed to every [`Scene`] and [`Effect`] during composition.
#[derive(Debug, Clone)]
pub struct RenderContext<'a> {
    /// Unified clock snapshot for the current render tick.
    pub clock: &'a ClockSnapshot,
    /// Rekordbox phrase and count-in metadata (populated via `rkbx_link` OSC).
    pub phrase: &'a PhraseState,
    /// Real-time audio frequency-band energies and onset flags.
    pub audio: &'a AudioSignals,
    /// Normalized zone coordinates in `[0.0, 1.0]` for all 60 zones.
    pub zones: &'a [f32; ZONE_COUNT],
    /// Currently active override slot IDs.
    pub active_overrides: &'a BTreeSet<String>,
    /// `true` on the render tick where `clock.beat_index()` advanced while playing.
    pub beat_crossed: bool,
    /// `true` on the render tick where the bar/quantum index advanced while playing.
    pub bar_crossed: bool,
    /// Elapsed monotonic time since the previous render tick (`Duration::ZERO` on the first tick).
    pub delta_time: Duration,
    /// Manual phrase mode for `"Music (Manual)"`.
    pub manual_music_mode: ManualMusicMode,
}

impl<'a> RenderContext<'a> {
    /// Returns the normalized coordinate in `[0.0, 1.0]` for `zone_index` (clamped if out of range).
    #[must_use]
    pub fn zone_coord(&self, zone_index: usize) -> f32 {
        self.zones
            .get(zone_index)
            .copied()
            .unwrap_or(1.0)
    }

    /// Returns `true` if `override_id` is currently active.
    #[must_use]
    pub fn is_override_active(&self, override_id: &str) -> bool {
        self.active_overrides.contains(override_id)
    }
}

/// How [`Compositor`](crate::engine::Compositor) scales a [`Scene`]'s output brightness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SceneBrightnessMode {
    /// Scaled by `state.effective_brightness()` (`master_brightness * phrase_brightness`).
    #[default]
    Standard,
    /// Scaled by `state.master_brightness` only (ignores `phrase_brightness`).
    MasterOnly,
    /// Not scaled by `master_brightness` or `phrase_brightness` (e.g. captured snapshot).
    Unscaled,
}

/// Base layer generator producing a 60-zone `[Hsbk; ZONE_COUNT]` buffer from [`RenderContext`].
pub trait Scene: Send + Sync {
    /// Unique identifier for registering and selecting this scene slot.
    fn id(&self) -> &str;

    /// Generates the 60-zone base frame for the current tick.
    fn render(&mut self, ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT];

    /// Controls how [`Compositor`](crate::engine::Compositor) scales this scene's brightness.
    fn brightness_mode(&self) -> SceneBrightnessMode {
        SceneBrightnessMode::Standard
    }

    /// Optional hook to reset any internal stateful accumulators.
    fn reset(&mut self) {}

    /// Optional hook to shift the scene's hue palette by `degrees`.
    fn rotate_hue(&mut self, _degrees: f32) {}
}

/// Post-render modulator or override layer operating in-place on `[Hsbk; ZONE_COUNT]`.
pub trait Effect: Send + Sync {
    /// Unique identifier for registering and addressing this modulation or override slot.
    fn id(&self) -> &str;

    /// Applies this effect in-place to the 60-zone frame buffer.
    fn apply(&mut self, ctx: &RenderContext<'_>, zones: &mut [Hsbk; ZONE_COUNT]);

    /// Optional hook to reset any internal stateful accumulators.
    fn reset(&mut self) {}

    /// Optional hook to shift the scene's hue palette by `degrees`.
    fn rotate_hue(&mut self, _degrees: f32) {}
}

/// Closure-backed [`Scene`] adapter for ergonomic programmatic scene authoring.
pub struct FnScene<F> {
    id: String,
    render_fn: F,
}

impl<F> FnScene<F>
where
    F: FnMut(&RenderContext<'_>) -> [Hsbk; ZONE_COUNT] + Send + Sync,
{
    /// Wraps a closure or function as a named [`Scene`].
    #[must_use]
    pub fn new(id: impl Into<String>, render_fn: F) -> Self {
        Self {
            id: id.into(),
            render_fn,
        }
    }
}

impl<F> Scene for FnScene<F>
where
    F: FnMut(&RenderContext<'_>) -> [Hsbk; ZONE_COUNT] + Send + Sync,
{
    fn id(&self) -> &str {
        &self.id
    }

    fn render(&mut self, ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        (self.render_fn)(ctx)
    }
}

/// Closure-backed [`Effect`] adapter for ergonomic programmatic modulator or override authoring.
pub struct FnEffect<F> {
    id: String,
    apply_fn: F,
}

impl<F> FnEffect<F>
where
    F: FnMut(&RenderContext<'_>, &mut [Hsbk; ZONE_COUNT]) + Send + Sync,
{
    /// Wraps a closure or function as a named [`Effect`].
    #[must_use]
    pub fn new(id: impl Into<String>, apply_fn: F) -> Self {
        Self {
            id: id.into(),
            apply_fn,
        }
    }
}

impl<F> Effect for FnEffect<F>
where
    F: FnMut(&RenderContext<'_>, &mut [Hsbk; ZONE_COUNT]) + Send + Sync,
{
    fn id(&self) -> &str {
        &self.id
    }

    fn apply(&mut self, ctx: &RenderContext<'_>, zones: &mut [Hsbk; ZONE_COUNT]) {
        (self.apply_fn)(ctx, zones);
    }
}

/// Neutral blank pass-through scene emitting `[Hsbk::OFF; 60]`.
#[derive(Debug, Clone)]
pub struct BlankScene {
    id: String,
}

impl BlankScene {
    /// Creates a blank scene with the given slot ID.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl Default for BlankScene {
    fn default() -> Self {
        Self::new("blank")
    }
}

impl Scene for BlankScene {
    fn id(&self) -> &str {
        &self.id
    }

    fn render(&mut self, _ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        [Hsbk::OFF; ZONE_COUNT]
    }
}

/// Neutral uniform fill scene strictly for hardware color/connectivity verification.
#[derive(Debug, Clone)]
pub struct SolidTestScene {
    id: String,
    color: Hsbk,
}

impl SolidTestScene {
    /// Creates a solid-color test scene emitting `color` across all 60 zones.
    #[must_use]
    pub fn new(id: impl Into<String>, color: Hsbk) -> Self {
        Self {
            id: id.into(),
            color,
        }
    }

    /// Updates the test color.
    pub fn set_color(&mut self, color: Hsbk) {
        self.color = color;
    }

    /// Returns the configured test color.
    #[must_use]
    pub const fn color(&self) -> Hsbk {
        self.color
    }
}

impl Scene for SolidTestScene {
    fn id(&self) -> &str {
        &self.id
    }

    fn render(&mut self, _ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        [self.color; ZONE_COUNT]
    }
}

/// Neutral unstyled test pattern modes for verifying physical 60-zone addressing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneIndexTestMode {
    /// Neutral white linear brightness ramp from zone `0` (`0.0`) to zone `59` (`brightness`).
    LinearRamp,
    /// Illuminates a single zone at `index` (clamped to `0..ZONE_COUNT`); all other zones are off.
    SingleZone { index: usize },
    /// Illuminates even-indexed zones only (even = `color`, odd = `OFF`) for parity checks.
    EvenZonesOnly,
}

/// Neutral zone-index verification generator strictly for hardware addressing diagnostics.
#[derive(Debug, Clone)]
pub struct ZoneIndexTestScene {
    id: String,
    mode: ZoneIndexTestMode,
    brightness: f32,
    kelvin: u16,
}

impl ZoneIndexTestScene {
    /// Creates a neutral zone-index test scene.
    #[must_use]
    pub fn new(id: impl Into<String>, mode: ZoneIndexTestMode) -> Self {
        Self {
            id: id.into(),
            mode,
            brightness: 1.0,
            kelvin: Hsbk::DEFAULT_KELVIN,
        }
    }

    /// Sets normalized brightness `[0.0, 1.0]` used by the test pattern.
    #[must_use]
    pub fn with_brightness(mut self, brightness: f32) -> Self {
        self.brightness = if brightness.is_finite() {
            brightness.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self
    }

    /// Sets color temperature in Kelvin.
    #[must_use]
    pub const fn with_kelvin(mut self, kelvin: u16) -> Self {
        self.kelvin = kelvin;
        self
    }
}

impl Scene for ZoneIndexTestScene {
    fn id(&self) -> &str {
        &self.id
    }

    fn render(&mut self, ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        let mut zones = [Hsbk::OFF; ZONE_COUNT];
        match self.mode {
            ZoneIndexTestMode::LinearRamp => {
                for (idx, zone) in zones.iter_mut().enumerate() {
                    let coord = ctx.zones[idx];
                    *zone = Hsbk::from_normalized(0.0, 0.0, coord * self.brightness, self.kelvin);
                }
            }
            ZoneIndexTestMode::SingleZone { index } => {
                let clamped = index.min(ZONE_COUNT - 1);
                zones[clamped] = Hsbk::from_normalized(0.0, 0.0, self.brightness, self.kelvin);
            }
            ZoneIndexTestMode::EvenZonesOnly => {
                let lit = Hsbk::from_normalized(0.0, 0.0, self.brightness, self.kelvin);
                for (idx, zone) in zones.iter_mut().enumerate() {
                    if idx % 2 == 0 {
                        *zone = lit;
                    }
                }
            }
        }
        zones
    }
}

/// Default scene slot ID for the constant warm-white strip scene.
pub const BASIC_WARM_WHITE_SCENE_ID: &str = "Basic Warm White Strip";

/// Default scene slot ID for passthrough control from external apps (e.g., LIFX app).
pub const PASSTHROUGH_SCENE_ID: &str = "Passthrough";

/// Default scene slot ID for the pre-chorus glitch-to-dark transition scene.
pub const TRANSITION_SCENE_ID: &str = "Transition";

/// Default scene slot ID for the 3-band audio strip visualizer.
pub const AUDIO_BAND_SPLIT_SCENE_ID: &str = "Music";

/// Scene slot ID for the manual 3-band audio strip visualizer (ignores Rekordbox phrases).
pub const MUSIC_MANUAL_SCENE_ID: &str = "Music (Manual)";

/// Warm white color (`2350 K`) shared by `Basic Warm White Strip` and `Transition` while waiting.
pub const WARM_WHITE_HSBK: Hsbk = Hsbk::new(0, 0, u16::MAX, 2350);

/// Default normalized brightness (`50%`) for `Basic Warm White Strip` and `Transition`.
pub const DEFAULT_WARM_WHITE_BRIGHTNESS: f32 = 0.5;

fn shuffled_zone_order() -> [usize; ZONE_COUNT] {
    let mut order = [0usize; ZONE_COUNT];
    for (i, slot) in order.iter_mut().enumerate() {
        *slot = i;
    }
    let mut state: u64 = 0x5EED_CAFE_BABE_1337;
    let mut j = ZONE_COUNT - 1;
    while j > 0 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let k = ((state >> 32) as usize) % (j + 1);
        order.swap(j, k);
        j -= 1;
    }
    order
}

fn glitch_brightness(zone_idx: usize, tick: u32) -> f32 {
    let mut h = (zone_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ u64::from(tick).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    if (h % 10) < 4 {
        0.0
    } else {
        0.25 + 0.75 * (((h >> 8) % 100) as f32 / 99.0)
    }
}

/// Renders a soft, organic, fireplace-inspired warm-white glow (`2250 K–2750 K`, `sat = 0.0`)
/// across all 60 zones using slow, non-flickery sine waves, letting valleys dim completely off.
fn render_warm_glow_zones(elapsed_secs: f32, brightness: f32) -> [Hsbk; ZONE_COUNT] {
    let base_bri = brightness.clamp(0.0, 1.0);
    let mut zones = [Hsbk::OFF; ZONE_COUNT];
    for (idx, zone) in zones.iter_mut().enumerate() {
        let x = idx as f32 / (ZONE_COUNT - 1) as f32;
        let w1 = (elapsed_secs * 0.09 + x * std::f32::consts::TAU * 2.0).sin();
        let w2 = (elapsed_secs * 0.14 - x * std::f32::consts::TAU * 3.5).sin();
        let w3 = (elapsed_secs * 0.055).sin();
        let u = ((0.45 * w1 + 0.35 * w2 + 0.20 * w3) * 0.5 + 0.5).clamp(0.0, 1.0);
        let sculpted = ((u - 0.15) / 0.85).clamp(0.0, 1.0);
        let zone_bri = base_bri * sculpted.powf(1.35);
        // Longer spatial wavelength (~1 cycle across all 60 zones) so temperature shifts span wide regions.
        let tw = (elapsed_secs * 0.07 + x * std::f32::consts::TAU * 0.9).sin();
        let temp_wave = (tw * 0.5 + 0.5).clamp(0.0, 1.0);
        let kelvin = (2250.0 + 500.0 * temp_wave).round() as u16;
        *zone = Hsbk::from_normalized(0.0, 0.0, zone_bri, kelvin);
    }
    zones
}

/// Soft, organic, non-audio-reactive glowing warm-white strip scene (`2250 K–2750 K`).
#[derive(Debug, Clone)]
pub struct WarmGlowScene {
    id: String,
    brightness: f32,
    elapsed_secs: f32,
}

impl WarmGlowScene {
    /// Creates a [`WarmGlowScene`] with the given slot ID and default `50%` brightness.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            brightness: DEFAULT_WARM_WHITE_BRIGHTNESS,
            elapsed_secs: 0.0,
        }
    }

    /// Sets the normalized warm-white brightness `[0.0, 1.0]`.
    #[must_use]
    pub const fn with_brightness(mut self, brightness: f32) -> Self {
        self.brightness = brightness.clamp(0.0, 1.0);
        self
    }
}

impl Scene for WarmGlowScene {
    fn id(&self) -> &str {
        &self.id
    }

    fn render(&mut self, ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        self.elapsed_secs += ctx.delta_time.as_secs_f32();
        render_warm_glow_zones(self.elapsed_secs, self.brightness)
    }

    fn brightness_mode(&self) -> SceneBrightnessMode {
        SceneBrightnessMode::MasterOnly
    }
}

/// Visual source held by [`TransitionScene`] before and during the 14-beat glitch drop-off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionSource {
    /// Continues running the soft `WarmGlowScene` (`2250 K–2750 K`).
    WarmGlow,
    /// Holds a captured 60-zone snapshot (from `Passthrough`, `Music`, or any other scene).
    Snapshot(Box<[Hsbk; ZONE_COUNT]>),
}

#[derive(Debug, Clone)]
struct TransitionSharedState {
    source: TransitionSource,
    brightness: f32,
}

/// Thread-safe handle for updating [`TransitionScene`]'s captured source or warm-white brightness.
#[derive(Debug, Clone)]
pub struct TransitionStateHandle {
    shared: Arc<Mutex<TransitionSharedState>>,
}

impl TransitionStateHandle {
    /// Switches [`TransitionScene`] to render the soft warm-white glow.
    pub fn set_warm_glow(&self) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .source = TransitionSource::WarmGlow;
    }

    /// Captures a 60-zone [`Hsbk`] snapshot for [`TransitionScene`] to hold and glitch-drop.
    pub fn set_snapshot(&self, zones: [Hsbk; ZONE_COUNT]) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .source = TransitionSource::Snapshot(Box::new(zones));
    }

    /// Updates the normalized warm-white brightness `[0.0, 1.0]` used in [`TransitionSource::WarmGlow`].
    pub fn set_brightness(&self, brightness: f32) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .brightness = brightness.clamp(0.0, 1.0);
    }
}

/// Surprise pre-chorus transition scene:
/// - Holds its captured source (soft `2250 K–2750 K` warm-white glow or a 60-zone snapshot from
///   `Passthrough`, `Music`, etc.) while waiting for an upcoming `Chorus` (`count_in > 16` or no chorus queued).
/// - At `16..=2` beats before `Chorus`, zones start flickering and drop out on a quadratic ease-in curve over 14 beats.
/// - Holds completely dark (`OFF`) for the final 2 beats before `Chorus` begins.
#[derive(Debug, Clone)]
pub struct TransitionScene {
    id: String,
    drop_order: [usize; ZONE_COUNT],
    shared: Arc<Mutex<TransitionSharedState>>,
    elapsed_secs: f32,
}

impl TransitionScene {
    /// Creates a [`TransitionScene`] with the given slot ID.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            drop_order: shuffled_zone_order(),
            shared: Arc::new(Mutex::new(TransitionSharedState {
                source: TransitionSource::WarmGlow,
                brightness: DEFAULT_WARM_WHITE_BRIGHTNESS,
            })),
            elapsed_secs: 0.0,
        }
    }

    /// Returns a cloneable [`TransitionStateHandle`] for updating source snapshots or brightness.
    #[must_use]
    pub fn state_handle(&self) -> TransitionStateHandle {
        TransitionStateHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Sets the normalized warm-white brightness `[0.0, 1.0]`.
    #[must_use]
    pub fn with_brightness(self, brightness: f32) -> Self {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .brightness = brightness.clamp(0.0, 1.0);
        self
    }
}

impl Scene for TransitionScene {
    fn id(&self) -> &str {
        &self.id
    }

    fn brightness_mode(&self) -> SceneBrightnessMode {
        let guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.source {
            TransitionSource::WarmGlow => SceneBrightnessMode::MasterOnly,
            TransitionSource::Snapshot(_) => SceneBrightnessMode::Unscaled,
        }
    }

    fn render(&mut self, ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        self.elapsed_secs += ctx.delta_time.as_secs_f32();
        let mut zones = {
            let guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            match &guard.source {
                TransitionSource::WarmGlow => {
                    render_warm_glow_zones(self.elapsed_secs, guard.brightness)
                }
                TransitionSource::Snapshot(snapshot) => **snapshot,
            }
        };

        let next_is_chorus =
            PhraseCategory::from_label(ctx.phrase.next_label.as_deref()) == PhraseCategory::Chorus;
        let Some(count_in) = ctx.phrase.count_in_beats else {
            return zones;
        };
        if !next_is_chorus || count_in > 16 {
            return zones;
        }

        let beat_frac = if ctx.clock.quantum_phase.is_finite() {
            ctx.clock.quantum_phase.fract().clamp(0.0, 0.9999) as f32
        } else {
            0.0
        };
        let remaining_beats = (count_in as f32 - beat_frac).clamp(0.0, 16.0);
        if remaining_beats <= 2.0 {
            return [Hsbk::OFF; ZONE_COUNT];
        }

        let t = ((16.0 - remaining_beats) / 14.0).clamp(0.0, 1.0);
        // Quadratic ease-in: gradual at first (mostly flickering), accelerating drop-off toward the end.
        let falloff_progress = t * t;
        let dropped_count = (falloff_progress * ZONE_COUNT as f32).floor() as usize;
        let flicker_window = 2 + (t * 8.0).round() as usize;
        let tick = ((16.0 - remaining_beats) * 16.0).floor() as u32;

        for (rank, &zone_idx) in self.drop_order.iter().enumerate() {
            if rank < dropped_count {
                zones[zone_idx] = Hsbk::OFF;
            } else if rank < dropped_count + flicker_window {
                zones[zone_idx] = zones[zone_idx].scaled_brightness(glitch_brightness(zone_idx, tick));
            }
        }
        zones
    }
}

/// Analogous hues (degrees) spaced 60° apart: `0°` (Low/Bass), `60°` (Mid), `120°` (High).
pub const DEFAULT_BAND_SPLIT_HUES_DEG: [f32; 3] = [0.0, 60.0, 120.0];

/// Default hue rotation speed: one full 360° revolution every 5 minutes (300 seconds).
pub const DEFAULT_BAND_SPLIT_ROTATION_DEG_PER_SEC: f32 = 360.0 / 300.0;

fn random_start_hue_deg() -> f32 {
    use std::hash::{BuildHasher, RandomState};
    let hash = RandomState::new().hash_one(0u8);
    ((hash % 36_000) as f32) / 100.0
}

/// Parameterized audio-reactive scene that maps `ctx.audio.band_energies` across the 60-zone
/// strip, scaling each band's `[0.5, 1.0]` amplitude linearly to `[0.0, 1.0]` brightness
/// (off below `0.5`) and slowly rotating the hue palette around the color wheel.
///
/// With 3 bands (`Low`, `Mid`, `High`), the strip repeats a 12-zone `2, 4, 2, 4` layout
/// across all 60 zones (5 full cycles):
/// - `0..=1` (mod 12): `High` (2 zones)
/// - `2..=5` (mod 12): `Low` / Bass (4 zones)
/// - `6..=7` (mod 12): `Mid` (2 zones)
/// - `8..=11` (mod 12): `Low` / Bass (4 zones)
#[derive(Debug, Clone, PartialEq)]
pub struct BandSplitScene {
    id: String,
    section_hues_deg: Vec<f32>,
    hue_offset_deg: f32,
    rotation_deg_per_sec: f32,
    saturation: f32,
    kelvin: u16,
    ignore_phrases: bool,
}

impl BandSplitScene {
    /// Creates a [`BandSplitScene`] starting at a random hue offset and rotating 360° every 5 minutes.
    #[must_use]
    pub fn new(id: impl Into<String>, section_hues_deg: Vec<f32>) -> Self {
        Self {
            id: id.into(),
            section_hues_deg,
            hue_offset_deg: random_start_hue_deg(),
            rotation_deg_per_sec: DEFAULT_BAND_SPLIT_ROTATION_DEG_PER_SEC,
            saturation: 1.0,
            kelvin: Hsbk::DEFAULT_KELVIN,
            ignore_phrases: false,
        }
    }

    /// When `true`, ignores Rekordbox phrase metadata and uses `ctx.manual_music_mode` + `MasterOnly` brightness.
    #[must_use]
    pub const fn with_ignore_phrases(mut self, ignore_phrases: bool) -> Self {
        self.ignore_phrases = ignore_phrases;
        self
    }

    /// Sets the current hue offset in degrees `[0.0, 360.0)`.
    #[must_use]
    pub fn with_hue_offset_deg(mut self, hue_offset_deg: f32) -> Self {
        self.hue_offset_deg = if hue_offset_deg.is_finite() {
            hue_offset_deg.rem_euclid(360.0)
        } else {
            0.0
        };
        self
    }

    /// Sets the hue rotation speed in degrees per second (`0.0` disables rotation).
    #[must_use]
    pub fn with_rotation_deg_per_sec(mut self, rotation_deg_per_sec: f32) -> Self {
        self.rotation_deg_per_sec = if rotation_deg_per_sec.is_finite() {
            rotation_deg_per_sec
        } else {
            0.0
        };
        self
    }

    /// Sets normalized saturation in `[0.0, 1.0]`.
    #[must_use]
    pub const fn with_saturation(mut self, saturation: f32) -> Self {
        self.saturation = saturation;
        self
    }

    /// Sets color temperature in Kelvin.
    #[must_use]
    pub const fn with_kelvin(mut self, kelvin: u16) -> Self {
        self.kelvin = kelvin;
        self
    }
}

fn band_brightness(ctx: &RenderContext<'_>, band_index: usize) -> f32 {
    let raw_level = ctx.audio.band_energies.get(band_index).copied().unwrap_or(0.0);
    if raw_level.is_finite() {
        ((raw_level.clamp(0.0, 1.0) - 0.5) * 2.0).max(0.0)
    } else {
        0.0
    }
}

impl Scene for BandSplitScene {
    fn id(&self) -> &str {
        &self.id
    }

    fn render(&mut self, ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        let count = self.section_hues_deg.len();
        if count == 0 {
            return [Hsbk::OFF; ZONE_COUNT];
        }

        if !ctx.delta_time.is_zero() && self.rotation_deg_per_sec != 0.0 {
            self.hue_offset_deg = (self.hue_offset_deg
                + self.rotation_deg_per_sec * ctx.delta_time.as_secs_f32())
            .rem_euclid(360.0);
        }

        let (is_chorus, is_down) = if self.ignore_phrases {
            (
                ctx.manual_music_mode == ManualMusicMode::Chorus,
                ctx.manual_music_mode == ManualMusicMode::Down,
            )
        } else {
            let phrase_cat = PhraseCategory::from_label(ctx.phrase.label.as_deref());
            (
                phrase_cat == PhraseCategory::Chorus,
                matches!(phrase_cat, PhraseCategory::Down | PhraseCategory::Outro),
            )
        };
        if is_down {
            let peak_bri = if ctx.audio.peak_level.is_finite() {
                ctx.audio.peak_level.clamp(0.0, 1.0)
            } else {
                0.0
            };
            return [Hsbk::from_normalized(0.0, 0.0, peak_bri, 2700); ZONE_COUNT];
        }

        let mut zones = [Hsbk::OFF; ZONE_COUNT];
        if count == 3 && ZONE_COUNT == 60 {
            let low_bri = band_brightness(ctx, 0);
            let mid_bri = band_brightness(ctx, 1);
            let high_bri = band_brightness(ctx, 2);

            let low_hue = (self.section_hues_deg[0] + self.hue_offset_deg).rem_euclid(360.0);
            let mid_hue = (self.section_hues_deg[1] + self.hue_offset_deg).rem_euclid(360.0);
            let high_hue = (self.section_hues_deg[2] + self.hue_offset_deg).rem_euclid(360.0);

            let beat = if ctx.clock.quantum_phase.is_finite() {
                (ctx.clock.quantum_phase.floor() as i64).rem_euclid(4) as usize
            } else {
                0
            };

            for (idx, zone) in zones.iter_mut().enumerate() {
                let pair_offset = ((idx / 12) % 2) * 2;
                let (hue_deg, brightness, sub_idx) = match idx % 12 {
                    p @ (0 | 1) => (high_hue, high_bri, pair_offset + p),
                    p @ 2..=5 => (low_hue, low_bri, p - 2),
                    p @ (6 | 7) => (mid_hue, mid_bri, pair_offset + (p - 6)),
                    p @ 8..=11 => (low_hue, low_bri, p - 8),
                    _ => (0.0, 0.0, 0),
                };
                let lit_bri = if is_chorus && sub_idx != beat {
                    0.0
                } else {
                    brightness
                };
                *zone = Hsbk::from_normalized(hue_deg, self.saturation, lit_bri, self.kelvin);
            }
            return zones;
        }

        for (idx, zone) in zones.iter_mut().enumerate() {
            let section = (idx * count) / ZONE_COUNT;
            let hue_deg = (self.section_hues_deg[section] + self.hue_offset_deg).rem_euclid(360.0);
            let brightness = band_brightness(ctx, section);
            *zone = Hsbk::from_normalized(hue_deg, self.saturation, brightness, self.kelvin);
        }
        zones
    }

    fn rotate_hue(&mut self, degrees: f32) {
        if degrees.is_finite() {
            self.hue_offset_deg = (self.hue_offset_deg + degrees).rem_euclid(360.0);
        }
    }

    fn brightness_mode(&self) -> SceneBrightnessMode {
        if self.ignore_phrases {
            SceneBrightnessMode::MasterOnly
        } else {
            SceneBrightnessMode::Standard
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ClockState;

    fn dummy_ctx<'a>(
        clock: &'a ClockSnapshot,
        phrase: &'a PhraseState,
        audio: &'a AudioSignals,
        overrides: &'a BTreeSet<String>,
    ) -> RenderContext<'a> {
        RenderContext {
            clock,
            phrase,
            audio,
            zones: &ZONE_COORDS,
            active_overrides: overrides,
            beat_crossed: false,
            bar_crossed: false,
            delta_time: Duration::ZERO,
            manual_music_mode: ManualMusicMode::Default,
        }
    }

    #[test]
    fn zone_coords_span_zero_to_one_across_60_zones() {
        assert_eq!(ZONE_COORDS.len(), 60);
        assert_eq!(ZONE_COORDS[0], 0.0);
        assert!((ZONE_COORDS[59] - 1.0).abs() < f32::EPSILON);
        for pair in ZONE_COORDS.windows(2) {
            assert!(pair[1] > pair[0]);
        }
    }

    #[test]
    fn neutral_test_generators_produce_deterministic_buffers() {
        let clock = ClockState::default();
        let phrase = PhraseState::default();
        let audio = AudioSignals::default();
        let overrides = BTreeSet::new();
        let ctx = dummy_ctx(&clock, &phrase, &audio, &overrides);

        let mut blank = BlankScene::default();
        assert_eq!(blank.render(&ctx), [Hsbk::OFF; ZONE_COUNT]);

        let test_color = Hsbk::new(0, 0, 32768, 4000);
        let mut solid = SolidTestScene::new("solid", test_color);
        assert_eq!(solid.render(&ctx), [test_color; ZONE_COUNT]);

        let mut single = ZoneIndexTestScene::new("single", ZoneIndexTestMode::SingleZone { index: 12 })
            .with_brightness(0.5);
        let out = single.render(&ctx);
        assert_eq!(out[12].brightness, 32768);
        assert_eq!(out[11], Hsbk::OFF);
        assert_eq!(out[13], Hsbk::OFF);

        let mut ramp = ZoneIndexTestScene::new("ramp", ZoneIndexTestMode::LinearRamp);
        let ramp_out = ramp.render(&ctx);
        assert_eq!(ramp_out[0].brightness, 0);
        assert_eq!(ramp_out[59].brightness, u16::MAX);
        assert!(ramp_out[30].brightness > ramp_out[10].brightness);
    }

    #[test]
    fn band_split_scene_maps_three_sections_to_distinct_hues_and_band_brightness() {
        let clock = ClockState::default();
        let phrase = PhraseState::default();
        let audio = AudioSignals {
            // Low=0.75 (50% spread/bri), Mid=0.75 (50% bri), High=1.0 (100% bri)
            band_energies: vec![0.75, 0.75, 1.0],
            onset: false,
            peak_level: 1.0,
        };
        let overrides = BTreeSet::new();
        let ctx = dummy_ctx(&clock, &phrase, &audio, &overrides);

        let mut scene = BandSplitScene::new(
            AUDIO_BAND_SPLIT_SCENE_ID,
            DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
        )
        .with_hue_offset_deg(0.0)
        .with_rotation_deg_per_sec(0.0);
        let out = scene.render(&ctx);

        // High: 2 zones at offsets 0..2 of every 12-zone cycle
        let expected_high_hue = Hsbk::from_normalized(120.0, 1.0, 1.0, Hsbk::DEFAULT_KELVIN).hue;
        for &z in &[0, 1, 12, 13, 24, 25, 36, 37, 48, 49] {
            assert_eq!(out[z].hue, expected_high_hue, "zone {z} should be high");
            assert_eq!(out[z].saturation, u16::MAX);
            assert_eq!(out[z].brightness, u16::MAX);
        }

        // Mid: 2 zones at offsets 6..8 of every 12-zone cycle
        let expected_mid_hue = Hsbk::from_normalized(60.0, 1.0, 0.5, Hsbk::DEFAULT_KELVIN).hue;
        for &z in &[6, 7, 18, 19, 30, 31, 42, 43, 54, 55] {
            assert_eq!(out[z].hue, expected_mid_hue, "zone {z} should be mid");
            assert_eq!(out[z].saturation, u16::MAX);
            assert!((f32::from(out[z].brightness) / f32::from(u16::MAX) - 0.5).abs() < 0.001);
        }

        // Low/Bass: 4 zones at offsets 2..6 and 8..12 of every 12-zone cycle
        for &z in &[2, 5, 8, 11, 14, 17, 20, 23, 26, 29, 32, 35, 38, 41, 44, 47, 50, 53, 56, 59] {
            assert_eq!(out[z].hue, 0, "zone {z} should be low");
            assert!((f32::from(out[z].brightness) / f32::from(u16::MAX) - 0.5).abs() < 0.001);
        }
    }

    #[test]
    fn band_split_scene_rotates_hues_360_degrees_in_five_minutes() {
        let clock = ClockState::default();
        let phrase = PhraseState::default();
        let audio = AudioSignals {
            band_energies: vec![1.0, 1.0, 1.0],
            onset: false,
            peak_level: 1.0,
        };
        let overrides = BTreeSet::new();
        let mut ctx = dummy_ctx(&clock, &phrase, &audio, &overrides);
        ctx.delta_time = Duration::from_secs(150);

        let mut scene = BandSplitScene::new(
            AUDIO_BAND_SPLIT_SCENE_ID,
            DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
        )
        .with_hue_offset_deg(0.0);

        // After 150s (half of 5 min), Low hue should advance by 180 deg.
        let out_half = scene.render(&ctx);
        let expected_180 = Hsbk::from_normalized(180.0, 1.0, 1.0, Hsbk::DEFAULT_KELVIN).hue;
        assert_eq!(out_half[29].hue, expected_180);

        // After another 150s (full 5 min), Low hue should wrap back to 0 deg.
        let out_full = scene.render(&ctx);
        assert_eq!(out_full[29].hue, 0);
    }

    #[test]
    fn band_split_scene_chorus_steps_forward_per_beat() {
        let phrase = PhraseState {
            label: Some("Chorus 1".to_owned()),
            ..PhraseState::default()
        };
        let audio = AudioSignals {
            band_energies: vec![1.0, 1.0, 1.0],
            onset: false,
            peak_level: 1.0,
        };
        let overrides = BTreeSet::new();
        let mut scene = BandSplitScene::new(
            AUDIO_BAND_SPLIT_SCENE_ID,
            DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
        )
        .with_hue_offset_deg(0.0)
        .with_rotation_deg_per_sec(0.0);

        for beat in 0..4usize {
            let clock = ClockState::from_beat(
                crate::types::ClockSourceKind::Internal,
                120.0,
                beat as f64 + 0.1,
                4.0,
                true,
                0,
                std::time::Instant::now(),
            );
            let ctx = dummy_ctx(&clock, &phrase, &audio, &overrides);
            let out = scene.render(&ctx);

            // High section across 24-zone cycle: steps 0, 1, 12, 13 (and repeating at +24)
            let high_zones = [0usize, 1, 12, 13];
            for (sub, &hz) in high_zones.iter().enumerate() {
                let expected = if sub == beat { u16::MAX } else { 0 };
                assert_eq!(out[hz].brightness, expected, "beat {beat} high zone {hz}");
                assert_eq!(out[hz + 24].brightness, expected, "beat {beat} repeated high zone {}", hz + 24);
            }

            // Low section (2..=5): steps 2, 3, 4, 5 (and repeating every 12 zones)
            for sub in 0..4 {
                let expected = if sub == beat { u16::MAX } else { 0 };
                assert_eq!(out[2 + sub].brightness, expected, "beat {beat} zone {}", 2 + sub);
                assert_eq!(out[26 + sub].brightness, expected, "beat {beat} repeated low zone {}", 26 + sub);
                assert_eq!(out[50 + sub].brightness, expected, "beat {beat} repeated low zone {}", 50 + sub);
            }

            // Mid section across 24-zone cycle: steps 6, 7, 18, 19 (and repeating at +24)
            let mid_zones = [6usize, 7, 18, 19];
            for (sub, &mz) in mid_zones.iter().enumerate() {
                let expected = if sub == beat { u16::MAX } else { 0 };
                assert_eq!(out[mz].brightness, expected, "beat {beat} mid zone {mz}");
                assert_eq!(out[mz + 24].brightness, expected, "beat {beat} repeated mid zone {}", mz + 24);
            }
        }
    }

    #[test]
    fn band_split_scene_down_phrase_renders_warm_white_from_peak_level() {
        let clock = ClockState::default();
        let audio = AudioSignals {
            band_energies: vec![0.0, 0.0, 0.0],
            onset: false,
            peak_level: 0.6,
        };
        let overrides = BTreeSet::new();
        let expected = Hsbk::from_normalized(0.0, 0.0, 0.6, 2700);

        for label in ["Down 1", "Outro 1"] {
            let phrase = PhraseState {
                label: Some(label.to_owned()),
                ..PhraseState::default()
            };
            let ctx = dummy_ctx(&clock, &phrase, &audio, &overrides);

            let mut scene = BandSplitScene::new(
                AUDIO_BAND_SPLIT_SCENE_ID,
                DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
            );
            let out = scene.render(&ctx);
            for (idx, zone) in out.iter().enumerate() {
                assert_eq!(
                    *zone, expected,
                    "zone {idx} should be warm white at peak_level for {label}"
                );
            }
        }
    }

    #[test]
    fn transition_scene_holds_warm_white_then_drops_zones_over_14_beats_and_blacks_out_for_2() {
        let mut scene = TransitionScene::new(TRANSITION_SCENE_ID);
        let audio = AudioSignals::default();
        let overrides = BTreeSet::new();
        let clock = ClockState::default();

        let max_bri = Hsbk::from_normalized(0.0, 0.0, DEFAULT_WARM_WHITE_BRIGHTNESS, 2750).brightness;

        // 1. Not heading into Chorus -> soft warm-white glow across all 60 zones (some valleys off, peaks glowing).
        let verse = PhraseState {
            label: Some("Verse 1".to_owned()),
            next_label: Some("Up 1".to_owned()),
            count_in_beats: Some(8),
            ..PhraseState::default()
        };
        let out = scene.render(&dummy_ctx(&clock, &verse, &audio, &overrides));
        assert!(out.iter().all(|z| z.saturation == 0 && (2250..=2750).contains(&z.kelvin)));
        assert!(out.iter().all(|z| z.brightness <= max_bri + 2));
        assert!(out.iter().any(|z| z.brightness == 0));
        assert!(out.iter().any(|z| z.brightness > max_bri / 2));

        // 2. Chorus queued, > 16 beats away -> soft warm-white glow.
        let far_chorus = PhraseState {
            label: Some("Up 1".to_owned()),
            next_label: Some("Chorus 1".to_owned()),
            count_in_beats: Some(20),
            ..PhraseState::default()
        };
        let out = scene.render(&dummy_ctx(&clock, &far_chorus, &audio, &overrides));
        assert!(out.iter().all(|z| z.brightness <= max_bri + 2));

        // 3. Ease-in curve: at 9 beats left (t = 0.5, t^2 = 0.25 -> 15 dropped)
        //    more zones remain lit than near the end at 4 beats left (t^2 ~ 0.73 -> 44 dropped).
        let mid_falloff = PhraseState {
            label: Some("Up 1".to_owned()),
            next_label: Some("Chorus 1".to_owned()),
            count_in_beats: Some(9),
            ..PhraseState::default()
        };
        let out_mid = scene.render(&dummy_ctx(&clock, &mid_falloff, &audio, &overrides));
        let lit_mid = out_mid.iter().filter(|z| z.brightness > 0).count();

        let late_falloff = PhraseState {
            label: Some("Up 1".to_owned()),
            next_label: Some("Chorus 1".to_owned()),
            count_in_beats: Some(4),
            ..PhraseState::default()
        };
        let out_late = scene.render(&dummy_ctx(&clock, &late_falloff, &audio, &overrides));
        let lit_late = out_late.iter().filter(|z| z.brightness > 0).count();
        assert!(lit_mid > lit_late, "expected more lit zones at midpoint ({lit_mid}) than near end ({lit_late})");

        // 4. Final 2 beats (count_in <= 2) -> completely dark.
        for beats_left in [2, 1] {
            let dark_phrase = PhraseState {
                label: Some("Up 1".to_owned()),
                next_label: Some("Chorus 1".to_owned()),
                count_in_beats: Some(beats_left),
                ..PhraseState::default()
            };
            let out = scene.render(&dummy_ctx(&clock, &dark_phrase, &audio, &overrides));
            assert_eq!(out, [Hsbk::OFF; ZONE_COUNT], "expected dark at {beats_left} beats left");
        }
    }

    #[test]
    fn band_split_manual_scene_ignores_rekordbox_phrases_and_uses_manual_mode() {
        let clock = ClockState::default();
        let audio = AudioSignals {
            band_energies: vec![1.0, 1.0, 1.0],
            peak_level: 0.75,
            ..AudioSignals::default()
        };
        let overrides = BTreeSet::new();
        let mut scene =
            BandSplitScene::new(MUSIC_MANUAL_SCENE_ID, DEFAULT_BAND_SPLIT_HUES_DEG.to_vec())
                .with_ignore_phrases(true);
        assert_eq!(scene.brightness_mode(), SceneBrightnessMode::MasterOnly);

        // Even when Rekordbox reports "Down", Default manual mode renders the 3-band color split.
        let rb_down = PhraseState {
            label: Some("Down 1".to_owned()),
            ..PhraseState::default()
        };
        let mut ctx = dummy_ctx(&clock, &rb_down, &audio, &overrides);
        ctx.manual_music_mode = ManualMusicMode::Default;
        let default_out = scene.render(&ctx);
        assert!(default_out.iter().all(|z| z.saturation > 0 && z.brightness > 0));

        // Manual Chorus mode lights 1 zone per 4-beat block even if Rekordbox says "Intro".
        let rb_intro = PhraseState {
            label: Some("Intro".to_owned()),
            ..PhraseState::default()
        };
        let mut ctx = dummy_ctx(&clock, &rb_intro, &audio, &overrides);
        ctx.manual_music_mode = ManualMusicMode::Chorus;
        let chorus_out = scene.render(&ctx);
        let lit_count = chorus_out.iter().filter(|z| z.brightness > 0).count();
        assert_eq!(lit_count, 16);

        // Manual Down mode renders uniform 2700K warm white scaled by peak_level.
        let mut ctx = dummy_ctx(&clock, &rb_intro, &audio, &overrides);
        ctx.manual_music_mode = ManualMusicMode::Down;
        let down_out = scene.render(&ctx);
        assert_eq!(
            down_out,
            [Hsbk::from_normalized(0.0, 0.0, 0.75, 2700); ZONE_COUNT]
        );
    }
}
