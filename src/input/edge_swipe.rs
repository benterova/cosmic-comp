// SPDX-License-Identifier: GPL-3.0-only

//! Touchscreen swipes that start at a screen edge.
//!
//! A finger that lands inside the edge zone is held back from clients until it is clear what it
//! is. Moving inward far enough runs the action configured for that edge. Everything else (a tap,
//! a long press, a drag along the edge) is replayed to the client, so controls at the edge, such
//! as panel buttons, keep working.
//!
//! In tablet mode, what opens follows the finger: a sheet from the top, or the application on
//! screen, which gives way to the home screen or the workspace overview. See [`swipe_up`] for what
//! a finger from the bottom edge does.
//!
//! [`swipe_up`]: super::swipe_up

use super::swipe_up::{LIFTING, SwipeUp, Target, tuning};
use crate::{
    backend::render::gesture_bar::shows_fullscreen,
    shell::{
        SeatExt,
        element::gesture::BackArrow,
        home,
        motion::{CLIENT_TIMEOUT, Style},
        tablet::{self, BAR_HEIGHT},
    },
    state::State,
    utils::prelude::*,
};
use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use cosmic_comp_config::{EdgeSwipeAction, TouchEdgeSwipeConfig};
use cosmic_settings_config::shortcuts;
use smithay::{
    desktop::layer_map_for_output,
    backend::input::{InputTime, TouchSlot},
    input::{
        Seat,
        touch::{DownEvent, MotionEvent, UpEvent},
    },
    output::Output,
    utils::{Point, Rectangle, SERIAL_COUNTER},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use tracing::info;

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
    /// `bottom_zone` is the width of the zone at the bottom, `zone` that of the others.
    fn at(
        position: Point<f64, Global>,
        output: Rectangle<i32, Global>,
        zone: f64,
        top_zone: f64,
        bottom_zone: f64,
    ) -> Option<Edge> {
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
        .filter(|(edge, distance)| {
            let zone = match edge {
                Edge::Bottom => bottom_zone,
                Edge::Top => top_zone,
                _ => zone,
            };
            (0.0..zone).contains(distance)
        })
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

/// How far to move inward until something starts to follow the finger.
const TRACKING_DISTANCE: f64 = 24.0;
/// The same at the top edge, where nothing scrolls below the finger
const TOP_DISTANCE: f64 = 14.0;
/// Smallest zone at the top edge. A quick finger is first seen well inside the screen. With a panel
/// at the top the whole panel is the zone: a tap there still reaches it.
const TOP_ZONE: f64 = 28.0;
/// The panel at the top has a long press, but no use for a finger that rests less than that.
const TOP_HOLD_TIMEOUT: Duration = Duration::from_millis(450);
/// At the top a finger may go this much further sideways than down. Thumbs move in an arc.
const TOP_SLANT: f64 = 2.0;
/// A finger that goes sideways first may still turn down within this distance.
const TOP_SIDEWAYS: f64 = 48.0;
/// The speed is measured over this time. A finger that rests longer has none.
const VELOCITY_WINDOW: Duration = Duration::from_millis(80);
/// The finger is taken to go on for so many seconds when it is lifted.
const LOOKAHEAD: f64 = 0.15;
/// A pinch goes home when the application has lost this part of its size.
const PINCH: f64 = 0.2;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Follows {
    /// A sheet from the top
    Sheet,
    /// The sheet from the top on its way out. If its client has closed it already, this has how far
    /// the finger has been up, as a part of the output height.
    Closing { gone: Option<f64> },
    /// The application on screen, which gets out of the way. It is in its place with the finger
    /// at `start`.
    App { start: f64 },
    /// The application on screen, which gets smaller between several fingers
    Pinch,
    /// What the home screen makes of it, because it is there already. If it has got the finger, it
    /// is `with_client`: it pulls up the sheet with all applications.
    Home { with_client: bool },
    /// The arrow at the left or the right edge
    Back,
    /// The application on screen and those beside it. With the finger at `start` the first one
    /// was `offset` pages away from its place, and there is one on the `left` and on the `right`.
    Pages {
        start: f64,
        offset: f64,
        left: bool,
        right: bool,
    },
}

/// What follows the finger, and how fast it goes.
#[derive(Debug)]
struct Tracking {
    follows: Follows,
    /// Time and distance from the edge as a part of the output height, how far the application on
    /// screen has moved to the right as a part of its width, or for the arrow which part of the
    /// configured distance the finger has moved inward
    samples: VecDeque<(Instant, f64)>,
    /// Whether letting go of the arrow goes back
    armed: bool,
    /// When the first of several fingers was lifted, and the speed then
    lifted: Option<(Instant, f64)>,
}

impl Tracking {
    fn new(follows: Follows) -> Self {
        Tracking {
            follows,
            samples: VecDeque::new(),
            armed: false,
            lifted: None,
        }
    }

    fn add(&mut self, now: Instant, distance: f64) {
        self.samples.push_back((now, distance));
        while self.samples.len() > 2 && now - self.samples[0].0 > VELOCITY_WINDOW {
            self.samples.pop_front();
        }
    }

    fn distance(&self) -> f64 {
        self.samples.back().map_or(0.0, |(_, distance)| *distance)
    }

    /// In the unit of the distance per second
    fn velocity(&self, now: Instant) -> f64 {
        if let Some((then, velocity)) = self.lifted
            && now.saturating_duration_since(then).as_secs_f64() * 1000.0 <= LIFTING
        {
            return velocity;
        }
        let (Some((start, from)), Some((end, to))) = (self.samples.front(), self.samples.back())
        else {
            return 0.0;
        };
        if now - *end > VELOCITY_WINDOW || end == start {
            return 0.0;
        }
        // Not below one frame, to not divide by next to nothing
        (to - from) / (*end - *start).as_secs_f64().max(0.016)
    }

    /// Whether the swipe goes through: where the finger would get in a moment decides.
    fn goes_through(&self, now: Instant) -> bool {
        self.distance() + LOOKAHEAD * self.velocity(now) > 0.12
    }

    /// One of several fingers is lifted. The others may follow at once.
    fn finger_lifted(&mut self, now: Instant) {
        let is_old = |(then, _): (Instant, f64)| {
            now.saturating_duration_since(then).as_secs_f64() * 1000.0 > LIFTING
        };
        if self.lifted.is_none_or(is_old) {
            self.lifted = None;
            self.lifted = Some((now, self.velocity(now)));
        }
    }

    /// Whether a pinch goes home.
    fn pinches(&self, now: Instant) -> bool {
        self.distance() + LOOKAHEAD * self.velocity(now) > PINCH
    }

    /// Whether the sheet that the finger pushes out goes away. One whose client has closed it
    /// comes back only if the finger has turned back.
    fn closes(&self, gone: Option<f64>, now: Instant) -> bool {
        let ahead = self.distance() + LOOKAHEAD * self.velocity(now);
        match gone {
            None => ahead > 0.12,
            // The finger may tremble in a tap that closes it.
            Some(farthest) => self.distance() > farthest - 0.03 || ahead > farthest - 0.06,
        }
    }

    /// Whether letting go now goes back. Turning around takes it back.
    fn goes_back(&self, now: Instant) -> bool {
        let velocity = self.velocity(now);
        velocity > -2.0 && self.distance() + LOOKAHEAD * velocity >= 1.0
    }
}

/// Long enough to be felt, too short to be heard
const TICK: Duration = Duration::from_millis(12);

/// What is above the gesture bar
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarArea {
    Alone,
    /// The keys of the bottom row must not lose touches to the bar
    BelowKeyboard,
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
    } else if edge == Edge::Top
        && inward > -2.0 * JITTER
        && inward * TOP_SLANT <= along
        && along < TOP_SIDEWAYS
    {
        Verdict::Undecided
    } else if inward * if edge == Edge::Top { TOP_SLANT } else { 1.0 } <= along {
        Verdict::Touch
    } else if inward >= distance {
        Verdict::Swipe
    } else {
        Verdict::Undecided
    }
}

/// Where the application on screen is if the finger has moved it by `offset` pages. Without one to
/// go to it gives way only a little.
fn page_offset(offset: f64, left: bool, right: bool) -> f64 {
    if (offset > 0.0 && left) || (offset < 0.0 && right) {
        offset.clamp(-1.0, 1.0)
    } else {
        0.12 * (1.0 - (-2.0 * offset.abs()).exp()) * offset.signum()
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
    /// It started on the gesture bar, where no client gets touches
    in_bar: bool,
    /// It stands for several fingers that no client gets, anywhere on the screen
    is_hand: bool,
    /// They come closer to each other
    is_pinch: bool,
    /// The action has run; ignore the finger until it is lifted
    done: bool,
    /// Set as long as something follows the finger
    tracking: Option<Tracking>,
    /// What a finger from the bottom edge does
    up: Option<SwipeUp>,
    /// Runs out when the finger rests: before the swipe is recognized it becomes a normal touch,
    /// while something follows it it has paused
    hold_timer: Option<RegistrationToken>,
}

impl EdgeSwipe {
    /// Whose finger it is and on which output, if it comes from this edge
    pub fn is_from(&self, edge: Edge) -> Option<(&Seat<State>, &Output)> {
        (self.edge == edge).then_some((&self.seat, &self.output))
    }
}

impl State {
    /// What a swipe from `edge` does on `output`.
    fn edge_swipe_action(&self, edge: Edge, output: &Output) -> EdgeSwipeAction {
        match edge.action(&self.common.config.cosmic_conf.touch_edge_swipes) {
            EdgeSwipeAction::Home if !home::exists(output) => EdgeSwipeAction::AppLibrary,
            action => action.clone(),
        }
    }

    /// Offer a new touch to the edge swipe detection. Returns `true` if it is held back.
    pub fn edge_swipe_down(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        position: Point<f64, Global>,
        slot: TouchSlot,
        time: InputTime,
    ) -> bool {
        self.common.shell.write().finger_at(position);
        if (self.common.edge_swipe.as_ref()).is_some_and(|swipe| swipe.slot == slot) {
            // Nobody has told that the last finger is gone. This one would be taken for it.
            self.edge_swipe_cancel();
        }
        if self.common.edge_swipe.is_some() {
            // A second finger makes this a multi-touch gesture, which belongs to the client.
            self.edge_swipe_replay(time);
            return false;
        }

        let config = &self.common.config.cosmic_conf.touch_edge_swipes;
        if !config.enabled || self.common.touch_points > 1 {
            return false;
        }
        let bar = self.edge_swipe_bar(seat, output);
        let geometry = output.geometry();
        let zone = config.zone as f64;
        let top_zone = {
            let shell = self.common.shell.read();
            let covered = shell
                .active_space(output)
                .is_some_and(|workspace| shows_fullscreen(&shell, output, workspace, seat));
            let panel = layer_map_for_output(output).non_exclusive_zone().loc.y as f64;
            if covered { zone.max(24.0) } else { zone.max(TOP_ZONE).max(panel.min(56.0)) }
        };
        // A finger that comes in over the bezel is often first seen above the gesture bar.
        let bottom_zone = match bar {
            Some(BarArea::Alone) => zone.max(BAR_HEIGHT as f64 + 4.0),
            Some(BarArea::BelowKeyboard) => BAR_HEIGHT as f64,
            None => zone,
        };
        let Some(edge) = Edge::at(position, geometry, zone, top_zone, bottom_zone) else {
            return false;
        };
        let in_bar = bar.is_some()
            && edge == Edge::Bottom
            && position.y >= (geometry.loc.y + geometry.size.h - BAR_HEIGHT) as f64;
        if *edge.action(config) == EdgeSwipeAction::None
            // The lock screen gets every touch unchanged.
            || self.common.shell.read().session_lock.is_some()
            || seat.get_touch().is_some_and(|touch| touch.is_grabbed())
        {
            return false;
        }

        // Nothing below the gesture bar waits for this finger, so it may take its time.
        let hold_timer = if in_bar {
            None
        } else {
            self.common
                .event_loop_handle
                .insert_source(Timer::from_duration(if edge == Edge::Top { TOP_HOLD_TIMEOUT } else { HOLD_TIMEOUT }), |_, _, state| {
                    if let Some(swipe) = state.common.edge_swipe.as_mut() {
                        // The source is dropped by returning, so there is nothing left to remove.
                        swipe.hold_timer = None;
                    }
                    state.edge_swipe_replay(InputTime::now());
                    TimeoutAction::Drop
                })
                .ok()
        };
        self.common.edge_swipe = Some(EdgeSwipe {
            seat: seat.clone(),
            output: output.clone(),
            slot,
            edge,
            start: position,
            last: position,
            in_bar,
            is_hand: false,
            is_pinch: false,
            done: false,
            tracking: None,
            up: (edge == Edge::Bottom).then(|| SwipeUp::new(position, time)),
            hold_timer,
        });
        if edge == Edge::Bottom {
            // The applications beside this one may come into view.
            self.refresh_sight();
        }
        true
    }

    /// Several fingers do what one from the bottom edge does. `position` is their middle.
    pub fn edge_swipe_fingers_down(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        position: Point<f64, Global>,
        slot: TouchSlot,
        time: InputTime,
    ) {
        self.common.edge_swipe = Some(EdgeSwipe {
            seat: seat.clone(),
            output: output.clone(),
            slot,
            edge: Edge::Bottom,
            start: position,
            last: position,
            // Like there, nothing waits for them.
            in_bar: true,
            is_hand: true,
            is_pinch: false,
            done: false,
            tracking: None,
            up: Some(SwipeUp::new(position, time)),
            hold_timer: None,
        });
        self.refresh_sight();
    }

    /// One of several fingers is lifted.
    pub fn edge_swipe_finger_lifted(&mut self, time: InputTime) {
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        if let Some(up) = swipe.up.as_mut() {
            up.finger_lifted(time);
        }
        if let Some(tracking) = swipe.tracking.as_mut() {
            tracking.finger_lifted(Instant::now());
        }
    }

    /// Several fingers around `middle` have come closer, to the part `scale` of their distance, and
    /// have moved by `way`.
    pub fn edge_swipe_pinch(
        &mut self,
        scale: f64,
        middle: Point<f64, Global>,
        way: Point<f64, Global>,
        time: InputTime,
    ) {
        let tracks = (self.common.edge_swipe.as_ref())
            .is_some_and(|swipe| self.edge_swipe_can_track(Edge::Bottom, &swipe.output));
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        swipe.done = true;
        swipe.is_pinch = true;
        swipe.last = middle + way;
        if let Some(up) = swipe.up.as_mut() {
            up.add(time, swipe.last, false);
        }
        let mut shell = self.common.shell.write();
        let output = &swipe.output;
        let tracking = swipe.tracking.get_or_insert_with(|| {
            Tracking::new(if tracks && shell.motion.has_sheet(output) {
                Follows::Closing { gone: None }
            } else if shell.shows_home(output, &swipe.seat) {
                Follows::Home { with_client: false }
            } else {
                Follows::Pinch
            })
        });
        tracking.add(Instant::now(), 1.0 - scale);
        match tracking.follows {
            Follows::Closing { .. } => shell.motion.push(output, tracking.distance()),
            Follows::Pinch if tracks => {
                let scale = scale.min(1.0);
                let geometry = output.geometry().to_f64();
                // What is between the fingers stays there.
                let center = geometry.loc + geometry.size.downscale(2.0).to_point();
                let offset = (middle - center).upscale(1.0 - scale) + way;
                shell.motion.pinch_app(output, scale, offset.as_logical());
                let page = (shell.motion.needs_main()).then(|| {
                    let window = shell.app_on(shell.active_space(output)?, &swipe.seat)?;
                    shell.page(&window, output, 0)
                });
                if let Some(page) = page {
                    shell.motion.set_main(page);
                }
            }
            _ => return,
        }
        drop(shell);
        self.backend.schedule_render(&swipe.output);
    }

    /// Returns `true` if the motion belongs to a held back touch and must not reach clients.
    pub fn edge_swipe_motion(
        &mut self,
        slot: TouchSlot,
        position: Point<f64, Global>,
        time: InputTime,
    ) -> bool {
        let mut distance = self.common.config.cosmic_conf.touch_edge_swipes.distance as f64;
        let tracks = match &self.common.edge_swipe {
            Some(swipe) if swipe.slot == slot && !swipe.done => {
                self.edge_swipe_can_track(swipe.edge, &swipe.output)
            }
            _ => false,
        };
        let may_pause =
            self.common.config.cosmic_conf.touch_edge_swipes.bottom_hold != EdgeSwipeAction::None;
        let Some(swipe) = self
            .common
            .edge_swipe
            .as_mut()
            .filter(|swipe| swipe.slot == slot)
        else {
            return false;
        };
        swipe.last = position;
        if tracks {
            distance = distance.min(match swipe.edge {
                Edge::Bottom => JITTER,
                Edge::Top => TOP_DISTANCE,
                _ => TRACKING_DISTANCE,
            });
        }
        if let Some(up) = swipe.up.as_mut() {
            up.add(time, position, may_pause);
        }
        if swipe.done {
            self.edge_swipe_track(time);
            return true;
        }
        if swipe.edge == Edge::Bottom && (swipe.is_hand || tablet::bar()) {
            let (inward, along) = swipe.edge.split(swipe.start, position);
            let sideways = if swipe.is_hand { inward.abs() } else { inward };
            if along >= JITTER && along >= sideways {
                self.edge_swipe_slide(time);
                return true;
            }
        }

        match judge(swipe.edge, swipe.start, position, distance) {
            Verdict::Undecided => {}
            // They may still turn around.
            Verdict::Touch if swipe.is_hand => {}
            Verdict::Touch => self.edge_swipe_replay(time),
            Verdict::Swipe => {
                swipe.done = true;
                let (edge, seat) = (swipe.edge, swipe.seat.clone());
                if let Some(token) = swipe.hold_timer.take() {
                    self.common.event_loop_handle.remove(token);
                }
                seat.set_active_output(&swipe.output.clone());
                if !tracks && edge == Edge::Top && tablet::motion() {
                    // The sheet is there already.
                    return true;
                }
                if tracks {
                    let shell = self.common.shell.read();
                    let output = &swipe.output;
                    let goes_home = self.common.config.cosmic_conf.touch_edge_swipes.bottom
                        == EdgeSwipeAction::Home
                        && home::exists(output);
                    swipe.tracking = Some(match edge {
                        Edge::Top => Tracking::new(Follows::Sheet),
                        Edge::Left | Edge::Right => Tracking::new(Follows::Back),
                        _ if shell.motion.has_sheet(output) => {
                            Tracking::new(Follows::Closing { gone: None })
                        }
                        _ if goes_home && shell.shows_home(output, &seat) => {
                            Tracking::new(Follows::Home { with_client: false })
                        }
                        _ => Tracking::new(Follows::App {
                            start: swipe.start.x,
                        }),
                    });
                    drop(shell);
                    if edge == Edge::Bottom {
                        self.edge_swipe_watch_rest();
                        self.edge_swipe_to_home(time);
                    }
                    self.edge_swipe_track(time);
                    if edge != Edge::Top {
                        // What to do is known only when the finger is lifted or rests.
                        return true;
                    }
                }
                let action = self.edge_swipe_action(edge, &seat.active_output());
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
                    self.edge_swipe_release(false, time);
                    self.common.edge_swipe = None;
                    true
                } else {
                    // A tap: deliver the press now, the caller delivers the release.
                    self.edge_swipe_replay(time);
                    // It is still there only if it was on the gesture bar.
                    self.common.edge_swipe.take().is_some()
                }
            }
            _ => false,
        }
    }

    /// Where the gesture bar is, if there is one on `output` now.
    fn edge_swipe_bar(&self, seat: &Seat<State>, output: &Output) -> Option<BarArea> {
        if !tablet::bar() {
            return None;
        }
        let shell = self.common.shell.read();
        let workspace = shell.active_space(output)?;
        if shows_fullscreen(&shell, output, workspace, seat) {
            None
        } else if shell.motion.has_keyboard(output) {
            Some(BarArea::BelowKeyboard)
        } else {
            Some(BarArea::Alone)
        }
    }

    pub fn edge_swipe_cancel(&mut self) {
        self.edge_swipe_release(true, InputTime::now());
        if let Some(token) = self
            .common
            .edge_swipe
            .take()
            .and_then(|swipe| swipe.hold_timer)
        {
            self.common.event_loop_handle.remove(token);
        }
    }

    /// Whether something can follow a finger from this edge.
    fn edge_swipe_can_track(&self, edge: Edge, output: &Output) -> bool {
        if matches!(edge, Edge::Left | Edge::Right) {
            // The arrow is there to show what the swipe does, with or without other motion.
            let config = &self.common.config.cosmic_conf.touch_edge_swipes;
            return *edge.action(config) == EdgeSwipeAction::Back;
        }
        if !tablet::motion() {
            return false;
        }
        let shell = self.common.shell.read();
        match edge {
            Edge::Top => shell.motion.can_pull(output),
            Edge::Bottom if shell.motion.has_sheet(output) => true,
            Edge::Bottom => {
                matches!(
                    self.common.config.cosmic_conf.touch_edge_swipes.bottom,
                    EdgeSwipeAction::AppLibrary
                        | EdgeSwipeAction::WorkspaceOverview
                        | EdgeSwipeAction::Home
                ) && shell.motion.can_move_app(output)
            }
            Edge::Left | Edge::Right => false,
        }
    }

    /// The finger moves along the gesture bar.
    fn edge_swipe_slide(&mut self, time: InputTime) {
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        swipe.done = true;
        if let Some(token) = swipe.hold_timer.take() {
            self.common.event_loop_handle.remove(token);
        }
        let (seat, output) = (swipe.seat.clone(), swipe.output.clone());
        if self.common.shell.read().motion.has_sheet(&output) {
            // The applications are below it.
            return;
        }
        // Without the jitter, so that nothing jumps when it starts to move
        let start = swipe.start.x + JITTER.copysign(swipe.last.x - swipe.start.x);
        seat.set_active_output(&output);

        let mut shell = self.common.shell.write();
        // From the home screen or the overview it leads back to the application.
        let covered = [
            (Style::Grow, EdgeSwipeAction::AppLibrary),
            (Style::Shrink, EdgeSwipeAction::WorkspaceOverview),
        ]
        .into_iter()
        .find_map(|(style, action)| shell.motion.has_layer(&output, &[style]).then_some(action));
        if let Some(action) = covered {
            drop(shell);
            self.run_edge_swipe_action(action, &seat, time);
            return;
        }

        let (older, newer) = shell.quick_switch_neighbours(&output, &seat);
        // Another finger may take over before the last slide has settled.
        let offset = shell.motion.slide_offset(&output);
        let follows = Follows::Pages {
            start,
            offset,
            left: older.is_some(),
            right: newer.is_some(),
        };
        if tablet::motion() {
            let pages = [(-1, older), (1, newer)]
                .into_iter()
                .filter_map(|(side, window)| shell.page(&window?, &output, side))
                .collect();
            shell.motion.slide(&output, offset);
            shell.motion.set_pages(pages);
        }
        drop(shell);
        if let Some(swipe) = self.common.edge_swipe.as_mut() {
            swipe.tracking = Some(Tracking::new(follows));
        }
        self.edge_swipe_track(time);
    }

    /// The finger has let go of the applications: settle on the one at `side`. `velocity` is in
    /// pages per second.
    fn edge_swipe_settle(&mut self, side: i32, velocity: f64, seat: &Seat<State>, output: &Output) {
        let mut shell = self.common.shell.write();
        let (older, newer) = shell.quick_switch_neighbours(output, seat);
        let next = match side {
            -1 => older,
            1 => newer,
            _ => None,
        };
        let Some(next) = next else {
            shell.motion.release_slide(0, None, velocity);
            return;
        };
        let left = shell
            .active_space(output)
            .and_then(|workspace| shell.app_on(workspace, seat))
            .and_then(|window| shell.page(&window, output, -side));
        shell.motion.release_slide(side, left, velocity);
        shell.use_order.browse_to(next.clone());
        drop(shell);
        self.open_app(&next, seat, output);
    }

    /// Move what follows the finger to where the finger is.
    fn edge_swipe_track(&mut self, time: InputTime) {
        let can_go_up = self
            .common
            .edge_swipe
            .as_ref()
            .is_some_and(|swipe| self.edge_swipe_can_track(swipe.edge, &swipe.output));
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        let Some(tracking) = swipe.tracking.as_mut() else {
            return;
        };
        let output = swipe.output.geometry().to_f64();
        if let Follows::Home { with_client } = tracking.follows {
            if with_client {
                let (seat, slot, last) = (swipe.seat.clone(), swipe.slot, swipe.last);
                self.move_client_touch(&seat, slot, last, time);
            }
            self.edge_swipe_paused();
            return;
        }
        if let Follows::Closing { gone } = tracking.follows {
            let jitter = if gone.is_some() { 0.0 } else { JITTER };
            let distance = (swipe.start.y - swipe.last.y - jitter) / output.size.h;
            tracking.add(Instant::now(), distance);
            tracking.follows = Follows::Closing {
                gone: gone.map(|farthest| farthest.max(distance)),
            };
            let mut shell = self.common.shell.write();
            shell.motion.push(&swipe.output, distance);
            drop(shell);
            self.backend.schedule_render(&swipe.output);
            return;
        }
        let mut watch_rest = false;
        if let Follows::Pages { start, offset, .. } = tracking.follows
            && can_go_up
            && let Some(up) = &swipe.up
            && up.height() >= tuning::MIN_HEIGHT
            && !up.is_sideways()
        {
            // The finger turns upwards: from here on the application goes with it.
            tracking.follows = Follows::App {
                start: start - offset * output.size.w,
            };
            tracking.samples.clear();
            watch_rest = true;
        }
        if let Follows::Pages {
            start,
            offset,
            left,
            right,
        } = tracking.follows
        {
            let moved = offset + (swipe.last.x - start) / output.size.w;
            tracking.add(Instant::now(), moved);
            if tablet::motion() {
                self.common
                    .shell
                    .write()
                    .motion
                    .slide(&swipe.output, page_offset(moved, left, right));
            }
            self.backend.schedule_render(&swipe.output);
            return;
        }
        if tracking.follows == Follows::Back {
            let now = Instant::now();
            let (inward, _) = swipe.edge.split(swipe.start, swipe.last);
            let needed = self.common.config.cosmic_conf.touch_edge_swipes.distance;
            tracking.add(now, inward.max(0.0) / needed.max(1) as f64);
            // Without the speed: the arrow must not promise what a stop would take back.
            let armed = tracking.distance() >= 1.0;
            if armed && !tracking.armed {
                self.backend.vibrate(TICK);
            }
            tracking.armed = armed;
            let mut shell = self.common.shell.write();
            let theme = shell.theme().clone();
            shell.motion.pull_back(
                &swipe.output,
                swipe.edge == Edge::Right,
                swipe.last.y - output.loc.y,
                tracking.distance(),
                armed,
                || BackArrow::new(&swipe.output, self.common.event_loop_handle.clone(), theme),
            );
            drop(shell);
            self.backend.schedule_render(&swipe.output);
            return;
        }
        let distance = match swipe.edge {
            Edge::Top => swipe.last.y - output.loc.y,
            // Without the jitter, so that nothing jumps when it starts to move
            _ => swipe.start.y - swipe.last.y - JITTER,
        }
        .max(0.0);
        tracking.add(Instant::now(), distance / output.size.h);

        let mut shell = self.common.shell.write();
        if swipe.edge == Edge::Top {
            shell.motion.pull(&swipe.output, tracking.distance());
        } else if let Follows::App { start } = tracking.follows {
            shell
                .motion
                .move_app(&swipe.output, tracking.distance(), swipe.last.x - start);
            if shell.motion.needs_main() {
                // From now on its last frame moves, as it does in the overview.
                let page = shell
                    .active_space(&swipe.output)
                    .and_then(|workspace| shell.app_on(workspace, &swipe.seat))
                    .and_then(|window| shell.page(&window, &swipe.output, 0));
                shell.motion.set_main(page);
            }
        }
        drop(shell);
        self.backend.schedule_render(&swipe.output);
        if watch_rest {
            self.edge_swipe_watch_rest();
        }
        self.edge_swipe_paused();
    }

    /// Notice when nothing is heard of the finger any more.
    fn edge_swipe_watch_rest(&mut self) {
        let token = self
            .common
            .event_loop_handle
            .insert_source(Timer::from_duration(tuning::FORCE_PAUSE), |_, _, state| {
                let config = &state.common.config.cosmic_conf.touch_edge_swipes;
                let may_pause = config.bottom_hold != EdgeSwipeAction::None;
                let Some(swipe) = state.common.edge_swipe.as_mut() else {
                    return TimeoutAction::Drop;
                };
                let left = swipe.up.as_mut().and_then(|up| up.rests(may_pause));
                state.edge_swipe_paused();
                if state.common.edge_swipe.is_none() {
                    return TimeoutAction::Drop;
                }
                // It goes on: a finger that moves again can come to rest again.
                TimeoutAction::ToDuration(left.unwrap_or(tuning::FORCE_PAUSE))
            })
            .ok();
        if let Some(swipe) = self.common.edge_swipe.as_mut()
            && let Some(old) = std::mem::replace(&mut swipe.hold_timer, token)
        {
            self.common.event_loop_handle.remove(old);
        }
    }

    /// Show whether the finger that comes from the bottom edge has paused, which is whether letting
    /// go opens the overview.
    fn edge_swipe_paused(&mut self) {
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        let (Some(tracking), Some(up)) = (swipe.tracking.as_ref(), swipe.up.as_ref()) else {
            return;
        };
        let paused = up.is_paused();
        let (seat, output) = (swipe.seat.clone(), swipe.output.clone());
        match tracking.follows {
            Follows::Home { .. } if paused => {
                swipe.tracking = None;
                // What the home screen has pulled up goes back below the row.
                self.cancel_client_touches();
                self.edge_swipe_overview(&seat, &output, (0.0, 0.0));
            }
            Follows::App { .. } => {
                let mut shell = self.common.shell.write();
                if paused && !shell.motion.is_attached() {
                    if shell.motion.is_alone() {
                        let (older, newer) = shell.quick_switch_neighbours(&output, &seat);
                        let pages = [(-1, older), (1, newer)]
                            .into_iter()
                            .filter_map(|(side, window)| shell.page(&window?, &output, side))
                            .collect();
                        shell.motion.set_beside(pages);
                    }
                    self.backend.vibrate(TICK);
                }
                if paused != shell.motion.is_attached() {
                    shell.motion.attach(paused);
                    drop(shell);
                    self.backend.schedule_render(&output);
                }
            }
            _ => {}
        }
    }

    /// `velocity` is as for [`State::go_home`].
    fn edge_swipe_overview(&mut self, seat: &Seat<State>, output: &Output, velocity: (f64, f64)) {
        let action = self
            .common
            .config
            .cosmic_conf
            .touch_edge_swipes
            .bottom_hold
            .clone();
        if action == EdgeSwipeAction::WorkspaceOverview && tablet::motion() {
            self.open_recents(seat, output, velocity);
            return;
        }
        self.edge_swipe_app_leaves(velocity.1 / output.geometry().size.h as f64);
        self.run_edge_swipe_action(action, seat, InputTime::now());
    }

    fn edge_swipe_app_leaves(&mut self, velocity: f64) {
        self.common.shell.write().motion.release_app(true, velocity);
        let _ = self.common.event_loop_handle.insert_source(
            Timer::from_duration(CLIENT_TIMEOUT),
            |_, _, state| {
                state.common.shell.write().motion.restore_app();
                TimeoutAction::Drop
            },
        );
    }

    /// The finger is gone: let what followed it settle.
    fn edge_swipe_release(&mut self, cancelled: bool, time: InputTime) {
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        let Some(tracking) = swipe.tracking.take() else {
            return;
        };
        if let Some(token) = swipe.hold_timer.take() {
            self.common.event_loop_handle.remove(token);
        }
        let now = Instant::now();
        let velocity = tracking.velocity(now);
        let (edge, seat, output) = (swipe.edge, swipe.seat.clone(), swipe.output.clone());
        let slot = swipe.slot;
        if tracking.follows == Follows::Back {
            self.common.shell.write().motion.release_back();
            if !cancelled && tracking.goes_back(now) {
                let action = self.edge_swipe_action(edge, &output);
                self.run_edge_swipe_action(action, &seat, time);
            }
            self.backend.schedule_render(&output);
            return;
        }
        if let Follows::Closing { gone } = tracking.follows {
            let closes = !cancelled && tracking.closes(gone, now);
            let mut shell = self.common.shell.write();
            // Its openness gets smaller when the finger moves up.
            shell.motion.end_pull(!closes, -velocity);
            drop(shell);
            if closes && gone.is_none() {
                self.go_back(&seat, time);
            } else if !closes && gone.is_some() {
                let action = self.edge_swipe_action(Edge::Top, &output);
                self.run_edge_swipe_action(action, &seat, time);
            }
            self.backend.schedule_render(&output);
            return;
        }
        if tracking.follows == Follows::Sheet {
            let through = !cancelled && tracking.goes_through(now);
            // The action has already run, a second time closes what it has opened.
            let run = self.common.shell.write().motion.end_pull(through, velocity) && !through;
            if run {
                let action = self.edge_swipe_action(edge, &output);
                self.run_edge_swipe_action(action, &seat, time);
            }
            self.backend.schedule_render(&output);
            return;
        }

        let Some(up) = swipe.up.take() else {
            return;
        };
        let pinches = swipe.is_pinch.then(|| !cancelled && tracking.pinches(now));
        if pinches.is_some() && matches!(tracking.follows, Follows::Home { .. }) {
            // It is there, but there may be something above it.
            let is_covered = (self.common.shell.read().motion)
                .has_layer(&output, &[Style::Grow, Style::Shrink]);
            if pinches == Some(true) && is_covered {
                self.go_home(&seat, &output, (0.0, 0.0));
            } else if pinches == Some(true) && home::shows_sheet(&output) {
                self.reset_home(&output);
            }
            return;
        }
        let size = output.geometry().size.to_f64();
        // How far the application on screen is beside its place, only by this finger
        let (aside, left, right) = match tracking.follows {
            Follows::Pages {
                offset,
                left,
                right,
                ..
            } => ((tracking.distance() - offset) * size.w, left, right),
            Follows::App { .. } => {
                let shell = self.common.shell.read();
                let (older, newer) = shell.quick_switch_neighbours(&output, &seat);
                let aside = swipe.last.x - swipe.start.x;
                (aside, older.is_some(), newer.is_some())
            }
            _ => (0.0, false, false),
        };
        let target = match pinches {
            Some(true) => Target::Home,
            Some(false) => Target::Stay,
            None if cancelled => Target::Stay,
            None => up.target(time, aside, size.w, left, right),
        };
        // Per second
        let (sideways, upwards) = up.release_speed(time);
        let (sideways, upwards) = (sideways * 1000.0, upwards * 1000.0);
        info!(target: "motion", ?target, sideways, upwards, height = up.height(), "Swipe up");

        let side = match target {
            Target::Beside(side) => Some(side),
            _ if matches!(tracking.follows, Follows::Pages { .. }) => Some(0),
            _ => None,
        };
        if let Some(side) = side {
            if let Follows::App { start } = tracking.follows
                && tablet::motion()
            {
                let offset = (swipe.last.x - start) / size.w;
                self.common.shell.write().motion.slide(&output, offset);
            }
            self.edge_swipe_settle(side, sideways / size.w, &seat, &output);
            self.backend.schedule_render(&output);
            return;
        }

        if let Follows::Home { with_client: true } = tracking.follows {
            match target {
                Target::Home | Target::Stay if !cancelled => {
                    // The home screen decides by itself what becomes of its sheet.
                    self.common.client_touches.remove(&slot);
                    if let Some(touch) = seat.get_touch() {
                        let serial = SERIAL_COUNTER.next_serial();
                        touch.up(self, &UpEvent { slot, time, serial });
                        touch.frame(self);
                    }
                    return;
                }
                _ => self.cancel_client_touches(),
            }
        }

        let velocity = upwards / size.h;
        match target {
            Target::Recents => self.edge_swipe_overview(&seat, &output, (sideways, upwards)),
            Target::Home => match self.edge_swipe_action(edge, &output) {
                EdgeSwipeAction::Home
                    if matches!(tracking.follows, Follows::Home { .. })
                        && home::shows_sheet(&output) =>
                {
                    // Out of all applications
                    self.reset_home(&output);
                }
                EdgeSwipeAction::Home => self.go_home(&seat, &output, (sideways, upwards)),
                action => {
                    self.edge_swipe_app_leaves(velocity);
                    self.run_edge_swipe_action(action, &seat, time);
                }
            },
            _ => {
                let mut shell = self.common.shell.write();
                shell.motion.release_app(false, velocity);
            }
        }
        self.backend.schedule_render(&output);
    }

    /// The finger moves up on the home screen, which gets it from here on.
    fn edge_swipe_to_home(&mut self, time: InputTime) {
        let Some(swipe) = self.common.edge_swipe.as_ref() else {
            return;
        };
        let is_home =
            (swipe.tracking.as_ref()).is_some_and(|t| matches!(t.follows, Follows::Home { .. }));
        let (seat, output, slot) = (swipe.seat.clone(), swipe.output.clone(), swipe.slot);
        let (start, last) = (swipe.start, swipe.last);
        // Several fingers never get to a client.
        if !is_home || swipe.is_hand || !tablet::motion() || home::shows_sheet(&output) {
            return;
        }
        let under = State::surface_under(start, &output, &self.common.shell.read())
            .map(|(target, pos)| (target, pos.as_logical()));
        let Some(touch) = seat.get_touch().filter(|_| under.is_some()) else {
            return;
        };
        if let Some(Tracking { follows, .. }) =
            (self.common.edge_swipe.as_mut()).and_then(|swipe| swipe.tracking.as_mut())
        {
            *follows = Follows::Home { with_client: true };
        }
        self.common
            .client_touches
            .insert(slot, (seat.clone(), start.as_logical()));
        touch.down(
            self,
            under,
            &DownEvent {
                slot,
                location: start.as_logical(),
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        touch.frame(self);
        self.move_client_touch(&seat, slot, last, time);
    }

    fn move_client_touch(
        &mut self,
        seat: &Seat<State>,
        slot: TouchSlot,
        position: Point<f64, Global>,
        time: InputTime,
    ) {
        let location = position.as_logical();
        // Another finger or the lock screen may have taken it back.
        let Some(known) = self.common.client_touches.get_mut(&slot) else {
            return;
        };
        known.1 = location;
        if let Some(touch) = seat.get_touch() {
            let event = MotionEvent {
                slot,
                location,
                time,
            };
            touch.motion(self, None, &event);
            touch.frame(self);
        }
    }

    /// The client has closed the sheet from the top. If there is still a finger on it, the sheet goes
    /// with this finger.
    pub fn edge_swipe_sheet_closed(&mut self, output: &Output) {
        let mut touches = self.common.client_touches.iter();
        let (Some((slot, (seat, location))), None) = (touches.next(), touches.next()) else {
            return;
        };
        if self.common.edge_swipe.is_some() {
            return;
        }
        let position = location.as_global();
        let mut tracking = Tracking::new(Follows::Closing { gone: Some(0.0) });
        tracking.add(Instant::now(), 0.0);
        let swipe = EdgeSwipe {
            seat: seat.clone(),
            output: output.clone(),
            slot: *slot,
            edge: Edge::Bottom,
            start: position,
            last: position,
            in_bar: false,
            is_hand: false,
            is_pinch: false,
            done: true,
            tracking: Some(tracking),
            up: None,
            hold_timer: None,
        };
        if self.common.shell.write().motion.hold_closing_sheet(output) {
            self.cancel_client_touches();
            self.common.edge_swipe = Some(swipe);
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
        let mut swipe = self.common.edge_swipe.take().unwrap();
        if swipe.in_bar {
            swipe.done = true;
            self.common.edge_swipe = Some(swipe);
            return;
        }
        if let Some(token) = swipe.hold_timer {
            self.common.event_loop_handle.remove(token);
        }

        self.common.shell.write().use_order.settle();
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
        self.common
            .client_touches
            .insert(swipe.slot, (swipe.seat.clone(), swipe.last.as_logical()));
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

    /// Show the home screen. If it is there already, show all applications on it. The windows leave
    /// with `velocity`, to the right and upwards in logical pixels per second.
    fn go_home(&mut self, seat: &Seat<State>, output: &Output, velocity: (f64, f64)) {
        let covers = [
            (Style::Grow, EdgeSwipeAction::AppLibrary),
            (Style::Shrink, EdgeSwipeAction::WorkspaceOverview),
        ];
        let shell = self.common.shell.read();
        let covered = covers
            .into_iter()
            .find(|(style, _)| shell.motion.has_layer(output, &[*style]))
            .map(|(_, action)| action);
        let is_there = shell.shows_home(output, seat);
        drop(shell);
        if is_there && covered.is_none() {
            let action = EdgeSwipeAction::Spawn(home::SHOW_APPS.into());
            self.run_edge_swipe_action(action, seat, InputTime::now());
            return;
        }

        let mut shell = self.common.shell.write();
        let icon = shell.icon_on_home(output, seat);
        shell.hide_windows(output);
        if tablet::motion() && covered.is_none() {
            shell.motion.send_app_home(output, velocity, icon);
        }
        let focus = shell.home_focus(output);
        drop(shell);
        if let Some(action) = covered {
            // This closes it.
            self.run_edge_swipe_action(action, seat, InputTime::now());
        }
        Shell::set_focus(self, focus.as_ref(), seat, None, false);
        self.reset_home(output);
        self.backend.schedule_render(output);
    }

    pub(super) fn run_edge_swipe_action(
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
            EdgeSwipeAction::SplitScreen => {
                self.toggle_split_screen(seat);
                return;
            }
            EdgeSwipeAction::Home => {
                self.go_home(seat, &seat.active_output(), (0.0, 0.0));
                return;
            }
            EdgeSwipeAction::Back => {
                self.go_back(seat, time);
                return;
            }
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
        let at = |x, y| Edge::at(p(x, y), output(), 16.0, 16.0, 24.0);
        assert_eq!(at(3.0, 400.0), Some(Edge::Left));
        assert_eq!(at(1277.0, 400.0), Some(Edge::Right));
        assert_eq!(at(640.0, 2.0), Some(Edge::Top));
        assert_eq!(at(640.0, 799.0), Some(Edge::Bottom));
        assert_eq!(at(640.0, 400.0), None);
        assert_eq!(at(16.0, 400.0), None);
        assert_eq!(at(640.0, 777.0), Some(Edge::Bottom));
        assert_eq!(at(640.0, 23.0), None);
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
    fn distance_and_speed_decide_where_it_settles() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let track = |samples: &[(u64, f64)]| {
            let mut tracking = Tracking::new(Follows::Sheet);
            for (ms, distance) in samples {
                tracking.add(at(*ms), *distance);
            }
            tracking
        };
        // A short flick
        assert!(track(&[(0, 0.03), (16, 0.05), (32, 0.08)]).goes_through(at(40)));
        // The same way, but at rest
        assert!(!track(&[(0, 0.03), (300, 0.08), (600, 0.08)]).goes_through(at(600)));
        // Far out and left there
        assert!(track(&[(0, 0.03), (300, 0.4)]).goes_through(at(1000)));
        // Far out and thrown back
        assert!(!track(&[(0, 0.4), (16, 0.35), (32, 0.25), (48, 0.15)]).goes_through(at(50)));
        // A single sample has no speed
        assert_eq!(track(&[(0, 0.4)]).velocity(at(0)), 0.0);
    }

    #[test]
    fn back_needs_distance_or_speed() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let goes_back = |samples: &[(u64, f64)], end| {
            let mut tracking = Tracking::new(Follows::Back);
            for (ms, distance) in samples {
                tracking.add(at(*ms), *distance);
            }
            tracking.goes_back(at(end))
        };
        assert!(goes_back(&[(0, 0.5), (300, 1.1)], 800));
        assert!(!goes_back(&[(0, 0.4), (300, 0.8)], 800));
        // A flick
        assert!(goes_back(&[(0, 0.4), (16, 0.6)], 20));
        // Taken back
        assert!(!goes_back(&[(0, 1.6), (50, 1.2)], 55));
    }

    #[test]
    fn a_pinch_needs_distance_or_speed() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let track = |samples: &[(u64, f64)]| {
            let mut tracking = Tracking::new(Follows::Pinch);
            for (ms, distance) in samples {
                tracking.add(at(*ms), *distance);
            }
            tracking
        };
        assert!(track(&[(0, 0.0), (300, 0.3)]).pinches(at(800)));
        assert!(!track(&[(0, 0.0), (300, 0.15)]).pinches(at(800)));
        // Quick and short, with fingers that are lifted one after the other
        let mut quick = track(&[(0, 0.0), (16, 0.05), (32, 0.12)]);
        quick.finger_lifted(at(35));
        quick.add(at(60), 0.12);
        quick.finger_lifted(at(90));
        assert!(quick.pinches(at(150)));
        // Taken back
        assert!(!track(&[(0, 0.5), (16, 0.45), (32, 0.35), (48, 0.25)]).pinches(at(50)));
    }

    #[test]
    fn there_is_a_soft_stop_without_a_neighbour() {
        assert_eq!(page_offset(0.4, true, false), 0.4);
        assert_eq!(page_offset(1.4, true, false), 1.0);
        for offset in [0.1, 0.4, 1.0] {
            assert!((0.0..0.12).contains(&page_offset(offset, false, true)));
            assert!((-0.12..0.0).contains(&page_offset(-offset, true, false)));
        }
    }

    #[test]
    fn the_top_edge_is_forgiving() {
        let from = p(600.0, 20.0);
        let to = |x, y| judge(Edge::Top, from, p(x, y), TOP_DISTANCE);
        assert_eq!(to(600.0, 36.0), Verdict::Swipe);
        // A thumb that moves in an arc, and one that starts sideways
        assert_eq!(to(625.0, 36.0), Verdict::Swipe);
        assert_eq!(to(630.0, 24.0), Verdict::Undecided);
        assert_eq!(to(655.0, 24.0), Verdict::Touch);
        assert_eq!(to(600.0, 5.0), Verdict::Undecided);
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
