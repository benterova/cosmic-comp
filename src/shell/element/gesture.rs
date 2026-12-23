// SPDX-License-Identifier: GPL-3.0-only

//! What appears next to the finger during a gesture and says what it will do.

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

const CHEVRON: &[u8] = include_bytes!("../../../resources/icons/back-symbolic.svg");

/// A small element that takes no input and can be drawn anywhere on the output
#[derive(Debug)]
pub struct Floating<P: Program + Send + 'static> {
    size: Size<i32, Logical>,
    elem: IcedElement<P>,
}

pub type CloseLabel = Floating<CloseLabelInternal>;

impl CloseLabel {
    pub fn new(
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> CloseLabel {
        Floating::from_program(CloseLabelInternal, output, evlh, theme)
    }
}

/// Appears at the edge while the user swipes to go back.
#[derive(Debug)]
pub struct BackArrow {
    /// Letting go does nothing yet
    pending: Floating<BackArrowInternal>,
    /// Letting go goes back
    armed: Floating<BackArrowInternal>,
}

impl BackArrow {
    pub fn new(
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> BackArrow {
        let arrow = |armed| {
            let program = BackArrowInternal { armed };
            Floating::from_program(program, output, evlh.clone(), theme.clone())
        };
        BackArrow {
            pending: arrow(false),
            armed: arrow(true),
        }
    }

    /// `armed` goes from 0 to 1.
    pub fn push_render_elements<R>(
        &self,
        renderer: &mut R,
        center: Point<f64, Logical>,
        scale: f64,
        armed: f32,
        push: &mut dyn FnMut(IcedRenderElement<R>),
    ) where
        R: AsGlowRenderer + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        if armed > 0.0 {
            self.armed
                .push_render_elements(renderer, center, scale, armed, push);
        }
        if armed < 1.0 {
            self.pending
                .push_render_elements(renderer, center, scale, 1.0, push);
        }
    }
}

impl<P: Program + Send + 'static> Floating<P> {
    fn from_program(
        program: P,
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> Self {
        let elem = IcedElement::new(program, Size::from((1, 1)), evlh, theme);
        let size = elem.minimum_size();
        elem.resize(size);
        elem.output_enter(output, Rectangle::default() /*unused*/);
        Floating { size, elem }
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

#[derive(Debug)]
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

#[derive(Debug)]
pub struct BackArrowInternal {
    armed: bool,
}

impl Program for BackArrowInternal {
    type Message = ();

    fn view(&self) -> cosmic::Element<'_, Self::Message> {
        let armed = self.armed;
        // Its size says the same as its colour.
        let (size, arrow) = if armed { (56, 28) } else { (44, 22) };
        container(icon(from_svg_bytes(CHEVRON).symbolic(true)).size(arrow))
            .center(size)
            .class(theme::Container::custom(move |theme| {
                let cosmic = theme.cosmic();
                let (base, on) = if armed {
                    (cosmic.accent.base, cosmic.accent.on)
                } else {
                    (
                        cosmic.primary(false).component.base,
                        cosmic.primary(false).component.on,
                    )
                };
                container::Style {
                    snap: true,
                    icon_color: Some(on.into()),
                    text_color: Some(on.into()),
                    background: Some(Background::Color(base.into())),
                    border: Border {
                        radius: (size as f32 / 2.0).into(),
                        width: 1.0,
                        color: Color {
                            a: 0.2,
                            ..on.into()
                        },
                    },
                    shadow: Default::default(),
                }
            }))
            .into()
    }
}
