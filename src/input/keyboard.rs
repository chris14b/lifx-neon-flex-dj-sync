//! Toolkit-agnostic keyboard input types, chord parsing, and key-down/key-up binding map.
//!
//! Designed so any UI or OS event loop (such as `eframe`/`egui` in T7) can translate
//! native key press/release events into [`KeyEvent`]s without coupling `input` to a GUI crate.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{LightsError, Result};
use crate::types::Action;

/// Logical keyboard keys supported by the bindable action router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Num0,
    Num1,
    Num2,
    Num3,
    Num4,
    Num5,
    Num6,
    Num7,
    Num8,
    Num9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    Space,
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Insert,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
    Minus,
    Equals,
    LeftBracket,
    RightBracket,
    Backslash,
    Semicolon,
    Quote,
    Comma,
    Period,
    Slash,
    Backtick,
}

impl KeyCode {
    /// Human-readable short key label for UI display and chord formatting.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
            Self::E => "E",
            Self::F => "F",
            Self::G => "G",
            Self::H => "H",
            Self::I => "I",
            Self::J => "J",
            Self::K => "K",
            Self::L => "L",
            Self::M => "M",
            Self::N => "N",
            Self::O => "O",
            Self::P => "P",
            Self::Q => "Q",
            Self::R => "R",
            Self::S => "S",
            Self::T => "T",
            Self::U => "U",
            Self::V => "V",
            Self::W => "W",
            Self::X => "X",
            Self::Y => "Y",
            Self::Z => "Z",
            Self::Num0 => "0",
            Self::Num1 => "1",
            Self::Num2 => "2",
            Self::Num3 => "3",
            Self::Num4 => "4",
            Self::Num5 => "5",
            Self::Num6 => "6",
            Self::Num7 => "7",
            Self::Num8 => "8",
            Self::Num9 => "9",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::Space => "Space",
            Self::Enter => "Enter",
            Self::Escape => "Escape",
            Self::Tab => "Tab",
            Self::Backspace => "Backspace",
            Self::Delete => "Delete",
            Self::Insert => "Insert",
            Self::ArrowUp => "ArrowUp",
            Self::ArrowDown => "ArrowDown",
            Self::ArrowLeft => "ArrowLeft",
            Self::ArrowRight => "ArrowRight",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::Minus => "Minus",
            Self::Equals => "Equals",
            Self::LeftBracket => "LeftBracket",
            Self::RightBracket => "RightBracket",
            Self::Backslash => "Backslash",
            Self::Semicolon => "Semicolon",
            Self::Quote => "Quote",
            Self::Comma => "Comma",
            Self::Period => "Period",
            Self::Slash => "Slash",
            Self::Backtick => "Backtick",
        }
    }
}

impl fmt::Display for KeyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for KeyCode {
    type Err = LightsError;

    fn from_str(s: &str) -> Result<Self> {
        let norm = s.trim().to_ascii_lowercase();
        match norm.as_str() {
            "a" => Ok(Self::A),
            "b" => Ok(Self::B),
            "c" => Ok(Self::C),
            "d" => Ok(Self::D),
            "e" => Ok(Self::E),
            "f" => Ok(Self::F),
            "g" => Ok(Self::G),
            "h" => Ok(Self::H),
            "i" => Ok(Self::I),
            "j" => Ok(Self::J),
            "k" => Ok(Self::K),
            "l" => Ok(Self::L),
            "m" => Ok(Self::M),
            "n" => Ok(Self::N),
            "o" => Ok(Self::O),
            "p" => Ok(Self::P),
            "q" => Ok(Self::Q),
            "r" => Ok(Self::R),
            "s" => Ok(Self::S),
            "t" => Ok(Self::T),
            "u" => Ok(Self::U),
            "v" => Ok(Self::V),
            "w" => Ok(Self::W),
            "x" => Ok(Self::X),
            "y" => Ok(Self::Y),
            "z" => Ok(Self::Z),
            "0" | "num0" | "digit0" => Ok(Self::Num0),
            "1" | "num1" | "digit1" => Ok(Self::Num1),
            "2" | "num2" | "digit2" => Ok(Self::Num2),
            "3" | "num3" | "digit3" => Ok(Self::Num3),
            "4" | "num4" | "digit4" => Ok(Self::Num4),
            "5" | "num5" | "digit5" => Ok(Self::Num5),
            "6" | "num6" | "digit6" => Ok(Self::Num6),
            "7" | "num7" | "digit7" => Ok(Self::Num7),
            "8" | "num8" | "digit8" => Ok(Self::Num8),
            "9" | "num9" | "digit9" => Ok(Self::Num9),
            "f1" => Ok(Self::F1),
            "f2" => Ok(Self::F2),
            "f3" => Ok(Self::F3),
            "f4" => Ok(Self::F4),
            "f5" => Ok(Self::F5),
            "f6" => Ok(Self::F6),
            "f7" => Ok(Self::F7),
            "f8" => Ok(Self::F8),
            "f9" => Ok(Self::F9),
            "f10" => Ok(Self::F10),
            "f11" => Ok(Self::F11),
            "f12" => Ok(Self::F12),
            "space" | " " => Ok(Self::Space),
            "enter" | "return" => Ok(Self::Enter),
            "esc" | "escape" => Ok(Self::Escape),
            "tab" => Ok(Self::Tab),
            "backspace" => Ok(Self::Backspace),
            "del" | "delete" => Ok(Self::Delete),
            "ins" | "insert" => Ok(Self::Insert),
            "up" | "arrowup" | "arrow_up" => Ok(Self::ArrowUp),
            "down" | "arrowdown" | "arrow_down" => Ok(Self::ArrowDown),
            "left" | "arrowleft" | "arrow_left" => Ok(Self::ArrowLeft),
            "right" | "arrowright" | "arrow_right" => Ok(Self::ArrowRight),
            "home" => Ok(Self::Home),
            "end" => Ok(Self::End),
            "pageup" | "page_up" | "pgup" => Ok(Self::PageUp),
            "pagedown" | "page_down" | "pgdn" => Ok(Self::PageDown),
            "-" | "minus" => Ok(Self::Minus),
            "=" | "equals" | "equal" => Ok(Self::Equals),
            "[" | "leftbracket" | "left_bracket" | "openbracket" => Ok(Self::LeftBracket),
            "]" | "rightbracket" | "right_bracket" | "closebracket" => Ok(Self::RightBracket),
            "\\" | "backslash" => Ok(Self::Backslash),
            ";" | "semicolon" => Ok(Self::Semicolon),
            "'" | "quote" => Ok(Self::Quote),
            "," | "comma" => Ok(Self::Comma),
            "." | "period" => Ok(Self::Period),
            "/" | "slash" => Ok(Self::Slash),
            "`" | "backtick" | "grave" => Ok(Self::Backtick),
            _ => Err(LightsError::InvalidInput(format!("unknown key code `{s}`"))),
        }
    }
}

/// Modifier key state associated with a [`KeyChord`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(default)]
pub struct KeyModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub command: bool,
}

impl KeyModifiers {
    /// No modifier keys pressed.
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        command: false,
    };

    /// Shift modifier only.
    pub const SHIFT: Self = Self {
        shift: true,
        ..Self::NONE
    };

    /// Control modifier only.
    pub const CTRL: Self = Self {
        ctrl: true,
        ..Self::NONE
    };

    /// Alt / Option modifier only.
    pub const ALT: Self = Self {
        alt: true,
        ..Self::NONE
    };

    /// Command / Super modifier only (macOS Cmd).
    pub const COMMAND: Self = Self {
        command: true,
        ..Self::NONE
    };

    /// Returns `true` if no modifier flags are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.shift && !self.ctrl && !self.alt && !self.command
    }
}

/// Bindable combination of a [`KeyCode`] and [`KeyModifiers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct KeyChord {
    pub key: KeyCode,
    #[serde(default)]
    pub modifiers: KeyModifiers,
}

impl KeyChord {
    /// Creates an unmodified chord for `key`.
    #[must_use]
    pub const fn new(key: KeyCode) -> Self {
        Self {
            key,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// Creates a chord combining `key` with explicit `modifiers`.
    #[must_use]
    pub const fn with_modifiers(key: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { key, modifiers }
    }
}

impl From<KeyCode> for KeyChord {
    fn from(key: KeyCode) -> Self {
        Self::new(key)
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.alt {
            f.write_str("Alt+")?;
        }
        if self.modifiers.shift {
            f.write_str("Shift+")?;
        }
        if self.modifiers.command {
            f.write_str("Cmd+")?;
        }
        write!(f, "{}", self.key)
    }
}

impl FromStr for KeyChord {
    type Err = LightsError;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(LightsError::InvalidInput(
                "key chord cannot be empty".to_owned(),
            ));
        }

        let mut parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        let key_part = parts
            .pop()
            .ok_or_else(|| LightsError::InvalidInput("missing key in chord".to_owned()))?;
        let key = KeyCode::from_str(key_part)?;

        let mut modifiers = KeyModifiers::NONE;
        for token in parts {
            match token.to_ascii_lowercase().as_str() {
                "shift" => modifiers.shift = true,
                "ctrl" | "control" => modifiers.ctrl = true,
                "alt" | "opt" | "option" => modifiers.alt = true,
                "cmd" | "command" | "super" | "meta" => modifiers.command = true,
                other => {
                    return Err(LightsError::InvalidInput(format!(
                        "unknown key modifier `{other}`"
                    )));
                }
            }
        }

        Ok(Self { key, modifiers })
    }
}

/// Keyboard edge transition kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyEventKind {
    Down,
    Up,
}

/// Normalized keyboard event delivered by a UI window or test harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    pub chord: KeyChord,
    pub kind: KeyEventKind,
    /// `true` for OS/UI auto-repeat key-down events while a key remains held.
    pub repeat: bool,
}

impl KeyEvent {
    /// Creates an initial non-repeat key-down event for an unmodified `key`.
    #[must_use]
    pub const fn down(key: KeyCode) -> Self {
        Self {
            chord: KeyChord::new(key),
            kind: KeyEventKind::Down,
            repeat: false,
        }
    }

    /// Creates a key-up event for an unmodified `key`.
    #[must_use]
    pub const fn up(key: KeyCode) -> Self {
        Self {
            chord: KeyChord::new(key),
            kind: KeyEventKind::Up,
            repeat: false,
        }
    }

    /// Creates an initial non-repeat key-down event for `chord`.
    #[must_use]
    pub const fn down_chord(chord: KeyChord) -> Self {
        Self {
            chord,
            kind: KeyEventKind::Down,
            repeat: false,
        }
    }

    /// Creates an OS auto-repeat key-down event for `chord`.
    #[must_use]
    pub const fn repeat_chord(chord: KeyChord) -> Self {
        Self {
            chord,
            kind: KeyEventKind::Down,
            repeat: true,
        }
    }

    /// Creates a key-up event for `chord`.
    #[must_use]
    pub const fn up_chord(chord: KeyChord) -> Self {
        Self {
            chord,
            kind: KeyEventKind::Up,
            repeat: false,
        }
    }
}

/// Behavior bound to a [`KeyChord`] in [`KeyMap`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum KeyBinding {
    /// Dispatches `action` on key-down (suppressing auto-repeat unless `allow_repeat` is true).
    Trigger {
        action: Action,
        #[serde(default)]
        allow_repeat: bool,
    },
    /// Hold-to-trigger pair: dispatches `press` on initial key-down and `release` on key-up.
    Momentary { press: Action, release: Action },
    /// Hold-to-trigger override slot (`active: true` on key-down, `active: false` on key-up).
    MomentaryOverride { id: String },
    /// Hold-to-blackout (`SetBlackout(true)` on key-down, `SetBlackout(false)` on key-up).
    MomentaryBlackout,
}

impl KeyBinding {
    /// Creates a one-shot key-down trigger binding.
    #[must_use]
    pub const fn trigger(action: Action) -> Self {
        Self::Trigger {
            action,
            allow_repeat: false,
        }
    }

    /// Creates a key-down trigger binding that also fires on OS key-repeat events.
    #[must_use]
    pub const fn trigger_repeatable(action: Action) -> Self {
        Self::Trigger {
            action,
            allow_repeat: true,
        }
    }

    /// Creates a generic press/release momentary binding.
    #[must_use]
    pub const fn momentary(press: Action, release: Action) -> Self {
        Self::Momentary { press, release }
    }

    /// Creates a hold-to-trigger momentary override binding.
    #[must_use]
    pub fn momentary_override(id: impl Into<String>) -> Self {
        Self::MomentaryOverride { id: id.into() }
    }

    /// Creates a hold-to-blackout binding.
    #[must_use]
    pub const fn momentary_blackout() -> Self {
        Self::MomentaryBlackout
    }

    fn resolve_press_release(&self) -> (Action, Option<Action>, bool) {
        match self {
            Self::Trigger {
                action,
                allow_repeat,
            } => (action.clone(), None, *allow_repeat),
            Self::Momentary { press, release } => (press.clone(), Some(release.clone()), false),
            Self::MomentaryOverride { id } => (
                Action::MomentaryOverride {
                    id: id.clone(),
                    active: true,
                },
                Some(Action::MomentaryOverride {
                    id: id.clone(),
                    active: false,
                }),
                false,
            ),
            Self::MomentaryBlackout => (
                Action::SetBlackout(true),
                Some(Action::SetBlackout(false)),
                false,
            ),
        }
    }
}

/// Serializable key binding entry pairing a [`KeyChord`] with a [`KeyBinding`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyBindingEntry {
    pub chord: KeyChord,
    pub binding: KeyBinding,
}

#[derive(Debug, Clone)]
struct HeldKeyEntry {
    release_action: Option<Action>,
}

/// Stateful keyboard-to-[`Action`] mapper tracking held keys so momentary overrides
/// never double-trigger on OS key-repeat and always release cleanly even if modifiers
/// are released before the primary key.
#[derive(Debug, Clone, Default)]
pub struct KeyMap {
    bindings: BTreeMap<KeyChord, KeyBinding>,
    /// Keyed by physical `KeyCode` so releasing modifiers before the main key still releases
    /// the momentary action that was activated on key-down.
    held_keys: BTreeMap<KeyCode, HeldKeyEntry>,
}

impl KeyMap {
    /// Creates an empty [`KeyMap`] with no pre-configured bindings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a [`KeyMap`] from an iterator of [`KeyBindingEntry`] items.
    #[must_use]
    pub fn from_entries(entries: impl IntoIterator<Item = KeyBindingEntry>) -> Self {
        let mut map = Self::new();
        for entry in entries {
            map.bind(entry.chord, entry.binding);
        }
        map
    }

    /// Binds `chord` to `binding`, returning any previous binding for that chord.
    pub fn bind(&mut self, chord: impl Into<KeyChord>, binding: KeyBinding) -> Option<KeyBinding> {
        self.bindings.insert(chord.into(), binding)
    }

    /// Unbinds `chord`, returning its previous binding if present.
    pub fn unbind(&mut self, chord: &KeyChord) -> Option<KeyBinding> {
        self.bindings.remove(chord)
    }

    /// Returns the binding associated with `chord`, if any.
    #[must_use]
    pub fn get(&self, chord: &KeyChord) -> Option<&KeyBinding> {
        self.bindings.get(chord)
    }

    /// Returns all configured bindings in deterministic chord order.
    #[must_use]
    pub fn entries(&self) -> Vec<KeyBindingEntry> {
        self.bindings
            .iter()
            .map(|(chord, binding)| KeyBindingEntry {
                chord: *chord,
                binding: binding.clone(),
            })
            .collect()
    }

    /// Returns the number of configured key bindings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    /// Returns `true` if no bindings are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Returns the number of keys currently tracked as held down.
    #[must_use]
    pub fn held_count(&self) -> usize {
        self.held_keys.len()
    }

    /// Processes a [`KeyEvent`] and returns zero or more [`Action`]s to dispatch.
    ///
    /// - Initial `Down` fires the bound action (and records any momentary release action).
    /// - Repeated `Down` (`event.repeat == true` or key already held) is ignored unless
    ///   the binding is a `Trigger` with `allow_repeat = true`.
    /// - `Up` emits the paired release action if that physical key was held by a momentary binding.
    pub fn process_event(&mut self, event: KeyEvent) -> Vec<Action> {
        match event.kind {
            KeyEventKind::Down => {
                let already_held = self.held_keys.contains_key(&event.chord.key);
                let Some(binding) = self.bindings.get(&event.chord) else {
                    return Vec::new();
                };
                let (press_action, release_action, allow_repeat) = binding.resolve_press_release();

                if event.repeat || already_held {
                    if allow_repeat && release_action.is_none() {
                        return vec![press_action];
                    }
                    return Vec::new();
                }

                self.held_keys
                    .insert(event.chord.key, HeldKeyEntry { release_action });
                vec![press_action]
            }
            KeyEventKind::Up => {
                let Some(held) = self.held_keys.remove(&event.chord.key) else {
                    return Vec::new();
                };
                held.release_action.into_iter().collect()
            }
        }
    }

    /// Releases all currently held keys (e.g. on window focus loss or shutdown) and returns
    /// their pending momentary release actions.
    pub fn release_all_held(&mut self) -> Vec<Action> {
        let held = std::mem::take(&mut self.held_keys);
        held.into_values()
            .filter_map(|entry| entry.release_action)
            .collect()
    }

    /// Clears all bindings and releases any held momentary keys (returning their release actions).
    pub fn clear(&mut self) -> Vec<Action> {
        self.bindings.clear();
        self.release_all_held()
    }
}

impl PartialEq for KeyMap {
    fn eq(&self, other: &Self) -> bool {
        self.bindings == other.bindings
    }
}

impl Serialize for KeyMap {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct KeyMapRepr {
            bindings: Vec<KeyBindingEntry>,
        }
        KeyMapRepr {
            bindings: self.entries(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for KeyMap {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct KeyMapRepr {
            #[serde(default)]
            bindings: Vec<KeyBindingEntry>,
        }
        let repr = KeyMapRepr::deserialize(deserializer)?;
        Ok(Self::from_entries(repr.bindings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_chord_display_and_parse_roundtrip() {
        let chord = KeyChord::with_modifiers(
            KeyCode::Space,
            KeyModifiers {
                shift: true,
                ctrl: true,
                alt: false,
                command: false,
            },
        );
        let text = chord.to_string();
        assert_eq!(text, "Ctrl+Shift+Space");
        let parsed: KeyChord = text.parse().expect("parse chord");
        assert_eq!(parsed, chord);

        let cmd_chord: KeyChord = "cmd+1".parse().expect("parse cmd+1");
        assert_eq!(cmd_chord.key, KeyCode::Num1);
        assert!(cmd_chord.modifiers.command);
    }

    #[test]
    fn keymap_suppresses_repeat_for_momentary_and_releases_when_modifiers_drop_early() {
        let mut map = KeyMap::new();
        let shift_space = KeyChord::with_modifiers(KeyCode::Space, KeyModifiers::SHIFT);
        map.bind(shift_space, KeyBinding::momentary_override("strobe"));

        // Initial key-down activates override once.
        let down = map.process_event(KeyEvent::down_chord(shift_space));
        assert_eq!(
            down,
            vec![Action::MomentaryOverride {
                id: "strobe".to_owned(),
                active: true
            }]
        );
        assert_eq!(map.held_count(), 1);

        // OS key-repeat while held must NOT emit duplicate activations.
        assert!(map.process_event(KeyEvent::repeat_chord(shift_space)).is_empty());
        assert!(map.process_event(KeyEvent::down_chord(shift_space)).is_empty());

        // User releases Shift before releasing Space -> KeyUp arrives with Shift=false.
        // KeyMap still cleanly releases the momentary override!
        let up = map.process_event(KeyEvent::up(KeyCode::Space));
        assert_eq!(
            up,
            vec![Action::MomentaryOverride {
                id: "strobe".to_owned(),
                active: false
            }]
        );
        assert_eq!(map.held_count(), 0);
    }

    #[test]
    fn keymap_supports_repeatable_triggers_and_focus_loss_release() {
        let mut map = KeyMap::new();
        map.bind(
            KeyCode::ArrowUp,
            KeyBinding::trigger_repeatable(Action::AdjustMasterBrightness(0.05)),
        );
        map.bind(KeyCode::B, KeyBinding::momentary_blackout());

        assert_eq!(
            map.process_event(KeyEvent::down(KeyCode::ArrowUp)),
            vec![Action::AdjustMasterBrightness(0.05)]
        );
        assert_eq!(
            map.process_event(KeyEvent::repeat_chord(KeyChord::new(KeyCode::ArrowUp))),
            vec![Action::AdjustMasterBrightness(0.05)]
        );
        assert!(map.process_event(KeyEvent::up(KeyCode::ArrowUp)).is_empty());

        // Hold blackout and simulate focus loss.
        assert_eq!(
            map.process_event(KeyEvent::down(KeyCode::B)),
            vec![Action::SetBlackout(true)]
        );
        let released = map.release_all_held();
        assert_eq!(released, vec![Action::SetBlackout(false)]);
        assert_eq!(map.held_count(), 0);
    }

    #[test]
    fn keymap_toml_roundtrip() {
        let mut map = KeyMap::new();
        map.bind(
            KeyCode::Num1,
            KeyBinding::trigger(Action::ActivateScene("verse".to_owned())),
        );
        map.bind(KeyCode::Space, KeyBinding::momentary_override("strobe"));
        map.bind(
            KeyChord::with_modifiers(KeyCode::T, KeyModifiers::SHIFT),
            KeyBinding::trigger(Action::TapTempo),
        );

        let encoded = toml::to_string(&map).expect("serialize keymap");
        let decoded: KeyMap = toml::from_str(&encoded).expect("deserialize keymap");
        assert_eq!(decoded, map);
    }
}
