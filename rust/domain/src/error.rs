//! Error codes and the domain/port error enums.
//! Errors carry ids and step names, never bytes, keys or GPS (ERROR_HANDLING.md).

use std::fmt;

/// Stable error codes crossing FFI/HTTP boundaries. Numbers are fixed once; new codes only append.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    CorruptImage = 1,
    TooLarge = 2,
    EncodeFailed = 3,
    OverSizeCap = 4,
    BadSignature = 5,
    ChainBroken = 6,
    ChunkChecksum = 7,
    TornRecord = 8,
    StorageFull = 9,
    InvalidSettings = 10,
    UnsupportedVersion = 11,
    Malformed = 12,
    UnsupportedFormat = 13,
}

impl ErrorCode {
    pub const fn as_u16(self) -> u16 {
        // Lossless: repr(u16) guarantees the discriminant fits in u16.
        #[allow(clippy::as_conversions)]
        {
            self as u16
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::CorruptImage => "CorruptImage",
            ErrorCode::TooLarge => "TooLarge",
            ErrorCode::EncodeFailed => "EncodeFailed",
            ErrorCode::OverSizeCap => "OverSizeCap",
            ErrorCode::BadSignature => "BadSignature",
            ErrorCode::ChainBroken => "ChainBroken",
            ErrorCode::ChunkChecksum => "ChunkChecksum",
            ErrorCode::TornRecord => "TornRecord",
            ErrorCode::StorageFull => "StorageFull",
            ErrorCode::InvalidSettings => "InvalidSettings",
            ErrorCode::UnsupportedVersion => "UnsupportedVersion",
            ErrorCode::Malformed => "Malformed",
            ErrorCode::UnsupportedFormat => "UnsupportedFormat",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Invariant violations raised inside `photopress-domain`. Carries ids/step names only, never bytes/keys/GPS.
#[derive(thiserror::Error)]
pub enum DomainError {
    #[error("corrupt image at step {step}")]
    CorruptImage { step: &'static str },
    #[error("value too large for {field}")]
    TooLarge { field: &'static str },
    #[error("invalid id for {kind}")]
    InvalidId { kind: &'static str },
    /// A caller-supplied setting is out of range (the photo is not at fault).
    #[error("invalid setting {field}")]
    InvalidSettings { field: &'static str },
    /// A declared size or count exceeds a configured limit (checked before allocating).
    #[error("over size cap for {field}")]
    OverSizeCap { field: &'static str },
    /// `head.v` or `format_version` is not accepted by this reader.
    #[error("unsupported version in {field}")]
    UnsupportedVersion { field: &'static str },
    /// Structurally bad head, manifest or preamble (never a signature or checksum failure).
    #[error("malformed {step}")]
    Malformed { step: &'static str },
    /// The input is not an image format this engine can decode (never a corrupt file).
    #[error("unsupported format at step {step}")]
    UnsupportedFormat { step: &'static str },
}

impl DomainError {
    pub const fn code(&self) -> ErrorCode {
        match self {
            DomainError::CorruptImage { .. } => ErrorCode::CorruptImage,
            DomainError::TooLarge { .. } => ErrorCode::TooLarge,
            DomainError::InvalidId { .. } => ErrorCode::CorruptImage,
            DomainError::InvalidSettings { .. } => ErrorCode::InvalidSettings,
            DomainError::OverSizeCap { .. } => ErrorCode::OverSizeCap,
            DomainError::UnsupportedVersion { .. } => ErrorCode::UnsupportedVersion,
            DomainError::Malformed { .. } => ErrorCode::Malformed,
            DomainError::UnsupportedFormat { .. } => ErrorCode::UnsupportedFormat,
        }
    }
}

// Custom Debug: redact, never derive (would leak nothing here today, but keep the rule explicit
// so future fields with payloads do not slip past a derive).
impl fmt::Debug for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DomainError::CorruptImage { step } => {
                f.debug_struct("CorruptImage").field("step", step).finish()
            }
            DomainError::TooLarge { field } => {
                f.debug_struct("TooLarge").field("field", field).finish()
            }
            DomainError::InvalidId { kind } => {
                f.debug_struct("InvalidId").field("kind", kind).finish()
            }
            DomainError::InvalidSettings { field } => f
                .debug_struct("InvalidSettings")
                .field("field", field)
                .finish(),
            DomainError::OverSizeCap { field } => {
                f.debug_struct("OverSizeCap").field("field", field).finish()
            }
            DomainError::UnsupportedVersion { field } => f
                .debug_struct("UnsupportedVersion")
                .field("field", field)
                .finish(),
            DomainError::Malformed { step } => {
                f.debug_struct("Malformed").field("step", step).finish()
            }
            DomainError::UnsupportedFormat { step } => f
                .debug_struct("UnsupportedFormat")
                .field("step", step)
                .finish(),
        }
    }
}

/// Adapter-side failures (IO, codec, signer, store); carries an `ErrorCode`.
#[derive(thiserror::Error)]
pub enum PortError {
    #[error("decode failed at step {step}")]
    DecodeFailed { step: &'static str },
    #[error("unsupported format at step {step}")]
    UnsupportedFormat { step: &'static str },
    #[error("encode failed at step {step}")]
    EncodeFailed { step: &'static str },
    #[error("signature invalid for record {record_id}")]
    BadSignature { record_id: String },
    #[error("signed chain broken at record {record_id}")]
    ChainBroken { record_id: String },
    #[error("chunk checksum mismatch for record {record_id}")]
    ChunkChecksum { record_id: String },
    #[error("torn record {record_id}")]
    TornRecord { record_id: String },
    #[error("storage full")]
    StorageFull,
    /// A `DomainError` surfaced through a port boundary. Carries the original `ErrorCode`
    /// (never remapped) plus the step name; never the domain payload itself.
    #[error("domain error at step {step}")]
    Domain { code: ErrorCode, step: &'static str },
}

impl PortError {
    pub const fn code(&self) -> ErrorCode {
        match self {
            PortError::DecodeFailed { .. } => ErrorCode::CorruptImage,
            PortError::UnsupportedFormat { .. } => ErrorCode::UnsupportedFormat,
            PortError::EncodeFailed { .. } => ErrorCode::EncodeFailed,
            PortError::BadSignature { .. } => ErrorCode::BadSignature,
            PortError::ChainBroken { .. } => ErrorCode::ChainBroken,
            PortError::ChunkChecksum { .. } => ErrorCode::ChunkChecksum,
            PortError::TornRecord { .. } => ErrorCode::TornRecord,
            PortError::StorageFull => ErrorCode::StorageFull,
            PortError::Domain { code, .. } => *code,
        }
    }
}

impl fmt::Debug for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PortError::DecodeFailed { step } => {
                f.debug_struct("DecodeFailed").field("step", step).finish()
            }
            PortError::UnsupportedFormat { step } => f
                .debug_struct("UnsupportedFormat")
                .field("step", step)
                .finish(),
            PortError::EncodeFailed { step } => {
                f.debug_struct("EncodeFailed").field("step", step).finish()
            }
            PortError::BadSignature { record_id } => f
                .debug_struct("BadSignature")
                .field("record_id", record_id)
                .finish(),
            PortError::ChainBroken { record_id } => f
                .debug_struct("ChainBroken")
                .field("record_id", record_id)
                .finish(),
            PortError::ChunkChecksum { record_id } => f
                .debug_struct("ChunkChecksum")
                .field("record_id", record_id)
                .finish(),
            PortError::TornRecord { record_id } => f
                .debug_struct("TornRecord")
                .field("record_id", record_id)
                .finish(),
            PortError::StorageFull => f.debug_struct("StorageFull").finish(),
            PortError::Domain { code, step } => f
                .debug_struct("Domain")
                .field("code", code)
                .field("step", step)
                .finish(),
        }
    }
}

impl From<DomainError> for PortError {
    /// Preserves the original `ErrorCode` across the conversion (never remaps it);
    /// see `PortError::Domain`.
    fn from(e: DomainError) -> Self {
        let code = e.code();
        let step = match e {
            DomainError::CorruptImage { step } => step,
            DomainError::TooLarge { field } => field,
            DomainError::InvalidId { kind } => kind,
            DomainError::InvalidSettings { field } => field,
            DomainError::OverSizeCap { field } => field,
            DomainError::UnsupportedVersion { field } => field,
            DomainError::Malformed { step } => step,
            DomainError::UnsupportedFormat { step } => step,
        };
        PortError::Domain { code, step }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_code_table() {
        let cases = [
            (ErrorCode::CorruptImage, 1u16, "CorruptImage"),
            (ErrorCode::TooLarge, 2, "TooLarge"),
            (ErrorCode::EncodeFailed, 3, "EncodeFailed"),
            (ErrorCode::OverSizeCap, 4, "OverSizeCap"),
            (ErrorCode::BadSignature, 5, "BadSignature"),
            (ErrorCode::ChainBroken, 6, "ChainBroken"),
            (ErrorCode::ChunkChecksum, 7, "ChunkChecksum"),
            (ErrorCode::TornRecord, 8, "TornRecord"),
            (ErrorCode::StorageFull, 9, "StorageFull"),
            (ErrorCode::InvalidSettings, 10, "InvalidSettings"),
            (ErrorCode::UnsupportedVersion, 11, "UnsupportedVersion"),
            (ErrorCode::Malformed, 12, "Malformed"),
            (ErrorCode::UnsupportedFormat, 13, "UnsupportedFormat"),
        ];
        for (code, num, name) in cases {
            assert_eq!(code.as_u16(), num);
            assert_eq!(code.as_str(), name);
            assert_eq!(code.to_string(), name);
        }
    }

    #[test]
    fn domain_error_code_mapping() {
        assert_eq!(
            DomainError::CorruptImage { step: "decode" }.code(),
            ErrorCode::CorruptImage
        );
        assert_eq!(
            DomainError::TooLarge { field: "width" }.code(),
            ErrorCode::TooLarge
        );
    }

    #[test]
    fn port_error_code_mapping() {
        assert_eq!(PortError::StorageFull.code(), ErrorCode::StorageFull);
        assert_eq!(
            PortError::BadSignature {
                record_id: "r1".into()
            }
            .code(),
            ErrorCode::BadSignature
        );
    }

    #[test]
    fn unsupported_format_maps_to_13_not_corrupt() {
        assert_eq!(
            DomainError::UnsupportedFormat { step: "sniff" }.code(),
            ErrorCode::UnsupportedFormat
        );
        assert_eq!(
            PortError::UnsupportedFormat { step: "sniff" }
                .code()
                .as_u16(),
            13
        );
    }

    #[test]
    fn domain_error_display_leaks_no_payload() {
        let e = DomainError::CorruptImage { step: "decode" };
        let msg = e.to_string();
        assert!(!msg.contains("gps"));
        assert!(msg.contains("decode"));
    }

    #[test]
    fn domain_error_code_preserved_through_port_error() {
        fn check(e: DomainError) {
            let want = e.code();
            let port: PortError = e.into();
            assert_eq!(port.code(), want);
        }
        check(DomainError::CorruptImage { step: "decode" });
        check(DomainError::TooLarge { field: "width" });
        check(DomainError::InvalidId { kind: "PhotoId" });
        check(DomainError::InvalidSettings { field: "threads" });
        check(DomainError::OverSizeCap { field: "photos" });
        check(DomainError::UnsupportedVersion { field: "head.v" });
        check(DomainError::Malformed { step: "head" });
        check(DomainError::UnsupportedFormat { step: "sniff" });
    }

    #[test]
    fn port_error_debug_leaks_only_ids_and_steps() {
        let e = PortError::BadSignature {
            record_id: "record-42".into(),
        };
        let dbg = format!("{e:?}");
        assert!(dbg.contains("record-42"));
        // Debug never carries raw bytes/keys: the enum has no such fields to begin with,
        // this assertion documents the invariant for future variants.
        assert!(!dbg.contains("lat"));
        assert!(!dbg.contains("lon"));
    }
}
