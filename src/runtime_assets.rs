use crate::paths::{AppPaths, ensure_safe_dir, is_reparse_or_symlink, write_file_atomic};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};

include!(env!("TERRALINK_MANIFEST_RS"));

static EMBEDDED_BUNDLE_7Z: &[u8] = include_bytes!(env!("TERRALINK_BUNDLE_7Z"));

#[derive(Clone, Debug)]
pub struct VerifiedRuntimePaths {
    pub runtime_dir: PathBuf,
    pub easytier_core: PathBuf,
    pub easytier_cli: PathBuf,
    pub licenses_dir: PathBuf,
}

pub fn sha256_file_hex(path: &Path) -> io::Result<String> {
    if is_reparse_or_symlink(path) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "拒绝校验符号链接文件",
        ));
    }
    let bytes = fs::read(path)?;
    Ok(hex::encode(crate::easytier::sha256_bytes_pub(&bytes)))
}

fn target_path_for(paths: &AppPaths, spec: &EmbeddedAssetSpec) -> io::Result<PathBuf> {
    match spec.category {
        "runtime" => paths.safe_child(&paths.runtime, spec.name),
        "licenses" => {
            let lic_dir = paths.runtime.join("licenses");
            ensure_safe_dir(&lic_dir)?;
            paths.safe_child(&lic_dir, spec.name)
        }
        other => Err(io::Error::other(format!("未知内嵌资源分类: {other}"))),
    }
}

fn is_asset_valid(path: &Path, expected_sha256: &str) -> bool {
    if !path.is_file() || is_reparse_or_symlink(path) {
        return false;
    }
    sha256_file_hex(path)
        .map(|actual| actual.eq_ignore_ascii_case(expected_sha256))
        .unwrap_or(false)
}

/// Verify and extract missing or hash-mismatched bundled assets by category (`runtime`, `licenses`)
/// Reuse verified on-disk files on later launches without re-extracting
pub fn ensure_assets(paths: &AppPaths, categories: &[&str]) -> io::Result<usize> {
    let mut missing: HashMap<&str, (&EmbeddedAssetSpec, PathBuf)> = HashMap::new();
    for spec in EMBEDDED_ASSETS {
        if !categories.contains(&spec.category) {
            continue;
        }
        let target = target_path_for(paths, spec)?;
        if !is_asset_valid(&target, spec.sha256) {
            missing.insert(spec.archive_path, (spec, target));
        }
    }
    if missing.is_empty() {
        return Ok(0);
    }

    let mut extracted = 0usize;
    let mut reader = sevenz_rust2::ArchiveReader::new(
        Cursor::new(EMBEDDED_BUNDLE_7Z),
        sevenz_rust2::Password::empty(),
    )
    .map_err(|e| io::Error::other(format!("读取内嵌资源包失败: {e}")))?;

    reader
        .for_each_entries(|entry, r| {
            if entry.is_directory() {
                return Ok(true);
            }
            if let Some((spec, target)) = missing.remove(entry.name()) {
                let mut buf = Vec::with_capacity(spec.size);
                r.read_to_end(&mut buf)?;
                let actual = hex::encode(crate::easytier::sha256_bytes_pub(&buf));
                if !actual.eq_ignore_ascii_case(spec.sha256) {
                    return Err(sevenz_rust2::Error::Other(
                        format!("内嵌资源完整性校验失败: {}", spec.name).into(),
                    ));
                }
                write_file_atomic(&target, &buf).map_err(|e| {
                    sevenz_rust2::Error::Other(
                        format!("写入内嵌资源失败 ({}): {e}", target.display()).into(),
                    )
                })?;
                if !is_asset_valid(&target, spec.sha256) {
                    return Err(sevenz_rust2::Error::Other(
                        format!("解压后资源校验失败 ({}): {}", target.display(), spec.name).into(),
                    ));
                }
                extracted += 1;
            } else {
                // Drain skipped entries in solid 7z streams so CRC and stream offsets stay aligned
                let _ = io::copy(r, &mut io::sink())?;
            }
            Ok(true)
        })
        .map_err(|e| io::Error::other(format!("解压内嵌资源失败: {e}")))?;

    if !missing.is_empty() {
        let names: Vec<_> = missing.values().map(|(s, _)| s.name).collect();
        return Err(io::Error::other(format!("缺少内嵌资源: {:?}", names)));
    }
    Ok(extracted)
}

pub fn ensure_runtime(paths: &AppPaths) -> io::Result<VerifiedRuntimePaths> {
    let _ = ensure_assets(paths, &["runtime", "licenses"])?;
    let easytier_core = paths.safe_child(&paths.runtime, "easytier-core.exe")?;
    let easytier_cli = paths.safe_child(&paths.runtime, "easytier-cli.exe")?;
    for (name, path) in [
        ("easytier-core.exe", &easytier_core),
        ("easytier-cli.exe", &easytier_cli),
    ] {
        let spec = EMBEDDED_ASSETS
            .iter()
            .find(|s| s.category == "runtime" && s.name == name)
            .ok_or_else(|| io::Error::other("运行库清单异常"))?;
        if !is_asset_valid(path, spec.sha256) {
            return Err(io::Error::other(format!("运行库校验失败: {name}")));
        }
    }
    Ok(VerifiedRuntimePaths {
        runtime_dir: paths.runtime.clone(),
        easytier_core,
        easytier_cli,
        licenses_dir: paths.runtime.join("licenses"),
    })
}

pub fn read_embedded_license(paths: &AppPaths, name: &str) -> Option<String> {
    let _ = ensure_assets(paths, &["licenses"]).ok()?;
    let path = paths
        .safe_child(&paths.runtime.join("licenses"), name)
        .ok()?;
    fs::read_to_string(path).ok()
}
