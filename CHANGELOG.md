# Changelog

## Unreleased

- The code in `crates/` was rewritten to be shorter (with NVlabs' nanolize).
  Commands, settings, messages, on-disk formats and protocols are meant to
  be exactly as before, and every existing test passes unchanged.
- Backends: where a drive's data lives is now its backend's, behind one
  interface in the code (`crates/cachedisk/src/backend`), so that other
  kinds of volume can be added. The NAS volume over iSCSI is the `iscsi`
  backend and a file the `file` one; both work as before. A drive's
  settings may say `backend = iscsi` or `backend = file`; without it,
  `nas_serial` makes an iSCSI drive and `nas_path` a file one, so every
  settings file written so far reads the same. With a `backend` line, a
  setting of another backend is an error. `volume_wait` and
  `volume_fail_fast` are other names for `nas_wait` and `nas_fail_fast`.
- New commands: `cachedisk backends` lists the backends, their settings
  and what setup asks for each; `cachedisk volumes iscsi --nas-portal
  ADDRESS` lists the volumes a NAS offers, as `nas-find` does (which
  stays). Both take `--json`, for the app.
- `drives --json` and the status file also give each drive's `backend`
  and `volume` (its ID: the iSCSI volume's serial number, the file's
  path); the status file also gives `nas_portal` or `nas_path`. A setup
  request may say `backend = iscsi`.
- New backend `disk`: a drive's data on a partition of another disk of
  the same computer (an internal SSD or hard disk, a USB disk) in place
  of a NAS volume, on Windows, Linux and macOS. The partition has
  cachedisk's own GPT partition type (1CBECC3D-430E-450E-B7CC-65076847DD58)
  and the name "cachedisk NAME", and the drive finds it by its unique
  GUID (`disk_partition`), whichever port the disk is on. Windows writes
  through the disk only inside the partition, which gets no drive letter
  and no volume; Linux opens it exclusively (`O_EXCL`); macOS opens its
  raw node with an exclusive lock and flushes the disk's own cache
  (`DKIOCSYNCHRONIZE`). A disk that is pulled out and plugged in again,
  or that fails requests for a while, is opened again, as a NAS that comes
  back; until then, writes wait in the write log as they do for the NAS.
- `cachedisk volumes disk` lists where a drive can go: free space on a
  disk, a disk to be used whole, a partition to be replaced, and the
  partitions of earlier drives, with what each would erase. It never
  offers the disk the computer runs from, and refuses what is in use (a
  mounted file system, swap, LVM, RAID or encryption). On Windows and
  Linux, setup (`backend = disk` with the `disk_pick` that `volumes`
  gave) makes the partition with the system's own tools and deletes it
  again if setup fails; removing a drive leaves its partition and its
  data, which a later setup can take back. On macOS, setup does not make
  partitions yet: `diskutil addPartition` makes one of cachedisk's type.
- New command `cachedisk backend-check -c CONFIG`: tests the volume a
  drive's settings name, through its backend, against what cachedisk
  needs of a volume: its sizes; that reads and writes land where they
  should (the first and the last sector, 2 MiB in one request, single
  sectors, buffers that are not aligned); 16 threads at once, with their
  sectors side by side; flushes, flagged when they take no longer than a
  write (as when they do not reach stable storage); opening it again; and
  trims. With `--outage` it also asks you to cut the volume off and bring
  it back, and checks that calls fail meanwhile and that it opens again
  with what was flushed. It writes to the volume: it refuses one that
  holds data unless given `--yes-destroy-data`, and writes zeros where it
  wrote at the end. The iSCSI, disk, nbd and file backends pass it (nbd
  with nbdkit and qemu-nbd); whoever writes another backend runs it until
  it passes.
- New backend `nbd`: a drive's data on an export of an NBD server
  (nbdkit, qemu-nbd, nbd-server or any other that speaks the Network
  Block Device protocol), so that cachedisk reaches storage it has no
  backend of its own for, on Windows, Linux and macOS. `nbd_address`
  names the server (`host[:port]`, port 10809 by default, or on Linux and
  macOS `unix:/path`), `nbd_export` the export (the server's default one
  without it). The export must take flushes; one that is read-only or
  needs requests of more than 4 KiB is refused, and trims go out only if
  the server takes them. Requests share one connection, many in flight,
  in pieces no larger than the server takes. A server that goes away is
  an outage, as a NAS that goes down: writes wait in the write log, and
  the drive connects again once the server is back. No timer cuts a
  connection the server still holds writes of; after a connection ended
  with writes in flight, and after start, writes wait `nbd_settle`
  seconds (5) first, since a server can carry out a write after its
  client is gone: nbdkit and qemu-nbd both let such a write land after a
  newer one sent on a new connection, in a test with a backend whose
  writes took 1.5 s. `cachedisk volumes nbd --nbd-address ADDRESS` lists
  the exports and what each holds; setup takes `backend = nbd` with
  `nbd_address` and `nbd_export`. NBD has no login and is not encrypted
  here: the server belongs on this computer or a network you trust, and
  `volumes` warns about any other.
- Guides: [docs/backends.md](docs/backends.md) (the backends, their
  settings, `backend-check`, and how to write a backend),
  [docs/disk.md](docs/disk.md) (a drive on a disk of the same computer)
  and [docs/nbd.md](docs/nbd.md) (a drive on an NBD export, with servers
  to use and the settle time), also on the website.
- Messages and the status file of a drive on a disk say "disk partition"
  and "disk" where a NAS drive's say "NAS volume" and "NAS". On Linux,
  the service of a drive on a disk does not wait for the network.
- The app: Add a drive asks first where the drive is kept (a NAS volume
  over iSCSI, a disk partition, an NBD export: what `cachedisk backends`
  offers, with the questions each one asks; a CHAP secret only once there
  is a CHAP user name), then lists what `cachedisk volumes` found there:
  what each holds, what picking it erases, what to think twice about, and
  why one cannot be picked. Secrets go to `volumes` on its standard input.
  The Drives page and Manage say which volume holds each drive, and say
  "disk" or "NBD server" where a NAS drive's say "NAS". The demo has a
  drive on a disk partition, the disks of a computer and an NBD server.
  This is so on Linux too, where the password prompts now say "volume"
  where they said "NAS volume", and name the disk, partition or NBD
  export on the command line as they name an iSCSI target.
- `volumes --json` suggests a name for a drive on each volume (`name`),
  and gives what setup's command line names it by (`named`);
  the status file and `drives --json` also give `volume_about` (the
  volume in a few words, such as the iSCSI target and portal), `noun` and
  `place`. `volumes iscsi` checks that a CHAP secret has 12 to 16
  characters before it logs in, and counts a drive set up by cachedisk
  0.4 or before as using its volume.
- macOS: a cache on a raw device node (`/dev/rdiskN`) could not be
  flushed (`ENOTTY`); it is now flushed with `DKIOCSYNCHRONIZE`.
- Linux: direct reads of cache hits, as on Windows. A read whose data is
  all in the SSD cache is read from the cache file through an io_uring
  (Linux 5.11 or later) and answered by the connection's own completion
  thread, with no read worker in between; the connection's thread hands
  the kernel the reads of all the requests it has taken in with one
  system call, and the replies of reads that end together go out in one
  call. On by default (`direct_reads`), at most 16 in flight per
  connection, as on Windows (`direct_reads_max`); a read of more than
  64 KiB is read directly only while at most one other request is in
  flight, since with more the workers send large replies faster. Where
  io_uring is missing or forbidden the workers read, as before. On a
  20-core Arm machine with an NVMe SSD (fio, averages of 3 rounds),
  against `direct_reads = no`: 4 KiB reads from 4 jobs at queue depth 32,
  390,911/s against 306,089; 1 MiB reads through the page cache,
  3,344 MiB/s against 2,258; 4 KiB reads at queue depth 4 and 32, 2% more
  with about 30% less CPU; 1 MiB reads with direct I/O about the same.
- macOS: `scripts/speed-macos.sh` measures reads of cached data through
  the drive and compares settings. On GitHub's Macs 32 workers showed no
  clear gain over 8, which stays the default.
- Docs: Windows' worker loopback mode with `iscsi_connections = 4`
  (install.md, Configure). On a Windows 11 PC it made cached reads about
  a third faster than 0.4.0's defaults (4 KiB at QD8 53,731 reads/s
  against 39,062; 1 MiB at QD8 6,355 MiB/s against 4,660), at a higher
  CPU cost for deep queues. It is a Windows-wide setting for IPv4
  loopback; the guide shows how to switch and how to go back.
- Windows: a drive with `iscsi_connections` above 1 is listed with its
  volumes again. Its status says "logged in, disk 5, 4 of 4 connections",
  and the disk number was read only when nothing followed it, so
  `drives` listed the drive with no volumes: the app showed it without
  its letter, label and space, and without its Prefetch card, `games`
  found no games on it, and `prefetch --game` said it was not being
  served. Grow read the number the same way: on such a drive it grew the
  drive but not its file system ("the service does not say which disk it
  is"). Setup now reads it the same way too.
- Setup and resize refuse a write log that leaves the cache less room for
  cached data than the log holds, before they change anything, and say
  the biggest log that fits: a little under half of the cache, since the
  cache also holds its map (1022 MiB for a 2 GiB cache). Before, setup
  took a log of exactly half the cache, which `cache-create` then
  refused, after setup had made the drive's partition (it removed it
  again). The app's write log slider stops there too: 3 GiB for an 8 GiB
  cache, not 4.
- The messages of a drive on a disk or an NBD server name it: "disk link
  down: cannot open the disk partition again: ...", "the NBD server did
  not answer within 15.0 s", where they said NAS. A drive on a NAS volume
  says what it said before, except "the NAS volume" where it said "the
  NAS disk". The statistics lines keep their counters' names.
- The \$disk app comes to Linux, as the `cachedisk-app` package (.deb,
  .rpm and Arch, x86-64 and ARM64) beside the program's, with a menu entry
  and icon. It sets drives up, mounts and unmounts them, resizes their
  cache, grows and removes them; each change runs `cachedisk` through
  pkexec, so the desktop's password prompt says what it does, and mounting
  a drive you set up asks for nothing. A new drive gets ext4 or XFS and a
  folder such as `/mnt/NAME`. The app is light or dark as the desktop is set,
  draws GNOME's title bar on Wayland and keeps to one window. The Linux
  archives hold it too; run from there, its password prompt is polkit's
  generic one, so erasing a volume that holds data is left to `sudo
  cachedisk setup-erase` in a terminal (through pkexec, `setup-erase` now
  erases only as the packaged `/usr/bin/cachedisk`).
- A change (setup, remove, resize-cache, grow, migrate) no longer stops
  part way when nothing reads what it prints any more, as when the app's
  window closes while it runs, on Linux and Windows: it finishes, or
  undoes what it did, as it would have.

## 0.4.0

Faster cached reads on Windows: with the new defaults, 4 KiB reads at
queue depth 8 from the SSD cache are twice as fast as with 0.3.0, and
the connection's 8 to 32 ms stalls are half as frequent.

- Windows: new defaults for the loopback connection to the initiator:
  a 60 us gap between sends (`tcp_send_gap_us`, new), no coalescing
  (`tcp_coalesce_us = 0`, was 100; it stays 100 when the gap is turned
  off), 32 read workers (`workers`, was 8) and direct reads of cache hits
  (`direct_reads`, new), at most 16 in flight per connection
  (`direct_reads_max`). A drive whose configuration sets any of these
  keeps its value. On a Windows 11 PC (DiskSpd, random reads from the
  SSD cache, averages of two rounds), against 0.3.0's defaults: 4 KiB at
  QD1 9,075 reads/s (7,281), QD4 24,636 (25,677), QD8 41,879 (20,935;
  p99 0.28 ms, was 9.6 ms), QD32 93,325 (69,034); 64 KiB at QD8
  1,568 MiB/s (1,134); 1 MiB at QD8 4,780 MiB/s (4,309). From 4 threads
  at QD32, 4 KiB reads went from 103,489/s to about 211,000 with the
  limit of 16 direct reads (one round).
- Linux gets the commands the app runs to set up and look after a drive:
  `cachedisk setup` (and `setup-erase`), `mount`, `unmount`, `allow-mount`,
  `resize-cache`, `grow` and `remove`. Each takes its request on standard
  input (for those that need only the drive, its name on the command
  line will do) and prints each step, then `done:` or `error:`. Setup
  writes the drive's settings to /etc/cachedisk (the NAS secret in a file
  of its own that only root reads), puts the cache in /var/lib/cachedisk
  or a `cachedisk` folder on another SSD, makes a new \$disk volume where
  asked, installs and starts the service, makes an ext4 (or XFS) file
  system on a new drive, owned by the account that asked, and mounts it
  with nosuid and nodev in a folder only root can change. If a step fails,
  the steps before it are undone (an erase stays done).
- Each of those commands, `prefetch` and `migrate` has a polkit action of
  its own, which the Linux packages install: run through pkexec, as the
  app will, the password prompt says what the command does and shows its
  command line, which must name the drive (and for setup the volume). Run
  that way, plain `setup` erases nothing that holds data; `setup-erase`
  may.
- A drive's new setting `mount_users` names the accounts that may mount,
  unmount and prefetch it without a password. Setup puts the account that
  asked there, and `sudo cachedisk allow-mount NAME` adds the account that
  runs it. `cachedisk service install` turns it into a polkit rule that
  lets those accounts start and stop that drive's units and nothing else,
  and checks with polkit that it works (polkit 0.106 or newer: not Ubuntu
  22.04); unmounting stops the drive through the new
  `cachedisk-NAME.stop.service`. The drive's control channel lets them in
  too.
- Windows: when the app asks cachedisk to erase a NAS volume or to remove a
  drive, cachedisk asks once more, in a Yes/No box of its own, before it
  does.
- New setting `direct_reads` (iSCSI; yes on Windows, no elsewhere):
  reads whose data is all in the SSD cache are read from the cache file
  by the connection's own threads, with asynchronous I/O (an I/O
  completion port on Windows), and answered from there, without a worker
  thread in between; the pieces of a large read are read at once. A read
  that fails there is served the usual way, from the NAS. The statistics
  lines count them as `direct reads`. Past `direct_reads_max` direct
  reads in flight on a connection (16 by default, 0 for no limit), reads
  go to the read workers, which read in parallel, and the statistics
  lines count them as `more to the workers past the limit`: with one
  thread starting every direct read, 4 threads x QD32 stopped at about
  164k reads/s on the test PC with no limit.
- New setting `tcp_send_gap_us` (iSCSI; 60 on Windows, 0 elsewhere): the
  least time between two sends of responses on a connection, while the
  responses that become ready join the next one; a batch of 256 KiB or
  more goes at once. On Windows' loopback, responses landing while the
  initiator sends its next commands stall its connection for 8 to 32 ms.
  The statistics lines count the waits as `waits for the send gap`.
- Write-back: a write whose record reached the SSD before an earlier one
  now waits for that one alone. Before, every record that landed woke
  every waiting write, which then went back to sleep.
- New command `cachedisk bench-write FOLDER`: writes through the write log
  into a scratch cache file, with the NAS volume in memory, and reports
  writes per second, latency inside the engine (with the writes of 1, 4
  and 15 ms or more counted), waits for log order and space, and SSD
  flushes.

## 0.3.0

nasdisk is now $disk; the program is `cachedisk`. Drives set up with
nasdisk keep working as they are; `cachedisk migrate` moves them over.

- nasdisk is now **\$disk**, said "cache disk". What people type or the
  system stores is called cachedisk: the programs `cachedisk` and
  `cachedisk-app`, the services `cachedisk-NAME` (Windows),
  `cachedisk-NAME.service` (Linux) and `io.github.zaidqureshi.cachedisk.NAME`
  (macOS), the folders `C:\Program Files\cachedisk`,
  `%ProgramData%\cachedisk`, `/etc/cachedisk` and `/var/lib/cachedisk`, the
  release files and the repository, github.com/ZaidQureshi/cachedisk.
- `cachedisk migrate` moves the drives nasdisk set up: it stops each one
  (refused while a program has it open), renames the folders named nasdisk
  that hold its settings and cache to cachedisk (a large cache moves at
  once), changes the paths in its settings, installs its service under
  the new name with the old one's start at boot (and on Windows its
  permissions), and mounts it again. If a step fails, what was done is
  undone. Then nasdisk's services and program go; on Windows the \$disk
  app is installed in place of nasdisk's. Without `--yes` it only says
  what it would do. `cachedisk drives` lists the drives still to move, and
  the app offers to move them and moves this account's own settings (its
  `app.conf`, and on Windows the icon by the clock's start at sign-in).
- New drives get cachedisk's names, and drives set up before keep
  nasdisk's, so Windows sees the same disk at the same letter and the NAS
  the same initiator: the setting `names = cachedisk | nasdisk` picks the
  iSCSI names (`iqn.2026-12.local.cachedisk:NAME`, the initiator
  `iqn.2026-12.local.cachedisk.client:HOST`), the disk's vendor (CACHEDSK),
  product and serial number (CACHEDISK...), and on Linux the NBD backend
  name and the device link (`/dev/cachedisk/NAME`; a drive with nasdisk's
  names has `/dev/nasdisk/NAME` too). `setup` and the guides' example
  settings have `names = cachedisk`; settings without it are taken as
  nasdisk's. The formats of volumes, caches and write logs do not change.
- Steam games: `cachedisk games` lists the Steam games on the drives being
  served, most recently played first, with each game's size and how much
  of it is on the SSD; `cachedisk prefetch --game NAME` (a name or a Steam
  app id) loads one with its workshop items and shader cache (and its
  Proton prefix on Linux). Libraries are found on the drives themselves,
  without Steam, a sign-in or the registry. `--drive NAME` picks a drive
  by name for `games` and `prefetch`.
- The app prefetches: a Prefetch card on a drive's Manage screen lists
  its Steam games, each with a bar of how much is on the SSD and a
  Prefetch button, prefetches a folder chosen from the drive, and shows
  the job with Cancel. The icon by the clock shows a prefetch under way
  and says when a game is on the SSD.

## 0.2.0

The first published release. (Version 0.1.0 was tagged but never
published; everything in it is here.)

- Faster cached reads on Windows: the cache file is read with several
  requests in flight, answers that are ready together go out in one send
  (`tcp_coalesce_us`), sends are cut at 256 KiB (`tcp_send_chunk`), and
  the loopback connection gets an 8 MiB send buffer. 4 KiB reads at queue
  depth 4 went from about 12,000 to 25,000 a second, 1 MiB reads from
  about 1,000 to 4,400 MiB/s.
- Faster cached reads on Linux and macOS: one shared work queue that wakes
  the most recently idle thread, small replies batched into one send, a
  4 MiB send buffer on each NBD connection, 32 NBD workers, and on Linux
  the CPUs kept out of their deep idle states while requests are in
  flight (`cpu_latency_us`). 4 KiB reads at queue depth 4 went from 9,300
  to 54,000 a second, 1 MiB reads from 2,500 to
  4,800 MiB/s.
- Settings for several connections: `nbd_connections` (Linux, kernel to
  serve) and `iscsi_connections` (MC/S, Windows' initiator to serve); both
  default to 1.
- Linux packages: .deb (Debian, Ubuntu), .rpm (Fedora, RHEL and its
  rebuilds) and Arch Linux packages, installed and run on each of those
  distributions before a release is drafted. A packaged nasdisk's service
  runs /usr/bin/nasdisk, so package upgrades reach it.
- `scripts/speed-linux.sh`: the cached-read speed test on Linux, against
  a RAM disk target or a real NAS volume.
- Performance results in the README and on the website.

- User-mode iSCSI target on 127.0.0.1 for the Windows inbox initiator; no
  kernel driver.
- SSD read cache (file or partition), warm after a clean restart.
- Optional write-back with an ordered, crash-consistent write log.
- Windows service: starts at boot, logs in to the NAS, rides out NAS
  reboots and network drops, clean preshutdown, detach, status command,
  event log and alerts.
- TRIM passed through to the NAS.
- Prefetch: `nasdisk prefetch FOLDER` loads a game or folder into the SSD
  cache ahead of use; the service fetches it in the background at the
  NAS's lowest priority and keeps it like data used often. Ranges come
  from NTFS on Windows and from ext4 and XFS on Linux; elsewhere the files
  are read through.
- Linux client (experimental): an iSCSI initiator built into nasdisk, the
  drive as `/dev/nbdN` through the kernel's NBD driver, and a systemd
  service; builds for x86_64 and arm64.
- macOS client (experimental): the drive as a disk image that macOS
  attaches from serve's own NFS server on a private socket, and a
  LaunchDaemon; one build for Apple silicon and Intel.
- The nasdisk app (Windows; on Linux and macOS it lists, mounts and
  unmounts): sets a drive up from the NAS volume to the mounted drive,
  mounts and unmounts it (without an administrator prompt for the account
  that set it up), resizes or moves its cache, grows it once its volume is
  bigger on the NAS, and removes it. It installs itself and nasdisk in
  Program Files, with a Start menu entry and an entry under Installed
  apps. Built with egui; it never runs with administrator rights.
- An icon by the clock (Windows): how the drives are at a glance (all
  well, sending writes, waiting for the NAS, a problem), mount and unmount
  from its menu, and notifications when a drive loses the NAS or stops.
- nasdisk's icon, a drive's label with a green $, on the app, the icon by
  the clock and both program files.
- Commands behind the app, for scripts too: `drives`, `local-disks` and
  `nas-find` (with `--json`), `setup`, `remove`, `resize-cache`, `grow`,
  `image-grow`, `mount`, `unmount`, `allow-mount`, `app-install` and
  `app-uninstall`.
- `service install` replaces a nasdisk.exe that another drive's service
  runs: the old file moves aside until Windows restarts.
