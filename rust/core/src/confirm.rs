//! Confirmation before deletion (add-node-server D1-D4): a sealed pack is deletable only when the
//! server's SIGNED confirmation, verified against a pinned server key and the device id, lists
//! EVERY record in it as stored (DATA_INTEGRITY: "the phone deletes only those"). The host gets
//! a [`Deletable`] token only from a successful check and can remove the pack only through it.
//!
//! Chain of custody: bytes -> [`verify_confirmation`] -> [`ConfirmedIds`] (constructible nowhere
//! else) -> `SealedPack::confirm` -> [`Deletable`].

use crate::pack_error::{port, PackError};
use crate::ports::{ConfirmVerifier, PackStore, Signer};
use photopress_domain::confirmation::{confirm_message, CONFIRM_SIG_LEN};
use photopress_domain::{ErrorCode, StoreName, StoredConfirmation};

/// Record ids whose server confirmation verified for one device. The only constructor is
/// [`verify_confirmation`] (private fields): a caller cannot make one from a plain list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedIds {
    device_id: String,
    /// Strictly ascending (checked by `StoredConfirmation`), so lookup is a binary search.
    ids: Vec<[u8; 16]>,
}

impl ConfirmedIds {
    /// The device the confirmation was verified for.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn contains(&self, id: &[u8; 16]) -> bool {
        self.ids.binary_search(id).is_ok()
    }

    /// Test-only shortcut inside this crate; never compiled into a release build.
    #[cfg(test)]
    pub(crate) fn for_test(device_id: &str, ids: &[[u8; 16]]) -> Self {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        Self {
            device_id: device_id.to_owned(),
            ids,
        }
    }
}

/// Builds and signs a confirmation of `ids` for `device_id` (server side). `ids` are sorted and
/// deduplicated here, so the signed message is canonical whatever the caller's order.
/// `server_key_id` names the signing key (first 8 bytes of SHA-256 of its SPKI).
pub fn sign_confirmation(
    signer: &dyn Signer,
    server_key_id: [u8; 8],
    device_id: &str,
    ids: &[[u8; 16]],
) -> Result<StoredConfirmation, PackError> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let msg = confirm_message(device_id, &ids)?;
    let sig = signer.sign(&msg).map_err(port("confirm_sign"))?;
    let sig: [u8; CONFIRM_SIG_LEN] = sig
        .try_into()
        .map_err(|_| PackError::new(ErrorCode::EncodeFailed, "confirm_sig_len"))?;
    Ok(StoredConfirmation::new(server_key_id, ids, sig)?)
}

/// Decodes `bytes` and verifies the server signature over `device_id` and the listed ids with
/// the pinned keys. Any failure (format, unpinned key, wrong device, altered list, bad
/// signature) is an error and yields no [`ConfirmedIds`].
pub fn verify_confirmation(
    verifier: &dyn ConfirmVerifier,
    device_id: &str,
    bytes: &[u8],
) -> Result<ConfirmedIds, PackError> {
    let c = StoredConfirmation::from_bytes(bytes)?;
    let msg = c.message(device_id)?;
    verifier
        .verify_confirmation(c.server_key_id(), &msg, c.signature())
        .map_err(port("confirm_verify"))?;
    Ok(ConfirmedIds {
        device_id: device_id.to_owned(),
        ids: c.ids().to_vec(),
    })
}

/// True only when the pack holds at least one record and every one of them is in `confirmed`.
/// An empty pack is never deletable (nothing was confirmed).
pub fn deletable(pack_record_ids: &[[u8; 16]], confirmed: &ConfirmedIds) -> bool {
    !pack_record_ids.is_empty() && pack_record_ids.iter().all(|id| confirmed.contains(id))
}

/// Proof that the server confirmed every record of `pack`; the only way to remove it.
#[derive(Debug, PartialEq, Eq)]
pub struct Deletable(StoreName);

impl Deletable {
    pub fn name(&self) -> &StoreName {
        &self.0
    }

    /// Removes the pack and syncs the directory.
    pub fn discard(self, store: &dyn PackStore) -> Result<(), PackError> {
        store.remove(&self.0).map_err(port("remove_pack"))?;
        store.sync_dir().map_err(port("remove_pack_dir"))
    }
}

/// A [`Deletable`] for `pack` when `deletable` holds, else `None`. Crate-private: the ids must
/// come from reading the pack itself (`SealedPack::confirm`), never from a caller.
pub(crate) fn confirm(
    pack: &StoreName,
    pack_record_ids: &[[u8; 16]],
    confirmed: &ConfirmedIds,
) -> Option<Deletable> {
    deletable(pack_record_ids, confirmed).then(|| Deletable(pack.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::testing::{FakeConfirmVerifier, FakeSigner64, MemPackStore};
    use crate::testutil::name;

    const DEV: &str = "TEST-DEVICE-1";
    const KEY: [u8; 8] = [9; 8];

    fn ids3() -> [[u8; 16]; 3] {
        [[1; 16], [2; 16], [3; 16]]
    }

    fn pinned() -> FakeConfirmVerifier {
        FakeConfirmVerifier { pinned: vec![KEY] }
    }

    fn signed(device: &str, ids: &[[u8; 16]]) -> Vec<u8> {
        sign_confirmation(&FakeSigner64 { key_id: KEY }, KEY, device, ids)
            .unwrap()
            .to_bytes()
            .unwrap()
    }

    fn confirmed(ids: &[[u8; 16]]) -> ConfirmedIds {
        verify_confirmation(&pinned(), DEV, &signed(DEV, ids)).unwrap()
    }

    #[test]
    fn signing_sorts_and_dedupes_so_the_message_is_canonical() {
        let a = signed(DEV, &[[3; 16], [1; 16], [2; 16], [1; 16]]);
        assert_eq!(a, signed(DEV, &ids3()));
        let c = confirmed(&[[3; 16], [1; 16]]);
        assert_eq!(c.len(), 2);
        assert!(c.contains(&[1; 16]) && c.contains(&[3; 16]) && !c.contains(&[2; 16]));
        assert_eq!(c.device_id(), DEV);
    }

    #[test]
    fn a_valid_confirmation_verifies_and_an_empty_one_confirms_nothing() {
        assert_eq!(confirmed(&ids3()).len(), 3);
        let none = confirmed(&[]);
        assert!(none.is_empty());
        assert!(!deletable(&ids3(), &none));
    }

    #[test]
    fn wrong_device_other_key_and_bad_signature_all_fail() {
        let bytes = signed(DEV, &ids3());
        let e = verify_confirmation(&pinned(), "TEST-DEVICE-2", &bytes).unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        // Signed by a key that is not pinned (key id differs, signature self-consistent).
        let other = sign_confirmation(&FakeSigner64 { key_id: [8; 8] }, [8; 8], DEV, &ids3())
            .unwrap()
            .to_bytes()
            .unwrap();
        let e = verify_confirmation(&pinned(), DEV, &other).unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        // Names a pinned key but the signature came from another key.
        let mut forged = other.clone();
        forged[5..13].copy_from_slice(&KEY);
        assert!(verify_confirmation(&pinned(), DEV, &forged).is_err());
        // Every single-bit flip of the file is refused (format error or bad signature).
        for at in 0..bytes.len() {
            let mut b = bytes.clone();
            b[at] ^= 0x01;
            assert!(
                verify_confirmation(&pinned(), DEV, &b).is_err(),
                "byte {at}"
            );
        }
    }

    #[test]
    fn an_added_or_removed_id_fails_verification() {
        let bytes = signed(DEV, &ids3());
        let full = StoredConfirmation::from_bytes(&bytes).unwrap();
        let rebuild = |ids: Vec<[u8; 16]>| {
            StoredConfirmation::new(*full.server_key_id(), ids, *full.signature())
                .unwrap()
                .to_bytes()
                .unwrap()
        };
        let mut more = full.ids().to_vec();
        more.push([4; 16]);
        let e = verify_confirmation(&pinned(), DEV, &rebuild(more)).unwrap_err();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        let fewer = full.ids()[..2].to_vec();
        assert!(verify_confirmation(&pinned(), DEV, &rebuild(fewer)).is_err());
    }

    #[test]
    fn a_pinned_list_of_two_accepts_either_key() {
        let both = FakeConfirmVerifier {
            pinned: vec![[1; 8], KEY],
        };
        assert!(verify_confirmation(&both, DEV, &signed(DEV, &ids3())).is_ok());
    }

    #[test]
    fn partial_confirm_is_false_full_confirm_is_true() {
        let ids = ids3();
        assert!(!deletable(&ids, &confirmed(&ids[..2])));
        assert!(deletable(&ids, &confirmed(&ids)));
    }

    #[test]
    fn only_the_full_set_passes_for_every_subset() {
        let ids = ids3();
        for mask in 0u8..8 {
            let listed: Vec<[u8; 16]> = (0..3usize)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| ids[i])
                .collect();
            assert_eq!(
                deletable(&ids, &confirmed(&listed)),
                mask == 7,
                "mask {mask}"
            );
        }
    }

    #[test]
    fn extras_never_help_and_a_pack_with_no_records_is_never_deletable() {
        let ids = [[1u8; 16], [2; 16]];
        assert!(deletable(&ids, &confirmed(&[[2; 16], [9; 16], [1; 16]])));
        assert!(!deletable(&ids, &confirmed(&[[1; 16], [9; 16]])));
        assert!(!deletable(&[], &confirmed(&[])));
        assert!(!deletable(&[], &confirmed(&[[1; 16]])));
    }

    #[test]
    fn the_token_exists_only_after_full_confirmation_and_removes_the_pack() {
        let store = MemPackStore::default();
        let p = name("d.iepk");
        store.create_new(&p).unwrap();
        store.append(&p, b"pack").unwrap();
        let ids = [[1u8; 16], [2; 16]];
        assert_eq!(confirm(&p, &ids, &confirmed(&[[1; 16]])), None);
        assert!(
            store.list().unwrap().contains(&p),
            "untouched without a token"
        );
        let token = confirm(&p, &ids, &confirmed(&[[2; 16], [1; 16]])).unwrap();
        assert_eq!(token.name(), &p);
        token.discard(&store).unwrap();
        assert!(!store.list().unwrap().contains(&p));
    }
}
