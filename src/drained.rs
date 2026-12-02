//! Clean up after a node that has been drained: detach every abe volume
//! still attached to (or waiting to attach to) its VM.
//!
//! A pod that goes away before its disk arrives, or a node plugin that dies
//! mid-detach, can leave a volume plugged into (or queued for) a VM that no
//! longer uses it. Left there when the VM is retired, the NVMe connection on
//! the hub outlives the volume, and once the volume is deleted every LVM call
//! there hangs. So before a node is retired, the controller makes sure its
//! VM has nothing of ours left.
//!
//! Only a node that is cordoned *and* fully drained -- nothing on it but
//! DaemonSet pods, and no pod using a PersistentVolumeClaim -- and has stayed
//! that way for `ABE_DRAINED_GRACE` seconds (120), so a drain in progress or
//! a node being uncordoned is never raced. Off unless `ABE_DRAINED_CLEANUP=1`
//! (the controller's Deployment sets it; the node plugins do not). With more
//! than one controller replica, only the one holding the Lease
//! `abe-csi-controller` acts (lease.rs).

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::k8s;
use crate::lease::Lease;

const CONTROL_PLANE: [&str; 2] = [
    "node-role.kubernetes.io/control-plane",
    "node-role.kubernetes.io/master",
];

/// Nodes that are cordoned, fully drained and xdebbie VMs:
/// `(node name, VM uuid)`. Pure, for tests: `nodes` and `pods` are the
/// API's NodeList and PodList (all namespaces).
pub fn drained_nodes(nodes: &Value, pods: &Value) -> Vec<(String, String)> {
    let mut busy: HashMap<&str, bool> = HashMap::new();
    for p in pods["items"].as_array().into_iter().flatten() {
        let Some(node) = p.pointer("/spec/nodeName").and_then(Value::as_str) else {
            continue;
        };
        let phase = p
            .pointer("/status/phase")
            .and_then(Value::as_str)
            .unwrap_or("");
        if phase == "Succeeded" || phase == "Failed" {
            continue;
        }
        let daemon = p
            .pointer("/metadata/ownerReferences")
            .and_then(Value::as_array)
            .is_some_and(|o| o.iter().any(|r| r["kind"] == "DaemonSet"));
        let claims = p
            .pointer("/spec/volumes")
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|v| v.get("persistentVolumeClaim").is_some()));
        if !daemon || claims {
            busy.insert(node, true);
        }
    }
    let mut out = vec![];
    for n in nodes["items"].as_array().into_iter().flatten() {
        let name = n
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cordoned = n.pointer("/spec/unschedulable").and_then(Value::as_bool) == Some(true);
        let control = n
            .pointer("/metadata/labels")
            .and_then(Value::as_object)
            .is_some_and(|l| CONTROL_PLANE.iter().any(|k| l.contains_key(*k)));
        let vm = n
            .pointer("/spec/providerID")
            .and_then(Value::as_str)
            .and_then(|p| p.strip_prefix("xdebbie://"))
            .filter(|u| u.len() == 36);
        if let (true, false, Some(vm), false) = (cordoned, control, vm, busy.contains_key(name)) {
            if !name.is_empty() {
                out.push((name.to_string(), vm.to_lowercase()));
            }
        }
    }
    out
}

/// The ids of the volumes xdebbied has attached to, or is attaching to, `vm`.
/// `volumes` is xdebbied's GET /v1/volumes.
pub fn volumes_on(volumes: &Value, vm: &str) -> Vec<String> {
    volumes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| {
            let to = v["attach_to"].as_str().map(str::to_lowercase);
            let at = v
                .pointer("/attached/vm")
                .and_then(Value::as_str)
                .map(str::to_lowercase);
            to.as_deref() == Some(vm) || at.as_deref() == Some(vm)
        })
        .filter_map(|v| v["id"].as_str().map(String::from))
        .collect()
}

/// The annotation that asks the controller to detach a PV's volume from
/// whatever VM it is on (the aviary page's red disk icons set it), and the
/// one the controller answers in.
pub const DETACH_REQUEST: &str = "abe.csi/detach";
pub const DETACH_RESULT: &str = "abe.csi/detach-result";

/// What to do about one PV's detach request. Pure, for tests: `volumes` is
/// xdebbied's GET /v1/volumes, `nodes` and `pods` the API's lists.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Nothing holds it: say so and drop the request.
    NotAttached,
    /// A pod on the VM's node still uses its claim: refuse, and say which.
    InUse(String),
    /// Detach the volume `id` from the VM of `node`.
    Detach { id: String, node: String },
}

pub fn detach_verdict(pv: &Value, volumes: &Value, nodes: &Value, pods: &Value) -> Verdict {
    let Some(id) = k8s::volume_handle(pv) else {
        return Verdict::NotAttached;
    };
    let vol = volumes
        .as_array()
        .into_iter()
        .flatten()
        .find(|v| v["id"].as_str() == Some(id));
    let vm = vol.and_then(|v| {
        v.pointer("/attached/vm")
            .and_then(Value::as_str)
            .or_else(|| v["attach_to"].as_str())
            .map(str::to_lowercase)
    });
    let Some(vm) = vm else {
        return Verdict::NotAttached;
    };
    let node = nodes["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|n| {
            n.pointer("/spec/providerID")
                .and_then(Value::as_str)
                .and_then(|p| p.strip_prefix("xdebbie://"))
                .map(str::to_lowercase)
                .as_deref()
                == Some(vm.as_str())
        })
        .and_then(|n| n.pointer("/metadata/name").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    // Its claim, if it still has one: a live pod with it, on that node, keeps it.
    let claim = (
        pv.pointer("/spec/claimRef/namespace")
            .and_then(Value::as_str),
        pv.pointer("/spec/claimRef/name").and_then(Value::as_str),
    );
    if let (Some(ns), Some(name)) = claim {
        for p in pods["items"].as_array().into_iter().flatten() {
            let here = p.pointer("/spec/nodeName").and_then(Value::as_str) == Some(node.as_str());
            let live = !matches!(
                p.pointer("/status/phase").and_then(Value::as_str),
                Some("Succeeded") | Some("Failed")
            );
            let uses = p.pointer("/metadata/namespace").and_then(Value::as_str) == Some(ns)
                && p.pointer("/spec/volumes")
                    .and_then(Value::as_array)
                    .is_some_and(|v| {
                        v.iter().any(|v| {
                            v.pointer("/persistentVolumeClaim/claimName")
                                .and_then(Value::as_str)
                                == Some(name)
                        })
                    });
            if here && live && uses {
                let pn = p
                    .pointer("/metadata/name")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                return Verdict::InUse(format!("{ns}/{pn}"));
            }
        }
    }
    Verdict::Detach {
        id: id.to_string(),
        node,
    }
}

/// xdebbied's API, as the controller's scripts reach it (XDEBBIE_URL,
/// XDEBBIE_TOKEN, XDEBBIE_CA: a PEM or the path of one).
struct Xdebbied {
    url: String,
    token: String,
    http: reqwest::Client,
}

impl Xdebbied {
    fn from_env() -> Result<Self> {
        let url = std::env::var("XDEBBIE_URL").context("XDEBBIE_URL not set")?;
        let token = std::env::var("XDEBBIE_TOKEN").unwrap_or_default();
        let mut b = reqwest::Client::builder().timeout(Duration::from_secs(30));
        if let Ok(ca) = std::env::var("XDEBBIE_CA") {
            let pem = if ca.starts_with("-----BEGIN") {
                ca.into_bytes()
            } else {
                std::fs::read(&ca).with_context(|| format!("reading XDEBBIE_CA {ca}"))?
            };
            b = b.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        Ok(Self {
            url: url.trim_end_matches('/').to_string(),
            token,
            http: b.build()?,
        })
    }

    fn req(&self, m: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(m, format!("{}/v1{path}", self.url));
        if self.token.is_empty() {
            r
        } else {
            r.bearer_auth(&self.token)
        }
    }

    async fn volumes(&self) -> Result<Value> {
        let r = self.req(reqwest::Method::GET, "/volumes").send().await?;
        let s = r.status();
        if !s.is_success() {
            return Err(anyhow!(
                "GET /v1/volumes: {s} {}",
                r.text().await.unwrap_or_default()
            ));
        }
        Ok(r.json().await?)
    }

    async fn detach(&self, id: &str) -> Result<()> {
        let r = self
            .req(reqwest::Method::POST, &format!("/volumes/{id}/detach"))
            .send()
            .await?;
        let s = r.status();
        if !s.is_success() {
            return Err(anyhow!(
                "detach {id}: {s} {}",
                r.text().await.unwrap_or_default()
            ));
        }
        Ok(())
    }
}

/// Answer the PVs that carry a detach request: detach their volume unless a
/// pod on its VM's node still uses it, and say what was done.
async fn requests(kube: &k8s::Client, xd: &Xdebbied, nodes: &Value, pods: &Value) {
    let pvs = match kube.get_json("/api/v1/persistentvolumes").await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("detach requests: listing PVs: {e:#}");
            return;
        }
    };
    let asked: Vec<&Value> = pvs["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|pv| {
            pv.pointer("/spec/csi/driver").and_then(Value::as_str)
                == Some(crate::identity::DRIVER_NAME)
                && pv
                    .pointer("/metadata/annotations")
                    .and_then(Value::as_object)
                    .is_some_and(|a| a.contains_key(DETACH_REQUEST))
        })
        .collect();
    if asked.is_empty() {
        return;
    }
    let volumes = match xd.volumes().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("detach requests: {e:#}");
            return;
        }
    };
    for pv in asked {
        let name = pv
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let by = pv
            .pointer(&format!(
                "/metadata/annotations/{}",
                DETACH_REQUEST.replace('/', "~1")
            ))
            .and_then(Value::as_str)
            .unwrap_or("");
        let result = match detach_verdict(pv, &volumes, nodes, pods) {
            Verdict::NotAttached => "not attached: nothing to do".to_string(),
            Verdict::InUse(pod) => format!("refused: {pod} uses it"),
            Verdict::Detach { id, node } => match xd.detach(&id).await {
                Ok(()) => {
                    tracing::info!("detach request ({by}): detached {id} ({name}) from {node}");
                    format!("detached from {node}")
                }
                Err(e) => {
                    tracing::warn!("detach request ({by}): {name}: {e:#}");
                    continue; // asked again next tick
                }
            },
        };
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let body = serde_json::json!({ "metadata": { "annotations": {
            DETACH_REQUEST: Value::Null,
            DETACH_RESULT: format!("{result} (asked by {by}; at {at})"),
        }}});
        if let Err(e) = kube.merge_patch_pv(name, &body).await {
            tracing::warn!("detach requests: answering on {name}: {e:#}");
        }
    }
}

fn secs(var: &str, default: u64) -> Duration {
    Duration::from_secs(
        std::env::var(var)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(default),
    )
}

/// Run for ever: every `ABE_DRAINED_INTERVAL` seconds (30), detach what is
/// left on VMs of nodes that have been cordoned and drained for the grace.
pub async fn run() {
    let (every, grace) = (
        secs("ABE_DRAINED_INTERVAL", 30),
        secs("ABE_DRAINED_GRACE", 120),
    );
    let (kube, xd) = match (k8s::Client::in_cluster(), Xdebbied::from_env()) {
        (Ok(k), Ok(x)) => (k, x),
        (Err(e), _) | (_, Err(e)) => {
            tracing::error!("drained-node cleanup off: {e:#}");
            return;
        }
    };
    // With several controller replicas only the Lease holder acts. A holder
    // that stops renewing loses it after three rounds (at least 15 s).
    let mut lease = Lease::new(
        k8s::Client::namespace(),
        Lease::identity(),
        (every * 3).max(Duration::from_secs(15)),
    );
    tracing::info!(
        "drained-node cleanup on: every {every:?}, after {grace:?} cordoned and drained, while this replica holds lease {}",
        crate::lease::NAME
    );
    let mut since: HashMap<String, Instant> = HashMap::new();
    let mut tick = tokio::time::interval(every);
    loop {
        tick.tick().await;
        if !lease.hold(&kube).await {
            // A new leader starts its grace periods afresh.
            since.clear();
            continue;
        }
        let (nodes, pods) = match (
            kube.get_json("/api/v1/nodes").await,
            kube.get_json("/api/v1/pods").await,
        ) {
            (Ok(n), Ok(p)) => (n, p),
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!("drained-node cleanup: listing nodes and pods: {e:#}");
                continue;
            }
        };
        requests(&kube, &xd, &nodes, &pods).await;
        let now = drained_nodes(&nodes, &pods);
        since.retain(|n, _| now.iter().any(|(m, _)| m == n));
        let ripe: Vec<_> = now
            .into_iter()
            .filter(|(n, _)| {
                since
                    .entry(n.clone())
                    .or_insert_with(Instant::now)
                    .elapsed()
                    >= grace
            })
            .collect();
        if ripe.is_empty() {
            continue;
        }
        let volumes = match xd.volumes().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("drained-node cleanup: {e:#}");
                continue;
            }
        };
        for (node, vm) in ripe {
            for id in volumes_on(&volumes, &vm) {
                match xd.detach(&id).await {
                    Ok(()) => tracing::info!("drained-node cleanup: {node} is cordoned and drained: detached {id} from its VM {vm}"),
                    Err(e) => tracing::warn!("drained-node cleanup: {node}: {e:#}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VM: &str = "2c27812d-2b84-4069-9cd2-03de912ef656";

    fn node(name: &str, cordoned: bool, vm: &str, control: bool) -> Value {
        let mut labels = serde_json::Map::new();
        if control {
            labels.insert("node-role.kubernetes.io/control-plane".into(), json!(""));
        }
        json!({"metadata": {"name": name, "labels": labels},
               "spec": {"unschedulable": cordoned, "providerID": format!("xdebbie://{vm}")}})
    }

    fn pod(node: &str, kind: &str, pvc: bool, phase: &str) -> Value {
        let vols = if pvc {
            json!([{"name": "d", "persistentVolumeClaim": {"claimName": "c"}}])
        } else {
            json!([])
        };
        json!({"metadata": {"ownerReferences": [{"kind": kind}]},
               "spec": {"nodeName": node, "volumes": vols}, "status": {"phase": phase}})
    }

    #[test]
    fn only_cordoned_fully_drained_workers() {
        let nodes = json!({"items": [
            node("drained", true, VM, false),
            node("uncordoned", false, "11111111-1111-1111-1111-111111111111", false),
            node("busy", true, "22222222-2222-2222-2222-222222222222", false),
            node("pvc-daemon", true, "33333333-3333-3333-3333-333333333333", false),
            node("control", true, "44444444-4444-4444-4444-444444444444", true),
            node("finished", true, "55555555-5555-5555-5555-555555555555", false),
        ]});
        let pods = json!({"items": [
            pod("drained", "DaemonSet", false, "Running"),
            pod("uncordoned", "DaemonSet", false, "Running"),
            pod("busy", "ReplicaSet", false, "Running"),
            pod("pvc-daemon", "DaemonSet", true, "Running"),
            pod("finished", "Job", true, "Succeeded"),
        ]});
        let got: Vec<_> = drained_nodes(&nodes, &pods)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(got, vec!["drained", "finished"]);
    }

    #[test]
    fn vm_comes_from_the_provider_id() {
        let nodes = json!({"items": [node("n", true, &VM.to_uppercase(), false)]});
        assert_eq!(
            drained_nodes(&nodes, &json!({"items": []})),
            vec![("n".into(), VM.into())]
        );
        let other = json!({"items": [{"metadata": {"name": "x"},
                                      "spec": {"unschedulable": true, "providerID": "aws:///i-1"}}]});
        assert!(drained_nodes(&other, &json!({"items": []})).is_empty());
    }

    fn pv(handle: &str, claim: Option<(&str, &str)>) -> Value {
        let mut v = json!({"metadata": {"name": "pv-x", "annotations": {DETACH_REQUEST: "bmath"}},
                           "spec": {"csi": {"driver": "abe.csi", "volumeHandle": handle}}});
        if let Some((ns, n)) = claim {
            v["spec"]["claimRef"] = json!({"namespace": ns, "name": n});
        }
        v
    }

    #[test]
    fn a_detach_request_detaches_only_what_no_pod_there_uses() {
        let nodes = json!({"items": [node("w1", false, VM, false)]});
        let vols = json!([{"id": "v1", "attached": {"vm": VM, "host": "h", "target": "sdb"}}, {"id": "free"}]);
        let using = json!({"items": [{"metadata": {"name": "db-0", "namespace": "app"},
            "spec": {"nodeName": "w1", "volumes": [{"name": "d", "persistentVolumeClaim": {"claimName": "data"}}]},
            "status": {"phase": "Running"}}]});
        let none = json!({"items": []});
        assert_eq!(
            detach_verdict(&pv("v1", Some(("app", "data"))), &vols, &nodes, &using),
            Verdict::InUse("app/db-0".into())
        );
        assert_eq!(
            detach_verdict(&pv("v1", Some(("app", "data"))), &vols, &nodes, &none),
            Verdict::Detach {
                id: "v1".into(),
                node: "w1".into()
            }
        );
        assert_eq!(
            detach_verdict(&pv("v1", None), &vols, &nodes, &using),
            Verdict::Detach {
                id: "v1".into(),
                node: "w1".into()
            }
        );
        assert_eq!(
            detach_verdict(&pv("free", None), &vols, &nodes, &none),
            Verdict::NotAttached
        );
        assert_eq!(
            detach_verdict(&pv("gone", None), &vols, &nodes, &none),
            Verdict::NotAttached
        );
        let pending = json!([{"id": "v1", "attach_to": VM}]);
        assert_eq!(
            detach_verdict(&pv("v1", None), &pending, &nodes, &none),
            Verdict::Detach {
                id: "v1".into(),
                node: "w1".into()
            }
        );
    }

    #[test]
    fn attached_and_pending_volumes_both_count() {
        let vols = json!([
            {"id": "a", "attached": {"vm": VM, "host": "h", "target": "sdb"}},
            {"id": "p", "attach_to": VM},
            {"id": "elsewhere", "attached": {"vm": "99999999-9999-9999-9999-999999999999"}},
            {"id": "free"}
        ]);
        assert_eq!(volumes_on(&vols, VM), vec!["a", "p"]);
    }
}
