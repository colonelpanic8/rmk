//! ASCII to/from keycode conversion.

use super::hid::HidKeyCode;

/// Defines `from_ascii` and `to_ascii` from one table of the en-US mapping.
macro_rules! ascii_keys {
    ($($ascii:literal => ($key:ident, $shifted:literal)),* $(,)?) => {
        /// Convert an ASCII byte to a keycode and whether Shift is required.
        /// Assumes the en-US keyboard mapping.
        pub fn from_ascii(ascii: u8) -> (HidKeyCode, bool) {
            match ascii {
                $($ascii => (HidKeyCode::$key, $shifted),)*
                _ => (HidKeyCode::No, false),
            }
        }

        /// Convert a keycode and Shift state to an ASCII byte.
        /// Assumes the en-US keyboard mapping.
        pub fn to_ascii(keycode: HidKeyCode, shifted: bool) -> u8 {
            match (keycode, shifted) {
                $((HidKeyCode::$key, $shifted) => $ascii,)*
                // not supported keycodes
                (_, _) => b'X',
            }
        }
    };
}

ascii_keys! {
    b'0' => (Kc0, false),
    b'1' => (Kc1, false),
    b'2' => (Kc2, false),
    b'3' => (Kc3, false),
    b'4' => (Kc4, false),
    b'5' => (Kc5, false),
    b'6' => (Kc6, false),
    b'7' => (Kc7, false),
    b'8' => (Kc8, false),
    b'9' => (Kc9, false),
    b'a' => (A, false),
    b'b' => (B, false),
    b'c' => (C, false),
    b'd' => (D, false),
    b'e' => (E, false),
    b'f' => (F, false),
    b'g' => (G, false),
    b'h' => (H, false),
    b'i' => (I, false),
    b'j' => (J, false),
    b'k' => (K, false),
    b'l' => (L, false),
    b'm' => (M, false),
    b'n' => (N, false),
    b'o' => (O, false),
    b'p' => (P, false),
    b'q' => (Q, false),
    b'r' => (R, false),
    b's' => (S, false),
    b't' => (T, false),
    b'u' => (U, false),
    b'v' => (V, false),
    b'w' => (W, false),
    b'x' => (X, false),
    b'y' => (Y, false),
    b'z' => (Z, false),
    b'A' => (A, true),
    b'B' => (B, true),
    b'C' => (C, true),
    b'D' => (D, true),
    b'E' => (E, true),
    b'F' => (F, true),
    b'G' => (G, true),
    b'H' => (H, true),
    b'I' => (I, true),
    b'J' => (J, true),
    b'K' => (K, true),
    b'L' => (L, true),
    b'M' => (M, true),
    b'N' => (N, true),
    b'O' => (O, true),
    b'P' => (P, true),
    b'Q' => (Q, true),
    b'R' => (R, true),
    b'S' => (S, true),
    b'T' => (T, true),
    b'U' => (U, true),
    b'V' => (V, true),
    b'W' => (W, true),
    b'X' => (X, true),
    b'Y' => (Y, true),
    b'Z' => (Z, true),
    b'!' => (Kc1, true),
    b'@' => (Kc2, true),
    b'#' => (Kc3, true),
    b'$' => (Kc4, true),
    b'%' => (Kc5, true),
    b'^' => (Kc6, true),
    b'&' => (Kc7, true),
    b'*' => (Kc8, true),
    b'(' => (Kc9, true),
    b')' => (Kc0, true),
    b'-' => (Minus, false),
    b'_' => (Minus, true),
    b'=' => (Equal, false),
    b'+' => (Equal, true),
    b'[' => (LeftBracket, false),
    b']' => (RightBracket, false),
    b'{' => (LeftBracket, true),
    b'}' => (RightBracket, true),
    b';' => (Semicolon, false),
    b':' => (Semicolon, true),
    b'\'' => (Quote, false),
    b'"' => (Quote, true),
    b'`' => (Grave, false),
    b'~' => (Grave, true),
    b'\\' => (Backslash, false),
    b'|' => (Backslash, true),
    b',' => (Comma, false),
    b'<' => (Comma, true),
    b'.' => (Dot, false),
    b'>' => (Dot, true),
    b'/' => (Slash, false),
    b'?' => (Slash, true),
    b' ' => (Space, false),
    b'\n' => (Enter, false),
    b'\t' => (Tab, false),
    b'\x08' => (Backspace, false),
    b'\x1B' => (Escape, false),
    b'\x7F' => (Delete, false),
}
