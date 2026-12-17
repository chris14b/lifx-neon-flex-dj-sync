//! Configuration schema, loading, and persistence.
//!
//! Expanded in T11 with user scene/override schemas and hot-reload.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{LightsError, Result};
use crate::lifx::LIFX_UDP_PORT;
use crate::types::ClockSourceKind;

/// Canonical Rekordbox phrase buckets (trailing numbers like `"Up 1"` / `"Up 2"` normalize to `Up`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PhraseCategory {
    Intro,
    Verse,
    Up,
    Chorus,
    Down,
    Bridge,
    Outro,
    Default,
}

impl PhraseCategory {
    /// All canonical phrase buckets in display order.
    pub const ALL: [Self; 8] = [
        Self::Intro,
        Self::Verse,
        Self::Up,
        Self::Chorus,
        Self::Down,
        Self::Bridge,
        Self::Outro,
        Self::Default,
    ];

    /// Human-readable label for UI display.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Intro => "Intro",
            Self::Verse => "Verse",
            Self::Up => "Up",
            Self::Chorus => "Chorus",
            Self::Down => "Down",
            Self::Bridge => "Bridge",
            Self::Outro => "Outro",
            Self::Default => "Default",
        }
    }

    /// Normalizes a raw `rkbx_link` phrase label (e.g. `"Up 1"`, `"Chorus 2"`) into a canonical bucket.
    #[must_use]
    pub fn from_label(label: Option<&str>) -> Self {
        let Some(raw) = label else {
            return Self::Default;
        };
        let normalized = raw.trim().to_ascii_lowercase();
        let base = normalized.trim_end_matches(|c: char| c.is_ascii_digit() || c == ' ' || c == '_' || c == '-');
        match base {
            "intro" => Self::Intro,
            "verse" => Self::Verse,
            "up" => Self::Up,
            "chorus" => Self::Chorus,
            "down" => Self::Down,
            "bridge" => Self::Bridge,
            "outro" => Self::Outro,
            _ => Self::Default,
        }
    }
}

/// Per-phrase band-smoothing release defaults (ms), persisted in `AppConfig`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhraseReleaseConfig {
    /// When `true`, active `rkbx_link` phrase labels automatically drive `band_smoothing.release_ms`.
    pub auto_enabled: bool,
    pub intro_ms: f32,
    pub verse_ms: f32,
    pub up_ms: f32,
    pub chorus_ms: f32,
    pub down_ms: f32,
    pub bridge_ms: f32,
    pub outro_ms: f32,
    pub default_ms: f32,
}

impl Default for PhraseReleaseConfig {
    fn default() -> Self {
        Self {
            auto_enabled: true,
            intro_ms: 500.0,
            verse_ms: 350.0,
            up_ms: 220.0,
            chorus_ms: 140.0,
            down_ms: 650.0,
            bridge_ms: 450.0,
            outro_ms: 600.0,
            default_ms: 420.0,
        }
    }
}

impl PhraseReleaseConfig {
    /// Returns the configured release time (ms) for `category`.
    #[must_use]
    pub const fn get(&self, category: PhraseCategory) -> f32 {
        match category {
            PhraseCategory::Intro => self.intro_ms,
            PhraseCategory::Verse => self.verse_ms,
            PhraseCategory::Up => self.up_ms,
            PhraseCategory::Chorus => self.chorus_ms,
            PhraseCategory::Down => self.down_ms,
            PhraseCategory::Bridge => self.bridge_ms,
            PhraseCategory::Outro => self.outro_ms,
            PhraseCategory::Default => self.default_ms,
        }
    }

    /// Returns a mutable reference to the configured release time (ms) for `category`.
    pub fn get_mut(&mut self, category: PhraseCategory) -> &mut f32 {
        match category {
            PhraseCategory::Intro => &mut self.intro_ms,
            PhraseCategory::Verse => &mut self.verse_ms,
            PhraseCategory::Up => &mut self.up_ms,
            PhraseCategory::Chorus => &mut self.chorus_ms,
            PhraseCategory::Down => &mut self.down_ms,
            PhraseCategory::Bridge => &mut self.bridge_ms,
            PhraseCategory::Outro => &mut self.outro_ms,
            PhraseCategory::Default => &mut self.default_ms,
        }
    }

    /// Resolves `(PhraseCategory, effective_release_ms)` for a raw phrase label and live `scale`.
    #[must_use]
    pub fn resolve(&self, label: Option<&str>, scale: f32) -> (PhraseCategory, f32) {
        let category = PhraseCategory::from_label(label);
        let scaled = (self.get(category) * scale).clamp(20.0, 2000.0);
        (category, scaled)
    }
}

/// Per-phrase brightness multipliers `[0.0, 1.0]` plus strobe brightness, persisted in `AppConfig`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhraseBrightnessConfig {
    /// When `true`, active `rkbx_link` phrase labels automatically drive `ShowState::phrase_brightness`.
    pub auto_enabled: bool,
    pub intro: f32,
    pub verse: f32,
    pub up: f32,
    pub chorus: f32,
    pub down: f32,
    pub bridge: f32,
    pub outro: f32,
    pub default: f32,
    /// Brightness multiplier `[0.0, 1.0]` applied during strobe flashes.
    pub strobe: f32,
}

impl Default for PhraseBrightnessConfig {
    fn default() -> Self {
        Self {
            auto_enabled: true,
            intro: 0.25,
            verse: 0.35,
            up: 0.50,
            chorus: 0.75,
            down: 0.25,
            bridge: 0.35,
            outro: 0.25,
            default: 0.35,
            strobe: 0.60,
        }
    }
}

impl PhraseBrightnessConfig {
    /// Returns the configured brightness `[0.0, 1.0]` for `category`.
    #[must_use]
    pub const fn get(&self, category: PhraseCategory) -> f32 {
        match category {
            PhraseCategory::Intro => self.intro,
            PhraseCategory::Verse => self.verse,
            PhraseCategory::Up => self.up,
            PhraseCategory::Chorus => self.chorus,
            PhraseCategory::Down => self.down,
            PhraseCategory::Bridge => self.bridge,
            PhraseCategory::Outro => self.outro,
            PhraseCategory::Default => self.default,
        }
    }

    /// Returns a mutable reference to the configured brightness `[0.0, 1.0]` for `category`.
    pub fn get_mut(&mut self, category: PhraseCategory) -> &mut f32 {
        match category {
            PhraseCategory::Intro => &mut self.intro,
            PhraseCategory::Verse => &mut self.verse,
            PhraseCategory::Up => &mut self.up,
            PhraseCategory::Chorus => &mut self.chorus,
            PhraseCategory::Down => &mut self.down,
            PhraseCategory::Bridge => &mut self.bridge,
            PhraseCategory::Outro => &mut self.outro,
            PhraseCategory::Default => &mut self.default,
        }
    }

    /// Resolves `(PhraseCategory, clamped_brightness)` for a raw phrase label.
    #[must_use]
    pub fn resolve(&self, label: Option<&str>) -> (PhraseCategory, f32) {
        let category = PhraseCategory::from_label(label);
        (category, self.get(category).clamp(0.0, 1.0))
    }
}

/// Root application configuration persisted as TOML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Cached target LIFX device IP address (optional; auto-discovered if unset).
    pub device_ip: Option<String>,
    /// LIFX LAN UDP port (default `56700`).
    pub lifx_port: u16,
    /// Maximum UDP frame rate sent to the LIFX device (Hz).
    pub max_fps: u16,
    /// Preferred initial clock source.
    pub clock_source: ClockSourceKind,
    /// Local UDP port for `rkbx_link` OSC messages.
    pub osc_port: u16,
    /// When `true`, incoming `/master/beat/trigger/1` OSC pulses also dispatch `Action::TriggerBeat`.
    pub osc_forward_beat_triggers: bool,
    /// Preferred CoreMIDI input port name (defaults to auto-detecting Pioneer DDJ-400).
    pub midi_port: Option<String>,
    /// Per-phrase band-smoothing release defaults (ms).
    pub phrase_release: PhraseReleaseConfig,
    /// Per-phrase and strobe brightness multipliers `[0.0, 1.0]`.
    pub phrase_brightness: PhraseBrightnessConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_ip: None,
            lifx_port: LIFX_UDP_PORT,
            max_fps: 25,
            clock_source: ClockSourceKind::AbletonLink,
            osc_port: 9000,
            osc_forward_beat_triggers: false,
            midi_port: None,
            phrase_release: PhraseReleaseConfig::default(),
            phrase_brightness: PhraseBrightnessConfig::default(),
        }
    }
}

impl AppConfig {
    /// Parses configuration from a TOML string.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        toml::from_str(raw).map_err(|err| LightsError::Config(err.to_string()))
    }

    /// Serializes configuration to a pretty TOML string.
    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|err| LightsError::Config(err.to_string()))
    }

    /// Loads configuration from `path`, returning defaults if the file does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => Self::from_toml_str(&contents),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(LightsError::Io(err)),
        }
    }

    /// Saves configuration to `path` as pretty TOML, creating parent directories if needed.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let raw = self.to_toml_string()?;
        std::fs::write(path, raw)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_toml_roundtrip() {
        let cfg = AppConfig {
            device_ip: Some("192.168.1.50".to_owned()),
            lifx_port: 56700,
            max_fps: 30,
            clock_source: ClockSourceKind::Internal,
            osc_port: 9001,
            osc_forward_beat_triggers: true,
            midi_port: Some("Pioneer DDJ-400".to_owned()),
            phrase_release: PhraseReleaseConfig {
                up_ms: 175.0,
                ..PhraseReleaseConfig::default()
            },
            phrase_brightness: PhraseBrightnessConfig {
                chorus: 0.85,
                strobe: 0.70,
                ..PhraseBrightnessConfig::default()
            },
        };

        let serialized = cfg.to_toml_string().expect("serialize config");
        let parsed = AppConfig::from_toml_str(&serialized).expect("deserialize config");
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn phrase_category_normalizes_numbered_and_mixed_case_labels() {
        assert_eq!(PhraseCategory::from_label(Some("Up 1")), PhraseCategory::Up);
        assert_eq!(PhraseCategory::from_label(Some("up 2")), PhraseCategory::Up);
        assert_eq!(PhraseCategory::from_label(Some("  CHORUS 3 ")), PhraseCategory::Chorus);
        assert_eq!(PhraseCategory::from_label(Some("Down_1")), PhraseCategory::Down);
        assert_eq!(PhraseCategory::from_label(Some("Intro")), PhraseCategory::Intro);
        assert_eq!(PhraseCategory::from_label(Some("Outro 2")), PhraseCategory::Outro);
        assert_eq!(PhraseCategory::from_label(Some("Verse 4")), PhraseCategory::Verse);
        assert_eq!(PhraseCategory::from_label(Some("Bridge")), PhraseCategory::Bridge);
        assert_eq!(PhraseCategory::from_label(Some("Custom")), PhraseCategory::Default);
        assert_eq!(PhraseCategory::from_label(None), PhraseCategory::Default);
    }

    #[test]
    fn phrase_release_resolve_scales_and_clamps() {
        let cfg = PhraseReleaseConfig {
            up_ms: 200.0,
            chorus_ms: 40.0,
            down_ms: 1500.0,
            ..PhraseReleaseConfig::default()
        };
        assert_eq!(cfg.resolve(Some("Up 2"), 1.5), (PhraseCategory::Up, 300.0));
        assert_eq!(cfg.resolve(Some("Chorus 1"), 0.25), (PhraseCategory::Chorus, 20.0));
        assert_eq!(cfg.resolve(Some("Down 1"), 2.0), (PhraseCategory::Down, 2000.0));
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let parsed = AppConfig::from_toml_str("max_fps = 20\n").expect("parse partial config");
        assert_eq!(parsed.max_fps, 20);
        assert_eq!(parsed.lifx_port, LIFX_UDP_PORT);
        assert_eq!(parsed.clock_source, ClockSourceKind::AbletonLink);
    }
}
