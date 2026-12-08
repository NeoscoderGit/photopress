//! Deterministic in-memory fakes for every port. No real crypto.

use super::{
    Clock, Compressor, ConfirmVerifier, Decoder, Encoder, IdGen, LayeredEncoder, Orienter,
    PackStore, ReadSeek, RecordIdGen, Resizer, SignatureVerifier, Signer, TrustedVerifier,
};
use photopress_domain::{
    Assembly, CaptureExif, CompressSettings, ImageFormat, Layer, LayerMode, LayeredImage,
    Orientation, PhotoId, PixelBuf, PortError, RecordId, StoreName,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::SeekFrom;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Clock that always returns the same instant.
pub struct FixedClock(pub i64);

impl Clock for FixedClock {
    fn now_unix_ms(&self) -> Result<i64, PortError> {
        Ok(self.0)
    }
}

/// Ids `p1`, `p2`, ... in order.
#[derive(Default)]
pub struct CounterIdGen(AtomicU64);

impl IdGen for CounterIdGen {
    fn next_photo_id(&self) -> Result<PhotoId, PortError> {
        let n = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        // Not storage-related: id generation/formatting failed, not a full store.
        PhotoId::new(format!("p{n}")).map_err(|_| PortError::EncodeFailed { step: "id_gen" })
    }
}

/// One recorded store call, for call-order tests. Carries names and lengths only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreCall {
    CreateNew(String),
    Append(String, usize),
    Sync(String),
    SyncDir,
    Rename(String, String),
    Remove(String),
}

#[derive(Default)]
struct FakeFile {
    data: Vec<u8>,
    /// Prefix length made durable by `sync`.
    synced_len: usize,
}

#[derive(Default)]
struct StoreState {
    records: BTreeMap<String, Vec<u8>>,
    files: BTreeMap<StoreName, FakeFile>,
    /// Files whose directory entry survives a crash (`sync_dir` after create or rename).
    dir_durable: BTreeSet<StoreName>,
    calls: Vec<StoreCall>,
    /// Total bytes the store may hold across files; an append beyond it writes what fits, then
    /// fails with `StorageFull`.
    capacity: Option<usize>,
    /// Bytes appended since this was armed before the write is cut: the prefix lands, the call
    /// fails (a crash or IO error mid-write).
    cut_budget: Option<usize>,
    fail_sync: bool,
}

impl StoreState {
    fn used(&self) -> usize {
        self.files.values().map(|f| f.data.len()).sum()
    }
}

/// In-memory pack store with call recording and fault injection (full storage, cut write,
/// failing fsync, crash that drops unsynced data).
#[derive(Default)]
pub struct MemPackStore(Mutex<StoreState>);

fn missing(step: &'static str) -> PortError {
    PortError::DecodeFailed { step }
}

impl MemPackStore {
    fn state(&self) -> std::sync::MutexGuard<'_, StoreState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every file call so far, in order.
    pub fn calls(&self) -> Vec<StoreCall> {
        self.state().calls.clone()
    }

    /// Whole content of a file (tests only), `None` when absent.
    pub fn contents(&self, name: &StoreName) -> Option<Vec<u8>> {
        self.state().files.get(name).map(|f| f.data.clone())
    }

    /// Length of the durable (synced) prefix, `None` when absent.
    pub fn synced_len(&self, name: &StoreName) -> Option<usize> {
        self.state().files.get(name).map(|f| f.synced_len)
    }

    /// Limits the total bytes across files; `None` removes the limit.
    pub fn set_capacity(&self, bytes: Option<usize>) {
        self.state().capacity = bytes;
    }

    /// The next appends write at most `bytes` more in total, then the failing append keeps its
    /// fitting prefix and returns an error (cut write).
    pub fn cut_after(&self, bytes: Option<usize>) {
        self.state().cut_budget = bytes;
    }

    /// Makes every `sync` fail (and so never durable).
    pub fn set_fail_sync(&self, fail: bool) {
        self.state().fail_sync = fail;
    }

    /// Whole-file read for tests (no length cap), empty when absent.
    pub fn read_at_for_test(&self, name: &StoreName, offset: u64, len: usize) -> Vec<u8> {
        self.read_at(name, offset, len).unwrap_or_default()
    }

    /// Creates a durable file with exactly `bytes` (tests: a journal as it stood at a crash).
    pub fn seed_for_test(&self, name: &StoreName, bytes: &[u8]) {
        let mut st = self.state();
        st.files.insert(
            name.clone(),
            FakeFile {
                data: bytes.to_vec(),
                synced_len: bytes.len(),
            },
        );
        st.dir_durable.insert(name.clone());
    }

    /// Marks a file's directory entry as NOT durable (tests: created, `sync_dir` never ran).
    pub fn seed_dir_not_durable_for_test(&self, name: &StoreName) {
        self.state().dir_durable.remove(name);
    }

    /// Simulates power loss: unsynced bytes vanish, files not made durable by `sync_dir`
    /// vanish, faults reset. Records of `put` survive (they model a separate durable store).
    pub fn crash(&self) {
        let mut st = self.state();
        let durable = st.dir_durable.clone();
        st.files.retain(|name, _| durable.contains(name));
        for f in st.files.values_mut() {
            let keep = f.synced_len;
            f.data.truncate(keep);
        }
        st.capacity = None;
        st.cut_budget = None;
        st.fail_sync = false;
    }
}

impl PackStore for MemPackStore {
    fn put(&self, id: &RecordId, bytes: &[u8]) -> Result<(), PortError> {
        self.state()
            .records
            .insert(id.as_str().to_owned(), bytes.to_vec());
        Ok(())
    }

    fn get(&self, id: &RecordId) -> Result<Option<Vec<u8>>, PortError> {
        Ok(self.state().records.get(id.as_str()).cloned())
    }

    fn create_new(&self, name: &StoreName) -> Result<(), PortError> {
        let mut st = self.state();
        st.calls
            .push(StoreCall::CreateNew(name.as_str().to_owned()));
        if st.files.contains_key(name) {
            return Err(PortError::EncodeFailed {
                step: "store_exists",
            });
        }
        st.files.insert(name.clone(), FakeFile::default());
        Ok(())
    }

    fn append(&self, name: &StoreName, bytes: &[u8]) -> Result<(), PortError> {
        let mut st = self.state();
        st.calls
            .push(StoreCall::Append(name.as_str().to_owned(), bytes.len()));
        let used = st.used();
        let mut fit = bytes.len();
        let mut err: Option<PortError> = None;
        if let Some(cap) = st.capacity {
            let room = cap.saturating_sub(used);
            if room < fit {
                fit = room;
                err = Some(PortError::StorageFull);
            }
        }
        if let Some(budget) = st.cut_budget {
            if budget < fit {
                fit = budget;
                err = Some(PortError::EncodeFailed { step: "write_cut" });
            }
            st.cut_budget = Some(budget.saturating_sub(fit));
        }
        let prefix = bytes.get(..fit).unwrap_or(bytes);
        let file = st.files.get_mut(name).ok_or_else(|| missing("no_file"))?;
        file.data.extend_from_slice(prefix);
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn sync(&self, name: &StoreName) -> Result<(), PortError> {
        let mut st = self.state();
        st.calls.push(StoreCall::Sync(name.as_str().to_owned()));
        if st.fail_sync {
            return Err(PortError::EncodeFailed {
                step: "sync_failed",
            });
        }
        let file = st.files.get_mut(name).ok_or_else(|| missing("no_file"))?;
        file.synced_len = file.data.len();
        Ok(())
    }

    fn sync_dir(&self) -> Result<(), PortError> {
        let mut st = self.state();
        st.calls.push(StoreCall::SyncDir);
        if st.fail_sync {
            return Err(PortError::EncodeFailed {
                step: "sync_failed",
            });
        }
        let names: Vec<StoreName> = st.files.keys().cloned().collect();
        st.dir_durable = names.into_iter().collect();
        Ok(())
    }

    fn read_at(&self, name: &StoreName, offset: u64, len: usize) -> Result<Vec<u8>, PortError> {
        let st = self.state();
        let file = st.files.get(name).ok_or_else(|| missing("no_file"))?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let tail = file.data.get(start..).unwrap_or(&[]);
        Ok(tail.get(..len).unwrap_or(tail).to_vec())
    }

    fn len(&self, name: &StoreName) -> Result<u64, PortError> {
        let st = self.state();
        let file = st.files.get(name).ok_or_else(|| missing("no_file"))?;
        u64::try_from(file.data.len()).map_err(|_| missing("len"))
    }

    fn rename(&self, from: &StoreName, to: &StoreName) -> Result<(), PortError> {
        let mut st = self.state();
        st.calls.push(StoreCall::Rename(
            from.as_str().to_owned(),
            to.as_str().to_owned(),
        ));
        if st.files.contains_key(to) {
            return Err(PortError::EncodeFailed {
                step: "store_exists",
            });
        }
        let file = st.files.remove(from).ok_or_else(|| missing("no_file"))?;
        st.dir_durable.remove(from);
        st.files.insert(to.clone(), file);
        Ok(())
    }

    fn remove(&self, name: &StoreName) -> Result<(), PortError> {
        let mut st = self.state();
        st.calls.push(StoreCall::Remove(name.as_str().to_owned()));
        st.files.remove(name);
        st.dir_durable.remove(name);
        Ok(())
    }

    fn list(&self) -> Result<Vec<StoreName>, PortError> {
        Ok(self.state().files.keys().cloned().collect())
    }
}

/// Not zstd: frame = `z1` + content length (u32 LE) + the bytes verbatim. Enough to exercise the
/// size-limit contract (declared size checked before anything is copied).
pub struct StubCompressor;

const STUB_Z_MAGIC: &[u8] = b"z1";

impl Compressor for StubCompressor {
    fn compress(&self, bytes: &[u8], _level: i32) -> Result<Vec<u8>, PortError> {
        let len = u32::try_from(bytes.len()).map_err(|_| PortError::EncodeFailed {
            step: "fake_compress",
        })?;
        let mut out = STUB_Z_MAGIC.to_vec();
        out.extend(len.to_le_bytes());
        out.extend(bytes);
        Ok(out)
    }

    fn decompress(&self, bytes: &[u8], max_len: usize) -> Result<Vec<u8>, PortError> {
        let bad = || PortError::DecodeFailed {
            step: "fake_decompress",
        };
        let body = bytes.strip_prefix(STUB_Z_MAGIC).ok_or_else(bad)?;
        let (len_bytes, payload) = body.split_at_checked(4).ok_or_else(bad)?;
        let declared = u32::from_le_bytes(len_bytes.try_into().map_err(|_| bad())?);
        let declared = usize::try_from(declared).map_err(|_| bad())?;
        if declared > max_len || declared != payload.len() {
            return Err(bad());
        }
        Ok(payload.to_vec())
    }
}

/// Reads the whole fake source (tests only; real decoders stream).
fn read_all(source: &mut dyn ReadSeek, step: &'static str) -> Result<Vec<u8>, PortError> {
    let mut bytes = Vec::new();
    source
        .seek(SeekFrom::Start(0))
        .and_then(|_| source.read_to_end(&mut bytes))
        .map_err(|_| PortError::DecodeFailed { step })?;
    Ok(bytes)
}

/// Treats the input bytes as a `len x 1` pixel row; orientation `Up`.
pub struct PassthroughDecoder;

impl Decoder for PassthroughDecoder {
    fn decode(
        &self,
        bytes: &[u8],
        _format: ImageFormat,
    ) -> Result<(PixelBuf, Orientation), PortError> {
        let width = u32::try_from(bytes.len()).map_err(|_| PortError::DecodeFailed {
            step: "fake_decode",
        })?;
        let buf = PixelBuf::rgb8(width, 1, bytes.to_vec());
        Ok((buf, Orientation::Up))
    }

    fn decode_reduced(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        _target_long_edge: u32,
    ) -> Result<(PixelBuf, Orientation, CaptureExif), PortError> {
        let bytes = read_all(source, "fake_decode_reduced")?;
        let (pixels, orientation) = self.decode(&bytes, format)?;
        Ok((pixels, orientation, CaptureExif::empty()))
    }
}

/// Deterministic, configurable decoder for D2/D8: `decode` behaves like
/// [`PassthroughDecoder`]; `decode_reduced` returns the configured `CaptureExif`
/// and never rejects for size, ignoring `target_long_edge` (no real resize
/// happens here; that's the `Resizer` port's job).
pub struct ConfigurableDecoder {
    pub exif: CaptureExif,
}

impl ConfigurableDecoder {
    pub const fn new(exif: CaptureExif) -> Self {
        ConfigurableDecoder { exif }
    }
}

impl Decoder for ConfigurableDecoder {
    fn decode(
        &self,
        bytes: &[u8],
        format: ImageFormat,
    ) -> Result<(PixelBuf, Orientation), PortError> {
        PassthroughDecoder.decode(bytes, format)
    }

    fn decode_reduced(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        _target_long_edge: u32,
    ) -> Result<(PixelBuf, Orientation, CaptureExif), PortError> {
        let bytes = read_all(source, "fake_decode_reduced")?;
        let (pixels, _orientation) = PassthroughDecoder.decode(&bytes, format)?;
        Ok((pixels, self.exif.orientation, self.exif.clone()))
    }
}

/// Returns the input unchanged.
pub struct PassthroughResizer;

impl Resizer for PassthroughResizer {
    fn resize(&self, src: &PixelBuf, _max_edge: u32) -> Result<PixelBuf, PortError> {
        Ok(src.clone())
    }
}

/// Returns the pixel bytes as the "encoded" output.
pub struct PassthroughEncoder;

impl Encoder for PassthroughEncoder {
    fn encode(&self, src: &PixelBuf, _settings: &CompressSettings) -> Result<Vec<u8>, PortError> {
        Ok(src.data.clone())
    }

    /// Fake JPEG: `jpeg:` + pixel bytes.
    fn encode_jpeg(&self, src: &PixelBuf, _quality: u8) -> Result<Vec<u8>, PortError> {
        let mut out = b"jpeg:".to_vec();
        out.extend(&src.data);
        Ok(out)
    }
}

/// Fake layered encoder. The thumbnail is `base_len` bytes of `0xBA`; the top layer is
/// `top_len(avif_level)` bytes all equal to the level. Records `(avif_level, base_level)` of every
/// call so tests can prove the base level never moves while the top level steps down.
pub struct FakeLayeredEncoder {
    pub base_len: usize,
    pub top_len: fn(u8) -> usize,
    pub seen: Mutex<Vec<(u8, u8)>>,
}

impl FakeLayeredEncoder {
    pub fn new(base_len: usize, top_len: fn(u8) -> usize) -> Self {
        Self {
            base_len,
            top_len,
            seen: Mutex::new(Vec::new()),
        }
    }

    /// `(avif_level, base_level)` per call, in order.
    pub fn calls(&self) -> Vec<(u8, u8)> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl LayeredEncoder for FakeLayeredEncoder {
    fn encode_layered(
        &self,
        _src: &PixelBuf,
        settings: &CompressSettings,
    ) -> Result<LayeredImage, PortError> {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((settings.avif_level, settings.base_level));
        let top = Layer {
            bytes: vec![settings.avif_level; (self.top_len)(settings.avif_level)],
        };
        let base = Layer {
            bytes: vec![0xBA; self.base_len],
        };
        Ok(match settings.layering {
            LayerMode::Off => LayeredImage {
                layers: vec![top],
                assembly: Assembly::Single,
            },
            LayerMode::SeparateBase => LayeredImage {
                layers: vec![base, top],
                assembly: Assembly::Separate,
            },
            LayerMode::Layered => LayeredImage {
                layers: vec![base, top],
                assembly: Assembly::Split,
            },
        })
    }

    fn encode_thumbnail(
        &self,
        _src: &PixelBuf,
        _settings: &CompressSettings,
    ) -> Result<Vec<u8>, PortError> {
        Ok(vec![0xBA; self.base_len])
    }
}

/// Fake orienter: `Up` is identity; axis-swapping values swap width/height; `Down` reverses data.
/// Data is otherwise untouched (no real rotation).
pub struct SwapOrienter;

impl Orienter for SwapOrienter {
    fn orient(&self, src: &PixelBuf, orientation: Orientation) -> Result<PixelBuf, PortError> {
        let mut out = src.clone();
        match orientation {
            Orientation::Up => {}
            Orientation::Down => out.data.reverse(),
            o if o.swaps_axes() => {
                out.width = src.height;
                out.height = src.width;
                out.stride = src
                    .height
                    .try_into()
                    .unwrap_or(usize::MAX)
                    .saturating_mul(3);
            }
            _ => {}
        }
        Ok(out)
    }
}

const STUB_PREFIX: &[u8] = b"stub:";

/// Not cryptography: signature = `stub:` + reversed message.
pub struct StubSigner;

impl Signer for StubSigner {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, PortError> {
        let mut sig = STUB_PREFIX.to_vec();
        sig.extend(msg.iter().rev());
        Ok(sig)
    }
}

/// Accepts exactly what [`StubSigner`] produces.
pub struct StubVerifier;

impl SignatureVerifier for StubVerifier {
    fn verify(&self, record_id: &RecordId, msg: &[u8], sig: &[u8]) -> Result<(), PortError> {
        if StubSigner.sign(msg)? == sig {
            Ok(())
        } else {
            Err(PortError::BadSignature {
                record_id: record_id.as_str().to_owned(),
            })
        }
    }
}

/// Ids `[n, 0, 0, ...]` counting from 1 (deterministic; not random).
#[derive(Default)]
pub struct CounterRecordIdGen(AtomicU64);

impl RecordIdGen for CounterRecordIdGen {
    fn next_id16(&self) -> Result<[u8; 16], PortError> {
        let n = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        let mut id = [0u8; 16];
        let (head, _) = id.split_at_mut(8);
        head.copy_from_slice(&n.to_be_bytes());
        Ok(id)
    }
}

/// Not cryptography: 64-byte signature = SHA-256(key_id || msg) || SHA-256(msg || key_id).
/// Same size as a real `r||s`, so framing code sees realistic lengths.
pub struct FakeSigner64 {
    pub key_id: [u8; 8],
}

fn fake_sig64(key_id: &[u8; 8], msg: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut a = Sha256::new();
    a.update(key_id);
    a.update(msg);
    let mut b = Sha256::new();
    b.update(msg);
    b.update(key_id);
    let mut out: Vec<u8> = a.finalize().to_vec();
    out.extend(b.finalize());
    out
}

impl Signer for FakeSigner64 {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, PortError> {
        Ok(fake_sig64(&self.key_id, msg))
    }
}

/// Trusts a fixed list of `(key_id, device_id)` bindings and accepts exactly what
/// [`FakeSigner64`] produces. Looks the binding up first; an unknown one is `BadSignature`.
pub struct FakeTrustedVerifier {
    pub trusted: Vec<([u8; 8], String)>,
}

impl TrustedVerifier for FakeTrustedVerifier {
    fn verify_head(
        &self,
        key_id: &[u8; 8],
        device_id: &str,
        record_id: &RecordId,
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), PortError> {
        let bad = || PortError::BadSignature {
            record_id: record_id.as_str().to_owned(),
        };
        if !self
            .trusted
            .iter()
            .any(|(k, d)| k == key_id && d == device_id)
        {
            return Err(bad());
        }
        if fake_sig64(key_id, msg) == sig {
            Ok(())
        } else {
            Err(bad())
        }
    }
}

/// Pins a fixed list of server `key_id`s and accepts exactly what [`FakeSigner64`] produces.
pub struct FakeConfirmVerifier {
    pub pinned: Vec<[u8; 8]>,
}

impl ConfirmVerifier for FakeConfirmVerifier {
    fn verify_confirmation(
        &self,
        key_id: &[u8; 8],
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), PortError> {
        let bad = || PortError::BadSignature {
            record_id: "confirmation".to_owned(),
        };
        if self.pinned.contains(key_id) && fake_sig64(key_id, msg) == sig {
            Ok(())
        } else {
            Err(bad())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Tiny pipeline: decode, resize, encode, sign, store.
    fn run(
        dec: &dyn Decoder,
        rs: &dyn Resizer,
        enc: &dyn Encoder,
        signer: &dyn Signer,
        clock: &dyn Clock,
        io: (&dyn IdGen, &dyn PackStore),
        input: &[u8],
    ) -> Result<(PhotoId, i64, Vec<u8>, Vec<u8>), PortError> {
        let (px, _o) = dec.decode(input, ImageFormat::Jpeg)?;
        let px = rs.resize(&px, 1280)?;
        let out = enc.encode(&px, &CompressSettings::default())?;
        let sig = signer.sign(&out)?;
        let (ids, store) = io;
        let id = ids.next_photo_id()?;
        let rid = RecordId::new(id.as_str()).map_err(|_| PortError::StorageFull)?;
        store.put(&rid, &out)?;
        let stored = store.get(&rid)?.ok_or(PortError::StorageFull)?;
        Ok((id, clock.now_unix_ms()?, stored, sig))
    }

    fn once() -> (PhotoId, i64, Vec<u8>, Vec<u8>) {
        run(
            &PassthroughDecoder,
            &PassthroughResizer,
            &PassthroughEncoder,
            &StubSigner,
            &FixedClock(1_700_000_000_000),
            (&CounterIdGen::default(), &MemPackStore::default()),
            b"photo-bytes",
        )
        .unwrap()
    }

    #[test]
    fn pipeline_with_fakes_is_deterministic() {
        let a = once();
        let b = once();
        assert_eq!(a, b);
        assert_eq!(a.0.as_str(), "p1");
        assert_eq!(a.2, b"photo-bytes");
    }

    #[test]
    fn counter_ids_increase_and_store_misses_are_none() {
        let g = CounterIdGen::default();
        assert_eq!(g.next_photo_id().unwrap().as_str(), "p1");
        assert_eq!(g.next_photo_id().unwrap().as_str(), "p2");
        let s = MemPackStore::default();
        assert!(s.get(&RecordId::new("x").unwrap()).unwrap().is_none());
    }

    #[test]
    fn passthrough_decode_reduced_matches_decode() {
        let (px, orientation, exif) = PassthroughDecoder
            .decode_reduced(&mut Cursor::new(&b"abc"[..]), ImageFormat::Jpeg, 1280)
            .unwrap();
        assert_eq!(px.width, 3);
        assert_eq!(orientation, Orientation::Up);
        assert_eq!(exif, CaptureExif::empty());
    }

    #[test]
    fn configurable_decoder_returns_configured_exif_deterministically() {
        let exif = CaptureExif {
            orientation: Orientation::Right,
            capture_time: None,
            gps: None,
            make: Some("Acme".into()),
            model: Some("P9".into()),
        };
        let dec = ConfigurableDecoder::new(exif.clone());
        let a = dec
            .decode_reduced(
                &mut Cursor::new(&b"photo-bytes"[..]),
                ImageFormat::Jpeg,
                1280,
            )
            .unwrap();
        let b = dec
            .decode_reduced(
                &mut Cursor::new(&b"photo-bytes"[..]),
                ImageFormat::Jpeg,
                1280,
            )
            .unwrap();
        assert_eq!(a, b);
        assert_eq!(a.1, Orientation::Right);
        assert_eq!(a.2, exif);
    }

    #[test]
    fn configurable_decoder_never_rejects_for_size() {
        let dec = ConfigurableDecoder::new(CaptureExif::empty());
        let big = vec![7u8; 200_000];
        let (px, ..) = dec
            .decode_reduced(&mut Cursor::new(big.as_slice()), ImageFormat::Jpeg, 1280)
            .unwrap();
        assert_eq!(px.width, 200_000);
    }

    #[test]
    fn stub_verifier_accepts_good_rejects_bad() {
        let rid = RecordId::new("r1").unwrap();
        let sig = StubSigner.sign(b"m").unwrap();
        assert!(StubVerifier.verify(&rid, b"m", &sig).is_ok());
        assert!(StubVerifier.verify(&rid, b"n", &sig).is_err());
    }

    fn sn(n: &str) -> StoreName {
        StoreName::new(n).unwrap()
    }

    #[test]
    fn store_file_roundtrip_and_listing() {
        let st = MemPackStore::default();
        let (a, b) = (sn("a.iej"), sn("b.iej"));
        st.create_new(&a).unwrap();
        assert!(st.create_new(&a).is_err());
        st.append(&a, b"hello ").unwrap();
        st.append(&a, b"world").unwrap();
        assert_eq!(st.len(&a).unwrap(), 11);
        assert_eq!(st.read_at(&a, 6, 100).unwrap(), b"world");
        assert_eq!(st.read_at(&a, 2, 3).unwrap(), b"llo");
        assert!(st.read_at(&a, 99, 3).unwrap().is_empty());
        st.rename(&a, &b).unwrap();
        assert_eq!(st.list().unwrap(), vec![b.clone()]);
        assert!(st.len(&a).is_err());
        st.create_new(&a).unwrap();
        assert!(st.rename(&a, &b).is_err());
        st.remove(&b).unwrap();
        st.remove(&b).unwrap();
        assert_eq!(st.list().unwrap(), vec![a]);
    }

    #[test]
    fn store_records_call_order() {
        let st = MemPackStore::default();
        let a = sn("j.iej");
        st.create_new(&a).unwrap();
        st.sync_dir().unwrap();
        st.append(&a, b"xy").unwrap();
        st.sync(&a).unwrap();
        assert_eq!(
            st.calls(),
            vec![
                StoreCall::CreateNew("j.iej".into()),
                StoreCall::SyncDir,
                StoreCall::Append("j.iej".into(), 2),
                StoreCall::Sync("j.iej".into()),
            ]
        );
    }

    #[test]
    fn full_storage_writes_what_fits_then_fails() {
        let st = MemPackStore::default();
        let a = sn("j.iej");
        st.create_new(&a).unwrap();
        st.append(&a, b"abcd").unwrap();
        st.set_capacity(Some(6));
        let e = st.append(&a, b"efgh").unwrap_err();
        assert_eq!(e.code(), photopress_domain::ErrorCode::StorageFull);
        assert_eq!(st.contents(&a).unwrap(), b"abcdef");
        st.set_capacity(None);
        st.append(&a, b"!").unwrap();
    }

    #[test]
    fn cut_write_keeps_a_prefix_and_errors() {
        let st = MemPackStore::default();
        let a = sn("j.iej");
        st.create_new(&a).unwrap();
        st.cut_after(Some(5));
        st.append(&a, b"abc").unwrap();
        assert!(st.append(&a, b"defgh").is_err());
        assert_eq!(st.contents(&a).unwrap(), b"abcde");
        assert!(st.append(&a, b"x").is_err());
        assert_eq!(st.contents(&a).unwrap(), b"abcde");
    }

    #[test]
    fn crash_drops_unsynced_bytes_and_undurable_files() {
        let st = MemPackStore::default();
        let (a, b) = (sn("a.iej"), sn("b.iej"));
        st.create_new(&a).unwrap();
        st.sync_dir().unwrap();
        st.append(&a, b"kept").unwrap();
        st.sync(&a).unwrap();
        st.append(&a, b"lost").unwrap();
        st.create_new(&b).unwrap();
        st.append(&b, b"never").unwrap();
        st.sync(&b).unwrap();
        st.crash();
        assert_eq!(st.contents(&a).unwrap(), b"kept");
        assert!(st.contents(&b).is_none());
        assert_eq!(st.synced_len(&a), Some(4));
    }

    #[test]
    fn failing_sync_never_becomes_durable() {
        let st = MemPackStore::default();
        let a = sn("a.iej");
        st.create_new(&a).unwrap();
        st.append(&a, b"data").unwrap();
        st.set_fail_sync(true);
        assert!(st.sync(&a).is_err());
        assert_eq!(st.synced_len(&a), Some(0));
    }

    #[test]
    fn default_file_methods_fail_closed() {
        struct Bare;
        impl PackStore for Bare {
            fn put(&self, _: &RecordId, _: &[u8]) -> Result<(), PortError> {
                Ok(())
            }
            fn get(&self, _: &RecordId) -> Result<Option<Vec<u8>>, PortError> {
                Ok(None)
            }
        }
        let a = sn("a");
        assert!(Bare.sync(&a).is_err());
        assert!(Bare.sync_dir().is_err());
        assert!(Bare.append(&a, b"x").is_err());
        assert!(Bare.create_new(&a).is_err());
        assert!(Bare.list().is_err());
    }

    #[test]
    fn stub_compressor_roundtrip_and_limit() {
        let z = StubCompressor.compress(b"manifest", 3).unwrap();
        assert_eq!(StubCompressor.decompress(&z, 8).unwrap(), b"manifest");
        assert!(StubCompressor.decompress(&z, 7).is_err());
        assert!(StubCompressor.decompress(b"nope", 100).is_err());
        assert!(StubCompressor.decompress(b"z1\x05", 100).is_err());
        let mut lie = z.clone();
        lie.pop();
        assert!(StubCompressor.decompress(&lie, 100).is_err());
        assert_eq!(
            StubCompressor
                .decompress(&StubCompressor.compress(b"", 3).unwrap(), 0)
                .unwrap(),
            b""
        );
    }
}
