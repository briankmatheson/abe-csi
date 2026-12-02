# Changelog

All notable changes to abe-csi will be documented in this file.

## [Unreleased]

## [0.6.3] - 2026-12-02

### Changed
- The controller runs 3 replicas, spread over nodes. Before, nothing
  coordinated replicas: each one's provisioner, resizer and drained-node
  cleanup acted on every PVC, resize and drained node (w10 had been scaled
  to 3 by hand; creates by name kept it from making duplicates). Now the
  sidecars run with `--leader-election`, and the drained-node cleanup and
  the page's detach requests run only in the replica holding Lease
  `abe-csi-controller` (renewed every `ABE_DRAINED_INTERVAL`, lost after
  three missed rounds). `k8s/rbac.yaml` adds Role and RoleBinding
  `abe-csi-controller-leases` (Leases in kube-system): apply it before the
  new controller.yaml.

## [0.6.2] - 2026-12-01

### Changed
- New LUKS volumes use argon2id with 64 MiB of memory and one thread
  (`ABE_LUKS_PBKDF_MEMORY`, KiB), not cryptsetup's default of up to 1 GiB.
  The passphrase is random, so the extra cost added no security. It cost up
  to 1 GiB at every format and open, and on eyrie (4 GiB nodes) it got the
  node plugin OOM-killed partway through `luksFormat`, leaving a volume that
  no mount could open. Existing volumes are unchanged.

### Docs
- README checked against the code (2026-12-01). Deploy fills in
  `${ABE_CSI_IMAGE}` with envsubst (a plain `kubectl apply` of
  controller.yaml and node.yaml cannot work) and builds `0.6.1` with a
  REGISTRY placeholder, not a site registry at 0.3.5. "No expansion" under
  Size is gone (0.6.0 grows volumes). New: a table of the node plugin's
  settings with their defaults (`ABE_MAX_VOLUMES_PER_NODE` 250,
  `ABE_LUKS_PBKDF_MEMORY`, the timeouts, ...), an "IO ceilings" section
  (only `ceiling_iops` is applied; abe's bytes/s ceilings are not yet), and
  the steps to give an existing StorageClass the node-expand Secret
  (delete and re-create it; parameters are immutable).
- `k8s/storageclass.yaml`: the `host` example is example.org, not a real
  box. `k8s/node.yaml`: the `ABE_SHAPE` comment no longer says abe needs
  `ABE_IOPS_CAPACITY` (it measures the drive); the other settings are
  listed, commented out, with their defaults.

## [0.6.1] - 2026-11-29

### Changed
- Release only, no code change from 0.6.0. A stale image (an April
  `abe-csi:latest`) went into the registry as `abe-csi:v0.6.0`: its Identity
  service answers Unimplemented, so the provisioner, resizer and
  node-driver-registrar sidecars crash-loop. Use `abe-csi:0.6.1`. Image tags
  have no `v`; git tags do.

## [0.6.0] - 2026-11-24

### Added
- Volume expansion, online: `allowVolumeExpansion: true`, a `csi-resizer`
  sidecar in the controller and its ClusterRole (`abe-csi-resizer-role`).
  ControllerExpandVolume asks xdebbied to grow the volume
  (`POST /v1/volumes/{id}/grow`, `abe-grow-volume`; xdebbie >= 0.22, abe >=
  0.7.2; never shrinks; no room on ABE is OUT_OF_RANGE); xdebbied has the
  hypervisor pass the new size to the VM. NodeExpandVolume
  (`abe-node-expand`) waits for the disk to show it (rescanning a SCSI
  disk), resizes the LUKS mapping with the node-expand Secret, and grows
  ext4 online, keeping the write-test reserve after its end (the same
  `ext4_blocks_for` the first mkfs uses).
- `k8s/storageclass.yaml` passes `abe-luks` as the node-expand Secret too.
  StorageClass parameters cannot change in place: re-create the class; PVs
  made before keep no node-expand Secret, so encrypted ones cannot grow.

## [0.5.6] - 2026-11-24

### Added
- Network latency to storage, on the PV and apart from the disk's: the node
  plugin times TCP round trips from the node using a volume to the storage
  host serving it (`traddr`, on the ABE API's port) and writes
  `abe.csi/net-rtt-p50-us`, `-p99-us`, `-min-us`, `-samples`, `-target`,
  `-from` and `-at`. Measured when the volume is mounted, then every
  `ABE_NET_RTT_INTERVAL` seconds (600, jittered) while it stays mounted,
  and for volumes already mounted when the plugin starts; written only when
  the numbers moved or every 6 hours. On where `ABE_NET_RTT=1` (node.yaml);
  needs the new `abe-csi-node-role` (patch persistentvolumes).
- `abe.csi/fio-where: storage-host` on new volumes: `write-lat-us` and the
  other fio numbers are the disk, measured by ABE on its own host.
- `abe-volume-info <volume_id>`: xdebbied's record of one volume as JSON.

## [0.5.5] - 2026-11-22

### Added
- A write-test reserve: a new volume's ext4 is made `TEST_RESERVE` bytes
  (default 64 MiB) short of the device, leaving that tail free for
  aviary's telemetry audit to write to (never inside the filesystem).
  Volumes under 8x the reserve get none; `TEST_RESERVE=0` turns it off.

## [0.5.1] - 2026-11-19

### Fixed
- `abe-attach-and-mount` waited for the virtio-blk name only: it picked the
  device path before asking for the attach, when neither link existed yet,
  so a volume hot-plugged on virtio-scsi was never found ("did not appear
  within 90s"). The path is now looked up again while waiting.

## [0.5.0] - 2026-11-18

### Changed
- Volumes on virtio-scsi: the node plugin finds a volume at
  `/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_<id>` (xdebbied's virtio-scsi
  hot-plug, up to 255 per VM) or, as before, `virtio-<first 20>`.
  `abe-shape` shapes both.
- `NodeGetInfo` reports `max_volumes_per_node` = 250
  (`ABE_MAX_VOLUMES_PER_NODE` overrides; 0 = unlimited), so the scheduler
  keeps a pod Pending where its volume would not fit instead of the attach
  failing once the pod is on the node.

## [0.4.0] - 2026-11-18

### Added
- IOPS ceilings (`scripts/abe-shape`): the node plugin applies abe's
  per-volume ceilings to its disks every `ABE_QOS_INTERVAL` seconds (5),
  with cgroup v2 `io.max` on `kubepods.slice` (read and write IOPS, for
  the virtio disk and its LUKS mapping), and after each mount. abe 0.7.0
  computes them from live load (each volume guaranteed a share, at most
  80% of the drive for one and for all); xdebbied relays them as
  `GET /v1/qos`. Without them a disk is left unlimited.

## [0.3.5] - 2026-11-13

### Added
- `XDEBBIE_CA` env var (and `--xdebbie-ca` flag): PEM file or PEM text of the
  CA that signed xdebbied's API certificate, so the CSI driver trusts an
  https xdebbied without installing the cert system-wide.
- `abe-create-volume` helper script.

### Fixed
- A full ABE (pool at capacity) is now reported as `ResourceExhausted`
  instead of an internal error, so Kubernetes retries on a different node.

## [0.3.4] - 2026-11-12

### Added
- Initial release: NVMe/TCP CSI driver backed by ABE volumes attached through
  xdebbied as hot-plugged virtio disks.
