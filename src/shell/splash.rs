// SPDX-License-Identifier: GPL-3.0-only

//! What is on screen while an application starts from the home screen.
//!
//! A card with its icon grows from the place that was touched, at once, and waits there. The first
//! frame of the application fades in on it. Nothing is drawn while it waits.

use super::{
    element::gesture::SplashIcon,
    home,
    motion::{Glide, Placement},
    recents::RADIUS,
    tablet::{self, BAR_HEIGHT, LayerMapExt},
};
use crate::{state::State, utils::prelude::*};
use calloop::timer::{TimeoutAction, Timer};
use smithay::{
    backend::renderer::element::Id,
    desktop::{WindowSurfaceType, layer_map_for_output},
    output::Output,
    utils::{Logical, Point, Rectangle, Size},
    wayland::xdg_activation::XdgActivationTokenData,
};
use std::time::{Duration, Instant};

/// Slow applications take a few seconds. One that shows nothing after this time will not do it.
const LIMIT: Duration = Duration::from_secs(12);
/// Size of the icon at the end, and of the icon on the home screen
const ICON: f64 = 96.0;
const HOME_ICON: f64 = 48.0;
/// The time in which the application fades in on the card. The card stays below it until then.
const COVERED: Duration = Duration::from_millis(180);

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// Comes, or is there. 0 is the place that was touched, 1 the whole screen.
    Open(Glide),
    /// The application is there and fades in. Then the card fades out below it, which is only seen
    /// if the application does not fill the screen.
    Covered(Glide, Glide),
    /// Goes back to where it came from
    Leaving(Glide),
}

#[derive(Debug)]
pub struct Splash {
    pub output: Output,
    phase: Phase,
    from: Placement,
    /// Of the card at full size, relative to the output
    pub geometry: Rectangle<f64, Logical>,
    pub icon: SplashIcon,
    pub id: Id,
    /// Tells it from the next one
    pub serial: u32,
}

/// Where a card at `card` starts, so that its middle is at `touched` and it is as large as an icon.
/// Everything is relative to an output of this size, and scaled around its center.
fn start(
    output: Size<f64, Logical>,
    card: Rectangle<f64, Logical>,
    touched: Point<f64, Logical>,
) -> Placement {
    let center = output.downscale(2.0).to_point();
    let middle = card.loc + card.size.downscale(2.0).to_point();
    let scale = HOME_ICON / card.size.w.min(card.size.h).max(HOME_ICON);
    Placement {
        offset: touched - (center + (middle - center).upscale(scale)),
        center,
        scale,
        alpha: 0.0,
    }
}

impl Splash {
    fn new(
        output: &Output,
        geometry: Rectangle<f64, Logical>,
        touched: Point<f64, Logical>,
        icon: SplashIcon,
        serial: u32,
        now: Instant,
    ) -> Self {
        let size = output.geometry().size.to_f64().as_logical();
        Splash {
            output: output.clone(),
            phase: Phase::Open(Glide::new(0.0, 1.0, 0.0, now)),
            from: start(size, geometry, touched),
            geometry,
            icon,
            id: Id::new(),
            serial,
        }
    }

    fn glide(&self) -> Glide {
        match self.phase {
            Phase::Open(glide) | Phase::Covered(glide, _) | Phase::Leaving(glide) => glide,
        }
    }

    /// Where the card is, scaled around the middle of the output
    pub fn placement(&self, now: Instant) -> Placement {
        let progress = self.glide().value(now).clamp(0.0, 1.0);
        let there = Placement {
            center: self.from.center,
            ..Placement::REST
        };
        let fade = match self.phase {
            Phase::Covered(_, fade) => fade.value(now),
            _ => 1.0,
        };
        Placement {
            // It is there before it is large.
            alpha: ((progress * 6.0).min(1.0) * fade).clamp(0.0, 1.0) as f32,
            ..self.from.towards(&there, progress)
        }
    }

    /// How far the home screen is at the front, see `AppMotion::home_depth`
    pub fn home_depth(&self, now: Instant) -> f64 {
        match self.phase {
            // The application is there, or something in front of the home screen.
            Phase::Covered(..) => 1.0,
            Phase::Open(glide) | Phase::Leaving(glide) => 1.0 - glide.value(now).clamp(0.0, 1.0),
        }
    }

    /// Radius of its corners on screen
    pub fn radius(&self, now: Instant) -> f64 {
        RADIUS * ((1.0 - self.placement(now).scale) / 0.15).clamp(0.0, 1.0)
    }

    /// Where the middle of the icon is, relative to the output, how much smaller it is, and its alpha
    pub fn icon_placement(&self, now: Instant) -> (Point<f64, Logical>, f64, f32) {
        let card = self.placement(now);
        let middle = self.geometry.loc + self.geometry.size.downscale(2.0).to_point();
        let center = card.center + (middle - card.center).upscale(card.scale) + card.offset;
        let progress = self.glide().value(now).clamp(0.0, 1.0);
        let size = HOME_ICON + (ICON - HOME_ICON) * progress;
        (center, size / ICON, card.alpha)
    }

    /// Whether it waits for its application, or comes for it
    pub fn waits(&self) -> bool {
        matches!(self.phase, Phase::Open(_))
    }

    /// The application is there. Returns where it starts, and how it goes on from there.
    pub fn cover(&mut self, now: Instant) -> Option<(Placement, Glide)> {
        let Phase::Open(glide) = self.phase else {
            return None;
        };
        self.phase = Phase::Covered(glide, Glide::new(1.0, 0.0, 0.0, now + COVERED));
        Some((self.from, glide))
    }

    pub fn leave(&mut self, now: Instant) {
        if let Phase::Open(glide) = self.phase {
            let back = Glide::new(glide.value(now), 0.0, glide.velocity(now), now);
            self.phase = Phase::Leaving(back);
        }
    }

    pub fn glides(&self, now: Instant) -> bool {
        match self.phase {
            Phase::Open(glide) => !glide.done(now),
            Phase::Covered(..) | Phase::Leaving(_) => true,
        }
    }

    pub fn is_over(&self, now: Instant) -> bool {
        match self.phase {
            Phase::Open(_) => false,
            Phase::Covered(_, glide) | Phase::Leaving(glide) => glide.done(now),
        }
    }
}

/// The part of the output that applications have, with the strip of the gesture bar
fn card_geometry(output: &Output) -> Rectangle<f64, Logical> {
    let mut zone = layer_map_for_output(output).window_zone();
    if tablet::bar() {
        zone.size.h += BAR_HEIGHT;
    }
    zone.to_f64()
}

impl State {
    /// The home screen asks for a token, because it starts an application.
    pub fn show_splash(&mut self, data: &XdgActivationTokenData) {
        if !tablet::motion() {
            return;
        }
        let (Some(app_id), Some(surface)) = (&data.app_id, &data.surface) else {
            return;
        };
        let evlh = self.common.event_loop_handle.clone();
        let mut shell = self.common.shell.write();
        let output = shell.outputs().find(|output| {
            layer_map_for_output(output)
                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .is_some_and(|layer| layer.namespace() == home::NAMESPACE)
        });
        let Some(output) = output.cloned() else {
            return;
        };
        let seat = shell.seats.last_active().clone();
        if !shell.shows_home(&output, &seat) || shell.session_lock.is_some() {
            return;
        }
        // Without an icon it would be an empty card.
        let Some(icon) = SplashIcon::for_app(app_id, &output, evlh.clone(), shell.theme().clone())
        else {
            return;
        };
        let geometry = card_geometry(&output);
        let touched = shell.touched_on(&output).unwrap_or_else(|| {
            geometry.loc + geometry.size.downscale(2.0).to_point()
        });
        let now = Instant::now();
        let serial = shell.motion.splash_serial();
        let splash = Splash::new(&output, geometry, touched, icon, serial, now);
        shell.motion.show_splash(splash);
        // The first window has to come from the home screen, too.
        shell.hide_windows(&output);
        drop(shell);
        self.backend.schedule_render(&output);

        let _ = evlh.insert_source(Timer::from_duration(LIMIT), move |_, _, state| {
            let mut shell = state.common.shell.write();
            let output = shell.motion.leave_splash(Some(serial));
            drop(shell);
            if let Some(output) = output {
                state.backend.schedule_render(&output);
            }
            TimeoutAction::Drop
        });
    }

    /// A finger goes down while an application starts. The card takes it, because the home screen
    /// is behind it. At an edge it is the start of a swipe, which takes the card away.
    pub fn splash_down(&mut self, output: &Output, position: Point<f64, Global>) -> bool {
        let mut shell = self.common.shell.write();
        let Some(card) = shell.motion.waiting_splash(output).map(|s| s.geometry) else {
            return false;
        };
        let place = (position - output.geometry().loc.to_f64()).as_logical();
        if !card.contains(place) {
            // The panel is still there.
            return false;
        }
        const EDGE: f64 = 24.0;
        let inside = Rectangle::new(
            card.loc + Point::new(EDGE, 0.0),
            card.size - Size::new(2.0 * EDGE, EDGE),
        );
        if !inside.contains(place) {
            shell.motion.leave_splash(None);
            drop(shell);
            self.backend.schedule_render(output);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_starts_as_large_as_an_icon_where_the_finger_was() {
        let output = Size::new(1280.0, 800.0);
        let card = Rectangle::new(Point::new(0.0, 32.0), Size::new(1280.0, 768.0));
        let touched = Point::new(900.0, 300.0);
        let start = start(output, card, touched);
        let on_screen = |p: Point<f64, Logical>| {
            start.center + (p - start.center).upscale(start.scale) + start.offset
        };
        let middle = on_screen(Point::new(640.0, 416.0));
        assert!((middle.x - 900.0).abs() < 1e-6 && (middle.y - 300.0).abs() < 1e-6);
        let height = on_screen(Point::new(0.0, 800.0)).y - on_screen(Point::new(0.0, 32.0)).y;
        assert!((height - HOME_ICON).abs() < 1e-6);
    }
}
