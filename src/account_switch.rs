//! Changing account by holding a key and turning the wheel, anywhere in the
//! window, and the animation that follows.
//!
//! The key is taken out of the frame's raw input, before egui moves focus
//! with it. A Tab let go without the wheel having turned is handed back, so a
//! tap still does what Tab always did.

use egui::{Event, Key, Modifiers};
use serde::{Deserialize, Serialize};

/// The key held while the wheel turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchKey {
    #[default]
    Tab,
    Alt,
    Shift,
    Off,
}

impl SwitchKey {
    pub const ALL: [SwitchKey; 4] = [Self::Tab, Self::Alt, Self::Shift, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::Tab => "Tab",
            Self::Alt => "Alt",
            Self::Shift => "Shift",
            Self::Off => "Off",
        }
    }
}

/// How the window arrives at the other account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchAnimation {
    None,
    #[default]
    Slide,
    Fade,
    Zoom,
}

impl SwitchAnimation {
    pub const ALL: [SwitchAnimation; 4] = [Self::None, Self::Slide, Self::Fade, Self::Zoom];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "No animation",
            Self::Slide => "Slide",
            Self::Fade => "Fade",
            Self::Zoom => "Zoom",
        }
    }
}

/// How long the animation lasts, in seconds.
const DURATION: f64 = 0.2;

/// What a Tab held down has done so far.
#[derive(Default)]
pub struct Hold {
    /// Set while Tab is held back from egui; true once the wheel has turned.
    tab: Option<bool>,
}

impl Hold {
    /// Takes the key and the wheel out of `events` when they ask for another
    /// account, and says which way: 1 forward, -1 back.
    pub fn filter(
        &mut self,
        events: &mut Vec<Event>,
        key: SwitchKey,
        can_switch: bool,
    ) -> Option<i8> {
        let mut step = None;
        let mut kept = Vec::with_capacity(events.len());
        for event in events.drain(..) {
            match &event {
                Event::WindowFocused(false) => self.tab = None,
                Event::Key {
                    key: Key::Tab,
                    pressed,
                    modifiers,
                    physical_key,
                    ..
                } => {
                    if *pressed {
                        let starts = key == SwitchKey::Tab && can_switch && modifiers.is_none();
                        if self.tab.is_some() || starts {
                            self.tab.get_or_insert(false);
                            continue;
                        }
                    } else if let Some(used) = self.tab.take() {
                        if !used {
                            // A tap: give egui the press it was not shown.
                            kept.push(Event::Key {
                                key: Key::Tab,
                                physical_key: *physical_key,
                                pressed: true,
                                repeat: false,
                                modifiers: Modifiers::NONE,
                            });
                        } else {
                            continue;
                        }
                    }
                }
                Event::MouseWheel {
                    delta, modifiers, ..
                } => {
                    let held = can_switch
                        && match key {
                            SwitchKey::Tab => self.tab.is_some(),
                            SwitchKey::Alt => modifiers.alt && !modifiers.ctrl,
                            SwitchKey::Shift => modifiers.shift && !modifiers.ctrl,
                            SwitchKey::Off => false,
                        };
                    if held {
                        // Windows turns Shift and the wheel sideways.
                        let turned = if delta.y != 0.0 { delta.y } else { delta.x };
                        if turned != 0.0 {
                            step = Some(if turned < 0.0 { 1 } else { -1 });
                            if let Some(used) = &mut self.tab {
                                *used = true;
                            }
                        }
                        continue;
                    }
                }
                _ => {}
            }
            kept.push(event);
        }
        *events = kept;
        step
    }
}

/// Draws the arrival at another account on the root `ui`. `switched` is the
/// direction of a change made since the last frame.
pub fn animate(ui: &mut egui::Ui, animation: SwitchAnimation, switched: Option<i8>) {
    let ctx = ui.ctx().clone();
    let id = egui::Id::unique("account-switch");
    let now = ctx.input(|input| input.time);
    if let Some(direction) = switched
        && animation != SwitchAnimation::None
    {
        ctx.data_mut(|data| data.insert_temp(id, (now, direction)));
    }
    let Some((start, direction)) = ctx.data(|data| data.get_temp::<(f64, i8)>(id)) else {
        return;
    };
    let t = ((now - start) / DURATION).clamp(0.0, 1.0) as f32;
    let left = (1.0 - t).powi(3);
    let mut transform = egui::emath::TSTransform::IDENTITY;
    if t >= 1.0 {
        ctx.data_mut(|data| data.remove::<(f64, i8)>(id));
    } else {
        ui.multiply_opacity(1.0 - 0.85 * left);
        match animation {
            SwitchAnimation::Slide => {
                transform.translation.x = f32::from(direction) * 90.0 * left;
            }
            SwitchAnimation::Zoom => {
                transform.scaling = 1.0 - 0.06 * left;
                transform.translation =
                    ctx.content_rect().center().to_vec2() * (1.0 - transform.scaling);
            }
            SwitchAnimation::Fade | SwitchAnimation::None => {}
        }
        ctx.request_repaint();
    }
    ctx.set_transform_layer(ui.layer_id(), transform);
}

/// Where the pointer is while files are dragged over the window. Windows
/// sends no pointer moves during a drag, so it is asked directly.
pub fn drag_pointer(ctx: &egui::Context) -> Option<egui::Pos2> {
    #[cfg(all(windows, not(test)))]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut point = POINT::default();
        // SAFETY: `point` is a valid, writable POINT for the whole call.
        if unsafe { GetCursorPos(&mut point) }.is_ok() {
            let origin = ctx.input(|input| input.viewport().inner_rect)?.min;
            let scale = ctx.pixels_per_point();
            return Some(
                egui::pos2(point.x as f32 / scale, point.y as f32 / scale) - origin.to_vec2(),
            );
        }
    }
    ctx.input(|input| input.pointer.latest_pos())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(pressed: bool) -> Event {
        Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn wheel(y: f32, modifiers: Modifiers) -> Event {
        Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, y),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers,
        }
    }

    #[test]
    fn holding_tab_and_turning_the_wheel_switches_and_hides_both() {
        let mut hold = Hold::default();
        let mut events = vec![tab(true)];
        assert_eq!(hold.filter(&mut events, SwitchKey::Tab, true), None);
        assert!(events.is_empty());
        let mut events = vec![wheel(-1.0, Modifiers::NONE)];
        assert_eq!(hold.filter(&mut events, SwitchKey::Tab, true), Some(1));
        assert!(events.is_empty());
        let mut events = vec![tab(false)];
        assert_eq!(hold.filter(&mut events, SwitchKey::Tab, true), None);
        assert!(events.is_empty(), "no Tab reaches egui after a switch");
    }

    #[test]
    fn a_tap_of_tab_is_handed_back() {
        let mut hold = Hold::default();
        let mut events = vec![tab(true), tab(false)];
        assert_eq!(hold.filter(&mut events, SwitchKey::Tab, true), None);
        assert_eq!(events, vec![tab(true), tab(false)]);
    }

    #[test]
    fn nothing_is_taken_when_off_or_unable_to_switch() {
        for (key, can) in [(SwitchKey::Off, true), (SwitchKey::Tab, false)] {
            let mut hold = Hold::default();
            let before = vec![tab(true), wheel(1.0, Modifiers::NONE), tab(false)];
            let mut events = before.clone();
            assert_eq!(hold.filter(&mut events, key, can), None);
            assert_eq!(events, before);
        }
    }

    #[test]
    fn alt_and_wheel_switches_back() {
        let mut events = vec![wheel(1.0, Modifiers::ALT)];
        assert_eq!(
            Hold::default().filter(&mut events, SwitchKey::Alt, true),
            Some(-1)
        );
        assert!(events.is_empty());
    }
}
