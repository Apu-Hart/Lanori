use crate::identity::sanitize_nickname;
use crate::paths::AppPaths;
use crate::storage;
use rusqlite::{Connection, OptionalExtension, params};
use crate::net::egress::EgressPolicy;
use crate::ui::{appearance::ThemePreset, onboarding::{Experience, GuideStatus, Target}};
use crate::room_controller::{DEFAULT_ROOM_CAPACITY, MAX_ROOM_CAPACITY, MIN_ROOM_CAPACITY};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_cfg_version")]
    pub version: u32,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub appearance: crate::ui::appearance::Appearance,
    #[serde(default)]
    pub onboarding: crate::ui::onboarding::Progress,
    #[serde(default)]
    pub skin_notice_acknowledged: bool,
    #[serde(skip)]
    pub(crate) startup_notice_acknowledged: bool,
    #[serde(skip)]
    pub(crate) update_policy: crate::release_channel::Policy,
    #[serde(skip)]
    pub(crate) announcement_policy: crate::release_channel::Policy,
    #[serde(skip)]
    pub(crate) read_announcements: std::collections::HashSet<String>,
    #[serde(default)]
    pub relay_onboarding_done: bool,
    #[serde(default)]
    pub relay_preference_enabled: bool,
    /// Default room settings (2..=20 players, default 8)
    #[serde(default)]
    pub room_default_name: String,
    #[serde(default = "default_room_max_players")]
    pub room_default_max_players: usize,
    #[serde(default)]
    pub github_update_repo: Option<String>,
    #[serde(default)]
    pub update_etag: Option<String>,
    #[serde(default)]
    pub update_last_checked_unix: u64,
    #[serde(default)]
    pub update_cached_latest: Option<String>,
    /// Opt-in UPnP IGD / NAT-PMP / PCP port mapping (disabled by default)
    #[serde(default)]
    pub port_mapping_authorized: bool,
    /// Multi-NIC egress policy (`auto`, `follow_system`, or `specific_interface`)
    #[serde(default)]
    pub egress_policy: crate::net::egress::EgressPolicy,
}

fn default_cfg_version() -> u32 {
    4
}

fn default_room_max_players() -> usize {
    DEFAULT_ROOM_CAPACITY
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 4,
            nickname: String::new(),
            appearance: Default::default(),
            onboarding: Default::default(),
            skin_notice_acknowledged: false,
            startup_notice_acknowledged: false,
            update_policy: Default::default(),
            announcement_policy: Default::default(),
            read_announcements: Default::default(),
            relay_onboarding_done: false,
            relay_preference_enabled: false,
            room_default_name: String::new(),
            room_default_max_players: default_room_max_players(),
            github_update_repo: None,
            update_etag: None,
            update_last_checked_unix: 0,
            update_cached_latest: None,
            port_mapping_authorized: false,
            egress_policy: crate::net::egress::EgressPolicy::Auto,
        }
    }
}

fn guide_columns(guide: GuideStatus) -> (&'static str, Option<&'static str>) {
    let (kind, target) = match guide {
        GuideStatus::NotStarted => return ("not_started", None),
        GuideStatus::Complete => return ("complete", None),
        GuideStatus::Active(target) => ("active", target),
        GuideStatus::Paused(target) => ("paused", target),
    };
    let target = match target {
        Target::CreateRoom => "create_room",
        Target::JoinRoom => "join_room",
        Target::Skins => "skins",
        Target::Settings => "settings",
    };
    (kind, Some(target))
}

impl AppConfig {
    pub(crate) fn from_legacy(raw: &[u8]) -> Result<Self, String> {
        let old: serde_json::Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
        if !old.is_object() {
            return Err("旧版配置格式无效".into());
        }
        let private = old.get("room_default_join_policy").and_then(serde_json::Value::as_str) == Some("host_approval");
        let mut settings: AppConfig = serde_json::from_value(old).map_err(|e| e.to_string())?;
        settings.version = default_cfg_version();
        settings.nickname = sanitize_nickname(&settings.nickname);
        settings.room_default_max_players = settings.room_default_max_players.clamp(MIN_ROOM_CAPACITY, MAX_ROOM_CAPACITY);
        if private {
            settings.room_default_name.clear();
        } else {
            settings.room_default_name = crate::room_controller::sanitize_room_name(&settings.room_default_name);
        }
        Ok(settings)
    }

    pub(crate) fn read(db: &Connection) -> rusqlite::Result<Option<Self>> {
        let version = db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
        let notice = if version >= 3 { "skin_notice_acknowledged" } else { "0" };
        let query = format!("SELECT nickname,theme,disable_motion,hide_ribbons,experience,guide,guide_target,
            relay_onboarded,relay_enabled,room_name,room_capacity,update_repo,update_etag,checked_at,
            latest,port_map,egress,interface,{notice} FROM settings WHERE id=1");
        db.query_row(&query, [], |row| {
            let theme = match row.get::<_, String>(1)?.as_str() {
                "mulberry" => ThemePreset::Mulberry,
                "moss" => ThemePreset::Moss,
                _ => ThemePreset::Midnight,
            };
            let choice = match row.get::<_, Option<String>>(4)?.as_deref() {
                Some("new") => Some(Experience::New),
                Some("returning") => Some(Experience::Returning),
                _ => None,
            };
            let target = match row.get::<_, Option<String>>(6)?.as_deref() {
                Some("create_room") => Some(Target::CreateRoom),
                Some("join_room") => Some(Target::JoinRoom),
                Some("skins") => Some(Target::Skins),
                Some("settings") => Some(Target::Settings),
                _ => None,
            };
            let guide = match (row.get::<_, String>(5)?.as_str(), target) {
                ("active", Some(target)) => GuideStatus::Active(target),
                ("paused", Some(target)) => GuideStatus::Paused(target),
                ("complete", _) => GuideStatus::Complete,
                _ => GuideStatus::NotStarted,
            };
            let egress_policy = match row.get::<_, String>(16)?.as_str() {
                "follow_system" => EgressPolicy::FollowSystem,
                "specific_interface" => EgressPolicy::SpecificInterface(row.get(17)?),
                _ => EgressPolicy::Auto,
            };
            Ok(Self {
                version: default_cfg_version(),
                nickname: sanitize_nickname(&row.get::<_, String>(0)?),
                appearance: crate::ui::appearance::Appearance {
                    theme, disable_motion: row.get(2)?, hide_ribbons: row.get(3)?,
                },
                onboarding: crate::ui::onboarding::Progress { choice, guide, theme_pending: false },
                relay_onboarding_done: row.get(7)?,
                relay_preference_enabled: row.get(8)?,
                room_default_name: row.get(9)?,
                room_default_max_players: row.get(10)?,
                github_update_repo: row.get(11)?,
                update_etag: row.get(12)?,
                update_last_checked_unix: row.get::<_, Option<u64>>(13)?.unwrap_or_default(),
                update_cached_latest: row.get(14)?,
                port_mapping_authorized: row.get(15)?,
                egress_policy,
                skin_notice_acknowledged: row.get(18)?,
                startup_notice_acknowledged: false,
            update_policy: Default::default(),
            announcement_policy: Default::default(),
            read_announcements: Default::default(),
            })
        }).optional()
    }

    pub(crate) fn write(&self, db: &Connection) -> rusqlite::Result<()> {
        let theme = match self.appearance.theme {
            ThemePreset::Midnight => "midnight",
            ThemePreset::Mulberry => "mulberry",
            ThemePreset::Moss => "moss",
        };
        let experience = self.onboarding.choice.map(|choice| match choice {
            Experience::New => "new",
            Experience::Returning => "returning",
        });
        let (guide, target) = guide_columns(self.onboarding.guide);
        let (egress, interface) = match &self.egress_policy {
            EgressPolicy::Auto => ("auto", None),
            EgressPolicy::FollowSystem => ("follow_system", None),
            EgressPolicy::SpecificInterface(name) => ("specific_interface", Some(name)),
        };
        db.execute("INSERT OR REPLACE INTO settings VALUES
            (1,?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            params![self.nickname, theme, self.appearance.disable_motion, self.appearance.hide_ribbons,
                experience, guide, target, self.relay_onboarding_done, self.relay_preference_enabled,
                self.room_default_name, self.room_default_max_players, self.github_update_repo,
                self.update_etag, self.update_last_checked_unix, self.update_cached_latest,
                self.port_mapping_authorized, egress, interface, self.skin_notice_acknowledged])?;
        Ok(())
    }

    pub fn load(paths: &AppPaths) -> (Self, bool) {
        match storage::initialize(paths) {
            Ok(config) => (config, true),
            Err(error) => {
                crate::logging!("Config", "SQLite load or migration failed: {}", error);
                (storage::recover_settings(paths), false)
            }
        }
    }

    pub(crate) fn save(&self, paths: &AppPaths) -> Result<(), storage::SettingsError> {
        let mut db = storage::settings_connection(paths)?;
        let tx = db.transaction()?;
        self.write(&tx)?;
        storage::write_release_prefs(&tx, self.update_policy, self.announcement_policy)?;
        if self.startup_notice_acknowledged {
            storage::acknowledge_startup_notice(&tx)?;
        }
        storage::save_theme_selection(&tx, self.onboarding.theme_pending)?;
        Ok(tx.commit()?)
    }
}
