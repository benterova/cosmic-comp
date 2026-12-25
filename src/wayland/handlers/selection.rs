// SPDX-License-Identifier: GPL-3.0-only

use crate::state::{Common, State};
use calloop::{Interest, Mode, PostAction, RegistrationToken, generic::Generic};
use smithay::{
    input::Seat,
    wayland::selection::{
        SelectionHandler, SelectionSource, SelectionTarget,
        data_device::{request_data_device_client_selection, set_data_device_selection},
    },
    xwayland::xwm::XwmId,
};
use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    os::unix::io::OwnedFd,
    sync::Arc,
};
use tracing::warn;

/// Names under which kept text is offered, best first.
const TEXT_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
    "STRING",
];
/// Password managers mark what must not be stored with this type.
const SECRET_TYPE: &str = "x-kde-passwordManagerHint";
/// Longer texts are not kept.
const KEEP_AT_MOST: usize = 4 << 20;

/// Who answers when an application pastes a selection that the compositor holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionOwner {
    /// An application of this X11 window manager
    X11(XwmId),
    /// The compositor: the application that copied this text has closed
    Kept(Arc<[u8]>),
}

/// On Wayland copied text belongs to the application it came from and is lost when that closes, which is
/// not what anybody expects of a tablet. The compositor reads each text once when it is copied.
#[derive(Debug, Default)]
pub struct KeptCopy {
    text: Option<Arc<[u8]>>,
    reader: Option<RegistrationToken>,
}

impl Common {
    /// Forget the kept text, and stop reading one that is still arriving.
    pub fn forget_copy(&mut self) {
        self.kept_copy.text = None;
        if let Some(reader) = self.kept_copy.reader.take() {
            self.event_loop_handle.remove(reader);
        }
    }

    /// Read the text that was just copied. `types` are those its application offers.
    fn keep_copy(&mut self, types: Vec<String>, seat: Seat<State>) {
        if types.iter().any(|ty| ty == SECRET_TYPE) {
            return;
        }
        let Some(ty) = TEXT_TYPES.iter().find(|ty| types.iter().any(|t| t == *ty)) else {
            return;
        };
        let (reader, writer) = match std::io::pipe() {
            Ok(pipe) => pipe,
            Err(err) => {
                warn!(?err, "No pipe to keep the copied text.");
                return;
            }
        };
        let reader = File::from(OwnedFd::from(reader));
        if let Err(err) = rustix::io::ioctl_fionbio(&reader, true) {
            warn!(?err, "Cannot read the copied text.");
            return;
        }

        let mut text = Vec::new();
        let source = Generic::new(reader, Interest::READ, Mode::Level);
        let token = self
            .event_loop_handle
            .insert_source(source, move |_, file, state| {
                let mut part = [0; 16384];
                loop {
                    let mut file: &File = file.as_ref();
                    match file.read(&mut part) {
                        Ok(0) => {
                            let text = std::mem::take(&mut text);
                            state.common.kept_copy.text = (!text.is_empty()).then(|| text.into());
                            break;
                        }
                        Ok(n) if text.len() + n <= KEEP_AT_MOST => {
                            text.extend_from_slice(&part[..n])
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            return Ok(PostAction::Continue);
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => {}
                        _ => break,
                    }
                }
                state.common.kept_copy.reader = None;
                Ok(PostAction::Remove)
            });
        match token {
            Ok(token) => self.kept_copy.reader = Some(token),
            Err(err) => {
                warn!(?err, "Cannot wait for the copied text.");
                return;
            }
        }

        // The selection is only in place once the request that announced it has been handled.
        let ty = ty.to_string();
        self.event_loop_handle.insert_idle(move |_| {
            // If this fails, the pipe closes and nothing is kept.
            let _ = request_data_device_client_selection::<State>(&seat, ty, writer.into());
        });
    }
}

/// Hand kept text to an application that pastes it. It may read slowly, so this must not block.
pub fn write_copy(text: Arc<[u8]>, fd: OwnedFd) {
    let written = std::thread::Builder::new()
        .name("kept-copy".into())
        .spawn(move || {
            // An application that stops reading is no error.
            let _ = File::from(fd).write_all(&text);
        });
    if let Err(err) = written {
        warn!(?err, "Failed to hand over the copied text.");
    }
}

impl SelectionHandler for State {
    type SelectionUserData = SelectionOwner;

    fn new_selection(
        &mut self,
        target: SelectionTarget,
        source: Option<SelectionSource>,
        seat: Seat<State>,
    ) {
        if target == SelectionTarget::Clipboard {
            self.common.forget_copy();
            if let Some(source) = &source {
                self.common.keep_copy(source.mime_types(), seat);
            }
        }

        let Some(xwm_id) = self
            .common
            .xwayland_state
            .as_ref()
            .and_then(|xstate| xstate.xwm.as_ref())
            .map(|xwm| xwm.id())
        else {
            return;
        };

        let x_has_focus = self.common.has_x_keyboard_focus(xwm_id);

        let xstate = self.common.xwayland_state.as_mut().unwrap();
        let xwm = xstate.xwm.as_mut().unwrap();

        if let Some(source) = &source {
            if x_has_focus {
                if let Err(err) = xwm.new_selection(target, Some(source.mime_types())) {
                    warn!(?err, "Failed to set Xwayland clipboard selection.");
                }
            } else {
                match target {
                    SelectionTarget::Clipboard => {
                        xstate.clipboard_selection_dirty = Some(source.mime_types())
                    }
                    SelectionTarget::Primary => {
                        xstate.primary_selection_dirty = Some(source.mime_types())
                    }
                };
            }
        } else {
            if let Err(err) = xwm.new_selection(target, None) {
                warn!(?err, "Failed to clear Xwayland selection.");
            }
            xstate.clipboard_selection_dirty = None;
            xstate.primary_selection_dirty = None;
        }
    }

    fn selection_source_gone(&mut self, target: SelectionTarget, seat: Seat<State>) {
        if target != SelectionTarget::Clipboard {
            return;
        }
        let Some(text) = self.common.kept_copy.text.take() else {
            return;
        };
        let types: Vec<String> = TEXT_TYPES.iter().map(|ty| ty.to_string()).collect();
        if let Some(xstate) = self.common.xwayland_state.as_mut() {
            xstate.clipboard_selection_dirty = Some(types.clone());
        }
        set_data_device_selection(
            &self.common.display_handle,
            &seat,
            types,
            SelectionOwner::Kept(text),
        );
    }

    fn send_selection(
        &mut self,
        target: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<State>,
        owner: &Self::SelectionUserData,
    ) {
        if let SelectionOwner::Kept(text) = owner {
            write_copy(text.clone(), fd);
            return;
        }

        if let Some(xwm) = self
            .common
            .xwayland_state
            .as_mut()
            .and_then(|xstate| xstate.xwm.as_mut())
            && let Err(err) = xwm.send_selection(target, mime_type, fd)
        {
            warn!(?err, "Failed to send selection (X11 -> Wayland).");
        }
    }
}
