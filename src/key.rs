//! Terminal-independent key events.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// A key, stripped of terminal escape-sequence details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Char(char),
    Enter,
    Esc,
    Tab,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
    Null,
}

/// Modifier keys, as a compact bit set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mods(u8);

impl Mods {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const CTRL: Self = Self(1 << 0);
    pub(crate) const ALT: Self = Self(1 << 1);
    pub(crate) const SHIFT: Self = Self(1 << 2);

    #[must_use]
    pub(crate) const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub(crate) const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn from_crossterm(modifiers: KeyModifiers) -> Self {
        let mut mods = Self::NONE;
        if modifiers.contains(KeyModifiers::CONTROL) {
            mods = mods.with(Self::CTRL);
        }
        if modifiers.contains(KeyModifiers::ALT) {
            mods = mods.with(Self::ALT);
        }
        if modifiers.contains(KeyModifiers::SHIFT) {
            mods = mods.with(Self::SHIFT);
        }
        mods
    }
}

/// One key press with its modifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyPress {
    pub(crate) key: Key,
    pub(crate) mods: Mods,
}

impl KeyPress {
    pub(crate) const fn new(key: Key, mods: Mods) -> Self {
        Self { key, mods }
    }

    pub(crate) const fn ctrl(key: Key) -> Self {
        Self::new(key, Mods::CTRL)
    }

    /// Converts a crossterm event, dropping key releases.
    pub(crate) fn from_crossterm(event: KeyEvent) -> Option<Self> {
        if event.kind == KeyEventKind::Release {
            return None;
        }
        let mut mods = Mods::from_crossterm(event.modifiers);
        let key = match event.code {
            KeyCode::Char(c) => {
                // The character itself already encodes the shift state.
                Key::Char(c)
            }
            KeyCode::Enter => Key::Enter,
            KeyCode::Esc => Key::Esc,
            KeyCode::Tab => Key::Tab,
            KeyCode::BackTab => {
                mods = mods.with(Mods::SHIFT);
                Key::Tab
            }
            KeyCode::Backspace => Key::Backspace,
            KeyCode::Delete => Key::Delete,
            KeyCode::Insert => Key::Insert,
            KeyCode::Home => Key::Home,
            KeyCode::End => Key::End,
            KeyCode::PageUp => Key::PageUp,
            KeyCode::PageDown => Key::PageDown,
            KeyCode::Up => Key::Up,
            KeyCode::Down => Key::Down,
            KeyCode::Left => Key::Left,
            KeyCode::Right => Key::Right,
            KeyCode::F(n) => Key::F(n),
            KeyCode::Null => Key::Null,
            KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => return None,
        };
        if matches!(key, Key::Char(_)) {
            // Keep the char as-is; shift is implicit in uppercase/symbols.
            mods = Mods(mods.0 & !Mods::SHIFT.0);
        }
        Some(Self { key, mods })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_shift_char_keeps_ctrl_only() {
        let event = KeyEvent::new(
            KeyCode::Char('S'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        let press = KeyPress::from_crossterm(event);
        assert_eq!(
            press,
            Some(KeyPress {
                key: Key::Char('S'),
                mods: Mods::CTRL,
            })
        );
    }
}
