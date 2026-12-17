//! `rkbx_link` OSC ingestion for Rekordbox beat triggers, phrase labels, count-ins, and deck metadata.
//!
//! Runs a non-blocking UDP OSC server powered by [`rosc`] on a configurable localhost port,
//! updating [`PhraseState`] in [`ShowState`](crate::types::ShowState) and firing matching
//! [`HookTrigger`] actions through [`ActionRouter`].

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use rosc::{OscMessage, OscPacket, OscType};
use tokio::net::UdpSocket;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::error::{LightsError, Result};
use crate::input::router::{ActionRouter, HookTrigger};
use crate::types::{Action, PhraseState};

/// Default localhost port for receiving `rkbx_link` OSC packets.
pub const DEFAULT_OSC_PORT: u16 = 9000;

/// Maximum UDP datagram size accepted by the OSC receiver.
const MAX_OSC_UDP_BYTES: usize = 4096;

/// Configuration for [`OscProcessor`] and [`OscReceiver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OscReceiverConfig {
    /// Local IP address to bind (defaults to `127.0.0.1`).
    pub bind_addr: IpAddr,
    /// Local UDP port to listen on (defaults to `9000`; `0` lets the OS pick an ephemeral port).
    pub port: u16,
    /// When `true`, rising-edge `/master/beat/trigger/1` pulses also dispatch [`Action::TriggerBeat`].
    ///
    /// Defaults to `false` so [`AbletonLinkClock`](crate::clock::AbletonLinkClock) beat detection
    /// is not double-triggered; bind [`HookTrigger::BeatTrigger`] or enable this flag if you
    /// want OSC beat triggers to drive `beat_crossed` directly.
    pub forward_master_beat_triggers: bool,
}

impl Default for OscReceiverConfig {
    fn default() -> Self {
        Self {
            bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: DEFAULT_OSC_PORT,
            forward_master_beat_triggers: false,
        }
    }
}

impl OscReceiverConfig {
    /// Creates a localhost configuration listening on `port`.
    #[must_use]
    pub fn localhost(port: u16) -> Self {
        Self {
            port,
            ..Self::default()
        }
    }

    /// Returns the socket address to bind.
    #[must_use]
    pub const fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind_addr, self.port)
    }
}

/// Live telemetry counters emitted by [`OscProcessor`] and [`OscReceiverHandle`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OscTelemetry {
    /// Total UDP datagrams received (or raw byte buffers decoded).
    pub packets_received: u64,
    /// Total individual OSC messages inspected (including messages inside bundles).
    pub messages_processed: u64,
    /// Total OSC messages matching a recognized `rkbx_link` address.
    pub recognized_messages: u64,
    /// Total OSC messages whose address was unrecognized or ignored.
    pub unrecognized_messages: u64,
    /// Total malformed OSC packets that failed decoding.
    pub decode_errors: u64,
    /// Total rising-edge beat triggers processed.
    pub beat_triggers: u64,
    /// Total phrase label transitions observed.
    pub phrase_changes: u64,
    /// Total phrase count-in transitions observed.
    pub count_in_updates: u64,
    /// Total hook actions dispatched into [`ActionRouter`].
    pub hooks_fired: u64,
    /// Address of the most recently processed OSC message, if any.
    pub last_address: Option<String>,
    /// Monotonic timestamp of the most recently processed packet, if any.
    pub last_packet_at: Option<Instant>,
}

/// Summary returned after processing an OSC message or packet.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OscDispatchReport {
    /// Number of individual OSC messages inspected.
    pub messages_processed: usize,
    /// Whether [`PhraseState`] changed and was pushed to the render engine.
    pub phrase_updated: bool,
    /// Number of hook-bound actions fired via [`ActionRouter`].
    pub hook_actions_fired: usize,
    /// Number of [`Action::TriggerBeat`] dispatches emitted from beat triggers.
    pub beat_actions_fired: usize,
}

impl OscDispatchReport {
    fn merge(&mut self, other: Self) {
        self.messages_processed += other.messages_processed;
        self.phrase_updated |= other.phrase_updated;
        self.hook_actions_fired += other.hook_actions_fired;
        self.beat_actions_fired += other.beat_actions_fired;
    }
}

/// Synchronous `rkbx_link` OSC parser and state tracker.
///
/// Can be driven directly in deterministic tests with raw UDP bytes or [`OscPacket`] values,
/// or hosted inside [`OscReceiver`].
#[derive(Debug)]
pub struct OscProcessor {
    config: OscReceiverConfig,
    phrase: PhraseState,
    telemetry: OscTelemetry,
}

impl OscProcessor {
    /// Creates a new [`OscProcessor`] with `config`.
    #[must_use]
    pub fn new(config: OscReceiverConfig) -> Self {
        Self {
            config,
            phrase: PhraseState::default(),
            telemetry: OscTelemetry::default(),
        }
    }

    /// Returns the active [`OscReceiverConfig`].
    #[must_use]
    pub const fn config(&self) -> &OscReceiverConfig {
        &self.config
    }

    /// Borrows the latest parsed [`PhraseState`].
    #[must_use]
    pub const fn phrase(&self) -> &PhraseState {
        &self.phrase
    }

    /// Returns a snapshot of [`OscTelemetry`].
    #[must_use]
    pub fn telemetry(&self) -> OscTelemetry {
        self.telemetry.clone()
    }

    /// Decodes a raw OSC UDP datagram and processes all contained messages at `now`.
    pub fn process_udp_bytes(
        &mut self,
        bytes: &[u8],
        router: &ActionRouter,
        now: Instant,
    ) -> Result<OscDispatchReport> {
        self.telemetry.packets_received = self.telemetry.packets_received.saturating_add(1);
        self.telemetry.last_packet_at = Some(now);

        match rosc::decoder::decode_udp(bytes) {
            Ok((_rest, packet)) => self.process_packet_inner(&packet, router, now),
            Err(err) => {
                self.telemetry.decode_errors = self.telemetry.decode_errors.saturating_add(1);
                Err(LightsError::Protocol(format!(
                    "failed to decode OSC UDP packet: {err}"
                )))
            }
        }
    }

    /// Processes an already-decoded [`OscPacket`] (single message or recursive bundle) at `now`.
    pub fn process_packet(
        &mut self,
        packet: &OscPacket,
        router: &ActionRouter,
        now: Instant,
    ) -> Result<OscDispatchReport> {
        self.telemetry.packets_received = self.telemetry.packets_received.saturating_add(1);
        self.telemetry.last_packet_at = Some(now);
        self.process_packet_inner(packet, router, now)
    }

    fn process_packet_inner(
        &mut self,
        packet: &OscPacket,
        router: &ActionRouter,
        now: Instant,
    ) -> Result<OscDispatchReport> {
        match packet {
            OscPacket::Message(msg) => self.process_message(msg, router, now),
            OscPacket::Bundle(bundle) => {
                let mut report = OscDispatchReport::default();
                for inner in &bundle.content {
                    report.merge(self.process_packet_inner(inner, router, now)?);
                }
                Ok(report)
            }
        }
    }

    /// Processes a single [`OscMessage`], updating `ShowState::phrase` and firing matching hooks.
    pub fn process_message(
        &mut self,
        msg: &OscMessage,
        router: &ActionRouter,
        now: Instant,
    ) -> Result<OscDispatchReport> {
        self.telemetry.messages_processed = self.telemetry.messages_processed.saturating_add(1);
        self.telemetry.last_address = Some(msg.addr.clone());

        let mut report = OscDispatchReport {
            messages_processed: 1,
            ..OscDispatchReport::default()
        };

        let Some(cmd) = classify_osc_address(&msg.addr) else {
            self.telemetry.unrecognized_messages =
                self.telemetry.unrecognized_messages.saturating_add(1);
            return Ok(report);
        };

        let active_or_master = self.phrase.active_deck.or(self.phrase.master_deck);
        let is_master_target = match cmd.target() {
            OscTarget::Master => true,
            OscTarget::Deck(deck) => active_or_master == Some(deck),
        };
        let deck_opt = match cmd.target() {
            OscTarget::Master => None,
            OscTarget::Deck(deck) => Some(deck),
        };

        match cmd {
            OscCommand::DeckIsMaster { deck } => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if is_truthy_args(&msg.args) && self.phrase.master_deck != Some(deck) {
                    self.phrase = router.engine().set_master_deck(deck);
                    report.phrase_updated = true;
                }
            }
            OscCommand::MasterDeck => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(next_deck) = extract_u8(msg.args.first())
                    && self.phrase.master_deck != Some(next_deck)
                {
                    self.phrase = router.engine().set_master_deck(next_deck);
                    report.phrase_updated = true;
                }
            }
            OscCommand::MasterBpm(_) => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(bpm) = extract_f64(msg.args.first())
                    && bpm > 0.0
                {
                    let next_phrase = router.engine().update_deck_phrase(deck_opt, |p| {
                        p.master_bpm = Some(bpm);
                    });
                    if next_phrase != self.phrase {
                        self.phrase = next_phrase;
                        report.phrase_updated = true;
                    }
                }
            }
            OscCommand::BeatTrigger { subdiv, .. } => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if is_master_target && is_truthy_args(&msg.args) {
                    self.telemetry.beat_triggers = self.telemetry.beat_triggers.saturating_add(1);
                    if self.config.forward_master_beat_triggers && is_whole_beat_subdiv(&subdiv) {
                        router.dispatch_at(Action::TriggerBeat, now)?;
                        report.beat_actions_fired += 1;
                    }
                    let outcomes =
                        router.trigger_hook_at(&HookTrigger::BeatTrigger(subdiv), now)?;
                    report.hook_actions_fired += outcomes.len();
                    self.telemetry.hooks_fired = self
                        .telemetry
                        .hooks_fired
                        .saturating_add(outcomes.len() as u64);
                }
            }
            OscCommand::BeatInBar(_) => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(beat) = extract_u8(msg.args.first())
                    && (1..=16).contains(&beat)
                {
                    let next_phrase = router.engine().update_deck_phrase(deck_opt, |p| {
                        p.beat_in_bar = Some(beat);
                    });
                    if next_phrase != self.phrase {
                        self.phrase = next_phrase;
                        report.phrase_updated = true;
                    }
                }
            }
            OscCommand::PhraseCurrent(_) => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(next_label) = extract_phrase_label(msg.args.first()) {
                    let prev_active_label = self.phrase.label.clone();
                    let next_phrase = router.engine().update_deck_phrase(deck_opt, |p| {
                        p.label = next_label.clone();
                    });
                    if next_phrase != self.phrase {
                        self.phrase = next_phrase;
                        report.phrase_updated = true;
                    }
                    if is_master_target && prev_active_label != next_label {
                        self.telemetry.phrase_changes =
                            self.telemetry.phrase_changes.saturating_add(1);

                        let any_outcomes =
                            router.trigger_hook_at(&HookTrigger::AnyPhraseChange, now)?;
                        report.hook_actions_fired += any_outcomes.len();
                        self.telemetry.hooks_fired = self
                            .telemetry
                            .hooks_fired
                            .saturating_add(any_outcomes.len() as u64);

                        if let Some(label) = next_label {
                            let label_outcomes =
                                router.trigger_hook_at(&HookTrigger::PhraseLabel(label), now)?;
                            report.hook_actions_fired += label_outcomes.len();
                            self.telemetry.hooks_fired = self
                                .telemetry
                                .hooks_fired
                                .saturating_add(label_outcomes.len() as u64);
                        }
                    }
                }
            }
            OscCommand::PhraseNext(_) => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(next_label) = extract_phrase_label(msg.args.first()) {
                    let next_phrase = router.engine().update_deck_phrase(deck_opt, |p| {
                        p.next_label = next_label;
                    });
                    if next_phrase != self.phrase {
                        self.phrase = next_phrase;
                        report.phrase_updated = true;
                    }
                }
            }
            OscCommand::PhraseCountIn(_) => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(next_count) = extract_i32_opt(msg.args.first()) {
                    let prev_count = self.phrase.count_in_beats;
                    let next_phrase = router.engine().update_deck_phrase(deck_opt, |p| {
                        p.count_in_beats = next_count;
                    });
                    if next_phrase != self.phrase {
                        self.phrase = next_phrase;
                        report.phrase_updated = true;
                    }
                    if is_master_target && prev_count != next_count {
                        self.telemetry.count_in_updates =
                            self.telemetry.count_in_updates.saturating_add(1);

                        if let Some(beats) = next_count {
                            let outcomes =
                                router.trigger_hook_at(&HookTrigger::PhraseCountIn(beats), now)?;
                            report.hook_actions_fired += outcomes.len();
                            self.telemetry.hooks_fired = self
                                .telemetry
                                .hooks_fired
                                .saturating_add(outcomes.len() as u64);
                        }
                    }
                }
            }
            OscCommand::TrackTitle(_) => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(title) = extract_phrase_label(msg.args.first()) {
                    let next_phrase = router.engine().update_deck_phrase(deck_opt, |p| {
                        p.track_title = title;
                    });
                    if next_phrase != self.phrase {
                        self.phrase = next_phrase;
                        report.phrase_updated = true;
                    }
                }
            }
            OscCommand::TrackArtist(_) => {
                self.telemetry.recognized_messages =
                    self.telemetry.recognized_messages.saturating_add(1);
                if let Some(artist) = extract_phrase_label(msg.args.first()) {
                    let next_phrase = router.engine().update_deck_phrase(deck_opt, |p| {
                        p.track_artist = artist;
                    });
                    if next_phrase != self.phrase {
                        self.phrase = next_phrase;
                        report.phrase_updated = true;
                    }
                }
            }
        }

        Ok(report)
    }
}

#[derive(Debug)]
struct SharedOscState {
    local_addr: SocketAddr,
    processor: Mutex<OscProcessor>,
    closed: AtomicBool,
    wake: Notify,
}

/// Cloneable, thread-safe handle for inspecting live [`OscTelemetry`] and [`PhraseState`].
#[derive(Debug, Clone)]
pub struct OscReceiverHandle {
    shared: Arc<SharedOscState>,
}

impl OscReceiverHandle {
    /// Returns the local UDP socket address bound by the OSC server.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.shared.local_addr
    }

    /// Returns `true` once the OSC receiver has shut down.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Returns a snapshot of [`OscTelemetry`].
    #[must_use]
    pub fn telemetry(&self) -> OscTelemetry {
        self.shared
            .processor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .telemetry()
    }

    /// Returns a snapshot of the latest [`PhraseState`].
    #[must_use]
    pub fn phrase(&self) -> PhraseState {
        self.shared
            .processor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .phrase()
            .clone()
    }
}

/// Abstraction over an async OSC datagram stream (real UDP socket or in-memory mock).
pub trait OscDatagramSource: Send + 'static {
    /// Receives the next datagram payload into `buf`, returning its byte length.
    fn recv_datagram(&mut self, buf: &mut [u8]) -> impl Future<Output = std::io::Result<usize>> + Send;
}

impl OscDatagramSource for UdpSocket {
    async fn recv_datagram(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.recv_from(buf).await.map(|(len, _peer)| len)
    }
}

/// Async UDP OSC server receiving `rkbx_link` packets on a configurable localhost port.
#[derive(Debug)]
pub struct OscReceiver {
    handle: OscReceiverHandle,
    task: Option<JoinHandle<()>>,
}

impl OscReceiver {
    /// Binds a UDP socket for `config` and spawns the OSC receiver task on the active Tokio runtime.
    pub fn spawn(config: OscReceiverConfig, router: ActionRouter) -> Result<Self> {
        let std_socket = std::net::UdpSocket::bind(config.socket_addr())?;
        std_socket.set_nonblocking(true)?;
        let local_addr = std_socket.local_addr()?;
        let socket = UdpSocket::from_std(std_socket)?;
        Ok(Self::spawn_with_source(config, local_addr, socket, router))
    }

    /// Spawns the OSC receiver task over any [`OscDatagramSource`] (useful for offline testing).
    pub fn spawn_with_source<S>(
        config: OscReceiverConfig,
        local_addr: SocketAddr,
        source: S,
        router: ActionRouter,
    ) -> Self
    where
        S: OscDatagramSource,
    {
        let shared = Arc::new(SharedOscState {
            local_addr,
            processor: Mutex::new(OscProcessor::new(config)),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
        });

        let task_shared = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            run_osc_loop(source, task_shared, router).await;
        });

        Self {
            handle: OscReceiverHandle { shared },
            task: Some(task),
        }
    }

    /// Returns the local UDP socket address bound by the server.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.handle.local_addr()
    }

    /// Returns a cloneable [`OscReceiverHandle`] for status/telemetry inspection.
    #[must_use]
    pub fn handle(&self) -> OscReceiverHandle {
        self.handle.clone()
    }

    /// Gracefully stops the OSC receiver task and awaits completion.
    pub async fn shutdown(mut self) -> Result<()> {
        self.signal_close();
        if let Some(task) = self.task.take() {
            task.await.map_err(|err| {
                LightsError::Io(std::io::Error::other(format!(
                    "OSC receiver task panicked during shutdown: {err}"
                )))
            })?;
        }
        Ok(())
    }

    fn signal_close(&self) {
        self.handle.shared.closed.store(true, Ordering::Release);
        self.handle.shared.wake.notify_one();
    }
}

impl Drop for OscReceiver {
    fn drop(&mut self) {
        self.signal_close();
    }
}

async fn run_osc_loop<S: OscDatagramSource>(
    mut source: S,
    shared: Arc<SharedOscState>,
    router: ActionRouter,
) {
    let mut buf = [0u8; MAX_OSC_UDP_BYTES];

    loop {
        if shared.closed.load(Ordering::Acquire) {
            break;
        }

        tokio::select! {
            biased;
            _ = shared.wake.notified() => {
                if shared.closed.load(Ordering::Acquire) {
                    break;
                }
            }
            recv = source.recv_datagram(&mut buf) => {
                match recv {
                    Ok(len) => {
                        let now = tokio::time::Instant::now().into_std();
                        let res = {
                            let mut proc = shared
                                .processor
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            proc.process_udp_bytes(&buf[..len], &router, now)
                        };
                        if let Err(err) = res {
                            debug!(error = %err, bytes = len, "Ignored malformed/failed OSC packet");
                        }
                    }
                    Err(err) => {
                        if shared.closed.load(Ordering::Acquire) {
                            break;
                        }
                        warn!(error = %err, "OSC UDP recv_from error");
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscTarget {
    Master,
    Deck(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OscCommand {
    DeckIsMaster { deck: u8 },
    MasterDeck,
    MasterBpm(OscTarget),
    BeatTrigger { target: OscTarget, subdiv: String },
    BeatInBar(OscTarget),
    PhraseCurrent(OscTarget),
    PhraseNext(OscTarget),
    PhraseCountIn(OscTarget),
    TrackTitle(OscTarget),
    TrackArtist(OscTarget),
}

impl OscCommand {
    const fn target(&self) -> OscTarget {
        match self {
            Self::DeckIsMaster { deck } => OscTarget::Deck(*deck),
            Self::MasterDeck => OscTarget::Master,
            Self::MasterBpm(t)
            | Self::BeatTrigger { target: t, .. }
            | Self::BeatInBar(t)
            | Self::PhraseCurrent(t)
            | Self::PhraseNext(t)
            | Self::PhraseCountIn(t)
            | Self::TrackTitle(t)
            | Self::TrackArtist(t) => *t,
        }
    }
}

fn classify_osc_address(addr: &str) -> Option<OscCommand> {
    let parts: Vec<&str> = addr
        .trim()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    if parts.is_empty() {
        return None;
    }

    // 1. Deck-prefixed layouts: `/master/...`, `/deck/<n>/...`, or `/<n>/...`
    if let Some((target, rest)) = parse_leading_target(&parts) {
        return classify_target_tail(target, rest);
    }

    // 2. Category-first layouts emitted by alternative `rkbx_link` address formats:
    //    `/phrase/master/current`, `/phrase/master/countin`, `/beat/trigger/master/1`, etc.
    match parts.as_slice() {
        ["phrase", tail @ ..] => {
            let (target, rest) = parse_leading_target(tail)?;
            match rest {
                [] | ["current"] => Some(OscCommand::PhraseCurrent(target)),
                ["next"] => Some(OscCommand::PhraseNext(target)),
                ["countin" | "count_in"] => Some(OscCommand::PhraseCountIn(target)),
                _ => None,
            }
        }
        ["beat", "trigger", tail @ ..] => {
            let (target, rest) = parse_leading_target(tail)?;
            match rest {
                [subdiv] => Some(OscCommand::BeatTrigger {
                    target,
                    subdiv: (*subdiv).to_owned(),
                }),
                _ => None,
            }
        }
        ["beat", tail @ ..] => {
            let (target, rest) = parse_leading_target(tail)?;
            match rest {
                ["trigger", subdiv] => Some(OscCommand::BeatTrigger {
                    target,
                    subdiv: (*subdiv).to_owned(),
                }),
                [] | ["in_bar" | "number" | "count"] => Some(OscCommand::BeatInBar(target)),
                _ => None,
            }
        }
        ["track", tail @ ..] => {
            let (target, rest) = parse_leading_target(tail)?;
            match rest {
                ["title"] => Some(OscCommand::TrackTitle(target)),
                ["artist"] => Some(OscCommand::TrackArtist(target)),
                _ => None,
            }
        }
        ["bpm" | "tempo", tail @ ..] => {
            let (target, rest) = parse_leading_target(tail)?;
            if rest.is_empty() || rest == ["current"] {
                Some(OscCommand::MasterBpm(target))
            } else {
                None
            }
        }
        ["deck", "master"] => Some(OscCommand::MasterDeck),
        _ => None,
    }
}

fn parse_leading_target<'a>(parts: &'a [&'a str]) -> Option<(OscTarget, &'a [&'a str])> {
    match parts {
        ["master", rest @ ..] => Some((OscTarget::Master, rest)),
        ["deck", deck_str, rest @ ..] => {
            let deck = parse_one_indexed_deck(deck_str)?;
            Some((OscTarget::Deck(deck), rest))
        }
        [deck_str, rest @ ..] => {
            let deck = if let Some(stripped) = deck_str.strip_prefix("deck") {
                parse_one_indexed_deck(stripped)?
            } else {
                // `rkbx_link` emits bare `/{deck}/...` paths with 0-based deck indices (`0..=3`).
                let zero_based = deck_str.parse::<u8>().ok()?;
                (zero_based < 4).then_some(zero_based + 1)?
            };
            Some((OscTarget::Deck(deck), rest))
        }
        _ => None,
    }
}

fn classify_target_tail(target: OscTarget, rest: &[&str]) -> Option<OscCommand> {
    match rest {
        ["master"] => match target {
            OscTarget::Deck(deck) => Some(OscCommand::DeckIsMaster { deck }),
            OscTarget::Master => None,
        },
        ["deck" | "deck_id"] if target == OscTarget::Master => Some(OscCommand::MasterDeck),
        ["bpm" | "tempo"] | ["bpm" | "tempo", "current"] => Some(OscCommand::MasterBpm(target)),
        ["beat", "trigger", subdiv] => Some(OscCommand::BeatTrigger {
            target,
            subdiv: (*subdiv).to_owned(),
        }),
        ["beat"] | ["beat", "in_bar" | "number" | "count"] => Some(OscCommand::BeatInBar(target)),
        ["phrase"] | ["phrase", "current"] => Some(OscCommand::PhraseCurrent(target)),
        ["phrase", "next"] => Some(OscCommand::PhraseNext(target)),
        ["phrase", "countin" | "count_in"] => Some(OscCommand::PhraseCountIn(target)),
        ["track", "title"] | ["title"] => Some(OscCommand::TrackTitle(target)),
        ["track", "artist"] | ["artist"] => Some(OscCommand::TrackArtist(target)),
        _ => None,
    }
}

fn parse_one_indexed_deck(raw: &str) -> Option<u8> {
    let trimmed = raw.strip_prefix("deck").unwrap_or(raw);
    let n = trimmed.parse::<u8>().ok()?;
    (1..=4).contains(&n).then_some(n)
}

fn is_whole_beat_subdiv(subdiv: &str) -> bool {
    subdiv == "1"
        || subdiv
            .parse::<f64>()
            .ok()
            .is_some_and(|v| v.is_finite() && (v - 1.0).abs() < 1e-6)
}

fn is_truthy_args(args: &[OscType]) -> bool {
    match args.first() {
        None => true,
        Some(OscType::Float(f)) => f.is_finite() && *f > 0.0,
        Some(OscType::Double(d)) => d.is_finite() && *d > 0.0,
        Some(OscType::Int(i)) => *i > 0,
        Some(OscType::Long(l)) => *l > 0,
        Some(OscType::Bool(b)) => *b,
        Some(OscType::String(s)) => {
            let trimmed = s.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        }
        Some(OscType::Nil) => false,
        Some(_) => false,
    }
}

fn extract_phrase_label(arg: Option<&OscType>) -> Option<Option<String>> {
    match arg? {
        OscType::Nil => Some(None),
        OscType::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                Some(Some(trimmed.to_owned()))
            }
        }
        OscType::Int(i) => Some(Some(i.to_string())),
        OscType::Long(l) => Some(Some(l.to_string())),
        OscType::Float(f) => {
            if !f.is_finite() {
                None
            } else if (*f - f.round()).abs() < 1e-5 {
                Some(Some(format!("{}", f.round() as i64)))
            } else {
                Some(Some(format!("{f}")))
            }
        }
        OscType::Double(d) => {
            if !d.is_finite() {
                None
            } else if (*d - d.round()).abs() < 1e-9 {
                Some(Some(format!("{}", d.round() as i64)))
            } else {
                Some(Some(format!("{d}")))
            }
        }
        OscType::Char(c) => Some(Some(c.to_string())),
        _ => None,
    }
}

fn extract_i32_opt(arg: Option<&OscType>) -> Option<Option<i32>> {
    match arg? {
        OscType::Nil => Some(None),
        OscType::Int(i) => Some(Some(*i)),
        OscType::Long(l) => i32::try_from(*l).ok().map(Some),
        OscType::Float(f) => f.is_finite().then_some(Some(f.round() as i32)),
        OscType::Double(d) => d.is_finite().then_some(Some(d.round() as i32)),
        OscType::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| Some(v.round() as i32)),
        _ => None,
    }
}

fn extract_u8(arg: Option<&OscType>) -> Option<u8> {
    match arg? {
        OscType::Int(i) => u8::try_from(*i).ok(),
        OscType::Long(l) => u8::try_from(*l).ok(),
        OscType::Float(f) if f.is_finite() && *f >= 0.0 => {
            let rounded = f.round();
            (rounded <= f32::from(u8::MAX)).then_some(rounded as u8)
        }
        OscType::Double(d) if d.is_finite() && *d >= 0.0 => {
            let rounded = d.round();
            (rounded <= f64::from(u8::MAX)).then_some(rounded as u8)
        }
        OscType::String(s) => s.trim().parse::<u8>().ok(),
        _ => None,
    }
}

fn extract_f64(arg: Option<&OscType>) -> Option<f64> {
    match arg? {
        OscType::Int(i) => Some(f64::from(*i)),
        OscType::Long(l) => Some(*l as f64),
        OscType::Float(f) if f.is_finite() => Some(f64::from(*f)),
        OscType::Double(d) if d.is_finite() => Some(*d),
        OscType::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use rosc::{OscBundle, OscTime};

    use super::*;
    use crate::clock::{ClockManager, InternalClock, InternalClockConfig, SharedClock};
    use crate::engine::{Compositor, RenderEngine, RenderEngineConfig, SolidTestScene};
    use crate::lifx::{FramePacer, LifxTarget, MacAddress, PacerConfig, PacketTransport};
    use crate::types::{Hsbk, ShowState};

    #[derive(Debug, Default, Clone)]
    struct MockTransport {
        packets: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl PacketTransport for MockTransport {
        async fn send_packet<'a>(&'a mut self, packet: &'a [u8]) -> Result<usize> {
            self.packets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(packet.to_vec());
            Ok(packet.len())
        }
    }

    async fn build_test_harness() -> (RenderEngine, ActionRouter, FramePacer) {
        let pacer = FramePacer::spawn_with_transport(
            MockTransport::default(),
            LifxTarget::new(1, MacAddress([0xd0, 0x73, 0xd5, 0x01, 0x02, 0x03])),
            PacerConfig::default(),
        )
        .expect("spawn pacer");

        let clock = SharedClock::new(ClockManager::new(InternalClock::new(
            InternalClockConfig::default(),
        )));

        let mut compositor = Compositor::new();
        compositor.register_scene(Box::new(SolidTestScene::new(
            "intro_scene",
            Hsbk::new(1000, 65535, 30000, 3500),
        )));
        compositor.register_scene(Box::new(SolidTestScene::new(
            "drop_scene",
            Hsbk::new(30000, 65535, 65535, 5000),
        )));
        compositor.register_scene(Box::new(SolidTestScene::new(
            "chorus_scene",
            Hsbk::new(45000, 65535, 50000, 4000),
        )));

        let engine = RenderEngine::spawn(
            RenderEngineConfig { tick_rate_hz: 60 },
            compositor,
            ShowState::default(),
            clock.clone(),
            pacer.handle(),
        )
        .expect("spawn engine");

        let router = ActionRouter::new(clock, engine.handle());
        (engine, router, pacer)
    }

    fn encode_msg(addr: &str, args: Vec<OscType>) -> Vec<u8> {
        rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.to_owned(),
            args,
        }))
        .expect("encode osc message")
    }

    #[tokio::test(start_paused = true)]
    async fn osc_processor_parses_phrase_string_int_float_countin_and_fires_hooks() {
        let (engine, router, pacer) = build_test_harness().await;
        let handle = engine.handle();

        router.bind_hook(
            HookTrigger::PhraseLabel("Chorus".to_owned()),
            Action::ActivateScene("chorus_scene".to_owned()),
        );
        router.bind_hook(
            HookTrigger::PhraseLabel("3".to_owned()),
            Action::ActivateScene("drop_scene".to_owned()),
        );
        router.bind_hook(
            HookTrigger::AnyPhraseChange,
            Action::SetMasterBrightness(0.8),
        );
        router.bind_hook(
            HookTrigger::PhraseCountIn(4),
            Action::SetSceneDark(true),
        );

        let mut proc = OscProcessor::new(OscReceiverConfig::default());
        let t0 = Instant::now();

        // 1. String phrase label -> updates ShowState & fires AnyPhraseChange + PhraseLabel("Chorus").
        let pkt = encode_msg(
            "/master/phrase/current",
            vec![OscType::String("Chorus".to_owned())],
        );
        let rep = proc
            .process_udp_bytes(&pkt, &router, t0)
            .expect("process string phrase");
        assert!(rep.phrase_updated);
        assert_eq!(rep.hook_actions_fired, 2);
        assert_eq!(handle.state().phrase.label.as_deref(), Some("Chorus"));
        assert_eq!(
            handle.state().active_scene_id.as_deref(),
            Some("chorus_scene")
        );
        assert!((handle.state().master_brightness - 0.8).abs() < 1e-6);

        // Duplicate phrase message does NOT re-fire hooks.
        let dup = proc
            .process_udp_bytes(&pkt, &router, t0 + Duration::from_millis(10))
            .expect("process dup phrase");
        assert!(!dup.phrase_updated);
        assert_eq!(dup.hook_actions_fired, 0);

        // 2. Integer phrase value -> formats as "3" and fires PhraseLabel("3").
        let int_pkt = encode_msg("/master/phrase/current", vec![OscType::Int(3)]);
        let rep_int = proc
            .process_udp_bytes(&int_pkt, &router, t0 + Duration::from_millis(20))
            .expect("process int phrase");
        assert!(rep_int.phrase_updated);
        assert_eq!(handle.state().phrase.label.as_deref(), Some("3"));
        assert_eq!(
            handle.state().active_scene_id.as_deref(),
            Some("drop_scene")
        );

        // 3. Float phrase value -> integral 5.0 formats as "5", fractional 2.5 formats as "2.5".
        let float_int_pkt = encode_msg("/phrase/master/current", vec![OscType::Float(5.0)]);
        proc.process_udp_bytes(&float_int_pkt, &router, t0 + Duration::from_millis(30))
            .expect("process float integral phrase");
        assert_eq!(handle.state().phrase.label.as_deref(), Some("5"));

        let float_frac_pkt = encode_msg("/master/phrase/next", vec![OscType::Float(2.5)]);
        proc.process_udp_bytes(&float_frac_pkt, &router, t0 + Duration::from_millis(35))
            .expect("process float fractional next phrase");
        assert_eq!(handle.state().phrase.next_label.as_deref(), Some("2.5"));

        // 4. Phrase count-in (float 4.0 -> 4 beats) -> updates ShowState & fires PhraseCountIn(4).
        let count_pkt = encode_msg("/master/phrase/countin", vec![OscType::Float(4.0)]);
        let count_rep = proc
            .process_udp_bytes(&count_pkt, &router, t0 + Duration::from_millis(40))
            .expect("process countin");
        assert!(count_rep.phrase_updated);
        assert_eq!(count_rep.hook_actions_fired, 1);
        assert_eq!(handle.state().phrase.count_in_beats, Some(4));
        assert!(handle.state().scene_dark);

        let stats = proc.telemetry();
        assert_eq!(stats.packets_received, 6);
        assert_eq!(stats.phrase_changes, 3);
        assert_eq!(stats.count_in_updates, 1);
        assert_eq!(stats.hooks_fired, 6);

        engine.shutdown().await.expect("shutdown engine");
        pacer.shutdown().await.expect("shutdown pacer");
    }

    #[tokio::test(start_paused = true)]
    async fn osc_processor_handles_beat_triggers_deck_metadata_and_bundles() {
        let (engine, router, pacer) = build_test_harness().await;
        let handle = engine.handle();

        router.bind_hook(
            HookTrigger::BeatTrigger("1".to_owned()),
            Action::TriggerStrobeFlash,
        );
        router.bind_hook(
            HookTrigger::PhraseLabel("Intro".to_owned()),
            Action::ActivateScene("intro_scene".to_owned()),
        );

        let mut proc = OscProcessor::new(OscReceiverConfig {
            forward_master_beat_triggers: true,
            ..OscReceiverConfig::default()
        });
        let t0 = Instant::now();

        // 1. Beat trigger rising edge (`1.0`) dispatches TriggerBeat + BeatTrigger("1") hook.
        let trigger_on = encode_msg("/master/beat/trigger/1", vec![OscType::Float(1.0)]);
        let rep_on = proc
            .process_udp_bytes(&trigger_on, &router, t0)
            .expect("beat trigger on");
        assert_eq!(rep_on.beat_actions_fired, 1);
        assert_eq!(rep_on.hook_actions_fired, 1);

        // Autorelease (`0.0`) must NOT fire beat or hook.
        let trigger_off = encode_msg("/master/beat/trigger/1", vec![OscType::Float(0.0)]);
        let rep_off = proc
            .process_udp_bytes(&trigger_off, &router, t0 + Duration::from_millis(50))
            .expect("beat trigger off");
        assert_eq!(rep_off.beat_actions_fired, 0);
        assert_eq!(rep_off.hook_actions_fired, 0);

        // 2. Bundle with master deck election + per-deck metadata + non-master deck ignored.
        let bundle = OscPacket::Bundle(OscBundle {
            timetag: OscTime {
                seconds: 0,
                fractional: 1,
            },
            content: vec![
                OscPacket::Message(OscMessage {
                    addr: "/deck/2/master".to_owned(),
                    args: vec![OscType::Int(1)],
                }),
                OscPacket::Message(OscMessage {
                    addr: "/deck/2/track/title".to_owned(),
                    args: vec![OscType::String("Test Track".to_owned())],
                }),
                OscPacket::Message(OscMessage {
                    addr: "/deck/2/track/artist".to_owned(),
                    args: vec![OscType::String("DJ Test".to_owned())],
                }),
                OscPacket::Message(OscMessage {
                    addr: "/deck/2/bpm/current".to_owned(),
                    args: vec![OscType::Float(128.5)],
                }),
                OscPacket::Message(OscMessage {
                    addr: "/deck/2/beat".to_owned(),
                    args: vec![OscType::Int(3)],
                }),
                OscPacket::Message(OscMessage {
                    addr: "/deck/2/phrase/current".to_owned(),
                    args: vec![OscType::String("Intro".to_owned())],
                }),
                // Non-master deck 1 must be ignored:
                OscPacket::Message(OscMessage {
                    addr: "/deck/1/phrase/current".to_owned(),
                    args: vec![OscType::String("Outro".to_owned())],
                }),
            ],
        });

        let bundle_bytes = rosc::encoder::encode(&bundle).expect("encode bundle");
        let rep_bundle = proc
            .process_udp_bytes(&bundle_bytes, &router, t0 + Duration::from_millis(100))
            .expect("process bundle");
        assert_eq!(rep_bundle.messages_processed, 7);
        assert!(rep_bundle.phrase_updated);

        let phrase = handle.state().phrase;
        assert_eq!(phrase.master_deck, Some(2));
        assert_eq!(phrase.track_title.as_deref(), Some("Test Track"));
        assert_eq!(phrase.track_artist.as_deref(), Some("DJ Test"));
        assert_eq!(phrase.master_bpm, Some(128.5));
        assert_eq!(phrase.beat_in_bar, Some(3));
        assert_eq!(phrase.label.as_deref(), Some("Intro"));
        assert_eq!(
            handle.state().active_scene_id.as_deref(),
            Some("intro_scene")
        );

        // 3. Invalid bytes increment decode_errors without panicking.
        assert!(proc.process_udp_bytes(&[0xde, 0xad, 0xbe], &router, t0).is_err());
        assert_eq!(proc.telemetry().decode_errors, 1);

        engine.shutdown().await.expect("shutdown engine");
        pacer.shutdown().await.expect("shutdown pacer");
    }

    struct MockOscSource {
        rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    }

    impl OscDatagramSource for MockOscSource {
        async fn recv_datagram(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.rx.recv().await {
                Some(bytes) => {
                    let len = bytes.len().min(buf.len());
                    buf[..len].copy_from_slice(&bytes[..len]);
                    Ok(len)
                }
                None => std::future::pending().await,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn osc_receiver_async_loop_processes_datagrams_and_shuts_down() {
        let (engine, router, pacer) = build_test_harness().await;
        router.bind_hook(
            HookTrigger::PhraseLabel("Drop".to_owned()),
            Action::ActivateScene("drop_scene".to_owned()),
        );

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let receiver = OscReceiver::spawn_with_source(
            OscReceiverConfig::localhost(9000),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9000),
            MockOscSource { rx },
            router,
        );
        let osc_handle = receiver.handle();

        let pkt1 = encode_msg("/master/phrase/current", vec![OscType::String("Drop".to_owned())]);
        let pkt2 = encode_msg("/master/phrase/countin", vec![OscType::Int(8)]);
        tx.send(pkt1).await.expect("send phrase");
        tx.send(pkt2).await.expect("send countin");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let state = engine.handle().state();
            if state.phrase.label.as_deref() == Some("Drop")
                && state.phrase.count_in_beats == Some(8)
                && state.active_scene_id.as_deref() == Some("drop_scene")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for OSC update: {:?}",
                state.phrase
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(osc_handle.telemetry().packets_received, 2);
        receiver.shutdown().await.expect("shutdown osc receiver");
        assert!(osc_handle.is_closed());

        engine.shutdown().await.expect("shutdown engine");
        pacer.shutdown().await.expect("shutdown pacer");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires live localhost UDP socket (run with --ignored outside sandbox)"]
    async fn osc_receiver_receives_udp_packets_on_localhost_and_updates_show_state() {
        let (engine, router, pacer) = build_test_harness().await;
        router.bind_hook(
            HookTrigger::PhraseLabel("Drop".to_owned()),
            Action::ActivateScene("drop_scene".to_owned()),
        );

        let receiver = OscReceiver::spawn(OscReceiverConfig::localhost(0), router)
            .expect("bind localhost osc receiver");
        let osc_handle = receiver.handle();
        let addr = receiver.local_addr();

        let sender = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind sender socket");
        let pkt1 = encode_msg("/master/phrase/current", vec![OscType::String("Drop".to_owned())]);
        let pkt2 = encode_msg("/master/phrase/countin", vec![OscType::Int(8)]);
        sender.send_to(&pkt1, addr).await.expect("send phrase");
        sender.send_to(&pkt2, addr).await.expect("send countin");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let state = engine.handle().state();
            if state.phrase.label.as_deref() == Some("Drop")
                && state.phrase.count_in_beats == Some(8)
                && state.active_scene_id.as_deref() == Some("drop_scene")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for OSC update: {:?}",
                state.phrase
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(osc_handle.telemetry().packets_received, 2);
        receiver.shutdown().await.expect("shutdown osc receiver");
        assert!(osc_handle.is_closed());

        engine.shutdown().await.expect("shutdown engine");
        pacer.shutdown().await.expect("shutdown pacer");
    }

    #[test]
    fn bare_zero_indexed_rkbx_link_decks_map_to_one_indexed_decks() {
        assert_eq!(
            classify_osc_address("/0/phrase/current"),
            Some(OscCommand::PhraseCurrent(OscTarget::Deck(1)))
        );
        assert_eq!(
            classify_osc_address("/1/track/title"),
            Some(OscCommand::TrackTitle(OscTarget::Deck(2)))
        );
        assert_eq!(
            classify_osc_address("/deck/1/phrase/current"),
            Some(OscCommand::PhraseCurrent(OscTarget::Deck(1)))
        );
        assert_eq!(
            classify_osc_address("/deck/2/track/title"),
            Some(OscCommand::TrackTitle(OscTarget::Deck(2)))
        );
        assert_eq!(classify_osc_address("/4/phrase/current"), None);
        assert_eq!(classify_osc_address("/deck/0/phrase/current"), None);
    }
}
