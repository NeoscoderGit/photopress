//! Stored confirmation bytes (add-node-server D1, D4): the server's signed list of the
//! `record_id`s it holds as stored for one device. Pure bytes: signing and verifying live in
//! `photopress-core`.
//!
//! Signed message: `"IE-CONFIRM-v1" || u16 BE len(device_id) || device_id || u32 BE count || ids` (ids sorted ascending,
//! unique, 16 bytes each). The device id is NOT in the file: the verifier supplies it, so a
//! confirmation made for device A fails for device B.
//!
//! File form (all integers big-endian): `"IECF" || version u8 (1) || server_key_id [8] ||
//! count u32 || ids || signature [64]`. Decoding checks the exact length against `count` before
//! allocating, so a declared count never drives an allocation.

use crate::error::DomainError;

/// Domain separation prefix of the signed message.
pub const CONFIRM_DOMAIN: &[u8] = b"IE-CONFIRM-v1";
/// Magic of the confirmation file.
pub const CONFIRM_MAGIC: [u8; 4] = *b"IECF";
/// Version byte of the confirmation file.
pub const CONFIRM_VERSION: u8 = 1;
/// Raw ECDSA `r||s` length.
pub const CONFIRM_SIG_LEN: usize = 64;
/// Most ids one confirmation may list (1 MiB of ids).
pub const MAX_CONFIRM_IDS: usize = 65_536;

const ID_LEN: usize = 16;
const HEADER_LEN: usize = 4 + 1 + 8 + 4;

fn count_be(ids: &[[u8; ID_LEN]]) -> Result<[u8; 4], DomainError> {
    if ids.len() > MAX_CONFIRM_IDS {
        return Err(DomainError::OverSizeCap {
            field: "confirm_ids",
        });
    }
    let n = u32::try_from(ids.len()).map_err(|_| DomainError::TooLarge {
        field: "confirm_ids",
    })?;
    Ok(n.to_be_bytes())
}

/// True when `ids` is strictly ascending (sorted and unique).
fn is_canonical(ids: &[[u8; ID_LEN]]) -> bool {
    ids.windows(2).all(|w| w.first() < w.get(1))
}

/// The exact bytes that are signed. `ids` must be strictly ascending.
pub fn confirm_message(device_id: &str, ids: &[[u8; ID_LEN]]) -> Result<Vec<u8>, DomainError> {
    let count = count_be(ids)?;
    if !is_canonical(ids) {
        return Err(DomainError::Malformed {
            step: "confirm_ids_order",
        });
    }
    let dev_len =
        u16::try_from(device_id.len()).map_err(|_| DomainError::TooLarge { field: "device_id" })?;
    let mut m =
        Vec::with_capacity(CONFIRM_DOMAIN.len() + 2 + device_id.len() + 4 + ids.len() * ID_LEN);
    m.extend_from_slice(CONFIRM_DOMAIN);
    m.extend_from_slice(&dev_len.to_be_bytes());
    m.extend_from_slice(device_id.as_bytes());
    m.extend_from_slice(&count);
    for id in ids {
        m.extend_from_slice(id);
    }
    Ok(m)
}

/// A decoded confirmation: not yet verified, so it proves nothing until `verify_confirmation`.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredConfirmation {
    server_key_id: [u8; 8],
    ids: Vec<[u8; ID_LEN]>,
    signature: [u8; CONFIRM_SIG_LEN],
}

impl std::fmt::Debug for StoredConfirmation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredConfirmation")
            .field("ids", &self.ids.len())
            .finish_non_exhaustive()
    }
}

impl StoredConfirmation {
    /// `ids` must be strictly ascending and within `MAX_CONFIRM_IDS`.
    pub fn new(
        server_key_id: [u8; 8],
        ids: Vec<[u8; ID_LEN]>,
        signature: [u8; CONFIRM_SIG_LEN],
    ) -> Result<Self, DomainError> {
        count_be(&ids)?;
        if !is_canonical(&ids) {
            return Err(DomainError::Malformed {
                step: "confirm_ids_order",
            });
        }
        Ok(Self {
            server_key_id,
            ids,
            signature,
        })
    }

    pub fn server_key_id(&self) -> &[u8; 8] {
        &self.server_key_id
    }

    pub fn ids(&self) -> &[[u8; ID_LEN]] {
        &self.ids
    }

    pub fn signature(&self) -> &[u8; CONFIRM_SIG_LEN] {
        &self.signature
    }

    /// The message this confirmation's signature must cover for `device_id`.
    pub fn message(&self, device_id: &str) -> Result<Vec<u8>, DomainError> {
        confirm_message(device_id, &self.ids)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, DomainError> {
        let count = count_be(&self.ids)?;
        let mut out = Vec::with_capacity(HEADER_LEN + self.ids.len() * ID_LEN + CONFIRM_SIG_LEN);
        out.extend_from_slice(&CONFIRM_MAGIC);
        out.push(CONFIRM_VERSION);
        out.extend_from_slice(&self.server_key_id);
        out.extend_from_slice(&count);
        for id in &self.ids {
            out.extend_from_slice(id);
        }
        out.extend_from_slice(&self.signature);
        Ok(out)
    }

    /// Strict decode: exact length, known magic and version, ids strictly ascending.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DomainError> {
        let bad = |step| DomainError::Malformed { step };
        let (magic, rest) = bytes
            .split_first_chunk::<4>()
            .ok_or(bad("confirm_header"))?;
        if *magic != CONFIRM_MAGIC {
            return Err(bad("confirm_magic"));
        }
        let (version, rest) = rest.split_first().ok_or(bad("confirm_header"))?;
        if *version != CONFIRM_VERSION {
            return Err(DomainError::UnsupportedVersion {
                field: "confirm_version",
            });
        }
        let (key_id, rest) = rest.split_first_chunk::<8>().ok_or(bad("confirm_header"))?;
        let (count, rest) = rest.split_first_chunk::<4>().ok_or(bad("confirm_header"))?;
        let count =
            usize::try_from(u32::from_be_bytes(*count)).map_err(|_| bad("confirm_count"))?;
        if count > MAX_CONFIRM_IDS {
            return Err(DomainError::OverSizeCap {
                field: "confirm_ids",
            });
        }
        let ids_len = count * ID_LEN;
        if rest.len() != ids_len + CONFIRM_SIG_LEN {
            return Err(bad("confirm_length"));
        }
        let (id_bytes, sig) = rest.split_at(ids_len);
        let ids: Vec<[u8; ID_LEN]> = id_bytes.as_chunks::<ID_LEN>().0.to_vec();
        let signature: [u8; CONFIRM_SIG_LEN] = sig.try_into().map_err(|_| bad("confirm_sig"))?;
        Self::new(*key_id, ids, signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(b: u8) -> [u8; 16] {
        [b; 16]
    }

    #[test]
    fn message_is_domain_device_count_then_ids() {
        let m = confirm_message("dev", &[id(1), id(2)]).unwrap();
        let mut want = b"IE-CONFIRM-v1\0\x03dev".to_vec();
        want.extend_from_slice(&[0, 0, 0, 2]);
        want.extend_from_slice(&id(1));
        want.extend_from_slice(&id(2));
        assert_eq!(m, want);
        assert_eq!(
            confirm_message("", &[]).unwrap(),
            b"IE-CONFIRM-v1\0\0\0\0\0\0".to_vec()
        );
    }

    #[test]
    fn message_refuses_unsorted_duplicate_and_oversized_lists() {
        assert!(confirm_message("d", &[id(2), id(1)]).is_err());
        assert!(confirm_message("d", &[id(1), id(1)]).is_err());
        let many = vec![id(0); MAX_CONFIRM_IDS + 1];
        assert!(matches!(
            confirm_message("d", &many),
            Err(DomainError::OverSizeCap { .. })
        ));
    }

    #[test]
    fn device_id_and_id_list_change_the_message() {
        let a = confirm_message("A", &[id(1)]).unwrap();
        assert_ne!(a, confirm_message("B", &[id(1)]).unwrap());
        assert_ne!(a, confirm_message("A", &[id(1), id(2)]).unwrap());
        assert_ne!(a, confirm_message("A", &[]).unwrap());
    }

    #[test]
    fn device_id_split_cannot_shift_into_the_ids() {
        // Without a length prefix these two would differ only by where the device id ends.
        let a = confirm_message("ab", &[id(b'c')]).unwrap();
        let b = confirm_message("a", &[id(b'c')]).unwrap();
        assert_ne!(a, b);
        let long = "d".repeat(usize::from(u16::MAX) + 1);
        assert!(confirm_message(&long, &[]).is_err());
        let max = "d".repeat(usize::from(u16::MAX));
        assert!(confirm_message(&max, &[]).is_ok());
    }

    #[test]
    fn file_round_trips_and_is_strict() {
        let c = StoredConfirmation::new([7; 8], vec![id(1), id(9)], [5; 64]).unwrap();
        let bytes = c.to_bytes().unwrap();
        assert_eq!(bytes.len(), 17 + 32 + 64);
        assert_eq!(&bytes[..5], b"IECF\x01");
        assert_eq!(StoredConfirmation::from_bytes(&bytes).unwrap(), c);
        // Every truncation and every extra byte is refused.
        for n in 0..bytes.len() {
            assert!(StoredConfirmation::from_bytes(&bytes[..n]).is_err(), "{n}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(StoredConfirmation::from_bytes(&longer).is_err());
        let mut magic = bytes.clone();
        magic[0] ^= 1;
        assert!(StoredConfirmation::from_bytes(&magic).is_err());
        let mut ver = bytes.clone();
        ver[4] = 2;
        assert!(matches!(
            StoredConfirmation::from_bytes(&ver),
            Err(DomainError::UnsupportedVersion { .. })
        ));
        // Unsorted ids inside a well-sized file.
        let mut unsorted = bytes.clone();
        unsorted[17..33].copy_from_slice(&id(9));
        unsorted[33..49].copy_from_slice(&id(1));
        assert!(StoredConfirmation::from_bytes(&unsorted).is_err());
    }

    #[test]
    fn a_huge_declared_count_is_refused_without_allocating() {
        let mut b = b"IECF\x01".to_vec();
        b.extend_from_slice(&[0; 8]);
        b.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(
            StoredConfirmation::from_bytes(&b),
            Err(DomainError::OverSizeCap { .. })
        ));
    }

    #[test]
    fn debug_shows_no_ids_or_signature() {
        let c = StoredConfirmation::new([7; 8], vec![id(1)], [5; 64]).unwrap();
        let t = format!("{c:?}");
        assert!(!t.contains("0101") && !t.contains("signature"));
    }
}
