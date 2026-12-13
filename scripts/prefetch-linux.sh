#!/usr/bin/env bash
# Prefetch on Linux, end to end through the kernel's NBD driver, with its
# speeds: how a game or folder gets onto the SSD cache ahead of use.
#
#   sudo scripts/prefetch-linux.sh [path/to/cachedisk] [results dir]
#
# By default `cachedisk ram-target` stands in for the NAS. With
# NAS_SETTINGS=FILE (the nas_* lines of a cachedisk configuration: nas_serial,
# nas_target, nas_portal, nas_chap_user, nas_chap_secret_file,
# nas_initiator_name) and WIPE_NAS_VOLUME=yes it runs against a real NAS
# volume, which it wipes: it refuses a volume that holds anything but a
# blank disk or an earlier run of the end-to-end tests (label e2e-trial).
#
# The drive gets a partition table with ext4 and XFS, each filled with
# DATA_MIB of test data (BIG_MIB files plus SMALL_FILES small ones), and
# everything is written back to the NAS. Then, for both file systems:
#
#   cold      from an empty cache, every file read back and hashed, so
#             from the NAS
#   plan      cachedisk prefetch --plan: every byte of the files found on
#             the disk, none to read through the file system
#   prefetch  from an empty cache again, cachedisk prefetch on each file
#             system's folder: how long it took, how fast, nothing missed
#   games     a Steam library on the ext4 file system: cachedisk games lists
#             its game with its size and how much is on the SSD, cachedisk
#             prefetch --game loads it (its folder and its workshop item),
#             and then all of it is on the SSD
#   warm      after a restart, every file read back and hashed, and at
#             least 99% of what was read came from the SSD cache
#
# Every read-back runs VERIFY_THREADS readers at once on a fresh mount, so
# nothing comes from the page cache. Sizes (environment): DATA_MIB, BIG_MIB,
# SMALL_FILES, CACHE_SIZE (must hold both copies), LOG_SIZE. Needs root,
# the nbd module, sfdisk, mkfs.ext4 and mkfs.xfs. Every step prints PASS or
# FAIL; results land in summary.md in the results directory.
set -uo pipefail

BIN=$(readlink -f "${1:-target/release/cachedisk}")
OUT=$(mkdir -p "${2:-prefetch-linux-results}" && readlink -f "${2:-prefetch-linux-results}")
NAS_SETTINGS=${NAS_SETTINGS:-}
DATA_MIB=${DATA_MIB:-256}
BIG_MIB=${BIG_MIB:-8}
SMALL_FILES=${SMALL_FILES:-300}
CACHE_SIZE=${CACHE_SIZE:-1536M}
LOG_SIZE=${LOG_SIZE:-256M}
VERIFY_THREADS=${VERIFY_THREADS:-8}
# Each file system's partition: the data, room for the file system, and
# XFS's smallest size.
PART_MIB=$((DATA_MIB * 5 / 4 + 128))
[ "$PART_MIB" -lt 400 ] && PART_MIB=400
NAS_SIZE=${NAS_SIZE:-$((PART_MIB * 2 + 8))M}
LABEL=e2e-trial
NAME=e2e-prefetch
MNT=("$OUT/ext4" "$OUT/xfs")
CONF="$OUT/cachedisk.conf"
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
NAS_PORT=${NAS_PORT:-3272}
NAS_IQN=iqn.2026-12.local.cachedisk:e2e-prefetch-nas
NAS_SERIAL=NASDISKE2E0002

NAS_PID=
SERVE_PID=
SERVES=0
DEV=
PASSED=0
FAILED=0
DATA_BYTES=0
GAME_BYTES=0

mkdir -p "${MNT[@]}"
: > "$LOG"
{
  echo "# cachedisk prefetch on Linux, $(uname -m), kernel $(uname -r)"
  echo
  echo "$("$BIN" --version 2>&1); NAS: $([ -n "$NAS_SETTINGS" ] && echo "a real NAS volume" || echo "ram-target");" \
    "$DATA_MIB MiB of test data on each of ext4 and XFS"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
mibps() { awk -v m="$1" -v a="$2" -v b="$3" 'BEGIN { printf "%.0f MiB/s", m / 1048576 / (b - a) }'; }
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    [ "$SERVES" -gt 0 ] && grep -vE 'INFO  last [0-9]+ s:' "$OUT/serve-$SERVES.log" | tail -n 15 | tee -a "$LOG"
  fi
}
# A number from a JSON line: jnum LINE KEY
jnum() { echo "$1" | grep -o "\"$2\":[0-9]*" | head -1 | cut -d: -f2; }
wait_gone() { # wait_gone PID SECONDS
  for _ in $(seq $(($2 * 10))); do
    kill -0 "$1" 2> /dev/null || return 0
    sleep 0.1
  done
  return 1
}

nas_start() {
  printf 'e2e-nas-secret02\n' > "$OUT/nas-chap.txt"
  "$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size "$NAS_SIZE" --block-size 4096 \
    --serial "$NAS_SERIAL" --iqn "$NAS_IQN" --chap-user nas --chap-secret-file "$OUT/nas-chap.txt" \
    > "$OUT/ram-target.log" 2>&1 &
  NAS_PID=$!
  for _ in $(seq 100); do
    grep -q "serving a" "$OUT/ram-target.log" && return 0
    sleep 0.1
  done
  return 1
}

# serve_start: starts serve and waits until it serves /dev/nbdN (in DEV)
# and the kernel has read its partitions.
serve_start() {
  SERVES=$((SERVES + 1))
  local out="$OUT/serve-$SERVES.log"
  "$BIN" serve -c "$CONF" > "$out" 2>&1 &
  SERVE_PID=$!
  for _ in $(seq 600); do
    DEV=$(sed -n 's/.*serving the disk as \(\/dev\/nbd[0-9]*\).*/\1/p' "$out" | head -1)
    if [ -n "$DEV" ]; then
      udevadm settle 2> /dev/null || sleep 0.5
      return 0
    fi
    kill -0 "$SERVE_PID" 2> /dev/null || break
    sleep 0.1
  done
  log "serve $SERVES did not start:"
  tail -n 20 "$out" | tee -a "$LOG"
  return 1
}

serve_log() { cat "$OUT/serve-$SERVES.log"; }

# The NBD devices this trial's serve has attached.
our_devices() {
  local b
  for b in /sys/block/nbd*/backend; do
    [ -r "$b" ] && grep -q "^nasdisk:$NAME:" "$b" 2> /dev/null && basename "$(dirname "$b")"
  done
}

wait_released() { # wait_released SECONDS
  for _ in $(seq $(($1 * 10))); do
    [ -z "$(our_devices)" ] && return 0
    sleep 0.1
  done
  return 1
}

# Waits for the partitions of DEV to appear.
wait_parts() {
  for _ in $(seq 100); do
    [ -b "${DEV}p1" ] && [ -b "${DEV}p2" ] && return 0
    blockdev --rereadpt "$DEV" 2> /dev/null
    udevadm settle 2> /dev/null || sleep 0.1
  done
  return 1
}

mount_both() {
  wait_parts && timeout -k 5 60 mount "${DEV}p1" "${MNT[0]}" && timeout -k 5 60 mount "${DEV}p2" "${MNT[1]}"
}

umount_both() {
  local m rc=0
  for m in "${MNT[@]}"; do
    if mountpoint -q "$m"; then timeout -k 5 300 umount "$m" || rc=1; fi
  done
  udevadm settle 2> /dev/null
  return $rc
}

# Unmounts and stops serve (a clean stop keeps the cache warm).
stop_serve() {
  umount_both && "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 && wait_gone "$SERVE_PID" 30 && wait_released 10
}

make_data() {
  local src="$OUT/src"
  rm -rf "$src"
  mkdir -p "$src/small"
  local n=$((DATA_MIB / BIG_MIB))
  for i in $(seq "$n"); do
    head -c $((BIG_MIB << 20)) /dev/urandom > "$src/big-$i.bin"
  done
  for i in $(seq "$SMALL_FILES"); do
    head -c $((RANDOM * 3 + 1)) /dev/urandom > "$src/small/f-$i.bin"
  done
  (cd "$src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/manifest.txt"
  DATA_BYTES=$(find "$src" -type f -printf '%s\n' | awk '{ s += $1 } END { print s + 0 }')
  rm -f "$OUT"/manifest.part.*
  split -n r/"$VERIFY_THREADS" -d -a 3 "$OUT/manifest.txt" "$OUT/manifest.part."
  # A Steam game: its folder, and a workshop item.
  rm -rf "$OUT/game"
  mkdir -p "$OUT/game/common/Spacewar/data" "$OUT/game/workshop/content/480/1234"
  for i in 1 2 3; do head -c $((6 << 20)) /dev/urandom > "$OUT/game/common/Spacewar/data/pak-$i.bin"; done
  head -c 12345 /dev/urandom > "$OUT/game/common/Spacewar/spacewar"
  head -c $((1 << 20)) /dev/urandom > "$OUT/game/workshop/content/480/1234/item.bin"
  GAME_BYTES=$(find "$OUT/game/common/Spacewar" -type f -printf '%s\n' | awk '{ s += $1 } END { print s + 0 }')
  printf '"AppState"\n{\n\t"appid"\t\t"480"\n\t"name"\t\t"Spacewar"\n\t"StateFlags"\t\t"4"\n\t"installdir"\t\t"Spacewar"\n\t"LastPlayed"\t\t"1797000000"\n\t"SizeOnDisk"\t\t"%s"\n}\n' \
    "$GAME_BYTES" > "$OUT/game/appmanifest_480.acf"
}

# verify DIR: every file of the manifest read back and hashed, by
# VERIFY_THREADS readers at once.
verify() {
  local part pids=() rc=0
  for part in "$OUT"/manifest.part.*; do
    [ -s "$part" ] || continue
    (cd "$1" && timeout -k 5 3600 sha256sum --quiet -c "$part") &
    pids+=($!)
  done
  for part in "${pids[@]}"; do wait "$part" || rc=1; done
  return $rc
}

# read_back STEP DETAIL: every file on both file systems, on a fresh mount;
# leaves the rate in RATE.
RATE=
read_back() {
  local t0 ok=yes m
  t0=$(now)
  for m in "${MNT[@]}"; do verify "$m/data" >> "$LOG" 2>&1 || ok=no; done
  RATE=$(mibps $((DATA_BYTES * 2)) "$t0" "$(now)")
  if [ $ok = yes ]; then result PASS "$1" "$2 ($RATE)"; else result FAIL "$1" "$2: a file differs"; fi
}

# The share of the last serve's reads that came from the SSD, from its totals.
ssd_share() {
  grep -h "totals:" "$OUT/serve-$SERVES.log" | grep -o "[0-9.]*% from the SSD" | head -1 | cut -d% -f1
}

cleanup() {
  umount_both 2> /dev/null
  if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null; then
    "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"
    wait_gone "$SERVE_PID" 30
  fi
  if [ -n "$(our_devices)" ] && [ -f "$OUT/cache.bin" ]; then
    log "devices still attached: $(our_devices | tr '\n' ' '); taking them back to let them go"
    serve_start && { "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"; }
    wait_gone "$SERVE_PID" 30
  fi
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  rm -rf "$OUT/src" "$OUT/game" "$OUT/cache.bin" "$OUT"/manifest.part.*
}
trap cleanup EXIT

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
for t in sfdisk mkfs.ext4 mkfs.xfs; do
  if ! command -v "$t" > /dev/null; then
    echo "$t is missing (packages fdisk, e2fsprogs, xfsprogs)" >&2
    exit 2
  fi
done
modprobe nbd 2> /dev/null || true
log "cachedisk prefetch trial: $BIN on $(uname -m), kernel $(uname -r)"

# Setup: the NAS (or its stand-in), the configuration, the cache and the
# volume.
if [ -n "$NAS_SETTINGS" ]; then
  if [ "${WIPE_NAS_VOLUME:-}" != yes ]; then
    echo "NAS_SETTINGS names a real NAS volume, which this trial wipes: set WIPE_NAS_VOLUME=yes" >&2
    exit 2
  fi
  grep -E '^ *nas_' "$NAS_SETTINGS" > "$CONF"
else
  if ! nas_start; then
    result FAIL setup "ram-target did not start"
    exit 1
  fi
  cat > "$CONF" << EOF
nas_serial = $NAS_SERIAL
nas_target = $NAS_IQN
nas_portal = 127.0.0.1:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = $OUT/nas-chap.txt
nas_initiator_name = iqn.2026-12.local.cachedisk.client:e2e-prefetch
EOF
fi
cat >> "$CONF" << EOF
cache_path = $OUT/cache.bin
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
name = $NAME
frontend = nbd
stats_interval = 10
EOF
if [ -n "$(our_devices)" ]; then
  result FAIL setup "an earlier run's device is still attached: $(our_devices | tr '\n' ' ')"
  exit 1
fi
info=$("$BIN" image-info -c "$CONF" 2>&1)
rc=$?
echo "$info" >> "$LOG"
if [ $rc != 0 ] || ! echo "$info" | grep -qE "^(blank \(not formatted\)|label: *\"$LABEL\")"; then
  result FAIL setup "refusing to wipe the NAS volume: it is neither blank nor an earlier run of the end-to-end tests"
  exit 1
fi
rm -f "$OUT/cache.bin"
if "$BIN" cache-create -c "$CONF" >> "$LOG" 2>&1 &&
  "$BIN" image-format -c "$CONF" --yes-destroy-data --label "$LABEL" >> "$LOG" 2>&1; then
  result PASS setup "cache and volume created"
else
  result FAIL setup "cache-create or image-format failed"
  exit 1
fi
if nas_speed=$("$BIN" bench-nas -c "$CONF" --seconds 10 2>> "$LOG" | tail -n 1); then
  result PASS "NAS direct" "sequential 1 MiB reads, 4 streams: $(echo "$nas_speed" | sed 's/^ *//')"
fi
t0=$(now)
make_data
log "test data: $(du -sh "$OUT/src" | cut -f1) in $(wc -l < "$OUT/manifest.txt") files, made in $(secs "$t0" "$(now)") s"

# The file systems: ext4 1 MiB in, XFS after it, both on 1 MiB boundaries.
if ! serve_start; then
  result FAIL attach "serve did not attach a device"
  exit 1
fi
size=$((PART_MIB * 2048))
if printf 'label: gpt\nstart=2048, size=%d, type=linux\nstart=%d, size=%d, type=linux\n' \
  "$size" $((2048 + size + 2048)) "$size" | sfdisk -q "$DEV" >> "$LOG" 2>&1 && wait_parts &&
  timeout -k 5 600 mkfs.ext4 -q -F "${DEV}p1" >> "$LOG" 2>&1 &&
  timeout -k 5 600 mkfs.xfs -q -f "${DEV}p2" >> "$LOG" 2>&1 && mount_both; then
  result PASS "file systems" "ext4 on ${DEV}p1, XFS on ${DEV}p2, $PART_MIB MiB each"
else
  result FAIL "file systems" "partitioning, mkfs or mount failed"
  exit 1
fi
t0=$(now)
ok=yes
for m in "${MNT[@]}"; do cp -r "$OUT/src" "$m/data" || ok=no; done
lib="${MNT[0]}/SteamLibrary/steamapps"
mkdir -p "$lib" && cp -r "$OUT/game/common" "$OUT/game/workshop" "$OUT/game/appmanifest_480.acf" "$lib/" || ok=no
sync
if [ $ok = yes ]; then
  result PASS copy "the test data on both, in $(secs "$t0" "$(now)") s"
else
  result FAIL copy "cp failed"
fi

# Everything to the NAS, and an empty cache.
umount_both
t0=$(now)
if out=$(timeout -k 5 3600 "$BIN" detach -c "$CONF" 2>&1) && echo "$out" | grep -q "^Detached" &&
  wait_gone "$SERVE_PID" 30 && wait_released 10 && "$BIN" cache-discard -c "$CONF" --yes >> "$LOG" 2>&1; then
  result PASS detach "written back in $(secs "$t0" "$(now)") s, cache emptied"
else
  result FAIL detach "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
fi

# cold: from the NAS.
if serve_start && mount_both; then
  read_back cold "every file reads back intact, from the NAS"
  cold=$RATE
else
  result FAIL cold "serve or mount failed"
fi
if ! { stop_serve && "$BIN" cache-discard -c "$CONF" --yes >> "$LOG" 2>&1; }; then
  result FAIL cold "stop or discard failed"
fi

# plan and prefetch, from an empty cache.
if ! { serve_start && mount_both; }; then
  result FAIL prefetch "serve or mount failed"
  exit 1
fi
for i in 0 1; do
  fs=$([ $i = 0 ] && echo ext4 || echo XFS)
  plan=$("$BIN" prefetch -c "$CONF" --plan --json "${MNT[$i]}/data" 2>> "$LOG" | grep '"event":"plan"')
  echo "$plan" >> "$LOG"
  on_disk=$(jnum "$plan" on_disk)
  if [ "$(jnum "$plan" bytes)" = "$DATA_BYTES" ] && [ "$(jnum "$plan" read_files)" = 0 ] &&
    [ "${on_disk:-0}" -ge "$DATA_BYTES" ]; then
    result PASS "plan $fs" "$((on_disk >> 20)) MiB of disk ranges for $((DATA_BYTES >> 20)) MiB of files, none read through"
  else
    result FAIL "plan $fs" "$plan"
  fi
  t0=$(now)
  out=$(timeout -k 5 3600 "$BIN" prefetch -c "$CONF" --json "${MNT[$i]}/data" 2>> "$LOG")
  t1=$(now)
  done_line=$(echo "$out" | grep '"event":"done"')
  echo "$done_line" >> "$LOG"
  fetched=$(jnum "$done_line" fetched)
  skipped=$(jnum "$done_line" skipped)
  if echo "$done_line" | grep -q '"state":"done"' && [ "$(jnum "$done_line" missed)" = 0 ] &&
    [ $((${fetched:-0} + ${skipped:-0})) -ge "$DATA_BYTES" ]; then
    result PASS "prefetch $fs" "$((fetched >> 20)) MiB fetched from the NAS in $(secs "$t0" "$t1") s ($(mibps "$fetched" "$t0" "$t1"))"
  else
    result FAIL "prefetch $fs" "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
  fi
done

# games: the Steam game on ext4, listed, prefetched by name, then on the SSD.
share_pct() { # share_pct JSON-LINES APPID: "on_ssd on_disk bytes" of its share line
  local l
  l=$(echo "$1" | grep '"event":"share"' | grep "\"appid\":$2,")
  [ -n "$l" ] && echo "$(jnum "$l" on_ssd) $(jnum "$l" on_disk) $(jnum "$l" bytes)"
}
games=$("$BIN" games -c "$CONF" --json 2>> "$LOG")
echo "$games" >> "$LOG"
game=$(echo "$games" | grep '"event":"game"' | grep '"appid":480,')
read -r g_ssd g_disk g_bytes <<< "$(share_pct "$games" 480)"
if [ -n "$game" ] && [ "$(jnum "$game" size)" = "$GAME_BYTES" ] && echo "$game" | grep -q 'workshop' &&
  [ -n "${g_disk:-}" ] && [ "${g_disk:-0}" -gt 0 ] && [ "${g_bytes:-0}" -gt "$GAME_BYTES" ] && [ "$g_ssd" -lt "$g_disk" ]; then
  result PASS games "cachedisk games lists Spacewar: $((GAME_BYTES >> 20)) MiB, its workshop item, $((g_ssd * 100 / g_disk))% on the SSD"
else
  result FAIL games "$(echo "$games" | tr '\n' ' ' | cut -c1-600)"
fi
out=$(timeout -k 5 600 "$BIN" prefetch -c "$CONF" --json --game spacewar 2>> "$LOG")
done_line=$(echo "$out" | grep '"event":"done"')
echo "$done_line" >> "$LOG"
games=$("$BIN" games -c "$CONF" --json 2>> "$LOG")
echo "$games" >> "$LOG"
read -r g_ssd g_disk g_bytes <<< "$(share_pct "$games" 480)"
if echo "$done_line" | grep -q '"state":"done"' && [ "$(jnum "$done_line" missed)" = 0 ] &&
  [ -n "${g_disk:-}" ] && [ "${g_disk:-0}" -gt 0 ] && [ "$g_ssd" = "$g_disk" ]; then
  result PASS "game prefetch" "cachedisk prefetch --game spacewar: $(($(jnum "$done_line" fetched) >> 20)) MiB fetched, then 100% on the SSD"
else
  result FAIL "game prefetch" "$done_line / share ${g_ssd:-?} of ${g_disk:-?}"
fi

# warm: after a restart, what serve counts is the read-back alone.
if stop_serve && serve_start && mount_both; then
  read_back warm "every file reads back intact after the prefetch"
  warm=$RATE
else
  result FAIL warm "serve or mount failed"
fi
if stop_serve; then
  hit=$(ssd_share)
  if [ -n "$hit" ] && awk -v h="$hit" 'BEGIN { exit !(h >= 99.0) }'; then
    result PASS "from the SSD" "$hit% of the read-back came from the SSD cache"
  else
    result FAIL "from the SSD" "${hit:-no}% of the read-back came from the SSD cache"
  fi
else
  result FAIL end "stop failed"
fi
result PASS speeds "reading and hashing every file, $VERIFY_THREADS at once: from the NAS ${cold:-?}, after the prefetch ${warm:-?}"
grep -h "totals:" "$OUT"/serve-*.log >> "$LOG"

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
log "passed $PASSED, failed $FAILED"
[ "$FAILED" = 0 ]
