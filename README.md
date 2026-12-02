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

Build and install manually:
```sh
cargo build --release
sudo install -m755 target/release/thumbnail-purge-daemon /usr/bin/
```

Or build a Debian package:
```sh
cargo deb --no-build
sudo dpkg -i target/debian/*.deb
```

The service is enabled for all users on install. Users may need to log out and back in for it to start. The manual install only copies the binary; the user service is included in the Debian package.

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
