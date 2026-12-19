use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(not(windows))]
use native_dialog::DialogBuilder;

fn user_root() -> Option<PathBuf> {
    #[cfg(windows)]
    let variable = "USERPROFILE";
    #[cfg(not(windows))]
    let variable = "HOME";
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

#[cfg(windows)]
fn choose_file(name: &str) -> Result<Option<PathBuf>, &'static str> {
    save_dialog("保存皮肤", name, "PNG 皮肤", "*.png", "png")
}

#[cfg(windows)]
pub(crate) fn save_dialog(title: &str, name: &str, label: &str, pattern: &str, extension: &str)
    -> Result<Option<PathBuf>, &'static str>
{
    let home = user_root();
    let hwnd = crate::win_native::find_main_hwnd();
    match wfd::save_dialog(wfd::DialogParams {
        title,
        file_name: name,
        file_types: vec![(label, pattern)],
        default_extension: extension,
        folder: home.as_deref().and_then(Path::to_str).unwrap_or(""),
        options: wfd::FOS_PATHMUSTEXIST
            | wfd::FOS_NOREADONLYRETURN
            | wfd::FOS_STRICTFILETYPES
            | wfd::FOS_NOCHANGEDIR,
        un_options: wfd::FOS_OVERWRITEPROMPT,
        owner: (!hwnd.is_null()).then_some(hwnd),
        ..Default::default()
    }) {
        Ok(result) => Ok(Some(result.selected_file_path)),
        Err(wfd::DialogError::UserCancelled) => Ok(None),
        Err(_) => Err("无法打开保存对话框"),
    }
}

#[cfg(not(windows))]
fn choose_file(name: &str) -> Result<Option<PathBuf>, &'static str> {
    let mut dialog = DialogBuilder::file()
        .set_title("保存皮肤")
        .set_filename(name)
        .add_filter("PNG 皮肤", ["png"]);
    if let Some(home) = user_root() {
        dialog = dialog.set_location(&home);
    }
    dialog
        .save_single_file()
        .show()
        .map_err(|_| "无法打开保存对话框")
}

fn confirm_replace(name: &str) -> Result<bool, &'static str> {
    let body = format!("要替换 {name} 吗？");
    #[cfg(windows)]
    {
        use winapi::um::winuser::{IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO, MessageBoxW};
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let body = wide(&body);
        let title = wide("替换皮肤文件");
        let choice = unsafe {
            MessageBoxW(
                crate::win_native::find_main_hwnd(),
                body.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        };
        return if choice == 0 {
            Err("无法确认覆盖")
        } else {
            Ok(choice == IDYES)
        };
    }
    #[cfg(not(windows))]
    DialogBuilder::message()
        .set_title("替换皮肤文件")
        .set_text(body)
        .confirm()
        .show()
        .map_err(|_| "无法确认覆盖")
}

pub fn save_png(name: &str, bytes: &[u8]) -> Result<Option<bool>, &'static str> {
    let Some(mut path) = choose_file(name)? else {
        return Ok(None);
    };
    if path.extension().is_none() {
        path.set_extension("png");
    }
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
        || !path.is_absolute()
        || path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name.contains(':'))
    {
        return Err("请选择 PNG 文件");
    }
    write_png(&path, bytes, || {
        confirm_replace(&path.file_name().unwrap().to_string_lossy())
    })
    .map(|written| written.then(|| reveal(&path).is_ok()))
}

fn write_png(
    path: &Path,
    bytes: &[u8],
    confirm_replace: impl FnOnce() -> Result<bool, &'static str>,
) -> Result<bool, &'static str> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            if file.write_all(bytes).and_then(|_| file.sync_all()).is_err() {
                drop(file);
                let _ = std::fs::remove_file(path);
                return Err("皮肤保存失败");
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            if crate::paths::is_reparse_or_symlink(path) || !path.is_file() {
                return Err("请选择普通文件");
            }
            if !confirm_replace()? {
                return Ok(false);
            }
            crate::paths::write_file_atomic(path, bytes).map_err(|_| "无法替换该皮肤文件")?;
        }
        Err(_) => return Err("无法写入所选文件夹"),
    }
    Ok(true)
}

fn reveal(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        open::that_detached(path.parent().unwrap_or(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_file_requires_confirmation() {
        let root = std::env::temp_dir().join(format!(
            "lanori-png-{}",
            crate::session::random_id_hex(8)
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("skin.png");
        assert!(write_png(&path, b"old", || panic!("new file shouldn't prompt")).unwrap());
        assert!(!write_png(&path, b"new", || Ok(false)).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert!(write_png(&path, b"new", || Ok(true)).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
