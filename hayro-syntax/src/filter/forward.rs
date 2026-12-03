use super::ascii_hex::decode_hex_digit;
use super::lzw_flate::lzw::Table;
use super::png::{RowFilter, unfilter_row};
use super::{Filter, predictor};
use crate::evidence::{Evidence, ReadIssue};
use crate::object::Dict;
use crate::object::ObjectIdentifier;
use crate::object::stream::{DecodeFailure, DecryptedReader};
use crate::sync::CancelArc;
use crate::trivia::is_white_space_character;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use miniz_oxide::inflate::core::{DecompressorOxide, TINFL_LZ_DICT_SIZE};
#[cfg(not(feature = "unsafe"))]
use miniz_oxide::{
    DataFormat, MZError, MZFlush, MZStatus,
    inflate::stream::{InflateState, inflate},
};

const BLOCK: usize = 8192;

/// Decodes a filter chain from left to right, keeping pending output per stage.
pub struct DecodedReader<'a> {
    stored: DecryptedReader<'a>,
    layers: Vec<Layer>,
    layer_bytes: u128,
    source: Pending,
    cancel: Option<CancelArc<AtomicBool>>,
    failed: Option<usize>,
    strict: bool,
    inflated: u64,
    framing: bool,
    image: Option<(Evidence, Option<ObjectIdentifier>)>,
}

#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    pos: usize,
    end: bool,
}

struct Layer {
    codec: Codec,
    out: Pending,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum FlateMode {
    Wrapped,
    Raw,
    Detect,
}

enum Codec {
    #[cfg(feature = "images")]
    Fax(super::ccitt::Fax, Vec<u8>),
    Hex(Option<u8>),
    Base85 {
        value: u32,
        digits: u8,
        pending_eod: bool,
    },
    Run {
        literal: usize,
        repeat: usize,
    },
    Lzw {
        table: Table,
        bits: u32,
        len: u8,
        previous: Option<usize>,
    },
    Flate {
        state: Option<Inflater>,
        mode: FlateMode,
        header: Vec<u8>,
        started: bool,
    },
    Zlib(Option<Box<Zlib>>),
    Predict(Predict),
}

struct Predict {
    layout: predictor::Rows,
    previous: Vec<u8>,
    row: Vec<u8>,
    filter: Option<u8>,
}

impl<'a> DecodedReader<'a> {
    pub(crate) fn new(
        stored: DecryptedReader<'a>,
        cancel: Option<CancelArc<AtomicBool>>,
        strict: bool,
    ) -> Self {
        Self {
            stored,
            layers: Vec::new(),
            layer_bytes: 0,
            source: Pending::default(),
            cancel,
            failed: None,
            strict,
            inflated: 0,
            framing: false,
            image: None,
        }
    }

    pub(crate) fn damaged_trailer(&self) -> bool {
        self.layers
            .iter()
            .any(|layer| matches!(&layer.codec, Codec::Zlib(Some(z)) if z.damaged))
    }

    pub(crate) fn check_framing(&mut self, image: Option<(Evidence, Option<ObjectIdentifier>)>) {
        self.framing = true;
        self.image = image;
    }

    /// Checks the remaining decoded rows and filter trailers.
    pub fn finish(&mut self) -> Result<(), DecodeFailure> {
        self.drain_strict_with(|_| Ok(()))
    }

    /// Verifies the filter trailers and rejects any remaining decoded bytes.
    pub fn finish_exact(&mut self) -> Result<(), DecodeFailure> {
        self.try_drain_strict(None, |_, _| Err(DecodeFailure::StreamDecode))
    }

    pub(crate) fn add(
        &mut self,
        filter: Filter,
        params: &Dict<'_>,
        mode: Option<FlateMode>,
        #[cfg_attr(not(feature = "images"), allow(unused_variables))] fax_height: u32,
    ) -> Option<()> {
        let codec = match filter {
            #[cfg(feature = "images")]
            Filter::CcittFaxDecode => Codec::Fax(
                super::ccitt::Fax::new(params, fax_height, self.strict, self.cancel.clone()),
                Vec::new(),
            ),
            Filter::AsciiHexDecode => Codec::Hex(None),
            Filter::Ascii85Decode => Codec::Base85 {
                value: 0,
                digits: 0,
                pending_eod: false,
            },
            Filter::RunLengthDecode => Codec::Run {
                literal: 0,
                repeat: 0,
            },
            Filter::LzwDecode => Codec::Lzw {
                table: Table::new(predictor::early_change(params)),
                bits: 0,
                len: 0,
                previous: None,
            },
            Filter::FlateDecode if self.framing => Codec::Zlib(None),
            Filter::FlateDecode => {
                let mode = mode.unwrap_or(if self.strict {
                    FlateMode::Wrapped
                } else {
                    FlateMode::Detect
                });
                Codec::Flate {
                    state: None,
                    mode,
                    header: Vec::new(),
                    started: mode != FlateMode::Detect,
                }
            }
            _ => return None,
        };
        self.push(codec);
        if matches!(filter, Filter::FlateDecode | Filter::LzwDecode)
            && let Some(layout) = predictor::Rows::from_params(params, self.framing).ok()?
        {
            self.push(Codec::Predict(Predict {
                layout,
                previous: Vec::new(),
                row: Vec::new(),
                filter: None,
            }));
        }
        Some(())
    }

    fn push(&mut self, codec: Codec) {
        let layer = Layer {
            codec,
            out: Pending::default(),
        };
        self.layer_bytes += layer.working_bytes() as u128;
        self.layers.push(layer);
    }

    /// Reads the next decoded bytes.
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, DecodeFailure> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.layers.is_empty() {
            self.poll()?;
            let n = self.stored.read(out);
            crate::work::told(n);
            return Ok(n);
        }
        self.pull(self.layers.len(), out)
    }

    /// Heap storage retained by the reader's filter chain.
    pub fn retained_bytes(&self) -> usize {
        self.source.bytes.capacity()
            + self.layers.capacity() * size_of::<Layer>()
            + self
                .layers
                .iter()
                .map(|layer| {
                    layer.out.bytes.capacity()
                        + match &layer.codec {
                            Codec::Zlib(z) => z
                                .as_ref()
                                .map_or(0, |z| size_of::<Zlib>() + z.window.capacity()),
                            Codec::Predict(p) => p.previous.capacity() + p.row.capacity(),
                            Codec::Flate { state, header, .. } => {
                                header.capacity() + usize::from(state.is_some()) * INFLATER_BYTES
                            }
                            Codec::Lzw { table, .. } => table.retained_bytes(),
                            #[cfg(feature = "images")]
                            Codec::Fax(_, stored) => stored.capacity(),
                            _ => 0,
                        }
                })
                .sum::<usize>()
    }

    /// Working storage for filter input, output, predictor rows and Flate state.
    pub fn working_bytes(&self) -> usize {
        let layers = usize::try_from(self.layer_bytes).unwrap_or(usize::MAX);
        layers.saturating_add(BLOCK + self.layers.capacity() * size_of::<Layer>())
    }

    /// Number of bytes produced by Flate stages.
    pub fn inflated_bytes(&self) -> u64 {
        self.inflated
    }

    /// Advances the cursor, seeking directly in unfiltered plain and AES data.
    pub fn skip(&mut self, n: usize) -> Result<usize, DecodeFailure> {
        if self.layers.is_empty() {
            self.poll()?;
            return Ok(self.stored.skip(n));
        }
        let mut buf = [0; BLOCK];
        let mut moved = 0;
        while moved < n {
            let count = self.read(&mut buf[..BLOCK.min(n - moved)])?;
            if count == 0 {
                break;
            }
            moved += count;
        }
        Ok(moved)
    }

    pub(crate) fn collect_strict(
        &mut self,
        mut hint: Option<usize>,
        fits: &dyn Fn(usize) -> bool,
    ) -> Result<Vec<u8>, DecodeFailure> {
        let working = self.working_bytes();
        if !fits(working) {
            return Err(DecodeFailure::Budget);
        }
        let mut output = Vec::new();
        let held = core::cell::Cell::new(0_usize);
        let mut constrained = false;
        self.try_drain_strict(
            Some(&|n| fits(held.get().saturating_add(n))),
            |reader, bytes| {
                let working = reader.working_bytes();
                if !fits(working.saturating_add(output.capacity())) {
                    return Err(DecodeFailure::Budget);
                }
                constrained |= super::reserve_with_budget(&mut output, bytes.len(), |n| {
                    fits(working.saturating_add(n))
                })?;
                output.extend_from_slice(bytes);
                if hint.is_some_and(|n| !fits(working.saturating_add(n))) {
                    hint = None;
                }
                super::reserve_observed(&mut output, &mut hint);
                held.set(output.capacity());
                Ok(())
            },
        )?;
        if constrained {
            output.shrink_to_fit();
        }
        Ok(output)
    }

    pub(crate) fn drain_strict_with<E: From<DecodeFailure>>(
        &mut self,
        mut consume: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.try_drain_strict(None, |_, bytes| consume(bytes))
    }

    fn try_drain_strict<E: From<DecodeFailure>>(
        &mut self,
        fits: Option<&dyn Fn(usize) -> bool>,
        mut consume: impl FnMut(&Self, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut buffer = [0; BLOCK];
        let mut level = self.layers.len();
        loop {
            loop {
                let n = match self.pull_with_budget(level, &mut buffer, fits) {
                    Ok(n) => n,
                    Err(DecodeFailure::StreamDecode) => {
                        level = self.failed.unwrap() + 1;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                };
                if n == 0 {
                    break;
                }
                if level == self.layers.len() {
                    consume(self, &buffer[..n])?;
                }
            }
            if level == 0 {
                break;
            }
            level -= 1;
        }
        if self.failed.is_some() {
            Err(DecodeFailure::StreamDecode.into())
        } else {
            Ok(())
        }
    }

    pub(crate) fn retry(&self) -> Option<FlateMode> {
        let i = self.failed?;
        match self.layers[i].codec {
            Codec::Flate {
                mode: FlateMode::Wrapped,
                ..
            } => Some(FlateMode::Raw),
            Codec::Flate {
                mode: FlateMode::Raw,
                ..
            } => Some(FlateMode::Detect),
            _ => None,
        }
    }

    pub(crate) fn ambiguous_flate_header(
        &mut self,
        fits: Option<&dyn Fn(usize) -> bool>,
    ) -> Result<bool, DecodeFailure> {
        let mut prefix = [0; 5];
        let mut count = 0;
        while count < prefix.len() {
            let n = self.pull_with_budget(self.layers.len(), &mut prefix[count..], fits)?;
            if n == 0 {
                break;
            }
            count += n;
        }
        let previous = self.layers.last().map_or(0, Layer::working_bytes);
        let pending = self
            .layers
            .last_mut()
            .map_or(&mut self.source, |layer| &mut layer.out);
        pending
            .bytes
            .splice(..pending.pos, prefix[..count].iter().copied());
        pending.pos = 0;
        self.layer_bytes = self.layer_bytes - previous as u128
            + self.layers.last().map_or(0, Layer::working_bytes) as u128;
        // A zlib header can also start raw DEFLATE only as a stored block with complementary lengths.
        Ok(count == 5
            && zlib_header(&prefix[..2])
            && prefix[1] == !prefix[3]
            && prefix[2] == !prefix[4])
    }

    fn poll(&self) -> Result<(), DecodeFailure> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            Err(DecodeFailure::Cancelled)
        } else {
            Ok(())
        }
    }

    fn pull(&mut self, level: usize, out: &mut [u8]) -> Result<usize, DecodeFailure> {
        self.pull_with_budget(level, out, None)
    }

    fn pull_with_budget(
        &mut self,
        level: usize,
        out: &mut [u8],
        fits: Option<&dyn Fn(usize) -> bool>,
    ) -> Result<usize, DecodeFailure> {
        let mut i = level;
        loop {
            self.poll()?;
            if self.failed.is_some_and(|index| level > index) {
                return Err(DecodeFailure::StreamDecode);
            }
            let pending = if i == 0 {
                &mut self.source
            } else {
                &mut self.layers[i - 1].out
            };
            if pending.pos < pending.bytes.len() || pending.end {
                if i < level {
                    i += 1;
                    continue;
                }
                let n = out.len().min(pending.bytes.len() - pending.pos);
                out[..n].copy_from_slice(&pending.bytes[pending.pos..pending.pos + n]);
                pending.pos += n;
                return Ok(n);
            }
            if i == 0 {
                pending.bytes.resize(BLOCK, 0);
                let n = self.stored.read(&mut pending.bytes);
                crate::work::told(n);
                pending.bytes.truncate(n);
                pending.pos = 0;
                pending.end = n == 0;
                continue;
            }
            #[cfg(feature = "images")]
            let fax_base = if fits.is_some()
                && let Codec::Fax(_, stored) = &self.layers[i - 1].codec
            {
                Some(self.working_bytes() - stored.capacity())
            } else {
                None
            };
            #[cfg(not(feature = "images"))]
            let fax_base = None;
            let (before, after) = self.layers.split_at_mut(i - 1);
            let input = before.last_mut().map_or(&mut self.source, |l| &mut l.out);
            if input.pos == input.bytes.len() && !input.end {
                i -= 1;
                continue;
            }
            let layer = &mut after[0];
            layer.out.bytes.clear();
            layer.out.pos = 0;
            let data = &input.bytes[input.pos..];
            let eof = input.end;
            let previous = layer.working_bytes();
            let step = layer.step(data, eof, self.strict, self.framing, fits.zip(fax_base));
            if let Codec::Zlib(Some(z)) = &layer.codec
                && z.damaged
                && step.as_ref().is_ok_and(|s| matches!(s, Some((_, true))))
            {
                if let Some((evidence, id)) = &self.image {
                    evidence.record(*id, ReadIssue::FlateTrailer);
                } else {
                    self.failed = Some(i - 1);
                    return Err(DecodeFailure::StreamDecode);
                }
            }
            self.layer_bytes = self.layer_bytes - previous as u128 + layer.working_bytes() as u128;
            let step = step?;
            let Some((n, done)) = step else {
                self.failed = Some(i - 1);
                return Err(DecodeFailure::StreamDecode);
            };
            crate::work::told(n + layer.out.bytes.len());
            input.pos += n;
            if matches!(layer.codec, Codec::Flate { .. } | Codec::Zlib(_)) {
                self.inflated = self.inflated.saturating_add(layer.out.bytes.len() as u64);
            }
            layer.out.end = done;
            if matches!(layer.codec, Codec::Lzw { .. })
                && fits.is_some_and(|f| !f(self.working_bytes()))
            {
                return Err(DecodeFailure::Budget);
            }
        }
    }
}

impl Layer {
    fn working_bytes(&self) -> usize {
        match &self.codec {
            Codec::Predict(p) => {
                p.layout
                    .width
                    .saturating_mul(if p.layout.tiff && p.layout.bpc != 16 {
                        3
                    } else {
                        5
                    })
            }
            Codec::Zlib(_) => size_of::<Zlib>() + 2 * TINFL_LZ_DICT_SIZE,
            Codec::Flate { .. } => BLOCK + INFLATER_BYTES + 8,
            Codec::Run { .. } => 2 * BLOCK,
            Codec::Lzw { table, .. } => (2 * BLOCK)
                .max(self.out.bytes.capacity())
                .saturating_add(table.retained_bytes()),
            #[cfg(feature = "images")]
            Codec::Fax(_, stored) => BLOCK
                .max(self.out.bytes.capacity())
                .saturating_add(stored.capacity()),
            _ => BLOCK,
        }
    }
    fn step(
        &mut self,
        data: &[u8],
        eof: bool,
        strict: bool,
        framing: bool,
        #[cfg_attr(not(feature = "images"), allow(unused_variables))] budget: Option<(
            &dyn Fn(usize) -> bool,
            usize,
        )>,
    ) -> Result<Option<(usize, bool)>, DecodeFailure> {
        Ok(match &mut self.codec {
            #[cfg(feature = "images")]
            Codec::Fax(fax, stored) => {
                if let Some((fits, base)) = budget {
                    super::reserve_with_budget(stored, data.len(), |n| {
                        fits(base.saturating_add(n))
                    })?;
                }
                stored.extend_from_slice(data);
                if eof {
                    if budget.is_some() {
                        stored.shrink_to_fit();
                    }
                    let fits_output = |n| {
                        budget.is_none_or(|(fits, base)| {
                            fits(base.saturating_add(stored.capacity()).saturating_add(n))
                        })
                    };
                    match fax.decode_with_budget(
                        stored,
                        super::ccitt::FaxRows::Packed,
                        budget.map(|_| &fits_output as &dyn Fn(usize) -> bool),
                    ) {
                        Ok(decoded) => self.out.bytes = decoded.data.into_owned(),
                        Err(e @ (DecodeFailure::Budget | DecodeFailure::Cancelled)) => {
                            return Err(e);
                        }
                        Err(_) => {
                            return Ok(None);
                        }
                    }
                    *stored = Vec::new();
                }
                Some((data.len(), eof))
            }
            Codec::Zlib(z) => {
                z.get_or_insert_with(Box::default)
                    .step(data, eof, &mut self.out.bytes)?
            }
            Codec::Predict(p) => p.step(data, eof, &mut self.out.bytes, framing),
            codec => codec.step(data, eof, &mut self.out.bytes, strict),
        })
    }
}

impl Codec {
    fn step(
        &mut self,
        data: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
        strict: bool,
    ) -> Option<(usize, bool)> {
        if let Self::Flate {
            state,
            started,
            header,
            mode,
        } = self
        {
            if state.is_none() && data.is_empty() && eof {
                return (!strict).then_some((0, true));
            }
            let state = state.get_or_insert_with(|| Inflater::new(*mode == FlateMode::Wrapped));
            if !*started {
                let n = (2 - header.len()).min(data.len());
                header.extend_from_slice(&data[..n]);
                if header.len() < 2 && !eof {
                    return Some((n, false));
                }
                let raw = !zlib_header(header);
                *started = true;
                if raw && !header.is_empty() {
                    let (used, done) = state.step(header, false, strict, out)?;
                    if used != header.len() && !done {
                        return None;
                    }
                    return Some((n, done));
                }
                return Some((n, eof && data.is_empty() && header.is_empty()));
            }
            return state.step(data, eof, strict, out);
        }

        let mut n = 0;
        let mut terminated = false;
        while n < data.len() && out.len() < BLOCK {
            let b = data[n];
            n += 1;
            match self {
                Self::Hex(high) => {
                    if is_white_space_character(b) {
                        continue;
                    }
                    if b == b'>' {
                        if let Some(v) = high.take() {
                            out.push(v << 4);
                        }
                        return Some((n, true));
                    }
                    let digit = decode_hex_digit(b)?;
                    if let Some(v) = high.take() {
                        out.push(v << 4 | digit);
                    } else {
                        *high = Some(digit);
                    }
                }
                Self::Base85 {
                    value,
                    digits,
                    pending_eod,
                } => {
                    if *pending_eod {
                        if b != b'>' {
                            return None;
                        }
                        terminated = true;
                        break;
                    }
                    if is_white_space_character(b) {
                        continue;
                    }
                    if b == b'~' {
                        if strict {
                            *pending_eod = true;
                            continue;
                        }
                        terminated = true;
                        break;
                    }
                    if b == b'z' && *digits == 0 {
                        out.extend_from_slice(&[0; 4]);
                        continue;
                    }
                    if !(b'!'..=b'u').contains(&b) {
                        return None;
                    }
                    *value = if strict {
                        value.checked_mul(85)?.checked_add(u32::from(b - b'!'))?
                    } else {
                        value.wrapping_mul(85).wrapping_add(u32::from(b - b'!'))
                    };
                    *digits += 1;
                    if *digits == 5 {
                        out.extend_from_slice(&value.to_be_bytes());
                        *digits = 0;
                        *value = 0;
                    }
                }
                Self::Run { literal, repeat } => {
                    if *literal > 0 {
                        out.push(b);
                        *literal -= 1;
                    } else if *repeat > 0 {
                        out.resize(out.len() + *repeat, b);
                        *repeat = 0;
                    } else if b == 128 {
                        return Some((n, true));
                    } else if b < 128 {
                        *literal = usize::from(b) + 1;
                    } else {
                        *repeat = 257 - usize::from(b);
                    }
                }
                Self::Lzw {
                    table,
                    bits,
                    len,
                    previous,
                } => {
                    *bits = (*bits << 8) | u32::from(b);
                    *len += 8;
                    let width = table.code_length();
                    if *len < width {
                        continue;
                    }
                    *len -= width;
                    let code = ((*bits >> *len) & ((1 << width) - 1)) as usize;
                    match code {
                        256 => {
                            table.clear();
                            *previous = None;
                        }
                        257 => return Some((n, true)),
                        _ => {
                            let first = if code == table.size() {
                                *table.get((*previous)?)?.first()?
                            } else {
                                *table.get(code)?.first()?
                            };
                            if let Some(prev) = *previous {
                                table.register(prev, first);
                            }
                            out.extend_from_slice(table.get(code)?);
                            *previous = Some(code);
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        let ended = terminated || eof && n == data.len();
        if ended {
            match self {
                Self::Hex(high) => {
                    if let Some(v) = high.take() {
                        out.push(v << 4);
                    }
                }
                Self::Base85 { .. } if strict && !terminated => return None,
                Self::Base85 { digits: 1, .. } | Self::Run { .. } if strict => {
                    return None;
                }
                Self::Base85 { value, digits, .. } if *digits > 1 => {
                    for _ in *digits..5 {
                        *value = if strict {
                            value.checked_mul(85)?.checked_add(84)?
                        } else {
                            value.wrapping_mul(85).wrapping_add(84)
                        };
                    }
                    out.extend_from_slice(&value.to_be_bytes()[..usize::from(*digits) - 1]);
                }
                _ => {}
            }
        }
        Some((n, ended))
    }
}

fn zlib_header(bytes: &[u8]) -> bool {
    matches!(bytes, [a, b] if a & 15 == 8 && a >> 4 <= 7 && u16::from_be_bytes([*a, *b]).is_multiple_of(31))
}

#[cfg(feature = "unsafe")]
// zlib-rs owns a 32 KiB window, its decode tables and SIMD alignment padding.
const INFLATER_BYTES: usize = 48 * 1024;
#[cfg(not(feature = "unsafe"))]
const INFLATER_BYTES: usize = size_of::<InflateState>();

#[derive(Default)]
struct Zlib {
    state: DecompressorOxide,
    window: Vec<u8>,
    position: usize,
    header: Vec<u8>,
    checksum: simd_adler32::Adler32,
    trailer: Vec<u8>,
    blocks_done: bool,
    block_boundary: bool,
    damaged: bool,
}

impl Zlib {
    fn step(
        &mut self,
        data: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<(usize, bool)>, DecodeFailure> {
        use miniz_oxide::inflate::{
            TINFLStatus,
            core::{
                decompress,
                inflate_flags::{TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY},
            },
        };
        if self.header.len() < 2 {
            let n = (2 - self.header.len()).min(data.len());
            self.header.extend_from_slice(&data[..n]);
            if self.header.len() == 2 && (!zlib_header(&self.header) || self.header[1] & 32 != 0)
                || n == 0 && eof
            {
                return Ok(None);
            }
            return Ok(Some((n, false)));
        }
        if self.blocks_done {
            if data.len() > 4 - self.trailer.len() {
                return Ok(None);
            }
            self.trailer.extend_from_slice(data);
            if eof {
                self.damaged = self.trailer != self.checksum.finish().to_be_bytes();
            }
            return Ok(Some((data.len(), eof)));
        }
        if eof && data.is_empty() && self.block_boundary {
            self.damaged = true;
            return Ok(Some((0, true)));
        }
        if self.window.is_empty() {
            self.window
                .try_reserve_exact(TINFL_LZ_DICT_SIZE)
                .map_err(|_| DecodeFailure::Budget)?;
            self.window.resize(TINFL_LZ_DICT_SIZE, 0);
        }
        let flags =
            TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY | if eof { 0 } else { TINFL_FLAG_HAS_MORE_INPUT };
        let (status, used, made) = decompress(
            &mut self.state,
            data,
            &mut self.window,
            self.position,
            flags,
        );
        let decoded = &self.window[self.position..self.position + made];
        self.checksum.write(decoded);
        out.try_reserve_exact(made)
            .map_err(|_| DecodeFailure::Budget)?;
        out.extend_from_slice(decoded);
        self.position = (self.position + made) % TINFL_LZ_DICT_SIZE;
        self.block_boundary = false;
        match status {
            TINFLStatus::BlockBoundary => {
                self.block_boundary = self
                    .state
                    .block_boundary_state()
                    .is_some_and(|s| s.num_bits == 0);
            }
            TINFLStatus::NeedsMoreInput if used != 0 => (),
            TINFLStatus::HasMoreOutput if made != 0 => (),
            TINFLStatus::Done => self.blocks_done = true,
            _ => return Ok(None),
        }
        Ok(Some((used, false)))
    }
}

struct Inflater {
    #[cfg(feature = "unsafe")]
    inner: zlib_rs::Inflate,
    #[cfg(not(feature = "unsafe"))]
    inner: Box<InflateState>,
}
impl Inflater {
    fn new(wrapped: bool) -> Self {
        Self {
            #[cfg(feature = "unsafe")]
            inner: zlib_rs::Inflate::new(wrapped, 15),
            #[cfg(not(feature = "unsafe"))]
            inner: InflateState::new_boxed(if wrapped {
                DataFormat::Zlib
            } else {
                DataFormat::Raw
            }),
        }
    }

    fn step(
        &mut self,
        input: &[u8],
        eof: bool,
        strict: bool,
        out: &mut Vec<u8>,
    ) -> Option<(usize, bool)> {
        out.resize(BLOCK, 0);
        #[cfg(feature = "unsafe")]
        let (used, made, done) = {
            let before = (self.inner.total_in(), self.inner.total_out());
            let result = self
                .inner
                .decompress(input, out, zlib_rs::InflateFlush::NoFlush)
                .ok()?;
            (
                (self.inner.total_in() - before.0) as usize,
                (self.inner.total_out() - before.1) as usize,
                result == zlib_rs::Status::StreamEnd,
            )
        };
        #[cfg(not(feature = "unsafe"))]
        let (used, made, done) = {
            let r = inflate(&mut self.inner, input, out, MZFlush::None);
            let done = match r.status {
                Ok(MZStatus::StreamEnd) => true,
                Ok(_) | Err(MZError::Buf) => false,
                _ => return None,
            };
            (r.bytes_consumed, r.bytes_written, done)
        };
        out.truncate(made);
        if !done && used == 0 && made == 0 && (!eof || strict) {
            return None;
        }
        Some((used, done || eof && used == 0 && made == 0))
    }
}

impl Predict {
    fn step(
        &mut self,
        data: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
        framing: bool,
    ) -> Option<(usize, bool)> {
        let mut n = 0;
        if !self.layout.tiff && self.filter.is_none() && !data.is_empty() {
            if framing && RowFilter::from_u8(data[0]).is_none() {
                return None;
            }
            self.filter = Some(data[0]);
            n = 1;
        }
        let take = (self.layout.width - self.row.len()).min(data.len() - n);
        self.row.extend_from_slice(&data[n..n + take]);
        n += take;
        let end = eof && n == data.len();
        if framing
            && end
            && self.row.len() != self.layout.width
            && (!self.row.is_empty() || self.filter.is_some())
        {
            return None;
        }
        if self.row.len() == self.layout.width || end && !self.row.is_empty() {
            if self.layout.tiff {
                if self.layout.bpc == 16 && self.row.len() % 2 == 1 {
                    let missing = self.previous.get(self.row.len()).copied().unwrap_or(0);
                    self.row.push(missing);
                    predictor::tiff_row(
                        &mut self.row,
                        self.layout.colors,
                        self.layout.bpc,
                        self.layout.columns,
                    );
                    self.row.pop();
                } else if self.layout.bpc == 16 {
                    self.previous.clone_from(&self.row);
                    predictor::tiff_row(
                        &mut self.row,
                        self.layout.colors,
                        self.layout.bpc,
                        self.layout.columns,
                    );
                } else {
                    predictor::tiff_row(
                        &mut self.row,
                        self.layout.colors,
                        self.layout.bpc,
                        self.layout.columns,
                    );
                }
            } else if let Some(filter) = self.filter.take().and_then(RowFilter::from_u8) {
                unfilter_row(
                    filter,
                    self.layout.bytes_per_pixel(),
                    &self.previous,
                    &mut self.row,
                );
            }
            out.extend_from_slice(&self.row);
            if !self.layout.tiff {
                core::mem::swap(&mut self.row, &mut self.previous);
            }
            self.row.clear();
        }
        Some((n, end))
    }
}
