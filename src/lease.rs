//! Leader election for the controller's own background work (drained.rs),
//! so the Deployment can run more than one replica: only the replica that
//! holds the Lease detaches volumes. The provisioner and resizer sidecars
//! elect their own leaders (`--leader-election`); this Lease is separate.
//!
//! A coordination.k8s.io/v1 Lease, taken and renewed with resourceVersion
//! checks, so two replicas never both win. Like client-go, a Lease held by
//! another replica counts as expired once its record has not changed for
//! `leaseDurationSeconds` by *our* clock: the holder's renewTime is written
//! for people to read but never compared across machines.

use anyhow::Result;
use serde_json::{json, Value};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::k8s;

/// The Lease's name. Not the sidecars' (`abe-csi`,
/// `external-resizer-abe-csi`).
pub const NAME: &str = "abe-csi-controller";

/// What one round does with the Lease as it stands.
#[derive(Debug, PartialEq)]
pub enum Action {
    /// Nobody has it: create it, holding it.
    Create,
    /// We hold it: write a new renewTime.
    Renew,
    /// Free, or another holder stopped renewing: take it over.
    Take,
    /// Another replica holds it and keeps renewing: do nothing.
    Wait,
}

/// Pure, for tests. `holder` is spec.holderIdentity (None if there is no
/// Lease at all, Some("") if it was released); `stale` says its record has
/// not changed for its whole duration.
pub fn decide(exists: bool, holder: Option<&str>, me: &str, stale: bool) -> Action {
    match (exists, holder) {
        (false, _) => Action::Create,
        (true, Some(h)) if h == me => Action::Renew,
        (true, None) | (true, Some("")) => Action::Take,
        (true, Some(_)) if stale => Action::Take,
        _ => Action::Wait,
    }
}

/// RFC 3339 with microseconds, as a Lease's MicroTime fields want.
pub fn micro_time(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_micros()
    )
}

pub struct Lease {
    namespace: String,
    me: String,
    duration: Duration,
    /// The Lease's resourceVersion when we last saw it change, and when.
    seen: Option<(String, Instant)>,
}

impl Lease {
    /// `duration` is how long a holder that stops renewing keeps the Lease.
    pub fn new(namespace: String, me: String, duration: Duration) -> Self {
        Self {
            namespace,
            me,
            duration,
            seen: None,
        }
    }

    /// This pod's identity: POD_NAME (the Deployment sets it), else HOSTNAME,
    /// which is the pod's name too.
    pub fn identity() -> String {
        std::env::var("POD_NAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| format!("abe-csi-{}", std::process::id()))
    }

    fn path(&self) -> String {
        format!(
            "/apis/coordination.k8s.io/v1/namespaces/{}/leases/{NAME}",
            self.namespace
        )
    }

    fn spec(&self, now: &str, acquire: bool, transitions: i64) -> Value {
        let mut spec = json!({
            "holderIdentity": self.me,
            "leaseDurationSeconds": self.duration.as_secs(),
            "renewTime": now,
            "leaseTransitions": transitions,
        });
        if acquire {
            spec["acquireTime"] = json!(now);
        }
        spec
    }

    /// One round: take or renew the Lease if we can. True when this replica
    /// holds it afterwards. Any error (API down, a lost race) is false: the
    /// work waits rather than risk two replicas doing it.
    pub async fn hold(&mut self, kube: &k8s::Client) -> bool {
        match self.round(kube).await {
            Ok(held) => held,
            Err(e) => {
                tracing::warn!("lease {NAME}: {e:#}");
                false
            }
        }
    }

    async fn round(&mut self, kube: &k8s::Client) -> Result<bool> {
        let now = micro_time(SystemTime::now());
        let lease = kube.get_json_opt(&self.path()).await?;
        let (exists, holder, rv, transitions) = match &lease {
            None => (false, None, String::new(), 0),
            Some(l) => (
                true,
                l.pointer("/spec/holderIdentity").and_then(Value::as_str),
                l.pointer("/metadata/resourceVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                l.pointer("/spec/leaseTransitions")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ),
        };
        if self.seen.as_ref().map(|(v, _)| v) != Some(&rv) {
            self.seen = Some((rv.clone(), Instant::now()));
        }
        let stale = self
            .seen
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() >= self.duration);
        let action = decide(exists, holder, &self.me, stale);
        let body = match action {
            Action::Wait => return Ok(false),
            Action::Create => json!({
                "apiVersion": "coordination.k8s.io/v1",
                "kind": "Lease",
                "metadata": {"name": NAME, "namespace": self.namespace},
                "spec": self.spec(&now, true, 0),
            }),
            Action::Renew | Action::Take => {
                let mut l = lease.unwrap_or_default();
                let take = action == Action::Take;
                let acquired = l.pointer("/spec/acquireTime").cloned();
                // The resourceVersion stays: the API refuses the write (409)
                // if anyone changed the Lease since we read it.
                l["spec"] = self.spec(&now, take, transitions + i64::from(take));
                if let (false, Some(a)) = (take, acquired) {
                    l["spec"]["acquireTime"] = a;
                }
                l
            }
        };
        let ok = if action == Action::Create {
            let coll = self.path();
            let coll = coll.trim_end_matches(NAME).trim_end_matches('/');
            kube.post_json(coll, &body).await?
        } else {
            kube.put_json(&self.path(), &body).await?
        };
        if ok && action != Action::Renew {
            tracing::info!("lease {NAME}: {} is the leader now", self.me);
        }
        if !ok && action == Action::Renew {
            tracing::warn!("lease {NAME}: lost it to another replica");
        }
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions() {
        assert_eq!(decide(false, None, "a", false), Action::Create);
        assert_eq!(decide(true, Some("a"), "a", false), Action::Renew);
        assert_eq!(decide(true, Some("a"), "a", true), Action::Renew);
        assert_eq!(decide(true, Some(""), "a", false), Action::Take);
        assert_eq!(decide(true, None, "a", false), Action::Take);
        assert_eq!(decide(true, Some("b"), "a", false), Action::Wait);
        assert_eq!(decide(true, Some("b"), "a", true), Action::Take);
    }

    #[test]
    fn micro_times() {
        let t = |s: u64, us: u32| UNIX_EPOCH + Duration::new(s, us * 1000);
        assert_eq!(micro_time(t(0, 0)), "1970-01-01T00:00:00.000000Z");
        // 2026-12-02T06:39:43.197563Z
        assert_eq!(
            micro_time(t(1_796_193_583, 197_563)),
            "2026-12-02T06:39:43.197563Z"
        );
        // Leap day.
        assert_eq!(micro_time(t(951_782_400, 1)), "2000-02-29T00:00:00.000001Z");
    }
}
