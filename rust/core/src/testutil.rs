//! Shared fixtures for the sync-pack tests (test builds only).

use crate::ports::testing::{FakeSigner64, FakeTrustedVerifier, MemPackStore, StubCompressor};
use crate::round2::{build_record, BuildParams, BuildPhoto, BuiltRecord};
use photopress_domain::{
    Assembly, CaptureMeta, CaptureTime, GpsFix, GpsSource, PackSettings, Sha256Digest, StoreName,
};

pub const KEY_ID: [u8; 8] = [0xA1; 8];

pub fn meta(t: i64, full: bool) -> CaptureMeta {
    CaptureMeta {
        user: "u1".into(),
        device: "dev-1".into(),
        outlet: "outlet-9".into(),
        gps: full.then_some(GpsFix {
            lat: 23.8103,
            lon: 90.4125,
            accuracy_m: Some(4.5),
            source: GpsSource::Exif,
        }),
        phone_time_unix_ms: t,
        gps_time_unix_ms: full.then_some(t - 1500),
        imported: full,
        exif_capture_time: full.then_some(CaptureTime {
            local_unix_ms: t + 5,
            utc_offset_min: Some(-330),
        }),
        exif_make: full.then(|| "Acme".to_owned()),
        exif_model: full.then(|| "X1".to_owned()),
    }
}

/// Deterministic pseudo-photo bytes of `len` bytes.
pub fn blob(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i % 251).unwrap_or(0).wrapping_add(seed))
        .collect()
}

pub fn name(s: &str) -> StoreName {
    StoreName::new(s).unwrap()
}

pub fn verifier() -> FakeTrustedVerifier {
    FakeTrustedVerifier {
        trusted: vec![(KEY_ID, "dev-1".to_owned())],
    }
}

pub fn genesis() -> Sha256Digest {
    crate::chain::GENESIS_PREV
}

/// One record: `blobs[i]` is photo i's single layer. Returns the built record and the blobs.
pub fn build(
    id: u8,
    prev: &Sha256Digest,
    blobs: &[Vec<u8>],
    settings: &PackSettings,
) -> (BuiltRecord, Vec<Vec<u8>>) {
    let metas: Vec<CaptureMeta> = (0..blobs.len())
        .map(|i| meta(1_000 + i64::try_from(i).unwrap_or(0), i % 2 == 0))
        .collect();
    let layer_refs: Vec<[&[u8]; 1]> = blobs.iter().map(|b| [b.as_slice()]).collect();
    let photos: Vec<BuildPhoto<'_>> = metas
        .iter()
        .zip(&layer_refs)
        .map(|(m, l)| BuildPhoto {
            meta: m,
            assembly: Assembly::Single,
            photo_sha256: None,
            layers: l,
        })
        .collect();
    let p = BuildParams {
        record_id: [id; 16],
        key_id: KEY_ID,
        prev_hash: prev,
        settings,
    };
    let rec = build_record(
        &p,
        &photos,
        &StubCompressor,
        &FakeSigner64 { key_id: KEY_ID },
    )
    .unwrap();
    (rec, blobs.to_vec())
}

/// `n` chained records of `photos` photos each, blob sizes varied.
pub fn chain_of(n: u8, photos: usize, settings: &PackSettings) -> Vec<(BuiltRecord, Vec<Vec<u8>>)> {
    let mut out: Vec<(BuiltRecord, Vec<Vec<u8>>)> = Vec::new();
    let mut prev = genesis();
    for i in 0..n {
        let blobs: Vec<Vec<u8>> = (0..photos)
            .map(|j| {
                blob(
                    i.wrapping_mul(7).wrapping_add(u8::try_from(j).unwrap_or(0)),
                    300 + 97 * (j + usize::from(i)),
                )
            })
            .collect();
        let (rec, blobs) = build(i + 1, &prev, &blobs, settings);
        prev = rec.record_hash.clone();
        out.push((rec, blobs));
    }
    out
}

pub fn blob_refs(blobs: &[Vec<u8>]) -> Vec<&[u8]> {
    blobs.iter().map(Vec::as_slice).collect()
}

/// Two-layer (opaque assembly) record: `photos[i]` = (layer 0, layer 1). Returns the record and
/// the flat blob list in head order (photo, layer).
pub fn build_two_layer(
    id: u8,
    prev: &Sha256Digest,
    photos: &[(Vec<u8>, Vec<u8>)],
    settings: &PackSettings,
) -> (BuiltRecord, Vec<Vec<u8>>) {
    let metas: Vec<CaptureMeta> = (0..photos.len())
        .map(|i| meta(2_000 + i64::try_from(i).unwrap_or(0), true))
        .collect();
    let layer_refs: Vec<[&[u8]; 2]> = photos
        .iter()
        .map(|(a, b)| [a.as_slice(), b.as_slice()])
        .collect();
    let bp: Vec<BuildPhoto<'_>> = metas
        .iter()
        .zip(&layer_refs)
        .enumerate()
        .map(|(i, (m, l))| BuildPhoto {
            meta: m,
            assembly: Assembly::Opaque(1),
            photo_sha256: Some(crate::hash::sha256(&[u8::try_from(i).unwrap_or(0)])),
            layers: l,
        })
        .collect();
    let p = BuildParams {
        record_id: [id; 16],
        key_id: KEY_ID,
        prev_hash: prev,
        settings,
    };
    let rec = build_record(&p, &bp, &StubCompressor, &FakeSigner64 { key_id: KEY_ID }).unwrap();
    let flat = photos
        .iter()
        .flat_map(|(a, b)| [a.clone(), b.clone()])
        .collect();
    (rec, flat)
}

/// Delegating store that records the largest read and append, and can fail `sync_dir` alone.
pub struct Spy<'a> {
    pub inner: &'a MemPackStore,
    pub max_read: std::cell::Cell<usize>,
    pub max_append: std::cell::Cell<usize>,
    pub fail_sync_dir: std::cell::Cell<bool>,
    /// `remove` fails (the process died before any cleanup ran).
    pub block_remove: std::cell::Cell<bool>,
    /// Flips one bit of the byte at this global offset of everything appended (disk corruption).
    pub corrupt_at: std::cell::Cell<Option<u64>>,
    appended: std::cell::Cell<u64>,
}

impl<'a> Spy<'a> {
    pub fn new(inner: &'a MemPackStore) -> Self {
        Self {
            inner,
            max_read: std::cell::Cell::new(0),
            max_append: std::cell::Cell::new(0),
            fail_sync_dir: std::cell::Cell::new(false),
            block_remove: std::cell::Cell::new(false),
            corrupt_at: std::cell::Cell::new(None),
            appended: std::cell::Cell::new(0),
        }
    }
}

impl crate::ports::PackStore for Spy<'_> {
    fn put(
        &self,
        id: &photopress_domain::RecordId,
        b: &[u8],
    ) -> Result<(), photopress_domain::PortError> {
        self.inner.put(id, b)
    }
    fn get(
        &self,
        id: &photopress_domain::RecordId,
    ) -> Result<Option<Vec<u8>>, photopress_domain::PortError> {
        self.inner.get(id)
    }
    fn create_new(&self, n: &StoreName) -> Result<(), photopress_domain::PortError> {
        self.inner.create_new(n)
    }
    fn append(&self, n: &StoreName, b: &[u8]) -> Result<(), photopress_domain::PortError> {
        self.max_append.set(self.max_append.get().max(b.len()));
        let start = self.appended.get();
        let end = start + u64::try_from(b.len()).unwrap_or(0);
        self.appended.set(end);
        if let Some(at) = self.corrupt_at.get().filter(|a| (start..end).contains(a)) {
            let mut copy = b.to_vec();
            let i = usize::try_from(at - start).unwrap_or(0);
            if let Some(x) = copy.get_mut(i) {
                *x ^= 1;
            }
            return self.inner.append(n, &copy);
        }
        self.inner.append(n, b)
    }
    fn sync(&self, n: &StoreName) -> Result<(), photopress_domain::PortError> {
        self.inner.sync(n)
    }
    fn sync_dir(&self) -> Result<(), photopress_domain::PortError> {
        if self.fail_sync_dir.get() {
            return Err(photopress_domain::PortError::EncodeFailed {
                step: "sync_dir_failed",
            });
        }
        self.inner.sync_dir()
    }
    fn read_at(
        &self,
        n: &StoreName,
        o: u64,
        len: usize,
    ) -> Result<Vec<u8>, photopress_domain::PortError> {
        self.max_read.set(self.max_read.get().max(len));
        self.inner.read_at(n, o, len)
    }
    fn len(&self, n: &StoreName) -> Result<u64, photopress_domain::PortError> {
        self.inner.len(n)
    }
    fn rename(&self, a: &StoreName, b: &StoreName) -> Result<(), photopress_domain::PortError> {
        self.inner.rename(a, b)
    }
    fn remove(&self, n: &StoreName) -> Result<(), photopress_domain::PortError> {
        if self.block_remove.get() {
            return Err(photopress_domain::PortError::EncodeFailed {
                step: "remove_blocked",
            });
        }
        self.inner.remove(n)
    }
    fn list(&self) -> Result<Vec<StoreName>, photopress_domain::PortError> {
        self.inner.list()
    }
}

/// Journal with `recs` appended (synced), ready to seal.
pub fn journal_with(
    store: &dyn crate::ports::PackStore,
    jname: &StoreName,
    recs: &[(BuiltRecord, Vec<Vec<u8>>)],
    settings: &PackSettings,
) {
    let mut j = crate::journal::Journal::create(store, jname.clone(), settings, genesis()).unwrap();
    for (r, b) in recs {
        j.append_record(r, &blob_refs(b)).unwrap();
    }
}
