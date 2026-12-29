#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"

# Locate Tauri's bundle directory whether this script lives in the tracked
# packaging/pacman folder or was copied next to a generated bundle.
if [ -d "$SCRIPT_DIR/../deb" ]; then
    BUNDLE_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
else
    BUNDLE_DIR="$(cd -- "$SCRIPT_DIR/../../target/release/bundle" && pwd)"
fi
if [ $# -ge 1 ]; then
    BUNDLE_DIR="$(cd -- "$1" && pwd)"
fi

OUT_DIR="$BUNDLE_DIR/pacman"
mkdir -p "$OUT_DIR"
cp -f "$SCRIPT_DIR/PKGBUILD" "$SCRIPT_DIR/.INSTALL" "$OUT_DIR/"

cd "$OUT_DIR"

# Keep the artifact name in sync with PKGBUILD.
# shellcheck source=/dev/null
source ./PKGBUILD
pkg="talku-${pkgver}-${pkgrel}-x86_64.pkg.tar.zst"

# Take the newest Tauri deb bundle in the sibling directory.
deb="$(ls -t "$BUNDLE_DIR"/deb/TalkU_*_amd64.deb | head -1)"

# Avoid leaving older releases in the same artifact directory.
rm -f talku-*.pkg.tar.zst

ar x "$deb"
tar xzf control.tar.gz postinst prerm postrm

makepkg -fd --skipinteg --noconfirm

# makepkg emits directory entries in the tar and .MTREE. On Arch those
# conflict with the `filesystem` package (notably /lib), so rebuild the
# archive with files only and a matching .MTREE.
rm -rf stripped clean.tar clean.tar.zst
mkdir stripped
bsdtar -xf "$pkg" -C stripped
bsdtar -xOf "$pkg" .MTREE | gzip -dc | grep -v 'type=dir' | gzip -n -9 -c > stripped/.MTREE
(
    cd stripped
    find . \( -type f -o -type l \) -printf '%P\0' | sort -z | bsdtar --uid 0 --gid 0 --uname root --gname root --null -cf ../clean.tar -T -
)
zstd -f -q clean.tar -o clean.tar.zst
mv -f clean.tar.zst "$pkg"
rm -rf stripped clean.tar

echo "Built $OUT_DIR/$pkg"
