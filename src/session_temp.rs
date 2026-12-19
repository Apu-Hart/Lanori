use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::paths::{AppPaths, is_reparse_or_symlink};

const MARKER: &[u8] = b"TerraLink javac workspace v1";
const LOCK_NAME: &str = "session.lock";
const STALE_AGE: Duration = Duration::from_secs(24 * 3600);

struct Session {
    path: PathBuf,
    lock: Option<File>,
}

fn temp_root(paths: &AppPaths) -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let identity = Sha256::digest(paths.root.as_os_str().as_encoded_bytes());
    let id = hex::encode(&identity[..12]);
    let root = crate::paths::compatible_path(&base,
        &format!("Lanori-sessions-{id}"), &format!("TerraLink-sessions-{id}"))?;
    if !root.try_exists()? {
        return Ok(root);
    }
    check_dir(&base, &root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let info = fs::metadata(&root)?;
        if info.mode() & 0o077 != 0 || info.uid() != fs::metadata(&paths.root)?.uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "会话目录的所有者或权限不匹配",
            ));
        }
    }
    Ok(root)
}

fn check_dir(parent: &Path, path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path.parent() != Some(parent)
        || is_reparse_or_symlink(parent)
        || is_reparse_or_symlink(path)
        || !path.is_dir()
        || path.canonicalize()?.parent() != Some(parent.canonicalize()?.as_path())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "拒绝使用不安全的会话目录",
        ));
    }
    Ok(())
}

fn has_id(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub(crate) fn reap_stale(paths: &AppPaths) -> io::Result<()> {
    let root = temp_root(paths)?;
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                log_cleanup_error(&root, &error);
                continue;
            }
        };
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| has_id(name, "session-"))
        {
            continue;
        }
        let path = entry.path();
        match stale_session(&path) {
            Ok(session) => drop(session),
            Err(error) => log_cleanup_error(&path, &error),
        }
    }
    Ok(())
}

fn stale_session(path: &Path) -> io::Result<Option<Session>> {
    if is_reparse_or_symlink(path) || !path.is_dir() {
        return Ok(None);
    }
    let lock_path = path.join(LOCK_NAME);
    let metadata = match fs::symlink_metadata(&lock_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !metadata.is_file()
        || is_reparse_or_symlink(&lock_path)
        || !metadata
            .modified()?
            .elapsed()
            .is_ok_and(|age| age >= STALE_AGE)
    {
        return Ok(None);
    }
    let mut lock = OpenOptions::new().read(true).write(true).open(lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(error)) => return Err(error),
    }
    let mut marker = Vec::new();
    (&mut lock)
        .take(MARKER.len() as u64 + 1)
        .read_to_end(&mut marker)?;
    Ok((marker == MARKER).then(|| Session {
        path: path.to_owned(),
        lock: Some(lock),
    }))
}

fn check_outputs(path: &Path, depth: usize) -> io::Result<()> {
    if depth > 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "保留层级异常的会话目录",
        ));
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if is_reparse_or_symlink(&path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "保留含重解析点的会话目录",
            ));
        }
        if kind.is_dir() {
            check_outputs(&path, depth + 1)?;
        } else if !kind.is_file()
            || !path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| matches!(ext, "java" | "class"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "保留含未知文件的会话目录",
            ));
        }
    }
    Ok(())
}

fn remove_workspace(parent: &Path, path: &Path) -> io::Result<()> {
    check_dir(parent, path)?;
    check_outputs(path, 0)?;
    fs::remove_dir_all(path)
}

fn log_cleanup_error(path: &Path, error: &io::Error) {
    crate::logging!("Temp", "Session cleanup failed for {}: {}", path.display(), error);
}

impl Session {
    fn cleanup(&mut self) -> io::Result<()> {
        let root = self
            .path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "无效的会话根目录"))?;
        check_dir(root, &self.path)?;
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if entry.file_name() == LOCK_NAME {
                continue;
            }
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| has_id(name, "job-"))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "保留含未知项目的会话目录",
                ));
            }
            remove_workspace(&self.path, &entry.path())?;
        }
        let lock = self.path.join(LOCK_NAME);
        if is_reparse_or_symlink(&lock) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "保留不安全的会话锁文件",
            ));
        }
        drop(self.lock.take());
        fs::remove_file(&lock)?;
        if let Err(error) = fs::remove_dir(&self.path) {
            // Keep the ownership marker so the next launch can validate this directory
            if let Err(restore) = check_dir(root, &self.path).and_then(|()| {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock)?
                    .write_all(MARKER)
            }) {
                log_cleanup_error(&lock, &restore);
            }
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            log_cleanup_error(&self.path, &error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::time::SystemTime;

    #[test]
    fn cleanup_preserves_unknown_files_and_reaps_the_session_when_safe() {
        let root = std::env::temp_dir().join(format!(
            "terralink-session-test-{}",
            crate::session::random_id_hex(12)
        ));
        let paths = AppPaths::from_root(root.clone()).unwrap();

        let temp = temp_root(&paths).unwrap();
        let session = temp.join(format!("session-{}", crate::session::random_id_hex(16)));
        let job = session.join(format!("job-{}", crate::session::random_id_hex(16)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&temp).unwrap();
        }
        fs::create_dir_all(&job).unwrap();
        let unexpected = job.join("keep.png");
        fs::write(job.join("fixture.java"), b"class Fixture {}").unwrap();
        fs::write(&unexpected, b"test data").unwrap();
        let lock_path = session.join(LOCK_NAME);
        fs::write(&lock_path, MARKER).unwrap();
        let stale = SystemTime::now() - STALE_AGE - Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&lock_path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(stale))
            .unwrap();

        reap_stale(&paths).unwrap();
        assert_eq!(fs::read(&unexpected).unwrap(), b"test data");
        assert_eq!(fs::read(&lock_path).unwrap(), MARKER);
        fs::remove_file(unexpected).unwrap();
        reap_stale(&paths).unwrap();
        assert!(!session.exists());
        fs::remove_dir(temp).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
