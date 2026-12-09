//! The serial bench console: line editing and command parsing.

use core::fmt;

use crate::channel::{Channel, InvalidChannel};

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandError {
    NotAChannelNumber,
    Channel(InvalidChannel),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAChannelNumber => write!(f, "expected a channel number 0-{}", Channel::COUNT - 1),
            Self::Channel(e) => e.fmt(f),
        }
    }
}

pub fn parse_command(line: &str) -> Result<Command, CommandError> {
    line.trim()
        .parse::<u8>()
        .map_err(|_| CommandError::NotAChannelNumber)
        .and_then(|n| Channel::try_from(n).map_err(CommandError::Channel))
        .map(Command::Select)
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
    }
}
