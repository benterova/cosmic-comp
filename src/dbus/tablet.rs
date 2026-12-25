// SPDX-License-Identifier: GPL-3.0-only

//! What the home screen of the tablet mode can ask for.

use crate::{state::State, utils::prelude::*};
use calloop::{
    LoopHandle,
    channel::{Event, Sender, channel},
};

const NAME: &str = "io.github.cosmic_ext.TabletCompositor";
const PATH: &str = "/io/github/cosmic_ext/TabletCompositor";

struct Tablet {
    show_recents: Sender<()>,
}

#[zbus::interface(name = "io.github.cosmic_ext.TabletCompositor")]
impl Tablet {
    /// Open the overview of the applications used last. It stays closed on the lock screen.
    fn show_recents(&self) {
        _ = self.show_recents.send(());
    }
}

pub async fn serve(conn: &zbus::Connection, evlh: &LoopHandle<'static, State>) -> zbus::Result<()> {
    let (show_recents, requests) = channel();
    if let Err(err) = evlh.insert_source(requests, |event, _, state| {
        if let Event::Msg(()) = event
            && crate::shell::tablet::motion()
        {
            let seat = state.common.shell.read().seats.last_active().clone();
            let output = seat.active_output();
            let open = state.common.shell.read().motion.has_open_recents(&output);
            if !open {
                state.open_recents(&seat, &output, (0.0, 0.0));
            }
        }
    }) {
        tracing::error!("Failed to listen for the home screen: {}", err.error);
        return Ok(());
    }
    conn.object_server().at(PATH, Tablet { show_recents }).await?;
    conn.request_name(NAME).await
}
