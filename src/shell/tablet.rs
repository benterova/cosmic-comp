// SPDX-License-Identifier: GPL-3.0-only

//! Behaviour for tablets, switched on by `tablet_mode` in the config.
//!
//! The setting is process-wide, because it is needed deep inside window elements that have no
//! access to the config.

use super::CosmicSurface;
use crate::utils::geometry::Local;
use cosmic_comp_config::{CosmicCompConfig, EdgeSwipeAction};
use smithay::{
    backend::input::{InputBackend, InputEvent},
    desktop::{LayerMap, LayerSurface, WindowSurface},
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities,
    utils::{Logical, Rectangle},
    wayland::shell::wlr_layer::Anchor,
    xwayland::xwm::WmWindowType,
};
use std::sync::atomic::{AtomicBool, Ordering};

static MODE: AtomicBool = AtomicBool::new(false);
static MOTION: AtomicBool = AtomicBool::new(false);
static BAR: AtomicBool = AtomicBool::new(false);
static LOCKED: AtomicBool = AtomicBool::new(false);
static TOUCH_USED_LAST: AtomicBool = AtomicBool::new(false);

pub fn mode() -> bool {
    MODE.load(Ordering::Relaxed)
}

/// Returns `true` if this changed the mode.
pub fn set_mode(enabled: bool) -> bool {
    MODE.swap(enabled, Ordering::Relaxed) != enabled
}

/// Whether windows and shell surfaces are animated, see [`motion`](super::motion).
pub fn motion() -> bool {
    mode() && MOTION.load(Ordering::Relaxed)
}

/// Whether surfaces fade and slide when they come and go. The same language in desktop mode, where
/// there are no gestures that move applications.
pub fn effects() -> bool {
    MOTION.load(Ordering::Relaxed)
}

pub fn set_motion(enabled: bool) {
    MOTION.store(enabled, Ordering::Relaxed);
}

/// Height of the strip at the bottom that belongs to the gesture bar, in logical pixels.
pub const BAR_HEIGHT: i32 = 20;

/// Whether there is a gesture bar. It keeps [`BAR_HEIGHT`] at the bottom of the screen free from
/// windows and shell surfaces, because a handle above them would cover their controls, and a
/// finger on it could mean either.
pub fn bar() -> bool {
    BAR.load(Ordering::Relaxed)
}

/// Returns `true` if this added or removed the gesture bar.
pub fn set_bar(config: &CosmicCompConfig) -> bool {
    let swipes = &config.touch_edge_swipes;
    let bar = config.tablet_mode
        && config.tablet_gesture_bar
        && swipes.enabled
        && swipes.bottom != EdgeSwipeAction::None;
    BAR.swap(bar, Ordering::Relaxed) != bar
}

/// The lock screen has no gesture bar, so shell surfaces above it get the whole screen.
pub fn set_locked(locked: bool) {
    LOCKED.store(locked, Ordering::Relaxed);
}

/// Layer shell geometry with the gesture bar taken into account. Use this in place of the methods
/// of [`LayerMap`], which knows nothing about the bar.
pub trait LayerMapExt {
    /// The area for windows
    fn window_zone(&self) -> Rectangle<i32, Logical>;
    /// Where a layer surface is. Surfaces at the bottom edge sit on top of the gesture bar.
    fn placed_layer_geometry(&self, layer: &LayerSurface) -> Option<Rectangle<i32, Logical>>;
}

impl LayerMapExt for LayerMap {
    fn window_zone(&self) -> Rectangle<i32, Logical> {
        let mut zone = self.non_exclusive_zone();
        if bar() {
            zone.size.h = (zone.size.h - BAR_HEIGHT).max(0);
        }
        zone
    }

    fn placed_layer_geometry(&self, layer: &LayerSurface) -> Option<Rectangle<i32, Logical>> {
        let mut geometry = self.layer_geometry(layer)?;
        let anchor = layer.cached_state().anchor;
        if bar()
            && !LOCKED.load(Ordering::Relaxed)
            && anchor.contains(Anchor::BOTTOM)
            && !anchor.contains(Anchor::TOP)
        {
            geometry.loc.y -= BAR_HEIGHT;
        }
        Some(geometry)
    }
}

/// What clients are told about window management. Clients that respect it hide the buttons for
/// everything else, which has no use when every application fills the screen.
pub fn capabilities() -> Vec<WmCapabilities> {
    if mode() {
        vec![WmCapabilities::Fullscreen]
    } else {
        vec![
            WmCapabilities::Fullscreen,
            WmCapabilities::Maximize,
            WmCapabilities::Minimize,
            WmCapabilities::WindowMenu,
        ]
    }
}

/// Whether a window is an application of its own. The others belong to one and float above it:
/// windows with a parent, modal dialogs, and what X11 clients use for menus and the like.
pub fn is_app(window: &CosmicSurface) -> bool {
    match window.0.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            toplevel.parent().is_none() && !window.is_modal_dialog()
        }
        WindowSurface::X11(surface) => {
            !surface.is_override_redirect()
                && !surface.is_modal()
                && surface.is_transient_for().is_none()
                && matches!(
                    surface.window_type(),
                    None | Some(
                        WmWindowType::Normal
                            | WmWindowType::Dialog
                            | WmWindowType::Utility
                            | WmWindowType::Splash
                    )
                )
        }
    }
}

/// Height of the bar that Brave draws at the top of an installed web application, in logical pixels.
/// It has an icon, a title and a menu, and there is no setting to leave it out.
const WEB_APP_BAR: i32 = 26;

/// Whether this is the identifier of an installed web application of a Chromium browser, such as
/// `brave-agimnkijcaahngcdmfeangaknmldooml-Default`. Its bar has the known height in Brave only.
fn is_web_app(app_id: &str) -> bool {
    app_id
        .strip_prefix("brave-")
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(id, _)| id.len() == 32 && id.bytes().all(|b| matches!(b, b'a'..=b'p')))
}

/// Where a maximized `window` goes in the area for windows. The bar of a web application goes
/// below the panel, which is drawn above windows and gets the touches there. Without a panel that
/// is high enough the bar stays.
pub fn maximized_geometry(
    window: &CosmicSurface,
    mut zone: Rectangle<i32, Local>,
) -> Rectangle<i32, Local> {
    if mode() && zone.loc.y >= WEB_APP_BAR && is_web_app(&window.app_id()) {
        zone.loc.y -= WEB_APP_BAR;
        zone.size.h += WEB_APP_BAR;
    }
    zone
}

fn has_fixed_size(window: &CosmicSurface) -> bool {
    let min_size = window.min_size_without_ssd();
    min_size.is_some() && min_size == window.max_size_without_ssd()
}

/// Applications fill the screen if they can. The others are in its center.
pub fn opens_maximized(window: &CosmicSurface) -> bool {
    mode() && is_app(window) && !has_fixed_size(window)
}

/// Remember whether the user currently works with a finger or with a mouse or keyboard.
pub fn note_input<B: InputBackend>(event: &InputEvent<B>) {
    match event {
        InputEvent::TouchDown { .. } => TOUCH_USED_LAST.store(true, Ordering::Relaxed),
        InputEvent::Keyboard { .. }
        | InputEvent::PointerMotion { .. }
        | InputEvent::PointerMotionAbsolute { .. }
        | InputEvent::PointerButton { .. } => TOUCH_USED_LAST.store(false, Ordering::Relaxed),
        _ => {}
    }
}

/// Whether windows have to stay maximized: a finger easily hits a window button or taps a header
/// twice, and could hardly get the window back to full size.
pub fn keeps_maximized() -> bool {
    mode() && TOUCH_USED_LAST.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::is_web_app;

    #[test]
    fn web_applications() {
        assert!(is_web_app("brave-agimnkijcaahngcdmfeangaknmldooml-Default"));
        assert!(is_web_app("brave-agimnkijcaahngcdmfeangaknmldooml-Profile_1"));
        assert!(!is_web_app("brave-browser"));
        assert!(!is_web_app("brave-www.youtube.com__-Default"));
        assert!(!is_web_app("chrome-agimnkijcaahngcdmfeangaknmldooml-Default"));
    }
}
