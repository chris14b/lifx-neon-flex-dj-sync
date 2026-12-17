//! CoreMIDI input, MIDI message parsing, DDJ-400 pad/CC bindings, and MIDI Learn (T8).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use midir::{Ignore, MidiInput, MidiInputConnection};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::{debug, info, warn};

use crate::error::{LightsError, Result};
use crate::input::router::{ActionRouter, ContinuousTarget};
use crate::types::{Action, ManualMusicMode, StrobeDivision};

/// MIDI channel 8 (0-indexed `7`) used by Pioneer DDJ-400 Deck 1 performance pads in Sampler mode.
pub const DDJ400_DECK1_SAMPLER_CHANNEL: u8 = 7;

/// MIDI channel 10 (0-indexed `9`) used by Pioneer DDJ-400 Deck 2 performance pads in Sampler mode.
pub const DDJ400_DECK2_SAMPLER_CHANNEL: u8 = 9;

/// Note numbers for the top row (Pads 1–4) of the DDJ-400 Sampler section (`0x30`..=`0x33`).
pub const DDJ400_SAMPLER_TOP_ROW_NOTES: [u8; 4] = [0x30, 0x31, 0x32, 0x33];

/// Note numbers for the bottom row (Pads 5–8) of the DDJ-400 Sampler section (`0x34`..=`0x37`).
pub const DDJ400_SAMPLER_BOTTOM_ROW_NOTES: [u8; 4] = [0x34, 0x35, 0x36, 0x37];

/// Parsed channel-voice MIDI message relevant to controller mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiMessage {
    /// Note On (`0x9n`, velocity > 0).
    NoteOn {
        channel: u8,
        note: u8,
        velocity: u8,
    },
    /// Note Off (`0x8n`, or `0x9n` with velocity 0).
    NoteOff {
        channel: u8,
        note: u8,
        velocity: u8,
    },
    /// Control Change (`0xBn`).
    ControlChange {
        channel: u8,
        controller: u8,
        value: u8,
    },
}

/// Parses a raw MIDI packet into a [`MidiMessage`], returning `None` for unsupported/realtime bytes.
#[must_use]
pub fn parse_midi_message(bytes: &[u8]) -> Option<MidiMessage> {
    if bytes.len() < 3 {
        return None;
    }
    let status = bytes[0];
    if !(0x80..0xF0).contains(&status) {
        return None;
    }
    let msg_type = status & 0xF0;
    let channel = status & 0x0F;
    let data1 = bytes[1] & 0x7F;
    let data2 = bytes[2] & 0x7F;

    match msg_type {
        0x90 => {
            if data2 == 0 {
                Some(MidiMessage::NoteOff {
                    channel,
                    note: data1,
                    velocity: 0,
                })
            } else {
                Some(MidiMessage::NoteOn {
                    channel,
                    note: data1,
                    velocity: data2,
                })
            }
        }
        0x80 => Some(MidiMessage::NoteOff {
            channel,
            note: data1,
            velocity: data2,
        }),
        0xB0 => Some(MidiMessage::ControlChange {
            channel,
            controller: data1,
            value: data2,
        }),
        _ => None,
    }
}

/// Identifies a MIDI note on a specific 0-indexed channel (`0..=15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MidiNoteKey {
    /// 0-indexed MIDI channel (`0..=15`, displayed as `1..=16`).
    pub channel: u8,
    /// 7-bit MIDI note number (`0..=127`).
    pub note: u8,
}

impl MidiNoteKey {
    /// Creates a new [`MidiNoteKey`], masking `channel` to `0..=15` and `note` to `0..=127`.
    #[must_use]
    pub const fn new(channel: u8, note: u8) -> Self {
        Self {
            channel: channel & 0x0F,
            note: note & 0x7F,
        }
    }
}

impl fmt::Display for MidiNoteKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ch{}:{} (0x{:02X})",
            self.channel + 1,
            self.note,
            self.note
        )
    }
}

impl FromStr for MidiNoteKey {
    type Err = LightsError;

    fn from_str(s: &str) -> Result<Self> {
        parse_channel_data_pair(s, "note").map(|(channel, note)| Self::new(channel, note))
    }
}

impl Serialize for MidiNoteKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("ch{}:{}", self.channel + 1, self.note))
    }
}

impl<'de> Deserialize<'de> for MidiNoteKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Identifies a MIDI Control Change (CC) number on a specific 0-indexed channel (`0..=15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MidiCcKey {
    /// 0-indexed MIDI channel (`0..=15`, displayed as `1..=16`).
    pub channel: u8,
    /// 7-bit MIDI controller number (`0..=127`).
    pub controller: u8,
}

impl MidiCcKey {
    /// Creates a new [`MidiCcKey`], masking `channel` to `0..=15` and `controller` to `0..=127`.
    #[must_use]
    pub const fn new(channel: u8, controller: u8) -> Self {
        Self {
            channel: channel & 0x0F,
            controller: controller & 0x7F,
        }
    }
}

impl fmt::Display for MidiCcKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ch{}:cc{} (0x{:02X})",
            self.channel + 1,
            self.controller,
            self.controller
        )
    }
}

impl FromStr for MidiCcKey {
    type Err = LightsError;

    fn from_str(s: &str) -> Result<Self> {
        parse_channel_data_pair(s, "cc").map(|(channel, controller)| Self::new(channel, controller))
    }
}

impl Serialize for MidiCcKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("ch{}:cc{}", self.channel + 1, self.controller))
    }
}

impl<'de> Deserialize<'de> for MidiCcKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

fn parse_channel_data_pair(raw: &str, prefix: &str) -> Result<(u8, u8)> {
    let trimmed = raw.trim();
    let (ch_part, val_part) = trimmed.split_once(':').ok_or_else(|| {
        LightsError::InvalidInput(format!("expected `ch<1-16>:<num>`, got `{raw}`"))
    })?;
    let ch_str = ch_part
        .trim()
        .strip_prefix("ch")
        .or_else(|| ch_part.trim().strip_prefix("CH"))
        .unwrap_or(ch_part.trim());
    let ch_1based: u8 = ch_str
        .parse()
        .map_err(|_| LightsError::InvalidInput(format!("invalid MIDI channel in `{raw}`")))?;
    if !(1..=16).contains(&ch_1based) {
        return Err(LightsError::InvalidInput(format!(
            "MIDI channel must be in 1..=16, got {ch_1based}"
        )));
    }

    let val_clean = val_part
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches(prefix)
        .trim_start_matches(&prefix.to_ascii_uppercase());
    let data = if let Some(hex) = val_clean
        .strip_prefix("0x")
        .or_else(|| val_clean.strip_prefix("0X"))
    {
        u8::from_str_radix(hex, 16)
    } else {
        val_clean.parse::<u8>()
    }
    .map_err(|_| LightsError::InvalidInput(format!("invalid MIDI data byte in `{raw}`")))?;

    if data > 127 {
        return Err(LightsError::InvalidInput(format!(
            "MIDI data byte must be in 0..=127, got {data}"
        )));
    }

    Ok((ch_1based - 1, data))
}

/// Identifies either a MIDI note or CC control (used by MIDI Learn and event monitoring).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MidiControl {
    Note(MidiNoteKey),
    Cc(MidiCcKey),
}

impl fmt::Display for MidiControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Note(key) => write!(f, "Note {key}"),
            Self::Cc(key) => write!(f, "CC {key}"),
        }
    }
}

/// Action binding for a MIDI Note On / Note Off pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MidiNoteBinding {
    /// Fires `action` once on Note On.
    Trigger { action: Action },
    /// Fires `press` on Note On and `release` on Note Off.
    Momentary { press: Action, release: Action },
    /// Scales Note On velocity (`0..=127` -> `[0.0, 1.0]`) into a [`ContinuousTarget`].
    VelocityContinuous { target: ContinuousTarget },
}

impl MidiNoteBinding {
    /// Creates a one-shot trigger binding fired on Note On.
    #[must_use]
    pub const fn trigger(action: Action) -> Self {
        Self::Trigger { action }
    }

    /// Creates a press-and-hold momentary binding (`press` on Note On, `release` on Note Off).
    #[must_use]
    pub const fn momentary(press: Action, release: Action) -> Self {
        Self::Momentary { press, release }
    }

    /// Creates a velocity-scaled continuous binding.
    #[must_use]
    pub const fn velocity_continuous(target: ContinuousTarget) -> Self {
        Self::VelocityContinuous { target }
    }
}

/// Dispatch item emitted by [`MidiMap::process_message`].
#[derive(Debug, Clone, PartialEq)]
pub enum MidiDispatch {
    Action(Action),
    Continuous {
        target: ContinuousTarget,
        normalized: f32,
    },
}

/// Configurable MIDI note and CC binding map with momentary hold tracking.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MidiMap {
    /// Note bindings keyed by `(channel, note)`.
    pub notes: BTreeMap<MidiNoteKey, MidiNoteBinding>,
    /// Control Change bindings keyed by `(channel, controller)`.
    pub ccs: BTreeMap<MidiCcKey, ContinuousTarget>,
    #[serde(skip)]
    held_notes: BTreeSet<MidiNoteKey>,
}

impl MidiMap {
    /// Creates an empty [`MidiMap`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the default Pioneer DDJ-400 Sampler top-row preset for both decks.
    ///
    /// Top row of Sampler on Deck 1 (`ch8` / `0x97`) and Deck 2 (`ch10` / `0x99`):
    /// - Pad 1 (`0x30` / 48): Hold Dark (`SetSceneDark(true)` / `SetSceneDark(false)`)
    /// - Pad 2 (`0x31` / 49): Strobe 1/2 beat (momentary)
    /// - Pad 3 (`0x32` / 50): Strobe 1/3 beat (momentary)
    /// - Pad 4 (`0x33` / 51): Strobe 1/4 beat (momentary)
    #[must_use]
    pub fn ddj400_sampler_preset() -> Self {
        let mut map = Self::new();
        for channel in [DDJ400_DECK1_SAMPLER_CHANNEL, DDJ400_DECK2_SAMPLER_CHANNEL] {
            map.bind_note(
                MidiNoteKey::new(channel, DDJ400_SAMPLER_TOP_ROW_NOTES[0]),
                MidiNoteBinding::momentary(Action::SetSceneDark(true), Action::SetSceneDark(false)),
            );
            map.bind_note(
                MidiNoteKey::new(channel, DDJ400_SAMPLER_TOP_ROW_NOTES[1]),
                MidiNoteBinding::momentary(
                    Action::SetStrobe(Some(StrobeDivision::HalfBeat)),
                    Action::SetStrobe(None),
                ),
            );
            map.bind_note(
                MidiNoteKey::new(channel, DDJ400_SAMPLER_TOP_ROW_NOTES[2]),
                MidiNoteBinding::momentary(
                    Action::SetStrobe(Some(StrobeDivision::ThirdBeat)),
                    Action::SetStrobe(None),
                ),
            );
            map.bind_note(
                MidiNoteKey::new(channel, DDJ400_SAMPLER_TOP_ROW_NOTES[3]),
                MidiNoteBinding::momentary(
                    Action::SetStrobe(Some(StrobeDivision::QuarterBeat)),
                    Action::SetStrobe(None),
                ),
            );
            map.bind_note(
                MidiNoteKey::new(channel, DDJ400_SAMPLER_BOTTOM_ROW_NOTES[0]),
                MidiNoteBinding::trigger(Action::SetManualMusicMode(ManualMusicMode::Default)),
            );
            map.bind_note(
                MidiNoteKey::new(channel, DDJ400_SAMPLER_BOTTOM_ROW_NOTES[1]),
                MidiNoteBinding::trigger(Action::SetManualMusicMode(ManualMusicMode::Chorus)),
            );
            map.bind_note(
                MidiNoteKey::new(channel, DDJ400_SAMPLER_BOTTOM_ROW_NOTES[2]),
                MidiNoteBinding::trigger(Action::SetManualMusicMode(ManualMusicMode::Down)),
            );
        }
        map
    }

    /// Binds a MIDI note to a [`MidiNoteBinding`], returning any previous binding.
    pub fn bind_note(
        &mut self,
        key: MidiNoteKey,
        binding: MidiNoteBinding,
    ) -> Option<MidiNoteBinding> {
        self.held_notes.remove(&key);
        self.notes.insert(key, binding)
    }

    /// Unbinds a MIDI note, returning its previous binding if present.
    pub fn unbind_note(&mut self, key: &MidiNoteKey) -> Option<MidiNoteBinding> {
        self.held_notes.remove(key);
        self.notes.remove(key)
    }

    /// Binds a MIDI CC controller to a [`ContinuousTarget`], returning any previous target.
    pub fn bind_cc(&mut self, key: MidiCcKey, target: ContinuousTarget) -> Option<ContinuousTarget> {
        self.ccs.insert(key, target)
    }

    /// Unbinds a MIDI CC controller, returning its previous target if present.
    pub fn unbind_cc(&mut self, key: &MidiCcKey) -> Option<ContinuousTarget> {
        self.ccs.remove(key)
    }

    /// Processes a parsed [`MidiMessage`] and returns any resulting dispatches.
    pub fn process_message(&mut self, msg: MidiMessage) -> Vec<MidiDispatch> {
        let mut out = Vec::new();
        match msg {
            MidiMessage::NoteOn {
                channel,
                note,
                velocity,
            } => {
                let key = MidiNoteKey::new(channel, note);
                if let Some(binding) = self.notes.get(&key) {
                    match binding {
                        MidiNoteBinding::Trigger { action } => {
                            out.push(MidiDispatch::Action(action.clone()));
                        }
                        MidiNoteBinding::Momentary { press, .. } => {
                            if self.held_notes.insert(key) {
                                out.push(MidiDispatch::Action(press.clone()));
                            }
                        }
                        MidiNoteBinding::VelocityContinuous { target } => {
                            out.push(MidiDispatch::Continuous {
                                target: target.clone(),
                                normalized: f32::from(velocity) / 127.0,
                            });
                        }
                    }
                }
            }
            MidiMessage::NoteOff { channel, note, .. } => {
                let key = MidiNoteKey::new(channel, note);
                if self.held_notes.remove(&key)
                    && let Some(MidiNoteBinding::Momentary { release, .. }) = self.notes.get(&key)
                {
                    out.push(MidiDispatch::Action(release.clone()));
                }
            }
            MidiMessage::ControlChange {
                channel,
                controller,
                value,
            } => {
                let key = MidiCcKey::new(channel, controller);
                if let Some(target) = self.ccs.get(&key) {
                    out.push(MidiDispatch::Continuous {
                        target: target.clone(),
                        normalized: f32::from(value) / 127.0,
                    });
                }
            }
        }
        out
    }

    /// Releases all currently held momentary MIDI notes and returns their release [`Action`]s.
    pub fn release_all_held(&mut self) -> Vec<Action> {
        let held: Vec<MidiNoteKey> = self.held_notes.iter().copied().collect();
        self.held_notes.clear();
        let mut releases = Vec::new();
        for key in held {
            if let Some(MidiNoteBinding::Momentary { release, .. }) = self.notes.get(&key) {
                releases.push(release.clone());
            }
        }
        releases
    }
}

/// Installs the default DDJ-400 Sampler top-row MIDI preset into `router`.
pub fn install_default_midimap(router: &ActionRouter) {
    let _ = router.replace_midimap(MidiMap::ddj400_sampler_preset());
}

/// Enumerates currently available CoreMIDI input port names.
pub fn list_midi_ports() -> Result<Vec<String>> {
    let mut midi_in = MidiInput::new("lights-midi-enum")
        .map_err(|err| LightsError::Io(std::io::Error::other(format!("MIDI init: {err}"))))?;
    midi_in.ignore(Ignore::None);
    let ports = midi_in.ports();
    let mut names = Vec::with_capacity(ports.len());
    for port in &ports {
        if let Ok(name) = midi_in.port_name(port) {
            names.push(name);
        }
    }
    Ok(names)
}

/// Connection state of the CoreMIDI input service.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MidiConnectionStatus {
    #[default]
    Disconnected,
    Searching,
    Connected {
        port_name: String,
    },
    Error(String),
}

/// Live telemetry counters for [`MidiInputService`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MidiTelemetry {
    pub messages_received: u64,
    pub note_on_count: u64,
    pub note_off_count: u64,
    pub cc_count: u64,
    pub ignored_messages: u64,
    pub reconnect_count: u64,
}

/// Summary of the most recently received MIDI message for UI monitoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiLastEvent {
    pub control: MidiControl,
    pub value: u8,
    pub is_note_off: bool,
    pub summary: String,
}

/// Target action/parameter armed for MIDI Learn.
#[derive(Debug, Clone, PartialEq)]
pub enum MidiLearnTarget {
    NoteTrigger {
        label: String,
        action: Action,
    },
    NoteMomentary {
        label: String,
        press: Action,
        release: Action,
    },
    CcContinuous {
        label: String,
        target: ContinuousTarget,
    },
}

impl MidiLearnTarget {
    /// Human-readable label for the armed MIDI Learn target.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::NoteTrigger { label, .. }
            | Self::NoteMomentary { label, .. }
            | Self::CcContinuous { label, .. } => label,
        }
    }
}

/// Point-in-time snapshot of the CoreMIDI service for UI display.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MidiServiceState {
    pub status: MidiConnectionStatus,
    pub available_ports: Vec<String>,
    pub preferred_port: Option<String>,
    pub telemetry: MidiTelemetry,
    pub last_event: Option<MidiLastEvent>,
    pub learn_armed: Option<MidiLearnTarget>,
    pub last_learn_result: Option<String>,
}

#[derive(Debug)]
struct MidiShared {
    router: ActionRouter,
    state: Mutex<MidiServiceState>,
    force_reconnect: AtomicBool,
    stop: AtomicBool,
    wake: Condvar,
    wake_lock: Mutex<()>,
}

/// Cloneable handle to control CoreMIDI port selection, hot-reconnect, and MIDI Learn.
#[derive(Debug, Clone)]
pub struct MidiHandle {
    shared: Arc<MidiShared>,
}

impl MidiHandle {
    /// Returns a snapshot of the CoreMIDI service state.
    #[must_use]
    pub fn snapshot(&self) -> MidiServiceState {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Selects a specific MIDI input port name, or `None` to auto-detect DDJ-400 / Pioneer.
    pub fn select_port(&self, port_name: Option<String>) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.preferred_port = port_name;
        }
        self.shared.force_reconnect.store(true, Ordering::Release);
        self.wake_watcher();
    }

    /// Triggers an immediate port scan and reconnect attempt.
    pub fn refresh_and_reconnect(&self) {
        self.shared.force_reconnect.store(true, Ordering::Release);
        self.wake_watcher();
    }

    /// Arms MIDI Learn for `target`. The next matching Note On or CC message binds to it.
    pub fn start_learn(&self, target: MidiLearnTarget) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.learn_armed = Some(target);
        state.last_learn_result = None;
    }

    /// Cancels any active MIDI Learn session.
    pub fn cancel_learn(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.learn_armed = None;
    }

    fn wake_watcher(&self) {
        let _guard = self
            .shared
            .wake_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.shared.wake.notify_all();
    }
}

/// Background CoreMIDI service with DDJ-400 auto-detection and hot-reconnect.
pub struct MidiInputService {
    shared: Arc<MidiShared>,
    handle: MidiHandle,
    watcher: Option<JoinHandle<()>>,
}

impl MidiInputService {
    /// Spawns the CoreMIDI watcher/input service bound to `router`.
    pub fn spawn(router: ActionRouter, preferred_port: Option<String>) -> Result<Self> {
        let shared = Arc::new(MidiShared {
            router,
            state: Mutex::new(MidiServiceState {
                status: MidiConnectionStatus::Searching,
                preferred_port,
                ..MidiServiceState::default()
            }),
            force_reconnect: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            wake: Condvar::new(),
            wake_lock: Mutex::new(()),
        });
        let handle = MidiHandle {
            shared: Arc::clone(&shared),
        };

        let watcher_shared = Arc::clone(&shared);
        let watcher = std::thread::Builder::new()
            .name("lights-midi-watcher".to_owned())
            .spawn(move || run_midi_watcher(watcher_shared))
            .map_err(|err| LightsError::Io(std::io::Error::other(format!("MIDI thread: {err}"))))?;

        Ok(Self {
            shared,
            handle,
            watcher: Some(watcher),
        })
    }

    /// Returns a cloneable [`MidiHandle`] for UI and runtime control.
    #[must_use]
    pub fn handle(&self) -> MidiHandle {
        self.handle.clone()
    }

    /// Stops the CoreMIDI watcher, closes any open port, and releases held momentary notes.
    pub fn shutdown(mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.handle.wake_watcher();
        if let Some(join) = self.watcher.take() {
            let _ = join.join();
        }
        let _ = self.shared.router.release_held_midi();
    }
}

impl Drop for MidiInputService {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        {
            let _guard = self
                .shared
                .wake_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.shared.wake.notify_all();
        }
        if let Some(join) = self.watcher.take() {
            let _ = join.join();
        }
    }
}

fn select_target_port(available: &[String], preferred: Option<&str>) -> Option<String> {
    if let Some(pref) = preferred {
        return available.iter().find(|name| name.as_str() == pref).cloned();
    }
    available
        .iter()
        .find(|name| {
            let lower = name.to_ascii_lowercase();
            lower.contains("ddj-400") || lower.contains("ddj400") || lower.contains("pioneer")
        })
        .cloned()
}

fn run_midi_watcher(shared: Arc<MidiShared>) {
    let mut active_conn: Option<(String, MidiInputConnection<()>)> = None;

    while !shared.stop.load(Ordering::Acquire) {
        let ports = match list_midi_ports() {
            Ok(p) => p,
            Err(err) => {
                let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.status = MidiConnectionStatus::Error(err.to_string());
                Vec::new()
            }
        };

        let preferred = {
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.available_ports = ports.clone();
            state.preferred_port.clone()
        };

        let force = shared.force_reconnect.swap(false, Ordering::AcqRel);
        let target = select_target_port(&ports, preferred.as_deref());

        let should_disconnect = match (&active_conn, &target) {
            (Some((connected_name, _)), _) if force => {
                debug!(port = %connected_name, "Forcing CoreMIDI reconnect");
                true
            }
            (Some((connected_name, _)), Some(desired)) if connected_name != desired => true,
            (Some((connected_name, _)), None) => !ports.contains(connected_name),
            (Some((connected_name, _)), Some(_)) => !ports.contains(connected_name),
            (None, _) => false,
        };

        if should_disconnect {
            if let Some((old_name, conn)) = active_conn.take() {
                conn.close();
                let _ = shared.router.release_held_midi();
                info!(port = %old_name, "CoreMIDI port disconnected");
            }
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.status = MidiConnectionStatus::Searching;
        }

        if active_conn.is_none()
            && let Some(port_name) = target
        {
            match open_midi_connection(&port_name, Arc::clone(&shared)) {
                Ok(conn) => {
                    info!(port = %port_name, "Connected CoreMIDI input port");
                    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.status = MidiConnectionStatus::Connected {
                        port_name: port_name.clone(),
                    };
                    state.telemetry.reconnect_count =
                        state.telemetry.reconnect_count.saturating_add(1);
                    active_conn = Some((port_name, conn));
                }
                Err(err) => {
                    warn!(port = %port_name, error = %err, "Failed to open CoreMIDI port");
                    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.status = MidiConnectionStatus::Error(err.to_string());
                }
            }
        } else if active_conn.is_none() {
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !matches!(state.status, MidiConnectionStatus::Error(_)) {
                state.status = MidiConnectionStatus::Searching;
            }
        }

        let guard = shared
            .wake_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let _ = shared.wake.wait_timeout(guard, Duration::from_millis(1000));
    }

    if let Some((_name, conn)) = active_conn.take() {
        conn.close();
    }
}

fn open_midi_connection(
    port_name: &str,
    shared: Arc<MidiShared>,
) -> Result<MidiInputConnection<()>> {
    let mut midi_in = MidiInput::new("lights-midi-in")
        .map_err(|err| LightsError::Io(std::io::Error::other(format!("MIDI init: {err}"))))?;
    midi_in.ignore(Ignore::None);

    let port = midi_in
        .ports()
        .into_iter()
        .find(|p| midi_in.port_name(p).ok().as_deref() == Some(port_name))
        .ok_or_else(|| {
            LightsError::InvalidInput(format!("MIDI port `{port_name}` disappeared"))
        })?;

    midi_in
        .connect(
            &port,
            "lights-midi-listener",
            move |_timestamp_us, bytes, _| {
                handle_incoming_midi_bytes(&shared, bytes);
            },
            (),
        )
        .map_err(|err| LightsError::Io(std::io::Error::other(format!("MIDI connect: {err}"))))
}

/// Processes a raw incoming MIDI packet against [`MidiShared`] (used by the CoreMIDI callback and tests).
fn handle_incoming_midi_bytes(shared: &MidiShared, bytes: &[u8]) {
    let Some(msg) = parse_midi_message(bytes) else {
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.telemetry.messages_received = state.telemetry.messages_received.saturating_add(1);
        state.telemetry.ignored_messages = state.telemetry.ignored_messages.saturating_add(1);
        return;
    };

    let mut learn_consumed = false;
    {
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.telemetry.messages_received = state.telemetry.messages_received.saturating_add(1);

        match msg {
            MidiMessage::NoteOn {
                channel,
                note,
                velocity,
            } => {
                state.telemetry.note_on_count = state.telemetry.note_on_count.saturating_add(1);
                let key = MidiNoteKey::new(channel, note);
                let control = MidiControl::Note(key);
                state.last_event = Some(MidiLastEvent {
                    control,
                    value: velocity,
                    is_note_off: false,
                    summary: format!("{control} vel={velocity}"),
                });

                if let Some(target) = state.learn_armed.take() {
                    match target {
                        MidiLearnTarget::NoteTrigger { label, action } => {
                            shared
                                .router
                                .bind_midi_note(key, MidiNoteBinding::trigger(action));
                            state.last_learn_result = Some(format!("Bound `{label}` -> {key}"));
                            learn_consumed = true;
                        }
                        MidiLearnTarget::NoteMomentary {
                            label,
                            press,
                            release,
                        } => {
                            shared
                                .router
                                .bind_midi_note(key, MidiNoteBinding::momentary(press, release));
                            state.last_learn_result = Some(format!("Bound `{label}` -> {key}"));
                            learn_consumed = true;
                        }
                        MidiLearnTarget::CcContinuous { label, target } => {
                            // Allow velocity-sensitive pad learning if a note arrives for a continuous target.
                            shared
                                .router
                                .bind_midi_note(key, MidiNoteBinding::velocity_continuous(target));
                            state.last_learn_result =
                                Some(format!("Bound `{label}` (velocity) -> {key}"));
                            learn_consumed = true;
                        }
                    }
                }
            }
            MidiMessage::NoteOff {
                channel,
                note,
                velocity,
            } => {
                state.telemetry.note_off_count = state.telemetry.note_off_count.saturating_add(1);
                let key = MidiNoteKey::new(channel, note);
                let control = MidiControl::Note(key);
                state.last_event = Some(MidiLastEvent {
                    control,
                    value: velocity,
                    is_note_off: true,
                    summary: format!("{control} OFF"),
                });
            }
            MidiMessage::ControlChange {
                channel,
                controller,
                value,
            } => {
                state.telemetry.cc_count = state.telemetry.cc_count.saturating_add(1);
                shared.router.engine().update_ddj400_mixer_cc(channel, controller, value);
                let key = MidiCcKey::new(channel, controller);
                let control = MidiControl::Cc(key);
                state.last_event = Some(MidiLastEvent {
                    control,
                    value,
                    is_note_off: false,
                    summary: format!("{control} val={value}"),
                });

                if let Some(target) = state.learn_armed.take() {
                    match target {
                        MidiLearnTarget::CcContinuous { label, target } => {
                            shared.router.bind_midi_cc(key, target);
                            state.last_learn_result = Some(format!("Bound `{label}` -> {key}"));
                            learn_consumed = true;
                        }
                        other => {
                            // Keep armed if a CC moved accidentally while waiting for a pad press.
                            state.last_learn_result = Some(format!(
                                "Ignored CC {key} while learning `{}` (press a pad)",
                                other.label()
                            ));
                            state.learn_armed = Some(other);
                        }
                    }
                }
            }
        }
    }

    if !learn_consumed && let Err(err) = shared.router.handle_midi_message(msg) {
        warn!(error = %err, "Failed to dispatch MIDI action");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_note_on_off_velocity_zero_and_cc() {
        assert_eq!(
            parse_midi_message(&[0x97, 0x30, 0x7F]),
            Some(MidiMessage::NoteOn {
                channel: 7,
                note: 0x30,
                velocity: 127
            })
        );
        // Note On with velocity 0 is normalized to NoteOff.
        assert_eq!(
            parse_midi_message(&[0x97, 0x30, 0x00]),
            Some(MidiMessage::NoteOff {
                channel: 7,
                note: 0x30,
                velocity: 0
            })
        );
        assert_eq!(
            parse_midi_message(&[0x89, 0x33, 0x40]),
            Some(MidiMessage::NoteOff {
                channel: 9,
                note: 0x33,
                velocity: 64
            })
        );
        assert_eq!(
            parse_midi_message(&[0xB0, 0x07, 0x64]),
            Some(MidiMessage::ControlChange {
                channel: 0,
                controller: 7,
                value: 100
            })
        );
        // Realtime clock / truncated messages are ignored.
        assert_eq!(parse_midi_message(&[0xF8]), None);
        assert_eq!(parse_midi_message(&[0x90, 0x30]), None);
    }

    #[test]
    fn ddj400_sampler_preset_maps_both_decks_top_row_to_dark_and_three_strobes() {
        let mut map = MidiMap::ddj400_sampler_preset();

        for ch in [DDJ400_DECK1_SAMPLER_CHANNEL, DDJ400_DECK2_SAMPLER_CHANNEL] {
            // Pad 1 (0x30): Hold Dark
            assert_eq!(
                map.process_message(MidiMessage::NoteOn {
                    channel: ch,
                    note: 0x30,
                    velocity: 127,
                }),
                vec![MidiDispatch::Action(Action::SetSceneDark(true))]
            );
            assert_eq!(
                map.process_message(MidiMessage::NoteOff {
                    channel: ch,
                    note: 0x30,
                    velocity: 0,
                }),
                vec![MidiDispatch::Action(Action::SetSceneDark(false))]
            );

            // Pad 2 (0x31): 1/2 beat strobe
            assert_eq!(
                map.process_message(MidiMessage::NoteOn {
                    channel: ch,
                    note: 0x31,
                    velocity: 127,
                }),
                vec![MidiDispatch::Action(Action::SetStrobe(Some(
                    StrobeDivision::HalfBeat
                )))]
            );
            assert_eq!(
                map.process_message(MidiMessage::NoteOff {
                    channel: ch,
                    note: 0x31,
                    velocity: 0,
                }),
                vec![MidiDispatch::Action(Action::SetStrobe(None))]
            );

            // Pad 3 (0x32): 1/3 beat strobe
            assert_eq!(
                map.process_message(MidiMessage::NoteOn {
                    channel: ch,
                    note: 0x32,
                    velocity: 127,
                }),
                vec![MidiDispatch::Action(Action::SetStrobe(Some(
                    StrobeDivision::ThirdBeat
                )))]
            );
            assert_eq!(
                map.process_message(MidiMessage::NoteOff {
                    channel: ch,
                    note: 0x32,
                    velocity: 0,
                }),
                vec![MidiDispatch::Action(Action::SetStrobe(None))]
            );

            // Pad 4 (0x33): 1/4 beat strobe
            assert_eq!(
                map.process_message(MidiMessage::NoteOn {
                    channel: ch,
                    note: 0x33,
                    velocity: 127,
                }),
                vec![MidiDispatch::Action(Action::SetStrobe(Some(
                    StrobeDivision::QuarterBeat
                )))]
            );
            assert_eq!(
                map.process_message(MidiMessage::NoteOff {
                    channel: ch,
                    note: 0x33,
                    velocity: 0,
                }),
                vec![MidiDispatch::Action(Action::SetStrobe(None))]
            );
        }
    }

    #[test]
    fn ddj400_sampler_preset_maps_both_decks_bottom_row_to_manual_music_modes() {
        let mut map = MidiMap::ddj400_sampler_preset();

        for ch in [DDJ400_DECK1_SAMPLER_CHANNEL, DDJ400_DECK2_SAMPLER_CHANNEL] {
            assert_eq!(
                map.process_message(MidiMessage::NoteOn {
                    channel: ch,
                    note: 0x34,
                    velocity: 127,
                }),
                vec![MidiDispatch::Action(Action::SetManualMusicMode(
                    ManualMusicMode::Default
                ))]
            );
            assert_eq!(
                map.process_message(MidiMessage::NoteOn {
                    channel: ch,
                    note: 0x35,
                    velocity: 127,
                }),
                vec![MidiDispatch::Action(Action::SetManualMusicMode(
                    ManualMusicMode::Chorus
                ))]
            );
            assert_eq!(
                map.process_message(MidiMessage::NoteOn {
                    channel: ch,
                    note: 0x36,
                    velocity: 127,
                }),
                vec![MidiDispatch::Action(Action::SetManualMusicMode(
                    ManualMusicMode::Down
                ))]
            );
        }
    }

    #[test]
    fn midimap_release_all_held_and_cc_scaling() {
        let mut map = MidiMap::ddj400_sampler_preset();
        map.bind_cc(
            MidiCcKey::new(0, 19),
            ContinuousTarget::MasterBrightness { min: 0.0, max: 1.0 },
        );

        let cc_out = map.process_message(MidiMessage::ControlChange {
            channel: 0,
            controller: 19,
            value: 127,
        });
        assert_eq!(
            cc_out,
            vec![MidiDispatch::Continuous {
                target: ContinuousTarget::MasterBrightness { min: 0.0, max: 1.0 },
                normalized: 1.0,
            }]
        );

        // Hold Deck 1 Pad 1 without NoteOff, then release_all_held
        let _ = map.process_message(MidiMessage::NoteOn {
            channel: DDJ400_DECK1_SAMPLER_CHANNEL,
            note: 0x30,
            velocity: 127,
        });
        assert_eq!(map.release_all_held(), vec![Action::SetSceneDark(false)]);
        assert!(map.release_all_held().is_empty());
    }

    #[test]
    fn midi_note_and_cc_key_parse_and_toml_roundtrip() {
        let mut map = MidiMap::ddj400_sampler_preset();
        map.bind_cc(
            MidiCcKey::new(1, 7),
            ContinuousTarget::MasterBrightness { min: 0.0, max: 1.0 },
        );

        let toml_str = toml::to_string_pretty(&map).expect("serialize MidiMap");
        let parsed: MidiMap = toml::from_str(&toml_str).expect("deserialize MidiMap");
        assert_eq!(parsed.notes, map.notes);
        assert_eq!(parsed.ccs, map.ccs);

        assert_eq!(
            "ch8:0x30".parse::<MidiNoteKey>().expect("parse hex note"),
            MidiNoteKey::new(7, 0x30)
        );
        assert_eq!(
            "ch10:cc7".parse::<MidiCcKey>().expect("parse cc"),
            MidiCcKey::new(9, 7)
        );
    }

    #[test]
    fn select_target_port_prefers_ddj400_when_auto() {
        let ports = vec![
            "IAC Driver Bus 1".to_owned(),
            "Pioneer DDJ-400".to_owned(),
            "Launchpad Mini".to_owned(),
        ];
        assert_eq!(
            select_target_port(&ports, None).as_deref(),
            Some("Pioneer DDJ-400")
        );
        assert_eq!(
            select_target_port(&ports, Some("Launchpad Mini")).as_deref(),
            Some("Launchpad Mini")
        );
        assert_eq!(
            select_target_port(&ports, Some("Missing")),
            None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ddj400_sampler_bytes_and_midi_learn_update_render_engine_state() {
        use std::sync::Arc;
        use tokio::sync::Mutex as AsyncMutex;

        use crate::clock::{ClockManager, InternalClock, InternalClockConfig, SharedClock};
        use crate::engine::{Compositor, RenderEngine, RenderEngineConfig};
        use crate::lifx::{FramePacer, LifxTarget, MacAddress, PacerConfig, PacketTransport};
        use crate::types::ShowState;

        struct NoopTransport;
        impl PacketTransport for NoopTransport {
            async fn send_packet(&mut self, packet: &[u8]) -> Result<usize> {
                Ok(packet.len())
            }
        }

        let pacer = FramePacer::spawn_with_transport(
            NoopTransport,
            LifxTarget::new(1, MacAddress::BROADCAST),
            PacerConfig::with_max_fps(30),
        )
        .expect("spawn pacer");
        let clock = SharedClock::new(ClockManager::new(InternalClock::new(
            InternalClockConfig::default(),
        )));
        let engine = RenderEngine::spawn(
            RenderEngineConfig::default(),
            Compositor::new(),
            ShowState::default(),
            clock,
            pacer.handle(),
        )
        .expect("spawn engine");
        let router = ActionRouter::new(
            SharedClock::new(ClockManager::new(InternalClock::new(
                InternalClockConfig::default(),
            ))),
            engine.handle(),
        );
        install_default_midimap(&router);

        let shared = MidiShared {
            router: router.clone(),
            state: Mutex::new(MidiServiceState::default()),
            force_reconnect: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            wake: Condvar::new(),
            wake_lock: Mutex::new(()),
        };
        let _keep_type = Arc::new(AsyncMutex::new(()));

        // Deck 1 Pad 1 (0x97, 0x30, 0x7F) -> scene_dark = true; release (0x87, 0x30, 0x00) -> false
        handle_incoming_midi_bytes(&shared, &[0x97, 0x30, 0x7F]);
        tokio::task::yield_now().await;
        assert!(engine.handle().state().scene_dark);

        handle_incoming_midi_bytes(&shared, &[0x87, 0x30, 0x00]);
        tokio::task::yield_now().await;
        assert!(!engine.handle().state().scene_dark);

        // Deck 2 Pad 2 (0x99, 0x31, 0x7F) -> HalfBeat strobe; NoteOn vel=0 release -> None
        handle_incoming_midi_bytes(&shared, &[0x99, 0x31, 0x7F]);
        tokio::task::yield_now().await;
        assert_eq!(
            engine.handle().state().active_strobe,
            Some(StrobeDivision::HalfBeat)
        );

        handle_incoming_midi_bytes(&shared, &[0x99, 0x31, 0x00]);
        tokio::task::yield_now().await;
        assert_eq!(engine.handle().state().active_strobe, None);

        // Deck 1 Pad 3 & Deck 2 Pad 4 -> ThirdBeat & QuarterBeat
        handle_incoming_midi_bytes(&shared, &[0x97, 0x32, 0x7F]);
        tokio::task::yield_now().await;
        assert_eq!(
            engine.handle().state().active_strobe,
            Some(StrobeDivision::ThirdBeat)
        );
        handle_incoming_midi_bytes(&shared, &[0x87, 0x32, 0x00]);

        handle_incoming_midi_bytes(&shared, &[0x99, 0x33, 0x7F]);
        tokio::task::yield_now().await;
        assert_eq!(
            engine.handle().state().active_strobe,
            Some(StrobeDivision::QuarterBeat)
        );
        handle_incoming_midi_bytes(&shared, &[0x89, 0x33, 0x00]);

        // MIDI Learn: arm Master Dimmer CC, send CC on Ch 1 CC 19 value 64 (~0.5)
        let handle = MidiHandle {
            shared: Arc::new(shared),
        };
        handle.start_learn(MidiLearnTarget::CcContinuous {
            label: "Master Dimmer".to_owned(),
            target: ContinuousTarget::MasterBrightness { min: 0.0, max: 1.0 },
        });
        handle_incoming_midi_bytes(&handle.shared, &[0xB0, 19, 64]);
        assert!(handle.snapshot().learn_armed.is_none());
        // Next CC message drives MasterBrightness
        handle_incoming_midi_bytes(&handle.shared, &[0xB0, 19, 0]);
        tokio::task::yield_now().await;
        assert!((engine.handle().state().master_brightness - 0.0).abs() < 1e-4);

        let _ = engine.shutdown().await;
        let _ = pacer.shutdown().await;
    }
}
