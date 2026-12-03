use super::{DecodeFailure, Dict, ImageDecodeParams, read_complete};
use alloc::borrow::Cow;
use alloc::vec::Vec;

struct Layout {
    scan: usize,
    intervals: usize,
    interval_height: u16,
    sof: usize,
}

fn segments(data: &[u8]) -> impl Iterator<Item = (usize, u8, &[u8])> {
    let mut at = 2_usize;
    core::iter::from_fn(move || {
        let start = at;
        let &[0xff, marker, hi, lo] = data.get(at..at.checked_add(4)?)? else {
            return None;
        };
        let end = at.checked_add(2 + usize::from(u16::from_be_bytes([hi, lo])))?;
        let body = data.get(at + 4..end)?;
        at = end;
        Some((start, marker, body))
    })
}

pub(super) fn restart_interval(data: &[u8]) -> Option<u16> {
    data.strip_prefix(&[0xff, 0xd8])?;
    let mut interval = 0;
    for (_, marker, body) in segments(data) {
        match marker {
            0xdd => interval = u16::from_be_bytes(body.try_into().ok()?),
            0xda => return Some(interval),
            0xc0 | 0xc4 | 0xdb | 0xe0..=0xef | 0xfe => {}
            _ => return None,
        }
    }
    None
}

fn layout(data: &[u8], params: &ImageDecodeParams) -> Option<Layout> {
    if !data.starts_with(&[255, 216]) {
        return None;
    }
    let mut frame = None;
    let mut restart = None;
    let mut table_bytes = 0;
    for (at, marker, body) in segments(data) {
        match marker {
            0xc0 if frame.is_none() => {
                let &[8, h0, h1, w0, w1, n, ..] = body else {
                    return None;
                };
                let height = u16::from_be_bytes([h0, h1]);
                let width = u16::from_be_bytes([w0, w1]);
                if (u32::from(width), u32::from(height)) != (params.width, params.height)
                    || width == 0
                    || height == 0
                    || body.len() != 6 + 3 * usize::from(n)
                {
                    return None;
                }
                let factors = || body[6..].as_chunks::<3>().0.iter().map(|c| c[1]);
                let h = factors().map(|f| f >> 4).max()?;
                let v = factors().map(|f| f & 15).max()?;
                if !matches!(h, 1..=4) || !matches!(v, 1..=4) {
                    return None;
                }
                frame = Some((
                    at,
                    width.div_ceil(8 * u16::from(h)),
                    8 * u16::from(v),
                    height,
                    n,
                ));
            }
            0xdd if restart.is_none() => restart = Some(u16::from_be_bytes(body.try_into().ok()?)),
            0xc4 | 0xdb => {
                table_bytes += body.len();
                // A baseline scan needs at most eight Huffman and four quantization tables.
                if table_bytes > 8 * (17 + 256) + 4 * (1 + 128) {
                    return None;
                }
            }
            0xe2 if body.starts_with(b"MPF\0") => return None,
            0xe0..=0xef | 0xfe => {}
            0xda => {
                let (sof, columns, mcu_height, height, components) = frame?;
                if body.first() != Some(&components) || !restart?.is_multiple_of(columns) {
                    return None;
                }
                let rows = restart? / columns;
                if rows == 0 || !height.div_ceil(mcu_height).is_multiple_of(rows) {
                    return None;
                }
                let interval_height = rows.checked_mul(mcu_height)?;
                return Some(Layout {
                    scan: at + 4 + body.len(),
                    intervals: usize::from(height.div_ceil(interval_height)),
                    interval_height,
                    sof,
                });
            }
            _ => return None,
        }
    }
    None
}

fn intervals(data: &[u8], start: usize) -> impl Iterator<Item = (usize, u8, &[u8])> {
    let mut at = start;
    core::iter::from_fn(move || {
        let begin = at;
        while let Some(&v) = data.get(at) {
            at += 1;
            if v != 255 {
                continue;
            }
            let end = at - 1;
            while data.get(at) == Some(&255) {
                at += 1;
            }
            let marker = *data.get(at)?;
            at += 1;
            if marker == 0 {
                continue;
            }
            return Some((end, marker, &data[begin..end]));
        }
        None
    })
}

pub(crate) fn verified_frame<'a>(
    data: &'a [u8],
    options: &Dict<'_>,
    params: &ImageDecodeParams,
    fits: &dyn Fn(usize) -> bool,
) -> Result<(Cow<'a, [u8]>, usize), DecodeFailure> {
    let data = super::pdf_jpeg_bytes(data);
    let original = || Ok((Cow::Borrowed(data), 0));
    let Some(layout) = layout(data, params) else {
        return original();
    };
    let mut count = 0_usize;
    let mut cut = None;
    let mut tail = None;
    for (at, marker, entropy) in intervals(data, layout.scan) {
        if marker == 0xd9 {
            if count < layout.intervals || at + 2 != data.len() {
                return original();
            }
            if count == layout.intervals && entropy.is_empty() {
                return original();
            }
            tail = Some((at, !entropy.is_empty()));
            break;
        }
        if !(0xd0..=0xd7).contains(&marker) {
            return original();
        }
        if marker != 0xd0 + (count % 8) as u8 || entropy.is_empty() {
            return Err(DecodeFailure::ImageDecode);
        }
        count += 1;
        if count == layout.intervals {
            cut = Some(at);
        }
    }
    let (Some(cut), Some((tail, final_interval))) = (cut, tail) else {
        return original();
    };
    let mut candidate = Vec::new();
    let mut corrections = Vec::<(usize, u8)>::new();
    let correction_bytes = core::cell::Cell::new(0_usize);
    let append = |buffer: &mut Vec<u8>, bytes: &[u8]| {
        super::super::reserve_with_budget(buffer, bytes.len(), |n| {
            fits(n.saturating_add(correction_bytes.get()))
        })?;
        buffer.extend_from_slice(bytes);
        Ok::<_, DecodeFailure>(())
    };
    append(&mut candidate, &[255, 216])?;
    for (at, marker, body) in segments(data) {
        if !matches!(marker, 0xe0..=0xef | 0xfe) {
            let start = candidate.len();
            append(&mut candidate, &data[at..at + 4 + body.len()])?;
            if at == layout.sof {
                candidate[start + 5..start + 7]
                    .copy_from_slice(&layout.interval_height.to_be_bytes());
            }
        }
        if marker == 0xda {
            break;
        }
    }
    let prefix = candidate.len();
    let interval_params = ImageDecodeParams {
        height: layout.interval_height.into(),
        ..params.clone()
    };

    for (end, marker, entropy) in intervals(data, layout.scan) {
        if !entropy.is_empty() {
            candidate.truncate(prefix);
            append(&mut candidate, entropy)?;
            append(&mut candidate, &[255, 217])?;
            let validate = |slice: &[u8], held: usize| {
                read_complete(
                    slice,
                    options,
                    &interval_params,
                    Some((1, 1)),
                    &|n| fits(n.saturating_add(held)),
                    &mut |_| {},
                )
            };
            let held = candidate.capacity().saturating_add(correction_bytes.get());
            match validate(&candidate, held) {
                Err(DecodeFailure::JpegZeroPadding(bits)) => {
                    let byte = candidate.len() - 3;
                    let corrected = candidate[byte] | ((1 << bits) - 1);
                    candidate.truncate(byte);
                    append(&mut candidate, &[corrected])?;
                    if corrected == 255 {
                        append(&mut candidate, &[0])?;
                    }
                    append(&mut candidate, &[255, 217])?;
                    validate(
                        &candidate,
                        candidate.capacity().saturating_add(correction_bytes.get()),
                    )?;
                    if end <= cut {
                        super::super::reserve_with_budget(&mut corrections, 1, |n| {
                            fits(n.saturating_add(candidate.capacity()))
                        })?;
                        correction_bytes.set(corrections.capacity() * size_of::<(usize, u8)>());
                        corrections.push((end - 1, corrected));
                    }
                }
                result => result?,
            }
        }
        if marker == 0xd9 {
            break;
        }
    }
    drop(candidate);
    let mut frame = Vec::new();
    let held = correction_bytes.get();
    let required = cut
        .checked_add(data.len() - tail)
        .and_then(|n| n.checked_add(corrections.iter().filter(|(_, b)| *b == 255).count()))
        .ok_or(DecodeFailure::Budget)?;
    if !fits(held.saturating_add(required)) {
        return Err(DecodeFailure::Budget);
    }
    frame
        .try_reserve_exact(required)
        .map_err(|_| DecodeFailure::Budget)?;
    let mut at = 0;
    for (offset, byte) in corrections {
        frame.extend_from_slice(&data[at..offset]);
        frame.push(byte);
        if byte == 255 {
            frame.push(0);
        }
        at = offset + 1;
    }
    frame.extend_from_slice(&data[at..cut]);
    frame.extend_from_slice(&data[tail..]);
    Ok((
        Cow::Owned(frame),
        count + usize::from(final_interval) - layout.intervals,
    ))
}
