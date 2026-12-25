// SPDX-License-Identifier: GPL-3.0-only

//! Fingers that a client knows of.
//!
//! A client that has seen a finger go down waits for it to be lifted. Whenever the compositor
//! stops telling it about the finger it has to say so, or the client may ignore every later touch.

use super::InputBackendId;
use crate::{shell::focus::target::PointerFocusTarget, state::State};
use smithay::{
    backend::input::{InputTime, TouchSlot},
    input::{
        Seat,
        touch::{MotionEvent, TouchDownGrab},
    },
    utils::{Logical, Point},
};
use std::collections::HashMap;

/// The fingers that were passed on, with where they were seen last
pub type ClientTouches = HashMap<TouchSlot, (Seat<State>, Point<f64, Logical>)>;

impl State {
    /// The compositor takes all fingers over, or will not hear of them any more. Everything that
    /// follows one ends, and clients are told that their touches are cancelled.
    pub fn forget_touches(&mut self) {
        self.common.touch_points = 0;
        self.multi_touch_forget();
        self.recents_cancel();
        self.divider_cancel();
        self.edge_swipe_cancel();
        self.loupe_drop();
        self.cancel_client_touches();
    }

    /// Whether a finger that moves may change something the compositor draws, such as a window that
    /// is dragged or a header bar. Clients ask for a frame themselves when they have drawn, and so do
    /// the gestures that take a finger away from them.
    ///
    /// The backend asks this around a movement, which may begin or end a grab.
    pub fn touch_needs_frame(&self) -> bool {
        self.common.shell.read().seats.iter().any(|seat| {
            let draws = seat.get_touch().and_then(|touch| {
                touch.with_grab(|_, grab| {
                    let is_plain = grab.is::<TouchDownGrab<State>>();
                    let focus = grab.start_data().focus.as_ref();
                    !is_plain || focus.is_some_and(|(target, _)| !is_client(target))
                })
            });
            draws == Some(true)
        })
    }

    pub fn cancel_client_touches(&mut self) {
        super::osk::finger_gone();
        let touches = std::mem::take(&mut self.common.client_touches);
        let Some((seat, _)) = touches.values().next().cloned() else {
            return;
        };
        let Some(touch) = seat.get_touch() else {
            return;
        };
        // A grab, for example of a window that is being moved, uses the first one up.
        for _ in 0..2 {
            // Smithay cancels only the touches with an event that is not part of a frame yet.
            for (slot, (_, location)) in &touches {
                let event = MotionEvent {
                    slot: *slot,
                    location: *location,
                    time: InputTime::now(),
                };
                touch.motion(self, None, &event);
            }
            let was_grabbed = touch.is_grabbed();
            touch.cancel(self);
            if !was_grabbed {
                break;
            }
        }
    }

    /// A client of libei is gone. Its fingers are lifted with it.
    pub fn forget_ei_touches(&mut self, source: &InputBackendId) {
        if self.common.touch_source.as_ref() == Some(source) {
            self.common.touch_source = None;
            self.forget_touches();
        }
    }
}

fn is_client(target: &PointerFocusTarget) -> bool {
    match target {
        PointerFocusTarget::WlSurface { .. } | PointerFocusTarget::X11Surface { .. } => true,
        PointerFocusTarget::StackUI(_)
        | PointerFocusTarget::WindowUI(_)
        | PointerFocusTarget::ResizeFork(_)
        | PointerFocusTarget::ZoomUI(_) => false,
    }
}
