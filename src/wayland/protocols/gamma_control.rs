// SPDX-License-Identifier: GPL-3.0-only

//! Implementation of `wlr-gamma-control-unstable-v1`.
//!
//! Lets a privileged client (wlsunset, gammastep, a night light daemon, ...)
//! replace the gamma ramps of an output. Only one control may be active per
//! output at a time. When the active control is destroyed, or its client
//! disconnects, the output's original gamma is restored.

use smithay::{
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::gamma_control::v1::server::{
            zwlr_gamma_control_manager_v1::{self, ZwlrGammaControlManagerV1},
            zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, backend::GlobalId,
        },
    },
};
use std::{
    fs::File,
    os::unix::fs::FileExt,
    sync::atomic::{AtomicBool, Ordering},
};
use tracing::debug;
use wayland_backend::server::ClientId;

pub trait GammaControlHandler {
    fn gamma_control_state(&mut self) -> &mut GammaControlState;
    /// Number of entries per channel in the output's gamma ramp,
    /// or `None` if gamma can't be changed for this output.
    fn gamma_size(&mut self, output: &Output) -> Option<u32>;
    /// Apply a gamma ramp to the output. `ramp` holds `size` red values,
    /// then `size` green values, then `size` blue values.
    /// `None` restores the default (linear) gamma.
    ///
    /// Returns `false` if the ramp could not be applied.
    fn set_gamma(&mut self, output: &Output, ramp: Option<Vec<u16>>) -> bool;
}

#[derive(Debug)]
pub struct GammaControlState {
    global: GlobalId,
    active: Vec<(WeakOutput, ZwlrGammaControlV1)>,
}

impl GammaControlState {
    pub fn new<D, F>(dh: &DisplayHandle, client_filter: F) -> GammaControlState
    where
        D: GlobalDispatch<ZwlrGammaControlManagerV1, GammaControlManagerGlobalData> + 'static,
        F: for<'a> Fn(&'a Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, ZwlrGammaControlManagerV1, _>(
            1,
            GammaControlManagerGlobalData {
                filter: Box::new(client_filter),
            },
        );

        GammaControlState {
            global,
            active: Vec::new(),
        }
    }

    pub fn global_id(&self) -> GlobalId {
        self.global.clone()
    }

    fn is_active(&self, control: &ZwlrGammaControlV1) -> bool {
        self.active.iter().any(|(_, c)| c == control)
    }

    fn has_control_for(&self, output: &Output) -> bool {
        self.active.iter().any(|(o, _)| o == output)
    }

    fn remove(&mut self, control: &ZwlrGammaControlV1) -> Option<WeakOutput> {
        let idx = self.active.iter().position(|(_, c)| c == control)?;
        Some(self.active.remove(idx).0)
    }
}

pub struct GammaControlManagerGlobalData {
    filter: Box<dyn for<'a> Fn(&'a Client) -> bool + Send + Sync>,
}

pub struct GammaControlData {
    output: WeakOutput,
    size: u32,
    failed: AtomicBool,
}

impl<D> GlobalDispatch<ZwlrGammaControlManagerV1, GammaControlManagerGlobalData, D>
    for GammaControlState
where
    D: GlobalDispatch<ZwlrGammaControlManagerV1, GammaControlManagerGlobalData>
        + Dispatch<ZwlrGammaControlManagerV1, ()>
        + 'static,
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrGammaControlManagerV1>,
        _global_data: &GammaControlManagerGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, global_data: &GammaControlManagerGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D> Dispatch<ZwlrGammaControlManagerV1, (), D> for GammaControlState
where
    D: GlobalDispatch<ZwlrGammaControlManagerV1, GammaControlManagerGlobalData>
        + Dispatch<ZwlrGammaControlManagerV1, ()>
        + Dispatch<ZwlrGammaControlV1, GammaControlData>
        + GammaControlHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _obj: &ZwlrGammaControlManagerV1,
        request: zwlr_gamma_control_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_gamma_control_manager_v1::Request::GetGammaControl { id, output } => {
                let output = Output::from_resource(&output);
                let size = output
                    .as_ref()
                    .filter(|o| !state.gamma_control_state().has_control_for(o))
                    .and_then(|o| state.gamma_size(o))
                    .filter(|size| *size > 0);

                let control = data_init.init(
                    id,
                    GammaControlData {
                        output: output.as_ref().map(|o| o.downgrade()).unwrap_or_default(),
                        size: size.unwrap_or(0),
                        failed: AtomicBool::new(size.is_none()),
                    },
                );

                match (output, size) {
                    (Some(output), Some(size)) => {
                        control.gamma_size(size);
                        state
                            .gamma_control_state()
                            .active
                            .push((output.downgrade(), control));
                    }
                    _ => control.failed(),
                }
            }
            zwlr_gamma_control_manager_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl<D> Dispatch<ZwlrGammaControlV1, GammaControlData, D> for GammaControlState
where
    D: Dispatch<ZwlrGammaControlV1, GammaControlData> + GammaControlHandler + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        obj: &ZwlrGammaControlV1,
        request: zwlr_gamma_control_v1::Request,
        data: &GammaControlData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_gamma_control_v1::Request::SetGamma { fd } => {
                if data.failed.load(Ordering::SeqCst) || !state.gamma_control_state().is_active(obj)
                {
                    return;
                }

                let applied = data.output.upgrade().is_some_and(|output| {
                    match read_ramp(File::from(fd), data.size) {
                        Some(ramp) => state.set_gamma(&output, Some(ramp)),
                        None => false,
                    }
                });

                if !applied {
                    fail(state, obj, data);
                }
            }
            zwlr_gamma_control_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }

    fn destroyed(
        state: &mut D,
        _client: ClientId,
        obj: &ZwlrGammaControlV1,
        _data: &GammaControlData,
    ) {
        if let Some(output) = state.gamma_control_state().remove(obj)
            && let Some(output) = output.upgrade()
        {
            state.set_gamma(&output, None);
        }
    }
}

fn fail<D: GammaControlHandler>(state: &mut D, obj: &ZwlrGammaControlV1, data: &GammaControlData) {
    data.failed.store(true, Ordering::SeqCst);
    obj.failed();
    if let Some(output) = state.gamma_control_state().remove(obj)
        && let Some(output) = output.upgrade()
    {
        state.set_gamma(&output, None);
    }
}

/// Read a ramp of `3 * size` native-endian `u16`s from the start of `file`.
///
/// Uses a positional read, so a client that left the offset at the end of
/// the file still works, and a pipe (which could block the compositor)
/// is rejected instead of read.
fn read_ramp(file: File, size: u32) -> Option<Vec<u16>> {
    let len = size as usize * 3;
    let mut bytes = vec![0u8; len * 2];
    if let Err(err) = file.read_exact_at(&mut bytes, 0) {
        debug!(?err, "Failed to read gamma ramp from client");
        return None;
    }
    Some(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_ne_bytes(*b))
            .collect(),
    )
}

macro_rules! delegate_gamma_control {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1: $crate::wayland::protocols::gamma_control::GammaControlManagerGlobalData
        ] => $crate::wayland::protocols::gamma_control::GammaControlState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1: ()
        ] => $crate::wayland::protocols::gamma_control::GammaControlState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_v1::ZwlrGammaControlV1: $crate::wayland::protocols::gamma_control::GammaControlData
        ] => $crate::wayland::protocols::gamma_control::GammaControlState);
    };
}
pub(crate) use delegate_gamma_control;
