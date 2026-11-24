# Changelog

All notable changes to abe-csi will be documented in this file.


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
