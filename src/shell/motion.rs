// SPDX-License-Identifier: GPL-3.0-only

//! Motion of windows and shell surfaces in tablet mode.
//!
//! Everything here moves finished textures; clients never redraw for it. A surface that is going
//! away is replaced by a [`Snapshot`], which keeps the textures of its last frame alive.

use crate::{
    backend::render::{
        animations::spring::{Spring, SpringParams},
        element::AsGlowRenderer,
    },
    shell::{
        element::gesture::{BackArrow, CloseLabel},
        home, tablet,
    },
    utils::{prelude::*, quirks::WORKSPACE_OVERVIEW_NAMESPACE},
    wayland::protocols::workspace::WorkspaceHandle,
};
use smithay::{
    backend::renderer::{
        ContextId, Renderer,
        element::{Id, Kind, texture::TextureRenderElement},
        gles::GlesTexture,
        multigpu::MultiTexture,
        utils::{RendererSurfaceStateUserData, SurfaceView, with_renderer_surface_state},
    },
    desktop::{LayerSurface, layer_map_for_output},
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
            xdg::XDG_TOPLEVEL_ROLE,
        },
    },
};
use std::{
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
}

/// The shell surfaces that move, by layer shell namespace.
const LAYER_STYLES: &[(&str, Style)] = &[
    ("tablet-shade", Style::FromTop),
    ("cosmic-osk", Style::FromBottom),
    ("app-library", Style::Grow),
    (WORKSPACE_OVERVIEW_NAMESPACE, Style::Shrink),
];

fn layer_style(namespace: &str) -> Option<Style> {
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
    fn towards(&self, other: &Placement, progress: f64) -> Placement {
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
        }
        placement.alpha = match self {
            Style::Grow | Style::Shrink => openness.clamp(0.0, 1.0),
            // The shade dims the whole screen, so it must not start at full strength.
            Style::FromTop => (openness * 2.0).clamp(0.0, 1.0),
            Style::FromBottom => 1.0,
        } as f32;
        placement
    }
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

    /// `None` if a part of the surface has not been drawn yet.
    pub fn new(surface: &WlSurface) -> Option<Snapshot> {
        let renderers = RENDERERS.lock().unwrap().clone();
        let mut surfaces = Vec::new();
        let mut complete = true;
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
                    complete = false;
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
            |_, _, _| true,
        );
        (complete && !surfaces.is_empty()).then_some(Snapshot(surfaces))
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
    if !tablet::motion() {
        return;
    }
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    if !matches!(
        get_role(&root),
        Some(XDG_TOPLEVEL_ROLE | LAYER_SURFACE_ROLE)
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
    /// Where it was when the finger took it out of another motion, and how far it has caught up
    caught: Option<(Placement, Glide)>,
    /// Whether letting go closes it: 1 when it does
    armed: Glide,
    /// Made when the application gets near the place where it is closed
    label: Option<CloseLabel>,
    /// Its last frame, once its window is gone
    picture: Option<Page>,
    /// The home screen is next, nothing has to cover the picture
    goes_home: bool,
    /// The application used before, which shows up beside it when the finger rests
    beside: Option<(Page, Glide)>,
}

/// All values are the distance from the bottom edge, as a part of the output height.
#[derive(Debug, Clone, Copy)]
enum AppPhase {
    Following(f64),
    /// Waits, out of the way, until the application library or the overview covers it
    Leaving(Glide),
    Returning(Glide),
    /// Flies off the output, and waits there for the client to close it. The first value is the
    /// distance, the second one goes from 0 to 1.
    Closing(f64, Glide),
    /// Gives way to the home screen, from where the finger has left it
    GoingHome(Placement, Glide),
    /// Comes back from the home screen, from the place that was touched
    Coming(Placement, Glide),
}

/// What is left of the application when it is gone from the home screen
const HOME_SCALE: f64 = 0.3;
/// The size at which an application starts to grow, and how visible it is
const COMING_SCALE: f64 = 0.18;

impl AppMotion {
    fn new(output: &Output, phase: AppPhase) -> Self {
        AppMotion {
            output: output.clone(),
            phase,
            aside: (0.0, None),
            caught: None,
            armed: Glide::new(0.0, 0.0, 0.0, Instant::now()),
            label: None,
            picture: None,
            goes_home: false,
            beside: None,
        }
    }

    fn value(&self, now: Instant) -> f64 {
        match self.phase {
            AppPhase::Following(value) => value,
            AppPhase::Leaving(glide) | AppPhase::Returning(glide) => glide.value(now),
            AppPhase::Closing(distance, _) => distance,
            AppPhase::GoingHome(..) => 0.45,
            AppPhase::Coming(..) => 0.0,
        }
    }

    fn placement(&self, now: Instant) -> Placement {
        let size = self.output.geometry().size.as_logical();
        let mut placement = app_placement(size, self.value(now));
        match self.phase {
            AppPhase::GoingHome(from, glide) => {
                let away = Placement {
                    offset: Point::new(0.0, -0.08 * size.h as f64),
                    scale: HOME_SCALE,
                    alpha: 0.0,
                    ..placement
                };
                return from.towards(&away, glide.value(now));
            }
            AppPhase::Coming(from, glide) => {
                let progress = glide.value(now);
                return Placement {
                    // It is there before it is large.
                    alpha: (progress * 3.0).clamp(0.0, 1.0) as f32,
                    ..from.towards(&placement, progress)
                };
            }
            _ => {}
        }
        placement.scale *= 1.0 - ARMED_SHRINK * self.armed.value(now);
        let (aside, back) = self.aside;
        placement.offset.x += back.map_or(aside, |glide| glide.value(now));
        if let AppPhase::Closing(_, glide) = self.phase {
            placement.offset.y -= glide.value(now) * size.h as f64;
        }
        match &self.caught {
            Some((from, glide)) if !glide.done(now) => from.towards(&placement, glide.value(now)),
            _ => placement,
        }
    }

    /// Whether it moves without the finger.
    fn glides(&self, now: Instant) -> bool {
        let phase = match self.phase {
            AppPhase::Following(_) => false,
            AppPhase::Leaving(glide)
            | AppPhase::Returning(glide)
            | AppPhase::Closing(_, glide)
            | AppPhase::GoingHome(_, glide)
            | AppPhase::Coming(_, glide) => !glide.done(now),
        };
        let runs = |glide: Option<Glide>| glide.is_some_and(|glide| !glide.done(now));
        phase
            || !self.armed.done(now)
            || runs(self.aside.1)
            || runs(self.caught.map(|(_, glide)| glide))
            || runs(self.beside.as_ref().map(|(_, glide)| *glide))
    }
}

/// How much smaller the application gets when letting go closes it
const ARMED_SHRINK: f64 = 0.14;
/// Space above the application when it is dragged up all the way, as a part of the output height.
/// The label is there.
const TOP_SPACE: f64 = 0.13;

/// Where an application is drawn while the finger is at `distance` (part of the output height)
/// from the bottom edge: it gets smaller, its lower edge stays below the finger until it has
/// reached the top, and all of it stays on the output.
fn app_placement(output_size: Size<i32, Logical>, distance: f64) -> Placement {
    let (w, h) = (output_size.w as f64, output_size.h as f64);
    let distance = distance.clamp(0.0, 0.9);
    let scale = 1.0 - 1.1 * distance.min(0.5) - 0.35 * (distance - 0.5).max(0.0);
    let centered = (1.0 - scale) / 2.0;
    let below_finger = 1.0 - scale - distance;
    // From half way up it has almost reached the top and stops following.
    let top = if distance <= 0.5 {
        below_finger
    } else {
        0.05 + (TOP_SPACE - 0.05) * ((distance - 0.5) / 0.2).min(1.0)
    };
    Placement {
        offset: Point::new(0.0, h * (top - centered)),
        center: Point::new(w / 2.0, h / 2.0),
        scale,
        alpha: 1.0,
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
}

/// The value is how far the application on screen is to the right of its place, in pages.
#[derive(Debug, Clone, Copy)]
enum SlidePhase {
    Following(f64),
    Settling(Glide),
}

/// The last frame of an application that is not on screen.
#[derive(Debug)]
pub struct Page {
    /// -1 for the older one on the left, 1 for the newer one on the right, 0 for the one on screen
    pub side: i32,
    pub snapshot: Option<Snapshot>,
    /// Location of the surface, relative to the output
    pub location: Point<f64, Logical>,
    /// Whether it fills the area above the gesture bar
    pub fills_zone: bool,
}

impl Slide {
    fn value(&self, now: Instant) -> f64 {
        match self.phase {
            SlidePhase::Following(value) => value,
            SlidePhase::Settling(glide) => glide.value(now),
        }
    }
}

/// Space between two applications while they move, in logical pixels.
const PAGE_GAP: f64 = 32.0;
/// They get smaller by this much on the way, so that they can be told apart.
const PAGE_SHRINK: f64 = 0.06;

/// Where an application is drawn that is `offset` pages to the right of its place.
fn page_placement(output_size: Size<i32, Logical>, offset: f64) -> Placement {
    let (w, h) = (output_size.w as f64, output_size.h as f64);
    // From the nearest place where one of them fills the screen
    let away = (offset.abs().min((1.0 - offset.abs()).abs()) / 0.2).min(1.0);
    let scale = 1.0 - PAGE_SHRINK * away * away * (3.0 - 2.0 * away);
    Placement {
        offset: Point::new(offset * (w * scale + PAGE_GAP), 0.0),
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
    /// A finger pulls a sheet from the top of this output: how far down it is, as a part of the
    /// output height
    pull: Option<(Output, f64)>,
    app: Option<AppMotion>,
    slide: Option<Slide>,
    back: Option<BackMotion>,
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
        self.back = None;
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Whether another frame is needed.
    pub fn is_animating(&self) -> bool {
        let now = Instant::now();
        self.dirty.swap(false, Ordering::SeqCst)
            || !self.closing.is_empty()
            || self.layers.iter().any(|motion| match motion.phase {
                Phase::Waiting => false,
                Phase::Following(glide) | Phase::Moving(glide) => !glide.done(now),
            })
            || self.app.as_ref().is_some_and(|app| app.glides(now))
            || self.back.as_ref().is_some_and(|back| {
                !back.armed.done(now) || back.leaving.is_some_and(|glide| !glide.done(now))
            })
            || self.slide.as_ref().is_some_and(|slide| match slide.phase {
                SlidePhase::Following(_) => false,
                SlidePhase::Settling(glide) => !glide.done(now),
            })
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
        self.closing.retain(|closing| !closing.glide.done(now));
        let mut arrived = self.layers.len() + self.closing.len() != count;
        if let Some(app) = &self.app {
            let done = match app.phase {
                AppPhase::Following(_) => false,
                AppPhase::Closing(_, glide) if app.goes_home => glide.done(now),
                AppPhase::Leaving(_) | AppPhase::Closing(..) => self.is_covered(&app.output),
                AppPhase::Returning(glide)
                | AppPhase::GoingHome(_, glide)
                | AppPhase::Coming(_, glide) => glide.done(now),
            };
            if done {
                self.app = None;
                arrived = true;
            }
        }
        if self.slide.as_ref().is_some_and(
            |slide| matches!(slide.phase, SlidePhase::Settling(glide) if glide.done(now)),
        ) {
            self.slide = None;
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
        if arrived {
            self.dirty.store(true, Ordering::SeqCst);
        }
        if self.layers.is_empty()
            && self.closing.is_empty()
            && self.app.is_none()
            && self.slide.is_none()
            && self.back.is_none()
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

    /// Count a rendered frame.
    pub fn frame(&self, now: Instant) {
        let moves = |motion: &LayerMotion| !matches!(motion.phase, Phase::Waiting);
        if self.closing.is_empty()
            && self.app.is_none()
            && self.slide.is_none()
            && self.back.is_none()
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
        if !tablet::motion() {
            return;
        }
        if let Some(style) = layer_style(layer.namespace()) {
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
                let pulled = self
                    .pull
                    .as_ref()
                    .map_or(1.0, |(_, distance)| pulled_openness(*distance));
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

    /// Whether a sheet from the top can follow the finger: not if it is already there.
    pub fn can_pull(&self, output: &Output) -> bool {
        !self.has_layer(output, &[Style::FromTop])
    }

    /// The finger that pulls a sheet from the top is `distance` below the edge, as a part of the
    /// output height. The sheet joins in as soon as its client has mapped it.
    pub fn pull(&mut self, output: &Output, distance: f64) {
        self.pull = Some((output.clone(), distance));
        self.dirty.store(true, Ordering::SeqCst);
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
        !self.has_layer(output, &[Style::Grow, Style::Shrink])
    }

    /// The finger that moves the application is `distance` above the bottom edge, as a part of the
    /// output height, and `aside` to the right of where it started.
    pub fn move_app(&mut self, output: &Output, distance: f64, aside: f64) {
        self.slide = None;
        // Close to its place it would only wobble.
        let aside = aside * (distance / 0.15).min(1.0);
        let now = Instant::now();
        let app = self.app.take().filter(|app| app.output == *output);
        let mut app = app.unwrap_or_else(|| AppMotion::new(output, AppPhase::Following(0.0)));
        if !matches!(app.phase, AppPhase::Following(_)) {
            app.caught = Some((app.placement(now), Glide::new(0.0, 1.0, 0.0, now)));
        }
        app.phase = AppPhase::Following(distance);
        app.aside = (aside, None);
        app.picture = None;
        self.app = Some(app);
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The finger rests: show another application beside the one on screen.
    pub fn show_beside(&mut self, page: Page) {
        if let Some(app) = self.app.as_mut().filter(|app| app.beside.is_none()) {
            app.beside = Some((page, Glide::new(0.0, 1.0, 0.0, Instant::now())));
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The windows give way to the home screen. `velocity` is in output heights per second.
    pub fn send_app_home(&mut self, output: &Output, velocity: f64) {
        let now = Instant::now();
        let app = self.app.take().filter(|app| app.output == *output);
        let mut app = app.unwrap_or_else(|| AppMotion::new(output, AppPhase::Following(0.0)));
        app.phase = match app.phase {
            // It is already gone, or its last frame flies off.
            AppPhase::GoingHome(..) => app.phase,
            AppPhase::Closing(distance, glide) if app.picture.is_some() => {
                app.goes_home = true;
                AppPhase::Closing(distance, glide)
            }
            _ => {
                let glide = Glide::new(0.0, 1.0, velocity.clamp(0.0, 4.0), now);
                AppPhase::GoingHome(app.placement(now), glide)
            }
        };
        app.caught = None;
        self.app = Some(app);
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The windows come back from the home screen. They grow from the point `from` on the output.
    pub fn bring_app(&mut self, output: &Output, from: Option<Point<f64, Logical>>) {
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
        let now = Instant::now();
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
        let phase = AppPhase::Coming(start, Glide::new(0.0, 1.0, 0.0, now));
        self.app = Some(AppMotion::new(output, phase));
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Get ready to show that letting go closes the application.
    pub fn prepare_close(&mut self, label: impl FnOnce(&Output) -> CloseLabel) {
        if let Some(app) = self.app.as_mut().filter(|app| app.label.is_none()) {
            app.label = Some(label(&app.output));
        }
    }

    /// Show whether letting go closes the application.
    pub fn arm_close(&mut self, armed: bool) {
        let now = Instant::now();
        if let Some(app) = self.app.as_mut() {
            let (from, velocity) = (app.armed.value(now), app.armed.velocity(now));
            app.armed = Glide::new(from, if armed { 1.0 } else { 0.0 }, velocity, now);
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Let go of the application, which was asked to close.
    pub fn close_app(&mut self, velocity: f64) {
        let now = Instant::now();
        if let Some(app) = self.app.as_mut() {
            let glide = Glide::new(0.0, 1.0, velocity.max(0.0), now);
            app.phase = AppPhase::Closing(app.value(now), glide);
        }
        self.arm_close(false);
    }

    /// Whether the application on screen was sent away to be closed.
    pub fn closes_app(&self, output: &Output) -> bool {
        self.app
            .as_ref()
            .is_some_and(|app| app.output == *output && matches!(app.phase, AppPhase::Closing(..)))
    }

    /// The label that says that letting go closes the application, its center and its alpha.
    pub fn close_label(
        &self,
        output: &Output,
        now: Instant,
    ) -> Option<(&CloseLabel, Point<f64, Logical>, f32)> {
        let app = self.app.as_ref().filter(|app| app.output == *output)?;
        let armed = app.armed.value(now).clamp(0.0, 1.0);
        let size = output.geometry().size.as_logical();
        let center = Point::new(
            size.w as f64 / 2.0,
            // It comes up from the application
            size.h as f64 * TOP_SPACE / 2.0 + 16.0 * (1.0 - armed),
        );
        (armed > 0.0).then_some((app.label.as_ref()?, center, armed as f32))
    }

    /// Let go of the application: it gets out of the way of what opens next, or returns.
    pub fn release_app(&mut self, leave: bool, velocity: f64) {
        let now = Instant::now();
        if let Some(app) = self.app.as_mut() {
            let from = app.value(now);
            app.picture = None;
            app.aside.1 = Some(Glide::new(app.aside.0, 0.0, 0.0, now));
            if !leave && let Some((_, glide)) = app.beside.as_mut() {
                *glide = Glide::new(glide.value(now), 0.0, 0.0, now);
            }
            app.phase = if let AppPhase::Closing(_, glide) = app.phase
                && !leave
            {
                // From above the output it slides back in from there.
                let from = if glide.value(now) > 0.5 { 0.9 } else { from };
                AppPhase::Returning(Glide::new(from, 0.0, velocity, now))
            } else if leave {
                AppPhase::Leaving(Glide::new(from, from.max(0.45), velocity, now))
            } else {
                AppPhase::Returning(Glide::new(from, 0.0, velocity, now))
            };
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Bring the application back if nothing has opened after it was moved away.
    pub fn restore_app(&mut self) {
        if let Some(app) = &self.app
            && matches!(app.phase, AppPhase::Leaving(_) | AppPhase::Closing(..))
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
                self.app = None;
                self.slide = Some(Slide {
                    output: output.clone(),
                    pages: Vec::new(),
                    phase: SlidePhase::Following(offset),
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

    /// Let go. If the application at `side` is on screen now, `left` is the one that was there
    /// before. `velocity` is in pages per second.
    pub fn release_slide(&mut self, left: Option<Page>, velocity: f64) {
        let now = Instant::now();
        if let Some(slide) = self.slide.as_mut() {
            let mut from = slide.value(now);
            if let Some(page) = left {
                from -= page.side as f64;
                slide.pages = vec![page];
            }
            slide.phase = SlidePhase::Settling(Glide::new(from, 0.0, velocity, now));
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The applications beside the one on screen, and where to draw them.
    pub fn pages(
        &self,
        output: &Output,
        now: Instant,
    ) -> impl Iterator<Item = (&Page, Placement)> + '_ {
        let size = output.geometry().size.as_logical();
        let closed = self
            .app
            .as_ref()
            .filter(|app| app.output == *output)
            .and_then(|app| Some((app.picture.as_ref()?, app.placement(now))));
        let beside = self
            .app
            .as_ref()
            .filter(|app| app.output == *output)
            .and_then(|app| {
                let (page, glide) = app.beside.as_ref()?;
                let mut placement = app.placement(now);
                // It comes in from outside.
                let away = (1.0 - glide.value(now)) * 0.3 * size.w as f64;
                placement.offset.x += page.side as f64
                    * (size.w as f64 * placement.scale + PAGE_GAP * placement.scale + away);
                Some((page, placement))
            });
        self.slide
            .as_ref()
            .filter(|slide| slide.output == *output)
            .into_iter()
            .flat_map(move |slide| {
                let offset = slide.value(now);
                slide.pages.iter().map(move |page| {
                    // All of them have the same size, so the one on screen decides about it.
                    let mut placement = page_placement(size, offset);
                    placement.offset.x +=
                        page.side as f64 * (size.w as f64 * placement.scale + PAGE_GAP);
                    (page, placement)
                })
            })
            .chain(closed)
            .chain(beside)
    }

    /// Where to draw the windows on `output` while a finger moves them.
    pub fn app_placement(&self, output: &Output, now: Instant) -> Option<Placement> {
        if let Some(slide) = self.slide.as_ref().filter(|slide| slide.output == *output) {
            let size = output.geometry().size.as_logical();
            return Some(page_placement(size, slide.value(now)));
        }
        let app = self.app.as_ref().filter(|app| app.output == *output)?;
        let mut placement = app.placement(now);
        if app.picture.is_some() {
            // The other windows of the workspace wait out of sight for the home screen.
            placement.offset.y -= output.geometry().size.h as f64;
        }
        Some(placement)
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
    }

    /// Must be called while the surface is still in the layer map of `output`.
    pub fn layer_destroyed(&mut self, layer: &LayerSurface, output: &Output) {
        let motion = self
            .layers
            .iter()
            .position(|motion| motion.layer == *layer)
            .map(|idx| self.layers.swap_remove(idx));
        if !tablet::motion() {
            return;
        }
        let now = Instant::now();
        let (openness, velocity) = match motion {
            None => (1.0, 0.0),
            Some(motion) if matches!(motion.phase, Phase::Waiting) => return,
            Some(motion) => self.openness(&motion, now),
        };
        let Some(style) = layer_style(layer.namespace()) else {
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
        });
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
        if self.closes_app(output) {
            if let Some(app) = self.app.as_mut() {
                // It may still be on its way off the output, and what is below it must not show.
                app.picture = Some(Page {
                    side: 0,
                    snapshot: Snapshot::of_hidden(surface),
                    location: location.to_f64(),
                    fills_zone: false,
                });
            }
            return;
        }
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
            let overview = self.overview_openness(output, now);
            return (overview > 0.0).then(|| Style::Grow.placement(geometry, 1.0 - overview));
        }
        let motion = self.layers.iter().find(|motion| motion.layer == *layer)?;
        let (openness, _) = self.openness(motion, now);
        Some(motion.style.placement(geometry, openness))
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
                let placement = closing
                    .style
                    .placement(closing.geometry, closing.glide.value(now));
                (&closing.snapshot, closing.location, placement)
            })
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
    fn app_stays_below_the_finger() {
        let size = Size::new(1280, 800);
        assert_eq!(
            app_placement(size, 0.0),
            Placement {
                center: Point::new(640.0, 400.0),
                ..Placement::REST
            }
        );
        for distance in [0.1, 0.3, 0.5] {
            let app = app_placement(size, distance);
            let bottom = app.center.y + 400.0 * app.scale + app.offset.y;
            assert!((bottom - 800.0 * (1.0 - distance)).abs() < 1e-6);
            assert!(app.center.y - 400.0 * app.scale + app.offset.y >= 0.0);
        }
        // Higher up it makes room for the label, and does not jump on the way.
        let top = |distance| {
            let app = app_placement(size, distance);
            app.center.y - 400.0 * app.scale + app.offset.y
        };
        assert!((top(0.5) - top(0.501)).abs() < 1.0);
        assert!((top(0.7) - 800.0 * TOP_SPACE).abs() < 1e-6);
        assert!((top(0.7) - top(0.95)).abs() < 1e-6);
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
            let left = page.offset.x - (1280.0 * page.scale + PAGE_GAP);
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
