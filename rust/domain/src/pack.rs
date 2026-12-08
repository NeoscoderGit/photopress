//! Sync-pack domain types (PACK_FORMAT.md): record head, photo entries, preamble, store names.
//! Pure data and validation: no IO, no hashing, no CBOR (the codec lives in core/adapters).
//! Validation follows the verification order of PACK_FORMAT s5: version, limits, then structure.
//! Errors carry field/step names only, never ids' bytes, keys or GPS.

use crate::error::DomainError;
use crate::ids::{DeviceId, Sha256Digest};
use crate::settings::PackSettings;

/// Current format version N (`head.v` and `format_version` are the same integer).
pub const FORMAT_VERSION: u16 = 1;
/// Fixed preamble size in bytes.
pub const PREAMBLE_LEN: usize = 128;
/// Preamble magic.
pub const PREAMBLE_MAGIC: [u8; 4] = *b"IEPK";

/// Longest `device_id` in bytes (PACK_FORMAT s1).
const MAX_DEVICE_ID_BYTES: usize = 64;
/// Longest store name in bytes.
const MAX_STORE_NAME_BYTES: usize = 128;

/// Accepts N and N-1; 0 is never valid (so with N = 1 only 1 passes).
pub fn check_version(v: u64, field: &'static str) -> Result<(), DomainError> {
    let n = u64::from(FORMAT_VERSION);
    let oldest = n.saturating_sub(1).max(1);
    if (oldest..=n).contains(&v) {
        Ok(())
    } else {
        Err(DomainError::UnsupportedVersion { field })
    }
}

/// Lower-case hex of an id, for errors and logs (ids only, never keys or photo bytes).
pub fn hex_id(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// How a photo's layers combine. v1 writers always use `Single`; unknown values are opaque (D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assembly {
    /// Value 0: one layer, equal to the evidence file.
    Single,
    /// Value [`Assembly::SPLIT`]: layer 0 is a standalone base, layer 1 holds the remainder of one
    /// layered file (`add-layered-base-layers` D2). Reserved: the engine writes it only when a
    /// layered encoder exists; `rebuild_full` reports it as unsupported until then.
    Split,
    /// Value [`Assembly::SEPARATE`]: layer 0 is an independent thumbnail, layer 1 is the complete
    /// evidence file (so `photo_sha256` equals the layer-1 digest).
    Separate,
    /// Any other value: verified but not interpreted. Never holds a value with its own variant
    /// (see [`Assembly::from_u64`]).
    Opaque(u64),
}

impl Assembly {
    /// Wire value of [`Assembly::Split`]. Chosen clear of the small values test vectors use as
    /// "unknown"; no `format_version` change: older readers treat it as opaque.
    pub const SPLIT: u64 = 16;
    /// Wire value of [`Assembly::Separate`].
    pub const SEPARATE: u64 = 17;

    pub const fn from_u64(v: u64) -> Self {
        match v {
            0 => Assembly::Single,
            Self::SPLIT => Assembly::Split,
            Self::SEPARATE => Assembly::Separate,
            other => Assembly::Opaque(other),
        }
    }

    pub const fn as_u64(self) -> u64 {
        match self {
            Assembly::Single => 0,
            Assembly::Split => Self::SPLIT,
            Assembly::Separate => Self::SEPARATE,
            Assembly::Opaque(v) => v,
        }
    }
}

/// One layer blob: length and SHA-256; position in `PhotoEntry::layers` is the layer index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerRef {
    pub len: u32,
    pub sha256: Sha256Digest,
}

/// One photo in a record head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoEntry {
    /// Index of the photo within its record, unique per record.
    pub photo_id: u16,
    /// SHA-256 of the final evidence file bytes round 1 returned.
    pub photo_sha256: Sha256Digest,
    pub assembly: Assembly,
    pub layers: Vec<LayerRef>,
}

impl PhotoEntry {
    /// Limits first (`OverSizeCap`), then structure (`Malformed`).
    pub fn validate(&self, settings: &PackSettings) -> Result<(), DomainError> {
        let max_layers = usize::from(settings.max_layers.min(PackSettings::FORMAT_MAX_LAYERS));
        if self.layers.len() > max_layers {
            return Err(DomainError::OverSizeCap { field: "layers" });
        }
        if self.layers.is_empty() {
            return Err(DomainError::Malformed { step: "layers" });
        }
        if self.layers.iter().any(|l| l.len == 0) {
            return Err(DomainError::Malformed { step: "layer_len" });
        }
        if self.assembly == Assembly::Single {
            let ok = matches!(self.layers.as_slice(), [only] if only.sha256 == self.photo_sha256);
            if !ok {
                return Err(DomainError::Malformed {
                    step: "assembly_layers",
                });
            }
        }
        Ok(())
    }
}

/// The signed head of a record (hashed and signed as stored bytes; this is the parsed form).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordHead {
    /// `v`: format version.
    pub version: u16,
    /// 16 random bytes, chosen once and reused on rebuild.
    pub record_id: [u8; 16],
    pub device_id: DeviceId,
    /// First 8 bytes of SHA-256 of the device public key's SPKI DER.
    pub key_id: [u8; 8],
    /// Previous `record_hash` of the same device; 32 zero bytes for the first.
    pub prev_hash: Sha256Digest,
    /// SHA-256 of the stored (compressed) manifest bytes.
    pub manifest_sha256: Sha256Digest,
    /// Length of the stored manifest.
    pub manifest_len: u32,
    pub photos: Vec<PhotoEntry>,
}

impl RecordHead {
    /// Sum of all layer lengths, `None` on overflow.
    pub fn blob_len(&self) -> Option<u64> {
        self.photos
            .iter()
            .flat_map(|p| p.layers.iter())
            .try_fold(0u64, |acc, l| acc.checked_add(u64::from(l.len)))
    }

    /// Verification steps 1 and 2 plus structure: version, limits (before allocation), then shape.
    pub fn validate(&self, settings: &PackSettings) -> Result<(), DomainError> {
        check_version(u64::from(self.version), "head.v")?;
        if self.photos.len() > usize::from(settings.max_photos) {
            return Err(DomainError::OverSizeCap { field: "photos" });
        }
        if self.manifest_len > settings.max_manifest_bytes {
            return Err(DomainError::OverSizeCap {
                field: "manifest_len",
            });
        }
        match self.blob_len() {
            Some(n) if n <= settings.max_pack_bytes => {}
            _ => return Err(DomainError::OverSizeCap { field: "blobs" }),
        }
        for p in &self.photos {
            if p.layers.len() > usize::from(settings.max_layers) {
                return Err(DomainError::OverSizeCap { field: "layers" });
            }
        }
        if self.device_id.as_str().len() > MAX_DEVICE_ID_BYTES {
            return Err(DomainError::Malformed { step: "device_id" });
        }
        if self.photos.is_empty() {
            return Err(DomainError::Malformed { step: "photos" });
        }
        if self.manifest_len == 0 {
            return Err(DomainError::Malformed {
                step: "manifest_len",
            });
        }
        for (i, p) in self.photos.iter().enumerate() {
            if self.photos.iter().take(i).any(|q| q.photo_id == p.photo_id) {
                return Err(DomainError::Malformed { step: "photo_id" });
            }
            p.validate(settings)?;
        }
        Ok(())
    }
}

/// The 128-byte preamble of a sealed pack, parsed (magic is implied by [`PREAMBLE_MAGIC`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackPreamble {
    pub format_version: u16,
    pub flags: u16,
    pub pack_id: [u8; 16],
    pub chunk_size: u32,
    pub record_count: u32,
    pub body_len: u64,
    pub summary_len: u64,
    pub base_len: u64,
    pub refine_len: u64,
    pub index_sha256: Sha256Digest,
    pub last_record_hash: Sha256Digest,
}

impl PackPreamble {
    /// Version, limits, then structure (PACK_FORMAT s4.1).
    pub fn validate(&self, settings: &PackSettings) -> Result<(), DomainError> {
        check_version(u64::from(self.format_version), "format_version")?;
        if self.record_count > settings.max_records {
            return Err(DomainError::OverSizeCap {
                field: "record_count",
            });
        }
        if self.body_len > settings.max_pack_bytes {
            return Err(DomainError::OverSizeCap { field: "body_len" });
        }
        if self.flags != 0 {
            return Err(DomainError::Malformed { step: "flags" });
        }
        if !(PackSettings::MIN_CHUNK_SIZE..=PackSettings::MAX_CHUNK_SIZE).contains(&self.chunk_size)
        {
            return Err(DomainError::Malformed { step: "chunk_size" });
        }
        let sum = self
            .summary_len
            .checked_add(self.base_len)
            .and_then(|s| s.checked_add(self.refine_len));
        if sum != Some(self.body_len) {
            return Err(DomainError::Malformed {
                step: "section_lengths",
            });
        }
        Ok(())
    }

    /// Number of chunk digests: `ceil(body_len / chunk_size)`; `None` when `chunk_size` is 0.
    pub fn chunk_count(&self) -> Option<u64> {
        let size = u64::from(self.chunk_size);
        (size != 0).then(|| self.body_len.div_ceil(size))
    }

    /// Byte offset where the body starts: `128 + 32 * chunk_count`; `None` on overflow.
    pub fn body_start(&self) -> Option<u64> {
        let index_bytes = self.chunk_count()?.checked_mul(32)?;
        index_bytes.checked_add(u64::try_from(PREAMBLE_LEN).ok()?)
    }
}

/// A validated name of a file in a `PackStore` (flat namespace, no path separators).
#[derive(Clone, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct StoreName(String);

impl StoreName {
    /// 1..=128 bytes of `[A-Za-z0-9._-]`, not `.` or `..`.
    pub fn new(name: impl Into<String>) -> Result<Self, DomainError> {
        let name = name.into();
        let ok = !name.is_empty()
            && name.len() <= MAX_STORE_NAME_BYTES
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if ok {
            Ok(Self(name))
        } else {
            Err(DomainError::InvalidId { kind: "StoreName" })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for StoreName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StoreName").field(&self.0).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn d(b: u8) -> Sha256Digest {
        Sha256Digest::from_array([b; 32])
    }

    fn photo(id: u16) -> PhotoEntry {
        PhotoEntry {
            photo_id: id,
            photo_sha256: d(7),
            assembly: Assembly::Single,
            layers: vec![LayerRef {
                len: 100,
                sha256: d(7),
            }],
        }
    }

    fn head() -> RecordHead {
        RecordHead {
            version: FORMAT_VERSION,
            record_id: [1; 16],
            device_id: DeviceId::new("dev-1").unwrap(),
            key_id: [2; 8],
            prev_hash: d(0),
            manifest_sha256: d(3),
            manifest_len: 50,
            photos: vec![photo(0), photo(1)],
        }
    }

    fn code(r: Result<(), DomainError>) -> Option<ErrorCode> {
        r.err().map(|e| e.code())
    }

    #[test]
    fn version_rule_accepts_only_n_and_n_minus_1() {
        assert!(check_version(1, "v").is_ok());
        for bad in [0u64, 2, 3, u64::MAX] {
            assert_eq!(
                check_version(bad, "v").unwrap_err().code(),
                ErrorCode::UnsupportedVersion
            );
        }
    }

    #[test]
    fn assembly_zero_is_always_single() {
        assert_eq!(Assembly::from_u64(0), Assembly::Single);
        assert_eq!(Assembly::from_u64(9), Assembly::Opaque(9));
        assert_eq!(Assembly::from_u64(16), Assembly::Split);
        assert_eq!(Assembly::from_u64(17), Assembly::Separate);
        assert_eq!(Assembly::Split.as_u64(), 16);
        assert_eq!(Assembly::Separate.as_u64(), 17);
        for v in [0u64, 1, 9, 16, 17, u64::MAX] {
            assert_eq!(Assembly::from_u64(v).as_u64(), v);
        }
    }

    #[test]
    fn valid_head_passes() {
        assert!(head().validate(&PackSettings::default()).is_ok());
        assert_eq!(head().blob_len(), Some(200));
    }

    #[test]
    fn head_table() {
        let s = PackSettings::default();
        let mut cases: Vec<(&str, RecordHead, ErrorCode)> = Vec::new();
        let mut h = head();
        h.version = 2;
        cases.push(("version 2", h, ErrorCode::UnsupportedVersion));
        let mut h = head();
        h.version = 0;
        cases.push(("version 0", h, ErrorCode::UnsupportedVersion));
        let mut h = head();
        h.photos = Vec::new();
        cases.push(("no photos", h, ErrorCode::Malformed));
        let mut h = head();
        h.photos = (0..256).map(photo).collect();
        cases.push(("256 photos", h, ErrorCode::OverSizeCap));
        let mut h = head();
        h.manifest_len = 1_048_577;
        cases.push(("manifest too big", h, ErrorCode::OverSizeCap));
        let mut h = head();
        h.manifest_len = 0;
        cases.push(("manifest empty", h, ErrorCode::Malformed));
        let mut h = head();
        h.photos = vec![photo(4), photo(4)];
        cases.push(("dup photo id", h, ErrorCode::Malformed));
        let mut h = head();
        h.device_id = DeviceId::new("x".repeat(65)).unwrap();
        cases.push(("long device", h, ErrorCode::Malformed));
        let mut h = head();
        if let Some(p) = h.photos.first_mut() {
            p.layers[0].len = u32::MAX;
            p.layers.push(LayerRef {
                len: u32::MAX,
                sha256: d(9),
            });
            p.assembly = Assembly::Opaque(1);
        }
        let mut s_small = s.clone();
        s_small.max_pack_bytes = 1000;
        assert_eq!(
            code(h.validate(&s_small)),
            Some(ErrorCode::OverSizeCap),
            "blobs over max_pack_bytes"
        );
        for (name, h, want) in cases {
            assert_eq!(code(h.validate(&s)), Some(want), "{name}");
        }
    }

    #[test]
    fn head_blob_len_overflow_is_none_and_capped() {
        let mut h = head();
        h.photos = (0..3)
            .map(|i| PhotoEntry {
                photo_id: i,
                photo_sha256: d(1),
                assembly: Assembly::Opaque(1),
                layers: vec![LayerRef {
                    len: u32::MAX,
                    sha256: d(1),
                }],
            })
            .collect();
        assert_eq!(h.blob_len(), Some(3 * u64::from(u32::MAX)));
        assert_eq!(
            code(h.validate(&PackSettings::default())),
            Some(ErrorCode::OverSizeCap)
        );
    }

    #[test]
    fn photo_entry_table() {
        let s = PackSettings::default();
        let layer = |len, b| LayerRef { len, sha256: d(b) };
        let mk = |assembly, layers: Vec<LayerRef>| PhotoEntry {
            photo_id: 0,
            photo_sha256: d(7),
            assembly,
            layers,
        };
        assert_eq!(
            code(mk(Assembly::Single, vec![layer(1, 7)]).validate(&s)),
            None
        );
        assert_eq!(
            code(mk(Assembly::Single, vec![layer(1, 8)]).validate(&s)),
            Some(ErrorCode::Malformed)
        );
        assert_eq!(
            code(mk(Assembly::Single, vec![layer(1, 7), layer(1, 7)]).validate(&s)),
            Some(ErrorCode::Malformed)
        );
        assert_eq!(
            code(mk(Assembly::Single, vec![]).validate(&s)),
            Some(ErrorCode::Malformed)
        );
        assert_eq!(
            code(mk(Assembly::Single, vec![layer(0, 7)]).validate(&s)),
            Some(ErrorCode::Malformed)
        );
        // Opaque assembly: layers are not interpreted, any digests pass.
        assert_eq!(
            code(mk(Assembly::Opaque(5), vec![layer(1, 1), layer(2, 2)]).validate(&s)),
            None
        );
        let nine: Vec<LayerRef> = (0..9).map(|_| layer(1, 1)).collect();
        assert_eq!(
            code(mk(Assembly::Opaque(5), nine).validate(&s)),
            Some(ErrorCode::OverSizeCap)
        );
    }

    fn preamble() -> PackPreamble {
        PackPreamble {
            format_version: 1,
            flags: 0,
            pack_id: [5; 16],
            chunk_size: 32_768,
            record_count: 2,
            body_len: 100_000,
            summary_len: 1_000,
            base_len: 99_000,
            refine_len: 0,
            index_sha256: d(1),
            last_record_hash: d(2),
        }
    }

    #[test]
    fn preamble_table() {
        let s = PackSettings::default();
        assert_eq!(code(preamble().validate(&s)), None);
        let cases: [(&str, PackPreamble, ErrorCode); 8] = [
            (
                "version",
                PackPreamble {
                    format_version: 2,
                    ..preamble()
                },
                ErrorCode::UnsupportedVersion,
            ),
            (
                "version0",
                PackPreamble {
                    format_version: 0,
                    ..preamble()
                },
                ErrorCode::UnsupportedVersion,
            ),
            (
                "flags",
                PackPreamble {
                    flags: 1,
                    ..preamble()
                },
                ErrorCode::Malformed,
            ),
            (
                "chunk small",
                PackPreamble {
                    chunk_size: 4095,
                    ..preamble()
                },
                ErrorCode::Malformed,
            ),
            (
                "chunk zero",
                PackPreamble {
                    chunk_size: 0,
                    ..preamble()
                },
                ErrorCode::Malformed,
            ),
            (
                "records",
                PackPreamble {
                    record_count: 4097,
                    ..preamble()
                },
                ErrorCode::OverSizeCap,
            ),
            (
                "body",
                PackPreamble {
                    body_len: 67_108_865,
                    ..preamble()
                },
                ErrorCode::OverSizeCap,
            ),
            (
                "sections",
                PackPreamble {
                    base_len: 5,
                    ..preamble()
                },
                ErrorCode::Malformed,
            ),
        ];
        for (name, p, want) in cases {
            assert_eq!(code(p.validate(&s)), Some(want), "{name}");
        }
        let wrap = PackPreamble {
            summary_len: u64::MAX,
            base_len: 2,
            ..preamble()
        };
        assert_eq!(code(wrap.validate(&s)), Some(ErrorCode::Malformed));
    }

    #[test]
    fn preamble_geometry() {
        let p = preamble();
        assert_eq!(p.chunk_count(), Some(4)); // ceil(100000 / 32768)
        assert_eq!(p.body_start(), Some(128 + 4 * 32));
        let empty = PackPreamble {
            body_len: 0,
            summary_len: 0,
            base_len: 0,
            ..preamble()
        };
        assert_eq!(empty.chunk_count(), Some(0));
        assert_eq!(empty.body_start(), Some(128));
        let exact = PackPreamble {
            body_len: 65_536,
            ..preamble()
        };
        assert_eq!(exact.chunk_count(), Some(2));
        let zero = PackPreamble {
            chunk_size: 0,
            ..preamble()
        };
        assert_eq!(zero.chunk_count(), None);
        assert_eq!(zero.body_start(), None);
    }

    #[test]
    fn store_name_rules() {
        for ok in ["day-1.iej", "a", "A_b.c-9", &"x".repeat(128)] {
            assert!(StoreName::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "a b",
            "é",
            "../x",
            &"x".repeat(129),
        ] {
            assert!(StoreName::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hex_id_is_lowercase_pairs() {
        assert_eq!(hex_id(&[0, 0xAB, 0xFF]), "00abff");
    }

    #[test]
    fn errors_name_fields_only() {
        let e = head().validate(&PackSettings {
            max_photos: 1,
            ..PackSettings::default()
        });
        let msg = format!("{} {:?}", e.as_ref().unwrap_err(), e.as_ref().unwrap_err());
        assert!(msg.contains("photos"));
        assert!(!msg.contains("dev-1"));
    }
}
