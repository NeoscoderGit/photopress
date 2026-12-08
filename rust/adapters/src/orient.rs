//! `Orienter` adapter (D8): pure-Rust orientation of tightly packed RGB8 pixels,
//! all eight EXIF values. `Right` = EXIF 6 (rotate 90 clockwise), `Left` = 8
//! (90 counter-clockwise), `Down` = 3 (180), `FlipH` = 2, `FlipV` = 4,
//! `Transpose` = 5, `Transverse` = 7.

use photopress_core::ports::Orienter;
use photopress_domain::{Orientation, PixelBuf, PortError};

fn bad() -> PortError {
    PortError::DecodeFailed {
        step: "orient_input",
    }
}

/// Orienting adapter for packed RGB8 buffers.
#[derive(Debug, Default, Clone, Copy)]
pub struct RotateOrienter;

impl RotateOrienter {
    pub const fn new() -> Self {
        RotateOrienter
    }
}

/// Source pixel `(x, y)` (in a `w` x `h` source) for output pixel `(nx, ny)`.
fn source_of(o: Orientation, w: usize, h: usize, nx: usize, ny: usize) -> (usize, usize) {
    match o {
        Orientation::Up => (nx, ny),
        Orientation::FlipH => (w - 1 - nx, ny),
        Orientation::Down => (w - 1 - nx, h - 1 - ny),
        Orientation::FlipV => (nx, h - 1 - ny),
        Orientation::Transpose => (ny, nx),
        Orientation::Right => (ny, h - 1 - nx),
        Orientation::Transverse => (w - 1 - ny, h - 1 - nx),
        Orientation::Left => (w - 1 - ny, nx),
    }
}

impl Orienter for RotateOrienter {
    fn orient(&self, src: &PixelBuf, orientation: Orientation) -> Result<PixelBuf, PortError> {
        if !src.is_packed_rgb8() {
            return Err(bad());
        }
        if orientation == Orientation::Up {
            return Ok(src.clone());
        }
        let w = usize::try_from(src.width).map_err(|_| bad())?;
        let h = usize::try_from(src.height).map_err(|_| bad())?;
        if w == 0 || h == 0 {
            return Err(bad());
        }
        let px: &[[u8; 3]] = src.data.as_chunks::<3>().0;
        let (ow, oh) = if orientation.swaps_axes() {
            (h, w)
        } else {
            (w, h)
        };
        let mut data = Vec::with_capacity(src.data.len());
        for ny in 0..oh {
            for nx in 0..ow {
                let (sx, sy) = source_of(orientation, w, h, nx, ny);
                data.extend_from_slice(px.get(sy * w + sx).ok_or_else(bad)?);
            }
        }
        Ok(PixelBuf::rgb8(to_u32(ow)?, to_u32(oh)?, data))
    }
}

fn to_u32(v: usize) -> Result<u32, PortError> {
    u32::try_from(v).map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3x2 image, pixel i = [i,i,i]:  0 1 2 / 3 4 5.
    fn img() -> PixelBuf {
        PixelBuf::rgb8(3, 2, (0u8..6).flat_map(|i| [i, i, i]).collect())
    }

    fn firsts(p: &PixelBuf) -> Vec<u8> {
        p.data
            .as_chunks::<3>()
            .0
            .iter()
            .filter_map(|c| c.first().copied())
            .collect()
    }

    #[test]
    fn up_is_identity() -> Result<(), PortError> {
        assert_eq!(RotateOrienter.orient(&img(), Orientation::Up)?, img());
        Ok(())
    }

    #[test]
    fn down_is_180() -> Result<(), PortError> {
        let o = RotateOrienter.orient(&img(), Orientation::Down)?;
        assert_eq!((o.width, o.height), (3, 2));
        assert_eq!(firsts(&o), vec![5, 4, 3, 2, 1, 0]);
        Ok(())
    }

    #[test]
    fn right_is_clockwise() -> Result<(), PortError> {
        let o = RotateOrienter.orient(&img(), Orientation::Right)?;
        assert_eq!((o.width, o.height), (2, 3));
        assert_eq!(firsts(&o), vec![3, 0, 4, 1, 5, 2]);
        Ok(())
    }

    #[test]
    fn left_is_counter_clockwise() -> Result<(), PortError> {
        let o = RotateOrienter.orient(&img(), Orientation::Left)?;
        assert_eq!((o.width, o.height), (2, 3));
        assert_eq!(firsts(&o), vec![2, 5, 1, 4, 0, 3]);
        Ok(())
    }

    #[test]
    fn right_then_left_round_trips() -> Result<(), PortError> {
        let r = RotateOrienter.orient(&img(), Orientation::Right)?;
        assert_eq!(RotateOrienter.orient(&r, Orientation::Left)?, img());
        Ok(())
    }

    #[test]
    fn bad_length_rejected() {
        let p = PixelBuf::rgb8(2, 2, vec![0; 5]);
        assert!(RotateOrienter.orient(&p, Orientation::Right).is_err());
    }

    /// 3x2 hand-checked results for the four new values.
    #[test]
    fn mirrored_values() -> Result<(), PortError> {
        let f = RotateOrienter.orient(&img(), Orientation::FlipH)?;
        assert_eq!((f.width, f.height), (3, 2));
        assert_eq!(firsts(&f), vec![2, 1, 0, 5, 4, 3]);
        let v = RotateOrienter.orient(&img(), Orientation::FlipV)?;
        assert_eq!(firsts(&v), vec![3, 4, 5, 0, 1, 2]);
        let t = RotateOrienter.orient(&img(), Orientation::Transpose)?;
        assert_eq!((t.width, t.height), (2, 3));
        assert_eq!(firsts(&t), vec![0, 3, 1, 4, 2, 5]);
        let tv = RotateOrienter.orient(&img(), Orientation::Transverse)?;
        assert_eq!((tv.width, tv.height), (2, 3));
        assert_eq!(firsts(&tv), vec![5, 2, 4, 1, 3, 0]);
        Ok(())
    }

    #[test]
    fn non_rgb8_or_unpacked_input_is_rejected() {
        let mut p = img();
        p.format = photopress_domain::PixelFormat::Rgba8;
        assert!(RotateOrienter.orient(&p, Orientation::Right).is_err());
        let mut q = img();
        q.stride += 4;
        assert!(RotateOrienter.orient(&q, Orientation::Down).is_err());
    }

    const PIL_SCRIPT: &str = "import sys\nfrom PIL import Image, ImageOps\n\
o,w,h=map(int,sys.argv[1:4])\nim=Image.frombytes('RGB',(w,h),sys.stdin.buffer.read())\n\
im.getexif()[0x112]=o\nout=ImageOps.exif_transpose(im)\n\
sys.stdout.buffer.write(('%d %d\\n'%(out.width,out.height)).encode()+out.tobytes())\n";

    /// `(width, height, rgb bytes)` from PIL `exif_transpose`; `None` when the
    /// bench venv is absent.
    fn pil(value: u16, src: &PixelBuf) -> Option<(u32, u32, Vec<u8>)> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let py =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/.venv/bin/python");
        if !py.exists() {
            eprintln!("bench/.venv missing: PIL comparison skipped");
            return None;
        }
        let mut child = Command::new(py)
            .args([
                "-c",
                PIL_SCRIPT,
                &value.to_string(),
                &src.width.to_string(),
                &src.height.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&src.data).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "PIL script failed");
        let nl = out.stdout.iter().position(|&b| b == b'\n').unwrap();
        let head = String::from_utf8(out.stdout[..nl].to_vec()).unwrap();
        let (w, h) = head.split_once(' ').unwrap();
        Some((
            w.parse().unwrap(),
            h.parse().unwrap(),
            out.stdout[nl + 1..].to_vec(),
        ))
    }

    #[test]
    fn all_eight_values_match_pil_exif_transpose() -> Result<(), PortError> {
        let all = [
            (1u16, Orientation::Up),
            (2, Orientation::FlipH),
            (3, Orientation::Down),
            (4, Orientation::FlipV),
            (5, Orientation::Transpose),
            (6, Orientation::Right),
            (7, Orientation::Transverse),
            (8, Orientation::Left),
        ];
        // Distinct, non-square image: every pixel has a unique colour.
        let (w, h) = (5u32, 3u32);
        let data: Vec<u8> = (0u8..15).flat_map(|i| [i * 10, i * 7, 255 - i]).collect();
        let src = PixelBuf::rgb8(w, h, data);
        for (value, o) in all {
            let Some((pw, ph, pdata)) = pil(value, &src) else {
                return Ok(());
            };
            let mine = RotateOrienter.orient(&src, o)?;
            assert_eq!((mine.width, mine.height), (pw, ph), "dims for EXIF {value}");
            assert_eq!(mine.data, pdata, "pixels for EXIF {value}");
        }
        Ok(())
    }
}
