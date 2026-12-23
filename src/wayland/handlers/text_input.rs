// SPDX-License-Identifier: GPL-3.0-only

use crate::{input::osk, state::State};
use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
    ContentHint, ContentPurpose,
};
use smithay::wayland::text_input::{TextInputActivation, TextInputSeat};

impl TextInputActivation for State {
    fn activated(&mut self, content_type: Option<(ContentHint, ContentPurpose)>) {
        let seat = self.common.shell.read().seats.last_active().clone();
        if !osk::field_active(seat.text_input().focus().as_ref(), content_type) {
            return;
        }
        if let Some(ei_state) = self.common.dbus_state.ei_state() {
            ei_state.activated(content_type);
        }
    }

    fn deactivated(&mut self) {
        osk::field_left();
        if let Some(ei_state) = self.common.dbus_state.ei_state() {
            ei_state.deactivated();
        }
    }
}
