//! Validating value types: content digest and ids (2.3).

use crate::error::DomainError;
use std::fmt;

/// A SHA-256 digest: exactly 32 bytes, validated at construction.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub fn new(bytes: &[u8]) -> Result<Self, DomainError> {
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| DomainError::TooLarge { field: "sha256" })?;
        Ok(Self(arr))
    }

    /// Infallible construction from an exact 32-byte array.
    pub const fn from_array(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

// Custom Debug: never print digest bytes raw; show length/kind only.
impl fmt::Debug for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sha256Digest").field("len", &32).finish()
    }
}

/// A non-empty photo identifier.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PhotoId(String);

impl PhotoId {
    pub fn new(id: impl Into<String>) -> Result<Self, DomainError> {
        let id = id.into();
        if id.is_empty() {
            return Err(DomainError::InvalidId { kind: "PhotoId" });
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PhotoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PhotoId").field(&self.0).finish()
    }
}

/// A non-empty record identifier (round/visit record).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RecordId(String);

impl RecordId {
    pub fn new(id: impl Into<String>) -> Result<Self, DomainError> {
        let id = id.into();
        if id.is_empty() {
            return Err(DomainError::InvalidId { kind: "RecordId" });
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RecordId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RecordId").field(&self.0).finish()
    }
}

/// A non-empty user identifier.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct UserId(String);

impl UserId {
    pub fn new(id: impl Into<String>) -> Result<Self, DomainError> {
        let id = id.into();
        if id.is_empty() {
            return Err(DomainError::InvalidId { kind: "UserId" });
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UserId").field(&self.0).finish()
    }
}

/// A non-empty device identifier.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

impl DeviceId {
    pub fn new(id: impl Into<String>) -> Result<Self, DomainError> {
        let id = id.into();
        if id.is_empty() {
            return Err(DomainError::InvalidId { kind: "DeviceId" });
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DeviceId").field(&self.0).finish()
    }
}

/// A non-empty outlet identifier.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct OutletId(String);

impl OutletId {
    pub fn new(id: impl Into<String>) -> Result<Self, DomainError> {
        let id = id.into();
        if id.is_empty() {
            return Err(DomainError::InvalidId { kind: "OutletId" });
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for OutletId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OutletId").field(&self.0).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_digest_validates_length() {
        assert!(Sha256Digest::new(&[0u8; 32]).is_ok());
        assert!(Sha256Digest::new(&[0u8; 31]).is_err());
        assert!(Sha256Digest::new(&[0u8; 33]).is_err());
    }

    #[test]
    fn sha256_digest_debug_hides_bytes() {
        let d = Sha256Digest::new(&[0xABu8; 32]).unwrap();
        let dbg = format!("{d:?}");
        assert!(!dbg.contains("171")); // 0xAB decimal, would appear if bytes were printed
    }

    #[test]
    fn photo_id_rejects_empty() {
        assert!(PhotoId::new("p1").is_ok());
        assert!(PhotoId::new("").is_err());
    }

    #[test]
    fn record_id_rejects_empty() {
        assert!(RecordId::new("r1").is_ok());
        assert!(RecordId::new("").is_err());
    }

    #[test]
    fn user_device_outlet_ids_reject_empty() {
        assert_eq!(UserId::new("u1").unwrap().as_str(), "u1");
        assert_eq!(DeviceId::new("d1").unwrap().as_str(), "d1");
        assert_eq!(OutletId::new("o1").unwrap().as_str(), "o1");
        assert!(UserId::new("").is_err());
        assert!(DeviceId::new("").is_err());
        assert!(OutletId::new("").is_err());
    }
}
