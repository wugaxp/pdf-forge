//! Clearing the pixels of an image under redaction regions. The image is decoded, every pixel
//! whose footprint intersects a region is set to zero (no ink for image masks), and the result is
//! written as a new image, Flate, or for a one-bit image of one component Group 4, or JBIG2 when it
//! was JBIG2, whichever is smallest; the original object is untouched (other pages may use it).
//! CCITT fax and JBIG2 images decode through `ImageBudget::decode`, but for Group 3 on
//! bytes, which PdfCraft's renderer may draw as other rows, and a JBIG2 page of other rows than the
//! image's. Images whose codec PdfCraft can't decode (DCT, JPX), and those, return `None`, and the
//! caller removes the whole image instead; that is fail-closed.

use pdfcraft_content::{Matrix, overlaps};
use pdfcraft_cos::{Dict, Document, ImageBudget, Object, Stream};

/// Most pixels an image may have to be cleared in place (larger ones are removed), or to be stored
/// again without shared `/JBIG2Globals` (see [`without_globals`]).
pub(crate) const MAX_PIXELS: u64 = pdfcraft_cos::MAX_REDACTED_IMAGE_PIXELS;

fn components(doc: &Document, s: &Stream) -> Option<usize> {
    let cs = doc.resolve(s.dict.get(b"ColorSpace")?);
    let cs = &*cs;
    let name = match cs {
        Object::Name(n) => n.as_slice(),
        Object::Array(a) => a.first()?.as_name()?,
        _ => return None,
    };
    Some(match name {
        b"DeviceGray" | b"G" | b"CalGray" | b"Indexed" | b"I" | b"Separation" => 1,
        b"DeviceRGB" | b"RGB" | b"CalRGB" | b"Lab" => 3,
        b"DeviceCMYK" | b"CMYK" => 4,
        b"ICCBased" => {
            // /N lives in the ICC profile stream, and shall be 1, 3 or 4 (ISO 32000-2 §8.6.5.5).
            match &*doc.resolve(cs.as_array()?.get(1)?) {
                Object::Stream(icc) => usize::try_from(icc.dict.int(b"N")?).ok().filter(|n| matches!(n, 1 | 3 | 4))?,
                _ => return None,
            }
        }
        _ => return None,
    })
}

/// `Ok(Some(copy))` with the covered pixels cleared, `Ok(None)` when no pixel intersects,
/// `Err(())` when the image can't be cleared (the caller removes it).
#[allow(clippy::result_unit_err)]
pub(crate) fn clear(doc: &Document, s: &Stream, ctm: &Matrix, rects: &[[f64; 4]], budget: &mut ImageBudget) -> Result<Option<Stream>, ()> {
    decode_and_clear(doc, s, ctm, rects, budget).ok_or(())
}

fn decode_and_clear(doc: &Document, s: &Stream, ctm: &Matrix, rects: &[[f64; 4]], budget: &mut ImageBudget) -> Option<Option<Stream>> {
    // Separate masks can retain the original image data.
    if s.dict.contains(b"SMask") || s.dict.contains(b"Mask") {
        return None;
    }
    let supported = |n: &[u8]| {
        matches!(
            n,
            b"FlateDecode" | b"Fl" | b"LZWDecode" | b"LZW" | b"ASCII85Decode" | b"A85" | b"ASCIIHexDecode" | b"AHx" | b"RunLengthDecode" | b"RL"
        )
    };
    // A CCITT fax or JBIG2 image (its last filter) decodes through `ImageBudget::decode`,
    // after the filters before it, so a scan stored as Group 4 or JBIG2 is cleared like any other
    // image.
    let fax = |f: &Object| f.as_name().is_some_and(|n| matches!(n, b"CCITTFaxDecode" | b"CCF"));
    let jbig2 = |f: &Object| f.as_name() == Some(b"JBIG2Decode".as_slice());
    let readable = |f: &Object| f.as_name().is_some_and(supported);
    // `/Crypt` was undone when the object was loaded (ISO 32000-2 §7.4.10), and decoding leaves it
    // out wherever it stands.
    let crypt = |f: &Object| f.as_name() == Some(b"Crypt".as_slice());
    let (ok, is_fax, is_jbig2) = match s.dict.get(b"Filter") {
        None => (true, false, false),
        Some(f @ Object::Name(_)) => (readable(f) || crypt(f) || fax(f) || jbig2(f), fax(f), jbig2(f)),
        Some(Object::Array(a)) => {
            let chain: Vec<&Object> = a.iter().filter(|f| !crypt(f)).collect();
            match chain.split_last() {
                Some((last, before)) if fax(last) || jbig2(last) => (before.iter().all(|f| readable(f)), fax(last), jbig2(last)),
                _ => (chain.iter().all(|f| readable(f)), false, false),
            }
        }
        _ => (false, false, false),
    };
    if !ok {
        return None;
    }
    // Group 3 on bytes is removed whole for now. The decoder reads it by its end-of-line codes
    // when the data starts with one, but PdfCraft's renderer draws such rows (the fill ending
    // each code on a byte) as other rows, so the pixels a mark covers on screen needn't be the
    // ones cleared.
    if is_fax && doc.fax_params(s).is_none_or(|p| p.k >= 0 && p.encoded_byte_align) {
        return None;
    }
    let (w, h) = (s.dict.int(b"Width")?, s.dict.int(b"Height")?);
    if w <= 0 || h <= 0 || (w as u64) * (h as u64) > MAX_PIXELS {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let mask = matches!(s.dict.get(b"ImageMask"), Some(Object::Bool(true)));
    let (ncomp, bpc) = if mask { (1, 1) } else { (components(doc, s)?, s.dict.int(b"BitsPerComponent")? as usize) };
    // JBIG2 codes one-bit images of one component (ISO 32000-2 §7.4.7).
    if !matches!(bpc, 1 | 2 | 4 | 8 | 16) || (is_jbig2 && (ncomp, bpc) != (1, 1)) {
        return None;
    }
    // Every size comes from the file: multiply checked, so an overflowing product refuses the image
    // instead of sizing the writes below.
    let bits_per_pixel = ncomp.checked_mul(bpc)?;
    let row = w.checked_mul(bits_per_pixel)?.div_ceil(8);
    let bytes = row.checked_mul(h)?;
    let row_bits = row.checked_mul(8)?;
    bytes.checked_mul(8)?;
    // Decode no further than the raster can need: a filter stage may legitimately produce up to
    // three bytes for each of it and a PNG predictor's byte per row (ASCIIHex text under Flate,
    // two digits a byte broken into lines or spaced), as the optimizer allows. A fax image's
    // code, which the filters before its decoder produce, takes at most about a byte per pixel
    // plus each row's end. Data past that can only be a decompression bomb; the image is then
    // removed whole.
    let allowance = if is_fax {
        w.checked_mul(h)?.checked_add(h.checked_mul(4)?)?.checked_add(4096)?
    } else {
        bytes.checked_add(h)?.checked_mul(3)?.checked_add(4096)?
    };
    // Through the document, which reads `/DecodeParms` given by reference (`Stream::decoded*`
    // alone would skip such a predictor, and the cleared bytes would then miss the covered pixels),
    // and refuses a JBIG2 page of another size than the image: the renderer draws the whole page
    // into the image, so the rows cleared wouldn't be the ones a mark covers on screen.
    let mut data = budget.decode(doc, s, allowance).ok()?;
    if data.len() < bytes {
        return None;
    }
    data.truncate(bytes);
    // Image masks: a sample of 0 paints unless /Decode is [1 0]; cleared samples must not paint.
    let clear_bit = if mask {
        // The array, and its first number, given by reference too.
        let decode = s.dict.get(b"Decode").map(|d| doc.resolve(d));
        let first = decode.as_deref().and_then(Object::as_array).and_then(|d| d.first()).map(|v| doc.resolve(v));
        let inverted = first.as_deref().and_then(Object::as_f64) == Some(1.0);
        !inverted
    } else {
        false
    };
    let mut cleared = 0usize;
    // The overlapping columns of a row are one run per region: every pixel box moves
    // monotonically with the column. Regions' runs are merged, and whole bytes of them are
    // filled at once; only the two edges of a run are bit by bit.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for j in 0..h {
        // Image space has its origin at the bottom left; row 0 is at the top.
        let v0 = 1.0 - (j + 1) as f64 / h as f64;
        let v1 = 1.0 - j as f64 / h as f64;
        let row_box = ctm.bbox([0.0, v0, 1.0, v1]);
        if !rects.iter().any(|r| overlaps(*r, row_box, 0.0)) {
            continue;
        }
        spans.clear();
        for r in rects {
            if let Some(span) = covered_columns(ctm, *r, v0, v1, w) {
                spans.push(span);
            }
        }
        if spans.is_empty() {
            continue;
        }
        spans.sort_unstable();
        let (mut lo, mut hi) = spans[0];
        for span in spans.iter().copied().skip(1) {
            if span.0 <= hi + 1 {
                hi = hi.max(span.1);
                continue;
            }
            cleared += hi - lo + 1;
            clear_columns(&mut data, j * row_bits + lo * bits_per_pixel, j * row_bits + (hi + 1) * bits_per_pixel, clear_bit)?;
            (lo, hi) = span;
        }
        cleared += hi - lo + 1;
        clear_columns(&mut data, j * row_bits + lo * bits_per_pixel, j * row_bits + (hi + 1) * bits_per_pixel, clear_bit)?;
    }
    if cleared == 0 {
        return Some(None);
    }
    let mut dict = s.dict.clone();
    dict.remove(b"Length");
    dict.remove(b"DecodeParms");
    dict.remove(b"Alternates");
    Some(Some(smallest(dict, &data, w, h, ncomp == 1 && bpc == 1, is_jbig2)))
}

/// The cleared samples `data` of a `w` × `h` image as a stream with `dict`: Flate, or, for one bit
/// of one component (`bilevel`, a scan as a rule, which Flate stores several times larger), CCITT
/// Group 4, or JBIG2 when the image was JBIG2 (`jbig2`; JBIG2 is PDF 1.4, which such a file already
/// is), whichever is smallest as stored, dictionary included (a tiny image can lose by Group 4's
/// parameters). Both decode to `data`, cleared before it is coded, so nothing of the original's
/// code is carried over; Group 4 or JBIG2 that can't code the rows (too wide) is left out.
fn smallest(dict: Dict, data: &[u8], w: usize, h: usize, bilevel: bool, jbig2: bool) -> Stream {
    let flate = Stream::flate(dict.clone(), data);
    let Some((columns, rows)) = u32::try_from(w).ok().zip(u32::try_from(h).ok()).filter(|_| bilevel) else { return flate };
    let g4 = pdfcraft_filters::encode_g4(data, columns, rows).ok().map(|coded| {
        let mut dict = dict.clone();
        let mut parms = Dict::new();
        parms.set(b"K".to_vec(), Object::Int(-1));
        parms.set(b"Columns".to_vec(), Object::Int(i64::from(columns)));
        parms.set(b"Rows".to_vec(), Object::Int(i64::from(rows)));
        dict.set(b"Filter".to_vec(), Object::name("CCITTFaxDecode"));
        dict.set(b"DecodeParms".to_vec(), Object::Dict(parms));
        Stream::from_raw(dict, coded)
    });
    let jbig = jbig2.then(|| pdfcraft_filters::encode_jbig2(data, columns, rows).ok()).flatten().map(|coded| {
        let mut dict = dict.clone();
        dict.set(b"Filter".to_vec(), Object::name("JBIG2Decode"));
        Stream::from_raw(dict, coded)
    });
    [g4, jbig].into_iter().flatten().fold(flate, |best, s| if stored_len(&s) < stored_len(&best) { s } else { best })
}

/// The bytes stream `s` takes in a file: its data and its dictionary as written.
fn stored_len(s: &Stream) -> usize {
    let mut dict = Vec::new();
    pdfcraft_cos::serialize(&Object::Dict(s.dict.clone()), &mut dict);
    dict.len().saturating_add(s.raw.len())
}

/// JBIG2 image `s` stored again without its `/JBIG2Globals`: decoded through them, as it is drawn,
/// and written as the same samples, Flate, Group 4 or JBIG2 coded alone, whichever is smallest
/// (`smallest`), its other entries kept. `None` when it can't be decoded for certain (too large,
/// past what is left of `budget`, data that doesn't decode, a JBIG2 page of another size than the
/// image, or not a one-bit image of one component). Redaction does this to every image that
/// shares a redacted image's globals, since their symbol dictionary holds the shapes of marks drawn
/// under the area too.
pub(crate) fn without_globals(doc: &Document, s: &Stream, budget: &mut ImageBudget) -> Option<Stream> {
    let (w, h) = (s.dict.int(b"Width")?, s.dict.int(b"Height")?);
    if w <= 0 || h <= 0 || (w as u64) * (h as u64) > MAX_PIXELS {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let mask = matches!(s.dict.get(b"ImageMask"), Some(Object::Bool(true)));
    // JBIG2 codes one-bit images of one component (ISO 32000-2 §7.4.7).
    if !mask && (components(doc, s)?, s.dict.int(b"BitsPerComponent")?) != (1, 1) {
        return None;
    }
    let bytes = w.div_ceil(8).checked_mul(h)?;
    // As for `clear`: the filters before the JBIG2 decoder may give up to three bytes for each one
    // of the raster and a byte a row.
    let allowance = bytes.checked_add(h)?.checked_mul(3)?.checked_add(4096)?;
    let mut data = budget.decode(doc, s, allowance).ok()?;
    if data.len() < bytes {
        return None;
    }
    data.truncate(bytes);
    let mut dict = s.dict.clone();
    dict.remove(b"Length");
    // The globals are named in the parameters; the copy is coded alone, as `clear`'s are.
    dict.remove(b"DecodeParms");
    dict.remove(b"Alternates");
    Some(smallest(dict, &data, w, h, true, true))
}

/// The first and last column of a row whose pixel box overlaps `r`, or `None` when no pixel
/// does. The box of a pixel moves monotonically with the column, so the columns passing the
/// exact per-pixel test form one run: found from that test's four comparisons without ever
/// transforming a pixel twice.
fn covered_columns(ctm: &Matrix, r: [f64; 4], v0: f64, v1: f64, w: usize) -> Option<(usize, usize)> {
    // A region with no width or height never overlaps (the test is strict), and a transform
    // that maps every pixel box onto a line or point never does either.
    let [a, b, c, d, _, _] = ctm.0;
    if !(r[0] < r[2] && r[1] < r[3]) || (a == 0.0 && c == 0.0) || (b == 0.0 && d == 0.0) {
        return None;
    }
    let pixel_box = |i: usize| ctm.bbox([i as f64 / w as f64, v0, (i + 1) as f64 / w as f64, v1]);
    let (mut lo, mut hi) = (0, w.checked_sub(1)?);
    for run in [
        true_run(|i| pixel_box(i)[2] > r[0], w),
        true_run(|i| pixel_box(i)[0] < r[2], w),
        true_run(|i| pixel_box(i)[3] > r[1], w),
        true_run(|i| pixel_box(i)[1] < r[3], w),
    ] {
        let (first, last) = run?;
        lo = lo.max(first);
        hi = hi.min(last);
    }
    (lo <= hi).then_some((lo, hi))
}

/// The columns where the monotone predicate `p` holds, which is one run of them (the pixel box
/// comparisons it stands for only move one way with the column).
fn true_run(p: impl Fn(usize) -> bool, w: usize) -> Option<(usize, usize)> {
    if p(0) {
        if p(w - 1) {
            return Some((0, w - 1));
        }
        // True first, then false: find where it turns.
        let (mut lo, mut hi) = (0, w - 1);
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            if p(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Some((0, lo))
    } else {
        if !p(w - 1) {
            return None;
        }
        // False first, then true: find where it turns.
        let (mut lo, mut hi) = (0, w - 1);
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            if p(mid) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Some((hi, w - 1))
    }
}

/// Set (an inverted mask's cleared sample) or clear every bit in `[start, end)`, whole bytes at
/// a time where a byte is covered. `bytes * 8` fits and every index is below it, so this
/// arithmetic can't overflow; a byte outside the data refuses the image.
fn clear_columns(data: &mut [u8], start: usize, end: usize, set: bool) -> Option<()> {
    let mut bit = start;
    // A partial first byte is the only one bit by bit, up to the last whole byte.
    if !bit.is_multiple_of(8) {
        let take = (8 - bit % 8).min(end - bit);
        for b in bit..bit + take {
            let (byte, shift) = (b / 8, 7 - b % 8);
            let v = data.get_mut(byte)?;
            if set {
                *v |= 1 << shift;
            } else {
                *v &= !(1 << shift);
            }
        }
        bit += take;
    }
    let whole = (end - bit) / 8 * 8;
    if whole > 0 {
        data.get_mut(bit / 8..(bit + whole) / 8)?.fill(if set { 0xFF } else { 0x00 });
        bit += whole;
    }
    for b in bit..end {
        let (byte, shift) = (b / 8, 7 - b % 8);
        let v = data.get_mut(byte)?;
        if set {
            *v |= 1 << shift;
        } else {
            *v &= !(1 << shift);
        }
    }
    Some(())
}
