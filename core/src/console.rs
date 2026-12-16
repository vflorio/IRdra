//! The serial bench console: line editing and command parsing.

use core::fmt;

use crate::channel::{Channel, InvalidChannel};
use crate::code::{Code, CodeError};
use crate::key::HOLD_MAX_MS;

/// Longest line the console accepts.
pub const LINE_MAX: usize = 64;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

pub const SEND_USAGE: &str = "send <channel> <code> [holdMs]";
pub const LOOPBACK_USAGE: &str = "loopback <channel>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandError {
    NotAChannelNumber,
    Channel(InvalidChannel),
    /// `send` with too few or too many words.
    SendUsage,
    /// `loopback` without its channel, or with more words.
    LoopbackUsage,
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
                    "expected a channel number 0-{}, {SEND_USAGE}, learn, or {LOOPBACK_USAGE}",
                    Channel::COUNT - 1
                )
            }
            Self::Channel(e) => e.fmt(f),
            Self::SendUsage => write!(f, "usage: {SEND_USAGE}"),
            Self::LoopbackUsage => write!(f, "usage: {LOOPBACK_USAGE}"),
            Self::Code(e) => write!(f, "code: {e}"),
            Self::Hold => write!(f, "holdMs must be a number of milliseconds up to {HOLD_MAX_MS}"),
        }
    }
}

pub fn parse_command(line: &str) -> Result<Command, CommandError> {
    let mut words = line.split_whitespace();
    let mut next = || words.next();
    match (next(), next(), next(), next(), next()) {
        (Some("send"), Some(lane), Some(code), hold, None) => {
            let hold_ms = hold.map_or(Ok(0), hold_ms)?;
            Ok(Command::Send { lane: channel(lane)?, code: code.parse().map_err(CommandError::Code)?, hold_ms })
        }
        (Some("send"), ..) => Err(CommandError::SendUsage),
        (Some("loopback"), Some(lane), None, ..) => channel(lane).map(Command::Loopback),
        (Some("loopback"), ..) => Err(CommandError::LoopbackUsage),
        (Some("learn"), None, ..) => Ok(Command::Learn),
        (Some(word), None, ..) => channel(word).map(Command::Select),
        _ => Err(CommandError::NotAChannelNumber),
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

    #[test]
    fn learn_command() {
        assert_eq!(parse_command(" learn "), Ok(Command::Learn));
        assert_eq!(parse_command("learn 3"), Err(CommandError::NotAChannelNumber));
    }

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
