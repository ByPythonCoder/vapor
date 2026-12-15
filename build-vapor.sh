#!/usr/bin/env bash
# Build vapor + the steamhost helper (from the pinned Aurora submodule)
# and install both into the ESGO bin dir.
#
# Usage:
#   ./build-vapor.sh
#   VAPOR_INSTALL_DIR=/some/dir ./build-vapor.sh
set -euo pipefail

cd "$(dirname "$0")"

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
