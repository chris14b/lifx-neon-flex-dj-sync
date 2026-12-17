//! Translation between `egui` keyboard/focus events and the T6 [`ActionRouter`].

use eframe::egui;

use crate::input::{ActionOutcome, ActionRouter, KeyChord, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Translates an [`egui::Key`] into the toolkit-agnostic [`KeyCode`].
#[must_use]
pub const fn egui_key_to_keycode(key: egui::Key) -> Option<KeyCode> {
    match key {
        egui::Key::A => Some(KeyCode::A),
        egui::Key::B => Some(KeyCode::B),
        egui::Key::C => Some(KeyCode::C),
        egui::Key::D => Some(KeyCode::D),
        egui::Key::E => Some(KeyCode::E),
        egui::Key::F => Some(KeyCode::F),
        egui::Key::G => Some(KeyCode::G),
        egui::Key::H => Some(KeyCode::H),
        egui::Key::I => Some(KeyCode::I),
        egui::Key::J => Some(KeyCode::J),
        egui::Key::K => Some(KeyCode::K),
        egui::Key::L => Some(KeyCode::L),
        egui::Key::M => Some(KeyCode::M),
        egui::Key::N => Some(KeyCode::N),
        egui::Key::O => Some(KeyCode::O),
        egui::Key::P => Some(KeyCode::P),
        egui::Key::Q => Some(KeyCode::Q),
        egui::Key::R => Some(KeyCode::R),
        egui::Key::S => Some(KeyCode::S),
        egui::Key::T => Some(KeyCode::T),
        egui::Key::U => Some(KeyCode::U),
        egui::Key::V => Some(KeyCode::V),
        egui::Key::W => Some(KeyCode::W),
        egui::Key::X => Some(KeyCode::X),
        egui::Key::Y => Some(KeyCode::Y),
        egui::Key::Z => Some(KeyCode::Z),
        egui::Key::Num0 => Some(KeyCode::Num0),
        egui::Key::Num1 => Some(KeyCode::Num1),
        egui::Key::Num2 => Some(KeyCode::Num2),
        egui::Key::Num3 => Some(KeyCode::Num3),
        egui::Key::Num4 => Some(KeyCode::Num4),
        egui::Key::Num5 => Some(KeyCode::Num5),
        egui::Key::Num6 => Some(KeyCode::Num6),
        egui::Key::Num7 => Some(KeyCode::Num7),
        egui::Key::Num8 => Some(KeyCode::Num8),
        egui::Key::Num9 => Some(KeyCode::Num9),
        egui::Key::F1 => Some(KeyCode::F1),
        egui::Key::F2 => Some(KeyCode::F2),
        egui::Key::F3 => Some(KeyCode::F3),
        egui::Key::F4 => Some(KeyCode::F4),
        egui::Key::F5 => Some(KeyCode::F5),
        egui::Key::F6 => Some(KeyCode::F6),
        egui::Key::F7 => Some(KeyCode::F7),
        egui::Key::F8 => Some(KeyCode::F8),
        egui::Key::F9 => Some(KeyCode::F9),
        egui::Key::F10 => Some(KeyCode::F10),
        egui::Key::F11 => Some(KeyCode::F11),
        egui::Key::F12 => Some(KeyCode::F12),
        egui::Key::Space => Some(KeyCode::Space),
        egui::Key::Enter => Some(KeyCode::Enter),
        egui::Key::Escape => Some(KeyCode::Escape),
        egui::Key::Tab => Some(KeyCode::Tab),
        egui::Key::Backspace => Some(KeyCode::Backspace),
        egui::Key::Delete => Some(KeyCode::Delete),
        egui::Key::Insert => Some(KeyCode::Insert),
        egui::Key::ArrowUp => Some(KeyCode::ArrowUp),
        egui::Key::ArrowDown => Some(KeyCode::ArrowDown),
        egui::Key::ArrowLeft => Some(KeyCode::ArrowLeft),
        egui::Key::ArrowRight => Some(KeyCode::ArrowRight),
        egui::Key::Home => Some(KeyCode::Home),
        egui::Key::End => Some(KeyCode::End),
        egui::Key::PageUp => Some(KeyCode::PageUp),
        egui::Key::PageDown => Some(KeyCode::PageDown),
        egui::Key::Minus => Some(KeyCode::Minus),
        egui::Key::Equals => Some(KeyCode::Equals),
        egui::Key::OpenBracket => Some(KeyCode::LeftBracket),
        egui::Key::CloseBracket => Some(KeyCode::RightBracket),
        egui::Key::Backslash => Some(KeyCode::Backslash),
        egui::Key::Semicolon => Some(KeyCode::Semicolon),
        egui::Key::Quote => Some(KeyCode::Quote),
        egui::Key::Comma => Some(KeyCode::Comma),
        egui::Key::Period => Some(KeyCode::Period),
        egui::Key::Slash => Some(KeyCode::Slash),
        egui::Key::Backtick => Some(KeyCode::Backtick),
        _ => None,
    }
}

/// Converts [`egui::Modifiers`] into [`KeyModifiers`].
#[must_use]
pub const fn egui_modifiers_to_key_modifiers(mods: egui::Modifiers) -> KeyModifiers {
    KeyModifiers {
        shift: mods.shift,
        ctrl: mods.ctrl,
        alt: mods.alt,
        command: mods.mac_cmd,
    }
}

/// Extracts normalized [`KeyEvent`]s from an [`egui::Event`] slice.
#[must_use]
pub fn extract_key_events(events: &[egui::Event]) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    for event in events {
        if let egui::Event::Key {
            key,
            pressed,
            repeat,
            modifiers,
            ..
        } = event
            && let Some(code) = egui_key_to_keycode(*key)
        {
            out.push(KeyEvent {
                chord: KeyChord::with_modifiers(code, egui_modifiers_to_key_modifiers(*modifiers)),
                kind: if *pressed {
                    KeyEventKind::Down
                } else {
                    KeyEventKind::Up
                },
                repeat: *repeat,
            });
        }
    }
    out
}

/// Routes `egui` keyboard press/release events for the current frame into `router`,
/// suppressing shortcuts while a text field has keyboard focus and releasing held momentary
/// keys automatically if the window loses focus.
pub fn dispatch_egui_keyboard(router: &ActionRouter, ctx: &egui::Context) -> Vec<ActionOutcome> {
    let (focused, raw_events) = ctx.input(|i| (i.focused, i.events.clone()));

    if !focused {
        return router.release_held_keys().unwrap_or_default();
    }

    let text_focused = ctx.egui_wants_keyboard_input();
    let key_events = extract_key_events(&raw_events);
    let mut outcomes = Vec::new();
    for event in key_events {
        // Allow key-up events through even if a text box gained focus mid-hold so momentary
        // overrides never stick; suppress new key-downs while typing in a text field.
        if text_focused && event.kind == KeyEventKind::Down {
            continue;
        }
        if let Ok(mut routed) = router.handle_key_event(event) {
            outcomes.append(&mut routed);
        }
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_press_repeat_and_release_events_with_modifiers() {
        let events = vec![
            egui::Event::Key {
                key: egui::Key::Space,
                physical_key: Some(egui::Key::Space),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    shift: true,
                    ..egui::Modifiers::NONE
                },
            },
            egui::Event::Key {
                key: egui::Key::Space,
                physical_key: Some(egui::Key::Space),
                pressed: true,
                repeat: true,
                modifiers: egui::Modifiers {
                    shift: true,
                    ..egui::Modifiers::NONE
                },
            },
            egui::Event::Key {
                key: egui::Key::Space,
                physical_key: Some(egui::Key::Space),
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text(" ".to_owned()),
        ];

        let parsed = extract_key_events(&events);
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            parsed[0],
            KeyEvent::down_chord(KeyChord::with_modifiers(KeyCode::Space, KeyModifiers::SHIFT))
        );
        assert_eq!(
            parsed[1],
            KeyEvent::repeat_chord(KeyChord::with_modifiers(KeyCode::Space, KeyModifiers::SHIFT))
        );
        assert_eq!(parsed[2], KeyEvent::up(KeyCode::Space));
    }

    #[test]
    fn maps_command_and_navigation_keys() {
        assert_eq!(egui_key_to_keycode(egui::Key::OpenBracket), Some(KeyCode::LeftBracket));
        assert_eq!(egui_key_to_keycode(egui::Key::F12), Some(KeyCode::F12));
        assert_eq!(egui_key_to_keycode(egui::Key::ArrowUp), Some(KeyCode::ArrowUp));
        assert_eq!(egui_key_to_keycode(egui::Key::Copy), None);

        let mods = egui_modifiers_to_key_modifiers(egui::Modifiers {
            alt: true,
            ctrl: true,
            shift: false,
            mac_cmd: true,
            command: true,
        });
        assert!(mods.alt);
        assert!(mods.ctrl);
        assert!(!mods.shift);
        assert!(mods.command);
    }

    #[tokio::test(start_paused = true)]
    async fn dispatch_egui_keyboard_routes_press_release_and_focus_loss_in_headless_ctx() {
        use std::sync::{Arc, Mutex, PoisonError};
        use crate::clock::{ClockManager, InternalClock, SharedClock};
        use crate::engine::{Compositor, RenderEngine, RenderEngineConfig};
        use crate::input::KeyBinding;
        use crate::lifx::{DEFAULT_SOURCE_ID, FramePacer, LifxTarget, MacAddress, PacerConfig, PacketTransport};
        use crate::types::ShowState;

        #[derive(Default, Clone)]
        struct NoopTransport(Arc<Mutex<Vec<Vec<u8>>>>);
        impl PacketTransport for NoopTransport {
            async fn send_packet<'a>(&'a mut self, packet: &'a [u8]) -> crate::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(packet.to_vec());
                Ok(packet.len())
            }
        }

        let pacer = FramePacer::spawn_with_transport(
            NoopTransport::default(),
            LifxTarget::new(DEFAULT_SOURCE_ID, MacAddress::BROADCAST),
            PacerConfig::default(),
        )
        .expect("pacer");
        let clock = SharedClock::new(ClockManager::new(InternalClock::default()));
        let engine = RenderEngine::spawn(
            RenderEngineConfig::default(),
            Compositor::new(),
            ShowState::default(),
            clock.clone(),
            pacer.handle(),
        )
        .expect("engine");

        let router = ActionRouter::new(clock, engine.handle());
        router.bind_key(KeyCode::Space, KeyBinding::momentary_override("flash"));

        let ctx = egui::Context::default();

        // 1. Key press in focused window activates momentary override.
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                focused: true,
                events: vec![egui::Event::Key {
                    key: egui::Key::Space,
                    physical_key: Some(egui::Key::Space),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                dispatch_egui_keyboard(&router, ui.ctx());
            },
        );
        out1.textures_delta.clear();
        assert!(router.engine().state().active_overrides.contains("flash"));

        // 2. Focus loss automatically releases held momentary override.
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                focused: false,
                ..Default::default()
            },
            |ui| {
                dispatch_egui_keyboard(&router, ui.ctx());
            },
        );
        out2.textures_delta.clear();
        assert!(!router.engine().state().active_overrides.contains("flash"));

        engine.shutdown().await.expect("shutdown engine");
        pacer.shutdown().await.expect("shutdown pacer");
    }
}
