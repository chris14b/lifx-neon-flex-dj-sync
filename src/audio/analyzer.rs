//! Windowed FFT frequency-band energy, smoothing, rolling AGC, and spectral-flux onset analyzer.
//!
//! Designed for zero-allocation steady-state execution on the audio analysis thread and
//! deterministic offline unit testing with synthetic signals.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};

use crate::error::{LightsError, Result};
use crate::types::AudioSignals;

/// Default FFT window length in samples (~21.3 ms at 48 kHz; ~10.7 ms window-center lag).
pub const DEFAULT_FFT_SIZE: usize = 1024;

/// Default hop size in samples (~5.3 ms at 48 kHz; ~187.5 Hz analysis rate, 75% overlap).
pub const DEFAULT_HOP_SIZE: usize = 256;

/// Default sample rate assumed before a live audio stream attaches.
pub const DEFAULT_SAMPLE_RATE_HZ: f32 = 48_000.0;

/// User-defined frequency band `[f_min_hz, f_max_hz]` aggregated from FFT bins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrequencyBand {
    /// Human-readable band name (e.g., `"Low"`, `"Mid"`, `"High"`).
    pub name: String,
    /// Lower frequency bound in Hz (inclusive).
    pub f_min_hz: f32,
    /// Upper frequency bound in Hz (inclusive).
    pub f_max_hz: f32,
}

impl FrequencyBand {
    /// Creates a new [`FrequencyBand`] over `[f_min_hz, f_max_hz]`.
    #[must_use]
    pub fn new(name: impl Into<String>, f_min_hz: f32, f_max_hz: f32) -> Self {
        Self {
            name: name.into(),
            f_min_hz,
            f_max_hz,
        }
    }
}

/// Default Pioneer DJ-oriented 3-band split (`Low`, `Mid`, `High`).
#[must_use]
pub fn default_frequency_bands() -> Vec<FrequencyBand> {
    vec![
        FrequencyBand::new("Low", 20.0, 200.0),
        FrequencyBand::new("Mid", 200.0, 2500.0),
        FrequencyBand::new("High", 2500.0, 16_000.0),
    ]
}

/// Exponential attack/release envelope smoothing configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmoothingConfig {
    /// Attack time constant in milliseconds (rising edge).
    pub attack_ms: f32,
    /// Release time constant in milliseconds (falling edge).
    pub release_ms: f32,
}

impl Default for SmoothingConfig {
    fn default() -> Self {
        Self {
            attack_ms: 0.0,
            release_ms: 420.0,
        }
    }
}

/// Normalization strategy for rolling automatic gain control (AGC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgcMode {
    /// Each frequency band maintains its own rolling reference envelope so high-frequency
    /// percussion and sub-bass both span `[0.0, 1.0]` despite `1/f` spectral rolloff.
    #[default]
    PerBand,
    /// All bands share a single global rolling reference envelope, preserving inter-band ratios.
    Global,
}

/// Rolling automatic gain control (AGC) configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgcConfig {
    /// Enables rolling peak-tracking AGC. When `false`, `manual_gain` is used instead.
    pub enabled: bool,
    /// Per-band vs global reference tracking.
    pub mode: AgcMode,
    /// Fast upward adaptation time constant (ms) when louder audio arrives.
    pub attack_ms: f32,
    /// Slow downward decay time constant (ms) during quiet sections or track changes.
    pub release_ms: f32,
    /// Minimum reference floor preventing silence/noise from being amplified to `1.0`.
    pub min_floor: f32,
    /// When `true`, pauses AGC downward decay during silence (`raw <= min_floor`) so paused
    /// playback does not reset gain back down to the noise floor.
    pub hold_on_silence: bool,
    /// Fixed linear gain multiplier applied when `enabled == false`.
    pub manual_gain: f32,
}

impl Default for AgcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: AgcMode::PerBand,
            attack_ms: 120.0,
            release_ms: 15_000.0,
            min_floor: 0.0008,
            hold_on_silence: true,
            manual_gain: 1.0,
        }
    }
}

/// Spectral-flux onset detection configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnsetConfig {
    /// Enables spectral-flux onset detection.
    pub enabled: bool,
    /// Lower frequency bound (Hz) included in spectral flux calculation.
    pub f_min_hz: f32,
    /// Upper frequency bound (Hz) included in spectral flux calculation.
    pub f_max_hz: f32,
    /// Number of past hop frames used to estimate the local median flux baseline.
    pub history_frames: usize,
    /// Adaptive threshold multiplier applied to the local median flux (`median * mult + min_delta`).
    pub threshold_multiplier: f32,
    /// Minimum flux above baseline required to trigger an onset (prevents noise-floor triggers).
    pub min_flux_delta: f32,
    /// Minimum refractory period between consecutive onset triggers in milliseconds.
    pub cooldown_ms: f32,
}

impl Default for OnsetConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            f_min_hz: 20.0,
            f_max_hz: 16_000.0,
            history_frames: 24,
            threshold_multiplier: 1.8,
            min_flux_delta: 0.002,
            cooldown_ms: 80.0,
        }
    }
}

/// Complete configuration for [`FftAnalyzer`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioAnalyzerConfig {
    /// Input audio sample rate in Hz.
    pub sample_rate_hz: f32,
    /// FFT window length in samples (must be `>= 64` and even).
    pub fft_size: usize,
    /// Hop length in samples between consecutive FFT evaluations (`1..=fft_size`).
    pub hop_size: usize,
    /// User-defined frequency bands `[f_min_hz, f_max_hz]`.
    pub bands: Vec<FrequencyBand>,
    /// Attack/release smoothing applied to AGC-normalized band energies.
    pub band_smoothing: SmoothingConfig,
    /// Attack/release smoothing applied to AGC-normalized overall peak level.
    pub peak_smoothing: SmoothingConfig,
    /// Rolling automatic gain control parameters.
    pub agc: AgcConfig,
    /// Spectral-flux onset detection parameters.
    pub onset: OnsetConfig,
}

impl Default for AudioAnalyzerConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: DEFAULT_SAMPLE_RATE_HZ,
            fft_size: DEFAULT_FFT_SIZE,
            hop_size: DEFAULT_HOP_SIZE,
            bands: default_frequency_bands(),
            band_smoothing: SmoothingConfig::default(),
            peak_smoothing: SmoothingConfig {
                attack_ms: 0.0,
                release_ms: 420.0,
            },
            agc: AgcConfig::default(),
            onset: OnsetConfig::default(),
        }
    }
}

impl AudioAnalyzerConfig {
    /// Validates all FFT, band, smoothing, AGC, and onset parameters.
    pub fn validate(&self) -> Result<()> {
        if !self.sample_rate_hz.is_finite() || self.sample_rate_hz < 1000.0 {
            return Err(LightsError::InvalidInput(format!(
                "audio sample_rate_hz must be finite and >= 1000 Hz (got {})",
                self.sample_rate_hz
            )));
        }
        if self.fft_size < 64 || !self.fft_size.is_multiple_of(2) {
            return Err(LightsError::InvalidInput(format!(
                "audio fft_size must be an even integer >= 64 (got {})",
                self.fft_size
            )));
        }
        if self.hop_size == 0 || self.hop_size > self.fft_size {
            return Err(LightsError::InvalidInput(format!(
                "audio hop_size must be in 1..={} (got {})",
                self.fft_size, self.hop_size
            )));
        }
        for (idx, band) in self.bands.iter().enumerate() {
            if !band.f_min_hz.is_finite()
                || !band.f_max_hz.is_finite()
                || band.f_min_hz < 0.0
                || band.f_max_hz < band.f_min_hz
            {
                return Err(LightsError::InvalidInput(format!(
                    "invalid frequency band {idx} (`{}`): [{}, {}] Hz",
                    band.name, band.f_min_hz, band.f_max_hz
                )));
            }
        }
        if !self.agc.min_floor.is_finite() || self.agc.min_floor <= 0.0 {
            return Err(LightsError::InvalidInput(format!(
                "audio agc.min_floor must be finite and > 0 (got {})",
                self.agc.min_floor
            )));
        }
        if !self.onset.f_min_hz.is_finite()
            || !self.onset.f_max_hz.is_finite()
            || self.onset.f_min_hz < 0.0
            || self.onset.f_max_hz < self.onset.f_min_hz
        {
            return Err(LightsError::InvalidInput(format!(
                "invalid onset frequency range [{}, {}] Hz",
                self.onset.f_min_hz, self.onset.f_max_hz
            )));
        }
        if self.onset.history_frames == 0 {
            return Err(LightsError::InvalidInput(
                "audio onset.history_frames must be >= 1".to_owned(),
            ));
        }
        Ok(())
    }

    /// Wall-clock time per FFT hop in seconds.
    #[must_use]
    pub fn hop_duration_secs(&self) -> f32 {
        (self.hop_size as f32) / self.sample_rate_hz.max(1.0)
    }
}

/// Diagnostic and output frame emitted on each completed FFT hop.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AudioAnalysisFrame {
    /// Normalized signals forwarded into [`ShowState::audio`](crate::types::ShowState::audio).
    pub signals: AudioSignals,
    /// Unsmoothed, pre-AGC Parseval-RMS band energies.
    pub raw_band_energies: Vec<f32>,
    /// Current rolling AGC reference envelope per band.
    pub agc_envelopes: Vec<f32>,
    /// Half-wave rectified spectral flux computed on this hop.
    pub spectral_flux: f32,
    /// Adaptive onset threshold evaluated on this hop.
    pub onset_threshold: f32,
}

#[derive(Debug, Clone, Copy)]
struct BinRange {
    start_bin: usize,
    end_bin: usize,
}

#[derive(Debug, Clone)]
struct RollingAgc {
    envelope: f32,
}

impl RollingAgc {
    fn new(min_floor: f32) -> Self {
        Self {
            envelope: sanitize_floor(min_floor),
        }
    }

    fn reset(&mut self, min_floor: f32) {
        self.envelope = sanitize_floor(min_floor);
    }

    fn step(&mut self, raw: f32, dt_secs: f32, cfg: &AgcConfig) -> f32 {
        let x = sanitize_nonneg(raw);
        if !cfg.enabled {
            let gain = if cfg.manual_gain.is_finite() {
                cfg.manual_gain.max(0.0)
            } else {
                1.0
            };
            return (x * gain).clamp(0.0, 1.0);
        }

        let floor = sanitize_floor(cfg.min_floor);
        if x > self.envelope {
            let alpha = ema_coeff(dt_secs, cfg.attack_ms);
            self.envelope = (self.envelope + alpha * (x - self.envelope)).max(floor);
        } else if !(cfg.hold_on_silence && x <= floor) {
            let alpha = ema_coeff(dt_secs, cfg.release_ms);
            self.envelope = (self.envelope + alpha * (x - self.envelope)).max(floor);
        }
        if !self.envelope.is_finite() {
            self.envelope = floor;
        }
        (x / self.envelope).clamp(0.0, 1.0)
    }
}

/// Fast 1-pole attack with smooth 2-pole cascaded release for low-lag beat hits and
/// flicker-free LED decay.
#[derive(Debug, Clone, Copy, Default)]
struct AttackReleaseFilter {
    stage1: f32,
    stage2: f32,
}

impl AttackReleaseFilter {
    fn reset(&mut self) {
        self.stage1 = 0.0;
        self.stage2 = 0.0;
    }

    fn step(&mut self, input: f32, dt_secs: f32, cfg: SmoothingConfig) -> f32 {
        let x = sanitize_nonneg(input);
        if x > self.stage1 {
            let alpha = ema_coeff(dt_secs, cfg.attack_ms);
            self.stage1 += alpha * (x - self.stage1);
            if self.stage1 > self.stage2 {
                self.stage2 += alpha * (self.stage1 - self.stage2);
            }
        } else {
            let alpha1 = ema_coeff(dt_secs, cfg.release_ms * 0.5);
            self.stage1 += alpha1 * (x - self.stage1);
            let tau2_ms = if self.stage1 > self.stage2 {
                cfg.attack_ms
            } else {
                cfg.release_ms * 0.5
            };
            let alpha2 = ema_coeff(dt_secs, tau2_ms);
            self.stage2 += alpha2 * (self.stage1 - self.stage2);
        }
        if !self.stage1.is_finite() {
            self.stage1 = 0.0;
        }
        if !self.stage2.is_finite() {
            self.stage2 = 0.0;
        }
        self.stage2.clamp(0.0, 1.0)
    }
}

/// Real-time windowed FFT analyzer producing normalized band energies, peak level, and onsets.
pub struct FftAnalyzer {
    config: AudioAnalyzerConfig,
    fft: Arc<dyn Fft<f32>>,
    hann_window: Vec<f32>,
    parseval_energy_scale: f32,
    mag_scale: f32,
    band_ranges: Vec<BinRange>,
    onset_range: BinRange,

    sample_ring: Vec<f32>,
    ring_write_idx: usize,
    samples_since_hop: usize,
    hop_peak_raw: f32,

    fft_buf: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,
    magnitudes: Vec<f32>,
    prev_magnitudes: Vec<f32>,
    has_prev_frame: bool,

    band_agcs: Vec<RollingAgc>,
    global_agc: RollingAgc,
    peak_agc: RollingAgc,
    band_smoothers: Vec<AttackReleaseFilter>,
    peak_smoother: AttackReleaseFilter,

    flux_history: VecDeque<f32>,
    median_scratch: Vec<f32>,
    cooldown_remaining_secs: f32,

    frame_scratch: AudioAnalysisFrame,
}

impl std::fmt::Debug for FftAnalyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FftAnalyzer")
            .field("config", &self.config)
            .field("band_ranges", &self.band_ranges)
            .field("ring_write_idx", &self.ring_write_idx)
            .field("samples_since_hop", &self.samples_since_hop)
            .finish_non_exhaustive()
    }
}

impl FftAnalyzer {
    /// Builds a new [`FftAnalyzer`] and pre-allocates all FFT, window, and DSP scratch buffers.
    pub fn new(config: AudioAnalyzerConfig) -> Result<Self> {
        config.validate()?;
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(config.fft_size);
        let scratch_len = fft.get_inplace_scratch_len();
        let half_bins = config.fft_size / 2;

        let hann_window = build_hann_window(config.fft_size);
        let window_sum: f32 = hann_window.iter().sum();
        let window_sq_sum: f32 = hann_window.iter().map(|w| w * w).sum();
        let mag_scale = if window_sum > 0.0 {
            2.0 / window_sum
        } else {
            1.0
        };
        // Parseval scaling so a unit-amplitude sine wave inside a band yields raw energy ~= 1.0
        // regardless of FFT size or band bin width.
        let parseval_energy_scale = if window_sq_sum > 0.0 {
            4.0 / (config.fft_size as f32 * window_sq_sum)
        } else {
            1.0
        };

        let band_ranges = build_band_ranges(&config);
        let onset_range =
            freq_range_to_bins(config.onset.f_min_hz, config.onset.f_max_hz, &config);

        let band_count = config.bands.len();
        let floor = config.agc.min_floor;

        let frame_scratch = AudioAnalysisFrame {
            signals: AudioSignals {
                band_energies: vec![0.0; band_count],
                onset: false,
                peak_level: 0.0,
            },
            raw_band_energies: vec![0.0; band_count],
            agc_envelopes: vec![sanitize_floor(floor); band_count],
            spectral_flux: 0.0,
            onset_threshold: 0.0,
        };

        Ok(Self {
            fft,
            hann_window,
            parseval_energy_scale,
            mag_scale,
            band_ranges,
            onset_range,
            sample_ring: vec![0.0; config.fft_size],
            ring_write_idx: 0,
            samples_since_hop: 0,
            hop_peak_raw: 0.0,
            fft_buf: vec![Complex::new(0.0, 0.0); config.fft_size],
            fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            magnitudes: vec![0.0; half_bins + 1],
            prev_magnitudes: vec![0.0; half_bins + 1],
            has_prev_frame: false,
            band_agcs: vec![RollingAgc::new(floor); band_count],
            global_agc: RollingAgc::new(floor),
            peak_agc: RollingAgc::new(floor),
            band_smoothers: vec![AttackReleaseFilter::default(); band_count],
            peak_smoother: AttackReleaseFilter::default(),
            flux_history: VecDeque::with_capacity(config.onset.history_frames),
            median_scratch: Vec::with_capacity(config.onset.history_frames),
            cooldown_remaining_secs: 0.0,
            frame_scratch,
            config,
        })
    }

    /// Borrows the active analyzer configuration.
    #[must_use]
    pub const fn config(&self) -> &AudioAnalyzerConfig {
        &self.config
    }

    /// Updates analyzer parameters at runtime.
    ///
    /// When `fft_size` and `sample_rate_hz` are unchanged, smoothing/AGC/onset parameters and
    /// band definitions update without dropping the sample ring buffer.
    pub fn set_config(&mut self, config: AudioAnalyzerConfig) -> Result<()> {
        config.validate()?;
        let rebuild_fft = self.config.fft_size != config.fft_size
            || (self.config.sample_rate_hz - config.sample_rate_hz).abs() > f32::EPSILON;

        if rebuild_fft {
            *self = Self::new(config)?;
            return Ok(());
        }

        let bands_changed = self.config.bands != config.bands;
        self.onset_range =
            freq_range_to_bins(config.onset.f_min_hz, config.onset.f_max_hz, &config);
        while self.flux_history.len() > config.onset.history_frames {
            self.flux_history.pop_front();
        }
        self.config = config;

        if bands_changed {
            self.band_ranges = build_band_ranges(&self.config);
            let n = self.config.bands.len();
            let floor = self.config.agc.min_floor;
            self.band_agcs.resize(n, RollingAgc::new(floor));
            self.band_smoothers.resize(n, AttackReleaseFilter::default());
            self.frame_scratch.signals.band_energies.resize(n, 0.0);
            self.frame_scratch.raw_band_energies.resize(n, 0.0);
            self.frame_scratch.agc_envelopes.resize(n, sanitize_floor(floor));
        }
        Ok(())
    }

    /// Resets sample buffers, AGC envelopes, smoothing filters, and onset history.
    pub fn reset(&mut self) {
        self.sample_ring.fill(0.0);
        self.ring_write_idx = 0;
        self.samples_since_hop = 0;
        self.hop_peak_raw = 0.0;
        self.magnitudes.fill(0.0);
        self.prev_magnitudes.fill(0.0);
        self.has_prev_frame = false;
        let floor = self.config.agc.min_floor;
        for agc in &mut self.band_agcs {
            agc.reset(floor);
        }
        self.global_agc.reset(floor);
        self.peak_agc.reset(floor);
        for sm in &mut self.band_smoothers {
            sm.reset();
        }
        self.peak_smoother.reset();
        self.flux_history.clear();
        self.cooldown_remaining_secs = 0.0;
    }

    /// Feeds mono audio samples in `[-1.0, 1.0]` into the analyzer and invokes `on_frame`
    /// once per completed `hop_size` step with zero heap allocations.
    pub fn push_samples<F>(&mut self, samples: &[f32], mut on_frame: F)
    where
        F: FnMut(&AudioAnalysisFrame),
    {
        let fft_size = self.config.fft_size;
        let hop_size = self.config.hop_size;

        for &raw_sample in samples {
            let sample = if raw_sample.is_finite() {
                raw_sample
            } else {
                0.0
            };
            self.hop_peak_raw = self.hop_peak_raw.max(sample.abs());
            self.sample_ring[self.ring_write_idx] = sample;
            self.ring_write_idx += 1;
            if self.ring_write_idx == fft_size {
                self.ring_write_idx = 0;
            }
            self.samples_since_hop += 1;

            if self.samples_since_hop >= hop_size {
                self.samples_since_hop = 0;
                self.evaluate_hop();
                on_frame(&self.frame_scratch);
                self.hop_peak_raw = 0.0;
            }
        }
    }

    /// Convenience helper for deterministic tests that collects every emitted [`AudioAnalysisFrame`].
    #[must_use]
    pub fn push_samples_collect(&mut self, samples: &[f32]) -> Vec<AudioAnalysisFrame> {
        let mut out = Vec::new();
        self.push_samples(samples, |frame| out.push(frame.clone()));
        out
    }

    fn evaluate_hop(&mut self) {
        let fft_size = self.config.fft_size;
        let dt_secs = self.config.hop_duration_secs();

        // Copy chronological window [ring_write_idx..fft_size] ++ [0..ring_write_idx]
        // multiplied by Hann window into fft_buf.
        let tail_len = fft_size - self.ring_write_idx;
        for (i, sample) in self.sample_ring[self.ring_write_idx..].iter().enumerate() {
            self.fft_buf[i] = Complex::new(sample * self.hann_window[i], 0.0);
        }
        for (i, sample) in self.sample_ring[..self.ring_write_idx].iter().enumerate() {
            let win_idx = tail_len + i;
            self.fft_buf[win_idx] = Complex::new(sample * self.hann_window[win_idx], 0.0);
        }

        self.fft
            .process_with_scratch(&mut self.fft_buf, &mut self.fft_scratch);

        let half_bins = fft_size / 2;
        self.magnitudes[0] = 0.0;
        for bin in 1..=half_bins {
            let c = self.fft_buf[bin];
            let norm_mag = (c.re * c.re + c.im * c.im).sqrt() * self.mag_scale;
            self.magnitudes[bin] = norm_mag;
        }

        // Compute raw Parseval-RMS energy per user-configured band.
        let mut max_raw_band = 0.0f32;
        for (idx, range) in self.band_ranges.iter().enumerate() {
            let mut power_sum = 0.0f32;
            for c in &self.fft_buf[range.start_bin..=range.end_bin] {
                power_sum += c.re * c.re + c.im * c.im;
            }
            let raw_energy = (power_sum * self.parseval_energy_scale).sqrt();
            self.frame_scratch.raw_band_energies[idx] = raw_energy;
            max_raw_band = max_raw_band.max(raw_energy);
        }

        // Rolling AGC normalization followed by attack/release smoothing.
        match self.config.agc.mode {
            AgcMode::PerBand => {
                for idx in 0..self.band_ranges.len() {
                    let raw = self.frame_scratch.raw_band_energies[idx];
                    let norm = self.band_agcs[idx].step(raw, dt_secs, &self.config.agc);
                    self.frame_scratch.agc_envelopes[idx] = self.band_agcs[idx].envelope;
                    let smoothed =
                        self.band_smoothers[idx].step(norm, dt_secs, self.config.band_smoothing);
                    self.frame_scratch.signals.band_energies[idx] = smoothed;
                }
            }
            AgcMode::Global => {
                let _ = self
                    .global_agc
                    .step(max_raw_band, dt_secs, &self.config.agc);
                let global_env = self.global_agc.envelope;
                for idx in 0..self.band_ranges.len() {
                    let raw = self.frame_scratch.raw_band_energies[idx];
                    let norm = if self.config.agc.enabled {
                        (raw / global_env).clamp(0.0, 1.0)
                    } else {
                        let gain = if self.config.agc.manual_gain.is_finite() {
                            self.config.agc.manual_gain.max(0.0)
                        } else {
                            1.0
                        };
                        (raw * gain).clamp(0.0, 1.0)
                    };
                    self.frame_scratch.agc_envelopes[idx] = global_env;
                    let smoothed =
                        self.band_smoothers[idx].step(norm, dt_secs, self.config.band_smoothing);
                    self.frame_scratch.signals.band_energies[idx] = smoothed;
                }
            }
        }

        // Overall peak level with rolling AGC + smoothing.
        let peak_norm = self
            .peak_agc
            .step(self.hop_peak_raw, dt_secs, &self.config.agc);
        self.frame_scratch.signals.peak_level =
            self.peak_smoother
                .step(peak_norm, dt_secs, self.config.peak_smoothing);

        // Half-wave rectified spectral-flux onset detection with median adaptive threshold & cooldown.
        self.cooldown_remaining_secs = (self.cooldown_remaining_secs - dt_secs).max(0.0);

        let onset_bin_count = (self.onset_range.end_bin - self.onset_range.start_bin + 1).max(1);
        let flux = if self.has_prev_frame {
            let mut sum_pos = 0.0f32;
            for bin in self.onset_range.start_bin..=self.onset_range.end_bin {
                let diff = self.magnitudes[bin] - self.prev_magnitudes[bin];
                if diff > 0.0 {
                    sum_pos += diff;
                }
            }
            sum_pos / (onset_bin_count as f32)
        } else {
            0.0
        };

        let baseline = median_of_deque(&self.flux_history, &mut self.median_scratch);
        let threshold =
            baseline * self.config.onset.threshold_multiplier.max(0.0)
                + self.config.onset.min_flux_delta.max(0.0);

        let onset = self.config.onset.enabled
            && self.has_prev_frame
            && flux > threshold
            && self.cooldown_remaining_secs <= 0.0;

        if onset {
            self.cooldown_remaining_secs = (self.config.onset.cooldown_ms.max(0.0)) * 0.001;
        }

        if self.flux_history.len() == self.config.onset.history_frames {
            self.flux_history.pop_front();
        }
        self.flux_history.push_back(flux);

        self.prev_magnitudes.copy_from_slice(&self.magnitudes);
        self.has_prev_frame = true;

        self.frame_scratch.spectral_flux = flux;
        self.frame_scratch.onset_threshold = threshold;
        self.frame_scratch.signals.onset = onset;
    }
}

fn build_hann_window(len: usize) -> Vec<f32> {
    if len <= 1 {
        return vec![1.0; len];
    }
    let denom = (len - 1) as f32;
    (0..len)
        .map(|n| 0.5 * (1.0 - ((2.0 * PI * n as f32) / denom).cos()))
        .collect()
}

fn build_band_ranges(config: &AudioAnalyzerConfig) -> Vec<BinRange> {
    config
        .bands
        .iter()
        .map(|b| freq_range_to_bins(b.f_min_hz, b.f_max_hz, config))
        .collect()
}

fn freq_range_to_bins(f_min_hz: f32, f_max_hz: f32, config: &AudioAnalyzerConfig) -> BinRange {
    let half_bins = config.fft_size / 2;
    let bin_hz = config.sample_rate_hz / (config.fft_size as f32);
    let nyquist = config.sample_rate_hz * 0.5;
    let lo_hz = f_min_hz.clamp(0.0, nyquist);
    let hi_hz = f_max_hz.clamp(lo_hz, nyquist);

    let start = ((lo_hz / bin_hz).ceil() as isize).clamp(1, half_bins as isize) as usize;
    let end = ((hi_hz / bin_hz).floor() as isize).clamp(1, half_bins as isize) as usize;

    if start <= end {
        BinRange {
            start_bin: start,
            end_bin: end,
        }
    } else {
        // Narrow sub-bin band: pick the single nearest non-DC bin center.
        let center_hz = 0.5 * (lo_hz + hi_hz);
        let nearest = ((center_hz / bin_hz).round() as isize).clamp(1, half_bins as isize) as usize;
        BinRange {
            start_bin: nearest,
            end_bin: nearest,
        }
    }
}

fn median_of_deque(values: &VecDeque<f32>, scratch: &mut Vec<f32>) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    scratch.clear();
    scratch.extend(values.iter().copied());
    scratch.sort_by(f32::total_cmp);
    let mid = scratch.len() / 2;
    if scratch.len().is_multiple_of(2) {
        0.5 * (scratch[mid - 1] + scratch[mid])
    } else {
        scratch[mid]
    }
}

#[inline]
fn ema_coeff(dt_secs: f32, tau_ms: f32) -> f32 {
    if !dt_secs.is_finite() || dt_secs <= 0.0 || !tau_ms.is_finite() || tau_ms <= 0.0 {
        return 1.0;
    }
    let tau_secs = tau_ms * 0.001;
    (1.0 - (-dt_secs / tau_secs).exp()).clamp(0.0, 1.0)
}

#[inline]
fn sanitize_floor(v: f32) -> f32 {
    if v.is_finite() && v > 1e-6 {
        v
    } else {
        1e-6
    }
}

#[inline]
fn sanitize_nonneg(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::*;

    fn sine_wave(freq_hz: f32, amp: f32, sample_rate_hz: f32, num_samples: usize) -> Vec<f32> {
        (0..num_samples)
            .map(|n| amp * (TAU * freq_hz * (n as f32) / sample_rate_hz).sin())
            .collect()
    }

    #[test]
    fn fft_isolates_synthetic_sine_into_expected_frequency_band() {
        let mut cfg = AudioAnalyzerConfig {
            sample_rate_hz: 48_000.0,
            fft_size: 2048,
            hop_size: 512,
            ..AudioAnalyzerConfig::default()
        };
        cfg.agc.enabled = false;
        cfg.band_smoothing = SmoothingConfig {
            attack_ms: 0.0,
            release_ms: 0.0,
        };

        let mut analyzer = FftAnalyzer::new(cfg).expect("build analyzer");

        // 100 Hz sine -> falls squarely into Band 0 (Low: 20..200 Hz).
        let low_sine = sine_wave(100.0, 0.8, 48_000.0, 4096);
        let frames = analyzer.push_samples_collect(&low_sine);
        let last = frames.last().expect("at least one hop frame");

        assert_eq!(last.signals.band_energies.len(), 3);
        assert!(
            last.signals.band_energies[0] > 0.65,
            "expected strong low-band energy, got {:?}",
            last.signals.band_energies
        );
        assert!(last.signals.band_energies[1] < 0.05);
        assert!(last.signals.band_energies[2] < 0.01);

        // Switch to 5000 Hz sine -> falls into Band 2 (High: 2500..16000 Hz).
        analyzer.reset();
        let high_sine = sine_wave(5000.0, 0.8, 48_000.0, 4096);
        let frames = analyzer.push_samples_collect(&high_sine);
        let last = frames.last().expect("at least one hop frame");

        assert!(
            last.signals.band_energies[2] > 0.65,
            "expected strong high-band energy, got {:?}",
            last.signals.band_energies
        );
        assert!(last.signals.band_energies[0] < 0.01);
        assert!(last.signals.band_energies[1] < 0.05);
    }

    #[test]
    fn attack_and_release_smoothing_shapes_rise_and_decay() {
        let mut cfg = AudioAnalyzerConfig {
            sample_rate_hz: 48_000.0,
            fft_size: 1024,
            hop_size: 512,
            bands: vec![FrequencyBand::new("Test", 500.0, 1500.0)],
            band_smoothing: SmoothingConfig {
                attack_ms: 5.0,
                release_ms: 200.0,
            },
            ..AudioAnalyzerConfig::default()
        };
        cfg.agc.enabled = false;

        let mut analyzer = FftAnalyzer::new(cfg).expect("build analyzer");

        // Feed 1 kHz burst (~64 ms) then silence (~200 ms).
        let burst = sine_wave(1000.0, 0.9, 48_000.0, 3072);
        let burst_frames = analyzer.push_samples_collect(&burst);
        let peak_during_burst = burst_frames
            .iter()
            .map(|f| f.signals.band_energies[0])
            .fold(0.0f32, f32::max);
        assert!(peak_during_burst > 0.75);

        let silence = vec![0.0f32; 9600];
        let decay_frames = analyzer.push_samples_collect(&silence);

        // Immediately after burst ends (past window overlap), decay should be smooth, not instant drop to 0.
        let mid_decay = decay_frames[4].signals.band_energies[0];
        let late_decay = decay_frames.last().expect("late frame").signals.band_energies[0];
        assert!(mid_decay > 0.2, "expected gradual release, got {mid_decay}");
        assert!(late_decay < mid_decay, "expected monotonic decay");
        assert!(late_decay > 0.02, "expected release tail still decaying");
    }

    #[test]
    fn zero_attack_jumps_up_immediately_and_decays_smoothly() {
        let mut filter = AttackReleaseFilter::default();
        let cfg = SmoothingConfig {
            attack_ms: 0.0,
            release_ms: 400.0,
        };
        let dt = 0.005;

        let jumped = filter.step(0.85, dt, cfg);
        assert!((jumped - 0.85).abs() < 1e-6, "expected instant jump, got {jumped}");

        let decay1 = filter.step(0.0, dt, cfg);
        let decay2 = filter.step(0.0, dt, cfg);
        assert!(decay1 < jumped && decay1 > 0.80, "expected smooth initial decay, got {decay1}");
        assert!(decay2 < decay1 && decay2 > 0.75, "expected smooth continued decay, got {decay2}");
    }

    #[test]
    fn rolling_agc_normalizes_quiet_signal_and_keeps_silence_at_zero() {
        let mut cfg = AudioAnalyzerConfig {
            sample_rate_hz: 48_000.0,
            fft_size: 1024,
            hop_size: 512,
            bands: vec![FrequencyBand::new("Bass", 60.0, 200.0)],
            band_smoothing: SmoothingConfig {
                attack_ms: 4.0,
                release_ms: 40.0,
            },
            agc: AgcConfig {
                enabled: true,
                mode: AgcMode::PerBand,
                attack_ms: 80.0,
                release_ms: 500.0,
                min_floor: 0.005,
                hold_on_silence: true,
                manual_gain: 1.0,
            },
            ..AudioAnalyzerConfig::default()
        };
        cfg.onset.enabled = false;

        let mut analyzer = FftAnalyzer::new(cfg).expect("build analyzer");

        // Pure silence must stay 0.0 (min_floor prevents blowing up zero/noise).
        let silence_frames = analyzer.push_samples_collect(&vec![0.0f32; 4096]);
        assert!(
            silence_frames
                .iter()
                .all(|f| f.signals.band_energies[0] == 0.0 && f.signals.peak_level == 0.0)
        );

        // Quiet 120 Hz signal (amplitude 0.08) should normalize near 1.0 once AGC converges.
        let quiet = sine_wave(120.0, 0.08, 48_000.0, 24_000);
        let quiet_frames = analyzer.push_samples_collect(&quiet);
        let steady = quiet_frames.last().expect("steady frame").signals.band_energies[0];
        assert!(
            steady > 0.85,
            "expected AGC to normalize quiet 0.08 sine near 1.0, got {steady}"
        );

        // Sudden 5x louder jump (amplitude 0.40): AGC envelope rises toward ~0.40 without NaNs.
        let louder = sine_wave(120.0, 0.40, 48_000.0, 24_000);
        let louder_frames = analyzer.push_samples_collect(&louder);
        let env_after = louder_frames.last().expect("louder frame").agc_envelopes[0];
        assert!(env_after > 0.25, "expected AGC envelope to adapt upward, got {env_after}");

        // Silence afterward with hold_on_silence=true preserves envelope instead of resetting to floor
        // once the FFT window clears the trailing overlap samples.
        let post_silence = analyzer.push_samples_collect(&vec![0.0f32; 48_000]);
        let env_once_silent = post_silence[2].agc_envelopes[0];
        let env_held = post_silence.last().expect("post silence").agc_envelopes[0];
        assert!(
            (env_held - env_once_silent).abs() < 1e-6 && env_held > 0.35,
            "expected AGC envelope to hold during silence (once_silent={env_once_silent}, after={env_held})"
        );
    }

    #[test]
    fn spectral_flux_detects_synthetic_impulse_onset_with_cooldown() {
        let cfg = AudioAnalyzerConfig {
            sample_rate_hz: 48_000.0,
            fft_size: 1024,
            hop_size: 512,
            onset: OnsetConfig {
                enabled: true,
                f_min_hz: 20.0,
                f_max_hz: 16_000.0,
                history_frames: 12,
                threshold_multiplier: 1.8,
                min_flux_delta: 0.002,
                cooldown_ms: 80.0,
            },
            ..AudioAnalyzerConfig::default()
        };

        let mut analyzer = FftAnalyzer::new(cfg).expect("build analyzer");

        // 0.3s silence, sharp transient impulse burst, 0.3s silence.
        let mut signal = vec![0.0f32; 14_400];
        let hit = sine_wave(180.0, 0.9, 48_000.0, 1024);
        signal.extend_from_slice(&hit);
        signal.extend(std::iter::repeat_n(0.0f32, 14_400));

        let frames = analyzer.push_samples_collect(&signal);
        let onset_indices: Vec<usize> = frames
            .iter()
            .enumerate()
            .filter_map(|(idx, f)| f.signals.onset.then_some(idx))
            .collect();

        assert_eq!(
            onset_indices.len(),
            1,
            "expected single onset trigger with cooldown, got indices {onset_indices:?}"
        );
        // Transient starts at sample 14400 -> around hop 28..30.
        assert!(
            (27..=31).contains(&onset_indices[0]),
            "unexpected onset frame index: {}",
            onset_indices[0]
        );
    }

    #[test]
    fn set_config_updates_bands_and_validates_inputs() {
        let mut analyzer = FftAnalyzer::new(AudioAnalyzerConfig::default()).expect("default");
        let mut updated = analyzer.config().clone();
        updated.bands = vec![
            FrequencyBand::new("Low", 20.0, 300.0),
            FrequencyBand::new("High", 300.0, 12_000.0),
        ];
        analyzer.set_config(updated).expect("update bands");
        let frames = analyzer.push_samples_collect(&vec![0.0f32; 1024]);
        assert_eq!(frames.last().expect("frame").signals.band_energies.len(), 2);

        let mut invalid = analyzer.config().clone();
        invalid.fft_size = 33;
        assert!(analyzer.set_config(invalid).is_err());
    }
}
