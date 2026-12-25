// SPDX-License-Identifier: GPL-3.0-only

//! Touches and clicks in the row of open applications, and opening and leaving it.
//!
//! The row follows the finger from the first pixel, sideways as well as when a card is moved up
//! and out. A tap opens an application; beside the cards it goes to the home screen, like a swipe
//! up there or from the bottom edge.

use super::swipe_up::SwipeUp;
use crate::{
    fl,
    shell::{
        CosmicSurface, SeatExt,
        element::gesture::{AppLabel, EmptyText, RowButton},
        focus::target::KeyboardFocusTarget,
        home,
        motion::CLIENT_TIMEOUT,
        recents::{Buttons, Card, Hit},
        tablet::{self, BAR_HEIGHT},
    },
    state::State,
    utils::prelude::*,
};
use calloop::timer::{TimeoutAction, Timer};
use cosmic_comp_config::EdgeSwipeAction;
use smithay::{
    backend::input::{InputTime, TouchSlot},
    desktop::{WindowSurfaceType, layer_map_for_output},
    input::Seat,
    output::Output,
    utils::{IsAlive, Logical, Point},
    wayland::shell::wlr_layer::Layer,
};
use std::time::{Duration, Instant};

/// A finger has decided on a direction after this many pixels.
const AXIS_DISTANCE: f64 = 8.0;
/// A finger on the button that separates two applications may slip this far and still means it.
const SLIP_DISTANCE: f64 = 32.0;
/// A swipe up beside the cards goes home when it is this long (part of the output height) or this
/// fast (pixels per second).
const HOME_DISTANCE: f64 = 0.12;
const HOME_SPEED: f64 = 400.0;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Follows {
    /// Not known yet. `stopped` is set if the finger has stopped a moving row.
    Nothing { stopped: bool },
    /// The row, which was at this position
    Row(f64),
    /// The card that was hit
    Card,
    /// All of it
    All,
}

/// The finger or the pressed mouse button in the row
#[derive(Debug)]
pub struct RecentsTouch {
    seat: Seat<State>,
    output: Output,
    /// `None` for the mouse
    slot: Option<TouchSlot>,
    start: Point<f64, Global>,
    last: Point<f64, Global>,
    hit: Hit,
    /// The window of the card that was hit, or of the half of it. Its index changes when another
    /// card goes.
    window: Option<CosmicSurface>,
    follows: Follows,
    /// Only for its speed
    speed: SwipeUp,
}

impl State {
    /// Open the row with the applications of `output`, or leave it if it is open already.
    pub fn toggle_recents(&mut self, seat: &Seat<State>, output: &Output) {
        if self.common.shell.read().motion.has_open_recents(output) {
            self.leave_recents(seat, output);
        } else {
            self.open_recents(seat, output, (0.0, 0.0));
        }
    }

    /// `velocity` is that of the finger that opens it, to the right and upwards in logical pixels
    /// per second.
    pub fn open_recents(&mut self, seat: &Seat<State>, output: &Output, velocity: (f64, f64)) {
        let evlh = self.common.event_loop_handle.clone();
        let mut shell = self.common.shell.write();
        if shell.session_lock.is_some() {
            return;
        }
        let theme = shell.theme().clone();
        let (windows, current) = shell.apps_on(output, seat);
        let cards = windows
            .into_iter()
            .filter_map(|window| {
                let page = shell.page(&window, output, 0)?;
                let label = AppLabel::for_app(
                    &window.app_id(),
                    window.title(),
                    output,
                    evlh.clone(),
                    theme.clone(),
                );
                let partner = shell.split_partner(&window).map(|partner| {
                    let label = AppLabel::for_app(
                        &partner.app_id(),
                        partner.title(),
                        output,
                        evlh.clone(),
                        theme.clone(),
                    );
                    (partner, label)
                });
                let waits = shell.awaits_full_size(&window);
                Some(Card::new(window, page, label, partner).awaiting(waits))
            })
            .collect::<Vec<_>>();
        let current = current.and_then(|c| cards.iter().position(|card| card.window == c));
        let button = |label| RowButton::new(label, output, evlh.clone(), theme.clone());
        let buttons = Buttons {
            clear_all: button(fl!("recents-clear-all")),
            split_screen: button(fl!("recents-split-screen")),
            separate: button(fl!("recents-separate")),
            choose_second: button(fl!("recents-choose-second")),
        };
        let empty = EmptyText::no_apps(output, evlh, theme);
        shell.hide_windows(output);
        shell
            .motion
            .show_recents(output, cards, current, velocity, (buttons, empty));
        drop(shell);
        // Nothing in it takes keys, and what is below must not get them.
        Shell::set_focus(self, None, seat, None, false);
        self.backend.schedule_render(output);
    }

    /// Go back to the application that was on screen, or to the home screen.
    pub fn leave_recents(&mut self, seat: &Seat<State>, output: &Output) {
        let shell = self.common.shell.read();
        let origin = shell
            .motion
            .recents_on(output)
            .and_then(|recents| recents.origin())
            .filter(|window| window.alive() && shell.window_place(window).is_some())
            .cloned();
        drop(shell);
        match origin {
            Some(window) => self.open_app(&window, seat, output),
            None => self.recents_home(seat, output, 0.0),
        }
    }

    /// Go to the home screen. Without one, the last application comes back.
    pub fn recents_home(&mut self, seat: &Seat<State>, output: &Output, velocity: f64) {
        if !home::exists(output) {
            let shell = self.common.shell.read();
            let window = shell.motion.recents_on(output).and_then(|recents| {
                let origin = recents.origin().filter(|window| window.alive());
                origin.or_else(|| recents.windows().next()).cloned()
            });
            drop(shell);
            if let Some(window) = window {
                self.open_app(&window, seat, output);
                return;
            }
        }
        let mut shell = self.common.shell.write();
        shell.hide_windows(output);
        if let Some(recents) = shell.motion.open_recents(output) {
            recents.leave(velocity, Instant::now());
        }
        shell.motion.redraw();
        let focus = shell.home_focus(output);
        drop(shell);
        Shell::set_focus(self, focus.as_ref(), seat, None, false);
        self.reset_home(output);
        self.backend.schedule_render(output);
    }

    /// The home screen shows up as the user expects it, whatever was open on it before.
    pub fn reset_home(&mut self, output: &Output) {
        if home::exists(output) {
            self.spawn_command(home::RESET.into());
        }
    }

    /// Bring `window` to the screen, from whichever workspace it is on.
    pub fn open_app(&mut self, window: &CosmicSurface, seat: &Seat<State>, output: &Output) {
        let mut shell = self.common.shell.write();
        let handle = shell
            .workspaces
            .spaces()
            .find(|workspace| workspace.window_place(window).is_some())
            .map(|workspace| workspace.handle);
        if let Some(handle) = handle {
            let mut workspace_state = self.common.workspace_state.update();
            shell.activate_at_once(output, &handle, &mut workspace_state);
        }
        let target = match shell.element_for_surface(window) {
            Some(mapped) => KeyboardFocusTarget::Element(mapped.clone()),
            None => KeyboardFocusTarget::Fullscreen(window.clone()),
        };
        drop(shell);
        Shell::set_focus(self, Some(&target), seat, None, false);
        self.backend.schedule_render(output);
    }

    /// Offer a press to the row. Returns `true` if it belongs to it.
    pub fn recents_down(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        position: Point<f64, Global>,
        slot: Option<TouchSlot>,
        time: InputTime,
    ) -> bool {
        if (self.common.recents_touch.as_ref()).is_some_and(|touch| touch.slot == slot) {
            // It was never seen to be lifted.
            self.recents_cancel();
        }
        let now = Instant::now();
        let mut shell = self.common.shell.write();
        let config = &self.common.config.cosmic_conf.touch_edge_swipes;
        let geometry = output.geometry().to_f64();
        let point = (position - geometry.loc).as_logical();
        if shell.session_lock.is_some() || is_covered(output, point) {
            return false;
        }
        let zone = config.zone as f64;
        let at_side = |distance: f64, action: &EdgeSwipeAction| {
            slot.is_some() && config.enabled && distance < zone && *action != EdgeSwipeAction::None
        };
        let Some(recents) = shell.motion.open_recents(output) else {
            return false;
        };
        if at_side(point.x, &config.left)
            || at_side(geometry.size.w - point.x, &config.right)
            || at_side(point.y, &config.top)
        {
            return false;
        }
        if self.common.recents_touch.is_some() {
            // One finger is enough, but no other one gets through to what is below.
            return true;
        }
        // Nothing is hit through the gesture bar, where a finger slides or goes up.
        let hit = if point.y >= geometry.size.h - BAR_HEIGHT as f64 {
            Hit::Bar
        } else {
            recents.hit(point, now)
        };
        // The button stands for the card that is on its way to the middle.
        let stopped = recents.is_scrolling(now) && hit != Hit::Separate;
        let window = match hit {
            Hit::Card(idx) => recents.window_at(idx, point, now).cloned(),
            _ => None,
        };
        if stopped {
            recents.hold(now);
        }
        drop(shell);
        seat.set_active_output(output);
        self.common.recents_touch = Some(RecentsTouch {
            seat: seat.clone(),
            output: output.clone(),
            slot,
            start: position,
            last: position,
            hit,
            window,
            follows: Follows::Nothing { stopped },
            speed: SwipeUp::new(position, time),
        });
        true
    }

    /// The same for several fingers, which mean all of the row wherever they are. `position` is
    /// their middle. Returns `false` if the row is not open.
    pub fn recents_fingers_down(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        position: Point<f64, Global>,
        slot: TouchSlot,
        time: InputTime,
    ) -> bool {
        if !self.common.shell.read().motion.has_open_recents(output) {
            return false;
        }
        self.common.recents_touch = Some(RecentsTouch {
            seat: seat.clone(),
            output: output.clone(),
            slot: Some(slot),
            start: position,
            last: position,
            hit: Hit::Bar,
            window: None,
            follows: Follows::Nothing { stopped: false },
            speed: SwipeUp::new(position, time),
        });
        true
    }

    /// One of several fingers is lifted.
    pub fn recents_finger_lifted(&mut self, time: InputTime) {
        if let Some(touch) = self.common.recents_touch.as_mut() {
            touch.speed.finger_lifted(time);
        }
    }

    /// Returns `true` if the motion belongs to the row.
    pub fn recents_motion(
        &mut self,
        slot: Option<TouchSlot>,
        position: Point<f64, Global>,
        time: InputTime,
    ) -> bool {
        let Some(touch) = self
            .common
            .recents_touch
            .as_mut()
            .filter(|touch| touch.slot == slot)
        else {
            return false;
        };
        touch.last = position;
        touch.speed.add(time, position, false);
        let mut shell = self.common.shell.write();
        let Some(recents) = shell.motion.open_recents(&touch.output) else {
            return true;
        };
        let (dx, dy) = (position.x - touch.start.x, position.y - touch.start.y);
        let decides = match touch.hit {
            Hit::Separate => SLIP_DISTANCE,
            _ => AXIS_DISTANCE,
        };
        if matches!(touch.follows, Follows::Nothing { .. }) && dx.hypot(dy) >= decides {
            touch.follows = match touch.hit {
                _ if dx.abs() >= dy.abs() => Follows::Row(recents.hold(Instant::now())),
                Hit::Card(_) => Follows::Card,
                _ => Follows::All,
            };
            if !matches!(touch.follows, Follows::Row(_)) {
                recents.settle(Instant::now());
            }
            // Without the way until here, so that nothing jumps
            touch.start = position;
        }
        let (dx, dy) = (position.x - touch.start.x, position.y - touch.start.y);
        match touch.follows {
            Follows::Nothing { .. } => return true,
            Follows::Row(start) => recents.scroll(start, dx),
            Follows::Card => {
                if let Some(window) = &touch.window {
                    recents.lift(window, dy);
                }
            }
            Follows::All => recents.raise(dy),
        }
        shell.motion.redraw();
        drop(shell);
        self.backend.schedule_render(&touch.output);
        true
    }

    /// Returns `true` if the release belongs to the row.
    pub fn recents_up(&mut self, slot: Option<TouchSlot>, time: InputTime) -> bool {
        let Some(touch) = self
            .common
            .recents_touch
            .take_if(|touch| touch.slot == slot)
        else {
            return false;
        };
        let now = Instant::now();
        let (sideways, upwards) = touch.speed.release_speed(time);
        let (sideways, upwards) = (sideways * 1000.0, upwards * 1000.0);
        let (seat, output) = (touch.seat, touch.output);
        let mut shell = self.common.shell.write();
        let Some(recents) = shell.motion.open_recents(&output) else {
            return true;
        };
        let mut closing = Vec::new();
        let mut open = None;
        let mut pair = None;
        let mut goes_home = None;
        let mut separates = false;
        match (touch.follows, touch.hit) {
            (Follows::Nothing { stopped: true }, _) => recents.release(0.0, now),
            (Follows::Nothing { .. }, Hit::Card(_)) => {
                let window = touch.window.filter(|w| recents.index_of(w).is_some());
                match recents.stop_choosing(now) {
                    Some(first) => {
                        pair = window.filter(|second| *second != first).map(|w| (first, w));
                    }
                    None => open = window,
                }
            }
            (Follows::Nothing { .. }, Hit::ClearAll) => {
                closing.extend(recents.windows().cloned());
                recents.close_all(now);
            }
            (Follows::Nothing { .. }, Hit::SplitScreen) => recents.choose_second(now),
            (Follows::Nothing { .. }, Hit::Separate) => separates = true,
            (Follows::Nothing { .. }, Hit::Bar) => {}
            // Beside the cards, or the text that says to choose one
            (Follows::Nothing { .. }, _) if recents.stop_choosing(now).is_some() => {}
            (Follows::Nothing { .. }, Hit::Choosing) => {}
            (Follows::Nothing { .. }, _) => goes_home = Some(0.0),
            (Follows::Row(_), _) => recents.release(sideways, now),
            (Follows::Card, _) => {
                if let Some(window) = touch.window
                    && recents.drop(&window, upwards, now)
                {
                    closing.push(window);
                }
            }
            (Follows::All, _) => {
                let way = (touch.start.y - touch.last.y) / output.geometry().size.h as f64;
                if way > 0.0 && upwards > HOME_SPEED || way > HOME_DISTANCE && upwards > -HOME_SPEED
                {
                    goes_home = Some(upwards);
                } else {
                    recents.lower(upwards, now);
                }
            }
        }
        shell.motion.redraw();
        drop(shell);
        if separates {
            self.separate_recents(&output);
        }
        if let Some((first, second)) = &pair {
            self.split_screen(&seat, &output, [first, second]);
        }
        if !closing.is_empty() {
            for window in closing {
                window.close();
            }
            self.watch_closing(&output);
        }
        if let Some(window) = open {
            self.open_app(&window, &seat, &output);
        }
        if let Some(velocity) = goes_home {
            self.recents_home(&seat, &output, velocity);
        }
        self.backend.schedule_render(&output);
        true
    }

    pub fn recents_cancel(&mut self) {
        let Some(touch) = self.common.recents_touch.take() else {
            return;
        };
        let now = Instant::now();
        let mut shell = self.common.shell.write();
        if let Some(recents) = shell.motion.open_recents(&touch.output) {
            match touch.follows {
                Follows::Row(_) | Follows::Nothing { .. } => recents.release(0.0, now),
                Follows::Card => {
                    if let Some(window) = &touch.window {
                        recents.lower_card(window, now);
                    }
                }
                Follows::All => recents.lower(0.0, now),
            }
        }
        shell.motion.redraw();
        drop(shell);
        self.backend.schedule_render(&touch.output);
    }

    /// The wheel or two fingers on a touchpad move the row by `distance` pixels. Returns `true` if
    /// it is open.
    pub fn recents_axis(&mut self, seat: &Seat<State>, distance: f64, steps: bool) -> bool {
        let now = Instant::now();
        let output = &seat.active_output();
        let position = seat.get_pointer().unwrap().current_location().as_global();
        if is_covered(
            output,
            (position - output.geometry().loc.to_f64()).as_logical(),
        ) {
            return false;
        }
        let mut shell = self.common.shell.write();
        let Some(recents) = shell.motion.open_recents(output) else {
            return false;
        };
        if steps {
            recents.step(distance.signum(), now);
        } else if distance != 0.0 {
            let start = recents.hold(now);
            recents.scroll(start, distance);
        } else {
            // The fingers are gone.
            recents.release(0.0, now);
        }
        shell.motion.redraw();
        drop(shell);
        self.backend.schedule_render(output);
        true
    }

    /// Look again when a window that was asked to close should be gone.
    fn watch_closing(&self, output: &Output) {
        self.look_again(output, CLIENT_TIMEOUT + Duration::from_millis(50));
    }

    /// Nothing else may wake the event loop when a window is gone and the row rests.
    fn look_again(&self, output: &Output, after: Duration) {
        let output = output.clone();
        let _ = self.common.event_loop_handle.insert_source(
            Timer::from_duration(after),
            move |_, _, state| {
                state.common.shell.read().motion.redraw();
                state.backend.schedule_render(&output);
                TimeoutAction::Drop
            },
        );
    }

    /// Keep the row in step with the windows. When the last one is gone, so is the row.
    pub fn refresh_recents(&mut self) {
        if !tablet::motion() {
            return;
        }
        let mut shell = self.common.shell.write();
        let Some(output) = shell.motion.recents_output() else {
            return;
        };
        let places = shell
            .motion
            .recents_on(&output)
            .into_iter()
            .flat_map(|recents| recents.windows())
            .filter(|window| window.alive() && shell.window_place(window).is_some())
            .cloned()
            .collect::<Vec<_>>();
        let partners = (places.iter())
            .filter_map(|window| Some((window.clone(), shell.split_partner(window)?)))
            .collect::<Vec<_>>();
        let Some(recents) = shell.motion.open_recents(&output) else {
            // An application that opens may still be about to fill the output.
            let draws = shell.update_recents_pages(&output);
            drop(shell);
            if draws {
                self.backend.schedule_render(&output);
            }
            return;
        };
        let was_empty = recents.is_empty();
        let changed = recents.update(
            |window| places.contains(window),
            |window| {
                let pair = partners.iter().find(|(first, _)| first == window);
                pair.map(|(_, second)| second.clone())
            },
            Instant::now(),
        );
        let is_over = !was_empty && recents.is_empty();
        let waits = recents.has_gone_cards();
        let touched = (self.common.recents_touch.as_ref()).and_then(|touch| touch.window.as_ref());
        let lost_touch = touched.is_some_and(|window| recents.index_of(window).is_none());
        if changed {
            shell.motion.redraw();
        }
        let draws = shell.update_recents_pages(&output);
        let seat = shell.seats.last_active().clone();
        drop(shell);
        if changed {
            // The card under the finger has gone. A finger that moves the row goes on.
            if lost_touch
                && (self.common.recents_touch.as_ref())
                    .is_some_and(|touch| !matches!(touch.follows, Follows::Row(_)))
            {
                self.recents_cancel();
            }
            self.backend.schedule_render(&output);
        }
        if draws {
            self.backend.schedule_render(&output);
        }
        if waits {
            self.look_again(&output, Duration::from_millis(100));
        }
        if is_over {
            self.recents_home(&seat, &output, 0.0);
        }
    }
}

/// Whether a surface of the shell is above the row at this point, for example the panel.
pub fn is_covered(output: &Output, point: Point<f64, Logical>) -> bool {
    let map = layer_map_for_output(output);
    [Layer::Overlay, Layer::Top].into_iter().any(|layer| {
        map.layers_on(layer).any(|surface| {
            map.layer_geometry(surface).is_some_and(|geometry| {
                surface
                    .surface_under(point - geometry.loc.to_f64(), WindowSurfaceType::ALL)
                    .is_some()
            })
        })
    })
}
