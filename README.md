# thumbnail-purge-daemon

`thumbnail-purge-daemon` is a Rust daemon that automatically removes thumbnails from GNOME when the original files are deleted. It keeps your thumbnail cache clean and saves disk space, helping privacy too.

## Features
- Watches the thumbnail cache and original parent directories with inotify for immediate cleanup.
- Periodically reconciles the cache as a fallback (for overflow, watch-limit or missed-event cases); unchanged thumbnails are checked by metadata and not opened again.
- Removes thumbnails whose original file no longer exists, based on the `Thumb::URI` PNG metadata.
- Runs in the background as a per-user daemon and enforces a single instance per user.
- Handles `normal`, `large`, `x-large`, `xx-large` and failed thumbnails.
- Respects `XDG_CACHE_HOME`.

## Installation

### From a GitHub release (.deb)

Download the `.deb` for your architecture from the
[Releases page](https://github.com/cypherbits/thumbnail-purge-daemon/releases),
then install it with `apt` so dependencies are resolved:

```sh
# Run this in the directory containing the downloaded .deb.
DEB=$(ls -t thumbnail-purge-daemon_*.deb | head -1)
sudo apt install "./$DEB"

systemctl --user daemon-reload
systemctl --user start thumbnail-purge-daemon.service
```

The service is enabled globally on first install. Upgrades preserve whether
you enabled or disabled it. If the service does not start in the current
session, start it explicitly as shown above or log out and back in.

### From source

```sh
cargo build --release --locked
sudo install -m755 target/release/thumbnail-purge-daemon /usr/bin/
```

The manual install only copies the binary; it does not install the systemd
user service.

### Build a .deb from source

```sh
cargo install cargo-deb --version 3.8.0 --locked
cargo build --release --locked
cargo deb --no-build

DEB=$(ls -t target/debian/thumbnail-purge-daemon_*.deb | head -1)
sudo apt install "./$DEB"

systemctl --user daemon-reload
systemctl --user start thumbnail-purge-daemon.service
```

## Usage

Run once:
```sh
thumbnail-purge-daemon --once
```

Run as a daemon:
```sh
thumbnail-purge-daemon --purge-on-start --interval 900
```

The periodic sweep always removes orphans; `--purge-on-start` only controls the immediate startup pass.

Dry run:
```sh
thumbnail-purge-daemon --dry-run --once
```

Logs go to stderr at `info` level by default. Use `RUST_LOG=debug` for more detail.

The running daemon remembers the mounts it has seen. If a mount disappears,
it treats originals under it as temporarily unavailable instead of deleted.
A one-shot `--once` run has no mount history and only applies the
removable-media guard.

## Service management

```sh
systemctl --user status thumbnail-purge-daemon.service
systemctl --user start thumbnail-purge-daemon.service
systemctl --user stop thumbnail-purge-daemon.service
systemctl --user restart thumbnail-purge-daemon.service

# Follow the service log
journalctl --user -u thumbnail-purge-daemon.service -f
```

## Upgrade

Install the new `.deb` and restart the user service:

```sh
# Run this in the directory containing the new .deb.
DEB=$(ls -t thumbnail-purge-daemon_*.deb | head -1)
sudo apt install "./$DEB"

systemctl --user daemon-reload
systemctl --user restart thumbnail-purge-daemon.service
```

An upgrade replaces the binary but does not restart a service that is already
running. Restart it manually so the new version is used. This is especially
important when upgrading from versions before **v0.4.2**, which have a known
inotify CPU loop.

## Uninstall

Stop the service before removing the package. Removing the package only
disables future starts; it does not stop a process that is already running.

```sh
systemctl --user stop thumbnail-purge-daemon.service
systemctl --user disable thumbnail-purge-daemon.service 2>/dev/null || true
sudo systemctl --global disable thumbnail-purge-daemon.service

sudo apt purge thumbnail-purge-daemon
sudo apt autoremove

systemctl --user daemon-reload
systemctl --user reset-failed thumbnail-purge-daemon.service 2>/dev/null || true
```

For a manual installation (binary only), remove the binary yourself:

```sh
sudo rm -f /usr/bin/thumbnail-purge-daemon
```

The package does not delete the GNOME thumbnail cache. If you also want to
remove the generated thumbnails:

```sh
rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/thumbnails"
```

Verify that the package and binary are gone:

```sh
dpkg -l | grep thumbnail-purge
command -v thumbnail-purge-daemon
```

## Options
- `--purge-on-start`: purge orphan thumbnails at startup
- `--no-purge-on-start`: do not purge at startup
- `--once`: run one sweep and exit
- `--dry-run`: log actions without deleting
- `--interval <secs>`: sweep interval (0 uses a 1-hour fallback)
- `--cache-dir <path>`: override thumbnail cache root
- `--no-watch`: disable inotify watches (periodic sweep only)

## Requirements
- Rust 1.91 or newer (toolchain pinned to 1.91.1 in `rust-toolchain.toml`)
- Linux with GNOME

When running as a systemd user service, `XDG_CACHE_HOME` must be set in the user manager environment (for example with `systemctl --user set-environment`); variables exported only in a shell profile are not inherited.

## Contributing
Contributions are welcome! Please open an issue or pull request for suggestions or improvements.

## License
This project is licensed under the MIT License.
