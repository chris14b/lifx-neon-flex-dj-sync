//! Data-driven, serializable rule primitives for user-authored scenes and effects.
//!
//! All primitives evaluate pure signals (`ClockSnapshot`, `AudioSignals`, `PhraseState`,
//! normalized zone coordinates) without prescribing any visual aesthetics or preset themes.

use std::f32::consts::TAU;

use serde::{Deserialize, Serialize};

use crate::engine::scene::{Effect, RenderContext, Scene};
use crate::types::{Hsbk, ZONE_COUNT};

/// Scalar input signal sampled per zone or per tick from [`RenderContext`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum SignalSource {
    /// Constant scalar value.
    Constant(f32),
    /// Normalized zone coordinate in `[0.0, 1.0]`.
    ZoneCoord,
    /// Current beat phase in `[0.0, 1.0)`.
    BeatPhase,
    /// Current bar/quantum phase in `[0.0, 1.0)`.
    BarPhase,
    /// Continuous beat counter wrapped to `[0.0, 1.0)` after dividing by `period_beats`.
    BeatCycle(f64),
    /// Normalized energy `[0.0, 1.0]` of audio frequency band `index` (`0.0` if missing).
    AudioBand(usize),
    /// Normalized overall audio peak level `[0.0, 1.0]`.
    AudioPeak,
    /// `1.0` when audio onset is flagged, otherwise `0.0`.
    AudioOnset,
    /// `1.0` when the named override slot is active, otherwise `0.0`.
    OverrideActive(String),
}

impl Default for SignalSource {
    fn default() -> Self {
        Self::Constant(0.0)
    }
}

impl SignalSource {
    /// Samples the raw scalar value for `zone_coord` in `[0.0, 1.0]`.
    #[must_use]
    pub fn sample(&self, ctx: &RenderContext<'_>, zone_coord: f32) -> f32 {
        match self {
            Self::Constant(v) => sanitize_f32(*v, 0.0),
            Self::ZoneCoord => sanitize_f32(zone_coord, 0.0),
            Self::BeatPhase => sanitize_f32(ctx.clock.beat_phase as f32, 0.0),
            Self::BarPhase => sanitize_f32(ctx.clock.bar_phase() as f32, 0.0),
            Self::BeatCycle(period_beats) => {
                if period_beats.is_finite() && *period_beats > 0.0 && ctx.clock.beat.is_finite() {
                    (ctx.clock.beat / period_beats).rem_euclid(1.0) as f32
                } else {
                    0.0
                }
            }
            Self::AudioBand(idx) => ctx
                .audio
                .band_energies
                .get(*idx)
                .copied()
                .map_or(0.0, |v| sanitize_f32(v, 0.0)),
            Self::AudioPeak => sanitize_f32(ctx.audio.peak_level, 0.0),
            Self::AudioOnset => {
                if ctx.audio.onset {
                    1.0
                } else {
                    0.0
                }
            }
            Self::OverrideActive(id) => {
                if ctx.is_override_active(id) {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

/// Pure mathematical shaping operator applied sequentially in a [`ScalarExpr`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CurveOp {
    /// Passes the input value through unchanged.
    Identity,
    /// Computes `x * scale + offset`.
    ScaleOffset { scale: f32, offset: f32 },
    /// Clamps the value to `[min, max]`.
    Clamp { min: f32, max: f32 },
    /// Computes `1.0 - x`.
    Invert,
    /// Raises clamped `x.max(0.0)` to `exponent`.
    Power { exponent: f32 },
    /// Periodic triangle wave `[0.0, 1.0]` over input phase `x` (`0.0 -> 0.0`, `0.5 -> 1.0`, `1.0 -> 0.0`).
    Triangle,
    /// Periodic unipolar sine wave `[0.0, 1.0]`: `0.5 + 0.5 * sin(TAU * (x * cycles + phase))`.
    Sine { cycles: f32, phase: f32 },
    /// Rectangular pulse returning `high` when `x.rem_euclid(1.0) < duty`, else `low`.
    Pulse { duty: f32, low: f32, high: f32 },
    /// Threshold comparator returning `above` when `x >= threshold`, else `below`.
    Step { threshold: f32, below: f32, above: f32 },
}

impl CurveOp {
    /// Applies this shaping operator to scalar `x`.
    #[must_use]
    pub fn apply(&self, x: f32) -> f32 {
        let x = sanitize_f32(x, 0.0);
        let out = match self {
            Self::Identity => x,
            Self::ScaleOffset { scale, offset } => {
                x * sanitize_f32(*scale, 1.0) + sanitize_f32(*offset, 0.0)
            }
            Self::Clamp { min, max } => {
                let lo = sanitize_f32(*min, 0.0);
                let hi = sanitize_f32(*max, 1.0).max(lo);
                x.clamp(lo, hi)
            }
            Self::Invert => 1.0 - x,
            Self::Power { exponent } => x.max(0.0).powf(sanitize_f32(*exponent, 1.0)),
            Self::Triangle => {
                let phase = x.rem_euclid(1.0);
                1.0 - (2.0 * phase - 1.0).abs()
            }
            Self::Sine { cycles, phase } => {
                let angle = TAU * (x * sanitize_f32(*cycles, 1.0) + sanitize_f32(*phase, 0.0));
                0.5 + 0.5 * angle.sin()
            }
            Self::Pulse { duty, low, high } => {
                let phase = x.rem_euclid(1.0);
                let duty = sanitize_f32(*duty, 0.5).clamp(0.0, 1.0);
                if phase < duty {
                    sanitize_f32(*high, 1.0)
                } else {
                    sanitize_f32(*low, 0.0)
                }
            }
            Self::Step {
                threshold,
                below,
                above,
            } => {
                if x >= sanitize_f32(*threshold, 0.5) {
                    sanitize_f32(*above, 1.0)
                } else {
                    sanitize_f32(*below, 0.0)
                }
            }
        };
        sanitize_f32(out, 0.0)
    }
}

/// Composable scalar expression mapping a [`SignalSource`] through a chain of [`CurveOp`]s.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScalarExpr {
    /// Input signal source.
    pub source: SignalSource,
    /// Ordered shaping operations applied to the sampled signal.
    pub ops: Vec<CurveOp>,
}

impl ScalarExpr {
    /// Creates a constant expression.
    #[must_use]
    pub fn constant(value: f32) -> Self {
        Self {
            source: SignalSource::Constant(value),
            ops: Vec::new(),
        }
    }

    /// Creates a direct pass-through expression for `source`.
    #[must_use]
    pub fn from_source(source: SignalSource) -> Self {
        Self {
            source,
            ops: Vec::new(),
        }
    }

    /// Appends a shaping operator in builder style.
    #[must_use]
    pub fn with_op(mut self, op: CurveOp) -> Self {
        self.ops.push(op);
        self
    }

    /// Evaluates the expression at `zone_coord`.
    #[must_use]
    pub fn eval(&self, ctx: &RenderContext<'_>, zone_coord: f32) -> f32 {
        let mut value = self.source.sample(ctx, zone_coord);
        for op in &self.ops {
            value = op.apply(value);
        }
        value
    }
}

/// Composition blend mode for [`RuleEffect`] when modifying an existing 60-zone buffer.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum BlendMode {
    /// Replaces existing zone colors with the evaluated rule color.
    #[default]
    Replace,
    /// Multiplies existing zone brightness by the rule's evaluated `brightness` `[0.0, 1.0]`.
    MultiplyBrightness,
    /// Adds the rule's evaluated `brightness` to existing zone brightness (saturating at `65535`).
    AddBrightness,
    /// Keeps existing zone hue/saturation/kelvin unless rule brightness is higher (LTP/HTP style max brightness).
    MaxBrightness,
    /// Linearly interpolates each channel from existing zone color toward rule color by `factor` in `[0.0, 1.0]`.
    Mix { factor: f32 },
}

/// User-authored data-driven rule describing per-zone HSBK output and blending.
///
/// Defaults evaluate to off (`brightness = 0.0`, `saturation = 0.0`, `hue_deg = 0.0`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleSpec {
    /// Hue expression in degrees (wrapped to `[0, 360)`).
    pub hue_deg: ScalarExpr,
    /// Normalized saturation expression (clamped to `[0.0, 1.0]`).
    pub saturation: ScalarExpr,
    /// Normalized brightness expression (clamped to `[0.0, 1.0]`).
    pub brightness: ScalarExpr,
    /// Color temperature in Kelvin.
    pub kelvin: u16,
    /// Blend mode used when applied as an [`Effect`] (ignored by [`RuleScene`], which writes base output).
    pub blend: BlendMode,
}

impl Default for RuleSpec {
    fn default() -> Self {
        Self {
            hue_deg: ScalarExpr::constant(0.0),
            saturation: ScalarExpr::constant(0.0),
            brightness: ScalarExpr::constant(0.0),
            kelvin: Hsbk::DEFAULT_KELVIN,
            blend: BlendMode::Replace,
        }
    }
}

impl RuleSpec {
    /// Evaluates the [`Hsbk`] color for a single normalized `zone_coord`.
    #[must_use]
    pub fn eval_zone(&self, ctx: &RenderContext<'_>, zone_coord: f32) -> Hsbk {
        let hue = self.hue_deg.eval(ctx, zone_coord);
        let sat = self.saturation.eval(ctx, zone_coord);
        let bri = self.brightness.eval(ctx, zone_coord);
        Hsbk::from_normalized(hue, sat, bri, self.kelvin)
    }
}

/// Data-driven [`Scene`] backed by a user-supplied [`RuleSpec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleScene {
    id: String,
    pub spec: RuleSpec,
}

impl RuleScene {
    /// Creates a data-driven scene with the given `id` and [`RuleSpec`].
    #[must_use]
    pub fn new(id: impl Into<String>, spec: RuleSpec) -> Self {
        Self {
            id: id.into(),
            spec,
        }
    }
}

impl Scene for RuleScene {
    fn id(&self) -> &str {
        &self.id
    }

    fn render(&mut self, ctx: &RenderContext<'_>) -> [Hsbk; ZONE_COUNT] {
        let mut zones = [Hsbk::OFF; ZONE_COUNT];
        for (idx, zone) in zones.iter_mut().enumerate() {
            *zone = self.spec.eval_zone(ctx, ctx.zones[idx]);
        }
        zones
    }
}

/// Data-driven [`Effect`] (modulator or override) backed by a user-supplied [`RuleSpec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleEffect {
    id: String,
    pub spec: RuleSpec,
}

impl RuleEffect {
    /// Creates a data-driven effect with the given `id` and [`RuleSpec`].
    #[must_use]
    pub fn new(id: impl Into<String>, spec: RuleSpec) -> Self {
        Self {
            id: id.into(),
            spec,
        }
    }
}

impl Effect for RuleEffect {
    fn id(&self) -> &str {
        &self.id
    }

    fn apply(&mut self, ctx: &RenderContext<'_>, zones: &mut [Hsbk; ZONE_COUNT]) {
        for (idx, zone) in zones.iter_mut().enumerate() {
            let coord = ctx.zones[idx];
            match self.spec.blend {
                BlendMode::Replace => {
                    *zone = self.spec.eval_zone(ctx, coord);
                }
                BlendMode::MultiplyBrightness => {
                    let factor = self.spec.brightness.eval(ctx, coord).clamp(0.0, 1.0);
                    *zone = zone.scaled_brightness(factor);
                }
                BlendMode::AddBrightness => {
                    let add_norm = self.spec.brightness.eval(ctx, coord).clamp(0.0, 1.0);
                    let add_u16 = (add_norm * f32::from(u16::MAX)).round() as u16;
                    zone.brightness = zone.brightness.saturating_add(add_u16);
                }
                BlendMode::MaxBrightness => {
                    let candidate = self.spec.eval_zone(ctx, coord);
                    if candidate.brightness > zone.brightness {
                        *zone = candidate;
                    }
                }
                BlendMode::Mix { factor } => {
                    let target = self.spec.eval_zone(ctx, coord);
                    *zone = lerp_hsbk(*zone, target, sanitize_f32(factor, 0.0).clamp(0.0, 1.0));
                }
            }
        }
    }
}

fn lerp_hsbk(a: Hsbk, b: Hsbk, t: f32) -> Hsbk {
    let inv = 1.0 - t;
    let lerp_u16 = |x: u16, y: u16| -> u16 {
        (f32::from(x) * inv + f32::from(y) * t)
            .round()
            .clamp(0.0, f32::from(u16::MAX)) as u16
    };

    // Shortest-arc hue interpolation on the 16-bit circle.
    let diff = b.hue.wrapping_sub(a.hue) as i16;
    let hue = (f32::from(a.hue) + f32::from(diff) * t)
        .round()
        .rem_euclid(65536.0) as u16;

    Hsbk {
        hue,
        saturation: lerp_u16(a.saturation, b.saturation),
        brightness: lerp_u16(a.brightness, b.brightness),
        kelvin: lerp_u16(a.kelvin, b.kelvin),
    }
}

#[inline]
fn sanitize_f32(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;
    use crate::engine::scene::ZONE_COORDS;
    use crate::types::{AudioSignals, ClockState, PhraseState};

    fn make_ctx<'a>(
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
    fn rule_spec_toml_roundtrip_and_evaluation() {
        let spec = RuleSpec {
            hue_deg: ScalarExpr::from_source(SignalSource::ZoneCoord)
                .with_op(CurveOp::ScaleOffset {
                    scale: 180.0,
                    offset: 0.0,
                }),
            saturation: ScalarExpr::constant(1.0),
            brightness: ScalarExpr::from_source(SignalSource::BeatPhase)
                .with_op(CurveOp::Invert),
            kelvin: 4500,
            blend: BlendMode::Replace,
        };

        let encoded = toml::to_string(&spec).expect("serialize RuleSpec");
        let decoded: RuleSpec = toml::from_str(&encoded).expect("deserialize RuleSpec");
        assert_eq!(decoded, spec);

        let clock = ClockState {
            beat_phase: 0.25,
            ..ClockState::default()
        };
        let phrase = PhraseState::default();
        let audio = AudioSignals::default();
        let overrides = BTreeSet::new();
        let ctx = make_ctx(&clock, &phrase, &audio, &overrides);

        let mut scene = RuleScene::new("user_rule", decoded);
        let out = scene.render(&ctx);
        assert_eq!(out[0].hue, 0);
        // Zone 59 has coord 1.0 -> hue_deg = 180 -> half of 65535 = 32768
        assert_eq!(out[59].hue, 32768);
        // BeatPhase 0.25 inverted = 0.75 brightness
        let expected_bri = (0.75 * f32::from(u16::MAX)).round() as u16;
        assert_eq!(out[0].brightness, expected_bri);
        assert_eq!(out[0].kelvin, 4500);
    }

    #[test]
    fn rule_effect_multiply_and_override_active_signal() {
        let mut overrides = BTreeSet::new();
        overrides.insert("gate".to_owned());

        let clock = ClockState::default();
        let phrase = PhraseState::default();
        let audio = AudioSignals {
            band_energies: vec![0.5],
            onset: true,
            peak_level: 0.8,
        };

        let mut effect = RuleEffect::new(
            "audio_gate",
            RuleSpec {
                brightness: ScalarExpr::from_source(SignalSource::AudioBand(0)),
                blend: BlendMode::MultiplyBrightness,
                ..RuleSpec::default()
            },
        );

        let ctx = make_ctx(&clock, &phrase, &audio, &overrides);
        let mut buf = [Hsbk::new(10_000, 65_535, 40_000, 3500); ZONE_COUNT];
        effect.apply(&ctx, &mut buf);
        assert!(buf.iter().all(|z| z.brightness == 20_000));

        let active_expr = ScalarExpr::from_source(SignalSource::OverrideActive("gate".to_owned()));
        assert_eq!(active_expr.eval(&ctx, 0.0), 1.0);
    }

    #[test]
    fn curve_ops_and_blend_modes_behave_deterministically() {
        let clock = ClockState {
            beat: 1.5,
            beat_phase: 0.5,
            quantum: 4.0,
            quantum_phase: 1.5,
            ..ClockState::default()
        };
        let phrase = PhraseState::default();
        let audio = AudioSignals {
            band_energies: vec![0.25],
            onset: true,
            peak_level: 0.9,
        };
        let overrides = BTreeSet::new();
        let ctx = make_ctx(&clock, &phrase, &audio, &overrides);

        assert!((SignalSource::BarPhase.sample(&ctx, 0.0) - 0.375).abs() < 1e-6);
        assert!((SignalSource::BeatCycle(2.0).sample(&ctx, 0.0) - 0.75).abs() < 1e-6);
        assert_eq!(SignalSource::AudioPeak.sample(&ctx, 0.0), 0.9);
        assert_eq!(SignalSource::AudioOnset.sample(&ctx, 0.0), 1.0);

        assert!((CurveOp::Triangle.apply(0.5) - 1.0).abs() < 1e-6);
        assert!((CurveOp::Triangle.apply(0.25) - 0.5).abs() < 1e-6);
        assert_eq!(
            CurveOp::Pulse {
                duty: 0.25,
                low: 0.1,
                high: 0.9
            }
            .apply(0.2),
            0.9
        );
        assert_eq!(
            CurveOp::Pulse {
                duty: 0.25,
                low: 0.1,
                high: 0.9
            }
            .apply(0.3),
            0.1
        );
        assert_eq!(
            CurveOp::Step {
                threshold: 0.5,
                below: 0.0,
                above: 1.0
            }
            .apply(0.5),
            1.0
        );

        let mut add = RuleEffect::new(
            "add",
            RuleSpec {
                brightness: ScalarExpr::constant(0.25),
                blend: BlendMode::AddBrightness,
                ..RuleSpec::default()
            },
        );
        let mut buf = [Hsbk::new(1000, 65535, 10000, 3500); ZONE_COUNT];
        add.apply(&ctx, &mut buf);
        let expected_add = 10000 + (0.25 * f32::from(u16::MAX)).round() as u16;
        assert_eq!(buf[0].brightness, expected_add);

        let mut mix = RuleEffect::new(
            "mix",
            RuleSpec {
                hue_deg: ScalarExpr::constant(0.0),
                saturation: ScalarExpr::constant(0.0),
                brightness: ScalarExpr::constant(1.0),
                kelvin: 4500,
                blend: BlendMode::Mix { factor: 0.5 },
            },
        );
        let mut mix_buf = [Hsbk::new(0, 0, 0, 3500); ZONE_COUNT];
        mix.apply(&ctx, &mut mix_buf);
        assert_eq!(mix_buf[0].brightness, 32768);
        assert_eq!(mix_buf[0].kelvin, 4000);
    }
}
