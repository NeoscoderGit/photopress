//! Deterministic CBOR codec of the signed record head (PACK_FORMAT s2.1).
//! Head bytes are hashed and signed exactly as stored; a reader parses them strictly and never
//! re-encodes. `peek_head` is the one lenient parse: it only extracts what is needed to find the
//! trusted key and to frame the item, before the signature is checked.

use crate::cbor::{CborError, Reader, Writer};
use photopress_domain::pack::check_version;
use photopress_domain::{
    Assembly, DeviceId, DomainError, LayerRef, PackSettings, PhotoEntry, RecordHead, Sha256Digest,
};

fn bad(step: &'static str) -> DomainError {
    DomainError::Malformed { step }
}

fn cb(step: &'static str) -> impl Fn(CborError) -> DomainError {
    move |_| bad(step)
}

/// Encodes `head` as deterministic CBOR (keys 0..=7 ascending).
pub fn encode_head(head: &RecordHead) -> Vec<u8> {
    let mut w = Writer::new();
    w.map(8);
    w.uint(0);
    w.uint(u64::from(head.version));
    w.uint(1);
    w.bstr(&head.record_id);
    w.uint(2);
    w.tstr(head.device_id.as_str());
    w.uint(3);
    w.bstr(&head.key_id);
    w.uint(4);
    w.bstr(head.prev_hash.as_bytes());
    w.uint(5);
    w.bstr(head.manifest_sha256.as_bytes());
    w.uint(6);
    w.uint(u64::from(head.manifest_len));
    w.uint(7);
    w.array(head.photos.len());
    for p in &head.photos {
        w.map(4);
        w.uint(0);
        w.uint(u64::from(p.photo_id));
        w.uint(1);
        w.bstr(p.photo_sha256.as_bytes());
        w.uint(2);
        w.uint(p.assembly.as_u64());
        w.uint(3);
        w.array(p.layers.len());
        for l in &p.layers {
            w.array(2);
            w.uint(u64::from(l.len));
            w.bstr(l.sha256.as_bytes());
        }
    }
    w.into_bytes()
}

/// What a lenient parse of an unverified head yields (enough to find the key and frame the item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadPeek {
    pub version: u64,
    pub record_id: [u8; 16],
    pub device_id: String,
    pub key_id: [u8; 8],
    pub manifest_len: u64,
}

/// Lenient extraction of `v`, `record_id`, `key_id`, `manifest_len` (first occurrence wins).
/// `Err` means the head cannot be attributed to any key: the caller reports `BadSignature`.
pub fn peek_head(bytes: &[u8]) -> Result<HeadPeek, CborError> {
    let mut r = Reader::lenient(bytes);
    let mut keys = r.map()?;
    let (mut v, mut rid, mut dev, mut kid, mut mlen) = (None, None, None, None, None);
    while let Some(k) = r.next_key(&mut keys)? {
        match k {
            0 if v.is_none() => v = Some(r.uint()?),
            1 if rid.is_none() => {
                rid = Some(<[u8; 16]>::try_from(r.bstr()?).map_err(|_| CborError)?)
            }
            2 if dev.is_none() => dev = Some(r.tstr()?.to_owned()),
            3 if kid.is_none() => {
                kid = Some(<[u8; 8]>::try_from(r.bstr()?).map_err(|_| CborError)?)
            }
            6 if mlen.is_none() => mlen = Some(r.uint()?),
            _ => r.skip(8)?,
        }
    }
    Ok(HeadPeek {
        version: v.ok_or(CborError)?,
        record_id: rid.ok_or(CborError)?,
        device_id: dev.ok_or(CborError)?,
        key_id: kid.ok_or(CborError)?,
        manifest_len: mlen.ok_or(CborError)?,
    })
}

fn digest(r: &mut Reader<'_>, step: &'static str) -> Result<Sha256Digest, DomainError> {
    Sha256Digest::new(r.bstr().map_err(cb(step))?).map_err(|_| bad(step))
}

/// Strict decode and validation of stored head bytes: version, limits (before allocation),
/// canonical form, structure. A head over `max_head_bytes` is `OverSizeCap`.
pub fn decode_head(bytes: &[u8], settings: &PackSettings) -> Result<RecordHead, DomainError> {
    if bytes.len() > usize::try_from(settings.max_head_bytes).unwrap_or(usize::MAX) {
        return Err(DomainError::OverSizeCap { field: "head" });
    }
    let mut r = Reader::strict(bytes);
    let mut keys = r.map().map_err(cb("head"))?;
    let mut version = None;
    let mut record_id = None;
    let mut device = None;
    let mut key_id = None;
    let mut prev = None;
    let mut msha = None;
    let mut mlen = None;
    let mut photos: Option<Vec<PhotoEntry>> = None;
    while let Some(k) = r.next_key(&mut keys).map_err(cb("head_key"))? {
        match k {
            0 => {
                let v = r.uint().map_err(cb("head.v"))?;
                check_version(v, "head.v")?;
                version = Some(u16::try_from(v).map_err(|_| bad("head.v"))?);
            }
            1 => {
                record_id = Some(
                    <[u8; 16]>::try_from(r.bstr().map_err(cb("record_id"))?)
                        .map_err(|_| bad("record_id"))?,
                )
            }
            2 => {
                let s = r.tstr().map_err(cb("device_id"))?;
                device = Some(DeviceId::new(s).map_err(|_| bad("device_id"))?);
            }
            3 => {
                key_id = Some(
                    <[u8; 8]>::try_from(r.bstr().map_err(cb("key_id"))?)
                        .map_err(|_| bad("key_id"))?,
                )
            }
            4 => prev = Some(digest(&mut r, "prev_hash")?),
            5 => msha = Some(digest(&mut r, "manifest_sha256")?),
            6 => {
                mlen = Some(
                    u32::try_from(r.uint().map_err(cb("manifest_len"))?).map_err(|_| {
                        DomainError::OverSizeCap {
                            field: "manifest_len",
                        }
                    })?,
                )
            }
            7 => photos = Some(decode_photos(&mut r, settings)?),
            _ => return Err(bad("head_key")),
        }
    }
    r.finish().map_err(cb("head_trailing"))?;
    let head = RecordHead {
        version: version.ok_or(bad("head.v"))?,
        record_id: record_id.ok_or(bad("record_id"))?,
        device_id: device.ok_or(bad("device_id"))?,
        key_id: key_id.ok_or(bad("key_id"))?,
        prev_hash: prev.ok_or(bad("prev_hash"))?,
        manifest_sha256: msha.ok_or(bad("manifest_sha256"))?,
        manifest_len: mlen.ok_or(bad("manifest_len"))?,
        photos: photos.ok_or(bad("photos"))?,
    };
    head.validate(settings)?;
    Ok(head)
}

fn decode_photos(
    r: &mut Reader<'_>,
    settings: &PackSettings,
) -> Result<Vec<PhotoEntry>, DomainError> {
    let n = r.array().map_err(cb("photos"))?;
    if n > usize::from(settings.max_photos) {
        return Err(DomainError::OverSizeCap { field: "photos" });
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let mut keys = r.map().map_err(cb("photo"))?;
        let (mut id, mut sha, mut asm, mut layers) = (None, None, None, None);
        while let Some(k) = r.next_key(&mut keys).map_err(cb("photo_key"))? {
            match k {
                0 => {
                    id = Some(
                        u16::try_from(r.uint().map_err(cb("photo_id"))?)
                            .map_err(|_| bad("photo_id"))?,
                    )
                }
                1 => sha = Some(digest(r, "photo_sha256")?),
                2 => asm = Some(Assembly::from_u64(r.uint().map_err(cb("assembly"))?)),
                3 => layers = Some(decode_layers(r, settings)?),
                _ => return Err(bad("photo_key")),
            }
        }
        out.push(PhotoEntry {
            photo_id: id.ok_or(bad("photo_id"))?,
            photo_sha256: sha.ok_or(bad("photo_sha256"))?,
            assembly: asm.ok_or(bad("assembly"))?,
            layers: layers.ok_or(bad("layers"))?,
        });
    }
    Ok(out)
}

fn decode_layers(
    r: &mut Reader<'_>,
    settings: &PackSettings,
) -> Result<Vec<LayerRef>, DomainError> {
    let n = r.array().map_err(cb("layers"))?;
    let max = usize::from(settings.max_layers.min(PackSettings::FORMAT_MAX_LAYERS));
    if n > max {
        return Err(DomainError::OverSizeCap { field: "layers" });
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        if r.array().map_err(cb("layer"))? != 2 {
            return Err(bad("layer"));
        }
        let len =
            u32::try_from(r.uint().map_err(cb("layer_len"))?).map_err(|_| bad("layer_len"))?;
        if len == 0 {
            return Err(bad("layer_len"));
        }
        out.push(LayerRef {
            len,
            sha256: digest(r, "layer_sha256")?,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use photopress_domain::{ErrorCode, FORMAT_VERSION};

    fn d(b: u8) -> Sha256Digest {
        Sha256Digest::from_array([b; 32])
    }

    pub fn sample_head() -> RecordHead {
        let photo = |id: u16, asm: Assembly, layers: &[(u32, u8)]| PhotoEntry {
            photo_id: id,
            photo_sha256: d(7),
            assembly: asm,
            layers: layers
                .iter()
                .map(|(len, b)| LayerRef {
                    len: *len,
                    sha256: d(*b),
                })
                .collect(),
        };
        RecordHead {
            version: FORMAT_VERSION,
            record_id: [1; 16],
            device_id: DeviceId::new("dev-1").unwrap(),
            key_id: [2; 8],
            prev_hash: d(0),
            manifest_sha256: d(3),
            manifest_len: 50,
            photos: vec![
                photo(0, Assembly::Single, &[(100, 7)]),
                photo(1, Assembly::Opaque(9), &[(300, 4), (70_000, 5)]),
            ],
        }
    }

    fn code(r: Result<RecordHead, DomainError>) -> ErrorCode {
        r.unwrap_err().code()
    }

    #[test]
    fn round_trip_and_peek() {
        let h = sample_head();
        let b = encode_head(&h);
        assert_eq!(decode_head(&b, &PackSettings::default()).unwrap(), h);
        let p = peek_head(&b).unwrap();
        assert_eq!(
            (p.version, p.record_id, p.key_id, p.manifest_len),
            (1, [1; 16], [2; 8], 50)
        );
        // Deterministic: encoding twice gives the same bytes.
        assert_eq!(b, encode_head(&h));
    }

    #[test]
    fn every_byte_flip_and_truncation_never_panics() {
        let b = encode_head(&sample_head());
        for i in 0..b.len() {
            let mut m = b.clone();
            *m.get_mut(i).unwrap() ^= 0xFF;
            let _ = decode_head(&m, &PackSettings::default());
            let _ = peek_head(&m);
            let _ = decode_head(b.get(..i).unwrap(), &PackSettings::default());
            let _ = peek_head(b.get(..i).unwrap());
        }
    }

    #[test]
    fn rejects_noncanonical_trailing_unknown_and_future() {
        let s = PackSettings::default();
        let b = encode_head(&sample_head());
        let mut t = b.clone();
        t.push(0);
        assert_eq!(code(decode_head(&t, &s)), ErrorCode::Malformed);
        // Non-shortest integer for key 0 (0x00 -> 0x18 0x00 shifts the rest).
        let mut ns = vec![b[0], 0x18, 0x00, 0x18, 0x01];
        ns.extend(b.get(3..).unwrap());
        assert_eq!(code(decode_head(&ns, &s)), ErrorCode::Malformed);
        // Unknown extra key 8.
        let mut unk = b.clone();
        *unk.get_mut(0).unwrap() = 0xa9;
        unk.extend([0x08, 0x00]);
        assert_eq!(code(decode_head(&unk, &s)), ErrorCode::Malformed);
        // Version 2 (only the value of key 0 changes).
        let mut v2 = b.clone();
        *v2.get_mut(2).unwrap() = 0x02;
        assert_eq!(code(decode_head(&v2, &s)), ErrorCode::UnsupportedVersion);
        assert_eq!(peek_head(&v2).unwrap().version, 2);
        // Duplicate key (two key-0 entries): strict rejects, lenient peek still finds the key.
        let dup = [0xa2, 0x00, 0x01, 0x00, 0x01];
        assert!(peek_head(&dup).is_err());
        assert_eq!(code(decode_head(&dup, &s)), ErrorCode::Malformed);
    }

    #[test]
    fn limits_come_before_allocation() {
        let s = PackSettings {
            max_head_bytes: 40,
            ..PackSettings::default()
        };
        assert_eq!(
            code(decode_head(&encode_head(&sample_head()), &s)),
            ErrorCode::OverSizeCap
        );
        // 2^32 photos claimed with nothing behind it.
        let hostile = [0xa1, 0x07, 0x9a, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(
            code(decode_head(&hostile, &PackSettings::default())),
            ErrorCode::Malformed
        );
        // 300 photos with enough bytes behind it hit the max_photos cap.
        let mut w = Writer::new();
        w.map(1);
        w.uint(7);
        w.array(300);
        let mut big = w.into_bytes();
        big.extend(vec![0u8; 600]);
        assert_eq!(
            code(decode_head(&big, &PackSettings::default())),
            ErrorCode::OverSizeCap
        );
    }

    #[test]
    fn a_zero_length_layer_is_malformed() {
        let mut h = sample_head();
        let layer = h.photos[0].layers.first_mut().unwrap();
        layer.len = 0;
        assert_eq!(
            code(decode_head(&encode_head(&h), &PackSettings::default())),
            ErrorCode::Malformed
        );
    }
}
