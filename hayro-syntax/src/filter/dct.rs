use crate::object::Dict;
use crate::object::dict::keys::COLOR_TRANSFORM;
use crate::object::stream::{
    DecodeFailure, FilterResult, ImageColorSpace, ImageData, ImageDecodeParams,
};
use alloc::borrow::Cow;
use alloc::vec::Vec;
use core::num::NonZeroU32;
use core::ops::Range;
use zune_jpeg::zune_core::bytestream::{ZCursor, ZSeekFrom};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::colorspace::ColorSpace::CMYK;
use zune_jpeg::zune_core::options::{DecoderOptions, JpegScale};

use crate::sync::CancelArc;
use core::sync::atomic::{AtomicBool, Ordering};
use zune_jpeg::{JpegDecoder, ScanlineReadStatus, ScanlineStatus};

pub(crate) mod restart;

pub(crate) fn verify(
    data: &[u8],
    options: &Dict<'_>,
    params: &ImageDecodeParams,
    fits: &dyn Fn(usize) -> bool,
    rows: &mut dyn FnMut(&[u8]),
) -> Result<usize, DecodeFailure> {
    let (frame, intervals) = restart::verified_frame(data, options, params, fits)?;
    let held = match &frame {
        Cow::Borrowed(_) => 0,
        Cow::Owned(v) => v.capacity(),
    };
    read_complete(
        &frame,
        options,
        params,
        None,
        &|n| fits(n.saturating_add(held)),
        rows,
    )?;
    Ok(intervals)
}

fn read_complete(
    data: &[u8],
    options: &Dict<'_>,
    params: &ImageDecodeParams,
    target: Option<(u32, u32)>,
    fits: &dyn Fn(usize) -> bool,
    rows: &mut dyn FnMut(&[u8]),
) -> Result<(), DecodeFailure> {
    let mut reader = JpegRows::header(
        Cow::Borrowed(data),
        options,
        params,
        true,
        None,
        target,
        fits,
    )?
    .start(fits)?;
    let stride = reader.stride();
    let mut row = Vec::new();
    super::reserve_with_budget(&mut row, stride, |n| {
        fits(n.saturating_add(reader.retained_bytes()))
    })?;
    row.resize(stride, 0);
    let mut height = 0;
    while reader.try_read(&mut row)? != 0 {
        rows(&row);
        height += 1;
    }
    if height != reader.metadata().height {
        return Err(DecodeFailure::ImageDecode);
    }
    Ok(())
}

/// A forward reader of native JPEG samples after the PDF color transform.
pub struct JpegRows<'a> {
    decoder: JpegDecoder<ZCursor<Cow<'a, [u8]>>>,
    colorspace: ColorSpace,
    stride: usize,
    workspace: usize,
    incomplete_single_scan: bool,
    finished: bool,
    strict: bool,
    extent: Option<usize>,
    owned_input_bytes: usize,
}

pub(crate) fn decode(
    data: &[u8],
    params: &Dict<'_>,
    image_params: &ImageDecodeParams,
    strict: bool,
) -> Result<FilterResult<'static>, DecodeFailure> {
    let invalid = DecodeFailure::ImageDecode;
    let open = || {
        JpegRows::header(
            Cow::Borrowed(data),
            params,
            image_params,
            strict,
            None,
            None,
            &|_| true,
        )
    };
    let mut rows = open()?;
    let frame_bytes = rows
        .stride
        .checked_mul(rows.decoder.dimensions().ok_or(invalid)?.1)
        .ok_or(invalid)?;
    if strict || data.len() >= frame_bytes.div_ceil(16) {
        return rows.decode_whole().ok_or(invalid);
    }
    let mut output = alloc::vec![0; rows.stride.checked_mul(16).ok_or(invalid)?];
    let mut hint = Some(frame_bytes);
    let mut samples = Vec::new();
    loop {
        match rows.read(&mut output) {
            Some(0) => break,
            Some(n) => {
                samples.extend_from_slice(&output[..n * rows.stride]);
                super::reserve_observed(&mut samples, &mut hint);
            }
            None if samples.len() < frame_bytes.div_ceil(16) => {
                return (!samples.is_empty())
                    .then(|| rows.result(samples))
                    .ok_or(invalid);
            }
            None => {
                drop(samples);
                drop(rows);
                return open()?.decode_whole().ok_or(invalid);
            }
        }
    }
    Ok(rows.result(samples))
}

impl<'a> JpegRows<'a> {
    /// Opens the JPEG data with its PDF decode parameters and optional cancellation token.
    pub fn new(
        data: Cow<'a, [u8]>,
        params: &Dict<'_>,
        image_params: &ImageDecodeParams,
        cancel: Option<CancelArc<AtomicBool>>,
    ) -> Option<Self> {
        Self::with_budget(data, params, image_params, false, cancel, &|_| true).ok()
    }

    pub(crate) fn with_budget(
        data: Cow<'a, [u8]>,
        params: &Dict<'_>,
        image_params: &ImageDecodeParams,
        strict: bool,
        cancel: Option<CancelArc<AtomicBool>>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Self, DecodeFailure> {
        let target = image_params
            .target_dimension
            .filter(|_| !image_params.has_color_key && !image_params.is_indexed);
        Self::header(data, params, image_params, strict, cancel, target, fits)?.start(fits)
    }

    pub(crate) fn header(
        mut data: Cow<'a, [u8]>,
        params: &Dict<'_>,
        image_params: &ImageDecodeParams,
        strict: bool,
        cancel: Option<CancelArc<AtomicBool>>,
        target: Option<(u32, u32)>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Self, DecodeFailure> {
        let invalid = DecodeFailure::ImageDecode;
        if image_params.width > u16::MAX as u32 || image_params.height > u16::MAX as u32 {
            return Err(invalid);
        }
        let sof = find_marker(&data, false).ok_or(invalid)?;
        let dims = data.get(sof + 5..sof + 9).ok_or(invalid)?;
        let height = u16::from_be_bytes([dims[0], dims[1]]);
        let width = u16::from_be_bytes([dims[2], dims[3]]);
        let coded = (u32::from(width), u32::from(height));
        let declared = (image_params.width, image_params.height);
        if strict && coded != declared {
            return Err(DecodeFailure::JpegDimensions { declared, coded });
        }
        let repair =
            u32::from(width) * u32::from(height) > image_params.width * image_params.height;
        let owned_input_bytes = match &data {
            Cow::Owned(bytes) => bytes.capacity(),
            Cow::Borrowed(bytes) if repair => bytes.len(),
            _ => 0,
        };
        if !fits(owned_input_bytes.saturating_add(size_of::<Self>())) {
            return Err(DecodeFailure::Budget);
        }
        if repair {
            let bytes = data.to_mut();
            bytes[sof + 5..sof + 7].copy_from_slice(&(image_params.height as u16).to_be_bytes());
            bytes[sof + 7..sof + 9].copy_from_slice(&(image_params.width as u16).to_be_bytes());
        }
        let extent = strict.then(|| pdf_jpeg_bytes(&data).len());
        // Suspension preserves short rows in truncated single-scan images.
        let incomplete_single_scan = !strict
            && !data.ends_with(&[0xff, 0xd9])
            && matches!(data[sof + 1], 0xc0 | 0xc1)
            && find_marker(&data[sof..], true).and_then(|i| data.get(sof + i + 4))
                == data.get(sof + 9);
        let components = *data.get(sof + 9).ok_or(invalid)?;
        let defaults = DecoderOptions::default();
        let options = if strict {
            defaults.set_strict_mode(true)
        } else {
            defaults
        }
        .set_max_width(u16::MAX as usize)
        .set_max_height(u16::MAX as usize);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
        if let Some(cancel) = cancel {
            decoder.set_cancel(move || cancel.load(Ordering::Relaxed));
        }
        decoder.decode_headers().map_err(decode_failure)?;

        let header_bytes = size_of::<Self>().saturating_add(decoder.metadata_bytes());
        if !fits(header_bytes.saturating_add(owned_input_bytes)) {
            return Err(DecodeFailure::Budget);
        }

        let color_transform = params.get::<u8>(COLOR_TRANSFORM);
        let input_color_space = decoder.input_colorspace().unwrap();

        let mut out_colorspace = if let Some(num_components) = image_params.num_components
            && !matches!(num_components, 1 | 3 | 4)
        {
            ColorSpace::MultiBand(NonZeroU32::new(num_components as u32).ok_or(invalid)?)
        } else {
            match input_color_space {
                ColorSpace::YCbCr => {
                    if color_transform.is_none_or(|c| c == 1) {
                        ColorSpace::RGB
                    } else {
                        ColorSpace::YCbCr
                    }
                }
                ColorSpace::RGB | ColorSpace::RGBA => ColorSpace::RGB,
                ColorSpace::Luma | ColorSpace::LumaA => ColorSpace::Luma,
                // TODO: Find test case with color transform on cmyk
                CMYK => CMYK,
                ColorSpace::YCCK => ColorSpace::YCCK,
                _ => ColorSpace::RGB,
            }
        };

        // In case image had APP14 marker, we might have to override the colorspace.
        if input_color_space == CMYK && components == 3 {
            out_colorspace = ColorSpace::RGB;
        }

        let (width, height) = decoder.dimensions().ok_or(invalid)?;
        let scale = scale_for((width, height), target);
        decoder.set_options(
            options
                .jpeg_set_scale(scale)
                .jpeg_set_out_colorspace(out_colorspace),
        );
        let stride = decoder
            .output_dimensions()
            .ok_or(invalid)?
            .0
            .checked_mul(out_colorspace.num_components())
            .filter(|n| *n != 0)
            .ok_or(invalid)?;
        Ok(Self {
            decoder,
            colorspace: out_colorspace,
            stride,
            workspace: header_bytes,
            incomplete_single_scan,
            finished: false,
            strict,
            extent,
            owned_input_bytes,
        })
    }

    fn pdf_extent(&mut self) -> Result<usize, DecodeFailure> {
        if let Some(extent) = self.extent {
            return Ok(extent);
        }
        let reader = self.decoder.inner_reader();
        let invalid = |_| DecodeFailure::ImageDecode;
        let position = reader.position().map_err(invalid)?;
        reader.set_position(0).map_err(invalid)?;
        let extent = reader
            .consume_buffered(|data| pdf_jpeg_bytes(data).len())
            .map_err(invalid)?
            .ok_or(DecodeFailure::ImageDecode)?;
        reader.seek(ZSeekFrom::Start(position)).map_err(invalid)?;
        self.extent = Some(extent);
        Ok(extent)
    }

    fn start(mut self, fits: &dyn Fn(usize) -> bool) -> Result<Self, DecodeFailure> {
        let mut session = self.session();
        let status = session.start().map_err(decode_failure)?;
        if status != ScanlineStatus::Ready {
            return Err(DecodeFailure::ImageDecode);
        }
        let workspace = session.workspace_bytes().ok_or(DecodeFailure::Budget)?;
        drop(session);
        self.workspace = workspace
            .checked_add(self.decoder.metadata_bytes())
            .ok_or(DecodeFailure::Budget)?;
        if !fits(self.workspace.saturating_add(self.owned_input_bytes)) {
            return Err(DecodeFailure::Budget);
        }
        Ok(self)
    }

    /// Build a validated index, optionally decoding the full current scale in the same pass.
    pub fn into_regions(
        mut self,
        overview: Option<&mut [u8]>,
        poll: &dyn Fn() -> bool,
    ) -> Result<Option<JpegRegions<'a>>, DecodeFailure> {
        let scale = self
            .decoder
            .options()
            .jpeg_get_scale()
            .unwrap_or(JpegScale::Full);
        let extent = self.pdf_extent()?;
        let colorspace = self.colorspace;
        let indexed = match overview {
            Some(out) => {
                let size = self
                    .decoder
                    .scaled_output_buffer_size(scale)
                    .ok_or(DecodeFailure::ImageDecode)?;
                let result = self
                    .decoder
                    .into_indexed_with_scaled_output_with_poll(scale, out, poll)
                    .map_err(decode_failure)?;
                if result.is_some() {
                    transform(colorspace, &mut out[..size]);
                }
                result
            }
            None => self
                .decoder
                .into_indexed_with_poll(poll)
                .map_err(decode_failure)?,
        };
        let Some(decoder) = indexed else {
            return Ok(None);
        };
        if decoder.eoi_offset() != extent {
            return Err(DecodeFailure::ImageDecode);
        }
        let retained = self
            .owned_input_bytes
            .saturating_add(decoder.metadata_bytes());
        Ok(Some(JpegRegions {
            decoder,
            retained,
            scale,
        }))
    }

    /// Opens a baseline JPEG index that validates entropy as its regions are visited.
    pub fn into_lazy_regions(mut self) -> Result<Option<LazyJpegRegions<'a>>, DecodeFailure> {
        let extent = self.pdf_extent()?;
        let scale = self
            .decoder
            .options()
            .jpeg_get_scale()
            .unwrap_or(JpegScale::Full);
        self.decoder.set_skip_indexed_trailer_metadata(true);
        let Some(decoder) = self.decoder.into_lazy_indexed().map_err(decode_failure)? else {
            return Ok(None);
        };
        let reader = LazyJpegRegions {
            decoder,
            extent,
            scale,
            owned: self.owned_input_bytes,
            failed: false,
        };
        reader.check_extent()?;
        Ok(Some(reader))
    }

    /// Upper bound for the entropy index while it is being built.
    pub fn index_scratch(&mut self) -> Result<Option<usize>, DecodeFailure> {
        if !self.decoder.can_index().map_err(decode_failure)? {
            return Ok(None);
        }
        let extent = self.pdf_extent()?;
        let (w, h) = self.coded_dimensions();
        let columns = (w as usize).div_ceil(8);
        let rows = (h as usize).div_ceil(8);
        // A restart needs a marker and entropy, and can occur at most once per MCU.
        let restarts = (extent / 3 + 1)
            .min(columns * rows)
            .next_power_of_two()
            .max(4);
        let sparse = sparse_index_bytes(columns, rows);
        Ok(Some(sparse.max(restarts.saturating_mul(
            if extent > u32::MAX as usize {
                size_of::<usize>()
            } else {
                4
            },
        ))))
    }

    /// Bytes reserved for the decoder workspace and owned compressed input.
    pub fn retained_bytes(&self) -> usize {
        self.owned_input_bytes.saturating_add(self.workspace)
    }

    /// Coded pixels per reduced-IDCT output sample on each axis.
    pub fn sample_pitch(&self) -> u32 {
        self.decoder
            .options()
            .jpeg_get_scale()
            .map_or(1, |s| s.denominator() as u32)
    }

    /// Frame dimensions after PDF dictionary repair and before scaling.
    pub fn coded_dimensions(&self) -> (u32, u32) {
        let (width, height) = self.decoder.dimensions().unwrap();
        (width as u32, height as u32)
    }

    /// Bytes of owned compressed input retained by this decoder.
    pub fn owned_input_bytes(&self) -> usize {
        self.owned_input_bytes
    }

    fn session(&mut self) -> zune_jpeg::ScanlineDecodeSession<'_, ZCursor<Cow<'a, [u8]>>> {
        if self.incomplete_single_scan {
            self.decoder.scanline_output()
        } else {
            self.decoder.scanline_output_complete()
        }
    }

    fn decode_whole(mut self) -> Option<FilterResult<'static>> {
        let mut data = self.decoder.decode().ok()?;
        if self.strict && self.extent != self.decoder.eoi_offset() {
            return None;
        }
        transform(self.colorspace, &mut data);
        Some(self.result(data))
    }

    /// Returns the number of sample bytes per row.
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// Reads complete rows, returning their count, zero at EOF, or None on failure.
    pub fn read(&mut self, output: &mut [u8]) -> Option<usize> {
        self.try_read(output).ok()
    }

    fn try_read(&mut self, output: &mut [u8]) -> Result<usize, DecodeFailure> {
        if output.len() < self.stride {
            return Err(DecodeFailure::ImageDecode);
        }
        if self.finished {
            return Ok(0);
        }
        let stride = self.stride;
        let mut session = self.session();
        let status = session
            .read_scanlines(output, stride)
            .map_err(decode_failure)?;
        let finished = status == ScanlineReadStatus::Complete;
        if finished && session.finish().map_err(decode_failure)? != ScanlineStatus::Complete {
            return Err(DecodeFailure::ImageDecode);
        }
        drop(session);
        if finished && self.strict && self.extent != self.decoder.eoi_offset() {
            return Err(DecodeFailure::ImageDecode);
        }
        self.finished = finished;
        match status {
            ScanlineReadStatus::RowsProcessed { rows } if rows > 0 => {
                transform(self.colorspace, &mut output[..rows * self.stride]);
                Ok(rows)
            }
            ScanlineReadStatus::Complete if finished => Ok(0),
            _ => Err(DecodeFailure::ImageDecode),
        }
    }

    /// The dimensions and sample format produced by the decoder.
    pub fn metadata(&self) -> ImageData {
        let (width, height) = self.decoder.output_dimensions().unwrap();

        ImageData {
            alpha: None,
            component_depths: Vec::new(),
            color_space: match self.colorspace {
                ColorSpace::RGB | ColorSpace::YCbCr => Some(ImageColorSpace::Rgb),
                ColorSpace::Luma => Some(ImageColorSpace::Gray),
                ColorSpace::YCCK | CMYK => Some(ImageColorSpace::Cmyk),
                ColorSpace::MultiBand(_) => None,
                _ => None,
            },
            bits_per_component: 8,
            width: width as u32,
            height: height as u32,
        }
    }

    fn result(&self, decoded: Vec<u8>) -> FilterResult<'static> {
        FilterResult {
            data: Cow::Owned(decoded),
            image_data: Some(self.metadata()),
        }
    }
}

/// Random access to the samples of a strictly validated baseline JPEG.
pub struct JpegRegions<'a> {
    decoder: zune_jpeg::IndexedJpeg<ZCursor<Cow<'a, [u8]>>>,
    retained: usize,
    scale: JpegScale,
}

impl JpegRegions<'_> {
    /// Storage allowance for the decoder, owned source and actual index allocation.
    pub fn retained_bytes(&self) -> usize {
        // The decoder keeps a boxed first-scan header and component descriptors alongside its inline tables.
        self.retained
            .saturating_add(2 * size_of::<Self>())
            .saturating_add(self.decoder.index_bytes())
    }

    /// Select the coarsest supported output covering the hint and return its sample pitch.
    pub fn set_target(&mut self, target: Option<(u32, u32)>) -> u32 {
        self.scale =
            scale_for(self.decoder.dimensions(JpegScale::Full), target).unwrap_or(JpegScale::Full);
        self.scale.denominator() as u32
    }

    /// Read a rectangle in scaled sample coordinates after the PDF color transform.
    pub fn read(
        &mut self,
        columns: Range<u32>,
        rows: Range<u32>,
        out: &mut [u8],
        poll: &dyn Fn() -> bool,
    ) -> Result<(), DecodeFailure> {
        let len = columns
            .len()
            .checked_mul(rows.len())
            .and_then(|n| n.checked_mul(self.decoder.output_colorspace().num_components()))
            .ok_or(DecodeFailure::ImageDecode)?;
        self.decoder
            .decode_region_into_with_poll(
                self.scale,
                columns.start as usize..columns.end as usize,
                rows.start as usize..rows.end as usize,
                out,
                poll,
            )
            .map_err(decode_failure)?;
        transform(self.decoder.output_colorspace(), &mut out[..len]);
        Ok(())
    }
}

/// Random access to a baseline JPEG with on-demand entropy validation.
pub struct LazyJpegRegions<'a> {
    decoder: zune_jpeg::LazyIndexedJpeg<ZCursor<Cow<'a, [u8]>>>,
    extent: usize,
    failed: bool,
    owned: usize,
    scale: JpegScale,
}

impl LazyJpegRegions<'_> {
    fn check_extent(&self) -> Result<(), DecodeFailure> {
        if self.failed
            || self
                .decoder
                .eoi_offset()
                .is_some_and(|end| end != self.extent)
        {
            return Err(DecodeFailure::ImageDecode);
        }
        Ok(())
    }

    /// Bytes retained by the decoder, its checkpoints and owned input.
    pub fn retained_bytes(&self) -> usize {
        self.owned
            .saturating_add(2 * size_of::<Self>())
            .saturating_add(self.decoder.metadata_bytes())
            .saturating_add(self.decoder.checkpoint_bytes())
    }

    /// Selects the coarsest supported grid covering the target and returns its pitch.
    pub fn set_target(&mut self, target: Option<(u32, u32)>) -> u32 {
        self.scale =
            scale_for(self.decoder.dimensions(JpegScale::Full), target).unwrap_or(JpegScale::Full);
        self.scale.denominator() as u32
    }

    /// Upper bound for additional sparse checkpoint storage on future reads.
    pub fn pending_checkpoint_bytes(&self) -> usize {
        if self.decoder.eoi_offset().is_some() {
            return 0;
        }
        let (columns, rows) = self.decoder.mcu_dimensions();
        sparse_index_bytes(columns, rows).saturating_sub(self.decoder.checkpoint_bytes())
    }

    /// Earliest window ends (exclusive thresholds) that can reach the trailer, and its workspace.
    pub fn pending_trailer(&self) -> Option<([usize; 2], usize)> {
        if self.decoder.eoi_offset().is_some() {
            return None;
        }
        let (cols, rows) = self.decoder.mcu_dimensions();
        let (dx, dy) = self.mcu_size();
        // Upsampling can reach the final MCU from its immediate neighbor.
        Some((
            [cols.saturating_sub(2) * dx, rows.saturating_sub(2) * dy],
            TABLE_WORKSPACE,
        ))
    }

    /// Dimensions of one MCU on the current output grid.
    pub fn mcu_size(&self) -> (usize, usize) {
        self.decoder.mcu_size(self.scale)
    }

    /// Visits packed sample stripes in a pixel window and returns the entropy MCU count.
    pub fn read_stripes<E: From<DecodeFailure>>(
        &mut self,
        columns: Range<u32>,
        rows: Range<u32>,
        poll: &dyn Fn() -> bool,
        mut emit: impl FnMut(u32, Vec<u8>) -> Result<(), E>,
    ) -> Result<usize, E> {
        self.check_extent()?;
        let (w, h) = self.decoder.dimensions(self.scale);
        let (dx, dy) = self.mcu_size();
        let x = columns.start as usize..columns.end as usize;
        let y = rows.start as usize..rows.end as usize;
        if x.is_empty() || y.is_empty() || x.end > w || y.end > h {
            return Err(DecodeFailure::ImageDecode.into());
        }
        let mx = x.start / dx..x.end.div_ceil(dx);
        let my = y.start / dy..y.end.div_ceil(dy);
        let colorspace = self.decoder.output_colorspace();
        let c = colorspace.num_components();
        let stride = ((mx.end * dx).min(w) - mx.start * dx) * c;
        let skip = (x.start % dx) * c;
        let width = x.len() * c;
        let mut failure = None;
        let visited = self.decoder.decode_mcu_region_stripes_with_poll(
            self.scale,
            mx,
            my,
            poll,
            |first, stripe| {
                if poll() {
                    return Err(zune_jpeg::errors::DecodeErrors::Cancelled);
                }
                let start = first.max(y.start);
                let end = (first + stripe.len() / stride).min(y.end);
                if start < end {
                    let mut native = Vec::with_capacity((end - start) * width);
                    for row in stripe[(start - first) * stride..(end - first) * stride]
                        .chunks_exact(stride)
                    {
                        native.extend_from_slice(&row[skip..skip + width]);
                    }
                    transform(colorspace, &mut native);
                    if let Err(e) = emit(start as u32, native) {
                        failure = Some(e);
                        return Err(zune_jpeg::errors::DecodeErrors::FormatStatic(
                            "Stripe consumer failed",
                        ));
                    }
                }
                Ok(())
            },
        );
        if let Some(e) = failure {
            return Err(e);
        }
        let visited = visited.map_err(decode_failure).inspect_err(|error| {
            self.failed = !matches!(error, DecodeFailure::Cancelled);
        })?;
        self.check_extent()?;
        Ok(visited)
    }
}

// A marker buffer may double on growth, and a redefined Huffman table saves the first SOS tables.
const TABLE_WORKSPACE: usize = 2 * u16::MAX as usize + size_of::<JpegRows<'static>>();

fn sparse_index_bytes(columns: usize, rows: usize) -> usize {
    (rows * columns.div_ceil(32) * 128).min(2 << 20)
}

fn decode_failure(error: zune_jpeg::errors::DecodeErrors) -> DecodeFailure {
    use zune_jpeg::errors::DecodeErrors;
    match error {
        DecodeErrors::ZeroPadding(bits) => DecodeFailure::JpegZeroPadding(bits),
        DecodeErrors::Cancelled => DecodeFailure::Cancelled,
        DecodeErrors::FormatStatic("Scanline workspace size overflow") => DecodeFailure::Budget,
        _ => DecodeFailure::ImageDecode,
    }
}

fn transform(out_colorspace: ColorSpace, decoded: &mut [u8]) {
    if out_colorspace == ColorSpace::YCCK {
        // See <https://github.com/mozilla/pdf.js/blob/69595a29192b7704733404a42a2ebb537601117b/src/core/jpg.js#L1331>
        for c in decoded.chunks_mut(4) {
            let y = c[0] as f32;
            let cb = c[1] as f32;
            let cr = c[2] as f32;
            c[0] = (434.456 - y - 1.402 * cr) as u8;
            c[1] = (119.541 - y + 0.344 * cb + 0.714 * cr) as u8;
            c[2] = (481.816 - y - 1.772 * cb) as u8;
        }
    }
}

fn find_marker(data: &[u8], sos: bool) -> Option<usize> {
    let mut i = 0_usize;

    while i.checked_add(1).is_some_and(|next| next < data.len()) {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }

        let marker = data[i + 1];

        match marker {
            0xda if sos => return Some(i),
            // SOF0–SOF15, excluding DHT, JPG and DAC.
            0xC0..=0xCF if !sos && marker != 0xC4 && marker != 0xC8 && marker != 0xCC => {
                return Some(i);
            }
            0xFF => {
                i += 1;

                continue;
            }
            0xD8 | 0xD9 | 0x01 | 0x00 => {
                i += 2;

                continue;
            }
            _ => {
                let len_start = i.checked_add(2)?;
                let len_end = i.checked_add(3)?;
                let seg_len =
                    u16::from_be_bytes([*data.get(len_start)?, *data.get(len_end)?]) as usize;

                i = i.checked_add(2)?.checked_add(seg_len)?;
            }
        }
    }

    None
}

pub(crate) fn pdf_jpeg_bytes(data: &[u8]) -> &[u8] {
    let end = data
        .iter()
        .rposition(|b| !crate::trivia::is_white_space_character(*b))
        .map_or(0, |i| i + 1);
    &data[..end]
}

fn scale_for((width, height): (usize, usize), target: Option<(u32, u32)>) -> Option<JpegScale> {
    target.and_then(|(w, h)| {
        [JpegScale::Eighth, JpegScale::Quarter, JpegScale::Half]
            .into_iter()
            .find(|scale| {
                width.div_ceil(scale.denominator()) >= w as usize
                    && height.div_ceil(scale.denominator()) >= h as usize
            })
    })
}
