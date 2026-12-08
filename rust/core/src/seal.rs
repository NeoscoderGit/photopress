//! Sealing: rewrites a journal into a send-ordered sealed pack (PACK_FORMAT s4, design D1/D4).
//! Two passes over the journal (index first): pass 1 computes the chunk digests, pass 2 writes
//! `preamble | chunk index | summary | base | refinement` to a temp file and fsyncs it. Before the
//! rename it RE-READS the written temp file and re-hashes the index and every body chunk against
//! the preamble; only then it renames and syncs the directory. The journal becomes removable
//! only after that, through a [`RemovableJournal`] token. (The check reads through the store, so
//! on a real disk it can still be served from the page cache: it proves the bytes handed to the
//! store, not the platters; the server's confirmation remains the delete gate.) Streaming:
//! nothing larger than `MAX_READ` is held.

use crate::hash::sha256;
use crate::journal::{recover, JournalRecord, MAX_READ};
use crate::layout::{decode_preamble, encode_preamble};
use crate::pack_error::{port, PackError};
use crate::ports::{Compressor, PackStore, TrustedVerifier};
use crate::reader::{PackReader, ReadEvent, MAX_FEED};
use photopress_domain::{
    ErrorCode, PackPreamble, PackSettings, Sha256Digest, StoreName, FORMAT_VERSION, PREAMBLE_LEN,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

const MS_PER_DAY: i64 = 86_400_000;

/// True when the journal's local date (opened at `opened_unix_ms`) differs from `now`'s local
/// date, using `utc_offset_minutes`. A clock that moved backwards across midnight also seals.
pub fn needs_seal(opened_unix_ms: i64, now_unix_ms: i64, utc_offset_minutes: i16) -> bool {
    let shift = i64::from(utc_offset_minutes) * 60_000;
    let day = |ms: i64| ms.saturating_add(shift).div_euclid(MS_PER_DAY);
    day(opened_unix_ms) != day(now_unix_ms)
}

pub struct SealParams<'a> {
    pub journal: &'a StoreName,
    pub pack: &'a StoreName,
    pub pack_id: [u8; 16],
    pub settings: &'a PackSettings,
    /// Acknowledges a torn tail found at exactly this journal offset (the host or CLI decided to
    /// discard it); without it a torn tail makes `seal` fail with `TornRecord`.
    pub accept_torn_at: Option<u64>,
}

/// Proof that the pack holding the journal's records is durable; only then may it be removed.
#[derive(Debug, PartialEq, Eq)]
pub struct RemovableJournal(StoreName);

impl RemovableJournal {
    pub fn name(&self) -> &StoreName {
        &self.0
    }

    /// Removes the journal and syncs the directory.
    pub fn discard(self, store: &dyn PackStore) -> Result<(), PackError> {
        store.remove(&self.0).map_err(port("remove_journal"))?;
        store.sync_dir().map_err(port("remove_journal_dir"))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SealedPack {
    pack: StoreName,
    record_count: usize,
    last_record_hash: Sha256Digest,
    body_len: u64,
    journal: RemovableJournal,
}

impl SealedPack {
    pub fn pack(&self) -> &StoreName {
        &self.pack
    }

    /// How many records the journal held when it was sealed (for display only).
    pub fn record_count(&self) -> usize {
        self.record_count
    }

    pub fn last_record_hash(&self) -> &Sha256Digest {
        &self.last_record_hash
    }

    pub fn body_len(&self) -> u64 {
        self.body_len
    }

    pub fn journal(&self) -> &RemovableJournal {
        &self.journal
    }

    /// Takes the journal token out, to discard it.
    pub fn into_journal(self) -> RemovableJournal {
        self.journal
    }

    /// The token to delete this pack, only when the server's VERIFIED confirmation (`ConfirmedIds`,
    /// only obtainable from `verify_confirmation`) lists every record as stored.
    /// The record ids are never supplied by the caller: the pack file is read back now through
    /// the verifying [`PackReader`] (signatures, chain, every chunk) and only records it reports
    /// complete count. A pack that no longer reads completely, whose record count or last record
    /// hash differ from what was sealed, is an error and yields no token. A pack with a head of a
    /// device other than the confirmation's is simply not confirmed: `Ok(None)`.
    pub fn confirm(
        &self,
        store: &dyn PackStore,
        settings: &PackSettings,
        verifier: &dyn TrustedVerifier,
        compressor: &dyn Compressor,
        confirmed: &crate::confirm::ConfirmedIds,
    ) -> Result<Option<crate::confirm::Deletable>, PackError> {
        let (ids, last, devices) =
            read_record_ids(store, &self.pack, settings, verifier, compressor)?;
        let bad = |step| PackError::new(ErrorCode::Malformed, step);
        if ids.len() != self.record_count {
            return Err(bad("confirm_record_count"));
        }
        if last.as_ref() != Some(&self.last_record_hash) {
            return Err(bad("confirm_last_hash"));
        }
        // A confirmation is for one device: a pack with any head of another device is not
        // covered by it, so no token (the same "not confirmed" answer as a missing id).
        if devices.iter().any(|d| d != confirmed.device_id()) {
            return Ok(None);
        }
        Ok(crate::confirm::confirm(&self.pack, &ids, confirmed))
    }
}

type ReadIds = (Vec<[u8; 16]>, Option<Sha256Digest>, BTreeSet<String>);

/// Streams the pack through [`PackReader`] in `MAX_FEED` pieces and returns the ids of the
/// records it reported complete, plus the hash of the last one and the device ids of its heads.
/// The whole pack must verify.
fn read_record_ids(
    store: &dyn PackStore,
    name: &StoreName,
    settings: &PackSettings,
    verifier: &dyn TrustedVerifier,
    compressor: &dyn Compressor,
) -> Result<ReadIds, PackError> {
    let mut reader = PackReader::new(settings, verifier, compressor, None)?;
    let total = store.len(name).map_err(port("pack_len"))?;
    if total
        > settings
            .max_pack_bytes
            .saturating_add(u64::from(settings.chunk_size))
    {
        return Err(PackError::new(ErrorCode::OverSizeCap, "pack_len"));
    }
    let mut ids = Vec::new();
    let mut last = None;
    let mut devices = BTreeSet::new();
    let mut off = 0u64;
    while off < total {
        let n = usize::try_from(total - off)
            .unwrap_or(MAX_FEED)
            .min(MAX_FEED)
            .min(MAX_READ);
        let piece = store.read_at(name, off, n).map_err(port("pack_read"))?;
        if piece.len() != n {
            return Err(PackError::new(ErrorCode::Malformed, "pack_incomplete"));
        }
        let fed = reader.feed(&piece);
        for e in fed.events {
            match e {
                ReadEvent::Head(h) => {
                    devices.insert(h.head.device_id.as_str().to_owned());
                }
                ReadEvent::RecordComplete {
                    record_id,
                    record_hash,
                } => {
                    ids.push(record_id);
                    last = Some(record_hash);
                }
                _ => {}
            }
        }
        if let Some(e) = fed.error {
            return Err(e);
        }
        off += u64::try_from(n).unwrap_or(0);
    }
    if !reader.finish()?.complete {
        return Err(PackError::new(ErrorCode::Malformed, "pack_incomplete"));
    }
    Ok((ids, last, devices))
}

#[derive(Debug, PartialEq, Eq)]
pub enum SealOutcome {
    /// The journal held no records: nothing was written.
    NothingToSeal,
    Sealed(SealedPack),
}

/// SHA-256 per `chunk_size` piece of a byte stream fed in arbitrary pieces.
struct Chunker {
    size: u64,
    filled: u64,
    hasher: Sha256,
    digests: Vec<[u8; 32]>,
}

impl Chunker {
    fn new(size: u32) -> Self {
        Self {
            size: u64::from(size),
            filled: 0,
            hasher: Sha256::new(),
            digests: Vec::new(),
        }
    }

    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = usize::try_from(self.size - self.filled).unwrap_or(usize::MAX);
            let (now, rest) = data.split_at(room.min(data.len()));
            self.hasher.update(now);
            self.filled += u64::try_from(now.len()).unwrap_or(0);
            data = rest;
            if self.filled == self.size {
                self.digests.push(self.hasher.finalize_reset().into());
                self.filled = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<[u8; 32]> {
        if self.filled > 0 {
            self.digests.push(self.hasher.finalize().into());
        }
        self.digests
    }
}

type Emit<'a> = dyn FnMut(&[u8]) -> Result<(), PackError> + 'a;

fn copy_range(
    store: &dyn PackStore,
    name: &StoreName,
    mut offset: u64,
    mut len: u64,
    emit: &mut Emit<'_>,
) -> Result<(), PackError> {
    while len > 0 {
        let n = usize::try_from(len).unwrap_or(MAX_READ).min(MAX_READ);
        let piece = store.read_at(name, offset, n).map_err(port("seal_read"))?;
        if piece.len() != n {
            return Err(PackError::new(ErrorCode::TornRecord, "journal_changed").at(offset));
        }
        emit(&piece)?;
        let step = u64::try_from(n).unwrap_or(0);
        offset += step;
        len -= step;
    }
    Ok(())
}

/// Emits the pack body in order: summary, base, refinement.
fn walk_body(
    store: &dyn PackStore,
    journal: &StoreName,
    recs: &[JournalRecord],
    emit: &mut Emit<'_>,
) -> Result<(), PackError> {
    for r in recs {
        let head_len = u16::try_from(r.head_bytes.len())
            .map_err(|_| PackError::new(ErrorCode::OverSizeCap, "head_len"))?;
        emit(&head_len.to_le_bytes())?;
        emit(&r.head_bytes)?;
        emit(&r.sig)?;
        copy_range(
            store,
            journal,
            r.manifest_offset(),
            u64::from(r.head.manifest_len),
            emit,
        )?;
    }
    for base in [true, false] {
        for r in recs {
            let mut off = r.blobs_offset();
            for ph in &r.head.photos {
                for (i, l) in ph.layers.iter().enumerate() {
                    let len = u64::from(l.len);
                    if (i == 0) == base {
                        copy_range(store, journal, off, len, emit)?;
                    }
                    off += len;
                }
            }
        }
    }
    Ok(())
}

/// Buffers small writes into pieces of about `MAX_READ` bytes.
struct OutBuf<'a> {
    store: &'a dyn PackStore,
    name: &'a StoreName,
    buf: Vec<u8>,
}

impl OutBuf<'_> {
    fn write(&mut self, data: &[u8]) -> Result<(), PackError> {
        self.buf.extend(data);
        if self.buf.len() >= MAX_READ {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), PackError> {
        if !self.buf.is_empty() {
            self.store
                .append(self.name, &self.buf)
                .map_err(port("seal_append"))?;
            self.buf.clear();
        }
        Ok(())
    }
}

pub fn seal(store: &dyn PackStore, p: &SealParams<'_>) -> Result<SealOutcome, PackError> {
    let settings = p.settings;
    settings.validate()?;
    let rec = recover(store, p.journal, settings, None)?;
    // Valid frames behind a bad one: never seal over it, never offer the journal for removal.
    if let Some(e) = rec.corruption_error() {
        return Err(e);
    }
    if let Some(t) = rec.torn {
        if p.accept_torn_at != Some(t.offset) {
            return Err(PackError::new(ErrorCode::TornRecord, "journal_tail").at(t.offset));
        }
    }
    let Some(last) = rec.records.last() else {
        return Ok(SealOutcome::NothingToSeal);
    };
    let over = |step| PackError::new(ErrorCode::OverSizeCap, step);
    let count = u32::try_from(rec.records.len()).map_err(|_| over("records"))?;
    if count > settings.max_records {
        return Err(over("records"));
    }
    let (mut summary_len, mut base_len, mut refine_len) = (0u64, 0u64, 0u64);
    for r in &rec.records {
        let add = |acc: u64, n: u64| acc.checked_add(n).ok_or_else(|| over("body_len"));
        let head_len = u64::try_from(r.head_bytes.len()).unwrap_or(u64::MAX);
        summary_len = add(
            summary_len,
            2 + head_len + 64 + u64::from(r.head.manifest_len),
        )?;
        for ph in &r.head.photos {
            for (i, l) in ph.layers.iter().enumerate() {
                if i == 0 {
                    base_len = add(base_len, u64::from(l.len))?;
                } else {
                    refine_len = add(refine_len, u64::from(l.len))?;
                }
            }
        }
    }
    let body_len = summary_len
        .checked_add(base_len)
        .and_then(|n| n.checked_add(refine_len))
        .ok_or_else(|| over("body_len"))?;
    if body_len > settings.max_pack_bytes {
        return Err(over("body_len"));
    }

    let tmp = temp_name(p.pack)?;
    let names = store.list().map_err(port("seal_list"))?;
    if names.contains(p.pack) {
        return Err(PackError::new(ErrorCode::EncodeFailed, "pack_exists"));
    }
    if names.contains(&tmp) {
        store.remove(&tmp).map_err(port("seal_remove_tmp"))?;
    }

    // Pass 1: chunk digests.
    let mut pass1 = Chunker::new(settings.chunk_size);
    walk_body(store, p.journal, &rec.records, &mut |b| {
        pass1.feed(b);
        Ok(())
    })?;
    let digests = pass1.finish();
    let index: Vec<u8> = digests.iter().flatten().copied().collect();
    let preamble = PackPreamble {
        format_version: FORMAT_VERSION,
        flags: 0,
        pack_id: p.pack_id,
        chunk_size: settings.chunk_size,
        record_count: count,
        body_len,
        summary_len,
        base_len,
        refine_len,
        index_sha256: sha256(&index),
        last_record_hash: last.record_hash.clone(),
    };
    debug_assert_eq!(PREAMBLE_LEN, 128);

    // Pass 2: write, re-read the temp file and re-hash it before the rename.
    let written = write_pack(
        store,
        p.journal,
        &rec.records,
        &tmp,
        &preamble,
        &index,
        settings,
    );
    if written.is_err() {
        let _ = store.remove(&tmp);
    }
    written?;
    store.rename(&tmp, p.pack).map_err(port("seal_rename"))?;
    store.sync_dir().map_err(port("seal_sync_dir"))?;
    Ok(SealOutcome::Sealed(SealedPack {
        pack: p.pack.clone(),
        record_count: rec.records.len(),
        last_record_hash: last.record_hash.clone(),
        body_len,
        journal: RemovableJournal(p.journal.clone()),
    }))
}

fn write_pack(
    store: &dyn PackStore,
    journal: &StoreName,
    recs: &[JournalRecord],
    tmp: &StoreName,
    preamble: &PackPreamble,
    index: &[u8],
    settings: &PackSettings,
) -> Result<(), PackError> {
    store.create_new(tmp).map_err(port("seal_create"))?;
    let mut out = OutBuf {
        store,
        name: tmp,
        buf: Vec::new(),
    };
    out.write(&encode_preamble(preamble))?;
    for piece in index.chunks(MAX_READ) {
        out.write(piece)?;
    }
    let mut pass2 = Chunker::new(preamble.chunk_size);
    walk_body(store, journal, recs, &mut |b| {
        pass2.feed(b);
        out.write(b)
    })?;
    out.flush()?;
    if pass2.finish().as_slice() != index.as_chunks::<32>().0 {
        return Err(PackError::new(ErrorCode::ChunkChecksum, "seal_reread"));
    }
    store.sync(tmp).map_err(port("seal_sync"))?;
    let reread = verify_pack_file(store, tmp, settings)?;
    if &reread != preamble {
        return Err(PackError::new(ErrorCode::ChunkChecksum, "seal_verify"));
    }
    Ok(())
}

/// What a startup check found after a possible crash during `seal`.
#[derive(Debug, PartialEq, Eq)]
pub enum SealState {
    /// No complete pack: the journal (if any) must be sealed (again).
    Unsealed,
    /// A complete pack exists; the journal, if still present, may be discarded.
    Sealed(Option<RemovableJournal>),
}

/// Name of the temp file `seal` writes before the rename.
pub fn temp_name(pack: &StoreName) -> Result<StoreName, PackError> {
    StoreName::new(format!("{}.tmp", pack.as_str())).map_err(Into::into)
}

/// Crash recovery of `seal`: removes a leftover temp file; handles the `link+remove` rename that
/// leaves both names with the same content. Never removes the journal itself.
pub fn recover_seal(
    store: &dyn PackStore,
    journal: &StoreName,
    pack: &StoreName,
    settings: &PackSettings,
) -> Result<SealState, PackError> {
    let tmp = temp_name(pack)?;
    let names = store.list().map_err(port("seal_list"))?;
    let (has_tmp, has_pack, has_journal) = (
        names.contains(&tmp),
        names.contains(pack),
        names.contains(journal),
    );
    if has_tmp && !has_pack && !has_journal && verify_pack_file(store, &tmp, settings).is_ok() {
        // The journal is gone, so the temp file is the only copy: finish the rename.
        store.rename(&tmp, pack).map_err(port("seal_rename"))?;
        store.sync_dir().map_err(port("seal_sync_dir"))?;
        return Ok(SealState::Sealed(None));
    }
    if has_tmp {
        // Beside a complete final pack it is the leftover name; alone it is an unfinished write.
        store.remove(&tmp).map_err(port("seal_remove_tmp"))?;
        store.sync_dir().map_err(port("seal_sync_dir"))?;
    }
    if !has_pack {
        return Ok(SealState::Unsealed);
    }
    verify_pack_file(store, pack, settings)?;
    Ok(SealState::Sealed(
        has_journal.then(|| RemovableJournal(journal.clone())),
    ))
}

/// Reads a pack file back from the store and verifies it completely: the preamble validates, the
/// length is exactly `128 + 32n + body_len`, the chunk index matches `index_sha256` and EVERY body
/// chunk matches its digest (`ChunkChecksum` with the chunk number). Streaming in `MAX_READ`
/// pieces; only the index digests (at most `max_pack_bytes / 4096 * 32` bytes) are kept.
fn verify_pack_file(
    store: &dyn PackStore,
    name: &StoreName,
    settings: &PackSettings,
) -> Result<PackPreamble, PackError> {
    let bad = |step| PackError::new(ErrorCode::Malformed, step);
    let head = store
        .read_at(name, 0, PREAMBLE_LEN)
        .map_err(port("pack_read"))?;
    let pre = decode_preamble(&head, settings)?;
    let start = pre.body_start().ok_or_else(|| bad("pack_len"))?;
    let want = start
        .checked_add(pre.body_len)
        .ok_or_else(|| bad("pack_len"))?;
    if store.len(name).map_err(port("pack_len"))? != want {
        return Err(bad("pack_incomplete"));
    }
    let mut index = Vec::new();
    let mut hasher = Sha256::new();
    stream_range(
        store,
        name,
        u64::try_from(PREAMBLE_LEN).unwrap_or(0),
        start,
        |b| {
            hasher.update(b);
            index.extend_from_slice(b);
        },
    )?;
    let digest: [u8; 32] = hasher.finalize().into();
    if &digest != pre.index_sha256.as_bytes() {
        return Err(PackError::new(ErrorCode::ChunkChecksum, "pack_index"));
    }
    let size = u64::from(pre.chunk_size);
    let mut off = start;
    for (n, expected) in index.as_chunks::<32>().0.iter().enumerate() {
        let end = off.saturating_add(size).min(want);
        let mut h = Sha256::new();
        stream_range(store, name, off, end, |b| h.update(b))?;
        let got: [u8; 32] = h.finalize().into();
        if &got != expected {
            return Err(PackError::new(ErrorCode::ChunkChecksum, "pack_chunk")
                .chunk(u64::try_from(n).unwrap_or(u64::MAX)));
        }
        off = end;
    }
    Ok(pre)
}

fn stream_range(
    store: &dyn PackStore,
    name: &StoreName,
    mut from: u64,
    to: u64,
    mut f: impl FnMut(&[u8]),
) -> Result<(), PackError> {
    while from < to {
        let n = usize::try_from(to - from).unwrap_or(MAX_READ).min(MAX_READ);
        let piece = store.read_at(name, from, n).map_err(port("pack_read"))?;
        if piece.len() != n {
            return Err(PackError::new(ErrorCode::Malformed, "pack_incomplete"));
        }
        f(&piece);
        from += u64::try_from(n).unwrap_or(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256;
    use crate::journal::{Journal, MAX_READ};
    use crate::layout::decode_preamble;
    use crate::ports::testing::{MemPackStore, StoreCall};
    use crate::testutil::*;
    use photopress_domain::{ErrorCode, PackPreamble};

    fn s() -> PackSettings {
        PackSettings::default()
    }

    struct Parsed {
        pre: PackPreamble,
        index: Vec<[u8; 32]>,
        body: Vec<u8>,
    }

    fn parse(bytes: &[u8], settings: &PackSettings) -> Parsed {
        let pre = decode_preamble(&bytes[..128], settings).unwrap();
        let n = usize::try_from(pre.chunk_count().unwrap()).unwrap();
        let index: Vec<[u8; 32]> = (0..n)
            .map(|i| <[u8; 32]>::try_from(&bytes[128 + 32 * i..128 + 32 * (i + 1)]).unwrap())
            .collect();
        let body = bytes[128 + 32 * n..].to_vec();
        assert_eq!(u64::try_from(body.len()).unwrap(), pre.body_len);
        Parsed { pre, index, body }
    }

    fn seal_default(
        store: &dyn PackStore,
        accept: Option<u64>,
        settings: &PackSettings,
    ) -> Result<SealOutcome, PackError> {
        let (j, p) = (name("day.iej"), name("day.iepk"));
        seal(
            store,
            &SealParams {
                journal: &j,
                pack: &p,
                pack_id: [0x77; 16],
                settings,
                accept_torn_at: accept,
            },
        )
    }

    fn sealed(o: SealOutcome) -> SealedPack {
        match o {
            SealOutcome::Sealed(p) => p,
            SealOutcome::NothingToSeal => panic!("nothing sealed"),
        }
    }

    #[test]
    fn layout_is_summary_then_base_then_refinement_with_index_up_front() {
        let st = s();
        let recs = chain_of(3, 4, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let out = sealed(seal_default(&store, None, &st).unwrap());
        assert_eq!(out.record_count(), 3);
        assert_eq!(out.last_record_hash(), &recs[2].0.record_hash);
        let bytes = store.contents(&name("day.iepk")).unwrap();
        let pk = parse(&bytes, &st);
        // Independent expectation of each section.
        let mut summary = vec![];
        let mut base = vec![];
        for (r, blobs) in &recs {
            summary.extend(u16::try_from(r.head_bytes.len()).unwrap().to_le_bytes());
            summary.extend(&r.head_bytes);
            summary.extend(r.sig);
            summary.extend(&r.manifest_z);
            for b in blobs {
                base.extend(b);
            }
        }
        let (sl, bl) = (summary.len(), base.len());
        assert_eq!(&pk.body[..sl], summary.as_slice());
        assert_eq!(&pk.body[sl..sl + bl], base.as_slice());
        assert_eq!(pk.pre.summary_len, u64::try_from(sl).unwrap());
        assert_eq!(pk.pre.base_len, u64::try_from(bl).unwrap());
        assert_eq!(
            pk.pre.refine_len, 0,
            "single-layer photos: empty refinement section"
        );
        assert_eq!(pk.pre.record_count, 3);
        assert_eq!(pk.pre.pack_id, [0x77; 16]);
        assert_eq!(pk.pre.last_record_hash, recs[2].0.record_hash);
        assert_eq!(out.body_len(), pk.pre.body_len);
        // Summaries end before every photo blob (absolute offsets).
        let n = pk.index.len();
        let body_start = 128 + 32 * n;
        let summary_end = body_start + sl;
        let first_blob = body_start + sl;
        assert!(summary_end <= first_blob);
        // Index: SHA-256 per chunk of the body, count = ceil(body/chunk).
        assert_eq!(n, pk.body.len().div_ceil(32_768));
        for (i, d) in pk.index.iter().enumerate() {
            let chunk = &pk.body[i * 32_768..((i + 1) * 32_768).min(pk.body.len())];
            assert_eq!(d, sha256(chunk).as_bytes());
        }
        let idx_bytes: Vec<u8> = pk.index.iter().flatten().copied().collect();
        assert_eq!(pk.pre.index_sha256, sha256(&idx_bytes));
        assert_eq!(bytes.len(), 128 + 32 * n + pk.body.len());
    }

    #[test]
    fn every_chunk_size_gives_a_consistent_index() {
        for chunk in [4096u32, 4097, 5000, 10_000, 32_768, 1_048_576] {
            let st = PackSettings {
                chunk_size: chunk,
                ..s()
            };
            let recs = chain_of(2, 3, &st);
            let store = MemPackStore::default();
            journal_with(&store, &name("day.iej"), &recs, &st);
            sealed(seal_default(&store, None, &st).unwrap());
            let pk = parse(&store.contents(&name("day.iepk")).unwrap(), &st);
            let c = usize::try_from(chunk).unwrap();
            assert_eq!(pk.index.len(), pk.body.len().div_ceil(c), "chunk {chunk}");
            for (i, d) in pk.index.iter().enumerate() {
                let slice = &pk.body[i * c..((i + 1) * c).min(pk.body.len())];
                assert_eq!(d, sha256(slice).as_bytes(), "chunk {chunk} piece {i}");
            }
        }
    }

    #[test]
    fn single_layer_pack_has_empty_refinement_section_and_is_valid() {
        let st = s();
        let recs = chain_of(1, 1, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        sealed(seal_default(&store, None, &st).unwrap());
        let pk = parse(&store.contents(&name("day.iepk")).unwrap(), &st);
        assert_eq!(pk.pre.refine_len, 0);
        assert_eq!(pk.pre.body_len, pk.pre.summary_len + pk.pre.base_len);
        assert_eq!(pk.pre.record_count, 1);
    }

    #[test]
    fn base_layers_lie_before_every_refinement_layer() {
        let st = s();
        let photos: Vec<(Vec<u8>, Vec<u8>)> = (0..3u8)
            .map(|i| (blob(i, 400 + usize::from(i)), blob(i + 50, 900)))
            .collect();
        let (r1, b1) = build_two_layer(1, &genesis(), &photos, &st);
        let (r2, b2) = build_two_layer(2, &r1.record_hash, &photos[..2], &st);
        let recs = vec![(r1, b1.clone()), (r2, b2.clone())];
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        sealed(seal_default(&store, None, &st).unwrap());
        let pk = parse(&store.contents(&name("day.iepk")).unwrap(), &st);
        let l0: Vec<&Vec<u8>> = [&b1, &b2]
            .iter()
            .flat_map(|b| b.iter().step_by(2))
            .collect();
        let l1: Vec<&Vec<u8>> = [&b1, &b2]
            .iter()
            .flat_map(|b| b.iter().skip(1).step_by(2))
            .collect();
        let base: Vec<u8> = l0.iter().flat_map(|b| b.iter().copied()).collect();
        let refine: Vec<u8> = l1.iter().flat_map(|b| b.iter().copied()).collect();
        let (sl, bl) = (
            usize::try_from(pk.pre.summary_len).unwrap(),
            usize::try_from(pk.pre.base_len).unwrap(),
        );
        assert_eq!(&pk.body[sl..sl + bl], base.as_slice());
        assert_eq!(&pk.body[sl + bl..], refine.as_slice());
        assert_eq!(usize::try_from(pk.pre.refine_len).unwrap(), refine.len());
    }

    #[test]
    fn empty_journal_writes_no_pack() {
        let st = s();
        let store = MemPackStore::default();
        Journal::create(&store, name("day.iej"), &st, genesis()).unwrap();
        assert_eq!(
            seal_default(&store, None, &st).unwrap(),
            SealOutcome::NothingToSeal
        );
        let names: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|n| n.as_str().to_owned())
            .collect();
        assert_eq!(names, ["day.iej"]);
    }

    #[test]
    fn pack_is_durable_before_the_journal_is_reported_removable() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let before = store.calls().len();
        let out = sealed(seal_default(&store, None, &st).unwrap());
        let calls: Vec<StoreCall> = store.calls().into_iter().skip(before).collect();
        let pos = |c: &StoreCall| calls.iter().position(|x| x == c).unwrap();
        let tmp = "day.iepk.tmp".to_owned();
        let sync = pos(&StoreCall::Sync(tmp.clone()));
        let rename = pos(&StoreCall::Rename(tmp, "day.iepk".into()));
        let dir = calls
            .iter()
            .rposition(|c| *c == StoreCall::SyncDir)
            .unwrap();
        assert!(sync < rename && rename < dir, "{calls:?}");
        assert!(
            !calls.contains(&StoreCall::Remove("day.iej".into())),
            "journal not removed by seal"
        );
        // Durable now: survives a crash; the journal too until discarded.
        store.crash();
        assert!(
            store.contents(&name("day.iepk")).is_some()
                && store.contents(&name("day.iej")).is_some()
        );
        assert_eq!(out.journal().name().as_str(), "day.iej");
        out.into_journal().discard(&store).unwrap();
        assert!(store.contents(&name("day.iej")).is_none());
        assert!(store.contents(&name("day.iepk.tmp")).is_none());
        // New journal for later records continues the chain.
        let mut next =
            Journal::create(&store, name("day2.iej"), &st, recs[1].0.record_hash.clone()).unwrap();
        let (r3, b3) = build(3, &recs[1].0.record_hash, &[blob(1, 100)], &st);
        next.append_record(&r3, &blob_refs(&b3)).unwrap();
    }

    #[test]
    fn needs_seal_follows_the_local_date() {
        let day = 86_400_000i64;
        let t = 10 * day; // 00:00 UTC of day 10
                          // UTC: 23:59:59.999 on day 10 vs 00:00:00 on day 11.
        assert!(needs_seal(t + day - 1, t + day, 0));
        assert!(!needs_seal(t, t + day - 1, 0));
        // UTC+6 (Dhaka): local midnight is 18:00 UTC.
        let off = 360i16;
        let noon_utc = t + 12 * 3_600_000;
        assert!(!needs_seal(
            noon_utc,
            noon_utc + 5 * 3_600_000 + 59 * 60_000,
            off
        ));
        assert!(needs_seal(noon_utc, noon_utc + 6 * 3_600_000, off));
        // UTC-5: 02:00 UTC on day 11 is still day 10 locally.
        assert!(!needs_seal(
            t + 6 * 3_600_000,
            t + day + 4 * 3_600_000,
            -300
        ));
        assert!(needs_seal(t + 6 * 3_600_000, t + day + 5 * 3_600_000, -300));
        // Clock moved back across midnight: seal.
        assert!(needs_seal(t + day, t + day - 1, 0));
        // Extremes never panic.
        assert!(!needs_seal(i64::MAX, i64::MAX, 1440));
        let _ = needs_seal(i64::MIN, i64::MAX, -1440);
    }

    #[test]
    fn torn_tail_blocks_sealing_unless_acknowledged_at_that_offset() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let full = store.contents(&name("day.iej")).unwrap();
        let two = usize::try_from(
            recover(&store, &name("day.iej"), &st, None)
                .unwrap()
                .records[2]
                .offset,
        )
        .unwrap();
        let cut = MemPackStore::default();
        cut.seed_for_test(&name("day.iej"), &full[..two + 40]);
        let e = seal_default(&cut, None, &st).unwrap_err();
        assert_eq!(
            (e.code(), e.offset),
            (ErrorCode::TornRecord, Some(u64::try_from(two).unwrap()))
        );
        let e = seal_default(&cut, Some(1), &st).unwrap_err();
        assert_eq!(e.code(), ErrorCode::TornRecord);
        assert!(cut.contents(&name("day.iepk")).is_none());
        let out = sealed(seal_default(&cut, Some(u64::try_from(two).unwrap()), &st).unwrap());
        assert_eq!(out.record_count(), 2);
    }

    #[test]
    fn crash_at_every_write_boundary_of_the_seal_loses_nothing() {
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let recs = chain_of(2, 2, &st);
        // Reference pack and its size.
        let reference = MemPackStore::default();
        journal_with(&reference, &name("day.iej"), &recs, &st);
        sealed(seal_default(&reference, None, &st).unwrap());
        let want = reference.contents(&name("day.iepk")).unwrap();
        let step = 97usize;
        for cut in (0..want.len()).step_by(step).chain([want.len() - 1]) {
            for flushed in [false, true] {
                let store = MemPackStore::default();
                journal_with(&store, &name("day.iej"), &recs, &st);
                store.cut_after(Some(cut));
                let spy = Spy::new(&store);
                spy.block_remove.set(true);
                assert!(seal_default(&spy, None, &st).is_err(), "cut {cut}");
                if flushed {
                    store.sync(&name("day.iepk.tmp")).unwrap();
                }
                store.crash();
                // The journal is untouched and fully readable; no final pack exists.
                let r = recover(&store, &name("day.iej"), &st, None).unwrap();
                assert_eq!(r.records.len(), 2, "cut {cut}");
                assert!(r.torn.is_none());
                assert!(store.contents(&name("day.iepk")).is_none(), "cut {cut}");
                // Startup recovery cleans the temp file; a fresh seal gives the same bytes.
                let state = recover_seal(&store, &name("day.iej"), &name("day.iepk"), &st).unwrap();
                assert_eq!(state, SealState::Unsealed);
                assert!(store.contents(&name("day.iepk.tmp")).is_none());
                sealed(seal_default(&store, None, &st).unwrap());
                assert_eq!(
                    store.contents(&name("day.iepk")).unwrap(),
                    want,
                    "cut {cut}"
                );
            }
        }
    }

    #[test]
    fn crash_between_rename_and_dir_sync_keeps_the_journal() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let spy = Spy::new(&store);
        spy.fail_sync_dir.set(true);
        assert!(seal_default(&spy, None, &st).is_err());
        store.crash();
        assert_eq!(
            recover(&store, &name("day.iej"), &st, None)
                .unwrap()
                .records
                .len(),
            2
        );
        assert_eq!(
            recover_seal(&store, &name("day.iej"), &name("day.iepk"), &st).unwrap(),
            SealState::Unsealed
        );
        sealed(seal_default(&store, None, &st).unwrap());
    }

    #[test]
    fn rename_that_left_both_names_is_recovered() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        sealed(seal_default(&store, None, &st).unwrap());
        let pack = store.contents(&name("day.iepk")).unwrap();
        // link+remove crashed between the two steps: same content under both names.
        store.seed_for_test(&name("day.iepk.tmp"), &pack);
        match recover_seal(&store, &name("day.iej"), &name("day.iepk"), &st).unwrap() {
            SealState::Sealed(Some(j)) => j.discard(&store).unwrap(),
            other => panic!("{other:?}"),
        }
        assert!(
            store.contents(&name("day.iepk.tmp")).is_none()
                && store.contents(&name("day.iej")).is_none()
        );
        assert_eq!(store.contents(&name("day.iepk")).unwrap(), pack);
        // Nothing left to do afterwards.
        assert_eq!(
            recover_seal(&store, &name("day.iej"), &name("day.iepk"), &st).unwrap(),
            SealState::Sealed(None)
        );
        // A truncated "final" pack is never trusted.
        store.seed_for_test(&name("day.iepk"), &pack[..pack.len() - 1]);
        assert!(recover_seal(&store, &name("day.iej"), &name("day.iepk"), &st).is_err());
    }

    #[test]
    fn leftover_temp_is_removed_or_promoted_depending_on_the_journal() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let ref_store = MemPackStore::default();
        journal_with(&ref_store, &name("day.iej"), &recs, &st);
        sealed(seal_default(&ref_store, None, &st).unwrap());
        let pack = ref_store.contents(&name("day.iepk")).unwrap();
        // Journal present + partial temp: temp removed, journal kept, seal again.
        let a = MemPackStore::default();
        journal_with(&a, &name("day.iej"), &recs, &st);
        a.seed_for_test(&name("day.iepk.tmp"), &pack[..200]);
        assert_eq!(
            recover_seal(&a, &name("day.iej"), &name("day.iepk"), &st).unwrap(),
            SealState::Unsealed
        );
        assert!(
            a.contents(&name("day.iepk.tmp")).is_none() && a.contents(&name("day.iej")).is_some()
        );
        // Journal gone + complete temp: the temp is the only copy and is promoted.
        let b = MemPackStore::default();
        b.seed_for_test(&name("day.iepk.tmp"), &pack);
        assert_eq!(
            recover_seal(&b, &name("day.iej"), &name("day.iepk"), &st).unwrap(),
            SealState::Sealed(None)
        );
        assert_eq!(b.contents(&name("day.iepk")).unwrap(), pack);
        // Journal gone + partial temp: never promoted, never trusted.
        let c = MemPackStore::default();
        c.seed_for_test(&name("day.iepk.tmp"), &pack[..pack.len() - 5]);
        assert_eq!(
            recover_seal(&c, &name("day.iej"), &name("day.iepk"), &st).unwrap(),
            SealState::Unsealed
        );
        assert!(c.contents(&name("day.iepk")).is_none());
    }

    #[test]
    fn limits_are_checked_before_any_write() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let few = PackSettings {
            max_records: 2,
            ..st.clone()
        };
        assert_eq!(
            seal_default(&store, None, &few).unwrap_err().code(),
            ErrorCode::OverSizeCap
        );
        let probe = MemPackStore::default();
        journal_with(&probe, &name("day.iej"), &recs, &st);
        let body = sealed(seal_default(&probe, None, &st).unwrap()).body_len();
        let small = PackSettings {
            max_pack_bytes: body - 1,
            ..st.clone()
        };
        assert_eq!(
            seal_default(&store, None, &small).unwrap_err().code(),
            ErrorCode::OverSizeCap
        );
        let names: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|n| n.as_str().to_owned())
            .collect();
        assert_eq!(names, ["day.iej"], "no temp file written");
        sealed(seal_default(&store, None, &st).unwrap());
        // Sealing again would overwrite a durable pack: refused.
        assert!(seal_default(&store, None, &st).is_err());
        let bad = PackSettings {
            chunk_size: 7,
            ..st
        };
        assert_eq!(
            seal_default(&MemPackStore::default(), None, &bad)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidSettings
        );
    }

    #[test]
    fn sealing_streams_in_bounded_pieces() {
        let st = s();
        let big = vec![blob(1, 300_000), blob(2, 280_000), blob(3, 100)];
        let (rec, blobs) = build(1, &genesis(), &big, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &[(rec, blobs)], &st);
        let spy = Spy::new(&store);
        sealed(seal_default(&spy, None, &st).unwrap());
        assert!(
            spy.max_read.get() <= MAX_READ,
            "read {}",
            spy.max_read.get()
        );
        assert!(
            spy.max_append.get() <= 2 * MAX_READ,
            "append {}",
            spy.max_append.get()
        );
    }

    #[test]
    fn sealing_twice_from_the_same_journal_is_byte_identical() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let mk = || {
            let store = MemPackStore::default();
            journal_with(&store, &name("day.iej"), &recs, &st);
            sealed(seal_default(&store, None, &st).unwrap());
            store.contents(&name("day.iepk")).unwrap()
        };
        assert_eq!(mk(), mk());
    }

    #[test]
    fn mid_journal_corruption_is_never_sealed_or_discarded() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let jr = recover(&store, &name("day.iej"), &st, None).unwrap();
        let mid = jr.records[1].offset;
        let mut bytes = store.contents(&name("day.iej")).unwrap();
        bytes[usize::try_from(mid).unwrap() + 10] ^= 1;
        let bad = MemPackStore::default();
        bad.seed_for_test(&name("day.iej"), &bytes);
        for accept in [None, Some(mid)] {
            let e = seal_default(&bad, accept, &st).unwrap_err();
            assert_eq!(
                (e.code(), e.step, e.offset),
                (ErrorCode::TornRecord, "journal_corruption", Some(mid))
            );
        }
        assert!(bad.contents(&name("day.iepk")).is_none());
        assert_eq!(
            bad.contents(&name("day.iej")).unwrap(),
            bytes,
            "journal untouched"
        );
    }

    #[test]
    fn a_pack_corrupted_while_writing_is_never_renamed_or_tokened() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let probe = MemPackStore::default();
        journal_with(&probe, &name("day.iej"), &recs, &st);
        sealed(seal_default(&probe, None, &st).unwrap());
        let len = u64::try_from(probe.contents(&name("day.iepk")).unwrap().len()).unwrap();
        let body_start = 128 + 32;
        for at in [100, 130, body_start + 3, body_start + 500, len - 1] {
            let store = MemPackStore::default();
            journal_with(&store, &name("day.iej"), &recs, &st);
            let spy = Spy::new(&store);
            spy.corrupt_at.set(Some(at));
            assert!(seal_default(&spy, None, &st).is_err(), "corrupt byte {at}");
            assert!(store.contents(&name("day.iepk")).is_none(), "byte {at}");
            assert!(store.contents(&name("day.iej")).is_some());
        }
    }

    #[test]
    fn recover_seal_rehashes_every_body_chunk() {
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let big: Vec<Vec<u8>> = (0..3u8).map(|j| blob(j, 5000)).collect();
        let (r, b) = build(1, &genesis(), &big, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &[(r, b)], &st);
        sealed(seal_default(&store, None, &st).unwrap());
        let pack = store.contents(&name("day.iepk")).unwrap();
        for at in [pack.len() - 1, pack.len() - 4097, 128 + 32 + 7] {
            let mut m = pack.clone();
            m[at] ^= 1;
            let bad = MemPackStore::default();
            bad.seed_for_test(&name("day.iepk"), &m);
            bad.seed_for_test(&name("day.iej"), &store.contents(&name("day.iej")).unwrap());
            let e = recover_seal(&bad, &name("day.iej"), &name("day.iepk"), &st).unwrap_err();
            assert_eq!(e.code(), ErrorCode::ChunkChecksum, "byte {at}");
        }
        // The untouched pack is accepted.
        assert!(matches!(
            recover_seal(&store, &name("day.iej"), &name("day.iepk"), &st).unwrap(),
            SealState::Sealed(Some(_))
        ));
    }

    fn confirm_all(
        store: &dyn PackStore,
        sp: &SealedPack,
        recs: &[(crate::round2::BuiltRecord, Vec<Vec<u8>>)],
    ) -> Result<Option<crate::confirm::Deletable>, PackError> {
        let ids: Vec<[u8; 16]> = recs.iter().map(|(r, _)| r.head.record_id).collect();
        confirm_ids(store, sp, &ids)
    }

    fn confirm_ids(
        store: &dyn PackStore,
        sp: &SealedPack,
        ids: &[[u8; 16]],
    ) -> Result<Option<crate::confirm::Deletable>, PackError> {
        sp.confirm(
            store,
            &s(),
            &verifier(),
            &crate::ports::testing::StubCompressor,
            &crate::confirm::ConfirmedIds::for_test("dev-1", ids),
        )
    }

    #[test]
    fn confirm_derives_the_ids_from_the_pack_and_gives_the_token() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let out = sealed(seal_default(&store, None, &st).unwrap());
        let token = confirm_all(&store, &out, &recs).unwrap().unwrap();
        assert_eq!(token.name(), out.pack());
        // Fewer stored ids than the pack holds: no token.
        assert!(confirm_all(&store, &out, &recs[..2]).unwrap().is_none());
    }

    #[test]
    fn a_confirmation_for_another_device_gives_no_token() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let out = sealed(seal_default(&store, None, &st).unwrap());
        let ids: Vec<[u8; 16]> = recs.iter().map(|(r, _)| r.head.record_id).collect();
        let other = crate::confirm::ConfirmedIds::for_test("OTHER-DEVICE", &ids);
        let r = out.confirm(
            &store,
            &st,
            &verifier(),
            &crate::ports::testing::StubCompressor,
            &other,
        );
        assert!(r.unwrap().is_none());
    }

    #[test]
    fn a_pack_changed_after_sealing_never_gives_a_token() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let probe = MemPackStore::default();
        journal_with(&probe, &name("day.iej"), &recs, &st);
        sealed(seal_default(&probe, None, &st).unwrap());
        let good = probe.contents(&name("day.iepk")).unwrap();
        let tampered_at = [30, 100, 128 + 32 + 3, good.len() / 2, good.len() - 1];
        for at in tampered_at {
            let store = MemPackStore::default();
            journal_with(&store, &name("day.iej"), &recs, &st);
            let out = sealed(seal_default(&store, None, &st).unwrap());
            let mut bad = good.clone();
            bad[at] ^= 0x01;
            store.seed_for_test(&name("day.iepk"), &bad);
            let r = confirm_all(&store, &out, &recs);
            assert!(matches!(r, Err(_) | Ok(None)), "byte {at}");
            assert!(
                r.is_err(),
                "byte {at}: corruption is an error, not a quiet false"
            );
        }
        // Cut short at a record boundary or anywhere: no token either.
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let out = sealed(seal_default(&store, None, &st).unwrap());
        store.seed_for_test(&name("day.iepk"), &good[..good.len() - 5]);
        assert!(confirm_all(&store, &out, &recs).is_err());
    }

    #[test]
    fn a_different_valid_pack_in_place_of_the_sealed_one_gives_no_token() {
        let st = s();
        let recs = chain_of(3, 1, &st);
        let other = MemPackStore::default();
        journal_with(&other, &name("day.iej"), &recs[..2], &st);
        sealed(seal_default(&other, None, &st).unwrap());
        let swapped = other.contents(&name("day.iepk")).unwrap();
        let store = MemPackStore::default();
        journal_with(&store, &name("day.iej"), &recs, &st);
        let out = sealed(seal_default(&store, None, &st).unwrap());
        store.seed_for_test(&name("day.iepk"), &swapped);
        assert!(confirm_all(&store, &out, &recs).is_err());
    }
}
