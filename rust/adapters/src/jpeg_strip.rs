//! Streaming box downscale by an integer factor (D6): rows are pushed one at a
//! time, so a source that is still huge after the largest DCT scale (1/8) never
//! exists in memory at that size. The output (rounded box average) is later
//! resampled to the final edge by the `Resizer` port.

use photopress_domain::{OutputFrame, PixelBuf};

/// What the decoder scales towards: a fixed long edge, or an output frame whose fitted long
/// edge for the source size is the target (`raise-output-to-fhd` D1).
#[derive(Debug, Clone, Copy)]
pub enum ScaleTarget {
    Long(u32),
    Frame(OutputFrame),
}

impl ScaleTarget {
    /// Long edge to scale towards for a `w` x `h` source. The fit is symmetric under an axis
    /// swap, so the EXIF orientation does not change it.
    pub fn long_edge_for(self, w: u32, h: u32) -> u32 {
        match self {
            ScaleTarget::Long(l) => l,
            ScaleTarget::Frame(f) => {
                let (fw, fh) = f.fit(w, h);
                fw.max(fh)
            }
        }
    }
}

impl From<u32> for ScaleTarget {
    fn from(l: u32) -> Self {
        ScaleTarget::Long(l)
    }
}

/// Largest decoded buffer, in pixels, the reduction aims for (15 MB of RGB8).
pub const MAX_DECODED_PIXELS: u64 = 5_000_000;

/// Smallest integer factor `k >= 1` that brings `w x h` within
/// `MAX_DECODED_PIXELS`, never going below `target_long_edge` on the long edge.
pub fn reduction_factor(w: u32, h: u32, target_long_edge: u32) -> u32 {
    let long = w.max(h);
    let ceiling = (long / target_long_edge.max(1)).max(1);
    let mut k: u32 = 1;
    while k < ceiling && u64::from(w / k) * u64::from(h / k) > MAX_DECODED_PIXELS {
        k += 1;
    }
    k
}

/// Accumulates `k` input rows into one output row of `in_w / k` pixels.
pub struct StripReducer {
    k: usize,
    out_w: usize,
    out_h: usize,
    acc: Vec<u32>,
    rows_in_acc: usize,
    rows_done: usize,
    out: Vec<u8>,
}

impl StripReducer {
    /// `k >= 1`; the output is `floor(in_w / k) x floor(in_h / k)`.
    pub fn new(in_w: u32, in_h: u32, k: u32) -> Self {
        let k = usize::try_from(k.max(1)).unwrap_or(1);
        let out_w = usize::try_from(in_w).unwrap_or(0) / k;
        let out_h = usize::try_from(in_h).unwrap_or(0) / k;
        StripReducer {
            k,
            out_w,
            out_h,
            acc: vec![0; out_w.saturating_mul(3)],
            rows_in_acc: 0,
            rows_done: 0,
            out: Vec::new(),
        }
    }

    /// Adds one input row of packed RGB8 (`in_w * 3` bytes; extra bytes ignored).
    /// Rows beyond `out_h * k` are dropped.
    pub fn push_row(&mut self, row: &[u8]) {
        if self.rows_done >= self.out_h {
            return;
        }
        if self.k == 1 {
            self.out
                .extend_from_slice(row.get(..self.out_w.saturating_mul(3)).unwrap_or(row));
            self.rows_done += 1;
            return;
        }
        let step = self.k.saturating_mul(3);
        for (acc3, group) in self
            .acc
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(row.chunks_exact(step).take(self.out_w))
        {
            for px in group.as_chunks::<3>().0 {
                for (a, v) in acc3.iter_mut().zip(px) {
                    *a += u32::from(*v);
                }
            }
        }
        self.rows_in_acc += 1;
        if self.rows_in_acc == self.k {
            let div = u32::try_from(self.k.saturating_mul(self.k)).unwrap_or(u32::MAX);
            for a in &mut self.acc {
                let v = (*a + div / 2) / div;
                self.out.push(u8::try_from(v).unwrap_or(u8::MAX));
                *a = 0;
            }
            self.rows_in_acc = 0;
            self.rows_done += 1;
        }
    }

    /// The reduced image (its height is the number of complete rows produced).
    pub fn finish(self) -> PixelBuf {
        let w = u32::try_from(self.out_w).unwrap_or(0);
        let h = u32::try_from(self.rows_done).unwrap_or(0);
        PixelBuf::rgb8(w, h, self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor_is_one_when_small_or_target_huge() {
        assert_eq!(reduction_factor(2000, 1500, 1280), 1);
        assert_eq!(reduction_factor(7500, 7500, u32::MAX), 1);
    }

    #[test]
    fn factor_bounds_pixels_but_not_below_target() {
        // 7500^2 = 56 MP: k = 4 gives 1875^2 = 3.5 MP <= 5 MP.
        assert_eq!(reduction_factor(7500, 7500, 1280), 4);
        // Target 3000 allows at most k = 2 (7500 / 3000), even though still > 5 MP.
        assert_eq!(reduction_factor(7500, 7500, 3000), 2);
    }

    #[test]
    fn box_average_and_floor_dims() {
        // 5x5 input, k = 2 -> 2x2 output; the fifth row and column are dropped.
        let mut r = StripReducer::new(5, 5, 2);
        for y in 0..5u8 {
            let row: Vec<u8> = (0..5u8).flat_map(|x| [x * 10 + y, 0, 255]).collect();
            r.push_row(&row);
        }
        let px = r.finish();
        assert_eq!((px.width, px.height), (2, 2));
        assert_eq!(px.data.len(), 12);
        // Top-left box: x 0..2, y 0..2 -> mean of R = (0+1+10+11)/4 = 5.5 -> 6.
        assert_eq!(px.data.first(), Some(&6));
        assert_eq!(px.data.get(1), Some(&0));
        assert_eq!(px.data.get(2), Some(&255));
    }

    #[test]
    fn identity_factor_copies_rows() {
        let mut r = StripReducer::new(2, 2, 1);
        r.push_row(&[1, 2, 3, 4, 5, 6]);
        r.push_row(&[7, 8, 9, 10, 11, 12]);
        let px = r.finish();
        assert_eq!((px.width, px.height), (2, 2));
        assert_eq!(px.data, (1..=12).collect::<Vec<u8>>());
    }
}
