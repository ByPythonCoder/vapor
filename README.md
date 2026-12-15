# Vapor

A legendary-style command-line front end for the [Aurora](https://github.com/mollie2999/Aurora)
Steam engine: login (password/Steam Guard or QR), library listing,
install/update, verify, uninstall, cloud saves, achievements,
workshop, friends, and game launching — with `--json` output for
launchers such as [ESGO](https://github.com/ByPythonCoder/ESGO-Launcher).

Vapor is a thin CLI over Aurora's `client` engine crates. It does not
fork the engine: the crates come from the pinned `aurora/` submodule
(mollie2999/Aurora) via path dependencies.

## Build

```sh
git clone --recurse-submodules https://github.com/ByPythonCoder/vapor.git
cd vapor
cargo build --release
./target/release/vapor --help
```

To install into ESGO's tool bin dir (vapor + the `steamhost` helper it
launches games through):

```sh
./build-vapor.sh   # downloads/updates the aurora submodule to latest main,
                   # builds vapor + steamhost, installs to
                   # ~/.local/share/esgo/bin (VAPOR_INSTALL_DIR overrides;
                   # NO_UPDATE_AURORA=1 builds the pinned submodule as-is)
```

`steamhost` must sit **next to** the vapor binary: it is Aurora's
helper that runs Valve's own Steam engine headlessly for DRM games.
It loads the engine (`linux64/steamclient.so`) from your existing
Steam installation, so Steam still needs to be installed on Linux.

## Updating the Aurora engine

```sh
git -C aurora fetch
git -C aurora checkout <tag-or-sha>   # e.g. v1.0.0-rc8
cargo build --release                  # fix any API breaks in src/main.rs
git add aurora && git commit -m "Bump aurora submodule to <version>"
```

## Releases

Tagging `v*` (or running the Release workflow manually) builds
`vapor-linux-x86_64` and `steamhost-linux-x86_64` assets and publishes
them on GitHub Releases — ESGO's `update-tools vapor steamhost`
downloads exactly those.

## Sign-in

Vapor shares saved sign-ins with the Aurora GUI (OS credential store,
0600 fallback file headlessly): logging in with either signs in both.
Passwords are never stored; only the refresh token is.

Run `vapor --help` for the full command list, or see Aurora's
`docs/CLI.md` for the command reference this CLI was modelled on.
