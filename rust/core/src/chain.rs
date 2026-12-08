//! Record hash and chain rules (PACK_FORMAT s2.1, s5 step 5; design D3). Pure functions.
//! `record_hash = SHA-256(head_bytes)` over the bytes exactly as stored, never re-encoded.
//! Each record carries the previous record's hash of the same device; the first carries 32 zeros.
//! Errors name the record index and id only (never keys, digests or GPS).

use crate::hash::sha256;
use photopress_domain::pack::hex_id;
use photopress_domain::{ErrorCode, PortError, RecordHead, Sha256Digest};
use std::fmt;

/// `prev_hash` of the first record of a device (32 x 0x00).
pub const GENESIS_PREV: Sha256Digest = Sha256Digest::from_array([0u8; 32]);

/// `SHA-256(head_bytes)` of the stored head bytes.
pub fn record_hash(head_bytes: &[u8]) -> Sha256Digest {
    sha256(head_bytes)
}

/// What the chain check knows about one record.
#[derive(Clone, PartialEq, Eq)]
pub struct ChainLink {
    pub record_id: [u8; 16],
    pub prev_hash: Sha256Digest,
    pub record_hash: Sha256Digest,
}

impl ChainLink {
    /// Builds the link from the parsed head and the exact stored head bytes.
    pub fn from_head(head: &RecordHead, head_bytes: &[u8]) -> Self {
        Self {
            record_id: head.record_id,
            prev_hash: head.prev_hash.clone(),
            record_hash: record_hash(head_bytes),
        }
    }
}

impl fmt::Debug for ChainLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChainLink")
            .field("record_id", &hex_id(&self.record_id))
            .finish()
    }
}

/// Whether the first record's `prev_hash` was checked against a caller-supplied digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainStart {
    /// `expect_prev` was given and matched.
    Verified,
    /// `expect_prev` was `None`: the start of the chain is unverified (D3).
    Unverified,
}

/// Why a link was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainReason {
    /// First record's `prev_hash` differs from `expect_prev`.
    StartMismatch,
    /// `prev_hash` is not the previous record's hash (gap, reorder or foreign record).
    LinkMismatch,
    /// The same `record_id` appears twice in the pack.
    RepeatedRecord,
}

/// A chain failure at record `index` (0-based, pack order).
#[derive(Clone, PartialEq, Eq)]
pub struct ChainError {
    pub index: usize,
    pub record_id: [u8; 16],
    pub reason: ChainReason,
}

impl ChainError {
    pub const fn code(&self) -> ErrorCode {
        ErrorCode::ChainBroken
    }

    pub fn to_port_error(&self) -> PortError {
        PortError::ChainBroken {
            record_id: hex_id(&self.record_id),
        }
    }
}

impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "chain broken at record {} ({}): {:?}",
            self.index,
            hex_id(&self.record_id),
            self.reason
        )
    }
}

impl fmt::Debug for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChainError")
            .field("index", &self.index)
            .field("record_id", &hex_id(&self.record_id))
            .field("reason", &self.reason)
            .finish()
    }
}

impl std::error::Error for ChainError {}

/// Verifies `links` in pack order. The first `prev_hash` must equal `expect_prev` when given
/// (else the start is reported unverified); every later `prev_hash` must equal the previous
/// record's hash; a `record_id` may appear once. An empty pack is a valid, unverified chain.
pub fn verify_chain(
    links: &[ChainLink],
    expect_prev: Option<&Sha256Digest>,
) -> Result<ChainStart, ChainError> {
    let mut start = ChainStart::Unverified;
    let mut prev: Option<&ChainLink> = None;
    for (index, link) in links.iter().enumerate() {
        let fail = |reason| ChainError {
            index,
            record_id: link.record_id,
            reason,
        };
        match prev {
            None => {
                if let Some(expected) = expect_prev {
                    if &link.prev_hash != expected {
                        return Err(fail(ChainReason::StartMismatch));
                    }
                    start = ChainStart::Verified;
                }
            }
            Some(p) => {
                if link.prev_hash != p.record_hash {
                    return Err(fail(ChainReason::LinkMismatch));
                }
            }
        }
        if links
            .iter()
            .take(index)
            .any(|earlier| earlier.record_id == link.record_id)
        {
            return Err(fail(ChainReason::RepeatedRecord));
        }
        prev = Some(link);
    }
    Ok(start)
}

/// Link check for streaming readers: `prev_hash` of the next record against the last good hash
/// (`None` = first record: compares to `expect_prev` when given). Same rules as [`verify_chain`].
pub fn check_next(
    index: usize,
    link: &ChainLink,
    last: Option<&Sha256Digest>,
    expect_prev: Option<&Sha256Digest>,
) -> Result<ChainStart, ChainError> {
    let fail = |reason| ChainError {
        index,
        record_id: link.record_id,
        reason,
    };
    match (last, expect_prev) {
        (Some(l), _) if &link.prev_hash != l => Err(fail(ChainReason::LinkMismatch)),
        (Some(_), _) => Ok(ChainStart::Unverified),
        (None, Some(e)) if &link.prev_hash != e => Err(fail(ChainReason::StartMismatch)),
        (None, Some(_)) => Ok(ChainStart::Verified),
        (None, None) => Ok(ChainStart::Unverified),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(d: &Sha256Digest) -> String {
        d.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Builds a valid chain of `n` links starting from `first_prev`.
    fn chain(n: u8, first_prev: &Sha256Digest) -> Vec<ChainLink> {
        let mut out: Vec<ChainLink> = Vec::new();
        let mut prev = first_prev.clone();
        for i in 0..n {
            let rh = record_hash(&[i, 0xEE]);
            out.push(ChainLink {
                record_id: [i + 1; 16],
                prev_hash: prev,
                record_hash: rh.clone(),
            });
            prev = rh;
        }
        out
    }

    fn fail(r: Result<ChainStart, ChainError>) -> Option<(usize, ChainReason)> {
        r.err().map(|e| (e.index, e.reason))
    }

    #[test]
    fn genesis_is_32_zero_bytes() {
        assert_eq!(GENESIS_PREV.as_bytes(), &[0u8; 32]);
    }

    #[test]
    fn record_hash_is_sha256_of_head_bytes() {
        assert_eq!(
            hex(&record_hash(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(record_hash(b"abc"), record_hash(b"abd"));
    }

    #[test]
    fn genesis_chain_verifies() {
        let c = chain(3, &GENESIS_PREV);
        assert_eq!(verify_chain(&c, None), Ok(ChainStart::Unverified));
        assert_eq!(
            verify_chain(&c, Some(&GENESIS_PREV)),
            Ok(ChainStart::Verified)
        );
    }

    #[test]
    fn empty_and_single_chains() {
        assert_eq!(verify_chain(&[], None), Ok(ChainStart::Unverified));
        assert_eq!(
            verify_chain(&chain(1, &GENESIS_PREV), None),
            Ok(ChainStart::Unverified)
        );
    }

    #[test]
    fn chain_start_with_expected_prev() {
        let other = record_hash(b"other");
        let c = chain(2, &other);
        assert_eq!(verify_chain(&c, Some(&other)), Ok(ChainStart::Verified));
        assert_eq!(
            fail(verify_chain(&c, Some(&GENESIS_PREV))),
            Some((0, ChainReason::StartMismatch))
        );
        assert_eq!(verify_chain(&c, None), Ok(ChainStart::Unverified));
    }

    #[test]
    fn gap_is_chain_broken_at_the_record_after_the_gap() {
        let mut c = chain(3, &GENESIS_PREV);
        c.remove(1);
        assert_eq!(
            fail(verify_chain(&c, None)),
            Some((1, ChainReason::LinkMismatch))
        );
    }

    #[test]
    fn reorder_is_chain_broken() {
        let mut c = chain(3, &GENESIS_PREV);
        c.swap(1, 2);
        assert_eq!(
            fail(verify_chain(&c, None)),
            Some((1, ChainReason::LinkMismatch))
        );
    }

    #[test]
    fn repeat_is_chain_broken() {
        let mut c = chain(2, &GENESIS_PREV);
        let dup = c.first().cloned().unwrap();
        c.push(dup);
        assert_eq!(
            fail(verify_chain(&c, None)),
            Some((2, ChainReason::LinkMismatch))
        );
        // A repeated id whose prev_hash happens to line up is still rejected.
        let mut c = chain(2, &GENESIS_PREV);
        let last_hash = c.last().map(|l| l.record_hash.clone()).unwrap();
        c.push(ChainLink {
            record_id: [1; 16],
            prev_hash: last_hash,
            record_hash: record_hash(b"x"),
        });
        assert_eq!(
            fail(verify_chain(&c, None)),
            Some((2, ChainReason::RepeatedRecord))
        );
    }

    #[test]
    fn first_record_removed_is_caught_with_expect_prev() {
        let mut c = chain(3, &GENESIS_PREV);
        c.remove(0);
        assert_eq!(
            fail(verify_chain(&c, Some(&GENESIS_PREV))),
            Some((0, ChainReason::StartMismatch))
        );
    }

    #[test]
    fn streaming_check_matches_batch_rules() {
        let c = chain(3, &GENESIS_PREV);
        let mut last: Option<Sha256Digest> = None;
        for (i, l) in c.iter().enumerate() {
            let r = check_next(i, l, last.as_ref(), Some(&GENESIS_PREV)).unwrap();
            assert_eq!(
                r,
                if i == 0 {
                    ChainStart::Verified
                } else {
                    ChainStart::Unverified
                }
            );
            last = Some(l.record_hash.clone());
        }
        let bad = c.get(2).unwrap();
        let first = c.first().map(|l| l.record_hash.clone());
        assert_eq!(
            fail(check_next(1, bad, first.as_ref(), None)),
            Some((1, ChainReason::LinkMismatch))
        );
        assert_eq!(
            fail(check_next(0, bad, None, Some(&GENESIS_PREV))),
            Some((0, ChainReason::StartMismatch))
        );
        assert_eq!(check_next(0, bad, None, None), Ok(ChainStart::Unverified));
    }

    #[test]
    fn errors_map_to_chain_broken_and_leak_no_digests() {
        let mut c = chain(2, &GENESIS_PREV);
        c.swap(0, 1);
        let e = verify_chain(&c, None).unwrap_err();
        assert_eq!(e.code(), ErrorCode::ChainBroken);
        assert_eq!(e.to_port_error().code(), ErrorCode::ChainBroken);
        let text = format!("{e} {e:?}");
        assert!(text.contains("record 0") || text.contains("index"));
        assert!(!text.contains(&hex(&c[0].record_hash)));
        assert!(!format!("{:?}", c[0]).contains(&hex(&c[0].prev_hash)));
    }

    #[test]
    fn from_head_hashes_the_stored_bytes() {
        use photopress_domain::{Assembly, DeviceId, LayerRef, PhotoEntry};
        let d = |b| Sha256Digest::from_array([b; 32]);
        let head = RecordHead {
            version: 1,
            record_id: [9; 16],
            device_id: DeviceId::new("d").unwrap(),
            key_id: [0; 8],
            prev_hash: d(4),
            manifest_sha256: d(5),
            manifest_len: 1,
            photos: vec![PhotoEntry {
                photo_id: 0,
                photo_sha256: d(6),
                assembly: Assembly::Single,
                layers: vec![LayerRef {
                    len: 1,
                    sha256: d(6),
                }],
            }],
        };
        let l = ChainLink::from_head(&head, b"stored-head-bytes");
        assert_eq!(l.record_id, [9; 16]);
        assert_eq!(l.prev_hash, d(4));
        assert_eq!(l.record_hash, record_hash(b"stored-head-bytes"));
    }
}
