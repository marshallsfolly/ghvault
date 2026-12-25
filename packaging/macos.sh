#!/usr/bin/env bash
# Builds dist/GHVault-<version>-macos.zip and dist/ghvault-cli-<version>-macos.tar.gz
# for Apple and Intel Macs. Runs only on a Mac, because Apple's licence keeps its libraries there.
set -euo pipefail
cd "$(dirname "$0")/.."
. packaging/common.sh

export MACOSX_DEPLOYMENT_TARGET=11.0
targets=(aarch64-apple-darwin x86_64-apple-darwin)
for target in "${targets[@]}"; do
    cargo build --release --locked -p vault-app -p vault-cli --target "$target"
done

app=dist/GHVault.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
lipo -create -output "$app/Contents/MacOS/ghvault" \
    target/aarch64-apple-darwin/release/ghvault \
    target/x86_64-apple-darwin/release/ghvault
sed "s/@VERSION@/$version/" packaging/macos/Info.plist >"$app/Contents/Info.plist"

cli=target/ghvault-cli
lipo -create -output "$cli" \
    target/aarch64-apple-darwin/release/ghvault-cli \
    target/x86_64-apple-darwin/release/ghvault-cli

for program in "$app/Contents/MacOS/ghvault" "$cli"; do
    # Only libraries that are part of macOS may be needed.
    if otool -L "$program" | grep '^\s' |
        grep -vE '^\s+(/usr/lib/|/System/Library/)'; then
        echo "these would have to be shipped too" >&2
        exit 1
    fi
    check_private "$program"
done
# Apple chips refuse to run anything unsigned. This names no developer.
codesign --force --sign - "$app"
codesign --verify --strict "$app"
codesign --force --sign - "$cli"
pack_program "$cli" "dist/ghvault-cli-$version-macos.tar.gz"
ditto -c -k --keepParent "$app" "dist/GHVault-$version-macos.zip"
ls -l dist
