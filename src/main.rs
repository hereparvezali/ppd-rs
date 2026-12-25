mod cli;
mod config;
mod dbus_service;
mod hardware;
mod log;
mod monitor;
mod polkit;
mod profile;

use crate::cli::{ClientCommand, run_client};
use crate::config::{Config, DEFAULT_LOG_PATH};
use crate::dbus_service::{
    Controller, MODERN_BUS_NAME, MODERN_OBJECT_PATH, ModernPowerProfiles, watch_dbus_events,
};
use crate::hardware::HardwareBackend;
use crate::monitor::{PosixSignal, SignalMonitor, SysfsEvent, SysfsMonitor};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use zbus::conn::Builder as ConnBuilder;

struct CliOptions {
    debug: bool,
    log_file: Option<PathBuf>,
    config_file: Option<PathBuf>,
    sysfs_root: Option<PathBuf>,
    state_file: Option<PathBuf>,
    no_polkit: bool,
    use_session_bus: bool,
    command: Mode,
}

enum Mode {
    Daemon,
    Client(ClientCommand),
}

fn print_help() {
    println!(
        "\
ppd-rs {} - Lightweight Rust replacement for tuned-ppd & power-profiles-daemon

USAGE:
  ppd-rs [OPTIONS] [COMMAND]

DAEMON OPTIONS (compatible with tuned-ppd flags):
  -D, --debug                 Enable debug logging
  -l, --log [FILE]            Log to file (default if omitted: {})
  -c, --config <FILE>         Configuration file (default: /etc/ppd-rs.conf)
      --state-file <FILE>     State persistence file (default: /var/lib/ppd-rs/state)
      --sysfs-root <DIR>      Override /sys path (for testing)
      --no-polkit             Disable Polkit authorization checks
      --session               Use D-Bus session bus instead of system bus (for testing)
  -h, --help                  Print this help message
  -V, --version               Print version

COMMANDS (defaults to running the daemon when omitted):
  daemon                      Run the PowerProfiles D-Bus system daemon
  list | status               List available power profiles, drivers, and active holds
  get                         Print the currently active power profile
  set <PROFILE>               Set active profile (power-saver | balanced | performance)
  toggle                      Cycle to the next power profile (great for Waybar/Noctalia/WM binds)
  launch [OPTS] [--] CMD...   Hold performance/power-saver profile while running CMD
  battery-aware <on|off>      Enable or disable automatic battery-aware tuning",
        env!("CARGO_PKG_VERSION"),
        DEFAULT_LOG_PATH
    );
}

fn parse_args() -> Result<Option<CliOptions>, String> {
    let mut raw_args = std::env::args();
    let argv0 = raw_args.next().unwrap_or_default();
    let invoked_as_ctl = Path::new(&argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name == "powerprofilesctl");

    let mut args = raw_args.peekable();
    let mut opts = CliOptions {
        debug: false,
        log_file: None,
        config_file: None,
        sysfs_root: None,
        state_file: None,
        no_polkit: false,
        use_session_bus: false,
        command: if invoked_as_ctl {
            Mode::Client(ClientCommand::List)
        } else {
            Mode::Daemon
        },
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("ppd-rs {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-D" | "--debug" => opts.debug = true,
            "-l" | "--log" => {
                if let Some(next) = args.peek()
                    && !next.starts_with('-')
                    && !is_subcommand(next)
                {
                    opts.log_file = Some(PathBuf::from(args.next().unwrap()));
                } else {
                    opts.log_file = Some(PathBuf::from(DEFAULT_LOG_PATH));
                }
            }
            "-c" | "--config" => {
                let val = args
                    .next()
                    .ok_or_else(|| "Missing path after --config".to_string())?;
                opts.config_file = Some(PathBuf::from(val));
            }
            "--state-file" => {
                let val = args
                    .next()
                    .ok_or_else(|| "Missing path after --state-file".to_string())?;
                opts.state_file = Some(PathBuf::from(val));
            }
            "--sysfs-root" => {
                let val = args
                    .next()
                    .ok_or_else(|| "Missing directory after --sysfs-root".to_string())?;
                opts.sysfs_root = Some(PathBuf::from(val));
            }
            "--no-polkit" => opts.no_polkit = true,
            "--session" => opts.use_session_bus = true,
            "daemon" => opts.command = Mode::Daemon,
            "get" => opts.command = Mode::Client(ClientCommand::Get),
            "list" | "status" => opts.command = Mode::Client(ClientCommand::List),
            "toggle" => opts.command = Mode::Client(ClientCommand::Toggle),
            "version" => opts.command = Mode::Client(ClientCommand::Version),
            "set" => {
                let profile = args
                    .next()
                    .ok_or_else(|| "Usage: ppd-rs set <power-saver|balanced|performance>".to_string())?;
                opts.command = Mode::Client(ClientCommand::Set(profile));
            }
            "battery-aware" | "configure-battery-aware" => {
                let raw = args.next().unwrap_or_else(|| "on".to_string());
                let enable = match raw.as_str() {
                    "on" | "true" | "1" | "--enable" | "enable" => true,
                    "off" | "false" | "0" | "--disable" | "disable" => false,
                    other => {
                        return Err(format!(
                            "Invalid battery-aware value '{other}' (expected on/off)"
                        ));
                    }
                };
                opts.command = Mode::Client(ClientCommand::ConfigureBatteryAware(enable));
            }
            "launch" => {
                let mut profile = "performance".to_string();
                let mut reason = "Launched via CLI".to_string();
                let mut app_id = "ppd-rs".to_string();
                let mut cmd_vec = Vec::new();
                while let Some(tok) = args.next() {
                    match tok.as_str() {
                        "-p" | "--profile" => {
                            profile = args
                                .next()
                                .ok_or_else(|| "Missing profile after -p/--profile".to_string())?;
                        }
                        "-r" | "--reason" => {
                            reason = args
                                .next()
                                .ok_or_else(|| "Missing reason after -r/--reason".to_string())?;
                        }
                        "-i" | "--appid" => {
                            app_id = args
                                .next()
                                .ok_or_else(|| "Missing appid after -i/--appid".to_string())?;
                        }
                        "--" => {
                            cmd_vec.extend(args);
                            break;
                        }
                        _ if tok.starts_with('-') => {
                            return Err(format!("Unknown launch option '{tok}'"));
                        }
                        first => {
                            cmd_vec.push(first.to_string());
                            cmd_vec.extend(args);
                            break;
                        }
                    }
                }
                opts.command = Mode::Client(ClientCommand::Launch {
                    profile,
                    reason,
                    app_id,
                    command: cmd_vec,
                });
                break;
            }
            other => {
                return Err(format!("Unknown argument '{other}' (run with --help)"));
            }
        }
    }

    Ok(Some(opts))
}

fn is_subcommand(s: &str) -> bool {
    matches!(
        s,
        "daemon"
            | "get"
            | "set"
            | "toggle"
            | "list"
            | "status"
            | "version"
            | "launch"
            | "battery-aware"
            | "configure-battery-aware"
    )
}

fn main() -> ExitCode {
    let opts = match parse_args() {
        Ok(Some(o)) => o,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    match opts.command {
        Mode::Client(cmd) => {
            if let Err(e) = zbus::block_on(run_client(cmd, opts.use_session_bus)) {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Mode::Daemon => {
            if !opts.use_session_bus
                && opts.sysfs_root.is_none()
                && unsafe { libc::geteuid() } != 0
            {
                eprintln!("Superuser permissions are required to run the daemon.");
                return ExitCode::FAILURE;
            }

            if let Err(e) = log::init(opts.debug, opts.log_file.as_deref()) {
                eprintln!("Failed to initialize logger: {e}");
                return ExitCode::FAILURE;
            }

            // Install signalfd mask before any background socket tasks are spawned
            let sig_monitor = match SignalMonitor::new() {
                Ok(m) => m,
                Err(e) => {
                    error!("Failed to initialize signal handler: {e}");
                    return ExitCode::FAILURE;
                }
            };

            if let Err(e) = zbus::block_on(run_daemon(opts, sig_monitor)) {
                error!("{e}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
    }
}

async fn run_daemon(opts: CliOptions, sig_monitor: SignalMonitor) -> Result<(), String> {
    let mut cfg = Config::load(opts.config_file.as_deref())?;
    if opts.no_polkit || opts.use_session_bus {
        cfg.polkit = false;
    }
    if let Some(sf) = opts.state_file {
        cfg.state_file = sf;
    }

    let hw = match &opts.sysfs_root {
        Some(root) => HardwareBackend::detect_at(root),
        None => HardwareBackend::detect(),
    };

    let pp_watch_path = if cfg.sysfs_acpi_monitor {
        hw.primary_platform_profile_path().map(Path::to_path_buf)
    } else {
        None
    };
    let mut degraded_paths: Vec<PathBuf> = Vec::new();
    if let Some(p) = hw.no_turbo_path() {
        degraded_paths.push(p.to_path_buf());
    }
    if let Some(p) = hw.lap_mode_path() {
        degraded_paths.push(p.to_path_buf());
    }
    let degraded_refs: Vec<&Path> = degraded_paths.iter().map(PathBuf::as_path).collect();
    let mut sysfs_monitor = SysfsMonitor::new(pp_watch_path.as_deref(), &degraded_refs)
        .unwrap_or_else(|e| {
            warn!("Could not initialize sysfs inotify monitor: {e}");
            None
        });

    let ctrl = Arc::new(Controller::new(cfg, opts.config_file, hw));

    let modern_iface = ModernPowerProfiles {
        ctrl: Arc::clone(&ctrl),
    };

    let builder = if opts.use_session_bus {
        ConnBuilder::session()
    } else {
        ConnBuilder::system()
    }
    .map_err(|e| format!("Failed to create D-Bus builder: {e}"))?;

    let conn = builder
        .serve_at(MODERN_OBJECT_PATH, modern_iface)
        .map_err(|e| format!("Failed to register {MODERN_OBJECT_PATH}: {e}"))?
        .name(MODERN_BUS_NAME)
        .map_err(|e| format!("Failed to request name {MODERN_BUS_NAME}: {e}"))?
        .build()
        .await
        .map_err(|e| format!("Failed to start D-Bus service: {e}"))?;

    info!(
        "ppd-rs {} serving {}",
        env!("CARGO_PKG_VERSION"),
        MODERN_BUS_NAME
    );

    // Run all event loops concurrently on the single main thread (zero extra threads!)
    let dbus_watcher = watch_dbus_events(conn.clone(), Arc::clone(&ctrl));

    let sysfs_loop = async {
        if let Some(mon) = &mut sysfs_monitor {
            loop {
                match mon.next_events().await {
                    Ok(events) => {
                        for ev in events {
                            match ev {
                                SysfsEvent::PlatformProfileChanged => {
                                    ctrl.handle_platform_hotkey(&conn).await;
                                }
                                SysfsEvent::PerformanceDegradedChanged => {
                                    ctrl.handle_degraded_check(&conn).await;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Sysfs monitor stopped: {e}");
                        break;
                    }
                }
            }
        }
        futures_lite::future::pending::<()>().await;
    };

    let signal_loop = async {
        loop {
            match sig_monitor.next_signal().await {
                Ok(PosixSignal::Reload) => {
                    ctrl.reload_config(&conn).await;
                }
                Ok(PosixSignal::Terminate) => {
                    info!("Received termination signal, shutting down cleanly.");
                    break;
                }
                Err(e) => {
                    warn!("Signal monitor error: {e}");
                    break;
                }
            }
        }
    };

    futures_lite::future::or(
        signal_loop,
        async {
            futures_lite::future::or(dbus_watcher, sysfs_loop).await;
        },
    )
    .await;

    Ok(())
}
