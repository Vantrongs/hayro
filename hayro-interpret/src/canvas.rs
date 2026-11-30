use crate::encode::{
    Cost, EncodedShadingPattern, Exhausted, Meter, SamplePixel, capacity_after, push_metered,
    reserve_metered, take,
};
use crate::gradient::ColorLut;
use kurbo::{Point, Rect};

pub(crate) struct Canvas<'a, P = [f32; 4]> {
    pub(crate) width: usize,
    pub(crate) height: usize,
    bounds: Rect,
    layout: Layout<'a>,
    pub(crate) pixels: Vec<P>,
}

impl<'a, P: SamplePixel> Canvas<'a, P> {
    pub(crate) fn new(width: u32, height: u32, background: P) -> Self {
        let (width, height) = (width as usize, height as usize);

        Self {
            width,
            height,
            bounds: Rect::new(0., 0., width as f64, height as f64),
            layout: Layout::Dense,
            pixels: vec![background; width * height],
        }
    }

    pub(crate) fn for_rows(width: u32, height: u32, background: P) -> Self {
        Self {
            width: width as usize,
            height: height as usize,
            pixels: vec![background; width as usize],
            bounds: Rect::new(0., 0., f64::from(width), f64::from(height)),
            layout: Layout::Rows {
                rows: Rows::default(),
                shade: RowShade::Rgba,
            },
        }
    }

    pub(crate) fn set_grid_origin(&mut self, origin: kurbo::Vec2) {
        self.bounds =
            Rect::from_origin_size(origin.to_point(), (self.width as f64, self.height as f64));
    }

    pub(crate) fn set_row_shade(&mut self, shading: RowShade<'a>) {
        if let Layout::Rows { shade, .. } = &mut self.layout {
            *shade = shading;
        }
    }

    fn make_dense(&mut self, meter: &mut dyn Meter) -> Result<Rows, Exhausted> {
        let len = self.width.checked_mul(self.height).ok_or(Exhausted)?;
        let bytes = len
            .checked_mul(size_of::<P>())
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(Exhausted)?;
        if !meter.hold(bytes) {
            return Err(Exhausted);
        }
        take(meter, Cost::of(len))?;
        let Layout::Rows { rows, .. } = std::mem::replace(&mut self.layout, Layout::Dense) else {
            unreachable!()
        };
        let old_bytes = self.pixels.capacity() * size_of::<P>();
        self.pixels
            .try_reserve_exact(len - self.pixels.len())
            .map_err(|_| Exhausted)?;
        self.pixels.resize(len, self.pixels[0]);
        meter.release_bytes(old_bytes);
        Ok(rows)
    }

    pub(crate) fn emit_rows(
        mut self,
        background: P,
        meter: &mut dyn Meter,
        mut emit: impl FnMut(&mut [P]),
    ) -> Result<(), Exhausted> {
        let Layout::Rows { mut rows, shade } = self.layout else {
            for row in self.pixels.chunks_exact_mut(self.width) {
                emit(row);
            }
            return Ok(());
        };
        take(meter, crate::function::sorting(Cost::of(rows.spans.len())))?;
        rows.spans.sort_unstable_by_key(|s| (s.y, s.order));
        let bytes = rows.bytes_after(0, 0);
        let mut spans = rows.spans.iter().peekable();
        for y in 0..self.height {
            self.pixels.fill(background);
            while let Some(span) = spans.next_if(|s| s.y as usize == y) {
                let pixels = &mut self.pixels[span.start as usize..span.end as usize];
                match &shade {
                    RowShade::Rgba => {
                        rows.paint(self.bounds.origin(), span, pixels, &|v: &[f32; 4]| {
                            P::evaluated(Some(*v))
                        });
                    }
                    RowShade::Parameter(lut) => {
                        rows.paint(self.bounds.origin(), span, pixels, &|v: &[f32; 1]| {
                            P::evaluated(Some(
                                lut.as_ref().map_or([v[0], 0., 0., 0.], |lut| lut.get(v[0])),
                            ))
                        });
                    }
                    RowShade::Direct {
                        pattern,
                        num_components,
                    } => match num_components {
                        1 => rows.paint(self.bounds.origin(), span, pixels, &|v: &[f32; 1]| {
                            P::evaluated(Some(pattern.convert(v)))
                        }),
                        2 => rows.paint(self.bounds.origin(), span, pixels, &|v: &[f32; 2]| {
                            P::evaluated(Some(pattern.convert(v)))
                        }),
                        3 => rows.paint(self.bounds.origin(), span, pixels, &|v: &[f32; 3]| {
                            P::evaluated(Some(pattern.convert(v)))
                        }),
                        4 => rows.paint(self.bounds.origin(), span, pixels, &|v: &[f32; 4]| {
                            P::evaluated(Some(pattern.convert(v)))
                        }),
                        _ => rows.paint(
                            self.bounds.origin(),
                            span,
                            pixels,
                            &|v: &[f32; crate::function::MAX_COMPONENTS]| {
                                P::evaluated(Some(pattern.convert(&v[..*num_components])))
                            },
                        ),
                    },
                }
            }
            emit(&mut self.pixels);
        }
        drop(rows);
        meter.release_bytes(bytes);
        Ok(())
    }

    pub(crate) fn for_points(
        points: &[Point],
        background: P,
        meter: &mut dyn Meter,
    ) -> Result<Self, Exhausted> {
        let bytes = points
            .len()
            .checked_mul(size_of::<(Point, usize)>() + size_of::<P>())
            .ok_or(Exhausted)?;
        if !meter.hold(bytes) {
            return Err(Exhausted);
        }
        take(
            meter,
            crate::function::sorting(Cost::of(points.len())) + Cost::of(points.len()),
        )?;
        let area = bounds(points);
        let mut locations: Vec<_> = points.iter().copied().zip(0..).collect();
        let by_x = area.width() > area.height();
        locations.sort_unstable_by(|(a, _), (b, _)| {
            Sparse::axis(*a, by_x).total_cmp(&Sparse::axis(*b, by_x))
        });
        Ok(Self {
            width: 0,
            height: 0,
            pixels: vec![background; points.len()],
            bounds: area,
            layout: Layout::Points(Sparse {
                locations,
                by_x,
                patch_index: None,
            }),
        })
    }

    pub(crate) fn bounds(&self) -> Rect {
        self.bounds
    }

    pub(crate) fn is_visible(&self, points: &[Point]) -> bool {
        bounds(points).overlaps(self.bounds())
    }

    pub(crate) fn patch_visible(
        &mut self,
        area: Rect,
        meter: &mut dyn Meter,
    ) -> Result<bool, Exhausted> {
        if !area.overlaps(self.bounds) {
            return Ok(false);
        }
        let Layout::Points(sparse) = &mut self.layout else {
            return Ok(pixel_index(area.x0, self.bounds.x0, self.width)
                < pixel_index(area.x1, self.bounds.x0, self.width)
                && pixel_index(area.y0, self.bounds.y0, self.height)
                    < pixel_index(area.y1, self.bounds.y0, self.height));
        };
        sparse.patch_visible(area, meter)
    }

    pub(crate) fn fill_triangle<const N: usize>(
        &mut self,
        points: [Point; 3],
        values: [[f32; N]; 3],
        shade: &impl Fn(&[f32; N]) -> P,
        sample_cost: Cost,
        meter: &mut dyn Meter,
    ) -> Result<(), Exhausted> {
        let [p0, p1, p2] = points;
        let (e1, e2) = (p1 - p0, p2 - p0);
        let det = e1.x * e2.y - e1.y * e2.x;

        if det == 0.0 || !det.is_finite() {
            return Ok(());
        }

        let coefficients: [[f64; 3]; N] = std::array::from_fn(|c| {
            // Keep decoded component overflow from turning a constant plane into NaNs.
            let [v0, v1, v2] = values
                .each_ref()
                .map(|v| f64::from(v[c].clamp(f32::MIN, f32::MAX)));
            let d1 = v1 - v0;
            let d2 = v2 - v0;
            [
                v0,
                (d1 * e2.y - d2 * e1.y) / det,
                (d2 * e1.x - d1 * e2.x) / det,
            ]
        });
        let mut sorted = points;
        sorted.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        let [top, middle, bottom] = sorted;

        let span = |y| {
            let long = edge_x(top, bottom, y);
            let short = if y < middle.y {
                edge_x(top, middle, y)
            } else {
                edge_x(middle, bottom, y)
            };
            long.min(short)..long.max(short)
        };
        if let Layout::Points(sparse) = &self.layout {
            let area = bounds(&points);
            let (lo, hi) = if sparse.by_x {
                (area.x0, area.x1)
            } else {
                (area.y0, area.y1)
            };
            take(
                meter,
                Cost::new(
                    2 * u64::from(
                        usize::BITS - sparse.locations.len().saturating_sub(1).leading_zeros() + 1,
                    ),
                ),
            )?;
            if !lo.is_finite() || !hi.is_finite() {
                return Ok(());
            }
            let lower = sparse
                .locations
                .partition_point(|(p, _)| Sparse::axis(*p, sparse.by_x) < lo);
            let upper = sparse
                .locations
                .partition_point(|(p, _)| Sparse::axis(*p, sparse.by_x) <= hi);
            take(
                meter,
                (sample_cost + Cost::of(N + 4)).times((upper - lower) as u64),
            )?;
            for &(point, index) in &sparse.locations[lower..upper] {
                if (top.y..bottom.y).contains(&point.y) && span(point.y).contains(&point.x) {
                    let d = point - p0;
                    self.pixels[index] = shade(&PlaneRow::new(&coefficients, d.y).at(d.x));
                }
            }
            return Ok(());
        }

        let first_row = pixel_index(top.y, self.bounds.y0, self.height);
        let end_row = pixel_index(bottom.y, self.bounds.y0, self.height);

        take(meter, Cost::of(end_row - first_row))?;
        let mut plane = None;
        for y in first_row..end_row {
            let center_y = center(self.bounds.y0, y);
            let range = span(center_y);
            let start = pixel_index(range.start, self.bounds.x0, self.width);
            let end = pixel_index(range.end, self.bounds.x0, self.width);

            if start >= end {
                continue;
            }

            take(
                meter,
                (sample_cost + Cost::of(N + 1)).times((end - start) as u64),
            )?;
            // When pending spans would take more space than the image, paint in place.
            let dense_bytes = self
                .width
                .saturating_mul(self.height)
                .saturating_mul(size_of::<P>());
            if let Layout::Rows {
                rows,
                shade: row_shade,
            } = &mut self.layout
            {
                let add = usize::from(plane.is_none());
                let count = match row_shade {
                    RowShade::Direct { num_components, .. } => *num_components,
                    _ => N,
                };
                if rows.bytes_after(1, add * count) <= dense_bytes {
                    let index = match plane {
                        Some(index) => index,
                        None => {
                            let index = compact(rows.planes.len())?;
                            let offset = rows.data.len();
                            push_metered(&mut rows.planes, Plane { p0, offset }, meter)?;
                            rows.components = count;
                            reserve_metered(&mut rows.data, count, meter)?;
                            rows.data.extend_from_slice(&coefficients[..count]);
                            plane = Some(index);
                            index
                        }
                    };
                    let span = Span {
                        order: compact(rows.spans.len())?,
                        y: compact(y)?,
                        start: compact(start)?,
                        end: compact(end)?,
                        plane: index,
                    };
                    push_metered(&mut rows.spans, span, meter)?;
                    continue;
                }
                let rows = self.make_dense(meter)?;
                for span in &rows.spans {
                    let offset = span.y as usize * self.width;
                    rows.paint(
                        self.bounds.origin(),
                        span,
                        &mut self.pixels[offset + span.start as usize..offset + span.end as usize],
                        shade,
                    );
                }
                let bytes = rows.bytes_after(0, 0);
                drop(rows);
                meter.release_bytes(bytes);
            }
            PlaneRow::new(&coefficients, center_y - p0.y).paint(
                self.bounds.x0 + start as f64,
                p0.x,
                &mut self.pixels[y * self.width + start..y * self.width + end],
                shade,
            );
        }
        Ok(())
    }
}

enum Layout<'a> {
    Dense,
    Points(Sparse),
    Rows { rows: Rows, shade: RowShade<'a> },
}

pub(crate) enum RowShade<'a> {
    Rgba,
    Parameter(Option<ColorLut>),
    Direct {
        pattern: &'a EncodedShadingPattern,
        num_components: usize,
    },
}

#[derive(Default)]
struct Rows {
    components: usize,
    spans: Vec<Span>,
    planes: Vec<Plane>,
    data: Vec<[f64; 3]>,
}

impl Rows {
    fn bytes_after(&self, spans: usize, coefficients: usize) -> usize {
        fn bytes<T>(v: &Vec<T>, additional: usize) -> usize {
            capacity_after(v, additional).saturating_mul(size_of::<T>())
        }
        bytes(&self.spans, spans)
            .saturating_add(bytes(&self.planes, usize::from(coefficients > 0)))
            .saturating_add(bytes(&self.data, coefficients))
    }

    fn paint<P, const N: usize>(
        &self,
        origin: Point,
        span: &Span,
        pixels: &mut [P],
        shade: &impl Fn(&[f32; N]) -> P,
    ) {
        let plane = &self.planes[span.plane as usize];
        let coefficients = &self.data[plane.offset..plane.offset + self.components];
        PlaneRow::new(coefficients, center(origin.y, span.y as usize) - plane.p0.y).paint(
            origin.x + f64::from(span.start),
            plane.p0.x,
            pixels,
            shade,
        );
    }
}

struct PlaneRow<const N: usize>([[f64; 2]; N]);

impl<const N: usize> PlaneRow<N> {
    fn new(coefficients: &[[f64; 3]], y: f64) -> Self {
        let mut row = [[0.; 2]; N];
        for (component, &[v, dx, dy]) in row.iter_mut().zip(coefficients) {
            *component = [v + dy * y, dx];
        }
        Self(row)
    }

    fn at(&self, x: f64) -> [f32; N] {
        self.0.map(|[base, dx]| (base + dx * x) as f32)
    }

    fn paint<P>(&self, start: f64, origin: f64, pixels: &mut [P], shade: &impl Fn(&[f32; N]) -> P) {
        for (x, pixel) in pixels.iter_mut().enumerate() {
            *pixel = shade(&self.at(center(start, x) - origin));
        }
    }
}

struct Plane {
    p0: Point,
    offset: usize,
}

struct Span {
    order: u32,
    y: u32,
    start: u32,
    end: u32,
    plane: u32,
}

fn compact(value: usize) -> Result<u32, Exhausted> {
    u32::try_from(value).map_err(|_| Exhausted)
}

struct Sparse {
    patch_index: Option<PatchIndex>,
    locations: Vec<(Point, usize)>,
    by_x: bool,
}

impl Sparse {
    fn patch_visible(&mut self, mut area: Rect, meter: &mut dyn Meter) -> Result<bool, Exhausted> {
        // A y-sorted batch tests x against interpolated spans, which can round past the vertices.
        if !self.by_x {
            let slack = edge_x_slack(area);
            area.x0 -= slack;
            area.x1 += slack;
        }
        if self.locations.len() <= PatchIndex::LEAF_SIZE {
            take(meter, Cost::of(self.locations.len()))?;
            return Ok(self
                .locations
                .iter()
                .any(|&(p, _)| contains_sample(area, p)));
        }
        let index = match &mut self.patch_index {
            Some(index) => index,
            None => self
                .patch_index
                .insert(PatchIndex::new(&self.locations, meter)?),
        };
        let mut remaining = index.visit_limit;
        index.intersects(1, &index.points, area, &mut remaining, meter)
    }

    fn axis(p: Point, x: bool) -> f64 {
        if x { p.x } else { p.y }
    }
}

struct PatchIndex {
    points: Vec<Point>,
    bounds: Vec<Rect>,
    visit_limit: usize,
}

impl PatchIndex {
    const LEAF_SIZE: usize = 8;
    const VISITS_PER_LEVEL: usize = 16;

    fn new(locations: &[(Point, usize)], meter: &mut dyn Meter) -> Result<Self, Exhausted> {
        let n = locations.len();
        let nodes = 2 * n.div_ceil(Self::LEAF_SIZE).next_power_of_two();
        let bytes = nodes
            .checked_mul(size_of::<Rect>())
            .and_then(|b| b.checked_add(n * size_of::<Point>()))
            .ok_or(Exhausted)?;
        if !meter.hold(bytes) {
            return Err(Exhausted);
        }
        take(
            meter,
            crate::function::sorting(Cost::of(n)).times(2) + Cost::of(n) + Cost::of(nodes),
        )?;
        let mut points = Vec::new();
        points.try_reserve_exact(n).map_err(|_| Exhausted)?;
        points.extend(locations.iter().map(|&(p, _)| p));
        let mut bounds = Vec::new();
        bounds.try_reserve_exact(nodes).map_err(|_| Exhausted)?;
        bounds.resize(nodes, Rect::ZERO);
        Self::build(&mut bounds, 1, &mut points, true);
        Ok(Self {
            points,
            bounds,
            visit_limit: Self::VISITS_PER_LEVEL * (n.ilog2() as usize + 1),
        })
    }

    fn build(nodes: &mut [Rect], node: usize, points: &mut [Point], by_x: bool) -> Rect {
        let area = if points.len() <= Self::LEAF_SIZE {
            bounds(points)
        } else {
            let mid = points.len() / 2;
            points.select_nth_unstable_by(mid, |a, b| {
                Sparse::axis(*a, by_x).total_cmp(&Sparse::axis(*b, by_x))
            });
            let (left, right) = points.split_at_mut(mid);
            Self::build(nodes, 2 * node, left, !by_x).union(Self::build(
                nodes,
                2 * node + 1,
                right,
                !by_x,
            ))
        };
        nodes[node] = area;
        area
    }

    fn intersects(
        &self,
        node: usize,
        points: &[Point],
        area: Rect,
        remaining: &mut usize,
        meter: &mut dyn Meter,
    ) -> Result<bool, Exhausted> {
        // A fragmented query can keep the patch and leave coverage to the rasterizer.
        if *remaining == 0 {
            return Ok(true);
        }
        *remaining -= 1;
        take(meter, Cost::new(1))?;
        if !self.bounds[node].overlaps(area) {
            return Ok(false);
        }
        if points.len() <= Self::LEAF_SIZE {
            take(meter, Cost::of(points.len()))?;
            return Ok(points.iter().any(|&p| contains_sample(area, p)));
        }
        let (left, right) = points.split_at(points.len() / 2);
        Ok(self.intersects(2 * node, left, area, remaining, meter)?
            || self.intersects(2 * node + 1, right, area, remaining, meter)?)
    }
}

fn contains_sample(area: Rect, point: Point) -> bool {
    (area.x0..=area.x1).contains(&point.x) && (area.y0..=area.y1).contains(&point.y)
}

fn edge_x_slack(area: Rect) -> f64 {
    let width = area.width();
    let coarse = 4. * width;
    if !(width * area.height()).is_finite() || !coarse.is_finite() {
        return f64::INFINITY;
    }
    // Here distinct y endpoints differ by at least half an ulp at sqrt(MIN_POSITIVE).
    if area.y0 >= f64::MIN_POSITIVE.sqrt() || area.y1 <= -f64::MIN_POSITIVE.sqrt() {
        return 16. * f64::EPSILON * area.x0.abs().max(area.x1.abs()).max(1.);
    }
    // Even for subnormals, rounding the product and quotient can each at most double their magnitude.
    coarse
}

fn center(origin: f64, index: usize) -> f64 {
    (origin + index as f64) + 0.5
}

fn pixel_index(coordinate: f64, origin: f64, len: usize) -> usize {
    let index = ((coordinate - origin) as usize).min(len);
    index + usize::from(index < len && center(origin, index) < coordinate)
}

fn edge_x(a: Point, b: Point, y: f64) -> f64 {
    let (a, b) = if (a.y, a.x) <= (b.y, b.x) {
        (a, b)
    } else {
        (b, a)
    };

    a.x + (y - a.y) * (b.x - a.x) / (b.y - a.y)
}

pub(crate) fn bounds(points: &[Point]) -> Rect {
    points
        .iter()
        .fold(Rect::from_points(points[0], points[0]), |bounds, point| {
            bounds.union_pt(*point)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_patch_visibility_uses_cropped_grid_centers() {
        let mut canvas = Canvas::new(4, 4, [0.; 4]);
        canvas.set_grid_origin(kurbo::Vec2::new(1.25, 2.125));
        let (x, y) = (2.75_f64, 3.625_f64);
        let mut meter = crate::encode::Unmetered;
        for (area, visible) in [
            (Rect::new(x, y, x.next_up(), y.next_up()), true),
            (Rect::new(x - 0.5, y, x, y.next_up()), false),
            (Rect::new(x, y - 0.5, x.next_up(), y), false),
        ] {
            assert_eq!(canvas.patch_visible(area, &mut meter).unwrap(), visible);
        }
    }

    #[test]
    fn fractional_crop_preserves_half_open_seam() {
        let seam = 4.6_f64;
        for (origin, index) in [(0.1, 4), (1.1, 3)] {
            assert_eq!(center(origin, index), seam);
            assert_eq!(pixel_index(seam, origin, 10), index);
            assert_eq!(pixel_index(seam.next_up(), origin, 10), index + 1);
        }
    }
}
