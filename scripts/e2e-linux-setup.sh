#!/usr/bin/env bash
# End-to-end test of the Linux commands the app runs, on a real systemd and
# polkit:
#
#   sudo scripts/e2e-linux-setup.sh [path/to/cachedisk] [results dir]
#
# `cachedisk ram-target` stands in for the NAS. The test installs the
# program as /usr/bin/cachedisk with its polkit policy, adds two accounts
# (e2euser and e2euser2) and a polkit rule that stands in for the password
# prompts (e2euser may run cachedisk's commands through pkexec, e2euser2
# only allow-mount), and removes them all at the end; it refuses to run on
# a machine where cachedisk is installed, or where those accounts exist.
# Each command runs as the app runs it: through pkexec, started by a
# program of the account's, with the request on standard input. It checks:
#
#   policy      polkit knows the ten actions; a command outside them needs
#               a password; a request for another drive than the command
#               line names is refused
#   setup       a blank volume becomes a drive: settings, cache, service,
#               an ext4 file system that e2euser owns, mounted with nosuid
#               and nodev, and the rule that lets e2euser mount it
#   mount       e2euser unmounts and mounts the drive without a password;
#               e2euser2 is refused; a busy drive stays mounted, and the
#               program that holds it is named
#   prefetch    e2euser may use the drive's control channel; e2euser2 not
#   allow-mount e2euser2 is let in, then unmounts and mounts the drive
#   grow        the volume grows on the NAS; the drive and its file system
#               follow
#   resize      a new cache of another size; the drive is mounted again
#   remove      everything is written back; nothing is left behind
#   keep        setup on the volume again keeps what it holds
#   unread      a remove whose output nobody reads past its first line (as
#               when the app's window closes mid-way) finishes all the same
#   undo        a setup whose service cannot start (another program holds
#               the volume's lock) undoes everything it did
#   erase       plain setup refuses to erase the volume (only setup-erase
#               may), and so does setup-erase from a copy of cachedisk that
#               is not /usr/bin/cachedisk (polkit's generic prompt, as for
#               the release archive); each leaves nothing behind;
#               setup-erase makes a new drive, with XFS, that mounts when
#               asked, not at startup
#
# The cache goes on the root file system; if its disk says it is a hard
# disk (as a cloud machine's virtual disk can), which setup refuses for a
# cache, the test calls it an SSD while it runs.
#
# Needs root, systemd, the nbd module, polkit (polkitd and pkexec),
# e2fsprogs and xfsprogs. Results land in summary.md; OWNER=uid:gid hands
# the results dir to that user at the end. The files it removes are named
# in full.
set -uo pipefail

BIN=$(readlink -f "${1:-target/release/cachedisk}")
OUT=$(mkdir -p "${2:-setup-e2e-results}" && readlink -f "${2:-setup-e2e-results}")
POLICY_SRC=$(readlink -f "$(dirname "$0")/../crates/cachedisk/linux/io.github.zaidqureshi.cachedisk.policy")
OWNER=${OWNER:-}
NAME=e2esetup
U1=e2euser
U2=e2euser2
EXE=/usr/bin/cachedisk
# A copy elsewhere, as the release archive runs: polkit's generic prompt.
COPY=/usr/local/sbin/cachedisk-e2e-copy
POLICY=/usr/share/polkit-1/actions/io.github.zaidqureshi.cachedisk.policy
TEST_RULE=/etc/polkit-1/rules.d/10-cachedisk-e2e.rules
NAS_SECRET=/run/cachedisk-setup-e2e-chap.txt
CONF=/etc/cachedisk/$NAME.conf
SECRET=/etc/cachedisk/$NAME-nas-chap.txt
CTL=/etc/cachedisk/$NAME.control
CACHE=/var/lib/cachedisk/$NAME-cache.bin
# Not under /mnt: GitHub's runners list a disk for /mnt in fstab that
# some of them lack, and a mount below it needs that mount.
MNT=/srv/cachedisk-setup-e2e
UNIT=cachedisk-$NAME.service
STOP_UNIT=cachedisk-$NAME.stop.service
MOUNT_UNIT=$(systemd-escape --path --suffix=mount "$MNT")
RULE=/etc/polkit-1/rules.d/49-cachedisk-$NAME.rules
NAS_PORT=3273
TARGET=iqn.2026-12.local.cachedisk:setup-nas
SERIAL=CACHEDISKSETUP01
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
NAS_PID=
NBD_LOADED=
USERS_ADDED=
INSTALLED=
HAD_VAR_DIR=
HAD_SRV=
ROT=
ROT_WAS=
HOLDER=
PASSED=0
FAILED=0
T0=$(date '+%Y-%m-%d %H:%M:%S')

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
for t in pkexec pkaction pkcheck runuser setpriv flock mkfs.ext4 mkfs.xfs python3; do
  if ! PATH="$PATH:/usr/sbin:/sbin" command -v "$t" > /dev/null; then
    echo "$t is not installed (polkitd, pkexec, util-linux, e2fsprogs, xfsprogs and python3 have what this test needs)" >&2
    exit 2
  fi
done
# The test installs cachedisk and removes it at the end: not where it is
# installed for real.
if [ -e "$EXE" ] || [ -e /usr/local/bin/cachedisk ] || [ -e "$POLICY" ] || [ -e "$TEST_RULE" ] ||
  compgen -G "/etc/systemd/system/cachedisk-*.service" > /dev/null || compgen -G "/etc/cachedisk/*.conf" > /dev/null; then
  echo "cachedisk is installed on this machine already ($EXE, its polkit policy, a drive's settings or a" \
    "cachedisk-*.service); this test would replace it" >&2
  exit 2
fi
if id "$U1" > /dev/null 2>&1 || id "$U2" > /dev/null 2>&1; then
  echo "the accounts $U1 and $U2 are this test's own, and it deletes them at the end: one exists already" >&2
  exit 2
fi
if [ -e /var/lib/cachedisk ]; then HAD_VAR_DIR=yes; fi
if [ -e /srv ]; then HAD_SRV=yes; fi

: > "$LOG"
{
  echo "# cachedisk setup and the commands the app runs, on $(uname -m), kernel $(uname -r)," \
    "$(systemctl --version | head -1), polkit $(pkaction --version | awk '{ print $NF }')"
  echo
  echo "$("$BIN" --version 2>&1); NAS: ram-target"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
# What systemd and polkit make of the drive, after a failure.
diagnose() {
  echo "== systemd"
  systemctl status "$UNIT" "$MOUNT_UNIT" "$STOP_UNIT" --no-pager -l -n 0
  systemctl list-jobs --no-pager
  echo "== settings"
  cat "$CONF"
  echo "== permission rule"
  cat "$RULE"
  echo "== journal"
  journalctl --since "$T0" --no-pager -o short-precise -u polkit -u "$UNIT" -u "$MOUNT_UNIT" -u "$STOP_UNIT" | tail -n 40
}
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $(echo "$3" | tr '|' '/') |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    diagnose 2>&1 | tee -a "$LOG"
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
# run_as USER COMMAND...: a program of USER's.
run_as() {
  local u=$1
  shift
  runuser -u "$u" -- "$@"
}
# elevated USER COMMAND ARGS...: cachedisk COMMAND as root through pkexec,
# started by a program of USER's as the app starts it (pkexec's caller is
# that program); the request comes on standard input.
elevated() {
  local u=$1
  shift
  runuser -u "$u" -- sh -c 'pkexec --disable-internal-agent "$@"; exit $?' sh "$EXE" "$@"
}
# The setup request, with the lines given.
request() {
  cat << EOF
name = $NAME
nas_portal = 127.0.0.1:$NAS_PORT
nas_target = $TARGET
nas_serial = $SERIAL
nas_chap_user = nas
nas_chap_secret = e2e-nas-secret03
cache_dir = /
cache_size = 1G
log_size = 256M
mount_at = $MNT
EOF
  printf '%s\n' "$@"
}
data_intact() { [ "$(sha256sum < "$MNT/data.bin")" = "$(cat "$OUT/data.sha")" ]; }
fs_type() { findmnt -no FSTYPE "$MNT"; }
# The drive's files that are still there (and the cache folder, if setup
# made it).
leftovers() {
  local f
  for f in "$CONF" "$SECRET" "/etc/cachedisk/$NAME.status" "/etc/cachedisk/$NAME.log" "$CTL" "$CACHE" \
    "/etc/systemd/system/$UNIT" "/etc/systemd/system/$STOP_UNIT" "/etc/systemd/system/$MOUNT_UNIT" "$RULE" \
    "/etc/udev/rules.d/61-cachedisk-$NAME.rules" "$MNT"; do
    if [ -e "$f" ]; then echo "$f"; fi
  done
  if [ -z "$HAD_VAR_DIR" ] && [ -e /var/lib/cachedisk ]; then echo /var/lib/cachedisk; fi
  if mountpoint -q "$MNT" 2> /dev/null; then echo "a mount at $MNT"; fi
  if [ "$(systemctl is-failed "$UNIT")" = failed ]; then echo "$UNIT, failed"; fi
}
# What drives --json says, run as USER, of whether USER mounts the drive
# without a password.
mounts_freely() {
  run_as "$1" "$EXE" drives --json < /dev/null 2>> "$LOG" | python3 -c "
import json, sys
d = [x for x in json.load(sys.stdin)['drives'] if x['name'] == '$NAME']
print(d[0]['mount_without_admin'] if d else 'no drive $NAME')" 2>> "$LOG"
}

cleanup() {
  if [ -n "$HOLDER" ]; then kill "$HOLDER" 2> /dev/null; fi
  if [ -f "/etc/systemd/system/$UNIT" ]; then
    systemctl stop "$MOUNT_UNIT" 2> /dev/null || umount -l "$MNT" 2> /dev/null
    "$EXE" service uninstall -c "$CONF" >> "$LOG" 2>&1 || {
      systemctl kill -s KILL "$UNIT" 2> /dev/null
      rm -f /etc/systemd/system/cachedisk-e2esetup.service /etc/systemd/system/cachedisk-e2esetup.stop.service \
        '/etc/systemd/system/srv-cachedisk\x2dsetup\x2de2e.mount' /etc/udev/rules.d/61-cachedisk-e2esetup.rules \
        /etc/polkit-1/rules.d/49-cachedisk-e2esetup.rules
      systemctl daemon-reload
    }
  fi
  if [ -n "$NAS_PID" ]; then kill "$NAS_PID" 2> /dev/null; fi
  rm -f /run/cachedisk-setup-e2e-chap.txt /etc/cachedisk/e2esetup.conf /etc/cachedisk/e2esetup-nas-chap.txt \
    /etc/cachedisk/e2esetup.status /etc/cachedisk/e2esetup.log /etc/cachedisk/e2esetup.control \
    /var/lib/cachedisk/e2esetup-cache.bin
  rmdir /srv/cachedisk-setup-e2e 2> /dev/null
  if [ -z "$HAD_SRV" ]; then rmdir /srv 2> /dev/null; fi
  if [ -z "$HAD_VAR_DIR" ]; then rmdir /var/lib/cachedisk 2> /dev/null; fi
  rmdir /etc/cachedisk 2> /dev/null
  if [ -n "$INSTALLED" ]; then
    rm -f /usr/bin/cachedisk /usr/share/polkit-1/actions/io.github.zaidqureshi.cachedisk.policy \
      /etc/polkit-1/rules.d/10-cachedisk-e2e.rules /usr/local/sbin/cachedisk-e2e-copy
    systemctl try-restart polkit 2> /dev/null
  fi
  if [ -n "$USERS_ADDED" ]; then
    userdel -r "$U1" 2>> "$LOG"
    userdel -r "$U2" 2>> "$LOG"
  fi
  if [ -n "$ROT_WAS" ]; then echo "$ROT_WAS" > "$ROT" && log "$ROT is $ROT_WAS again"; fi
  if [ -n "$NBD_LOADED" ]; then sleep 1 && rmmod nbd 2> /dev/null && log "unloaded the nbd module"; fi
  journalctl --since "$T0" --no-pager -o short-precise -u polkit -u "$UNIT" -u "$MOUNT_UNIT" -u "$STOP_UNIT" \
    > "$OUT/journal.txt" 2>&1
  if [ -n "$OWNER" ]; then chown -R "$OWNER" "$OUT"; fi
}
trap cleanup EXIT

if [ ! -d /sys/module/nbd ]; then modprobe nbd 2> /dev/null && NBD_LOADED=yes; fi

# The program, its policy, the accounts and the rule that stands in for
# the password prompts.
INSTALLED=yes
install -m 0755 "$BIN" "$EXE"
install -m 0644 "$POLICY_SRC" "$POLICY"
install -D -m 0755 "$BIN" "$COPY"
cat > "$TEST_RULE" << EOF
// cachedisk's setup test (scripts/e2e-linux-setup.sh) stands in for the
// password prompts. It removes this file at the end.
polkit.addRule(function (action, subject) {
  if (action.id == "org.freedesktop.policykit.exec" && action.lookup("program") == "$COPY" &&
      subject.user == "$U1") return polkit.Result.YES;
  if (action.id.indexOf("io.github.zaidqureshi.cachedisk.") != 0) return polkit.Result.NOT_HANDLED;
  if (subject.user == "$U1") return polkit.Result.YES;
  if (subject.user == "$U2" && action.id == "io.github.zaidqureshi.cachedisk.allow-mount") return polkit.Result.YES;
  return polkit.Result.NOT_HANDLED;
});
EOF
USERS_ADDED=yes
if ! useradd -m -s /bin/bash "$U1" || ! useradd -m -s /bin/bash "$U2"; then
  result FAIL setup "cannot add the accounts $U1 and $U2"
  exit 1
fi
UID1=$(id -u "$U1")
GID1=$(id -g "$U1")
systemctl restart polkit
wait_for 20 pkaction --action-id io.github.zaidqureshi.cachedisk.setup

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

# The NAS: a 2 GiB RAM disk that grows to 3 GiB when the test writes 3G
# to nas-size.txt, as a volume made bigger on the NAS does.
(umask 077 && printf 'e2e-nas-secret03\n' > "$NAS_SECRET")
"$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size 2G --max-size 3G --resize-file "$OUT/nas-size.txt" \
  --block-size 4096 --serial "$SERIAL" --iqn "$TARGET" --chap-user nas --chap-secret-file "$NAS_SECRET" \
  > "$OUT/ram-target.log" 2>&1 &
NAS_PID=$!
wait_for 10 grep -q "serving a" "$OUT/ram-target.log" || {
  result FAIL setup "ram-target did not start"
  exit 1
}

# The policy.
n=$(pkaction | grep -c '^io\.github\.zaidqureshi\.cachedisk\.')
if [ "$n" = 10 ]; then
  result PASS policy "polkit knows cachedisk's ten actions"
else
  result FAIL policy "polkit knows $n of cachedisk's ten actions"
fi
if elevated "$U1" --version < /dev/null > "$OUT/generic.txt" 2>&1; then
  result FAIL "policy refusal" "pkexec ran cachedisk --version without a password: the policy maps it to one of its actions"
else
  result PASS "policy refusal" "a command outside the ten actions needs a password: $(said generic 1)"
fi
request "format = yes" | elevated "$U1" setup other-drive "$TARGET" > "$OUT/setup-other.txt" 2>&1
rc=$?
if [ $rc != 0 ] && grep -q 'the command line names the drive "other-drive", but the request "e2esetup"' "$OUT/setup-other.txt" &&
  [ -z "$(leftovers)" ]; then
  result PASS "policy names" "a request for another drive than the command line (and so the password prompt) names is refused"
else
  result FAIL "policy names" "exit $rc: $(said setup-other 2)"
fi

# Setup on the blank volume.
request "format = yes" | elevated "$U1" setup "$NAME" "$TARGET" > "$OUT/setup.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -qx "done: the drive $NAME is set up and mounted at $MNT" "$OUT/setup.txt"; then
  result PASS setup "$(grep -c '^step:' "$OUT/setup.txt") steps through pkexec as $U1; the drive is set up and mounted"
else
  result FAIL setup "exit $rc: $(said setup 4)"
  exit 1
fi
check "setup file system" "ext4, its top folder $U1's" \
  sh -c "[ \"\$(findmnt -no FSTYPE '$MNT')\" = ext4 ] && [ \"\$(stat -c %U '$MNT')\" = '$U1' ]"
check "setup options" "mounted with nosuid and nodev" sh -c "findmnt -no OPTIONS '$MNT' | tr , '\n' | grep -qx nosuid &&
  findmnt -no OPTIONS '$MNT' | tr , '\n' | grep -qx nodev"
check "setup files" "settings readable by all (0644), naming $U1 in mount_users; the NAS secret root's alone (0600); the cache" \
  sh -c "[ \"\$(stat -c %a '$CONF')\" = 644 ] && grep -qx 'mount_users = $U1' '$CONF' &&
  [ \"\$(stat -c %a:%U '$SECRET')\" = 600:root ] && [ -f '$CACHE' ]"
check "setup permissions" "the permission rule and the stop request; polkit says yes for $U1" \
  sh -c "[ -f '$RULE' ] && [ -f '/etc/systemd/system/$STOP_UNIT' ] &&
  grep -q '^$U1 may mount and unmount the drive without a password' '$OUT/setup.txt'"
check "setup startup" "the service and its mount start at startup" \
  sh -c "[ \"\$(systemctl is-enabled '$UNIT')\" = enabled ] && [ \"\$(systemctl is-enabled '$MOUNT_UNIT')\" = enabled ]"
if run_as "$U1" sh -c "head -c $((64 << 20)) /dev/urandom > '$MNT/data.bin' && sync -f '$MNT/data.bin'" >> "$LOG" 2>&1; then
  sha256sum < "$MNT/data.bin" > "$OUT/data.sha"
  result PASS "setup write" "$U1 wrote 64 MiB to the drive"
else
  result FAIL "setup write" "$U1 could not write to the drive"
fi
a1=$(mounts_freely "$U1")
a2=$(mounts_freely "$U2")
if [ "$a1" = True ] && [ "$a2" = False ]; then
  result PASS drives "drives --json: $U1 mounts the drive without a password, $U2 not"
else
  result FAIL drives "drives --json: mount_without_admin for $U1: $a1, for $U2: $a2"
fi

# Unmount and mount without a password.
run_as "$U1" "$EXE" unmount "$NAME" < /dev/null > "$OUT/unmount.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -qx "done: the drive $NAME is unmounted" "$OUT/unmount.txt" && ! mountpoint -q "$MNT" &&
  [ "$(systemctl is-active "$UNIT")" = inactive ]; then
  result PASS unmount "$U1 unmounted and stopped the drive without a password"
else
  result FAIL unmount "exit $rc, service $(systemctl is-active "$UNIT"): $(said unmount 3)"
fi
run_as "$U1" "$EXE" mount "$NAME" < /dev/null > "$OUT/mount.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -qx "done: the drive $NAME is mounted at $MNT" "$OUT/mount.txt" && mountpoint -q "$MNT" && data_intact; then
  result PASS mount "$U1 started and mounted the drive without a password; the 64 MiB read back intact"
else
  result FAIL mount "exit $rc: $(said mount 3)"
fi
run_as "$U2" "$EXE" unmount "$NAME" < /dev/null > "$OUT/unmount-other.txt" 2>&1
rc=$?
if [ $rc != 0 ] && grep -q "may not mount and unmount the drive $NAME without a password" "$OUT/unmount-other.txt" &&
  mountpoint -q "$MNT"; then
  result PASS "unmount refused" "$U2 is refused, and told how to be let in; the drive stays mounted"
else
  result FAIL "unmount refused" "exit $rc: $(said unmount-other 2)"
fi
(cd "$MNT" && exec setpriv --reuid="$UID1" --regid="$GID1" --init-groups sleep 300) &
HOLDER=$!
# Ready once the process is sleep, run by $U1. Its folder is on the drive as
# soon as the subshell has changed to it, but until setpriv has run sleep,
# $U1 cannot read which folder the process is in (it is root's, then not
# readable while its account changes), so $U1's unmount said "by a program
# of another account?" instead of naming sleep.
wait_for 5 sh -c "[ \"\$(readlink /proc/$HOLDER/cwd)\" = '$MNT' ] && [ \"\$(cat /proc/$HOLDER/comm)\" = sleep ] &&
  [ \"\$(stat -c %u /proc/$HOLDER)\" = '$UID1' ]"
run_as "$U1" "$EXE" unmount "$NAME" < /dev/null > "$OUT/unmount-busy.txt" 2>&1
rc=$?
if [ $rc != 0 ] && grep -q "in use at $MNT by sleep (process $HOLDER)" "$OUT/unmount-busy.txt" && mountpoint -q "$MNT" &&
  [ "$(systemctl is-active "$MOUNT_UNIT")" = active ] && [ "$(systemctl is-active "$UNIT")" = active ]; then
  result PASS "unmount busy" "refused while sleep (process $HOLDER) has its folder on the drive, and said so; still mounted"
else
  result FAIL "unmount busy" "exit $rc, mount $(systemctl is-active "$MOUNT_UNIT"): $(said unmount-busy 2)"
fi
kill "$HOLDER"
wait "$HOLDER" 2> /dev/null
HOLDER=

# The control channel.
run_as "$U1" "$EXE" prefetch "$MNT/data.bin" < /dev/null > "$OUT/prefetch.txt" 2>&1
rc=$?
run_as "$U2" "$EXE" prefetch "$MNT/data.bin" < /dev/null > "$OUT/prefetch-other.txt" 2>&1
rc2=$?
if [ $rc = 0 ] && [ $rc2 != 0 ] && grep -q mount_users "$OUT/prefetch-other.txt"; then
  result PASS prefetch "$U1 prefetched through the control channel ($(stat -c %a "$CTL")); $U2 is refused: $(said prefetch-other 1)"
else
  result FAIL prefetch "$U1: exit $rc: $(said prefetch 2); $U2: exit $rc2: $(said prefetch-other 1)"
fi

# allow-mount, for e2euser2.
elevated "$U2" allow-mount "$NAME" < /dev/null > "$OUT/allow-mount.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -qx "done: $U2 can mount and unmount the drive $NAME without a password" "$OUT/allow-mount.txt" &&
  grep -qx "mount_users = $U1, $U2" "$CONF" && [ "$(stat -c %a "$CONF")" = 644 ] && grep -q "\"$U2\"" "$RULE"; then
  result PASS allow-mount "through pkexec as $U2: the settings and the permission rule name $U2 too"
else
  result FAIL allow-mount "exit $rc: $(said allow-mount 3)"
fi
run_as "$U2" "$EXE" unmount "$NAME" < /dev/null > "$OUT/unmount-2.txt" 2>&1
rc=$?
run_as "$U2" "$EXE" mount "$NAME" < /dev/null > "$OUT/mount-2.txt" 2>&1
rc2=$?
run_as "$U2" "$EXE" prefetch "$MNT/data.bin" < /dev/null > "$OUT/prefetch-2.txt" 2>&1
rc3=$?
if [ $rc = 0 ] && [ $rc2 = 0 ] && [ $rc3 = 0 ] && mountpoint -q "$MNT" && data_intact; then
  result PASS "allow-mount use" "$U2 unmounted, mounted and prefetched without a password"
else
  result FAIL "allow-mount use" "unmount: exit $rc: $(said unmount-2 1); mount: exit $rc2: $(said mount-2 1); prefetch: exit $rc3"
fi

# grow, after the volume grew on the NAS.
before=$(df -B1 --output=size "$MNT" | tail -n 1 | tr -d ' ')
echo 3G > "$OUT/nas-size.txt"
wait_for 10 grep -q "the RAM disk is now 3G" "$OUT/ram-target.log" || log "the RAM disk did not say that it grew"
elevated "$U1" grow "$NAME" < /dev/null > "$OUT/grow.txt" 2>&1
rc=$?
after=$(df -B1 --output=size "$MNT" | tail -n 1 | tr -d ' ')
if [ $rc = 0 ] && grep -qx "done: the drive $NAME and its file system now fill its volume on the NAS" "$OUT/grow.txt" &&
  [ "$after" -gt $((before + (900 << 20))) ] && mountpoint -q "$MNT" && data_intact; then
  result PASS grow "the volume went from 2 to 3 GiB: the file system from $((before >> 20)) to $((after >> 20)) MiB, mounted again, data intact"
else
  result FAIL grow "exit $rc, size $((before >> 20)) -> $((after >> 20)) MiB: $(said grow 3)"
fi

# resize-cache.
printf 'name = %s\ncache_size = 2G\nlog_size = 128M\n' "$NAME" | elevated "$U1" resize-cache "$NAME" > "$OUT/resize.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -q "^done: the cache of $NAME is now 2 GiB on /" "$OUT/resize.txt" &&
  grep -qx "cache_size = $((2 << 30))" "$CONF" && grep -qx "log_size = $((128 << 20))" "$CONF" && mountpoint -q "$MNT" &&
  data_intact; then
  result PASS resize "a new 2 GiB cache with a 128 MiB write log; mounted again, data intact"
else
  result FAIL resize "exit $rc: $(said resize 3)"
fi

# remove, then setup again keeping what the volume holds.
elevated "$U1" remove "$NAME" < /dev/null > "$OUT/remove.txt" 2>&1
rc=$?
left=$(leftovers)
if [ $rc = 0 ] && grep -q "^done: the drive $NAME is removed" "$OUT/remove.txt" && [ -z "$left" ]; then
  result PASS remove "written back and removed; nothing is left behind"
else
  result FAIL remove "exit $rc, left: $(echo $left): $(said remove 3)"
fi
request "format = no" | elevated "$U1" setup "$NAME" "$TARGET" > "$OUT/setup-keep.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -q "keeping what it holds" "$OUT/setup-keep.txt" &&
  grep -q "holds an ext4 file system: keeping it" "$OUT/setup-keep.txt" && mountpoint -q "$MNT" && data_intact; then
  result PASS keep "setup again with format = no: the same file system, mounted, data intact"
else
  result FAIL keep "exit $rc: $(said setup-keep 3)"
fi
# Removing again, and nobody reads past the first line remove prints, as
# when the app's window closes mid-way: what it prints next has nowhere to
# go, and it must finish all the same.
elevated "$U1" remove "$NAME" < /dev/null 2> "$OUT/remove-2-errors.txt" | head -n 1 > "$OUT/remove-2.txt"
rc=${PIPESTATUS[0]}
left=$(leftovers)
if [ "$rc" = 0 ] && grep -q "^step: " "$OUT/remove-2.txt" && [ -z "$left" ]; then
  result PASS unread "remove, read no further than its first line: done all the same; nothing is left behind"
else
  result FAIL unread "exit $rc, left: $(echo $left): $(said remove-2 1) $(said remove-2-errors 3)"
fi

# A setup that fails once the service is installed: another cachedisk
# (here flock) holds the NAS volume's lock, so the service cannot start.
flock -F /run/lock/nasdisk-nas-cachedisksetup01.lock sleep 600 &
HOLDER=$!
wait_for 5 sh -c "! flock -n /run/lock/nasdisk-nas-cachedisksetup01.lock true"
request "format = no" | elevated "$U1" setup "$NAME" "$TARGET" > "$OUT/setup-undone.txt" 2>&1
rc=$?
kill "$HOLDER"
wait "$HOLDER" 2> /dev/null
HOLDER=
left=$(leftovers)
if [ $rc != 0 ] && grep -qx "step: Installing and starting the drive's service" "$OUT/setup-undone.txt" &&
  grep -qx "step: Undoing what was done" "$OUT/setup-undone.txt" && [ -z "$left" ]; then
  result PASS undo "the service could not start: setup undid everything (service, cache, settings, folders)"
else
  result FAIL undo "exit $rc, left: $(echo $left): $(said setup-undone 3)"
fi

# Erasing.
request "format = yes" | elevated "$U1" setup "$NAME" "$TARGET" > "$OUT/setup-refused.txt" 2>&1
rc=$?
left=$(leftovers)
if [ $rc != 0 ] && grep -q "erasing it needs cachedisk setup-erase" "$OUT/setup-refused.txt" && [ -z "$left" ]; then
  result PASS "erase refused" "plain setup refuses to erase the volume that holds a drive, and leaves nothing behind"
else
  result FAIL "erase refused" "exit $rc, left: $(echo $left): $(said setup-refused 2)"
fi
request "format = yes" |
  runuser -u "$U1" -- sh -c 'pkexec --disable-internal-agent "$@"; exit $?' sh "$COPY" setup-erase "$NAME" "$TARGET" \
  > "$OUT/setup-erase-copy.txt" 2>&1
rc=$?
left=$(leftovers)
if [ $rc != 0 ] && grep -q "erase it with sudo cachedisk setup-erase in a terminal" "$OUT/setup-erase-copy.txt" &&
  [ -z "$left" ]; then
  result PASS "erase refused (copy)" "setup-erase from a copy that is not /usr/bin/cachedisk (polkit's generic prompt) refuses to erase, and leaves nothing behind"
else
  result FAIL "erase refused (copy)" "exit $rc, left: $(echo $left): $(said setup-erase-copy 2)"
fi
request "format = yes" "file_system = xfs" "label = e2exfs" "at_startup = no" |
  elevated "$U1" setup-erase "$NAME" "$TARGET" > "$OUT/setup-erase.txt" 2>&1
rc=$?
if [ $rc = 0 ] && grep -qx "done: the drive $NAME is set up and mounted at $MNT" "$OUT/setup-erase.txt" &&
  [ "$(fs_type)" = xfs ] && [ "$(stat -c %U "$MNT")" = "$U1" ] && [ -z "$(ls -A "$MNT")" ] &&
  [ "$(systemctl is-enabled "$UNIT")" = disabled ] && grep -q "mounts when asked, not at startup" "$OUT/setup-erase.txt"; then
  result PASS erase "setup-erase: a new, empty XFS file system that $U1 owns, mounted; not started at startup"
else
  result FAIL erase "exit $rc, $(fs_type), $(systemctl is-enabled "$UNIT"): $(said setup-erase 3)"
fi
elevated "$U1" remove "$NAME" < /dev/null > "$OUT/remove-3.txt" 2>&1
rc=$?
left=$(leftovers)
if [ $rc = 0 ] && [ -z "$left" ]; then
  result PASS "remove last" "nothing is left behind"
else
  result FAIL "remove last" "exit $rc, left: $(echo $left): $(said remove-3 3)"
fi

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
log "passed $PASSED, failed $FAILED"
[ "$FAILED" = 0 ]
