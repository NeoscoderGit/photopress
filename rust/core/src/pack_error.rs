//! `PackError`: the error of the sync-pack pipeline (build, journal, seal, read).
//! Carries a stable `ErrorCode`, a step name and ids/offsets only: never photo bytes, keys or GPS.

use photopress_domain::pack::hex_id;
use photopress_domain::{DomainError, ErrorCode, PortError};
use std::fmt;

#[derive(Clone, PartialEq, Eq)]
pub struct PackError {
    pub code: ErrorCode,
    pub step: &'static str,
    pub record_id: Option<[u8; 16]>,
    pub photo_id: Option<u16>,
    /// Chunk number for `ChunkChecksum`.
    pub chunk: Option<u64>,
    /// Byte offset (journal offset of a torn record).
    pub offset: Option<u64>,
}

impl PackError {
    pub const fn new(code: ErrorCode, step: &'static str) -> Self {
        Self {
            code,
            step,
            record_id: None,
            photo_id: None,
            chunk: None,
            offset: None,
        }
    }

    pub const fn record(mut self, id: [u8; 16]) -> Self {
        self.record_id = Some(id);
        self
    }

    pub const fn photo(mut self, id: u16) -> Self {
        self.photo_id = Some(id);
        self
    }

    pub const fn chunk(mut self, n: u64) -> Self {
        self.chunk = Some(n);
        self
    }

    pub const fn at(mut self, offset: u64) -> Self {
        self.offset = Some(offset);
        self
    }

    pub const fn code(&self) -> ErrorCode {
        self.code
    }
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}", self.code, self.step)?;
        if let Some(id) = &self.record_id {
            write!(f, " record {}", hex_id(id))?;
        }
        if let Some(p) = self.photo_id {
            write!(f, " photo {p}")?;
        }
        if let Some(c) = self.chunk {
            write!(f, " chunk {c}")?;
        }
        if let Some(o) = self.offset {
            write!(f, " offset {o}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for PackError {}

impl From<DomainError> for PackError {
    fn from(e: DomainError) -> Self {
        let step = match e {
            DomainError::CorruptImage { step }
            | DomainError::Malformed { step }
            | DomainError::UnsupportedFormat { step } => step,
            DomainError::TooLarge { field }
            | DomainError::InvalidSettings { field }
            | DomainError::OverSizeCap { field }
            | DomainError::UnsupportedVersion { field } => field,
            DomainError::InvalidId { kind } => kind,
        };
        Self::new(e.code(), step)
    }
}

/// Maps a port failure at `step`, keeping its code (`StorageFull` stays `StorageFull`).
pub fn port(step: &'static str) -> impl FnOnce(PortError) -> PackError {
    move |e| PackError::new(e.code(), step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_error_keeps_code_and_display_has_no_payload() {
        let e = port("append")(PortError::StorageFull);
        assert_eq!(e.code(), ErrorCode::StorageFull);
        let e = PackError::new(ErrorCode::ChunkChecksum, "chunk").chunk(5);
        assert_eq!(e.to_string(), "ChunkChecksum at chunk chunk 5");
        let e = PackError::new(ErrorCode::BadSignature, "sig")
            .record([0xAB; 16])
            .photo(2);
        assert!(e.to_string().contains("record abab"));
    }

    #[test]
    fn domain_error_code_is_kept() {
        let e: PackError = DomainError::Malformed { step: "head" }.into();
        assert_eq!((e.code(), e.step), (ErrorCode::Malformed, "head"));
    }
}
