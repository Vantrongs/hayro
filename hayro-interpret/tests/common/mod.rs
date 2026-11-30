//! Writes small PDF files and interprets their first page.

// Each test crate uses a different part of this module.
#![allow(dead_code, unused_imports)]

use hayro_interpret::font::GlyphRun;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::pattern::{Pattern, ShadingPattern};
use hayro_interpret::{
    BlendMode, ClipPath, DrawMode, DrawProps, Image, ImageDrawProps, Paint, SoftMask,
};
use hayro_interpret::{Context, Device, InterpreterCache, InterpreterSettings, interpret_page};
use kurbo::{Affine, BezPath, Rect};

mod fixtures;
pub(crate) use fixtures::{file, one_page, stream};

/// Interprets the first page of `pdf` into `device` in PDF user space (y up), so
/// coordinates read like the numbers in the file.
pub(crate) fn interpret_first_page<'a>(
    pdf: &'a Pdf,
    settings: InterpreterSettings,
    device: &mut impl Device<'a>,
) {
    let page = &pdf.pages()[0];
    let (w, h) = page.render_dimensions();
    let cache = InterpreterCache::new();
    let mut ctx = Context::new(
        Affine::IDENTITY,
        Rect::new(0.0, 0.0, f64::from(w), f64::from(h)),
        &cache,
        page.xref(),
        settings,
    );
    interpret_page(page, &mut ctx, device);
}

pub(crate) fn shadings(pdf: &Pdf) -> Vec<ShadingPattern> {
    let mut device = Shadings::default();
    interpret_first_page(pdf, InterpreterSettings::default(), &mut device);
    device.0
}

#[derive(Default)]
struct Shadings(Vec<ShadingPattern>);

impl<'a> Device<'a> for Shadings {
    fn draw_path(&mut self, _: &BezPath, props: DrawProps<'a>, _: &DrawMode) {
        if let Paint::Pattern(p) = &props.paint
            && let Pattern::Shading(s) = p.as_ref()
        {
            self.0.push(s.clone());
        }
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}
