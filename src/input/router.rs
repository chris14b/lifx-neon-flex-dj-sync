//! Unified input-to-action routing layer for UI, keyboard, MIDI (T8), and OSC (T9).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::clock::{ClockManager, SharedClock};
use crate::engine::{MUSIC_MANUAL_SCENE_ID, RenderCore, RenderEngineHandle};
use crate::error::Result;
use crate::input::keyboard::{KeyBinding, KeyChord, KeyEvent, KeyMap};
use crate::input::midi::{
    MidiCcKey, MidiDispatch, MidiMap, MidiMessage, MidiNoteBinding, MidiNoteKey, parse_midi_message,
};
use crate::types::{Action, ManualMusicMode, StrobeDivision, StrobeTransportMode};

/// Continuous parameter target that scales a normalized `[0.0, 1.0]` input
/// (UI slider, MIDI CC, or fader) into a concrete [`Action`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum ContinuousTarget {
    /// Scales `[0.0, 1.0]` linearly into master dimmer brightness `[min, max]`.
    MasterBrightness {
        #[serde(default)]
        min: f32,
        #[serde(default = "default_unit_max")]
        max: f32,
    },
    /// Scales `[0.0, 1.0]` linearly into manual BPM `[min_bpm, max_bpm]`.
    Bpm { min_bpm: f64, max_bpm: f64 },
    /// Scales `[0.0, 1.0]` linearly into a signed beat phase nudge `[min_beats, max_beats]`.
    NudgePhase { min_beats: f64, max_beats: f64 },
}

const fn default_unit_max() -> f32 {
    1.0
}

impl Default for ContinuousTarget {
    fn default() -> Self {
        Self::MasterBrightness { min: 0.0, max: 1.0 }
    }
}

impl ContinuousTarget {
    /// Converts a normalized `[0.0, 1.0]` control value into a concrete [`Action`].
    #[must_use]
    pub fn to_action(&self, normalized: f32) -> Action {
        let norm = if normalized.is_finite() {
            normalized.clamp(0.0, 1.0)
        } else {
            0.0
        };
        match self {
            Self::MasterBrightness { min, max } => {
                let lo = if min.is_finite() { *min } else { 0.0 };
                let hi = if max.is_finite() { *max } else { 1.0 };
                let value = lo + (hi - lo) * norm;
                Action::SetMasterBrightness(value.clamp(0.0, 1.0))
            }
            Self::Bpm { min_bpm, max_bpm } => {
                let lo = if min_bpm.is_finite() { *min_bpm } else { 60.0 };
                let hi = if max_bpm.is_finite() { *max_bpm } else { 180.0 };
                Action::SetBpm(lo + (hi - lo) * f64::from(norm))
            }
            Self::NudgePhase {
                min_beats,
                max_beats,
            } => {
                let lo = if min_beats.is_finite() {
                    *min_beats
                } else {
                    -0.25
                };
                let hi = if max_beats.is_finite() {
                    *max_beats
                } else {
                    0.25
                };
                Action::NudgePhase(lo + (hi - lo) * f64::from(norm))
            }
        }
    }
}

/// External event hook key for automated transitions (e.g. `rkbx_link` OSC phrase/count-in events in T9).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "event", content = "value", rename_all = "snake_case")]
pub enum HookTrigger {
    /// Fires when a specific phrase label is entered (e.g. `"Chorus"`, `"Drop"`).
    PhraseLabel(String),
    /// Fires on any phrase label transition.
    AnyPhraseChange,
    /// Fires when phrase count-in reaches `beats` remaining.
    PhraseCountIn(i32),
    /// Fires when an OSC beat trigger fires for a subdivision (e.g. `"1"`, `"0.5"`, `"4"`).
    BeatTrigger(String),
    /// Fires on any custom named trigger.
    Custom(String),
}

/// Outcome returned when routing an [`Action`].
#[derive(Debug, Clone, PartialEq)]
pub struct ActionOutcome {
    /// The action that was routed.
    pub action: Action,
    /// Whether the target subsystem accepted/handled the action.
    pub handled: bool,
    /// Whether immediate render/pacer priority preemption was requested.
    pub immediate_dispatch: bool,
}

/// Live telemetry counters for [`ActionRouter`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActionRouterTelemetry {
    /// Total actions dispatched through the router.
    pub dispatched_actions: u64,
    /// Total high-priority actions that triggered immediate engine/pacer dispatch.
    pub priority_actions: u64,
    /// Total keyboard events processed (`Down` and `Up`).
    pub key_events_processed: u64,
    /// Total actions emitted by keyboard bindings.
    pub key_actions_triggered: u64,
    /// Total continuous parameter actions dispatched.
    pub continuous_actions: u64,
    /// Total MIDI messages processed.
    pub midi_messages_processed: u64,
    /// Total actions emitted by MIDI bindings.
    pub midi_actions_triggered: u64,
    /// Total hook-triggered actions dispatched.
    pub hook_actions_triggered: u64,
    /// Total actions that returned an error.
    pub failed_actions: u64,
}

#[derive(Debug)]
struct RouterInner {
    clock: SharedClock,
    engine: RenderEngineHandle,
    keymap: Mutex<KeyMap>,
    midimap: Mutex<MidiMap>,
    hooks: Mutex<BTreeMap<HookTrigger, Vec<Action>>>,
    telemetry: Mutex<ActionRouterTelemetry>,
}

/// Cloneable, thread-safe action router unifying keyboard, UI, MIDI (T8), and OSC (T9)
/// inputs and dispatching high-priority control changes directly to [`SharedClock`] and
/// [`RenderEngineHandle`] with minimal queuing delay.
#[derive(Debug, Clone)]
pub struct ActionRouter {
    inner: Arc<RouterInner>,
}

impl ActionRouter {
    /// Creates a new [`ActionRouter`] wired to `clock` and `engine` with an empty [`KeyMap`].
    #[must_use]
    pub fn new(clock: SharedClock, engine: RenderEngineHandle) -> Self {
        Self::with_keymap(clock, engine, KeyMap::new())
    }

    /// Creates a new [`ActionRouter`] pre-populated with `keymap`.
    #[must_use]
    pub fn with_keymap(clock: SharedClock, engine: RenderEngineHandle, keymap: KeyMap) -> Self {
        Self {
            inner: Arc::new(RouterInner {
                clock,
                engine,
                keymap: Mutex::new(keymap),
                midimap: Mutex::new(MidiMap::new()),
                hooks: Mutex::new(BTreeMap::new()),
                telemetry: Mutex::new(ActionRouterTelemetry::default()),
            }),
        }
    }

    /// Returns a reference to the underlying [`SharedClock`].
    #[must_use]
    pub fn clock(&self) -> &SharedClock {
        &self.inner.clock
    }

    /// Returns a reference to the underlying [`RenderEngineHandle`].
    #[must_use]
    pub fn engine(&self) -> &RenderEngineHandle {
        &self.inner.engine
    }

    /// Returns a snapshot of [`ActionRouterTelemetry`].
    #[must_use]
    pub fn telemetry(&self) -> ActionRouterTelemetry {
        self.inner
            .telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Binds a keyboard [`KeyChord`] to a [`KeyBinding`], returning any previous binding.
    pub fn bind_key(&self, chord: impl Into<KeyChord>, binding: KeyBinding) -> Option<KeyBinding> {
        self.inner
            .keymap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind(chord, binding)
    }

    /// Unbinds a keyboard [`KeyChord`], returning its previous binding if present.
    pub fn unbind_key(&self, chord: &KeyChord) -> Option<KeyBinding> {
        self.inner
            .keymap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unbind(chord)
    }

    /// Replaces the active [`KeyMap`], releasing any previously held momentary keys first.
    pub fn replace_keymap(&self, new_map: KeyMap) -> Result<Vec<ActionOutcome>> {
        let release_actions = {
            let mut map = self
                .inner
                .keymap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let releases = map.release_all_held();
            *map = new_map;
            releases
        };
        let now = monotonic_now();
        self.dispatch_batch_at(release_actions, now)
    }

    /// Snapshots the current [`KeyMap`] configuration (for UI inspection or persistence).
    #[must_use]
    pub fn keymap_snapshot(&self) -> KeyMap {
        self.inner
            .keymap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Appends an [`Action`] to run whenever `trigger` fires.
    pub fn bind_hook(&self, trigger: HookTrigger, action: Action) {
        self.inner
            .hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(trigger)
            .or_default()
            .push(action);
    }

    /// Replaces all actions bound to `trigger`.
    pub fn set_hook_actions(&self, trigger: HookTrigger, actions: Vec<Action>) {
        let mut hooks = self
            .inner
            .hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if actions.is_empty() {
            hooks.remove(&trigger);
        } else {
            hooks.insert(trigger, actions);
        }
    }

    /// Removes all actions bound to `trigger`, returning them.
    pub fn unbind_hook(&self, trigger: &HookTrigger) -> Vec<Action> {
        self.inner
            .hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(trigger)
            .unwrap_or_default()
    }

    /// Snapshots all registered hook triggers and their bound actions.
    #[must_use]
    pub fn hooks_snapshot(&self) -> BTreeMap<HookTrigger, Vec<Action>> {
        self.inner
            .hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Dispatches a single programmatic [`Action`] using the current monotonic timestamp.
    pub fn dispatch(&self, action: Action) -> Result<ActionOutcome> {
        self.dispatch_at(action, monotonic_now())
    }

    /// Dispatches a single programmatic [`Action`] using an explicit monotonic timestamp `now`.
    pub fn dispatch_at(&self, action: Action, now: Instant) -> Result<ActionOutcome> {
        let result = route_to_subsystems(&self.inner.clock, &self.inner.engine, &action, now);
        let mut stats = self
            .inner
            .telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stats.dispatched_actions = stats.dispatched_actions.saturating_add(1);
        match &result {
            Ok(outcome) => {
                if outcome.immediate_dispatch {
                    stats.priority_actions = stats.priority_actions.saturating_add(1);
                }
            }
            Err(_) => {
                stats.failed_actions = stats.failed_actions.saturating_add(1);
            }
        }
        result
    }

    /// Dispatches a sequence of [`Action`]s in order at the current monotonic timestamp.
    pub fn dispatch_batch(
        &self,
        actions: impl IntoIterator<Item = Action>,
    ) -> Result<Vec<ActionOutcome>> {
        self.dispatch_batch_at(actions, monotonic_now())
    }

    /// Dispatches a sequence of [`Action`]s in order at `now`.
    pub fn dispatch_batch_at(
        &self,
        actions: impl IntoIterator<Item = Action>,
        now: Instant,
    ) -> Result<Vec<ActionOutcome>> {
        let mut outcomes = Vec::new();
        for action in actions {
            outcomes.push(self.dispatch_at(action, now)?);
        }
        Ok(outcomes)
    }

    /// Converts a normalized `[0.0, 1.0]` value via `target` and dispatches the resulting [`Action`].
    pub fn dispatch_continuous(
        &self,
        target: &ContinuousTarget,
        normalized: f32,
    ) -> Result<ActionOutcome> {
        self.dispatch_continuous_at(target, normalized, monotonic_now())
    }

    /// Converts a normalized `[0.0, 1.0]` value via `target` and dispatches at `now`.
    pub fn dispatch_continuous_at(
        &self,
        target: &ContinuousTarget,
        normalized: f32,
        now: Instant,
    ) -> Result<ActionOutcome> {
        let action = target.to_action(normalized);
        let outcome = self.dispatch_at(action, now)?;
        let mut stats = self
            .inner
            .telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stats.continuous_actions = stats.continuous_actions.saturating_add(1);
        Ok(outcome)
    }

    /// Processes a keyboard [`KeyEvent`] (`Down` / `Up`) and immediately dispatches any bound action(s).
    pub fn handle_key_event(&self, event: KeyEvent) -> Result<Vec<ActionOutcome>> {
        self.handle_key_event_at(event, monotonic_now())
    }

    /// Processes a keyboard [`KeyEvent`] at `now` and immediately dispatches any bound action(s).
    pub fn handle_key_event_at(&self, event: KeyEvent, now: Instant) -> Result<Vec<ActionOutcome>> {
        let actions = {
            let mut map = self
                .inner
                .keymap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.process_event(event)
        };

        {
            let mut stats = self
                .inner
                .telemetry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            stats.key_events_processed = stats.key_events_processed.saturating_add(1);
            stats.key_actions_triggered = stats
                .key_actions_triggered
                .saturating_add(actions.len() as u64);
        }

        self.dispatch_batch_at(actions, now)
    }

    /// Releases all currently held momentary keys (e.g., on UI focus loss) and dispatches their
    /// paired release actions immediately.
    pub fn release_held_keys(&self) -> Result<Vec<ActionOutcome>> {
        self.release_held_keys_at(monotonic_now())
    }

    /// Releases all currently held momentary keys at `now`.
    pub fn release_held_keys_at(&self, now: Instant) -> Result<Vec<ActionOutcome>> {
        let actions = {
            let mut map = self
                .inner
                .keymap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.release_all_held()
        };
        self.dispatch_batch_at(actions, now)
    }

    /// Binds a MIDI note to a [`MidiNoteBinding`], returning any previous binding.
    pub fn bind_midi_note(
        &self,
        key: MidiNoteKey,
        binding: MidiNoteBinding,
    ) -> Option<MidiNoteBinding> {
        self.inner
            .midimap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind_note(key, binding)
    }

    /// Unbinds a MIDI note, returning its previous binding if present.
    pub fn unbind_midi_note(&self, key: &MidiNoteKey) -> Option<MidiNoteBinding> {
        self.inner
            .midimap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unbind_note(key)
    }

    /// Binds a MIDI CC controller to a [`ContinuousTarget`], returning any previous target.
    pub fn bind_midi_cc(
        &self,
        key: MidiCcKey,
        target: ContinuousTarget,
    ) -> Option<ContinuousTarget> {
        self.inner
            .midimap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind_cc(key, target)
    }

    /// Unbinds a MIDI CC controller, returning its previous target if present.
    pub fn unbind_midi_cc(&self, key: &MidiCcKey) -> Option<ContinuousTarget> {
        self.inner
            .midimap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unbind_cc(key)
    }

    /// Replaces the active [`MidiMap`], releasing any previously held momentary notes first.
    pub fn replace_midimap(&self, new_map: MidiMap) -> Result<Vec<ActionOutcome>> {
        let release_actions = {
            let mut map = self
                .inner
                .midimap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let releases = map.release_all_held();
            *map = new_map;
            releases
        };
        let now = monotonic_now();
        self.dispatch_batch_at(release_actions, now)
    }

    /// Snapshots the current [`MidiMap`] configuration.
    #[must_use]
    pub fn midimap_snapshot(&self) -> MidiMap {
        self.inner
            .midimap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Parses raw MIDI bytes and dispatches any mapped actions.
    pub fn handle_midi_bytes(&self, bytes: &[u8]) -> Result<Vec<ActionOutcome>> {
        match parse_midi_message(bytes) {
            Some(msg) => self.handle_midi_message(msg),
            None => Ok(Vec::new()),
        }
    }

    /// Processes a parsed [`MidiMessage`] and dispatches any bound actions or continuous targets.
    pub fn handle_midi_message(&self, msg: MidiMessage) -> Result<Vec<ActionOutcome>> {
        self.handle_midi_message_at(msg, monotonic_now())
    }

    /// Processes a parsed [`MidiMessage`] at `now` and dispatches any bound actions.
    pub fn handle_midi_message_at(
        &self,
        msg: MidiMessage,
        now: Instant,
    ) -> Result<Vec<ActionOutcome>> {
        let dispatches = {
            let mut map = self
                .inner
                .midimap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.process_message(msg)
        };

        {
            let mut stats = self
                .inner
                .telemetry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            stats.midi_messages_processed = stats.midi_messages_processed.saturating_add(1);
            stats.midi_actions_triggered = stats
                .midi_actions_triggered
                .saturating_add(dispatches.len() as u64);
        }

        let mut outcomes = Vec::with_capacity(dispatches.len());
        for item in dispatches {
            match item {
                MidiDispatch::Action(action) => {
                    outcomes.push(self.dispatch_at(action, now)?);
                }
                MidiDispatch::Continuous { target, normalized } => {
                    outcomes.push(self.dispatch_continuous_at(&target, normalized, now)?);
                }
            }
        }
        Ok(outcomes)
    }

    /// Releases all currently held momentary MIDI notes and dispatches their release actions.
    pub fn release_held_midi(&self) -> Result<Vec<ActionOutcome>> {
        self.release_held_midi_at(monotonic_now())
    }

    /// Releases all currently held momentary MIDI notes at `now`.
    pub fn release_held_midi_at(&self, now: Instant) -> Result<Vec<ActionOutcome>> {
        let actions = {
            let mut map = self
                .inner
                .midimap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.release_all_held()
        };
        self.dispatch_batch_at(actions, now)
    }

    /// Fires any [`Action`]s registered for `trigger`.
    pub fn trigger_hook(&self, trigger: &HookTrigger) -> Result<Vec<ActionOutcome>> {
        self.trigger_hook_at(trigger, monotonic_now())
    }

    /// Fires any [`Action`]s registered for `trigger` at `now`.
    pub fn trigger_hook_at(
        &self,
        trigger: &HookTrigger,
        now: Instant,
    ) -> Result<Vec<ActionOutcome>> {
        let actions = {
            let hooks = self
                .inner
                .hooks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            hooks.get(trigger).cloned().unwrap_or_default()
        };
        if actions.is_empty() {
            return Ok(Vec::new());
        }
        let outcomes = self.dispatch_batch_at(actions, now)?;
        let mut stats = self
            .inner
            .telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stats.hook_actions_triggered = stats
            .hook_actions_triggered
            .saturating_add(outcomes.len() as u64);
        Ok(outcomes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClockDispatchMode {
    Normal,
    Override,
    Beat,
}

trait ActionSink {
    fn activate_scene(&mut self, id: String);
    fn set_manual_music_mode(&mut self, mode: ManualMusicMode) -> bool;
    fn clear_scene(&mut self);
    fn set_override(&mut self, id: String, active: bool);
    fn toggle_override(&mut self, id: &str);
    fn set_scene_dark(&mut self, dark: bool);
    fn toggle_scene_dark(&mut self);
    fn set_blackout(&mut self, blackout: bool);
    fn toggle_blackout(&mut self);
    fn set_master_brightness(&mut self, value: f32);
    fn adjust_master_brightness(&mut self, delta: f32);
    fn set_modulation_enabled(&mut self, id: &str, enabled: bool) -> bool;
    fn toggle_modulation(&mut self, id: &str) -> bool;
    fn set_strobe(&mut self, division: Option<StrobeDivision>);
    fn toggle_strobe(&mut self, division: StrobeDivision);
    fn trigger_strobe_flash(&mut self);
    fn set_strobe_mode(&mut self, mode: StrobeTransportMode);
    fn set_strobe_flash_ms(&mut self, flash_ms: u16);
    fn handle_clock_action(
        &mut self,
        action: &Action,
        now: Instant,
        mode: ClockDispatchMode,
    ) -> Result<bool>;
}

struct SyncSink<'a> {
    clock: &'a mut ClockManager,
    core: &'a mut RenderCore,
}

impl ActionSink for SyncSink<'_> {
    fn activate_scene(&mut self, id: String) {
        self.core.state_mut().active_scene_id = Some(id);
    }

    fn set_manual_music_mode(&mut self, mode: ManualMusicMode) -> bool {
        if self.core.state().active_scene_id.as_deref() == Some(MUSIC_MANUAL_SCENE_ID) {
            self.core.state_mut().manual_music_mode = mode;
            true
        } else {
            false
        }
    }

    fn clear_scene(&mut self) {
        self.core.state_mut().active_scene_id = None;
    }

    fn set_override(&mut self, id: String, active: bool) {
        self.core.state_mut().set_override(id, active);
    }

    fn toggle_override(&mut self, id: &str) {
        self.core.state_mut().toggle_override(id);
    }

    fn set_scene_dark(&mut self, dark: bool) {
        self.core.state_mut().scene_dark = dark;
    }

    fn toggle_scene_dark(&mut self) {
        let next = !self.core.state().scene_dark;
        self.core.state_mut().scene_dark = next;
    }

    fn set_blackout(&mut self, blackout: bool) {
        self.core.state_mut().blackout = blackout;
    }

    fn toggle_blackout(&mut self) {
        let next = !self.core.state().blackout;
        self.core.state_mut().blackout = next;
    }

    fn set_master_brightness(&mut self, value: f32) {
        self.core.state_mut().set_master_brightness(value);
    }

    fn adjust_master_brightness(&mut self, delta: f32) {
        self.core.state_mut().adjust_master_brightness(delta);
    }

    fn set_modulation_enabled(&mut self, id: &str, enabled: bool) -> bool {
        let prev = self.core.compositor().is_modulation_enabled(id);
        let found = self
            .core
            .compositor_mut()
            .set_modulation_enabled(id, enabled);
        if found && prev != Some(enabled) {
            self.core.request_override_dispatch();
        }
        found
    }

    fn toggle_modulation(&mut self, id: &str) -> bool {
        let toggled = self.core.compositor_mut().toggle_modulation(id).is_some();
        if toggled {
            self.core.request_override_dispatch();
        }
        toggled
    }

    fn set_strobe(&mut self, division: Option<StrobeDivision>) {
        self.core.state_mut().active_strobe = division;
    }

    fn toggle_strobe(&mut self, division: StrobeDivision) {
        let state = self.core.state_mut();
        if state.active_strobe == Some(division) {
            state.active_strobe = None;
        } else {
            state.active_strobe = Some(division);
        }
    }

    fn trigger_strobe_flash(&mut self) {
        self.core.request_strobe_flash();
    }

    fn set_strobe_mode(&mut self, mode: StrobeTransportMode) {
        self.core.set_strobe_mode(mode);
    }

    fn set_strobe_flash_ms(&mut self, flash_ms: u16) {
        self.core.set_strobe_flash_ms(flash_ms);
    }

    fn handle_clock_action(
        &mut self,
        action: &Action,
        now: Instant,
        mode: ClockDispatchMode,
    ) -> Result<bool> {
        let handled = self.clock.handle_action(action, now)?;
        self.core.state_mut().clock = self.clock.snapshot(now);
        match mode {
            ClockDispatchMode::Normal => {}
            ClockDispatchMode::Override => {
                if handled {
                    self.core.request_override_dispatch();
                }
            }
            ClockDispatchMode::Beat => {
                self.core.request_beat_dispatch();
            }
        }
        Ok(handled)
    }
}

struct LiveEngineSink<'a> {
    clock: &'a SharedClock,
    engine: &'a RenderEngineHandle,
}

impl ActionSink for LiveEngineSink<'_> {
    fn activate_scene(&mut self, id: String) {
        self.engine.activate_scene(id);
    }

    fn set_manual_music_mode(&mut self, mode: ManualMusicMode) -> bool {
        self.engine.set_manual_music_mode(mode)
    }

    fn clear_scene(&mut self) {
        self.engine.clear_scene();
    }

    fn set_override(&mut self, id: String, active: bool) {
        self.engine.set_override(id, active);
    }

    fn toggle_override(&mut self, id: &str) {
        self.engine.toggle_override(id);
    }

    fn set_scene_dark(&mut self, dark: bool) {
        self.engine.set_scene_dark(dark);
    }

    fn toggle_scene_dark(&mut self) {
        self.engine.toggle_scene_dark();
    }

    fn set_blackout(&mut self, blackout: bool) {
        self.engine.set_blackout(blackout);
    }

    fn toggle_blackout(&mut self) {
        self.engine.toggle_blackout();
    }

    fn set_master_brightness(&mut self, value: f32) {
        self.engine.set_master_brightness(value);
    }

    fn adjust_master_brightness(&mut self, delta: f32) {
        self.engine.adjust_master_brightness(delta);
    }

    fn set_modulation_enabled(&mut self, id: &str, enabled: bool) -> bool {
        self.engine.set_modulation_enabled(id, enabled)
    }

    fn toggle_modulation(&mut self, id: &str) -> bool {
        self.engine.toggle_modulation(id).is_some()
    }

    fn set_strobe(&mut self, division: Option<StrobeDivision>) {
        self.engine.set_strobe(division);
    }

    fn toggle_strobe(&mut self, division: StrobeDivision) {
        self.engine.toggle_strobe(division);
    }

    fn trigger_strobe_flash(&mut self) {
        self.engine.trigger_strobe_flash();
    }

    fn set_strobe_mode(&mut self, mode: StrobeTransportMode) {
        self.engine.set_strobe_mode(mode);
    }

    fn set_strobe_flash_ms(&mut self, flash_ms: u16) {
        self.engine.set_strobe_flash_ms(flash_ms);
    }

    fn handle_clock_action(
        &mut self,
        action: &Action,
        now: Instant,
        mode: ClockDispatchMode,
    ) -> Result<bool> {
        let handled = self.clock.handle_action(action, now)?;
        let snap = self.clock.snapshot(now);
        match mode {
            ClockDispatchMode::Normal => self.engine.sync_clock(snap, false),
            ClockDispatchMode::Override => self.engine.sync_clock(snap, handled),
            ClockDispatchMode::Beat => self.engine.trigger_beat(snap),
        }
        Ok(handled)
    }
}

/// Synchronously applies an [`Action`] directly to a [`ClockManager`] and [`RenderCore`]
/// (useful for deterministic synchronous testing without spawning async tasks).
pub fn apply_action_sync(
    clock: &mut ClockManager,
    core: &mut RenderCore,
    action: &Action,
    now: Instant,
) -> Result<ActionOutcome> {
    let mut sink = SyncSink { clock, core };
    route_action_to_sink(&mut sink, action, now)
}

fn route_to_subsystems(
    clock: &SharedClock,
    engine: &RenderEngineHandle,
    action: &Action,
    now: Instant,
) -> Result<ActionOutcome> {
    let mut sink = LiveEngineSink { clock, engine };
    route_action_to_sink(&mut sink, action, now)
}

fn route_action_to_sink<S: ActionSink>(
    sink: &mut S,
    action: &Action,
    now: Instant,
) -> Result<ActionOutcome> {
    let (handled, immediate_dispatch) = match action {
        Action::ActivateScene(id) => {
            sink.activate_scene(id.clone());
            (true, true)
        }
        Action::SetManualMusicMode(mode) => {
            let applied = sink.set_manual_music_mode(*mode);
            (applied, applied)
        }
        Action::ClearScene => {
            sink.clear_scene();
            (true, true)
        }
        Action::MomentaryOverride { id, active } => {
            sink.set_override(id.clone(), *active);
            (true, true)
        }
        Action::ToggleOverride(id) => {
            sink.toggle_override(id);
            (true, true)
        }
        Action::SetSceneDark(dark) => {
            sink.set_scene_dark(*dark);
            (true, true)
        }
        Action::ToggleSceneDark => {
            sink.toggle_scene_dark();
            (true, true)
        }
        Action::SetBlackout(blackout) => {
            sink.set_blackout(*blackout);
            (true, true)
        }
        Action::ToggleBlackout => {
            sink.toggle_blackout();
            (true, true)
        }
        Action::SetMasterBrightness(value) => {
            sink.set_master_brightness(*value);
            (true, true)
        }
        Action::AdjustMasterBrightness(delta) => {
            sink.adjust_master_brightness(*delta);
            (true, true)
        }
        Action::SetModulationEnabled { id, enabled } => {
            let found = sink.set_modulation_enabled(id, *enabled);
            (found, found)
        }
        Action::ToggleModulation(id) => {
            let found = sink.toggle_modulation(id);
            (found, found)
        }
        Action::SetStrobe(division) => {
            sink.set_strobe(*division);
            (true, true)
        }
        Action::ToggleStrobe(division) => {
            sink.toggle_strobe(*division);
            (true, true)
        }
        Action::TriggerStrobeFlash => {
            sink.trigger_strobe_flash();
            (true, true)
        }
        Action::SetStrobeMode(mode) => {
            sink.set_strobe_mode(*mode);
            (true, false)
        }
        Action::SetStrobeFlashMs(flash_ms) => {
            sink.set_strobe_flash_ms(*flash_ms);
            (true, false)
        }
        Action::TriggerBeat => {
            let _ = sink.handle_clock_action(action, now, ClockDispatchMode::Beat)?;
            (true, true)
        }
        Action::SetClockSource(_) | Action::ResyncPhase => {
            let handled = sink.handle_clock_action(action, now, ClockDispatchMode::Override)?;
            (handled, handled)
        }
        Action::TapTempo
        | Action::SetBpm(_)
        | Action::AdjustBpm(_)
        | Action::NudgePhase(_)
        | Action::SetTransportPlaying(_)
        | Action::ToggleTransportPlaying => {
            let handled = sink.handle_clock_action(action, now, ClockDispatchMode::Normal)?;
            (handled, false)
        }
    };

    Ok(ActionOutcome {
        action: action.clone(),
        handled,
        immediate_dispatch,
    })
}

fn monotonic_now() -> Instant {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::time::Instant::now().into_std()
    } else {
        Instant::now()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::clock::{ClockSource, InternalClock, InternalClockConfig};
    use crate::engine::{
        Compositor, FnEffect, ModulationSlot, OverrideSlot, RenderEngineConfig, SolidTestScene,
    };
    use crate::lifx::FramePriority;
    use crate::types::{ClockSnapshot, ClockSourceKind, ClockState, Hsbk, ShowState, ZONE_COUNT};

    struct MockAudioClock {
        bpm: f64,
        anchor: Instant,
    }

    impl ClockSource for MockAudioClock {
        fn kind(&self) -> ClockSourceKind {
            ClockSourceKind::Audio
        }

        fn snapshot(&self, now: Instant) -> ClockSnapshot {
            let beat = now.duration_since(self.anchor).as_secs_f64() * (self.bpm / 60.0);
            ClockState::from_beat(ClockSourceKind::Audio, self.bpm, beat, 4.0, true, 0, now)
        }
    }

    #[test]
    fn continuous_target_clamps_and_scales_safely() {
        let dimmer = ContinuousTarget::MasterBrightness { min: 0.2, max: 0.8 };
        assert_eq!(dimmer.to_action(-1.0), Action::SetMasterBrightness(0.2));
        assert_eq!(dimmer.to_action(f32::NAN), Action::SetMasterBrightness(0.2));
        assert_eq!(dimmer.to_action(2.0), Action::SetMasterBrightness(0.8));
        match dimmer.to_action(0.5) {
            Action::SetMasterBrightness(v) => assert!((v - 0.5).abs() < 1e-6),
            other => panic!("unexpected action: {other:?}"),
        }

        let bpm = ContinuousTarget::Bpm {
            min_bpm: 100.0,
            max_bpm: 150.0,
        };
        assert_eq!(bpm.to_action(0.5), Action::SetBpm(125.0));

        let nudge = ContinuousTarget::NudgePhase {
            min_beats: -0.5,
            max_beats: 0.5,
        };
        assert_eq!(nudge.to_action(0.0), Action::NudgePhase(-0.5));
        assert_eq!(nudge.to_action(0.5), Action::NudgePhase(0.0));
        assert_eq!(nudge.to_action(1.0), Action::NudgePhase(0.5));
    }

    #[test]
    fn apply_action_sync_updates_clock_and_render_core_deterministically() {
        let t0 = Instant::now();
        let mut clock = ClockManager::new(InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0,
                ..InternalClockConfig::default()
            },
            t0,
        ));
        clock.register_source(
            Box::new(MockAudioClock {
                bpm: 138.0,
                anchor: t0,
            }),
            false,
        );

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(SolidTestScene::new(
            "base",
            Hsbk::new(1000, 65535, 40000, 3500),
        )));
        compositor.register_modulation(ModulationSlot::new(Box::new(FnEffect::new(
            "dim_mod",
            |_ctx, zones| {
                for z in zones.iter_mut() {
                    *z = z.scaled_brightness(0.5);
                }
            },
        ))));
        compositor.register_override(OverrideSlot::new(
            10,
            Box::new(FnEffect::new("strobe", |_ctx, zones| {
                *zones = [Hsbk::new(0, 0, 65535, 6500); ZONE_COUNT];
            })),
        ));

        let mut core = RenderCore::new(
            RenderEngineConfig::default(),
            compositor,
            ShowState {
                master_brightness: 1.0,
                ..ShowState::default()
            },
        )
        .expect("core");

        // Activate scene + verify modulation applied.
        apply_action_sync(&mut clock, &mut core, &Action::ActivateScene("base".to_owned()), t0)
            .expect("activate scene");
        let r0 = core.step(clock.snapshot(t0), t0);
        assert_eq!(r0.priority, FramePriority::Override);
        assert_eq!(r0.frame[0].brightness, 20000);

        // Toggle modulation off -> immediate override dispatch & full brightness 40000.
        let t1 = t0 + Duration::from_millis(16);
        let mod_out = apply_action_sync(
            &mut clock,
            &mut core,
            &Action::ToggleModulation("dim_mod".to_owned()),
            t1,
        )
        .expect("toggle mod");
        assert!(mod_out.handled);
        assert!(mod_out.immediate_dispatch);
        let r1 = core.step(clock.snapshot(t1), t1);
        assert_eq!(r1.priority, FramePriority::Override);
        assert_eq!(r1.frame[0].brightness, 40000);

        // TriggerBeat forces beat_crossed=true and FramePriority::Beat.
        let t2 = t1 + Duration::from_millis(16);
        apply_action_sync(&mut clock, &mut core, &Action::TriggerBeat, t2).expect("trigger beat");
        let r2 = core.step(clock.snapshot(t2), t2);
        assert!(r2.beat_crossed);
        assert_eq!(r2.priority, FramePriority::Beat);

        // Switch clock source to Audio -> immediate override dispatch & BPM reflects 138.0.
        let t3 = t2 + Duration::from_millis(16);
        apply_action_sync(
            &mut clock,
            &mut core,
            &Action::SetClockSource(ClockSourceKind::Audio),
            t3,
        )
        .expect("set clock source");
        assert_eq!(core.state().clock.source, ClockSourceKind::Audio);
        assert_eq!(core.state().clock.bpm, 138.0);
        let r3 = core.step(clock.snapshot(t3), t3);
        assert_eq!(r3.priority, FramePriority::Override);

        // Unknown clock source returns Err.
        assert!(
            apply_action_sync(
                &mut clock,
                &mut core,
                &Action::SetClockSource(ClockSourceKind::AbletonLink),
                t3
            )
            .is_err()
        );
    }

    #[test]
    fn manual_music_mode_only_applies_when_music_manual_scene_is_selected() {
        use crate::engine::BlankScene;
        let t0 = Instant::now();
        let mut clock = ClockManager::new(InternalClock::new(InternalClockConfig::default()));
        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(BlankScene::new("Other")));
        compositor.register_scene(Box::new(BlankScene::new(MUSIC_MANUAL_SCENE_ID)));
        let mut core = RenderCore::new(
            RenderEngineConfig::default(),
            compositor,
            ShowState {
                active_scene_id: Some("Other".to_owned()),
                ..ShowState::default()
            },
        )
        .expect("render core");

        // Ignored when "Other" is active.
        let outcome = apply_action_sync(
            &mut clock,
            &mut core,
            &Action::SetManualMusicMode(ManualMusicMode::Chorus),
            t0,
        )
        .expect("set manual music mode");
        assert!(!outcome.handled);
        assert_eq!(core.state().manual_music_mode, ManualMusicMode::Default);

        // Switch to "Music (Manual)" -> now Chorus and Down apply.
        apply_action_sync(
            &mut clock,
            &mut core,
            &Action::ActivateScene(MUSIC_MANUAL_SCENE_ID.to_owned()),
            t0,
        )
        .expect("activate Music (Manual)");
        let outcome = apply_action_sync(
            &mut clock,
            &mut core,
            &Action::SetManualMusicMode(ManualMusicMode::Chorus),
            t0,
        )
        .expect("set manual chorus");
        assert!(outcome.handled);
        assert_eq!(core.state().manual_music_mode, ManualMusicMode::Chorus);

        let outcome = apply_action_sync(
            &mut clock,
            &mut core,
            &Action::SetManualMusicMode(ManualMusicMode::Down),
            t0,
        )
        .expect("set manual down");
        assert!(outcome.handled);
        assert_eq!(core.state().manual_music_mode, ManualMusicMode::Down);
    }
}
