# Changelog

## 0.1.0 (unreleased)

First public release.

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
  are read through. `nasdisk games` lists the Steam games on the drives
  with how much of each is on the SSD, and `prefetch --game` loads one; the
  app does both on a drive's Manage screen, and the icon by the clock
  shows the job and says when a game is on the SSD.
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
