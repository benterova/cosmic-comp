// SPDX-License-Identifier: GPL-3.0-only

//! What appears next to the finger during a gesture and says what it will do.

use crate::{
    backend::render::element::AsGlowRenderer,
    fl,
    shell::app_info::{AppInfo, app_info},
    utils::iced::{IcedElement, IcedRenderElement, Program},
};
use calloop::LoopHandle;
use cosmic::{
    Apply,
    font::Font,
    iced::core::{Alignment, Background, Border, Color, font::Weight, text::Wrapping},
    theme,
    widget::{container, icon, icon::from_svg_bytes, row, text},
};
use smithay::{
    backend::renderer::ImportMem,
    desktop::space::SpaceElement,
    output::Output,
    utils::{Logical, Point, Rectangle, Size},
};

/// Not from the icon theme: it must be there.
const CHEVRON: &[u8] = include_bytes!("../../../resources/icons/back-symbolic.svg");

/// A small element that takes no input and can be drawn anywhere on the output
#[derive(Debug)]
pub struct Floating<P: Program + Send + 'static> {
    size: Size<i32, Logical>,
    elem: IcedElement<P>,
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

/// Icon and name of an application, above its card in the overview
pub type AppLabel = Floating<AppLabelInternal>;

impl AppLabel {
    /// `title` is used if nothing is known about the application.
    pub fn for_app(
        app_id: &str,
        title: String,
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> AppLabel {
        let program = AppLabelInternal {
            app: app_info(app_id).unwrap_or(AppInfo {
                name: title,
                icon: String::new(),
            }),
        };
        Floating::from_program(program, output, evlh, theme)
    }
}

/// The icon of an application that is starting
pub type SplashIcon = Floating<SplashIconInternal>;

impl SplashIcon {
    /// `None` if there is no such application.
    pub fn for_app(
        app_id: &str,
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> Option<SplashIcon> {
        let program = SplashIconInternal(app_info(app_id)?.icon);
        Some(Floating::from_program(program, output, evlh, theme))
    }
}

/// A button in the overview
pub type RowButton = Floating<RowButtonInternal>;

impl RowButton {
    pub fn new(
        label: String,
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> RowButton {
        Floating::from_program(RowButtonInternal(label), output, evlh, theme)
    }
}

/// In place of the cards in the overview if there are none
pub type EmptyText = Floating<EmptyTextInternal>;

impl EmptyText {
    pub fn no_apps(
        output: &Output,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: cosmic::Theme,
    ) -> EmptyText {
        Floating::from_program(EmptyTextInternal, output, evlh, theme)
    }
}

impl<P: Program + Send + 'static> Floating<P> {
    pub fn size(&self) -> Size<i32, Logical> {
        self.size
    }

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

/// `icon` is a name in the icon theme or a path.
fn app_icon(icon: &str, size: u16) -> icon::Icon {
    match icon {
        "" => icon::from_name("application-default").size(size).icon(),
        path if path.starts_with('/') => icon::icon(icon::from_path(path.into())).size(size),
        name => icon::from_name(name)
            .size(size)
            .fallback(Some(icon::IconFallback::Names(vec![
                "application-default".into(),
            ])))
            .icon(),
    }
}

#[derive(Debug)]
pub struct SplashIconInternal(String);

impl Program for SplashIconInternal {
    type Message = ();

    fn view(&self) -> cosmic::Element<'_, Self::Message> {
        app_icon(&self.0, 96).into()
    }
}

#[derive(Debug)]
pub struct AppLabelInternal {
    app: AppInfo,
}

impl Program for AppLabelInternal {
    type Message = ();

    fn view(&self) -> cosmic::Element<'_, Self::Message> {
        const LONGEST: usize = 40;
        let mut name = self.app.name.clone();
        if let Some((end, _)) = name.char_indices().nth(LONGEST) {
            name.truncate(end);
            name.push('…');
        }
        let icon = app_icon(&self.app.icon, 20);
        let font = Font {
            weight: Weight::Medium,
            ..cosmic::font::default()
        };
        row([
            icon.into(),
            text(name)
                .size(15)
                .font(font)
                .wrapping(Wrapping::None)
                .into(),
        ])
        .spacing(8)
        .align_y(Alignment::Center)
        .apply(container)
        // What is behind it is dimmed, in light mode as well.
        .class(theme::Container::custom(|_| container::Style {
            text_color: Some(Color::WHITE),
            icon_color: Some(Color::WHITE),
            ..Default::default()
        }))
        .into()
    }
}

#[derive(Debug)]
pub struct EmptyTextInternal;

impl Program for EmptyTextInternal {
    type Message = ();

    fn view(&self) -> cosmic::Element<'_, Self::Message> {
        text(fl!("recents-empty"))
            .size(18)
            .wrapping(Wrapping::None)
            .apply(container)
            .class(theme::Container::custom(|_| container::Style {
                text_color: Some(Color {
                    a: 0.8,
                    ..Color::WHITE
                }),
                ..Default::default()
            }))
            .into()
    }
}

#[derive(Debug)]
pub struct RowButtonInternal(String);

impl Program for RowButtonInternal {
    type Message = ();

    fn view(&self) -> cosmic::Element<'_, Self::Message> {
        text(self.0.clone())
            .size(15)
            .wrapping(Wrapping::None)
            .apply(container)
            .padding([14, 28])
            .class(theme::Container::custom(|_| container::Style {
                snap: true,
                text_color: Some(Color::WHITE),
                background: Some(Background::Color(Color {
                    a: 0.16,
                    ..Color::WHITE
                })),
                border: Border {
                    radius: 100.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }))
            .into()
    }
}
