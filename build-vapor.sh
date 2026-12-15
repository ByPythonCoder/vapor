#!/usr/bin/env bash
# Build vapor + the steamhost helper (from the pinned Aurora submodule)
# and install both into the ESGO bin dir.
#
# Usage:
#   ./build-vapor.sh
#   VAPOR_INSTALL_DIR=/some/dir ./build-vapor.sh
#   UPDATE_AURORA=1 ./build-vapor.sh   # fetch latest aurora main first
#
# The script does NOT download or update Aurora by itself: the aurora/
# submodule must already be present (git clone --recurse-submodules, or
# `git submodule update --init aurora`). By default it builds against
# the pinned submodule commit, so rebuilds are reproducible. With
# UPDATE_AURORA=1 it fetches and checks out origin/main in the submodule
# working tree before building (the gitlink change stays uncommitted
# until you review and commit it).
set -euo pipefail

cd "$(dirname "$0")"

if [ ! -f aurora/Cargo.toml ]; then
    echo "error: aurora/ submodule not found - run: git submodule update --init aurora" >&2
    exit 1
fi

if [ "${UPDATE_AURORA:-0}" = "1" ]; then
    echo "Updating aurora submodule to latest origin/main..."
    git -C aurora fetch origin
    git -C aurora checkout origin/main
fi

if [ -f "$HOME/.cargo/env" ]; then
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
else
    export PATH="$HOME/.cargo/bin:$PATH"
fi

cargo build --release
cargo build --release --manifest-path aurora/Cargo.toml -p steamhost

dest="${VAPOR_INSTALL_DIR:-$HOME/.local/share/esgo/bin}"
mkdir -p "$dest"

# Rename-over instead of cp-over: safe even while a vapor process is running
# (cp onto a running executable fails with ETXTBSY; rename does not).
cp target/release/vapor "$dest/vapor.new"
chmod +x "$dest/vapor.new"
mv "$dest/vapor.new" "$dest/vapor"

cp aurora/target/release/steamhost "$dest/steamhost.new"
chmod +x "$dest/steamhost.new"
mv "$dest/steamhost.new" "$dest/steamhost"

echo "Installed vapor + steamhost to $dest"
echo "  $("$dest/vapor" --version)"
echo "Smoke test: $dest/vapor --help"
