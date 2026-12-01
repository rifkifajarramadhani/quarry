//! Temporary files for result chunks that exceed the memory budget.
//!
//! Each core process owns one directory, `<root>/<random>/`, and holds an
//! exclusive OS lock on `<dir>/lock` for its lifetime. Several VS Code
//! windows share the same root, so stale-file cleanup only removes
//! directories whose lock nobody holds: a crashed core's files go, a live
//! sibling's stay.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

const LOCK_FILE: &str = "lock";
/// A directory without a lock file may be one a sibling is creating right
/// now; only remove it once it is clearly abandoned.
const UNLOCKED_GRACE: Duration = Duration::from_secs(60);

/// This process's spill directory. Dropping it removes the directory.
#[derive(Debug)]
pub struct SpillDir {
    path: PathBuf,
    /// Held open to keep the exclusive lock; closed explicitly in `Drop`
    /// before removing the directory so Windows permits deletion.
    lock: Option<File>,
}

impl SpillDir {
    /// Creates a fresh, locked directory under `root`.
    pub fn create(root: &Path) -> io::Result<Arc<Self>> {
        create_private_dir_all(root)?;
        let path = root.join(uuid::Uuid::new_v4().simple().to_string());
        create_private_dir(&path)?;
        let lock = open_private_new(false, &path.join(LOCK_FILE))?;
        lock.try_lock().map_err(io::Error::other)?;
        Ok(Arc::new(Self {
            path,
            lock: Some(lock),
        }))
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Creates a new chunk file in this directory. Holds a reference to the
    /// directory so shutdown cannot remove it while a chunk file is in use.
    pub fn create_file(self: &Arc<Self>, name: &str) -> io::Result<SpillFile> {
        let path = self.path.join(name);
        let file = open_private_new(true, &path)?;
        Ok(SpillFile {
            path,
            file: Mutex::new(Some(file)),
            len: 0,
            _dir: Arc::clone(self),
        })
    }
}

impl Drop for SpillDir {
    fn drop(&mut self) {
        // Release the lock handle before removing the directory so Windows
        // does not reject removal with ERROR_SHARING_VIOLATION.
        self.lock.take();
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(error = %err, "could not remove the result spill directory");
        }
    }
}

fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn open_private_new(read: bool, path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).read(read).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// Removes spill directories under `root` left behind by cores that are no
/// longer running. Returns how many it removed.
pub fn remove_stale(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && is_abandoned(&path) && fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn is_abandoned(dir: &Path) -> bool {
    match File::open(dir.join(LOCK_FILE)) {
        // Taking the lock proves no live core holds it. The lock is released
        // when `file` drops at the end of this arm.
        Ok(file) => file.try_lock().is_ok(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::metadata(dir)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > UNLOCKED_GRACE),
        Err(_) => false,
    }
}

/// An append-only file of length-prefixed chunks. Dropping it removes the
/// file.
#[derive(Debug)]
pub struct SpillFile {
    path: PathBuf,
    file: Mutex<Option<File>>,
    len: u64,
    _dir: Arc<SpillDir>,
}

impl SpillFile {
    /// Appends one encoded chunk and returns its offset.
    pub fn append(&mut self, bytes: &[u8]) -> io::Result<u64> {
        let file = self
            .file
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .ok_or_else(|| io::Error::other("spill file already closed"))?;
        let offset = self.len;
        let len = u32::try_from(bytes.len())
            .map_err(|_| io::Error::other("a result chunk exceeds 4 GiB"))?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&len.to_le_bytes())?;
        file.write_all(bytes)?;
        self.len = offset + 4 + u64::from(len);
        Ok(offset)
    }

    /// Reads the chunk written at `offset`.
    pub fn read(&self, offset: u64) -> io::Result<Vec<u8>> {
        let mut guard = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let file = guard
            .as_mut()
            .ok_or_else(|| io::Error::other("spill file already closed"))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut len = [0; 4];
        file.read_exact(&mut len)?;
        let len = usize::try_from(u32::from_le_bytes(len)).map_err(io::Error::other)?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        // Close the handle before removing the file so Windows does not reject
        // deletion with ERROR_SHARING_VIOLATION.
        self.file
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_round_trip_and_files_are_removed_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let dir = SpillDir::create(root.path()).unwrap();
        let mut file = dir.create_file("r-1").unwrap();
        let a = file.append(b"alpha").unwrap();
        let b = file.append(b"").unwrap();
        let c = file.append(b"gamma!").unwrap();
        assert_eq!(file.read(c).unwrap(), b"gamma!");
        assert_eq!(file.read(a).unwrap(), b"alpha");
        assert_eq!(file.read(b).unwrap(), b"");
        let path = file.path().to_owned();
        drop(file);
        assert!(!path.exists());

        let dir_path = dir.path().to_owned();
        drop(dir);
        assert!(!dir_path.exists());
    }

    #[test]
    fn stale_cleanup_spares_live_directories() {
        let root = tempfile::tempdir().unwrap();
        let live = SpillDir::create(root.path()).unwrap();

        // A crashed core leaves an unlocked directory behind.
        let stale = root.path().join("stale");
        fs::create_dir(&stale).unwrap();
        File::create(stale.join(LOCK_FILE)).unwrap();
        fs::write(stale.join("r-9"), b"old rows").unwrap();
        // A sibling that has not created its lock file yet is spared.
        let fresh = root.path().join("fresh");
        fs::create_dir(&fresh).unwrap();

        assert_eq!(remove_stale(root.path()), 1);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(live.path().exists());
        assert_eq!(remove_stale(&root.path().join("missing")), 0);
    }
}
