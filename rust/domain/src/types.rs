//! Capture metadata and image value types (2.4).

use std::fmt;

use crate::PortError;

/// Where a [`GpsFix`] came from. A fix has exactly one source (never mixed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpsSource {
    Host,
    Exif,
}

/// One location fix taken whole from a single source. Values are redacted from
/// Debug. `accuracy_m` is `None` when the source gave no accuracy (unknown).
#[derive(Clone, Copy, PartialEq)]
pub struct GpsFix {
    pub lat: f64,
    pub lon: f64,
    pub accuracy_m: Option<f32>,
    pub source: GpsSource,
}

impl fmt::Debug for GpsFix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpsFix")
            .field("lat", &"<redacted>")
            .field("lon", &"<redacted>")
            .field("accuracy_m", &self.accuracy_m.map(|_| "<redacted>"))
            .field("source", &self.source)
            .finish()
    }
}

/// EXIF wall-clock capture time. `local_unix_ms` is the wall-clock fields encoded
/// as if they were UTC; `utc_offset_min` is the EXIF `OffsetTimeOriginal` when
/// present. Without an offset the time is local with unknown offset, never UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureTime {
    pub local_unix_ms: i64,
    pub utc_offset_min: Option<i16>,
}

impl CaptureTime {
    /// UTC unix milliseconds; `None` when the offset is unknown.
    pub fn utc_unix_ms(&self) -> Option<i64> {
        let off = i64::from(self.utc_offset_min?).checked_mul(60_000)?;
        self.local_unix_ms.checked_sub(off)
    }
}

/// Capture-time metadata for one photo. GPS is redacted from Debug. Host fields
/// are authoritative; `exif_*` fields are advisory values read from the photo.
#[derive(Clone, PartialEq)]
pub struct CaptureMeta {
    pub user: String,
    pub device: String,
    pub outlet: String,
    pub gps: Option<GpsFix>,
    pub phone_time_unix_ms: i64,
    pub gps_time_unix_ms: Option<i64>,
    pub imported: bool,
    pub exif_capture_time: Option<CaptureTime>,
    pub exif_make: Option<String>,
    pub exif_model: Option<String>,
}

// Custom Debug: GpsFix redacts itself; everything else is operational metadata.
impl fmt::Debug for CaptureMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureMeta")
            .field("user", &self.user)
            .field("device", &self.device)
            .field("outlet", &self.outlet)
            .field("gps", &self.gps)
            .field("phone_time_unix_ms", &self.phone_time_unix_ms)
            .field("gps_time_unix_ms", &self.gps_time_unix_ms)
            .field("imported", &self.imported)
            .field("exif_capture_time", &self.exif_capture_time)
            .field("exif_make", &self.exif_make)
            .field("exif_model", &self.exif_model)
            .finish()
    }
}

/// Memory layout of a [`PixelBuf`] row. Alpha is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgb8,
    /// Android `ARGB_8888` bytes in memory (R, G, B, A).
    Rgba8,
    /// iOS (B, G, R, A).
    Bgra8,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Rgb8 => 3,
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => 4,
        }
    }
}

/// Decoded pixel buffer; bytes are never printed. `stride` is bytes per row
/// (>= `width * bytes_per_pixel`; the last row may omit its padding). Only
/// packed `Rgb8` (`stride == width * 3`) goes past the pipeline entry.
#[derive(Clone, PartialEq, Eq)]
pub struct PixelBuf {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub stride: usize,
    pub data: Vec<u8>,
}

impl PixelBuf {
    /// Tightly packed RGB8 buffer.
    pub fn rgb8(width: u32, height: u32, data: Vec<u8>) -> Self {
        let stride = usize::try_from(width)
            .unwrap_or(usize::MAX)
            .saturating_mul(3);
        PixelBuf {
            width,
            height,
            format: PixelFormat::Rgb8,
            stride,
            data,
        }
    }

    /// True for a tightly packed RGB8 buffer whose data length is exact.
    pub fn is_packed_rgb8(&self) -> bool {
        let (Ok(w), Ok(h)) = (usize::try_from(self.width), usize::try_from(self.height)) else {
            return false;
        };
        self.format == PixelFormat::Rgb8
            && w.checked_mul(3) == Some(self.stride)
            && w.checked_mul(h)
                .and_then(|n| n.checked_mul(3))
                .is_some_and(|n| n == self.data.len())
    }

    /// Converts once to packed RGB8 (alpha dropped, BGR swapped, padding removed).
    /// Already-packed input is moved, not copied. Bad geometry or short data is an
    /// error, never a panic.
    pub fn into_packed_rgb8(self) -> Result<PixelBuf, PortError> {
        let bad = || PortError::DecodeFailed { step: "pixel_buf" };
        let w = usize::try_from(self.width).map_err(|_| bad())?;
        let h = usize::try_from(self.height).map_err(|_| bad())?;
        let bpp = self.format.bytes_per_pixel();
        let row = w.checked_mul(bpp).ok_or_else(bad)?;
        let packed = w.checked_mul(3).ok_or_else(bad)?;
        // Already packed: moved untouched; each consumer checks the exact length.
        if self.format == PixelFormat::Rgb8 && self.stride == packed {
            return Ok(self);
        }
        if w == 0 || h == 0 || self.stride < row {
            return Err(bad());
        }
        let need = (h - 1)
            .checked_mul(self.stride)
            .and_then(|n| n.checked_add(row))
            .ok_or_else(bad)?;
        if self.data.len() < need {
            return Err(bad());
        }
        let mut out = Vec::with_capacity(packed.checked_mul(h).ok_or_else(bad)?);
        for y in 0..h {
            let start = y * self.stride;
            let line = self.data.get(start..start + row).ok_or_else(bad)?;
            match self.format {
                PixelFormat::Rgb8 => out.extend_from_slice(line),
                PixelFormat::Rgba8 => {
                    for &[r, g, b, _] in line.as_chunks::<4>().0 {
                        out.extend_from_slice(&[r, g, b]);
                    }
                }
                PixelFormat::Bgra8 => {
                    for &[b, g, r, _] in line.as_chunks::<4>().0 {
                        out.extend_from_slice(&[r, g, b]);
                    }
                }
            }
        }
        Ok(PixelBuf::rgb8(self.width, self.height, out))
    }
}

// Custom Debug: never print pixel bytes, only dimensions/len.
impl fmt::Debug for PixelBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PixelBuf")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .field("stride", &self.stride)
            .field("len", &self.data.len())
            .finish()
    }
}

/// EXIF orientation, all eight values. Names follow the display transform that
/// makes the photo upright: `Right` = EXIF 6 (rotate 90 clockwise), `Left` = 8,
/// `Down` = 3 (180), `FlipH` = 2, `FlipV` = 4, `Transpose` = 5 (mirror over the
/// main diagonal), `Transverse` = 7 (mirror over the anti-diagonal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Up,
    Down,
    Left,
    Right,
    FlipH,
    FlipV,
    Transpose,
    Transverse,
}

impl Orientation {
    /// True when width and height swap.
    pub const fn swaps_axes(self) -> bool {
        matches!(
            self,
            Orientation::Left
                | Orientation::Right
                | Orientation::Transpose
                | Orientation::Transverse
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Heic,
    Avif,
    Png,
    Webp,
    Gif,
    Bmp,
    Tiff,
}

/// EXIF metadata as parsed by the decoder adapter. GPS is redacted from Debug,
/// same rationale as `CaptureMeta`: optional fields are `None` when EXIF lacks them.
#[derive(Clone, PartialEq)]
pub struct CaptureExif {
    pub orientation: Orientation,
    pub capture_time: Option<CaptureTime>,
    /// Complete EXIF fix (lat and lon both present), source `Exif`.
    pub gps: Option<GpsFix>,
    pub make: Option<String>,
    pub model: Option<String>,
}

impl CaptureExif {
    /// All fields absent/default; `orientation` is `Up`. Used by fakes and as a
    /// fallback when a decoder cannot supply EXIF.
    pub const fn empty() -> Self {
        CaptureExif {
            orientation: Orientation::Up,
            capture_time: None,
            gps: None,
            make: None,
            model: None,
        }
    }
}

// Custom Debug: redact GPS coordinates, same rule as `CaptureMeta`.
impl fmt::Debug for CaptureExif {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureExif")
            .field("orientation", &self.orientation)
            .field("capture_time", &self.capture_time)
            .field("gps", &self.gps)
            .field("make", &self.make)
            .field("model", &self.model)
            .finish()
    }
}

/// Source handed to `compress_photo`. `Path` goes through the `Decoder` port
/// (CLI/server); `Reduced` is supplied by the phone shim, which decodes cheaply
/// itself and skips the port.
#[derive(Clone, PartialEq)]
pub enum PhotoSource {
    Path(std::path::PathBuf),
    Reduced {
        pixels: PixelBuf,
        orientation: Orientation,
        exif: CaptureExif,
    },
}

// Custom Debug: never print pixel bytes (delegates to PixelBuf's own redaction).
impl fmt::Debug for PhotoSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PhotoSource::Path(p) => f.debug_tuple("Path").field(p).finish(),
            PhotoSource::Reduced {
                pixels,
                orientation,
                exif,
            } => f
                .debug_struct("Reduced")
                .field("pixels", pixels)
                .field("orientation", orientation)
                .field("exif", exif)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta() -> CaptureMeta {
        CaptureMeta {
            user: "u1".into(),
            device: "pixel-9".into(),
            outlet: "outlet-7".into(),
            gps: Some(GpsFix {
                lat: 51.5074,
                lon: -0.1278,
                accuracy_m: Some(5.25),
                source: GpsSource::Host,
            }),
            phone_time_unix_ms: 1_700_000_000_000,
            gps_time_unix_ms: Some(1_700_000_000_500),
            imported: false,
            exif_capture_time: None,
            exif_make: None,
            exif_model: None,
        }
    }

    #[test]
    fn capture_meta_debug_redacts_gps() {
        let dbg = format!("{:?}", sample_meta());
        assert!(!dbg.contains("51.5074"));
        assert!(!dbg.contains("-0.1278"));
        assert!(!dbg.contains("5.25"));
        assert!(dbg.contains("redacted"));
        assert!(dbg.contains("outlet-7"));
    }

    #[test]
    fn capture_exif_debug_redacts_gps_present_only() {
        let exif = CaptureExif {
            orientation: Orientation::Left,
            capture_time: Some(CaptureTime {
                local_unix_ms: 1_700_000_000_000,
                utc_offset_min: Some(120),
            }),
            gps: Some(GpsFix {
                lat: 51.5,
                lon: -0.1,
                accuracy_m: Some(4.0),
                source: GpsSource::Exif,
            }),
            make: Some("Acme".into()),
            model: Some("Pixel-9".into()),
        };
        let dbg = format!("{exif:?}");
        assert!(!dbg.contains("51.5"));
        assert!(!dbg.contains("-0.1"));
        assert!(dbg.contains("redacted"));
        assert!(dbg.contains("Pixel-9"));

        let empty = CaptureExif::empty();
        assert!(format!("{empty:?}").contains("None"));
    }

    #[test]
    fn capture_time_utc_only_with_offset() {
        let with = CaptureTime {
            local_unix_ms: 7_200_000,
            utc_offset_min: Some(120),
        };
        assert_eq!(with.utc_unix_ms(), Some(0));
        let without = CaptureTime {
            local_unix_ms: 7_200_000,
            utc_offset_min: None,
        };
        assert_eq!(without.utc_unix_ms(), None);
    }

    #[test]
    fn photo_source_debug_hides_pixel_bytes() {
        let src = PhotoSource::Reduced {
            pixels: PixelBuf::rgb8(2, 1, vec![7, 7, 7, 7, 7, 7]),
            orientation: Orientation::Up,
            exif: CaptureExif::empty(),
        };
        let dbg = format!("{src:?}");
        assert!(!dbg.contains('7'));
        assert!(dbg.contains("Reduced"));

        let path = PhotoSource::Path("/tmp/x.jpg".into());
        assert!(format!("{path:?}").contains("Path"));
    }

    #[test]
    fn pixel_buf_debug_hides_bytes() {
        let buf = PixelBuf::rgb8(2, 1, vec![9, 9, 9, 9, 9, 9]);
        let dbg = format!("{buf:?}");
        assert!(!dbg.contains('9'));
        assert!(dbg.contains("len"));
    }

    fn padded(format: PixelFormat) -> PixelBuf {
        // 2x2, stride 12 (8 px bytes + 4 padding), last row unpadded is also valid.
        let px = |i: u8| match format {
            PixelFormat::Bgra8 => [i + 2, i + 1, i, 255],
            _ => [i, i + 1, i + 2, 255],
        };
        let mut data = Vec::new();
        for (row, base) in [(0u8, 10u8), (1, 20)] {
            let _ = row;
            data.extend_from_slice(&px(base));
            data.extend_from_slice(&px(base + 3));
            data.extend_from_slice(&[0xEE; 4]);
        }
        PixelBuf {
            width: 2,
            height: 2,
            format,
            stride: 12,
            data,
        }
    }

    #[test]
    fn rgba_and_bgra_with_padding_convert_to_same_rgb8() {
        let want = PixelBuf::rgb8(2, 2, vec![10, 11, 12, 13, 14, 15, 20, 21, 22, 23, 24, 25]);
        assert_eq!(padded(PixelFormat::Rgba8).into_packed_rgb8().unwrap(), want);
        assert_eq!(padded(PixelFormat::Bgra8).into_packed_rgb8().unwrap(), want);
    }

    #[test]
    fn padded_rgb8_is_repacked_and_packed_is_moved() {
        let mut data = vec![1, 2, 3, 4, 5, 6, 0, 0];
        data.extend_from_slice(&[7, 8, 9, 10, 11, 12]); // last row without padding
        let b = PixelBuf {
            width: 2,
            height: 2,
            format: PixelFormat::Rgb8,
            stride: 8,
            data,
        };
        let out = b.into_packed_rgb8().unwrap();
        assert!(out.is_packed_rgb8());
        assert_eq!(out.data, (1..=12).collect::<Vec<u8>>());
        let packed = PixelBuf::rgb8(1, 1, vec![1, 2, 3]);
        assert_eq!(packed.clone().into_packed_rgb8().unwrap(), packed);
    }

    #[test]
    fn bad_geometry_is_an_error_not_a_panic() {
        let short = PixelBuf {
            width: 2,
            height: 2,
            format: PixelFormat::Rgba8,
            stride: 8,
            data: vec![0; 15],
        };
        assert!(short.into_packed_rgb8().is_err());
        let small_stride = PixelBuf {
            width: 2,
            height: 1,
            format: PixelFormat::Rgba8,
            stride: 7,
            data: vec![0; 8],
        };
        assert!(small_stride.into_packed_rgb8().is_err());
        let zero = PixelBuf {
            width: 0,
            height: 0,
            format: PixelFormat::Rgba8,
            stride: 0,
            data: vec![],
        };
        assert!(zero.into_packed_rgb8().is_err());
        let huge = PixelBuf {
            width: u32::MAX,
            height: u32::MAX,
            format: PixelFormat::Bgra8,
            stride: usize::MAX,
            data: vec![],
        };
        assert!(huge.into_packed_rgb8().is_err());
    }
}
