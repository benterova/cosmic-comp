// SPDX-License-Identifier: GPL-3.0-only

//! Which application is next when the user slides along the gesture bar.
//!
//! The applications are ordered by last use. While the user goes from one to the next, the order
//! stays as it is; otherwise the second swipe would lead back to where the first one came from.
//! It is brought up to date once the user does something with an application.

use super::{
    CosmicSurface, Shell, Workspace,
    focus::FocusTarget,
    motion::{Page, Picture, Snapshot},
    tablet::{self, LayerMapExt},
};
use crate::{state::State, utils::prelude::*};
use smithay::{
    backend::renderer::element::Id, desktop::layer_map_for_output, input::Seat, output::Output,
    utils::IsAlive, wayland::seat::WaylandFocus,
};
use std::time::Instant;

/// Windows (or anything that can stand for them in a test), last used first
#[derive(Debug)]
pub struct UseOrder<W> {
    order: Vec<W>,
    /// Set while the user goes through the applications: the one they have got to
    browsing: Option<W>,
    /// What the finger on the screen has settled, as it was before
    settled: Option<(Vec<W>, W)>,
}

impl<W> Default for UseOrder<W> {
    fn default() -> Self {
        UseOrder {
            order: Vec::new(),
            browsing: None,
            settled: None,
        }
    }
}

impl<W: PartialEq + Clone> UseOrder<W> {
    /// `window` got the focus.
    pub fn focused(&mut self, window: W) {
        if self.browsing.as_ref() == Some(&window) {
            return;
        }
        self.settle();
        self.to_front(window);
    }

    /// The user goes on to `window`, which must not change the order.
    pub fn browse_to(&mut self, window: W) {
        self.browsing = Some(window);
    }

    /// The user works with the application on screen.
    pub fn settle(&mut self) {
        if let Some(window) = self.browsing.take() {
            self.settled = Some((self.order.clone(), window.clone()));
            self.to_front(window);
        }
    }

    /// The finger that has settled it is part of a gesture, and the user goes on.
    pub fn unsettle(&mut self) {
        if let Some((order, window)) = self.settled.take() {
            self.order = order;
            self.browsing = Some(window);
        }
    }

    /// What was settled before stays so.
    pub fn forget_settled(&mut self) {
        self.settled = None;
    }

    pub fn retain(&mut self, keep: impl Fn(&W) -> bool) {
        self.order.retain(&keep);
        self.browsing.take_if(|window| !keep(window));
        self.settled.take_if(|(_, window)| !keep(window));
    }

    fn to_front(&mut self, window: W) {
        self.order.retain(|other| *other != window);
        self.order.insert(0, window);
    }

    /// Sort `windows` by last use. Those that never had the focus are the last.
    pub fn sort(&self, windows: Vec<W>) -> Vec<W> {
        let mut sorted = self
            .order
            .iter()
            .filter(|window| windows.contains(window))
            .cloned()
            .collect::<Vec<_>>();
        for window in windows {
            if !sorted.contains(&window) {
                sorted.push(window);
            }
        }
        sorted
    }
}

/// The applications before and after `current` in `order`. Without one on screen the last used is
/// the next older one.
pub fn neighbours<W: PartialEq + Clone>(
    order: &[W],
    current: Option<&W>,
) -> (Option<W>, Option<W>) {
    let Some(idx) = current.and_then(|current| order.iter().position(|w| w == current)) else {
        return (order.first().cloned(), None);
    };
    (
        order.get(idx + 1).cloned(),
        idx.checked_sub(1).and_then(|idx| order.get(idx)).cloned(),
    )
}

impl Shell {
    /// The window a dialog belongs to, or the window itself.
    pub fn main_window(&self, window: &CosmicSurface) -> CosmicSurface {
        let mut window = window.clone();
        // X11 windows can be in a cycle
        for _ in 0..8 {
            match self.parent_of(&window).map(|parent| match parent {
                super::focus::target::KeyboardFocusTarget::Fullscreen(surface) => Some(surface),
                parent => self.focused_element(&parent).map(|m| m.active_window()),
            }) {
                Some(Some(parent)) => window = parent,
                _ => break,
            }
        }
        window
    }

    /// The application the user sees on `workspace`, `None` on the home screen.
    pub fn app_on(&self, workspace: &Workspace, seat: &Seat<State>) -> Option<CosmicSurface> {
        if self.at_home(&workspace.output) {
            return None;
        }
        let window = match workspace.focus_stack.get(seat).last()? {
            FocusTarget::Window(mapped) => mapped.active_window(),
            FocusTarget::Fullscreen(surface) => surface.clone(),
        };
        Some(self.main_window(&window))
    }

    /// The applications on `output`, last used first, and which one is on screen.
    pub fn apps_on(
        &self,
        output: &Output,
        seat: &Seat<State>,
    ) -> (Vec<CosmicSurface>, Option<CosmicSurface>) {
        let windows = self
            .workspaces
            .spaces_for_output(output)
            .flat_map(|workspace| {
                let fullscreen = workspace.get_fullscreen_surfaces().map(|f| &f.surface);
                let mapped = workspace.mapped().map(|mapped| mapped.active_window());
                fullscreen.cloned().chain(mapped)
            })
            .filter(|window| window.alive() && self.parent_of(window).is_none())
            // Two that share the output are one place to go to.
            .filter(|window| !self.is_second_of_split(window, seat))
            .collect();
        let current = self
            .active_space(output)
            .and_then(|workspace| self.app_on(workspace, seat));
        (self.use_order.sort(windows), current)
    }

    /// The next older and the next newer application on `output`.
    pub fn quick_switch_neighbours(
        &self,
        output: &Output,
        seat: &Seat<State>,
    ) -> (Option<CosmicSurface>, Option<CosmicSurface>) {
        let (order, current) = self.apps_on(output, seat);
        neighbours(&order, current.as_ref())
    }

    /// Bring the pages in the overview up to date whose windows had only a part of the output and
    /// have drawn for all of it by now. Returns whether `output` has to be drawn.
    pub fn update_recents_pages(&mut self, output: &Output) -> bool {
        let Some(recents) = self.motion.recents_on(output) else {
            return false;
        };
        let waiting = recents.waiting().cloned().collect::<Vec<_>>();
        let mut draws = false;
        for window in waiting {
            // Two that still share it are only brought up to date.
            if self.split_partner(&window).is_none() {
                if !window.has_drawn_its_size() {
                    continue;
                }
                let has_frame =
                    (window.wl_surface()).is_some_and(|surface| Snapshot::new(&surface).is_some());
                if !has_frame {
                    draws |= (self.motion.recents_mut())
                        .is_some_and(|recents| recents.may_import(&window));
                    continue;
                }
            }
            if let Some(page) = self.page(&window, output, 0)
                && (self.motion.recents_mut())
                    .is_some_and(|recents| recents.set_page(&window, page, Instant::now()))
            {
                self.motion.redraw();
                draws = true;
            }
        }
        draws
    }

    /// Whether `window` was told to fill the output and has not drawn for it yet.
    pub fn awaits_full_size(&self, window: &CosmicSurface) -> bool {
        self.split_partner(window).is_none()
            && window.is_maximized(true)
            && !window.is_fullscreen(true)
            && window.is_outdated()
    }

    /// The last frame of `window`, for the place `side` beside the application on screen.
    pub fn page(&self, window: &CosmicSurface, output: &Output, side: i32) -> Option<Page> {
        let zone = layer_map_for_output(output).window_zone();
        let partner = self.split_partner(window);
        let dialogs = self
            .workspaces
            .spaces()
            .filter(|workspace| workspace.window_place(window).is_some())
            .flat_map(|workspace| workspace.mapped())
            .map(|mapped| mapped.active_window())
            .filter(|dialog| {
                let main = self.main_window(dialog);
                *dialog != main && (main == *window || Some(&main) == partner.as_ref())
            })
            .filter_map(|dialog| {
                let (location, _) = self.window_place(&dialog)?;
                let snapshot = Snapshot::of_hidden(&*dialog.wl_surface()?)?;
                let owner = (self.main_window(&dialog) != *window) as usize;
                Some((snapshot, location.as_logical().to_f64(), owner))
            })
            .collect();
        let picture = |window: &CosmicSurface| {
            let (location, mut geometry) = self.window_place(window)?;
            if self.awaits_full_size(window) {
                // It has all of it, but its last frame is from before. The rest is filled.
                geometry = tablet::maximized_geometry(window, zone.as_local());
            }
            Some(Picture {
                snapshot: Snapshot::of_hidden(&*window.wl_surface()?),
                location: location.as_logical().to_f64(),
                geometry: geometry.as_logical().to_f64(),
                id: Id::new(),
            })
        };
        let mut pictures = vec![picture(window)?];
        pictures.extend(partner.as_ref().and_then(picture));
        let is_pair = pictures.len() > 1;
        let geometry = match is_pair {
            true => zone.to_f64(),
            false => pictures[0].geometry,
        };
        Some(Page {
            side,
            pictures,
            geometry,
            dialogs,
            fills_zone: geometry.size == zone.size.to_f64(),
            ids: [Id::new(), Id::new()],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_is_fixed_while_browsing() {
        let mut uses = UseOrder::default();
        for app in ["a", "b", "c", "d"] {
            uses.focused(app);
        }
        let order = |uses: &UseOrder<&'static str>| uses.sort(vec!["a", "b", "c", "d"]);
        assert_eq!(order(&uses), ["d", "c", "b", "a"]);
        assert_eq!(neighbours(&order(&uses), Some(&"d")), (Some("c"), None));

        for app in ["c", "b"] {
            uses.browse_to(app);
            uses.focused(app);
        }
        assert_eq!(order(&uses), ["d", "c", "b", "a"]);
        assert_eq!(
            neighbours(&order(&uses), Some(&"b")),
            (Some("a"), Some("c"))
        );

        // A touch in the application
        uses.settle();
        assert_eq!(order(&uses), ["b", "d", "c", "a"]);
    }

    #[test]
    fn another_window_ends_browsing() {
        let mut uses = UseOrder::default();
        uses.focused("a");
        uses.focused("b");
        uses.browse_to("a");
        uses.focused("a");
        uses.focused("new");
        assert_eq!(uses.sort(vec!["a", "b", "new"]), ["new", "a", "b"]);
    }

    #[test]
    fn unknown_and_closed_windows() {
        let mut uses = UseOrder::default();
        uses.focused("a");
        uses.focused("b");
        assert_eq!(uses.sort(vec!["x", "a"]), ["a", "x"]);
        assert_eq!(neighbours(&["a", "x"], None), (Some("a"), None));
        assert_eq!(neighbours::<&str>(&[], None), (None, None));
        uses.retain(|w| *w != "b");
        assert_eq!(uses.sort(vec!["a", "b"]), ["a", "b"]);
    }
}
