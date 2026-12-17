//! The proxy apps talk to: one SOCKS5 listener on a fixed port.
//!
//! Whatever carries the session behind it — the core's own SOCKS port — moves
//! to a fresh port on every reconnect. The front port never moves, so a
//! client set once keeps working, and every byte passes one place where it
//! can be counted.

use std::net::IpAddr;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

#[derive(Default)]
pub struct Stats {
    pub up: AtomicU64,
    pub down: AtomicU64,
    pub open: AtomicU64,
}

/// The state every relayed connection works on, shared with the accept task.
struct Inner {
    upstream: AtomicU16,
    stats: Stats,
    port: AtomicU16,
}

/// Owns the SOCKS5 listener for as long as it lives; dropping it stops
/// accepting, and connections already open carry on.
pub struct Front {
    inner: Arc<Inner>,
    task: Option<JoinHandle<()>>,
}

impl Drop for Front {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Front {
    /// Binds the SOCKS5 port on `host`; nothing is carried until
    /// [`Front::point_at`].
    pub async fn bind(host: IpAddr, socks_port: u16) -> Result<Front> {
        let listener = listen(host, socks_port).await?;
        let port = listener.local_addr()?.port();
        let inner = Arc::new(Inner {
            upstream: AtomicU16::new(0),
            stats: Stats::default(),
            port: AtomicU16::new(port),
        });
        let task = tokio::spawn(serve(listener, inner.clone()));
        Ok(Front { inner, task: Some(task) })
    }

    /// The SOCKS5 port being listened on.
    pub fn port(&self) -> u16 {
        self.inner.port.load(Ordering::SeqCst)
    }

    /// The byte counters of the relayed connections.
    pub fn stats(&self) -> &Stats {
        &self.inner.stats
    }

    /// Sends new connections to the SOCKS5 proxy on this local port; 0 refuses them.
    pub fn point_at(&self, port: u16) {
        self.inner.upstream.store(port, Ordering::SeqCst);
    }

    pub fn upstream(&self) -> u16 {
        self.inner.upstream.load(Ordering::SeqCst)
    }
}

async fn listen(host: IpAddr, port: u16) -> Result<TcpListener> {
    TcpListener::bind((host, port))
        .await
        .with_context(|| format!("{host}:{port} is taken; is another Freeport or proxy running?"))
}

async fn serve(listener: TcpListener, inner: Arc<Inner>) {
    loop {
        let Ok((client, _)) = listener.accept().await else { continue };
        let inner = inner.clone();
        tokio::spawn(async move {
            let port = inner.upstream.load(Ordering::SeqCst);
            if port == 0 {
                return;
            }
            let _ = client.set_nodelay(true);
            inner.stats.open.fetch_add(1, Ordering::Relaxed);
            let outcome = relay_socks(client, port, &inner.stats).await;
            inner.stats.open.fetch_sub(1, Ordering::Relaxed);
            if let Err(e) = outcome {
                log::debug!(target: "freeport", "[-] proxy connection ended: {e:#}");
            }
        });
    }
}

/// SOCKS5 speaks the same protocol on both sides, so it is passed through untouched.
async fn relay_socks(client: TcpStream, port: u16, stats: &Stats) -> Result<()> {
    let upstream = TcpStream::connect(("127.0.0.1", port)).await.context("the tunnel's proxy is not answering")?;
    let _ = upstream.set_nodelay(true);
    splice(client, upstream, stats).await
}

async fn splice(client: TcpStream, upstream: TcpStream, stats: &Stats) -> Result<()> {
    let (client_read, client_write) = client.into_split();
    let (upstream_read, upstream_write) = upstream.into_split();
    let up = pump(client_read, upstream_write, &stats.up);
    let down = pump(upstream_read, client_write, &stats.down);
    // Either side closing ends both: a half-open proxy connection only leaks.
    tokio::select! {
        r = up => r,
        r = down => r,
    }
}

async fn pump<R, W>(mut from: R, mut to: W, counter: &AtomicU64) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 32 * 1024];
    loop {
        let n = from.read(&mut buffer).await?;
        if n == 0 {
            let _ = to.shutdown().await;
            return Ok(());
        }
        to.write_all(&buffer[..n]).await?;
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod bind_tests {
    use super::*;
    use crate::net::ports;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn the_front_holds_its_port_and_stays_put() {
        let _serial = crate::net::serial();
        let socks = ports::free_from(43_100).unwrap();
        let front = Front::bind(IpAddr::from(Ipv4Addr::LOCALHOST), socks).await.unwrap();
        assert_eq!(front.port(), socks);
        assert!(!ports::is_free(socks));
        drop(front);
        assert!(ports::await_released(socks, std::time::Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn a_taken_port_is_an_error_not_a_crash() {
        let _serial = crate::net::serial();
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = holder.local_addr().unwrap().port();
        assert!(Front::bind(IpAddr::from(Ipv4Addr::LOCALHOST), taken).await.is_err());
    }
}
