//! Deterministic render loop and user-authored scene/override composition pipeline.
//!
//! Provides:
//! - [`Scene`] and [`Effect`] traits (plus closure adapters [`FnScene`] / [`FnEffect`])
//! - Data-driven serializable [`RuleScene`] / [`RuleEffect`] primitives
//! - Layered [`Compositor`] (`base scene -> beat/signal modulations -> priority overrides -> blackout/dimmer`)
//! - Neutral hardware verification generators ([`BlankScene`], [`SolidTestScene`], [`ZoneIndexTestScene`])
//! - Deterministic [`RenderCore`] and async [`RenderEngine`] wired to [`crate::clock::SharedClock`] and [`crate::lifx::PacerHandle`]

pub mod compositor;
pub mod rules;
pub mod runner;
pub mod scene;

pub use compositor::{Compositor, ModulationSlot, OverrideSlot};
pub use rules::{BlendMode, CurveOp, RuleEffect, RuleScene, RuleSpec, ScalarExpr, SignalSource};
pub use runner::{
    DEFAULT_STROBE_FLASH_MS, DEFAULT_STROBE_KELVIN, DEFAULT_TICK_RATE_HZ, MAX_STROBE_FLASH_MS,
    MIN_STROBE_FLASH_MS, RenderCore, RenderEngine, RenderEngineConfig, RenderEngineHandle,
    RenderTelemetry, RenderTickReport, StrobeSettings,
};
pub use scene::{
    AUDIO_BAND_SPLIT_SCENE_ID, BASIC_WARM_WHITE_SCENE_ID, BandSplitScene, BlankScene,
    DEFAULT_BAND_SPLIT_HUES_DEG, DEFAULT_WARM_WHITE_BRIGHTNESS, Effect, FnEffect, FnScene,
    MUSIC_MANUAL_SCENE_ID, PASSTHROUGH_SCENE_ID, RenderContext, Scene, SceneBrightnessMode,
    SolidTestScene, TRANSITION_SCENE_ID, TransitionScene, TransitionSource,
    TransitionStateHandle, WARM_WHITE_HSBK, WarmGlowScene, ZONE_COORDS, ZoneIndexTestMode,
    ZoneIndexTestScene,
};
