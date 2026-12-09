//! `photopress-core`: ports, codec and pipeline orchestration over `photopress-domain` types.
//! Depends only on `photopress-domain`; never on adapters or bindings.

pub mod cbor;
pub mod chain;
pub mod codec;
pub mod confirm;
pub mod error;
pub mod hash;
pub mod headcodec;
pub mod journal;
pub mod layout;
pub mod manifest;
pub mod pack_error;
pub mod pipeline;
pub mod ports;
pub mod probe;
pub mod rate;
pub mod ratemath;
pub mod reader;
pub mod resume;
pub mod round2;
pub mod seal;
pub mod sniff;
#[cfg(test)]
pub(crate) mod testutil;

pub use error::CoreError;
