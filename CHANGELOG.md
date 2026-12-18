# Changelog

## Unreleased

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
- New setting `direct_reads` (iSCSI; off by default while it is
  measured): reads whose data is all in the SSD cache are read from the
  cache file by the connection's own threads, with asynchronous I/O (an
  I/O completion port on Windows), and answered from there, without a
  worker thread in between; the pieces of a large read are read at once.
  A read that fails there is served the usual way, from the NAS. The
  statistics lines count them as `direct reads`. Past
  `direct_reads_max` direct reads in flight on a connection (32 by
  default, 0 for no limit), reads go to the read workers, which read in
  parallel: with one thread starting every direct read, 4 threads x QD32
  stopped at about 160k reads/s on G:.
- New setting `tcp_send_gap_us` (iSCSI; 0, off, by default while it is
  measured): the least time between two sends of responses on a
  connection, while the responses that become ready join the next one.
  On Windows' loopback, responses landing while the initiator sends its
  next commands stall its connection for 8 to 32 ms. With
  `tcp_send_gap_shared = yes`, the connections of a session count the gap
  from the last send on any of them.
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
