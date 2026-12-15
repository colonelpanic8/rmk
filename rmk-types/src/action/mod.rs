//! Keyboard actions and behaviors.
//!
//! This module defines the core action system used in RMK firmware.
//! Actions represent what happens when a key is pressed, from simple key
//! presses to complex behaviors like tap-hold, layer switching, and macros.
//!
//! Key types:
//! - [`Action`] - Single basic operations (key press, layer switch, macro trigger, etc.)
//! - [`KeyAction`] - Composite behaviors stored in the keymap (tap-hold, morse, etc.)
//! - [`EncoderAction`] - Rotary encoder actions
//! - [`TouchAction`] - Touchpad gesture actions
//! - [`LightAction`] - Light control actions
//! - [`KeyboardAction`] - Keyboard control actions (reboot, toggle features, etc.)
//! - [`crate::morse::MorseProfile`] / [`crate::morse::MorseMode`] - Morse/tap-hold timing configuration

mod encoder;
mod key_action;
mod keyboard;
mod light;
mod touch;

pub use encoder::EncoderAction;
pub use key_action::KeyAction;
pub use keyboard::KeyboardAction;
pub use light::LightAction;
use postcard::experimental::max_size::MaxSize;
use serde::{Deserialize, Serialize};
pub use touch::{TouchAction, TouchGesture};

use crate::keycode::{HidKeyCode, KeyCode, SpecialKey};
use crate::modifier::ModifierCombination;
#[cfg(feature = "steno")]
use crate::steno::StenoKey;

/// Packed 16-bit index into the configured Unicode codepoint table.
///
/// Stored as `[u8; 2]` (alignment 1) rather than `u16` (alignment 2) so
/// [`Action`] stays 3 bytes and [`KeyAction`] stays 8 bytes.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnicodeIndex([u8; 2]);

impl core::fmt::Debug for UnicodeIndex {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&self.get(), f)
    }
}

impl UnicodeIndex {
    pub const fn new(index: u16) -> Self {
        Self(index.to_le_bytes())
    }

    pub const fn get(self) -> u16 {
        u16::from_le_bytes(self.0)
    }
}

impl From<u16> for UnicodeIndex {
    fn from(index: u16) -> Self {
        Self::new(index)
    }
}

impl From<UnicodeIndex> for u16 {
    fn from(index: UnicodeIndex) -> Self {
        index.get()
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for UnicodeIndex {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "{}", self.get());
    }
}

impl MaxSize for UnicodeIndex {
    const POSTCARD_MAX_SIZE: usize = u16::POSTCARD_MAX_SIZE;
}

impl Serialize for UnicodeIndex {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.get().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for UnicodeIndex {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        u16::deserialize(deserializer).map(Self::new)
    }
}

/// A single basic action that a keyboard can execute.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, MaxSize)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
#[cfg_attr(feature = "wasm", derive(tsify::Tsify))]
#[cfg_attr(feature = "wasm", tsify(into_wasm_abi, from_wasm_abi))]
pub enum Action {
    /// Default action, no action.
    No,
    /// A normal key stroke, uses for all keycodes defined in `KeyCode` enum, including mouse key, consumer/system control, etc.
    Key(KeyCode),
    /// Modifier Combination, used in tap hold
    Modifier(ModifierCombination),
    /// Key stroke with modifier combination triggered. Modifiers only apply to
    /// HID keyboard keys, so this carries a [`HidKeyCode`] rather than a full [`KeyCode`].
    KeyWithModifier(HidKeyCode, ModifierCombination),
    /// Activate a layer
    LayerOn(u8),
    /// Activate a layer with modifier combination triggered.
    LayerOnWithModifier(u8, ModifierCombination),
    /// Deactivate a layer
    LayerOff(u8),
    /// Toggle a layer
    LayerToggle(u8),
    /// Set default layer
    DefaultLayer(u8),
    /// Activate a layer and deactivate all other layers(except default layer)
    LayerToggleOnly(u8),
    TriLayerLower,
    TriLayerUpper,
    /// Triggers the Macro at the 'index'.
    TriggerMacro(u8),
    /// Oneshot layer, keep the layer active until the next key is triggered.
    OneShotLayer(u8),
    /// Oneshot modifier, keep the modifier active until the next key is triggered.
    OneShotModifier(ModifierCombination),
    /// Oneshot key, keep the key active until the next key is triggered.
    OneShotKey(HidKeyCode),
    /// Actions for controlling lights
    Light(LightAction),
    /// Actions for controlling the keyboard
    KeyboardControl(KeyboardAction),
    /// Special Keys
    Special(SpecialKey),
    /// User Keys
    User(u8),
    /// Set the default layer and persist it to storage; restored on next boot.
    ///
    /// Runtime behavior matches [`Action::DefaultLayer`]; additionally persisted to flash.
    PersistentDefaultLayer(u8),
    /// Type the codepoint at this index of the configured codepoint table,
    /// using the input method named by the active [`crate::unicode::UnicodeMode`].
    Unicode(#[cfg_attr(feature = "wasm", tsify(type = "number"))] UnicodeIndex),
    /// A Plover HID stenography key. Each press/release updates the live chord
    /// bitmap, which is sent to the host on every change; Plover accumulates
    /// the bitmap and decides when a stroke is complete.
    #[cfg(feature = "steno")]
    Steno(StenoKey),
}

const _: () = assert!(core::mem::size_of::<Action>() == 3);
const _: () = assert!(core::mem::size_of::<KeyAction>() == 7);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_and_key_action_sizes() {
        assert_eq!(core::mem::size_of::<Action>(), 3);
        assert_eq!(core::mem::align_of::<Action>(), 1);
        assert_eq!(core::mem::size_of::<KeyAction>(), 7);
        assert_eq!(core::mem::align_of::<KeyAction>(), 1);
    }

    #[test]
    fn unicode_index_roundtrips_with_u16_wire_format() {
        for value in [0u16, 1, 127, 128, 0x1234, u16::MAX] {
            let mut idx_buf = [0u8; 8];
            let mut u16_buf = [0u8; 8];
            let idx_bytes = postcard::to_slice(&UnicodeIndex::new(value), &mut idx_buf).unwrap();
            let u16_bytes = postcard::to_slice(&value, &mut u16_buf).unwrap();
            assert_eq!(idx_bytes, u16_bytes);

            let decoded: UnicodeIndex = postcard::from_bytes(idx_bytes).unwrap();
            assert_eq!(decoded.get(), value);

            let mut action_buf = [0u8; 8];
            let action = Action::Unicode(UnicodeIndex::new(value));
            let action_bytes = postcard::to_slice(&action, &mut action_buf).unwrap();
            let decoded_action: Action = postcard::from_bytes(action_bytes).unwrap();
            assert_eq!(decoded_action, action);
        }
    }
}
