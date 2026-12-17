//! Native `eframe`/`egui` live-performance desktop UI.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, RichText, Sense, Stroke, Vec2};

use crate::audio::{AgcMode, AudioCaptureStatus, AudioHandle, FrequencyBand};
use crate::config::{
    AppConfig, PhraseBrightnessConfig, PhraseCategory, PhraseReleaseConfig,
};
use crate::engine::{
    AUDIO_BAND_SPLIT_SCENE_ID, BASIC_WARM_WHITE_SCENE_ID, BandSplitScene,
    DEFAULT_BAND_SPLIT_HUES_DEG, DEFAULT_WARM_WHITE_BRIGHTNESS, FnEffect, MAX_STROBE_FLASH_MS,
    MIN_STROBE_FLASH_MS, MUSIC_MANUAL_SCENE_ID, OverrideSlot, PASSTHROUGH_SCENE_ID,
    RenderEngineHandle, SolidTestScene, TRANSITION_SCENE_ID, TransitionStateHandle, WarmGlowScene,
};
use crate::input::{
    ActionRouter, ContinuousTarget, KeyBinding, KeyChord, KeyCode, MidiConnectionStatus,
    MidiHandle, MidiLearnTarget, MidiMap, OscReceiverHandle,
};
use crate::lifx::PacerHandle;
use crate::types::{
    Action, ClockSourceKind, Hsbk, ManualMusicMode, ShowState, StrobeDivision,
    StrobeTransportMode, ZONE_COUNT,
};
use crate::ui::color::{hsbk_to_color32, zone_frame_to_colors};
use crate::ui::controller::{ConnectionState, DeviceController};
use crate::ui::keys::dispatch_egui_keyboard;

/// Trigger behavior for a configurable UI performance pad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadMode {
    /// Press-and-hold momentary override slot (`active: true` while pointer is down, `false` on release).
    MomentaryOverride { override_id: String },
    /// Latched toggle override slot.
    ToggleOverride { override_id: String },
    /// One-shot discrete action fired on click.
    TriggerAction(PadActionKind),
}

/// Discrete built-in pad action types configurable from the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadActionKind {
    ToggleBlackout,
    TapTempo,
    ResyncPhase,
    TriggerBeat,
    ClearScene,
}

impl PadActionKind {
    fn to_action(&self) -> Action {
        match self {
            Self::ToggleBlackout => Action::ToggleBlackout,
            Self::TapTempo => Action::TapTempo,
            Self::ResyncPhase => Action::ResyncPhase,
            Self::TriggerBeat => Action::TriggerBeat,
            Self::ClearScene => Action::ClearScene,
        }
    }
}

/// Configurable UI trigger pad definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerPad {
    pub label: String,
    pub mode: PadMode,
    pub shortcut_hint: Option<String>,
}

impl TriggerPad {
    /// Creates a momentary press-and-hold override pad.
    #[must_use]
    pub fn momentary_override(
        label: impl Into<String>,
        override_id: impl Into<String>,
        shortcut_hint: Option<&str>,
    ) -> Self {
        Self {
            label: label.into(),
            mode: PadMode::MomentaryOverride {
                override_id: override_id.into(),
            },
            shortcut_hint: shortcut_hint.map(str::to_owned),
        }
    }

    /// Creates a latched toggle override pad.
    #[must_use]
    pub fn toggle_override(
        label: impl Into<String>,
        override_id: impl Into<String>,
        shortcut_hint: Option<&str>,
    ) -> Self {
        Self {
            label: label.into(),
            mode: PadMode::ToggleOverride {
                override_id: override_id.into(),
            },
            shortcut_hint: shortcut_hint.map(str::to_owned),
        }
    }

    /// Creates a one-shot action trigger pad.
    #[must_use]
    pub fn action(
        label: impl Into<String>,
        kind: PadActionKind,
        shortcut_hint: Option<&str>,
    ) -> Self {
        Self {
            label: label.into(),
            mode: PadMode::TriggerAction(kind),
            shortcut_hint: shortcut_hint.map(str::to_owned),
        }
    }
}

/// Neutral default pads wired to built-in neutral test overrides & controls.
#[must_use]
pub fn default_trigger_pads() -> Vec<TriggerPad> {
    vec![
        TriggerPad::momentary_override("White Flash (Hold)", "white_flash", None),
        TriggerPad::toggle_override("White Flash (Latch)", "white_flash", None),
        TriggerPad::action("Tap Tempo", PadActionKind::TapTempo, Some("T")),
        TriggerPad::action("Beat Pulse", PadActionKind::TriggerBeat, Some("Enter")),
    ]
}

/// Neutral default keyboard bindings wired into [`ActionRouter`].
pub fn install_default_keymap(router: &ActionRouter) {
    router.bind_key(
        KeyCode::Space,
        KeyBinding::momentary(Action::SetSceneDark(true), Action::SetSceneDark(false)),
    );
    router.bind_key(KeyCode::B, KeyBinding::trigger(Action::ToggleBlackout));
    router.bind_key(KeyCode::T, KeyBinding::trigger(Action::TapTempo));
    router.bind_key(KeyCode::Enter, KeyBinding::trigger(Action::TriggerBeat));
    router.bind_key(KeyCode::R, KeyBinding::trigger(Action::ResyncPhase));
    router.bind_key(
        KeyCode::ArrowLeft,
        KeyBinding::trigger_repeatable(Action::NudgePhase(-0.05)),
    );
    router.bind_key(
        KeyCode::ArrowRight,
        KeyBinding::trigger_repeatable(Action::NudgePhase(0.05)),
    );
    router.bind_key(
        KeyCode::ArrowUp,
        KeyBinding::trigger_repeatable(Action::AdjustMasterBrightness(0.05)),
    );
    router.bind_key(
        KeyCode::ArrowDown,
        KeyBinding::trigger_repeatable(Action::AdjustMasterBrightness(-0.05)),
    );
    router.bind_key(KeyCode::Num0, KeyBinding::trigger(Action::ClearScene));
    router.bind_key(KeyCode::F, KeyBinding::trigger(Action::TriggerStrobeFlash));
    router.bind_key(
        KeyCode::F1,
        KeyBinding::momentary(
            Action::SetStrobe(Some(StrobeDivision::HalfBeat)),
            Action::SetStrobe(None),
        ),
    );
    router.bind_key(
        KeyCode::F2,
        KeyBinding::momentary(
            Action::SetStrobe(Some(StrobeDivision::ThirdBeat)),
            Action::SetStrobe(None),
        ),
    );
    router.bind_key(
        KeyCode::F3,
        KeyBinding::momentary(
            Action::SetStrobe(Some(StrobeDivision::QuarterBeat)),
            Action::SetStrobe(None),
        ),
    );
}

/// Shared thread-safe state for phrase-driven `band_smoothing.release_ms` updates.
///
/// Allows background `rkbx_link` OSC phrase transitions to update CoreAudio smoothing
/// immediately even when the UI window is minimized or occluded by Rekordbox.
#[derive(Debug, Clone)]
pub struct PhraseReleaseController {
    inner: Arc<Mutex<PhraseReleaseControllerInner>>,
}

#[derive(Debug)]
struct PhraseReleaseControllerInner {
    config: PhraseReleaseConfig,
    brightness_config: PhraseBrightnessConfig,
    scale: f32,
    last_applied_ms: Option<f32>,
    last_applied_brightness: Option<(f32, f32)>,
}

impl PhraseReleaseController {
    /// Creates a new controller initialized with `config` and `1.0×` scale.
    #[must_use]
    pub fn new(config: PhraseReleaseConfig) -> Self {
        Self::with_brightness(config, PhraseBrightnessConfig::default())
    }

    /// Creates a new controller initialized with release and brightness configs.
    #[must_use]
    pub fn with_brightness(
        config: PhraseReleaseConfig,
        brightness_config: PhraseBrightnessConfig,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PhraseReleaseControllerInner {
                config,
                brightness_config,
                scale: 1.0,
                last_applied_ms: None,
                last_applied_brightness: None,
            })),
        }
    }

    /// Updates the stored phrase config and scale from the UI.
    pub fn update_from_ui(&self, config: &PhraseReleaseConfig, scale: f32) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.config = config.clone();
        inner.scale = scale;
    }

    /// Updates the stored phrase brightness config from the UI.
    pub fn update_brightness_from_ui(&self, config: &PhraseBrightnessConfig) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.brightness_config = config.clone();
    }

    /// Records a manual `release_ms` update so auto-mode re-syncs cleanly if re-enabled.
    pub fn set_manual_applied(&self, release_ms: f32) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.last_applied_ms = Some(release_ms);
    }

    /// Resolves and applies `band_smoothing.release_ms` to `audio_handle` if auto-mode is enabled
    /// and the effective release time changed.
    pub fn sync_to_audio(&self, phrase_label: Option<&str>, audio_handle: &AudioHandle) {
        let effective_ms = {
            let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if !inner.config.auto_enabled {
                return;
            }
            let (_, ms) = inner.config.resolve(phrase_label, inner.scale);
            if inner
                .last_applied_ms
                .is_some_and(|prev| (prev - ms).abs() <= 0.05)
            {
                return;
            }
            ms
        };

        let mut cfg = audio_handle.snapshot().config;
        if (cfg.band_smoothing.release_ms - effective_ms).abs() > 0.05
            || (cfg.peak_smoothing.release_ms - effective_ms).abs() > 0.05
        {
            cfg.band_smoothing.release_ms = effective_ms;
            cfg.peak_smoothing.release_ms = effective_ms;
            audio_handle.update_config(cfg);
        }

        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.last_applied_ms = Some(effective_ms);
    }

    /// Resolves and applies `phrase_brightness` and `strobe_brightness` to `engine`.
    pub fn sync_brightness_to_engine(
        &self,
        phrase_label: Option<&str>,
        engine: &RenderEngineHandle,
    ) {
        let (phrase_bri, strobe_bri) = {
            let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let strobe = inner.brightness_config.strobe.clamp(0.0, 1.0);
            let phrase = if inner.brightness_config.auto_enabled {
                inner.brightness_config.resolve(phrase_label).1
            } else {
                1.0
            };
            if inner
                .last_applied_brightness
                .is_some_and(|(p, s)| (p - phrase).abs() <= 0.001 && (s - strobe).abs() <= 0.001)
            {
                return;
            }
            (phrase, strobe)
        };

        engine.set_phrase_and_strobe_brightness(phrase_bri, strobe_bri);

        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.last_applied_brightness = Some((phrase_bri, strobe_bri));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum UiMode {
    #[default]
    Perform,
    Tweaks,
}

/// Live-performance desktop controller application implementing [`eframe::App`].
pub struct LightsApp {
    ui_mode: UiMode,
    router: ActionRouter,
    pacer_handle: PacerHandle,
    device: DeviceController,
    osc_handle: Option<OscReceiverHandle>,
    audio_handle: Option<AudioHandle>,
    midi_handle: Option<MidiHandle>,
    last_onset_flash: Option<Instant>,
    last_ui_frame_at: Option<Instant>,
    ui_frame_dt_ms: f32,
    band_split_hues: [f32; 3],
    warm_white_brightness: f32,
    transition_handle: Option<TransitionStateHandle>,
    new_band_name: String,
    new_band_min_hz: f32,
    new_band_max_hz: f32,
    pads: Vec<TriggerPad>,
    held_momentary_pads: HashSet<usize>,
    held_strobe_division: Option<StrobeDivision>,
    scene_dark_held: bool,
    blackout_held: bool,
    ip_input: String,
    custom_scene_id: String,
    custom_hue: f32,
    custom_sat: f32,
    custom_bri: f32,
    custom_kelvin: u16,
    custom_override_id: String,
    custom_override_priority: i32,
    new_pad_label: String,
    new_pad_override_id: String,
    new_pad_momentary: bool,
    new_pad_key: String,
    last_error: Option<String>,
    app_config: AppConfig,
    saved_phrase_release: PhraseReleaseConfig,
    saved_phrase_brightness: PhraseBrightnessConfig,
    config_path: PathBuf,
    phrase_release_scale: f32,
    phrase_ctrl: PhraseReleaseController,
    config_save_status: Option<String>,
}

impl LightsApp {
    /// Creates a [`LightsApp`] connected to the live clock, render engine, pacer, and device controller.
    #[must_use]
    pub fn new(
        router: ActionRouter,
        pacer_handle: PacerHandle,
        device: DeviceController,
        pads: Vec<TriggerPad>,
    ) -> Self {
        let initial_ip = device
            .snapshot()
            .target_ip_hint
            .map(|ip| ip.to_string())
            .unwrap_or_default();

        Self {
            ui_mode: UiMode::Perform,
            router,
            pacer_handle,
            device,
            osc_handle: None,
            audio_handle: None,
            midi_handle: None,
            last_onset_flash: None,
            last_ui_frame_at: None,
            ui_frame_dt_ms: 16.7,
            band_split_hues: DEFAULT_BAND_SPLIT_HUES_DEG,
            warm_white_brightness: DEFAULT_WARM_WHITE_BRIGHTNESS,
            transition_handle: None,
            new_band_name: String::new(),
            new_band_min_hz: 250.0,
            new_band_max_hz: 2500.0,
            pads,
            held_momentary_pads: HashSet::new(),
            held_strobe_division: None,
            scene_dark_held: false,
            blackout_held: false,
            ip_input: initial_ip,
            custom_scene_id: "custom_solid".to_owned(),
            custom_hue: 0.0,
            custom_sat: 0.0,
            custom_bri: 1.0,
            custom_kelvin: Hsbk::DEFAULT_KELVIN,
            custom_override_id: "custom_override".to_owned(),
            custom_override_priority: 50,
            new_pad_label: String::new(),
            new_pad_override_id: "white_flash".to_owned(),
            new_pad_momentary: true,
            new_pad_key: String::new(),
            last_error: None,
            app_config: AppConfig::default(),
            saved_phrase_release: PhraseReleaseConfig::default(),
            saved_phrase_brightness: PhraseBrightnessConfig::default(),
            config_path: PathBuf::from("lights.toml"),
            phrase_release_scale: 1.0,
            phrase_ctrl: PhraseReleaseController::new(PhraseReleaseConfig::default()),
            config_save_status: None,
        }
    }

    /// Attaches persisted [`AppConfig`] and its target TOML path for saving defaults from the UI.
    #[must_use]
    pub fn with_config(mut self, config: AppConfig, config_path: impl Into<PathBuf>) -> Self {
        self.saved_phrase_release = config.phrase_release.clone();
        self.saved_phrase_brightness = config.phrase_brightness.clone();
        self.phrase_ctrl
            .update_from_ui(&config.phrase_release, self.phrase_release_scale);
        self.phrase_ctrl
            .update_brightness_from_ui(&config.phrase_brightness);
        self.app_config = config;
        self.config_path = config_path.into();
        self
    }

    /// Attaches a shared [`PhraseReleaseController`] driven by background OSC phrase updates.
    #[must_use]
    pub fn with_phrase_controller(mut self, phrase_ctrl: PhraseReleaseController) -> Self {
        phrase_ctrl.update_from_ui(&self.app_config.phrase_release, self.phrase_release_scale);
        phrase_ctrl.update_brightness_from_ui(&self.app_config.phrase_brightness);
        self.phrase_ctrl = phrase_ctrl;
        self
    }

    fn save_phrase_defaults(&mut self) {
        match self.app_config.save_to_path(&self.config_path) {
            Ok(()) => {
                self.saved_phrase_release = self.app_config.phrase_release.clone();
                self.saved_phrase_brightness = self.app_config.phrase_brightness.clone();
                self.config_save_status =
                    Some(format!("Saved to {}", self.config_path.display()));
                self.last_error = None;
            }
            Err(err) => {
                let msg = format!("Failed to save config: {err}");
                self.config_save_status = Some(msg.clone());
                self.last_error = Some(msg);
            }
        }
    }

    /// Attaches a [`TransitionStateHandle`] so the Warm Strip Brightness slider stays synced.
    #[must_use]
    pub fn with_transition_handle(mut self, handle: TransitionStateHandle) -> Self {
        self.transition_handle = Some(handle);
        self
    }

    /// Attaches an [`OscReceiverHandle`] so the UI displays live `rkbx_link` OSC status and telemetry.
    #[must_use]
    pub fn with_osc_handle(mut self, osc_handle: OscReceiverHandle) -> Self {
        self.osc_handle = Some(osc_handle);
        self
    }

    /// Attaches an [`AudioHandle`] so the UI exposes CoreAudio device selection and live band meters.
    #[must_use]
    pub fn with_audio_handle(mut self, audio_handle: AudioHandle) -> Self {
        self.audio_handle = Some(audio_handle);
        self
    }

    /// Attaches a [`MidiHandle`] so the UI exposes CoreMIDI port selection, DDJ-400 preset, and MIDI Learn.
    #[must_use]
    pub fn with_midi_handle(mut self, midi_handle: MidiHandle) -> Self {
        self.midi_handle = Some(midi_handle);
        self
    }

    fn dispatch(&mut self, action: Action) {
        match self.router.dispatch(action) {
            Ok(_) => self.last_error = None,
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    fn release_all_ui_momentary(&mut self) {
        if self.held_strobe_division.take().is_some() {
            self.dispatch(Action::SetStrobe(None));
        }
        if self.scene_dark_held {
            self.scene_dark_held = false;
            self.dispatch(Action::SetSceneDark(false));
        }
        if self.blackout_held {
            self.blackout_held = false;
            self.dispatch(Action::SetBlackout(false));
        }
        let held: Vec<usize> = self.held_momentary_pads.drain().collect();
        for idx in held {
            if let Some(pad) = self.pads.get(idx)
                && let PadMode::MomentaryOverride { override_id } = &pad.mode
            {
                let id = override_id.clone();
                self.dispatch(Action::MomentaryOverride { id, active: false });
            }
        }
    }
}

impl eframe::App for LightsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        let now = Instant::now();
        if let Some(prev) = self.last_ui_frame_at {
            let dt_ms = now.saturating_duration_since(prev).as_secs_f32() * 1000.0;
            self.ui_frame_dt_ms = self.ui_frame_dt_ms * 0.85 + dt_ms * 0.15;
        }
        self.last_ui_frame_at = Some(now);

        let audio_capturing = self.audio_handle.as_ref().is_some_and(|h| {
            matches!(h.snapshot().status, AudioCaptureStatus::Capturing { .. })
        });
        if audio_capturing {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        // Wire window keyboard events & focus loss into T6 ActionRouter.
        let focused = ctx.input(|i| i.focused);
        if !focused {
            self.release_all_ui_momentary();
        }
        let _ = dispatch_egui_keyboard(&self.router, &ctx);

        let show_state = self.router.engine().state();
        let pacer_stats = self.pacer_handle.telemetry();
        let dev_state = self.device.snapshot();
        let available_clocks = self.router.clock().available_sources();
        let scene_ids = self.router.engine().scene_ids();

        egui::CentralPanel::default().show(ui, |ui| {
            self.render_top_bar(ui, &dev_state, &show_state);
            ui.add_space(6.0);

            if let Some(err) = &self.last_error {
                ui.colored_label(Color32::from_rgb(255, 110, 110), format!("Action error: {err}"));
                ui.add_space(4.0);
            }

            match self.ui_mode {
                UiMode::Perform => {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        self.render_strip_preview(ui, &show_state, 62.0);
                        ui.add_space(8.0);
                        self.render_perform_status_banner(ui, &show_state, &available_clocks);
                        ui.add_space(6.0);
                        self.render_perform_band_meters(ui, &show_state);
                        ui.add_space(8.0);
                        self.render_perform_deck(ui, &show_state, &scene_ids);
                        ui.add_space(8.0);
                        self.render_phrase_release_and_brightness(ui, &show_state);
                    });
                }
                UiMode::Tweaks => {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        self.render_device_tweaks_panel(ui, &dev_state);
                        ui.add_space(8.0);

                        self.render_strip_preview(ui, &show_state, 46.0);
                        ui.add_space(8.0);

                        self.render_clock_tweaks_panel(ui, &show_state, &available_clocks);
                        ui.add_space(8.0);

                        self.render_strobe_tweaks_panel(ui, &show_state);
                        ui.add_space(8.0);

                        self.render_audio_panel(ui, &show_state);
                        ui.add_space(8.0);

                        self.render_midi_panel(ui);
                        ui.add_space(8.0);

                        self.render_authoring_sandbox(ui, &show_state);
                        ui.add_space(8.0);

                        self.render_telemetry_footer(ui, &pacer_stats);
                    });
                }
            }
        });
    }
}

impl LightsApp {
    fn render_top_bar(
        &mut self,
        ui: &mut egui::Ui,
        dev_state: &crate::ui::controller::DeviceControllerState,
        state: &ShowState,
    ) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("LIFX Neon Flex DJ Sync");
                ui.separator();

                for (mode, label) in [
                    (UiMode::Perform, "Perform"),
                    (UiMode::Tweaks, "Tweaks & Diagnostics"),
                ] {
                    let selected = self.ui_mode == mode;
                    let btn = egui::Button::new(RichText::new(label).strong().size(15.0))
                        .selected(selected);
                    if ui.add_sized([0.0, 30.0], btn).clicked() {
                        self.ui_mode = mode;
                    }
                }

                ui.separator();

                match &dev_state.status {
                    ConnectionState::Connected(dev) => {
                        let label = dev.label.as_deref().unwrap_or("LIFX");
                        ui.colored_label(
                            Color32::from_rgb(90, 220, 120),
                            format!("● {label} ({})", dev.ip),
                        );
                    }
                    ConnectionState::ConnectedUnicast { addr } => {
                        ui.colored_label(
                            Color32::from_rgb(90, 220, 120),
                            format!("● LIFX {addr}"),
                        );
                    }
                    ConnectionState::Searching => {
                        ui.spinner();
                        ui.colored_label(Color32::from_rgb(240, 200, 80), "Searching LIFX...");
                    }
                    ConnectionState::Disconnected => {
                        ui.colored_label(
                            Color32::from_rgb(240, 140, 90),
                            "○ LIFX Disconnected",
                        );
                        if ui.button("Reconnect").clicked() {
                            let hint = self.ip_input.trim().parse::<IpAddr>().ok();
                            self.device.start_discovery(hint);
                        }
                    }
                    ConnectionState::Error(msg) => {
                        ui.colored_label(
                            Color32::from_rgb(255, 110, 110),
                            format!("▲ LIFX Error: {msg}"),
                        );
                        if ui.button("Reconnect").clicked() {
                            let hint = self.ip_input.trim().parse::<IpAddr>().ok();
                            self.device.start_discovery(hint);
                        }
                    }
                }

                if let Some(audio) = &self.audio_handle {
                    ui.separator();
                    let capturing = matches!(
                        audio.snapshot().status,
                        AudioCaptureStatus::Capturing { .. }
                    );
                    if capturing {
                        ui.colored_label(Color32::from_rgb(90, 220, 120), "● Audio");
                    } else {
                        ui.colored_label(Color32::from_rgb(150, 155, 165), "○ Audio Idle");
                    }
                }

                if let Some(midi) = &self.midi_handle {
                    ui.separator();
                    if matches!(midi.snapshot().status, MidiConnectionStatus::Connected { .. }) {
                        ui.colored_label(Color32::from_rgb(90, 220, 120), "● DDJ-400");
                    } else {
                        ui.colored_label(Color32::from_rgb(150, 155, 165), "○ MIDI");
                    }
                }

                if let Some(osc) = &self.osc_handle {
                    ui.separator();
                    let pkts = osc.telemetry().packets_received;
                    if pkts > 0 {
                        ui.colored_label(Color32::from_rgb(90, 220, 120), "● rkbx_link");
                    } else {
                        ui.colored_label(Color32::from_rgb(240, 190, 80), "○ rkbx_link");
                    }
                }

                if state.clock.source == ClockSourceKind::AbletonLink {
                    ui.separator();
                    let peers = state.clock.link_peers;
                    if peers > 0 {
                        ui.colored_label(
                            Color32::from_rgb(90, 220, 120),
                            format!("● Link ({peers} peer{})", if peers == 1 { "" } else { "s" }),
                        );
                    } else {
                        ui.colored_label(
                            Color32::from_rgb(240, 190, 80),
                            "○ Link (0 peers)",
                        );
                    }
                }

                if state.blackout {
                    ui.separator();
                    ui.colored_label(
                        Color32::from_rgb(255, 90, 90),
                        RichText::new("BLACKOUT").strong(),
                    );
                }
            });
        });
    }

    fn render_device_tweaks_panel(
        &mut self,
        ui: &mut egui::Ui,
        dev_state: &crate::ui::controller::DeviceControllerState,
    ) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("LIFX Device Connection").strong());
                ui.separator();

                match &dev_state.status {
                    ConnectionState::Connected(dev) => {
                        let label = dev.label.as_deref().unwrap_or("LIFX Device");
                        let zones = dev.zones_count.unwrap_or(ZONE_COUNT as u16);
                        ui.colored_label(
                            Color32::from_rgb(90, 220, 120),
                            format!("● Connected: {label} ({}:{} | {} | {} zones)", dev.ip, dev.port, dev.mac, zones),
                        );
                    }
                    ConnectionState::ConnectedUnicast { addr } => {
                        ui.colored_label(
                            Color32::from_rgb(90, 220, 120),
                            format!("● Connected: {addr}"),
                        );
                    }
                    ConnectionState::Searching => {
                        ui.spinner();
                        ui.colored_label(Color32::from_rgb(240, 200, 80), "Searching LAN for LIFX...");
                    }
                    ConnectionState::Disconnected => {
                        ui.colored_label(
                            Color32::from_rgb(180, 180, 190),
                            "○ Disconnected (Offline Preview)",
                        );
                    }
                    ConnectionState::Error(msg) => {
                        ui.colored_label(
                            Color32::from_rgb(255, 110, 110),
                            format!("▲ Error: {msg}"),
                        );
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Disconnect").clicked() {
                        self.device.disconnect();
                    }
                    if ui.button("Re-discover").clicked() {
                        let hint = self.ip_input.trim().parse::<IpAddr>().ok();
                        self.device.start_discovery(hint);
                    }
                    if ui.button("Connect IP").clicked()
                        && let Ok(ip) = self.ip_input.trim().parse::<IpAddr>()
                    {
                        self.device.connect_ip(ip);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.ip_input)
                            .desired_width(120.0)
                            .hint_text("Device IP"),
                    );
                });
            });

            if dev_state.discovered.len() > 1 {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Discovered:");
                    for dev in &dev_state.discovered {
                        let title = format!(
                            "{} ({})",
                            dev.label.as_deref().unwrap_or("LIFX"),
                            dev.ip
                        );
                        if ui.small_button(title).clicked() {
                            self.device.select_device(dev.clone());
                        }
                    }
                });
            }
        });
    }

    fn render_strip_preview(&self, ui: &mut egui::Ui, state: &ShowState, preview_height: f32) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("60-Zone Strip Preview").strong());
                ui.separator();
                let scene_label = state.active_scene_id.as_deref().unwrap_or("<none / blank>");
                ui.label(format!("Scene: {scene_label}"));
                ui.separator();
                ui.label(format!("Dimmer: {:.0}%", state.master_brightness * 100.0));
                if state.blackout {
                    ui.colored_label(Color32::from_rgb(255, 90, 90), "[BLACKOUT]");
                } else if state.scene_dark {
                    ui.colored_label(Color32::from_rgb(160, 175, 255), "[PRE-STROBE DARK]");
                }
                if !state.active_overrides.is_empty() {
                    let list: Vec<&str> = state.active_overrides.iter().map(String::as_str).collect();
                    ui.colored_label(
                        Color32::from_rgb(255, 210, 90),
                        format!("Overrides: {}", list.join(", ")),
                    );
                }
            });
            ui.add_space(4.0);

            let desired_size = Vec2::new(ui.available_width().max(300.0), preview_height);
            let (rect, response) = ui.allocate_exact_size(desired_size, Sense::hover());
            let painter = ui.painter_at(rect);

            painter.rect_filled(rect, CornerRadius::same(6), Color32::from_rgb(18, 18, 22));
            painter.rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(1.0, Color32::from_rgb(55, 55, 65)),
                egui::StrokeKind::Inside,
            );

            let colors = zone_frame_to_colors(&state.last_frame);
            let inner = rect.shrink2(Vec2::new(6.0, 6.0));
            let step = inner.width() / ZONE_COUNT as f32;
            let gap = (step * 0.14).clamp(1.0, 2.5);
            let seg_w = (step - gap).max(2.0);

            for (idx, color) in colors.iter().enumerate() {
                let x = inner.left() + (idx as f32) * step;
                let seg_rect = egui::Rect::from_min_size(
                    egui::pos2(x, inner.top()),
                    Vec2::new(seg_w, inner.height()),
                );
                painter.rect_filled(seg_rect, CornerRadius::same(2), *color);
            }

            if let Some(pos) = response.hover_pos()
                && inner.contains(pos)
            {
                let rel_x = ((pos.x - inner.left()) / inner.width()).clamp(0.0, 0.999_9);
                let zone_idx = (rel_x * ZONE_COUNT as f32) as usize;
                let hsbk = state.last_frame[zone_idx];
                let (h, s, b, k) = hsbk.to_normalized();
                response.on_hover_text(format!(
                    "Zone {zone_idx}\nHue: {h:.1}° ({}) | Sat: {:.0}% ({}) | Bri: {:.0}% ({}) | {k}K",
                    hsbk.hue,
                    s * 100.0,
                    hsbk.saturation,
                    b * 100.0,
                    hsbk.brightness,
                ));
            }

            ui.horizontal(|ui| {
                ui.small("0");
                ui.add_space((ui.available_width() / 2.0 - 24.0).max(0.0));
                ui.small("30");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.small("59");
                });
            });
        });
    }

    fn render_beat_grid(&self, ui: &mut egui::Ui, state: &ShowState, box_size: Vec2) {
        let beat_count = state.clock.quantum.round().clamp(1.0, 16.0) as usize;
        let current_beat_in_bar =
            (state.clock.quantum_phase.floor() as usize).min(beat_count.saturating_sub(1));
        for idx in 0..beat_count {
            let active = idx == current_beat_in_bar;
            let fill = if active {
                if idx == 0 {
                    Color32::from_rgb(255, 130, 70)
                } else {
                    Color32::from_rgb(80, 195, 255)
                }
            } else {
                Color32::from_rgb(45, 48, 56)
            };
            let (rect, _) = ui.allocate_exact_size(box_size, Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("{}", idx + 1),
                egui::FontId::proportional((box_size.y * 0.5).clamp(12.0, 18.0)),
                Color32::WHITE,
            );
        }
    }

    fn render_perform_status_banner(
        &mut self,
        ui: &mut egui::Ui,
        state: &ShowState,
        available_clocks: &[ClockSourceKind],
    ) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("{:.1} BPM", state.clock.bpm))
                        .strong()
                        .size(26.0),
                );
                ui.add_space(6.0);
                self.render_beat_grid(ui, state, Vec2::new(36.0, 32.0));
                ui.separator();

                let active_str = state
                    .phrase
                    .active_deck
                    .map_or_else(|| "-".to_owned(), |d| format!("Deck {d}"));
                let active_color = match (state.phrase.active_deck, state.phrase.master_deck) {
                    (Some(a), Some(m)) if a != m => Color32::from_rgb(255, 200, 90),
                    (Some(_), _) => Color32::from_rgb(90, 220, 120),
                    (None, _) => Color32::from_rgb(160, 165, 175),
                };
                ui.colored_label(
                    active_color,
                    RichText::new(active_str).strong().size(20.0),
                );
                ui.separator();

                let phrase_lbl = state.phrase.label.as_deref().unwrap_or("-");
                ui.label(RichText::new(phrase_lbl).strong().size(20.0));
                if let Some(next) = &state.phrase.next_label {
                    ui.label(
                        RichText::new(format!("→ {next}"))
                            .size(18.0)
                            .color(Color32::from_rgb(180, 190, 210)),
                    );
                }
                if let Some(count_in) = state.phrase.count_in_beats {
                    ui.separator();
                    ui.colored_label(
                        Color32::from_rgb(255, 200, 90),
                        RichText::new(format!("COUNT-IN: {count_in}")).strong().size(20.0),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for kind in [ClockSourceKind::Audio, ClockSourceKind::AbletonLink] {
                        let available = available_clocks.contains(&kind);
                        let active = state.clock.source == kind;
                        let label = match kind {
                            ClockSourceKind::AbletonLink => "Link",
                            ClockSourceKind::Audio => "Audio",
                            ClockSourceKind::Internal => continue,
                        };
                        if ui
                            .add_enabled(available, egui::Button::new(label).selected(active))
                            .clicked()
                        {
                            self.dispatch(Action::SetClockSource(kind));
                        }
                    }

                    if let Some(title) = &state.phrase.track_title {
                        let track_str = match &state.phrase.track_artist {
                            Some(artist) => format!("{artist} — {title}"),
                            None => title.clone(),
                        };
                        ui.label(
                            RichText::new(track_str)
                                .size(14.0)
                                .color(Color32::from_rgb(175, 180, 195)),
                        );
                    }
                });
            });
        });
    }

    fn render_perform_band_meters(&self, ui: &mut egui::Ui, show_state: &ShowState) {
        let Some(audio_handle) = &self.audio_handle else {
            return;
        };
        let bands = audio_handle.snapshot().config.bands;
        if bands.is_empty() {
            return;
        }

        egui::Frame::group(ui.style()).show(ui, |ui| {
            let count = bands.len().min(6) + 1;
            ui.columns(count, |cols| {
                let peak = show_state.audio.peak_level.clamp(0.0, 1.0);
                cols[0].horizontal(|ui| {
                    ui.label(RichText::new("Peak").strong());
                    let w = ui.available_width().max(40.0);
                    draw_level_meter(ui, Vec2::new(w, 16.0), peak, Color32::from_rgb(80, 210, 145));
                });

                let palette = [
                    Color32::from_rgb(255, 100, 90),
                    Color32::from_rgb(245, 200, 75),
                    Color32::from_rgb(90, 195, 255),
                    Color32::from_rgb(190, 125, 255),
                ];
                for (idx, band) in bands.iter().take(count - 1).enumerate() {
                    let energy = show_state
                        .audio
                        .band_energies
                        .get(idx)
                        .copied()
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                    let fill = palette[idx % palette.len()];
                    cols[idx + 1].horizontal(|ui| {
                        ui.label(RichText::new(&band.name).strong());
                        let w = ui.available_width().max(40.0);
                        draw_level_meter(ui, Vec2::new(w, 16.0), energy, fill);
                    });
                }
            });
        });
    }

    fn render_warm_brightness_slider(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Warm Strip Brightness").strong());
        let mut warm_pct = self.warm_white_brightness * 100.0;
        let changed = ui
            .scope(|ui| {
                ui.spacing_mut().slider_width = 220.0;
                ui.add(
                    egui::Slider::new(&mut warm_pct, 0.0..=100.0)
                        .suffix("%")
                        .fixed_decimals(0),
                )
                .changed()
            })
            .inner;
        if changed {
            self.warm_white_brightness = (warm_pct / 100.0).clamp(0.0, 1.0);
            let engine = self.router.engine();
            engine.register_scene(Box::new(
                WarmGlowScene::new(BASIC_WARM_WHITE_SCENE_ID)
                    .with_brightness(self.warm_white_brightness),
            ));
            if let Some(handle) = &self.transition_handle {
                handle.set_brightness(self.warm_white_brightness);
            }
        }
    }

    fn render_strobe_hold_pads(&mut self, ui: &mut egui::Ui, state: &ShowState, btn_height: f32) {
        let specs = [
            (StrobeDivision::HalfBeat, "F1"),
            (StrobeDivision::ThirdBeat, "F2"),
            (StrobeDivision::QuarterBeat, "F3"),
        ];

        for (div, key_hint) in specs {
            let active = state.active_strobe == Some(div);
            let held_here = self.held_strobe_division == Some(div);

            let mut hold_btn = egui::Button::new(
                RichText::new(format!("{} Hold [{key_hint}]", div.label()))
                    .strong()
                    .size(16.0),
            )
            .sense(Sense::click_and_drag());
            if active {
                hold_btn = hold_btn.fill(Color32::from_rgb(220, 175, 65));
            }
            let resp = ui.add_sized([ui.available_width(), btn_height], hold_btn);
            let down_now = resp.is_pointer_button_down_on();
            if down_now && !held_here {
                self.held_strobe_division = Some(div);
                self.dispatch(Action::SetStrobe(Some(div)));
            } else if !down_now && held_here {
                self.held_strobe_division = None;
                self.dispatch(Action::SetStrobe(None));
            }
            ui.add_space(4.0);
        }
    }

    fn render_trigger_pads(&mut self, ui: &mut egui::Ui, state: &ShowState, allow_remove: bool, btn_height: f32) {
        let pad_count = self.pads.len();
        let mut remove_idx: Option<usize> = None;

        for idx in 0..pad_count {
            let pad = self.pads[idx].clone();
            let is_active = match &pad.mode {
                PadMode::MomentaryOverride { override_id }
                | PadMode::ToggleOverride { override_id } => {
                    state.active_overrides.contains(override_id)
                }
                PadMode::TriggerAction(PadActionKind::ToggleBlackout) => state.blackout,
                PadMode::TriggerAction(_) => false,
            };

            let mut text = pad.label.clone();
            if let Some(hint) = &pad.shortcut_hint {
                text.push_str(&format!(" [{hint}]"));
            }

            ui.horizontal(|ui| {
                let btn_w = if allow_remove {
                    (ui.available_width() - 26.0).max(80.0)
                } else {
                    ui.available_width()
                };
                let mut btn = egui::Button::new(RichText::new(text).strong().size(15.0));
                if is_active {
                    btn = btn.fill(Color32::from_rgb(200, 140, 40));
                }

                match &pad.mode {
                    PadMode::MomentaryOverride { override_id } => {
                        let resp = ui.add_sized(
                            [btn_w, btn_height],
                            btn.sense(Sense::click_and_drag()),
                        );
                        let down_now = resp.is_pointer_button_down_on();
                        let was_held = self.held_momentary_pads.contains(&idx);
                        if down_now && !was_held {
                            self.held_momentary_pads.insert(idx);
                            self.dispatch(Action::MomentaryOverride {
                                id: override_id.clone(),
                                active: true,
                            });
                        } else if !down_now && was_held {
                            self.held_momentary_pads.remove(&idx);
                            self.dispatch(Action::MomentaryOverride {
                                id: override_id.clone(),
                                active: false,
                            });
                        }
                    }
                    PadMode::ToggleOverride { override_id } => {
                        if ui.add_sized([btn_w, btn_height], btn).clicked() {
                            self.dispatch(Action::ToggleOverride(override_id.clone()));
                        }
                    }
                    PadMode::TriggerAction(kind) => {
                        if ui.add_sized([btn_w, btn_height], btn).clicked() {
                            self.dispatch(kind.to_action());
                        }
                    }
                }

                if allow_remove
                    && ui.small_button("×").on_hover_text("Remove pad").clicked()
                {
                    remove_idx = Some(idx);
                }
            });
            ui.add_space(4.0);
        }

        if let Some(idx) = remove_idx {
            if self.held_momentary_pads.remove(&idx)
                && let PadMode::MomentaryOverride { override_id } = &self.pads[idx].mode
            {
                self.dispatch(Action::MomentaryOverride {
                    id: override_id.clone(),
                    active: false,
                });
            }
            self.pads.remove(idx);
            self.held_momentary_pads.clear();
        }
    }

    fn render_phrase_release_and_brightness(&mut self, ui: &mut egui::Ui, show_state: &ShowState) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            let (active_cat, effective_release_ms) = self
                .app_config
                .phrase_release
                .resolve(show_state.phrase.label.as_deref(), self.phrase_release_scale);

            let is_dirty = self.app_config.phrase_release != self.saved_phrase_release
                || self.app_config.phrase_brightness != self.saved_phrase_brightness;
            let mut phrase_ui_changed = false;

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Phrase Release").strong().size(16.0));
                phrase_ui_changed |= ui
                    .checkbox(
                        &mut self.app_config.phrase_release.auto_enabled,
                        "Phrase Auto",
                    )
                    .changed();
                ui.separator();

                if self.app_config.phrase_release.auto_enabled {
                    let raw_suffix = show_state
                        .phrase
                        .label
                        .as_deref()
                        .map(|raw| format!(" (\"{raw}\")"))
                        .unwrap_or_default();
                    ui.colored_label(
                        Color32::from_rgb(90, 220, 120),
                        format!(
                            "Active: {}{} -> {:.0} ms",
                            active_cat.label(),
                            raw_suffix,
                            effective_release_ms
                        ),
                    );
                    ui.separator();
                    phrase_ui_changed |= ui
                        .add(
                            egui::Slider::new(&mut self.phrase_release_scale, 0.25..=2.50)
                                .fixed_decimals(2)
                                .suffix("×")
                                .text("Release Scale"),
                        )
                        .changed();
                    if (self.phrase_release_scale - 1.0).abs() > 0.01
                        && ui.small_button("1×").clicked()
                    {
                        self.phrase_release_scale = 1.0;
                        phrase_ui_changed = true;
                    }
                } else if let Some(audio_handle) = &self.audio_handle {
                    let audio_state = audio_handle.snapshot();
                    let mut release_ms = audio_state.config.band_smoothing.release_ms;
                    let changed = ui
                        .scope(|ui| {
                            ui.spacing_mut().slider_width = 220.0;
                            ui.add(
                                egui::Slider::new(&mut release_ms, 20.0..=2000.0)
                                    .fixed_decimals(0)
                                    .suffix(" ms")
                                    .text("Smooth Release"),
                            )
                            .changed()
                        })
                        .inner;
                    if changed {
                        let mut cfg = audio_state.config;
                        cfg.band_smoothing.release_ms = release_ms;
                        cfg.peak_smoothing.release_ms = release_ms;
                        audio_handle.update_config(cfg);
                        self.phrase_ctrl.set_manual_applied(release_ms);
                    }
                }

                ui.separator();
                let save_label = if is_dirty {
                    "Save Defaults *"
                } else {
                    "Save Defaults"
                };
                if ui.button(save_label).clicked() {
                    self.save_phrase_defaults();
                }
                if is_dirty && ui.small_button("Reset").clicked() {
                    self.app_config.phrase_release = self.saved_phrase_release.clone();
                    self.app_config.phrase_brightness = self.saved_phrase_brightness.clone();
                    self.config_save_status = None;
                    phrase_ui_changed = true;
                }
                if let Some(status) = &self.config_save_status {
                    ui.small(status);
                }
            });

            ui.add_space(4.0);
            ui.columns(2, |cols| {
                for (idx, &cat) in PhraseCategory::ALL.iter().enumerate() {
                    let col_ui = &mut cols[idx / 4];
                    let is_active =
                        self.app_config.phrase_release.auto_enabled && cat == active_cat;
                    col_ui.horizontal(|ui| {
                        ui.spacing_mut().slider_width = 220.0;
                        let indicator = if is_active {
                            RichText::new("●").color(Color32::from_rgb(90, 220, 120))
                        } else {
                            RichText::new("○").color(Color32::from_rgb(100, 105, 115))
                        };
                        ui.label(indicator);
                        let val = self.app_config.phrase_release.get_mut(cat);
                        phrase_ui_changed |= ui
                            .add(
                                egui::Slider::new(val, 20.0..=2000.0)
                                    .fixed_decimals(0)
                                    .suffix(" ms")
                                    .text(cat.label()),
                            )
                            .changed();
                    });
                }
            });

            if phrase_ui_changed {
                self.phrase_ctrl
                    .update_from_ui(&self.app_config.phrase_release, self.phrase_release_scale);
                if let Some(audio_handle) = &self.audio_handle {
                    self.phrase_ctrl
                        .sync_to_audio(show_state.phrase.label.as_deref(), audio_handle);
                }
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            let (bri_cat, active_phrase_bri) = self
                .app_config
                .phrase_brightness
                .resolve(show_state.phrase.label.as_deref());
            let mut bri_ui_changed = phrase_ui_changed;

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Phrase & Strobe Brightness").strong().size(16.0));
                bri_ui_changed |= ui
                    .checkbox(
                        &mut self.app_config.phrase_brightness.auto_enabled,
                        "Phrase Auto",
                    )
                    .changed();
                ui.separator();
                if self.app_config.phrase_brightness.auto_enabled {
                    let eff_pct = show_state.effective_brightness() * 100.0;
                    ui.colored_label(
                        Color32::from_rgb(90, 220, 120),
                        format!(
                            "Active: {} -> {:.0}% (Effective: {:.0}%)",
                            bri_cat.label(),
                            active_phrase_bri * 100.0,
                            eff_pct
                        ),
                    );
                } else {
                    ui.small("Phrase Auto Off (100% × Master)");
                }
                ui.separator();
                let mut strobe_pct = self.app_config.phrase_brightness.strobe * 100.0;
                let strobe_changed = ui
                    .scope(|ui| {
                        ui.spacing_mut().slider_width = 220.0;
                        ui.add(
                            egui::Slider::new(&mut strobe_pct, 0.0..=100.0)
                                .fixed_decimals(0)
                                .suffix("%")
                                .text("Strobe"),
                        )
                        .changed()
                    })
                    .inner;
                if strobe_changed {
                    self.app_config.phrase_brightness.strobe = (strobe_pct / 100.0).clamp(0.0, 1.0);
                    bri_ui_changed = true;
                }
                ui.separator();
                let bri_dirty =
                    self.app_config.phrase_brightness != self.saved_phrase_brightness;
                let save_label = if bri_dirty {
                    "Save Defaults *"
                } else {
                    "Save Defaults"
                };
                if ui.button(save_label).clicked() {
                    self.save_phrase_defaults();
                }
                if bri_dirty && ui.small_button("Reset").clicked() {
                    self.app_config.phrase_brightness = self.saved_phrase_brightness.clone();
                    self.config_save_status = None;
                    bri_ui_changed = true;
                }
            });

            ui.add_space(4.0);
            ui.columns(2, |cols| {
                for (idx, &cat) in PhraseCategory::ALL.iter().enumerate() {
                    let col_ui = &mut cols[idx / 4];
                    let is_active =
                        self.app_config.phrase_brightness.auto_enabled && cat == bri_cat;
                    col_ui.horizontal(|ui| {
                        ui.spacing_mut().slider_width = 220.0;
                        let indicator = if is_active {
                            RichText::new("●").color(Color32::from_rgb(90, 220, 120))
                        } else {
                            RichText::new("○").color(Color32::from_rgb(100, 105, 115))
                        };
                        ui.label(indicator);
                        let val = self.app_config.phrase_brightness.get_mut(cat);
                        let mut pct = *val * 100.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut pct, 0.0..=100.0)
                                    .fixed_decimals(0)
                                    .suffix("%")
                                    .text(cat.label()),
                            )
                            .changed()
                        {
                            *val = (pct / 100.0).clamp(0.0, 1.0);
                            bri_ui_changed = true;
                        }
                    });
                }
            });

            if bri_ui_changed {
                self.phrase_ctrl
                    .update_brightness_from_ui(&self.app_config.phrase_brightness);
                self.phrase_ctrl.sync_brightness_to_engine(
                    show_state.phrase.label.as_deref(),
                    self.router.engine(),
                );
            }
        });
    }

    fn render_perform_deck(
        &mut self,
        ui: &mut egui::Ui,
        state: &ShowState,
        scene_ids: &[String],
    ) {
        ui.columns(3, |cols| {
            // Column 1: Scenes
            egui::Frame::group(cols[0].style()).show(&mut cols[0], |ui| {
                ui.label(RichText::new("Scenes").strong().size(18.0));
                ui.add_space(8.0);

                let preferred_order = [
                    BASIC_WARM_WHITE_SCENE_ID,
                    PASSTHROUGH_SCENE_ID,
                    TRANSITION_SCENE_ID,
                    AUDIO_BAND_SPLIT_SCENE_ID,
                    MUSIC_MANUAL_SCENE_ID,
                ];
                let mut ordered_ids: Vec<&String> = Vec::with_capacity(scene_ids.len());
                for slot in preferred_order {
                    if let Some(id) = scene_ids.iter().find(|id| id.as_str() == slot) {
                        ordered_ids.push(id);
                    }
                }
                for id in scene_ids {
                    if !preferred_order.contains(&id.as_str()) {
                        ordered_ids.push(id);
                    }
                }

                for id in ordered_ids {
                    let selected = state.active_scene_id.as_deref() == Some(id.as_str());
                    if ui
                        .add_sized(
                            [ui.available_width(), 48.0],
                            egui::Button::new(RichText::new(id).strong().size(16.0))
                                .selected(selected),
                        )
                        .clicked()
                    {
                        self.dispatch(Action::ActivateScene(id.clone()));
                    }
                    if id.as_str() == MUSIC_MANUAL_SCENE_ID && selected {
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            for mode in [
                                ManualMusicMode::Default,
                                ManualMusicMode::Chorus,
                                ManualMusicMode::Down,
                            ] {
                                let mode_active = state.manual_music_mode == mode;
                                if ui.selectable_label(mode_active, mode.label()).clicked() {
                                    self.dispatch(Action::SetManualMusicMode(mode));
                                }
                            }
                        });
                    }
                    ui.add_space(4.0);
                }

                if ui
                    .add_sized(
                        [ui.available_width(), 44.0],
                        egui::Button::new(RichText::new("Off [0]").strong().size(16.0))
                            .selected(state.active_scene_id.is_none()),
                    )
                    .clicked()
                {
                    self.dispatch(Action::ClearScene);
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                self.render_warm_brightness_slider(ui);
            });

            // Column 2: Brightness, Release & Blackout
            egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
                ui.label(RichText::new("Brightness, Release & Blackout").strong().size(18.0));
                ui.add_space(8.0);

                ui.label(RichText::new("Master Dimmer").strong());
                let mut bri = state.master_brightness;
                let bri_changed = ui
                    .scope(|ui| {
                        ui.spacing_mut().slider_width = 220.0;
                        ui.add(
                            egui::Slider::new(&mut bri, 0.0..=1.0)
                                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                        )
                        .changed()
                    })
                    .inner;
                if bri_changed {
                    self.dispatch(Action::SetMasterBrightness(bri));
                }

                ui.add_space(4.0);
                ui.columns(4, |preset_cols| {
                    for (idx, (lbl, val)) in
                        [("25%", 0.25), ("50%", 0.5), ("75%", 0.75), ("100%", 1.0)]
                            .into_iter()
                            .enumerate()
                    {
                        if preset_cols[idx]
                            .add_sized(
                                [preset_cols[idx].available_width(), 34.0],
                                egui::Button::new(RichText::new(lbl).strong()),
                            )
                            .clicked()
                        {
                            self.dispatch(Action::SetMasterBrightness(val));
                        }
                    }
                });

                ui.add_space(8.0);
                ui.label(RichText::new("Strobe Brightness").strong());
                let mut strobe_pct = self.app_config.phrase_brightness.strobe * 100.0;
                let strobe_changed = ui
                    .scope(|ui| {
                        ui.spacing_mut().slider_width = 220.0;
                        ui.add(
                            egui::Slider::new(&mut strobe_pct, 0.0..=100.0)
                                .fixed_decimals(0)
                                .suffix("%"),
                        )
                        .changed()
                    })
                    .inner;
                if strobe_changed {
                    self.app_config.phrase_brightness.strobe = (strobe_pct / 100.0).clamp(0.0, 1.0);
                    self.phrase_ctrl
                        .update_brightness_from_ui(&self.app_config.phrase_brightness);
                    self.phrase_ctrl.sync_brightness_to_engine(
                        state.phrase.label.as_deref(),
                        self.router.engine(),
                    );
                }

                ui.add_space(8.0);
                if let Some(audio_handle) = self.audio_handle.clone() {
                    let (active_cat, effective_ms) = self
                        .app_config
                        .phrase_release
                        .resolve(state.phrase.label.as_deref(), self.phrase_release_scale);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Release").strong());
                        if self.app_config.phrase_release.auto_enabled {
                            ui.small(format!("({} -> {effective_ms:.0} ms)", active_cat.label()));
                        }
                    });

                    if self.app_config.phrase_release.auto_enabled {
                        ui.horizontal(|ui| {
                            let mut changed = ui
                                .add(
                                    egui::Slider::new(&mut self.phrase_release_scale, 0.25..=2.50)
                                        .fixed_decimals(2)
                                        .suffix("×"),
                                )
                                .changed();
                            if (self.phrase_release_scale - 1.0).abs() > 0.01
                                && ui.button("1×").clicked()
                            {
                                self.phrase_release_scale = 1.0;
                                changed = true;
                            }
                            if changed {
                                self.phrase_ctrl.update_from_ui(
                                    &self.app_config.phrase_release,
                                    self.phrase_release_scale,
                                );
                                self.phrase_ctrl
                                    .sync_to_audio(state.phrase.label.as_deref(), &audio_handle);
                            }
                        });
                    } else {
                        let audio_state = audio_handle.snapshot();
                        let mut release_ms = audio_state.config.band_smoothing.release_ms;
                        let changed = ui
                            .scope(|ui| {
                                ui.spacing_mut().slider_width = 220.0;
                                ui.add(
                                    egui::Slider::new(&mut release_ms, 20.0..=2000.0)
                                        .fixed_decimals(0)
                                        .suffix(" ms"),
                                )
                                .changed()
                            })
                            .inner;
                        if changed {
                            let mut cfg = audio_state.config;
                            cfg.band_smoothing.release_ms = release_ms;
                            cfg.peak_smoothing.release_ms = release_ms;
                            audio_handle.update_config(cfg);
                            self.phrase_ctrl.set_manual_applied(release_ms);
                        }
                    }
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                let blackout_btn = egui::Button::new(
                    RichText::new(if state.blackout {
                        "BLACKOUT ACTIVE [B]"
                    } else {
                        "BLACKOUT [B]"
                    })
                    .strong()
                    .size(18.0),
                )
                .fill(if state.blackout {
                    Color32::from_rgb(185, 45, 45)
                } else {
                    ui.visuals().widgets.inactive.bg_fill
                });
                if ui.add_sized([ui.available_width(), 56.0], blackout_btn).clicked() {
                    self.dispatch(Action::ToggleBlackout);
                }

                ui.add_space(6.0);
                let mut dark_btn = egui::Button::new(
                    RichText::new(if state.scene_dark {
                        "DARK (PRE-STROBE) [Space]"
                    } else {
                        "Hold Dark (Pre-Strobe) [Space]"
                    })
                    .strong()
                    .size(15.0),
                )
                .sense(Sense::click_and_drag());
                if state.scene_dark {
                    dark_btn = dark_btn.fill(Color32::from_rgb(70, 85, 160));
                }
                let dark_resp = ui.add_sized([ui.available_width(), 44.0], dark_btn);
                let dark_down = dark_resp.is_pointer_button_down_on();
                if dark_down != self.scene_dark_held {
                    self.scene_dark_held = dark_down;
                    self.dispatch(Action::SetSceneDark(dark_down));
                }
            });

            // Column 3: Strobe & Trigger Pads
            egui::Frame::group(cols[2].style()).show(&mut cols[2], |ui| {
                ui.label(RichText::new("Strobe & Pads").strong().size(18.0));
                ui.add_space(8.0);

                if ui
                    .add_sized(
                        [ui.available_width(), 56.0],
                        egui::Button::new(RichText::new("FLASH NOW [F]").strong().size(18.0)),
                    )
                    .clicked()
                {
                    self.dispatch(Action::TriggerStrobeFlash);
                }
                ui.add_space(4.0);
                let strobe_active = state.active_strobe.is_some();
                let mut stop_btn = egui::Button::new(RichText::new("Stop Strobe").strong());
                if strobe_active {
                    stop_btn = stop_btn.fill(Color32::from_rgb(175, 45, 45));
                }
                if ui
                    .add_enabled_ui(strobe_active, |ui| {
                        ui.add_sized([ui.available_width(), 36.0], stop_btn)
                    })
                    .inner
                    .clicked()
                {
                    self.held_strobe_division = None;
                    self.dispatch(Action::SetStrobe(None));
                }

                ui.add_space(8.0);
                self.render_strobe_hold_pads(ui, state, 50.0);

                if !self.pads.is_empty() {
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(6.0);
                    self.render_trigger_pads(ui, state, false, 40.0);
                }
            });
        });
    }

    fn render_clock_tweaks_panel(
        &mut self,
        ui: &mut egui::Ui,
        state: &ShowState,
        available_clocks: &[ClockSourceKind],
    ) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Clock & Beat Sync").strong());
                ui.separator();

                for kind in [ClockSourceKind::AbletonLink, ClockSourceKind::Audio] {
                    let available = available_clocks.contains(&kind);
                    let active = state.clock.source == kind;
                    let label = match kind {
                        ClockSourceKind::AbletonLink => "Ableton Link",
                        ClockSourceKind::Audio => "Audio",
                        ClockSourceKind::Internal => continue,
                    };
                    if ui
                        .add_enabled(available, egui::Button::new(label).selected(active))
                        .clicked()
                    {
                        self.dispatch(Action::SetClockSource(kind));
                    }
                }

                ui.separator();
                ui.label(
                    RichText::new(format!("{:.2} BPM", state.clock.bpm))
                        .strong()
                        .size(18.0),
                );
                if state.clock.source == ClockSourceKind::AbletonLink {
                    ui.label(format!("Peers: {}", state.clock.link_peers));
                }
                let transport_text = if state.clock.is_playing {
                    "▶ Playing"
                } else {
                    "⏸ Paused"
                };
                ui.label(transport_text);
            });

            ui.add_space(6.0);

            ui.horizontal(|ui| {
                self.render_beat_grid(ui, state, Vec2::new(28.0, 22.0));
                ui.add_space(8.0);
                let phase = state.clock.beat_phase as f32;
                ui.add(
                    egui::ProgressBar::new(phase)
                        .desired_width(ui.available_width().max(120.0))
                        .text(format!(
                            "Beat {:.2}  |  Bar Phase {:.0}%",
                            state.clock.beat,
                            state.clock.bar_phase() * 100.0
                        )),
                );
            });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(osc) = &self.osc_handle {
                    let stats = osc.telemetry();
                    ui.small(format!(
                        "OSC {} (pkts: {}, hooks: {})",
                        osc.local_addr(),
                        stats.packets_received,
                        stats.hooks_fired
                    ));
                    ui.separator();
                }

                let active_str = state
                    .phrase
                    .active_deck
                    .map_or_else(|| "-".to_owned(), |d| format!("Deck {d}"));
                let master_str = state
                    .phrase
                    .master_deck
                    .map_or_else(|| "-".to_owned(), |d| format!("Deck {d}"));
                let active_color = match (state.phrase.active_deck, state.phrase.master_deck) {
                    (Some(a), Some(m)) if a != m => Color32::from_rgb(255, 200, 90),
                    (Some(_), _) => Color32::from_rgb(90, 220, 120),
                    (None, _) => Color32::from_rgb(160, 165, 175),
                };
                ui.colored_label(active_color, RichText::new(format!("Active: {active_str}")).strong());
                ui.label(format!("| RB Master: {master_str}"));
                ui.separator();

                let phrase_lbl = state.phrase.label.as_deref().unwrap_or("-");
                ui.small(format!("Phrase: {phrase_lbl}"));
                if let Some(next) = &state.phrase.next_label {
                    ui.small(format!("→ Next: {next}"));
                }
                if let Some(count_in) = state.phrase.count_in_beats {
                    ui.separator();
                    ui.colored_label(
                        Color32::from_rgb(255, 200, 90),
                        format!("Count-in: {count_in} beats"),
                    );
                }
                if let Some(title) = &state.phrase.track_title {
                    ui.separator();
                    let track_str = match &state.phrase.track_artist {
                        Some(artist) => format!("{artist} — {title}"),
                        None => title.clone(),
                    };
                    ui.small(track_str);
                }
            });
        });
    }

    fn render_strobe_tweaks_panel(&mut self, ui: &mut egui::Ui, _state: &ShowState) {
        let strobe_cfg = self.router.engine().strobe_settings();

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Strobe Transport & Width").strong());
                ui.separator();
                ui.label("Dispatch:");
                for (mode, label) in [
                    (StrobeTransportMode::Waveform, "LIFX Waveform (103)"),
                    (StrobeTransportMode::ZoneFrames, "Zone Frames (510)"),
                ] {
                    if ui
                        .selectable_label(strobe_cfg.mode == mode, label)
                        .clicked()
                    {
                        self.dispatch(Action::SetStrobeMode(mode));
                    }
                }

                ui.separator();
                let mut flash_ms = strobe_cfg.flash_ms;
                if ui
                    .add(
                        egui::Slider::new(&mut flash_ms, MIN_STROBE_FLASH_MS..=MAX_STROBE_FLASH_MS)
                            .suffix(" ms")
                            .text("Flash Width"),
                    )
                    .changed()
                {
                    self.dispatch(Action::SetStrobeFlashMs(flash_ms));
                }
            });
        });
    }

    fn render_audio_panel(&mut self, ui: &mut egui::Ui, show_state: &ShowState) {
        let Some(audio_handle) = self.audio_handle.clone() else {
            return;
        };

        let audio_state = audio_handle.snapshot();
        let now = Instant::now();
        if show_state.audio.onset
            || audio_state
                .telemetry
                .last_analysis
                .as_ref()
                .is_some_and(|f| f.signals.onset)
        {
            self.last_onset_flash = Some(now);
        }
        let onset_lit = self
            .last_onset_flash
            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(140));

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Audio Capture & FFT Analyzer").strong());
                ui.separator();

                match &audio_state.status {
                    AudioCaptureStatus::Capturing {
                        device_name,
                        sample_rate_hz,
                        channels,
                        buffer_frames,
                    } => {
                        let buf_info = match buffer_frames {
                            Some(frames) => {
                                let ms = (*frames as f32 / (*sample_rate_hz).max(1) as f32) * 1000.0;
                                format!(", {frames} buf / {ms:.1} ms")
                            }
                            None => String::new(),
                        };
                        ui.colored_label(
                            Color32::from_rgb(90, 220, 120),
                            format!(
                                "● Capturing: {device_name} ({sample_rate_hz} Hz, {channels} ch{buf_info})"
                            ),
                        );
                    }
                    AudioCaptureStatus::Idle => {
                        ui.colored_label(
                            Color32::from_rgb(180, 180, 190),
                            "○ Idle (Select BlackHole / DDJ-400 input)",
                        );
                    }
                    AudioCaptureStatus::Error(msg) => {
                        ui.colored_label(
                            Color32::from_rgb(255, 110, 110),
                            format!("▲ Audio Error: {msg}"),
                        );
                    }
                }

                ui.separator();

                let selected_label = audio_state
                    .selected_device
                    .as_deref()
                    .unwrap_or("None / Off");
                egui::ComboBox::from_id_salt("audio_input_device_combo")
                    .selected_text(selected_label)
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(audio_state.selected_device.is_none(), "None / Off")
                            .clicked()
                        {
                            audio_handle.stop();
                        }
                        for dev in &audio_state.devices {
                            let label = if dev.is_default {
                                format!("{} (default)", dev.name)
                            } else {
                                dev.name.clone()
                            };
                            let selected =
                                audio_state.selected_device.as_deref() == Some(dev.name.as_str());
                            if ui.selectable_label(selected, label).clicked() {
                                audio_handle.select_device(Some(dev.name.clone()));
                            }
                        }
                    });

                if ui.button("Default").clicked() {
                    audio_handle.select_default_device();
                }
                if ui.button("Refresh").clicked() {
                    audio_handle.refresh_devices();
                }
                if matches!(audio_state.status, AudioCaptureStatus::Capturing { .. })
                    && ui.button("Stop").clicked()
                {
                    audio_handle.stop();
                }
            });

            ui.add_space(6.0);

            // Live Peak, Onset, and per-band FFT meters.
            ui.horizontal(|ui| {
                let onset_fill = if onset_lit {
                    Color32::from_rgb(255, 150, 45)
                } else {
                    Color32::from_rgb(45, 48, 56)
                };
                let onset_text_color = if onset_lit {
                    Color32::BLACK
                } else {
                    Color32::from_rgb(170, 175, 185)
                };
                let (onset_rect, _) = ui.allocate_exact_size(Vec2::new(68.0, 22.0), Sense::hover());
                ui.painter()
                    .rect_filled(onset_rect, CornerRadius::same(4), onset_fill);
                ui.painter().text(
                    onset_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "ONSET",
                    egui::FontId::proportional(12.0),
                    onset_text_color,
                );

                ui.add_space(6.0);
                let peak = show_state.audio.peak_level.clamp(0.0, 1.0);
                ui.label("Peak:");
                draw_level_meter(
                    ui,
                    Vec2::new(150.0, 18.0),
                    peak,
                    Color32::from_rgb(80, 210, 145),
                );
                ui.small(format!("{:.0}%", peak * 100.0));

                ui.separator();
                let ui_fps = if self.ui_frame_dt_ms > 0.1 {
                    1000.0 / self.ui_frame_dt_ms
                } else {
                    0.0
                };
                ui.small(format!(
                    "Hops: {} | Onsets: {} | Dropped: {} | CB: {} fr ({:.1} ms) | Q: {} | Eval: {} µs | UI: {:.0} FPS",
                    audio_state.telemetry.frames_analyzed,
                    audio_state.telemetry.onsets_detected,
                    audio_state.telemetry.dropped_samples,
                    audio_state.telemetry.actual_callback_frames,
                    audio_state.telemetry.callback_interval_ms,
                    audio_state.telemetry.ringbuf_queued_samples,
                    audio_state.telemetry.eval_time_us,
                    ui_fps,
                ));
            });

            ui.add_space(6.0);

            let bands = &audio_state.config.bands;
            if !bands.is_empty() {
                ui.columns(bands.len().min(6), |cols| {
                    for (idx, band) in bands.iter().enumerate() {
                        let col_ui = &mut cols[idx % cols.len()];
                        let energy = show_state
                            .audio
                            .band_energies
                            .get(idx)
                            .copied()
                            .unwrap_or(0.0)
                            .clamp(0.0, 1.0);
                        let (raw_energy, agc_env) = audio_state
                            .telemetry
                            .last_analysis
                            .as_ref()
                            .map_or((0.0, 0.0), |f| {
                                (
                                    f.raw_band_energies.get(idx).copied().unwrap_or(0.0),
                                    f.agc_envelopes.get(idx).copied().unwrap_or(0.0),
                                )
                            });

                        col_ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&band.name).strong());
                                ui.small(format!(
                                    "{:.0}-{:.0} Hz",
                                    band.f_min_hz, band.f_max_hz
                                ));
                            });
                            let meter_w = ui.available_width().max(80.0);
                            draw_level_meter(
                                ui,
                                Vec2::new(meter_w, 16.0),
                                energy,
                                Color32::from_rgb(75, 175, 255),
                            );
                            ui.small(format!(
                                "Norm: {:.0}%  (raw {:.4}, agc {:.4})",
                                energy * 100.0,
                                raw_energy,
                                agc_env,
                            ));
                        });
                    }
                });
            }

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let is_split_active =
                    show_state.active_scene_id.as_deref() == Some(AUDIO_BAND_SPLIT_SCENE_ID);
                if ui
                    .selectable_label(is_split_active, "Show 3-Band Split on Strip")
                    .clicked()
                {
                    self.dispatch(Action::ActivateScene(AUDIO_BAND_SPLIT_SCENE_ID.to_owned()));
                }
                ui.separator();
                ui.label("Section Hues:");
                let mut hues_changed = false;
                for (idx, hue) in self.band_split_hues.iter_mut().enumerate() {
                    let swatch = hsbk_to_color32(Hsbk::from_normalized(*hue, 1.0, 1.0, 3500));
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(14.0, 14.0), Sense::hover());
                    ui.painter().rect_filled(rect, CornerRadius::same(3), swatch);
                    let label = bands.get(idx).map_or("Band", |b| b.name.as_str());
                    hues_changed |= ui
                        .add(
                            egui::DragValue::new(hue)
                                .range(0.0..=359.0)
                                .speed(1.5)
                                .prefix(format!("{label}: "))
                                .suffix("°"),
                        )
                        .changed();
                }
                if hues_changed {
                    self.router.engine().register_scene(Box::new(BandSplitScene::new(
                        AUDIO_BAND_SPLIT_SCENE_ID,
                        self.band_split_hues.to_vec(),
                    )));
                    self.router.engine().register_scene(Box::new(
                        BandSplitScene::new(
                            MUSIC_MANUAL_SCENE_ID,
                            self.band_split_hues.to_vec(),
                        )
                        .with_ignore_phrases(true),
                    ));
                }
            });

            ui.add_space(4.0);
            egui::CollapsingHeader::new("Audio DSP Tuning (Smoothing / AGC / Onset / Bands)")
                .default_open(false)
                .show(ui, |ui| {
                    let mut cfg = audio_state.config.clone();
                    let mut changed = false;

                    ui.horizontal_wrapped(|ui| {
                        ui.label("FFT Size:");
                        for size in [512usize, 1024, 2048] {
                            if ui
                                .selectable_label(cfg.fft_size == size, format!("{size}"))
                                .clicked()
                            {
                                cfg.fft_size = size;
                                if cfg.hop_size > cfg.fft_size {
                                    cfg.hop_size = cfg.fft_size / 4;
                                }
                                changed = true;
                            }
                        }
                        ui.separator();
                        ui.label("Hop Size:");
                        for hop in [128usize, 256, 512] {
                            if hop <= cfg.fft_size
                                && ui
                                    .selectable_label(cfg.hop_size == hop, format!("{hop}"))
                                    .clicked()
                            {
                                cfg.hop_size = hop;
                                changed = true;
                            }
                        }
                    });

                    ui.horizontal_wrapped(|ui| {
                        changed |= ui.checkbox(&mut cfg.agc.enabled, "Rolling AGC").changed();
                        if cfg.agc.enabled {
                            if ui
                                .selectable_label(cfg.agc.mode == AgcMode::PerBand, "Per-Band AGC")
                                .clicked()
                            {
                                cfg.agc.mode = AgcMode::PerBand;
                                changed = true;
                            }
                            if ui
                                .selectable_label(cfg.agc.mode == AgcMode::Global, "Global AGC")
                                .clicked()
                            {
                                cfg.agc.mode = AgcMode::Global;
                                changed = true;
                            }
                            changed |= ui
                                .checkbox(&mut cfg.agc.hold_on_silence, "Hold on Silence")
                                .changed();
                            changed |= ui
                                .add(
                                    egui::Slider::new(&mut cfg.agc.attack_ms, 20.0..=2000.0)
                                        .text("AGC Attack ms"),
                                )
                                .changed();
                            changed |= ui
                                .add(
                                    egui::Slider::new(&mut cfg.agc.release_ms, 500.0..=60_000.0)
                                        .text("AGC Release ms"),
                                )
                                .changed();
                            changed |= ui
                                .add(
                                    egui::Slider::new(&mut cfg.agc.min_floor, 0.00005..=0.05)
                                        .logarithmic(true)
                                        .text("Noise Floor"),
                                )
                                .changed();
                        } else {
                            changed |= ui
                                .add(
                                    egui::Slider::new(&mut cfg.agc.manual_gain, 0.1..=10.0)
                                        .text("Manual Gain"),
                                )
                                .changed();
                        }
                    });

                    ui.horizontal_wrapped(|ui| {
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut cfg.band_smoothing.attack_ms, 0.0..=300.0)
                                    .text("Smooth Attack ms"),
                            )
                            .changed();
                    });

                    ui.horizontal_wrapped(|ui| {
                        changed |= ui.checkbox(&mut cfg.onset.enabled, "Onset Detection").changed();
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut cfg.onset.threshold_multiplier, 1.0..=4.0)
                                    .text("Onset Mult"),
                            )
                            .changed();
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut cfg.onset.cooldown_ms, 20.0..=300.0)
                                    .text("Cooldown ms"),
                            )
                            .changed();
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut cfg.onset.min_flux_delta, 0.0002..=0.02)
                                    .logarithmic(true)
                                    .text("Min Flux"),
                            )
                            .changed();
                    });

                    ui.separator();
                    let mut remove_band: Option<usize> = None;
                    let band_len = cfg.bands.len();
                    for (idx, band) in cfg.bands.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(format!("Band {idx}:"));
                            changed |= ui
                                .add(egui::TextEdit::singleline(&mut band.name).desired_width(80.0))
                                .changed();
                            changed |= ui
                                .add(
                                    egui::DragValue::new(&mut band.f_min_hz)
                                        .range(0.0..=20_000.0)
                                        .speed(5.0)
                                        .suffix(" Hz min"),
                                )
                                .changed();
                            changed |= ui
                                .add(
                                    egui::DragValue::new(&mut band.f_max_hz)
                                        .range(band.f_min_hz..=24_000.0)
                                        .speed(10.0)
                                        .suffix(" Hz max"),
                                )
                                .changed();
                            if band_len > 1 && ui.small_button("×").clicked() {
                                remove_band = Some(idx);
                            }
                        });
                    }
                    if let Some(idx) = remove_band {
                        cfg.bands.remove(idx);
                        changed = true;
                    }

                    ui.horizontal(|ui| {
                        ui.label("Add Band:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_band_name)
                                .desired_width(80.0)
                                .hint_text("Name"),
                        );
                        ui.add(
                            egui::DragValue::new(&mut self.new_band_min_hz)
                                .range(0.0..=20_000.0)
                                .speed(5.0)
                                .suffix(" Hz"),
                        );
                        ui.add(
                            egui::DragValue::new(&mut self.new_band_max_hz)
                                .range(self.new_band_min_hz..=24_000.0)
                                .speed(10.0)
                                .suffix(" Hz"),
                        );
                        if ui.button("Add").clicked() && !self.new_band_name.trim().is_empty() {
                            cfg.bands.push(FrequencyBand::new(
                                self.new_band_name.trim(),
                                self.new_band_min_hz,
                                self.new_band_max_hz.max(self.new_band_min_hz),
                            ));
                            self.new_band_name.clear();
                            changed = true;
                        }
                    });

                    if changed {
                        audio_handle.update_config(cfg);
                    }
                });
        });
    }

    fn render_midi_panel(&mut self, ui: &mut egui::Ui) {
        let Some(midi) = self.midi_handle.clone() else {
            return;
        };
        let state = midi.snapshot();
        let map_snapshot = self.router.midimap_snapshot();

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("CoreMIDI / Pioneer DDJ-400").strong());
                ui.separator();
                let (status_text, status_color) = match &state.status {
                    MidiConnectionStatus::Connected { port_name } => (
                        format!("Connected: {port_name}"),
                        Color32::from_rgb(95, 220, 125),
                    ),
                    MidiConnectionStatus::Searching => (
                        "Searching for DDJ-400...".to_owned(),
                        Color32::from_rgb(235, 190, 80),
                    ),
                    MidiConnectionStatus::Disconnected => {
                        ("Disconnected".to_owned(), Color32::from_rgb(160, 160, 175))
                    }
                    MidiConnectionStatus::Error(err) => {
                        (format!("Error: {err}"), Color32::from_rgb(235, 95, 95))
                    }
                };
                ui.colored_label(status_color, status_text);
            });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("MIDI Port:");
                let selected_label = state
                    .preferred_port
                    .as_deref()
                    .unwrap_or("Auto (DDJ-400 / Pioneer)");
                egui::ComboBox::from_id_salt("midi_port_combo")
                    .selected_text(selected_label)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                state.preferred_port.is_none(),
                                "Auto (DDJ-400 / Pioneer)",
                            )
                            .clicked()
                        {
                            midi.select_port(None);
                        }
                        for port in &state.available_ports {
                            let is_sel = state.preferred_port.as_deref() == Some(port.as_str());
                            if ui.selectable_label(is_sel, port).clicked() {
                                midi.select_port(Some(port.clone()));
                            }
                        }
                    });

                if ui.button("Refresh / Reconnect").clicked() {
                    midi.refresh_and_reconnect();
                }

                if ui.button("Reset DDJ-400 Sampler Preset").clicked() {
                    match self.router.replace_midimap(MidiMap::ddj400_sampler_preset()) {
                        Ok(_) => self.last_error = None,
                        Err(err) => self.last_error = Some(err.to_string()),
                    }
                }
            });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.small(format!(
                    "RX: {} (Notes: {}/{}, CC: {}, Ignored: {}, Reconnects: {})",
                    state.telemetry.messages_received,
                    state.telemetry.note_on_count,
                    state.telemetry.note_off_count,
                    state.telemetry.cc_count,
                    state.telemetry.ignored_messages,
                    state.telemetry.reconnect_count,
                ));
                if let Some(last) = &state.last_event {
                    ui.separator();
                    ui.small(format!("Last: {}", last.summary));
                }
            });

            ui.small(
                "DDJ-400 Sampler Top Row (Deck 1 Ch8 / Deck 2 Ch10): Pad 1 (0x30) = Hold Dark | Pad 2 (0x31) = Strobe 1/4 | Pad 3 (0x32) = Strobe 1/6 | Pad 4 (0x33) = Strobe 1/8",
            );

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("MIDI Learn:").strong());
                if let Some(armed) = &state.learn_armed {
                    ui.colored_label(
                        Color32::from_rgb(245, 200, 75),
                        format!("Listening for `{}` — press a pad or move a fader...", armed.label()),
                    );
                    if ui.button("Cancel").clicked() {
                        midi.cancel_learn();
                    }
                } else {
                    if ui.button("Hold Dark").clicked() {
                        midi.start_learn(MidiLearnTarget::NoteMomentary {
                            label: "Hold Dark".to_owned(),
                            press: Action::SetSceneDark(true),
                            release: Action::SetSceneDark(false),
                        });
                    }
                    if ui.button("Strobe 1/4").clicked() {
                        midi.start_learn(MidiLearnTarget::NoteMomentary {
                            label: "Strobe 1/4".to_owned(),
                            press: Action::SetStrobe(Some(StrobeDivision::HalfBeat)),
                            release: Action::SetStrobe(None),
                        });
                    }
                    if ui.button("Strobe 1/6").clicked() {
                        midi.start_learn(MidiLearnTarget::NoteMomentary {
                            label: "Strobe 1/6".to_owned(),
                            press: Action::SetStrobe(Some(StrobeDivision::ThirdBeat)),
                            release: Action::SetStrobe(None),
                        });
                    }
                    if ui.button("Strobe 1/8").clicked() {
                        midi.start_learn(MidiLearnTarget::NoteMomentary {
                            label: "Strobe 1/8".to_owned(),
                            press: Action::SetStrobe(Some(StrobeDivision::QuarterBeat)),
                            release: Action::SetStrobe(None),
                        });
                    }
                    if ui.button("Strobe Flash").clicked() {
                        midi.start_learn(MidiLearnTarget::NoteTrigger {
                            label: "Strobe Flash".to_owned(),
                            action: Action::TriggerStrobeFlash,
                        });
                    }
                    if ui.button("Tap Tempo").clicked() {
                        midi.start_learn(MidiLearnTarget::NoteTrigger {
                            label: "Tap Tempo".to_owned(),
                            action: Action::TapTempo,
                        });
                    }
                    if ui.button("Blackout").clicked() {
                        midi.start_learn(MidiLearnTarget::NoteTrigger {
                            label: "Toggle Blackout".to_owned(),
                            action: Action::ToggleBlackout,
                        });
                    }
                    if ui.button("Master Dimmer CC").clicked() {
                        midi.start_learn(MidiLearnTarget::CcContinuous {
                            label: "Master Dimmer".to_owned(),
                            target: ContinuousTarget::MasterBrightness { min: 0.0, max: 1.0 },
                        });
                    }
                    if ui.button("Manual BPM CC").clicked() {
                        midi.start_learn(MidiLearnTarget::CcContinuous {
                            label: "Manual BPM".to_owned(),
                            target: ContinuousTarget::Bpm {
                                min_bpm: 80.0,
                                max_bpm: 160.0,
                            },
                        });
                    }
                }
            });

            if let Some(msg) = &state.last_learn_result {
                ui.colored_label(Color32::from_rgb(130, 215, 255), msg);
            }

            egui::CollapsingHeader::new(format!(
                "MIDI Bindings ({} notes, {} CCs)",
                map_snapshot.notes.len(),
                map_snapshot.ccs.len()
            ))
            .default_open(false)
            .show(ui, |ui| {
                for (key, binding) in &map_snapshot.notes {
                    ui.horizontal(|ui| {
                        ui.small(format!("{key} -> {binding:?}"));
                        if ui.small_button("Unbind").clicked() {
                            self.router.unbind_midi_note(key);
                        }
                    });
                }
                for (key, target) in &map_snapshot.ccs {
                    ui.horizontal(|ui| {
                        ui.small(format!("{key} -> {target:?}"));
                        if ui.small_button("Unbind").clicked() {
                            self.router.unbind_midi_cc(key);
                        }
                    });
                }
            });
        });
    }

    fn render_authoring_sandbox(&mut self, ui: &mut egui::Ui, show_state: &ShowState) {
        egui::CollapsingHeader::new("Custom Scene / Override / Pad Configurator")
            .default_open(false)
            .show(ui, |ui| {
                if !self.pads.is_empty() {
                    ui.label(RichText::new("Configured Trigger Pads").strong());
                    self.render_trigger_pads(ui, show_state, true, 28.0);
                    ui.separator();
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("Scene ID:");
                    ui.add(egui::TextEdit::singleline(&mut self.custom_scene_id).desired_width(110.0));
                    ui.add(egui::Slider::new(&mut self.custom_hue, 0.0..=359.9).text("Hue°"));
                    ui.add(egui::Slider::new(&mut self.custom_sat, 0.0..=1.0).text("Sat"));
                    ui.add(egui::Slider::new(&mut self.custom_bri, 0.0..=1.0).text("Bri"));
                    ui.add(egui::Slider::new(&mut self.custom_kelvin, 1500..=9000).text("K"));

                    let color = Hsbk::from_normalized(
                        self.custom_hue,
                        self.custom_sat,
                        self.custom_bri,
                        self.custom_kelvin,
                    );
                    if ui.button("Register & Activate Scene").clicked()
                        && !self.custom_scene_id.trim().is_empty()
                    {
                        let id = self.custom_scene_id.trim().to_owned();
                        self.router
                            .engine()
                            .register_scene(Box::new(SolidTestScene::new(id.clone(), color)));
                        self.dispatch(Action::ActivateScene(id));
                    }
                });

                ui.separator();

                ui.horizontal_wrapped(|ui| {
                    ui.label("Override ID:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.custom_override_id).desired_width(110.0),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.custom_override_priority)
                            .prefix("Priority "),
                    );
                    let color = Hsbk::from_normalized(
                        self.custom_hue,
                        self.custom_sat,
                        self.custom_bri,
                        self.custom_kelvin,
                    );
                    if ui.button("Register Override (uses HSBK above)").clicked()
                        && !self.custom_override_id.trim().is_empty()
                    {
                        let id = self.custom_override_id.trim().to_owned();
                        self.router.engine().register_override(OverrideSlot::new(
                            self.custom_override_priority,
                            Box::new(FnEffect::new(id, move |_ctx, zones| {
                                *zones = [color; ZONE_COUNT];
                            })),
                        ));
                    }
                });

                ui.separator();

                ui.horizontal_wrapped(|ui| {
                    ui.label("New Pad Label:");
                    ui.add(egui::TextEdit::singleline(&mut self.new_pad_label).desired_width(110.0));
                    ui.label("Override ID:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_pad_override_id)
                            .desired_width(110.0),
                    );
                    ui.checkbox(&mut self.new_pad_momentary, "Momentary");
                    ui.label("Key:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_pad_key)
                            .desired_width(80.0)
                            .hint_text("e.g. F1"),
                    );
                    if ui.button("Add Pad").clicked()
                        && !self.new_pad_label.trim().is_empty()
                        && !self.new_pad_override_id.trim().is_empty()
                    {
                        let label = self.new_pad_label.trim().to_owned();
                        let oid = self.new_pad_override_id.trim().to_owned();
                        let hint = if self.new_pad_key.trim().is_empty() {
                            None
                        } else if let Ok(chord) = KeyChord::from_str(self.new_pad_key.trim()) {
                            let binding = if self.new_pad_momentary {
                                KeyBinding::momentary_override(oid.clone())
                            } else {
                                KeyBinding::trigger(Action::ToggleOverride(oid.clone()))
                            };
                            self.router.bind_key(chord, binding);
                            Some(chord.to_string())
                        } else {
                            None
                        };

                        let pad = if self.new_pad_momentary {
                            TriggerPad::momentary_override(label, oid, hint.as_deref())
                        } else {
                            TriggerPad::toggle_override(label, oid, hint.as_deref())
                        };
                        self.pads.push(pad);
                        self.new_pad_label.clear();
                    }
                });
            });
    }

    fn render_telemetry_footer(&self, ui: &mut egui::Ui, pacer: &crate::lifx::PacerTelemetry) {
        let engine_stats = self.router.engine().telemetry();
        let router_stats = self.router.telemetry();

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Pacer Telemetry:").strong());
                ui.label(format!("FPS: {:.1}", pacer.actual_fps));
                ui.separator();
                ui.label(format!("Sent: {}", pacer.sent_frames));
                ui.separator();
                ui.label(format!("Priority: {}", pacer.priority_dispatches));
                ui.separator();
                ui.label(format!("Dropped/Coalesced: {}", pacer.dropped_or_coalesced_frames()));
                ui.separator();
                ui.label(format!("Dup Skipped: {}", pacer.skipped_duplicate_frames));
                ui.separator();
                ui.label(format!("Errors: {}", pacer.send_errors));
                ui.separator();
                ui.label(format!(
                    "Queue Latency (last / avg / max): {} / {} / {}",
                    fmt_duration_opt(pacer.last_queue_latency),
                    fmt_duration_opt(pacer.avg_queue_latency),
                    fmt_duration_opt(pacer.max_queue_latency),
                ));
            });

            ui.horizontal_wrapped(|ui| {
                ui.small(format!(
                    "Engine ticks: {} | Beats: {} | Bars: {} | Overrides: {} || Router actions: {} (priority: {}, keys: {}, hooks: {})",
                    engine_stats.rendered_frames,
                    engine_stats.beat_crossings,
                    engine_stats.bar_crossings,
                    engine_stats.override_dispatches,
                    router_stats.dispatched_actions,
                    router_stats.priority_actions,
                    router_stats.key_events_processed,
                    router_stats.hook_actions_triggered,
                ));
            });

            egui::CollapsingHeader::new("Keyboard Bindings")
                .default_open(false)
                .show(ui, |ui| {
                    let map = self.router.keymap_snapshot();
                    for entry in map.entries() {
                        ui.small(format!("{} -> {:?}", entry.chord, entry.binding));
                    }
                });
        });
    }
}

fn draw_level_meter(ui: &mut egui::Ui, size: Vec2, level: f32, fill: Color32) {
    let clamped = level.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(24, 26, 32));
    if clamped > 0.001 {
        let filled = egui::Rect::from_min_size(
            rect.min,
            Vec2::new(rect.width() * clamped, rect.height()),
        );
        let bar_color = if clamped > 0.9 {
            Color32::from_rgb(255, 110, 80)
        } else {
            fill
        };
        painter.rect_filled(filled, CornerRadius::same(3), bar_color);
    }
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0, Color32::from_rgb(55, 58, 68)),
        egui::StrokeKind::Inside,
    );
}

fn fmt_duration_opt(d: Option<Duration>) -> String {
    match d {
        Some(dur) if dur.as_micros() < 1000 => format!("{} µs", dur.as_micros()),
        Some(dur) => format!("{:.2} ms", dur.as_secs_f64() * 1000.0),
        None => "-".to_owned(),
    }
}
