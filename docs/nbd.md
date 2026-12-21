# A drive on an NBD export

With the `nbd` backend, a \$disk drive keeps its data on an export of an
NBD server: any program that speaks the Network Block Device protocol.
NBD servers exist for most things that can hold blocks. nbdkit has
plugins for files and devices, disk images, storage reached over SSH, S3
object storage and more; qemu-nbd serves qcow2, raw and the other image
formats QEMU reads; nbd-server serves files and devices. So \$disk can sit
in front of storage it has no backend of its own for, without a line of
code.

```
 programs ── file system ── the drive (G:, /mnt/data)
                               │
                 cachedisk serve
                   ├─ SSD write log + read cache (file or partition)
                   └─ NBD client ── TCP, or a Unix socket ── NBD server ── its storage
```

The NBD server is someone else's program, and \$disk relies on it the way
it relies on a NAS: a flush that the server answers must mean the data is
safe. Check a new server with `cachedisk backend-check` (step 3) before
you trust it with data.

## What you need

- An NBD server, started on its own: \$disk does not start it. Run it as a
  service (systemd, launchd, a Windows service) so that it is up at boot;
  a drive whose server is not up yet waits for it, as a drive waits for a
  NAS.
- An export that \$disk can use. \$disk refuses one that is read-only,
  takes no flushes (`NBD_FLAG_SEND_FLUSH`), or needs requests larger than
  4 KiB, and needs the server to speak NBD's fixed newstyle handshake with
  `NBD_OPT_GO`, as every current server does. Trims go out only if the
  export takes them (`NBD_FLAG_SEND_TRIM`).
- The server on this computer, or on a network you trust. NBD has no login
  of its own, and \$disk does not encrypt the connection (it does not speak
  NBD's TLS): anyone who can reach the server can read and change the
  export. `cachedisk volumes nbd` warns about a server that is not on this
  computer.

## Settings

```
backend = nbd
nbd_address = 127.0.0.1:10809     # the server
nbd_export = data                 # the export; without it, the server's default export
nbd_settle = 5                    # seconds; see "Writes after a connection ends"
```

`nbd_address` is `host` or `host:port` (port 10809 by default), an IPv6
address in brackets (`[fd00::5]:10809`), or on Linux and macOS a Unix
socket, `unix:/run/nbd/data.sock`. The drive's volume ID is the export's
NBD URI, `nbd://127.0.0.1:10809/data` or
`nbd+unix:///data?socket=/run/nbd/data.sock`.

## 1. Start the server

Two examples, each serving 2 TiB on this computer only.

nbdkit, with a sparse file on a big disk (its `file` plugin passes
flushes on as `fdatasync` and trims as punched holes):

```
truncate -s 2T /srv/big/data.img
nbdkit --foreground -i 127.0.0.1 -p 10809 file /srv/big/data.img
```

qemu-nbd, with a qcow2 image (QEMU's default cache mode passes flushes
on; `--cache=unsafe` would drop them, which \$disk must not have):

```
qemu-img create -f qcow2 /srv/images/data.qcow2 2T
qemu-nbd --persistent --shared=4 -f qcow2 -x data -b 127.0.0.1 -p 10809 --discard=unmap /srv/images/data.qcow2
```

qemu-nbd takes one client at a time unless `--shared` says more. With
one, the drive cannot connect again until the server has let go of an old
connection, and `cachedisk volumes nbd` and `backend-check` wait while the
drive is up.

## 2. See the exports

```
$ cachedisk volumes nbd --nbd-address 127.0.0.1:10809
1 volume(s) found (server 127.0.0.1:10809).
  data: 2.0 TiB, blank
    nbd://127.0.0.1:10809/data
    picked by: nbd_export = data
```

It asks the server for its exports (`NBD_OPT_LIST`) and says what each
holds; a server that lists none shows its default export.
`--nbd-export NAME` shows that export alone. `--json` gives the same for
programs.

## 3. Check the export

Write a settings file with the lines above and run
`cachedisk backend-check -c data.conf`. It writes to the export and
checks reads, writes from 16 threads, flushes (flagged when they take no
longer than a write, as when they do not reach stable storage), opening
again and trims, then writes zeros where it wrote. `--outage` also asks
you to stop the server and start it again, and checks that the export
comes back with what was flushed. See [backends.md](backends.md).

## 4. Set the drive up

On Windows and Linux the app does it: in Add a drive, pick **NBD
export**, give the server's address (and the export's name if the server
does not list its exports), then **Find volumes**.

From the command line on Linux, with a request like the one in "Set a
drive up with one command" in [linux.md](linux.md), in which these lines
name the volume in place of the NAS's:

```
backend = nbd
nbd_address = 127.0.0.1:10809
nbd_export = data
```

then `sudo cachedisk setup data < data-setup.txt`. On Windows, in
PowerShell as administrator, `Get-Content data-setup.txt | cachedisk setup`.
On macOS, follow [macos.md](macos.md) from step 3 with these lines in place
of the NAS's. A Linux drive on a server of this computer does not wait for
the network at boot; one on a server elsewhere does.

## Writes after a connection ends: nbd_settle

\$disk never ends a connection because a request takes long: it waits for
the answer, and while it waits on a quiet connection it sends a one-sector
read now and then, so that a server that is gone shows as an error. A
connection still ends when the network drops or the server restarts, and
writes may be in flight then. A server can carry those out after the
connection is gone, and even after newer writes to the same place that
\$disk sent on a new connection. That was measured with a test client and
a server whose storage took 1.5 s for one write: the client sent the
write, cut the connection 0.3 s later, connected again and wrote newer
data to the same place.

| Server | The new connection | The export then held |
| --- | --- | --- |
| nbdkit, plugin with `thread_model parallel` | served at once | the old write, landed after the newer one |
| nbdkit with `--filter=noparallel serialize=connections` | waited 1.25 s, until the old connection was done | the newer write |
| qemu-nbd 8.2, `--shared=1` and `--shared=2` | served at once | the old write, landed after the newer one |

So after a connection ended with writes in flight, and after the drive
starts (a run before it may have left writes in flight), \$disk sends no
write or trim for `nbd_settle` seconds (5); reads go on at once. Set it
above the longest time the server's storage can take for one write. With
a server that finishes an old connection before it serves a new one (as
nbdkit with `--filter=noparallel serialize=connections` does), 0 turns the
wait off.

## Everyday use

- **A server that stops**, or a network that drops, is an outage, as a NAS
  that goes down is. Reads of data in the cache and writes keep working:
  writes wait in the write log, up to its size. A read of data that is
  not in the cache waits `volume_wait` seconds (15) for the server, then
  fails. When the server is back, the drive connects again (the log says
  "connected to the NBD server again") and writes back what waited.
- **Removing the drive** (`cachedisk remove`) writes everything back and
  leaves the export as it is.

## Limits

- No TLS and no login: keep the server on this computer or a network you
  trust.
- One connection per drive, with many requests in flight on it; a server's
  `NBD_FLAG_CAN_MULTI_CONN` is not used.
- Simple replies only; servers that speak only the oldstyle handshake, or
  only `NBD_OPT_EXPORT_NAME`, are refused.
