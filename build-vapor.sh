#!/usr/bin/env bash
# Download/update the Aurora engine, build vapor + the steamhost
# helper, and install both into the ESGO bin dir.
#
# Usage:
#   ./build-vapor.sh                            # download if missing, update to latest aurora main, build
#   NO_UPDATE_AURORA=1 ./build-vapor.sh         # build against the pinned submodule commit as-is
#   VAPOR_INSTALL_DIR=/some/dir ./build-vapor.sh
#
# Default flow: if the aurora/ submodule is missing it is downloaded
# (`git submodule update --init`); then it is fetched and checked out
# at origin/main so vapor always builds against the latest engine.
# The resulting gitlink change stays uncommitted until you review and
# commit it. NO_UPDATE_AURORA=1 skips the update step (reproducible
# pinned builds, e.g. for releases).
set -euo pipefail

cd "$(dirname "$0")"

if [ ! -f aurora/Cargo.toml ]; then
    echo "aurora/ submodule missing - downloading..."
    git submodule update --init aurora
fi

if [ "${NO_UPDATE_AURORA:-0}" != "1" ]; then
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
