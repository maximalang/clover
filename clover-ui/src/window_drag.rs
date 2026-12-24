//! Pointer-only threshold latch. Native movement owns the gesture after StartDrag.
#[derive(Default, Debug)]
pub(crate) struct WindowDrag {
    pending: bool,
    consumed: bool,
    press_inside_panel: bool,
}
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct DragAction {
    pub start: bool,
    pub consume: bool,
}
pub(crate) fn draggable_press(
    has_point: bool,
    inside_panel: bool,
    over_control: bool,
    slider_active: bool,
    zooming: bool,
) -> bool {
    has_point && !inside_panel && !over_control && !slider_active && !zooming
}
impl WindowDrag {
    pub fn arm(&mut self, eligible: bool, inside_panel: bool) {
        self.pending = eligible;
        self.press_inside_panel = inside_panel;
    }
    pub const fn press_inside_panel(&self) -> bool {
        self.press_inside_panel
    }
    pub const fn is_armed(&self) -> bool {
        self.pending
    }
    /// Run before drawing. The renderer arms a new press after hit testing its
    /// current geometry. A fresh press also clears an OS-captured prior release.
    pub fn advance(
        &mut self,
        pressed: bool,
        down: bool,
        threshold: bool,
        allowed: bool,
    ) -> DragAction {
        if pressed {
            *self = Self::default();
            return DragAction::default();
        }
        let start = self.pending && down && threshold && allowed;
        if self.pending && (start || !down || !allowed) {
            self.pending = false;
            self.consumed |= start || !allowed;
        }
        let consume = self.consumed;
        if !down {
            self.consumed = false;
        }
        DragAction { start, consume }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_free_window_point_arms() {
        assert!(draggable_press(true, false, false, false, false));
        for (point, panel, control, slider, zoom) in [
            (false, false, false, false, false),
            (true, true, false, false, false),
            (true, false, true, false, false),
            (true, false, false, true, false),
            (true, false, false, false, true),
        ] {
            assert!(!draggable_press(point, panel, control, slider, zoom));
        }
    }
    #[test]
    fn outside_click_remains_a_click_without_a_drag() {
        let mut drag = WindowDrag::default();
        assert_eq!(drag.advance(true, true, false, true), DragAction::default());
        drag.arm(true, false);
        assert_eq!(
            drag.advance(false, true, false, true),
            DragAction::default()
        );
        assert_eq!(
            drag.advance(false, false, false, true),
            DragAction::default()
        );
        assert!(!drag.is_armed());
    }
    #[test]
    fn settings_can_close_and_same_held_gesture_starts_native_drag_once() {
        let mut drag = WindowDrag::default();
        drag.advance(true, true, false, true);
        drag.arm(true, false);
        assert_eq!(
            drag.advance(false, true, true, true),
            DragAction {
                start: true,
                consume: true
            }
        );
        assert_eq!(
            drag.advance(false, true, true, true),
            DragAction {
                start: false,
                consume: true
            }
        );
        // Suppress release even if egui calls it a click at its wider threshold.
        assert_eq!(
            drag.advance(false, false, false, true),
            DragAction {
                start: false,
                consume: true
            }
        );
        assert_eq!(
            drag.advance(false, false, false, true),
            DragAction::default()
        );
    }
    #[test]
    fn slider_panel_and_control_presses_cannot_turn_into_window_drag() {
        let mut drag = WindowDrag::default();
        for eligible in [false, false, false] {
            drag.advance(true, true, false, true);
            drag.arm(eligible, false);
            assert_eq!(drag.advance(false, true, true, true), DragAction::default());
            assert_eq!(
                drag.advance(false, false, false, true),
                DragAction::default()
            );
        }
    }
    #[test]
    fn focus_loss_scroll_or_zoom_cancels_pending_drag_and_consumes_release() {
        let mut drag = WindowDrag::default();
        drag.advance(true, true, false, true);
        drag.arm(true, false);
        assert_eq!(
            drag.advance(false, true, true, false),
            DragAction {
                start: false,
                consume: true
            }
        );
        assert_eq!(
            drag.advance(false, true, true, true),
            DragAction {
                start: false,
                consume: true
            }
        );
        assert_eq!(
            drag.advance(false, false, false, true),
            DragAction {
                start: false,
                consume: true
            }
        );
    }
    #[test]
    fn fresh_press_after_os_captured_release_rearms_normally() {
        let mut drag = WindowDrag::default();
        drag.advance(true, true, false, true);
        drag.arm(true, false);
        assert!(drag.advance(false, true, true, true).start);
        assert_eq!(drag.advance(true, true, false, true), DragAction::default());
        drag.arm(true, false);
        assert!(drag.advance(false, true, true, true).start);
    }
    #[test]
    fn press_inside_panel_remains_inside_for_outside_release_dismissal() {
        let mut drag = WindowDrag::default();
        drag.advance(true, true, false, true);
        drag.arm(false, true);
        assert_eq!(
            drag.advance(false, false, false, true),
            DragAction::default()
        );
        assert!(drag.press_inside_panel());
        drag.advance(true, true, false, true);
        drag.arm(true, false);
        assert!(!drag.press_inside_panel());
    }
}
