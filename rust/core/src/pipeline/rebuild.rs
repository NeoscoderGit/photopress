//! `rebuild_full`: the full evidence file from a photo's layers (`add-layered-base-layers` D5).
//! Reader side, shared by the phone, the server addon and the CLI; nothing is re-encoded. The
//! result is returned only if its SHA-256 equals the recorded `photo_sha256`, so a failed rebuild
//! can never store a wrong image.

use crate::error::CoreError;
use crate::hash::sha256;
use photopress_domain::{Assembly, DomainError, Sha256Digest};

fn malformed(step: &'static str) -> CoreError {
    CoreError::Domain {
        source: DomainError::Malformed { step },
        step: "rebuild",
    }
}

fn unsupported() -> CoreError {
    CoreError::Domain {
        source: DomainError::UnsupportedVersion { field: "assembly" },
        step: "rebuild",
    }
}

/// Rebuilds the evidence file from `layers` (index 0 = base) per `assembly` and checks it against
/// `expected_sha256`.
///
/// - `Single`: exactly one layer, which is the file.
/// - `Separate`: exactly two layers; layer 1 is the file (layer 0 is only a thumbnail).
/// - `Split` (reserved, no writer yet) and opaque values: `UnsupportedVersion`.
///
/// Errors: a missing or surplus layer is `Malformed`; digest mismatch is `CorruptImage`.
pub fn rebuild_full(
    layers: &[&[u8]],
    assembly: Assembly,
    expected_sha256: &Sha256Digest,
) -> Result<Vec<u8>, CoreError> {
    let full: &[u8] = match (assembly, layers) {
        (Assembly::Single, [only]) => only,
        (Assembly::Separate, [_thumb, full]) => full,
        (Assembly::Single | Assembly::Separate, _) => return Err(malformed("layers")),
        (Assembly::Split | Assembly::Opaque(_), _) => return Err(unsupported()),
    };
    if sha256(full) != *expected_sha256 {
        return Err(CoreError::Domain {
            source: DomainError::CorruptImage {
                step: "rebuild_digest",
            },
            step: "rebuild",
        });
    }
    Ok(full.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use photopress_domain::ErrorCode;

    fn full() -> Vec<u8> {
        (0..=255u8).cycle().take(3000).collect()
    }

    fn thumb() -> Vec<u8> {
        vec![0xBA; 400]
    }

    #[test]
    fn separate_rebuild_is_exact_and_hashes_to_photo_sha256() {
        let (t, f) = (thumb(), full());
        let digest = sha256(&f);
        let out = rebuild_full(&[&t, &f], Assembly::Separate, &digest).unwrap();
        assert_eq!(out, f);
        assert_eq!(sha256(&out), digest);
    }

    #[test]
    fn single_rebuild_is_the_one_layer() {
        let f = full();
        let out = rebuild_full(&[&f], Assembly::Single, &sha256(&f)).unwrap();
        assert_eq!(out, f);
    }

    #[test]
    fn missing_refinement_is_an_error_and_yields_no_image() {
        let (t, f) = (thumb(), full());
        let digest = sha256(&f);
        let e = rebuild_full(&[&t], Assembly::Separate, &digest).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Malformed);
        let e = rebuild_full(&[], Assembly::Separate, &digest).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Malformed);
        let e = rebuild_full(&[], Assembly::Single, &digest).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Malformed);
    }

    #[test]
    fn surplus_layer_is_malformed() {
        let (t, f) = (thumb(), full());
        let digest = sha256(&f);
        let e = rebuild_full(&[&t, &f, &f], Assembly::Separate, &digest).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Malformed);
        let e = rebuild_full(&[&t, &f], Assembly::Single, &digest).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Malformed);
    }

    #[test]
    fn every_single_bit_flip_of_the_full_layer_is_corrupt_image() {
        let (t, f) = (thumb(), full());
        let digest = sha256(&f);
        for byte in [0usize, 1, 1500, f.len() - 1] {
            for bit in 0..8u8 {
                let mut bad = f.clone();
                if let Some(b) = bad.get_mut(byte) {
                    *b ^= 1 << bit;
                }
                let e = rebuild_full(&[&t, &bad], Assembly::Separate, &digest).unwrap_err();
                assert_eq!(e.code(), ErrorCode::CorruptImage, "byte {byte} bit {bit}");
            }
        }
    }

    #[test]
    fn a_flipped_thumbnail_bit_does_not_affect_the_evidence_rebuild() {
        // Layer 0 is not part of photo_sha256 under Separate; its own digest is checked by the
        // pack reader, not here.
        let (mut t, f) = (thumb(), full());
        if let Some(b) = t.first_mut() {
            *b ^= 1;
        }
        let out = rebuild_full(&[&t, &f], Assembly::Separate, &sha256(&f)).unwrap();
        assert_eq!(out, f);
    }

    #[test]
    fn wrong_expected_digest_is_corrupt_image() {
        let (t, f) = (thumb(), full());
        let e = rebuild_full(&[&t, &f], Assembly::Separate, &sha256(b"other")).unwrap_err();
        assert_eq!(e.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn split_and_unknown_assemblies_are_unsupported_not_guessed() {
        let (t, f) = (thumb(), full());
        let digest = sha256(&f);
        for a in [Assembly::Split, Assembly::Opaque(99)] {
            let e = rebuild_full(&[&t, &f], a, &digest).unwrap_err();
            assert_eq!(e.code(), ErrorCode::UnsupportedVersion);
        }
    }

    #[test]
    fn errors_leak_no_bytes() {
        let (t, mut f) = (thumb(), full());
        let digest = sha256(&f);
        f.push(1);
        let e = rebuild_full(&[&t, &f], Assembly::Separate, &digest).unwrap_err();
        let text = format!("{e} {e:?}");
        assert!(!text.contains("186"), "{text}");
    }
}
