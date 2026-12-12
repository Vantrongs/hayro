use super::*;
use crate::x_object::decode::{convert_band, premultiply, unblend_matte};
use hayro_syntax::Filter;
use hayro_syntax::object::stream::{
    DecodedReader, ImageData as Metadata, JpegRows, LazyJpegRegions, ProgressiveJpegRegions,
};
use std::sync::atomic::AtomicBool;

const BAND_BYTES: usize = 128 * 1024;
const MAX_PROGRESSIVE_CHECKPOINT_BYTES: usize = 2 << 20;

#[derive(Default)]
struct Window {
    base: u64,
    data: Vec<u8>,
}

impl Window {
    fn append(&mut self, offset: u64, start: u64, end: u64, chunk: &[u8]) {
        let discard = start.saturating_sub(self.base).min(self.data.len() as u64) as usize;
        self.data.drain(..discard);
        let skip = start.saturating_sub(offset).min(chunk.len() as u64) as usize;
        self.base += (discard + skip) as u64;
        let needed = self.data.len() + chunk.len() - skip;
        if needed > self.data.capacity() {
            let capacity = self
                .data
                .capacity()
                .saturating_mul(2)
                .min((end - self.base) as usize);
            self.data
                .reserve_exact(capacity.max(needed) - self.data.len());
        }
        self.data.extend_from_slice(&chunk[skip..]);
    }

    fn read(&self, offset: u64, target: &mut [u8]) -> Result<(), RequestError> {
        let at = usize::try_from(offset.checked_sub(self.base).ok_or(RequestError::Failed)?)
            .map_err(|_| RequestError::Failed)?;
        target.copy_from_slice(
            self.data
                .get(at..)
                .and_then(|s| s.get(..target.len()))
                .ok_or(RequestError::Failed)?,
        );
        Ok(())
    }
}

enum Producer<'a> {
    Direct(u64),
    Finished,
    Packed(Vec<u8>),
    Jpeg(Box<JpegRows<'a>>),
    Indexed(Box<LazyJpegRegions<'a>>),
    Progressive(Box<ProgressiveJpegRegions<'a>>),
    Filter(Box<DecodedReader<'a>>),
}

impl Producer<'_> {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Packed(bytes) => bytes.capacity(),
            Self::Jpeg(jpeg) => jpeg.retained_bytes(),
            Self::Indexed(jpeg) => jpeg.retained_bytes(),
            Self::Progressive(index) => index.retained_bytes(),
            Self::Filter(f) => size_of_val(&**f) + f.retained_bytes(),
            _ => 0,
        }
    }
}

self_cell::self_cell!(
    struct StreamRows {
        owner: OwnedStream,
        #[not_covariant]
        dependent: Producer,
    }
);

pub(super) struct Bands {
    reader: StreamRows,
    scratch: Vec<u8>,
    decoder_scratch: usize,
    producer_budget: usize,
    target: Option<(u32, u32)>,

    token: Arc<AtomicBool>,
    needs_rewind: bool,
    failed: bool,
    reducible: bool,
    window: Window,
    bytes: u64,
    eof: bool,
    stride: usize,
    pixel_bits: usize,
    metadata: Option<Metadata>,
    bits: u8,
    keyed: bool,
    mask: Option<Box<Self>>,
    matte: Option<[u8; 3]>,
    sample_format: PixelFormat,
    pub(super) layout: ImageLayout,
}

pub(super) struct Band {
    pub(super) data: Option<Vec<u8>>,
    pub(super) width: usize,
    pub(super) rows: u32,
    pub(super) bytes: u64,
}

impl Bands {
    pub(super) fn new(
        asset: &ImageAsset,
        token: &Arc<AtomicBool>,
        hint: Option<(u32, u32)>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Self, RequestError> {
        Self::from_stream(&asset.0.samples, token.clone(), hint, fits)
    }

    fn from_stream(
        obj: &Samples<OwnedStream>,
        token: Arc<AtomicBool>,
        hint: Option<(u32, u32)>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Self, RequestError> {
        if obj.in_data != 0 {
            return Err(RequestError::Failed);
        }
        let mask = if obj.has_mask_stream {
            Some(Box::new(Self::from_stream(
                obj.mask.as_deref().ok_or(RequestError::Failed)?,
                token.clone(),
                None,
                fits,
            )?))
        } else {
            None
        };
        let cs = obj.color_space.as_ref().ok_or(RequestError::Failed)?;
        let reducible = obj.kind == ImageKind::Image
            && mask.is_none()
            && obj.key.is_none()
            && cs.is_device_gray_or_rgb()
            && obj.transfer_function.is_none()
            && obj.decode.is_none();
        let target = hint.filter(|_| reducible);
        let mask_bytes = mask.as_ref().map_or(0, |m| m.open_bytes());
        let keyed = obj.transparent_tail(cs.num_components());
        let channels = usize::from(cs.num_components());
        let bpc = obj.bpc.unwrap_or(if obj.kind == ImageKind::StencilMask {
            1
        } else {
            8
        });
        let producer_budget = std::cell::Cell::new(0);
        let (reader, metadata) = Self::producer(obj, &token, target, &|bytes| {
            record_approved(
                &producer_budget,
                bytes,
                fits(mask_bytes.saturating_add(bytes)),
            )
        })?;
        let (width, height) = metadata
            .as_ref()
            .map_or((obj.width, obj.height), |m| (m.width, m.height));
        let bits = metadata.as_ref().map_or(bpc, |i| i.bits_per_component);
        if !matches!(bits, 1..=16) {
            return Err(RequestError::Failed);
        }
        let stride = (width as usize)
            .checked_mul(channels)
            .ok_or(RequestError::Failed)?
            .checked_mul(usize::from(bits))
            .ok_or(RequestError::Failed)?
            .div_ceil(8);
        if stride == 0 {
            return Err(RequestError::Failed);
        }
        let gray = obj
            .transfer_function
            .as_ref()
            .is_none_or(|tf| matches!(tf, ActiveTransferFunction::Single(_)))
            && cs.to_luma(&mut []).is_some();
        let matte = obj
            .matte
            .as_ref()
            .filter(|values| obj.has_soft_mask && values.len() == channels)
            .map(|values| {
                let mut rgb = [0; 3];
                cs.convert_values(values, &mut rgb);
                rgb
            });
        let to_image = reader.with_dependent(|_, r| match r {
            Producer::Jpeg(jpeg) => {
                let pitch = f64::from(jpeg.sample_pitch());
                let (coded_width, coded_height) = jpeg.coded_dimensions();
                (
                    pitch * f64::from(obj.width) / f64::from(coded_width),
                    pitch * f64::from(obj.height) / f64::from(coded_height),
                )
            }
            _ => (
                f64::from(obj.width) / f64::from(width),
                f64::from(obj.height) / f64::from(height),
            ),
        });
        let mut layout = ImageLayout {
            image: PlaneLayout {
                width,
                height,
                to_image,
                interpolate: obj.interpolate,
                format: match (obj.kind, gray, keyed && mask.is_none()) {
                    (ImageKind::Image, true, true) => PixelFormat::LumaAlpha,
                    (ImageKind::Image, false, true) => PixelFormat::RgbAlpha,
                    (ImageKind::Image, true, false) => PixelFormat::Luma,
                    (ImageKind::Image, false, false) => PixelFormat::Rgb,
                    _ => PixelFormat::Alpha,
                },
            },
            mask: None,
        };
        let sample_format = layout.image.format;
        if let Some(m) = &mask {
            let plane = m.layout.image;
            if plane.width == obj.width
                && plane.height == obj.height
                && plane.interpolate == obj.interpolate
            {
                layout.image.format = sample_format.with_alpha();
            } else {
                if matte.is_some() {
                    return Err(RequestError::Failed);
                }
                layout.mask = Some(PlaneLayout {
                    to_image: (
                        f64::from(obj.width) / f64::from(plane.width),
                        f64::from(obj.height) / f64::from(plane.height),
                    ),
                    format: PixelFormat::Alpha,
                    ..plane
                });
            }
        }
        let band = stride * (BAND_BYTES / stride).clamp(1, 64);
        let decoder_scratch = reader.with_dependent(|_, r| match r {
            Producer::Jpeg(_) => band,
            Producer::Filter(f) => band.min(BAND_BYTES).saturating_add(f.working_bytes()),
            _ => 0,
        });
        let bands = Self {
            producer_budget: producer_budget.get(),
            target,
            needs_rewind: false,
            failed: false,
            reducible,
            decoder_scratch,
            mask,
            matte,
            sample_format,
            reader,
            token,
            scratch: Vec::new(),

            window: Window::default(),
            bytes: 0,
            eof: false,
            stride,
            pixel_bits: channels * usize::from(bits),
            metadata,
            bits,
            keyed,
            layout,
        };
        if (bands.producer_budget != 0
            || bands.mask.as_ref().is_some_and(|m| m.producer_budget != 0))
            && !fits(bands.open_bytes())
        {
            return Err(RequestError::Budget);
        }
        Ok(bands)
    }

    pub(super) fn enable_regions(
        &mut self,
        obj: &Samples<OwnedStream>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<(), RequestError> {
        let separate = self.layout.mask.is_some();
        // Reserve both baseline indexes before sharing any space left for checkpoints.
        let held = self.own_open_bytes();
        let mask_extra = if let Some(mask) = &mut self.mask {
            mask.prepare_index(separate, &|n| fits(held.saturating_add(n)))?
        } else {
            None
        };
        let color_extra = self.prepare_index(separate, fits)?;
        let count = usize::from(color_extra.is_some()) + usize::from(mask_extra.is_some());
        if count == 0 {
            return Ok(());
        }
        let base = self
            .open_bytes()
            .saturating_add(color_extra.unwrap_or(0))
            .saturating_add(mask_extra.unwrap_or(0));
        // A common share keeps either index from losing space as the cap increases.
        let share = checkpoint_share(|n| fits(base.saturating_add(count * n)));
        if share == 0 {
            return Ok(());
        }
        if color_extra.is_some() {
            let held = self.mask.as_ref().map_or(0, |mask| mask.open_bytes());
            self.enable_progressive(obj, share, &|n| fits(held.saturating_add(n)))?;
        }
        if mask_extra.is_some() {
            let held = self.own_open_bytes();
            self.mask.as_mut().unwrap().enable_progressive(
                obj.mask.as_deref().ok_or(RequestError::Failed)?,
                share,
                &|n| fits(held.saturating_add(n)),
            )?;
        }
        Ok(())
    }

    fn prepare_index(
        &mut self,
        separate: bool,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Option<usize>, RequestError> {
        let held = self.open_bytes();
        let result = self.reader.with_dependent_mut(|_, producer| {
            let Producer::Jpeg(jpeg) = producer else {
                return Ok(None);
            };
            let Some(bytes) = jpeg.index_scratch()? else {
                return Ok(jpeg.can_index_progressive()?.then(|| {
                    jpeg.progressive_fixed_bytes()
                        .saturating_sub(jpeg.retained_bytes())
                        .saturating_sub(self.decoder_scratch)
                }));
            };
            if !fits(held.saturating_add(bytes)) {
                return Err(RequestError::Budget);
            }
            let Producer::Jpeg(jpeg) = std::mem::replace(producer, Producer::Finished) else {
                unreachable!()
            };
            let index = jpeg.into_lazy_regions()?.ok_or(RequestError::Failed)?;
            *producer = Producer::Indexed(Box::new(index));
            self.decoder_scratch = 0;
            Ok(None)
        });
        if separate && result == Err(RequestError::Failed) {
            self.fail_producer();
            self.decoder_scratch = 0;
            return Ok(None);
        }
        result
    }

    fn enable_progressive(
        &mut self,
        obj: &Samples<OwnedStream>,
        budget: usize,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<(), RequestError> {
        let result = self.reader.with_dependent_mut(|_, producer| {
            let Producer::Jpeg(jpeg) = std::mem::replace(producer, Producer::Finished) else {
                unreachable!()
            };
            let limit = jpeg.progressive_fixed_bytes().saturating_add(budget);
            let index = jpeg.into_progressive_regions(budget)?;
            if index.max_checkpoint_bytes() == 0 || index.workspace_bytes() > limit {
                return Err(RequestError::Budget);
            }
            self.producer_budget = 0;
            *producer = Producer::Progressive(Box::new(index));
            self.decoder_scratch = 0;
            Ok(())
        });
        match result {
            Err(RequestError::Budget | RequestError::Failed) => self.reopen_with_fits(obj, fits),
            _ => result,
        }
    }

    fn fail_producer(&mut self) {
        self.reader
            .with_dependent_mut(|_, p| *p = Producer::Finished);
        self.scratch = Vec::new();
        self.window = Window::default();
        self.failed = true;
    }

    pub(super) fn overview_grids(&self, fits: &dyn Fn(usize) -> bool) -> [Option<(u32, u32)>; 2] {
        const MAX_OVERVIEW_BYTES: usize = 32 << 20;
        let mut bytes = 0_usize;
        let grids = [Plane::Image, Plane::Mask].map(|plane| {
            let layout = self.layout.plane(plane)?;
            let index = self.usable_index(plane).ok()??;
            let pitch = if index.reducible { 1 } else { 8 };
            let grid = (layout.width.div_ceil(pitch), layout.height.div_ceil(pitch));
            bytes = bytes.saturating_add(
                (grid.0 as usize)
                    .saturating_mul(grid.1 as usize)
                    .saturating_mul(layout.format.channels()),
            );
            Some(grid)
        });
        if bytes != 0
            && bytes <= MAX_OVERVIEW_BYTES
            && fits(self.open_bytes().saturating_add(bytes))
        {
            grids
        } else {
            [None; 2]
        }
    }

    fn open_bytes(&self) -> usize {
        self.own_open_bytes()
            .saturating_add(self.mask.as_ref().map_or(0, |m| m.open_bytes()))
    }

    fn own_open_bytes(&self) -> usize {
        self.own_retained_bytes()
            .saturating_add(self.band_buffers())
    }

    fn band_buffers(&self) -> usize {
        let window = self
            .stride
            .saturating_mul(self.band_rows().min(self.layout.image.height as usize));
        if self.decoder_scratch != 0 {
            return self.decoder_scratch.saturating_add(window);
        }
        self.reader.with_dependent(|_, p| match p {
            Producer::Progressive(index) => index
                .workspace_bytes()
                .saturating_sub(index.retained_bytes())
                .saturating_add(window.saturating_sub(self.window.data.capacity())),
            _ => 0,
        })
    }

    fn producer(
        obj: &Samples<OwnedStream>,
        token: &Arc<AtomicBool>,
        target: Option<(u32, u32)>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<(StreamRows, Option<Metadata>), RequestError> {
        let cs = obj.color_space.as_ref().ok_or(RequestError::Failed)?;
        let channels = usize::from(cs.num_components());
        let params = crate::x_object::decode::image_params(obj, target);
        let mut metadata = None;
        let reader = StreamRows::try_new(obj.stream.clone(), |owned| {
            let stream = owned.get().ok_or(RequestError::Failed)?;
            let last_filter = stream.filters().into_iter().rfind(|&f| f != Filter::Crypt);
            if last_filter.is_none() {
                let mut reader = stream.decrypted_reader().map_err(RequestError::from)?;
                if reader.can_seek() {
                    return Ok(Producer::Direct(reader.skip(usize::MAX) as u64));
                }
            }
            if last_filter == Some(Filter::CcittFaxDecode) {
                if !fits(stream.fax_bytes(obj.height).ok_or(RequestError::Failed)?) {
                    return Err(RequestError::Budget);
                }
                let fax = stream
                    .fax_image_with_budget(&params, Some(token.clone()), fits)
                    .map_err(RequestError::from)?;
                let info = fax.image_data.ok_or(RequestError::Failed)?;
                if params.width != info.width || params.height != info.height || channels != 1 {
                    return Err(RequestError::Failed);
                }
                metadata = Some(info);
                return Ok(Producer::Packed(fax.data.into_owned()));
            }
            if last_filter == Some(Filter::DctDecode) {
                let jpeg = stream
                    .jpeg_rows_with_budget(&params, Some(token.clone()), fits)
                    .map_err(RequestError::from)?;
                let info = jpeg.metadata();
                if jpeg.coded_dimensions() != (params.width, params.height)
                    || jpeg.stride() != info.width as usize * channels
                {
                    return Err(RequestError::Failed);
                }
                metadata = Some(info);
                Ok(Producer::Jpeg(Box::new(jpeg)))
            } else {
                Ok(Producer::Filter(Box::new(
                    stream
                        .decoded_reader(Some(token.clone()))
                        .map_err(RequestError::from)?,
                )))
            }
        })?;
        Ok((reader, metadata))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.own_retained_bytes()
            .saturating_add(self.mask.as_ref().map_or(0, |m| m.retained_bytes()))
    }

    fn own_retained_bytes(&self) -> usize {
        let producer_bytes = self.reader.with_dependent(|_, p| p.retained_bytes());
        self.window
            .data
            .capacity()
            .saturating_add(size_of::<Self>())
            .saturating_add(self.scratch.capacity())
            .saturating_add(producer_bytes)
    }

    pub(super) fn retarget(
        &mut self,
        obj: &Samples<OwnedStream>,
        hint: Option<(u32, u32)>,
    ) -> bool {
        if !self.reducible {
            return [Plane::Image, Plane::Mask].into_iter().any(|plane| {
                self.usable_producers(plane)
                    .is_ok_and(|mut producers| producers.any(|p| p.indexed() || p.progressive()))
            });
        }
        if self.failed {
            return false;
        }
        if let Some(reusable) = self.reader.with_dependent(|_, p| match p {
            Producer::Progressive(index) => Some(index.matches_target(hint)),
            _ => None,
        }) {
            return reusable;
        }
        let Some(pitch) = self.reader.with_dependent_mut(|_, r| match r {
            Producer::Indexed(reader) if !reader.is_failed() => Some(reader.set_target(hint)),
            _ => None,
        }) else {
            return false;
        };
        let plane = &mut self.layout.image;
        plane.width = obj.width.div_ceil(pitch);
        plane.height = obj.height.div_ceil(pitch);
        plane.to_image = (f64::from(pitch), f64::from(pitch));
        let metadata = self.metadata.as_mut().unwrap();
        metadata.width = plane.width;
        metadata.height = plane.height;
        self.stride = plane.width as usize * (self.pixel_bits / 8);
        self.target = hint;
        true
    }

    fn for_plane(&self, plane: Plane) -> [Option<&Self>; 2] {
        let mask_plane = if self.layout.mask.is_some() {
            Plane::Mask
        } else {
            Plane::Image
        };
        [
            (plane == Plane::Image).then_some(self),
            self.mask.as_deref().filter(|_| plane == mask_plane),
        ]
    }

    pub(super) fn indexed(&self) -> bool {
        self.reader
            .with_dependent(|_, r| matches!(r, Producer::Indexed(_)))
    }

    pub(super) fn usable_index(&self, plane: Plane) -> Result<Option<&Self>, RequestError> {
        Ok(self.usable_producers(plane)?.find(|p| p.indexed()))
    }

    fn usable_producers(&self, plane: Plane) -> Result<impl Iterator<Item = &Self>, RequestError> {
        let producers = self.for_plane(plane);
        if producers.into_iter().flatten().any(|band| {
            band.failed
                || band.reader.with_dependent(
                    |_, p| matches!(p, Producer::Indexed(index) if index.is_failed()),
                )
        }) {
            return Err(RequestError::Failed);
        }
        Ok(producers.into_iter().flatten())
    }

    fn progressive(&self) -> bool {
        self.reader
            .with_dependent(|_, p| matches!(p, Producer::Progressive(_)))
    }

    pub(super) fn release_workspace(&mut self) {
        self.reader.with_dependent_mut(|_, producer| {
            if let Producer::Progressive(index) = producer {
                index.release_workspace();
            }
        });
        if let Some(mask) = &mut self.mask {
            mask.release_workspace();
        }
    }

    pub(super) fn has_region_state(&self) -> bool {
        let keep = |band: &Self| band.failed || band.indexed() || band.progressive();
        keep(self) || self.mask.as_deref().is_some_and(keep)
    }

    pub(super) fn handle_region_error(&mut self, plane: Plane, error: RequestError) {
        if plane == Plane::Image {
            self.handle_producer_error(error);
        }
        if let Some(mask) = &mut self.mask
            && (plane == Plane::Mask || self.layout.mask.is_none())
        {
            mask.handle_producer_error(error);
        }
    }

    fn handle_producer_error(&mut self, error: RequestError) {
        if error == RequestError::Failed {
            self.fail_producer();
        } else {
            self.needs_rewind = true;
        }
    }

    fn reopen_with_fits(
        &mut self,
        obj: &Samples<OwnedStream>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<(), RequestError> {
        self.reader
            .with_dependent_mut(|_, producer| *producer = Producer::Finished);
        let budget = std::cell::Cell::new(0);
        self.reader = Self::producer(obj, &self.token, self.target, &|n| {
            record_approved(&budget, n, fits(n))
        })?
        .0;
        self.producer_budget = budget.get();
        Ok(())
    }

    fn advance(
        &mut self,
        first: u32,
        end: u32,
        obj: &Samples<OwnedStream>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<(bool, u32, u64), RequestError> {
        use std::sync::atomic::Ordering;
        if self.token.load(Ordering::Relaxed) {
            return Err(RequestError::Cancelled);
        }

        let end_bytes = u64::from(end).saturating_mul(self.stride as u64);
        let start = u64::from(first) * self.stride as u64;
        if self.progressive() {
            if self.needs_rewind || start < self.window.base || start > self.bytes {
                self.window.base = start;
                self.window.data.clear();
                self.bytes = start;
                self.needs_rewind = false;
                self.eof = false;
            }
            if self.bytes >= end_bytes {
                return Ok((true, 0, 0));
            }
            let discard = (start - self.window.base) as usize;
            self.window.data.drain(..discard);
            self.window.base = start;
            let offset = self.window.data.len();
            let needed = (end_bytes - self.bytes) as usize;
            self.window.data.reserve_exact(needed);
            self.window.data.resize(offset + needed, 0);
            let next = (self.bytes / self.stride as u64) as usize;
            let result = self.reader.with_dependent_mut(|_, producer| {
                let Producer::Progressive(index) = producer else {
                    unreachable!()
                };
                let output = &mut self.window.data[offset..];
                match cancel {
                    Some(poll) => index.read_rows_with_poll(next, output, poll),
                    None => index.read_rows(next, output),
                }
            });
            if let Err(error) = result {
                self.window.data.truncate(offset);
                return Err(error.into());
            }
            self.bytes = end_bytes;
            self.eof = end == self.layout.image.height;
            return Ok((true, (needed / self.stride) as u32, 0));
        }
        if self.needs_rewind || start < self.window.base {
            let budget = self.producer_budget;
            self.reopen_with_fits(obj, &|n| n <= budget)?;
            self.needs_rewind = false;
            self.bytes = 0;
            self.eof = false;
            self.window.base = 0;
            self.window.data.clear();
        }
        let read_size = (self.stride * self.band_rows())
            .min(usize::try_from(end_bytes.saturating_sub(self.bytes)).unwrap_or(usize::MAX));
        let direct = self
            .reader
            .with_dependent(|_, r| matches!(r, Producer::Direct(_) | Producer::Packed(_)));
        let mut advanced = 0;
        let mut inflated = 0;
        if !direct && self.bytes < end_bytes && !self.eof {
            let n = self.reader.with_dependent_mut(|_, r| match r {
                Producer::Jpeg(jpeg) => {
                    self.scratch
                        .reserve_exact(read_size.saturating_sub(self.scratch.len()));
                    self.scratch.resize(read_size, 0);
                    jpeg.try_read(&mut self.scratch).map(|n| n * self.stride)
                }
                Producer::Filter(filter) => {
                    self.scratch.resize(read_size.min(BAND_BYTES), 0);
                    let before = filter.inflated_bytes();
                    let result = filter.read(&mut self.scratch);
                    inflated = filter.inflated_bytes() - before;
                    result
                }
                _ => unreachable!(),
            })?;
            if n == 0 {
                self.eof = true;
            } else {
                self.window
                    .append(self.bytes, start, end_bytes, &self.scratch[..n]);
                let previous = self.bytes;
                self.bytes += n as u64;
                advanced = (self.bytes / self.stride as u64 - previous / self.stride as u64) as u32;
                if self.bytes < end_bytes {
                    return Ok((false, advanced, inflated));
                }
            }
            if self.eof
                || self.bytes
                    >= u64::from(self.layout.image.height).saturating_mul(self.stride as u64)
            {
                self.reader
                    .with_dependent_mut(|_, r| *r = Producer::Finished);
                self.scratch = Vec::new();
                self.eof = true;
            }
        }
        Ok((true, advanced, inflated))
    }

    fn samples(
        &mut self,
        columns: &std::ops::Range<u32>,
        first: u32,
        end: u32,
        obj: &Samples<OwnedStream>,
    ) -> Result<Vec<u8>, RequestError> {
        let stored = self.stored_bytes();
        let start = u64::from(first).saturating_mul(self.stride as u64);
        let available = usize::try_from(stored.saturating_sub(start)).unwrap_or(usize::MAX);
        let held =
            super::super::decode::fit_rows(available, self.stride, end - first, self.bits, || {
                self.keyed
            });
        let rows = if self.keyed {
            held / self.stride
        } else {
            (end - first) as usize
        };

        let alignment = 8 / (1 << self.pixel_bits.trailing_zeros().min(3));
        let left = columns.start as usize / alignment * alignment;
        let width = columns.end as usize - left;
        let skip = left * self.pixel_bits / 8;
        let row_len = (width * self.pixel_bits).div_ceil(8);
        let mut native = vec![0; rows * row_len];
        self.reader
            .with_dependent_mut(|_, r| -> Result<(), RequestError> {
                let mut direct = if matches!(r, Producer::Direct(_)) {
                    Some(
                        obj.stream
                            .get()
                            .ok_or(RequestError::Failed)?
                            .decrypted_reader()
                            .map_err(|_| RequestError::Failed)?,
                    )
                } else {
                    None
                };
                let mut position = 0;
                let mut copy = |at: usize, target: &mut [u8]| -> Result<(), RequestError> {
                    let n = held.saturating_sub(at).min(target.len());
                    if n == 0 {
                        return Ok(());
                    }
                    let offset = start.checked_add(at as u64).ok_or(RequestError::Failed)?;
                    let target = &mut target[..n];
                    if let Some(reader) = &mut direct {
                        reader.skip((offset - position) as usize);
                        reader.read(target);
                        position = offset + n as u64;
                    } else if let Producer::Packed(data) = r {
                        target.copy_from_slice(&data[offset as usize..offset as usize + n]);
                    } else {
                        self.window.read(offset, target)?;
                    }
                    Ok(())
                };
                if row_len == self.stride && skip == 0 {
                    copy(0, &mut native)?;
                } else {
                    for (row, dst) in native.chunks_exact_mut(row_len).enumerate() {
                        copy(row * self.stride + skip, dst)?;
                    }
                }
                Ok(())
            })?;
        let c = self.sample_format.channels();
        let mut output = if rows == 0 {
            Vec::new()
        } else {
            let (data, channels) = convert_band(
                obj,
                native,
                self.metadata.clone(),
                width as u32,
                rows as u32,
            )
            .ok_or(RequestError::Failed)?;
            if channels != c {
                return Err(RequestError::Failed);
            }
            data
        };
        let clipped = (columns.start as usize - left) * c;
        let out_stride = columns.len() * c;
        if clipped > 0 {
            for row in 0..rows {
                let offset = row * width * c + clipped;
                output.copy_within(offset..offset + out_stride, row * out_stride);
            }
            output.truncate(rows * out_stride);
        }
        if self.keyed {
            output.resize((end - first) as usize * out_stride, 0);
        }
        Ok(output)
    }

    fn prefix(&self, first: u32) -> u32 {
        let bytes = self
            .stored_bytes()
            .saturating_sub(u64::from(first) * self.stride as u64)
            .min(self.stride as u64);
        (bytes * 8)
            .div_ceil(self.pixel_bits as u64)
            .min(u64::from(self.layout.image.width)) as u32
    }

    pub(super) fn read_band(
        &mut self,
        plane: Plane,
        columns: &std::ops::Range<u32>,
        rows: std::ops::Range<u32>,
        obj: &Samples<OwnedStream>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Band, RequestError> {
        let (first, end) = (rows.start, rows.end);
        let combined = self.mask.is_some() && self.layout.mask.is_none();
        let (ready, mut rows, mut bytes) = if plane == Plane::Image {
            self.advance(first, end, obj, cancel)?
        } else {
            (true, 0, 0)
        };
        let mut prefix = if plane == Plane::Image {
            self.prefix(first)
        } else {
            0
        };
        let mut ready = ready;
        if ready && (plane == Plane::Mask || combined) {
            let mask = self.mask.as_mut().ok_or(RequestError::Failed)?;
            let (done, m, n) = mask.advance(
                first,
                end,
                obj.mask.as_deref().ok_or(RequestError::Failed)?,
                cancel,
            )?;
            ready = done;
            rows += m;
            bytes += n;
            prefix = prefix.max(mask.prefix(first));
        }
        let mut band = Band {
            data: None,
            width: 0,
            rows,
            bytes,
        };
        if ready {
            let end_col = prefix.max(columns.start).saturating_add(1).min(columns.end);
            let cropped = columns.start..end_col;
            band.width = cropped.len();
            band.data = Some(self.read_samples(plane, &cropped, first, end, obj)?);
        }
        Ok(band)
    }

    fn read_samples(
        &mut self,
        plane: Plane,
        columns: &std::ops::Range<u32>,
        first: u32,
        end: u32,
        obj: &Samples<OwnedStream>,
    ) -> Result<Vec<u8>, RequestError> {
        if self.mask.is_none() || plane == Plane::Image && self.layout.mask.is_some() {
            return self.samples(columns, first, end, obj);
        }
        let mask_obj = obj.mask.as_deref().ok_or(RequestError::Failed)?;
        let mask = self.mask.as_mut().unwrap();
        let alpha = mask.samples(columns, first, end, mask_obj)?;
        if plane == Plane::Mask {
            return Ok(alpha);
        }
        let color = self.samples(columns, first, end, obj)?;
        Ok(self.combine(color, alpha, columns.len(), first))
    }

    fn combine(&self, mut color: Vec<u8>, mut alpha: Vec<u8>, width: usize, first: u32) -> Vec<u8> {
        if self.keyed {
            let rows = (self.stored_bytes() / self.stride as u64).saturating_sub(u64::from(first));
            let present = (rows as usize).saturating_mul(width).min(alpha.len());
            alpha[present..].fill(0);
        }
        combine(
            color.as_mut_slice(),
            &alpha,
            self.sample_format.channels(),
            self.matte,
        )
    }

    fn visit_jpeg(
        &mut self,
        obj: &Samples<OwnedStream>,
        columns: std::ops::Range<u32>,
        rows: std::ops::Range<u32>,
        poll: &dyn Fn() -> bool,
        mut emit: impl FnMut(u32, Vec<u8>) -> Result<(), RequestError>,
    ) -> Result<usize, RequestError> {
        let width = columns.len();
        self.reader.with_dependent_mut(|_, producer| {
            let Producer::Indexed(index) = producer else {
                return Err(RequestError::Failed);
            };
            index.read_stripes(columns, rows, poll, |first, native| {
                let rows = native.len() / (width * (self.pixel_bits / 8));
                let (data, c) = convert_band(
                    obj,
                    native,
                    self.metadata.clone(),
                    width as u32,
                    rows as u32,
                )
                .ok_or(RequestError::Failed)?;
                if c != self.sample_format.channels() {
                    return Err(RequestError::Failed);
                }
                emit(first, data)
            })
        })
    }

    fn companion(
        &mut self,
        obj: &Samples<OwnedStream>,
        columns: &std::ops::Range<u32>,
        rows: std::ops::Range<u32>,
        cancel: Option<&dyn Fn() -> bool>,
        work: &mut Work,
    ) -> Result<Vec<u8>, RequestError> {
        let poll = cancel.unwrap_or(&|| false);
        if self.indexed() {
            let mut data =
                Vec::with_capacity(rows.len() * columns.len() * self.sample_format.channels());
            work.mcus +=
                self.visit_jpeg(obj, columns.clone(), rows.clone(), poll, |_, stripe| {
                    data.extend(stripe);
                    Ok(())
                })?;
            work.rows += rows.len() as u32;
            return Ok(data);
        }
        (|| loop {
            if poll() {
                return Err(RequestError::Cancelled);
            }
            let (ready, advanced, inflated) = self.advance(rows.start, rows.end, obj, cancel)?;
            work.rows += advanced;
            work.inflated += inflated;
            if ready {
                return self.samples(columns, rows.start, rows.end, obj);
            }
        })()
        .inspect_err(|&error| self.handle_producer_error(error))
    }

    pub(super) fn visit_indexed(
        &mut self,
        plane: Plane,
        obj: &Samples<OwnedStream>,
        columns: std::ops::Range<u32>,
        rows: std::ops::Range<u32>,
        cancel: Option<&dyn Fn() -> bool>,
        mut emit: impl FnMut(u32, &[u8]),
    ) -> Result<Work, RequestError> {
        let poll = cancel.unwrap_or(&|| false);
        let mut work = Work {
            rows: rows.len() as u32,
            ..Work::default()
        };
        let width = columns.len();
        let mut visit = |p: &mut Self, obj: &Samples<OwnedStream>| {
            p.visit_jpeg(obj, columns.clone(), rows.clone(), poll, |first, data| {
                emit(first, &data);
                Ok(())
            })
        };
        let mcus = if plane == Plane::Mask {
            visit(
                self.mask.as_deref_mut().unwrap(),
                obj.mask.as_deref().unwrap(),
            )?
        } else if self.mask.is_none() || self.layout.mask.is_some() {
            visit(self, obj)?
        } else {
            let mut mask = self.mask.take().unwrap();
            let mask_obj = obj.mask.as_deref().unwrap();
            let c = self.sample_format.channels();
            let matte = self.matte;
            let result = if self.indexed() {
                self.visit_jpeg(obj, columns.clone(), rows, poll, |first, mut color| {
                    let end = first + (color.len() / (width * c)) as u32;
                    let alpha =
                        mask.companion(mask_obj, &columns, first..end, cancel, &mut work)?;
                    emit(first, &combine(&mut color, &alpha, c, matte));
                    Ok(())
                })
            } else {
                mask.visit_jpeg(mask_obj, columns.clone(), rows, poll, |first, alpha| {
                    let end = first + (alpha.len() / width) as u32;
                    let color = self.companion(obj, &columns, first..end, cancel, &mut work)?;
                    emit(first, &self.combine(color, alpha, width, first));
                    Ok(())
                })
            };
            self.mask = Some(mask);
            result?
        };
        work.mcus += mcus;
        Ok(work)
    }

    fn stored_bytes(&self) -> u64 {
        self.reader.with_dependent(|_, r| match r {
            Producer::Direct(len) => *len,
            Producer::Packed(bytes) => bytes.len() as u64,
            Producer::Indexed(_) => u64::from(self.layout.image.height) * self.stride as u64,
            _ => self.bytes,
        })
    }

    pub(super) fn past_samples(&self, plane: Plane, first: u32) -> bool {
        let missing = |b: &Self| {
            b.reader.with_dependent(|_, r| {
                matches!(
                    r,
                    Producer::Direct(_) | Producer::Packed(_) | Producer::Finished
                )
            }) && u64::from(first).saturating_mul(b.stride as u64) >= b.stored_bytes()
        };
        match (plane, &self.mask) {
            (Plane::Mask, Some(mask)) => missing(mask),
            (Plane::Image, Some(mask)) if self.layout.mask.is_none() => {
                missing(self) && missing(mask)
            }
            _ => missing(self),
        }
    }

    pub(super) fn scratch_layout(&self, plane: Plane, fresh: bool) -> [Option<NativeLayout>; 2] {
        let native = |b: &Self| {
            let finished = b
                .reader
                .with_dependent(|_, r| matches!(r, Producer::Finished));
            let rewind_before = if fresh {
                0
            } else {
                b.window.base.div_ceil(b.stride as u64)
            };
            let (mcu, growth, trailer) = b.reader.with_dependent(|_, p| match p {
                Producer::Indexed(index) => (
                    Some(index.mcu_size()),
                    index.pending_checkpoint_bytes(),
                    index.pending_trailer(),
                ),
                _ => (None, 0, None),
            });
            NativeLayout {
                growth,
                trailer,
                mcu,
                stride: b.stride,
                bits: b.pixel_bits,
                channels: b.pixel_bits / usize::from(b.bits) + usize::from(b.keyed),
                converted: b.sample_format.channels(),
                buffers: b.band_buffers(),
                finished: finished && !fresh,
                rewind_before: if b.needs_rewind {
                    u64::MAX
                } else {
                    rewind_before
                },
                producer_budget: b.producer_budget,
                rows: b.band_rows(),
            }
        };
        self.for_plane(plane).map(|band| band.map(native))
    }

    pub(super) fn request_rows(&self, plane: Plane) -> usize {
        self.for_plane(plane)
            .into_iter()
            .flatten()
            .map(Self::band_rows)
            .min()
            .unwrap()
    }

    fn band_rows(&self) -> usize {
        (BAND_BYTES / self.stride).clamp(1, 64)
    }
}

fn checkpoint_share(fits: impl Fn(usize) -> bool) -> usize {
    if fits(MAX_PROGRESSIVE_CHECKPOINT_BYTES) {
        return MAX_PROGRESSIVE_CHECKPOINT_BYTES;
    }
    let mut low = 0;
    let mut high = MAX_PROGRESSIVE_CHECKPOINT_BYTES;
    while high - low > 1 {
        let mid = (low + high) / 2;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

fn combine(color: &mut [u8], alpha: &[u8], channels: usize, matte: Option<[u8; 3]>) -> Vec<u8> {
    let mut data = Vec::with_capacity(color.len() + alpha.len());
    if let Some(matte) = matte {
        unblend_matte(color, channels, alpha, matte);
    }
    premultiply(&mut data, color, channels, alpha);
    data
}

#[derive(Clone, Copy, Default)]
pub(super) struct Work {
    pub(super) rows: u32,
    pub(super) mcus: usize,
    pub(super) inflated: u64,
}

#[derive(Clone, Copy)]
pub(super) struct NativeLayout {
    growth: usize,
    trailer: Option<([usize; 2], usize)>,
    pub(super) mcu: Option<(usize, usize)>,
    stride: usize,
    bits: usize,
    channels: usize,
    converted: usize,
    buffers: usize,
    finished: bool,
    rewind_before: u64,
    producer_budget: usize,
    rows: usize,
}

impl NativeLayout {
    pub(super) fn decoder_bytes(self, first: u32) -> usize {
        if u64::from(first) < self.rewind_before {
            self.buffers.saturating_add(self.producer_budget)
        } else if self.finished {
            0
        } else {
            self.buffers
        }
    }

    pub(super) fn stripe_rows(self) -> Option<usize> {
        self.mcu.map(|(_, h)| 2 * h)
    }

    pub(super) fn bytes(self, mapped: [u32; 4], stripe_rows: usize) -> usize {
        let align = 8 >> self.bits.trailing_zeros().min(3);
        let columns = mapped[2] as usize - (mapped[0] as usize / align * align);
        let row = columns.saturating_mul(self.bits).div_ceil(8);
        let rows = if stripe_rows > 0 {
            stripe_rows
        } else {
            self.rows
        }
        .min((mapped[3] - mapped[1]) as usize);
        let indexed = self.mcu.map_or(0, |(dx, dy)| {
            let padded = columns.saturating_add(4 * dx);
            // zune-jpeg's ScaledPlane holds eight dimensions, a transform, flags and a sample Vec.
            const PLANE_DESCRIPTOR: usize = 10 * size_of::<usize>() + size_of::<Vec<i16>>();
            const PLANES: usize = 4;
            let aligned = padded.div_ceil(16).saturating_mul(16);
            padded
                .saturating_mul(PLANES * 2 * dy * size_of::<i16>() + (2 * dy + 1) * self.channels)
                .saturating_add(aligned.saturating_mul(PLANES * size_of::<i16>()))
                .saturating_add(PLANES * PLANE_DESCRIPTOR)
                .saturating_add(self.growth)
        });
        let companion_window = if self.mcu.is_none() && self.buffers != 0 {
            self.stride.saturating_mul(rows.saturating_sub(self.rows))
        } else {
            0
        };
        let trailer = self.trailer.map_or(0, |([x, y], bytes)| {
            if mapped[2] as usize > x && mapped[3] as usize > y {
                bytes
            } else {
                0
            }
        });
        companion_window
            .saturating_add(trailer)
            .saturating_add(indexed)
            .saturating_add(rows.saturating_mul(
                row.saturating_add(columns.saturating_mul(self.channels + 2 * self.converted)),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x_object::asset::short_rows::{image, pdf};
    use std::io::Write;

    fn crop(grid: (u32, u32), first: u32, end: u32) -> ImageRequest<'static> {
        ImageRequest {
            plane: Plane::Image,
            grid,
            window: [2, first, grid.0 - 1, end],
            cancel: None,
        }
    }

    #[test]
    fn progressive_rewind_reuses_checkpoints_after_eof_and_cancellation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let jpeg = include_bytes!("../../../tests/fixtures/progressive-gray.jpg");
        let doc = pdf(&[("/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode", jpeg)]);
        let asset = image(&doc).asset(None);
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        let grid = (512, 512);
        let last = crop(grid, 511, 512);
        let middle = crop(grid, 386, 389);
        let expected = asset.open(None).unwrap().request(&middle).unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let set_limit = |source: &mut ImageSource, limit| {
            let count = polls.clone();
            count.store(0, Ordering::Relaxed);
            source
                .bands
                .as_mut()
                .unwrap()
                .reader
                .with_dependent_mut(|_, p| {
                    let Producer::Progressive(reader) = p else {
                        panic!()
                    };
                    reader.set_cancel(move || count.fetch_add(1, Ordering::Relaxed) >= limit);
                });
        };
        set_limit(&mut source, usize::MAX);
        source.request(&middle).unwrap();
        let cold = polls.load(Ordering::Relaxed);
        source.request(&last).unwrap();
        let retained = source.checkpoint_bytes();
        let band = source.bands.as_ref().unwrap();
        assert!(band.eof && band.scratch.is_empty() && retained > size_of::<Bands>());
        set_limit(&mut source, 1);
        assert!(matches!(
            source.request(&middle),
            Err(RequestError::Cancelled)
        ));
        assert!(source.checkpoint_bytes() >= retained);
        set_limit(&mut source, cold / 2);
        let resumed = source.request(&middle).unwrap();
        assert_eq!(resumed.data, expected.data);
        assert_eq!(resumed.rows_decoded, 3);
        assert!(polls.load(Ordering::Relaxed) > 0);
        let band = source.bands.as_ref().unwrap();
        assert!(!band.eof && !band.needs_rewind);
        assert_eq!((band.window.base, band.bytes), (386 * 512, 389 * 512));
        let active = band.open_bytes();
        assert!(source.checkpoint_bytes() < active);
        let scratch = source.request_scratch(Plane::Image, grid).unwrap()(last.window);
        assert!(scratch + source.checkpoint_bytes() >= active);
    }

    #[test]
    fn progressive_budget_and_mask_rewinds() {
        let gray = include_bytes!("../../../tests/fixtures/progressive-gray.jpg").as_slice();
        let cmyk = include_bytes!("../../../tests/fixtures/progressive-cmyk.jpg").as_slice();
        for (dict, data) in [
            (
                "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode /SMask 4 0 R",
                gray,
            ),
            (
                "/Width 65 /Height 67 /CS /DeviceCMYK /BPC 8 /Filter /DCTDecode /SMask 4 0 R",
                cmyk,
            ),
        ] {
            let doc = pdf(&[
                (dict, data),
                ("/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode", gray),
            ]);
            let asset = image(&doc).asset(None);
            let mut reference = asset.open(None).unwrap();
            let limit = reference.bands.as_ref().unwrap().open_bytes();
            assert!(matches!(
                asset.open_for_regions(None, |n| n < limit),
                Err(RequestError::Budget)
            ));
            let mut fallback = asset.open_for_regions(None, |n| n <= limit).unwrap();
            assert!(!fallback.retarget_jpeg(None));
            let mut source = asset
                .open_for_regions(None, |n| n <= limit + (64 << 10))
                .unwrap();
            assert!(source.bands.as_ref().unwrap().progressive());
            assert!(
                source
                    .bands
                    .as_ref()
                    .unwrap()
                    .mask
                    .as_ref()
                    .unwrap()
                    .progressive()
            );
            assert!(source.retarget_jpeg(Some((8, 8))));
            for plane in [Plane::Image, Plane::Mask] {
                let Some(p) = source.layout().plane(plane).copied() else {
                    continue;
                };
                for y in [p.height - 7, p.height / 2, 1] {
                    let mut request = crop((p.width, p.height), y, y + 7);
                    request.plane = plane;
                    let expected = reference.request(&request).unwrap().data;
                    assert_eq!(source.request(&request).unwrap().data, expected);
                    assert_eq!(fallback.request(&request).unwrap().data, expected);
                    assert!(source.checkpoint_bytes() < limit + (64 << 10));
                }
            }
        }
    }

    #[test]
    fn indexed_jpeg_overview_is_one_shot() {
        let doc = pdf(&[(
            "/Width 24 /Height 16 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
            include_bytes!("../../../tests/fixtures/baseline-24x16.jpg"),
        )]);
        let asset = image(&doc).asset(None);
        let sequential = asset.open_with_budget(None, |_| true).unwrap();
        assert!(!sequential.is_region_indexed(Plane::Image));
        assert!(!sequential.has_pending_overview(Plane::Image));
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        assert!(!source.is_region_indexed(Plane::Mask));
        assert!(!source.has_pending_overview(Plane::Mask));
        assert!(source.is_region_indexed(Plane::Image));
        assert!(source.has_pending_overview(Plane::Image));
        source
            .request(&ImageRequest {
                plane: Plane::Image,
                grid: (24, 16),
                window: [0, 0, 24, 16],
                cancel: None,
            })
            .unwrap();
        assert!(source.is_region_indexed(Plane::Image));
        assert!(!source.has_pending_overview(Plane::Image));
        assert!(source.retarget_jpeg(Some((3, 2))));
        assert!(source.is_region_indexed(Plane::Image));
        assert!(!source.has_pending_overview(Plane::Image));
    }

    #[test]
    fn jpeg_mask_overview_is_independent_and_a_crop_bypasses_it() {
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 80)
            .encode(&[128; 4], 2, 2, jpeg_encoder::ColorType::Luma)
            .unwrap();
        for height in [2, 3] {
            let dict = format!("/Width 2 /Height {height} /BPC 8 /SMask 4 0 R");
            let doc = pdf(&[
                (&dict, &[100; 6]),
                ("/Width 2 /Height 2 /BPC 8 /Filter /DCTDecode", &jpeg),
            ]);
            let mut source = image(&doc)
                .asset(None)
                .open_for_regions(None, |_| true)
                .unwrap();
            let separate = height == 3;
            assert_eq!(source.is_region_indexed(Plane::Image), !separate);
            assert_eq!(source.has_pending_overview(Plane::Image), !separate);
            assert_eq!(source.is_region_indexed(Plane::Mask), separate);
            assert_eq!(source.has_pending_overview(Plane::Mask), separate);
            let (plane, window) = if separate {
                (Plane::Mask, [0, 0, 1, 1])
            } else {
                (Plane::Image, [0, 0, 2, 2])
            };
            source
                .request(&ImageRequest {
                    plane,
                    grid: (2, 2),
                    window,
                    cancel: None,
                })
                .unwrap();
            assert_eq!(source.is_region_indexed(Plane::Image), !separate);
            assert_eq!(source.is_region_indexed(Plane::Mask), separate);
            assert!(!source.has_pending_overview(Plane::Image));
            assert!(!source.has_pending_overview(Plane::Mask));
        }
    }

    #[test]
    fn folded_forward_decode_reports_cancellation_with_a_clear_request_token() {
        use std::sync::atomic::Ordering;
        let doc = pdf(&[
            (
                "/Width 24 /Height 16 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode /SMask 4 0 R",
                include_bytes!("../../../tests/fixtures/baseline-24x16.jpg"),
            ),
            (
                "/Width 24 /Height 16 /BPC 8 /Filter /ASCIIHexDecode",
                &b"80".repeat(24 * 16),
            ),
        ]);
        let asset = image(&doc).asset(None);
        let req = ImageRequest {
            plane: Plane::Image,
            grid: (24, 16),
            window: [0, 0, 24, 16],
            cancel: None,
        };
        let expected = asset.open(None).unwrap().request(&req).unwrap().data;
        let mut source = asset.open_for_regions(None, |_| true).unwrap();
        let mask = source.bands.as_mut().unwrap().mask.as_deref_mut().unwrap();
        let producer_token = Arc::new(AtomicBool::new(false));
        // Separate flags reproduce the values observed on either side of a concurrent reset.
        mask.reader = Bands::producer(
            asset.0.samples.mask.as_deref().unwrap(),
            &producer_token,
            None,
            &|_| true,
        )
        .unwrap()
        .0;
        producer_token.store(true, Ordering::Relaxed);
        let result = source.request(&req);
        producer_token.store(false, Ordering::Relaxed);
        assert_eq!(result.err(), Some(RequestError::Cancelled));
        assert_eq!(source.request(&req).unwrap().data, expected);
    }

    #[test]
    fn plain_mask_has_no_jpeg_index_or_overview() {
        let doc = pdf(&[
            (
                "/Width 24 /Height 16 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode /SMask 4 0 R",
                include_bytes!("../../../tests/fixtures/baseline-24x16.jpg"),
            ),
            ("/Width 1 /Height 1 /BPC 8", &[255]),
        ]);
        let source = image(&doc)
            .asset(None)
            .open_for_regions(None, |_| true)
            .unwrap();
        assert!(source.layout().mask.is_some());
        assert!(source.is_region_indexed(Plane::Image));
        assert!(source.has_pending_overview(Plane::Image));
        assert!(!source.is_region_indexed(Plane::Mask));
        assert!(!source.has_pending_overview(Plane::Mask));
    }

    #[test]
    fn jpeg_bands_cover_the_drawing_and_release_the_decoder() {
        let progressive =
            include_bytes!("../../../../hayro-syntax/tests/fixtures/progressive-65x67.jpg")
                .as_slice();
        let sequential =
            include_bytes!("../../../../hayro-syntax/tests/fixtures/sequential-65x65.jpg")
                .as_slice();
        for (data, h) in [
            (progressive, 67_u32),
            (&progressive[..progressive.len() - 2], 67),
            (sequential, 65),
        ] {
            let dict = format!("/Width 65 /Height {h} /CS /DeviceRGB /BPC 8 /Filter /DCTDecode");
            let doc = pdf(&[(&dict, data)]);
            let asset = image(&doc).asset(None);
            for denominator in [1, 2, 4, 8] {
                let grid = (65_u32.div_ceil(denominator), h.div_ceil(denominator));
                let mut source = asset.open(Some(grid)).unwrap();
                let layout = source.layout().image;
                assert_eq!((layout.width, layout.height), grid);
                let pitch = f64::from(denominator);
                assert_eq!(layout.to_image, (pitch, pitch));
                for (bins, declared) in [(grid.0, 65), (grid.1, h)] {
                    assert!((bins - 1) * denominator < declared);
                    assert!(declared <= bins * denominator);
                }
                let result = source
                    .request(&ImageRequest {
                        plane: Plane::Image,
                        grid,
                        window: [0, 0, grid.0, grid.1],
                        cancel: None,
                    })
                    .unwrap();
                assert_eq!(result.rows_decoded, grid.1);
                assert_eq!(result.data.len(), (grid.0 * grid.1 * 3) as usize);
                assert!(
                    source
                        .bands
                        .unwrap()
                        .reader
                        .with_dependent(|_, r| matches!(r, Producer::Finished))
                );
            }
        }
    }

    #[test]
    fn cmyk_color_conversion_uses_the_coded_grid() {
        let doc = pdf(&[(
            "/Width 65 /Height 67 /CS /DeviceCMYK /BPC 8 /Filter /DCTDecode",
            include_bytes!("../../../tests/fixtures/progressive-cmyk.jpg"),
        )]);
        let source = image(&doc).asset(None).open(Some((9, 9))).unwrap();
        assert!(source.is_streamed());
        assert_eq!(
            (source.layout.image.width, source.layout.image.height),
            (65, 67)
        );
    }

    #[test]
    fn truncated_trailing_app_preserves_the_final_baseline_row() {
        let jpeg = include_bytes!("../../../tests/fixtures/baseline-24x16.jpg");
        let mut truncated = jpeg[..jpeg.len() - 2].to_vec();
        truncated.extend_from_slice(&[0xff, 0xe1, 0, 20, 1, 2]);
        let last_row = |data: &[u8]| {
            let doc = pdf(&[(
                "/Width 24 /Height 16 /CS /DeviceRGB /BPC 8 /Filter /DCTDecode",
                data,
            )]);
            let mut source = image(&doc).asset(None).open(None).unwrap();
            assert!(source.is_streamed());
            source
                .request(&ImageRequest {
                    plane: Plane::Image,
                    grid: (24, 16),
                    window: [0, 15, 24, 16],
                    cancel: None,
                })
                .unwrap()
                .data
        };
        assert_eq!(last_row(&truncated), last_row(jpeg));
    }

    #[test]
    fn packed_color_checks_space_with_the_jpeg_mask_live() {
        let doc = pdf(&[
            (
                "/Width 4096 /Height 2048 /BPC 1 /Filter /CCITTFaxDecode /DecodeParms << /Columns 4096 >> /SMask 4 0 R",
                &[0x35, 0x14],
            ),
            (
                "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode",
                include_bytes!("../../../tests/fixtures/progressive-gray.jpg"),
            ),
        ]);
        let asset = image(&doc).asset(None);
        assert!(matches!(
            asset.open_with_budget(None, |n| n <= 4096 * 2048 / 8),
            Err(RequestError::Budget)
        ));
    }

    #[test]
    fn separate_mask_retry_accounts_for_reopening_color() {
        let doc = pdf(&[
            (
                "/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode /SMask 4 0 R",
                include_bytes!("../../../tests/fixtures/progressive-gray.jpg"),
            ),
            ("/Width 1 /Height 1 /BPC 8", &[255]),
        ]);
        let mut source = image(&doc).asset(None).open(None).unwrap();
        let token = source.cancel_token().unwrap();
        token.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            source.request(&ImageRequest {
                plane: Plane::Image,
                grid: (512, 512),
                window: [0, 0, 1, 1],
                cancel: None
            }),
            Err(RequestError::Cancelled)
        ));
        token.store(false, std::sync::atomic::Ordering::Relaxed);
        let mask = ImageRequest {
            plane: Plane::Mask,
            grid: (1, 1),
            window: [0, 0, 1, 1],
            cancel: None,
        };
        let scratch = source.request_scratch(mask.plane, mask.grid).unwrap()(mask.window);
        assert_eq!(source.request(&mask).unwrap().data, [255]);
        assert!(scratch >= source.checkpoint_bytes());
    }

    #[test]
    fn retry_and_rewind_reuse_only_approved_prefix_capacity() {
        let jpeg = include_bytes!("../../../tests/fixtures/progressive-gray.jpg");
        let mut hex = Vec::new();
        for b in jpeg {
            write!(&mut hex, "{b:02x}").unwrap();
        }
        hex.resize(6 << 20, b'0');
        let doc = pdf(&[(
            "/Width 512 /Height 512 /BPC 8 /Filter [/ASCIIHexDecode /DCTDecode]",
            &hex,
        )]);
        let asset = image(&doc).asset(None);
        let limit = (3 << 20) + (768 << 10);
        let denied_growth = std::cell::Cell::new(false);
        let mut source = asset
            .open_with_budget(None, |n| {
                if n > limit {
                    denied_growth.set(true);
                }
                n <= limit
            })
            .unwrap();
        assert!(denied_growth.get());
        assert!(source.band_budget <= limit);
        assert!(source.bands.as_ref().unwrap().producer_budget <= limit);
        let scratch = |s: &ImageSource, y| {
            s.request_scratch(Plane::Image, (512, 512)).unwrap()([0, y, 512, y + 1])
        };
        let forward = scratch(&source, 0);
        let recreate = source.bands.as_ref().unwrap().producer_budget;
        assert!(forward < recreate);
        let token = source.cancel_token().unwrap();
        let row = |y| ImageRequest {
            plane: Plane::Image,
            grid: (512, 512),
            window: [0, y, 512, y + 1],
            cancel: None,
        };
        token.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            source.request(&row(0)),
            Err(RequestError::Cancelled)
        ));
        assert!(source.bands.is_none());
        assert!(matches!(
            source.request(&row(0)),
            Err(RequestError::Cancelled)
        ));
        assert!(scratch(&source, 0) >= recreate);
        token.store(false, std::sync::atomic::Ordering::Relaxed);
        let first = source.request(&row(0)).unwrap().data;
        source.request(&row(511)).unwrap();
        assert!(scratch(&source, 0) >= recreate);
        assert!(scratch(&source, 511) < recreate);
        assert_eq!(source.request(&row(0)).unwrap().data, first);
        assert!(source.bands.as_ref().unwrap().producer_budget <= limit);
    }

    #[test]
    fn source_sample_operations_keep_full_jpeg_resolution() {
        let data = include_bytes!("../../../tests/fixtures/progressive-gray.jpg");
        for operands in ["/Mask [0 0]", "/CS [/Indexed /DeviceRGB 1 <ffffff000000>]"] {
            let dict = format!("/Width 512 /Height 512 /BPC 8 /Filter /DCTDecode {operands}");
            let doc = pdf(&[(&dict, data)]);
            let asset = image(&doc).asset(None);
            let source = asset.open(Some((64, 64))).unwrap();
            assert!(source.is_streamed());
            assert_eq!(
                (source.layout.image.width, source.layout.image.height),
                (512, 512)
            );
        }
    }

    #[test]
    fn window_preserves_decoder_errors() {
        let mut encoded = vec![b'0'; 3 * BAND_BYTES];
        encoded.push(b'G');
        let doc = pdf(&[("/BPC 8 /Width 2048 /Height 192 /Filter /AHx", &encoded)]);
        let asset = image(&doc).asset(None);
        let mut source = asset.open(None).unwrap();
        let scratch = |source: &ImageSource| {
            source.request_scratch(Plane::Image, (2048, 192)).unwrap()([0, 0, 2048, 192])
        };
        let before = scratch(&source);
        let result = source.request(&ImageRequest {
            plane: Plane::Image,
            grid: (2048, 192),
            window: [0, 0, 2048, 192],
            cancel: None,
        });
        assert!(matches!(result, Err(RequestError::Failed)));
        assert_eq!(scratch(&source), before);
    }

    #[test]
    fn forward_and_backward_reads_retain_at_most_one_band() {
        let width = 2048;
        let height = 192;
        let mut encoded = Vec::new();
        for row in 0..height {
            for _ in 0..width / 128 {
                encoded.extend_from_slice(&[129, row as u8]);
            }
        }
        encoded.push(128);
        let doc = pdf(&[("/BPC 8 /Width 2048 /Height 192 /Filter /RL", &encoded)]);
        let asset = image(&doc).asset(None);
        let mut source = asset.open(None).unwrap();
        for (first, end, decoded) in [
            (0, 43, 43),
            (43, 104, 61),
            (128, 192, 88),
            (160, 192, 0),
            (100, 149, 149),
            (0, 64, 64),
        ] {
            let result = source
                .request(&ImageRequest {
                    plane: Plane::Image,
                    grid: (width, height),
                    window: [0, first, width, end],
                    cancel: None,
                })
                .unwrap();
            assert_eq!(result.data.len(), ((end - first) * width) as usize);
            for (row, data) in result.data.chunks_exact(width as usize).enumerate() {
                assert!(data.iter().all(|&v| v == first as u8 + row as u8));
            }
            assert_eq!(result.rows_decoded, decoded);
            assert!(source.bands.as_ref().unwrap().window.data.capacity() <= BAND_BYTES);
        }
    }
}
