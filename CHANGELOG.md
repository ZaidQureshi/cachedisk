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
  are read through.
- Linux client (experimental): an iSCSI initiator built into nasdisk, the
  drive as `/dev/nbdN` through the kernel's NBD driver, and a systemd
  service; builds for x86_64 and arm64.
- macOS client (experimental): the drive as a disk image that macOS
  attaches from serve's own NFS server on a private socket, and a
  LaunchDaemon; one build for Apple silicon and Intel.
