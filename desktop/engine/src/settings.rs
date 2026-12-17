//! What the CLI runs with, kept in the data folder (`~/.local/share/Freeport`
//! on Linux). MASQUE H2 on IPv4, one SOCKS5 port — everything else is
//! Freeport's to choose.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::model::{IpVersion, Noize, Protocol, ScanMode};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Always MASQUE H2; the field stays because the engine's scan and
    /// tunnel specs are written against the protocol vocabulary.
    pub protocol: Protocol,
    pub scan_mode: ScanMode,
    pub noize: Noize,
    pub ip_version: IpVersion,
    /// The SOCKS5 port the proxy serves on. It stays the same whatever runs
    /// behind it, so a reconnect never breaks a configured app.
    pub socks_port: u16,
    pub fetch_ech: bool,
    pub keepalive_secs: u16,
    pub fragment: bool,
    pub pinned_peer: String,
    /// Let measured speeds choose the obfuscation profile.
    #[serde(default = "yes")]
    pub auto_tune: bool,
    /// Region unlock: a second exit, outside Cloudflare, behind the tunnel.
    #[serde(default = "yes")]
    pub region_unlock: bool,
    /// Two-letter country for the region-unlock exit; empty lets Psiphon pick.
    pub exit_country: String,
    /// Whether the core may reach the exit country by itself (see
    /// engine::native_exit). Not saved: a session turns it off once that
    /// failed, and Psiphon carries the exit instead.
    #[serde(skip, default = "yes")]
    pub native_exit: bool,
    /// MASQUE packet size the tuner is trying; 0 keeps the core's own. Not saved.
    #[serde(skip)]
    pub masque_mtu: u16,
    /// Which one-off upgrades of saved choices have run; 0 in older files.
    #[serde(default)]
    pub revision: u32,
}

fn yes() -> bool {
    true
}

/// Bump with each upgrade in [`Settings::upgrade`].
const REVISION: u32 = 3;

impl Default for Settings {
    fn default() -> Self {
        Self {
            protocol: Protocol::MasqueH2,
            scan_mode: ScanMode::Smart,
            noize: Noize::Firewall,
            ip_version: IpVersion::V4,
            socks_port: 1819,
            fetch_ech: true,
            keepalive_secs: 5,
            fragment: false,
            pinned_peer: String::new(),
            auto_tune: true,
            region_unlock: true,
            exit_country: String::new(),
            native_exit: true,
            masque_mtu: 0,
            revision: REVISION,
        }
    }
}

impl Settings {
    /// The chosen obfuscation, or the protocol's own when the choice belongs
    /// to the other transport's vocabulary.
    pub fn effective_noize(&self) -> Noize {
        match self.protocol.noize_choices().contains(&self.noize) {
            true => self.noize,
            false => self.protocol.default_noize(),
        }
    }

    pub fn with_protocol(&self, protocol: Protocol) -> Settings {
        Settings { protocol, ..self.clone() }
    }

    pub fn load() -> Settings {
        let Ok(path) = settings_file() else {
            return Settings::default();
        };
        let saved: Option<Settings> = fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str(&text).ok());
        match saved {
            Some(settings) if settings.revision < REVISION => {
                let upgraded = settings.upgrade().automatic();
                let _ = upgraded.save();
                upgraded
            }
            Some(settings) => settings.automatic(),
            None => Settings::default(),
        }
    }

    /// Everything but where traffic goes is Freeport's to choose: the scan,
    /// and the obfuscation, packet size and ClientHello split the tuner
    /// learns from measured speed. Saves and flags cannot pin them.
    pub fn automatic(self) -> Settings {
        Settings { scan_mode: Settings::default().scan_mode, ..self }
    }

    /// Brings choices saved by an older build up to date. Revision 1 files
    /// name protocols and ports the CLI no longer carries; the fields fall
    /// back to their defaults through serde, and 2 pins MASQUE H2 on IPv4.
    fn upgrade(self) -> Settings {
        Settings {
            protocol: Protocol::MasqueH2,
            ip_version: IpVersion::V4,
            revision: REVISION,
            ..self
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = settings_file()?;
        let text = serde_json::to_string_pretty(self).context("could not encode the settings")?;
        fs::write(&path, text).with_context(|| format!("could not write {}", path.display()))
    }
}

/// The app data folder, created on first use.
pub fn data_dir() -> Result<PathBuf> {
    let base = dirs::data_dir().context("this system has no application support folder")?;
    let dir = base.join("Freeport");
    fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    Ok(dir)
}

pub fn sub_dir(name: &str) -> Result<PathBuf> {
    let dir = data_dir()?.join(name);
    fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    Ok(dir)
}

fn settings_file() -> Result<PathBuf> {
    Ok(data_dir()?.join("settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noize_from_the_other_vocabulary_falls_back() {
        let settings = Settings { noize: Noize::Amnezia, ..Settings::default() };
        assert_eq!(settings.effective_noize(), Noize::Firewall);
        assert_eq!(Settings::default().effective_noize(), Noize::Firewall);
    }

    #[test]
    fn older_settings_move_to_masque_h2_on_ipv4_once() {
        let old: Settings = serde_json::from_str(r#"{"protocol":"wire-guard","ip_version":"v6","revision":1}"#).unwrap();
        let upgraded = old.upgrade();
        assert_eq!(upgraded.protocol, Protocol::MasqueH2);
        assert_eq!(upgraded.ip_version, IpVersion::V4);
        assert_eq!(upgraded.revision, REVISION);
        let chosen: Settings = serde_json::from_str(r#"{"revision":2}"#).unwrap();
        assert!(!chosen.fragment);
    }

    #[test]
    fn only_the_scan_is_forced() {
        let chosen: Settings = serde_json::from_str(
            r#"{"scan_mode":"ironclad","noize":"gfw","fragment":true,"pinned_peer":"1.2.3.4:5","auto_tune":false,"revision":2}"#,
        )
        .unwrap();
        let auto = chosen.automatic();
        assert_eq!(auto.scan_mode, ScanMode::Smart);
        assert!(!auto.auto_tune && auto.fragment && auto.pinned_peer == "1.2.3.4:5");
        assert_eq!(auto.protocol, Protocol::MasqueH2, "a save cannot switch the transport");
        assert!(Settings::default().auto_tune, "a fresh install starts automatic");
    }

    #[test]
    fn missing_fields_take_their_defaults() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.protocol, Protocol::MasqueH2);
        assert_eq!(settings.socks_port, 1819);
        assert_eq!(settings.ip_version, IpVersion::V4);
    }
}
