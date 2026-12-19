// SPDX-License-Identifier: GPL-3.0-only

use smithay::{backend::session::Session, output::Output};
use tracing::warn;

use crate::{
    backend::kms::drm_helpers::{self, GammaRamp},
    state::{BackendData, State},
    utils::prelude::OutputExt,
    wayland::protocols::gamma_control::{
        GammaControlHandler, GammaControlState, delegate_gamma_control,
    },
};

impl GammaControlHandler for State {
    fn gamma_control_state(&mut self) -> &mut GammaControlState {
        &mut self.common.gamma_control_state
    }

    fn gamma_size(&mut self, output: &Output) -> Option<u32> {
        let BackendData::Kms(kms_state) = &self.backend else {
            return None;
        };
        kms_state.drm_devices.values().find_map(|device| {
            device
                .inner
                .surfaces
                .iter()
                .find(|(_, surface)| surface.output == *output)
                .and_then(|(crtc, _)| drm_helpers::gamma_size(device.drm.device(), *crtc))
        })
    }

    fn set_gamma(&mut self, output: &Output, ramp: Option<Vec<u16>>) -> bool {
        let BackendData::Kms(kms_state) = &self.backend else {
            return false;
        };

        // Remember the ramp, so it survives modesets and VT switches.
        output
            .user_data()
            .get_or_insert(GammaRamp::default)
            .0
            .replace(ramp.clone());

        // While another session holds DRM master, ioctls fail.
        // The stored ramp is applied again on resume.
        if !kms_state.session.is_active() {
            return true;
        }

        let mut applied = false;
        for device in kms_state.drm_devices.values() {
            for (crtc, surface) in device.inner.surfaces.iter() {
                let is_primary = surface.output == *output;
                if !is_primary && surface.output.mirroring().as_ref() != Some(output) {
                    continue;
                }
                // Mirroring outputs reuse the ramp of the output they mirror.
                let dev = device.drm.device();
                let result = match &ramp {
                    Some(ramp) => drm_helpers::set_gamma(dev, *crtc, ramp),
                    None => drm_helpers::clear_gamma(dev, *crtc),
                };
                if let Err(err) = result {
                    warn!(?err, ?crtc, output = output.name(), "Failed to set gamma");
                } else if is_primary {
                    applied = true;
                }
            }
        }
        applied
    }
}

delegate_gamma_control!(State);
