// SPDX-License-Identifier: GPL-3.0-only

//! Tells the user that lifting the finger closes the application they have dragged up.

use crate::{
    backend::render::element::AsGlowRenderer,
    fl,
    utils::iced::{IcedElement, IcedRenderElement, Program},
};
use calloop::LoopHandle;
use cosmic::{
    Apply,
    iced::core::{Alignment, Background, Border, Color},
    theme,
    widget::{container, icon, icon::from_svg_bytes, row, space, text},
};
use smithay::{
    backend::renderer::ImportMem,
    desktop::space::SpaceElement,
    output::Output,
    utils::{Logical, Point, Rectangle, Size},
};

/// Not from the icon theme: it must be there, since the label must not rely on its colour.
const CROSS: &[u8] = include_bytes!("../../../resources/icons/close-symbolic.svg");

#[derive(Debug, Clone)]
pub struct CloseLabel {
    size: Size<i32, Logical>,
    elem: IcedElement<CloseLabelInternal>,
}

impl CloseLabel {
    pub fn new(
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> CloseLabel {
        let elem = IcedElement::new(CloseLabelInternal, Size::from((1, 1)), evlh, theme);
        let size = elem.minimum_size();
        elem.resize(size);
        elem.output_enter(output, Rectangle::default() /*unused*/);
        CloseLabel { size, elem }
    }

    /// Draw it around `center`, which is relative to the output.
    pub fn push_render_elements<R>(
        &self,
        renderer: &mut R,
        center: Point<f64, Logical>,
        scale: f64,
        alpha: f32,
        push: &mut dyn FnMut(IcedRenderElement<R>),
    ) where
        R: AsGlowRenderer + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let location = center - self.size.to_f64().downscale(2.0).to_point();
        self.elem.push_render_elements(
            renderer,
            location.to_physical_precise_round(scale),
            scale.into(),
            alpha,
            [(self.size.h / 2) as u8; 4],
            push,
            None,
        );
    }
}

pub struct CloseLabelInternal;

impl Program for CloseLabelInternal {
    type Message = ();

    fn view(&self) -> cosmic::Element<'_, Self::Message> {
        row([
            icon(from_svg_bytes(CROSS).symbolic(true)).size(20).into(),
            space().width(8).into(),
            text::title4(fl!("release-to-close")).into(),
        ])
        .align_y(Alignment::Center)
        .apply(container)
        .padding([10, 20])
        .class(theme::Container::custom(|theme| {
            let destructive = &theme.cosmic().destructive;
            container::Style {
                snap: true,
                icon_color: Some(Color::from(destructive.on)),
                text_color: Some(Color::from(destructive.on)),
                background: Some(Background::Color(destructive.base.into())),
                border: Border {
                    radius: theme.cosmic().radius_xl().into(),
                    width: 0.0,
                    color: Color::TRANSPARENT,
                },
                shadow: Default::default(),
            }
        }))
        .into()
    }
}
