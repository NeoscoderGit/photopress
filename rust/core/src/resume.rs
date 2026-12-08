//! `ResumeState`: the serialisable head state of a `PackReader` at a chunk boundary (task 4.6).
//! It holds exactly what PACK_FORMAT s4 says a resumed read needs: the preamble, the chunk index
//! and the summary section bytes read so far, plus where the body parse stands (blobs done and
//! the bytes of a half-read blob). On resume the summary is re-verified (signatures, chain,
//! manifests) and the index against the preamble, so only the blob progress is taken on trust:
//! keep the state in the same store as the bytes it describes. `offset` is where the sender
//! continues (a chunk boundary: bytes of a half-received chunk are simply sent again).

use crate::pack_error::PackError;
use photopress_domain::{ErrorCode, PackSettings, PREAMBLE_LEN};

const MAGIC: [u8; 4] = *b"IERS";
const VERSION: u16 = 1;
/// magic, version, offset, blobs_done, preamble, three lengths.
const FIXED: usize = 4 + 2 + 8 + 8 + PREAMBLE_LEN + 12;

fn bad(step: &'static str) -> PackError {
    PackError::new(ErrorCode::Malformed, step)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub(crate) offset: u64,
    pub(crate) blobs_done: u64,
    pub(crate) preamble: Vec<u8>,
    pub(crate) index: Vec<u8>,
    pub(crate) summary: Vec<u8>,
    pub(crate) partial: Vec<u8>,
}

fn take<'b>(bytes: &mut &'b [u8], n: usize) -> Option<&'b [u8]> {
    let (head, rest) = bytes.split_at_checked(n)?;
    *bytes = rest;
    Some(head)
}

fn take_u32(bytes: &mut &[u8]) -> Option<u32> {
    take(bytes, 4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(u32::from_le_bytes)
}

fn take_u64(bytes: &mut &[u8]) -> Option<u64> {
    take(bytes, 8)
        .and_then(|b| <[u8; 8]>::try_from(b).ok())
        .map(u64::from_le_bytes)
}

impl ResumeState {
    /// Pack byte offset the sender must continue from.
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Stable little-endian encoding (for the server's resume record).
    pub fn to_bytes(&self) -> Result<Vec<u8>, PackError> {
        let len = |v: &[u8]| u32::try_from(v.len()).map_err(|_| bad("resume_state_len"));
        let mut out =
            Vec::with_capacity(FIXED + self.index.len() + self.summary.len() + self.partial.len());
        out.extend(MAGIC);
        out.extend(VERSION.to_le_bytes());
        out.extend(self.offset.to_le_bytes());
        out.extend(self.blobs_done.to_le_bytes());
        out.extend(&self.preamble);
        out.extend(len(&self.index)?.to_le_bytes());
        out.extend(len(&self.summary)?.to_le_bytes());
        out.extend(len(&self.partial)?.to_le_bytes());
        out.extend(&self.index);
        out.extend(&self.summary);
        out.extend(&self.partial);
        Ok(out)
    }

    /// Strict decoder: never allocates from a declared length (it copies from `bytes`), rejects
    /// trailing bytes and oversized parts. Content is validated by `PackReader::resume`.
    pub fn from_bytes(bytes: &[u8], settings: &PackSettings) -> Result<Self, PackError> {
        let mut rest = bytes;
        let ok = take(&mut rest, 4) == Some(&MAGIC[..]);
        let ver = take(&mut rest, 2)
            .and_then(|b| <[u8; 2]>::try_from(b).ok())
            .map(u16::from_le_bytes);
        if !ok || ver != Some(VERSION) {
            return Err(bad("resume_state_header"));
        }
        let offset = take_u64(&mut rest).ok_or_else(|| bad("resume_state_header"))?;
        let blobs_done = take_u64(&mut rest).ok_or_else(|| bad("resume_state_header"))?;
        let preamble = take(&mut rest, PREAMBLE_LEN)
            .ok_or_else(|| bad("resume_state_header"))?
            .to_vec();
        let lens = [
            take_u32(&mut rest),
            take_u32(&mut rest),
            take_u32(&mut rest),
        ];
        let [Some(li), Some(ls), Some(lp)] = lens else {
            return Err(bad("resume_state_header"));
        };
        let to_usize = |n: u32| usize::try_from(n).map_err(|_| bad("resume_state_len"));
        let (li, ls, lp) = (to_usize(li)?, to_usize(ls)?, to_usize(lp)?);
        let cap = usize::try_from(settings.max_retained_head_bytes).unwrap_or(usize::MAX);
        if ls > cap {
            return Err(PackError::new(ErrorCode::OverSizeCap, "resume_summary"));
        }
        let total = li.checked_add(ls).and_then(|n| n.checked_add(lp));
        if total != Some(rest.len()) {
            return Err(bad("resume_state_len"));
        }
        let index = take(&mut rest, li).ok_or_else(|| bad("resume_state_len"))?;
        let summary = take(&mut rest, ls).ok_or_else(|| bad("resume_state_len"))?;
        Ok(Self {
            offset,
            blobs_done,
            preamble,
            index: index.to_vec(),
            summary: summary.to_vec(),
            partial: rest.to_vec(),
        })
    }
}
