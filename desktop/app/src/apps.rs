//! Per-app: opens chosen apps pointed at Freeport, so only they use the
//! tunnel, or pointed away from it, so they skip it. Each app gets the
//! choice in its environment and, since Chromium and Electron apps ignore
//! that, as `--proxy-server` / `--no-proxy-server` too.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::Serialize;

#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct App {
    pub name: String,
    pub path: String,
}

/// The apps installed for this user, by name.
pub fn installed() -> Vec<App> {
    let mut apps: Vec<App> = roots().iter().flat_map(|root| scan(root, 0)).collect();
    apps.sort_by_key(|app| app.name.to_lowercase());
    apps.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
    apps
}

/// The arguments that point an app at Freeport.
pub fn proxy_args(socks: u16) -> Vec<String> {
    vec![format!("--proxy-server=socks5://127.0.0.1:{socks}"), "--proxy-bypass-list=<-loopback>".into()]
}

/// The environment that points an app at Freeport.
pub fn proxy_env(socks: u16, http: u16) -> Vec<(String, String)> {
    let http_url = format!("http://127.0.0.1:{http}");
    let socks_url = format!("socks5h://127.0.0.1:{socks}");
    [("HTTP_PROXY", &http_url), ("HTTPS_PROXY", &http_url), ("ALL_PROXY", &socks_url)]
        .into_iter()
        .flat_map(|(key, value)| [(key.to_string(), value.clone()), (key.to_lowercase(), value.clone())])
        .chain([("NO_PROXY".to_string(), "localhost,127.0.0.1".to_string())])
        .collect()
}

/// How a chosen app is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Pointed at Freeport's proxies.
    Proxy { socks: u16, http: u16 },
    /// Told to skip any proxy, the system's included.
    Direct,
    /// As it would open anyway; TUN decides where it goes.
    Plain,
}

impl Route {
    fn env(self) -> Vec<(String, String)> {
        match self {
            Route::Proxy { socks, http } => proxy_env(socks, http),
            Route::Direct => ["NO_PROXY", "no_proxy"].iter().map(|key| (key.to_string(), "*".to_string())).collect(),
            Route::Plain => Vec::new(),
        }
    }

    fn args(self) -> Vec<String> {
        match self {
            Route::Proxy { socks, .. } => proxy_args(socks),
            Route::Direct => vec!["--no-proxy-server".into()],
            Route::Plain => Vec::new(),
        }
    }
}

/// Opens `path` the way `route` says. A known app only: anything else is refused.
pub fn open(path: &str, route: Route) -> Result<()> {
    if !installed().iter().any(|app| app.path == path) {
        bail!("{path} is not an installed app");
    }
    launch(Path::new(path), route)
}

/// Where the chosen app's programs live, for TUN mode to match them by:
/// the bundle on macOS, the shortcut's .exe on Windows, the launcher's
/// command on Linux.
pub fn program_of(path: &str) -> Option<String> {
    #[cfg(windows)]
    {
        return shortcut(Path::new(path)).ok().map(|(target, _, _)| target);
    }
    #[cfg(target_os = "macos")]
    {
        Some(path.to_string()).filter(|p| Path::new(p).exists())
    }
    #[cfg(target_os = "linux")]
    {
        desktop_program(path)
    }
}

/// How the per-app choices open a chosen app.
pub fn route_for(settings: &freeport_engine::settings::Settings) -> Route {
    match (settings.proxy_per_app, settings.per_app_except) {
        (false, _) => Route::Plain,
        (true, false) => Route::Proxy { socks: settings.socks_port, http: settings.http_port },
        (true, true) => Route::Direct,
    }
}

#[cfg(target_os = "macos")]
fn roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    roots
}

#[cfg(target_os = "macos")]
fn scan(dir: &Path, depth: u8) -> Vec<App> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .flat_map(|entry| {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "app") {
                vec![App { name: stem(&path), path: path.to_string_lossy().into() }]
            } else if depth < 1 && path.is_dir() {
                scan(&path, depth + 1)
            } else {
                Vec::new()
            }
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn launch(app: &Path, route: Route) -> Result<()> {
    // A second instance, so an app already open with other settings gets these.
    let mut command = Command::new("open");
    command.arg("-n").arg("-a").arg(app);
    for (key, value) in route.env() {
        command.arg("--env").arg(format!("{key}={value}"));
    }
    let args = route.args();
    if !args.is_empty() {
        command.arg("--args").args(args);
    }
    let status = command.status().context("could not run open")?;
    if !status.success() {
        bail!("{} did not open", stem(app));
    }
    Ok(())
}

#[cfg(windows)]
fn roots() -> Vec<PathBuf> {
    ["ProgramData", "APPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|base| PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs"))
        .collect()
}

#[cfg(windows)]
fn scan(dir: &Path, depth: u8) -> Vec<App> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .flat_map(|entry| {
            let path = entry.path();
            let name = stem(&path);
            let skip = ["uninstall", "readme", "help", "website"].iter().any(|word| name.to_lowercase().contains(word));
            if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lnk")) && !skip {
                vec![App { name, path: path.to_string_lossy().into() }]
            } else if depth < 2 && path.is_dir() {
                scan(&path, depth + 1)
            } else {
                Vec::new()
            }
        })
        .collect()
}

/// A shortcut's target, arguments and working folder.
#[cfg(windows)]
fn shortcut(shortcut: &Path) -> Result<(String, String, String)> {
    use std::os::windows::process::CommandExt;
    let script = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}'); $s.TargetPath; $s.Arguments; $s.WorkingDirectory",
        shortcut.to_string_lossy().replace('\'', "''")
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(0x0800_0000)
        .output()
        .context("could not read the shortcut")?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let mut lines = text.lines().map(str::trim);
    let target = lines.next().unwrap_or("").to_string();
    let args = lines.next().unwrap_or("").to_string();
    let dir = lines.next().unwrap_or("").to_string();
    if target.is_empty() || !target.to_lowercase().ends_with(".exe") {
        bail!("{} cannot be opened through Freeport", stem(shortcut));
    }
    Ok((target, args, dir))
}

#[cfg(windows)]
fn launch(shortcut_path: &Path, route: Route) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let shortcut = shortcut_path;
    let (target, args, dir) = self::shortcut(shortcut)?;
    let mut command = Command::new(&target);
    command.envs(route.env()).args(route.args());
    if !args.is_empty() {
        command.raw_arg(&args);
    }
    if !dir.is_empty() {
        command.current_dir(dir);
    }
    command.spawn().with_context(|| format!("{} did not open", stem(shortcut)))?;
    Ok(())
}

/// Linux: chosen apps are .desktop launchers, from the system's, the
/// Flatpak exports', and the user's own application folders.
#[cfg(target_os = "linux")]
fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    match std::env::var_os("XDG_DATA_DIRS") {
        Some(dirs) => roots.extend(std::env::split_paths(&dirs).map(|dir| dir.join("applications"))),
        None => {
            roots.push(PathBuf::from("/usr/share/applications"));
            roots.push(PathBuf::from("/usr/local/share/applications"));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        roots.push(home.join(".local/share/applications"));
        roots.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    roots.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    roots
}

#[cfg(target_os = "linux")]
fn scan(dir: &Path, depth: u8) -> Vec<App> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .flat_map(|entry| {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "desktop") {
                launcher(&path).map(|app| vec![app]).unwrap_or_default()
            } else if depth < 1 && path.is_dir() {
                scan(&path, depth + 1)
            } else {
                Vec::new()
            }
        })
        .collect()
}

/// The app a .desktop file opens, when it is a graphical launcher at all:
/// hidden, console-only and DBus-activated entries are skipped.
#[cfg(target_os = "linux")]
fn launcher(path: &Path) -> Option<App> {
    let entry = parse_desktop_entry(&std::fs::read_to_string(path).ok()?)?;
    entry.exec?;
    Some(App { name: entry.name?, path: path.to_string_lossy().into() })
}

/// The parts of a `[Desktop Entry]` section Freeport needs. Keys of any
/// other section — actions, shortcuts — are not the app itself.
#[cfg(target_os = "linux")]
#[derive(Debug, Default, PartialEq, Eq)]
struct DesktopEntry {
    name: Option<String>,
    exec: Option<String>,
    hidden: bool,
    no_display: bool,
}

#[cfg(target_os = "linux")]
fn parse_desktop_entry(text: &str) -> Option<DesktopEntry> {
    let mut entry = DesktopEntry::default();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            continue;
        }
        if !inside || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        match key.trim() {
            "Name" => entry.name = Some(value.to_string()),
            "Exec" => entry.exec = Some(value.to_string()),
            "Hidden" => entry.hidden = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => entry.no_display = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    match entry.hidden || entry.no_display || entry.name.is_none() || entry.exec.is_none() {
        true => None,
        false => Some(entry),
    }
}

/// Splits an `Exec=` value into its program and arguments, with the Desktop
/// Entry spec's quotes, escapes and %field codes taken apart.
#[cfg(target_os = "linux")]
fn parse_exec(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for c in exec.chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else {
            match c {
                '\\' => escaped = true,
                '"' => quoted = !quoted,
                ' ' | '\t' if !quoted => {
                    if !current.is_empty() {
                        args.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(c),
            }
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args.iter().map(|arg| without_field_codes(arg)).filter(|arg| !arg.is_empty()).collect()
}

/// The launcher's own placeholders — %f, %U and friends — never stand for
/// the app's arguments, and %% is one %.
#[cfg(target_os = "linux")]
fn without_field_codes(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len());
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some(code) if code.is_ascii_alphanumeric() => {}
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => {}
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn launch(desktop_path: &Path, route: Route) -> Result<()> {
    let entry = parse_desktop_entry(&std::fs::read_to_string(desktop_path).context("could not read the app launcher")?)
        .context("this app cannot be opened through Freeport")?;
    let args = parse_exec(&entry.exec.context("this app cannot be opened through Freeport")?);
    let (program, rest) = args.split_first().context("this app cannot be opened through Freeport")?;
    let name = entry.name.unwrap_or_else(|| stem(desktop_path));
    Command::new(program).args(rest).envs(route.env()).args(route.args()).spawn().with_context(|| format!("{name} did not open"))?;
    Ok(())
}

/// The program a launcher starts, resolved on the PATH when it is a bare
/// name (`env`, Flatpak's `flatpak run`): TUN mode matches processes by
/// their real paths, not the launcher that asked for them.
#[cfg(target_os = "linux")]
fn desktop_program(desktop_path: &str) -> Option<String> {
    let entry = parse_desktop_entry(&std::fs::read_to_string(desktop_path).ok()?)?;
    let program = parse_exec(&entry.exec?).into_iter().next()?;
    if Path::new(&program).is_absolute() {
        return Some(program);
    }
    resolve_on_path(&program)
}

#[cfg(target_os = "linux")]
fn resolve_on_path(program: &str) -> Option<String> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(program))
        .find(|path| path.exists())
        .map(|path| path.to_string_lossy().into_owned())
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn roots() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn scan(_dir: &Path, _depth: u8) -> Vec<App> {
    Vec::new()
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn launch(_app: &Path, _route: Route) -> Result<()> {
    bail!("per-app proxy is not supported here")
}

fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_get_both_proxy_forms() {
        let env = proxy_env(1819, 1820);
        assert!(env.contains(&("HTTPS_PROXY".into(), "http://127.0.0.1:1820".into())));
        assert!(env.contains(&("all_proxy".into(), "socks5h://127.0.0.1:1819".into())));
        assert_eq!(proxy_args(1819)[0], "--proxy-server=socks5://127.0.0.1:1819");
    }

    #[test]
    fn unknown_paths_are_refused() {
        assert!(open("/bin/sh", Route::Plain).is_err());
    }

    #[test]
    fn excepted_apps_skip_every_proxy() {
        assert_eq!(Route::Direct.args(), vec!["--no-proxy-server".to_string()]);
        assert!(Route::Direct.env().contains(&("NO_PROXY".into(), "*".into())));
        assert!(Route::Plain.args().is_empty() && Route::Plain.env().is_empty());
    }

    #[test]
    fn the_route_follows_the_per_app_choices() {
        let base = freeport_engine::settings::Settings::default();
        assert_eq!(route_for(&base), Route::Proxy { socks: 1819, http: 1820 });
        let except = freeport_engine::settings::Settings { per_app_except: true, ..base.clone() };
        assert_eq!(route_for(&except), Route::Direct);
        let tun_only = freeport_engine::settings::Settings { proxy_per_app: false, ..base };
        assert_eq!(route_for(&tun_only), Route::Plain);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exec_lines_split_with_quotes_escapes_and_field_codes() {
        assert_eq!(parse_exec("/usr/bin/code %f"), vec!["/usr/bin/code"]);
        assert_eq!(
            parse_exec("flatpak run --branch=stable org.mozilla.firefox"),
            vec!["flatpak", "run", "--branch=stable", "org.mozilla.firefox"]
        );
        assert_eq!(parse_exec("tool \"two words\" %U"), vec!["tool", "two words"]);
        assert_eq!(parse_exec("prog %%file"), vec!["prog", "%file"]);
        assert_eq!(parse_exec(""), Vec::<String>::new());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_entries_are_read_and_screened() {
        let entry = parse_desktop_entry("[Desktop Entry]\nType=Application\nName=Firefox\nExec=firefox %u\n").unwrap();
        assert_eq!(entry.name.as_deref(), Some("Firefox"));
        assert_eq!(entry.exec.as_deref(), Some("firefox %u"));
        // Actions, hidden and command-less entries are not the app itself.
        assert!(parse_desktop_entry("[Desktop Action new]\nName=New\nExec=firefox --new\n").is_none());
        assert!(parse_desktop_entry("[Desktop Entry]\nName=Hidden\nExec=x\nHidden=true\n").is_none());
        assert!(parse_desktop_entry("[Desktop Entry]\nName=NoDisplay\nExec=x\nNoDisplay=true\n").is_none());
        assert!(parse_desktop_entry("[Desktop Entry]\nName=NoExec\n").is_none());
    }
}
