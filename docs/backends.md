# Backends: where a drive's data lives

A \$disk drive is an SSD cache in front of a bigger, slower volume. Where
that volume lives is the drive's **backend**. Everything else (the cache,
the write log, the service, prefetch, the status command) works the same
whichever backend a drive has.

| Backend | The volume | Set up with | Guide |
| --- | --- | --- | --- |
| `iscsi` | a volume a NAS shares over iSCSI, such as a TrueNAS zvol | the app or `cachedisk setup` on Windows and Linux; by hand on macOS | [install.md](install.md), [linux.md](linux.md), [macos.md](macos.md) |
| `disk` | a partition of another disk of the same computer: a big hard disk, a second SSD, a USB disk | the app or `cachedisk setup` on Windows and Linux; by hand on macOS | [disk.md](disk.md) |
| `nbd` | an export of an NBD server (nbdkit, qemu-nbd, nbd-server): any storage such a server can serve | the app or `cachedisk setup` on Windows and Linux; by hand on macOS | [nbd.md](nbd.md) |
| `file` | a file (or on Linux and macOS a device): for tests | by hand | below |

## Settings

A drive's settings file names its backend with `backend =`, followed by
that backend's own settings:

```
backend = disk
disk_partition = 3F2504E0-4F89-41D3-9A0C-0305E82C3301
```

The rest of the file (the cache, the write log, the names) is the same
for every backend. `cachedisk backends` lists each backend with its
settings, and `--json` gives the same for programs:

```
$ cachedisk backends
iscsi: NAS volume (TrueNAS or another iSCSI NAS)
  A volume a NAS offers over iSCSI, such as a zvol shared by TrueNAS
  settings: nas_serial (needed), nas_target, nas_portal, nas_chap_user, nas_chap_secret_file, nas_initiator_name
  volumes: cachedisk volumes iscsi --nas-portal TEXT [--nas-chap-user TEXT] (nas_chap_secret on standard input)
disk: Disk partition
  A partition of cachedisk's own type on a disk in this computer: a big, slow disk made fast by the SSD cache
  settings: disk_partition (needed)
  volumes: cachedisk volumes disk
nbd: NBD export
  An export of an NBD server (nbdkit, qemu-nbd, nbd-server and others): any storage served over the Network Block Device protocol
  settings: nbd_address (needed), nbd_export, nbd_settle
  volumes: cachedisk volumes nbd --nbd-address TEXT [--nbd-export TEXT]
file: File
  A file, or on Linux and macOS a device, holds the volume: for tests, and for any disk the system already shows
  settings: nas_path (needed), nas_sector
  volumes: none to list (its settings are written by hand)
```

Settings files without a `backend` line read as they always have:
`nas_serial` makes an iSCSI drive and `nas_path` a file one. With a
`backend` line, a setting of another backend is an error, so that a slip
cannot point a drive at another kind of volume.

Two settings about the volume hold for every backend, and have a second
name that says so: `volume_wait` is `nas_wait` (15: how many seconds a
request that needs the volume waits for it while it is away, at most 20)
and `volume_fail_fast` is `nas_fail_fast` (120: seconds without the volume
after which such requests fail at once).

## Commands

| Command | What it does |
| --- | --- |
| `cachedisk backends [--json]` | Lists the backends, their settings and what setup asks for each. |
| `cachedisk volumes BACKEND [--json]` | Lists the volumes a drive could be set up on, with what each holds and what setting a drive up there would erase. `volumes iscsi --nas-portal ADDRESS` asks a NAS, as `nas-find` does; `volumes disk` looks at the disks of this computer; `volumes nbd --nbd-address ADDRESS` asks an NBD server for its exports. |
| `cachedisk backend-check -c CONFIG` | Tests the volume a settings file names against what \$disk needs of a volume (below). |
| `cachedisk setup` | Sets a drive up from a request: `backend = disk` and the `disk_pick` that `volumes disk` showed, `backend = nbd` with `nbd_address` and `nbd_export`, or the iSCSI keys as before. |

## Checking a volume: backend-check

`cachedisk backend-check -c CONFIG` opens the volume the settings name,
through its backend, and checks what \$disk relies on:

- its sizes: the sector size, and room for a drive;
- reads and writes land where they should: the first and the last
  sector, 2 MiB in one request, single sectors, buffers that are not
  aligned;
- 16 threads at once, writing sectors side by side;
- flushes, flagged when they take no longer than a write, as when they do
  not reach stable storage;
- opening the volume again gives back all that was written;
- trims: trimmed sectors read as zeros or as before, and nothing else
  changes.

With `--outage` it also asks you to cut the volume off (pull the cable,
stop the server) and bring it back, and checks that calls fail while it
is away and that it opens again with what was flushed.

It writes to the volume, so it refuses one that holds data unless given
`--yes-destroy-data`, and writes zeros where it wrote when it is done:
`cachedisk image-format` then prepares the volume for a drive. Every
backend in this repository passes it.

## The file backend

`backend = file` keeps the volume in a file named by `nas_path` (on Linux
and macOS also a device such as `/dev/sdb`), with `nas_sector` as its
sector size (4096 by default). It is for tests and for trying \$disk out.
For a disk of this computer, the `disk` backend is the one to use: it
finds its partition again whichever port the disk is on, and opens it
for itself alone.

## Writing a backend

Storage that an NBD server can serve needs no code at all: the `nbd`
backend reaches it ([nbd.md](nbd.md)). For anything else, a backend is
compiled into the program; \$disk loads no plugins. One is a module in
[`crates/cachedisk/src/backend`](../crates/cachedisk/src/backend) and one
line in the list `KINDS` in its `mod.rs`. Pull requests with a new backend
are welcome. [`disk`](../crates/cachedisk/src/backend/disk) and
[`file.rs`](../crates/cachedisk/src/backend/file.rs) are the ones to read
first, and [`nbd`](../crates/cachedisk/src/backend/nbd) for a volume
reached over a network.

### What to write

- **`BackendKind`**, a static: the backend's name (`backend = NAME`), a
  title and a line about it for lists and the app, its settings, and
  `configure`, which reads a settings file's values and returns the
  drive's `Backend`. Each setting has a key, a line about it, whether it is
  needed, whether it is a path (taken from the settings file's folder when
  relative) and a check of its value. Keys start with the backend's name
  (`disk_partition`), and no two backends share one: a test checks it.
- **`Backend`**: the volume of one drive. `id` names it, the same at every
  start (a GUID, a serial number): two drives with the same ID use the
  same volume, and the lock that keeps two \$disk processes off one volume
  is named after it. `open` opens the volume for a command that uses it
  once (`image-format`, `backend-check`); `device` opens it for `serve`, as
  a device the engine can open again after an outage. `noun` and `place`
  are what messages call the volume and where it is ("disk partition",
  "disk"). Optional: `defaults` (a hard disk wants larger reads),
  `needs_network` (false: the Linux service does not wait for the
  network), `bring_up` (acts while a service waits for its volume at
  boot), `files` (secrets of the drive's own, which `remove` deletes),
  `describe` (the volume in a few words for people, such as a target and
  its portal; the ID if not given) and `facts` (what `drives --json` and
  the status file show).
- **`BackendSetup`** and **`Pick`**, if `setup` and `volumes` should know
  the backend: the questions to ask, `find` (the volumes, each with what
  it holds, what setting a drive up there would erase, a warning, why it
  cannot hold a drive, and a name to suggest for a drive on it), `request`
  (the volume a setup request picks),
  and the pick's steps: the settings lines, and `reach`, which makes the
  volume ready (a login, a new partition) and records how to undo it if a
  later step fails.

The engine itself sees only two traits of `cachedisk-engine`: `Storage`
(`size`, `sector_size`, `read_at`, `write_at`, `flush`, `trim`) and
`NasDevice` (`open`, and `connection`). What a backend opens is a
`Storage`; the image on it (header, data) is the same on every backend,
and `image-format` writes it.

The program uses the standard library only: system calls are declared by
hand, as in `unix.rs` and `win.rs`. Third-party crates are for the app.

### What a backend must guarantee

1. Calls arrive from many threads at once; offsets and lengths are whole
   sectors.
2. A write that returned is accepted, not yet safe.
3. A flush that returned means every write that returned before it began
   survives a power cut of the volume. Write-back frees space in the SSD
   write log only after such a flush. A backend that cannot promise it must
   refuse to open.
4. Any error fails the request; the engine opens the device again later.
5. A write returns only when it is done, or certain never to reach the
   volume later: the engine may abandon a call at its deadline, and sends
   no new write until every abandoned one has returned.
6. Opening again gives the same volume (the engine checks the image header
   after every open).
7. `NasDevice::connection` changes, or the device is opened again, when
   writes that were not flushed may be gone: the engine then writes them
   again from the write log.
8. Size and sector size do not change under an open handle.
9. Trim is advice: afterwards the range reads as zeros or as before.
10. One user at a time: `Backend::lock` keeps other \$disk processes on this
    computer off the volume.

### Testing it

Unit tests next to the code, with fakes for what the system would do (see
the faulty fakes in [`check.rs`](../crates/cachedisk/src/backend/check.rs)),
and `cachedisk backend-check -c CONFIG` against a real volume, with
`--outage`, until it passes. CI runs it for every backend here.
