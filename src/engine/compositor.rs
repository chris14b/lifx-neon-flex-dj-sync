//! Layered 60-zone composition pipeline:
//! base scene slot -> beat/signal modulation slots -> priority override slots -> blackout/master dimmer.

use std::collections::BTreeMap;

use crate::engine::scene::{Effect, RenderContext, Scene, SceneBrightnessMode};
use crate::types::{Hsbk, ShowState, ZONE_COUNT, ZoneFrame};

/// Ordered beat/signal modulation slot executed after the base scene layer.
pub struct ModulationSlot {
    /// Unique slot identifier.
    pub id: String,
    /// Whether this modulation slot is currently active in the composition pipeline.
    pub enabled: bool,
    /// Modulator implementation applied to the 60-zone buffer.
    pub effect: Box<dyn Effect>,
}

impl std::fmt::Debug for ModulationSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModulationSlot")
            .field("id", &self.id)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

impl ModulationSlot {
    /// Creates an enabled modulation slot using `effect.id()` as the slot ID.
    #[must_use]
    pub fn new(effect: Box<dyn Effect>) -> Self {
        let id = effect.id().to_owned();
        Self {
            id,
            enabled: true,
            effect,
        }
    }

    /// Sets whether this slot is enabled in builder style.
    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Priority override slot executed when its `id` is present in [`ShowState::active_overrides`].
///
/// Lower `priority` runs earlier; higher `priority` runs later and takes precedence.
pub struct OverrideSlot {
    /// Unique override identifier matching [`ShowState::active_overrides`] entries.
    pub id: String,
    /// Deterministic layering priority (higher values execute later and win over lower values).
    pub priority: i32,
    order: u64,
    /// Override effect implementation applied to the 60-zone buffer.
    pub effect: Box<dyn Effect>,
}

impl std::fmt::Debug for OverrideSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverrideSlot")
            .field("id", &self.id)
            .field("priority", &self.priority)
            .field("order", &self.order)
            .finish_non_exhaustive()
    }
}

impl OverrideSlot {
    /// Creates an override slot with the given `priority` using `effect.id()` as the slot ID.
    #[must_use]
    pub fn new(priority: i32, effect: Box<dyn Effect>) -> Self {
        let id = effect.id().to_owned();
        Self {
            id,
            priority,
            order: 0,
            effect,
        }
    }
}

/// Programmable layered compositor driving the 60-zone [`ZoneFrame`] output.
#[derive(Default)]
pub struct Compositor {
    scenes: BTreeMap<String, Box<dyn Scene>>,
    modulations: Vec<ModulationSlot>,
    overrides: Vec<OverrideSlot>,
    next_override_order: u64,
}

impl std::fmt::Debug for Compositor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compositor")
            .field("scenes", &self.scene_ids())
            .field("modulations", &self.modulation_ids())
            .field("overrides", &self.override_ids())
            .finish()
    }
}

impl Compositor {
    /// Creates an empty [`Compositor`] with no pre-populated scenes or effects.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a base [`Scene`] keyed by `scene.id()`.
    pub fn register_scene(&mut self, scene: Box<dyn Scene>) -> Option<Box<dyn Scene>> {
        self.scenes.insert(scene.id().to_owned(), scene)
    }

    /// Removes a registered [`Scene`] by ID.
    pub fn remove_scene(&mut self, id: &str) -> Option<Box<dyn Scene>> {
        self.scenes.remove(id)
    }

    /// Returns `true` if a scene with `id` is registered.
    #[must_use]
    pub fn has_scene(&self, id: &str) -> bool {
        self.scenes.contains_key(id)
    }

    /// Returns registered scene IDs in deterministic sorted order.
    #[must_use]
    pub fn scene_ids(&self) -> Vec<String> {
        self.scenes.keys().cloned().collect()
    }

    /// Appends (or replaces if `slot.id` already exists) a modulation slot.
    pub fn register_modulation(&mut self, slot: ModulationSlot) {
        if let Some(existing) = self.modulations.iter_mut().find(|s| s.id == slot.id) {
            *existing = slot;
        } else {
            self.modulations.push(slot);
        }
    }

    /// Enables or disables a registered modulation slot. Returns `true` if found.
    pub fn set_modulation_enabled(&mut self, id: &str, enabled: bool) -> bool {
        if let Some(slot) = self.modulations.iter_mut().find(|s| s.id == id) {
            slot.enabled = enabled;
            true
        } else {
            false
        }
    }

    /// Returns whether a modulation slot is enabled, or `None` if not registered.
    #[must_use]
    pub fn is_modulation_enabled(&self, id: &str) -> Option<bool> {
        self.modulations
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.enabled)
    }

    /// Toggles a registered modulation slot's enabled flag, returning the new state if found.
    pub fn toggle_modulation(&mut self, id: &str) -> Option<bool> {
        let slot = self.modulations.iter_mut().find(|s| s.id == id)?;
        slot.enabled = !slot.enabled;
        Some(slot.enabled)
    }

    /// Removes a modulation slot by ID.
    pub fn remove_modulation(&mut self, id: &str) -> Option<ModulationSlot> {
        let pos = self.modulations.iter().position(|s| s.id == id)?;
        Some(self.modulations.remove(pos))
    }

    /// Returns registered modulation slot IDs in execution order.
    #[must_use]
    pub fn modulation_ids(&self) -> Vec<String> {
        self.modulations.iter().map(|s| s.id.clone()).collect()
    }

    /// Registers or replaces a priority override slot, maintaining deterministic `(priority, order)` sorting.
    pub fn register_override(&mut self, mut slot: OverrideSlot) {
        slot.order = self.next_override_order;
        self.next_override_order = self.next_override_order.saturating_add(1);

        if let Some(pos) = self.overrides.iter().position(|s| s.id == slot.id) {
            self.overrides[pos] = slot;
        } else {
            self.overrides.push(slot);
        }
        self.overrides
            .sort_by_key(|entry| (entry.priority, entry.order));
    }

    /// Removes a priority override slot by ID.
    pub fn remove_override(&mut self, id: &str) -> Option<OverrideSlot> {
        let pos = self.overrides.iter().position(|s| s.id == id)?;
        Some(self.overrides.remove(pos))
    }

    /// Returns registered override slot IDs in execution order (ascending priority).
    #[must_use]
    pub fn override_ids(&self) -> Vec<String> {
        self.overrides.iter().map(|s| s.id.clone()).collect()
    }

    /// Resets stateful hooks on all registered scenes, modulations, and overrides.
    pub fn reset_all(&mut self) {
        for scene in self.scenes.values_mut() {
            scene.reset();
        }
        for slot in &mut self.modulations {
            slot.effect.reset();
        }
        for slot in &mut self.overrides {
            slot.effect.reset();
        }
    }

    /// Shifts the hue palette on all registered scenes by `degrees`.
    pub fn rotate_scene_hues(&mut self, degrees: f32) {
        for scene in self.scenes.values_mut() {
            scene.rotate_hue(degrees);
        }
    }

    /// Evaluates the full layered composition pipeline into a 60-zone [`ZoneFrame`]:
    ///
    /// 1. Base scene slot (`state.active_scene_id`, or `[Hsbk::OFF; 60]` if `None`/unknown).
    /// 2. Enabled beat/signal modulation slots in order.
    /// 3. Active priority override slots matching `state.active_overrides`, sorted by `(priority, order)`.
    /// 4. Global blackout and master dimmer (`state.effective_brightness()`).
    pub fn compose(&mut self, state: &ShowState, ctx: &RenderContext<'_>) -> ZoneFrame {
        let (mut zones, brightness_mode) = match state.active_scene_id.as_deref() {
            Some(scene_id) => match self.scenes.get_mut(scene_id) {
                Some(scene) => (scene.render(ctx), scene.brightness_mode()),
                None => ([Hsbk::OFF; ZONE_COUNT], SceneBrightnessMode::Standard),
            },
            None => ([Hsbk::OFF; ZONE_COUNT], SceneBrightnessMode::Standard),
        };

        for slot in &mut self.modulations {
            if slot.enabled {
                slot.effect.apply(ctx, &mut zones);
            }
        }

        if !state.active_overrides.is_empty() {
            for slot in &mut self.overrides {
                if state.active_overrides.contains(&slot.id) {
                    slot.effect.apply(ctx, &mut zones);
                }
            }
        }

        let mut frame = ZoneFrame(zones);
        if state.blackout {
            return ZoneFrame::off();
        }
        let scale = match brightness_mode {
            SceneBrightnessMode::Standard => state.effective_brightness(),
            SceneBrightnessMode::MasterOnly => state.master_brightness.clamp(0.0, 1.0),
            SceneBrightnessMode::Unscaled => 1.0,
        };
        if (scale - 1.0).abs() > f32::EPSILON {
            frame.scale_brightness(scale);
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;
    use crate::engine::scene::{FnEffect, SolidTestScene, ZONE_COORDS};
    use crate::types::{AudioSignals, ClockState, PhraseState};

    fn test_ctx<'a>(
        clock: &'a ClockState,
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
            manual_music_mode: crate::types::ManualMusicMode::Default,
        }
    }

    #[test]
    fn layered_pipeline_executes_scene_modulation_priority_overrides_and_dimmer() {
        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(SolidTestScene::new(
            "base",
            Hsbk::new(1000, 65535, 40000, 3500),
        )));

        // Modulation halves brightness when enabled.
        compositor.register_modulation(ModulationSlot::new(Box::new(FnEffect::new(
            "half_dim",
            |_ctx, zones| {
                for z in zones.iter_mut() {
                    *z = z.scaled_brightness(0.5);
                }
            },
        ))));

        // Low-priority override sets hue=2000, brightness=50000.
        compositor.register_override(OverrideSlot::new(
            10,
            Box::new(FnEffect::new("ovr_low", |_ctx, zones| {
                *zones = [Hsbk::new(2000, 65535, 50000, 3500); ZONE_COUNT];
            })),
        ));

        // High-priority override sets hue=3000, brightness=60000 (must win over ovr_low even if registered second).
        compositor.register_override(OverrideSlot::new(
            100,
            Box::new(FnEffect::new("ovr_high", |_ctx, zones| {
                *zones = [Hsbk::new(3000, 65535, 60000, 4000); ZONE_COUNT];
            })),
        ));

        let clock = ClockState::default();
        let phrase = PhraseState::default();
        let audio = AudioSignals::default();

        // 1. No active scene -> off.
        let mut state = ShowState {
            master_brightness: 1.0,
            ..ShowState::default()
        };
        let frame_none = {
            let ctx = test_ctx(&clock, &phrase, &audio, &state.active_overrides);
            compositor.compose(&state, &ctx)
        };
        assert_eq!(frame_none, ZoneFrame::off());

        // 2. Active base scene + modulation -> 40000 * 0.5 = 20000.
        state.active_scene_id = Some("base".to_owned());
        let frame_mod = {
            let ctx = test_ctx(&clock, &phrase, &audio, &state.active_overrides);
            compositor.compose(&state, &ctx)
        };
        assert_eq!(frame_mod[0].hue, 1000);
        assert_eq!(frame_mod[0].brightness, 20000);

        // 3. Disable modulation -> full 40000.
        assert!(compositor.set_modulation_enabled("half_dim", false));
        let frame_unmod = {
            let ctx = test_ctx(&clock, &phrase, &audio, &state.active_overrides);
            compositor.compose(&state, &ctx)
        };
        assert_eq!(frame_unmod[0].brightness, 40000);

        // 4. Both overrides active -> higher priority (100) wins, scaled by master_brightness=0.5.
        state.set_override("ovr_high", true);
        state.set_override("ovr_low", true);
        state.set_master_brightness(0.5);
        let frame_ovr = {
            let ctx = test_ctx(&clock, &phrase, &audio, &state.active_overrides);
            compositor.compose(&state, &ctx)
        };
        assert_eq!(frame_ovr[0].hue, 3000);
        assert_eq!(frame_ovr[0].brightness, 30000);
        assert_eq!(frame_ovr[0].kelvin, 4000);

        // 5. Blackout forces effective brightness to 0 regardless of active overrides.
        state.blackout = true;
        let frame_blackout = {
            let ctx = test_ctx(&clock, &phrase, &audio, &state.active_overrides);
            compositor.compose(&state, &ctx)
        };
        assert!(frame_blackout.zones().iter().all(|z| z.brightness == 0));
    }

    #[test]
    fn warm_white_and_transition_ignore_phrase_dimmer_but_scale_with_master_and_blackout() {
        use crate::engine::scene::{BASIC_WARM_WHITE_SCENE_ID, WarmGlowScene};

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(
            WarmGlowScene::new(BASIC_WARM_WHITE_SCENE_ID).with_brightness(1.0),
        ));

        let clock = ClockState::default();
        let phrase = PhraseState::default();
        let audio = AudioSignals::default();
        let overrides = BTreeSet::new();
        let ctx = test_ctx(&clock, &phrase, &audio, &overrides);

        // MasterOnly: ignores phrase_brightness (0.25), scales by master_brightness (0.5).
        let state_a = ShowState {
            active_scene_id: Some(BASIC_WARM_WHITE_SCENE_ID.to_owned()),
            master_brightness: 0.5,
            phrase_brightness: 0.25,
            ..ShowState::default()
        };
        let frame_a = compositor.compose(&state_a, &ctx);

        let state_b = ShowState {
            phrase_brightness: 1.0,
            ..state_a.clone()
        };
        let frame_b = compositor.compose(&state_b, &ctx);
        assert_eq!(frame_a, frame_b, "phrase_brightness should not affect MasterOnly scene");

        let mut state_blackout = state_a;
        state_blackout.blackout = true;
        let dark = compositor.compose(&state_blackout, &ctx);
        assert_eq!(dark.zones()[0].brightness, 0);
    }
}
