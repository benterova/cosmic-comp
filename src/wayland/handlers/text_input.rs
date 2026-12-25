// SPDX-License-Identifier: GPL-3.0-only

use crate::state::State;
use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
    ContentHint, ContentPurpose,
};
use smithay::wayland::text_input::TextInputActivation;

impl TextInputActivation for State {
    fn activated(&mut self, content_type: Option<(ContentHint, ContentPurpose)>) {
        let seat = self.common.shell.read().seats.last_active().clone();
        self.osk_field_active(&seat, content_type);
    }

    fn updated(&mut self) {
        self.osk_field_updated();
        self.loupe_field_updated();
    }

    fn deactivated(&mut self) {
        self.osk_field_left();
        self.loupe_stop();
    }
}
