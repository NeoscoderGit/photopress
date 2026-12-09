//! Round 1 of `compress_photo` over the ports: decode, orient, resize
//! (never upscale), size-capped encode, hash, preview. One photo at a time.

pub mod rebuild;

use std::borrow::Cow;
use std::fmt;

use crate::codec::SizeFlag;
use crate::error::CoreError;
use crate::hash::sha256;
use crate::ports::{Decoder, Encoder, FramedDecode, LayeredEncoder, Orienter, ReadSeek, Resizer};
use crate::rate::rate_control;
use crate::sniff::sniff;
use photopress_domain::{
    Assembly, CaptureExif, CaptureMeta, CompressSettings, GpsFix, GpsSource, ImageFormat,
    LayerMode, Orientation, PixelBuf, PortError, RateControl, Sha256Digest,
};
use std::io::{Cursor, Read, SeekFrom};

/// Where round 1 gets its pixels. `Encoded` and `Stream` go through the
/// `Decoder` port (`Stream` reads a file without holding it whole);
/// `Reduced` is what the phone shim supplies and skips it.
pub enum Round1Input<'a> {
    Encoded {
        bytes: &'a [u8],
        format: ImageFormat,
    },
    Stream {
        source: &'a mut dyn ReadSeek,
        format: ImageFormat,
    },
    Reduced {
        pixels: PixelBuf,
        orientation: Orientation,
        exif: CaptureExif,
    },
}

/// Host-provided metadata (authoritative). A host fix needs both `gps_lat` and
/// `gps_lon`; otherwise the EXIF fix is used whole (never mixed field by field).
#[derive(Clone, PartialEq)]
pub struct MetaHint {
    pub user: String,
    pub device: String,
    pub outlet: String,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
    pub gps_accuracy_m: Option<f32>,
    pub phone_time_unix_ms: i64,
    pub gps_time_unix_ms: Option<i64>,
    pub imported: bool,
}

/// Ports used by round 1.
pub struct Round1Ports<'a> {
    pub decoder: &'a dyn Decoder,
    pub orienter: &'a dyn Orienter,
    pub resizer: &'a dyn Resizer,
    pub encoder: &'a dyn Encoder,
    /// Makes the `SeparateBase` thumbnail. `None` builds it from `resizer` and `encoder` with the
    /// same recipe (long edge `base_thumb_long_edge_px`, never upscaled, quality `base_level`).
    pub layered: Option<&'a dyn LayeredEncoder>,
}

/// Round 1 result. `encoded` is the full evidence file: no metadata, `digest` over it only. With
/// `SeparateBase` the independent thumbnail is `base` (layer 0) and `encoded` is layer 1.
#[derive(Clone, PartialEq)]
pub struct Round1Output {
    pub encoded: Vec<u8>,
    /// Layer 0 under `SeparateBase`; `None` for `Off`. Not part of `digest`.
    pub base: Option<Vec<u8>>,
    /// `Single` for `Off`, `Separate` for `SeparateBase`.
    pub assembly: Assembly,
    /// Quality level of the kept encode.
    pub level: u8,
    /// Encodes run for this photo, discarded probes included.
    pub encodes: u8,
    pub flags: Vec<SizeFlag>,
    pub digest: Sha256Digest,
    pub preview: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub meta: CaptureMeta,
}

// Manual Debug (privacy): byte lengths only, GPS redacted, never photo bytes.
impl fmt::Debug for Round1Input<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Round1Input::Encoded { bytes, format } => f
                .debug_struct("Encoded")
                .field("len", &bytes.len())
                .field("format", format)
                .finish(),
            Round1Input::Stream { format, .. } => {
                f.debug_struct("Stream").field("format", format).finish()
            }
            Round1Input::Reduced {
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

impl fmt::Debug for MetaHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let red = |present: bool| if present { "<redacted>" } else { "None" };
        f.debug_struct("MetaHint")
            .field("user", &self.user)
            .field("device", &self.device)
            .field("outlet", &self.outlet)
            .field("gps_lat", &red(self.gps_lat.is_some()))
            .field("gps_lon", &red(self.gps_lon.is_some()))
            .field("gps_accuracy_m", &red(self.gps_accuracy_m.is_some()))
            .field("phone_time_unix_ms", &self.phone_time_unix_ms)
            .field("gps_time_unix_ms", &red(self.gps_time_unix_ms.is_some()))
            .field("imported", &self.imported)
            .finish()
    }
}

impl fmt::Debug for Round1Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Round1Output")
            .field("encoded_len", &self.encoded.len())
            .field("base_len", &self.base.as_ref().map(Vec::len))
            .field("assembly", &self.assembly)
            .field("level", &self.level)
            .field("encodes", &self.encodes)
            .field("flags", &self.flags)
            .field("digest", &self.digest)
            .field("preview_len", &self.preview.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("meta", &self.meta)
            .finish()
    }
}

fn port(step: &'static str) -> impl Fn(PortError) -> CoreError {
    move |source| CoreError::Port { source, step }
}

/// Resizes only when the long edge exceeds `max_edge` (no upscale). Consumes
/// `src`, so the larger buffer is freed as soon as the smaller one exists.
fn shrink(
    resizer: &dyn Resizer,
    src: PixelBuf,
    max_edge: u32,
    step: &'static str,
) -> Result<PixelBuf, CoreError> {
    if src.width.max(src.height) <= max_edge {
        return Ok(src);
    }
    resizer.resize(&src, max_edge).map_err(port(step))
}

/// Like `shrink` but borrows: no copy when `src` is already small enough.
fn shrink_ref<'a>(
    resizer: &dyn Resizer,
    src: &'a PixelBuf,
    max_edge: u32,
    step: &'static str,
) -> Result<Cow<'a, PixelBuf>, CoreError> {
    if src.width.max(src.height) <= max_edge {
        return Ok(Cow::Borrowed(src));
    }
    resizer
        .resize(src, max_edge)
        .map(Cow::Owned)
        .map_err(port(step))
}

impl Round1Output {
    /// Layers in pack order (index 0 = base): `[base, encoded]` or `[encoded]`.
    pub fn layers(&self) -> Vec<&[u8]> {
        self.base
            .iter()
            .map(Vec::as_slice)
            .chain(std::iter::once(self.encoded.as_slice()))
            .collect()
    }
}

/// The `SeparateBase` thumbnail of `src` (layer 0), via the layered port or, without one, the
/// resizer and encoder ports.
fn thumbnail(
    ports: &Round1Ports<'_>,
    src: &PixelBuf,
    settings: &CompressSettings,
) -> Result<Vec<u8>, CoreError> {
    if let Some(layered) = ports.layered {
        return layered
            .encode_thumbnail(src, settings)
            .map_err(port("thumbnail"));
    }
    let small = shrink_ref(
        ports.resizer,
        src,
        settings.base_thumb_long_edge_px,
        "thumbnail_resize",
    )?;
    ports
        .encoder
        .encode(
            small.as_ref(),
            &CompressSettings {
                avif_level: settings.base_level,
                ..settings.clone()
            },
        )
        .map_err(port("thumbnail"))
}

/// `settings` with the byte target reduced by the thumbnail, so the thumbnail counts toward the
/// total (spec "Size cap on the total"). Saturates at 0; the policy then flags `OverSizeCap`.
fn net_of_base(settings: &CompressSettings, base_len: usize) -> CompressSettings {
    let sub = |n: u32| n.saturating_sub(u32::try_from(base_len).unwrap_or(u32::MAX));
    let mut s = settings.clone();
    match &mut s.rate_control {
        RateControl::TargetBytes(t) => t.bytes = sub(t.bytes),
        RateControl::FixedLevel => s.size_cap_bytes = sub(s.size_cap_bytes),
    }
    s
}

fn valid_coord(v: f64, max: f64) -> bool {
    v.is_finite() && v.abs() <= max
}

/// One whole fix from one source: the host's when it has a valid lat and lon,
/// else the EXIF one, else `None`. Fields of the two sources are never combined.
fn pick_gps(hint: &MetaHint, exif: &CaptureExif) -> Option<GpsFix> {
    match (hint.gps_lat, hint.gps_lon) {
        (Some(lat), Some(lon)) if valid_coord(lat, 90.0) && valid_coord(lon, 180.0) => {
            Some(GpsFix {
                lat,
                lon,
                accuracy_m: hint.gps_accuracy_m,
                source: GpsSource::Host,
            })
        }
        _ => exif.gps.map(|g| GpsFix {
            source: GpsSource::Exif,
            ..g
        }),
    }
}

/// Host fields stay authoritative; EXIF values are kept separately as advisory.
fn merge_meta(hint: &MetaHint, exif: &CaptureExif) -> CaptureMeta {
    CaptureMeta {
        user: hint.user.clone(),
        device: hint.device.clone(),
        outlet: hint.outlet.clone(),
        gps: pick_gps(hint, exif),
        phone_time_unix_ms: hint.phone_time_unix_ms,
        gps_time_unix_ms: hint.gps_time_unix_ms,
        imported: hint.imported,
        exif_capture_time: exif.capture_time,
        exif_make: exif.make.clone(),
        exif_model: exif.model.clone(),
    }
}

/// Bytes read to identify the format.
const SNIFF_LEN: usize = 32;
/// Shortest head that rules out every signature (longest is the `ftyp` brand at 8..12).
const SNIFF_CONCLUSIVE: usize = 12;

/// The decode format by signature, not by what the caller passed. Formats without a Rust
/// route (AVIF, HEIC, JXL) and unknown input are `UnsupportedFormat`. A head too short to be
/// conclusive keeps the caller's format so the decoder's own error (or success) is unchanged.
fn route_format(head: &[u8], given: ImageFormat) -> Result<ImageFormat, PortError> {
    if head.len() < SNIFF_CONCLUSIVE {
        return Ok(given);
    }
    sniff(head)?
        .decodable()
        .ok_or(PortError::UnsupportedFormat { step: "sniff" })
}

/// Reads up to `SNIFF_LEN` bytes from the start, then rewinds to the start.
fn read_head(source: &mut dyn ReadSeek) -> Result<Vec<u8>, PortError> {
    let io = || PortError::DecodeFailed { step: "read_head" };
    source.seek(SeekFrom::Start(0)).map_err(|_| io())?;
    let mut head = Vec::with_capacity(SNIFF_LEN);
    source
        .take(u64::try_from(SNIFF_LEN).unwrap_or(32))
        .read_to_end(&mut head)
        .map_err(|_| io())?;
    source.seek(SeekFrom::Start(0)).map_err(|_| io())?;
    Ok(head)
}

/// Round 1: decode (reduced, long edge at least the frame's), orient unless `Up`, fit into
/// `settings.frame` (never upscaled), encode under the size cap, hash the final bytes, build the JPEG preview from the
/// already-resized buffer. Output bytes carry no metadata.
pub fn round1(
    input: Round1Input<'_>,
    hint: &MetaHint,
    settings: &CompressSettings,
    ports: &Round1Ports<'_>,
) -> Result<Round1Output, CoreError> {
    settings.validate().map_err(|source| CoreError::Domain {
        source,
        step: "settings",
    })?;
    if settings.layering == LayerMode::Layered {
        // `Split` is not shipped (design notes, groups 2-3); same step as the adapter's error.
        return Err(port("layered")(PortError::EncodeFailed {
            step: "layered_unsupported",
        }));
    }
    let decoded = match input {
        Round1Input::Encoded { bytes, format } => {
            let format = route_format(bytes.get(..SNIFF_LEN).unwrap_or(bytes), format)
                .map_err(port("decode"))?;
            ports
                .decoder
                .decode_for_frame(&mut Cursor::new(bytes), format, &settings.frame)
                .map_err(port("decode"))?
        }
        Round1Input::Stream { source, format } => {
            let head = read_head(source).map_err(port("decode"))?;
            let format = route_format(&head, format).map_err(port("decode"))?;
            ports
                .decoder
                .decode_for_frame(source, format, &settings.frame)
                .map_err(port("decode"))?
        }
        Round1Input::Reduced {
            pixels,
            orientation,
            exif,
        } => FramedDecode {
            pixels,
            orientation,
            exif,
            source_size: None,
        },
    };
    let (orientation, exif, source_size) = (decoded.orientation, decoded.exif, decoded.source_size);
    // Convert once to packed RGB8 (a move when already packed); everything after
    // this point assumes that layout.
    let pixels = decoded
        .pixels
        .into_packed_rgb8()
        .map_err(port("pixel_format"))?;
    // Shrink first (consumes the decoded buffer), then rotate the small one: the
    // fit is orientation-independent, so the result is the same and the rotated copy is
    // never taken at decoded size. With the source size known, the fit comes from it
    // (not from the reduced decode) and the resize lands on the exact fitted size, so the
    // aspect stays within one pixel; without it the fit uses the decoded size.
    let shrunk = match source_size {
        Some((sw, sh)) => {
            let (fit_w, fit_h) = settings.frame.fit(sw, sh);
            if pixels.width <= fit_w && pixels.height <= fit_h {
                pixels
            } else {
                ports
                    .resizer
                    .resize_to(&pixels, fit_w, fit_h)
                    .map_err(port("resize"))?
            }
        }
        None => {
            let (fit_w, fit_h) = settings.frame.fit(pixels.width, pixels.height);
            shrink(ports.resizer, pixels, fit_w.max(fit_h), "resize")?
        }
    };
    let resized = if orientation == Orientation::Up {
        shrunk
    } else {
        ports
            .orienter
            .orient(&shrunk, orientation)
            .map_err(port("orient"))?
    };
    let (base, net) = match settings.layering {
        LayerMode::Off => (None, Cow::Borrowed(settings)),
        _ => {
            let t = thumbnail(ports, &resized, settings)?;
            let net = net_of_base(settings, t.len());
            (Some(t), Cow::Owned(net))
        }
    };
    let mut capped = rate_control(ports.encoder, &resized, &net, |p, edge| {
        ports.resizer.resize(p, edge)
    })
    .map_err(port("encode"))?;
    // A smaller ladder edge replaces the buffer used for dimensions and the preview.
    let resized = capped.pixels.take().unwrap_or(resized);
    let digest = sha256(&capped.bytes);
    let thumb = shrink_ref(
        ports.resizer,
        &resized,
        settings.preview_long_edge_px,
        "preview_resize",
    )?;
    let preview = ports
        .encoder
        .encode_jpeg(thumb.as_ref(), settings.preview_quality)
        .map_err(port("preview_encode"))?;
    Ok(Round1Output {
        encoded: capped.bytes,
        assembly: if base.is_some() {
            Assembly::Separate
        } else {
            Assembly::Single
        },
        base,
        level: capped.level,
        encodes: capped.encodes,
        flags: capped.flags,
        digest,
        preview,
        width: resized.width,
        height: resized.height,
        meta: merge_meta(hint, &exif),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::SizeCapped;
    use crate::ports::testing::{
        ConfigurableDecoder, PassthroughDecoder, PassthroughEncoder, PassthroughResizer,
        SwapOrienter,
    };
    use photopress_domain::{CaptureTime, ErrorCode, PixelFormat};
    use std::cell::RefCell;

    /// Truncating resizer that records requested edges.
    struct TruncResizer(RefCell<Vec<u32>>);

    impl Resizer for TruncResizer {
        fn resize(&self, src: &PixelBuf, max_edge: u32) -> Result<PixelBuf, PortError> {
            self.0.borrow_mut().push(max_edge);
            let n = usize::try_from(max_edge).map_err(|_| PortError::EncodeFailed { step: "t" })?;
            let mut data = src.data.clone();
            data.truncate(n);
            Ok(PixelBuf::rgb8(max_edge.min(src.width), src.height, data))
        }
    }

    /// Single-layer settings: what the pre-layering tests assert on.
    fn off() -> CompressSettings {
        CompressSettings {
            layering: LayerMode::Off,
            ..CompressSettings::default()
        }
    }

    fn hint() -> MetaHint {
        MetaHint {
            user: "u1".into(),
            device: "d1".into(),
            outlet: "o1".into(),
            gps_lat: None,
            gps_lon: None,
            gps_accuracy_m: None,
            phone_time_unix_ms: 1_700_000_000_000,
            gps_time_unix_ms: Some(1_700_000_000_500),
            imported: false,
        }
    }

    fn exif() -> CaptureExif {
        CaptureExif {
            orientation: Orientation::Up,
            capture_time: Some(CaptureTime {
                local_unix_ms: 5,
                utc_offset_min: Some(120),
            }),
            gps: Some(GpsFix {
                lat: 51.5,
                lon: -0.1,
                accuracy_m: Some(4.0),
                source: GpsSource::Exif,
            }),
            make: Some("Acme".into()),
            model: Some("P9".into()),
        }
    }

    /// `JPEG magic` then `n` copies of `fill`: survives the format sniff, length is `n + 3`.
    fn jpeg_of(fill: u8, n: usize) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF];
        v.resize(n + 3, fill);
        v
    }

    fn run(
        bytes: &[u8],
        exif: CaptureExif,
        hint: &MetaHint,
        settings: &CompressSettings,
        resizer: &dyn Resizer,
    ) -> Result<Round1Output, CoreError> {
        let dec = ConfigurableDecoder::new(exif);
        round1(
            Round1Input::Encoded {
                bytes,
                format: ImageFormat::Jpeg,
            },
            hint,
            settings,
            &Round1Ports {
                decoder: &dec,
                orienter: &SwapOrienter,
                resizer,
                encoder: &PassthroughEncoder,
                layered: None,
            },
        )
    }

    fn go(bytes: &[u8], exif: CaptureExif, hint: &MetaHint) -> Result<Round1Output, CoreError> {
        run(bytes, exif, hint, &off(), &PassthroughResizer)
    }

    #[test]
    fn orientation_up_is_untouched_others_applied() -> Result<(), CoreError> {
        let up = go(b"abcd", exif(), &hint())?;
        assert_eq!((up.width, up.height), (4, 1));
        let mut e = exif();
        e.orientation = Orientation::Right;
        let right = go(b"abcd", e, &hint())?;
        assert_eq!((right.width, right.height), (1, 4));
        let mut e = exif();
        e.orientation = Orientation::Down;
        let down = go(b"abcd", e, &hint())?;
        assert_eq!(down.encoded, b"dcba");
        Ok(())
    }

    /// Orienter that records the pixel count it was handed.
    struct SpyOrienter(RefCell<Vec<usize>>);

    impl Orienter for SpyOrienter {
        fn orient(&self, src: &PixelBuf, _: Orientation) -> Result<PixelBuf, PortError> {
            self.0.borrow_mut().push(src.data.len());
            Ok(src.clone())
        }
    }

    #[test]
    fn orientation_is_applied_to_the_resized_buffer() -> Result<(), CoreError> {
        let spy = SpyOrienter(RefCell::new(Vec::new()));
        let rs = TruncResizer(RefCell::new(Vec::new()));
        let mut e = exif();
        e.orientation = Orientation::Right;
        let dec = ConfigurableDecoder::new(e);
        round1(
            Round1Input::Encoded {
                bytes: &jpeg_of(1, 2000),
                format: ImageFormat::Jpeg,
            },
            &hint(),
            &off(),
            &Round1Ports {
                decoder: &dec,
                orienter: &spy,
                resizer: &rs,
                encoder: &PassthroughEncoder,
                layered: None,
            },
        )?;
        assert_eq!(*spy.0.borrow(), vec![1920]);
        Ok(())
    }

    fn fix(m: &CaptureMeta) -> GpsFix {
        m.gps.expect("fix present")
    }

    #[test]
    fn host_complete_fix_wins_over_exif() -> Result<(), CoreError> {
        let mut h = hint();
        h.gps_lat = Some(1.0);
        h.gps_lon = Some(2.0);
        h.gps_accuracy_m = Some(9.0);
        let g = fix(&go(b"abcd", exif(), &h)?.meta);
        assert_eq!((g.lat, g.lon, g.accuracy_m), (1.0, 2.0, Some(9.0)));
        assert_eq!(g.source, GpsSource::Host);
        assert_eq!(go(b"abcd", exif(), &h)?.meta.user, "u1");
        Ok(())
    }

    #[test]
    fn exif_used_only_when_host_absent() -> Result<(), CoreError> {
        let g = fix(&go(b"abcd", exif(), &hint())?.meta);
        assert_eq!((g.lat, g.lon, g.accuracy_m), (51.5, -0.1, Some(4.0)));
        assert_eq!(g.source, GpsSource::Exif);
        Ok(())
    }

    #[test]
    fn host_partial_fix_is_never_mixed_with_exif() -> Result<(), CoreError> {
        for (lat, lon, acc) in [
            (Some(1.0), None, None),
            (None, Some(2.0), Some(9.0)),
            (None, None, Some(9.0)),
            (Some(f64::NAN), Some(2.0), Some(9.0)),
            (Some(91.0), Some(2.0), Some(9.0)),
        ] {
            let mut h = hint();
            h.gps_lat = lat;
            h.gps_lon = lon;
            h.gps_accuracy_m = acc;
            let g = fix(&go(b"abcd", exif(), &h)?.meta);
            assert_eq!((g.lat, g.lon, g.accuracy_m), (51.5, -0.1, Some(4.0)));
            assert_eq!(g.source, GpsSource::Exif);
        }
        Ok(())
    }

    #[test]
    fn missing_gps_everywhere_is_none() -> Result<(), CoreError> {
        let out = go(b"abcd", CaptureExif::empty(), &hint())?;
        assert_eq!(out.meta.gps, None);
        let mut h = hint();
        h.gps_lat = Some(1.0); // partial host, no EXIF
        assert_eq!(go(b"abcd", CaptureExif::empty(), &h)?.meta.gps, None);
        Ok(())
    }

    #[test]
    fn exif_time_make_model_are_advisory_host_time_stays() -> Result<(), CoreError> {
        let m = go(b"abcd", exif(), &hint())?.meta;
        assert_eq!(m.phone_time_unix_ms, 1_700_000_000_000);
        assert_eq!(
            m.exif_capture_time,
            Some(CaptureTime {
                local_unix_ms: 5,
                utc_offset_min: Some(120)
            })
        );
        assert_eq!(m.exif_make.as_deref(), Some("Acme"));
        assert_eq!(m.exif_model.as_deref(), Some("P9"));
        let none = go(b"abcd", CaptureExif::empty(), &hint())?.meta;
        assert_eq!((none.exif_capture_time, none.exif_make), (None, None));
        Ok(())
    }

    #[test]
    fn non_rgb8_reduced_pixels_are_converted_once() -> Result<(), CoreError> {
        let dec = ConfigurableDecoder::new(CaptureExif::empty());
        let ports = Round1Ports {
            decoder: &dec,
            orienter: &SwapOrienter,
            resizer: &PassthroughResizer,
            encoder: &PassthroughEncoder,
            layered: None,
        };
        let rgb = PixelBuf::rgb8(2, 1, vec![1, 2, 3, 4, 5, 6]);
        let bgra = PixelBuf {
            width: 2,
            height: 1,
            format: PixelFormat::Bgra8,
            stride: 12,
            data: vec![3, 2, 1, 9, 6, 5, 4, 9, 0, 0, 0, 0],
        };
        let mk = |pixels: PixelBuf| Round1Input::Reduced {
            pixels,
            orientation: Orientation::Up,
            exif: CaptureExif::empty(),
        };
        let a = round1(mk(rgb), &hint(), &off(), &ports)?;
        let b = round1(mk(bgra), &hint(), &off(), &ports)?;
        assert_eq!(a, b);
        Ok(())
    }

    #[test]
    fn imported_flag_propagates() -> Result<(), CoreError> {
        assert!(!go(b"abcd", exif(), &hint())?.meta.imported);
        let mut h = hint();
        h.imported = true;
        assert!(go(b"abcd", exif(), &h)?.meta.imported);
        Ok(())
    }

    #[test]
    fn digest_is_of_final_encoded_bytes_only() -> Result<(), CoreError> {
        let out = go(b"abcd", exif(), &hint())?;
        assert_eq!(out.digest, sha256(&out.encoded));
        let other = go(b"abce", exif(), &hint())?;
        assert_ne!(out.digest, other.digest);
        // Metadata never reaches the hashed/encoded bytes.
        let mut h = hint();
        h.gps_lat = Some(7.0);
        assert_eq!(go(b"abcd", exif(), &h)?.digest, out.digest);
        assert!(!out.encoded.windows(4).any(|w| w == b"Acme"));
        Ok(())
    }

    #[test]
    fn preview_is_jpeg_at_preview_edge_and_not_hashed() -> Result<(), CoreError> {
        let rs = TruncResizer(RefCell::new(Vec::new()));
        let big = jpeg_of(1, 2000);
        let s = off();
        let out = run(&big, exif(), &hint(), &s, &rs)?;
        assert_eq!(*rs.0.borrow(), vec![1920, 320]);
        assert_eq!(out.encoded.len(), 1920);
        assert!(out.preview.starts_with(b"jpeg:"));
        assert_eq!(out.preview.len(), 5 + 320);
        assert_eq!(out.digest, sha256(&out.encoded));
        Ok(())
    }

    /// Resizer that scales both sides to `max_edge` on the long side and records the request.
    struct ScaleResizer(RefCell<Vec<u32>>);

    impl Resizer for ScaleResizer {
        fn resize(&self, src: &PixelBuf, max_edge: u32) -> Result<PixelBuf, PortError> {
            self.0.borrow_mut().push(max_edge);
            let long = u64::from(src.width.max(src.height));
            let side = |v: u32| {
                u32::try_from((u64::from(v) * u64::from(max_edge) + long / 2) / long)
                    .unwrap_or(1)
                    .max(1)
            };
            let (w, h) = (side(src.width), side(src.height));
            let n = usize::try_from(u64::from(w) * u64::from(h) * 3).unwrap_or(0);
            Ok(PixelBuf::rgb8(w, h, vec![0; n]))
        }
    }

    /// Output size of a source of `w` x `h` through the default frame (FixedLevel: no ladder).
    fn fitted(w: u32, h: u32) -> (Vec<u32>, (u32, u32)) {
        let rs = ScaleResizer(RefCell::new(Vec::new()));
        let n = usize::try_from(u64::from(w) * u64::from(h) * 3).unwrap_or(0);
        let dec = ConfigurableDecoder::new(exif());
        let _ = &dec;
        let s = CompressSettings {
            rate_control: photopress_domain::RateControl::FixedLevel,
            ..off()
        };
        let out = round1(
            Round1Input::Reduced {
                pixels: PixelBuf::rgb8(w, h, vec![0; n]),
                orientation: Orientation::Up,
                exif: CaptureExif::empty(),
            },
            &hint(),
            &s,
            &Round1Ports {
                decoder: &dec,
                orienter: &SwapOrienter,
                resizer: &rs,
                encoder: &PassthroughEncoder,
                layered: None,
            },
        )
        .unwrap();
        let first: Vec<u32> = rs.0.borrow().iter().copied().take(1).collect();
        (first, (out.width, out.height))
    }

    #[test]
    fn frame_fit_scenarios() {
        assert_eq!(fitted(4000, 3000), (vec![1440], (1440, 1080))); // Downscale
        assert_eq!(fitted(3840, 2160), (vec![1920], (1920, 1080))); // Wide
        assert_eq!(fitted(3000, 4000), (vec![1440], (1080, 1440))); // Portrait
        assert_eq!(fitted(8000, 2000), (vec![1920], (1920, 480))); // Panorama
        assert_eq!(fitted(800, 600), (vec![320], (800, 600))); // Small: only the preview resizes
    }

    /// Decoder fake with a known source size: records the frames it is asked for and returns a
    /// zeroed `decoded` buffer, as a reduced decode would.
    struct FramedFake {
        source: Option<(u32, u32)>,
        decoded: (u32, u32),
        frames: RefCell<Vec<photopress_domain::OutputFrame>>,
    }

    impl FramedFake {
        fn new(source: Option<(u32, u32)>, decoded: (u32, u32)) -> Self {
            Self {
                source,
                decoded,
                frames: RefCell::new(Vec::new()),
            }
        }
    }

    impl Decoder for FramedFake {
        fn decode(&self, _: &[u8], _: ImageFormat) -> Result<(PixelBuf, Orientation), PortError> {
            Err(PortError::DecodeFailed { step: "unused" })
        }
        fn decode_reduced(
            &self,
            _: &mut dyn ReadSeek,
            _: ImageFormat,
            _: u32,
        ) -> Result<(PixelBuf, Orientation, CaptureExif), PortError> {
            Err(PortError::DecodeFailed {
                step: "long_edge_path_must_not_be_used",
            })
        }
        fn decode_for_frame(
            &self,
            _: &mut dyn ReadSeek,
            _: ImageFormat,
            frame: &photopress_domain::OutputFrame,
        ) -> Result<FramedDecode, PortError> {
            self.frames.borrow_mut().push(*frame);
            let n = usize::try_from(u64::from(self.decoded.0) * u64::from(self.decoded.1) * 3)
                .unwrap_or(0);
            Ok(FramedDecode {
                pixels: PixelBuf::rgb8(self.decoded.0, self.decoded.1, vec![0; n]),
                orientation: Orientation::Up,
                exif: CaptureExif::empty(),
                source_size: self.source,
            })
        }
    }

    /// Records `resize_to` requests; `resize` scales by long edge and is recorded too.
    struct ExactResizer {
        to: RefCell<Vec<(u32, u32)>>,
        edge: ScaleResizer,
    }

    impl Resizer for ExactResizer {
        fn resize(&self, src: &PixelBuf, max_edge: u32) -> Result<PixelBuf, PortError> {
            self.edge.resize(src, max_edge)
        }
        fn resize_to(&self, src: &PixelBuf, w: u32, h: u32) -> Result<PixelBuf, PortError> {
            self.to.borrow_mut().push((w, h));
            let n = usize::try_from(u64::from(w) * u64::from(h) * 3).unwrap_or(0);
            let _ = src;
            Ok(PixelBuf::rgb8(w, h, vec![0; n]))
        }
    }

    fn frame_run(
        dec: &FramedFake,
        rs: &ExactResizer,
        s: &CompressSettings,
    ) -> Result<Round1Output, CoreError> {
        round1(
            Round1Input::Encoded {
                bytes: b"x",
                format: ImageFormat::Jpeg,
            },
            &hint(),
            s,
            &Round1Ports {
                decoder: dec,
                orienter: &SwapOrienter,
                resizer: rs,
                encoder: &PassthroughEncoder,
                layered: None,
            },
        )
    }

    fn exact_resizer() -> ExactResizer {
        ExactResizer {
            to: RefCell::new(Vec::new()),
            edge: ScaleResizer(RefCell::new(Vec::new())),
        }
    }

    fn fixed() -> CompressSettings {
        CompressSettings {
            rate_control: photopress_domain::RateControl::FixedLevel,
            ..off()
        }
    }

    #[test]
    fn decoder_is_given_the_frame_not_its_long_edge() -> Result<(), CoreError> {
        let dec = FramedFake::new(Some((4000, 3000)), (2000, 1500));
        let mut s = fixed();
        s.frame = photopress_domain::OutputFrame {
            long_px: 1600,
            short_px: 1200,
        };
        frame_run(&dec, &exact_resizer(), &s)?;
        assert_eq!(*dec.frames.borrow(), vec![s.frame]);
        Ok(())
    }

    #[test]
    fn resize_lands_on_the_exact_fit_of_the_source_size() -> Result<(), CoreError> {
        // 15528x4057 decoded at 1/8: the fit of the decoded size would give 1920x503,
        // the exact fit of the source is 1920x502 (501.6).
        let dec = FramedFake::new(Some((15528, 4057)), (1941, 508));
        let rs = exact_resizer();
        let out = frame_run(&dec, &rs, &fixed())?;
        assert_eq!(*rs.to.borrow(), vec![(1920, 502)]);
        assert_eq!((out.width, out.height), (1920, 502));
        Ok(())
    }

    #[test]
    fn decode_already_at_the_fit_is_not_resized_or_upscaled() -> Result<(), CoreError> {
        let rs = exact_resizer();
        let out = frame_run(
            &FramedFake::new(Some((4000, 3000)), (1440, 1080)),
            &rs,
            &fixed(),
        )?;
        assert!(rs.to.borrow().is_empty());
        assert_eq!((out.width, out.height), (1440, 1080));
        // a decode smaller than the fit (DC fallback) stays as it is
        let out = frame_run(
            &FramedFake::new(Some((8000, 6000)), (1000, 750)),
            &rs,
            &fixed(),
        )?;
        assert!(rs.to.borrow().is_empty());
        assert_eq!((out.width, out.height), (1000, 750));
        Ok(())
    }

    #[test]
    fn unknown_source_size_falls_back_to_the_fit_of_the_decoded_size() -> Result<(), CoreError> {
        let rs = exact_resizer();
        let out = frame_run(&FramedFake::new(None, (4000, 3000)), &rs, &fixed())?;
        assert!(rs.to.borrow().is_empty());
        assert_eq!(*rs.edge.0.borrow(), vec![1440, 320]);
        assert_eq!((out.width, out.height), (1440, 1080));
        Ok(())
    }

    /// Resizer whose output is filled with the source's first byte plus one, so the pixels show
    /// how many resizes a buffer went through.
    struct MarkResizer;

    impl Resizer for MarkResizer {
        fn resize(&self, src: &PixelBuf, max_edge: u32) -> Result<PixelBuf, PortError> {
            let long = u64::from(src.width.max(src.height));
            let side = |v: u32| {
                u32::try_from((u64::from(v) * u64::from(max_edge) + long / 2) / long)
                    .unwrap_or(1)
                    .max(1)
            };
            let (w, h) = (side(src.width), side(src.height));
            let n = usize::try_from(u64::from(w) * u64::from(h) * 3).unwrap_or(0);
            let mark = src.data.first().copied().unwrap_or(0).wrapping_add(1);
            Ok(PixelBuf::rgb8(w, h, vec![mark; n]))
        }
    }

    /// Over budget above 1296 px wide, comfortably under it at or below.
    struct WideIsHuge;

    impl Encoder for WideIsHuge {
        fn encode(&self, src: &PixelBuf, _: &CompressSettings) -> Result<Vec<u8>, PortError> {
            Ok(vec![0; if src.width > 1296 { 5_000_000 } else { 50_000 }])
        }
        fn encode_jpeg(&self, src: &PixelBuf, _: u8) -> Result<Vec<u8>, PortError> {
            let mut out = b"jpeg:".to_vec();
            out.extend(src.data.iter().take(1));
            Ok(out)
        }
    }

    #[test]
    fn a_ladder_step_replaces_the_output_size_and_the_preview_source() -> Result<(), CoreError> {
        let out = round1(
            Round1Input::Reduced {
                pixels: PixelBuf::rgb8(1440, 1080, vec![0; 1440 * 1080 * 3]),
                orientation: Orientation::Up,
                exif: CaptureExif::empty(),
            },
            &hint(),
            &off(),
            &Round1Ports {
                decoder: &PassthroughDecoder,
                orienter: &SwapOrienter,
                resizer: &MarkResizer,
                encoder: &WideIsHuge,
                layered: None,
            },
        )?;
        // 90% of 1440 = 1296 x 972, one resize from the zeroed buffer
        assert_eq!((out.width, out.height), (1296, 972));
        assert_eq!(out.encoded.len(), 50_000);
        // the preview was cut from the ladder buffer (mark 1), so it carries mark 2
        assert_eq!(out.preview, [b"jpeg:".as_slice(), &[2]].concat());
        Ok(())
    }

    #[test]
    fn never_upscales() -> Result<(), CoreError> {
        let rs = TruncResizer(RefCell::new(Vec::new()));
        let out = run(&jpeg_of(1, 100), exif(), &hint(), &off(), &rs)?;
        assert!(rs.0.borrow().is_empty());
        assert_eq!(out.width, 103);
        Ok(())
    }

    #[test]
    fn deterministic() -> Result<(), CoreError> {
        assert_eq!(
            go(b"photo-bytes", exif(), &hint())?,
            go(b"photo-bytes", exif(), &hint())?
        );
        Ok(())
    }

    #[test]
    fn reduced_input_matches_encoded_input() -> Result<(), CoreError> {
        let dec = ConfigurableDecoder::new(exif());
        let a = go(b"photo-bytes", exif(), &hint())?;
        let b = round1(
            Round1Input::Reduced {
                pixels: PixelBuf::rgb8(11, 1, b"photo-bytes".to_vec()),
                orientation: Orientation::Up,
                exif: exif(),
            },
            &hint(),
            &off(),
            &Round1Ports {
                decoder: &dec,
                orienter: &SwapOrienter,
                resizer: &PassthroughResizer,
                encoder: &PassthroughEncoder,
                layered: None,
            },
        )?;
        assert_eq!(a, b);
        Ok(())
    }

    #[test]
    fn big_source_is_never_rejected_for_size() {
        let big = jpeg_of(9, 300_000);
        let out = run(&big, exif(), &hint(), &off(), &PassthroughResizer);
        assert!(out.is_ok());
    }

    #[test]
    fn stream_input_matches_encoded_input() {
        let bytes = jpeg_of(5, 64);
        let dec = ConfigurableDecoder::new(exif());
        let ports = Round1Ports {
            decoder: &dec,
            orienter: &SwapOrienter,
            resizer: &PassthroughResizer,
            encoder: &PassthroughEncoder,
            layered: None,
        };
        let a = round1(
            Round1Input::Encoded {
                bytes: &bytes,
                format: ImageFormat::Jpeg,
            },
            &hint(),
            &off(),
            &ports,
        )
        .unwrap();
        let mut cur = Cursor::new(bytes.as_slice());
        let b = round1(
            Round1Input::Stream {
                source: &mut cur,
                format: ImageFormat::Jpeg,
            },
            &hint(),
            &off(),
            &ports,
        )
        .unwrap();
        assert_eq!(a.digest, b.digest);
        assert_eq!(a.encoded, b.encoded);
    }

    #[test]
    fn debug_redacts_gps_and_bytes() {
        let bytes = jpeg_of(201, 40);
        let mut h = hint();
        h.gps_lat = Some(51.512_345);
        h.gps_lon = Some(-0.127_891);
        h.gps_accuracy_m = Some(7.25);
        let mut ex = exif();
        ex.gps = Some(GpsFix {
            lat: 48.858_222,
            lon: 2.294_501,
            accuracy_m: Some(3.5),
            source: GpsSource::Exif,
        });
        let enc = Round1Input::Encoded {
            bytes: &bytes,
            format: ImageFormat::Jpeg,
        };
        let red = Round1Input::Reduced {
            pixels: PixelBuf::rgb8(40, 1, bytes.clone()),
            orientation: Orientation::Up,
            exif: ex.clone(),
        };
        let out = run(&bytes, ex, &h, &off(), &PassthroughResizer).unwrap();
        let capped = SizeCapped {
            bytes: bytes.clone(),
            level: 30,
            flags: vec![SizeFlag::OverSizeCap],
        };
        for dbg in [
            format!("{enc:?}"),
            format!("{red:?}"),
            format!("{h:?}"),
            format!("{out:?}"),
            format!("{capped:?}"),
        ] {
            for digits in ["51.5", "0.1278", "48.858", "2.2945", "7.25", "3.5", "201"] {
                assert!(!dbg.contains(digits), "{digits} leaked in {dbg}");
            }
        }
        assert!(format!("{enc:?}").contains("len: 43"));
        assert!(format!("{capped:?}").contains("len: 43"));
        assert!(format!("{h:?}").contains("redacted"));
    }

    #[test]
    fn invalid_settings_rejected_before_decode() {
        for bad in [
            CompressSettings {
                threads: 0,
                ..off()
            },
            CompressSettings {
                threads: 5,
                ..off()
            },
            CompressSettings {
                frame: photopress_domain::OutputFrame {
                    long_px: 0,
                    short_px: 0,
                },
                ..off()
            },
            CompressSettings {
                frame: photopress_domain::OutputFrame {
                    long_px: 1080,
                    short_px: 1920,
                },
                ..off()
            },
        ] {
            let err = run(
                b"abc",
                CaptureExif::empty(),
                &hint(),
                &bad,
                &PassthroughResizer,
            )
            .unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidSettings);
        }
    }

    #[test]
    fn digest_is_real_sha256() {
        let out = go(b"abc", CaptureExif::empty(), &hint()).unwrap();
        let hex: String = out
            .digest
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    use crate::ports::testing::FakeLayeredEncoder;
    use photopress_domain::TargetBytes;

    fn run_layered(
        bytes: &[u8],
        settings: &CompressSettings,
        layered: Option<&dyn LayeredEncoder>,
    ) -> Result<Round1Output, CoreError> {
        let dec = ConfigurableDecoder::new(CaptureExif::empty());
        round1(
            Round1Input::Encoded {
                bytes,
                format: ImageFormat::Jpeg,
            },
            &hint(),
            settings,
            &Round1Ports {
                decoder: &dec,
                orienter: &SwapOrienter,
                resizer: &PassthroughResizer,
                encoder: &PassthroughEncoder,
                layered,
            },
        )
    }

    #[test]
    fn off_has_no_base_and_single_assembly() {
        let out = run_layered(&jpeg_of(7, 100), &off(), None).unwrap();
        assert_eq!((out.base.as_ref(), out.assembly), (None, Assembly::Single));
        assert_eq!(out.layers(), vec![out.encoded.as_slice()]);
    }

    #[test]
    fn separate_base_pairs_thumbnail_with_the_unchanged_full_file() {
        let fake = FakeLayeredEncoder::new(30, |_| 0);
        let s = CompressSettings::default();
        assert_eq!(s.layering, LayerMode::SeparateBase);
        let out = run_layered(&jpeg_of(7, 100), &s, Some(&fake)).unwrap();
        let single = run_layered(&jpeg_of(7, 100), &off(), None).unwrap();
        assert_eq!(out.assembly, Assembly::Separate);
        assert_eq!(out.base, Some(vec![0xBA; 30]));
        // The evidence file and its digest do not depend on the base layer.
        assert_eq!(out.encoded, single.encoded);
        assert_eq!(out.digest, sha256(&out.encoded));
        assert_eq!(out.layers().len(), 2);
        assert_eq!(out.layers()[0], &[0xBA; 30][..]);
    }

    #[test]
    fn separate_base_without_a_port_uses_resizer_and_encoder() {
        let out = run_layered(&jpeg_of(7, 100), &CompressSettings::default(), None).unwrap();
        // Passthrough fakes: the "thumbnail" is the (never upscaled) pixel bytes.
        assert_eq!(out.base, Some(jpeg_of(7, 100)));
        assert_eq!(out.assembly, Assembly::Separate);
    }

    #[test]
    fn target_bytes_budget_is_reduced_by_the_thumbnail() {
        // Passthrough: full = pixel bytes (len 25,000). Budget 30,000 alone fits; budget 30,000 minus a
        // 7,500 B thumbnail leaves 22,500, so the total policy must report OverSizeCap.
        let s = CompressSettings {
            rate_control: RateControl::TargetBytes(TargetBytes {
                bytes: 30_000,
                ..TargetBytes::default()
            }),
            ..CompressSettings::default()
        };
        let fake = FakeLayeredEncoder::new(7_500, |_| 0);
        let with = run_layered(&jpeg_of(7, 25_000), &s, Some(&fake)).unwrap();
        assert!(with.flags.contains(&SizeFlag::OverSizeCap));
        let alone = run_layered(
            &jpeg_of(7, 25_000),
            &CompressSettings {
                layering: LayerMode::Off,
                ..s.clone()
            },
            None,
        )
        .unwrap();
        assert!(alone.flags.is_empty());
        // A thumbnail that leaves room keeps the total under the budget, never flagged.
        let small = FakeLayeredEncoder::new(3_750, |_| 0);
        let ok = run_layered(&jpeg_of(7, 25_000), &s, Some(&small)).unwrap();
        assert!(ok.flags.is_empty());
        assert!(ok.encoded.len() + ok.base.as_ref().map_or(0, Vec::len) <= 30_000);
    }

    #[test]
    fn fixed_level_cap_counts_the_thumbnail() {
        let s = CompressSettings {
            rate_control: RateControl::FixedLevel,
            size_cap_bytes: 120,
            ..CompressSettings::default()
        };
        let fake = FakeLayeredEncoder::new(30, |_| 0);
        let out = run_layered(&jpeg_of(7, 100), &s, Some(&fake)).unwrap();
        assert!(out.flags.contains(&SizeFlag::OverSizeCap));
    }

    #[test]
    fn layered_mode_is_a_typed_error_before_any_work() {
        let s = CompressSettings {
            layering: LayerMode::Layered,
            ..CompressSettings::default()
        };
        let e = run_layered(b"abc", &s, None).unwrap_err();
        assert_eq!(e.code(), ErrorCode::EncodeFailed);
        let text = format!("{e}");
        assert!(text.contains("layered"), "{text}");
    }

    #[test]
    fn debug_of_a_layered_output_shows_lengths_only() {
        let out = run_layered(&jpeg_of(201, 40), &CompressSettings::default(), None).unwrap();
        let dbg = format!("{out:?}");
        assert!(dbg.contains("base_len: Some(43)"), "{dbg}");
        assert!(!dbg.contains("201"), "{dbg}");
    }
}
