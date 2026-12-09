use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

/// Tracks files actively being written during this run so SIGINT or fatal errors
/// can clean up half-written partial files without touching pre-existing files.
#[derive(Debug, Default)]
pub struct PartialFileTracker {
    active: Mutex<HashSet<PathBuf>>,
}

impl PartialFileTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, path: PathBuf) {
        if let Ok(mut guard) = self.active.lock() {
            guard.insert(path);
        }
    }

    pub fn mark_complete(&self, path: &Path) {
        if let Ok(mut guard) = self.active.lock() {
            guard.remove(path);
        }
    }

    pub fn cleanup_all(&self) {
        if let Ok(mut guard) = self.active.lock() {
            for path in guard.drain() {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// Preallocate file length to minimize disk fragmentation during parallel pwrite.
pub fn preallocate_file(file: &File, size: u64) -> io::Result<()> {
    if size > 0 {
        file.set_len(size)?;
    }
    Ok(())
}

/// Positional write that is safe for concurrent calls on the same `File` handle.
#[cfg(unix)]
pub fn write_all_at(file: &File, offset: u64, buf: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
pub fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let written = file.seek_write(buf, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer at offset",
            ));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Best-effort restoration of Unix file permissions and modification timestamp.
pub fn apply_metadata(path: &Path, unix_mode: Option<u32>, mtime_unix: Option<i64>) {
    if let Some(secs) = mtime_unix {
        let time = if secs >= 0 {
            UNIX_EPOCH + Duration::from_secs(secs as u64)
        } else {
            UNIX_EPOCH
        };
        if let Ok(f) = OpenOptions::new().write(true).open(path) {
            let _ = f.set_modified(time);
        }
    }

    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use std::os::unix::fs::PermissionsExt;
        let perms = mode & 0o777;
        if perms != 0 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(perms));
        }
    }

    #[cfg(not(unix))]
    let _ = unix_mode;
}

/// Check if a file already exists on disk with the exact expected uncompressed size.
pub fn matches_existing_size(path: &Path, expected_size: u64) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.len() == expected_size,
        Err(_) => false,
    }
}

/// Streaming-mode `--unwrap` / `--strip-components auto` helper:
/// Repeatedly hoists contents up when `root` contains only a single non-empty directory.
/// Uses a temporary rename to safely handle self-named nesting like `foo/foo/file.txt`.
pub fn hoist_single_dirs(root: &Path) -> io::Result<usize> {
    let mut hoisted = 0usize;
    let pid = std::process::id();

    loop {
        let mut entries = fs::read_dir(root)?
            .filter_map(|e| e.ok())
            .collect::<Vec<_>>();
        if entries.len() != 1 {
            break;
        }
        let only = entries.pop().unwrap();
        let meta = fs::symlink_metadata(only.path())?;
        if !meta.is_dir() {
            break;
        }

        let children: Vec<_> = fs::read_dir(only.path())?
            .filter_map(|e| e.ok())
            .collect();
        if children.is_empty() {
            // Don't collapse an empty leaf directory
            break;
        }

        // Rename single dir to a unique temp sibling inside `root` so `foo/foo` won't collide
        let tmp_name = format!(".zipstream-hoist-{pid}-{hoisted}");
        let tmp_path = root.join(tmp_name);
        fs::rename(only.path(), &tmp_path)?;

        for child in fs::read_dir(&tmp_path)? {
            let child = child?;
            let dst = root.join(child.file_name());
            fs::rename(child.path(), dst)?;
        }
        fs::remove_dir(&tmp_path)?;
        hoisted += 1;
    }

    Ok(hoisted)
}
