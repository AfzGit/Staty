#[cfg(target_os = "linux")]
mod collector;
#[cfg(not(target_os = "linux"))]
#[path = "collector_cross.rs"]
mod collector;
mod model;
mod server;
mod tui;
mod win_cpu;
mod win_sensors;

use std::env;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::model::Snapshot;

const DEFAULT_BIND: &str = "0.0.0.0:8080";
const DEFAULT_HOST_ROOT: &str = "/";
const DEFAULT_INTERVAL_MS: u64 = 1000;
const MIN_INTERVAL_MS: u64 = 250;
const MAX_INTERVAL_MS: u64 = 60_000;

const HELP: &str = "\
STATY - hospital-grade PC vitals monitor

USAGE:
    staty [OPTIONS]

OPTIONS:
    --web                  Serve the browser dashboard (default when no mode flag is given)
    --tui                  Run the terminal bedside monitor
    --bind <ADDR>          Web listen address [env: STATY_BIND] [default: 0.0.0.0:8080]
    --host-root <PATH>     Linux/Docker host root containing /proc, /sys and mounts
                           (ignored by the macOS/Windows collector)
                           [env: STATY_HOST_ROOT] [default: /]
    --interval-ms <MS>     Sampling interval in milliseconds, 250..60000
                           [env: STATY_INTERVAL_MS] [default: 1000]
    -h, --help             Print help
    -V, --version          Print version

MODES:
    staty                  Browser dashboard only
    staty --tui            Terminal monitor only
    staty --web --tui      Both at once (q or Esc quits the terminal monitor)
";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    web: bool,
    tui: bool,
    bind: String,
    host_root: PathBuf,
    interval_ms: u64,
}

#[derive(Debug)]
enum Cli {
    Run(Config),
    Help,
    Version,
}

#[derive(Debug, Default)]
struct EnvDefaults {
    bind: Option<String>,
    host_root: Option<String>,
    interval_ms: Option<String>,
}

fn env_defaults() -> EnvDefaults {
    EnvDefaults {
        bind: env::var("STATY_BIND").ok(),
        host_root: env::var("STATY_HOST_ROOT").ok(),
        interval_ms: env::var("STATY_INTERVAL_MS").ok(),
    }
}

fn parse_args<I>(args: I) -> Result<Cli, String>
where
    I: IntoIterator<Item = String>,
{
    parse_args_from(args, &env_defaults())
}

fn take_value<I>(flag: &str, inline: Option<String>, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    let value = match inline {
        Some(v) => v,
        None => iter
            .next()
            .ok_or_else(|| format!("{flag} requires a value"))?,
    };
    if value.is_empty() || value.starts_with('-') {
        return Err(format!("{flag} requires a value"));
    }
    Ok(value)
}

fn parse_args_from<I>(args: I, env_defaults: &EnvDefaults) -> Result<Cli, String>
where
    I: IntoIterator<Item = String>,
{
    let mut web = false;
    let mut tui = false;
    let mut bind: Option<String> = None;
    let mut host_root: Option<String> = None;
    let mut interval: Option<String> = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            return Ok(Cli::Help);
        }
        if arg == "-V" || arg == "--version" {
            return Ok(Cli::Version);
        }

        let (flag, inline) = if arg.starts_with("--") {
            match arg.split_once('=') {
                Some((f, v)) => (f.to_string(), Some(v.to_string())),
                None => (arg.clone(), None),
            }
        } else {
            (arg.clone(), None)
        };

        match flag.as_str() {
            "--web" => {
                if inline.is_some() {
                    return Err("--web does not take a value".to_string());
                }
                web = true;
            }
            "--tui" => {
                if inline.is_some() {
                    return Err("--tui does not take a value".to_string());
                }
                tui = true;
            }
            "--bind" => bind = Some(take_value("--bind", inline, &mut iter)?),
            "--host-root" => host_root = Some(take_value("--host-root", inline, &mut iter)?),
            "--interval-ms" => {
                interval = Some(take_value("--interval-ms", inline, &mut iter)?)
            }
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }

    let bind = bind
        .or_else(|| env_defaults.bind.clone())
        .unwrap_or_else(|| DEFAULT_BIND.to_string());
    if bind.trim().is_empty() {
        return Err("bind address must not be empty".to_string());
    }

    let host_root = host_root
        .or_else(|| env_defaults.host_root.clone())
        .unwrap_or_else(|| DEFAULT_HOST_ROOT.to_string());
    if host_root.trim().is_empty() {
        return Err("host root must not be empty".to_string());
    }

    let interval_raw = interval.or_else(|| env_defaults.interval_ms.clone());
    let interval_ms = match interval_raw {
        Some(raw) => raw
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid interval-ms '{raw}': expected an integer"))?,
        None => DEFAULT_INTERVAL_MS,
    };
    if !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&interval_ms) {
        return Err(format!(
            "interval-ms must be between {MIN_INTERVAL_MS} and {MAX_INTERVAL_MS} (got {interval_ms})"
        ));
    }

    // No explicit mode flag means browser dashboard only.
    if !web && !tui {
        web = true;
    }

    Ok(Cli::Run(Config {
        web,
        tui,
        bind,
        host_root: PathBuf::from(host_root),
        interval_ms,
    }))
}

fn publish(shared: &Arc<RwLock<Snapshot>>, snapshot: Snapshot) {
    match shared.write() {
        Ok(mut guard) => *guard = snapshot,
        Err(poisoned) => *poisoned.into_inner() = snapshot,
    }
}

/// Fast preflight so a missing host root fails before binding a server or
/// entering the TUI. The full collector baseline runs in the sampler thread.
#[cfg(target_os = "linux")]
fn preflight_host_root(host_root: &std::path::Path) -> Result<(), String> {
    let meta = std::fs::metadata(host_root)
        .map_err(|err| format!("cannot access host root '{}': {err}", host_root.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "host root '{}' is not a directory",
            host_root.display()
        ));
    }
    Ok(())
}

fn spawn_sampler(
    shared: Arc<RwLock<Snapshot>>,
    host_root: PathBuf,
    interval: Duration,
    interval_ms: u64,
) {
    thread::spawn(move || {
        let mut collector = match collector::Collector::new(&host_root) {
            Ok(collector) => collector,
            Err(err) => {
                eprintln!("staty: {err}");
                std::process::exit(1);
            }
        };
        // Take a short first delta (~250 ms, also enough for sysinfo's minimum
        // CPU update interval on macOS/Windows) so the dashboard/TUI gets live
        // data almost immediately, then settle into the configured cadence.
        let warmup = interval.min(Duration::from_millis(250));
        let baseline = Instant::now();
        thread::sleep(warmup);
        let mut snapshot = collector.collect(baseline.elapsed());
        snapshot.interval_ms = interval_ms;
        publish(&shared, snapshot);

        let mut last = Instant::now();
        loop {
            let next = last + interval;
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            }
            let now = Instant::now();
            let elapsed = now.duration_since(last);
            last = now;
            let mut snapshot = collector.collect(elapsed);
            snapshot.interval_ms = interval_ms;
            publish(&shared, snapshot);
        }
    });
}

fn run(config: Config) -> Result<(), String> {
    let interval = Duration::from_millis(config.interval_ms);
    #[cfg(target_os = "linux")]
    preflight_host_root(&config.host_root)?;

    // Placeholder snapshot (timestamp 0) lets the server/TUI start instantly;
    // the sampler thread publishes the first real sample after a short warmup.
    let mut initial = Snapshot::default();
    initial.interval_ms = config.interval_ms;
    let shared = Arc::new(RwLock::new(initial));
    spawn_sampler(
        Arc::clone(&shared),
        config.host_root.clone(),
        interval,
        config.interval_ms,
    );

    match (config.web, config.tui) {
        (true, false) => server::serve(&config.bind, Arc::clone(&shared)),
        (false, true) => tui::run(Arc::clone(&shared)),
        (true, true) => {
            let bind = config.bind.clone();
            let web_shared = Arc::clone(&shared);
            // Quiet startup: the TUI owns the terminal while the HTTP server
            // runs in the background, so the server must not write to stderr.
            thread::spawn(move || {
                if let Err(err) = server::serve_with_announce(&bind, web_shared, false) {
                    eprintln!("staty: web server error: {err}");
                }
            });
            tui::run(shared)
        }
        (false, false) => unreachable!("parse_args guarantees at least one mode"),
    }
}

fn main() {
    match parse_args(env::args().skip(1)) {
        Ok(Cli::Help) => print!("{HELP}"),
        Ok(Cli::Version) => println!("staty {}", env!("CARGO_PKG_VERSION")),
        Ok(Cli::Run(config)) => {
            if let Err(err) = run(config) {
                eprintln!("staty: {err}");
                std::process::exit(1);
            }
        }
        Err(err) => {
            eprintln!("staty: {err}");
            eprintln!("Try 'staty --help' for usage.");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn config(cli: Cli) -> Config {
        match cli {
            Cli::Run(cfg) => cfg,
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn default_is_web_only() {
        let cfg = config(parse_args_from(args(&[]), &EnvDefaults::default()).unwrap());
        assert!(cfg.web);
        assert!(!cfg.tui);
        assert_eq!(cfg.bind, DEFAULT_BIND);
        assert_eq!(cfg.host_root, PathBuf::from("/"));
        assert_eq!(cfg.interval_ms, 1000);
    }

    #[test]
    fn tui_flag_selects_terminal_only() {
        let cfg = config(parse_args_from(args(&["--tui"]), &EnvDefaults::default()).unwrap());
        assert!(!cfg.web);
        assert!(cfg.tui);
    }

    #[test]
    fn web_and_tui_combine() {
        let cfg = config(
            parse_args_from(args(&["--web", "--tui"]), &EnvDefaults::default()).unwrap(),
        );
        assert!(cfg.web);
        assert!(cfg.tui);
    }

    #[test]
    fn parses_values_and_equals_form() {
        let cfg = config(
            parse_args_from(
                args(&[
                    "--bind=127.0.0.1:9090",
                    "--host-root",
                    "/host",
                    "--interval-ms",
                    "500",
                ]),
                &EnvDefaults::default(),
            )
            .unwrap(),
        );
        assert_eq!(cfg.bind, "127.0.0.1:9090");
        assert_eq!(cfg.host_root, PathBuf::from("/host"));
        assert_eq!(cfg.interval_ms, 500);
    }

    #[test]
    fn environment_defaults_apply() {
        let env = EnvDefaults {
            bind: Some("127.0.0.1:7777".to_string()),
            host_root: Some("/host".to_string()),
            interval_ms: Some("2000".to_string()),
        };
        let cfg = config(parse_args_from(Vec::new(), &env).unwrap());
        assert_eq!(cfg.bind, "127.0.0.1:7777");
        assert_eq!(cfg.host_root, PathBuf::from("/host"));
        assert_eq!(cfg.interval_ms, 2000);
    }

    #[test]
    fn cli_overrides_environment() {
        let env = EnvDefaults {
            bind: Some("127.0.0.1:7777".to_string()),
            host_root: None,
            interval_ms: Some("2000".to_string()),
        };
        let cfg = config(
            parse_args_from(args(&["--bind", "0.0.0.0:1234", "--interval-ms=750"]), &env)
                .unwrap(),
        );
        assert_eq!(cfg.bind, "0.0.0.0:1234");
        assert_eq!(cfg.interval_ms, 750);
    }

    #[test]
    fn rejects_bad_input() {
        let env = EnvDefaults::default();
        assert!(parse_args_from(args(&["--interval-ms", "10"]), &env).is_err());
        assert!(parse_args_from(args(&["--interval-ms", "abc"]), &env).is_err());
        assert!(parse_args_from(args(&["--bogus"]), &env).is_err());
        assert!(parse_args_from(args(&["--bind"]), &env).is_err());
        assert!(parse_args_from(args(&["--web=1"]), &env).is_err());
    }

    #[test]
    fn help_and_version_short_circuit() {
        let env = EnvDefaults::default();
        assert!(matches!(
            parse_args_from(args(&["--help"]), &env).unwrap(),
            Cli::Help
        ));
        assert!(matches!(
            parse_args_from(args(&["-V"]), &env).unwrap(),
            Cli::Version
        ));
    }
}
