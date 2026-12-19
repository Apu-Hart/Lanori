use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::config::AppConfig;
use crate::paths::{AppPaths, ensure_safe_dir, is_reparse_or_symlink};

const VERSION: i64 = 3;
const SETTINGS_V4: &str = "app-config-v4.json";
const SETTINGS_V1: &str = "app-config.json";
const RELAY: &str = "relay-settings.json";
const LEGACY_SOURCES: [&str; 3] = [SETTINGS_V4, SETTINGS_V1, RELAY];
const MAX_LEGACY_BYTES: usize = 8 * 1024 * 1024;

const STARTUP_NOTICE: &str = "
    CREATE TABLE IF NOT EXISTS app_acknowledgements (
        notice TEXT PRIMARY KEY NOT NULL
    ) STRICT;
";

pub(crate) fn save_theme_selection(db: &Connection, pending: bool) -> rusqlite::Result<()> {
    db.execute_batch(STARTUP_NOTICE)?;
    let query = if pending {
        "INSERT OR IGNORE INTO app_acknowledgements VALUES ('initial-theme-pending')"
    } else {
        "DELETE FROM app_acknowledgements WHERE notice = 'initial-theme-pending'"
    };
    db.execute(query, [])?;
    Ok(())
}

pub(crate) fn acknowledge_startup_notice(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(STARTUP_NOTICE)?;
    db.execute("INSERT OR IGNORE INTO app_acknowledgements VALUES ('credits-v1')", [])?;
    Ok(())
}

const RELEASE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS release_preferences (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        updates INTEGER NOT NULL CHECK(updates BETWEEN 0 AND 2),
        announcements INTEGER NOT NULL CHECK(announcements BETWEEN 0 AND 2)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS read_announcements (
        notice TEXT PRIMARY KEY NOT NULL
    ) STRICT;
";

pub(crate) fn write_release_prefs(
    db: &Connection,
    updates: crate::release_channel::Policy,
    announcements: crate::release_channel::Policy,
) -> rusqlite::Result<()> {
    db.execute_batch(RELEASE_SCHEMA)?;
    db.execute("INSERT OR REPLACE INTO release_preferences VALUES (1, ?1, ?2)", params![updates as i64, announcements as i64])?;
    Ok(())
}

pub(crate) fn record_announcement(paths: &AppPaths, id: &str) -> Result<(), String> {
    let db = connection(paths)?;
    db.execute_batch(RELEASE_SCHEMA).map_err(sql_error)?;
    db.execute("INSERT OR IGNORE INTO read_announcements VALUES (?1)", [id]).map_err(sql_error)?;
    Ok(())
}

const SETTINGS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS settings (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        nickname TEXT NOT NULL,
        theme TEXT NOT NULL CHECK(theme IN ('midnight','mulberry','moss')),
        disable_motion INTEGER NOT NULL CHECK(disable_motion IN (0,1)),
        hide_ribbons INTEGER NOT NULL CHECK(hide_ribbons IN (0,1)),
        experience TEXT CHECK(experience IN ('new','returning')),
        guide TEXT NOT NULL CHECK(guide IN ('not_started','active','paused','complete')),
        guide_target TEXT CHECK(guide_target IN ('create_room','join_room','skins','settings')),
        relay_onboarded INTEGER NOT NULL CHECK(relay_onboarded IN (0,1)),
        relay_enabled INTEGER NOT NULL CHECK(relay_enabled IN (0,1)),
        room_name TEXT NOT NULL,
        room_capacity INTEGER NOT NULL CHECK(room_capacity BETWEEN 2 AND 20),
        update_repo TEXT,
        update_etag TEXT,
        checked_at INTEGER,
        latest TEXT,
        port_map INTEGER NOT NULL CHECK(port_map IN (0,1)),
        egress TEXT NOT NULL CHECK(egress IN ('auto','follow_system','specific_interface')),
        interface TEXT,
        CHECK((guide IN ('active','paused')) = (guide_target IS NOT NULL)),
        CHECK((egress = 'specific_interface') = (interface IS NOT NULL))
    ) STRICT;
    PRAGMA user_version = 1;
";

const VERSION_TWO: &str = "
    CREATE TABLE relay_preferences (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        rate_limit_mib_s REAL NOT NULL CHECK(rate_limit_mib_s BETWEEN 0.125 AND 32.0)
    ) STRICT;
    CREATE TABLE legacy_imports (
        source TEXT PRIMARY KEY NOT NULL,
        sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
        imported INTEGER NOT NULL CHECK(imported IN (0,1)),
        archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1))
    ) STRICT;
";

#[derive(Clone, Debug)]
pub(crate) enum SettingsError {
    Busy,
    Failed(String),
}

impl From<rusqlite::Error> for SettingsError {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
        if matches!(error.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked)) {
            Self::Busy
        } else {
            Self::Failed(error.to_string())
        }
    }
}

impl From<SettingsError> for String {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Busy => "配置数据库暂时被占用".into(),
            SettingsError::Failed(message) => message,
        }
    }
}

fn open(paths: &AppPaths, create: bool) -> Result<Connection, SettingsError> {
    let path = crate::paths::compatible_path(&paths.config, "lanori.db", "terralink.db")
        .map_err(|error| SettingsError::Failed(error.to_string()))?;
    for file in [&paths.config, &path, &path.with_extension("db-journal"),
        &path.with_extension("db-wal"), &path.with_extension("db-shm")]
    {
        if is_reparse_or_symlink(file) {
            return Err(SettingsError::Failed("拒绝打开配置数据库的重解析文件".into()));
        }
    }
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let db = Connection::open_with_flags(path, flags)?;
    db.busy_timeout(Duration::from_millis(1000))?;
    Ok(db)
}

fn sql_error(error: rusqlite::Error) -> String {
    error.to_string()
}

fn schema_version(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row("PRAGMA user_version", [], |row| row.get(0))
}

pub(crate) fn connection(paths: &AppPaths) -> Result<Connection, String> {
    settings_connection(paths).map_err(String::from)
}

pub(crate) fn settings_connection(paths: &AppPaths) -> Result<Connection, SettingsError> {
    let db = open(paths, false)?;
    if schema_version(&db)? != VERSION {
        return Err(SettingsError::Failed("配置数据库版本未就绪".into()));
    }
    Ok(db)
}

pub(crate) fn initialize(paths: &AppPaths) -> Result<AppConfig, String> {
    let mut db = open(paths, true)?;
    if schema_version(&db).map_err(sql_error)? != VERSION {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql_error)?;
        let version = schema_version(&tx).map_err(sql_error)?;
        match version {
            0 => tx.execute_batch(SETTINGS_SCHEMA).map_err(sql_error)?,
            1 | 2 | VERSION => {}
            _ => return Err("配置数据库版本不兼容".into()),
        }
        if version < VERSION {
            tx.execute_batch("ALTER TABLE settings ADD COLUMN skin_notice_acknowledged INTEGER
                NOT NULL DEFAULT 0 CHECK(skin_notice_acknowledged IN (0,1))").map_err(sql_error)?;
            tx.pragma_update(None, "user_version", VERSION).map_err(sql_error)?;
            if version < 2 {
                migrate(&tx, paths)?;
            }
        }
        tx.commit().map_err(sql_error)?;
    }
    let mut config = AppConfig::read(&db).map_err(sql_error)?
        .ok_or_else(|| "配置数据库缺少设置记录".to_string())?;
    db.execute_batch(STARTUP_NOTICE).map_err(sql_error)?;
    config.startup_notice_acknowledged = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM app_acknowledgements WHERE notice = 'credits-v1')",
        [], |row| row.get(0),
    ).map_err(sql_error)?;
    config.onboarding.theme_pending = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM app_acknowledgements WHERE notice = 'initial-theme-pending')",
        [], |row| row.get(0),
    ).map_err(sql_error)?;
    db.execute_batch(RELEASE_SCHEMA).map_err(sql_error)?;
    if let Some((updates, notices)) = db.query_row(
        "SELECT updates, announcements FROM release_preferences WHERE id=1", [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    ).optional().map_err(sql_error)? {
        config.update_policy = crate::release_channel::Policy::from_sql(updates);
        config.announcement_policy = crate::release_channel::Policy::from_sql(notices);
    }
    let mut ids = db.prepare("SELECT notice FROM read_announcements").map_err(sql_error)?;
    config.read_announcements = ids.query_map([], |row| row.get(0)).map_err(sql_error)?
        .collect::<Result<_, _>>().map_err(sql_error)?;
    drop(ids);
    if let Err(error) = archive_imports(&mut db, paths) {
        crate::logging!("Config", "Could not archive the legacy settings: {}", error);
    }
    Ok(config)
}

fn migrate(db: &Connection, paths: &AppPaths) -> Result<(), String> {
    db.execute_batch(VERSION_TWO).map_err(sql_error)?;
    let saved = AppConfig::read(db).map_err(sql_error)?;
    let active = active_settings(paths);
    let mut seeded = saved.is_some();
    for name in [SETTINGS_V4, SETTINGS_V1] {
        match read_file(&legacy_path(paths, name)) {
            Ok(Some(raw)) => match AppConfig::from_legacy(&raw) {
                Ok(settings) => {
                    let imported = !seeded && active == Some(name);
                    if imported {
                        verify_settings(db, &settings)?;
                        seeded = true;
                    }
                    record_import(db, name, &raw, imported)?;
                }
                Err(error) if !seeded && active == Some(name) => return Err(error),
                Err(_) => { crate::logging!("Config", "Retained unreadable legacy settings ({})", name); }
            },
            Ok(None) => {}
            Err(error) if !seeded && active == Some(name) => return Err(error.to_string()),
            Err(_) => { crate::logging!("Config", "Could not read legacy settings ({})", name); }
        }
    }
    if !seeded {
        let config = match active {
            Some(_) => return Err("旧设置在迁移期间发生变化".into()),
            None => match archived_settings(paths) {
                Some(raw) => AppConfig::from_legacy(&raw)?,
                None => AppConfig::default(),
            },
        };
        verify_settings(db, &config)?;
    }

    let relay = read_file(&legacy_path(paths, RELAY)).map_err(|e| e.to_string())?;
    let rate = if let Some(raw) = &relay {
        parse_relay(raw)?
    } else {
        read_file(&archive_path(paths, RELAY)).map_err(|e| e.to_string())?
            .as_deref().map(parse_relay).transpose()?.unwrap_or(4.0)
    };
    store_rate(db, rate).map_err(sql_error)?;
    if read_rate(db).map_err(sql_error)? != rate {
        return Err("中继限速迁移校验失败".into());
    }
    if let Some(raw) = relay {
        record_import(db, RELAY, &raw, true)?;
    }

    Ok(())
}

fn verify_settings(db: &Connection, settings: &AppConfig) -> Result<(), String> {
    settings.write(db).map_err(sql_error)?;
    let restored = AppConfig::read(db).map_err(sql_error)?
        .ok_or_else(|| "配置迁移写入后无法读取".to_string())?;
    let value = |config: &AppConfig| serde_json::to_value(config).map_err(|e| e.to_string());
    if value(settings)? != value(&restored)? {
        return Err("配置迁移校验失败".into());
    }
    Ok(())
}

fn active_settings(paths: &AppPaths) -> Option<&'static str> {
    [SETTINGS_V4, SETTINGS_V1].into_iter()
        .find(|name| match fs::symlink_metadata(legacy_path(paths, name)) {
            Ok(_) => true,
            Err(error) => error.kind() != io::ErrorKind::NotFound,
        })
}

fn archived_settings(paths: &AppPaths) -> Option<Vec<u8>> {
    [SETTINGS_V4, SETTINGS_V1].into_iter()
        .find_map(|name| read_file(&archive_path(paths, name)).ok().flatten())
}

pub(crate) fn recover_settings(paths: &AppPaths) -> AppConfig {
    if let Ok(db) = open(paths, false)
        && matches!(schema_version(&db), Ok(1 | 2 | VERSION))
        && let Ok(Some(config)) = AppConfig::read(&db)
    {
        return config;
    }
    active_settings(paths)
        .and_then(|name| read_file(&legacy_path(paths, name)).ok().flatten())
        .or_else(|| archived_settings(paths))
        .and_then(|raw| AppConfig::from_legacy(&raw).ok())
        .unwrap_or_default()
}

fn legacy_path(paths: &AppPaths, name: &str) -> PathBuf {
    paths.config.join(name)
}

fn archive_path(paths: &AppPaths, name: &str) -> PathBuf {
    paths.config.join("legacy").join(format!("{name}.bak"))
}

fn read_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    if path.parent().is_some_and(is_reparse_or_symlink) || is_reparse_or_symlink(path) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "旧配置是重解析文件"));
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > MAX_LEGACY_BYTES as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "旧配置格式或大小不受支持"));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(MAX_LEGACY_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_LEGACY_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "旧配置超过读取上限"));
    }
    Ok(Some(bytes))
}

fn content_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn record_import(db: &Connection, name: &str, raw: &[u8], imported: bool) -> Result<(), String> {
    db.execute("INSERT INTO legacy_imports(source, sha256, imported) VALUES (?1,?2,?3)",
        params![name, content_hash(raw), imported]).map_err(sql_error)?;
    Ok(())
}

fn archive_imports(db: &mut Connection, paths: &AppPaths) -> Result<(), String> {
    let pending: i64 = db.query_row(
        "SELECT count(*) FROM legacy_imports WHERE archived=0", [], |row| row.get(0)
    ).map_err(sql_error)?;
    if pending == 0 {
        return Ok(());
    }
    ensure_safe_dir(&paths.config.join("legacy")).map_err(|e| e.to_string())?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql_error)?;
    for name in LEGACY_SOURCES {
        let expected: Option<String> = tx.query_row(
            "SELECT sha256 FROM legacy_imports WHERE source=?1 AND archived=0",
            [name], |row| row.get(0),
        ).optional().map_err(sql_error)?;
        let Some(expected) = expected else { continue; };
        match archive_file(paths, name, &expected) {
            Ok(true) => {
                tx.execute("UPDATE legacy_imports SET archived=1 WHERE source=?1", [name]).map_err(sql_error)?;
            }
            Ok(false) => {}
            Err(error) => { crate::logging!("Config", "Retained legacy settings ({}): {}", name, error); }
        }
    }
    tx.commit().map_err(sql_error)
}

fn archive_file(paths: &AppPaths, name: &str, expected: &str) -> io::Result<bool> {
    let original = legacy_path(paths, name);
    let archive = archive_path(paths, name);
    let existing = read_file(&archive)?;
    let source = read_file(&original)?;
    match (source, existing) {
        (None, Some(old)) => Ok(content_hash(&old) == expected),
        (Some(raw), None) if content_hash(&raw) == expected => {
            fs::hard_link(&original, &archive)?;
            if read_file(&archive)?.as_deref() == Some(&raw)
                && read_file(&original)?.as_deref() == Some(&raw)
            {
                fs::remove_file(original)?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        (Some(raw), Some(old)) if raw == old && content_hash(&raw) == expected => {
            fs::remove_file(original)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub(crate) fn parse_relay(raw: &[u8]) -> Result<f64, String> {
    let old: serde_json::Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    if !old.is_object() {
        return Err("旧中继设置格式无效".into());
    }
    let rate = old.get("rate_limit_mib_s").and_then(serde_json::Value::as_f64).unwrap_or(4.0);
    Ok(rate.clamp(0.125, 32.0))
}

fn read_rate(db: &Connection) -> rusqlite::Result<f64> {
    db.query_row("SELECT rate_limit_mib_s FROM relay_preferences WHERE id=1", [], |row| row.get(0))
}

fn store_rate(db: &Connection, rate: f64) -> rusqlite::Result<()> {
    db.execute("INSERT INTO relay_preferences VALUES (1,?1)
        ON CONFLICT(id) DO UPDATE SET rate_limit_mib_s=excluded.rate_limit_mib_s", [rate])?;
    Ok(())
}

pub(crate) fn relay_rate(paths: &AppPaths) -> f64 {
    connection(paths).ok().and_then(|db| read_rate(&db).ok())
        .or_else(|| {
            read_file(&legacy_path(paths, RELAY)).ok().flatten()
                .or_else(|| read_file(&archive_path(paths, RELAY)).ok().flatten())
                .and_then(|raw| parse_relay(&raw).ok())
        }).unwrap_or(4.0)
}

pub(crate) fn save_relay_rate(paths: &AppPaths, rate: f64) -> Result<(), String> {
    store_rate(&connection(paths)?, rate).map_err(sql_error)
}
