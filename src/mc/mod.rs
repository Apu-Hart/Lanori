use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

pub(crate) const LAN_GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(224, 0, 2, 60), 4445);

#[cfg(windows)]
pub(crate) const FORGE_LAN_GROUP: std::net::SocketAddrV6 = std::net::SocketAddrV6::new(
    std::net::Ipv6Addr::new(0xff75, 0x0230, 0, 0, 0, 0, 0, 0x60),
    4445,
    0,
    0,
);

pub mod fakeserver;
pub mod scanning;
pub mod status;

#[cfg(not(target_os = "android"))]
pub(crate) mod lan;

#[cfg(windows)]
pub(crate) mod windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GameTarget {
    pub(crate) address: SocketAddr,
    #[cfg(windows)]
    pub(crate) owner: Option<u32>,
}

impl GameTarget {
    pub(crate) fn loopback(port: u16) -> Self {
        Self {
            address: (Ipv4Addr::LOCALHOST, port).into(),
            #[cfg(windows)]
            owner: None,
        }
    }

    pub(crate) fn port(self) -> u16 {
        self.address.port()
    }
}
