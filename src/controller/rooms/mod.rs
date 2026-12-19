pub mod scaffolding;

#[derive(Clone)]
pub struct Room {
    pub code: String,

    pub network_name: String,
    pub network_secret: String,
    #[allow(dead_code)]
    pub kind: RoomKind,
    #[cfg(not(target_os = "android"))]
    pub access: Option<RoomAccess>,
}

impl std::fmt::Debug for Room {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Room").finish_non_exhaustive()
    }
}

#[cfg(not(target_os = "android"))]
#[derive(Clone)]
pub enum RoomAccess {
    Host { config: crate::room_controller::RoomConfig, identity: crate::identity::LocalIdentity },
    Guest { code: String, identity: crate::identity::LocalIdentity },
}

#[derive(Debug, Clone)]
pub enum RoomKind {
    Scaffolding
}

#[derive(Debug)]
pub enum ConnectionDifficulty {
    Unknown, Easiest, Simple, Medium, Tough
}

impl Room {
    pub fn create() -> Room {
        scaffolding::create_room()
    }

    pub fn from(code: &str) -> Option<Room> {
        scaffolding::parse(code)
    }
}
