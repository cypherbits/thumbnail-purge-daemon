# thumbnail-purge-daemon

`thumbnail-purge-daemon` is a Rust daemon that automatically removes thumbnails from GNOME when the original files are deleted. It keeps your thumbnail cache clean and saves disk space, helping privacy too.

## Features
- Periodically scans the GNOME thumbnail cache.
- Removes thumbnails whose original file no longer exists, based on the `Thumb::URI` PNG metadata.
- Runs in the background as a per-user daemon.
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

The service is enabled for all users on install. Users may need to log out and back in for it to start.

## Usage

Run once:
```sh
thumbnail-purge-daemon --once
```

Run as a daemon:
```sh
thumbnail-purge-daemon --purge-on-start --interval 60
```

Dry run:
```sh
thumbnail-purge-daemon --dry-run --once
```

## Options
- `--purge-on-start`: purge orphan thumbnails at startup
- `--no-purge-on-start`: do not purge at startup
- `--once`: run one sweep and exit
- `--dry-run`: log actions without deleting
- `--interval <secs>`: sweep interval (0 disables periodic sweep)
- `--cache-dir <path>`: override thumbnail cache root

## Requirements
- Rust 1.91 o superior (toolchain fijado en 1.91.1 mediante `rust-toolchain.toml`)
- Linux with GNOME

## Contributing
Contributions are welcome! Please open an issue or pull request for suggestions or improvements.

## License
This project is licensed under the MIT License.