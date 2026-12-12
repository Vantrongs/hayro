//! Memory used to fit an image with a short first row to a small grid.
use hayro_interpret::font::GlyphRun;
use hayro_interpret::{
    BlendMode, ClipPath, Device, DrawMode, DrawProps, Image, ImageDrawProps, ImageRequest,
    InterpreterSettings, Plane, SoftMask,
};
use hayro_syntax::Pdf;
use kurbo::BezPath;

#[path = "common/allocations.rs"]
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
    from_objects(objects)
}

fn from_objects(objects: Vec<Vec<u8>>) -> hayro_interpret::ImageAsset {
    let pdf = Pdf::new(common::one_page(
        32,
        "/Contents 4 0 R /Resources << /XObject << /I 5 0 R >> >>",
        objects,
    ))
    .unwrap();
    from_pdf(&pdf)
}

fn from_pdf(pdf: &Pdf) -> hayro_interpret::ImageAsset {
    let mut asset = None;
    common::interpret_first_page(
        pdf,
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
    static MASKED_PIXELS: [u8; 32768] = [0x12; 32768];
    for (dict, data, grid, window) in [
        (
            "/Width 8192 /Height 32 /BPC 8 /Filter /FlateDecode /DecodeParms << /Columns 8192 /Predictor 12 >>",
            include_bytes!("fixtures/predicted-rows.zlib").as_slice(),
            (8192, 32),
            [0, 0, 1, 1],
        ),
        (
            "/Width 65536 /Height 1 /BPC 4 /Mask [0 0]",
            MASKED_PIXELS.as_slice(),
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
            );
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
fn scratch_covers_rewinding_the_window() {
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
    assert!(!source.is_region_indexed(Plane::Image));
    assert!(!source.has_pending_overview(Plane::Image));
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

fn baseline(interval: u16, sampling: jpeg_encoder::SamplingFactor) -> Vec<u8> {
    encoded_baseline(547, 99, interval, sampling)
}

fn encoded_baseline(
    width: u16,
    height: u16,
    interval: u16,
    sampling: jpeg_encoder::SamplingFactor,
) -> Vec<u8> {
    encoded_jpeg(width, height, interval, sampling, false)
}

fn encoded_jpeg(
    width: u16,
    height: u16,
    interval: u16,
    sampling: jpeg_encoder::SamplingFactor,
    progressive: bool,
) -> Vec<u8> {
    let pixels: Vec<_> = (0..usize::from(width) * usize::from(height) * 3)
        .map(|i| (i ^ (i / 91)) as u8)
        .collect();
    let mut jpeg = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 83);
    encoder.set_progressive(progressive);
    encoder.set_restart_interval(interval);
    encoder.set_sampling_factor(sampling);
    encoder
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    jpeg.extend_from_slice(b" \r\n\t");
    jpeg
}

fn jpeg_request(grid: (u32, u32), window: [u32; 4]) -> ImageRequest<'static> {
    ImageRequest {
        plane: Plane::Image,
        grid,
        window,
        cancel: None,
    }
}

#[test]
fn warm_single_pixel_jpeg_crops_fit_the_reduced_scale_quotes() {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
    for (space, color, channels) in [
        ("DeviceRGB", ColorType::Rgb, 3),
        ("DeviceGray", ColorType::Luma, 1),
    ] {
        let mut jpeg = Vec::new();
        let mut encoder = Encoder::new(&mut jpeg, 83);
        encoder.set_sampling_factor(SamplingFactor::R_4_4_4);
        encoder
            .encode(&vec![128; 32 * 32 * channels], 32, 32, color)
            .unwrap();
        let asset = asset(
            &format!("/Width 32 /Height 32 /CS /{space} /BPC 8 /Filter /DCTDecode"),
            &jpeg,
        );
        for pitch in [8, 4, 2] {
            let grid = (32 / pitch, 32 / pitch);
            let mut source = asset.open_for_regions(Some(grid), |_| true).unwrap();
            assert_eq!(
                source.layout().image.to_image,
                (f64::from(pitch), f64::from(pitch))
            );
            source
                .request(&jpeg_request(grid, [0, 0, grid.0, grid.1]))
                .unwrap();
            let req = jpeg_request(grid, [2, 2, 3, 3]);
            let quote = source.request_scratch(req.plane, grid).unwrap()(req.window);
            let (part, used) = allocations::measure(|| source.request(&req).unwrap());
            assert!(used.peak <= quote, "{space} 1/{pitch}: {used:?} > {quote}");
            let quote = source
                .request_with_overview_scratch(req.plane, grid)
                .unwrap()(req.window);
            let ((again, overview), used) =
                allocations::measure(|| source.request_with_overview(&req).unwrap());
            assert!(used.peak <= quote, "{space} 1/{pitch}: {used:?} > {quote}");
            assert_eq!(part.data, again.data);
            assert!(overview.is_none());
        }
    }
}

#[test]
fn jpeg_overview_and_reverse_crops_share_the_index_across_scales() {
    for interval in [0, 7] {
        let data = baseline(interval, jpeg_encoder::SamplingFactor::R_4_2_0);
        let asset = asset(
            "/Width 547 /Height 99 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
            &data,
        );
        let mut indexed = asset.open_for_regions(Some((1, 1)), |_| true).unwrap();
        for d in [8, 4, 2, 1, 8] {
            let grid = (547_u32.div_ceil(d), 99_u32.div_ceil(d));
            let (w, h) = grid;
            let full = jpeg_request(grid, [0, 0, w, h]);
            let expected = asset.open(Some(grid)).unwrap().request(&full).unwrap();
            assert!(indexed.retarget_jpeg(Some(grid)));
            if d == 8 {
                assert_eq!(indexed.request(&full).unwrap().data, expected.data);
            }
            assert_eq!(indexed.layout().image.to_image, (d as f64, d as f64));
            for (x, y) in [
                (w - 7, h - 5),
                (0, 0),
                (w - 7, 0),
                (0, h - 5),
                (w / 2, h / 2),
            ] {
                let region = indexed
                    .request(&jpeg_request(grid, [x, y, x + 7, y + 5]))
                    .unwrap();
                assert_eq!(region.rows_decoded, 5);
                let reference: Vec<_> = expected
                    .data
                    .chunks_exact(w as usize * 3)
                    .skip(y as usize)
                    .take(5)
                    .flat_map(|row| &row[x as usize * 3..(x + 7) as usize * 3])
                    .copied()
                    .collect();
                assert_eq!(
                    region.data, reference,
                    "interval {interval}, scale 1/{d}, crop {x},{y}"
                );
            }
        }
    }
}

#[test]
fn one_bin_full_extent_stays_within_the_cold_request_budget() {
    use jpeg_encoder::SamplingFactor::{F_4_1, R_4_2_0};
    const LIMIT: usize = 2 << 20;
    for (sampling, supported) in [(R_4_2_0, true), (F_4_1, false)] {
        let data = encoded_baseline(1024, 1025, 0, sampling);
        let asset = asset(
            "/Width 1024 /Height 1025 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
            &data,
        );
        let req = jpeg_request((1, 1), [0, 0, 1, 1]);
        let mut sequential = asset.open(None).unwrap();
        let expected = sequential.request(&req).unwrap();
        let mut source = asset.open_for_regions(None, |n| n <= LIMIT).unwrap();
        let scratch = source.request_scratch(req.plane, req.grid).unwrap()(req.window);
        assert!(scratch <= LIMIT, "{sampling:?}: {scratch}");
        let (actual, used) = allocations::measure(|| source.request(&req).unwrap());
        assert!(used.peak <= scratch, "{sampling:?}: {used:?} > {scratch}");
        assert_eq!(actual.data, expected.data);
        assert_eq!(source.retarget_jpeg(None), supported);
        let mut generous = asset.open_for_regions(None, |_| true).unwrap();
        let full = generous.request_scratch(req.plane, req.grid).unwrap()(req.window);
        if supported {
            let frame_bytes = 1024 * 1025 * 3;
            assert_eq!(full, scratch);
            assert!(used.largest < frame_bytes);
            assert!(generous.has_pending_overview(Plane::Image));
            let ((result, overview), fused) =
                allocations::measure(|| generous.request_with_overview(&req).unwrap());
            assert_eq!(overview.unwrap().data.len(), frame_bytes);
            assert_eq!(fused.largest, frame_bytes);
            assert_eq!(result.data, expected.data);
            assert!(!generous.has_pending_overview(Plane::Image));
        } else {
            assert_eq!(full, scratch);
            let fresh = asset.open(None).unwrap();
            assert_eq!(
                full,
                fresh.request_scratch(req.plane, req.grid).unwrap()(req.window)
            );
        }
    }
}

#[test]
fn a_large_native_extent_uses_bands_even_with_an_unrestricted_opener() {
    let mut jpeg = baseline(0, jpeg_encoder::SamplingFactor::R_4_2_0);
    let sof = jpeg.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
    jpeg[sof + 5..sof + 7].copy_from_slice(&16_000_u16.to_be_bytes());
    jpeg[sof + 7..sof + 9].copy_from_slice(&24_000_u16.to_be_bytes());
    let asset = asset(
        "/Width 24000 /Height 16000 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
        &jpeg,
    );
    let bounded = asset.open_for_regions(None, |n| n <= 32 << 20).unwrap();
    let unrestricted = asset.open_for_regions(None, |_| true).unwrap();
    let scratch = |s: &hayro_interpret::ImageSource| {
        s.request_scratch(Plane::Image, (1, 1)).unwrap()([0, 0, 1, 1])
    };
    assert!(unrestricted.is_region_indexed(Plane::Image));
    assert!(!unrestricted.has_pending_overview(Plane::Image));
    assert!(scratch(&unrestricted) < 32 << 20);
    assert_eq!(scratch(&bounded), scratch(&unrestricted));
    let eighth = Some((3000, 2000));
    let bounded = asset.open_for_regions(eighth, |n| n <= 8 << 20).unwrap();
    let unrestricted = asset.open_for_regions(eighth, |_| true).unwrap();
    assert!(bounded.is_region_indexed(Plane::Image));
    assert!(!bounded.has_pending_overview(Plane::Image));
    assert!(unrestricted.has_pending_overview(Plane::Image));
    assert_eq!(scratch(&unrestricted), scratch(&bounded));
    assert_eq!(unrestricted.overview_grid(Plane::Image), eighth);
}

fn gray_jpeg() -> Vec<u8> {
    gray_jpeg_with_interval(0)
}

fn gray_jpeg_with_interval(interval: u16) -> Vec<u8> {
    let mut jpeg = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 80);
    encoder.set_restart_interval(interval);
    encoder
        .encode(&[128; 64], 8, 8, jpeg_encoder::ColorType::Luma)
        .unwrap();
    jpeg
}

const GRAY_JPEG_DICT: &str = "/Width 8 /Height 8 /BPC 8 /Filter /DCTDecode";

fn separate_gray_jpegs(jpeg: &[u8]) -> hayro_interpret::ImageAsset {
    image_asset(
        &format!("{GRAY_JPEG_DICT} /SMask 6 0 R"),
        jpeg,
        Some((&format!("{GRAY_JPEG_DICT} /Interpolate true"), jpeg)),
    )
}

#[test]
fn jpeg_index_scratch_accounts_for_two_byte_restart_markers() {
    use hayro_syntax::object::{
        Dict,
        stream::{ImageDecodeParams, JpegRows},
    };

    let mut jpeg = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 80);
    encoder.set_restart_interval(1024);
    encoder
        .encode(
            &vec![128; 520 * 136],
            520,
            136,
            jpeg_encoder::ColorType::Luma,
        )
        .unwrap();
    jpeg.insert(2, 0xff);
    let params = ImageDecodeParams {
        width: 520,
        height: 136,
        ..Default::default()
    };
    let scratch = |extent: usize| {
        let mut padded = jpeg.clone();
        let eoi = padded.len() - 2;
        padded.splice(eoi..eoi, std::iter::repeat_n(0xff, extent - padded.len()));
        JpegRows::new(padded.into(), &Dict::default(), &params, None)
            .unwrap()
            .index_scratch()
            .unwrap()
            .unwrap()
    };
    let below = scratch(2047);
    let at = scratch(2048);
    assert!(at > below);
    assert_eq!(scratch(4096), at);
}

#[test]
fn large_restart_interval_fits_a_small_index_budget() {
    let grid = (256, 2048);
    let jpeg = encoded_baseline(256, 2048, 1024, jpeg_encoder::SamplingFactor::R_4_4_4);
    let asset = asset(
        "/Width 256 /Height 2048 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
        &jpeg,
    );
    let limit = 416 << 10;
    let (indexed, opened) =
        allocations::measure(|| asset.open_for_regions(None, |bytes| bytes <= limit));
    let mut indexed = indexed.unwrap();
    assert!(opened.peak <= limit, "{opened:?}");
    assert!(indexed.is_region_indexed(Plane::Image));
    let mut sequential = asset.open(None).unwrap();
    for window in [[8, 250, 18, 265], [211, 2040, 256, 2048]] {
        let req = jpeg_request(grid, window);
        assert_eq!(
            indexed.request(&req).unwrap().data,
            sequential.request(&req).unwrap().data
        );
    }
}

#[test]
fn jpeg_overview_cap_includes_exactly_32_mib() {
    const CAP: usize = 32 << 20;
    let mut jpeg = gray_jpeg();
    let sof = jpeg.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
    for (width, height, bytes) in [(8192_u16, 4096_u16, CAP), (8283, 4051, CAP + 1)] {
        assert_eq!(usize::from(width) * usize::from(height), bytes);
        jpeg[sof + 5..sof + 7].copy_from_slice(&height.to_be_bytes());
        jpeg[sof + 7..sof + 9].copy_from_slice(&width.to_be_bytes());
        let asset = asset(
            &format!("/Width {width} /Height {height} /BPC 8 /Filter /DCTDecode"),
            &jpeg,
        );
        let admitted = asset.open_for_regions(None, |_| true).unwrap();
        let bounded = asset.open_for_regions(None, |n| n < CAP).unwrap();
        assert!(admitted.is_region_indexed(Plane::Image));
        assert!(bounded.is_region_indexed(Plane::Image));
        assert_eq!(admitted.has_pending_overview(Plane::Image), bytes == CAP);
        assert!(!bounded.has_pending_overview(Plane::Image));
    }
}

#[test]
fn each_plane_has_an_independent_coarse_overview() {
    let pair = separate_gray_jpegs(&gray_jpeg());
    let mut source = pair.open_for_regions(None, |_| true).unwrap();
    for plane in [Plane::Image, Plane::Mask] {
        assert_eq!(source.overview_grid(plane), Some((1, 1)));
        let (part, overview) = source
            .request_with_overview(&ImageRequest {
                plane,
                ..jpeg_request((8, 8), [2, 3, 4, 5])
            })
            .unwrap();
        assert_eq!(part.data, [128; 4]);
        let overview = overview.unwrap();
        assert_eq!(overview.data, [128]);
        assert!(part.rows_decoded > 0 && part.mcus_decoded > 0);
        assert_eq!(
            (
                overview.rows_decoded,
                overview.mcus_decoded,
                overview.bytes_inflated
            ),
            (0, 0, 0)
        );
        assert_eq!(source.overview_grid(plane), None);
    }
}

#[test]
fn mask_decode_failure_preserves_image_overview_admission() {
    let jpeg = encoded_baseline(1024, 1025, 0, jpeg_encoder::SamplingFactor::R_4_2_0);
    let asset = image_asset(
        "/Width 1024 /Height 1025 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode /SMask 6 0 R",
        &jpeg,
        Some(("/Width 1 /Height 1 /BPC 8 /Filter /ASCIIHexDecode", b"G")),
    );
    let full = jpeg_request((1, 1), [0, 0, 1, 1]);
    let expected = asset.open(None).unwrap().request(&full).unwrap().data;
    let overview_grid = (128, 129);
    let [pending, spent] = [false, true].map(|consume| {
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        if consume {
            assert_eq!(source.request(&full).unwrap().data, expected);
        }
        let mask = ImageRequest {
            plane: Plane::Mask,
            ..full
        };
        assert!(matches!(
            source.request(&mask),
            Err(hayro_interpret::RequestError::Failed)
        ));
        assert!(source.is_region_indexed(Plane::Image));
        assert_eq!(source.has_pending_overview(Plane::Image), !consume);
        let scratch = source
            .request_with_overview_scratch(full.plane, full.grid)
            .unwrap()(full.window);
        let ((region, overview), used) =
            allocations::measure(|| source.request_with_overview(&full).unwrap());
        assert_eq!(region.data, expected);
        assert_eq!(
            overview.map(|r| r.grid),
            (!consume).then_some(overview_grid)
        );
        assert!(used.peak <= scratch, "{used:?} > {scratch}");
        assert!(!source.has_pending_overview(Plane::Image));
        scratch
    });
    assert!(pending >= spent + (overview_grid.0 * overview_grid.1 * 3) as usize);
}

#[test]
fn cancellation_preserves_the_remaining_overview_on_each_jpeg_plane() {
    use std::sync::atomic::Ordering;
    let asset = separate_gray_jpegs(&gray_jpeg());
    let mut source = asset.open_for_regions(None, |_| true).unwrap();
    let token = source.cancel_token().unwrap();
    for plane in [Plane::Image, Plane::Mask] {
        let request = ImageRequest {
            plane,
            ..jpeg_request((1, 1), [0, 0, 1, 1])
        };
        token.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            assert!(matches!(
                source.request(&request),
                Err(hayro_interpret::RequestError::Cancelled)
            ));
            assert!(source.is_region_indexed(Plane::Image));
            assert!(source.is_region_indexed(Plane::Mask));
            assert_eq!(
                source.has_pending_overview(Plane::Image),
                plane == Plane::Image
            );
            assert!(source.has_pending_overview(Plane::Mask));
        }
        token.store(false, Ordering::Relaxed);
        assert_eq!(source.request(&request).unwrap().data, [128]);
        assert!(!source.has_pending_overview(Plane::Image));
        assert_eq!(
            source.has_pending_overview(Plane::Mask),
            plane == Plane::Image
        );
    }
}

#[test]
fn cold_crop_validates_entropy_and_container_extent() {
    let jpeg = baseline(7, jpeg_encoder::SamplingFactor::R_4_2_0);
    let rst = jpeg
        .windows(2)
        .rposition(|b| b[0] == 255 && (208..=215).contains(&b[1]))
        .unwrap();
    let previous = jpeg[..rst]
        .windows(2)
        .rposition(|b| b[0] == 255 && (208..=215).contains(&b[1]))
        .unwrap();
    let mut corrupt = jpeg.clone();
    corrupt.drain(previous + 2..rst);
    let open = |bytes: &[u8]| {
        asset(
            "/Width 547 /Height 99 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
            bytes,
        )
    };
    let mut wrong_marker = jpeg.clone();
    wrong_marker[rst + 1] ^= 1;
    let mut junk = jpeg.clone();
    junk.push(b'X');
    let mut broken_segment = jpeg.clone();
    let eoi = broken_segment
        .windows(2)
        .rposition(|b| b == [0xff, 0xd9])
        .unwrap();
    broken_segment.splice(eoi..eoi, [0xff, 0xe1, 0xff, 0xff]);
    for invalid in [wrong_marker, junk, broken_segment] {
        assert!(matches!(
            open(&invalid).open_for_regions(None, |_| true),
            Err(hayro_interpret::RequestError::Failed)
        ));
    }
    let mut no_restarts = baseline(0, jpeg_encoder::SamplingFactor::R_4_2_0);
    let mut trailing = no_restarts.clone();
    trailing.push(b'X');
    no_restarts.truncate(no_restarts.len() * 3 / 4);
    no_restarts.extend_from_slice(&[0xff, 0xd9]);
    for bytes in [no_restarts, trailing, corrupt] {
        let asset = open(&bytes);
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        let full = jpeg_request((547, 99), [0, 0, 547, 99]);
        let mut pending = asset.open_for_regions(None, |_| true).unwrap();
        assert_eq!(pending.overview_grid(Plane::Image), Some(full.grid));
        assert!(matches!(
            pending.request_with_overview(&full),
            Err(hayro_interpret::RequestError::Failed)
        ));
        assert_eq!(pending.overview_grid(Plane::Image), None);
        assert!(!pending.retarget_jpeg(None));
        let crop = jpeg_request((547, 99), [0, 0, 1, 1]);
        let first = source.request(&crop).unwrap();
        assert!(first.mcus_decoded < 35 * 7);
        let mut sequential = asset.open_with_budget(None, |_| true).unwrap();
        assert_eq!(first.data, sequential.request(&crop).unwrap().data);
        assert!(matches!(
            source.request(&full),
            Err(hayro_interpret::RequestError::Failed)
        ));
    }
}

#[test]
fn jpeg_trailer_failure_keeps_the_other_indexed_plane_usable() {
    for interval in [0, 1] {
        let good = gray_jpeg_with_interval(interval);
        let mut bad = good.clone();
        bad.push(b'X');
        for failed in [Plane::Image, Plane::Mask] {
            let (image, mask, healthy) = if failed == Plane::Image {
                (&bad, &good, Plane::Mask)
            } else {
                (&good, &bad, Plane::Image)
            };
            let dict = format!("{GRAY_JPEG_DICT} /SMask 6 0 R");
            if interval != 0 {
                let folded = image_asset(&dict, image, Some((GRAY_JPEG_DICT, mask)));
                assert!(matches!(
                    folded.open_for_regions(None, |_| true),
                    Err(hayro_interpret::RequestError::Failed)
                ));
            }
            let asset = image_asset(
                &dict,
                image,
                Some((&format!("{GRAY_JPEG_DICT} /Interpolate true"), mask)),
            );
            let mut source = asset.open_for_regions(None, |_| true).unwrap();
            let req = ImageRequest {
                plane: failed,
                ..jpeg_request((8, 8), [2, 3, 4, 5])
            };
            assert_eq!(
                source.overview_grid(failed),
                (interval == 0).then_some((1, 1))
            );
            assert!(matches!(
                source.request_with_overview(&req),
                Err(hayro_interpret::RequestError::Failed)
            ));
            assert_eq!(source.overview_grid(failed), None);
            assert!(source.retarget_jpeg(None));
            let retry = ImageRequest {
                plane: healthy,
                ..req
            };
            assert!(matches!(
                source.request_with_overview(&ImageRequest {
                    cancel: Some(&|| true),
                    ..retry
                }),
                Err(hayro_interpret::RequestError::Cancelled)
            ));
            assert_eq!(source.overview_grid(healthy), Some((1, 1)));
            let (part, overview) = source.request_with_overview(&retry).unwrap();
            assert_eq!(part.data, [128; 4]);
            assert_eq!(overview.unwrap().data, [128]);
        }
    }
}

#[test]
fn cancellation_on_the_final_jpeg_stripe_preserves_only_the_healthy_overview() {
    let good = gray_jpeg();
    let mut bad = good.clone();
    bad.push(b'X');
    let asset = image_asset(
        &format!("{GRAY_JPEG_DICT} /SMask 6 0 R"),
        &bad,
        Some((&format!("{GRAY_JPEG_DICT} /Interpolate true"), &good)),
    );
    let req = jpeg_request((8, 8), [2, 3, 4, 5]);
    let polls = std::cell::Cell::new(0);
    let cancel_at = |n| {
        polls.set(polls.get() + 1);
        polls.get() == n
    };
    let mut reference = asset.open_for_regions(None, |_| true).unwrap();
    assert!(matches!(
        reference.request_with_overview(&ImageRequest {
            cancel: Some(&|| cancel_at(usize::MAX)),
            ..req
        }),
        Err(hayro_interpret::RequestError::Failed)
    ));
    let final_stripe = polls.replace(0);
    let mut source = asset.open_for_regions(None, |_| true).unwrap();
    assert_eq!(source.overview_grid(Plane::Image), Some((1, 1)));
    assert!(matches!(
        source.request_with_overview(&ImageRequest {
            cancel: Some(&|| cancel_at(final_stripe)),
            ..req
        }),
        Err(hayro_interpret::RequestError::Cancelled)
    ));
    assert_eq!(source.overview_grid(Plane::Image), None);
    assert_eq!(
        source
            .request_with_overview_scratch(Plane::Image, req.grid)
            .unwrap()(req.window),
        source.request_scratch(Plane::Image, req.grid).unwrap()(req.window)
    );
    assert_eq!(source.overview_grid(Plane::Mask), Some((1, 1)));
    let (part, overview) = source
        .request_with_overview(&ImageRequest {
            plane: Plane::Mask,
            ..req
        })
        .unwrap();
    assert_eq!(part.data, [128; 4]);
    assert_eq!(overview.unwrap().data, [128]);
}

fn forward_pair(
    (width, height): (u32, u32),
    jpeg: &[u8],
    samples: &[u8],
    jpeg_color: bool,
    separate: bool,
) -> hayro_interpret::ImageAsset {
    let dict = format!("/Width {width} /Height {height} /BPC 8");
    let jpeg = ("DCTDecode", jpeg);
    let forward = ("ASCIIHexDecode", samples);
    let (color, mask) = if jpeg_color {
        (jpeg, forward)
    } else {
        (forward, jpeg)
    };
    image_asset(
        &format!("{dict} /Filter /{} /SMask 6 0 R", color.0),
        color.1,
        Some((
            &format!("{dict} /Filter /{} /Interpolate {separate}", mask.0),
            mask.1,
        )),
    )
}

fn assert_plane_failure(
    asset: &hayro_interpret::ImageAsset,
    mut source: hayro_interpret::ImageSource,
    req: ImageRequest<'_>,
    healthy: Option<Plane>,
) {
    assert_eq!(
        source.request(&req).err(),
        Some(hayro_interpret::RequestError::Failed)
    );
    assert_eq!(source.overview_grid(req.plane), None);
    assert_eq!(source.retarget_jpeg(None), healthy.is_some());
    let (retry, used) = allocations::measure(|| {
        source.request(&ImageRequest {
            cancel: Some(&|| panic!("retried failed plane")),
            ..req
        })
    });
    assert_eq!(retry.err(), Some(hayro_interpret::RequestError::Failed));
    assert_eq!(used.count, 0);
    if let Some(healthy) = healthy {
        let other = ImageRequest {
            plane: healthy,
            ..req
        };
        assert_eq!(
            source.request(&other).unwrap().data,
            asset.open(None).unwrap().request(&other).unwrap().data
        );
    }
}

#[test]
fn forward_only_recovers_readable_rows_after_mask_failure() {
    let grid = (512, 512);
    let mut mask = b"80".repeat(512 * 384);
    mask.push(b'G');
    let asset = forward_pair(
        grid,
        include_bytes!("fixtures/progressive-gray.jpg"),
        &mask,
        true,
        false,
    );
    let prefix = jpeg_request(grid, [0, 0, 512, 257]);
    let expected = asset.open(None).unwrap().request(&prefix).unwrap().data;
    let mut source = asset.open_with_budget(None, |_| true).unwrap();
    assert_eq!(
        source.request(&jpeg_request(grid, [0, 0, 512, 512])).err(),
        Some(hayro_interpret::RequestError::Failed)
    );
    assert_eq!(source.request(&prefix).unwrap().data, expected);
}

#[test]
fn folded_sample_failure_stops_both_producers() {
    let mask = progressive_gray(32, 512);
    let dict = "/Width 32 /Height 512 /BPC 8";
    for separate in [false, true] {
        let asset = image_asset(
            &format!("{dict} /Decode [] /SMask 6 0 R"),
            &[128; 32 * 512],
            Some((
                &format!("{dict} /Filter /DCTDecode /Interpolate {separate}"),
                &mask,
            )),
        );
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        assert!(source.retarget_jpeg(None));
        let req = jpeg_request((32, 512), [0, 0, 1, 1]);
        assert_plane_failure(&asset, source, req, separate.then_some(Plane::Mask));
    }
}

#[test]
fn folded_forward_failure_stops_both_producers() {
    for (grid, jpeg, overview) in [
        ((8, 8), gray_jpeg(), Some((1, 1))),
        ((32, 512), progressive_gray(32, 512), None),
    ] {
        for (healthy, failed) in [(Plane::Image, Plane::Mask), (Plane::Mask, Plane::Image)] {
            for separate in [false, true] {
                let asset = forward_pair(grid, &jpeg, b"G", healthy == Plane::Image, separate);
                let mut source = asset.open_for_regions(None, |_| true).unwrap();
                let req = ImageRequest {
                    plane: if separate { failed } else { Plane::Image },
                    ..jpeg_request(grid, [0, 0, 1, 1])
                };
                let jpeg_plane = if separate { healthy } else { Plane::Image };
                assert_eq!(source.overview_grid(jpeg_plane), overview);
                assert!(source.retarget_jpeg(None));
                assert_plane_failure(&asset, source, req, separate.then_some(healthy));
            }
        }
    }
}

#[test]
fn folded_flate_budget_error_preserves_the_overview_for_retry() {
    let samples = [128; 13 * 11];
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 80)
        .encode(&samples, 13, 11, jpeg_encoder::ColorType::Luma)
        .unwrap();
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&samples, 1);
    let flate = (
        "/Width 13 /Height 11 /BPC 8 /Filter /FlateDecode",
        compressed.as_slice(),
    );
    let dct = (
        "/Width 13 /Height 11 /BPC 8 /Filter /DCTDecode",
        jpeg.as_slice(),
    );
    for (color, mask) in [(dct, flate), (flate, dct)] {
        let bytes = common::one_page(
            32,
            "/Contents 4 0 R /Resources << /XObject << /I 5 0 R >> >>",
            vec![
                common::stream("", b"/I Do"),
                common::stream(
                    &format!(
                        "/Subtype /Image /ColorSpace /DeviceGray {} /SMask 6 0 R",
                        color.0
                    ),
                    color.1,
                ),
                common::stream(
                    &format!("/Subtype /Image /ColorSpace /DeviceGray {}", mask.0),
                    mask.1,
                ),
            ],
        );
        let (pdf, _) = Pdf::with_evidence(bytes, "").unwrap();
        let mut source = from_pdf(&pdf).open_for_regions(None, |_| true).unwrap();
        let req = jpeg_request((13, 11), [0, 0, 1, 1]);
        assert_eq!(source.overview_grid(req.plane), Some((2, 2)));
        allocations::refuse_once(samples.len());
        assert_eq!(
            source.request_with_overview(&req).err(),
            Some(hayro_interpret::RequestError::Budget)
        );
        assert_eq!(source.overview_grid(req.plane), Some((2, 2)));
        assert!(source.retarget_jpeg(None));
        let (crop, overview) = source.request_with_overview(&req).unwrap();
        assert_eq!(crop.data, [64, 128]);
        assert_eq!(overview.unwrap().data, [64, 128].repeat(4));
    }
}

#[test]
fn folded_forward_cancellation_survives_a_token_reset_and_can_retry() {
    use std::sync::atomic::Ordering;

    let jpeg = gray_jpeg();
    let req = jpeg_request((8, 8), [0, 0, 1, 1]);
    for jpeg_color in [true, false] {
        let asset = forward_pair(req.grid, &jpeg, &b"80".repeat(64), jpeg_color, false);
        let open = || asset.open_for_regions(None, |_| true).unwrap();
        let polls = std::cell::Cell::new(0);
        let next_poll = || {
            polls.set(polls.get() + 1);
            polls.get()
        };
        let expected = open()
            .request(&ImageRequest {
                cancel: Some(&|| {
                    next_poll();
                    false
                }),
                ..req
            })
            .unwrap()
            .data;
        assert_eq!(expected, [64, 128]);
        for stop in 1..=polls.get() {
            polls.set(0);
            let mut source = open();
            let token = source.cancel_token().unwrap();
            let result = source.request(&ImageRequest {
                cancel: Some(&|| {
                    if next_poll() == stop {
                        token.store(true, Ordering::Relaxed);
                    }
                    false
                }),
                ..req
            });
            assert!(token.swap(false, Ordering::Relaxed));
            assert_eq!(result.err(), Some(hayro_interpret::RequestError::Cancelled));
            assert_eq!(source.overview_grid(Plane::Image), Some((1, 1)));
            assert!(source.retarget_jpeg(None));
            assert_eq!(source.request(&req).unwrap().data, expected);
        }
    }
}

fn forward_limit(asset: &hayro_interpret::ImageAsset) -> usize {
    let limit = std::cell::Cell::new(0);
    asset
        .open_with_budget(None, |n| {
            limit.set(limit.get().max(n));
            true
        })
        .unwrap();
    limit.get()
}

fn progressive_gray(width: u16, height: u16) -> Vec<u8> {
    let mut jpeg = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 83);
    encoder.set_progressive(true);
    let samples: Vec<_> = (0..height)
        .flat_map(|y| std::iter::repeat_n(y as u8, width as usize))
        .collect();
    encoder
        .encode(&samples, width, height, jpeg_encoder::ColorType::Luma)
        .unwrap();
    jpeg
}

fn jpeg_rows(data: &[u8], width: u32, height: u32) -> hayro_syntax::object::stream::JpegRows<'_> {
    use hayro_syntax::object::stream::{ImageDecodeParams, JpegRows};
    JpegRows::new(
        std::borrow::Cow::Borrowed(data),
        &hayro_syntax::object::Dict::default(),
        &ImageDecodeParams {
            width,
            height,
            ..Default::default()
        },
        None,
    )
    .unwrap()
}

#[test]
fn progressive_single_checkpoint_keeps_random_access() {
    for (width, height) in [(32, 72), (512, 128), (512, 4096)] {
        let jpeg = progressive_gray(width, height);
        let asset = asset(
            &format!("/Width {width} /Height {height} /BPC 8 /Filter /DCTDecode"),
            &jpeg,
        );
        let limit = if height == 4096 {
            forward_limit(&asset) + 512
        } else {
            usize::MAX
        };
        let mut source = asset.open_for_regions(None, |n| n <= limit).unwrap();
        let mut reference = asset.open(None).unwrap();
        let grid = (u32::from(width), u32::from(height));
        for y in [grid.1 - 1, 1] {
            let req = jpeg_request(grid, [0, y, grid.0, y + 1]);
            let actual = source.request(&req).unwrap();
            assert_eq!(actual.rows_decoded, 1, "{grid:?}");
            assert_eq!(actual.data, reference.request(&req).unwrap().data);
        }
    }
}

#[test]
fn progressive_truncated_frame_keeps_forward_preview() {
    use hayro_syntax::object::{ObjectIdentifier, Stream, stream::ImageDecodeParams};

    let jpeg = include_bytes!("../../hayro-syntax/tests/fixtures/progressive-65x67.jpg");
    let short = asset(
        "/Width 65 /Height 67 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
        jpeg.strip_suffix(&[0xff, 0xd9]).unwrap(),
    );
    let jpeg = progressive_gray(512, 512);
    let truncated = jpeg.strip_suffix(&[0xff, 0xd9]).unwrap();
    let dict = "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode";
    for (bytes, valid) in [(jpeg.as_slice(), true), (truncated, false)] {
        let file = common::one_page(32, "", vec![common::stream(dict, bytes)]);
        let (pdf, _) = Pdf::with_evidence(file, "").unwrap();
        let stream: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(4, 0)).unwrap();
        let params = ImageDecodeParams {
            width: 512,
            height: 512,
            num_components: Some(1),
            ..Default::default()
        };
        assert_eq!(
            stream
                .verify_jpeg_rows(&params, &|_| true, &mut |_| {})
                .is_ok(),
            valid
        );
    }
    let masked = |separate| {
        image_asset(
            "/Width 512 /Height 512 /BPC 8 /SMask 6 0 R",
            &vec![127; 512 * 512],
            Some((&format!("{dict} /Interpolate {separate}"), truncated)),
        )
    };
    for (asset, plane) in [
        (short, Plane::Image),
        (asset(dict, truncated), Plane::Image),
        (masked(false), Plane::Image),
        (masked(true), Plane::Mask),
    ] {
        let limit = forward_limit(&asset);
        let (w, h) = (asset.width(), asset.height());
        let req = ImageRequest {
            plane,
            ..jpeg_request((w, h), [0, h - 1, w, h])
        };
        let expected = asset.open(None).unwrap().request(&req).unwrap();
        for cap in [limit, limit + 1, usize::MAX] {
            let mut source = asset.open_for_regions(None, |n| n <= cap).unwrap();
            assert!(!source.retarget_jpeg(None));
            let actual = source.request(&req).unwrap();
            assert_eq!(actual.rows_decoded, h);
            assert_eq!(actual.data, expected.data);
        }
    }
}

#[test]
fn progressive_pair_keeps_both_indexes_across_adjacent_caps() {
    let mask = progressive_gray(1, 4096);
    let asset = image_asset(
        "/Width 65 /Height 67 /CS /DeviceCMYK /BPC 8 /Filter /DCTDecode /SMask 6 0 R",
        include_bytes!("fixtures/progressive-cmyk.jpg"),
        Some(("/Width 1 /Height 4096 /BPC 8 /Filter /DCTDecode", &mask)),
    );
    let rows = jpeg_rows(&mask, 1, 4096);
    let forward_scratch = 64 * rows.stride();
    let forward = forward_limit(&asset);
    let base = forward
        + rows
            .progressive_fixed_bytes()
            .saturating_sub(rows.retained_bytes() + forward_scratch);
    for cap in [forward + 8191, forward + 8192, base + 8191, base + 8192] {
        let mut source = asset.open_for_regions(None, |n| n <= cap).unwrap();
        for (plane, grid) in [(Plane::Image, (65, 67)), (Plane::Mask, (1, 4096))] {
            let req = ImageRequest {
                plane,
                ..jpeg_request(grid, [0, grid.1 - 1, grid.0, grid.1])
            };
            let actual = source.request(&req).unwrap();
            assert_eq!(actual.rows_decoded, 1, "{plane:?} at {cap} (base {base})");
            assert_eq!(
                actual.data,
                asset.open(None).unwrap().request(&req).unwrap().data
            );
        }
    }
}

#[test]
fn progressive_sparse_rewind_polls_borrowed_cancel_before_completing() {
    let jpeg = progressive_gray(512, 4096);
    let slot = jpeg_rows(&progressive_gray(512, 128), 512, 128)
        .into_progressive_regions(usize::MAX)
        .unwrap()
        .max_checkpoint_bytes();
    let dict = "/Width 512 /Height 4096 /BPC 8 /Filter /DCTDecode";
    for asset in [
        asset(dict, &jpeg),
        image_asset(
            "/Width 512 /Height 4096 /BPC 8 /SMask 6 0 R",
            &vec![127; 512 * 4096],
            Some((dict, &jpeg)),
        ),
    ] {
        let cap = forward_limit(&asset) + 2 * slot;
        let open = || asset.open_for_regions(None, |n| n <= cap).unwrap();
        let mut source = open();
        let last = jpeg_request((512, 4096), [0, 4095, 512, 4096]);
        let middle = jpeg_request((512, 4096), [0, 2047, 512, 2048]);
        let polls = std::cell::Cell::new(0);
        let poll = || {
            polls.set(polls.get() + 1);
            false
        };
        let cold = ImageRequest {
            cancel: Some(&poll),
            ..last
        };
        let expected = open().request(&last).unwrap();
        let initial = source.checkpoint_bytes();
        let actual = source.request(&cold).unwrap();
        assert_eq!(source.checkpoint_bytes() - initial, 512 + 2 * slot);
        assert_eq!(actual.rows_decoded, 1);
        assert_eq!(expected.rows_decoded, 1);
        assert_eq!(actual.data, expected.data);
        assert!(polls.get() >= 512);
        assert_eq!(source.request(&cold).unwrap().rows_decoded, 0);
        polls.set(0);
        let cancelled = source.request(&ImageRequest {
            cancel: Some(&|| {
                poll();
                polls.get() == 5
            }),
            ..middle
        });
        assert_eq!(
            cancelled.err(),
            Some(hayro_interpret::RequestError::Cancelled)
        );
        assert_eq!(polls.get(), 5);
        polls.set(0);
        let retry = source
            .request(&ImageRequest {
                cancel: Some(&poll),
                ..middle
            })
            .unwrap();
        assert!(polls.get() >= 256);
        assert_eq!(retry.rows_decoded, 1);
        assert_eq!(
            retry.data,
            asset.open(None).unwrap().request(&middle).unwrap().data
        );
    }
}

#[test]
fn progressive_pair_retargets_only_healthy_planes_after_trailer_failure() {
    let mut baseline = Vec::new();
    jpeg_encoder::Encoder::new(&mut baseline, 80)
        .encode(&[128; 32 * 512], 32, 512, jpeg_encoder::ColorType::Luma)
        .unwrap();
    let progressive = progressive_gray(32, 512);
    let dict = "/Width 32 /Height 512 /BPC 8 /Filter /DCTDecode";
    for (good, bad) in [(&baseline, &progressive), (&progressive, &baseline)] {
        let mut bad = bad.clone();
        bad.push(b'X');
        for (color, mask, failed, healthy) in [
            (&bad, good, Plane::Image, Plane::Mask),
            (good, &bad, Plane::Mask, Plane::Image),
        ] {
            for separate in [false, true] {
                let asset = image_asset(
                    &format!("{dict} /SMask 6 0 R"),
                    color,
                    Some((&format!("{dict} /Interpolate {separate}"), mask)),
                );
                let source = asset.open_for_regions(None, |_| true).unwrap();
                let req = ImageRequest {
                    plane: if separate { failed } else { Plane::Image },
                    ..jpeg_request((32, 512), [0, 511, 32, 512])
                };
                assert_plane_failure(&asset, source, req, separate.then_some(healthy));
            }
        }
    }
}

#[test]
fn progressive_mask_fallback_includes_the_live_color_in_the_budget() {
    let mask = progressive_gray(32, 512);
    let truncated = mask.strip_suffix(&[0xff, 0xd9]).unwrap();
    let prefix = (0..4).fold(truncated.to_vec(), |data, _| {
        miniz_oxide::deflate::compress_to_vec_zlib(&data, 1)
    });
    let asset = image_asset(
        "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode /SMask 6 0 R",
        include_bytes!("fixtures/progressive-gray.jpg"),
        Some((
            "/Width 32 /Height 512 /BPC 8 /Filter [/Fl /Fl /Fl /Fl /DCTDecode]",
            &prefix,
        )),
    );
    let limit = forward_limit(&asset) + (1 << 10);
    assert_eq!(
        asset.open_for_regions(None, |n| n <= limit).err(),
        Some(hayro_interpret::RequestError::Budget)
    );
    let mut source = asset.open_for_regions(None, |_| true).unwrap();
    let req = ImageRequest {
        plane: Plane::Mask,
        ..jpeg_request((32, 512), [0, 511, 32, 512])
    };
    assert_eq!(
        source.request(&req).unwrap().data,
        asset.open(None).unwrap().request(&req).unwrap().data
    );
}

#[test]
fn progressive_mask_cannot_spend_the_baseline_index_budget() {
    use hayro_syntax::object::stream::{ImageDecodeParams, JpegRows};
    let color = encoded_baseline(32, 4096, 0, jpeg_encoder::SamplingFactor::R_4_2_0);
    let mask = progressive_gray(32, 4096);
    let scratch = JpegRows::new(
        std::borrow::Cow::Borrowed(&color),
        &hayro_syntax::object::Dict::default(),
        &ImageDecodeParams {
            width: 32,
            height: 4096,
            num_components: Some(3),
            ..Default::default()
        },
        None,
    )
    .unwrap()
    .index_scratch()
    .unwrap()
    .unwrap();
    for separate in [false, true] {
        let asset = image_asset(
            "/Width 32 /Height 4096 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode /SMask 6 0 R",
            &color,
            Some((
                &format!(
                    "/Width 32 /Height 4096 /BPC 8 /Filter /DCTDecode /Interpolate {separate}"
                ),
                &mask,
            )),
        );
        let limit = forward_limit(&asset) + scratch;
        assert!(matches!(
            asset.open_for_regions(None, |n| n < limit),
            Err(hayro_interpret::RequestError::Budget)
        ));
        let mut source = asset.open_for_regions(None, |n| n <= limit).unwrap();
        assert!(source.is_region_indexed(Plane::Image));
        assert_eq!(source.layout().mask.is_some(), separate);
        let mut reference = asset.open(None).unwrap();
        for plane in [Plane::Image, Plane::Mask] {
            if plane == Plane::Mask && !separate {
                continue;
            }
            for y in [4093, 73] {
                let request = ImageRequest {
                    plane,
                    ..jpeg_request((32, 4096), [1, y, 31, y + 3])
                };
                assert_eq!(
                    source.request(&request).unwrap().data,
                    reference.request(&request).unwrap().data
                );
            }
        }
    }
}

#[test]
fn progressive_admission_keeps_forward_rows_until_a_checkpoint_fits() {
    for width in [1, 32] {
        let jpeg = progressive_gray(width, 4096);
        let asset = asset(
            &format!("/Width {width} /Height 4096 /BPC 8 /Filter /DCTDecode"),
            &jpeg,
        );
        let limit = forward_limit(&asset);
        for budget in [limit, limit + 1] {
            let mut source = asset.open_for_regions(None, |n| n <= budget).unwrap();
            assert!(!source.retarget_jpeg(None));
            for y in [2047, 2048] {
                let request = jpeg_request((u32::from(width), 4096), [0, y, 1, y + 1]);
                assert_eq!(
                    source.request(&request).unwrap().rows_decoded,
                    if y == 2047 { 2048 } else { 1 }
                );
            }
        }
        assert!(
            asset
                .open_for_regions(None, |_| true)
                .unwrap()
                .retarget_jpeg(None)
        );
    }
}

#[test]
fn progressive_cold_seek_polls_borrowed_cancel_and_allows_retry() {
    let gray = include_bytes!("fixtures/progressive-gray.jpg");
    for (asset, size) in [
        (
            asset(
                "/Width 6000 /Height 6000 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
                include_bytes!("fixtures/progressive-6000x6000.jpg"),
            ),
            6000,
        ),
        (
            image_asset(
                "/Width 512 /Height 512 /BPC 8 /SMask 6 0 R",
                &vec![127; 512 * 512],
                Some(("/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode", gray)),
            ),
            512,
        ),
    ] {
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        assert!(source.retarget_jpeg(None));
        let token = source.cancel_token().unwrap();
        let request = jpeg_request((size, size), [0, size - 1, size, size]);
        let polls = std::cell::Cell::new(0);
        let cancel = || {
            polls.set(polls.get() + 1);
            polls.get() == 4
        };
        assert_eq!(
            source
                .request(&ImageRequest {
                    cancel: Some(&cancel),
                    ..request
                })
                .err(),
            Some(hayro_interpret::RequestError::Cancelled)
        );
        assert_eq!(polls.get(), 4);
        assert!(!token.load(std::sync::atomic::Ordering::Relaxed));
        let expected = asset.open(None).unwrap().request(&request).unwrap();
        let retry = source.request(&request).unwrap();
        assert_eq!(retry.rows_decoded, 1);
        assert_eq!(retry.data, expected.data);
    }
}

#[test]
fn two_ink_progressive_jpeg_keeps_forward_rows() {
    let mut jpeg = progressive_gray(8, 8);
    let sof = jpeg.windows(2).position(|m| m == [0xff, 0xc2]).unwrap();
    jpeg[sof + 3] += 3;
    jpeg[sof + 9] = 2;
    jpeg.splice(sof + 13..sof + 13, [2, 0x11, 0]);
    let sos = jpeg.windows(2).position(|m| m == [0xff, 0xda]).unwrap();
    let mut second = jpeg[sos..jpeg.len() - 2].to_vec();
    for (i, marker) in jpeg[sos..].windows(2).enumerate() {
        if marker == [0xff, 0xda] {
            second[i + 5] = 2;
        }
    }
    jpeg.splice(jpeg.len() - 2..jpeg.len() - 2, second);
    let asset = from_objects(vec![
        common::stream("", b"/I Do"),
        common::stream(
            "/Subtype /Image /Width 8 /Height 8 /BPC 8 /Filter /DCTDecode /ColorSpace [/DeviceN [/A /B] /DeviceGray 6 0 R]",
            &jpeg,
        ),
        common::stream(
            "/FunctionType 4 /Domain [0 1 0 1] /Range [0 1]",
            b"{ add 2 div }",
        ),
    ]);
    let mut reference = asset.open(None).unwrap();
    assert!(reference.is_streamed());
    let request = jpeg_request((8, 8), [0, 0, 8, 8]);
    let expected = reference.request(&request).unwrap();
    let mut source = asset.open_for_regions(None, |_| true).unwrap();
    assert!(!source.retarget_jpeg(None));
    assert_eq!(source.request(&request).unwrap().data, expected.data);
}

#[test]
fn progressive_crops_and_scale_changes_match_forward_rows() {
    use jpeg_encoder::SamplingFactor::{R_4_2_0, R_4_4_4};
    for (sampling, restart, transform) in [(R_4_2_0, 0, 1), (R_4_4_4, 17, 0)] {
        let jpeg = encoded_jpeg(97, 1027, restart, sampling, true);
        let dict = format!(
            "/Width 97 /Height 1027 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode /DecodeParms << /ColorTransform {transform} >>"
        );
        let asset = asset(&dict, &jpeg);
        let mut source = asset.open_for_regions(Some((13, 129)), |_| true).unwrap();
        for pitch in [8, 1, 2, 4, 8] {
            let grid = (97_u32.div_ceil(pitch), 1027_u32.div_ceil(pitch));
            let before = source.layout().image;
            let reused = source.retarget_jpeg(Some(grid));
            assert_eq!(reused, before.to_image.0 == f64::from(pitch));
            if !reused {
                assert_eq!(source.layout().image, before);
                source = asset.open_for_regions(Some(grid), |_| true).unwrap();
            }
            let mut reference = asset.open(Some(grid)).unwrap();
            assert_eq!(source.layout().image, reference.layout().image);
            assert!(source.retarget_jpeg(Some(grid)));
            let crop = |first, end| jpeg_request(grid, [2, first, grid.0 - 1, end]);
            let middle = grid.1 / 2;
            for (first, end) in [
                (grid.1 - 9, grid.1),
                (middle, middle + 31),
                (middle + 31, middle + 39),
                (3, 73),
                (middle - 2, middle + 16),
            ] {
                let request = crop(first, end);
                let scratch = source.request_scratch(Plane::Image, grid).unwrap()(request.window);
                let before = source.checkpoint_bytes();
                let (actual, used) = allocations::measure(|| source.request(&request).unwrap());
                assert!(used.peak <= scratch, "{used:?} > {scratch}");
                assert_eq!(
                    used.held,
                    actual.data.capacity() + source.checkpoint_bytes() - before
                );
                let expected = reference.request(&request).unwrap();
                assert_eq!(actual.data, expected.data);
                assert_eq!(actual.rows_decoded, end - first);
                assert_eq!(source.request(&crop(end - 1, end)).unwrap().rows_decoded, 0);
            }
        }
    }
}

#[test]
fn progressive_mask_resumes_as_a_baseline_stripe_companion() {
    let color = encoded_baseline(512, 512, 7, jpeg_encoder::SamplingFactor::R_4_2_0);
    let asset = image_asset(
        "/Width 512 /Height 512 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode /SMask 6 0 R",
        &color,
        Some((
            "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode",
            include_bytes!("fixtures/progressive-gray.jpg"),
        )),
    );
    let mut source = asset.open_for_regions(None, |_| true).unwrap();
    let mut reference = asset.open(None).unwrap();
    assert!(source.is_region_indexed(Plane::Image));
    assert!(source.layout().mask.is_none());
    for first in [465, 256, 91] {
        let req = jpeg_request((512, 512), [10, first, 41, first + 47]);
        let scratch = source.request_scratch(Plane::Image, req.grid).unwrap()(req.window);
        let (actual, used) = allocations::measure(|| source.request(&req).unwrap());
        assert!(used.peak <= scratch, "{used:?} > {scratch}");
        assert_eq!(actual.data, reference.request(&req).unwrap().data);
        assert_eq!(actual.rows_decoded, 2 * 47);
    }
}

#[test]
fn jpeg_row_readers_preserve_samples_without_an_mcu_index() {
    let wide = baseline(0, jpeg_encoder::SamplingFactor::F_4_1);
    for (jpeg, w, h) in [
        (wide.as_slice(), 547, 99),
        (
            include_bytes!("../../hayro-syntax/tests/fixtures/progressive-65x67.jpg").as_slice(),
            65,
            67,
        ),
    ] {
        let asset = asset(
            &format!("/Width {w} /Height {h} /CS /DeviceRGB /BPC 8 /Filter /DCTDecode"),
            jpeg,
        );
        let mut indexed = asset.open_for_regions(None, |_| true).unwrap();
        assert!(!indexed.is_region_indexed(Plane::Image));
        assert!(!indexed.has_pending_overview(Plane::Image));
        let mut sequential = asset.open(None).unwrap();
        for y in [h - 7, 0] {
            let req = jpeg_request((w, h), [3, y, w, y + 7]);
            assert_eq!(
                indexed.request(&req).unwrap().data,
                sequential.request(&req).unwrap().data
            );
            assert!(!indexed.retarget_jpeg(None));
            assert!(!indexed.retarget_jpeg(Some((1, 1))));
        }
    }
}

fn add_trailing_exif(jpeg: &mut Vec<u8>) {
    let mut exif = b"\xff\xe1\xc0\x08Exif\0\0".to_vec();
    exif.resize(exif.len() + 0xc000, 0);
    let eoi = jpeg.windows(2).rposition(|b| b == [0xff, 0xd9]).unwrap();
    jpeg.splice(eoi..eoi, exif);
}

#[test]
fn restart_index_skips_trailing_metadata_during_open() {
    let mut jpeg = baseline(7, jpeg_encoder::SamplingFactor::R_4_2_0);
    let checkpoint = |data: &[u8]| {
        let asset = asset(
            "/Width 547 /Height 99 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
            data,
        );
        let (source, used) =
            allocations::measure(|| asset.open_for_regions(None, |_| true).unwrap());
        assert!(source.is_region_indexed(Plane::Image));
        (source.checkpoint_bytes(), used.peak)
    };
    let original = checkpoint(&jpeg);
    add_trailing_exif(&mut jpeg);
    assert_eq!(checkpoint(&jpeg), original);
}

#[test]
fn finishing_a_sparse_index_skips_metadata_and_budgets_coding_tables() {
    fn finish(jpeg: &[u8]) -> usize {
        let asset = asset(GRAY_JPEG_DICT, jpeg);
        let (mut source, opened) =
            allocations::measure(|| asset.open_for_regions(None, |_| true).unwrap());
        let req = jpeg_request((8, 8), [0, 0, 1, 1]);
        let scratch = source.request_scratch(req.plane, req.grid).unwrap()(req.window);
        let ((), used) =
            allocations::measure(|| assert_eq!(source.request(&req).unwrap().data, [128]));
        assert!(used.peak <= scratch, "actual {used:?}, quoted {scratch}");
        assert!(
            opened.held + used.held <= source.checkpoint_bytes(),
            "opened {opened:?}, read {used:?}, retained {}",
            source.checkpoint_bytes()
        );
        used.peak
    }

    let mut jpeg = gray_jpeg();
    let original = finish(&jpeg);
    add_trailing_exif(&mut jpeg);
    assert_eq!(finish(&jpeg), original);
    add_trailing_dht(&mut jpeg);
    finish(&jpeg);
}

fn add_trailing_dht(jpeg: &mut Vec<u8>) {
    let dht = jpeg.windows(2).position(|m| m == [0xff, 0xc4]).unwrap();
    let len = usize::from(u16::from_be_bytes([jpeg[dht + 2], jpeg[dht + 3]]));
    let table = jpeg[dht + 4..dht + 2 + len].to_vec();
    let data = table.repeat(usize::from(u16::MAX - 2) / table.len());
    let mut segment = vec![0xff, 0xc4];
    segment.extend_from_slice(&((data.len() + 2) as u16).to_be_bytes());
    segment.extend_from_slice(&data);
    jpeg.splice(jpeg.len() - 2..jpeg.len() - 2, segment);
}

#[test]
fn restart_index_admits_trailing_tables_before_open() {
    let mut jpeg = gray_jpeg_with_interval(1);
    add_trailing_dht(&mut jpeg);
    let dri = asset(GRAY_JPEG_DICT, &jpeg);
    let admitted = std::cell::Cell::new(0);
    let (source, used) = allocations::measure(|| {
        dri.open_for_regions(None, |bytes| {
            admitted.set(admitted.get().max(bytes));
            true
        })
        .unwrap()
    });
    assert!(source.is_region_indexed(Plane::Image));
    let budget = admitted.get();
    assert!(used.peak <= budget, "{used:?} > {budget}");
    let (denied, used) = allocations::measure(|| dri.open_for_regions(None, |n| n < budget));
    assert!(matches!(denied, Err(hayro_interpret::RequestError::Budget)));
    assert!(used.largest < 65_000, "{used:?}");

    let sos = jpeg.windows(2).position(|m| m == [0xff, 0xda]).unwrap();
    jpeg.splice(sos..sos, [0xff, 0xdd, 0, 4, 0, 0]);
    let sparse = asset(GRAY_JPEG_DICT, &jpeg);
    assert!(
        sparse
            .open_for_regions(None, |n| n < budget)
            .unwrap()
            .is_region_indexed(Plane::Image)
    );
    jpeg.insert(2, 0xff);
    let unknown = asset(GRAY_JPEG_DICT, &jpeg);
    assert!(matches!(
        unknown.open_for_regions(None, |n| n < budget),
        Err(hayro_interpret::RequestError::Budget)
    ));
    assert!(
        unknown
            .open_for_regions(None, |_| true)
            .unwrap()
            .is_region_indexed(Plane::Image)
    );
}

#[test]
fn jpeg_crop_workspace_and_checkpoint_cover_their_allocations() {
    for interval in [0, 7] {
        let data = baseline(interval, jpeg_encoder::SamplingFactor::R_4_2_0);
        let asset = asset(
            "/Width 547 /Height 99 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
            &data,
        );
        let (source, held) = allocations::measure(|| {
            let mut source = asset.open_for_regions(None, |_| true).unwrap();
            let req = jpeg_request((547, 99), [530, 90, 540, 95]);
            assert_eq!(source.request(&req).unwrap().data.len(), 10 * 5 * 3);
            source
        });
        assert!(
            source.checkpoint_bytes() >= held.held,
            "accounted {}, retained {held:?}",
            source.checkpoint_bytes()
        );
        let mut source = source;
        let req = jpeg_request((547, 99), [5, 3, 15, 8]);
        let bound = source.request_scratch(req.plane, req.grid).unwrap()(req.window);
        let (region, measured) = allocations::measure(|| source.request(&req).unwrap());
        assert_eq!(region.data.len(), 150);
        assert!(
            measured.peak <= bound,
            "scratch {bound}, actual {measured:?}"
        );
    }
}

#[test]
fn borrowed_cancellation_during_validation_and_region_decode_allows_retry() {
    for interval in [0, 7] {
        let data = encoded_baseline(1024, 1025, interval, jpeg_encoder::SamplingFactor::R_4_2_0);
        let asset = asset(
            "/Width 1024 /Height 1025 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
            &data,
        );
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        let token = source.cancel_token().unwrap();
        let crop = jpeg_request((1024, 1025), [1000, 1000, 1001, 1001]);
        assert!(source.has_pending_overview(Plane::Image));
        let calls = std::cell::Cell::new(0);
        let poll = || {
            calls.set(calls.get() + 1);
            calls.get() >= 4
        };
        assert!(matches!(
            source.request(&ImageRequest {
                cancel: Some(&poll),
                ..crop
            }),
            Err(hayro_interpret::RequestError::Cancelled)
        ));
        assert!(source.is_region_indexed(Plane::Image));
        assert!(source.has_pending_overview(Plane::Image));
        assert!(!source.is_region_indexed(Plane::Mask));
        assert!(!source.has_pending_overview(Plane::Mask));
        assert!(source.retarget_jpeg(None));
        assert!(!token.load(std::sync::atomic::Ordering::Relaxed));
        let req = jpeg_request((1, 1), [0, 0, 1, 1]);
        let scratch = source
            .request_with_overview_scratch(req.plane, req.grid)
            .unwrap()(req.window);
        let frame_bytes = 1024 * 1025 * 3;
        let ((retry, overview), used) =
            allocations::measure(|| source.request_with_overview(&req).unwrap());
        assert_eq!(overview.unwrap().data.len(), frame_bytes);
        assert_eq!(used.largest, frame_bytes);
        assert!(used.peak <= scratch, "{used:?} > {scratch}");
        assert_eq!(
            retry.data,
            asset.open(None).unwrap().request(&req).unwrap().data
        );
        assert!(source.is_region_indexed(Plane::Image));
        assert!(!source.has_pending_overview(Plane::Image));
        let grid = (128, 129);
        assert!(source.retarget_jpeg(Some(grid)));
        let full = jpeg_request(grid, [0, 0, grid.0, grid.1]);
        calls.set(0);
        assert!(matches!(
            source.request(&ImageRequest {
                cancel: Some(&poll),
                ..full
            }),
            Err(hayro_interpret::RequestError::Cancelled)
        ));
        assert!(!token.load(std::sync::atomic::Ordering::Relaxed));
        assert!(source.is_region_indexed(Plane::Image));
        assert!(!source.has_pending_overview(Plane::Image));
        assert_eq!(
            source.request(&full).unwrap().data,
            asset.open(Some(grid)).unwrap().request(&full).unwrap().data
        );
    }
}

#[test]
fn a_single_band_honors_cancellation_on_completion() {
    let image = asset("/Width 1 /Height 1 /BPC 8", &[42]);
    let mut source = image.open(None).unwrap();
    let req = jpeg_request((1, 1), [0, 0, 1, 1]);
    let calls = std::cell::Cell::new(0);
    let cancel = || {
        calls.set(calls.get() + 1);
        calls.get() == 3
    };
    assert!(matches!(
        source.request(&ImageRequest {
            cancel: Some(&cancel),
            ..req
        }),
        Err(hayro_interpret::RequestError::Cancelled)
    ));
    assert_eq!(source.request(&req).unwrap().data, [42]);
}

#[test]
fn cancelled_index_build_and_retargeted_crop_can_be_retried() {
    use std::sync::atomic::Ordering;
    let data = baseline(7, jpeg_encoder::SamplingFactor::R_4_2_0);
    let asset = asset(
        "/Width 547 /Height 99 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
        &data,
    );
    let mut source = asset.open_for_regions(Some((1, 1)), |_| true).unwrap();
    let token = source.cancel_token().unwrap();
    for (grid, w) in [((69, 13), [4, 3, 8, 7]), ((547, 99), [500, 90, 520, 99])] {
        let req = jpeg_request(grid, w);
        let cold = source.request_scratch(req.plane, grid).unwrap()(w);
        token.store(true, Ordering::Relaxed);
        assert!(matches!(
            source.request(&req),
            Err(hayro_interpret::RequestError::Cancelled)
        ));
        assert!(source.request_scratch(req.plane, grid).unwrap()(w) >= cold);
        token.store(false, Ordering::Relaxed);
        let region = source.request(&req).unwrap();
        let sequential = asset.open(Some(grid)).unwrap().request(&req).unwrap();
        assert_eq!(region.data, sequential.data);
        assert!(source.retarget_jpeg(None));
    }
}

#[test]
fn wide_icc_grayscale_feeds_two_exact_grids_in_one_mcu_traversal() {
    let (width, height) = (14_043_u16, 43_u16);
    let pixels: Vec<_> = (0..usize::from(width) * usize::from(height))
        .map(|i| (i ^ (i / 173)) as u8)
        .collect();
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 81)
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Luma)
        .unwrap();
    let profile = moxcms::ColorProfile::new_gray_with_gamma(1.6)
        .encode()
        .unwrap();
    let image = |height, bytes: &[u8]| {
        from_objects(vec![
            common::stream("", b"/I Do"),
            common::stream(
                &format!(
                    "/Subtype /Image /ColorSpace [/ICCBased 6 0 R] /Width {width} /Height {height} /BPC 8 /Filter /DCTDecode"
                ),
                bytes,
            ),
            common::stream("/N 1", &profile),
        ])
    };
    let asset = image(height, &jpeg);
    let mut tall = jpeg;
    let sof = tall.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
    tall[sof + 5..sof + 7].copy_from_slice(&9933_u16.to_be_bytes());
    let large = image(9933, &tall)
        .open_for_regions(Some((256, 256)), |n| n <= 32 << 20)
        .unwrap();
    assert_eq!(large.overview_grid(Plane::Image), Some((1756, 1242)));
    let mut source = asset.open_for_regions(Some((1, 1)), |_| true).unwrap();
    let primary = jpeg_request((256, 11), [4, 1, 251, 10]);
    let coarse = (u32::from(width).div_ceil(8), u32::from(height).div_ceil(8));
    assert!(source.retarget_jpeg(Some(primary.grid)));
    assert_eq!(source.layout().image.width, u32::from(width));
    assert_eq!(source.overview_grid(Plane::Image), Some(coarse));
    let scratch = source
        .request_with_overview_scratch(Plane::Image, primary.grid)
        .unwrap()(primary.window);
    let ((actual, overview), used) =
        allocations::measure(|| source.request_with_overview(&primary).unwrap());
    assert!(used.peak <= scratch, "{used:?} > {scratch}");
    let expected_work = usize::from(width.div_ceil(8)) * usize::from(height.div_ceil(8));
    assert_eq!(actual.mcus_decoded, expected_work);
    for (req, region) in [
        (primary, actual),
        (
            jpeg_request(coarse, [0, 0, coarse.0, coarse.1]),
            overview.unwrap(),
        ),
    ] {
        let exact = asset
            .open_with_budget(None, |_| true)
            .unwrap()
            .request(&req)
            .unwrap();
        assert_eq!(region.data, exact.data);
        assert_eq!(region.format, exact.format);
        assert_eq!(region.to_image, exact.to_image);
    }
    assert!(source.retarget_jpeg(None));
    assert!(!source.has_pending_overview(Plane::Image));
}

#[test]
fn wide_subsampled_stripes_visit_each_mcu_once() {
    let (w, h) = (14043, 53);
    let jpeg = encoded_baseline(w, h, 7, jpeg_encoder::SamplingFactor::R_4_2_0);
    let asset = asset(
        &format!("/Width {w} /Height {h} /CS /DeviceRGB /BPC 8 /Filter /DCTDecode"),
        &jpeg,
    );
    let req = jpeg_request((103, 7), [0, 0, 103, 7]);
    let result = asset
        .open_for_regions(None, |_| true)
        .unwrap()
        .request(&req)
        .unwrap();
    assert_eq!(
        result.mcus_decoded,
        usize::from(w.div_ceil(16)) * usize::from(h.div_ceil(16))
    );
    assert_eq!(
        result.data,
        asset.open(None).unwrap().request(&req).unwrap().data
    );
}

#[test]
fn folded_jpeg_planes_keep_their_sample_operations_across_hints() {
    let (w, h) = (987_u16, 53_u16);
    let gray: Vec<_> = (0..usize::from(w) * usize::from(h))
        .map(|i| (i * 37) as u8)
        .collect();
    let mut mask = Vec::new();
    jpeg_encoder::Encoder::new(&mut mask, 77)
        .encode(&gray, w, h, jpeg_encoder::ColorType::Luma)
        .unwrap();
    let color = encoded_baseline(w, h, 3, jpeg_encoder::SamplingFactor::R_4_2_0);
    let asset = image_asset(
        &format!(
            "/Width {w} /Height {h} /CS /DeviceRGB /BPC 8 /Filter /DCTDecode /SMask 6 0 R /Decode [1 0 0 1 1 0]"
        ),
        &color,
        Some((
            &format!("/Width {w} /Height {h} /BPC 8 /Filter /DCTDecode /Matte [1 0.5 0]"),
            &mask,
        )),
    );
    let mut source = asset.open_for_regions(None, |_| true).unwrap();
    assert!(source.layout().mask.is_none());
    for grid in [(123, 9), (u32::from(w), u32::from(h))] {
        assert!(source.retarget_jpeg(Some(grid)));
        let req = jpeg_request(grid, [2, 3, grid.0 - 1, grid.1]);
        let bound = source.request_scratch(req.plane, grid).unwrap()(req.window);
        let (region, used) = allocations::measure(|| source.request(&req).unwrap());
        assert!(used.peak <= bound, "{used:?} > {bound}");
        let expected = asset.open(None).unwrap().request(&req).unwrap();
        assert_eq!(region.data, expected.data);
        assert!(region.mcus_decoded > 0);
    }
}
