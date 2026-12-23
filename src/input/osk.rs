// SPDX-License-Identifier: GPL-3.0-only

//! When the on-screen keyboard opens and closes in tablet mode.
//!
//! It opens when the user touches an application and that makes a text field active. A field that becomes active by
//! itself, for example because an application has just started or its window came back to the front, does not open it.
//! A tap on the line of a field that is active already opens it too: the client has nothing to tell us in that case.
//! In a popup, such as the one of a browser extension, any tap does that while a field is active: applications report the
//! line relative to the popup or to its window, so that it cannot be compared.
//! It closes when the field is left, which includes every change of the keyboard focus: a client that has lost the focus
//! can no longer tell us that its field is not active any more.

use crate::{shell::tablet, state::State};
use smithay::{
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
            ContentHint, ContentPurpose,
        },
        wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::{get_parent, get_role},
        shell::xdg::XDG_POPUP_ROLE,
        text_input::TextInputSeat,
    },
};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Time between lifting the finger and the application making the field active
const AFTER_TOUCH: Duration = Duration::from_millis(1000);
/// Applications leave and enter fields in quick succession when the user goes from one to the next.
const NEXT_FIELD: Duration = Duration::from_millis(300);

/// A finger that moves further than this is scrolling.
const TAP_DISTANCE: f64 = 16.0;
/// Time for the application to leave the field, if the tap was on something else
const TAP_SETTLES: Duration = Duration::from_millis(150);
/// The field is a bit higher than the cursor in it.
const FIELD_MARGIN: f64 = 18.0;

type ContentType = Option<(ContentHint, ContentPurpose)>;

#[derive(Debug, Clone, Copy)]
struct Tap {
    start: Point<f64, Logical>,
    /// Top of the touched surface, in the same space as `start`
    top: f64,
    popup: bool,
}

impl Tap {
    fn is_on_line_of(&self, cursor: Rectangle<i32, Logical>) -> bool {
        if self.popup {
            return true;
        }
        let y = self.start.y - self.top;
        let top = f64::from(cursor.loc.y);
        let bottom = top + f64::from(cursor.size.h);
        cursor.size.h > 0 && y >= top - FIELD_MARGIN && y <= bottom + FIELD_MARGIN
    }
}

struct Policy {
    tap: Option<Tap>,
    content_type: ContentType,
    /// Surface of the application touched last
    touched: Option<(ObjectId, Instant)>,
    /// Surface of the application the keyboard is or was last open for
    field: Option<ObjectId>,
    open: bool,
    closed: Option<Instant>,
}

static POLICY: Mutex<Policy> = Mutex::new(Policy {
    tap: None,
    content_type: None,
    touched: None,
    field: None,
    open: false,
    closed: None,
});

impl Policy {
    fn opens(
        &mut self,
        surface: ObjectId,
        now: Instant,
        same: impl Fn(&ObjectId, &ObjectId) -> bool,
    ) -> bool {
        let recent = |since: Instant, limit| now.saturating_duration_since(since) < limit;
        let touched = self
            .touched
            .as_ref()
            .is_some_and(|(id, at)| same(id, &surface) && recent(*at, AFTER_TOUCH));
        let next_field = self.field.as_ref().is_some_and(|id| same(id, &surface))
            && (self.open || self.closed.is_some_and(|at| recent(at, NEXT_FIELD)));
        if touched || next_field {
            self.open = true;
            self.field = Some(surface);
        }
        touched || next_field
    }

    fn closes(&mut self, now: Instant) -> bool {
        let was_open = std::mem::take(&mut self.open);
        if was_open {
            self.closed = Some(now);
        }
        was_open
    }
}

/// A finger went down on this surface of an application or of the shell. `top` is where the surface starts.
pub fn touched(surface: ObjectId, start: Point<f64, Logical>, top: f64, popup: bool) {
    let mut policy = POLICY.lock().unwrap();
    policy.touched = Some((surface, Instant::now()));
    policy.tap = Some(Tap { start, top, popup });
}

/// Whether the surface is an xdg popup or part of one
pub fn is_popup(surface: &WlSurface) -> bool {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    get_role(&root) == Some(XDG_POPUP_ROLE)
}

pub fn moved(position: Point<f64, Logical>) {
    let mut policy = POLICY.lock().unwrap();
    policy.tap.take_if(|tap| {
        let way = position - tap.start;
        way.x.hypot(way.y) > TAP_DISTANCE
    });
}

impl State {
    /// The finger was lifted. Many applications react only now.
    pub fn osk_finger_lifted(&mut self) {
        let mut policy = POLICY.lock().unwrap();
        if let Some((_, at)) = policy.touched.as_mut() {
            *at = Instant::now();
        }
        let Some(tap) = policy.tap.take().filter(|_| tablet::mode()) else {
            return;
        };
        drop(policy);
        let timer = Timer::from_duration(TAP_SETTLES);
        let _ = self
            .common
            .event_loop_handle
            .insert_source(timer, move |_, _, state| {
                state.osk_open_for_tap(tap);
                TimeoutAction::Drop
            });
    }

    fn osk_open_for_tap(&mut self, tap: Tap) {
        let seat = self.common.shell.read().seats.last_active().clone();
        let text_input = seat.text_input();
        let Some(surface) = text_input.focus() else {
            return;
        };
        if !text_input
            .cursor_rectangle()
            .is_some_and(|cursor| tap.is_on_line_of(cursor))
        {
            return;
        }
        let mut policy = POLICY.lock().unwrap();
        let now = Instant::now();
        if policy.opens(surface.id(), now, ObjectId::same_client_as)
            && let Some(ei_state) = self.common.dbus_state.ei_state()
        {
            // The user may have hidden the keyboard, so tell it even if it is open as far as we know.
            ei_state.activated(policy.content_type);
        }
    }
}

/// A text field became active. Returns whether the keyboard has to open.
pub fn field_active(surface: Option<&impl Resource>, content_type: ContentType) -> bool {
    let Some(surface) = surface.filter(|_| tablet::mode()) else {
        return true;
    };
    let mut policy = POLICY.lock().unwrap();
    policy.content_type = content_type;
    policy.opens(surface.id(), Instant::now(), ObjectId::same_client_as)
}

/// The text field is not active any more, or the focus went elsewhere. Returns whether the keyboard was open.
pub fn field_left() -> bool {
    POLICY.lock().unwrap().closes(Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy {
            tap: None,
            content_type: None,
            touched: None,
            field: None,
            open: false,
            closed: None,
        }
    }

    // Null ids stand for surfaces; `same` decides whether they belong to one client.
    fn opens(policy: &mut Policy, now: Instant, same: bool) -> bool {
        policy.opens(ObjectId::null(), now, |_, _| same)
    }

    #[test]
    fn only_a_touch_of_the_same_client_opens() {
        let now = Instant::now();
        let mut p = policy();
        assert!(!opens(&mut p, now, true));
        p.touched = Some((ObjectId::null(), now));
        assert!(!opens(&mut p, now, false));
        assert!(!opens(&mut p, now + AFTER_TOUCH, true));
        assert!(opens(&mut p, now + AFTER_TOUCH / 2, true));
    }

    #[test]
    fn stays_open_for_the_next_field_but_not_after_coming_back() {
        let now = Instant::now();
        let mut p = policy();
        p.touched = Some((ObjectId::null(), now));
        assert!(opens(&mut p, now, true));
        let later = now + 5 * AFTER_TOUCH;
        assert!(p.closes(later));
        assert!(!p.closes(later));
        assert!(opens(&mut p, later + NEXT_FIELD / 2, true));
        assert!(p.closes(later));
        assert!(!opens(&mut p, later + NEXT_FIELD, true));
    }

    #[test]
    fn only_taps_on_the_line_of_the_field_count() {
        let tap = |y: f64| Tap {
            start: (300.0, y).into(),
            top: 27.0,
            popup: false,
        };
        let cursor = Rectangle::new((150, 45).into(), (1, 20).into());
        assert!(tap(27.0 + 55.0).is_on_line_of(cursor));
        assert!(tap(27.0 + 45.0 - FIELD_MARGIN).is_on_line_of(cursor));
        assert!(!tap(27.0 + 15.0).is_on_line_of(cursor));
        assert!(!tap(400.0).is_on_line_of(cursor));
        let in_popup = Tap {
            popup: true,
            ..tap(400.0)
        };
        assert!(in_popup.is_on_line_of(cursor));
        assert!(!tap(27.0).is_on_line_of(Rectangle::default()));
    }
}
