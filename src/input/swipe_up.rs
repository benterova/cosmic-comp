// SPDX-License-Identifier: GPL-3.0-only

//! What a finger that comes up from the bottom edge wants.
//!
//! This follows Android, so that its users find what they know: the rules and the values are those
//! of Launcher3 in AOSP (`MotionPauseDetector`, `AbsSwipeUpHandler`, `OtherActivityInputConsumer`
//! and `dimens.xml`, Apache-2.0), written anew. A swipe up goes home, whether it is long or short,
//! fast or slow. The overview needs a clear stop on the way. A throw to the side leads to the
//! application beside the one on screen.

use crate::utils::prelude::Global;
use smithay::{backend::input::InputTime, utils::Point};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// All speeds are in logical pixels per millisecond, all distances in logical pixels.
pub mod tuning {
    use std::time::Duration;

    /// Two samples in a row below this speed are a pause.
    pub const VERY_SLOW: f64 = 0.0285;
    /// The first pause is also seen when the speed drops to this part from one sample to the next,
    pub const RAPID_DECELERATION: f64 = 0.6;
    /// but only below this speed.
    pub const SOMEWHAT_FAST: f64 = 0.285;
    /// It takes this speed to go on after a pause.
    pub const FAST: f64 = 1.4;
    /// A finger that is not heard of for so long has paused.
    pub const FORCE_PAUSE: Duration = Duration::from_millis(300);
    /// Below this height there is no pause, and a slow finger goes back to the application.
    pub const MIN_HEIGHT: f64 = 36.0;
    /// Lifting the finger at this speed is a throw.
    pub const FLING: f64 = 0.5;
    /// A movement flatter than this, in degrees, goes to the application beside.
    pub const SIDEWAYS_ANGLE: f64 = 15.0;
    /// An application that has come in this far stays, as a part of its width.
    pub const PAGE: f64 = 0.4;
    /// A throw to the side has to cover at least this distance.
    pub const MIN_FLING_DISTANCE: f64 = 25.0;
}
use tuning::*;

/// The speed is measured over this time.
const HORIZON: f64 = 100.0;
/// A finger that was silent for longer than this had stopped.
const STOPPED: f64 = 40.0;
/// The fingers of a hand are lifted within this time. The speed is that of the first one.
pub const LIFTING: f64 = 150.0;

/// Where to go when the finger is lifted
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Home,
    Recents,
    /// Back to where it came from
    Stay,
    /// The application at this side: -1 is on the left, 1 on the right
    Beside(i32),
}

#[derive(Debug)]
pub struct SwipeUp {
    start: Point<f64, Global>,
    /// Time in milliseconds and position
    samples: VecDeque<(f64, Point<f64, Global>)>,
    /// When the last sample has arrived
    last: Instant,
    /// Upward speed at the previous sample
    previous: Option<f64>,
    paused: bool,
    has_paused: bool,
    /// When the first of several fingers was lifted, and the speed then
    lifted: Option<(f64, (f64, f64))>,
}

fn millis(time: InputTime) -> f64 {
    time.micros() as f64 / 1000.0
}

/// The slope of the parabola that fits `points` best, at time 0. The time of all of them is 0 or
/// less. Compared to the slope between the first and the last point this sees a finger slow down
/// early.
fn slope(points: impl Iterator<Item = (f64, f64)>) -> f64 {
    let (mut n, mut t1, mut t2, mut t3, mut t4) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let (mut x0, mut x1, mut x2) = (0.0, 0.0, 0.0);
    for (t, x) in points {
        n += 1.0;
        t1 += t;
        t2 += t * t;
        t3 += t * t * t;
        t4 += t * t * t * t;
        x0 += x;
        x1 += t * x;
        x2 += t * t * x;
    }
    // The means are taken out, two equations are left.
    let (tt, tq, qq) = (t2 - t1 * t1 / n, t3 - t1 * t2 / n, t4 - t2 * t2 / n);
    let (tx, qx) = (x1 - t1 * x0 / n, x2 - t2 * x0 / n);
    let determinant = tt * qq - tq * tq;
    if n >= 3.0 && determinant > 1e-6 {
        (tx * qq - qx * tq) / determinant
    } else if n >= 2.0 && tt > 0.0 {
        tx / tt
    } else {
        0.0
    }
}

impl SwipeUp {
    pub fn new(start: Point<f64, Global>, time: InputTime) -> Self {
        SwipeUp {
            start,
            samples: VecDeque::from([(millis(time), start)]),
            last: Instant::now(),
            previous: None,
            paused: false,
            has_paused: false,
            lifted: None,
        }
    }

    /// The finger has moved. `may_pause` is whether there is something to do for a pause.
    pub fn add(&mut self, time: InputTime, position: Point<f64, Global>, may_pause: bool) {
        let time = millis(time);
        self.last = Instant::now();
        match self.samples.back_mut() {
            Some(last) if time <= last.0 => last.1 = position,
            Some(last) if time - last.0 > STOPPED => {
                self.samples.clear();
                self.samples.push_back((time, position));
            }
            _ => self.samples.push_back((time, position)),
        }
        while time - self.samples[0].0 > HORIZON {
            self.samples.pop_front();
        }

        let speed = self.speed().1;
        let previous = self.previous.replace(speed);
        let allowed = may_pause && self.height() >= MIN_HEIGHT && !self.is_sideways();
        self.paused = allowed && previous.is_some_and(|previous| self.pauses(speed, previous));
        self.has_paused |= self.paused;
    }

    fn pauses(&self, speed: f64, previous: f64) -> bool {
        let turns = (speed < 0.0) != (previous < 0.0);
        let (speed, previous) = (speed.abs(), previous.abs());
        if self.paused {
            speed < FAST || previous < FAST
        } else if turns {
            false
        } else {
            let slow = speed < VERY_SLOW && previous < VERY_SLOW;
            let stops = speed < RAPID_DECELERATION * previous && speed < SOMEWHAT_FAST;
            slow || (stops && !self.has_paused)
        }
    }

    /// Nothing was heard of the finger. Returns how long to wait until that is a pause.
    pub fn rests(&mut self, may_pause: bool) -> Option<Duration> {
        let left = FORCE_PAUSE.checked_sub(self.last.elapsed());
        if left.is_none_or(|left| left.is_zero()) {
            self.paused = may_pause && self.height() >= MIN_HEIGHT && !self.is_sideways();
            self.has_paused |= self.paused;
            return None;
        }
        left
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    fn position(&self) -> Point<f64, Global> {
        self.samples.back().map_or(self.start, |(_, last)| *last)
    }

    /// How far it is above the point where it came down
    pub fn height(&self) -> f64 {
        self.start.y - self.position().y
    }

    /// Whether the movement so far is along the edge
    pub fn is_sideways(&self) -> bool {
        let along = (self.position().x - self.start.x).abs();
        self.height() <= along * SIDEWAYS_ANGLE.to_radians().tan()
    }

    /// To the right and upwards
    fn speed(&self) -> (f64, f64) {
        let Some((now, _)) = self.samples.back() else {
            return (0.0, 0.0);
        };
        let points = |value: fn(&Point<f64, Global>) -> f64| {
            self.samples.iter().map(move |(t, at)| (t - now, value(at)))
        };
        (slope(points(|at| at.x)), -slope(points(|at| at.y)))
    }

    /// One of several fingers is lifted. The others may follow at once.
    pub fn finger_lifted(&mut self, time: InputTime) {
        let now = millis(time);
        if self.lifted.is_none_or(|(then, _)| now - then > LIFTING) {
            self.lifted = None;
            self.lifted = Some((now, self.release_speed(time)));
        }
    }

    /// The speed to the right and upwards when the finger is lifted
    pub fn release_speed(&self, time: InputTime) -> (f64, f64) {
        if let Some((then, speed)) = self.lifted
            && millis(time) - then <= LIFTING
        {
            return speed;
        }
        match self.samples.back() {
            Some((last, _)) if millis(time) - last <= STOPPED => self.speed(),
            _ => (0.0, 0.0),
        }
    }

    /// Where to go if the finger is lifted now. The application on screen is `aside` to the right
    /// of its place and `width` wide. `left` and `right` tell whether there is one beside it.
    pub fn target(
        &self,
        time: InputTime,
        aside: f64,
        width: f64,
        left: bool,
        right: bool,
    ) -> Target {
        let (sideways, up) = self.release_speed(time);
        let throws_aside = sideways.abs() > FLING && aside.abs() > MIN_FLING_DISTANCE;
        let is_beside = if throws_aside {
            // Throwing back what has come in is no way to the other side.
            sideways.signum() == aside.signum()
        } else {
            aside.abs() > PAGE * width
        };
        let beside = match aside > 0.0 {
            _ if !is_beside => None,
            true => left.then_some(Target::Beside(-1)),
            false => right.then_some(Target::Beside(1)),
        };

        if !self.paused && up.abs() > FLING {
            // A throw. If it is diagonal, the faster direction counts.
            return match beside {
                Some(beside) if sideways.abs() > up.abs() => beside,
                _ if up > 0.0 => Target::Home,
                _ => Target::Stay,
            };
        }
        match beside {
            Some(beside) if throws_aside => beside,
            _ if self.paused => Target::Recents,
            Some(beside) => beside,
            // A finger that is lifted while it does not move at all has not turned around.
            _ if up >= 0.0 && self.height() >= MIN_HEIGHT && !self.is_sideways() => Target::Home,
            _ => Target::Stay,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A finger seen 90 times per second, as the tablet does it. It goes through `path`: position
    /// and the time to get there in milliseconds. It speeds up and slows down between two points
    /// if `eases`.
    fn swipe(path: &[(f64, f64, f64)], eases: bool) -> (SwipeUp, InputTime, Vec<bool>) {
        let start = Point::from((path[0].0, path[0].1));
        let at = |ms: f64| InputTime::from_micros((ms * 1000.0) as u64);
        let mut now = 1000.0;
        let mut swipe = SwipeUp::new(start, at(now));
        let mut paused = Vec::new();
        for step in path.windows(2) {
            let ((x0, y0, _), (x1, y1, duration)) = (step[0], step[1]);
            let count = (duration / 11.1).round();
            for i in 1..=count as u32 {
                now += 11.1;
                let part = i as f64 / count;
                let part = match eases {
                    true => part * part * (3.0 - 2.0 * part),
                    false => part,
                };
                // The panel knows whole pixels only, and is silent if nothing changes.
                let position = Point::from((
                    (x0 + (x1 - x0) * part).round(),
                    (y0 + (y1 - y0) * part).round(),
                ));
                if position != swipe.position() {
                    swipe.add(at(now), position, true);
                }
                paused.push(swipe.is_paused());
            }
        }
        (swipe, at(now + 8.0), paused)
    }

    fn target(path: &[(f64, f64, f64)], eases: bool) -> Target {
        let (swipe, time, _) = swipe(path, eases);
        let aside = swipe.position().x - swipe.start.x;
        swipe.target(time, aside, 1280.0, true, true)
    }

    #[test]
    fn a_flick_goes_home() {
        assert_eq!(
            target(&[(640.0, 795.0, 0.0), (645.0, 700.0, 70.0)], false),
            Target::Home
        );
    }

    #[test]
    fn a_slow_long_drag_goes_home() {
        for duration in [400.0, 900.0, 2000.0, 3000.0] {
            let path = [(640.0, 795.0, 0.0), (660.0, 300.0, duration)];
            let (_, _, paused) = swipe(&path, false);
            assert!(!paused.contains(&true), "{duration}");
            assert_eq!(target(&path, false), Target::Home, "{duration}");
        }
    }

    #[test]
    fn a_stop_opens_the_overview() {
        let path = [
            (640.0, 795.0, 0.0),
            (640.0, 500.0, 300.0),
            (640.0, 498.0, 200.0),
        ];
        let (swipe, time, paused) = swipe(&path, true);
        assert!(!paused[..12].contains(&true));
        assert!(swipe.is_paused());
        assert_eq!(swipe.target(time, 0.0, 1280.0, true, true), Target::Recents);
    }

    #[test]
    fn a_finger_that_is_silent_has_paused() {
        let (mut swipe, time, _) = swipe(&[(640.0, 795.0, 0.0), (640.0, 500.0, 200.0)], false);
        assert!(!swipe.is_paused());
        assert!(swipe.rests(true).is_some());
        swipe.last = Instant::now() - FORCE_PAUSE;
        assert_eq!(swipe.rests(true), None);
        assert!(swipe.is_paused());
        assert_eq!(swipe.target(time, 0.0, 1280.0, true, true), Target::Recents);
    }

    #[test]
    fn going_on_after_a_stop_goes_home() {
        let path = [
            (640.0, 795.0, 0.0),
            (640.0, 550.0, 300.0),
            (640.0, 548.0, 200.0),
            (640.0, 250.0, 120.0),
        ];
        let (swipe, _, paused) = swipe(&path, false);
        assert!(paused.contains(&true));
        assert!(!swipe.is_paused());
        assert_eq!(target(&path, false), Target::Home);
    }

    #[test]
    fn turning_around_stays() {
        let path = [
            (640.0, 795.0, 0.0),
            (640.0, 500.0, 200.0),
            (640.0, 700.0, 120.0),
        ];
        assert_eq!(target(&path, false), Target::Stay);
        // Slowly back to the edge
        let path = [
            (640.0, 795.0, 0.0),
            (640.0, 600.0, 200.0),
            (640.0, 780.0, 900.0),
        ];
        assert_eq!(target(&path, false), Target::Stay);
        // Next to nothing
        assert_eq!(
            target(&[(640.0, 795.0, 0.0), (640.0, 770.0, 300.0)], false),
            Target::Stay
        );
    }

    #[test]
    fn a_throw_to_the_side_switches() {
        for (path, expected) in [
            (
                [(640.0, 795.0, 0.0), (740.0, 790.0, 90.0)],
                Target::Beside(-1),
            ),
            (
                [(640.0, 795.0, 0.0), (540.0, 790.0, 90.0)],
                Target::Beside(1),
            ),
            // A thumb moves in an arc.
            (
                [(640.0, 795.0, 0.0), (840.0, 700.0, 150.0)],
                Target::Beside(-1),
            ),
            ([(640.0, 795.0, 0.0), (720.0, 600.0, 150.0)], Target::Home),
            // Slowly
            ([(640.0, 795.0, 0.0), (800.0, 790.0, 900.0)], Target::Stay),
            (
                [(640.0, 795.0, 0.0), (1200.0, 790.0, 1900.0)],
                Target::Beside(-1),
            ),
        ] {
            assert_eq!(target(&path, false), expected, "{path:?}");
        }
        let (swipe, time, _) = swipe(&[(640.0, 795.0, 0.0), (740.0, 790.0, 90.0)], false);
        assert_eq!(swipe.target(time, 100.0, 1280.0, false, true), Target::Stay);
        // Thrown back
        assert_eq!(swipe.target(time, -300.0, 1280.0, true, true), Target::Stay);
    }

    #[test]
    fn fingers_are_lifted_one_after_the_other() {
        let (mut swipe, time, _) = swipe(&[(640.0, 500.0, 0.0), (740.0, 495.0, 90.0)], false);
        let after = |ms: u64| InputTime::from_micros(time.micros() + ms * 1000);
        swipe.finger_lifted(time);
        swipe.finger_lifted(after(60));
        let target = |ms| swipe.target(after(ms), 100.0, 1280.0, true, true);
        assert_eq!(target(100), Target::Beside(-1));
        // The others have stayed.
        assert_eq!(target(400), Target::Stay);
    }

    #[test]
    fn the_slope_is_that_at_the_end() {
        let points =
            |f: fn(f64) -> f64| (0..9).map(move |i| (-11.0 * i as f64, f(-11.0 * i as f64)));
        assert!((slope(points(|t| 3.0 * t + 7.0)) - 3.0).abs() < 1e-6);
        assert!((slope(points(|t| 0.01 * t * t + 0.5 * t)) - 0.5).abs() < 1e-6);
        assert_eq!(slope(points(|_| 1.0).take(1)), 0.0);
        assert!((slope(points(|t| 2.0 * t).take(2)) - 2.0).abs() < 1e-6);
    }
}
