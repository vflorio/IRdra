//! Network identity and state of the board: MAC address, hostname, link, IPv4 address.
//!
//! Its submodules: the Wi-Fi network the board joins, the settings kept in flash, and the mDNS
//! answers that let hosts find the board by name.

pub mod mdns;
pub mod settings;
pub mod wifi;

use core::fmt::{self, Write};
use core::net::Ipv4Addr;
use core::str::FromStr;

/// The MAC address of a network interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacAddress([u8; 6]);

impl MacAddress {
    pub const fn new(octets: [u8; 6]) -> Self {
        Self(octets)
    }

    /// The Ethernet MAC of an ESP32: its factory base MAC with 3 added to the last byte, as in
    /// ESP-IDF, so the board shows up on the network with the address the chip was assigned.
    pub fn ethernet_from_base(base: [u8; 6]) -> Self {
        let mut octets = base;
        octets[5] = octets[5].wrapping_add(3);
        Self(octets)
    }

    /// The Wi-Fi MAC of an ESP32 as a station: its factory base MAC.
    pub fn wifi_from_base(base: [u8; 6]) -> Self {
        Self(base)
    }

    pub fn octets(self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

/// Longest hostname kept, the limit of the DHCP client.
pub const HOSTNAME_MAX: usize = 32;

/// The board's hostname, `irdra-xxxxxx`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hostname(heapless::String<HOSTNAME_MAX>);

impl Hostname {
    /// `irdra-` followed by the last three bytes of the MAC in lowercase hex: unique per board and
    /// printed on nothing, but readable from the console banner and the DHCP server's lease list.
    pub fn for_board(mac: MacAddress) -> Self {
        let [.., d, e, f] = mac.octets();
        let mut name = heapless::String::new();
        // 12 characters always fit in HOSTNAME_MAX.
        let _ = write!(name, "irdra-{d:02x}{e:02x}{f:02x}");
        Self(name)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a name cannot be a hostname.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostnameError {
    /// Empty, or over [`HOSTNAME_MAX`].
    Length,
    /// Something else than letters, digits and inner hyphens.
    Character,
}

impl fmt::Display for HostnameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length => write!(f, "a hostname has 1 to {HOSTNAME_MAX} characters"),
            Self::Character => f.write_str("a hostname has only letters, digits, and hyphens between them"),
        }
    }
}

impl FromStr for Hostname {
    type Err = HostnameError;

    /// A single DNS label, kept in lowercase.
    fn from_str(name: &str) -> Result<Self, HostnameError> {
        let mut kept = heapless::String::try_from(name).map_err(|_| HostnameError::Length)?;
        if kept.is_empty() {
            return Err(HostnameError::Length);
        }
        let valid = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !valid || name.starts_with('-') || name.ends_with('-') {
            return Err(HostnameError::Character);
        }
        kept.make_ascii_lowercase();
        Ok(Self(kept))
    }
}

impl fmt::Display for Hostname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who the board is on the network; fixed from boot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub mac: MacAddress,
    pub hostname: Hostname,
}

impl Identity {
    /// Derives the whole identity from the MAC of the interface in use.
    pub fn from_mac(mac: MacAddress) -> Self {
        Self { mac, hostname: Hostname::for_board(mac) }
    }

    /// The same board under another name, if it was given one.
    pub fn named(self, hostname: Option<Hostname>) -> Self {
        Self { hostname: hostname.unwrap_or(self.hostname), ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Mbps10,
    Mbps100,
}

impl Speed {
    pub fn mbps(self) -> u16 {
        match self {
            Self::Mbps10 => 10,
            Self::Mbps100 => 100,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Duplex {
    Half,
    Full,
}

/// The link as the Ethernet PHY or the radio reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    Down,
    Ethernet {
        speed: Speed,
        duplex: Duplex,
    },
    /// Joined to a network, whose signal is this strong.
    Wifi {
        signal_dbm: i8,
    },
}

impl LinkStatus {
    pub fn is_up(self) -> bool {
        self != Self::Down
    }
}

impl fmt::Display for LinkStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Down => f.write_str("down"),
            Self::Ethernet { speed, duplex } => {
                let duplex = match duplex {
                    Duplex::Half => "half",
                    Duplex::Full => "full",
                };
                write!(f, "up, {} Mbit/s {duplex} duplex", speed.mbps())
            }
            Self::Wifi { signal_dbm } => write!(f, "up, signal {signal_dbm} dBm"),
        }
    }
}

/// The status to report when the link goes from `previous` to `current`, or `None` if nothing
/// changed. Every observation of the PHY goes through here, so each change is reported once.
pub fn link_change(previous: LinkStatus, current: LinkStatus) -> Option<LinkStatus> {
    (previous != current).then_some(current)
}

/// An IPv4 configuration, obtained from DHCP or set by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Config {
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub gateway: Option<Ipv4Addr>,
}

impl fmt::Display for Ipv4Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix_len)?;
        match self.gateway {
            Some(gateway) => write!(f, " via {gateway}"),
            None => f.write_str(" (no gateway)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: [u8; 6] = [0x24, 0x0a, 0xc4, 0x12, 0x34, 0x56];

    fn identity() -> Identity {
        Identity::from_mac(MacAddress::ethernet_from_base(BASE))
    }

    #[test]
    fn ethernet_mac_is_base_plus_3() {
        assert_eq!(MacAddress::ethernet_from_base(BASE).octets(), [0x24, 0x0a, 0xc4, 0x12, 0x34, 0x59]);
    }

    #[test]
    fn ethernet_mac_wraps_the_last_byte_only() {
        let mac = MacAddress::ethernet_from_base([0, 0, 0, 0, 0x01, 0xfe]);
        assert_eq!(mac.octets(), [0, 0, 0, 0, 0x01, 0x01]);
    }

    #[test]
    fn mac_display() {
        assert_eq!(MacAddress::new(BASE).to_string(), "24:0a:c4:12:34:56");
    }

    #[test]
    fn hostname_from_last_three_bytes() {
        let id = identity();
        assert_eq!(id.hostname.as_str(), "irdra-123459");
    }

    #[test]
    fn hostnames_are_single_labels() {
        let name = |s: &str| s.parse::<Hostname>().map(|h| h.to_string());
        assert_eq!(name("Rack-2"), Ok("rack-2".to_owned()));
        assert_eq!(name(&"a".repeat(32)), Ok("a".repeat(32)));
        assert_eq!(name(&"a".repeat(33)), Err(HostnameError::Length));
        assert_eq!(name(""), Err(HostnameError::Length));
        for bad in ["-a", "a-", "a.b", "a_b", "a b", "è"] {
            assert_eq!(name(bad), Err(HostnameError::Character), "{bad}");
        }
    }

    #[test]
    fn a_given_hostname_replaces_the_derived_one() {
        let named = identity().named(Some("rack-2".parse().unwrap()));
        assert_eq!(named.hostname.as_str(), "rack-2");
        assert_eq!(identity().named(None), identity());
    }

    #[test]
    fn link_change_reports_only_transitions() {
        let up = LinkStatus::Ethernet { speed: Speed::Mbps100, duplex: Duplex::Full };
        assert_eq!(link_change(LinkStatus::Down, LinkStatus::Down), None);
        assert_eq!(link_change(LinkStatus::Down, up), Some(up));
        assert_eq!(link_change(up, up), None);
        assert_eq!(link_change(up, LinkStatus::Down), Some(LinkStatus::Down));
        let slower = LinkStatus::Ethernet { speed: Speed::Mbps10, duplex: Duplex::Full };
        assert_eq!(link_change(up, slower), Some(slower));
    }

    #[test]
    fn link_display() {
        assert_eq!(LinkStatus::Down.to_string(), "down");
        let up = LinkStatus::Ethernet { speed: Speed::Mbps100, duplex: Duplex::Full };
        assert_eq!(up.to_string(), "up, 100 Mbit/s full duplex");
        assert_eq!(LinkStatus::Wifi { signal_dbm: -58 }.to_string(), "up, signal -58 dBm");
    }

    #[test]
    fn ipv4_display() {
        let cfg = Ipv4Config {
            address: Ipv4Addr::new(192, 168, 1, 50),
            prefix_len: 24,
            gateway: Some(Ipv4Addr::new(192, 168, 1, 1)),
        };
        assert_eq!(cfg.to_string(), "192.168.1.50/24 via 192.168.1.1");
    }
}
