//! Streaming JPEG decode over libjpeg (`mozjpeg-sys`, vendored, static) (D6).
//!
//! Scanline decode with DCT scaling up to 1/8 plus a strip box reduction keeps
//! memory independent of the source resolution: a 200 MP baseline file needs one
//! input buffer, one scaled output row and the (<= ~15 MB) output. The input is a
//! `Read` (never the whole file). Data running out is an error (`CorruptImage`),
//! never a zero-filled image, so a fake header costs only the bytes that exist.
//!
//! Multi-scan files (progressive) make libjpeg keep every coefficient (~3 B/px):
//! when the estimate is over the caller's budget this returns `OverBudget` and
//! the caller falls back to the DC-only path.
//!
//! The only module besides `avif.rs` allowed `unsafe` (libjpeg FFI); each block
//! carries `// SAFETY:`. libjpeg errors unwind (`extern "C-unwind"`) to the
//! `catch_unwind` in `decode`; the decompressor is destroyed by `Drop`.
#![allow(unsafe_code)]

use std::io::{ErrorKind, Read};
use std::mem::MaybeUninit;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

use mozjpeg_sys as ffi;
use photopress_domain::{PixelBuf, PortError};

use crate::jpeg_strip::{reduction_factor, ScaleTarget, StripReducer};

const INPUT_BUFFER: usize = 64 * 1024;

fn corrupt(step: &'static str) -> PortError {
    PortError::DecodeFailed { step }
}

/// Result of a decode attempt.
pub enum Outcome {
    /// Decoded pixels and the source size in stored pixels.
    Pixels(PixelBuf, (u32, u32)),
    /// Coefficient memory would exceed the budget (progressive or multi-scan).
    OverBudget,
}

/// Unwind payload for a libjpeg error (carries no data on purpose).
struct LibjpegFailure;

/// Smallest DCT scale denominator (1, 2, 4, 8) whose scaled long edge is still
/// `>= target_long_edge`; 1 when the source is not larger than the target.
pub fn pick_denominator(width: u32, height: u32, target_long_edge: u32) -> u32 {
    let long = width.max(height);
    [8u32, 4, 2]
        .into_iter()
        .find(|d| long.div_ceil(*d) >= target_long_edge)
        .unwrap_or(1)
}

/// Estimated coefficient memory of a multi-scan decode (bytes).
fn coefficient_bytes(cinfo: &ffi::jpeg_decompress_struct) -> u64 {
    let n = usize::try_from(cinfo.num_components).unwrap_or(0);
    // SAFETY: after `jpeg_read_header` `comp_info` points to `num_components`
    // initialised entries owned by the decompressor, alive for this call.
    let comps = unsafe { std::slice::from_raw_parts(cinfo.comp_info, n) };
    comps
        .iter()
        .map(|c| {
            let v = u64::try_from(c.v_samp_factor.max(1)).unwrap_or(1);
            let rows = u64::from(c.height_in_blocks).div_ceil(v) * v;
            u64::from(c.width_in_blocks) * rows * 128
        })
        .sum()
}

unsafe extern "C-unwind" fn error_exit(_cinfo: &mut ffi::jpeg_common_struct) {
    resume_unwind(Box::new(LibjpegFailure));
}

unsafe extern "C-unwind" fn emit_message(cinfo: &mut ffi::jpeg_common_struct, level: i32) {
    if level >= 0 {
        return;
    }
    // SAFETY: `err` was set to our boxed error manager before any libjpeg call.
    let code = unsafe { (*cinfo.err).msg_code };
    if code == ffi::JWRN_HIT_MARKER || code == ffi::JWRN_JPEG_EOF {
        // "Premature end of data segment": the data ran out (or is corrupt).
        resume_unwind(Box::new(LibjpegFailure));
    }
}

/// libjpeg source manager over a `Read`. `mgr` must stay the first field.
#[repr(C)]
struct Source<'a> {
    mgr: ffi::jpeg_source_mgr,
    reader: &'a mut dyn Read,
    buf: Vec<u8>,
    eof_fed: bool,
}

unsafe extern "C-unwind" fn init_source(_cinfo: &mut ffi::jpeg_decompress_struct) {}

unsafe extern "C-unwind" fn term_source(_cinfo: &mut ffi::jpeg_decompress_struct) {}

unsafe extern "C-unwind" fn fill_input_buffer(
    cinfo: &mut ffi::jpeg_decompress_struct,
) -> ffi::boolean {
    // SAFETY: `src` points at the `Source` installed by `Session::new`
    // (`#[repr(C)]`, `mgr` first), which outlives the decompressor.
    let src = unsafe { &mut *cinfo.src.cast::<Source<'_>>() };
    let n = loop {
        match src.reader.read(&mut src.buf) {
            Ok(n) => break n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => resume_unwind(Box::new(LibjpegFailure)),
        }
    };
    if n == 0 {
        // First end of input: hand libjpeg an EOI so a file that only lacks its
        // trailing marker still decodes; a second request means data ran out.
        if src.eof_fed {
            resume_unwind(Box::new(LibjpegFailure));
        }
        src.eof_fed = true;
        src.buf.clear();
        src.buf.extend_from_slice(&[0xFF, 0xD9]);
        src.mgr.bytes_in_buffer = 2;
    } else {
        src.mgr.bytes_in_buffer = n;
    }
    src.mgr.next_input_byte = src.buf.as_ptr();
    1
}

unsafe extern "C-unwind" fn skip_input_data(
    cinfo: &mut ffi::jpeg_decompress_struct,
    num_bytes: std::os::raw::c_long,
) {
    let mut left = usize::try_from(num_bytes).unwrap_or(0);
    loop {
        // SAFETY: see `fill_input_buffer`.
        let src = unsafe { &mut *cinfo.src.cast::<Source<'_>>() };
        if left <= src.mgr.bytes_in_buffer {
            src.mgr.bytes_in_buffer -= left;
            // SAFETY: `left <= bytes_in_buffer`, so the pointer stays inside `buf`.
            src.mgr.next_input_byte = unsafe { src.mgr.next_input_byte.add(left) };
            return;
        }
        left -= src.mgr.bytes_in_buffer;
        src.mgr.bytes_in_buffer = 0;
        // SAFETY: refills the buffer from the reader (may unwind on data end).
        unsafe { fill_input_buffer(cinfo) };
    }
}

/// Owns the decompressor, its error manager and source (stable addresses).
struct Session<'a> {
    cinfo: Box<ffi::jpeg_decompress_struct>,
    _err: Box<ffi::jpeg_error_mgr>,
    _src: Box<Source<'a>>,
}

impl<'a> Session<'a> {
    fn new(reader: &'a mut dyn Read) -> Self {
        // SAFETY: both libjpeg structs are plain C data for which all-zero is the
        // documented pre-init state (`jpeg_std_error` / `jpeg_CreateDecompress`
        // fill them in).
        let (mut cinfo, mut err) = unsafe {
            (
                Box::new(MaybeUninit::<ffi::jpeg_decompress_struct>::zeroed().assume_init()),
                Box::new(MaybeUninit::<ffi::jpeg_error_mgr>::zeroed().assume_init()),
            )
        };
        // SAFETY: `err` is a valid, boxed error manager that outlives `cinfo`.
        let std_err: *mut ffi::jpeg_error_mgr = unsafe { ffi::jpeg_std_error(&mut err) };
        err.error_exit = Some(error_exit);
        err.emit_message = Some(emit_message);
        cinfo.common.err = std_err;
        let mut src = Box::new(Source {
            // SAFETY: all-zero is a valid (inert) source manager; every callback
            // libjpeg uses is set below.
            mgr: unsafe { MaybeUninit::<ffi::jpeg_source_mgr>::zeroed().assume_init() },
            reader,
            buf: vec![0u8; INPUT_BUFFER],
            eof_fed: false,
        });
        src.mgr.init_source = Some(init_source);
        src.mgr.fill_input_buffer = Some(fill_input_buffer);
        src.mgr.skip_input_data = Some(skip_input_data);
        src.mgr.resync_to_restart = Some(ffi::jpeg_resync_to_restart);
        src.mgr.term_source = Some(term_source);
        // SAFETY: `cinfo` is zeroed with `err` set; the call initialises it.
        unsafe { ffi::jpeg_create_decompress(&mut *cinfo) };
        cinfo.src = std::ptr::addr_of_mut!(src.mgr);
        Session {
            cinfo,
            _err: err,
            _src: src,
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // SAFETY: the decompressor was created in `new`; destroying frees its pools.
        unsafe { ffi::jpeg_destroy_decompress(&mut self.cinfo) };
    }
}

/// Decodes `reader` (from its start) at the cheapest DCT scale with long edge
/// `>= target_long_edge`, box-reduced further only if still over the pixel budget.
/// `coef_budget` bounds the coefficient memory of multi-scan files (bytes).
pub fn decode(
    reader: &mut dyn Read,
    target: impl Into<ScaleTarget>,
    coef_budget: u64,
) -> Result<Outcome, PortError> {
    let target = target.into();
    catch_unwind(AssertUnwindSafe(|| {
        decode_inner(reader, target, coef_budget)
    }))
    .unwrap_or_else(|_| Err(corrupt("jpeg_decode")))
}

fn decode_inner(
    reader: &mut dyn Read,
    target: ScaleTarget,
    coef_budget: u64,
) -> Result<Outcome, PortError> {
    let mut session = Session::new(reader);
    let cinfo = &mut *session.cinfo;
    // SAFETY: header parse on a created decompressor with a source installed.
    let status = unsafe { ffi::jpeg_read_header(cinfo, 1) };
    if status != 1 || cinfo.image_width == 0 || cinfo.image_height == 0 {
        return Err(corrupt("jpeg_header"));
    }
    if !matches!(cinfo.num_components, 1 | 3) {
        return Err(corrupt("jpeg_unsupported_format"));
    }
    // SAFETY: header has been read.
    let multi_scan = unsafe { ffi::jpeg_has_multiple_scans(cinfo) } != 0;
    if multi_scan && coefficient_bytes(cinfo) > coef_budget {
        return Ok(Outcome::OverBudget);
    }
    let source_size = (cinfo.image_width, cinfo.image_height);
    let target_long_edge = target.long_edge_for(source_size.0, source_size.1);
    let denom = pick_denominator(cinfo.image_width, cinfo.image_height, target_long_edge);
    cinfo.out_color_space = ffi::JCS_RGB;
    cinfo.scale_num = 1;
    cinfo.scale_denom = denom;
    // SAFETY: parameters are set; this allocates the decompression buffers.
    if unsafe { ffi::jpeg_start_decompress(cinfo) } == 0 {
        return Err(corrupt("jpeg_decode"));
    }
    let (w, h) = (cinfo.output_width, cinfo.output_height);
    if w == 0 || h == 0 || cinfo.output_components != 3 {
        return Err(corrupt("jpeg_decode"));
    }
    let k = reduction_factor(w, h, target_long_edge);
    let mut reducer = StripReducer::new(w, h, k);
    let mut row = vec![0u8; usize::try_from(w).unwrap_or(0) * 3];
    while cinfo.output_scanline < h {
        let mut rows = [row.as_mut_ptr()];
        // SAFETY: `rows` holds one pointer to a buffer of `output_width * 3` bytes.
        let got = unsafe { ffi::jpeg_read_scanlines(cinfo, rows.as_mut_ptr(), 1) };
        if got != 1 {
            return Err(corrupt("jpeg_decode"));
        }
        reducer.push_row(&row);
    }
    let px = reducer.finish();
    if px.width == 0 || px.height == 0 {
        return Err(corrupt("jpeg_decode"));
    }
    Ok(Outcome::Pixels(px, source_size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denominator_matches_long_edge_rule() {
        let cases = [
            (2560, 1920, 640, 4),
            (2560, 1920, 641, 2),
            (2560, 1920, 321, 4),
            (2560, 1920, 320, 8),
            (2560, 1920, 1, 8),
            (2560, 1920, 1280, 2),
            (2560, 1920, 1281, 1),
            (2560, 1920, u32::MAX, 1),
            (480, 640, 320, 2),
        ];
        for (w, h, target, want) in cases {
            assert_eq!(pick_denominator(w, h, target), want, "{w}x{h} -> {target}");
        }
    }
}
