use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Arguments,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        OnceLock, atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant, SystemTime},
};
use winapi::um::winbase::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};
use winapi::um::winnt::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE};

const FILE_LIMIT: u64 = 5 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 50 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_LINE: usize = 512;
const EXPORT_LIMIT: u64 = 8 * 1024 * 1024;
const SAMPLE_WINDOW: Duration = Duration::from_secs(2);

static SENDER: OnceLock<SyncSender<Work>> = OnceLock::new();
static DROPPED: AtomicUsize = AtomicUsize::new(0);
static DEBUG: OnceLock<bool> = OnceLock::new();

enum Work {
    Line(&'static str, &'static str, String),
    Flush(SyncSender<()>),
}

pub fn start(path: &Path) {
    let Some(parent) = path.parent() else { return };
    let Ok(locked) = lock_directory(parent) else { return };
    let Ok(file) = open_new(path) else { return };
    let (send, receive) = mpsc::sync_channel(256);
    if SENDER.set(send).is_err() {
        return;
    }
    let path = path.to_owned();
    let directory = parent.to_owned();
    let _ = std::thread::Builder::new().name("lanori-log".into()).spawn(move || {
        let _directory = locked;
        let mut writer = LogWriter {
            original: path, directory, file: BufWriter::new(file), bytes: 0, part: 0,
            limit: FILE_LIMIT,
        };
        cleanup(&writer.directory, &writer.original);
        run(&mut writer, receive);
    });
    std::panic::set_hook(Box::new(|_| {
        enqueue(Work::Line("ERROR", "crash", "Lanori terminated unexpectedly".into()));
        flush();
    }));
}

pub fn flush() {
    let Some(sender) = SENDER.get() else { return };
    let (reply, done) = mpsc::sync_channel(1);
    if sender.try_send(Work::Flush(reply)).is_ok() {
        let _ = done.recv_timeout(Duration::from_secs(2));
    }
}

fn enqueue(line: Work) {
    if let Some(sender) = SENDER.get()
        && sender.try_send(line).is_err()
    {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn write(level: &'static str, category: &str, template: &'static str, argument: Arguments<'_>) {
    if SENDER.get().is_none() ||
        level == "DEBUG" && !*DEBUG.get_or_init(|| cfg!(debug_assertions) ||
            std::env::var_os("TERRALINK_LOG_DEBUG").as_deref() == Some("1".as_ref()))
    {
        return;
    }
    enqueue(Work::Line(level, category_name(category), message(template, argument)));
}

fn category_name(raw: &str) -> &'static str {
    match raw {
        "Core" | "core" | "EasyTier" | "Easytier" | "EasyTier CLI" => "core",
        "State" | "Room" | "RoomExperiment" | "room" => "room",
        "Net" | "net" => "net",
        "Link" | "link" => "link",
        "Relay" | "relay" => "relay",
        "LAN" | "lan" => "lan",
        "E2E" | "e2e" => "e2e",
        "PortMap" | "portmap" => "portmap",
        "Release" | "release" => "release",
        "Config" | "config" => "config",
        "Temp" | "temp" => "temp",
        "crash" => "crash",
        "ime" => "ime",
        _ => "app",
    }
}

fn message(template: &str, argument: Arguments<'_>) -> String {
    // Only these call sites format validated numbers, fixed enums or software version metadata.
    let safe = matches!(template,
        "Starting Lanori v{}, compiled at {}, EasyTier {}, Target {}-{}-{}-{}"
        | "Room created, capacity={}, elapsed_ms={}"
        | "Join completed, elapsed_ms={}"
        | "Join failed after {} ms: {:?}"
        | "Members: {}/{}"
        | "Capacity changed: {} -> {}"
        | "Admission refused: room full ({}/{})"
        | "Member removed, members: {}/{}"
        | "Member left, members: {}/{}"
        | "Roster changed: {} member(s)"
        | "Route sample: direct={}, relay={}, rtt_ms={}, jitter_ms={}, probe_loss_pct={}"
        | "Core started (adaptive routing: {}, KCP protection: {}, room relay off)"
        | "Local NAT classification observed after {} ms: {local_nat:?}"
        | "Room control RTT: {} ms"
        | "Host game detected on port {port}"
        | "Host game ready on port {port}"
        | "Player relay policy: enabled={}, rate_kib_s={}"
        | "Announcement check failed: {}"
        | "Update check failed: {}"
        | "Update download or staging failed: {}"
        | "Update installation status: {}"
        | "Primary announcement request failed: {}"
        | "GitHub release request failed: {}"
        | "Mirror update request failed: {}"
        | "Mirror download failed: {}"
        | "Announcement response received in {} ms"
        | "Announcement signature verified in {} ms"
        | "Announcement reached UI in {} ms"
        | "Announcement first frame in {} ms");
    if safe {
        return clean_line(&argument.to_string());
    }
    let mut result = String::new();
    let mut rest = template;
    while let Some((literal, field)) = rest.split_once('{') {
        result.push_str(literal);
        result.push_str("[redacted]");
        rest = field.split_once('}').map_or("", |(_, after)| after);
    }
    result.push_str(rest);
    clean_line(&result)
}

fn clean_line(input: &str) -> String {
    let boundary = input.floor_char_boundary(MAX_LINE);
    input[..boundary].chars().map(|ch| {
        if ch.is_control() || matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}') { ' ' } else { ch }
    }).collect()
}

fn run(writer: &mut LogWriter, receive: Receiver<Work>) {
    let mut recent = BTreeMap::<_, usize>::new();
    let mut window = Instant::now();
    loop {
        let work = receive.recv_timeout(SAMPLE_WINDOW.saturating_sub(window.elapsed()));
        if window.elapsed() >= SAMPLE_WINDOW || recent.len() >= 128 ||
            matches!(&work, Ok(Work::Flush(_)) | Err(_))
        {
            for ((level, category, text), duplicates) in std::mem::take(&mut recent) {
                if duplicates > 0 {
                    let _ = writer.line(level, category, &format!("{text} (repeated {duplicates} times)"));
                }
            }
            let dropped = DROPPED.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                let _ = writer.line("WARN", "app", &format!("Log queue full, skipped {dropped} events"));
            }
            let _ = writer.file.flush();
            window = Instant::now();
        }
        match work {
            Ok(Work::Line(level, category, message)) => {
                match recent.entry((level, category, message)) {
                    std::collections::btree_map::Entry::Occupied(mut entry) => *entry.get_mut() += 1,
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let _ = writer.line(level, category, &entry.key().2);
                        entry.insert(0);
                    }
                }
            }
            Ok(Work::Flush(reply)) => { let _ = reply.send(()); }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

struct LogWriter {
    original: PathBuf,
    directory: PathBuf,
    file: BufWriter<File>,
    bytes: u64,
    part: u32,
    limit: u64,
}

impl LogWriter {
    fn line(&mut self, level: &str, category: &str, text: &str) -> io::Result<()> {
        let now = chrono::Local::now();
        let line = format!("{} {level:<5} [{category}] {}\n", now.format("%H:%M:%S%.3f"), clean_line(text));
        if self.bytes + line.len() as u64 > self.limit {
            self.file.flush()?;
            self.part += 1;
            let stem = self.original.file_stem().and_then(|name| name.to_str()).ok_or_else(invalid_path)?;
            let next = self.directory.join(format!("{stem}-{}.log", self.part));
            self.file = BufWriter::new(open_new(&next)?);
            self.bytes = 0;
            cleanup(&self.directory, &next);
        }
        self.file.write_all(line.as_bytes())?;
        self.bytes += line.len() as u64;
        Ok(())
    }
}

fn invalid_path() -> io::Error { io::Error::new(io::ErrorKind::InvalidInput, "unsafe log path") }

fn regular_directory(path: &Path) -> bool {
    path.is_absolute() && path.components().all(|part| !matches!(part, std::path::Component::ParentDir))
        && path.ancestors().all(|dir| {
            fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()
                && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
        })
}

fn lock_directory(path: &Path) -> io::Result<Vec<File>> {
    if !regular_directory(path) {
        return Err(invalid_path());
    }
    let ancestors = path.ancestors().collect::<Vec<_>>();
    ancestors.into_iter().rev().map(|dir| {
        let file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(dir)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid_path());
        }
        Ok(file)
    }).collect()
}

fn open_new(path: &Path) -> io::Result<File> {
    if !path.parent().is_some_and(regular_directory) {
        return Err(invalid_path());
    }
    OpenOptions::new().write(true).create_new(true).share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)
}

fn session_name(name: &str) -> Option<&str> {
    let prefix = ["lanori-", "terralink-"].into_iter().find(|prefix| name.starts_with(prefix))?;
    let rest = name.strip_prefix(prefix)?.strip_suffix(".log")?;
    let mut parts = rest.split('-');
    let (date, time, pid) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |text: &str, min, max| (min..=max).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
    if !digits(date, 8, 8) || !digits(time, 6, 6) || !digits(pid, 1, 10)
        || parts.next().is_some_and(|part| !digits(part, 1, 9)) || parts.next().is_some()
    {
        return None;
    }
    name.get(..prefix.len() + date.len() + time.len() + pid.len() + 2)
}

fn entries(dir: &Path) -> Vec<(PathBuf, SystemTime, u64)> {
    if !regular_directory(dir) {
        return Vec::new();
    }
    let Ok(files) = fs::read_dir(dir) else { return Vec::new() };
    files.flatten().filter_map(|entry| {
        session_name(entry.file_name().to_str()?)?;
        let meta = fs::symlink_metadata(entry.path()).ok()?;
        (meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
            .then_some((entry.path(), meta.modified().ok()?, meta.len()))
    }).collect()
}

fn cleanup(dir: &Path, active: &Path) {
    cleanup_at(dir, active, SystemTime::now(), TOTAL_LIMIT);
}

fn cleanup_at(dir: &Path, active: &Path, now: SystemTime, limit: u64) {
    let Ok(_directory) = lock_directory(dir) else { return };
    let mut files = entries(dir);
    files.sort_by_key(|(_, modified, _)| *modified);
    let mut total: u64 = files.iter().map(|(_, _, bytes)| *bytes).sum();
    for (path, modified, bytes) in files {
        if path == active || total <= limit && now.duration_since(modified).unwrap_or_default() < MAX_AGE {
            continue;
        }
        // Windows denies deletion while another run holds a log open for writing.
        if regular_directory(dir) && fs::remove_file(path).is_ok() {
            total = total.saturating_sub(bytes);
        }
    }
}

fn safe_export_message(message: &str) -> String {
    let fixed = [
        "Lanori exited cleanly", "Lanori terminated unexpectedly", "Room name changed",
        "Room settings update refused", "Host closed the room", "Room control recovered",
        "Room control interrupted", "Player relay authorization accepted",
        "Player relay authorization declined", "Player relay safely disabled",
        "Player relay policy verified", "Update mirror succeeded", "Announcement mirror succeeded",
    ];
    if fixed.contains(&message) {
        return message.to_owned();
    }
    let number = |value: &str, maximum: u32| !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u32>().is_ok_and(|n| n <= maximum);
    let pair = |value: &str, separator: &str| value.split_once(separator)
        .is_some_and(|(first, second)| number(first, 20) && number(second, 20));
    for prefix in ["Members: ", "Member removed, members: ", "Member left, members: "] {
        if message.strip_prefix(prefix).is_some_and(|value| pair(value, "/")) {
            return message.to_owned();
        }
    }
    if message.strip_prefix("Capacity changed: ").is_some_and(|value| pair(value, " -> "))
        || message.strip_prefix("Admission refused: room full (").and_then(|value| value.strip_suffix(')'))
            .is_some_and(|value| pair(value, "/"))
        || message.strip_prefix("Room control RTT: ").and_then(|value| value.strip_suffix(" ms"))
            .is_some_and(|value| number(value, 60_000))
        || message.strip_prefix("Host game detected on port ").is_some_and(|value| number(value, 65_535))
        || message.strip_prefix("Join completed, elapsed_ms=").is_some_and(|value| number(value, 180_000))
        || message.strip_prefix("Room created, capacity=").and_then(|value| value.split_once(", elapsed_ms="))
            .is_some_and(|(capacity, time)| number(capacity, 20) && number(time, 600_000))
        || message.strip_prefix("Player relay policy: enabled=").and_then(|value| value.split_once(", rate_kib_s="))
            .is_some_and(|(allowed, rate)| matches!(allowed, "true" | "false") && number(rate, 1024 * 32))
    {
        return message.to_owned();
    }
    if let Some((event, reason)) = message.split_once(": ")
        && matches!(event, "Announcement check failed" | "Update check failed" | "Update download or staging failed"
            | "Primary announcement request failed" | "GitHub release request failed"
            | "Mirror update request failed" | "Mirror download failed" | "Update installation status")
        && (RELEASE_CODES.contains(&reason) || reason.strip_prefix("http_status=")
            .is_some_and(|status| status.len() == 3 && status.bytes().all(|b| b.is_ascii_digit())))
    {
        return message.to_owned();
    }
    if message.starts_with("Starting Lanori v") || message.starts_with("Starting TerraLink v") {
        return format!("Starting Lanori v{}", env!("CARGO_PKG_VERSION"));
    }
    "[redacted]".into()
}

const RELEASE_CODES: &[&str] = &[
    "dns", "tcp_connect", "tls_handshake", "tls_certificate", "timeout", "connection",
    "response_format", "ed25519_signature", "sha256_mismatch", "download", "install",
    "rollback", "configuration",
];

fn exported_line(input: &str) -> Option<String> {
    let (clock, rest) = input.split_once(' ')?;
    if clock.len() != 12 || !clock.bytes().enumerate().all(|(i, b)| {
        match i { 2 | 5 => b == b':', 8 => b == b'.', _ => b.is_ascii_digit() }
    }) {
        return None;
    }
    let (level, rest) = rest.trim_start().split_once(' ')?;
    if !matches!(level, "DEBUG" | "INFO" | "WARN" | "ERROR") {
        return None;
    }
    let (category, message) = rest.trim_start().strip_prefix('[')?.split_once("] ")?;
    Some(format!("{clock} {level:<5} [{}] {}\n", category_name(category), safe_export_message(message.trim_end_matches(['\r','\n']))))
}

fn copy_redacted(input: impl Read, output: &mut impl Write, remaining: &mut u64) -> io::Result<()> {
    let mut input = BufReader::new(input.take(FILE_LIMIT));
    let mut line = Vec::with_capacity(MAX_LINE);
    while *remaining > 0 {
        line.clear();
        if (&mut input).take((MAX_LINE + 1) as u64).read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            input.skip_until(b'\n')?;
            continue;
        }
        if let Ok(line) = std::str::from_utf8(&line)
            && let Some(line) = exported_line(line)
        {
            if line.len() as u64 > *remaining {
                break;
            }
            output.write_all(line.as_bytes())?;
            *remaining -= line.len() as u64;
        }
    }
    Ok(())
}

pub fn export(dir: &Path, target: &Path) -> io::Result<()> {
    if target.extension().and_then(|ext| ext.to_str()).is_none_or(|ext| !ext.eq_ignore_ascii_case("zip"))
        || target.file_name().and_then(|name| name.to_str()).is_none_or(|name| name.contains(':'))
        || !target.parent().is_some_and(regular_directory) || !regular_directory(dir)
    {
        return Err(invalid_path());
    }
    let _logs = lock_directory(dir)?;
    let _destination = lock_directory(target.parent().ok_or_else(invalid_path)?)?;
    flush();
    let mut files = entries(dir);
    files.sort_by_key(|(_, modified, _)| std::cmp::Reverse(*modified));
    let mut sessions = BTreeSet::new();
    let files: Vec<_> = files.into_iter().filter(|(path, _, _)| {
        let session = path.file_name().and_then(|name| name.to_str()).and_then(session_name).unwrap_or("");
        sessions.contains(session) || sessions.len() < 2 && sessions.insert(session.to_owned())
    }).take(4).collect();
    let temporary = target.with_file_name(format!(".lanori-{}.tmp", crate::session::random_id_hex(12)));
    let file = open_new(&temporary)?;
    let result = (|| -> io::Result<()> {
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zip.start_file("diagnostics.txt", options)?;
        writeln!(zip, "Lanori {} / {}-{}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH)?;
        let mut remaining = EXPORT_LIMIT;
        for (index, (path, _, _)) in files.iter().enumerate() {
            if !regular_directory(dir) {
                return Err(invalid_path());
            }
            let input = OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
            let meta = input.metadata()?;
            if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                continue;
            }
            zip.start_file(format!("run-{}.log", index + 1), options)?;
            copy_redacted(input, &mut zip, &mut remaining)?;
        }
        zip.finish()?.sync_all()?;
        move_new(&temporary, target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn move_new(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    if unsafe { winapi::um::winbase::MoveFileExW(wide(source).as_ptr(), wide(target).as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("lanori-log-test-{}", crate::session::random_id_hex(8)));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    const FIXTURE_USER_PATH: &str = concat!(r"Z:\", r"Users\FixtureUser\app");
    const FIXTURE_KEY_HEADER: &str = concat!("-----BEGIN ", "PRIVATE KEY-----");

    #[test]
    fn untrusted_values_are_never_formatted_as_log_content() {
        let sensitive = format!(concat!(
            "192.168.7.20 240e::abcd player=小林 invite=INVITE-EXAMPLE machine_id=machine-example\r\n",
            "room=兰花房间 Authorization: Bearer TEST-secret cookie=test-cookie {} aa:bb:cc:dd:ee:ff\n",
            "https://example.invalid/path?token=PRIVATE-URL-token\n",
            r#"{{"nested":{{"secret":"PRIVATE-JSON"}}}} {}"#,
        ), FIXTURE_USER_PATH, FIXTURE_KEY_HEADER);
        let extra = "too long".repeat(8_000);
        let output = message("Remote operation failed: {remote}", format_args!("{sensitive}{extra}"));
        assert_eq!(output, "Remote operation failed: [redacted]");
        let scratch = Scratch::new();
        let path = scratch.0.join("lanori-20261218-220000-123.log");
        let mut writer = LogWriter { original: path.clone(), directory: scratch.0.clone(),
            file: BufWriter::new(open_new(&path).unwrap()), bytes: 0, part: 0, limit: FILE_LIMIT };
        writer.line("WARN", "net", &output).unwrap();
        writer.file.flush().unwrap();
        let log = fs::read_to_string(path).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.ends_with("WARN  [net] Remote operation failed: [redacted]\n"));
        assert_eq!(clean_line("A\r\n\x1bB\u{202e}"), "A   B ");
        assert!(clean_line(&"联机".repeat(512)).len() <= MAX_LINE);
        assert_eq!(message("Members: {}/{}", format_args!("Members: {}/{}", 3, 12)), "Members: 3/12");
    }

    #[test]
    fn rotation_and_cleanup_preserve_the_live_file_and_unrelated_data() {
        let dir = Scratch::new();
        let path = dir.0.join("lanori-20261218-220000-123.log");
        let file = open_new(&path).unwrap();
        let unrelated = dir.0.join("private.db");
        fs::write(&unrelated, "do not touch").unwrap();
        let old = dir.0.join("terralink-20261217-220000-100.log");
        fs::write(&old, [0u8; 64]).unwrap();
        cleanup_at(&dir.0, &path, SystemTime::now() + MAX_AGE + Duration::from_secs(1), 1);
        assert!(!old.exists() && path.exists() && unrelated.exists());
        let mut writer = LogWriter { original: path, directory: dir.0.clone(), file: BufWriter::new(file),
            bytes: 0, part: 0, limit: 128 };
        for _ in 0..8 {
            writer.line("INFO", "room", "Members: 3/12").unwrap();
        }
        writer.file.flush().unwrap();
        let logs = entries(&dir.0);
        assert!(logs.len() > 1);
        assert!(logs.iter().all(|(_, _, len)| *len <= 128));
        assert_eq!(logs.iter().map(|(path, _, _)| session_name(path.file_name().unwrap().to_str().unwrap()).unwrap())
            .collect::<BTreeSet<_>>().len(), 1);
        assert!(open_new(&dir.0.join("missing").join("log")).is_err());
    }

    #[test]
    fn zip_export_whitelists_diagnostics_and_refuses_overwrite() {
        let scratch = Scratch::new();
        let log_dir = scratch.0.join("logs");
        fs::create_dir(&log_dir).unwrap();
        let legacy = log_dir.join("terralink-20261217-220000-100.log");
        fs::write(&legacy, concat!(
            "01:13:14.123 INFO  [room] Members: 3/12\n",
            "01:13:15.123 WARN  [release] Update check failed: dns\n",
            "01:13:16.123 ERROR [room] player=Library-Sam room=蓝色小屋 invite=F4K3ROOM\n",
            "01:13:17.123 INFO  [room] Members: 192.168.32.5 240e::a\n",
            "01:13:18.123 ERROR [net] ", r"Z:\", r"Users\PRIVATE\Cookie", " https://example.invalid/?q=private-query\n",
            "01:13:19.123 ERROR [e2e] {\"nested\":{\"token\":\"private-token\",\"mac\":\"aa:bb:cc:dd:ee:ff\"}}\n",
            "01:13:20.123 ERROR [crash] -----BEGIN ", "PRIVATE KEY-----\n",
            "Unexpected impersonation\n",
        )).unwrap();
        fs::write(log_dir.join("terralink.db"), "private database").unwrap();
        fs::write(log_dir.join("keys.pem"), "private key").unwrap();
        let target = scratch.0.join("export.zip");
        export(&log_dir, &target).unwrap();
        assert!(export(&log_dir, &target).is_err());
        assert!(export(&log_dir, &scratch.0.join("bad.txt")).is_err());
        let mut zip = zip::ZipArchive::new(File::open(target).unwrap()).unwrap();
        assert_eq!(zip.file_names().collect::<BTreeSet<_>>(), BTreeSet::from(["diagnostics.txt", "run-1.log"]));
        let mut text = String::new();
        zip.by_name("run-1.log").unwrap().read_to_string(&mut text).unwrap();
        assert!(text.contains("Members: 3/12") && text.contains("Update check failed: dns"));
        for word in ["private-token", "Library-Sam", "蓝色小屋", "F4K3ROOM", "192.168.32.5",
            "240e::a", "PRIVATE", "private-query", "aa:bb:cc:dd:ee:ff", "Unexpected impersonation"] {
            assert!(!text.contains(word), "{word}");
        }
        assert_eq!(text.lines().count(), 7);
        assert!(fs::read_dir(&scratch.0).unwrap().flatten().all(|entry| !entry.path().extension().is_some_and(|ext| ext == "tmp")));
    }

    #[test]
    #[ignore = "requires an isolated junction created by the Windows test runner"]
    fn log_export_refuses_a_directory_junction() {
        let junction = PathBuf::from(std::env::var_os("TERRALINK_TEST_LOG_JUNCTION").unwrap());
        let scratch = Scratch::new();
        assert!(lock_directory(&junction).is_err());
        assert!(export(&junction, &scratch.0.join("export.zip")).is_err());
        assert!(export(&scratch.0, &junction.join("export.zip")).is_err());
    }

    #[test]
    fn bounded_writer_coalesces_a_burst_and_exports_a_real_sample() {
        let dir = Scratch::new();
        let path = dir.0.join("lanori-20261218-220000-123.log");
        let file = open_new(&path).unwrap();
        let (tx, rx) = mpsc::sync_channel(256);
        let mut writer = LogWriter { original: path.clone(), directory: dir.0.clone(), file: BufWriter::new(file),
            bytes: 0, part: 0, limit: FILE_LIMIT };
        let worker = std::thread::spawn(move || run(&mut writer, rx));
        let before = crate::win_native::current_rss_mb();
        let started = Instant::now();
        let mut accepted = 0;
        for _ in 0..50_000 {
            accepted += usize::from(tx.try_send(Work::Line("INFO", "room", "Members: 3/12".into())).is_ok());
        }
        tx.send(Work::Line("WARN", "release", "Update check failed: timeout".into())).unwrap();
        drop(tx);
        worker.join().unwrap();
        let written_ms = started.elapsed().as_millis();
        let exported = dir.0.join("sample.zip");
        let export_start = Instant::now();
        export(&dir.0, &exported).unwrap();
        let after = crate::win_native::current_rss_mb();
        let sample = fs::read_to_string(&path).unwrap();
        assert!(accepted > 1 && sample.contains("repeated") && sample.contains("Update check failed: timeout"));
        assert!(sample.len() < 8_192);
        println!("attempted=50000 accepted={accepted} write_ms={written_ms} log_bytes={} rss_before_mib={before:.2} rss_after_mib={after:.2} export_ms={}",
            sample.len(), export_start.elapsed().as_millis());
        println!("LOG_SAMPLE_START\n{sample}LOG_SAMPLE_END");
    }
}
