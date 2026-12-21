#!/usr/bin/env bash
# Phase 0 proofs for the disk backend on Linux (throwaway, never merged).
# A loop device with a GPT partition table: a mounted ext4 partition, and
# next to it a partition of $disk's type made with sfdisk --append, as setup
# would. Checks by-partuuid, the exclusive open, raw I/O, fdatasync and
# BLKDISCARD, and that the neighbour is untouched. Needs root.
#
# Usage: linux.sh PROOF_PROGRAM
set -uo pipefail
EXE=$(readlink -f "$1")
TYPE=1CBECC3D-430E-450E-B7CC-65076847DD58
WORK=$(mktemp -d)
FAILED=0
LOOP=

say() { echo "$*"; }
check() { # check DESCRIPTION COMMAND...: runs it, notes FAIL when it fails
    local what=$1; shift
    if "$@"; then say "ok: $what"; else say "FAIL: $what"; FAILED=1; fi
}
proof() { "$EXE" "$@" || FAILED=1; }
settle() { # WANT: partitions expected. udev makes the nodes and links; without udev (a container), make the nodes
    local want=$1 b n have
    have=$(ls -d /sys/class/block/"$(basename "$LOOP")"p* 2>/dev/null | wc -l)
    if [ "$have" -lt "$want" ]; then
        say "note: the kernel shows $have of $want partitions after sfdisk; asking partx"
        partx -u "$LOOP" 2>/dev/null || partx -a "$LOOP"
    fi
    if command -v udevadm > /dev/null; then udevadm settle; return; fi
    for b in /sys/class/block/"$(basename "$LOOP")"p*; do
        [ -e "$b" ] || continue
        n=/dev/$(basename "$b")
        [ -e "$n" ] || mknod "$n" b "$(cut -d: -f1 "$b/dev")" "$(cut -d: -f2 "$b/dev")"
    done
}
cleanup() {
    umount "$WORK/mnt" 2>/dev/null
    [ -n "$LOOP" ] && losetup -d "$LOOP" 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT

say "== system"
uname -a
sfdisk --version
udevadm --version 2>/dev/null || say "note: no udevadm"

say "== a disk with a GPT table and a mounted ext4 neighbour"
truncate -s 640M "$WORK/disk.img"
LOOP=$(losetup -fP --show "$WORK/disk.img") || { say "FAIL: losetup"; exit 1; }
say "loop device: $LOOP"
printf 'label: gpt\nsize=128MiB, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="neighbour"\n' |
    sfdisk --quiet --lock --wipe always "$LOOP" || { say "FAIL: sfdisk new table"; exit 1; }
settle 1
mkfs.ext4 -q "${LOOP}p1" && mkdir -p "$WORK/mnt" && mount "${LOOP}p1" "$WORK/mnt" && echo neighbour > "$WORK/mnt/hello" ||
    { say "FAIL: ext4 neighbour"; exit 1; }

say "== a partition of \$disk's type, appended as setup would"
UUID=$(tr a-z A-Z < /proc/sys/kernel/random/uuid)
LINE="size=256MiB, type=$TYPE, uuid=$UUID, name=\"cachedisk proof\""
if printf '%s\n' "$LINE" | sfdisk --quiet --lock --append "$LOOP"; then
    say "note: plain sfdisk --append works while the neighbour is mounted"
else
    say "note: plain sfdisk --append refuses a disk in use (expected); trying --no-reread and partx"
    check "sfdisk --no-reread --append with type, uuid and name while the neighbour is mounted" \
        sh -c "printf '%s\n' '$LINE' | sfdisk --quiet --lock --no-reread --append '$LOOP'"
    check "partx --add --nr 2 shows the kernel the new partition" partx --add --nr 2 "$LOOP"
fi
settle 2
lsblk -o NAME,SIZE,PARTTYPE,PARTUUID,PARTLABEL,FSTYPE,MOUNTPOINTS,ROTA,DISC-GRAN,DISC-MAX "$LOOP"
sfdisk --dump "$LOOP"
PART="${LOOP}p2"
BY=/dev/disk/by-partuuid/${UUID,,}
if [ -e "$BY" ]; then
    say "ok: $BY -> $(readlink -f "$BY")"
    DEV=$BY
else
    ls -l /dev/disk/by-partuuid/ 2>/dev/null
    say "FAIL: no $BY (udev did not make the link)"
    FAILED=1
    DEV=$PART
fi
check "blkid sees the type, the unique GUID and the name" \
    sh -c "blkid -p -o export '$PART' | tee /dev/stderr | grep -qi 'PART_ENTRY_TYPE=$TYPE' && blkid -p -o export '$PART' | grep -qi 'PART_ENTRY_UUID=$UUID' && blkid -p -o export '$PART' | grep -q 'PART_ENTRY_NAME=cachedisk'"
check "the partition has no file system for anything to mount" sh -c "! blkid -p -o value -s TYPE '$PART' | grep -q ."

say "== raw I/O as the backend would do it"
proof dev "$DEV"
proof excl "${LOOP}p1"
Q=/sys/class/block/$(basename "$LOOP")/queue
for a in rotational logical_block_size physical_block_size discard_granularity discard_max_bytes write_cache; do
    say "note: $a = $(cat "$Q/$a" 2>/dev/null)"
done

say "== the neighbour is untouched"
check "the neighbour's file reads back" grep -q neighbour "$WORK/mnt/hello"
umount "$WORK/mnt"
check "e2fsck finds the neighbour clean" e2fsck -fn "${LOOP}p1"

say "== the disk comes back: detach and attach the loop device"
losetup -d "$LOOP"
LOOP=$(losetup -fP --show "$WORK/disk.img")
settle 2
if [ -e "$BY" ]; then say "ok: $BY is back -> $(readlink -f "$BY")"; DEV=$BY; else say "FAIL: $BY did not come back"; FAILED=1; DEV="${LOOP}p2"; fi
proof verify "$DEV"

if [ "$FAILED" != 0 ]; then say "SOME PROOFS FAILED"; exit 1; fi
say "ALL PROOFS HELD"
