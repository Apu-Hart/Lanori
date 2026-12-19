use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicU64,
    time::{Duration, Instant},
};

use super::{Channel, Offered, io_error, verify_file};
use crate::paths::is_reparse_or_symlink;

const HELPER: &str = "installer.exe";
const DATA: &str = "release.json";
const PAYLOAD: &str = "next.exe";
const PREVIOUS: &str = "previous.exe";
const HEALTH: &str = "healthy";
const SHOWN: &str = "shown";
const ACTIVE: &str = "install.lock";

#[derive(Clone, Debug)]
pub struct Prepared {
    target: PathBuf,
    stage: PathBuf,
}

fn stage_for(target: &Path) -> Result<PathBuf, String> {
    let name = target.file_name().ok_or("程序路径无效")?;
    let suffix = hex::encode(&crate::easytier::sha256_bytes_pub(name.as_encoded_bytes())[..8]);
    Ok(target.with_file_name(format!(".terralink-update-{suffix}")))
}

fn regular(path: &Path) -> Result<(), String> {
    if !path.is_file() || is_reparse_or_symlink(path) {
        return Err("更新文件路径不安全或文件缺失".into());
    }
    Ok(())
}

fn checked_stage(target: &Path) -> Result<PathBuf, String> {
    let path = stage_for(target)?;
    if !path.is_dir() || path.ancestors().any(is_reparse_or_symlink) {
        return Err("更新工作目录无效".into());
    }
    Ok(path)
}

fn lock(stage: &Path) -> Result<File, String> {
    let path = stage.join(ACTIVE);
    if is_reparse_or_symlink(&path) {
        return Err("更新锁路径无效".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(io_error)?;
    file.try_lock().map_err(|e| e.to_string())?;
    Ok(file)
}

fn remove_known(stage: &Path, names: &[&str]) -> Result<(), String> {
    for name in names {
        let path = stage.join(name);
        if path.exists() {
            regular(&path)?;
            fs::remove_file(&path).map_err(io_error)?;
        }
    }
    Ok(())
}

pub async fn prepare(
    channel: &Channel,
    offer: &Offered,
    progress: &AtomicU64,
) -> Result<Prepared, String> {
    let target = std::env::current_exe().map_err(io_error)?;
    regular(&target)?;
    let stage = stage_for(&target)?;
    if target.ancestors().any(is_reparse_or_symlink) {
        return Err("程序目录包含重解析点".into());
    }
    match fs::create_dir(&stage) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            checked_stage(&target)?;
        }
        Err(e) => return Err(io_error(e)),
    }
    let _lock = lock(&stage)?;
    if stage.join(PREVIOUS).exists() {
        let previous = stage.join(PREVIOUS);
        regular(&previous)?;
        if file_hash(&target)? == file_hash(&previous)? {
            remove_known(&stage, &[PREVIOUS])?;
        } else {
            return Err("尚有未清理的更新回滚文件".into());
        }
    }
    remove_known(&stage, &[PAYLOAD, DATA, HELPER, HEALTH, SHOWN, "failure"])?;
    let path = stage.join(PAYLOAD);
    let downloaded = channel.download(&offer.update, &path, progress).await;
    if let Err(error) = downloaded.and_then(|()| verify_windows_exe(&path)) {
        let _ = remove_known(&stage, &[PAYLOAD]);
        return Err(error);
    }
    crate::paths::write_file_atomic(&stage.join(DATA), &offer.signed).map_err(io_error)?;
    fs::copy(&target, stage.join(HELPER)).map_err(io_error)?;
    Ok(Prepared { target, stage })
}

impl Prepared {
    pub fn launch(&self) -> Result<(), String> {
        let helper = self.stage.join(HELPER);
        regular(&helper)?;
        Command::new(helper)
            .arg("--terralink-apply-release")
            .arg(std::process::id().to_string())
            .arg(self.target.file_name().ok_or("更新目标无效")?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .map_err(io_error)?;
        Ok(())
    }
}

pub fn handle_helper(args: &[OsString]) -> Option<i32> {
    if args.first().map(OsString::as_os_str) != Some(OsStr::new("--terralink-apply-release")) {
        return None;
    }
    let Ok(exe) = std::env::current_exe() else {
        return Some(2);
    };
    let Some(stage) = exe.parent() else {
        return Some(2);
    };
    let Ok(target) = checked_helper_stage(&exe, stage, args) else {
        return Some(2);
    };
    Some(if apply(&exe, stage, &target, args).is_ok() {
        0
    } else {
        2
    })
}

fn checked_helper_stage(exe: &Path, stage: &Path, args: &[OsString]) -> Result<PathBuf, String> {
    let name = Path::new(args.get(2).ok_or("更新目标缺失")?);
    if args.len() != 3
        || name.file_name() != Some(name.as_os_str())
        || name.extension() != Some(OsStr::new("exe"))
        || exe.file_name() != Some(OsStr::new(HELPER))
    {
        return Err("更新目标无效".into());
    }
    let target = stage.parent().ok_or("更新路径无效")?.join(name);
    if checked_stage(&target)? != stage {
        return Err("更新目录与程序路径不匹配".into());
    }
    Ok(target)
}

fn signed_file(stage: &Path) -> Result<Vec<u8>, String> {
    let data = stage.join(DATA);
    regular(&data)?;
    if fs::metadata(&data).map_err(io_error)?.len() > super::MAX_FEED as u64 {
        return Err("更新交接清单过大".into());
    }
    fs::read(data).map_err(io_error)
}

fn file_hash(path: &Path) -> Result<String, String> {
    crate::runtime_assets::sha256_file_hex(path).map_err(io_error)
}

fn apply(helper: &Path, stage: &Path, target: &Path, args: &[OsString]) -> Result<(), String> {
    let _lock = lock(stage)?;
    let pid = args
        .get(1)
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse().ok())
        .ok_or("更新进程 ID 无效")?;
    wait_for_exit(pid)?;
    regular(target)?;
    let old_hash = file_hash(helper)?;
    if file_hash(target)? != old_hash {
        return Err("待替换程序已变化".into());
    }
    let result = install(stage, target);
    if let Err(error) = &result {
        let message = match super::diagnostic_code(error).as_str() {
            "rollback" => "新版未通过启动检查，已恢复旧版",
            "sha256_mismatch" => "更新文件 SHA-256 校验失败",
            "ed25519_signature" => "更新清单签名未通过",
            _ => "更新安装失败",
        };
        let _ = crate::paths::write_file_atomic(&stage.join("failure"), message.as_bytes());
        if file_hash(target).is_ok_and(|hash| hash == old_hash) {
            Command::new(target).spawn().map_err(io_error)?;
        }
    }
    result
}

fn install(stage: &Path, target: &Path) -> Result<(), String> {
    let channel = Channel::configured()?.ok_or("未配置发布源")?;
    let offer = channel
        .offer(signed_file(stage)?)?
        .ok_or("更新版本必须高于当前版本")?;
    let payload = stage.join(PAYLOAD);
    regular(&payload)?;
    verify_file(&payload, &offer.update)?;
    verify_windows_exe(&payload)?;
    let previous = stage.join(PREVIOUS);
    if previous.exists() {
        return Err("已存在回滚副本".into());
    }
    let copied = (|| {
        let mut backup = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&previous)?;
        io::copy(&mut File::open(target)?, &mut backup)?;
        backup.sync_all()
    })();
    if let Err(error) = copied {
        let _ = remove_known(stage, &[PREVIOUS]);
        return Err(io_error(error));
    }
    if let Err(error) = replace(&payload, target) {
        let _ = remove_known(stage, &[PREVIOUS]);
        return Err(error);
    }
    let launch = Command::new(target).spawn();
    if let Ok(mut child) = launch {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if read_health(stage, &offer.update.version)
                && child.try_wait().map_err(io_error)?.is_none()
            {
                remove_known(stage, &[PREVIOUS])?;
                return Ok(());
            }
            if child.try_wait().map_err(io_error)?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if child.try_wait().map_err(io_error)?.is_none() {
            child.kill().map_err(io_error)?;
            child.wait().map_err(io_error)?;
        }
    }
    replace(&previous, target)?;
    Err("新版未通过启动检查，已恢复旧版".into())
}

fn verify_windows_exe(path: &Path) -> Result<(), String> {
    let error = || "下载文件不是 Windows x64 可执行程序".to_owned();
    let mut file = File::open(path).map_err(io_error)?;
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).map_err(|_| error())?;
    if &dos[..2] != b"MZ" {
        return Err(error());
    }
    let pe_offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
    if pe_offset < 64 {
        return Err(error());
    }
    file.seek(SeekFrom::Start(u64::from(pe_offset)))
        .map_err(io_error)?;
    let mut pe = [0u8; 26];
    file.read_exact(&mut pe).map_err(|_| error())?;
    let characteristics = u16::from_le_bytes([pe[22], pe[23]]);
    if &pe[..6] != b"PE\0\0\x64\x86"
        || pe[24..26] != [0x0b, 0x02]
        || characteristics & 0x2002 != 0x0002
    {
        return Err(error());
    }
    Ok(())
}

pub fn has_install_error() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| checked_stage(&exe).ok())
        .is_some_and(|stage| regular(&stage.join("failure")).is_ok())
}

fn read_health(stage: &Path, version: &str) -> bool {
    let file = stage.join(HEALTH);
    regular(&file).is_ok()
        && fs::metadata(&file).is_ok_and(|meta| meta.len() == version.len() as u64)
        && fs::read_to_string(file).is_ok_and(|value| value == version)
}

fn replace(from: &Path, to: &Path) -> Result<(), String> {
    use winapi::um::winbase::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let wide = |name: &Path| {
        name.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let (source, target) = (wide(from), wide(to));
    // SAFETY: both UTF-16 paths are NUL-terminated and remain valid for the duration of the syscall
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(io_error(io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

fn wait_for_exit(pid: u32) -> Result<(), String> {
    use winapi::um::{
        handleapi::CloseHandle, processthreadsapi::OpenProcess, synchapi::WaitForSingleObject,
        winnt::SYNCHRONIZE,
    };
    // SAFETY: wait handle comes from `OpenProcess` and is closed immediately after use
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(87) {
                Ok(())
            } else {
                Err(io_error(error))
            };
        }
        let result = WaitForSingleObject(handle, 30_000);
        CloseHandle(handle);
        if result == 0 {
            Ok(())
        } else {
            Err("原程序仍在运行，已取消安装".into())
        }
    }
}

pub fn confirm_running_version() -> Result<Option<String>, String> {
    let target = std::env::current_exe().map_err(io_error)?;
    let Ok(stage) = checked_stage(&target) else {
        return Ok(None);
    };
    if !stage.join(PREVIOUS).exists() || !stage.join(DATA).exists() {
        return Ok(None);
    }
    let Some(channel) = Channel::configured()? else {
        return Ok(None);
    };
    let signed = signed_file(&stage)?;
    let Ok(update) = channel.installed_offer(&signed) else {
        return Ok(None);
    };
    verify_file(&target, &update)?;
    crate::paths::write_file_atomic(&stage.join(HEALTH), update.version.as_bytes())
        .map_err(io_error)?;
    if let Ok(_lock) = lock(&stage) {
        // Finalize recovery only after the new build passes verification
        remove_known(&stage, &[PREVIOUS])?;
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(stage.join(SHOWN))
    {
        Ok(file) => {
            file.sync_all().map_err(io_error)?;
            Ok(Some(update.version))
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

pub fn take_install_error() -> Option<String> {
    let target = std::env::current_exe().ok()?;
    let stage = checked_stage(&target).ok()?;
    let file = stage.join("failure");
    regular(&file).ok()?;
    if fs::metadata(&file).ok()?.len() > 8192 {
        return None;
    }
    let text = fs::read_to_string(&file).ok()?;
    fs::remove_file(file).ok()?;
    Some(text)
}
