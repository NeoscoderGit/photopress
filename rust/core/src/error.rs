//! `CoreError`: pipeline error wrapping `DomainError`/`PortError` via `From`.

use photopress_domain::{DomainError, ErrorCode, PortError};
use std::fmt;

#[derive(thiserror::Error)]
pub enum CoreError {
    #[error("domain error at step {step}")]
    Domain {
        #[source]
        source: DomainError,
        step: &'static str,
    },
    #[error("port error at step {step}")]
    Port {
        #[source]
        source: PortError,
        step: &'static str,
    },
}

impl CoreError {
    pub const fn code(&self) -> ErrorCode {
        match self {
            CoreError::Domain { source, .. } => source.code(),
            CoreError::Port { source, .. } => source.code(),
        }
    }
}

impl fmt::Debug for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CoreError::Domain { source, step } => f
                .debug_struct("Domain")
                .field("source", source)
                .field("step", step)
                .finish(),
            CoreError::Port { source, step } => f
                .debug_struct("Port")
                .field("source", source)
                .field("step", step)
                .finish(),
        }
    }
}

impl From<DomainError> for CoreError {
    fn from(source: DomainError) -> Self {
        CoreError::Domain {
            source,
            step: "unspecified",
        }
    }
}

impl From<PortError> for CoreError {
    fn from(source: PortError) -> Self {
        CoreError::Port {
            source,
            step: "unspecified",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_error_code_delegates() {
        let e: CoreError = PortError::StorageFull.into();
        assert_eq!(e.code(), ErrorCode::StorageFull);
    }

    #[test]
    fn core_error_display_leaks_no_payload() {
        let e: CoreError = DomainError::CorruptImage { step: "decode" }.into();
        let msg = e.to_string();
        assert!(!msg.contains("gps"));
    }

    #[test]
    fn domain_error_code_preserved_through_core_error_and_port_error() {
        fn check(e_for_core: DomainError, e_for_port: DomainError) {
            let want = e_for_core.code();
            let via_core: CoreError = e_for_core.into();
            assert_eq!(via_core.code(), want);
            let via_port: PortError = e_for_port.into();
            assert_eq!(via_port.code(), want);
        }
        check(
            DomainError::CorruptImage { step: "decode" },
            DomainError::CorruptImage { step: "decode" },
        );
        check(
            DomainError::TooLarge { field: "width" },
            DomainError::TooLarge { field: "width" },
        );
        check(
            DomainError::InvalidId { kind: "PhotoId" },
            DomainError::InvalidId { kind: "PhotoId" },
        );
    }

    /// Every variant, wrapped both ways, through `Display` and `Debug`.
    #[test]
    fn every_error_variant_leaks_no_bytes_keys_or_gps() {
        let id = || String::from("0123456789abcdef");
        let domain = || {
            vec![
                DomainError::CorruptImage { step: "decode" },
                DomainError::TooLarge { field: "width" },
                DomainError::InvalidId { kind: "PhotoId" },
                DomainError::InvalidSettings { field: "threads" },
                DomainError::OverSizeCap { field: "photos" },
                DomainError::UnsupportedVersion { field: "head.v" },
                DomainError::Malformed { step: "head" },
                DomainError::UnsupportedFormat { step: "sniff" },
            ]
        };
        let port = || {
            vec![
                PortError::DecodeFailed { step: "jpeg" },
                PortError::EncodeFailed { step: "avif" },
                PortError::UnsupportedFormat { step: "sniff" },
                PortError::BadSignature { record_id: id() },
                PortError::ChainBroken { record_id: id() },
                PortError::ChunkChecksum { record_id: id() },
                PortError::TornRecord { record_id: id() },
                PortError::StorageFull,
                PortError::Domain {
                    code: ErrorCode::Malformed,
                    step: "head",
                },
            ]
        };
        let mut all: Vec<CoreError> = Vec::new();
        for e in domain() {
            all.push(CoreError::Domain {
                source: e,
                step: "pipeline",
            });
        }
        for e in port() {
            all.push(CoreError::Port {
                source: e,
                step: "pipeline",
            });
        }
        let mut texts: Vec<String> = Vec::new();
        for e in domain() {
            texts.push(format!("{e} | {e:?}"));
        }
        for e in port() {
            texts.push(format!("{e} | {e:?}"));
        }
        for e in &all {
            texts.push(format!("{e} | {e:?}"));
        }
        assert_eq!(all.len(), 17);
        for t in texts {
            let l = t.to_ascii_lowercase();
            // No GPS digits, key material markers, raw byte dumps or coordinates.
            for bad in [
                "54.321", "31.987", "23.81", "90.41", "secret", "private", "0x", "[", "lat", "lon",
            ] {
                assert!(!l.contains(bad), "{bad:?} in {t}");
            }
            // Never a long hex run beyond the 16-char record id (no digests or keys).
            let longest = l
                .split(|c: char| !c.is_ascii_hexdigit())
                .map(str::len)
                .max()
                .unwrap_or(0);
            assert!(longest <= 16, "long hex run in {t}");
        }
    }
}
