// tonic::Status is the gRPC error type; every CSI handler returns it as Err.
#![allow(clippy::result_large_err)]

use std::path::Path;
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;

mod csi {
    // generated from the upstream CSI spec; its doc comments are not ours to fix
    #![allow(clippy::doc_overindented_list_items, clippy::doc_lazy_continuation)]
    tonic::include_proto!("csi.v1");
}
mod controller;
mod drained;
mod exec;
mod identity;
mod k8s;
mod lease;
mod netlat;
mod node;

use controller::ControllerService;
use identity::IdentityService;
use node::NodeService;

/// Socket path from `--endpoint=unix:///path` or `$CSI_ENDPOINT`, defaulting
/// to the path the manifests mount.
fn socket_path() -> String {
    let from_arg = std::env::args()
        .skip(1)
        .find_map(|a| a.strip_prefix("--endpoint=").map(str::to_string));
    let raw = from_arg
        .or_else(|| std::env::var("CSI_ENDPOINT").ok())
        .unwrap_or_else(|| "unix:///csi/csi.sock".into());
    raw.strip_prefix("unix://")
        .map(|p| {
            if p.starts_with('/') {
                p.to_string()
            } else {
                format!("/{}", p)
            }
        })
        .unwrap_or(raw)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let socket_path = socket_path();
    if Path::new(&socket_path).exists() {
        std::fs::remove_file(&socket_path)?;
    }
    if let Some(dir) = Path::new(&socket_path).parent() {
        std::fs::create_dir_all(dir)?;
    }

    let uds = UnixListener::bind(&socket_path)?;
    tracing::info!(
        "abe-csi {} ({}) listening on {}",
        env!("CARGO_PKG_VERSION"),
        identity::DRIVER_NAME,
        socket_path
    );

    // The node plugin applies abe's IOPS ceilings to its disks every
    // ABE_QOS_INTERVAL seconds (5): abe recomputes them from live load
    // (scripts/abe-shape). Only where ABE_SHAPE=1 (node.yaml), not in the
    // controller.
    if std::env::var("ABE_SHAPE").is_ok_and(|v| v == "1") {
        tokio::spawn(async {
            let secs = std::env::var("ABE_QOS_INTERVAL")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(5);
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(secs));
            loop {
                tick.tick().await;
                let r = tokio::task::spawn_blocking(|| exec::run("abe-shape", &[])).await;
                if let Ok(Err(e)) = r {
                    tracing::warn!("abe-shape: {}", e.message());
                }
            }
        });
    }

    // The controller detaches what is left on the VMs of cordoned, drained
    // nodes (drained.rs). Only where ABE_DRAINED_CLEANUP=1: the controller's
    // Deployment, not the node plugins.
    if std::env::var("ABE_DRAINED_CLEANUP").is_ok_and(|v| v == "1") {
        tokio::spawn(drained::run());
    }

    // The node plugin keeps each mounted volume's PV told how far, in network
    // round trips, its storage host is (netlat.rs). Only where ABE_NET_RTT=1
    // (node.yaml); this picks up the volumes already mounted at start.
    let node = NodeService::default();
    if netlat::enabled() {
        netlat::watch_mounted(node.node_id());
    }

    Server::builder()
        .add_service(csi::identity_server::IdentityServer::new(
            IdentityService::default(),
        ))
        .add_service(csi::controller_server::ControllerServer::new(
            ControllerService,
        ))
        .add_service(csi::node_server::NodeServer::new(node))
        .serve_with_incoming(UnixListenerStream::new(uds))
        .await?;

    Ok(())
}
