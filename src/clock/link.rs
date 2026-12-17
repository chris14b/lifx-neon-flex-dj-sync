//! Passive Ableton Link peer clock client backed by `rusty_link` (official C++ Link SDK).

use std::net::IpAddr;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Instant;

use rusty_link::{AblLink, SessionState};

use crate::clock::ClockSource;
use crate::error::{LightsError, Result};
use crate::types::{ClockSnapshot, ClockSourceKind, ClockState};

/// Configuration for [`AbletonLinkClock`].
#[derive(Debug, Clone, PartialEq)]
pub struct LinkClockConfig {
    /// Fallback BPM advertised before joining an active Link session.
    pub initial_bpm: f64,
    /// Beats per bar/quantum used for `quantum_phase` calculation.
    pub quantum: f64,
    /// Subscribe to transport start/stop state from Link peers.
    pub start_stop_sync: bool,
    /// Automatically enable Link network discovery upon connection.
    pub auto_enable: bool,
}

impl Default for LinkClockConfig {
    fn default() -> Self {
        Self {
            initial_bpm: 120.0,
            quantum: ClockState::DEFAULT_QUANTUM,
            start_stop_sync: true,
            auto_enable: true,
        }
    }
}

/// Passive Ableton Link peer consumer that tracks tempo, beat, phase, and transport state
/// from an external Link session (such as `rkbx_link`) without overriding peer timing.
#[derive(Clone)]
pub struct AbletonLinkClock {
    link: Arc<AblLink>,
    quantum: Arc<StdMutex<f64>>,
}

impl std::fmt::Debug for AbletonLinkClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let quantum = *self.quantum.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("AbletonLinkClock")
            .field("quantum", &quantum)
            .field("num_peers", &self.link.num_peers())
            .finish_non_exhaustive()
    }
}

impl AbletonLinkClock {
    /// Initializes an Ableton Link peer client and optionally enables network discovery.
    pub async fn connect(config: LinkClockConfig) -> Result<Self> {
        ensure_non_loopback_ipv4()?;

        let safe_bpm = if config.initial_bpm.is_finite() && config.initial_bpm > 0.0 {
            config.initial_bpm
        } else {
            120.0
        };
        let safe_quantum = if config.quantum.is_finite() && config.quantum > 0.0 {
            config.quantum
        } else {
            ClockState::DEFAULT_QUANTUM
        };

        let link = AblLink::new(safe_bpm);
        link.enable_start_stop_sync(config.start_stop_sync);
        if config.auto_enable {
            link.enable(true);
        }

        Ok(Self {
            link: Arc::new(link),
            quantum: Arc::new(StdMutex::new(safe_quantum)),
        })
    }

    /// Enables Link peer discovery and timeline synchronization.
    pub async fn enable(&self) {
        self.link.enable(true);
    }

    /// Disables Link discovery and sends a bye-bye packet to connected peers.
    pub async fn disable(&self) {
        self.link.enable(false);
    }

    /// Returns `true` if Link network discovery is currently enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.link.is_enabled()
    }

    /// Returns the number of peers currently discovered in the joined Link session.
    #[must_use]
    pub fn num_peers(&self) -> usize {
        self.link.num_peers() as usize
    }

    /// Returns the configured quantum (beats per bar).
    #[must_use]
    pub fn quantum(&self) -> f64 {
        *self.quantum.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ClockSource for AbletonLinkClock {
    fn kind(&self) -> ClockSourceKind {
        ClockSourceKind::AbletonLink
    }

    fn snapshot(&self, now: Instant) -> ClockSnapshot {
        let mut session = SessionState::new();
        self.link.capture_app_session_state(&mut session);
        let link_time = self.link.clock_micros();
        let peers = self.link.num_peers() as usize;
        let quantum = *self.quantum.lock().unwrap_or_else(PoisonError::into_inner);

        let bpm = session.tempo();
        let beat = session.beat_at_time(link_time, quantum);
        let is_playing = session.is_playing();

        ClockState::from_beat(
            ClockSourceKind::AbletonLink,
            bpm,
            beat,
            quantum,
            is_playing,
            peers,
            now,
        )
    }

    fn set_quantum(&mut self, quantum: f64) {
        if quantum.is_finite() && quantum > 0.0 {
            *self.quantum.lock().unwrap_or_else(PoisonError::into_inner) = quantum;
        }
    }
}

/// Checks that at least one non-loopback IPv4 interface is active before constructing
/// `AblLink`.
fn ensure_non_loopback_ipv4() -> Result<()> {
    let addrs = if_addrs::get_if_addrs()?;
    let has_usable = addrs.iter().any(|iface| {
        matches!(iface.ip(), IpAddr::V4(v4) if !v4.is_loopback())
    });
    if has_usable {
        Ok(())
    } else {
        Err(LightsError::Io(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no non-loopback IPv4 interface available for Ableton Link",
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::sleep;

    use super::*;

    #[tokio::test]
    async fn link_client_syncs_tempo_and_transport_from_external_peer() {
        let peer = AblLink::new(136.0);
        peer.enable_start_stop_sync(true);
        peer.enable(true);

        let client = AbletonLinkClock::connect(LinkClockConfig {
            initial_bpm: 120.0,
            quantum: 4.0,
            start_stop_sync: true,
            auto_enable: true,
        })
        .await
        .expect("connect AbletonLinkClock");

        assert!(client.is_enabled());

        // Phase 1: Wait for peer discovery and initial session tempo sync (120 -> ~136 BPM).
        let mut discovered_and_synced = false;
        for _ in 0..160 {
            let snap = client.snapshot(Instant::now());
            if snap.link_peers >= 1 && (snap.bpm - 136.0).abs() < 0.2 {
                assert!((0.0..1.0).contains(&snap.beat_phase));
                assert!((0.0..4.0).contains(&snap.quantum_phase));
                discovered_and_synced = true;
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert!(
            discovered_and_synced,
            "AbletonLinkClock failed to discover peer and sync initial tempo (last snapshot: {:?})",
            client.snapshot(Instant::now())
        );

        // Phase 2: Commit transport start & tempo change from the external peer and verify propagation.
        let mut updated_state = SessionState::new();
        peer.capture_app_session_state(&mut updated_state);
        let now_micros = peer.clock_micros();
        updated_state.set_tempo(144.0, now_micros);
        updated_state.set_is_playing(true, now_micros);
        peer.commit_app_session_state(&updated_state);

        let mut updates_synced = false;
        for _ in 0..120 {
            let snap = client.snapshot(Instant::now());
            if (snap.bpm - 144.0).abs() < 0.2 && snap.is_playing {
                assert!((0.0..1.0).contains(&snap.beat_phase));
                assert!((0.0..4.0).contains(&snap.quantum_phase));
                updates_synced = true;
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert!(
            updates_synced,
            "AbletonLinkClock failed to adopt peer transport/tempo update (last snapshot: {:?})",
            client.snapshot(Instant::now())
        );

        client.disable().await;
        peer.enable(false);
        assert!(!client.is_enabled());
        assert_eq!(client.num_peers(), 0);
    }
}
