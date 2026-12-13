# Changelog

## Unreleased

- Steam games: `nasdisk games` lists the Steam games on the drives being
  served, most recently played first, with each game's size and how much
  of it is on the SSD; `nasdisk prefetch --game NAME` (a name or a Steam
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
