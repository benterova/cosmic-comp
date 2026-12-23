// SPDX-License-Identifier: GPL-3.0-only

use super::clipped_surface::ClippingShader;
use crate::backend::render::element::AsGlowRenderer;
use glam::{Affine2, Mat3, Vec2};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, texture::TextureRenderElement},
        gles::{GlesError, GlesFrame, GlesTexProgram, GlesTexture, Uniform, UniformValue},
        glow::{GlowFrame, GlowRenderer},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Logical, Physical, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
};
use std::borrow::BorrowMut;

/// A texture that is a part of something with rounded corners.
#[derive(Debug)]
pub struct RoundedTexture {
    inner: TextureRenderElement<GlesTexture>,
    program: GlesTexProgram,
    uniforms: Vec<Uniform<'static>>,
}

impl RoundedTexture {
    /// The texture of `inner` is drawn at `place` and belongs to a window at `geometry`, both on
    /// the output. `src` is the part of it that is drawn and `size` its whole size, both in
    /// logical pixels before `transform`.
    #[allow(clippy::too_many_arguments)]
    pub fn new<R: AsGlowRenderer>(
        renderer: &R,
        inner: TextureRenderElement<GlesTexture>,
        place: Rectangle<f64, Logical>,
        src: Rectangle<f64, Logical>,
        size: Size<f64, Logical>,
        transform: Transform,
        geometry: Rectangle<f64, Logical>,
        radius: f64,
    ) -> Self {
        // The same as for a clipped surface
        let vec = |x: f64, y: f64| Vec2::new(x as f32, y as f32);
        let half = Vec2::new(0.5, 0.5);
        let input_to_geo = Mat3::from(
            Affine2::from_translation(half)
                * transform.matrix()
                * Affine2::from_translation(-half)
                * Affine2::from_scale(vec(
                    place.size.w / geometry.size.w,
                    place.size.h / geometry.size.h,
                ))
                * Affine2::from_translation(vec(
                    (place.loc.x - geometry.loc.x) / place.size.w,
                    (place.loc.y - geometry.loc.y) / place.size.h,
                ))
                * Affine2::from_scale(vec(size.w / src.size.w, size.h / src.size.h))
                * Affine2::from_translation(-vec(src.loc.x / size.w, src.loc.y / size.h)),
        );
        let uniforms = vec![
            Uniform::new("geo_size", (geometry.size.w as f32, geometry.size.h as f32)),
            Uniform::new("corner_radius", [radius as f32; 4]),
            Uniform::new(
                "input_to_geo",
                UniformValue::Matrix3x3 {
                    matrices: vec![*AsRef::<[f32; 9]>::as_ref(&input_to_geo)],
                    transpose: false,
                },
            ),
            Uniform::new("noise", UniformValue::_1f(0.0)),
        ];
        RoundedTexture {
            inner,
            program: ClippingShader::get(renderer),
            uniforms,
        }
    }

    pub fn draw(
        &self,
        frame: &mut GlowFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        BorrowMut::<GlesFrame>::borrow_mut(frame)
            .override_default_tex_program(self.program.clone(), self.uniforms.clone());
        let result = RenderElement::<GlowRenderer>::draw(
            &self.inner,
            frame,
            src,
            dst,
            damage,
            opaque_regions,
            cache,
        );
        BorrowMut::<GlesFrame>::borrow_mut(frame).clear_tex_program_override();
        result
    }
}

impl Element for RoundedTexture {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }
    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        // The corners are not, and the rest is not worth the effort.
        OpaqueRegions::default()
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}
