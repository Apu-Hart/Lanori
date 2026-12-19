//! Serialized, coalesced background config store
//!
//! Keeps SQLite writes on a background thread, preserving latest-wins order and coalescing rapid edits
//! such as repeated player-limit clicks, with a bounded flush on graceful exit

use crate::config::AppConfig;
use crate::paths::AppPaths;
use crate::storage::SettingsError;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(120);

struct PendingWrite {
    generation: u64,
    config: AppConfig,
    deadline: Instant,
}

struct SharedState {
    next_generation: u64,
    written_generation: u64,
    pending: Option<PendingWrite>,
    failed: Option<(PendingWrite, SettingsError)>,
    closing: bool,
    shutdown: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum FlushError {
    ReadOnly,
    Timeout,
    Write(SettingsError),
}

impl FlushError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::ReadOnly => "配置存储处于只读状态",
            Self::Timeout => "等待配置写入超时",
            Self::Write(SettingsError::Busy) => "配置数据库暂时被占用",
            Self::Write(SettingsError::Failed(message)) => message,
        }
    }
}

#[derive(Clone)]
pub struct ConfigStore {
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    writable: bool,
}

impl ConfigStore {
    pub fn start(paths: AppPaths, writable: bool) -> Self {
        let shared = Arc::new((
            Mutex::new(SharedState {
                next_generation: 0,
                written_generation: 0,
                pending: None,
                failed: None,
                closing: false,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let worker_shared = Arc::clone(&shared);
        let writable = writable && thread::Builder::new()
            .name("lanori-config-writer".into())
            .spawn(move || worker_loop(paths, worker_shared)).is_ok();

        Self { shared, writable }
    }

    /// Queue a config snapshot from the UI, SQLite writes run in the background
    pub fn schedule_debounced(&self, config: AppConfig) -> u64 {
        self.schedule(config, DEFAULT_DEBOUNCE).unwrap_or_default()
    }

    fn schedule(&self, config: AppConfig, delay: Duration) -> Option<u64> {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().expect("config store lock");
        if st.closing {
            return None;
        }
        st.next_generation += 1;
        let generation = st.next_generation;
        if self.writable {
            st.pending = Some(PendingWrite {
                generation, config, deadline: Instant::now() + delay,
            });
            cv.notify_all();
        }
        Some(generation)
    }

    /// Trigger an immediate flush and return the write result
    pub fn save_now(&self, config: AppConfig) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let target = if self.writable {
            self.schedule(config, Duration::ZERO).ok_or("程序正在退出")
        } else {
            Err(FlushError::ReadOnly.message())
        };
        let store = self.clone();
        async move {
            let target = target?;
            tokio::task::spawn_blocking(move || store.wait_for_generation(target, Duration::from_secs(3)))
                .await
                .map_err(|_| "配置保存任务异常")?
                .map_err(|err| err.message().into())
        }
    }

    pub(crate) fn shutdown_and_flush(&self, timeout: Duration) -> Result<(), FlushError> {
        let target = {
            let (lock, cv) = &*self.shared;
            let mut st = lock.lock().expect("config store lock");
            st.closing = true;
            let target = st.next_generation;
            if !self.writable && target != 0 {
                return Err(FlushError::ReadOnly);
            }
            if let Some((job, _)) = st.failed.take()
                && job.generation == target && st.pending.is_none()
            {
                st.pending = Some(job);
                st.written_generation = target - 1;
            }
            if let Some(pending) = &mut st.pending {
                pending.deadline = Instant::now();
                cv.notify_all();
            }
            target
        };
        self.wait_for_generation(target, timeout)?;
        self.stop();
        Ok(())
    }

    pub(crate) fn stop(&self) {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().expect("config store lock");
        st.closing = true;
        st.shutdown = true;
        st.pending = None;
        st.failed = None;
        cv.notify_all();
    }

    fn wait_for_generation(&self, target: u64, timeout: Duration) -> Result<(), FlushError> {
        let (lock, cv) = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut st = lock.lock().expect("config store lock");
        while st.written_generation < target {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(FlushError::Timeout);
            }
            st = cv.wait_timeout(st, remaining).expect("config store wait").0;
        }
        match &st.failed {
            Some((_, error)) => Err(FlushError::Write(error.clone())),
            None => Ok(()),
        }
    }
}

fn worker_loop(paths: AppPaths, shared: Arc<(Mutex<SharedState>, Condvar)>) {
    let (lock, cv) = &*shared;
    loop {
        let job = {
            let mut st = lock.lock().expect("config store lock");
            loop {
                if let Some(pending) = &st.pending {
                    let now = Instant::now();
                    if now >= pending.deadline || st.shutdown {
                        break st.pending.take();
                    }
                    let wait_for = pending.deadline.saturating_duration_since(now);
                    let (next_st, _) = cv.wait_timeout(st, wait_for).expect("config store wait");
                    st = next_st;
                } else if st.shutdown {
                    return;
                } else {
                    st = cv.wait(st).expect("config store wait");
                }
            }
        };

        let Some(job) = job else {
            continue;
        };

        let outcome = job.config.save(&paths);

        let mut st = lock.lock().expect("config store lock");
        st.written_generation = st.written_generation.max(job.generation);
        st.failed = outcome.err().map(|error| (job, error));
        cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn debounced_burst_coalesces_monotonically_and_flushes_latest_config() {
        let dir = std::env::temp_dir().join(format!(
            "lanori-cfg-store-{}-{}",
            std::process::id(),
            crate::session::random_id_hex(6)
        ));
        let _ = fs::remove_dir_all(&dir);
        let paths = AppPaths::from_root(dir.clone()).unwrap();
        let _ = crate::storage::initialize(&paths).unwrap();
        let store = ConfigStore::start(paths.clone(), true);

        let t0 = Instant::now();
        for cap in 2..=20 {
            let mut cfg = AppConfig::default();
            cfg.room_default_max_players = cap;
            cfg.nickname = format!("玩家{cap}");
            cfg.appearance.theme = if cap % 2 == 0 {
                crate::ui::appearance::ThemePreset::Moss
            } else {
                crate::ui::appearance::ThemePreset::Mulberry
            };
            store.schedule_debounced(cfg);
        }
        let schedule_elapsed = t0.elapsed();
        assert!(
            schedule_elapsed < Duration::from_millis(25),
            "19 debounced schedules must not block UI thread (took {schedule_elapsed:?})"
        );

        store.shutdown_and_flush(Duration::from_secs(3)).unwrap();

        let (loaded, _) = AppConfig::load(&paths);
        assert_eq!(loaded.room_default_max_players, 20);
        assert_eq!(loaded.nickname, "玩家20");
        assert_eq!(loaded.appearance.theme, crate::ui::appearance::ThemePreset::Moss);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn immediate_save_persists_atomically_off_ui_thread() {
        let dir = std::env::temp_dir().join(format!(
            "lanori-cfg-store-imm-{}-{}",
            std::process::id(),
            crate::session::random_id_hex(6)
        ));
        let _ = fs::remove_dir_all(&dir);
        let paths = AppPaths::from_root(dir.clone()).unwrap();
        let _ = crate::storage::initialize(&paths).unwrap();
        let store = ConfigStore::start(paths.clone(), true);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut cfg = AppConfig::default();
        cfg.nickname = "测试玩家".into();
        cfg.room_default_max_players = 14;
        cfg.relay_onboarding_done = true;
        cfg.relay_preference_enabled = true;
        rt.block_on(store.save_now(cfg.clone())).unwrap();
        let (enabled, _) = AppConfig::load(&paths);
        assert!(enabled.relay_onboarding_done && enabled.relay_preference_enabled);
        cfg.relay_preference_enabled = false;
        rt.block_on(store.save_now(cfg)).unwrap();
        store.shutdown_and_flush(Duration::from_secs(2)).unwrap();

        let (loaded, _) = AppConfig::load(&paths);
        assert_eq!(loaded.nickname, "测试玩家");
        assert_eq!(loaded.room_default_max_players, 14);
        assert!(loaded.relay_onboarding_done);
        assert!(!loaded.relay_preference_enabled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_retries_latest_snapshot_after_sqlite_unlock() {
        let dir = std::env::temp_dir().join(format!(
            "lanori-cfg-store-locked-{}", crate::session::random_id_hex(12)
        ));
        let paths = AppPaths::from_root(dir.clone()).unwrap();
        crate::storage::initialize(&paths).unwrap();

        let mut lock = crate::storage::connection(&paths).unwrap();
        let transaction = lock.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
        let store = ConfigStore::start(paths.clone(), true);
        let config = AppConfig { nickname: "锁释放后保存".into(), room_default_max_players: 18, ..AppConfig::default() };
        store.schedule_debounced(config);
        assert!(matches!(store.shutdown_and_flush(Duration::ZERO), Err(FlushError::Timeout)));
        assert!(matches!(store.shutdown_and_flush(Duration::from_secs(3)), Err(FlushError::Write(SettingsError::Busy))));
        assert_eq!(store.schedule_debounced(AppConfig::default()), 0);

        transaction.rollback().unwrap();
        drop(lock);
        store.shutdown_and_flush(Duration::from_secs(3)).unwrap();
        let (saved, writable) = AppConfig::load(&paths);
        assert!(writable);
        assert_eq!(saved.nickname, "锁释放后保存");
        assert_eq!(saved.room_default_max_players, 18);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shutdown_reports_non_lock_write_error_and_allows_discard() {
        let dir = std::env::temp_dir().join(format!(
            "lanori-cfg-store-failure-{}", crate::session::random_id_hex(12)
        ));
        let paths = AppPaths::from_root(dir.clone()).unwrap();
        crate::storage::initialize(&paths).unwrap();
        let store = ConfigStore::start(paths.clone(), true);
        store.schedule_debounced(AppConfig { room_default_max_players: 21, ..AppConfig::default() });
        assert!(matches!(store.shutdown_and_flush(Duration::from_secs(3)), Err(FlushError::Write(SettingsError::Failed(_)))));
        store.stop();
        let (saved, _) = AppConfig::load(&paths);
        assert_eq!(saved.room_default_max_players, AppConfig::default().room_default_max_players);
        fs::remove_dir_all(dir).unwrap();
    }

}
