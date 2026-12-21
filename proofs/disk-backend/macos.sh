#!/usr/bin/env bash
# Phase 0 proofs for the disk backend on macOS (throwaway, never merged).
# Disk images with a GPT partition map: a JHFS+ neighbour, and a partition
# of $disk's type made with diskutil (partitionDisk, and addPartition into
# free space). Checks that nothing mounts it, that it can be found by its
# unique GUID, raw I/O on /dev/rdiskNsM, which flush requests work, and
# unmap. Needs root.
#
# Usage: macos.sh PROOF_PROGRAM
set -uo pipefail
EXE=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
TYPE=1CBECC3D-430E-450E-B7CC-65076847DD58
WORK=$(mktemp -d)
FAILED=0
DEVS=()

say() { echo "$*"; }
check() {
    local what=$1; shift
    if "$@"; then say "ok: $what"; else say "FAIL: $what"; FAILED=1; fi
}
proof() { "$EXE" "$@" || FAILED=1; }
cleanup() {
    local d
    # bash 3.2 (macOS) calls an empty array unbound under set -u.
    for d in ${DEVS[@]+"${DEVS[@]}"}; do hdiutil detach -force "$d" > /dev/null 2>&1; done
    rm -rf "$WORK"
}
trap cleanup EXIT

# attach [-nomount] IMAGE: sets DEV to the whole-disk device. Not used as
# $(attach ...), whose subshell would lose the DEVS entry.
attach() {
    DEV=$(hdiutil attach -noverify "$@" | awk 'NR==1 {print $1}')
    [ -n "$DEV" ] && DEVS+=("$DEV")
}

info() { diskutil info "$1" | grep -E 'Device Node|Partition Type|Mounted|File System Personality|Volume Name|Disk / Partition UUID|Solid State|Device Block Size'; }

# The slice of a whole disk whose partition type is ours (diskNsM), or nothing.
ours() {
    local s t
    for s in $(diskutil list "$1" | awk '{print $NF}' | grep -E "^$(basename "$1")s[0-9]+$"); do
        t=$(diskutil info "$s" | awk -F': *' '/Partition Type/ {print $2}' | tr a-z A-Z)
        [ "$t" = "$TYPE" ] && { echo "$s"; return; }
    done
}

say "== system"
sw_vers
uname -a

say "== image A: diskutil partitionDisk with a JHFS+ neighbour and \$disk's type"
hdiutil create -quiet -size 640m -layout NONE -o "$WORK/a" || { say "FAIL: hdiutil create"; exit 1; }
attach -nomount "$WORK/a.dmg"; A=$DEV
[ -n "$A" ] || { say "FAIL: could not attach image A"; exit 1; }
say "image A: $A"
check "partitionDisk with %$TYPE% %noformat%" \
    diskutil partitionDisk "$A" GPT JHFS+ Neighbour 128M "%$TYPE%" "%noformat%" 256M "Free Space" Free R
diskutil list "$A"
S=$(ours "$A")
if [ -z "$S" ]; then
    say "FAIL: no partition of our type on $A"; FAILED=1
else
    say "ok: $S has our type"
    info "$S"
    check "$S is not mounted" sh -c "! mount | grep -q '/dev/$S '"
    UUID=$(diskutil info "$S" | awk -F': *' '/Disk \/ Partition UUID/ {print $2}')
    say "note: unique partition GUID $UUID"
    check "diskutil info finds the partition by its unique GUID" sh -c "diskutil info '$UUID' | grep -q 'Device Node: *[^ ]*$S\$'"
    say "== raw I/O on /dev/r$S"
    proof dev "/dev/r$S"
fi

say "== image A again, attached with mounting allowed: the neighbour mounts, ours does not"
hdiutil detach -quiet "$A"
attach "$WORK/a.dmg"; A=$DEV
sleep 3
mount | grep "$A" || true
S=$(ours "$A")
if [ -n "$S" ]; then
    info "$S"
    check "$S stays unmounted after an attach with mounting" sh -c "! mount | grep -q '/dev/$S '"
    N=$(diskutil list "$A" | awk '/Neighbour/ {print $NF}')
    check "the neighbour ($N) mounted" sh -c "mount | grep -q '/dev/$N '"
    proof verify "/dev/r$S"
else
    say "FAIL: our partition is gone after attaching again"; FAILED=1
fi

say "== image B: diskutil addPartition into free space next to a mounted neighbour"
hdiutil create -quiet -size 640m -layout NONE -o "$WORK/b" || { say "FAIL: hdiutil create"; exit 1; }
# A blank image has nothing to mount, and hdiutil refuses to attach it
# unless told not to mount.
attach -nomount "$WORK/b.dmg"; B=$DEV
[ -n "$B" ] || { say "FAIL: could not attach image B"; exit 1; }
say "image B: $B"
check "partitionDisk with a neighbour and free space" diskutil partitionDisk "$B" GPT JHFS+ NeighbourB 128M "Free Space" Free R
sleep 2
FIRST=$(diskutil list "$B" | awk '/NeighbourB/ {print $NF}')
mount | grep -q "/dev/$FIRST " || diskutil mount "$FIRST"
check "the neighbour ($FIRST) is mounted before addPartition" sh -c "mount | grep -q '/dev/$FIRST '"
check "addPartition $FIRST %$TYPE% %noformat% 256M while the neighbour is mounted" \
    diskutil addPartition "$FIRST" "%$TYPE%" "%noformat%" 256M
diskutil list "$B"
S=$(ours "$B")
if [ -n "$S" ]; then
    info "$S"
    check "$S is not mounted" sh -c "! mount | grep -q '/dev/$S '"
    check "the neighbour is still mounted" sh -c "mount | grep -q '/dev/$FIRST '"
    say "== raw I/O on /dev/r$S while the neighbour is mounted"
    proof dev "/dev/r$S"
    check "the neighbour is still mounted after raw I/O next to it" sh -c "mount | grep -q '/dev/$FIRST '"
else
    say "FAIL: addPartition made no partition of our type"; FAILED=1
fi

if [ "$FAILED" != 0 ]; then say "SOME PROOFS FAILED"; exit 1; fi
say "ALL PROOFS HELD"
