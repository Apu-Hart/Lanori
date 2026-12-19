use std::sync::Arc;

use crate::{
    instance_manager::NetworkInstanceManager,
    proto::{
        api::instance::{self, ListPeerRequest, ListPeerResponse, PeerManageRpc},
        rpc_types::controller::BaseController,
    },
};

#[derive(Clone)]
pub struct PeerManageRpcService {
    instance_manager: Arc<NetworkInstanceManager>,
}

impl PeerManageRpcService {
    pub fn new(instance_manager: Arc<NetworkInstanceManager>) -> Self {
        Self { instance_manager }
    }
}

#[async_trait::async_trait]
impl PeerManageRpc for PeerManageRpcService {
    type Controller = BaseController;

    async fn list_peer(
        &self,
        ctrl: Self::Controller,
        req: ListPeerRequest,
    ) -> crate::proto::rpc_types::error::Result<ListPeerResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .list_peer(ctrl, req)
            .await
    }

    async fn list_route(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::ListRouteRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::ListRouteResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .list_route(ctrl, req)
            .await
    }

    async fn dump_route(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::DumpRouteRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::DumpRouteResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .dump_route(ctrl, req)
            .await
    }

    async fn list_foreign_network(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::ListForeignNetworkRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::ListForeignNetworkResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .list_foreign_network(ctrl, req)
            .await
    }

    async fn list_global_foreign_network(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::ListGlobalForeignNetworkRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::ListGlobalForeignNetworkResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .list_global_foreign_network(ctrl, req)
            .await
    }

    async fn get_foreign_network_summary(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::GetForeignNetworkSummaryRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::GetForeignNetworkSummaryResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .get_foreign_network_summary(ctrl, req)
            .await
    }

    async fn show_node_info(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::ShowNodeInfoRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::ShowNodeInfoResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .show_node_info(ctrl, req)
            .await
    }

    async fn set_relay_policy(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::SetRelayPolicyRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::RelayStatusResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .set_relay_policy(ctrl, req)
            .await
    }

    async fn get_relay_status(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::GetRelayStatusRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::RelayStatusResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .get_relay_status(ctrl, req)
            .await
    }

    async fn get_e2e_status(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::GetE2eStatusRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::GetE2eStatusResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .get_e2e_status(ctrl, req)
            .await
    }

    async fn reset_e2e_trust(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::ResetE2eTrustRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::ResetE2eTrustResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .reset_e2e_trust(ctrl, req)
            .await
    }

    async fn set_egress_interface(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::SetEgressInterfaceRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::EgressInterfaceResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .set_egress_interface(ctrl, req)
            .await
    }

    async fn get_egress_interface(
        &self,
        ctrl: Self::Controller,
        req: crate::proto::api::instance::GetEgressInterfaceRequest,
    ) -> crate::proto::rpc_types::error::Result<instance::EgressInterfaceResponse> {
        super::get_instance_service(&self.instance_manager, &req.instance)?
            .get_peer_manage_service()
            .get_egress_interface(ctrl, req)
            .await
    }
}
