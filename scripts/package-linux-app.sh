#!/usr/bin/env bash
# Builds the Linux packages of the $disk app, cachedisk-app, from a built
# app, beside the command's packages (scripts/package-linux.sh):
#   .deb      Debian, Ubuntu and their derivatives
#   .rpm      Fedora, RHEL, Rocky, Alma, openSUSE
#   .pkg.tar.zst  Arch Linux and its derivatives
#
#   scripts/package-linux-app.sh APP VERSION ARCH OUT_DIR
#
# ARCH is x86_64 or arm64. Every package holds the same files:
#   /usr/bin/cachedisk-app
#   /usr/share/applications/io.github.zaidqureshi.cachedisk.desktop
#   /usr/share/metainfo/io.github.zaidqureshi.cachedisk.metainfo.xml
#   /usr/share/icons/hicolor/NxN/apps/io.github.zaidqureshi.cachedisk.png
#     (N = 16, 24, 32, 48, 64, 128, 256) and scalable/apps/...svg
#   /usr/share/licenses/cachedisk-app/{LICENSE-MIT,LICENSE-APACHE}
#   /usr/share/licenses/cachedisk-app/THIRD-PARTY-NOTICES.txt
# (the .deb adds /usr/share/doc/cachedisk-app/copyright). The notices are
# licence texts, so an rpm installed without documents (as containers do)
# still has them. The app depends on
# cachedisk of the same version, which it runs for every change, on pkexec,
# which asks for the password, and on what a desktop has: Wayland or X11,
# and Vulkan or OpenGL ES (EGL) to draw. It loads those libraries when it
# starts, so building it needs none of them. The desktop's own packages
# update the menu and the icon cache when files land in their folders, so
# these packages run no scripts either.
#
# The icons are the app's own drawing (cachedisk-app --write-icons=DIR),
# so APP must run here; the notices come from scripts/third-party-notices.py
# and the app's lock file. Needs dpkg-deb, rpmbuild, bsdtar, zstd, python3
# and cargo.
set -euo pipefail

if [ $# -ne 4 ]; then
  echo "usage: $0 APP VERSION ARCH OUT_DIR" >&2
  exit 2
fi
app=$(realpath "$1")
version=$2
arch=$3
out=$(mkdir -p "$4" && realpath "$4")
root=$(cd "$(dirname "$0")/.." && pwd)

case "$arch" in
  x86_64) deb_arch=amd64; rpm_arch=x86_64; arch_arch=x86_64; target=x86_64-unknown-linux-gnu ;;
  arm64) deb_arch=arm64; rpm_arch=aarch64; arch_arch=aarch64; target=aarch64-unknown-linux-gnu ;;
  *) echo "ARCH must be x86_64 or arm64" >&2; exit 2 ;;
esac
case "$version" in
  *[!0-9.]* | "") echo "VERSION must look like 1.2.3" >&2; exit 2 ;;
esac

id=io.github.zaidqureshi.cachedisk
summary="The \$disk app: set up, mount and unmount \$disk drives"
description="The app for \$disk (said \"cache disk\"), which gives a computer
an ordinary local disk that is stored on a NAS volume (iSCSI), with a
local SSD as a read and write cache in front of it. The app sets a drive
up in a few steps, mounts and unmounts it, resizes its cache, grows it
when its NAS volume grows, and loads folders into the cache ahead of use.
Each change asks for the administrator password (polkit)."
url="https://github.com/ZaidQureshi/cachedisk"
maintainer="The cachedisk authors <https://github.com/ZaidQureshi/cachedisk/issues>"
license="MIT OR Apache-2.0"
# Reproducible: the time of the last commit, or now outside git.
epoch=${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct 2>/dev/null || date +%s)}
export SOURCE_DATE_EPOCH=$epoch
day=$(date -u -d "@$epoch" +%F)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

"$app" --write-icons="$work/icons"
python3 "$root/scripts/third-party-notices.py" "$work/THIRD-PARTY-NOTICES.txt" "$root/app/Cargo.toml" "$target" \
  "the Inter 4.0 font" OFL-1.1 "$root/app/fonts/LICENSE-Inter.txt" \
  "the Cantarell 0.05 font (in sctk-adwaita: the title bar on Wayland)" OFL-1.1 "$root/app/linux/LICENSE-Cantarell.txt"

# The AppStream description, for software centres. (developer_name rather
# than AppStream 1.0's developer block: the older validators of Ubuntu
# 22.04 and RHEL 9 know only that one.)
metainfo() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!-- Written by scripts/package-linux-app.sh -->
<component type="desktop-application">
  <id>$id</id>
  <metadata_license>CC0-1.0</metadata_license>
  <project_license>$license</project_license>
  <name>\$disk</name>
  <summary>Disks stored on a NAS, with an SSD cache</summary>
  <description>
    <p>
      \$disk (said "cache disk") gives this computer an ordinary local disk that is
      stored on a NAS volume, reached over iSCSI, with a local SSD as a read and
      write cache in front of it.
    </p>
    <p>
      The app sets a drive up in a few steps, mounts and unmounts it, resizes its
      cache, grows it when its NAS volume grows, and loads folders into the cache
      ahead of use. Each change asks for the administrator password.
    </p>
  </description>
  <launchable type="desktop-id">$id.desktop</launchable>
  <icon type="stock">$id</icon>
  <url type="homepage">https://zaidqureshi.github.io/cachedisk/</url>
  <url type="bugtracker">$url/issues</url>
  <developer_name>The cachedisk authors</developer_name>
  <categories>
    <category>System</category>
    <category>Filesystem</category>
  </categories>
  <content_rating type="oars-1.1"/>
  <provides>
    <binary>cachedisk-app</binary>
  </provides>
  <screenshots>
    <screenshot type="default">
      <caption>The drives, each with its cache and its NAS volume</caption>
      <image>https://raw.githubusercontent.com/ZaidQureshi/cachedisk/v$version/app/tests/snapshots/linux-drives.png</image>
    </screenshot>
  </screenshots>
  <releases>
    <release version="$version" date="$day"/>
  </releases>
</component>
EOF
}

# The files, laid out as installed.
stage() {
  local d=$1
  install -D -m 755 "$app" "$d/usr/bin/cachedisk-app"
  install -D -m 644 "$root/app/linux/$id.desktop" "$d/usr/share/applications/$id.desktop"
  mkdir -p "$d/usr/share/metainfo"
  metainfo > "$d/usr/share/metainfo/$id.metainfo.xml"
  mkdir -p "$d/usr/share/icons/hicolor"
  cp -R "$work/icons/." "$d/usr/share/icons/hicolor/"
  find "$d/usr/share/icons" -type d -exec chmod 755 {} + -o -type f -exec chmod 644 {} +
  install -D -m 644 "$work/THIRD-PARTY-NOTICES.txt" "$d/usr/share/licenses/cachedisk-app/THIRD-PARTY-NOTICES.txt"
  install -D -m 644 "$root/LICENSE-MIT" "$d/usr/share/licenses/cachedisk-app/LICENSE-MIT"
  install -D -m 644 "$root/LICENSE-APACHE" "$d/usr/share/licenses/cachedisk-app/LICENSE-APACHE"
}

# The files the packages list, for the rpm's %files.
listed() {
  (cd "$1" && find usr -type f | sort | sed 's|^|/|')
}

# ---- .deb ----
deb=$work/deb
stage "$deb"
mkdir -p "$deb/usr/share/doc/cachedisk-app"
cat > "$deb/usr/share/doc/cachedisk-app/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: cachedisk
Source: $url

Files: *
Copyright: The cachedisk authors
License: MIT or Apache-2.0
 The full texts are in /usr/share/licenses/cachedisk-app/, with the
 licences of the libraries and fonts built into cachedisk-app in
 THIRD-PARTY-NOTICES.txt there.
EOF
size_kib=$(du -sk --apparent-size "$deb/usr" | cut -f1)
mkdir -p "$deb/DEBIAN"
{
  echo "Package: cachedisk-app"
  echo "Version: $version"
  echo "Architecture: $deb_arch"
  echo "Maintainer: $maintainer"
  echo "Installed-Size: $size_kib"
  # glibc 2.34 or newer (scripts/check-glibc.sh checks the program). The
  # window: Wayland (or X11, with the libraries recommended below) and
  # Vulkan (or EGL) to draw.
  echo "Depends: cachedisk (= $version), libc6 (>= 2.34), libgcc-s1, pkexec | policykit-1, libxkbcommon0, libwayland-client0 | libx11-xcb1, libvulkan1 | libegl1"
  echo "Recommends: libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon-x11-0"
  echo "Section: admin"
  echo "Priority: optional"
  echo "Homepage: $url"
  echo "Description: $summary"
  echo "$description" | sed 's/^/ /'
} > "$deb/DEBIAN/control"
(cd "$deb" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums)
find "$deb" -exec touch -h -d "@$epoch" {} +
dpkg-deb --root-owner-group -Zxz --build "$deb" "$out/cachedisk-app_${version}_${deb_arch}.deb" > /dev/null
echo "built $out/cachedisk-app_${version}_${deb_arch}.deb"

# ---- .rpm ----
rpmtop=$work/rpm
mkdir -p "$rpmtop"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
stage "$rpmtop/files"
{
  cat <<EOF
Name:           cachedisk-app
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
# It loads the window's libraries when it starts, so rpm cannot see them:
# they are named here, by the names the libraries provide on every rpm
# distribution.
Requires:       cachedisk = $version
Requires:       /usr/bin/pkexec
Requires:       hicolor-icon-theme
Requires:       libxkbcommon.so.0()(64bit)
Requires:       (libwayland-client.so.0()(64bit) or libX11-xcb.so.1()(64bit))
Requires:       (libvulkan.so.1()(64bit) or libEGL.so.1()(64bit))
Recommends:     libX11.so.6()(64bit)
Recommends:     libX11-xcb.so.1()(64bit)
Recommends:     libXcursor.so.1()(64bit)
Recommends:     libXi.so.6()(64bit)
Recommends:     libxkbcommon-x11.so.0()(64bit)

%description
$description

%install
cp -a $rpmtop/files/. %{buildroot}/

%files
%attr(0755,root,root) /usr/bin/cachedisk-app
%dir /usr/share/licenses/cachedisk-app
EOF
  listed "$rpmtop/files" | grep -v '^/usr/bin/cachedisk-app$' | sed \
    -e 's|^\(/usr/share/licenses/.*\)$|%license \1|'
} > "$rpmtop/SPECS/cachedisk-app.spec"
rpmbuild --quiet -bb \
  --define "_topdir $rpmtop" \
  --define "_build_mtime_policy clamp_to_source_date_epoch" \
  --define "clamp_mtime_to_source_date_epoch 1" \
  --define "use_source_date_epoch_as_buildtime 1" \
  --target "$rpm_arch" \
  "$rpmtop/SPECS/cachedisk-app.spec"
cp "$rpmtop/RPMS/$rpm_arch/cachedisk-app-$version-1.$rpm_arch.rpm" "$out/"
echo "built $out/cachedisk-app-$version-1.$rpm_arch.rpm"

# ---- Arch (.pkg.tar.zst), laid out as makepkg does ----
pkg=$work/arch
stage "$pkg"
size_bytes=$(du -sb --apparent-size "$pkg/usr" | cut -f1)
cat > "$pkg/.PKGINFO" <<EOF
# Generated by scripts/package-linux-app.sh
pkgname = cachedisk-app
pkgbase = cachedisk-app
pkgver = $version-1
pkgdesc = $summary
url = $url
builddate = $epoch
packager = $maintainer
size = $size_bytes
arch = $arch_arch
license = MIT
license = Apache-2.0
depend = cachedisk=$version
depend = glibc
depend = gcc-libs
depend = polkit
depend = libxkbcommon
depend = wayland
depend = vulkan-icd-loader
optdepend = libx11: for an X11 session (with libxcursor, libxi and libxkbcommon-x11)
optdepend = libxcursor: for an X11 session
optdepend = libxi: for an X11 session
optdepend = libxkbcommon-x11: for an X11 session
optdepend = libglvnd: to draw with OpenGL ES where Vulkan has no driver
EOF
find "$pkg" -exec touch -h -d "@$epoch" {} +
(
  cd "$pkg"
  LANG=C bsdtar -czf .MTREE --format=mtree \
    --options='!all,use-set,type,uid,gid,mode,time,size,md5,sha256,link' \
    .PKGINFO usr
  touch -h -d "@$epoch" .MTREE
  LANG=C bsdtar --no-fflags --uid 0 --gid 0 --uname root --gname root -cf - .PKGINFO .MTREE usr \
    | zstd -q -19 -T0 -o "$out/cachedisk-app-$version-1-$arch_arch.pkg.tar.zst"
)
echo "built $out/cachedisk-app-$version-1-$arch_arch.pkg.tar.zst"
