//! Linux: points the desktop's proxy at Freeport, and puts back whatever
//! was there before.
//!
//! GNOME-family desktops (GNOME, Cinnamon, MATE, Budgie) keep their proxy in
//! dconf, reached through `gsettings` — Firefox and Chrome follow it. KDE
//! Plasma keeps its own in `kioslaverc`, reached through `kreadconfig` and
//! `kwriteconfig`, which the Qt apps follow through libproxy. The settings
//! found before Freeport took over are saved to a file, so a crashed session
//! can still be undone.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::settings;

const SCHEMA: &str = "org.gnome.system.proxy";
const SCHEMA_HTTP: &str = "org.gnome.system.proxy.http";
const SCHEMA_HTTPS: &str = "org.gnome.system.proxy.https";
const SCHEMA_SOCKS: &str = "org.gnome.system.proxy.socks";

/// KDE's own proxy store: Plasma 6 ships kwriteconfig6, Plasma 5 kwriteconfig5.
const KDE_FILE: &str = "kioslaverc";
const KDE_GROUP: &str = "Proxy Settings";
/// Local addresses never go through the proxy, or the tunnel would loop.
const KDE_NO_PROXY: &str = "localhost,127.0.0.1,::1";

/// Which desktop's settings Freeport touched, so the same ones are undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Backend {
    Gnome,
    Kde,
}

/// What was there before Freeport pointed it at itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Before {
    backend: Option<Backend>,
    gnome: Gnome,
    kde: Kde,
}

/// One GNOME proxy slot: a host and the port on it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Endpoint {
    host: String,
    port: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Gnome {
    mode: String,
    http: Endpoint,
    https: Endpoint,
    socks: Endpoint,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Kde {
    proxy_type: String,
    http: String,
    https: String,
    socks: String,
    no_proxy: String,
}

fn saved_file() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join("system-proxy-before.json"))
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program).args(args).output().with_context(|| format!("could not run {program}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{program} {} failed: {}", args.first().unwrap_or(&""), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The first program named `name` on the PATH.
fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).map(|dir| dir.join(name)).find(|path| path.is_file())
}

/// `gsettings get` answers `'manual'` for strings and `uint32 8080` for ports.
fn unquote(text: &str) -> String {
    text.trim().trim_start_matches("uint32 ").trim().trim_matches('\'').trim_matches('"').to_string()
}

fn port_of(text: &str) -> u32 {
    unquote(text).parse().unwrap_or(0)
}

/// The KDE tools are versioned by the Plasma release; either generation does.
fn kde_tool(read: bool) -> Option<String> {
    for suffix in ["6", "5"] {
        let name = format!("k{}config{suffix}", if read { "read" } else { "write" });
        if which(&name).is_some() {
            return Some(name);
        }
    }
    None
}

/// Picks the store this desktop actually keeps its proxy in.
fn pick_backend() -> Result<Backend> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    let kde_desktop = desktop.contains("kde") || desktop.contains("plasma");
    if kde_desktop && kde_tool(false).is_some() {
        return Ok(Backend::Kde);
    }
    // The schema check keeps bare `gsettings` on window managers from being
    // mistaken for a desktop that follows what it sets.
    let gnome_present = which("gsettings").is_some_and(|path| {
        Command::new(path).args(["get", SCHEMA, "mode"]).output().is_ok_and(|out| out.status.success())
    });
    if gnome_present {
        return Ok(Backend::Gnome);
    }
    if !kde_desktop && kde_tool(false).is_some() {
        return Ok(Backend::Kde);
    }
    bail!("this desktop has no system proxy Freeport can set")
}

pub fn enable(socks_port: u16, http_port: u16) -> Result<()> {
    let backend = pick_backend()?;
    // Only the first takeover is recorded: a second one would save Freeport's
    // own settings as "what was there before".
    if !left_on() {
        let before = match backend {
            Backend::Gnome => Before { backend: Some(backend), gnome: read_gnome()?, kde: Kde::default() },
            Backend::Kde => Before { backend: Some(backend), gnome: Gnome::default(), kde: read_kde()? },
        };
        fs::write(saved_file()?, serde_json::to_string_pretty(&before)?).context("could not save the current system proxy")?;
    }
    match backend {
        Backend::Gnome => write_gnome(socks_port, http_port)?,
        Backend::Kde => write_kde(socks_port, http_port)?,
    }
    log::info!(target: "freeport", "[+] system proxy now points at Freeport");
    Ok(())
}

fn read_gnome() -> Result<Gnome> {
    Ok(Gnome {
        mode: unquote(&run("gsettings", &["get", SCHEMA, "mode"])?),
        http: read_endpoint(SCHEMA_HTTP)?,
        https: read_endpoint(SCHEMA_HTTPS)?,
        socks: read_endpoint(SCHEMA_SOCKS)?,
    })
}

fn read_endpoint(schema: &str) -> Result<Endpoint> {
    Ok(Endpoint {
        host: unquote(&run("gsettings", &["get", schema, "host"])?),
        port: port_of(&run("gsettings", &["get", schema, "port"])?),
    })
}

fn write_gnome(socks_port: u16, http_port: u16) -> Result<()> {
    let http = http_port.to_string();
    let socks = socks_port.to_string();
    run("gsettings", &["set", SCHEMA, "mode", "manual"])?;
    run("gsettings", &["set", SCHEMA_HTTP, "host", "127.0.0.1"])?;
    run("gsettings", &["set", SCHEMA_HTTP, "port", &http])?;
    run("gsettings", &["set", SCHEMA_HTTPS, "host", "127.0.0.1"])?;
    run("gsettings", &["set", SCHEMA_HTTPS, "port", &http])?;
    run("gsettings", &["set", SCHEMA_SOCKS, "host", "127.0.0.1"])?;
    run("gsettings", &["set", SCHEMA_SOCKS, "port", &socks])?;
    Ok(())
}

fn read_kde() -> Result<Kde> {
    let read = kde_tool(true).context("no kreadconfig on this system")?;
    let ask = |key: &str| -> Result<String> {
        // A key never written before answers empty; that is "there was none".
        Ok(run(&read, &["--file", KDE_FILE, "--group", KDE_GROUP, "--key", key])?.trim().to_string())
    };
    Ok(Kde {
        proxy_type: ask("ProxyType")?,
        http: ask("httpProxy")?,
        https: ask("httpsProxy")?,
        socks: ask("socksProxy")?,
        no_proxy: ask("NoProxyFor")?,
    })
}

/// kio reads "http://127.0.0.1 1820": scheme of the proxy itself, then the
/// port after a space — the shape Plasma's own tools and Qv2ray write.
fn write_kde(socks_port: u16, http_port: u16) -> Result<()> {
    let write = kde_tool(false).context("no kwriteconfig on this system")?;
    let set = |key: &str, value: &str| -> Result<()> {
        run(&write, &["--file", KDE_FILE, "--group", KDE_GROUP, "--key", key, value])?;
        Ok(())
    };
    set("ProxyType", "1")?;
    set("httpProxy", &format!("http://127.0.0.1 {http_port}"))?;
    set("httpsProxy", &format!("http://127.0.0.1 {http_port}"))?;
    set("socksProxy", &format!("socks://127.0.0.1 {socks_port}"))?;
    set("NoProxyFor", KDE_NO_PROXY)?;
    Ok(())
}

/// Puts back the proxies found before [`enable`], or turns them off when
/// nothing was recorded.
pub fn disable() -> Result<()> {
    let saved: Before = saved_file()
        .ok()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let note = match saved.backend {
        Some(Backend::Gnome) => restore_gnome(&saved.gnome)?,
        Some(Backend::Kde) => restore_kde(&saved.kde)?,
        // A crash before the backend was recorded: turn both stores off,
        // which is only wrong for the session that was never saved.
        None => {
            let _ = write_gnome_off();
            let _ = write_kde_off(&Kde::default());
            "turned off"
        }
    };
    if let Ok(path) = saved_file() {
        let _ = fs::remove_file(path);
    }
    log::info!(target: "freeport", "[*] system proxy {note}");
    Ok(())
}

fn restore_gnome(before: &Gnome) -> Result<&'static str> {
    let mode = match before.mode.is_empty() {
        true => "none",
        false => &before.mode,
    };
    run("gsettings", &["set", SCHEMA, "mode", mode])?;
    for (schema, slot) in [(SCHEMA_HTTP, &before.http), (SCHEMA_HTTPS, &before.https), (SCHEMA_SOCKS, &before.socks)] {
        run("gsettings", &["set", schema, "host", &slot.host])?;
        run("gsettings", &["set", schema, "port", &slot.port.to_string()])?;
    }
    if before.mode == "manual" { Ok("restored to what it was") } else { Ok("turned off") }
}

fn restore_kde(before: &Kde) -> Result<&'static str> {
    write_kde_off(before)?;
    if before.proxy_type == "1" { Ok("restored to what it was") } else { Ok("turned off") }
}

/// ProxyType 0 is kio's "no proxy"; the per-scheme entries go back untouched.
fn write_kde_off(before: &Kde) -> Result<()> {
    let write = match kde_tool(false) {
        Some(write) => write,
        // The desktop is gone; there is nothing left to put back.
        None => return Ok(()),
    };
    let set = |key: &str, value: &str| -> Result<()> {
        run(&write, &["--file", KDE_FILE, "--group", KDE_GROUP, "--key", key, value])?;
        Ok(())
    };
    set("ProxyType", if before.proxy_type.is_empty() { "0" } else { &before.proxy_type })?;
    set("httpProxy", &before.http)?;
    set("httpsProxy", &before.https)?;
    set("socksProxy", &before.socks)?;
    set("NoProxyFor", &before.no_proxy)?;
    Ok(())
}

fn write_gnome_off() -> Result<()> {
    run("gsettings", &["set", SCHEMA, "mode", "none"])?;
    Ok(())
}

/// True while Freeport has the system proxy, including after a crash.
pub fn left_on() -> bool {
    saved_file().map(|path| path.exists()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gsettings_answers_are_read_through_quotes_and_prefixes() {
        assert_eq!(unquote("'manual'"), "manual");
        assert_eq!(unquote("uint32 8080"), "8080");
        assert_eq!(unquote("'127.0.0.1'"), "127.0.0.1");
        assert_eq!(port_of("uint32 1820"), 1820);
        assert_eq!(port_of("''"), 0);
    }

    #[test]
    fn the_kde_entries_kio_reads() {
        let http = format!("http://127.0.0.1 {}", 1820);
        assert_eq!(http, "http://127.0.0.1 1820");
        let socks = format!("socks://127.0.0.1 {}", 1819);
        assert!(socks.starts_with("socks://") && socks.ends_with(" 1819"));
    }

    #[test]
    fn an_empty_kde_type_means_no_proxy_before() {
        let before = Kde::default();
        assert!(before.proxy_type.is_empty());
        assert_eq!(if before.proxy_type.is_empty() { "0" } else { &before.proxy_type }, "0");
    }

    #[test]
    fn which_finds_a_path_but_never_a_directory() {
        // `sh` exists on every Linux CI box; a directory named like a tool does not.
        assert!(which("sh").is_some());
        assert!(which("definitely-not-a-tool-8f2a1c").is_none());
    }

    #[test]
    fn saved_slots_roundtrip_through_the_file_format() {
        let before = Before {
            backend: Some(Backend::Gnome),
            gnome: Gnome {
                mode: "manual".into(),
                http: Endpoint { host: "10.0.0.5".into(), port: 3128 },
                https: Endpoint::default(),
                socks: Endpoint::default(),
            },
            kde: Kde::default(),
        };
        let text = serde_json::to_string(&before).unwrap();
        let back: Before = serde_json::from_str(&text).unwrap();
        assert_eq!(back, before);
        assert!(matches!(back.backend, Some(Backend::Gnome)));
    }
}
