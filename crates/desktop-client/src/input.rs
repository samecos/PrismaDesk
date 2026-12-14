//! Local mouse / keyboard events -> `InputEvent` for the remote machine.
//!
//! Keys are sent as Windows virtual-key code plus PS/2 set-1 scancode, which is what
//! `prismadesk-host` injects with `SendInput`; the macOS host maps the same pair to macOS key
//! codes. Text produced by an input method goes through `UnicodeText` instead of key presses.

use egui::{Event, ImeEvent, Key, PointerButton, Pos2, Rect};
use prismadesk_proto::{InputEvent, MouseButton};

/// A key in the form the host injects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinKey {
    pub vk: u16,
    pub scancode: u16,
    pub extended: bool,
}

/// Remembers the last pointer position so wheel events can be tied to the image area.
#[derive(Debug, Default)]
pub struct PointerTracker {
    last_pos: Option<Pos2>,
}

impl PointerTracker {
    pub fn last_position(&self) -> Option<Pos2> {
        self.last_pos
    }
}

/// Maps an egui key to `(virtual-key, PS/2 scancode, extended)`.
pub fn win32_key(key: Key) -> Option<WinKey> {
    use Key::*;
    let (vk, scancode, extended) = match key {
        A => (0x41, 0x1E, false),
        B => (0x42, 0x30, false),
        C => (0x43, 0x2E, false),
        D => (0x44, 0x20, false),
        E => (0x45, 0x12, false),
        F => (0x46, 0x21, false),
        G => (0x47, 0x22, false),
        H => (0x48, 0x23, false),
        I => (0x49, 0x17, false),
        J => (0x4A, 0x24, false),
        K => (0x4B, 0x25, false),
        L => (0x4C, 0x26, false),
        M => (0x4D, 0x32, false),
        N => (0x4E, 0x31, false),
        O => (0x4F, 0x18, false),
        P => (0x50, 0x19, false),
        Q => (0x51, 0x10, false),
        R => (0x52, 0x13, false),
        S => (0x53, 0x1F, false),
        T => (0x54, 0x14, false),
        U => (0x55, 0x16, false),
        V => (0x56, 0x2F, false),
        W => (0x57, 0x11, false),
        X => (0x58, 0x2D, false),
        Y => (0x59, 0x15, false),
        Z => (0x5A, 0x2C, false),
        Num0 => (0x30, 0x0B, false),
        Num1 => (0x31, 0x02, false),
        Num2 => (0x32, 0x03, false),
        Num3 => (0x33, 0x04, false),
        Num4 => (0x34, 0x05, false),
        Num5 => (0x35, 0x06, false),
        Num6 => (0x36, 0x07, false),
        Num7 => (0x37, 0x08, false),
        Num8 => (0x38, 0x09, false),
        Num9 => (0x39, 0x0A, false),
        F1 => (0x70, 0x3B, false),
        F2 => (0x71, 0x3C, false),
        F3 => (0x72, 0x3D, false),
        F4 => (0x73, 0x3E, false),
        F5 => (0x74, 0x3F, false),
        F6 => (0x75, 0x40, false),
        F7 => (0x76, 0x41, false),
        F8 => (0x77, 0x42, false),
        F9 => (0x78, 0x43, false),
        F10 => (0x79, 0x44, false),
        F11 => (0x7A, 0x57, false),
        F12 => (0x7B, 0x58, false),
        Escape => (0x1B, 0x01, false),
        Tab => (0x09, 0x0F, false),
        Backspace => (0x08, 0x0E, false),
        Enter => (0x0D, 0x1C, false),
        Space => (0x20, 0x39, false),
        Insert => (0x2D, 0x52, true),
        Delete => (0x2E, 0x53, true),
        Home => (0x24, 0x47, true),
        End => (0x23, 0x4F, true),
        PageUp => (0x21, 0x49, true),
        PageDown => (0x22, 0x51, true),
        ArrowUp => (0x26, 0x48, true),
        ArrowDown => (0x28, 0x50, true),
        ArrowLeft => (0x25, 0x4B, true),
        ArrowRight => (0x27, 0x4D, true),
        Minus => (0xBD, 0x0C, false),
        Equals => (0xBB, 0x0D, false),
        OpenBracket => (0xDB, 0x1A, false),
        CloseBracket => (0xDD, 0x1B, false),
        Backslash => (0xDC, 0x2B, false),
        Semicolon => (0xBA, 0x27, false),
        Quote => (0xDE, 0x28, false),
        Backtick => (0xC0, 0x29, false),
        Comma => (0xBC, 0x33, false),
        Period => (0xBE, 0x34, false),
        Slash => (0xBF, 0x35, false),
        // Shifted characters share the physical key of their unshifted form.
        Colon => (0xBA, 0x27, false),
        Pipe => (0xDC, 0x2B, false),
        Questionmark => (0xBF, 0x35, false),
        Exclamationmark => (0x31, 0x02, false),
        Plus => (0xBB, 0x0D, false),
        OpenCurlyBracket => (0xDB, 0x1A, false),
        CloseCurlyBracket => (0xDD, 0x1B, false),
        ShiftLeft => (0xA0, 0x2A, false),
        ShiftRight => (0xA1, 0x36, false),
        ControlLeft => (0xA2, 0x1D, false),
        ControlRight => (0xA3, 0x1D, true),
        AltLeft => (0xA4, 0x38, false),
        AltRight => (0xA5, 0x38, true),
        SuperLeft => (0x5B, 0x5B, true),
        SuperRight => (0x5C, 0x5C, true),
        CapsLock => (0x14, 0x3A, false),
        NumLock => (0x90, 0x45, true),
        ScrollLock => (0x91, 0x46, false),
        PrintScreen => (0x2C, 0x37, true),
        Menu => (0x5D, 0x5D, true),
        _ => return None,
    };
    Some(WinKey { vk, scancode, extended })
}

fn mouse_button(button: PointerButton) -> MouseButton {
    match button {
        PointerButton::Primary => MouseButton::Left,
        PointerButton::Secondary => MouseButton::Right,
        PointerButton::Middle => MouseButton::Middle,
        PointerButton::Extra1 => MouseButton::Back,
        PointerButton::Extra2 => MouseButton::Forward,
    }
}

fn normalized(rect: Rect, pos: Pos2) -> (f32, f32) {
    let size = rect.size();
    let x = if size.x > 0.0 { (pos.x - rect.min.x) / size.x } else { 0.0 };
    let y = if size.y > 0.0 { (pos.y - rect.min.y) / size.y } else { 0.0 };
    (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))
}

/// Converts the local events that happened inside `rect` (the remote picture) into remote input.
///
/// Pointer events outside `rect` are ignored so the surrounding UI stays usable; key events are
/// converted wherever they happen, because the caller only passes them while input is captured.
pub fn translate(events: &[Event], rect: Rect, surface_id: u64, tracker: &mut PointerTracker) -> Vec<InputEvent> {
    let mut out = Vec::new();
    for event in events {
        match event {
            Event::PointerMoved(pos) => {
                tracker.last_pos = Some(*pos);
                if rect.contains(*pos) {
                    let (norm_x, norm_y) = normalized(rect, *pos);
                    out.push(InputEvent::MouseMoveAbsolute {
                        surface_id,
                        norm_x,
                        norm_y,
                    });
                }
            }
            Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } => {
                tracker.last_pos = Some(*pos);
                if rect.contains(*pos) {
                    let (norm_x, norm_y) = normalized(rect, *pos);
                    out.push(InputEvent::MouseMoveAbsolute {
                        surface_id,
                        norm_x,
                        norm_y,
                    });
                    out.push(InputEvent::MouseButton {
                        surface_id,
                        button: mouse_button(*button),
                        pressed: *pressed,
                    });
                }
            }
            Event::PointerGone => tracker.last_pos = None,
            Event::MouseWheel { unit, delta, .. } => {
                if tracker.last_pos.is_some_and(|pos| rect.contains(pos)) {
                    out.push(InputEvent::MouseWheel {
                        surface_id,
                        delta_x: delta.x,
                        delta_y: delta.y,
                        is_pixel_precise: matches!(unit, egui::MouseWheelUnit::Point),
                    });
                }
            }
            Event::Key {
                key,
                physical_key,
                pressed,
                ..
            } => {
                // The physical key keeps the remote keyboard layout in charge of the character.
                if let Some(win) = win32_key(physical_key.unwrap_or(*key)) {
                    out.push(InputEvent::KeyboardKey {
                        scancode: win.scancode,
                        vk_code: win.vk,
                        pressed: *pressed,
                        is_extended: win.extended,
                    });
                }
            }
            Event::Ime(ImeEvent::Commit(text)) if !text.is_empty() => {
                out.push(InputEvent::UnicodeText { text: text.clone() });
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Modifiers, Vec2};

    fn key_event(key: Key, physical: Option<Key>, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: physical,
            pressed,
            repeat: false,
            modifiers: Modifiers::default(),
        }
    }

    #[test]
    fn letters_digits_and_special_keys_have_distinct_scancodes() {
        let mut seen = std::collections::HashMap::new();
        for key in [Key::A, Key::B, Key::Z, Key::Num0, Key::Num9, Key::F1, Key::F12, Key::Enter, Key::Space, Key::ArrowUp, Key::ShiftLeft, Key::ControlRight] {
            let win = win32_key(key).expect("mapped");
            assert_ne!(win.scancode, 0, "{key:?}");
            assert!(seen.insert(win.scancode, key).is_none(), "scancode {:#x} used twice", win.scancode);
        }
        assert_eq!(win32_key(Key::A).unwrap().vk, 0x41);
        assert!(win32_key(Key::ArrowLeft).unwrap().extended);
        assert!(!win32_key(Key::ControlLeft).unwrap().extended);
        assert!(win32_key(Key::ControlRight).unwrap().extended);
        assert!(win32_key(Key::F13).is_none());
    }

    #[test]
    fn pointer_events_map_to_normalized_coordinates_inside_the_picture() {
        let rect = Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(400.0, 200.0));
        let mut tracker = PointerTracker::default();
        let events = vec![
            Event::PointerMoved(Pos2::new(300.0, 150.0)),
            Event::PointerButton {
                pos: Pos2::new(300.0, 150.0),
                button: PointerButton::Secondary,
                pressed: true,
                modifiers: Modifiers::default(),
            },
            Event::PointerMoved(Pos2::new(10.0, 10.0)),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, 12.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: Modifiers::default(),
            },
        ];
        let out = translate(&events, rect, 7, &mut tracker);
        assert_eq!(
            out,
            vec![
                InputEvent::MouseMoveAbsolute {
                    surface_id: 7,
                    norm_x: 0.5,
                    norm_y: 0.5
                },
                InputEvent::MouseMoveAbsolute {
                    surface_id: 7,
                    norm_x: 0.5,
                    norm_y: 0.5
                },
                InputEvent::MouseButton {
                    surface_id: 7,
                    button: MouseButton::Right,
                    pressed: true
                },
            ]
        );
    }

    #[test]
    fn keys_prefer_the_physical_key_and_ime_text_is_forwarded() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0));
        let mut tracker = PointerTracker::default();
        let events = vec![
            key_event(Key::A, Some(Key::Q), true),
            key_event(Key::A, Some(Key::Q), false),
            Event::Ime(ImeEvent::Commit("你好".into())),
            Event::Text("a".into()),
        ];
        let out = translate(&events, rect, 1, &mut tracker);
        assert_eq!(
            out,
            vec![
                InputEvent::KeyboardKey {
                    scancode: 0x10,
                    vk_code: 0x51,
                    pressed: true,
                    is_extended: false
                },
                InputEvent::KeyboardKey {
                    scancode: 0x10,
                    vk_code: 0x51,
                    pressed: false,
                    is_extended: false
                },
                InputEvent::UnicodeText { text: "你好".into() },
            ]
        );
    }
}
