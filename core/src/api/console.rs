//! The serial bench console: line editing and command parsing.

use core::fmt;

use crate::board;
use crate::channel::{Channel, InvalidChannel};
use crate::ir::code::{Code, CodeError};
use crate::jobs::key::HOLD_MAX_MS;
use crate::net::settings::{AddressError, Addressing, Settings, parse_static};
use crate::net::wifi::{WifiNetwork, WifiNetworkError};
use crate::net::{Hostname, HostnameError};

/// Longest line the console accepts: enough for `net wifi` with the longest name and password.
pub const LINE_MAX: usize = 128;

pub type Line = heapless::String<LINE_MAX>;

/// What the terminal should show after one byte was typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// Echo the byte.
    Echo(u8),
    /// Erase the last character on screen.
    Erase,
    /// The user pressed Enter on an empty line: move to a new line.
    Newline,
    /// The user pressed Enter: move to a new line and run this one.
    Submit(Line),
    /// Nothing to show: the byte was not accepted.
    Ignore,
}

/// Assembles typed bytes into lines, with backspace.
#[derive(Debug, Default)]
pub struct LineEditor {
    line: Line,
}

impl LineEditor {
    pub fn feed(&mut self, byte: u8) -> Edit {
        match byte {
            b'\r' | b'\n' if self.line.is_empty() => Edit::Newline,
            b'\r' | b'\n' => Edit::Submit(core::mem::take(&mut self.line)),
            0x08 | 0x7f => self.line.pop().map_or(Edit::Ignore, |_| Edit::Erase),
            b if (b.is_ascii_graphic() || b == b' ') && self.line.push(char::from(b)).is_ok() => Edit::Echo(b),
            _ => Edit::Ignore,
        }
    }
}

/// A console command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// A bare channel number: select it on the mux.
    Select(Channel),
    /// `send <channel> <code> [holdMs]`: transmit one key.
    Send { lane: Channel, code: Code, hold_ms: u32 },
    /// `learn`: show the next key press the receivers see, in full.
    Learn,
    /// `loopback <channel>`: send every protocol on a channel whose LED is at the receivers, and
    /// compare what comes back.
    Loopback(Channel),
    /// `net`: show the network settings.
    ShowNet,
    /// `net` and a change: keep it in flash, for the next boot.
    SetNet(NetChange),
    /// `reboot`: restart the board.
    Reboot,
}

/// A change to the network settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetChange {
    /// `net dhcp`, or `net static <address>/<prefix> [gateway]`.
    Addressing(Addressing),
    /// `net hostname <name>`, or `net hostname default`.
    Hostname(Option<Hostname>),
    /// `net wifi <name> <password>`, or `net wifi forget`.
    Wifi(Option<WifiNetwork>),
}

impl NetChange {
    /// `settings` with this change made.
    pub fn apply(self, settings: Settings) -> Settings {
        match self {
            Self::Addressing(addressing) => Settings { addressing, ..settings },
            Self::Hostname(hostname) => Settings { hostname, ..settings },
            Self::Wifi(wifi) => Settings { wifi, ..settings },
        }
    }
}

pub const SEND_USAGE: &str = "send <channel> <code> [holdMs]";
pub const LOOPBACK_USAGE: &str = "loopback <channel>";
/// The commands that need the receivers, as listed among the others: nothing without them.
pub const RECEIVER_COMMANDS: &str = if board::RECEIVERS { "learn, loopback <channel>, " } else { "" };
pub const NET_USAGE: &str = "net [dhcp | static <address>/<prefix> [gateway] | hostname <name> | hostname default | \
    wifi <network> <password> | wifi forget]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandError {
    NotAChannelNumber,
    Channel(InvalidChannel),
    /// `send` with too few or too many words.
    SendUsage,
    /// `loopback` without its channel, or with more words.
    LoopbackUsage,
    /// `learn` or `loopback` on a board without receivers.
    NoReceivers,
    /// `net` followed by something else than a change.
    NetUsage,
    Address(AddressError),
    Hostname(HostnameError),
    Wifi(WifiNetworkError),
    Code(CodeError),
    /// `holdMs` is not a number, or over [`HOLD_MAX_MS`].
    Hold,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAChannelNumber => {
                write!(
                    f,
                    "expected a channel number 0-{}, {SEND_USAGE}, {RECEIVER_COMMANDS}net, or reboot",
                    Channel::COUNT - 1
                )
            }
            Self::Channel(e) => e.fmt(f),
            Self::SendUsage => write!(f, "usage: {SEND_USAGE}"),
            Self::LoopbackUsage => write!(f, "usage: {LOOPBACK_USAGE}"),
            Self::NoReceivers => write!(f, "this board has no receivers"),
            Self::NetUsage => write!(f, "usage: {NET_USAGE}"),
            Self::Address(e) => e.fmt(f),
            Self::Hostname(e) => e.fmt(f),
            Self::Wifi(e) => e.fmt(f),
            Self::Code(e) => write!(f, "code: {e}"),
            Self::Hold => write!(f, "holdMs must be a number of milliseconds up to {HOLD_MAX_MS}"),
        }
    }
}

/// What follows `net wifi`, the one command whose words may be quoted.
fn wifi_words(line: &str) -> Option<&str> {
    ["net", "wifi"].into_iter().try_fold(line, |rest, word| {
        let rest = rest.trim_start().strip_prefix(word)?;
        (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
    })
}

/// `line` as the log may show it: without the network and the password of `net wifi`.
pub fn loggable(line: &str) -> &str {
    // Close enough to hide them from a command that was typed wrong, too.
    let is_wifi = line.split_whitespace().take(2).any(|word| word.eq_ignore_ascii_case("wifi"));
    if is_wifi { "net wifi ..." } else { line }
}

pub fn parse_command(line: &str) -> Result<Command, CommandError> {
    if let Some(words) = wifi_words(line) {
        let network = match words.trim() {
            "" => return Err(CommandError::NetUsage),
            "forget" => None,
            words => Some(WifiNetwork::parse(words).map_err(CommandError::Wifi)?),
        };
        return Ok(Command::SetNet(NetChange::Wifi(network)));
    }
    let mut words = line.split_whitespace();
    let mut next = || words.next();
    match (next(), next(), next(), next(), next()) {
        (Some("send"), Some(lane), Some(code), hold, None) => {
            let hold_ms = hold.map_or(Ok(0), hold_ms)?;
            Ok(Command::Send { lane: channel(lane)?, code: code.parse().map_err(CommandError::Code)?, hold_ms })
        }
        (Some("send"), ..) => Err(CommandError::SendUsage),
        (Some("learn" | "loopback"), ..) if !board::RECEIVERS => Err(CommandError::NoReceivers),
        (Some("loopback"), Some(lane), None, ..) => channel(lane).map(Command::Loopback),
        (Some("loopback"), ..) => Err(CommandError::LoopbackUsage),
        (Some("learn"), None, ..) => Ok(Command::Learn),
        (Some("reboot"), None, ..) => Ok(Command::Reboot),
        (Some("net"), None, ..) => Ok(Command::ShowNet),
        (Some("net"), Some(setting), value, more, None) => net_change(setting, value, more).map(Command::SetNet),
        (Some("net"), ..) => Err(CommandError::NetUsage),
        (Some(word), None, ..) => channel(word).map(Command::Select),
        _ => Err(CommandError::NotAChannelNumber),
    }
}

fn net_change(setting: &str, value: Option<&str>, more: Option<&str>) -> Result<NetChange, CommandError> {
    match (setting, value, more) {
        ("dhcp", None, _) => Ok(NetChange::Addressing(Addressing::Dhcp)),
        ("static", Some(address), gateway) => parse_static(address, gateway)
            .map(|cfg| NetChange::Addressing(Addressing::Static(cfg)))
            .map_err(CommandError::Address),
        ("hostname", Some("default"), None) => Ok(NetChange::Hostname(None)),
        ("hostname", Some(name), None) => {
            name.parse().map(|name| NetChange::Hostname(Some(name))).map_err(CommandError::Hostname)
        }
        _ => Err(CommandError::NetUsage),
    }
}

fn hold_ms(word: &str) -> Result<u32, CommandError> {
    word.parse::<u32>().ok().filter(|&ms| ms <= HOLD_MAX_MS).ok_or(CommandError::Hold)
}

fn channel(word: &str) -> Result<Channel, CommandError> {
    let n = word.parse::<u8>().map_err(|_| CommandError::NotAChannelNumber)?;
    Channel::try_from(n).map_err(CommandError::Channel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_all(editor: &mut LineEditor, bytes: &[u8]) -> Vec<Edit> {
        bytes.iter().map(|&b| editor.feed(b)).collect()
    }

    #[test]
    fn typing_and_enter() {
        let mut ed = LineEditor::default();
        let edits = type_all(&mut ed, b"12\r");
        assert_eq!(edits, [Edit::Echo(b'1'), Edit::Echo(b'2'), Edit::Submit(Line::try_from("12").unwrap())]);
        assert_eq!(ed.feed(b'\n'), Edit::Newline, "the line starts empty again");
    }

    #[test]
    fn backspace_and_delete() {
        let mut ed = LineEditor::default();
        assert_eq!(ed.feed(0x7f), Edit::Ignore, "nothing to erase");
        let edits = type_all(&mut ed, b"19\x08\x7f5\r");
        assert_eq!(
            edits[2..],
            [Edit::Erase, Edit::Erase, Edit::Echo(b'5'), Edit::Submit(Line::try_from("5").unwrap())]
        );
    }

    #[test]
    fn control_bytes_and_overflow_are_ignored() {
        let mut ed = LineEditor::default();
        assert_eq!(ed.feed(0x1b), Edit::Ignore);
        for _ in 0..LINE_MAX {
            assert_eq!(ed.feed(b'x'), Edit::Echo(b'x'));
        }
        assert_eq!(ed.feed(b'x'), Edit::Ignore);
    }

    #[test]
    fn channel_commands() {
        assert_eq!(parse_command(" 7 "), Ok(Command::Select(Channel::try_from(7).unwrap())));
        assert_eq!(parse_command("16"), Err(CommandError::Channel(InvalidChannel(16))));
        assert_eq!(parse_command("x"), Err(CommandError::NotAChannelNumber));
        assert_eq!(parse_command("300"), Err(CommandError::NotAChannelNumber));
        assert_eq!(parse_command("7 8"), Err(CommandError::NotAChannelNumber));
    }

    #[cfg(feature = "mini")]
    #[test]
    fn no_receiver_commands_on_the_mini() {
        for line in ["learn", "loopback 0", "loopback"] {
            assert_eq!(parse_command(line), Err(CommandError::NoReceivers), "{line}");
        }
        assert!(!CommandError::NotAChannelNumber.to_string().contains("learn"));
    }

    #[cfg(not(feature = "mini"))]
    #[test]
    fn learn_command() {
        assert_eq!(parse_command(" learn "), Ok(Command::Learn));
        assert_eq!(parse_command("learn 3"), Err(CommandError::NotAChannelNumber));
    }

    #[test]
    fn net_commands() {
        assert_eq!(parse_command("net"), Ok(Command::ShowNet));
        let change = |line| match parse_command(line) {
            Ok(Command::SetNet(change)) => change,
            other => panic!("{line}: {other:?}"),
        };
        let fixed = change("net static 192.168.1.50/24 192.168.1.1").apply(Settings::default());
        assert_eq!(fixed.to_string(), "default hostname, static address 192.168.1.50/24 via 192.168.1.1");
        let named = change("net hostname Rack-2").apply(fixed);
        assert_eq!(named.to_string(), "hostname rack-2, static address 192.168.1.50/24 via 192.168.1.1");
        let dhcp = change("net dhcp").apply(named);
        assert_eq!(dhcp.to_string(), "hostname rack-2, address from DHCP");
        assert_eq!(change("net hostname default").apply(dhcp), Settings::default());
        assert!(change("net static 10.0.0.2/8").apply(Settings::default()).to_string().ends_with("(no gateway)"));

        for line in ["net up", "net static", "net hostname", "net dhcp now", "net hostname a b", "net static a b c"] {
            assert_eq!(parse_command(line), Err(CommandError::NetUsage), "{line}");
        }
        assert_eq!(parse_command("net static 10.0.0.2"), Err(CommandError::Address(AddressError::Syntax)));
        assert_eq!(parse_command("net hostname a_b"), Err(CommandError::Hostname(HostnameError::Character)));
        let longest = "net static 255.255.255.255/30 255.255.255.255";
        assert!(longest.len() <= LINE_MAX);
    }

    #[test]
    fn wifi_commands() {
        let change = |line: &str| match parse_command(line) {
            Ok(Command::SetNet(change)) => change.apply(Settings::default()).wifi,
            other => panic!("{line}: {other:?}"),
        };
        let network = WifiNetwork::new("my lab", "secret 1").unwrap();
        assert_eq!(change(r#" net  wifi "my lab" "secret 1" "#), Some(network));
        assert_eq!(change("net wifi forget secret-1").unwrap().ssid(), "forget");
        assert_eq!(change("net wifi forget"), None);
        assert_eq!(parse_command("net wifi"), Err(CommandError::NetUsage));
        assert_eq!(parse_command("net wifi lab"), Err(CommandError::Wifi(WifiNetworkError::Syntax)));
        assert_eq!(parse_command("net wifix lab"), Err(CommandError::NetUsage));
        let longest = format!("net wifi \"{}\" \"{}\"", "n".repeat(32), "p".repeat(63));
        assert!(longest.len() <= LINE_MAX && change(&longest).is_some());
    }

    #[test]
    fn the_password_is_kept_out_of_the_log() {
        for line in ["net wifi lab secret-1", " net  wifi \"lab secret-1", "wifi lab secret-1", "net Wifi lab secret-1"]
        {
            assert_eq!(loggable(line), "net wifi ...");
        }
        assert_eq!(loggable("net static 10.0.0.2"), "net static 10.0.0.2");
    }

    #[test]
    fn reboot_command() {
        assert_eq!(parse_command("reboot"), Ok(Command::Reboot));
        assert_eq!(parse_command("reboot now"), Err(CommandError::NotAChannelNumber));
    }

    #[cfg(not(feature = "mini"))]
    #[test]
    fn loopback_command() {
        assert_eq!(parse_command("loopback 0"), Ok(Command::Loopback(Channel::FIRST)));
        assert_eq!(parse_command("loopback"), Err(CommandError::LoopbackUsage));
        assert_eq!(parse_command("loopback 0 1"), Err(CommandError::LoopbackUsage));
        assert_eq!(parse_command("loopback 16"), Err(CommandError::Channel(InvalidChannel(16))));
    }

    #[test]
    fn send_commands() {
        let ch0 = Channel::FIRST;
        let code: Code = "nec1:4:8".parse().unwrap();
        assert_eq!(parse_command("send 0 nec1:4:8"), Ok(Command::Send { lane: ch0, code, hold_ms: 0 }));
        assert_eq!(parse_command("  send  0 nec1:4:8  2000 "), Ok(Command::Send { lane: ch0, code, hold_ms: 2000 }));
        assert_eq!(parse_command("send"), Err(CommandError::SendUsage));
        assert_eq!(parse_command("send 0"), Err(CommandError::SendUsage));
        assert_eq!(parse_command("send 0 nec1:0:13 100 x"), Err(CommandError::SendUsage));
        assert_eq!(parse_command("send 16 nec1:0:13"), Err(CommandError::Channel(InvalidChannel(16))));
        assert_eq!(parse_command("send x nec1:0:13"), Err(CommandError::NotAChannelNumber));
        assert_eq!(parse_command("send 0 nec9:0:13"), Err(CommandError::Code(CodeError::UnknownProtocol)));
        assert_eq!(parse_command("send 0 nec1:0:13 10001"), Err(CommandError::Hold));
        assert_eq!(parse_command("send 0 nec1:0:13 -5"), Err(CommandError::Hold));
        assert_eq!(CommandError::SendUsage.to_string(), "usage: send <channel> <code> [holdMs]");
    }
}
