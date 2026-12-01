use anyhow::Result;
use log::{info, warn};
use std::env;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use thumbnail_purge_daemon::{self as tpd, Config};

struct Args {
    purge_on_start: bool,
    dry_run: bool,
    once: bool,
    interval: u64,
    cache_dir: Option<PathBuf>,
}

fn parse_args() -> Args {
    let mut args = Args {
        purge_on_start: false,
        dry_run: false,
        once: false,
        interval: 60,
        cache_dir: None,
    };
    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--purge-on-start" => args.purge_on_start = true,
            "--no-purge-on-start" => args.purge_on_start = false,
            "--dry-run" => args.dry_run = true,
            "--once" => args.once = true,
            "--interval" => {
                if let Some(v) = iter.next() {
                    args.interval = v.parse().unwrap_or(60);
                }
            }
            "--cache-dir" => {
                if let Some(v) = iter.next() {
                    args.cache_dir = Some(PathBuf::from(v));
                }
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
         --interval <secs>    Sweep interval (0 disables periodic sweep)\n\
         --cache-dir <path>   Override thumbnail cache root\n\
         -h, --help           Show this help"
    );
}

fn main() -> Result<()> {
    env_logger::init();

    let args = parse_args();

    let mut cfg = Config::from_env()?;
    if let Some(cd) = args.cache_dir {
        cfg.cache_dir = cd;
    }
    cfg.dry_run = args.dry_run;

    if args.purge_on_start || args.once {
        match tpd::sweep_once(&cfg, args.dry_run) {
            Ok(n) => info!("Initial sweep removed {} thumbnails", n),
            Err(e) => warn!("Initial sweep error: {}", e),
        }
    }

    if args.once {
        return Ok(());
    }

    // Periodic sweep loop
    if args.interval == 0 {
        // No periodic sweep, just wait forever
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    }

    loop {
        thread::sleep(Duration::from_secs(args.interval));
        match tpd::sweep_once(&cfg, args.dry_run) {
            Ok(n) if n > 0 => info!("Sweep removed {} thumbnails", n),
            Ok(_) => {}
            Err(e) => warn!("Sweep error: {}", e),
        }
    }
}