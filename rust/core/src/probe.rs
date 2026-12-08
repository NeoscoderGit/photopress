//! Probe image for the rate policy (`fast-round-one` D3): a mosaic of full-resolution tiles
//! cut evenly from the fitted image. It keeps the real texture and noise of the photo (a
//! downscaled copy hides them), so bytes at a quality level scale to the full image with
//! about half the spread of a downscaled probe, at the cost of a small encode.

use photopress_domain::PixelBuf;

/// Mosaic of up to `grid` x `grid` tiles of `tile_w` x `tile_h` px, tile centres spread evenly
/// over `src` (fewer columns or rows on a narrow image, so tiles never overlap). `None` when
/// `src` is not packed RGB8, a size is zero, fewer than 2 columns or rows fit, or the mosaic
/// would be more than half of `src` (the caller then probes a downscaled copy or `src` itself).
pub fn mosaic(src: &PixelBuf, grid: u8, tile_w: u32, tile_h: u32) -> Option<PixelBuf> {
    if !src.is_packed_rgb8() || grid == 0 || tile_w == 0 || tile_h == 0 {
        return None;
    }
    let (w, h) = (
        usize::try_from(src.width).ok()?,
        usize::try_from(src.height).ok()?,
    );
    let (tw, th) = (usize::try_from(tile_w).ok()?, usize::try_from(tile_h).ok()?);
    // Tiles never overlap: at most `w / tw` columns and `h / th` rows, at least 2 of each.
    let (cols, rows) = (usize::from(grid).min(w / tw), usize::from(grid).min(h / th));
    if cols < 2 || rows < 2 {
        return None;
    }
    let (mw, mh) = (cols.checked_mul(tw)?, rows.checked_mul(th)?);
    if mw.checked_mul(mh)?.checked_mul(2)? > w.checked_mul(h)? {
        return None;
    }
    let row_bytes = w.checked_mul(3)?;
    let tile_row = tw.checked_mul(3)?;
    let mut data = Vec::with_capacity(mw.checked_mul(mh)?.checked_mul(3)?);
    for j in 0..rows {
        let cy = (2 * j + 1) * h / (2 * rows);
        let y0 = cy.saturating_sub(th / 2).min(h - th);
        for r in 0..th {
            for i in 0..cols {
                let cx = (2 * i + 1) * w / (2 * cols);
                let x0 = cx.saturating_sub(tw / 2).min(w - tw);
                let start = (y0 + r).checked_mul(row_bytes)?.checked_add(x0 * 3)?;
                data.extend_from_slice(src.data.get(start..start.checked_add(tile_row)?)?);
            }
        }
    }
    Some(PixelBuf::rgb8(
        u32::try_from(mw).ok()?,
        u32::try_from(mh).ok()?,
        data,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(x: u32, y: u32) -> [u8; 3] {
        [x % 251, y % 251, (x + y) % 251].map(|v| u8::try_from(v).unwrap_or(0))
    }

    /// Pixel (x, y) = (x % 251, y % 251, (x + y) % 251).
    fn img(w: u32, h: u32) -> PixelBuf {
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&px(x, y));
            }
        }
        PixelBuf::rgb8(w, h, data)
    }

    #[test]
    fn mosaic_has_the_grid_size_and_copies_real_pixels() {
        let src = img(1440, 1080);
        let m = mosaic(&src, 6, 96, 72).unwrap();
        assert_eq!((m.width, m.height), (576, 432));
        assert!(m.is_packed_rgb8());
        // Tile (0,0) is centred on (120, 90): its first pixel is (120-48, 90-36) = (72, 54).
        assert_eq!(m.data.get(..3), Some(&px(72, 54)[..]));
        // Tile (5,5) is centred on (1320, 990): its last pixel is (1367, 1025).
        let last = m.data.len() - 3;
        assert_eq!(m.data.get(last..), Some(&px(1367, 1025)[..]));
    }

    #[test]
    fn mosaic_declines_small_or_odd_inputs() {
        assert!(mosaic(&img(400, 300), 6, 96, 72).is_none()); // mosaic over half the image
        assert!(mosaic(&img(50, 300), 6, 96, 72).is_none()); // tile wider than the image
        assert!(mosaic(&img(1920, 100), 6, 96, 72).is_none()); // one row only
        assert!(mosaic(&img(1440, 1080), 0, 96, 72).is_none());
        assert!(mosaic(&img(1440, 1080), 6, 0, 72).is_none());
        let mut bad = img(1440, 1080);
        bad.data.pop();
        assert!(mosaic(&bad, 6, 96, 72).is_none());
        assert!(mosaic(&img(1440, 1080), 6, 96, 72).is_some());
    }

    #[test]
    fn mosaic_stays_inside_the_image_at_the_edges() {
        let m = mosaic(&img(1000, 1000), 8, 100, 75).unwrap();
        assert_eq!((m.width, m.height), (800, 600));
    }

    #[test]
    fn narrow_image_gets_fewer_rows_and_tiles_never_overlap() {
        // 1920x260: 6 columns, 260 / 72 = 3 rows of 72 px: 576x216, rows 72 px apart or more.
        let m = mosaic(&img(1920, 260), 6, 96, 72).unwrap();
        assert_eq!((m.width, m.height), (576, 216));
        let row_bytes = 576 * 3;
        let tile_top_y = |j: usize| m.data.get(j * 72 * row_bytes + 1).copied().unwrap_or(0);
        let ys: Vec<u8> = (0..3).map(tile_top_y).collect();
        assert!(ys.windows(2).all(|w| w[1] >= w[0] + 72), "{ys:?}");
    }
}
