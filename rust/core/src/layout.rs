//! Byte layout of the sealed pack preamble (PACK_FORMAT s4.1) and chunk geometry.

use photopress_domain::{
    DomainError, PackPreamble, PackSettings, Sha256Digest, PREAMBLE_LEN, PREAMBLE_MAGIC,
};

fn rd<const N: usize>(b: &[u8], off: usize) -> Option<[u8; N]> {
    b.get(off..off.checked_add(N)?)?.try_into().ok()
}

/// 128 bytes, little-endian integers, in the order of PACK_FORMAT s4.1.
pub fn encode_preamble(p: &PackPreamble) -> [u8; PREAMBLE_LEN] {
    let mut v: Vec<u8> = Vec::with_capacity(PREAMBLE_LEN);
    v.extend(PREAMBLE_MAGIC);
    v.extend(p.format_version.to_le_bytes());
    v.extend(p.flags.to_le_bytes());
    v.extend(p.pack_id);
    v.extend(p.chunk_size.to_le_bytes());
    v.extend(p.record_count.to_le_bytes());
    v.extend(p.body_len.to_le_bytes());
    v.extend(p.summary_len.to_le_bytes());
    v.extend(p.base_len.to_le_bytes());
    v.extend(p.refine_len.to_le_bytes());
    v.extend(p.index_sha256.as_bytes());
    v.extend(p.last_record_hash.as_bytes());
    let mut out = [0u8; PREAMBLE_LEN];
    let n = v.len().min(PREAMBLE_LEN);
    if let (Some(dst), Some(src)) = (out.get_mut(..n), v.get(..n)) {
        dst.copy_from_slice(src);
    }
    out
}

/// Parses and validates a preamble: magic, version, limits, structure (in that order).
pub fn decode_preamble(b: &[u8], settings: &PackSettings) -> Result<PackPreamble, DomainError> {
    let bad = |step| DomainError::Malformed { step };
    if b.len() != PREAMBLE_LEN {
        return Err(bad("preamble_len"));
    }
    if b.get(..4) != Some(PREAMBLE_MAGIC.as_slice()) {
        return Err(bad("magic"));
    }
    let digest = |off| {
        rd::<32>(b, off)
            .map(Sha256Digest::from_array)
            .ok_or(bad("preamble"))
    };
    let p = PackPreamble {
        format_version: u16::from_le_bytes(rd(b, 4).ok_or(bad("preamble"))?),
        flags: u16::from_le_bytes(rd(b, 6).ok_or(bad("preamble"))?),
        pack_id: rd(b, 8).ok_or(bad("preamble"))?,
        chunk_size: u32::from_le_bytes(rd(b, 24).ok_or(bad("preamble"))?),
        record_count: u32::from_le_bytes(rd(b, 28).ok_or(bad("preamble"))?),
        body_len: u64::from_le_bytes(rd(b, 32).ok_or(bad("preamble"))?),
        summary_len: u64::from_le_bytes(rd(b, 40).ok_or(bad("preamble"))?),
        base_len: u64::from_le_bytes(rd(b, 48).ok_or(bad("preamble"))?),
        refine_len: u64::from_le_bytes(rd(b, 56).ok_or(bad("preamble"))?),
        index_sha256: digest(64)?,
        last_record_hash: digest(96)?,
    };
    p.validate(settings)?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use photopress_domain::ErrorCode;

    fn sample() -> PackPreamble {
        PackPreamble {
            format_version: 1,
            flags: 0,
            pack_id: [9; 16],
            chunk_size: 32_768,
            record_count: 3,
            body_len: 100_000,
            summary_len: 4_000,
            base_len: 96_000,
            refine_len: 0,
            index_sha256: Sha256Digest::from_array([5; 32]),
            last_record_hash: Sha256Digest::from_array([6; 32]),
        }
    }

    #[test]
    fn round_trip_and_fixed_offsets() {
        let p = sample();
        let b = encode_preamble(&p);
        assert_eq!(decode_preamble(&b, &PackSettings::default()).unwrap(), p);
        assert_eq!(&b[..4], b"IEPK");
        assert_eq!(&b[4..6], &[1, 0]);
        assert_eq!(&b[8..24], &[9; 16]);
        assert_eq!(&b[24..28], &32_768u32.to_le_bytes());
        assert_eq!(&b[32..40], &100_000u64.to_le_bytes());
        assert_eq!(&b[64..96], &[5; 32]);
        assert_eq!(&b[96..128], &[6; 32]);
    }

    #[test]
    fn rejections_use_the_stable_codes() {
        let s = PackSettings::default();
        let code = |b: &[u8]| decode_preamble(b, &s).unwrap_err().code();
        let good = encode_preamble(&sample());
        assert_eq!(code(&good[..127]), ErrorCode::Malformed);
        let mut m = good;
        m[0] = b'X';
        assert_eq!(code(&m), ErrorCode::Malformed);
        let mut v = good;
        v[4] = 2;
        assert_eq!(code(&v), ErrorCode::UnsupportedVersion);
        let mut f = good;
        f[6] = 1;
        assert_eq!(code(&f), ErrorCode::Malformed);
        let mut big = sample();
        big.body_len = u64::MAX;
        assert_eq!(code(&encode_preamble(&big)), ErrorCode::OverSizeCap);
        let mut sections = sample();
        sections.base_len += 1;
        assert_eq!(code(&encode_preamble(&sections)), ErrorCode::Malformed);
        let mut chunk = sample();
        chunk.chunk_size = 100;
        assert_eq!(code(&encode_preamble(&chunk)), ErrorCode::Malformed);
    }

    #[test]
    fn every_flip_never_panics() {
        let good = encode_preamble(&sample());
        for i in 0..good.len() {
            for bit in 0..8u8 {
                let mut m = good;
                m[i] ^= 1 << bit;
                let _ = decode_preamble(&m, &PackSettings::default());
            }
        }
    }
}
