// SPDX-License-Identifier: GPL-3.0-only

//! A magnifier for text in tablet mode: hold a finger on the active text field, then drag to move its cursor.
//!
//! | Phase      | Meaning                                                                                   |
//! |------------|-------------------------------------------------------------------------------------------|
//! | `Resting`  | The finger may still become a tap or scroll. The application has it.                      |
//! | `Shown`    | It has rested long enough. The magnifier is there, and the application still has it.      |
//! | `Dragging` | It has moved after that. It is cancelled for the application, and the cursor follows it.  |
//! | `Settling` | It was lifted. The cursor goes the rest of the way.                                       |
//! | `Over`     | Something else has ended it. The finger is ignored until it is lifted.                    |
//!
//! A finger that is lifted before it has moved was never taken from the application, whose long press works as ever.
//!
//! # How the cursor moves
//!
//! Wayland has no request for it, and what applications do with a finger that drags after a long press differs: Chromium
//! ignores it. Clicks in place of the finger would do it, but they also press what is beside the text, such as the button that
//! clears a search field or sends a message, and two of them select a word. So the cursor is moved with the arrow keys, which
//! all toolkits know and which cannot leave the field. Clients tell through text-input where the cursor is after each step
//! ([`Steering`]). Without that there is no magnifier.
//!
//! If something was selected when the finger went down, or if this is the second touch of a double tap, the selection is
//! extended instead.

use super::osk::Lines;
use crate::{
    backend::render::loupe::{CLOSING, LoupeView},
    shell::{focus::target::PointerFocusTarget, tablet},
    state::State,
};
use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    backend::input::{InputTime, KeyState, TouchSlot},
    desktop::{PopupKind, PopupManager},
    input::{
        Seat,
        dnd::DnDGrab,
        keyboard::{FilterResult, Keycode},
        touch::TouchDownGrab,
    },
    output::Output,
    reexports::wayland_server::protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER},
    wayland::text_input::{CursorPlace, TextInputSeat},
};
use std::time::{Duration, Instant};

/// How long the finger rests until the magnifier appears. Long presses of applications take 400 to 500 ms.
const HOLD: Duration = Duration::from_millis(450);
/// A finger that moves further before that is scrolling.
const SLOP: f64 = 10.0;
/// How far it moves after that until it drags
const DRAG: f64 = 8.0;
/// The second touch of a double tap comes this soon.
const DOUBLE_TAP: Duration = Duration::from_millis(300);
/// The finger may be this much above or below the line of the cursor.
const LINE_MARGIN: f64 = 20.0;
/// Estimates for the length of a line in a field that is known to have several, and in one that may have only one. Clients do
/// not tell where they break them.
const LINE_CHARS: (u32, u32) = (40, 80);
/// How far the text may go on above and below the cursor, in lines, if the client does not tell
const PARAGRAPHS: f64 = 10.0;
/// The cursor may still be on its way when the finger is lifted.
const SETTLES: Duration = Duration::from_millis(400);

/// Time for the client to say where the cursor is after a key
const ANSWER: Duration = Duration::from_millis(150);
/// Clients tell the position in the text first, and the place on the screen with their next frame.
const PLACE_FOLLOWS: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

impl Key {
    fn code(self) -> Keycode {
        // Key codes of the kernel, with the offset that xkb adds
        Keycode::new(
            8 + match self {
                Key::Left => 105,
                Key::Right => 106,
                Key::Up => 103,
                Key::Down => 108,
                Key::Home => 102,
                Key::End => 107,
            },
        )
    }

    fn opposite(self) -> Key {
        match self {
            Key::Left => Key::Right,
            Key::Right => Key::Left,
            Key::Up => Key::Down,
            Key::Down => Key::Up,
            Key::Home => Key::End,
            Key::End => Key::Home,
        }
    }

    fn is_sideways(self) -> bool {
        matches!(self, Key::Left | Key::Right)
    }
}

const KEY_LEFTSHIFT: Keycode = Keycode::new(42 + 8);

/// A key that is pressed a number of times
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stroke {
    key: Key,
    count: u32,
    /// With shift, which moves only one end of the selection
    selects: bool,
}

/// Where the client says that the cursor is, in the coordinates of the output
#[derive(Debug, Clone, Copy, PartialEq)]
struct Caret {
    /// Left and right end of the selection, the same without one
    left: f64,
    right: f64,
    top: f64,
    height: f64,
    /// Not all clients tell this
    place: Option<CursorPlace>,
}

impl Caret {
    fn x(&self) -> f64 {
        self.left
    }

    fn bottom(&self) -> f64 {
        self.top + self.height
    }

    fn middle(&self) -> f64 {
        self.top + self.height / 2.0
    }

    fn selects(&self) -> bool {
        self.place.is_some_and(|place| place.selected > 0)
    }

    /// Which line `y` is on, counted from the one of the cursor
    fn line_at(&self, y: f64) -> i32 {
        // It takes a clear movement to leave the line.
        let slack = self.height * 0.2;
        if y >= self.top - slack && y <= self.bottom() + slack {
            0
        } else {
            let line = ((y - self.top) / self.height).floor() as i32;
            if line == 0 {
                (y - self.middle()).signum() as i32
            } else {
                line
            }
        }
    }

    fn is_on_line_of(&self, other: &Caret) -> bool {
        (self.top - other.top).abs() < self.height.min(other.height) / 2.0
    }
}

const USUAL_LINE: f64 = 24.0;
/// Clients report the cursor itself with this width or less.
const CURSOR_WIDTH: f64 = 3.0;

/// The height of one line of a selection that may have several. There is nothing better than a guess before it changes.
fn line_height(caret: &Caret) -> f64 {
    if caret.selects() && caret.height > 1.8 * USUAL_LINE {
        caret.height / (caret.height / USUAL_LINE).round()
    } else {
        caret.height
    }
}

/// What was pressed and not answered yet
#[derive(Debug, Clone, Copy)]
struct Pending {
    stroke: Stroke,
    before: Caret,
    /// What the client has told last
    seen: Caret,
    since: Instant,
    /// When it has told something new, and whether that was the place on the screen
    heard: Option<(Instant, bool)>,
    /// How long to wait for more after that
    wait: Duration,
}

/// Brings the cursor to the finger: presses keys, waits until the client has told what they did, and goes on from there.
#[derive(Debug)]
struct Steering {
    several_lines: bool,
    /// Extends the selection that was there before
    selects: bool,
    /// The end of the selection that stays, and the top of its line. `None` until the finger has left that selection.
    anchor: Option<(f64, f64)>,
    line_height: f64,
    finger: Point<f64, Logical>,
    /// Average width of a character
    width: f64,
    /// The last key did nothing, because the text or the line ends there.
    blocked: Option<Key>,
    /// How often the pending keys were pressed again, because nothing had happened
    repeated: u32,
    /// Places of the cursor on this line that are next to each other
    neighbours: Vec<(f64, f64)>,
    /// The client tells what the first key has done, and nothing about the others until there is another one.
    is_late: bool,
    /// Where the cursor was when the pending and queued keys sideways were planned, and how many there are
    planned: Option<(f64, u32)>,
    /// To press after the pending ones
    queue: Vec<Stroke>,
    pending: Option<Pending>,
}

impl Steering {
    fn new(several_lines: bool, selects: bool, finger: Point<f64, Logical>, caret: &Caret) -> Self {
        Steering {
            several_lines,
            selects,
            anchor: None,
            line_height: line_height(caret),
            finger,
            width: line_height(caret) * 0.4,
            blocked: None,
            repeated: 0,
            neighbours: Vec::new(),
            is_late: false,
            planned: None,
            queue: Vec::new(),
            pending: None,
        }
    }

    /// The end of the selection that moves.
    ///
    /// Browsers report the rectangle around both ends, and other clients only the cursor.
    fn locate(&self, caret: &Caret) -> Caret {
        let Some((x, top)) = self.anchor.filter(|_| self.selects) else {
            return *caret;
        };
        let mut end = *caret;
        if caret.selects() && caret.right - caret.left > CURSOR_WIDTH {
            let is_left = (caret.left - x).abs() > (caret.right - x).abs();
            end.left = if is_left { caret.left } else { caret.right };
        }
        end.right = end.left;
        if caret.height > 1.5 * self.line_height {
            end.height = self.line_height;
            if (caret.top - top).abs() < self.line_height / 2.0 {
                end.top = caret.bottom() - self.line_height;
            }
        }
        end
    }

    /// The keys to press now. Call this whenever the finger moves or the client tells something, and at [`next`](Self::next).
    fn step(&mut self, caret: &Caret, now: Instant) -> Option<Stroke> {
        if let Some(mut pending) = self.pending {
            if !pending.is_answered(caret, now, self.is_late) {
                self.pending = Some(pending);
                return None;
            }
            self.pending = None;
            self.learn(&pending, caret);
        }
        if self.queue.is_empty() {
            self.plan(caret);
        }
        let stroke = (!self.queue.is_empty()).then(|| self.queue.remove(0))?;
        self.pending = Some(Pending {
            stroke,
            before: *caret,
            seen: *caret,
            since: now,
            heard: None,
            wait: ANSWER,
        });
        Some(stroke)
    }

    fn next(&self) -> Option<Instant> {
        self.pending.map(|pending| match pending.heard {
            Some((at, _)) => at + pending.wait,
            None => pending.since + ANSWER,
        })
    }

    fn is_done(&self) -> bool {
        self.pending.is_none() && self.queue.is_empty()
    }

    fn learn(&mut self, pending: &Pending, caret: &Caret) {
        let (stroke, before) = (pending.stroke, &pending.before);
        if !caret.is_on_line_of(before) {
            self.neighbours.clear();
            self.several_lines = true;
            if stroke.key.is_sideways() {
                if before.line_at(self.finger.y) == 0 {
                    // The line ends before the finger. Back to its end.
                    let (back, end) = match stroke.key {
                        Key::Right => (Key::Up, Key::End),
                        _ => (Key::Down, Key::Home),
                    };
                    let lines = (caret.top - before.top).abs() / caret.height;
                    let lines = (lines.round() as u32).max(1);
                    self.queue = vec![self.stroke(back, lines), self.stroke(end, 1)];
                    self.blocked = Some(stroke.key);
                }
            } else if self.queue.is_empty() {
                self.blocked = None;
            }
            return;
        }
        let way = caret.x() - before.x();
        if way == 0.0 && caret.place == before.place {
            if matches!(stroke.key, Key::Home | Key::End) {
                return;
            }
            // Clients may lose keys while they are busy, for example with the end of a drag.
            if self.repeated < 1 {
                self.repeated += 1;
                self.queue.insert(0, stroke);
            } else {
                self.repeated = 0;
                self.queue.clear();
                self.blocked = Some(stroke.key);
            }
            return;
        }
        self.repeated = 0;
        if !stroke.key.is_sideways() || way == 0.0 {
            return;
        }
        // The text would have told of the other keys as well.
        let is_told = (caret.place.zip(before.place)).is_none_or(|(now, then)| now != then);
        if !is_told && !self.is_late && stroke.count > 1 {
            self.is_late = true;
            self.queue = vec![self.stroke(stroke.key, 1)];
            return;
        }
        if self.is_late && !self.queue.is_empty() {
            return;
        }
        let (way, count) = match self.planned.take() {
            Some((from, count)) if self.is_late => (caret.x() - from, count),
            _ => (way, stroke.count),
        };
        if count == 1 {
            let pair = (before.x().min(caret.x()), before.x().max(caret.x()));
            if !self.neighbours.contains(&pair) {
                self.neighbours.push(pair);
            }
        }
        let width = way.abs() / f64::from(count);
        self.width = (0.5 * (self.width + width)).clamp(0.15 * caret.height, 1.2 * caret.height);
    }

    fn stroke(&self, key: Key, count: u32) -> Stroke {
        Stroke {
            key,
            count,
            selects: self.selects,
        }
    }

    fn plan(&mut self, caret: &Caret) {
        let line = if self.several_lines {
            caret.line_at(self.finger.y)
        } else {
            0
        };
        if self.selects && self.anchor.is_none() {
            let (mut left, mut right) = (caret.left, caret.right);
            if let Some(place) = caret.place
                && right - left <= CURSOR_WIDTH
            {
                // Only the cursor is known, not the other end.
                let width = f64::from(place.selected) * self.width;
                if place.cursor > place.anchor {
                    left -= width;
                } else {
                    right += width;
                }
            }
            let is_inside = self.finger.x >= left && self.finger.x <= right;
            if line == 0 && is_inside && caret.selects() {
                return;
            }
            let forwards = if line == 0 {
                self.finger.x > right
            } else {
                line > 0
            };
            self.anchor = Some(if forwards {
                (left, caret.top)
            } else {
                (right, caret.bottom() - self.line_height)
            });
            if let Some(place) = caret.place
                && place.selected > 0
                && (place.cursor > place.anchor) != forwards
            {
                // The other end has to move: select the same again from there.
                let to = if forwards { Key::Right } else { Key::Left };
                self.queue = vec![
                    Stroke {
                        key: to.opposite(),
                        count: 1,
                        selects: false,
                    },
                    self.stroke(to, place.selected),
                ];
                return;
            }
        }
        let caret = &self.locate(caret);

        if line != 0 {
            let key = if line < 0 { Key::Up } else { Key::Down };
            if self.blocked != Some(key) {
                self.queue
                    .push(self.stroke(key, line.unsigned_abs().min(20)));
                return;
            }
        }

        let way = self.finger.x - caret.x();
        let key = if way < 0.0 { Key::Left } else { Key::Right };
        if self.blocked == Some(key) {
            return;
        }
        if self.blocked.is_some_and(Key::is_sideways) {
            self.blocked = None;
        }
        // The nearer one of two places that are known, otherwise a guess
        let next = self.neighbours.iter().find_map(|(left, right)| match key {
            Key::Left if *right == caret.x() => Some(right - left),
            Key::Right if *left == caret.x() => Some(right - left),
            _ => None,
        });
        let needed = next.map_or(self.width * 0.4, |width| width * 0.5);
        if way.abs() <= needed {
            return;
        }
        // Rather too few, because a line may end there
        let count = (way.abs() / self.width * 0.9) as u32;
        let count = count.clamp(1, 40);
        self.planned = Some((caret.x(), count));
        if self.is_late && count > 1 {
            self.queue.push(self.stroke(key, count - 1));
            self.queue.push(self.stroke(key, 1));
        } else {
            self.queue.push(self.stroke(key, count));
        }
    }
}

impl Pending {
    /// Whether the client has told everything that the keys did, or does not answer
    fn is_answered(&mut self, caret: &Caret, now: Instant, is_late: bool) -> bool {
        let has_place = (caret.left, caret.right, caret.top)
            != (self.seen.left, self.seen.right, self.seen.top);
        if *caret != self.seen {
            self.seen = *caret;
            self.heard = Some((now, has_place));
        }
        let Some((heard, has_place)) = self.heard else {
            return now >= self.since + ANSWER;
        };
        let offsets = (caret.place.zip(self.before.place))
            .filter(|_| self.stroke.key.is_sideways() && !is_late)
            .map(|(place, before)| place.cursor.abs_diff(before.cursor));
        let (all, more) = match offsets {
            // One character has one byte or more. Some clients report each key.
            Some(way) => (way >= self.stroke.count, ANSWER),
            None => (self.stroke.count == 1, PLACE_FOLLOWS),
        };
        self.wait = if all { PLACE_FOLLOWS } else { more };
        (all && has_place) || now >= heard + self.wait
    }
}

/// Whether something else gets the finger or the keys, such as a menu. A finger that a client has is a grab as well.
///
/// Browsers start to drag what is selected when a finger rests on it. That can be taken back as long as it has not moved.
fn is_grabbed(seat: &Seat<State>) -> bool {
    let touch = seat.get_touch().and_then(|touch| {
        touch.with_grab(|_, grab| {
            !grab.is::<TouchDownGrab<State>>()
                && !grab.is::<DnDGrab<State, WlDataSource, PointerFocusTarget>>()
        })
    });
    let keyboard = seat.get_keyboard();
    touch == Some(true) || keyboard.is_none_or(|keyboard| keyboard.is_grabbed())
}

/// Whether a finger at `y` is on the field, as far as one can tell from the line of the cursor
fn is_near(caret: &Caret, several_lines: bool, y: f64) -> bool {
    let (mut above, mut below) = (LINE_MARGIN, LINE_MARGIN);
    let line_chars = if several_lines {
        LINE_CHARS.0
    } else {
        LINE_CHARS.1
    };
    if let Some(place) = caret.place {
        let lines = |(breaks, chars): (u32, u32)| f64::from(breaks + chars / line_chars);
        above += lines(place.before) * caret.height;
        below += lines(place.after) * caret.height;
        if several_lines && place.before.0 + place.after.0 == 0 {
            // Many clients tell only the paragraph with the cursor.
            above = above.max(PARAGRAPHS * caret.height);
            below = below.max(PARAGRAPHS * caret.height);
        }
    } else if several_lines {
        // Editors that fill their window
        (above, below) = (f64::MAX, f64::MAX);
    }
    y >= caret.top - above && y <= caret.bottom() + below
}

/// The cursor of the active text input, seen from its surface
fn cursor_rectangle(seat: &Seat<State>) -> Option<Rectangle<i32, Logical>> {
    let rectangle = seat.text_input().cursor_rectangle();
    rectangle.filter(|rectangle| rectangle.size.h > 0)
}

/// The text field under the finger. This stays the same until the finger is lifted: toolkits remove the surface that was touched
/// if it was the handle below the cursor.
#[derive(Debug)]
struct Field {
    /// Where the cursor is measured from
    origin: Point<f64, Logical>,
    several_lines: bool,
    /// The surface with everything that belongs to its window, and where it starts
    root: (WlSurface, Point<f64, Logical>),
}

impl Field {
    fn caret(&self, seat: &Seat<State>) -> Option<Caret> {
        let rectangle = cursor_rectangle(seat)?.to_f64();
        let mut place = seat.text_input().cursor_place();
        // The address bar of Chromium tells the text once and then only the place of the cursor. Its selection may be gone.
        if let Some(place) = place.as_mut()
            && !place.with_rectangle
            && rectangle.size.w <= CURSOR_WIDTH
            && rectangle.size.h < 1.8 * USUAL_LINE
        {
            place.anchor = place.cursor;
            place.selected = 0;
        }
        let selects = place.is_some_and(|place| place.selected > 0);
        let left = self.origin.x + rectangle.loc.x;
        Some(Caret {
            left,
            // Without a selection this is the width of the cursor.
            right: left + if selects { rectangle.size.w } else { 0.0 },
            top: self.origin.y + rectangle.loc.y,
            height: rectangle.size.h,
            place,
        })
    }
}

/// Finds out whether the active field has several lines, which most clients do not tell: the cursor moves in the text and is on
/// another height right after that. When the page scrolls only the height changes.
#[derive(Debug, Default)]
pub struct LineWatch {
    /// See [`TextInputHandle::field_count`](smithay::wayland::text_input::TextInputHandle::field_count)
    field: u32,
    cursor: Option<(u32, Instant)>,
    top: Option<i32>,
    several: bool,
}

impl LineWatch {
    fn update(
        &mut self,
        field: u32,
        rectangle: Rectangle<i32, Logical>,
        cursor: Option<u32>,
        now: Instant,
    ) {
        const TOGETHER: Duration = Duration::from_millis(150);
        if self.field != field {
            *self = LineWatch {
                field,
                ..Default::default()
            };
        }
        if let Some(cursor) = cursor
            && self.cursor.is_none_or(|(before, _)| before != cursor)
        {
            // The first one says nothing about a movement.
            let is_first = self.cursor.is_none();
            let at = if is_first { now - TOGETHER } else { now };
            self.cursor = Some((cursor, at));
        }
        let has_moved = (self.cursor).is_some_and(|(_, at)| now.duration_since(at) < TOGETHER);
        if let Some(top) = self.top.replace(rectangle.loc.y)
            && has_moved
            && (top - rectangle.loc.y).abs() > rectangle.size.h / 2
        {
            self.several = true;
        }
    }
}

#[derive(Debug)]
enum Phase {
    Resting(Option<RegistrationToken>),
    Shown { at: Point<f64, Logical> },
    Dragging(Steering),
    Settling(Steering, Instant),
    Over,
}

#[derive(Debug)]
pub struct Loupe {
    seat: Seat<State>,
    output: Output,
    slot: TouchSlot,
    since: Instant,
    finger: Point<f64, Logical>,
    phase: Phase,
    field: Field,
    /// The cursor when the finger went down. After that the application may select a word by itself.
    before: Caret,
    /// This is the second touch of a double tap.
    is_second: bool,
    /// The menus and the like that were open then
    popups: Vec<PopupKind>,
    /// Runs while the client has to answer
    wake: Option<(RegistrationToken, Instant)>,
}

impl State {
    /// A finger goes down on a client. [`osk_finger_down`](Self::osk_finger_down) knows of it already.
    pub fn loupe_down(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        slot: TouchSlot,
        at: Point<f64, Logical>,
    ) {
        if self.common.touch_points > 1 {
            return;
        }
        self.loupe_drop();
        let config = &self.common.config.cosmic_conf;
        if !tablet::mode() || !config.tablet_text_magnifier || is_grabbed(seat) {
            return;
        }
        let shell = self.common.shell.read();
        let zoom = shell.zoom_state();
        if shell.session_lock.is_some() || zoom.is_some_and(|zoom| zoom.current_level(output) > 1.0)
        {
            return;
        }
        drop(shell);
        let Some(mut field) = self.loupe_field(seat, at) else {
            return;
        };
        let Some(caret) = field.caret(seat) else {
            return;
        };
        field.several_lines |= self.common.loupe_lines.several;
        let popups = PopupManager::popups_for_surface(&field.root.0);
        let popups = popups.map(|(popup, _)| popup).collect();
        let timer = Timer::from_duration(HOLD);
        let token = self
            .common
            .event_loop_handle
            .insert_source(timer, |_, _, state| {
                if let Some(Loupe {
                    phase: Phase::Resting(token),
                    ..
                }) = state.common.loupe.as_mut()
                {
                    *token = None;
                    state.loupe_show();
                }
                TimeoutAction::Drop
            })
            .ok();
        self.common.loupe = Some(Loupe {
            seat: seat.clone(),
            output: output.clone(),
            slot,
            since: Instant::now(),
            finger: at,
            phase: Phase::Resting(token),
            before: caret,
            field,
            is_second: self.common.loupe_tap.take().is_some_and(|(then, there)| {
                let way = at - there;
                then.elapsed() < DOUBLE_TAP && way.x.hypot(way.y) < 2.0 * SLOP
            }),
            popups,
            wake: None,
        });
    }

    /// Returns `true` if the client must not hear of it.
    pub fn loupe_motion(&mut self, slot: TouchSlot, to: Point<f64, Logical>) -> bool {
        let Some(loupe) = self.common.loupe.as_mut().filter(|it| it.slot == slot) else {
            return false;
        };
        let way = |from: Point<f64, Logical>| (to.x - from.x).hypot(to.y - from.y);
        match &mut loupe.phase {
            Phase::Resting(_) => {
                if way(loupe.finger) <= SLOP {
                    return false;
                }
                // The timer may be late if there is a lot to do.
                if loupe.since.elapsed() < HOLD {
                    self.loupe_drop();
                    return false;
                }
                self.loupe_show();
                matches!(&self.common.loupe, Some(loupe) if matches!(loupe.phase, Phase::Shown { .. }))
                    && self.loupe_drag(to)
            }
            Phase::Shown { at } => {
                // Toolkits would start to drag something themselves.
                if way(*at) <= DRAG {
                    return true;
                }
                self.loupe_drag(to)
            }
            Phase::Dragging(steering) => {
                steering.finger = to;
                loupe.finger = to;
                self.loupe_steer();
                true
            }
            Phase::Settling(..) => false,
            Phase::Over => true,
        }
    }

    /// Returns `true` if the client must not hear of it.
    pub fn loupe_up(&mut self, slot: TouchSlot) -> bool {
        let Some(loupe) = self.common.loupe.as_mut().filter(|it| it.slot == slot) else {
            return false;
        };
        match std::mem::replace(&mut loupe.phase, Phase::Over) {
            Phase::Resting(token) => {
                loupe.phase = Phase::Resting(token);
                self.common.loupe_tap = Some((Instant::now(), loupe.finger));
                self.loupe_drop();
                false
            }
            Phase::Shown { .. } => {
                self.loupe_drop();
                false
            }
            Phase::Dragging(steering) => {
                loupe.phase = Phase::Settling(steering, Instant::now() + SETTLES);
                self.loupe_hide();
                self.loupe_steer();
                true
            }
            Phase::Settling(..) => false,
            Phase::Over => {
                self.common.loupe = None;
                true
            }
        }
    }

    /// Forget the finger.
    pub fn loupe_drop(&mut self) {
        let Some(loupe) = self.common.loupe.take() else {
            return;
        };
        let resting = match loupe.phase {
            Phase::Resting(token) => token,
            _ => None,
        };
        for token in resting
            .into_iter()
            .chain(loupe.wake.map(|(token, _)| token))
        {
            self.common.event_loop_handle.remove(token);
        }
        self.loupe_hide();
    }

    /// The field is gone, or something else needs the finger. This presses no keys.
    pub fn loupe_stop(&mut self) {
        match self.common.loupe.as_mut() {
            Some(loupe) if matches!(loupe.phase, Phase::Dragging(_)) => {
                // The client has lost it already.
                loupe.phase = Phase::Over;
                self.loupe_hide();
            }
            Some(loupe) if !matches!(loupe.phase, Phase::Over) => self.loupe_drop(),
            _ => {}
        }
    }

    /// The client has told something new about its cursor.
    pub fn loupe_field_updated(&mut self) {
        if !tablet::mode() {
            return;
        }
        let seat = self.common.shell.read().seats.last_active().clone();
        if let Some(rectangle) = cursor_rectangle(&seat) {
            let cursor = seat.text_input().cursor_place().map(|place| place.cursor);
            let (field, now) = (seat.text_input().field_count(), Instant::now());
            self.common
                .loupe_lines
                .update(field, rectangle, cursor, now);
        }
        self.loupe_steer();
    }

    /// The active field, if the finger at `at` is on its window.
    fn loupe_field(&self, seat: &Seat<State>, at: Point<f64, Logical>) -> Option<Field> {
        let place = self.osk_field_place(seat)?;
        if place.lines == Lines::Everywhere {
            return None;
        }
        let y = f64::from(cursor_rectangle(seat)?.loc.y);
        // Of the places that the cursor may be measured from, take the one that puts it nearest to the finger.
        let origin = place.origins.into_iter().min_by(|a, b| {
            let distance = |origin: &Point<f64, Logical>| (origin.y + y - at.y).abs();
            distance(a).total_cmp(&distance(b))
        })?;
        Some(Field {
            origin,
            several_lines: place.lines == Lines::Several,
            root: place.root,
        })
    }

    fn loupe_show(&mut self) {
        let Some(loupe) = self.common.loupe.as_ref() else {
            return;
        };
        let (seat, output, at) = (loupe.seat.clone(), loupe.output.clone(), loupe.finger);
        let caret = (loupe.field.caret(&seat))
            .filter(|caret| is_near(caret, loupe.field.several_lines, at.y) && !is_grabbed(&seat));
        let root = loupe.field.root.clone();
        let Some(caret) = caret else {
            self.loupe_drop();
            return;
        };
        let phase = &mut self.common.loupe.as_mut().unwrap().phase;
        if let Phase::Resting(Some(token)) = std::mem::replace(phase, Phase::Shown { at }) {
            self.common.event_loop_handle.remove(token);
        }
        let mut view = LoupeView::new(&output, root);
        view.follow(at, (caret.top, caret.bottom()), None);
        self.common.shell.write().loupe = Some(view);
        self.backend.schedule_render(&output);
    }

    /// The finger moves after it has rested. Take it from the application.
    fn loupe_drag(&mut self, to: Point<f64, Logical>) -> bool {
        let Some(loupe) = self.common.loupe.as_ref() else {
            return false;
        };
        let (seat, before) = (loupe.seat.clone(), loupe.before);
        let selects = before.selects() || loupe.is_second;
        // The application may have opened a menu, which gets the finger and the keys now.
        let caret = loupe.field.caret(&seat).filter(|_| !is_grabbed(&seat));
        let Some(caret) = caret else {
            self.loupe_drop();
            return false;
        };
        // A single line keeps its cursor on the same height, and Up and Down might do something else there.
        let several_lines = loupe.field.several_lines
            || caret.place.is_some_and(|it| it.before.0 + it.after.0 > 0)
            || !caret.is_on_line_of(&before);
        let steering = Steering::new(several_lines, selects, to, &caret);
        // A menu that has opened under the resting finger is not what it wants.
        let root = &loupe.field.root.0;
        for (popup, _) in PopupManager::popups_for_surface(root) {
            if !loupe.popups.contains(&popup) {
                let _ = PopupManager::dismiss_popup(root, &popup);
            }
        }
        let loupe = self.common.loupe.as_mut().unwrap();
        loupe.finger = to;
        loupe.phase = Phase::Dragging(steering);
        self.cancel_client_touches();
        self.loupe_steer();
        true
    }

    fn loupe_steer(&mut self) {
        let Some(loupe) = self.common.loupe.as_ref() else {
            return;
        };
        if !matches!(loupe.phase, Phase::Dragging(_) | Phase::Settling(..)) {
            return;
        }
        let (seat, output, finger) = (loupe.seat.clone(), loupe.output.clone(), loupe.finger);
        let Some(caret) = loupe.field.caret(&seat) else {
            self.loupe_stop();
            return;
        };
        let now = Instant::now();
        let loupe = self.common.loupe.as_mut().unwrap();
        let caret = match &loupe.phase {
            Phase::Dragging(steering) | Phase::Settling(steering, _) => steering.locate(&caret),
            _ => return,
        };
        let (stroke, next, is_over) = match &mut loupe.phase {
            Phase::Dragging(steering) => (steering.step(&caret, now), steering.next(), false),
            Phase::Settling(steering, until) => {
                let stroke = steering.step(&caret, now);
                let is_over = steering.is_done() || now >= *until;
                (stroke, steering.next(), is_over)
            }
            _ => return,
        };
        let is_dragging = matches!(loupe.phase, Phase::Dragging(_));
        if is_dragging {
            let mut shell = self.common.shell.write();
            if let Some(view) = shell.loupe.as_mut() {
                let line = (caret.top, caret.bottom());
                if view.follow(finger, line, Some(caret.x())) {
                    drop(shell);
                    self.backend.schedule_render(&output);
                }
            }
        }
        if let Some(stroke) = stroke {
            self.loupe_press(&seat, stroke);
        }
        if is_over {
            self.loupe_drop();
        } else {
            self.loupe_wake(next);
        }
    }

    fn loupe_wake(&mut self, next: Option<Instant>) {
        let Some(loupe) = self.common.loupe.as_mut() else {
            return;
        };
        if loupe.wake.as_ref().map(|(_, at)| *at) == next {
            return;
        }
        if let Some((token, _)) = loupe.wake.take() {
            self.common.event_loop_handle.remove(token);
        }
        let Some(at) = next else {
            return;
        };
        let timer = Timer::from_deadline(at);
        loupe.wake = self
            .common
            .event_loop_handle
            .insert_source(timer, |_, _, state| {
                if let Some(loupe) = state.common.loupe.as_mut() {
                    loupe.wake = None;
                }
                state.loupe_steer();
                TimeoutAction::Drop
            })
            .ok()
            .map(|token| (token, at));
    }

    /// Shortcuts do not see these keys.
    fn loupe_press(&mut self, seat: &Seat<State>, stroke: Stroke) {
        let Some(keyboard) = seat.get_keyboard() else {
            return;
        };
        let key = stroke.key.code();
        let tap = [(key, KeyState::Pressed), (key, KeyState::Released)];
        let shift = |state| stroke.selects.then_some((KEY_LEFTSHIFT, state));
        let keys = std::iter::repeat_n(tap, stroke.count as usize).flatten();
        let keys = shift(KeyState::Pressed)
            .into_iter()
            .chain(keys)
            .chain(shift(KeyState::Released));
        for (key, state) in keys {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.input(self, key, state, serial, InputTime::now(), |_, _, _| {
                FilterResult::<()>::Forward
            });
        }
    }

    fn loupe_hide(&mut self) {
        let mut shell = self.common.shell.write();
        let Some(output) = shell.loupe.as_mut().and_then(LoupeView::close) else {
            return;
        };
        drop(shell);
        self.backend.schedule_render(&output);
        let timer = Timer::from_duration(CLOSING);
        let _ = self
            .common
            .event_loop_handle
            .insert_source(timer, move |_, _, state| {
                let mut shell = state.common.shell.write();
                if shell.loupe.take_if(|view| view.is_closed()).is_some() {
                    drop(shell);
                    state.backend.schedule_render(&output);
                }
                TimeoutAction::Drop
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: f64 = 24.0;

    /// A text field with a proportional font. It answers after some calls of `step`, as a client does.
    struct Client {
        lines: Vec<&'static str>,
        /// Line and character
        cursor: (usize, usize),
        anchor: (usize, usize),
        /// Whether it tells the text around the cursor
        tells: bool,
        /// Tells only what the first key of several has done, and never the text
        is_late: bool,
        told: Option<(usize, usize)>,
    }

    impl Client {
        fn new(lines: &[&'static str], cursor: (usize, usize)) -> Self {
            Client {
                lines: lines.to_vec(),
                cursor,
                anchor: cursor,
                tells: true,
                is_late: false,
                told: None,
            }
        }

        fn x(&self, (line, column): (usize, usize)) -> f64 {
            let width = |char| match char {
                'i' | 'l' | ' ' => 5.0,
                'm' | 'w' => 17.0,
                _ => 11.0,
            };
            100.0
                + self.lines[line]
                    .chars()
                    .take(column)
                    .map(width)
                    .sum::<f64>()
        }

        fn offset(&self, (line, column): (usize, usize)) -> u32 {
            let before: usize = self.lines[..line].iter().map(|line| line.len() + 1).sum();
            (before + column) as u32
        }

        fn caret(&self) -> Caret {
            if let Some(told) = self.told {
                let mut client = Client::new(&self.lines, told);
                client.anchor = told;
                let mut caret = client.caret();
                caret.place = Client::new(&self.lines, (0, 0)).caret().place;
                return caret;
            }
            let ends = [self.x(self.cursor), self.x(self.anchor)];
            let (cursor, anchor) = (self.offset(self.cursor), self.offset(self.anchor));
            let all = self.lines.join("\n");
            let breaks = |text: &str| text.matches('\n').count() as u32;
            let (before, after) = all.split_at(cursor as usize);
            Caret {
                left: ends[0].min(ends[1]),
                right: ends[0].max(ends[1]),
                top: 200.0 + LINE * self.cursor.0.min(self.anchor.0) as f64,
                height: LINE * (1 + self.cursor.0.abs_diff(self.anchor.0)) as f64,
                place: self.tells.then(|| CursorPlace {
                    cursor,
                    anchor,
                    selected: cursor.abs_diff(anchor),
                    before: (breaks(before), before.len() as u32),
                    after: (breaks(after), after.len() as u32),
                    with_rectangle: true,
                }),
            }
        }

        fn press(&mut self, stroke: Stroke) {
            for i in 0..stroke.count {
                if self.is_late && i == 1 {
                    self.told = Some(self.cursor);
                }
                let (line, column) = self.cursor;
                let len = |line: usize| self.lines[line].len();
                let to = match stroke.key {
                    Key::Left | Key::Right if !stroke.selects && self.cursor != self.anchor => {
                        let ends = (self.cursor.min(self.anchor), self.cursor.max(self.anchor));
                        if stroke.key == Key::Left {
                            ends.0
                        } else {
                            ends.1
                        }
                    }
                    Key::Left if column > 0 => (line, column - 1),
                    Key::Left if line > 0 => (line - 1, len(line - 1)),
                    Key::Right if column < len(line) => (line, column + 1),
                    Key::Right if line + 1 < self.lines.len() => (line + 1, 0),
                    Key::Up if line > 0 => (line - 1, column.min(len(line - 1))),
                    Key::Down if line + 1 < self.lines.len() => {
                        (line + 1, column.min(len(line + 1)))
                    }
                    Key::Home => (line, 0),
                    Key::End => (line, len(line)),
                    _ => self.cursor,
                };
                self.cursor = to;
                if !stroke.selects {
                    self.anchor = to;
                }
            }
            if self.is_late && stroke.count == 1 {
                self.told = Some(self.cursor);
            }
        }

        fn selected(&self) -> String {
            let (a, b) = (self.offset(self.cursor), self.offset(self.anchor));
            self.lines.join("\n")[a.min(b) as usize..a.max(b) as usize].to_owned()
        }

        /// Let the steering run until it rests. Returns the number of strokes.
        fn follow(
            &mut self,
            steering: &mut Steering,
            finger: (f64, f64),
            now: &mut Instant,
        ) -> usize {
            steering.finger = finger.into();
            let mut strokes = 0;
            for _ in 0..200 {
                let caret = steering.locate(&self.caret());
                if let Some(stroke) = steering.step(&caret, *now) {
                    self.press(stroke);
                    strokes += 1;
                    *now += Duration::from_millis(12);
                } else if steering.is_done() {
                    return strokes;
                } else {
                    *now = steering.next().unwrap().max(*now);
                }
            }
            panic!(
                "It does not come to rest at {finger:?}, cursor {:?}",
                self.cursor
            );
        }

        /// The place in this line that is nearest to `x`
        fn nearest(&self, line: usize, x: f64) -> f64 {
            (0..=self.lines[line].len())
                .map(|column| (self.x((line, column)) - x).abs())
                .fold(f64::MAX, f64::min)
        }
    }

    const TEXT: [&str; 3] = [
        "the willow mill",
        "will meet him",
        "in illinois with all men",
    ];

    #[test]
    fn the_cursor_goes_to_the_character_under_the_finger() {
        for tells in [true, false] {
            let mut client = Client::new(&TEXT[2..], (0, 0));
            client.tells = tells;
            let (mut now, start) = (Instant::now(), (100.0, 210.0));
            let mut steering = Steering::new(false, false, start.into(), &client.caret());
            for x in [300.0, 140.0, 141.0, 230.0, 90.0, 0.0, 180.0, 800.0, 200.0] {
                let strokes = client.follow(&mut steering, (x, 210.0), &mut now);
                let off = (client.x(client.cursor) - x).abs();
                assert!(off <= client.nearest(0, x) + 3.0, "{x}: {off} beside it");
                assert!(strokes <= 14, "{x}: {strokes} strokes");
            }
        }
    }

    #[test]
    fn it_follows_in_the_address_bar_of_chromium() {
        let mut client = Client::new(&TEXT[2..], (0, 0));
        (client.is_late, client.told) = (true, Some((0, 0)));
        let (mut now, start) = (Instant::now(), (100.0, 210.0));
        let mut steering = Steering::new(false, false, start.into(), &client.caret());
        for x in [300.0, 140.0, 141.0, 230.0, 90.0, 0.0, 180.0, 800.0, 200.0] {
            client.follow(&mut steering, (x, 210.0), &mut now);
            let off = (client.x(client.cursor) - x).abs();
            assert!(off <= client.nearest(0, x) + 3.0, "{x}: {off} beside it");
        }
    }

    #[test]
    fn it_goes_to_other_lines_and_stops_at_their_ends() {
        let mut client = Client::new(&TEXT, (0, 3));
        let (mut now, start) = (Instant::now(), (140.0, 210.0));
        let mut steering = Steering::new(true, false, start.into(), &client.caret());
        for (x, line) in [
            (200.0, 1),
            (900.0, 1),
            (900.0, 0),
            (20.0, 2),
            (20.0, 1),
            (170.0, 0),
        ] {
            let y = 212.0 + LINE * line as f64;
            client.follow(&mut steering, (x, y), &mut now);
            assert_eq!(client.cursor.0, line, "{x} {line}");
            let off = (client.x(client.cursor) - x).abs();
            assert!(
                off <= client.nearest(line, x) + 3.0,
                "{x} {line}: {off} beside it"
            );
        }
        // Above and below the text
        client.follow(&mut steering, (170.0, 0.0), &mut now);
        assert_eq!(client.cursor.0, 0);
        client.follow(&mut steering, (170.0, 700.0), &mut now);
        assert_eq!(client.cursor.0, 2);
    }

    #[test]
    fn a_field_with_one_line_ignores_the_height_of_the_finger() {
        let mut client = Client::new(&TEXT[..1], (0, 3));
        let mut now = Instant::now();
        let mut steering = Steering::new(false, false, (140.0, 210.0).into(), &client.caret());
        client.follow(&mut steering, (200.0, 500.0), &mut now);
        assert!((client.x(client.cursor) - 200.0).abs() <= client.nearest(0, 200.0) + 3.0);
    }

    #[test]
    fn a_finger_that_rests_presses_nothing() {
        let mut client = Client::new(&TEXT, (0, 3));
        let (mut now, x) = (Instant::now(), client.x((0, 3)));
        let mut steering = Steering::new(true, false, (x, 210.0).into(), &client.caret());
        assert_eq!(client.follow(&mut steering, (x, 210.0), &mut now), 0);
        client.follow(&mut steering, (500.0, 210.0), &mut now);
        assert_eq!(client.follow(&mut steering, (500.0, 210.0), &mut now), 0);
        assert_eq!(client.follow(&mut steering, (520.0, 210.0), &mut now), 0);
    }

    #[test]
    fn a_selection_grows_from_either_end() {
        // "willow" is selected, with the cursor at its end or at its start.
        for (anchor, cursor) in [(4, 10), (10, 4)] {
            for (x, expected) in [(1000.0, "willow mill"), (0.0, "the willow")] {
                let mut client = Client::new(&TEXT[..1], (0, cursor));
                client.anchor = (0, anchor);
                let mut now = Instant::now();
                let inside = client.x((0, 7));
                let mut steering =
                    Steering::new(false, true, (inside, 210.0).into(), &client.caret());
                assert_eq!(
                    client.follow(&mut steering, (inside + 2.0, 210.0), &mut now),
                    0
                );
                client.follow(&mut steering, (x, 210.0), &mut now);
                assert_eq!(client.selected(), expected, "{anchor} {cursor} {x}");
            }
        }
    }

    #[test]
    fn a_selection_grows_over_lines() {
        let mut client = Client::new(&TEXT, (0, 10));
        client.anchor = (0, 4);
        let mut now = Instant::now();
        let x = client.x((0, 7));
        let mut steering = Steering::new(true, true, (x, 210.0).into(), &client.caret());
        client.follow(&mut steering, (client.x((1, 4)), 236.0), &mut now);
        assert_eq!(client.selected(), "willow mill\nwill");
        client.follow(&mut steering, (client.x((2, 5)), 260.0), &mut now);
        assert_eq!(client.selected(), "willow mill\nwill meet him\nin il");
        client.follow(&mut steering, (client.x((0, 13)), 212.0), &mut now);
        assert_eq!(client.selected(), "willow mi");
    }

    #[test]
    fn a_cursor_that_moves_to_another_height_tells_of_several_lines() {
        let at = |y: i32| Rectangle::new((50, y).into(), (0, 24).into());
        let start = Instant::now();
        let ms = |ms: u64| start + Duration::from_millis(ms);
        let mut lines = LineWatch::default();
        lines.update(0, at(100), Some(5), ms(0));
        lines.update(0, at(100), Some(6), ms(1000));
        // The page scrolls.
        lines.update(0, at(40), Some(6), ms(2000));
        assert!(!lines.several);
        lines.update(0, at(40), Some(60), ms(3000));
        lines.update(0, at(64), Some(60), ms(3015));
        assert!(lines.several);
        // Another field
        lines.update(1, at(200), Some(9), ms(4000));
        assert!(!lines.several);
    }

    #[test]
    fn a_double_tap_selects_from_the_cursor() {
        let mut client = Client::new(&TEXT[..1], (0, 4));
        let (mut now, x) = (Instant::now(), client.x((0, 4)));
        let mut steering = Steering::new(false, true, (x, 210.0).into(), &client.caret());
        client.follow(&mut steering, (client.x((0, 7)), 210.0), &mut now);
        assert_eq!(client.selected(), "wil");
        client.follow(&mut steering, (client.x((0, 1)), 210.0), &mut now);
        assert_eq!(client.selected(), "he ");
    }

    #[test]
    fn the_finger_has_to_be_near_the_text() {
        let caret = Client::new(&TEXT, (1, 2)).caret();
        let single = Client::new(&TEXT[..1], (0, 2)).caret();
        assert!(is_near(&single, false, 212.0) && is_near(&single, false, 182.0));
        assert!(!is_near(&single, false, 176.0) && !is_near(&single, false, 250.0));
        // One line more on both sides
        assert!(is_near(&caret, true, 185.0) && is_near(&caret, true, 290.0));
        assert!(!is_near(&caret, true, 150.0) && !is_near(&caret, true, 320.0));
        // Perhaps only a paragraph
        assert!(is_near(&single, true, 400.0) && !is_near(&single, true, 500.0));
        let untold = Caret {
            place: None,
            ..caret
        };
        assert!(is_near(&untold, true, 700.0));
    }
}
