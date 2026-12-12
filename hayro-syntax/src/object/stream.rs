//! Streams.

pub use crate::crypto::reader::DecryptedReader;
use crate::crypto::{DecryptionTarget, Decryptor};
use crate::evidence::{Admission, ReadIssue};
pub use crate::filter::Filter;
#[cfg(feature = "images")]
pub use crate::filter::dct::{JpegRows, LazyJpegRegions, ProgressiveJpegRegions};
pub use crate::filter::forward::DecodedReader;
use crate::filter::forward::FlateMode;
use crate::object::Name;
use crate::object::dict::InlineImageDict;
use crate::object::dict::keys::{DECODE_PARMS, DP, F, FILTER, IDENTITY, LENGTH, NAME, TYPE, XREF};
use crate::object::{Array, ObjectIdentifier};
use crate::object::{Dict, Written};
use crate::object::{Object, ObjectLike, ObjectRefLike};
use crate::reader::Reader;
use crate::reader::{
    Ends, Readable, ReaderContext, ReaderExt, Skippable, Unknown, skip_white_spaces_and_comments_in,
};
use crate::sync::{Arc, CancelArc};
use crate::trivia::is_white_space_character;
use crate::util::find_needle;
use crate::xref::XRef;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt::{Debug, Display, Formatter};
use core::sync::atomic::AtomicBool;
use smallvec::SmallVec;

/// Filters and parameters in their source order.
#[derive(Clone, Debug)]
pub struct FilterEntries<'a> {
    /// The key the filters are read from: /Filter, or /F, its abbreviation.
    pub key: &'static [u8],
    entries: SmallVec<[FilterEntry<'a>; 2]>,
}

/// The filters of a dictionary (filter rule 1).
#[derive(Clone, Debug)]
enum Filters<'a> {
    None,
    /// A filter given by name: the entry as written, and the filter it names.
    One(Written<'a>, Option<Filter>),
    /// An array of filters, reached through a reference or not.
    Many(Array<'a>),
}

/// The parameters of a dictionary's filters (filter rule 3).
#[derive(Clone, Debug)]
enum Params<'a> {
    None,
    /// The written and resolved parameters of a filter given by name.
    One(Written<'a>, Option<Object<'a>>),
    /// An array of parameters, whether it is reached through a reference.
    Many(Array<'a>, bool),
}

/// `written`, a reference resolved in `ctx`, where it is a `T`.
fn resolved<'a, T: ObjectLike<'a>>(written: &Written<'a>, ctx: &ReaderContext<'a>) -> Option<T> {
    let object = match written {
        Written::Ref(reference) => return ctx.xref().get_with((*reference).into(), ctx),
        Written::Name(name) => Object::Name(name.clone()),
        Written::Dict(dict) => Object::Dict(dict.clone()),
        Written::Array(array) => Object::Array(array.clone()),
        _ => return None,
    };
    object.cast()
}

/// An entry of a stream's filters ([`FilterEntries`]).
#[derive(Clone, Debug)]
pub struct FilterEntry<'a> {
    /// The filter the entry names; `None` where it names none, which decoding
    /// passes over in its place: an entry that is no name, a reference to no
    /// object, or a name of no filter.
    pub filter: Option<Filter>,
    /// The entry as written.
    pub written: Written<'a>,
    /// The entry of the parameters in the same place, as written; `None` where
    /// they have none there.
    pub params_written: Option<Written<'a>>,
    /// Whether the parameters are reached through a reference: their entry, or
    /// the array of parameters it is in.
    pub params_by_reference: bool,
    params: Dict<'a>,
}

impl<'a> FilterEntry<'a> {
    /// The resolved parameter dictionary.
    pub fn params(&self) -> Dict<'a> {
        self.params.clone()
    }
}

impl<'a> FilterEntries<'a> {
    /// The filters of a stream with dictionary `dict`, read by the rules of
    /// [`FilterEntries`].
    pub fn of(dict: &Dict<'a>) -> Self {
        let ctx = dict.ctx();
        // Each key is read once, its value resolved once.
        let read = |key: &[u8]| {
            let written = dict.get_written(key)?;
            let object = resolved::<Object<'a>>(&written, ctx);
            Some((written, object))
        };
        let report = |kind| {
            if let Some(evidence) = ctx.evidence() {
                evidence.record(ctx.lookup_id(), kind);
            }
        };
        let present = |(item, resolved): &(Written<'a>, Option<Object<'a>>)| {
            !matches!(item, Written::Null) && !matches!(resolved, Some(Object::Null(_)))
        };
        let one = |written, name| Filters::One(written, Filter::from_name(name));
        let inline = dict.is_inline_image();
        let abbreviated = |key| if inline { read(key) } else { None };
        let (key, filters) = match abbreviated(F) {
            Some((written, Some(Object::Name(name)))) => (F, one(written, name)),
            f => match (f, read(FILTER)) {
                (_, Some((written, Some(Object::Name(name))))) => (FILTER, one(written, name)),
                (Some((_, Some(Object::Array(array)))), _) => (F, Filters::Many(array)),
                (_, Some((_, Some(Object::Array(array))))) => (FILTER, Filters::Many(array)),
                (f, filter) => {
                    if f.as_ref().is_some_and(present) || filter.as_ref().is_some_and(present) {
                        report(ReadIssue::UnknownFilter(0));
                    }
                    (FILTER, Filters::None)
                }
            },
        };
        let params = abbreviated(DP)
            .filter(present)
            .or_else(|| read(DECODE_PARMS));
        let params = match (&filters, params) {
            (Filters::One(..), Some((written, resolved))) => {
                if matches!(resolved, Some(Object::Array(_))) {
                    report(ReadIssue::UnpairedParameters);
                }
                Params::One(written, resolved)
            }
            (Filters::Many(_), Some((written, Some(Object::Array(array))))) => {
                Params::Many(array, matches!(written, Written::Ref(_)))
            }
            (_, Some(value)) if present(&value) => {
                report(ReadIssue::UnpairedParameters);
                Params::None
            }
            _ => Params::None,
        };
        let mut entries = SmallVec::new();
        let mut add =
            |filter: Option<Filter>,
             written,
             param: Option<(Written<'a>, Option<Object<'a>>, bool)>| {
                let index = entries.len();
                if filter.is_none() {
                    report(ReadIssue::UnknownFilter(index));
                }
                let mut params = Dict::empty();
                let mut params_by_reference = false;
                let params_written = param.map(|(item, resolved, referenced)| {
                    params_by_reference = referenced || matches!(item, Written::Ref(_));
                    if !matches!(item, Written::Null) {
                        match resolved {
                            Some(Object::Dict(dict)) => params = dict,
                            Some(Object::Null(_)) => (),
                            _ => report(ReadIssue::InvalidParameters(index)),
                        }
                    }
                    item
                });
                entries.push(FilterEntry {
                    filter,
                    written,
                    params_written,
                    params_by_reference,
                    params,
                });
            };
        match filters {
            Filters::One(written, filter) => {
                let param = match &params {
                    Params::One(item, resolved) => Some((item.clone(), resolved.clone(), false)),
                    _ => None,
                };
                add(filter, written, param);
            }
            Filters::Many(array) => {
                let mut params = match &params {
                    Params::Many(array, referenced) => {
                        Some((array.written(), array.ctx(), *referenced))
                    }
                    _ => None,
                };
                let mut unpaired = false;
                for written in array.written() {
                    let filter =
                        resolved::<Name<'a>>(&written, array.ctx()).and_then(Filter::from_name);
                    let param = params.as_mut().and_then(|(items, ctx, referenced)| {
                        let Some(item) = items.next() else {
                            unpaired = true;
                            return None;
                        };
                        let value = resolved::<Object<'a>>(&item, ctx);
                        Some((item, value, *referenced))
                    });
                    add(filter, written, param);
                }
                if unpaired || params.is_some_and(|(mut items, _, _)| items.next().is_some()) {
                    report(ReadIssue::UnpairedParameters);
                }
            }
            Filters::None => (),
        }
        Self { key, entries }
    }

    /// The entries in source order.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = FilterEntry<'a>> + '_ {
        self.entries.iter().cloned()
    }

    /// The entries that name a filter.
    pub fn applied(&self) -> impl Iterator<Item = (Filter, FilterEntry<'a>)> + '_ {
        self.entries()
            .filter_map(|entry| Some((entry.filter?, entry)))
    }
}

pub(super) struct CapturedFilters<'a> {
    external: bool,
    xref_stream: bool,
    #[cfg(feature = "images")]
    expand_fax: bool,
    filters: SmallVec<[Filter; 2]>,
    params: Box<[Dict<'a>]>,
}

struct FiltersAndParams<'a> {
    fax_height: u32,
    filters: SmallVec<[Filter; 2]>,
    params: SmallVec<[Dict<'a>; 2]>,
}

/// A stream of arbitrary data.
#[derive(Clone)]
pub struct Stream<'a> {
    dict: Dict<'a>,
    data: &'a [u8],
}

impl PartialEq for Stream<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.dict == other.dict && self.data == other.data
    }
}

/// The compressed input shared by whole-image preflight and decoding.
#[cfg(feature = "images")]
pub struct PreparedImage<'a> {
    strict: bool,
    params: ImageDecodeParams,
    filter: Filter,
    options: Dict<'a>,
    data: Cow<'a, [u8]>,
}

#[cfg(feature = "images")]
impl PreparedImage<'_> {
    /// Storage held by the compressed input after prefix decoding.
    pub fn input_bytes(&self) -> usize {
        owned_bytes(&self.data)
    }

    /// Dimensions, channels and estimated working bytes, including owned compressed input.
    pub fn working_set(
        &self,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<(u32, u32, usize, usize), DecodeFailure> {
        let input = self.input_bytes();
        let (width, height, channels, working) = if self.filter == Filter::JpxDecode {
            let image = crate::filter::jpx::header(&self.data, &self.params, self.strict)
                .ok_or(DecodeFailure::ImageDecode)?;
            let channels =
                usize::from(image.color_space().num_channels()) + usize::from(image.has_alpha());
            let planes = (image.width() as usize)
                .saturating_mul(image.height() as usize)
                .saturating_mul(channels)
                .saturating_mul(2 * size_of::<f32>());
            (image.width(), image.height(), channels, planes)
        } else {
            let jpeg = JpegRows::header(
                Cow::Borrowed(&self.data),
                &self.options,
                &self.params,
                self.strict,
                None,
                None,
                &|n| fits(input.saturating_add(n)),
            )?;
            let meta = jpeg.metadata();
            let channels = jpeg.stride() / meta.width as usize;
            let coeffs = (meta.width as usize)
                .next_multiple_of(8)
                .saturating_mul((meta.height as usize).next_multiple_of(8))
                .saturating_mul(channels)
                .saturating_mul(size_of::<i16>());
            (
                meta.width,
                meta.height,
                channels,
                coeffs.saturating_add(jpeg.retained_bytes()),
            )
        };
        Ok((width, height, channels, input.saturating_add(working)))
    }

    /// Decodes the prepared compressed bytes with the stream's codec parameters.
    pub fn decode(&self) -> Result<FilterResult<'static>, DecodeFailure> {
        self.filter
            .apply(&self.data, &self.options, &self.params, false, self.strict)
    }
}

/// Additional parameters for decoding images.
#[derive(Clone, PartialEq, Default)]
pub struct ImageDecodeParams {
    /// Keep the source sample precision for color-key masking.
    pub has_color_key: bool,
    /// Whether the color space of the image is an indexed color space.
    pub is_indexed: bool,
    /// The bits per component of the image, if that information is available.
    pub bpc: Option<u8>,
    /// The components per channel of the image, if that information is available.
    pub num_components: Option<u8>,
    /// A hint for the desired image dimensions.
    pub target_dimension: Option<(u32, u32)>,
    /// The width of the image as indicated by the image dictionary.
    pub width: u32,
    /// The height of the image as indicated by the image dictionary.
    pub height: u32,
}

#[cfg(feature = "images")]
#[expect(
    clippy::ptr_arg,
    reason = "The owned allocation determines the charge."
)]
fn owned_bytes(data: &Cow<'_, [u8]>) -> usize {
    match data {
        Cow::Owned(v) => v.capacity(),
        Cow::Borrowed(_) => 0,
    }
}

impl ImageDecodeParams {
    fn sample_bytes(&self) -> Option<usize> {
        (self.width as usize)
            .checked_mul(usize::from(self.num_components?))?
            .checked_mul(usize::from(self.bpc?))?
            .div_ceil(8)
            .checked_mul(self.height as usize)
    }
}

enum DecodeTarget<'a> {
    Data,
    PageContent,
    Image(&'a ImageDecodeParams, bool),
}

impl<'a> Stream<'a> {
    /// Reads this object independently of the reference chain that reached it.
    pub fn as_root(&self) -> Self {
        Self {
            dict: self.dict.rooted(true),
            data: self.data,
        }
    }

    pub(crate) fn stored_content(&self) -> Option<(&'a [u8], &'a [u8])> {
        let dict = self.dict();
        if !matches!(dict.ctx().xref().decryptor(), Decryptor::None) || dict.decoding().is_some() {
            return None;
        }
        for key in dict.keys() {
            let allowed = match key.as_ref() {
                LENGTH => matches!(dict.get_written(&key)?, Written::Number(_)),
                FILTER => {
                    matches!(dict.get_written(&key)?, Written::Name(n) if n.as_ref() == b"FlateDecode")
                }
                DECODE_PARMS => matches!(dict.get_written(&key)?, Written::Dict(params)
                    if params.keys().all(|p| matches!(params.get_written(p), Some(Written::Number(_))))),
                _ => false,
            };
            if !allowed {
                return None;
            }
        }
        Some((dict.data(), self.data))
    }

    pub(crate) fn new(data: &'a [u8], dict: Dict<'a>) -> Self {
        Self { dict, data }
    }

    pub(crate) fn read_with_extent(
        r: &mut Reader<'a>,
        ctx: &ReaderContext<'a>,
    ) -> Option<(Self, usize)> {
        let dict = r.read_with_context::<Dict<'_>>(ctx)?;
        Self::read_after_dict(r, dict, &Unknown, &mut NextEndstream::default())
    }

    pub(crate) fn read_after_dict(
        r: &mut Reader<'a>,
        dict: Dict<'a>,
        ends: &impl Ends,
        next: &mut NextEndstream,
    ) -> Option<(Self, usize)> {
        forward_stream_opener(r, ends)?;
        let start = r.offset();
        let declared = dict.get_single::<i64>(LENGTH);
        let length = declared
            .filter(|&n| n >= 0)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
        let data = length
            .and_then(|length| {
                let data = r.read_bytes(length)?;
                next.skip_white_spaces(r);
                r.forward_tag(b"endstream")?;
                Some(data)
            })
            .or_else(|| {
                r.jump(start);
                let payload = next.read(r)?;
                if let Some(evidence) = dict.ctx().evidence() {
                    evidence.record(
                        dict.ctx().lookup_id(),
                        ReadIssue::StreamLength {
                            declared,
                            recovered: r.offset() - b"endstream".len() - start,
                            payload: payload.len(),
                        },
                    );
                }
                Some(payload)
            })?;
        // A recovered terminator can precede the declared end of the payload.
        let payload_end = start.saturating_add(length.unwrap_or(0));
        let end = r
            .offset()
            .max(payload_end.saturating_add(b"endstream".len()));
        Some((Self::new(data, dict), end))
    }

    fn filters_and_params(&self, keep: impl Fn(Filter) -> bool) -> FiltersAndParams<'a> {
        let (filters, params) = if let Some(d) = self.dict.decoding() {
            d.filters
                .iter()
                .copied()
                .zip(d.params.iter())
                .filter(|(f, _)| keep(*f))
                .map(|(f, p)| (f, p.clone()))
                .unzip()
        } else {
            self.filter_entries()
                .applied()
                .filter(|(f, _)| keep(*f))
                .map(|(f, e)| (f, e.params()))
                .unzip()
        };
        FiltersAndParams {
            filters,
            params,
            fax_height: 0,
        }
    }

    fn data_filters(&self) -> FiltersAndParams<'a> {
        self.filters_and_params(|filter| filter != Filter::Crypt)
    }

    /// Filters paired with their original parameters.
    pub fn filter_entries(&self) -> FilterEntries<'a> {
        FilterEntries::of(&self.dict)
    }

    /// Dimensions, channels and working bytes for a terminal whole-image codec.
    #[cfg(feature = "images")]
    pub fn image_working_set(
        &self,
        params: &ImageDecodeParams,
    ) -> Option<(u32, u32, usize, usize)> {
        let input = self.prepare_image(params, &|_| true).ok()??;
        input.working_set(&|_| true).ok()
    }

    /// Prepares a terminal JPEG or JPEG 2000 input for inspection and decoding within the supplied budget.
    #[cfg(feature = "images")]
    pub fn prepare_image(
        &self,
        params: &ImageDecodeParams,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Option<PreparedImage<'a>>, DecodeFailure> {
        if self.has_external_file() {
            return Err(DecodeFailure::StreamDecode);
        }
        let mut prefix = self.data_filters();
        let Some(filter @ (Filter::DctDecode | Filter::JpxDecode)) = prefix.filters.pop() else {
            return Ok(None);
        };
        if prefix
            .filters
            .iter()
            .any(|f| f.is_image() && *f != Filter::CcittFaxDecode)
        {
            return Ok(None);
        }
        prefix.fax_height = params.height;
        let options = prefix.params.pop().ok_or(DecodeFailure::ImageDecode)?;
        let data = self.image_input(&prefix, None, fits)?;
        Ok(Some(PreparedImage {
            strict: self.dict.xref().evidence().is_some(),
            params: params.clone(),
            filter,
            options,
            data,
        }))
    }

    /// Packed output bytes for a terminal CCITT filter.
    #[cfg(feature = "images")]
    pub fn fax_bytes(&self, height: u32) -> Option<usize> {
        let filters = self.data_filters();
        if filters.filters.last() != Some(&Filter::CcittFaxDecode) {
            return None;
        }
        let columns = filters
            .params
            .last()?
            .get::<u32>(crate::object::dict::keys::COLUMNS)
            .unwrap_or(1728);
        Some(
            (columns as usize)
                .div_ceil(8)
                .saturating_mul(height as usize),
        )
    }

    /// Decodes a terminal CCITT filter to packed rows.
    #[cfg(feature = "images")]
    pub fn fax_image(
        &self,
        params: &ImageDecodeParams,
        cancel: Option<CancelArc<AtomicBool>>,
    ) -> Option<FilterResult<'static>> {
        self.fax_image_with_budget(params, cancel, &|_| true).ok()
    }

    /// Decodes packed fax rows within the supplied input and output budget.
    #[cfg(feature = "images")]
    pub fn fax_image_with_budget(
        &self,
        params: &ImageDecodeParams,
        cancel: Option<CancelArc<AtomicBool>>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<FilterResult<'static>, DecodeFailure> {
        let mut prefix = self.data_filters();
        if prefix.filters.pop() != Some(Filter::CcittFaxDecode) {
            return Err(DecodeFailure::ImageDecode);
        }
        let fax = crate::filter::ccitt::Fax::new(
            &prefix.params.pop().ok_or(DecodeFailure::ImageDecode)?,
            params.height,
            self.dict.xref().evidence().is_some(),
            cancel.clone(),
        );
        let data = self.image_input(&prefix, cancel, fits)?;
        let held = owned_bytes(&data);
        fax.decode_with_budget(
            &data,
            crate::filter::ccitt::FaxRows::Packed,
            Some(&|n| fits(held.saturating_add(n))),
        )
    }

    #[cfg(feature = "images")]
    fn image_input(
        &self,
        prefix: &FiltersAndParams<'_>,
        cancel: Option<CancelArc<AtomicBool>>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        if prefix.filters.is_empty() {
            self.raw_data_with_budget(fits)
        } else {
            self.collect_filters_with_budget(
                prefix,
                self.dict.xref().evidence().is_some(),
                cancel,
                None,
                fits,
            )
        }
    }

    /// Verifies full-resolution JPEG rows and records any proven out-of-frame restart intervals.
    /// Rows are provisional until this call succeeds. The returned admission covers this codec
    /// check. Consult the document's evidence for structural and filter recoveries as well.
    #[cfg(feature = "images")]
    pub fn verify_jpeg_rows(
        &self,
        params: &ImageDecodeParams,
        fits: &dyn Fn(usize) -> bool,
        rows: &mut dyn FnMut(&[u8]),
    ) -> Result<Admission, DecodeFailure> {
        let result = (|| {
            let input = self
                .prepare_image(params, fits)?
                .ok_or(DecodeFailure::ImageDecode)?;
            if input.filter != Filter::DctDecode {
                return Err(DecodeFailure::ImageDecode);
            }
            crate::filter::dct::verify(
                &input.data,
                &input.options,
                params,
                &|n| fits(n.saturating_add(input.input_bytes())),
                rows,
            )
        })();
        self.record_image_result(
            result.map(|count| (count != 0).then_some(ReadIssue::VerifiedJpegTail(count))),
        )
    }

    /// Returns the JPEG frame after checking any extra whole restart intervals.
    #[cfg(feature = "images")]
    pub fn jpeg_frame<'b>(
        &self,
        bytes: &'b [u8],
        options: &Dict<'_>,
        params: &ImageDecodeParams,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Cow<'b, [u8]>, DecodeFailure> {
        let result = crate::filter::dct::restart::verified_frame(bytes, options, params, fits);
        self.record_image_result(
            result
                .as_ref()
                .map(|(_, n)| (*n > 0).then_some(ReadIssue::VerifiedJpegTail(*n)))
                .map_err(|e| *e),
        )?;
        result.map(|(frame, _)| frame)
    }

    /// Opens the byte filters preceding the image samples or terminal image codec.
    pub fn image_sample_reader(&self) -> Result<DecodedReader<'a>, DecodeFailure> {
        let mut filters = self.data_filters();
        if filters.filters.last() == Some(&Filter::DctDecode) {
            filters.filters.pop();
            filters.params.pop();
        }
        let mut reader = DecodedReader::new(self.decrypted_reader()?, None, true);
        reader.check_framing(
            self.dict
                .ctx()
                .evidence()
                .cloned()
                .map(|e| (e, self.dict.ctx().lookup_id())),
        );
        for (f, params) in filters.filters.iter().zip(filters.params.iter()) {
            reader
                .add(*f, params, None, 0)
                .ok_or(DecodeFailure::StreamDecode)?;
        }
        Ok(reader)
    }

    /// Verifies the decoded sample extent, predictor rows and Flate trailer.
    pub fn verify_flate_samples(
        &self,
        required: usize,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Admission, DecodeFailure> {
        let result = (|| {
            if self.data_filters().filters.as_slice() != [Filter::FlateDecode] {
                return Err(DecodeFailure::StreamDecode);
            }
            let mut reader = self.image_sample_reader()?;
            if !fits(reader.working_bytes()) {
                return Err(DecodeFailure::Budget);
            }
            if reader.skip(required)? != required {
                return Err(DecodeFailure::StreamDecode);
            }
            reader.finish_exact()?;
            Ok(reader.damaged_trailer().then_some(ReadIssue::FlateTrailer))
        })();
        self.record_image_result(result)
    }

    fn record_image_result(
        &self,
        result: Result<Option<ReadIssue>, DecodeFailure>,
    ) -> Result<Admission, DecodeFailure> {
        if let Some(evidence) = self.dict.xref().evidence() {
            let kind = match result {
                Ok(issue) => issue,
                Err(error) => error.sample_issue(),
            };
            if let Some(kind) = kind {
                evidence.record(self.dict.ctx().lookup_id(), kind);
            }
        }
        result.map(|issue| match issue {
            Some(ReadIssue::VerifiedJpegTail(_)) => Admission::HarmlesslyRecovered,
            Some(_) => Admission::ConsentRequired,
            None => Admission::Intact,
        })
    }

    fn observe_sample_failure(&self, error: &DecodeFailure) {
        if let Some(evidence) = self.dict.xref().evidence()
            && let Some(kind) = error.sample_issue()
        {
            evidence.record(self.dict.ctx().lookup_id(), kind);
        }
    }

    /// Opens a terminal DCT filter that can emit native scanlines.
    #[cfg(feature = "images")]
    pub fn jpeg_rows(
        &self,
        params: &ImageDecodeParams,
        cancel: Option<CancelArc<AtomicBool>>,
    ) -> Option<JpegRows<'a>> {
        self.jpeg_rows_with_budget(params, cancel, &|_| true).ok()
    }

    /// Opens native JPEG rows at a resolution covering the target within the supplied budget.
    #[cfg(feature = "images")]
    pub fn jpeg_rows_with_budget(
        &self,
        params: &ImageDecodeParams,
        cancel: Option<CancelArc<AtomicBool>>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<JpegRows<'a>, DecodeFailure> {
        let mut prefix = self.data_filters();
        if prefix.filters.pop() != Some(Filter::DctDecode) {
            return Err(DecodeFailure::ImageDecode);
        }
        let jpeg_params = prefix.params.pop().ok_or(DecodeFailure::ImageDecode)?;
        let data = self.image_input(&prefix, cancel.clone(), fits)?;
        JpegRows::with_budget(
            data,
            &jpeg_params,
            params,
            self.dict.xref().evidence().is_some(),
            cancel,
            fits,
        )
    }

    /// Opens a forward reader of the stream's data filters.
    pub fn decoded_reader(
        &self,
        cancel: Option<CancelArc<AtomicBool>>,
    ) -> Result<DecodedReader<'a>, DecodeFailure> {
        self.forward(
            &self.data_filters(),
            cancel,
            self.dict.xref().evidence().is_some(),
        )
    }

    fn forward(
        &self,
        filters: &FiltersAndParams<'_>,
        cancel: Option<CancelArc<AtomicBool>>,
        strict: bool,
    ) -> Result<DecodedReader<'a>, DecodeFailure> {
        let mut reader = DecodedReader::new(self.decrypted_reader()?, cancel, strict);
        if strict && self.dict.ctx().evidence().is_some() {
            reader.check_framing(None);
        }
        for (filter, params) in filters.filters.iter().zip(&filters.params) {
            reader
                .add(*filter, params, None, filters.fax_height)
                .ok_or(DecodeFailure::StreamDecode)?;
        }
        Ok(reader)
    }

    pub(crate) fn structural_data(&self) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        let Some(attempt) = self.dict.ctx().evidence() else {
            return self.decoded_data();
        };
        let filters = self.data_filters();
        let result = if filters.filters.is_empty() {
            self.raw_data_with_budget(&|n| n <= attempt.1)
                .and_then(|bytes| {
                    if bytes.len() <= attempt.1 {
                        Ok(bytes)
                    } else {
                        Err(DecodeFailure::Budget)
                    }
                })
        } else {
            self.forward(&filters, None, true)
                .and_then(|mut reader| reader.collect_strict(None, &|n| n <= attempt.1))
                .map(Cow::Owned)
        };
        if let Err(error) = &result
            && let Some(issue) = error.sample_issue()
        {
            attempt.record(self.dict.ctx().lookup_id(), issue);
        }
        result
    }

    /// Decodes all data filters, discarding tentative output on failure.
    pub fn decoded_strict(&self) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        let filters = self.data_filters();
        if filters.filters.is_empty()
            && !self.has_external_file()
            && !self.dict.ctx().xref().needs_decryption(self.dict.ctx())
        {
            return Ok(Cow::Borrowed(self.data));
        }
        self.collect_filters(&filters, true, None, None)
    }

    /// Streams decoded data, returning the first decoding error.
    pub fn drain_strict(&self, out: &mut dyn FnMut(&[u8])) -> Result<(), DecodeFailure> {
        self.drain_strict_with(&mut |bytes| {
            out(bytes);
            Ok(())
        })
        .map_err(StreamError::into_source)
    }

    /// Streams decoded data until decoding or writing a chunk fails.
    pub fn drain_strict_with<E>(
        &self,
        out: &mut dyn FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), StreamError<DecodeFailure, E>> {
        let filters = self.data_filters();
        let source = self.decrypted_reader()?;
        let mut write = |bytes: &[u8]| out(bytes).map_err(StreamError::Sink);
        if filters.filters.is_empty()
            && let Some(data) = source.plain_data()
        {
            return write(data);
        }

        if self.dict.xref().evidence().is_some() {
            return self.forward(&filters, None, true)?.drain_strict_with(write);
        }
        let mut reader = DecodedReader::new(source, None, true);
        let mut modes = Vec::new();
        for (&filter, params) in filters.filters.iter().zip(&filters.params) {
            let mut mode = FlateMode::Detect;
            if filter == Filter::FlateDecode && reader.ambiguous_flate_header(None)? {
                mode = FlateMode::Wrapped;
                loop {
                    reader
                        .add(filter, params, Some(mode), filters.fax_height)
                        .ok_or(DecodeFailure::StreamDecode)?;
                    let result = reader.finish();
                    let retry = reader.retry();
                    reader = DecodedReader::new(self.decrypted_reader()?, None, true);
                    for ((&prior, params), &mode) in
                        filters.filters.iter().zip(&filters.params).zip(&modes)
                    {
                        reader
                            .add(prior, params, Some(mode), filters.fax_height)
                            .ok_or(DecodeFailure::StreamDecode)?;
                    }
                    match result {
                        Ok(()) => break,
                        Err(DecodeFailure::StreamDecode) => {
                            mode = retry.ok_or(DecodeFailure::StreamDecode)?;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            modes.push(mode);
            reader
                .add(filter, params, Some(mode), filters.fax_height)
                .ok_or(DecodeFailure::StreamDecode)?;
        }
        reader.drain_strict_with(write)
    }

    fn collect_filters(
        &self,
        filters: &FiltersAndParams<'_>,
        strict: bool,
        cancel: Option<CancelArc<AtomicBool>>,
        hint: Option<usize>,
    ) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        self.collect_filters_with_budget(filters, strict, cancel, hint, &|_| true)
    }

    fn collect_filters_with_budget(
        &self,
        filters: &FiltersAndParams<'_>,
        strict: bool,
        cancel: Option<CancelArc<AtomicBool>>,
        hint: Option<usize>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        let mut reader = self.forward(filters, cancel.clone(), strict)?;
        match reader.collect_strict(hint, fits) {
            Err(DecodeFailure::StreamDecode)
                if self.dict.xref().evidence().is_none() && reader.retry().is_some() => {}
            result => return result.map(Cow::Owned),
        }
        drop(reader);
        let mut input;
        let mut held = 0_usize;
        let mut chain = DecodedReader::new(self.decrypted_reader()?, cancel.clone(), strict);
        for (&filter, params) in filters.filters.iter().zip(&filters.params) {
            let mode = if filter == Filter::FlateDecode
                && chain.ambiguous_flate_header(Some(&|n| fits(held.saturating_add(n))))?
            {
                let bytes = chain.collect_strict(None, &|n| fits(held.saturating_add(n)))?;
                drop(chain);
                input = bytes;
                held = input.capacity();
                let mut mode = FlateMode::Wrapped;
                loop {
                    let mut probe =
                        DecodedReader::new(DecryptedReader::plain(&input), cancel.clone(), strict);
                    probe
                        .add(filter, params, Some(mode), filters.fax_height)
                        .ok_or(DecodeFailure::StreamDecode)?;
                    if !fits(held.saturating_add(probe.working_bytes())) {
                        return Err(DecodeFailure::Budget);
                    }
                    match probe.finish() {
                        Ok(()) => break,
                        Err(DecodeFailure::StreamDecode) => {
                            mode = probe.retry().ok_or(DecodeFailure::StreamDecode)?;
                        }
                        Err(err) => return Err(err),
                    }
                }
                chain = DecodedReader::new(DecryptedReader::plain(&input), cancel.clone(), strict);
                Some(mode)
            } else {
                Some(FlateMode::Detect)
            };
            chain
                .add(filter, params, mode, filters.fax_height)
                .ok_or(DecodeFailure::StreamDecode)?;
        }
        chain
            .collect_strict(hint, &|n| fits(held.saturating_add(n)))
            .map(Cow::Owned)
    }

    /// Whether a file specification supplies the stream's data.
    pub fn has_external_file(&self) -> bool {
        if let Some(captured) = self.dict.decoding() {
            return captured.external;
        }
        !self.dict.is_inline_image()
            && matches!(
                self.dict.get::<Object<'_>>(F),
                Some(Object::String(_) | Object::Dict(_))
            )
    }

    fn is_xref_stream(&self) -> bool {
        self.dict.decoding().map_or_else(
            || self.dict.get::<Name<'_>>(TYPE).as_deref() == Some(XREF),
            |capture| capture.xref_stream,
        )
    }

    #[cfg(feature = "images")]
    fn expand_fax(&self) -> bool {
        self.dict.decoding().map_or_else(
            || crate::filter::ccitt::can_expand(&self.dict),
            |capture| capture.expand_fax,
        )
    }

    /// Opens the stored bytes for incremental decryption.
    pub fn decrypted_reader(&self) -> Result<DecryptedReader<'a>, DecodeFailure> {
        if self.has_external_file() {
            return Err(DecodeFailure::StreamDecode);
        }
        let ctx = self.dict.ctx();
        let encrypted = self.dict.obj_id().is_some()
            && ctx.xref().needs_decryption(ctx)
            && !self.is_xref_stream();
        let decryptor = if encrypted {
            ctx.xref().decryptor()
        } else {
            &Decryptor::None
        };
        let filter = if encrypted {
            self.crypt_filter()?
        } else {
            None
        };
        let target = filter.as_ref().map_or(DecryptionTarget::Stream, |name| {
            DecryptionTarget::Named(name)
        });
        DecryptedReader::new(self.data, decryptor, self.obj_id(), target)
            .ok_or(DecodeFailure::Decryption)
    }

    /// Return the decrypted but undecoded data of the stream.
    pub fn raw_data(&self) -> Cow<'a, [u8]> {
        self.try_raw_data().unwrap_or_default()
    }

    /// Decrypted stream bytes or a decryption error.
    pub fn try_raw_data(&self) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        self.raw_data_with_budget(&|_| true)
    }

    fn raw_data_with_budget(
        &self,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        if self.has_external_file() {
            return Err(DecodeFailure::StreamDecode);
        }
        let ctx = self.dict.ctx();

        if ctx.xref().needs_decryption(ctx) && !self.is_xref_stream() {
            let crypt_filter = self.crypt_filter()?;
            let target = match &crypt_filter {
                Some(name) => DecryptionTarget::Named(name),
                None => DecryptionTarget::Stream,
            };

            match self.dict.obj_id() {
                Some(_) if !fits(self.data.len()) => Err(DecodeFailure::Budget),
                Some(obj_id) => Ok(Cow::Owned(
                    ctx.xref()
                        .decrypt(obj_id, self.data, target)
                        .ok_or(DecodeFailure::StreamDecode)?,
                )),
                None => Ok(Cow::Borrowed(self.data)),
            }
        } else {
            Ok(Cow::Borrowed(self.data))
        }
    }

    /// Return the raw, underlying dictionary of the stream.
    pub fn dict(&self) -> &Dict<'a> {
        &self.dict
    }

    /// Return the object identifier of the stream.
    pub fn obj_id(&self) -> ObjectIdentifier {
        self.dict
            .obj_id()
            .unwrap_or_else(|| ObjectIdentifier::new(0, 0))
    }

    /// Return the filters that are applied to the stream.
    pub fn filters(&self) -> SmallVec<[Filter; 2]> {
        if let Some(d) = self.dict.decoding() {
            d.filters.clone()
        } else {
            self.filter_entries().applied().map(|(f, _)| f).collect()
        }
    }

    /// Return the decoded data of the stream.
    pub fn decoded(&self) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        self.decoded_image(&ImageDecodeParams::default())
            .map(|r| r.data)
    }

    /// Return the decoded data of a stream that doesn't use an image filter.
    pub fn decoded_data(&self) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        self.decode(DecodeTarget::Data).map(|r| r.data)
    }

    /// Read a text field value that is unfiltered or Flate-compressed, rejecting corrupt data.
    pub fn decoded_field_value(&self) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        if self.has_external_file() {
            return Err(DecodeFailure::StreamDecode);
        }
        match self.data_filters().filters.as_slice() {
            [] => self.try_raw_data(),
            [Filter::FlateDecode] => {
                for key in [DP, DECODE_PARMS] {
                    if self.dict.get_ref(key).is_some()
                        || self
                            .dict
                            .get::<Array<'_>>(key)
                            .is_some_and(|a| a.raw_iter().any(|v| v.as_obj_ref().is_some()))
                    {
                        return Err(DecodeFailure::StreamDecode);
                    }
                }
                self.decoded_strict()
            }
            _ => Err(DecodeFailure::StreamDecode),
        }
    }

    /// Return the decoded data of the stream, with image metadata if available.
    pub fn decoded_image(
        &self,
        image_params: &ImageDecodeParams,
    ) -> Result<FilterResult<'a>, DecodeFailure> {
        self.decode(DecodeTarget::Image(image_params, false))
            .inspect_err(|error| self.observe_sample_failure(error))
    }

    /// Decodes a gray image, allowing terminal fax samples to be expanded to eight bits.
    #[cfg(feature = "images")]
    pub fn decoded_luma_image(
        &self,
        params: &ImageDecodeParams,
    ) -> Result<FilterResult<'a>, DecodeFailure> {
        self.decode(DecodeTarget::Image(params, true))
            .inspect_err(|error| self.observe_sample_failure(error))
    }

    pub(crate) fn decoded_page_content(&self) -> Result<Cow<'a, [u8]>, DecodeFailure> {
        self.decode(DecodeTarget::PageContent).map(|r| r.data)
    }

    fn decode(&self, target: DecodeTarget<'_>) -> Result<FilterResult<'a>, DecodeFailure> {
        if self.has_external_file() {
            return Err(DecodeFailure::StreamDecode);
        }

        let strict = self.dict.xref().evidence().is_some();
        let mut filters_and_params = self.data_filters();
        let first_image = filters_and_params.filters.iter().position(Filter::is_image);
        let image_params = match target {
            DecodeTarget::Image(params, _luma) => match first_image {
                None => {
                    let data = if filters_and_params.filters.is_empty() {
                        self.try_raw_data()?
                    } else {
                        self.collect_filters(
                            &filters_and_params,
                            strict,
                            None,
                            params.sample_bytes(),
                        )?
                    };
                    return Ok(FilterResult {
                        data,
                        image_data: None,
                    });
                }
                Some(i) if i + 1 == filters_and_params.filters.len() => {
                    let filter = filters_and_params.filters.pop().unwrap();
                    let options = filters_and_params.params.pop().unwrap();
                    let stored = if filters_and_params.filters.is_empty() {
                        self.try_raw_data()?
                    } else {
                        self.collect_filters(&filters_and_params, strict, None, None)?
                    };
                    #[cfg(feature = "images")]
                    if _luma
                        && filter == Filter::CcittFaxDecode
                        && !params.is_indexed
                        && self.expand_fax()
                    {
                        return crate::filter::ccitt::Fax::new(
                            &options,
                            params.height,
                            strict,
                            None,
                        )
                        .decode(&stored, crate::filter::ccitt::FaxRows::Luma8)
                        .ok_or(DecodeFailure::ImageDecode);
                    }
                    return filter.apply(&stored, &options, params, false, strict);
                }
                _ => params,
            },
            _ if first_image.is_some() => return Err(DecodeFailure::ImageDecode),
            _ => &ImageDecodeParams::default(),
        };

        let data = self.try_raw_data()?;

        let mut current: Option<FilterResult<'a>> = None;

        for (filter, params) in filters_and_params
            .filters
            .iter()
            .zip(&filters_and_params.params)
        {
            let new = filter.apply(
                current.as_ref().map(|c| c.data.as_ref()).unwrap_or(&data),
                params,
                image_params,
                matches!(target, DecodeTarget::PageContent),
                strict,
            )?;
            current = Some(new);
        }

        Ok(current.unwrap_or(FilterResult {
            data,
            image_data: None,
        }))
    }

    fn crypt_filter(&self) -> Result<Option<Name<'a>>, DecodeFailure> {
        let chain = self.filters_and_params(|_| true);
        let mut selected = None;
        for (i, (&filter, params)) in chain.filters.iter().zip(&chain.params).enumerate() {
            if filter == Filter::Crypt {
                let name = params
                    .get::<Name<'_>>(NAME)
                    .unwrap_or_else(|| Name::new_unescaped(IDENTITY));
                if i != 0 && name.as_ref() != IDENTITY {
                    return Err(DecodeFailure::Decryption);
                }
                selected.get_or_insert(name);
            }
        }
        Ok(selected)
    }

    /// Owns the data needed to reopen this stream.
    pub fn to_owned_stream(&self) -> OwnedStream {
        let ctx = self.dict.ctx();
        let owner = match self.dict.obj_id().and_then(|_| ctx.lookup_id()) {
            Some(id) => OwnedInner::Indirect {
                xref: ctx.xref().clone(),
                id,
            },
            None => OwnedInner::Inline {
                xref: ctx.xref().clone(),
                dict: Arc::from(self.dict.data()),
                data: Arc::from(self.data),
            },
        };
        OwnedStream(Arc::new(CapturedStream::new(owner, |owner| {
            let mut stream = owner.get()?;
            stream.capture_decoding(true);
            Some(stream)
        })))
    }

    fn capture_decoding(&mut self, globals: bool) {
        use crate::object::dict::keys::*;
        let mut chain = self.filters_and_params(|_| true);
        for (&filter, params) in chain.filters.iter().zip(&mut chain.params) {
            let keys: &[&[u8]] = match filter {
                Filter::FlateDecode => &[PREDICTOR, COLORS, COLUMNS, BITS_PER_COMPONENT],
                Filter::LzwDecode => {
                    &[EARLY_CHANGE, PREDICTOR, COLORS, COLUMNS, BITS_PER_COMPONENT]
                }
                Filter::Crypt => &[NAME],
                Filter::DctDecode => &[COLOR_TRANSFORM],
                Filter::CcittFaxDecode => &[
                    K,
                    COLUMNS,
                    ROWS,
                    END_OF_BLOCK,
                    END_OF_LINE,
                    ENCODED_BYTE_ALIGN,
                    BLACK_IS_1,
                ],
                Filter::Jbig2Decode if globals => &[JBIG2_GLOBALS],
                _ => &[],
            };
            params.capture_parameters(keys, |dict, key| match key {
                JBIG2_GLOBALS => {
                    let mut stream = dict.get::<Stream<'_>>(key)?;
                    // Globals are decoded as a data stream; image filters cannot run there.
                    stream.capture_decoding(false);
                    Some(Object::Stream(stream))
                }
                NAME => dict.get::<Name<'_>>(key).map(Object::Name),
                END_OF_BLOCK | END_OF_LINE | ENCODED_BYTE_ALIGN | BLACK_IS_1 => {
                    dict.get::<bool>(key).map(Object::Boolean)
                }
                _ => dict.get::<super::Number>(key).map(Object::Number),
            });
        }
        self.dict.set_decoding(CapturedFilters {
            external: self.has_external_file(),
            xref_stream: self.dict.ctx().xref().needs_decryption(self.dict.ctx())
                && self.is_xref_stream(),
            #[cfg(feature = "images")]
            expand_fax: chain.filters.contains(&Filter::CcittFaxDecode) && self.expand_fax(),
            filters: chain.filters,
            params: chain.params.into_vec().into_boxed_slice(),
        });
    }
}

type MaybeStream<'a> = Option<Stream<'a>>;
self_cell::self_cell!(
    struct CapturedStream {
        owner: OwnedInner,
        #[covariant]
        dependent: MaybeStream,
    }
);

/// A stream that owns what it needs to read it again (see [`Stream::to_owned_stream`]).
#[derive(Clone)]
pub struct OwnedStream(Arc<CapturedStream>);

enum OwnedInner {
    Indirect {
        xref: XRef,
        id: ObjectIdentifier,
    },
    Inline {
        xref: XRef,
        dict: Arc<[u8]>,
        data: Arc<[u8]>,
    },
}

impl OwnedStream {
    /// The stream; `None` if it can no longer be read.
    pub fn get(&self) -> Option<Stream<'_>> {
        self.0.borrow_dependent().clone()
    }

    /// Bytes copied to retain the stream and dictionary.
    pub fn copied_bytes(&self) -> usize {
        match self.0.borrow_owner() {
            OwnedInner::Indirect { .. } => 0,
            OwnedInner::Inline { data, dict, .. } => data.len() + dict.len(),
        }
    }
}

impl OwnedInner {
    fn get(&self) -> Option<Stream<'_>> {
        match self {
            Self::Indirect { xref, id } => xref.get::<Stream<'_>>(*id),
            Self::Inline { xref, dict, data } => {
                let dict = Reader::new(dict)
                    .read_with_context::<InlineImageDict<'_>>(&ReaderContext::new(xref, true))?;
                Some(Stream::new(data, dict.get_dict().clone()))
            }
        }
    }
}

impl Debug for Stream<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "Stream (len: {:?})", self.data.len())
    }
}

impl Display for Stream<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "Stream (len: {})", self.data.len())
    }
}

impl Skippable for Stream<'_> {
    fn skip(_: &mut Reader<'_>, _: bool) -> Option<()> {
        // A stream can never appear in a dict/array, so it should never be skipped.

        None
    }
}

impl<'a> Readable<'a> for Stream<'a> {
    fn read(_: &mut Reader<'a>, _: &ReaderContext<'a>) -> Option<Self> {
        None
    }

    fn read_indirect(r: &mut Reader<'a>, ctx: &ReaderContext<'a>) -> Option<Self> {
        let mut after_dict = r.clone();
        after_dict.skip::<Dict<'_>>(ctx.in_content_stream())?;
        forward_stream_opener(&mut after_dict, &Unknown)?;

        Self::read_with_extent(r, ctx).map(|(stream, _)| stream)
    }
}

pub(crate) fn forward_stream_opener(r: &mut Reader<'_>, ends: &impl Ends) -> Option<()> {
    skip_white_spaces_and_comments_in(r, ends);
    r.forward_tag(b"stream")?;
    r.read_eol()
}

#[derive(Debug, Copy, Clone)]
/// A failure that can occur during decoding a data stream.
pub enum DecodeFailure {
    /// The caller declined the required decoder storage.
    Budget,
    /// Decoding was cancelled.
    Cancelled,
    /// The JPEG frame disagrees with the dimensions specified by the PDF.
    JpegDimensions {
        /// The PDF dictionary's width and height.
        declared: (u32, u32),
        /// The JPEG frame's width and height.
        coded: (u32, u32),
    },
    /// Number of zero fill bits following a complete Huffman code.
    JpegZeroPadding(u8),
    /// An image stream failed to decode.
    ImageDecode,
    /// A data stream failed to decode.
    StreamDecode,
    /// A failure occurred while decrypting a file.
    Decryption,
    /// An unknown failure occurred.
    Unknown,
}

/// An error reading streamed data or delivering it to the caller.
#[derive(Debug)]
pub enum StreamError<S, E> {
    /// Reading the source failed.
    Source(S),
    /// The consumer rejected a chunk.
    Sink(E),
}

impl<S, E> From<S> for StreamError<S, E> {
    fn from(error: S) -> Self {
        Self::Source(error)
    }
}

impl<S, E> StreamError<S, E> {
    pub(crate) fn map_source<T>(self, f: impl FnOnce(S) -> T) -> StreamError<T, E> {
        match self {
            Self::Source(e) => StreamError::Source(f(e)),
            Self::Sink(e) => StreamError::Sink(e),
        }
    }
}

impl<S> StreamError<S, core::convert::Infallible> {
    pub(crate) fn into_source(self) -> S {
        let Self::Source(e) = self;
        e
    }
}

impl DecodeFailure {
    fn sample_issue(self) -> Option<ReadIssue> {
        match self {
            Self::Budget => Some(ReadIssue::MemoryBudget),
            Self::Cancelled => None,
            Self::JpegDimensions { declared, coded } => {
                Some(ReadIssue::JpegDimensions { declared, coded })
            }
            _ => Some(ReadIssue::InvalidSamples),
        }
    }
}

/// An image color space.
#[derive(Debug, Copy, Clone)]
pub enum ImageColorSpace {
    /// Grayscale color space.
    Gray,
    /// RGB color space.
    Rgb,
    /// CMYK color space.
    Cmyk,
    /// An unknown color space.
    Unknown(u8),
}

/// Additional data that is extracted from some image streams.
#[derive(Clone)]
pub struct ImageData {
    /// An optional alpha channel of the image.
    pub alpha: Option<Vec<u8>>,
    /// The color space of the image.
    pub color_space: Option<ImageColorSpace>,
    /// The number of bits used to store each sample.
    pub bits_per_component: u8,
    /// Native bit depths where components of different precisions share that storage.
    pub component_depths: Vec<u8>,
    /// The width of the image.
    pub width: u32,
    /// The height of the image.
    pub height: u32,
}

/// The result of applying a filter.
pub struct FilterResult<'a> {
    /// The decoded data.
    pub data: Cow<'a, [u8]>,
    /// Additional data that is extracted from JPX image streams.
    pub image_data: Option<ImageData>,
}

impl FilterResult<'_> {
    pub(crate) fn from_data(data: Vec<u8>) -> Self {
        Self {
            data: Cow::Owned(data),
            image_data: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct NextEndstream {
    searched_from: Option<usize>,
    // None after a search means it reached EOF.
    marker: Option<(usize, usize)>,
    whitespace: core::ops::Range<usize>,
}

impl NextEndstream {
    pub(crate) fn skip_white_spaces(&mut self, r: &mut Reader<'_>) {
        let start = r.offset();
        while r.peek_byte().is_some_and(is_white_space_character) {
            if self.whitespace.contains(&r.offset()) {
                r.jump(self.whitespace.end);
                break;
            }
            r.forward();
        }

        if start < r.offset() && !self.whitespace.contains(&start) {
            self.whitespace = start..r.offset();
        }
    }

    fn read<'a>(&mut self, r: &mut Reader<'a>) -> Option<&'a [u8]> {
        let start = r.offset();
        if self.searched_from.is_none_or(|from| start < from)
            || self.marker.is_some_and(|(_, marker)| start > marker)
        {
            let tail = r.tail()?;
            self.searched_from = Some(start);
            let found = find_needle(tail, b"endstream");
            crate::work::bodies(found.map_or(tail.len(), |at| at + 9));
            self.marker = found.map(|offset| {
                let whitespace = trim_trailing_ascii_whitespace(&tail[..offset]);
                (start + whitespace, start + offset)
            });
        }

        let (whitespace, marker) = self.marker?;
        r.jump(marker + b"endstream".len());
        r.range(start..whitespace.max(start))
    }
}

fn trim_trailing_ascii_whitespace(data: &[u8]) -> usize {
    let mut end = data.len();

    while data
        .get(end.wrapping_sub(1))
        .copied()
        .is_some_and(is_white_space_character)
    {
        end -= 1;
    }

    end
}

impl<'a> TryFrom<Object<'a>> for Stream<'a> {
    type Error = ();

    fn try_from(value: Object<'a>) -> Result<Self, Self::Error> {
        match value {
            Object::Stream(s) => Ok(s),
            _ => Err(()),
        }
    }
}

impl<'a> ObjectLike<'a> for Stream<'a> {}
impl<'a> ObjectRefLike<'a> for Stream<'a> {
    fn cast_ref<'b>(obj: &'b Object<'a>) -> Option<&'b Self> {
        match obj {
            Object::Stream(stream) => Some(stream),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::object::Stream;
    use crate::reader::Reader;
    use crate::reader::{ReaderContext, ReaderExt};

    #[test]
    fn repeated_identity_filters_preserve_samples_and_data_filters() {
        let params = "<< /Name /Identity >>";
        for (filters, parms, bytes) in [
            ("/Crypt /Crypt", format!("{params} null"), "A"),
            (
                "/Crypt /ASCIIHexDecode /Crypt",
                format!("null null {params}"),
                "41>",
            ),
        ] {
            let source = format!(
                "<< /Filter [{filters}] /DecodeParms [{parms}] /Length {} >> stream\n{bytes}\nendstream",
                bytes.len()
            );
            let stream = Reader::new(source.as_bytes())
                .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
                .unwrap();
            assert_eq!(stream.decoded().unwrap().as_ref(), b"A");
            assert_eq!(stream.decoded_data().unwrap().as_ref(), b"A");
            assert_eq!(stream.decoded_strict().unwrap().as_ref(), b"A");
            assert_eq!(stream.filters().len(), filters.split_whitespace().count());
        }
    }

    #[test]
    fn named_crypt_filter_must_be_first() {
        for (filters, parms, selected) in [
            (
                "/ASCIIHexDecode /Crypt",
                "null << /Name /Identity >>",
                Some(b"Identity".as_slice()),
            ),
            (
                "/Crypt /Crypt",
                "<< /Name /Cipher >> null",
                Some(b"Cipher".as_slice()),
            ),
            ("/ASCIIHexDecode /Crypt", "null << /Name /Cipher >>", None),
            ("/Crypt /Crypt", "null << /Name /Cipher >>", None),
        ] {
            let source = format!(
                "<< /Filter [{filters}] /DecodeParms [{parms}] /Length 0 >> stream\n\nendstream"
            );
            let stream = Reader::new(source.as_bytes())
                .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
                .unwrap();
            match selected {
                Some(expected) => {
                    assert_eq!(stream.crypt_filter().unwrap().as_deref(), Some(expected));
                }
                None => assert!(matches!(
                    stream.crypt_filter(),
                    Err(super::DecodeFailure::Decryption)
                )),
            }
        }
    }

    #[test]
    fn field_values_refuse_corrupt_flate() {
        let mut reader =
            Reader::new(b"<< /Filter /FlateDecode /Length 1 >> stream\n\xff\nendstream");
        let stream = reader
            .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
            .unwrap();
        assert!(stream.decoded_data().is_ok());
        assert!(stream.decoded_field_value().is_err());
    }

    #[test]
    fn display() {
        let mut reader = Reader::new(b"<< /Length 3 >> stream\nabc\nendstream");
        let stream = reader
            .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
            .unwrap();

        assert_eq!(format!("{stream}"), "Stream (len: 3)");
    }

    #[test]
    fn stream() {
        let data = b"<< /Length 10 >> stream\nendstream!\nendstream";
        let mut r = Reader::new(data);
        let stream = r
            .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
            .unwrap();

        assert_eq!(stream.data, b"endstream!");
    }

    #[test]
    fn stream_fallback() {
        let data = b"<< /Length 999 >> stream\nabcdefghij\nendstream";
        let mut r = Reader::new(data);
        let stream = r
            .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
            .unwrap();

        assert_eq!(stream.data, b"abcdefghij");
    }

    #[test]
    fn endstream_cursor() {
        use super::NextEndstream;

        let input = b"abc  endstream def\nendstream";
        let mut next = NextEndstream::default();
        let mut r = Reader::new(input);
        assert_eq!(next.read(&mut r).unwrap(), b"abc");
        r.jump(4);
        assert_eq!(next.read(&mut r).unwrap(), b"");
        assert_eq!(next.searched_from, Some(0));
        assert_eq!(next.marker, Some((3, 5)));
        assert_eq!(next.read(&mut r).unwrap(), b" def");
        assert!(next.read(&mut r).is_none());
        assert!(next.read(&mut r).is_none());
        assert_eq!(next.searched_from, Some(input.len()));
        assert_eq!(next.marker, None);

        r.jump(0);
        assert_eq!(next.read(&mut r).unwrap(), b"abc");
        assert_eq!(next.read(&mut r).unwrap(), b" def");
        r.jump(1);
        assert_eq!(next.read(&mut r).unwrap(), b"bc");
    }

    #[test]
    fn declared_length_whitespace() {
        use super::NextEndstream;
        use crate::object::Dict;

        let mut next = NextEndstream::default();
        let body = b"stream\nx     ! endstream";
        for (bytes, whitespace) in [
            (b"<< /Length 3 >>", 10..13),
            (b"<< /Length 4 >>", 10..13),
            (b"<< /Length 1 >>", 8..13),
        ] {
            let mut reader = Reader::new(body);
            let dict = Reader::new(bytes)
                .read_without_context::<Dict<'_>>()
                .unwrap();
            assert_eq!(
                Stream::read_after_dict(&mut reader, dict, &super::Unknown, &mut next)
                    .unwrap()
                    .0
                    .data,
                b"x     !"
            );
            assert_eq!(next.whitespace, whitespace);
        }
    }

    #[test]
    fn stream_with_external_file() {
        let data = b"<< /Length 3 /F (data.bin) >> stream\nabc\nendstream";
        let mut r = Reader::new(data);
        let stream = r
            .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
            .unwrap();

        assert_eq!(stream.data, b"abc");
        assert!(stream.dict().contains_key(crate::object::dict::keys::F));
        assert!(stream.decoded().is_err());
    }

    #[test]
    fn damaged_ascii_hex_image() {
        let mut reader = Reader::new(
            b"<< /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 1 /ColorSpace /DeviceGray \
              /Filter /ASCIIHexDecode /Length 2 >> stream\n.>\nendstream",
        );
        let stream = reader
            .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
            .unwrap();
        assert!(matches!(
            stream.decoded_image(&super::ImageDecodeParams::default()),
            Err(super::DecodeFailure::StreamDecode)
        ));
    }

    #[test]
    fn inline_filter_abbreviation_still_decodes() {
        let mut r = Reader::new(b"/F /AHx /DP << /Columns 3 >> ID");
        let dict = r
            .read_with_context::<super::InlineImageDict<'_>>(&ReaderContext::dummy())
            .unwrap();
        let stream = Stream::new(b"41>", dict.get_dict().clone());
        let filter = stream.filter_entries().entries().next().unwrap();
        assert_eq!(filter.params().get::<u32>(b"Columns"), Some(3));

        assert_eq!(stream.decoded().unwrap().as_ref(), b"A");
    }
}
