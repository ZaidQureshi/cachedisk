#!/usr/bin/env bash
# Builds the Linux packages of nasdisk from a built program:
#   .deb      Debian, Ubuntu and their derivatives
#   .rpm      Fedora, RHEL, Rocky, Alma, openSUSE
#   .pkg.tar.zst  Arch Linux and its derivatives
#
#   scripts/package-linux.sh BINARY VERSION ARCH OUT_DIR
#
# ARCH is x86_64 or arm64. Every package holds the same files:
#   /usr/bin/nasdisk
#   /usr/share/doc/nasdisk/{README.md,INSTALL.md,CHANGELOG.md}
#   /usr/share/licenses/nasdisk/{LICENSE-MIT,LICENSE-APACHE}
# (the .deb adds /usr/share/doc/nasdisk/copyright, as Debian asks). The
# packages run no scripts when they are installed or removed: a drive's
# service is set up with `nasdisk service install`, which runs
# /usr/bin/nasdisk itself, so upgrades reach it at its next
# `nasdisk service restart` or boot.
#
# Needs dpkg-deb, rpmbuild, bsdtar and zstd (Ubuntu: dpkg, rpm,
# libarchive-tools, zstd).
set -euo pipefail

if [ $# -ne 4 ]; then
  echo "usage: $0 BINARY VERSION ARCH OUT_DIR" >&2
  exit 2
fi
bin=$(realpath "$1")
version=$2
arch=$3
out=$(mkdir -p "$4" && realpath "$4")
root=$(cd "$(dirname "$0")/.." && pwd)

case "$arch" in
  x86_64) deb_arch=amd64; rpm_arch=x86_64; arch_arch=x86_64 ;;
  arm64) deb_arch=arm64; rpm_arch=aarch64; arch_arch=aarch64 ;;
  *) echo "ARCH must be x86_64 or arm64" >&2; exit 2 ;;
esac
case "$version" in
  *[!0-9.]* | "") echo "VERSION must look like 1.2.3" >&2; exit 2 ;;
esac

summary="SSD-cached local disk stored on a NAS"
description="nasdisk gives a computer one ordinary local disk that is really stored on
a NAS volume (iSCSI), with a local SSD as a transparent read and write
cache in front of it. On Linux the disk is /dev/nbdN, served through the
kernel's NBD driver. It runs in user mode."
url="https://github.com/ZaidQureshi/nasdisk"
maintainer="The nasdisk authors <https://github.com/ZaidQureshi/nasdisk/issues>"
license="MIT OR Apache-2.0"
# Reproducible: the time of the last commit, or now outside git.
epoch=${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct 2>/dev/null || date +%s)}
export SOURCE_DATE_EPOCH=$epoch

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The files, laid out as installed.
stage() {
  local d=$1
  install -D -m 755 "$bin" "$d/usr/bin/nasdisk"
  install -D -m 644 "$root/README.md" "$d/usr/share/doc/nasdisk/README.md"
  install -D -m 644 "$root/docs/linux.md" "$d/usr/share/doc/nasdisk/INSTALL.md"
  install -D -m 644 "$root/CHANGELOG.md" "$d/usr/share/doc/nasdisk/CHANGELOG.md"
  install -D -m 644 "$root/LICENSE-MIT" "$d/usr/share/licenses/nasdisk/LICENSE-MIT"
  install -D -m 644 "$root/LICENSE-APACHE" "$d/usr/share/licenses/nasdisk/LICENSE-APACHE"
}

# ---- .deb ----
deb=$work/deb
stage "$deb"
cat > "$deb/usr/share/doc/nasdisk/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: nasdisk
Source: $url

Files: *
Copyright: The nasdisk authors
License: MIT or Apache-2.0
 The full texts are in /usr/share/licenses/nasdisk/.
EOF
size_kib=$(du -sk --apparent-size "$deb/usr" | cut -f1)
mkdir -p "$deb/DEBIAN"
{
  echo "Package: nasdisk"
  echo "Version: $version"
  echo "Architecture: $deb_arch"
  echo "Maintainer: $maintainer"
  echo "Installed-Size: $size_kib"
  # glibc 2.34 or newer (scripts/check-glibc.sh checks the program).
  echo "Depends: libc6 (>= 2.34), libgcc-s1"
  echo "Recommends: systemd, udev, kmod"
  echo "Section: admin"
  echo "Priority: optional"
  echo "Homepage: $url"
  echo "Description: $summary"
  echo "$description" | sed 's/^/ /'
} > "$deb/DEBIAN/control"
(cd "$deb" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums)
find "$deb" -exec touch -h -d "@$epoch" {} +
dpkg-deb --root-owner-group -Zxz --build "$deb" "$out/nasdisk_${version}_${deb_arch}.deb" > /dev/null
echo "built $out/nasdisk_${version}_${deb_arch}.deb"

# ---- .rpm ----
rpmtop=$work/rpm
mkdir -p "$rpmtop"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
stage "$rpmtop/files"
cat > "$rpmtop/SPECS/nasdisk.spec" <<EOF
Name:           nasdisk
Version:        $version
Release:        1
Summary:        $summary
License:        $license
URL:            $url
# A program built elsewhere (the release's own build): nothing to
# compile, strip or split out here.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none
Recommends:     systemd
Recommends:     kmod

%description
$description

%install
cp -a $rpmtop/files/. %{buildroot}/

%files
%attr(0755,root,root) /usr/bin/nasdisk
%doc /usr/share/doc/nasdisk/README.md
%doc /usr/share/doc/nasdisk/INSTALL.md
%doc /usr/share/doc/nasdisk/CHANGELOG.md
%license /usr/share/licenses/nasdisk/LICENSE-MIT
%license /usr/share/licenses/nasdisk/LICENSE-APACHE
EOF
rpmbuild --quiet -bb \
  --define "_topdir $rpmtop" \
  --define "_build_mtime_policy clamp_to_source_date_epoch" \
  --define "clamp_mtime_to_source_date_epoch 1" \
  --define "use_source_date_epoch_as_buildtime 1" \
  --target "$rpm_arch" \
  "$rpmtop/SPECS/nasdisk.spec"
cp "$rpmtop/RPMS/$rpm_arch/nasdisk-$version-1.$rpm_arch.rpm" "$out/"
echo "built $out/nasdisk-$version-1.$rpm_arch.rpm"

# ---- Arch (.pkg.tar.zst), laid out as makepkg does ----
pkg=$work/arch
stage "$pkg"
size_bytes=$(du -sb --apparent-size "$pkg/usr" | cut -f1)
cat > "$pkg/.PKGINFO" <<EOF
# Generated by scripts/package-linux.sh
pkgname = nasdisk
pkgbase = nasdisk
pkgver = $version-1
pkgdesc = $summary
url = $url
builddate = $epoch
packager = $maintainer
size = $size_bytes
arch = $arch_arch
license = MIT
license = Apache-2.0
depend = glibc
depend = gcc-libs
optdepend = systemd: to serve drives from boot (nasdisk service install)
EOF
find "$pkg" -exec touch -h -d "@$epoch" {} +
(
  cd "$pkg"
  LANG=C bsdtar -czf .MTREE --format=mtree \
    --options='!all,use-set,type,uid,gid,mode,time,size,md5,sha256,link' \
    .PKGINFO usr
  touch -h -d "@$epoch" .MTREE
  LANG=C bsdtar --no-fflags --uid 0 --gid 0 --uname root --gname root -cf - .PKGINFO .MTREE usr \
    | zstd -q -19 -T0 -o "$out/nasdisk-$version-1-$arch_arch.pkg.tar.zst"
)
echo "built $out/nasdisk-$version-1-$arch_arch.pkg.tar.zst"
