use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataDirSource {
    KnownFolderRoamingAppData,
    EnvAppData,
    EnvUserProfile,
    EnvOverride,
    ExplicitRoot,
    #[cfg(not(target_os = "windows"))]
    PlatformData,
}

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub root: PathBuf,
    pub source: DataDirSource,
    pub config: PathBuf,
    pub identity: PathBuf,
    pub runtime: PathBuf,
    pub cache: PathBuf,
    pub logs: PathBuf,
}

pub fn active_data_dir_override() -> Option<PathBuf> {
    ["LANORI_DATA_DIR", "TERRALINK_DATA_DIR"].into_iter().find_map(|key| {
        let raw = std::env::var_os(key)?;
        let path = raw.to_string_lossy();
        let path = path.trim();
        (!path.is_empty()).then(|| PathBuf::from(path))
    })
}

// Keep the existing root and SQLite sidecars together, including across rollback.
pub(crate) fn compatible_path(base: &Path, current: &str, legacy: &str) -> io::Result<PathBuf> {
    for name in [current, legacy] {
        let path = base.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(base.join(current))
}

fn data_root(base: &Path) -> io::Result<PathBuf> {
    compatible_path(base, "Lanori", "TerraLink")
}

impl AppPaths {
    pub fn resolve() -> io::Result<Self> {
        let (root, source) = if let Some(override_dir) = active_data_dir_override() {
            if !override_dir.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "数据目录必须是绝对路径: {}",
                        override_dir.display()
                    ),
                ));
            }
            (override_dir, DataDirSource::EnvOverride)
        } else {
            default_appdata_root()?
        };
        Self::from_root_with_source(root, source)
    }

    pub fn from_root(root: PathBuf) -> io::Result<Self> {
        Self::from_root_with_source(root, DataDirSource::ExplicitRoot)
    }

    pub fn from_root_with_source(root: PathBuf, source: DataDirSource) -> io::Result<Self> {
        ensure_safe_dir(&root)?;
        verify_dir_writable(&root)?;
        let version = env!("TERRACOTTA_VERSION");
        let paths = Self {
            config: root.join("config"),
            identity: root.join("identity"),
            runtime: root.join("runtime").join(version),
            cache: root.join("cache"),
            logs: root.join("logs"),
            root,
            source,
        };
        for dir in [
            &paths.config,
            &paths.identity,
            &paths.runtime,
            &paths.cache,
            &paths.logs,
        ] {
            ensure_safe_dir(dir)?;
        }
        Ok(paths)
    }

    pub fn safe_child(&self, base: &Path, relative_name: &str) -> io::Result<PathBuf> {
        let rel = Path::new(relative_name);
        if rel.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("禁止绝对路径: {relative_name}"),
            ));
        }
        let mut count = 0usize;
        for comp in rel.components() {
            match comp {
                Component::Normal(_) => count += 1,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("路径包含非法穿越段: {relative_name}"),
                    ));
                }
            }
        }
        if count == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "空文件名"));
        }
        let candidate = base.join(rel);
        if candidate.exists() && is_reparse_or_symlink(&candidate) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("拒绝访问符号链接或重解析点: {}", candidate.display()),
            ));
        }
        Ok(candidate)
    }
}

#[cfg(target_os = "windows")]
fn known_folder_roaming_appdata() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use winapi::shared::winerror::S_OK;
    use winapi::um::combaseapi::CoTaskMemFree;
    use winapi::um::knownfolders::FOLDERID_RoamingAppData;
    use winapi::um::shlobj::SHGetKnownFolderPath;

    let mut raw_ptr: *mut u16 = std::ptr::null_mut();
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_RoamingAppData,
            0,
            std::ptr::null_mut(),
            &mut raw_ptr,
        )
    };
    if hr != S_OK || raw_ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    unsafe {
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw_ptr, len);
        let path = PathBuf::from(OsString::from_wide(slice));
        CoTaskMemFree(raw_ptr as *mut _);
        if path.is_absolute() { Some(path) } else { None }
    }
}

fn default_appdata_root() -> io::Result<(PathBuf, DataDirSource)> {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let trimmed = appdata.to_string_lossy().trim().to_string();
            let p = PathBuf::from(trimmed);
            if p.is_absolute() {
                return Ok((data_root(&p)?, DataDirSource::EnvAppData));
            }
        }
        if let Some(known) = known_folder_roaming_appdata() {
            return Ok((
                data_root(&known)?,
                DataDirSource::KnownFolderRoamingAppData,
            ));
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let trimmed = profile.to_string_lossy().trim().to_string();
            let p = PathBuf::from(trimmed);
            if p.is_absolute() {
                return Ok((
                    data_root(&p.join("AppData").join("Roaming"))?,
                    DataDirSource::EnvUserProfile,
                ));
            }
        }
        Err(io::Error::other(
            "无法定位当前用户的 %APPDATA% 目录（APPDATA、KnownFolder、USERPROFILE 均不可用）",
        ))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let legacy = home.as_ref().map(|path| path.join(".terralink"));
        if let Some(legacy) = legacy
            && (legacy.exists() || is_reparse_or_symlink(&legacy))
        {
            return Ok((legacy, DataDirSource::EnvUserProfile));
        }
        #[cfg(target_os = "macos")]
        let data = home.map(|path| path.join("Library/Application Support"));
        #[cfg(not(target_os = "macos"))]
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| home.map(|path| path.join(".local/share")));
        let base = data.ok_or_else(|| io::Error::other("无法定位用户数据目录"))?;
        Ok((data_root(&base)?, DataDirSource::PlatformData))
    }
}

pub fn is_reparse_or_symlink(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn wrap_io_error(op: &str, path: &Path, err: io::Error) -> io::Error {
    let kind = err.kind();
    let code_suffix = err
        .raw_os_error()
        .map(|c| format!(" [os error {c}]"))
        .unwrap_or_default();
    io::Error::new(
        kind,
        format!("{op} 失败: {} -> {err}{code_suffix}", path.display()),
    )
}

pub fn ensure_safe_dir(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if is_reparse_or_symlink(dir) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("拒绝使用符号链接或重解析点目录: {}", dir.display()),
            ));
        }
        if meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("目录路径存在同名文件冲突: {}", dir.display()),
            ));
        }
    }
    if let Err(err) = fs::create_dir_all(dir) {
        return Err(wrap_io_error("创建目录", dir, err));
    }
    if is_reparse_or_symlink(dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("目标目录为重解析点: {}", dir.display()),
        ));
    }
    Ok(())
}

fn verify_dir_writable(dir: &Path) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".lanori-write-probe.{}.{seq}.tmp", std::process::id()));
    let create_res = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match create_res {
        Ok(file) => {
            drop(file);
            if let Err(err) = fs::remove_file(&probe) {
                return Err(wrap_io_error("清理目录可写性探测文件", &probe, err));
            }
            Ok(())
        }
        Err(err) => Err(wrap_io_error("校验数据目录写入权限", &probe, err)),
    }
}

/// Atomic write via sibling temp file, `sync_all`, and rename with symlink checks
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);

    if let Some(parent) = path.parent() {
        ensure_safe_dir(parent)?;
    }
    if path.exists() && is_reparse_or_symlink(path) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("拒绝写入符号链接目标: {}", path.display()),
        ));
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| wrap_io_error("创建临时文件", &tmp, e))?;
        if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(wrap_io_error("写入临时文件", &tmp, e));
        }
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(wrap_io_error("替换目标文件", path, e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_reject_traversal_and_create_standard_layout() {
        let dir = std::env::temp_dir().join(format!("terralink-paths-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AppPaths::from_root(dir.clone()).unwrap();
        assert!(paths.config.is_dir());
        assert!(paths.identity.is_dir());
        assert!(paths.runtime.is_dir());
        assert!(paths.logs.is_dir());
        assert!(paths.safe_child(&paths.cache, "../evil.jar").is_err());
        assert!(paths.safe_child(&paths.cache, "good.jar").is_ok());

        // Preserve existing files on re-init and leave no probe artifacts behind
        let marker = paths.config.join("marker.txt");
        fs::write(&marker, b"ok").unwrap();
        let _again = AppPaths::from_root(dir.clone()).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), b"ok");
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("write-probe"))
            .collect();
        assert!(leftover.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_detect_same_name_file_conflict_with_exact_path() {
        let base = std::env::temp_dir().join(format!(
            "terralink-paths-conflict-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Fail closed if the root directory path is occupied by a regular file
        let file_as_root = base.join("TerraLink");
        fs::write(&file_as_root, b"blocker").unwrap();
        let err = AppPaths::from_root(file_as_root.clone()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        let msg = err.to_string();
        assert!(msg.contains("同名文件冲突"), "unexpected error: {msg}");
        assert!(msg.contains("TerraLink"), "path missing in error: {msg}");

        // Fail closed if the `config` subdirectory path is occupied by a regular file
        let root2 = base.join("TerraLink2");
        fs::create_dir_all(&root2).unwrap();
        fs::write(root2.join("config"), b"blocker").unwrap();
        let err2 = AppPaths::from_root(root2.clone()).unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::AlreadyExists);
        assert!(err2.to_string().contains("config"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn brand_upgrade_reuses_existing_data_and_identity() {
        let base = std::env::temp_dir().join(format!("lanori-paths-{}", crate::session::random_id_hex(8)));
        assert_eq!(data_root(&base).unwrap(), base.join("Lanori"));
        let paths = AppPaths::from_root(base.join("TerraLink")).unwrap();
        let mut config = crate::storage::initialize(&paths).unwrap();
        config.nickname = "旧配置".into();
        config.save(&paths).unwrap();
        fs::rename(paths.config.join("lanori.db"), paths.config.join("terralink.db")).unwrap();
        fs::write(paths.identity.join("fixture"), b"fixture").unwrap();
        let reopened = AppPaths::from_root(data_root(&base).unwrap()).unwrap();
        assert_eq!(crate::storage::initialize(&reopened).unwrap().nickname, "旧配置");
        assert_eq!(fs::read(reopened.identity.join("fixture")).unwrap(), b"fixture");
        assert!(!paths.config.join("lanori.db").exists());
        fs::create_dir(base.join("Lanori")).unwrap();
        assert_eq!(data_root(&base).unwrap(), base.join("Lanori"));
        assert!(paths.config.join("terralink.db").is_file());
        fs::remove_dir_all(base).unwrap();
    }
}
