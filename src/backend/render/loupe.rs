// SPDX-License-Identifier: GPL-3.0-only

//! The magnifier above a finger that moves the cursor in a text. See [`input::loupe`](crate::input::loupe).
//!
//! It draws the surfaces of the window a second time, larger and cut to a capsule. That needs no copy of the screen, and what
//! the application redraws is redrawn in the magnifier by the same rules: a blinking cursor damages only itself.

use super::{
    BackdropShader, IndicatorShader,
    element::{AsGlowRenderer, CosmicElement, DamageElement},
    shadow::ShadowShader,
    wayland::{SurfaceRenderElement, push_render_elements_from_surface_tree},
};
use crate::{
    shell::{CosmicMappedRenderElement, WorkspaceRenderElement},
    utils::prelude::*,
    wayland::handlers::compositor::FRAME_TIME_FILTER,
};
use smithay::{
    backend::renderer::{
        element::{
            Element, Id, RenderElement,
            utils::{CropRenderElement, Relocate, RelocateRenderElement, RescaleRenderElement},
        },
        gles::{GlesRenderer, element::PixelShaderElement},
        utils::CommitCounter,
    },
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Physical, Point, Rectangle, Size},
};
use std::{
    borrow::Borrow,
    cell::RefCell,
    hash::{DefaultHasher, Hash, Hasher},
    time::{Duration, Instant},
};

const SIZE: (f64, f64) = (224.0, 76.0);
const ZOOM: f64 = 1.75;
/// What the finger covers around the point that it touches
const FINGER: f64 = 36.0;
/// Free space at the edges of the screen
const MARGIN: f64 = 8.0;
/// Below the line, if there is no room above the finger
const BELOW_LINE: f64 = 10.0;
/// The cursor stays this far inside the magnifier.
const CARET_MARGIN: f64 = 12.0;

const OPENING: Duration = Duration::from_millis(120);
pub const CLOSING: Duration = Duration::from_millis(90);

/// Where the magnifier is, seen from the finger
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Above,
    /// Lower as well, to not cover the rest of the line
    Left,
    Right,
}

/// Where the magnifier goes on a `screen` for a `finger` on a line that ends at `line_bottom`. It stays on the side where it
/// `was` as long as there is room.
fn place(
    screen: Size<f64, Logical>,
    finger: Point<f64, Logical>,
    line_bottom: f64,
    was: Option<Side>,
) -> (Rectangle<f64, Logical>, Side) {
    let size = Size::from(SIZE);
    let x = |x: f64| x.min(screen.w - MARGIN - size.w).max(MARGIN);
    let y = |y: f64| y.min(screen.h - MARGIN - size.h).max(MARGIN);
    let above = finger.y - FINGER - size.h;
    // It does not jump back and forth at the border.
    let needed = if was.is_some_and(|side| side != Side::Above) {
        MARGIN + 12.0
    } else {
        MARGIN
    };
    if above >= needed {
        let at = Point::from((x(finger.x - size.w / 2.0), above));
        return (Rectangle::new(at, size), Side::Above);
    }
    // The hand of most people comes from the lower right.
    let left = finger.x - FINGER - size.w;
    let right = finger.x + FINGER;
    let has_left = left >= MARGIN;
    let has_right = right + size.w <= screen.w - MARGIN;
    let side = match was {
        Some(Side::Right) if has_right => Side::Right,
        _ if has_left || !has_right => Side::Left,
        _ => Side::Right,
    };
    let at = if side == Side::Left { left } else { right };
    let at = Point::from((x(at), y(line_bottom.max(finger.y) + BELOW_LINE)));
    (Rectangle::new(at, size), side)
}

/// The point in the middle of the magnifier: the finger, but on the middle of the line, and not so far beside the text that the
/// cursor would be outside.
fn focus(finger: Point<f64, Logical>, line: (f64, f64), caret: Option<f64>) -> Point<f64, Logical> {
    let middle = (line.0 + line.1) / 2.0;
    let is_on_line = finger.y >= line.0 - 20.0 && finger.y <= line.1 + 20.0;
    match caret {
        Some(caret) => {
            let reach = SIZE.0 / ZOOM / 2.0 - CARET_MARGIN;
            let x = finger.x.clamp(caret - reach, caret + reach);
            Point::from((x, middle))
        }
        None => Point::from((finger.x, if is_on_line { middle } else { finger.y })),
    }
}

#[derive(Debug)]
pub struct LoupeView {
    output: Output,
    /// The main surface of the window, and where it starts
    root: (WlSurface, Point<f64, Logical>),
    border: Id,
    back: Id,
    damage: Id,
    /// Relative to the output, as is everything below
    lens: Rectangle<f64, Logical>,
    side: Option<Side>,
    focus: Point<f64, Logical>,
    since: Instant,
    closing: Option<Instant>,
}

impl LoupeView {
    pub fn new(output: &Output, root: (WlSurface, Point<f64, Logical>)) -> Self {
        LoupeView {
            output: output.clone(),
            root,
            border: Id::new(),
            back: Id::new(),
            damage: Id::new(),
            lens: Rectangle::default(),
            side: None,
            focus: Point::default(),
            since: Instant::now(),
            closing: None,
        }
    }

    /// The `finger` is on, or beside, the `line` with this top and bottom. `caret` is where the cursor is, once it follows.
    /// Returns `true` if this changes anything.
    pub fn follow(
        &mut self,
        finger: Point<f64, Logical>,
        line: (f64, f64),
        caret: Option<f64>,
    ) -> bool {
        let geometry = self.output.geometry().as_logical().to_f64();
        let finger = finger - geometry.loc;
        let line = (line.0 - geometry.loc.y, line.1 - geometry.loc.y);
        let (lens, side) = place(geometry.size, finger, line.1, self.side);
        let focus = focus(finger, line, caret.map(|x| x - geometry.loc.x));
        let changes = (self.lens, self.focus) != (lens, focus);
        (self.lens, self.side, self.focus) = (lens, Some(side), focus);
        changes
    }

    /// Returns the output if it was not closing yet.
    pub fn close(&mut self) -> Option<Output> {
        if self.closing.is_some() {
            return None;
        }
        self.closing = Some(Instant::now());
        Some(self.output.clone())
    }

    pub fn is_closed(&self) -> bool {
        self.closing.is_some()
    }

    pub fn is_animating(&self) -> bool {
        self.closing.is_some() || self.since.elapsed() < OPENING
    }

    /// From nothing to all of it
    fn presence(&self, now: Instant) -> f64 {
        let part = |since: Instant, time: Duration| {
            let part = now.saturating_duration_since(since).as_secs_f64() / time.as_secs_f64();
            part.min(1.0)
        };
        // Not nothing in the first frame: without any damage there would not be a second one.
        let shown = 1.0 - (1.0 - part(self.since, OPENING).max(0.1)).powi(3);
        let gone = self.closing.map_or(0.0, |since| part(since, CLOSING));
        shown * (1.0 - gone)
    }

    /// Front to back
    pub fn push_render_elements<R>(
        &self,
        renderer: &mut R,
        output: &Output,
        theme: &cosmic::Theme,
        now: Instant,
        push: &mut dyn FnMut(CosmicElement<R>),
    ) where
        R: AsGlowRenderer,
        R::TextureId: Send + Clone + 'static,
        CosmicMappedRenderElement<R>: RenderElement<R>,
        WorkspaceRenderElement<R>: RenderElement<R>,
    {
        let presence = self.presence(now);
        if *output != self.output || presence <= 0.0 || !self.root.0.is_alive() {
            return;
        }
        let scale = output.current_scale().fractional_scale();
        let screen = Rectangle::from_size(output.geometry().size.as_logical().to_f64());
        let screen: Rectangle<i32, Physical> = screen.to_physical_precise_round(scale);
        let alpha = presence as f32;
        let center = self.lens.loc + self.lens.size.to_point().downscale(2.0);
        let size = self.lens.size.upscale(0.7 + 0.3 * presence);
        let lens: Rectangle<i32, Logical> =
            Rectangle::new(center - size.to_point().downscale(2.0), size).to_i32_round();
        let radius = lens.size.h / 2;
        let theme = theme.cosmic();
        let background = theme.background(false);
        let rgb =
            |color: cosmic::cosmic_theme::palette::Srgba| [color.red, color.green, color.blue];

        let border = IndicatorShader::element(
            renderer,
            self.border.clone(),
            lens.as_local(),
            1,
            [radius as u8; 4],
            alpha * 0.35,
            scale,
            rgb(background.on),
        );
        let flat = |elem: PixelShaderElement| -> Option<CosmicElement<R>> {
            let elem = RescaleRenderElement::from_element(elem.into(), Point::default(), 1.0);
            CropRenderElement::from_element(elem, scale, screen).map(Into::into)
        };
        flat(border).into_iter().for_each(&mut *push);

        // Magnify around the focus, cut, and move the result to the magnifier.
        let from: Point<i32, Physical> = self.focus.to_physical_precise_round(scale);
        let lens_physical: Rectangle<i32, Physical> =
            lens.to_f64().to_physical_precise_round(scale);
        let way = lens_physical.loc + lens_physical.size.to_point().downscale(2) - from;
        let cut = Rectangle::new(lens_physical.loc - way, lens_physical.size);
        let seen = lens.size.to_f64().downscale(ZOOM);
        let seen = Rectangle::new(self.focus - seen.to_point().downscale(2.0), seen);
        let mut content = DefaultHasher::new();
        (from.x, from.y).hash(&mut content);
        let origin = self.root.1 - output.geometry().loc.as_logical().to_f64();
        push_render_elements_from_surface_tree(
            renderer,
            &self.root.0,
            origin.to_physical_precise_round(scale),
            seen,
            scale,
            alpha,
            true,
            [(f64::from(radius) / ZOOM).round() as u8; 4],
            None,
            0,
            FRAME_TIME_FILTER,
            &mut |elem: SurfaceRenderElement<R>| {
                elem.id().hash(&mut content);
                let commits = elem
                    .current_commit()
                    .distance(Some(CommitCounter::default()));
                commits.hash(&mut content);
                let elem = RescaleRenderElement::from_element(elem.into(), from, ZOOM);
                if let Some(elem) = CropRenderElement::from_element(elem, scale, cut) {
                    let elem = RelocateRenderElement::from_element(elem, way, Relocate::Relative);
                    push(CosmicElement::Workspace(elem));
                }
            },
            None,
        );
        // Magnified pixels are blended with their neighbours, which the damage of the surfaces does not cover.
        let commit = CommitCounter::from(content.finish() as usize);
        push(DamageElement::tracked(self.damage.clone(), lens, commit).into());

        // For windows that are transparent or end inside
        let back = BackdropShader::element(
            renderer,
            self.back.clone(),
            lens.as_local(),
            radius as f32,
            alpha,
            rgb(background.base),
        );
        let shadow = shadow(renderer, lens, alpha, scale, theme.is_dark);
        for elem in [back, shadow] {
            flat(elem).into_iter().for_each(&mut *push);
        }
    }
}

/// Size, opacity, scale and theme that the shadow was made for
type ShadowKey = (Size<i32, Logical>, f32, f64, bool);
/// The shadow, and where it starts seen from the magnifier
type ShadowCache = RefCell<Option<(ShadowKey, PixelShaderElement, Point<i32, Logical>)>>;

/// The shadow only moves with the magnifier.
fn shadow<R: AsGlowRenderer>(
    renderer: &R,
    lens: Rectangle<i32, Logical>,
    alpha: f32,
    scale: f64,
    is_dark: bool,
) -> PixelShaderElement {
    let user_data = Borrow::<GlesRenderer>::borrow(renderer.glow_renderer())
        .egl_context()
        .user_data();
    user_data.insert_if_missing(ShadowCache::default);
    let mut cache = user_data.get::<ShadowCache>().unwrap().borrow_mut();
    let key = (lens.size, alpha, scale, is_dark);
    let area = |elem: &PixelShaderElement| elem.geometry(1.0.into()).to_logical(1);
    if cache.as_ref().is_none_or(|(old, ..)| *old != key) {
        let radius = [(lens.size.h / 2) as u8; 4];
        let elem = ShadowShader::build(
            renderer,
            lens.as_local(),
            radius,
            alpha,
            scale,
            is_dark,
            14.0,
        );
        let offset = area(&elem).loc - lens.loc;
        *cache = Some((key, elem, offset));
    }
    let (_, elem, offset) = cache.as_mut().unwrap();
    let size = area(elem).size;
    elem.resize(Rectangle::new(lens.loc + *offset, size), None);
    elem.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LANDSCAPE: (f64, f64) = (1280.0, 800.0);
    const PORTRAIT: (f64, f64) = (800.0, 1280.0);

    #[test]
    fn it_is_on_the_screen_and_not_under_the_finger() {
        for screen in [LANDSCAPE, PORTRAIT].map(Size::<f64, Logical>::from) {
            for was in [None, Some(Side::Above), Some(Side::Left), Some(Side::Right)] {
                for x in (0..=screen.w as i32).step_by(10) {
                    for y in (0..=screen.h as i32).step_by(10) {
                        let finger = Point::from((f64::from(x), f64::from(y)));
                        let (lens, _) = place(screen, finger, finger.y + 12.0, was);
                        let end = lens.loc + lens.size.to_point();
                        assert!(lens.loc.x >= MARGIN && lens.loc.y >= MARGIN, "{finger:?}");
                        assert!(end.x <= screen.w - MARGIN && end.y <= screen.h - MARGIN);
                        assert!(!lens.contains(finger), "{finger:?} {lens:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn it_is_above_the_finger_if_there_is_room() {
        let (lens, side) = place(LANDSCAPE.into(), (600.0, 400.0).into(), 410.0, None);
        assert_eq!(side, Side::Above);
        assert_eq!(lens.loc, (488.0, 288.0).into());
    }

    #[test]
    fn near_the_top_it_leaves_the_line_free() {
        for x in [20.0, 300.0, 640.0, 1260.0] {
            let (lens, side) = place(LANDSCAPE.into(), (x, 62.0).into(), 74.0, None);
            assert_ne!(side, Side::Above);
            assert!(lens.loc.y >= 74.0);
        }
    }

    #[test]
    fn it_does_not_change_the_side_without_need() {
        let screen = Size::from(LANDSCAPE);
        let (_, side) = place(screen, (100.0, 62.0).into(), 74.0, None);
        assert_eq!(side, Side::Right);
        let (_, side) = place(screen, (600.0, 62.0).into(), 74.0, Some(side));
        assert_eq!(side, Side::Right);
        let (_, side) = place(screen, (1200.0, 62.0).into(), 74.0, Some(side));
        assert_eq!(side, Side::Left);
    }

    #[test]
    fn the_cursor_stays_in_the_magnifier() {
        let line = (100.0, 120.0);
        assert_eq!(
            focus((300.0, 104.0).into(), line, None),
            (300.0, 110.0).into()
        );
        assert_eq!(
            focus((300.0, 300.0).into(), line, None),
            (300.0, 300.0).into()
        );
        assert_eq!(
            focus((300.0, 130.0).into(), line, Some(298.0)),
            (300.0, 110.0).into()
        );
        // Far beyond the end of the text
        assert_eq!(
            focus((900.0, 110.0).into(), line, Some(300.0)),
            (352.0, 110.0).into()
        );
    }
}
