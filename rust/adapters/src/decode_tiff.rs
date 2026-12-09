//! TIFF decode: strip/tile streaming via the `tiff`
//! crate's chunk API (never `read_image`), box downscale into the target
//! buffer via `row_scaler`. First IFD only.
//!
//! Memory: strips feed one row at a time; tiles feed one decoded tile at a time
//! (bounded by the tile's own declared dimensions, independent of the full
//! image), pushing each tile row as a horizontal span straight into the
//! `RowScaler` accumulator rather than staging a full-width tile-row band --
//! a hostile declared image width can no longer force an oversized
//! allocation (measured: strips 8.8 MB).
//!

use std::io::{Read, Seek};

use tiff::decoder::{ChunkType, Decoder, DecodingResult, Limits};
use tiff::tags::Tag;
use tiff::{ColorType, TiffError};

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

/// Maps any `tiff` crate error to a `PortError`: a bad/truncated/oversized file is
/// `CorruptImage` (never a panic); a feature the `tiff` crate itself declines to decode
/// (e.g. a CFA/LinearRaw photometric or an unsupported compression, as in raw/DNG
/// payloads) is `UnsupportedFormat`, so the caller falls through to the platform
/// decoder instead of reporting a false corruption. Never a bytes/key payload.
fn map_tiff_err(step: &'static str) -> impl Fn(TiffError) -> PortError {
    move |err| match err {
        TiffError::UnsupportedError(_) => unsupported(step),
        _ => corrupt(step),
    }
}

/// EXIF orientation tag 274: same eight-value mapping the JPEG/EXIF adapter uses.
fn orientation_from_tag(value: u16) -> Orientation {
    match value {
        2 => Orientation::FlipH,
        3 => Orientation::Down,
        4 => Orientation::FlipV,
        5 => Orientation::Transpose,
        6 => Orientation::Right,
        7 => Orientation::Transverse,
        8 => Orientation::Left,
        _ => Orientation::Up,
    }
}

/// Decoding limits that cap a single chunk's buffer independently of the declared image
/// size: a strip or tile is at most a few tens of MB; anything claiming more is truncated
/// or hostile and becomes `CorruptImage` rather than an unbounded allocation.
fn chunk_limits() -> Limits {
    let mut limits = Limits::default();
    limits.decoding_buffer_size = 64 * 1024 * 1024;
    limits.ifd_value_size = 16 * 1024 * 1024;
    limits.intermediate_buffer_size = 64 * 1024 * 1024;
    limits
}

/// One decoded chunk's pixel bytes, reduced to whichever `RowFormat` matches the source
/// color type, plus its data width/height (the chunk's valid, unpadded extent).
struct ChunkRows {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    format: RowFormat,
}

/// Converts one native `u16` sample vector to big-endian byte pairs (`row_scaler`'s
/// `*16Be` formats expect BE bytes per row, matching the PNG/16-bit convention).
fn u16_to_be_bytes(samples: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_be_bytes());
    }
    out
}

/// Naive CMYK -> RGB: `channel = 255 - min(255, ink + black)`.
fn cmyk_to_rgb8(cmyk: &[u8]) -> Result<Vec<u8>, PortError> {
    let bad = || corrupt("tiff_cmyk");
    let (chunks, remainder) = cmyk.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(bad());
    }
    let mut out = Vec::with_capacity(chunks.len() * 3);
    for &[c, m, y, k] in chunks {
        let (c, m, y, k) = (u32::from(c), u32::from(m), u32::from(y), u32::from(k));
        let chan = |ink: u32| -> Result<u8, PortError> {
            u8::try_from(255u32.saturating_sub((ink + k).min(255))).map_err(|_| bad())
        };
        out.push(chan(c)?);
        out.push(chan(m)?);
        out.push(chan(y)?);
    }
    Ok(out)
}

/// Expands an 8-bit palette index row to packed Rgb8 via the TIFF `ColorMap` tag: three
/// equal-length sections of 16-bit entries (R, G, B), reduced to 8-bit (high byte).
fn expand_palette8(indices: &[u8], color_map: &[u16]) -> Result<Vec<u8>, PortError> {
    let section = color_map.len() / 3;
    if section == 0 || color_map.len() != section * 3 {
        return Err(corrupt("tiff_palette"));
    }
    let mut out = Vec::with_capacity(indices.len() * 3);
    for &idx in indices {
        let i = usize::from(idx);
        if i >= section {
            return Err(corrupt("tiff_palette"));
        }
        let r = *color_map.get(i).ok_or_else(|| corrupt("tiff_palette"))?;
        let g = color_map
            .get(section + i)
            .ok_or_else(|| corrupt("tiff_palette"))?;
        let b = color_map
            .get(2 * section + i)
            .ok_or_else(|| corrupt("tiff_palette"))?;
        let hi = |v: u16| -> Result<u8, PortError> {
            u8::try_from(v >> 8).map_err(|_| corrupt("tiff_palette"))
        };
        out.push(hi(r)?);
        out.push(hi(*g)?);
        out.push(hi(*b)?);
    }
    Ok(out)
}

/// Decodes one chunk, converting it to a packed byte buffer plus the `RowFormat` that
/// describes it (palette and CMYK are converted to `Rgb8` here, in-chunk, so they never
/// need a dedicated `RowFormat`).
fn decode_chunk<R: Read + Seek>(
    decoder: &mut Decoder<R>,
    chunk_index: u32,
    color: ColorType,
    color_map: Option<&[u16]>,
) -> Result<ChunkRows, PortError> {
    let (width, height) = decoder.chunk_data_dimensions(chunk_index);
    let result = decoder
        .read_chunk(chunk_index)
        .map_err(map_tiff_err("tiff_read_chunk"))?;

    let (bytes, format) = match (color, result) {
        (ColorType::Gray(8), DecodingResult::U8(v)) => (v, RowFormat::Gray8),
        (ColorType::GrayA(8), DecodingResult::U8(v)) => (v, RowFormat::GrayA8),
        (ColorType::RGB(8), DecodingResult::U8(v)) => (v, RowFormat::Rgb8),
        (ColorType::RGBA(8), DecodingResult::U8(v)) => (v, RowFormat::Rgba8),
        (ColorType::Gray(16), DecodingResult::U16(v)) => (u16_to_be_bytes(&v), RowFormat::Gray16Be),
        (ColorType::GrayA(16), DecodingResult::U16(v)) => {
            (u16_to_be_bytes(&v), RowFormat::GrayA16Be)
        }
        (ColorType::RGB(16), DecodingResult::U16(v)) => (u16_to_be_bytes(&v), RowFormat::Rgb16Be),
        (ColorType::RGBA(16), DecodingResult::U16(v)) => (u16_to_be_bytes(&v), RowFormat::Rgba16Be),
        (ColorType::CMYK(8), DecodingResult::U8(v)) => (cmyk_to_rgb8(&v)?, RowFormat::Rgb8),
        (ColorType::Palette(8), DecodingResult::U8(v)) => {
            let map = color_map.ok_or_else(|| corrupt("tiff_palette"))?;
            (expand_palette8(&v, map)?, RowFormat::Rgb8)
        }
        _ => return Err(unsupported("tiff_color_type")),
    };
    Ok(ChunkRows {
        bytes,
        width,
        height,
        format,
    })
}

#[allow(clippy::too_many_lines)]
pub(crate) fn decode_tiff(
    source: &mut dyn ReadSeek,
    frame: &OutputFrame,
) -> Result<FramedDecode, PortError> {
    let mut decoder = Decoder::new(TiffRead(source)).map_err(map_tiff_err("tiff_open"))?;
    decoder = decoder.with_limits(chunk_limits());

    // DNG (tag 50706, DNGVersion) carries raw sensor data as a separate IFD/SubIFD; IFD0
    // here is often just a small RGB preview/thumbnail. Decoding IFD0 as the photo would
    // silently yield a tiny wrong image, so hand DNGs to the platform decoder instead.
    if decoder
        .find_tag(Tag::Unknown(50706))
        .map_err(map_tiff_err("tiff_tags"))?
        .is_some()
    {
        return Err(unsupported("tiff_dng"));
    }

    // Reject non-integer sample formats (float) up front: supported color types above are
    // all integer, but a float-sampled file could still report e.g. `Gray(16)`. The tag is
    // one value per sample (e.g. 3 for RGB), so it is read as a vector, not a scalar.
    if let Some(sample_formats) = decoder
        .find_tag_unsigned_vec::<u16>(Tag::SampleFormat)
        .map_err(map_tiff_err("tiff_tags"))?
    {
        if sample_formats.iter().any(|&f| f != 1) {
            return Err(unsupported("tiff_sample_format"));
        }
    }
    // Planar (separate per-channel planes) is out of scope: chunk bytes would not be
    // interleaved the way `row_scaler` expects.
    if let Some(planar) = decoder
        .find_tag_unsigned::<u16>(Tag::PlanarConfiguration)
        .map_err(map_tiff_err("tiff_tags"))?
    {
        if planar != 1 {
            return Err(unsupported("tiff_planar"));
        }
    }

    let orientation = decoder
        .find_tag_unsigned::<u16>(Tag::Orientation)
        .map_err(map_tiff_err("tiff_tags"))?
        .map_or(Orientation::Up, orientation_from_tag);

    let color = decoder
        .colortype()
        .map_err(map_tiff_err("tiff_color_type"))?;
    let color_map = if matches!(color, ColorType::Palette(_)) {
        Some(
            decoder
                .get_tag_u16_vec(Tag::ColorMap)
                .map_err(map_tiff_err("tiff_palette"))?,
        )
    } else {
        None
    };

    let (src_w, src_h) = decoder.dimensions().map_err(map_tiff_err("tiff_dims"))?;
    if src_w == 0 || src_h == 0 {
        return Err(corrupt("tiff_dims"));
    }
    let (dst_w, dst_h) = frame.fit(src_w, src_h);
    let mut scaler = RowScaler::new(src_w, src_h, dst_w, dst_h)?;

    let chunk_type = decoder.get_chunk_type();
    let (chunk_w, chunk_h) = decoder.chunk_dimensions();
    if chunk_w == 0 || chunk_h == 0 {
        return Err(corrupt("tiff_chunk_dims"));
    }

    match chunk_type {
        ChunkType::Strip => {
            let strip_count = decoder
                .strip_count()
                .map_err(map_tiff_err("tiff_strip_count"))?;
            for chunk_index in 0..strip_count {
                let chunk = decode_chunk(&mut decoder, chunk_index, color, color_map.as_deref())?;
                if chunk.width != src_w {
                    return Err(corrupt("tiff_strip_width"));
                }
                let base_y = chunk_index
                    .checked_mul(chunk_h)
                    .ok_or_else(|| corrupt("tiff_strip_overflow"))?;
                let bpp = row_bytes_per_pixel(chunk.format);
                let row_len = usize::try_from(chunk.width)
                    .map_err(|_| corrupt("tiff_strip_overflow"))?
                    .checked_mul(bpp)
                    .ok_or_else(|| corrupt("tiff_strip_overflow"))?;
                for row in 0..chunk.height {
                    let y = base_y
                        .checked_add(row)
                        .ok_or_else(|| corrupt("tiff_strip_overflow"))?;
                    if y >= src_h {
                        break;
                    }
                    let start = usize::try_from(row)
                        .map_err(|_| corrupt("tiff_strip_overflow"))?
                        .checked_mul(row_len)
                        .ok_or_else(|| corrupt("tiff_strip_overflow"))?;
                    let line = chunk
                        .bytes
                        .get(start..start + row_len)
                        .ok_or_else(|| corrupt("tiff_strip_row"))?;
                    scaler.push_row_at(y, line, chunk.format)?;
                }
            }
        }
        ChunkType::Tile => {
            // Each tile row is pushed straight into the scaler as a horizontal span
            // starting at the tile's source column (`push_pixels` with `x_step` 1); no
            // full-width tile-row band is ever allocated, so a hostile declared width
            // cannot force an unbounded allocation independent of the actual tile data
            // (the scaler's accumulator is already sized to the
            // fitted target and order-independent, so column spans may arrive in any
            // order).
            let tile_count = decoder
                .tile_count()
                .map_err(map_tiff_err("tiff_tile_count"))?;
            let tiles_across = src_w.div_ceil(chunk_w).max(1);

            for chunk_index in 0..tile_count {
                let tile_x = chunk_index % tiles_across;
                let tile_y = chunk_index / tiles_across;
                let origin_x = tile_x
                    .checked_mul(chunk_w)
                    .ok_or_else(|| corrupt("tiff_tile_overflow"))?;
                let origin_y = tile_y
                    .checked_mul(chunk_h)
                    .ok_or_else(|| corrupt("tiff_tile_overflow"))?;
                if origin_x >= src_w {
                    continue;
                }

                let chunk = decode_chunk(&mut decoder, chunk_index, color, color_map.as_deref())?;
                let bpp = row_bytes_per_pixel(chunk.format);
                let tile_row_len = usize::try_from(chunk.width)
                    .map_err(|_| corrupt("tiff_tile_overflow"))?
                    .checked_mul(bpp)
                    .ok_or_else(|| corrupt("tiff_tile_overflow"))?;
                // The right/bottom edge tiles are padded by the encoder to the full tile
                // size; clip each row to the valid source width before handing it to the
                // scaler (`push_pixels` requires an exact-length span).
                let valid_w = (src_w - origin_x).min(chunk.width);
                let valid_row_len = usize::try_from(valid_w)
                    .map_err(|_| corrupt("tiff_tile_overflow"))?
                    .checked_mul(bpp)
                    .ok_or_else(|| corrupt("tiff_tile_overflow"))?;
                for row in 0..chunk.height {
                    let y = origin_y
                        .checked_add(row)
                        .ok_or_else(|| corrupt("tiff_tile_overflow"))?;
                    if y >= src_h {
                        break;
                    }
                    let src_start = usize::try_from(row)
                        .map_err(|_| corrupt("tiff_tile_overflow"))?
                        .checked_mul(tile_row_len)
                        .ok_or_else(|| corrupt("tiff_tile_overflow"))?;
                    let src_line = chunk
                        .bytes
                        .get(src_start..src_start + valid_row_len)
                        .ok_or_else(|| corrupt("tiff_tile_row"))?;
                    scaler.push_span_at(y, origin_x, valid_w, src_line, chunk.format)?;
                }
            }
        }
    }

    let pixels = scaler.finish()?;
    Ok(FramedDecode {
        pixels,
        orientation,
        exif: CaptureExif::empty(),
        source_size: Some((src_w, src_h)),
    })
}

fn row_bytes_per_pixel(format: RowFormat) -> usize {
    match format {
        RowFormat::Gray8 => 1,
        RowFormat::GrayA8 | RowFormat::Gray16Be => 2,
        RowFormat::Rgb8 => 3,
        RowFormat::Rgba8 | RowFormat::GrayA16Be => 4,
        RowFormat::Rgb16Be => 6,
        RowFormat::Rgba16Be => 8,
    }
}

/// Thin `Read + Seek` wrapper so `&mut dyn ReadSeek` satisfies `tiff::decoder::Decoder`'s
/// `R: Read + Seek` bound without an extra copy.
struct TiffRead<'a>(&'a mut dyn ReadSeek);

impl Read for TiffRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for TiffRead<'_> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tiff::encoder::colortype::{Gray16, RGB8, RGBA8};
    use tiff::encoder::{Compression, DeflateLevel, TiffEncoder};
    use tiff::tags::Tag;

    use super::*;

    fn frame(long: u32, short: u32) -> OutputFrame {
        OutputFrame {
            long_px: long,
            short_px: short,
        }
    }

    fn gradient(w: u32, h: u32) -> Vec<u8> {
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                data.push(u8::try_from(x % 256).unwrap());
                data.push(u8::try_from(y % 256).unwrap());
                data.push(128);
            }
        }
        data
    }

    fn rgb8_tiff(w: u32, h: u32, compression: Compression) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf))
                .unwrap()
                .with_compression(compression);
            enc.write_image::<RGB8>(w, h, &gradient(w, h)).unwrap();
        }
        buf
    }

    /// Hand-built little-endian tiled RGB8 TIFF (uncompressed, one IFD, edge tiles padded
    /// with 0xAB so a decoder that reads the padding shows up). The `tiff` encoder cannot
    /// write tiles.
    fn tiled_rgb8_tiff(w: u32, h: u32, tile: u32, img: &[u8]) -> Vec<u8> {
        let (across, down) = (w.div_ceil(tile), h.div_ceil(tile));
        let n = usize::try_from(across * down).unwrap();
        let tile_len = usize::try_from(tile * tile * 3).unwrap();
        let mut out = vec![b'I', b'I', 42, 0, 8, 0, 0, 0];
        // Tile data first (offset 8), row-major tile order.
        let mut offsets = Vec::new();
        for ty in 0..down {
            for tx in 0..across {
                offsets.push(u32::try_from(out.len()).unwrap());
                for y in 0..tile {
                    for x in 0..tile {
                        let (sx, sy) = (tx * tile + x, ty * tile + y);
                        if sx < w && sy < h {
                            let o = usize::try_from((sy * w + sx) * 3).unwrap();
                            out.extend_from_slice(&img[o..o + 3]);
                        } else {
                            out.extend_from_slice(&[0xAB; 3]);
                        }
                    }
                }
            }
        }
        // Out-of-line values: BitsPerSample, TileOffsets, TileByteCounts.
        let bps_at = u32::try_from(out.len()).unwrap();
        for _ in 0..3 {
            out.extend_from_slice(&8u16.to_le_bytes());
        }
        let offs_at = u32::try_from(out.len()).unwrap();
        for o in &offsets {
            out.extend_from_slice(&o.to_le_bytes());
        }
        let counts_at = u32::try_from(out.len()).unwrap();
        for _ in 0..n {
            out.extend_from_slice(&u32::try_from(tile_len).unwrap().to_le_bytes());
        }
        if out.len() % 2 == 1 {
            out.push(0);
        }
        let ifd_at = u32::try_from(out.len()).unwrap();
        // (tag, type 3=SHORT 4=LONG, count, value)
        let entries: [(u16, u16, u32, u32); 12] = [
            (256, 4, 1, w),
            (257, 4, 1, h),
            (258, 3, 3, bps_at),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (277, 3, 1, 3),
            (284, 3, 1, 1),
            (322, 4, 1, tile),
            (323, 4, 1, tile),
            (324, 4, u32::try_from(n).unwrap(), offs_at),
            (325, 4, u32::try_from(n).unwrap(), counts_at),
            (274, 3, 1, 1),
        ];
        let mut sorted = entries.to_vec();
        sorted.sort_by_key(|e| e.0);
        out.extend_from_slice(&u16::try_from(sorted.len()).unwrap().to_le_bytes());
        for (tag, ty, count, value) in sorted {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&ty.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out[4..8].copy_from_slice(&ifd_at.to_le_bytes());
        out
    }

    /// Like [`tiled_rgb8_tiff`], but the `ImageWidth` tag (256) lies: it declares
    /// `declared_w`, far larger than the actual tiled data (built from `w`/`h`/`tile`).
    /// Simulates a hostile tiled TIFF claiming a huge frame while only shipping a
    /// handful of real tiles.
    fn tiled_rgb8_tiff_hostile_width(
        w: u32,
        h: u32,
        tile: u32,
        declared_w: u32,
        img: &[u8],
    ) -> Vec<u8> {
        let mut bytes = tiled_rgb8_tiff(w, h, tile, img);
        // Patch the little-endian u32 value of the ImageWidth (256) IFD entry in place.
        let ifd_at = usize::try_from(u32::from_le_bytes(bytes[4..8].try_into().unwrap())).unwrap();
        let n_entries = usize::from(u16::from_le_bytes(
            bytes[ifd_at..ifd_at + 2].try_into().unwrap(),
        ));
        let entries_start = ifd_at + 2;
        for i in 0..n_entries {
            let off = entries_start + i * 12;
            let tag = u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap());
            if tag == 256 {
                bytes[off + 8..off + 12].copy_from_slice(&declared_w.to_le_bytes());
                return bytes;
            }
        }
        panic!("ImageWidth tag not found");
    }

    #[test]
    fn tile_with_hostile_declared_width_does_not_allocate_unbounded_and_is_corrupt() {
        // A real 32x32 tiled image (2x2 tiles of 16x16) but claiming ImageWidth
        // 1_000_000: before the fix, the tile band buffer was
        // `declared_w * bpp * tile_h` bytes -- gigabytes here -- allocated up front.
        // With rows pushed as spans straight into the (correctly, fitted-size) scaler,
        // no such allocation happens; decode instead runs out of real tile data for
        // most of the declared frame and reports `CorruptImage`, not an OOM or panic.
        let img = gradient(32, 32);
        let bytes = tiled_rgb8_tiff_hostile_width(32, 32, 16, 1_000_000, &img);
        let f = frame(1920, 1080);
        let err = decode_tiff(&mut Cursor::new(bytes), &f).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn tiled_tiff_matches_strips_pixel_exact() {
        // 40x30 with 16x16 tiles: 3x2 tiles, right and bottom edge tiles padded.
        let img = gradient(40, 30);
        let tiled = tiled_rgb8_tiff(40, 30, 16, &img);
        let strips = rgb8_tiff(40, 30, Compression::Uncompressed);
        let f = frame(1920, 1080);
        let a = decode_tiff(&mut Cursor::new(tiled.clone()), &f).unwrap();
        let b = decode_tiff(&mut Cursor::new(strips), &f).unwrap();
        assert_eq!((a.pixels.width, a.pixels.height), (40, 30));
        assert_eq!(a.pixels.data, img);
        assert_eq!(a.pixels.data, b.pixels.data);
        assert_eq!(a.source_size, Some((40, 30)));
        // Downscaled tile path equals the downscaled strip path too.
        let small = frame(20, 15);
        let a = decode_tiff(&mut Cursor::new(tiled), &small).unwrap();
        let b = decode_tiff(
            &mut Cursor::new(rgb8_tiff(40, 30, Compression::Uncompressed)),
            &small,
        )
        .unwrap();
        assert_eq!((a.pixels.width, a.pixels.height), (20, 15));
        assert_eq!(a.pixels.data, b.pixels.data);
    }

    #[test]
    fn rgb8_strips_decode_exact_size() {
        let bytes = rgb8_tiff(8, 6, Compression::Uncompressed);
        let mut cur = Cursor::new(bytes);
        let out = decode_tiff(&mut cur, &frame(8, 6)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (8, 6));
        assert_eq!(out.orientation, Orientation::Up);
    }

    #[test]
    fn rgb8_deflate_strips_decode() {
        let bytes = rgb8_tiff(8, 6, Compression::Deflate(DeflateLevel::default()));
        let mut cur = Cursor::new(bytes);
        let out = decode_tiff(&mut cur, &frame(8, 6)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (8, 6));
    }

    #[test]
    fn rgb8_lzw_strips_decode() {
        let bytes = rgb8_tiff(8, 6, Compression::Lzw);
        let mut cur = Cursor::new(bytes);
        let out = decode_tiff(&mut cur, &frame(8, 6)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (8, 6));
    }

    #[test]
    fn gray16_decodes() {
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
            let data: Vec<u16> = (0..(4 * 4)).map(|i| i * 4096).collect();
            enc.write_image::<Gray16>(4, 4, &data).unwrap();
        }
        let mut cur = Cursor::new(buf);
        let out = decode_tiff(&mut cur, &frame(4, 4)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (4, 4));
    }

    #[test]
    fn rgba_over_white_composites() {
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
            // Fully transparent black pixel -> composited white.
            let data: Vec<u8> = vec![0, 0, 0, 0];
            enc.write_image::<RGBA8>(1, 1, &data).unwrap();
        }
        let mut cur = Cursor::new(buf);
        let out = decode_tiff(&mut cur, &frame(1, 1)).unwrap();
        assert_eq!(out.pixels.data, vec![255, 255, 255]);
    }

    #[test]
    fn downscale_never_upscales_and_hits_exact_dims() {
        let bytes = rgb8_tiff(20, 10, Compression::Uncompressed);
        let mut cur = Cursor::new(bytes);
        // Frame larger than the source: must not upscale.
        let out = decode_tiff(&mut cur, &frame(2560, 1440)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (20, 10));

        let bytes = rgb8_tiff(2000, 1000, Compression::Uncompressed);
        let mut cur = Cursor::new(bytes);
        let out = decode_tiff(&mut cur, &frame(1000, 500)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (1000, 500));
    }

    #[test]
    fn orientation_tag_is_returned() {
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
            let data = vec![0u8; 2 * 2 * 3];
            let mut image = enc.new_image::<RGB8>(2, 2).unwrap();
            image.encoder().write_tag(Tag::Orientation, 6u16).unwrap();
            image.write_data(&data).unwrap();
        }
        let mut cur = Cursor::new(buf);
        let out = decode_tiff(&mut cur, &frame(2, 2)).unwrap();
        assert_eq!(out.orientation, Orientation::Right);
    }

    #[test]
    fn cmyk_converts_to_rgb() {
        use tiff::encoder::colortype::CMYK8;
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
            // Full black ink + full black channel -> black RGB.
            let data: Vec<u8> = vec![0, 0, 0, 255];
            enc.write_image::<CMYK8>(1, 1, &data).unwrap();
        }
        let mut cur = Cursor::new(buf);
        let out = decode_tiff(&mut cur, &frame(1, 1)).unwrap();
        assert_eq!(out.pixels.data, vec![0, 0, 0]);
    }

    #[test]
    fn cmyk_chunk_with_a_partial_pixel_is_corrupt() {
        // A CMYK chunk whose byte count is not a multiple of 4 used to drop
        // the trailing bytes silently; it must be `CorruptImage`.
        for len in [1usize, 2, 3, 5, 7, 9] {
            let err = cmyk_to_rgb8(&vec![7u8; len]).unwrap_err();
            assert_eq!(err.code(), ErrorCode::CorruptImage, "len {len}");
        }
        assert_eq!(cmyk_to_rgb8(&[]).unwrap(), Vec::<u8>::new());
        // Whole pixels still convert: white paper, full cyan, full key.
        let rgb = cmyk_to_rgb8(&[0, 0, 0, 0, 255, 0, 0, 0, 0, 0, 0, 255]).unwrap();
        assert_eq!(rgb, vec![255, 255, 255, 0, 255, 255, 0, 0, 0]);
    }

    #[test]
    fn dng_version_tag_is_unsupported_format() {
        // A DNG's IFD0 often holds a small RGB preview, not the actual photo; decoding it
        // as the photo would silently produce a tiny wrong image, so DNGVersion (50706)
        // must route to the platform decoder via `UnsupportedFormat`, not decode here.
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
            let data = vec![0u8; 2 * 2 * 3];
            let mut image = enc.new_image::<RGB8>(2, 2).unwrap();
            image
                .encoder()
                .write_tag(Tag::Unknown(50706), &[1u8, 4, 0, 0][..])
                .unwrap();
            image.write_data(&data).unwrap();
        }
        let mut cur = Cursor::new(buf);
        let err = decode_tiff(&mut cur, &frame(2, 2)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnsupportedFormat);
    }

    #[test]
    fn unsupported_photometric_is_unsupported_format() {
        // Photometric 32803 (CFA, raw Bayer data) is a feature the `tiff` crate declines
        // to decode; that must surface as `UnsupportedFormat` (platform fallback), not a
        // false `CorruptImage`.
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
            let data = vec![0u16; 2 * 2];
            let mut image = enc.new_image::<Gray16>(2, 2).unwrap();
            image
                .encoder()
                .write_tag(Tag::PhotometricInterpretation, 32803u16)
                .unwrap();
            image.write_data(&data).unwrap();
        }
        let mut cur = Cursor::new(buf);
        let err = decode_tiff(&mut cur, &frame(2, 2)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnsupportedFormat);
    }

    #[test]
    fn truncated_file_is_corrupt_image() {
        let mut bytes = rgb8_tiff(8, 6, Compression::Uncompressed);
        bytes.truncate(bytes.len() - 20);
        let mut cur = Cursor::new(bytes);
        let err = decode_tiff(&mut cur, &frame(8, 6)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn not_a_tiff_is_corrupt_image() {
        let mut cur = Cursor::new(vec![0u8; 16]);
        let err = decode_tiff(&mut cur, &frame(8, 6)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
    }

    // The `tiff` encoder in this crate version does not expose a tiled-write API, so a
    // genuinely tiled source is not exercised here; the tile path above is covered by the
    // strip tests only for pixel correctness. Gap noted per the task brief.

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "heavy: 8000x6000 TIFF; run with --release, one at a time"]
    fn large_tiff_peak_rss() {
        let _guard = crate::decode_mem_test::ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Strip-streamed source on disk, decoded in a child process: asserts the peak RSS
        // (the in-process high-water mark would include the generator).
        let dir = std::env::var_os("IE_BIG_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(
                    std::env::var_os("HOME").unwrap_or_else(|| std::env::temp_dir().into()),
                )
                .join(".cache/pp-tmp")
            });
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("pp_decode_tiff_large_{}.tiff", std::process::id()));
        crate::decode_mem_test::write_tiff(&path, 8000, 6000, false);
        let (kb, res) = crate::decode_mem_test::child_peak(&path, "tiff");
        let _ = std::fs::remove_file(&path);
        let base = crate::decode_mem_test::baseline_kb();
        eprintln!(
            "PEAK tiff_large: {kb} kB, baseline {base} kB, over baseline {} kB",
            kb.saturating_sub(base)
        );
        assert!(res.starts_with("ok "), "{res}");
        assert!(kb < crate::decode_mem_test::BOUND_KB, "peak {kb} kB");
    }
}
