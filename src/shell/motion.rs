// SPDX-License-Identifier: GPL-3.0-only

//! Motion of windows and shell surfaces in tablet mode.
//!
//! Everything here moves finished textures; clients never redraw for it. A surface that is going
//! away is replaced by a [`Snapshot`], which keeps the textures of its last frame alive.

use crate::{
    backend::render::{
        animations::spring::{Spring, SpringParams},
        element::AsGlowRenderer,
        wayland::rounded_texture::RoundedTexture,
    },
    shell::{
        CosmicSurface,
        element::gesture::{BackArrow, EmptyText},
        home,
        recents::{self, Buttons, GAP, Recents, beside},
        splash::Splash,
        split_screen::{self, DividerMotion},
        tablet,
    },
    utils::{prelude::*, quirks::WORKSPACE_OVERVIEW_NAMESPACE},
    wayland::protocols::workspace::WorkspaceHandle,
};
use smithay::{
    backend::renderer::{
        ContextId, Renderer, Texture,
        element::{Id, Kind, texture::TextureRenderElement},
        gles::GlesTexture,
        multigpu::MultiTexture,
        utils::{RendererSurfaceStateUserData, SurfaceView, with_renderer_surface_state},
    },
    desktop::{LayerSurface, PopupKind, layer_map_for_output},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, Size, Transform},
    wayland::{
        compositor::{
            SurfaceData, TraversalAction, get_parent, get_role, with_states,
            with_surface_tree_downward,
        },
        shell::{
            wlr_layer::{LAYER_SURFACE_ROLE, Layer},
            xdg::{XDG_POPUP_ROLE, XDG_TOPLEVEL_ROLE},
        },
    },
};
use std::{
    cell::Cell,
    marker::PhantomData,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tracing::info;

/// Critically damped, so it never swings back. Visually there after 150 ms, at rest after 300 ms.
const STIFFNESS: f64 = 950.0;
const EPSILON: f64 = 0.0001;
/// How long clients get to do what they have been asked for.
pub const CLIENT_TIMEOUT: Duration = Duration::from_millis(1500);

thread_local! {
    static FRAME_TIME: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// While this exists, [`frame_now`] is the time at which the frame will be on screen.
#[derive(Debug)]
#[must_use]
pub struct FrameTime(PhantomData<*const ()>);

impl FrameTime {
    /// Drawing starts at uneven moments, but frames are shown at even ones. What moves is drawn
    /// where it belongs at `shown_at`, or it would judder although no frame is late.
    pub fn set(shown_at: Instant) -> FrameTime {
        FRAME_TIME.set(Some(shown_at));
        FrameTime(PhantomData)
    }
}

impl Drop for FrameTime {
    fn drop(&mut self) {
        FRAME_TIME.set(None);
    }
}

/// The time for everything that is drawn. What starts, ends or measures a motion takes the real
/// time.
pub fn frame_now() -> Instant {
    FRAME_TIME.get().unwrap_or_else(Instant::now)
}

/// Movement of a value to a target with a natural settle. Starting a new one from
/// [`value`](Self::value) and [`velocity`](Self::velocity) interrupts it without a jump.
#[derive(Debug, Clone, Copy)]
pub struct Glide {
    spring: Spring,
    start: Instant,
    duration: Duration,
}

impl Glide {
    /// `velocity` is in units of the value per second.
    pub fn new(from: f64, to: f64, velocity: f64, start: Instant) -> Self {
        let spring = Spring {
            from,
            to,
            initial_velocity: velocity,
            params: SpringParams::new(1.0, STIFFNESS, EPSILON),
        };
        Glide {
            spring,
            start,
            duration: spring.duration(),
        }
    }

    pub fn start(&self) -> &Instant {
        &self.start
    }

    /// For a longer way of `distance` steps, which takes more time.
    pub fn soft(from: f64, to: f64, velocity: f64, start: Instant, distance: f64) -> Self {
        let spring = Spring {
            from,
            to,
            initial_velocity: velocity,
            params: SpringParams::new(1.0, STIFFNESS / distance.clamp(1.0, 5.0), EPSILON),
        };
        Glide {
            spring,
            start,
            duration: spring.duration(),
        }
    }

    pub fn value(&self, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.start);
        if elapsed >= self.duration {
            self.spring.to
        } else {
            self.spring.value_at(elapsed)
        }
    }

    pub fn velocity(&self, now: Instant) -> f64 {
        const STEP: Duration = Duration::from_millis(1);
        (self.value(now + STEP) - self.value(now)) / STEP.as_secs_f64()
    }

    pub fn target(&self) -> f64 {
        self.spring.to
    }

    pub fn done(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= self.duration
    }
}

/// How a surface comes and goes. `openness` runs from 0 (away) to 1 (in place).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    FromTop,
    FromBottom,
    /// Fade while growing into place
    Grow,
    /// Fade while shrinking into place, as if the window on screen turned into it
    Shrink,
    /// The same as `Grow`, but less, for what appears above everything else
    Pop,
    /// Fade while coming down a little
    Banner,
    /// Fade while coming up a little. The dock of the desktop mode.
    Rise,
    /// A menu. It comes a little way out of what it belongs to, from above or from below.
    Menu { below: bool },
    /// The lock screen opens towards the user.
    Unlock,
}

/// The curve of [`Glide`] for motion with a fixed duration: it starts at once and settles, like
/// everything that follows a finger.
pub struct Settle;

impl keyframe::EasingFunction for Settle {
    fn y(&self, x: f64) -> f64 {
        const RATE: f64 = 7.0;
        let settled = |t: f64| 1.0 - (1.0 + t) * (-t).exp();
        settled(RATE * x) / settled(RATE)
    }
}

/// How far a banner and the dock move
const SHORT_WAY: f64 = 28.0;
/// How far a menu moves
const MENU_WAY: f64 = 10.0;

/// The shell surfaces that move, by layer shell namespace.
const LAYER_STYLES: &[(&str, Style)] = &[
    ("tablet-shade", Style::FromTop),
    ("cosmic-osk", Style::FromBottom),
    ("app-library", Style::Grow),
    (WORKSPACE_OVERVIEW_NAMESPACE, Style::Shrink),
    ("launcher", Style::Pop),
    ("dialog", Style::Pop),
    ("osd", Style::Pop),
    ("notifications", Style::Banner),
    ("Dock", Style::Rise),
];

/// Those that belong to the gestures of the tablet mode. In desktop mode they are left alone.
fn is_animated(style: Style) -> bool {
    match style {
        Style::Shrink => tablet::motion(),
        _ => tablet::effects(),
    }
}

pub fn layer_style(namespace: &str) -> Option<Style> {
    LAYER_STYLES
        .iter()
        .find(|(name, _)| *name == namespace)
        .map(|(_, style)| *style)
}

/// Where to draw something that is moving. Scaling is around `center`, before `offset` is added.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub offset: Point<f64, Logical>,
    pub center: Point<f64, Logical>,
    pub scale: f64,
    pub alpha: f32,
}

impl Placement {
    pub const REST: Placement = Placement {
        offset: Point::new(0.0, 0.0),
        center: Point::new(0.0, 0.0),
        scale: 1.0,
        alpha: 1.0,
    };

    /// On the way to `other`, which is reached with a `progress` of 1. Both have the same center.
    pub fn towards(&self, other: &Placement, progress: f64) -> Placement {
        let mix = |from: f64, to: f64| from + (to - from) * progress;
        Placement {
            offset: Point::new(
                mix(self.offset.x, other.offset.x),
                mix(self.offset.y, other.offset.y),
            ),
            center: other.center,
            scale: mix(self.scale, other.scale).max(0.01),
            alpha: mix(self.alpha as f64, other.alpha as f64).clamp(0.0, 1.0) as f32,
        }
    }

    /// Point that stays in place if everything is scaled around it by `scale * zoom`. It combines
    /// this scaling with a zoom of the whole output around `focal_point` into one operation.
    pub fn origin(&self, focal_point: Point<f64, Logical>, zoom: f64) -> Point<f64, Logical> {
        let total = self.scale * zoom;
        if (total - 1.0).abs() < 1e-9 {
            return focal_point;
        }
        let origin = |focal: f64, center: f64| {
            (focal * (1.0 - zoom) + zoom * center * (1.0 - self.scale)) / (1.0 - total)
        };
        Point::new(
            origin(focal_point.x, self.center.x),
            origin(focal_point.y, self.center.y),
        )
    }
}

impl Style {
    pub fn placement(self, geometry: Rectangle<i32, Logical>, openness: f64) -> Placement {
        let geometry = geometry.to_f64();
        let mut placement = Placement {
            center: geometry.loc + geometry.size.downscale(2.0).to_point(),
            ..Placement::REST
        };
        let away = 1.0 - openness;
        match self {
            // A surface must not leave its edge, not even for a moment.
            Style::FromTop => placement.offset.y = -geometry.size.h * away.max(0.0),
            Style::FromBottom => placement.offset.y = geometry.size.h * away.max(0.0),
            Style::Grow => placement.scale = 1.0 - 0.08 * away,
            Style::Shrink => placement.scale = 1.0 + 0.08 * away,
            Style::Pop => placement.scale = 1.0 - 0.05 * away,
            Style::Unlock => placement.scale = 1.0 + 0.06 * away,
            Style::Banner => placement.offset.y = -SHORT_WAY * away.max(0.0),
            Style::Rise => placement.offset.y = SHORT_WAY * away.max(0.0),
            Style::Menu { below: true } => placement.offset.y = -MENU_WAY * away.max(0.0),
            Style::Menu { below: false } => placement.offset.y = MENU_WAY * away.max(0.0),
        }
        placement.alpha = match self {
            Style::Grow
            | Style::Shrink
            | Style::Pop
            | Style::Banner
            | Style::Rise
            | Style::Menu { .. }
            | Style::Unlock => openness.clamp(0.0, 1.0),
            // The shade dims the whole screen, so it must not start at full strength.
            Style::FromTop => (openness * 2.0).clamp(0.0, 1.0),
            Style::FromBottom => 1.0,
        } as f32;
        placement
    }

    /// The same for a surface on an output of this size. One that dims the whole output must not
    /// show its edges.
    fn placement_on(
        self,
        output: Size<i32, Logical>,
        geometry: Rectangle<i32, Logical>,
        openness: f64,
    ) -> Placement {
        let mut placement = self.placement(geometry, openness);
        let fills = geometry.size.w >= output.w && geometry.size.h >= output.h;
        if self == Style::Pop && fills {
            placement.scale = 1.0;
        }
        placement
    }
}

/// A menu that is open. It is kept with its surface, because that is all there is where menus are
/// drawn.
#[derive(Debug, Clone)]
struct Popup {
    output: Output,
    style: Style,
    glide: Glide,
    /// Where its surface was drawn last on the output
    location: Option<Point<f64, Logical>>,
}

type PopupState = Mutex<Option<Popup>>;

/// Where a menu is while it opens: how far it is off its place, and its alpha. `location` is where
/// its surface belongs, relative to the output.
pub fn popup_placement(surface: &WlSurface, location: Point<f64, Logical>) -> (f64, f32) {
    with_states(surface, |states| {
        let Some(state) = states.data_map.get::<PopupState>() else {
            return (0.0, 1.0);
        };
        let mut state = state.lock().unwrap();
        let Some(popup) = state.as_mut() else {
            return (0.0, 1.0);
        };
        popup.location = Some(location);
        let openness = popup.glide.value(frame_now());
        let placement = popup.style.placement(Rectangle::default(), openness);
        (placement.offset.y, placement.alpha)
    })
}

/// Whether a popup is below what it belongs to, both relative to its parent.
fn is_below(popup: Rectangle<i32, Logical>, anchor: Rectangle<i32, Logical>) -> bool {
    2 * popup.loc.y + popup.size.h >= 2 * anchor.loc.y + anchor.size.h
}

/// Renderers that have drawn something, needed to find the textures of a surface.
static RENDERERS: Mutex<Vec<ContextId<GlesTexture>>> = Mutex::new(Vec::new());

pub fn register_renderer<R: AsGlowRenderer>(renderer: &R) {
    let id = renderer.glow_renderer().context_id();
    let mut renderers = RENDERERS.lock().unwrap();
    if !renderers.contains(&id) {
        renderers.push(id);
    }
}

/// The last frame of a surface and its subsurfaces, front to back. It only holds on to the
/// textures the renderers have imported anyway, nothing is copied.
#[derive(Debug, Clone)]
pub struct Snapshot(Vec<SnapshotSurface>);

#[derive(Debug, Clone)]
struct SnapshotSurface {
    id: Id,
    textures: Vec<(ContextId<GlesTexture>, GlesTexture)>,
    location: Point<f64, Logical>,
    view: SurfaceView,
    buffer_scale: i32,
    buffer_transform: Transform,
}

/// The last frame that has been on screen, for surfaces that go away with a frame not drawn yet or
/// whose textures are gone before their role is.
#[derive(Default)]
struct LastFrame(Mutex<Option<Snapshot>>);

impl Snapshot {
    /// The last frame of a window that is covered or on another workspace, which may have newer
    /// content that has not been drawn.
    pub fn of_hidden(surface: &WlSurface) -> Option<Snapshot> {
        Snapshot::new(surface).or_else(|| {
            with_states(surface, |states| {
                let last = states.data_map.get::<LastFrame>()?;
                last.0.lock().unwrap().clone()
            })
        })
    }

    /// Whether [`of_hidden`](Self::of_hidden) shows `surface` with a size it does not have any more,
    /// because no renderer has seen its new content.
    pub fn is_outdated(surface: &WlSurface) -> bool {
        let other_size = with_states(surface, |states| {
            let data = states.data_map.get::<RendererSurfaceStateUserData>()?;
            let size = data.lock().unwrap().view()?.dst;
            let last = states.data_map.get::<LastFrame>()?.0.lock().unwrap();
            // The root is the last one.
            Some(last.as_ref()?.0.last()?.view.dst != size)
        });
        other_size == Some(true) && Snapshot::new(surface).is_none()
    }

    /// `None` if a part of the surface has not been drawn yet.
    pub fn new(surface: &WlSurface) -> Option<Snapshot> {
        let renderers = RENDERERS.lock().unwrap().clone();
        let mut surfaces = Vec::new();
        let complete = Cell::new(true);
        let view = |states: &SurfaceData| {
            let data = states.data_map.get::<RendererSurfaceStateUserData>()?;
            data.lock().unwrap().view()
        };
        with_surface_tree_downward(
            surface,
            Point::<f64, Logical>::default(),
            |_, states, location| match view(states) {
                Some(view) => TraversalAction::DoChildren(*location + view.offset.to_f64()),
                None => TraversalAction::SkipChildren,
            },
            |_, states, location| {
                let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else {
                    return;
                };
                let data = data.lock().unwrap();
                let Some(view) = data.view() else { return };
                let textures = renderers
                    .iter()
                    .filter_map(|id| {
                        let texture =
                            data.texture::<GlesTexture>(id.clone())
                                .cloned()
                                .or_else(|| {
                                    data.texture::<MultiTexture>(id.clone().map()).and_then(
                                        |texture| {
                                            crate::backend::render::GlMultiRenderer::tex_to_gl(
                                                id, texture,
                                            )
                                        },
                                    )
                                })?;
                        Some((id.clone(), texture))
                    })
                    .collect::<Vec<_>>();
                if textures.is_empty() {
                    complete.set(false);
                } else {
                    surfaces.push(SnapshotSurface {
                        id: Id::new(),
                        textures,
                        location: *location + view.offset.to_f64(),
                        view,
                        buffer_scale: data.buffer_scale(),
                        buffer_transform: data.buffer_transform(),
                    });
                }
            },
            // One that is missing is enough. This is asked before every commit of every subsurface.
            |_, _, _| complete.get(),
        );
        (complete.get() && !surfaces.is_empty()).then_some(Snapshot(surfaces))
    }

    /// Take the snapshot of a surface that is going away.
    fn take(surface: &WlSurface) -> Option<Snapshot> {
        Snapshot::new(surface).or_else(|| {
            with_states(surface, |states| {
                let last = states.data_map.get::<LastFrame>()?;
                last.0.lock().unwrap().take()
            })
        })
    }

    /// A surface that slides in from the top leaves the area below it uncovered. If it dims the
    /// whole output, that would show as an edge, so its last row is stretched to the bottom.
    pub fn fill_below<R: AsGlowRenderer>(
        &self,
        renderer: &R,
        output_size: Size<i32, Logical>,
        placement: &Placement,
        scale: f64,
    ) -> Option<TextureRenderElement<GlesTexture>> {
        let context = renderer.glow_renderer().context_id();
        // The root is the last one, its subsurfaces are above it.
        let root = self.0.last()?;
        let (_, texture) = root.textures.iter().find(|(id, _)| *id == context)?;
        let offset: Point<i32, Physical> = placement.offset.to_physical_precise_round(scale);
        if offset.y >= 0 || root.view.dst.h < output_size.h {
            return None;
        }
        let bottom = offset.y as f64 + root.view.dst.h as f64 * scale;
        let mut src = root.view.src;
        src.loc.y += src.size.h - 1.0;
        src.size.h = 1.0;
        Some(TextureRenderElement::from_static_texture(
            Id::new(),
            context,
            Point::new(0.0, bottom),
            texture.clone(),
            root.buffer_scale,
            root.buffer_transform,
            Some(placement.alpha),
            Some(src),
            Some(Size::new(
                root.view.dst.w,
                (-offset.y as f64 / scale).ceil() as i32,
            )),
            None,
            Kind::Unspecified,
        ))
    }

    /// The same with round corners, for a window with this `geometry` on the output.
    pub fn rounded_elements<R: AsGlowRenderer>(
        &self,
        renderer: &R,
        location: Point<f64, Logical>,
        scale: f64,
        alpha: f32,
        geometry: Rectangle<f64, Logical>,
        radius: f64,
    ) -> Vec<RoundedTexture> {
        let context = renderer.glow_renderer().context_id();
        // The same order and the same ones as the elements
        self.0
            .iter()
            .filter_map(|surface| {
                let (_, texture) = surface.textures.iter().find(|(id, _)| *id == context)?;
                let place = Rectangle::new(location + surface.location, surface.view.dst.to_f64());
                let size = texture
                    .size()
                    .to_logical(surface.buffer_scale, surface.buffer_transform);
                Some((
                    place,
                    size.to_f64(),
                    surface.view.src,
                    surface.buffer_transform,
                ))
            })
            .zip(self.elements(renderer, location, scale, alpha))
            .map(|((place, size, src, transform), elem)| {
                RoundedTexture::new(
                    renderer, elem, place, src, size, transform, geometry, radius,
                )
            })
            .collect()
    }

    /// Elements for a surface at `location`, front to back.
    pub fn elements<R: AsGlowRenderer>(
        &self,
        renderer: &R,
        location: Point<f64, Logical>,
        scale: f64,
        alpha: f32,
    ) -> Vec<TextureRenderElement<GlesTexture>> {
        let context = renderer.glow_renderer().context_id();
        self.0
            .iter()
            .filter_map(|surface| {
                let (_, texture) = surface.textures.iter().find(|(id, _)| *id == context)?;
                let location: Point<f64, Physical> =
                    (location + surface.location).to_physical(scale);
                Some(TextureRenderElement::from_static_texture(
                    surface.id.clone(),
                    context.clone(),
                    location,
                    texture.clone(),
                    surface.buffer_scale,
                    surface.buffer_transform,
                    Some(alpha),
                    Some(surface.view.src),
                    Some(surface.view.dst),
                    None,
                    Kind::Unspecified,
                ))
            })
            .collect()
    }
}

/// Remember what a window or shell surface looks like. Must be called before a commit is processed
/// and before a surface is destroyed, because both drop the textures.
pub fn keep_last_frame(surface: &WlSurface) {
    if !tablet::effects() {
        return;
    }
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    if !matches!(
        get_role(&root),
        Some(XDG_TOPLEVEL_ROLE | LAYER_SURFACE_ROLE | XDG_POPUP_ROLE)
    ) {
        return;
    }
    if let Some(snapshot) = Snapshot::new(&root) {
        with_states(&root, |states| {
            let last = states.data_map.get_or_insert_threadsafe(LastFrame::default);
            *last.0.lock().unwrap() = Some(snapshot);
        });
    }
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// Mapped, but nothing to show yet
    Waiting,
    /// Follows a finger, see [`Motion::pull`]. The glide from 0 to 1 lets it catch up, because the
    /// finger has already moved on when the client shows up.
    Following(Glide),
    Moving(Glide),
}

/// The application on screen, moved by a finger that came from the bottom edge.
#[derive(Debug)]
struct AppMotion {
    output: Output,
    phase: AppPhase,
    /// How far it is beside its place. After the finger is gone the glide leads back from there.
    aside: (f64, Option<Glide>),
    /// The same for how far it is below its place, if it is moved by a pinch
    below: (f64, Option<Glide>),
    /// Where it was when the finger took it out of another motion, and how far it has caught up
    caught: Option<(Placement, Glide)>,
    /// Its last frame, which is drawn in place of its windows
    main: Option<Page>,
    /// The applications beside it
    beside: Vec<Page>,
    /// They show up when the finger pauses, to tell that letting go opens the overview: 1 when
    /// they are there
    attached: Glide,
    /// How far the home screen had come to the front when the application was let go
    depth: f64,
    /// It does not fill the screen, so the home screen stays in view.
    floats: bool,
}

/// All values are the distance from the bottom edge, as a part of the output height.
#[derive(Debug, Clone, Copy)]
enum AppPhase {
    Following(f64),
    /// Waits, out of the way, until the application library or the overview covers it
    Leaving(Glide),
    Returning(Glide),
    /// Gives way to the home screen, from where the finger has left it. The last two are the
    /// offset, which goes on at the speed of the finger.
    GoingHome(Placement, Glide, Glide, Glide, Gone),
    /// Comes back from the home screen, from the place that was touched
    ///
    /// With a card below it, it fades in by itself.
    Coming(Placement, Glide, Option<Glide>),
}

/// What becomes of the application on the home screen
#[derive(Debug, Clone, Copy, PartialEq)]
enum Gone {
    /// It fades away in the middle.
    Away,
    /// It turns into its icon and has this scale then.
    Icon(f64),
}

/// What is left of the application when it is gone from the home screen without an icon there
const HOME_SCALE: f64 = 0.3;

/// How visible an application is that has made `progress` of the way into its icon. It stays solid
/// until it is small.
fn icon_alpha(progress: f64) -> f64 {
    let fade = ((progress - 0.6) / 0.35).clamp(0.0, 1.0);
    1.0 - fade * fade * (3.0 - 2.0 * fade)
}
/// The size at which an application starts to grow, and how visible it is
const COMING_SCALE: f64 = 0.18;

impl AppMotion {
    fn new(output: &Output, phase: AppPhase) -> Self {
        AppMotion {
            output: output.clone(),
            phase,
            aside: (0.0, None),
            below: (0.0, None),
            caught: None,
            main: None,
            beside: Vec::new(),
            attached: Glide::new(0.0, 0.0, 0.0, Instant::now()),
            depth: 0.0,
            floats: false,
        }
    }

    /// How far the home screen has come to the front: 1 when it is there. It comes with the finger
    /// and goes on from there.
    fn home_depth(&self, now: Instant) -> f64 {
        match self.phase {
            AppPhase::Following(_) | AppPhase::Leaving(_) | AppPhase::Returning(_) => {
                (self.value(now) / 0.45).clamp(0.0, 1.0)
            }
            AppPhase::GoingHome(_, glide, ..) => {
                self.depth + (1.0 - self.depth) * glide.value(now).clamp(0.0, 1.0)
            }
            AppPhase::Coming(_, glide, _) => 1.0 - glide.value(now).clamp(0.0, 1.0),
        }
    }

    fn value(&self, now: Instant) -> f64 {
        match self.phase {
            AppPhase::Following(value) => value,
            AppPhase::Leaving(glide) | AppPhase::Returning(glide) => glide.value(now),
            AppPhase::GoingHome(..) => 0.45,
            AppPhase::Coming(..) => 0.0,
        }
    }

    fn placement(&self, now: Instant) -> Placement {
        let size = self.output.geometry().size.as_logical();
        let mut placement = app_placement(size, self.value(now));
        match self.phase {
            AppPhase::GoingHome(from, glide, x, y, gone) => {
                let progress = glide.value(now);
                let away = Placement {
                    scale: match gone {
                        Gone::Away => HOME_SCALE,
                        Gone::Icon(scale) => scale,
                    },
                    alpha: 0.0,
                    ..placement
                };
                let mut there = Placement {
                    offset: Point::new(x.value(now), y.value(now)),
                    ..from.towards(&away, progress)
                };
                if let Gone::Icon(_) = gone {
                    there.alpha = from.alpha * icon_alpha(progress) as f32;
                }
                return there;
            }
            AppPhase::Coming(from, glide, fade) => {
                let progress = glide.value(now);
                let alpha = match fade {
                    Some(fade) => fade.value(now),
                    // It is there before it is large.
                    None => progress * 3.0,
                };
                return Placement {
                    alpha: alpha.clamp(0.0, 1.0) as f32,
                    ..from.towards(&placement, progress)
                };
            }
            _ => {}
        }
        placement.scale *= 1.0 - PAUSE_SHRINK * self.attached.value(now);
        let (aside, back) = self.aside;
        placement.offset.x += back.map_or(aside, |glide| glide.value(now));
        let (below, back) = self.below;
        placement.offset.y += back.map_or(below, |glide| glide.value(now));
        match &self.caught {
            Some((from, glide)) if !glide.done(now) => from.towards(&placement, glide.value(now)),
            _ => placement,
        }
    }

    /// Whether it moves without the finger.
    fn glides(&self, now: Instant) -> bool {
        let phase = match self.phase {
            AppPhase::Following(_) => false,
            AppPhase::Leaving(glide) | AppPhase::Returning(glide) => !glide.done(now),
            AppPhase::Coming(_, glide, fade) => {
                !glide.done(now) || fade.is_some_and(|fade| !fade.done(now))
            }
            AppPhase::GoingHome(_, glide, x, y, _) => !(glide.done(now) && x.done(now) && y.done(now)),
        };
        let runs = |glide: Option<Glide>| glide.is_some_and(|glide| !glide.done(now));
        phase
            || !self.attached.done(now)
            || runs(self.aside.1)
            || runs(self.below.1)
            || runs(self.caught.map(|(_, glide)| glide))
    }
}

/// How visible the home screen is behind an application that has just started to move
const HOME_BACK: f64 = 0.35;

/// How much smaller the application gets when the finger pauses
const PAUSE_SHRINK: f64 = 0.05;

/// Where an application is drawn while the finger is at `distance` (part of the output height)
/// from the bottom edge: it gets smaller, and its lower edge stays with the finger.
fn app_placement(output_size: Size<i32, Logical>, distance: f64) -> Placement {
    let (w, h) = (output_size.w as f64, output_size.h as f64);
    let distance = distance.clamp(0.0, 0.9);
    let scale = 1.0 - 1.1 * distance.min(0.5) - 0.35 * (distance - 0.5).max(0.0);
    let centered = (1.0 - scale) / 2.0;
    let top = 1.0 - scale - distance;
    Placement {
        offset: Point::new(0.0, h * (top - centered)),
        center: Point::new(w / 2.0, h / 2.0),
        scale,
        alpha: 1.0,
    }
}

/// The distance at which [`app_placement`] has this scale
fn distance_for(scale: f64) -> f64 {
    let distance = (1.0 - scale) / 1.1;
    if distance > 0.5 {
        (0.5 + (0.45 - scale) / 0.35).min(0.9)
    } else {
        distance.max(0.0)
    }
}

/// The arrow at the edge while the user swipes to go back
#[derive(Debug)]
struct BackMotion {
    output: Output,
    from_right: bool,
    /// Relative to the output
    y: f64,
    /// Distance of its center from the edge while a finger pulls it
    inset: f64,
    leaving: Option<Glide>,
    /// Whether letting go goes back: 1 when it does
    armed: Glide,
    arrow: BackArrow,
}

/// The center of the arrow is as far outside when nothing of it is visible.
const ARROW_HIDDEN: f64 = -30.0;
/// The arrow stops following the finger slowly after this distance from the edge.
const ARROW_INSET: f64 = 34.0;

/// Where the center of the arrow is if the finger has made `progress` of the way to go back.
fn arrow_inset(progress: f64) -> f64 {
    let progress = progress.max(0.0);
    let beyond = (progress - 1.0).max(0.0);
    ARROW_HIDDEN
        + (ARROW_INSET - ARROW_HIDDEN) * progress.min(1.0)
        + 24.0 * (1.0 - (-0.5 * beyond).exp())
}

/// The applications beside the one on screen, while the user goes from one to the other.
#[derive(Debug)]
struct Slide {
    output: Output,
    pages: Vec<Page>,
    phase: SlidePhase,
    /// Where the application was when it was taken out of another motion, and how far it has
    /// caught up
    caught: Option<(Placement, Glide)>,
}

/// The value is how far the application on screen is to the right of its place, in pages.
#[derive(Debug, Clone, Copy)]
enum SlidePhase {
    Following(f64),
    Settling(Glide),
}

/// The last frame of an application
#[derive(Debug)]
pub struct Page {
    /// -1 for the older one on the left, 1 for the newer one on the right, 0 for the one on screen
    pub side: i32,
    /// One window, or two that share the output
    pub pictures: Vec<Picture>,
    /// Of all of it, relative to the output
    pub geometry: Rectangle<f64, Logical>,
    /// The dialogs above it with their locations and the index of the picture they belong to, front
    /// to back
    pub dialogs: Vec<(Snapshot, Point<f64, Logical>, usize)>,
    /// Whether it fills the area above the gesture bar
    pub fills_zone: bool,
    /// Of what is behind two windows, and of the handle between them
    pub ids: [Id; 2],
}

/// The last frame of a window. The rest of its place is filled.
#[derive(Debug)]
pub struct Picture {
    pub snapshot: Option<Snapshot>,
    /// Of the surface, relative to the output
    pub location: Point<f64, Logical>,
    /// What of the output it has
    pub geometry: Rectangle<f64, Logical>,
    /// Of what fills it
    pub id: Id,
}

impl Page {
    /// The space between two windows that share the output
    pub fn divider(&self) -> Option<Rectangle<f64, Logical>> {
        match self.pictures.as_slice() {
            [a, b] => Some(split_screen::between(a.geometry, b.geometry)),
            _ => None,
        }
    }

    /// Take the second one of two windows out. Both keep their places.
    pub fn take_second(&mut self) -> Option<Page> {
        if self.pictures.len() < 2 {
            return None;
        }
        let picture = self.pictures.pop()?;
        let is_second = |dialog: &mut (_, _, usize)| std::mem::take(&mut dialog.2) == 1;
        let dialogs = self.dialogs.extract_if(.., is_second).collect();
        self.geometry = self.pictures[0].geometry;
        self.fills_zone = false;
        Some(Page {
            side: self.side,
            geometry: picture.geometry,
            pictures: vec![picture],
            dialogs,
            fills_zone: false,
            ids: [Id::new(), Id::new()],
        })
    }

    /// The opposite, where both together have this `geometry`
    pub fn join(&mut self, second: Page, geometry: Rectangle<f64, Logical>) {
        let dialogs = second.dialogs.into_iter();
        self.dialogs
            .extend(dialogs.map(|(snapshot, location, _)| (snapshot, location, 1)));
        self.pictures.extend(second.pictures);
        self.geometry = geometry;
        self.fills_zone = true;
    }
}

/// How to draw a [`Page`]
#[derive(Debug, Clone, Copy)]
pub struct Look {
    pub placement: Placement,
    /// Radius of its corners on screen
    pub radius: f64,
    /// Alpha of the strip below it that belongs to the gesture bar
    pub strip: f32,
    /// Show the window with this geometry instead of its own, cut and not resized.
    pub crop: Option<Rectangle<f64, Logical>>,
    /// How far the dialogs are beside their places then
    pub aside: Point<f64, Logical>,
    /// How far each of two windows is below its place on the page
    pub lifts: [f64; 2],
}

impl Look {
    /// In a row of applications of full size
    pub fn flat(placement: Placement) -> Look {
        Look {
            placement,
            radius: 0.0,
            strip: placement.alpha,
            crop: None,
            aside: Point::default(),
            lifts: [0.0; 2],
        }
    }

    /// It turns into a card while it gets smaller.
    pub fn card(placement: Placement) -> Look {
        let card = ((1.0 - placement.scale) / 0.15).clamp(0.0, 1.0);
        Look {
            placement,
            radius: recents::RADIUS * card,
            strip: placement.alpha * (1.0 - card) as f32,
            crop: None,
            aside: Point::default(),
            lifts: [0.0; 2],
        }
    }
}

impl Slide {
    fn value(&self, now: Instant) -> f64 {
        match self.phase {
            SlidePhase::Following(value) => value,
            SlidePhase::Settling(glide) => glide.value(now),
        }
    }

    /// Where the application on screen is
    fn placement(&self, now: Instant) -> Placement {
        let size = self.output.geometry().size.as_logical();
        let placement = page_placement(size, self.value(now));
        match &self.caught {
            Some((from, glide)) if !glide.done(now) => from.towards(&placement, glide.value(now)),
            _ => placement,
        }
    }

    fn glides(&self, now: Instant) -> bool {
        self.caught.is_some_and(|(_, glide)| !glide.done(now))
            || matches!(self.phase, SlidePhase::Settling(glide) if !glide.done(now))
    }
}

/// They get smaller by this much on the way, so that they can be told apart.
const PAGE_SHRINK: f64 = 0.06;

/// Where an application is drawn that is `offset` pages to the right of its place.
fn page_placement(output_size: Size<i32, Logical>, offset: f64) -> Placement {
    let (w, h) = (output_size.w as f64, output_size.h as f64);
    // From the nearest place where one of them fills the screen
    let away = (offset.abs().min((1.0 - offset.abs()).abs()) / 0.2).min(1.0);
    let scale = 1.0 - PAGE_SHRINK * away * away * (3.0 - 2.0 * away);
    Placement {
        offset: Point::new(offset * (w + GAP) * scale, 0.0),
        center: Point::new(w / 2.0, h / 2.0),
        scale,
        alpha: 1.0,
    }
}

/// How far a sheet from the top reaches down, as a part of the output height. Its client knows
/// better, but has no way to tell. If the guess is wrong, the sheet runs ahead of or behind the
/// finger by the difference.
const SHEET_HEIGHT: f64 = 0.5;

fn pulled_openness(distance: f64) -> f64 {
    (1.0 - SHEET_HEIGHT + distance).clamp(0.0, 1.0)
}

#[derive(Debug)]
struct LayerMotion {
    layer: LayerSurface,
    output: Output,
    style: Style,
    phase: Phase,
}

/// Which part of the scene a closing surface belongs to
#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    Layer(Layer),
    Workspace(WorkspaceHandle),
}

#[derive(Debug)]
pub struct Closing {
    snapshot: Snapshot,
    /// To continue from here if the same surface opens again
    namespace: Option<String>,
    output: Output,
    place: Place,
    /// Location of the surface tree, relative to the output
    location: Point<f64, Logical>,
    /// Visible geometry, relative to the output
    geometry: Rectangle<i32, Logical>,
    style: Style,
    glide: Glide,
    /// Follows a finger, see [`Motion::hold_closing_sheet`]
    held: bool,
}

#[derive(Debug, Clone, Copy)]
struct Stats {
    start: Instant,
    last: Instant,
    frames: u32,
    longest: Duration,
}

/// Everything that is currently moving. Empty most of the time.
#[derive(Debug, Default)]
pub struct Motion {
    layers: Vec<LayerMotion>,
    closing: Vec<Closing>,
    /// A finger moves the sheet from the top of this output: how far in place it is
    pull: Option<(Output, f64)>,
    app: Option<AppMotion>,
    slide: Option<Slide>,
    recents: Option<Recents>,
    back: Option<BackMotion>,
    /// The menu that was opened last, see [`Popup`]
    menus: Option<Glide>,
    /// An application that starts from the home screen
    splash: Option<Splash>,
    splashes: u32,
    /// Between two applications that share the output
    pub divider: Option<DividerMotion>,
    /// One more frame is needed to show the final state
    dirty: AtomicBool,
    stats: Mutex<Option<Stats>>,
}

impl Motion {
    pub fn clear(&mut self) {
        self.layers.clear();
        self.closing.clear();
        self.pull = None;
        self.app = None;
        self.slide = None;
        self.recents = None;
        self.back = None;
        self.menus = None;
        self.splash = None;
        self.divider = None;
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Whether another frame is needed.
    pub fn is_animating(&self) -> bool {
        let now = Instant::now();
        self.dirty.swap(false, Ordering::SeqCst)
            || self.closing.iter().any(|closing| !closing.held)
            || self.layers.iter().any(|motion| match motion.phase {
                Phase::Waiting => false,
                Phase::Following(glide) | Phase::Moving(glide) => !glide.done(now),
            })
            || self.menus.is_some_and(|glide| !glide.done(now))
            || self.splash.as_ref().is_some_and(|splash| splash.glides(now))
            || self.app.as_ref().is_some_and(|app| app.glides(now))
            || self.back.as_ref().is_some_and(|back| {
                !back.armed.done(now) || back.leaving.is_some_and(|glide| !glide.done(now))
            })
            || self.slide.as_ref().is_some_and(|slide| slide.glides(now))
            || self
                .divider
                .as_ref()
                .is_some_and(|divider| !divider.is_held())
            || self
                .recents
                .as_ref()
                .is_some_and(|recents| recents.glides(now))
    }

    /// Forget what has arrived. Returns `true` if a surface with an exclusive zone has arrived and
    /// the windows can now be resized below it.
    pub fn update(&mut self, now: Instant) -> bool {
        let count = self.layers.len() + self.closing.len();
        let mut zone_changed = false;
        self.layers.retain_mut(|motion| {
            if let Phase::Moving(glide) = motion.phase
                && glide.target() == 0.0
                && glide.done(now)
                && now.duration_since(glide.start) > CLIENT_TIMEOUT
            {
                // The client was asked to close this, but did not. It must not stay there unseen.
                motion.phase = Phase::Moving(Glide::new(0.0, 1.0, 0.0, now));
            }
            let keep = motion.layer.alive()
                && !matches!(motion.phase, Phase::Moving(glide)
                    if glide.done(now) && glide.target() != 0.0);
            zone_changed |= !keep && motion.style == Style::FromBottom;
            keep
        });
        self.closing.retain(|closing| {
            // One that was let go to come back waits in place for its client.
            let waits = closing.glide.target() != 0.0
                && now.saturating_duration_since(closing.glide.start) < CLIENT_TIMEOUT;
            closing.held || waits || !closing.glide.done(now)
        });
        let mut arrived = self.layers.len() + self.closing.len() != count;
        if let Some(app) = &self.app {
            let done = match app.phase {
                AppPhase::Following(_) => false,
                AppPhase::Leaving(_) => self.is_covered(&app.output),
                AppPhase::Returning(_) | AppPhase::GoingHome(..) | AppPhase::Coming(..) => {
                    !app.glides(now)
                }
            };
            if done {
                self.app = None;
                arrived = true;
            }
        }
        if self.slide.as_ref().is_some_and(|slide| {
            matches!(slide.phase, SlidePhase::Settling(_)) && !slide.glides(now)
        }) {
            self.slide = None;
            arrived = true;
        }
        if (self.recents.as_ref()).is_some_and(|recents| recents.is_over(now)) {
            self.recents = None;
            arrived = true;
        }
        if self
            .back
            .as_ref()
            .is_some_and(|back| back.leaving.is_some_and(|glide| glide.done(now)))
        {
            self.back = None;
            arrived = true;
        }
        if self.splash.as_ref().is_some_and(|splash| splash.is_over(now)) {
            self.splash = None;
            arrived = true;
        }
        if self.menus.is_some_and(|glide| glide.done(now)) {
            self.menus = None;
            arrived = true;
        }
        if (self.divider.as_ref()).is_some_and(|divider| divider.is_over(now)) {
            self.divider = None;
            arrived = true;
        }
        if arrived {
            self.dirty.store(true, Ordering::SeqCst);
        }
        if self.layers.is_empty()
            && self.closing.is_empty()
            && self.app.is_none()
            && self.slide.is_none()
            && !(self.recents.as_ref()).is_some_and(|recents| recents.moves(now))
            && self.back.is_none()
            && self.divider.is_none()
            && let Some(stats) = self.stats.lock().unwrap().take()
        {
            info!(
                target: "motion",
                frames = stats.frames,
                ms = stats.last.duration_since(stats.start).as_millis(),
                longest_ms = stats.longest.as_millis(),
                "Motion finished"
            );
        }
        zone_changed
    }

    /// Whether [`update`](Self::update) has something to do. Unlike
    /// [`is_animating`](Self::is_animating) this changes nothing.
    pub fn needs_update(&self) -> bool {
        !self.layers.is_empty()
            || !self.closing.is_empty()
            || self.app.is_some()
            || self.slide.is_some()
            || self.recents.is_some()
            || self.back.is_some()
            || self.splash.is_some()
            || self.menus.is_some()
            || self.divider.is_some()
            || self.stats.lock().unwrap().is_some()
    }

    /// Count a rendered frame.
    pub fn frame(&self, now: Instant) {
        let moves = |motion: &LayerMotion| !matches!(motion.phase, Phase::Waiting);
        if self.closing.is_empty()
            && self.app.is_none()
            && self.slide.is_none()
            && !(self.recents.as_ref()).is_some_and(|recents| recents.moves(now))
            && self.back.is_none()
            && self.divider.is_none()
            && !self.layers.iter().any(moves)
        {
            return;
        }
        let mut stats = self.stats.lock().unwrap();
        let stats = stats.get_or_insert(Stats {
            start: now,
            last: now,
            frames: 0,
            longest: Duration::ZERO,
        });
        stats.frames += 1;
        stats.longest = stats.longest.max(now.saturating_duration_since(stats.last));
        stats.last = now;
    }

    pub fn layer_mapped(&mut self, layer: &LayerSurface, output: &Output) {
        if let Some(style) = layer_style(layer.namespace()).filter(|style| is_animated(*style)) {
            self.layers.push(LayerMotion {
                layer: layer.clone(),
                output: output.clone(),
                style,
                phase: Phase::Waiting,
            });
        }
    }

    /// Start moving a layer surface once it has something to show.
    pub fn layer_committed(&mut self, surface: &WlSurface) {
        let Some(motion) = self.layers.iter_mut().find(|motion| {
            matches!(motion.phase, Phase::Waiting) && motion.layer.wl_surface() == surface
        }) else {
            return;
        };
        if !with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
        {
            return;
        }
        let now = Instant::now();
        // Opened again while still on its way out: turn around where it is.
        let (from, velocity) = self
            .closing
            .iter()
            .position(|closing| {
                closing.output == motion.output
                    && closing.namespace.as_deref() == Some(motion.layer.namespace())
            })
            .map(|idx| self.closing.swap_remove(idx).glide)
            .map_or((0.0, 0.0), |glide| (glide.value(now), glide.velocity(now)));
        let glide = Glide::new(from, 1.0, velocity, now);
        let is_pulled = motion.style == Style::FromTop
            && matches!(&self.pull, Some((output, _)) if *output == motion.output);
        motion.phase = if is_pulled {
            Phase::Following(glide)
        } else {
            Phase::Moving(glide)
        };
    }

    /// How far in place a layer surface is, and how fast that changes.
    fn openness(&self, motion: &LayerMotion, now: Instant) -> (f64, f64) {
        match motion.phase {
            Phase::Waiting => (0.0, 0.0),
            Phase::Following(glide) => {
                let pulled = self.pull.as_ref().map_or(1.0, |(_, openness)| *openness);
                (glide.value(now) * pulled, glide.velocity(now) * pulled)
            }
            Phase::Moving(glide) => (glide.value(now), glide.velocity(now)),
        }
    }

    pub fn has_layer(&self, output: &Output, styles: &[Style]) -> bool {
        layer_map_for_output(output)
            .layers()
            .any(|layer| layer_style(layer.namespace()).is_some_and(|s| styles.contains(&s)))
    }

    /// Whether the on-screen keyboard is there, or still on its way out.
    pub fn has_keyboard(&self, output: &Output) -> bool {
        self.has_layer(output, &[Style::FromBottom])
            || self
                .closing
                .iter()
                .any(|closing| closing.style == Style::FromBottom && closing.output == *output)
    }

    /// Whether the application library or the overview has arrived on top of the windows.
    fn is_covered(&self, output: &Output) -> bool {
        let map = layer_map_for_output(output);
        map.layers().any(|layer| {
            matches!(
                layer_style(layer.namespace()),
                Some(Style::Grow | Style::Shrink)
            ) && !self.layers.iter().any(|motion| motion.layer == *layer)
        })
    }

    /// Whether a sheet from the top can come with the finger: not if it is already there.
    pub fn can_pull(&self, output: &Output) -> bool {
        !self.has_sheet(output)
    }

    /// The finger that pulls a sheet from the top is `distance` below the edge, as a part of the
    /// output height. The sheet joins in as soon as its client has mapped it.
    pub fn pull(&mut self, output: &Output, distance: f64) {
        self.pull = Some((output.clone(), pulled_openness(distance)));
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Whether the sheet from the top is there.
    pub fn has_sheet(&self, output: &Output) -> bool {
        self.has_layer(output, &[Style::FromTop])
    }

    /// A finger pushes the sheet from the top out again, and has moved up by `distance`, as a part
    /// of the output height.
    pub fn push(&mut self, output: &Output, distance: f64) {
        let now = Instant::now();
        let map = layer_map_for_output(output);
        let sheet = (map.layers()).find(|l| layer_style(l.namespace()) == Some(Style::FromTop));
        if let Some(layer) = sheet {
            // It is in place, or on its way there.
            let there = Glide::new(1.0, 1.0, 0.0, now);
            match self.layers.iter_mut().find(|motion| motion.layer == *layer) {
                Some(motion) => {
                    if let Phase::Moving(glide) = motion.phase {
                        let caught = Glide::new(glide.value(now), 1.0, glide.velocity(now), now);
                        motion.phase = Phase::Following(caught);
                    }
                }
                None => self.layers.push(LayerMotion {
                    layer: layer.clone(),
                    output: output.clone(),
                    style: Style::FromTop,
                    phase: Phase::Following(there),
                }),
            }
        }
        self.pull = Some((output.clone(), (1.0 - distance).clamp(0.0, 1.0)));
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The client has just closed its sheet because of a finger that is still there. Let it follow
    /// this finger with [`Motion::push`].
    pub fn hold_closing_sheet(&mut self, output: &Output) -> bool {
        let sheet = (self.closing.iter_mut().rev())
            .find(|closing| closing.style == Style::FromTop && closing.output == *output);
        let Some(sheet) = sheet else {
            return false;
        };
        sheet.held = true;
        self.pull = Some((output.clone(), 1.0));
        true
    }

    /// The finger is gone. `velocity` is in output heights per second. Returns `true` if a sheet
    /// followed it; with `open` unset, the client then has to be told to close it.
    pub fn end_pull(&mut self, open: bool, velocity: f64) -> bool {
        let now = Instant::now();
        let followed = self
            .layers
            .iter()
            .position(|motion| matches!(motion.phase, Phase::Following(_)));
        if let Some(idx) = followed {
            let (openness, _) = self.openness(&self.layers[idx], now);
            let target = if open { 1.0 } else { 0.0 };
            self.layers[idx].phase = Phase::Moving(Glide::new(openness, target, velocity, now));
        }
        let pulled = self.pull.as_ref().map_or(1.0, |(_, openness)| *openness);
        for closing in self.closing.iter_mut().filter(|closing| closing.held) {
            closing.held = false;
            let from = pulled;
            let target = if open { 1.0 } else { 0.0 };
            closing.glide = Glide::new(from, target, velocity, now);
        }
        self.pull = None;
        self.dirty.store(true, Ordering::SeqCst);
        followed.is_some()
    }

    /// A finger from the left or right edge is at `y` and has made `progress` of the way after which
    /// letting go goes back. `armed` says whether it does now.
    pub fn pull_back(
        &mut self,
        output: &Output,
        from_right: bool,
        y: f64,
        progress: f64,
        armed: bool,
        arrow: impl FnOnce() -> BackArrow,
    ) {
        let now = Instant::now();
        let height = output.geometry().size.h as f64;
        let y = y.clamp(40.0, (height - 40.0).max(40.0));
        let back = match self
            .back
            .take()
            .filter(|back| back.output == *output && back.from_right == from_right)
        {
            Some(back) => back,
            None => BackMotion {
                output: output.clone(),
                from_right,
                y,
                inset: ARROW_HIDDEN,
                leaving: None,
                armed: Glide::new(0.0, 0.0, 0.0, now),
                arrow: arrow(),
            },
        };
        let target = if armed { 1.0 } else { 0.0 };
        let glide = if back.armed.target() == target {
            back.armed
        } else {
            let (from, velocity) = (back.armed.value(now), back.armed.velocity(now));
            Glide::new(from, target, velocity, now)
        };
        self.back = Some(BackMotion {
            y,
            inset: arrow_inset(progress),
            leaving: None,
            armed: glide,
            ..back
        });
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The finger is gone, and the arrow leaves.
    pub fn release_back(&mut self) {
        if let Some(back) = self.back.as_mut() {
            let glide = Glide::new(back.inset, ARROW_HIDDEN, 0.0, Instant::now());
            back.leaving = Some(glide);
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The arrow at the edge, its center, and how much it says that letting go goes back.
    pub fn back_arrow(
        &self,
        output: &Output,
        now: Instant,
    ) -> Option<(&BackArrow, Point<f64, Logical>, f32)> {
        let back = self.back.as_ref().filter(|back| back.output == *output)?;
        let inset = back.leaving.map_or(back.inset, |glide| glide.value(now));
        let x = if back.from_right {
            output.geometry().size.w as f64 - inset
        } else {
            inset
        };
        let armed = back.armed.value(now).clamp(0.0, 1.0);
        Some((&back.arrow, Point::new(x, back.y), armed as f32))
    }

    /// Whether the application on screen can follow a finger from the bottom edge.
    pub fn can_move_app(&self, output: &Output) -> bool {
        !self.has_layer(output, &[Style::Grow, Style::Shrink]) && !self.has_open_recents(output)
    }

    /// The finger that moves the application is `distance` above the bottom edge, as a part of the
    /// output height, and `aside` to the right of where it started.
    pub fn move_app(&mut self, output: &Output, distance: f64, aside: f64) {
        self.app_follows(output, distance, aside, 0.0);
    }

    /// Several fingers make the application smaller: it has the size `scale` and is `offset` beside
    /// its place in the middle.
    pub fn pinch_app(&mut self, output: &Output, scale: f64, offset: Point<f64, Logical>) {
        let distance = distance_for(scale);
        let size = output.geometry().size.as_logical();
        let below = offset.y - app_placement(size, distance).offset.y;
        self.app_follows(output, distance, offset.x, below);
    }

    fn app_follows(&mut self, output: &Output, distance: f64, aside: f64, below: f64) {
        let now = Instant::now();
        let app = self.app.take().filter(|app| app.output == *output);
        let slide = self.slide.take().filter(|slide| slide.output == *output);
        let mut app = app.unwrap_or_else(|| AppMotion::new(output, AppPhase::Following(0.0)));
        let caught = Glide::new(0.0, 1.0, 0.0, now);
        if let Some(recents) = self.recents.take() {
            // It was on its way to the screen or home.
            app.caught = Some((recents.base(now), caught));
            app.main = recents.take_opening();
        } else if let Some(slide) = slide {
            app.caught = Some((slide.placement(now), caught));
            app.beside = slide.pages;
            // They leave to the sides unless the finger pauses.
            app.attached = Glide::new(1.0, 0.0, 0.0, now);
        } else if !matches!(app.phase, AppPhase::Following(_)) {
            app.caught = Some((app.placement(now), caught));
        }
        app.phase = AppPhase::Following(distance);
        app.aside = (aside, None);
        app.below = (below, None);
        self.app = Some(app);
        // One of the fingers may have been on the divider, which would still draw both applications.
        self.divider = None;
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Whether the application on screen still needs [`Motion::set_main`].
    pub fn needs_main(&self) -> bool {
        self.app.as_ref().is_some_and(|app| app.main.is_none())
    }

    pub fn set_main(&mut self, page: Option<Page>) {
        if let Some(app) = self.app.as_mut() {
            app.main = page.filter(|page| page.pictures.iter().any(|p| p.snapshot.is_some()));
        }
    }

    /// Whether [`Motion::attach`] still needs the applications beside the one on screen.
    pub fn is_alone(&self) -> bool {
        self.app.as_ref().is_some_and(|app| app.beside.is_empty())
    }

    pub fn is_attached(&self) -> bool {
        self.app
            .as_ref()
            .is_some_and(|app| app.attached.target() > 0.0)
    }

    pub fn set_beside(&mut self, pages: Vec<Page>) {
        if let Some(app) = self.app.as_mut() {
            app.beside = pages;
        }
    }

    /// The finger pauses or goes on: show the applications beside the one on screen or not.
    pub fn attach(&mut self, attached: bool) {
        let target = if attached { 1.0 } else { 0.0 };
        let now = Instant::now();
        if let Some(app) = self.app.as_mut().filter(|a| a.attached.target() != target) {
            let (from, velocity) = (app.attached.value(now), app.attached.velocity(now));
            app.attached = Glide::new(from, target, velocity, now);
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The windows give way to the home screen. `velocity` is that of the finger, to the right and
    /// upwards, in logical pixels per second.
    ///
    /// `icon` is where the home screen shows the application, relative to the output.
    pub fn send_app_home(
        &mut self,
        output: &Output,
        velocity: (f64, f64),
        icon: Option<Rectangle<f64, Logical>>,
    ) {
        let now = Instant::now();
        let app = self.app.take().filter(|app| app.output == *output);
        let mut app = app.unwrap_or_else(|| AppMotion::new(output, AppPhase::Following(0.0)));
        if !matches!(app.phase, AppPhase::GoingHome(..)) {
            let from = app.placement(now);
            app.depth = app.home_depth(now);
            let size = output.geometry().size.to_f64();
            let height = size.h;
            let (gone, x, y) = match icon {
                Some(icon) => {
                    let scale = (icon.size.w / size.w).max(icon.size.h / size.h);
                    let x = icon.loc.x + (icon.size.w - size.w) / 2.0;
                    let y = icon.loc.y + (icon.size.h - size.h) / 2.0;
                    (Gone::Icon(scale), x, y)
                }
                None => (Gone::Away, 0.0, -0.08 * height),
            };
            // Faster than this it would be gone before anybody sees where to.
            let limit = |speed: f64| speed.clamp(-3000.0, 3000.0);
            app.phase = AppPhase::GoingHome(
                from,
                Glide::new(0.0, 1.0, 0.0, now),
                Glide::new(from.offset.x, x, limit(velocity.0), now),
                Glide::new(from.offset.y, y, -limit(velocity.1), now),
                gone,
            );
        }
        app.caught = None;
        self.app = Some(app);
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The windows come back from the home screen, because `window` is used now. They grow from the
    /// point `from` on the output, or from their place in the overview.
    pub fn bring_app(
        &mut self,
        output: &Output,
        window: &CosmicSurface,
        from: Option<Point<f64, Logical>>,
        floats: bool,
    ) {
        let now = Instant::now();
        let splash = (self.splash.as_mut()).filter(|splash| splash.output == *output);
        let card = splash.and_then(|splash| splash.cover(now));
        if let Some(recents) = self.recents.as_mut().filter(|r| r.output == *output) {
            if recents.open(window, Instant::now()) {
                self.app = None;
                self.redraw();
                return;
            }
            self.recents = None;
        }
        let slides = self
            .slide
            .as_ref()
            .is_some_and(|slide| slide.output == *output);
        if slides || !self.can_move_app(output) {
            // They come with the finger, or appear from below the overview.
            self.app = None;
            self.dirty.store(true, Ordering::SeqCst);
            return;
        }
        if let Some((start, glide)) = card {
            // Its card is there already, or on its way. It goes on with it.
            let fade = Glide::new(0.0, 1.0, 0.0, now);
            let phase = AppPhase::Coming(start, glide, Some(fade));
            self.app = Some(AppMotion {
                floats,
                ..AppMotion::new(output, phase)
            });
            self.dirty.store(true, Ordering::SeqCst);
            return;
        }
        let leaving = self
            .app
            .as_ref()
            .filter(|app| app.output == *output && matches!(app.phase, AppPhase::GoingHome(..)));
        let start = leaving.map(|app| app.placement(now)).unwrap_or_else(|| {
            let rest = app_placement(output.geometry().size.as_logical(), 0.0);
            Placement {
                offset: from.map_or(Point::default(), |from| from - rest.center),
                scale: COMING_SCALE,
                alpha: 0.0,
                ..rest
            }
        });
        let phase = AppPhase::Coming(start, Glide::new(0.0, 1.0, 0.0, now), None);
        self.app = Some(AppMotion {
            floats,
            ..AppMotion::new(output, phase)
        });
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn splash_serial(&mut self) -> u32 {
        self.splashes = self.splashes.wrapping_add(1);
        self.splashes
    }

    /// An application starts.
    pub fn show_splash(&mut self, splash: Splash) {
        // One that is just closing has no place here any more.
        self.app = None;
        self.splash = Some(splash);
        self.redraw();
    }

    /// The card on `output` if there is one, also while it goes away
    pub fn splash_on(&self, output: &Output) -> Option<&Splash> {
        self.splash.as_ref().filter(|splash| splash.output == *output)
    }

    pub fn waiting_splash(&self, output: &Output) -> Option<&Splash> {
        self.splash_on(output).filter(|splash| splash.waits())
    }

    /// Its application does not come, or the user does not want it any more. With a `serial` only
    /// that one is meant. Returns the output that has to be drawn.
    pub fn leave_splash(&mut self, serial: Option<u32>) -> Option<Output> {
        let splash = self.splash.as_mut().filter(|splash| {
            splash.waits() && serial.is_none_or(|serial| serial == splash.serial)
        })?;
        splash.leave(Instant::now());
        let output = splash.output.clone();
        self.redraw();
        Some(output)
    }

    /// Let go of the application: it gets out of the way of what opens next, or returns.
    pub fn release_app(&mut self, leave: bool, velocity: f64) {
        let now = Instant::now();
        if let Some(app) = self.app.as_mut() {
            let from = app.value(now);
            app.aside.1 = Some(Glide::new(app.aside.0, 0.0, 0.0, now));
            app.below.1 = Some(Glide::new(app.below.0, 0.0, 0.0, now));
            app.phase = if leave {
                AppPhase::Leaving(Glide::new(from, from.max(0.45), velocity, now))
            } else {
                AppPhase::Returning(Glide::new(from, 0.0, velocity, now))
            };
        }
        if !leave {
            self.attach(false);
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Bring the application back if nothing has opened after it was moved away.
    pub fn restore_app(&mut self) {
        if let Some(app) = &self.app
            && matches!(app.phase, AppPhase::Leaving(_))
            && self.can_move_app(&app.output)
        {
            self.release_app(false, 0.0);
        }
    }

    /// The finger slides along the gesture bar: `offset` is how far the application on screen is to
    /// the right of its place, in pages.
    pub fn slide(&mut self, output: &Output, offset: f64) {
        match self.slide.as_mut().filter(|slide| slide.output == *output) {
            Some(slide) => slide.phase = SlidePhase::Following(offset),
            None => {
                let now = Instant::now();
                let app = self.app.take().filter(|app| app.output == *output);
                self.slide = Some(Slide {
                    output: output.clone(),
                    pages: Vec::new(),
                    phase: SlidePhase::Following(offset),
                    caught: app.map(|app| (app.placement(now), Glide::new(0.0, 1.0, 0.0, now))),
                });
            }
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Set what is beside the application on screen.
    pub fn set_pages(&mut self, pages: Vec<Page>) {
        if let Some(slide) = self.slide.as_mut() {
            slide.pages = pages;
        }
    }

    /// How far the application on screen is from its place if the last slide has not settled yet.
    pub fn slide_offset(&self, output: &Output) -> f64 {
        self.slide
            .as_ref()
            .filter(|slide| slide.output == *output)
            .map_or(0.0, |slide| slide.value(Instant::now()))
    }

    /// Let go. The application at `side` is on screen now, and `left` is the one that was there
    /// before. `velocity` is in pages per second.
    pub fn release_slide(&mut self, side: i32, left: Option<Page>, velocity: f64) {
        let now = Instant::now();
        if let Some(slide) = self.slide.as_mut() {
            let mut from = slide.value(now);
            if side != 0 {
                from += side as f64;
                if let Some((from, _)) = slide.caught.as_mut() {
                    let width = slide.output.geometry().size.w as f64;
                    *from = beside(from, side as f64, width);
                }
                slide.pages = left.into_iter().collect();
            }
            slide.phase = SlidePhase::Settling(Glide::new(from, 0.0, velocity, now));
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The applications beside the one on screen, and where to draw them.
    pub fn pages(&self, output: &Output, now: Instant) -> impl Iterator<Item = (&Page, Look)> + '_ {
        let width = output.geometry().size.w as f64;
        let app = self
            .app
            .as_ref()
            .filter(|app| app.output == *output)
            .into_iter()
            .flat_map(move |app| {
                let placement = app.placement(now);
                // They come in from outside.
                let away = (1.0 - app.attached.value(now)) * 0.3 * width;
                let is_seen = app.attached.target() > 0.0 || !app.attached.done(now);
                let main = app
                    .main
                    .iter()
                    .map(move |page| (page, Look::card(placement)));
                main.chain(app.beside.iter().filter(move |_| is_seen).map(move |page| {
                    let mut placement = beside(&placement, page.side as f64, width);
                    placement.offset.x += page.side as f64 * away;
                    (page, Look::card(placement))
                }))
            });
        self.slide
            .as_ref()
            .filter(|slide| slide.output == *output)
            .into_iter()
            .flat_map(move |slide| {
                // All of them have the same size, so the one on screen decides about it.
                let placement = slide.placement(now);
                slide.pages.iter().map(move |page| {
                    let placement = beside(&placement, page.side as f64, width);
                    (page, Look::flat(placement))
                })
            })
            .chain(app)
            .chain(
                self.recents_on(output)
                    .into_iter()
                    .flat_map(move |recents| recents.pages(now)),
            )
    }

    /// Whether [`Motion::pages`] has the application on screen, so that its window is not drawn.
    pub fn draws_app(&self, output: &Output) -> bool {
        self.recents_on(output).is_some()
            || (self.app.as_ref()).is_some_and(|app| app.output == *output && app.main.is_some())
            || self.divider_on(output).is_some()
    }

    pub fn divider_on(&self, output: &Output) -> Option<&DividerMotion> {
        (self.divider.as_ref()).filter(|divider| divider.output == *output)
    }

    /// The overview, also while it goes away
    pub fn recents_on(&self, output: &Output) -> Option<&Recents> {
        self.recents
            .as_ref()
            .filter(|recents| recents.output == *output)
    }

    pub fn recents_output(&self) -> Option<Output> {
        self.recents.as_ref().map(|recents| recents.output.clone())
    }

    /// The same to change it
    pub fn recents_mut(&mut self) -> Option<&mut Recents> {
        self.recents.as_mut()
    }

    /// The overview if it can be used
    pub fn open_recents(&mut self, output: &Output) -> Option<&mut Recents> {
        self.recents
            .as_mut()
            .filter(|recents| recents.output == *output && recents.is_open())
    }

    pub fn has_open_recents(&self, output: &Output) -> bool {
        self.recents_on(output).is_some_and(Recents::is_open)
    }

    /// Open the overview. The application a finger has moved goes on to its place there.
    pub fn show_recents(
        &mut self,
        output: &Output,
        cards: Vec<recents::Card>,
        current: Option<usize>,
        velocity: (f64, f64),
        texts: (Buttons, EmptyText),
    ) {
        let now = Instant::now();
        let openness = self.chrome(output, now);
        let app = self.app.take().filter(|app| app.output == *output);
        let slide = self.slide.take().filter(|slide| slide.output == *output);
        let from = app
            .map(|app| app.placement(now))
            .or_else(|| Some(slide?.placement(now)))
            .unwrap_or_else(|| app_placement(output.geometry().size.as_logical(), 0.0));
        self.recents = Some(Recents::new(
            output,
            cards,
            current.unwrap_or(0),
            current.map(|_| from),
            velocity,
            openness,
            texts,
            now,
        ));
        self.redraw();
    }

    pub fn redraw(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// How far the background is dimmed and the home screen gone, because the overview is there or
    /// would be if the finger let go
    pub fn chrome(&self, output: &Output, now: Instant) -> f64 {
        if let Some(recents) = self.recents_on(output) {
            return recents.openness(now);
        }
        let Some(app) = self.app.as_ref().filter(|app| app.output == *output) else {
            return 0.0;
        };
        let goes = match app.phase {
            AppPhase::GoingHome(_, glide, ..) | AppPhase::Coming(_, glide, _) => glide.value(now),
            _ => 0.0,
        };
        (app.attached.value(now) * (1.0 - goes)).clamp(0.0, 1.0)
    }

    /// Where to draw the windows on `output` while a finger moves them.
    pub fn app_placement(&self, output: &Output, now: Instant) -> Option<Placement> {
        if let Some(slide) = self.slide.as_ref().filter(|slide| slide.output == *output) {
            return Some(slide.placement(now));
        }
        let app = self.app.as_ref().filter(|app| app.output == *output)?;
        Some(app.placement(now))
    }

    /// Whether the windows are on screen although the home screen is next.
    pub fn carries_app(&self, output: &Output) -> bool {
        self.app.as_ref().is_some_and(|app| app.output == *output)
    }

    pub fn moves_app(&self, output: &Output) -> bool {
        self.app.as_ref().is_some_and(|app| app.output == *output)
            || self
                .slide
                .as_ref()
                .is_some_and(|slide| slide.output == *output)
            || self.recents_on(output).is_some()
    }

    /// Must be called while the surface is still in the layer map of `output`.
    pub fn layer_destroyed(&mut self, layer: &LayerSurface, output: &Output) {
        let motion = self
            .layers
            .iter()
            .position(|motion| motion.layer == *layer)
            .map(|idx| self.layers.swap_remove(idx));
        let now = Instant::now();
        let (openness, velocity) = match motion {
            None => (1.0, 0.0),
            Some(motion) if matches!(motion.phase, Phase::Waiting) => return,
            Some(motion) => self.openness(&motion, now),
        };
        let style = layer_style(layer.namespace()).filter(|style| is_animated(*style));
        let Some(style) = style else {
            return;
        };
        let Some(geometry) = layer_map_for_output(output).placed_layer_geometry(layer) else {
            return;
        };
        let Some(snapshot) = Snapshot::take(layer.wl_surface()) else {
            return;
        };
        let level = layer.layer();
        self.closing.push(Closing {
            snapshot,
            namespace: Some(layer.namespace().to_owned()),
            output: output.clone(),
            place: Place::Layer(level),
            location: geometry.loc.to_f64(),
            geometry,
            style,
            glide: Glide::new(openness, 0.0, velocity, now),
            held: false,
        });
    }

    /// A menu has something to show, or nothing any more.
    pub fn popup_committed(&mut self, popup: &PopupKind, output: Option<&Output>) {
        let surface = popup.wl_surface();
        if with_renderer_surface_state(surface, |state| state.buffer().is_none()).unwrap_or(true) {
            self.popup_closed(surface);
            return;
        }
        let (Some(output), true) = (output, tablet::effects()) else {
            return;
        };
        // What helps with typing must be there at once.
        let PopupKind::Xdg(xdg) = popup else { return };
        let new = with_states(surface, |states| {
            let state = states
                .data_map
                .get_or_insert_threadsafe(PopupState::default);
            state.lock().unwrap().is_none()
        });
        if !new {
            return;
        }
        let now = Instant::now();
        let below = xdg.with_pending_state(|state| {
            is_below(state.geometry, state.positioner.anchor_rect)
        });
        // Going from one menu to the next is no opening: the next one is there at once.
        let count = self.closing.len();
        self.closing.retain(|closing| {
            !(matches!(closing.style, Style::Menu { .. }) && closing.output == *output)
        });
        let from = if self.closing.len() < count { 1.0 } else { 0.0 };
        let glide = Glide::new(from, 1.0, 0.0, now);
        with_states(surface, |states| {
            let state = states.data_map.get::<PopupState>().unwrap();
            *state.lock().unwrap() = Some(Popup {
                output: output.clone(),
                style: Style::Menu { below },
                glide,
                location: None,
            });
        });
        self.menus = Some(glide);
        self.redraw();
    }

    /// The last frame of a menu fades away. Must be called while its surface is still there.
    pub fn popup_closed(&mut self, surface: &WlSurface) {
        let popup = with_states(surface, |states| {
            let state = states.data_map.get::<PopupState>()?;
            state.lock().unwrap().take()
        });
        let Some(popup) = popup.filter(|_| tablet::effects()) else {
            return;
        };
        let (Some(location), Some(snapshot)) = (popup.location, Snapshot::take(surface)) else {
            return;
        };
        let now = Instant::now();
        self.closing.push(Closing {
            snapshot,
            namespace: None,
            output: popup.output,
            place: Place::Layer(Layer::Overlay),
            location,
            geometry: Rectangle::default(),
            style: popup.style,
            glide: Glide::new(popup.glide.value(now), 0.0, popup.glide.velocity(now), now),
            held: false,
        });
        self.redraw();
    }

    /// The lock screen on `output` is gone, because the user has unlocked it.
    pub fn unlocked(&mut self, surface: &WlSurface, output: &Output) {
        if !tablet::effects() {
            return;
        }
        // Only what is on the output now, which nothing has replaced.
        if let Some(snapshot) = Snapshot::new(surface) {
            self.closing.push(Closing {
                snapshot,
                namespace: None,
                output: output.clone(),
                place: Place::Layer(Layer::Overlay),
                location: Point::default(),
                geometry: Rectangle::from_size(output.geometry().size.as_logical()),
                style: Style::Unlock,
                glide: Glide::new(1.0, 0.0, 0.0, Instant::now()),
                held: false,
            });
        }
        self.redraw();
    }

    /// `location` is that of the surface, `geometry` that of the window, both on the output.
    pub fn window_closed(
        &mut self,
        surface: &WlSurface,
        output: &Output,
        workspace: WorkspaceHandle,
        location: Point<i32, Logical>,
        geometry: Rectangle<i32, Logical>,
        openness: f64,
    ) {
        if let Some(snapshot) = Snapshot::take(surface) {
            self.closing.push(Closing {
                snapshot,
                namespace: None,
                output: output.clone(),
                place: Place::Workspace(workspace),
                location: location.to_f64(),
                geometry,
                style: Style::Grow,
                glide: Glide::new(openness, 0.0, 0.0, Instant::now()),
                held: false,
            });
        }
    }

    /// Where to draw a layer surface, if not simply in its place. `geometry` is relative to the
    /// output.
    pub fn layer_placement(
        &self,
        layer: &LayerSurface,
        output: &Output,
        geometry: Rectangle<i32, Logical>,
        now: Instant,
    ) -> Option<Placement> {
        if layer.namespace() == home::NAMESPACE {
            // The overview is transparent, and two sets of applications would be hard to read.
            let overview = self
                .overview_openness(output, now)
                .max(self.chrome(output, now))
                .max(match self.recents_on(output) {
                    Some(recents) if !recents.is_open() && recents.hides_home() => 1.0,
                    _ => 0.0,
                });
            // It comes to the front while the application leaves, and steps back for the next one.
            let app = (self.app.as_ref()).filter(|app| app.output == *output && !app.floats);
            let depth = match (app, self.splash_on(output)) {
                (Some(app), _) => app.home_depth(now),
                (None, Some(splash)) => splash.home_depth(now),
                (None, None) => 1.0,
            };
            if overview > 0.0 {
                return Some(Style::Grow.placement(geometry, 1.0 - overview));
            }
            // It gets larger behind the application, because it would show its edges if it shrank.
            let openness = HOME_BACK + (1.0 - HOME_BACK) * depth;
            return (openness < 1.0).then(|| Style::Shrink.placement(geometry, openness));
        }
        let motion = self.layers.iter().find(|motion| motion.layer == *layer)?;
        let (openness, _) = self.openness(motion, now);
        let size = output.geometry().size.as_logical();
        Some(motion.style.placement_on(size, geometry, openness))
    }

    /// The snapshots at `place`, with the location of the surface and how to move it.
    pub fn closing<'a>(
        &'a self,
        output: &'a Output,
        place: Place,
        now: Instant,
    ) -> impl Iterator<Item = (&'a Snapshot, Point<f64, Logical>, Placement)> + 'a {
        self.closing
            .iter()
            .rev()
            .filter(move |closing| closing.output == *output && closing.place == place)
            .map(move |closing| {
                let placement = closing.style.placement_on(
                    closing.output.geometry().size.as_logical(),
                    closing.geometry,
                    self.closing_openness(closing, now),
                );
                (&closing.snapshot, closing.location, placement)
            })
    }

    fn closing_openness(&self, closing: &Closing, now: Instant) -> f64 {
        match &self.pull {
            Some((_, openness)) if closing.held => *openness,
            _ => closing.glide.value(now),
        }
    }

    /// How far the workspace overview is in place.
    fn overview_openness(&self, output: &Output, now: Instant) -> f64 {
        let is_overview = |style: Style, on: &Output| style == Style::Shrink && on == output;
        if let Some(motion) = (self.layers.iter()).find(|m| is_overview(m.style, &m.output)) {
            self.openness(motion, now).0
        } else if self.has_layer(output, &[Style::Shrink]) {
            1.0
        } else {
            (self.closing.iter())
                .find(|closing| is_overview(closing.style, &closing.output))
                .map_or(0.0, |closing| closing.glide.value(now))
        }
    }

    /// While the workspace overview comes in, the windows below it still have to be drawn.
    pub fn overview_is_opening(&self, output: &Output) -> bool {
        self.layers
            .iter()
            .any(|motion| motion.style == Style::Shrink && motion.output == *output)
    }

    /// The on-screen keyboard is still coming in. Windows shrink when it covers the space they
    /// leave, otherwise the wallpaper would show there.
    pub fn defers_resize(&self, output: &Output) -> bool {
        self.layers
            .iter()
            .any(|motion| motion.style == Style::FromBottom && motion.output == *output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn frames_are_drawn_for_the_time_they_are_shown() {
        let shown_at = Instant::now() + ms(1000);
        let frame = FrameTime::set(shown_at);
        assert_eq!(frame_now(), shown_at);
        // Other threads do not draw this frame.
        let other = std::thread::spawn(frame_now).join().unwrap();
        assert!(other < shown_at);
        drop(frame);
        assert!(frame_now() < shown_at);
    }

    #[test]
    fn glide_settles_in_time_without_overshoot() {
        let start = Instant::now();
        let glide = Glide::new(0.0, 1.0, 0.0, start);
        assert_eq!(glide.value(start), 0.0);
        assert!(glide.value(start + ms(150)) > 0.9);
        let values = (0..400).map(|t| glide.value(start + ms(t)));
        assert!(values.clone().all(|value| value <= 1.0));
        assert!(values.clone().zip(values.skip(1)).all(|(a, b)| a <= b));
        assert!(!glide.done(start + ms(200)));
        assert!(glide.done(start + ms(310)));
        // The last step is well below a pixel on the largest surface.
        assert!((glide.value(start + ms(298)) - 1.0).abs() * 1920.0 < 3.0);
    }

    #[test]
    fn glide_can_turn_around_without_a_jump() {
        let start = Instant::now();
        let out = Glide::new(1.0, 0.0, 0.0, start);
        let turn = start + ms(60);
        let back = Glide::new(out.value(turn), 1.0, out.velocity(turn), turn);
        assert_eq!(back.value(turn), out.value(turn));
        // It still moves on in the old direction for a moment.
        assert!(back.value(turn + ms(4)) < out.value(turn));
        assert_eq!(back.value(turn + ms(1000)), 1.0);
    }

    #[test]
    fn surfaces_start_outside_and_end_in_place() {
        let geometry = Rectangle::new((0, 500).into(), (1280, 300).into());
        for (_, style) in LAYER_STYLES {
            let placement = style.placement(geometry, 1.0);
            assert_eq!(placement.offset, Point::default());
            assert_eq!((placement.scale, placement.alpha), (1.0, 1.0));
        }
        assert_eq!(Style::FromBottom.placement(geometry, 0.0).offset.y, 300.0);
        assert_eq!(Style::FromTop.placement(geometry, 0.0).offset.y, -300.0);
        assert_eq!(Style::Grow.placement(geometry, 0.0).alpha, 0.0);
        // Too much speed must not lift the keyboard off its edge.
        assert_eq!(Style::FromBottom.placement(geometry, 1.1).offset.y, 0.0);
    }

    #[test]
    fn the_curve_starts_at_once_and_ends_at_its_end() {
        use keyframe::EasingFunction;
        assert_eq!(Settle.y(0.0), 0.0);
        assert!((Settle.y(1.0) - 1.0).abs() < 1e-9);
        assert!(Settle.y(0.5) > 0.85);
        assert!((1..=100).all(|i| Settle.y(i as f64 / 100.0) > Settle.y((i - 1) as f64 / 100.0)));
    }

    #[test]
    fn menus_come_out_of_what_they_belong_to() {
        let anchor = Rectangle::new((10, 100).into(), (40, 20).into());
        let menu = |y| Rectangle::new((10, y).into(), (200, 300).into());
        assert!(is_below(menu(120), anchor));
        assert!(!is_below(menu(-200), anchor));
        let start = |below| Style::Menu { below }.placement(menu(0), 0.0);
        assert_eq!((start(true).offset.y, start(true).alpha), (-MENU_WAY, 0.0));
        assert_eq!(start(false).offset.y, MENU_WAY);
    }

    #[test]
    fn a_dialog_that_dims_the_screen_shows_no_edges() {
        let screen = Size::new(1280, 800);
        let full = Style::Pop.placement_on(screen, Rectangle::from_size(screen), 0.3);
        assert_eq!(full.scale, 1.0);
        let small = Rectangle::new((400, 200).into(), (400, 300).into());
        assert!(Style::Pop.placement_on(screen, small, 0.3).scale < 1.0);
    }

    #[test]
    fn an_application_is_solid_until_it_is_small() {
        assert_eq!(icon_alpha(0.0), 1.0);
        assert_eq!(icon_alpha(0.6), 1.0);
        assert_eq!(icon_alpha(1.0), 0.0);
        assert!(icon_alpha(0.8) < icon_alpha(0.7));
    }

    #[test]
    fn app_stays_below_the_finger() {
        let size = Size::new(1280, 800);
        assert_eq!(
            app_placement(size, 0.0),
            Placement {
                center: Point::new(640.0, 400.0),
                ..Placement::REST
            }
        );
        for distance in [0.1, 0.3, 0.5, 0.8] {
            let app = app_placement(size, distance);
            let bottom = app.center.y + 400.0 * app.scale + app.offset.y;
            assert!((bottom - 800.0 * (1.0 - distance)).abs() < 1e-6);
        }
    }

    #[test]
    fn pages_do_not_overlap() {
        let size = Size::new(1280, 800);
        assert_eq!(
            page_placement(size, 0.0),
            Placement {
                center: Point::new(640.0, 400.0),
                ..Placement::REST
            }
        );
        // Letting go swaps the roles of the two pages, which must not show.
        for offset in [0.05, 0.3, 0.7, 0.95] {
            let page = page_placement(size, offset);
            let left = beside(&page, -1.0, 1280.0).offset.x;
            let after = page_placement(size, offset - 1.0);
            assert!((left - after.offset.x).abs() < 1e-6);
            assert_eq!(page.scale, after.scale);
        }
    }

    #[test]
    fn placement_and_zoom_combine() {
        let placement = Placement {
            center: (640.0, 400.0).into(),
            scale: 0.9,
            ..Placement::REST
        };
        let (focal, zoom, point) = (Point::new(100.0, 700.0), 2.0, Point::new(30.0, 60.0));
        let scale = |point: Point<f64, Logical>, origin: Point<f64, Logical>, scale: f64| {
            origin + (point - origin).upscale(scale)
        };
        let expected = scale(scale(point, placement.center, 0.9), focal, zoom);
        let combined = scale(point, placement.origin(focal, zoom), 0.9 * zoom);
        assert!((expected.x - combined.x).abs() < 1e-6 && (expected.y - combined.y).abs() < 1e-6);
        assert_eq!(placement.origin(focal, 1.0), placement.center);
    }
}
