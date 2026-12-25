// SPDX-License-Identifier: GPL-3.0-only

//! When the on-screen keyboard opens and closes in tablet mode.
//!
//! The rule in one sentence: a finger on a text field opens it, and it closes when that field is gone.
//!
//! | State     | Meaning                                                                             |
//! |-----------|-------------------------------------------------------------------------------------|
//! | `Closed`  | Also after the user has hidden it: only the next tap on a field opens it.           |
//! | `Field`   | Open for the active text field.                                                     |
//! | `Leaving` | Still open, but the field is gone. The next field takes over, or time runs out.     |
//! | `Hand`    | Opened by the user, or by the lock screen: tile, command. Fields have no say in it. |
//!
//! | From               | Event                                                  | To                      |
//! |--------------------|--------------------------------------------------------|-------------------------|
//! | `Closed`           | tap on a field, see below                              | `Field`                 |
//! | `Closed`           | the keyboard appears without having been asked to      | `Hand`                  |
//! | `Field`            | the field is disabled or destroyed, the focus moves    | `Leaving`               |
//! | `Leaving`          | another field of the same surface, or a tap on a field | `Field`                 |
//! | `Leaving`          | time is up                                             | `Closed`                |
//! | `Hand`             | another application, home, recents or the lock screen  | `Closed`                |
//! | any                | it is hidden by its key or the back gesture            | `Closed`                |
//! | any                | the screen goes off                                    | `Closed`                |
//! | `Field`, `Leaving` | a hardware keyboard is connected                       | `Closed`                |
//!
//! A tap is a finger that does not move. It is on a field if a text field of the touched client is active after it, and
//!
//! - the tap is on the line of the cursor, or below it if the field has several lines, or anywhere in a terminal, or
//! - the client does not tell where the cursor is, and the field became active right after the tap or stays active, or
//! - it is the second tap on the same place. That is for clients that report a wrong place.
//!
//! In a field with one line that was active before, the line of the cursor when the finger is lifted counts: the tap may move
//! the field, for example when it closes a bar above a page.
//!
//! If a tap misses the active field, the client is made to enter it again, and with that to tell where the
//! cursor is now.
//!
//! So a field that gets the focus by itself never opens the keyboard: when an application starts, when its window comes
//! back, and when a page or a script moves the focus, even if that is the answer to a tap on something else.
//!
//! Clients cannot be relied on to say that a field is gone: they may not when they lose the focus, and they cannot when
//! their surface is destroyed. So every change of the focus ends the field. Whether the keyboard is there is taken from
//! its layer surface and not from what it has been told.

use crate::{
    shell::{
        SeatExt,
        focus::target::KeyboardFocusTarget,
        motion::{Style, layer_style},
        tablet,
    },
    state::State,
};
use smithay::{
    desktop::{find_popup_root_surface, get_popup_toplevel_coords},
    input::Seat,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        input as libinput,
        wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
            ContentHint, ContentPurpose,
        },
        wayland_server::{
            Resource,
            backend::{ClientId, ObjectId},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::{SubsurfaceCachedState, add_destruction_hook, get_parent, with_states},
        input_method::InputMethodSeat,
        seat::WaylandFocus,
        shell::xdg::{SurfaceCachedState, XdgToplevelSurfaceData},
        text_input::TextInputSeat,
    },
};
use std::{
    any::Any,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// A finger that moves further than this is scrolling.
const TAP_DISTANCE: f64 = 16.0;
/// Time for the application to leave the field, if the tap was on something else
const TAP_SETTLES: Duration = Duration::from_millis(150);
/// Time between a tap and the application making the field active, on a busy tablet
const TAP_ANSWERED: Duration = Duration::from_millis(1000);
/// The same if nothing else tells that the field is what was tapped
const TAP_ANSWERED_AT_ONCE: Duration = Duration::from_millis(350);
/// Clients may tell the place of the cursor only after the field is active.
const CURSOR_FOLLOWS: Duration = Duration::from_millis(80);
/// Two taps on the same place within this time are meant for the field.
const TAP_AGAIN: Duration = Duration::from_millis(3000);
const SAME_PLACE: f64 = 48.0;
/// The field is higher than the cursor in it.
const FIELD_MARGIN: f64 = 20.0;
/// The same for a field that became active right after the tap. The tap was the reason then, also when it landed a little beside
/// the field: browsers give such a tap to the nearest field.
const NEW_FIELD_MARGIN: f64 = 44.0;
/// For clients that tell only where the cursor starts
const LINE_HEIGHT: i32 = 20;

/// Applications leave and enter fields in quick succession when the user goes from one to the next.
const NEXT_FIELD: Duration = Duration::from_millis(150);
/// The same if a tap has moved the focus, counted from lifting the finger: the field is entered only then.
const NEXT_FIELD_AFTER_TAP: Duration = Duration::from_millis(200);
/// The focus can go to nothing or to the wrong window for a moment.
const FOCUS_SETTLES: Duration = Duration::from_millis(50);
/// Time for the keyboard to go when it is told to
const KEYBOARD_GOES: Duration = Duration::from_millis(600);
/// Time for the keyboard to come, which takes longer the first time
const KEYBOARD_COMES: Duration = Duration::from_millis(3000);

type ContentType = Option<(ContentHint, ContentPurpose)>;

/// Where the user is
#[derive(Debug, Clone, PartialEq, Eq)]
enum Place<S> {
    /// An application with its dialogs and menus, by its main window
    App(S),
    Lock,
    /// The home screen, the application library, the overview and the like, by layer shell namespace
    Shell(String),
    Nowhere,
}

#[derive(Debug, Clone, PartialEq)]
struct Tap<C> {
    client: C,
    /// In the coordinates of the output
    at: Point<f64, Logical>,
    down: Instant,
    lifted: Option<Instant>,
    /// Follows another one at the same place
    again: bool,
    /// The client was asked where the cursor is
    asked: bool,
    /// Where the cursor was when the finger was lifted, as long as the field stays active. What the tap does may move the field to the
    /// place of the tap, for example when it closes a bar above a page.
    before: Option<Cursor>,
}

#[derive(Debug, Clone, PartialEq)]
struct Field<C, S> {
    client: C,
    surface: S,
    content_type: ContentType,
    lines: Lines,
    since: Instant,
    cursor: Cursor,
}

/// What of the touched surface belongs to a field
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lines {
    One,
    /// The one of the cursor and all below it
    Several,
    /// A terminal
    Everywhere,
}

impl Lines {
    fn new(content_type: ContentType, app_id: &str) -> Self {
        // These do not say what they are.
        match app_id {
            "com.system76.CosmicTerm" => return Lines::Everywhere,
            "com.system76.CosmicEdit" => return Lines::Several,
            _ => {}
        }
        match content_type {
            Some((_, ContentPurpose::Terminal)) => Lines::Everywhere,
            Some((hint, _)) if hint.contains(ContentHint::Multiline) => Lines::Several,
            _ => Lines::One,
        }
    }
}

/// Where the cursor of a field is
#[derive(Debug, Clone, PartialEq)]
enum Cursor {
    Unknown,
    /// On another surface than the one that was touched
    Elsewhere,
    /// The first and last line that it may be on, in the coordinates of the output. There are two if it is not clear what
    /// the client has measured it from.
    Lines(Vec<(f64, f64)>),
    /// The same from a client that leaves the field when the user goes to another one. As long as the field stays active,
    /// the line moves only because the application moves the field.
    OwnLines(Vec<(f64, f64)>),
}

#[derive(Debug, Clone, PartialEq)]
enum Open<S> {
    Closed,
    Field,
    Leaving {
        /// Surface of the field, unless the focus has moved
        surface: Option<S>,
        since: Instant,
    },
    Hand {
        /// Unknown as long as the shade is open, which is where the tile is
        place: Option<Place<S>>,
    },
}

/// What the keyboard is told
#[derive(Debug, Clone, Copy, PartialEq)]
enum Order {
    /// Open, or take over the kind of the field if it is open already
    Show(ContentType),
    /// Close, unless the user has opened it
    Hide,
    /// Close in any case
    HideAnyway,
}

struct Policy<C, S> {
    open: Open<S>,
    tap: Option<Tap<C>>,
    last_tap: Option<(Point<f64, Logical>, Instant)>,
    field: Option<Field<C, S>>,
    /// Where the keyboard was opened
    place: Option<Place<S>>,
    focus_moved: Option<Instant>,
    /// Whether the keyboard is on the screen
    shown: bool,
    /// Until when it has time to do what it was told
    busy_until: Option<Instant>,
    hardware_keyboards: usize,
}

impl<C, S> Default for Policy<C, S> {
    fn default() -> Self {
        Policy {
            open: Open::Closed,
            tap: None,
            last_tap: None,
            field: None,
            place: None,
            focus_moved: None,
            shown: false,
            busy_until: None,
            hardware_keyboards: 0,
        }
    }
}

impl<C: Clone + PartialEq, S: Clone + PartialEq> Policy<C, S> {
    fn finger_down(&mut self, client: C, at: Point<f64, Logical>, now: Instant) {
        let again = self.last_tap.is_some_and(|(last, when)| {
            let way = at - last;
            now.saturating_duration_since(when) < TAP_AGAIN && way.x.hypot(way.y) < SAME_PLACE
        });
        self.tap = Some(Tap {
            client,
            at,
            down: now,
            lifted: None,
            again,
            asked: false,
            before: None,
        });
    }

    fn finger_moved(&mut self, to: Point<f64, Logical>) {
        self.tap.take_if(|tap| {
            let way = to - tap.at;
            tap.lifted.is_none() && way.x.hypot(way.y) > TAP_DISTANCE
        });
    }

    fn finger_lifted(&mut self, now: Instant) {
        let before = self
            .field
            .as_ref()
            .filter(|field| field.lines == Lines::One)
            .map(|field| field.cursor.clone())
            .filter(|cursor| matches!(cursor, Cursor::OwnLines(_)));
        if let Some(tap) = self.tap.as_mut().filter(|tap| tap.lifted.is_none()) {
            tap.lifted = Some(now);
            tap.before = before;
            self.last_tap = Some((tap.at, now));
        }
    }

    /// Something else needs the finger, such as an edge swipe or a second finger.
    fn finger_gone(&mut self) {
        self.tap = None;
    }

    fn field_active(
        &mut self,
        client: C,
        surface: S,
        content_type: ContentType,
        lines: Lines,
        now: Instant,
    ) -> Option<Order> {
        // Clients may enable a field again to change its kind.
        let since = match &self.field {
            Some(field) if field.surface == surface => field.since,
            _ => now,
        };
        let next =
            matches!(&self.open, Open::Leaving { surface: Some(left), .. } if *left == surface);
        self.field = Some(Field {
            client,
            surface,
            content_type,
            lines,
            since,
            cursor: Cursor::Unknown,
        });
        if next {
            self.open = Open::Field;
        }
        // The layout depends on the kind of the field, also if the user has opened the keyboard.
        // If the focus has just moved, it is not clear yet that the keyboard stays.
        let stays = match self.open {
            Open::Field => true,
            Open::Hand { .. } => self.focus_moved.is_none(),
            _ => false,
        };
        stays.then_some(Order::Show(content_type))
    }

    fn field_moved(&mut self, cursor: Cursor) {
        if let Some(field) = self.field.as_mut() {
            field.cursor = cursor;
        }
    }

    fn field_left(&mut self, now: Instant) -> Option<Order> {
        let field = self.field.take()?;
        if let Some(tap) = self.tap.as_mut() {
            tap.before = None;
        }
        match self.open {
            Open::Field => {
                self.open = Open::Leaving {
                    surface: Some(field.surface),
                    since: now,
                };
                None
            }
            // It stays, but there is no secret to protect any more.
            Open::Hand { .. } => Some(Order::Hide),
            _ => None,
        }
    }

    fn focus_moved(&mut self, now: Instant) -> Option<Order> {
        self.focus_moved = Some(now);
        let order = self.field_left(now);
        if let Open::Leaving { surface, .. } = &mut self.open {
            *surface = None;
        }
        order
    }

    fn appeared(&mut self, place: Option<Place<S>>, now: Instant) {
        self.shown = true;
        // It may still be about to do what it was told before.
        let busy = self.busy_until.is_some_and(|at| now < at);
        if self.open == Open::Closed && !busy {
            self.open = Open::Hand { place };
        }
    }

    /// The keyboard is gone. If it was not told to, the user has hidden it.
    fn disappeared(&mut self) {
        self.shown = false;
        self.open = Open::Closed;
        self.tap = None;
    }

    /// Close whatever the reason was to open. Also for the back gesture and the screen going off.
    fn close(&mut self, now: Instant) -> Option<Order> {
        self.tap = None;
        let was_open = std::mem::replace(&mut self.open, Open::Closed) != Open::Closed;
        (was_open || self.shown).then(|| {
            self.busy_until = Some(now + KEYBOARD_GOES);
            Order::HideAnyway
        })
    }

    fn hardware_keyboard(&mut self, connected: bool, now: Instant) -> Option<Order> {
        if !connected {
            self.hardware_keyboards = self.hardware_keyboards.saturating_sub(1);
            return None;
        }
        self.hardware_keyboards += 1;
        if !matches!(self.open, Open::Field | Open::Leaving { .. }) {
            return None;
        }
        self.open = Open::Closed;
        self.busy_until = Some(now + KEYBOARD_GOES);
        Some(Order::Hide)
    }

    /// `None` if that is not decided yet
    fn tap_is_on_field(&self, now: Instant) -> Option<bool> {
        let (Some(tap), Some(field)) = (&self.tap, &self.field) else {
            return Some(false);
        };
        let lifted = tap.lifted?;
        if tap.client != field.client {
            return Some(false);
        }
        let was_active = field.since < tap.down;
        if was_active && now < lifted + TAP_SETTLES {
            return None;
        }
        let answered_after = field.since.saturating_duration_since(lifted);
        if answered_after > TAP_ANSWERED || now > lifted + TAP_ANSWERED + CURSOR_FOLLOWS {
            return Some(false);
        }
        match tap.before.as_ref().unwrap_or(&field.cursor) {
            Cursor::Elsewhere => Some(false),
            _ if was_active && tap.again => Some(true),
            Cursor::Unknown if now < field.since + CURSOR_FOLLOWS => None,
            Cursor::Unknown => {
                Some(!tap.asked && (was_active || answered_after < TAP_ANSWERED_AT_ONCE))
            }
            Cursor::Lines(lines) | Cursor::OwnLines(lines) => {
                if field.lines == Lines::Everywhere {
                    return Some(true);
                }
                let several_lines = field.lines == Lines::Several;
                let margin = if !was_active && answered_after < TAP_ANSWERED_AT_ONCE {
                    NEW_FIELD_MARGIN
                } else {
                    FIELD_MARGIN
                };
                Some(lines.iter().any(|(top, bottom)| {
                    tap.at.y >= top - margin && (tap.at.y <= bottom + margin || several_lines)
                }))
            }
        }
    }

    /// Whether the client should say again where the cursor is, once for a tap. Qt tells a wrong place if a script has
    /// moved the focus, and corrects it only when the cursor moves.
    fn asks_for_cursor(&mut self, now: Instant) -> bool {
        let misses = self.open == Open::Closed
            && self.hardware_keyboards == 0
            && self.tap_is_on_field(now) == Some(false);
        let (Some(tap), Some(field)) = (&mut self.tap, &self.field) else {
            return false;
        };
        if !misses
            || tap.asked
            || tap.client != field.client
            || !matches!(field.cursor, Cursor::Lines(_))
            || tap.lifted.is_none_or(|at| now > at + TAP_ANSWERED)
        {
            return false;
        }
        tap.asked = true;
        true
    }

    /// Decide what is due. `place` is `None` while the shade is open.
    fn decide(&mut self, place: Option<&Place<S>>, now: Instant) -> Option<Order> {
        if matches!(self.open, Open::Closed | Open::Leaving { .. })
            && self.hardware_keyboards == 0
            && self.tap_is_on_field(now) == Some(true)
        {
            self.tap = None;
            self.open = Open::Field;
            self.place = place.cloned();
            self.busy_until = Some(now + KEYBOARD_COMES);
            return self
                .field
                .as_ref()
                .map(|field| Order::Show(field.content_type));
        }

        if self.focus_moved.is_some_and(|at| now >= at + FOCUS_SETTLES) {
            self.focus_moved = None;
            if let (Open::Hand { place: opened }, Some(place)) = (&mut self.open, place) {
                match opened {
                    None => *opened = Some(place.clone()),
                    Some(opened) if opened == place => {}
                    Some(_) => return self.close(now),
                }
                if let Some(field) = &self.field {
                    return Some(Order::Show(field.content_type));
                }
            }
        }

        if self.leaves_at().is_some_and(|at| now >= at) {
            self.open = Open::Closed;
            self.busy_until = Some(now + KEYBOARD_GOES);
            let elsewhere = place.is_some_and(|place| self.place.as_ref() != Some(place));
            return Some(if elsewhere {
                Order::HideAnyway
            } else {
                Order::Hide
            });
        }

        if self.busy_until.is_some_and(|at| now >= at) {
            self.busy_until = None;
            match (&self.open, self.shown) {
                // The user had opened it in the meantime: it stays.
                (Open::Closed, true) => {
                    self.open = Open::Hand {
                        place: place.cloned(),
                    }
                }
                // There is no keyboard.
                (Open::Field, false) => self.open = Open::Closed,
                _ => {}
            }
        }
        None
    }

    fn leaves_at(&self) -> Option<Instant> {
        let Open::Leaving { surface, since } = &self.open else {
            return None;
        };
        let at = *since
            + if surface.is_some() {
                NEXT_FIELD
            } else {
                FOCUS_SETTLES
            };
        match &self.tap {
            // The finger may be on the next field.
            Some(tap) => Some(at.max(tap.lifted? + NEXT_FIELD_AFTER_TAP)),
            None => Some(at),
        }
    }

    /// When to call [`decide`](Self::decide) next, if nothing happens until then
    fn next(&self, now: Instant) -> Option<Instant> {
        let lifted = self.tap.as_ref().and_then(|tap| tap.lifted);
        let tap = self
            .tap_is_on_field(now)
            .is_none()
            .then(|| {
                let cursor = self
                    .field
                    .as_ref()
                    .map(|field| field.since + CURSOR_FOLLOWS);
                [lifted.map(|at| at + TAP_SETTLES), cursor]
                    .into_iter()
                    .flatten()
                    .filter(|at| *at > now)
                    .min()
            })
            .flatten();
        [
            tap,
            self.focus_moved.map(|at| at + FOCUS_SETTLES),
            self.leaves_at(),
            self.busy_until,
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

static POLICY: LazyLock<Mutex<Policy<ClientId, ObjectId>>> = LazyLock::new(Default::default);

pub fn is_keyboard(namespace: &str) -> bool {
    layer_style(namespace) == Some(Style::FromBottom)
}

/// The touch was taken over by something else.
pub fn finger_gone() {
    POLICY.lock().unwrap().finger_gone();
}

/// Only what a person can type on: buttons and headsets are keyboards for the kernel, too.
fn is_hardware_keyboard(device: &dyn Any) -> bool {
    const LETTERS_AND_SPACE: [u32; 5] = [16, 30, 44, 50, 57];
    device
        .downcast_ref::<libinput::Device>()
        .is_some_and(|device| {
            LETTERS_AND_SPACE
                .iter()
                .all(|key| device.keyboard_has_key(*key) == Ok(true))
        })
}

fn parent_of(
    surface: &WlSurface,
    location: Point<f64, Logical>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let parent = get_parent(surface)?;
    let offset = with_states(surface, |states| {
        let mut state = states.cached_state.get::<SubsurfaceCachedState>();
        state.current().location
    });
    Some((parent, location - offset.to_f64()))
}

/// Where `ancestor` starts, if `surface` starts at `location` and is part of its tree
fn origin_of(
    ancestor: &WlSurface,
    surface: &WlSurface,
    location: Point<f64, Logical>,
) -> Option<Point<f64, Logical>> {
    let mut at = (surface.clone(), location);
    while at.0 != *ancestor {
        at = parent_of(&at.0, at.1)?;
    }
    Some(at.1)
}

fn origin_of_root(
    surface: &WlSurface,
    location: Point<f64, Logical>,
) -> (WlSurface, Point<f64, Logical>) {
    let mut at = (surface.clone(), location);
    while let Some(parent) = parent_of(&at.0, at.1) {
        at = parent;
    }
    at
}

/// The shadow above and beside a window
fn geometry_offset(toplevel: &WlSurface) -> Point<i32, Logical> {
    with_states(toplevel, |states| {
        let mut state = states.cached_state.get::<SurfaceCachedState>();
        state
            .current()
            .geometry
            .map_or(Point::default(), |geometry| geometry.loc)
    })
}

/// How the active field looks to what moves the cursor in it
pub(super) struct FieldPlace {
    pub lines: Lines,
    /// Where the client may have measured the cursor from, in the coordinates of the output
    pub origins: Vec<Point<f64, Logical>>,
    /// The surface with everything that belongs to the window of the field, and where it starts
    pub root: (WlSurface, Point<f64, Logical>),
}

/// The surface that was touched last, and where it starts
static TOUCHED: Mutex<Option<(WlSurface, Point<f64, Logical>)>> = Mutex::new(None);

impl State {
    /// A finger went down on `surface`, which starts at `location`. The keyboard focus has changed already.
    pub fn osk_finger_down(
        &mut self,
        seat: &Seat<State>,
        surface: &WlSurface,
        location: Point<f64, Logical>,
        at: Point<f64, Logical>,
    ) {
        let Some(client) = surface.client().filter(|_| tablet::mode()) else {
            return;
        };
        *TOUCHED.lock().unwrap() = Some((surface.clone(), location));
        let mut policy = POLICY.lock().unwrap();
        if self.common.touch_points > 1 {
            policy.finger_gone();
            return;
        }
        policy.finger_down(client.id(), at, Instant::now());
        drop(policy);
        self.osk_focus_subsurface(seat, surface);
    }

    pub fn osk_finger_moved(&mut self, to: Point<f64, Logical>) {
        POLICY.lock().unwrap().finger_moved(to);
        self.osk_decide();
    }

    pub fn osk_finger_lifted(&mut self) {
        // The field may have been left while it scrolled or changed its size.
        self.osk_update_cursor();
        POLICY.lock().unwrap().finger_lifted(Instant::now());
        self.osk_activate_uncommitted();
        self.osk_decide();
    }

    /// A field that Qt has entered without saying so completely. It does not tell where the cursor is.
    fn osk_activate_uncommitted(&mut self) {
        if !tablet::mode() {
            return;
        }
        let seat = self.common.shell.read().seats.last_active().clone();
        if let Some(content_type) = seat.text_input().activate_uncommitted() {
            self.osk_field_active(&seat, content_type);
        }
    }

    /// Chromium shows some of its popups in subsurfaces, for example those of extensions. The keyboard focus stays with
    /// the window, but fields in the popup only become active once the popup itself has the focus for text input.
    fn osk_focus_subsurface(&mut self, seat: &Seat<State>, touched: &WlSurface) {
        let Some(focused) = seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|focus| focus.wl_surface().map(|surface| surface.into_owned()))
        else {
            return;
        };
        let mut root = touched.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        let text_input = seat.text_input();
        if root != focused || text_input.focus().as_ref() == Some(touched) {
            return;
        }
        // Others, such as GTK 3, have popups in subsurfaces whose fields are active with the focus on the window.
        let mut is_active = false;
        text_input.with_active_text_input(|_, _| is_active = true);
        if *touched != focused && is_active {
            return;
        }
        self.osk_set_text_focus(seat, touched);
        if *touched != focused {
            let seat = seat.clone();
            add_destruction_hook::<State, _>(touched, move |state, surface| {
                if seat.text_input().focus().as_ref() == Some(surface) {
                    let focus = seat.get_keyboard().and_then(|k| k.current_focus());
                    if let Some(focused) = focus.as_ref().and_then(|focus| focus.wl_surface()) {
                        state.osk_set_text_focus(&seat, &focused);
                    }
                }
            });
        }
    }

    fn osk_set_text_focus(&mut self, seat: &Seat<State>, surface: &WlSurface) {
        let text_input = seat.text_input();
        let tell = seat.input_method().has_instance() || text_input.compositor_input_method();
        if tell {
            text_input.leave();
        }
        text_input.set_focus(Some(surface.clone()));
        if tell {
            text_input.enter();
        }
        self.osk_focus_moved();
    }

    /// The keyboard focus moved. This is called while the keyboard is locked.
    pub fn osk_focus_moved(&mut self) {
        if !tablet::mode() {
            return;
        }
        let order = POLICY.lock().unwrap().focus_moved(Instant::now());
        self.osk_order(order);
        self.osk_wake();
    }

    pub fn osk_field_active(&mut self, seat: &Seat<State>, content_type: ContentType) {
        if !tablet::mode() {
            if let Some(ei_state) = self.common.dbus_state.ei_state() {
                ei_state.activated(content_type);
            }
            return;
        }
        let Some((surface, client)) = seat
            .text_input()
            .focus()
            .and_then(|surface| surface.client().map(|client| (surface, client)))
        else {
            return;
        };
        let app_id = with_states(&surface, |states| {
            let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
            data.lock().unwrap().app_id.clone()
        });
        let order = POLICY.lock().unwrap().field_active(
            client.id(),
            surface.id(),
            content_type,
            Lines::new(content_type, app_id.as_deref().unwrap_or_default()),
            Instant::now(),
        );
        self.osk_order(order);
        self.osk_wake();
    }

    pub fn osk_field_updated(&mut self) {
        if tablet::mode() {
            self.osk_update_cursor();
            self.osk_decide();
        }
    }

    pub fn osk_field_left(&mut self) {
        if !tablet::mode() {
            if let Some(ei_state) = self.common.dbus_state.ei_state() {
                ei_state.deactivated();
            }
            return;
        }
        let order = POLICY.lock().unwrap().field_left(Instant::now());
        self.osk_order(order);
        self.osk_wake();
    }

    fn osk_update_cursor(&mut self) {
        let seat = self.common.shell.read().seats.last_active().clone();
        let text_input = seat.text_input();
        let Some(focus) = text_input.focus() else {
            return;
        };
        let cursor = match self.osk_origins(&focus) {
            Err(cursor) => cursor,
            Ok(origins) => {
                text_input
                    .cursor_rectangle()
                    // Clients say this if they do not know.
                    .filter(|cursor| *cursor != Rectangle::default())
                    .map_or(Cursor::Unknown, |cursor| {
                        let line = |origin: Point<f64, Logical>| {
                            let top = origin.y + f64::from(cursor.loc.y);
                            (top, top + f64::from(cursor.size.h.max(LINE_HEIGHT)))
                        };
                        let lines = origins.into_iter().map(line).collect();
                        // Chromium and GTK have a cursor without a width. Qt has one with a width, and does not leave a
                        // field when it goes to the next.
                        if cursor.size.w == 0 && cursor.size.h > 0 {
                            Cursor::OwnLines(lines)
                        } else {
                            Cursor::Lines(lines)
                        }
                    })
            }
        };
        POLICY.lock().unwrap().field_moved(cursor);
    }

    /// Where the client of the touched surface may measure the cursor of `focus` from
    fn osk_origins(&self, focus: &WlSurface) -> Result<Vec<Point<f64, Logical>>, Cursor> {
        let touched = TOUCHED.lock().unwrap().clone();
        let Some((surface, location)) = touched.filter(|(surface, _)| surface.is_alive()) else {
            return Err(Cursor::Unknown);
        };
        let origin = origin_of(focus, &surface, location).ok_or(Cursor::Elsewhere)?;
        let (root, window) = origin_of_root(&surface, location);
        let mut origins = vec![origin, window];
        // GTK 4 measures from the window, also in its popovers.
        if let Some(popup) = self.common.popups.find_popup(&root)
            && let Ok(toplevel) = find_popup_root_surface(&popup)
        {
            let popup_at = window + popup.geometry().loc.to_f64();
            let offset = get_popup_toplevel_coords(&popup) + popup.location();
            let offset = offset + geometry_offset(&toplevel);
            origins.push(popup_at - offset.to_f64());
        }
        origins.dedup();
        Ok(origins)
    }

    /// The active field, if the surface that was touched last belongs to its client
    pub(super) fn osk_field_place(&self, seat: &Seat<State>) -> Option<FieldPlace> {
        let focus = seat.text_input().focus()?;
        let origins = self.osk_origins(&focus).ok()?;
        let (surface, location) = TOUCHED.lock().unwrap().clone()?;
        let policy = POLICY.lock().unwrap();
        let field = policy.field.as_ref()?;
        (surface.client()?.id() == field.client).then(|| FieldPlace {
            lines: field.lines,
            origins,
            root: origin_of_root(&surface, location),
        })
    }

    /// The keyboard was put on the screen.
    pub fn osk_appeared(&mut self) {
        let place = self.osk_place();
        POLICY.lock().unwrap().appeared(place, Instant::now());
        self.osk_wake();
    }

    pub fn osk_disappeared(&mut self) {
        POLICY.lock().unwrap().disappeared();
    }

    /// Close the keyboard, whoever has opened it. Only a tap on a field opens it again.
    pub fn osk_close(&mut self) {
        if tablet::mode() {
            let order = POLICY.lock().unwrap().close(Instant::now());
            self.osk_order(order);
        }
    }

    pub fn osk_device_changed(&mut self, device: &dyn Any, connected: bool) {
        if is_hardware_keyboard(device) {
            let order = POLICY
                .lock()
                .unwrap()
                .hardware_keyboard(connected, Instant::now());
            self.osk_order(order);
        }
    }

    /// `None` while the shade is open: the user has not gone anywhere.
    fn osk_place(&self) -> Option<Place<ObjectId>> {
        let shell = self.common.shell.read();
        let seat = shell.seats.last_active();
        let focus = seat.get_keyboard().and_then(|k| k.current_focus());
        let main_window = |window| {
            shell
                .main_window(&window)
                .wl_surface()
                .map_or(Place::Nowhere, |surface| Place::App(surface.id()))
        };
        Some(match focus {
            Some(KeyboardFocusTarget::LockSurface(_)) => Place::Lock,
            Some(KeyboardFocusTarget::LayerSurface(layer)) => {
                if layer_style(layer.namespace()) == Some(Style::FromTop) {
                    return None;
                }
                Place::Shell(layer.namespace().to_owned())
            }
            Some(KeyboardFocusTarget::Popup(popup)) => {
                let root = find_popup_root_surface(&popup).ok()?;
                let window = shell
                    .element_for_surface(&root)
                    .map(|mapped| mapped.active_window())?;
                main_window(window)
            }
            _ if shell.at_home(&seat.active_output()) => Place::Shell(String::new()),
            Some(focus) => focus.active_window().map_or(Place::Nowhere, main_window),
            None => Place::Nowhere,
        })
    }

    fn osk_decide(&mut self) {
        if !tablet::mode() {
            return;
        }
        let place = self.osk_place();
        let order = POLICY
            .lock()
            .unwrap()
            .decide(place.as_ref(), Instant::now());
        self.osk_order(order);
        if POLICY.lock().unwrap().asks_for_cursor(Instant::now()) {
            let seat = self.common.shell.read().seats.last_active().clone();
            let text_input = seat.text_input();
            if seat.input_method().has_instance() || text_input.compositor_input_method() {
                POLICY.lock().unwrap().field_left(Instant::now());
                text_input.leave();
                text_input.enter();
                // If nothing has changed for the client, the last place was right.
                let timer = Timer::from_duration(CURSOR_FOLLOWS);
                let _ = self
                    .common
                    .event_loop_handle
                    .insert_source(timer, |_, _, state| {
                        state.osk_activate_uncommitted();
                        TimeoutAction::Drop
                    });
            }
        }
        self.osk_wake();
    }

    fn osk_wake(&mut self) {
        let now = Instant::now();
        let Some(at) = POLICY.lock().unwrap().next(now) else {
            return;
        };
        let timer = Timer::from_duration(at.saturating_duration_since(now));
        let _ = self
            .common
            .event_loop_handle
            .insert_source(timer, |_, _, state| {
                state.osk_decide();
                TimeoutAction::Drop
            });
    }

    fn osk_order(&mut self, order: Option<Order>) {
        let Some(order) = order else {
            return;
        };
        if let Some(ei_state) = self.common.dbus_state.ei_state() {
            match order {
                Order::Show(content_type) => ei_state.activated(content_type),
                Order::Hide => ei_state.deactivated(),
                Order::HideAnyway => {
                    ei_state.deactivated();
                    ei_state.hide();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const TEXT: ContentType = Some((ContentHint::None, ContentPurpose::Normal));
    const LINES: ContentType = Some((ContentHint::Multiline, ContentPurpose::Normal));
    const APP: u32 = 1;
    const OTHER: u32 = 2;

    /// A policy with a clock. Applications are numbers, and their surfaces are named.
    struct Bed {
        policy: Policy<u32, &'static str>,
        now: Instant,
        place: Option<Place<&'static str>>,
        orders: Vec<Order>,
    }

    impl Bed {
        fn new() -> Self {
            Bed {
                policy: Policy::default(),
                now: Instant::now(),
                place: Some(Place::App("window")),
                orders: Vec::new(),
            }
        }

        /// Let time pass, with the timers that the compositor would have set
        fn wait(&mut self, ms: u32) {
            let end = self.now + ms * MS;
            for _ in 0..100 {
                let order = self.policy.decide(self.place.as_ref(), self.now);
                self.order(order);
                match self.policy.next(self.now) {
                    Some(at) if at <= end => self.now = at.max(self.now + MS),
                    _ => break,
                }
            }
            self.now = end;
            let order = self.policy.decide(self.place.as_ref(), self.now);
            self.order(order);
        }

        /// Do to the keyboard what it is told, as the real one does
        fn order(&mut self, order: Option<Order>) {
            let Some(order) = order else {
                return;
            };
            self.orders.push(order);
            match order {
                Order::Show(_) if !self.policy.shown => {
                    self.policy.appeared(self.place.clone(), self.now)
                }
                Order::Hide if matches!(self.policy.open, Open::Hand { .. }) => {}
                Order::Hide | Order::HideAnyway if self.policy.shown => self.policy.disappeared(),
                _ => {}
            }
        }

        fn enable(&mut self, client: u32, surface: &'static str, kind: ContentType, line: f64) {
            let lines = Lines::new(kind, "");
            let order = self
                .policy
                .field_active(client, surface, kind, lines, self.now);
            self.order(order);
            self.policy
                .field_moved(Cursor::Lines(vec![(line, line + 20.0)]));
            self.wait(1);
        }

        fn disable(&mut self) {
            let order = self.policy.field_left(self.now);
            self.order(order);
        }

        fn focus(&mut self, place: Option<Place<&'static str>>) {
            let order = self.policy.focus_moved(self.now);
            self.order(order);
            self.place = place;
        }

        fn down(&mut self, client: u32, y: f64) {
            self.policy.finger_down(client, (100.0, y).into(), self.now);
            self.wait(50);
        }

        fn up(&mut self) {
            self.policy.finger_lifted(self.now);
            self.wait(1);
        }

        fn tap(&mut self, client: u32, y: f64) {
            self.down(client, y);
            self.up();
        }

        /// Open for a field on line 100 of the window
        fn open() -> Self {
            let mut bed = Bed::new();
            bed.tap(APP, 100.0);
            bed.enable(APP, "window", TEXT, 100.0);
            assert!(bed.is_open());
            bed.wait(5000);
            bed.orders.clear();
            bed
        }

        fn is_open(&self) -> bool {
            self.policy.shown
        }

        /// How often it has opened or closed
        fn changes(&self) -> usize {
            self.orders.len()
        }
    }

    #[test]
    fn a_field_that_gets_the_focus_by_itself_does_not_open() {
        let mut bed = Bed::new();
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        assert!(!bed.is_open());
        // A tap on a button moves the focus
        bed.tap(APP, 400.0);
        bed.disable();
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        assert!(!bed.is_open());
        // A tap on another application, such as its icon
        bed.disable();
        bed.tap(OTHER, 100.0);
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        assert!(!bed.is_open());
    }

    #[test]
    fn a_field_that_has_the_focus_opens_for_a_tap_on_its_line() {
        let mut bed = Bed::new();
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        bed.tap(APP, 300.0);
        bed.wait(5000);
        assert!(!bed.is_open());
        bed.tap(APP, 90.0);
        bed.wait(TAP_SETTLES.as_millis() as u32);
        assert!(bed.is_open());
        assert_eq!(bed.changes(), 1);
    }

    #[test]
    fn a_tap_that_leaves_the_field_does_not_open() {
        let mut bed = Bed::new();
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        bed.tap(APP, 100.0);
        bed.wait(20);
        bed.disable();
        bed.wait(5000);
        assert_eq!(bed.changes(), 0);
    }

    #[test]
    fn below_the_cursor_only_fields_with_several_lines_open() {
        let terminal = Some((ContentHint::None, ContentPurpose::Terminal));
        for (kind, opens) in [(TEXT, false), (LINES, true), (terminal, true)] {
            let mut bed = Bed::new();
            bed.tap(APP, 300.0);
            bed.enable(APP, "window", kind, 100.0);
            bed.wait(5000);
            assert_eq!(bed.is_open(), opens);
        }
    }

    #[test]
    fn without_a_cursor_the_time_decides() {
        for (after, opens) in [(100, true), (600, false)] {
            let mut bed = Bed::new();
            bed.tap(APP, 100.0);
            bed.wait(after);
            bed.policy
                .field_active(APP, "window", TEXT, Lines::One, bed.now);
            bed.wait(5000);
            assert_eq!(bed.is_open(), opens);
        }
    }

    #[test]
    fn a_field_without_a_cursor_opens_if_the_tap_leaves_it_active() {
        for leaves in [false, true] {
            let mut bed = Bed::new();
            bed.policy
                .field_active(APP, "window", TEXT, Lines::One, bed.now);
            bed.wait(5000);
            bed.tap(APP, 100.0);
            if leaves {
                bed.disable();
            }
            bed.wait(500);
            assert_eq!(bed.is_open(), !leaves);
        }
    }

    #[test]
    fn a_field_of_another_application_does_not_keep_a_keyboard_opened_by_hand() {
        let mut bed = Bed::new();
        bed.policy.appeared(bed.place.clone(), bed.now);
        bed.focus(Some(Place::App("second")));
        bed.enable(OTHER, "second", TEXT, 100.0);
        bed.wait(1000);
        assert!(!bed.is_open());
        assert_eq!(bed.orders, [Order::HideAnyway]);
    }

    #[test]
    fn a_field_on_another_surface_was_not_tapped() {
        let mut bed = Bed::new();
        bed.tap(APP, 100.0);
        bed.focus(Some(Place::App("window")));
        bed.policy
            .field_active(APP, "dialog", TEXT, Lines::One, bed.now);
        bed.policy.field_moved(Cursor::Elsewhere);
        bed.wait(5000);
        assert!(!bed.is_open());
    }

    #[test]
    fn a_second_tap_opens_if_the_client_reports_a_wrong_place() {
        let mut bed = Bed::new();
        bed.enable(APP, "window", TEXT, 700.0);
        bed.wait(5000);
        bed.tap(APP, 100.0);
        bed.wait(500);
        assert!(!bed.is_open());
        bed.tap(APP, 110.0);
        bed.wait(500);
        assert!(bed.is_open());
    }

    #[test]
    fn a_tap_that_moves_the_field_to_itself_does_not_open() {
        for (kind, opens) in [(TEXT, false), (LINES, true)] {
            let mut bed = Bed::new();
            bed.enable(APP, "window", kind, 170.0);
            bed.policy
                .field_moved(Cursor::OwnLines(vec![(170.0, 190.0)]));
            bed.wait(5000);
            bed.tap(APP, 115.0);
            bed.policy
                .field_moved(Cursor::OwnLines(vec![(115.0, 135.0)]));
            bed.wait(5000);
            assert_eq!(bed.is_open(), opens);
        }
    }

    #[test]
    fn a_tap_on_the_next_field_counts_for_that_one() {
        let mut bed = Bed::new();
        bed.enable(APP, "window", TEXT, 170.0);
        bed.policy
            .field_moved(Cursor::OwnLines(vec![(170.0, 190.0)]));
        bed.wait(5000);
        bed.tap(APP, 115.0);
        bed.disable();
        bed.enable(APP, "window", TEXT, 115.0);
        bed.wait(5000);
        assert!(bed.is_open());
    }

    #[test]
    fn a_tap_beside_a_field_opens_only_if_it_selects_the_field() {
        // The cursor's line is from 100 to 120
        for (tap, opens) in [(60.0, true), (160.0, true), (50.0, false), (170.0, false)] {
            let mut bed = Bed::new();
            bed.enable(APP, "window", TEXT, 300.0);
            bed.wait(5000);
            bed.tap(APP, tap);
            bed.disable();
            bed.enable(APP, "window", TEXT, 100.0);
            bed.wait(5000);
            assert_eq!(bed.is_open(), opens);
        }
        // The field had the focus before
        let mut bed = Bed::new();
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        bed.tap(APP, 70.0);
        bed.wait(5000);
        assert!(!bed.is_open());
    }

    #[test]
    fn a_client_is_asked_once_where_the_cursor_is() {
        for (line, opens) in [(100.0, true), (700.0, false)] {
            let mut bed = Bed::new();
            bed.enable(APP, "window", TEXT, 700.0);
            bed.wait(5000);
            bed.tap(APP, 100.0);
            assert!(!bed.policy.asks_for_cursor(bed.now));
            bed.wait(200);
            assert!(bed.policy.asks_for_cursor(bed.now));
            assert!(!bed.policy.asks_for_cursor(bed.now));
            bed.disable();
            bed.enable(APP, "window", TEXT, line);
            bed.wait(500);
            assert_eq!(bed.is_open(), opens);
        }
    }

    #[test]
    fn a_field_does_not_bring_back_a_keyboard_that_is_going() {
        let mut bed = Bed::open();
        bed.policy.field_left(bed.now);
        bed.now += NEXT_FIELD;
        assert_eq!(
            bed.policy.decide(bed.place.as_ref(), bed.now),
            Some(Order::Hide)
        );
        assert_eq!(
            bed.policy
                .field_active(APP, "window", TEXT, Lines::One, bed.now),
            None
        );
    }

    #[test]
    fn a_finger_that_scrolls_does_not_open() {
        let mut bed = Bed::new();
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        bed.down(APP, 100.0);
        bed.policy.finger_moved((100.0, 130.0).into());
        bed.up();
        bed.wait(5000);
        assert!(!bed.is_open());
    }

    #[test]
    fn closes_when_the_field_is_gone() {
        let mut bed = Bed::open();
        bed.disable();
        assert!(bed.is_open());
        bed.wait(NEXT_FIELD.as_millis() as u32);
        assert!(!bed.is_open());
        assert_eq!(bed.orders, [Order::Hide]);
    }

    #[test]
    fn stays_for_the_next_field() {
        // By a script or the tabulator key
        let mut bed = Bed::open();
        bed.disable();
        bed.wait(100);
        bed.enable(APP, "window", TEXT, 200.0);
        bed.wait(5000);
        assert!(bed.is_open());
        // By a tap on a field of another window. The focus moves when the finger comes down.
        bed.focus(Some(Place::App("second")));
        bed.down(OTHER, 100.0);
        bed.wait(300);
        bed.up();
        bed.wait(100);
        bed.enable(OTHER, "second", TEXT, 100.0);
        bed.wait(5000);
        assert!(bed.is_open());
        assert!(bed.orders.iter().all(|o| matches!(o, Order::Show(_))));
    }

    #[test]
    fn closes_with_a_dialog_even_if_a_field_behind_it_gets_the_focus() {
        let mut bed = Bed::open();
        bed.focus(Some(Place::App("window")));
        bed.wait(5);
        bed.enable(APP, "parent", TEXT, 100.0);
        bed.wait(5000);
        assert!(!bed.is_open());
        assert_eq!(bed.orders.last(), Some(&Order::Hide));
    }

    #[test]
    fn closes_when_the_focus_goes_to_nothing_or_elsewhere() {
        for place in [Place::Nowhere, Place::Lock, Place::App("second")] {
            let mut bed = Bed::open();
            bed.focus(Some(place));
            bed.wait(FOCUS_SETTLES.as_millis() as u32);
            assert!(!bed.is_open());
            assert_eq!(bed.orders, [Order::HideAnyway]);
        }
    }

    #[test]
    fn hidden_by_hand_stays_hidden_until_the_next_tap() {
        let mut bed = Bed::open();
        bed.policy.disappeared();
        bed.enable(APP, "window", TEXT, 200.0);
        bed.wait(5000);
        assert!(!bed.is_open());
        bed.disable();
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        assert!(!bed.is_open());
        bed.tap(APP, 100.0);
        bed.wait(500);
        assert!(bed.is_open());
    }

    #[test]
    fn opened_by_hand_stays_until_the_application_is_left() {
        let mut bed = Bed::new();
        // From the shade
        bed.focus(None);
        bed.wait(100);
        bed.policy.appeared(None, bed.now);
        bed.focus(Some(Place::App("window")));
        bed.wait(5000);
        assert!(bed.is_open());
        // Fields come and go
        bed.tap(APP, 100.0);
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(1000);
        bed.disable();
        bed.wait(1000);
        assert!(bed.is_open());
        // A dialog, and the shade again
        bed.focus(Some(Place::App("window")));
        bed.wait(1000);
        bed.focus(None);
        bed.wait(1000);
        bed.focus(Some(Place::App("window")));
        bed.wait(1000);
        assert!(bed.is_open());
        bed.focus(Some(Place::App("second")));
        bed.wait(1000);
        assert!(!bed.is_open());
        assert_eq!(bed.orders.last(), Some(&Order::HideAnyway));
    }

    #[test]
    fn a_keyboard_that_does_not_go_is_held_by_the_user() {
        let mut bed = Bed::open();
        bed.disable();
        // The tile was switched on in the meantime.
        bed.now += NEXT_FIELD;
        assert_eq!(
            bed.policy.decide(bed.place.as_ref(), bed.now),
            Some(Order::Hide)
        );
        bed.wait(KEYBOARD_GOES.as_millis() as u32);
        assert!(matches!(bed.policy.open, Open::Hand { .. }));
        bed.focus(Some(Place::Lock));
        bed.wait(100);
        assert!(!bed.is_open());
    }

    #[test]
    fn a_hardware_keyboard_closes_it_and_only_the_user_opens_it() {
        let mut bed = Bed::open();
        let order = bed.policy.hardware_keyboard(true, bed.now);
        bed.order(order);
        assert!(!bed.is_open());
        bed.tap(APP, 100.0);
        bed.wait(5000);
        assert!(!bed.is_open());
        bed.policy.appeared(bed.place.clone(), bed.now);
        bed.wait(5000);
        assert!(bed.is_open());
        assert_eq!(bed.policy.hardware_keyboard(true, bed.now), None);
        bed.policy.disappeared();
        bed.policy.hardware_keyboard(false, bed.now);
        bed.policy.hardware_keyboard(false, bed.now);
        bed.tap(APP, 100.0);
        bed.wait(500);
        assert!(bed.is_open());
    }

    #[test]
    fn closing_it_forgets_the_tap() {
        let mut bed = Bed::new();
        bed.tap(APP, 100.0);
        bed.enable(APP, "window", TEXT, 100.0);
        let order = bed.policy.close(bed.now);
        bed.order(order);
        bed.enable(APP, "window", TEXT, 100.0);
        bed.wait(5000);
        assert!(!bed.is_open());
    }
}
