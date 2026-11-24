use crate::csi as proto;
use tonic::{Request, Response, Status};

pub const DRIVER_NAME: &str = "abe.csi";

#[derive(Default)]
pub struct IdentityService {}

#[tonic::async_trait]
impl proto::identity_server::Identity for IdentityService {
    async fn get_plugin_info(
        &self,
        _request: Request<proto::GetPluginInfoRequest>,
    ) -> Result<Response<proto::GetPluginInfoResponse>, Status> {
        Ok(Response::new(proto::GetPluginInfoResponse {
            name: DRIVER_NAME.into(),
            vendor_version: env!("CARGO_PKG_VERSION").into(),
            manifest: Default::default(),
        }))
    }

    /// Sidecars use this to decide which services exist. We expose the
    /// controller service (provisioner needs it), and online expansion (the
    /// resizer grows a volume while it is mounted); no topology constraints.
    async fn get_plugin_capabilities(
        &self,
        _request: Request<proto::GetPluginCapabilitiesRequest>,
    ) -> Result<Response<proto::GetPluginCapabilitiesResponse>, Status> {
        Ok(Response::new(proto::GetPluginCapabilitiesResponse {
            capabilities: plugin_capabilities(),
        }))
    }

    /// Readiness. Every sidecar calls this before anything else; it was the
    /// missing RPC behind "CSI driver probe failed: Unimplemented".
    async fn probe(
        &self,
        _request: Request<proto::ProbeRequest>,
    ) -> Result<Response<proto::ProbeResponse>, Status> {
        Ok(Response::new(proto::ProbeResponse { ready: Some(true) }))
    }
}

/// What GetPluginCapabilities answers: the controller service, and ONLINE
/// volume expansion.
pub fn plugin_capabilities() -> Vec<proto::PluginCapability> {
    use proto::plugin_capability::{service, volume_expansion, Service, Type, VolumeExpansion};
    vec![
        proto::PluginCapability {
            r#type: Some(Type::Service(Service {
                r#type: service::Type::ControllerService as i32,
            })),
        },
        proto::PluginCapability {
            r#type: Some(Type::VolumeExpansion(VolumeExpansion {
                r#type: volume_expansion::Type::Online as i32,
            })),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertises_the_controller_and_online_expansion() {
        use proto::plugin_capability::{volume_expansion, Type};
        let caps = plugin_capabilities();
        assert_eq!(caps.len(), 2);
        assert!(caps.iter().any(|c| matches!(&c.r#type,
            Some(Type::VolumeExpansion(v)) if v.r#type == volume_expansion::Type::Online as i32)));
    }
}
