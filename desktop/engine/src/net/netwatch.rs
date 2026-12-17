//! Which real network this computer is on, as a fingerprint that changes when
//! it moves (Wi-Fi to Ethernet, another Wi-Fi, a phone's hotspot).
//!
//! A WARP tunnel over UDP keeps sending from the old network after a switch
//! and sits dead until the health check gives up on it, so the session is
//! started over when this changes. Freeport's own TUN interface and other
//! virtual ones are left out, or bringing the tunnel up would count as a switch.

/// The IPv4 addresses of the real interfaces that are up, sorted; None when
/// they cannot be read, so an unreadable state never triggers a reconnect.
pub fn fingerprint() -> Option<String> {
    let mut found = platform::addresses()?;
    found.retain(|(name, ip)| is_real(name, *ip));
    found.sort();
    found.dedup();
    Some(found.iter().map(|(name, ip)| format!("{name}={ip}")).collect::<Vec<_>>().join(","))
}

/// A stable name for the network this computer is on: each real interface
/// with its /24, so a new address from the same router keeps the name.
/// Empty when the interfaces cannot be read.
pub fn network_id() -> String {
    let Some(mut found) = platform::addresses() else { return String::new() };
    found.retain(|(name, ip)| is_real(name, *ip));
    let mut nets: Vec<String> = found
        .iter()
        .map(|(name, ip)| {
            let o = ip.octets();
            format!("{name}@{}.{}.{}", o[0], o[1], o[2])
        })
        .collect();
    nets.sort();
    nets.dedup();
    nets.join(",")
}

/// The TUN interface Freeport starts lives in 172.19.0.0/30.
fn is_real(name: &str, ip: std::net::Ipv4Addr) -> bool {
    const VIRTUAL: [&str; 9] = ["lo", "utun", "tun", "awdl", "llw", "bridge", "anpi", "ap", "gif"];
    let octets = ip.octets();
    !ip.is_loopback()
        && !ip.is_link_local()
        && !(octets[0] == 172 && octets[1] == 19 && octets[2] == 0)
        && !VIRTUAL.iter().any(|prefix| name.starts_with(prefix))
        && !name.to_ascii_lowercase().contains("wintun")
        && !name.to_ascii_lowercase().contains("sing")
}

#[cfg(unix)]
mod platform {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    pub fn addresses() -> Option<Vec<(String, Ipv4Addr)>> {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs fills `head` with a list freed by freeifaddrs below.
        if unsafe { libc::getifaddrs(&mut head) } != 0 {
            return None;
        }
        let mut found = Vec::new();
        let mut cursor = head;
        while !cursor.is_null() {
            // SAFETY: `cursor` walks the list getifaddrs returned, which stays valid until freed.
            let entry = unsafe { &*cursor };
            cursor = entry.ifa_next;
            let flags = entry.ifa_flags as libc::c_int;
            let up = flags & libc::IFF_UP != 0 && flags & libc::IFF_RUNNING != 0;
            if !up || entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
                continue;
            }
            // SAFETY: checked non-null above; the family says how to read it.
            let family = unsafe { (*entry.ifa_addr).sa_family } as libc::c_int;
            if family != libc::AF_INET {
                continue;
            }
            // SAFETY: an AF_INET address is a sockaddr_in.
            let raw = unsafe { (*(entry.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr };
            // SAFETY: ifa_name is a NUL-terminated C string, checked non-null above.
            let name = unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy().into_owned();
            found.push((name, Ipv4Addr::from(u32::from_be(raw))));
        }
        // SAFETY: frees exactly the list getifaddrs allocated.
        unsafe { libc::freeifaddrs(head) };
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn freeports_own_tun_and_virtual_interfaces_are_left_out() {
        assert!(!is_real("utun4", Ipv4Addr::new(172, 19, 0, 1)));
        assert!(!is_real("en0", Ipv4Addr::new(172, 19, 0, 1)));
        assert!(!is_real("lo0", Ipv4Addr::LOCALHOST));
        assert!(!is_real("awdl0", Ipv4Addr::new(169, 254, 3, 1)));
        assert!(!is_real("wintun", Ipv4Addr::new(10, 0, 0, 2)));
        assert!(is_real("en0", Ipv4Addr::new(192, 168, 1, 23)));
        assert!(is_real("Wi-Fi", Ipv4Addr::new(10, 0, 0, 5)));
    }

    #[test]
    fn this_machine_has_a_fingerprint() {
        assert!(fingerprint().is_some());
    }
}
