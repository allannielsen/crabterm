use clap::{Arg, Command, value_parser};
use flexi_logger::{DeferredNow, FileSpec, LevelFilter, Logger, Record, WriteMode};
use log::info;
use std::io::Write;

fn log_format(
    w: &mut dyn std::io::Write,
    now: &mut DeferredNow,
    record: &Record,
) -> std::io::Result<()> {
    let module = record.module_path().unwrap_or("?");
    let module_short = module.strip_prefix("crabterm::").unwrap_or(module);
    let t = now.now();
    let micros = t.timestamp_subsec_micros();
    write!(
        w,
        "{}.{:03}.{:03} {} [{}:{}] {}",
        t.format("%y-%m-%d %H:%M:%S"),
        micros / 1000,
        micros % 1000,
        record.level(),
        module_short,
        record.line().unwrap_or(0),
        record.args()
    )
}

/// Log format for console/stderr output - uses \r\n for raw terminal mode compatibility
fn log_format_console(
    w: &mut dyn std::io::Write,
    now: &mut DeferredNow,
    record: &Record,
) -> std::io::Result<()> {
    let module = record.module_path().unwrap_or("?");
    let module_short = module.strip_prefix("crabterm::").unwrap_or(module);
    let t = now.now();
    let micros = t.timestamp_subsec_micros();
    write!(
        w,
        "{}.{:03}.{:03} {} [{}:{}] {}\r",
        t.format("%y-%m-%d %H:%M:%S"),
        micros / 1000,
        micros % 1000,
        record.level(),
        module_short,
        record.line().unwrap_or(0),
        record.args()
    )
}
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::panic;
use std::path::PathBuf;
use std::time::Duration;

mod announce;
mod hub;
mod io;
mod iofilter;
mod keybind;
mod monitor;
mod term;
mod traits;

use announce::expand_template;
use hub::{IoHub, RwConfig};
use io::{Console, EchoDevice, SerialDevice, TcpDevice, TcpServer};
use monitor::DeviceMonitor;
use traits::{IoInstance, TOKEN_MONITOR_CLIENT_START};

use iofilter::FilterChain;
use keybind::KeybindConfig;
use keybind::config::SettingValue;
use term::disable_raw_mode;

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_SHA"), ")");

macro_rules! raw_print {
    ($($arg:tt)*) => {
        print!("{}", format!($($arg)*));
    };
}

#[derive(Debug, Clone)]
enum DeviceMode {
    Echo(),
    Serial(String),
    Tcp(String),
}

fn parse_device(val: &str) -> Result<DeviceMode, String> {
    if val.starts_with("/dev/") {
        return Ok(DeviceMode::Serial(val.to_string()));
    }

    if val.starts_with("echo") {
        return Ok(DeviceMode::Echo());
    }

    if let Some((host, port_str)) = val.split_once(':')
        && !host.is_empty()
        && !port_str.is_empty()
    {
        return Ok(DeviceMode::Tcp(val.to_string()));
    }

    Err(String::from(
        "Invalid device format. Use /dev/ttyUSB0, hostname:port, echo",
    ))
}

fn main() -> std::io::Result<()> {
    panic::set_hook(Box::new(|info| {
        // Attempt to restore terminal
        let _ = disable_raw_mode();

        // Print panic message with \r\n
        let _ = writeln!(std::io::stderr(), "\nPanic occurred: {}\n", info);
    }));

    // Collect args before parsing for logging
    let args: Vec<String> = std::env::args().collect();

    let dev_help = "Device - /dev/rs232-device|(ip-address|hostname):port|echo";
    let matches = Command::new("crabterm")
        .version(VERSION)
        .author("Allan W. Nielsen")
        .about("A terminal (uart) server and client")
        .arg(
            Arg::new("config")
                .short('c')
                .long("config")
                .value_name("CONFIG_PATH")
                .help("Path to config file (default: ~/.crabterm)")
                .value_parser(clap::value_parser!(PathBuf))
                .num_args(1),
        )
        .arg(
            Arg::new("bind-address")
                .long("bind-address")
                .value_name("ADDR")
                .help("IPv4 or IPv6 address the TCP servers listen on (default: 0.0.0.0)")
                .value_parser(value_parser!(IpAddr)),
        )
        .arg(
            Arg::new("port")
                .short('p')
                .long("port")
                .value_name("PORT")
                .help("TCP port to listen on (alias for --rw-port)")
                .value_parser(value_parser!(u16))
                .conflicts_with("rw-port"),
        )
        .arg(
            Arg::new("rw-port")
                .long("rw-port")
                .value_name("PORT")
                .help("Read-write TCP port (bidirectional). 0 = OS-assigned random port")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("ro-port")
                .long("ro-port")
                .value_name("PORT")
                .help("Read-only TCP port: clients receive a raw mirror of device output; their input is discarded")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("rw-port-file")
                .long("rw-port-file")
                .value_name("PATH")
                .help("Publish the current read-write port (and pid) to this file; rewritten on force-release (SIGUSR1), deleted on shutdown")
                .value_parser(clap::value_parser!(PathBuf))
                .num_args(1),
        )
        .arg(
            Arg::new("ws-port")
                .long("ws-port")
                .value_name("PORT")
                .help("WebSocket port to listen on (alias for --ws-rw-port)")
                .value_parser(value_parser!(u16))
                .conflicts_with("ws-rw-port"),
        )
        .arg(
            Arg::new("ws-rw-port")
                .long("ws-rw-port")
                .value_name("PORT")
                .help("Read-write WebSocket port (binary frames). 0 = OS-assigned random port")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("ws-ro-port")
                .long("ws-ro-port")
                .value_name("PORT")
                .help("Read-only WebSocket port: clients receive device output; their input is discarded")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("ws-rw-port-file")
                .long("ws-rw-port-file")
                .value_name("PATH")
                .help("Publish the current read-write WebSocket port (and pid) to this file; rewritten on force-release (SIGUSR1), deleted on shutdown")
                .value_parser(clap::value_parser!(PathBuf))
                .num_args(1),
        )
        .arg(
            Arg::new("device-monitor-port")
                .long("device-monitor-port")
                .value_name("PORT")
                .help("TCP port for device monitoring")
                .value_parser(value_parser!(u16)),
        )
        .arg(
            Arg::new("device-monitor-template")
                .long("device-monitor-template")
                .value_name("TEMPLATE")
                .help("Template for device monitoring")
                .num_args(1),
        )

        .arg(
            Arg::new("flush-interval")
                .long("flush-interval")
                .value_name("MS")
                .help("Collect device output for up to MS milliseconds before writing it to the clients (0 = write every read)")
                .default_value("10")
                .value_parser(value_parser!(u64)),
        )
        .arg(
            Arg::new("client-queue-limit")
                .long("client-queue-limit")
                .value_name("BYTES")
                .help("Output a TCP client may have queued before it is disconnected as too slow")
                .default_value("1048576")
                .value_parser(value_parser!(usize)),
        )
        .arg(
            Arg::new("baudrate")
                .short('b')
                .long("baudrate")
                .value_name("BAUDRATE")
                .help("Baudrate")
                .default_value("115200")
                .value_parser(value_parser!(u32)),
        )
        .arg(
            Arg::new("headless")
                .long("headless")
                .help("Headless/daemon mode - IO not printed locally (only useful along with -p)")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("devicepos")
                .index(1)
                .value_name("DEVICE")
                .conflicts_with("device")
                .help(dev_help)
                .value_parser(parse_device)
                .num_args(1),
        )
        .arg(
            Arg::new("device")
                .short('d')
                .long("device")
                .value_name("DEVICE")
                .help(dev_help)
                .value_parser(parse_device)
                .num_args(1),
        )
        .arg(
            Arg::new("log-file")
                .short('l')
                .long("log-file")
                .value_name("LOG_PATH")
                .help("Enable logging and write logs to the specified file")
                .value_parser(clap::value_parser!(PathBuf))
                .num_args(1),
        )
        .arg(
            Arg::new("log-level")
                .short('L')
                .long("log-level")
                .value_name("LOG_LEVEL")
                .help("Set the log level (error, warn, info, debug, trace)")
                .value_parser(clap::value_parser!(LevelFilter))
                .default_value("info")
                .num_args(1),
        )
        .arg(
            Arg::new("no-announce")
                .long("no-announce")
                .help("Suppress informational messages (connect/disconnect) to clients")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("verbose")
                .short('v')
                .long("verbose")
                .help("Enable console logging (-v=error, -vv=warn, -vvv=info, -vvvv=debug, -vvvvv=trace)")
                .action(clap::ArgAction::Count),
        )
        .get_matches();

    // Handle verbose flag - map count to log level
    let verbose_count = matches.get_count("verbose");
    let verbose_level = match verbose_count {
        0 => None,
        1 => Some(LevelFilter::Error),
        2 => Some(LevelFilter::Warn),
        3 => Some(LevelFilter::Info),
        4 => Some(LevelFilter::Debug),
        _ => Some(LevelFilter::Trace),
    };

    // Configure logging
    if let Some(path) = matches.get_one::<PathBuf>("log-file") {
        let file_level = matches.get_one::<LevelFilter>("log-level").unwrap();

        // If verbose is enabled, use the more verbose of the two levels
        let effective_level = if let Some(vlevel) = verbose_level {
            std::cmp::max(*file_level, vlevel)
        } else {
            *file_level
        };

        let mut logger = Logger::try_with_str(effective_level.as_str())
            .unwrap()
            .log_to_file(FileSpec::try_from(path).expect("Invalid log path"))
            .format_for_files(log_format)
            .append()
            .write_mode(WriteMode::Direct);

        // If verbose is enabled, also duplicate to stderr with console format
        if verbose_level.is_some() {
            logger = logger
                .duplicate_to_stderr(flexi_logger::Duplicate::All)
                .format_for_stderr(log_format_console);
        }

        logger.start().unwrap();
    } else if let Some(vlevel) = verbose_level {
        // No log file, but verbose is enabled - log to stderr with console format
        Logger::try_with_str(vlevel.as_str())
            .unwrap()
            .format(log_format_console)
            .write_mode(WriteMode::Direct)
            .start()
            .unwrap();
    }

    info!("Starting crabterm");
    info!("Command line: {}", args.join(" "));

    let config = KeybindConfig::load(matches.get_one::<PathBuf>("config").cloned());
    let announce_template = config
        .settings
        .get("announce-template")
        .and_then(|v| v.as_str())
        .unwrap_or("MSG-%s: %t %m\r\n")
        .to_string();

    let bind_addr = match matches.get_one::<IpAddr>("bind-address") {
        Some(addr) => Ok(*addr),
        None => match config.settings.get("bind-address") {
            Some(SettingValue::String(s)) => s.parse::<IpAddr>().map_err(|_| s.clone()),
            Some(SettingValue::Bool(b)) => Err(format!(
                "{} (read as a boolean)",
                if *b { "on" } else { "off" }
            )),
            None => Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        },
    };
    let bind_addr = match bind_addr {
        Ok(addr) => addr,
        Err(shown) => {
            raw_print!(
                "{}",
                expand_template(
                    &announce_template,
                    "Local",
                    &format!("Error: invalid bind-address in config: {}", shown)
                )
            );
            std::process::exit(1);
        }
    };

    // Read-write server. --rw-port takes precedence over the legacy -p/--port
    // alias (they conflict, so at most one is set). A bind port of 0 means the
    // OS assigns a random port.
    let rw_port = matches
        .get_one::<u16>("rw-port")
        .or_else(|| matches.get_one::<u16>("port"))
        .copied();

    let rw_port_file = matches.get_one::<PathBuf>("rw-port-file").cloned();

    if rw_port_file.is_some() && rw_port.is_none() {
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                "Error: --rw-port-file requires --rw-port (or -p/--port)"
            )
        );
        std::process::exit(1);
    }

    let mut server: Option<TcpServer> = None;
    let mut rw_config: Option<RwConfig> = None;
    if let Some(port) = rw_port {
        let s = TcpServer::new(bind_addr, port)?;
        let actual_port = s.port()?;
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                &format!("Listning at port: {}", actual_port)
            )
        );
        server = Some(s);
        rw_config = Some(RwConfig {
            bind_addr,
            bind_port: port,
            port_file: rw_port_file,
        });
    }

    // Read-only "listen-in" server.
    let mut ro_server: Option<TcpServer> = None;
    if let Some(port) = matches.get_one::<u16>("ro-port") {
        let s = TcpServer::new_ro(bind_addr, *port)?;
        let actual_port = s.port()?;
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                &format!("Read-only listening at port: {}", actual_port)
            )
        );
        ro_server = Some(s);
    }

    // WebSocket servers. Same options as for the TCP servers above.
    let ws_rw_port = matches
        .get_one::<u16>("ws-rw-port")
        .or_else(|| matches.get_one::<u16>("ws-port"))
        .copied();

    let ws_rw_port_file = matches.get_one::<PathBuf>("ws-rw-port-file").cloned();

    if ws_rw_port_file.is_some() && ws_rw_port.is_none() {
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                "Error: --ws-rw-port-file requires --ws-rw-port (or --ws-port)"
            )
        );
        std::process::exit(1);
    }

    let mut ws_server: Option<TcpServer> = None;
    let mut ws_rw_config: Option<RwConfig> = None;
    if let Some(port) = ws_rw_port {
        let s = TcpServer::new_ws(bind_addr, port)?;
        let actual_port = s.port()?;
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                &format!("WebSocket listening at port: {}", actual_port)
            )
        );
        ws_server = Some(s);
        ws_rw_config = Some(RwConfig {
            bind_addr,
            bind_port: port,
            port_file: ws_rw_port_file,
        });
    }

    let mut ws_ro_server: Option<TcpServer> = None;
    if let Some(port) = matches.get_one::<u16>("ws-ro-port") {
        let s = TcpServer::new_ws_ro(bind_addr, *port)?;
        let actual_port = s.port()?;
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                &format!("WebSocket read-only listening at port: {}", actual_port)
            )
        );
        ws_ro_server = Some(s);
    }

    let device: Box<dyn IoInstance> = if let Some(dev) = matches
        .get_one::<DeviceMode>("device")
        .or_else(|| matches.get_one::<DeviceMode>("devicepos"))
    {
        match dev {
            DeviceMode::Serial(path) => {
                let baudrate = matches.get_one::<u32>("baudrate").unwrap();
                // raw_println!("Serial device: {}, baudrate: {}", path, baudrate);
                let client = SerialDevice::new(path.clone(), *baudrate)?;
                Box::new(client)
            }
            DeviceMode::Tcp(addr) => {
                raw_print!(
                    "{}",
                    expand_template(
                        &announce_template,
                        "Local",
                        &format!("TCP device: {}", addr)
                    )
                );

                let addr: SocketAddr = addr.parse().unwrap();
                let client = TcpDevice::new(addr)?;
                Box::new(client)
            }
            DeviceMode::Echo() => {
                raw_print!(
                    "{}",
                    expand_template(&announce_template, "Local", "Echo mode")
                );
                Box::new(EchoDevice::new()?)
            }
        }
    } else {
        panic!("No device specified");
    };

    let headless = matches.get_flag("headless");

    if headless
        && server.is_none()
        && ro_server.is_none()
        && ws_server.is_none()
        && ws_ro_server.is_none()
    {
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                "Error: --headless requires --rw-port (or -p/--port), --ro-port, --ws-rw-port (or --ws-port) or --ws-ro-port"
            )
        );
        std::process::exit(1);
    }

    let announce = !matches.get_flag("no-announce");

    let monitor_port = matches
        .get_one::<u16>("device-monitor-port")
        .copied()
        .or_else(|| {
            config
                .settings
                .get("device-monitor-port")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
        });

    let monitor_template = matches
        .get_one::<String>("device-monitor-template")
        .cloned()
        .or_else(|| {
            config
                .settings
                .get("device-monitor-template")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "%s@%t: %m\r\n".to_string());

    let monitor = if let Some(port) = monitor_port {
        raw_print!(
            "{}",
            expand_template(
                &announce_template,
                "Local",
                &format!("Device monitor at port: {}", port)
            )
        );
        Some(DeviceMonitor::new(
            bind_addr,
            port,
            monitor_template,
            TOKEN_MONITOR_CLIENT_START.0,
        )?)
    } else {
        None
    };

    let mut hub = IoHub::new(
        device,
        server,
        rw_config,
        ro_server,
        ws_server,
        ws_rw_config,
        ws_ro_server,
        monitor,
        announce,
        announce_template,
    )?;
    hub.set_flush_interval(Duration::from_millis(
        *matches.get_one::<u64>("flush-interval").unwrap(),
    ));
    hub.set_queue_limit(*matches.get_one::<usize>("client-queue-limit").unwrap());

    if !headless {
        let filter_chain = FilterChain::new(&config.settings);
        let console = Console::new(config, filter_chain)?;
        hub.add(Box::new(console))?;
    }

    loop {
        info!("Main loop: checking quit status");
        if hub.is_quit_requested() {
            info!("Main loop: quit requested, breaking");
            break;
        }
        info!("Main loop: calling hub.run()");
        hub.run()?;
        info!("Main loop: hub.run() returned");
    }

    info!("Main loop exited, shutting down");
    Ok(())
}
