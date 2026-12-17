//! Drives one session: route discovery, the MASQUE H2 tunnel, and the
//! reconnect loop around it. The CLI watches [`Status`] and calls
//! [`Engine::connect`] / [`Engine::disconnect`].

mod attempt;
mod board;
mod cache;
mod native_exit;
mod relay;
mod scout;
mod upgrade;
mod core;
mod health;
pub(crate) mod tuner;

use std::sync::Arc;
use std::time::{Duration, Instant};

use warp::api::Endpoint;
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::model::Protocol;
use crate::net::exit::{ClaudeReach, Trace};
use crate::net::front::Front;
use crate::settings::Settings;

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Idle,
    Preparing,
    Scanning,
    Connecting,
    /// Bringing the region-unlock relay up behind the tunnel.
    Unlocking,
    Connected,
    Reconnecting { attempt: u32, reason: String },
    Disconnecting,
}

impl Phase {
    pub fn is_engaged(&self) -> bool {
        !matches!(self, Phase::Idle)
    }
}

#[derive(Debug, Clone)]
pub struct Status {
    pub phase: Phase,
    /// The protocol carrying (or about to carry) the session.
    pub protocol: Option<Protocol>,
    pub endpoint: Option<Endpoint>,
    pub since: Option<Instant>,
    pub exit: Option<Trace>,
    pub claude: Option<ClaudeReach>,
    /// A region-unlock relay is carrying the traffic behind the tunnel.
    pub relayed: bool,
    /// Round trips through the whole session, newest last.
    pub latency: Vec<u64>,
}

impl Default for Status {
    fn default() -> Self {
        Status {
            phase: Phase::Idle,
            protocol: None,
            endpoint: None,
            since: None,
            exit: None,
            claude: None,
            relayed: false,
            latency: Vec::new(),
        }
    }
}

const NETWORK_POLL: std::time::Duration = std::time::Duration::from_secs(3);
const NETWORK_SETTLE: std::time::Duration = std::time::Duration::from_millis(1500);

/// Stops the network watcher with the session that started it.
struct NetworkWatch(JoinHandle<()>);

impl Drop for NetworkWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct Engine {
    pub front: Front,
    status: watch::Sender<Status>,
    session: Mutex<Option<JoinHandle<()>>>,
    /// Serialises connect and disconnect, so quick presses cannot leave
    /// two sessions alive.
    control: tokio::sync::Mutex<()>,
    pub(crate) core: core::Core,
    pub(crate) cache: cache::EndpointCache,
    /// The region-unlock relay: Psiphon behind the tunnel for an exit
    /// outside Cloudflare. Idle until a session turns it on.
    pub(crate) relay: relay::Relay,
    /// Edges found too slow for video this session; scans and the shared
    /// list skip them.
    pub(crate) slow: Mutex<std::collections::HashSet<std::net::SocketAddr>>,
    /// A faster edge found while a slow one carries the session; the next
    /// attempt opens it first.
    pub(crate) upgrade_to: Mutex<Option<upgrade::Upgrade>>,
    /// Swaps onto a faster edge this session.
    pub(crate) upgrades: std::sync::atomic::AtomicU32,
    /// What the last judged edge carried, in KB/s.
    pub(crate) judged_kbps: std::sync::atomic::AtomicU64,
    pub(crate) tuner: tuner::Tuner,
}

impl Engine {
    pub fn new(front: Front) -> Arc<Engine> {
        Arc::new(Engine {
            front,
            status: watch::channel(Status::default()).0,
            session: Mutex::new(None),
            control: tokio::sync::Mutex::new(()),
            core: core::Core::default(),
            cache: cache::EndpointCache::load(),
            relay: relay::Relay::default(),
            slow: Mutex::new(Default::default()),
            upgrade_to: Mutex::new(None),
            upgrades: Default::default(),
            judged_kbps: Default::default(),
            tuner: if cfg!(test) { tuner::Tuner::default() } else { tuner::Tuner::load() },
        })
    }

    /// Starts the session over when the computer moves to another network
    /// while connected: a UDP tunnel keeps sending from the old one and would
    /// sit dead until the health check gave up on it.
    fn watch_network(self: Arc<Self>, settings: Settings) -> impl std::future::Future<Output = ()> + Send {
        async move { self.watch_network_loop(settings).await }
    }

    async fn watch_network_loop(self: Arc<Self>, settings: Settings) {
        let mut known = crate::net::netwatch::fingerprint();
        loop {
            tokio::time::sleep(NETWORK_POLL).await;
            let now = crate::net::netwatch::fingerprint();
            if now.is_none() || now == known {
                continue;
            }
            // A switch comes as several changes; act once it has settled.
            tokio::time::sleep(NETWORK_SETTLE).await;
            let settled = crate::net::netwatch::fingerprint();
            if settled != now {
                continue;
            }
            let empty = settled.as_deref() == Some("");
            known = settled;
            if empty || self.status.borrow().phase != Phase::Connected {
                continue;
            }
            log::info!(target: "freeport", "[*] the network changed; reconnecting on the new one");
            // Its own task: connecting ends this session, and this watcher with it.
            let engine = self.clone();
            let settings = settings.clone();
            // Boxed: the session this starts runs a watcher of its own.
            let again: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
                Box::pin(async move { engine.connect(settings).await });
            tokio::spawn(again);
            return;
        }
    }

    pub fn watch(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    pub(crate) fn update(&self, change: impl FnOnce(&mut Status)) {
        self.status.send_modify(change);
    }

    pub(crate) fn set_phase(&self, phase: Phase, protocol: Option<Protocol>) {
        self.update(|status| {
            status.phase = phase;
            if protocol.is_some() {
                status.protocol = protocol;
            }
        });
    }

    /// Starts a session with `settings`, replacing any that is running.
    pub async fn connect(self: &Arc<Self>, settings: Settings) {
        let _control = self.control.lock().await;
        self.stop_session().await;
        let engine = self.clone();
        let handle = tokio::spawn(async move { engine.run_session(settings).await });
        *self.session.lock() = Some(handle);
    }

    pub async fn disconnect(&self) {
        let _control = self.control.lock().await;
        self.stop_session().await;
    }

    async fn stop_session(&self) {
        let running = self.session.lock().take();
        let Some(handle) = running else { return };
        if !handle.is_finished() {
            self.set_phase(Phase::Disconnecting, None);
            handle.abort();
            let _ = handle.await;
            log::info!(target: "freeport", "[*] disconnected");
        }
        self.front.point_at(0);
        self.relay.stop().await;
        self.status.send_replace(Status::default());
    }

    async fn run_session(self: Arc<Self>, chosen: Settings) {
        let watcher: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            Box::pin(self.clone().watch_network(chosen.clone()));
        let _network = NetworkWatch(tokio::spawn(watcher));
        let mut attempt: u32 = 0;
        let mut rotations: u32 = 0;
        self.slow.lock().clear();
        *self.upgrade_to.lock() = None;
        self.upgrades.store(0, std::sync::atomic::Ordering::SeqCst);
        // MASQUE H2 is the only transport; there is nothing to fall back to,
        // so a failed attempt is retried on the same one after a backoff.
        loop {
            let outcome = self.attempt_once(&chosen).await;
            self.front.point_at(0);
            // A slow edge is swapped at once, while the status still says
            // connecting, rather than after a backoff.
            if outcome.rotate && rotations < MAX_ROTATIONS {
                rotations += 1;
                continue;
            }
            rotations = 0;

            if outcome.held >= STABLE {
                attempt = 0;
            }
            attempt += 1;
            let wait = (BACKOFF * 2u32.pow((attempt - 1).min(6))).min(MAX_BACKOFF);
            log::warn!(
                target: "freeport",
                "[-] {} — retrying in {}s (attempt {attempt})",
                outcome.reason,
                wait.as_secs()
            );
            self.update(|status| {
                *status = Status {
                    phase: Phase::Reconnecting { attempt, reason: outcome.reason.clone() },
                    protocol: Some(chosen.protocol),
                    ..Status::default()
                }
            });
            tokio::time::sleep(wait).await;
        }
    }
}

/// Why an attempt ended, and how long it carried traffic.
pub(crate) struct Outcome {
    pub reason: String,
    pub held: Duration,
    pub connected: bool,
    /// The edge came up but was too slow; try another straight away.
    pub rotate: bool,
}

impl Outcome {
    pub fn failed(reason: impl Into<String>) -> Outcome {
        Outcome { reason: reason.into(), held: Duration::ZERO, connected: false, rotate: false }
    }
}

const BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const STABLE: Duration = Duration::from_secs(30);
const MAX_ROTATIONS: u32 = 2;
