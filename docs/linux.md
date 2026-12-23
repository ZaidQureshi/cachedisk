# \$disk on Linux (experimental)

On Linux, \$disk logs in to the NAS volume itself, with an iSCSI
initiator built into it, and gives the disk to Linux as `/dev/nbdN`
through the kernel's own NBD driver. No other package (open-iscsi, nbd
client) is needed, and nothing listens on any network port.

```
 programs ── ext4/xfs/btrfs ── /dev/nbdN (kernel NBD driver, in-tree)
                                   │  a private socket pair
                                   ▼
                   cachedisk serve
                     ├─ SSD write log + read cache (file or partition)
                     └─ built-in iSCSI initiator ── TrueNAS zvol
```

`cachedisk serve` runs the drive in a terminal until you stop it;
`cachedisk service install` makes it a systemd service that serves the drive
from boot and mounts it (step 6). `cachedisk setup` does all of it in one
go, and the \$disk app does it in a window (see The app). The NAS volume
format and the cache are the same as on Windows.

## What you need

- Linux 5.15 or newer, x86-64 or ARM64, with the `nbd` module. Most
  distributions build it; on some Ubuntu kernels it is in
  `linux-modules-extra-$(uname -r)`. \$disk loads it when needed.
- Root (attaching an NBD device needs `CAP_SYS_ADMIN`).
- glibc 2.34 or newer for the release program (or build it yourself).
- An SSD file system for the cache file (ext4, xfs or btrfs; \$disk turns
  copy-on-write off for it on btrfs), or a spare partition.
- A TrueNAS zvol shared over iSCSI, as in [install.md](install.md) step 1,
  with one difference: the allowed initiator is \$disk's own name (below),
  not a Windows one.

## 1. On the NAS

Make a sparse zvol (64K blocks) and an iSCSI target with a **Device**
extent, as in [install.md](install.md), with CHAP. In **Initiators**, allow
only this computer's \$disk initiator name,
`iqn.2026-12.local.cachedisk.client:<host name>` (the first label of
`hostname`, lower case), or whatever you set as `nas_initiator_name`. (A
drive set up before \$disk was renamed keeps `nasdisk` in it: see
`names` in `cachedisk --help`.)

Note the volume's serial number: TrueNAS shows it on the extent's page.
Share each zvol with one computer only.

## 2. Install the program

Each release has packages for x86-64 and ARM64 (`uname -m` prints
`x86_64` or `aarch64`; the archives call the latter `arm64`). They put
the program in `/usr/bin/cachedisk` and run nothing when installed:

| Distribution | Package | Install with |
| --- | --- | --- |
| Debian 12+, Ubuntu 22.04+ and their derivatives | `cachedisk_X.Y.Z_amd64.deb`, `cachedisk_X.Y.Z_arm64.deb` | `sudo apt install ./cachedisk_X.Y.Z_amd64.deb` |
| Fedora, RHEL 9+, Rocky, Alma | `cachedisk-X.Y.Z-1.x86_64.rpm`, `cachedisk-X.Y.Z-1.aarch64.rpm` | `sudo dnf install ./cachedisk-X.Y.Z-1.x86_64.rpm` |
| Arch Linux and its derivatives | `cachedisk-X.Y.Z-1-x86_64.pkg.tar.zst`, `cachedisk-X.Y.Z-1-aarch64.pkg.tar.zst` | `sudo pacman -U cachedisk-X.Y.Z-1-x86_64.pkg.tar.zst` |

A drive's service (step 6) then runs `/usr/bin/cachedisk`, so a package
upgrade reaches it at the next `sudo cachedisk service restart -c FILE` or
boot. Removing the package leaves drives, their services and caches as
they are: uninstall those first (see Uninstalling).

Or use the archive, on any distribution:

```
curl -LO https://github.com/ZaidQureshi/cachedisk/releases/download/vX.Y.Z/cachedisk-vX.Y.Z-linux-arm64.tar.gz
tar -xzf cachedisk-vX.Y.Z-linux-arm64.tar.gz
sudo install -m 755 cachedisk-vX.Y.Z-linux-arm64/cachedisk /usr/local/bin/
```

The release program needs glibc 2.34 or newer (Ubuntu 22.04, Debian 12,
Fedora 35, RHEL 9 or later). Or build it yourself: `cargo build --release`,
then copy `target/release/cachedisk`.

### The app

The \$disk app sets drives up, mounts and unmounts them, resizes their
cache, grows them and removes them in a window. It is a package of its
own, `cachedisk-app`, beside the program's in each release and for the same
distributions: `cachedisk-app_X.Y.Z_amd64.deb`,
`cachedisk-app-X.Y.Z-1.x86_64.rpm`, `cachedisk-app-X.Y.Z-1-x86_64.pkg.tar.zst`
and their ARM64 twins. Install it with the program's package, the same way
(`sudo apt install ./cachedisk_X.Y.Z_amd64.deb
./cachedisk-app_X.Y.Z_amd64.deb`), then open **\$disk** from the
desktop's menu. It needs a desktop session (Wayland or X11) that can draw
with Vulkan or OpenGL ES; Mesa's software drawing will do.

The app runs as you. Each change it makes runs `cachedisk` through pkexec,
so the desktop's password prompt asks for an administrator's password and
says what the change does (see Password prompts). Mounting and unmounting
a drive you set up asks for nothing (see Mounting without a password),
except on Ubuntu 22.04. The app is light or dark as the desktop is set,
draws GNOME's title bar on Wayland, and keeps to one window: opening it
again brings that window forward (on Wayland the desktop flags it for
your attention instead).

The archive holds the app too: `./cachedisk-app` in its folder runs it,
with the `cachedisk` beside it. It then has no menu entry or icon, and its
password prompt is polkit's generic one, which names the program instead
of saying what the change does. So from there the app does not erase a
volume that holds data; `sudo cachedisk setup-erase` in a terminal does
(see the next section).

## Set a drive up with one command

`cachedisk setup` does steps 3 to 6 below in one go, as the app does on
Windows. It takes a request on standard input. The request holds the
NAS's CHAP secret, so write it to a file only you can read:

```
name = data
nas_portal = 192.0.2.10
nas_target = iqn.2005-10.org.freenas.ctl:cachedisk-data
nas_serial = 0123456789abcdef
nas_chap_user = cachedisk
nas_chap_secret = the CHAP secret
cache_dir = /
cache_size = 200G
log_size = 8G
format = yes
mount_at = /mnt/data
```

Then run `sudo cachedisk setup data < data-setup.txt` and delete the file.
It prints each step as it starts, then `done:` or `error:`. It:

- writes the drive's settings to `/etc/cachedisk/data.conf`, readable by
  everyone, and the CHAP secret alone to `data-nas-chap.txt` beside it,
  readable by root only;
- logs in to the NAS volume and checks its serial number. With
  `format = yes` it makes a new drive of a blank volume; with
  `format = no` it keeps what a \$disk volume holds (a drive set up
  before, here or on another computer);
- creates the cache on the file system `cache_dir` names, which must be on
  an SSD: `/` puts it in `/var/lib/cachedisk`, another mount point in a
  `cachedisk` folder at its top;
- installs and starts the service (step 6);
- on a new drive, makes an ext4 file system (`file_system = xfs` makes XFS)
  that the account that ran sudo owns, with no space kept for root,
  labelled with the drive's name (`label = ...` gives another);
- mounts it at `mount_at` with `nosuid,nodev`, and at every boot
  (`at_startup = no` mounts it only when asked). The folder must be new or
  empty, under folders only root can change, and outside the system's
  folders and home folders: `/mnt/data` or `/srv/data`, say;
- lets the account that ran sudo mount and unmount the drive without a
  password (see below).

If a step fails, setup undoes the steps before it. An erased volume stays
erased, and setting up again with `format = no` uses it.

To erase a volume that holds data, run `sudo cachedisk setup-erase` with
`format = yes` (and `erase_other_data = yes` for data that is not a \$disk
volume). Plain `setup` run with sudo in a terminal may erase too; run
through pkexec, as the app runs it, it refuses, because its password prompt
does not say that it erases. Through pkexec, `setup-erase` erases only as
the packaged `/usr/bin/cachedisk`, the one program whose prompt says so.

Then:

| Command | What it does |
| --- | --- |
| `cachedisk unmount data` | Unmounts the drive and stops its service. It is refused while a program has a file open on the drive, and says which. |
| `cachedisk mount data` | Starts the service and mounts the drive. |
| `sudo cachedisk allow-mount data` | Lets the account that runs sudo mount and unmount the drive without a password. |
| `sudo cachedisk resize-cache data` | Writes everything back to the NAS, then gives the drive a new, empty cache. The request on standard input has `name`, `cache_size`, and maybe `log_size` and `cache_dir`. |
| `sudo cachedisk grow data` | After the volume was made bigger on the NAS, grows the drive to fill it, and its ext4 or XFS file system with it. |
| `sudo cachedisk remove data` | Writes everything back to the NAS, removes the service, and deletes the settings and the cache (`delete_cache = no` on standard input keeps the cache). The volume keeps everything. |

For a command that needs only the drive's name, the name on the command
line is the whole request.

### Mounting without a password

The drive's `mount_users` setting names the accounts that may mount,
unmount and prefetch it without a password: `mount_users = alice, bob`.
`cachedisk service install` turns it into a polkit rule,
`/etc/polkit-1/rules.d/49-cachedisk-data.rules`, that lets those accounts
start and stop this drive's units and nothing else, then asks polkit to
make sure that it works. After changing the line by hand, run `sudo
cachedisk service install -c FILE` again. For those accounts, `cachedisk
unmount` stops the drive through `cachedisk-data.stop.service`, which runs
`cachedisk stop`. The rule needs polkit 0.106 or newer: Ubuntu 22.04 has
0.105, so there mounting needs sudo.

### Password prompts

Each command has its own polkit action (`io.github.zaidqureshi.cachedisk.setup`
and so on), which the packages install. So `pkexec cachedisk setup data
TARGET` asks for an administrator's password with a message that says
what the command does and shows its command line. Run through pkexec, a
command must name the drive after it (and setup the volume too: the
iSCSI target, the disk or partition such as `/dev/sdb1`, or the NBD
export's URI, as `cachedisk volumes --json` gives it in `named`), and
refuses a request for any other.

## 3. Configure

`/etc/cachedisk/data.conf`, for example:

```
# The NAS volume: its serial number, target and portal, and the login.
nas_serial = 0123456789abcdef
nas_target = iqn.2005-10.org.freenas.ctl:cachedisk-data
nas_portal = 192.0.2.10
nas_chap_user = cachedisk
nas_chap_secret_file = /etc/cachedisk/data-nas-chap.txt

# The cache on the SSD, and its write log (0 = write-through).
cache_path = /var/lib/cachedisk/data-cache.bin
cache_size = 200G
log_size = 8G

name = data
names = cachedisk
```

Put the NAS's CHAP secret (12 to 16 characters) alone in
`nas_chap_secret_file`, readable only by root (`chmod 600`).

`cache_path` may also be a partition (`/dev/disk/by-partuuid/...`): the
cache then takes all of it, and nobody can mount it while \$disk uses it.

## 4. Prepare the volume and the cache

```
sudo cachedisk cache-create -c /etc/cachedisk/data.conf
sudo cachedisk image-format -c /etc/cachedisk/data.conf --yes-destroy-data --label data
```

`image-format` wipes the NAS volume. `cache-create` reserves the cache
file's space up front; for a partition it needs `--replace` to confirm
that everything on it goes.

## 5. Serve, format and mount

```
sudo cachedisk serve -c /etc/cachedisk/data.conf
```

It prints `serving the disk as /dev/nbd0` once the drive is there. In
another terminal, the first time only:

```
sudo mkfs.ext4 /dev/nbd0
```

Then mount it as any disk: `sudo mount /dev/nbd0 /mnt/data`.

## 6. Run it as a service

Once the drive works, let systemd serve it from boot and mount it. Unmount
it and stop the console serve first (`sudo cachedisk stop -c FILE`), then:

```
sudo cachedisk service install -c /etc/cachedisk/data.conf --start --mount /mnt/data
```

This writes the following, and `sudo cachedisk service uninstall -c FILE`
removes it all again (the cache and the NAS volume stay as they are):

- `/usr/local/bin/cachedisk`, the program the service runs (a copy of the
  one you ran; a packaged `/usr/bin/cachedisk` runs as it is, no copy).
- `cachedisk-data.service`, which serves the drive from boot.
- With `--mount DIR`: `mnt-data.mount`, which mounts the drive at DIR once
  it is served (`--mount-options OPTS` sets the options), and a drop-in
  that lets this mount wait for the drive for as long as the NAS takes.
- A udev rule that names the drive `/dev/cachedisk/data`, whatever its
  `/dev/nbdN` number. Use that name in your own scripts.
- `cachedisk-data.stop.service`, which runs `cachedisk stop` when an
  account that `mount_users` names unmounts the drive, and with
  `mount_users` the polkit rule that lets those accounts do it (see
  Mounting without a password).

The service runs as root and does what its configuration says, so the
configuration file and its folders must be writable by root only.

What the service does:

- It starts at boot without holding the boot up. While the NAS is away it
  waits, and `systemctl status cachedisk-data` says why; until the drive is
  served, `systemctl is-system-running` says `starting`. Its log is in
  `journalctl -u cachedisk-data`.
- If serve crashes, systemd starts it again within seconds and it takes
  the device back: the mount stays, and programs only see a pause. A
  watchdog ends a serve that hangs for a minute, and the same happens.
- `sudo cachedisk stop -c FILE` stops it, and is refused while the drive is
  mounted or open. A plain `systemctl stop cachedisk-data` is refused
  outright, so that nobody pulls the drive by accident.
  `sudo cachedisk service start -c FILE` starts it again, with its mount.
- At shutdown, systemd unmounts the drive, then stops the service. If
  something still holds the drive then, serve has its file system write
  everything it holds into the cache before it lets the drive go. Nothing
  written is lost; the file system replays its journal at the next mount.
- To upgrade, run `sudo cachedisk service install -c FILE` with the new
  program, then `sudo cachedisk service restart -c FILE`: the new program
  takes the drive over without an unmount.
- serve locks its memory and tells the kernel that it writes a disk for
  it, so that a machine short of memory can still write to the drive.

## Everyday use

- `cachedisk status -c FILE` shows what serve is doing: the device, where it
  is mounted, the NAS link, the cache and how much of the write log is
  not yet on the NAS.
- `sudo cachedisk stop -c FILE` takes the device away and stops serve; it
  is refused while the drive is mounted or open, and says by whom.
  Unmount first. Writes still in the log go to the NAS at the next start.
- `sudo cachedisk detach -c FILE` does the same and first writes everything
  back to the NAS, so the volume no longer depends on this cache.
- If serve crashes or is killed, the drive stays mounted: the kernel holds
  its requests for up to two minutes, and the next `cachedisk serve` takes
  the device back where it was (the service does this by itself).
- If the NAS goes away, writes keep going into the SSD's write log while
  it has room, and reads the cache cannot answer wait for the NAS. After
  `nas_fail_fast` seconds (default 120) they fail with an I/O error.
- Do not put swap on the drive.
- `sudo cachedisk prefetch FOLDER` loads a game or folder into the SSD cache
  ahead of use: it finds the files' blocks on the drive (ext4 and XFS, on
  the drive or a partition of it) and serve fetches them in the
  background at the NAS's lowest priority. Files it cannot map (btrfs,
  LVM or LUKS on the drive, small files kept inside their inode) are read
  through the file system instead. Add `-c FILE` for a drive whose
  configuration is not in /etc/cachedisk. `--status` shows the jobs, and
  Ctrl+C or `--cancel` stops one.
- `sudo cachedisk games` lists the Steam games on the drives being served,
  with their size and how much of each is on the SSD, and `sudo cachedisk
  prefetch --game NAME` (a name or an app id) loads one with its workshop
  items, shader cache and Proton prefix. Libraries are found up to three
  folders deep on the drive; `--library DIR` names another.

## Speed

Reads that the SSD cache holds go from the cache file to the kernel over
the socket pair. How fast that goes depends on a few settings; the
defaults suit most machines:

- `cpu_latency_us = auto`: while requests come in, serve asks the CPUs,
  through `/dev/cpu_dma_latency`, to stay in their lightest idle state,
  and lets go a second after the last request. Each request passes
  through several threads, and waking a CPU from a deep idle state took
  longer than the read itself. `off` lets the CPUs sleep deeply, which
  saves some power while the drive is busy; a number sets the limit in
  microseconds instead.
- `workers = 32`: threads that read the cache at once, and as many again
  for writes.
- `reply_batching = yes`: replies of up to 64 KiB that are ready while
  another one is being sent go out together, in one call; larger replies
  are sent by the threads that read them, in turn.
- `nbd_send_buffer = 4M`: serve's side of each socket takes a 1 MiB reply
  whole.
- `direct_reads = yes` (Linux 5.11 or later): a read whose data is all in
  the SSD cache, in whole 4 KiB blocks and none of it waiting in the write
  log, is read from the cache file by the kernel, through an io_uring,
  and answered by a thread of the connection's own, with no worker in
  between. The connection's thread hands the kernel the reads of every
  request it has taken in, in one system call, and the replies of the
  reads that end together go out in one call too. `direct_reads_max`
  limits how many are in flight on a connection (16 by default); past it
  reads go to the workers, as do all of them where io_uring is missing or
  forbidden (some containers forbid it; serve says so when it starts). A
  read of more than 64 KiB is read directly only while at most one other
  request is in flight: with more, the workers send large replies faster,
  each copying its own into the socket, where one thread of the
  connection's would copy them all. The statistics lines count these reads
  as `direct reads`, and the large ones left to the workers as `large ones
  to the workers with others in flight`.

`nbd_connections = 4` (the default is 1) gives the kernel four sockets
instead of one, each with its own receiving thread. Programs that read
with several threads at once go faster; one program reading alone does
not. The catch: with more than one connection, a request in flight when
serve restarts (after a crash, an upgrade or `service restart`) comes back
only after `nas_fail_fast + nas_wait + 30` seconds (165 by default)
instead of 5. The kernel's driver sends such a request again only when its
timer runs out, and with several connections that timer has to outlast
the longest wait for the NAS.

On a test machine (20 Arm cores, an NVMe SSD, Linux 6.17), reads of
cached data through `/dev/nbd0`, next to the same reads from a file on the
SSD (fio with direct I/O except in the last row; averages of 3 rounds),
before direct reads:

| Test | Before these settings | Defaults of 0.4.0 | nbd_connections = 4 | File on the SSD |
|---|---|---|---|---|
| 4 KiB random, queue depth 4 | 9,298 IOPS | 53,699 IOPS | 54,906 IOPS | 82,525 IOPS |
| 4 KiB random, queue depth 32 | 119,339 IOPS | 254,106 IOPS | 257,913 IOPS | 313,922 IOPS |
| 4 KiB random, 4 jobs at queue depth 32 | 123,649 IOPS | 307,466 IOPS | 305,524 IOPS | 843,737 IOPS |
| 1 MiB sequential, queue depth 8 | 2,484 MiB/s | 4,831 MiB/s | 5,043 MiB/s | 7,038 MiB/s |
| 1 MiB sequential, 4 jobs at queue depth 8 | 1,922 MiB/s | 5,019 MiB/s | 6,115 MiB/s | 6,499 MiB/s |
| 1 MiB sequential through the page cache | 1,005 MiB/s | 2,316 MiB/s | 2,307 MiB/s | 2,908 MiB/s |

Direct reads off and on, on the same machine in one run (averages of 3
rounds):

| Test | `direct_reads = no` | Defaults, with direct reads |
|---|---|---|
| 4 KiB random, queue depth 4 | 53,931 IOPS | 55,190 IOPS |
| 4 KiB random, queue depth 32 | 251,757 IOPS | 255,627 IOPS |
| 4 KiB random, 4 jobs at queue depth 32 | 306,089 IOPS | 390,911 IOPS |
| 1 MiB sequential, queue depth 8 | 4,806 MiB/s | 4,605 MiB/s |
| 1 MiB sequential, 4 jobs at queue depth 8 | 4,988 MiB/s | 4,987 MiB/s |
| 1 MiB sequential through the page cache | 2,258 MiB/s | 3,344 MiB/s |

With direct reads serve used about 30% less CPU for 4 KiB reads at queue
depth 4 and 32 (66% of a core against 92%, 272% against 380%). An earlier
run with no limit per connection and every large read read directly got
330,908 IOPS from the 4 jobs and lost about 30% on 1 MiB reads (3,546 MiB/s
at queue depth 8), hence the limit of 16 and the rule for large reads.

Direct reads against the workers, on a 4-core virtual machine with the
cache on a block device in memory (read with direct I/O), from a client
that keeps a number of 4 KiB reads in flight on one connection (3 rounds
of 3 seconds): about the same at queue depth 1, 10% more reads at queue
depth 4 with 11% less CPU, 1.36 times the reads at 32 and 1.08 times at
128. There, with few cores, no limit (`direct_reads_max = 0`) did better
at depth, 1.66 times at 32 and 1.63 times at 128, while on the 20-core
machine above the limit of 16 did better (390,911 IOPS from the 4 jobs
against 330,908 with no limit): with cores to spare, the workers add to
the direct reads. 1 MiB reads at queue depth 8 go to the workers (the rule
for large reads) and are as fast as before. This test runs inside serve's
own tests, by hand: `BENCH_CACHE=/dev/loop0 cargo test -p cachedisk
--release bench_cached_reads -- --ignored --nocapture` (its settings are
in its comment).

`scripts/speed-linux.sh` measures a machine the same way and compares
settings side by side (`VARIANTS`, in the script's header).

## Moving from nasdisk

\$disk was called nasdisk up to version 0.2. A drive that nasdisk set up
keeps running as `nasdisk-NAME.service` until it is moved:

```
sudo cachedisk migrate          # says what it would do
sudo cachedisk migrate --yes    # does it
```

For each drive, `migrate` unmounts and stops it (refused while a program
has a file open on it), renames the folders named nasdisk that hold its
files (`/etc/nasdisk` and `/var/lib/nasdisk`, or one in `/var/cache`,
`/var/log`, `/opt`, `/srv`, `/usr/local/etc` or `/usr/local/var`) to
cachedisk, and changes the paths in its settings. It adds `names = nasdisk`
to them, so the drive keeps its NBD backend name and `/dev/nasdisk/NAME`
(and gets `/dev/cachedisk/NAME` as well). Then it installs
`cachedisk-NAME.service` with a mount unit where the old one mounted the
drive, each starting at boot if the old one did, and mounts the drive
again. If a step fails, what was done is undone and the drive runs as
before. Last, nasdisk's units, udev rule and `/usr/local/bin/nasdisk` go.
If nasdisk came from a package, remove that package afterwards (`sudo apt
remove nasdisk`, `sudo dnf remove nasdisk` or `sudo pacman -R nasdisk`).

## Uninstalling

```
sudo umount /mnt/data
sudo cachedisk detach -c /etc/cachedisk/data.conf
sudo cachedisk service uninstall -c /etc/cachedisk/data.conf
```

Then delete the cache file and `/usr/local/bin/cachedisk` (or remove the
`cachedisk` and `cachedisk-app` packages). The data stays
on the NAS volume; to use it again, set \$disk up with the same volume
and skip `image-format`. `sudo cachedisk remove data` does all of this but
the last step.

## Testing on a Linux machine

`scripts/e2e-linux-nbd.sh` runs \$disk end to end through the kernel's
NBD driver: kill serve during a copy, stop while mounted, warm start, NAS
outages, detach and a cold start, and a prefetch into an empty cache, with
every file checked by hash and the speeds reported. By default `cachedisk ram-target` stands in for the NAS;
with `NAS_SETTINGS` (a file of `nas_*` lines) and `WIPE_NAS_VOLUME=yes` it
uses a real NAS volume, and refuses one that holds anything but a blank
disk or an earlier run of the test. The script's header lists its
settings. `scripts/prefetch-linux.sh` takes the same settings and times
prefetch on ext4 and XFS partitions of the drive: a cold read from the NAS,
the prefetch, and the read after it. `scripts/e2e-linux-docker.sh` runs
either (`SCRIPT=prefetch-linux.sh`) in a throwaway container.

`scripts/e2e-linux-docker.sh` runs the same test in a throwaway
privileged Docker container that builds \$disk itself, for a machine on
which nothing should be installed; the machine needs Docker and an nbd
module for its kernel. The container has its own network, so the NAS
outage it causes never touches the machine's firewall.

`scripts/e2e-linux-service.sh` tests the service: install and mount, the
refused stops, a crash, a restart in place, the watchdog, a shutdown with
a file open on the drive, a start while the NAS is away for longer than
systemd waits for a device, detach and uninstall. It installs into `/etc`
and `/usr/local/bin` and removes everything at the end, and refuses a
machine where \$disk is installed already. It takes `NAS_SETTINGS` and
`WIPE_NAS_VOLUME=yes` as the first test does; its low-memory step (swap
off, nearly all memory held) runs only with the stand-in NAS, or with
`STRESS_TEST=yes`.

`scripts/e2e-linux-setup.sh` tests the commands the app runs, through
pkexec and polkit as the app runs them: setup on a blank volume, mounting
and unmounting without a password (and the refusals: another account, a
busy drive), prefetch through the control channel, allow-mount, grow,
resize-cache, remove, setup that keeps a volume, a setup that fails and
undoes itself, and setup-erase. It adds two accounts and a polkit rule that
stands in for the password prompts, installs into `/usr/bin` and `/etc`,
removes everything at the end, and refuses a machine where \$disk is
installed already.

`scripts/e2e-linux-reboot.sh` restarts the machine with the drive mounted
and in use: `prepare` installs the service, writes data (some of it left
unsynced in the page cache), starts programs that use the drive, and asks
systemd to restart; `check`, after the restart, looks at how serve
released the drive at the shutdown, waits for the drive and its mount to
come back by themselves, checks every file and the file system, and
removes everything. It needs a NAS volume on another machine
(`NAS_SETTINGS`). CI runs it in a virtual machine that really restarts,
with `scripts/e2e-linux-reboot-vm.sh`.

`scripts/build-linux-docker.sh` builds \$disk in a throwaway Docker
container, for a machine without Rust.
