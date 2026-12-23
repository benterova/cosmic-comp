// SPDX-License-Identifier: GPL-3.0-only

//! Behaviour for tablets, switched on by `tablet_mode` in the config.
//!
//! The setting is process-wide, because it is needed deep inside window elements that have no
//! access to the config.

use super::{CosmicSurface, layout};
use smithay::{
    backend::input::{InputBackend, InputEvent},
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities,
};
use std::sync::atomic::{AtomicBool, Ordering};

static MODE: AtomicBool = AtomicBool::new(false);
static MOTION: AtomicBool = AtomicBool::new(false);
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

pub fn set_motion(enabled: bool) {
    MOTION.store(enabled, Ordering::Relaxed);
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

/// Normal windows fill the screen. Dialogs, windows with a parent and windows of a fixed size float.
pub fn opens_maximized(window: &CosmicSurface) -> bool {
    mode() && !layout::is_dialog(window)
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
