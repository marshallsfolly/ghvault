#!/usr/bin/env bash
# Builds dist/GHVault-<version>-x86_64.exe, to be run in the dev shell.
set -euo pipefail
cd "$(dirname "$0")/.."
. packaging/common.sh

target=x86_64-pc-windows-gnu
# The Rust compiler calls dlltool, which sits beside the Windows compiler.
PATH=$PATH:$(dirname "$CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER")
RUSTFLAGS+=" -L native=$WINDOWS_PTHREADS/lib -C target-feature=+crt-static"
export CFLAGS_x86_64_pc_windows_gnu="-isystem $WINDOWS_PTHREADS/include"
cargo build --release --locked -p vault-app --target $target
exe=target/$target/release/ghvault.exe

# Only libraries that are part of Windows may be needed.
needed=$("$WINDOWS_OBJDUMP" -p "$exe" | sed -n 's/.*DLL Name: //p' | sort -fu)
echo "$needed"
if grep -iE '^(lib|mcf|zlib)' <<<"$needed"; then
    echo "these would have to be shipped too" >&2
    exit 1
fi
check_private "$exe"
mkdir -p dist
cp "$exe" "dist/GHVault-$version-x86_64.exe"
ls -l dist/*.exe
