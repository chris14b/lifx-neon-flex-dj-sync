//! Timing sources and hot-swappable clock abstraction.
//!
//! Provides the [`ClockSource`] trait, unified [`ClockSnapshot`] snapshots, an
//! always-available [`InternalClock`] (tap-tempo, BPM adjustment, phase nudge/resync),
//! a passive [`AbletonLinkClock`] client for `rkbx_link` / Link sessions, and
//! [`ClockManager`] / [`SharedClock`] for hot-swappable runtime clock selection.

pub mod internal;
pub mod link;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use crate::error::{LightsError, Result};
use crate::types::{Action, ClockSourceKind, ClockState, ShowState};

pub use crate::types::{ClockSnapshot, normalize_beat_phase, normalize_quantum_phase};
pub use internal::{
    DEFAULT_MAX_BPM, DEFAULT_MIN_BPM, DEFAULT_MIN_TAP_INTERVAL, DEFAULT_TAP_TIMEOUT,
    DEFAULT_TAP_WINDOW, InternalClock, InternalClockConfig,
};
pub use link::{AbletonLinkClock, LinkClockConfig};

/// Common interface implemented by all timing sources (Ableton Link, Internal, Audio).
pub trait ClockSource: Send + Sync {
    /// Returns the source identifier for this clock.
    fn kind(&self) -> ClockSourceKind;

    /// Samples a normalized [`ClockSnapshot`] at the given monotonic `Instant`.
    fn snapshot(&self, now: Instant) -> ClockSnapshot;

    /// Sets the bar/quantum length (in beats) used to compute `quantum_phase`.
    fn set_quantum(&mut self, quantum: f64) {
        let _ = quantum;
    }

    /// Applies a control [`Action`] if supported by this clock source.
    /// Returns `true` if the action was handled.
    fn handle_action(&mut self, action: &Action, now: Instant) -> bool {
        let _ = (action, now);
        false
    }
}

/// Configuration for [`ClockManager`].
#[derive(Debug, Clone, PartialEq)]
pub struct ClockManagerConfig {
    /// Initial active clock source kind (falls back to [`ClockSourceKind::Internal`] if unavailable).
    pub active_source: ClockSourceKind,
    /// Shared quantum (beats per bar) applied across registered sources.
    pub quantum: f64,
    /// When `true`, switching onto [`ClockSourceKind::Internal`] copies the previous
    /// source's BPM, beat position, and transport state for a bumpless handoff.
    pub bumpless_internal_handoff: bool,
}

impl Default for ClockManagerConfig {
    fn default() -> Self {
        Self {
            active_source: ClockSourceKind::Internal,
            quantum: ClockState::DEFAULT_QUANTUM,
            bumpless_internal_handoff: false,
        }
    }
}

/// Runtime registry and hot-swappable selector for [`ClockSource`] implementations.
pub struct ClockManager {
    active: ClockSourceKind,
    quantum: f64,
    bumpless_internal_handoff: bool,
    internal: InternalClock,
    extra_sources: BTreeMap<ClockSourceKind, Box<dyn ClockSource>>,
}

impl std::fmt::Debug for ClockManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClockManager")
            .field("active", &self.active)
            .field("quantum", &self.quantum)
            .field("available_sources", &self.available_sources())
            .finish_non_exhaustive()
    }
}

impl ClockManager {
    /// Creates a [`ClockManager`] with the default [`InternalClock`] active.
    #[must_use]
    pub fn new(internal: InternalClock) -> Self {
        Self::with_config(ClockManagerConfig::default(), internal)
    }

    /// Creates a [`ClockManager`] from configuration and a fallback [`InternalClock`].
    #[must_use]
    pub fn with_config(config: ClockManagerConfig, mut internal: InternalClock) -> Self {
        let quantum = if config.quantum.is_finite() && config.quantum > 0.0 {
            config.quantum
        } else {
            ClockState::DEFAULT_QUANTUM
        };
        internal.set_quantum(quantum);

        Self {
            active: ClockSourceKind::Internal,
            quantum,
            bumpless_internal_handoff: config.bumpless_internal_handoff,
            internal,
            extra_sources: BTreeMap::new(),
        }
    }

    /// Registers (or replaces) a non-internal clock source such as [`AbletonLinkClock`] or
    /// an audio-derived clock, applying the manager's current quantum.
    ///
    /// If `select` is `true`, switches the active source to `source.kind()` immediately.
    pub fn register_source(&mut self, mut source: Box<dyn ClockSource>, select: bool) {
        let kind = source.kind();
        if kind == ClockSourceKind::Internal {
            return;
        }
        source.set_quantum(self.quantum);
        self.extra_sources.insert(kind, source);
        if select {
            self.active = kind;
        }
    }

    /// Unregisters a non-internal clock source. If it was active, falls back to [`ClockSourceKind::Internal`].
    pub fn unregister_source(&mut self, kind: ClockSourceKind) -> Option<Box<dyn ClockSource>> {
        if kind == ClockSourceKind::Internal {
            return None;
        }
        let removed = self.extra_sources.remove(&kind);
        if self.active == kind {
            self.active = ClockSourceKind::Internal;
        }
        removed
    }

    /// Hot-swaps the active clock source at `now`.
    pub fn select_source(&mut self, kind: ClockSourceKind, now: Instant) -> Result<ClockSourceKind> {
        if kind != ClockSourceKind::Internal && !self.extra_sources.contains_key(&kind) {
            return Err(LightsError::InvalidInput(format!(
                "clock source `{kind:?}` is not registered"
            )));
        }

        if self.bumpless_internal_handoff
            && kind == ClockSourceKind::Internal
            && self.active != ClockSourceKind::Internal
        {
            let snap = self.snapshot(now);
            // Only hand off tempo/beat/transport when the outgoing source was actually active;
            // an idle disconnected Link session (`link_peers == 0 && !is_playing`) should not pause Internal.
            if snap.is_playing || snap.link_peers > 0 {
                self.internal.sync_from_snapshot(&snap, now);
            }
        }

        self.active = kind;
        Ok(self.active)
    }

    /// Returns the currently active [`ClockSourceKind`].
    #[must_use]
    pub const fn active_kind(&self) -> ClockSourceKind {
        self.active
    }

    /// Returns all currently available clock sources (always includes [`ClockSourceKind::Internal`]).
    #[must_use]
    pub fn available_sources(&self) -> Vec<ClockSourceKind> {
        let mut kinds = vec![ClockSourceKind::Internal];
        kinds.extend(self.extra_sources.keys().copied());
        kinds.sort();
        kinds
    }

    /// Returns `true` if `kind` is registered and selectable.
    #[must_use]
    pub fn has_source(&self, kind: ClockSourceKind) -> bool {
        kind == ClockSourceKind::Internal || self.extra_sources.contains_key(&kind)
    }

    /// Updates the bar/quantum length across all registered clock sources.
    pub fn set_quantum(&mut self, quantum: f64) {
        if !quantum.is_finite() || quantum <= 0.0 {
            return;
        }
        self.quantum = quantum;
        self.internal.set_quantum(quantum);
        for source in self.extra_sources.values_mut() {
            source.set_quantum(quantum);
        }
    }

    /// Samples the active clock source at `now`.
    #[must_use]
    pub fn snapshot(&self, now: Instant) -> ClockSnapshot {
        if self.active == ClockSourceKind::Internal {
            self.internal.snapshot(now)
        } else if let Some(source) = self.extra_sources.get(&self.active) {
            source.snapshot(now)
        } else {
            self.internal.snapshot(now)
        }
    }

    /// Samples the active clock source and writes the snapshot into `show_state.clock`.
    pub fn update_show_state(&self, show_state: &mut ShowState, now: Instant) -> ClockSnapshot {
        let snap = self.snapshot(now);
        show_state.clock = snap.clone();
        snap
    }

    /// Borrows the fallback [`InternalClock`].
    #[must_use]
    pub const fn internal(&self) -> &InternalClock {
        &self.internal
    }

    /// Mutably borrows the fallback [`InternalClock`].
    pub fn internal_mut(&mut self) -> &mut InternalClock {
        &mut self.internal
    }

    /// Applies an [`Action`] to the manager (hot-swapping on [`Action::SetClockSource`] or
    /// forwarding timing controls to the active source).
    pub fn handle_action(&mut self, action: &Action, now: Instant) -> Result<bool> {
        match action {
            Action::SetClockSource(kind) => {
                self.select_source(*kind, now)?;
                Ok(true)
            }
            _ => {
                let handled = if self.active == ClockSourceKind::Internal {
                    self.internal.handle_action(action, now)
                } else if let Some(source) = self.extra_sources.get_mut(&self.active) {
                    source.handle_action(action, now)
                } else {
                    false
                };
                Ok(handled)
            }
        }
    }
}

/// Thread-safe, cheaply cloneable handle to a [`ClockManager`] for sharing across
/// the render engine, action router, and UI.
#[derive(Debug, Clone)]
pub struct SharedClock {
    inner: Arc<Mutex<ClockManager>>,
}

impl SharedClock {
    /// Wraps a [`ClockManager`] in a thread-safe shared handle.
    #[must_use]
    pub fn new(manager: ClockManager) -> Self {
        Self {
            inner: Arc::new(Mutex::new(manager)),
        }
    }

    /// Registers a non-internal clock source.
    pub fn register_source(&self, source: Box<dyn ClockSource>, select: bool) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .register_source(source, select);
    }

    /// Hot-swaps the active clock source.
    pub fn select_source(&self, kind: ClockSourceKind, now: Instant) -> Result<ClockSourceKind> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .select_source(kind, now)
    }

    /// Returns the currently active [`ClockSourceKind`].
    #[must_use]
    pub fn active_kind(&self) -> ClockSourceKind {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_kind()
    }

    /// Returns all currently selectable clock sources.
    #[must_use]
    pub fn available_sources(&self) -> Vec<ClockSourceKind> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .available_sources()
    }

    /// Samples the active clock source at `now`.
    #[must_use]
    pub fn snapshot(&self, now: Instant) -> ClockSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot(now)
    }

    /// Updates `show_state.clock` from the active clock source at `now`.
    pub fn update_show_state(&self, show_state: &mut ShowState, now: Instant) -> ClockSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .update_show_state(show_state, now)
    }

    /// Routes an [`Action`] to the underlying [`ClockManager`].
    pub fn handle_action(&self, action: &Action, now: Instant) -> Result<bool> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handle_action(action, now)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct MockAudioClock {
        bpm: f64,
        quantum: f64,
        anchor: Instant,
    }

    impl ClockSource for MockAudioClock {
        fn kind(&self) -> ClockSourceKind {
            ClockSourceKind::Audio
        }

        fn snapshot(&self, now: Instant) -> ClockSnapshot {
            let beat = now.duration_since(self.anchor).as_secs_f64() * (self.bpm / 60.0);
            ClockState::from_beat(
                ClockSourceKind::Audio,
                self.bpm,
                beat,
                self.quantum,
                true,
                0,
                now,
            )
        }

        fn set_quantum(&mut self, quantum: f64) {
            if quantum.is_finite() && quantum > 0.0 {
                self.quantum = quantum;
            }
        }
    }

    #[test]
    fn phase_normalization_guards_boundaries_and_negatives() {
        assert_eq!(normalize_beat_phase(0.0), 0.0);
        assert_eq!(normalize_beat_phase(4.0), 0.0);
        assert!((normalize_beat_phase(-0.25) - 0.75).abs() < 1e-12);
        assert_eq!(normalize_beat_phase(-1e-18), 0.0);
        assert_eq!(normalize_beat_phase(f64::NAN), 0.0);

        assert_eq!(normalize_quantum_phase(4.0, 4.0), 0.0);
        assert!((normalize_quantum_phase(-1.5, 4.0) - 2.5).abs() < 1e-12);
        assert_eq!(normalize_quantum_phase(-1e-18, 4.0), 0.0);
        assert_eq!(normalize_quantum_phase(1.0, 0.0), 0.0);
    }

    #[test]
    fn clock_manager_hot_swaps_sources_and_updates_show_state() {
        let t0 = Instant::now();
        let internal = InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 120.0,
                ..InternalClockConfig::default()
            },
            t0,
        );
        let mut manager = ClockManager::new(internal);

        // Unregistered source is rejected cleanly.
        assert!(manager.select_source(ClockSourceKind::AbletonLink, t0).is_err());

        // Register a mock external source (Audio) and hot-swap via Action.
        manager.register_source(
            Box::new(MockAudioClock {
                bpm: 140.0,
                quantum: 4.0,
                anchor: t0,
            }),
            false,
        );
        assert_eq!(
            manager.available_sources(),
            vec![ClockSourceKind::Internal, ClockSourceKind::Audio]
        );

        let shared = SharedClock::new(manager);
        let mut show = ShowState::default();

        // Initially Internal at 120 BPM.
        let s_internal = shared.update_show_state(&mut show, t0 + Duration::from_millis(500));
        assert_eq!(s_internal.source, ClockSourceKind::Internal);
        assert_eq!(show.clock.bpm, 120.0);
        assert!((show.clock.beat - 1.0).abs() < 1e-9);

        // Hot-swap to Audio at 140 BPM.
        let handled = shared
            .handle_action(&Action::SetClockSource(ClockSourceKind::Audio), t0)
            .expect("switch to registered source");
        assert!(handled);
        assert_eq!(shared.active_kind(), ClockSourceKind::Audio);

        let s_audio = shared.update_show_state(&mut show, t0 + Duration::from_secs(3));
        assert_eq!(s_audio.source, ClockSourceKind::Audio);
        assert_eq!(show.clock.bpm, 140.0);
        assert!((show.clock.beat - 7.0).abs() < 1e-9);

        // Hot-swap back to Internal and adjust BPM via Action.
        shared
            .handle_action(&Action::SetClockSource(ClockSourceKind::Internal), t0)
            .expect("switch back to internal");
        shared
            .handle_action(&Action::SetBpm(128.0), t0 + Duration::from_secs(3))
            .expect("set bpm");
        let s_back = shared.update_show_state(&mut show, t0 + Duration::from_secs(3));
        assert_eq!(s_back.source, ClockSourceKind::Internal);
        assert_eq!(show.clock.bpm, 128.0);
    }

    #[test]
    fn bumpless_handoff_preserves_tempo_and_beat_into_internal_fallback() {
        let t0 = Instant::now();
        let internal = InternalClock::with_start_time(InternalClockConfig::default(), t0);
        let mut manager = ClockManager::with_config(
            ClockManagerConfig {
                bumpless_internal_handoff: true,
                ..ClockManagerConfig::default()
            },
            internal,
        );

        manager.register_source(
            Box::new(MockAudioClock {
                bpm: 132.0,
                quantum: 4.0,
                anchor: t0,
            }),
            true,
        );

        let t1 = t0 + Duration::from_secs(2); // 132 BPM * 2s / 60 = 4.4 beats
        manager
            .select_source(ClockSourceKind::Internal, t1)
            .expect("switch to internal");
        let snap = manager.snapshot(t1);
        assert_eq!(snap.source, ClockSourceKind::Internal);
        assert!((snap.bpm - 132.0).abs() < 1e-9);
        assert!((snap.beat - 4.4).abs() < 1e-9);
    }

    struct IdleDisconnectedLinkMock;
    impl ClockSource for IdleDisconnectedLinkMock {
        fn kind(&self) -> ClockSourceKind {
            ClockSourceKind::AbletonLink
        }

        fn snapshot(&self, now: Instant) -> ClockSnapshot {
            ClockState::from_beat(ClockSourceKind::AbletonLink, 120.0, 0.0, 4.0, false, 0, now)
        }
    }

    #[test]
    fn bumpless_handoff_skips_idle_disconnected_source() {
        let t0 = Instant::now();
        let internal = InternalClock::with_start_time(
            InternalClockConfig {
                initial_bpm: 128.0,
                start_playing: true,
                ..InternalClockConfig::default()
            },
            t0,
        );
        let mut manager = ClockManager::with_config(
            ClockManagerConfig {
                bumpless_internal_handoff: true,
                ..ClockManagerConfig::default()
            },
            internal,
        );
        manager.register_source(Box::new(IdleDisconnectedLinkMock), true);

        manager
            .select_source(ClockSourceKind::Internal, t0 + Duration::from_secs(1))
            .expect("switch to internal");
        let snap = manager.snapshot(t0 + Duration::from_secs(1));
        assert_eq!(snap.source, ClockSourceKind::Internal);
        assert!(snap.is_playing);
        assert!((snap.bpm - 128.0).abs() < 1e-9);
    }
}
