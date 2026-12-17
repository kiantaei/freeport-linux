//! Freeport's command line: one command connects through Cloudflare WARP
//! over MASQUE H2 and serves a public SOCKS5 proxy, IPv4 only, on port 1819,
//! with region unlock: a second exit, outside Cloudflare, for the services
//! that refuse where the tunnel lands.
//!
//!     ./freeport              connect and serve
//!     ./freeport --port 2000  the same, on another port
//!     ./freeport --no-firewall leave the firewall alone
//!     ./freeport --exit-country DE   unlock with a German exit

use std::net::{IpAddr, Ipv4Addr};

use anyhow::{Context, Result};
use freeport_engine::engine::{Engine, Phase};
use freeport_engine::net::evict;
use freeport_engine::net::front::Front;
use freeport_engine::settings::Settings;
const BANNER: &str = r#"
     ______ _                __
    |  ____| |              / _|
    | |__  | | _____      _| |_ ___
    |  __| | |/ _ \ \ /\ / /  _/ _ \
    | |    | | (_) \ V  V /| |  __/
    |_|    |_|\___/ \_/\_/ |_|  \___|

    WARP over MASQUE H2 · region unlock · public SOCKS5 · IPv4"#;

fn main() {
    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}\n\n{}", Args::HELP);
            std::process::exit(2);
        }
    };
    logging::install(args.quiet);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let code = runtime.block_on(run(args));
    std::process::exit(code);
}

/// Everything the command line takes.
struct Args {
    host: IpAddr,
    port: u16,
    firewall: bool,
    unlock_region: Option<bool>,
    exit_country: Option<String>,
    quiet: bool,
    version: bool,
    help: bool,
}

impl Args {
    const HELP: &'static str = "\
Freeport 1.6.0 — WARP over MASQUE H2 behind one public SOCKS5 proxy,
with region unlock: a second exit, outside Cloudflare, so services that
refuse where the tunnel lands answer from the country you choose.

USAGE:
    freeport [OPTIONS]

OPTIONS:
    --port <N>            The SOCKS5 port to serve on (default 1819)
    --bind <ADDR>         The IPv4 address to listen on (default 0.0.0.0, everyone)
    --exit-country <CODE> Two letters for the unlock exit, like DE or NL;
                          empty lets the relay pick (default)
    --no-unlock-region    Stay on the tunnel's own exit
    --unlock-region       Unlock again after a --no-unlock-region save
    --no-firewall         Do not try to open the port in the firewall
    --quiet               Only warnings and errors on the log
    --version             Print the version
    --help                This text

While Freeport runs, any SOCKS5 client can ride the tunnel through this
machine's address on the port — from this computer and from the network.
Region unlock runs behind the tunnel on its own port and moves to another
country when the first one lands somewhere services refuse.";

    fn parse(raw: impl Iterator<Item = String>) -> Result<Args> {
        let mut args = Args {
            host: IpAddr::from(Ipv4Addr::UNSPECIFIED),
            port: 1819,
            firewall: true,
            unlock_region: None,
            exit_country: None,
            quiet: false,
            version: false,
            help: false,
        };
        let mut words = raw.peekable();
        while let Some(word) = words.next() {
            match word.as_str() {
                "--port" => {
                    let value = words.next().context("--port needs a number")?;
                    args.port = value.parse().with_context(|| format!("--port: {value:?} is not a port"))?;
                }
                "--bind" => {
                    let value = words.next().context("--bind needs an IPv4 address")?;
                    let ip: IpAddr = value.parse().with_context(|| format!("--bind: {value:?} is not an address"))?;
                    anyhow::ensure!(ip.is_ipv4(), "--bind takes an IPv4 address, {ip} is not one");
                    args.host = ip;
                }
                "--exit-country" | "--exit" => {
                    let value = words.next().context("--exit-country needs two letters, like DE")?;
                    args.exit_country = Some(country_code(&value, "--exit-country")?);
                }
                "--no-unlock-region" => args.unlock_region = Some(false),
                "--unlock-region" => args.unlock_region = Some(true),
                "--no-firewall" => args.firewall = false,
                "--quiet" => args.quiet = true,
                "--version" => args.version = true,
                "--help" | "-h" => args.help = true,
                other => anyhow::bail!("unknown argument {other:?}"),
            }
        }
        Ok(args)
    }
}

/// A country name on the wire: two letters, upper case.
fn country_code(raw: &str, flag: &str) -> Result<String> {
    let code = raw.trim().to_uppercase();
    anyhow::ensure!(
        code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()),
        "{flag}: {raw:?} is not a two-letter country code"
    );
    Ok(code)
}

async fn run(args: Args) -> i32 {
    if args.help {
        println!("{}", Args::HELP);
        return 0;
    }
    if args.version {
        println!("freeport 1.6.0");
        return 0;
    }

    println!("{BANNER}");
    println!("    serving SOCKS5 on {}:{} — press Ctrl-C to stop\n", args.host, args.port);
    if args.firewall {
        firewall::open(args.port);
    }

    let front = match bind(&args).await {
        Ok(front) => front,
        Err(e) => {
            log::error!(target: "freeport", "[-] {e:#}");
            return 1;
        }
    };
    log::info!(target: "freeport", "[+] SOCKS5 listening on {}:{}", args.host, args.port);

    let engine = Engine::new(front);
    let printer = tokio::spawn(print_status(engine.watch()));

    let mut settings = Settings::load();
    settings.socks_port = args.port;
    if let Some(unlock) = args.unlock_region {
        settings.region_unlock = unlock;
    }
    if let Some(country) = &args.exit_country {
        settings.exit_country = country.clone();
    }
    engine.connect(settings).await;

    wait_for_stop().await;
    log::info!(target: "freeport", "[*] stopping");
    printer.abort();
    engine.disconnect().await;
    0
}

/// Binds the front port, evicting whatever squats on it once.
async fn bind(args: &Args) -> Result<Front> {
    match Front::bind(args.host, args.port).await {
        Ok(front) => Ok(front),
        Err(taken) => {
            log::warn!(target: "freeport", "[*] {taken:#}; stopping what holds the port");
            let stopped = evict::evict(args.port).await;
            if stopped.is_empty() {
                return Err(taken);
            }
            Front::bind(args.host, args.port).await.context(taken)
        }
    }
}

/// Prints the session's phases as they come.
async fn print_status(mut status: tokio::sync::watch::Receiver<freeport_engine::engine::Status>) {
    let mut last: Option<Phase> = None;
    while status.changed().await.is_ok() {
        let now = status.borrow().clone();
        if Some(now.phase.clone()) == last {
            continue;
        }
        last = Some(now.phase.clone());
        match &now.phase {
            Phase::Idle | Phase::Preparing => {}
            Phase::Scanning => log::info!(target: "freeport", "[*] looking for an edge"),
            Phase::Connecting => {
                if let Some(endpoint) = &now.endpoint {
                    log::info!(target: "freeport", "[*] connecting to {}", endpoint.socket());
                }
            }
            Phase::Connected => {
                if let Some(exit) = &now.exit {
                    let note = if now.relayed { " (region unlock)" } else { "" };
                    log::info!(target: "freeport", "[+] connected — exit {} {}{note}", exit.country, exit.colo);
                } else {
                    log::info!(target: "freeport", "[+] connected");
                }
            }
            Phase::Unlocking => log::info!(target: "freeport", "[*] bringing region unlock up"),
            Phase::Reconnecting { attempt, reason } => {
                log::warn!(target: "freeport", "[-] {reason} (reconnect {attempt})")
            }
            Phase::Disconnecting => log::info!(target: "freeport", "[*] disconnecting"),
        }
    }
}

/// Waits for Ctrl-C or the service manager's TERM.
async fn wait_for_stop() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// Best effort: opens the port in ufw or firewalld when either is there, so
/// people on other networks can reach the proxy. Never fatal — when there is
/// no tool or no rights, the message says what to run by hand.
mod firewall {
    use std::process::Command;

    pub fn open(port: u16) {
        let rule = format!("{port}/tcp");
        let root = running_as_root();
        if !root && !which("sudo") {
            log::warn!(target: "freeport", "[-] not root and no sudo; if the port is closed from outside, run by hand:");
            for line in suggestions(port) {
                log::warn!(target: "freeport", "    {line}");
            }
            return;
        }
        for (tool, args) in [
            ("ufw", vec!["allow".into(), rule.clone()]),
            ("firewall-cmd", vec!["--add-port=".to_owned() + &rule]),
        ] {
            if !which(tool) {
                continue;
            }
            let run = |args: &[String]| {
                let mut command = Command::new(tool);
                command.args(privileged(root, args));
                command.output()
            };
            match run(&args) {
                Ok(out) if out.status.success() => {
                    log::info!(target: "freeport", "[+] {tool} now lets {rule} through");
                    return;
                }
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    log::warn!(target: "freeport", "[-] {tool} would not open {rule}{}{}", if text.is_empty() { "" } else { ": " }, text);
                }
                Err(e) => log::warn!(target: "freeport", "[-] {tool} could not run: {e}"),
            }
        }
        if !which("ufw") && !which("firewall-cmd") {
            log::info!(target: "freeport", "[*] no ufw or firewalld here; the port is open unless something else guards it");
        }
    }

    fn suggestions(port: u16) -> Vec<String> {
        vec![
            format!("sudo ufw allow {port}/tcp"),
            format!("sudo firewall-cmd --add-port={port}/tcp"),
        ]
    }

    fn privileged(root: bool, args: &[String]) -> Vec<String> {
        match root {
            true => args.to_vec(),
            false => ["-n".to_string()].iter().chain(args.iter()).cloned().collect(),
        }
    }

    fn running_as_root() -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self").map(|meta| meta.uid() == 0).unwrap_or(false)
    }

    fn which(tool: &str) -> bool {
        let ok = Command::new("sh").args(["-c", &format!("command -v {tool} >/dev/null 2>&1")]).status();
        ok.map(|s| s.success()).unwrap_or(false)
    }
}

/// The tiny logger the CLI runs with: every `log` line to stdout with a
/// timestamp, so the service logs read like the app's do.
mod logging {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    static START: AtomicU64 = AtomicU64::new(0);
    static LEVEL: OnceLock<log::LevelFilter> = OnceLock::new();

    struct Sink;

    impl log::Log for Sink {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= *LEVEL.get().unwrap_or(&log::LevelFilter::Info)
        }

        fn log(&self, record: &log::Record) {
            if !self.enabled(record.metadata()) {
                return;
            }
            let millis = START.load(Ordering::Relaxed);
            let stamp = chrono::DateTime::from_timestamp_millis(millis as i64)
                .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            println!("{stamp} {:<5} {}", record.level(), record.args());
        }

        fn flush(&self) {}
    }

    /// Info unless RUST_LOG says otherwise; `--quiet` drops to warnings.
    pub fn install(quiet: bool) {
        let from_env = std::env::var("RUST_LOG").ok().and_then(|raw| raw.parse().ok());
        let level = from_env.unwrap_or(match quiet {
            true => log::LevelFilter::Warn,
            false => log::LevelFilter::Info,
        });
        let _ = LEVEL.set(level);
        START.store(chrono::Utc::now().timestamp_millis().max(0) as u64, Ordering::Relaxed);
        let _ = log::set_boxed_logger(Box::new(Sink));
        log::set_max_level(level);
    }
}
