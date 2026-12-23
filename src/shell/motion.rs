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
    shell::tablet,
    utils::quirks::WORKSPACE_OVERVIEW_NAMESPACE,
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
#[derive(Debug)]
pub struct Snapshot(Vec<SnapshotSurface>);

#[derive(Debug)]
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
    Moving(Glide),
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
    /// One more frame is needed to show the final state
    dirty: AtomicBool,
    stats: Mutex<Option<Stats>>,
}

impl Motion {
    pub fn clear(&mut self) {
        self.layers.clear();
        self.closing.clear();
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Whether another frame is needed.
    pub fn is_animating(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
            || !self.closing.is_empty()
            || self
                .layers
                .iter()
                .any(|motion| matches!(motion.phase, Phase::Moving(_)))
    }

    /// Forget what has arrived. Returns `true` if a surface with an exclusive zone has arrived and
    /// the windows can now be resized below it.
    pub fn update(&mut self, now: Instant) -> bool {
        let count = self.layers.len() + self.closing.len();
        let mut zone_changed = false;
        self.layers.retain(|motion| {
            let keep = motion.layer.alive()
                && !matches!(motion.phase, Phase::Moving(glide) if glide.done(now));
            zone_changed |= !keep && motion.style == Style::FromBottom;
            keep
        });
        self.closing.retain(|closing| !closing.glide.done(now));
        if self.layers.len() + self.closing.len() != count {
            self.dirty.store(true, Ordering::SeqCst);
        }
        if self.layers.is_empty()
            && self.closing.is_empty()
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
        let moves = |motion: &LayerMotion| matches!(motion.phase, Phase::Moving(_));
        if self.closing.is_empty() && !self.layers.iter().any(moves) {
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
        motion.phase = Phase::Moving(Glide::new(from, 1.0, velocity, now));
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
        let (openness, velocity) = match motion.map(|motion| motion.phase) {
            None => (1.0, 0.0),
            Some(Phase::Waiting) => return,
            Some(Phase::Moving(glide)) => (glide.value(now), glide.velocity(now)),
        };
        let Some(style) = layer_style(layer.namespace()) else {
            return;
        };
        let Some(geometry) = layer_map_for_output(output).layer_geometry(layer) else {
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
        geometry: Rectangle<i32, Logical>,
        now: Instant,
    ) -> Option<Placement> {
        let motion = self.layers.iter().find(|motion| motion.layer == *layer)?;
        let openness = match motion.phase {
            Phase::Waiting => 0.0,
            Phase::Moving(glide) => glide.value(now),
        };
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
