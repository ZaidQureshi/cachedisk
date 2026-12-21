<p align="center">
  <img src="docs/icon.svg" alt="" width="112" height="112">
</p>

<h1 align="center">$disk</h1>

<p align="center">
  <strong>The capacity of your NAS, at the speed of your SSD.</strong><br>
  Said “cache disk”. The program is called <code>cachedisk</code>.
</p>

<p align="center">
  <a href="https://github.com/ZaidQureshi/cachedisk/releases"><img alt="Latest release" src="https://img.shields.io/github/v/release/ZaidQureshi/cachedisk?include_prereleases&label=release"></a>
  <a href="https://github.com/ZaidQureshi/cachedisk/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/ZaidQureshi/cachedisk/actions/workflows/ci.yml/badge.svg"></a>
  <a href="#license"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue"></a>
  <img alt="Windows, Linux, macOS" src="https://img.shields.io/badge/runs%20on-Windows%20%7C%20Linux%20%7C%20macOS-555">
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#performance">Performance</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="docs/install.md">Windows guide</a> ·
  <a href="docs/linux.md">Linux guide</a> ·
  <a href="docs/macos.md">macOS guide</a>
</p>

$disk gives your computer one ordinary local disk that is really stored on
your NAS. A local SSD sits in front of it as a transparent read and write
cache, so whatever you use most runs at local speed while the NAS keeps the
capacity. Put a 10 TB game library on the NAS and play from an SSD a tenth
the size.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/perf/game-read-dark.svg">
  <img alt="Reading a whole 154.7 GiB game: from the NAS 273 MiB/s; from the $disk SSD cache 4,274 MiB/s; from a local NTFS SSD 8,882 MiB/s" src="docs/perf/game-read-light.svg" width="760">
</picture>

- **No kernel driver.** All of it runs in user mode, on drivers your system
  already has. On Windows, Secure Boot, Memory Integrity (HVCI) and
  anti-cheat software are unaffected.
- **Reads at SSD speed** for whatever the cache holds, and **prefetch** loads
  a game or folder into the cache before you need it.
- **Writes at SSD speed** with write-back on: a write is done once the SSD's
  write log has it, and goes to the NAS in the background in an order that
  keeps the NAS volume a valid crash state at every moment.
- **Rides out NAS reboots and network drops**: cached reads and writes keep
  working, and the drive picks the NAS up again when it returns.
- **TRIM all the way to the NAS**, so deleted files free pool space.
- **No NAS needed**: a drive can also keep its data on a partition of a
  big, slow disk in the same computer, or on any NBD server. Where a drive's
  data lives is a [backend](docs/backends.md), and adding another is one
  module of the program.
- **An app** to set drives up, mount, resize and remove them (Windows; on
  Linux and macOS it lists, mounts and unmounts), and a command line for
  everything.
- **Free and open source**, MIT or Apache-2.0.

<p align="center">
  <img src="app/tests/snapshots/drives.png" alt="The $disk app showing its demo drives: Games (G:), mounted, 1.1 TiB used of 8 TiB, a 1 TiB cache on C: 88% filled, 96% of reads from the SSD in the last minute" width="640">
</p>

## Performance

The question that matters for a cache: once your data is on the SSD, how
close is reading it through $disk to reading it from a file on that same
SSD? Every test below compares the two on the same machine and the same
SSD: the same data, read from $disk's cache, and from the SSD's own file
system.

### A whole game, from the NAS and from the SSD cache

Call of Duty, 154.7 GiB in 7,525 files, on a $disk drive (Windows, NTFS)
whose NAS sits behind a 2.5 GbE link:

| | Time | Speed |
| --- | --- | --- |
| `cachedisk prefetch` the game into the SSD cache (from the NAS) | 9 min 41 s | 273 MiB/s, the NAS link's speed |
| Read every file, 8 threads, from the $disk SSD cache | **37 s** | **4,274 MiB/s**, 100% from the SSD |
| The same files from the same SSD's own NTFS, for comparison | 18 s | 8,882 MiB/s |

After the prefetch every byte came from the SSD, about 15 times as fast as
the NAS could give it, and half as fast as the SSD's own file system. (The
first read right after the prefetch took 41 s, at 3,865 MiB/s; the table
shows two later runs, averaged.) Without prefetch, the first play reads from the NAS
and fills the cache as it goes; prefetch moves that wait to a time you
choose.

### Microbenchmarks on Windows

DiskSpd against a 19.9 GiB game file on the $disk drive, all of it in the
SSD cache, and against a 12.9 GiB file on the same SSD's NTFS, with
Windows' file cache off (`-Sh`), alternating, 3 rounds of 20 s each after
5 s of warm-up, medians.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/perf/windows-small-dark.svg">
  <img alt="Windows, 4 KiB random reads. QD 1: $disk 6.1k IOPS, local SSD 11.8k. QD 4: 22.1k, 47.3k. QD 32: 67.7k, 151k. QD 32 with 4 threads: 99.2k, 505k." src="docs/perf/windows-small-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/perf/windows-large-dark.svg">
  <img alt="Windows, large reads. 64 KiB random, QD 16, 2 threads: $disk 1,105 MiB/s, local SSD 6,074. 1 MiB sequential, QD 8: 4,057, 10,243. 1 MiB sequential, QD 8, 4 threads: 4,225, 10,775." src="docs/perf/windows-large-light.svg" width="760">
</picture>

One program reading gets 40 to 52% of the SSD's own speed from the cache,
and 4 GiB/s for large reads; many threads at once get 18 to 20%. Windows
reaches the drive through its own iSCSI initiator over one loopback TCP
connection, and that path, not the SSD, sets the ceiling. Median read
latency is 0.14 ms at queue depth 1 to 4 (0.07 ms local). This release
roughly doubled small reads at low queue depths and quadrupled large ones
over the first version; see the [changelog](CHANGELOG.md).

### Microbenchmarks on Linux

fio against `/dev/nbd0` (a $disk drive whose data is all in the SSD cache)
and against a file of the same size on the SSD's ext4 file system,
alternating, 3 rounds of 20 s each after 5 s of warm-up, averages.
“$disk 0.1.0” is the same test before this release's Linux read path
(shared work queue, batched replies, CPUs kept out of deep idle).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/perf/linux-small-dark.svg">
  <img alt="Linux, 4 KiB random reads. Queue depth 4: $disk 0.1.0 9.3k IOPS, $disk 0.2.0 54k, local SSD 83k. Queue depth 32: 119k, 254k, 314k. Four jobs at queue depth 32: 124k, 307k, 844k." src="docs/perf/linux-small-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/perf/linux-large-dark.svg">
  <img alt="Linux, 1 MiB sequential reads. Queue depth 8: $disk 0.1.0 2,484 MiB/s, $disk 0.2.0 4,831, local SSD 7,038. Four jobs: 1,922, 5,019, 6,499. Buffered: 1,005, 2,316, 2,908." src="docs/perf/linux-large-light.svg" width="760">
</picture>

One program reading gets 65 to 80% of the SSD's own speed from the cache;
several programs reading small blocks at once are where a local file
system still pulls ahead (every request crosses the kernel's NBD driver
and a socket). `nbd_connections = 4` raises the four-job 1 MiB test to
6,115 MiB/s, 94% of the local file; see [docs/linux.md](docs/linux.md#speed).

### The machines

| | Windows PC | Linux machine | NAS |
| --- | --- | --- | --- |
| CPU | AMD Ryzen 9 9950X3D2, 16 cores / 32 threads | NVIDIA GB10, 20 Arm cores (10 Cortex-X925, 10 Cortex-A725) | AMD Ryzen AI 9 HX PRO 370, 12 cores / 24 threads |
| Memory | 96 GB DDR5-6000 | 121 GiB usable | 91 GiB usable |
| SSD | Samsung 9100 PRO 2 TB (PCIe 5.0 NVMe): the cache and the local tests | 1 TB NVMe: the cache and the local tests | L2ARC: 2 × Micron 7450 1.92 TB NVMe |
| Disks | none besides the SSD | none besides the SSD | ZFS pool of 2 mirrors, each 2 × 14 TB 7,200 rpm SATA HDDs |
| File systems | Local: NTFS, 4 KiB clusters. $disk drive: NTFS, 16 KiB clusters, 8 TiB, with a 1 TiB cache file and a 32 GiB write log on the local NTFS | Local: ext4. $disk drive: tested as the raw `/dev/nbd0`, its cache file on the same ext4 | A sparse zvol, 64 KiB blocks, shared over iSCSI |
| OS | Windows 11 Pro 26H2 | Ubuntu 24.04, Linux 6.17 | TrueNAS SCALE 25.10 (Linux 6.12) |
| Network | 10 GbE (the NAS end is 2.5 GbE) | 2.5 GbE | 2.5 GbE |

Full tables, latencies and how to run the same tests:
[docs/performance.md](docs/performance.md).

## How it works

```
 Windows: apps ── NTFS ── Microsoft iSCSI Initiator (inbox) ── 127.0.0.1 ──┐
 Linux:   apps ── ext4 ── kernel NBD driver (in-tree) ── a socket pair ────┤
 macOS:   apps ── APFS ── disk image driver ── NFS on a root-only socket ──┤
                                                                           ▼
                       cachedisk serve: the same engine on every system
                         ├─ SSD write log + read cache (file or partition)
                         └─ the volume, by its backend: an iSCSI volume on a
                            NAS (a sparse zvol on TrueNAS), a partition of
                            another disk, or an NBD server's export
```

On Windows, \$disk reaches the NAS volume through Windows' own iSCSI
initiator; on Linux and macOS it logs in to it with an iSCSI initiator
built into it. On Linux and macOS nothing listens on a network port; on
Windows the loopback target listens on 127.0.0.1 only.

- **Read cache** on the SSD: misses are read from the NAS in 64 KiB units
  and kept in 256 KiB lines (S3-FIFO eviction). A clean shutdown saves the
  cache map, so the next start is warm.
- **Write-back** (optional): writes complete once the SSD's write log has
  them and are copied to the NAS in the background, in an order that keeps
  the NAS volume a valid crash state at all times. A crash simulator checks
  this across power cuts at any I/O, NAS crashes and loss of the SSD. See
  [docs/write-back.md](docs/write-back.md). Without a write log the cache
  is write-through and the SSD never holds data the NAS lacks.
- **A service** that serves the drive from boot, logs in to the NAS
  itself, survives NAS reboots and network drops, hands the drive over
  cleanly at shutdown, restarts after a crash without the drive going
  away, and reports through a status command and its log (on Windows
  also the event log, alerts and an icon by the clock). More:
  [docs/hardening.md](docs/hardening.md).

| | Windows | Linux | macOS |
| --- | --- | --- | --- |
| Versions | 10 and 11, x64 | 5.15 or newer, x86-64 and ARM64 | 15 or newer, Apple silicon and Intel |
| The disk | an iSCSI disk, from the inbox initiator over 127.0.0.1 | `/dev/nbdN`, through the kernel's NBD driver | `/dev/diskN`, a disk image macOS attaches from serve's own NFS server |
| Service | Windows service | systemd unit, and a mount unit | LaunchDaemon |
| State | in daily use | experimental: tested in CI and on a real ARM64 machine with a TrueNAS volume, restarts with the drive in use included | experimental: tested in CI on GitHub's macOS 15, 26 and 27 machines (virtual); not yet on a real Mac |
| Guide | [docs/install.md](docs/install.md) | [docs/linux.md](docs/linux.md) | [docs/macos.md](docs/macos.md) |

Only TrueNAS has been tested as the NAS.

The NAS volume is one backend of several: a drive's data can also live in
a partition of another disk of the same computer, a big hard disk behind
a small SSD ([docs/disk.md](docs/disk.md)), or on an export of any NBD
server, such as nbdkit or qemu-nbd ([docs/nbd.md](docs/nbd.md)).
[docs/backends.md](docs/backends.md) lists the backends and shows how to
write another.

## Install

Download from the [releases](https://github.com/ZaidQureshi/cachedisk/releases)
and follow the guide for your system: a zvol and iSCSI share on the NAS,
then the app or a configuration file and `cachedisk service install`.

| System | Download | Guide |
| --- | --- | --- |
| Windows 10 and 11 (x64) | `cachedisk-vX.Y.Z-windows-x64.zip`: signed `cachedisk.exe` and the app, `cachedisk-app.exe`, which installs both | [docs/install.md](docs/install.md) |
| Debian, Ubuntu | `cachedisk_X.Y.Z_amd64.deb`, `cachedisk_X.Y.Z_arm64.deb` | [docs/linux.md](docs/linux.md) |
| Fedora, RHEL, Rocky, Alma | `cachedisk-X.Y.Z-1.x86_64.rpm`, `cachedisk-X.Y.Z-1.aarch64.rpm` | [docs/linux.md](docs/linux.md) |
| Arch Linux | `cachedisk-X.Y.Z-1-x86_64.pkg.tar.zst`, `cachedisk-X.Y.Z-1-aarch64.pkg.tar.zst` | [docs/linux.md](docs/linux.md) |
| Any Linux (glibc 2.34+) | `cachedisk-vX.Y.Z-linux-x86_64.tar.gz`, `cachedisk-vX.Y.Z-linux-arm64.tar.gz` | [docs/linux.md](docs/linux.md) |
| macOS 15+ | `cachedisk-vX.Y.Z-macos-universal.tar.gz`, one program for Apple silicon and Intel, signed ad hoc | [docs/macos.md](docs/macos.md) |

On Linux, the app is the `cachedisk-app` package beside each of those
(`cachedisk-app_X.Y.Z_amd64.deb` and so on), and the archives hold it too.

Every download is listed in `SHA256SUMS.txt` and carries a GitHub build
provenance attestation ([docs/releasing.md](docs/releasing.md) shows how to
check them).

\$disk was called nasdisk up to version 0.2. Drives set up then move to
\$disk with `cachedisk migrate`, or the app's Move to \$disk: see "Moving
from nasdisk" in the guide for your system.

## Using it

On Windows and Linux, the app walks you through adding a drive: where it
is kept (a NAS volume, a partition of another disk, an NBD export) and
which volume, where the cache goes and how big, the drive letter (or on
Linux the folder and file system), and a review before anything changes.
Everything it does is also a command, and every
drive is one configuration file:

```
name = games
names = cachedisk                       # how the drive names itself
nas_serial = 0123456789abcdef           # the NAS volume's SCSI serial
nas_target = iqn.2005-10.org.freenas.ctl:games
nas_portal = 192.0.2.10
nas_chap_user = mypc
nas_chap_secret_file = nas-chap.txt
cache_path = games-cache.bin
cache_size = 64G
log_size = 8G                           # 0 for a write-through cache
chap_secret_file = games-chap.txt       # Windows only: the loopback login
```

The main commands (`cachedisk --help` lists them all; on Linux and macOS run
them with `sudo`):

```
cachedisk list-disks                                   # Windows: find the NAS disk's serial
cachedisk chap-create  -c games.conf                   # Windows: loopback login secret
cachedisk image-format -c games.conf --yes-destroy-data
cachedisk cache-create -c games.conf
cachedisk service install -c games.conf --start        # serve from boot
cachedisk status -c games.conf
cachedisk stop   -c games.conf
cachedisk detach -c games.conf                         # write everything back, release
```

`cachedisk serve -c games.conf` serves the disk in a console instead of as a
service, until Ctrl+C or `cachedisk stop`.

### Prefetch

Load a game or a folder into the SSD cache before you use it, so that even
its first start reads at SSD speed:

```
cachedisk prefetch "G:\SteamLibrary\steamapps\common\Some Game"
cachedisk games                                        # Steam games on the drives, and how much is on the SSD
cachedisk prefetch --game "Some Game"                  # a Steam game, by name or app id
cachedisk prefetch --status                            # jobs of the drives being served
```

The drive's service fetches what is not on the SSD yet from the NAS in the
background, at the NAS's lowest priority (reads of the drive and writes
waiting for the NAS go first), and keeps it in the cache like data that is
used often. The command finds where the files lie on the disk: NTFS on
Windows, ext4 and XFS on Linux (on the drive or a partition of it). It
reads files through the file system instead where it cannot (files Windows
keeps compressed, small files kept inside their inode, other file systems,
LVM or LUKS on the drive, and macOS). It finds the drive from the paths
(on macOS, and on Linux for a drive whose configuration is not in
/etc/cachedisk, name the drive with `-c`). On Windows administrators may
use it, and accounts allowed to start the drive's service; on Linux and
macOS, root.

`cachedisk games` finds the Steam libraries on the drives being served (a
`steamapps` folder up to three folders deep, as Steam keeps one on each
drive) and lists their games from Steam's own manifests, most recently
played first, with their size and how much of each is on the SSD.
`--game` prefetches a game with its workshop items and shader cache (and
its Proton prefix on Linux). Neither signs in to Steam or reads the
registry. The app has both on a drive's Manage screen, with a folder list
for a folder of the drive; the icon by the clock shows a prefetch under
way and says when it is done.

## Code

- `crates/iscsi-target`: a small iSCSI target (RFC 7143) that serves one block
  device: discovery, one-way CHAP, immediate and unsolicited data, R2T,
  residuals, task management, and the SCSI block commands Windows uses
  (READ/WRITE 6/10/12/16, VERIFY, WRITE AND VERIFY, SYNCHRONIZE CACHE, UNMAP,
  INQUIRY with the VPD pages for 512e disks and thin provisioning, MODE SENSE,
  READ CAPACITY, REPORT LUNS). On Windows it can refuse connections that do
  not come from the kernel's iSCSI initiator.
- `crates/iscsi-initiator`: a small iSCSI initiator (RFC 7143) for one LUN,
  with one session and one connection and one-way CHAP, that \$disk uses
  to reach the NAS on Linux and macOS.
- `crates/cachedisk-engine`: the cache engine, write log, writeback and the
  crash simulator.
- `crates/cachedisk`: the command-line tool; the Windows, systemd and launchd
  services; and the Linux NBD and macOS NFS front ends.
- `crates/work-queue`, `crates/aligned-buf`: the shared worker queue the
  front ends hand requests to, and the sector-aligned buffers reads use.
- `app/`: the app (egui), a workspace of its own with its own lock file,
  so the command-line program and the service keep no third-party code.
- `site/`: the website, built from `docs/` by `site/build.py`.
- `docs/perf/`: the measured results (`results.json`) and the charts
  `scripts/perf-charts.py` draws from them.
- `scripts/`:
  - end-to-end tests of the drive and its service on Linux
    (`e2e-linux-*.sh`, including a machine restart with the drive in use)
    and macOS (`e2e-macos-*.sh`), with `cachedisk ram-target` standing in
    for the NAS; see [docs/linux.md](docs/linux.md) and
    [docs/macos.md](docs/macos.md);
  - PowerShell trials that test \$disk end to end on a real Windows PC
    against a TrueNAS test LUN (`trial-*.ps1`; copy
    `trial.local.example.psd1` to `trial.local.psd1` for your NAS's
    settings, and put [DiskSpd](https://github.com/microsoft/diskspd) in
    `tools/diskspd`), and a loopback benchmark (`bench-loopback.ps1`);
  - the libiscsi test suite runner, the local signing script, and helpers
    for the Linux release build.

## Building

Rust 1.81 or newer for the program and the service, with no dependencies
outside the standard library; the app (`app/`) needs Rust 1.95 and egui. On
Windows, the MSVC toolchain and the Visual Studio Build Tools (C++ workload)
are needed; on macOS, the Xcode command line tools.

```
cargo build --release
cargo test
(cd app && cargo build --release)
scripts/e2e-libiscsi.sh     # Linux, with the libiscsi tools installed
scripts/package-linux.sh target/release/cachedisk 0.2.0 x86_64 dist   # .deb, .rpm, Arch
scripts/package-linux-app.sh app/target/release/cachedisk-app 0.2.0 x86_64 dist   # the app's
```

The tests include end-to-end runs of `cachedisk serve` (Linux): a small
initiator writes and reads at random against a model of the disk across clean
restarts and kills. CI runs the tests on Windows, Linux (x86-64 and ARM64)
and macOS, the Linux and macOS end-to-end tests of the drive and its
service, and a restart of a Linux virtual machine with the drive in use.
Releases are built, signed and published by GitHub Actions; see
[docs/releasing.md](docs/releasing.md).

`cachedisk ram-target --size 8G` serves a RAM disk with no authentication
on 127.0.0.1:3260, to measure the loopback path on its own, or to stand in
for the NAS in tests.

## Safety

A misconfigured iSCSI connection can attach the wrong disk. On Windows,
\$disk finds the NAS disk by serial number and refuses anything that is
not on the iSCSI bus; on Linux and macOS, its initiator refuses a LUN
whose serial number is not `nas_serial`. `image-format` shows what is on
the volume and writes nothing without `--yes-destroy-data`. On Windows
the disk \$disk serves has the vendor `CACHEDSK` (`NASDISK` for drives set
up before \$disk was renamed) and a serial number derived from the
volume's UUID, and the trial scripts identify disks by vendor, serial
number and size and refuse to touch anything else.

A drive on a disk of the same computer lives in a partition of
\$disk's own type (`1CBECC3D-430E-450E-B7CC-65076847DD58`), which no
system mounts, and is found by that partition's unique GUID. Setup never
offers the disk the computer runs from, refuses a disk in use (a mounted
file system, swap, LVM, RAID or encryption), and makes partitions with
the system's own tools; on Windows \$disk writes to the disk only inside
the partition.

Share each NAS volume with one computer only: two computers using the same
volume destroy its contents.

## Reporting problems

Bugs and questions: [GitHub issues](https://github.com/ZaidQureshi/cachedisk/issues).
Security problems: see [SECURITY.md](SECURITY.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
