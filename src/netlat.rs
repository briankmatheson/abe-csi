//! Network latency from this node to the storage host behind a volume,
//! written on the volume's PV beside -- and apart from -- the disk's own
//! latency.
//!
//! Two different numbers, never to be mixed up:
//!
//! * `abe.csi/write-lat-us` (and the other `write-*` / `fio-*` keys, written
//!   by the controller when the volume is made) is the DISK: ABE runs fio on
//!   its own host against the new logical volume, before any network is
//!   involved (`abe/src/main.rs`, `characterize`). `abe.csi/fio-where` says so
//!   on the PV.
//! * `abe.csi/net-rtt-*` (written here, by the node plugin on the node that
//!   uses the volume) is the NETWORK to the storage host: TCP round trips
//!   from this node to the host that serves the volume's data.
//!
//! What the node can measure, and why this. A volume's data does not leave
//! this VM over its own network: xdebbied connects the hypervisor host to the
//! volume's NVMe/TCP target (`traddr`:`port`) and hands the guest a virtio
//! disk. The guest cannot time the host's NVMe/TCP hop directly. What it can
//! time is a round trip from itself to that same storage host (`traddr`),
//! which is the host's hop plus the short guest-to-host bridge hop (tens of
//! microseconds on a local virtio-net bridge): an honest upper bound for the
//! network part of every I/O, measured from where the I/O starts.
//!
//! How. `samples` TCP connects to `traddr`, timed from SYN to the answer.
//! The port is the ABE API's (from the volume's `server` URL), not the
//! NVMe/TCP port: a connect that sends no NVMe ICReq makes the target log an
//! error on the storage host for every sample, while the API's TLS listener
//! just sees a connection closed. A refused connect (RST) is a full round
//! trip as well and counts; only a timeout does not. Median, 99th percentile
//! and minimum are kept.
//!
//! When. Once a volume is mounted for a pod, then every
//! `ABE_NET_RTT_INTERVAL` seconds (600, jittered +-20%) while it stays
//! mounted, and again for the volumes already mounted when the node plugin
//! starts. Measurements to the same target are shared for a minute. The PV is
//! patched only when the numbers moved (median by >25% and >50 us, or the
//! 99th percentile by >50% and >200 us) or the last write is 6 hours old:
//! at most one PATCH per volume per interval, usually far fewer.
//! Only where `ABE_NET_RTT=1` (node.yaml); the node's ServiceAccount needs
//! `patch` on persistentvolumes (k8s/rbac.yaml, abe-csi-node-role).

use crate::exec;
use crate::identity::DRIVER_NAME;
use crate::k8s;
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Where kubelet keeps each pod's CSI volumes (mounted into the node plugin,
/// node.yaml `mountpoint-dir`): `<pod uid>/volumes/kubernetes.io~csi/<pv>/`
/// holds `vol_data.json` (driver name, volume handle) and the `mount`.
const PODS_DIR: &str = "/var/lib/kubelet/pods";

pub const DEFAULT_SAMPLES: usize = 20;
pub const DEFAULT_INTERVAL_SECS: u64 = 600;
const GAP: Duration = Duration::from_millis(50);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// A measurement to one target is reused by other volumes this long.
const SHARE_FOR: Duration = Duration::from_secs(60);
/// Written again after this long even when nothing moved, so the time on
/// the PV says the numbers are still current.
const REWRITE_AFTER: Duration = Duration::from_secs(6 * 3600);

/// Is the measuring switched on (node plugin only)?
pub fn enabled() -> bool {
    std::env::var("ABE_NET_RTT").is_ok_and(|v| v == "1")
}

fn interval() -> Duration {
    Duration::from_secs(
        std::env::var("ABE_NET_RTT_INTERVAL")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_INTERVAL_SECS),
    )
}

fn samples() -> usize {
    std::env::var("ABE_NET_RTT_SAMPLES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| (1..=1000).contains(v))
        .unwrap_or(DEFAULT_SAMPLES)
}

/// The parts of xdebbied's volume record we use (`abe-volume-info`).
#[derive(Clone, Debug, serde::Deserialize, PartialEq)]
pub struct VolumeInfo {
    /// What the volume was made for: the PV's name.
    #[serde(default)]
    pub name: String,
    /// The ABE API that owns it, e.g. `https://10.22.0.1:2`.
    #[serde(default)]
    pub server: String,
    /// The storage host serving its data (NVMe/TCP).
    pub traddr: String,
}

/// Where to time round trips to: the storage host (`traddr`) on the ABE
/// API's port (from `server`; 443 when it names none). `None` when `traddr`
/// is not an IP address (we never resolve names: that would time DNS too).
pub fn target(info: &VolumeInfo) -> Option<SocketAddr> {
    let ip: IpAddr = info
        .traddr
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()?;
    Some(SocketAddr::new(ip, api_port(&info.server)))
}

/// The port of an `https://host:port[/...]` URL; 443 without one.
fn api_port(server: &str) -> u16 {
    let rest = server.split_once("://").map(|(_, r)| r).unwrap_or(server);
    let hostport = rest.split('/').next().unwrap_or("");
    // [v6]:port or host:port
    let port = match hostport.rsplit_once("]:") {
        Some((_, p)) => Some(p),
        None if !hostport.starts_with('[') && hostport.matches(':').count() == 1 => {
            hostport.rsplit_once(':').map(|(_, p)| p)
        }
        None => None,
    };
    port.and_then(|p| p.parse().ok()).unwrap_or(443)
}

/// Round-trip times to one target, microseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Rtt {
    pub p50_us: u64,
    pub p99_us: u64,
    pub min_us: u64,
    /// round trips that answered (of those tried)
    pub samples: usize,
    pub target: SocketAddr,
}

/// Median, 99th percentile (nearest rank) and minimum of the answered round
/// trips; `None` when none answered.
pub fn stats(mut us: Vec<u64>, target: SocketAddr) -> Option<Rtt> {
    if us.is_empty() {
        return None;
    }
    us.sort_unstable();
    let rank = |p: f64| us[((p * us.len() as f64).ceil() as usize).clamp(1, us.len()) - 1];
    Some(Rtt {
        p50_us: rank(0.50),
        p99_us: rank(0.99),
        min_us: us[0],
        samples: us.len(),
        target,
    })
}

/// `n` timed TCP connects to `target`, `GAP` apart. A connect that is
/// refused is a round trip too; one that times out or fails otherwise is
/// left out.
pub async fn measure(target: SocketAddr, n: usize) -> Option<Rtt> {
    let mut us = Vec::with_capacity(n);
    for i in 0..n {
        if i > 0 {
            tokio::time::sleep(GAP).await;
        }
        let t0 = Instant::now();
        let r = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(target)).await;
        let took = t0.elapsed().as_micros() as u64;
        match r {
            Ok(Ok(_stream)) => us.push(took), // dropped at once: FIN, nothing sent
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => us.push(took),
            Ok(Err(e)) => tracing::debug!("net rtt {target}: {e}"),
            Err(_) => tracing::debug!("net rtt {target}: no answer in {CONNECT_TIMEOUT:?}"),
        }
    }
    stats(us, target)
}

/// The annotations for one measurement (keys under the driver name).
pub fn annotations(r: &Rtt, node: &str, at: SystemTime) -> BTreeMap<String, String> {
    let k = |s: &str| format!("{}/{}", DRIVER_NAME, s);
    BTreeMap::from([
        // median TCP round trip, node -> storage host, microseconds
        (k("net-rtt-p50-us"), r.p50_us.to_string()),
        // 99th percentile of the same round trips
        (k("net-rtt-p99-us"), r.p99_us.to_string()),
        // fastest round trip: the path with nothing queued on it
        (k("net-rtt-min-us"), r.min_us.to_string()),
        // round trips that answered
        (k("net-rtt-samples"), r.samples.to_string()),
        // what was timed: the storage host and the ABE API port on it
        (k("net-rtt-target"), r.target.to_string()),
        // the node they were timed from (the one using the volume)
        (k("net-rtt-from"), node.to_string()),
        // when, UTC
        (k("net-rtt-at"), rfc3339(at)),
    ])
}

/// Worth a PATCH? The first time; when the median moved by more than 25%
/// and 50 us, or the 99th percentile by more than 50% and 200 us; or when
/// the last write is `REWRITE_AFTER` old.
pub fn worth_writing(last: Option<(&Rtt, Duration)>, new: &Rtt) -> bool {
    let Some((old, age)) = last else { return true };
    let moved = |a: u64, b: u64, frac: f64, floor: u64| {
        let d = a.abs_diff(b);
        d > floor && (d as f64) > frac * (a.max(1) as f64)
    };
    age >= REWRITE_AFTER
        || old.target != new.target
        || moved(old.p50_us, new.p50_us, 0.25, 50)
        || moved(old.p99_us, new.p99_us, 0.50, 200)
}

/// `SystemTime` as `2026-11-24T13:05:09Z`.
pub fn rfc3339(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // civil from days (Howard Hinnant's algorithm), days since 1970-01-01
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// --- the per-volume loops ---------------------------------------------------

struct State {
    /// volume id -> its loop
    loops: HashMap<String, tokio::task::JoinHandle<()>>,
    /// target -> (when, measurement), shared between volumes
    recent: HashMap<SocketAddr, (Instant, Rtt)>,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(State {
            loops: HashMap::new(),
            recent: HashMap::new(),
        })
    })
}

/// A volume was mounted for a pod: keep its PV's network numbers current
/// (one loop per volume, however many pods use it).
pub fn watch(volume_id: &str, node: &str) {
    if !enabled() {
        return;
    }
    let mut s = state().lock().unwrap();
    if s.loops.get(volume_id).is_some_and(|h| !h.is_finished()) {
        return;
    }
    let (id, node) = (volume_id.to_string(), node.to_string());
    let h = tokio::spawn(run(id.clone(), node));
    s.loops.insert(id, h);
}

/// The volume is no longer mounted here: stop measuring for it. (A volume
/// mounted for two pods stops when the first goes; the other pod's next
/// mount, or a plugin restart, picks it up again. Numbers already on the PV
/// stay.)
pub fn unwatch(volume_id: &str) {
    if let Some(h) = state().lock().unwrap().loops.remove(volume_id) {
        h.abort();
    }
}

/// At start: every abe volume already mounted on this node (kubelet's
/// `vol_data.json` beside each CSI mount names the driver and the volume).
pub fn watch_mounted(node: &str) {
    if !enabled() {
        return;
    }
    for id in mounted_volume_ids(Path::new(PODS_DIR)) {
        watch(&id, node);
    }
}

/// The abe volume ids under a kubelet pods directory.
pub fn mounted_volume_ids(pods: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(pod_dirs) = std::fs::read_dir(pods) else {
        return out;
    };
    for pod in pod_dirs.flatten() {
        let csi = pod.path().join("volumes").join("kubernetes.io~csi");
        let Ok(vols) = std::fs::read_dir(&csi) else {
            continue;
        };
        for v in vols.flatten() {
            let Ok(text) = std::fs::read_to_string(v.path().join("vol_data.json")) else {
                continue;
            };
            let Ok(j) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if j.get("driverName").and_then(|d| d.as_str()) != Some(DRIVER_NAME) {
                continue;
            }
            if let Some(h) = j.get("volumeHandle").and_then(|d| d.as_str()) {
                if !h.is_empty() && !out.iter().any(|x| x == h) {
                    out.push(h.to_string());
                }
            }
        }
    }
    out.sort();
    out
}

/// A small jitter, +-20% of `d`, from the volume id and the clock.
fn jittered(d: Duration, seed: &str) -> Duration {
    let mut h: u64 = 1469598103934665603;
    for b in seed.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(1099511628211);
    }
    h ^= SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.subsec_nanos() as u64)
        .unwrap_or(0);
    let f = 0.8 + (h % 4001) as f64 / 10_000.0; // 0.8 .. 1.2
    d.mul_f64(f)
}

async fn run(volume_id: String, node: String) {
    // let the mount finish and settle before the first round trips
    tokio::time::sleep(jittered(Duration::from_secs(10), &volume_id)).await;
    let client = match k8s::Client::in_cluster() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("net rtt {volume_id}: no API client, not measuring: {e}");
            return;
        }
    };
    let mut last: Option<(Rtt, Instant)> = None;
    loop {
        if let Err(e) = once(&client, &volume_id, &node, &mut last).await {
            tracing::warn!("net rtt {volume_id}: {e}");
        }
        tokio::time::sleep(jittered(interval(), &volume_id)).await;
    }
}

async fn once(
    client: &k8s::Client,
    volume_id: &str,
    node: &str,
    last: &mut Option<(Rtt, Instant)>,
) -> anyhow::Result<()> {
    let id = volume_id.to_string();
    let raw = tokio::task::spawn_blocking(move || exec::run("abe-volume-info", &[id]))
        .await?
        .map_err(|e| anyhow::anyhow!("abe-volume-info: {}", e.message()))?;
    let info: VolumeInfo = serde_json::from_str(&raw)?;
    if info.name.is_empty() {
        anyhow::bail!("xdebbied has no name (PV) for it");
    }
    let target = target(&info)
        .ok_or_else(|| anyhow::anyhow!("traddr {:?} is not an IP address", info.traddr))?;

    let shared = {
        let s = state().lock().unwrap();
        s.recent
            .get(&target)
            .filter(|(at, _)| at.elapsed() < SHARE_FOR)
            .map(|(_, r)| r.clone())
    };
    let rtt = match shared {
        Some(r) => r,
        None => {
            let r = measure(target, samples())
                .await
                .ok_or_else(|| anyhow::anyhow!("no round trip to {target} answered"))?;
            state()
                .lock()
                .unwrap()
                .recent
                .insert(target, (Instant::now(), r.clone()));
            r
        }
    };
    if !worth_writing(last.as_ref().map(|(r, at)| (r, at.elapsed())), &rtt) {
        return Ok(());
    }
    client
        .annotate_pv(&info.name, &annotations(&rtt, node, SystemTime::now()))
        .await?;
    tracing::info!(
        "net rtt {volume_id} (pv/{}): p50 {} us, p99 {} us, min {} us to {target} ({} samples)",
        info.name,
        rtt.p50_us,
        rtt.p99_us,
        rtt.min_us,
        rtt.samples
    );
    *last = Some((rtt, Instant::now()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(server: &str, traddr: &str) -> VolumeInfo {
        VolumeInfo {
            name: "pvc-1".into(),
            server: server.into(),
            traddr: traddr.into(),
        }
    }

    #[test]
    fn target_is_the_storage_host_on_the_api_port() {
        assert_eq!(
            target(&info("https://10.22.0.1:2", "10.22.0.1")),
            Some("10.22.0.1:2".parse().unwrap())
        );
        assert_eq!(
            target(&info("https://10.22.1.1", "10.22.1.1")),
            Some("10.22.1.1:443".parse().unwrap())
        );
        assert_eq!(
            target(&info("https://[fd00::1]:8443/v1", "[fd00::1]")),
            Some("[fd00::1]:8443".parse().unwrap())
        );
        // a name is never resolved (that would time DNS too)
        assert_eq!(target(&info("https://abe:2", "abe.mesh")), None);
    }

    #[test]
    fn stats_nearest_rank() {
        let t: SocketAddr = "10.22.0.1:2".parse().unwrap();
        let r = stats((1..=100).rev().collect(), t).unwrap();
        assert_eq!((r.p50_us, r.p99_us, r.min_us, r.samples), (50, 99, 1, 100));
        let r = stats(vec![300], t).unwrap();
        assert_eq!((r.p50_us, r.p99_us, r.min_us), (300, 300, 300));
        assert!(stats(vec![], t).is_none());
    }

    #[test]
    fn annotations_are_net_and_apart_from_the_disk_ones() {
        let r = Rtt {
            p50_us: 182,
            p99_us: 611,
            min_us: 141,
            samples: 20,
            target: "10.22.0.1:2".parse().unwrap(),
        };
        let a = annotations(
            &r,
            "w10-md-snhps-4g5zr",
            UNIX_EPOCH + Duration::from_secs(1_795_525_509),
        );
        assert_eq!(a["abe.csi/net-rtt-p50-us"], "182");
        assert_eq!(a["abe.csi/net-rtt-p99-us"], "611");
        assert_eq!(a["abe.csi/net-rtt-min-us"], "141");
        assert_eq!(a["abe.csi/net-rtt-samples"], "20");
        assert_eq!(a["abe.csi/net-rtt-target"], "10.22.0.1:2");
        assert_eq!(a["abe.csi/net-rtt-from"], "w10-md-snhps-4g5zr");
        assert_eq!(a["abe.csi/net-rtt-at"], "2026-11-24T13:05:09Z");
        assert!(a.keys().all(|k| k.starts_with("abe.csi/net-rtt-")));
    }

    #[test]
    fn rfc3339_known_dates() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_798_761_599)),
            "2026-12-31T23:59:59Z"
        );
    }

    #[test]
    fn writes_only_when_it_moved_or_is_old() {
        let t: SocketAddr = "10.22.0.1:2".parse().unwrap();
        let r = |p50, p99| Rtt {
            p50_us: p50,
            p99_us: p99,
            min_us: 100,
            samples: 20,
            target: t,
        };
        let fresh = Duration::from_secs(600);
        assert!(worth_writing(None, &r(180, 600)));
        assert!(!worth_writing(Some((&r(180, 600), fresh)), &r(200, 700)));
        assert!(worth_writing(Some((&r(180, 600), fresh)), &r(300, 600))); // median +67%
        assert!(!worth_writing(Some((&r(100, 600), fresh)), &r(140, 600))); // +40% but only 40 us
        assert!(worth_writing(Some((&r(180, 600), fresh)), &r(180, 1200))); // p99 doubled
        assert!(worth_writing(
            Some((&r(180, 600), REWRITE_AFTER)),
            &r(180, 600)
        ));
        let other: SocketAddr = "10.22.1.1:443".parse().unwrap();
        assert!(worth_writing(
            Some((&r(180, 600), fresh)),
            &Rtt {
                target: other,
                ..r(180, 600)
            }
        ));
    }

    #[test]
    fn mounted_abe_volumes_from_kubelet_dirs() {
        let d = std::env::temp_dir().join(format!("abe-netlat-{}", std::process::id()));
        let mk = |pod: &str, pv: &str, driver: &str, handle: &str| {
            let p = d.join(pod).join("volumes/kubernetes.io~csi").join(pv);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("vol_data.json"),
                format!(r#"{{"driverName":"{driver}","volumeHandle":"{handle}"}}"#),
            )
            .unwrap();
        };
        mk("pod-a", "pvc-1", "abe.csi", "aaaa");
        mk("pod-b", "pvc-1", "abe.csi", "aaaa"); // same volume, second pod
        mk("pod-b", "pvc-2", "abe.csi", "bbbb");
        mk("pod-c", "pvc-3", "other.csi", "cccc");
        std::fs::create_dir_all(d.join("pod-d")).unwrap(); // no CSI volumes
        assert_eq!(mounted_volume_ids(&d), vec!["aaaa", "bbbb"]);
        assert!(mounted_volume_ids(&d.join("missing")).is_empty());
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn measures_a_listener_and_a_refusal() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let _ = l.accept().await;
            }
        });
        let r = measure(open, 5).await.unwrap();
        assert_eq!(r.samples, 5);
        assert!(r.min_us <= r.p50_us && r.p50_us <= r.p99_us);
        // a closed port answers with a reset: still a round trip
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let r = measure(closed, 3).await.unwrap();
        assert_eq!(r.samples, 3);
    }
}
