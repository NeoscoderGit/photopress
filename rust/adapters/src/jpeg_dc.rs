//! DC-only progressive JPEG decode at 1/8 scale (D6), pure safe Rust.
//!
//! A progressive JPEG forces libjpeg (and every other decoder) to keep all
//! coefficients (~3 bytes per pixel) before the first output row, which breaks
//! the 100 MB budget from ~20 MP up. The first (DC) scans carry one value per
//! 8x8 block, which is exactly a 1/8-scale image, in ~1/64 of the memory. This
//! module reads only the markers and the first DC scans, then stops: the rest
//! of the file is never read. Storage grows with the data actually decoded, so
//! a fake header with short data ends in `CorruptImage` with tiny memory.
//!
//! Supported: SOF2 (progressive Huffman, 8-bit), 1 or 3 components, any
//! sampling factors, restart intervals. Not supported: arithmetic coding,
//! 12-bit, 4 components (all `CorruptImage`). `Ok(None)` means the file is not a
//! progressive Huffman JPEG, so the caller decodes it another way.

use std::io::{BufReader, Read};

use photopress_domain::{PixelBuf, PortError};

use crate::jpeg_strip::{reduction_factor, ScaleTarget, StripReducer};

fn corrupt(step: &'static str) -> PortError {
    PortError::DecodeFailed { step }
}

/// One Huffman table in canonical decode form.
#[derive(Clone, Default)]
struct Huffman {
    /// Per code length 1..=16: (smallest code, largest code or -1, index of its first symbol).
    lens: Vec<(i32, i32, usize)>,
    symbols: Vec<u8>,
}

impl Huffman {
    fn build(counts: &[u8], symbols: Vec<u8>) -> Result<Self, PortError> {
        let mut lens = Vec::with_capacity(16);
        let mut code: i32 = 0;
        let mut index: usize = 0;
        for &count in counts {
            let n = usize::from(count);
            let min = code;
            code += i32::from(count);
            lens.push((min, if n > 0 { code - 1 } else { -1 }, index));
            index += n;
            code <<= 1;
        }
        if index != symbols.len() || index > 256 {
            return Err(corrupt("jpeg_dht"));
        }
        Ok(Huffman { lens, symbols })
    }
}

#[derive(Clone, Copy)]
struct Component {
    id: u8,
    h: usize,
    v: usize,
    quant: usize,
}

struct Frame {
    width: usize,
    height: usize,
    comps: Vec<Component>,
    hmax: usize,
    vmax: usize,
}

/// Marker-level reader over a buffered stream.
struct Stream<'a> {
    r: BufReader<&'a mut dyn Read>,
    /// A marker already consumed from the stream but not yet handled.
    pending: Option<u8>,
}

impl Stream<'_> {
    fn byte(&mut self) -> Result<u8, PortError> {
        let mut b = [0u8; 1];
        self.r
            .read_exact(&mut b)
            .map_err(|_| corrupt("jpeg_data_ended"))?;
        Ok(u8::from_ne_bytes(b))
    }

    fn u16(&mut self) -> Result<u16, PortError> {
        let hi = self.byte()?;
        let lo = self.byte()?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Next marker code (skips fill bytes and any garbage before `0xFF`).
    fn marker(&mut self) -> Result<u8, PortError> {
        if let Some(m) = self.pending.take() {
            return Ok(m);
        }
        loop {
            if self.byte()? != 0xFF {
                continue;
            }
            loop {
                match self.byte()? {
                    0xFF => {}
                    0x00 => break,
                    m => return Ok(m),
                }
            }
        }
    }

    /// Reads a segment payload (length field already includes its own 2 bytes).
    fn segment(&mut self) -> Result<Vec<u8>, PortError> {
        let len = usize::from(self.u16()?);
        let n = len.checked_sub(2).ok_or(corrupt("jpeg_segment"))?;
        let mut v = Vec::new();
        (&mut self.r)
            .take(u64::try_from(n).unwrap_or(0))
            .read_to_end(&mut v)
            .map_err(|_| corrupt("jpeg_data_ended"))?;
        if v.len() != n {
            return Err(corrupt("jpeg_data_ended"));
        }
        Ok(v)
    }

    /// Discards entropy-coded data up to the next marker (left in `pending`).
    fn skip_scan(&mut self) -> Result<(), PortError> {
        loop {
            if self.byte()? != 0xFF {
                continue;
            }
            loop {
                match self.byte()? {
                    0xFF => {}
                    0x00 | 0xD0..=0xD7 => break,
                    m => {
                        self.pending = Some(m);
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Bit reader over entropy-coded data. Strict: any read after a marker (other
/// than the restart it is waiting for) or past the end of data is an error, so
/// "data ran out" always surfaces as `CorruptImage` (never zero-filled).
struct Bits {
    acc: u8,
    n: u8,
    hit_marker: bool,
}

impl Bits {
    fn new() -> Self {
        Bits {
            acc: 0,
            n: 0,
            hit_marker: false,
        }
    }

    fn bit(&mut self, s: &mut Stream<'_>) -> Result<u32, PortError> {
        if self.n == 0 {
            if self.hit_marker {
                return Err(corrupt("jpeg_data_ended"));
            }
            let mut b = s.byte()?;
            if b == 0xFF {
                loop {
                    match s.byte()? {
                        0x00 => break,
                        0xFF => {}
                        m => {
                            s.pending = Some(m);
                            self.hit_marker = true;
                            return Err(corrupt("jpeg_data_ended"));
                        }
                    }
                }
                b = 0xFF;
            }
            self.acc = b;
            self.n = 8;
        }
        self.n -= 1;
        Ok(u32::from((self.acc >> self.n) & 1))
    }

    fn bits(&mut self, s: &mut Stream<'_>, count: u8) -> Result<i32, PortError> {
        let mut v: i32 = 0;
        for _ in 0..count {
            v = (v << 1) | i32::try_from(self.bit(s)?).unwrap_or(0);
        }
        Ok(v)
    }

    fn symbol(&mut self, s: &mut Stream<'_>, table: &Huffman) -> Result<u8, PortError> {
        let mut code: i32 = 0;
        for &(min, max, first) in &table.lens {
            code = (code << 1) | i32::try_from(self.bit(s)?).unwrap_or(0);
            if max >= 0 && code <= max {
                let off = usize::try_from(code - min).map_err(|_| corrupt("jpeg_huffman"))?;
                return table
                    .symbols
                    .get(first + off)
                    .copied()
                    .ok_or(corrupt("jpeg_huffman"));
            }
        }
        Err(corrupt("jpeg_huffman"))
    }

    /// Drops the partial byte and consumes the restart marker `RSTn`.
    fn restart(&mut self, s: &mut Stream<'_>) -> Result<(), PortError> {
        self.n = 0;
        let m = if self.hit_marker {
            s.pending.take().ok_or(corrupt("jpeg_restart"))?
        } else {
            s.marker()?
        };
        self.hit_marker = false;
        if (0xD0..=0xD7).contains(&m) {
            Ok(())
        } else {
            Err(corrupt("jpeg_restart"))
        }
    }
}

/// Grid of DC values of one component, grown one block row at a time.
struct Grid {
    stride: usize,
    data: Vec<i16>,
}

impl Grid {
    fn ensure_rows(&mut self, rows: usize) {
        let need = self.stride.saturating_mul(rows);
        if self.data.len() < need {
            self.data.resize(need, 0);
        }
    }

    fn set(&mut self, x: usize, y: usize, v: i16) {
        if let Some(slot) = self.data.get_mut(y * self.stride + x) {
            *slot = v;
        }
    }

    fn get(&self, x: usize, y: usize) -> i16 {
        self.data.get(y * self.stride + x).copied().unwrap_or(0)
    }
}

struct Decoder<'a> {
    s: Stream<'a>,
    frame: Option<Frame>,
    dc_tables: Vec<Option<Huffman>>,
    quant_dc: Vec<Option<i32>>,
    restart_interval: usize,
    adobe_transform: Option<u8>,
    grids: Vec<Grid>,
    done: Vec<bool>,
}

fn receive_extend(v: i32, s: u8) -> i32 {
    if s == 0 {
        0
    } else if v < (1 << (s - 1)) {
        v - (1 << s) + 1
    } else {
        v
    }
}

impl<'a> Decoder<'a> {
    fn new(source: &'a mut dyn Read) -> Self {
        Decoder {
            s: Stream {
                r: BufReader::with_capacity(64 * 1024, source),
                pending: None,
            },
            frame: None,
            dc_tables: vec![None; 4],
            quant_dc: vec![None; 4],
            restart_interval: 0,
            adobe_transform: None,
            grids: Vec::new(),
            done: Vec::new(),
        }
    }

    /// Reads markers until every component's first DC scan is decoded.
    /// `Ok(false)`: the stream is not a progressive Huffman JPEG.
    fn run(&mut self) -> Result<bool, PortError> {
        if self.s.byte()? != 0xFF || self.s.byte()? != 0xD8 {
            return Err(corrupt("jpeg_header"));
        }
        loop {
            match self.s.marker()? {
                0xD8 | 0x01 | 0xD0..=0xD7 => {}
                0xD9 => return Err(corrupt("jpeg_data_ended")),
                0xC2 => self.sof()?,
                0xC0 | 0xC1 => return Ok(false),
                0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                    return Err(corrupt("jpeg_unsupported_format"))
                }
                0xC4 => self.dht()?,
                0xDB => self.dqt()?,
                0xDD => {
                    let seg = self.s.segment()?;
                    self.restart_interval = match seg.as_slice() {
                        [hi, lo, ..] => usize::from(u16::from_be_bytes([*hi, *lo])),
                        _ => return Err(corrupt("jpeg_dri")),
                    };
                }
                0xEE => {
                    let seg = self.s.segment()?;
                    if seg.starts_with(b"Adobe") {
                        self.adobe_transform = seg.get(11).copied();
                    }
                }
                0xDA => {
                    self.sos()?;
                    if self.done.iter().all(|d| *d) && !self.done.is_empty() {
                        return Ok(true);
                    }
                }
                _ => {
                    self.s.segment()?;
                }
            }
        }
    }

    fn sof(&mut self) -> Result<(), PortError> {
        let seg = self.s.segment()?;
        let [precision, h1, h2, w1, w2, nf, rest @ ..] = seg.as_slice() else {
            return Err(corrupt("jpeg_sof"));
        };
        let height = usize::from(u16::from_be_bytes([*h1, *h2]));
        let width = usize::from(u16::from_be_bytes([*w1, *w2]));
        let nf = usize::from(*nf);
        if *precision != 8 || width == 0 || height == 0 {
            return Err(corrupt("jpeg_sof"));
        }
        if nf != 1 && nf != 3 {
            return Err(corrupt("jpeg_unsupported_format"));
        }
        if self.frame.is_some() || rest.len() != nf * 3 {
            return Err(corrupt("jpeg_sof"));
        }
        let mut comps = Vec::with_capacity(nf);
        for [id, hv, tq] in rest.as_chunks::<3>().0 {
            let (h, v) = (usize::from(hv >> 4), usize::from(hv & 15));
            if !(1..=4).contains(&h) || !(1..=4).contains(&v) || *tq > 3 {
                return Err(corrupt("jpeg_sof"));
            }
            comps.push(Component {
                id: *id,
                h,
                v,
                quant: usize::from(*tq),
            });
        }
        let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
        let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
        let mcu_cols = width.div_ceil(8 * hmax);
        self.grids = comps
            .iter()
            .map(|c| Grid {
                stride: mcu_cols * c.h,
                data: Vec::new(),
            })
            .collect();
        self.done = vec![false; nf];
        self.frame = Some(Frame {
            width,
            height,
            comps,
            hmax,
            vmax,
        });
        Ok(())
    }

    fn dht(&mut self) -> Result<(), PortError> {
        let seg = self.s.segment()?;
        let mut rest = seg.as_slice();
        while !rest.is_empty() {
            let [tc_th, tail @ ..] = rest else {
                return Err(corrupt("jpeg_dht"));
            };
            let counts = tail.get(..16).ok_or(corrupt("jpeg_dht"))?;
            let total: usize = counts.iter().map(|c| usize::from(*c)).sum();
            let symbols = tail
                .get(16..16 + total)
                .ok_or(corrupt("jpeg_dht"))?
                .to_vec();
            rest = tail.get(16 + total..).unwrap_or(&[]);
            let (class, id) = (tc_th >> 4, usize::from(tc_th & 15));
            if class == 0 {
                let table = Huffman::build(counts, symbols)?;
                *self.dc_tables.get_mut(id).ok_or(corrupt("jpeg_dht"))? = Some(table);
            }
        }
        Ok(())
    }

    fn dqt(&mut self) -> Result<(), PortError> {
        let seg = self.s.segment()?;
        let mut rest = seg.as_slice();
        while !rest.is_empty() {
            let [pq_tq, tail @ ..] = rest else {
                return Err(corrupt("jpeg_dqt"));
            };
            let wide = pq_tq >> 4 != 0;
            let id = usize::from(pq_tq & 15);
            let size = if wide { 128 } else { 64 };
            let table = tail.get(..size).ok_or(corrupt("jpeg_dqt"))?;
            // The first entry in zigzag order is the DC quantiser.
            let dc = if wide {
                i32::from(u16::from_be_bytes([
                    *table.first().ok_or(corrupt("jpeg_dqt"))?,
                    *table.get(1).ok_or(corrupt("jpeg_dqt"))?,
                ]))
            } else {
                i32::from(*table.first().ok_or(corrupt("jpeg_dqt"))?)
            };
            *self.quant_dc.get_mut(id).ok_or(corrupt("jpeg_dqt"))? = Some(dc);
            rest = tail.get(size..).unwrap_or(&[]);
        }
        Ok(())
    }

    fn sos(&mut self) -> Result<(), PortError> {
        let seg = self.s.segment()?;
        let frame = self.frame.as_ref().ok_or(corrupt("jpeg_sos"))?;
        let [ns, rest @ ..] = seg.as_slice() else {
            return Err(corrupt("jpeg_sos"));
        };
        let ns = usize::from(*ns);
        if ns == 0 || ns > 4 || rest.len() != ns * 2 + 3 {
            return Err(corrupt("jpeg_sos"));
        }
        let mut scan: Vec<(usize, usize)> = Vec::with_capacity(ns); // (component index, DC table)
        for [cs, tt] in rest.as_chunks::<2>().0.iter().take(ns) {
            let ci = frame
                .comps
                .iter()
                .position(|c| c.id == *cs)
                .ok_or(corrupt("jpeg_sos"))?;
            scan.push((ci, usize::from(tt >> 4)));
        }
        let tail = rest.get(ns * 2..).ok_or(corrupt("jpeg_sos"))?;
        let [ss, _se, ah_al] = tail else {
            return Err(corrupt("jpeg_sos"));
        };
        let (ah, al) = (ah_al >> 4, ah_al & 15);
        let first_dc = *ss == 0 && ah == 0;
        let already = scan.iter().all(|(ci, _)| self.done.get(*ci) == Some(&true));
        if !first_dc || already {
            return self.s.skip_scan();
        }
        self.dc_scan(&scan, al)?;
        for (ci, _) in &scan {
            if let Some(d) = self.done.get_mut(*ci) {
                *d = true;
            }
        }
        self.s.skip_scan()
    }

    /// Decodes one first-DC scan (interleaved or single component).
    fn dc_scan(&mut self, scan: &[(usize, usize)], al: u8) -> Result<(), PortError> {
        let frame = self.frame.as_ref().ok_or(corrupt("jpeg_sos"))?;
        let (width, height, hmax, vmax) = (frame.width, frame.height, frame.hmax, frame.vmax);
        let comps = frame.comps.clone();
        let mut tables: Vec<Huffman> = Vec::with_capacity(scan.len());
        for (_, td) in scan {
            let t = self
                .dc_tables
                .get(*td)
                .and_then(Option::as_ref)
                .ok_or(corrupt("jpeg_huffman"))?;
            tables.push(t.clone());
        }
        let interleaved = scan.len() > 1;
        // MCU grid: interleaved = MCU rows/cols of the frame; single = blocks of the component.
        let (cols, rows) = if interleaved {
            (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax))
        } else {
            let (ci, _) = scan.first().ok_or(corrupt("jpeg_sos"))?;
            let c = comps.get(*ci).ok_or(corrupt("jpeg_sos"))?;
            let cw = (width * c.h).div_ceil(hmax);
            let ch = (height * c.v).div_ceil(vmax);
            (cw.div_ceil(8), ch.div_ceil(8))
        };
        let mut bits = Bits::new();
        let mut pred = vec![0i32; scan.len()];
        let mut since_restart = 0usize;
        for row in 0..rows {
            if interleaved {
                for (ci, _) in scan {
                    let v = comps.get(*ci).map_or(1, |c| c.v);
                    if let Some(g) = self.grids.get_mut(*ci) {
                        g.ensure_rows((row + 1) * v);
                    }
                }
            } else if let Some((ci, _)) = scan.first() {
                if let Some(g) = self.grids.get_mut(*ci) {
                    g.ensure_rows(row + 1);
                }
            }
            for col in 0..cols {
                if self.restart_interval > 0 && since_restart == self.restart_interval {
                    bits.restart(&mut self.s)?;
                    pred.iter_mut().for_each(|p| *p = 0);
                    since_restart = 0;
                }
                since_restart += 1;
                for (k, (ci, _)) in scan.iter().enumerate() {
                    let c = comps.get(*ci).ok_or(corrupt("jpeg_sos"))?;
                    let (bh, bv) = if interleaved { (c.h, c.v) } else { (1, 1) };
                    for by in 0..bv {
                        for bx in 0..bh {
                            let table = tables.get(k).ok_or(corrupt("jpeg_huffman"))?;
                            let s = bits.symbol(&mut self.s, table)?;
                            if s > 11 {
                                return Err(corrupt("jpeg_huffman"));
                            }
                            let raw = bits.bits(&mut self.s, s)?;
                            let p = pred.get_mut(k).ok_or(corrupt("jpeg_sos"))?;
                            *p = p.saturating_add(receive_extend(raw, s));
                            let value = scaled_dc(*p, al)?;
                            let (x, y) = if interleaved {
                                (col * c.h + bx, row * c.v + by)
                            } else {
                                (col, row)
                            };
                            if let Some(g) = self.grids.get_mut(*ci) {
                                g.set(x, y, value);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Converts the DC grids to an RGB image (one pixel per 8x8 block), box
    /// reduced if it is still larger than the budget.
    fn render(&self, target: ScaleTarget) -> Result<DcDecoded, PortError> {
        let frame = self.frame.as_ref().ok_or(corrupt("jpeg_sof"))?;
        let source_size = (
            u32::try_from(frame.width).map_err(|_| corrupt("jpeg_dimensions"))?,
            u32::try_from(frame.height).map_err(|_| corrupt("jpeg_dimensions"))?,
        );
        let target_long_edge = target.long_edge_for(source_size.0, source_size.1);
        let w = frame.width.div_ceil(8);
        let h = frame.height.div_ceil(8);
        let (w32, h32) = (
            u32::try_from(w).map_err(|_| corrupt("jpeg_dimensions"))?,
            u32::try_from(h).map_err(|_| corrupt("jpeg_dimensions"))?,
        );
        let k = reduction_factor(w32, h32, target_long_edge);
        let mut reducer = StripReducer::new(w32, h32, k);
        let mut q = Vec::with_capacity(frame.comps.len());
        for c in &frame.comps {
            let dc = self
                .quant_dc
                .get(c.quant)
                .copied()
                .flatten()
                .ok_or(corrupt("jpeg_dqt"))?;
            q.push(dc);
        }
        let rgb_source = self.adobe_transform == Some(0);
        let mut row = vec![0u8; w * 3];
        for by in 0..h {
            for (bx, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let mut s = [0i32; 3];
                for (i, (c, g)) in frame.comps.iter().zip(&self.grids).enumerate() {
                    let v = i32::from(g.get(bx * c.h / frame.hmax, by * c.v / frame.vmax));
                    let dq = q.get(i).copied().unwrap_or(1);
                    if let Some(slot) = s.get_mut(i) {
                        *slot = ((v * dq + 4) >> 3) + 128;
                    }
                }
                let [s0, ..] = s;
                let rgb = if frame.comps.len() == 1 {
                    [s0, s0, s0]
                } else if rgb_source {
                    s
                } else {
                    ycc_to_rgb(s)
                };
                for (o, v) in px.iter_mut().zip(rgb) {
                    *o = u8::try_from(v.clamp(0, 255)).unwrap_or(0);
                }
            }
            reducer.push_row(&row);
        }
        Ok((reducer.finish(), source_size))
    }
}

fn ycc_to_rgb(s: [i32; 3]) -> [i32; 3] {
    let [y, cb, cr] = s;
    let (cb, cr) = (cb - 128, cr - 128);
    [
        y + ((91_881 * cr + 32_768) >> 16),
        y - ((22_554 * cb + 46_802 * cr + 32_768) >> 16),
        y + ((116_130 * cb + 32_768) >> 16),
    ]
}

/// Point transform of a DC value: `p << al` (`al` capped at 7). `p` is clamped to
/// `-(32768 >> al)..=(32767 >> al)` first, so the shifted value fits `i16` by construction.
fn scaled_dc(p: i32, al: u8) -> Result<i16, PortError> {
    let sh = al.min(7);
    let (lo, hi) = (-(32_768i32 >> sh), 32_767i32 >> sh);
    i16::try_from(p.clamp(lo, hi) << sh).map_err(|_| corrupt("jpeg_dc_range"))
}

/// Decoded pixels and the source size in stored pixels.
pub type DcDecoded = (PixelBuf, (u32, u32));

/// Decodes the DC scans of a progressive JPEG into a 1/8-scale RGB image.
/// `Ok(None)`: not a progressive Huffman JPEG (the caller picks another path).
pub fn decode_dc(
    source: &mut dyn Read,
    target: impl Into<ScaleTarget>,
) -> Result<Option<DcDecoded>, PortError> {
    let mut d = Decoder::new(source);
    match d.run() {
        Ok(true) => d.render(target.into()).map(Some),
        Ok(false) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// 32x16 image of eight flat 8x8 blocks, progressive 4:4:4 (so chroma is per block), DC first scan `Al = 1`.
    const AL1: &[u8] = include_bytes!("../tests/fixtures/prog_al1.jpg");
    /// Same image with a restart interval of 3 MCUs (DRI + RSTn inside a scan row).
    const DRI_AL1: &[u8] = include_bytes!("../tests/fixtures/prog_dri_al1.jpg");
    const BLOCKS: [[u8; 3]; 8] = [
        [200, 30, 30],
        [30, 200, 30],
        [30, 30, 200],
        [220, 220, 40],
        [40, 200, 200],
        [200, 40, 200],
        [90, 90, 90],
        [240, 240, 240],
    ];

    fn decode(bytes: &[u8]) -> PixelBuf {
        let mut src = bytes;
        decode_dc(&mut src, 64).unwrap().unwrap().0
    }

    fn has_marker(bytes: &[u8], marker: u8) -> bool {
        bytes.windows(2).any(|w| w == [0xFF, marker])
    }

    #[test]
    fn scaled_dc_fits_i16_at_every_al_and_extreme() {
        for al in 0..=15u8 {
            for p in [
                i32::MIN,
                -40_000,
                -32_768,
                -1,
                0,
                1,
                32_767,
                40_000,
                i32::MAX,
            ] {
                assert!(scaled_dc(p, al).is_ok(), "p={p} al={al}");
            }
        }
        assert_eq!(scaled_dc(5, 1).unwrap(), 10);
        assert_eq!(scaled_dc(i32::MAX, 7).unwrap(), 255 << 7);
        assert_eq!(scaled_dc(i32::MIN, 7).unwrap(), -32_768);
        assert_eq!(scaled_dc(i32::MAX, 0).unwrap(), i16::MAX);
    }

    #[test]
    fn fixtures_exercise_dri_and_successive_approximation() {
        assert!(has_marker(DRI_AL1, 0xDD) && has_marker(DRI_AL1, 0xD0));
        assert!(!has_marker(AL1, 0xDD));
        for f in [AL1, DRI_AL1] {
            // DC first scan header: Ss=0 Se=0 Ah=0 Al=1.
            assert!(f.windows(3).any(|w| w == [0x00, 0x00, 0x01]));
        }
    }

    #[test]
    fn al_gt_zero_scan_decodes_flat_blocks_close_to_source() {
        for f in [AL1, DRI_AL1] {
            let img = decode(f);
            assert_eq!((img.width, img.height), (4, 2));
            for (px, want) in img.data.chunks(3).zip(BLOCKS) {
                for (g, w) in px.iter().zip(want) {
                    assert!(g.abs_diff(w) <= 16, "got {px:?} want {want:?}");
                }
            }
        }
    }

    #[test]
    fn restart_interval_decodes_identically_to_no_restart() {
        assert_eq!(decode(AL1).data, decode(DRI_AL1).data);
    }

    #[test]
    fn missing_restart_marker_is_an_error_not_garbage() {
        let mut b = DRI_AL1.to_vec();
        for i in 0..b.len().saturating_sub(1) {
            if b[i] == 0xFF && (0xD0..=0xD7).contains(&b[i + 1]) {
                b[i] = 0x00;
                b[i + 1] = 0x00;
            }
        }
        let mut src = b.as_slice();
        assert!(decode_dc(&mut src, 64).is_err());
    }
}
