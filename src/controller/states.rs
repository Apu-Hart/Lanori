use std::fmt::{Debug, Formatter};
use crate::easytier::EasyTier;
use crate::mc::fakeserver::FakeServer;
use crate::mc::scanning::MinecraftScanner;
use std::mem;
use std::panic::Location;
use std::time::{Duration, SystemTime};
use parking_lot::{Mutex, MutexGuard};
use crate::controller::{ConnectionDifficulty, Room};
use crate::scaffolding::profile::Profile;

pub enum AppState {
    Waiting,
    #[cfg(not(target_os = "android"))]
    HostClosing { notifying: bool, releasing: bool },
    #[cfg(not(target_os = "android"))]
    RoomClosed { room_id: String, reason: crate::secure_room::RoomNotice },

    HostScanning {
        scanner: MinecraftScanner,
    },
    HostStarting {
        room: Room,
        port: u16,
    },
    HostOk {
        #[cfg(not(target_os = "android"))]
        secure: Option<crate::secure_room::HostRoom>,
        room: Room,
        port: u16,
        easytier: EasyTier,
        profiles: Vec<(SystemTime, Profile)>,
    },

    GuestConnecting {
        room: Room,
    },
    GuestStarting {
        room: Room,
        easytier: EasyTier,
        difficulty: ConnectionDifficulty
    },
    GuestOk {
        #[cfg(not(target_os = "android"))]
        secure: Option<crate::secure_room::GuestRoom>,
        room: Room,
        easytier: EasyTier,
        server: FakeServer,

        profiles: Vec<Profile>,
    },
    Exception {
        kind: ExceptionType,
    },
}

impl Debug for AppState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            AppState::Waiting => write!(f, "AppState::Waiting"),
            #[cfg(not(target_os = "android"))]
            AppState::HostClosing { .. } => write!(f, "AppState::HostClosing"),
            #[cfg(not(target_os = "android"))]
            AppState::RoomClosed { .. } => write!(f, "AppState::RoomClosed"),
            AppState::HostScanning { ..  } => {
                write!(f, "AppState::HostScanning {{ scanner: .. }}")
            }
            AppState::HostStarting { port, .. } => {
                write!(f, "AppState::HostStarting {{ port: {} }}", port)
            }
            AppState::HostOk { port, profiles, .. } => {
                write!(f, "AppState::HostOk {{ port: {}, participants: {} }}", port, profiles.len())
            }
            AppState::GuestConnecting { .. } => write!(f, "AppState::GuestConnecting"),
            AppState::GuestStarting { difficulty, .. } => {
                write!(f, "AppState::GuestStarting {{ difficulty: {:?} }}", difficulty)
            }
            AppState::GuestOk { server, profiles, .. } => {
                #[cfg(not(target_os = "android"))]
                let participants = match self {
                    AppState::GuestOk { secure: Some(guest), .. } =>
                        guest.roster.as_ref().map_or(profiles.len(), |roster| roster.members.len()),
                    _ => profiles.len(),
                };
                #[cfg(target_os = "android")]
                let participants = profiles.len();
                write!(f, "Guest connected on local port {} ({participants} member(s))", server.port)
            }
            AppState::Exception { kind } => {
                write!(f, "AppState::Exception {{ kind: {:?} }}", kind)
            }
        }
    }
}

#[derive(Debug)]
pub enum ExceptionType {
    PingHostFail,
    PingHostRst,
    GuestEasytierCrash,
    HostEasytierCrash,
    PingServerRst,
    ScaffoldingInvalidResponse,
    #[cfg(not(target_os = "android"))]
    RoomAdmissionDenied,
    #[cfg(not(target_os = "android"))]
    RoomFull,
    #[cfg(not(target_os = "android"))]
    RoomInvitationExpired,
    #[cfg(not(target_os = "android"))]
    RoomAccessRevoked,
    #[cfg(not(target_os = "android"))]
    RoomHostAmbiguous,
    #[cfg(not(target_os = "android"))]
    RoomHostIdentityChanged,
    #[cfg(not(target_os = "android"))]
    RoomHostTrustStoreUnavailable,
    #[cfg(not(target_os = "android"))]
    RoomClosedDuringJoin,
}

pub struct AppStateContainer {
    state: MutexGuard<'static, Holder>,
    measure: Option<(SystemTime, &'static Location<'static>)>,
}

pub struct AppStateCapture {
    index: u32
}

struct Holder {
    index: u32,
    sharing: u32,
    attempt: u32,
    value: AppState,
}

static GLOBAL_STATE: Mutex<Holder> = Mutex::new(Holder { index: 0, sharing: 0, attempt: 0, value: AppState::Waiting });

impl AppState {
    #[cfg(not(target_os = "android"))]
    pub fn try_acquire_for(timeout: Duration) -> Option<AppStateContainer> {
        GLOBAL_STATE.try_lock_for(timeout).map(|state| AppStateContainer { state, measure: None })
    }

    #[track_caller]
    pub fn acquire() -> AppStateContainer {
        AppStateContainer { state: GLOBAL_STATE.lock(), measure: Some((SystemTime::now(), Location::caller())) }
    }
}

impl AppStateContainer {
    #[cfg(not(target_os = "android"))]
    pub fn take_room(mut self) -> AppState {
        let old = mem::replace(&mut self.state.value, AppState::Waiting);
        self.increase();
        old
    }
    pub fn into_slow(mut self) -> AppStateContainer {
        self.measure = None;
        self
    }

    pub fn as_ref(&self) -> &AppState {
        &self.state.value
    }

    pub fn as_mut_ref(&mut self) -> &mut AppState {
        &mut self.state.value
    }

    pub(crate) fn index(&self) -> (u32, u32) {
        (self.state.index, self.state.sharing)
    }

    pub(crate) fn attempt(&self) -> u32 {
        self.state.attempt
    }

    pub fn set(mut self, state: AppState) -> AppStateCapture {
        if matches!(state, AppState::HostScanning { .. } | AppState::GuestConnecting { .. }) {
            self.state.attempt = self.state.index + 1;
        }
        let previous = mem::replace(&mut self.state.value, state);
        let capture = self.increase();
        drop(previous);
        capture
    }

    pub fn replace<F>(mut self, f: F) -> AppStateCapture
    where
        F: FnOnce(AppState) -> AppState
    {
        let legacy = mem::replace(&mut self.state.value, AppState::Waiting);
        let _ = mem::replace(&mut self.state.value, f(legacy));

        self.increase()
    }

    pub fn increase(mut self) -> AppStateCapture {
        self.state.index += 1;
        self.state.sharing = 0;

        logging!("State", "Switch to {:?}", &self.state.value);
        AppStateCapture { index: self.state.index }
    }

    pub fn increase_shared(&mut self) {
        self.state.index += 1;
        self.state.sharing += 1;

    }
}

impl Drop for AppStateContainer {
    fn drop(&mut self) {
        if let Some((time, location)) = self.measure &&
            let Ok(d) = SystemTime::now().duration_since(time) &&
            d >= Duration::from_millis(150)
        {
            cfg_if::cfg_if! {
                if #[cfg(debug_assertions)] {
                    panic!("AppState has been locked for {}ms, at {}.", d.as_millis(), location);
                } else {
                    logging!("State", "AppState has been locked for {}ms, at {}.", d.as_millis(), location);
                }
            }
        }
    }
}

impl AppStateCapture {
    pub(crate) fn index(&self) -> u32 {
        self.index
    }

    #[track_caller]
    pub fn try_capture(&self) -> Option<AppStateContainer> {
        let container = AppState::acquire();
        let state = &container.state;
        if state.index - state.sharing <= self.index {
            Some(container)
        } else {
            None
        }
    }

    pub fn can_capture(&self) -> bool {
        self.try_capture().is_some()
    }
}
