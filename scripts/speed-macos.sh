#!/usr/bin/env bash
# Speed of reads from the SSD cache through cachedisk's macOS drive, the
# disk image macOS attaches from serve's own NFS server, with settings
# side by side: the macOS counterpart of speed-linux.sh, smaller.
#
#   sudo scripts/speed-macos.sh [path/to/cachedisk] [results dir]
#
# `cachedisk ram-target` stands in for the NAS, as in e2e-macos-nfs.sh.
# The script makes the cache and formats the volume, serves the drive,
# writes SPAN of random data to its raw device, waits for the write log to
# empty and reads it all once, so that all of it is in the SSD cache. Then
# ROUNDS times, for each variant of VARIANTS ("name:setting, setting;
# name:setting", as in speed-linux.sh), in an order that turns from round
# to round, serve starts again (a warm start) with the variant's settings
# and fio reads all of SPAN once from the raw device (/dev/rdiskN), each
# thread its own part, after `purge` has emptied the file cache:
#
#   1M sequential reads by 1 thread
#   1M random reads by 8 threads, then by 32
#
# macOS's NFS client reads the disk image in blocks of up to 1 MiB and
# keeps them in the file cache, so reads that fit in it are not counted
# again: every test reads each block once. Results: summary.md (each
# test's average for each variant, also as a share of the first variant's,
# and the most requests serve had in flight in a second), results.csv
# (every run), the fio output and serve's logs. Needs root, fio and jq.
# fio keeps its jobs in System V shared memory, more than macOS allows by
# default for 32 of them: the script raises the limits while it runs. The
# last line printed is "speed-macos: done, exit code N".
set -uo pipefail

abspath() { (cd "$(dirname "$1")" && echo "$(pwd)/$(basename "$1")"); }
BIN=$(abspath "${1:-target/release/cachedisk}")
OUT=${2:-speed-macos-results}
mkdir -p "$OUT/fio"
OUT=$(cd "$OUT" && pwd)
SPAN=${SPAN:-2G}
CACHE_SIZE=${CACHE_SIZE:-2560M}
LOG_SIZE=${LOG_SIZE:-256M}
ROUNDS=${ROUNDS:-3}
VARIANTS=${VARIANTS:-}
LABEL=speed-trial
NAME=speed
CONF="$OUT/cachedisk.conf"
BASE_CONF="$OUT/base.conf"
STATUS="$OUT/$NAME.status"
SUMMARY="$OUT/summary.md"
CSV="$OUT/results.csv"
LOG="$OUT/log.txt"
NAS_PORT=${NAS_PORT:-3273}
NAS_IQN=iqn.2026-12.local.cachedisk:speed-nas
NAS_SERIAL=NASDISKSPEED002
EXPORT_MNT=/private/var/run/cachedisk/$NAME

# name (no commas: results.csv)|threads|fio options
TESTS=(
  "1M sequential (1 thread)|1|--rw=read --bs=1m"
  "1M random (8 threads)|8|--rw=randread --bs=1m"
  "1M random (32 threads)|32|--rw=randread --bs=1m"
)

NAS_PID=
SERVE_PID=
SERVES=0
SERVE_LOG=
DEV=

: > "$LOG"
log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
done_with() {
  log "speed-macos: done, exit code $1"
  exit "$1"
}
# tmo SECONDS command...: runs the command, killing it after SECONDS.
tmo() { perl -e 'alarm shift; exec @ARGV or die "cannot run $ARGV[0]: $!\n"' "$@"; }
# wait_gone PID SECONDS
wait_gone() {
  local i=0
  while [ $i -lt $(($2 * 10)) ]; do
    kill -0 "$1" 2> /dev/null || return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}
bytes() { # 512M, 1G and the like, in bytes
  awk -v s="$1" 'BEGIN { n = s + 0; u = toupper(substr(s, length(s)));
    if (u == "K") n *= 1024; else if (u == "M") n *= 1048576; else if (u == "G") n *= 1073741824;
    printf "%.0f\n", n }'
}

# The variants: names in VNAMES, their settings (one per line) in VCONFS.
VNAMES=()
VCONFS=()
if [ -n "$VARIANTS" ]; then
  IFS=';' read -ra parts <<< "$VARIANTS"
  for p in "${parts[@]}"; do
    p=$(echo "$p" | sed 's/^ *//; s/ *$//')
    [ -z "$p" ] && continue
    vname=${p%%:*}
    vconf=
    [ "$vname" != "$p" ] && vconf=${p#*:}
    if ! [[ "$vname" =~ ^[A-Za-z0-9_-]+$ ]]; then
      echo "variant name \"$vname\": use letters, digits, '-' and '_'" >&2
      exit 2
    fi
    VNAMES+=("$vname")
    VCONFS+=("$(echo "$vconf" | tr ',' '\n' | sed 's/^ *//; s/ *$//' | grep -v '^$')")
  done
fi
if [ ${#VNAMES[@]} = 0 ]; then
  VNAMES=(drive)
  VCONFS=("")
fi

nas_start() {
  printf 'speed-nas-secret\n' > "$OUT/nas-chap.txt"
  chmod 600 "$OUT/nas-chap.txt"
  "$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size "$NAS_SIZE" --block-size 4096 \
    --serial "$NAS_SERIAL" --iqn "$NAS_IQN" --chap-user nas --chap-secret-file "$OUT/nas-chap.txt" \
    > "$OUT/ram-target.log" 2>&1 &
  NAS_PID=$!
  local i=0
  while [ $i -lt 100 ]; do
    grep -q "serving a" "$OUT/ram-target.log" && return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}

# write_conf N: the configuration of variant N (-1: the base alone).
write_conf() {
  {
    cat "$BASE_CONF"
    [ "$1" -ge 0 ] && [ -n "${VCONFS[$1]}" ] && echo "${VCONFS[$1]}"
  } > "$CONF"
}

# serve_start: starts serve and waits until it serves /dev/diskN (in DEV).
serve_start() {
  SERVES=$((SERVES + 1))
  SERVE_LOG="$OUT/serve-$SERVES.log"
  "$BIN" serve -c "$CONF" > "$SERVE_LOG" 2>&1 &
  SERVE_PID=$!
  local i=0
  while [ $i -lt 1200 ]; do
    DEV=$(sed -n 's/.*serving the disk as \(\/dev\/disk[0-9]*\).*/\1/p' "$SERVE_LOG" | head -1)
    [ -n "$DEV" ] && return 0
    kill -0 "$SERVE_PID" 2> /dev/null || break
    sleep 0.1
    i=$((i + 1))
  done
  tail -n 20 "$SERVE_LOG" | tee -a "$LOG"
  return 1
}

# serve_stop: stops serve (the cache stays): the image is detached and the
# export unmounted.
serve_stop() {
  if [ -z "$SERVE_PID" ] || ! kill -0 "$SERVE_PID" 2> /dev/null; then return 0; fi
  if ! tmo 180 "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || ! wait_gone "$SERVE_PID" 30; then
    log "serve did not stop"
    return 1
  fi
  SERVE_PID=
}

status_value() { sed -n "s/^$1 *= *//p" "$STATUS" 2> /dev/null | head -1; }

# wait_log_empty SECONDS: until serve's write log holds nothing.
wait_log_empty() {
  local i=0
  sleep 2
  while [ $i -lt $(($1 * 2)) ]; do
    [ "$(status_value log_used_bytes)" = 0 ] && return 0
    sleep 0.5
    i=$((i + 1))
  done
  return 1
}

# fio needs System V shared memory for its jobs, 8 to a segment; macOS's
# default (4 MiB in all) holds about one segment. Raised while the test
# runs, put back at the end.
SHM_BEFORE=
raise_shm() {
  local max all
  max=$(sysctl -n kern.sysv.shmmax) all=$(sysctl -n kern.sysv.shmall)
  [ "$max" -ge 67108864 ] && [ "$all" -ge 65536 ] && return 0
  SHM_BEFORE="$max $all"
  if ! sysctl -w kern.sysv.shmall=65536 >> "$LOG" 2>&1 || ! sysctl -w kern.sysv.shmmax=67108864 >> "$LOG" 2>&1; then
    log "note: the shared memory limits could not be raised; fio may not start 32 threads"
  fi
}
restore_shm() {
  [ -n "$SHM_BEFORE" ] || return 0
  # shellcheck disable=SC2086
  set -- $SHM_BEFORE
  sysctl -w kern.sysv.shmmax="$1" > /dev/null 2>&1
  sysctl -w kern.sysv.shmall="$2" > /dev/null 2>&1
}

# The most requests serve had in flight in any second of its log.
most_in_flight() {
  grep -o 'target: [0-9]* commands, avg [0-9.]* ms ([0-9.]* ms waiting for a worker), [0-9.]* in flight' "$1" |
    awk '{ v = $(NF - 2); if (v > m) m = v } END { printf "%.1f\n", m + 0 }'
}

cleanup() {
  if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null; then
    tmo 120 "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"
    wait_gone "$SERVE_PID" 30
  fi
  if mount | grep -q " on $EXPORT_MNT ("; then
    [ -n "$DEV" ] && tmo 30 hdiutil detach -force "$DEV" >> "$LOG" 2>&1
    tmo 30 umount -f "$EXPORT_MNT" >> "$LOG" 2>&1
  fi
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  rm -f "$OUT/cache.bin"
  restore_shm
}
trap cleanup EXIT

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
FIO=${FIO:-$(command -v fio)}
if [ -z "$FIO" ] || ! command -v jq > /dev/null; then
  echo "needs fio and jq" >&2
  done_with 2
fi
SPAN_BYTES=$(bytes "$SPAN")
SPAN_MIB=$((SPAN_BYTES / 1048576))
NAS_SIZE=$((SPAN_MIB + 64))M
log "cachedisk read speed test on macOS $(sw_vers -productVersion), $(sysctl -n hw.model), $(sysctl -n hw.ncpu) CPUs:" \
  "$BIN, $SPAN, $ROUNDS rounds; variants: ${VNAMES[*]}"
raise_shm

# The NAS stand-in, the configuration, the cache and the volume.
nas_start || {
  log "ram-target did not start"
  done_with 1
}
cat > "$BASE_CONF" << EOF
nas_serial = $NAS_SERIAL
nas_target = $NAS_IQN
nas_portal = 127.0.0.1:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = $OUT/nas-chap.txt
nas_initiator_name = iqn.2026-12.local.cachedisk.client:speed
cache_path = $OUT/cache.bin
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
name = $NAME
frontend = nfs
status_path = $STATUS
stats_interval = 1
EOF
write_conf -1
rm -f "$OUT/cache.bin"
if ! "$BIN" cache-create -c "$CONF" >> "$LOG" 2>&1 ||
  ! "$BIN" image-format -c "$CONF" --yes-destroy-data --label "$LABEL" >> "$LOG" 2>&1; then
  log "making the cache or formatting the volume failed"
  done_with 1
fi

# The data, written through the drive and read once: all of it cached.
serve_start || {
  log "serve did not attach the disk"
  done_with 1
}
RDEV=/dev/r${DEV#/dev/}
log "writing $SPAN of random data to $RDEV"
if ! tmo 900 dd if=/dev/urandom of="$RDEV" bs=1m count="$SPAN_MIB" 2>> "$LOG"; then
  log "writing the data failed"
  done_with 1
fi
wait_log_empty 600 || log "note: the write log did not empty within 600 s"
log "reading it once, into the SSD cache"
tmo 900 dd if="$RDEV" of=/dev/null bs=1m count="$SPAN_MIB" 2>> "$LOG" || log "note: the first read failed"
serve_stop || done_with 1

{
  echo "# cachedisk read speed on macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion)), $(uname -m)"
  echo
  echo "$("$BIN" --version 2>&1); $(sysctl -n hw.model), $(sysctl -n hw.ncpu) CPUs. NAS: ram-target."
  echo "$SPAN of data, all in the SSD cache; $ROUNDS rounds; each test reads all of it once from the raw"
  echo "device after purge (fio, psync, F_NOCACHE, each thread its own part)."
  echo
  for i in "${!VNAMES[@]}"; do
    echo "- ${VNAMES[$i]}: $([ -n "${VCONFS[$i]}" ] && echo "${VCONFS[$i]}" | paste -sd';' - || echo "default settings")"
  done
} > "$SUMMARY"
echo "round,variant,test,iops,mib_s,p99_ms" > "$CSV"
: > "$OUT/inflight.txt"

failed=0
nv=${#VNAMES[@]}
for round in $(seq "$ROUNDS"); do
  for k in $(seq 0 $((nv - 1))); do
    v=$(((k + round - 1) % nv))
    write_conf "$v"
    if ! serve_start; then
      log "serve did not start for ${VNAMES[$v]}"
      failed=1
      continue
    fi
    grep -q "warm start" "$SERVE_LOG" || log "note: serve $SERVES did not report a warm start"
    RDEV=/dev/r${DEV#/dev/}
    for t in "${!TESTS[@]}"; do
      tname=${TESTS[$t]%%|*}
      rest=${TESTS[$t]#*|}
      jobs=${rest%%|*}
      topts=${rest#*|}
      part=$((SPAN_BYTES / jobs / 1048576 * 1048576))
      json="$OUT/fio/r$round-${VNAMES[$v]}-t$t.json"
      purge
      # shellcheck disable=SC2086
      if ! tmo 900 "$FIO" --name=t --filename="$RDEV" --ioengine=psync --direct=1 --thread --group_reporting \
        --numjobs="$jobs" --size="$part" --offset_increment="$part" --randrepeat=0 $topts \
        --output-format=json --output="$json" >> "$LOG" 2>&1; then
        log "fio failed: ${VNAMES[$v]}, $tname"
        failed=1
        continue
      fi
      line=$(jq -r '.jobs[0].read | [.iops, .bw_bytes / 1048576, (.clat_ns.percentile["99.000000"] // 0) / 1e6]
        | map(. * 1000 | round / 1000) | @csv' "$json")
      echo "$round,${VNAMES[$v]},$tname,$line" >> "$CSV"
      log "round $round, ${VNAMES[$v]}: $tname: $(echo "$line" | awk -F, '{ printf "%.0f MiB/s, p99 %.2f ms", $2, $3 }')"
    done
    serve_stop || failed=1
    echo "${VNAMES[$v]} $(most_in_flight "$SERVE_LOG")" >> "$OUT/inflight.txt"
  done
done

# The summary: averages over the rounds, each variant against the first.
{
  echo
  printf '| Test |'
  for n in "${VNAMES[@]}"; do printf ' %s |' "$n"; done
  echo
  printf '|---|'
  for _ in "${VNAMES[@]}"; do printf '%s' '---|'; done
  echo
  for t in "${!TESTS[@]}"; do
    tname=${TESTS[$t]%%|*}
    unit=MiB/s
    printf '| %s |' "$tname"
    first=
    for n in "${VNAMES[@]}"; do
      avg=$(awk -F, -v v="$n" -v t="$tname" -v u="$unit" '$2 == v && $3 == t { s += (u == "IOPS" ? $4 : $5); c++ }
        END { if (c) printf "%.0f", s / c }' "$CSV")
      if [ -z "$avg" ]; then printf ' - |'; continue; fi
      if [ -z "$first" ]; then
        first=$avg
        printf ' %s %s |' "$avg" "$unit"
      else
        printf ' %s %s (%sx) |' "$avg" "$unit" "$(awk -v a="$avg" -v b="$first" 'BEGIN { printf "%.2f", (b > 0 ? a / b : 0) }')"
      fi
    done
    echo
  done
  printf '| Most requests in flight in a second |'
  for n in "${VNAMES[@]}"; do
    printf ' %s |' "$(awk -v v="$n" '$1 == v && $2 > m { m = $2 } END { printf "%.1f", m + 0 }' "$OUT/inflight.txt")"
  done
  echo
} >> "$SUMMARY"
cat "$SUMMARY"
done_with "$failed"
