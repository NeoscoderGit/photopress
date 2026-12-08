//! Filesystem `PackStore` (feature `fs`): journals and sealed packs as plain files in one flat
//! directory. No `unsafe`.
//!
//! Safety rules (DATA_INTEGRITY.md, PACK_FORMAT 3):
//! - Names are only `StoreName` (validated flat names, no separators), joined to the root; a
//!   symlink at a store path is refused, so a name can never lead outside the root.
//! - `create_new` uses `O_EXCL` (`create_new`); `append` opens an existing file in append mode and
//!   never creates; `sync` is `fsync` of the file; `sync_dir` is `fsync` of the directory. Only a
//!   successful `sync` is a safe point. A failed `sync` is returned as an error and never retried
//!   as if it had succeeded.
//! - `rename` never replaces: it links `to` (fails if it exists, atomically) then removes `from`.
//!   A crash between the two leaves both names with identical content, never a lost file.
//!   It needs `hard_link` support from the filesystem; where that is missing (some FAT or
//!   network mounts) `rename` fails closed with an error and `seal` writes no final pack.
//! - Out of space maps to `PortError::StorageFull`; a cut write keeps its prefix and errors (torn
//!   tail handling lives in the journal scan, not here).
//! - `put`/`get` keep records as `records/<sha256 hex of the id>`, written to a temp name, fsynced,
//!   renamed and the directory fsynced, so a record is whole or absent. `get` refuses a file
//!   larger than `max_get` (default `MAX_GET_BYTES`) before reading it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use photopress_core::hash::sha256;
use photopress_core::ports::PackStore;
use photopress_domain::pack::hex_id;
use photopress_domain::{PortError, RecordId, StoreName};

const RECORDS_DIR: &str = "records";

/// Default cap of `get` (the default `max_pack_bytes`): a record file larger than this is refused
/// before it is read (bounded memory, SECURITY.md).
pub const MAX_GET_BYTES: u64 = 67_108_864;

/// Plain-file pack store rooted at one directory.
#[derive(Debug, Clone)]
pub struct FsPackStore {
    root: PathBuf,
    max_get: u64,
}

fn io_step(step: &'static str) -> PortError {
    PortError::EncodeFailed { step }
}

fn no_file(step: &'static str) -> PortError {
    PortError::DecodeFailed { step }
}

/// Maps an IO error to a port error; out of space or quota is `StorageFull`.
fn map_io(e: &io::Error, step: &'static str) -> PortError {
    match e.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => PortError::StorageFull,
        io::ErrorKind::NotFound => no_file(step),
        io::ErrorKind::AlreadyExists => io_step("store_exists"),
        _ => io_step(step),
    }
}

impl FsPackStore {
    /// Opens a store over an existing directory.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, PortError> {
        let root = root.into();
        let meta = fs::metadata(&root).map_err(|e| map_io(&e, "store_root"))?;
        if !meta.is_dir() {
            return Err(io_step("store_root"));
        }
        Ok(Self {
            root,
            max_get: MAX_GET_BYTES,
        })
    }

    /// Lowers (or raises) the largest record `get` will read.
    pub fn with_max_get_bytes(mut self, max_get: u64) -> Self {
        self.max_get = max_get;
        self
    }

    fn path(&self, name: &StoreName) -> PathBuf {
        self.root.join(name.as_str())
    }

    /// Path of an existing entry that must be a regular file and not a symlink.
    fn existing(&self, name: &StoreName, step: &'static str) -> Result<PathBuf, PortError> {
        let p = self.path(name);
        let meta = fs::symlink_metadata(&p).map_err(|e| map_io(&e, step))?;
        if !meta.file_type().is_file() {
            return Err(io_step(step));
        }
        Ok(p)
    }

    fn sync_path(dir: &Path) -> Result<(), PortError> {
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| map_io(&e, "sync_dir"))
    }

    fn record_paths(&self, id: &RecordId) -> (PathBuf, PathBuf) {
        let hex = hex_id(sha256(id.as_str().as_bytes()).as_bytes());
        let dir = self.root.join(RECORDS_DIR);
        (
            dir.join(format!("{hex}.rec")),
            dir.join(format!("{hex}.tmp")),
        )
    }
}

impl PackStore for FsPackStore {
    fn put(&self, id: &RecordId, bytes: &[u8]) -> Result<(), PortError> {
        let dir = self.root.join(RECORDS_DIR);
        match fs::create_dir(&dir) {
            Ok(()) => Self::sync_path(&self.root)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(map_io(&e, "put")),
        }
        let (final_path, tmp_path) = self.record_paths(id);
        let write = || -> io::Result<()> {
            let _ = fs::remove_file(&tmp_path);
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            // Replacing is intended here: same id, same content (idempotent resend).
            fs::rename(&tmp_path, &final_path)
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            map_io(&e, "put")
        })?;
        Self::sync_path(&dir)
    }

    fn get(&self, id: &RecordId) -> Result<Option<Vec<u8>>, PortError> {
        let (final_path, _) = self.record_paths(id);
        let file = match File::open(&final_path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(map_io(&e, "get")),
        };
        let len = file.metadata().map_err(|e| map_io(&e, "get"))?.len();
        if len > self.max_get {
            return Err(PortError::Domain {
                code: photopress_domain::ErrorCode::OverSizeCap,
                step: "get_size",
            });
        }
        // `take` keeps the read bounded even if the file grows after the length check.
        let mut out = Vec::new();
        file.take(self.max_get.saturating_add(1))
            .read_to_end(&mut out)
            .map_err(|e| map_io(&e, "get"))?;
        if u64::try_from(out.len()).map_or(true, |n| n > self.max_get) {
            return Err(PortError::Domain {
                code: photopress_domain::ErrorCode::OverSizeCap,
                step: "get_size",
            });
        }
        Ok(Some(out))
    }

    fn create_new(&self, name: &StoreName) -> Result<(), PortError> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path(name))
            .map(|_| ())
            .map_err(|e| map_io(&e, "create_new"))
    }

    fn append(&self, name: &StoreName, bytes: &[u8]) -> Result<(), PortError> {
        let p = self.existing(name, "append")?;
        let mut f = OpenOptions::new()
            .append(true)
            .open(p)
            .map_err(|e| map_io(&e, "append"))?;
        f.write_all(bytes).map_err(|e| map_io(&e, "append"))
    }

    fn sync(&self, name: &StoreName) -> Result<(), PortError> {
        let p = self.existing(name, "sync")?;
        OpenOptions::new()
            .append(true)
            .open(p)
            .and_then(|f| f.sync_all())
            .map_err(|e| map_io(&e, "sync"))
    }

    fn sync_dir(&self) -> Result<(), PortError> {
        Self::sync_path(&self.root)
    }

    fn read_at(&self, name: &StoreName, offset: u64, len: usize) -> Result<Vec<u8>, PortError> {
        let p = self.existing(name, "read_at")?;
        let mut f = File::open(p).map_err(|e| map_io(&e, "read_at"))?;
        let size = f.metadata().map_err(|e| map_io(&e, "read_at"))?.len();
        if offset >= size {
            return Ok(Vec::new());
        }
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| map_io(&e, "read_at"))?;
        // Capacity is bounded by what the file can supply, never by the caller's `len`.
        let room = usize::try_from(size - offset).unwrap_or(usize::MAX);
        let mut out = Vec::with_capacity(len.min(room));
        let want = u64::try_from(len).unwrap_or(u64::MAX);
        f.take(want)
            .read_to_end(&mut out)
            .map_err(|e| map_io(&e, "read_at"))?;
        Ok(out)
    }

    fn len(&self, name: &StoreName) -> Result<u64, PortError> {
        let p = self.existing(name, "len")?;
        fs::metadata(p)
            .map(|m| m.len())
            .map_err(|e| map_io(&e, "len"))
    }

    fn rename(&self, from: &StoreName, to: &StoreName) -> Result<(), PortError> {
        let src = self.existing(from, "rename")?;
        // `hard_link` fails atomically when `to` exists: never replaces a file.
        fs::hard_link(&src, self.path(to)).map_err(|e| map_io(&e, "rename"))?;
        fs::remove_file(&src).map_err(|e| map_io(&e, "rename"))
    }

    fn remove(&self, name: &StoreName) -> Result<(), PortError> {
        let p = self.path(name);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_dir() => Err(io_step("remove")),
            Ok(_) => match fs::remove_file(&p) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(map_io(&e, "remove")),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(map_io(&e, "remove")),
        }
    }

    fn list(&self) -> Result<Vec<StoreName>, PortError> {
        let mut names = Vec::new();
        let rd = fs::read_dir(&self.root).map_err(|e| map_io(&e, "list"))?;
        for entry in rd {
            let entry = entry.map_err(|e| map_io(&e, "list"))?;
            let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            if !is_file {
                continue; // directories (records/) and symlinks are not store files
            }
            if let Some(Ok(name)) = entry.file_name().to_str().map(StoreName::new) {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photopress_domain::ErrorCode;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Unique temp dir, removed on drop.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let p = std::env::temp_dir().join(format!("ie-fs-{}-{n}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sn(s: &str) -> StoreName {
        StoreName::new(s).unwrap()
    }

    fn store() -> (Tmp, FsPackStore) {
        let t = Tmp::new();
        let s = FsPackStore::open(&t.0).unwrap();
        (t, s)
    }

    #[test]
    fn create_append_sync_read_len() {
        let (_t, s) = store();
        let j = sn("day.iej");
        s.create_new(&j).unwrap();
        s.sync_dir().unwrap();
        assert_eq!(s.len(&j).unwrap(), 0);
        s.append(&j, b"hello ").unwrap();
        s.append(&j, b"world").unwrap();
        s.sync(&j).unwrap();
        assert_eq!(s.len(&j).unwrap(), 11);
        assert_eq!(s.read_at(&j, 0, 100).unwrap(), b"hello world");
        assert_eq!(s.read_at(&j, 6, 3).unwrap(), b"wor");
        assert_eq!(s.read_at(&j, 11, 5).unwrap(), b"");
        assert_eq!(s.read_at(&j, 99, 5).unwrap(), b"");
        assert_eq!(s.read_at(&j, 0, 0).unwrap(), b"");
        // A huge `len` must not allocate `len` bytes.
        assert_eq!(s.read_at(&j, 6, usize::MAX).unwrap(), b"world");
    }

    #[test]
    fn create_new_refuses_existing_and_keeps_content() {
        let (_t, s) = store();
        let j = sn("a.iej");
        s.create_new(&j).unwrap();
        s.append(&j, b"keep").unwrap();
        let e = s.create_new(&j).unwrap_err();
        assert_eq!(e.code(), ErrorCode::EncodeFailed);
        assert_eq!(s.read_at(&j, 0, 10).unwrap(), b"keep");
    }

    #[test]
    fn append_and_sync_never_create() {
        let (_t, s) = store();
        let j = sn("ghost.iej");
        assert!(s.append(&j, b"x").is_err());
        assert!(s.sync(&j).is_err());
        assert!(s.len(&j).is_err());
        assert!(s.read_at(&j, 0, 1).is_err());
        assert!(s.list().unwrap().is_empty());
    }

    #[test]
    fn rename_never_replaces_and_moves() {
        let (_t, s) = store();
        let (a, b) = (sn("a.tmp"), sn("b.iepk"));
        s.create_new(&a).unwrap();
        s.append(&a, b"pack").unwrap();
        s.sync(&a).unwrap();
        s.rename(&a, &b).unwrap();
        s.sync_dir().unwrap();
        assert_eq!(s.list().unwrap(), vec![b.clone()]);
        assert_eq!(s.read_at(&b, 0, 10).unwrap(), b"pack");
        // Target exists: refused, both untouched.
        s.create_new(&a).unwrap();
        s.append(&a, b"other").unwrap();
        assert!(s.rename(&a, &b).is_err());
        assert_eq!(s.read_at(&a, 0, 10).unwrap(), b"other");
        assert_eq!(s.read_at(&b, 0, 10).unwrap(), b"pack");
        // Missing source: error.
        assert!(s.rename(&sn("nope"), &sn("x")).is_err());
    }

    #[test]
    fn remove_is_idempotent_and_list_sorted() {
        let (_t, s) = store();
        for n in ["c", "a", "b"] {
            s.create_new(&sn(n)).unwrap();
        }
        assert_eq!(s.list().unwrap(), vec![sn("a"), sn("b"), sn("c")]);
        s.remove(&sn("b")).unwrap();
        s.remove(&sn("b")).unwrap();
        s.remove(&sn("never")).unwrap();
        s.sync_dir().unwrap();
        assert_eq!(s.list().unwrap(), vec![sn("a"), sn("c")]);
    }

    #[test]
    fn list_skips_dirs_foreign_names_and_symlinks() {
        let (t, s) = store();
        s.create_new(&sn("ok")).unwrap();
        fs::create_dir(t.0.join("subdir")).unwrap();
        fs::write(t.0.join("bad name"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(t.0.join("ok"), t.0.join("link")).unwrap();
        assert_eq!(s.list().unwrap(), vec![sn("ok")]);
        assert!(s.remove(&sn("subdir")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cannot_escape_the_root() {
        let (t, s) = store();
        let outside = Tmp::new();
        let target = outside.0.join("secret");
        fs::write(&target, b"outside").unwrap();
        std::os::unix::fs::symlink(&target, t.0.join("link")).unwrap();
        let l = sn("link");
        assert!(s.append(&l, b"pwn").is_err());
        assert!(s.sync(&l).is_err());
        assert!(s.read_at(&l, 0, 10).is_err());
        assert!(s.len(&l).is_err());
        assert!(s.create_new(&l).is_err());
        assert!(s.rename(&l, &sn("moved")).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"outside");
        // Removing the name unlinks the symlink, never its target.
        s.remove(&l).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"outside");
    }

    #[test]
    fn names_cannot_traverse() {
        for bad in ["../x", "a/b", "..", ".", "/etc/passwd", "a\\b", ""] {
            assert!(StoreName::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn open_requires_existing_directory() {
        let t = Tmp::new();
        assert!(FsPackStore::open(t.0.join("missing")).is_err());
        let f = t.0.join("file");
        fs::write(&f, b"x").unwrap();
        assert!(FsPackStore::open(f).is_err());
    }

    #[test]
    fn get_refuses_files_over_the_limit_before_reading() {
        let (_t, s) = store();
        let s = s.with_max_get_bytes(10);
        let id = RecordId::new("big").unwrap();
        s.put(&id, &[7u8; 11]).unwrap();
        let e = s.get(&id).unwrap_err();
        assert_eq!(e.code(), ErrorCode::OverSizeCap);
        let ok = RecordId::new("small").unwrap();
        s.put(&ok, &[7u8; 10]).unwrap();
        assert_eq!(s.get(&ok).unwrap().unwrap().len(), 10);
    }

    #[test]
    fn put_get_roundtrip_and_isolation() {
        let (_t, s) = store();
        let id = RecordId::new("rec/with:odd chars/../x").unwrap();
        assert_eq!(s.get(&id).unwrap(), None);
        s.put(&id, b"one").unwrap();
        assert_eq!(s.get(&id).unwrap().unwrap(), b"one");
        s.put(&id, b"one").unwrap();
        let other = RecordId::new("rec-2").unwrap();
        s.put(&other, b"two").unwrap();
        assert_eq!(s.get(&other).unwrap().unwrap(), b"two");
        assert_eq!(s.get(&id).unwrap().unwrap(), b"one");
        // Records are not store files.
        assert!(s.list().unwrap().is_empty());
    }

    #[test]
    fn io_error_mapping() {
        let full = io::Error::from(io::ErrorKind::StorageFull);
        assert_eq!(map_io(&full, "append").code(), ErrorCode::StorageFull);
        let quota = io::Error::from(io::ErrorKind::QuotaExceeded);
        assert_eq!(map_io(&quota, "append").code(), ErrorCode::StorageFull);
        let other = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(map_io(&other, "append").code(), ErrorCode::EncodeFailed);
    }

    /// `/dev/full` fails every write with ENOSPC: drives the real syscall path to `StorageFull`.
    #[cfg(target_os = "linux")]
    #[test]
    fn real_enospc_maps_to_storage_full() {
        let mut f = OpenOptions::new().write(true).open("/dev/full").unwrap();
        let e = f.write_all(b"x").unwrap_err();
        assert_eq!(map_io(&e, "append").code(), ErrorCode::StorageFull);
    }

    /// Append after a cut keeps the prefix that landed and later appends continue at the end
    /// (the journal scan, not the store, deals with the torn tail).
    #[test]
    fn append_continues_at_end() {
        let (_t, s) = store();
        let j = sn("j");
        s.create_new(&j).unwrap();
        s.append(&j, b"abc").unwrap();
        s.append(&j, b"").unwrap();
        s.append(&j, b"def").unwrap();
        assert_eq!(s.read_at(&j, 0, 10).unwrap(), b"abcdef");
    }

    #[test]
    fn reopen_sees_synced_data() {
        let t = Tmp::new();
        {
            let s = FsPackStore::open(&t.0).unwrap();
            s.create_new(&sn("j")).unwrap();
            s.append(&sn("j"), b"data").unwrap();
            s.sync(&sn("j")).unwrap();
            s.sync_dir().unwrap();
        }
        let s = FsPackStore::open(&t.0).unwrap();
        assert_eq!(s.read_at(&sn("j"), 0, 10).unwrap(), b"data");
    }
}
