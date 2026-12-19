use crate::controller::Room;

pub type PublicServers = Vec<String>;

/// Verified EasyTier community public relay nodes, dead domains excluded
pub fn fetch_public_nodes(_: &Room, mut external_nodes: PublicServers) -> PublicServers {
    external_nodes.extend_from_slice(
        &[
            "https://etnode.zkitefly.eu.org/node1",
            "https://etnode.zkitefly.eu.org/node2",
        ]
        .map(|s| s.into()),
    );

    external_nodes
}
