//! Bounded, hand-written EXIF reader (D8): orientation, capture time, GPS, make/model.
//!
//! Hostile input: every read is a checked `get`, IFDs are capped at `MAX_ENTRIES`,
//! strings at `MAX_STR`, JPEG segments at `MAX_SEGMENTS`. Anything malformed yields
//! absent fields (never an error): EXIF is advisory, the pixels decide success.

use photopress_domain::{CaptureExif, CaptureTime, GpsFix, GpsSource, Orientation};

const MAX_SEGMENTS: usize = 64;
const MAX_ENTRIES: u16 = 256;
const MAX_STR: usize = 64;

const TAG_MAKE: u16 = 0x010F;
const TAG_MODEL: u16 = 0x0110;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_DATETIME: u16 = 0x0132;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_GPS_IFD: u16 = 0x8825;
const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
const TAG_OFFSET_TIME_ORIGINAL: u16 = 0x9011;
const GPS_LAT_REF: u16 = 1;
const GPS_LAT: u16 = 2;
const GPS_LON_REF: u16 = 3;
const GPS_LON: u16 = 4;
const GPS_H_ERROR: u16 = 0x001F;

const TYPE_ASCII: u16 = 2;
const TYPE_SHORT: u16 = 3;
const TYPE_RATIONAL: u16 = 5;

/// Maps EXIF orientation 1..=8 onto `Orientation`; anything else is `Up`.
fn map_orientation(v: u16) -> Orientation {
    match v {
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

/// Parses EXIF from a whole JPEG file; `CaptureExif::empty()` when absent or malformed.
pub fn parse_jpeg_exif(jpeg: &[u8]) -> CaptureExif {
    find_tiff(jpeg)
        .and_then(Tiff::new)
        .map(|t| t.capture_exif())
        .unwrap_or_else(CaptureExif::empty)
}

/// Locates the TIFF block inside the first `Exif\0\0` APP1 segment.
fn find_tiff(jpeg: &[u8]) -> Option<&[u8]> {
    if jpeg.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut pos: usize = 2;
    for _ in 0..MAX_SEGMENTS {
        if *jpeg.get(pos)? != 0xFF {
            return None;
        }
        let marker = *jpeg.get(pos.checked_add(1)?)?;
        pos = pos.checked_add(2)?;
        match marker {
            0xFF => {
                // Fill byte: re-read from the second 0xFF.
                pos = pos.checked_sub(1)?;
            }
            0x01 | 0xD0..=0xD7 => {}
            0xD9 | 0xDA => return None,
            _ => {
                let len = usize::from(be_u16(jpeg.get(pos..pos.checked_add(2)?)?)?);
                let end = pos.checked_add(len)?;
                if len < 2 {
                    return None;
                }
                if marker == 0xE1 {
                    let seg = jpeg.get(pos.checked_add(2)?..end)?;
                    if let Some(tiff) = seg.strip_prefix(b"Exif\0\0".as_slice()) {
                        return Some(tiff);
                    }
                }
                pos = end;
            }
        }
    }
    None
}

fn be_u16(b: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes([*b.first()?, *b.get(1)?]))
}

#[derive(Clone, Copy)]
struct Entry {
    tag: u16,
    typ: u16,
    count: u32,
    /// Offset (in the TIFF block) of the 4-byte value/offset field.
    field: usize,
}

struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
    ifd0: usize,
}

impl<'a> Tiff<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        let le = match data.get(..2)? {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        let mut t = Tiff { data, le, ifd0: 0 };
        if t.u16_at(2)? != 42 {
            return None;
        }
        t.ifd0 = usize::try_from(t.u32_at(4)?).ok()?;
        Some(t)
    }

    fn u16_at(&self, off: usize) -> Option<u16> {
        let b = self.data.get(off..off.checked_add(2)?)?;
        let a = [*b.first()?, *b.get(1)?];
        Some(if self.le {
            u16::from_le_bytes(a)
        } else {
            u16::from_be_bytes(a)
        })
    }

    fn u32_at(&self, off: usize) -> Option<u32> {
        let b = self.data.get(off..off.checked_add(4)?)?;
        let a = [*b.first()?, *b.get(1)?, *b.get(2)?, *b.get(3)?];
        Some(if self.le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        })
    }

    fn entries(&self, ifd: usize) -> Vec<Entry> {
        let mut out = Vec::new();
        let Some(n) = self.u16_at(ifd) else {
            return out;
        };
        for i in 0..n.min(MAX_ENTRIES) {
            let Some(base) = usize::from(i)
                .checked_mul(12)
                .and_then(|o| o.checked_add(ifd))
                .and_then(|o| o.checked_add(2))
            else {
                break;
            };
            let (Some(tag), Some(typ), Some(count)) = (
                self.u16_at(base),
                self.u16_at(base + 2),
                self.u32_at(base + 4),
            ) else {
                break;
            };
            out.push(Entry {
                tag,
                typ,
                count,
                field: base + 8,
            });
        }
        out
    }

    fn find(entries: &[Entry], tag: u16) -> Option<Entry> {
        entries.iter().copied().find(|e| e.tag == tag)
    }

    /// Value bytes of `e` (inline when <= 4 bytes, else via the stored offset).
    fn payload(&self, e: Entry, unit: usize) -> Option<&'a [u8]> {
        let len = usize::try_from(e.count).ok()?.checked_mul(unit)?;
        let start = if len <= 4 {
            e.field
        } else {
            usize::try_from(self.u32_at(e.field)?).ok()?
        };
        self.data.get(start..start.checked_add(len)?)
    }

    fn ascii(&self, e: Entry) -> Option<String> {
        if e.typ != TYPE_ASCII {
            return None;
        }
        let raw = self.payload(e, 1)?;
        let raw = raw.get(..raw.len().min(MAX_STR))?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let s = String::from_utf8_lossy(raw.get(..end)?).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }

    fn rational(&self, off: usize) -> Option<f64> {
        let num = self.u32_at(off)?;
        let den = self.u32_at(off.checked_add(4)?)?;
        if den == 0 {
            return None;
        }
        Some(f64::from(num) / f64::from(den))
    }

    /// Reads `count` rationals of entry `e` (always stored out of line when >= 1).
    fn rationals(&self, e: Entry, count: u32) -> Option<Vec<f64>> {
        if e.typ != TYPE_RATIONAL || e.count < count {
            return None;
        }
        let start = usize::try_from(self.u32_at(e.field)?).ok()?;
        (0..usize::try_from(count).ok()?)
            .map(|i| self.rational(start.checked_add(i.checked_mul(8)?)?))
            .collect()
    }

    fn short(&self, e: Entry) -> Option<u16> {
        if e.typ != TYPE_SHORT || e.count < 1 {
            return None;
        }
        self.u16_at(e.field)
    }

    fn sub_ifd(&self, entries: &[Entry], tag: u16) -> Option<usize> {
        let e = Self::find(entries, tag)?;
        usize::try_from(self.u32_at(e.field)?).ok()
    }

    fn capture_exif(&self) -> CaptureExif {
        let ifd0 = self.entries(self.ifd0);
        let mut out = CaptureExif::empty();
        if let Some(v) = Self::find(&ifd0, TAG_ORIENTATION).and_then(|e| self.short(e)) {
            out.orientation = map_orientation(v);
        }
        out.make = Self::find(&ifd0, TAG_MAKE).and_then(|e| self.ascii(e));
        out.model = Self::find(&ifd0, TAG_MODEL).and_then(|e| self.ascii(e));

        let exif_ifd = self
            .sub_ifd(&ifd0, TAG_EXIF_IFD)
            .map(|o| self.entries(o))
            .unwrap_or_default();
        let original = Self::find(&exif_ifd, TAG_DATETIME_ORIGINAL).and_then(|e| self.ascii(e));
        out.capture_time = match original {
            // OffsetTimeOriginal (0x9011) belongs to DateTimeOriginal only.
            Some(dt) => parse_datetime_ms(&dt).map(|local_unix_ms| CaptureTime {
                local_unix_ms,
                utc_offset_min: Self::find(&exif_ifd, TAG_OFFSET_TIME_ORIGINAL)
                    .and_then(|e| self.ascii(e))
                    .and_then(|o| parse_offset_min(&o)),
            }),
            // Plain DateTime (0x0132): wall clock, offset unknown (never assumed UTC).
            None => Self::find(&ifd0, TAG_DATETIME)
                .and_then(|e| self.ascii(e))
                .and_then(|dt| parse_datetime_ms(&dt))
                .map(|local_unix_ms| CaptureTime {
                    local_unix_ms,
                    utc_offset_min: None,
                }),
        };

        if let Some(gps_off) = self.sub_ifd(&ifd0, TAG_GPS_IFD) {
            let gps = self.entries(gps_off);
            let lat = self.coord(&gps, GPS_LAT_REF, GPS_LAT, b'S', 90.0);
            let lon = self.coord(&gps, GPS_LON_REF, GPS_LON, b'W', 180.0);
            let accuracy_m = Self::find(&gps, GPS_H_ERROR)
                .and_then(|e| self.rationals(e, 1))
                .and_then(|v| v.first().copied())
                .filter(|m| m.is_finite() && *m >= 0.0)
                .map(f64_to_f32);
            // A fix needs both coordinates; accuracy alone is dropped.
            if let (Some(lat), Some(lon)) = (lat, lon) {
                out.gps = Some(GpsFix {
                    lat,
                    lon,
                    accuracy_m,
                    source: GpsSource::Exif,
                });
            }
        }
        out
    }

    fn coord(&self, gps: &[Entry], ref_tag: u16, val_tag: u16, neg: u8, max: f64) -> Option<f64> {
        let r = Self::find(gps, ref_tag)?;
        let sign_byte = *self.payload(r, 1)?.first()?;
        let dms = self.rationals(Self::find(gps, val_tag)?, 3)?;
        let (d, m, s) = (*dms.first()?, *dms.get(1)?, *dms.get(2)?);
        let mut v = d + m / 60.0 + s / 3600.0;
        if sign_byte.eq_ignore_ascii_case(&neg) {
            v = -v;
        }
        if v.is_finite() && v.abs() <= max {
            Some(v)
        } else {
            None
        }
    }
}

/// f64 -> f32 for a small non-negative accuracy value (saturating, no `as`).
fn f64_to_f32(v: f64) -> f32 {
    // Rounding to f32 is the intent; precision loss is irrelevant for metres.
    #[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
    {
        v.min(f64::from(f32::MAX)) as f32
    }
}

/// EXIF `OffsetTimeOriginal` "+HH:MM" / "-HH:MM" -> minutes east of UTC.
fn parse_offset_min(s: &str) -> Option<i16> {
    let b = s.as_bytes();
    if b.len() != 6 || b.get(3) != Some(&b':') {
        return None;
    }
    let sign: i16 = match b.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let two = |from: usize| -> Option<i16> {
        let part = b.get(from..from + 2)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(part).ok()?.parse::<i16>().ok()
    };
    let (h, m) = (two(1)?, two(4)?);
    if h > 14 || m > 59 {
        return None;
    }
    Some(sign * (h * 60 + m))
}

/// "YYYY:MM:DD HH:MM:SS" -> wall-clock fields as unix milliseconds (as if UTC).
fn parse_datetime_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        let part = b.get(from..to)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(part).ok()?.parse::<i64>().ok()
    };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(h * 3600 + mi * 60 + se)?;
    secs.checked_mul(1000)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{gradient_jpeg, with_app1};

    /// Little-endian TIFF builder: IFD0 (make, model, orientation, exif ptr, gps ptr).
    fn tiff_le(orientation: u16) -> Vec<u8> {
        tiff_le_with(orientation, None)
    }

    /// As `tiff_le`, optionally with an `OffsetTimeOriginal` (0x9011) string.
    fn tiff_le_with(orientation: u16, offset: Option<&[u8]>) -> Vec<u8> {
        let mut t: Vec<u8> = Vec::new();
        t.extend_from_slice(b"II");
        t.extend_from_slice(&42u16.to_le_bytes());
        t.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 5 entries -> 2 + 60 + 4 = 66 bytes, data starts at 74.
        let make = b"Acme\0";
        let model = b"Cam-9\0";
        let make_off = 74u32;
        let model_off = make_off + 5;
        let exif_ifd_off = model_off + 6; // 85
        let n_exif: u16 = if offset.is_some() { 2 } else { 1 };
        let exif_ifd_len = 2 + 12 * usize::from(n_exif) + 4;
        let dt = b"2024:02:29 12:30:45\0";
        let dt_off = exif_ifd_off + u32::try_from(exif_ifd_len).unwrap();
        let off_len = offset.map_or(0, <[u8]>::len);
        let off_str_off = dt_off + 20;
        let gps_off = off_str_off + u32::try_from(off_len).unwrap();
        let ent = |tag: u16, typ: u16, count: u32, val: u32| {
            let mut e = Vec::new();
            e.extend_from_slice(&tag.to_le_bytes());
            e.extend_from_slice(&typ.to_le_bytes());
            e.extend_from_slice(&count.to_le_bytes());
            e.extend_from_slice(&val.to_le_bytes());
            e
        };
        t.extend_from_slice(&5u16.to_le_bytes());
        t.extend(ent(TAG_MAKE, 2, 5, make_off));
        t.extend(ent(TAG_MODEL, 2, 6, model_off));
        t.extend(ent(TAG_ORIENTATION, 3, 1, u32::from(orientation)));
        t.extend(ent(TAG_EXIF_IFD, 4, 1, exif_ifd_off));
        t.extend(ent(TAG_GPS_IFD, 4, 1, gps_off));
        t.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(t.len(), 74);
        t.extend_from_slice(make);
        t.extend_from_slice(model);
        assert_eq!(u32::try_from(t.len()).unwrap(), exif_ifd_off);
        t.extend_from_slice(&n_exif.to_le_bytes());
        t.extend(ent(TAG_DATETIME_ORIGINAL, 2, 20, dt_off));
        if let Some(o) = offset {
            t.extend(ent(
                TAG_OFFSET_TIME_ORIGINAL,
                2,
                u32::try_from(o.len()).unwrap(),
                off_str_off,
            ));
        }
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(dt);
        if let Some(o) = offset {
            t.extend_from_slice(o);
        }
        assert_eq!(u32::try_from(t.len()).unwrap(), gps_off);
        // GPS IFD: 5 entries = 2 + 60 + 4 = 66; rationals follow.
        let rat_base = gps_off + 66;
        t.extend_from_slice(&5u16.to_le_bytes());
        t.extend(ent(GPS_LAT_REF, 2, 2, u32::from(b'N')));
        t.extend(ent(GPS_LAT, 5, 3, rat_base));
        t.extend(ent(GPS_LON_REF, 2, 2, u32::from(b'W')));
        t.extend(ent(GPS_LON, 5, 3, rat_base + 24));
        t.extend(ent(GPS_H_ERROR, 5, 1, rat_base + 48));
        t.extend_from_slice(&0u32.to_le_bytes());
        for (n, d) in [
            (51u32, 1u32),
            (30, 1),
            (0, 1), // 51.5
            (0, 1),
            (7, 1),
            (30, 1), // 0.125
            (5, 1),
        ] {
            t.extend_from_slice(&n.to_le_bytes());
            t.extend_from_slice(&d.to_le_bytes());
        }
        // lon needs 3 rationals (24 bytes) and accuracy 1 (8): pad layout above is
        // lat(24) + lon(24) + acc(8); the loop wrote 7 pairs, lat=3, lon=3, acc=1.
        t
    }

    fn jpeg_with_exif(tiff: &[u8]) -> Vec<u8> {
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(tiff);
        with_app1(&gradient_jpeg(16, 16), &payload)
    }

    #[test]
    fn parses_all_fields() {
        let e = parse_jpeg_exif(&jpeg_with_exif(&tiff_le(6)));
        assert_eq!(e.orientation, Orientation::Right);
        assert_eq!(e.make.as_deref(), Some("Acme"));
        assert_eq!(e.model.as_deref(), Some("Cam-9"));
        // Wall clock 2024-02-29 12:30:45, no offset tag: local, never UTC.
        assert_eq!(
            e.capture_time,
            Some(CaptureTime {
                local_unix_ms: 1_709_209_845_000,
                utc_offset_min: None
            })
        );
        let g = e.gps.unwrap();
        assert_eq!((g.lat, g.lon, g.accuracy_m), (51.5, -0.125, Some(5.0)));
        assert_eq!(g.source, GpsSource::Exif);
    }

    #[test]
    fn offset_time_original_is_read() {
        for (raw, want) in [
            (b"+02:00\0".as_slice(), Some(120)),
            (b"-05:30\0", Some(-330)),
            (b"+00:00\0", Some(0)),
            (b"+99:00\0", None),
            (b"0200\0\0\0", None),
            (b"+02:0x\0", None),
        ] {
            let e = parse_jpeg_exif(&jpeg_with_exif(&tiff_le_with(1, Some(raw))));
            let t = e.capture_time.unwrap();
            assert_eq!(t.local_unix_ms, 1_709_209_845_000, "{raw:?}");
            assert_eq!(t.utc_offset_min, want, "{raw:?}");
            // GPS after the longer EXIF IFD still parses.
            assert_eq!(e.gps.unwrap().lat, 51.5);
        }
        let e = parse_jpeg_exif(&jpeg_with_exif(&tiff_le_with(1, Some(b"+02:00\0"))));
        assert_eq!(
            e.capture_time.unwrap().utc_unix_ms(),
            Some(1_709_202_645_000)
        );
    }

    #[test]
    fn gps_without_both_coordinates_is_none() {
        let mut t = tiff_le(1);
        // Corrupt the GPS lon ref entry's tag (4th GPS entry's neighbour): flip lon tag.
        let gps_ifd = usize::try_from(u32::from_le_bytes(t[66..70].try_into().unwrap())).unwrap();
        // entries: lat_ref, lat, lon_ref, lon, acc; wreck lon (index 3).
        let lon_tag = gps_ifd + 2 + 3 * 12;
        t[lon_tag..lon_tag + 2].copy_from_slice(&0x7777u16.to_le_bytes());
        let e = parse_jpeg_exif(&jpeg_with_exif(&t));
        assert_eq!(e.gps, None);
    }

    #[test]
    fn orientation_table() {
        for (v, want) in [
            (1, Orientation::Up),
            (2, Orientation::FlipH),
            (3, Orientation::Down),
            (4, Orientation::FlipV),
            (5, Orientation::Transpose),
            (6, Orientation::Right),
            (7, Orientation::Transverse),
            (8, Orientation::Left),
            (0, Orientation::Up),
            (99, Orientation::Up),
        ] {
            let e = parse_jpeg_exif(&jpeg_with_exif(&tiff_le(v)));
            assert_eq!(e.orientation, want, "exif orientation {v}");
        }
    }

    #[test]
    fn no_exif_is_empty() {
        assert_eq!(parse_jpeg_exif(&gradient_jpeg(8, 8)), CaptureExif::empty());
    }

    #[test]
    fn truncated_and_garbage_never_panic() {
        let full = jpeg_with_exif(&tiff_le(6));
        for cut in 0..full.len().min(260) {
            let _ = parse_jpeg_exif(full.get(..cut).unwrap());
        }
        // Bit-flip sweep over the EXIF region.
        for i in 0..full.len().min(260) {
            let mut m = full.clone();
            m[i] ^= 0xFF;
            let _ = parse_jpeg_exif(&m);
        }
        assert_eq!(parse_jpeg_exif(&[0xFF; 64]), CaptureExif::empty());
        assert_eq!(parse_jpeg_exif(&[]), CaptureExif::empty());
    }

    /// Cargo-fuzz-free fuzz harness: deterministic xorshift mutations (byte sets,
    /// bit flips, truncations, splices) over a full-featured EXIF block must never
    /// panic or hang, for both byte orders.
    #[test]
    fn mutation_fuzz_never_panics() {
        let mut seeds = vec![jpeg_with_exif(&tiff_le_with(6, Some(b"+02:00\0")))];
        let mut be = tiff_le_with(8, Some(b"-05:30\0"));
        be[..2].copy_from_slice(b"MM");
        seeds.push(jpeg_with_exif(&be));
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pick = |r: u64, n: usize| usize::try_from(r % u64::try_from(n).unwrap()).unwrap();
        for seed in &seeds {
            for _ in 0..20_000 {
                let mut m = seed.clone();
                let region = m.len().min(400);
                for _ in 0..=pick(next(), 6) {
                    let i = pick(next(), region.min(m.len()).max(1));
                    let kind = pick(next(), 4);
                    let (rnd, bit, special) = (next(), next() % 8, pick(next(), 4));
                    if kind == 3 {
                        m.truncate(i + 1);
                    } else if let Some(b) = m.get_mut(i) {
                        *b = match kind {
                            0 => u8::try_from(rnd & 0xFF).unwrap(),
                            1 => *b ^ (1 << bit),
                            _ => [0x00, 0xFF, 0x7F, 0x80][special],
                        };
                    }
                }
                let _ = parse_jpeg_exif(&m);
            }
        }
    }

    #[test]
    fn hostile_offsets_and_counts_are_ignored() {
        let mut t = tiff_le(1);
        // Make entry (first, bytes 10..22): count huge, offset huge.
        t[14..18].copy_from_slice(&u32::MAX.to_le_bytes());
        t[18..22].copy_from_slice(&u32::MAX.to_le_bytes());
        let e = parse_jpeg_exif(&jpeg_with_exif(&t));
        assert_eq!(e.make, None);
        assert_eq!(e.model.as_deref(), Some("Cam-9"));
    }

    #[test]
    fn big_endian_orientation() {
        let mut t = b"MM\0\x2a\0\0\0\x08".to_vec();
        t.extend_from_slice(&[0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0, 0, 0]);
        let e = parse_jpeg_exif(&jpeg_with_exif(&t));
        assert_eq!(e.orientation, Orientation::Left);
    }

    #[test]
    fn offset_parser_edges() {
        assert_eq!(parse_offset_min("+14:00"), Some(840));
        assert_eq!(parse_offset_min("-00:59"), Some(-59));
        assert_eq!(parse_offset_min(""), None);
        assert_eq!(parse_offset_min("+2:00"), None);
        assert_eq!(parse_offset_min("+02:60"), None);
    }

    #[test]
    fn datetime_edge_cases() {
        assert_eq!(parse_datetime_ms("1970:01:01 00:00:00"), Some(0));
        assert_eq!(parse_datetime_ms("2024:13:01 00:00:00"), None);
        assert_eq!(parse_datetime_ms("garbage"), None);
        assert_eq!(parse_datetime_ms("    :  :     :  :  "), None);
    }
}
