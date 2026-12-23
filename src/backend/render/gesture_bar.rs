// SPDX-License-Identifier: GPL-3.0-only

//! The handle at the bottom of the screen in tablet mode, and the strip it sits on.
//!
//! The strip has the background colour of the theme and the handle its text colour, so the handle
//! can be seen in light and in dark mode and continues most applications without a visible edge.
//! Reading back what is on screen would cost far more than it gains.

use super::{BackdropShader, element::AsGlowRenderer};
use crate::{
    shell::{
        Shell, Workspace,
        focus::FocusTarget,
        motion::Style,
        tablet::{self, BAR_HEIGHT},
    },
    state::State,
    utils::prelude::*,
};
use smithay::{
    backend::renderer::{element::Id, gles::element::PixelShaderElement},
    input::Seat,
    output::Output,
    utils::{Logical, Rectangle, Size},
};

const HANDLE_WIDTH: i32 = 136;
/// Length of the handle on the divider between two applications
const DIVIDER_HANDLE: i32 = 56;
const HANDLE_HEIGHT: i32 = 5;
/// Around the handle in the colour of the strip, for when it is above the wallpaper or a sheet
const OUTLINE: i32 = 1;

/// Stable ids, so that nothing is damaged unless something changes. Strips are drawn for windows
/// that move independently of each other, each needs its own.
struct Ids {
    handle: Id,
    outline: Id,
    cover: Id,
    divider: [Id; 2],
    strips: [Id; 8],
}

pub struct GestureBar<'a> {
    output: &'a Output,
    size: Size<i32, Local>,
    visible: bool,
    covers_strip: bool,
    background: [f32; 3],
    foreground: [f32; 3],
}

/// Whether what the user sees is a fullscreen window without anything on top of it.
pub fn shows_fullscreen(
    shell: &Shell,
    output: &Output,
    workspace: &Workspace,
    seat: &Seat<State>,
) -> bool {
    const SHELL: &[Style] = &[
        Style::FromTop,
        Style::FromBottom,
        Style::Grow,
        Style::Shrink,
    ];
    matches!(
        workspace.focus_stack.get(seat).last(),
        Some(FocusTarget::Fullscreen(_))
    ) && !shell.at_home(output)
        && !shell.motion.has_layer(output, SHELL)
        && !shell.motion.moves_app(output)
}

impl<'a> GestureBar<'a> {
    pub fn new(
        shell: &Shell,
        output: &'a Output,
        workspace: &Workspace,
        seat: &Seat<State>,
    ) -> Self {
        let theme = shell.theme().cosmic();
        let container = theme.background(false);
        let rgb =
            |color: cosmic::cosmic_theme::palette::Srgba| [color.red, color.green, color.blue];
        GestureBar {
            output,
            size: output.geometry().size.as_logical().as_local(),
            visible: tablet::bar()
                && shell.session_lock.is_none()
                && !shows_fullscreen(shell, output, workspace, seat),
            covers_strip: shell.motion.has_keyboard(output),
            background: rgb(container.base),
            foreground: rgb(container.on),
        }
    }

    fn ids(&self) -> &Ids {
        self.output.user_data().get_or_insert_threadsafe(|| Ids {
            handle: Id::new(),
            outline: Id::new(),
            cover: Id::new(),
            divider: [Id::new(), Id::new()],
            strips: std::array::from_fn(|_| Id::new()),
        })
    }

    fn strip_geometry(&self) -> Rectangle<i32, Local> {
        Rectangle::new(
            (0, self.size.h - BAR_HEIGHT).into(),
            (self.size.w, BAR_HEIGHT).into(),
        )
    }

    /// What is above everything else, front to back. The on-screen keyboard comes out from behind
    /// the strip.
    pub fn handle<R: AsGlowRenderer>(&self, renderer: &R) -> Vec<PixelShaderElement> {
        if !self.visible {
            return Vec::new();
        }
        let ids = self.ids();
        let geometry = Rectangle::new(
            (
                (self.size.w - HANDLE_WIDTH) / 2,
                self.size.h - (BAR_HEIGHT + HANDLE_HEIGHT) / 2,
            )
                .into(),
            (HANDLE_WIDTH, HANDLE_HEIGHT).into(),
        );
        let mut outline = geometry;
        outline.loc -= (OUTLINE, OUTLINE).into();
        outline.size += (2 * OUTLINE, 2 * OUTLINE).into();
        let pill = |id: &Id, geometry: Rectangle<i32, Local>, alpha, color| {
            BackdropShader::element(
                renderer,
                id.clone(),
                geometry,
                geometry.size.h as f32 / 2.0,
                alpha,
                color,
            )
        };
        let mut elements = vec![
            pill(&ids.handle, geometry, 0.85, self.foreground),
            pill(&ids.outline, outline, 0.35, self.background),
        ];
        if self.covers_strip {
            elements.push(BackdropShader::element(
                renderer,
                ids.cover.clone(),
                self.strip_geometry(),
                0.0,
                1.0,
                self.background,
            ));
        }
        elements
    }

    /// The handle on the divider between two applications, which is at `divider`, and what is behind
    /// both of them in their `zone`
    pub fn divider<R: AsGlowRenderer>(
        &self,
        renderer: &R,
        divider: Rectangle<f64, Logical>,
        zone: Rectangle<f64, Logical>,
        ids: Option<&[Id; 2]>,
        alpha: f32,
    ) -> [PixelShaderElement; 2] {
        let divider = divider.to_i32_round().as_local();
        let [handle, behind] = ids.unwrap_or(&self.ids().divider);
        let mut size = Size::from((HANDLE_HEIGHT, DIVIDER_HANDLE));
        if divider.size.w > divider.size.h {
            size = Size::from((size.h, size.w));
        }
        let loc = divider.loc + (divider.size - size).to_point().downscale(2);
        [
            BackdropShader::element(
                renderer,
                handle.clone(),
                Rectangle::new(loc, size),
                HANDLE_HEIGHT as f32 / 2.0,
                0.85 * alpha,
                self.foreground,
            ),
            BackdropShader::element(
                renderer,
                behind.clone(),
                zone.to_i32_round().as_local(),
                0.0,
                alpha,
                self.background,
            ),
        ]
    }

    /// The strip below maximized windows. Every one that is on screen needs its own `slot`.
    pub fn strip<R: AsGlowRenderer>(
        &self,
        renderer: &R,
        slot: usize,
        alpha: f32,
    ) -> Option<PixelShaderElement> {
        if !tablet::bar() {
            return None;
        }
        let id = self.ids().strips.get(slot)?;
        Some(BackdropShader::element(
            renderer,
            id.clone(),
            self.strip_geometry(),
            0.0,
            alpha,
            self.background,
        ))
    }
}
