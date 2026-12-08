//! Software ECDSA P-256 signer and verifier (feature `p256`, pure Rust).
//!
//! Signature = ECDSA over SHA-256 of the message, fixed 64-byte `r||s` (big-endian 32+32), with
//! deterministic RFC 6979 nonces so vectors are reproducible. The verifier accepts high-S
//! (PACK_FORMAT 1) but rejects anything that is not exactly 64 bytes or has a zero r or s.
//! Private key bytes are never printed (`Debug` is redacted) and the signing key zeroizes on drop
//! (`ecdsa::SigningKey` implements `ZeroizeOnDrop`).
//!
//! `key_id` = first 8 bytes of SHA-256 of the SPKI DER of the public key. Trust is a lookup by
//! `key_id` in [`TrustedKeys`]; an unknown key is `BadSignature`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use photopress_core::hash::sha256;
use photopress_core::ports::{ConfirmVerifier, SignatureVerifier, Signer};
use photopress_domain::{ErrorCode, PortError, RecordId};

/// DER prefix of a P-256 `SubjectPublicKeyInfo` (id-ecPublicKey, prime256v1, BIT STRING of 66
/// bytes with 0 unused bits); followed by the 65-byte uncompressed SEC1 point.
const SPKI_P256_PREFIX: [u8; 27] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
];

/// Length of a raw `r||s` signature.
pub const SIGNATURE_LEN: usize = 64;

/// 8-byte key identifier.
pub type KeyId = [u8; 8];

fn sign_err(step: &'static str) -> PortError {
    PortError::EncodeFailed { step }
}

fn bad_sig(record_id: &RecordId) -> PortError {
    PortError::BadSignature {
        record_id: record_id.as_str().to_owned(),
    }
}

/// SPKI DER of a verifying key (91 bytes).
fn spki_der(key: &VerifyingKey) -> Vec<u8> {
    let point = key.to_encoded_point(false);
    // The prefix already ends in the 0x04 tag of the uncompressed point.
    let mut out = SPKI_P256_PREFIX.to_vec();
    out.extend_from_slice(point.as_bytes().get(1..).unwrap_or(&[]));
    out
}

/// `key_id` of a verifying key.
fn key_id_of(key: &VerifyingKey) -> KeyId {
    let digest = sha256(&spki_der(key));
    let mut id = [0u8; 8];
    id.copy_from_slice(digest.as_bytes().get(..8).unwrap_or(&[0u8; 8]));
    id
}

/// Converts a DER ECDSA signature (what Android Keystore and Secure Enclave return) to the
/// 64-byte `r||s` form.
pub fn der_to_raw(der: &[u8]) -> Result<[u8; SIGNATURE_LEN], PortError> {
    let sig = Signature::from_der(der).map_err(|_| sign_err("sig_der"))?;
    Ok(sig.to_bytes().into())
}

/// Signs with a software P-256 key.
pub struct P256Signer {
    key: SigningKey,
}

impl fmt::Debug for P256Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("P256Signer")
            .field("key_id", &self.key_id())
            .finish_non_exhaustive()
    }
}

impl P256Signer {
    /// From a 32-byte big-endian secret scalar; fails when it is zero or not below the group order.
    pub fn from_secret_bytes(secret: &[u8; 32]) -> Result<Self, PortError> {
        let key = SigningKey::from_slice(secret).map_err(|_| sign_err("key_secret"))?;
        Ok(Self { key })
    }

    pub fn key_id(&self) -> KeyId {
        key_id_of(self.key.verifying_key())
    }

    /// The public key as an uncompressed SEC1 point (65 bytes), for enrolment.
    pub fn public_key_sec1(&self) -> Vec<u8> {
        self.key
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec()
    }
}

impl Signer for P256Signer {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, PortError> {
        let sig: Signature = self.key.try_sign(msg).map_err(|_| sign_err("sign"))?;
        Ok(sig.to_bytes().to_vec())
    }
}

/// Verifies against one public key.
#[derive(Clone, PartialEq, Eq)]
pub struct P256Verifier {
    key: VerifyingKey,
}

impl fmt::Debug for P256Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("P256Verifier")
            .field("key_id", &self.key_id())
            .finish()
    }
}

impl P256Verifier {
    /// From an SEC1 encoded point (compressed or uncompressed); fails when not on the curve.
    pub fn from_sec1(bytes: &[u8]) -> Result<Self, PortError> {
        let key = VerifyingKey::from_sec1_bytes(bytes).map_err(|_| sign_err("key_public"))?;
        Ok(Self { key })
    }

    pub fn key_id(&self) -> KeyId {
        key_id_of(&self.key)
    }
}

impl SignatureVerifier for P256Verifier {
    fn verify(&self, record_id: &RecordId, msg: &[u8], sig: &[u8]) -> Result<(), PortError> {
        if sig.len() != SIGNATURE_LEN {
            return Err(bad_sig(record_id));
        }
        let sig = Signature::from_slice(sig).map_err(|_| bad_sig(record_id))?;
        self.key.verify(msg, &sig).map_err(|_| bad_sig(record_id))
    }
}

/// Trusted keys keyed by `key_id`, each enrolled for specific devices. The `SignatureVerifier`
/// port has no `key_id` argument, so the caller resolves the head's `key_id` here, then verifies.
/// A key verifies only heads whose `device_id` it is enrolled for: a trusted device cannot sign
/// records that claim another device's identity or chain.
///
/// `key_id` is 8 bytes (64 bits) by format. Enrolling a DIFFERENT key under an existing `key_id`
/// is refused (a collision is never a silent overwrite); widening `key_id` needs a format bump.
#[derive(Debug, Default, Clone)]
pub struct TrustedKeys {
    keys: BTreeMap<KeyId, (P256Verifier, BTreeSet<String>)>,
}

impl TrustedKeys {
    pub fn new() -> Self {
        Self::default()
    }

    /// Trusts `verifier` for `device_id`; returns its `key_id`. Enrolling the same key again (for
    /// the same or another device) adds the device; a different key with the same `key_id` fails.
    pub fn insert(&mut self, verifier: P256Verifier, device_id: &str) -> Result<KeyId, PortError> {
        let id = verifier.key_id();
        self.bind(id, verifier, device_id)
    }

    fn bind(
        &mut self,
        id: KeyId,
        verifier: P256Verifier,
        device_id: &str,
    ) -> Result<KeyId, PortError> {
        match self.keys.get_mut(&id) {
            Some((existing, _)) if *existing != verifier => Err(sign_err("key_id_collision")),
            Some((_, devices)) => {
                devices.insert(device_id.to_owned());
                Ok(id)
            }
            None => {
                self.keys
                    .insert(id, (verifier, BTreeSet::from([device_id.to_owned()])));
                Ok(id)
            }
        }
    }

    /// The verifier for `key_id` enrolled for `device_id`; unknown key or unbound device is
    /// `BadSignature` (the record is not yielded).
    pub fn lookup(
        &self,
        key_id: &KeyId,
        device_id: &str,
        record_id: &RecordId,
    ) -> Result<&P256Verifier, PortError> {
        match self.keys.get(key_id) {
            Some((v, devices)) if devices.contains(device_id) => Ok(v),
            _ => Err(bad_sig(record_id)),
        }
    }

    /// Lookup then verify in one call.
    pub fn verify(
        &self,
        key_id: &KeyId,
        device_id: &str,
        record_id: &RecordId,
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), PortError> {
        self.lookup(key_id, device_id, record_id)?
            .verify(record_id, msg, sig)
    }
}

impl photopress_core::ports::TrustedVerifier for TrustedKeys {
    /// Looks the key up by `key_id` and `device_id` FIRST, then verifies.
    fn verify_head(
        &self,
        key_id: &[u8; 8],
        device_id: &str,
        record_id: &RecordId,
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), PortError> {
        self.verify(key_id, device_id, record_id, msg, sig)
    }
}

/// The server keys pinned on the phone for stored confirmations: 1 or 2 (current, next), so a
/// later rotation needs no format change (add-node-server D2). Lookup by `key_id` comes first;
/// an unpinned key, a wrong-size signature or a failed check is `BadSignature`.
#[derive(Debug, Clone)]
pub struct PinnedServerKeys {
    keys: Vec<P256Verifier>,
}

impl PinnedServerKeys {
    /// Most keys that may be pinned.
    pub const MAX: usize = 2;

    /// Fails for an empty list, more than [`Self::MAX`] keys, or two keys with the same `key_id`.
    pub fn new(keys: Vec<P256Verifier>) -> Result<Self, PortError> {
        if keys.is_empty() || keys.len() > Self::MAX {
            return Err(sign_err("pinned_key_count"));
        }
        if keys.len() == 2
            && keys.first().map(P256Verifier::key_id) == keys.get(1).map(P256Verifier::key_id)
        {
            return Err(sign_err("pinned_key_duplicate"));
        }
        Ok(Self { keys })
    }
}

impl ConfirmVerifier for PinnedServerKeys {
    fn verify_confirmation(
        &self,
        key_id: &[u8; 8],
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), PortError> {
        let bad = || PortError::BadSignature {
            record_id: "confirmation".to_owned(),
        };
        let key = self
            .keys
            .iter()
            .find(|k| k.key_id() == *key_id)
            .ok_or_else(bad)?;
        if sig.len() != SIGNATURE_LEN {
            return Err(bad());
        }
        let sig = Signature::from_slice(sig).map_err(|_| bad())?;
        key.key.verify(msg, &sig).map_err(|_| bad())
    }
}

/// `ErrorCode` of a failed verify, for callers that only need the class.
pub fn is_bad_signature(e: &PortError) -> bool {
    e.code() == ErrorCode::BadSignature
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2).unwrap_or("zz"), 16).unwrap())
            .collect()
    }

    /// TEST ONLY key: scalar derived from a counter, never a real key.
    fn test_key(n: u8) -> P256Signer {
        let mut s = [0u8; 32];
        for (i, b) in s.iter_mut().enumerate() {
            *b = n
                .wrapping_mul(31)
                .wrapping_add(u8::try_from(i).unwrap_or(0))
                | 1;
        }
        s[0] = 0x11; // keep well below the group order
        P256Signer::from_secret_bytes(&s).unwrap()
    }

    fn rid() -> RecordId {
        RecordId::new("rec-1").unwrap()
    }

    /// RFC 6979 A.2.5 (P-256, SHA-256, message "sample"): pins deterministic nonces. Public test
    /// vector from the RFC, not a real key.
    #[test]
    fn rfc6979_known_answer() {
        let x: [u8; 32] = unhex("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721")
            .try_into()
            .unwrap();
        let signer = P256Signer::from_secret_bytes(&x).unwrap();
        let sig = signer.sign(b"sample").unwrap();
        assert_eq!(
            hex(&sig),
            "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716\
             f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8"
        );
        // The RFC signature has high S; it must verify (high-S accepted).
        let v = P256Verifier::from_sec1(&signer.public_key_sec1()).unwrap();
        v.verify(&rid(), b"sample", &sig).unwrap();
    }

    #[test]
    fn deterministic_and_64_bytes() {
        let k = test_key(1);
        let a = k.sign(b"head bytes").unwrap();
        let b = k.sign(b"head bytes").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), SIGNATURE_LEN);
        assert_ne!(a, k.sign(b"head byteS").unwrap());
    }

    #[test]
    fn valid_altered_and_wrong_key() {
        let k = test_key(1);
        let v = P256Verifier::from_sec1(&k.public_key_sec1()).unwrap();
        let sig = k.sign(b"head").unwrap();
        v.verify(&rid(), b"head", &sig).unwrap();
        for bad_msg in [&b"heaD"[..], b"", b"head\0"] {
            let e = v.verify(&rid(), bad_msg, &sig).unwrap_err();
            assert_eq!(e.code(), ErrorCode::BadSignature);
        }
        let other = P256Verifier::from_sec1(&test_key(2).public_key_sec1()).unwrap();
        assert_eq!(
            other.verify(&rid(), b"head", &sig).unwrap_err().code(),
            ErrorCode::BadSignature
        );
        // Every single-bit flip of the signature fails.
        for i in 0..SIGNATURE_LEN * 8 {
            let mut s = sig.clone();
            if let Some(b) = s.get_mut(i / 8) {
                *b ^= 1 << (i % 8);
            }
            assert!(v.verify(&rid(), b"head", &s).is_err(), "bit {i}");
        }
    }

    #[test]
    fn bad_lengths_and_zero_components_rejected() {
        let k = test_key(1);
        let v = P256Verifier::from_sec1(&k.public_key_sec1()).unwrap();
        let sig = k.sign(b"m").unwrap();
        assert!(v.verify(&rid(), b"m", &[]).is_err());
        assert!(v
            .verify(&rid(), b"m", sig.get(..63).unwrap_or(&[]))
            .is_err());
        let mut long = sig.clone();
        long.push(0);
        assert!(v.verify(&rid(), b"m", &long).is_err());
        assert!(v.verify(&rid(), b"m", &[0u8; 64]).is_err());
        assert!(v.verify(&rid(), b"m", &[0xFFu8; 64]).is_err());
    }

    #[test]
    fn der_conversion_matches_raw() {
        let k = test_key(3);
        let raw = k.sign(b"keystore").unwrap();
        let sig = Signature::from_slice(&raw).unwrap();
        let der = sig.to_der();
        assert_eq!(der_to_raw(der.as_bytes()).unwrap().to_vec(), raw);
        assert!(der_to_raw(&[]).is_err());
        assert!(der_to_raw(&[0x30, 0x00]).is_err());
        assert!(der_to_raw(der.as_bytes().get(..10).unwrap_or(&[])).is_err());
    }

    #[test]
    fn key_id_is_sha256_of_spki_prefix() {
        let k = test_key(1);
        let spki = spki_der(k.key.verifying_key());
        assert_eq!(spki.len(), 91);
        assert_eq!(spki.get(..26), SPKI_P256_PREFIX.get(..26));
        let digest = sha256(&spki);
        assert_eq!(k.key_id().as_slice(), digest.as_bytes().get(..8).unwrap());
        let v = P256Verifier::from_sec1(&k.public_key_sec1()).unwrap();
        assert_eq!(v.key_id(), k.key_id());
        assert_ne!(test_key(2).key_id(), k.key_id());
    }

    #[test]
    fn key_is_bound_to_its_devices_and_collisions_are_refused() {
        let (k1, k2) = (test_key(1), test_key(2));
        let v1 = P256Verifier::from_sec1(&k1.public_key_sec1()).unwrap();
        let v2 = P256Verifier::from_sec1(&k2.public_key_sec1()).unwrap();
        let mut trusted = TrustedKeys::new();
        trusted.insert(v1.clone(), "device-A").unwrap();
        let sig = k1.sign(b"head").unwrap();
        trusted
            .verify(&k1.key_id(), "device-A", &rid(), b"head", &sig)
            .unwrap();
        // Same key, valid signature, but the head claims device B: rejected.
        let e = trusted
            .verify(&k1.key_id(), "device-B", &rid(), b"head", &sig)
            .unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        // Enrolling the same key for B (idempotent for A) makes B valid.
        trusted.insert(v1.clone(), "device-B").unwrap();
        trusted.insert(v1, "device-A").unwrap();
        trusted
            .verify(&k1.key_id(), "device-B", &rid(), b"head", &sig)
            .unwrap();
        // A different key claiming an existing key_id never overwrites it.
        assert!(trusted.bind(k1.key_id(), v2, "device-A").is_err());
        trusted
            .verify(&k1.key_id(), "device-A", &rid(), b"head", &sig)
            .unwrap();
    }

    #[test]
    fn trusted_key_lookup() {
        let (k1, k2, k3) = (test_key(1), test_key(2), test_key(3));
        let mut trusted = TrustedKeys::new();
        trusted
            .insert(
                P256Verifier::from_sec1(&k1.public_key_sec1()).unwrap(),
                "dev",
            )
            .unwrap();
        trusted
            .insert(
                P256Verifier::from_sec1(&k2.public_key_sec1()).unwrap(),
                "dev",
            )
            .unwrap();
        let s1 = k1.sign(b"head").unwrap();
        trusted
            .verify(&k1.key_id(), "dev", &rid(), b"head", &s1)
            .unwrap();
        // Signature from k1 does not verify under k2's id.
        assert!(trusted
            .verify(&k2.key_id(), "dev", &rid(), b"head", &s1)
            .is_err());
        // Unknown key id: BadSignature, even for a perfectly valid signature.
        let s3 = k3.sign(b"head").unwrap();
        let e = trusted
            .verify(&k3.key_id(), "dev", &rid(), b"head", &s3)
            .unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        assert!(is_bad_signature(&e));
    }

    #[test]
    fn invalid_keys_rejected() {
        assert!(P256Signer::from_secret_bytes(&[0u8; 32]).is_err());
        assert!(P256Signer::from_secret_bytes(&[0xFFu8; 32]).is_err());
        assert!(P256Verifier::from_sec1(&[]).is_err());
        assert!(P256Verifier::from_sec1(&[4u8; 65]).is_err());
    }

    #[test]
    fn debug_and_errors_leak_no_key_material() {
        let k = test_key(1);
        let secret_hex = {
            let mut s = [0u8; 32];
            for (i, b) in s.iter_mut().enumerate() {
                *b = 1u8
                    .wrapping_mul(31)
                    .wrapping_add(u8::try_from(i).unwrap_or(0))
                    | 1;
            }
            s[0] = 0x11;
            hex(&s)
        };
        let dbg = format!("{k:?}");
        assert!(!dbg.contains(&secret_hex));
        assert!(!dbg.contains(&secret_hex.get(2..).unwrap_or("").to_owned()));
        assert!(dbg.contains("P256Signer"));
        let v = P256Verifier::from_sec1(&k.public_key_sec1()).unwrap();
        let e = v.verify(&rid(), b"m", &[1u8; 64]).unwrap_err();
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains(&secret_hex));
        assert!(shown.contains("rec-1"));
        assert!(!format!("{:?}", TrustedKeys::new()).contains(&secret_hex));
    }

    fn pin(keys: &[&P256Signer]) -> PinnedServerKeys {
        PinnedServerKeys::new(
            keys.iter()
                .map(|k| P256Verifier::from_sec1(&k.public_key_sec1()).unwrap())
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn confirmation_signed_with_a_real_key_verifies_only_for_its_device_and_list() {
        use photopress_core::confirm::{sign_confirmation, verify_confirmation};
        let (srv, other) = (test_key(1), test_key(2));
        let ids = [[1u8; 16], [2; 16], [3; 16]];
        let bytes = sign_confirmation(&srv, srv.key_id(), "dev-a", &ids)
            .unwrap()
            .to_bytes()
            .unwrap();
        let pinned = pin(&[&srv]);
        let ok = verify_confirmation(&pinned, "dev-a", &bytes).unwrap();
        assert_eq!(ok.len(), 3);
        // Other device, other pinned key, altered byte: all BadSignature (or a format error).
        let e = verify_confirmation(&pinned, "dev-b", &bytes).unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        let e = verify_confirmation(&pin(&[&other]), "dev-a", &bytes).unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        let mut bad = bytes.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(verify_confirmation(&pinned, "dev-a", &bad).is_err());
        // A pin list of two accepts either; the signed key id must match a pinned key.
        assert!(verify_confirmation(&pin(&[&other, &srv]), "dev-a", &bytes).is_ok());
    }

    #[test]
    fn pinned_server_keys_are_one_or_two_and_distinct() {
        let (a, b, c) = (test_key(1), test_key(2), test_key(3));
        let v = |k: &P256Signer| P256Verifier::from_sec1(&k.public_key_sec1()).unwrap();
        assert!(PinnedServerKeys::new(vec![]).is_err());
        assert!(PinnedServerKeys::new(vec![v(&a), v(&b), v(&c)]).is_err());
        assert!(PinnedServerKeys::new(vec![v(&a), v(&a)]).is_err());
        assert!(PinnedServerKeys::new(vec![v(&a), v(&b)]).is_ok());
        // A wrong-size signature is refused even under a pinned key id.
        let p = pin(&[&a]);
        let e = p
            .verify_confirmation(&a.key_id(), b"m", &[0u8; 63])
            .unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
    }
}
