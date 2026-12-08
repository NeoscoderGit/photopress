//! Layer values returned by a layered encode (`add-layered-base-layers` D2). Plain data; the
//! digest and ordering rules live in the pack format and in `photopress-core`.

use std::fmt;

use crate::pack::Assembly;

/// One layer blob. Position in `LayeredImage::layers` is the layer index (0 = base).
#[derive(Clone, PartialEq, Eq)]
pub struct Layer {
    pub bytes: Vec<u8>,
}

// Manual Debug (privacy): byte length only, never the encoded bytes.
impl fmt::Debug for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Layer")
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// The layers of one photo plus how they combine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayeredImage {
    pub layers: Vec<Layer>,
    pub assembly: Assembly,
}

impl LayeredImage {
    /// Sum of all layer lengths: what the size cap applies to (spec "Size cap on the total").
    /// Saturates instead of overflowing.
    pub fn total_len(&self) -> usize {
        self.layers
            .iter()
            .fold(0usize, |acc, l| acc.saturating_add(l.bytes.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_len_sums_every_layer() {
        let img = LayeredImage {
            layers: vec![Layer { bytes: vec![0; 3] }, Layer { bytes: vec![0; 10] }],
            assembly: Assembly::Separate,
        };
        assert_eq!(img.total_len(), 13);
    }

    #[test]
    fn debug_shows_lengths_only() {
        let l = Layer {
            bytes: vec![0xAB; 4],
        };
        let text = format!("{l:?}");
        assert!(text.contains("len: 4"));
        assert!(!text.contains("171"));
    }
}
