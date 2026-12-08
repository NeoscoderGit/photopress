//! Round 2: build one signed outlet record (PACK_FORMAT s2): manifest CBOR + zstd, head, signature.
//! Pure over ports (`Compressor`, `Signer`); no IO. The record id and `prev_hash` are inputs: a
//! rebuild after a crash passes the same ones and gets byte-identical head bytes.

use crate::chain::record_hash;
use crate::hash::sha256;
use crate::headcodec::encode_head;
use crate::manifest::encode_manifest;
use crate::pack_error::{port, PackError};
use crate::ports::{Compressor, RecordIdGen, Signer};
use photopress_domain::{
    Assembly, CaptureMeta, DeviceId, DomainError, ErrorCode, LayerRef, PackSettings, PhotoEntry,
    RecordHead, Sha256Digest, FORMAT_VERSION,
};

/// One photo of the visit: its metadata and layer bytes (one layer for round-1 output).
pub struct BuildPhoto<'a> {
    pub meta: &'a CaptureMeta,
    pub assembly: Assembly,
    /// SHA-256 of the final evidence file. `None` for `Single` (computed from layer 0); required
    /// for any other assembly.
    pub photo_sha256: Option<Sha256Digest>,
    pub layers: &'a [&'a [u8]],
}

pub struct BuildParams<'a> {
    pub record_id: [u8; 16],
    pub key_id: [u8; 8],
    pub prev_hash: &'a Sha256Digest,
    pub settings: &'a PackSettings,
}

/// A signed record without its blobs (the host keeps those; they are never copied here).
#[derive(Clone, PartialEq, Eq)]
pub struct BuiltRecord {
    pub head: RecordHead,
    /// Exactly the bytes that are hashed and signed.
    pub head_bytes: Vec<u8>,
    pub sig: [u8; 64],
    pub manifest_z: Vec<u8>,
    pub record_hash: Sha256Digest,
}

impl std::fmt::Debug for BuiltRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltRecord")
            .field(
                "record_id",
                &photopress_domain::pack::hex_id(&self.head.record_id),
            )
            .finish()
    }
}

/// Draws a fresh 16-byte record or pack id.
pub fn new_record_id(gen: &dyn RecordIdGen) -> Result<[u8; 16], PackError> {
    gen.next_id16().map_err(port("record_id"))
}

pub fn build_record(
    p: &BuildParams<'_>,
    photos: &[BuildPhoto<'_>],
    compressor: &dyn Compressor,
    signer: &dyn Signer,
) -> Result<BuiltRecord, PackError> {
    let settings = p.settings;
    settings.validate()?;
    let first = photos
        .first()
        .ok_or(DomainError::Malformed { step: "photos" })?;
    if photos.len() > usize::from(settings.max_photos) {
        return Err(DomainError::OverSizeCap { field: "photos" }.into());
    }
    let device_id = DeviceId::new(first.meta.device.as_str())
        .map_err(|_| DomainError::Malformed { step: "device_id" })?;

    let mut entries = Vec::with_capacity(photos.len());
    for (i, ph) in photos.iter().enumerate() {
        let photo_id =
            u16::try_from(i).map_err(|_| DomainError::OverSizeCap { field: "photos" })?;
        let mut layers = Vec::with_capacity(ph.layers.len());
        for l in ph.layers {
            let len = u32::try_from(l.len())
                .map_err(|_| DomainError::OverSizeCap { field: "layer_len" })?;
            layers.push(LayerRef {
                len,
                sha256: sha256(l),
            });
        }
        let photo_sha256 = match (ph.assembly, &ph.photo_sha256, ph.layers.first()) {
            (_, Some(d), _) => d.clone(),
            (Assembly::Single, None, Some(l0)) => sha256(l0),
            (Assembly::Single, None, None) => sha256(&[]),
            (Assembly::Split | Assembly::Separate | Assembly::Opaque(_), None, _) => {
                return Err(DomainError::Malformed {
                    step: "photo_sha256",
                }
                .into())
            }
        };
        entries.push(PhotoEntry {
            photo_id,
            photo_sha256,
            assembly: ph.assembly,
            layers,
        });
    }

    let ids: Vec<(u16, &CaptureMeta)> = entries
        .iter()
        .zip(photos)
        .map(|(e, ph)| (e.photo_id, ph.meta))
        .collect();
    let manifest_cbor = encode_manifest(&ids)?;
    if manifest_cbor.len() > usize::try_from(settings.max_manifest_bytes).unwrap_or(usize::MAX) {
        return Err(DomainError::OverSizeCap { field: "manifest" }.into());
    }
    let manifest_z = compressor
        .compress(&manifest_cbor, settings.zstd_level)
        .map_err(port("compress"))?;
    let manifest_len = u32::try_from(manifest_z.len()).map_err(|_| DomainError::OverSizeCap {
        field: "manifest_len",
    })?;

    let head = RecordHead {
        version: FORMAT_VERSION,
        record_id: p.record_id,
        device_id,
        key_id: p.key_id,
        prev_hash: p.prev_hash.clone(),
        manifest_sha256: sha256(&manifest_z),
        manifest_len,
        photos: entries,
    };
    head.validate(settings)?;
    let head_bytes = encode_head(&head);
    if head_bytes.len() > usize::try_from(settings.max_head_bytes).unwrap_or(usize::MAX) {
        return Err(DomainError::OverSizeCap { field: "head" }.into());
    }
    let sig = signer.sign(&head_bytes).map_err(port("sign"))?;
    let sig: [u8; 64] = sig
        .try_into()
        .map_err(|_| PackError::new(ErrorCode::EncodeFailed, "sig_len").record(p.record_id))?;
    let record_hash = record_hash(&head_bytes);
    Ok(BuiltRecord {
        head,
        head_bytes,
        sig,
        manifest_z,
        record_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::{record_hash, verify_chain, ChainLink, ChainStart, GENESIS_PREV};
    use crate::hash::sha256;
    use crate::headcodec::{decode_head, peek_head};
    use crate::manifest::{check_manifest_against_head, decode_manifest};
    use crate::ports::testing::{CounterRecordIdGen, FakeSigner64, StubCompressor};
    use crate::ports::TrustedVerifier;
    use crate::testutil::*;
    use photopress_domain::{PortError, RecordId};

    fn s() -> PackSettings {
        PackSettings::default()
    }

    fn sign_ok(rec: &BuiltRecord) -> Result<(), PortError> {
        verifier().verify_head(
            &rec.head.key_id,
            rec.head.device_id.as_str(),
            &RecordId::new("r").unwrap(),
            &rec.head_bytes,
            &rec.sig,
        )
    }

    #[test]
    fn head_self_authenticates_without_any_blob() {
        let (rec, _) = build(1, &genesis(), &[blob(1, 400), blob(2, 500)], &s());
        sign_ok(&rec).unwrap();
        assert_eq!(rec.record_hash, record_hash(&rec.head_bytes));
        // Stored bytes decode strictly to the same head; key is findable before verifying.
        assert_eq!(decode_head(&rec.head_bytes, &s()).unwrap(), rec.head);
        assert_eq!(peek_head(&rec.head_bytes).unwrap().key_id, KEY_ID);
        // Chain link verifies from the head alone.
        let link = ChainLink::from_head(&rec.head, &rec.head_bytes);
        assert_eq!(
            verify_chain(&[link], Some(&GENESIS_PREV)),
            Ok(ChainStart::Verified)
        );
        // Altered head byte: signature check fails.
        let mut bad = rec.clone();
        *bad.head_bytes.get_mut(40).unwrap() ^= 1;
        assert!(sign_ok(&bad).is_err());
    }

    #[test]
    fn manifest_round_trip_digest_and_cross_checks() {
        let (rec, _) = build(
            1,
            &genesis(),
            &[blob(1, 400), blob(2, 500), blob(3, 90)],
            &s(),
        );
        assert_eq!(rec.head.manifest_sha256, sha256(&rec.manifest_z));
        assert_eq!(
            usize::try_from(rec.head.manifest_len).unwrap(),
            rec.manifest_z.len()
        );
        let raw = StubCompressor.decompress(&rec.manifest_z, 1 << 20).unwrap();
        let doc = decode_manifest(&raw, 255).unwrap();
        check_manifest_against_head(&doc, &rec.head).unwrap();
        // Photo 0 has every field, photo 1 none of the optional ones.
        assert!(doc.photos[0].meta.gps.is_some() && doc.photos[0].meta.exif_make.is_some());
        assert!(doc.photos[1].meta.gps.is_none() && doc.photos[1].meta.exif_capture_time.is_none());
        assert_eq!(doc.photos[0].meta.gps_time_unix_ms, Some(1_000 - 1500));
    }

    #[test]
    fn photo_digests_are_of_the_input_bytes() {
        let blobs = [blob(1, 400), blob(2, 500)];
        let (rec, _) = build(1, &genesis(), &blobs, &s());
        for (i, b) in blobs.iter().enumerate() {
            let ph = &rec.head.photos[i];
            assert_eq!(usize::from(ph.photo_id), i);
            assert_eq!(ph.photo_sha256, sha256(b));
            assert_eq!(ph.layers.len(), 1);
            assert_eq!(ph.layers[0].sha256, sha256(b));
            assert_eq!(usize::try_from(ph.layers[0].len).unwrap(), b.len());
        }
        // One bit changed in a blob no longer matches the signed digest.
        let mut flipped = blobs[0].clone();
        *flipped.get_mut(7).unwrap() ^= 1;
        assert_ne!(sha256(&flipped), rec.head.photos[0].photo_sha256);
    }

    #[test]
    fn chain_of_records_links_and_is_deterministic() {
        let recs = chain_of(3, 2, &s());
        assert_eq!(recs[0].0.head.prev_hash, GENESIS_PREV);
        let links: Vec<ChainLink> = recs
            .iter()
            .map(|(r, _)| ChainLink::from_head(&r.head, &r.head_bytes))
            .collect();
        assert_eq!(
            verify_chain(&links, Some(&GENESIS_PREV)),
            Ok(ChainStart::Verified)
        );
        assert_eq!(recs[1].0.head.prev_hash, recs[0].0.record_hash);
        let again = chain_of(3, 2, &s());
        assert!(recs.iter().zip(&again).all(|(a, b)| a.0 == b.0));
    }

    #[test]
    fn rebuild_keeps_record_id_prev_hash_and_digests() {
        let blobs = [blob(1, 400), blob(2, 500)];
        let prev = sha256(b"previous record");
        let (a, _) = build(5, &prev, &blobs, &s());
        let (b, _) = build(5, &prev, &blobs, &s());
        assert_eq!(a.head.record_id, b.head.record_id);
        assert_eq!(a.head.prev_hash, prev);
        assert_eq!(a.head_bytes, b.head_bytes);
        assert_eq!(a.sig, b.sig);
        assert_eq!(a.head.photos, b.head.photos);
    }

    #[test]
    fn opaque_assembly_needs_evidence_digest_and_allows_layers() {
        let m = meta(1, true);
        let (l0, l1) = (blob(1, 300), blob(2, 700));
        let layers: [&[u8]; 2] = [&l0, &l1];
        let mk = |sha: Option<Sha256Digest>| {
            let ph = [BuildPhoto {
                meta: &m,
                assembly: Assembly::Opaque(3),
                photo_sha256: sha,
                layers: &layers,
            }];
            let p = BuildParams {
                record_id: [1; 16],
                key_id: KEY_ID,
                prev_hash: &GENESIS_PREV,
                settings: &s(),
            };
            build_record(&p, &ph, &StubCompressor, &FakeSigner64 { key_id: KEY_ID })
        };
        assert_eq!(mk(None).unwrap_err().code(), ErrorCode::Malformed);
        let rec = mk(Some(sha256(b"final"))).unwrap();
        assert_eq!(rec.head.photos[0].layers.len(), 2);
        assert_eq!(rec.head.photos[0].photo_sha256, sha256(b"final"));
    }

    fn try_build(
        photos: &[BuildPhoto<'_>],
        settings: &PackSettings,
        signer: &dyn Signer,
    ) -> Result<BuiltRecord, PackError> {
        let p = BuildParams {
            record_id: [1; 16],
            key_id: KEY_ID,
            prev_hash: &GENESIS_PREV,
            settings,
        };
        build_record(&p, photos, &StubCompressor, signer)
    }

    struct ShortSigner(usize);
    impl Signer for ShortSigner {
        fn sign(&self, _: &[u8]) -> Result<Vec<u8>, PortError> {
            Ok(vec![7; self.0])
        }
    }
    struct FailSigner;
    impl Signer for FailSigner {
        fn sign(&self, _: &[u8]) -> Result<Vec<u8>, PortError> {
            Err(PortError::EncodeFailed {
                step: "keystore_locked",
            })
        }
    }

    #[test]
    fn rejects_bad_input_and_bad_signers() {
        let (m, b) = (meta(1, false), blob(1, 50));
        let one: [&[u8]; 1] = [&b];
        let ok = |m| BuildPhoto {
            meta: m,
            assembly: Assembly::Single,
            photo_sha256: None,
            layers: &one,
        };
        let signer = FakeSigner64 { key_id: KEY_ID };
        assert!(try_build(&[ok(&m)], &s(), &signer).is_ok());
        let code = |r: Result<BuiltRecord, PackError>| r.unwrap_err().code();
        assert_eq!(code(try_build(&[], &s(), &signer)), ErrorCode::Malformed);
        let small = PackSettings {
            max_photos: 1,
            ..s()
        };
        assert_eq!(
            code(try_build(&[ok(&m), ok(&m)], &small, &signer)),
            ErrorCode::OverSizeCap
        );
        let mut other = meta(1, false);
        other.outlet = "elsewhere".into();
        assert_eq!(
            code(try_build(&[ok(&m), ok(&other)], &s(), &signer)),
            ErrorCode::Malformed
        );
        let empty: [&[u8]; 1] = [&[]];
        let zero = BuildPhoto {
            meta: &m,
            assembly: Assembly::Single,
            photo_sha256: None,
            layers: &empty,
        };
        assert_eq!(
            code(try_build(&[zero], &s(), &signer)),
            ErrorCode::Malformed
        );
        let none: [&[u8]; 0] = [];
        let no_layers = BuildPhoto {
            meta: &m,
            assembly: Assembly::Single,
            photo_sha256: None,
            layers: &none,
        };
        assert_eq!(
            code(try_build(&[no_layers], &s(), &signer)),
            ErrorCode::Malformed
        );
        let two: [&[u8]; 2] = [&b, &b];
        let single_two = BuildPhoto {
            meta: &m,
            assembly: Assembly::Single,
            photo_sha256: None,
            layers: &two,
        };
        assert_eq!(
            code(try_build(&[single_two], &s(), &signer)),
            ErrorCode::Malformed
        );
        let tiny_head = PackSettings {
            max_head_bytes: 30,
            ..s()
        };
        assert_eq!(
            code(try_build(&[ok(&m)], &tiny_head, &signer)),
            ErrorCode::OverSizeCap
        );
        let bad_settings = PackSettings {
            chunk_size: 1,
            ..s()
        };
        assert_eq!(
            code(try_build(&[ok(&m)], &bad_settings, &signer)),
            ErrorCode::InvalidSettings
        );
        assert_eq!(
            code(try_build(&[ok(&m)], &s(), &ShortSigner(63))),
            ErrorCode::EncodeFailed
        );
        assert_eq!(
            code(try_build(&[ok(&m)], &s(), &ShortSigner(65))),
            ErrorCode::EncodeFailed
        );
        assert_eq!(
            code(try_build(&[ok(&m)], &s(), &FailSigner)),
            ErrorCode::EncodeFailed
        );
        let tiny_manifest = PackSettings {
            max_manifest_bytes: 10,
            ..s()
        };
        assert_eq!(
            code(try_build(&[ok(&m)], &tiny_manifest, &signer)),
            ErrorCode::OverSizeCap
        );
    }

    #[test]
    fn errors_and_debug_leak_no_photo_bytes_or_gps() {
        let (rec, _) = build(1, &genesis(), &[blob(1, 400)], &s());
        let dbg = format!("{rec:?} {:?}", rec.head);
        assert!(!dbg.contains("23.81"));
        let m = meta(1, true);
        let b = blob(9, 80);
        let one: [&[u8]; 1] = [&b];
        let ph = BuildPhoto {
            meta: &m,
            assembly: Assembly::Single,
            photo_sha256: None,
            layers: &one,
        };
        let e = try_build(
            &[ph],
            &PackSettings {
                max_head_bytes: 30,
                ..s()
            },
            &FakeSigner64 { key_id: KEY_ID },
        )
        .unwrap_err();
        let txt = format!("{e} {e:?}");
        assert!(!txt.contains("23.81") && !txt.contains("90.41"));
    }

    #[test]
    fn record_id_generator_gives_distinct_ids() {
        let g = CounterRecordIdGen::default();
        assert_ne!(new_record_id(&g).unwrap(), new_record_id(&g).unwrap());
    }
}
