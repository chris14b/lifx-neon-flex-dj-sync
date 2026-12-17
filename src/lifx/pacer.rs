//! Phase-aligned non-blocking UDP frame pacer and telemetry for LIFX LAN control.
//!
//! Dispatches 60-zone [`ZoneFrame`] updates over a connected unicast UDP socket
//! (`SetExtendedColorZones`, packet `510`, `ack_required = false`, `res_required = false`)
//! while enforcing a configurable frame-rate ceiling, minimum inter-packet guard
//! interval, duplicate suppression, latest-wins coalescing, and immediate priority
//! preemption for beat boundaries and manual overrides.

use std::collections::VecDeque;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use tracing::warn;

use crate::error::{LightsError, Result};
use crate::lifx::discovery::DiscoveredDevice;
use crate::lifx::protocol::{
    FrameHeader, LifxPayload, LifxTarget, PKT_GET_EXTENDED_COLOR_ZONES, PKT_SET_WAVEFORM,
    SET_EXTENDED_COLOR_ZONES_PACKET_LEN, WaveformParams, decode_packet, encode_packet,
    encode_zone_frame_into,
};
use crate::types::{Hsbk, ZONE_COUNT, ZoneFrame};

/// Default maximum steady-state frame rate (Hz) for LIFX Neon Flex UDP updates.
pub const DEFAULT_MAX_FPS: u16 = 25;

/// Default minimum inter-packet guard interval to avoid saturating device Wi-Fi buffers.
pub const DEFAULT_MIN_GUARD_INTERVAL: Duration = Duration::from_millis(8);

/// Default rolling window duration used for calculating actual FPS.
pub const DEFAULT_FPS_WINDOW: Duration = Duration::from_secs(1);

/// Dispatch priority determining whether a frame obeys the regular cadence or preempts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum FramePriority {
    /// Regular render-loop frame paced to `max_fps`.
    #[default]
    Normal = 0,
    /// Beat-boundary tick that preempts the regular cadence wait.
    Beat = 1,
    /// Manual override event (e.g., strobe or blackout) with highest preemption priority.
    Override = 2,
}

impl FramePriority {
    /// Returns `true` when this priority preempts the regular cadence wait.
    #[must_use]
    pub const fn is_priority(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// Tuning parameters for [`FramePacer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacerConfig {
    /// Maximum steady-state send rate for [`FramePriority::Normal`] frames (Hz).
    pub max_fps: u16,
    /// Minimum inter-packet guard interval enforced even on priority preemption.
    pub min_guard_interval: Duration,
    /// When `true`, frames identical to the last transmitted frame are skipped.
    pub deduplicate_frames: bool,
    /// Rolling time window over which `actual_fps` is computed.
    pub fps_window: Duration,
    /// Default LIFX transition duration (ms) applied by [`PacerHandle::submit`].
    pub default_duration_ms: u32,
}

impl Default for PacerConfig {
    fn default() -> Self {
        Self {
            max_fps: DEFAULT_MAX_FPS,
            min_guard_interval: DEFAULT_MIN_GUARD_INTERVAL,
            deduplicate_frames: true,
            fps_window: DEFAULT_FPS_WINDOW,
            default_duration_ms: 0,
        }
    }
}

impl PacerConfig {
    /// Creates a [`PacerConfig`] with the given `max_fps` and default guard/telemetry settings.
    #[must_use]
    pub fn with_max_fps(max_fps: u16) -> Self {
        Self {
            max_fps,
            ..Self::default()
        }
    }

    /// Validates configuration values.
    pub fn validate(&self) -> Result<()> {
        if self.max_fps == 0 {
            return Err(LightsError::InvalidInput(
                "pacer max_fps must be greater than 0".to_owned(),
            ));
        }
        if self.fps_window.is_zero() {
            return Err(LightsError::InvalidInput(
                "pacer fps_window must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }

    /// Minimum interval between consecutive [`FramePriority::Normal`] packets.
    #[must_use]
    pub fn cadence_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.max_fps.max(1)))
    }

    /// Effective minimum guard interval (capped so priority frames are never slower than normal cadence).
    #[must_use]
    pub fn effective_guard_interval(&self) -> Duration {
        self.min_guard_interval.min(self.cadence_interval())
    }
}

/// Live telemetry snapshot exposed by [`FramePacer`] and [`PacerHandle`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PacerTelemetry {
    /// Measured outgoing packet rate (frames/sec) over the configured rolling window.
    pub actual_fps: f64,
    /// Total frames successfully dispatched over the transport.
    pub sent_frames: u64,
    /// Dispatched frames that carried [`FramePriority::Beat`] or [`FramePriority::Override`].
    pub priority_dispatches: u64,
    /// Incoming frames overwritten/dropped in the pending slot before transmission.
    pub coalesced_frames: u64,
    /// Frames skipped because they matched the last successfully transmitted frame.
    pub skipped_duplicate_frames: u64,
    /// Transport send errors encountered by the dispatch loop.
    pub send_errors: u64,
    /// Send-queue latency of the most recently dispatched frame (enqueue to send completion).
    pub last_queue_latency: Option<Duration>,
    /// Maximum observed send-queue latency since start or last reset.
    pub max_queue_latency: Option<Duration>,
    /// Mean send-queue latency across all sent frames since start or last reset.
    pub avg_queue_latency: Option<Duration>,
}

impl PacerTelemetry {
    /// Total frames dropped/coalesced in the pending slot before transmission.
    #[must_use]
    pub const fn dropped_or_coalesced_frames(&self) -> u64 {
        self.coalesced_frames
    }
}

/// Asynchronous packet sink abstraction used by the pacer dispatch loop.
pub trait PacketTransport: Send + 'static {
    /// Sends an encoded LIFX packet to the target device and returns bytes written.
    fn send_packet<'a>(
        &'a mut self,
        packet: &'a [u8],
    ) -> impl Future<Output = Result<usize>> + Send + 'a;
}

/// Connected unicast UDP socket transport targeting a single LIFX device.
#[derive(Debug)]
pub struct ConnectedUdpTransport {
    socket: UdpSocket,
    peer_addr: SocketAddr,
}

impl ConnectedUdpTransport {
    /// Binds an ephemeral local UDP socket and connects it to `remote_addr`.
    pub async fn connect(remote_addr: SocketAddr) -> Result<Self> {
        let bind_addr = match remote_addr {
            SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        let socket = UdpSocket::bind(bind_addr).await?;
        socket.connect(remote_addr).await?;
        Ok(Self {
            socket,
            peer_addr: remote_addr,
        })
    }

    /// Wraps an already-connected `tokio::net::UdpSocket`.
    pub fn from_connected_socket(socket: UdpSocket) -> Result<Self> {
        let peer_addr = socket.peer_addr()?;
        Ok(Self { socket, peer_addr })
    }

    /// Local bound socket address.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket.local_addr().map_err(LightsError::Io)
    }

    /// Connected remote LIFX device socket address.
    #[must_use]
    pub const fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }
}

impl PacketTransport for ConnectedUdpTransport {
    async fn send_packet<'a>(&'a mut self, packet: &'a [u8]) -> Result<usize> {
        self.socket.send(packet).await.map_err(LightsError::Io)
    }
}

/// Thread-safe handle to attach or detach a live UDP socket on [`SwitchableUdpTransport`].
#[derive(Debug, Clone)]
pub struct SwitchableTransportHandle {
    socket: Arc<RwLock<Option<Arc<UdpSocket>>>>,
}

impl SwitchableTransportHandle {
    /// Attaches an already-connected `UdpSocket` for live packet transmission.
    pub fn attach_socket(&self, socket: Arc<UdpSocket>) {
        *self
            .socket
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(socket);
    }

    /// Binds an ephemeral UDP socket, connects it to `remote_addr`, updates `pacer` target,
    /// and attaches it for immediate transmission.
    pub async fn connect_to(
        &self,
        pacer: &PacerHandle,
        remote_addr: SocketAddr,
        target: LifxTarget,
    ) -> Result<()> {
        let bind_addr = match remote_addr {
            SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        let socket = UdpSocket::bind(bind_addr).await?;
        socket.connect(remote_addr).await?;
        pacer.set_target(target);
        self.attach_socket(Arc::new(socket));
        Ok(())
    }

    /// Connects to a discovered LIFX device and updates `pacer` target.
    pub async fn connect_device(
        &self,
        pacer: &PacerHandle,
        device: &DiscoveredDevice,
        source: u32,
    ) -> Result<()> {
        self.connect_to(
            pacer,
            device.socket_addr(),
            LifxTarget::new(source, device.mac),
        )
        .await
    }

    /// Detaches the active UDP socket, reverting to offline preview mode without errors.
    pub fn detach(&self) {
        *self
            .socket
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Returns `true` when a live UDP socket is currently attached.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.socket
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Queries the connected LIFX device for its current 60-zone colors using
    /// `GetExtendedColorZones` (`511`) and awaits `StateExtendedColorZones` (`512`)
    /// up to `timeout`. Returns `None` if no socket is attached or the query times out.
    pub async fn query_extended_color_zones(
        &self,
        target: LifxTarget,
        timeout: Duration,
    ) -> Option<[Hsbk; ZONE_COUNT]> {
        let socket = {
            self.socket
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .map(Arc::clone)
        }?;

        let header = FrameHeader::query(
            target.source,
            target.mac,
            false,
            1,
            PKT_GET_EXTENDED_COLOR_ZONES,
        );
        let mut tx_buf = [0u8; 64];
        let len = encode_packet(header, &LifxPayload::GetExtendedColorZones, &mut tx_buf).ok()?;
        socket.send(&tx_buf[..len]).await.ok()?;

        let deadline = Instant::now() + timeout;
        let mut rx_buf = [0u8; 1024];
        while let Ok(Ok(n)) = tokio::time::timeout_at(deadline, socket.recv(&mut rx_buf)).await {
            if let Ok((_, LifxPayload::StateExtendedColorZones(state))) =
                decode_packet(&rx_buf[..n])
            {
                let mut zones = [Hsbk::OFF; ZONE_COUNT];
                let start = usize::from(state.zone_index);
                let count = usize::from(state.colors_count);
                for (offset, &color) in state.colors.iter().take(count).enumerate() {
                    let idx = start + offset;
                    if idx < ZONE_COUNT {
                        zones[idx] = color;
                    }
                }
                return Some(zones);
            }
        }
        None
    }
}

/// Hot-swappable UDP transport allowing the pacer and render engine to start immediately
/// in offline preview mode and attach a real LIFX device socket once discovered.
#[derive(Debug)]
pub struct SwitchableUdpTransport {
    socket: Arc<RwLock<Option<Arc<UdpSocket>>>>,
}

impl SwitchableUdpTransport {
    /// Creates a detached [`SwitchableUdpTransport`] and its cloneable control handle.
    #[must_use]
    pub fn new() -> (Self, SwitchableTransportHandle) {
        let socket = Arc::new(RwLock::new(None));
        (
            Self {
                socket: Arc::clone(&socket),
            },
            SwitchableTransportHandle { socket },
        )
    }
}

impl PacketTransport for SwitchableUdpTransport {
    async fn send_packet<'a>(&'a mut self, packet: &'a [u8]) -> Result<usize> {
        let maybe_sock = self
            .socket
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(sock) = maybe_sock {
            sock.send(packet).await.map_err(LightsError::Io)
        } else {
            Ok(packet.len())
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingFrame {
    frame: ZoneFrame,
    duration_ms: u32,
    priority: FramePriority,
    enqueued_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct PendingWaveform {
    params: WaveformParams,
    suppress_zones_for: Duration,
    enqueued_at: Instant,
}

#[derive(Debug, Default)]
struct PendingSlot {
    pending: Option<PendingFrame>,
    pending_waveform: Option<PendingWaveform>,
    zone_hold: bool,
    closed: bool,
}

#[derive(Debug, Default)]
struct LatencyAndWindow {
    recent_sends: VecDeque<Instant>,
    last_queue_latency: Option<Duration>,
    max_queue_latency: Option<Duration>,
    total_queue_latency_nanos: u128,
    latency_sample_count: u64,
}

#[derive(Debug, Default)]
struct TelemetryStore {
    sent_frames: AtomicU64,
    priority_dispatches: AtomicU64,
    coalesced_frames: AtomicU64,
    skipped_duplicate_frames: AtomicU64,
    send_errors: AtomicU64,
    window: Mutex<LatencyAndWindow>,
}

impl TelemetryStore {
    fn record_send(&self, sent_at: Instant, latency: Duration, is_priority: bool, fps_window: Duration) {
        self.sent_frames.fetch_add(1, Ordering::Relaxed);
        if is_priority {
            self.priority_dispatches.fetch_add(1, Ordering::Relaxed);
        }

        let mut guard = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        prune_window(&mut guard.recent_sends, sent_at, fps_window);
        guard.recent_sends.push_back(sent_at);
        guard.last_queue_latency = Some(latency);
        guard.max_queue_latency = Some(
            guard
                .max_queue_latency
                .map_or(latency, |prev| prev.max(latency)),
        );
        guard.total_queue_latency_nanos = guard
            .total_queue_latency_nanos
            .saturating_add(latency.as_nanos());
        guard.latency_sample_count = guard.latency_sample_count.saturating_add(1);
    }

    fn snapshot(&self, now: Instant, fps_window: Duration) -> PacerTelemetry {
        let mut guard = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        prune_window(&mut guard.recent_sends, now, fps_window);

        let actual_fps = if fps_window.is_zero() {
            0.0
        } else {
            guard.recent_sends.len() as f64 / fps_window.as_secs_f64()
        };

        let avg_queue_latency = if guard.latency_sample_count > 0 {
            let avg_nanos =
                guard.total_queue_latency_nanos / u128::from(guard.latency_sample_count);
            let clamped = u64::try_from(avg_nanos).unwrap_or(u64::MAX);
            Some(Duration::from_nanos(clamped))
        } else {
            None
        };

        PacerTelemetry {
            actual_fps,
            sent_frames: self.sent_frames.load(Ordering::Relaxed),
            priority_dispatches: self.priority_dispatches.load(Ordering::Relaxed),
            coalesced_frames: self.coalesced_frames.load(Ordering::Relaxed),
            skipped_duplicate_frames: self.skipped_duplicate_frames.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            last_queue_latency: guard.last_queue_latency,
            max_queue_latency: guard.max_queue_latency,
            avg_queue_latency,
        }
    }

    fn reset(&self) {
        self.sent_frames.store(0, Ordering::Relaxed);
        self.priority_dispatches.store(0, Ordering::Relaxed);
        self.coalesced_frames.store(0, Ordering::Relaxed);
        self.skipped_duplicate_frames.store(0, Ordering::Relaxed);
        self.send_errors.store(0, Ordering::Relaxed);

        let mut guard = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        guard.recent_sends.clear();
        guard.last_queue_latency = None;
        guard.max_queue_latency = None;
        guard.total_queue_latency_nanos = 0;
        guard.latency_sample_count = 0;
    }
}

fn prune_window(recent_sends: &mut VecDeque<Instant>, now: Instant, fps_window: Duration) {
    while let Some(&front) = recent_sends.front() {
        if now.saturating_duration_since(front) >= fps_window {
            recent_sends.pop_front();
        } else {
            break;
        }
    }
}

#[derive(Debug)]
struct SharedPacerState {
    target: Mutex<LifxTarget>,
    target_epoch: AtomicU64,
    config: PacerConfig,
    pending: Mutex<PendingSlot>,
    notify: Notify,
    telemetry: TelemetryStore,
}

/// Cloneable non-blocking handle for submitting frames and reading telemetry from any thread.
#[derive(Debug, Clone)]
pub struct PacerHandle {
    shared: Arc<SharedPacerState>,
}

impl PacerHandle {
    /// Submits a 60-zone [`ZoneFrame`] using [`PacerConfig::default_duration_ms`].
    ///
    /// Never blocks or allocates; if a lower-or-equal-priority frame is already waiting
    /// for dispatch, the newer frame replaces it (latest-wins coalescing).
    pub fn submit(&self, frame: ZoneFrame, priority: FramePriority) {
        self.submit_with_duration(frame, self.shared.config.default_duration_ms, priority);
    }

    /// Submits a 60-zone [`ZoneFrame`] with an explicit transition duration in milliseconds.
    pub fn submit_with_duration(&self, frame: ZoneFrame, duration_ms: u32, priority: FramePriority) {
        let enqueued_at = Instant::now();
        let should_notify = {
            let mut slot = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if slot.closed {
                return;
            }
            match slot.pending {
                Some(existing) if priority < existing.priority => {
                    // Retain the higher-priority pending frame so a normal burst cannot clobber
                    // an un-dispatched beat or manual override waiting for the guard interval.
                    self.shared
                        .telemetry
                        .coalesced_frames
                        .fetch_add(1, Ordering::Relaxed);
                    false
                }
                Some(_) => {
                    slot.pending = Some(PendingFrame {
                        frame,
                        duration_ms,
                        priority,
                        enqueued_at,
                    });
                    self.shared
                        .telemetry
                        .coalesced_frames
                        .fetch_add(1, Ordering::Relaxed);
                    true
                }
                None => {
                    slot.pending = Some(PendingFrame {
                        frame,
                        duration_ms,
                        priority,
                        enqueued_at,
                    });
                    true
                }
            }
        };

        if should_notify {
            self.shared.notify.notify_one();
        }
    }

    /// Submits a hardware-timed LIFX `SetWaveform` (`103`) command at highest priority
    /// (bypassing the normal FPS cadence while obeying `min_guard_interval`).
    ///
    /// Suppresses `SetExtendedColorZones` transmissions for `suppress_zones_for` so ongoing
    /// zone frames do not interrupt the hardware waveform pulse.
    pub fn submit_waveform(&self, params: WaveformParams, suppress_zones_for: Duration) {
        let enqueued_at = Instant::now();
        {
            let mut slot = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if slot.closed {
                return;
            }
            if slot.pending_waveform.is_some() {
                self.shared
                    .telemetry
                    .coalesced_frames
                    .fetch_add(1, Ordering::Relaxed);
            }
            slot.pending_waveform = Some(PendingWaveform {
                params,
                suppress_zones_for,
                enqueued_at,
            });
        }
        self.shared.notify.notify_one();
    }

    /// Holds or releases normal `SetExtendedColorZones` transmission (used during active
    /// `SetWaveform` strobe loops so intermediate frames don't clobber firmware pulses).
    ///
    /// Releasing the hold clears frame deduplication so the current scene immediately restores.
    pub fn set_zone_hold(&self, hold: bool) {
        let changed = {
            let mut slot = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if slot.zone_hold == hold {
                false
            } else {
                slot.zone_hold = hold;
                true
            }
        };
        if changed {
            if !hold {
                self.shared.target_epoch.fetch_add(1, Ordering::Release);
            }
            self.shared.notify.notify_one();
        }
    }

    /// Returns a live [`PacerTelemetry`] snapshot.
    #[must_use]
    pub fn telemetry(&self) -> PacerTelemetry {
        self.shared
            .telemetry
            .snapshot(Instant::now(), self.shared.config.fps_window)
    }

    /// Resets accumulated telemetry counters and latency statistics.
    pub fn reset_telemetry(&self) {
        self.shared.telemetry.reset();
    }

    /// Returns the active pacer configuration.
    #[must_use]
    pub fn config(&self) -> &PacerConfig {
        &self.shared.config
    }

    /// Returns the LIFX target addressing pair used for outgoing packets.
    #[must_use]
    pub fn target(&self) -> LifxTarget {
        *self
            .shared
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Updates the LIFX target addressing pair and clears frame deduplication state so the
    /// next rendered frame transmits immediately.
    pub fn set_target(&self, target: LifxTarget) {
        *self
            .shared
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = target;
        self.shared.target_epoch.fetch_add(1, Ordering::Release);
        self.shared.notify.notify_one();
    }

    /// Returns `true` once the pacer has been shut down.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }
}

/// Dedicated non-blocking UDP frame pacer owning the background dispatch task.
#[derive(Debug)]
pub struct FramePacer {
    handle: PacerHandle,
    remote_addr: Option<SocketAddr>,
    task: Option<JoinHandle<()>>,
}

impl FramePacer {
    /// Connects a unicast UDP socket to `remote_addr` and spawns the dispatch loop.
    pub async fn connect(
        remote_addr: SocketAddr,
        target: LifxTarget,
        config: PacerConfig,
    ) -> Result<Self> {
        config.validate()?;
        let transport = ConnectedUdpTransport::connect(remote_addr).await?;
        let mut pacer = Self::spawn_with_transport(transport, target, config)?;
        pacer.remote_addr = Some(remote_addr);
        Ok(pacer)
    }

    /// Connects a unicast UDP socket to a discovered LIFX device and spawns the dispatch loop.
    pub async fn from_device(
        device: &DiscoveredDevice,
        source: u32,
        config: PacerConfig,
    ) -> Result<Self> {
        Self::connect(
            device.socket_addr(),
            LifxTarget::new(source, device.mac),
            config,
        )
        .await
    }

    /// Spawns the dispatch loop using an arbitrary [`PacketTransport`] (useful for tests).
    pub fn spawn_with_transport<T: PacketTransport>(
        transport: T,
        target: LifxTarget,
        config: PacerConfig,
    ) -> Result<Self> {
        config.validate()?;
        let shared = Arc::new(SharedPacerState {
            target: Mutex::new(target),
            target_epoch: AtomicU64::new(0),
            config,
            pending: Mutex::new(PendingSlot::default()),
            notify: Notify::new(),
            telemetry: TelemetryStore::default(),
        });

        let task_shared = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            run_pacer_loop(task_shared, transport).await;
        });

        Ok(Self {
            handle: PacerHandle { shared },
            remote_addr: None,
            task: Some(task),
        })
    }

    /// Returns a cloneable [`PacerHandle`] for submitting frames and reading telemetry.
    #[must_use]
    pub fn handle(&self) -> PacerHandle {
        self.handle.clone()
    }

    /// Submits a 60-zone [`ZoneFrame`] using [`PacerConfig::default_duration_ms`].
    pub fn submit(&self, frame: ZoneFrame, priority: FramePriority) {
        self.handle.submit(frame, priority);
    }

    /// Submits a 60-zone [`ZoneFrame`] with an explicit transition duration in milliseconds.
    pub fn submit_with_duration(&self, frame: ZoneFrame, duration_ms: u32, priority: FramePriority) {
        self.handle
            .submit_with_duration(frame, duration_ms, priority);
    }

    /// Returns a live [`PacerTelemetry`] snapshot.
    #[must_use]
    pub fn telemetry(&self) -> PacerTelemetry {
        self.handle.telemetry()
    }

    /// Resets accumulated telemetry counters and latency statistics.
    pub fn reset_telemetry(&self) {
        self.handle.reset_telemetry();
    }

    /// Returns the active pacer configuration.
    #[must_use]
    pub fn config(&self) -> &PacerConfig {
        self.handle.config()
    }

    /// Returns the LIFX target addressing pair.
    #[must_use]
    pub fn target(&self) -> LifxTarget {
        self.handle.target()
    }

    /// Returns the connected device socket address, if created via [`Self::connect`] or [`Self::from_device`].
    #[must_use]
    pub const fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote_addr
    }

    /// Gracefully stops the dispatch loop and waits for the background task to exit.
    pub async fn shutdown(mut self) -> Result<()> {
        self.signal_close();
        if let Some(task) = self.task.take() {
            task.await.map_err(|err| {
                LightsError::Io(std::io::Error::other(format!(
                    "pacer task panicked during shutdown: {err}"
                )))
            })?;
        }
        Ok(())
    }

    fn signal_close(&self) {
        {
            let mut slot = self
                .handle
                .shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            slot.closed = true;
        }
        self.handle.shared.notify.notify_one();
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        self.signal_close();
    }
}

async fn run_pacer_loop<T: PacketTransport>(shared: Arc<SharedPacerState>, mut transport: T) {
    let cadence_interval = shared.config.cadence_interval();
    let guard_interval = shared.config.effective_guard_interval();
    let deduplicate = shared.config.deduplicate_frames;

    let mut sequence: u8 = 0;
    let mut last_send_at: Option<Instant> = None;
    let mut last_sent_frame: Option<ZoneFrame> = None;
    let mut suppress_zones_until: Option<Instant> = None;
    let mut observed_epoch = shared.target_epoch.load(Ordering::Acquire);
    let mut pkt_buf = [0u8; SET_EXTENDED_COLOR_ZONES_PACKET_LEN];

    loop {
        let current_epoch = shared.target_epoch.load(Ordering::Acquire);
        if current_epoch != observed_epoch {
            observed_epoch = current_epoch;
            last_sent_frame = None;
            suppress_zones_until = None;
        }

        enum LoopWait {
            Idle,
            Until(Instant),
            Close,
        }

        let mut dispatch_frame: Option<PendingFrame> = None;
        let mut dispatch_waveform: Option<PendingWaveform> = None;
        let wait = {
            let mut slot = shared.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.closed {
                LoopWait::Close
            } else if slot.pending_waveform.is_some() {
                let wait_until = last_send_at.and_then(|last| {
                    let ready_at = last + guard_interval;
                    if Instant::now() >= ready_at {
                        None
                    } else {
                        Some(ready_at)
                    }
                });
                match wait_until {
                    Some(deadline) => LoopWait::Until(deadline),
                    None => {
                        dispatch_waveform = slot.pending_waveform.take();
                        LoopWait::Idle
                    }
                }
            } else if slot.zone_hold {
                LoopWait::Idle
            } else if let Some(until) = suppress_zones_until
                && Instant::now() < until
            {
                LoopWait::Until(until)
            } else if let Some(candidate) = slot.pending {
                if deduplicate && last_sent_frame.as_ref() == Some(&candidate.frame) {
                    slot.pending = None;
                    shared
                        .telemetry
                        .skipped_duplicate_frames
                        .fetch_add(1, Ordering::Relaxed);
                    LoopWait::Idle
                } else {
                    let wait_until = last_send_at.and_then(|last| {
                        let interval = if candidate.priority.is_priority() {
                            guard_interval
                        } else {
                            cadence_interval
                        };
                        let ready_at = last + interval;
                        if Instant::now() >= ready_at {
                            None
                        } else {
                            Some(ready_at)
                        }
                    });

                    match wait_until {
                        Some(deadline) => LoopWait::Until(deadline),
                        None => {
                            dispatch_frame = slot.pending.take();
                            LoopWait::Idle
                        }
                    }
                }
            } else {
                LoopWait::Idle
            }
        };

        if let Some(wf) = dispatch_waveform {
            sequence = sequence.wrapping_add(1);
            let target = *shared
                .target
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let payload = LifxPayload::SetWaveform(wf.params);
            let encoded = FrameHeader::live(
                target.source,
                target.mac,
                sequence,
                PKT_SET_WAVEFORM,
                payload.wire_len(),
            )
            .and_then(|header| encode_packet(header, &payload, &mut pkt_buf));
            match encoded {
                Ok(len) => match transport.send_packet(&pkt_buf[..len]).await {
                    Ok(_) => {
                        let now = Instant::now();
                        last_send_at = Some(now);
                        last_sent_frame = None;
                        suppress_zones_until = if wf.suppress_zones_for.is_zero() {
                            None
                        } else {
                            Some(now + wf.suppress_zones_for)
                        };
                        let latency = now.saturating_duration_since(wf.enqueued_at);
                        shared.telemetry.record_send(
                            now,
                            latency,
                            true,
                            shared.config.fps_window,
                        );
                    }
                    Err(err) => {
                        last_send_at = Some(Instant::now());
                        shared.telemetry.send_errors.fetch_add(1, Ordering::Relaxed);
                        warn!(error = %err, "Failed to send LIFX SetWaveform packet");
                    }
                },
                Err(err) => {
                    shared.telemetry.send_errors.fetch_add(1, Ordering::Relaxed);
                    warn!(error = %err, "Failed to encode LIFX SetWaveform packet");
                }
            }
            continue;
        }

        if let Some(frame_to_send) = dispatch_frame {
            sequence = sequence.wrapping_add(1);
            let target = *shared
                .target
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let encoded = encode_zone_frame_into(
                &mut pkt_buf,
                target,
                sequence,
                frame_to_send.duration_ms,
                &frame_to_send.frame,
            );

            match encoded {
                Ok(len) => match transport.send_packet(&pkt_buf[..len]).await {
                    Ok(_) => {
                        let now = Instant::now();
                        last_send_at = Some(now);
                        last_sent_frame = Some(frame_to_send.frame);
                        let latency = now.saturating_duration_since(frame_to_send.enqueued_at);
                        shared.telemetry.record_send(
                            now,
                            latency,
                            frame_to_send.priority.is_priority(),
                            shared.config.fps_window,
                        );
                    }
                    Err(err) => {
                        last_send_at = Some(Instant::now());
                        shared.telemetry.send_errors.fetch_add(1, Ordering::Relaxed);
                        warn!(error = %err, "Failed to send LIFX UDP frame");
                    }
                },
                Err(err) => {
                    shared.telemetry.send_errors.fetch_add(1, Ordering::Relaxed);
                    warn!(error = %err, "Failed to encode LIFX SetExtendedColorZones frame");
                }
            }
            continue;
        }

        match wait {
            LoopWait::Close => break,
            LoopWait::Idle => {
                shared.notify.notified().await;
            }
            LoopWait::Until(deadline) => {
                tokio::select! {
                    biased;
                    _ = shared.notify.notified() => {}
                    _ = sleep_until(deadline) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifx::DEFAULT_SOURCE_ID;
    use crate::lifx::protocol::{LifxPayload, MacAddress, Waveform, decode_packet};
    use crate::types::Hsbk;

    #[derive(Debug, Clone)]
    struct RecordedPacket {
        sent_at: Instant,
        bytes: Vec<u8>,
    }

    #[derive(Debug, Default, Clone)]
    struct MockTransport {
        sent: Arc<Mutex<Vec<RecordedPacket>>>,
        fail_sends: bool,
    }

    impl MockTransport {
        fn new() -> (Self, Arc<Mutex<Vec<RecordedPacket>>>) {
            let sent = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    sent: Arc::clone(&sent),
                    fail_sends: false,
                },
                sent,
            )
        }
    }

    impl PacketTransport for MockTransport {
        async fn send_packet<'a>(&'a mut self, packet: &'a [u8]) -> Result<usize> {
            if self.fail_sends {
                return Err(LightsError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "simulated UDP failure",
                )));
            }
            self.sent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(RecordedPacket {
                    sent_at: Instant::now(),
                    bytes: packet.to_vec(),
                });
            Ok(packet.len())
        }
    }

    fn test_target() -> LifxTarget {
        LifxTarget::new(
            DEFAULT_SOURCE_ID,
            MacAddress([0xd0, 0x73, 0xd5, 0x11, 0x22, 0x33]),
        )
    }

    fn solid_frame(hue_step: u16) -> ZoneFrame {
        ZoneFrame::filled(Hsbk::new(hue_step, 65535, 32768, Hsbk::DEFAULT_KELVIN))
    }

    #[test]
    fn config_validation_rejects_zero_fps_or_window() {
        let bad_fps = PacerConfig {
            max_fps: 0,
            ..PacerConfig::default()
        };
        assert!(bad_fps.validate().is_err());

        let bad_win = PacerConfig {
            fps_window: Duration::ZERO,
            ..PacerConfig::default()
        };
        assert!(bad_win.validate().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiting_and_latest_wins_coalescing_under_burst() {
        let (transport, sent) = MockTransport::new();
        let config = PacerConfig {
            max_fps: 25, // 40ms cadence
            min_guard_interval: Duration::from_millis(8),
            deduplicate_frames: true,
            fps_window: Duration::from_secs(1),
            default_duration_ms: 0,
        };
        let pacer = FramePacer::spawn_with_transport(transport, test_target(), config)
            .expect("spawn pacer");

        // Submit a burst of 10 distinct frames within 1ms; frame 1 sends immediately,
        // frames 2..9 are coalesced, and frame 10 dispatches at +40ms.
        for i in 1..=10u16 {
            pacer.submit(solid_frame(i * 1000), FramePriority::Normal);
            tokio::task::yield_now().await;
        }

        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Before the 40ms cadence elapses, no second packet should be sent.
        tokio::time::advance(Duration::from_millis(35)).await;
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Advancing past 40ms dispatches only the latest frame (i = 10).
        tokio::time::advance(Duration::from_millis(6)).await;
        tokio::task::yield_now().await;

        let packets = sent.lock().expect("lock").clone();
        assert_eq!(packets.len(), 2);

        let (hdr1, payload1) = decode_packet(&packets[0].bytes).expect("decode first");
        let (hdr2, payload2) = decode_packet(&packets[1].bytes).expect("decode second");
        assert!(!hdr1.ack_required);
        assert!(!hdr1.res_required);
        assert_eq!(hdr1.sequence, 1);
        assert_eq!(hdr2.sequence, 2);

        match payload1 {
            LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].hue, 1000),
            other => panic!("unexpected payload: {other:?}"),
        }
        match payload2 {
            LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].hue, 10_000),
            other => panic!("unexpected payload: {other:?}"),
        }

        let stats = pacer.telemetry();
        assert_eq!(stats.sent_frames, 2);
        assert_eq!(stats.coalesced_frames, 8);
        assert_eq!(stats.priority_dispatches, 0);

        pacer.shutdown().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn duplicate_frames_are_suppressed_without_consuming_budget() {
        let (transport, sent) = MockTransport::new();
        let config = PacerConfig {
            max_fps: 25,
            min_guard_interval: Duration::from_millis(8),
            deduplicate_frames: true,
            fps_window: Duration::from_secs(1),
            default_duration_ms: 0,
        };
        let pacer = FramePacer::spawn_with_transport(transport, test_target(), config)
            .expect("spawn pacer");

        let frame_a = solid_frame(5000);
        pacer.submit(frame_a, FramePriority::Normal);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Submit the exact same frame repeatedly across multiple cadence intervals.
        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(50)).await;
            pacer.submit(frame_a, FramePriority::Normal);
            tokio::task::yield_now().await;
        }

        assert_eq!(sent.lock().expect("lock").len(), 1);
        let stats = pacer.telemetry();
        assert_eq!(stats.sent_frames, 1);
        assert_eq!(stats.skipped_duplicate_frames, 10);

        // Changing a single zone immediately causes the next cadence slot to transmit.
        let mut frame_b = frame_a;
        frame_b[59].hue = 42_000;
        pacer.submit(frame_b, FramePriority::Normal);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 2);

        pacer.shutdown().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn priority_preemption_bypasses_cadence_and_respects_guard_interval() {
        let (transport, sent) = MockTransport::new();
        let config = PacerConfig {
            max_fps: 25, // 40ms cadence
            min_guard_interval: Duration::from_millis(8),
            deduplicate_frames: true,
            fps_window: Duration::from_secs(1),
            default_duration_ms: 0,
        };
        let pacer = FramePacer::spawn_with_transport(transport, test_target(), config)
            .expect("spawn pacer");

        let start = Instant::now();
        // t = 0ms: initial normal frame sends immediately.
        pacer.submit(solid_frame(100), FramePriority::Normal);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // t = 5ms: normal frame staged for t = 40ms.
        tokio::time::advance(Duration::from_millis(5)).await;
        pacer.submit(solid_frame(200), FramePriority::Normal);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // t = 10ms: beat tick arrives (> 8ms guard interval); preempts normal frame and sends immediately!
        tokio::time::advance(Duration::from_millis(5)).await;
        pacer.submit(solid_frame(300), FramePriority::Beat);
        tokio::task::yield_now().await;

        {
            let packets = sent.lock().expect("lock");
            assert_eq!(packets.len(), 2);
            assert_eq!(
                packets[1].sent_at.duration_since(start),
                Duration::from_millis(10)
            );
            let (_, payload) = decode_packet(&packets[1].bytes).expect("decode beat");
            match payload {
                LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].hue, 300),
                other => panic!("unexpected payload: {other:?}"),
            }
        }

        // t = 12ms (only 2ms after beat): override strobe arrives; must wait until guard interval (t = 18ms).
        tokio::time::advance(Duration::from_millis(2)).await;
        pacer.submit(solid_frame(400), FramePriority::Override);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 2);

        // A normal frame arriving at t = 14ms must NOT clobber the pending override.
        tokio::time::advance(Duration::from_millis(2)).await;
        pacer.submit(solid_frame(500), FramePriority::Normal);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 2);

        // Advancing to t = 18ms dispatches the Override frame (hue 400).
        tokio::time::advance(Duration::from_millis(4)).await;
        tokio::task::yield_now().await;

        {
            let packets = sent.lock().expect("lock");
            assert_eq!(packets.len(), 3);
            assert_eq!(
                packets[2].sent_at.duration_since(start),
                Duration::from_millis(18)
            );
            let (_, payload) = decode_packet(&packets[2].bytes).expect("decode override");
            match payload {
                LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].hue, 400),
                other => panic!("unexpected payload: {other:?}"),
            }
        }

        let stats = pacer.telemetry();
        assert_eq!(stats.sent_frames, 3);
        assert_eq!(stats.priority_dispatches, 2);
        assert_eq!(stats.coalesced_frames, 2); // normal(200) replaced by beat(300), normal(500) dropped under override(400)
        assert_eq!(stats.last_queue_latency, Some(Duration::from_millis(6)));
        assert_eq!(stats.max_queue_latency, Some(Duration::from_millis(6)));

        pacer.shutdown().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn telemetry_fps_tracks_steady_cadence_and_decays_when_idle() {
        let (transport, _sent) = MockTransport::new();
        let config = PacerConfig {
            max_fps: 25, // 40ms cadence
            min_guard_interval: Duration::from_millis(8),
            deduplicate_frames: true,
            fps_window: Duration::from_secs(1),
            default_duration_ms: 0,
        };
        let pacer = FramePacer::spawn_with_transport(transport, test_target(), config)
            .expect("spawn pacer");

        // Feed distinct frames every 20ms (50 Hz input) for 1 second -> paced at 25 FPS.
        for i in 0..50u16 {
            pacer.submit(solid_frame(i + 1), FramePriority::Normal);
            tokio::time::advance(Duration::from_millis(20)).await;
            tokio::task::yield_now().await;
        }

        let mid = pacer.telemetry();
        assert!(
            (mid.actual_fps - 25.0).abs() <= 2.0,
            "expected ~25 FPS, got {}",
            mid.actual_fps
        );
        assert!(mid.coalesced_frames > 0);
        assert!(mid.avg_queue_latency.is_some());

        // After 1 second of idle, the rolling FPS window decays to 0.0.
        tokio::time::advance(Duration::from_secs(1)).await;
        let idle = pacer.telemetry();
        assert_eq!(idle.actual_fps, 0.0);

        pacer.shutdown().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn transport_errors_increment_send_errors_without_stopping_pacer() {
        let (mut transport, _sent) = MockTransport::new();
        transport.fail_sends = true;
        let pacer =
            FramePacer::spawn_with_transport(transport, test_target(), PacerConfig::default())
                .expect("spawn pacer");

        pacer.submit(solid_frame(1000), FramePriority::Normal);
        tokio::task::yield_now().await;

        let stats = pacer.telemetry();
        assert_eq!(stats.send_errors, 1);
        assert_eq!(stats.sent_frames, 0);
        assert!(!pacer.handle().is_closed());

        pacer.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn connected_udp_socket_sends_valid_extended_color_zones_packets() {
        let receiver = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind mock LIFX receiver");
        let receiver_addr = receiver.local_addr().expect("receiver addr");

        let target = test_target();
        let config = PacerConfig {
            max_fps: 25,
            min_guard_interval: Duration::from_millis(5),
            deduplicate_frames: true,
            fps_window: Duration::from_secs(1),
            default_duration_ms: 0,
        };
        let pacer = FramePacer::connect(receiver_addr, target, config)
            .await
            .expect("connect pacer");
        assert_eq!(pacer.remote_addr(), Some(receiver_addr));

        let expected = ZoneFrame::from_fn(|idx, _| {
            Hsbk::new((idx as u16) * 500, 65535, 40000, Hsbk::DEFAULT_KELVIN)
        });
        pacer.submit(expected, FramePriority::Override);

        let mut buf = [0u8; 1024];
        let (len, _from) = tokio::time::timeout(Duration::from_millis(250), receiver.recv_from(&mut buf))
            .await
            .expect("receive UDP packet before timeout")
            .expect("recv_from");

        assert_eq!(len, SET_EXTENDED_COLOR_ZONES_PACKET_LEN);
        let (hdr, payload) = decode_packet(&buf[..len]).expect("decode UDP packet");
        assert_eq!(hdr.source, target.source);
        assert_eq!(hdr.target, target.mac);
        assert!(!hdr.ack_required);
        assert!(!hdr.res_required);

        match payload {
            LifxPayload::SetExtendedColorZones(cmd) => {
                assert_eq!(cmd.colors_count, 60);
                assert_eq!(&cmd.colors[..60], expected.zones());
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let stats = pacer.telemetry();
        assert_eq!(stats.sent_frames, 1);
        assert_eq!(stats.priority_dispatches, 1);

        let handle = pacer.handle();
        handle.reset_telemetry();
        let reset = handle.telemetry();
        assert_eq!(reset.sent_frames, 0);
        assert_eq!(reset.priority_dispatches, 0);
        assert_eq!(reset.last_queue_latency, None);

        pacer.shutdown().await.expect("shutdown");
        assert!(handle.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn set_target_resets_dedup_cache_and_updates_packet_target() {
        let (transport, sent) = MockTransport::new();
        let pacer =
            FramePacer::spawn_with_transport(transport, test_target(), PacerConfig::default())
                .expect("spawn pacer");

        let frame = solid_frame(12345);
        pacer.submit(frame, FramePriority::Override);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Identical frame is deduplicated under same target.
        tokio::time::advance(Duration::from_millis(50)).await;
        pacer.submit(frame, FramePriority::Override);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Updating target resets dedup state and embeds the new MAC in the next packet.
        let new_target = LifxTarget::new(0x1122_3344, MacAddress([0x01, 0x02, 0x03, 0x04, 0x05, 0x06]));
        pacer.handle().set_target(new_target);
        pacer.submit(frame, FramePriority::Override);
        tokio::task::yield_now().await;

        {
            let packets = sent.lock().expect("lock");
            assert_eq!(packets.len(), 2);
            let (hdr, _) = decode_packet(&packets[1].bytes).expect("decode packet");
            assert_eq!(hdr.source, new_target.source);
            assert_eq!(hdr.target, new_target.mac);
        }

        pacer.shutdown().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn waveform_holds_zone_frames_and_restores_on_release() {
        let (transport, sent) = MockTransport::new();
        let pacer =
            FramePacer::spawn_with_transport(transport, test_target(), PacerConfig::default())
                .expect("spawn pacer");

        let base = solid_frame(5000);
        pacer.submit(base, FramePriority::Override);
        tokio::task::yield_now().await;
        assert_eq!(sent.lock().expect("lock").len(), 1);

        // Engage zone_hold and dispatch a SetWaveform(Pulse) packet.
        tokio::time::advance(Duration::from_millis(20)).await;
        pacer.handle().set_zone_hold(true);
        pacer.handle().submit_waveform(
            WaveformParams {
                transient: true,
                color: Hsbk::new(0, 0, u16::MAX, 5500),
                period_ms: 24,
                cycles: 1.0,
                skew_ratio: 0,
                waveform: Waveform::Pulse,
            },
            Duration::from_millis(24),
        );
        // Normal zone frame while held must NOT transmit and clobber the waveform.
        pacer.submit(solid_frame(9999), FramePriority::Normal);
        tokio::task::yield_now().await;

        {
            let packets = sent.lock().expect("lock");
            assert_eq!(packets.len(), 2);
            let (_, payload) = decode_packet(&packets[1].bytes).expect("decode waveform");
            assert!(matches!(payload, LifxPayload::SetWaveform(_)));
        }

        // Releasing zone_hold after cadence/suppression lifts immediately sends the held zone frame.
        tokio::time::advance(Duration::from_millis(45)).await;
        pacer.handle().set_zone_hold(false);
        tokio::task::yield_now().await;

        {
            let packets = sent.lock().expect("lock");
            assert_eq!(packets.len(), 3);
            let (_, payload) = decode_packet(&packets[2].bytes).expect("decode restore");
            match payload {
                LifxPayload::SetExtendedColorZones(cmd) => assert_eq!(cmd.colors[0].hue, 9999),
                other => panic!("unexpected payload: {other:?}"),
            }
        }

        pacer.shutdown().await.expect("shutdown");
    }
}
