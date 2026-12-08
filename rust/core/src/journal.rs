//! Journal (`.iej`): durable, append-only file of outlet records on the phone (PACK_FORMAT s3).
//! Frame: `[entry_len u32 LE][entry][sha256(entry)]`, entry = `[head_len u16][head][sig 64]
//! [manifest_z][blobs]`.
//!
//! The fsync of the journal is THE safe point: `append_record` returns a [`DurableReceipt`] only
//! after `sync` (and `sync_dir` when the file was created) returned, and the host may delete
//! originals only against a receipt. A failed append poisons the writer (the file may hold a torn
//! tail); recovery never truncates and never exposes the torn tail.

use crate::chain::record_hash;
use crate::hash::sha256;
use crate::headcodec::decode_head;
use crate::pack_error::{port, PackError};
use crate::ports::PackStore;
use crate::round2::BuiltRecord;
use photopress_domain::{ErrorCode, PackSettings, PortError, RecordHead, Sha256Digest, StoreName};
use sha2::{Digest, Sha256};

/// Largest single read request (bounded memory while scanning or copying).
pub const MAX_READ: usize = 64 * 1024;
/// Bytes of the trailing frame hash.
pub const FRAME_HASH_LEN: usize = 32;
/// Bytes of the leading `entry_len`.
pub const FRAME_LEN_LEN: usize = 4;
const LEN_LEN_U64: u64 = 4;
const HASH_LEN_U64: u64 = 32;

/// Proof that a record is durable. Only `append_record` can make one; the host deletes originals
/// only against a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableReceipt {
    record_id: [u8; 16],
    record_hash: Sha256Digest,
    offset: u64,
    end: u64,
}

impl DurableReceipt {
    pub const fn record_id(&self) -> [u8; 16] {
        self.record_id
    }
    pub const fn record_hash(&self) -> &Sha256Digest {
        &self.record_hash
    }
    /// Journal offset of the frame start.
    pub const fn offset(&self) -> u64 {
        self.offset
    }
    /// Journal length after the frame.
    pub const fn end(&self) -> u64 {
        self.end
    }
}

pub struct Journal<'s> {
    store: &'s dyn PackStore,
    name: StoreName,
    settings: PackSettings,
    len: u64,
    last_hash: Sha256Digest,
    dir_synced: bool,
    poisoned: bool,
    records: u32,
    head_bytes_total: u64,
}

impl<'s> Journal<'s> {
    /// Creates an empty journal chained after `prev_hash` (the device's last durable record hash,
    /// or genesis). The directory entry becomes durable with the first append.
    pub fn create(
        store: &'s dyn PackStore,
        name: StoreName,
        settings: &PackSettings,
        prev_hash: Sha256Digest,
    ) -> Result<Self, PackError> {
        store.create_new(&name).map_err(port("create_journal"))?;
        Ok(Self {
            store,
            name,
            settings: settings.clone(),
            len: 0,
            last_hash: prev_hash,
            dir_synced: false,
            poisoned: false,
            records: 0,
            head_bytes_total: 0,
        })
    }

    /// Continues a journal whose recovery found no torn tail. The directory is flushed again by
    /// the next append.
    pub fn resume(
        store: &'s dyn PackStore,
        name: StoreName,
        settings: &PackSettings,
        recovery: &Recovery,
        start_prev: Sha256Digest,
    ) -> Result<Self, PackError> {
        if let Some(e) = recovery
            .corruption_error()
            .or_else(|| recovery.torn_error())
        {
            return Err(e);
        }
        Ok(Self {
            store,
            name,
            settings: settings.clone(),
            len: recovery.valid_len,
            last_hash: recovery.last_hash.clone().unwrap_or(start_prev),
            // Never assume the directory entry is durable: the file may have been created, or its
            // first `sync_dir` may have failed, before the restart. The next append flushes it.
            dir_synced: false,
            poisoned: false,
            records: u32::try_from(recovery.records.len()).unwrap_or(u32::MAX),
            head_bytes_total: recovery
                .records
                .iter()
                .map(|r| u64::try_from(r.head_bytes.len()).unwrap_or(u64::MAX))
                .fold(0, u64::saturating_add),
        })
    }

    pub const fn len(&self) -> u64 {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn last_hash(&self) -> &Sha256Digest {
        &self.last_hash
    }

    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    pub fn name(&self) -> &StoreName {
        &self.name
    }

    /// Appends one record and returns a receipt only after the flush returned.
    pub fn append_record(
        &mut self,
        rec: &BuiltRecord,
        blobs: &[&[u8]],
    ) -> Result<DurableReceipt, PackError> {
        let id = rec.head.record_id;
        let err = |code, step| PackError::new(code, step).record(id);
        let pe = |step: &'static str| move |e: PortError| PackError::new(e.code(), step).record(id);
        if self.poisoned {
            return Err(err(ErrorCode::EncodeFailed, "journal_poisoned"));
        }
        if rec.head.prev_hash != self.last_hash {
            return Err(err(ErrorCode::ChainBroken, "append_prev_hash"));
        }
        // The record must be self-consistent before it is made durable.
        let head_len = u16::try_from(rec.head_bytes.len())
            .map_err(|_| err(ErrorCode::OverSizeCap, "head_len"))?;
        let manifest_ok = sha256(&rec.manifest_z) == rec.head.manifest_sha256
            && u32::try_from(rec.manifest_z.len()) == Ok(rec.head.manifest_len);
        if record_hash(&rec.head_bytes) != rec.record_hash || !manifest_ok {
            return Err(err(ErrorCode::Malformed, "record_inconsistent"));
        }
        let layers: Vec<(u16, &photopress_domain::LayerRef)> = rec
            .head
            .photos
            .iter()
            .flat_map(|p| p.layers.iter().map(move |l| (p.photo_id, l)))
            .collect();
        if layers.len() != blobs.len() {
            return Err(err(ErrorCode::Malformed, "blob_count"));
        }
        for ((photo, l), b) in layers.iter().zip(blobs) {
            if u32::try_from(b.len()) != Ok(l.len) || sha256(b) != l.sha256 {
                return Err(err(ErrorCode::Malformed, "blob_digest").photo(*photo));
            }
        }
        let blob_len = rec
            .head
            .blob_len()
            .ok_or_else(|| err(ErrorCode::OverSizeCap, "blobs"))?;
        let entry_len =
            2u64 + u64::from(head_len) + 64 + u64::from(rec.head.manifest_len) + blob_len;
        let frame = entry_len + LEN_LEN_U64 + HASH_LEN_U64;
        let entry_len32 =
            u32::try_from(entry_len).map_err(|_| err(ErrorCode::OverSizeCap, "entry_len"))?;
        // Keep the journal recoverable and sealable under the same limits `recover` enforces.
        let heads_after = self.head_bytes_total + u64::from(head_len);
        if entry_len > self.settings.max_pack_bytes
            || self.len.saturating_add(frame) > self.settings.max_pack_bytes
            || self.records >= self.settings.max_records
            || heads_after > u64::from(self.settings.max_retained_head_bytes)
        {
            return Err(err(ErrorCode::OverSizeCap, "journal_full"));
        }

        // From here the file may hold part of a frame if anything fails: poison first.
        self.poisoned = true;
        let mut hasher = Sha256::new();
        let mut first = entry_len32.to_le_bytes().to_vec();
        let mut entry_head = head_len.to_le_bytes().to_vec();
        entry_head.extend(&rec.head_bytes);
        entry_head.extend(rec.sig);
        entry_head.extend(&rec.manifest_z);
        hasher.update(&entry_head);
        first.extend(entry_head);
        self.store
            .append(&self.name, &first)
            .map_err(pe("append"))?;
        for b in blobs {
            hasher.update(b);
            self.store.append(&self.name, b).map_err(pe("append"))?;
        }
        let trailer: [u8; 32] = hasher.finalize().into();
        self.store
            .append(&self.name, &trailer)
            .map_err(pe("append"))?;
        // The safe point: only after these return may a receipt exist.
        self.store.sync(&self.name).map_err(pe("sync"))?;
        if !self.dir_synced {
            self.store.sync_dir().map_err(pe("sync_dir"))?;
            self.dir_synced = true;
        }
        let offset = self.len;
        self.len += frame;
        self.records += 1;
        self.head_bytes_total = heads_after;
        self.last_hash = rec.record_hash.clone();
        self.poisoned = false;
        Ok(DurableReceipt {
            record_id: id,
            record_hash: rec.record_hash.clone(),
            offset,
            end: self.len,
        })
    }
}

/// One verified frame of a journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRecord {
    /// Offset of the frame start (`entry_len`).
    pub offset: u64,
    pub head: RecordHead,
    pub head_bytes: Vec<u8>,
    pub sig: [u8; 64],
    pub record_hash: Sha256Digest,
}

impl JournalRecord {
    /// Offset of the manifest bytes inside the journal.
    pub fn manifest_offset(&self) -> u64 {
        let head_len = u64::try_from(self.head_bytes.len()).unwrap_or(0);
        self.offset + LEN_LEN_U64 + 2 + head_len + 64
    }

    /// Offset of the first blob (right after the manifest).
    pub fn blobs_offset(&self) -> u64 {
        self.manifest_offset() + u64::from(self.head.manifest_len)
    }

    /// Frame length including `entry_len` and the hash.
    pub fn frame_len(&self) -> u64 {
        let head_len = u64::try_from(self.head_bytes.len()).unwrap_or(0);
        LEN_LEN_U64
            + 2
            + head_len
            + 64
            + u64::from(self.head.manifest_len)
            + self.head.blob_len().unwrap_or(0)
            + HASH_LEN_U64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TornTail {
    /// Offset where the first invalid frame starts.
    pub offset: u64,
    /// Bytes from there to the end of the file.
    pub len: u64,
    /// Offset of a VALID frame found after the bad one. `Some` means this is corruption in the
    /// middle of the journal, not a torn tail: valid fsynced records lie behind it.
    pub valid_after: Option<u64>,
}

/// What a scan of a journal found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    pub records: Vec<JournalRecord>,
    /// Length of the valid prefix.
    pub valid_len: u64,
    pub torn: Option<TornTail>,
    pub last_hash: Option<Sha256Digest>,
}

impl Recovery {
    /// `TornRecord` (8) at the torn offset, when there is a torn tail.
    pub fn torn_error(&self) -> Option<PackError> {
        self.torn
            .map(|t| PackError::new(ErrorCode::TornRecord, "journal_tail").at(t.offset))
    }

    /// Set when a valid frame follows the bad one: the bad region is corruption, not a torn tail,
    /// and must never be accepted as discardable (it would drop fsynced records).
    pub fn corruption_error(&self) -> Option<PackError> {
        self.torn
            .filter(|t| t.valid_after.is_some())
            .map(|t| PackError::new(ErrorCode::TornRecord, "journal_corruption").at(t.offset))
    }
}

/// Scans `name`, verifying every frame (length, hash, head structure, chain). The first frame that
/// is short, fails its hash or fails to parse ends the valid prefix; the rest is the torn tail.
/// `expect_prev` is the hash the first record must chain after (`None`: not checked).
pub fn recover(
    store: &dyn PackStore,
    name: &StoreName,
    settings: &PackSettings,
    expect_prev: Option<&Sha256Digest>,
) -> Result<Recovery, PackError> {
    let total = store.len(name).map_err(port("journal_len"))?;
    let mut records: Vec<JournalRecord> = Vec::new();
    let mut offset = 0u64;
    let mut last: Option<Sha256Digest> = None;
    let mut torn = None;
    let mut retained = 0u64;
    while offset < total {
        let Some(rec) = scan_frame(store, name, settings, offset, total)? else {
            torn = Some(TornTail {
                offset,
                len: total - offset,
                valid_after: find_valid_frame_after(store, name, settings, offset, total)?,
            });
            break;
        };
        let id = rec.head.record_id;
        let fail = |step| {
            PackError::new(ErrorCode::ChainBroken, step)
                .record(id)
                .at(offset)
        };
        match last.as_ref().or(expect_prev) {
            Some(expected) if &rec.head.prev_hash != expected => return Err(fail("journal_chain")),
            _ => {}
        }
        if records.iter().any(|r| r.head.record_id == id) {
            return Err(fail("journal_repeat"));
        }
        let over = |step| PackError::new(ErrorCode::OverSizeCap, step);
        retained = retained.saturating_add(u64::try_from(rec.head_bytes.len()).unwrap_or(u64::MAX));
        if retained > u64::from(settings.max_retained_head_bytes) {
            return Err(over("journal_heads"));
        }
        if u32::try_from(records.len()).map_or(true, |n| n >= settings.max_records) {
            return Err(over("journal_records"));
        }
        offset += rec.frame_len();
        last = Some(rec.record_hash.clone());
        records.push(rec);
    }
    Ok(Recovery {
        records,
        valid_len: offset,
        torn,
        last_hash: last,
    })
}

/// Looks for a valid frame anywhere after `from` (a frame start must show a plausible length, a
/// plausible head length and the head's CBOR map marker before the full check runs). Streams in
/// `MAX_READ` blocks; `None` means the rest of the file holds no valid frame (a true torn tail).
fn find_valid_frame_after(
    store: &dyn PackStore,
    name: &StoreName,
    settings: &PackSettings,
    from: u64,
    total: u64,
) -> Result<Option<u64>, PackError> {
    const HEAD_MAP: u8 = 0xa8;
    let max_head = usize::try_from(settings.max_head_bytes).unwrap_or(usize::MAX);
    let mut pos = from + 1;
    while pos < total {
        let block = store
            .read_at(name, pos, MAX_READ)
            .map_err(port("journal_read"))?;
        if block.len() < 7 {
            return Ok(None);
        }
        for (i, w) in block.windows(7).enumerate() {
            let (Some(len4), Some(hl2), Some(marker)) = (
                w.get(..4).and_then(|b| <[u8; 4]>::try_from(b).ok()),
                w.get(4..6).and_then(|b| <[u8; 2]>::try_from(b).ok()),
                w.get(6).copied(),
            ) else {
                continue;
            };
            let entry_len = u64::from(u32::from_le_bytes(len4));
            let head_len = usize::from(u16::from_le_bytes(hl2));
            let at = pos + u64::try_from(i).unwrap_or(0);
            let plausible = marker == HEAD_MAP
                && (1..=max_head).contains(&head_len)
                && (66..=settings.max_pack_bytes).contains(&entry_len)
                && at.saturating_add(entry_len + LEN_LEN_U64 + HASH_LEN_U64) <= total;
            if plausible && scan_frame(store, name, settings, at, total)?.is_some() {
                return Ok(Some(at));
            }
        }
        pos += u64::try_from(block.len() - 6).unwrap_or(1);
    }
    Ok(None)
}

fn read_exact(
    store: &dyn PackStore,
    name: &StoreName,
    offset: u64,
    len: usize,
) -> Result<Option<Vec<u8>>, PackError> {
    let bytes = store
        .read_at(name, offset, len)
        .map_err(port("journal_read"))?;
    Ok((bytes.len() == len).then_some(bytes))
}

/// `Ok(None)` = the frame at `offset` is torn (short, bad hash, bad structure).
fn scan_frame(
    store: &dyn PackStore,
    name: &StoreName,
    settings: &PackSettings,
    offset: u64,
    total: u64,
) -> Result<Option<JournalRecord>, PackError> {
    let overhead = LEN_LEN_U64 + HASH_LEN_U64;
    let Some(len_bytes) = read_exact(store, name, offset, FRAME_LEN_LEN)? else {
        return Ok(None);
    };
    let Ok(len_arr) = <[u8; 4]>::try_from(len_bytes.as_slice()) else {
        return Ok(None);
    };
    let entry_len = u64::from(u32::from_le_bytes(len_arr));
    let frame = entry_len.saturating_add(overhead);
    if entry_len < 2 + 64
        || entry_len > settings.max_pack_bytes
        || offset.saturating_add(frame) > total
    {
        return Ok(None);
    }
    let entry_start = offset + LEN_LEN_U64;
    let max_head = usize::try_from(settings.max_head_bytes).unwrap_or(usize::MAX);
    let first_len = usize::try_from(entry_len)
        .unwrap_or(usize::MAX)
        .min(max_head.saturating_add(2 + 64))
        .min(MAX_READ);
    let Some(first) = read_exact(store, name, entry_start, first_len)? else {
        return Ok(None);
    };
    let Some(hl) = first.get(..2).and_then(|b| <[u8; 2]>::try_from(b).ok()) else {
        return Ok(None);
    };
    let head_len = usize::from(u16::from_le_bytes(hl));
    if head_len == 0 || head_len > max_head || first.len() < 2 + head_len + 64 {
        return Ok(None);
    }
    let mut hasher = Sha256::new();
    hasher.update(&first);
    let mut pos = entry_start + u64::try_from(first.len()).unwrap_or(0);
    let entry_end = entry_start + entry_len;
    while pos < entry_end {
        let n = usize::try_from(entry_end - pos)
            .unwrap_or(MAX_READ)
            .min(MAX_READ);
        let Some(piece) = read_exact(store, name, pos, n)? else {
            return Ok(None);
        };
        hasher.update(&piece);
        pos += u64::try_from(n).unwrap_or(0);
    }
    let Some(trailer) = read_exact(store, name, entry_end, FRAME_HASH_LEN)? else {
        return Ok(None);
    };
    let digest: [u8; 32] = hasher.finalize().into();
    if trailer != digest {
        return Ok(None);
    }
    let Some(head_bytes) = first.get(2..2 + head_len) else {
        return Ok(None);
    };
    let Some(sig) = first
        .get(2 + head_len..2 + head_len + 64)
        .and_then(|b| <[u8; 64]>::try_from(b).ok())
    else {
        return Ok(None);
    };
    let Ok(head) = decode_head(head_bytes, settings) else {
        return Ok(None);
    };
    let expect = 2
        + u64::try_from(head_len).unwrap_or(0)
        + 64
        + u64::from(head.manifest_len)
        + head.blob_len().unwrap_or(u64::MAX);
    if expect != entry_len {
        return Ok(None);
    }
    Ok(Some(JournalRecord {
        offset,
        record_hash: record_hash(head_bytes),
        head,
        head_bytes: head_bytes.to_vec(),
        sig,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::testing::{MemPackStore, StoreCall};
    use crate::testutil::*;

    fn s() -> PackSettings {
        PackSettings::default()
    }

    /// Frame bytes a record occupies in the journal.
    fn frame_len(rec: &BuiltRecord, blobs: &[Vec<u8>]) -> usize {
        4 + 2
            + rec.head_bytes.len()
            + 64
            + rec.manifest_z.len()
            + blobs.iter().map(Vec::len).sum::<usize>()
            + 32
    }

    /// Three records; returns store with all three appended (synced) and the frame offsets.
    type Three = (
        MemPackStore,
        StoreName,
        Vec<(BuiltRecord, Vec<Vec<u8>>)>,
        Vec<usize>,
    );

    fn three() -> Three {
        let store = MemPackStore::default();
        let n = name("day.iej");
        let recs = chain_of(3, 2, &s());
        let mut j = Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
        let mut offs = vec![];
        for (r, b) in &recs {
            offs.push(usize::try_from(j.len()).unwrap());
            j.append_record(r, &blob_refs(b)).unwrap();
        }
        (store, n, recs, offs)
    }

    #[test]
    fn receipt_comes_after_sync_and_dir_sync_only_on_create() {
        let store = MemPackStore::default();
        let n = name("day.iej");
        let recs = chain_of(2, 2, &s());
        let mut j = Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
        let r0 = j.append_record(&recs[0].0, &blob_refs(&recs[0].1)).unwrap();
        let calls = store.calls();
        let pos = |c: &StoreCall| calls.iter().position(|x| x == c).unwrap();
        let sync = pos(&StoreCall::Sync("day.iej".into()));
        let last_append = calls
            .iter()
            .rposition(|c| matches!(c, StoreCall::Append(..)))
            .unwrap();
        assert!(
            last_append < sync,
            "every write precedes the flush: {calls:?}"
        );
        assert!(
            sync < pos(&StoreCall::SyncDir),
            "file flush, then directory flush: {calls:?}"
        );
        assert_eq!(calls.last(), Some(&StoreCall::SyncDir));
        assert_eq!(r0.offset(), 0);
        assert_eq!(
            usize::try_from(r0.end()).unwrap(),
            frame_len(&recs[0].0, &recs[0].1)
        );
        assert_eq!(r0.record_id(), [1; 16]);
        assert_eq!(r0.record_hash(), &recs[0].0.record_hash);
        // Second append: flush again, no second directory flush.
        let before = store.calls().len();
        j.append_record(&recs[1].0, &blob_refs(&recs[1].1)).unwrap();
        let after: Vec<StoreCall> = store.calls().into_iter().skip(before).collect();
        assert!(after.contains(&StoreCall::Sync("day.iej".into())));
        assert!(!after.contains(&StoreCall::SyncDir));
        assert_eq!(store.synced_len(&n), store.contents(&n).map(|c| c.len()));
    }

    #[test]
    fn no_receipt_when_flush_fails_and_nothing_survives_a_crash() {
        let store = MemPackStore::default();
        let n = name("day.iej");
        let (rec, blobs) = chain_of(1, 2, &s()).remove(0);
        let mut j = Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
        store.set_fail_sync(true);
        let e = j.append_record(&rec, &blob_refs(&blobs)).unwrap_err();
        assert_eq!(e.step, "sync");
        assert!(j.is_poisoned());
        store.crash();
        assert!(store.contents(&n).is_none(), "file never became durable");
        // A poisoned writer refuses further appends.
        store.set_fail_sync(false);
        assert!(j.append_record(&rec, &blob_refs(&blobs)).is_err());
    }

    #[test]
    fn storage_full_at_every_capacity_keeps_earlier_records() {
        let recs = chain_of(2, 2, &s());
        let first = frame_len(&recs[0].0, &recs[0].1);
        let second = frame_len(&recs[1].0, &recs[1].1);
        for room in 0..second {
            let store = MemPackStore::default();
            let n = name("day.iej");
            let mut j = Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
            j.append_record(&recs[0].0, &blob_refs(&recs[0].1)).unwrap();
            store.set_capacity(Some(first + room));
            let e = j
                .append_record(&recs[1].0, &blob_refs(&recs[1].1))
                .unwrap_err();
            assert_eq!(e.code(), ErrorCode::StorageFull, "room {room}");
            assert!(j.is_poisoned());
            store.crash();
            let rec = recover(&store, &n, &s(), None).unwrap();
            assert_eq!(rec.records.len(), 1, "room {room}");
            assert_eq!(rec.records[0].head, recs[0].0.head);
            assert!(rec.torn.is_none());
        }
    }

    #[test]
    fn append_rejects_wrong_chain_and_wrong_blobs() {
        let store = MemPackStore::default();
        let recs = chain_of(2, 2, &s());
        let mut j = Journal::create(&store, name("a.iej"), &s(), genesis()).unwrap();
        // Record 2 first: its prev_hash is record 1's hash, not genesis.
        let e = j
            .append_record(&recs[1].0, &blob_refs(&recs[1].1))
            .unwrap_err();
        assert_eq!(e.code(), ErrorCode::ChainBroken);
        assert!(!j.is_poisoned(), "rejected before any write");
        assert_eq!(j.len(), 0);
        let mut bad = recs[0].1.clone();
        *bad[0].get_mut(3).unwrap() ^= 1;
        let e = j.append_record(&recs[0].0, &blob_refs(&bad)).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Malformed);
        let e = j
            .append_record(&recs[0].0, &blob_refs(&recs[0].1[..1]))
            .unwrap_err();
        assert_eq!(e.code(), ErrorCode::Malformed);
        let small = PackSettings {
            max_pack_bytes: 100,
            ..s()
        };
        let mut j2 = Journal::create(&store, name("b.iej"), &small, genesis()).unwrap();
        let e = j2
            .append_record(&recs[0].0, &blob_refs(&recs[0].1))
            .unwrap_err();
        assert_eq!(e.code(), ErrorCode::OverSizeCap);
        assert!(store.contents(&name("a.iej")).unwrap().is_empty());
        j.append_record(&recs[0].0, &blob_refs(&recs[0].1)).unwrap();
    }

    #[test]
    fn recovery_reads_all_records_back() {
        let (store, n, recs, offs) = three();
        let r = recover(&store, &n, &s(), Some(&genesis())).unwrap();
        assert_eq!(r.records.len(), 3);
        assert!(r.torn.is_none() && r.torn_error().is_none());
        assert_eq!(
            r.valid_len,
            u64::try_from(store.contents(&n).unwrap().len()).unwrap()
        );
        assert_eq!(r.last_hash.as_ref(), Some(&recs[2].0.record_hash));
        for (i, jr) in r.records.iter().enumerate() {
            assert_eq!(usize::try_from(jr.offset).unwrap(), offs[i]);
            assert_eq!(jr.head, recs[i].0.head);
            assert_eq!(jr.head_bytes, recs[i].0.head_bytes);
            assert_eq!(jr.sig, recs[i].0.sig);
            assert_eq!(jr.record_hash, recs[i].0.record_hash);
            let manifest =
                store.read_at_for_test(&n, jr.manifest_offset(), recs[i].0.manifest_z.len());
            assert_eq!(manifest, recs[i].0.manifest_z);
            assert_eq!(
                usize::try_from(jr.frame_len()).unwrap(),
                frame_len(&recs[i].0, &recs[i].1)
            );
        }
        // Wrong expected start: fail closed.
        let e = recover(&store, &n, &s(), Some(&recs[0].0.record_hash)).unwrap_err();
        assert_eq!(e.code(), ErrorCode::ChainBroken);
    }

    #[test]
    fn cut_at_every_byte_offset_loses_only_the_cut_record() {
        let (store, n, recs, offs) = three();
        let full = store.contents(&n).unwrap();
        for cut in 0..=full.len() {
            let s2 = MemPackStore::default();
            s2.seed_for_test(&n, full.get(..cut).unwrap());
            let r = recover(&s2, &n, &s(), None).unwrap();
            let whole = offs
                .iter()
                .skip(1)
                .chain([&full.len()])
                .filter(|end| **end <= cut)
                .count();
            assert_eq!(r.records.len(), whole, "cut {cut}");
            for (jr, (src, _)) in r.records.iter().zip(&recs) {
                assert_eq!(jr.head, src.head);
            }
            let valid = if whole == 0 {
                0
            } else {
                offs.iter()
                    .skip(1)
                    .chain([&full.len()])
                    .nth(whole - 1)
                    .copied()
                    .unwrap()
            };
            assert_eq!(usize::try_from(r.valid_len).unwrap(), valid, "cut {cut}");
            if cut == valid {
                assert!(r.torn.is_none(), "clean boundary at {cut}");
            } else {
                let t = r.torn.unwrap();
                assert_eq!(usize::try_from(t.offset).unwrap(), valid, "cut {cut}");
                assert_eq!(usize::try_from(t.len).unwrap(), cut - valid);
                let e = r.torn_error().unwrap();
                assert_eq!(
                    (e.code(), e.offset),
                    (ErrorCode::TornRecord, Some(t.offset))
                );
            }
        }
    }

    #[test]
    fn a_flipped_byte_ends_the_valid_prefix_at_its_frame() {
        let (store, n, _recs, offs) = three();
        let full = store.contents(&n).unwrap();
        for i in 0..full.len() {
            let mut m = full.clone();
            *m.get_mut(i).unwrap() ^= 0x01;
            let s2 = MemPackStore::default();
            s2.seed_for_test(&n, &m);
            let frame = offs.iter().rposition(|o| *o <= i).unwrap();
            let r = recover(&s2, &n, &s(), None).unwrap();
            assert_eq!(r.records.len(), frame, "flip {i}");
            assert_eq!(
                usize::try_from(r.torn.unwrap().offset).unwrap(),
                offs[frame],
                "flip {i}"
            );
        }
    }

    #[test]
    fn crash_at_every_write_boundary_keeps_everything_that_was_flushed() {
        let recs = chain_of(2, 2, &s());
        let second = frame_len(&recs[1].0, &recs[1].1);
        let first = frame_len(&recs[0].0, &recs[0].1);
        for cut in 0..second {
            for kernel_flushed_partial in [false, true] {
                let store = MemPackStore::default();
                let n = name("day.iej");
                let mut j = Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
                let receipt = j.append_record(&recs[0].0, &blob_refs(&recs[0].1)).unwrap();
                store.cut_after(Some(cut));
                assert!(
                    j.append_record(&recs[1].0, &blob_refs(&recs[1].1)).is_err(),
                    "cut {cut}"
                );
                if kernel_flushed_partial {
                    store.sync(&n).unwrap();
                }
                store.crash();
                let r = recover(&store, &n, &s(), Some(&genesis())).unwrap();
                // Everything the receipt covered survived; the cut record never appears.
                assert_eq!(r.records.len(), 1, "cut {cut}");
                assert_eq!(r.records[0].record_hash, *receipt.record_hash());
                assert_eq!(r.valid_len, receipt.end());
                let partial = kernel_flushed_partial && cut > 0;
                assert_eq!(r.torn.is_some(), partial, "cut {cut}");
                if let Some(t) = r.torn {
                    assert_eq!(usize::try_from(t.offset).unwrap(), first);
                    assert_eq!(usize::try_from(t.len).unwrap(), cut);
                }
            }
        }
    }

    #[test]
    fn rebuild_after_torn_record_keeps_id_and_prev_hash_and_chain_continues() {
        let (store, n, recs, offs) = three();
        let full = store.contents(&n).unwrap();
        let cut = offs[2] + 50;
        let s2 = MemPackStore::default();
        s2.seed_for_test(&n, full.get(..cut).unwrap());
        let r = recover(&s2, &n, &s(), None).unwrap();
        assert_eq!(r.records.len(), 2);
        let e = Journal::resume(&s2, n.clone(), &s(), &r, genesis())
            .err()
            .unwrap();
        assert_eq!(
            e.code(),
            ErrorCode::TornRecord,
            "never append behind a torn tail"
        );
        // Host rebuilds record 3 from round-1 files: same id, same prev_hash (the last durable hash).
        let prev = r.last_hash.clone().unwrap();
        let (rebuilt, blobs) = build(3, &prev, &recs[2].1, &s());
        assert_eq!(rebuilt.head.record_id, recs[2].0.head.record_id);
        assert_eq!(rebuilt.head.prev_hash, recs[2].0.head.prev_hash);
        assert_eq!(rebuilt.head_bytes, recs[2].0.head_bytes);
        let mut fresh = Journal::create(&s2, name("next.iej"), &s(), prev).unwrap();
        fresh.append_record(&rebuilt, &blob_refs(&blobs)).unwrap();
    }

    #[test]
    fn resume_continues_a_clean_journal() {
        let (store, n, recs, _) = three();
        let r = recover(&store, &n, &s(), None).unwrap();
        let mut j = Journal::resume(&store, n.clone(), &s(), &r, genesis()).unwrap();
        assert_eq!(j.len(), r.valid_len);
        assert_eq!(j.last_hash(), &recs[2].0.record_hash);
        let (next, blobs) = build(4, &recs[2].0.record_hash, &[blob(9, 200)], &s());
        j.append_record(&next, &blob_refs(&blobs)).unwrap();
        assert_eq!(recover(&store, &n, &s(), None).unwrap().records.len(), 4);
    }

    #[test]
    fn broken_chain_inside_a_journal_fails_closed() {
        let store = MemPackStore::default();
        let n = name("x.iej");
        let recs = chain_of(2, 1, &s());
        // Write record 2 behind record 1 by chaining the writer to genesis, then rebuild the file
        // from two journals' bytes: frame 1 of chain A followed by frame 2 built after a foreign prev.
        let mut j = Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
        j.append_record(&recs[0].0, &blob_refs(&recs[0].1)).unwrap();
        let foreign = crate::hash::sha256(b"foreign");
        let (alien, ab) = build(9, &foreign, &[blob(1, 100)], &s());
        let other = MemPackStore::default();
        let mut j2 = Journal::create(&other, name("y.iej"), &s(), foreign).unwrap();
        j2.append_record(&alien, &blob_refs(&ab)).unwrap();
        let mut joined = store.contents(&n).unwrap();
        joined.extend(other.contents(&name("y.iej")).unwrap());
        let s3 = MemPackStore::default();
        s3.seed_for_test(&n, &joined);
        let e = recover(&s3, &n, &s(), None).unwrap_err();
        assert_eq!(e.code(), ErrorCode::ChainBroken);
    }

    #[test]
    fn hostile_headers_are_torn_not_panics_or_allocations() {
        let n = name("h.iej");
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0xFF; 3],
            u32::MAX.to_le_bytes().to_vec(),
            [u32::MAX.to_le_bytes().to_vec(), vec![0; 500]].concat(),
            [10u32.to_le_bytes().to_vec(), vec![0; 100]].concat(),
            [
                1000u32.to_le_bytes().to_vec(),
                40_000u16.to_le_bytes().to_vec(),
                vec![0; 1100],
            ]
            .concat(),
            vec![0; 4096],
        ];
        for c in cases {
            let store = MemPackStore::default();
            store.seed_for_test(&n, &c);
            let r = recover(&store, &n, &s(), None).unwrap();
            assert!(r.records.is_empty());
            assert_eq!(r.torn.is_some(), !c.is_empty());
        }
    }

    #[test]
    fn scan_reads_in_bounded_pieces() {
        let store = MemPackStore::default();
        let n = name("big.iej");
        let big = vec![blob(1, 300_000), blob(2, 200_000)];
        let (rec, blobs) = build(1, &genesis(), &big, &s());
        let mut j = Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
        j.append_record(&rec, &blob_refs(&blobs)).unwrap();
        let spy = Spy::new(&store);
        let r = recover(&spy, &n, &s(), None).unwrap();
        assert_eq!(r.records.len(), 1);
        assert!(
            spy.max_read.get() <= MAX_READ,
            "largest read {}",
            spy.max_read.get()
        );
    }

    #[test]
    fn journal_errors_leak_nothing() {
        let (store, n, _r, _o) = three();
        let err = recover(&store, &n, &s(), Some(&crate::hash::sha256(b"x"))).unwrap_err();
        let txt = format!("{err} {err:?}");
        assert!(!txt.contains("23.81") && !txt.contains("outlet-9"));
    }

    #[test]
    fn resume_flushes_the_directory_again_after_a_failed_dir_sync() {
        let store = MemPackStore::default();
        let n = name("day.iej");
        let recs = chain_of(2, 2, &s());
        {
            let spy = Spy::new(&store);
            spy.fail_sync_dir.set(true);
            let mut j = Journal::create(&spy, n.clone(), &s(), genesis()).unwrap();
            let e = j
                .append_record(&recs[0].0, &blob_refs(&recs[0].1))
                .unwrap_err();
            assert_eq!(e.step, "sync_dir");
            assert!(j.is_poisoned());
        }
        // Restart without power loss: the file and its first frame are readable.
        let r = recover(&store, &n, &s(), Some(&genesis())).unwrap();
        assert_eq!(r.records.len(), 1);
        let mut j = Journal::resume(&store, n.clone(), &s(), &r, genesis()).unwrap();
        j.append_record(&recs[1].0, &blob_refs(&recs[1].1)).unwrap();
        assert!(
            store
                .calls()
                .iter()
                .filter(|c| **c == StoreCall::SyncDir)
                .count()
                >= 1
        );
        // The receipt just issued must survive a power cut: the directory entry is durable.
        store.crash();
        let r = recover(&store, &n, &s(), Some(&genesis())).unwrap();
        assert_eq!(r.records.len(), 2);
    }

    #[test]
    fn resume_of_a_file_created_but_never_appended_is_durable_after_first_append() {
        let store = MemPackStore::default();
        let n = name("day.iej");
        Journal::create(&store, n.clone(), &s(), genesis()).unwrap();
        // Crash between create and the first append: the file existed only in memory here, so
        // model the survivor with a durable empty file, then resume and append.
        store.seed_for_test(&n, &[]);
        store.seed_dir_not_durable_for_test(&n);
        let r = recover(&store, &n, &s(), None).unwrap();
        let mut j = Journal::resume(&store, n.clone(), &s(), &r, genesis()).unwrap();
        let recs = chain_of(1, 1, &s());
        j.append_record(&recs[0].0, &blob_refs(&recs[0].1)).unwrap();
        store.crash();
        assert_eq!(recover(&store, &n, &s(), None).unwrap().records.len(), 1);
    }

    #[test]
    fn corruption_in_the_middle_is_not_a_torn_tail() {
        let (store, n, _recs, offs) = three();
        let mut full = store.contents(&n).unwrap();
        full[offs[1] + 10] ^= 1;
        let s2 = MemPackStore::default();
        s2.seed_for_test(&n, &full);
        let r = recover(&s2, &n, &s(), None).unwrap();
        assert_eq!(r.records.len(), 1);
        let t = r.torn.unwrap();
        assert_eq!(usize::try_from(t.offset).unwrap(), offs[1]);
        assert_eq!(
            t.valid_after.map(|o| usize::try_from(o).unwrap()),
            Some(offs[2])
        );
        let e = r.corruption_error().unwrap();
        assert_eq!(
            (e.code(), e.step, e.offset),
            (ErrorCode::TornRecord, "journal_corruption", Some(t.offset))
        );
        // A genuinely cut tail has no valid frame behind it.
        let cut = MemPackStore::default();
        cut.seed_for_test(&n, &store.contents(&n).unwrap()[..offs[2] + 30]);
        let r = recover(&cut, &n, &s(), None).unwrap();
        assert!(r.torn.unwrap().valid_after.is_none());
        assert!(r.corruption_error().is_none());
    }

    #[test]
    fn retained_memory_is_bounded_by_settings() {
        let (store, n, recs, _) = three();
        let heads: usize = recs.iter().map(|(r, _)| r.head_bytes.len()).sum();
        let tight = PackSettings {
            max_retained_head_bytes: u32::try_from(heads - 1).unwrap(),
            ..s()
        };
        let e = recover(&store, &n, &tight, None).unwrap_err();
        assert_eq!(
            (e.code(), e.step),
            (ErrorCode::OverSizeCap, "journal_heads")
        );
        let exact = PackSettings {
            max_retained_head_bytes: u32::try_from(heads).unwrap(),
            ..s()
        };
        assert_eq!(recover(&store, &n, &exact, None).unwrap().records.len(), 3);
        let few = PackSettings {
            max_records: 2,
            ..s()
        };
        assert_eq!(
            recover(&store, &n, &few, None).unwrap_err().code(),
            ErrorCode::OverSizeCap
        );
        // The writer refuses before the journal becomes unrecoverable under the same limits.
        let two = recs[0].0.head_bytes.len() + recs[1].0.head_bytes.len();
        let small = PackSettings {
            max_retained_head_bytes: u32::try_from(two).unwrap(),
            ..s()
        };
        let st2 = MemPackStore::default();
        let mut j = Journal::create(&st2, name("w.iej"), &small, genesis()).unwrap();
        j.append_record(&recs[0].0, &blob_refs(&recs[0].1)).unwrap();
        j.append_record(&recs[1].0, &blob_refs(&recs[1].1)).unwrap();
        let len = j.len();
        let e = j
            .append_record(&recs[2].0, &blob_refs(&recs[2].1))
            .unwrap_err();
        assert_eq!((e.code(), e.step), (ErrorCode::OverSizeCap, "journal_full"));
        assert!(!j.is_poisoned());
        assert_eq!(j.len(), len);
        // A resumed writer carries the same accounting.
        let r = recover(&st2, &name("w.iej"), &small, None).unwrap();
        let mut j = Journal::resume(&st2, name("w.iej"), &small, &r, genesis()).unwrap();
        assert!(j.append_record(&recs[2].0, &blob_refs(&recs[2].1)).is_err());
    }
}
