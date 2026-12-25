// SPDX-License-Identifier: GPL-3.0-only

//! The row of applications that are open.
//!
//! The compositor draws it itself, from the textures it has anyway: the application under the
//! finger goes to its place in the row, and from there back to the whole screen, without ever being
//! replaced by something else. The last used application is on the right, older ones are to the
//! left, as when the finger slides along the gesture bar.

use super::{
    CosmicSurface,
    element::gesture::{AppLabel, EmptyText, RowButton},
    motion::{Glide, Look, Page, Placement},
    split_screen::RESIZE_TIMEOUT,
};
use smithay::{
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, Size},
};
use std::{
    cmp::Ordering,
    time::{Duration, Instant},
};

use crate::utils::prelude::*;

/// Space between two applications of full size, in logical pixels
pub const GAP: f64 = 32.0;
/// Radius of the corners of a card
pub const RADIUS: f64 = 16.0;
/// Between the label and the card, and between the label and the edge of the screen
const LABEL_SPACE: f64 = 10.0;

/// A closing window that is still there after this time gets its card back, for example because it
/// asks to save something.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);
/// After this time a card that was flicked away is nearly off the screen, and the others close the gap.
const GAP_DELAY: Duration = Duration::from_millis(90);
/// The same when all of them go. Nobody sees then how the row gets shorter.
const GAP_DELAY_ALL: Duration = Duration::from_millis(400);
/// How many frames may be drawn for a window that nothing shows, only to get at its content
const IMPORTS: u8 = 10;
/// Pixels per second
const CLOSE_SPEED: f64 = 500.0;
/// Part of its height a card has to be moved up to close it
const CLOSE_DISTANCE: f64 = 0.33;
/// How long a flick goes on by itself, in seconds
const MOMENTUM: f64 = 0.3;
/// A flick this fast goes on to the next card at least, in pixels per second.
const FLICK_SPEED: f64 = 300.0;

/// Something a finger can hold, and that glides to its place when it is let go
#[derive(Debug, Clone, Copy)]
pub enum Value {
    Held(f64),
    Gliding(Glide),
}

impl Value {
    pub fn get(&self, now: Instant) -> f64 {
        match self {
            Value::Held(value) => *value,
            Value::Gliding(glide) => glide.value(now),
        }
    }

    pub fn glides(&self, now: Instant) -> bool {
        matches!(self, Value::Gliding(glide) if !glide.done(now))
    }

    /// Where it is when it has settled
    fn target(&self) -> f64 {
        match self {
            Value::Held(value) => *value,
            Value::Gliding(glide) => glide.target(),
        }
    }

    fn glide_to(&mut self, to: f64, velocity: f64, now: Instant) {
        *self = Value::Gliding(Glide::new(self.get(now), to, velocity, now));
    }
}

/// Where the cards are beside each other. The newest one has the index 0 and the place 0, and the
/// place of any other one is the sum of the spaces before it. A card that goes away gives its space
/// up, and takes it again if it comes back.
#[derive(Debug)]
struct Row {
    /// How much of a place each card has, from 0 to 1
    spaces: Vec<Value>,
    /// Which place is in the middle. It grows when the cards move to the right.
    position: Value,
}

impl Row {
    fn new(count: usize, position: f64) -> Self {
        Row {
            spaces: vec![Value::Held(1.0); count],
            position: Value::Held(position),
        }
    }

    fn place(&self, idx: usize, now: Instant) -> f64 {
        self.spaces[..idx].iter().map(|space| space.get(now)).sum()
    }

    /// The place when everything has settled
    fn target_place(&self, idx: usize) -> f64 {
        self.spaces[..idx].iter().map(Value::target).sum()
    }

    /// Whether the card is there to stay
    fn stays(&self, idx: usize) -> bool {
        self.spaces[idx].target() > 0.5
    }

    fn staying(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        (0..self.spaces.len()).filter(|idx| self.stays(*idx))
    }

    /// The last place
    fn last(&self) -> f64 {
        self.staying().count().saturating_sub(1) as f64
    }

    /// The card that is in the middle when everything has settled
    fn middle(&self) -> Option<usize> {
        let position = self.position.target();
        let distance = |idx: &usize| (self.target_place(*idx) - position).abs();
        self.staying()
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
    }

    /// Bring the card with this index to the middle, unless a finger holds the row.
    fn center(&mut self, idx: usize, delay: Duration, now: Instant) {
        let target = self.target_place(idx);
        let Value::Gliding(glide) = self.position else {
            return;
        };
        if glide.target() == target {
            return;
        }
        // What moves already must not stop in between.
        let (velocity, start) = match glide.done(now) || *glide.start() > now {
            true => (0.0, now + delay),
            false => (glide.velocity(now), now),
        };
        self.position = Value::Gliding(Glide::new(glide.value(now), target, velocity, start));
    }

    /// A card goes away. The older ones close the gap, or the newer ones if it was the oldest.
    fn give_up(&mut self, idx: usize, delay: Duration, now: Instant) {
        if !self.stays(idx) {
            return;
        }
        let middle = self.middle();
        let space = self.spaces[idx].get(now);
        self.spaces[idx] = Value::Gliding(Glide::new(space, 0.0, 0.0, now + delay));
        let next = match middle.filter(|middle| *middle != idx) {
            Some(middle) => Some(middle),
            None => {
                let older = self.staying().find(|other| *other > idx);
                older.or_else(|| self.staying().rfind(|other| *other < idx))
            }
        };
        if let Some(next) = next {
            self.center(next, delay, now);
        }
    }

    /// A card that went away gets its space again. It is in the middle then if `centered` is set.
    fn take_back(&mut self, idx: usize, centered: bool, now: Instant) {
        let middle = self.middle().filter(|_| !centered).unwrap_or(idx);
        self.spaces[idx].glide_to(1.0, 0.0, now);
        self.center(middle, Duration::ZERO, now);
    }

    /// The card with this index becomes two at the same place. The newer one of them, which gets the
    /// index, has no space yet.
    fn divide(&mut self, idx: usize) {
        self.spaces.insert(idx, Value::Held(0.0));
    }

    /// One of two cards at the same place goes, the other one has the space.
    fn leave_to(&mut self, leaves: usize, stays: usize) {
        if leaves > stays {
            self.spaces.swap(leaves, stays);
        }
    }

    /// Both of the cards that [`divide`](Self::divide) has made out of one get a place. `middle` is
    /// the one that is in the middle then.
    fn move_apart(&mut self, newer: usize, middle: Option<usize>, now: Instant) {
        self.spaces[newer].glide_to(1.0, 0.0, now);
        if let Some(middle) = middle {
            self.center(middle, Duration::ZERO, now);
        }
    }

    fn glides(&self, now: Instant) -> bool {
        self.position.glides(now) || self.spaces.iter().any(|space| space.glides(now))
    }
}

/// The second one of two applications that share the output, and one card
#[derive(Debug)]
struct Partner {
    window: CosmicSurface,
    label: Option<AppLabel>,
    /// The two can be moved up one by one.
    lift: Value,
}

/// What is shown of a page on the way from a half to all of it
#[derive(Debug, Clone, Copy)]
struct Grows {
    from: Rectangle<f64, Logical>,
    to: Rectangle<f64, Logical>,
    /// How far its dialogs are beside their places, at first and at last
    aside: [Point<f64, Logical>; 2],
    glide: Glide,
}

#[derive(Debug)]
pub struct Card {
    pub window: CosmicSurface,
    pub page: Page,
    /// `None` if another card has it now
    label: Option<AppLabel>,
    /// Alpha of the label
    named: Glide,
    /// Its window is the second one on the page.
    partner: Option<Partner>,
    /// What of the output the card stands for. The page may be smaller for a while.
    frame: Rectangle<f64, Logical>,
    /// Whether the page is out of date: its window has shared the output and has not drawn for all
    /// of it yet.
    waits: bool,
    /// How often a frame is still drawn only to get at the new content of the window
    imports: u8,
    grows: Option<Grows>,
    /// How far it is below its place, so negative when a finger moves it up
    lift: Value,
    /// Set when the window was asked to close
    closing: Option<Instant>,
    /// How far from the middle it was when it went away, in places. It leaves there, while the others
    /// move.
    left_at: Option<f64>,
    /// Its window is gone, so the card only waits for the motion to end.
    gone: bool,
    /// Whether it fades away in its place, because its window closed without a finger
    fades: bool,
    /// The same for one of two that shared a card, whose place the other one keeps
    fade: Option<Glide>,
    /// Not drawn, because another card shows its window now
    hidden: bool,
}

impl Card {
    /// `partner` is the window with the second picture on the page, if there is one.
    pub fn new(
        window: CosmicSurface,
        page: Page,
        label: AppLabel,
        partner: Option<(CosmicSurface, AppLabel)>,
    ) -> Self {
        let partner = partner.filter(|_| page.pictures.len() > 1);
        Card {
            window,
            label: Some(label),
            named: steady(1.0),
            partner: partner.map(|(window, label)| Partner {
                window,
                label: Some(label),
                lift: Value::Held(0.0),
            }),
            frame: page.geometry,
            page,
            waits: false,
            imports: 0,
            grows: None,
            lift: Value::Held(0.0),
            closing: None,
            left_at: None,
            gone: false,
            fades: false,
            fade: None,
            hidden: false,
        }
    }

    /// Its page is replaced once the window has drawn for all of the output.
    pub fn awaiting(mut self, waits: bool) -> Self {
        self.waits = waits;
        self.imports = IMPORTS;
        self
    }

    fn windows(&self) -> impl DoubleEndedIterator<Item = &CosmicSurface> {
        std::iter::once(&self.window).chain(self.partner.as_ref().map(|partner| &partner.window))
    }

    fn has(&self, window: &CosmicSurface) -> bool {
        self.windows().any(|other| other == window)
    }

    /// That of the half with `window` if two share the card
    fn lift_of(&mut self, window: &CosmicSurface) -> &mut Value {
        match &mut self.partner {
            Some(partner) if partner.window == *window => &mut partner.lift,
            _ => &mut self.lift,
        }
    }

    fn lifts(&self) -> impl Iterator<Item = &Value> {
        std::iter::once(&self.lift).chain(self.partner.as_ref().map(|partner| &partner.lift))
    }

    fn all_lifts(&mut self) -> impl Iterator<Item = &mut Value> {
        std::iter::once(&mut self.lift)
            .chain(self.partner.as_mut().map(|partner| &mut partner.lift))
    }

    /// How far all of it is below its place
    fn lift(&self, now: Instant) -> f64 {
        (self.lifts().map(|lift| lift.get(now))).fold(f64::NEG_INFINITY, f64::max)
    }

    /// What of the page is shown if that is not all of it, and how far its dialogs are beside their
    /// places
    fn crop(&self, now: Instant) -> Option<(Rectangle<f64, Logical>, Point<f64, Logical>)> {
        match &self.grows {
            Some(grows) if self.waits || !grows.glide.done(now) => {
                let progress = grows.glide.value(now);
                let mix = |from: f64, to: f64| from + (to - from) * progress;
                let point = |from: Point<f64, Logical>, to: Point<f64, Logical>| {
                    Point::new(mix(from.x, to.x), mix(from.y, to.y))
                };
                let (from, to) = (grows.from, grows.to);
                let size = Size::new(mix(from.size.w, to.size.w), mix(from.size.h, to.size.h));
                let geometry = Rectangle::new(point(from.loc, to.loc), size);
                Some((geometry, point(grows.aside[0], grows.aside[1])))
            }
            // It still is as it was beside the other one.
            _ => (self.waits && self.partner.is_none())
                .then_some((self.page.geometry, Point::default())),
        }
    }

    fn look(&self, placement: Placement, now: Instant) -> Look {
        let lift = self.lift(now);
        let mut lifts = [0.0; 2];
        for (own, value) in lifts.iter_mut().zip(self.lifts()) {
            *own = (value.get(now) - lift) / placement.scale;
        }
        let crop = self.crop(now);
        Look {
            crop: crop.map(|(geometry, _)| geometry),
            aside: crop.map_or(Point::default(), |(_, aside)| aside),
            lifts,
            ..Look::card(placement)
        }
    }
}

/// A value that does not change
fn steady(value: f64) -> Glide {
    Glide::new(value, value, 0.0, Instant::now())
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Open,
    /// The card with this index grows to the whole screen.
    Opening(Glide, usize),
    /// All of them go away.
    Leaving(Glide),
}

/// Below the cards
#[derive(Debug)]
pub struct Buttons {
    pub clear_all: RowButton,
    pub split_screen: RowButton,
    pub separate: RowButton,
    pub choose_second: RowButton,
}

/// How the row got to its place
#[derive(Debug, Clone, Copy)]
struct Arrival {
    from: Placement,
    x: Glide,
    y: Glide,
    progress: Glide,
}

/// What is at a point
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Card(usize),
    ClearAll,
    SplitScreen,
    Separate,
    /// Tells to choose the second application
    Choosing,
    /// The gesture bar
    Bar,
    Nothing,
}

#[derive(Debug)]
pub struct Recents {
    pub output: Output,
    /// Last used first
    cards: Vec<Card>,
    row: Row,
    /// When a finger moved the row or closed a card
    touched: Instant,
    arrival: Arrival,
    phase: Phase,
    /// Where the row was when the phase began
    from: Placement,
    /// How far it is above its place because a finger moves it there, as with the lift of a card
    raise: Value,
    /// Of the labels and what dims the background
    openness: Glide,
    buttons: Buttons,
    /// Waits for the application that goes beside this one
    choosing: Option<CosmicSurface>,
    /// Shown if there are no cards
    empty: EmptyText,
    /// The window that was on screen before
    origin: Option<CosmicSurface>,
}

/// Where the card in the middle is.
fn rest(size: Size<i32, Logical>) -> Placement {
    let (w, h) = (size.w as f64, size.h as f64);
    let (scale, top) = if w > h { (0.62, 0.13) } else { (0.66, 0.12) };
    Placement {
        offset: Point::new(0.0, h * (top + scale / 2.0 - 0.5)),
        center: Point::new(w / 2.0, h / 2.0),
        scale,
        alpha: 1.0,
    }
}

/// The placement of an application `side` places to the right of the one at `placement`
pub fn beside(placement: &Placement, side: f64, width: f64) -> Placement {
    let mut placement = *placement;
    placement.offset.x += side * (width + GAP) * placement.scale;
    placement
}

/// The row can be pulled a little beyond its ends.
fn resist(position: f64, last: f64) -> f64 {
    let inside = position.clamp(0.0, last);
    let beyond = position - inside;
    inside + 0.18 * (1.0 - (-2.5 * beyond.abs()).exp()) * beyond.signum()
}

/// Where the row settles when it is let go at `position`. All values are in cards.
fn settle(position: f64, velocity: f64, flicked: bool, last: f64) -> f64 {
    let ahead = position + velocity * MOMENTUM;
    let mut target = ahead.round();
    if flicked && target == position.round() {
        target = match velocity > 0.0 {
            true => position.floor() + 1.0,
            false => position.ceil() - 1.0,
        };
    }
    target.clamp(0.0, last)
}

impl Recents {
    /// Show `cards`. The one with the index `current` is at `from` now, and moves on with
    /// `velocity`, to the right and upwards in logical pixels per second.
    pub fn new(
        output: &Output,
        cards: Vec<Card>,
        current: usize,
        from: Option<Placement>,
        velocity: (f64, f64),
        openness: f64,
        (buttons, empty): (Buttons, EmptyText),
        now: Instant,
    ) -> Self {
        let size = output.geometry().size.as_logical();
        let rest = rest(size);
        // Without an application on screen they come up from below.
        let start = from.unwrap_or(Placement {
            offset: rest.offset + Point::new(0.0, 0.12 * size.h as f64),
            scale: rest.scale * 0.85,
            alpha: 0.0,
            ..rest
        });
        let mut recents = Recents {
            output: output.clone(),
            origin: from.and_then(|_| Some(cards.get(current)?.window.clone())),
            row: Row::new(cards.len(), current as f64),
            cards,
            touched: now,
            arrival: Arrival {
                from: start,
                x: Glide::new(start.offset.x, 0.0, velocity.0.clamp(-3000.0, 3000.0), now),
                y: Glide::new(
                    start.offset.y,
                    rest.offset.y,
                    -velocity.1.clamp(-3000.0, 3000.0),
                    now,
                ),
                progress: Glide::new(0.0, 1.0, 0.0, now),
            },
            phase: Phase::Open,
            from: rest,
            raise: Value::Held(0.0),
            openness: Glide::new(openness, 1.0, 0.0, now),
            buttons,
            choosing: None,
            empty,
        };
        // The finger may have moved another one to the middle.
        let nearest = (current as f64 + start.offset.x / recents.page()).round();
        let nearest = nearest.clamp(0.0, recents.row.last());
        recents.row.position.glide_to(nearest, 0.0, now);
        recents
    }

    fn size(&self) -> Size<i32, Logical> {
        self.output.geometry().size.as_logical()
    }

    /// The distance from one card to the next
    fn page(&self) -> f64 {
        let size = self.size();
        (size.w as f64 + GAP) * rest(size).scale
    }

    /// Where the middle of the row is
    pub fn base(&self, now: Instant) -> Placement {
        let rest = rest(self.size());
        let arrival = &self.arrival;
        let mut place = match self.phase {
            Phase::Open => Placement {
                offset: Point::new(arrival.x.value(now), arrival.y.value(now)),
                ..arrival.from.towards(&rest, arrival.progress.value(now))
            },
            Phase::Opening(glide, _) => {
                let full = Placement {
                    center: rest.center,
                    ..Placement::REST
                };
                self.from.towards(&full, glide.value(now))
            }
            Phase::Leaving(glide) => {
                let away = Placement {
                    offset: rest.offset - Point::new(0.0, 0.1 * self.size().h as f64),
                    scale: rest.scale * 0.8,
                    alpha: 0.0,
                    ..rest
                };
                self.from.towards(&away, glide.value(now))
            }
        };
        if matches!(self.phase, Phase::Open) {
            place.offset.y += self.raise.get(now);
        }
        place
    }

    /// How far a card is to the right of the middle, in places
    fn side(&self, idx: usize, now: Instant) -> f64 {
        let middle = match self.phase {
            Phase::Opening(_, opening) => self.row.place(opening, now),
            _ => self.row.position.get(now),
        };
        middle - self.row.place(idx, now)
    }

    /// Let the others close the gap that a card leaves.
    fn give_up(&mut self, idx: usize, delay: Duration, now: Instant) {
        if self.row.stays(idx) {
            self.cards[idx].left_at = Some(self.side(idx, now));
            self.row.give_up(idx, delay, now);
        }
    }

    fn placement(&self, idx: usize, base: &Placement, now: Instant) -> Placement {
        let card = &self.cards[idx];
        let side = card.left_at.unwrap_or_else(|| self.side(idx, now));
        let mut placement = beside(base, side, self.size().w as f64);
        placement.offset.y += card.lift(now);
        if let Some(fade) = card.fade {
            placement.alpha *= fade.value(now).clamp(0.0, 1.0) as f32;
        }
        if card.fades {
            let openness = self.row.spaces[idx].get(now).clamp(0.0, 1.0);
            placement.scale *= 0.8 + 0.2 * openness;
            placement.alpha *= openness as f32;
        }
        placement
    }

    /// Where a card is when everything has settled
    fn settled_placement(&self, idx: usize, base: &Placement) -> Placement {
        let side = self.row.position.target() - self.row.target_place(idx);
        beside(base, side, self.size().w as f64)
    }

    /// The windows that are on screen when the row has settled
    pub fn near_middle(&self) -> impl Iterator<Item = &CosmicSurface> {
        let middle = self.row.position.target();
        let near = move |idx: usize| (self.row.target_place(idx) - middle).abs() <= 1.0;
        (self.cards.iter().enumerate())
            .filter(move |(idx, _)| near(*idx))
            .map(|(_, card)| &card.window)
    }

    fn is_visible(&self, placement: &Placement) -> bool {
        let width = self.size().w as f64;
        placement.offset.x.abs() < width * (1.0 + placement.scale) / 2.0
    }

    /// The cards on screen, where to draw them, and what is above them
    fn visible(&self, now: Instant) -> impl Iterator<Item = (&Card, Placement)> + '_ {
        let base = self.base(now);
        let mut visible = (self.cards.iter().enumerate())
            .filter(|(_, card)| !card.hidden)
            .filter_map(|(idx, card)| {
                let placement = self.placement(idx, &base, now);
                self.is_visible(&placement).then_some((card, placement))
            })
            .collect::<Vec<_>>();
        // One of two goes away above the other one.
        visible.sort_by_key(|(card, _)| card.closing.is_none());
        visible.into_iter()
    }

    pub fn pages(&self, now: Instant) -> impl Iterator<Item = (&Page, Look)> + '_ {
        self.visible(now)
            .map(move |(card, placement)| (&card.page, card.look(placement, now)))
    }

    /// The name of every card with its center and its alpha
    pub fn labels(
        &self,
        now: Instant,
    ) -> impl Iterator<Item = (&AppLabel, Point<f64, Logical>, f32)> + '_ {
        let openness = self.openness(now);
        self.visible(now).filter_map(move |(card, placement)| {
            let label = card.label.as_ref()?;
            let top = on_screen(card.frame, &placement).loc.y;
            let height = label.size().h as f64;
            let center = Point::new(
                placement.center.x + placement.offset.x,
                top - LABEL_SPACE - height / 2.0,
            );
            let lifted = (1.0 + card.lift.get(now) / 200.0).clamp(0.0, 1.0);
            let named = card.named.value(now).clamp(0.0, 1.0);
            Some((
                label,
                center,
                (openness * lifted * named) as f32 * placement.alpha,
            ))
        })
    }

    /// The buttons that make sense now, their centers and their alpha
    pub fn buttons(
        &self,
        now: Instant,
    ) -> impl Iterator<Item = (Hit, &RowButton, Point<f64, Logical>, f32)> + '_ {
        const SPACE: i32 = 16;
        let size = self.size();
        let rest = rest(size);
        let height = size.h as f64;
        let bottom = height * (0.5 + rest.scale / 2.0) + rest.offset.y;
        let count = self.row.staying().count();
        let buttons = &self.buttons;
        let shown = match count {
            0 => vec![],
            _ if self.choosing.is_some() => vec![(Hit::Choosing, &buttons.choose_second)],
            // Two that share the screen already
            _ if self.middle().is_some_and(|card| card.partner.is_some()) => vec![
                (Hit::Separate, &buttons.separate),
                (Hit::ClearAll, &buttons.clear_all),
            ],
            1 => vec![(Hit::ClearAll, &buttons.clear_all)],
            _ => vec![
                (Hit::SplitScreen, &buttons.split_screen),
                (Hit::ClearAll, &buttons.clear_all),
            ],
        };
        let width: i32 = shown
            .iter()
            .map(|(_, button)| button.size().w + SPACE)
            .sum();
        let mut left = (size.w - (width - SPACE)) as f64 / 2.0;
        let alpha = self.openness(now) as f32;
        shown.into_iter().map(move |(hit, button)| {
            let width = button.size().w as f64;
            // In the middle of the space below the cards
            let center = Point::new(left + width / 2.0, (bottom + height) / 2.0);
            left += width + SPACE as f64;
            (hit, button, center, alpha)
        })
    }

    fn middle(&self) -> Option<&Card> {
        self.cards.get(self.row.middle()?)
    }

    pub fn middle_window(&self) -> Option<&CosmicSurface> {
        Some(&self.middle()?.window)
    }

    /// The card in the middle gets another application beside it, which has to be chosen.
    pub fn choose_second(&mut self, now: Instant) {
        self.stop_choosing(now);
        let lift = -0.05 * self.size().h as f64;
        if let Some(card) = (self.row.middle()).and_then(|idx| self.cards.get_mut(idx)) {
            // It is seen that this one is chosen.
            card.lift.glide_to(lift, 0.0, now);
            self.choosing = Some(card.window.clone());
        }
    }

    pub fn stop_choosing(&mut self, now: Instant) -> Option<CosmicSurface> {
        let first = self.choosing.take()?;
        if let Some(card) = self.cards.iter_mut().find(|card| card.window == first) {
            card.lift.glide_to(0.0, 0.0, now);
        }
        Some(first)
    }

    /// Whether the home screen may be seen behind it. Not when an application opens: it would
    /// flash up around it.
    pub fn hides_home(&self) -> bool {
        !matches!(self.phase, Phase::Leaving(_))
    }

    /// What to say if there is no application, its center and its alpha
    pub fn empty_text(&self, now: Instant) -> Option<(&EmptyText, Point<f64, Logical>, f32)> {
        let rest = rest(self.size());
        let center = rest.center + rest.offset;
        let alpha = self.openness(now) as f32;
        self.cards
            .is_empty()
            .then_some((&self.empty, center, alpha))
    }

    /// How far it is in place, for what is behind it
    pub fn openness(&self, now: Instant) -> f64 {
        self.openness.value(now).clamp(0.0, 1.0)
    }

    pub fn is_open(&self) -> bool {
        matches!(self.phase, Phase::Open)
    }

    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    pub fn glides(&self, now: Instant) -> bool {
        let arrival = &self.arrival;
        let phase = match self.phase {
            Phase::Open => {
                !(arrival.x.done(now) && arrival.y.done(now) && arrival.progress.done(now))
            }
            Phase::Opening(..) | Phase::Leaving(_) => !self.is_over(now),
        };
        let glides = |card: &Card| {
            card.lifts().any(|lift| lift.glides(now))
                || !card.named.done(now)
                || card.fade.is_some_and(|glide| !glide.done(now))
                || card.grows.is_some_and(|grows| !grows.glide.done(now))
        };
        phase
            || !self.openness.done(now)
            || self.row.glides(now)
            || self.raise.glides(now)
            || self.cards.iter().any(glides)
    }

    /// Whether it glides or a finger holds it.
    pub fn moves(&self, now: Instant) -> bool {
        let held = |value: &Value| matches!(value, Value::Held(at) if *at != 0.0);
        self.glides(now)
            || matches!(self.row.position, Value::Held(_))
            || held(&self.raise)
            || (self.cards.iter()).any(|card| card.lifts().any(held))
    }

    /// Whether it has opened a window or gone away and is not needed any more.
    pub fn is_over(&self, now: Instant) -> bool {
        match self.phase {
            Phase::Open => false,
            Phase::Leaving(glide) => glide.done(now),
            Phase::Opening(glide, idx) => {
                // It has just been one of two, and gets a moment to draw for the whole screen.
                let grows = self.cards.get(idx).is_some_and(|card| {
                    card.grows.is_some_and(|grows| !grows.glide.done(now))
                        || card.waits
                            && card.partner.is_none()
                            && now.saturating_duration_since(*glide.start()) < RESIZE_TIMEOUT
                });
                glide.done(now) && !grows
            }
        }
    }

    pub fn hit(&self, point: Point<f64, Logical>, now: Instant) -> Hit {
        for (hit, button, center, _) in self.buttons(now) {
            // A bit more than it shows, as it is not high
            let size = button.size().to_f64() + Size::new(16.0, 16.0);
            if Rectangle::new(center - size.downscale(2.0).to_point(), size).contains(point) {
                return hit;
            }
        }
        let base = self.base(now);
        let is_at = |idx: &usize, placement: Placement| {
            on_screen(self.cards[*idx].frame, &placement).contains(point)
        };
        // The next card may still be on its way into the gap when a finger closes one after another.
        let closes_gap = self.row.spaces.iter().any(|space| space.glides(now));
        (self.row.staying())
            .find(|idx| is_at(idx, self.placement(*idx, &base, now)))
            .or_else(|| {
                (self.row.staying())
                    .find(|idx| closes_gap && is_at(idx, self.settled_placement(*idx, &base)))
            })
            .map_or(Hit::Nothing, Hit::Card)
    }

    /// The index of the card of `window`, unless it goes away
    pub fn index_of(&self, window: &CosmicSurface) -> Option<usize> {
        (self.row.staying()).find(|idx| self.cards[*idx].has(window))
    }

    /// The window of a card, or that of the half at `point` if two share it
    pub fn window_at(
        &self,
        idx: usize,
        point: Point<f64, Logical>,
        now: Instant,
    ) -> Option<&CosmicSurface> {
        let card = self.cards.get(idx)?;
        let (Some(partner), [first, second]) = (&card.partner, card.page.pictures.as_slice())
        else {
            return Some(&card.window);
        };
        let placement = self.placement(idx, &self.base(now), now);
        let distance = |geometry| {
            let nearest = point.constrain(on_screen(geometry, &placement));
            (point.x - nearest.x).hypot(point.y - nearest.y)
        };
        match distance(second.geometry) < distance(first.geometry) {
            true => Some(&partner.window),
            false => Some(&card.window),
        }
    }

    pub fn windows(&self) -> impl DoubleEndedIterator<Item = &CosmicSurface> {
        (self.cards.iter())
            .filter(|card| !card.gone)
            .flat_map(Card::windows)
    }

    /// The windows whose page is out of date, and will not be before they draw
    pub fn waiting(&self) -> impl Iterator<Item = &CosmicSurface> {
        (self.cards.iter())
            .filter(|card| card.waits && !card.gone)
            .map(|card| &card.window)
    }

    /// The new page of a window that was [`waiting`](Self::waiting). Returns `false` if it does not
    /// fit the card.
    pub fn set_page(&mut self, window: &CosmicSurface, page: Page, now: Instant) -> bool {
        let is_waiting = |card: &&mut Card| card.waits && !card.gone && card.window == *window;
        let Some(card) = self.cards.iter_mut().find(is_waiting) else {
            return false;
        };
        // While the other one of two goes away, this one still has its half only.
        if page.pictures.len() != card.page.pictures.len() {
            return false;
        }
        if page.geometry != card.page.geometry {
            let (from, aside) = (card.crop(now)).unwrap_or((card.page.geometry, Point::default()));
            card.grows = Some(Grows {
                from,
                to: page.geometry,
                aside: [aside, Point::default()],
                glide: Glide::new(0.0, 1.0, 0.0, now),
            });
        } else {
            card.grows = None;
        }
        card.frame = page.geometry;
        card.page = page;
        card.waits = false;
        true
    }

    /// Whether to draw a frame only because `window` has new content, which nothing shows yet. That
    /// does not go on forever.
    pub fn may_import(&mut self, window: &CosmicSurface) -> bool {
        (self.cards.iter_mut())
            .find(|card| card.waits && card.window == *window)
            .is_some_and(|card| {
                let may = card.imports > 0;
                card.imports = card.imports.saturating_sub(1);
                may
            })
    }

    pub fn origin(&self) -> Option<&CosmicSurface> {
        self.origin.as_ref()
    }

    /// Whether the row still moves noticeably, so that a finger stops it.
    pub fn is_scrolling(&self, now: Instant) -> bool {
        matches!(self.row.position, Value::Gliding(glide)
            if !glide.done(now) && glide.velocity(now).abs() > 0.5)
    }

    /// Go to the next card, to the older ones for a positive `side`.
    pub fn step(&mut self, side: f64, now: Instant) {
        let position = self.row.position.target();
        let target = (position.round() + side).clamp(0.0, self.row.last());
        self.touched = now;
        self.row.position.glide_to(target, 0.0, now);
    }

    /// Hold the row where it is. Returns where that is.
    pub fn hold(&mut self, now: Instant) -> f64 {
        let position = self.row.position.get(now);
        self.row.position = Value::Held(position);
        self.touched = now;
        position
    }

    /// The finger has moved the row by `distance` pixels since it was at `start`.
    pub fn scroll(&mut self, start: f64, distance: f64) {
        self.row.position = Value::Held(resist(start + distance / self.page(), self.row.last()));
    }

    /// Let go of the row. `velocity` is in pixels per second.
    pub fn release(&mut self, velocity: f64, now: Instant) {
        let flicked = velocity.abs() > FLICK_SPEED;
        let velocity = velocity / self.page();
        let position = self.row.position.get(now);
        let target = settle(position, velocity, flicked, self.row.last());
        let glide = Glide::soft(position, target, velocity, now, (target - position).abs());
        self.row.position = Value::Gliding(glide);
    }

    /// Let the row settle if a finger has stopped it and does something else now.
    pub fn settle(&mut self, now: Instant) {
        if matches!(self.row.position, Value::Held(_)) {
            self.release(0.0, now);
        }
    }

    /// A finger moves the card of `window` up or down, or its half of one.
    pub fn lift(&mut self, window: &CosmicSurface, distance: f64) {
        if let Some(idx) = self.index_of(window) {
            // There is nothing below.
            *self.cards[idx].lift_of(window) =
                Value::Held(distance.min(12.0 * (1.0 - (-distance / 60.0).exp())));
        }
    }

    /// Let go of the card of `window`, or of its half of one. Returns whether it has to close.
    /// `velocity` is upwards, in pixels per second.
    pub fn drop(&mut self, window: &CosmicSurface, velocity: f64, now: Instant) -> bool {
        let Some(idx) = self.index_of(window) else {
            return false;
        };
        let height = self.size().h as f64 * rest(self.size()).scale;
        let card = &mut self.cards[idx];
        // One of two that are above each other is less high.
        let half = (card.window != *window) as usize;
        let part = match (&card.partner, card.page.pictures.get(half)) {
            (Some(_), Some(picture)) => picture.geometry.size.h / card.frame.size.h,
            _ => 1.0,
        };
        let height = height * part;
        let way = card.lift_of(window).get(now);
        let closes = velocity > CLOSE_SPEED && way < 0.0
            || way < -CLOSE_DISTANCE * height && velocity > -CLOSE_SPEED;
        if !closes {
            card.lift_of(window).glide_to(0.0, -velocity, now);
        } else if let Some(idx) = self.take_out(window, now) {
            self.close(idx, velocity, now);
        }
        closes
    }

    /// Make two cards out of one that stands for two windows. They are at the same place and look
    /// the same. Returns their indices, that of the main window first.
    fn divide(&mut self, idx: usize) -> Option<[usize; 2]> {
        let card = self.cards.get_mut(idx)?;
        let partner = card.partner.take()?;
        let page = card.page.take_second()?;
        // As they are on the page. The upper one counts as the left one, which is older.
        let place = |page: &Page| (page.geometry.loc.x, page.geometry.loc.y);
        let is_older = place(&page) < place(&card.page);
        card.waits = true;
        card.imports = IMPORTS;
        let second = Card {
            window: partner.window,
            page,
            label: partner.label,
            named: steady(0.0),
            partner: None,
            frame: card.frame,
            waits: true,
            imports: IMPORTS,
            grows: None,
            lift: partner.lift,
            closing: card.closing,
            left_at: card.left_at,
            gone: false,
            fades: false,
            fade: None,
            hidden: card.hidden,
        };
        let at = idx + is_older as usize;
        self.cards.insert(at, second);
        self.row.divide(idx);
        Some([2 * idx + 1 - at, at])
    }

    /// Give `window` a card of its own that is about to go away. If it shares one, the other window
    /// keeps the place.
    fn take_out(&mut self, window: &CosmicSurface, now: Instant) -> Option<usize> {
        let idx = (self.cards.iter()).position(|card| !card.gone && card.has(window))?;
        let Some([main, partner]) = self.divide(idx) else {
            return Some(idx);
        };
        let (leaves, stays) = match self.cards[main].window == *window {
            true => (main, partner),
            false => (partner, main),
        };
        let side = self.side(leaves, now);
        self.cards[leaves].left_at.get_or_insert(side);
        if leaves == main {
            // There was one label for both.
            self.cards[main].named = steady(0.0);
            self.cards[partner].named = Glide::new(0.0, 1.0, 0.0, now);
        }
        self.row.leave_to(leaves, stays);
        Some(leaves)
    }

    /// The windows on the card of `window` do not share the output any more, and each gets a card.
    pub fn separate(&mut self, window: &CosmicSurface, now: Instant) {
        let Some(idx) = (self.cards.iter()).position(|card| !card.gone && card.has(window)) else {
            return;
        };
        let middle = self.row.middle();
        let Some([main, partner]) = self.divide(idx) else {
            return;
        };
        self.cards[partner].named = Glide::new(0.0, 1.0, 0.0, now);
        if self.cards[main].closing.is_some() {
            return;
        }
        let middle = middle.map(|middle| match middle.cmp(&idx) {
            Ordering::Less => middle,
            Ordering::Equal => main,
            Ordering::Greater => middle + 1,
        });
        // Until they draw for the whole screen each has only a half to show. It goes to the side that
        // is seen, otherwise it would look as if one of them was closed.
        for idx in [main, partner] {
            let card = &mut self.cards[idx];
            let (from, frame) = (card.page.geometry, card.frame);
            let free = frame.size.w - from.size.w;
            let aside = match middle.map_or(Ordering::Equal, |middle| idx.cmp(&middle)) {
                Ordering::Less => 0.0,
                Ordering::Equal => free / 2.0,
                Ordering::Greater => free,
            };
            let to = Rectangle::new(frame.loc + Point::new(aside, 0.0), from.size);
            card.grows = Some(Grows {
                from,
                to,
                aside: [Point::default(), to.loc - from.loc],
                glide: Glide::new(0.0, 1.0, 0.0, now),
            });
        }
        self.row.move_apart(idx, middle, now);
    }

    /// One of two that shared the output was asked to close and did not. It returns to its half.
    fn join(&mut self, window: &CosmicSurface, partner: &CosmicSurface, now: Instant) {
        let find = |cards: &[Card], window: &CosmicSurface| {
            cards.iter().position(|card| card.window == *window)
        };
        let Some(idx) = find(&self.cards, partner) else {
            return;
        };
        let mut second = self.cards.remove(idx);
        self.row.spaces.remove(idx);
        let Some(idx) = find(&self.cards, window) else {
            return;
        };
        let card = &mut self.cards[idx];
        second.lift.glide_to(0.0, 0.0, now);
        card.page.join(second.page, card.frame);
        card.partner = Some(Partner {
            window: second.window,
            label: second.label,
            lift: second.lift,
        });
        // It may show a dialog by now.
        card.waits = true;
        card.grows = None;
    }

    /// Send a card away, whose window was asked to close.
    pub fn close(&mut self, idx: usize, velocity: f64, now: Instant) {
        let size = self.size();
        if let Some(card) = self.cards.get_mut(idx) {
            let velocity = velocity.clamp(0.0, 6000.0);
            for lift in card.all_lifts() {
                lift.glide_to(-(size.h as f64), -velocity, now);
            }
            card.closing = Some(now);
            self.touched = now;
            self.give_up(idx, GAP_DELAY, now);
        }
    }

    /// Send all cards away, whose windows were asked to close.
    pub fn close_all(&mut self, now: Instant) {
        for idx in 0..self.cards.len() {
            self.give_up(idx, GAP_DELAY_ALL, now);
            self.close(idx, 0.0, now);
        }
    }

    pub fn lower_card(&mut self, window: &CosmicSurface, now: Instant) {
        if let Some(idx) = self.index_of(window) {
            self.cards[idx].lift_of(window).glide_to(0.0, 0.0, now);
        }
    }

    /// The finger moves all of it, up only.
    pub fn raise(&mut self, distance: f64) {
        self.raise = Value::Held(distance.min(0.0));
    }

    pub fn lower(&mut self, velocity: f64, now: Instant) {
        self.raise.glide_to(0.0, -velocity, now);
    }

    /// Remove the cards of the windows that are gone, and bring those back that do not close.
    /// `partner_of` is the window that shares the output with another one.
    pub fn update(
        &mut self,
        has_window: impl Fn(&CosmicSurface) -> bool,
        partner_of: impl Fn(&CosmicSurface) -> Option<CosmicSurface>,
        now: Instant,
    ) -> bool {
        let mut changed = false;
        let mut centered = false;
        let pairs = (self.cards.iter())
            .filter(|card| !card.gone)
            .filter_map(|card| Some([card.window.clone(), card.partner.as_ref()?.window.clone()]))
            .collect::<Vec<_>>();
        for [first, second] in pairs {
            let is_here = |window: &CosmicSurface| window.alive() && has_window(window);
            let gone = match (is_here(&first), is_here(&second)) {
                (true, true) if partner_of(&first).as_ref() != Some(&second) => {
                    self.separate(&first, now);
                    changed = true;
                    continue;
                }
                (true, false) => second,
                (false, true) => first,
                _ => continue,
            };
            if let Some(idx) = self.take_out(&gone, now) {
                let card = &mut self.cards[idx];
                card.gone = true;
                if card.closing.is_none() {
                    card.fade = Some(Glide::new(1.0, 0.0, 0.0, now));
                }
                changed = true;
            }
        }
        let mut returning = Vec::new();
        for idx in 0..self.cards.len() {
            let card = &mut self.cards[idx];
            if card.gone {
                continue;
            }
            if !card.window.alive() || !has_window(&card.window) {
                card.gone = true;
                card.fades = card.closing.is_none();
                if self.choosing.as_ref() == Some(&card.window) {
                    self.choosing = None;
                }
                self.give_up(idx, Duration::ZERO, now);
                changed = true;
            } else if let Some(at) = card.closing
                && now.duration_since(at) > CLOSE_TIMEOUT
            {
                let partner = partner_of(&card.window).filter(|partner| {
                    let stays = |card: &Card| !card.gone && card.closing.is_none();
                    (self.cards.iter()).any(|card| card.window == *partner && stays(card))
                });
                if let Some(partner) = partner {
                    let to_middle = at >= self.touched && !centered;
                    centered |= to_middle;
                    returning.push((partner, self.cards[idx].window.clone(), to_middle));
                    changed = true;
                    continue;
                }
                let card = &mut self.cards[idx];
                card.closing = None;
                card.left_at = None;
                for lift in card.all_lifts() {
                    lift.glide_to(0.0, 0.0, now);
                }
                if card.named.target() < 1.0 {
                    card.named = Glide::new(0.0, 1.0, 0.0, now);
                }
                // Show what did not close, unless the user has gone on since.
                let to_middle = at >= self.touched && !centered;
                centered |= to_middle;
                self.row.take_back(idx, to_middle, now);
                changed = true;
            }
        }
        for (stays, returns, to_middle) in returning {
            self.join(&stays, &returns, now);
            if let Some(idx) = self.index_of(&stays).filter(|_| to_middle) {
                self.row.center(idx, Duration::ZERO, now);
            }
        }
        let size = self.size();
        // Then nothing of a card is on screen.
        let outside = -(rest(size).offset.y + size.h as f64 * (1.0 + rest(size).scale) / 2.0);
        // As long as other cards close the gap, it is still needed for their places.
        let is_last = self.row.staying().next().is_none();
        for idx in (0..self.cards.len()).rev() {
            let card = &self.cards[idx];
            let settled = !self.row.spaces[idx].glides(now);
            let flies = !card.fades && card.lift.glides(now) && card.lift.get(now) > outside
                || card.fade.is_some_and(|glide| !glide.done(now));
            if card.gone && !flies && (settled || is_last && !card.fades) {
                self.cards.remove(idx);
                self.row.spaces.remove(idx);
                changed = true;
            }
        }
        changed
    }

    /// Whether cards wait for the end of their motion before they are removed.
    pub fn has_gone_cards(&self) -> bool {
        self.cards.iter().any(|card| card.gone)
    }

    /// The first window now shares the output with the second one, and its card shows both.
    pub fn pair(&mut self, [first, second]: [&CosmicSurface; 2], page: Page, now: Instant) {
        // Both may have shared the output with others until now.
        self.separate(first, now);
        let mut label = None;
        if let Some(idx) = self.take_out(second, now) {
            let card = &mut self.cards[idx];
            card.gone = true;
            card.hidden = true;
            label = card.label.take();
            self.give_up(idx, Duration::ZERO, now);
        }
        let is_first = |card: &&mut Card| !card.gone && card.window == *first;
        if let Some(card) = self.cards.iter_mut().find(is_first) {
            card.partner = (page.pictures.len() > 1).then(|| Partner {
                window: second.clone(),
                label,
                lift: Value::Held(0.0),
            });
            card.frame = page.geometry;
            card.page = page;
            card.waits = false;
            card.grows = None;
        }
    }

    /// Let the card of `window` grow to the whole screen. Returns `false` if it has none.
    pub fn open(&mut self, window: &CosmicSurface, now: Instant) -> bool {
        let has_card = |card: &Card| card.has(window) && !card.gone;
        let Some(idx) = self.cards.iter().position(has_card) else {
            return false;
        };
        let base = self.base(now);
        self.from = self.placement(idx, &base, now);
        for lift in self.cards[idx].all_lifts() {
            *lift = Value::Held(0.0);
        }
        self.cards[idx].left_at = None;
        self.phase = Phase::Opening(Glide::new(0.0, 1.0, 0.0, now), idx);
        self.close_chrome(now);
        true
    }

    pub fn leave(&mut self, velocity: f64, now: Instant) {
        self.from = self.base(now);
        let velocity = velocity.clamp(0.0, 3000.0) / self.size().h as f64;
        self.phase = Phase::Leaving(Glide::new(0.0, 1.0, velocity, now));
        self.close_chrome(now);
    }

    fn close_chrome(&mut self, now: Instant) {
        self.openness = Glide::new(self.openness(now), 0.0, 0.0, now);
    }

    /// The application that is growing to the whole screen
    pub fn take_opening(mut self) -> Option<Page> {
        let Phase::Opening(_, idx) = self.phase else {
            return None;
        };
        (idx < self.cards.len()).then(|| self.cards.swap_remove(idx).page)
    }
}

/// Where something with this `geometry` is on the output when it is drawn with `placement`
fn on_screen(geometry: Rectangle<f64, Logical>, placement: &Placement) -> Rectangle<f64, Logical> {
    let moved =
        |at: f64, center: f64, offset: f64| center + (at - center) * placement.scale + offset;
    Rectangle::new(
        Point::new(
            moved(geometry.loc.x, placement.center.x, placement.offset.x),
            moved(geometry.loc.y, placement.center.y, placement.offset.y),
        ),
        geometry.size.upscale(placement.scale),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_row_is_in_the_upper_part() {
        for size in [Size::new(1280, 800), Size::new(800, 1280)] {
            let rest = rest(size);
            let height = size.h as f64;
            let top = rest.center.y - height * rest.scale / 2.0 + rest.offset.y;
            let below = height - top - height * rest.scale;
            // Room for the label above and for the button below
            assert!(top > 60.0, "{top}");
            assert!(below > 1.5 * top, "{below}");
            // The next ones look in on both sides.
            let left = beside(&rest, -1.0, size.w as f64);
            let edge = left.center.x + size.w as f64 * left.scale / 2.0 + left.offset.x;
            assert!(edge > 0.08 * size.w as f64, "{edge}");
        }
    }

    #[test]
    fn flicks_go_on_and_stop_at_a_card() {
        assert_eq!(settle(1.2, 0.0, false, 5.0), 1.0);
        assert_eq!(settle(1.6, 0.0, false, 5.0), 2.0);
        // A short flick gets to the next one, in both directions
        assert_eq!(settle(1.1, 0.5, true, 5.0), 2.0);
        assert_eq!(settle(0.9, -0.5, true, 5.0), 0.0);
        // A fast one further
        assert_eq!(settle(1.2, 10.0, true, 5.0), 4.0);
        assert_eq!(settle(1.2, 50.0, true, 5.0), 5.0);
        assert_eq!(settle(0.0, -5.0, true, 5.0), 0.0);
    }

    #[test]
    fn the_ends_give_way_a_little() {
        assert_eq!(resist(1.5, 3.0), 1.5);
        assert!((-0.18..0.0).contains(&resist(-1.0, 3.0)));
        assert!((3.0..3.18).contains(&resist(4.0, 3.0)));
        assert!(resist(0.5, 0.0) < 0.18);
    }

    const SETTLED: Duration = Duration::from_secs(1);

    /// A row at rest with this card in the middle
    fn row(count: usize, middle: f64, now: Instant) -> Row {
        let mut row = Row::new(count, middle);
        row.position = Value::Gliding(Glide::new(middle, middle, 0.0, now - SETTLED));
        row
    }

    /// How far each card is from the middle
    fn sides(row: &Row, now: Instant) -> Vec<f64> {
        let position = row.position.get(now);
        (0..row.spaces.len())
            .map(|idx| position - row.place(idx, now))
            .collect()
    }

    #[test]
    fn another_card_fills_the_gap() {
        let now = Instant::now();
        // The newest, one in between, and the oldest one, with the card that is in the middle then
        for (closed, next) in [(0, 1), (1, 2), (2, 1)] {
            let mut row = row(3, closed as f64, now);
            let before = sides(&row, now);
            row.give_up(closed, GAP_DELAY, now);
            assert_eq!(row.middle(), Some(next));
            assert_eq!(row.last(), 1.0);
            // The gap closes once the card is on its way out, without a jump.
            assert_eq!(sides(&row, now + GAP_DELAY), before);
            let mut distance = before[next].abs();
            for ms in (0..600).step_by(16) {
                let next = sides(&row, now + GAP_DELAY + Duration::from_millis(ms))[next].abs();
                assert!(
                    next <= distance && distance - next < 0.35,
                    "{distance} {next}"
                );
                distance = next;
            }
            assert_eq!(distance, 0.0);
            assert!(!row.glides(now + SETTLED));
            // Nothing moves when the card is removed at last.
            let mut after = sides(&row, now + SETTLED);
            after.remove(closed);
            row.spaces.remove(closed);
            assert_eq!(sides(&row, now + SETTLED), after);
        }
    }

    #[test]
    fn the_middle_stays_if_a_card_beside_it_goes() {
        let now = Instant::now();
        for closed in [0, 2] {
            let mut row = row(3, 1.0, now);
            row.give_up(closed, Duration::ZERO, now);
            assert_eq!(row.middle(), Some(1));
            for ms in (0..600).step_by(16) {
                let side = sides(&row, now + Duration::from_millis(ms))[1];
                assert!(side.abs() < 1e-3, "{side}");
            }
        }
    }

    #[test]
    fn several_cards_go_in_a_row() {
        let start = Instant::now();
        let mut row = row(5, 1.0, start);
        for (ms, closed, next) in [(0, 1, 2), (150, 2, 3), (300, 3, 4), (450, 4, 0)] {
            let now = start + Duration::from_millis(ms);
            assert_eq!(row.middle(), Some(closed));
            row.give_up(closed, GAP_DELAY, now);
            assert_eq!(row.middle(), Some(next));
        }
        let end = start + Duration::from_millis(450) + SETTLED;
        assert_eq!(sides(&row, end)[0], 0.0);
        row.give_up(0, GAP_DELAY, end);
        assert_eq!(row.middle(), None);
        assert_eq!(row.last(), 0.0);
    }

    #[test]
    fn a_card_that_does_not_close_comes_back() {
        let now = Instant::now();
        let later = now + SETTLED;
        for closed in 0..3 {
            let mut row = row(3, closed as f64, now);
            row.give_up(closed, GAP_DELAY, now);
            let next = row.middle().unwrap();
            row.take_back(closed, true, later);
            let sides_then = sides(&row, later + SETTLED);
            assert_eq!(sides_then[closed], 0.0);
            assert_eq!((sides_then[0] - sides_then[2]).abs(), 2.0);
            // If the user has gone on, what is in the middle stays there.
            let mut row = self::row(3, closed as f64, now);
            row.give_up(closed, GAP_DELAY, now);
            row.take_back(closed, false, later);
            assert_eq!(row.middle(), Some(next));
            assert_eq!(sides(&row, later + SETTLED)[next], 0.0);
        }
    }

    #[test]
    fn two_that_shared_a_card_move_apart() {
        let now = Instant::now();
        for (middle, stays) in [(1, 1), (1, 2), (0, 0), (2, 3)] {
            let mut row = row(3, middle as f64, now);
            let before = sides(&row, now);
            row.divide(1);
            let [newest, a, b, oldest] = sides(&row, now)[..] else {
                panic!("four cards");
            };
            assert_eq!([newest, a, oldest], before[..]);
            assert_eq!(a, b);
            row.move_apart(1, Some(stays), now);
            for ms in (0..600).step_by(16) {
                let sides = sides(&row, now + Duration::from_millis(ms));
                assert!(sides[stays].abs() < 1e-3, "{sides:?}");
            }
            let sides = sides(&row, now + SETTLED);
            assert!(sides.windows(2).all(|pair| pair[0] - pair[1] == 1.0));
        }
    }

    #[test]
    fn one_of_two_leaves_the_place_to_the_other_one() {
        let now = Instant::now();
        for (leaves, stays) in [(1, 2), (2, 1)] {
            let mut row = row(3, 1.0, now);
            row.divide(1);
            row.leave_to(leaves, stays);
            assert!(row.stays(stays) && !row.stays(leaves));
            assert_eq!(row.middle(), Some(stays));
            let sides = sides(&row, now);
            assert_eq!([sides[0], sides[stays], sides[3]], [1.0, 0.0, -1.0]);
            assert_eq!(row.last(), 2.0);
        }
    }

    #[test]
    fn a_finger_keeps_the_row() {
        let now = Instant::now();
        let mut row = row(3, 2.0, now);
        row.position = Value::Held(1.8);
        row.give_up(2, Duration::ZERO, now);
        assert_eq!(row.position.get(now + SETTLED), 1.8);
        // It settles within what is left when it is let go.
        assert_eq!(settle(1.8, 0.0, false, row.last()), 1.0);
    }
}
