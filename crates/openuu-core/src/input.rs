use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{
    ControlMessage, KeyAction, MAX_TEXT_COMMIT_BYTES, MouseButtonKind, PointerMessage,
};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum InputError {
    #[error("active display bounds must have positive width and height")]
    InvalidDisplayBounds,
    #[error("coordinate must be finite")]
    NonFiniteCoordinate,
    #[error("text_commit exceeds max byte length")]
    TextCommitTooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplayRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InjectedAction {
    Move {
        x: f64,
        y: f64,
        dragged_button: Option<MouseButtonKind>,
    },
    Button {
        x: f64,
        y: f64,
        button: MouseButtonKind,
        pressed: bool,
        clicks: Option<u8>,
    },
    Wheel {
        dx: f64,
        dy: f64,
        precise: bool,
        /// Points of the target in one of the unit of `dx` and `dy`, when the controller tells.
        scale: Option<f64>,
    },
    Key {
        key_code: u16,
        modifiers: u64,
        down: bool,
        /// What the controller's keyboard layout types for this key, when it is typing.
        text: Option<String>,
    },
    UnicodeText(String),
}

#[derive(Debug, Default)]
pub struct InputStateTracker {
    pressed_buttons: Vec<MouseButtonKind>,
    pressed_keys: Vec<(u16, u64)>,
    last_x: f64,
    last_y: f64,
}

fn map_to_display(nx: f64, ny: f64, target: &DisplayRect) -> Result<(f64, f64), InputError> {
    if !target.width.is_finite()
        || !target.height.is_finite()
        || target.width <= 0.0
        || target.height <= 0.0
    {
        return Err(InputError::InvalidDisplayBounds);
    }
    if !nx.is_finite() || !ny.is_finite() {
        return Err(InputError::NonFiniteCoordinate);
    }
    let max_x = target.x + (target.width - 1.0).max(0.0);
    let max_y = target.y + (target.height - 1.0).max(0.0);
    let cx = (target.x + nx.clamp(0.0, 1.0) * target.width).min(max_x);
    let cy = (target.y + ny.clamp(0.0, 1.0) * target.height).min(max_y);
    Ok((cx, cy))
}

impl InputStateTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_pointer(
        &mut self,
        msg: &PointerMessage,
        target: &DisplayRect,
    ) -> Result<InjectedAction, InputError> {
        match msg {
            PointerMessage::MouseMove { x, y } => {
                let (cx, cy) = map_to_display(*x, *y, target)?;
                self.last_x = cx;
                self.last_y = cy;
                Ok(InjectedAction::Move {
                    x: cx,
                    y: cy,
                    dragged_button: self.pressed_buttons.last().copied(),
                })
            }
            PointerMessage::Wheel {
                dx,
                dy,
                precise,
                across,
            } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Err(InputError::NonFiniteCoordinate);
                }
                Ok(InjectedAction::Wheel {
                    dx: *dx,
                    dy: *dy,
                    precise: *precise,
                    scale: across.map(|width| target.width / width),
                })
            }
        }
    }

    pub fn apply_control(
        &mut self,
        msg: &ControlMessage,
        target: &DisplayRect,
    ) -> Result<Option<InjectedAction>, InputError> {
        match msg {
            ControlMessage::MouseButton {
                x,
                y,
                button,
                action,
                clicks,
            } => {
                let (cx, cy) = map_to_display(*x, *y, target)?;
                self.last_x = cx;
                self.last_y = cy;
                let pressed = *action == KeyAction::Down;
                if pressed {
                    if !self.pressed_buttons.contains(button) {
                        self.pressed_buttons.push(*button);
                    }
                } else {
                    self.pressed_buttons.retain(|b| b != button);
                }
                Ok(Some(InjectedAction::Button {
                    x: cx,
                    y: cy,
                    button: *button,
                    pressed,
                    clicks: *clicks,
                }))
            }
            ControlMessage::KeyEvent {
                key_code,
                modifiers,
                action,
                text,
            } => {
                let down = *action == KeyAction::Down;
                if down {
                    if !self.pressed_keys.contains(&(*key_code, *modifiers)) {
                        self.pressed_keys.push((*key_code, *modifiers));
                    }
                } else {
                    self.pressed_keys.retain(|&(k, _)| k != *key_code);
                }
                Ok(Some(InjectedAction::Key {
                    key_code: *key_code,
                    modifiers: *modifiers,
                    down,
                    text: text.clone(),
                }))
            }
            ControlMessage::TextCommit { text } => {
                if text.len() > MAX_TEXT_COMMIT_BYTES {
                    return Err(InputError::TextCommitTooLarge);
                }
                Ok(Some(InjectedAction::UnicodeText(text.clone())))
            }
            _ => Ok(None),
        }
    }

    pub fn release_all(&mut self) -> Vec<InjectedAction> {
        let mut actions = Vec::new();
        while let Some(button) = self.pressed_buttons.pop() {
            actions.push(InjectedAction::Button {
                x: self.last_x,
                y: self.last_y,
                button,
                pressed: false,
                clicks: None,
            });
        }
        while let Some((key_code, modifiers)) = self.pressed_keys.pop() {
            actions.push(InjectedAction::Key {
                key_code,
                modifiers,
                down: false,
                text: None,
            });
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_coords_to_active_display_bounds() {
        let mut tracker = InputStateTracker::new();
        let target = DisplayRect {
            x: 1920.0,
            y: 0.0,
            width: 540.0,
            height: 950.0,
        };

        let a0 = tracker
            .apply_pointer(&PointerMessage::MouseMove { x: 0.0, y: 0.0 }, &target)
            .unwrap();
        assert_eq!(
            a0,
            InjectedAction::Move {
                x: 1920.0,
                y: 0.0,
                dragged_button: None,
            }
        );

        let a1 = tracker
            .apply_pointer(&PointerMessage::MouseMove { x: 1.5, y: 1.2 }, &target)
            .unwrap();
        assert_eq!(
            a1,
            InjectedAction::Move {
                x: 2459.0,
                y: 949.0,
                dragged_button: None,
            }
        );
    }

    /// A finger moves the desktop as far as it moves the picture, whatever size the picture is sent in.
    #[test]
    fn a_turn_told_with_the_pictures_width_is_measured_in_the_targets_points() {
        let mut tracker = InputStateTracker::new();
        let target = DisplayRect {
            x: 0.0,
            y: 0.0,
            width: 1512.0,
            height: 982.0,
        };
        let mut scale = |across| {
            let turn = PointerMessage::Wheel {
                dx: 1.0,
                dy: -8.0,
                precise: true,
                across,
            };
            match tracker.apply_pointer(&turn, &target).unwrap() {
                InjectedAction::Wheel {
                    dx,
                    dy,
                    precise,
                    scale,
                } => {
                    assert_eq!((dx, dy, precise), (1.0, -8.0, true));
                    scale
                }
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(scale(Some(1512.0)), Some(1.0));
        assert_eq!(scale(Some(378.0)), Some(4.0));
        assert_eq!(scale(None), None);
    }

    #[test]
    fn disconnect_releases_held_keys_and_buttons() {
        let mut tracker = InputStateTracker::new();
        let target = DisplayRect {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 800.0,
        };

        tracker
            .apply_control(
                &ControlMessage::MouseButton {
                    x: 0.5,
                    y: 0.5,
                    button: MouseButtonKind::Left,
                    action: KeyAction::Down,
                    clicks: None,
                },
                &target,
            )
            .unwrap();
        tracker
            .apply_control(
                &ControlMessage::KeyEvent {
                    key_code: 0x37,
                    modifiers: 0x10_0000,
                    action: KeyAction::Down,
                    text: None,
                },
                &target,
            )
            .unwrap();

        let drag = tracker
            .apply_pointer(&PointerMessage::MouseMove { x: 0.6, y: 0.6 }, &target)
            .unwrap();
        assert_eq!(
            drag,
            InjectedAction::Move {
                x: 600.0,
                y: 480.0,
                dragged_button: Some(MouseButtonKind::Left),
            }
        );

        let double = tracker
            .apply_control(
                &ControlMessage::MouseButton {
                    x: 0.6,
                    y: 0.6,
                    button: MouseButtonKind::Left,
                    action: KeyAction::Down,
                    clicks: Some(2),
                },
                &target,
            )
            .unwrap();
        assert!(matches!(
            double,
            Some(InjectedAction::Button {
                clicks: Some(2),
                ..
            })
        ));

        let released = tracker.release_all();
        assert_eq!(
            released,
            vec![
                InjectedAction::Button {
                    x: 600.0,
                    y: 480.0,
                    button: MouseButtonKind::Left,
                    pressed: false,
                    clicks: None,
                },
                InjectedAction::Key {
                    key_code: 0x37,
                    modifiers: 0x10_0000,
                    down: false,
                    text: None,
                },
            ]
        );
        assert!(tracker.release_all().is_empty());
    }

    #[test]
    fn a_typing_key_takes_its_text_to_the_injector() {
        let mut tracker = InputStateTracker::new();
        let target = DisplayRect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        };
        let press = ControlMessage::KeyEvent {
            key_code: 0x10,
            modifiers: 0,
            action: KeyAction::Down,
            text: Some("z".into()),
        };
        let key = |down, text: Option<&str>| InjectedAction::Key {
            key_code: 0x10,
            modifiers: 0,
            down,
            text: text.map(str::to_owned),
        };
        assert_eq!(
            tracker.apply_control(&press, &target).unwrap(),
            Some(key(true, Some("z")))
        );
        // A release made for a controller that is gone types nothing.
        assert_eq!(tracker.release_all(), vec![key(false, None)]);
    }
}
