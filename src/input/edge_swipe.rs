// SPDX-License-Identifier: GPL-3.0-only

//! Touchscreen swipes that start at a screen edge.
//!
//! A finger that lands inside the edge zone is held back from clients until it is clear what it
//! is. Moving inward far enough runs the action configured for that edge. Everything else (a tap,
//! a long press, a drag along the edge) is replayed to the client, so controls at the edge, such
//! as panel buttons, keep working.
//!
//! In tablet mode, what opens follows the finger: a sheet from the top, or the application on
//! screen, which makes room for the application library or the workspace overview.

use crate::{
    backend::render::gesture_bar::shows_fullscreen,
    shell::{
        CosmicSurface, SeatExt,
        element::gesture::{BackArrow, CloseLabel},
        focus::target::KeyboardFocusTarget,
        home,
        motion::{CLIENT_TIMEOUT, Page, Snapshot, Style},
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
    backend::input::{InputTime, TouchSlot},
    desktop::layer_map_for_output,
    input::{
        Seat,
        touch::{DownEvent, MotionEvent},
    },
    output::Output,
    utils::{Point, Rectangle, SERIAL_COUNTER},
    wayland::seat::WaylandFocus,
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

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
/// The speed is measured over this time. A finger that rests longer has none.
const VELOCITY_WINDOW: Duration = Duration::from_millis(80);
/// Movement while a finger counts as resting, in logical pixels.
const REST_JITTER: f64 = 8.0;

/// How far the next application must have come to stay, in pages, with [`LOOKAHEAD`] added.
const PAGE_THRESHOLD: f64 = 0.2;
/// The finger is taken to go on for so many seconds when it is lifted.
const LOOKAHEAD: f64 = 0.15;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Follows {
    /// A sheet from the top
    Sheet,
    /// The application on screen, which gets out of the way
    App,
    /// Nothing, because the home screen is there already
    Home,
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
    /// Where the finger was when the hold timer started
    rest: f64,
    /// The finger has rested, so letting go opens `bottom_hold`
    rested: bool,
    close: Close,
    /// Whether there is an application that can be closed
    can_close: bool,
}

impl Tracking {
    fn new(follows: Follows) -> Self {
        Tracking {
            follows,
            samples: VecDeque::new(),
            rest: f64::MIN,
            rested: false,
            close: Close::No,
            can_close: false,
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

    /// Whether letting go now goes back. Turning around takes it back.
    fn goes_back(&self, now: Instant) -> bool {
        let velocity = self.velocity(now);
        velocity > -2.0 && self.distance() + LOOKAHEAD * velocity >= 1.0
    }

    /// Which application to settle on: -1 for the one on the left, 1 for the one on the right.
    fn page(&self, now: Instant) -> i32 {
        let Follows::Pages {
            offset,
            left,
            right,
            ..
        } = self.follows
        else {
            return 0;
        };
        // Only what this finger did counts, not where the last one has left the applications.
        let moved = self.distance() - offset;
        let ahead = moved + LOOKAHEAD * self.velocity(now);
        // Throwing back what has come in is no way to the other side.
        if left && moved > 0.0 && ahead > PAGE_THRESHOLD {
            -1
        } else if right && moved < 0.0 && ahead < -PAGE_THRESHOLD {
            1
        } else {
            0
        }
    }
}

/// An application dragged up this far, as a part of the output height, can be closed.
const CLOSE_DISTANCE: f64 = 0.7;
/// Back below this it is not closed. The finger does not come to rest here by accident either: a
/// hold opens `bottom_hold` only below.
const KEEP_DISTANCE: f64 = 0.62;
/// It has to stay up there this long, so that a long and fast swipe still goes home.
const CLOSE_DELAY: Duration = Duration::from_millis(150);
/// Going down this fast when the finger is lifted takes it back, in output heights per second.
const THROW_BACK: f64 = -1.0;
/// Once it has rested, only a finger this fast does something else than open `bottom_hold`.
const THROW_ON: f64 = 1.0;
/// How long to wait for a client to close its window
const CLOSE_TIMEOUT: Duration = Duration::from_millis(1200);
const CLOSE_POLL: Duration = Duration::from_millis(40);
/// Long enough to be felt, too short to be heard
const VIBRATION: Duration = Duration::from_millis(30);
const TICK: Duration = Duration::from_millis(12);

/// Whether letting go closes the application
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Close {
    No,
    /// It is far enough up, but has only just got there
    Soon,
    Armed,
}

impl Close {
    /// The finger has moved to `distance`. Only time makes `Armed` out of `Soon`.
    fn moved(self, distance: f64) -> Close {
        match self {
            Close::No if distance >= CLOSE_DISTANCE => Close::Soon,
            _ if distance < KEEP_DISTANCE => Close::No,
            close => close,
        }
    }
}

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
    } else if inward <= along {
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
    /// The action has run; ignore the finger until it is lifted
    done: bool,
    /// Set as long as something follows the finger
    tracking: Option<Tracking>,
    /// Runs out when the finger rests: before the swipe is recognized it becomes a normal touch,
    /// while something follows it `bottom_hold` runs
    hold_timer: Option<RegistrationToken>,
}

/// The last frame of `window`, to be shown beside the application on screen.
fn page(shell: &Shell, window: &CosmicSurface, output: &Output, side: i32) -> Option<Page> {
    let (location, geometry) = shell.window_place(window)?;
    let zone = layer_map_for_output(output).window_zone();
    Some(Page {
        side,
        snapshot: Snapshot::of_hidden(&*window.wl_surface()?),
        location: location.as_logical().to_f64(),
        fills_zone: geometry.size.w == zone.size.w && geometry.size.h == zone.size.h,
    })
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
        // A finger that comes in over the bezel is often first seen above the gesture bar.
        let bottom_zone = match bar {
            Some(BarArea::Alone) => zone.max(BAR_HEIGHT as f64 + 4.0),
            Some(BarArea::BelowKeyboard) => BAR_HEIGHT as f64,
            None => zone,
        };
        let Some(edge) = Edge::at(position, geometry, zone, bottom_zone) else {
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
                .insert_source(Timer::from_duration(HOLD_TIMEOUT), |_, _, state| {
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
            done: false,
            tracking: None,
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
        let mut distance = self.common.config.cosmic_conf.touch_edge_swipes.distance as f64;
        let tracks = match &self.common.edge_swipe {
            Some(swipe) if swipe.slot == slot && !swipe.done => {
                self.edge_swipe_can_track(swipe.edge, &swipe.output)
            }
            _ => false,
        };
        if tracks {
            distance = distance.min(TRACKING_DISTANCE);
        }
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
            self.edge_swipe_track();
            return true;
        }
        if swipe.edge == Edge::Bottom && tablet::bar() {
            let (inward, along) = swipe.edge.split(swipe.start, position);
            if along >= JITTER && along >= inward {
                self.edge_swipe_slide(time);
                return true;
            }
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
                if tracks {
                    let shell = self.common.shell.read();
                    let output = &swipe.output;
                    let goes_home = self.common.config.cosmic_conf.touch_edge_swipes.bottom
                        == EdgeSwipeAction::Home
                        && home::exists(output);
                    swipe.tracking = Some(match edge {
                        Edge::Top => Tracking::new(Follows::Sheet),
                        Edge::Left | Edge::Right => Tracking::new(Follows::Back),
                        _ if goes_home && shell.shows_home(output, &seat) => {
                            Tracking::new(Follows::Home)
                        }
                        _ => Tracking {
                            can_close: shell
                                .active_space(output)
                                .is_some_and(|w| shell.app_on(w, &seat).is_some()),
                            ..Tracking::new(Follows::App)
                        },
                    });
                    drop(shell);
                    self.edge_swipe_track();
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
                .filter_map(|(side, window)| page(&shell, &window?, &output, side))
                .collect();
            shell.motion.slide(&output, offset);
            shell.motion.set_pages(pages);
        }
        drop(shell);
        if let Some(swipe) = self.common.edge_swipe.as_mut() {
            swipe.tracking = Some(Tracking::new(follows));
        }
        self.edge_swipe_track();
    }

    /// The finger has let go of the applications: settle on the nearest one.
    fn edge_swipe_settle(
        &mut self,
        tracking: Tracking,
        cancelled: bool,
        seat: &Seat<State>,
        output: &Output,
        now: Instant,
    ) {
        let velocity = tracking.velocity(now);
        let mut shell = self.common.shell.write();
        let side = if cancelled { 0 } else { tracking.page(now) };
        let (older, newer) = shell.quick_switch_neighbours(output, seat);
        let next = match side {
            -1 => older,
            1 => newer,
            _ => None,
        };
        let Some(next) = next else {
            shell.motion.release_slide(None, velocity);
            return;
        };
        let left = shell
            .active_space(output)
            .and_then(|workspace| shell.app_on(workspace, seat))
            .and_then(|window| page(&shell, &window, output, -side))
            .unwrap_or(Page {
                side: -side,
                snapshot: None,
                location: Point::default(),
                fills_zone: false,
            });
        shell.motion.release_slide(Some(left), velocity);

        let handle = shell
            .workspaces
            .spaces()
            .find(|workspace| workspace.window_place(&next).is_some())
            .map(|workspace| workspace.handle);
        if let Some(handle) = handle {
            let mut workspace_state = self.common.workspace_state.update();
            shell.activate_at_once(output, &handle, &mut workspace_state);
        }
        let target = match shell.element_for_surface(&next) {
            Some(mapped) => KeyboardFocusTarget::Element(mapped.clone()),
            None => KeyboardFocusTarget::Fullscreen(next.clone()),
        };
        shell.use_order.browse_to(next);
        drop(shell);
        Shell::set_focus(self, Some(&target), seat, None, false);
    }

    /// Move what follows the finger to where the finger is.
    fn edge_swipe_track(&mut self) {
        let holds =
            self.common.config.cosmic_conf.touch_edge_swipes.bottom_hold != EdgeSwipeAction::None;
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        let Some(tracking) = swipe.tracking.as_mut() else {
            return;
        };
        let output = swipe.output.geometry().to_f64();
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
            if armed && tracking.close != Close::Armed {
                self.backend.vibrate(TICK);
            }
            tracking.close = if armed { Close::Armed } else { Close::No };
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
            _ => output.loc.y + output.size.h - swipe.last.y,
        }
        .max(0.0);
        tracking.add(Instant::now(), distance / output.size.h);

        let mut shell = self.common.shell.write();
        if swipe.edge == Edge::Top {
            shell.motion.pull(&swipe.output, tracking.distance());
        } else {
            if tracking.follows == Follows::App {
                let aside = swipe.last.x - swipe.start.x;
                shell
                    .motion
                    .move_app(&swipe.output, tracking.distance(), aside);
            }
            let close = match tracking.can_close {
                true => tracking.close.moved(tracking.distance()),
                false => Close::No,
            };
            if close != tracking.close {
                if tracking.close == Close::Armed {
                    shell.motion.arm_close(false);
                }
                tracking.close = close;
                if let Some(token) = swipe.hold_timer.take() {
                    self.common.event_loop_handle.remove(token);
                }
                // Coming back down it can rest again.
                tracking.rest = f64::MIN;
                if close == Close::Soon {
                    let theme = shell.theme().clone();
                    let evlh = self.common.event_loop_handle.clone();
                    shell
                        .motion
                        .prepare_close(|output| CloseLabel::new(output, evlh, theme));
                    swipe.hold_timer = self
                        .common
                        .event_loop_handle
                        .insert_source(Timer::from_duration(CLOSE_DELAY), |_, _, state| {
                            state.edge_swipe_arm_close();
                            TimeoutAction::Drop
                        })
                        .ok();
                }
            }
            if holds
                && !tracking.rested
                && close == Close::No
                && (distance - tracking.rest).abs() > REST_JITTER
            {
                tracking.rest = distance;
                if let Some(token) = swipe.hold_timer.take() {
                    self.common.event_loop_handle.remove(token);
                }
                swipe.hold_timer = self
                    .common
                    .event_loop_handle
                    .insert_source(Timer::from_duration(HOLD_TIMEOUT), |_, _, state| {
                        state.edge_swipe_rests();
                        TimeoutAction::Drop
                    })
                    .ok();
            }
        }
        drop(shell);
        self.backend.schedule_render(&swipe.output);
    }

    /// The finger has come to rest while it moves the application.
    fn edge_swipe_rests(&mut self) {
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        swipe.hold_timer = None;
        let far_enough = swipe
            .tracking
            .as_ref()
            .is_some_and(|tracking| tracking.goes_through(Instant::now()));
        if !far_enough {
            return;
        }
        let (seat, output) = (swipe.seat.clone(), swipe.output.clone());
        if let Some(tracking) = swipe.tracking.as_mut()
            && tracking.follows == Follows::App
        {
            // The finger stays in control. What is used before the application shows up beside it,
            // to tell that letting go opens the overview now.
            tracking.rested = true;
            let mut shell = self.common.shell.write();
            let (older, _) = shell.quick_switch_neighbours(&output, &seat);
            if let Some(page) = older.and_then(|window| page(&shell, &window, &output, -1)) {
                shell.motion.show_beside(page);
            }
            drop(shell);
            self.backend.vibrate(TICK);
            self.backend.schedule_render(&output);
            return;
        }
        swipe.tracking = None;
        self.edge_swipe_overview(&seat);
    }

    fn edge_swipe_overview(&mut self, seat: &Seat<State>) {
        let action = self
            .common
            .config
            .cosmic_conf
            .touch_edge_swipes
            .bottom_hold
            .clone();
        self.run_edge_swipe_action(action, seat, InputTime::now());
    }

    /// The application is up there long enough: letting go closes it now.
    fn edge_swipe_arm_close(&mut self) {
        let Some(swipe) = self.common.edge_swipe.as_mut() else {
            return;
        };
        swipe.hold_timer = None;
        let Some(tracking) = swipe
            .tracking
            .as_mut()
            .filter(|tracking| tracking.close == Close::Soon)
        else {
            return;
        };
        tracking.close = Close::Armed;
        self.common.shell.write().motion.arm_close(true);
        self.backend.vibrate(VIBRATION);
        self.backend.schedule_render(&swipe.output);
    }

    /// Ask the application on screen to close. It is out of sight until it does, and comes back if
    /// it does not, or if it asks the user something first.
    fn edge_swipe_close(&mut self, seat: &Seat<State>, output: &Output, velocity: f64) {
        let mut shell = self.common.shell.write();
        let focused = |shell: &Shell, output: &Output, seat: &Seat<State>| {
            let workspace = shell.active_space(output)?;
            workspace.focus_stack.get(seat).last().cloned()
        };
        let window = shell
            .active_space(output)
            .and_then(|workspace| shell.app_on(workspace, seat));
        let Some(window) = window else {
            shell.motion.release_app(false, velocity);
            return;
        };
        let before = focused(&shell, output, seat);
        window.close();
        shell.motion.close_app(velocity);
        drop(shell);

        let start = Instant::now();
        let (seat, output) = (seat.clone(), output.clone());
        let _ = self.common.event_loop_handle.insert_source(
            Timer::from_duration(CLOSE_POLL),
            move |_, _, state| {
                let mut shell = state.common.shell.write();
                if !shell.motion.closes_app(&output) {
                    // Another gesture has taken over.
                    return TimeoutAction::Drop;
                }
                if !shell.has_window(&window) {
                    drop(shell);
                    state.edge_swipe_app_closed(&seat, &output);
                    return TimeoutAction::Drop;
                }
                let asks = focused(&shell, &output, &seat) != before;
                if asks || start.elapsed() > CLOSE_TIMEOUT {
                    shell.motion.release_app(false, 0.0);
                    drop(shell);
                    state.backend.schedule_render(&output);
                    return TimeoutAction::Drop;
                }
                TimeoutAction::ToDuration(CLOSE_POLL)
            },
        );
    }

    /// The application that was sent away has closed: go home.
    fn edge_swipe_app_closed(&mut self, seat: &Seat<State>, output: &Output) {
        let _ = self.common.event_loop_handle.insert_source(
            Timer::from_duration(CLIENT_TIMEOUT),
            |_, _, state| {
                state.common.shell.write().motion.restore_app();
                TimeoutAction::Drop
            },
        );
        let action = self.edge_swipe_action(Edge::Bottom, output);
        if action == EdgeSwipeAction::Home {
            self.go_home(seat, output, 0.0);
        } else {
            self.run_edge_swipe_action(action, seat, InputTime::now());
        }
        self.backend.schedule_render(output);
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
        let through = !cancelled && tracking.goes_through(now);
        let (edge, seat, output) = (swipe.edge, swipe.seat.clone(), swipe.output.clone());
        if matches!(tracking.follows, Follows::Pages { .. }) {
            self.edge_swipe_settle(tracking, cancelled, &seat, &output, now);
            self.backend.schedule_render(&output);
            return;
        }

        if tracking.follows == Follows::Back {
            self.common.shell.write().motion.release_back();
            if !cancelled && tracking.goes_back(now) {
                let action = edge
                    .action(&self.common.config.cosmic_conf.touch_edge_swipes)
                    .clone();
                self.run_edge_swipe_action(action, &seat, time);
            }
            self.backend.schedule_render(&output);
            return;
        }
        if tracking.close == Close::Armed {
            let mut shell = self.common.shell.write();
            shell.motion.arm_close(false);
            if cancelled || velocity < THROW_BACK {
                shell.motion.release_app(false, velocity);
            } else {
                drop(shell);
                self.edge_swipe_close(&seat, &output, velocity);
            }
            self.backend.schedule_render(&output);
            return;
        }

        if tracking.rested && !cancelled && velocity.abs() < THROW_ON {
            self.edge_swipe_app_leaves(velocity);
            self.edge_swipe_overview(&seat);
            self.backend.schedule_render(&output);
            return;
        }

        let action = self.edge_swipe_action(edge, &output);
        let run = if edge == Edge::Top {
            let mut shell = self.common.shell.write();
            // The action has already run, a second time closes what it has opened.
            shell.motion.end_pull(through, velocity) && !through
        } else if through && action == EdgeSwipeAction::Home {
            self.go_home(&seat, &output, velocity);
            false
        } else if through {
            self.edge_swipe_app_leaves(velocity);
            true
        } else {
            self.common
                .shell
                .write()
                .motion
                .release_app(false, velocity);
            false
        };
        if run {
            self.run_edge_swipe_action(action, &seat, time);
        }
        self.backend.schedule_render(&output);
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
    /// with `velocity`, in output heights per second.
    fn go_home(&mut self, seat: &Seat<State>, output: &Output, velocity: f64) {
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
        if is_there && covered.is_none() && !self.common.shell.read().motion.closes_app(output) {
            let action = EdgeSwipeAction::Spawn(home::SHOW_APPS.into());
            self.run_edge_swipe_action(action, seat, InputTime::now());
            return;
        }

        let mut shell = self.common.shell.write();
        shell.hide_windows(output);
        if tablet::motion() && covered.is_none() {
            shell.motion.send_app_home(output, velocity);
        }
        let focus = shell.home_focus(output);
        drop(shell);
        if let Some(action) = covered {
            // This closes it.
            self.run_edge_swipe_action(action, seat, InputTime::now());
        }
        Shell::set_focus(self, focus.as_ref(), seat, None, false);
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
            EdgeSwipeAction::Home => {
                self.go_home(seat, &seat.active_output(), 0.0);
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
        let at = |x, y| Edge::at(p(x, y), output(), 16.0, 24.0);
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
            let mut tracking = Tracking::new(Follows::App);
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
    fn closing_needs_distance_and_time() {
        let mut close = Close::No;
        for (distance, expected) in [
            (0.5, Close::No),
            (0.69, Close::No),
            (0.71, Close::Soon),
            (0.65, Close::Soon),
            (0.6, Close::No),
            (0.65, Close::No),
            (0.75, Close::Soon),
        ] {
            close = close.moved(distance);
            assert_eq!(close, expected, "{distance}");
        }
        assert_eq!(Close::Armed.moved(0.65), Close::Armed);
        assert_eq!(Close::Armed.moved(0.6), Close::No);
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
    fn slides_settle_on_a_neighbour() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let settle = |left, right, samples: &[(u64, f64)], end| {
            let mut tracking = Tracking::new(Follows::Pages {
                start: 0.0,
                offset: 0.0,
                left,
                right,
            });
            for (ms, offset) in samples {
                tracking.add(at(*ms), *offset);
            }
            tracking.page(at(end))
        };
        let flick = [(0, 0.0), (16, 0.03), (32, 0.06)];
        assert_eq!(settle(true, true, &flick, 40), -1);
        assert_eq!(settle(false, true, &flick, 40), 0);
        assert_eq!(settle(true, true, &flick.map(|(t, x)| (t, -x)), 40), 1);
        // Slowly and not far
        assert_eq!(settle(true, true, &[(0, 0.0), (500, 0.1)], 900), 0);
        // Far, but thrown back
        assert_eq!(settle(true, true, &[(0, 0.5), (50, 0.3)], 55), 0);
        assert_eq!(settle(true, true, &[(0, 0.0), (500, 0.4)], 900), -1);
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
