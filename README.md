# abe-csi

CSI driver for [ABE](../abe) volumes, attached through
[xdebbied](../xdebbie) as hot-plugged virtio disks.

The Kubernetes nodes are xdebbie VMs. ABE lives on the hypervisors'
WireGuard underlay, where guests have no route (and no business) — so the
driver never speaks NVMe. It asks xdebbied, which creates the volume on ABE,
`nvme connect`s it on the VM's host and `virsh attach-device`s it as a
virtio disk whose serial is the volume id. Measured against an in-guest
NVMe/TCP initiator this was also the faster path (3× on sequential reads,
6× lower random-write p99), because the TCP session stays on the host.

```
PVC ──csi-provisioner──> CreateVolume ──> abe-create-volume ──POST /v1/volumes──> xdebbied ──GET /configure──> ABE
                                                                                               (lvcreate, fio, nvmet)
Pod ──kubelet──> NodePublishVolume(secrets) ──> abe-attach-and-mount
                                                  ├─ POST /v1/volumes/<id>/attach {vm: <our SMBIOS uuid>}
                                                  │     xdebbied: nvme connect on the host, hot-plug virtio
                                                  ├─ wait for /dev/disk/by-id/virtio-<id[:20]>
                                                  ├─ cryptsetup luksFormat/open   (if passphrase given)
                                                  ├─ mkfs.ext4                    (first use)
                                                  └─ mount
                 NodeUnpublishVolume ──> abe-unmount-and-detach ── POST /v1/volumes/<id>/detach
                 DeleteVolume        ──> abe-delete-volume      ── DELETE /v1/volumes/<id>
```

The driver is stateless: xdebbied keys volumes by name (a replayed
`CreateVolume` gets the same volume), knows what is attached where, and
unplugs a volume by itself if its VM is deleted.

## Configure

`kube-system/abe-csi-xdebbie` (see `k8s/xdebbie-secret.example.yaml`)
holds `url` (xdebbied as seen from the VMs, normally the overlay gateway
`https://10.23.0.1:7443`), `token` (`XDEBBIE_TOKEN` from
`/etc/xdebbie/xdebbie_env` on a hypervisor) and `ca` (the xdebbie API CA,
`/etc/xdebbie/api-ca.pem` on a hypervisor, which signed xdebbied's
certificate; xdebbied >= 0.16 serves https). Both pods take them as
`XDEBBIE_URL` / `XDEBBIE_TOKEN` / `XDEBBIE_CA`; `XDEBBIE_CA` may be the PEM
text or a path, and without it an https url is checked against the system
roots only.

StorageClass parameter `host` (optional) names the hypervisor whose ABE
should hold the volumes (its xdebbied host name); the default is any
healthy host with one. It is the only parameter the driver reads itself;
the `csi.storage.k8s.io/*` ones are for the sidecars and kubelet (see
[Encryption](#encryption)).

The node plugin's settings are environment variables in `k8s/node.yaml`:

| Variable | Default | What |
|---|---|---|
| `ABE_MAX_VOLUMES_PER_NODE` | `250` | abe volumes the scheduler puts on one node (xdebbied's virtio-scsi controller has 255 targets). `0` = unlimited. |
| `ABE_LUKS_PBKDF_MEMORY` | `65536` | KiB of argon2id memory for new LUKS volumes. |
| `ABE_SHAPE` | off (`1` in node.yaml) | Apply abe's IOPS ceilings ([below](#io-ceilings)). |
| `ABE_QOS_INTERVAL` | `5` | Seconds between two `abe-shape` runs. |
| `ABE_NET_RTT` | off (`1` in node.yaml) | Time round trips to the storage host ([below](#network-latency-to-storage-net-rtt-)). |
| `ABE_NET_RTT_INTERVAL` | `600` | Seconds between measurements. |
| `ABE_NET_RTT_SAMPLES` | `20` | Round trips per measurement. |
| `ABE_ATTACH_TIMEOUT` | `90` | Seconds to wait for a hot-plugged disk to show up. |
| `ABE_DETACH_TIMEOUT` | `30` | Seconds to wait for it to go. |
| `ABE_EXPAND_TIMEOUT` | `120` | Seconds to wait for a grown disk to show its new size. |

The controller has one of its own: `ABE_DRAINED_CLEANUP=1` (set in
`k8s/controller.yaml`) detaches what is left on the VMs of cordoned,
drained nodes.

The controller runs 3 replicas. One leads at a time: the provisioner and
resizer sidecars elect theirs with `--leader-election`, and the cleanup
above runs only in the replica holding the Lease `abe-csi-controller`
(kube-system). It renews it every `ABE_DRAINED_INTERVAL` seconds (30), and
another replica takes over once it has gone three rounds (at least 15 s)
without a renewal. `k8s/rbac.yaml` grants the Leases.

## Size

The PVC request becomes `bytes` in `POST /v1/volumes`; ABE makes the LV
that size rounded up to a whole MiB and the driver reports what it made as
the PV capacity. A PVC can grow, never shrink (see
[Known limits](#known-limits)).

When no ABE has room for the volume (xdebbied >= 0.15.0 answers 507),
`CreateVolume` fails with `ResourceExhausted` and xdebbied's message, so
the PVC's events say the storage is full instead of showing a generic
internal error. The provisioner keeps retrying; the PVC binds once space
is freed.

## Encryption

Set `csi.storage.k8s.io/node-publish-secret-name/-namespace` on the
StorageClass to a Secret with a `passphrase` key (see
`k8s/luks-secret.example.yaml`). Kubelet passes the Secret to
`NodePublishVolume`; the driver pipes it to `cryptsetup --key-file=-` on
stdin. It is never put in argv, the environment, or logs. Volumes are
LUKS2, mapped as `/dev/mapper/abe-<id>`.

New volumes are formatted with argon2id at 64 MiB and one thread
(`ABE_LUKS_PBKDF_MEMORY`, in KiB, on the node plugin). The passphrase is
random, so cryptsetup's default cost (up to 1 GiB, at every format and every
open) bought no security, only memory: on a 4 GiB node it got the node
plugin OOM-killed partway through `luksFormat`, leaving a header with no usable
keyslot (`No usable keyslot is available` on every later mount). Volumes
made before 0.6.2 keep their own cost; give the node plugin a memory limit
well above it (1408Mi covers the old default).

Omit the secret parameters for unencrypted volumes. A LUKS volume published
without a passphrase, or a non-LUKS volume with data published *with* one,
is refused rather than guessed at.

Transport security is the host's business: ABE is reachable only on the
hypervisors' WireGuard underlay.

## IO ceilings

abe shares each drive between its volumes and gives every volume an IOPS
ceiling (abe's `/qos`; xdebbied passes it on as `GET /v1/qos`). With
`ABE_SHAPE=1` the node plugin runs `abe-shape` after each mount and every
`ABE_QOS_INTERVAL` seconds (5): it writes each volume's `ceiling_iops`
into cgroup v2 `io.max` on `kubepods.slice`, as both the read and the write
limit, for the virtio disk and its LUKS mapping. No ceiling (abe not
shaping yet, an xdebbied without `/v1/qos`, a volume abe has not seen) means
unlimited. Newer abe also publishes bytes/s ceilings and a read/write split
(`ceiling_bps`, `read_ceiling_iops`, ...); abe-csi does not apply those
yet.

## Performance annotations

ABE (>= 0.3.5) runs a short `fio` test on every volume it creates (random
direct writes, 4k with one in flight for 5 s by default); xdebbied relays
the numbers as `perf` in the volume record and the controller writes them
onto the PersistentVolume as annotations once the provisioner has created
it:

```
abe.csi/fio-bs: "4k"
abe.csi/fio-iodepth: "1"
abe.csi/fio-seconds: "5"
abe.csi/write-lat-us: "187.46"
abe.csi/write-iops: "5000"
abe.csi/write-mib-s: "19.53"
```

`write-lat-us` is the mean completion latency of one small synchronous
write on that pool when the volume was made, allocation included (the
volume is new): the figure for latency-sensitive placement.

```sh
kubectl get pv -o custom-columns='PV:.metadata.name,LAT-US:.metadata.annotations.abe\.csi/write-lat-us,IOPS:.metadata.annotations.abe\.csi/write-iops'
```

The PV is named after the CSI `CreateVolume` name, so the controller polls
for it (up to 10 minutes, backing off to 10s) and merge-patches only those
keys; it checks `spec.csi.volumeHandle` first. If the ABE host has no
`fio` or `ABE_FIO_SECONDS=0`, there is no `perf` and nothing is annotated.
The provisioner's `--timeout` is 120s to leave room for the fio run.
New volumes also carry `abe.csi/fio-where: storage-host`: these numbers are
the disk alone, measured on the storage host, with no network in them.

### Network latency to storage (`net-rtt-*`)

The network is measured apart, from the node that uses the volume (node
plugin, `ABE_NET_RTT=1`):

```
abe.csi/net-rtt-p50-us: "182"
abe.csi/net-rtt-p99-us: "611"
abe.csi/net-rtt-min-us: "141"
abe.csi/net-rtt-samples: "20"
abe.csi/net-rtt-target: "10.22.0.1:2"
abe.csi/net-rtt-from: "worker-md-abcde-12345"
abe.csi/net-rtt-at: "2026-11-24T13:05:09Z"
```

A volume's data reaches the VM as a virtio disk: the hypervisor host holds
the NVMe/TCP connection to the storage host (`traddr`), so the guest cannot
time that hop itself. It times the next best thing: TCP round trips from
itself to the same storage host, which is the host's hop plus the short
guest-to-host bridge hop -- an upper bound for the network part of each I/O.
It connects to the ABE API's port on `traddr` (from the volume's `server`),
not the NVMe/TCP port, so the storage host logs nothing; a refused connect
is a round trip too. 20 samples, 50 ms apart: median, 99th percentile and
minimum, in microseconds.

When: once a volume is mounted, then every `ABE_NET_RTT_INTERVAL` seconds
(600, jittered +-20%) while it is, and for every volume already mounted when
the plugin starts (found from kubelet's `vol_data.json`). Volumes on the
same storage host share a measurement for a minute. The PV is patched only
when the median moved by over 25% (and 50 us), the 99th percentile by over
50% (and 200 us), or the last write is 6 hours old. Needs the
`abe-csi-node-role` binding (`k8s/rbac.yaml`): patch on persistentvolumes.

```sh
kubectl get pv -o custom-columns='PV:.metadata.name,DISK-US:.metadata.annotations.abe\.csi/write-lat-us,NET-P50-US:.metadata.annotations.abe\.csi/net-rtt-p50-us,NET-P99-US:.metadata.annotations.abe\.csi/net-rtt-p99-us'
```

## Deploy

`k8s/controller.yaml` and `k8s/node.yaml` say `image: ${ABE_CSI_IMAGE}`;
fill it in (here with `envsubst`) before applying. REGISTRY is your
registry (an example: `registry.example.org`); image tags have no `v`.

```sh
export ABE_CSI_IMAGE=REGISTRY/abe-csi:0.6.2
docker build -t "$ABE_CSI_IMAGE" .
docker push "$ABE_CSI_IMAGE"
kubectl -n kube-system create secret generic abe-csi-xdebbie \
  --from-literal=url=https://10.23.0.1:7443 --from-literal=token="$XDEBBIE_TOKEN" \
  --from-file=ca=/etc/xdebbie/api-ca.pem
kubectl -n kube-system create secret generic abe-luks --from-literal=passphrase="$(openssl rand -base64 48)"
kubectl apply -f k8s/rbac.yaml -f k8s/csi-driver.yaml -f k8s/storageclass.yaml
for f in controller node; do envsubst '$ABE_CSI_IMAGE' < k8s/$f.yaml | kubectl apply -f -; done
kubectl apply -f k8s/pvc.yaml -f k8s/debian-pod.yaml   # a test volume and pod
```

The two `create secret` lines fail if the Secret is there already; that is
okay on a re-run. Keep the `abe-luks` passphrase somewhere safe, away from
the cluster's backups: losing it loses every volume encrypted with it.

Needs xdebbied >= 0.9.0 (`/v1/volumes`), >= 0.16 for https and >= 0.22 to
grow volumes. `xdctl volume ls` on the
hypervisor shows what the cluster has made and where it is plugged in.

## Known limits

- Volume expansion (0.6.0) needs xdebbie >= 0.22 (`POST /v1/volumes/{id}/grow`)
  and abe >= 0.7.2; it is online only (the volume stays mounted) and ext4
  only. An encrypted volume grows only if its PV carries the node-expand
  Secret, which comes from the StorageClass when the PV is made (see
  `k8s/storageclass.yaml`). Volumes never shrink.
- A StorageClass made before 0.6.0 has no node-expand Secret, and
  StorageClass parameters cannot be changed in place. To add them, check
  first, then delete and re-create the class (PVs and PVCs keep working;
  only new PVs get the Secret):

  ```sh
  kubectl get sc abe-csi-sc -o jsonpath='{.parameters}{"\n"}'
  kubectl get sc abe-csi-sc -o yaml > abe-csi-sc.before.yaml   # keep a copy
  kubectl delete sc abe-csi-sc
  kubectl apply -f k8s/storageclass.yaml
  kubectl annotate sc abe-csi-sc storageclass.kubernetes.io/is-default-class=true --overwrite   # only if it was the default
  ```

  `k8s/storageclass.yaml` is this repo's class, not yours: if yours had
  other parameters (`host`, no encryption), edit a copy of
  `abe-csi-sc.before.yaml` instead (drop `metadata.uid`,
  `resourceVersion`, `creationTimestamp` and `managedFields`; add the two
  `node-expand-secret` keys) and apply that. Volumes made before keep no
  node-expand Secret, so encrypted ones among them still cannot grow.
- No `NodeStageVolume`: several pods on one node share the mount via
  repeated `NodePublishVolume`; the disk is unplugged when the last one
  unpublishes.
- Volumes attach on the VM's own hypervisor only (xdebbied runs `nvme` and
  `virsh` locally); the node pod must see the VM's `/dev` and
  `/sys/class/dmi/id`.

## License

abe-csi is free software: GNU General Public License, version 3 or (at your
option) any later version. See [LICENSE](LICENSE).
