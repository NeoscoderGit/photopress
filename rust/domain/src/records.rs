//! `Manifest` and `OutletRecord` shells (fields only; serialisation lands in change `add-sync-pack`).

use crate::ids::{PhotoId, RecordId, Sha256Digest};

/// Per-pack manifest entry list; fields only, no (de)serialisation here (2.5).
#[derive(Debug, Clone)]
pub struct Manifest {
    pub record_id: RecordId,
    pub photo_ids: Vec<PhotoId>,
    pub photo_digests: Vec<Sha256Digest>,
}

/// One outlet's visit record; fields only (2.5).
#[derive(Debug, Clone)]
pub struct OutletRecord {
    pub record_id: RecordId,
    pub outlet: String,
    pub manifest: Manifest,
}
