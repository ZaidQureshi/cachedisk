#!/usr/bin/env bash
# End-to-end test of the disk backend on Linux: a drive whose data lives in
# a partition of another disk of this computer, set up and removed with the
# commands the app runs:
#
#   sudo scripts/e2e-linux-disk.sh [path/to/cachedisk] [results dir]
#
# The test disk is a scsi_debug disk (1600 MiB of memory) when that module
# loads, else a loop device on a sparse file; with PULL_TEST=yes (as in CI)
# a missing scsi_debug is a failure, since only it can be pulled. The disk
# gets a GPT with a 256 MiB ext4 partition, mounted, and free space after
# it. The test installs a drive's service, a mount unit, a udev rule and
# /usr/local/bin/cachedisk, and removes them all at the end; it refuses to
# run on a machine where cachedisk is installed already. It checks:
#
#   volumes   volumes disk offers the free space on the test disk; the
#             mounted partition, the whole test disk and the disk this
#             computer runs from are offered but blocked
#   refusals  setup on the mounted partition or the whole test disk is
#             refused, and leaves nothing behind
#   setup     setup with backend = disk and the free space: a partition of
#             cachedisk's type, named after the drive, beside the mounted
#             one, which stays mounted; the drive is served and mounted;
#             its service does not wait for the network
#   write     files copied to the drive verify after a fresh mount
#   crash     serve killed during a copy: systemd starts it again, it takes
#             the device and the partition back, every file verifies
#   pull      (scsi_debug) the disk is taken out of the system during a
#             copy and comes back: the drive keeps working from its cache,
#             writes everything back once the partition is there again,
#             and every file verifies
#   remove    everything is written back, the drive's files are gone, the
#             partition stays with the cachedisk volume in it, released
#   keep      setup again on that partition keeps what it holds: a new,
#             empty cache, and every file reads back from the partition
#
# Needs root, systemd, the nbd module, util-linux (sfdisk, partx, losetup),
# e2fsprogs and python3. Results land in summary.md; OWNER=uid:gid hands
# the results dir to that user at the end.
set -uo pipefail

BIN=$(readlink -f "${1:-target/release/cachedisk}")
OUT=$(mkdir -p "${2:-disk-e2e-results}" && readlink -f "${2:-disk-e2e-results}")
PULL_TEST=${PULL_TEST:-no}
OWNER=${OWNER:-}
NAME=e2edisk
CONF=/etc/cachedisk/$NAME.conf
STATUS=/etc/cachedisk/$NAME.status
CACHE=/var/lib/cachedisk/$NAME-cache.bin
# Not under /mnt: GitHub's runners list a disk for /mnt in fstab that some
# of them lack, and a mount below it needs that mount.
MNT=/srv/cachedisk-disk-e2e
DATA_MNT=/srv/cachedisk-disk-e2e-data
UNIT=cachedisk-$NAME.service
MOUNT_UNIT=$(systemd-escape --path --suffix=mount "$MNT")
OUR_TYPE=1CBECC3D-430E-450E-B7CC-65076847DD58
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
DISK=
SDEBUG=
SDEBUG_HOST=
LOOP_FILE=
NBD_LOADED=
HAD_VAR_DIR=
HAD_SRV=
ROT=
ROT_WAS=
GUID=
PASSED=0
FAILED=0
T0=$(date '+%Y-%m-%d %H:%M:%S')

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
for t in sfdisk partx losetup mkfs.ext4 python3 systemctl udevadm findmnt; do
  if ! PATH="$PATH:/usr/sbin:/sbin" command -v "$t" > /dev/null; then
    echo "$t is not installed (util-linux, e2fsprogs, systemd and python3 have what this test needs)" >&2
    exit 2
  fi
done
# The test installs cachedisk and removes it at the end: not where it is
# installed for real.
if [ -e /usr/local/bin/cachedisk ] || [ -e /usr/bin/cachedisk ] ||
  compgen -G "/etc/systemd/system/cachedisk-*.service" > /dev/null || compgen -G "/etc/cachedisk/*.conf" > /dev/null; then
  echo "cachedisk is installed on this machine already (its program, a drive's settings or a cachedisk-*.service);" \
    "this test would replace it" >&2
  exit 2
fi
if [ -d /sys/module/scsi_debug ]; then
  echo "the scsi_debug module is loaded already: this test would take its disk for its own" >&2
  exit 2
fi
if [ -e /var/lib/cachedisk ]; then HAD_VAR_DIR=yes; fi
if [ -e /srv ]; then HAD_SRV=yes; fi

: > "$LOG"
{
  echo "# cachedisk on a disk partition, end to end, on $(uname -m), kernel $(uname -r), $(systemctl --version | head -1)"
  echo
  echo "$("$BIN" --version 2>&1)"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
# What systemd and the disks look like, after a failure.
diagnose() {
  echo "== systemd"
  systemctl status "$UNIT" "$MOUNT_UNIT" --no-pager -l -n 0
  echo "== disks"
  lsblk -o NAME,SIZE,TYPE,PARTTYPE,PARTLABEL,PARTUUID,MOUNTPOINTS
  echo "== status"
  cat "$STATUS"
  echo "== journal"
  journalctl --since "$T0" --no-pager -o cat -u "$UNIT" | grep -vE 'INFO  last [0-9]+ s:' | tail -n 30
}
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $(echo "$3" | tr '|' '/') |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    diagnose 2>&1 | tee -a "$LOG" > /dev/null
  fi
}
check() { # check step detail command...
  local step=$1 detail=$2
  shift 2
  if "$@" >> "$LOG" 2>&1; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
}
# wait_for SECONDS command...: until the command succeeds.
wait_for() {
  local n=$(($1 * 10))
  shift
  for _ in $(seq "$n"); do
    "$@" > /dev/null 2>&1 && return 0
    sleep 0.1
  done
  return 1
}
# The last lines a command printed, for the summary.
said() { tail -n "${2:-2}" "$OUT/$1.txt" | tr '\n' ' ' | cut -c1-400; }
main_pid() { systemctl show -p MainPID --value "$UNIT"; }
# A new serve process (not $1) runs and systemd calls the unit active.
new_serve() { local p; p=$(main_pid); [ "$p" != 0 ] && [ "$p" != "$1" ] && [ "$(systemctl is-active "$UNIT")" = active ]; }
journal_has() { journalctl -u "$UNIT" --since "$1" --no-pager -o cat | grep -q "$2"; }
# A value of the drive's status file.
status_of() { sed -n "s/^$1 = //p" "$STATUS" 2> /dev/null; }
# The test disk's partition N.
part() { case $DISK in *[0-9]) echo "/dev/${DISK}p$1" ;; *) echo "/dev/$DISK$1" ;; esac; }
# The scsi_debug disk's kernel name.
sdebug_disk() {
  local d
  for d in /sys/bus/pseudo/drivers/scsi_debug/adapter*/host*/target*/*:*/block/*; do
    if [ -e "$d" ]; then
      basename "$d"
      return 0
    fi
  done
  return 1
}
# The disk picks that volumes disk lists, one per line: pick, the reason
# it is blocked (or -), what it holds, and what setup's command line names
# it by, tab-separated.
picks() {
  "$BIN" volumes disk --json 2>> "$LOG" | python3 -c '
import json, sys
for v in json.load(sys.stdin)["volumes"]:
    print("\t".join([v["pick"]["disk_pick"], v["blocked"] or "-", json.dumps(v["contents"]), v["named"]]))'
}
# The request for setup, with the lines given.
request() {
  cat << EOF
name = $NAME
backend = disk
cache_dir = /
cache_size = 1G
log_size = 256M
mount_at = $MNT
EOF
  printf '%s\n' "$@"
}
make_data() {
  rm -rf "$OUT/src"
  mkdir -p "$OUT/src/small"
  for i in $(seq 12); do head -c $((8 << 20)) /dev/urandom > "$OUT/src/big-$i.bin"; done
  for i in $(seq 200); do head -c $((RANDOM * 3 + 1)) /dev/urandom > "$OUT/src/small/f-$i.bin"; done
  (cd "$OUT/src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/manifest.txt"
}
verify() { (cd "$1" && timeout -k 5 900 sha256sum --quiet -c "$OUT/manifest.txt"); }
# A fresh mount, so that the reads reach the drive.
remount() { systemctl restart "$MOUNT_UNIT" && wait_for 30 mountpoint -q "$MNT"; }
# copy_during NAME ACTION...: copies the data to $MNT/NAME while ACTION
# runs; the copy's exit status.
copy_during() {
  local name=$1 cp
  shift
  (cp -r "$OUT/src" "$MNT/$name" && sync -f "$MNT/$name") > "$OUT/copy-$name.log" 2>&1 &
  cp=$!
  sleep 1
  "$@"
  wait "$cp"
}
# The drive's files that are still there.
leftovers() {
  local f
  for f in "$CONF" "$STATUS" "/etc/cachedisk/$NAME.log" "/etc/cachedisk/$NAME.control" "$CACHE" \
    "/etc/systemd/system/$UNIT" "/etc/systemd/system/$MOUNT_UNIT" "/etc/udev/rules.d/61-cachedisk-$NAME.rules"; do
    if [ -e "$f" ]; then echo "$f"; fi
  done
  if mountpoint -q "$MNT" 2> /dev/null; then echo "a mount at $MNT"; fi
  if [ "$(systemctl is-failed "$UNIT")" = failed ]; then echo "$UNIT, failed"; fi
}
# The test disk's partitions as sfdisk reads them: number, type GUID,
# unique GUID and name, tab-separated, one per line.
partitions() {
  sfdisk --json "/dev/$DISK" | python3 -c '
import json, sys
for p in json.load(sys.stdin)["partitiontable"].get("partitions", []):
    n = p["node"].rstrip("0123456789")
    print(p["node"][len(n):] + "\t" + p["type"].upper() + "\t" + p.get("uuid", "").upper() + "\t" + p.get("name", ""))'
}

cleanup() {
  if [ -f "/etc/systemd/system/$UNIT" ]; then
    systemctl stop "$MOUNT_UNIT" 2> /dev/null || umount -l "$MNT" 2> /dev/null
    "$BIN" service uninstall -c "$CONF" >> "$LOG" 2>&1 || {
      systemctl kill -s KILL "$UNIT" 2> /dev/null
      rm -f /etc/systemd/system/cachedisk-e2edisk.service /etc/systemd/system/cachedisk-e2edisk.stop.service \
        '/etc/systemd/system/srv-cachedisk\x2ddisk\x2de2e.mount' /etc/udev/rules.d/61-cachedisk-e2edisk.rules
      systemctl daemon-reload
    }
  fi
  rm -f /etc/cachedisk/e2edisk.conf /etc/cachedisk/e2edisk.status /etc/cachedisk/e2edisk.log \
    /etc/cachedisk/e2edisk.control /var/lib/cachedisk/e2edisk-cache.bin /usr/local/bin/cachedisk
  rmdir /etc/cachedisk 2> /dev/null
  if [ -z "$HAD_VAR_DIR" ]; then rmdir /var/lib/cachedisk 2> /dev/null; fi
  umount "$DATA_MNT" 2> /dev/null
  rmdir "$MNT" "$DATA_MNT" 2> /dev/null
  if [ -z "$HAD_SRV" ]; then rmdir /srv 2> /dev/null; fi
  if [ -n "$SDEBUG" ]; then
    udevadm settle
    sleep 1
    rmmod scsi_debug 2>> "$LOG" && log "unloaded scsi_debug"
  fi
  if [ -n "$LOOP_FILE" ]; then
    losetup -d "/dev/$DISK" 2>> "$LOG"
    rm -f "$LOOP_FILE"
  fi
  if [ -n "$ROT_WAS" ]; then echo "$ROT_WAS" > "$ROT" && log "$ROT is $ROT_WAS again"; fi
  if [ -n "$NBD_LOADED" ]; then sleep 1 && rmmod nbd 2> /dev/null && log "unloaded the nbd module"; fi
  journalctl --since "$T0" --no-pager -o short-precise -u "$UNIT" -u "$MOUNT_UNIT" > "$OUT/journal.txt" 2>&1
  if [ -n "$OWNER" ]; then chown -R "$OWNER" "$OUT"; fi
}
trap cleanup EXIT

if [ ! -d /sys/module/nbd ]; then modprobe nbd 2> /dev/null && NBD_LOADED=yes; fi

# The cache goes on the root file system: a disk that says it is a hard
# disk is called an SSD while the test runs.
sys=$(readlink -f "/sys/dev/block/$(findmnt -no MAJ:MIN / | tr -d ' ')")
for d in "$sys" "${sys%/*}"; do
  if [ -w "$d/queue/rotational" ]; then
    ROT=$d/queue/rotational
    break
  fi
done
if [ -n "$ROT" ] && [ "$(cat "$ROT")" = 1 ]; then
  echo 0 > "$ROT" && ROT_WAS=1 && log "the root file system's disk says it is a hard disk: $ROT is 0 while the test runs"
fi
# The disk this computer runs from.
SYSTEM_DISK=$(lsblk -no PKNAME "$(findmnt -no SOURCE /)" 2> /dev/null | head -n 1)

# The test disk: GPT, a 256 MiB ext4 partition, mounted, then free space.
if modprobe scsi_debug dev_size_mb=1600 sector_size=512 num_tgts=1 max_luns=1 2>> "$LOG"; then
  SDEBUG=yes
  wait_for 20 sdebug_disk
  DISK=$(sdebug_disk)
  SDEBUG_HOST=$(basename "$(readlink -f "/sys/block/$DISK/device")" | cut -d: -f1)
  what="scsi_debug disk /dev/$DISK (host$SDEBUG_HOST)"
else
  LOOP_FILE=$OUT/disk.img
  truncate -s 1600M "$LOOP_FILE"
  DISK=$(losetup -P --show -f "$LOOP_FILE" | sed 's|^/dev/||')
  what="loop device /dev/$DISK on $LOOP_FILE (scsi_debug did not load)"
fi
if [ -z "$DISK" ] || [ ! -b "/dev/$DISK" ]; then
  result FAIL "test disk" "no test disk: $what"
  exit 1
fi
printf 'label: gpt\nsize=256MiB, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=data\n' |
  sfdisk --quiet "/dev/$DISK" >> "$LOG" 2>&1
partx --update "/dev/$DISK" >> "$LOG" 2>&1
udevadm settle
if wait_for 10 test -b "$(part 1)" && mkfs.ext4 -q -F "$(part 1)" >> "$LOG" 2>&1 && mkdir -p "$DATA_MNT" &&
  mount "$(part 1)" "$DATA_MNT" && echo neighbour > "$DATA_MNT/hello.txt"; then
  result PASS "test disk" "$what: $(part 1) mounted at $DATA_MNT, free space after it"
else
  result FAIL "test disk" "$what: cannot make and mount $(part 1)"
  exit 1
fi
if [ -n "$SDEBUG" ]; then
  echo "| | | the disk this computer runs from: ${SYSTEM_DISK:-unknown} |" >> "$SUMMARY"
elif [ "$PULL_TEST" = yes ]; then
  result FAIL "pull" "the scsi_debug module did not load (linux-modules-extra has it): the disk cannot be pulled"
fi
make_data

# volumes: the free space is offered; what is in use is not.
picks > "$OUT/picks.txt"
FREE=$(awk -F'\t' -v d="$DISK" 'index($1, "free:" d ":") == 1 && $2 == "-" { print $1 }' "$OUT/picks.txt" | head -n 1)
if [ -n "$FREE" ]; then result PASS "volumes free" "$FREE"; else
  result FAIL "volumes free" "no free space offered on $DISK: $(tr '\n' ' ' < "$OUT/picks.txt" | cut -c1-300)"
  exit 1
fi
PART1=$(awk -F'\t' -v d="$DISK" 'index($1, "part:" d ":1:") == 1 { print $1 "\t" $2 }' "$OUT/picks.txt" | head -n 1)
if echo "$PART1" | grep -q "mounted at $DATA_MNT"; then result PASS "volumes in use" "${PART1//	/: }"; else
  result FAIL "volumes in use" "the mounted partition is not blocked: ${PART1:-not listed}"
fi
WHOLE=$(awk -F'\t' -v d="$DISK" 'index($1, "whole:" d ":") == 1 { print $1 "\t" $2 }' "$OUT/picks.txt" | head -n 1)
if [ -n "$WHOLE" ] && [ "${WHOLE#*	}" != "-" ]; then result PASS "volumes whole disk" "${WHOLE//	/: }"; else
  result FAIL "volumes whole disk" "the whole test disk is not blocked: ${WHOLE:-not listed}"
fi
if [ -n "$SYSTEM_DISK" ]; then
  open=$(awk -F'\t' -v d="$SYSTEM_DISK" '(index($1, "whole:" d ":") == 1 || index($1, "free:" d ":") == 1 ||
    index($1, "part:" d ":") == 1) && $2 == "-" { print $1 }' "$OUT/picks.txt")
  if [ -z "$open" ]; then
    result PASS "volumes system disk" "nothing on $SYSTEM_DISK can be picked: $(grep -m1 -F ":$SYSTEM_DISK:" "$OUT/picks.txt" | cut -f2)"
  else
    result FAIL "volumes system disk" "offered on the disk this computer runs from: $open"
  fi
fi

# refusals: the mounted partition and the whole disk.
for p in "${PART1%%	*}" "${WHOLE%%	*}"; do
  [ -n "$p" ] || continue
  kind=${p%%:*}
  request "disk_pick = $p" "format = yes" "erase_other_data = yes" | "$BIN" setup > "$OUT/refuse-$kind.txt" 2>&1
  rc=$?
  left=$(leftovers)
  if [ $rc != 0 ] && grep -q '^error: ' "$OUT/refuse-$kind.txt" && [ -z "$left" ] && mountpoint -q "$DATA_MNT" &&
    [ "$(partitions | wc -l)" = 1 ]; then
    result PASS "refuse $kind" "$(said "refuse-$kind" 1)"
  else
    result FAIL "refuse $kind" "exit $rc; left: ${left:-nothing}; $(said "refuse-$kind" 3)"
  fi
done

# setup: a new partition in the free space, named on the command line as
# the app names it (from volumes' named), as the password prompt shows it.
FREE_NAMED=$(awk -F'\t' -v p="$FREE" '$1 == p { print $4 }' "$OUT/picks.txt")
request "disk_pick = $FREE" "format = yes" > "$OUT/request.txt"
"$BIN" setup "$NAME" "$FREE_NAMED" < "$OUT/request.txt" > "$OUT/setup.txt" 2>&1
rc=$?
GUID=$(sed -n 's/^ *disk_partition *= *//p' "$CONF" 2> /dev/null | tr -d ' ')
if [ $rc = 0 ] && grep -qx "done: the drive $NAME is set up and mounted at $MNT" "$OUT/setup.txt" &&
  grep -qx 'backend = disk' "$CONF" && [ -n "$GUID" ]; then
  result PASS "setup" "$(said setup 1); disk_partition = $GUID"
else
  result FAIL "setup" "exit $rc: $(said setup 4)"
  exit 1
fi
partitions > "$OUT/partitions.txt"
ours=$(awk -F'\t' -v g="$GUID" '$3 == g' "$OUT/partitions.txt")
if [ "$(echo "$ours" | cut -f2)" = "$OUR_TYPE" ] && [ "$(echo "$ours" | cut -f4)" = "cachedisk $NAME" ] &&
  [ "$(wc -l < "$OUT/partitions.txt")" = 2 ]; then
  result PASS "setup partition" "partition $(echo "$ours" | cut -f1) of $DISK: type $OUR_TYPE, named \"cachedisk $NAME\""
else
  result FAIL "setup partition" "$(tr '\n' ' ' < "$OUT/partitions.txt")"
fi
if mountpoint -q "$DATA_MNT" && [ "$(cat "$DATA_MNT/hello.txt")" = neighbour ]; then
  result PASS "setup neighbour" "$(part 1) is still mounted at $DATA_MNT and reads back"
else
  result FAIL "setup neighbour" "$(part 1) is no longer mounted, or its file changed"
fi
if [ "$(findmnt -no FSTYPE "$MNT")" = ext4 ] && ! grep -q network-online "/etc/systemd/system/$UNIT"; then
  result PASS "setup service" "ext4 mounted at $MNT; $UNIT starts after $(sed -n 's/^After=//p' "/etc/systemd/system/$UNIT")"
else
  result FAIL "setup service" "$(findmnt -no FSTYPE "$MNT"); $(grep -E '^(After|Wants)=' "/etc/systemd/system/$UNIT" | tr '\n' ' ')"
fi
"$BIN" status -c "$CONF" >> "$LOG" 2>&1

# write: a copy verifies after a fresh mount.
if (cp -r "$OUT/src" "$MNT/w" && sync -f "$MNT/w") >> "$LOG" 2>&1 && remount && verify "$MNT/w" >> "$LOG" 2>&1; then
  result PASS "write" "$(du -sh "$MNT/w" | cut -f1) copied; every file verifies after a fresh mount"
else
  result FAIL "write" "the copy failed or did not verify"
fi

# crash: kill -9 during a copy; systemd starts serve again.
crash() {
  local old t
  old=$(main_pid)
  t=$(date '+%Y-%m-%d %H:%M:%S')
  kill -9 "$old"
  if wait_for 30 new_serve "$old" && journal_has "$t" "took back"; then
    result PASS "crash restart" "systemd started serve again (pid $old -> $(main_pid)); it took the device back"
  else
    result FAIL "crash restart" "no new serve took the device back"
  fi
}
if copy_during c crash; then result PASS "crash copy" "the copy finished"; else
  result FAIL "crash copy" "$(tail -n 2 "$OUT/copy-c.log" | tr '\n' ' ')"
fi
remount
check "crash verify" "every file reads back intact" verify "$MNT/c"

# pull: the disk leaves the system during a copy and comes back.
pull() {
  local t0 t down up
  t0=$(date +%s)
  t=$(date '+%Y-%m-%d %H:%M:%S')
  echo 1 > "/sys/block/$DISK/device/delete"
  wait_for 30 sh -c "grep -q '^nas = down' '$STATUS'" && down=$(status_of nas)
  sleep 5
  echo '- - -' > "/sys/class/scsi_host/host$SDEBUG_HOST/scan"
  udevadm settle
  wait_for 30 sdebug_disk && DISK=$(sdebug_disk)
  wait_for 90 sh -c "grep -q '^nas = up' '$STATUS'" && up=yes
  if [ -n "${down:-}" ] && [ -n "${up:-}" ]; then
    result PASS "pull" "away: \"$down\"; back as /dev/$DISK, up again $(($(date +%s) - t0)) s after it left"
  else
    result FAIL "pull" "down: ${down:-never seen}; up again: ${up:-no}; now: $(status_of nas)"
  fi
  # What the drive said meanwhile names the disk, not a NAS. Under
  # systemd its log is the journal.
  case "${down:-}" in
    *NAS*) result FAIL "pull wording" "the status said \"$down\"" ;;
    *) if wait_for 10 journal_has "$t" ' disk link down: '; then
         result PASS "pull wording" "the status and the drive's journal name the disk"
       else
         result FAIL "pull wording" "no \"disk link down\" in the journal of $UNIT"
       fi ;;
  esac
}
if [ -n "$SDEBUG" ]; then
  if copy_during p pull; then result PASS "pull copy" "the copy finished"; else
    result FAIL "pull copy" "$(tail -n 2 "$OUT/copy-p.log" | tr '\n' ' ')"
  fi
  if wait_for 120 sh -c "[ \"\$(sed -n 's/^log_used_bytes = //p' '$STATUS')\" = 0 ]"; then
    result PASS "pull write-back" "the write log is empty: everything reached the partition"
  else
    result FAIL "pull write-back" "the write log still holds $(status_of log)"
  fi
  remount
  check "pull verify" "every file reads back intact" verify "$MNT/p"
fi

# remove: everything is written back; the partition stays.
printf 'name = %s\n' "$NAME" | "$BIN" remove > "$OUT/remove.txt" 2>&1
rc=$?
left=$(leftovers)
if [ $rc = 0 ] && grep -qx "done: the drive $NAME is removed; its volume on the disk keeps everything it holds" \
  "$OUT/remove.txt" && [ -z "$left" ]; then
  result PASS "remove" "$(said remove 1)"
else
  result FAIL "remove" "exit $rc; left: ${left:-nothing}; $(said remove 3)"
fi
picks > "$OUT/picks-after.txt"
KEEP=$(awk -F'\t' -v d="$DISK" -v g="$GUID" 'index($1, "keep:" d ":") == 1 && index($1, g) && $2 == "-" { print $1 "\t" $3 }' \
  "$OUT/picks-after.txt" | head -n 1)
if echo "$KEEP" | grep -q "\"label\": \"$NAME\"" && echo "$KEEP" | grep -q '"dirty": false' &&
  [ "$(partitions | wc -l)" = 2 ] && mountpoint -q "$DATA_MNT"; then
  result PASS "remove partition" "kept, offered again: ${KEEP%%	*}"
else
  result FAIL "remove partition" "${KEEP:-no keep pick}; $(partitions | tr '\n' ' ')"
fi

# keep: setup again keeps what the partition holds.
request "disk_pick = ${KEEP%%	*}" > "$OUT/request-keep.txt"
"$BIN" setup < "$OUT/request-keep.txt" > "$OUT/setup-keep.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -q "keeping what it holds" "$OUT/setup-keep.txt" && mountpoint -q "$MNT" &&
  grep -qx "disk_partition = $GUID" "$CONF"; then
  result PASS "keep" "$(said setup-keep 1)"
else
  result FAIL "keep" "exit $rc: $(said setup-keep 4)"
fi
dirs="$MNT/w $MNT/c"
if [ -n "$SDEBUG" ]; then dirs="$dirs $MNT/p"; fi
bad=
for d in $dirs; do verify "$d" >> "$LOG" 2>&1 || bad="$bad $d"; done
if [ -z "$bad" ]; then result PASS "keep verify" "every file of$(echo " $dirs" | sed "s| $MNT/| |g") reads back from the partition"; else
  result FAIL "keep verify" "did not verify:$bad"
fi
printf 'name = %s\n' "$NAME" | "$BIN" remove > "$OUT/remove-2.txt" 2>&1
rc=$?
left=$(leftovers)
if [ $rc = 0 ] && [ -z "$left" ]; then result PASS "remove again" "$(said remove-2 1)"; else
  result FAIL "remove again" "exit $rc; left: ${left:-nothing}; $(said remove-2 3)"
fi

{
  echo
  echo "$PASSED passed, $FAILED failed."
} >> "$SUMMARY"
log "$PASSED passed, $FAILED failed"
[ "$FAILED" = 0 ]
