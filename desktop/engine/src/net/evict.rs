//! Freeing a local port another program holds, usually another VPN client
//! left listening on the ports Freeport uses.

use std::process::Command;
use std::time::Duration;

use super::ports;

/// A program listening on one of our ports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub name: String,
}

/// Stops whatever listens on `port`, then waits for the port to come free.
/// Returns the programs it stopped; never touches this process or the system.
pub async fn evict(port: u16) -> Vec<Holder> {
    let own = std::process::id();
    let holders: Vec<Holder> = holders(port).into_iter().filter(|h| h.pid != own && !is_system(h.pid)).collect();
    for holder in &holders {
        log::warn!(target: "freeport", "[*] port {port} is held by {} (pid {}); stopping it", holder.name, holder.pid);
        stop(holder.pid, false);
    }
    if !holders.is_empty() && !ports::await_released(port, Duration::from_secs(3)).await {
        holders.iter().for_each(|holder| stop(holder.pid, true));
        ports::await_released(port, Duration::from_secs(3)).await;
    }
    holders
}

fn is_system(pid: u32) -> bool {
    // 0 and 1 are the kernel and init.
    pid <= 1
}

/// The listeners on `port`.
pub fn holders(port: u16) -> Vec<Holder> {
    let mut pids = listening_pids(port);
    pids.sort_unstable();
    pids.dedup();
    pids.into_iter().map(|pid| Holder { pid, name: name_of(pid) }).collect()
}

#[cfg(unix)]
fn listening_pids(port: u16) -> Vec<u32> {
    let lsof = Command::new("lsof").args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"]).output();
    match lsof {
        // lsof ran; exit 1 with no output just means nothing listens.
        Ok(out) => parse_pids(&String::from_utf8_lossy(&out.stdout)),
        // No lsof on the system: Linux ships `ss`, which reads the same kernel tables.
        Err(_) => {
            let out = Command::new("ss").args(["-H", "-lptn", &format!("sport = :{port}")]).output();
            match out {
                Ok(out) => parse_ss(&String::from_utf8_lossy(&out.stdout)),
                Err(_) => Vec::new(),
            }
        }
    }
}

/// Picks the pids out of `ss -lptn`'s `users:(("name",pid=123,fd=5),...)` columns.
#[cfg(unix)]
fn parse_ss(text: &str) -> Vec<u32> {
    text.lines()
        .filter_map(|line| line.split("users:(").nth(1))
        .flat_map(|users| users.split(','))
        .filter_map(|part| part.trim().strip_prefix("pid="))
        .filter_map(|rest| rest.split(')').next()?.trim().parse().ok())
        .collect()
}

#[cfg(unix)]
fn parse_pids(text: &str) -> Vec<u32> {
    text.lines().filter_map(|line| line.trim().parse().ok()).collect()
}

#[cfg(unix)]
fn name_of(pid: u32) -> String {
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().rsplit('/').next().unwrap_or("").to_string())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "another program".into())
}

#[cfg(windows)]
fn name_of(pid: u32) -> String {
    let filter = format!("PID eq {pid}");
    hidden(Command::new("tasklist").args(["/FI", &filter, "/NH", "/FO", "CSV"]))
        .output()
        .ok()
        .and_then(|out| {
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            text.split(',').next().map(|first| first.trim().trim_matches('"').to_string())
        })
        .filter(|name| !name.is_empty() && !name.starts_with("INFO"))
        .unwrap_or_else(|| "another program".into())
}

#[cfg(unix)]
fn stop(pid: u32, force: bool) {
    let Ok(pid) = i32::try_from(pid) else { return };
    // SAFETY: a plain signal to a process found listening on our port.
    unsafe { libc::kill(pid, if force { libc::SIGKILL } else { libc::SIGTERM }) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_processes_are_never_stopped() {
        assert!(is_system(0));
        assert!(is_system(1));
        assert!(!is_system(std::process::id().max(2)));
    }

    #[cfg(unix)]
    #[test]
    fn ss_columns_yield_every_pid_of_a_socket() {
        let text = concat!(
            "LISTEN 0  128  0.0.0.0:1819  0.0.0.0:*  ",
            "users:((\"some-vpn\",pid=4021,fd=5),(\"another\",pid=77,fd=6))\n",
            "LISTEN 0  128  [::]:1819  [::]:*  users:((\"some-vpn\",pid=4021,fd=7))\n",
        );
        assert_eq!(parse_ss(text), vec![4021, 77, 4021]);
        assert_eq!(parse_ss(""), Vec::<u32>::new());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_listener_is_found_by_its_port() {
        let _serial = crate::net::serial();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let found = holders(port);
        assert!(found.iter().any(|h| h.pid == std::process::id()), "{found:?}");
        // Our own process is never evicted.
        assert!(evict(port).await.is_empty());
    }
}
