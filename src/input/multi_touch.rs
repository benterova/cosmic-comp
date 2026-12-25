// SPDX-License-Identifier: GPL-3.0-only

//! Gestures with four or five fingers anywhere on the screen, as on an iPad: a pinch goes home, a
//! swipe up goes home or to the overview, a swipe to the side to the next application.
//!
//! One to three fingers belong to the client, always and at once. Only when the fourth one lands
//! soon after the first, the client loses all of them, and none of them gets through to anything
//! until all are lifted. On the on-screen keyboard several quick fingers are nothing special: it has
//! typed the first letter when the second finger lands, and nobody could take that back. So at most
//! one finger may be there, and then all of them have to move together as well.
//!
//! [`Hand`] finds out what the fingers do and knows nothing of the rest. What follows them is the
//! same as for one finger from the bottom edge: they are passed on as a single one in their middle,
//! see [`edge_swipe`](super::edge_swipe) and [`recents`](super::recents).

use super::osk::is_keyboard;
use crate::{
    shell::{
        SeatExt,
        focus::target::KeyboardFocusTarget,
        tablet::{self, LayerMapExt},
    },
    state::State,
    utils::prelude::*,
};
use cosmic_comp_config::EdgeSwipeAction;
use smithay::{
    backend::input::{InputTime, TouchSlot},
    desktop::layer_map_for_output,
    input::{Seat, touch::TouchDownGrab},
    output::Output,
    utils::{IsAlive, Point},
};

/// So many fingers make a gesture,
const FINGERS: usize = 4;
/// and it goes on as long as there are so many.
const FINGERS_LEFT: usize = 3;
/// The fourth finger has to land within this time after the first, in milliseconds.
const WINDOW: f64 = 150.0;
/// With a finger on the keyboard they have to move by this time after the first has landed,
const KEYS_WINDOW: f64 = 500.0;
/// three of them at least this far
const KEYS_DISTANCE: f64 = 24.0;
/// and the others at least this far, which a tap does not.
const KEYS_LEAST: f64 = 8.0;
/// Movement below this says nothing about the direction.
const JITTER: f64 = 10.0;
/// In a swipe every finger goes at least this part of the common way. In a pinch the thumb rests
/// or comes towards the others.
const TOGETHER: f64 = 0.5;
/// It is a pinch when the two outermost fingers have come this much closer
const PINCH_DISTANCE: f64 = 16.0;
/// at so many steps in a row. One finger may be seen to move a little later than the others.
const PINCH_STEPS: u32 = 2;
/// A common way of this length is a swipe even if a finger stays behind.
const SWIPE_ANYWAY: f64 = 40.0;
/// Fingers closer than this do not make anything smaller.
const MIN_SPREAD: f64 = 60.0;

/// The one finger that stands for all of them
const SLOT: u32 = u32::MAX;

type Place = Point<f64, Global>;

#[derive(Debug, Clone, Copy)]
struct Finger<S> {
    id: S,
    /// When it has landed, in milliseconds
    since: f64,
    on_keys: bool,
    /// Where it was when it landed or the gesture began
    start: Place,
    /// Where it was at the last step
    last: Place,
    at: Place,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Unknown,
    Swipe,
    /// With the size and the way when that was clear, so that nothing jumps
    Pinch(f64, Place),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Every finger is on its own.
    Apart,
    /// There are enough of them, but one is on the keyboard.
    OnKeys,
    Together {
        kind: Kind,
        /// How far they have moved, all taken together
        way: Place,
        /// How far apart they are, compared to the beginning
        scale: f64,
        /// How much closer the outermost ones have come
        closer: f64,
        /// Steps in a row that look like a pinch
        pinches: u32,
    },
    /// The gesture is over, but there are still fingers.
    Over,
}

/// What the fingers do together
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// They are taken away from the client. This is their middle.
    Begins(Place),
    /// How far they have moved
    Swipe(Place),
    /// The size as a part of what it was, and how far they have moved
    Pinch(f64, Place),
}

/// What becomes of the event of a finger
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// It is for the client
    Passes,
    /// It is part of a gesture or left over from one
    Swallowed,
    /// The same, and the gesture has ended
    Ends,
}

/// The fingers on the screen. All distances are in logical pixels.
#[derive(Debug)]
pub struct Hand<S> {
    fingers: Vec<Finger<S>>,
    phase: Phase,
}

impl<S> Default for Hand<S> {
    fn default() -> Self {
        Hand {
            fingers: Vec::with_capacity(10),
            phase: Phase::Apart,
        }
    }
}

fn length(point: Place) -> f64 {
    point.x.hypot(point.y)
}

impl<S: PartialEq> Hand<S> {
    pub fn is_empty(&self) -> bool {
        self.fingers.is_empty()
    }

    /// Whether the next finger may begin a gesture.
    pub fn needs_one(&self) -> bool {
        self.phase == Phase::Apart && self.fingers.len() + 1 >= FINGERS
    }

    /// All fingers are gone or belong to something else.
    pub fn clear(&mut self) {
        self.fingers.clear();
        self.phase = Phase::Apart;
    }

    /// A finger lands. `may_begin` is whether there may be a gesture now. If this returns a step,
    /// the finger is part of it; ask [`is_held`](Self::is_held) otherwise.
    pub fn down(
        &mut self,
        id: S,
        at: Place,
        time: f64,
        on_keys: bool,
        may_begin: bool,
    ) -> Option<Step> {
        // Nobody has told that the last one with this name is gone.
        self.fingers.retain(|finger| finger.id != id);
        self.fingers.push(Finger {
            id,
            since: time,
            on_keys,
            start: at,
            last: at,
            at,
        });
        if self.phase != Phase::Apart || self.fingers.len() < FINGERS || !may_begin {
            return None;
        }
        // This leaves out a palm that rests, and fingers that came one after the other.
        if time - self.first() > WINDOW {
            return None;
        }
        match self.fingers.iter().filter(|finger| finger.on_keys).count() {
            0 => Some(self.begin()),
            1 => {
                self.phase = Phase::OnKeys;
                None
            }
            // They type.
            _ => None,
        }
    }

    /// When the first one has landed
    fn first(&self) -> f64 {
        (self.fingers.iter()).fold(f64::INFINITY, |first, finger| first.min(finger.since))
    }

    fn begin(&mut self) -> Step {
        for finger in &mut self.fingers {
            finger.start = finger.at;
            finger.last = finger.at;
        }
        self.phase = Phase::Together {
            kind: Kind::Unknown,
            way: Point::default(),
            scale: 1.0,
            closer: 0.0,
            pinches: 0,
        };
        let sum = (self.fingers.iter()).fold(Place::default(), |sum, finger| sum + finger.at);
        Step::Begins(sum.downscale(self.fingers.len() as f64))
    }

    /// Whether no client gets the fingers.
    pub fn is_held(&self) -> bool {
        matches!(self.phase, Phase::Together { .. } | Phase::Over)
    }

    /// A finger has moved. Returns whether no client gets to know.
    pub fn motion(&mut self, id: S, at: Place) -> bool {
        if let Some(finger) = self.fingers.iter_mut().find(|finger| finger.id == id) {
            finger.at = at;
        }
        self.is_held()
    }

    /// How far apart the outermost fingers are, now and at the last step
    fn spread(&self) -> (f64, f64) {
        let (mut now, mut last) = (MIN_SPREAD, MIN_SPREAD);
        for (idx, a) in self.fingers.iter().enumerate() {
            for b in &self.fingers[idx + 1..] {
                now = now.max(length(a.at - b.at));
                last = last.max(length(a.last - b.last));
            }
        }
        (now, last)
    }

    /// All fingers that have moved at the same time were told of. Fingers may come and go in
    /// between without a jump, because only what the present ones have done since the last step
    /// counts.
    pub fn step(&mut self, time: f64) -> Option<Step> {
        match self.phase {
            Phase::OnKeys => {
                let ways = || (self.fingers.iter()).map(|finger| length(finger.at - finger.start));
                let move_together = ways().all(|way| way >= KEYS_LEAST)
                    && ways().filter(|way| *way >= KEYS_DISTANCE).count() >= FINGERS_LEFT;
                if time - self.first() > KEYS_WINDOW {
                    self.phase = Phase::Apart;
                } else if move_together {
                    return Some(self.begin());
                }
                None
            }
            Phase::Together {
                mut kind,
                mut way,
                mut scale,
                mut closer,
                mut pinches,
            } => {
                if self.fingers.iter().all(|finger| finger.at == finger.last) {
                    return None;
                }
                let (now, last) = self.spread();
                scale *= now / last;
                closer += last - now;
                let count = self.fingers.len() as f64;
                for finger in &mut self.fingers {
                    way += (finger.at - finger.last).downscale(count);
                    finger.last = finger.at;
                }
                if kind == Kind::Unknown {
                    let length = length(way);
                    // How far the slowest finger has come in the common direction
                    let least = (self.fingers.iter())
                        .map(|finger| finger.at - finger.start)
                        .map(|own| (own.x * way.x + own.y * way.y) / length.max(1.0))
                        .fold(f64::INFINITY, f64::min);
                    if length >= JITTER && least >= TOGETHER * length {
                        kind = Kind::Swipe;
                    } else if closer.abs() >= PINCH_DISTANCE {
                        pinches += 1;
                        if pinches >= PINCH_STEPS {
                            kind = Kind::Pinch(scale, way);
                        }
                    } else {
                        pinches = 0;
                        if length >= SWIPE_ANYWAY {
                            kind = Kind::Swipe;
                        }
                    }
                }
                self.phase = Phase::Together {
                    kind,
                    way,
                    scale,
                    closer,
                    pinches,
                };
                match kind {
                    Kind::Unknown => None,
                    Kind::Swipe => Some(Step::Swipe(way)),
                    Kind::Pinch(from, start) => Some(Step::Pinch(scale / from, way - start)),
                }
            }
            Phase::Apart | Phase::Over => None,
        }
    }

    /// A finger is lifted. Take a [`step`](Self::step) before.
    pub fn up(&mut self, id: S) -> Fate {
        self.fingers.retain(|finger| finger.id != id);
        let fate = match self.phase {
            Phase::OnKeys => {
                // It was a tap.
                self.phase = Phase::Apart;
                Fate::Passes
            }
            Phase::Apart => Fate::Passes,
            Phase::Together { .. } if self.fingers.len() < FINGERS_LEFT => {
                self.phase = Phase::Over;
                Fate::Ends
            }
            Phase::Together { .. } | Phase::Over => Fate::Swallowed,
        };
        if self.fingers.is_empty() {
            self.phase = Phase::Apart;
        }
        fate
    }
}

/// The fingers on the screen and what they have changed before they turned out to be a gesture
#[derive(Debug, Default)]
pub struct MultiTouch {
    hand: Hand<TouchSlot>,
    /// Where they were taken together, and whose they are
    middle: Place,
    seat: Option<(Seat<State>, Output)>,
    /// What had the focus when the first one landed
    focus: Option<KeyboardFocusTarget>,
}

fn millis(time: InputTime) -> f64 {
    time.micros() as f64 / 1000.0
}

fn slot() -> TouchSlot {
    Some(SLOT).into()
}

impl State {
    fn multi_touch_may_begin(&self, seat: &Seat<State>, output: &Output) -> bool {
        let config = &self.common.config.cosmic_conf;
        let swipes = &config.touch_edge_swipes;
        // A menu or something that is dragged has the fingers. One that a client has is a grab too.
        let is_grabbed = || {
            seat.get_touch()
                .and_then(|touch| touch.with_grab(|_, grab| !grab.is::<TouchDownGrab<State>>()))
                == Some(true)
        };
        // The picker for a part of the screen
        let picks = || {
            let map = layer_map_for_output(output);
            map.layers().any(|layer| layer.namespace() == "screenshot")
        };
        tablet::mode()
            && config.tablet_multitouch_gestures
            && swipes.enabled
            && swipes.bottom != EdgeSwipeAction::None
            && self.common.shell.read().session_lock.is_none()
            && !is_grabbed()
            && !picks()
    }

    /// Tell of a new finger. Returns `true` if nothing else may get it.
    pub fn multi_touch_down(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        position: Place,
        slot: TouchSlot,
        time: InputTime,
    ) -> bool {
        if self.common.multi_touch.hand.is_empty() {
            self.common.multi_touch.focus = seat.get_keyboard().and_then(|k| k.current_focus());
            self.common.shell.write().use_order.forget_settled();
        }
        let may_begin =
            self.common.multi_touch.hand.needs_one() && self.multi_touch_may_begin(seat, output);
        let on_keys = {
            let point = (position - output.geometry().loc.to_f64()).as_logical();
            let map = layer_map_for_output(output);
            map.layers().any(|layer| {
                is_keyboard(layer.namespace())
                    && (map.placed_layer_geometry(layer))
                        .is_some_and(|geometry| geometry.to_f64().contains(point))
            })
        };
        let hand = &mut self.common.multi_touch.hand;
        let step = hand.down(slot, position, millis(time), on_keys, may_begin);
        let is_held = hand.is_held();
        if let Some(step) = step {
            self.common.multi_touch.seat = Some((seat.clone(), output.clone()));
            self.multi_touch_step(step, time);
        } else if self.common.multi_touch.seat.is_none() {
            self.common.multi_touch.seat = Some((seat.clone(), output.clone()));
        }
        is_held
    }

    /// Returns `true` if nothing else may get to know.
    pub fn multi_touch_motion(&mut self, slot: TouchSlot, position: Place) -> bool {
        self.common.multi_touch.hand.motion(slot, position)
    }

    /// All that happened at the same time was told.
    pub fn multi_touch_frame(&mut self, time: InputTime) {
        if let Some(step) = self.common.multi_touch.hand.step(millis(time)) {
            self.multi_touch_step(step, time);
        }
    }

    /// Returns `true` if nothing else may get to know.
    pub fn multi_touch_up(&mut self, lifted: TouchSlot, time: InputTime) -> bool {
        if self.common.multi_touch.hand.is_held() {
            self.multi_touch_frame(time);
            self.edge_swipe_finger_lifted(time);
            self.recents_finger_lifted(time);
        }
        let fate = self.common.multi_touch.hand.up(lifted);
        if fate == Fate::Ends && !self.recents_up(Some(slot()), time) {
            self.edge_swipe_up(slot(), time);
        }
        if self.common.multi_touch.hand.is_empty() {
            self.common.multi_touch.seat = None;
            self.common.multi_touch.focus = None;
        }
        fate != Fate::Passes
    }

    /// The fingers are gone or belong to something else now.
    pub fn multi_touch_forget(&mut self) {
        self.common.multi_touch.hand.clear();
        self.common.multi_touch.seat = None;
        self.common.multi_touch.focus = None;
    }

    fn multi_touch_step(&mut self, step: Step, time: InputTime) {
        let Some((seat, output)) = self.common.multi_touch.seat.clone() else {
            return;
        };
        let middle = self.common.multi_touch.middle;
        match step {
            Step::Begins(middle) => {
                self.common.multi_touch.middle = middle;
                self.multi_touch_begin(&seat, &output, middle, time);
            }
            Step::Swipe(way) => {
                let position = middle + way;
                if !self.recents_motion(Some(slot()), position, time) {
                    self.edge_swipe_motion(slot(), position, time);
                }
            }
            Step::Pinch(scale, way) => {
                // In the overview this is a swipe up beside the cards.
                let height = output.geometry().size.h as f64;
                let up = Point::from((0.0, -0.6 * (1.0 - scale) * height));
                if !self.recents_motion(Some(slot()), middle + up, time) {
                    self.edge_swipe_pinch(scale, middle, way, time);
                }
            }
        }
    }

    /// Take the fingers away from whatever has got them, and take back what they have done.
    fn multi_touch_begin(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        middle: Place,
        time: InputTime,
    ) {
        self.recents_cancel();
        self.divider_cancel();
        self.edge_swipe_cancel();
        self.loupe_drop();
        self.cancel_client_touches();

        let before = self.common.multi_touch.focus.take();
        let focus = seat.get_keyboard().and_then(|k| k.current_focus());
        if before != focus
            && let Some(before) = before.filter(|before| before.alive())
        {
            Shell::set_focus(self, Some(&before), seat, None, false);
        }
        // The fingers did not mean to work with the application.
        self.common.shell.write().use_order.unsettle();

        seat.set_active_output(output);
        if !self.recents_fingers_down(seat, output, middle, slot(), time) {
            self.edge_swipe_fingers_down(seat, output, middle, slot(), time);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HAND: [(f64, f64); 5] = [
        (400.0, 500.0),
        (470.0, 380.0),
        (540.0, 350.0),
        (610.0, 370.0),
        (670.0, 430.0),
    ];

    fn p(at: (f64, f64)) -> Place {
        Point::from(at)
    }

    /// Lets the fingers of [`HAND`] land at these times, the first `keys` of them on the keyboard.
    fn land(times: &[f64], keys: usize) -> (Hand<usize>, Option<Step>) {
        let mut hand = Hand::default();
        let mut begins = None;
        for (id, time) in times.iter().enumerate() {
            begins = begins.or(hand.down(id, p(HAND[id]), *time, id < keys, true));
        }
        (hand, begins)
    }

    /// Moves the fingers by what `way` returns for a finger and a part of the time, in ten steps.
    fn drag(
        hand: &mut Hand<usize>,
        count: usize,
        way: impl Fn(usize, f64) -> (f64, f64),
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        for i in 1..=10 {
            for id in 0..count {
                hand.motion(id, p(HAND[id]) + p(way(id, i as f64 / 10.0)));
            }
            steps.extend(hand.step(200.0 + 11.0 * i as f64));
        }
        steps
    }

    /// Towards the middle of the hand
    fn pinch(id: usize, part: f64) -> (f64, f64) {
        (
            (540.0 - HAND[id].0) * 0.6 * part,
            (410.0 - HAND[id].1) * 0.6 * part,
        )
    }

    #[test]
    fn up_to_three_fingers_belong_to_the_client() {
        for count in 1..=3 {
            let (mut hand, begins) = land(&vec![0.0; count], 0);
            assert_eq!(begins, None);
            assert!(drag(&mut hand, count, pinch).is_empty());
            assert!(drag(&mut hand, count, |_, part| (0.0, -300.0 * part)).is_empty());
            for id in 0..count {
                assert!(!hand.motion(id, p((1.0, 1.0))));
                assert_eq!(hand.up(id), Fate::Passes);
            }
            assert!(hand.is_empty());
        }
    }

    #[test]
    fn four_fingers_have_to_land_together() {
        let (hand, begins) = land(&[0.0, 40.0, 90.0, 150.0], 0);
        assert_eq!(begins, Some(Step::Begins(p((505.0, 400.0)))));
        assert!(hand.is_held());
        for times in [
            [0.0, 40.0, 90.0, 151.0],
            // A palm
            [0.0, 2000.0, 2010.0, 2020.0],
        ] {
            let (mut hand, begins) = land(&times, 0);
            assert_eq!(begins, None);
            assert!(!hand.is_held());
            // Neither does a fifth one make it a gesture,
            assert_eq!(hand.down(4, p(HAND[4]), times[3] + 5.0, false, true), None);
            // nor one that taps again and again.
            hand.up(3);
            assert_eq!(hand.down(3, p(HAND[3]), times[3] + 50.0, false, true), None);
        }
    }

    #[test]
    fn not_when_it_is_not_allowed() {
        let mut hand = Hand::default();
        for (id, at) in HAND.iter().enumerate() {
            assert_eq!(hand.down(id, p(*at), 0.0, false, false), None);
        }
        assert!(!hand.is_held());
    }

    #[test]
    fn a_swipe_goes_with_the_middle() {
        for count in [4, 5] {
            for (x, y) in [(0.0, -300.0), (400.0, 20.0), (-400.0, -30.0)] {
                let (mut hand, _) = land(&vec![0.0; count], 0);
                let steps = drag(&mut hand, count, |_, part| (x * part, y * part));
                assert!(steps.iter().all(|step| matches!(step, Step::Swipe(_))));
                let Some(Step::Swipe(way)) = steps.last() else {
                    panic!("{steps:?}");
                };
                assert!(length(*way - p((x, y))) < 1e-6);
            }
        }
    }

    #[test]
    fn a_finger_that_starts_late_does_not_make_it_a_pinch() {
        for late in 0..4 {
            let (mut hand, _) = land(&[0.0; 4], 0);
            let steps = drag(&mut hand, 4, |id, part| {
                let part = if id == late { part - 0.1 } else { part };
                (-220.0 * part, 0.0)
            });
            assert!(matches!(steps[0], Step::Swipe(_)), "{late}: {steps:?}");
        }
        // One that does not move at all
        let (mut hand, _) = land(&[0.0; 4], 0);
        let steps = drag(&mut hand, 4, |id, part| match id {
            1 => (0.0, 0.0),
            _ => (0.0, -300.0 * part),
        });
        assert!(steps.last().is_some());
    }

    #[test]
    fn a_pinch_makes_it_smaller() {
        for count in [4, 5] {
            let (mut hand, _) = land(&vec![0.0; count], 0);
            let steps = drag(&mut hand, count, pinch);
            let Some(Step::Pinch(scale, _)) = steps.last() else {
                panic!("{steps:?}");
            };
            assert!((0.35..0.65).contains(scale), "{scale}");
            // It starts at its size.
            let Step::Pinch(scale, way) = steps[0] else {
                panic!("{steps:?}");
            };
            assert_eq!((scale, way), (1.0, Point::default()));
        }
    }

    #[test]
    fn the_thumb_may_rest_in_a_pinch() {
        // The others come to the thumb.
        let (mut hand, _) = land(&[0.0; 5], 0);
        let steps = drag(&mut hand, 5, |id, part| {
            let (x, y) = (HAND[0].0 - HAND[id].0, HAND[0].1 - HAND[id].1);
            (0.6 * x * part, 0.6 * y * part)
        });
        assert!(matches!(steps.last(), Some(Step::Pinch(scale, _)) if *scale < 0.6));
    }

    #[test]
    fn moving_apart_makes_nothing_smaller() {
        let (mut hand, _) = land(&[0.0; 5], 0);
        let steps = drag(&mut hand, 5, |id, part| {
            let (x, y) = pinch(id, part);
            (-x, -y)
        });
        assert!(matches!(steps.last(), Some(Step::Pinch(scale, _)) if *scale > 1.2));
    }

    #[test]
    fn lost_fingers_neither_end_it_nor_make_it_jump() {
        let (mut hand, _) = land(&[0.0; 5], 0);
        let steps = drag(&mut hand, 5, |_, part| (0.0, -200.0 * part));
        assert_eq!(steps.last(), Some(&Step::Swipe(p((0.0, -200.0)))));
        assert_eq!(hand.up(4), Fate::Swallowed);
        assert_eq!(hand.up(0), Fate::Swallowed);
        assert_eq!(hand.step(400.0), None);
        for id in 1..4 {
            hand.motion(id, p(HAND[id]) + p((0.0, -230.0)));
        }
        let Some(Step::Swipe(way)) = hand.step(411.0) else {
            panic!("it has ended");
        };
        assert!(length(way - p((0.0, -230.0))) < 1e-6);
        // One comes back somewhere else.
        assert_eq!(hand.down(7, p((900.0, 700.0)), 420.0, false, true), None);
        assert!(hand.is_held());
        assert_eq!(hand.step(422.0), None);
    }

    #[test]
    fn what_is_left_of_the_hand_does_nothing() {
        let (mut hand, _) = land(&[0.0; 4], 0);
        drag(&mut hand, 4, |_, part| (0.0, -200.0 * part));
        assert_eq!(hand.up(0), Fate::Swallowed);
        assert_eq!(hand.up(1), Fate::Ends);
        // Two fingers rest, and others come and go.
        assert!(hand.motion(2, p((10.0, 10.0))));
        assert_eq!(hand.step(500.0), None);
        for id in [0, 1, 5] {
            assert_eq!(hand.down(id, p(HAND[id % 5]), 510.0, false, true), None);
            assert!(hand.is_held());
        }
        for id in [0, 1, 5, 2] {
            assert_eq!(hand.up(id), Fate::Swallowed);
        }
        assert_eq!(hand.up(3), Fate::Swallowed);
        // Now everything starts anew.
        assert!(!hand.is_held());
        assert_eq!(hand.down(0, p(HAND[0]), 600.0, false, true), None);
        assert!(!hand.is_held());
    }

    #[test]
    fn typing_is_no_gesture() {
        // Four keys at once, with a little tremble
        let (mut hand, begins) = land(&[0.0, 10.0, 20.0, 30.0], 4);
        assert_eq!(begins, None);
        assert!(!hand.is_held());
        assert!(drag(&mut hand, 4, |id, part| (6.0 * part, id as f64 * part)).is_empty());
        assert_eq!(hand.up(0), Fate::Passes);
        assert!(drag(&mut hand, 4, |_, part| (0.0, -200.0 * part)).is_empty());

        // One swipes a word while others tap
        let (mut hand, _) = land(&[0.0, 10.0, 20.0, 30.0], 4);
        let steps = drag(&mut hand, 4, |id, part| match id {
            2 => (300.0 * part, 0.0),
            _ => (3.0 * part, 2.0 * part),
        });
        assert!(steps.is_empty());
        assert!(!hand.is_held());

        // Two on the keyboard are enough to type.
        let (mut hand, _) = land(&[0.0, 10.0, 20.0, 30.0], 2);
        assert!(drag(&mut hand, 4, |_, part| (0.0, -300.0 * part)).is_empty());
        assert!(!hand.is_held());
    }

    #[test]
    fn with_a_finger_on_the_keyboard_all_have_to_move() {
        let (mut hand, _) = land(&[0.0, 10.0, 20.0, 30.0], 1);
        let steps = drag(&mut hand, 4, |_, part| (0.0, -300.0 * part));
        assert!(matches!(steps[0], Step::Begins(_)), "{steps:?}");
        assert!(matches!(steps.last(), Some(Step::Swipe(way)) if way.y < -200.0));

        // Not if they have rested before
        let (mut hand, _) = land(&[0.0, 10.0, 20.0, 30.0], 1);
        assert_eq!(hand.step(501.0), None);
        assert!(drag(&mut hand, 4, |_, part| (0.0, -300.0 * part)).is_empty());
    }

    #[test]
    fn a_name_that_comes_again_is_a_new_finger() {
        let (mut hand, _) = land(&[0.0, 0.0, 0.0], 0);
        assert_eq!(hand.down(2, p(HAND[2]), 20.0, false, true), None);
        assert_eq!(hand.fingers.len(), 3);
    }
}
