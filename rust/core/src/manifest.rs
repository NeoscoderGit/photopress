//! Deterministic CBOR codec of the manifest `[summary, photos]` (PACK_FORMAT s2.3).
//! The manifest mirrors every `CaptureMeta` field a capture has; absent fields are omitted keys,
//! never zero or null (except the stated `accuracy_m` / offset nulls). Lat/lon never enter errors.

use crate::cbor::{CborError, Reader, Writer};
use photopress_domain::{CaptureMeta, CaptureTime, DomainError, GpsFix, GpsSource, RecordHead};

fn bad(step: &'static str) -> DomainError {
    DomainError::Malformed { step }
}

fn cb(step: &'static str) -> impl Fn(CborError) -> DomainError {
    move |_| bad(step)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSummary {
    pub outlet: String,
    pub user: String,
    pub device: String,
    pub photo_count: u64,
    pub first_phone_time_ms: i64,
    pub last_phone_time_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ManifestPhoto {
    pub photo_id: u16,
    pub meta: CaptureMeta,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ManifestDoc {
    pub summary: ManifestSummary,
    pub photos: Vec<ManifestPhoto>,
}

/// Encodes the manifest of one visit. `photos` are `(photo_id, meta)` in head order; all must share
/// user, device and outlet (one record = one outlet visit) and carry finite GPS.
pub fn encode_manifest(photos: &[(u16, &CaptureMeta)]) -> Result<Vec<u8>, DomainError> {
    let first = photos.first().ok_or(bad("photos"))?.1;
    if photos
        .iter()
        .any(|(_, m)| m.user != first.user || m.device != first.device || m.outlet != first.outlet)
    {
        return Err(bad("mixed_meta"));
    }
    let times = photos.iter().map(|(_, m)| m.phone_time_unix_ms);
    let lo = times.clone().min().ok_or(bad("photos"))?;
    let hi = times.max().ok_or(bad("photos"))?;
    let mut w = Writer::new();
    w.array(2);
    w.map(6);
    w.uint(0);
    w.tstr(&first.outlet);
    w.uint(1);
    w.tstr(&first.user);
    w.uint(2);
    w.tstr(&first.device);
    w.uint(3);
    w.uint(u64::try_from(photos.len()).map_err(|_| bad("photos"))?);
    w.uint(4);
    w.int(lo);
    w.uint(5);
    w.int(hi);
    w.array(photos.len());
    for (id, m) in photos {
        encode_photo(&mut w, *id, m)?;
    }
    Ok(w.into_bytes())
}

fn encode_photo(w: &mut Writer, id: u16, m: &CaptureMeta) -> Result<(), DomainError> {
    let n = 6
        + usize::from(m.gps.is_some())
        + usize::from(m.gps_time_unix_ms.is_some())
        + usize::from(m.exif_capture_time.is_some())
        + usize::from(m.exif_make.is_some())
        + usize::from(m.exif_model.is_some());
    w.map(n);
    w.uint(0);
    w.uint(u64::from(id));
    w.uint(1);
    w.tstr(&m.user);
    w.uint(2);
    w.tstr(&m.device);
    w.uint(3);
    w.tstr(&m.outlet);
    if let Some(g) = &m.gps {
        if !g.lat.is_finite() || !g.lon.is_finite() || g.accuracy_m.is_some_and(|a| !a.is_finite())
        {
            return Err(bad("gps"));
        }
        w.uint(4);
        w.array(4);
        w.f64(g.lat);
        w.f64(g.lon);
        match g.accuracy_m {
            Some(a) => w.f32(a),
            None => w.null(),
        }
        w.uint(match g.source {
            GpsSource::Host => 0,
            GpsSource::Exif => 1,
        });
    }
    w.uint(5);
    w.int(m.phone_time_unix_ms);
    if let Some(t) = m.gps_time_unix_ms {
        w.uint(6);
        w.int(t);
    }
    w.uint(7);
    w.bool(m.imported);
    if let Some(t) = &m.exif_capture_time {
        w.uint(8);
        w.array(2);
        w.int(t.local_unix_ms);
        match t.utc_offset_min {
            Some(o) => w.int(i64::from(o)),
            None => w.null(),
        }
    }
    if let Some(s) = &m.exif_make {
        w.uint(9);
        w.tstr(s);
    }
    if let Some(s) = &m.exif_model {
        w.uint(10);
        w.tstr(s);
    }
    Ok(())
}

/// Strict decode; `max_photos` bounds the array before allocation.
pub fn decode_manifest(bytes: &[u8], max_photos: u16) -> Result<ManifestDoc, DomainError> {
    let mut r = Reader::strict(bytes);
    if r.array().map_err(cb("manifest"))? != 2 {
        return Err(bad("manifest"));
    }
    let summary = decode_summary(&mut r)?;
    let n = r.array().map_err(cb("manifest_photos"))?;
    if n > usize::from(max_photos) {
        return Err(DomainError::OverSizeCap { field: "photos" });
    }
    let mut photos = Vec::with_capacity(n);
    for _ in 0..n {
        photos.push(decode_photo(&mut r)?);
    }
    r.finish().map_err(cb("manifest_trailing"))?;
    Ok(ManifestDoc { summary, photos })
}

fn decode_summary(r: &mut Reader<'_>) -> Result<ManifestSummary, DomainError> {
    let mut keys = r.map().map_err(cb("summary"))?;
    let (mut outlet, mut user, mut device, mut count, mut first, mut last) =
        (None, None, None, None, None, None);
    while let Some(k) = r.next_key(&mut keys).map_err(cb("summary_key"))? {
        match k {
            0 => outlet = Some(r.tstr().map_err(cb("summary.outlet"))?.to_owned()),
            1 => user = Some(r.tstr().map_err(cb("summary.user"))?.to_owned()),
            2 => device = Some(r.tstr().map_err(cb("summary.device"))?.to_owned()),
            3 => count = Some(r.uint().map_err(cb("summary.count"))?),
            4 => first = Some(r.int().map_err(cb("summary.first"))?),
            5 => last = Some(r.int().map_err(cb("summary.last"))?),
            _ => return Err(bad("summary_key")),
        }
    }
    Ok(ManifestSummary {
        outlet: outlet.ok_or(bad("summary.outlet"))?,
        user: user.ok_or(bad("summary.user"))?,
        device: device.ok_or(bad("summary.device"))?,
        photo_count: count.ok_or(bad("summary.count"))?,
        first_phone_time_ms: first.ok_or(bad("summary.first"))?,
        last_phone_time_ms: last.ok_or(bad("summary.last"))?,
    })
}

fn decode_gps(r: &mut Reader<'_>) -> Result<GpsFix, DomainError> {
    if r.array().map_err(cb("gps"))? != 4 {
        return Err(bad("gps"));
    }
    let lat = r.f64().map_err(cb("gps"))?;
    let lon = r.f64().map_err(cb("gps"))?;
    let accuracy_m = if r.take_null().map_err(cb("gps"))? {
        None
    } else {
        Some(r.f32().map_err(cb("gps"))?)
    };
    let source = match r.uint().map_err(cb("gps"))? {
        0 => GpsSource::Host,
        1 => GpsSource::Exif,
        _ => return Err(bad("gps_source")),
    };
    Ok(GpsFix {
        lat,
        lon,
        accuracy_m,
        source,
    })
}

fn decode_exif_time(r: &mut Reader<'_>) -> Result<CaptureTime, DomainError> {
    if r.array().map_err(cb("exif_time"))? != 2 {
        return Err(bad("exif_time"));
    }
    let local_unix_ms = r.int().map_err(cb("exif_time"))?;
    let utc_offset_min = if r.take_null().map_err(cb("exif_time"))? {
        None
    } else {
        Some(i16::try_from(r.int().map_err(cb("exif_time"))?).map_err(|_| bad("exif_time"))?)
    };
    Ok(CaptureTime {
        local_unix_ms,
        utc_offset_min,
    })
}

fn decode_photo(r: &mut Reader<'_>) -> Result<ManifestPhoto, DomainError> {
    let mut keys = r.map().map_err(cb("photo"))?;
    let mut id = None;
    let (mut user, mut device, mut outlet) = (None, None, None);
    let (mut gps, mut phone, mut gps_t, mut imported) = (None, None, None, None);
    let (mut exif_t, mut make, mut model) = (None, None, None);
    while let Some(k) = r.next_key(&mut keys).map_err(cb("photo_key"))? {
        match k {
            0 => {
                id = Some(
                    u16::try_from(r.uint().map_err(cb("photo_id"))?)
                        .map_err(|_| bad("photo_id"))?,
                )
            }
            1 => user = Some(r.tstr().map_err(cb("user"))?.to_owned()),
            2 => device = Some(r.tstr().map_err(cb("device"))?.to_owned()),
            3 => outlet = Some(r.tstr().map_err(cb("outlet"))?.to_owned()),
            4 => gps = Some(decode_gps(r)?),
            5 => phone = Some(r.int().map_err(cb("phone_time"))?),
            6 => gps_t = Some(r.int().map_err(cb("gps_time"))?),
            7 => imported = Some(r.bool().map_err(cb("imported"))?),
            8 => exif_t = Some(decode_exif_time(r)?),
            9 => make = Some(r.tstr().map_err(cb("exif_make"))?.to_owned()),
            10 => model = Some(r.tstr().map_err(cb("exif_model"))?.to_owned()),
            _ => return Err(bad("photo_key")),
        }
    }
    Ok(ManifestPhoto {
        photo_id: id.ok_or(bad("photo_id"))?,
        meta: CaptureMeta {
            user: user.ok_or(bad("user"))?,
            device: device.ok_or(bad("device"))?,
            outlet: outlet.ok_or(bad("outlet"))?,
            gps,
            phone_time_unix_ms: phone.ok_or(bad("phone_time"))?,
            gps_time_unix_ms: gps_t,
            imported: imported.ok_or(bad("imported"))?,
            exif_capture_time: exif_t,
            exif_make: make,
            exif_model: model,
        },
    })
}

/// The manifest of a validly signed head must agree with it and with its own summary
/// (`Malformed` otherwise; PACK_FORMAT s2.3).
pub fn check_manifest_against_head(
    doc: &ManifestDoc,
    head: &RecordHead,
) -> Result<(), DomainError> {
    let s = &doc.summary;
    if s.device != head.device_id.as_str() {
        return Err(bad("manifest_device"));
    }
    if doc.photos.len() != head.photos.len()
        || s.photo_count != u64::try_from(doc.photos.len()).map_err(|_| bad("photos"))?
    {
        return Err(bad("manifest_count"));
    }
    let times = doc.photos.iter().map(|p| p.meta.phone_time_unix_ms);
    if times.clone().min() != Some(s.first_phone_time_ms)
        || times.max() != Some(s.last_phone_time_ms)
    {
        return Err(bad("manifest_times"));
    }
    for (p, h) in doc.photos.iter().zip(&head.photos) {
        if p.photo_id != h.photo_id {
            return Err(bad("manifest_photo_id"));
        }
        let m = &p.meta;
        if m.user != s.user || m.device != s.device || m.outlet != s.outlet {
            return Err(bad("manifest_summary"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn full_meta(t: i64) -> CaptureMeta {
        CaptureMeta {
            user: "u1".into(),
            device: "dev-1".into(),
            outlet: "outlet-9".into(),
            gps: Some(GpsFix {
                lat: 23.8103,
                lon: 90.4125,
                accuracy_m: Some(4.5),
                source: GpsSource::Exif,
            }),
            phone_time_unix_ms: t,
            gps_time_unix_ms: Some(t - 1500),
            imported: true,
            exif_capture_time: Some(CaptureTime {
                local_unix_ms: t + 5,
                utc_offset_min: Some(-330),
            }),
            exif_make: Some("Acme".into()),
            exif_model: Some("X1".into()),
        }
    }

    pub fn bare_meta(t: i64) -> CaptureMeta {
        CaptureMeta {
            user: "u1".into(),
            device: "dev-1".into(),
            outlet: "outlet-9".into(),
            gps: None,
            phone_time_unix_ms: t,
            gps_time_unix_ms: None,
            imported: false,
            exif_capture_time: None,
            exif_make: None,
            exif_model: None,
        }
    }

    #[test]
    fn every_capture_field_round_trips_and_absent_stays_absent() {
        let (a, b) = (full_meta(2000), bare_meta(1000));
        let bytes = encode_manifest(&[(0, &a), (1, &b)]).unwrap();
        let doc = decode_manifest(&bytes, 255).unwrap();
        assert_eq!(doc.photos[0].meta, a);
        assert_eq!(doc.photos[1].meta, b);
        assert_eq!(doc.summary.first_phone_time_ms, 1000);
        assert_eq!(doc.summary.last_phone_time_ms, 2000);
        // A bare photo's map has exactly the 6 mandatory keys (no zero/empty placeholders).
        assert!(doc.photos[1].meta.gps.is_none() && doc.photos[1].meta.exif_make.is_none());
        let only_bare = encode_manifest(&[(0, &b)]).unwrap();
        assert!(
            !only_bare.windows(1).any(|w| w == [0xf6]),
            "no null in a bare manifest"
        );
    }

    #[test]
    fn clock_tamper_is_visible_both_times_kept_unmodified() {
        let mut m = bare_meta(1_700_000_000_000);
        // Phone clock an hour and 7 s ahead of the GPS clock.
        m.gps_time_unix_ms = Some(1_700_000_000_000 - 3_607_000);
        let bytes = encode_manifest(&[(0, &m)]).unwrap();
        let got = &decode_manifest(&bytes, 255).unwrap().photos[0].meta;
        assert_eq!(got.phone_time_unix_ms, 1_700_000_000_000);
        assert_eq!(got.gps_time_unix_ms, Some(1_700_000_000_000 - 3_607_000));
        assert_eq!(
            got.phone_time_unix_ms - got.gps_time_unix_ms.unwrap(),
            3_607_000
        );
    }

    #[test]
    fn gps_without_accuracy_and_exif_without_offset() {
        let mut m = full_meta(10);
        m.gps = Some(GpsFix {
            lat: 1.0,
            lon: 2.0,
            accuracy_m: None,
            source: GpsSource::Host,
        });
        m.exif_capture_time = Some(CaptureTime {
            local_unix_ms: 3,
            utc_offset_min: None,
        });
        let bytes = encode_manifest(&[(0, &m)]).unwrap();
        assert_eq!(decode_manifest(&bytes, 255).unwrap().photos[0].meta, m);
    }

    #[test]
    fn mixed_meta_and_non_finite_gps_rejected() {
        let a = bare_meta(1);
        let mut b = bare_meta(2);
        b.outlet = "other".into();
        assert!(encode_manifest(&[(0, &a), (1, &b)]).is_err());
        let mut g = bare_meta(1);
        g.gps = Some(GpsFix {
            lat: f64::NAN,
            lon: 0.0,
            accuracy_m: None,
            source: GpsSource::Host,
        });
        assert!(encode_manifest(&[(0, &g)]).is_err());
        assert!(encode_manifest(&[]).is_err());
    }

    #[test]
    fn truncation_flip_and_hostile_never_panic_and_errors_hide_gps() {
        let a = full_meta(2000);
        let bytes = encode_manifest(&[(0, &a)]).unwrap();
        for i in 0..bytes.len() {
            let _ = decode_manifest(bytes.get(..i).unwrap(), 255);
            let mut m = bytes.clone();
            *m.get_mut(i).unwrap() ^= 0xA5;
            if let Err(e) = decode_manifest(&m, 255) {
                let s = format!("{e} {e:?}");
                assert!(!s.contains("23.81") && !s.contains("90.41"));
            }
        }
        assert!(decode_manifest(&[0x82, 0xa0, 0x9a, 0xff, 0xff, 0xff, 0xff], 255).is_err());
        let mut t = bytes.clone();
        t.push(0);
        assert!(decode_manifest(&t, 255).is_err());
        let over = decode_manifest(&bytes, 0).unwrap_err();
        assert_eq!(over.code(), photopress_domain::ErrorCode::OverSizeCap);
    }
}
