//! `DeviceInfo` adapter: total RAM from `/proc/meminfo` (Linux and Android). Parsed defensively:
//! a missing file, garbage, a missing unit or an overflow all give `None`, which the caller
//! treats as the lowest tier.

use std::io::Read;
use std::path::PathBuf;

use photopress_core::ports::DeviceInfo;

/// Bytes read from the file at most (`MemTotal` is the first line).
const MAX_READ: u64 = 64 * 1024;

/// Reads `MemTotal` from a meminfo-format file.
#[derive(Debug, Clone)]
pub struct ProcMeminfo {
    path: PathBuf,
}

impl ProcMeminfo {
    /// Reads `/proc/meminfo`.
    pub fn new() -> Self {
        Self::at("/proc/meminfo")
    }

    /// Reads another file in the same format (tests).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl Default for ProcMeminfo {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceInfo for ProcMeminfo {
    fn total_ram_bytes(&self) -> Option<u64> {
        let mut text = Vec::new();
        std::fs::File::open(&self.path)
            .ok()?
            .take(MAX_READ)
            .read_to_end(&mut text)
            .ok()?;
        parse_meminfo(std::str::from_utf8(&text).ok()?)
    }
}

/// `MemTotal:  3921408 kB` to bytes. `None` for a missing line, a value that is not a number,
/// a unit other than `kB`, zero, or a value that overflows `u64` in bytes.
pub fn parse_meminfo(text: &str) -> Option<u64> {
    let rest = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let mut parts = rest.split_whitespace();
    let num = parts.next()?;
    if num.starts_with('+') {
        return None;
    }
    let kb: u64 = num.parse().ok()?;
    if !parts.next()?.eq_ignore_ascii_case("kb") || parts.next().is_some() {
        return None;
    }
    kb.checked_mul(1024).filter(|&b| b > 0)
}

/// `DeviceInfo` via `sysctlbyname("hw.memsize")` (Apple platforms: macOS/iOS). Any failure or a
/// zero result gives `None`, which the caller treats as the lowest tier.
#[derive(Debug, Clone, Default)]
pub struct SysctlMemsize;

impl SysctlMemsize {
    /// New adapter. No state: each call re-reads `hw.memsize`.
    pub fn new() -> Self {
        Self
    }
}

#[cfg(target_vendor = "apple")]
mod sysctl_ffi {
    use std::os::raw::{c_char, c_int, c_void};

    extern "C" {
        pub fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }
}

/// Bytes from a raw `sysctlbyname("hw.memsize")` result (a native-endian `u64`), or `None` when
/// the buffer is not exactly 8 bytes or the value is zero.
#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
fn bytes_from_raw(raw: &[u8]) -> Option<u64> {
    let arr: [u8; 8] = raw.try_into().ok()?;
    let v = u64::from_ne_bytes(arr);
    (v > 0).then_some(v)
}

impl DeviceInfo for SysctlMemsize {
    #[cfg(target_vendor = "apple")]
    #[allow(
        unsafe_code,
        reason = "single reviewed FFI call to sysctlbyname, see SAFETY comment"
    )]
    fn total_ram_bytes(&self) -> Option<u64> {
        let name = c"hw.memsize";
        let mut buf = [0u8; 8];
        let mut len = buf.len();
        // SAFETY: `name` is a valid NUL-terminated C string with static lifetime; `buf`/`len`
        // describe a correctly sized, writable output buffer that outlives the call; `newp` is
        // null with `newlen` 0 (read-only query). `sysctlbyname` writes at most `len` bytes into
        // `buf` and updates `len` to the bytes actually written.
        let rc = unsafe {
            sysctl_ffi::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len != buf.len() {
            return None;
        }
        bytes_from_raw(&buf)
    }

    #[cfg(not(target_vendor = "apple"))]
    fn total_ram_bytes(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_from_raw_parses_or_rejects() {
        assert_eq!(bytes_from_raw(&8u64.to_ne_bytes()), Some(8));
        assert_eq!(bytes_from_raw(&0u64.to_ne_bytes()), None, "zero is unknown");
        assert_eq!(bytes_from_raw(&[0u8; 4]), None, "wrong length");
        assert_eq!(bytes_from_raw(&[]), None, "empty");
        assert_eq!(
            bytes_from_raw(&17_179_869_184u64.to_ne_bytes()),
            Some(17_179_869_184),
            "16 GiB"
        );
    }

    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn non_apple_reports_nothing() {
        assert_eq!(SysctlMemsize::new().total_ram_bytes(), None);
    }

    #[test]
    fn parses_a_normal_meminfo() {
        let t = "MemTotal:        3921408 kB\nMemFree:  100 kB\n";
        assert_eq!(parse_meminfo(t), Some(3_921_408 * 1024));
        assert_eq!(parse_meminfo("MemFree: 1 kB\nMemTotal: 7 kB"), Some(7168));
    }

    #[test]
    fn garbage_and_overflow_give_none() {
        for t in [
            "",
            "MemFree: 5 kB",
            "MemTotal:",
            "MemTotal: abc kB",
            "MemTotal: -5 kB",
            "MemTotal: +5 kB",
            "MemTotal: 5",
            "MemTotal: 5 MB",
            "MemTotal: 5 kB extra",
            "MemTotal: 0 kB",
            "MemTotal: 18446744073709551615 kB",
            "\u{0}\u{1}garbage",
        ] {
            assert_eq!(parse_meminfo(t), None, "{t:?}");
        }
    }

    #[test]
    fn missing_or_invalid_file_gives_none() {
        assert_eq!(
            ProcMeminfo::at("/nonexistent/meminfo").total_ram_bytes(),
            None
        );
        let dir = std::env::temp_dir().join(format!("ies-meminfo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(ProcMeminfo::at(&dir).total_ram_bytes(), None); // a directory
        let bin = dir.join("bin");
        std::fs::write(&bin, [0xFF, 0xFE, 0x00, 0x80]).unwrap();
        assert_eq!(ProcMeminfo::at(&bin).total_ram_bytes(), None);
        let mixed = dir.join("mixed");
        std::fs::write(&mixed, b"MemTotal: 2048 kB\n\xFF\n").unwrap();
        assert_eq!(
            ProcMeminfo::at(&mixed).total_ram_bytes(),
            None,
            "non-UTF-8 is not trusted"
        );
        let ok = dir.join("ok");
        std::fs::write(&ok, "MemTotal: 2048 kB\n").unwrap();
        assert_eq!(ProcMeminfo::at(&ok).total_ram_bytes(), Some(2_097_152));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_device_info_reports_nothing() {
        struct Unknown;
        impl DeviceInfo for Unknown {}
        assert_eq!(Unknown.total_ram_bytes(), None);
    }
}
