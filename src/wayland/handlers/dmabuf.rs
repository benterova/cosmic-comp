// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    state::{BackendData, State},
    wayland::handlers::compositor::frame_time_filter_fn,
};
use smithay::{
    backend::{allocator::dmabuf::Dmabuf, renderer::element::Kind},
    desktop::WindowSurfaceType,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::Transform,
    wayland::{
        compositor::{SurfaceAttributes, SurfaceData, with_states},
        dmabuf::{DmabufFeedback, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
    },
};

/// Whether the display would have to turn the buffers of a surface by 90 or 270 degrees, which the
/// planes can not do. Then it makes no sense to ask for buffers that fit a plane. Clients that turn
/// their buffers along with the output are not affected.
pub fn needs_quarter_turn(output: &Output, states: &SurfaceData) -> bool {
    let buffer_transform = states
        .cached_state
        .get::<SurfaceAttributes>()
        .current()
        .buffer_transform;
    is_quarter_turn(buffer_transform.into(), output.current_transform())
}

fn is_quarter_turn(buffer: Transform, output: Transform) -> bool {
    let swaps_axes = |transform| {
        matches!(
            transform,
            Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
        )
    };
    swaps_axes(buffer) != swaps_axes(output)
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.common.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        global: &DmabufGlobal,
        dmabuf: Dmabuf,
        import_notifier: ImportNotifier,
    ) {
        let client = import_notifier.client();
        match self.backend.dmabuf_imported(client.clone(), global, dmabuf) {
            Err(err) => {
                tracing::debug!(?err, "dmabuf import failed");
                import_notifier.failed()
            }
            Ok(_) => {
                let _ = import_notifier.successful::<State>();
            }
        }
    }

    fn new_surface_feedback(
        &mut self,
        surface: &WlSurface,
        _global: &DmabufGlobal,
    ) -> Option<DmabufFeedback> {
        let BackendData::Kms(kms) = &self.backend else {
            return None;
        };
        let shell = self.common.shell.read();

        let (handle, output) = shell.workspace_for_surface(surface)?;
        let is_fullscreen = shell
            .workspaces
            .space_for_handle(&handle)?
            .fullscreen_surfaces
            .iter()
            .any(|f| {
                f.ended_at.is_none() && f.surface.has_surface(surface, WindowSurfaceType::all())
            });

        let node = kms.primary_node.read().unwrap().unwrap();
        let kms_surface = kms
            .drm_devices
            .values()
            .find_map(|device| device.inner.surfaces.values().find(|s| s.output == output))?;
        let feedback = kms_surface.feedback.get(&node)?.clone();

        Some(with_states(surface, |data| {
            if needs_quarter_turn(&output, data) {
                feedback.render_feedback
            } else if is_fullscreen {
                feedback.primary_scanout_feedback
            } else if frame_time_filter_fn(data) == Kind::ScanoutCandidate {
                feedback
                    .overlay_scanout_feedback
                    .unwrap_or(feedback.render_feedback)
            } else {
                feedback.render_feedback
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarter_turns() {
        assert!(!is_quarter_turn(Transform::Normal, Transform::Normal));
        assert!(!is_quarter_turn(Transform::Normal, Transform::_180));
        assert!(is_quarter_turn(Transform::Normal, Transform::_90));
        assert!(is_quarter_turn(Transform::Normal, Transform::_270));
        // Turned by the client
        assert!(!is_quarter_turn(Transform::_90, Transform::_90));
        assert!(!is_quarter_turn(Transform::_270, Transform::_90));
        assert!(is_quarter_turn(Transform::_90, Transform::Normal));
    }
}
