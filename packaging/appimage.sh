#!/usr/bin/env bash
# Builds dist/GHVault-<version>-<arch>.AppImage, to be run in the dev shell.
#
# It holds every library the app uses, including glibc and its loader, so it
# does not matter which distribution, or how old a one, it runs on.
set -euo pipefail
cd "$(dirname "$0")/.."
. packaging/common.sh

cargo build --release --locked -p vault-app
arch=$(uname -m)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app=$work/GHVault.AppDir
mkdir -p "$app/lib" dist

cp target/release/ghvault "$app/ghvault"
chmod u+w "$app/ghvault"

# Opened by name at run time, so they are not listed in the program.
loaded=(libwayland-client.so.0 libwayland-cursor.so.0 libxkbcommon.so.0
    libxkbcommon-x11.so.0 libX11.so.6 libX11-xcb.so.1 libXcursor.so.1
    libXi.so.6 libxcb.so.1)
roots=(target/release/ghvault)
for name in "${loaded[@]}"; do
    found=
    IFS=: read -ra folders <<<"$LD_LIBRARY_PATH"
    for folder in "${folders[@]}"; do
        [ -e "$folder/$name" ] && found=$folder/$name && break
    done
    [ -n "$found" ] || { echo "$name was not found" >&2; exit 1; }
    cp -L "$found" "$app/lib/$name"
    roots+=("$found")
done
# Everything those need in turn, and the loader itself.
for root in "${roots[@]}"; do
    ldd "$root"
done | grep -oE '/[^ ]+\.so[^ ]*' | sort -u | while read -r library; do
    name=$(basename "$library")
    [ -e "$app/lib/$name" ] || cp -L "$library" "$app/lib/$name"
done
chmod -R u+w "$app/lib"
loader=$(basename "$(patchelf --print-interpreter target/release/ghvault)")
[ -e "$app/lib/$loader" ]

# Nothing may point back to this computer.
for file in "$app/ghvault" "$app"/lib/*; do
    [ "$(basename "$file")" = "$loader" ] || {
        # Setting it first wipes the old text.
        patchelf --set-rpath x "$file"
        patchelf --remove-rpath "$file"
    }
    check_private "$file"
done

cp -rL "$X11_LOCALES" "$app/locale"
cp packaging/linux/{AppRun,fonts.conf,ghvault.desktop} "$app/"
sed -i "s/@LOADER@/$loader/" "$app/AppRun"
chmod -R u+w "$app"
chmod 755 "$app/AppRun" "$app/ghvault" "$app/lib/$loader"

mksquashfs "$app" "$work/image" -root-owned -noappend -quiet -no-progress \
    -comp zstd -Xcompression-level 19 -processors "${PACK_THREADS:-2}"
out=dist/GHVault-$version-$arch.AppImage
cat "$APPIMAGE_RUNTIME" "$work/image" >"$out.part"
chmod 755 "$out.part"
mv "$out.part" "$out"
ls -l "$out"
