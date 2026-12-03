#!/usr/bin/env bash
# Packs the sms binary into an AppImage: appimage.sh SMS_BINARY RUNTIME OUTPUT
# An AppImage is the runtime (AppImage/type2-runtime) followed by a squashfs of the AppDir.
# AppRun is sms itself, so arguments, stdin and the terminal reach it unchanged.
set -euo pipefail
[[ $# -eq 3 ]] || { echo "usage: $0 SMS_BINARY RUNTIME OUTPUT" >&2; exit 2; }
here=$(cd "$(dirname "$0")" && pwd)
bin=$(realpath "$1") runtime=$(realpath "$2") out=$(realpath -m "$3")
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
app="$dir/sms.AppDir"
mkdir -p "$app/usr/bin"
install -m 755 "$bin" "$app/usr/bin/sms"
ln -s usr/bin/sms "$app/AppRun"
cp "$here/sms.desktop" "$here/sms.png" "$app/"
# The runtime's own notice (MIT, with the libraries linked into it) travels with every copy.
install -Dm 644 "$here/appimage-runtime-LICENSE" "$app/usr/share/doc/appimage-runtime/LICENSE"
ln -s sms.png "$app/.DirIcon"
mksquashfs "$app" "$dir/image.squashfs" -root-owned -noappend -comp zstd -no-xattrs -quiet
cat "$runtime" "$dir/image.squashfs" > "$out"
chmod 755 "$out"
