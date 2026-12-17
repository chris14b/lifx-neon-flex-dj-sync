//! Native `eframe`/`egui` live-performance control UI.
//!
//! Populated in T7.

pub mod app;
pub mod color;
pub mod controller;
pub mod keys;

pub use app::{
    LightsApp, PadActionKind, PadMode, PhraseReleaseController, TriggerPad, default_trigger_pads,
    install_default_keymap,
};
pub use color::{hsbk_to_color32, zone_frame_to_colors};
pub use controller::{ConnectionState, DeviceController, DeviceControllerState};
pub use keys::{
    dispatch_egui_keyboard, egui_key_to_keycode, egui_modifiers_to_key_modifiers, extract_key_events,
};
