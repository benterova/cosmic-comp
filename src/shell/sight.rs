// SPDX-License-Identifier: GPL-3.0-only

//! Which windows nobody can see.
//!
//! In tablet mode one application has the screen for itself, and those below it are not drawn.
//! Browsers and the like go on drawing and decoding for them unless they are told. So a window that
//! is covered, minimized, on another workspace or behind the home screen gets the `suspended` state
//! and no frame callbacks, and so do all of them while the session is locked or the screen is off.
//! A window that is captured is seen by somebody.
//!
//! It gets both back before it comes into view: when a finger touches the edge from which it can
//! bring the window back, or, in the row of applications, when it is next to the middle.

use super::{CosmicSurface, Shell, grabs::SeatMoveGrabState, motion::Snapshot, tablet};
use crate::{
    input::edge_swipe::Edge,
    state::State,
    wayland::handlers::{image_copy_capture::SessionHolder, output_power::all_surfaces_off},
};
use calloop::timer::{TimeoutAction, Timer};
use smithay::{
    output::Output,
    utils::{IsAlive, Logical, Size},
    wayland::seat::WaylandFocus,
};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// A window that is out of sight for a shorter time does not notice. Going back and forth between
/// applications costs less this way, and motions and the home screen use its last frame.
const DELAY: Duration = Duration::from_secs(1);
/// How long a window that nobody sees may go on drawing when it got a new size. Otherwise its last
/// frame would keep the old one, half of the screen for example, wherever it is shown.
const RESIZE_TIME: Duration = Duration::from_secs(3);

/// How often it is told to draw in that time
const FRAME_INTERVAL: Duration = Duration::from_millis(50);
/// Whether a timer for that is set
static LOOKS_AGAIN: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Sight {
    /// Since when nobody sees it
    hidden: Mutex<Option<Instant>>,
    suspended: AtomicBool,
    /// The size it has not drawn with yet, and since when
    owed: Mutex<Option<(Option<Size<i32, Logical>>, Instant)>>,
    /// It has drawn with it, but no renderer has seen that.
    imports: AtomicBool,
}

/// Whether any window has to be told when tablet mode ends
static USED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, PartialEq, Eq)]
enum Change {
    None,
    /// Look again after [`DELAY`]
    Hidden,
    Suspend,
    Resume,
}

impl Sight {
    /// Whether it still has time to draw with a new size. `size` is that size, or `None` if it has
    /// drawn with it.
    fn may_draw(&self, size: Option<Option<Size<i32, Logical>>>, now: Instant) -> bool {
        let mut owed = self.owed.lock().unwrap();
        let Some(size) = size else {
            *owed = None;
            return false;
        };
        let (_, since) = match *owed {
            Some(owed) if owed.0 == size => owed,
            _ => *owed.insert((size, now)),
        };
        now.saturating_duration_since(since) < RESIZE_TIME
    }

    fn update(&self, is_seen: bool, now: Instant) -> Change {
        let mut hidden = self.hidden.lock().unwrap();
        if is_seen {
            *hidden = None;
            return match self.suspended.swap(false, Ordering::SeqCst) {
                true => Change::Resume,
                false => Change::None,
            };
        }
        match *hidden {
            None => {
                *hidden = Some(now);
                Change::Hidden
            }
            Some(since) if now.saturating_duration_since(since) >= DELAY => {
                match self.suspended.swap(true, Ordering::SeqCst) {
                    true => Change::None,
                    false => Change::Suspend,
                }
            }
            Some(_) => Change::None,
        }
    }
}

impl CosmicSurface {
    fn sight(&self) -> &Sight {
        self.0.user_data().get_or_insert_threadsafe(Sight::default)
    }

    /// Whether its last frame is from before it got the size it has now.
    pub fn is_outdated(&self) -> bool {
        self.owes_frame()
            || (self.wl_surface()).is_some_and(|surface| Snapshot::is_outdated(&surface))
    }

    /// Whether the renderer has to look at its new content though it does not draw it. That is said
    /// once.
    pub fn take_import(&self) -> bool {
        (self.0.user_data().get::<Sight>())
            .is_some_and(|sight| sight.imports.swap(false, Ordering::Relaxed))
    }

    /// Whether nobody can see this window, so that it neither has to draw nor to be told when to.
    pub fn is_out_of_sight(&self) -> bool {
        (self.0.user_data().get::<Sight>())
            .is_some_and(|sight| sight.suspended.load(Ordering::SeqCst))
    }
}

impl Shell {
    /// The windows on `output` that are seen or about to be.
    fn windows_in_sight(&self, output: &Output) -> Vec<CosmicSurface> {
        let seat = self.seats.last_active();
        let mut windows = Vec::new();
        if (!self.at_home(output) || self.motion.moves_app(output))
            && let Some((previous, active)) = self.workspaces.active(output)
        {
            let previous = previous.map(|(workspace, _)| workspace);
            for workspace in previous.into_iter().chain([active]) {
                windows.extend(workspace.windows_in_sight(seat));
            }
        }
        if let Some(set) = self.workspaces.sets.get(output) {
            windows.extend(set.sticky_layer.mapped().map(|m| m.active_window()));
        }
        if let Some(recents) = self.motion.recents_on(output) {
            windows.extend(recents.near_middle().cloned());
        }
        windows
    }
}

impl State {
    /// Tell the windows whether somebody sees them. Call this at once if one comes into view.
    pub fn refresh_sight(&mut self) {
        let is_used = tablet::mode();
        if !is_used && !USED.load(Ordering::Relaxed) {
            return;
        }
        USED.store(is_used, Ordering::Relaxed);

        let is_dark = all_surfaces_off(self);
        let now = Instant::now();
        let shell = self.common.shell.read();
        let mut seen = Vec::new();
        // These come with their dialogs.
        let mut near = Vec::new();
        if !is_dark && shell.session_lock.is_none() {
            for output in shell.outputs() {
                seen.extend(shell.windows_in_sight(output));
            }
            for seat in shell.seats.iter() {
                if let Some(grab) = seat.user_data().get::<SeatMoveGrabState>()
                    && let Some(grab) = grab.lock().unwrap().as_ref()
                {
                    seen.extend(grab.element().windows().map(|(window, _)| window));
                }
            }
            if let Some((seat, output)) =
                (self.common.edge_swipe.as_ref()).and_then(|swipe| swipe.is_from(Edge::Bottom))
            {
                let (older, newer) = shell.quick_switch_neighbours(output, seat);
                near.extend(older.into_iter().chain(newer));
            }
        }

        let partners = |windows: &[CosmicSurface]| {
            (windows.iter())
                .filter_map(|window| shell.split_partner(window))
                .collect::<Vec<_>>()
        };
        seen.extend(partners(&seen));
        near.extend(partners(&near));

        let mut is_new = false;
        let mut late = Vec::new();
        for workspace in shell.workspaces.spaces() {
            let is_captured =
                !workspace.sessions().is_empty() || !workspace.cursor_sessions().is_empty();
            for window in workspace.all_windows() {
                if !window.alive() {
                    continue;
                }
                let is_seen = !is_used
                    || is_captured
                    || seen.contains(&window)
                    || !window.sessions().is_empty()
                    || !window.cursor_sessions().is_empty()
                    || (!near.is_empty() && near.contains(&shell.main_window(&window)));
                let is_seen = is_seen
                    || !is_dark && {
                        let is_late = window.is_outdated();
                        let may_draw =
                            (window.sight()).may_draw(is_late.then(|| window.pending_size()), now);
                        if may_draw {
                            late.push((window.clone(), workspace.output().clone()));
                        }
                        may_draw
                    };
                match window.sight().update(is_seen, now) {
                    Change::None => {}
                    Change::Hidden => is_new = true,
                    change => {
                        let suspended = change == Change::Suspend;
                        window.set_suspended(suspended);
                        window.send_configure();
                        if !suspended {
                            // It may have waited for this one since it went out of sight.
                            window.send_frame(
                                workspace.output(),
                                self.common.clock.now(),
                                Some(Duration::ZERO),
                                |_, _| None,
                            );
                        }
                    }
                }
            }
        }
        drop(shell);
        // Nothing on screen changes for these, so nobody else tells them when to draw.
        for (window, output) in &late {
            if !window.owes_frame() {
                window.sight().imports.store(true, Ordering::Relaxed);
                self.backend.schedule_render(output);
            }
            let now = self.common.clock.now();
            window.send_frame(output, now, Some(Duration::ZERO), |_, _| None);
        }
        if !late.is_empty() && !LOOKS_AGAIN.swap(true, Ordering::Relaxed) {
            let timer = self.common.event_loop_handle.insert_source(
                Timer::from_duration(FRAME_INTERVAL),
                |_, _, state| {
                    LOOKS_AGAIN.store(false, Ordering::Relaxed);
                    state.refresh_sight();
                    TimeoutAction::Drop
                },
            );
            if timer.is_err() {
                LOOKS_AGAIN.store(false, Ordering::Relaxed);
            }
        }
        if is_new {
            let _ = self.common.event_loop_handle.insert_source(
                Timer::from_duration(DELAY + Duration::from_millis(20)),
                |_, _, state| {
                    state.refresh_sight();
                    TimeoutAction::Drop
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_with_a_new_size_first() {
        let sight = Sight::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let (half, full) = (Some(Size::new(632, 780)), Some(Size::new(1280, 780)));
        assert!(!sight.may_draw(None, at(0)));
        assert!(sight.may_draw(Some(full), at(0)));
        assert!(sight.may_draw(Some(full), at(2900)));
        // It does not draw at all.
        assert!(!sight.may_draw(Some(full), at(3000)));
        assert!(!sight.may_draw(Some(full), at(60_000)));
        // Another size, and this one it draws
        assert!(sight.may_draw(Some(half), at(61_000)));
        assert!(!sight.may_draw(None, at(61_100)));
        assert!(sight.may_draw(Some(half), at(70_000)));
    }

    #[test]
    fn suspends_late_and_resumes_at_once() {
        let sight = Sight::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(sight.update(true, at(0)), Change::None);
        assert_eq!(sight.update(false, at(0)), Change::Hidden);
        assert_eq!(sight.update(false, at(500)), Change::None);
        // Seen for a moment, so the time starts again
        assert_eq!(sight.update(true, at(600)), Change::None);
        assert_eq!(sight.update(false, at(700)), Change::Hidden);
        assert_eq!(sight.update(false, at(1200)), Change::None);
        assert_eq!(sight.update(false, at(1700)), Change::Suspend);
        assert_eq!(sight.update(false, at(9000)), Change::None);
        assert_eq!(sight.update(true, at(9100)), Change::Resume);
        assert_eq!(sight.update(true, at(9200)), Change::None);
    }
}
