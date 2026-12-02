//! Memory used to fit an image with a short first row to a small grid.
use hayro_interpret::font::GlyphRun;
use hayro_interpret::{
    BlendMode, ClipPath, Device, DrawMode, DrawProps, Image, ImageDrawProps, ImageRequest,
    InterpreterSettings, Plane, SoftMask,
};
use hayro_syntax::Pdf;
use kurbo::BezPath;

#[path = "../../hayro-syntax/tests/common/allocations.rs"]
mod allocations;
mod common;

struct Record<F>(F);

impl<'a, F: FnMut(Image<'a, '_>)> Device<'a> for Record<F> {
    fn draw_image(&mut self, image: Image<'a, '_>, _: ImageDrawProps<'a>) {
        (self.0)(image);
    }
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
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
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

#[test]
fn a_small_fit_holds_only_stored_samples_and_output() {
    for width in [1024, 8192, 65536] {
        let pdf = Pdf::new(common::one_page(32,
            "/Contents 4 0 R /Resources << /XObject << /I 5 0 R >> >>", vec![
                common::stream("", b"/I Do"),
                common::stream(&format!("/Subtype /Image /Width {width} /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Decode [1 0]"), &[255; 32]),
            ])).unwrap();
        let mut asset = None;
        let mut record = Record(|image: Image<'_, '_>| {
            if let Image::Raster(image) = image {
                asset = Some(image.asset());
            }
        });
        common::interpret_first_page(&pdf, InterpreterSettings::default(), &mut record);
        let asset = asset.unwrap();
        let (result, used) = allocations::measure(|| {
            asset
                .open(None)
                .unwrap()
                .request(&ImageRequest {
                    plane: Plane::Image,
                    grid: (2, 1),
                    window: [0, 0, 2, 1],
                    cancel: None,
                })
                .unwrap()
        });
        let half = width / 2;
        assert_eq!(
            result.data,
            [((255 * (half - 32) + half / 2) / half) as u8, 255]
        );
        assert!(used.peak < 16_384, "width {width}: {used:?}");
    }
}

#[test]
fn extraction_callbacks_return_only_stored_rows() {
    for dict in [
        "/ColorSpace /DeviceGray /BitsPerComponent 8",
        "/ImageMask true /BitsPerComponent 1",
    ] {
        let pdf = Pdf::new(common::one_page(
            32,
            "/Contents 4 0 R /Resources << /XObject << /I 5 0 R >> >>",
            vec![
                common::stream("", b"/I Do"),
                common::stream(
                    &format!("/Subtype /Image /Width 1 /Height 1000000 {dict}"),
                    &[0],
                ),
            ],
        ))
        .unwrap();
        let mut dims = None;
        let mut record = Record(|image: Image<'_, '_>| {
            let (_, used) = allocations::measure(|| match image {
                Image::Raster(r) => r.with_rgba(
                    |d, _| {
                        let hayro_interpret::ImageData::Luma(d) = d else {
                            panic!()
                        };
                        dims = Some((d.width, d.height, d.data.len()));
                    },
                    None,
                ),
                Image::Stencil(s) => {
                    s.with_stencil(|d, _| dims = Some((d.width, d.height, d.data.len())), None);
                }
            });
            assert!(used.peak < 64 * 1024, "{used:?}");
        });
        common::interpret_first_page(&pdf, InterpreterSettings::default(), &mut record);
        assert_eq!(dims, Some((1, 1, 1)));
    }
}

fn asset(dict: &str, data: &[u8]) -> hayro_interpret::ImageAsset {
    image_asset(dict, data, None)
}

fn image_asset(
    dict: &str,
    data: &[u8],
    mask: Option<(&str, &[u8])>,
) -> hayro_interpret::ImageAsset {
    let mut objects = vec![
        common::stream("", b"/I Do"),
        common::stream(
            &format!("/Subtype /Image /ColorSpace /DeviceGray {dict}"),
            data,
        ),
    ];
    if let Some((dict, data)) = mask {
        objects.push(common::stream(
            &format!("/Subtype /Image /ColorSpace /DeviceGray {dict}"),
            data,
        ));
    }
    let pdf = Pdf::new(common::one_page(
        32,
        "/Contents 4 0 R /Resources << /XObject << /I 5 0 R >> >>",
        objects,
    ))
    .unwrap();
    let mut asset = None;
    common::interpret_first_page(
        &pdf,
        InterpreterSettings::default(),
        &mut Record(|image: Image<'_, '_>| {
            if let Image::Raster(r) = image {
                asset = Some(r.asset());
            }
        }),
    );
    asset.unwrap()
}

#[test]
fn whole_codecs_check_working_planes_before_allocation() {
    let jpx = include_bytes!("../../hayro-jpeg2000/tests/streams/codestream_levels_8.j2k");
    for (dict, data, min) in [
        (
            "/Width 128 /Height 96 /BPC 8 /Filter /JPXDecode",
            jpx.as_slice(),
            128 * 96 * 5,
        ),
        (
            "/Width 4096 /Height 2048 /BPC 1 /Filter /CCITTFaxDecode /DecodeParms << /Columns 4096 >>",
            &[0x35, 0x14],
            4096 * 2048 / 8,
        ),
    ] {
        let image = asset(dict, data);
        let (opened, used) =
            allocations::measure(|| image.open_with_budget(None, |bytes| bytes < min));
        assert!(
            matches!(opened, Err(hayro_interpret::RequestError::Budget)),
            "{dict}"
        );
        assert!(used.largest < min, "{dict}: {used:?}");
    }
}

#[test]
fn request_scratch_covers_filter_and_keyed_conversion_allocations() {
    for (dict, data, grid, window) in [
        (
            "/Width 8192 /Height 32 /BPC 8 /Filter /FlateDecode /DecodeParms << /Columns 8192 /Predictor 12 >>",
            include_bytes!("fixtures/predicted-rows.zlib").as_slice(),
            (8192, 32),
            [0, 0, 1, 1],
        ),
        (
            "/Width 65536 /Height 1 /BPC 4 /Mask [0 0]",
            &[0x12; 32768],
            (1, 1),
            [0, 0, 1, 1],
        ),
    ] {
        let image = asset(dict, data);
        let mut source = image.open(None).unwrap();
        let scratch = source.request_scratch(Plane::Image, grid).unwrap()(window);
        let (_, used) = allocations::measure(|| {
            drop(
                source
                    .request(&ImageRequest {
                        plane: Plane::Image,
                        grid,
                        window,
                        cancel: None,
                    })
                    .unwrap(),
            )
        });
        assert!(used.peak <= scratch, "{dict}: {used:?} > {scratch}");
        assert!(
            used.held <= source.checkpoint_bytes(),
            "{dict}: {used:?} > {}",
            source.checkpoint_bytes()
        );
    }
}

#[test]
fn scratch_covers_a_backward_read_after_failed_spill() {
    if std::env::var_os("HAYRO_TEST_FAILED_SPILL").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "scratch_covers_a_backward_read_after_failed_spill",
            ])
            .env("HAYRO_TEST_FAILED_SPILL", "1")
            .env("TMPDIR", std::env::current_exe().unwrap())
            .env("TMP", std::env::current_exe().unwrap())
            .env("TEMP", std::env::current_exe().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let image = asset(
        "/Width 8192 /Height 32 /BPC 8 /Filter /FlateDecode /DecodeParms << /Columns 8192 /Predictor 12 >>",
        include_bytes!("fixtures/predicted-rows.zlib"),
    );
    let mut source = image.open(None).unwrap();
    let grid = (8192, 32);
    for y in [31, 0] {
        let window = [0, y, 1, y + 1];
        let scratch = source.request_scratch(Plane::Image, grid).unwrap()(window);
        let (region, used) = allocations::measure(|| {
            source
                .request(&ImageRequest {
                    plane: Plane::Image,
                    grid,
                    window,
                    cancel: None,
                })
                .unwrap()
        });
        assert!(region.rows_decoded > 0);
        assert!(used.peak <= scratch, "{y}: {used:?} > {scratch}");
    }
}

#[test]
fn progressive_budget_denial_does_not_retry_whole_frame() {
    let image = asset(
        "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode",
        include_bytes!("fixtures/progressive-gray.jpg"),
    );
    assert!(
        image
            .open_with_budget(None, |bytes| bytes < 512 * 512 * 3)
            .unwrap()
            .is_streamed()
    );
    let refused = std::cell::Cell::new(false);
    let header = std::cell::OnceCell::new();
    let (result, used) = allocations::measure(|| {
        image.open_with_budget(None, |bytes| {
            assert!(!refused.get());
            refused.set(bytes > *header.get_or_init(|| bytes));
            !refused.get()
        })
    });
    assert!(matches!(result, Err(hayro_interpret::RequestError::Budget)));
    assert!(used.largest < 512 * 512);
}

#[test]
fn large_progressive_image_reaches_the_final_row_with_a_strip_budget() {
    let image = asset(
        "/Width 6000 /Height 6000 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
        include_bytes!("fixtures/progressive-6000x6000.jpg"),
    );
    for size in [750, 6000] {
        let grid = (size, size);
        for budget in [16 << 20, 256 << 20] {
            let (region, used) = allocations::measure(|| {
                let mut source = image
                    .open_with_budget(Some(grid), |bytes| bytes <= budget)
                    .unwrap();
                assert!(source.is_streamed());
                assert_eq!(
                    (source.layout().image.width, source.layout().image.height),
                    grid
                );
                let result = source
                    .request(&ImageRequest {
                        plane: Plane::Image,
                        grid,
                        window: [0, size - 1, size, size],
                        cancel: None,
                    })
                    .unwrap();
                assert!(source.checkpoint_bytes() <= budget);
                result
            });
            assert!(used.peak <= budget, "{size}: {used:?}");
            assert_eq!(region.rows_decoded, size);
            assert_eq!(region.data, vec![127; size as usize * 3]);
        }
    }
}

#[test]
fn reduced_jpx_samples_span_the_declared_image() {
    let image = asset(
        "/Width 128 /Height 96 /BPC 8 /Filter /JPXDecode",
        include_bytes!("../../hayro-jpeg2000/tests/streams/codestream_levels_8.j2k"),
    );
    let source = image.open(Some((32, 24))).unwrap();
    let plane = source.layout().image;
    assert!(plane.width < 128 && plane.height < 96);
    assert_eq!(
        plane.to_image,
        (128. / f64::from(plane.width), 96. / f64::from(plane.height))
    );
}

#[test]
fn scaled_progressive_crop_matches_pixels_and_drawing_extent() {
    let image = asset(
        "/Width 65 /Height 67 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
        include_bytes!("../../hayro-syntax/tests/fixtures/progressive-65x67.jpg"),
    );
    for denominator in [2, 4, 8] {
        let grid = (65_u32.div_ceil(denominator), 67_u32.div_ceil(denominator));
        let mut source = image.open(Some(grid)).unwrap();
        let request = |window| ImageRequest {
            plane: Plane::Image,
            grid,
            window,
            cancel: None,
        };
        let window = [1, 2, grid.0 - 1, grid.1 - 1];
        let crop = source.request(&request(window)).unwrap();
        let full = source.request(&request([0, 0, grid.0, grid.1])).unwrap();
        let expected: Vec<_> = (window[1]..window[3])
            .flat_map(|y| {
                let start = ((y * grid.0 + window[0]) * 3) as usize;
                &full.data[start..start + ((window[2] - window[0]) * 3) as usize]
            })
            .copied()
            .collect();
        assert_eq!(crop.data, expected);
        let scale = kurbo::Affine::scale(f64::from(denominator));
        assert_eq!(crop.to_image, scale * kurbo::Affine::translate((1., 2.)));
    }
}

#[test]
fn opening_prefixed_images_checks_space_before_collecting_the_entire_prefix() {
    let jpeg = include_bytes!("fixtures/progressive-gray.jpg");
    let mask_jpeg = "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode";
    let jpx = include_bytes!("../../hayro-jpeg2000/tests/streams/codestream_levels_8.j2k");
    let mask_jpx = "/Width 128 /Height 96 /BPC 8 /Filter /JPXDecode";

    let mut hex = Vec::new();
    use std::io::Write;
    for b in jpeg {
        write!(&mut hex, "{b:02x}").unwrap();
    }
    hex.resize(6 << 20, b'0');
    for (dict, mask, limit) in [
        (
            "/Width 8 /Height 1 /BPC 1 /Filter [/ASCIIHexDecode /CCITTFaxDecode] /SMask 6 0 R",
            (mask_jpeg, jpeg.as_slice()),
            512 << 10,
        ),
        (
            "/Width 512 /Height 512 /BPC 8 /Filter [/CCITTFaxDecode /DCTDecode] /SMask 6 0 R",
            (mask_jpx, jpx.as_slice()),
            2 << 20,
        ),
        (
            "/Width 512 /Height 512 /BPC 8 /Filter [/ASCIIHexDecode /DCTDecode] /SMask 6 0 R",
            (mask_jpx, jpx.as_slice()),
            2 << 20,
        ),
    ] {
        let asset = image_asset(dict, &hex, Some(mask));
        let (opened, used) =
            allocations::measure(|| asset.open_with_budget(None, |bytes| bytes <= limit));
        assert!(
            matches!(opened, Err(hayro_interpret::RequestError::Budget)),
            "{dict}"
        );
        assert!(used.peak <= limit, "{dict}: {used:?}");
    }
}

#[test]
fn whole_image_decode_uses_the_admitted_prefix() {
    use std::io::Write;
    let jpeg = include_bytes!("fixtures/baseline-24x16.jpg");
    let mut hex = Vec::new();
    for b in jpeg {
        write!(&mut hex, "{b:02x}").unwrap();
    }
    hex.resize(6 << 20, b'0');
    let asset = image_asset(
        "/Width 24 /Height 16 /BPC 8 /CS /DeviceRGB /Filter [/ASCIIHexDecode /DCTDecode] /SMask 6 0 R",
        &hex,
        Some((
            "/Width 128 /Height 96 /BPC 8 /Filter /JPXDecode",
            include_bytes!("../../hayro-jpeg2000/tests/streams/codestream_levels_8.j2k"),
        )),
    );
    let limit = (3 << 20) + (512 << 10);
    let (source, used) = allocations::measure(|| {
        asset
            .open_with_budget(None, |bytes| bytes <= limit)
            .unwrap()
    });
    assert!(!source.is_streamed());
    assert!(used.peak <= limit, "{used:?}");
    assert!(used.allocated <= 8 * limit, "{used:?}");
}

#[test]
fn malformed_mask_prefix_preserves_the_decoded_color_plane() {
    let source = image_asset(
        "/Width 24 /Height 16 /BPC 8 /CS /DeviceRGB /Filter /DCTDecode /SMask 6 0 R",
        include_bytes!("fixtures/baseline-24x16.jpg"),
        Some((
            "/Width 24 /Height 16 /BPC 8 /Filter [/ASCIIHexDecode /JPXDecode]",
            b"broken",
        )),
    )
    .open(None)
    .unwrap();
    assert_eq!(
        source.layout().image.format,
        hayro_interpret::PixelFormat::Rgb
    );
    assert!(source.layout().mask.is_none());
}
