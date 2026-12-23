//! Physical keys to RDP scancodes.
//!
//! The table matches the IronRDP viewer's keymap (MIT OR Apache-2.0). RDP wants
//! PC/AT set-1 scancodes. Winit's native scancodes are not that on Linux, so the
//! mapping is by key code. Pause is omitted: the protocol wants four events for it.

use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use winit::event::ElementState;
use winit::keyboard::{KeyCode, PhysicalKey};

pub use ironrdp::input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};

#[derive(Clone, Copy, Debug, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    ShowBar,
    CtrlAltDel,
    RefreshDisplay,
    NewWindow,
    NextMonitor,
}

pub fn is_modifier(key_code: KeyCode) -> bool {
    matches!(
        key_code,
        KeyCode::ShiftLeft
            | KeyCode::ShiftRight
            | KeyCode::ControlLeft
            | KeyCode::ControlRight
            | KeyCode::AltLeft
            | KeyCode::AltRight
            | KeyCode::SuperLeft
            | KeyCode::SuperRight
    )
}

pub fn chord(key: KeyCode, pressed: bool, mods: Mods) -> Option<Chord> {
    if !pressed || !mods.ctrl || !mods.alt {
        return None;
    }
    match key {
        KeyCode::Home => Some(Chord::ShowBar),
        KeyCode::End => Some(Chord::CtrlAltDel),
        KeyCode::KeyR => Some(Chord::RefreshDisplay),
        KeyCode::KeyN => Some(Chord::NewWindow),
        KeyCode::KeyM => Some(Chord::NextMonitor),
        _ => None,
    }
}

pub fn key_code(key: PhysicalKey) -> Option<KeyCode> {
    match key {
        PhysicalKey::Code(code) => Some(code),
        PhysicalKey::Unidentified(_) => None,
    }
}

/// `(scancode, synthesize a press before the release)`.
pub fn map_key_code(key_code: KeyCode) -> Option<(Scancode, bool)> {
    Some((map_standard_key_code(key_code)?, false))
}

const fn map_standard_key_code(key_code: KeyCode) -> Option<Scancode> {
    let scancode = match key_code {
        KeyCode::Escape => (false, 0x01),
        KeyCode::Digit1 => (false, 0x02),
        KeyCode::Digit2 => (false, 0x03),
        KeyCode::Digit3 => (false, 0x04),
        KeyCode::Digit4 => (false, 0x05),
        KeyCode::Digit5 => (false, 0x06),
        KeyCode::Digit6 => (false, 0x07),
        KeyCode::Digit7 => (false, 0x08),
        KeyCode::Digit8 => (false, 0x09),
        KeyCode::Digit9 => (false, 0x0A),
        KeyCode::Digit0 => (false, 0x0B),
        KeyCode::Minus => (false, 0x0C),
        KeyCode::Equal => (false, 0x0D),
        KeyCode::Backspace => (false, 0x0E),
        KeyCode::Tab => (false, 0x0F),
        KeyCode::KeyQ => (false, 0x10),
        KeyCode::KeyW => (false, 0x11),
        KeyCode::KeyE => (false, 0x12),
        KeyCode::KeyR => (false, 0x13),
        KeyCode::KeyT => (false, 0x14),
        KeyCode::KeyY => (false, 0x15),
        KeyCode::KeyU => (false, 0x16),
        KeyCode::KeyI => (false, 0x17),
        KeyCode::KeyO => (false, 0x18),
        KeyCode::KeyP => (false, 0x19),
        KeyCode::BracketLeft => (false, 0x1A),
        KeyCode::BracketRight => (false, 0x1B),
        KeyCode::Enter => (false, 0x1C),
        KeyCode::KeyA => (false, 0x1E),
        KeyCode::KeyS => (false, 0x1F),
        KeyCode::KeyD => (false, 0x20),
        KeyCode::KeyF => (false, 0x21),
        KeyCode::KeyG => (false, 0x22),
        KeyCode::KeyH => (false, 0x23),
        KeyCode::KeyJ => (false, 0x24),
        KeyCode::KeyK => (false, 0x25),
        KeyCode::KeyL => (false, 0x26),
        KeyCode::Semicolon => (false, 0x27),
        KeyCode::Quote => (false, 0x28),
        KeyCode::Backquote => (false, 0x29),
        KeyCode::Backslash => (false, 0x2B),
        KeyCode::KeyZ => (false, 0x2C),
        KeyCode::KeyX => (false, 0x2D),
        KeyCode::KeyC => (false, 0x2E),
        KeyCode::KeyV => (false, 0x2F),
        KeyCode::KeyB => (false, 0x30),
        KeyCode::KeyN => (false, 0x31),
        KeyCode::KeyM => (false, 0x32),
        KeyCode::Comma => (false, 0x33),
        KeyCode::Period => (false, 0x34),
        KeyCode::Slash => (false, 0x35),
        KeyCode::NumpadMultiply => (false, 0x37),
        KeyCode::Space => (false, 0x39),
        KeyCode::CapsLock => (false, 0x3A),
        KeyCode::F1 => (false, 0x3B),
        KeyCode::F2 => (false, 0x3C),
        KeyCode::F3 => (false, 0x3D),
        KeyCode::F4 => (false, 0x3E),
        KeyCode::F5 => (false, 0x3F),
        KeyCode::F6 => (false, 0x40),
        KeyCode::F7 => (false, 0x41),
        KeyCode::F8 => (false, 0x42),
        KeyCode::F9 => (false, 0x43),
        KeyCode::F10 => (false, 0x44),
        KeyCode::NumLock => (false, 0x45),
        KeyCode::ScrollLock => (false, 0x46),
        KeyCode::Numpad7 => (false, 0x47),
        KeyCode::Numpad8 => (false, 0x48),
        KeyCode::Numpad9 => (false, 0x49),
        KeyCode::NumpadSubtract => (false, 0x4A),
        KeyCode::Numpad4 => (false, 0x4B),
        KeyCode::Numpad5 => (false, 0x4C),
        KeyCode::Numpad6 => (false, 0x4D),
        KeyCode::NumpadAdd => (false, 0x4E),
        KeyCode::Numpad1 => (false, 0x4F),
        KeyCode::Numpad2 => (false, 0x50),
        KeyCode::Numpad3 => (false, 0x51),
        KeyCode::Numpad0 => (false, 0x52),
        KeyCode::NumpadDecimal => (false, 0x53),
        KeyCode::IntlBackslash => (false, 0x56),
        KeyCode::F11 => (false, 0x57),
        KeyCode::F12 => (false, 0x58),
        KeyCode::NumpadEqual => (false, 0x59),
        KeyCode::F13 => (false, 0x64),
        KeyCode::F14 => (false, 0x65),
        KeyCode::F15 => (false, 0x66),
        KeyCode::F16 => (false, 0x67),
        KeyCode::F17 => (false, 0x68),
        KeyCode::F18 => (false, 0x69),
        KeyCode::F19 => (false, 0x6A),
        KeyCode::F20 => (false, 0x6B),
        KeyCode::F21 => (false, 0x6C),
        KeyCode::F22 => (false, 0x6D),
        KeyCode::F23 => (false, 0x6E),
        KeyCode::KanaMode => (false, 0x70),
        KeyCode::Lang2 => (false, 0x71),
        KeyCode::Lang1 => (false, 0x72),
        KeyCode::IntlRo => (false, 0x73),
        KeyCode::F24 => (false, 0x76),
        KeyCode::Lang4 => (false, 0x77),
        KeyCode::Lang3 => (false, 0x78),
        KeyCode::Convert => (false, 0x79),
        KeyCode::NonConvert => (false, 0x7B),
        KeyCode::IntlYen => (false, 0x7D),
        KeyCode::NumpadComma => (false, 0x7E),
        KeyCode::Undo => (true, 0x08),
        KeyCode::Paste => (true, 0x0A),
        KeyCode::MediaTrackPrevious => (true, 0x10),
        KeyCode::MediaTrackNext => (true, 0x19),
        KeyCode::NumpadEnter => (true, 0x1C),
        KeyCode::Cut => (true, 0x17),
        KeyCode::Copy => (true, 0x18),
        KeyCode::AudioVolumeMute => (true, 0x20),
        KeyCode::LaunchApp2 => (true, 0x21),
        KeyCode::MediaPlayPause => (true, 0x22),
        KeyCode::MediaStop => (true, 0x24),
        KeyCode::Eject => (true, 0x2C),
        KeyCode::AudioVolumeDown => (true, 0x2E),
        KeyCode::AudioVolumeUp => (true, 0x30),
        KeyCode::BrowserHome => (true, 0x32),
        KeyCode::NumpadDivide => (true, 0x35),
        KeyCode::Help => (true, 0x3B),
        KeyCode::Home => (true, 0x47),
        KeyCode::ArrowUp => (true, 0x48),
        KeyCode::PageUp => (true, 0x49),
        KeyCode::ArrowLeft => (true, 0x4B),
        KeyCode::ArrowRight => (true, 0x4D),
        KeyCode::End => (true, 0x4F),
        KeyCode::ArrowDown => (true, 0x50),
        KeyCode::PageDown => (true, 0x51),
        KeyCode::Insert => (true, 0x52),
        KeyCode::Delete => (true, 0x53),
        KeyCode::ContextMenu => (true, 0x5D),
        KeyCode::Power => (true, 0x5E),
        KeyCode::Sleep => (true, 0x5F),
        KeyCode::WakeUp => (true, 0x63),
        KeyCode::BrowserSearch => (true, 0x65),
        KeyCode::BrowserFavorites => (true, 0x66),
        KeyCode::BrowserRefresh => (true, 0x67),
        KeyCode::BrowserStop => (true, 0x68),
        KeyCode::BrowserForward => (true, 0x69),
        KeyCode::BrowserBack => (true, 0x6A),
        KeyCode::LaunchApp1 => (true, 0x6B),
        KeyCode::LaunchMail => (true, 0x6C),
        KeyCode::MediaSelect => (true, 0x6D),
        KeyCode::PrintScreen => (true, 0x37),
        _ => return None,
    };
    Some(Scancode::from_u8(scancode.0, scancode.1))
}

pub fn key_operations(code: KeyCode, state: ElementState) -> Option<smallvec::SmallVec<[Operation; 2]>> {
    if is_modifier(code) {
        return None;
    }
    let (scancode, release_only) = map_key_code(code)?;
    Some(match state {
        ElementState::Pressed => smallvec::smallvec![Operation::KeyPressed(scancode)],
        ElementState::Released if release_only => {
            smallvec::smallvec![Operation::KeyPressed(scancode), Operation::KeyReleased(scancode)]
        }
        ElementState::Released => smallvec::smallvec![Operation::KeyReleased(scancode)],
    })
}

pub fn modifier_operations(mods: Mods) -> [Operation; 4] {
    const SHIFT_LEFT: Scancode = Scancode::from_u8(false, 0x2A);
    const CONTROL_LEFT: Scancode = Scancode::from_u8(false, 0x1D);
    const ALT_LEFT: Scancode = Scancode::from_u8(false, 0x38);
    const LOGO_LEFT: Scancode = Scancode::from_u8(true, 0x5B);
    let op = |pressed: bool, scancode: Scancode| {
        if pressed {
            Operation::KeyPressed(scancode)
        } else {
            Operation::KeyReleased(scancode)
        }
    };
    [
        op(mods.shift, SHIFT_LEFT),
        op(mods.ctrl, CONTROL_LEFT),
        op(mods.alt, ALT_LEFT),
        op(mods.logo, LOGO_LEFT),
    ]
}

/// Lock-key state of this computer's keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockKeys {
    pub scroll: bool,
    pub num: bool,
    pub caps: bool,
}

/// Reads the lock lamps. `None` when the system exposes none, so the remote state is left alone.
pub fn host_lock_keys() -> Option<LockKeys> {
    lock_keys_from(std::path::Path::new("/sys/class/leds"))
}

fn lock_keys_from(leds: &std::path::Path) -> Option<LockKeys> {
    let mut locks = LockKeys::default();
    let mut found = false;
    for entry in std::fs::read_dir(leds).ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let lamp = if name.ends_with("::capslock") {
            &mut locks.caps
        } else if name.ends_with("::numlock") {
            &mut locks.num
        } else if name.ends_with("::scrolllock") {
            &mut locks.scroll
        } else {
            continue;
        };
        if let Ok(value) = std::fs::read_to_string(entry.path().join("brightness")) {
            found = true;
            // Any keyboard with the lamp lit counts.
            *lamp |= value.trim() != "0";
        }
    }
    found.then_some(locks)
}

/// Events that put a remote keyboard into a known state: tracked keys up, every modifier up
/// (including ones we lost track of), lock keys matched, then the modifiers held right now.
pub fn keyboard_reset(
    database: &mut Database,
    locks: Option<LockKeys>,
    held: Mods,
) -> smallvec::SmallVec<[FastPathInputEvent; 2]> {
    // (extended, scancode) for both Shift, Ctrl, Alt and Windows keys.
    const MODIFIERS: [(bool, u8); 8] = [
        (false, 0x2A),
        (false, 0x36),
        (false, 0x1D),
        (true, 0x1D),
        (false, 0x38),
        (true, 0x38),
        (true, 0x5B),
        (true, 0x5C),
    ];
    let mut events = database.release_all();
    for (extended, code) in MODIFIERS {
        let mut flags = KeyboardFlags::RELEASE;
        if extended {
            flags |= KeyboardFlags::EXTENDED;
        }
        events.push(FastPathInputEvent::KeyboardEvent(flags, code));
    }
    if let Some(locks) = locks {
        events.push(ironrdp::input::synchronize_event(locks.scroll, locks.num, locks.caps, false));
    }
    events.extend(database.apply(modifier_operations(held)));
    events
}

pub fn mouse_button(state: ElementState, button: winit::event::MouseButton) -> Option<Operation> {
    let mouse_button = match button {
        winit::event::MouseButton::Left => MouseButton::Left,
        winit::event::MouseButton::Right => MouseButton::Right,
        winit::event::MouseButton::Middle => MouseButton::Middle,
        winit::event::MouseButton::Back => MouseButton::X1,
        winit::event::MouseButton::Forward => MouseButton::X2,
        winit::event::MouseButton::Other(_) => return None,
    };
    Some(match state {
        ElementState::Pressed => Operation::MouseButtonPressed(mouse_button),
        ElementState::Released => Operation::MouseButtonReleased(mouse_button),
    })
}

#[allow(dead_code)]
pub fn desktop_position(window: (u32, u32), desktop: (u16, u16), x: f64, y: f64) -> MousePosition {
    let scale = |position: f64, span: u32, remote: u16| {
        let scaled = position / f64::from(span.max(1)) * f64::from(remote);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let scaled = scaled.clamp(0.0, f64::from(remote.saturating_sub(1))) as u16;
        scaled
    };
    MousePosition {
        x: scale(x, window.0, desktop.0),
        y: scale(y, window.1, desktop.1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_reset_clears_stuck_keys_and_restores_held_modifiers() {
        let mut database = Database::new();
        database.apply([Operation::KeyPressed(Scancode::from_u8(false, 0x1E))]);
        let held = Mods { shift: true, ..Mods::default() };
        let locks = LockKeys { caps: true, ..LockKeys::default() };

        let events: Vec<_> = keyboard_reset(&mut database, Some(locks), held).into_iter().collect();

        let release = KeyboardFlags::RELEASE;
        let released = |flags, code| {
            events
                .iter()
                .position(|event| matches!(event, FastPathInputEvent::KeyboardEvent(f, c) if *f == flags && *c == code))
        };
        assert!(released(release, 0x1E).is_some(), "tracked key");
        assert!(released(release, 0x1D).is_some(), "left ctrl, even though never tracked");
        assert!(released(release | KeyboardFlags::EXTENDED, 0x1D).is_some(), "right ctrl");
        let sync = events
            .iter()
            .position(|event| matches!(event, FastPathInputEvent::SyncEvent(_)))
            .expect("lock sync");
        let shift_down = released(KeyboardFlags::empty(), 0x2A).expect("held shift pressed again");
        assert!(released(release, 0x2A).expect("shift up") < sync && sync < shift_down);
    }

    #[test]
    fn lock_keys_come_from_any_keyboard_lamp() {
        let root = std::env::temp_dir().join(format!("linuxrdp-leds-{}", std::process::id()));
        for (name, value) in [("input1::capslock", "0"), ("input2::capslock", "1"), ("input1::numlock", "0")] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("brightness"), value).unwrap();
        }
        let locks = lock_keys_from(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(locks, Some(LockKeys { caps: true, num: false, scroll: false }));
    }
}
