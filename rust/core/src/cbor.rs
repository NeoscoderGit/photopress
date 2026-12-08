//! Minimal deterministic CBOR (RFC 8949) for the pack head and manifest (PACK_FORMAT s1).
//! Writer: definite lengths, shortest-form integers, no tags. Reader: schema-driven (the callers
//! know the shape), strict by default (shortest ints, ascending unique map keys, no indefinite
//! lengths, no tags, no half floats). A `lenient` reader accepts non-canonical ints and key order
//! only to locate the signing key of a head whose signature is checked before it is trusted.
//! No panics: every access is checked; lengths are checked against the bytes that remain before
//! anything is allocated.

/// Any CBOR failure; callers map it to `Malformed` with their own step name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CborError;

type R<T> = Result<T, CborError>;

#[derive(Default)]
pub struct Writer {
    out: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.out
    }

    fn head(&mut self, major: u8, arg: u64) {
        let m = major << 5;
        if let Ok(a) = u8::try_from(arg) {
            if a < 24 {
                self.out.push(m | a);
            } else {
                self.out.push(m | 24);
                self.out.push(a);
            }
        } else if let Ok(a) = u16::try_from(arg) {
            self.out.push(m | 25);
            self.out.extend(a.to_be_bytes());
        } else if let Ok(a) = u32::try_from(arg) {
            self.out.push(m | 26);
            self.out.extend(a.to_be_bytes());
        } else {
            self.out.push(m | 27);
            self.out.extend(arg.to_be_bytes());
        }
    }

    pub fn uint(&mut self, v: u64) {
        self.head(0, v);
    }

    pub fn int(&mut self, v: i64) {
        match u64::try_from(v) {
            Ok(u) => self.head(0, u),
            // v < 0: -1 - v = -(v + 1), which is non-negative and cannot overflow.
            Err(_) => self.head(1, u64::try_from(-(v + 1)).unwrap_or(0)),
        }
    }

    pub fn bstr(&mut self, b: &[u8]) {
        self.head(2, u64::try_from(b.len()).unwrap_or(u64::MAX));
        self.out.extend(b);
    }

    pub fn tstr(&mut self, s: &str) {
        self.head(3, u64::try_from(s.len()).unwrap_or(u64::MAX));
        self.out.extend(s.as_bytes());
    }

    pub fn array(&mut self, len: usize) {
        self.head(4, u64::try_from(len).unwrap_or(u64::MAX));
    }

    pub fn map(&mut self, len: usize) {
        self.head(5, u64::try_from(len).unwrap_or(u64::MAX));
    }

    pub fn null(&mut self) {
        self.out.push(0xf6);
    }

    pub fn bool(&mut self, v: bool) {
        self.out.push(if v { 0xf5 } else { 0xf4 });
    }

    /// Always full width (never shortened to f32/f16).
    pub fn f64(&mut self, v: f64) {
        self.out.push(0xfb);
        self.out.extend(v.to_be_bytes());
    }

    /// Always full width f32.
    pub fn f32(&mut self, v: f32) {
        self.out.push(0xfa);
        self.out.extend(v.to_be_bytes());
    }
}

/// Position within a map being read: enforces ascending unique keys when strict.
pub struct MapKeys {
    remaining: usize,
    last: Option<u64>,
}

pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    lenient: bool,
}

impl<'a> Reader<'a> {
    pub fn strict(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            lenient: false,
        }
    }

    pub fn lenient(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            lenient: true,
        }
    }

    fn left(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(CborError)?;
        let s = self.data.get(self.pos..end).ok_or(CborError)?;
        self.pos = end;
        Ok(s)
    }

    fn byte(&mut self) -> R<u8> {
        self.take(1)?.first().copied().ok_or(CborError)
    }

    fn peek(&self) -> R<u8> {
        self.data.get(self.pos).copied().ok_or(CborError)
    }

    /// (major, argument) of an integer-style head; rejects indefinite lengths, reserved info
    /// values and (strict) non-shortest arguments. Not for major 7.
    fn head(&mut self) -> R<(u8, u64)> {
        let b = self.byte()?;
        let major = b >> 5;
        let info = b & 0x1f;
        let (arg, min) = match info {
            0..=23 => (u64::from(info), 0),
            24 => (u64::from(self.byte()?), 24),
            25 => (
                u64::from(u16::from_be_bytes(
                    self.take(2)?.try_into().map_err(|_| CborError)?,
                )),
                256,
            ),
            26 => (
                u64::from(u32::from_be_bytes(
                    self.take(4)?.try_into().map_err(|_| CborError)?,
                )),
                65_536,
            ),
            27 => (
                u64::from_be_bytes(self.take(8)?.try_into().map_err(|_| CborError)?),
                4_294_967_296,
            ),
            _ => return Err(CborError),
        };
        if !self.lenient && arg < min {
            return Err(CborError);
        }
        Ok((major, arg))
    }

    fn typed(&mut self, major: u8) -> R<u64> {
        let (m, arg) = self.head()?;
        if m == major {
            Ok(arg)
        } else {
            Err(CborError)
        }
    }

    pub fn uint(&mut self) -> R<u64> {
        self.typed(0)
    }

    pub fn int(&mut self) -> R<i64> {
        let (m, arg) = self.head()?;
        let n = i64::try_from(arg).map_err(|_| CborError)?;
        match m {
            0 => Ok(n),
            1 => Ok(-1 - n),
            _ => Err(CborError),
        }
    }

    pub fn bstr(&mut self) -> R<&'a [u8]> {
        let len = usize::try_from(self.typed(2)?).map_err(|_| CborError)?;
        self.take(len)
    }

    pub fn tstr(&mut self) -> R<&'a str> {
        let len = usize::try_from(self.typed(3)?).map_err(|_| CborError)?;
        std::str::from_utf8(self.take(len)?).map_err(|_| CborError)
    }

    /// Array length, bounded by the bytes left (each element is at least one byte).
    pub fn array(&mut self) -> R<usize> {
        let n = usize::try_from(self.typed(4)?).map_err(|_| CborError)?;
        if n > self.left() {
            return Err(CborError);
        }
        Ok(n)
    }

    pub fn map(&mut self) -> R<MapKeys> {
        let n = usize::try_from(self.typed(5)?).map_err(|_| CborError)?;
        if n.saturating_mul(2) > self.left() {
            return Err(CborError);
        }
        Ok(MapKeys {
            remaining: n,
            last: None,
        })
    }

    /// Next key of the map, `None` at its end. Strict: keys are unsigned, ascending, unique.
    pub fn next_key(&mut self, keys: &mut MapKeys) -> R<Option<u64>> {
        if keys.remaining == 0 {
            return Ok(None);
        }
        keys.remaining -= 1;
        let k = self.uint()?;
        if !self.lenient && keys.last.is_some_and(|l| k <= l) {
            return Err(CborError);
        }
        keys.last = Some(k);
        Ok(Some(k))
    }

    pub fn bool(&mut self) -> R<bool> {
        match self.byte()? {
            0xf4 => Ok(false),
            0xf5 => Ok(true),
            _ => Err(CborError),
        }
    }

    /// Consumes a `null` when next; reports whether it did.
    pub fn take_null(&mut self) -> R<bool> {
        if self.peek()? == 0xf6 {
            self.pos += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Full-width f64 only; non-finite values are rejected.
    pub fn f64(&mut self) -> R<f64> {
        if self.byte()? != 0xfb {
            return Err(CborError);
        }
        let v = f64::from_be_bytes(self.take(8)?.try_into().map_err(|_| CborError)?);
        v.is_finite().then_some(v).ok_or(CborError)
    }

    /// Full-width f32 only; non-finite values are rejected.
    pub fn f32(&mut self) -> R<f32> {
        if self.byte()? != 0xfa {
            return Err(CborError);
        }
        let v = f32::from_be_bytes(self.take(4)?.try_into().map_err(|_| CborError)?);
        v.is_finite().then_some(v).ok_or(CborError)
    }

    /// Skips one item (lenient reading of a head whose other keys do not matter). Depth-bounded;
    /// tags and indefinite lengths are rejected.
    pub fn skip(&mut self, depth: u8) -> R<()> {
        if depth == 0 {
            return Err(CborError);
        }
        match self.peek()? >> 5 {
            0 | 1 => self.head().map(|_| ()),
            2 | 3 => {
                let (_, len) = self.head()?;
                self.take(usize::try_from(len).map_err(|_| CborError)?)
                    .map(|_| ())
            }
            4 => {
                let (_, n) = self.head()?;
                for _ in 0..n {
                    self.skip(depth - 1)?;
                }
                Ok(())
            }
            5 => {
                let (_, n) = self.head()?;
                for _ in 0..n {
                    self.skip(depth - 1)?;
                    self.skip(depth - 1)?;
                }
                Ok(())
            }
            7 => match self.byte()? {
                0xf4..=0xf6 => Ok(()),
                0xfa => self.take(4).map(|_| ()),
                0xfb => self.take(8).map(|_| ()),
                _ => Err(CborError),
            },
            _ => Err(CborError),
        }
    }

    /// Fails when bytes are left over.
    pub fn finish(&self) -> R<()> {
        if self.left() == 0 {
            Ok(())
        } else {
            Err(CborError)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc_uint(v: u64) -> Vec<u8> {
        let mut w = Writer::new();
        w.uint(v);
        w.into_bytes()
    }

    #[test]
    fn rfc8949_examples() {
        assert_eq!(enc_uint(0), [0x00]);
        assert_eq!(enc_uint(23), [0x17]);
        assert_eq!(enc_uint(24), [0x18, 0x18]);
        assert_eq!(enc_uint(255), [0x18, 0xff]);
        assert_eq!(enc_uint(256), [0x19, 0x01, 0x00]);
        assert_eq!(enc_uint(65_536), [0x1a, 0, 1, 0, 0]);
        assert_eq!(
            enc_uint(1_000_000_000_000),
            [0x1b, 0, 0, 0, 0xe8, 0xd4, 0xa5, 0x10, 0]
        );
        let mut w = Writer::new();
        w.int(-1);
        w.int(-25);
        w.int(i64::MIN);
        assert_eq!(
            w.into_bytes(),
            [0x20, 0x38, 0x18, 0x3b, 0x7f, 255, 255, 255, 255, 255, 255, 255]
        );
        let mut w = Writer::new();
        w.tstr("a");
        w.bstr(&[1, 2]);
        w.null();
        w.bool(true);
        assert_eq!(w.into_bytes(), [0x61, b'a', 0x42, 1, 2, 0xf6, 0xf5]);
    }

    #[test]
    fn int_round_trip_including_extremes() {
        for v in [
            0i64,
            1,
            -1,
            23,
            24,
            -24,
            -25,
            65_535,
            65_536,
            i64::MAX,
            i64::MIN,
        ] {
            let mut w = Writer::new();
            w.int(v);
            let b = w.into_bytes();
            let mut r = Reader::strict(&b);
            assert_eq!(r.int().unwrap(), v);
            r.finish().unwrap();
        }
    }

    #[test]
    fn strict_rejects_non_shortest_and_indefinite() {
        for bad in [
            &[0x18u8, 0x05][..],
            &[0x19, 0, 0xff],
            &[0x1a, 0, 0, 0xff, 0xff],
            &[0x1b, 0, 0, 0, 0, 0, 0, 0xff, 0xff],
            &[0x5f, 0xff],
            &[0x9f, 0xff],
            &[0x1c],
        ] {
            assert_eq!(
                Reader::strict(bad)
                    .uint()
                    .or_else(|_| Reader::strict(bad).bstr().map(|_| 0)),
                Err(CborError),
                "{bad:?}"
            );
        }
        assert_eq!(Reader::lenient(&[0x18, 0x05]).uint(), Ok(5));
    }

    #[test]
    fn map_keys_must_ascend_when_strict() {
        let bytes = [0xa2, 0x01, 0x00, 0x00, 0x00];
        let mut r = Reader::strict(&bytes);
        let mut k = r.map().unwrap();
        assert_eq!(r.next_key(&mut k), Ok(Some(1)));
        r.uint().unwrap();
        assert_eq!(r.next_key(&mut k), Err(CborError));
        let dup = [0xa2, 0x01, 0x00, 0x01, 0x00];
        let mut r = Reader::strict(&dup);
        let mut k = r.map().unwrap();
        r.next_key(&mut k).unwrap();
        r.uint().unwrap();
        assert_eq!(r.next_key(&mut k), Err(CborError));
        let mut r = Reader::lenient(&dup);
        let mut k = r.map().unwrap();
        r.next_key(&mut k).unwrap();
        r.uint().unwrap();
        assert_eq!(r.next_key(&mut k), Ok(Some(1)));
    }

    #[test]
    fn floats_full_width_only_and_finite() {
        let mut w = Writer::new();
        w.f64(1.5);
        w.f32(2.5);
        let b = w.into_bytes();
        let mut r = Reader::strict(&b);
        assert_eq!(r.f64(), Ok(1.5));
        assert_eq!(r.f32(), Ok(2.5));
        assert_eq!(Reader::strict(&[0xf9, 0x3c, 0x00]).f32(), Err(CborError));
        let mut w = Writer::new();
        w.f64(f64::NAN);
        assert_eq!(Reader::strict(&w.into_bytes()).f64(), Err(CborError));
        let mut w = Writer::new();
        w.f64(1.0);
        assert_eq!(Reader::strict(&w.into_bytes()).f32(), Err(CborError));
    }

    #[test]
    fn hostile_lengths_do_not_allocate_or_panic() {
        // Array and map claiming 2^32 elements with no bytes behind them.
        assert_eq!(
            Reader::strict(&[0x9a, 0xff, 0xff, 0xff, 0xff]).array(),
            Err(CborError)
        );
        assert!(Reader::strict(&[0xba, 0xff, 0xff, 0xff, 0xff])
            .map()
            .is_err());
        assert_eq!(
            Reader::strict(&[0x5b, 0xff, 255, 255, 255, 255, 255, 255, 255]).bstr(),
            Err(CborError)
        );
        assert_eq!(Reader::strict(&[0x63, b'a']).tstr(), Err(CborError));
        assert_eq!(Reader::strict(&[0x62, 0xff, 0xfe]).tstr(), Err(CborError));
        // Deep nesting is bounded.
        let deep = vec![0x81u8; 1000];
        assert_eq!(Reader::lenient(&deep).skip(16), Err(CborError));
        // Tags are rejected.
        assert_eq!(Reader::lenient(&[0xc1, 0x00]).skip(4), Err(CborError));
    }

    #[test]
    fn every_truncation_of_a_document_errors_without_panic() {
        let mut w = Writer::new();
        w.map(2);
        w.uint(0);
        w.array(2);
        w.tstr("héllo");
        w.f64(3.25);
        w.uint(1);
        w.bstr(&[9; 40]);
        let doc = w.into_bytes();
        for cut in 0..doc.len() {
            let mut r = Reader::lenient(doc.get(..cut).unwrap());
            assert!(r.skip(8).is_err(), "cut {cut}");
        }
        assert!(Reader::lenient(&doc).skip(8).is_ok());
    }
}
