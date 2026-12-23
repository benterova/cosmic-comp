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
    motion::{Glide, Page, Placement},
};
use smithay::{
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, Size},
};
use std::time::{Duration, Instant};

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

    fn glide_to(&mut self, to: f64, velocity: f64, now: Instant) {
        *self = Value::Gliding(Glide::new(self.get(now), to, velocity, now));
    }
}

#[derive(Debug)]
pub struct Card {
    pub window: CosmicSurface,
    pub page: Page,
    label: AppLabel,
    /// How far it is below its place, so negative when a finger moves it up
    lift: Value,
    /// Set when the window was asked to close
    closing: Option<Instant>,
    /// How far it is beside its place, in cards, after another one has gone
    shift: Value,
}

impl Card {
    pub fn new(window: CosmicSurface, page: Page, label: AppLabel) -> Self {
        Card {
            window,
            page,
            label,
            lift: Value::Held(0.0),
            closing: None,
            shift: Value::Held(0.0),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Open,
    /// The card in the middle grows to the whole screen.
    Opening(Glide),
    /// All of them go away.
    Leaving(Glide),
}

/// Below the cards
#[derive(Debug)]
pub struct Buttons {
    pub clear_all: RowButton,
    pub split_screen: RowButton,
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
    /// Which card is in the middle. It grows when the cards move to the right.
    position: Value,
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
            cards,
            position: Value::Held(current as f64),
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
        let nearest = nearest.clamp(0.0, recents.last());
        recents.position.glide_to(nearest, 0.0, now);
        recents
    }

    fn size(&self) -> Size<i32, Logical> {
        self.output.geometry().size.as_logical()
    }

    fn last(&self) -> f64 {
        self.cards.len().saturating_sub(1) as f64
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
            Phase::Opening(glide) => {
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

    fn placement(&self, idx: usize, base: &Placement, now: Instant) -> Placement {
        let card = &self.cards[idx];
        let side = self.position.get(now) - idx as f64 + card.shift.get(now);
        let mut placement = beside(base, side, self.size().w as f64);
        placement.offset.y += card.lift.get(now);
        placement
    }

    /// The windows that are on screen when the row has settled
    pub fn near_middle(&self) -> impl Iterator<Item = &CosmicSurface> {
        let middle = match self.position {
            Value::Held(position) => position,
            Value::Gliding(glide) => glide.target(),
        };
        let near = move |idx: usize| (idx as f64 - middle).abs() <= 1.0;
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
        self.cards
            .iter()
            .enumerate()
            .filter_map(move |(idx, card)| {
                let placement = self.placement(idx, &base, now);
                self.is_visible(&placement).then_some((card, placement))
            })
    }

    pub fn pages(&self, now: Instant) -> impl Iterator<Item = (&Page, Placement)> + '_ {
        self.visible(now)
            .map(|(card, placement)| (&card.page, placement))
    }

    /// The name of every card with its center and its alpha
    pub fn labels(
        &self,
        now: Instant,
    ) -> impl Iterator<Item = (&AppLabel, Point<f64, Logical>, f32)> + '_ {
        let openness = self.openness(now);
        self.visible(now).map(move |(card, placement)| {
            let top = window_on_screen(&card.page, &placement).loc.y;
            let height = card.label.size().h as f64;
            let center = Point::new(
                placement.center.x + placement.offset.x,
                top - LABEL_SPACE - height / 2.0,
            );
            let lifted = (1.0 + card.lift.get(now) / 200.0).clamp(0.0, 1.0);
            (
                &card.label,
                center,
                (openness * lifted) as f32 * placement.alpha,
            )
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
        let count = self.cards.iter().filter(|c| c.closing.is_none()).count();
        let buttons = &self.buttons;
        let shown = match count {
            0 => vec![],
            _ if self.choosing.is_some() => vec![(Hit::Choosing, &buttons.choose_second)],
            1 => vec![(Hit::ClearAll, &buttons.clear_all)],
            // Two that share the screen already
            _ if self
                .middle(now)
                .is_some_and(|card| card.page.pictures.len() > 1) =>
            {
                vec![(Hit::ClearAll, &buttons.clear_all)]
            }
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

    fn middle(&self, now: Instant) -> Option<&Card> {
        let idx = self.position.get(now).round().clamp(0.0, self.last());
        self.cards.get(idx as usize)
    }

    /// The card in the middle gets another application beside it, which has to be chosen.
    pub fn choose_second(&mut self, now: Instant) {
        self.stop_choosing(now);
        let middle = self.position.get(now).round().clamp(0.0, self.last()) as usize;
        let lift = -0.05 * self.size().h as f64;
        if let Some(card) = self.cards.get_mut(middle) {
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
            Phase::Opening(glide) | Phase::Leaving(glide) => !glide.done(now),
        };
        phase
            || !self.openness.done(now)
            || self.position.glides(now)
            || self.raise.glides(now)
            || (self.cards.iter()).any(|card| card.lift.glides(now) || card.shift.glides(now))
    }

    /// Whether it glides or a finger holds it.
    pub fn moves(&self, now: Instant) -> bool {
        let held = |value: &Value| matches!(value, Value::Held(at) if *at != 0.0);
        self.glides(now)
            || matches!(self.position, Value::Held(_))
            || held(&self.raise)
            || self.cards.iter().any(|card| held(&card.lift))
    }

    /// Whether it has opened a window or gone away and is not needed any more.
    pub fn is_over(&self, now: Instant) -> bool {
        matches!(self.phase, Phase::Opening(glide) | Phase::Leaving(glide) if glide.done(now))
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
        (0..self.cards.len())
            .find(|idx| {
                let placement = self.placement(*idx, &base, now);
                window_on_screen(&self.cards[*idx].page, &placement).contains(point)
            })
            .map_or(Hit::Nothing, Hit::Card)
    }

    pub fn window(&self, idx: usize) -> Option<&CosmicSurface> {
        self.cards.get(idx).map(|card| &card.window)
    }

    pub fn windows(&self) -> impl DoubleEndedIterator<Item = &CosmicSurface> {
        self.cards.iter().map(|card| &card.window)
    }

    pub fn origin(&self) -> Option<&CosmicSurface> {
        self.origin.as_ref()
    }

    /// Whether the row still moves noticeably, so that a finger stops it.
    pub fn is_scrolling(&self, now: Instant) -> bool {
        matches!(self.position, Value::Gliding(glide)
            if !glide.done(now) && glide.velocity(now).abs() > 0.5)
    }

    /// Go to the next card, to the older ones for a positive `side`.
    pub fn step(&mut self, side: f64, now: Instant) {
        let position = match self.position {
            Value::Held(position) => position,
            Value::Gliding(glide) => glide.target(),
        };
        let target = (position.round() + side).clamp(0.0, self.last());
        self.position.glide_to(target, 0.0, now);
    }

    /// Hold the row where it is. Returns where that is.
    pub fn hold(&mut self, now: Instant) -> f64 {
        let position = self.position.get(now);
        self.position = Value::Held(position);
        position
    }

    /// The finger has moved the row by `distance` pixels since it was at `start`.
    pub fn scroll(&mut self, start: f64, distance: f64) {
        self.position = Value::Held(resist(start + distance / self.page(), self.last()));
    }

    /// Let go of the row. `velocity` is in pixels per second.
    pub fn release(&mut self, velocity: f64, now: Instant) {
        let flicked = velocity.abs() > FLICK_SPEED;
        let velocity = velocity / self.page();
        let position = self.position.get(now);
        let target = settle(position, velocity, flicked, self.last());
        let glide = Glide::soft(position, target, velocity, now, (target - position).abs());
        self.position = Value::Gliding(glide);
    }

    /// A finger moves a card up or down.
    pub fn lift(&mut self, idx: usize, distance: f64) {
        if let Some(card) = self.cards.get_mut(idx) {
            // There is nothing below.
            card.lift = Value::Held(distance.min(12.0 * (1.0 - (-distance / 60.0).exp())));
        }
    }

    /// Let go of a card. Returns whether its window has to close. `velocity` is upwards, in pixels
    /// per second.
    pub fn drop(&mut self, idx: usize, velocity: f64, now: Instant) -> bool {
        let height = self.size().h as f64 * rest(self.size()).scale;
        let Some(card) = self.cards.get_mut(idx) else {
            return false;
        };
        let lift = card.lift.get(now);
        let closes = velocity > CLOSE_SPEED && lift < 0.0
            || lift < -CLOSE_DISTANCE * height && velocity > -CLOSE_SPEED;
        if closes {
            self.close(idx, velocity, now);
        } else {
            card.lift.glide_to(0.0, -velocity, now);
        }
        closes
    }

    /// Send a card away, whose window was asked to close.
    pub fn close(&mut self, idx: usize, velocity: f64, now: Instant) {
        let size = self.size();
        if let Some(card) = self.cards.get_mut(idx) {
            let velocity = velocity.clamp(0.0, 6000.0);
            card.lift.glide_to(-(size.h as f64), -velocity, now);
            card.closing = Some(now);
        }
    }

    pub fn lower_card(&mut self, idx: usize, now: Instant) {
        if let Some(card) = self.cards.get_mut(idx) {
            card.lift.glide_to(0.0, 0.0, now);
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
    pub fn update(&mut self, has_window: impl Fn(&CosmicSurface) -> bool, now: Instant) -> bool {
        let mut changed = false;
        for card in &mut self.cards {
            if card
                .closing
                .is_some_and(|at| now.duration_since(at) > CLOSE_TIMEOUT)
            {
                card.closing = None;
                card.lift.glide_to(0.0, 0.0, now);
                changed = true;
            }
        }
        let size = self.size();
        // Then nothing of a card is on screen.
        let outside = -(rest(size).offset.y + size.h as f64 * (1.0 + rest(size).scale) / 2.0);
        while let Some(idx) = self.cards.iter().position(|card| {
            let gone = !card.window.alive() || !has_window(&card.window);
            let flies = card.closing.is_some() && card.lift.glides(now);
            gone && !(flies && card.lift.get(now) > outside)
        }) {
            self.remove(idx, now);
            changed = true;
        }
        changed
    }

    fn remove(&mut self, idx: usize, now: Instant) {
        self.cards.remove(idx);
        // The older ones close the gap.
        for card in &mut self.cards[idx..] {
            let shift = card.shift.get(now) - 1.0;
            card.shift = Value::Gliding(Glide::new(shift, 0.0, 0.0, now));
        }
        if self.position.get(now) > self.last() {
            self.position.glide_to(self.last(), 0.0, now);
        }
    }

    /// The first window now shares the output with the second one, and its card shows both.
    pub fn pair(&mut self, [first, second]: [&CosmicSurface; 2], page: Page, now: Instant) {
        if let Some(idx) = self.cards.iter().position(|card| card.window == *second) {
            self.remove(idx, now);
        }
        if let Some(card) = self.cards.iter_mut().find(|card| card.window == *first) {
            card.page = page;
        }
    }

    /// Let the card of `window` grow to the whole screen. Returns `false` if it has none.
    pub fn open(&mut self, window: &CosmicSurface, now: Instant) -> bool {
        let Some(idx) = self.cards.iter().position(|card| card.window == *window) else {
            return false;
        };
        let base = self.base(now);
        self.from = self.placement(idx, &base, now);
        let card = &mut self.cards[idx];
        card.lift = Value::Held(0.0);
        card.shift = Value::Held(0.0);
        self.position = Value::Held(idx as f64);
        self.phase = Phase::Opening(Glide::new(0.0, 1.0, 0.0, now));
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
        let idx = match (self.phase, self.position) {
            (Phase::Opening(_), Value::Held(position)) => position as usize,
            _ => return None,
        };
        (idx < self.cards.len()).then(|| self.cards.swap_remove(idx).page)
    }
}

/// Where the window of `page` is on the output when it is drawn with `placement`
fn window_on_screen(page: &Page, placement: &Placement) -> Rectangle<f64, Logical> {
    let moved =
        |at: f64, center: f64, offset: f64| center + (at - center) * placement.scale + offset;
    let geometry = page.geometry;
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
}
