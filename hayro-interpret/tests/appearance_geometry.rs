//! Clip geometry and nesting of directly placed and parsed forms.
mod common;

use hayro_interpret::font::GlyphRun;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, draw_appearance_stream,
};
use hayro_syntax::{
    Pdf,
    object::{ObjectIdentifier, Stream},
};
use kurbo::{Affine, BezPath, Rect, Shape};

#[derive(Default)]
struct Clips {
    depth: usize,
    paths: Vec<(Rect, usize)>,
}

impl<'a> Device<'a> for Clips {
    fn push_clip_path(&mut self, clip: &ClipPath) {
        self.paths.push((clip.path.bounding_box(), self.depth));
    }
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
        self.depth += 1;
    }
    fn pop_transparency_group(&mut self) {
        self.depth -= 1;
    }
    fn pop_clip(&mut self) {}
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
}

#[test]
fn direct_and_parsed_forms_clip_at_the_same_fractional_coordinates() {
    let bbox = [0., 0., 1683.779528, 2834.645669];
    let expected = Rect::new(bbox[0], bbox[1], bbox[2], bbox[3]);
    for (group, depth) in [("", 0), ("/Group << /S /Transparency /I true >>", 1)] {
        let pdf = Pdf::new(common::one_page(
            3000,
            "/Resources << /XObject << /F 5 0 R >> >> /Contents 4 0 R",
            vec![
                common::stream("", b"/F Do"),
                common::stream(
                    &format!(
                        "/Type /XObject /Subtype /Form /BBox [0 0 1683.779528 2834.645669] {group}"
                    ),
                    b"",
                ),
            ],
        ))
        .unwrap();
        let mut parsed = Clips::default();
        common::interpret_first_page(&pdf, InterpreterSettings::default(), &mut parsed);
        let page = &pdf.pages()[0];
        let mut context = Context::new(
            Affine::IDENTITY,
            expected,
            &InterpreterCache::new(),
            pdf.xref(),
            InterpreterSettings::default(),
        );
        let stream = pdf
            .xref()
            .get::<Stream<'_>>(ObjectIdentifier::new(5, 0))
            .unwrap();
        let mut direct = Clips::default();
        draw_appearance_stream(
            &stream,
            bbox,
            Affine::IDENTITY,
            Affine::IDENTITY,
            page.resources(),
            &mut context,
            &mut direct,
        );
        assert_eq!(direct.paths, vec![(expected, depth)]);
        assert_eq!(direct.paths, parsed.paths);
        assert_eq!(direct.depth, 0);
    }
}
