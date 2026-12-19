use crate::core::{input_method, widget};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{Ime, WindowEvent};
use winit::keyboard::{Key, NamedKey};
use winit::window::Window;

#[derive(Default)]
pub(super) struct InputMethod {
    focused: Option<(widget::Id, Caret)>,
    composing: bool,
    closed_this_batch: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Caret {
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
}

impl Caret {
    fn place(self, window: &Window) {
        window.set_ime_cursor_area(self.position, self.size);
    }
}

impl InputMethod {
    pub(super) fn request(&mut self, window: &Window, request: Option<input_method::Request>, scale: f64) {
        let next = request.filter(|_| window.has_focus()).map(|request| {
            let px = |value: f32| (f64::from(value) * scale).round() as i32;
            let caret = request.caret;
            (request.target, Caret {
                position: PhysicalPosition::new(px(caret.x), px(caret.y)),
                size: PhysicalSize::new(px(caret.width).max(1) as u32, px(caret.height).max(1) as u32),
            })
        });
        let target_changed = self.focused.as_ref().map(|(id, _)| id) != next.as_ref().map(|(id, _)| id);
        if target_changed && self.focused.is_some() {
            window.set_ime_allowed(false);
            log::debug!(target: "ime", "Input unfocused");
            self.closed_this_batch |= self.composing;
            self.composing = false;
        }
        if let Some((_, caret)) = &next {
            if target_changed {
                window.set_ime_allowed(true);
                log::debug!(target: "ime", "Input focused; IME allowed");
            }
            if self.focused != next {
                caret.place(window);
            }
        }
        self.focused = next;
    }

    pub(super) fn has_focused_input(&self) -> bool {
        self.focused.is_some()
    }

    pub(super) fn end_batch(&mut self) {
        self.closed_this_batch = false;
    }

    pub(super) fn forward(&mut self, window: &Window, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::Focused(false) => self.request(window, None, 1.0),
            WindowEvent::Ime(ime) => {
                let Some((_, caret)) = &self.focused else { return false; };
                match ime {
                    Ime::Enabled => {
                        self.composing = true;
                        caret.place(window);
                        log::debug!(target: "ime", "IME enabled");
                    }
                    Ime::Preedit(text, _) => {
                        log::debug!(target: "ime", "Preedit received ({} bytes)", text.len());
                    }
                    Ime::Commit(text) => {
                        log::debug!(target: "ime", "Commit received ({} bytes)", text.len());
                    }
                    Ime::Disabled => {
                        self.closed_this_batch |= self.composing;
                        self.composing = false;
                        log::debug!(target: "ime", "IME disabled");
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } if self.composing
                || matches!(event.logical_key, Key::Named(NamedKey::Process))
                || self.closed_this_batch && candidate_key(event.logical_key.as_ref()) => return false,
            _ => {}
        }
        true
    }
}

fn candidate_key(key: Key<&str>) -> bool {
    match key {
        Key::Named(NamedKey::Enter | NamedKey::Escape | NamedKey::Space
            | NamedKey::Backspace | NamedKey::Delete | NamedKey::Tab
            | NamedKey::ArrowLeft | NamedKey::ArrowRight | NamedKey::ArrowUp
            | NamedKey::ArrowDown | NamedKey::PageUp | NamedKey::PageDown) => true,
        Key::Character(value) => value == " " || value.len() == 1 && value.as_bytes()[0].is_ascii_digit(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_keys_are_limited_to_ime_controls() {
        assert!(candidate_key(Key::Named(NamedKey::Escape)));
        assert!(candidate_key(Key::Named(NamedKey::Enter)));
        assert!(candidate_key(Key::Named(NamedKey::Space)));
        assert!(candidate_key(Key::Character("3")));
        assert!(!candidate_key(Key::Character("n")));
        assert!(!candidate_key(Key::Character("月")));
    }
}
