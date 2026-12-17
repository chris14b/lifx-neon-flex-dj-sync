//! Action routing, keyboard bindings, CoreMIDI (DDJ-400), and `rkbx_link` OSC ingestion.
//!
//! Populated in T6 (Action router & keyboard), T8 (CoreMIDI), and T9 (`rkbx_link` OSC).

pub mod keyboard;
pub mod midi;
pub mod osc;
pub mod router;

pub use keyboard::{
    KeyBinding, KeyBindingEntry, KeyChord, KeyCode, KeyEvent, KeyEventKind, KeyMap, KeyModifiers,
};
pub use midi::{
    DDJ400_DECK1_SAMPLER_CHANNEL, DDJ400_DECK2_SAMPLER_CHANNEL, DDJ400_SAMPLER_BOTTOM_ROW_NOTES,
    DDJ400_SAMPLER_TOP_ROW_NOTES, MidiCcKey, MidiConnectionStatus, MidiControl, MidiDispatch,
    MidiHandle, MidiInputService, MidiLastEvent, MidiLearnTarget, MidiMap, MidiMessage,
    MidiNoteBinding, MidiNoteKey, MidiServiceState, MidiTelemetry, install_default_midimap,
    list_midi_ports, parse_midi_message,
};
pub use osc::{
    DEFAULT_OSC_PORT, OscDatagramSource, OscDispatchReport, OscProcessor, OscReceiver,
    OscReceiverConfig, OscReceiverHandle, OscTelemetry,
};
pub use router::{
    ActionOutcome, ActionRouter, ActionRouterTelemetry, ContinuousTarget, HookTrigger,
    apply_action_sync,
};
