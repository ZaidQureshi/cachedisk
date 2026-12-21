# Installing \$disk on Windows

This guide sets up one \$disk drive: a volume on a TrueNAS server that
Windows sees as a local disk, with a cache on a local SSD in front of it.
It takes about half an hour. For Linux see [linux.md](linux.md), for macOS
[macos.md](macos.md); both use step 1 below for the NAS.

> \$disk is young software written for one home setup and tested there.
> Keep a backup of anything on the drive that you cannot download again.
> With a write-back cache, writes reach the NAS some time after Windows
> considers them done; the cache file holds them until then, so do not
> delete the cache file or reinstall Windows without `cachedisk detach`
> first.

## What you need

- Windows 10 or 11, x64, with an administrator account.
- A local NTFS volume on an SSD for the cache file (or a spare partition),
  with room for the cache you want: a few GiB up to the size of your
  working set. The cache needs about 150 MB of RAM per TB.
- A TrueNAS SCALE or CORE server reachable from the PC, ideally over a
  wired 2.5 GbE or faster link. Any iSCSI target that serves a thin
  (TRIM-capable) disk should work, but only TrueNAS has been tested.

## 1. On the NAS: a zvol shared over iSCSI

In the TrueNAS web interface:

1. **Datasets → Add Zvol** under your pool, for example `tank/cachedisk/games`:
   - Size: as large as you want the drive to be (it is thin, so it uses
     only what is written); tick **Sparse**.
   - Block size (Advanced): **64K**. Compression: lz4 (the default).
2. **Shares → Block (iSCSI) → Wizard**:
   - Extent: **Device**, the zvol above (not a file: a file extent does not
     pass TRIM through, so deleted files would never free pool space).
   - Portal: the NAS address that your PC reaches, with **CHAP**
     authentication. Pick a CHAP user and a secret of 12 to 16 characters.
   - Initiators: only your PC's initiator name (`iqn.1991-05.com.microsoft:<pc name>`;
     the iSCSI Initiator's Configuration tab shows it) and only its IP.
3. Make sure the iSCSI service is running and starts automatically.

Share each zvol with one PC only. Two PCs using the same volume will
destroy its contents.

## 2. On the PC: install \$disk

1. Download `cachedisk-vX.Y.Z-windows-x64.zip` from the
   [releases page](https://github.com/ZaidQureshi/cachedisk/releases) and
   check it (optional, but recommended):

   ```
   Get-FileHash .\cachedisk-vX.Y.Z-windows-x64.zip   # compare with SHA256SUMS.txt
   gh attestation verify .\cachedisk-vX.Y.Z-windows-x64.zip --repo ZaidQureshi/cachedisk
   ```

   `cachedisk.exe` is signed (Properties → Digital Signatures shows the
   publisher). New releases can still get a SmartScreen warning until
   enough people have downloaded them.
2. Unzip it into a folder such as `C:\Tools\cachedisk`.
3. Double-click `cachedisk-app.exe` and choose **Install \$disk**. After one
   administrator prompt, \$disk and the app are in
   `C:\Program Files\cachedisk`, with \$disk in the Start menu and under
   Installed apps; the unzipped folder is no longer needed. (From
   PowerShell as administrator, `cachedisk app-install` does the same.)

The app does the rest of this guide in one go: open \$disk from the Start
menu and choose **Add a drive**. It finds the volume on the NAS, makes the
cache, and sets the drive up and mounts it (steps 3 to 7 below). Its Manage
screen mounts and unmounts a drive, resizes its cache, grows it and
removes it. To do the same by hand, open **PowerShell as administrator**
for all of the following. (Installing the service copies the program to
`C:\Program Files\cachedisk` too, if `cachedisk app-install` has not.)

## 3. Connect Windows to the NAS volume

Start the Microsoft iSCSI Initiator service and make it start at boot:

```
Set-Service MSiSCSI -StartupType Automatic
Start-Service MSiSCSI
```

Save the NAS CHAP secret in a file that only administrators can read:

```
New-Item -ItemType Directory C:\ProgramData\cachedisk -Force
Set-Content C:\ProgramData\cachedisk\nas-chap.txt '<the NAS CHAP secret>' -NoNewline
icacls C:\ProgramData\cachedisk /inheritance:r /grant:r 'SYSTEM:(OI)(CI)F' 'Administrators:(OI)(CI)F'
```

Log in to the NAS target once by hand (not persistently: the \$disk
service logs in by itself at boot):

```
New-IscsiTargetPortal -TargetPortalAddress <NAS address>
Get-IscsiTarget                                         # note the target's name
Connect-IscsiTarget -NodeAddress <target name> -AuthenticationType ONEWAYCHAP `
    -ChapUsername <CHAP user> -ChapSecret '<the NAS CHAP secret>'
```

Then find the new disk's serial number:

```
.\cachedisk.exe list-disks
```

Leave this disk alone in Disk Management: do not initialize it. \$disk
takes it offline in Windows and formats it its own way.

## 4. Configure

Create `C:\ProgramData\cachedisk\games.conf` (the file name is up to you;
`name` becomes part of the service's name):

```
name = games
# The names the drive gives itself (its iSCSI names and its disk's
# identity); drives set up before the rename have nasdisk.
names = cachedisk
# The NAS disk, by the serial number list-disks showed.
nas_serial = 0123456789abcdef
# The NAS login the service makes at boot.
nas_target = iqn.2005-10.org.freenas.ctl:games
nas_portal = 192.0.2.10
nas_chap_user = mypc
nas_chap_secret_file = nas-chap.txt
# The cache on the SSD, and its write log (0 = write-through, see below).
cache_path = games-cache.bin
cache_size = 64G
log_size = 8G
# The secret for the loopback login between Windows and cachedisk.
chap_secret_file = games-chap.txt
```

Relative paths are relative to the configuration file's folder.
`cachedisk --help` lists every setting.

**Write-back or write-through.** With `log_size` above 0, writes finish as
soon as the SSD has them and are copied to the NAS in the background, in
an order that keeps the NAS copy consistent at every moment. With
`log_size = 0` every write goes straight to the NAS and the SSD only
caches reads, so losing the SSD can never lose data. See
[write-back.md](write-back.md).

**Several connections (`iscsi_connections`).** By default Windows reaches
the drive over one loopback connection. With `iscsi_connections = 2` (up
to 8) the service adds connections to the drive's session (iSCSI MC/S),
and Windows spreads the reads over them. On a Windows 11 test PC, with
every read from the SSD (DiskSpd, one thread; averages of 3 rounds):

| | 1 connection | 2 | 4 |
|---|---|---|---|
| 4 KiB random, 4 in flight | 25,000 reads/s | 26,000 | 32,900 |
| 4 KiB random, 32 in flight | 79,200 reads/s | 57,000 | 49,100 |
| 1 MiB sequential, 8 in flight | 4,430 MiB/s | 2,940 | 3,390 |

With 32 small reads in flight, some reads also stalled for 10 to 12 ms.
Those runs used Windows' inline loopback handling, the test PC's
default; with it, leave the setting at 1 unless your own measurements
say otherwise. With Windows' worker loopback mode, 4 connections are
faster: see **Windows' worker loopback mode** below. The variants
`conn2` and `conn4` of `scripts/speed-variants.ps1` measure them against
your installed build.

**Direct reads (`direct_reads`).** A read whose data is all in the SSD
cache, in whole 4 KiB blocks and none of it waiting in the write log, is
read from the cache file by the loopback connection's own threads, with
asynchronous I/O, and answered from there; it no longer waits for a
worker and back. Every other read is served as before. It is on by
default on Windows (`direct_reads = no` turns it off). The statistics
lines count these reads as `direct reads`. One thread of the connection
starts every direct read, so with deep queues (several programs reading
at once) the read workers, which read in parallel, serve more: past
`direct_reads_max` direct reads in flight on a connection (16 by
default, 0 for no limit), reads go to the workers, and the statistics
lines count them as `more to the workers past the limit`. On a Windows
11 test PC, 4 KiB reads from 4 threads at QD32 went from about 164k/s
with no limit to 211k with 16; with 16 or fewer reads in flight the
limit never acts.

**A gap between sends (`tcp_send_gap_us`).** On Windows the loopback
connection does the initiator's receive work inside $disk's send call.
When responses land while the initiator is sending its next commands,
its side of the connection can stop for 8 to 32 ms. With
`tcp_send_gap_us = N`, the next batch of responses goes out at least N
microseconds after the previous send ended, and the responses that
become ready meanwhile join it; a batch of 256 KiB or more goes at once.
It is 60 by default on Windows (0 elsewhere), and the statistics lines
count the waits as `waits for the send gap`. With the gap off
(`tcp_send_gap_us = 0`), Windows gets 0.3.0's way back: responses held
for up to 100 us to go out together (`tcp_coalesce_us`, otherwise 0).
On the test PC, the defaults (a 60 us gap, no coalescing, 32 workers and
direct reads) doubled 4 KiB reads at QD8 against 0.3.0's (100 us
coalescing, 8 workers) and beat them everywhere but 4 KiB at QD4 (4%
lower, within the spread from one restart to the next). The variants
`gap30`, `gap60` and `gap100` of `scripts/speed-variants.ps1` measure
other gaps against your installed build. With several connections per
session, each connection counts the gap from its own sends; with four
and inline loopback, the test PC still stalled at QD32, with or without
a gap. In worker loopback mode with four connections, the 60 us gap was
a little faster overall than no gap.

**Windows' worker loopback mode, with four connections.** Windows does
the TCP work of connections inside the PC (loopback) either in the
threads of the programs at both ends ("inline", the test PC's default)
or on worker threads of its own ("worker"); `netsh` calls this the
loopback execution mode. Microsoft says inline favors latency and worker
favors throughput, and advises leaving these settings at their defaults
on general-purpose PCs ([TCP/IP performance known
issues](https://learn.microsoft.com/en-us/troubleshoot/windows-server/networking/tcpip-performance-known-issues)).
For the drive, worker mode with 8 worker threads and
`iscsi_connections = 4` was about a third faster on a Windows 11 test PC
(DiskSpd, one thread unless noted, every read from the SSD, 0.4.0's
defaults otherwise; averages of 2 rounds, alternating):

| | inline, 1 connection | worker mode, 4 connections | change |
|---|---|---|---|
| 4 KiB random, QD1 | 8,600 reads/s | 8,549 | -1% |
| 4 KiB random, QD4 | 23,660 reads/s | 33,044 | +40% |
| 4 KiB random, QD8 | 39,062 reads/s | 53,731 | +38% |
| 4 KiB random, QD32 | 94,759 reads/s | 127,039 | +34% |
| 4 KiB random, 4 threads at QD32 | 212,262 reads/s | 336,313 | +58% |
| 64 KiB random, QD8 | 1,675 MiB/s | 2,469 | +47% |
| 1 MiB sequential, QD8 | 4,660 MiB/s | 6,355 | +36% |

The slowest reads (p99) were faster too, for example 1.0 ms against
4.3 ms from 4 threads at QD32. The cost is CPU time: at QD32, 28% of the
test PC's 32 logical processors (8% inline), from 4 threads at QD32 42%
(19%), and 4 to 14% at lower depths. The two settings go together: in
worker mode with one connection, 1 MiB reads fell below 1,000 MiB/s.
16 worker threads were no faster than 8, and 8 connections were faster
at QD8 and for 1 MiB reads but slower at QD1 and QD32. The mode applies
to every program's IPv4 loopback connections, not only the drive's
(which uses 127.0.0.1). To switch, from PowerShell as administrator:

```
netsh int ipv4 show global       # note the loopback values, to go back to them
netsh int ipv4 set global loopbackexecutionmode=worker
netsh int ipv4 set global loopbackworkercount=8
```

netsh ignores the worker count outside worker mode, so set it after the
mode; both stay set across restarts. Then add `iscsi_connections = 4` to
the drive's configuration and restart the drive (`stop`, then
`service start`, as under [Upgrading](#upgrading); `stop` names any
program that still has the drive open). To go back, set
`loopbackexecutionmode` to the value you noted (`inline` on the test
PC), remove `iscsi_connections`, and restart the drive.

## 5. Prepare the volume and the cache

```
cd C:\ProgramData\cachedisk
C:\Tools\cachedisk\cachedisk.exe chap-create  -c games.conf
C:\Tools\cachedisk\cachedisk.exe image-format -c games.conf --yes-destroy-data
C:\Tools\cachedisk\cachedisk.exe cache-create -c games.conf
```

`image-format` shows what is on the NAS volume first and ERASES it.
\$disk refuses any disk that is not on the iSCSI bus, unless you pass
`--any-bus`.

## 6. Install and start the service

```
C:\Tools\cachedisk\cachedisk.exe service install -c games.conf --start
```

This copies `cachedisk.exe` to `C:\Program Files\cachedisk`, registers the
service `cachedisk-games` (automatic start, LocalSystem), and starts it. It
logs in to the NAS, then logs Windows in to the cached disk over
127.0.0.1. From now on use the installed copy:

```
& 'C:\Program Files\cachedisk\cachedisk.exe' status -c C:\ProgramData\cachedisk\games.conf
```

## 7. Format the drive (first time only)

`status` shows the drive's disk number. A new drive is empty, so give it a
partition and an NTFS volume (16 KiB clusters suit large files such as
games):

```
$n = <disk number from status>
Get-Disk $n                              # check: vendor CACHEDSK, the size you expect
Initialize-Disk $n -PartitionStyle GPT
New-Partition -DiskNumber $n -UseMaximumSize -DriveLetter G |
    Format-Volume -FileSystem NTFS -AllocationUnitSize 16384 -NewFileSystemLabel Games
```

After this, Windows mounts it as G: at every boot once the service is up.

## Everyday use

- `cachedisk status -c <conf>` (no admin needed): state, NAS link, cache hit
  rate, how much of the write log is still to be written back.
- Problems are logged in the Application event log (source `cachedisk`), in
  `<name>.log` beside the configuration file, and serious ones (NAS down
  while the log fills, a refused start) also pop up a message.
- Shutdown, restart, sleep and hibernation need nothing from you.
- To stop the drive: `cachedisk stop -c <conf>` (admin). It refuses, naming
  the program, while something has the drive open. The Services console
  cannot stop it, by design.
- `cachedisk detach -c <conf>` writes everything back to the NAS and
  releases the volume. Do this before deleting or replacing the cache,
  moving the volume to another PC, or reinstalling Windows.
- To make the drive bigger: give the zvol a bigger size on the NAS, then
  stop the drive, run `cachedisk image-grow -c <conf>` (admin), which makes
  the drive as big as the volume (what it holds stays, and the cache stays
  warm), start it again, and extend its volume in Disk Management. The
  \$disk app's Manage, Grow the drive, does all of it.

## Upgrading

Unzip the new release and run its `cachedisk-app.exe`: it offers to install
the new version over the old one. Or, from PowerShell as administrator:

```
C:\Tools\cachedisk-new\cachedisk.exe app-install
```

All drives share the installed program. A drive that is mounted keeps
running the old one until it is unmounted (or Windows restarts); its next
mount runs the new one. To switch a drive over at once:

```
& 'C:\Program Files\cachedisk\cachedisk.exe' stop -c C:\ProgramData\cachedisk\games.conf
& 'C:\Program Files\cachedisk\cachedisk.exe' service start -c C:\ProgramData\cachedisk\games.conf
```

(`service install` from the new folder also puts the new program in place,
for the drive it installs and for every other drive's next mount.)

## Moving from nasdisk

\$disk was called nasdisk up to version 0.2. A drive that nasdisk set up
keeps running under its old service, `nasdisk-NAME`, until it is moved.
To move it, unzip \$disk and run its `cachedisk-app.exe`: a card lists the
drives nasdisk set up, and **Move to \$disk** moves them. Or, from
PowerShell as administrator:

```
C:\Tools\cachedisk\cachedisk.exe migrate          # says what it would do
C:\Tools\cachedisk\cachedisk.exe migrate --yes    # does it
```

For each drive, `migrate`:

- stops it, which is refused while a program has the drive open (close it
  and run `migrate` again);
- renames the folders named nasdisk that hold its settings and cache, where
  setup put them (`C:\ProgramData\nasdisk`, and `X:\nasdisk` for a cache on
  another disk), to cachedisk, so even a large cache moves at once, and
  changes the paths in its settings;
- adds `names = nasdisk` to its settings: the drive keeps its iSCSI names
  and its disk's serial number, so Windows sees the same disk at the same
  letter, and the NAS lets the same initiator in;
- installs its service as `cachedisk-NAME`, with the old one's start type
  and permissions (an account that could mount the drive still can), and
  mounts the drive again.

If a step fails, what was done is undone and the drive runs as before.
Once every drive runs as \$disk, the old services go, then nasdisk's
program in `C:\Program Files\nasdisk` with its Start menu entry and its
entry under Installed apps. If nasdisk's app was installed, the \$disk app
is installed in its place (run `migrate` from the folder that has
`cachedisk-app.exe`). The next time the app starts, it moves your own
settings for it, and starts its icon by the clock when you sign in if
nasdisk's did.

## Uninstalling

Remove each drive first: in the app, Manage, then Remove (it writes
everything back to the NAS and deletes the cache and settings). Then
uninstall \$disk from **Settings → Apps → Installed apps**, which opens
the app to do it, or run `cachedisk app-uninstall` from PowerShell as
administrator. A file that is in use then (the app, or \$disk itself)
goes when Windows restarts.

By hand, for each drive:

```
& 'C:\Program Files\cachedisk\cachedisk.exe' detach -c C:\ProgramData\cachedisk\games.conf
& 'C:\Program Files\cachedisk\cachedisk.exe' service uninstall -c C:\ProgramData\cachedisk\games.conf
```

Then delete the cache file, and run `cachedisk app-uninstall` (or delete
`C:\Program Files\cachedisk` if \$disk was installed without it). The data
stays on the NAS volume; to use it again, set \$disk up with the same
volume and skip `image-format`.
