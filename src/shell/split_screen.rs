// SPDX-License-Identifier: GPL-3.0-only

//! Two applications side by side in tablet mode, or one above the other in portrait.
//!
//! They are the two windows in the tiling layer of a workspace of their own. This ends when one of
//! them goes away, or when the divider between them is moved to an edge.
//!
//! While the divider moves, the last frames of both follow it. The windows get their new size once,
//! when the finger is gone: resizing them all the time is more than most of them can keep up with.

use super::{
    CosmicSurface, ModalBehavior, Shell, Workspace, WorkspaceHandle,
    element::CosmicMapped,
    focus::{FocusTarget, target::KeyboardFocusTarget},
    layout::tiling::DIVIDER_WIDTH,
    motion::{Glide, Page, Picture},
    recents::Value,
    tablet,
};
use crate::{
    state::{Common, State},
    utils::prelude::*,
    wayland::protocols::workspace::WorkspaceUpdateGuard,
};
use calloop::LoopHandle;
use cosmic_settings_config::shortcuts::action::{Direction, Orientation};
use smithay::{
    input::Seat,
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, Size},
};
use std::time::{Duration, Instant};

/// How wide the divider is for a finger, with what is beside it
const TOUCH_WIDTH: f64 = 44.0;
/// How far beside the divider a finger can take it at least
const REACH: f64 = 16.0;
/// Where the divider comes to rest, as a part of the output
const STOPS: [f64; 3] = [1.0 / 3.0, 0.5, 2.0 / 3.0];
/// Nearer to the edge than this the smaller application goes away.
const DISMISS: f64 = 0.18;
/// The way the divider would go on after it is let go, in seconds
const MOMENTUM: f64 = 0.15;
/// How long the windows have to draw with their new size
pub const RESIZE_TIMEOUT: Duration = Duration::from_millis(600);

/// Where a finger takes the divider. The gap between the windows can be of any size.
fn touch_area(mut divider: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
    let reach = |thickness: f64| ((TOUCH_WIDTH - thickness) / 2.0).max(REACH);
    let reach = match divider.size.w < divider.size.h {
        true => Point::new(reach(divider.size.w), 0.0),
        false => Point::new(0.0, reach(divider.size.h)),
    };
    divider.loc -= reach;
    divider.size += (2.0 * reach.x, 2.0 * reach.y).into();
    divider
}

/// The space between two rectangles that are beside or above each other
pub fn between(a: Rectangle<f64, Logical>, b: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
    let (a, b) = match (a.loc.x, a.loc.y) <= (b.loc.x, b.loc.y) {
        true => (a, b),
        false => (b, a),
    };
    let (right, bottom) = (a.loc.x + a.size.w, a.loc.y + a.size.h);
    if b.loc.x >= right {
        let size = Size::new(b.loc.x - right, a.size.h);
        Rectangle::new(Point::new(right, a.loc.y), size)
    } else {
        let size = Size::new(a.size.w, (b.loc.y - bottom).max(0.0));
        Rectangle::new(Point::new(a.loc.x, bottom), size)
    }
}

/// Where the divider goes when it is let go at `at` and moves with `velocity`, both as a part of
/// the output. 0 and 1 are the edges.
fn settle(at: f64, velocity: f64) -> f64 {
    let ahead = at + velocity * MOMENTUM;
    if ahead < DISMISS {
        0.0
    } else if ahead > 1.0 - DISMISS {
        1.0
    } else {
        let distance = |stop: &f64| (ahead - stop).abs();
        (STOPS.into_iter())
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .unwrap_or(0.5)
    }
}

/// Side by side, or one above the other, whichever leaves them the better shape
fn is_wide(output: &Output) -> bool {
    let size = output.geometry().size;
    size.w >= size.h
}

/// The divider while it moves, and the last frames of the applications beside it
#[derive(Debug)]
pub struct DividerMotion {
    pub output: Output,
    /// With the place they had
    pictures: [Picture; 2],
    windows: [CosmicMapped; 2],
    zone: Rectangle<f64, Logical>,
    wide: bool,
    /// Its middle, in pixels from the left or upper edge of the output
    position: Value,
    /// When it was let go
    released: Option<Instant>,
    ids: [smithay::backend::renderer::element::Id; 2],
}

impl DividerMotion {
    fn page_size(&self) -> f64 {
        match self.wide {
            true => self.zone.size.w,
            false => self.zone.size.h,
        }
    }

    pub fn glides(&self, now: Instant) -> bool {
        self.position.glides(now)
    }

    /// The windows have their new size, or will not get it in time.
    pub fn is_over(&self, now: Instant) -> bool {
        let Some(released) = self.released.filter(|_| !self.glides(now)) else {
            return false;
        };
        let ready = |mapped: &CosmicMapped| !mapped.alive() || mapped.latest_size_committed();
        self.windows.iter().all(ready) || now.duration_since(released) > RESIZE_TIMEOUT
    }

    pub fn is_held(&self) -> bool {
        self.released.is_none()
    }

    /// Both applications with the divider where it is now
    pub fn page(&self, now: Instant) -> Page {
        let zone = self.zone;
        let half = DIVIDER_WIDTH as f64 / 2.0;
        let position = self.position.get(now);
        let place = |second: bool| {
            let start = if self.wide { zone.loc.x } else { zone.loc.y };
            let (from, to) = match second {
                false => (start, position - half),
                true => (position + half, start + self.page_size()),
            };
            let length = (to - from).max(0.0);
            match self.wide {
                true => Rectangle::new((from, zone.loc.y).into(), (length, zone.size.h).into()),
                false => Rectangle::new((zone.loc.x, from).into(), (zone.size.w, length).into()),
            }
        };
        let pictures = (self.pictures.iter().zip([false, true]))
            .map(|(picture, second)| {
                let geometry = place(second);
                Picture {
                    snapshot: picture.snapshot.clone(),
                    location: geometry.loc + (picture.location - picture.geometry.loc),
                    geometry,
                    id: picture.id.clone(),
                }
            })
            .collect();
        Page {
            side: 0,
            pictures,
            geometry: zone,
            dialogs: Vec::new(),
            fills_zone: true,
            ids: self.ids.clone(),
        }
    }
}

/// Two applications that were side by side until one of them went to fullscreen
#[derive(Debug)]
pub struct Before {
    fullscreen: CosmicSurface,
    windows: [CosmicSurface; 2],
    /// The part of the first one
    share: f64,
}

impl Workspace {
    pub fn is_split_screen(&self) -> bool {
        self.tiling_layer.split_screen
    }

    /// The two applications, the left or upper one first
    fn split_tiles(&self) -> Option<[(CosmicMapped, Rectangle<i32, Local>); 2]> {
        if !self.is_split_screen() {
            return None;
        }
        let mut tiles = (self.tiling_layer.mapped())
            .filter_map(|(mapped, _)| Some((mapped.clone(), self.element_geometry(mapped)?)))
            .collect::<Vec<_>>();
        tiles.sort_by_key(|(_, geometry)| (geometry.loc.x, geometry.loc.y));
        tiles.try_into().ok()
    }

    /// The space between two applications that share the output, and that of all of it
    pub fn divider(&self) -> Option<(Rectangle<f64, Logical>, Rectangle<f64, Logical>)> {
        if self.floating_layer.covers_below() {
            return None;
        }
        let [(_, a), (_, b)] = self.split_tiles()?;
        let divider = between(a.as_logical().to_f64(), b.as_logical().to_f64());
        Some((divider, a.merge(b).as_logical().to_f64()))
    }
}

impl Shell {
    fn split_screen_of(&self, window: &CosmicSurface) -> Option<(&Workspace, [CosmicSurface; 2])> {
        (self.workspaces.spaces())
            .filter_map(|workspace| Some((workspace, workspace.split_tiles()?)))
            .map(|(workspace, tiles)| (workspace, tiles.map(|(mapped, _)| mapped.active_window())))
            .find(|(_, windows)| windows.contains(window))
    }

    /// The application that shares the output with `window`
    pub fn split_partner(&self, window: &CosmicSurface) -> Option<CosmicSurface> {
        let (_, windows) = self.split_screen_of(window)?;
        windows.into_iter().find(|other| other != window)
    }

    /// Of two that share the output, whether `window` is the one that was not used last. The other
    /// one stands for both.
    pub fn is_second_of_split(&self, window: &CosmicSurface, seat: &Seat<State>) -> bool {
        let Some((workspace, windows)) = self.split_screen_of(window) else {
            return false;
        };
        let last = (workspace.focus_stack.get(seat).iter())
            .map(|target| match target {
                FocusTarget::Window(mapped) => self.main_window(&mapped.active_window()),
                FocusTarget::Fullscreen(surface) => self.main_window(surface),
            })
            .find(|window| windows.contains(window));
        last.as_ref().unwrap_or(&windows[0]) != window
    }

    /// `mapped` goes to fullscreen, for a video for example. Afterwards both are side by side again.
    pub fn remember_split_screen(&mut self, mapped: &CosmicMapped) {
        let Some(workspace) = self.space_for(mapped).filter(|w| w.is_split_screen()) else {
            return;
        };
        let (Some(tiles), Some((divider, zone))) = (workspace.split_tiles(), workspace.divider())
        else {
            return;
        };
        let middle = divider.loc + divider.size.downscale(2.0).to_point();
        let share = match is_wide(workspace.output()) {
            true => (middle.x - zone.loc.x) / zone.size.w,
            false => (middle.y - zone.loc.y) / zone.size.h,
        };
        self.split_before_fullscreen = Some(Before {
            fullscreen: mapped.active_window(),
            windows: tiles.map(|(mapped, _)| mapped.active_window()),
            share,
        });
    }

    /// Side by side again after one of them was in fullscreen, unless they are used otherwise by now
    fn restore_split_screen(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        let is_fullscreen = |before: &Before| {
            (self.workspaces.spaces())
                .flat_map(|workspace| workspace.get_fullscreen_surfaces())
                .any(|fullscreen| fullscreen.surface == before.fullscreen)
        };
        if self
            .split_before_fullscreen
            .as_ref()
            .is_none_or(is_fullscreen)
        {
            return;
        }
        let Some(Before {
            fullscreen,
            windows: [first, second],
            share,
        }) = self.split_before_fullscreen.take()
        else {
            return;
        };
        let is_usable = [&first, &second].into_iter().all(|window| {
            window.alive()
                && self.split_screen_of(window).is_none()
                && (self.element_for_surface(window)).is_some_and(|mapped| !mapped.is_minimized())
        });
        let output = (self.element_for_surface(&fullscreen).cloned())
            .and_then(|mapped| self.space_for(&mapped))
            .filter(|workspace| {
                (self.active_space(&workspace.output)).is_some_and(|w| w.handle == workspace.handle)
            })
            .map(|workspace| workspace.output.clone());
        let Some(output) = output.filter(|_| tablet::mode() && is_usable) else {
            return;
        };
        self.start_split_screen(&output, [&first, &second], workspace_state, loop_handle);
        if let Some(workspace) = self.active_space_mut(&output)
            && let Some((_, zone)) = workspace.divider()
        {
            let position = match is_wide(&output) {
                true => zone.loc.x + zone.size.w * share,
                false => zone.loc.y + zone.size.h * share,
            };
            workspace.tiling_layer.split_at(position.round() as i32);
        }
    }

    fn empty_workspace(&self, output: &Output) -> Option<WorkspaceHandle> {
        let set = self.workspaces.sets.get(output)?;
        let empty = set.workspaces.iter().rfind(|w| w.is_empty())?;
        Some(empty.handle)
    }

    /// Another application opens on the workspace `handle`, or on the active one. If there are two
    /// already, it gets a workspace of its own.
    pub fn beside_split_screen(
        &mut self,
        handle: Option<WorkspaceHandle>,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<WorkspaceHandle> {
        let active = self.active_space(output).map(|workspace| workspace.handle);
        let target = handle.or(active);
        let is_split = (self.workspaces.spaces())
            .any(|workspace| Some(workspace.handle) == target && workspace.is_split_screen());
        if !tablet::mode() || !is_split {
            return handle;
        }
        let Some(empty) = self.empty_workspace(output) else {
            return handle;
        };
        if target == active {
            self.activate_at_once(output, &empty, workspace_state);
        }
        Some(empty)
    }

    /// Show two applications side by side. Returns the one to focus, or `None` if that is not
    /// possible.
    fn start_split_screen(
        &mut self,
        output: &Output,
        [first, second]: [&CosmicSurface; 2],
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget> {
        for window in [first, second] {
            if let Some((workspace, _)) = self.split_screen_of(window) {
                let handle = workspace.handle;
                self.end_split_screen(&handle, None, workspace_state, loop_handle);
            }
            let _ = self.unfullscreen_request(window, loop_handle, ModalBehavior::Ignore);
        }
        let elements = [
            self.element_for_surface(first)?.clone(),
            self.element_for_surface(second)?.clone(),
        ];
        if elements[0] == elements[1] {
            return None;
        }

        // Other windows of the workspace would be in front of them, so they get one of their own.
        let active = self.active_space(output)?;
        let is_alone = (active.mapped())
            .all(|mapped| elements.contains(mapped) || !tablet::is_app(&mapped.active_window()));
        let target = match is_alone {
            true => active.handle,
            false => self.empty_workspace(output)?,
        };
        for mapped in &elements {
            let from = self.space_for(mapped)?.handle;
            if from != target {
                let _ =
                    self.move_element(None, mapped, &from, &target, false, None, workspace_state);
            }
        }

        let workspace = self.workspaces.space_for_handle_mut(&target)?;
        workspace.tiling_layer.split_screen = true;
        workspace.tiling_enabled = true;
        let direction = match is_wide(output) {
            // Where the first one goes to make room
            true => Direction::Left,
            false => Direction::Up,
        };
        for mapped in &elements {
            let _ = workspace.unmaximize_request(mapped);
            let _ = workspace.tiling_layer.unmap(mapped, None);
            let _ = workspace.floating_layer.unmap(mapped, None);
        }
        for mapped in &elements {
            workspace.tiling_layer.map(
                mapped.clone(),
                None::<std::iter::Empty<&FocusTarget>>,
                Some(direction),
            );
        }
        self.activate_at_once(output, &target, workspace_state);
        let [first, _] = elements;
        Some(KeyboardFocusTarget::Element(first))
    }

    /// Both applications fill the output again, `front` or the last used one above the other.
    fn end_split_screen(
        &mut self,
        handle: &WorkspaceHandle,
        front: Option<&CosmicMapped>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        let seat = self.seats.last_active().clone();
        let Some(workspace) = self.workspaces.space_for_handle_mut(handle) else {
            return;
        };
        if !workspace.is_split_screen() {
            return;
        }
        workspace.tiling_layer.split_screen = false;
        let mut tiles = (workspace.tiling_layer.mapped())
            .map(|(mapped, _)| mapped.clone())
            .collect::<Vec<_>>();
        workspace.set_tiling(false, &seat, workspace_state);
        let last = (workspace.focus_stack.get(&seat).iter())
            .find_map(|target| match target {
                FocusTarget::Window(mapped) => tiles.iter().find(|tile| *tile == mapped),
                FocusTarget::Fullscreen(_) => None,
            })
            .cloned();
        let front = front.cloned().or(last);
        // The last one ends up in front.
        tiles.sort_by_key(|mapped| front.as_ref() == Some(mapped));
        for mapped in tiles {
            self.maximize_request(&mapped, &seat, false, loop_handle, ModalBehavior::Ignore);
        }
    }

    pub fn end_all_split_screens(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        let handles = (self.workspaces.spaces())
            .filter(|workspace| workspace.is_split_screen())
            .map(|workspace| workspace.handle)
            .collect::<Vec<_>>();
        for handle in handles {
            self.end_split_screen(&handle, None, workspace_state, loop_handle);
        }
    }

    /// The divider of `output` with the last frames of the applications beside it, which it takes
    /// along from now on
    fn divider_motion(&self, output: &Output) -> Option<DividerMotion> {
        let workspace = self.active_space(output)?;
        let [(first, _), (second, _)] = workspace.split_tiles()?;
        let page = self.page(&first.active_window(), output, 0)?;
        let divider = page.divider()?;
        let wide = is_wide(output);
        let middle = divider.loc + divider.size.downscale(2.0).to_point();
        Some(DividerMotion {
            output: output.clone(),
            pictures: page.pictures.try_into().ok()?,
            windows: [first, second],
            zone: page.geometry,
            wide,
            position: Value::Held(if wide { middle.x } else { middle.y }),
            released: None,
            ids: page.ids,
        })
    }

    /// Whether a finger there means the divider. That is a bit more than what is visible of it.
    fn is_on_divider(&self, output: &Output, point: Point<f64, Logical>) -> bool {
        if self.session_lock.is_some()
            || self.hides_windows(output)
            || self.motion.moves_app(output)
        {
            return false;
        }
        let Some(workspace) = self.active_space(output) else {
            return false;
        };
        let seat = self.seats.last_active();
        if workspace.get_fullscreen(seat).is_some() {
            return false;
        }
        workspace
            .divider()
            .is_some_and(|(divider, _)| touch_area(divider).contains(point))
    }
}

impl Common {
    /// End it if one of the two is gone, turn it with the output, and bring it back after fullscreen.
    pub fn refresh_split_screen(&mut self) {
        if self.shell.read().split_before_fullscreen.is_some() {
            self.shell
                .write()
                .restore_split_screen(&mut self.workspace_state.update(), &self.event_loop_handle);
        }
        let shell = self.shell.read();
        let split = (shell.workspaces.spaces())
            .filter(|workspace| workspace.is_split_screen())
            .map(|workspace| {
                let divider = workspace.divider().map(|(divider, _)| divider);
                let is_wide = is_wide(workspace.output());
                let turned = divider.map(|d| (d.size.w < d.size.h) != is_wide);
                (workspace.handle, turned, is_wide)
            })
            .filter(|(_, turned, _)| *turned != Some(false))
            .collect::<Vec<_>>();
        drop(shell);
        if split.is_empty() {
            return;
        }
        let mut shell = self.shell.write();
        for (handle, turned, is_wide) in split {
            if turned.is_none() {
                shell.end_split_screen(
                    &handle,
                    None,
                    &mut self.workspace_state.update(),
                    &self.event_loop_handle,
                );
                continue;
            }
            let seat = shell.seats.last_active().clone();
            if let Some(workspace) = shell.workspaces.space_for_handle_mut(&handle) {
                let orientation = match is_wide {
                    true => Orientation::Vertical,
                    false => Orientation::Horizontal,
                };
                (workspace.tiling_layer).update_orientation(Some(orientation), &seat);
            }
        }
    }
}

/// The finger or the pressed mouse button on the divider
#[derive(Debug)]
pub struct DividerTouch {
    output: Output,
    /// `None` for the mouse
    slot: Option<smithay::backend::input::TouchSlot>,
    /// From the finger to the middle of the divider
    offset: f64,
    /// Where it was, and how fast in pixels per second
    last: (Instant, f64),
    velocity: f64,
}

impl DividerTouch {
    fn moved(&mut self, position: f64) {
        let now = Instant::now();
        let dt = now.duration_since(self.last.0).as_secs_f64();
        if dt > 0.002 {
            let speed = (position - self.last.1) / dt;
            self.velocity += (speed - self.velocity) * (dt / 0.03).min(1.0);
            self.last = (now, position);
        }
    }
}

impl State {
    /// Show the application on screen and the last used one side by side, or end that.
    pub fn toggle_split_screen(&mut self, seat: &Seat<State>) {
        if !tablet::mode() {
            return;
        }
        let output = seat.active_output();
        let shell = self.common.shell.read();
        let Some(workspace) = shell.active_space(&output) else {
            return;
        };
        let split = workspace.is_split_screen().then_some(workspace.handle);
        let current = shell.app_on(workspace, seat);
        let (older, newer) = shell.quick_switch_neighbours(&output, seat);
        drop(shell);
        if let Some(handle) = split {
            self.common.shell.write().end_split_screen(
                &handle,
                None,
                &mut self.common.workspace_state.update(),
                &self.common.event_loop_handle,
            );
            self.backend.schedule_render(&output);
        } else if let (Some(first), Some(second)) = (current, older.or(newer)) {
            self.split_screen(seat, &output, [&first, &second]);
        }
    }

    /// The two applications on the card in the middle of the overview fill the output again, and get
    /// a card each.
    pub fn separate_recents(&mut self, output: &Output) {
        let mut shell = self.common.shell.write();
        let Some(window) = (shell.motion.recents_on(output))
            .and_then(|recents| recents.middle_window())
            .cloned()
        else {
            return;
        };
        let handle = (shell.split_screen_of(&window)).map(|(workspace, _)| workspace.handle);
        if let Some(handle) = handle {
            let front = shell.element_for_surface(&window).cloned();
            shell.end_split_screen(
                &handle,
                front.as_ref(),
                &mut self.common.workspace_state.update(),
                &self.common.event_loop_handle,
            );
        }
        if let Some(recents) = shell.motion.open_recents(output) {
            recents.separate(&window, Instant::now());
        }
        shell.motion.redraw();
        drop(shell);
        self.backend.schedule_render(output);
    }

    /// Show two applications side by side, the first one on the left.
    pub fn split_screen(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        windows: [&CosmicSurface; 2],
    ) {
        let mut shell = self.common.shell.write();
        let focus = shell.start_split_screen(
            output,
            windows,
            &mut self.common.workspace_state.update(),
            &self.common.event_loop_handle,
        );
        if focus.is_none() {
            return;
        }
        if tablet::motion() {
            if shell.motion.has_open_recents(output) {
                let page = shell.page(windows[0], output, 0);
                if let (Some(recents), Some(page)) = (shell.motion.open_recents(output), page) {
                    recents.pair(windows, page, Instant::now());
                }
            } else if let Some(mut divider) = shell.divider_motion(output) {
                // The second one comes in from the side.
                let now = Instant::now();
                let end = divider.position.get(now);
                let zone = divider.zone;
                let start = if divider.wide { zone.loc.x } else { zone.loc.y };
                let start = start + divider.page_size();
                divider.position = Value::Gliding(Glide::new(start, end, 0.0, now));
                divider.released = Some(now);
                shell.motion.divider = Some(divider);
            }
            shell.motion.redraw();
        }
        drop(shell);
        Shell::set_focus(self, focus.as_ref(), seat, None, false);
        self.refresh_sight();
        self.backend.schedule_render(output);
    }

    /// Offer a press to the divider. Returns `true` if it belongs to it.
    pub fn divider_down(
        &mut self,
        output: &Output,
        position: Point<f64, Global>,
        slot: Option<smithay::backend::input::TouchSlot>,
    ) -> bool {
        if !tablet::mode() {
            return false;
        }
        if let Some(touch) = &self.common.divider_touch {
            if touch.slot != slot {
                return false;
            }
            // It was never seen to be lifted.
            self.divider_up(slot, true);
        }
        let point = (position - output.geometry().loc.to_f64()).as_logical();
        let mut shell = self.common.shell.write();
        if !shell.is_on_divider(output, point) || crate::input::recents::is_covered(output, point) {
            return false;
        }
        // It may still be moving.
        let now = Instant::now();
        let motion = shell.motion.divider.take();
        let mut divider = match motion.filter(|divider| divider.output == *output) {
            Some(divider) => divider,
            None => match shell.divider_motion(output) {
                Some(divider) => divider,
                None => return false,
            },
        };
        let middle = divider.position.get(now);
        divider.position = Value::Held(middle);
        divider.released = None;
        let at = if divider.wide { point.x } else { point.y };
        shell.motion.divider = Some(divider);
        shell.motion.redraw();
        drop(shell);
        self.common.divider_touch = Some(DividerTouch {
            output: output.clone(),
            slot,
            offset: middle - at,
            last: (now, middle),
            velocity: 0.0,
        });
        self.backend.schedule_render(output);
        true
    }

    /// Returns `true` if the motion belongs to the divider.
    pub fn divider_motion(
        &mut self,
        position: Point<f64, Global>,
        slot: Option<smithay::backend::input::TouchSlot>,
    ) -> bool {
        let Some(touch) = (self.common.divider_touch.as_mut()).filter(|t| t.slot == slot) else {
            return false;
        };
        let point = position - touch.output.geometry().loc.to_f64();
        let mut shell = self.common.shell.write();
        if let Some(divider) = &mut shell.motion.divider {
            let at = if divider.wide { point.x } else { point.y } + touch.offset;
            let start = if divider.wide {
                divider.zone.loc.x
            } else {
                divider.zone.loc.y
            };
            let at = at.clamp(start, start + divider.page_size());
            touch.moved(at);
            divider.position = Value::Held(at);
        }
        shell.motion.redraw();
        drop(shell);
        self.backend.schedule_render(&touch.output);
        true
    }

    pub fn divider_cancel(&mut self) {
        if let Some(slot) = self.common.divider_touch.as_ref().map(|touch| touch.slot) {
            self.divider_up(slot, true);
        }
    }

    /// Returns `true` if the release belongs to the divider.
    pub fn divider_up(
        &mut self,
        slot: Option<smithay::backend::input::TouchSlot>,
        cancelled: bool,
    ) -> bool {
        let Some(touch) = (self.common.divider_touch).take_if(|touch| touch.slot == slot) else {
            return false;
        };
        let now = Instant::now();
        let output = touch.output;
        let mut shell = self.common.shell.write();
        // It has rested since the last motion.
        let rested = now.duration_since(touch.last.0) > Duration::from_millis(60);
        let velocity = if rested || cancelled {
            0.0
        } else {
            touch.velocity
        };
        let Some(divider) = &mut shell.motion.divider else {
            return true;
        };
        let size = divider.page_size();
        let start = if divider.wide {
            divider.zone.loc.x
        } else {
            divider.zone.loc.y
        };
        let at = divider.position.get(now);
        let mut stop = settle((at - start) / size, velocity / size);
        if cancelled {
            stop = stop.clamp(STOPS[0], STOPS[2]);
        }
        let to = start + stop * size;
        divider.position = Value::Gliding(Glide::new(at, to, velocity.clamp(-3000.0, 3000.0), now));
        divider.released = Some(now);
        let stays = match stop {
            0.0 => Some(divider.windows[1].clone()),
            1.0 => Some(divider.windows[0].clone()),
            _ => None,
        };
        let handle = shell
            .active_space(&output)
            .map(|workspace| workspace.handle);
        let mut focus = None;
        if let Some(handle) = handle {
            if let Some(stays) = stays {
                shell.end_split_screen(
                    &handle,
                    Some(&stays),
                    &mut self.common.workspace_state.update(),
                    &self.common.event_loop_handle,
                );
                focus = Some(KeyboardFocusTarget::Element(stays));
            } else if let Some(workspace) = shell.workspaces.space_for_handle_mut(&handle) {
                workspace.tiling_layer.split_at(to.round() as i32);
            }
        }
        shell.motion.redraw();
        let seat = shell.seats.last_active().clone();
        drop(shell);
        if focus.is_some() {
            Shell::set_focus(self, focus.as_ref(), &seat, None, false);
        }
        self.backend.schedule_render(&output);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_divider_stops_or_dismisses() {
        assert_eq!(settle(0.52, 0.0), 0.5);
        assert_eq!(settle(0.4, 0.0), 1.0 / 3.0);
        assert_eq!(settle(0.6, 0.0), 2.0 / 3.0);
        // A flick goes to the next stop.
        assert_eq!(settle(0.52, 1.0), 2.0 / 3.0);
        assert_eq!(settle(0.1, 0.0), 0.0);
        assert_eq!(settle(0.9, 0.0), 1.0);
        assert_eq!(settle(0.7, 2.0), 1.0);
    }

    #[test]
    fn a_finger_can_take_the_divider() {
        let rect = |x, y, w, h| Rectangle::<f64, Logical>::new((x, y).into(), (w, h).into());
        assert_eq!(
            touch_area(rect(636., 0., 8., 780.)),
            rect(618., 0., 44., 780.)
        );
        assert_eq!(
            touch_area(rect(0., 640., 800., 0.)),
            rect(0., 618., 800., 44.)
        );
        // One that is wide itself still has something beside it.
        assert_eq!(
            touch_area(rect(630., 0., 20., 780.)),
            rect(614., 0., 52., 780.)
        );
    }

    #[test]
    fn the_space_between() {
        let rect = |x, y, w, h| Rectangle::<f64, Logical>::new((x, y).into(), (w, h).into());
        let (a, b) = (rect(0., 0., 632., 780.), rect(648., 0., 632., 780.));
        assert_eq!(between(a, b), rect(632., 0., 16., 780.));
        assert_eq!(between(b, a), rect(632., 0., 16., 780.));
        let (a, b) = (rect(0., 0., 800., 622.), rect(0., 638., 800., 622.));
        assert_eq!(between(a, b), rect(0., 622., 800., 16.));
    }
}
