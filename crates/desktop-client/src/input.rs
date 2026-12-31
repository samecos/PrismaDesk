//! Local mouse / keyboard events -> `InputEvent` for the remote machine, plus `HeldInputTracker`
//! fail-safe zero-stuck-key tracking across focus loss, capture release, and display switches.
//!
//! Keys are sent as Windows virtual-key code plus PS/2 set-1 scancode, which is what
//! `prismadesk-host` injects with `SendInput`; the macOS host maps the same pair to macOS key
//! codes. Text produced by an input method goes through `UnicodeText` instead of key presses.
//!
//! `translate` converts a batch of `egui` events into remote input events for one surface:
//! pointer coordinates are normalised to `0.0..=1.0` relative to the remote picture rectangle
//! (`rect`) and stamped with `surface_id`; pointer events outside the rectangle are ignored
//! while key events are translated regardless of pointer position. `HeldInputTracker` wraps
//! `translate` in `HeldInputTracker::translate_tracked` and can emit a balanced release
//! sequence via `HeldInputTracker::release_all` when focus or capture is lost.

use std::collections::BTreeMap;

use egui::{Event, ImeEvent, Key, PointerButton, Pos2, Rect};
use prismadesk_proto::{InputEvent, MouseButton, TouchPhase};

/// A key in the form the host injects.
///
/// Both `vk` (Windows virtual-key code) and `scancode` (PS/2 set-1 make code) are carried
/// because Windows injects with `SendInput` while the macOS host translates the same pair to its
/// own key codes. `extended` marks keys that use the `0xE0` prefix on PS/2 hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinKey {
    /// Windows virtual-key code (for example `0x41` for `A`).
    pub vk: u16,
    /// PS/2 set-1 make code without the `0xE0` prefix.
    pub scancode: u16,
    /// Whether the key requires the `0xE0` extended prefix.
    pub extended: bool,
}

/// Remembers the last pointer position so wheel events can be tied to the image area.
#[derive(Debug, Default)]
pub struct PointerTracker {
    /// Last pointer position in `egui` screen coordinates, cleared by `Event::PointerGone`.
    last_pos: Option<Pos2>,
}

impl PointerTracker {
    /// Returns the position recorded by the most recent pointer event, or `None` when no event
    /// has been seen or the pointer left the window.
    ///
    /// The position may lie outside the remote picture rectangle; callers compare it with the
    /// rect to decide whether wheel input belongs to the remote surface.
    pub fn last_position(&self) -> Option<Pos2> {
        self.last_pos
    }

    /// Updates the tracked pointer position directly (used during cross-viewport drags).
    pub(crate) fn set_last_position(&mut self, pos: Option<Pos2>) {
        self.last_pos = pos;
    }
}

/// One active touch or stylus contact emitted to the remote host.
#[derive(Debug, Clone, PartialEq)]
enum HeldContact {
    /// Active touch pointer identified by `(surface_id, pointer_id)` with its last position.
    Touch {
        surface_id: u64,
        pointer_id: u32,
        norm_x: f32,
        norm_y: f32,
    },
    /// Active stylus contact on one surface with its last reported state.
    Stylus {
        surface_id: u64,
        norm_x: f32,
        norm_y: f32,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        barrel_button: bool,
        eraser: bool,
    },
}

/// Tracks every depressed `(scancode, vk_code, is_extended)` keyboard key,
/// `(surface_id, MouseButton)` and active touch/stylus contact emitted to a remote session so
/// focus loss, operator hotkeys, or session mode switches can atomically release all held inputs
/// without leaving stuck modifiers or primary pointer contacts.
#[derive(Debug, Default, Clone)]
pub struct HeldInputTracker {
    /// Keyed by `(scancode, is_extended)` -> `vk_code`.
    held_keys: BTreeMap<(u16, bool), u16>,
    /// Depressed `(surface_id, MouseButton)` pairs in press order.
    held_buttons: Vec<(u64, MouseButton)>,
    /// Active touch and stylus contacts in contact order.
    held_contacts: Vec<HeldContact>,
}

impl HeldInputTracker {
    /// Creates an empty tracker; equivalent to `HeldInputTracker::default()`.
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Observes one outgoing [`InputEvent`] and updates held key/button state.
    ///
    /// Presses add the key, button or touch/stylus contact, releases remove it, and
    /// [`InputEvent::ReleaseAllKeys`] clears everything. Key releases that do not match a recorded
    /// `(scancode, is_extended)` entry fall back to removing every key with the same non-zero
    /// virtual-key code, covering layout or scancode mismatches. Physical mouse buttons are unique
    /// across surfaces: pressing an already-held button updates its surface id without duplicating
    /// it, and releasing a button removes it regardless of which surface received the release (so
    /// cross-screen drags never leak a held button). Touch contacts are keyed by
    /// `(surface_id, pointer_id)`; stylus contacts are keyed by `surface_id`, and Move updates
    /// their last reported state. Other event kinds are ignored.
    pub fn observe(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::KeyboardKey {
                scancode,
                vk_code,
                pressed: true,
                is_extended,
            } => {
                self.held_keys.insert((scancode, is_extended), vk_code);
            }
            InputEvent::KeyboardKey {
                scancode,
                vk_code,
                pressed: false,
                is_extended,
            } => {
                if self.held_keys.remove(&(scancode, is_extended)).is_none() && vk_code != 0 {
                    self.held_keys.retain(|_, &mut v| v != vk_code);
                }
            }
            InputEvent::MouseButton {
                surface_id,
                button,
                pressed: true,
            } => {
                if let Some((sid, _)) = self.held_buttons.iter_mut().find(|(_, btn)| *btn == button)
                {
                    *sid = surface_id;
                } else {
                    self.held_buttons.push((surface_id, button));
                }
            }
            InputEvent::MouseButton {
                button,
                pressed: false,
                ..
            } => {
                self.held_buttons.retain(|&(_, btn)| btn != button);
            }
            InputEvent::TouchPoint {
                surface_id,
                pointer_id,
                phase,
                norm_x,
                norm_y,
            } => match phase {
                TouchPhase::Down | TouchPhase::Move => {
                    if let Some(HeldContact::Touch {
                        norm_x: x,
                        norm_y: y,
                        ..
                    }) = self.held_contacts.iter_mut().find(|contact| {
                        matches!(
                            contact,
                            HeldContact::Touch { surface_id: sid, pointer_id: pid, .. }
                                if *sid == surface_id && *pid == pointer_id
                        )
                    }) {
                        *x = norm_x;
                        *y = norm_y;
                    } else {
                        self.held_contacts.push(HeldContact::Touch {
                            surface_id,
                            pointer_id,
                            norm_x,
                            norm_y,
                        });
                    }
                }
                TouchPhase::Up | TouchPhase::Cancel => {
                    self.held_contacts.retain(|contact| {
                        !matches!(
                            contact,
                            HeldContact::Touch { surface_id: sid, pointer_id: pid, .. }
                                if *sid == surface_id && *pid == pointer_id
                        )
                    });
                }
            },
            InputEvent::StylusPen {
                surface_id,
                phase,
                norm_x,
                norm_y,
                pressure,
                tilt_x,
                tilt_y,
                barrel_button,
                eraser,
            } => match phase {
                TouchPhase::Down | TouchPhase::Move => {
                    if let Some(HeldContact::Stylus {
                        norm_x: x,
                        norm_y: y,
                        pressure: p,
                        tilt_x: tx,
                        tilt_y: ty,
                        barrel_button: barrel,
                        eraser: eraser_mode,
                        ..
                    }) = self.held_contacts.iter_mut().find(|contact| {
                        matches!(
                            contact,
                            HeldContact::Stylus { surface_id: sid, .. } if *sid == surface_id
                        )
                    }) {
                        *x = norm_x;
                        *y = norm_y;
                        *p = pressure;
                        *tx = tilt_x;
                        *ty = tilt_y;
                        *barrel = barrel_button;
                        *eraser_mode = eraser;
                    } else {
                        self.held_contacts.push(HeldContact::Stylus {
                            surface_id,
                            norm_x,
                            norm_y,
                            pressure,
                            tilt_x,
                            tilt_y,
                            barrel_button,
                            eraser,
                        });
                    }
                }
                TouchPhase::Up | TouchPhase::Cancel => {
                    self.held_contacts.retain(|contact| {
                        !matches!(
                            contact,
                            HeldContact::Stylus { surface_id: sid, .. } if *sid == surface_id
                        )
                    });
                }
            },
            InputEvent::ReleaseAllKeys => {
                self.held_keys.clear();
                self.held_buttons.clear();
                self.held_contacts.clear();
            }
            _ => {}
        }
    }

    /// Observes a slice of outgoing [`InputEvent`]s in order.
    ///
    /// Equivalent to calling [`Self::observe`] for each event.
    #[allow(dead_code)]
    pub fn observe_batch(&mut self, events: &[InputEvent]) {
        for ev in events {
            self.observe(ev);
        }
    }

    /// Returns the number of currently depressed keys.
    #[allow(dead_code)]
    pub fn held_key_count(&self) -> usize {
        self.held_keys.len()
    }

    /// Returns the number of currently depressed mouse buttons.
    #[allow(dead_code)]
    pub fn held_button_count(&self) -> usize {
        self.held_buttons.len()
    }

    /// Returns the number of active touch and stylus contacts.
    #[allow(dead_code)]
    pub fn held_contact_count(&self) -> usize {
        self.held_contacts.len()
    }

    /// Returns `true` when no key, mouse button or touch/stylus contact is currently held.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.held_keys.is_empty() && self.held_buttons.is_empty() && self.held_contacts.is_empty()
    }

    /// Drains all currently held touch/stylus contacts, mouse buttons and keyboard keys
    /// (releasing non-modifier keys before modifier keys `Shift/Ctrl/Alt/Win`), followed by
    /// [`InputEvent::ReleaseAllKeys`].
    ///
    /// Active touch and stylus contacts are cancelled first with their last known coordinates so
    /// a host that maps touch/pen input to the primary mouse button releases it. Buttons are
    /// released next in press order, then keys with regular keys sorted by `(scancode, extended)`
    /// before modifiers, then the final `ReleaseAllKeys` sentinel. The tracker is empty afterwards;
    /// calling this on an empty tracker still returns one `ReleaseAllKeys` event.
    #[allow(dead_code)]
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::with_capacity(
            self.held_contacts.len() + self.held_buttons.len() + self.held_keys.len() + 1,
        );

        for contact in self.held_contacts.drain(..) {
            match contact {
                HeldContact::Touch {
                    surface_id,
                    pointer_id,
                    norm_x,
                    norm_y,
                } => out.push(InputEvent::TouchPoint {
                    surface_id,
                    pointer_id,
                    phase: TouchPhase::Cancel,
                    norm_x,
                    norm_y,
                }),
                HeldContact::Stylus {
                    surface_id,
                    norm_x,
                    norm_y,
                    pressure,
                    tilt_x,
                    tilt_y,
                    barrel_button,
                    eraser,
                } => out.push(InputEvent::StylusPen {
                    surface_id,
                    phase: TouchPhase::Cancel,
                    norm_x,
                    norm_y,
                    pressure,
                    tilt_x,
                    tilt_y,
                    barrel_button,
                    eraser,
                }),
            }
        }

        for (surface_id, button) in self.held_buttons.drain(..) {
            out.push(InputEvent::MouseButton {
                surface_id,
                button,
                pressed: false,
            });
        }

        let mut keys: Vec<((u16, bool), u16)> =
            std::mem::take(&mut self.held_keys).into_iter().collect();
        // Release regular keys first (0), then Shift/Alt/Ctrl/Win modifiers last (1) so releasing
        // a chord never looks like an unintended bare key tap.
        keys.sort_by_key(|&(_, vk)| u8::from(is_modifier_vk(vk)));

        for ((scancode, is_extended), vk_code) in keys {
            out.push(InputEvent::KeyboardKey {
                scancode,
                vk_code,
                pressed: false,
                is_extended,
            });
        }

        out.push(InputEvent::ReleaseAllKeys);
        out
    }

    /// Translates `egui` events via [`translate`] and automatically records every emitted
    /// event.
    ///
    /// The returned vector is exactly what [`translate`] produced; it is also fed through
    /// [`Self::observe_batch`] so the tracker reflects presses and releases in the batch.
    #[allow(dead_code)]
    pub fn translate_tracked(
        &mut self,
        events: &[Event],
        rect: Rect,
        surface_id: u64,
        tracker: &mut PointerTracker,
    ) -> Vec<InputEvent> {
        let out = translate(events, rect, surface_id, tracker);
        self.observe_batch(&out);
        out
    }
}

/// Returns `true` for virtual-key codes of Shift, Ctrl, Alt and the left/right Windows keys.
///
/// Covers the generic `0x10..=0x12` range, `0x5B`/`0x5C` (left/right Super) and the
/// left/right modifier codes `0xA0..=0xA5`.
#[inline]
fn is_modifier_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5
    )
}

/// Maps an egui key to `(virtual-key, PS/2 set-1 scancode, extended)`.
///
/// Keys with no physical PC equivalent return `None` (the catch-all arm), so callers can skip
/// them. Shifted character keys (`Colon`, `Exclamationmark`, ...) reuse the physical key of
/// their unshifted counterpart; dedicated Copy/Cut/Paste keys map to the physical C/X/V keys.
/// F13..=F24 use VK `0x7C..=0x87` with non-extended scancodes `0x64..=0x6F`, and right-hand
/// modifiers, navigation keys and Super use `extended = true`.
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
        // Extended function keys F13..F24: VK 0x7C..=0x87, standard PC Set-1 scancodes 0x64..=0x6F.
        F13 => (0x7C, 0x64, false),
        F14 => (0x7D, 0x65, false),
        F15 => (0x7E, 0x66, false),
        F16 => (0x7F, 0x67, false),
        F17 => (0x80, 0x68, false),
        F18 => (0x81, 0x69, false),
        F19 => (0x82, 0x6A, false),
        F20 => (0x83, 0x6B, false),
        F21 => (0x84, 0x6C, false),
        F22 => (0x85, 0x6D, false),
        F23 => (0x86, 0x6E, false),
        F24 => (0x87, 0x6F, false),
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
        // Dedicated Copy / Cut / Paste keys map to their standard physical C / X / V scancodes.
        Copy => (0x43, 0x2E, false),
        Cut => (0x58, 0x2D, false),
        Paste => (0x56, 0x2F, false),
        ShiftLeft => (0xA0, 0x2A, false),
        ShiftRight => (0xA1, 0x36, false),
        ControlLeft => (0xA2, 0x1D, false),
        ControlRight => (0xA3, 0x1D, true),
        AltLeft => (0xA4, 0x38, false),
        AltRight => (0xA5, 0x38, true),
        SuperLeft => (0x5B, 0x5B, true),
        SuperRight => (0x5C, 0x5C, true),
        CapsLock => (0x14, 0x3A, false),
        // NumLock is non-extended PS/2 Set-1 0x45 (0xE0 0x45 is Pause/Break on PC hardware).
        NumLock => (0x90, 0x45, false),
        ScrollLock => (0x91, 0x46, false),
        PrintScreen => (0x2C, 0x37, true),
        Menu => (0x5D, 0x5D, true),
        _ => return None,
    };
    Some(WinKey {
        vk,
        scancode,
        extended,
    })
}

/// Synthesizes a complete remote `Ctrl + <letter>` chord (`Ctrl down -> key down -> key up -> Ctrl up`).
///
/// The modifier is the left Control key (virtual key `0xA2`, scancode `0x1D`, non-extended).
/// Returns `None` when `letter` has no physical mapping in [`win32_key`].
#[allow(dead_code)]
pub fn ctrl_letter_chord(letter: Key) -> Option<[InputEvent; 4]> {
    let win = win32_key(letter)?;
    Some([
        InputEvent::KeyboardKey {
            scancode: 0x1D,
            vk_code: 0xA2,
            pressed: true,
            is_extended: false,
        },
        InputEvent::KeyboardKey {
            scancode: win.scancode,
            vk_code: win.vk,
            pressed: true,
            is_extended: win.extended,
        },
        InputEvent::KeyboardKey {
            scancode: win.scancode,
            vk_code: win.vk,
            pressed: false,
            is_extended: win.extended,
        },
        InputEvent::KeyboardKey {
            scancode: 0x1D,
            vk_code: 0xA2,
            pressed: false,
            is_extended: false,
        },
    ])
}

/// Returns the four events for a remote `Ctrl+C` copy chord (see [`ctrl_letter_chord`]).
///
/// # Panics
///
/// Panics if `Key::C` has no key mapping, which cannot happen for the fixed table in
/// [`win32_key`].
#[allow(dead_code)]
pub fn copy_chord_events() -> [InputEvent; 4] {
    ctrl_letter_chord(Key::C).expect("Key::C mapped")
}

/// Returns the four events for a remote `Ctrl+X` cut chord (see [`ctrl_letter_chord`]).
///
/// # Panics
///
/// Panics if `Key::X` has no key mapping, which cannot happen for the fixed table in
/// [`win32_key`].
#[allow(dead_code)]
pub fn cut_chord_events() -> [InputEvent; 4] {
    ctrl_letter_chord(Key::X).expect("Key::X mapped")
}

/// Returns the four events for a remote `Ctrl+V` paste chord (see [`ctrl_letter_chord`]).
///
/// # Panics
///
/// Panics if `Key::V` has no key mapping, which cannot happen for the fixed table in
/// [`win32_key`].
#[allow(dead_code)]
pub fn paste_chord_events() -> [InputEvent; 4] {
    ctrl_letter_chord(Key::V).expect("Key::V mapped")
}

/// Maps an `egui` pointer button to the protocol mouse button.
///
/// `Extra1` maps to Back and `Extra2` to Forward.
pub(crate) fn mouse_button(button: PointerButton) -> MouseButton {
    match button {
        PointerButton::Primary => MouseButton::Left,
        PointerButton::Secondary => MouseButton::Right,
        PointerButton::Middle => MouseButton::Middle,
        PointerButton::Extra1 => MouseButton::Back,
        PointerButton::Extra2 => MouseButton::Forward,
    }
}

/// Converts `pos` into picture-relative coordinates in `0.0..=1.0`.
///
/// A zero-sized rectangle axis yields `0.0` instead of dividing by zero, and results are clamped
/// to `0.0..=1.0` so positions outside `rect` stay inside the remote surface.
fn normalized(rect: Rect, pos: Pos2) -> (f32, f32) {
    let size = rect.size();
    let x = if size.x > 0.0 {
        (pos.x - rect.min.x) / size.x
    } else {
        0.0
    };
    let y = if size.y > 0.0 {
        (pos.y - rect.min.y) / size.y
    } else {
        0.0
    };
    (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))
}

/// Converts the local events that happened inside `rect` (the remote picture) into remote input.
///
/// Pointer events outside `rect` are ignored so the surrounding UI stays usable; key events are
/// converted wherever they happen, because the caller only passes them while input is captured.
///
/// Pointer moves update the tracker and, when inside `rect`, emit
/// [`InputEvent::MouseMoveAbsolute`] with normalised coordinates and `surface_id`. Button
/// events inside `rect` emit that move first and then [`InputEvent::MouseButton`];
/// `PointerGone` clears the tracker position. Wheel events are only emitted while the last
/// known pointer position lies inside `rect`, pass `delta_x` and `delta_y` through unchanged,
/// and set `is_pixel_precise` for pixel (`Point`) units. Key events prefer `physical_key`
/// over the layout-dependent `key` and emit [`InputEvent::KeyboardKey`] with no repeat
/// filtering. Non-empty IME commits become [`InputEvent::UnicodeText`]; `Event::Text` and all
/// other events are ignored. Output order follows input order.
/// Converts local events relative to `rect` into remote input, optionally keeping and clamping
/// active drag moves and button releases that travel outside `rect`.
pub fn translate_with_clamp(
    events: &[Event],
    rect: Rect,
    surface_id: u64,
    tracker: &mut PointerTracker,
    clamp_pointer: bool,
) -> Vec<InputEvent> {
    let mut out = Vec::new();
    for event in events {
        match event {
            Event::PointerMoved(pos) => {
                tracker.last_pos = Some(*pos);
                if rect.contains(*pos) || clamp_pointer {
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
                pressed: true,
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
                        pressed: true,
                    });
                }
            }
            Event::PointerButton {
                pos,
                button,
                pressed: false,
                ..
            } => {
                tracker.last_pos = Some(*pos);
                if rect.contains(*pos) || clamp_pointer {
                    let (norm_x, norm_y) = normalized(rect, *pos);
                    out.push(InputEvent::MouseMoveAbsolute {
                        surface_id,
                        norm_x,
                        norm_y,
                    });
                    out.push(InputEvent::MouseButton {
                        surface_id,
                        button: mouse_button(*button),
                        pressed: false,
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

pub fn translate(
    events: &[Event],
    rect: Rect,
    surface_id: u64,
    tracker: &mut PointerTracker,
) -> Vec<InputEvent> {
    translate_with_clamp(events, rect, surface_id, tracker, false)
}

/// Coalesces consecutive pointer-move events while preserving discrete event ordering.
///
/// Consecutive `MouseMoveAbsolute` events collapse to the latest position, and consecutive
/// `MouseMoveRelative` events accumulate via saturating addition (omitted when the sum is `(0, 0)`).
/// Every discrete event (buttons, wheels, keys, IME, touch, stylus, `ReleaseAllKeys`) flushes any
/// pending move before it so click coordinates and key ordering stay exact.
pub fn coalesce_input_events(events: &[InputEvent]) -> Vec<InputEvent> {
    if events.len() <= 1 {
        return events.to_vec();
    }
    let mut out = Vec::with_capacity(events.len());
    let mut pending_abs: Option<(u64, f32, f32)> = None;
    let mut pending_rel: Option<(i32, i32)> = None;

    let flush_abs = |out: &mut Vec<InputEvent>, slot: &mut Option<(u64, f32, f32)>| {
        if let Some((surface_id, norm_x, norm_y)) = slot.take() {
            out.push(InputEvent::MouseMoveAbsolute {
                surface_id,
                norm_x,
                norm_y,
            });
        }
    };
    let flush_rel = |out: &mut Vec<InputEvent>, slot: &mut Option<(i32, i32)>| {
        if let Some((dx, dy)) = slot.take()
            && (dx != 0 || dy != 0)
        {
            out.push(InputEvent::MouseMoveRelative { dx, dy });
        }
    };

    for event in events {
        match *event {
            InputEvent::MouseMoveAbsolute {
                surface_id,
                norm_x,
                norm_y,
            } => {
                flush_rel(&mut out, &mut pending_rel);
                pending_abs = Some((surface_id, norm_x, norm_y));
            }
            InputEvent::MouseMoveRelative { dx, dy } => {
                flush_abs(&mut out, &mut pending_abs);
                let (px, py) = pending_rel.unwrap_or((0, 0));
                pending_rel = Some((px.saturating_add(dx), py.saturating_add(dy)));
            }
            _ => {
                flush_abs(&mut out, &mut pending_abs);
                flush_rel(&mut out, &mut pending_rel);
                out.push(event.clone());
            }
        }
    }
    flush_abs(&mut out, &mut pending_abs);
    flush_rel(&mut out, &mut pending_rel);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Modifiers, Vec2};

    #[test]
    fn coalesce_input_events_collapses_moves_and_preserves_discrete_order() {
        let events = vec![
            InputEvent::MouseMoveAbsolute {
                surface_id: 0,
                norm_x: 0.1,
                norm_y: 0.1,
            },
            InputEvent::MouseMoveAbsolute {
                surface_id: 0,
                norm_x: 0.2,
                norm_y: 0.3,
            },
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.4,
                norm_y: 0.5,
            },
            InputEvent::MouseButton {
                surface_id: 1,
                button: MouseButton::Left,
                pressed: true,
            },
            InputEvent::MouseMoveRelative { dx: 3, dy: -2 },
            InputEvent::MouseMoveRelative { dx: 7, dy: 5 },
            InputEvent::MouseMoveRelative { dx: -10, dy: -3 },
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.6,
                norm_y: 0.7,
            },
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.9,
                norm_y: 0.8,
            },
        ];
        let coalesced = coalesce_input_events(&events);
        assert_eq!(
            coalesced,
            vec![
                InputEvent::MouseMoveAbsolute {
                    surface_id: 1,
                    norm_x: 0.4,
                    norm_y: 0.5,
                },
                InputEvent::MouseButton {
                    surface_id: 1,
                    button: MouseButton::Left,
                    pressed: true,
                },
                InputEvent::MouseMoveAbsolute {
                    surface_id: 1,
                    norm_x: 0.9,
                    norm_y: 0.8,
                },
            ]
        );

        let rel_only = vec![
            InputEvent::MouseMoveRelative { dx: 5, dy: -1 },
            InputEvent::MouseMoveRelative { dx: -2, dy: 4 },
        ];
        assert_eq!(
            coalesce_input_events(&rel_only),
            vec![InputEvent::MouseMoveRelative { dx: 3, dy: 3 }]
        );
    }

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
    fn letters_digits_f13_to_f24_and_numlock_have_exact_scancodes() {
        let mut seen = std::collections::HashMap::new();
        for key in [
            Key::A,
            Key::B,
            Key::Z,
            Key::Num0,
            Key::Num9,
            Key::F1,
            Key::F12,
            Key::F13,
            Key::F14,
            Key::F15,
            Key::F16,
            Key::F17,
            Key::F18,
            Key::F19,
            Key::F20,
            Key::F21,
            Key::F22,
            Key::F23,
            Key::F24,
            Key::Enter,
            Key::Space,
            Key::ArrowUp,
            Key::ShiftLeft,
            Key::ControlRight,
            Key::NumLock,
        ] {
            let win = win32_key(key).expect("mapped");
            assert_ne!(win.scancode, 0, "{key:?}");
            assert!(
                seen.insert((win.scancode, win.extended), key).is_none(),
                "scancode ({:#x}, ext={}) used twice",
                win.scancode,
                win.extended
            );
        }
        assert_eq!(win32_key(Key::A).unwrap().vk, 0x41);
        assert!(win32_key(Key::ArrowLeft).unwrap().extended);
        assert!(!win32_key(Key::ControlLeft).unwrap().extended);
        assert!(win32_key(Key::ControlRight).unwrap().extended);
        assert_eq!(
            win32_key(Key::F13),
            Some(WinKey {
                vk: 0x7C,
                scancode: 0x64,
                extended: false
            })
        );
        assert_eq!(
            win32_key(Key::F24),
            Some(WinKey {
                vk: 0x87,
                scancode: 0x6F,
                extended: false
            })
        );
        assert_eq!(
            win32_key(Key::NumLock),
            Some(WinKey {
                vk: 0x90,
                scancode: 0x45,
                extended: false
            })
        );
        assert_eq!(win32_key(Key::Copy).unwrap().vk, 0x43);
        assert_eq!(win32_key(Key::Cut).unwrap().vk, 0x58);
        assert_eq!(win32_key(Key::Paste).unwrap().vk, 0x56);
    }

    #[test]
    fn held_input_tracker_releases_ctrl_alt_shift_and_buttons_cleanly_on_release_all() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0));
        let mut ptr = PointerTracker::default();
        let mut held = HeldInputTracker::new();

        let incoming = vec![
            key_event(Key::ControlLeft, None, true),
            key_event(Key::AltLeft, None, true),
            key_event(Key::ShiftLeft, None, true),
            key_event(Key::B, None, true),
            Event::PointerButton {
                pos: Pos2::new(50.0, 50.0),
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::default(),
            },
        ];

        let translated = held.translate_tracked(&incoming, rect, 3, &mut ptr);
        assert_eq!(translated.len(), 6); // 4 keys + move + button
        assert_eq!(held.held_key_count(), 4);
        assert_eq!(held.held_button_count(), 1);

        let cleanup = held.release_all();
        assert!(held.is_empty());
        // Expected: MouseButton(Left, false), B(false), then modifiers (Shift, Ctrl, Alt), then ReleaseAllKeys!
        assert_eq!(
            cleanup.first(),
            Some(&InputEvent::MouseButton {
                surface_id: 3,
                button: MouseButton::Left,
                pressed: false,
            })
        );
        // Second event should release non-modifier 'B' before modifiers
        assert_eq!(
            cleanup.get(1),
            Some(&InputEvent::KeyboardKey {
                scancode: 0x30,
                vk_code: 0x42,
                pressed: false,
                is_extended: false,
            })
        );
        for mod_vk in [0xA0u16, 0xA2u16, 0xA4u16] {
            assert!(
                cleanup.iter().any(|ev| matches!(
                    ev,
                    InputEvent::KeyboardKey {
                        vk_code,
                        pressed: false,
                        ..
                    } if *vk_code == mod_vk
                )),
                "missing modifier release for vk={mod_vk:#x} in {cleanup:?}"
            );
        }
        assert_eq!(cleanup.last(), Some(&InputEvent::ReleaseAllKeys));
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
                InputEvent::UnicodeText {
                    text: "你好".into()
                },
            ]
        );
    }

    #[test]
    fn held_input_tracker_cancels_active_touch_and_stylus_contacts_on_release_all() {
        let mut held = HeldInputTracker::new();
        held.observe(&InputEvent::TouchPoint {
            surface_id: 3,
            pointer_id: 1,
            phase: TouchPhase::Down,
            norm_x: 0.25,
            norm_y: 0.5,
        });
        held.observe(&InputEvent::TouchPoint {
            surface_id: 3,
            pointer_id: 1,
            phase: TouchPhase::Move,
            norm_x: 0.4,
            norm_y: 0.6,
        });
        // A second contact that lifts normally must not remain tracked.
        held.observe(&InputEvent::TouchPoint {
            surface_id: 3,
            pointer_id: 2,
            phase: TouchPhase::Down,
            norm_x: 0.1,
            norm_y: 0.1,
        });
        held.observe(&InputEvent::TouchPoint {
            surface_id: 3,
            pointer_id: 2,
            phase: TouchPhase::Up,
            norm_x: 0.1,
            norm_y: 0.1,
        });
        held.observe(&InputEvent::StylusPen {
            surface_id: 4,
            phase: TouchPhase::Down,
            norm_x: 0.7,
            norm_y: 0.3,
            pressure: 0.8,
            tilt_x: 0.1,
            tilt_y: -0.2,
            barrel_button: true,
            eraser: false,
        });
        assert_eq!(held.held_contact_count(), 2);
        assert!(!held.is_empty());

        let releases = held.release_all();
        assert!(held.is_empty());
        assert_eq!(held.held_contact_count(), 0);
        assert_eq!(
            releases.first(),
            Some(&InputEvent::TouchPoint {
                surface_id: 3,
                pointer_id: 1,
                phase: TouchPhase::Cancel,
                norm_x: 0.4,
                norm_y: 0.6,
            }),
            "gate invalidation must cancel the active touch at its last position"
        );
        assert!(releases.contains(&InputEvent::StylusPen {
            surface_id: 4,
            phase: TouchPhase::Cancel,
            norm_x: 0.7,
            norm_y: 0.3,
            pressure: 0.8,
            tilt_x: 0.1,
            tilt_y: -0.2,
            barrel_button: true,
            eraser: false,
        }));
        assert_eq!(releases.last(), Some(&InputEvent::ReleaseAllKeys));

        // A cancelled contact is cleared; lifting a contact also removes it without a release.
        held.observe(&InputEvent::TouchPoint {
            surface_id: 5,
            pointer_id: 9,
            phase: TouchPhase::Down,
            norm_x: 0.0,
            norm_y: 0.0,
        });
        held.observe(&InputEvent::TouchPoint {
            surface_id: 5,
            pointer_id: 9,
            phase: TouchPhase::Up,
            norm_x: 0.0,
            norm_y: 0.0,
        });
        assert!(held.is_empty());
        assert_eq!(held.release_all(), vec![InputEvent::ReleaseAllKeys]);
    }

    #[test]
    fn translate_with_clamp_preserves_drag_moves_and_release_outside_rect() {
        let rect = Rect::from_min_max(Pos2::new(100.0, 100.0), Pos2::new(300.0, 200.0));
        let mut tracker = PointerTracker::default();
        // Starting a new click outside the rect must never clamp onto the remote edge.
        let outside_down = translate_with_clamp(
            &[Event::PointerButton {
                pos: Pos2::new(50.0, 50.0),
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            }],
            rect,
            7,
            &mut tracker,
            true,
        );
        assert!(outside_down.is_empty());

        // Active drag moving outside and releasing outside must emit clamped coords and LeftUp.
        let drag_batch = translate_with_clamp(
            &[
                Event::PointerMoved(Pos2::new(360.0, 260.0)),
                Event::PointerButton {
                    pos: Pos2::new(400.0, 80.0),
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            rect,
            7,
            &mut tracker,
            true,
        );
        assert_eq!(
            drag_batch,
            vec![
                InputEvent::MouseMoveAbsolute {
                    surface_id: 7,
                    norm_x: 1.0,
                    norm_y: 1.0,
                },
                InputEvent::MouseMoveAbsolute {
                    surface_id: 7,
                    norm_x: 1.0,
                    norm_y: 0.0,
                },
                InputEvent::MouseButton {
                    surface_id: 7,
                    button: MouseButton::Left,
                    pressed: false,
                },
            ]
        );
    }

    #[test]
    fn held_input_tracker_releases_button_across_surfaces_without_leaking() {
        let mut held = HeldInputTracker::new();
        held.observe(&InputEvent::MouseButton {
            surface_id: 1,
            button: MouseButton::Left,
            pressed: true,
        });
        held.observe(&InputEvent::MouseButton {
            surface_id: 1,
            button: MouseButton::Right,
            pressed: true,
        });
        // Re-observing a press on another surface updates surface attribution without duplicating.
        held.observe(&InputEvent::MouseButton {
            surface_id: 2,
            button: MouseButton::Left,
            pressed: true,
        });
        assert_eq!(held.held_button_count(), 2);

        // Releasing Left on surface 3 must clear it even though it was pressed on surface 1/2.
        held.observe(&InputEvent::MouseButton {
            surface_id: 3,
            button: MouseButton::Left,
            pressed: false,
        });
        assert_eq!(held.held_button_count(), 1);
        assert!(!held.is_empty());

        // Releasing Right on surface 2 clears the final held button.
        held.observe(&InputEvent::MouseButton {
            surface_id: 2,
            button: MouseButton::Right,
            pressed: false,
        });
        assert_eq!(held.held_button_count(), 0);
        assert!(held.is_empty());
    }
}
