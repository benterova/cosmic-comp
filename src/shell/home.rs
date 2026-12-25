// SPDX-License-Identifier: GPL-3.0-only

//! The home screen of the tablet mode.
//!
//! It is a client with a surface on the bottom layer that is always there. Going home takes the
//! windows of an output out of its way: they are neither drawn nor touched and have no focus, but
//! stay open. The next window that gets the focus brings them back.

use super::{CosmicSurface, Shell, focus::target::KeyboardFocusTarget, tablet};
use crate::{
    state::State, utils::prelude::*, wayland::handlers::toplevel_management::icon_rectangle,
};
use smithay::{
    desktop::layer_map_for_output,
    input::Seat,
    output::Output,
    utils::{Logical, Point, Rectangle},
    wayland::{
        seat::WaylandFocus,
        shell::wlr_layer::{ExclusiveZone, KeyboardInteractivity, Layer},
    },
};

/// Layer shell namespace of the home screen
pub const NAMESPACE: &str = "cosmic-ext-tablet-home";
/// Tells the home screen that the user has come back to it
pub const RESET: &str = "cosmic-ext-tablet-home home";
/// Shows all applications on the home screen
pub const SHOW_APPS: &str = "cosmic-ext-tablet-home apps";

/// A finger hits the row of an icon if it is this close above or below it.
const ROW: f64 = 14.0;

/// The outputs that show the home screen instead of windows
#[derive(Debug, Default)]
pub struct Home {
    outputs: Vec<Output>,
    /// Where a finger was last seen, for what opens next
    touch: Option<Point<f64, Global>>,
}

/// Whether there is a home screen to go to.
pub fn exists(output: &Output) -> bool {
    tablet::mode()
        && layer_map_for_output(output)
            .layers()
            .any(|layer| layer.namespace() == NAMESPACE)
}

/// Whether the home screen shows something above itself, such as the sheet with all applications. The
/// home screen itself is the one surface that ignores the space of the panel and the gesture bar.
/// What waits outside of the output, or is about to leave it, does not count.
pub fn shows_sheet(output: &Output) -> bool {
    let map = layer_map_for_output(output);
    let middle = output.geometry().size.h / 2;
    map.layers().any(|layer| {
        layer.namespace() == NAMESPACE
            && layer.cached_state().exclusive_zone != ExclusiveZone::DontCare
            && (map.layer_geometry(layer)).is_some_and(|geometry| geometry.loc.y < middle)
    })
}

impl Shell {
    /// Whether the windows of `output` are out of the way.
    pub fn at_home(&self, output: &Output) -> bool {
        self.home.outputs.contains(output)
    }

    /// Whether the windows of `output` are not drawn. On their way home they still are.
    pub fn hides_windows(&self, output: &Output) -> bool {
        self.motion.draws_app(output) || self.at_home(output) && !self.motion.carries_app(output)
    }

    /// Whether the user sees the home screen, because there is no window or it is out of the way.
    pub fn shows_home(&self, output: &Output, seat: &Seat<State>) -> bool {
        self.active_space(output)
            .is_none_or(|workspace| self.app_on(workspace, seat).is_none())
    }

    /// Take the windows out of the way. The caller has to update the focus.
    pub fn hide_windows(&mut self, output: &Output) {
        if !self.at_home(output) {
            self.home.outputs.push(output.clone());
        }
    }

    pub fn forget_home(&mut self) {
        self.home = Home::default();
    }

    pub fn finger_at(&mut self, position: Point<f64, Global>) {
        self.home.touch = Some(position);
    }

    /// Where a finger was last seen on `output`
    pub fn touched_on(&self, output: &Output) -> Option<Point<f64, Logical>> {
        let geometry = output.geometry().to_f64();
        (self.home.touch)
            .filter(|position| geometry.contains(*position))
            .map(|position| (position - geometry.loc).as_logical())
    }

    /// Where the home screen shows the application on screen, relative to the output
    pub fn icon_on_home(
        &self,
        output: &Output,
        seat: &Seat<State>,
    ) -> Option<Rectangle<f64, Logical>> {
        let window = self.app_on(self.active_space(output)?, seat)?;
        Some(icon_rectangle(output, &window)?.as_logical().to_f64())
    }

    /// What gets the keyboard on the home screen: its surface, if it asks for it.
    pub fn home_focus(&self, output: &Output) -> Option<KeyboardFocusTarget> {
        layer_map_for_output(output)
            .layers_on(Layer::Bottom)
            .find(|layer| {
                layer.namespace() == NAMESPACE
                    && layer.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive
            })
            .cloned()
            .map(KeyboardFocusTarget::from)
    }

    /// `window` gets the focus, so the windows of its output come back. It grows from the place
    /// that was touched last.
    pub fn leave_home(&mut self, window: &CosmicSurface) {
        if self.home.outputs.is_empty() {
            return;
        }
        let output = window
            .wl_surface()
            .and_then(|surface| self.workspace_for_surface(&surface))
            .map(|(_, output)| output);
        let Some(output) = output.filter(|output| self.at_home(output)) else {
            return;
        };
        self.home.outputs.retain(|other| *other != output);
        if let Some(set) = self.workspaces.sets.get_mut(&output) {
            // There is nothing to slide away from.
            set.previously_active = None;
        }
        if tablet::motion() {
            let main = self.main_window(window);
            let touched = self.touched_on(&output);
            // It was opened by its icon, or by something else that shows it.
            let icon = icon_rectangle(&output, &main).map(|icon| icon.as_logical().to_f64());
            let icon = icon.filter(|icon| {
                touched.is_none_or(|touched| {
                    (icon.loc.y - ROW..icon.loc.y + icon.size.h + ROW).contains(&touched.y)
                })
            });
            let from = icon
                .map(|icon| icon.loc + icon.size.downscale(2.0).to_point())
                .or(touched);
            let fills = main.is_maximized(false) || main.is_fullscreen(false);
            self.motion.bring_app(&output, &main, from, !fills);
        }
    }
}
