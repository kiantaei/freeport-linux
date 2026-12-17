//! One connection attempt, from scan to the moment the tunnel drops. There
//! is one transport — MASQUE H2 — so an attempt is: the last good edge if it
//! is remembered, a scan otherwise, then the tunnel and the health watch.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use warp::account::Identity;
use warp::api::{Cancel, Endpoint};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::board::{self, SharedEdge, SLOW_KBPS};
use super::core::CoreJob;
use super::health::Watch;
use super::{native_exit, tuner, upgrade, Engine, Outcome, Phase, Status};
use crate::model::Protocol;
use crate::net::{exit, ports};
use crate::settings::Settings;

/// The core's own SOCKS port is searched for from here, out of the way of
/// the front port apps are pointed at.
const INNER_BASE: u16 = 41_819;

/// The region-unlock relay's ports are searched for from here, above the
/// tunnel's own range so the two never meet.
const RELAY_BASE: u16 = 42_819;

const TUNNEL_STARTUP: Duration = Duration::from_secs(75);
/// A good edge on a slow line still takes a few seconds of TCP and TLS.
const REMEMBERED_STARTUP: Duration = Duration::from_secs(15);
const PORT_RELEASE: Duration = Duration::from_millis(1_500);
const POLL: Duration = Duration::from_secs(1);
const LATENCY_EVERY: Duration = Duration::from_secs(15);
const LATENCY_KEPT: usize = 60;
const MAX_KNOWN_TRIES: usize = 2;
const SHARED_FETCH: Duration = Duration::from_secs(4);
/// Psiphon needs to find a server abroad, which can take a while.
const RELAY_STARTUP: Duration = Duration::from_secs(75);

/// Enough to see whether an edge carries video, cheap enough for every connection.
const JUDGE_BYTES: usize = 2_000_000;
const JUDGE_WINDOW: Duration = Duration::from_millis(2_500);
const DEAD_CHECK: Duration = Duration::from_secs(8);
const UPLOAD_BYTES: usize = 384 * 1024;
/// Below this an edge is never handed over, however long the search has been.
const DEAD_KBPS: u64 = 32;

/// Aborts a helper task when the attempt that started it ends.
struct Helper(JoinHandle<()>);

impl Drop for Helper {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Engine {
    pub(super) async fn attempt_once(self: &Arc<Self>, settings: &Settings) -> Outcome {
        let protocol = settings.protocol;
        self.update(|status| {
            *status = Status { phase: Phase::Preparing, protocol: Some(protocol), ..Status::default() }
        });
        if let Some(outcome) = self.open_upgrade().await {
            return outcome;
        }
        let tuned = self.tuned(settings);
        let settings = &tuned;
        self.core.apply_environment(settings);
        log::info!(
            target: "freeport",
            "[*] {} · scan {} · noize {} · ip {}",
            protocol.name(),
            settings.scan_mode.wire_for(protocol),
            settings.effective_noize().wire(),
            settings.ip_version.wire()
        );

        let identity = match self.core.identity(protocol).await {
            Ok(identity) => identity,
            Err(e) => return Outcome::failed(format!("identity: {e:#}")),
        };

        if settings.pinned_peer.trim().is_empty() {
            let shared = self.shared(protocol, settings).await;
            for (_, edge) in self.known(&[(protocol, shared)], settings).into_iter().take(MAX_KNOWN_TRIES) {
                let outcome = self.try_remembered(identity.clone(), edge.endpoint(), settings).await;
                if outcome.connected || outcome.rotate {
                    return outcome;
                }
            }
            self.cache.forget(protocol, settings.ip_version);
        }

        self.set_phase(Phase::Scanning, Some(protocol));
        log::info!(target: "freeport", "[*] scanning for a reachable edge");
        let skip = self.slow.lock().clone();
        let endpoint = match self.core.scan(&identity, settings, &skip, &Cancel::new()).await {
            Ok(endpoint) => endpoint,
            Err(e) => {
                // Counted against this recipe, so the tuner moves off one the network blocks.
                self.tuner.record(protocol, tuner::Recipe::of(settings), 0);
                return Outcome::failed(format!("scan: {e:#}"));
            }
        };
        log::info!(target: "freeport", "[+] edge {} answered in {}ms", endpoint.socket(), endpoint.rtt_ms);
        self.run_tunnel(identity, endpoint, settings, TUNNEL_STARTUP).await
    }

    /// `settings` with the obfuscation that has carried fastest here, when tuning is on.
    pub(super) fn tuned(&self, settings: &Settings) -> Settings {
        if !settings.auto_tune {
            return settings.clone();
        }
        let recipe = self.tuner.recipe_for(settings.protocol, settings.effective_noize());
        if recipe != tuner::Recipe::plain(settings.effective_noize()) {
            log::info!(target: "freeport", "[*] tuning: {} with {recipe:?}", settings.protocol.name());
        }
        Settings { noize: recipe.noize, masque_mtu: recipe.masque_mtu, fragment: settings.fragment || recipe.fragment, ..settings.clone() }
    }

    async fn shared(&self, protocol: Protocol, settings: &Settings) -> Vec<SharedEdge> {
        timeout(SHARED_FETCH, board::fetch(protocol, settings.ip_version, None)).await.unwrap_or_default()
    }

    /// The edges worth opening first: the shared fast ones, then this
    /// machine's own last good edge.
    fn known(&self, shared: &[(Protocol, Vec<SharedEdge>)], settings: &Settings) -> Vec<(Protocol, SharedEdge)> {
        let slow = self.slow.lock().clone();
        let mut measured: Vec<(Protocol, SharedEdge)> = shared
            .iter()
            .flat_map(|(p, edges)| edges.iter().map(move |e| (*p, *e)))
            .filter(|(_, e)| e.kbps >= SLOW_KBPS)
            .collect();
        measured.sort_by_key(|(_, e)| e.reel_ms());
        for (protocol, _) in shared {
            if let Some(e) = self.cache.recall(*protocol, settings.ip_version) {
                measured.push((*protocol, SharedEdge { addr: e.ip, port: e.port, rtt: e.rtt_ms, kbps: 0, up: 0 }));
            }
        }
        let mut seen = std::collections::HashSet::new();
        // An IPv6 edge on a line without IPv6 fails at once and costs a try;
        // IPv4-only anyway, so the v6 ones never carry.
        measured
            .into_iter()
            .filter(|(_, e)| e.addr.is_ipv4())
            .filter(|(p, e)| !slow.contains(&e.endpoint().socket()) && seen.insert((*p, e.endpoint().socket())))
            .collect()
    }

    async fn try_remembered(
        self: &Arc<Self>,
        identity: Arc<Identity>,
        endpoint: Endpoint,
        settings: &Settings,
    ) -> Outcome {
        log::info!(target: "freeport", "[*] trying the last good {} edge {} first", settings.protocol.name(), endpoint.socket());
        let outcome = self.run_tunnel(identity, endpoint, settings, REMEMBERED_STARTUP).await;
        if !outcome.connected {
            log::warn!(target: "freeport", "[-] {} did not come back ({}), scanning instead", endpoint.socket(), outcome.reason);
        }
        outcome
    }

    async fn run_tunnel(
        self: &Arc<Self>,
        identity: Arc<Identity>,
        endpoint: Endpoint,
        settings: &Settings,
        startup: Duration,
    ) -> Outcome {
        let outcome = self.open_tunnel(identity, endpoint, settings, startup).await;
        // The edge answered and then nothing came through: counted against
        // this disguise on this network, so the next try steps it up.
        if !outcome.connected && !outcome.rotate && !refused(&outcome.reason) {
            self.tuner.record(settings.protocol, tuner::Recipe::of(settings), 0);
        }
        // An edge that refuses the tunnel outright (an H2 edge answering
        // CONNECT-IP with an error status) will refuse it again; skip it.
        if !outcome.connected && refused(&outcome.reason) {
            log::warn!(target: "freeport", "[-] {} refused the tunnel; leaving it out", endpoint.socket());
            self.slow.lock().insert(endpoint.socket());
            self.cache.forget(settings.protocol, settings.ip_version);
        }
        outcome
    }

    async fn open_tunnel(
        self: &Arc<Self>,
        identity: Arc<Identity>,
        endpoint: Endpoint,
        settings: &Settings,
        startup: Duration,
    ) -> Outcome {
        let Some(port) = ports::free_from(INNER_BASE) else {
            return Outcome::failed("no free local port for the tunnel");
        };
        self.update(|status| {
            status.phase = Phase::Connecting;
            status.protocol = Some(settings.protocol);
            status.endpoint = Some(endpoint);
        });
        log::info!(target: "freeport", "[*] opening {} tunnel to {}", settings.protocol.name(), endpoint.socket());
        let job = self.core.start_tunnel(identity, endpoint, settings, port).await;
        let outcome = self.serve(job, Some(endpoint), settings, port, startup).await;
        ports::await_released(port, PORT_RELEASE).await;
        outcome
    }

    /// Waits for the core's proxy to accept, then holds the session.
    async fn serve(
        self: &Arc<Self>,
        mut job: CoreJob,
        endpoint: Option<Endpoint>,
        settings: &Settings,
        port: u16,
        startup: Duration,
    ) -> Outcome {
        tokio::select! {
            ready = ports::await_carrying(port, startup) => {
                if !ready {
                    return Outcome::failed(format!("the tunnel did not come up within {}s", startup.as_secs()));
                }
            }
            reason = job.outcome() => return Outcome::failed(format!("tunnel: {reason}")),
        }
        self.hold(job, endpoint, settings, port).await
    }

    async fn hold(
        self: &Arc<Self>,
        mut job: CoreJob,
        endpoint: Option<Endpoint>,
        settings: &Settings,
        inner: u16,
    ) -> Outcome {
        // The tunnel carried a test connection, so the edge is worth coming
        // back to even if the speed judge has not finished.
        let pinned = !settings.pinned_peer.trim().is_empty();
        if let (Some(endpoint), false) = (endpoint, pinned) {
            // Speed is checked before the proxy is handed over, so a slow
            // edge is swapped while the status still says connecting.
            self.judged_kbps.store(u64::MAX, Ordering::SeqCst);
            if let Some(verdict) = self.judge(settings, endpoint, inner).await {
                return Outcome { reason: verdict.reason, held: Duration::ZERO, connected: false, rotate: !verdict.dead };
            }
            self.cache.remember(settings.protocol, settings.ip_version, endpoint);
        }
        // A Psiphon that does not come up says nothing about the tunnel under
        // it, which just carried the judge's download: dropping it sent the
        // reconnect round again, burning good edges, while Psiphon failed the
        // same way each time. The tunnel stays; only the exit is Cloudflare's.
        let relayed = match self.start_relay(settings, inner).await {
            Ok(relayed) => relayed,
            Err(reason) => {
                log::warn!(target: "freeport", "[-] {reason}; staying connected without region unlock");
                None
            }
        };
        let carry = relayed.unwrap_or(inner);
        self.front.point_at(carry);
        let since = Instant::now();
        self.update(|status| {
            status.phase = Phase::Connected;
            status.since = Some(since);
            status.relayed = relayed.is_some();
            status.endpoint = endpoint;
        });
        let via = endpoint.map(|e| format!(" via {}", e.socket())).unwrap_or_default();
        log::info!(target: "freeport", "[+] connected{via}");
        log::info!(target: "freeport", "[*] SOCKS5 listening on {}", self.front.port());

        let _checks = Helper(tokio::spawn(self.clone().watch_exit(settings.clone(), inner, relayed)));
        let _scout = (endpoint.is_some() && !pinned)
            .then(|| Helper(tokio::spawn(self.clone().scout(settings.clone(), endpoint.unwrap(), inner))));
        let kbps = self.judged_kbps.load(Ordering::SeqCst);
        let _upgrade = match endpoint {
            Some(current) if !pinned && kbps < SLOW_KBPS && self.may_upgrade() => {
                log::info!(target: "freeport", "[*] connected on a slow edge ({kbps} KB/s); looking for a faster one in the background");
                Some(Helper(tokio::spawn(self.clone().look_for_upgrade(settings.clone(), current, kbps))))
            }
            _ => None,
        };

        let mut watch = Watch::new(inner, relayed);
        let reason = loop {
            tokio::time::sleep(POLL).await;
            if job.is_finished() {
                break job.outcome().await;
            }
            if let Some(reason) = self.check_health(&mut watch).await {
                break reason;
            }
            if self.upgrade_to.lock().is_some() {
                break upgrade::UPGRADE_READY.to_string();
            }
        };
        let upgrading = reason == upgrade::UPGRADE_READY;
        let held = since.elapsed();
        let tunnel_died = job.is_finished() || reason == super::health::TUNNEL_STOPPED;
        if let (Some(endpoint), true) = (endpoint, held < super::STABLE && tunnel_died) {
            // An edge whose tunnel dies within seconds is not one to hurry
            // back to.
            self.cache.forget(settings.protocol, settings.ip_version);
            self.slow.lock().insert(endpoint.socket());
            log::warn!(target: "freeport", "[-] {} dropped {}s in", settings.protocol.name(), held.as_secs());
        }
        self.front.point_at(0);
        if relayed.is_some() {
            self.relay.stop().await;
        }
        // A swap onto a faster edge goes straight to the next attempt.
        Outcome { reason, held, connected: true, rotate: upgrading }
    }

    /// Opens the faster edge found during the last session, if there is one.
    async fn open_upgrade(self: &Arc<Self>) -> Option<Outcome> {
        let found = self.upgrade_to.lock().take()?;
        self.upgrades.fetch_add(1, Ordering::SeqCst);
        let identity = self.core.identity(found.settings.protocol).await.ok()?;
        self.core.apply_environment(&found.settings);
        let outcome = self.try_remembered(identity, found.endpoint, &found.settings).await;
        (outcome.connected || outcome.rotate).then_some(outcome)
    }

    /// Measures the edge through the fresh tunnel; Some(reason) when it is
    /// too slow for video. The upload is measured and the edge shared in
    /// the background, so the connection is not held up by it.
    async fn judge(self: &Arc<Self>, settings: &Settings, endpoint: Endpoint, port: u16) -> Option<Verdict> {
        let first = board::measure(port, JUDGE_BYTES, JUDGE_WINDOW, 0).await;
        // A second, longer look before the edge counts as dead: slow lines take seconds to the first byte.
        let measured = match if first.is_ok() { first } else { board::measure(port, JUDGE_BYTES, DEAD_CHECK, 0).await } {
            Ok(measured) => measured,
            Err(e) => {
                log::warn!(target: "freeport", "[-] could not measure {}: {e:#}", endpoint.socket());
                // The tunnel came up and a download did not: a network that
                // lets the handshake by and drops the data. Held as connected,
                // it would only be found dead by the health check later.
                self.slow.lock().insert(endpoint.socket());
                self.cache.forget(settings.protocol, settings.ip_version);
                return Some(Verdict::dead(format!("{} opened but carried no data", endpoint.socket())));
            }
        };
        log::info!(
            target: "freeport",
            "[*] {} delivers {} KB/s, first byte in {}ms",
            endpoint.socket(), measured.kbps, measured.first_byte_ms
        );
        // A trickle is not a connection: at 16 KB/s an H2 edge counted as
        // connected while Telegram and Instagram never loaded.
        if measured.kbps < DEAD_KBPS {
            self.slow.lock().insert(endpoint.socket());
            self.cache.forget(settings.protocol, settings.ip_version);
            return Some(Verdict::dead(format!("{} carries only {} KB/s, too little to use", endpoint.socket(), measured.kbps)));
        }
        // The speed test is Cloudflare's own server; an edge can pass it and
        // still carry nothing to Telegram or Instagram.
        if !ports::reaches(port).await {
            self.slow.lock().insert(endpoint.socket());
            self.cache.forget(settings.protocol, settings.ip_version);
            return Some(Verdict::dead(format!("{} reaches Cloudflare but not the rest of the internet", endpoint.socket())));
        }
        let tested = SharedEdge { addr: endpoint.ip, port: endpoint.port, rtt: measured.first_byte_ms, kbps: measured.kbps, up: 0 };
        let protocol = settings.protocol;
        let ip = settings.ip_version;
        tokio::spawn(async move {
            let up = board::measure(port, 0, Duration::ZERO, UPLOAD_BYTES).await.map(|m| m.up).unwrap_or(0);
            board::report(protocol, ip, SharedEdge { up, ..tested }, Some(port)).await;
            // Refreshes the kept list through the tunnel for the next start.
            let _ = board::fetch(protocol, ip, Some(port)).await;
        });
        self.tuner.record(settings.protocol, tuner::Recipe::of(&settings), measured.kbps);
        self.judged_kbps.store(measured.kbps, Ordering::SeqCst);
        None
    }

    /// Starts Psiphon behind the tunnel when region unlock is on, and returns
    /// the port it serves on, or why it did not come up.
    async fn start_relay(&self, settings: &Settings, inner: u16) -> Result<Option<u16>, String> {
        if !settings.region_unlock {
            return Ok(None);
        }
        if native_exit::covers(settings) {
            log::info!(target: "freeport", "[*] the tunnel itself exits in {}; no relay behind it", settings.exit_country);
            return Ok(None);
        }
        self.set_phase(Phase::Unlocking, None);
        let port = ports::free_from(RELAY_BASE).ok_or("no free local port for region unlock")?;
        match self.relay.start(inner, port, &settings.exit_country, RELAY_STARTUP).await {
            Ok(()) => Ok(Some(port)),
            Err(e) => {
                self.relay.stop().await;
                Err(format!("region unlock did not come up: {e:#}"))
            }
        }
    }

    /// Looks up the exit, moves Psiphon off a refused country, asks Claude
    /// whether it would serve, then keeps measuring latency.
    async fn watch_exit(self: Arc<Self>, settings: Settings, inner: u16, relayed: Option<u16>) {
        let carry = relayed.unwrap_or(inner);
        let mut trace = exit::trace(carry).await.ok();

        let refused = trace.as_ref().is_some_and(|t| crate::model::is_refused(&t.country));
        if let (true, Some(port)) = (refused, relayed) {
            if settings.exit_country.is_empty() {
                let country = trace.as_ref().map(|t| t.country.clone()).unwrap_or_default();
                log::warn!(target: "freeport", "[-] psiphon exits in {country}, which services refuse; moving to {}", crate::model::FALLBACK_EXIT);
                self.set_phase(Phase::Unlocking, None);
                match self.relay.start(inner, port, crate::model::FALLBACK_EXIT, RELAY_STARTUP).await {
                    Ok(()) => trace = exit::trace(carry).await.ok(),
                    Err(e) => log::warn!(target: "freeport", "[-] could not move the exit: {e:#}"),
                }
                self.set_phase(Phase::Connected, None);
            }
        }

        if let Some(found) = &trace {
            let note = if relayed.is_some() { " (region unlock)" } else { "" };
            log::info!(target: "freeport", "[*] exit {} {} · colo {}{note}", crate::model::flag(&found.country), found.country, found.colo);
        }
        let claude = exit::claude(carry).await.ok();
        match claude {
            Some(exit::ClaudeReach::Open) => log::info!(target: "freeport", "[+] Claude answers from this exit"),
            Some(exit::ClaudeReach::Refused) => log::warn!(target: "freeport", "[-] Claude refuses this exit's region"),
            None => {}
        }
        self.update(|status| {
            status.exit = trace;
            status.claude = claude;
        });

        loop {
            if let Ok(ms) = exit::latency(carry).await {
                self.update(|status| {
                    status.latency.push(ms);
                    let excess = status.latency.len().saturating_sub(LATENCY_KEPT);
                    status.latency.drain(..excess);
                });
            }
            tokio::time::sleep(LATENCY_EVERY).await;
        }
    }
}

/// Why `judge` passed over an edge; `dead` when it carried nothing at all.
struct Verdict {
    reason: String,
    dead: bool,
}

impl Verdict {
    fn dead(reason: String) -> Self {
        Self { reason, dead: true }
    }
}

/// Whether the core said the edge refused the tunnel itself (an error
/// status to CONNECT-IP), as opposed to not answering.
fn refused(reason: &str) -> bool {
    reason.split("connect-ip status").skip(1).any(|rest| {
        let code = rest.trim_start_matches([':', ' ']);
        code.len() >= 3 && matches!(code.as_bytes()[0], b'4' | b'5') && code.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
    })
}

#[cfg(test)]
mod refused_tests {
    #[test]
    fn an_error_status_is_a_refusal_and_silence_is_not() {
        assert!(super::refused("tunnel: h2 connect-ip status 400 Bad Request"));
        assert!(super::refused("[h2] connect-ip status: 403"));
        assert!(!super::refused("connect-ip status: 200"));
        assert!(!super::refused("the tunnel did not come up within 15s"));
    }
}
