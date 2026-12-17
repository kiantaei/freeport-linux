//! Keeps a held session honest. A tunnel can stop carrying traffic while the
//! core's process looks perfectly alive, so it is checked by opening a real
//! connection through it every so often.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::Engine;
use crate::net::ports;

/// Why a session ends when the tunnel itself stopped carrying.
pub(super) const TUNNEL_STOPPED: &str = "the tunnel stopped carrying traffic";
/// How often a connection is opened through the tunnel.
const PROBE_EVERY: Duration = Duration::from_secs(15);
/// After a miss the next probe comes sooner, so a dead hop is found in
/// seconds rather than minutes.
const RETRY_AFTER_MISS: Duration = Duration::from_secs(5);
/// Misses in a row before the tunnel counts as dead: ~45s on a slow line.
const TUNNEL_MISSES: u32 = 3;

/// The probes of one held session.
pub(super) struct Watch {
    inner: u16,
    next_probe: Instant,
    tunnel_misses: u32,
    moved: u64,
}

impl Watch {
    pub fn new(inner: u16) -> Watch {
        Watch { inner, next_probe: Instant::now() + PROBE_EVERY, tunnel_misses: 0, moved: 0 }
    }
}

impl Engine {
    /// One round of checks. Returns why the session has to end, if it does.
    pub(super) async fn check_health(self: &Arc<Self>, watch: &mut Watch) -> Option<String> {
        if Instant::now() < watch.next_probe {
            return None;
        }
        watch.next_probe = Instant::now() + PROBE_EVERY;

        // Over 64 KB came in since the last probe: the tunnel is busy, and a
        // probe that timed out behind that traffic says nothing about it.
        let moved = self.front.stats().down.load(std::sync::atomic::Ordering::Relaxed);
        let busy = moved.saturating_sub(watch.moved) > 64 * 1024;
        watch.moved = moved;
        // Real data from outside Cloudflare, not just a granted CONNECT to it.
        if !ports::reaches(watch.inner).await {
            if busy {
                watch.tunnel_misses = 0;
                return None;
            }
            watch.tunnel_misses += 1;
            watch.next_probe = Instant::now() + RETRY_AFTER_MISS;
            log::warn!(target: "freeport", "[-] the tunnel did not carry a test connection ({}/{TUNNEL_MISSES})", watch.tunnel_misses);
            if watch.tunnel_misses >= TUNNEL_MISSES {
                return Some(TUNNEL_STOPPED.to_string());
            }
            return None;
        }
        watch.tunnel_misses = 0;
        None
    }
}
