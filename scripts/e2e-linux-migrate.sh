#!/usr/bin/env bash
# End-to-end test of `cachedisk migrate` on Linux: a drive that nasdisk
# 0.2 set up (its systemd unit, mount unit, udev rule and device drop-in,
# /etc/nasdisk, /var/lib/nasdisk and /usr/local/bin/nasdisk) moves to
# cachedisk with everything it holds, and stays as it was when a step
# fails.
#
#   sudo scripts/e2e-linux-migrate.sh OLD_NASDISK CACHEDISK [results dir]
#
# OLD_NASDISK is nasdisk as 0.2 built it; `cachedisk ram-target` stands in
# for the NAS. It checks:
#
#   plan      migrate without --yes says what it would do, changes nothing
#   busy      with a file open on the drive, migrate --yes is refused and
#             nothing changes
#   undo      a step that fails (CACHEDISK_MIGRATE_FAIL=start, after the new
#             unit is installed) puts everything back: the old units serve
#             and mount the drive again, with every file
#   migrate   the drive runs as cachedisk-NAME.service and is mounted where
#             it was, starting at boot as before; its folders and settings
#             are renamed, with names = nasdisk, so its NBD backend name and
#             /dev/nasdisk/NAME stay (and /dev/cachedisk/NAME is added);
#             every file verifies; nothing of nasdisk's is left
#   again     a second migrate finds nothing to do
#
# Needs root, the nbd module and e2fsprogs. It refuses to run where nasdisk
# or cachedisk is set up already, and removes what it made at the end.
# Results land in summary.md; OWNER=uid:gid hands them to that user.
set -uo pipefail

OLD=$(readlink -f "${1:?usage: $0 OLD_NASDISK CACHEDISK [results dir]}")
BIN=$(readlink -f "${2:?usage: $0 OLD_NASDISK CACHEDISK [results dir]}")
OUT=$(mkdir -p "${3:-migrate-e2e-results}" && readlink -f "${3:-migrate-e2e-results}")
OWNER=${OWNER:-}
NAME=e2emig
OLD_CONF=/etc/nasdisk/$NAME.conf
NEW_CONF=/etc/cachedisk/$NAME.conf
MNT=/srv/cachedisk-e2e-migrate
OLD_UNIT=nasdisk-$NAME.service
NEW_UNIT=cachedisk-$NAME.service
MOUNT_UNIT=$(systemd-escape --path --suffix=mount "$MNT")
OLD_RULE=/etc/udev/rules.d/61-nasdisk-$NAME.rules
OLD_DROPIN_DIR=/etc/systemd/system/$(systemd-escape --path --suffix=device "/dev/nasdisk/$NAME").d
NAS_PORT=3273
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
NAS_PID=
HOLDER=
NBD_LOADED=
PASSED=0
FAILED=0
T0=$(date '+%Y-%m-%d %H:%M:%S')

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
for p in /etc/nasdisk /var/lib/nasdisk /etc/cachedisk /var/lib/cachedisk /usr/local/bin/nasdisk /usr/local/bin/cachedisk; do
  if [ -e "$p" ]; then
    echo "$p exists: nasdisk or cachedisk is set up on this machine, and this test would change it" >&2
    exit 2
  fi
done

: > "$LOG"
{
  echo "# cachedisk migrate end to end on $(uname -m), kernel $(uname -r), $(systemctl --version | head -1)"
  echo
  echo "From $("$OLD" --version 2>&1) to $("$BIN" --version 2>&1)"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    systemctl status "$OLD_UNIT" "$NEW_UNIT" "$MOUNT_UNIT" --no-pager -l -n 10 >> "$LOG" 2>&1
  fi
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
active() { [ "$(systemctl is-active "$1")" = active ]; }
make_data() {
  rm -rf "$OUT/src"
  mkdir -p "$OUT/src/small"
  for i in $(seq 4); do head -c $((16 << 20)) /dev/urandom > "$OUT/src/big-$i.bin"; done
  for i in $(seq 100); do head -c $((RANDOM * 3 + 1)) /dev/urandom > "$OUT/src/small/f-$i.bin"; done
  (cd "$OUT/src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/manifest.txt"
}
verify() { (cd "$MNT/data" && timeout -k 5 300 sha256sum --quiet -c "$OUT/manifest.txt"); }
# The old units serve and mount the drive, with every file, and nothing of
# cachedisk's is there.
as_before() {
  wait_for 60 active "$OLD_UNIT" && wait_for 60 mountpoint -q "$MNT" && wait_for 30 verify &&
    [ -f "$OLD_CONF" ] && [ -f "/var/lib/nasdisk/$NAME-cache.bin" ] && [ ! -e /etc/cachedisk ] &&
    [ ! -e /var/lib/cachedisk ] && [ ! -e "/etc/systemd/system/$NEW_UNIT" ] &&
    grep -q "^Wants=$OLD_UNIT\$" "/etc/systemd/system/$MOUNT_UNIT" && cmp -s "$OLD_CONF" "$OUT/old.conf"
}

cleanup() {
  [ -n "$HOLDER" ] && kill "$HOLDER" 2> /dev/null
  systemctl stop "$MOUNT_UNIT" 2> /dev/null || umount -l "$MNT" 2> /dev/null
  for c in "$NEW_CONF" "$OLD_CONF"; do
    [ -f "$c" ] && "$BIN" stop -c "$c" >> "$LOG" 2>&1
  done
  [ -f "/etc/systemd/system/$NEW_UNIT" ] && "$BIN" service uninstall -c "$NEW_CONF" >> "$LOG" 2>&1
  if [ -f "/etc/systemd/system/$OLD_UNIT" ]; then
    systemctl kill -s KILL "$OLD_UNIT" 2> /dev/null
    systemctl disable --quiet "$OLD_UNIT" "$MOUNT_UNIT" 2> /dev/null
  fi
  rm -rf "/etc/systemd/system/$OLD_UNIT" "/etc/systemd/system/$MOUNT_UNIT" "$OLD_RULE" "$OLD_DROPIN_DIR" \
    /etc/nasdisk /var/lib/nasdisk /etc/cachedisk /var/lib/cachedisk /usr/local/bin/nasdisk /usr/local/bin/cachedisk \
    "$OUT/src"
  systemctl daemon-reload
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  rmdir "$MNT" 2> /dev/null
  if [ -n "$NBD_LOADED" ]; then sleep 1 && rmmod nbd 2> /dev/null && log "unloaded the nbd module"; fi
  journalctl -u "$OLD_UNIT" -u "$NEW_UNIT" -u "$MOUNT_UNIT" --since "$T0" --no-pager > "$OUT/journal.txt" 2>&1
  echo >> "$SUMMARY"
  echo "$PASSED passed, $FAILED failed." >> "$SUMMARY"
  [ -n "$OWNER" ] && chown -R "$OWNER" "$OUT"
}
trap cleanup EXIT

if [ ! -d /sys/module/nbd ]; then modprobe nbd 2> /dev/null && NBD_LOADED=yes; fi

# The NAS.
(umask 077 && printf 'e2e-nas-secret03\n' > "$OUT/nas-chap.txt")
"$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size 1G --block-size 4096 --serial MIGNAS0001 \
  --iqn iqn.2026-12.test.e2e:migrate-nas --chap-user nas --chap-secret-file "$OUT/nas-chap.txt" \
  > "$OUT/ram-target.log" 2>&1 &
NAS_PID=$!
wait_for 10 grep -q "serving a" "$OUT/ram-target.log" || { result FAIL setup "ram-target did not start"; exit 1; }

# The drive, as nasdisk 0.2 and its guide set it up.
mkdir -p /etc/nasdisk /var/lib/nasdisk
chmod 755 /etc/nasdisk
chmod 700 /var/lib/nasdisk
install -m 600 "$OUT/nas-chap.txt" "/etc/nasdisk/$NAME-nas-chap.txt"
cat > "$OLD_CONF" << EOF
# A drive set up by nasdisk 0.2.
nas_serial = MIGNAS0001
nas_target = iqn.2026-12.test.e2e:migrate-nas
nas_portal = 127.0.0.1:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = /etc/nasdisk/$NAME-nas-chap.txt   # the NAS's CHAP secret
cache_path = /var/lib/nasdisk/$NAME-cache.bin
cache_size = 512M
log_size = 128M
name = $NAME
EOF
chmod 600 "$OLD_CONF"
cp "$OLD_CONF" "$OUT/old.conf"
if { "$OLD" cache-create -c "$OLD_CONF" && "$OLD" image-format -c "$OLD_CONF" --yes-destroy-data --label e2e-migrate &&
  "$OLD" service install -c "$OLD_CONF" --start && wait_for 10 test -b "/dev/nasdisk/$NAME" &&
  timeout -k 5 300 mkfs.ext4 -q -F "/dev/nasdisk/$NAME" && "$OLD" service install -c "$OLD_CONF" --mount "$MNT" &&
  mountpoint -q "$MNT"; } >> "$LOG" 2>&1; then
  result PASS "nasdisk 0.2 sets the drive up" "$OLD_UNIT serves /dev/nasdisk/$NAME, $MOUNT_UNIT mounts it at $MNT"
else
  result FAIL "nasdisk 0.2 sets the drive up" "see log.txt"
  exit 1
fi
make_data
cp -r "$OUT/src" "$MNT/data" && sync -f "$MNT/data"
nbd=$(basename "$(readlink -f "/dev/nasdisk/$NAME")")
backend=$(cat "/sys/block/$nbd/backend" 2> /dev/null)
log "the drive is $nbd, backend $backend"

# plan: says what it would do; nothing changes.
out=$("$BIN" migrate 2>&1)
rc=$?
echo "$out" >> "$LOG"
if [ $rc = 0 ] && echo "$out" | grep -q "moves /etc/nasdisk to /etc/cachedisk" &&
  echo "$out" | grep -q "moves /var/lib/nasdisk to /var/lib/cachedisk" && echo "$out" | grep -q "installs $NEW_UNIT" &&
  as_before; then
  result PASS "plan" "$(echo "$out" | tail -n 1)"
else
  result FAIL "plan" "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
fi

# busy: a file open on the drive; refused, nothing changes.
sleep 600 < "$MNT/data/big-1.bin" &
HOLDER=$!
sleep 1
out=$("$BIN" migrate --yes 2>&1)
rc=$?
echo "$out" >> "$LOG"
kill "$HOLDER" 2> /dev/null
wait "$HOLDER" 2> /dev/null
HOLDER=
if [ $rc != 0 ] && echo "$out" | grep -q "cannot unmount" && as_before; then
  result PASS "busy" "refused: $(echo "$out" | grep '^error:' | head -n 1)"
else
  result FAIL "busy" "exit $rc: $(echo "$out" | tail -n 3 | tr '\n' ' ')"
fi

# undo: a step fails once the new unit is installed; everything goes back.
out=$(CACHEDISK_MIGRATE_FAIL=start "$BIN" migrate --yes 2>&1)
rc=$?
echo "$out" >> "$LOG"
if [ $rc != 0 ] && echo "$out" | grep -q "^error: .*(everything is as it was before)" &&
  ! echo "$out" | grep -q "Could not undo" && as_before; then
  result PASS "undo" "the old units serve and mount the drive again, with every file"
else
  result FAIL "undo" "exit $rc: $(echo "$out" | tail -n 4 | tr '\n' ' ')"
fi

# migrate.
out=$("$BIN" migrate --yes 2>&1)
rc=$?
echo "$out" >> "$LOG"
nbd=$(basename "$(readlink -f "/dev/cachedisk/$NAME")")
if [ $rc = 0 ] && wait_for 30 active "$NEW_UNIT" && wait_for 60 mountpoint -q "$MNT" &&
  grep -q "^Wants=$NEW_UNIT\$" "/etc/systemd/system/$MOUNT_UNIT" && [ "$(systemctl is-enabled "$NEW_UNIT")" = enabled ] &&
  [ "$(systemctl is-enabled "$MOUNT_UNIT")" = enabled ]; then
  result PASS "migrate" "$(echo "$out" | tail -n 1)"
else
  result FAIL "migrate" "exit $rc: $(echo "$out" | tail -n 4 | tr '\n' ' ')"
fi
if wait_for 30 verify; then result PASS "files" "every file reads back intact"; else
  result FAIL "files" "a file differs or is missing"
fi
if [ -f "$NEW_CONF" ] && [ -f "/var/lib/cachedisk/$NAME-cache.bin" ] && grep -q '^names = nasdisk' "$NEW_CONF" &&
  grep -q "^cache_path = /var/lib/cachedisk/$NAME-cache.bin\$" "$NEW_CONF" &&
  grep -q "^nas_chap_secret_file = /etc/cachedisk/$NAME-nas-chap.txt   # the NAS's CHAP secret\$" "$NEW_CONF" &&
  [ "$(stat -c %a "$NEW_CONF")" = 600 ]; then
  result PASS "settings" "in $NEW_CONF, with names = nasdisk and the new paths, comments and mode kept"
else
  result FAIL "settings" "$(tr '\n' ' ' < "$NEW_CONF" 2> /dev/null)"
fi
now=$(cat "/sys/block/$nbd/backend" 2> /dev/null)
if [ -n "$backend" ] && [ "$now" = "$backend" ] && [ -b "/dev/nasdisk/$NAME" ] &&
  [ "$(readlink -f "/dev/nasdisk/$NAME")" = "/dev/$nbd" ]; then
  result PASS "identity" "backend $now kept; /dev/cachedisk/$NAME and /dev/nasdisk/$NAME are /dev/$nbd"
else
  result FAIL "identity" "backend $backend -> $now; /dev/nasdisk/$NAME -> $(readlink -f "/dev/nasdisk/$NAME")"
fi
left=$(for p in /etc/nasdisk /var/lib/nasdisk "/etc/systemd/system/$OLD_UNIT" "$OLD_RULE" "$OLD_DROPIN_DIR" \
  /usr/local/bin/nasdisk; do [ -e "$p" ] && echo "$p"; done)
if [ -z "$left" ] && [ "$(systemctl is-enabled "$OLD_UNIT" 2>&1)" != enabled ]; then
  result PASS "nasdisk's files" "its unit, rule, drop-in, folders and program are gone"
else
  result FAIL "nasdisk's files" "left: $(echo "$left" | tr '\n' ' ')"
fi
json=$("$BIN" drives --json 2>&1)
if echo "$json" | grep -q "\"service\": \"$NEW_UNIT\"" && echo "$json" | grep -q '"nasdisk_drives": \[\]'; then
  result PASS "drives" "lists $NEW_UNIT, and no drive of nasdisk's"
else
  result FAIL "drives" "$(echo "$json" | tr '\n' ' ' | head -c 300)"
fi

# again: nothing to do.
out=$("$BIN" migrate --yes 2>&1)
rc=$?
echo "$out" >> "$LOG"
if [ $rc = 0 ] && echo "$out" | grep -q "nothing that nasdisk set up is left"; then
  result PASS "again" "$(echo "$out" | tail -n 1)"
else
  result FAIL "again" "exit $rc: $(echo "$out" | tail -n 2 | tr '\n' ' ')"
fi

[ "$FAILED" = 0 ]
