use anyhow::Result;
use log::{info, warn};
use std::env;
use std::path::PathBuf;
use thumbnail_purge_daemon::{self as tpd, Config, Daemon};

struct Args {
    purge_on_start: bool,
    dry_run: bool,
    once: bool,
    interval: u64,
    cache_dir: Option<PathBuf>,
    no_watch: bool,
}

const MAX_INTERVAL_SECONDS: u64 = 31_536_000; // one year

fn arg_error(message: &str) -> ! {
    eprintln!("Error: {message}");
    print_help();
    std::process::exit(2);
}

fn parse_args() -> Args {
    let mut args = Args {
        purge_on_start: false,
        dry_run: false,
        once: false,
        interval: 900,
        cache_dir: None,
        no_watch: false,
    };
    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--purge-on-start" => args.purge_on_start = true,
            "--no-purge-on-start" => args.purge_on_start = false,
            "--dry-run" => args.dry_run = true,
            "--once" => args.once = true,
            "--no-watch" => args.no_watch = true,
            "--interval" => {
                let value = iter
                    .next()
                    .unwrap_or_else(|| arg_error("--interval requires a value"));
                args.interval = value
                    .parse()
                    .unwrap_or_else(|_| arg_error(&format!("invalid --interval value: {value}")));
                if args.interval > MAX_INTERVAL_SECONDS {
                    arg_error("--interval is too large (maximum one year)");
                }
            }
            "--cache-dir" => {
                let value = iter
                    .next()
                    .unwrap_or_else(|| arg_error("--cache-dir requires a value"));
                if value.is_empty() {
                    arg_error("--cache-dir cannot be empty");
                }
                args.cache_dir = Some(PathBuf::from(value));
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            _ => {
                eprintln!("Unknown argument: {}", arg);
                print_help();
                std::process::exit(2);
            }
        }
    }
    args
}

fn print_help() {
    println!(
        "thumbnail-purge-daemon [OPTIONS]\n\
         \n\
         Options:\n\
         --purge-on-start     Purge orphan thumbnails at startup\n\
         --no-purge-on-start  Do not purge at startup\n\
         --once               Run one sweep and exit\n\
         --dry-run            Log actions without deleting\n\
         --interval <secs>    Sweep interval (0 uses a 3600s fallback)\n\
         --cache-dir <path>   Override thumbnail cache root\n\
         --no-watch           Disable inotify watches (sweep only)\n\
         -h, --help           Show this help"
    );
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args = parse_args();

    let mut cfg = Config::from_env()?;
    if let Some(cd) = args.cache_dir {
        cfg.cache_dir = std::path::absolute(&cd)?;
    }

    if args.once {
        let removed = tpd::sweep_once(&cfg, args.dry_run)?;
        if args.dry_run {
            info!("Would remove {} thumbnail(s)", removed);
        } else {
            info!("Sweep removed {} thumbnail(s)", removed);
        }
        return Ok(());
    }

    // Only one long-running daemon per user. Exit successfully on a duplicate
    // so systemd's Restart=on-failure does not loop.
    let _instance_lock = match tpd::lock::InstanceLock::acquire()? {
        Some(lock) => lock,
        None => {
            warn!("another thumbnail-purge-daemon instance is already running");
            return Ok(());
        }
    };

    // If no-watch, fall back to a stateful sweep loop.
    if args.no_watch {
        let interval = tpd::effective_interval(args.interval);
        info!(
            "Thumbnail purge daemon running (sweep only, interval {}s)",
            interval
        );
        let mut session = tpd::SweepSession::new();
        if args.purge_on_start {
            match session.run(&cfg, args.dry_run) {
                Ok(n) if args.dry_run => info!("Would remove {} thumbnail(s) at startup", n),
                Ok(n) => info!("Initial sweep removed {} thumbnail(s)", n),
                Err(e) => warn!("Initial sweep error: {}", e),
            }
        }
        loop {
            std::thread::sleep(std::time::Duration::from_secs(interval));
            match session.run(&cfg, args.dry_run) {
                Ok(n) if n > 0 && args.dry_run => info!("Would remove {} thumbnail(s)", n),
                Ok(n) if n > 0 => info!("Sweep removed {} thumbnail(s)", n),
                Ok(_) => {}
                Err(e) => warn!("Sweep error: {}", e),
            }
        }
    }

    let mut daemon = Daemon::new(cfg, args.purge_on_start, args.dry_run, args.interval);
    daemon.run()?;
    Ok(())
}
