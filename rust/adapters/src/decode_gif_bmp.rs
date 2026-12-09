//! GIF (first frame) and BMP/WBMP decode. GIF via the
//! `gif` crate, read one scanline at a time with `fill_buffer` (never the
//! deinterlacing whole-frame path) and streamed into `row_scaler`, mapping
//! GIF's four-pass interlace order onto real row indices. BMP/WBMP use a
//! small own reader: one row read from the stream at a time (seek to the
//! pixel offset, no whole-file buffering).
//!
//! WBMP is not sniffed by `crate::core::sniff` yet, so `decode_bmp` only
//! handles the Windows/OS2 BMP family; a WBMP signature would need a sniffer
//! change first (out of scope here).

use std::io::SeekFrom;
use std::num::NonZeroU64;

use gif::{ColorOutput, DecodeOptions, MemoryLimit};
use photopress_core::ports::{FramedDecode, ReadSeek};
use photopress_domain::{CaptureExif, ErrorCode, Orientation, OutputFrame, PortError};

use crate::row_scaler::{RowFormat, RowScaler};

fn corrupt(step: &'static str) -> PortError {
    PortError::Domain {
        code: ErrorCode::CorruptImage,
        step,
    }
}

fn unsupported(step: &'static str) -> PortError {
    PortError::UnsupportedFormat { step }
}

// ---------------------------------------------------------------------------
// GIF
// ---------------------------------------------------------------------------

/// GIF's four-pass interlace order (start row, row step), in bitstream order.
const INTERLACE_PASSES: [(u32, u32); 4] = [(0, 8), (4, 8), (2, 4), (1, 2)];

/// Row indices (within the frame, `0..height`) in the order the bitstream
/// produces them: identity when not interlaced, the four-pass order otherwise.
fn gif_row_order(height: u32, interlaced: bool) -> Vec<u32> {
    if !interlaced {
        return (0..height).collect();
    }
    let mut rows = Vec::new();
    for (start, step) in INTERLACE_PASSES {
        let mut y = start;
        while y < height {
            rows.push(y);
            y += step;
        }
    }
    rows
}

/// Builds one full-logical-width RGBA row: `line` (the decoded frame-local
/// scanline, `frame_w * 4` bytes) placed at `left`, white (opaque) elsewhere.
fn gif_padded_row(
    logical_w: u32,
    left: u32,
    frame_w: u32,
    line: &[u8],
) -> Result<Vec<u8>, PortError> {
    let logical_w = usize::try_from(logical_w).map_err(|_| corrupt("gif_dims"))?;
    let left = usize::try_from(left).map_err(|_| corrupt("gif_dims"))?;
    let frame_w = usize::try_from(frame_w).map_err(|_| corrupt("gif_dims"))?;
    if line.len() != frame_w.checked_mul(4).ok_or(corrupt("gif_overflow"))? {
        return Err(corrupt("gif_row_len"));
    }
    let mut row = vec![0xFFu8; logical_w.checked_mul(4).ok_or(corrupt("gif_overflow"))?];
    let start = left.checked_mul(4).ok_or(corrupt("gif_overflow"))?;
    let end = start
        .checked_add(line.len())
        .ok_or(corrupt("gif_overflow"))?;
    let dst = row.get_mut(start..end).ok_or(corrupt("gif_frame_rect"))?;
    dst.copy_from_slice(line);
    Ok(row)
}

pub(crate) fn decode_gif(
    source: &mut dyn ReadSeek,
    frame: &OutputFrame,
) -> Result<FramedDecode, PortError> {
    let mut options = DecodeOptions::new();
    options.set_color_output(ColorOutput::RGBA);
    // The streaming path below (`fill_buffer`, one scanline at a time) never needs this
    // much memory; it is only a defensive cap for the crate's internal bookkeeping.
    options.set_memory_limit(MemoryLimit::Bytes(
        NonZeroU64::new(64 * 1024 * 1024).unwrap_or(NonZeroU64::MIN),
    ));

    let mut decoder = options
        .read_info(source)
        .map_err(|_| corrupt("gif_header"))?;

    let src_w = u32::from(decoder.width());
    let src_h = u32::from(decoder.height());
    if src_w == 0 || src_h == 0 {
        return Err(corrupt("gif_dims"));
    }
    let (dst_w, dst_h) = frame.fit(src_w, src_h);

    let gif_frame = decoder
        .next_frame_info()
        .map_err(|_| corrupt("gif_frame_info"))?
        .ok_or(corrupt("gif_no_frames"))?;

    let left = u32::from(gif_frame.left);
    let top = u32::from(gif_frame.top);
    let frame_w = u32::from(gif_frame.width);
    let frame_h = u32::from(gif_frame.height);
    let interlaced = gif_frame.interlaced;
    if frame_w == 0 || frame_h == 0 {
        return Err(corrupt("gif_frame_dims"));
    }
    let right = left.checked_add(frame_w).ok_or(corrupt("gif_frame_rect"))?;
    let bottom = top.checked_add(frame_h).ok_or(corrupt("gif_frame_rect"))?;
    if right > src_w || bottom > src_h {
        return Err(corrupt("gif_frame_rect"));
    }

    let mut scaler = RowScaler::new(src_w, src_h, dst_w, dst_h)?;

    let line_len = decoder.line_length();
    if line_len == 0 || line_len % 4 != 0 {
        return Err(corrupt("gif_line_len"));
    }
    let mut line_buf = vec![0u8; line_len];

    let src_h_usize = usize::try_from(src_h).map_err(|_| corrupt("gif_dims"))?;
    let mut covered = vec![false; src_h_usize];

    for local_y in gif_row_order(frame_h, interlaced) {
        let filled = decoder
            .fill_buffer(&mut line_buf)
            .map_err(|_| corrupt("gif_row_data"))?;
        if !filled {
            return Err(corrupt("gif_truncated"));
        }
        let y = top.checked_add(local_y).ok_or(corrupt("gif_frame_rect"))?;
        let row = gif_padded_row(src_w, left, frame_w, &line_buf)?;
        scaler.push_row_at(y, &row, RowFormat::Rgba8)?;
        let slot = covered
            .get_mut(usize::try_from(y).map_err(|_| corrupt("gif_dims"))?)
            .ok_or(corrupt("gif_frame_rect"))?;
        *slot = true;
    }

    let white_row = vec![
        0xFFu8;
        usize::try_from(src_w)
            .map_err(|_| corrupt("gif_dims"))?
            .checked_mul(4)
            .ok_or(corrupt("gif_overflow"))?
    ];
    for (y, is_covered) in covered.into_iter().enumerate() {
        if !is_covered {
            let y = u32::try_from(y).map_err(|_| corrupt("gif_dims"))?;
            scaler.push_row_at(y, &white_row, RowFormat::Rgba8)?;
        }
    }

    let pixels = scaler.finish()?;
    Ok(FramedDecode {
        pixels,
        orientation: Orientation::Up,
        exif: CaptureExif::empty(),
        source_size: Some((src_w, src_h)),
    })
}

// ---------------------------------------------------------------------------
// BMP
// ---------------------------------------------------------------------------

/// Hard cap on a single row's byte length; a BMP claiming more is rejected as
/// corrupt before any row buffer is allocated (keeps "huge claimed dims" cheap).
const MAX_ROW_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
enum BmpCompression {
    Rgb,
    Bitfields,
    Rle8,
    Rle4,
}

struct BmpHeader {
    width: u32,
    height: u32,
    top_down: bool,
    bitcount: u16,
    compression: BmpCompression,
    pixel_offset: u32,
    masks: Option<(u32, u32, u32, u32)>,
    core_palette: bool,
    /// `biClrUsed`: palette entries actually stored (0 means the full `2^bitcount`).
    colors_used: u32,
    /// The DIB header's own declared length in bytes (12 for `BITMAPCOREHEADER`, 40..=256
    /// for the newer variants), used to validate `pixel_offset` against the real header
    /// size rather than an assumed minimum.
    header_size: u32,
}

fn read_u8(s: &mut dyn ReadSeek) -> Result<u8, PortError> {
    let mut b = [0u8; 1];
    s.read_exact(&mut b).map_err(|_| corrupt("bmp_truncated"))?;
    Ok(b[0])
}

fn read_u16le(s: &mut dyn ReadSeek) -> Result<u16, PortError> {
    let mut b = [0u8; 2];
    s.read_exact(&mut b).map_err(|_| corrupt("bmp_truncated"))?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32le(s: &mut dyn ReadSeek) -> Result<u32, PortError> {
    let mut b = [0u8; 4];
    s.read_exact(&mut b).map_err(|_| corrupt("bmp_truncated"))?;
    Ok(u32::from_le_bytes(b))
}

fn read_i32le(s: &mut dyn ReadSeek) -> Result<i32, PortError> {
    let mut b = [0u8; 4];
    s.read_exact(&mut b).map_err(|_| corrupt("bmp_truncated"))?;
    Ok(i32::from_le_bytes(b))
}

fn mask_bits(mask: u32) -> u32 {
    mask.count_ones()
}

fn mask_extract(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = mask_bits(mask);
    let raw = (pixel & mask) >> shift;
    let max_raw = (1u32 << bits).saturating_sub(1).max(1);
    u8::try_from((raw * 255 + max_raw / 2) / max_raw).unwrap_or(255)
}

fn parse_header(s: &mut dyn ReadSeek) -> Result<BmpHeader, PortError> {
    // BITMAPFILEHEADER (14 bytes).
    let b0 = read_u8(s)?;
    let b1 = read_u8(s)?;
    if b0 != b'B' || b1 != b'M' {
        return Err(corrupt("bmp_magic"));
    }
    let _file_size = read_u32le(s)?;
    let _reserved = read_u32le(s)?;
    let pixel_offset = read_u32le(s)?;

    let header_size = read_u32le(s)?;

    if header_size == 12 {
        // OS/2 1.x BITMAPCOREHEADER: 16-bit width/height, always BI_RGB, 3-byte palette.
        let width = u32::from(read_u16le(s)?);
        let height_raw = read_u16le(s)?;
        let planes = read_u16le(s)?;
        let bitcount = read_u16le(s)?;
        if planes != 1 {
            return Err(corrupt("bmp_planes"));
        }
        return Ok(BmpHeader {
            width,
            height: u32::from(height_raw),
            top_down: false,
            bitcount,
            compression: BmpCompression::Rgb,
            pixel_offset,
            masks: None,
            core_palette: true,
            colors_used: 0,
            header_size: 12,
        });
    }
    if !(40..=256).contains(&header_size) {
        return Err(corrupt("bmp_header_size"));
    }

    let width_i = read_i32le(s)?;
    let height_i = read_i32le(s)?;
    let planes = read_u16le(s)?;
    let bitcount = read_u16le(s)?;
    let compression_raw = read_u32le(s)?;
    let _image_size = read_u32le(s)?;
    let _xppm = read_i32le(s)?;
    let _yppm = read_i32le(s)?;
    let colors_used = read_u32le(s)?;
    let _colors_important = read_u32le(s)?;
    let mut consumed: u32 = 40;

    if planes != 1 {
        return Err(corrupt("bmp_planes"));
    }
    if width_i <= 0 {
        return Err(corrupt("bmp_dims"));
    }
    let top_down = height_i < 0;
    let height = if height_i == i32::MIN {
        return Err(corrupt("bmp_dims"));
    } else {
        height_i.unsigned_abs()
    };
    let width = u32::try_from(width_i).map_err(|_| corrupt("bmp_dims"))?;

    let compression = match compression_raw {
        0 => BmpCompression::Rgb,
        3 | 6 => BmpCompression::Bitfields,
        1 => BmpCompression::Rle8,
        2 => BmpCompression::Rle4,
        _ => return Err(unsupported("bmp_compression")),
    };

    // V2/V3/V4/V5 headers embed R/G/B(/A) masks right after the core 40 bytes, at a fixed
    // layout; V4 (108) and V5 (124) add more (gamma, ICC) we don't need.
    let mut masks = None;
    if header_size >= 52 {
        let r = read_u32le(s)?;
        let g = read_u32le(s)?;
        let b = read_u32le(s)?;
        consumed += 12;
        let a = if header_size >= 56 {
            let a = read_u32le(s)?;
            consumed += 4;
            a
        } else {
            0
        };
        masks = Some((r, g, b, a));
    } else if matches!(compression, BmpCompression::Bitfields) {
        // Plain BITMAPINFOHEADER (40 bytes) with BI_BITFIELDS (3) or BI_ALPHABITFIELDS
        // (6): the masks follow the header, three for BI_BITFIELDS, four (R, G, B, A)
        // for BI_ALPHABITFIELDS -- compression_raw keeps that distinct from header_size.
        let r = read_u32le(s)?;
        let g = read_u32le(s)?;
        let b = read_u32le(s)?;
        consumed += 12;
        let a = if compression_raw == 6 {
            let a = read_u32le(s)?;
            consumed += 4;
            a
        } else {
            0
        };
        masks = Some((r, g, b, a));
    }

    // Skip the rest of a longer header (V4 gamma/endpoints, V5 ICC) we didn't parse.
    if header_size > consumed {
        let skip = i64::from(header_size - consumed);
        s.seek(SeekFrom::Current(skip))
            .map_err(|_| corrupt("bmp_truncated"))?;
    }

    Ok(BmpHeader {
        width,
        height,
        top_down,
        bitcount,
        compression,
        pixel_offset,
        masks,
        core_palette: false,
        colors_used,
        header_size,
    })
}

fn read_palette(
    s: &mut dyn ReadSeek,
    bitcount: u16,
    core_palette: bool,
    colors_used: u32,
) -> Result<Vec<[u8; 3]>, PortError> {
    let full: usize = match bitcount {
        1 => 2,
        4 => 16,
        8 => 256,
        _ => return Ok(Vec::new()),
    };
    // A short palette (`biClrUsed` below the full size) is common; 0 or too large means full.
    let entries = match usize::try_from(colors_used) {
        Ok(n) if n > 0 && n < full => n,
        _ => full,
    };
    let entry_len: usize = if core_palette { 3 } else { 4 };
    let mut palette = Vec::with_capacity(entries);
    let mut buf = [0u8; 4];
    for _ in 0..entries {
        let slot = buf.get_mut(..entry_len).ok_or(corrupt("bmp_overflow"))?;
        s.read_exact(slot).map_err(|_| corrupt("bmp_truncated"))?;
        // Stored BGR(X); row_scaler wants RGB order per pixel, built at use site.
        let (b, g, r) = (
            *buf.first().ok_or(corrupt("bmp_overflow"))?,
            *buf.get(1).ok_or(corrupt("bmp_overflow"))?,
            *buf.get(2).ok_or(corrupt("bmp_overflow"))?,
        );
        palette.push([r, g, b]);
    }
    Ok(palette)
}

fn row_stride_bytes(width: u32, bitcount: u16) -> Result<usize, PortError> {
    let bits = u64::from(width)
        .checked_mul(u64::from(bitcount))
        .ok_or(corrupt("bmp_overflow"))?;
    let stride = (bits.checked_add(31).ok_or(corrupt("bmp_overflow"))? / 32) * 4;
    if stride > MAX_ROW_BYTES {
        return Err(corrupt("bmp_row_too_large"));
    }
    usize::try_from(stride).map_err(|_| corrupt("bmp_overflow"))
}

/// Decodes one already-read raw row (`stride` bytes, BI_RGB/BITFIELDS only; no RLE) into a
/// packed RGBA8 row of `width` pixels.
fn decode_row_pixels(
    raw: &[u8],
    width: u32,
    bitcount: u16,
    palette: &[[u8; 3]],
    masks: Option<(u32, u32, u32, u32)>,
) -> Result<Vec<u8>, PortError> {
    let w = usize::try_from(width).map_err(|_| corrupt("bmp_overflow"))?;
    let mut out = Vec::with_capacity(w.checked_mul(4).ok_or(corrupt("bmp_overflow"))?);
    match bitcount {
        1 => {
            for x in 0..w {
                let byte = raw.get(x / 8).copied().ok_or(corrupt("bmp_row_short"))?;
                let bit = (byte >> (7 - (x % 8))) & 1;
                let rgb = palette
                    .get(usize::from(bit))
                    .ok_or(corrupt("bmp_palette_index"))?;
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        4 => {
            for x in 0..w {
                let byte = raw.get(x / 2).copied().ok_or(corrupt("bmp_row_short"))?;
                let idx = if x % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                let rgb = palette
                    .get(usize::from(idx))
                    .ok_or(corrupt("bmp_palette_index"))?;
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        8 => {
            for x in 0..w {
                let idx = raw.get(x).copied().ok_or(corrupt("bmp_row_short"))?;
                let rgb = palette
                    .get(usize::from(idx))
                    .ok_or(corrupt("bmp_palette_index"))?;
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        16 => {
            let (rm, gm, bm) = match masks {
                Some((r, g, b, _)) if r != 0 || g != 0 || b != 0 => (r, g, b),
                _ => (0x7C00, 0x03E0, 0x001F),
            };
            for x in 0..w {
                let off = x.checked_mul(2).ok_or(corrupt("bmp_overflow"))?;
                let lo = raw.get(off).copied().ok_or(corrupt("bmp_row_short"))?;
                let hi = raw.get(off + 1).copied().ok_or(corrupt("bmp_row_short"))?;
                let pixel = u32::from(u16::from_le_bytes([lo, hi]));
                out.extend_from_slice(&[
                    mask_extract(pixel, rm),
                    mask_extract(pixel, gm),
                    mask_extract(pixel, bm),
                    255,
                ]);
            }
        }
        24 => {
            for x in 0..w {
                let off = x.checked_mul(3).ok_or(corrupt("bmp_overflow"))?;
                let b = raw.get(off).copied().ok_or(corrupt("bmp_row_short"))?;
                let g = raw.get(off + 1).copied().ok_or(corrupt("bmp_row_short"))?;
                let r = raw.get(off + 2).copied().ok_or(corrupt("bmp_row_short"))?;
                out.extend_from_slice(&[r, g, b, 255]);
            }
        }
        32 => {
            let masks = masks.filter(|(r, g, b, _)| *r != 0 || *g != 0 || *b != 0);
            for x in 0..w {
                let off = x.checked_mul(4).ok_or(corrupt("bmp_overflow"))?;
                let bytes: [u8; 4] = raw
                    .get(off..off + 4)
                    .ok_or(corrupt("bmp_row_short"))?
                    .try_into()
                    .map_err(|_| corrupt("bmp_row_short"))?;
                match masks {
                    Some((rm, gm, bm, am)) => {
                        let pixel = u32::from_le_bytes(bytes);
                        let a = if am == 0 {
                            255
                        } else {
                            mask_extract(pixel, am)
                        };
                        out.extend_from_slice(&[
                            mask_extract(pixel, rm),
                            mask_extract(pixel, gm),
                            mask_extract(pixel, bm),
                            a,
                        ]);
                    }
                    None => {
                        // BI_RGB 32bpp: BGR, 4th byte unused padding.
                        out.extend_from_slice(&[bytes[2], bytes[1], bytes[0], 255]);
                    }
                }
            }
        }
        _ => return Err(unsupported("bmp_bitcount")),
    }
    Ok(out)
}

pub(crate) fn decode_bmp(
    source: &mut dyn ReadSeek,
    frame: &OutputFrame,
) -> Result<FramedDecode, PortError> {
    let header = parse_header(source)?;
    if matches!(
        header.compression,
        BmpCompression::Rle8 | BmpCompression::Rle4
    ) {
        return Err(unsupported("bmp_rle_unsupported"));
    }
    if header.width == 0 || header.height == 0 {
        return Err(corrupt("bmp_dims"));
    }

    let palette = read_palette(
        source,
        header.bitcount,
        header.core_palette,
        header.colors_used,
    )?;

    // `pixel_offset` must point at or past the end of the file header + DIB header +
    // palette; a smaller offset would read header/palette bytes as pixel data instead of
    // reporting the corrupt file it actually is.
    let entry_len: u32 = if header.core_palette { 3 } else { 4 };
    let min_offset = 14u64
        + u64::from(header.header_size)
        + u64::try_from(palette.len())
            .map_err(|_| corrupt("bmp_overflow"))?
            .checked_mul(u64::from(entry_len))
            .ok_or(corrupt("bmp_overflow"))?;
    if u64::from(header.pixel_offset) < min_offset {
        return Err(corrupt("bmp_pixel_offset"));
    }

    let stride = row_stride_bytes(header.width, header.bitcount)?;

    let (dst_w, dst_h) = frame.fit(header.width, header.height);
    let mut scaler = RowScaler::new(header.width, header.height, dst_w, dst_h)?;

    let mut row_buf = vec![0u8; stride];
    for file_row in 0..header.height {
        let y = if header.top_down {
            file_row
        } else {
            header
                .height
                .checked_sub(1)
                .and_then(|h| h.checked_sub(file_row))
                .ok_or(corrupt("bmp_dims"))?
        };
        let row_offset = u64::from(header.pixel_offset)
            + u64::from(file_row) * u64::try_from(stride).map_err(|_| corrupt("bmp_overflow"))?;
        source
            .seek(SeekFrom::Start(row_offset))
            .map_err(|_| corrupt("bmp_truncated"))?;
        source
            .read_exact(&mut row_buf)
            .map_err(|_| corrupt("bmp_truncated"))?;
        let rgba = decode_row_pixels(
            &row_buf,
            header.width,
            header.bitcount,
            &palette,
            header.masks,
        )?;
        scaler.push_row_at(y, &rgba, RowFormat::Rgba8)?;
    }

    let pixels = scaler.finish()?;
    Ok(FramedDecode {
        pixels,
        orientation: Orientation::Up,
        exif: CaptureExif::empty(),
        source_size: Some((header.width, header.height)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use photopress_domain::ErrorCode;
    use std::io::Cursor;

    fn frame(long: u32, short: u32) -> OutputFrame {
        OutputFrame {
            long_px: long,
            short_px: short,
        }
    }

    // --- GIF ---------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn encode_gif(
        width: u16,
        height: u16,
        frame_left: u16,
        frame_top: u16,
        frame_w: u16,
        frame_h: u16,
        palette: &[u8],
        indices: &[u8],
        transparent: Option<u8>,
        interlace: bool,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder =
                gif::Encoder::new(&mut out, width, height, palette).expect("gif encoder");
            let mut gif_frame =
                gif::Frame::from_indexed_pixels(frame_w, frame_h, indices.to_vec(), transparent);
            gif_frame.left = frame_left;
            gif_frame.top = frame_top;
            gif_frame.interlaced = interlace;
            if interlace {
                // Encoder writes `buffer` verbatim; reorder indices into interlace pass order
                // to match what a real interlaced encoder would produce.
                let w = usize::from(frame_w);
                let h = usize::from(frame_h);
                let mut reordered = Vec::with_capacity(indices.len());
                for (start, step) in INTERLACE_PASSES {
                    let mut y = usize::try_from(start).expect("small test fixture");
                    let step = usize::try_from(step).expect("small test fixture");
                    while y < h {
                        let row = indices
                            .get(y * w..(y + 1) * w)
                            .expect("test fixture row in range");
                        reordered.extend_from_slice(row);
                        y += step;
                    }
                }
                gif_frame.buffer = reordered.into();
            }
            encoder.write_frame(&gif_frame).expect("write frame");
        }
        out
    }

    #[test]
    fn gif_palette_basic() {
        let palette = [255, 0, 0, 0, 255, 0, 0, 0, 255]; // red, green, blue
        let indices = vec![0u8, 1, 2, 0, 1, 2]; // 3x2
        let bytes = encode_gif(3, 2, 0, 0, 3, 2, &palette, &indices, None, false);
        let mut cursor = Cursor::new(bytes);
        let out = decode_gif(&mut cursor, &frame(3, 2)).unwrap();
        assert_eq!(out.pixels.width, 3);
        assert_eq!(out.pixels.height, 2);
        assert_eq!(&out.pixels.data[0..3], &[255, 0, 0]);
        assert_eq!(&out.pixels.data[3..6], &[0, 255, 0]);
        assert_eq!(&out.pixels.data[6..9], &[0, 0, 255]);
    }

    #[test]
    fn gif_transparency_over_white() {
        let palette = [255, 0, 0, 0, 0, 0];
        let indices = vec![1u8]; // index 1 made transparent
        let bytes = encode_gif(1, 1, 0, 0, 1, 1, &palette, &indices, Some(1), false);
        let mut cursor = Cursor::new(bytes);
        let out = decode_gif(&mut cursor, &frame(1, 1)).unwrap();
        assert_eq!(out.pixels.data, vec![255, 255, 255]);
    }

    #[test]
    fn gif_sub_frame_offset_pads_white() {
        let palette = [10, 20, 30, 0, 0, 0];
        let indices = vec![0u8]; // single pixel, offset into a larger canvas
        let bytes = encode_gif(2, 2, 1, 1, 1, 1, &palette, &indices, None, false);
        let mut cursor = Cursor::new(bytes);
        let out = decode_gif(&mut cursor, &frame(2, 2)).unwrap();
        assert_eq!(out.pixels.width, 2);
        assert_eq!(out.pixels.height, 2);
        // top-left three pixels are outside the frame rect: white.
        assert_eq!(&out.pixels.data[0..3], &[255, 255, 255]);
        assert_eq!(&out.pixels.data[3..6], &[255, 255, 255]);
        assert_eq!(&out.pixels.data[6..9], &[255, 255, 255]);
        // bottom-right pixel is the frame's only pixel.
        assert_eq!(&out.pixels.data[9..12], &[10, 20, 30]);
    }

    #[test]
    fn gif_interlaced_decodes() {
        let palette = [0, 0, 0, 255, 255, 255];
        // 4 rows, alternating colours so pass order matters if mishandled.
        let indices = vec![0u8, 0, 1, 1, 0, 0, 1, 1];
        let bytes = encode_gif(2, 4, 0, 0, 2, 4, &palette, &indices, None, true);
        let mut cursor = Cursor::new(bytes);
        let out = decode_gif(&mut cursor, &frame(4, 2)).unwrap();
        assert_eq!(out.pixels.height, 4);
        assert_eq!(&out.pixels.data[0..3], &[0, 0, 0]);
        assert_eq!(&out.pixels.data[6..9], &[255, 255, 255]);
    }

    #[test]
    fn gif_animated_uses_first_frame_only() {
        let palette = [255, 0, 0, 0, 255, 0];
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, 1, 1, &palette).unwrap();
            let f1 = gif::Frame::from_indexed_pixels(1, 1, vec![0u8], None);
            let f2 = gif::Frame::from_indexed_pixels(1, 1, vec![1u8], None);
            encoder.write_frame(&f1).unwrap();
            encoder.write_frame(&f2).unwrap();
        }
        let mut cursor = Cursor::new(out);
        let decoded = decode_gif(&mut cursor, &frame(1, 1)).unwrap();
        assert_eq!(decoded.pixels.data, vec![255, 0, 0]);
    }

    // --- BMP -----------------------------------------------------------

    fn bmp_header(
        width: i32,
        height: i32,
        bitcount: u16,
        compression: u32,
        pixel_offset: u32,
        extra: &[u8],
    ) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(b"BM");
        h.extend_from_slice(&0u32.to_le_bytes()); // file size, unchecked
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&pixel_offset.to_le_bytes());
        h.extend_from_slice(&40u32.to_le_bytes()); // header size
        h.extend_from_slice(&width.to_le_bytes());
        h.extend_from_slice(&height.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes()); // planes
        h.extend_from_slice(&bitcount.to_le_bytes());
        h.extend_from_slice(&compression.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes()); // image size
        h.extend_from_slice(&0i32.to_le_bytes());
        h.extend_from_slice(&0i32.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(extra);
        h
    }

    #[test]
    fn bmp_24_bottom_up() {
        // 2x2, bottom-up: file row 0 is image row 1.
        let mut bytes = bmp_header(2, 2, 24, 0, 54, &[]);
        bytes.resize(54, 0);
        // bottom row (image row 1): red, green
        bytes.extend_from_slice(&[0, 0, 255, 0, 255, 0]); // BGR, BGR
        bytes.extend_from_slice(&[0, 0]); // padding to 4-byte stride (6 -> 8)
                                          // top row (image row 0): blue, white
        bytes.extend_from_slice(&[255, 0, 0, 255, 255, 255]);
        bytes.extend_from_slice(&[0, 0]);
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(2, 2)).unwrap();
        assert_eq!(&out.pixels.data[0..3], &[0, 0, 255]); // row0 col0 = blue
        assert_eq!(&out.pixels.data[3..6], &[255, 255, 255]); // row0 col1 = white
        assert_eq!(&out.pixels.data[6..9], &[255, 0, 0]); // row1 col0 = red
        assert_eq!(&out.pixels.data[9..12], &[0, 255, 0]); // row1 col1 = green
    }

    #[test]
    fn bmp_24_top_down() {
        let mut bytes = bmp_header(2, -2, 24, 0, 54, &[]);
        bytes.resize(54, 0);
        bytes.extend_from_slice(&[255, 0, 0, 255, 255, 255]);
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&[0, 0, 255, 0, 255, 0]);
        bytes.extend_from_slice(&[0, 0]);
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(2, 2)).unwrap();
        assert_eq!(&out.pixels.data[0..3], &[0, 0, 255]);
        assert_eq!(&out.pixels.data[6..9], &[255, 0, 0]);
    }

    #[test]
    fn bmp_8bit_palette() {
        let palette_bytes: Vec<u8> = {
            let mut v = Vec::new();
            for &(b, g, r) in &[(0u8, 0u8, 255u8), (0, 255, 0)] {
                v.extend_from_slice(&[b, g, r, 0]);
            }
            // pad to 256 entries
            v.resize(256 * 4, 0);
            v
        };
        let offset = 54 + u32::try_from(palette_bytes.len()).unwrap();
        let mut bytes = bmp_header(2, 1, 8, 0, offset, &[]);
        bytes.extend_from_slice(&palette_bytes);
        bytes.extend_from_slice(&[0u8, 1, 0, 0]); // 2 bytes data + 2 padding (stride 4)
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(2, 1)).unwrap();
        assert_eq!(&out.pixels.data[0..3], &[255, 0, 0]);
        assert_eq!(&out.pixels.data[3..6], &[0, 255, 0]);
    }

    #[test]
    fn bmp_1bit() {
        let palette_bytes: Vec<u8> = {
            let mut v = Vec::new();
            v.extend_from_slice(&[0, 0, 0, 0]); // black
            v.extend_from_slice(&[255, 255, 255, 0]); // white
            v
        };
        let offset = 54 + u32::try_from(palette_bytes.len()).unwrap();
        // width 8 so stride is exactly 4 bytes, no padding complexity.
        let mut bytes = bmp_header(8, 1, 1, 0, offset, &[]);
        bytes.extend_from_slice(&palette_bytes);
        bytes.extend_from_slice(&[0b0100_0000, 0, 0, 0]); // pixel0=black pixel1=white...
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(8, 1)).unwrap();
        assert_eq!(&out.pixels.data[0..3], &[0, 0, 0]);
        assert_eq!(&out.pixels.data[3..6], &[255, 255, 255]);
    }

    #[test]
    fn bmp_565_bitfields() {
        let masks = {
            let mut v = Vec::new();
            v.extend_from_slice(&0xF800u32.to_le_bytes());
            v.extend_from_slice(&0x07E0u32.to_le_bytes());
            v.extend_from_slice(&0x001Fu32.to_le_bytes());
            v
        };
        let mut bytes = bmp_header(
            1,
            1,
            16,
            3,
            54 + u32::try_from(masks.len()).unwrap(),
            &masks,
        );
        // pure red in 565: R=31 (0b11111) at top bits.
        let pixel: u16 = 0b1111_1000_0000_0000;
        bytes.extend_from_slice(&pixel.to_le_bytes());
        bytes.extend_from_slice(&[0, 0]); // pad to 4
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(1, 1)).unwrap();
        assert_eq!(out.pixels.data, vec![255, 0, 0]);
    }

    #[test]
    fn bmp_32_with_alpha() {
        let masks = {
            let mut v = Vec::new();
            v.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
            v.extend_from_slice(&0x0000_FF00u32.to_le_bytes());
            v.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
            v.extend_from_slice(&0xFF00_0000u32.to_le_bytes());
            v
        };
        let mut bytes = bmp_header(
            1,
            1,
            32,
            3,
            54 + u32::try_from(masks.len()).unwrap(),
            &masks,
        );
        bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x80]); // R,G,B,A little-endian in mask terms
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(1, 1)).unwrap();
        assert_eq!(&out.pixels.data, &[0x33, 0x22, 0x11]);
    }

    #[test]
    fn bmp_32_alphabitfields_half_transparent_composites_over_white() {
        // BI_ALPHABITFIELDS (compression 6): 40-byte header with 4 masks (R, G, B, A).
        // Before the fix only 3 masks were read and alpha was forced opaque; a
        // half-transparent pixel must actually blend toward white here.
        let masks = {
            let mut v = Vec::new();
            v.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
            v.extend_from_slice(&0x0000_FF00u32.to_le_bytes());
            v.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
            v.extend_from_slice(&0xFF00_0000u32.to_le_bytes());
            v
        };
        let mut bytes = bmp_header(
            1,
            1,
            32,
            6,
            54 + u32::try_from(masks.len()).unwrap(),
            &masks,
        );
        // R=0x80,G=0,B=0, alpha=0x80 (half-transparent): composited over white should
        // land roughly halfway between 0x80 and 0xFF.
        bytes.extend_from_slice(&[0x00, 0x00, 0x80, 0x80]);
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(1, 1)).unwrap();
        let r = out.pixels.data[0];
        assert!(
            (0xA0..=0xC0).contains(&r),
            "expected a half-transparent blend toward white, got {r:#x}"
        );
        assert_ne!(
            out.pixels.data,
            [0x80, 0, 0],
            "alpha must not be forced fully opaque"
        );
    }

    #[test]
    fn bmp_pixel_offset_before_header_end_is_corrupt() {
        // `pixel_offset` must be at or past file header (14) + DIB header (40) + an
        // 8-bit palette (256 * 4 bytes); a smaller offset would read header/palette
        // bytes as pixel data.
        let palette_bytes = vec![0u8; 256 * 4];
        let real_offset = 54 + u32::try_from(palette_bytes.len()).unwrap();
        let mut bytes = bmp_header(2, 1, 8, 0, real_offset - 1, &[]);
        bytes.extend_from_slice(&palette_bytes);
        bytes.extend_from_slice(&[0u8, 1, 0, 0]);
        let mut cursor = Cursor::new(bytes);
        let err = decode_bmp(&mut cursor, &frame(2, 1)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn bmp_padding_widths() {
        for width in [1u32, 2, 3] {
            let mut bytes = bmp_header(i32::try_from(width).unwrap(), 1, 24, 0, 54, &[]);
            let stride = row_stride_bytes(width, 24).unwrap();
            let mut row = vec![0u8; stride];
            row[0] = 1;
            row[1] = 2;
            row[2] = 3; // first pixel BGR
            bytes.extend_from_slice(&row);
            let mut cursor = Cursor::new(bytes);
            let out = decode_bmp(&mut cursor, &frame(width, 1)).unwrap();
            assert_eq!(&out.pixels.data[0..3], &[3, 2, 1]);
        }
    }

    #[test]
    fn bmp_large_downscale_dims() {
        // A modestly large source, fit into a small frame; checks row_scaler wiring, not RAM.
        let width = 100u32;
        let height = 80u32;
        let stride = row_stride_bytes(width, 24).unwrap();
        let mut bytes = bmp_header(
            i32::try_from(width).unwrap(),
            i32::try_from(height).unwrap(),
            24,
            0,
            54,
            &[],
        );
        for _ in 0..height {
            bytes.extend(vec![0u8; stride]);
        }
        let mut cursor = Cursor::new(bytes);
        let out = decode_bmp(&mut cursor, &frame(8, 8)).unwrap();
        assert!(out.pixels.width <= 8 && out.pixels.height <= 8);
    }

    #[test]
    fn bmp_truncated_is_corrupt_image() {
        let mut bytes = bmp_header(4, 4, 24, 0, 54, &[]);
        bytes.extend_from_slice(&[0, 0, 0]); // far too little pixel data
        let mut cursor = Cursor::new(bytes);
        let err = decode_bmp(&mut cursor, &frame(4, 4)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn bmp_fake_huge_dims_rejected_without_big_alloc() {
        // Claims a width whose row would be gigabytes; must fail fast, no large Vec.
        let bytes = bmp_header(0x0FFF_FFFF, 1, 32, 0, 54, &[]);
        let mut cursor = Cursor::new(bytes);
        let err = decode_bmp(&mut cursor, &frame(4, 4)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn bmp_rle_is_unsupported_not_corrupt() {
        let bytes = bmp_header(4, 4, 8, 1, 54, &[]);
        let mut cursor = Cursor::new(bytes);
        let err = decode_bmp(&mut cursor, &frame(4, 4)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnsupportedFormat);
    }

    /// A 40-byte-header BMP with `colors_used` (biClrUsed) set, `palette` BGRA entries and
    /// `pixels` right after them; `pixel_offset` follows the palette actually written.
    fn bmp_with_palette(
        width: i32,
        bitcount: u16,
        colors_used: u32,
        palette: &[[u8; 4]],
        pixels: &[u8],
    ) -> Vec<u8> {
        let offset = 54 + u32::try_from(palette.len() * 4).unwrap();
        let mut bytes = bmp_header(width, 1, bitcount, 0, offset, &[]);
        bytes[46..50].copy_from_slice(&colors_used.to_le_bytes());
        for e in palette {
            bytes.extend_from_slice(e);
        }
        bytes.extend_from_slice(pixels);
        bytes
    }

    fn palette_entries(n: usize) -> Vec<u8> {
        (0..n)
            .flat_map(|i| [u8::try_from(i % 256).unwrap(), 0, 0, 0])
            .collect()
    }

    #[test]
    fn bmp_clr_used_zero_8bit_reads_256_entries() {
        let mut cursor = Cursor::new(palette_entries(256));
        let p = read_palette(&mut cursor, 8, false, 0).unwrap();
        assert_eq!(p.len(), 256);
    }

    #[test]
    fn bmp_clr_used_above_full_is_clamped() {
        let mut cursor = Cursor::new(palette_entries(256));
        let p = read_palette(&mut cursor, 8, false, 1000).unwrap();
        assert_eq!(p.len(), 256);
        let mut cursor = Cursor::new(palette_entries(16));
        assert_eq!(
            read_palette(&mut cursor, 4, false, u32::MAX).unwrap().len(),
            16
        );
    }

    #[test]
    fn bmp_clr_used_short_palette_decodes_right_colours() {
        let pal = [[0u8, 0, 255, 0], [0, 255, 0, 0]]; // BGRA: red, green
        let bytes = bmp_with_palette(2, 8, 2, &pal, &[1, 0, 0, 0]);
        let out = decode_bmp(&mut Cursor::new(bytes), &frame(2, 1)).unwrap();
        assert_eq!(&out.pixels.data[0..3], &[0, 255, 0]);
        assert_eq!(&out.pixels.data[3..6], &[255, 0, 0]);
    }

    #[test]
    fn bmp_palette_shorter_than_declared_is_corrupt() {
        // biClrUsed = 0 on 8-bit declares 256 entries; the file ends after 3.
        let pal = [[0u8, 0, 255, 0]; 3];
        let bytes = bmp_with_palette(2, 8, 0, &pal, &[]);
        let err = decode_bmp(&mut Cursor::new(bytes), &frame(2, 1)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
        assert!(format!("{err:?}").contains("bmp_truncated"), "{err:?}");
    }

    #[test]
    fn bmp_pixel_index_past_palette_is_corrupt() {
        let pal = [[0u8, 0, 255, 0], [0, 255, 0, 0]];
        let bytes = bmp_with_palette(2, 8, 2, &pal, &[0, 5, 0, 0]);
        let err = decode_bmp(&mut Cursor::new(bytes), &frame(2, 1)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
        assert!(format!("{err:?}").contains("bmp_palette_index"), "{err:?}");
    }
}
