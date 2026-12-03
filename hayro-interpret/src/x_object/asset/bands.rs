use super::*;
use crate::x_object::decode::{convert_band, premultiply, unblend_matte};
use hayro_syntax::Filter;
use hayro_syntax::object::stream::{DecodedReader, ImageData as Metadata, JpegRegions, JpegRows};
use std::sync::atomic::AtomicBool;

const BAND_BYTES: usize = 128 * 1024;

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
    Indexed(Box<JpegRegions<'a>>),
    Filter(Box<DecodedReader<'a>>),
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
    index_budget: Option<usize>,
    try_index: bool,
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
            index_budget: None,
            try_index: false,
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

    pub(super) fn enable_regions(&mut self) -> Result<(), RequestError> {
        if let Some(mask) = &mut self.mask {
            mask.enable_regions()?;
        }
        self.index_budget = self.reader.with_dependent_mut(|_, r| match r {
            Producer::Jpeg(jpeg) => jpeg.index_scratch(),
            _ => Ok(None),
        })?;
        self.try_index = self.index_budget.is_some();
        Ok(())
    }

    pub(super) fn fits_overview(&self, fits: &dyn Fn(usize) -> bool) -> bool {
        const MAX_OVERVIEW_BYTES: usize = 32 << 20;
        let mut frames = 0_usize;
        let mut indexes = 0_usize;
        for plane in std::iter::once(self).chain(self.mask.as_deref()) {
            if let Some(build) = plane.index_budget {
                frames = frames.saturating_add(
                    plane
                        .stride
                        .saturating_mul(plane.layout.image.height as usize),
                );
                indexes = indexes.saturating_add(build);
            }
        }
        frames != 0
            && frames <= MAX_OVERVIEW_BYTES
            && fits(
                self.open_bytes()
                    .saturating_add(frames)
                    .saturating_add(indexes),
            )
    }

    fn open_bytes(&self) -> usize {
        self.retained_bytes()
            .saturating_add(self.band_buffers())
            .saturating_add(self.mask.as_ref().map_or(0, |m| m.band_buffers()))
    }

    fn band_buffers(&self) -> usize {
        if self.decoder_scratch == 0 {
            return 0;
        }
        self.decoder_scratch.saturating_add(
            self.stride
                .saturating_mul(self.band_rows().min(self.layout.image.height as usize)),
        )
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
        let producer_bytes = self.reader.with_dependent(|_, r| match r {
            Producer::Packed(bytes) => bytes.capacity(),
            Producer::Jpeg(jpeg) => jpeg.retained_bytes(),
            Producer::Indexed(jpeg) => jpeg.retained_bytes(),
            Producer::Filter(f) => size_of_val(&**f) + f.retained_bytes(),
            _ => 0,
        });
        self.window
            .data
            .capacity()
            .saturating_add(size_of::<Self>())
            .saturating_add(self.scratch.capacity())
            .saturating_add(producer_bytes)
            .saturating_add(self.mask.as_ref().map_or(0, |m| m.retained_bytes()))
    }

    pub(super) fn retarget(
        &mut self,
        obj: &Samples<OwnedStream>,
        hint: Option<(u32, u32)>,
    ) -> bool {
        if !self.reducible {
            return false;
        }
        let Some(pitch) = self.reader.with_dependent_mut(|_, r| match r {
            Producer::Indexed(reader) => Some(reader.set_target(hint)),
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

    pub(super) fn release_overview(&mut self) {
        if self.indexed() {
            self.window.data = Vec::new();
        }
        if let Some(mask) = &mut self.mask {
            mask.release_overview();
        }
    }

    fn prepare_index(
        &mut self,
        obj: &Samples<OwnedStream>,
        full: bool,
        poll: &dyn Fn() -> bool,
    ) -> Result<(), RequestError> {
        if !std::mem::take(&mut self.try_index) {
            return Ok(());
        }
        if self.token.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(RequestError::Cancelled);
        }
        let fallback = self
            .reader
            .with_dependent_mut(|_, r| -> Result<bool, RequestError> {
                let Producer::Jpeg(jpeg) = std::mem::replace(r, Producer::Finished) else {
                    unreachable!()
                };
                let mut overview = if full {
                    vec![
                        0;
                        self.stride
                            .checked_mul(self.layout.image.height as usize)
                            .ok_or(RequestError::Budget)?
                    ]
                } else {
                    Vec::new()
                };
                let Some(index) = jpeg
                    .into_regions(full.then_some(overview.as_mut_slice()), poll)
                    .map_err(RequestError::from)?
                else {
                    return Ok(true);
                };
                *r = Producer::Indexed(Box::new(index));
                self.window.data = overview;
                Ok(false)
            })?;
        if fallback {
            self.reader = Self::producer(obj, &self.token, self.target, &|n| {
                n <= self.producer_budget
            })?
            .0;
        }
        Ok(())
    }

    fn advance(
        &mut self,
        first: u32,
        end: u32,
        obj: &Samples<OwnedStream>,
    ) -> Result<(bool, u32, u64), RequestError> {
        use std::sync::atomic::Ordering;
        if self.token.load(Ordering::Relaxed) {
            return Err(RequestError::Cancelled);
        }

        if self.indexed() {
            return Ok((true, 0, 0));
        }
        let end_bytes = u64::from(end).saturating_mul(self.stride as u64);
        let start = u64::from(first) * self.stride as u64;
        if start < self.window.base {
            self.reader
                .with_dependent_mut(|_, producer| *producer = Producer::Finished);
            self.reader = Self::producer(obj, &self.token, self.target, &|n| {
                n <= self.producer_budget
            })?
            .0;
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
            let result = self.reader.with_dependent_mut(|_, r| match r {
                Producer::Jpeg(jpeg) => {
                    self.scratch
                        .reserve_exact(read_size.saturating_sub(self.scratch.len()));
                    self.scratch.resize(read_size, 0);
                    jpeg.read(&mut self.scratch).map(|n| n * self.stride)
                }
                Producer::Filter(filter) => {
                    self.scratch.resize(read_size.min(BAND_BYTES), 0);
                    let before = filter.inflated_bytes();
                    let result = filter.read(&mut self.scratch).ok();
                    inflated = filter.inflated_bytes() - before;
                    result
                }
                _ => unreachable!(),
            });
            let Some(n) = result else {
                if self.token.load(Ordering::Relaxed) {
                    return Err(RequestError::Cancelled);
                }

                return Err(RequestError::Failed);
            };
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
        poll: &dyn Fn() -> bool,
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
                if let Producer::Indexed(index) = r {
                    if self.window.data.is_empty() {
                        return index
                            .read(columns.clone(), first..end, &mut native, poll)
                            .map_err(RequestError::from);
                    }
                    for (dy, dst) in native.chunks_exact_mut(row_len).enumerate() {
                        let at = (first as usize + dy) * self.stride + skip;
                        dst.copy_from_slice(&self.window.data[at..at + row_len]);
                    }
                    if end == self.layout.image.height {
                        self.window.data = Vec::new();
                    }
                    return Ok(());
                }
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
        full: bool,
        poll: &dyn Fn() -> bool,
    ) -> Result<Band, RequestError> {
        let (first, end) = (rows.start, rows.end);
        let combined = self.mask.is_some() && self.layout.mask.is_none();
        let (ready, mut rows, mut bytes) = if plane == Plane::Image {
            self.prepare_index(obj, full, poll)?;
            self.advance(first, end, obj)?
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
            mask.prepare_index(obj.mask.as_deref().ok_or(RequestError::Failed)?, full, poll)?;
            let (done, m, n) =
                mask.advance(first, end, obj.mask.as_deref().ok_or(RequestError::Failed)?)?;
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
            band.data = Some(self.read_samples(plane, &cropped, first, end, obj, poll)?);
            if plane == Plane::Image && self.indexed() {
                band.rows += end - first;
            }
            if (plane == Plane::Mask || combined) && self.mask.as_ref().is_some_and(|m| m.indexed())
            {
                band.rows += end - first;
            }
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
        poll: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, RequestError> {
        if self.mask.is_none() || plane == Plane::Image && self.layout.mask.is_some() {
            return self.samples(columns, first, end, obj, poll);
        }
        let mask_obj = obj.mask.as_deref().ok_or(RequestError::Failed)?;
        let mask = self.mask.as_mut().unwrap();
        if plane == Plane::Mask {
            return mask.samples(columns, first, end, mask_obj, poll);
        }
        let mut alpha = mask.samples(columns, first, end, mask_obj, poll)?;
        let mut color = self.samples(columns, first, end, obj, poll)?;
        if self.keyed {
            // Matte rows without stored colour have zero coverage even with an opaque mask.
            let bytes = self.stored_bytes();
            let rows = (bytes / self.stride as u64)
                .saturating_sub(u64::from(first))
                .min(u64::from(end - first));
            alpha[(rows as usize * columns.len())..].fill(0);
        }
        let channels = self.sample_format.channels();
        let mut data = Vec::with_capacity(color.len() + alpha.len());
        if let Some(matte) = self.matte {
            unblend_matte(&mut color, channels, &alpha, matte);
        }
        premultiply(&mut data, &color, channels, &alpha);
        Ok(data)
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

    pub(super) fn scratch_layout(
        &self,
        plane: Plane,
        fresh: bool,
        overview: bool,
    ) -> [Option<NativeLayout>; 2] {
        let native = |b: &Self| {
            let finished = b
                .reader
                .with_dependent(|_, r| matches!(r, Producer::Finished));
            let rewind_before = if fresh {
                0
            } else {
                b.window.base.div_ceil(b.stride as u64)
            };
            let build_index = fresh || b.try_index;
            let index = if build_index {
                b.index_budget
            } else {
                b.indexed().then_some(0)
            };
            NativeLayout {
                index,
                overview_pending: overview
                    && index.is_some()
                    && (build_index || !b.window.data.is_empty()),
                plane: (b.layout.image.width, b.layout.image.height),
                bits: b.pixel_bits,
                channels: b.pixel_bits / usize::from(b.bits) + usize::from(b.keyed),
                converted: b.sample_format.channels(),
                buffers: if index == Some(0) {
                    0
                } else {
                    b.band_buffers()
                },
                finished: finished && !fresh,
                rewind_before,
                producer_budget: b.producer_budget,
                rows: b.band_rows(),
            }
        };
        self.for_plane(plane).map(|band| band.map(native))
    }

    pub(super) fn request_rows(&self, plane: Plane, columns: usize) -> usize {
        let rows = |b: &Self| {
            if b.indexed() {
                band_rows(columns * (b.pixel_bits / 8))
            } else {
                b.band_rows()
            }
        };
        match (&self.mask, plane) {
            (Some(mask), Plane::Mask) => rows(mask),
            (Some(mask), Plane::Image) if self.layout.mask.is_none() => rows(self).min(rows(mask)),
            _ => rows(self),
        }
    }

    fn band_rows(&self) -> usize {
        band_rows(self.stride)
    }
}

fn band_rows(stride: usize) -> usize {
    (BAND_BYTES / stride).clamp(1, 64)
}

#[derive(Clone, Copy)]
pub(super) struct NativeLayout {
    pub(super) index: Option<usize>,
    pub(super) overview_pending: bool,
    plane: (u32, u32),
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

    pub(super) fn bytes(self, mapped: [u32; 4]) -> usize {
        let align = 8 >> self.bits.trailing_zeros().min(3);
        let columns = mapped[2] as usize - (mapped[0] as usize / align * align);
        let row = columns.saturating_mul(self.bits).div_ceil(8);
        let rows = if self.index.is_some() {
            band_rows(row)
        } else {
            self.rows
        };
        let rows = rows.min((mapped[3] - mapped[1]) as usize);
        let indexed = self.index.map_or(0, |build| {
            // Two MCU stripes, their horizontal halo and the converter's packed rows.
            let stripes = (columns + 32).saturating_mul(4 * (2 * 16 + 1) * size_of::<i16>());
            let overview = if self.overview_pending
                && build != 0
                && mapped == [0, 0, self.plane.0, self.plane.1]
            {
                row.saturating_mul(self.plane.1 as usize)
            } else {
                0
            };
            stripes.saturating_add(build).saturating_add(overview)
        });
        indexed.saturating_add(rows.saturating_mul(
            row.saturating_add(columns.saturating_mul(self.channels + self.converted)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x_object::asset::short_rows::{image, pdf};
    use std::io::Write;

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
        let scratch =
            |s: &ImageSource| s.request_scratch(Plane::Image, (1, 1)).unwrap()([0, 0, 1, 1]);
        let consumed_scratch = scratch(&source);
        assert!(source.retarget_jpeg(Some((3, 2))));
        assert!(source.is_region_indexed(Plane::Image));
        assert!(!source.has_pending_overview(Plane::Image));

        let mut buffered = asset.open_for_regions(None, |_| true).unwrap();
        buffered
            .bands
            .as_mut()
            .unwrap()
            .read_band(
                Plane::Image,
                &(0..24),
                0..1,
                &asset.0.samples,
                true,
                &|| false,
            )
            .unwrap();
        assert!(buffered.is_region_indexed(Plane::Image));
        assert!(buffered.has_pending_overview(Plane::Image));
        assert_eq!(scratch(&buffered), consumed_scratch);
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
