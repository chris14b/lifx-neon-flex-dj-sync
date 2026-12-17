//! Always-available internal manual clock with tap-tempo, BPM adjustment, and phase nudge/resync.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::clock::ClockSource;
use crate::types::{Action, ClockSnapshot, ClockSourceKind, ClockState};

/// Default minimum supported manual BPM.
pub const DEFAULT_MIN_BPM: f64 = 20.0;

/// Default maximum supported manual BPM.
pub const DEFAULT_MAX_BPM: f64 = 300.0;

/// Default maximum number of tap timestamps retained for averaging.
pub const DEFAULT_TAP_WINDOW: usize = 8;

/// Default timeout after which tap history resets.
pub const DEFAULT_TAP_TIMEOUT: Duration = Duration::from_secs(2);

/// Minimum interval between taps to ignore accidental contact bounce.
pub const DEFAULT_MIN_TAP_INTERVAL: Duration = Duration::from_millis(50);

/// Configuration parameters for [`InternalClock`].
#[derive(Debug, Clone, PartialEq)]
pub struct InternalClockConfig {
    /// Starting tempo in BPM.
    pub initial_bpm: f64,
    /// Beats per bar/quantum.
    pub quantum: f64,
    /// Minimum allowed BPM.
    pub min_bpm: f64,
    /// Maximum allowed BPM.
    pub max_bpm: f64,
    /// Maximum number of tap timestamps kept in the rolling averaging window.
    pub tap_window: usize,
    /// Maximum gap between taps before starting a new tap sequence.
    pub tap_timeout: Duration,
    /// Minimum gap between taps (shorter intervals are ignored as bounce).
    pub min_tap_interval: Duration,
    /// When `true`, tapping tempo also aligns `beat_phase` to `0.0` once BPM is computed.
    pub align_phase_on_tap: bool,
    /// Whether the clock starts playing immediately.
    pub start_playing: bool,
}

impl Default for InternalClockConfig {
    fn default() -> Self {
        Self {
            initial_bpm: 120.0,
            quantum: ClockState::DEFAULT_QUANTUM,
            min_bpm: DEFAULT_MIN_BPM,
            max_bpm: DEFAULT_MAX_BPM,
            tap_window: DEFAULT_TAP_WINDOW,
            tap_timeout: DEFAULT_TAP_TIMEOUT,
            min_tap_interval: DEFAULT_MIN_TAP_INTERVAL,
            align_phase_on_tap: true,
            start_playing: true,
        }
    }
}

/// Manual fallback clock supporting continuous beat tracking, tap-tempo averaging,
/// live BPM adjustments, phase nudging, and downbeat resync.
#[derive(Debug, Clone)]
pub struct InternalClock {
    config: InternalClockConfig,
    bpm: f64,
    quantum: f64,
    anchor_time: Instant,
    anchor_beat: f64,
    is_playing: bool,
    taps: VecDeque<Instant>,
}

impl InternalClock {
    /// Creates a new [`InternalClock`] anchored at `Instant::now()`.
    #[must_use]
    pub fn new(config: InternalClockConfig) -> Self {
        Self::with_start_time(config, Instant::now())
    }

    /// Creates a new [`InternalClock`] anchored at an explicit monotonic `Instant`.
    #[must_use]
    pub fn with_start_time(config: InternalClockConfig, now: Instant) -> Self {
        let min_bpm = sanitize_positive(config.min_bpm, DEFAULT_MIN_BPM);
        let max_bpm = sanitize_positive(config.max_bpm, DEFAULT_MAX_BPM).max(min_bpm);
        let bpm = clamp_bpm(config.initial_bpm, min_bpm, max_bpm);
        let quantum = sanitize_positive(config.quantum, ClockState::DEFAULT_QUANTUM);
        let is_playing = config.start_playing;

        let normalized_config = InternalClockConfig {
            initial_bpm: bpm,
            quantum,
            min_bpm,
            max_bpm,
            tap_window: config.tap_window.max(2),
            ..config
        };

        Self {
            config: normalized_config,
            bpm,
            quantum,
            anchor_time: now,
            anchor_beat: 0.0,
            is_playing,
            taps: VecDeque::with_capacity(DEFAULT_TAP_WINDOW),
        }
    }

    /// Current tempo in BPM.
    #[must_use]
    pub const fn bpm(&self) -> f64 {
        self.bpm
    }

    /// Current beats per bar/quantum.
    #[must_use]
    pub const fn quantum(&self) -> f64 {
        self.quantum
    }

    /// Whether transport playback is running.
    #[must_use]
    pub const fn is_playing(&self) -> bool {
        self.is_playing
    }

    /// Number of tap timestamps currently in the rolling window.
    #[must_use]
    pub fn tap_count(&self) -> usize {
        self.taps.len()
    }

    /// Computes the continuous beat position at `now`.
    #[must_use]
    pub fn beat_at(&self, now: Instant) -> f64 {
        if !self.is_playing {
            return self.anchor_beat;
        }
        let beats_per_sec = self.bpm / 60.0;
        if now >= self.anchor_time {
            self.anchor_beat + now.duration_since(self.anchor_time).as_secs_f64() * beats_per_sec
        } else {
            self.anchor_beat - self.anchor_time.duration_since(now).as_secs_f64() * beats_per_sec
        }
    }

    /// Updates BPM smoothly by re-anchoring the beat timeline at `now`.
    pub fn set_bpm(&mut self, bpm: f64, now: Instant) {
        if !bpm.is_finite() || bpm <= 0.0 {
            return;
        }
        self.reanchor(now);
        self.bpm = clamp_bpm(bpm, self.config.min_bpm, self.config.max_bpm);
    }

    /// Adjusts BPM by a signed delta at `now`, preserving continuous beat phase.
    pub fn adjust_bpm(&mut self, delta_bpm: f64, now: Instant) {
        if !delta_bpm.is_finite() {
            return;
        }
        self.set_bpm(self.bpm + delta_bpm, now);
    }

    /// Starts or pauses transport playback at `now` without losing the current beat position.
    pub fn set_playing(&mut self, playing: bool, now: Instant) {
        if self.is_playing == playing {
            return;
        }
        self.reanchor(now);
        self.is_playing = playing;
    }

    /// Shifts beat phase by `delta_beats` (positive advances phase, negative retards phase).
    pub fn nudge_phase(&mut self, delta_beats: f64, now: Instant) {
        if !delta_beats.is_finite() {
            return;
        }
        self.reanchor(now);
        self.anchor_beat += delta_beats;
    }

    /// Snaps `beat_phase` to `0.0` at `now` by rounding to the nearest integer beat.
    pub fn resync_beat_phase(&mut self, now: Instant) {
        self.reanchor(now);
        self.anchor_beat = self.anchor_beat.round();
    }

    /// Snaps both `beat_phase` and `quantum_phase` to `0.0` at `now` (nearest bar downbeat).
    pub fn resync_phase(&mut self, now: Instant) {
        self.reanchor(now);
        self.anchor_beat = (self.anchor_beat / self.quantum).round() * self.quantum;
    }

    /// Adopts BPM, beat position, quantum, and transport state from another [`ClockSnapshot`].
    pub fn sync_from_snapshot(&mut self, snapshot: &ClockSnapshot, now: Instant) {
        if snapshot.quantum.is_finite() && snapshot.quantum > 0.0 {
            self.quantum = snapshot.quantum;
        }
        if snapshot.bpm.is_finite() && snapshot.bpm > 0.0 {
            self.bpm = clamp_bpm(snapshot.bpm, self.config.min_bpm, self.config.max_bpm);
        }
        if snapshot.beat.is_finite() {
            self.anchor_beat = snapshot.beat;
        }
        self.anchor_time = now;
        self.is_playing = snapshot.is_playing;
        self.taps.clear();
    }

    /// Records a tap-tempo event at `now` and returns the updated BPM once at least two taps
    /// fall within [`InternalClockConfig::tap_timeout`].
    pub fn tap(&mut self, now: Instant) -> Option<f64> {
        if let Some(&last) = self.taps.back() {
            if now < last {
                self.taps.clear();
            } else {
                let dt = now.duration_since(last);
                if dt > self.config.tap_timeout {
                    self.taps.clear();
                } else if dt < self.config.min_tap_interval {
                    return None;
                }
            }
        }

        self.taps.push_back(now);
        while self.taps.len() > self.config.tap_window {
            self.taps.pop_front();
        }

        if self.taps.len() < 2 {
            return None;
        }

        let first = *self.taps.front()?;
        let total_secs = now.duration_since(first).as_secs_f64();
        if total_secs <= 0.0 {
            return None;
        }

        let intervals = (self.taps.len() - 1) as f64;
        let avg_beat_secs = total_secs / intervals;
        let measured_bpm = 60.0 / avg_beat_secs;

        self.set_bpm(measured_bpm, now);
        if self.config.align_phase_on_tap {
            self.resync_beat_phase(now);
        }
        Some(self.bpm)
    }

    /// Clears recorded tap-tempo history.
    pub fn clear_taps(&mut self) {
        self.taps.clear();
    }

    fn reanchor(&mut self, now: Instant) {
        self.anchor_beat = self.beat_at(now);
        self.anchor_time = now;
    }
}

impl Default for InternalClock {
    fn default() -> Self {
        Self::new(InternalClockConfig::default())
    }
}

impl ClockSource for InternalClock {
    fn kind(&self) -> ClockSourceKind {
        ClockSourceKind::Internal
    }

    fn snapshot(&self, now: Instant) -> ClockSnapshot {
        ClockState::from_beat(
            ClockSourceKind::Internal,
            self.bpm,
            self.beat_at(now),
            self.quantum,
            self.is_playing,
            0,
            now,
        )
    }

    fn set_quantum(&mut self, quantum: f64) {
        if quantum.is_finite() && quantum > 0.0 {
            self.quantum = quantum;
        }
    }

    fn handle_action(&mut self, action: &Action, now: Instant) -> bool {
        match action {
            Action::TapTempo => {
                self.tap(now);
                true
            }
            Action::SetBpm(bpm) => {
                self.set_bpm(*bpm, now);
                true
            }
            Action::AdjustBpm(delta) => {
                self.adjust_bpm(*delta, now);
                true
            }
            Action::NudgePhase(delta) => {
                self.nudge_phase(*delta, now);
                true
            }
            Action::ResyncPhase => {
                self.resync_phase(now);
                true
            }
            Action::SetTransportPlaying(playing) => {
                self.set_playing(*playing, now);
                true
            }
            Action::ToggleTransportPlaying => {
                self.set_playing(!self.is_playing(), now);
                true
            }
            Action::TriggerBeat => {
                self.resync_beat_phase(now);
                true
            }
            _ => false,
        }
    }
}

fn sanitize_positive(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn clamp_bpm(bpm: f64, min_bpm: f64, max_bpm: f64) -> f64 {
    if bpm.is_finite() {
        bpm.clamp(min_bpm, max_bpm)
    } else {
        min_bpm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beat_and_quantum_phase_advance_accurately() {
        let t0 = Instant::now();
        let clock = InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0, // 2 beats/sec
                quantum: 4.0,
                ..InternalClockConfig::default()
            },
            t0,
        );

        let s0 = clock.snapshot(t0);
        assert_eq!(s0.source, ClockSourceKind::Internal);
        assert_eq!(s0.bpm, 120.0);
        assert_eq!(s0.beat, 0.0);
        assert_eq!(s0.beat_phase, 0.0);
        assert_eq!(s0.quantum_phase, 0.0);
        assert!(s0.is_playing);
        assert_eq!(s0.timestamp, Some(t0));

        // +1.875 seconds at 120 BPM = 3.75 beats -> beat_phase 0.75, quantum_phase 3.75
        let s1 = clock.snapshot(t0 + Duration::from_millis(1875));
        assert!((s1.beat - 3.75).abs() < 1e-9);
        assert!((s1.beat_phase - 0.75).abs() < 1e-9);
        assert!((s1.quantum_phase - 3.75).abs() < 1e-9);
        assert!((s1.bar_phase() - 0.9375).abs() < 1e-9);
        assert_eq!(s1.beat_index(), 3);

        // +2.0 seconds = 4.0 beats -> wraps cleanly to phase 0.0
        let s2 = clock.snapshot(t0 + Duration::from_secs(2));
        assert!((s2.beat - 4.0).abs() < 1e-9);
        assert!(s2.beat_phase < 1e-9);
        assert!(s2.quantum_phase < 1e-9);
    }

    #[test]
    fn bpm_adjustment_preserves_continuous_beat_and_phase() {
        let t0 = Instant::now();
        let mut clock = InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0,
                ..InternalClockConfig::default()
            },
            t0,
        );

        // After 1.25s at 120 BPM -> beat 2.5
        let t1 = t0 + Duration::from_millis(1250);
        clock.set_bpm(60.0, t1); // 1 beat/sec
        let at_switch = clock.snapshot(t1);
        assert!((at_switch.beat - 2.5).abs() < 1e-9);
        assert!((at_switch.beat_phase - 0.5).abs() < 1e-9);
        assert_eq!(at_switch.bpm, 60.0);

        // After another 1.0s at 60 BPM -> beat 3.5
        let t2 = t1 + Duration::from_secs(1);
        let later = clock.snapshot(t2);
        assert!((later.beat - 3.5).abs() < 1e-9);
        assert!((later.beat_phase - 0.5).abs() < 1e-9);

        // Relative adjustment & clamping
        clock.adjust_bpm(500.0, t2);
        assert_eq!(clock.bpm(), DEFAULT_MAX_BPM);
        clock.set_bpm(5.0, t2);
        assert_eq!(clock.bpm(), DEFAULT_MIN_BPM);
    }

    #[test]
    fn tap_tempo_averaging_and_timeout_reset() {
        let t0 = Instant::now();
        let mut clock = InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0,
                tap_window: 4,
                tap_timeout: Duration::from_secs(2),
                align_phase_on_tap: false,
                ..InternalClockConfig::default()
            },
            t0,
        );

        // First tap records anchor only.
        assert_eq!(clock.tap(t0), None);
        assert_eq!(clock.tap_count(), 1);

        // Bounce within min_tap_interval is ignored.
        assert_eq!(clock.tap(t0 + Duration::from_millis(10)), None);
        assert_eq!(clock.tap_count(), 1);

        // Tap intervals around 400ms (150 BPM): 390ms, 410ms, 400ms -> mean 400ms -> 150 BPM.
        let t1 = t0 + Duration::from_millis(390);
        let t2 = t1 + Duration::from_millis(410);
        let t3 = t2 + Duration::from_millis(400);

        assert!(clock.tap(t1).is_some());
        assert!(clock.tap(t2).is_some());
        let bpm = clock.tap(t3).expect("computed averaged BPM");
        assert!((bpm - 150.0).abs() < 1e-6);

        // Rolling window keeps only the most recent 4 taps -> next 3 intervals of 500ms (120 BPM)
        // eventually replace the older 400ms intervals.
        let t4 = t3 + Duration::from_millis(500);
        let t5 = t4 + Duration::from_millis(500);
        let t6 = t5 + Duration::from_millis(500);
        let _ = clock.tap(t4);
        let _ = clock.tap(t5);
        let bpm_after_window = clock.tap(t6).expect("windowed BPM");
        assert!((bpm_after_window - 120.0).abs() < 1e-6);
        assert_eq!(clock.tap_count(), 4);

        // Exceeding tap_timeout resets history cleanly.
        let t_late = t6 + Duration::from_secs(3);
        assert_eq!(clock.tap(t_late), None);
        assert_eq!(clock.tap_count(), 1);
    }

    #[test]
    fn phase_nudging_and_downbeat_resync() {
        let t0 = Instant::now();
        let mut clock = InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0,
                quantum: 4.0,
                ..InternalClockConfig::default()
            },
            t0,
        );

        let t1 = t0 + Duration::from_millis(500); // beat 1.0
        clock.nudge_phase(0.15, t1);
        let nudged_fwd = clock.snapshot(t1);
        assert!((nudged_fwd.beat - 1.15).abs() < 1e-9);
        assert!((nudged_fwd.beat_phase - 0.15).abs() < 1e-9);

        // Negative nudge wrapping across beat boundary (1.15 - 0.25 = 0.90)
        clock.nudge_phase(-0.25, t1);
        let nudged_back = clock.snapshot(t1);
        assert!((nudged_back.beat - 0.90).abs() < 1e-9);
        assert!((nudged_back.beat_phase - 0.90).abs() < 1e-9);

        // Beat-phase resync snaps to beat 1.0
        clock.resync_beat_phase(t1);
        let beat_synced = clock.snapshot(t1);
        assert!((beat_synced.beat - 1.0).abs() < 1e-9);
        assert!(beat_synced.beat_phase < 1e-9);

        // Downbeat resync at beat 3.6 snaps to beat 4.0 (both beat_phase and quantum_phase == 0.0)
        let t2 = t1 + Duration::from_millis(1300); // +2.6 beats -> 3.6
        clock.resync_phase(t2);
        let downbeat = clock.snapshot(t2);
        assert!((downbeat.beat - 4.0).abs() < 1e-9);
        assert!(downbeat.beat_phase < 1e-9);
        assert!(downbeat.quantum_phase < 1e-9);
    }

    #[test]
    fn pause_freezes_beat_and_resume_continues_smoothly() {
        let t0 = Instant::now();
        let mut clock = InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0,
                ..InternalClockConfig::default()
            },
            t0,
        );

        let t1 = t0 + Duration::from_millis(500); // beat 1.0
        clock.set_playing(false, t1);
        let paused = clock.snapshot(t1 + Duration::from_secs(5));
        assert!(!paused.is_playing);
        assert!((paused.beat - 1.0).abs() < 1e-9);

        let t2 = t1 + Duration::from_secs(5);
        clock.set_playing(true, t2);
        let resumed = clock.snapshot(t2 + Duration::from_millis(250));
        assert!(resumed.is_playing);
        assert!((resumed.beat - 1.5).abs() < 1e-9);

        // AdjustBpm & SetTransportPlaying / ToggleTransportPlaying via Action
        let handled = clock.handle_action(&Action::AdjustBpm(5.0), t2 + Duration::from_millis(250));
        assert!(handled);
        assert!((clock.bpm() - 125.0).abs() < 1e-9);
        assert!(clock.handle_action(&Action::ToggleTransportPlaying, t2 + Duration::from_millis(250)));
        assert!(!clock.is_playing());
        assert!(clock.handle_action(&Action::SetTransportPlaying(true), t2 + Duration::from_millis(250)));
        assert!(clock.is_playing());
    }
}
