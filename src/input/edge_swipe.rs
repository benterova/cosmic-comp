// SPDX-License-Identifier: GPL-3.0-only

//! Touchscreen swipes that start at a screen edge.
//!
//! A finger that lands inside the edge zone is held back from clients until it is clear what it
//! is. Moving inward far enough runs the action configured for that edge. Everything else (a tap,
//! a long press, a drag along the edge) is replayed to the client, so controls at the edge, such
//! as panel buttons, keep working.

use crate::{shell::SeatExt, state::State, utils::prelude::*};
use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use cosmic_comp_config::{EdgeSwipeAction, TouchEdgeSwipeConfig};
use cosmic_settings_config::shortcuts;
use smithay::{
    backend::input::{InputTime, TouchSlot},
    input::{
        Seat,
        touch::{DownEvent, MotionEvent},
    },
    output::Output,
    utils::{Point, Rectangle, SERIAL_COUNTER},
};
use std::time::Duration;

/// How long a finger may rest at the edge before it counts as a normal touch.
const HOLD_TIMEOUT: Duration = Duration::from_millis(250);
/// Movement below this is finger jitter and says nothing about the direction.
const JITTER: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    /// The edge whose zone contains `position`. In a corner the nearest edge wins.
    fn at(position: Point<f64, Global>, output: Rectangle<i32, Global>, zone: f64) -> Option<Edge> {
        let output = output.to_f64();
        let x = position.x - output.loc.x;
        let y = position.y - output.loc.y;
        [
            (Edge::Left, x),
            (Edge::Right, output.size.w - x),
            (Edge::Top, y),
            (Edge::Bottom, output.size.h - y),
        ]
        .into_iter()
        .filter(|(_, distance)| (0.0..zone).contains(distance))
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(edge, _)| edge)
    }

    /// Split a movement into the distance away from the edge and the distance along it.
    fn split(self, from: Point<f64, Global>, to: Point<f64, Global>) -> (f64, f64) {
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        match self {
            Edge::Left => (dx, dy.abs()),
            Edge::Right => (-dx, dy.abs()),
            Edge::Top => (dy, dx.abs()),
            Edge::Bottom => (-dy, dx.abs()),
        }
    }

    fn action(self, config: &TouchEdgeSwipeConfig) -> &EdgeSwipeAction {
        match self {
            Edge::Left => &config.left,
            Edge::Right => &config.right,
            Edge::Top => &config.top,
            Edge::Bottom => &config.bottom,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Not decided yet, keep holding the touch back
    Undecided,
    /// A swipe: run the action
    Swipe,
    /// Not a swipe: hand the touch to the client
    Touch,
}

fn judge(edge: Edge, from: Point<f64, Global>, to: Point<f64, Global>, distance: f64) -> Verdict {
    let (inward, along) = edge.split(from, to);
    if inward.hypot(along) < JITTER {
        Verdict::Undecided
    } else if inward <= along {
        Verdict::Touch
    } else if inward >= distance {
        Verdict::Swipe
    } else {
        Verdict::Undecided
    }
}

/// The finger currently held back, or swallowed after its swipe was recognized.
#[derive(Debug)]
pub struct EdgeSwipe {
    seat: Seat<State>,
    output: Output,
    slot: TouchSlot,
    edge: Edge,
    start: Point<f64, Global>,
    last: Point<f64, Global>,
    /// The action has run; ignore the finger until it is lifted
    done: bool,
    hold_timer: Option<RegistrationToken>,
}

impl State {
    /// Offer a new touch to the edge swipe detection. Returns `true` if it is held back.
    pub fn edge_swipe_down(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        position: Point<f64, Global>,
        slot: TouchSlot,
        time: InputTime,
    ) -> bool {
        if self.common.edge_swipe.is_some() {
            // A second finger makes this a multi-touch gesture, which belongs to the client.
            self.edge_swipe_replay(time);
            return false;
        }

        let config = &self.common.config.cosmic_conf.touch_edge_swipes;
        if !config.enabled || self.common.touch_points > 1 {
            return false;
        }
        let Some(edge) = Edge::at(position, output.geometry(), config.zone as f64) else {
            return false;
        };
        if *edge.action(config) == EdgeSwipeAction::None
            // The lock screen gets every touch unchanged.
            || self.common.shell.read().session_lock.is_some()
            || seat.get_touch().is_some_and(|touch| touch.is_grabbed())
        {
            return false;
        }

        let hold_timer = self
            .common
            .event_loop_handle
            .insert_source(Timer::from_duration(HOLD_TIMEOUT), |_, _, state| {
                if let Some(swipe) = state.common.edge_swipe.as_mut() {
                    // The source is dropped by returning, so there is nothing left to remove.
                    swipe.hold_timer = None;
                }
                state.edge_swipe_replay(InputTime::now());
                TimeoutAction::Drop
            })
            .ok();
        self.common.edge_swipe = Some(EdgeSwipe {
            seat: seat.clone(),
            output: output.clone(),
            slot,
            edge,
            start: position,
            last: position,
            done: false,
            hold_timer,
        });
        true
    }

    /// Returns `true` if the motion belongs to a held back touch and must not reach clients.
    pub fn edge_swipe_motion(
        &mut self,
        slot: TouchSlot,
        position: Point<f64, Global>,
        time: InputTime,
    ) -> bool {
        let distance = self.common.config.cosmic_conf.touch_edge_swipes.distance as f64;
        let Some(swipe) = self
            .common
            .edge_swipe
            .as_mut()
            .filter(|swipe| swipe.slot == slot)
        else {
            return false;
        };
        swipe.last = position;
        if swipe.done {
            return true;
        }

        match judge(swipe.edge, swipe.start, position, distance) {
            Verdict::Undecided => {}
            Verdict::Touch => self.edge_swipe_replay(time),
            Verdict::Swipe => {
                swipe.done = true;
                let (edge, seat) = (swipe.edge, swipe.seat.clone());
                if let Some(token) = swipe.hold_timer.take() {
                    self.common.event_loop_handle.remove(token);
                }
                seat.set_active_output(&swipe.output.clone());
                let action = edge
                    .action(&self.common.config.cosmic_conf.touch_edge_swipes)
                    .clone();
                self.run_edge_swipe_action(action, &seat, time);
            }
        }
        true
    }

    /// Returns `true` if the finger was swallowed by a swipe and clients never saw it.
    pub fn edge_swipe_up(&mut self, slot: TouchSlot, time: InputTime) -> bool {
        match &self.common.edge_swipe {
            Some(swipe) if swipe.slot == slot => {
                if swipe.done {
                    self.common.edge_swipe = None;
                    true
                } else {
                    // A tap: deliver the press now, the caller delivers the release.
                    self.edge_swipe_replay(time);
                    false
                }
            }
            _ => false,
        }
    }

    pub fn edge_swipe_cancel(&mut self) {
        if let Some(token) = self
            .common
            .edge_swipe
            .take()
            .and_then(|swipe| swipe.hold_timer)
        {
            self.common.event_loop_handle.remove(token);
        }
    }

    /// Stop holding the touch back and deliver it to whatever is below it.
    fn edge_swipe_replay(&mut self, time: InputTime) {
        if self
            .common
            .edge_swipe
            .as_ref()
            .is_none_or(|swipe| swipe.done)
        {
            // Nothing held back, or a swipe whose finger is still down and stays swallowed.
            return;
        }
        let swipe = self.common.edge_swipe.take().unwrap();
        if let Some(token) = swipe.hold_timer {
            self.common.event_loop_handle.remove(token);
        }

        let touch = swipe.seat.get_touch().unwrap();
        let serial = SERIAL_COUNTER.next_serial();
        let (under, focus) = {
            let shell = self.common.shell.read();
            (
                State::surface_under(swipe.start, &swipe.output, &shell)
                    .map(|(target, pos)| (target, pos.as_logical())),
                State::element_under(swipe.start, &swipe.output, &shell, &swipe.seat),
            )
        };
        if !touch.is_grabbed()
            && let Some(target) = focus.as_ref()
        {
            crate::shell::Shell::set_focus(self, Some(target), &swipe.seat, Some(serial), false);
        }
        touch.down(
            self,
            under,
            &DownEvent {
                slot: swipe.slot,
                location: swipe.start.as_logical(),
                serial,
                time,
            },
        );
        if swipe.last != swipe.start {
            let under = State::surface_under(swipe.last, &swipe.output, &self.common.shell.read())
                .map(|(target, pos)| (target, pos.as_logical()));
            touch.motion(
                self,
                under,
                &MotionEvent {
                    slot: swipe.slot,
                    location: swipe.last.as_logical(),
                    time,
                },
            );
        }
        touch.frame(self);
    }

    fn run_edge_swipe_action(
        &mut self,
        action: EdgeSwipeAction,
        seat: &Seat<State>,
        time: InputTime,
    ) {
        use shortcuts::{Action, action::System};
        let action = match action {
            EdgeSwipeAction::None => return,
            EdgeSwipeAction::WorkspaceOverview => Action::System(System::WorkspaceOverview),
            EdgeSwipeAction::AppLibrary => Action::System(System::AppLibrary),
            EdgeSwipeAction::Launcher => Action::System(System::Launcher),
            EdgeSwipeAction::NextWorkspace => Action::NextWorkspace,
            EdgeSwipeAction::PreviousWorkspace => Action::PreviousWorkspace,
            EdgeSwipeAction::CloseWindow => Action::Close,
            EdgeSwipeAction::Spawn(command) => Action::Spawn(command),
        };
        self.handle_action(
            crate::config::Action::Shortcut(action),
            &crate::input::InputBackendId::Normal,
            seat,
            SERIAL_COUNTER.next_serial(),
            time,
            shortcuts::Binding::default(),
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    fn output() -> Rectangle<i32, Global> {
        // Not at the origin, to catch code that forgets the output position.
        Rectangle::new(Point::from((100, 50)), Size::from((1280, 800)))
    }
    fn p(x: f64, y: f64) -> Point<f64, Global> {
        Point::from((100.0 + x, 50.0 + y))
    }

    #[test]
    fn finds_the_edge() {
        let at = |x, y| Edge::at(p(x, y), output(), 16.0);
        assert_eq!(at(3.0, 400.0), Some(Edge::Left));
        assert_eq!(at(1277.0, 400.0), Some(Edge::Right));
        assert_eq!(at(640.0, 2.0), Some(Edge::Top));
        assert_eq!(at(640.0, 799.0), Some(Edge::Bottom));
        assert_eq!(at(640.0, 400.0), None);
        assert_eq!(at(16.0, 400.0), None);
        // Corner: 2 px from the left, 10 px from the top
        assert_eq!(at(2.0, 10.0), Some(Edge::Left));
    }

    #[test]
    fn swipe_must_go_inward_and_far_enough() {
        let start = p(640.0, 798.0);
        let judge = |x, y| judge(Edge::Bottom, start, p(x, y), 60.0);
        assert_eq!(judge(642.0, 795.0), Verdict::Undecided);
        assert_eq!(judge(645.0, 760.0), Verdict::Undecided);
        assert_eq!(judge(650.0, 735.0), Verdict::Swipe);
        // Along the edge, for example dragging in a dock
        assert_eq!(judge(700.0, 790.0), Verdict::Touch);
    }

    #[test]
    fn every_edge_swipes_away_from_itself() {
        for (edge, from, inward) in [
            (Edge::Left, p(2.0, 400.0), p(90.0, 400.0)),
            (Edge::Right, p(1278.0, 400.0), p(1190.0, 400.0)),
            (Edge::Top, p(640.0, 2.0), p(640.0, 90.0)),
            (Edge::Bottom, p(640.0, 798.0), p(640.0, 710.0)),
        ] {
            assert_eq!(judge(edge, from, inward, 60.0), Verdict::Swipe, "{edge:?}");
            assert_eq!(judge(edge, inward, from, 60.0), Verdict::Touch, "{edge:?}");
        }
    }
}
