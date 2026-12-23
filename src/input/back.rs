// SPDX-License-Identifier: GPL-3.0-only

//! Going back, as with the back gesture of a phone.
//!
//! What is on top is closed first. If there is nothing the application gets a key:
//!
//! - Alt+Left for a normal window. GTK (libadwaita), Qt, the browsers and the COSMIC applications
//!   use it. `XF86Back` is known to fewer: COSMIC Files ignores it. A mouse with a back button
//!   would need a pointer over the right widget.
//! - Escape in a dialog, which has nothing to go back to, and in a fullscreen window, which it
//!   takes out of fullscreen in browsers and video players.

use crate::{
    shell::{SeatExt, focus::target::KeyboardFocusTarget, motion::Style, tablet::is_app},
    state::State,
    wayland::handlers::xdg_shell::PopupGrabData,
};
use calloop::timer::{TimeoutAction, Timer};
use cosmic_comp_config::EdgeSwipeAction;
use smithay::{
    backend::input::{InputTime, KeyState},
    desktop::PopupUngrabStrategy,
    input::{
        Seat,
        keyboard::{FilterResult, Keycode},
    },
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::SERIAL_COUNTER,
    wayland::seat::WaylandFocus,
};
use std::time::Duration;

/// Key codes of the kernel, with the offset that xkb adds
const KEY_ESC: Keycode = Keycode::new(1 + 8);
const KEY_LEFTALT: Keycode = Keycode::new(56 + 8);
const KEY_LEFT: Keycode = Keycode::new(105 + 8);

/// How long the on-screen keyboard has to go away by itself
const KEYBOARD_TIMEOUT: Duration = Duration::from_millis(300);

impl State {
    pub fn go_back(&mut self, seat: &Seat<State>, time: InputTime) {
        let output = seat.active_output();
        let has = |style| {
            let shell = self.common.shell.read();
            shell.motion.has_layer(&output, &[style])
        };
        let config = &self.common.config.cosmic_conf.touch_edge_swipes;
        if has(Style::FromTop) {
            // The action opens and closes it.
            let action = config.top.clone();
            if action == EdgeSwipeAction::None {
                self.press_keys(seat, &[KEY_ESC], time);
            } else {
                self.run_edge_swipe_action(action, seat, time);
            }
        } else if dismiss_popup(seat) {
        } else if has(Style::FromBottom) {
            self.hide_keyboard(seat, &output);
        } else if self.common.shell.read().motion.has_open_recents(&output) {
            self.leave_recents(seat, &output);
        } else if has(Style::Grow) {
            self.run_edge_swipe_action(EdgeSwipeAction::AppLibrary, seat, time);
        } else if has(Style::Shrink) {
            self.run_edge_swipe_action(EdgeSwipeAction::WorkspaceOverview, seat, time);
        } else {
            let keys: &[Keycode] = match seat.get_keyboard().and_then(|k| k.current_focus()) {
                Some(KeyboardFocusTarget::Element(mapped)) if is_app(&mapped.active_window()) => {
                    &[KEY_LEFTALT, KEY_LEFT]
                }
                Some(_) => &[KEY_ESC],
                None => return,
            };
            self.press_keys(seat, keys, time);
        }
    }

    /// Press the keys one after the other and release them. Shortcuts do not see them.
    fn press_keys(&mut self, seat: &Seat<State>, keys: &[Keycode], time: InputTime) {
        let Some(keyboard) = seat.get_keyboard() else {
            return;
        };
        let presses = keys.iter().map(|key| (*key, KeyState::Pressed));
        let releases = keys.iter().rev().map(|key| (*key, KeyState::Released));
        for (key, state) in presses.chain(releases) {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.input(self, key, state, serial, time, |_, _, _| {
                FilterResult::<()>::Forward
            });
        }
    }

    fn hide_keyboard(&mut self, seat: &Seat<State>, output: &Output) {
        if let Some(ei_state) = self.common.dbus_state.ei_state() {
            ei_state.deactivated();
        }
        // That is not enough if the user has opened it by hand.
        let (seat, output) = (seat.clone(), output.clone());
        let _ = self.common.event_loop_handle.insert_source(
            Timer::from_duration(KEYBOARD_TIMEOUT),
            move |_, _, state| {
                let shell = state.common.shell.read();
                let still_there = shell.motion.has_layer(&output, &[Style::FromBottom]);
                drop(shell);
                if still_there {
                    let action = EdgeSwipeAction::Spawn("cosmic-osk hide".into());
                    state.run_edge_swipe_action(action, &seat, InputTime::now());
                }
                TimeoutAction::Drop
            },
        );
    }
}

/// Close the topmost menu or the like. Returns `false` if there is none.
fn dismiss_popup(seat: &Seat<State>) -> bool {
    let Some(data) = seat.user_data().get::<PopupGrabData>() else {
        return false;
    };
    let Some(mut grab) = data.take().filter(|grab| !grab.has_ended()) else {
        return false;
    };
    grab.ungrab(PopupUngrabStrategy::Topmost);
    if !grab.has_ended() {
        data.set(Some(grab));
    }
    true
}

/// A finger went down outside of the open menus: close them all. Returns `true` if the touch did that and is used up.
///
/// Popup grabs of Smithay only see the pointer and the keyboard. A touch of the client that owns the menus is left to it.
pub fn dismiss_popups_outside(seat: &Seat<State>, touched: Option<&WlSurface>) -> bool {
    let Some(data) = seat.user_data().get::<PopupGrabData>() else {
        return false;
    };
    let Some(mut grab) = data.take().filter(|grab| !grab.has_ended()) else {
        return false;
    };
    let owner = grab.current_grab();
    let inside = owner
        .as_ref()
        .and_then(|target| target.wl_surface())
        .zip(touched)
        .is_some_and(|(menu, touched)| menu.id().same_client_as(&touched.id()));
    if inside {
        data.set(Some(grab));
        return false;
    }
    grab.ungrab(PopupUngrabStrategy::All);
    true
}
