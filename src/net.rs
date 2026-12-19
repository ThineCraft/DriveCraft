//! Which network connection DriveCraft sends its traffic through.
//!
//! A computer with more than one connection normally uses whichever the operating
//! system prefers. DriveCraft can instead be told to send from a particular local
//! address, which makes its traffic leave through that connection and its gateway.
//! Nothing about the computer's own network settings is changed.

use std::net::IpAddr;
use std::sync::RwLock;

static BIND: RwLock<Option<IpAddr>> = RwLock::new(None);

pub fn set_bind_address(addr: Option<IpAddr>) {
    if let Ok(mut b) = BIND.write() {
        *b = addr;
    }
}

pub fn bind_address() -> Option<IpAddr> {
    BIND.read().ok().and_then(|b| *b)
}

/// One of this computer's network connections.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Link {
    /// The name the operating system shows, such as "Ethernet 3".
    pub name: String,
    pub address: IpAddr,
}

/// The connections DriveCraft could send through: those with a usable IPv4 address.
pub fn links() -> Vec<Link> {
    let mut out: Vec<Link> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => Some(Link {
                name: i.name,
                address: IpAddr::V4(v4),
            }),
            _ => None,
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The address the operating system would send from if left to choose. No traffic
/// is sent: a UDP socket is only asked which local address it would use.
pub fn system_choice() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    s.connect(("13.107.6.152", 443)).ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// What DriveCraft is sending through right now.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ActiveLink {
    /// True when the user picked it; false when the operating system chose.
    pub chosen: bool,
    pub address: Option<IpAddr>,
    pub name: Option<String>,
}

pub fn active_link() -> ActiveLink {
    let chosen = bind_address();
    let address = chosen.or_else(system_choice);
    let name = address.and_then(|a| links().into_iter().find(|l| l.address == a).map(|l| l.name));
    ActiveLink {
        chosen: chosen.is_some(),
        address,
        name,
    }
}

impl ActiveLink {
    /// For example "Ethernet 3 (192.168.1.9), chosen in DriveCraft".
    pub fn describe(&self) -> String {
        let who = if self.chosen { "chosen in DriveCraft" } else { "chosen by the system" };
        match (&self.name, &self.address) {
            (Some(n), Some(a)) => format!("{n} ({a}), {who}"),
            (None, Some(a)) => format!("{a}, {who}"),
            _ => "unknown".to_string(),
        }
    }
}

/// The starting point for every HTTP client DriveCraft creates.
pub fn client_builder() -> reqwest::ClientBuilder {
    let mut b = reqwest::Client::builder();
    if let Some(ip) = bind_address() {
        b = b.local_address(ip);
    }
    b
}

/// Like `client_builder`, for talking to one server. A server on this computer
/// (localhost, 127.x, ::1) is reached directly: a chosen connection's address can
/// never reach the loopback, so it is not used for one.
pub fn client_builder_for(server: &url::Url) -> reqwest::ClientBuilder {
    if is_loopback(server) {
        reqwest::Client::builder()
    } else {
        client_builder()
    }
}

fn is_loopback(server: &url::Url) -> bool {
    match server.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_servers_skip_the_chosen_connection() {
        let u = |s: &str| url::Url::parse(s).unwrap();
        assert!(is_loopback(&u("http://localhost:8800/")));
        assert!(is_loopback(&u("http://127.0.0.1:8800/")));
        assert!(is_loopback(&u("http://[::1]:8800/")));
        assert!(!is_loopback(&u("https://sharecraft.example.org/")));
        assert!(!is_loopback(&u("https://localhost.example.org/")));
        assert!(!is_loopback(&u("http://192.168.1.5/")));
    }
}
