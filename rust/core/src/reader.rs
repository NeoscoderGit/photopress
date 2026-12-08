//! `PackReader`: push parser and verifier of a sealed pack (PACK_FORMAT s4, s5; design D5).
//! Bytes are fed in any split; the reader checks the preamble, the chunk index, every chunk digest
//! before using its bytes, then per record: version, limits, signature (key looked up first),
//! chain, manifest, and finally each blob against the signed head. Nothing untrusted is allocated
//! beyond the declared-and-limit-checked sizes; memory is one chunk plus the item being parsed.
//!
//! Events are streamed as they verify. `Head` and `Blob` are verified but provisional: a record
//! counts only at `RecordComplete` (a blob of a record that later fails is never complete).

use crate::chain::{check_next, ChainLink, ChainStart};
use crate::hash::sha256;
use crate::headcodec::{decode_head, peek_head};
use crate::layout::decode_preamble;
use crate::manifest::{check_manifest_against_head, decode_manifest, ManifestDoc};
use crate::pack_error::PackError;
use crate::ports::{Compressor, TrustedVerifier};
use crate::resume::ResumeState;
use photopress_domain::pack::{check_version, hex_id};
use photopress_domain::{
    ErrorCode, PackPreamble, PackSettings, RecordHead, RecordId, Sha256Digest, PREAMBLE_LEN,
};

/// Largest slice `feed` accepts. Events of one call hold at most this many bytes of blobs plus
/// the one blob a call may complete, so memory stays bounded whatever the caller does.
pub const MAX_FEED: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedHead {
    /// Position of the record in the pack (0-based).
    pub index: usize,
    pub head: RecordHead,
    pub record_hash: Sha256Digest,
    pub manifest: ManifestDoc,
}

#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedBlob {
    pub record_id: [u8; 16],
    pub photo_id: u16,
    /// Layer index (0 = base).
    pub layer: u8,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for VerifiedBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedBlob")
            .field("photo_id", &self.photo_id)
            .field("layer", &self.layer)
            .field("len", &self.bytes.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReadEvent {
    Head(Box<VerifiedHead>),
    Blob(VerifiedBlob),
    /// Layer 0 of a multi-layer photo verified against its signed digest (D6, `base-layers`).
    /// Emitted right after that layer's `Blob` and before the record can complete. Provisional:
    /// a viewing copy only, never evidence, until `RecordComplete` for the same record. Single-layer
    /// photos get none (their layer 0 is the evidence itself). Carries the same verified
    /// `VerifiedBlob` (`layer == 0`), whose `Debug` shows lengths only.
    BaseAvailable(VerifiedBlob),
    /// Every layer of the record verified.
    RecordComplete {
        record_id: [u8; 16],
        record_hash: Sha256Digest,
    },
}

/// Result of one `feed`: events verified before any error, then the error (the reader stops).
#[derive(Debug, Default, PartialEq)]
pub struct Fed {
    pub events: Vec<ReadEvent>,
    pub error: Option<PackError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadReport {
    /// The whole pack arrived and verified.
    pub complete: bool,
    pub records_complete: u32,
    pub chain_start: ChainStart,
    pub bytes_consumed: u64,
    pub preamble: Option<PackPreamble>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Preamble,
    Index,
    Body,
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Summary,
    Base,
    Refine,
    End,
}

#[derive(Clone, Copy)]
struct Slot {
    rec: usize,
    photo: usize,
    layer: usize,
    len: u64,
}

enum Item {
    /// The next item is not chosen yet (section start or after an item).
    Idle,
    HeadLen,
    HeadSig {
        head_len: usize,
    },
    Manifest {
        len: usize,
    },
    Blob(Slot),
}

struct RecState {
    head: RecordHead,
    hash: Sha256Digest,
    remaining: usize,
}

type Cursor = (usize, usize, usize);

/// Next blob slot of `section` at or after `cur`: base = layer 0 of each photo, refinement =
/// layers >= 1, both in record then photo order.
fn next_slot(recs: &[RecState], section: Section, cur: &mut Cursor) -> Option<Slot> {
    let first = usize::from(section == Section::Refine);
    loop {
        let rec = recs.get(cur.0)?;
        let Some(ph) = rec.head.photos.get(cur.1) else {
            *cur = (cur.0 + 1, 0, first);
            continue;
        };
        let layer = cur.2.max(first);
        if (section == Section::Base && layer > 0) || layer >= ph.layers.len() {
            *cur = (cur.0, cur.1 + 1, first);
            continue;
        }
        let len = u64::from(ph.layers.get(layer)?.len);
        let slot = Slot {
            rec: cur.0,
            photo: cur.1,
            layer,
            len,
        };
        *cur = if section == Section::Base {
            (cur.0, cur.1 + 1, 0)
        } else {
            (cur.0, cur.1, layer + 1)
        };
        return Some(slot);
    }
}

pub struct PackReader<'a> {
    settings: PackSettings,
    verifier: &'a dyn TrustedVerifier,
    compressor: &'a dyn Compressor,
    expect_prev: Option<Sha256Digest>,
    failed: Option<PackError>,
    stage: Stage,
    /// Preamble, then chunk index bytes.
    buf: Vec<u8>,
    pre: Option<PackPreamble>,
    index: Vec<[u8; 32]>,
    chunk: Vec<u8>,
    chunk_no: u64,
    chunk_expect: usize,
    body_pos: u64,
    section: Section,
    item: Item,
    item_buf: Vec<u8>,
    cursor: Cursor,
    recs: Vec<RecState>,
    pending: Option<(RecordHead, Sha256Digest)>,
    last_hash: Option<Sha256Digest>,
    chain_start: ChainStart,
    complete: u32,
    bytes_in: u64,
    retained_layers: u64,
    /// Summary bytes consumed so far (for `checkpoint`), capped by `max_retained_head_bytes`.
    summary_raw: Vec<u8>,
    summary_overflow: bool,
    blobs_done: u64,
}

fn malformed(step: &'static str) -> PackError {
    PackError::new(ErrorCode::Malformed, step)
}

impl<'a> PackReader<'a> {
    /// `expect_prev`: the hash the first record must chain after (`None`: start unverified).
    pub fn new(
        settings: &PackSettings,
        verifier: &'a dyn TrustedVerifier,
        compressor: &'a dyn Compressor,
        expect_prev: Option<Sha256Digest>,
    ) -> Result<Self, PackError> {
        settings.validate()?;
        Ok(Self {
            settings: settings.clone(),
            verifier,
            compressor,
            expect_prev,
            failed: None,
            stage: Stage::Preamble,
            buf: Vec::new(),
            pre: None,
            index: Vec::new(),
            chunk: Vec::new(),
            chunk_no: 0,
            chunk_expect: 0,
            body_pos: 0,
            section: Section::Summary,
            item: Item::Idle,
            item_buf: Vec::new(),
            cursor: (0, 0, 0),
            recs: Vec::new(),
            pending: None,
            last_hash: None,
            chain_start: ChainStart::Unverified,
            complete: 0,
            bytes_in: 0,
            retained_layers: 0,
            summary_raw: Vec::new(),
            summary_overflow: false,
            blobs_done: 0,
        })
    }

    /// Feeds the next bytes of the pack, in order, in any split. Events verified before an error
    /// are returned with it; after an error the reader stays failed.
    pub fn feed(&mut self, data: &[u8]) -> Fed {
        let mut events = Vec::new();
        if data.len() > MAX_FEED {
            // Refused whole and not consumed; the reader is not poisoned, the caller may retry
            // with smaller slices.
            return Fed {
                events,
                error: Some(PackError::new(ErrorCode::OverSizeCap, "feed_size")),
            };
        }
        if let Some(e) = &self.failed {
            return Fed {
                events,
                error: Some(e.clone()),
            };
        }
        match self.feed_inner(data, &mut events) {
            Ok(()) => Fed {
                events,
                error: None,
            },
            Err(e) => {
                self.failed = Some(e.clone());
                Fed {
                    events,
                    error: Some(e),
                }
            }
        }
    }

    /// Ends the read. A pack that simply stopped early is not an error: `complete` is false and
    /// only the records reported complete are trustworthy.
    pub fn finish(self) -> Result<ReadReport, PackError> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        Ok(ReadReport {
            complete: self.stage == Stage::Done,
            records_complete: self.complete,
            chain_start: self.chain_start,
            bytes_consumed: self.bytes_in,
            preamble: self.pre,
        })
    }

    /// The head state at the last verified chunk boundary, for `resume`. `Ok(None)` before the
    /// first body chunk (nothing worth keeping: restart at byte 0). Bytes of a half-received
    /// chunk are not part of it: the sender continues from `ResumeState::offset`. Errors: a failed
    /// reader, or a summary larger than `max_retained_head_bytes` (`OverSizeCap`; reading goes on,
    /// only resumability is refused).
    pub fn checkpoint(&self) -> Result<Option<ResumeState>, PackError> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        let Some(pre) = self
            .pre
            .as_ref()
            .filter(|_| matches!(self.stage, Stage::Body | Stage::Done))
        else {
            return Ok(None);
        };
        if self.body_pos == 0 {
            return Ok(None);
        }
        if self.summary_overflow {
            return Err(PackError::new(ErrorCode::OverSizeCap, "resume_state"));
        }
        let start = pre.body_start().ok_or_else(|| malformed("resume_state"))?;
        let partial = match (&self.item, self.section) {
            (Item::Blob(_), Section::Base | Section::Refine) => self.item_buf.clone(),
            _ => Vec::new(),
        };
        let mut preamble = crate::layout::encode_preamble(pre).to_vec();
        preamble.truncate(PREAMBLE_LEN);
        Ok(Some(ResumeState {
            offset: start.saturating_add(self.body_pos),
            blobs_done: self.blobs_done,
            preamble,
            index: self.index.iter().flatten().copied().collect(),
            summary: self.summary_raw.clone(),
            partial,
        }))
    }

    /// Rebuilds a reader from a checkpoint. The index is checked against the preamble and the
    /// summary is re-verified (version, limits, signatures, chain, manifests) exactly as when it
    /// was first read; blob progress must land on the stated offset. Feed the pack from
    /// `state.offset()`. The caller passes the same `expect_prev` as for the first read.
    pub fn resume(
        settings: &PackSettings,
        verifier: &'a dyn TrustedVerifier,
        compressor: &'a dyn Compressor,
        expect_prev: Option<Sha256Digest>,
        state: &ResumeState,
    ) -> Result<Self, PackError> {
        let bad = || malformed("resume_state");
        let mut r = Self::new(settings, verifier, compressor, expect_prev)?;
        let pre = decode_preamble(&state.preamble, &r.settings)?;
        if sha256(&state.index) != pre.index_sha256 {
            return Err(PackError::new(ErrorCode::ChunkChecksum, "chunk_index"));
        }
        let count = pre.chunk_count().and_then(|n| usize::try_from(n).ok());
        if count.and_then(|n| n.checked_mul(32)) != Some(state.index.len()) {
            return Err(bad());
        }
        r.index = state.index.as_chunks::<32>().0.to_vec();
        let (size, body_len) = (u64::from(pre.chunk_size), pre.body_len);
        let start = pre.body_start().ok_or_else(bad)?;
        let summary_len = pre.summary_len;
        r.pre = Some(pre);
        r.stage = Stage::Body;
        if u64::try_from(state.summary.len()).map_or(true, |n| n > summary_len) {
            return Err(bad());
        }
        // Replay the summary; the events were delivered before the checkpoint.
        let mut sink = Vec::new();
        for piece in state.summary.chunks(MAX_FEED) {
            r.consume(piece, &mut sink)?;
            sink.clear();
        }
        r.consume(&[], &mut sink)?;
        r.skip_blobs(state.blobs_done)?;
        if !state.partial.is_empty() && matches!(r.section, Section::Summary | Section::End) {
            return Err(bad());
        }
        r.consume(&state.partial, &mut sink)?;
        if !sink.is_empty() {
            return Err(bad());
        }
        let pos = r.body_pos;
        let aligned = pos % size == 0 || pos == body_len;
        if pos > body_len || !aligned || start.checked_add(pos) != Some(state.offset) {
            return Err(bad());
        }
        if pos == 0 {
            return Err(bad());
        }
        r.chunk_no = pos.div_ceil(size);
        r.chunk_expect =
            usize::try_from(body_len.saturating_sub(r.chunk_no * size).min(size)).unwrap_or(0);
        if r.chunk_expect == 0 {
            r.stage = Stage::Done;
        }
        r.bytes_in = state.offset;
        Ok(r)
    }

    /// Fast-forwards over `n` already verified blobs (resume): positions and counters only.
    fn skip_blobs(&mut self, n: u64) -> Result<(), PackError> {
        for _ in 0..n {
            if matches!(self.section, Section::Summary | Section::End) {
                return Err(malformed("resume_state"));
            }
            let mut cur = self.cursor;
            let slot = next_slot(&self.recs, self.section, &mut cur)
                .ok_or_else(|| malformed("resume_state"))?;
            self.cursor = cur;
            self.body_pos = self.body_pos.saturating_add(slot.len);
            if self.body_pos > self.section_end() {
                return Err(malformed("resume_state"));
            }
            let rec = self
                .recs
                .get_mut(slot.rec)
                .ok_or_else(|| malformed("resume_state"))?;
            rec.remaining = rec.remaining.saturating_sub(1);
            if rec.remaining == 0 {
                self.complete += 1;
            }
            self.blobs_done += 1;
            while self.section != Section::End && self.body_pos == self.section_end() {
                self.leave_section()?;
            }
        }
        Ok(())
    }

    /// Bytes currently held in buffers (preamble/index, chunk, item), for memory tests.
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len() + self.chunk.len() + self.item_buf.len() + self.summary_raw.len()
    }

    fn feed_inner(&mut self, mut data: &[u8], ev: &mut Vec<ReadEvent>) -> Result<(), PackError> {
        while !data.is_empty() {
            let (have, want) = match self.stage {
                Stage::Preamble => (self.buf.len(), PREAMBLE_LEN),
                Stage::Index => (
                    self.buf.len(),
                    self.pre
                        .as_ref()
                        .and_then(|p| p.chunk_count())
                        .and_then(|n| usize::try_from(n).ok())
                        .map_or(0, |n| n * 32),
                ),
                Stage::Body => (self.chunk.len(), self.chunk_expect),
                Stage::Done => return Err(malformed("trailing_bytes")),
            };
            let take = want.saturating_sub(have).min(data.len());
            let (now, rest) = data.split_at(take);
            data = rest;
            self.bytes_in += u64::try_from(take).unwrap_or(0);
            match self.stage {
                Stage::Preamble => {
                    self.buf.extend_from_slice(now);
                    if self.buf.len() == PREAMBLE_LEN {
                        self.on_preamble()?;
                    }
                }
                Stage::Index => {
                    self.buf.extend_from_slice(now);
                    if self.buf.len() == want {
                        self.on_index()?;
                    }
                }
                Stage::Body => {
                    self.chunk.extend_from_slice(now);
                    if self.chunk.len() == want {
                        self.on_chunk(ev)?;
                    }
                }
                Stage::Done => {}
            }
        }
        Ok(())
    }

    fn on_preamble(&mut self) -> Result<(), PackError> {
        let pre = decode_preamble(&self.buf, &self.settings)?;
        self.buf.clear();
        let size = usize::try_from(pre.chunk_size).unwrap_or(usize::MAX);
        self.chunk_expect = usize::try_from(pre.body_len)
            .unwrap_or(usize::MAX)
            .min(size);
        if pre.body_len == 0 {
            if pre.record_count != 0 {
                return Err(malformed("record_count"));
            }
            self.stage = Stage::Done;
        } else {
            self.stage = Stage::Index;
        }
        self.pre = Some(pre);
        Ok(())
    }

    fn on_index(&mut self) -> Result<(), PackError> {
        let Some(pre) = &self.pre else {
            return Err(malformed("preamble"));
        };
        if sha256(&self.buf) != pre.index_sha256 {
            return Err(PackError::new(ErrorCode::ChunkChecksum, "chunk_index"));
        }
        self.index = self.buf.as_chunks::<32>().0.to_vec();
        self.buf = Vec::new();
        self.stage = Stage::Body;
        Ok(())
    }

    fn on_chunk(&mut self, ev: &mut Vec<ReadEvent>) -> Result<(), PackError> {
        let n = self.chunk_no;
        let expected = usize::try_from(n).ok().and_then(|i| self.index.get(i));
        if expected != Some(sha256(&self.chunk).as_bytes()) {
            return Err(PackError::new(ErrorCode::ChunkChecksum, "chunk").chunk(n));
        }
        let bytes = std::mem::take(&mut self.chunk);
        self.chunk_no += 1;
        let (size, body_len) = match &self.pre {
            Some(p) => (u64::from(p.chunk_size), p.body_len),
            None => return Err(malformed("preamble")),
        };
        let done = self.chunk_no.saturating_mul(size);
        self.chunk_expect = usize::try_from(body_len.saturating_sub(done).min(size)).unwrap_or(0);
        self.consume(&bytes, ev)?;
        if self.chunk_expect == 0 {
            self.stage = Stage::Done;
        }
        Ok(())
    }

    fn section_end(&self) -> u64 {
        let Some(p) = &self.pre else { return 0 };
        match self.section {
            Section::Summary => p.summary_len,
            Section::Base => p.summary_len + p.base_len,
            Section::Refine | Section::End => p.body_len,
        }
    }

    fn leave_section(&mut self) -> Result<(), PackError> {
        match self.section {
            Section::Summary => {
                let Some(pre) = &self.pre else {
                    return Err(malformed("preamble"));
                };
                let count_ok = u32::try_from(self.recs.len()) == Ok(pre.record_count);
                let last_ok = self
                    .recs
                    .last()
                    .is_none_or(|r| r.hash == pre.last_record_hash);
                if !count_ok || !last_ok || self.pending.is_some() {
                    let step = if count_ok {
                        "last_record_hash"
                    } else {
                        "record_count"
                    };
                    return Err(malformed(step));
                }
                self.section = Section::Base;
                self.cursor = (0, 0, 0);
            }
            Section::Base | Section::Refine => {
                let mut probe = self.cursor;
                if next_slot(&self.recs, self.section, &mut probe).is_some() {
                    return Err(malformed("section_lengths"));
                }
                if self.section == Section::Base {
                    self.section = Section::Refine;
                    self.cursor = (0, 0, 1);
                } else {
                    self.section = Section::End;
                }
            }
            Section::End => {}
        }
        Ok(())
    }

    fn consume(&mut self, mut rest: &[u8], ev: &mut Vec<ReadEvent>) -> Result<(), PackError> {
        loop {
            while self.section != Section::End
                && self.body_pos == self.section_end()
                && matches!(self.item, Item::Idle)
            {
                self.leave_section()?;
            }
            if rest.is_empty() {
                return Ok(());
            }
            if self.section == Section::End {
                return Err(malformed("section_lengths"));
            }
            if matches!(self.item, Item::Idle) {
                self.item = if self.section == Section::Summary {
                    Item::HeadLen
                } else {
                    let mut cur = self.cursor;
                    let slot = next_slot(&self.recs, self.section, &mut cur)
                        .ok_or_else(|| malformed("section_lengths"))?;
                    self.cursor = cur;
                    Item::Blob(slot)
                };
            }
            let need = match &self.item {
                Item::HeadLen => 2,
                Item::HeadSig { head_len } => head_len + 64,
                Item::Manifest { len } => *len,
                Item::Blob(s) => usize::try_from(s.len).map_err(|_| malformed("blob_len"))?,
                Item::Idle => 0,
            };
            let left = need.saturating_sub(self.item_buf.len());
            let section_left = self.section_end().saturating_sub(self.body_pos);
            if u64::try_from(left).unwrap_or(u64::MAX) > section_left {
                return Err(malformed("section_len"));
            }
            let (now, tail) = rest.split_at(left.min(rest.len()));
            rest = tail;
            if self.section == Section::Summary {
                self.retain_summary(now);
            }
            self.item_buf.extend_from_slice(now);
            self.body_pos += u64::try_from(now.len()).unwrap_or(0);
            if self.item_buf.len() == need {
                self.finish_item(ev)?;
            }
        }
    }

    fn retain_summary(&mut self, now: &[u8]) {
        let cap = usize::try_from(self.settings.max_retained_head_bytes).unwrap_or(usize::MAX);
        if self.summary_overflow || self.summary_raw.len().saturating_add(now.len()) > cap {
            self.summary_overflow = true;
            self.summary_raw = Vec::new();
        } else {
            self.summary_raw.extend_from_slice(now);
        }
    }

    fn finish_item(&mut self, ev: &mut Vec<ReadEvent>) -> Result<(), PackError> {
        let bytes = std::mem::take(&mut self.item_buf);
        match std::mem::replace(&mut self.item, Item::Idle) {
            Item::HeadLen => {
                let hl = bytes
                    .get(..2)
                    .and_then(|b| <[u8; 2]>::try_from(b).ok())
                    .map(u16::from_le_bytes)
                    .map(usize::from)
                    .ok_or_else(|| malformed("head_len"))?;
                if hl == 0 {
                    return Err(malformed("head_len"));
                }
                if u32::try_from(hl).map_or(true, |n| n > self.settings.max_head_bytes) {
                    return Err(PackError::new(ErrorCode::OverSizeCap, "head_len"));
                }
                self.item = Item::HeadSig { head_len: hl };
            }
            Item::HeadSig { head_len } => {
                let (head, sig) = bytes
                    .split_at_checked(head_len)
                    .ok_or_else(|| malformed("head"))?;
                let len = self.on_head(head, sig)?;
                self.item = Item::Manifest { len };
            }
            Item::Manifest { .. } => self.on_manifest(&bytes, ev)?,
            Item::Blob(slot) => self.on_blob(slot, bytes, ev)?,
            Item::Idle => {}
        }
        Ok(())
    }

    /// Steps 1, 2, 4, 5 of PACK_FORMAT s5 for one head; returns the manifest length to read next.
    fn on_head(&mut self, head_bytes: &[u8], sig: &[u8]) -> Result<usize, PackError> {
        let peek = peek_head(head_bytes)
            .map_err(|_| PackError::new(ErrorCode::BadSignature, "head_key"))?;
        let id = peek.record_id;
        let rec = |e: PackError| e.record(id);
        check_version(peek.version, "head.v").map_err(|e| rec(e.into()))?;
        if peek.manifest_len > u64::from(self.settings.max_manifest_bytes) {
            return Err(rec(PackError::new(ErrorCode::OverSizeCap, "manifest_len")));
        }
        if u32::try_from(self.recs.len()).map_or(true, |n| n >= self.pre_record_count()) {
            return Err(rec(malformed("record_count")));
        }
        let rid = RecordId::new(hex_id(&id)).map_err(|e| rec(e.into()))?;
        self.verifier
            .verify_head(&peek.key_id, &peek.device_id, &rid, head_bytes, sig)
            .map_err(|e| rec(PackError::new(e.code(), "head_signature")))?;
        let head = decode_head(head_bytes, &self.settings).map_err(|e| rec(e.into()))?;
        if head.record_id != id || head.key_id != peek.key_id {
            return Err(rec(malformed("head_ids")));
        }
        // Bound what verified heads keep alive while the blobs are still to come.
        let layers: usize = head.photos.iter().map(|p| p.layers.len()).sum();
        self.retained_layers = self
            .retained_layers
            .saturating_add(u64::try_from(layers).unwrap_or(u64::MAX));
        if self.retained_layers > u64::from(self.settings.max_retained_layers) {
            return Err(rec(PackError::new(
                ErrorCode::OverSizeCap,
                "retained_layers",
            )));
        }
        let link = ChainLink::from_head(&head, head_bytes);
        let index = self.recs.len();
        if self.recs.iter().any(|r| r.head.record_id == id) {
            return Err(rec(PackError::new(ErrorCode::ChainBroken, "record_repeat")));
        }
        let start = check_next(
            index,
            &link,
            self.last_hash.as_ref(),
            self.expect_prev.as_ref(),
        )
        .map_err(|e| rec(PackError::new(e.code(), "chain")))?;
        if index == 0 {
            self.chain_start = start;
        }
        let len = usize::try_from(head.manifest_len).map_err(|_| rec(malformed("manifest_len")))?;
        self.pending = Some((head, link.record_hash));
        Ok(len)
    }

    fn pre_record_count(&self) -> u32 {
        self.pre.as_ref().map_or(0, |p| p.record_count)
    }

    /// Step 6, manifest part: digest, then decompress under the limit, decode, cross-check.
    fn on_manifest(&mut self, bytes: &[u8], ev: &mut Vec<ReadEvent>) -> Result<(), PackError> {
        let (head, hash) = self
            .pending
            .take()
            .ok_or_else(|| malformed("manifest_order"))?;
        let id = head.record_id;
        let rec = |e: PackError| e.record(id);
        if sha256(bytes) != head.manifest_sha256 {
            return Err(rec(PackError::new(
                ErrorCode::BadSignature,
                "manifest_digest",
            )));
        }
        let max = usize::try_from(self.settings.max_manifest_bytes).unwrap_or(usize::MAX);
        let raw = self
            .compressor
            .decompress(bytes, max)
            .map_err(|_| rec(malformed("manifest_decompress")))?;
        let doc = decode_manifest(&raw, self.settings.max_photos).map_err(|e| rec(e.into()))?;
        check_manifest_against_head(&doc, &head).map_err(|e| rec(e.into()))?;
        let remaining = head.photos.iter().map(|p| p.layers.len()).sum();
        self.recs.push(RecState {
            head: head.clone(),
            hash: hash.clone(),
            remaining,
        });
        self.last_hash = Some(hash.clone());
        ev.push(ReadEvent::Head(Box::new(VerifiedHead {
            index: self.recs.len() - 1,
            head,
            record_hash: hash,
            manifest: doc,
        })));
        Ok(())
    }

    /// Step 6, blob part: the blob against the signed layer digest.
    fn on_blob(
        &mut self,
        slot: Slot,
        bytes: Vec<u8>,
        ev: &mut Vec<ReadEvent>,
    ) -> Result<(), PackError> {
        let rec = self
            .recs
            .get_mut(slot.rec)
            .ok_or_else(|| malformed("blob_slot"))?;
        let ph = rec
            .head
            .photos
            .get(slot.photo)
            .ok_or_else(|| malformed("blob_slot"))?;
        let layer = ph
            .layers
            .get(slot.layer)
            .ok_or_else(|| malformed("blob_slot"))?;
        let (id, photo_id) = (rec.head.record_id, ph.photo_id);
        if sha256(&bytes) != layer.sha256 {
            return Err(PackError::new(ErrorCode::BadSignature, "blob_digest")
                .record(id)
                .photo(photo_id));
        }
        let layer_idx = u8::try_from(slot.layer).map_err(|_| malformed("layer"))?;
        let base_copy = (slot.layer == 0 && ph.layers.len() > 1).then(|| bytes.clone());
        ev.push(ReadEvent::Blob(VerifiedBlob {
            record_id: id,
            photo_id,
            layer: layer_idx,
            bytes,
        }));
        if let Some(bytes) = base_copy {
            ev.push(ReadEvent::BaseAvailable(VerifiedBlob {
                record_id: id,
                photo_id,
                layer: 0,
                bytes,
            }));
        }
        rec.remaining = rec.remaining.saturating_sub(1);
        self.blobs_done += 1;
        if rec.remaining == 0 {
            self.complete += 1;
            ev.push(ReadEvent::RecordComplete {
                record_id: id,
                record_hash: rec.hash.clone(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::GENESIS_PREV;
    use crate::hash::sha256;
    use crate::headcodec::encode_head;
    use crate::layout::{decode_preamble, encode_preamble};
    use crate::ports::testing::{FakeSigner64, FakeTrustedVerifier, MemPackStore, StubCompressor};
    use crate::ports::{Compressor, Signer};
    use crate::round2::BuiltRecord;
    use crate::seal::{seal, SealOutcome, SealParams};
    use crate::testutil::*;
    use photopress_domain::{Assembly, LayerRef, PackSettings, PhotoEntry};

    fn s() -> PackSettings {
        PackSettings::default()
    }

    // ----- helpers -------------------------------------------------------------------------

    /// A record's parts, assemblable into a pack independently of `seal`.
    #[derive(Clone)]
    struct Part {
        head: RecordHead,
        head_bytes: Vec<u8>,
        sig: Vec<u8>,
        manifest_z: Vec<u8>,
        blobs: Vec<Vec<u8>>,
    }

    fn part(rec: &BuiltRecord, blobs: &[Vec<u8>]) -> Part {
        Part {
            head: rec.head.clone(),
            head_bytes: rec.head_bytes.clone(),
            sig: rec.sig.to_vec(),
            manifest_z: rec.manifest_z.clone(),
            blobs: blobs.to_vec(),
        }
    }

    fn resign(p: &mut Part, head: RecordHead) {
        p.head_bytes = encode_head(&head);
        p.sig = FakeSigner64 { key_id: KEY_ID }.sign(&p.head_bytes).unwrap();
        p.head = head;
    }

    fn resign_bytes(p: &mut Part, bytes: Vec<u8>) {
        p.sig = FakeSigner64 { key_id: KEY_ID }.sign(&bytes).unwrap();
        p.head_bytes = bytes;
    }

    /// Independent pack assembler: summary, base, refinement, index, preamble.
    fn assemble(
        parts: &[Part],
        st: &PackSettings,
        tweak: impl FnOnce(&mut PackPreamble),
    ) -> Vec<u8> {
        let mut summary = vec![];
        let mut base = vec![];
        let mut refine = vec![];
        for p in parts {
            summary.extend(u16::try_from(p.head_bytes.len()).unwrap().to_le_bytes());
            summary.extend(&p.head_bytes);
            summary.extend(&p.sig);
            summary.extend(&p.manifest_z);
            let mut flat = p.blobs.iter();
            for ph in &p.head.photos {
                for i in 0..ph.layers.len() {
                    let b = flat.next().unwrap();
                    if i == 0 {
                        base.extend(b);
                    } else {
                        refine.extend(b);
                    }
                }
            }
        }
        let body: Vec<u8> = [summary.clone(), base.clone(), refine.clone()].concat();
        let c = usize::try_from(st.chunk_size).unwrap();
        let index: Vec<u8> = body
            .chunks(c)
            .flat_map(|ch| sha256(ch).as_bytes().to_vec())
            .collect();
        let last = parts.last().map_or(GENESIS_PREV, |p| sha256(&p.head_bytes));
        let mut pre = PackPreamble {
            format_version: 1,
            flags: 0,
            pack_id: [0x42; 16],
            chunk_size: st.chunk_size,
            record_count: u32::try_from(parts.len()).unwrap(),
            body_len: u64::try_from(body.len()).unwrap(),
            summary_len: u64::try_from(summary.len()).unwrap(),
            base_len: u64::try_from(base.len()).unwrap(),
            refine_len: u64::try_from(refine.len()).unwrap(),
            index_sha256: sha256(&index),
            last_record_hash: last,
        };
        tweak(&mut pre);
        [encode_preamble(&pre).to_vec(), index, body].concat()
    }

    fn seal_pack(recs: &[(BuiltRecord, Vec<Vec<u8>>)], st: &PackSettings) -> Vec<u8> {
        let store = MemPackStore::default();
        journal_with(&store, &name("d.iej"), recs, st);
        let (j, p) = (name("d.iej"), name("d.iepk"));
        let out = seal(
            &store,
            &SealParams {
                journal: &j,
                pack: &p,
                pack_id: [0x42; 16],
                settings: st,
                accept_torn_at: None,
            },
        )
        .unwrap();
        assert!(matches!(out, SealOutcome::Sealed(_)));
        store.contents(&p).unwrap()
    }

    fn parts_of(recs: &[(BuiltRecord, Vec<Vec<u8>>)]) -> Vec<Part> {
        recs.iter().map(|(r, b)| part(r, b)).collect()
    }

    fn read_with(
        bytes: &[u8],
        piece: usize,
        st: &PackSettings,
        expect: Option<Sha256Digest>,
    ) -> (Vec<ReadEvent>, Option<PackError>, Option<ReadReport>) {
        let v = verifier();
        let mut r = PackReader::new(st, &v, &StubCompressor, expect).unwrap();
        let mut events = vec![];
        for ch in bytes.chunks(piece.clamp(1, MAX_FEED)) {
            let f = r.feed(ch);
            events.extend(f.events);
            if let Some(e) = f.error {
                return (events, Some(e), None);
            }
        }
        let rep = r.finish().ok();
        (events, None, rep)
    }

    fn read_all(bytes: &[u8], st: &PackSettings) -> (Vec<ReadEvent>, Option<PackError>) {
        let (e, err, _) = read_with(bytes, usize::MAX, st, None);
        (e, err)
    }

    fn heads(events: &[ReadEvent]) -> Vec<[u8; 16]> {
        events
            .iter()
            .filter_map(|e| match e {
                ReadEvent::Head(h) => Some(h.head.record_id),
                _ => None,
            })
            .collect()
    }

    fn completes(events: &[ReadEvent]) -> Vec<[u8; 16]> {
        events
            .iter()
            .filter_map(|e| match e {
                ReadEvent::RecordComplete { record_id, .. } => Some(*record_id),
                _ => None,
            })
            .collect()
    }

    fn blobs_of(events: &[ReadEvent]) -> Vec<&VerifiedBlob> {
        events
            .iter()
            .filter_map(|e| match e {
                ReadEvent::Blob(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    fn code(e: &Option<PackError>) -> ErrorCode {
        e.as_ref().unwrap().code()
    }

    fn body_start(bytes: &[u8], st: &PackSettings) -> usize {
        let pre = decode_preamble(&bytes[..128], st).unwrap();
        usize::try_from(pre.body_start().unwrap()).unwrap()
    }

    // ----- tests ---------------------------------------------------------------------------

    #[test]
    fn valid_pack_yields_every_record_complete_and_verified() {
        let st = s();
        let recs = chain_of(3, 4, &st);
        let pack = seal_pack(&recs, &st);
        let (events, err, rep) = read_with(&pack, usize::MAX, &st, Some(GENESIS_PREV));
        assert!(err.is_none(), "{err:?}");
        assert_eq!(heads(&events), vec![[1; 16], [2; 16], [3; 16]]);
        assert_eq!(completes(&events), vec![[1; 16], [2; 16], [3; 16]]);
        let rep = rep.unwrap();
        assert!(rep.complete);
        assert_eq!(rep.records_complete, 3);
        assert_eq!(rep.chain_start, ChainStart::Verified);
        assert_eq!(rep.bytes_consumed, u64::try_from(pack.len()).unwrap());
        // Blobs are exactly the inputs, in record then photo order.
        let want: Vec<&Vec<u8>> = recs.iter().flat_map(|(_, b)| b.iter()).collect();
        let got = blobs_of(&events);
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want) {
            assert_eq!(&g.bytes, w);
            assert_eq!(g.layer, 0);
        }
        // Manifest decoded with every field of photo 0.
        let ReadEvent::Head(h) = &events[0] else {
            panic!()
        };
        assert_eq!(h.manifest.photos[0].meta, meta(1_000, true));
        assert_eq!(h.record_hash, recs[0].0.record_hash);
        // Unset expect_prev: the start is reported unverified.
        let (_, _, rep) = read_with(&pack, usize::MAX, &st, None);
        assert_eq!(rep.unwrap().chain_start, ChainStart::Unverified);
    }

    #[test]
    fn summaries_precede_every_blob() {
        let st = s();
        let pack = seal_pack(&chain_of(3, 4, &st), &st);
        let (events, _) = read_all(&pack, &st);
        let first_blob = events
            .iter()
            .position(|e| matches!(e, ReadEvent::Blob(_)))
            .unwrap();
        let last_head = events
            .iter()
            .rposition(|e| matches!(e, ReadEvent::Head(_)))
            .unwrap();
        assert!(last_head < first_blob);
    }

    #[test]
    fn any_split_of_the_input_gives_identical_events() {
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let pack = seal_pack(&chain_of(3, 3, &st), &st);
        let (whole, e, _) = read_with(&pack, usize::MAX, &st, None);
        assert!(e.is_none());
        for piece in [1usize, 2, 7, 100, 4095, 4096, 4097, 10_000] {
            let (ev, e, rep) = read_with(&pack, piece, &st, None);
            assert!(e.is_none(), "piece {piece}: {e:?}");
            assert_eq!(ev, whole, "piece {piece}");
            assert!(rep.unwrap().complete);
        }
    }

    #[test]
    fn two_layer_pack_yields_base_before_refinement_and_completes_at_the_last_layer() {
        let st = s();
        let photos: Vec<(Vec<u8>, Vec<u8>)> =
            (0..2u8).map(|i| (blob(i, 300), blob(i + 9, 800))).collect();
        let (r1, b1) = build_two_layer(1, &GENESIS_PREV, &photos, &st);
        let (r2, b2) = build_two_layer(2, &r1.record_hash, &photos, &st);
        let pack = seal_pack(&[(r1, b1), (r2, b2)], &st);
        let (events, err) = read_all(&pack, &st);
        assert!(err.is_none());
        let layers: Vec<u8> = blobs_of(&events).iter().map(|b| b.layer).collect();
        assert_eq!(layers, [0, 0, 0, 0, 1, 1, 1, 1]);
        let first_complete = events
            .iter()
            .position(|e| matches!(e, ReadEvent::RecordComplete { .. }))
            .unwrap();
        let last_layer1 = events
            .iter()
            .rposition(|e| matches!(e, ReadEvent::Blob(b) if b.layer == 1))
            .unwrap();
        assert!(
            first_complete > last_layer1 - 3,
            "completes only once its layer 1 arrived"
        );
        assert_eq!(completes(&events).len(), 2);
    }

    fn bases_of(events: &[ReadEvent]) -> Vec<&VerifiedBlob> {
        events
            .iter()
            .filter_map(|e| match e {
                ReadEvent::BaseAvailable(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    type PhotoLayers = Vec<(Vec<u8>, Vec<u8>)>;

    fn two_layer_pack(st: &PackSettings) -> (Vec<u8>, PhotoLayers) {
        let photos: Vec<(Vec<u8>, Vec<u8>)> =
            (0..3u8).map(|i| (blob(i, 300), blob(i + 9, 800))).collect();
        let (r1, b1) = build_two_layer(1, &GENESIS_PREV, &photos, st);
        let (r2, b2) = build_two_layer(2, &r1.record_hash, &photos, st);
        (seal_pack(&[(r1, b1), (r2, b2)], st), photos)
    }

    #[test]
    fn base_available_follows_each_verified_base_blob_before_any_refinement() {
        let st = s();
        let (pack, photos) = two_layer_pack(&st);
        let (events, err) = read_all(&pack, &st);
        assert!(err.is_none());
        let bases = bases_of(&events);
        assert_eq!(bases.len(), 6, "one per photo, two records of three");
        for (i, b) in bases.iter().enumerate() {
            assert_eq!(b.layer, 0);
            assert_eq!(b.bytes, photos[i % 3].0);
        }
        // Each BaseAvailable directly follows the Blob it announces (same bytes).
        for (i, e) in events.iter().enumerate() {
            if let ReadEvent::BaseAvailable(b) = e {
                let prev = &events[i - 1];
                assert!(matches!(prev, ReadEvent::Blob(p) if p == b), "event {i}");
            }
        }
        let last_base = events
            .iter()
            .rposition(|e| matches!(e, ReadEvent::BaseAvailable(_)))
            .unwrap();
        let first_refine = events
            .iter()
            .position(|e| matches!(e, ReadEvent::Blob(b) if b.layer == 1))
            .unwrap();
        let first_complete = events
            .iter()
            .position(|e| matches!(e, ReadEvent::RecordComplete { .. }))
            .unwrap();
        assert!(last_base < first_refine && first_refine < first_complete);
        assert_eq!(completes(&events).len(), 2);
    }

    #[test]
    fn cut_after_the_base_section_gives_base_available_for_all_and_no_record_complete() {
        // A chunk is trusted only whole, so the stream is cut at the first chunk boundary at or
        // after the end of the base section (what a transfer that stopped there delivers).
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let photos: Vec<(Vec<u8>, Vec<u8>)> = (0..2u8)
            .map(|i| (blob(i, 600), blob(i + 9, 6000)))
            .collect();
        let (r1, b1) = build_two_layer(1, &GENESIS_PREV, &photos, &st);
        let (r2, b2) = build_two_layer(2, &r1.record_hash, &photos, &st);
        let pack = seal_pack(&[(r1, b1), (r2, b2)], &st);
        let pre = decode_preamble(&pack[..128], &st).unwrap();
        let chunk = u64::from(st.chunk_size);
        let base_end = pre.summary_len + pre.base_len;
        let rounded = base_end.div_ceil(chunk) * chunk;
        assert!(rounded < pre.body_len, "refinement continues past the cut");
        let cut = usize::try_from(pre.body_start().unwrap() + rounded).unwrap();
        let (ev, err, rep) = read_with(&pack[..cut], usize::MAX, &st, None);
        assert!(err.is_none(), "{err:?}");
        assert!(!rep.unwrap().complete);
        assert_eq!(bases_of(&ev).len(), 4, "every photo of both records");
        assert!(completes(&ev).is_empty());
        assert!(blobs_of(&ev).iter().all(|b| b.layer == 0));
    }

    #[test]
    fn base_available_is_identical_for_any_split_of_the_input() {
        let st = s();
        let (pack, _) = two_layer_pack(&st);
        let (whole, _) = read_all(&pack, &st);
        for piece in [1usize, 7, 333, 4096] {
            let (ev, err, _) = read_with(&pack, piece, &st, None);
            assert!(err.is_none());
            assert_eq!(ev, whole, "piece {piece}");
        }
    }

    #[test]
    fn tampered_base_emits_no_base_available_and_the_record_is_rejected() {
        let st = s();
        let photos: Vec<(Vec<u8>, Vec<u8>)> =
            (0..2u8).map(|i| (blob(i, 300), blob(i + 9, 800))).collect();
        let (r1, b1) = build_two_layer(1, &GENESIS_PREV, &photos, &st);
        let mut parts = parts_of(&[(r1, b1)]);
        parts[0].blobs[2][5] ^= 1; // layer 0 of photo 1
        let (ev, err) = read_all(&assemble(&parts, &st, |_| {}), &st);
        let e = err.unwrap();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        assert_eq!((e.record_id, e.photo_id), (Some([1; 16]), Some(1)));
        // Photo 0's base verified before the bad one; the tampered base never surfaces.
        let bases = bases_of(&ev);
        assert_eq!(bases.len(), 1);
        assert_eq!(bases[0].photo_id, 0);
        assert!(completes(&ev).is_empty());
    }

    #[test]
    fn single_layer_photos_emit_no_base_available() {
        let st = s();
        let recs = chain_of(2, 3, &st);
        let (events, err) = read_all(&seal_pack(&recs, &st), &st);
        assert!(err.is_none());
        assert!(bases_of(&events).is_empty());
        assert_eq!(completes(&events).len(), 2);
    }

    #[test]
    fn base_available_debug_shows_length_only() {
        let st = s();
        let (pack, _) = two_layer_pack(&st);
        let (events, _) = read_all(&pack, &st);
        let ev = events
            .iter()
            .find(|e| matches!(e, ReadEvent::BaseAvailable(_)))
            .unwrap();
        let text = format!("{ev:?}");
        assert!(text.contains("len: 300"), "{text}");
        assert!(!text.contains("bytes"), "{text}");
    }

    #[test]
    fn truncated_pack_yields_only_complete_records_at_every_cut() {
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let photos: Vec<(Vec<u8>, Vec<u8>)> = (0..2u8)
            .map(|i| (blob(i, 600), blob(i + 9, 6000)))
            .collect();
        let (r1, b1) = build_two_layer(1, &GENESIS_PREV, &photos, &st);
        let (r2, b2) = build_two_layer(2, &r1.record_hash, &photos, &st);
        let pack = seal_pack(&[(r1, b1), (r2, b2)], &st);
        let (full, _) = read_all(&pack, &st);
        let mut seen_one = false;
        for cut in 0..pack.len() {
            let (ev, err, rep) = read_with(&pack[..cut], usize::MAX, &st, None);
            assert!(err.is_none(), "cut {cut}: {err:?}");
            assert!(!rep.unwrap().complete);
            // Events are a prefix of the full event stream; completes are whole records only.
            assert!(full.starts_with(&ev), "cut {cut}");
            let done = completes(&ev);
            assert!(done.len() < 2);
            seen_one |= done.len() == 1;
        }
        assert!(
            seen_one,
            "a cut inside refinement still yields the earlier record"
        );
    }

    #[test]
    fn corrupt_chunk_five_is_named_and_nothing_after_it_is_trusted() {
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let mut recs: Vec<(BuiltRecord, Vec<Vec<u8>>)> = vec![];
        let mut prev = GENESIS_PREV;
        for i in 0..3u8 {
            let blobs: Vec<Vec<u8>> = (0..4u8)
                .map(|j| blob(i * 4 + j, 5000 + 700 * usize::from(j)))
                .collect();
            let (r, b) = build(i + 1, &prev, &blobs, &st);
            prev = r.record_hash.clone();
            recs.push((r, b));
        }
        let pack = seal_pack(&recs, &st);
        let pre = decode_preamble(&pack[..128], &st).unwrap();
        let start = body_start(&pack, &st);
        let chunks = usize::try_from(pre.chunk_count().unwrap()).unwrap();
        assert!(chunks > 6, "fixture must span several chunks, has {chunks}");
        let (clean, _) = read_all(&pack, &st);
        let mut m = pack.clone();
        m[start + 5 * 4096 + 10] ^= 0x01;
        let (ev, err) = read_all(&m, &st);
        assert_eq!(code(&err), ErrorCode::ChunkChecksum);
        assert_eq!(err.as_ref().unwrap().chunk, Some(5));
        assert!(clean.starts_with(&ev));
        // No blob that lies in or after chunk 5 was yielded.
        let sum = usize::try_from(pre.summary_len).unwrap();
        let mut pos = sum;
        let mut allowed = 0;
        for (_, b) in &recs {
            for x in b {
                pos += x.len();
                if pos <= 5 * 4096 {
                    allowed += 1;
                }
            }
        }
        assert_eq!(blobs_of(&ev).len(), allowed);
        // Every byte of the body names its own chunk.
        for i in (0..pre.body_len)
            .step_by(97)
            .map(|i| usize::try_from(i).unwrap())
        {
            let mut m = pack.clone();
            m[start + i] ^= 0x80;
            let (_, err) = read_all(&m, &st);
            assert_eq!(code(&err), ErrorCode::ChunkChecksum, "byte {i}");
            assert_eq!(err.unwrap().chunk, Some(u64::try_from(i / 4096).unwrap()));
        }
    }

    #[test]
    fn altered_index_is_a_checksum_failure_before_any_body_byte() {
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let pack = seal_pack(&chain_of(2, 3, &st), &st);
        let start = body_start(&pack, &st);
        for i in 128..start {
            let mut m = pack.clone();
            m[i] ^= 0x01;
            let (ev, err) = read_all(&m, &st);
            assert_eq!(code(&err), ErrorCode::ChunkChecksum, "index byte {i}");
            assert!(ev.is_empty());
        }
    }

    #[test]
    fn preamble_failures_use_stable_codes_and_never_panic() {
        let st = s();
        let pack = seal_pack(&chain_of(2, 2, &st), &st);
        let mut v2 = pack.clone();
        v2[4] = 2;
        let (ev, err) = read_all(&v2, &st);
        assert_eq!(code(&err), ErrorCode::UnsupportedVersion);
        assert!(ev.is_empty());
        let mut magic = pack.clone();
        magic[0] = b'Z';
        assert_eq!(code(&read_all(&magic, &st).1), ErrorCode::Malformed);
        for i in 0..128 {
            for bit in 0..8u8 {
                let mut m = pack.clone();
                m[i] ^= 1 << bit;
                let (_, err, _) = read_with(&m, 1000, &st, None);
                // Everything but pack_id (bytes 8..24, not authenticated) is cross-checked; the
                // chunk_size (24..28) only matters once the body spans chunks (next block).
                if !(8..28).contains(&i) {
                    assert!(err.is_some(), "byte {i} bit {bit} went unnoticed");
                }
            }
        }
        let multi = PackSettings {
            chunk_size: 4096,
            ..st.clone()
        };
        let big: Vec<Vec<u8>> = (0..3u8).map(|j| blob(j, 5000)).collect();
        let (r, b) = build(1, &GENESIS_PREV, &big, &multi);
        let multi_pack = seal_pack(&[(r, b)], &multi);
        for i in 24..28 {
            let mut m = multi_pack.clone();
            m[i] ^= 1;
            assert!(read_all(&m, &multi).1.is_some(), "chunk_size byte {i}");
        }
        let few = PackSettings {
            max_records: 1,
            ..st.clone()
        };
        assert_eq!(code(&read_all(&pack, &few).1), ErrorCode::OverSizeCap);
        let small = PackSettings {
            max_pack_bytes: 50,
            ..st
        };
        assert_eq!(code(&read_all(&pack, &small).1), ErrorCode::OverSizeCap);
    }

    #[test]
    fn lying_section_lengths_and_counts_are_malformed() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let parts = parts_of(&recs);
        let ok = assemble(&parts, &st, |_| {});
        assert!(read_all(&ok, &st).1.is_none());
        type Tweak = Box<dyn FnOnce(&mut PackPreamble)>;
        let cases: Vec<(&str, Tweak)> = vec![
            (
                "summary+1/base-1",
                Box::new(|p: &mut PackPreamble| {
                    p.summary_len += 1;
                    p.base_len -= 1;
                }),
            ),
            (
                "summary-1/base+1",
                Box::new(|p: &mut PackPreamble| {
                    p.summary_len -= 1;
                    p.base_len += 1;
                }),
            ),
            (
                "refine+1/base-1",
                Box::new(|p: &mut PackPreamble| {
                    p.refine_len += 1;
                    p.base_len -= 1;
                }),
            ),
            (
                "record_count+1",
                Box::new(|p: &mut PackPreamble| p.record_count += 1),
            ),
            (
                "record_count-1",
                Box::new(|p: &mut PackPreamble| p.record_count -= 1),
            ),
            (
                "last_record_hash",
                Box::new(|p: &mut PackPreamble| {
                    p.last_record_hash = Sha256Digest::from_array([1; 32])
                }),
            ),
        ];
        for (label, f) in cases {
            let bytes = assemble(&parts, &st, f);
            let (_, err) = read_all(&bytes, &st);
            assert_eq!(code(&err), ErrorCode::Malformed, "{label}");
        }
        // Bytes after the declared end.
        let mut extra = ok.clone();
        extra.push(0);
        assert_eq!(code(&read_all(&extra, &st).1), ErrorCode::Malformed);
    }

    #[test]
    fn altered_head_is_a_bad_signature_never_a_record() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let base = parts_of(&recs);
        for i in 0..base[0].head_bytes.len() {
            let mut parts = base.clone();
            parts[0].head_bytes[i] ^= 0x01; // signature kept, index recomputed by the assembler
            let bytes = assemble(&parts, &st, |_| {});
            let (ev, err) = read_all(&bytes, &st);
            let c = code(&err);
            assert!(
                matches!(
                    c,
                    ErrorCode::BadSignature
                        | ErrorCode::UnsupportedVersion
                        | ErrorCode::OverSizeCap
                ),
                "byte {i}: {c}"
            );
            assert!(heads(&ev).is_empty(), "byte {i}");
        }
        // Signature byte flipped.
        for i in 0..64 {
            let mut parts = base.clone();
            parts[0].sig[i] ^= 0x01;
            let (ev, err) = read_all(&assemble(&parts, &st, |_| {}), &st);
            assert_eq!(code(&err), ErrorCode::BadSignature);
            assert!(ev.is_empty());
        }
    }

    #[test]
    fn unknown_key_is_bad_signature_and_not_yielded() {
        let st = s();
        let bytes = seal_pack(&chain_of(2, 2, &st), &st);
        let none = FakeTrustedVerifier {
            trusted: vec![([0x99; 8], "dev-1".to_owned())],
        };
        let mut r = PackReader::new(&st, &none, &StubCompressor, None).unwrap();
        let f = r.feed(&bytes);
        assert_eq!(f.error.as_ref().unwrap().code(), ErrorCode::BadSignature);
        assert!(f.events.is_empty());
    }

    #[test]
    fn future_head_version_signed_is_unsupported_version() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let mut parts = parts_of(&recs);
        let mut head = parts[0].head.clone();
        head.version = 2;
        resign(&mut parts[0], head);
        let (ev, err) = read_all(&assemble(&parts, &st, |_| {}), &st);
        assert_eq!(code(&err), ErrorCode::UnsupportedVersion);
        assert!(ev.is_empty());
    }

    #[test]
    fn validly_signed_but_malformed_heads_are_malformed_not_bad_signature() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let base = parts_of(&recs);
        let malformed = |p: Part| {
            let (ev, err) = read_all(&assemble(&[p], &st, |_| {}), &st);
            assert!(heads(&ev).is_empty());
            code(&err)
        };
        // Non-deterministic CBOR: key 0's value 1 written as 0x18 0x01.
        let mut p = base[0].clone();
        let mut b = p.head_bytes.clone();
        assert_eq!(&b[..3], &[0xa8, 0x00, 0x01]);
        b.splice(2..3, [0x18, 0x01]);
        resign_bytes(&mut p, b);
        assert_eq!(malformed(p), ErrorCode::Malformed);
        // Trailing byte.
        let mut p = base[0].clone();
        let mut b = p.head_bytes.clone();
        b.push(0);
        resign_bytes(&mut p, b);
        assert_eq!(malformed(p), ErrorCode::Malformed);
        // Duplicate key (peek still finds the key; strict rejects).
        let mut p = base[0].clone();
        let mut b = p.head_bytes.clone();
        b[0] = 0xa9;
        b.extend([0x00, 0x01]);
        resign_bytes(&mut p, b);
        assert_eq!(malformed(p), ErrorCode::Malformed);
        // Head lists three photos, manifest describes two.
        let mut p = base[0].clone();
        let mut head = p.head.clone();
        let extra = PhotoEntry {
            photo_id: 9,
            photo_sha256: sha256(b"x"),
            assembly: Assembly::Single,
            layers: vec![LayerRef {
                len: 5,
                sha256: sha256(b"x"),
            }],
        };
        head.photos.push(extra);
        p.blobs.push(b"x".to_vec());
        p.blobs.truncate(p.blobs.len());
        resign(&mut p, head);
        let (ev, err) = read_all(&assemble(&[p], &st, |_| {}), &st);
        assert_eq!(code(&err), ErrorCode::Malformed);
        assert!(heads(&ev).is_empty());
        // assembly 0 whose layer digest differs from photo_sha256.
        let mut p = base[0].clone();
        let mut head = p.head.clone();
        head.photos[0].photo_sha256 = sha256(b"other");
        resign(&mut p, head);
        assert_eq!(malformed(p), ErrorCode::Malformed);
    }

    #[test]
    fn manifest_digest_bomb_and_garbage_are_rejected_before_allocation() {
        let st = s();
        let recs = chain_of(1, 2, &st);
        let base = parts_of(&recs);
        // Digest mismatch (manifest byte flipped, head untouched): BadSignature class.
        let mut p = base[0].clone();
        *p.manifest_z.last_mut().unwrap() ^= 1;
        let (ev, err) = read_all(&assemble(&[p], &st, |_| {}), &st);
        assert_eq!(code(&err), ErrorCode::BadSignature);
        assert!(ev.is_empty());
        // Signed head over a manifest announcing 4 GB of content: Malformed, nothing allocated.
        let mut p = base[0].clone();
        let mut bomb = b"z1".to_vec();
        bomb.extend(u32::MAX.to_le_bytes());
        bomb.extend([0u8; 16]);
        let mut head = p.head.clone();
        head.manifest_sha256 = sha256(&bomb);
        head.manifest_len = u32::try_from(bomb.len()).unwrap();
        p.manifest_z = bomb;
        resign(&mut p, head);
        let (_, err) = read_all(&assemble(&[p], &st, |_| {}), &st);
        assert_eq!(code(&err), ErrorCode::Malformed);
        // Reader limit below the manifest size: OverSizeCap before the manifest is read.
        let tiny = PackSettings {
            max_manifest_bytes: 10,
            ..st.clone()
        };
        let (ev, err) = read_all(&assemble(&base, &st, |_| {}), &tiny);
        assert_eq!(code(&err), ErrorCode::OverSizeCap);
        assert!(ev.is_empty());
        // Valid frame, garbage inside: Malformed.
        let mut p = base[0].clone();
        let junk = StubCompressor.compress(&[0xff, 0xff, 0xff], 3).unwrap();
        let mut head = p.head.clone();
        head.manifest_sha256 = sha256(&junk);
        head.manifest_len = u32::try_from(junk.len()).unwrap();
        p.manifest_z = junk;
        resign(&mut p, head);
        assert_eq!(
            code(&read_all(&assemble(&[p], &st, |_| {}), &st).1),
            ErrorCode::Malformed
        );
    }

    #[test]
    fn chain_gap_reorder_repeat_and_wrong_start_are_chain_broken() {
        let st = s();
        let recs = chain_of(3, 2, &st);
        let p = parts_of(&recs);
        let run = |parts: &[Part], expect: Option<Sha256Digest>| {
            let bytes = assemble(parts, &st, |_| {});
            read_with(&bytes, usize::MAX, &st, expect)
        };
        // Reordered 2 and 3: chain breaks at the second position, the first record was yielded.
        let (ev, err, _) = run(&[p[0].clone(), p[2].clone(), p[1].clone()], None);
        assert_eq!(code(&err), ErrorCode::ChainBroken);
        assert_eq!(heads(&ev), vec![[1; 16]]);
        // Deleted record 2: broken at record 3.
        let (ev, err, _) = run(&[p[0].clone(), p[2].clone()], None);
        assert_eq!(
            (code(&err), err.as_ref().unwrap().record_id),
            (ErrorCode::ChainBroken, Some([3; 16]))
        );
        assert_eq!(heads(&ev), vec![[1; 16]]);
        // Repeat.
        let (_, err, _) = run(&[p[0].clone(), p[0].clone()], None);
        assert_eq!(code(&err), ErrorCode::ChainBroken);
        // Start: wrong expected digest fails; unset marks unverified.
        let (ev, err, _) = run(&p, Some(sha256(b"someone else")));
        assert_eq!(code(&err), ErrorCode::ChainBroken);
        assert!(ev.is_empty());
        let (_, err, rep) = run(&p, None);
        assert!(err.is_none());
        assert_eq!(rep.unwrap().chain_start, ChainStart::Unverified);
        // A pack that starts mid-chain verifies against the previous pack's last hash.
        let (_, err, rep) = run(&p[1..], Some(recs[0].0.record_hash.clone()));
        assert!(err.is_none());
        assert_eq!(rep.unwrap().chain_start, ChainStart::Verified);
    }

    #[test]
    fn altered_blob_with_recomputed_index_is_rejected_with_record_and_photo() {
        let st = s();
        let recs = chain_of(2, 3, &st);
        let mut parts = parts_of(&recs);
        parts[0].blobs[1][5] ^= 1;
        let (ev, err) = read_all(&assemble(&parts, &st, |_| {}), &st);
        let e = err.unwrap();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        assert_eq!((e.record_id, e.photo_id), (Some([1; 16]), Some(1)));
        // Photo 0 verified before the bad one; nothing of the bad record completed.
        assert_eq!(blobs_of(&ev).len(), 1);
        assert!(completes(&ev).is_empty());
        let txt = format!("{e} {e:?}");
        assert!(!txt.contains("23.81"));
    }

    #[test]
    fn unknown_assembly_is_yielded_with_opaque_layers_and_no_error() {
        let st = s();
        let m = meta(5, true);
        let (l0, l1) = (blob(1, 200), blob(2, 300));
        let layers: [&[u8]; 2] = [&l0, &l1];
        let ph = [crate::round2::BuildPhoto {
            meta: &m,
            assembly: Assembly::Opaque(77),
            photo_sha256: Some(sha256(b"final")),
            layers: &layers,
        }];
        let p = crate::round2::BuildParams {
            record_id: [1; 16],
            key_id: KEY_ID,
            prev_hash: &GENESIS_PREV,
            settings: &st,
        };
        let rec =
            crate::round2::build_record(&p, &ph, &StubCompressor, &FakeSigner64 { key_id: KEY_ID })
                .unwrap();
        let pack = seal_pack(&[(rec, vec![l0.clone(), l1.clone()])], &st);
        let (ev, err) = read_all(&pack, &st);
        assert!(err.is_none());
        assert_eq!(completes(&ev).len(), 1);
        let ReadEvent::Head(h) = &ev[0] else { panic!() };
        assert_eq!(h.head.photos[0].assembly, Assembly::Opaque(77));
        assert_eq!(
            blobs_of(&ev).iter().map(|b| b.layer).collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn reading_twice_gives_the_same_record_ids() {
        let st = s();
        let pack = seal_pack(&chain_of(3, 2, &st), &st);
        let (a, _) = read_all(&pack, &st);
        let (b, _) = read_all(&pack, &st);
        assert_eq!(completes(&a), completes(&b));
        assert_eq!(a, b);
    }

    #[test]
    fn a_failed_reader_stays_failed() {
        let st = s();
        let pack = seal_pack(&chain_of(1, 1, &st), &st);
        let v = verifier();
        let mut r = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        let mut bad = pack.clone();
        bad[0] = 0;
        let first = r.feed(&bad);
        assert!(first.error.is_some());
        let again = r.feed(&pack);
        assert_eq!(again.error, first.error);
        assert!(again.events.is_empty());
        assert!(r.finish().is_err());
        assert!(PackReader::new(
            &PackSettings {
                chunk_size: 1,
                ..st
            },
            &v,
            &StubCompressor,
            None
        )
        .is_err());
    }

    #[test]
    fn memory_stays_near_one_chunk_plus_the_largest_blob() {
        let st = s();
        let blobs: Vec<Vec<u8>> = (0..12u8)
            .map(|i| blob(i, 40_000 + 1000 * usize::from(i)))
            .collect();
        let recs = chain_of(1, 1, &st);
        let (r, b) = build(1, &GENESIS_PREV, &blobs, &st);
        let pack = seal_pack(&[(r, b)], &st);
        let _ = recs;
        let v = verifier();
        let mut rd = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        let mut peak = 0;
        for piece in pack.chunks(1000) {
            let f = rd.feed(piece);
            assert!(f.error.is_none());
            peak = peak.max(rd.buffered_bytes());
        }
        assert!(rd.finish().unwrap().complete);
        let largest = 51_000;
        assert!(peak <= 32_768 + largest + 2_000, "peak {peak}");
        assert!(pack.len() > 500_000 && peak < pack.len() / 4);
    }

    #[test]
    fn random_garbage_and_mutations_never_panic() {
        let st = PackSettings {
            chunk_size: 4096,
            ..s()
        };
        let pack = seal_pack(&chain_of(2, 2, &st), &st);
        let mut x: u32 = 0x1234_5678;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for _ in 0..300 {
            let mut m = pack.clone();
            for _ in 0..3 {
                let i = usize::try_from(next()).unwrap() % m.len();
                m[i] = u8::try_from(next() % 256).unwrap();
            }
            let piece = 1 + usize::try_from(next() % 3000).unwrap();
            let _ = read_with(&m, piece, &st, None);
        }
        for len in [0usize, 1, 127, 128, 129, 5000] {
            let junk: Vec<u8> = (0..len)
                .map(|_| u8::try_from(next() % 256).unwrap())
                .collect();
            let _ = read_with(&junk, 100, &st, None);
        }
    }

    #[test]
    fn a_key_trusted_for_device_a_cannot_sign_a_head_claiming_device_b() {
        let st = s();
        let recs = chain_of(1, 2, &st);
        let mut p = part(&recs[0].0, &recs[0].1);
        let mut head = p.head.clone();
        head.device_id = photopress_domain::DeviceId::new("dev-2").unwrap();
        resign(&mut p, head);
        let (ev, err) = read_all(&assemble(&[p], &st, |_| {}), &st);
        assert_eq!(code(&err), ErrorCode::BadSignature);
        assert!(ev.is_empty());
        // The honest head still passes with the same verifier.
        let ok = assemble(&[part(&recs[0].0, &recs[0].1)], &st, |_| {});
        assert!(read_all(&ok, &st).1.is_none());
    }

    #[test]
    fn an_oversized_feed_is_refused_and_the_reader_stays_usable() {
        let st = s();
        let pack = seal_pack(&chain_of(2, 2, &st), &st);
        let v = verifier();
        let mut r = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        let huge = vec![0u8; MAX_FEED + 1];
        let f = r.feed(&huge);
        let e = f.error.unwrap();
        assert_eq!((e.code(), e.step), (ErrorCode::OverSizeCap, "feed_size"));
        assert!(f.events.is_empty());
        assert_eq!(
            r.buffered_bytes(),
            0,
            "nothing was taken from the refused slice"
        );
        // Not poisoned: the same pack still reads fine in allowed pieces.
        let mut done = 0;
        for piece in pack.chunks(MAX_FEED) {
            let f = r.feed(piece);
            assert!(f.error.is_none());
            done += completes(&f.events).len();
        }
        assert_eq!(done, 2);
        assert!(r.finish().unwrap().complete);
    }

    #[test]
    fn retained_layer_entries_are_bounded() {
        let st = s();
        let pack = seal_pack(&chain_of(3, 4, &st), &st); // 12 layers
        let tight = PackSettings {
            max_retained_layers: 11,
            ..st.clone()
        };
        let (ev, err) = read_all(&pack, &tight);
        assert_eq!(
            (code(&err), err.unwrap().step),
            (ErrorCode::OverSizeCap, "retained_layers")
        );
        assert!(blobs_of(&ev).is_empty());
        let exact = PackSettings {
            max_retained_layers: 12,
            ..st
        };
        assert!(read_all(&pack, &exact).1.is_none());
    }

    // ----- resume (task 4.6) ---------------------------------------------------------------

    fn st4k() -> PackSettings {
        PackSettings {
            chunk_size: 4096,
            ..s()
        }
    }

    /// Three records of three 5000-byte photos: several chunks, a multi-chunk body.
    fn resume_pack(st: &PackSettings) -> Vec<u8> {
        let mut prev = GENESIS_PREV;
        let mut recs = vec![];
        for i in 1..=3u8 {
            let blobs: Vec<Vec<u8>> = (0..3u8)
                .map(|j| blob(i * 10 + j, 5000 + 11 * usize::from(j)))
                .collect();
            let (r, b) = build(i, &prev, &blobs, st);
            prev = r.record_hash.clone();
            recs.push((r, b));
        }
        seal_pack(&recs, st)
    }

    fn two_layer_resume_pack(st: &PackSettings) -> Vec<u8> {
        let photos: Vec<(Vec<u8>, Vec<u8>)> = (0..3u8)
            .map(|i| (blob(i, 3000), blob(i + 9, 6000)))
            .collect();
        let (r1, b1) = build_two_layer(1, &GENESIS_PREV, &photos, st);
        let (r2, b2) = build_two_layer(2, &r1.record_hash, &photos, st);
        seal_pack(&[(r1, b1), (r2, b2)], st)
    }

    fn feed_all(r: &mut PackReader<'_>, bytes: &[u8], events: &mut Vec<ReadEvent>) {
        for piece in bytes.chunks(MAX_FEED) {
            let f = r.feed(piece);
            assert!(f.error.is_none(), "{:?}", f.error);
            events.extend(f.events);
        }
    }

    /// One cut: read `pack[..cut]`, checkpoint, serialise, restore, read the rest from the
    /// state's offset. Returns the union of events and the final report.
    fn cut_and_resume(
        pack: &[u8],
        cut: usize,
        st: &PackSettings,
    ) -> (Vec<ReadEvent>, ReadReport, u64) {
        let v = verifier();
        let mut events = vec![];
        let mut r = PackReader::new(st, &v, &StubCompressor, Some(GENESIS_PREV)).unwrap();
        feed_all(&mut r, &pack[..cut], &mut events);
        let Some(state) = r.checkpoint().unwrap() else {
            // Before the body: nothing verified yet, the sender starts again from byte 0.
            assert!(events.is_empty());
            let mut r = PackReader::new(st, &v, &StubCompressor, Some(GENESIS_PREV)).unwrap();
            feed_all(&mut r, pack, &mut events);
            return (events, r.finish().unwrap(), 0);
        };
        let state = ResumeState::from_bytes(&state.to_bytes().unwrap(), st).unwrap();
        let off = state.offset();
        assert!(off <= u64::try_from(cut).unwrap());
        let mut r2 =
            PackReader::resume(st, &v, &StubCompressor, Some(GENESIS_PREV), &state).unwrap();
        feed_all(&mut r2, &pack[usize::try_from(off).unwrap()..], &mut events);
        (events, r2.finish().unwrap(), off)
    }

    #[test]
    fn resume_at_every_kind_of_offset_equals_an_uninterrupted_read() {
        let st = st4k();
        for pack in [resume_pack(&st), two_layer_resume_pack(&st)] {
            let (whole, e, rep) = read_with(&pack, MAX_FEED, &st, Some(GENESIS_PREV));
            assert!(e.is_none());
            let whole_rep = rep.unwrap();
            let bs = body_start(&pack, &st);
            let mut with_state = 0;
            for cut in (1..pack.len())
                .step_by(613)
                .chain([bs, bs + 1, bs + 4096, pack.len() - 1])
            {
                let (ev, rep, off) = cut_and_resume(&pack, cut, &st);
                assert_eq!(ev, whole, "cut {cut}");
                assert_eq!(rep, whole_rep, "cut {cut}");
                if off > 0 {
                    with_state += 1;
                    assert_eq!(
                        (off - u64::try_from(bs).unwrap()) % 4096,
                        0,
                        "chunk boundary"
                    );
                }
            }
            assert!(with_state > 10, "most cuts must exercise a real resume");
        }
    }

    #[test]
    fn ten_chained_resumes_equal_one_read_and_no_blob_is_verified_twice() {
        let st = st4k();
        let pack = resume_pack(&st);
        let (whole, _, _) = read_with(&pack, MAX_FEED, &st, Some(GENESIS_PREV));
        let v = verifier();
        let mut events = vec![];
        let mut r = PackReader::new(&st, &v, &StubCompressor, Some(GENESIS_PREV)).unwrap();
        let mut pos = 0usize;
        let mut mid_blob = 0;
        let bs = body_start(&pack, &st);
        for k in 1..=10usize {
            let cut = (pack.len() * k / 11).max(bs + 4096 * k);
            feed_all(&mut r, &pack[pos..cut], &mut events);
            let state = r.checkpoint().unwrap().unwrap();
            if !state.partial.is_empty() {
                mid_blob += 1;
            }
            let state = ResumeState::from_bytes(&state.to_bytes().unwrap(), &st).unwrap();
            pos = usize::try_from(state.offset()).unwrap();
            r = PackReader::resume(&st, &v, &StubCompressor, Some(GENESIS_PREV), &state).unwrap();
        }
        feed_all(&mut r, &pack[pos..], &mut events);
        assert_eq!(events, whole);
        assert!(mid_blob >= 1, "at least one resume started inside a blob");
        let mut seen = std::collections::HashSet::new();
        for b in blobs_of(&events) {
            assert!(
                seen.insert((b.record_id, b.photo_id, b.layer)),
                "verified twice"
            );
        }
        let rep = r.finish().unwrap();
        assert!(rep.complete);
        assert_eq!(rep.bytes_consumed, u64::try_from(pack.len()).unwrap());
    }

    #[test]
    fn checkpoint_edges_before_body_after_error_and_at_the_end() {
        let st = st4k();
        let pack = resume_pack(&st);
        let v = verifier();
        let mut r = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        assert_eq!(r.checkpoint().unwrap(), None, "nothing read");
        let mut ev = vec![];
        feed_all(&mut r, &pack[..100], &mut ev);
        assert_eq!(r.checkpoint().unwrap(), None, "inside the preamble");
        let bs = body_start(&pack, &st);
        feed_all(&mut r, &pack[100..bs], &mut ev);
        assert_eq!(
            r.checkpoint().unwrap(),
            None,
            "index done, no body chunk yet"
        );
        feed_all(&mut r, &pack[bs..], &mut ev);
        let end = r.checkpoint().unwrap().unwrap();
        assert_eq!(end.offset(), u64::try_from(pack.len()).unwrap());
        let r2 = PackReader::resume(&st, &v, &StubCompressor, None, &end).unwrap();
        let rep = r2.finish().unwrap();
        assert!((rep.complete, rep.records_complete) == (true, 3));
        // A failed reader has no state.
        let mut bad = pack.clone();
        bad[bs + 5] ^= 1;
        let mut r = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        let e = r.feed(&bad[..bs + 4096]).error;
        assert!(e.is_some());
        assert!(r.checkpoint().is_err());
    }

    #[test]
    fn corrupt_chunk_after_resume_is_still_named() {
        let st = st4k();
        let pack = resume_pack(&st);
        let v = verifier();
        let mut r = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        let mut ev = vec![];
        let cut = body_start(&pack, &st) + 3 * 4096 + 100;
        feed_all(&mut r, &pack[..cut], &mut ev);
        let state = r.checkpoint().unwrap().unwrap();
        let mut bad = pack.clone();
        let flip = body_start(&pack, &st) + 5 * 4096 + 7;
        bad[flip] ^= 1;
        let mut r2 = PackReader::resume(&st, &v, &StubCompressor, None, &state).unwrap();
        let off = usize::try_from(state.offset()).unwrap();
        let mut err = None;
        for piece in bad[off..].chunks(MAX_FEED) {
            if let Some(e) = r2.feed(piece).error {
                err = Some(e);
                break;
            }
        }
        let e = err.unwrap();
        assert_eq!((e.code(), e.chunk), (ErrorCode::ChunkChecksum, Some(5)));
    }

    #[test]
    fn any_single_bit_flip_of_a_saved_state_is_refused_or_caught_never_a_panic() {
        let st = st4k();
        let pack = resume_pack(&st);
        let v = verifier();
        let bs = body_start(&pack, &st);
        // Mid-blob checkpoint with a non-empty partial blob and a complete summary.
        let mut r = PackReader::new(&st, &v, &StubCompressor, Some(GENESIS_PREV)).unwrap();
        let mut ev = vec![];
        feed_all(&mut r, &pack[..bs + 3 * 4096 + 5], &mut ev);
        let state = r.checkpoint().unwrap().unwrap();
        assert!(!state.partial.is_empty() && !state.summary.is_empty());
        let good = state.to_bytes().unwrap();
        let mut caught = 0usize;
        // The preamble's pack_id (header 22 + 8..24) is not authenticated by design.
        let pack_id = 30..46;
        for i in (0..good.len()).filter(|i| !pack_id.contains(i)) {
            for bit in 0..8u8 {
                let mut m = good.clone();
                m[i] ^= 1 << bit;
                let outcome = ResumeState::from_bytes(&m, &st).and_then(|state| {
                    let mut r2 =
                        PackReader::resume(&st, &v, &StubCompressor, Some(GENESIS_PREV), &state)?;
                    let off = usize::try_from(state.offset()).unwrap_or(usize::MAX);
                    let mut events = vec![];
                    for piece in pack.get(off..).unwrap_or(&[]).chunks(MAX_FEED) {
                        let f = r2.feed(piece);
                        events.extend(f.events);
                        if let Some(e) = f.error {
                            return Err(e);
                        }
                    }
                    r2.finish()?;
                    Ok(events)
                });
                assert!(outcome.is_err(), "byte {i} bit {bit} went unnoticed");
                caught += 1;
            }
        }
        assert_eq!(caught, (good.len() - 16) * 8);
    }

    #[test]
    fn truncated_and_garbage_states_never_panic() {
        let st = st4k();
        let pack = resume_pack(&st);
        let v = verifier();
        let mut r = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        let mut ev = vec![];
        feed_all(&mut r, &pack[..body_start(&pack, &st) + 4096], &mut ev);
        let good = r.checkpoint().unwrap().unwrap().to_bytes().unwrap();
        for n in 0..good.len() {
            assert!(ResumeState::from_bytes(&good[..n], &st).is_err(), "len {n}");
        }
        let mut long = good.clone();
        long.push(0);
        assert!(ResumeState::from_bytes(&long, &st).is_err());
        assert!(ResumeState::from_bytes(&[0xff; 300], &st).is_err());
        // Decodes but lies: offset beyond the pack, blobs_done huge, summary longer than declared.
        let mut state = ResumeState::from_bytes(&good, &st).unwrap();
        state.offset += 4096;
        assert!(PackReader::resume(&st, &v, &StubCompressor, None, &state).is_err());
        let mut state = ResumeState::from_bytes(&good, &st).unwrap();
        state.blobs_done = u64::MAX;
        assert!(PackReader::resume(&st, &v, &StubCompressor, None, &state).is_err());
        let mut state = ResumeState::from_bytes(&good, &st).unwrap();
        state.summary.extend([0u8; 9]);
        assert!(PackReader::resume(&st, &v, &StubCompressor, None, &state).is_err());
        let mut state = ResumeState::from_bytes(&good, &st).unwrap();
        state.partial = vec![1; 10];
        assert!(PackReader::resume(&st, &v, &StubCompressor, None, &state).is_err());
    }

    #[test]
    fn resume_reverifies_the_summary_against_trust_and_chain() {
        let st = st4k();
        let pack = resume_pack(&st);
        let v = verifier();
        let mut r = PackReader::new(&st, &v, &StubCompressor, Some(GENESIS_PREV)).unwrap();
        let mut ev = vec![];
        feed_all(&mut r, &pack[..body_start(&pack, &st) + 4096], &mut ev);
        let state = r.checkpoint().unwrap().unwrap();
        let none = crate::ports::testing::FakeTrustedVerifier { trusted: vec![] };
        let e = PackReader::resume(&st, &none, &StubCompressor, None, &state)
            .err()
            .unwrap();
        assert_eq!(e.code(), ErrorCode::BadSignature);
        let e = PackReader::resume(&st, &v, &StubCompressor, Some(sha256(b"other")), &state)
            .err()
            .unwrap();
        assert_eq!(e.code(), ErrorCode::ChainBroken);
        let other = PackSettings {
            max_records: 2,
            ..st.clone()
        };
        assert!(PackReader::resume(&other, &v, &StubCompressor, None, &state).is_err());
    }

    #[test]
    fn a_summary_too_big_to_retain_refuses_a_checkpoint_not_the_read() {
        let st = PackSettings {
            max_retained_head_bytes: 64,
            ..st4k()
        };
        let pack = resume_pack(&st4k());
        let v = verifier();
        let mut r = PackReader::new(&st, &v, &StubCompressor, None).unwrap();
        let mut ev = vec![];
        feed_all(&mut r, &pack[..body_start(&pack, &st) + 4096], &mut ev);
        let e = r.checkpoint().unwrap_err();
        assert_eq!((e.code(), e.step), (ErrorCode::OverSizeCap, "resume_state"));
        feed_all(&mut r, &pack[body_start(&pack, &st) + 4096..], &mut ev);
        assert!(r.finish().unwrap().complete, "reading itself is unaffected");
    }

    // ----- limits and memory (task 4.7) ----------------------------------------------------

    /// About 5 MB: 4 records of 5 photos of 250 KB.
    fn five_mb_records(st: &PackSettings) -> Vec<(BuiltRecord, Vec<Vec<u8>>)> {
        let mut prev = GENESIS_PREV;
        let mut out = vec![];
        for i in 1..=4u8 {
            let blobs: Vec<Vec<u8>> = (0..5u8).map(|j| blob(i * 16 + j, 250_000)).collect();
            let (r, b) = build(i, &prev, &blobs, st);
            prev = r.record_hash.clone();
            out.push((r, b));
        }
        out
    }

    #[test]
    fn a_five_mb_pack_seals_and_reads_through_bounded_buffers() {
        let st = s();
        let recs = five_mb_records(&st);
        let store = MemPackStore::default();
        journal_with(&store, &name("big.iej"), &recs, &st);
        let spy = Spy::new(&store);
        let (j, p) = (name("big.iej"), name("big.iepk"));
        let out = seal(
            &spy,
            &SealParams {
                journal: &j,
                pack: &p,
                pack_id: [7; 16],
                settings: &st,
                accept_torn_at: None,
            },
        )
        .unwrap();
        assert!(matches!(out, SealOutcome::Sealed(_)));
        // The sealer streams: no read or write call comes near the pack size.
        assert!(
            spy.max_read.get() <= crate::journal::MAX_READ,
            "{}",
            spy.max_read.get()
        );
        assert!(
            spy.max_append.get() <= 2 * MAX_FEED,
            "{}",
            spy.max_append.get()
        );
        let pack = store.contents(&p).unwrap();
        assert!(
            pack.len() >= 5_000_000 && pack.len() < 5_300_000,
            "{}",
            pack.len()
        );

        let v = verifier();
        let mut rd = PackReader::new(&st, &v, &StubCompressor, Some(GENESIS_PREV)).unwrap();
        let (mut peak, mut peak_events, mut done) = (0, 0, 0);
        for piece in pack.chunks(MAX_FEED) {
            let f = rd.feed(piece);
            assert!(f.error.is_none(), "{:?}", f.error);
            let held: usize = blobs_of(&f.events).iter().map(|b| b.bytes.len()).sum();
            peak_events = peak_events.max(held);
            done += completes(&f.events).len();
            peak = peak.max(rd.buffered_bytes());
        }
        assert_eq!(done, 4);
        assert!(rd.finish().unwrap().complete);
        let (chunk, largest) = (32_768, 250_000);
        // Buffers: one chunk plus the blob in progress plus the retained summary (small).
        assert!(peak <= chunk + largest + 4_096, "buffers peaked at {peak}");
        // One feed returns at most its own bytes of blobs plus the one blob it completes.
        assert!(
            peak_events <= MAX_FEED + largest,
            "events peaked at {peak_events}"
        );
        assert!(peak < pack.len() / 10);
    }

    #[test]
    fn declared_sizes_are_checked_before_anything_is_allocated_for_them() {
        let st = s();
        let recs = chain_of(2, 2, &st);
        let base = parts_of(&recs);
        let pack = assemble(&base, &st, |_| {});
        let pre = decode_preamble(&pack[..128], &st).unwrap();
        // Pack size and record count: exactly the limit passes, one below fails.
        let at = |max_pack_bytes: u64, max_records: u32| PackSettings {
            max_pack_bytes,
            max_records,
            ..st.clone()
        };
        assert!(read_all(&pack, &at(pre.body_len, 2)).1.is_none());
        assert_eq!(
            code(&read_all(&pack, &at(pre.body_len - 1, 2)).1),
            ErrorCode::OverSizeCap
        );
        assert_eq!(
            code(&read_all(&pack, &at(pre.body_len, 1)).1),
            ErrorCode::OverSizeCap
        );
        // A head announcing the maximum length but with a tiny limit configured is refused at
        // the two length bytes: nothing is buffered for it.
        let tight = PackSettings {
            max_head_bytes: 100,
            ..st.clone()
        };
        let v = verifier();
        let mut r = PackReader::new(&tight, &v, &StubCompressor, None).unwrap();
        let mut lying = pack.clone();
        let bs = body_start(&pack, &st);
        lying[bs..bs + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        let mut hit = None;
        for piece in lying.chunks(MAX_FEED) {
            hit = r.feed(piece).error;
            if hit.is_some() {
                break;
            }
        }
        // chunk digests come first: a lying length without a fixed digest is a checksum failure,
        // so re-seal the index over the lying body to reach the length check itself.
        assert!(hit.is_some());
        let mut forged = assemble(&base, &st, |_| {});
        let body_off = bs;
        forged[body_off..body_off + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        let index: Vec<u8> = forged[body_off..]
            .chunks(32_768)
            .flat_map(|c| sha256(c).as_bytes().to_vec())
            .collect();
        forged[128..bs].copy_from_slice(&index);
        let idx_hash = sha256(&index);
        let mut pre2 = decode_preamble(&forged[..128], &st).unwrap();
        pre2.index_sha256 = idx_hash;
        forged[..128].copy_from_slice(&encode_preamble(&pre2));
        let mut r = PackReader::new(&tight, &v, &StubCompressor, None).unwrap();
        let e = r.feed(&forged[..MAX_FEED.min(forged.len())]).error.unwrap();
        assert_eq!((e.code(), e.step), (ErrorCode::OverSizeCap, "head_len"));
        assert!(r.buffered_bytes() <= 32_768 + 100);
    }

    #[test]
    fn per_record_photo_and_layer_limits_reject_a_signed_head() {
        let st = s();
        let recs = chain_of(1, 3, &st);
        let pack = seal_pack(&recs, &st);
        let few_photos = PackSettings {
            max_photos: 2,
            ..st.clone()
        };
        let (ev, err) = read_all(&pack, &few_photos);
        assert_eq!(code(&err), ErrorCode::OverSizeCap);
        assert!(ev.is_empty());
        let photos: Vec<(Vec<u8>, Vec<u8>)> = vec![(blob(1, 300), blob(2, 300))];
        let (r, b) = build_two_layer(1, &GENESIS_PREV, &photos, &st);
        let two = seal_pack(&[(r, b)], &st);
        let one_layer = PackSettings {
            max_layers: 1,
            ..st
        };
        let (ev, err) = read_all(&two, &one_layer);
        assert_eq!(code(&err), ErrorCode::OverSizeCap);
        assert!(ev.is_empty());
    }
}
