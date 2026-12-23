# Performance

How fast is data that the SSD cache holds, next to the same data in a
file on that SSD's own file system? These are the measurements behind the
charts in the README and on the website, with how each was taken. The
numbers and charts live in [perf/results.json](perf/results.json);
`python3 scripts/perf-charts.py` draws the charts from it.

All reads below are of data already in the SSD cache: 100% of them were
answered by the SSD, none by the NAS. A read the cache does not hold goes
to the NAS, and runs at the NAS's speed (273-280 MiB/s over the 2.5 GbE
link of these tests).

## The machines

| | Windows PC | Linux machine | NAS |
| --- | --- | --- | --- |
| CPU | AMD Ryzen 9 9950X3D2, 16 cores / 32 threads | NVIDIA GB10, 20 Arm cores (10 Cortex-X925, 10 Cortex-A725) | AMD Ryzen AI 9 HX PRO 370, 12 cores / 24 threads |
| Memory | 96 GB DDR5-6000 | 121 GiB usable | 91 GiB usable |
| SSD | Samsung 9100 PRO 2 TB (PCIe 5.0 NVMe): the cache and the local tests | 1 TB NVMe: the cache and the local tests | L2ARC: 2 × Micron 7450 1.92 TB NVMe |
| Disks | none besides the SSD | none besides the SSD | ZFS pool of 2 mirrors, each 2 × 14 TB 7,200 rpm SATA HDDs |
| File systems | Local: NTFS, 4 KiB clusters. $disk drive: NTFS, 16 KiB clusters, 8 TiB, with a 1 TiB cache file and a 32 GiB write log on the local NTFS | Local: ext4. $disk drive: tested as the raw `/dev/nbd0`, its cache file on the same ext4 | A sparse zvol, 64 KiB blocks, shared over iSCSI |
| OS | Windows 11 Pro 26H2 | Ubuntu 24.04, Linux 6.17 | TrueNAS SCALE 25.10 (Linux 6.12) |
| Network | 10 GbE (the NAS end is 2.5 GbE) | 2.5 GbE | 2.5 GbE |

## A whole game (Windows)

Call of Duty (Steam), 154.7 GiB in 7,525 files, on the Windows PC's
$disk drive (NTFS, 16 KiB clusters, 8 TiB NAS volume, 1 TiB cache).

| Step | Time | Speed | Where the data came from |
| --- | --- | --- | --- |
| `cachedisk prefetch` the game folder | 9 min 41 s | 273 MiB/s | the NAS (the 2.5 GbE link's speed) |
| `cachedisk read-tree --threads 8 --unbuffered` the folder, right after | 41 s | 3,865 MiB/s | 100% from the SSD cache |
| The same, later (2 runs) | 37.0 s, 37.1 s | 4,281, 4,267 MiB/s | 100% from the SSD cache |
| The same files copied to the SSD's own NTFS (2 runs) | 19.4 s, 16.5 s | 8,179, 9,584 MiB/s | the SSD, through NTFS |

The 99th-percentile time to read one file was about 1.5 s from the cache
and 0.72 s from the local NTFS.

`read-tree` reads every file of a folder with 8 threads and no file cache
in memory (`FILE_FLAG_NO_BUFFERING`), the way a game's loading reads many
files at once.

## Microbenchmarks (Windows)

DiskSpd 2.3, `-w0 -Sh -L -W5 -d20` (reads only, Windows' file cache and
the disk's write cache bypassed, latencies recorded, 5 s warm-up, 20 s
runs), random unless sequential. The $disk file: a 19.9 GiB game file,
100% in the SSD cache (the drive's status showed no NAS reads during the
runs). The local file: 12.9 GiB on the same SSD's NTFS. C: and the drive
alternated, 3 rounds; medians.

| Test | $disk (SSD cache) | Local SSD (NTFS) | $disk / local | $disk p50 / p99 | Local p50 / p99 |
| --- | --- | --- | --- | --- | --- |
| 4 KiB random, queue depth 1 | 6.1k IOPS (24 MiB/s) | 11.8k IOPS (46 MiB/s) | 52% | 0.145 / 0.264 ms | 0.073 / 0.18 ms |
| 4 KiB random, queue depth 4 | 22.1k IOPS (86 MiB/s) | 47.3k IOPS (185 MiB/s) | 47% | 0.138 / 0.289 ms | 0.073 / 0.162 ms |
| 4 KiB random, queue depth 32 | 67.7k IOPS (265 MiB/s) | 151k IOPS (592 MiB/s) | 45% | 0.282 / 0.566 ms | 0.075 / 0.165 ms |
| 4 KiB random, 4 threads at queue depth 32 | 99.2k IOPS (387 MiB/s) | 505k IOPS (1,974 MiB/s) | 20% | 1.03 / 9.85 ms | 0.082 / 0.221 ms |
| 64 KiB random, 2 threads at queue depth 16 | 1,105 MiB/s | 6,074 MiB/s | 18% | 0.611 / 19.8 ms | 0.257 / 0.958 ms |
| 1 MiB sequential, queue depth 8 | 4,057 MiB/s | 10,243 MiB/s | 40% | 1.57 / 12.5 ms | 0.694 / 1.58 ms |
| 1 MiB sequential, 4 threads at queue depth 8 | 4,225 MiB/s | 10,775 MiB/s | 39% | 6.67 / 36.1 ms | 2.75 / 9.05 ms |

Windows reads the drive through its own iSCSI initiator, over one TCP
connection on 127.0.0.1 to `cachedisk serve`, which reads the cache file and
answers. The initiator's 64 KiB receive window and one connection are
what limit large reads; many small reads at once wait on the same
connection. `iscsi_connections` (several connections per session) did not
help on this machine with Windows' inline loopback handling; with its
worker loopback mode, four connections made 0.4.0 about a third faster:
see [install.md](install.md).

## Microbenchmarks (Linux)

[scripts/speed-linux.sh](../scripts/speed-linux.sh): 16 GiB written
through `/dev/nbd0` and to a file on the SSD's ext4 file system beside the
cache, then fio (libaio, direct I/O except the buffered test) against
each, alternating, 3 rounds, each test 20 s after 5 s of warm-up.
Averages of the 3 rounds.

| Test | $disk 0.1.0 | $disk 0.2.0 (defaults) | 0.2.0 with `nbd_connections = 4` | File on the SSD (ext4) | 0.2.0 / file |
| --- | --- | --- | --- | --- | --- |
| 4 KiB random, queue depth 4 | 9,298 IOPS | 53,699 IOPS | 54,906 IOPS | 82,525 IOPS | 65% |
| 4 KiB random, queue depth 32 | 119,339 IOPS | 254,106 IOPS | 257,913 IOPS | 313,922 IOPS | 81% |
| 4 KiB random, 4 jobs at queue depth 32 | 123,649 IOPS | 307,466 IOPS | 305,524 IOPS | 843,737 IOPS | 36% |
| 1 MiB sequential, queue depth 8 | 2,484 MiB/s | 4,831 MiB/s | 5,043 MiB/s | 7,038 MiB/s | 69% |
| 1 MiB sequential, 4 jobs at queue depth 8 | 1,922 MiB/s | 5,019 MiB/s | 6,115 MiB/s | 6,499 MiB/s | 77% |
| 1 MiB sequential, buffered | 1,005 MiB/s | 2,316 MiB/s | 2,307 MiB/s | 2,908 MiB/s | 80% |

“$disk 0.1.0” is the same build with this release's Linux read-path
settings turned back to how 0.1.0 worked (`worker_wake = oldest`,
`reply_batching = no`, `nbd_send_buffer = auto`, `cpu_latency_us = off`,
8 workers). What changed and why: [linux.md](linux.md#speed).

The gap that remains is the path itself: each request goes from the
kernel's NBD driver over a socket to `cachedisk serve`, which reads the
cache file and sends the data back over the socket. Several programs
reading small blocks at once are where a local file system pulls ahead
most.

## Running the tests yourself

- Windows: `scripts/speed-variants.ps1` (DiskSpd against the drive,
  restarting its service between rounds) and `scripts/bench-loopback.ps1`
  (the loopback path alone, against `cachedisk ram-target`).
- Linux: `sudo scripts/speed-linux.sh` against a RAM disk target, or with
  `NAS_SETTINGS=` and a NAS volume you can wipe
  (`WIPE_NAS_VOLUME=yes`); `scripts/speed-linux-docker.sh` runs it in a
  privileged container.
- Prefetch: `cachedisk prefetch FOLDER`, then `cachedisk read-tree FOLDER
  --threads 8 --unbuffered` (Windows) and `cachedisk status -c FILE` for the
  share of reads the SSD answered.
- The write log alone: `cachedisk bench-write FOLDER` writes through the
  engine into a scratch cache file in FOLDER, with the NAS volume in memory,
  and shows how long each write takes inside the engine (the slow ones
  counted apart), how often writes waited for log order or space, and the
  SSD flushes. It does not touch a drive, and deletes its file.
