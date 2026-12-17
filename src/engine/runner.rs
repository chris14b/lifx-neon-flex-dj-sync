//! Deterministic render core and async render-loop runner wired to [`SharedClock`] and [`PacerHandle`].

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::clock::SharedClock;
use crate::config::PhraseCategory;
use crate::engine::compositor::{Compositor, ModulationSlot, OverrideSlot};
use crate::engine::scene::{
    AUDIO_BAND_SPLIT_SCENE_ID, BASIC_WARM_WHITE_SCENE_ID, MUSIC_MANUAL_SCENE_ID,
    PASSTHROUGH_SCENE_ID, RenderContext, Scene, TRANSITION_SCENE_ID, TransitionStateHandle,
    ZONE_COORDS,
};
use crate::error::{LightsError, Result};
use crate::lifx::pacer::{FramePriority, PacerHandle, SwitchableTransportHandle};
use crate::lifx::protocol::{Waveform, WaveformParams};
use crate::types::{
    AudioSignals, ClockSnapshot, ClockSourceKind, Hsbk, ManualMusicMode, PhraseState, ShowState,
    StrobeDivision, StrobeTransportMode, ZONE_COUNT, ZoneFrame,
};

/// Default render engine evaluation rate (Hz).
///
/// Runs faster than the ~25 Hz LIFX UDP budget so UI strip previews stay smooth and
/// beat crossings are detected with low jitter; [`FramePacer`] handles rate-limiting
/// normal frames while preempting immediately for beats and overrides.
pub const DEFAULT_TICK_RATE_HZ: u16 = 60;

/// Default white strobe flash duration (ms ON time).
pub const DEFAULT_STROBE_FLASH_MS: u16 = 12;

/// Minimum configurable white strobe flash duration (ms ON time).
pub const MIN_STROBE_FLASH_MS: u16 = 5;

/// Maximum configurable white strobe flash duration (ms ON time).
pub const MAX_STROBE_FLASH_MS: u16 = 100;

/// Neutral crisp white color temperature used for strobe flashes.
pub const DEFAULT_STROBE_KELVIN: u16 = 5500;

/// Runtime strobe dispatch settings controlled from UI or [`crate::types::Action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrobeSettings {
    /// Whether strobe pulses use hardware `SetWaveform` (`103`) or `SetExtendedColorZones` (`510`).
    pub mode: StrobeTransportMode,
    /// Target ON pulse width in milliseconds (`[5, 100]`).
    pub flash_ms: u16,
    /// White color temperature in Kelvin.
    pub kelvin: u16,
}

impl Default for StrobeSettings {
    fn default() -> Self {
        Self {
            mode: StrobeTransportMode::default(),
            flash_ms: DEFAULT_STROBE_FLASH_MS,
            kelvin: DEFAULT_STROBE_KELVIN,
        }
    }
}

/// Configuration for [`RenderCore`] and [`RenderEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderEngineConfig {
    /// Target render evaluation frequency in Hz.
    pub tick_rate_hz: u16,
}

impl Default for RenderEngineConfig {
    fn default() -> Self {
        Self {
            tick_rate_hz: DEFAULT_TICK_RATE_HZ,
        }
    }
}

impl RenderEngineConfig {
    /// Validates configuration values.
    pub fn validate(&self) -> Result<()> {
        if self.tick_rate_hz == 0 {
            return Err(LightsError::InvalidInput(
                "render engine tick_rate_hz must be greater than 0".to_owned(),
            ));
        }
        Ok(())
    }

    /// Tick period corresponding to `tick_rate_hz`.
    #[must_use]
    pub fn tick_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.tick_rate_hz.max(1)))
    }
}

/// Live telemetry counters emitted by [`RenderCore`] and [`RenderEngineHandle`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderTelemetry {
    /// Total frames evaluated by the render loop.
    pub rendered_frames: u64,
    /// Total beat crossings detected while transport was playing.
    pub beat_crossings: u64,
    /// Total bar/quantum crossings detected while transport was playing.
    pub bar_crossings: u64,
    /// Total ticks dispatched with [`FramePriority::Override`].
    pub override_dispatches: u64,
    /// Monotonic timestamp of the most recent tick, if any.
    pub last_tick_at: Option<Instant>,
}

/// Output produced by a single deterministic [`RenderCore::step`].
#[derive(Debug, Clone, PartialEq)]
pub struct RenderTickReport {
    /// Zero-based sequential tick index.
    pub tick: u64,
    /// Final composed 60-zone frame buffer.
    pub frame: ZoneFrame,
    /// Dispatch priority assigned for the T3 [`FramePacer`].
    pub priority: FramePriority,
    /// Whether a beat boundary was crossed on this tick.
    pub beat_crossed: bool,
    /// Whether a bar/quantum boundary was crossed on this tick.
    pub bar_crossed: bool,
    /// Whether scene/override/blackout/master-brightness state changed on this tick.
    pub state_changed: bool,
    /// Optional hardware `SetWaveform(Pulse)` strobe command triggered on this tick.
    pub waveform_pulse: Option<WaveformParams>,
    /// Whether normal zone-frame streaming should be held back (waveform strobe or `Passthrough`).
    pub strobe_zone_hold: bool,
    /// Whether the async render loop should query `GetExtendedColorZones` to snapshot the strip.
    pub request_zone_capture: bool,
    /// Next sub-beat or flash-off deadline relevant for tight strobe scheduling.
    pub next_strobe_wakeup: Option<Instant>,
}

/// Per-deck phrase cache + DDJ-400 mixer state for early active-deck election.
///
/// Election priority: **Bass EQ** -> **Channel/Crossfader** -> **Rekordbox Master Deck**.
#[derive(Debug, Clone)]
struct DeckElectionState {
    deck_phrases: [PhraseState; 2],
    master_phrase: PhraseState,
    master_deck: Option<u8>,
    bass: [f32; 2],
    fader: [f32; 2],
    crossfader: f32,
    has_midi_bass: [bool; 2],
    has_midi_fader: [bool; 2],
}

impl Default for DeckElectionState {
    fn default() -> Self {
        Self {
            deck_phrases: [PhraseState::default(), PhraseState::default()],
            master_phrase: PhraseState::default(),
            master_deck: None,
            bass: [0.5, 0.5],
            fader: [0.0, 0.0],
            crossfader: 0.5,
            has_midi_bass: [false, false],
            has_midi_fader: [false, false],
        }
    }
}

impl DeckElectionState {
    fn effective_faders(&self) -> [f32; 2] {
        let cf1 = if self.crossfader <= 0.5 {
            1.0
        } else {
            (1.0 - self.crossfader) * 2.0
        };
        let cf2 = if self.crossfader >= 0.5 {
            1.0
        } else {
            self.crossfader * 2.0
        };
        [self.fader[0] * cf1, self.fader[1] * cf2]
    }

    fn elect_deck(&self) -> Option<u8> {
        let [eff1, eff2] = self.effective_faders();
        let any_fader = self.has_midi_fader[0] || self.has_midi_fader[1];
        if any_fader {
            if eff1 > 0.15 && eff2 <= 0.10 {
                return Some(1);
            }
            if eff2 > 0.15 && eff1 <= 0.10 {
                return Some(2);
            }
        }

        // 1. Bass EQ (primary during a blend).
        if self.has_midi_bass[0] || self.has_midi_bass[1] {
            let bass_diff = self.bass[0] - self.bass[1];
            if bass_diff > 0.08 {
                return Some(1);
            }
            if bass_diff < -0.08 {
                return Some(2);
            }
        }

        // 2. Fader fallback (when bass is tied).
        if any_fader {
            let fader_diff = eff1 - eff2;
            if fader_diff > 0.08 {
                return Some(1);
            }
            if fader_diff < -0.08 {
                return Some(2);
            }
        }

        // 3. Rekordbox Master Deck fallback.
        self.master_deck
    }

    fn has_phrase_data(p: &PhraseState) -> bool {
        p.label.is_some() || p.next_label.is_some() || p.count_in_beats.is_some()
    }

    fn resolve_phrase(&self) -> PhraseState {
        let elected = self.elect_deck();
        let mut out = match elected {
            Some(1) if Self::has_phrase_data(&self.deck_phrases[0]) => {
                self.deck_phrases[0].clone()
            }
            Some(2) if Self::has_phrase_data(&self.deck_phrases[1]) => {
                self.deck_phrases[1].clone()
            }
            _ => self.master_phrase.clone(),
        };
        out.master_deck = self.master_deck;
        out.active_deck = elected;
        out
    }
}

/// Synchronous, deterministic render-engine state machine.
///
/// Can be driven directly in deterministic unit tests or hosted by [`RenderEngine`].
#[derive(Debug)]
pub struct RenderCore {
    config: RenderEngineConfig,
    compositor: Compositor,
    state: ShowState,
    strobe: StrobeSettings,
    prev_beat_index: Option<i64>,
    prev_bar_index: Option<i64>,
    prev_clock_source: Option<ClockSourceKind>,
    prev_scene_id: Option<String>,
    prev_overrides: BTreeSet<String>,
    prev_active_strobe: Option<StrobeDivision>,
    strobe_origin: Option<(StrobeDivision, Instant)>,
    prev_strobe_pulse_index: Option<(StrobeDivision, u64)>,
    prev_strobe_lit: bool,
    strobe_flash_until: Option<Instant>,
    force_strobe_flash: bool,
    prev_scene_dark: bool,
    prev_blackout: bool,
    prev_effective_blackout: bool,
    prev_master_brightness: f32,
    last_dark_hue_rotation_at: Option<Instant>,
    force_override_dispatch: bool,
    force_beat_dispatch: bool,
    transition_handle: Option<TransitionStateHandle>,
    transition_from_external: bool,
    transition_capture_pending: bool,
    prev_phrase_category: PhraseCategory,
    deck_election: DeckElectionState,
    telemetry: RenderTelemetry,
}

impl RenderCore {
    /// Creates a new deterministic [`RenderCore`] with `compositor` and `initial_state`.
    pub fn new(
        config: RenderEngineConfig,
        compositor: Compositor,
        initial_state: ShowState,
    ) -> Result<Self> {
        config.validate()?;
        let prev_scene_id = initial_state.active_scene_id.clone();
        let prev_overrides = initial_state.active_overrides.clone();
        let prev_active_strobe = initial_state.active_strobe;
        let prev_scene_dark = initial_state.scene_dark;
        let prev_blackout = initial_state.blackout;
        let prev_effective_blackout =
            initial_state.blackout || is_pre_chorus_blackout(&initial_state.phrase);
        let prev_master_brightness = initial_state.master_brightness;
        let prev_phrase_category =
            PhraseCategory::from_label(initial_state.phrase.label.as_deref());

        Ok(Self {
            config,
            compositor,
            state: initial_state,
            strobe: StrobeSettings::default(),
            prev_beat_index: None,
            prev_bar_index: None,
            prev_clock_source: None,
            prev_scene_id,
            prev_overrides,
            prev_active_strobe,
            strobe_origin: None,
            prev_strobe_pulse_index: None,
            prev_strobe_lit: false,
            strobe_flash_until: None,
            force_strobe_flash: false,
            prev_scene_dark,
            prev_blackout,
            prev_effective_blackout,
            prev_master_brightness,
            last_dark_hue_rotation_at: None,
            force_override_dispatch: false,
            force_beat_dispatch: false,
            transition_handle: None,
            transition_from_external: false,
            transition_capture_pending: false,
            prev_phrase_category,
            deck_election: DeckElectionState::default(),
            telemetry: RenderTelemetry::default(),
        })
    }

    /// Returns the engine configuration.
    #[must_use]
    pub const fn config(&self) -> &RenderEngineConfig {
        &self.config
    }

    /// Returns current [`StrobeSettings`].
    #[must_use]
    pub const fn strobe_settings(&self) -> StrobeSettings {
        self.strobe
    }

    /// Updates the strobe transport mode (`Waveform` vs `ZoneFrames`).
    pub fn set_strobe_mode(&mut self, mode: StrobeTransportMode) {
        self.strobe.mode = mode;
        self.force_override_dispatch = true;
    }

    /// Updates the strobe ON flash duration in milliseconds (clamped to `[5, 100]`).
    pub fn set_strobe_flash_ms(&mut self, flash_ms: u16) {
        self.strobe.flash_ms = flash_ms.clamp(MIN_STROBE_FLASH_MS, MAX_STROBE_FLASH_MS);
    }

    /// Requests a single immediate brightest-white strobe flash on the next tick.
    pub fn request_strobe_flash(&mut self) {
        self.force_strobe_flash = true;
        self.force_override_dispatch = true;
    }

    /// Borrows the current [`ShowState`].
    #[must_use]
    pub const fn state(&self) -> &ShowState {
        &self.state
    }

    /// Mutably borrows the current [`ShowState`].
    pub fn state_mut(&mut self) -> &mut ShowState {
        &mut self.state
    }

    /// Borrows the [`Compositor`].
    #[must_use]
    pub const fn compositor(&self) -> &Compositor {
        &self.compositor
    }

    /// Mutably borrows the [`Compositor`].
    pub fn compositor_mut(&mut self) -> &mut Compositor {
        &mut self.compositor
    }

    /// Marks the next render tick to dispatch with [`FramePriority::Override`].
    pub fn request_override_dispatch(&mut self) {
        self.force_override_dispatch = true;
    }

    /// Marks the next render tick as a beat crossing dispatching with at least [`FramePriority::Beat`].
    pub fn request_beat_dispatch(&mut self) {
        self.force_beat_dispatch = true;
    }

    /// Attaches the shared [`TransitionStateHandle`] so [`RenderCore`] can switch
    /// `Transition` between `WarmGlow` and captured 60-zone snapshots.
    pub fn set_transition_handle(&mut self, handle: TransitionStateHandle) {
        self.transition_handle = Some(handle);
    }

    /// Completes an in-flight external LIFX zone capture for `Transition`.
    pub fn finish_transition_capture(&mut self, zones: Option<[Hsbk; ZONE_COUNT]>) {
        self.transition_capture_pending = false;
        if let Some(handle) = &self.transition_handle {
            match zones {
                Some(captured) => handle.set_snapshot(captured),
                None => handle.set_warm_glow(),
            }
        }
        self.force_override_dispatch = true;
    }

    /// Returns current [`RenderTelemetry`].
    #[must_use]
    pub fn telemetry(&self) -> RenderTelemetry {
        self.telemetry.clone()
    }

    /// Evaluates one deterministic render tick for `clock` at monotonic `now`.
    pub fn step(&mut self, clock: ClockSnapshot, now: Instant) -> RenderTickReport {
        let delta_time = self
            .telemetry
            .last_tick_at
            .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
        self.telemetry.last_tick_at = Some(now);

        self.state.clock = clock;

        let beat_idx = self.state.clock.beat_index();
        let bar_idx = bar_index_of(&self.state.clock);
        let same_source = self.prev_clock_source == Some(self.state.clock.source);
        let (natural_beat_crossed, bar_crossed) = if same_source && self.state.clock.is_playing {
            (
                self.prev_beat_index.is_some_and(|prev| beat_idx > prev),
                self.prev_bar_index.is_some_and(|prev| bar_idx > prev),
            )
        } else {
            (false, false)
        };
        let beat_crossed = natural_beat_crossed || self.force_beat_dispatch;
        self.force_beat_dispatch = false;
        self.prev_beat_index = Some(beat_idx);
        self.prev_bar_index = Some(bar_idx);
        self.prev_clock_source = Some(self.state.clock.source);

        let curr_phrase_category = PhraseCategory::from_label(self.state.phrase.label.as_deref());
        let entered_chorus = curr_phrase_category == PhraseCategory::Chorus
            && self.prev_phrase_category != PhraseCategory::Chorus;
        self.prev_phrase_category = curr_phrase_category;

        if self.state.active_scene_id.as_deref() == Some(TRANSITION_SCENE_ID) && entered_chorus {
            self.state.active_scene_id = Some(AUDIO_BAND_SPLIT_SCENE_ID.to_owned());
        }

        let scene_changed = self.state.active_scene_id != self.prev_scene_id;
        if scene_changed {
            if self.state.active_scene_id.as_deref() == Some(TRANSITION_SCENE_ID) {
                match self.prev_scene_id.as_deref() {
                    Some(BASIC_WARM_WHITE_SCENE_ID) => {
                        self.transition_from_external = false;
                        self.transition_capture_pending = false;
                        if let Some(handle) = &self.transition_handle {
                            handle.set_warm_glow();
                        }
                    }
                    Some(PASSTHROUGH_SCENE_ID) => {
                        self.transition_from_external = true;
                        self.transition_capture_pending = false;
                    }
                    _ => {
                        self.transition_from_external = false;
                        self.transition_capture_pending = false;
                        if let Some(handle) = &self.transition_handle {
                            handle.set_snapshot(*self.state.last_frame.zones());
                        }
                    }
                }
            } else {
                self.transition_from_external = false;
                self.transition_capture_pending = false;
            }
        }

        let mut request_zone_capture = false;
        if self.state.active_scene_id.as_deref() == Some(TRANSITION_SCENE_ID)
            && self.transition_from_external
            && PhraseCategory::from_label(self.state.phrase.next_label.as_deref())
                == PhraseCategory::Chorus
            && self.state.phrase.count_in_beats.is_some_and(|b| b <= 16)
        {
            self.transition_from_external = false;
            self.transition_capture_pending = true;
            request_zone_capture = true;
        }
        let overrides_changed = self.state.active_overrides != self.prev_overrides;
        let strobe_changed = self.state.active_strobe != self.prev_active_strobe;
        let scene_dark_changed = self.state.scene_dark != self.prev_scene_dark;
        let ignores_pre_chorus_blackout = matches!(
            self.state.active_scene_id.as_deref(),
            Some(
                BASIC_WARM_WHITE_SCENE_ID
                    | TRANSITION_SCENE_ID
                    | PASSTHROUGH_SCENE_ID
                    | MUSIC_MANUAL_SCENE_ID
            )
        );
        let effective_blackout = self.state.blackout
            || (!ignores_pre_chorus_blackout && is_pre_chorus_blackout(&self.state.phrase));
        let blackout_changed = effective_blackout != self.prev_effective_blackout;
        let brightness_changed = (self.state.effective_brightness()
            - self.prev_master_brightness)
            .abs()
            > f32::EPSILON;

        let active_strobe = if effective_blackout {
            None
        } else {
            self.state.active_strobe
        };
        let manual_flash = !effective_blackout && self.force_strobe_flash;
        self.force_strobe_flash = false;

        let time_pulse = if let Some(div) = active_strobe {
            let period_ns = div.interval().as_nanos().max(1);
            match self.strobe_origin {
                Some((origin_div, origin)) if origin_div == div => {
                    let elapsed_ns = now.saturating_duration_since(origin).as_nanos();
                    let pulse_idx = (elapsed_ns / period_ns) as u64;
                    let triggered = match self.prev_strobe_pulse_index {
                        Some((prev_div, prev_idx)) if prev_div == div => pulse_idx > prev_idx,
                        _ => true,
                    };
                    self.prev_strobe_pulse_index = Some((div, pulse_idx));
                    triggered
                }
                _ => {
                    self.strobe_origin = Some((div, now));
                    self.prev_strobe_pulse_index = Some((div, 0));
                    true
                }
            }
        } else {
            self.strobe_origin = None;
            self.prev_strobe_pulse_index = None;
            false
        };

        let pulse_fired = time_pulse || manual_flash;
        if self.state.blackout {
            self.strobe_flash_until = None;
        } else if pulse_fired {
            let visual_ms = match self.strobe.mode {
                StrobeTransportMode::Waveform => u64::from(self.strobe.flash_ms.max(20)),
                StrobeTransportMode::ZoneFrames => u64::from(self.strobe.flash_ms),
            };
            self.strobe_flash_until = Some(now + Duration::from_millis(visual_ms));
        }

        let strobe_lit = !self.state.blackout
            && self
                .strobe_flash_until
                .is_some_and(|until| now < until);
        if !strobe_lit {
            self.strobe_flash_until = None;
        }
        let strobe_lit_changed = strobe_lit != self.prev_strobe_lit;
        self.prev_strobe_lit = strobe_lit;

        let mut state_changed = self.force_override_dispatch
            || scene_changed
            || overrides_changed
            || strobe_changed
            || scene_dark_changed
            || blackout_changed
            || brightness_changed
            || (self.strobe.mode == StrobeTransportMode::ZoneFrames && strobe_lit_changed);

        self.force_override_dispatch = false;
        if scene_changed {
            self.prev_scene_id = self.state.active_scene_id.clone();
        }
        if overrides_changed {
            self.prev_overrides = self.state.active_overrides.clone();
        }
        self.prev_active_strobe = self.state.active_strobe;
        let prev_manual_dark = self.prev_blackout || self.prev_scene_dark;
        let manual_dark_engaged = (self.state.blackout || self.state.scene_dark) && !prev_manual_dark;
        self.prev_scene_dark = self.state.scene_dark;
        self.prev_blackout = self.state.blackout;
        self.prev_effective_blackout = effective_blackout;
        self.prev_master_brightness = self.state.effective_brightness();

        let ctx = RenderContext {
            clock: &self.state.clock,
            phrase: &self.state.phrase,
            audio: &self.state.audio,
            zones: &ZONE_COORDS,
            active_overrides: &self.state.active_overrides,
            beat_crossed,
            bar_crossed,
            delta_time,
            manual_music_mode: self.state.manual_music_mode,
        };

        let mut frame = if effective_blackout || self.state.scene_dark || active_strobe.is_some() {
            ZoneFrame::off()
        } else {
            self.compositor.compose(&self.state, &ctx)
        };
        let strobe_white = Hsbk::new(0, 0, u16::MAX, self.strobe.kelvin)
            .scaled_brightness(self.state.strobe_effective_brightness());
        if strobe_lit && !effective_blackout {
            frame = ZoneFrame::filled(strobe_white);
        }
        self.state.last_frame = frame;

        if manual_dark_engaged {
            let bpm = effective_fallback_strobe_bpm(&self.state.clock);
            let quantum =
                if self.state.clock.quantum.is_finite() && self.state.clock.quantum > 0.0 {
                    self.state.clock.quantum
                } else {
                    4.0
                };
            let four_bars = Duration::from_secs_f64(4.0 * quantum * (60.0 / bpm));
            let cooldown_elapsed = self
                .last_dark_hue_rotation_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= four_bars);
            if cooldown_elapsed {
                self.compositor.rotate_scene_hues(120.0);
                self.last_dark_hue_rotation_at = Some(now);
            }
        }

        let waveform_pulse = if pulse_fired && self.strobe.mode == StrobeTransportMode::Waveform {
            state_changed = true;
            Some(WaveformParams {
                transient: true,
                color: strobe_white,
                period_ms: u32::from(self.strobe.flash_ms).saturating_mul(2).max(10),
                cycles: 1.0,
                skew_ratio: 0,
                waveform: Waveform::Pulse,
            })
        } else {
            None
        };
        let is_passthrough = !effective_blackout
            && (self.state.active_scene_id.as_deref() == Some(PASSTHROUGH_SCENE_ID)
                || (self.state.active_scene_id.as_deref() == Some(TRANSITION_SCENE_ID)
                    && (self.transition_from_external || self.transition_capture_pending)));
        let strobe_zone_hold = is_passthrough
            || (self.strobe.mode == StrobeTransportMode::Waveform && active_strobe.is_some());

        let next_strobe_wakeup = compute_next_strobe_wakeup(
            active_strobe,
            self.strobe_origin,
            self.strobe_flash_until,
            now,
        );

        let priority = if state_changed {
            FramePriority::Override
        } else if beat_crossed {
            FramePriority::Beat
        } else {
            FramePriority::Normal
        };

        let tick = self.telemetry.rendered_frames;
        self.telemetry.rendered_frames = self.telemetry.rendered_frames.saturating_add(1);
        if beat_crossed {
            self.telemetry.beat_crossings = self.telemetry.beat_crossings.saturating_add(1);
        }
        if bar_crossed {
            self.telemetry.bar_crossings = self.telemetry.bar_crossings.saturating_add(1);
        }
        if matches!(priority, FramePriority::Override) {
            self.telemetry.override_dispatches =
                self.telemetry.override_dispatches.saturating_add(1);
        }

        RenderTickReport {
            tick,
            frame,
            priority,
            beat_crossed,
            bar_crossed,
            state_changed,
            waveform_pulse,
            strobe_zone_hold,
            request_zone_capture,
            next_strobe_wakeup,
        }
    }

    /// Evaluates one deterministic tick and immediately submits the composed frame to `pacer`.
    pub fn step_with_pacer(
        &mut self,
        clock: ClockSnapshot,
        now: Instant,
        pacer: &PacerHandle,
    ) -> RenderTickReport {
        let report = self.step(clock, now);
        pacer.set_zone_hold(report.strobe_zone_hold);
        if let Some(wf) = report.waveform_pulse {
            pacer.submit_waveform(wf, Duration::from_millis(u64::from(wf.period_ms)));
        }
        pacer.submit(report.frame, report.priority);
        report
    }
}

const DEFAULT_FALLBACK_STROBE_BPM: f64 = 120.0;

fn effective_fallback_strobe_bpm(clock: &ClockSnapshot) -> f64 {
    if clock.source == ClockSourceKind::AbletonLink && clock.link_peers == 0 {
        DEFAULT_FALLBACK_STROBE_BPM
    } else if clock.bpm.is_finite() && clock.bpm > 0.0 {
        clock.bpm
    } else {
        DEFAULT_FALLBACK_STROBE_BPM
    }
}

fn compute_next_strobe_wakeup(
    active_strobe: Option<StrobeDivision>,
    strobe_origin: Option<(StrobeDivision, Instant)>,
    flash_until: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    let time_wakeup = if let Some(div) = active_strobe
        && let Some((origin_div, origin)) = strobe_origin
        && origin_div == div
    {
        let period_ns = div.interval().as_nanos().max(1);
        let elapsed_ns = now.saturating_duration_since(origin).as_nanos();
        let next_pulse_idx = (elapsed_ns / period_ns) + 1;
        let next_nanos = next_pulse_idx.saturating_mul(period_ns);
        let clamped_nanos = next_nanos.min(u128::from(u64::MAX)) as u64;
        Some(origin + Duration::from_nanos(clamped_nanos))
    } else {
        None
    };

    match (time_wakeup, flash_until) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn bar_index_of(clock: &ClockSnapshot) -> i64 {
    if clock.quantum > 0.0 && clock.quantum.is_finite() && clock.beat.is_finite() {
        (clock.beat / clock.quantum).floor() as i64
    } else {
        0
    }
}

fn is_pre_chorus_blackout(phrase: &PhraseState) -> bool {
    PhraseCategory::from_label(phrase.label.as_deref()) == PhraseCategory::Up
        && PhraseCategory::from_label(phrase.next_label.as_deref()) == PhraseCategory::Chorus
        && phrase.count_in_beats.is_some_and(|b| (1..=2).contains(&b))
}

#[derive(Debug)]
struct SharedEngineState {
    core: Mutex<RenderCore>,
    closed: AtomicBool,
    wake: Notify,
    state_tx: watch::Sender<ShowState>,
    transport: Mutex<Option<SwitchableTransportHandle>>,
}

/// Cloneable thread-safe handle for mutating [`ShowState`], swapping scenes/effects,
/// and observing live rendered frames from the UI, action router, MIDI, and OSC tasks.
#[derive(Debug, Clone)]
pub struct RenderEngineHandle {
    shared: Arc<SharedEngineState>,
}

impl RenderEngineHandle {
    /// Returns a snapshot of the current [`ShowState`].
    #[must_use]
    pub fn state(&self) -> ShowState {
        self.shared.state_tx.borrow().clone()
    }

    /// Attaches a [`TransitionStateHandle`] so `Transition` can adapt to the previous scene.
    pub fn set_transition_handle(&self, handle: TransitionStateHandle) {
        self.shared
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_transition_handle(handle);
    }

    /// Attaches a [`SwitchableTransportHandle`] for querying live LIFX zones (`GetExtendedColorZones`).
    pub fn set_transport_handle(&self, handle: SwitchableTransportHandle) {
        *self
            .shared
            .transport
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(handle);
    }

    /// Subscribes to live [`ShowState`] updates (including `last_frame`) for lock-free UI reads.
    #[must_use]
    pub fn subscribe_state(&self) -> watch::Receiver<ShowState> {
        self.shared.state_tx.subscribe()
    }

    /// Returns a snapshot of [`RenderTelemetry`].
    #[must_use]
    pub fn telemetry(&self) -> RenderTelemetry {
        self.shared
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .telemetry()
    }

    /// Returns `true` once the render engine has been shut down.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Mutates [`ShowState`] atomically, updates subscribers, and wakes the render loop
    /// immediately so changes dispatch without waiting for the next scheduled tick.
    pub fn mutate_state<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut ShowState) -> R,
    {
        let result = {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let out = f(core.state_mut());
            self.shared.state_tx.send_replace(core.state().clone());
            out
        };
        self.shared.wake.notify_one();
        result
    }

    /// Activates a registered scene slot by ID and triggers an immediate priority render.
    pub fn activate_scene(&self, id: impl Into<String>) {
        let id = id.into();
        self.mutate_state(|state| {
            state.active_scene_id = Some(id);
        });
    }

    /// Sets the manual phrase mode for `"Music (Manual)"` when it is the active scene.
    ///
    /// Returns `true` if `"Music (Manual)"` was active and the mode was applied.
    pub fn set_manual_music_mode(&self, mode: ManualMusicMode) -> bool {
        let mut applied = false;
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if core.state().active_scene_id.as_deref() == Some(MUSIC_MANUAL_SCENE_ID) {
                core.state_mut().manual_music_mode = mode;
                self.shared.state_tx.send_replace(core.state().clone());
                applied = true;
            }
        }
        if applied {
            self.shared.wake.notify_one();
        }
        applied
    }

    /// Clears the active scene slot (base layer outputs off) and triggers an immediate render.
    pub fn clear_scene(&self) {
        self.mutate_state(|state| {
            state.active_scene_id = None;
        });
    }

    /// Sets an override slot active or inactive and triggers immediate priority dispatch.
    pub fn set_override(&self, id: impl Into<String>, active: bool) {
        let id = id.into();
        self.mutate_state(|state| {
            state.set_override(id, active);
        });
    }

    /// Toggles an override slot and returns its new active state.
    pub fn toggle_override(&self, id: &str) -> bool {
        self.mutate_state(|state| state.toggle_override(id))
    }

    /// Explicitly sets pre-strobe dark mode and triggers immediate priority dispatch.
    pub fn set_scene_dark(&self, dark: bool) {
        self.mutate_state(|state| {
            state.scene_dark = dark;
        });
    }

    /// Toggles pre-strobe dark mode and returns the new state.
    pub fn toggle_scene_dark(&self) -> bool {
        self.mutate_state(|state| {
            state.scene_dark = !state.scene_dark;
            state.scene_dark
        })
    }

    /// Explicitly sets global blackout state and triggers immediate priority dispatch.
    pub fn set_blackout(&self, blackout: bool) {
        self.mutate_state(|state| {
            state.blackout = blackout;
        });
    }

    /// Toggles global blackout state and returns the new blackout state.
    pub fn toggle_blackout(&self) -> bool {
        self.mutate_state(|state| {
            state.blackout = !state.blackout;
            state.blackout
        })
    }

    /// Sets global master dimmer in `[0.0, 1.0]` and triggers immediate priority dispatch.
    pub fn set_master_brightness(&self, brightness: f32) {
        self.mutate_state(|state| {
            state.set_master_brightness(brightness);
        });
    }

    /// Adjusts global master dimmer by a signed `delta` (clamped to `[0.0, 1.0]`)
    /// and triggers immediate priority dispatch.
    pub fn adjust_master_brightness(&self, delta: f32) {
        self.mutate_state(|state| {
            state.adjust_master_brightness(delta);
        });
    }

    /// Sets per-phrase and strobe brightness multipliers `[0.0, 1.0]` and wakes the render loop.
    pub fn set_phrase_and_strobe_brightness(&self, phrase_brightness: f32, strobe_brightness: f32) {
        let clamped_phrase = phrase_brightness.clamp(0.0, 1.0);
        let clamped_strobe = strobe_brightness.clamp(0.0, 1.0);
        self.mutate_state(|state| {
            state.phrase_brightness = clamped_phrase;
            state.strobe_brightness = clamped_strobe;
        });
    }

    /// Updates [`ShowState::clock`] immediately and wakes the render loop.
    ///
    /// When `request_override` is `true`, the next tick dispatches with [`FramePriority::Override`].
    pub fn sync_clock(&self, clock: ClockSnapshot, request_override: bool) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.state_mut().clock = clock;
            if request_override {
                core.request_override_dispatch();
            }
            self.shared.state_tx.send_replace(core.state().clone());
        }
        self.shared.wake.notify_one();
    }

    /// Updates [`ShowState::clock`], flags an immediate beat crossing on the next tick,
    /// and wakes the render loop to dispatch with at least [`FramePriority::Beat`].
    pub fn trigger_beat(&self, clock: ClockSnapshot) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.state_mut().clock = clock;
            core.request_beat_dispatch();
            self.shared.state_tx.send_replace(core.state().clone());
        }
        self.shared.wake.notify_one();
    }

    /// Updates [`PhraseState`] (e.g., from `rkbx_link` OSC) and wakes the render loop.
    pub fn set_phrase(&self, phrase: PhraseState) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.deck_election.master_phrase = phrase.clone();
            if let Some(deck) = phrase.master_deck {
                core.deck_election.master_deck = Some(deck);
            }
            core.state_mut().phrase = phrase;
            self.shared.state_tx.send_replace(core.state().clone());
        }
        self.shared.wake.notify_one();
    }

    /// Sets Rekordbox's reported master deck (`1..=4`) and re-evaluates active deck election.
    pub fn set_master_deck(&self, deck: u8) -> PhraseState {
        let resolved = {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.deck_election.master_deck = Some(deck);
            let resolved = core.deck_election.resolve_phrase();
            if core.state().phrase != resolved {
                core.state_mut().phrase = resolved.clone();
                self.shared.state_tx.send_replace(core.state().clone());
            }
            resolved
        };
        self.shared.wake.notify_one();
        resolved
    }

    /// Updates cached phrase metadata for a specific deck (`Some(1 | 2)`) or `/master/...` (`None`),
    /// re-evaluates active deck election, and returns the resolved [`PhraseState`].
    pub fn update_deck_phrase(
        &self,
        deck: Option<u8>,
        update: impl FnOnce(&mut PhraseState),
    ) -> PhraseState {
        let resolved = {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match deck {
                Some(1) => update(&mut core.deck_election.deck_phrases[0]),
                Some(2) => update(&mut core.deck_election.deck_phrases[1]),
                _ => update(&mut core.deck_election.master_phrase),
            }
            let resolved = core.deck_election.resolve_phrase();
            if core.state().phrase != resolved {
                core.state_mut().phrase = resolved.clone();
                self.shared.state_tx.send_replace(core.state().clone());
            }
            resolved
        };
        self.shared.wake.notify_one();
        resolved
    }

    /// Updates DDJ-400 mixer state (Bass EQ, Channel Fader, Crossfader) from CoreMIDI CC
    /// and re-evaluates active deck election (`Bass -> Fader -> Master Deck`).
    pub fn update_ddj400_mixer_cc(&self, channel: u8, controller: u8, value: u8) {
        enum MixerCc {
            Bass(usize),
            Fader(usize),
            Crossfader,
        }

        let kind = match (channel, controller) {
            (0, 15) => MixerCc::Bass(0),
            (1, 15) => MixerCc::Bass(1),
            (0, 19) => MixerCc::Fader(0),
            (1, 19) => MixerCc::Fader(1),
            (6, 31) => MixerCc::Crossfader,
            _ => return,
        };

        let norm = f32::from(value.min(127)) / 127.0;
        let changed = {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match kind {
                MixerCc::Bass(idx) => {
                    core.deck_election.bass[idx] = norm;
                    core.deck_election.has_midi_bass[idx] = true;
                }
                MixerCc::Fader(idx) => {
                    core.deck_election.fader[idx] = norm;
                    core.deck_election.has_midi_fader[idx] = true;
                }
                MixerCc::Crossfader => {
                    core.deck_election.crossfader = norm;
                }
            }
            let resolved = core.deck_election.resolve_phrase();
            if core.state().phrase != resolved {
                core.state_mut().phrase = resolved;
                self.shared.state_tx.send_replace(core.state().clone());
                true
            } else {
                false
            }
        };
        if changed {
            self.shared.wake.notify_one();
        }
    }

    /// Updates [`AudioSignals`] (e.g., from the FFT analyzer) and wakes the render loop.
    pub fn set_audio(&self, audio: AudioSignals) {
        self.mutate_state(|state| {
            state.audio = audio;
        });
    }

    /// Registers or replaces a user-authored [`Scene`] at runtime and wakes the render loop.
    pub fn register_scene(&self, scene: Box<dyn Scene>) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let active_matches = core.state().active_scene_id.as_deref() == Some(scene.id());
            core.compositor_mut().register_scene(scene);
            if active_matches {
                core.request_override_dispatch();
            }
        }
        self.shared.wake.notify_one();
    }

    /// Rotates hues on all registered scenes by `degrees` and wakes the render loop.
    pub fn rotate_scene_hues(&self, degrees: f32) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.compositor_mut().rotate_scene_hues(degrees);
            core.request_override_dispatch();
        }
        self.shared.wake.notify_one();
    }

    /// Removes a registered [`Scene`] by ID. Returns `true` if it existed.
    pub fn remove_scene(&self, id: &str) -> bool {
        let removed = {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let existed = core.compositor_mut().remove_scene(id).is_some();
            if existed && core.state().active_scene_id.as_deref() == Some(id) {
                core.request_override_dispatch();
            }
            existed
        };
        if removed {
            self.shared.wake.notify_one();
        }
        removed
    }

    /// Returns registered scene IDs.
    #[must_use]
    pub fn scene_ids(&self) -> Vec<String> {
        self.shared
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .compositor()
            .scene_ids()
    }

    /// Registers or replaces a beat/signal [`ModulationSlot`] at runtime.
    pub fn register_modulation(&self, slot: ModulationSlot) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.compositor_mut().register_modulation(slot);
        }
        self.shared.wake.notify_one();
    }

    /// Enables or disables a modulation slot by ID and triggers immediate priority dispatch when found.
    pub fn set_modulation_enabled(&self, id: &str, enabled: bool) -> bool {
        let updated = {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let prev = core.compositor().is_modulation_enabled(id);
            let found = core.compositor_mut().set_modulation_enabled(id, enabled);
            if found && prev != Some(enabled) {
                core.request_override_dispatch();
            }
            found
        };
        if updated {
            self.shared.wake.notify_one();
        }
        updated
    }

    /// Toggles a modulation slot by ID, returning its new enabled state if found.
    pub fn toggle_modulation(&self, id: &str) -> Option<bool> {
        let next = {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let toggled = core.compositor_mut().toggle_modulation(id);
            if toggled.is_some() {
                core.request_override_dispatch();
            }
            toggled
        };
        if next.is_some() {
            self.shared.wake.notify_one();
        }
        next
    }

    /// Registers or replaces a priority [`OverrideSlot`] at runtime.
    pub fn register_override(&self, slot: OverrideSlot) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let is_active = core.state().active_overrides.contains(&slot.id);
            core.compositor_mut().register_override(slot);
            if is_active {
                core.request_override_dispatch();
            }
        }
        self.shared.wake.notify_one();
    }

    /// Wakes the render loop to evaluate and dispatch an immediate [`FramePriority::Override`] frame.
    pub fn trigger_immediate_override_render(&self) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.request_override_dispatch();
        }
        self.shared.wake.notify_one();
    }

    /// Sets or clears the active BPM-synced strobe subdivision and wakes the render loop immediately.
    pub fn set_strobe(&self, division: Option<StrobeDivision>) {
        self.mutate_state(|state| {
            state.active_strobe = division;
        });
    }

    /// Toggles a BPM-synced strobe subdivision (turns off if already active, otherwise switches to it).
    pub fn toggle_strobe(&self, division: StrobeDivision) -> Option<StrobeDivision> {
        self.mutate_state(|state| {
            if state.active_strobe == Some(division) {
                state.active_strobe = None;
            } else {
                state.active_strobe = Some(division);
            }
            state.active_strobe
        })
    }

    /// Fires a single immediate brightest-white strobe flash.
    pub fn trigger_strobe_flash(&self) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.request_strobe_flash();
        }
        self.shared.wake.notify_one();
    }

    /// Sets the strobe transport mode (`Waveform` vs `ZoneFrames`).
    pub fn set_strobe_mode(&self, mode: StrobeTransportMode) {
        {
            let mut core = self
                .shared
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            core.set_strobe_mode(mode);
        }
        self.shared.wake.notify_one();
    }

    /// Sets the strobe flash ON duration in milliseconds (`[5, 100]`).
    pub fn set_strobe_flash_ms(&self, flash_ms: u16) {
        let mut core = self
            .shared
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        core.set_strobe_flash_ms(flash_ms);
    }

    /// Returns the current [`StrobeSettings`].
    #[must_use]
    pub fn strobe_settings(&self) -> StrobeSettings {
        self.shared
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .strobe_settings()
    }
}

/// Async render engine task driving [`RenderCore`] against [`SharedClock`] and [`PacerHandle`].
#[derive(Debug)]
pub struct RenderEngine {
    handle: RenderEngineHandle,
    task: Option<JoinHandle<()>>,
}

impl RenderEngine {
    /// Spawns the deterministic render loop onto the active Tokio runtime.
    pub fn spawn(
        config: RenderEngineConfig,
        compositor: Compositor,
        initial_state: ShowState,
        clock: SharedClock,
        pacer: PacerHandle,
    ) -> Result<Self> {
        let core = RenderCore::new(config, compositor, initial_state.clone())?;
        let tick_interval = config.tick_interval();
        let (state_tx, _state_rx) = watch::channel(initial_state);

        let shared = Arc::new(SharedEngineState {
            core: Mutex::new(core),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
            state_tx,
            transport: Mutex::new(None),
        });

        let task_shared = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            run_render_loop(task_shared, tick_interval, clock, pacer).await;
        });

        Ok(Self {
            handle: RenderEngineHandle { shared },
            task: Some(task),
        })
    }

    /// Returns a cloneable [`RenderEngineHandle`] for external control and UI observation.
    #[must_use]
    pub fn handle(&self) -> RenderEngineHandle {
        self.handle.clone()
    }

    /// Gracefully stops the render loop and awaits task completion.
    pub async fn shutdown(mut self) -> Result<()> {
        self.signal_close();
        if let Some(task) = self.task.take() {
            task.await.map_err(|err| {
                LightsError::Io(std::io::Error::other(format!(
                    "render engine task panicked during shutdown: {err}"
                )))
            })?;
        }
        Ok(())
    }

    fn signal_close(&self) {
        self.handle.shared.closed.store(true, Ordering::Release);
        self.handle.shared.wake.notify_one();
    }
}

impl Drop for RenderEngine {
    fn drop(&mut self) {
        self.signal_close();
    }
}

async fn run_render_loop(
    shared: Arc<SharedEngineState>,
    tick_interval: Duration,
    clock: SharedClock,
    pacer: PacerHandle,
) {
    let mut ticker = tokio::time::interval(tick_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut next_strobe_deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            _ = shared.wake.notified() => {}
            _ = sleep_until_opt(next_strobe_deadline) => {}
            _ = ticker.tick() => {}
        }

        if shared.closed.load(Ordering::Acquire) {
            break;
        }

        // Sample Tokio's monotonic clock so both real runtime and paused-time tests advance deterministically.
        let now_tokio = tokio::time::Instant::now();
        let now = now_tokio.into_std();
        let clock_snap = clock.snapshot(now);

        let (report, state_snapshot) = {
            let mut core = shared.core.lock().unwrap_or_else(PoisonError::into_inner);
            let report = core.step(clock_snap, now);
            let state_snapshot = core.state().clone();
            (report, state_snapshot)
        };

        next_strobe_deadline = report
            .next_strobe_wakeup
            .map(|target| now_tokio + target.saturating_duration_since(now));

        shared.state_tx.send_replace(state_snapshot);
        pacer.set_zone_hold(report.strobe_zone_hold);
        if report.request_zone_capture {
            let shared_capture = Arc::clone(&shared);
            let target = pacer.target();
            let transport = shared
                .transport
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            tokio::spawn(async move {
                let captured = match transport {
                    Some(handle) => {
                        handle
                            .query_extended_color_zones(target, Duration::from_millis(150))
                            .await
                    }
                    None => None,
                };
                shared_capture
                    .core
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .finish_transition_capture(captured);
                shared_capture.wake.notify_one();
            });
        }
        if let Some(wf) = report.waveform_pulse {
            pacer.submit_waveform(wf, Duration::from_millis(u64::from(wf.period_ms)));
        }
        pacer.submit(report.frame, report.priority);
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(target) => tokio::time::sleep_until(target).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use super::*;
    use crate::clock::{ClockManager, InternalClock, InternalClockConfig};
    use crate::engine::scene::{FnEffect, FnScene, SolidTestScene};
    use crate::lifx::DEFAULT_SOURCE_ID;
    use crate::lifx::pacer::{FramePacer, PacerConfig, PacketTransport};
    use crate::lifx::protocol::{LifxPayload, LifxTarget, MacAddress, decode_packet};
    use crate::types::{ClockState, Hsbk, ZONE_COUNT};

    #[derive(Debug, Clone)]
    struct RecordedPacket {
        sent_at: tokio::time::Instant,
        bytes: Vec<u8>,
    }

    #[derive(Debug, Default, Clone)]
    struct MockTransport {
        sent: Arc<Mutex<Vec<RecordedPacket>>>,
    }

    impl MockTransport {
        fn new() -> (Self, Arc<Mutex<Vec<RecordedPacket>>>) {
            let sent = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    sent: Arc::clone(&sent),
                },
                sent,
            )
        }
    }

    impl PacketTransport for MockTransport {
        async fn send_packet<'a>(&'a mut self, packet: &'a [u8]) -> Result<usize> {
            self.sent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(RecordedPacket {
                    sent_at: tokio::time::Instant::now(),
                    bytes: packet.to_vec(),
                });
            Ok(packet.len())
        }
    }

    fn test_target() -> LifxTarget {
        LifxTarget::new(
            DEFAULT_SOURCE_ID,
            MacAddress([0xd0, 0x73, 0xd5, 0xaa, 0xbb, 0xcc]),
        )
    }

    #[test]
    fn render_core_deterministically_detects_beats_bars_and_overrides() {
        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(FnScene::new("beat_idx", |ctx| {
            let bri = (ctx.clock.beat_index() as u16).saturating_mul(1000);
            [Hsbk::new(0, 0, bri, 3500); ZONE_COUNT]
        })));
        compositor.register_override(OverrideSlot::new(
            10,
            Box::new(FnEffect::new("flash", |_ctx, zones| {
                *zones = [Hsbk::new(0, 0, 65535, 6500); ZONE_COUNT];
            })),
        ));

        let initial = ShowState {
            active_scene_id: Some("beat_idx".to_owned()),
            master_brightness: 1.0,
            ..ShowState::default()
        };

        let mut core =
            RenderCore::new(RenderEngineConfig::default(), compositor, initial).expect("core");

        let t0 = Instant::now();
        // Tick 0 at beat 0.1 -> Normal priority, no beat crossing yet.
        let c0 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.1, 4.0, true, 0, t0);
        let r0 = core.step(c0, t0);
        assert_eq!(r0.priority, FramePriority::Normal);
        assert!(!r0.beat_crossed);
        assert!(!r0.bar_crossed);
        assert_eq!(r0.frame[0].brightness, 0);

        // Tick 1 at beat 0.9 -> still beat index 0 -> Normal.
        let t1 = t0 + Duration::from_millis(400);
        let c1 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.9, 4.0, true, 0, t1);
        let r1 = core.step(c1, t1);
        assert_eq!(r1.priority, FramePriority::Normal);
        assert!(!r1.beat_crossed);

        // Tick 2 at beat 1.05 -> crossed beat 0 -> 1 -> Beat priority!
        let t2 = t0 + Duration::from_millis(525);
        let c2 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 1.05, 4.0, true, 0, t2);
        let r2 = core.step(c2, t2);
        assert_eq!(r2.priority, FramePriority::Beat);
        assert!(r2.beat_crossed);
        assert!(!r2.bar_crossed);
        assert_eq!(r2.frame[0].brightness, 1000);

        // Tick 3 at beat 4.02 -> crossed bar boundary (quantum 4.0) -> Beat priority + bar_crossed.
        let t3 = t0 + Duration::from_millis(2010);
        let c3 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 4.02, 4.0, true, 0, t3);
        let r3 = core.step(c3, t3);
        assert_eq!(r3.priority, FramePriority::Beat);
        assert!(r3.beat_crossed);
        assert!(r3.bar_crossed);
        assert_eq!(r3.frame[0].brightness, 4000);

        // Tick 4: Activate override -> Override priority takes precedence immediately.
        core.state_mut().set_override("flash", true);
        let t4 = t3 + Duration::from_millis(10);
        let c4 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 4.04, 4.0, true, 0, t4);
        let r4 = core.step(c4, t4);
        assert_eq!(r4.priority, FramePriority::Override);
        assert!(r4.state_changed);
        assert_eq!(r4.frame[0].brightness, 65535);
        assert_eq!(r4.frame[0].kelvin, 6500);

        let stats = core.telemetry();
        assert_eq!(stats.rendered_frames, 5);
        assert_eq!(stats.beat_crossings, 2);
        assert_eq!(stats.bar_crossings, 1);
        assert_eq!(stats.override_dispatches, 1);
    }

    #[test]
    fn render_core_does_not_fire_spurious_beat_on_clock_source_swap() {
        let mut core = RenderCore::new(
            RenderEngineConfig::default(),
            Compositor::new(),
            ShowState::default(),
        )
        .expect("core");

        let t0 = Instant::now();
        let r0 = core.step(
            ClockState::from_beat(ClockSourceKind::Internal, 120.0, 2.5, 4.0, true, 0, t0),
            t0,
        );
        assert!(!r0.beat_crossed);

        // Hot-swap to AbletonLink at higher beat index must not fire a beat crossing on the swap tick.
        let t1 = t0 + Duration::from_millis(16);
        let r1 = core.step(
            ClockState::from_beat(ClockSourceKind::AbletonLink, 125.0, 10.2, 4.0, true, 1, t1),
            t1,
        );
        assert!(!r1.beat_crossed);
        assert_eq!(r1.priority, FramePriority::Normal);
    }

    #[tokio::test(start_paused = true)]
    async fn render_engine_fires_pacer_priority_dispatches_on_beats_and_overrides() {
        let (transport, sent) = MockTransport::new();
        let pacer = FramePacer::spawn_with_transport(
            transport,
            test_target(),
            PacerConfig {
                max_fps: 10, // 100ms normal cadence so priority preemption is clearly observable
                min_guard_interval: Duration::from_millis(8),
                deduplicate_frames: true,
                fps_window: Duration::from_secs(1),
                default_duration_ms: 0,
            },
        )
        .expect("spawn pacer");

        let start_std = tokio::time::Instant::now().into_std();
        let clock = SharedClock::new(ClockManager::new(InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0, // 1 beat every 500ms
                quantum: 4.0,
                start_playing: true,
                ..InternalClockConfig::default()
            },
            start_std,
        )));

        let mut compositor = Compositor::new();
        // Base scene brightness steps with beat_index so each beat emits a distinct frame.
        compositor.register_scene(Box::new(FnScene::new("beat_step", |ctx| {
            let bri = ((ctx.clock.beat_index() as u16) + 1).saturating_mul(5000);
            [Hsbk::new(1000, 65535, bri, 3500); ZONE_COUNT]
        })));
        compositor.register_override(OverrideSlot::new(
            50,
            Box::new(FnEffect::new("strobe", |_ctx, zones| {
                *zones = [Hsbk::new(0, 0, 65535, 6500); ZONE_COUNT];
            })),
        ));

        let initial_state = ShowState {
            active_scene_id: Some("beat_step".to_owned()),
            ..ShowState::default()
        };

        let engine = RenderEngine::spawn(
            RenderEngineConfig { tick_rate_hz: 50 }, // 20ms render ticks
            compositor,
            initial_state,
            clock,
            pacer.handle(),
        )
        .expect("spawn engine");
        let handle = engine.handle();

        let t_engine_start = tokio::time::Instant::now();
        // Initial tick at t = 0ms dispatches frame 0 (beat 0 -> brightness 5000).
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Advance in 20ms render ticks up to t = 460ms, then send a scene/dimmer update at t = 460ms
        // so the pacer's 100ms normal cadence would normally block until t = 560ms.
        for _ in 0..23 {
            tokio::time::advance(Duration::from_millis(20)).await;
            tokio::task::yield_now().await;
        }
        handle.set_master_brightness(0.8);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 2);

        // Advance to t = 500ms (20ms + 20ms = 40ms after the 460ms packet, well under the 100ms cadence).
        // Beat 1 crosses at t = 500ms, so the engine submits FramePriority::Beat and preempts!
        tokio::time::advance(Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(20)).await;
        tokio::task::yield_now().await;

        let after_beat = sent.lock().expect("lock").clone();
        assert_eq!(after_beat.len(), 3);
        let beat_pkt = after_beat.last().expect("last");
        assert_eq!(
            beat_pkt.sent_at.duration_since(t_engine_start),
            Duration::from_millis(500),
            "beat crossing at 500ms must preempt the 100ms pacer cadence (460ms + 40ms)"
        );
        let (_, beat_payload) = decode_packet(&beat_pkt.bytes).expect("decode beat");
        match beat_payload {
            LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].brightness, 8000),
            other => panic!("unexpected payload: {other:?}"),
        }
        assert!(pacer.telemetry().priority_dispatches >= 2);
        assert!(handle.telemetry().beat_crossings >= 1);

        // Advance 15ms (> 8ms guard interval, well under 100ms normal cadence) and trigger override.
        tokio::time::advance(Duration::from_millis(15)).await;
        let sent_before_ovr = sent.lock().expect("lock").len();
        handle.set_override("strobe", true);
        tokio::task::yield_now().await;

        let after_ovr = sent.lock().expect("lock").clone();
        assert_eq!(
            after_ovr.len(),
            sent_before_ovr + 1,
            "override must dispatch immediately via FramePriority::Override"
        );
        let ovr_pkt = after_ovr.last().expect("last");
        assert_eq!(
            ovr_pkt.sent_at.duration_since(t_engine_start),
            Duration::from_millis(515),
            "override at t=515ms must dispatch immediately without waiting for 600ms cadence"
        );
        let (_, ovr_payload) = decode_packet(&ovr_pkt.bytes).expect("decode override");
        match ovr_payload {
            LifxPayload::SetExtendedColorZones(cmd) => {
                // Master brightness is 0.8 -> 65535 * 0.8 = 52428
                assert_eq!(cmd.colors[0].brightness, 52428);
                assert_eq!(cmd.colors[0].kelvin, 6500);
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        // Release override after > 8ms guard interval -> immediate dispatch back to base scene.
        tokio::time::advance(Duration::from_millis(15)).await;
        handle.set_override("strobe", false);
        tokio::task::yield_now().await;
        let after_release = sent.lock().expect("lock").clone();
        assert_eq!(after_release.len(), sent_before_ovr + 2);
        let (_, rel_payload) =
            decode_packet(&after_release.last().expect("last").bytes).expect("decode release");
        match rel_payload {
            LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].brightness, 8000),
            other => panic!("unexpected payload: {other:?}"),
        }

        // Test runtime scene registration & switching.
        handle.register_scene(Box::new(SolidTestScene::new(
            "verify",
            Hsbk::new(2222, 1111, 3333, 4000),
        )));
        tokio::time::advance(Duration::from_millis(15)).await;
        handle.activate_scene("verify");
        tokio::task::yield_now().await;

        assert_eq!(handle.state().last_frame[0].hue, 2222);
        let final_packets = sent.lock().expect("lock").clone();
        let (_, scene_payload) =
            decode_packet(&final_packets.last().expect("last").bytes).expect("decode scene");
        match scene_payload {
            LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].hue, 2222),
            other => panic!("unexpected payload: {other:?}"),
        }

        engine.shutdown().await.expect("shutdown engine");
        assert!(handle.is_closed());
        pacer.shutdown().await.expect("shutdown pacer");
    }

    #[tokio::test(start_paused = true)]
    async fn time_based_strobe_flashes_immediately_and_repeats_at_interval() {
        let (transport, sent) = MockTransport::new();
        let pacer = FramePacer::spawn_with_transport(
            transport,
            test_target(),
            PacerConfig {
                max_fps: 25,
                min_guard_interval: Duration::from_millis(8),
                deduplicate_frames: true,
                fps_window: Duration::from_secs(1),
                default_duration_ms: 0,
            },
        )
        .expect("spawn pacer");

        let start_std = tokio::time::Instant::now().into_std();
        let clock = SharedClock::new(ClockManager::new(InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0,
                quantum: 4.0,
                start_playing: true,
                ..InternalClockConfig::default()
            },
            start_std,
        )));

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(SolidTestScene::new(
            "dim_blue",
            Hsbk::new(40000, 65535, 10000, 3500),
        )));

        let engine = RenderEngine::spawn(
            RenderEngineConfig { tick_rate_hz: 60 },
            compositor,
            ShowState {
                active_scene_id: Some("dim_blue".to_owned()),
                master_brightness: 1.0,
                ..ShowState::default()
            },
            clock,
            pacer.handle(),
        )
        .expect("spawn engine");
        let handle = engine.handle();

        assert_eq!(
            handle.strobe_settings().mode,
            StrobeTransportMode::ZoneFrames
        );

        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Engage QuarterBeat (every 8 frames @ 60 Hz = 133.33ms) at t = 10ms: flashes immediately.
        tokio::time::advance(Duration::from_millis(10)).await;
        handle.set_strobe(Some(StrobeDivision::QuarterBeat));
        tokio::task::yield_now().await;
        {
            let packets = sent.lock().expect("lock");
            assert_eq!(packets.len(), 2, "pressing strobe must flash immediately");
            assert!(
                matches!(
                    decode_packet(&packets[1].bytes),
                    Ok((_, LifxPayload::SetExtendedColorZones(cmd)))
                        if cmd.colors[0].brightness == u16::MAX && cmd.colors[0].saturation == 0
                ),
                "initial strobe press must emit white flash"
            );
        }

        // Advance 490ms: pulses at 0ms, 125ms, 250ms, 375ms -> 4 flashes total.
        for _ in 0..49 {
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }

        let white_zone_flashes = {
            let packets = sent.lock().expect("lock");
            packets
                .iter()
                .filter(|pkt| {
                    matches!(
                        decode_packet(&pkt.bytes),
                        Ok((_, LifxPayload::SetExtendedColorZones(cmd)))
                            if cmd.colors[0].brightness == u16::MAX
                                && cmd.colors[0].saturation == 0
                    )
                })
                .count()
        };
        assert_eq!(
            white_zone_flashes, 4,
            "expected 4 flashes (frames 0, 8, 16, 24) over 500ms at 60 Hz"
        );

        // Release strobe -> settles back on dim_blue base scene.
        handle.set_strobe(None);
        tokio::time::advance(Duration::from_millis(30)).await;
        tokio::task::yield_now().await;
        {
            let packets = sent.lock().expect("lock");
            let (_, last_payload) =
                decode_packet(&packets.last().expect("last").bytes).expect("decode last");
            match last_payload {
                LifxPayload::SetExtendedColorZones(cmd) => {
                    assert_eq!(cmd.colors[0].hue, 40000);
                    assert_eq!(cmd.colors[0].brightness, 10000);
                }
                other => panic!("expected dim_blue SetExtendedColorZones, got {other:?}"),
            }
        }

        // Also verify Waveform mode fires every 10 frames (166.67ms @ 60 Hz) starting immediately.
        handle.set_strobe_mode(StrobeTransportMode::Waveform);
        let base_len = sent.lock().expect("lock").len();
        handle.set_strobe(Some(StrobeDivision::ThirdBeat));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            sent.lock().expect("lock").len(),
            base_len + 1,
            "switching to every-10-frames strobe must fire initial waveform pulse immediately"
        );
        for _ in 0..47 {
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }
        let ten_frame_pulses = {
            let packets = sent.lock().expect("lock");
            packets[base_len..]
                .iter()
                .filter(|pkt| matches!(decode_packet(&pkt.bytes), Ok((_, LifxPayload::SetWaveform(_)))))
                .count()
        };
        assert_eq!(
            ten_frame_pulses, 3,
            "expected 3 waveform pulses (frames 0, 10, 20) over 480ms at 60 Hz"
        );

        engine.shutdown().await.expect("shutdown engine");
        pacer.shutdown().await.expect("shutdown pacer");
    }

    #[test]
    fn scene_dark_blanks_base_under_strobe_while_master_blackout_kills_all() {
        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(SolidTestScene::new(
            "color",
            Hsbk::new(40000, 65535, 20000, 3500),
        )));

        let mut core = RenderCore::new(
            RenderEngineConfig::default(),
            compositor,
            ShowState {
                active_scene_id: Some("color".to_owned()),
                master_brightness: 1.0,
                ..ShowState::default()
            },
        )
        .expect("core");

        let t0 = Instant::now();
        let c0 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.1, 4.0, true, 0, t0);
        let r0 = core.step(c0, t0);
        assert_eq!(r0.frame[0].brightness, 20000);

        // Engage scene_dark -> base scene drops to OFF immediately.
        core.state_mut().scene_dark = true;
        let t1 = t0 + Duration::from_millis(10);
        let c1 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.12, 4.0, true, 0, t1);
        let r1 = core.step(c1, t1);
        assert_eq!(r1.priority, FramePriority::Override);
        assert_eq!(r1.frame, ZoneFrame::off());

        // Trigger strobe while scene_dark is active -> strobe flashes brightest white immediately and on frame 15.
        core.state_mut().active_strobe = Some(StrobeDivision::HalfBeat);
        let t2 = t1 + Duration::from_millis(10);
        let c2 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.2, 4.0, true, 0, t2);
        let r2 = core.step(c2, t2);
        assert_eq!(r2.frame[0].brightness, u16::MAX);
        assert_eq!(r2.frame[0].saturation, 0);

        let t3 = t2 + Duration::from_millis(250);
        let c3 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.51, 4.0, true, 0, t3);
        let r3 = core.step(c3, t3);
        assert_eq!(r3.frame[0].brightness, u16::MAX);
        assert_eq!(r3.frame[0].saturation, 0);

        // After flash_ms expires, returns to OFF while scene_dark remains held.
        let t4 = t3 + Duration::from_millis(40);
        let c4 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.55, 4.0, true, 0, t4);
        let r4 = core.step(c4, t4);
        assert_eq!(r4.frame, ZoneFrame::off());

        // Master blackout overrides everything, including manual strobe flash.
        core.state_mut().blackout = true;
        core.request_strobe_flash();
        let t5 = t4 + Duration::from_millis(10);
        let c5 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.6, 4.0, true, 0, t5);
        let r5 = core.step(c5, t5);
        assert_eq!(r5.frame, ZoneFrame::off());

        // Release both -> base scene returns cleanly.
        core.state_mut().blackout = false;
        core.state_mut().scene_dark = false;
        core.state_mut().active_strobe = None;
        let t6 = t5 + Duration::from_millis(10);
        let c6 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.65, 4.0, true, 0, t6);
        let r6 = core.step(c6, t6);
        assert_eq!(r6.frame[0].hue, 40000);
        assert_eq!(r6.frame[0].brightness, 20000);
    }

    #[test]
    fn strobe_runs_at_fixed_time_interval_regardless_of_clock_state() {
        let compositor = Compositor::new();
        let mut core = RenderCore::new(
            RenderEngineConfig::default(),
            compositor,
            ShowState {
                master_brightness: 1.0,
                ..ShowState::default()
            },
        )
        .expect("core");

        // Stopped Link clock with 0 peers (no BPM detected).
        let t0 = Instant::now();
        let stopped_clock =
            ClockState::from_beat(ClockSourceKind::AbletonLink, 0.0, 0.0, 4.0, false, 0, t0);
        core.state_mut().active_strobe = Some(StrobeDivision::QuarterBeat);

        // QuarterBeat = every 8 frames @ 60 Hz = 133.33ms period.
        // Over 0..390ms: pulses at 0ms (frame 0), 133.33ms (frame 8), 266.67ms (frame 16).
        let mut flash_ticks = 0usize;
        for step in 0..40 {
            let now = t0 + Duration::from_millis(step * 10);
            let mut snap = stopped_clock.clone();
            snap.timestamp = Some(now);
            let r = core.step(snap, now);
            if r.frame[0].brightness == u16::MAX {
                flash_ticks += 1;
            }
        }
        assert!(flash_ticks >= 3);

        core.state_mut().active_strobe = None;
        core.set_strobe_mode(StrobeTransportMode::Waveform);
        let base_t = t0 + Duration::from_millis(500);
        let _ = core.step(stopped_clock.clone(), base_t);

        core.state_mut().active_strobe = Some(StrobeDivision::QuarterBeat);
        let mut waveform_pulses = 0usize;
        for step in 0..50 {
            let now = base_t + Duration::from_millis(step * 10);
            let mut snap = stopped_clock.clone();
            snap.timestamp = Some(now);
            if core.step(snap, now).waveform_pulse.is_some() {
                waveform_pulses += 1;
            }
        }
        // Pulses at 0ms (0), 133.33ms (8), 266.67ms (16), 400.00ms (24) over 0..490ms = 4 pulses.
        assert_eq!(waveform_pulses, 4);
    }

    #[test]
    fn strip_going_dark_rotates_scene_hue_by_120_degrees() {
        use crate::engine::{AUDIO_BAND_SPLIT_SCENE_ID, BandSplitScene, DEFAULT_BAND_SPLIT_HUES_DEG};

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(
            BandSplitScene::new(
                AUDIO_BAND_SPLIT_SCENE_ID,
                DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
            )
            .with_hue_offset_deg(0.0)
            .with_rotation_deg_per_sec(0.0),
        ));

        let mut state = ShowState {
            active_scene_id: Some(AUDIO_BAND_SPLIT_SCENE_ID.to_owned()),
            ..ShowState::default()
        };
        state.audio.band_energies = vec![1.0, 1.0, 1.0];

        let mut core =
            RenderCore::new(RenderEngineConfig::default(), compositor, state).expect("core");
        let t0 = Instant::now();
        let clock = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.0, 4.0, true, 0, t0);

        // 1. Initial lit frame -> Low hue = 0 deg.
        let r0 = core.step(clock.clone(), t0);
        assert_eq!(r0.frame[29].hue, 0);

        // At 120 BPM (4/4), 4 bars = 8 seconds.
        // 2. Blackout at t0 + 10ms (for two ticks) -> rotates +120 deg once, not twice.
        core.state_mut().blackout = true;
        let _ = core.step(clock.clone(), t0 + Duration::from_millis(10));
        let _ = core.step(clock.clone(), t0 + Duration::from_millis(20));
        core.state_mut().blackout = false;
        let r1 = core.step(clock.clone(), t0 + Duration::from_millis(30));
        let expected_120 = Hsbk::from_normalized(120.0, 1.0, 1.0, Hsbk::DEFAULT_KELVIN).hue;
        assert_eq!(r1.frame[29].hue, expected_120);

        // 3. Hold dark within 4 bars (< 8s) -> cooldown blocks rotation (stays at 120 deg).
        core.state_mut().scene_dark = true;
        let _ = core.step(clock.clone(), t0 + Duration::from_secs(4));
        core.state_mut().scene_dark = false;
        let r_blocked = core.step(clock.clone(), t0 + Duration::from_secs(5));
        assert_eq!(r_blocked.frame[29].hue, expected_120);

        // 4. Hold dark after 4 bars (>= 8s since t0 + 10ms) -> rotates another +120 deg (to 240 deg).
        core.state_mut().scene_dark = true;
        let _ = core.step(clock.clone(), t0 + Duration::from_millis(8_010));
        core.state_mut().scene_dark = false;
        let r2 = core.step(clock.clone(), t0 + Duration::from_millis(8_020));
        let expected_240 = Hsbk::from_normalized(240.0, 1.0, 1.0, Hsbk::DEFAULT_KELVIN).hue;
        assert_eq!(r2.frame[29].hue, expected_240);

        // 5. Music quiet/stopped after another 4 bars -> must NOT rotate.
        core.state_mut().audio.band_energies = vec![0.0, 0.0, 0.0];
        let _ = core.step(clock.clone(), t0 + Duration::from_millis(16_010));
        core.state_mut().audio.band_energies = vec![1.0, 1.0, 1.0];
        let r3 = core.step(clock, t0 + Duration::from_millis(16_020));
        assert_eq!(r3.frame[29].hue, expected_240);
    }

    #[test]
    fn strobe_blanks_unlit_frames_even_when_scene_dark_is_false() {
        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(SolidTestScene::new(
            "color",
            Hsbk::new(40000, 65535, 20000, 3500),
        )));

        let mut core = RenderCore::new(
            RenderEngineConfig::default(),
            compositor,
            ShowState {
                active_scene_id: Some("color".to_owned()),
                active_strobe: Some(StrobeDivision::HalfBeat),
                master_brightness: 1.0,
                ..ShowState::default()
            },
        )
        .expect("core");

        let t0 = Instant::now();
        let c0 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.1, 4.0, true, 0, t0);
        // Pulse 0 -> immediate white flash.
        let r0 = core.step(c0, t0);
        assert_eq!(r0.frame[0].brightness, u16::MAX);

        // After flash_ms expires -> completely dark while still strobing.
        let t1 = t0 + Duration::from_millis(40);
        let c1 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.18, 4.0, true, 0, t1);
        let r1 = core.step(c1, t1);
        assert_eq!(r1.frame, ZoneFrame::off());

        // 250ms -> next white flash.
        let t2 = t0 + Duration::from_millis(250);
        let c2 = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.6, 4.0, true, 0, t2);
        let r2 = core.step(c2, t2);
        assert_eq!(r2.frame[0].brightness, u16::MAX);
    }

    #[test]
    fn deck_election_follows_bass_then_fader_then_master_fallback() {
        let mut state = DeckElectionState {
            master_deck: Some(1),
            ..DeckElectionState::default()
        };
        state.deck_phrases[0].label = Some("Outro".to_owned());
        state.deck_phrases[1].label = Some("Chorus".to_owned());

        // 1. No MIDI yet -> falls back to Rekordbox master deck (Deck 1).
        assert_eq!(state.elect_deck(), Some(1));
        assert_eq!(state.resolve_phrase().label.as_deref(), Some("Outro"));

        // 2. Both faders up (blend), Deck 1 bass up, Deck 2 bass cut -> Deck 1 stays active.
        state.fader = [1.0, 1.0];
        state.has_midi_fader = [true, true];
        state.bass = [0.5, 0.0];
        state.has_midi_bass = [true, true];
        assert_eq!(state.elect_deck(), Some(1));

        // 3. Bass swap (Deck 2 bass > Deck 1 bass) while Deck 1 fader is still 100% -> Deck 2 wins!
        state.bass = [0.0, 0.5];
        assert_eq!(state.elect_deck(), Some(2));
        assert_eq!(state.resolve_phrase().label.as_deref(), Some("Chorus"));

        // 4. Both basses tied -> falls back to fader difference.
        state.bass = [0.5, 0.5];
        state.fader = [0.9, 0.4];
        assert_eq!(state.elect_deck(), Some(1));
        state.fader = [0.4, 0.9];
        assert_eq!(state.elect_deck(), Some(2));

        // 5. Both bass and faders tied -> falls back to Rekordbox master deck (Deck 1).
        state.fader = [1.0, 1.0];
        assert_eq!(state.elect_deck(), Some(1));
    }

    #[test]
    fn pre_chorus_blackout_triggers_only_in_up_within_two_beats_of_chorus() {
        let mut p = PhraseState {
            label: Some("Up 2".to_owned()),
            next_label: Some("Chorus 1".to_owned()),
            count_in_beats: Some(3),
            ..PhraseState::default()
        };
        assert!(!is_pre_chorus_blackout(&p));

        p.count_in_beats = Some(2);
        assert!(is_pre_chorus_blackout(&p));

        p.count_in_beats = Some(1);
        assert!(is_pre_chorus_blackout(&p));

        p.count_in_beats = Some(0);
        assert!(!is_pre_chorus_blackout(&p));

        p.count_in_beats = Some(2);
        p.next_label = Some("Down 1".to_owned());
        assert!(!is_pre_chorus_blackout(&p));

        p.next_label = Some("Chorus".to_owned());
        p.label = Some("Chorus".to_owned());
        assert!(!is_pre_chorus_blackout(&p));
    }

    #[test]
    fn transition_scene_switches_to_music_when_chorus_starts() {
        use crate::engine::{BandSplitScene, DEFAULT_BAND_SPLIT_HUES_DEG, TransitionScene};

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(TransitionScene::new(TRANSITION_SCENE_ID)));
        compositor.register_scene(Box::new(BandSplitScene::new(
            AUDIO_BAND_SPLIT_SCENE_ID,
            DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
        )));

        let mut state = ShowState {
            active_scene_id: Some(TRANSITION_SCENE_ID.to_owned()),
            ..ShowState::default()
        };
        state.phrase.label = Some("Up 1".to_owned());
        state.phrase.next_label = Some("Chorus 1".to_owned());
        state.phrase.count_in_beats = Some(16);

        let mut core =
            RenderCore::new(RenderEngineConfig::default(), compositor, state).expect("core");
        let t0 = Instant::now();
        let clock = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.0, 4.0, true, 0, t0);

        // Before chorus starts, stays on Transition.
        let r0 = core.step(clock.clone(), t0);
        assert_eq!(core.state().active_scene_id.as_deref(), Some(TRANSITION_SCENE_ID));
        assert!(r0.frame.zones().iter().any(|z| z.brightness > 0));

        // As soon as Chorus starts, switches to Music immediately.
        core.state_mut().phrase.label = Some("Chorus 1".to_owned());
        core.state_mut().phrase.next_label = None;
        core.state_mut().phrase.count_in_beats = None;
        let r1 = core.step(clock, t0 + Duration::from_millis(20));
        assert!(r1.state_changed);
        assert_eq!(
            core.state().active_scene_id.as_deref(),
            Some(AUDIO_BAND_SPLIT_SCENE_ID)
        );
    }

    #[test]
    fn transition_selected_mid_chorus_waits_for_next_chorus() {
        use crate::engine::{BandSplitScene, DEFAULT_BAND_SPLIT_HUES_DEG, TransitionScene};

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(TransitionScene::new(TRANSITION_SCENE_ID)));
        compositor.register_scene(Box::new(BandSplitScene::new(
            AUDIO_BAND_SPLIT_SCENE_ID,
            DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
        )));

        let mut state = ShowState {
            active_scene_id: Some(AUDIO_BAND_SPLIT_SCENE_ID.to_owned()),
            ..ShowState::default()
        };
        state.phrase.label = Some("Chorus 1".to_owned());

        let mut core =
            RenderCore::new(RenderEngineConfig::default(), compositor, state).expect("core");
        let t0 = Instant::now();
        let clock = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.0, 4.0, true, 0, t0);

        // 1. Running Music during Chorus.
        core.step(clock.clone(), t0);

        // 2. User clicks Transition while still in Chorus -> must stay on Transition.
        core.state_mut().active_scene_id = Some(TRANSITION_SCENE_ID.to_owned());
        let r1 = core.step(clock.clone(), t0 + Duration::from_millis(20));
        assert!(r1.state_changed);
        assert_eq!(
            core.state().active_scene_id.as_deref(),
            Some(TRANSITION_SCENE_ID)
        );

        // 3. Phrase moves to Down -> Up -> still on Transition.
        core.state_mut().phrase.label = Some("Down 1".to_owned());
        core.step(clock.clone(), t0 + Duration::from_millis(40));
        assert_eq!(
            core.state().active_scene_id.as_deref(),
            Some(TRANSITION_SCENE_ID)
        );

        core.state_mut().phrase.label = Some("Up 1".to_owned());
        core.state_mut().phrase.next_label = Some("Chorus 2".to_owned());
        core.state_mut().phrase.count_in_beats = Some(16);
        core.step(clock.clone(), t0 + Duration::from_millis(60));
        assert_eq!(
            core.state().active_scene_id.as_deref(),
            Some(TRANSITION_SCENE_ID)
        );

        // 4. Next Chorus starts -> switches to Music.
        core.state_mut().phrase.label = Some("Chorus 2".to_owned());
        core.state_mut().phrase.next_label = None;
        core.state_mut().phrase.count_in_beats = None;
        let r4 = core.step(clock, t0 + Duration::from_millis(80));
        assert!(r4.state_changed);
        assert_eq!(
            core.state().active_scene_id.as_deref(),
            Some(AUDIO_BAND_SPLIT_SCENE_ID)
        );
    }

    #[test]
    fn lifx_app_holds_zones_and_transition_captures_at_16_beats() {
        use crate::engine::{BlankScene, TransitionScene};

        let transition = TransitionScene::new(TRANSITION_SCENE_ID);
        let transition_handle = transition.state_handle();

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(BlankScene::new(PASSTHROUGH_SCENE_ID)));
        compositor.register_scene(Box::new(transition));

        let mut state = ShowState {
            active_scene_id: Some(PASSTHROUGH_SCENE_ID.to_owned()),
            ..ShowState::default()
        };
        state.phrase.label = Some("Verse 1".to_owned());
        state.phrase.next_label = Some("Chorus 1".to_owned());
        state.phrase.count_in_beats = Some(24);

        let mut core =
            RenderCore::new(RenderEngineConfig::default(), compositor, state).expect("core");
        core.set_transition_handle(transition_handle);
        let t0 = Instant::now();
        let clock = ClockState::from_beat(ClockSourceKind::Internal, 120.0, 0.0, 4.0, true, 0, t0);

        // 1. On LIFX App -> zones held so external app controls strip.
        let r0 = core.step(clock.clone(), t0);
        assert!(r0.strobe_zone_hold);
        assert!(!r0.request_zone_capture);

        // 2. Switch to Transition while > 16 beats out -> still holds zones!
        core.state_mut().active_scene_id = Some(TRANSITION_SCENE_ID.to_owned());
        let r1 = core.step(clock.clone(), t0 + Duration::from_millis(20));
        assert!(r1.strobe_zone_hold);
        assert!(!r1.request_zone_capture);

        // 3. Hit 16 beats before Chorus -> triggers one-shot capture request.
        core.state_mut().phrase.count_in_beats = Some(16);
        let r2 = core.step(clock.clone(), t0 + Duration::from_millis(40));
        assert!(r2.request_zone_capture);
        assert!(r2.strobe_zone_hold);

        // 4. Capture completes with cyan zones -> releases hold and renders captured cyan!
        let cyan = Hsbk::from_normalized(180.0, 1.0, 0.8, 3500);
        core.finish_transition_capture(Some([cyan; ZONE_COUNT]));
        let r3 = core.step(clock, t0 + Duration::from_millis(60));
        assert!(!r3.strobe_zone_hold);
        assert_eq!(r3.frame.zones()[59], cyan);
    }

    #[test]
    fn passthrough_ignores_pre_chorus_blackout() {
        use crate::engine::BlankScene;

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(BlankScene::new(PASSTHROUGH_SCENE_ID)));

        let state = ShowState {
            active_scene_id: Some(PASSTHROUGH_SCENE_ID.to_owned()),
            phrase: PhraseState {
                label: Some("Up 1".to_owned()),
                next_label: Some("Chorus 1".to_owned()),
                count_in_beats: Some(1),
                ..PhraseState::default()
            },
            ..ShowState::default()
        };

        let t0 = Instant::now();
        let clock = ClockState::from_beat(ClockSourceKind::Internal, 128.0, 0.0, 4.0, true, 0, t0);
        let mut core =
            RenderCore::new(RenderEngineConfig::default(), compositor, state).expect("core");
        let report = core.step(clock, t0 + Duration::from_millis(20));

        assert!(
            report.strobe_zone_hold,
            "Passthrough must stay held and not black out on Up -> Chorus count-in"
        );
    }
}
