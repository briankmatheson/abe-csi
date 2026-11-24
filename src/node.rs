use crate::csi as proto;
use crate::exec;
use tonic::{Request, Response, Status};

pub struct NodeService {
    node_id: String,
}

impl NodeService {
    pub fn node_id(&self) -> &str {
        &self.node_id
    }
}

impl Default for NodeService {
    fn default() -> Self {
        // Set from the downward API (spec.nodeName) in node.yaml; fall back
        // to the hostname, which with hostNetwork is the node name anyway.
        let node_id = std::env::var("NODE_ID")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "unknown".into());
        Self { node_id }
    }
}

fn unimplemented<T>(what: &str) -> Result<Response<T>, Status> {
    Err(Status::unimplemented(format!(
        "{} is not supported by abe-csi",
        what
    )))
}

#[tonic::async_trait]
impl proto::node_server::Node for NodeService {
    async fn node_publish_volume(
        &self,
        request: Request<proto::NodePublishVolumeRequest>,
    ) -> Result<Response<proto::NodePublishVolumeResponse>, Status> {
        let req = request.into_inner();
        if req.volume_id.is_empty() || req.target_path.is_empty() {
            return Err(Status::invalid_argument(
                "volume_id and target_path are required",
            ));
        }
        tracing::info!(
            "NodePublishVolume {} -> {} readonly={} context={:?}",
            req.volume_id,
            req.target_path,
            req.readonly,
            req.volume_context
        );

        // abe-attach-and-mount <volume_id> <target_path> [KEY=VALUE...]
        let mut args = vec![req.volume_id.clone(), req.target_path.clone()];
        args.extend(exec::kv_args(&req.volume_context));

        let mut mount_opts: Vec<String> = Vec::new();
        if let Some(cap) = req.volume_capability.as_ref() {
            if let Some(proto::volume_capability::AccessType::Mount(m)) = cap.access_type.as_ref() {
                mount_opts.extend(m.mount_flags.iter().cloned());
                if !m.fs_type.is_empty() {
                    args.push(format!("FS_TYPE={}", m.fs_type));
                }
            }
        }
        if req.readonly {
            mount_opts.push("ro".into());
        }
        if !mount_opts.is_empty() && !req.volume_context.contains_key("MOUNT_OPTS") {
            args.push(format!("MOUNT_OPTS={}", mount_opts.join(",")));
        }

        // LUKS passphrase from the node-publish secret (StorageClass
        // csi.storage.k8s.io/node-publish-secret-name). Piped to the script's
        // stdin; absent => volume is used unencrypted.
        let passphrase = ["passphrase", "key", "luks-key"]
            .iter()
            .find_map(|k| req.secrets.get(*k))
            .filter(|s| !s.is_empty())
            .map(String::as_str);
        if passphrase.is_some() {
            tracing::info!(
                "NodePublishVolume {}: LUKS passphrase supplied",
                req.volume_id
            );
        }

        exec::run_with_stdin("abe-attach-and-mount", &args, passphrase)?;
        tracing::info!("NodePublishVolume {} mounted", req.volume_id);
        // the network to its storage host, on its PV (netlat.rs), in the background
        crate::netlat::watch(&req.volume_id, &self.node_id);
        Ok(Response::new(proto::NodePublishVolumeResponse {}))
    }

    async fn node_unpublish_volume(
        &self,
        request: Request<proto::NodeUnpublishVolumeRequest>,
    ) -> Result<Response<proto::NodeUnpublishVolumeResponse>, Status> {
        let req = request.into_inner();
        if req.volume_id.is_empty() || req.target_path.is_empty() {
            return Err(Status::invalid_argument(
                "volume_id and target_path are required",
            ));
        }
        tracing::info!(
            "NodeUnpublishVolume {} from {}",
            req.volume_id,
            req.target_path
        );
        exec::run(
            "abe-unmount-and-detach",
            &[req.volume_id.clone(), req.target_path.clone()],
        )?;
        crate::netlat::unwatch(&req.volume_id);
        Ok(Response::new(proto::NodeUnpublishVolumeResponse {}))
    }

    async fn node_get_capabilities(
        &self,
        _request: Request<proto::NodeGetCapabilitiesRequest>,
    ) -> Result<Response<proto::NodeGetCapabilitiesResponse>, Status> {
        // No STAGE_UNSTAGE: kubelet goes straight to NodePublishVolume.
        // GET_VOLUME_STATS: kubelet asks how full each volume is.
        // EXPAND_VOLUME: kubelet grows the filesystem after a resize.
        Ok(Response::new(proto::NodeGetCapabilitiesResponse {
            capabilities: node_capabilities(),
        }))
    }

    async fn node_get_info(
        &self,
        _request: Request<proto::NodeGetInfoRequest>,
    ) -> Result<Response<proto::NodeGetInfoResponse>, Status> {
        Ok(Response::new(proto::NodeGetInfoResponse {
            node_id: self.node_id.clone(),
            max_volumes_per_node: max_volumes_per_node(),
            accessible_topology: None,
        }))
    }

    // --- Not supported; NodeGetCapabilities doesn't advertise them. ---

    async fn node_stage_volume(
        &self,
        _r: Request<proto::NodeStageVolumeRequest>,
    ) -> Result<Response<proto::NodeStageVolumeResponse>, Status> {
        unimplemented("NodeStageVolume")
    }
    async fn node_unstage_volume(
        &self,
        _r: Request<proto::NodeUnstageVolumeRequest>,
    ) -> Result<Response<proto::NodeUnstageVolumeResponse>, Status> {
        unimplemented("NodeUnstageVolume")
    }
    /// How full a volume is, bytes and inodes, from statvfs on where it is
    /// mounted for the pod. kubelet asks every minute or so and publishes it
    /// as kubelet_volume_stats_* (used, capacity, available, inodes) by
    /// namespace and claim: what the landing page fills its disk icons with.
    async fn node_get_volume_stats(
        &self,
        request: Request<proto::NodeGetVolumeStatsRequest>,
    ) -> Result<Response<proto::NodeGetVolumeStatsResponse>, Status> {
        let r = request.into_inner();
        if r.volume_id.is_empty() || r.volume_path.is_empty() {
            return Err(Status::invalid_argument(
                "volume_id and volume_path are required",
            ));
        }
        let usage = volume_usage(&r.volume_path)?;
        Ok(Response::new(proto::NodeGetVolumeStatsResponse {
            usage,
            volume_condition: None,
        }))
    }
    /// Grow the filesystem of a mounted volume after the controller grew
    /// the volume: abe-node-expand waits for the disk to show the new size,
    /// resizes LUKS if any, and grows ext4 online, keeping the write-test
    /// reserve after its end. A raw block volume has nothing to grow here.
    async fn node_expand_volume(
        &self,
        request: Request<proto::NodeExpandVolumeRequest>,
    ) -> Result<Response<proto::NodeExpandVolumeResponse>, Status> {
        let req = request.into_inner();
        if req.volume_path.is_empty() {
            return Err(Status::invalid_argument("volume_path is required"));
        }
        let want = crate::controller::expand_bytes(&req.volume_id, req.capacity_range.as_ref())?;
        if matches!(
            req.volume_capability
                .as_ref()
                .and_then(|c| c.access_type.as_ref()),
            Some(proto::volume_capability::AccessType::Block(_))
        ) {
            return Ok(Response::new(proto::NodeExpandVolumeResponse {
                capacity_bytes: want,
            }));
        }
        tracing::info!(
            "NodeExpandVolume {} at {} to {} bytes",
            req.volume_id,
            req.volume_path,
            want
        );
        let passphrase = ["passphrase", "key", "luks-key"]
            .iter()
            .find_map(|k| req.secrets.get(*k))
            .filter(|s| !s.is_empty())
            .map(String::as_str);
        let out = exec::run_with_stdin(
            "abe-node-expand",
            &[
                req.volume_id.clone(),
                req.volume_path.clone(),
                want.to_string(),
            ],
            passphrase,
        )?;
        let bytes: i64 = out.trim().parse().map_err(|_| {
            Status::internal(format!("abe-node-expand printed something odd: {out}"))
        })?;
        Ok(Response::new(proto::NodeExpandVolumeResponse {
            capacity_bytes: bytes,
        }))
    }
}

/// What NodeGetCapabilities answers.
fn node_capabilities() -> Vec<proto::NodeServiceCapability> {
    use proto::node_service_capability::{rpc, Rpc, Type};
    [rpc::Type::GetVolumeStats, rpc::Type::ExpandVolume]
        .into_iter()
        .map(|t| proto::NodeServiceCapability {
            r#type: Some(Type::Rpc(Rpc { r#type: t as i32 })),
        })
        .collect()
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn stats_and_expand() {
        use proto::node_service_capability::{rpc, Type};
        let t: Vec<i32> = node_capabilities()
            .into_iter()
            .filter_map(|c| match c.r#type {
                Some(Type::Rpc(r)) => Some(r.r#type),
                _ => None,
            })
            .collect();
        assert_eq!(
            t,
            vec![
                rpc::Type::GetVolumeStats as i32,
                rpc::Type::ExpandVolume as i32
            ]
        );
    }
}

/// How many abe volumes kubelet may put on this node: the scheduler counts
/// them and keeps a pod Pending where its volume would not fit, instead of
/// the hot-plug failing later. xdebbied puts volumes on one virtio-scsi
/// controller, 255 targets; 250 keeps a margin. `ABE_MAX_VOLUMES_PER_NODE`
/// overrides it (0 = unlimited, the old behaviour).
pub fn max_volumes_per_node() -> i64 {
    parse_max_volumes(std::env::var("ABE_MAX_VOLUMES_PER_NODE").ok().as_deref())
}

/// `ABE_MAX_VOLUMES_PER_NODE` as given (unset or not a count: the default).
fn parse_max_volumes(v: Option<&str>) -> i64 {
    v.and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v >= 0)
        .unwrap_or(DEFAULT_MAX_VOLUMES_PER_NODE)
}

pub const DEFAULT_MAX_VOLUMES_PER_NODE: i64 = 250;

#[cfg(test)]
mod max_volumes_tests {
    use super::*;

    #[test]
    fn default_and_override() {
        assert_eq!(parse_max_volumes(None), DEFAULT_MAX_VOLUMES_PER_NODE);
        assert_eq!(parse_max_volumes(Some("9")), 9);
        assert_eq!(parse_max_volumes(Some(" 0 ")), 0);
        assert_eq!(
            parse_max_volumes(Some("nonsense")),
            DEFAULT_MAX_VOLUMES_PER_NODE
        );
        assert_eq!(parse_max_volumes(Some("-3")), DEFAULT_MAX_VOLUMES_PER_NODE);
    }
}

/// statvfs on a mounted volume: [bytes, inodes] as CSI VolumeUsage. A path
/// that is not there is NOT_FOUND (the spec's answer for a volume that is
/// gone), anything else INTERNAL.
fn volume_usage(path: &str) -> Result<Vec<proto::VolumeUsage>, Status> {
    let st = nix::sys::statvfs::statvfs(path).map_err(|e| match e {
        nix::errno::Errno::ENOENT => Status::not_found(format!("{path}: not there")),
        e => Status::internal(format!("statvfs {path}: {e}")),
    })?;
    let unit = st.fragment_size() as i64;
    let total = st.blocks() as i64 * unit;
    let free = st.blocks_free() as i64 * unit;
    let avail = st.blocks_available() as i64 * unit;
    let files = st.files() as i64;
    let files_free = st.files_free() as i64;
    Ok(vec![
        proto::VolumeUsage {
            available: avail,
            total,
            used: total - free,
            unit: proto::volume_usage::Unit::Bytes as i32,
        },
        proto::VolumeUsage {
            available: st.files_available() as i64,
            total: files,
            used: files - files_free,
            unit: proto::volume_usage::Unit::Inodes as i32,
        },
    ])
}

#[cfg(test)]
mod volume_stats_tests {
    use super::*;

    #[test]
    fn usage_of_a_real_directory() {
        let u = volume_usage("/").expect("statvfs /");
        assert_eq!(u.len(), 2);
        let bytes = &u[0];
        assert_eq!(bytes.unit, proto::volume_usage::Unit::Bytes as i32);
        assert!(bytes.total > 0 && bytes.used >= 0 && bytes.used <= bytes.total);
        assert!(bytes.available <= bytes.total);
    }

    #[test]
    fn a_missing_path_is_not_found() {
        let e = volume_usage("/no/such/abe/volume").unwrap_err();
        assert_eq!(e.code(), tonic::Code::NotFound);
    }
}

#[cfg(test)]
mod reserve_tests {
    /// `ext4_blocks_for` in scripts/common.sh: the same tail is left after
    /// ext4 when it is made and when it grows.
    fn blocks(size: u64, reserve: u64) -> u64 {
        let dir = env!("CARGO_MANIFEST_DIR");
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "XDEBBIE_URL=http://x source {dir}/scripts/common.sh 2>/dev/null; ext4_blocks_for {size} {reserve}"
            ))
            .output()
            .expect("bash");
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    #[test]
    fn reserve_left_after_the_filesystem() {
        let r = 64 << 20;
        // 1 GiB: 64 MiB left over
        assert_eq!(blocks(1 << 30, r), ((1u64 << 30) - r) / 4096);
        // grown to 2 GiB: still 64 MiB left over, the filesystem takes the rest
        assert_eq!(blocks(2 << 30, r), ((2u64 << 30) - r) / 4096);
        // under 8x the reserve: none
        assert_eq!(blocks(256 << 20, r), (256u64 << 20) / 4096);
        // reserve 0: the whole device
        assert_eq!(blocks(1 << 30, 0), (1u64 << 30) / 4096);
    }
}
