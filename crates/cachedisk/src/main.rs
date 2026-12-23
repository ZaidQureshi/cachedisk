//! cachedisk: an SSD-cached network disk for Windows, backed by a TrueNAS zvol.
//!
//! `serve` attaches the NAS volume (an iSCSI disk from TrueNAS) and a cache
//! file or partition on a local SSD, and serves the cached disk to the
//! Windows inbox iSCSI initiator over the loopback address. The setup
//! commands create the cache, format the volume and make the CHAP secret.
//! `ram-target` and `probe-flush` measure the loopback path and a disk's
//! flush behaviour,
//! `bench-read` measures reads from the cache file alone, and `read-tree`
//! times parallel reads of a folder's files.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod accounts;
mod admin;
mod backend;
mod bench;
mod config;
mod control;
mod device;
#[cfg(windows)]
mod drive;
mod drives;
mod events;
mod fsmap;
mod games;
mod install;
mod json;
#[cfg(target_os = "macos")]
mod launchd;
mod localdisks;
mod lock;
mod migrate;
mod names;
#[cfg(target_os = "linux")]
mod nbd;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod nfs;
#[cfg(unix)]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
mod outbox;
mod prefetch;
mod probe;
mod ramdisk;
mod readtree;
mod relay;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod rootfiles;
mod serve;
#[cfg(windows)]
mod service;
mod setup;
mod shutdown;
mod status;
#[cfg(target_os = "linux")]
mod systemd;

use iscsi_target::params::Prefs;
use iscsi_target::{info, logging, warn, Target, TargetConfig};
use ramdisk::RamDisk;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "\
Usage: cachedisk <command> [options]

Commands:
  serve          Serve the cached disk until stopped (Ctrl+C, or cachedisk
                 stop): over iSCSI on the loopback address, on Linux as
                 /dev/nbdN, on macOS as a disk image (see frontend)
  service        install, uninstall or start the service that serves the
                 disk from boot: on Windows a Windows service (also
                 test-alert), on Linux a systemd unit, on macOS a
                 LaunchDaemon (on both also restart: a new program takes
                 the drive over without an unmount)
  stop           Stop the service, or a running serve, and wait until it
                 has stopped; refused while a program has the drive open
                 (on Linux: while /dev/nbdN is mounted or open; on macOS:
                 while a program has a file open on it)
  detach         Have the service (Windows) or a running serve take the
                 drive away, write everything back to the NAS, release
                 the volume and stop; refused like stop
  status         Show what serve or the service is doing
  drives         List the drives installed as services: what each is doing,
                 its settings and where it is mounted (needs no admin rights)
  local-disks    List the file systems on this computer's own disks where a
                 cache could go, with their free space and whether each is
                 on an SSD (needs no admin rights)
  nas-find       List the volumes a NAS offers over iSCSI: each target's
                 size, serial number and whether it is blank, a cachedisk
                 volume or holds other data (only reads; needs no admin
                 rights)
  backends       List the backends, where a drive's data can live (iscsi:
                 a NAS volume; disk: a partition of a disk in this
                 computer; nbd: an export of an NBD server; file: a file,
                 for tests), with their settings and what setup asks for
                 each (needs no admin rights)
  volumes        List the volumes a backend could set a drive up on, with
                 what each holds: cachedisk volumes iscsi --nas-portal
                 ADDRESS is nas-find (only reads; needs no admin rights)
  setup          Set a drive up in one go, from a request on standard input
                 (the cachedisk app's way in; Windows and Linux): log in to
                 the NAS volume, format it if asked, create the cache,
                 install and start the service, make a file system on a
                 new drive and mount it. On Linux through pkexec it erases
                 no volume that holds data: setup-erase may
  setup-erase    setup that may erase a volume holding data (Linux; on
                 Windows the same as setup)
  remove         Take a drive away in one go, from a request on standard
                 input: write everything back, release the volume, remove
                 the service and delete the cache and settings
  resize-cache   Give a drive a new, empty cache of another size or on
                 another disk, from a request on standard input: write
                 everything back, release the volume, make the new cache
                 and mount the drive again
  grow           Make a drive as big as its NAS volume, once the volume is
                 bigger on the NAS, from a request naming it on standard
                 input: unmount it, grow it and its file system, and mount
                 it again; what it holds stays
  mount          Mount a drive set up as a service, from a request naming
                 it on standard input: start its service (and on Linux its
                 mount); needs no admin rights for the account that set
                 the drive up
  unmount        Unmount it: stop its service, refused while a program has
                 the drive open
  allow-mount    Let the account that asks mount and unmount a drive
                 without administrator rights (setup does this for the
                 account that sets the drive up; on Linux it adds the
                 account to mount_users)
  app-install    Install cachedisk and the app beside it in Program Files,
                 with an entry in the Start menu and one under Installed
                 apps (Windows; the app's Install button runs it)
  app-uninstall  Take them away again, once no drives are left (Windows;
                 Installed apps runs it through the app)
  migrate        Move the drives set up while cachedisk was called nasdisk
                 (0.2 and earlier) to cachedisk: their services, settings
                 folders and cache folders get cachedisk's names, and the
                 drives keep their disks' identity; then take the old
                 program away (without --yes it only says what it would do)
  cache-create   Create the cache file and initialize it
  cache-info     Show the cache's state
  cache-discard  Empty the cache, dropping writes its write log has not yet
                 written back (for a volume rolled back on the NAS)
  image-format   Format the NAS volume for cachedisk (DESTROYS ITS DATA)
  image-info     Show the NAS volume's header
  backend-check  Test the volume, through its backend, against what
                 cachedisk needs of one: its sizes, where reads and writes
                 land, many threads at once, flushes, opening it again and
                 trims (WRITES TO THE VOLUME, and leaves it blank)
  image-release  Untie the volume from a lost cache's write log
  image-grow     Make the drive as big as the NAS volume, once the volume
                 is bigger on the NAS (not while the drive is served; its
                 file system is grown afterwards)
  chap-create    Write a new random CHAP secret for the loopback login
  list-disks     List the disks Windows sees, with their serial numbers
  ram-target     Serve a RAM disk over iSCSI (to benchmark the loopback
                 path, or to stand in for the NAS in tests)
  probe-flush    Show a raw disk's cache settings, then time writes with and
                 without flushes (Windows only; DESTROYS DATA in the range
                 it writes)
  bench-read     Time random reads from a file the way serve reads its
                 cache file (only reads)
  bench-write    Time writes through the write log into a scratch cache
                 file in a folder, with the NAS volume in memory (writes
                 only its own file, and deletes it)
  bench-nas      Time sequential reads straight from the NAS volume, as
                 serve reaches it (only reads; not while serve runs)
  read-tree      Time reading every file under a folder with several
                 threads, as a game loads its files (only reads)
  prefetch       Load folders, files or a Steam game of a served drive into
                 its SSD cache ahead of use (see cachedisk prefetch --help)
  games          List the Steam games on the drives being served, with
                 how much of each is on the SSD cache (see cachedisk games
                 --help)

The commands that take a request may name the drive after the command
(setup: the drive and the volume, as volumes names it), as the password prompt
then shows them; from a terminal, remove, grow, mount, unmount and
allow-mount need nothing more: cachedisk mount media.

All commands but drives, local-disks, nas-find, backends, volumes, setup, setup-erase,
remove, resize-cache, grow, mount, unmount, allow-mount, app-install,
app-uninstall, migrate, list-disks, ram-target, probe-flush, bench-read,
bench-write, read-tree, prefetch and games need --config FILE (or -c FILE), the
configuration file. Example:

  nas_serial = 0123456789abcdef    # the NAS volume's SCSI serial number
  cache_path = C:\\ProgramData\\cachedisk\\cache.bin
  cache_size = 48G
  name = steam
  names = cachedisk
  chap_secret_file = C:\\ProgramData\\cachedisk\\loopback-chap.txt  # Windows only

backend: where the drive's data lives, with that backend's own settings
(cachedisk backends lists them): iscsi, a NAS volume found by nas_serial
as above; disk, a partition of a disk in this computer named by
disk_partition (its unique GUID); nbd, an export of the NBD server at
nbd_address (nbd_export names it, if not the default one; nbd_settle,
5 seconds, is how long writes wait after a connection ended with writes
in flight, and after start, so that the server carries out the ones it
has first); or file, a file named by nas_path. Without it, nas_serial
makes an iscsi drive and nas_path a file one; with it, a setting of
another backend is an error.

names: the names the drive gives itself where other systems keep them,
cachedisk (what setup writes) or nasdisk (the default, for drives set up
before cachedisk was renamed, which keep their disk's identity): the
defaults of iqn (iqn.2026-12.local.cachedisk:NAME), chap_user and
nas_initiator_name, the disk's vendor, product and serial number
(CACHEDSK, cachedisk, CACHEDISK...), and on Linux the NBD device's
backend name.

Other settings: nas_path and nas_sector (a file instead of a disk, for
tests), listen (default 127.0.0.1:3260), iqn, chap_user (default
cachedisk), allowed_pids (default 4 on Windows; any turns the connection
check off), allowed_services (default MSiSCSI on Windows: the
initiator's service, whose process opens its connections), workers
(threads for reads, and as many for the other disk commands: 32 with
frontend nbd and on Windows, 8 otherwise), io (overlapped, or handles: how the NAS disk
and the cache file are read and written on Windows), handles (16, only
with io = handles), fetch_unit (64K), stats_interval (60 seconds),
warm_start (yes), log_size (0: the size of the write log cache-create
makes; 0 makes a write-through cache, where writes go straight to the
NAS), nas_wait (15: seconds a request that needs the NAS waits for it
before Windows is told to retry, at most 20; also volume_wait),
nas_fail_fast (120: seconds without the NAS after which such requests
fail at once; also volume_fail_fast),
status_path and log_path (default NAME.status and NAME.log beside the
configuration file: the status file, and the service's log),
mount_users (Linux and macOS: accounts, separated by commas, that may
mount and unmount the drive and prefetch into it without a password;
on Linux service install writes the polkit rule for them), and
nas_target, nas_portal (address[:port]), nas_chap_user and
nas_chap_secret_file: the NAS login the service makes when Windows has
no session to the NAS. On Linux and macOS cachedisk logs in to the NAS
itself with these, as nas_initiator_name (default
iqn.2026-12.local.cachedisk.client:HOSTNAME; the NAS target must allow
it). frontend: how this computer gets the disk: nbd (Linux, the default
there: /dev/nbdN, needs root), nfs (macOS, the default there: a disk
image /dev/diskN that macOS attaches from serve's own NFS server on a
Unix socket, needs root) or iscsi (the iSCSI target on listen; the
default on Windows). Relative paths are relative to the configuration
file's folder.

The loopback connection to the initiator (iscsi): tcp_send_buffer (8M on
Windows, auto elsewhere; auto lets the system size it, or 64K to 64M),
tcp_send_gap_us (60 on Windows, 0 elsewhere; up to 1000: the least time
between two sends of responses, while more responses join the next one,
as Windows' initiator can stall when responses arrive while it sends its
next commands), tcp_coalesce_us (0, but 100 on Windows with
tcp_send_gap_us = 0; up to 10000: wait that many microseconds for the
responses of the commands running and send them together, as Windows'
initiator stalls when responses arrive microseconds apart),
tcp_send_chunk (256K; 4K to 64M: the most one send call carries, in
whole PDUs) and iscsi_connections (1; up to 8: connections per session,
which the target allows and the Windows service opens for the drive).

Direct reads (iscsi, and nbd on Linux 5.11 or later): direct_reads (yes
on Windows and Linux, no on macOS: reads wholly in the SSD cache, in
whole 4 KiB blocks, are read from the cache file by the connection's own
threads with asynchronous I/O, io_uring on Linux, not by a worker) and
direct_reads_max (16; 0 for no limit, up to 4096: the most direct reads
in flight on a connection, more go to the workers; on Linux a read of
more than 64 KiB is read directly only while at most one other request
is in flight).

Replies (nbd and nfs): reply_batching (yes: replies of up to 64 KiB of
data that are ready while another one is being sent go out together, in
one call; larger ones are sent by the thread that read them, in turn).
The kernel's NBD driver (nbd): nbd_connections (1; up to 16 connections,
each received by its own kernel thread; with more than one, requests in
flight when serve restarts, after a crash, an upgrade or service
restart, come back only after nas_fail_fast + nas_wait + 30 seconds
instead of 5), nbd_send_buffer (4M; auto, or 64K to 64M: serve's side of
each connection) and cpu_latency_us (auto; off, or 0 to 10000: while
requests are in flight, ask the CPUs to wake from idle within that many
microseconds, through /dev/cpu_dma_latency, until 1 s after the last;
auto asks for the wake-up time of their shallowest idle state that is
not a busy loop, which keeps them out of the deeper ones without
spinning).

serve options:
  --login               Log the initiator in to the disk once it is
                        served, and out before stopping, as the service
                        does (Windows)

  -v, --verbose         More logging (repeat for protocol traces)
  -q, --quiet           Warnings and errors only

service install options:
  --start               Start the service once installed
  --mount DIR           Also mount the drive at DIR once it is served, with
                        a systemd mount unit (Linux)
  --mount-options OPTS  Mount options for --mount (default: defaults)
service start options:
  --wait SECONDS        How long to wait for the drive (default 180;
                        Windows)

status, drives, local-disks, nas-find, backends and volumes options:
  --json                Print JSON, for programs such as the cachedisk app

volumes BACKEND options: one for each question the backend asks (cachedisk
backends lists them), such as --nas-portal ADDRESS[:PORT] and --nas-chap-user
USER for iscsi; a secret (nas_chap_secret) is read from the first line
of standard input.

nas-find options:
  --portal ADDRESS[:PORT]  The NAS's iSCSI portal (port 3260 by default)
  --chap-user USER      Log in with CHAP as USER; the secret is read from
                        the first line of standard input
  --initiator NAME      The iSCSI name to log in as (default: on Windows the
                        Windows initiator's, else nas_initiator_name's
                        default)

migrate options:
  --yes                 Do it: stop the drives that run (refused while a
                        program has one open), move them, and mount them
                        again; if a step fails, everything is put back

setup, remove, resize-cache, grow, mount, unmount, allow-mount, app-install,
app-uninstall and migrate options:
  --pipe NAME           Read the request from, and write progress to, the
                        pipe the cachedisk app made (Windows)
  The request is key = value lines, up to a line \"end\". setup needs name,
  cache_dir (a file system local-disks lists), cache_size, mount_at (a
  drive letter) and the volume: backend (iscsi if not given, disk or nbd)
  and the keys cachedisk volumes BACKEND picks it by (iscsi: nas_portal,
  nas_target and nas_serial, as nas-find shows them, and nas_chap_user
  with nas_chap_secret; disk: disk_pick; nbd: nbd_address and
  nbd_export). It takes log_size (0), format (no; yes erases the volume
  and makes a new cachedisk volume),
  erase_other_data (no; needed with format for a volume that holds other
  data), label (the name) and at_startup (yes). remove needs name and takes
  delete_cache (yes). resize-cache needs name and cache_size, and takes
  log_size (the one it has) and cache_dir (where it is). mount, unmount and
  allow-mount need name, and so does grow. app-install and app-uninstall
  take no request, and read none without --pipe. Progress comes as
  \"step:\" lines, then \"done:\" or \"error:\".

cache-create options:
  --size SIZE           Cache size (default: cache_size)
  --log-size SIZE       Write log size, at least 64M, or 0 for a
                        write-through cache (default: log_size). With a
                        log, writes complete once the cache file has them
                        and reach the NAS in the background.
  --replace             Replace an existing cache file (its cached data is
                        lost; refused while its write log holds writes the
                        NAS lacks)
  --discard-unwritten   With --replace: drop those writes too

cache-discard options:
  --yes                 Required: confirms that the cache's contents, and
                        writes not yet written back, may be dropped

image-release options:
  --force               Required: confirms that writes only the cache's
                        write log holds may be lost

image-format options:
  --yes-destroy-data    Required: confirms that the volume may be wiped
  --size SIZE           Virtual disk size (default: as large as the volume)
  --label TEXT          A label stored in the header
  --no-discard          Do not trim the whole volume first

backend-check options:
  --yes-destroy-data    Check a volume that holds data: the check writes
                        over parts of it
  --outage              Then ask you to cut the volume off and bring it
                        back (pull the disk out, stop the NAS), and check
                        that calls fail meanwhile and that it opens again
                        with what was flushed before

image-format, image-info and backend-check also take --any-bus, which
allows a disk that is not an iSCSI disk.

ram-target options (the connection uses serve's tcp_ defaults):
  --listen ADDR         Address to listen on (default 127.0.0.1:3260)
  --size SIZE           RAM disk size, e.g. 8G (default 8G; memory is used
                        only as blocks are written)
  --iqn IQN             Target name (default iqn.2026-12.local.cachedisk:ramdisk)
  --max-recv-data SIZE  Largest data segment we accept (default 256K)
  --first-burst SIZE    Largest unsolicited write burst (default 256K)
  --max-burst SIZE      Largest solicited burst (default 16M - 1K)
  --queue-depth N       Commands the initiator may have queued (default 128)
  --workers N           Threads that execute reads, and as many again for
                        the other disk commands (default 8; 0 runs them on
                        the connection's reading thread)
  --prefault            Allocate all RAM disk memory at start (for benchmarks)
  --block-size N        Logical block size, 512 or 4096 (default 512)
  --serial TEXT         The disk's serial number (default CACHEDISKRAM0001)
  --vendor TEXT         The disk's vendor, up to 8 characters (default
                        CACHEDSK; Windows takes disks of that vendor, or
                        NASDISK, for cachedisk's own drives)
  --stats SECONDS       Log what the TCP stack reports about each connection
                        this often (Windows; default 0, never)
  --max-connections N   Connections a session may have, 1 to 16 (default 1).
                        Above 1, an initiator may add connections to a
                        session (MC/S), as with serve's iscsi_connections
  --chap-user NAME      With --chap-secret-file: logins need CHAP (by
                        default they need no authentication)
  --chap-secret-file F  The CHAP secret, as chap-create writes it
  --resize-file FILE    A file to watch: when it holds a bigger size (such
                        as 10G), the disk grows to it, as a zvol made
                        bigger on the NAS does (for tests)
  --max-size SIZE       The most --resize-file can make it (default: --size)
  -v, --verbose         More logging (repeat for protocol traces)
  -q, --quiet           Warnings and errors only

bench-read FILE options:
  --threads N           Threads reading at once (default 8, as serve's
                        read workers)
  --mode MODE           handles, overlapped or both (default both; see io)
  --handles N           Handles for --mode handles (default 16)
  --block SIZE          Read size (default 4K)
  --span SIZE           Read within the first SIZE bytes (default 2G)
  --seconds N           Seconds per mode, after 1 s of warm-up (default 10)
  --aligned             Read into 4 KiB-aligned buffers (by default the
                        buffers are unaligned and copied, as in serve)

bench-write FOLDER options:
  --threads N           Writes at once (default 8, as serve's write workers)
  --block SIZE          Write size (default 4K)
  --span SIZE           Write within the first SIZE of the disk (default 1G;
                        the NAS volume in memory takes that much memory)
  --log SIZE            The write log's size (default 1G; the scratch file
                        is 256M bigger)
  --seconds N           How long to write, after 1 s of warm-up (default 10)
  --fua                 Each write is durable when it ends (FUA)
  --sequential          Each thread writes its own stretch in order
  --mode MODE           handles or overlapped (default overlapped; see io)
  --handles N           Handles for --mode handles (default 16)

bench-nas options:
  --threads N           Sequential streams at once (default 4)
  --block SIZE          Read size (default 1M)
  --span SIZE           Read within the first SIZE of the disk (default all)
  --seconds N           How long to read (default 10)

read-tree FOLDER... options:
  --threads N           Files read at once (default 8)
  --block SIZE          Read size (default 1M)
  --unbuffered          Bypass the Windows file cache, so every run reads
                        the drive (Windows only)

probe-flush options (all but --count and --offset are required):
  --disk N              Physical disk number (\\\\.\\PhysicalDriveN)
  --expect-size BYTES   Refuse to run unless the disk has exactly this size
  --mode MODE           write, flush (write then FlushFileBuffers),
                        write-through (FILE_FLAG_WRITE_THROUGH), or
                        scsi-sync (write then SYNCHRONIZE CACHE sent
                        straight to the disk)
  --count N             Writes to time (default 200)
  --offset SIZE         Where the 4 KiB writes start, 64 KiB apart
                        (default 1G)

  -V, --version         Print the version
  -h, --help            Print this help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("serve") => serve::serve(&args[1..]),
        Some("stop") => serve::stop(&args[1..]),
        Some("status") => status::status(&args[1..]),
        Some("drives") => drives::drives(&args[1..]),
        Some("local-disks") => localdisks::local_disks(&args[1..]),
        Some("nas-find") => backend::iscsi::nas_find(&args[1..]),
        Some("backends") => backend::backends(&args[1..]),
        Some("volumes") => backend::volumes(&args[1..]),
        Some("backend-check") => backend::backend_check(&args[1..]),
        Some("setup") => setup::setup(&args[1..]),
        Some("setup-erase") => setup::setup_erase(&args[1..]),
        Some("remove") => setup::remove(&args[1..]),
        Some("mount") => setup::mount(&args[1..]),
        Some("unmount") => setup::unmount(&args[1..]),
        Some("allow-mount") => setup::allow_mount(&args[1..]),
        Some("resize-cache") => setup::resize_cache(&args[1..]),
        Some("grow") => setup::grow(&args[1..]),
        Some("app-install") => install::app_install(&args[1..]),
        Some("app-uninstall") => install::app_uninstall(&args[1..]),
        Some("migrate") => migrate::migrate(&args[1..]),
        #[cfg(windows)]
        Some("service") => service::command(&args[1..]),
        #[cfg(windows)]
        Some("service-run") => service::run(&args[1..]),
        #[cfg(windows)]
        Some("detach") => service::detach(&args[1..]),
        #[cfg(unix)]
        Some("detach") => serve::detach(&args[1..]),
        #[cfg(target_os = "linux")]
        Some("service") => systemd::command(&args[1..]),
        #[cfg(target_os = "linux")]
        Some("service-run") => systemd::run(&args[1..]),
        #[cfg(target_os = "macos")]
        Some("service") => launchd::command(&args[1..]),
        #[cfg(target_os = "macos")]
        Some("service-run") => launchd::run(&args[1..]),
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        Some("service" | "service-run") => Err("the service works on Windows, Linux and macOS only".into()),
        Some("cache-create") => admin::cache_create(&args[1..]),
        Some("cache-info") => admin::cache_info(&args[1..]),
        Some("cache-discard") => admin::cache_discard(&args[1..]),
        Some("image-release") => admin::image_release(&args[1..]),
        Some("image-grow") => admin::image_grow(&args[1..]),
        Some("image-format") => admin::image_format(&args[1..]),
        Some("image-info") => admin::image_info(&args[1..]),
        Some("chap-create") => admin::chap_create(&args[1..]),
        Some("list-disks") => admin::list_disks(&args[1..]),
        // spike-target: its name in 0.1.0 and earlier.
        Some("ram-target" | "spike-target") => ram_target(&args[1..]),
        Some("probe-flush") => probe::probe_flush(&args[1..]),
        Some("bench-read") => bench::bench_read(&args[1..]),
        Some("bench-nas") => bench::bench_nas(&args[1..]),
        Some("bench-write") => bench::bench_write(&args[1..]),
        Some("read-tree") => readtree::read_tree(&args[1..]),
        Some("prefetch") => prefetch::prefetch(&args[1..]),
        Some("games") => games::games(&args[1..]),
        Some("-V") | Some("--version") => {
            println!("cachedisk {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("-h") | Some("--help") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    };
    let code = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cachedisk: {e}");
            ExitCode::FAILURE
        }
    };
    relay::finish();
    code
}

/// Parses sizes such as `4096`, `256K`, `16M`, `8G` or `2TiB` (powers of 2).
pub(crate) fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let mult: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return Err(format!("unknown size unit in {s:?}")),
    };
    let n: u64 = num.trim().parse().map_err(|_| format!("bad size {s:?}"))?;
    n.checked_mul(mult).ok_or_else(|| format!("size {s:?} is too large"))
}

pub(crate) fn value<'a>(it: &mut std::slice::Iter<'a, String>, name: &str) -> Result<&'a str, String> {
    it.next().map(String::as_str).ok_or_else(|| format!("{name} needs a value"))
}

fn segment_size(s: &str, name: &str) -> Result<u32, String> {
    let n = parse_size(s)?;
    if !(512..=16_777_215).contains(&n) {
        return Err(format!("{name} must be between 512 and 16777215 bytes"));
    }
    Ok(n as u32)
}

fn ram_target(args: &[String]) -> Result<(), String> {
    let mut listen = "127.0.0.1:3260".to_string();
    let mut size: u64 = 8 << 30;
    let mut iqn = "iqn.2026-12.local.cachedisk:ramdisk".to_string();
    let mut prefs = Prefs::default();
    let mut window: u32 = 128;
    let mut workers: usize = 8;
    let mut prefault = false;
    let mut level = logging::INFO;
    let mut block: u32 = 512;
    let mut serial = "CACHEDISKRAM0001".to_string();
    let mut vendor = None;
    let mut chap_user = None;
    let mut chap_secret_file = None;
    let mut resize_file = None;
    let mut max_size = None;
    let mut stats: u64 = 0;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--listen" => listen = value(&mut it, a)?.to_string(),
            "--size" => size = parse_size(value(&mut it, a)?)?,
            "--iqn" => iqn = value(&mut it, a)?.to_string(),
            "--max-recv-data" => prefs.max_recv_data_segment_length = segment_size(value(&mut it, a)?, a)?,
            "--first-burst" => prefs.first_burst_length = segment_size(value(&mut it, a)?, a)?,
            "--max-burst" => prefs.max_burst_length = segment_size(value(&mut it, a)?, a)?,
            "--queue-depth" => {
                window = value(&mut it, a)?.parse().map_err(|_| "--queue-depth needs a number".to_string())?;
                if !(1..=4096).contains(&window) {
                    return Err("--queue-depth must be between 1 and 4096".into());
                }
            }
            "--workers" => {
                workers = value(&mut it, a)?.parse().map_err(|_| "--workers needs a number".to_string())?;
                if workers > 256 {
                    return Err("--workers must be between 0 and 256".into());
                }
            }
            "--prefault" => prefault = true,
            "--block-size" => {
                block = value(&mut it, a)?.parse().map_err(|_| "--block-size needs a number".to_string())?;
                if block != 512 && block != 4096 {
                    return Err("--block-size must be 512 or 4096".into());
                }
            }
            "--serial" => serial = value(&mut it, a)?.to_string(),
            "--vendor" => {
                let v = value(&mut it, a)?;
                if v.is_empty() || v.len() > 8 || !v.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err("--vendor must be 1 to 8 printable characters without spaces".into());
                }
                vendor = Some(v.to_string());
            }
            "--stats" => {
                stats = value(&mut it, a)?.parse().map_err(|_| "--stats needs a number of seconds".to_string())?;
            }
            "--max-connections" => {
                prefs.max_connections =
                    value(&mut it, a)?.parse().map_err(|_| "--max-connections needs a number".to_string())?;
                if !(1..=16).contains(&prefs.max_connections) {
                    return Err("--max-connections must be between 1 and 16".into());
                }
            }
            "--chap-user" => chap_user = Some(value(&mut it, a)?.to_string()),
            "--chap-secret-file" => chap_secret_file = Some(value(&mut it, a)?.to_string()),
            "--resize-file" => resize_file = Some(PathBuf::from(value(&mut it, a)?)),
            "--max-size" => max_size = Some(parse_size(value(&mut it, a)?)?),
            "-v" | "--verbose" => level = (level + 1).min(logging::TRACE),
            "-vv" => level = logging::TRACE,
            "-q" | "--quiet" => level = logging::WARN,
            _ => return Err(format!("unknown option {a:?}\n\n{USAGE}")),
        }
    }
    if size < 1 << 20 {
        return Err("--size must be at least 1M".into());
    }
    let chap = match (chap_user, chap_secret_file) {
        (Some(user), Some(f)) => {
            Some(iscsi_target::chap::ChapCredentials { user, secret: config::read_chap_secret(f.as_ref())? })
        }
        (None, None) => None,
        _ => return Err("--chap-user and --chap-secret-file go together".into()),
    };
    logging::set_level(level);

    // 4 KiB physical blocks behind 512-byte ones, 64 KiB behind 4 KiB ones
    // (as a TrueNAS zvol with its default block size).
    let room = max_size.unwrap_or(size);
    if room < size {
        return Err("--max-size cannot be smaller than --size".into());
    }
    let dev = Arc::new(RamDisk::with_room(size, room, block, if block == 512 { 3 } else { 4 }));
    if let Some(file) = resize_file {
        let dev = dev.clone();
        std::thread::spawn(move || watch_resize_file(&file, &dev));
    }
    if prefault {
        let t = std::time::Instant::now();
        dev.prefault();
        info!("allocated {} MiB of RAM disk memory in {:.1} s", size >> 20, t.elapsed().as_secs_f64());
    }
    let mut cfg = TargetConfig::new(iqn, serial);
    if let Some(v) = vendor {
        cfg.vendor = v;
    }
    cfg.chap = chap;
    cfg.alias = Some("cachedisk ramdisk".into());
    cfg.product = "cachedisk ramdisk".into();
    cfg.prefs = prefs;
    cfg.cmd_window = window;
    cfg.workers = workers;
    // The loopback settings the service uses on Windows.
    if cfg!(windows) {
        cfg.send_buffer = Some(config::DEFAULT_SEND_BUFFER);
        cfg.send_gap = Some(std::time::Duration::from_micros(config::DEFAULT_SEND_GAP_US.into()));
    }
    let target = Target::new(cfg, dev);

    let listener = TcpListener::bind(&listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    info!(
        "cachedisk {} RAM disk target {} serving a {} MiB RAM disk ({}-byte blocks, serial {}) on {}{}",
        env!("CARGO_PKG_VERSION"),
        target.config.iqn,
        size >> 20,
        block,
        target.config.serial,
        listen,
        if target.config.chap.is_some() { " with CHAP" } else { "" }
    );
    if stats > 0 {
        let t = target.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(stats));
            for line in t.tcp_report() {
                info!("connection {}", line);
            }
        });
    }
    iscsi_target::serve(listener, target).map_err(|e| e.to_string())
}

/// Grows the RAM disk when `file` holds a bigger size, as a zvol made bigger
/// on the NAS grows.
fn watch_resize_file(file: &Path, dev: &RamDisk) {
    let mut last = String::new();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let Ok(text) = std::fs::read_to_string(file) else { continue };
        let text = text.trim().to_string();
        if text == last {
            continue;
        }
        match parse_size(&text).and_then(|bytes| dev.grow(bytes)) {
            Ok(()) => info!("the RAM disk is now {text}"),
            Err(e) => warn!("cannot make the RAM disk {text}: {e}"),
        }
        last = text;
    }
}

#[cfg(test)]
mod tests {
    use super::parse_size;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert_eq!(parse_size("256K").unwrap(), 256 << 10);
        assert_eq!(parse_size("8G").unwrap(), 8 << 30);
        assert_eq!(parse_size("2TiB").unwrap(), 2 << 40);
        assert!(parse_size("5X").is_err());
    }
}
