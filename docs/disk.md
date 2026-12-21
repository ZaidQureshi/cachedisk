# A drive on a disk of the same computer

With the `disk` backend, a \$disk drive keeps its data in a partition of
another disk of the same computer instead of on a NAS: a big hard disk, a
second SSD, a USB disk. The SSD cache in front makes the big, slow disk
answer at SSD speed for what you use, and nothing goes over a network.

```
 programs ── file system ── the drive (G:, /mnt/data)
                               │
                 cachedisk serve
                   ├─ SSD write log + read cache (file or partition)
                   └─ the partition "cachedisk data" on the big disk
```

Everything else is as for a NAS drive: write-back, prefetch, the status
command, the service. The drive is served to the system as before
(Windows' iSCSI initiator over 127.0.0.1, Linux's NBD driver, macOS's disk
image driver).

## What you need

- A disk other than the one the computer runs from, with at least 1 GiB
  of free space in a GPT partition table, or a disk or partition whose
  data you are willing to lose. Setup never changes the partitions of the
  disk the computer runs from, and refuses a partition that is in use: a
  mounted file system, swap, or a part of LVM, RAID or an encrypted
  volume.
- Administrator rights (`sudo` on Linux): setup changes partition tables,
  and the service opens the disk directly.
- On macOS, `diskutil` to make the partition (step 2).

## How the partition looks

The drive's partition is a GPT partition of \$disk's own type,
`1CBECC3D-430E-450E-B7CC-65076847DD58`, named "cachedisk NAME". Operating
systems leave a partition of a type they do not know alone: Windows gives
it no drive letter and no volume, and Linux and macOS mount nothing from
it. Partition tools show it as an unknown partition. Do not format it
there: the drive's file system is inside, in the same image a NAS volume
holds.

The drive's settings name the partition by its unique GUID, which never
changes:

```
backend = disk
disk_partition = 3F2504E0-4F89-41D3-9A0C-0305E82C3301
```

At every start the partition is looked for by that GUID, never by the
disk's number or name, so the drive finds it whichever port or order the
disk is on. A partition of another type is refused. Every request stays
inside the partition: on Windows \$disk writes to the disk only within its
range, on Linux it opens the partition exclusively (`O_EXCL`), and on
macOS it opens its raw node with an exclusive lock and flushes the disk's
own cache with `DKIOCSYNCHRONIZE`.

## 1. See what can hold a drive

`cachedisk volumes disk` lists, for each disk of this computer, what a
drive could be set up on, and what setting it up there would erase. Run it
as an administrator (`sudo` on Linux) to see what each disk holds. An
example, on Linux:

```
$ sudo cachedisk volumes disk
3 volume(s) found.
  /dev/sdb (free space from 1.0 MiB): 3.6 TiB, blank
    WDC WD40EFRX, SATA hard disk, 3.6 TiB: a new partition in free space; nothing is erased
    picked by: disk_pick = free:sdb:1048576:4000784842752:5e0c2a91
  /dev/sdc (the whole disk): 931.5 GiB, holds other data (a GPT partition table with 1 partition(s))
    Samsung T7, USB disk, 931.5 GiB: a new GPT partition table with one partition
    picked by: disk_pick = whole:sdc:8b41f0d2
    setting a drive up on it erases everything on it: /dev/sdc1 (a file system (exfat))
  /dev/sdc1: 931.5 GiB, holds other data (a file system (exfat))
    partition 1 named "T7" of /dev/sdc (Samsung T7, USB disk, 931.5 GiB): replaced by a new partition
    picked by: disk_pick = part:sdc:1:8b41f0d2
    setting a drive up on it erases the partition /dev/sdc1 and what it holds (a file system (exfat))
```

There are four kinds:

| `disk_pick` | What setup does | Erases |
| --- | --- | --- |
| `free:...` | makes a new partition in free space of a GPT disk | nothing |
| `whole:...` | gives the whole disk a new GPT partition table with one partition | everything on the disk |
| `part:...` | replaces a partition with a new one in its place | that partition |
| `keep:...` | takes a partition of \$disk's type that is there already (a drive removed earlier, or one made by hand) | nothing: setup keeps what it holds, with `format = no` |

A pick names the disk as the system names it now (`sdb`, disk 2), with a
fingerprint of the disk's size, identity and partitions. Setup looks at
the disks again and goes on only if it finds the very same candidate, so
a disk that changed in between is never what gets erased. A pick that
erases also needs `format = yes` and `erase_other_data = yes` in the
request.

## 2. Set the drive up

On Windows and Linux the app does it: in Add a drive, pick **Disk
partition**, then **Find volumes**, and pick one of what step 1 lists.
The rest of this section does the same from the command line.

### Linux

Write the request to a file, with the `disk_pick` from step 1:

```
name = data
backend = disk
disk_pick = free:sdb:1048576:4000784842752:5e0c2a91
cache_dir = /
cache_size = 200G
log_size = 8G
format = yes
mount_at = /mnt/data
```

Then run `sudo cachedisk setup data < data-setup.txt`. It makes the
partition with the system's own tools (`sfdisk` and `partx`), writes the
settings with `backend = disk` and the partition's GUID, formats the
image on it, creates the cache, installs and starts the service, makes a
file system and mounts it, as setup does for a NAS drive (see "Set a drive
up with one command" in [linux.md](linux.md) for the other keys). The
service of a drive on a disk does not wait for the network at boot. If a
step fails, setup undoes the steps before it, and deletes the partition it
made.

### Windows

In PowerShell as administrator, with the request above (`cache_dir = C:\`
and `mount_at = G:`, say, and the `disk_pick` that `cachedisk volumes disk`
showed there):

```
Get-Content data-setup.txt | cachedisk setup
```

Windows' Storage cmdlets make the partition, of \$disk's type and with no
drive letter. The drive then appears at `mount_at` as a NAS drive does.

### macOS

Setup does not make partitions on macOS yet. Make one of \$disk's type
with `diskutil`, in free space after an existing partition (here
`disk4s2`; `diskutil list` shows the disks):

```
diskutil addPartition disk4s2 %1CBECC3D-430E-450E-B7CC-65076847DD58% %noformat% 500G
```

`%noformat%` leaves it without a file system, so nothing mounts it.
`diskutil info disk4s3` shows its GUID as "Disk / Partition UUID". Then
follow [macos.md](macos.md) from step 3 with these two lines in place of
the NAS's:

```
backend = disk
disk_partition = <that GUID>
```

## Everyday use

- **A disk that goes away** (a USB disk pulled out, a disk that drops off
  its bus) is an outage, as a NAS that goes down is. Reads of data in the
  cache and writes keep working: writes wait in the write log, up to its
  size. A read of data that is not in the cache waits `volume_wait`
  seconds (15) for the disk, then fails. When the disk is back, on any
  port, the drive finds its partition again and writes back what waited.
- **Removing the drive** (`cachedisk remove`) writes everything back and
  leaves the partition and its data on the disk. A later setup with that
  partition's `keep:` pick and `format = no` takes the drive back. To free
  the space, delete the partition with the system's partition tools.
- **backend-check** tests a partition before you trust it with data:
  `cachedisk backend-check -c data.conf` (see [backends.md](backends.md)).

## Limits

- The partition is new or erased: \$disk does not take over the data of an
  existing file system.
- A drive keeps the size of its partition; it cannot grow into more of the
  disk.
- GPT partition tables only. A disk with an MBR partition table can be used
  whole, which erases it.
- macOS: the partition is made by hand. A disk pulled out while the drive
  runs is tested on Windows and Linux only: macOS ejects no disk while a
  partition of it is open, so its test takes the disk away while the drive
  is stopped.
- A disk that loses power for a moment without the system noticing that
  it was gone may lose writes it took after \$disk's last flush, and \$disk
  cannot tell. A disk the system saw go away and come back is opened again,
  and what was not flushed is written again from the write log.
