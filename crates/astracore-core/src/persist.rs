//! Atomic, private JSON persistence shared by configuration and daemon state.
use serde::Serialize;
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) const CONFIG_LIMIT: u64 = 1024 * 1024;
pub(crate) const STATE_LIMIT: u64 = 16 * CONFIG_LIMIT;

fn too_large(limit: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("JSON file exceeds {limit} bytes"),
    )
}

/// Check the opened file and read one extra byte to detect concurrent growth.
/// A valid JSON prefix followed by more content is never accepted.
pub(crate) fn read_file(file: &fs::File, limit: u64) -> io::Result<Vec<u8>> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular JSON file",
        ));
    }
    if metadata.len() > limit {
        return Err(too_large(limit));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large(limit));
    }
    Ok(bytes)
}

pub(crate) fn read_path(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    read_file(&file, limit)
}

fn unchanged(path: &Path, bytes: &[u8], owner: u32) -> io::Result<bool> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    Ok(meta.is_file()
        && meta.uid() == owner
        && meta.nlink() == 1
        && meta.mode() & 0o7777 == 0o600
        && meta.len() == bytes.len() as u64
        && read_file(&file, bytes.len() as u64)? == bytes)
}

/// Write `value` as pretty JSON with mode 0600, then fsync the file and directory.
/// With `replace`, an existing file is atomically replaced; otherwise it is never overwritten.
/// Symlinked destinations are refused.
pub fn write_json(
    path: &Path,
    value: &impl Serialize,
    replace: bool,
    limit: u64,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > limit {
        return Err(too_large(limit));
    }
    write_bytes(path, &bytes, replace)
}

pub(crate) fn write_bytes(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "refusing to replace a symlinked file",
        ));
    }
    if replace && unchanged(path, bytes, crate::service::effective_uid()).unwrap_or(false) {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".astracore-{}-{id}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        if replace {
            fs::rename(&temp, path)
        } else {
            fs::hard_link(&temp, path)
        }
    })();
    let _ = fs::remove_file(&temp);
    if result.is_ok() {
        fs::File::open(parent)?.sync_all()?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn bounded_reads_and_writes_preserve_last_good_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write_json(&path, &true, false, 5).unwrap();
        assert_eq!(read_path(&path, 5).unwrap(), b"true\n");
        assert_eq!(
            read_path(&path, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(read_path(dir.path(), 5).is_err());
        assert!(write_json(&path, &false, true, 5).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"true\n");
        assert_eq!(
            write_json(&path, &true, false, 5).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn matching_content_still_repairs_permissions_and_breaks_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_json(&path, &true, true, 5).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_json(&path, &true, true, 5).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let alias = dir.path().join("alias.json");
        fs::hard_link(&path, &alias).unwrap();
        write_json(&path, &true, true, 5).unwrap();
        assert_ne!(
            fs::metadata(&path).unwrap().ino(),
            fs::metadata(&alias).unwrap().ino()
        );
        let link = dir.path().join("link.json");
        symlink(&path, &link).unwrap();
        assert!(write_json(&link, &true, true, 5).is_err());
        assert!(link.is_symlink());
    }
}
