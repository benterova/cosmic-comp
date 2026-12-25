// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    shell::{grabs::SeatMoveGrabState, tablet},
    state::ClientState,
    utils::prelude::*,
};
use calloop::Interest;
use smithay::{
    backend::{
        input::InputTime,
        renderer::{
            element::{Kind, surface::KindEvaluation},
            utils::{on_commit_buffer_handler, with_renderer_surface_state},
        },
    },
    desktop::{LayerSurface, PopupKind, WindowSurfaceType, layer_map_for_output},
    reexports::wayland_server::{Client, Resource, protocol::wl_surface::WlSurface},
    utils::{Clock, Logical, Monotonic, SERIAL_COUNTER, Size, Time},
    wayland::{
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
            SurfaceAttributes, SurfaceData, TraversalAction, add_blocker, add_post_commit_hook,
            add_pre_commit_hook, get_role, with_states, with_surface_tree_downward,
        },
        dmabuf::get_dmabuf,
        drm_syncobj::DrmSyncobjCachedState,
        seat::WaylandFocus,
        shell::{
            wlr_layer::LayerSurfaceAttributes,
            xdg::{
                ToplevelSurface, XDG_POPUP_ROLE, XdgPopupSurfaceRoleAttributes,
                XdgToplevelSurfaceRoleAttributes,
            },
        },
    },
    xwayland::XWaylandClientData,
};
use std::{collections::VecDeque, sync::Mutex, time::Duration};

fn toplevel_ensure_initial_configure(
    toplevel: &ToplevelSurface,
    size: Option<Size<i32, Logical>>,
) -> bool {
    // send the initial configure if relevant
    let initial_configure_sent = with_states(toplevel.wl_surface(), |states| {
        states
            .data_map
            .get::<Mutex<XdgToplevelSurfaceRoleAttributes>>()
            .unwrap()
            .lock()
            .unwrap()
            .initial_configure_sent
    });
    if !initial_configure_sent {
        toplevel.with_pending_state(|states| states.size = size);
        toplevel.send_configure();
    }
    initial_configure_sent
}

fn xdg_popup_ensure_initial_configure(popup: &PopupKind) {
    if let PopupKind::Xdg(popup) = popup {
        let initial_configure_sent = with_states(popup.wl_surface(), |states| {
            states
                .data_map
                .get::<Mutex<XdgPopupSurfaceRoleAttributes>>()
                .unwrap()
                .lock()
                .unwrap()
                .initial_configure_sent
        });
        if !initial_configure_sent {
            // NOTE: This should never fail as the initial configure is always
            // allowed.
            popup.send_configure().expect("initial configure failed");
        }
    }
}

fn layer_surface_check_inital_configure(surface: &LayerSurface) -> bool {
    // send the initial configure if relevant
    with_states(surface.wl_surface(), |states| {
        states
            .data_map
            .get::<Mutex<LayerSurfaceAttributes>>()
            .unwrap()
            .lock()
            .unwrap()
            .initial_configure_sent
    })
}

pub fn client_compositor_state(client: &Client) -> &CompositorClientState {
    if let Some(state) = client.get_data::<XWaylandClientData>() {
        return &state.compositor_state;
    }
    if let Some(state) = client.get_data::<ClientState>() {
        return &state.compositor_client_state;
    }
    panic!("Unknown client data type")
}

#[derive(Debug)]
struct FrametimeData {
    last_commit: Option<Time<Monotonic>>,
    last_diffs: VecDeque<Duration>,
    estimation: Duration,
    /// The surface is worth a plane of its own until then
    candidate_until: Option<Time<Monotonic>>,
}

impl Default for FrametimeData {
    fn default() -> Self {
        FrametimeData {
            last_commit: None,
            last_diffs: VecDeque::with_capacity(Self::GAPS),
            estimation: Duration::MAX,
            candidate_until: None,
        }
    }
}

impl FrametimeData {
    /// How many gaps between commits count
    const GAPS: usize = 8;
    /// Fewer say nothing about how fast a surface is
    const MIN_GAPS: usize = 3;
    /// A longer gap means that there was nothing to draw
    const PAUSE: Duration = Duration::from_millis(100);
    /// How long a fast surface keeps its plane and its buffer formats in a short pause
    const KEEP_CANDIDATE: Duration = Duration::from_secs(1);
    const _20_FPS: Duration = Duration::from_nanos(1_000_000_000 / 20);

    fn commit(&mut self, now: Time<Monotonic>) {
        if let Some(last) = self.last_commit.replace(now) {
            let diff = Time::elapsed(&last, now);
            if diff > Self::PAUSE {
                // What was before the pause must not slow down the estimation after it.
                self.last_diffs.clear();
                self.estimation = Duration::MAX;
                return;
            }
            if self.last_diffs.len() == Self::GAPS {
                self.last_diffs.pop_front();
            }
            self.last_diffs.push_back(diff);
            if self.last_diffs.len() >= Self::MIN_GAPS {
                self.estimation =
                    self.last_diffs.iter().sum::<Duration>() / (self.last_diffs.len() as u32);
                if self.estimation <= Self::_20_FPS {
                    self.candidate_until =
                        Some((Duration::from(now) + Self::KEEP_CANDIDATE).into());
                }
            }
        }
    }

    fn is_candidate(&self, now: Time<Monotonic>) -> bool {
        // Every commit of a fast surface moves this, so there is no need to look at the estimation.
        self.candidate_until.is_some_and(|until| now < until)
    }
}

pub fn frame_time_estimation(clock: &Clock<Monotonic>, states: &SurfaceData) -> Option<Duration> {
    let data = states
        .data_map
        .get::<Mutex<FrametimeData>>()?
        .lock()
        .unwrap();
    if let Some(ref last) = data.last_commit {
        // if the time since the last commit is already higher than our estimation,
        // there is no reason to not use that as a better "guess"
        let diff = Time::elapsed(last, clock.now());
        Some(diff.max(data.estimation))
    } else {
        Some(data.estimation)
    }
}

pub fn recursive_frame_time_estimation(
    clock: &Clock<Monotonic>,
    surface: &WlSurface,
) -> Option<Duration> {
    let mut overall_estimate = None;
    with_surface_tree_downward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, data, _| {
            let surface_estimate = frame_time_estimation(clock, data);
            overall_estimate = match (overall_estimate, surface_estimate) {
                (x, None) => x,
                (None, Some(estimate)) => Some(estimate),
                (Some(a), Some(b)) => Some(a.min(b)),
            };
        },
        |_, _, _| true,
    );
    overall_estimate
}

pub fn frame_time_filter_fn(states: &SurfaceData) -> Kind {
    let now = Clock::<Monotonic>::new().now();
    let is_candidate = states
        .data_map
        .get::<Mutex<FrametimeData>>()
        .is_some_and(|data| data.lock().unwrap().is_candidate(now));

    if is_candidate {
        Kind::ScanoutCandidate
    } else {
        Kind::Unspecified
    }
}

pub const FRAME_TIME_FILTER: KindEvaluation = KindEvaluation::Dynamic(frame_time_filter_fn);

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.common.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        client_compositor_state(client)
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        crate::shell::motion::keep_last_frame(surface);
        if get_role(surface) == Some(XDG_POPUP_ROLE) {
            self.common.shell.write().motion.popup_closed(surface);
        }
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, move |state, _dh, surface| {
            let mut acquire_point = None;
            let maybe_dmabuf = with_states(surface, |surface_data| {
                acquire_point = surface_data
                    .cached_state
                    .get::<DrmSyncobjCachedState>()
                    .pending()
                    .acquire_point
                    .clone();
                surface_data
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).ok().cloned(),
                        _ => None,
                    })
            });
            if let Some(dmabuf) = maybe_dmabuf {
                if let Some(acquire_point) = acquire_point
                    && let Ok((blocker, source)) = acquire_point.generate_blocker()
                {
                    let client = surface.client().unwrap();
                    let res =
                        state
                            .common
                            .event_loop_handle
                            .insert_source(source, move |_, _, state| {
                                let dh = state.common.display_handle.clone();
                                state
                                    .client_compositor_state(&client)
                                    .blocker_cleared(state, &dh);
                                Ok(())
                            });
                    if res.is_ok() {
                        add_blocker(surface, blocker);
                        return;
                    }
                }
                if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                    let client = surface.client().unwrap();
                    let res =
                        state
                            .common
                            .event_loop_handle
                            .insert_source(source, move |_, _, state| {
                                let dh = state.common.display_handle.clone();
                                state
                                    .client_compositor_state(&client)
                                    .blocker_cleared(state, &dh);
                                Ok(())
                            });
                    if res.is_ok() {
                        add_blocker(surface, blocker);
                    }
                }
            }
        });

        add_post_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            let now = state.common.clock.now();
            with_states(surface, |states| {
                states
                    .data_map
                    .get_or_insert_threadsafe::<Mutex<FrametimeData>, _>(Default::default)
                    .lock()
                    .unwrap()
                    .commit(now);
            });
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        crate::shell::motion::keep_last_frame(surface);

        // first load the buffer for various smithay helper functions (which also initializes the RendererSurfaceState)
        on_commit_buffer_handler::<Self>(surface);

        // and refresh smithays internal state
        self.common.on_commit(surface);

        // handle initial configure events and map windows if necessary
        let mapped = self.send_initial_configure_and_map(surface);

        let mut shell = self.common.shell.write();
        shell.motion.layer_committed(surface);
        if get_role(surface) == Some(XDG_POPUP_ROLE)
            && let Some(popup) = self.common.popups.find_popup(surface)
        {
            let output = shell.visible_output_for_surface(surface).cloned();
            shell.motion.popup_committed(&popup, output.as_ref());
        }

        // schedule a new render
        if let Some(output) = shell.visible_output_for_surface(surface) {
            self.backend.schedule_render(output);
        }

        if mapped {
            return;
        }

        if let Some(popup) = self.common.popups.find_popup(surface) {
            xdg_popup_ensure_initial_configure(&popup);
            // The IME popup need to be repositioned when the size changed
            if let PopupKind::InputMethod(_) = popup {
                shell.unconstrain_popup(&popup);
            }
            return;
        }

        if with_renderer_surface_state(surface, |state| state.buffer().is_none()).unwrap_or(false) {
            // handle null-commits causing weird conflicts:

            // session-lock disallows null commits

            // if it was a move-grab?
            let seat = shell.seats.last_active().clone();
            let moved_window = seat
                .user_data()
                .get::<SeatMoveGrabState>()
                .unwrap()
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|state| {
                    state
                        .element()
                        .windows()
                        .any(|(s, _)| s.wl_surface().as_deref() == Some(surface))
                        .then(|| state.element())
                });
            if let Some(window) = moved_window {
                if let Some(stack) = window.stack_ref() {
                    if let Some(i) = stack
                        .surfaces()
                        .position(|s| s.wl_surface().as_deref() == Some(surface))
                    {
                        stack.remove_idx(i);
                    }
                } else {
                    std::mem::drop(shell);
                    seat.get_pointer().unwrap().unset_grab(
                        self,
                        SERIAL_COUNTER.next_serial(),
                        InputTime::now(),
                    );
                    return;
                }
            }

            // if it was a layer-shell surface?
            // ignore, that will affect recompute normally

            // if it was a sticky / floating / tiled window
            // we could unmap, I guess?

            // if it was an x11 surface => do nothing, we will get a separate UnmapNotify anyway
        } else {
            // handle some special cases, like grabs and changing layer surfaces

            // If we would re-position the window inside the grab we would get a weird jittery animation.
            // We only want to resize once the client has acknoledged & commited the new size,
            // so we need to carefully track the state through different handlers.
            if let Some(element) = shell.element_for_surface(surface).cloned() {
                crate::shell::layout::floating::ResizeSurfaceGrab::apply_resize_to_location(
                    element.clone(),
                    &mut shell,
                );
            }
        }

        // re-arrange layer-surfaces (commits may change size and positioning)
        let layer_output = shell
            .outputs()
            .find(|o| {
                let map = layer_map_for_output(o);
                map.layer_for_surface(surface, WindowSurfaceType::ALL)
                    .is_some()
            })
            .cloned();

        if let Some(output) = layer_output {
            let changed = layer_map_for_output(&output).arrange();
            if changed && !shell.motion.defers_resize(&output) {
                shell.workspaces.recalculate();
            }
        }
    }
}

impl State {
    fn send_initial_configure_and_map(&mut self, surface: &WlSurface) -> bool {
        let mut shell = self.common.shell.write();

        if let Some(pending) = shell
            .pending_windows
            .iter()
            .find(|pending| pending.surface.wl_surface().as_deref() == Some(surface))
            && let Some(toplevel) = pending.surface.0.toplevel()
        {
            let opens_maximized =
                pending.fullscreen.is_none() && tablet::opens_maximized(&pending.surface);
            if opens_maximized {
                // Let the client draw its first frame without shadows and rounded corners.
                pending.surface.set_maximized(true);
            }
            let initial_size = if let Some(output) = pending.fullscreen.as_ref() {
                Some(output.geometry().size.as_logical())
            } else if pending.maximized || opens_maximized {
                let active_output = shell.seats.last_active().active_output();
                let zone = layer_map_for_output(&active_output).window_zone();
                let zone = tablet::maximized_geometry(&pending.surface, zone.as_local());
                Some(zone.size.as_logical())
            } else {
                None
            };
            if toplevel_ensure_initial_configure(toplevel, initial_size)
                && with_renderer_surface_state(surface, |state| state.buffer().is_some())
                    .unwrap_or(false)
            {
                let window = pending.surface.clone();
                window.on_commit();
                let res = shell.map_window(
                    &window,
                    &mut self.common.toplevel_info_state,
                    &mut self.common.workspace_state,
                    &self.common.event_loop_handle,
                );
                if let Some(target) = res {
                    let seat = shell.seats.last_active().clone();
                    std::mem::drop(shell);
                    Shell::set_focus(self, Some(&target), &seat, None, true);
                    return true;
                }
            }
        }

        if let Some(layer_surface) = shell
            .pending_layers
            .iter()
            .find(|pending| pending.surface.wl_surface() == surface)
            .map(|pending| pending.surface.clone())
            && !layer_surface_check_inital_configure(&layer_surface)
        {
            // compute initial dimensions by mapping
            if let Some(target) = shell.map_layer(&layer_surface) {
                let seat = shell.seats.last_active().clone();
                std::mem::drop(shell);
                Shell::set_focus(self, Some(&target), &seat, None, false);
            }
            layer_surface.layer_surface().send_configure();
            return true;
        };

        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Time<Monotonic> {
        Duration::from_millis(ms).into()
    }

    /// Commit `count` times, `gap` ms apart, and return the time of the last commit.
    fn commits(data: &mut FrametimeData, start: u64, gap: u64, count: u64) -> u64 {
        for idx in 0..count {
            data.commit(at(start + idx * gap));
        }
        start + (count - 1) * gap
    }

    #[test]
    fn candidate_after_a_few_frames() {
        let mut data = FrametimeData::default();
        commits(&mut data, 0, 11, 3);
        assert!(!data.is_candidate(at(22)));
        data.commit(at(33));
        assert!(data.is_candidate(at(33)));
        assert_eq!(data.estimation, Duration::from_millis(11));
    }

    #[test]
    fn short_pause_keeps_the_plane() {
        let mut data = FrametimeData::default();
        let last = commits(&mut data, 0, 11, 10);
        assert!(data.is_candidate(at(last + 900)));
        data.commit(at(last + 900));
        assert!(data.is_candidate(at(last + 950)));
        // The commit after the pause does not extend it.
        assert!(!data.is_candidate(at(last + 1000)));
    }

    #[test]
    fn long_pause_is_forgotten_after_a_few_frames() {
        let mut data = FrametimeData::default();
        let last = commits(&mut data, 0, 11, 200);
        let start = last + 10_000;
        data.commit(at(start));
        assert!(!data.is_candidate(at(start)));
        assert_eq!(data.estimation, Duration::MAX);
        commits(&mut data, start + 11, 11, 3);
        assert!(data.is_candidate(at(start + 33)));
    }

    #[test]
    fn slow_surface_is_no_candidate() {
        for gap in [60, 100, 500] {
            let mut data = FrametimeData::default();
            let last = commits(&mut data, 0, gap, 50);
            assert!(!data.is_candidate(at(last)), "{gap} ms");
        }
    }
}
