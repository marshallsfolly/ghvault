# Shared by the scripts beside it.

# Error messages name source files. Without this they would also name the home
# folder, and so the person, that built the program.
export RUSTFLAGS="--remap-path-prefix=$HOME/.cargo/registry/src=crates --remap-path-prefix=$PWD=ghvault"

version=$(cargo metadata --no-deps --locked --format-version 1 |
    sed -E 's/.*"name":"vault-app","version":"([^"]+)".*/\1/')

# Fails if a file mentions this computer's home folder.
check_private() {
    if grep -aqF "$HOME" "$1"; then
        echo "$1 mentions $HOME:" >&2
        grep -aoE "$HOME[a-zA-Z0-9._/+-]*" "$1" | sort | uniq -c | sort -rn | head >&2
        exit 1
    fi
}
