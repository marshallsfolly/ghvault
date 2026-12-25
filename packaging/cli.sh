#!/usr/bin/env bash
# Builds the command line program, to be run in the dev shell:
#   dist/ghvault-cli-<version>-x86_64-linux.tar.gz   static, for any distribution
#   dist/ghvault-cli-<version>-x86_64-windows.exe
set -euo pipefail
cd "$(dirname "$0")/.."
. packaging/common.sh
mkdir -p dist
common=$RUSTFLAGS

target=x86_64-unknown-linux-musl
RUSTFLAGS="$common -C target-feature=+crt-static"
cargo build --release --locked -p vault-cli --target $target
program=target/$target/release/ghvault-cli
if readelf -ld "$program" | grep -E 'INTERP|NEEDED'; then
    echo "it is not static" >&2
    exit 1
fi
check_private "$program"
# Downloading a bare program would lose that it can be run.
pack_program "$program" "dist/ghvault-cli-$version-x86_64-linux.tar.gz"

target=x86_64-pc-windows-gnu
# The Rust compiler calls dlltool, which sits beside the Windows compiler.
PATH=$PATH:$(dirname "$CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER")
RUSTFLAGS="$common -L native=$WINDOWS_PTHREADS/lib -C target-feature=+crt-static"
export CFLAGS_x86_64_pc_windows_gnu="-isystem $WINDOWS_PTHREADS/include"
cargo build --release --locked -p vault-cli --target $target
program=target/$target/release/ghvault-cli.exe
# Only libraries that are part of Windows may be needed.
if "$WINDOWS_OBJDUMP" -p "$program" | sed -n 's/.*DLL Name: //p' |
    grep -iE '^(lib|mcf|zlib)'; then
    echo "these would have to be shipped too" >&2
    exit 1
fi
check_private "$program"
cp "$program" "dist/ghvault-cli-$version-x86_64-windows.exe"
ls -l dist/ghvault-cli-*
