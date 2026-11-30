use crate::Renderer;
use hayro_interpret::Paint;
use hayro_interpret::encode::{
    Cost, EncodedShadingPattern, EncodedShadingType, Exhausted, Meter, Unmetered,
    texture_dimensions,
};
use hayro_interpret::gradient::{PreparedShading, SvgGradient, SvgGradientKind, SvgGradientStop};
use hayro_interpret::pattern::{Pattern, ShadingPattern};
use hayro_interpret::util::x_y_advances;
use kurbo::{Affine, BezPath, Rect};
use std::sync::Arc;
use vello_cpu::color::{AlphaColor, DynamicColor, Srgb};
use vello_cpu::peniko::{ColorStop, Gradient, ImageQuality, ImageSampler};
use vello_cpu::{Image, ImageSource, PaintType, PixelMetadata, Pixmap, peniko};

const NATIVE_GRADIENT_TOLERANCE: f32 = 0.01;
const STOP_TOLERANCE: f32 = 1.0 / 255.0;

impl Renderer<'_> {
    #[must_use]
    pub(super) fn set_paint(
        &mut self,
        paint: &Paint<'_>,
        path_bbox: impl FnOnce(&kurbo::Stroke) -> Rect,
        is_stroke: bool,
    ) -> Option<BezPath> {
        let mut paint_transform = Affine::IDENTITY;
        let mut clip_path = None;

        let paint: PaintType = match paint.clone() {
            Paint::Color(c) => {
                let c = c.to_rgba().to_rgba8();
                AlphaColor::from_rgba8(c[0], c[1], c[2], c[3]).into()
            }
            Paint::Pattern(p) => {
                let path_transform = *self.ctx.transform();
                let bbox = {
                    let mut bbox = path_transform.transform_rect_bbox(path_bbox(self.ctx.stroke()));

                    if is_stroke {
                        let (a1, a2) = x_y_advances(&path_transform);
                        let factor = a1.length().max(a2.length()) * self.ctx.stroke().width;
                        bbox = bbox.inflate(factor, factor);
                    }

                    bbox.intersect(Rect::new(
                        0.0,
                        0.0,
                        self.ctx.width() as f64,
                        self.ctx.height() as f64,
                    ))
                };

                match *p {
                    Pattern::Shading(s) => {
                        clip_path = s.clip_path();
                        let (paint, transform) = self.shading_paint(s, bbox.expand());
                        paint_transform = path_transform.inverse() * transform;
                        paint
                    }
                    Pattern::Tiling(t) => {
                        let (image, transform) = self.tiling_paint(&t, bbox);
                        paint_transform = path_transform.inverse() * transform;

                        PaintType::Image(image)
                    }
                }
            }
        };

        self.ctx.set_paint_transform(paint_transform);
        self.ctx.set_paint(paint);

        clip_path
    }
}

impl Renderer<'_> {
    fn shading_paint(&mut self, pattern: ShadingPattern, bbox: Rect) -> (PaintType, Affine) {
        match self
            .gradient_cache
            .select(&pattern, bbox, &mut Unmetered)
            .expect("unmetered")
        {
            ShadingPaint::Native(paint, transform) => (paint, transform),
            ShadingPaint::Sampled(encoded, area) => texture_paint(&encoded.prepare_for(area), area),
        }
    }
}

/// A Vello paint and its device transform, or the shading to sample.
pub enum ShadingPaint {
    /// A native gradient or a folded axial strip.
    Native(PaintType, Affine),
    /// The encoded shading and its compact texture bounds.
    Sampled(EncodedShadingPattern, Rect),
}

/// Parameter tables and axial strips shared between placements in a document.
#[derive(Default)]
pub struct ShadingPaintCache {
    gradients: rustc_hash::FxHashMap<u128, CachedGradient>,
    bytes: usize,
}

impl ShadingPaintCache {
    /// Bytes reserved for cached entries, parameter tables, stops, and pixmaps.
    pub fn retained_bytes(&self) -> usize {
        self.bytes + self.gradients.capacity() * size_of::<(u128, CachedGradient)>()
    }

    /// Choose a paint for device-space bounds, charging temporary holds until return.
    ///
    /// Account for [`Self::retained_bytes`] between calls, including after a refusal.
    pub fn select(
        &mut self,
        pattern: &ShadingPattern,
        bbox: Rect,
        meter: &mut dyn Meter,
    ) -> Result<ShadingPaint, Exhausted> {
        let mark = meter.scratch_mark();
        let result = self.select_inner(pattern, bbox, meter);
        meter.release_scratch(mark);
        result
    }

    fn select_inner(
        &mut self,
        pattern: &ShadingPattern,
        bbox: Rect,
        meter: &mut dyn Meter,
    ) -> Result<ShadingPaint, Exhausted> {
        let mut encoded = pattern.encode_metered(meter)?;
        let EncodedShadingType::RadialAxial(original) = &encoded.shading_type else {
            let area = if let Some(bounds) = pattern.shading.mesh_texture_bounds(pattern.matrix) {
                let area = mesh_sample_area(bbox, bounds);
                if area.is_zero_area() {
                    return Ok(ShadingPaint::Native(
                        AlphaColor::<Srgb>::TRANSPARENT.into(),
                        Affine::IDENTITY,
                    ));
                }
                area
            } else {
                bbox
            };
            return Ok(ShadingPaint::Sampled(encoded, area));
        };
        let mut g = original.clone();
        // Coverage sampling includes the entire pixel footprint at the placement edge.
        let footprint = bbox.inflate(0.5, 0.5);
        g.cover_placement(footprint, encoded.base_transform);
        if g.is_extended()
            && let Some(native) = g
                .as_svg_gradient_metered(&encoded, STOP_TOLERANCE, meter)?
                .and_then(SvgGradient::with_raster_geometry)
                .filter(|g| raster_precision(g, bbox))
        {
            reserve_paint(native.stops.len(), meter)?;
            if let Some(native) = resolved_gradient(native, g.clamps_child_domain()) {
                let (paint, transform) = native_paint(native);
                return Ok(ShadingPaint::Native(paint, transform));
            }
        }
        let area = g.texture_bounds(bbox, &encoded);
        let key = PreparedShading::cache_key(pattern);
        if self.gradients.len() == self.gradients.capacity() && !self.gradients.contains_key(&key) {
            let slots = self
                .gradients
                .len()
                .saturating_add(1)
                .next_power_of_two()
                .saturating_mul(2)
                .max(4);
            if !meter.hold(slots.saturating_mul(size_of::<(u128, CachedGradient)>() + 1)) {
                return Err(Exhausted);
            }
        }
        let cache = self.gradients.entry(key).or_default();
        cache.pixels += area.area();
        if cache.pixels < PreparedShading::MIN_SAMPLES as f64 {
            return Ok(ShadingPaint::Sampled(encoded, area));
        }
        if cache.shading.is_none() {
            let prepared = PreparedShading::new_metered(pattern.clone(), meter)?;
            self.bytes += prepared.retained_bytes();
            cache.shading = Some(prepared);
        }
        let prepared = cache.shading.as_ref().unwrap();
        encoded = prepared.encode_metered(pattern.matrix, meter)?;
        let EncodedShadingType::RadialAxial(original) = &encoded.shading_type else {
            unreachable!()
        };
        if area == bbox {
            let mut g = original.clone();
            g.cover_placement(footprint, encoded.base_transform);
            if g.is_extended()
                && cache.pixels >= PreparedShading::STRIP_SAMPLES as f64
                && let Some(transform) = strip_transform(encoded.base_transform, area)
            {
                if cache.strip.is_none() {
                    let strip = match g.axial_strip_metered(&encoded, meter)? {
                        Some(colors) => {
                            let pixels = (STRIP_WIDTH + 2) * STRIP_ROWS;
                            if !meter.work(Cost::of(pixels)) || !meter.hold(pixels * 4) {
                                return Err(Exhausted);
                            }
                            self.bytes += pixels * 4;
                            Some(strip_pixmap(colors))
                        }
                        None => None,
                    };
                    cache.strip = Some(strip);
                }
                if let Some(Some(strip)) = &cache.strip {
                    let image = Image {
                        image: ImageSource::Pixmap(strip.clone()),
                        sampler: ImageSampler {
                            quality: ImageQuality::Low,
                            y_extend: peniko::Extend::Reflect,
                            ..Default::default()
                        },
                    };
                    return Ok(ShadingPaint::Native(PaintType::Image(image), transform));
                }
            }
            let before = prepared.retained_bytes();
            let gradient = g.as_raster_gradient_metered(&encoded, meter);
            self.bytes += prepared.retained_bytes() - before;
            if let Some(native) = gradient?.filter(|g| raster_precision(g, area)) {
                reserve_paint(native.stops.len(), meter)?;
                let (paint, transform) = native_paint(native);
                return Ok(ShadingPaint::Native(paint, transform));
            }
        }
        Ok(ShadingPaint::Sampled(encoded, area))
    }
}

fn mesh_sample_area(placement: Rect, support: Rect) -> Rect {
    let area = placement.intersect(support);
    if area.is_zero_area() {
        return area;
    }
    // Preserve the phase of a caller's fractional texture grid.
    Rect::new(
        placement.x0 + (area.x0 - placement.x0).floor(),
        placement.y0 + (area.y0 - placement.y0).floor(),
        area.x1,
        area.y1,
    )
}

fn reserve_paint(stops: usize, meter: &mut dyn Meter) -> Result<(), Exhausted> {
    let count = stops + 1;
    if meter.work(Cost::of(count).times(8 + u64::from(count.ilog2())))
        && meter.hold(count * (size_of::<ColorStop>() + 2 * size_of::<SvgGradientStop>()))
    {
        Ok(())
    } else {
        Err(Exhausted)
    }
}

fn raster_precision(gradient: &SvgGradient, bbox: Rect) -> bool {
    let inverse = gradient.transform.inverse();
    if !inverse.is_finite() {
        return false;
    }
    let x = bbox.x0.abs().max(bbox.x1.abs()) + 8.;
    let y = bbox.y0.abs().max(bbox.y1.abs()) + 4.;
    let extent = |a: f64, c: f64, e: f64| a.abs() * x + c.abs() * y + e.abs();
    // Bound the operands before cancellation in Vello's f32 sampler.
    const LIMIT: f64 = 512.;
    let line_to_unit = |p0: kurbo::Point, p1: kurbo::Point| {
        let d = p1 - p0;
        let len2 = d.hypot2();
        if !len2.is_finite() || len2 == 0. {
            return None;
        }
        let ux = d.x / len2;
        let uy = d.y / len2;
        Some(Affine::new([ux, -uy, uy, ux, 0., 0.]) * Affine::translate((-p0.x, -p0.y)))
    };
    match gradient.kind {
        SvgGradientKind::Linear { start, end } => {
            let Some(unit) = line_to_unit(start, end) else {
                return false;
            };
            let eff = unit * inverse;
            let [a, _, c, _, e, _] = eff.as_coeffs();
            eff.is_finite() && extent(a, c, e) < LIMIT
        }
        SvgGradientKind::Radial {
            start_center,
            start_radius,
            end_center,
            end_radius,
        } => {
            let d = (end_center - start_center).hypot();
            if d == 0. {
                let max_r = f64::from(start_radius.max(end_radius));
                let dr = f64::from(end_radius - start_radius).abs();
                if max_r == 0. || dr == 0. {
                    return false;
                }
                let eff = Affine::scale(1. / max_r)
                    * Affine::translate((-end_center.x, -end_center.y))
                    * inverse;
                let [a, b, c, d, e, f] = eff.as_coeffs();
                let scale = max_r / dr;
                let bias = f64::from(start_radius) / dr;
                eff.is_finite()
                    && extent(a, c, e) * scale + bias < LIMIT
                    && extent(b, d, f) * scale + bias < LIMIT
            } else {
                let Some(unit) = line_to_unit(start_center, end_center) else {
                    return false;
                };
                let mut eff = unit * inverse;
                let mut r0 = f64::from(start_radius) / d;
                let mut r1 = f64::from(end_radius) / d;
                let mut focal_x = r0 / (r0 - r1);
                if (focal_x - 1.).abs() < 1e-6 {
                    eff = Affine::scale_non_uniform(-1., 1.) * Affine::translate((-1., 0.)) * eff;
                    std::mem::swap(&mut r0, &mut r1);
                    focal_x = 0.;
                }
                let span = 1. - focal_x;
                let fr1 = r1 / span.abs();
                let denom = fr1 * fr1 - 1.;
                if !denom.is_finite() || denom <= 0. || (focal_x.abs() + 1.) * fr1 / denom >= LIMIT
                {
                    return false;
                }
                let sign = span.signum();
                eff = Affine::scale_non_uniform(sign * fr1 / denom, sign / denom.sqrt())
                    * Affine::translate((-focal_x, 0.))
                    * eff;
                let [a, b, c, d, e, f] = eff.as_coeffs();
                let bias = focal_x.abs();
                eff.is_finite() && extent(a, c, e) + bias < LIMIT && extent(b, d, f) + bias < LIMIT
            }
        }
    }
}

fn native_paint(mut native: SvgGradient) -> (PaintType, Affine) {
    let mut gradient = match native.kind {
        SvgGradientKind::Linear { start, end } => Gradient::new_linear(start, end),
        SvgGradientKind::Radial {
            start_center,
            start_radius,
            end_center,
            end_radius,
        } => {
            // Vello tests degeneracy in gradient coordinates before applying the transform.
            const DEGENERATE_THRESHOLD: f32 = 1.0e-6;
            let radius = start_radius.max(end_radius);
            let unit = if radius > 0.0 && radius <= DEGENERATE_THRESHOLD {
                f64::from(radius)
            } else {
                1.0
            };
            native.transform *= Affine::scale(unit);
            Gradient::new_two_point_radial(
                (start_center.to_vec2() / unit).to_point(),
                (f64::from(start_radius) / unit) as f32,
                (end_center.to_vec2() / unit).to_point(),
                (f64::from(end_radius) / unit) as f32,
            )
        }
    }
    .with_extend(peniko::Extend::Pad);
    gradient
        .stops
        .extend(native.stops.into_iter().map(|stop| ColorStop {
            offset: stop.offset,
            color: DynamicColor::from_alpha_color(AlphaColor::<Srgb>::new(stop.color)),
        }));

    (PaintType::Gradient(gradient), native.transform)
}

fn texture_paint(encoded: &EncodedShadingPattern, bbox: Rect) -> (PaintType, Affine) {
    let (width, height) = texture_dimensions(bbox, 1.0);
    let mut image = Vec::with_capacity(width as usize * height as usize);
    let mut may_have_transparency = false;
    let (width, height, transform) = encoded.sample_texture(bbox, 1.0, |sample| {
        let pixel = AlphaColor::<Srgb>::new(sample).premultiply().to_rgba8();
        may_have_transparency |= pixel.a != 255;
        image.push(pixel);
    });

    let pixmap = Pixmap::from_parts(
        bytemuck::cast_vec(image),
        width as u16,
        height as u16,
        PixelMetadata {
            may_have_transparency,
            ..Default::default()
        },
    );

    let image = Image {
        image: ImageSource::Pixmap(Arc::new(pixmap)),
        sampler: ImageSampler {
            x_extend: peniko::Extend::Pad,
            y_extend: peniko::Extend::Pad,
            quality: ImageQuality::Medium,
            alpha: 1.0,
        },
    };

    (PaintType::Image(image), transform)
}

#[derive(Default)]
struct CachedGradient {
    pixels: f64,
    shading: Option<PreparedShading>,
    strip: Option<Option<Arc<Pixmap>>>,
}

const STRIP_WIDTH: usize = PreparedShading::STRIP_SAMPLES / STRIP_ROWS;
const STRIP_ROWS: usize = 16;

fn strip_pixmap(colors: Vec<[f32; 4]>) -> Arc<Pixmap> {
    let w = STRIP_WIDTH + 2;
    let mut pixmap = Pixmap::new(w as u16, STRIP_ROWS as u16);
    let mut transparent = false;
    for (row, pixels) in pixmap.data_mut().chunks_exact_mut(w).enumerate() {
        for (col, pixel) in pixels.iter_mut().enumerate() {
            let index = match col {
                0 => 0,
                c if c == w - 1 => colors.len() - 1,
                c => {
                    1 + (c - 1) * STRIP_ROWS
                        + if c % 2 == 1 {
                            row
                        } else {
                            STRIP_ROWS - 1 - row
                        }
                }
            };
            *pixel = AlphaColor::<Srgb>::new(colors[index])
                .premultiply()
                .to_rgba8();
            transparent |= pixel.a != 255;
        }
    }
    pixmap.set_may_have_transparency(transparent);
    Arc::new(pixmap)
}

fn strip_transform(transform: Affine, bbox: Rect) -> Option<Affine> {
    let [x, _, y, _, offset, _] = transform.as_coeffs();
    let fine = (STRIP_WIDTH * STRIP_ROWS) as f64;
    let period = (2 * STRIP_ROWS) as f64;
    // At pixel centers the transverse term is a whole mirror period, keeping the two axes independent.
    // A horizontal skew of at least one texel selects Vello's f64-stepping NNImagePainter.
    let (dx, dy) = if x.abs() > y.abs() {
        if (x * fine).abs() >= 1. {
            (0., period)
        } else {
            (period.copysign(x), -period.copysign(y))
        }
    } else {
        (period.copysign(x), 0.)
    };
    let width = STRIP_WIDTH as f64;
    let texture = Affine::new([
        x * width,
        x * fine + dx,
        y * width,
        y * fine + dy,
        1. + offset * width,
        offset * fine - (dx + dy) * 0.5,
    ]);
    let bounds = texture.transform_rect_bbox(bbox.inflate(8., 4.));
    // Keep subtexel addressing within the integer precision of Vello's f32 sampler.
    let inverse = texture.inverse();
    (inverse.is_finite()
        && bounds.x0.abs().max(bounds.x1.abs()) * (STRIP_ROWS as f64) < (1 << 22) as f64
        && bounds.y0.abs().max(bounds.y1.abs()) < (1 << 22) as f64)
        .then_some(inverse)
}

fn resolved_gradient(mut gradient: SvgGradient, clamped_child: bool) -> Option<SvgGradient> {
    if lut_resolves(&gradient.stops, NATIVE_GRADIENT_TOLERANCE) {
        return Some(gradient);
    }
    if !clamped_child {
        return None;
    }
    let i = gradient
        .stops
        .windows(2)
        .position(|p| p[0].color == p[1].color && p[1].offset - p[0].offset > 1. / 2047.)?;
    let mut pin = gradient.stops[i].clone();
    pin.offset += 1. / 2047.;
    gradient.stops.insert(i + 1, pin);
    lut_resolves(&gradient.stops, NATIVE_GRADIENT_TOLERANCE).then_some(gradient)
}

fn lut_resolves(stops: &[SvgGradientStop], tolerance: f32) -> bool {
    // Match vello_common::encode::{determine_lut_size, GradientLut::new_inner}.
    let mut size = match stops.len() {
        2 => 256,
        3 => 512,
        _ => 1024,
    };
    for pair in stops.windows(2) {
        let width = pair[1].offset - pair[0].offset;
        if width == 0.0 && pair[0].color != pair[1].color {
            return false;
        }
        size = size.max(
            ((1.0 / width).ceil() as usize)
                .min(4096)
                .next_power_of_two(),
        );
    }
    let scale = (size - 1) as f32;
    // The stop approximation spends one byte; rounding both colors can round the difference up.
    let fits = |delta: f32| ((STOP_TOLERANCE + delta) * 255.0).ceil() <= tolerance * 255.0;
    let channel = |stop: &SvgGradientStop, c: usize| {
        if c == 3 {
            stop.color[c]
        } else {
            stop.color[c] * stop.color[3]
        }
    };
    for pair in stops.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let width = b.offset - a.offset;
        if width == 0.0 {
            continue;
        }
        if !(0..4).all(|c| fits((channel(b, c) - channel(a, c)).abs() / (width * scale))) {
            return false;
        }
        if stops.len() == 2 {
            continue;
        }
        // Interior cells follow one slope. Boundary cells can extrapolate another slope.
        for edge in [a.offset, b.offset] {
            let idx = (edge * scale) as usize;
            let segment = stops[1..stops.len() - 1]
                .partition_point(|s| (s.offset * size as f32) as usize <= idx);
            let (left, right) = (&stops[segment], &stops[segment + 1]);
            let t = idx as f32 / scale;
            for c in 0..4 {
                let slope = (channel(right, c) - channel(left, c))
                    / (right.offset - left.offset).max(1.0e-7);
                let sample = slope
                    .mul_add(t, channel(left, c) - left.offset * slope)
                    .clamp(0.0, 1.0);
                for x in [t.max(a.offset), ((idx + 1) as f32 / scale).min(b.offset)] {
                    let expected =
                        channel(a, c) + (channel(b, c) - channel(a, c)) * ((x - a.offset) / width);
                    if !fits((sample - expected).abs()) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

#[cfg(test)]
#[path = "../../hayro-interpret/tests/common/mod.rs"]
mod common;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cropped_mesh_retains_fractional_sample_origin() {
        use crate::hayro_syntax::Pdf;
        let mesh = |decode: &str, data: &[u8]| {
            common::stream(
                &format!(
                    "/ShadingType 4 /ColorSpace /DeviceGray /BitsPerCoordinate 8 /BitsPerComponent 8 \
             /BitsPerFlag 8 /Decode [{decode} 0 1]"
                ),
                data,
            )
        };
        let pdf = Pdf::new(common::one_page(
            100,
            "/Contents 4 0 R /Resources << /Pattern << /P << /PatternType 2 /Shading 5 0 R >> \
             /E << /PatternType 2 /Shading 6 0 R >> >> >>",
            vec![
                common::stream(
                    "",
                    b"/Pattern cs /P scn 0 0 100 100 re f /E scn 0 0 100 100 re f",
                ),
                mesh("14 25 29 42", &[0, 0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0]),
                mesh("0 100 0 100", &[]),
            ],
        ))
        .unwrap();
        let [mut pattern, mut empty] = common::shadings(&pdf).try_into().unwrap();
        let placement = Rect::new(-0.25, 0.125, 80., 100.);
        let mut cache = ShadingPaintCache::default();
        let select = |cache: &mut ShadingPaintCache, pattern: &ShadingPattern| {
            cache.select(pattern, placement, &mut Unmetered).unwrap()
        };
        let ShadingPaint::Sampled(_, crop) = select(&mut cache, &pattern) else {
            panic!("expected mesh texture")
        };
        assert_eq!(crop, Rect::new(12.75, 27.125, 26., 43.));
        std::mem::swap(
            &mut Arc::make_mut(&mut pattern.shading).shading_type,
            &mut Arc::make_mut(&mut empty.shading).shading_type,
        );
        assert!(
            matches!(select(&mut cache, &empty), ShadingPaint::Sampled(_, area) if area == crop)
        );
        assert!(
            matches!(select(&mut cache, &pattern), ShadingPaint::Native(PaintType::Solid(color), _) if color == AlphaColor::<Srgb>::TRANSPARENT)
        );
    }

    #[test]
    fn narrow_tensor_patch_on_fractional_texture_grid() {
        let data = [
            0, // A new tensor patch, followed by its boundary and interior control points.
            0, 0, 0, 85, 0, 170, 0, 255, 85, 255, 170, 255, 255, 255, 255, 170, 255, 85, 255, 0,
            170, 0, 85, 0, 85, 85, 85, 170, 170, 170, 170, 85, 0, 0, 0, 0,
        ];
        let pdf = crate::hayro_syntax::Pdf::new(common::one_page(
            20,
            "/Contents 4 0 R /Resources << /Pattern << /P << /PatternType 2 /Shading 5 0 R >> >> >>",
            vec![
                common::stream("", b"/Pattern cs /P scn 0 0 20 20 re f"),
                common::stream(
                    "/ShadingType 7 /ColorSpace /DeviceGray /BitsPerCoordinate 8 /BitsPerComponent 8 /BitsPerFlag 8 /Decode [10.5625 10.6875 10.5625 10.6875 0 1]",
                    &data,
                ),
            ],
        )).unwrap();
        let [pattern] = common::shadings(&pdf).try_into().unwrap();
        let placement = Rect::new(0.125, 0.125, 20., 20.);
        let ShadingPaint::Sampled(encoded, crop) = ShadingPaintCache::default()
            .select(&pattern, placement, &mut Unmetered)
            .unwrap()
        else {
            panic!("expected a sampled mesh");
        };
        let point = kurbo::Point::new(10.625, 10.625);
        let mut reference = Vec::new();
        encoded
            .sample_points_metered(&[point], &mut Unmetered, |p| reference.push(p))
            .unwrap();
        assert_eq!(reference, [[0., 0., 0., 1.]]);
        for area in [placement, crop] {
            let mut dense = Vec::new();
            let (width, _, grid) = encoded.sample_texture(area, 1., |p| dense.push(p));
            let offset = grid.inverse() * point;
            let index = offset.y as usize * width as usize + offset.x as usize;
            let mut rows = Vec::new();
            encoded
                .sample_texture_metered(area, 1., &mut Unmetered, |row| rows.extend_from_slice(row))
                .unwrap();
            assert_eq!(dense[index], reference[0]);
            assert_eq!(rows[index], reference[0]);
        }
    }

    #[test]
    fn folded_strip_samples_pixel_centers_and_pads_both_ends() {
        let count = PreparedShading::STRIP_SAMPLES;
        let color = |i: usize| [(i % 251) as f32 / 255., 0., 0., 1.];
        let colors = (0..count + 2).map(color).collect();
        let strip = strip_pixmap(colors);
        let rect = Rect::new(0., 0., 32., 32.);
        for (x, y) in [(0.043, 0.013), (-0.012, 0.056)] {
            let mapping = Affine::new([x, 0., y, 1., -0.125, 0.]);
            let mut ctx = vello_cpu::RenderContext::new(32, 32);
            ctx.set_paint_transform(strip_transform(mapping, rect).unwrap());
            ctx.set_paint(Image {
                image: ImageSource::Pixmap(strip.clone()),
                sampler: ImageSampler {
                    quality: ImageQuality::Low,
                    y_extend: peniko::Extend::Reflect,
                    ..Default::default()
                },
            });
            ctx.fill_rect(&rect);
            let mut out = Pixmap::new(32, 32);
            ctx.flush();
            ctx.render(&mut out, &mut vello_cpu::Resources::default());
            for row in 0..32 {
                for col in 0..32 {
                    let t = x * (f64::from(col) + 0.5) + y * (f64::from(row) + 0.5) - 0.125;
                    let texel = t * count as f64;
                    let index =
                        |v: f64| ((v.floor() as i64) + 1).clamp(0, count as i64 + 1) as usize;
                    let actual = out.sample(col, row).r;
                    assert!(
                        (index(texel - 0.125)..=index(texel + 0.125))
                            .any(|i| (i % 251) as u8 == actual),
                        "at ({col}, {row}), t={t}"
                    );
                }
            }
        }
    }

    #[test]
    fn lut_rejects_stitched_band() {
        let stops = [
            (0.0, 0.0),
            (0.025, 0.0),
            (0.025, 1.0),
            (0.075, 1.0),
            (0.075, 0.0),
            (1.0, 0.0),
        ]
        .map(|(offset, gray)| SvgGradientStop {
            offset,
            color: [gray, gray, gray, 1.0],
        });
        assert!(!lut_resolves(&stops, 0.01));
    }

    #[test]
    fn raster_precision_rejects_ill_conditioned_radial_gradients() {
        let bbox = Rect::new(0., 0., 16., 16.);
        let focal = SvgGradient {
            kind: SvgGradientKind::Radial {
                start_center: kurbo::Point::ORIGIN,
                start_radius: 100.,
                end_center: kurbo::Point::new(1., 0.),
                end_radius: 101.00025,
            },
            transform: Affine::IDENTITY,
            stops: Vec::new(),
        };
        assert!(!raster_precision(&focal, bbox));
        // Even zoomed into the left rim where eff extents shrink, f32 focal coefficients lose precision.
        let zoomed_focal = SvgGradient {
            transform: Affine::translate((100., 0.)) * Affine::scale(64.),
            ..focal
        };
        assert!(!raster_precision(&zoomed_focal, bbox));
        let near_tangent = SvgGradient {
            kind: SvgGradientKind::Radial {
                start_center: kurbo::Point::ORIGIN,
                start_radius: 128.03,
                end_center: kurbo::Point::new(1., 0.),
                end_radius: 129.031,
            },
            transform: Affine::translate((128.03 * 64., 0.)) * Affine::scale(64.),
            stops: Vec::new(),
        };
        assert!(!raster_precision(&near_tangent, bbox));

        let concentric = SvgGradient {
            kind: SvgGradientKind::Radial {
                start_center: kurbo::Point::ORIGIN,
                start_radius: 100.,
                end_center: kurbo::Point::ORIGIN,
                end_radius: 100.05,
            },
            transform: Affine::IDENTITY,
            stops: Vec::new(),
        };
        assert!(!raster_precision(&concentric, bbox));
    }
}
