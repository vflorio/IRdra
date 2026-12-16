//! The network settings kept in flash: how they are stored, and which ones make sense.

use core::fmt;
use core::net::Ipv4Addr;

use crate::net::{Hostname, Ipv4Config};

/// Where the board's IPv4 address comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Addressing {
    #[default]
    Dhcp,
    Static(Ipv4Config),
}

/// What the console sets, and the board reads at boot. The default is a board never set up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `None` for the name derived from the MAC.
    pub hostname: Option<Hostname>,
    pub addressing: Addressing,
}

impl fmt::Display for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.hostname {
            Some(name) => write!(f, "hostname {name}, ")?,
            None => f.write_str("default hostname, ")?,
        }
        match self.addressing {
            Addressing::Dhcp => f.write_str("address from DHCP"),
            Addressing::Static(cfg) => write!(f, "static address {cfg}"),
        }
    }
}

/// Why an address cannot be the board's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressError {
    /// Not `address/prefix`, or the gateway is not an address.
    Syntax,
    /// A prefix that leaves no room for hosts, or no network.
    Prefix,
    /// Not the address of a host: multicast, loopback, or the first or last of its network.
    NotAHost,
    /// The gateway is not another host of the same network.
    Gateway,
}

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Syntax => "expected an address such as 192.168.1.50/24, then the gateway if there is one",
            Self::Prefix => "the prefix must be from 1 to 30",
            Self::NotAHost => "not the address of a host",
            Self::Gateway => "the gateway must be another host of the same network",
        })
    }
}

/// Parses `address/prefix` and the gateway, and checks that they make sense together.
pub fn parse_static(address: &str, gateway: Option<&str>) -> Result<Ipv4Config, AddressError> {
    let (address, prefix_len) = address.split_once('/').ok_or(AddressError::Syntax)?;
    let parse = |s: &str| s.parse::<Ipv4Addr>().map_err(|_| AddressError::Syntax);
    checked(Ipv4Config {
        address: parse(address)?,
        prefix_len: prefix_len.parse().map_err(|_| AddressError::Syntax)?,
        gateway: gateway.map(parse).transpose()?,
    })
}

/// `cfg`, if the board can work with it.
fn checked(cfg: Ipv4Config) -> Result<Ipv4Config, AddressError> {
    if !(1..=30).contains(&cfg.prefix_len) {
        return Err(AddressError::Prefix);
    }
    let host_bits = u32::MAX >> cfg.prefix_len;
    let is_host = |address: Ipv4Addr| {
        let host = address.to_bits() & host_bits;
        host != 0
            && host != host_bits
            && address.octets()[0] != 0
            && address.octets()[0] < 224
            && !address.is_loopback()
    };
    if !is_host(cfg.address) {
        return Err(AddressError::NotAHost);
    }
    let same_network = |other: Ipv4Addr| other.to_bits() & !host_bits == cfg.address.to_bits() & !host_bits;
    match cfg.gateway {
        Some(gateway) if gateway == cfg.address || !is_host(gateway) || !same_network(gateway) => {
            Err(AddressError::Gateway)
        }
        _ => Ok(cfg),
    }
}

/// Size of the stored settings, a whole number of flash words.
pub const RECORD_LEN: usize = 52;

/// `IRD` and the version of the layout:
///
/// | bytes | content |
/// | --- | --- |
/// | 0–3 | this |
/// | 4 | flags: [`STATIC`], [`GATEWAY`] |
/// | 5 | prefix length |
/// | 6 | length of the hostname, 0 for the default |
/// | 7 | 0 |
/// | 8–11 | address |
/// | 12–15 | gateway |
/// | 16–47 | hostname, then zeros |
/// | 48–51 | CRC-32 of the bytes before, little endian |
const MAGIC: [u8; 4] = *b"IRD\x01";
const STATIC: u8 = 1;
const GATEWAY: u8 = 2;
const CRC_AT: usize = RECORD_LEN - 4;

/// The flash holds something, but not valid settings: half written, or of another version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadRecord;

impl Settings {
    /// The bytes to store.
    pub fn to_record(&self) -> [u8; RECORD_LEN] {
        let mut record = [0; RECORD_LEN];
        record[..4].copy_from_slice(&MAGIC);
        if let Addressing::Static(cfg) = self.addressing {
            record[4] = STATIC | if cfg.gateway.is_some() { GATEWAY } else { 0 };
            record[5] = cfg.prefix_len;
            record[8..12].copy_from_slice(&cfg.address.octets());
            record[12..16].copy_from_slice(&cfg.gateway.unwrap_or(Ipv4Addr::UNSPECIFIED).octets());
        }
        let name = self.hostname.as_ref().map_or("", Hostname::as_str);
        // At most HOSTNAME_MAX, 32.
        record[6] = name.len() as u8;
        record[16..16 + name.len()].copy_from_slice(name.as_bytes());
        let crc = crc32(&record[..CRC_AT]);
        record[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
        record
    }

    /// The settings stored as `record`; `None` if the flash is erased, as on a new board.
    pub fn from_record(record: &[u8; RECORD_LEN]) -> Result<Option<Self>, BadRecord> {
        if record.iter().all(|&b| b == 0xff) {
            return Ok(None);
        }
        if record[..4] != MAGIC || record[CRC_AT..] != crc32(&record[..CRC_AT]).to_le_bytes() {
            return Err(BadRecord);
        }
        let address = |at: usize| Ipv4Addr::new(record[at], record[at + 1], record[at + 2], record[at + 3]);
        let flag = |flag| record[4] & flag != 0;
        let addressing = if flag(STATIC) {
            let gateway = flag(GATEWAY).then(|| address(12));
            let cfg = checked(Ipv4Config { address: address(8), prefix_len: record[5], gateway });
            Addressing::Static(cfg.map_err(|_| BadRecord)?)
        } else {
            Addressing::Dhcp
        };
        let name = record[16..CRC_AT].get(..usize::from(record[6])).ok_or(BadRecord)?;
        let name = core::str::from_utf8(name).map_err(|_| BadRecord)?;
        let hostname = (!name.is_empty()).then(|| name.parse()).transpose().map_err(|_| BadRecord)?;
        Ok(Some(Self { hostname, addressing }))
    }
}

/// CRC-32 as in Ethernet and zip.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |crc, _| (crc >> 1) ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(address: &str, gateway: Option<&str>) -> Addressing {
        Addressing::Static(parse_static(address, gateway).unwrap())
    }

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn static_addresses() {
        let cfg = parse_static("192.168.1.50/24", Some("192.168.1.1")).unwrap();
        assert_eq!(cfg.to_string(), "192.168.1.50/24 via 192.168.1.1");
        assert_eq!(parse_static("10.0.0.1/30", None).unwrap().gateway, None);
        for (address, gateway, error) in [
            ("192.168.1.50", None, AddressError::Syntax),
            ("192.168.1/24", None, AddressError::Syntax),
            ("192.168.1.50/x", None, AddressError::Syntax),
            ("192.168.1.50/24", Some("router"), AddressError::Syntax),
            ("192.168.1.50/0", None, AddressError::Prefix),
            ("192.168.1.50/31", None, AddressError::Prefix),
            ("192.168.1.0/24", None, AddressError::NotAHost),
            ("192.168.1.255/24", None, AddressError::NotAHost),
            ("127.0.0.1/8", None, AddressError::NotAHost),
            ("0.0.0.1/8", None, AddressError::NotAHost),
            ("224.0.0.251/24", None, AddressError::NotAHost),
            ("192.168.1.50/24", Some("192.168.2.1"), AddressError::Gateway),
            ("192.168.1.50/24", Some("192.168.1.50"), AddressError::Gateway),
            ("192.168.1.50/24", Some("192.168.1.255"), AddressError::Gateway),
        ] {
            assert_eq!(parse_static(address, gateway), Err(error), "{address} {gateway:?}");
        }
    }

    #[test]
    fn records_round_trip() {
        for addressing in [Addressing::Dhcp, fixed("10.1.2.3/8", None), fixed("192.168.1.50/24", Some("192.168.1.1"))] {
            for hostname in [None, Some("a"), Some("rack-2"), Some("abcdefghijklmnopqrstuvwxyz-12345")] {
                let settings = Settings { hostname: hostname.map(|h| h.parse().unwrap()), addressing };
                assert_eq!(Settings::from_record(&settings.to_record()), Ok(Some(settings)));
            }
        }
    }

    #[test]
    fn erased_flash_is_a_new_board() {
        assert_eq!(Settings::from_record(&[0xff; RECORD_LEN]), Ok(None));
    }

    #[test]
    fn any_damaged_byte_is_found() {
        let settings =
            Settings { hostname: Some("rack-2".parse().unwrap()), addressing: fixed("192.168.1.50/24", None) };
        for at in 0..RECORD_LEN {
            let mut record = settings.to_record();
            record[at] ^= 0x10;
            assert_eq!(Settings::from_record(&record), Err(BadRecord), "byte {at}");
        }
        assert_eq!(Settings::from_record(&[0; RECORD_LEN]), Err(BadRecord));
    }

    #[test]
    fn a_record_with_a_good_crc_is_still_checked() {
        let sealed = |change: &dyn Fn(&mut [u8; RECORD_LEN])| {
            let mut record = Settings { hostname: None, addressing: fixed("10.0.0.1/8", None) }.to_record();
            change(&mut record);
            let crc = crc32(&record[..CRC_AT]);
            record[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
            Settings::from_record(&record)
        };
        assert!(sealed(&|_| {}).is_ok());
        assert_eq!(sealed(&|r| r[5] = 40), Err(BadRecord), "prefix");
        assert_eq!(sealed(&|r| r[6] = 200), Err(BadRecord), "hostname length");
        assert_eq!(sealed(&|r| r[6] = 2), Err(BadRecord), "hostname characters");
    }

    #[test]
    fn display() {
        assert_eq!(Settings::default().to_string(), "default hostname, address from DHCP");
        let settings = Settings {
            hostname: Some("rack-2".parse().unwrap()),
            addressing: fixed("192.168.1.50/24", Some("192.168.1.1")),
        };
        assert_eq!(settings.to_string(), "hostname rack-2, static address 192.168.1.50/24 via 192.168.1.1");
    }
}
